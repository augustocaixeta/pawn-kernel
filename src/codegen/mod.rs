mod arithmetic;
mod control;
mod memory;
mod stubs;
mod translator;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{
    AbiParam, ExtFuncData, ExternalName, Function, InstBuilder, Signature, UserExternalName, Value,
};
use cranelift_codegen::isa::unwind::UnwindInfo;
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig, TargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{Context, RelocTarget};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

use crate::analysis::Program;
use crate::jit::Jit;
use crate::platform::lower_priority;

pub use arithmetic::is_intrinsic;

#[derive(Clone, Debug)]
pub enum Unit {
    Missing,
    Gone,
    Enter,
    Callback,
    Optimized(u32),
    Adapter(u32),
    Entry(usize),
    Baseline(Vec<u32>),
}

pub struct MachineCode {
    pub bytes: Vec<u8>,
    pub alignment: usize,
    pub calls: Vec<(usize, u32)>,
    pub unwind: Option<UnwindInfo>,
}

const SERVER_CALL_CONV: CallConv =
    if cfg!(windows) { CallConv::WindowsFastcall } else { CallConv::SystemV };

/// `(data, frm, arguments...) -> (value, error)`
fn optimized_signature(arguments: i32) -> Signature {
    let mut signature = Signature::new(CallConv::SystemV);
    let arguments = (0..arguments).map(|_| I32);
    signature.params = [I64, I64].into_iter().chain(arguments).map(AbiParam::new).collect();
    signature.returns = vec![AbiParam::new(I32); 2];
    signature
}

/// `(data, frm, stk, pri, alt, address) -> (next address or !error, frm, stk, pri, alt)`
fn baseline_signature() -> Signature {
    let mut signature = Signature::new(CallConv::Tail);
    signature.params = [I64, I64, I64, I32, I32, I32].map(AbiParam::new).to_vec();
    signature.returns = [I32, I64, I64, I32, I32].map(AbiParam::new).to_vec();
    signature
}

fn start<'a>(
    function: &'a mut Function,
    context: &'a mut FunctionBuilderContext,
) -> (FunctionBuilder<'a>, Vec<Value>) {
    let mut b = FunctionBuilder::new(function, context);
    let block = b.create_block();
    b.append_block_params_for_function_params(block);
    b.switch_to_block(block);
    b.seal_block(block);
    let parameters = b.block_params(block).to_vec();
    (b, parameters)
}

fn emit_call(b: &mut FunctionBuilder, address: u32, passed: &[Value]) -> (Value, Value) {
    let signature = b.import_signature(optimized_signature(passed.len() as i32 - 2));
    let name =
        b.func.declare_imported_user_function(UserExternalName { namespace: 0, index: address });
    let function = b.import_function(ExtFuncData {
        name: ExternalName::user(name),
        signature,
        colocated: true,
        patchable: false,
    });
    let call = b.ins().call(function, passed);
    let results = b.inst_results(call);
    (results[0], results[1])
}

pub struct Draft {
    isa: Arc<dyn TargetIsa>,
    function: Function,
}

impl Draft {
    pub fn assemble(self) -> MachineCode {
        assemble(&*self.isa, self.function)
    }
}

#[derive(Clone)]
pub struct Compiler {
    optimized: Arc<dyn TargetIsa>,
    baseline: Arc<dyn TargetIsa>,
}

impl Compiler {
    pub fn new() -> Self {
        Self { optimized: target(false), baseline: target(true) }
    }

    pub fn translate(
        &self,
        jit: &Jit,
        program: Option<&Program>,
        unit: &Unit,
        context: &mut FunctionBuilderContext,
    ) -> Draft {
        let is_baseline = matches!(unit, Unit::Baseline(_));
        let isa = if is_baseline { &self.baseline } else { &self.optimized };
        let function = translate(jit, program, unit, context, isa.frontend_config());
        Draft { isa: isa.clone(), function }
    }

    pub fn compile_all(
        &self,
        jit: &Jit,
        program: &Program,
        units: &[Unit],
        threads: usize,
    ) -> Vec<MachineCode> {
        let next = AtomicUsize::new(0);
        let work = || {
            let mut context = FunctionBuilderContext::new();
            let mut compiled = Vec::new();
            lower_priority();
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(unit) = units.get(index) else {
                    return compiled;
                };
                let draft = self.translate(jit, Some(program), unit, &mut context);
                compiled.push((index, draft.assemble()));
            }
        };
        let mut compiled = thread::scope(|scope| {
            let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
            let join = |worker: thread::ScopedJoinHandle<'_, Vec<_>>| {
                worker.join().expect("a compiler thread panicked")
            };
            workers.into_iter().flat_map(join).collect::<Vec<_>>()
        });
        compiled.sort_by_key(|&(index, _)| index);
        compiled.into_iter().map(|(_, code)| code).collect()
    }
}

fn translate(
    jit: &Jit,
    program: Option<&Program>,
    unit: &Unit,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
) -> Function {
    match unit {
        Unit::Missing => stubs::missing(context, config),
        Unit::Gone => stubs::gone(context, config),
        Unit::Enter => stubs::enter(context, config),
        Unit::Callback => stubs::callback(jit, context, config),
        Unit::Adapter(address) => stubs::adapter(jit, *address, context, config),
        Unit::Entry(number) => stubs::entry(jit, *number, context, config),
        Unit::Optimized(address) => {
            let program = program.expect("only whole scripts are optimized");
            control::optimized(jit, program, *address, context, config)
        }
        Unit::Baseline(entries) => control::baseline(jit, program, entries, context, config),
    }
}

/// Tail calls require frame pointers.
fn target(has_tail_calls: bool) -> Arc<dyn TargetIsa> {
    let mut flags = settings::builder();
    let as_text = |is_set: bool| if is_set { "true" } else { "false" };
    let settings = [
        ("opt_level", "speed"),
        ("enable_verifier", as_text(cfg!(debug_assertions))),
        ("enable_probestack", "true"),
        ("probestack_strategy", "inline"),
        ("preserve_frame_pointers", as_text(has_tail_calls)),
    ];
    for (name, value) in settings {
        flags.set(name, value).expect("the setting exists");
    }

    let isa = cranelift_native::builder().expect("the processor is supported");
    isa.finish(settings::Flags::new(flags)).expect("the settings are consistent")
}

fn assemble(isa: &dyn TargetIsa, function: Function) -> MachineCode {
    let mut context = Context::for_function(function);
    if let Err(error) = context.compile(isa, &mut ControlPlane::default()) {
        panic!("{:?}\n{}", error.inner, error.func);
    }

    let code = context.compiled_code().expect("it was just compiled");
    let names = context.func.params.user_named_funcs();
    let calls = code.buffer.relocs().iter().map(|call| match &call.target {
        RelocTarget::ExternalName(ExternalName::User(name)) => {
            (call.offset as usize, names[*name].index)
        }
        target => panic!("unexpected relocation to {target:?}"),
    });
    MachineCode {
        bytes: code.code_buffer().to_vec(),
        alignment: code.buffer.min_alignment as usize,
        calls: calls.collect(),
        unwind: code.create_unwind_info(isa).ok().flatten(),
    }
}
