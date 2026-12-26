use cranelift_codegen::ir::condcodes::{CondCode, FloatCC, IntCC};
use cranelift_codegen::ir::types::{F32, F32X4, F64, I32, I32X4, I8};
use cranelift_codegen::ir::{InstBuilder, InstructionData, MemFlagsData, Opcode, Type, Value};

use super::memory::{AddressRange, Operand};
use super::translator::Translator;
use crate::amx::{error, CELL};
use crate::opcode::{Op, Reg, Step};
use crate::runtime;

impl Translator<'_, '_> {
    pub fn compute(&mut self, step: Step) {
        let (reg, value) = match step.op {
            Op::SignExtend(reg) => {
                let value = self.get(reg);
                let byte = self.b.ins().ireduce(I8, value);
                let extended = self.b.ins().sextend(I32, byte);
                (reg, self.b.ins().bor(value, extended))
            }
            Op::Binary(opcode, reg) => {
                let (left, right) = (self.get(reg), self.get(reg.other()));
                (Reg::Pri, self.binary(opcode, left, right))
            }
            Op::BinaryConst(opcode, reg, constant) => {
                let (value, constant) = (self.get(reg), self.int(constant));
                (reg, self.binary(opcode, value, constant))
            }
            Op::IndexAddress(shift) => {
                let (base, index, shift) =
                    (self.get(Reg::Alt), self.get(Reg::Pri), self.int(shift));
                let index = self.binary(Opcode::Ishl, index, shift);
                (Reg::Pri, self.binary(Opcode::Iadd, base, index))
            }
            Op::Compare(condition) => {
                let bit = self.compare_registers(condition);
                (Reg::Pri, self.b.ins().uextend(I32, bit))
            }
            Op::EqualsConst(reg, constant) => {
                let (value, constant) = (self.get(reg), self.int(constant));
                let bit = self.compare(IntCC::Equal, value, constant);
                (Reg::Pri, self.b.ins().uextend(I32, bit))
            }
            Op::Divide { divisor, signed } => return self.divide(divisor, signed, step.next),
            op => unreachable!("{op:?} is translated elsewhere"),
        };
        self.set(reg, value);
    }

    fn binary(&mut self, opcode: Opcode, left: Value, right: Value) -> Value {
        let operand = self.constant(right).map_or(Operand::Value(right), Operand::Const);
        let key = (opcode, left, operand);
        if let Some(&result) = self.facts.results.get(&key) {
            return result;
        }

        let result = self.emit_binary(opcode, left, right);
        if let Some(range) = self.range_after(opcode, left, right) {
            self.facts.ranges.insert(result, range);
        }
        self.facts.results.insert(key, result);
        result
    }

    fn emit_binary(&mut self, opcode: Opcode, left: Value, right: Value) -> Value {
        match (opcode, self.constant(left), self.constant(right)) {
            (Opcode::Iadd, Some(left), Some(right)) => self.int(left.wrapping_add(right)),
            (Opcode::Ishl, Some(left), Some(right)) => self.int(left.wrapping_shl(right as u32)),
            _ => {
                let (inst, dfg) = self.b.ins().Binary(opcode, I32, left, right);
                dfg.first_result(inst)
            }
        }
    }

    fn range_after(&self, opcode: Opcode, left: Value, right: Value) -> Option<AddressRange> {
        let range = self.range_of(left)?;
        match opcode {
            Opcode::Iadd => range.plus(self.range_of(right)?),
            Opcode::Ishl => range.shifted(self.constant(right)?),
            _ => None,
        }
    }

    pub fn check_bounds(&mut self, limit: i32, next: u32) {
        let index = self.get(Reg::Pri);
        let limit = limit as u32;
        let range = self.range_of(index);
        if !range.is_some_and(|range| range.is_index_up_to(limit)) {
            let ins = self.b.ins();
            let is_over = ins.icmp_imm_u(IntCC::UnsignedGreaterThan, index, limit as i64);
            self.trap_if(is_over, error::BOUNDS, next);
            self.facts.ranges.insert(index, AddressRange::up_to(index, limit));
        }
    }

    pub fn compare_registers(&mut self, condition: IntCC) -> Value {
        let (pri, alt) = (self.get(Reg::Pri), self.get(Reg::Alt));
        self.compare(condition, pri, alt)
    }

    pub fn compare(&mut self, condition: IntCC, left: Value, right: Value) -> Value {
        let (floats, float_condition) = if self.constant(right) == Some(0) {
            (self.float_compares.get(&left), condition)
        } else if self.constant(left) == Some(0) {
            (self.float_compares.get(&right), condition.swap_args())
        } else {
            (None, condition)
        };
        match (floats, as_float_condition(float_condition)) {
            (Some(&(left, right)), Some(condition)) => self.b.ins().fcmp(condition, left, right),
            _ => self.b.ins().icmp(condition, left, right),
        }
    }

    fn divide(&mut self, divisor: Reg, is_signed: bool, next: u32) {
        let (value, by) = (self.get(divisor.other()), self.get(divisor));
        let constant = self.constant(by);
        if constant.is_none_or(|by| by == 0) {
            let is_zero = self.b.ins().icmp_imm_s(IntCC::Equal, by, 0);
            self.trap_if(is_zero, error::DIVIDE, next);
        }

        let (quotient, remainder) = match constant {
            _ if !is_signed => (self.b.ins().udiv(value, by), self.b.ins().urem(value, by)),
            Some(by) if by > 0 && by.count_ones() == 1 => (
                self.b.ins().sshr_imm_u(value, by.trailing_zeros() as i64),
                self.b.ins().band_imm_u(value, by as i64 - 1),
            ),
            _ => self.divide_rounding_down(value, by),
        };
        self.set(Reg::Pri, quotient);
        self.set(Reg::Alt, remainder);
    }

    /// `i32::MIN / -1` would fault, so dividing by -1 negates and divides by 1.
    fn divide_rounding_down(&mut self, value: Value, by: Value) -> (Value, Value) {
        let is_negation = self.b.ins().icmp_imm_s(IntCC::Equal, by, -1);
        let (negated, one) = (self.b.ins().ineg(value), self.int(1));
        let dividend = self.b.ins().select(is_negation, negated, value);
        let divisor = self.b.ins().select(is_negation, one, by);
        let quotient = self.b.ins().sdiv(dividend, divisor);
        let product = self.b.ins().imul(quotient, by);
        let remainder = self.b.ins().isub(value, product);
        let signs = self.b.ins().bxor(remainder, by);
        let differs = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, signs, 0);
        let is_inexact = self.b.ins().icmp_imm_s(IntCC::NotEqual, remainder, 0);
        let is_above = self.b.ins().band(differs, is_inexact);
        let below = self.b.ins().iadd_imm_s(quotient, -1);
        let other_sign = self.b.ins().iadd(remainder, by);
        (
            self.b.ins().select(is_above, below, quotient),
            self.b.ins().select(is_above, other_sign, remainder),
        )
    }
}

/// `floatcmp` answers -1 for NaN.
fn as_float_condition(condition: IntCC) -> Option<FloatCC> {
    Some(match condition {
        IntCC::Equal => FloatCC::Equal,
        IntCC::NotEqual => FloatCC::NotEqual,
        IntCC::SignedLessThan => FloatCC::UnorderedOrLessThan,
        IntCC::SignedLessThanOrEqual => FloatCC::UnorderedOrLessThanOrEqual,
        IntCC::SignedGreaterThan => FloatCC::GreaterThan,
        IntCC::SignedGreaterThanOrEqual => FloatCC::GreaterThanOrEqual,
        _ => return None,
    })
}

impl Translator<'_, '_> {
    pub fn bits(&mut self, float: Value) -> Value {
        self.bitcast(float, I32)
    }

    pub fn float(&mut self, cell: Value) -> Value {
        self.bitcast(cell, F32)
    }

    fn bitcast(&mut self, value: Value, kind: Type) -> Value {
        let source = self.bitcast_source(value);
        source.unwrap_or_else(|| self.b.ins().bitcast(kind, MemFlagsData::new(), value))
    }

    pub fn bitcast_source(&self, value: Value) -> Option<Value> {
        match self.b.func.dfg.insts[self.definition(value)?] {
            InstructionData::LoadNoOffset { opcode: Opcode::Bitcast, arg, .. } => Some(arg),
            _ => None,
        }
    }

    pub fn is_certain_float(&self, cell: Value) -> Option<bool> {
        match self.b.func.dfg.insts[self.definition(cell)?].opcode() {
            Opcode::Bitcast => Some(true),
            Opcode::Iconst
            | Opcode::Load
            | Opcode::Call
            | Opcode::CallIndirect
            | Opcode::Ireduce => None,
            _ => Some(false),
        }
    }
}

pub type Intrinsic = fn(&mut Translator, &[Value]) -> Value;

const INTRINSICS: [(&str, usize, Intrinsic); 12] = [
    ("float", 1, |t, cells| {
        let float = t.b.ins().fcvt_from_sint(F32, cells[0]);
        t.bits(float)
    }),
    ("floatadd", 2, |t, cells| t.float_binary(Opcode::Fadd, cells)),
    ("floatsub", 2, |t, cells| t.float_binary(Opcode::Fsub, cells)),
    ("floatmul", 2, |t, cells| t.float_binary(Opcode::Fmul, cells)),
    ("floatdiv", 2, |t, cells| t.float_binary(Opcode::Fdiv, cells)),
    ("floatcmp", 2, |t, cells| t.compare_floats(cells)),
    ("floatsqroot", 1, |t, cells| t.float_unary(cells, |t, float| t.b.ins().sqrt(float))),
    ("floatabs", 1, |t, cells| t.float_unary(cells, Translator::absolute)),
    ("floatfract", 1, |t, cells| t.float_unary(cells, Translator::fraction)),
    ("floatround", 2, |t, cells| t.round(cells)),
    ("min", 2, |t, cells| t.b.ins().smin(cells[0], cells[1])),
    ("max", 2, |t, cells| t.b.ins().smax(cells[0], cells[1])),
];

const NEEDS_SSE41: [&str; 2] = ["floatfract", "floatround"];

pub fn is_intrinsic(native: &str) -> bool {
    intrinsic(native).is_some()
}

fn intrinsic(native: &str) -> Option<(usize, Intrinsic)> {
    let &(name, count, intrinsic) = INTRINSICS.iter().find(|(name, ..)| *name == native)?;
    let is_supported = !NEEDS_SSE41.contains(&name) || is_x86_feature_detected!("sse4.1");
    is_supported.then_some((count, intrinsic))
}

impl Translator<'_, '_> {
    pub fn find_intrinsic(&self, native: i32, argument_bytes: i32) -> Option<(usize, Intrinsic)> {
        let name = self.jit.host.script.natives.get(native as usize)?;
        intrinsic(name).filter(|&(count, _)| count as i32 * CELL == argument_bytes)
    }

    fn float_unary(
        &mut self,
        cells: &[Value],
        operation: impl FnOnce(&mut Self, Value) -> Value,
    ) -> Value {
        let float = self.operand(cells[0]);
        let result = operation(self, float);
        self.bits(result)
    }

    fn float_binary(&mut self, opcode: Opcode, cells: &[Value]) -> Value {
        let (left, right) = (self.operand(cells[0]), self.operand(cells[1]));
        let (inst, dfg) = self.b.ins().Binary(opcode, F32, left, right);
        let result = dfg.first_result(inst);
        self.bits(result)
    }

    fn operand(&mut self, cell: Value) -> Value {
        self.floats.add_use(cell);
        self.float(cell)
    }

    /// `floatabs` keeps -0.0 and flips the sign of NaN.
    fn absolute(&mut self, float: Value) -> Value {
        let zero = self.b.ins().f32const(0.0);
        let ins = self.b.ins();
        let is_positive = ins.fcmp(FloatCC::GreaterThanOrEqual, float, zero);
        let negated = self.b.ins().fneg(float);
        self.b.ins().select(is_positive, float, negated)
    }

    fn fraction(&mut self, float: Value) -> Value {
        let whole = self.b.ins().trunc(float);
        self.b.ins().fsub(float, whole)
    }

    fn compare_floats(&mut self, cells: &[Value]) -> Value {
        let (left, right) = (self.operand(cells[0]), self.operand(cells[1]));
        let (above, below, same) = (self.int(1), self.int(-1), self.int(0));
        let is_above = self.b.ins().fcmp(FloatCC::GreaterThan, left, right);
        let is_same = self.b.ins().fcmp(FloatCC::Equal, left, right);
        let order = self.b.ins().select(is_above, above, below);
        let order = self.b.ins().select(is_same, same, order);
        self.float_compares.insert(order, (left, right));
        order
    }

    fn round(&mut self, cells: &[Value]) -> Value {
        let float = self.operand(cells[0]);
        let Some(method) = self.constant(cells[1]) else {
            let bits = self.bits(float);
            let function = runtime::round as *const ();
            return self.call_runtime(function, &[bits, cells[1]]).0;
        };
        let wide = self.b.ins().fpromote(F64, float);
        let whole = match method {
            1 => self.b.ins().floor(wide),
            2 => self.b.ins().ceil(wide),
            3 => self.b.ins().trunc(wide),
            _ => {
                let half = self.b.ins().f64const(0.5);
                let sum = self.b.ins().fadd(wide, half);
                self.b.ins().floor(sum)
            }
        };
        let whole = self.b.ins().fdemote(F32, whole);
        // What is out of range becomes `i32::MIN`, as in the native
        let vector = self.b.ins().scalar_to_vector(F32X4, whole);
        let cells = self.b.ins().x86_cvtt2dq(I32X4, vector);
        self.b.ins().extractlane(cells, 0)
    }
}
