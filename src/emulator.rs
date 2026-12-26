use std::mem;
use std::ops::Range;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::Opcode;

use crate::amx::{error, CELL, STACK_MARGIN};
use crate::jit::Jit;
use crate::opcode::{case_table, decode_instruction, BlockOp, Control, Mem, Op, Reg, Source};
use crate::runtime::{self, Registers};

struct Emulator<'a> {
    jit: *mut Jit,
    state: &'a mut Registers,
}

pub unsafe fn run(jit: *mut Jit, state: &mut Registers, function: Range<u32>, limit: u32) -> u32 {
    let mut emulator = Emulator { jit, state };
    let mut steps = Vec::new();
    let mut count = 0;
    while count < limit
        && function.contains(&(emulator.state.next as u32))
        && (*jit).code_for(emulator.state.next).is_none()
    {
        let address = emulator.state.next as u32;
        steps.clear();
        let Some(next) = decode_instruction(&(*jit).host.script.code, address, &mut steps) else {
            break;
        };
        count += 1;
        emulator.state.next = next as i32;
        for step in &steps {
            if let Err(error) = emulator.operate(step.op) {
                (*jit).failed = Registers { next: next as i32, ..*emulator.state };
                emulator.state.next = !error;
                return count;
            }
        }
        if steps.iter().any(|step| leaves(step.op)) {
            break;
        }
    }
    count
}

fn leaves(op: Op) -> bool {
    matches!(
        op,
        Op::Call(_)
            | Op::CallPri
            | Op::Return { .. }
            | Op::JumpPri
            | Op::StoreControl(Control::Instruction)
            | Op::Halt(_)
    )
}

fn value_of(result: u64) -> Result<i32, i32> {
    match (result >> 32) as i32 {
        0 => Ok(result as i32),
        error => Err(error),
    }
}

impl Emulator<'_> {
    unsafe fn operate(&mut self, op: Op) -> Result<(), i32> {
        match op {
            Op::Nop | Op::Break => Ok(()),
            Op::Set(reg, source) => {
                *self.reg(reg) = self.source(source);
                Ok(())
            }
            Op::Exchange => {
                mem::swap(&mut self.state.pri, &mut self.state.alt);
                Ok(())
            }
            Op::Store(cell, source) => {
                let value = self.source(source);
                self.write_cell(cell, value)
            }
            Op::Add(cell, amount) => {
                self.write_cell(cell, self.read_cell(cell).wrapping_add(amount))
            }
            _ => self.use_stack(op),
        }
    }

    unsafe fn use_stack(&mut self, op: Op) -> Result<(), i32> {
        match op {
            Op::Push(source) => {
                let value = self.source(source);
                self.push(value);
            }
            Op::Pop(reg) => *self.reg(reg) = self.pop(),
            Op::Swap(reg) => {
                let top = self.read(self.state.stk);
                let value = mem::replace(self.reg(reg), top);
                self.write(self.state.stk, value);
            }
            Op::FreeStack(bytes) => self.state.stk += bytes as i64,
            Op::MoveStack(bytes) => return self.move_stack(bytes),
            Op::MoveHeap(bytes) => return self.move_heap(bytes),
            Op::Proc => return self.start(),
            _ => return self.compute(op),
        }
        Ok(())
    }

    unsafe fn compute(&mut self, op: Op) -> Result<(), i32> {
        let Registers { pri, alt, .. } = *self.state;
        match op {
            Op::SignExtend(reg) => *self.reg(reg) |= *self.reg(reg) as i8 as i32,
            Op::Binary(opcode, reg) => {
                self.state.pri = binary(opcode, *self.reg(reg), *self.reg(reg.other()));
            }
            Op::BinaryConst(opcode, reg, constant) => {
                *self.reg(reg) = binary(opcode, *self.reg(reg), constant);
            }
            Op::IndexAddress(shift) => {
                self.state.pri = alt.wrapping_add(pri.wrapping_shl(shift as u32));
            }
            Op::Compare(condition) => self.state.pri = compare(condition, pri, alt) as i32,
            Op::EqualsConst(reg, constant) => self.state.pri = (*self.reg(reg) == constant) as i32,
            _ => return self.check(op),
        }
        Ok(())
    }

    unsafe fn check(&mut self, op: Op) -> Result<(), i32> {
        match op {
            Op::Divide { divisor, signed } => {
                let (value, by) = (*self.reg(divisor.other()), *self.reg(divisor));
                (self.state.pri, self.state.alt) = divide(value, by, signed)?;
                Ok(())
            }
            Op::Bounds(limit) if self.state.pri as u32 > limit as u32 => Err(error::BOUNDS),
            Op::Bounds(_) => Ok(()),
            _ => self.follow(op),
        }
    }

    unsafe fn follow(&mut self, op: Op) -> Result<(), i32> {
        match op {
            Op::LoadRef(reg, cell) => {
                *self.reg(reg) = self.load_ref(self.read_cell(cell))?;
                Ok(())
            }
            Op::StoreRef(cell, reg) => {
                let value = *self.reg(reg);
                self.store_ref(self.read_cell(cell), value)
            }
            Op::AddIndirect(amount) => {
                let address = self.state.pri;
                self.store_ref(address, self.load_ref(address)?.wrapping_add(amount))
            }
            _ => self.access(op),
        }
    }

    unsafe fn access(&mut self, op: Op) -> Result<(), i32> {
        let Registers { pri, alt, .. } = *self.state;
        match op {
            Op::LoadIndirect(bytes) => {
                self.state.pri = self.load(pri, bytes)?;
                Ok(())
            }
            Op::StoreIndirect(bytes) => self.store(alt, pri, bytes),
            Op::OnBlock(kind, bytes) => self.work_on_block(kind, bytes),
            _ => self.go(op),
        }
    }

    unsafe fn go(&mut self, op: Op) -> Result<(), i32> {
        let Registers { pri, alt, .. } = *self.state;
        match op {
            Op::Jump(target) => self.state.next = target as i32,
            Op::JumpPri => self.state.next = pri,
            Op::Branch(condition, target) => self.branch(compare(condition, pri, alt), target),
            Op::BranchZero(condition, target) => self.branch(compare(condition, pri, 0), target),
            Op::Switch(table) => self.switch(table),
            Op::Halt(0) => self.state.next = 0,
            Op::Halt(error) => return Err(error),
            _ => return self.call(op),
        }
        Ok(())
    }

    unsafe fn call(&mut self, op: Op) -> Result<(), i32> {
        match op {
            Op::Call(target) => self.push_and_go(target as i32),
            Op::CallPri => self.push_and_go(self.state.pri),
            Op::Return { frees_arguments } => self.go_back(frees_arguments),
            Op::LoadControl(register) => self.state.pri = self.load_control(register),
            Op::StoreControl(register) => self.store_control(register),
            Op::Native(native) => return self.call_native(native),
            Op::NativePri => return self.call_native(self.state.pri),
            op => unreachable!("no instruction is {op:?}"),
        }
        Ok(())
    }
}

impl Emulator<'_> {
    unsafe fn move_stack(&mut self, bytes: i32) -> Result<(), i32> {
        self.state.alt = self.state.stk as i32;
        self.state.stk += bytes as i64;
        if bytes < 0 {
            return self.check_heap(self.heap());
        }
        let is_low = self.state.stk as i32 > (*self.jit).host.script.stack_top;
        if is_low {
            Err(error::STACK_LOW)
        } else {
            Ok(())
        }
    }

    unsafe fn move_heap(&mut self, bytes: i32) -> Result<(), i32> {
        let amx = (*self.jit).host.amx;
        let before = self.heap();
        let after = before.wrapping_add(bytes);
        if bytes > 0 {
            self.check_heap(after)?;
        } else if after < (*amx).hlw {
            return Err(error::HEAP_LOW);
        }
        (*amx).hea = after;
        self.state.alt = before;
        Ok(())
    }

    unsafe fn work_on_block(&mut self, kind: BlockOp, bytes: i32) -> Result<(), i32> {
        let Registers { pri, alt, .. } = *self.state;
        match kind {
            BlockOp::Copy => value_of(runtime::copy_block(self.jit, pri, alt, bytes)).map(drop),
            BlockOp::Fill => value_of(runtime::fill_block(self.jit, pri, alt, bytes)).map(drop),
            BlockOp::Compare => {
                self.state.pri = value_of(runtime::compare_blocks(self.jit, pri, alt, bytes))?;
                Ok(())
            }
        }
    }

    fn branch(&mut self, is_taken: bool, target: u32) {
        if is_taken {
            self.state.next = target as i32;
        }
    }

    unsafe fn switch(&mut self, table: u32) {
        let table = case_table(&(*self.jit).host.script.code, table).expect("it was decoded");
        let found = table.cases.iter().find(|(value, _)| *value == self.state.pri);
        self.state.next = found.map_or(table.default, |(_, target)| *target) as i32;
    }

    unsafe fn push_and_go(&mut self, target: i32) {
        self.push(self.state.next);
        self.state.next = target;
    }

    unsafe fn start(&mut self) -> Result<(), i32> {
        self.push(self.state.frm as i32);
        self.state.frm = self.state.stk;
        self.check_heap(self.heap())
    }

    unsafe fn go_back(&mut self, frees_arguments: bool) {
        self.state.frm = self.pop() as u32 as i64;
        self.state.next = self.pop();
        if frees_arguments {
            let bytes = self.pop();
            self.state.stk += bytes as i64;
        }
    }

    unsafe fn call_native(&mut self, native: i32) -> Result<(), i32> {
        let Registers { next, stk, frm, .. } = *self.state;
        let result = runtime::native_by_index(self.jit, native, stk as i32, frm as i32, next);
        self.state.pri = value_of(result)?;
        Ok(())
    }
}

impl Emulator<'_> {
    fn reg(&mut self, reg: Reg) -> &mut i32 {
        match reg {
            Reg::Pri => &mut self.state.pri,
            Reg::Alt => &mut self.state.alt,
        }
    }

    unsafe fn read(&self, address: i64) -> i32 {
        ((*self.jit).host.data.offset(address as isize) as *const i32).read_unaligned()
    }

    unsafe fn write(&mut self, address: i64, value: i32) {
        ((*self.jit).host.data.offset(address as isize) as *mut i32).write_unaligned(value);
    }

    unsafe fn push(&mut self, value: i32) {
        self.state.stk -= CELL as i64;
        self.write(self.state.stk, value);
    }

    unsafe fn pop(&mut self) -> i32 {
        let value = self.read(self.state.stk);
        self.state.stk += CELL as i64;
        value
    }

    unsafe fn source(&mut self, source: Source) -> i32 {
        match source {
            Source::Reg(reg) => *self.reg(reg),
            Source::Const(value) => value,
            Source::Cell(cell) => self.read_cell(cell),
            Source::Address(offset) => (self.state.frm + offset as i64) as i32,
        }
    }

    unsafe fn read_cell(&self, cell: Mem) -> i32 {
        match cell {
            Mem::Frame(offset) => self.read(self.state.frm + offset as i64),
            Mem::Data(address) => match (*self.jit).host.code_index(address) {
                Some(index) => (&(*self.jit).host.script.code)[index],
                None => self.read(address as i64),
            },
        }
    }

    unsafe fn write_cell(&mut self, cell: Mem, value: i32) -> Result<(), i32> {
        match cell {
            Mem::Frame(offset) => self.write(self.state.frm + offset as i64, value),
            Mem::Data(address) => self.store_ref(address, value)?,
        }
        Ok(())
    }

    unsafe fn load_ref(&self, address: i32) -> Result<i32, i32> {
        if (*self.jit).host.script.is_data(address) {
            return Ok(self.read(address as i64));
        }
        value_of(runtime::load_outside(self.jit, address))
    }

    unsafe fn store_ref(&mut self, address: i32, value: i32) -> Result<(), i32> {
        if (*self.jit).host.script.is_data(address) {
            self.write(address as i64, value);
            return Ok(());
        }
        value_of(runtime::store_outside(self.jit, address, value)).map(drop)
    }

    unsafe fn load(&self, address: i32, bytes: i32) -> Result<i32, i32> {
        if !(*self.jit).host.script.is_data(address) {
            return Err(error::MEMORY);
        }
        let cell = (*self.jit).host.cell(address);
        Ok(match bytes {
            1 => (cell as *const u8).read() as i32,
            2 => (cell as *const u16).read_unaligned() as i32,
            _ => cell.read_unaligned(),
        })
    }

    unsafe fn store(&mut self, address: i32, value: i32, bytes: i32) -> Result<(), i32> {
        if !(*self.jit).host.script.is_data(address) {
            return Err(error::MEMORY);
        }
        let cell = (*self.jit).host.cell(address);
        match bytes {
            1 => (cell as *mut u8).write(value as u8),
            2 => (cell as *mut u16).write_unaligned(value as u16),
            _ => cell.write_unaligned(value),
        }
        Ok(())
    }

    unsafe fn heap(&self) -> i32 {
        (*(*self.jit).host.amx).hea
    }

    fn check_heap(&self, heap: i32) -> Result<(), i32> {
        let is_full = heap > (self.state.stk as i32).wrapping_sub(STACK_MARGIN);
        if is_full {
            Err(error::STACK)
        } else {
            Ok(())
        }
    }

    unsafe fn load_control(&self, register: Control) -> i32 {
        let host = &(*self.jit).host;
        match register {
            Control::Code => host.script.code_offset,
            Control::Data => host.script.data_offset,
            Control::Heap => self.heap(),
            Control::StackTop => host.script.stack_top,
            Control::Stack => self.state.stk as i32,
            Control::Frame => self.state.frm as i32,
            Control::Instruction => self.state.next,
            Control::Flags => (*host.amx).flags,
        }
    }

    unsafe fn store_control(&mut self, register: Control) {
        let value = self.state.pri;
        match register {
            Control::Heap => (*(*self.jit).host.amx).hea = value,
            Control::Stack => self.state.stk = value as u32 as i64,
            Control::Frame => self.state.frm = value as u32 as i64,
            Control::Instruction => self.state.next = value,
            _ => {}
        }
    }
}

fn binary(opcode: Opcode, left: i32, right: i32) -> i32 {
    match opcode {
        Opcode::Iadd => left.wrapping_add(right),
        Opcode::Isub => left.wrapping_sub(right),
        Opcode::Imul => left.wrapping_mul(right),
        Opcode::Band => left & right,
        Opcode::Bor => left | right,
        Opcode::Bxor => left ^ right,
        _ => shift(opcode, left, right as u32),
    }
}

fn shift(opcode: Opcode, value: i32, bits: u32) -> i32 {
    match opcode {
        Opcode::Ishl => value.wrapping_shl(bits),
        Opcode::Ushr => (value as u32).wrapping_shr(bits) as i32,
        Opcode::Sshr => value.wrapping_shr(bits),
        _ => unreachable!("no instruction is {opcode}"),
    }
}

fn compare(condition: IntCC, left: i32, right: i32) -> bool {
    let unsigned = condition.unsigned();
    let order =
        if condition == unsigned { (left as u32).cmp(&(right as u32)) } else { left.cmp(&right) };
    match unsigned {
        IntCC::Equal => order.is_eq(),
        IntCC::NotEqual => order.is_ne(),
        IntCC::UnsignedLessThan => order.is_lt(),
        IntCC::UnsignedLessThanOrEqual => order.is_le(),
        IntCC::UnsignedGreaterThan => order.is_gt(),
        _ => order.is_ge(),
    }
}

fn divide(value: i32, by: i32, is_signed: bool) -> Result<(i32, i32), i32> {
    if by == 0 {
        return Err(error::DIVIDE);
    }
    if !is_signed {
        let (value, by) = (value as u32, by as u32);
        return Ok(((value / by) as i32, (value % by) as i32));
    }
    let (quotient, remainder) = (value.wrapping_div(by), value.wrapping_rem(by));
    let is_above = remainder != 0 && (remainder ^ by) < 0;
    Ok(if is_above { (quotient - 1, remainder + by) } else { (quotient, remainder) })
}
