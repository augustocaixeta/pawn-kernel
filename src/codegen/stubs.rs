use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Function, InstBuilder, Signature, Type, UserFuncName, Value,
};
use cranelift_codegen::isa::TargetFrontendConfig;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};

use super::translator::TRUSTED;
use super::{baseline_signature, emit_call, optimized_signature, start, SERVER_CALL_CONV};
use crate::amx::CELL;
use crate::jit::Jit;
use crate::runtime::{self, Registers};

fn build(
    signature: Signature,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
    body: impl FnOnce(&mut FunctionBuilder, &[Value]),
) -> Function {
    let mut function = Function::with_name_signature(UserFuncName::default(), signature);
    let (mut b, parameters) = start(&mut function, context);
    body(&mut b, &parameters);
    b.finalize(config);
    function
}

fn host_signature(parameters: &[Type]) -> Signature {
    let mut signature = Signature::new(SERVER_CALL_CONV);
    signature.params = parameters.iter().copied().map(AbiParam::new).collect();
    signature
}

pub fn missing(context: &mut FunctionBuilderContext, config: TargetFrontendConfig) -> Function {
    build(baseline_signature(), context, config, |b, parameters| {
        let &[_, frm, stk, pri, alt, address] = parameters else {
            unreachable!("the signature has six parameters")
        };
        b.ins().return_(&[address, frm, stk, pri, alt]);
    })
}

pub fn gone(context: &mut FunctionBuilderContext, config: TargetFrontendConfig) -> Function {
    build(optimized_signature(0), context, config, |b, _| {
        let error = b.ins().iconst(I32, runtime::GONE as u32 as i64);
        b.ins().return_(&[error, error]);
    })
}

const REGISTERS: [(Type, i32); 5] = [
    (I32, Registers::NEXT),
    (I64, Registers::FRM),
    (I64, Registers::STK),
    (I32, Registers::PRI),
    (I32, Registers::ALT),
];

fn load_registers(b: &mut FunctionBuilder, from: Value) -> [Value; 5] {
    REGISTERS.map(|(kind, offset)| b.ins().load(kind, TRUSTED, from, offset))
}

pub fn store_registers(b: &mut FunctionBuilder, to: Value, state: &[Value]) {
    for (&value, (_, offset)) in state.iter().zip(REGISTERS) {
        b.ins().store(TRUSTED, value, to, offset);
    }
}

pub fn enter(context: &mut FunctionBuilderContext, config: TargetFrontendConfig) -> Function {
    let signature = host_signature(&[I64, I64, I64]);
    build(signature, context, config, |b, parameters| {
        let &[data, state, code] = parameters else {
            unreachable!("the signature has three parameters")
        };
        let [next, frm, stk, pri, alt] = load_registers(b, state);
        let signature = b.import_signature(baseline_signature());
        let arguments = [data, frm, stk, pri, alt, next];
        let call = b.ins().call_indirect(signature, code, &arguments);
        let results = b.inst_results(call).to_vec();
        store_registers(b, state, &results);
        b.ins().return_(&[]);
    })
}

pub fn callback(
    jit: &Jit,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
) -> Function {
    let mut signature = host_signature(&[I64, I32, I64, I64]);
    signature.returns.push(AbiParam::new(I32));
    build(signature.clone(), context, config, |b, parameters| {
        let jit = b.ins().iconst(I64, &raw const *jit as i64);
        let function = runtime::callback as *const () as i64;
        let function = b.ins().iconst(I64, function);
        let signature = b.import_signature(signature);
        let arguments = [&[jit], &parameters[1..]].concat();
        let call = b.ins().call_indirect(signature, function, &arguments);
        let error = b.inst_results(call)[0];
        b.ins().return_(&[error]);
    })
}

fn call_from_stack(
    b: &mut FunctionBuilder,
    jit: &Jit,
    address: u32,
    data: Value,
    frm: Value,
    stk: Value,
) -> (Value, Value) {
    let top = b.ins().iadd(data, stk);
    let caller = b.ins().ireduce(I32, frm);
    let mut passed = vec![data, b.ins().iadd_imm_s(stk, -CELL as i64)];
    b.ins().store(TRUSTED, caller, top, -CELL);
    for argument in 0..jit.passed_arguments(address) {
        passed.push(b.ins().load(I32, TRUSTED, top, (2 + argument) * CELL));
    }
    emit_call(b, address, &passed)
}

pub fn entry(
    jit: &Jit,
    number: usize,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
) -> Function {
    let mut signature = host_signature(&[I64, I64, I64]);
    signature.returns.push(AbiParam::new(I64));
    build(signature, context, config, |b, parameters| {
        let address = jit.entered[number].address;
        let (value, error) =
            call_from_stack(b, jit, address, parameters[0], parameters[1], parameters[2]);
        let (value, error) = (b.ins().uextend(I64, value), b.ins().uextend(I64, error));
        let error = b.ins().ishl_imm_u(error, 32);
        let result = b.ins().bor(value, error);
        b.ins().return_(&[result]);
    })
}

fn return_left(b: &mut FunctionBuilder, jit: &Jit, error: Value) {
    let (left, ahead) = (b.create_block(), b.create_block());
    b.set_cold_block(left);
    let is_left = b.ins().icmp_imm_s(IntCC::Equal, error, runtime::LEFT as i64);
    b.ins().brif(is_left, left, &[], ahead, &[]);
    b.seal_block(left);
    b.switch_to_block(left);

    let from = b.ins().iconst(I64, &raw const jit.left as i64);
    let state = load_registers(b, from);
    b.ins().return_(&state);
    b.seal_block(ahead);
    b.switch_to_block(ahead);
}

pub fn adapter(
    jit: &Jit,
    address: u32,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
) -> Function {
    build(baseline_signature(), context, config, |b, parameters| {
        let &[data, frm, stk, ..] = parameters else {
            unreachable!("the signature has six parameters")
        };
        let (value, error) = call_from_stack(b, jit, address, data, frm, stk);
        if jit.linked.contains(&address) {
            return_left(b, jit, error);
        }
        let top = b.ins().iadd(data, stk);
        let [frm, next, size] =
            [-CELL, 0, CELL].map(|offset| b.ins().load(I32, TRUSTED, top, offset));
        let frm = b.ins().uextend(I64, frm);
        let size = b.ins().sextend(I64, size);
        let freed = b.ins().iadd(stk, size);
        let stk = b.ins().iadd_imm_s(freed, 2 * CELL as i64);
        let failure = b.ins().bnot(error);
        let next = b.ins().select(error, failure, next);
        let zero = b.ins().iconst(I32, 0);
        b.ins().return_(&[next, frm, stk, value, zero]);
    })
}
