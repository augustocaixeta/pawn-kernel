use std::collections::HashMap;
use std::ops::Range;

use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{
    AbiParam, Block, Inst, InstBuilder, InstructionData, MemFlagsData, Opcode, Signature, Type,
    Value, ValueDef,
};
use cranelift_frontend::{FunctionBuilder, Variable};

use super::control::Exit;
use super::memory::{Facts, FloatCells, Location, Slot};
use super::SERVER_CALL_CONV;
use crate::amx::Amx;
use crate::analysis::Program;
use crate::jit::Jit;
use crate::opcode::{Op, Reg, Step};

pub const TRUSTED: MemFlagsData = MemFlagsData::trusted();

pub struct Frame {
    pub pri: Variable,
    pub alt: Variable,
    pub stk: Location,
    pub frm: Location,
    pub reserved: Range<i32>,
    pub slots: HashMap<i32, Slot>,
    pub labels: HashMap<u32, Block>,
    pub outside: Vec<u32>,
    pub trap: Block,
    pub callee_failed: Block,
    pub arguments: HashMap<Location, Value>,
    pub changes: Option<Value>,
    pub exit: Exit,
}

impl Frame {
    pub fn new(b: &mut FunctionBuilder, frm: Location, exit: Exit) -> Self {
        let mut cold_block = |parameters: &[Type]| {
            let block = b.create_block();
            b.set_cold_block(block);
            for &kind in parameters {
                b.append_block_param(block, kind);
            }
            block
        };
        let (trap, callee_failed) = (cold_block(&[I32, I32, I64, I64]), cold_block(&[I32; 5]));
        Self {
            pri: b.declare_var(I32),
            alt: b.declare_var(I32),
            stk: frm,
            frm,
            reserved: 0..0,
            slots: HashMap::new(),
            labels: HashMap::new(),
            outside: Vec::new(),
            trap,
            callee_failed,
            arguments: HashMap::new(),
            changes: None,
            exit,
        }
    }
}

pub struct Translator<'a, 'b> {
    pub jit: &'a Jit,
    pub program: Option<&'a Program>,
    pub b: FunctionBuilder<'b>,
    pub data: Value,
    pub frame: Frame,
    pub facts: Facts,
    pub floats: FloatCells,
    pub chain: Vec<u32>,
    pub float_compares: HashMap<Value, (Value, Value)>,
}

impl<'a, 'b> Translator<'a, 'b> {
    pub fn new(
        jit: &'a Jit,
        program: Option<&'a Program>,
        mut b: FunctionBuilder<'b>,
        parameters: &[Value],
        floats: FloatCells,
    ) -> Self {
        let frame = Frame::new(&mut b, Location::stack(parameters[1]), Exit::Optimized);
        Self {
            jit,
            program,
            b,
            data: parameters[0],
            frame,
            facts: Facts::default(),
            floats,
            chain: Vec::new(),
            float_compares: HashMap::new(),
        }
    }

    pub fn is_baseline(&self) -> bool {
        matches!(self.frame.exit, Exit::Baseline { .. })
    }

    pub fn int(&mut self, value: i32) -> Value {
        self.b.ins().iconst(I32, value as u32 as i64)
    }

    pub fn pointer<T>(&mut self, pointer: *const T) -> Value {
        self.b.ins().iconst(I64, pointer as i64)
    }

    pub fn definition(&self, value: Value) -> Option<Inst> {
        let dfg = &self.b.func.dfg;
        match dfg.value_def(dfg.resolve_aliases(value)) {
            ValueDef::Result(inst, _) => Some(inst),
            _ => None,
        }
    }

    pub fn constant(&self, value: Value) -> Option<i32> {
        match self.b.func.dfg.insts[self.definition(value)?] {
            InstructionData::UnaryImm { opcode: Opcode::Iconst, imm } => Some(imm.bits() as i32),
            _ => None,
        }
    }

    pub fn get(&mut self, reg: Reg) -> Value {
        self.b.use_var(match reg {
            Reg::Pri => self.frame.pri,
            Reg::Alt => self.frame.alt,
        })
    }

    pub fn set(&mut self, reg: Reg, value: Value) {
        let variable = match reg {
            Reg::Pri => self.frame.pri,
            Reg::Alt => self.frame.alt,
        };
        self.b.def_var(variable, value);
    }

    pub fn cold_block(&mut self) -> Block {
        let block = self.b.create_block();
        self.b.set_cold_block(block);
        block
    }

    pub fn begin(&mut self, block: Block) {
        self.b.seal_block(block);
        self.b.switch_to_block(block);
    }

    pub fn leave_if(&mut self, condition: Value, leave: impl FnOnce(&mut Self)) {
        let (away, ahead) = (self.cold_block(), self.b.create_block());
        self.b.ins().brif(condition, away, &[], ahead, &[]);
        self.begin(away);
        leave(self);
        self.begin(ahead);
    }

    pub fn replace_if(
        &mut self,
        condition: Value,
        value: Value,
        find: impl FnOnce(&mut Self) -> Value,
    ) -> Value {
        let (away, ahead) = (self.cold_block(), self.b.create_block());
        let result = self.b.append_block_param(ahead, I32);
        self.b.ins().brif(condition, away, &[], ahead, &[value.into()]);
        self.begin(away);
        let found = find(self);
        self.b.ins().jump(ahead, &[found.into()]);
        self.begin(ahead);
        result
    }

    pub fn trap_if(&mut self, condition: Value, error: i32, next: u32) {
        self.leave_if(condition, |t| {
            let error = t.int(error);
            t.trap(error, next);
        });
    }

    pub fn trap_on(&mut self, error: Value, next: u32) {
        self.leave_if(error, |t| t.trap(error, next));
    }

    pub fn trap(&mut self, error: Value, next: u32) {
        self.show_locals();
        let next = self.int(next as i32);
        let (frm, stk) =
            (self.wide_address_of(self.frame.frm), self.wide_address_of(self.frame.stk));
        self.b.ins().jump(self.frame.trap, &[error, next, frm, stk].map(Into::into));
    }

    pub fn call_runtime(&mut self, function: *const (), arguments: &[Value]) -> (Value, Value) {
        let (function, jit) = (self.pointer(function), self.pointer(self.jit));
        let result = self.call_host(function, &[&[jit], arguments].concat(), I64);
        let value = self.b.ins().ireduce(I32, result);
        let error = self.b.ins().ushr_imm_u(result, 32);
        (value, self.b.ins().ireduce(I32, error))
    }

    pub fn call_host(&mut self, function: Value, arguments: &[Value], result: Type) -> Value {
        let mut signature = Signature::new(SERVER_CALL_CONV);
        for &argument in arguments {
            signature.params.push(AbiParam::new(self.b.func.dfg.value_type(argument)));
        }
        signature.returns.push(AbiParam::new(result));
        let signature = self.b.import_signature(signature);
        let call = self.b.ins().call_indirect(signature, function, arguments);
        self.b.inst_results(call)[0]
    }

    pub fn load_field(&mut self, offset: usize) -> Value {
        let amx = self.pointer(self.jit.host.amx);
        self.b.ins().load(I32, TRUSTED, amx, offset as i32)
    }

    pub fn store_field(&mut self, offset: usize, value: Value) {
        let amx = self.pointer(self.jit.host.amx);
        self.b.ins().store(TRUSTED, value, amx, offset as i32);
    }

    pub fn operate(&mut self, step: Step) {
        match step.op {
            Op::Set(reg, source) => {
                let value = self.source(source);
                self.set(reg, value);
            }
            Op::Push(source) => {
                let value = self.source(source);
                self.push(value);
            }
            Op::Store(cell, source) => {
                let value = self.source(source);
                self.write_cell(cell, value, step.next);
            }
            Op::Add(cell, amount) => {
                let value = self.read_cell(cell);
                let sum = self.b.ins().iadd_imm_s(value, amount as i64);
                self.write_cell(cell, sum, step.next);
            }
            Op::Exchange => {
                let (pri, alt) = (self.get(Reg::Pri), self.get(Reg::Alt));
                self.set(Reg::Pri, alt);
                self.set(Reg::Alt, pri);
            }
            Op::Pop(reg) => {
                let value = self.pop();
                self.set(reg, value);
            }
            Op::Swap(reg) => {
                let (top, value) = (self.read(self.frame.stk), self.get(reg));
                self.write(self.frame.stk, value);
                self.set(reg, top);
            }
            _ => self.access(step),
        }
    }
}

pub mod field {
    use std::mem::offset_of;

    use super::Amx;

    pub const CIP: usize = offset_of!(Amx, cip);
    pub const FRM: usize = offset_of!(Amx, frm);
    pub const HEA: usize = offset_of!(Amx, hea);
    pub const HLW: usize = offset_of!(Amx, hlw);
    pub const STK: usize = offset_of!(Amx, stk);
    pub const FLAGS: usize = offset_of!(Amx, flags);
    pub const ERROR: usize = offset_of!(Amx, error);
}
