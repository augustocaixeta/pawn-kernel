use std::collections::{HashMap, HashSet};

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{F32, I16X8, I32, I32X4, I64, I8};
use cranelift_codegen::ir::{InstBuilder, Opcode, Type, Value};
use cranelift_frontend::Variable;

use super::translator::{field, Translator, TRUSTED};
use crate::amx::{error, CELL, STACK_MARGIN};
use crate::opcode::{BlockOp, Mem, Op, Reg, Source, Step};
use crate::runtime;

const MAX_INLINE_BYTES: i32 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    pub base: Option<Value>,
    pub offset: i32,
}

impl Location {
    pub fn global(offset: i32) -> Self {
        Self { base: None, offset }
    }

    pub fn stack(address: Value) -> Self {
        Self { base: Some(address), offset: 0 }
    }

    pub fn plus(self, bytes: i32) -> Self {
        Self { offset: self.offset.wrapping_add(bytes), ..self }
    }
}

/// `origin + (index << shift)`, with an index up to `limit`.
#[derive(Clone, Copy, Debug)]
pub struct AddressRange {
    origin: Location,
    index: Option<Value>,
    shift: u32,
    limit: u32,
}

impl AddressRange {
    fn at(origin: Location) -> Self {
        Self { origin, index: None, shift: 0, limit: 0 }
    }

    pub fn up_to(index: Value, limit: u32) -> Self {
        Self { index: Some(index), limit, ..Self::at(Location::global(0)) }
    }

    fn last(self) -> i64 {
        self.origin.offset as i64 + ((self.limit as i64) << self.shift)
    }

    pub fn is_index_up_to(self, limit: u32) -> bool {
        self.origin.base.is_none() && self.origin.offset >= 0 && self.last() <= limit as i64
    }

    pub fn plus(self, other: Self) -> Option<Self> {
        let (range, fixed) = match other.index {
            None => (self, other),
            Some(_) => (other, self),
        };
        let base = match (range.origin.base, fixed.origin.base) {
            (Some(_), Some(_)) => return None,
            (base, other) => base.or(other),
        };
        let offset = range.origin.offset.checked_add(fixed.origin.offset)?;
        fixed.index.is_none().then_some(Self { origin: Location { base, offset }, ..range })
    }

    pub fn shifted(self, by: i32) -> Option<Self> {
        let by = u32::try_from(by).ok().filter(|by| by + self.shift < 31)?;
        let offset = self.origin.offset.checked_mul(1 << by)?;
        self.origin.base.is_none().then_some(Self {
            origin: Location::global(offset),
            shift: self.shift + by,
            ..self
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operand {
    Value(Value),
    Const(i32),
}

#[derive(Clone, Default)]
pub struct Facts {
    pub cells: HashMap<Location, Value>,
    pub unset: HashSet<i32>,
    pub results: HashMap<(Opcode, Value, Operand), Value>,
    pub ranges: HashMap<Value, AddressRange>,
    checked: HashSet<(Value, i32)>,
}

#[derive(Clone, Copy)]
pub struct Slot {
    variable: Variable,
    number: usize,
    is_float: bool,
}

/// Every pass numbers the cells in the same order.
#[derive(Default)]
pub struct FloatCells {
    known: HashSet<usize>,
    floats: HashSet<usize>,
    integers: HashSet<usize>,
    count: usize,
    sources: HashMap<Value, Vec<usize>>,
}

impl FloatCells {
    fn next(&mut self) -> (usize, bool) {
        self.count += 1;
        (self.count, self.known.contains(&self.count))
    }

    fn add_source(&mut self, value: Value, number: usize) {
        self.sources.entry(value).or_default().push(number);
    }

    pub fn add_use(&mut self, value: Value) {
        self.floats.extend(self.sources.get(&value).into_iter().flatten());
    }

    pub fn for_next_pass(self) -> Option<Self> {
        let found: HashSet<usize> = &self.floats - &self.integers;
        (!found.is_subset(&self.known))
            .then(|| Self { known: &found | &self.known, ..Self::default() })
    }
}

impl Translator<'_, '_> {
    pub fn address_of(&mut self, location: Location) -> Value {
        match location.base {
            None => self.int(location.offset),
            Some(base) => {
                let base = self.b.ins().ireduce(I32, base);
                self.b.ins().iadd_imm_s(base, location.offset as i64)
            }
        }
    }

    pub fn wide_address_of(&mut self, location: Location) -> Value {
        match location.base {
            Some(base) if location.offset == 0 => base,
            Some(base) => self.b.ins().iadd_imm_s(base, location.offset as i64),
            None => unreachable!("the stack always has a base"),
        }
    }

    fn host_base(&mut self, base: Option<Value>) -> Value {
        base.map_or(self.data, |base| self.b.ins().iadd(self.data, base))
    }

    pub fn host_address_of(&mut self, location: Location) -> Value {
        let base = self.host_base(location.base);
        self.b.ins().iadd_imm_s(base, location.offset as i64)
    }

    fn slot(&self, location: Location) -> Option<Slot> {
        let slot = self.frame.slots.get(&location.offset).copied();
        slot.filter(|_| location.base == self.frame.frm.base)
    }

    pub fn is_in_register(&self, location: Location) -> bool {
        self.slot(location).is_some()
    }

    pub fn new_slot(&mut self, location: Location, value: Option<Value>) {
        let (number, is_float) = self.floats.next();
        let slot = Slot {
            variable: self.b.declare_var(if is_float { F32 } else { I32 }),
            number,
            is_float,
        };
        self.frame.slots.insert(location.offset, slot);
        if let Some(value) = value {
            self.write(location, value);
        }
    }

    pub fn read(&mut self, location: Location) -> Value {
        let Some(slot) = self.slot(location) else {
            return self.load_cell(location);
        };
        let value = self.b.use_var(slot.variable);
        if slot.is_float {
            return self.bits(value);
        }
        self.floats.add_source(value, slot.number);
        value
    }

    pub fn write(&mut self, location: Location, value: Value) {
        let Some(slot) = self.slot(location) else {
            return self.store_cell(location, value);
        };
        self.facts.unset.remove(&location.offset);
        match self.is_certain_float(value) {
            Some(true) => drop(self.floats.floats.insert(slot.number)),
            Some(false) => drop(self.floats.integers.insert(slot.number)),
            None => {}
        }
        let value = if slot.is_float { self.float(value) } else { value };
        self.b.def_var(slot.variable, value);
    }

    pub fn write_frame(&mut self) {
        for (location, value) in self.unwritten_slots(|_| true) {
            self.store_cell(location, value);
        }
    }

    fn unwritten_slots(&mut self, is_part: impl Fn(i32) -> bool) -> Vec<(Location, Value)> {
        let frm = self.frame.frm.offset;
        let used = self.used_slots().into_iter().filter(|slot| is_part(slot.offset - frm));
        let mut slots: Vec<_> = used.map(|location| (location, self.read(location))).collect();
        slots.retain(|(location, value)| self.facts.cells.get(location) != Some(value));
        slots
    }

    pub fn read_frame(&mut self) {
        for location in self.used_slots() {
            let value = self.load_cell(location);
            self.write(location, value);
        }
    }

    fn used_slots(&self) -> Vec<Location> {
        let (top, unset) = (self.frame.stk.offset, &self.facts.unset);
        let slots = self.frame.slots.keys().copied();
        let mut offsets: Vec<i32> =
            slots.filter(|offset| *offset >= top && !unset.contains(offset)).collect();
        offsets.sort_unstable();
        offsets.into_iter().map(|offset| Location { offset, ..self.frame.frm }).collect()
    }

    pub fn write_link(&mut self, callee: Location, next: u32) -> (Value, Value) {
        let frm = self.wide_address_of(self.frame.frm);
        let link = self.b.ins().iconst(I64, (next as i64) << 32);
        let link = self.b.ins().bor(frm, link);
        let frame = self.host_address_of(callee);
        self.b.ins().store(TRUSTED, link, frame, 0);
        self.forget_cells(AddressRange::at(callee), 2 * CELL);
        (frame, link)
    }

    fn load_cell(&mut self, location: Location) -> Value {
        if let Some(&value) = self.facts.cells.get(&location) {
            return value;
        }
        let base = self.host_base(location.base);
        let value = self.load_bits(base, location.offset);
        self.facts.cells.insert(location, value);
        value
    }

    pub fn store_cell(&mut self, location: Location, value: Value) {
        let base = self.host_base(location.base);
        self.store_bits(value, base, location.offset);
        self.forget_cells(AddressRange::at(location), CELL);
        self.facts.cells.insert(location, value);
    }

    fn load_bits(&mut self, pointer: Value, offset: i32) -> Value {
        let (number, is_float) = self.floats.next();
        if is_float {
            let float = self.b.ins().load(F32, TRUSTED, pointer, offset);
            return self.bits(float);
        }
        let value = self.b.ins().load(I32, TRUSTED, pointer, offset);
        self.floats.add_source(value, number);
        value
    }

    fn store_bits(&mut self, value: Value, pointer: Value, offset: i32) {
        let value = self.bitcast_source(value).unwrap_or(value);
        self.b.ins().store(TRUSTED, value, pointer, offset);
    }

    /// The stack never overlaps the globals.
    fn forget_cells(&mut self, range: AddressRange, bytes: i32) {
        let base = range.origin.base;
        let (first, end) = (range.origin.offset as i64, range.last() + bytes as i64);
        self.facts.cells.retain(|cell, _| {
            if cell.base == base {
                let offset = cell.offset as i64;
                offset >= end || offset + CELL as i64 <= first
            } else {
                cell.base.is_some() != base.is_some()
            }
        });
    }

    pub fn read_cell(&mut self, cell: Mem) -> Value {
        match cell {
            Mem::Frame(offset) => self.read(self.frame.frm.plus(offset)),
            Mem::Data(address) => match self.jit.host.code_index(address) {
                Some(index) => self.load_code(index),
                None => self.load_cell(Location::global(address)),
            },
        }
    }

    pub fn write_cell(&mut self, cell: Mem, value: Value, next: u32) {
        match cell {
            Mem::Frame(offset) => self.write(self.frame.frm.plus(offset), value),
            Mem::Data(address) if self.jit.host.script.is_data(address) => {
                self.store_cell(Location::global(address), value)
            }
            Mem::Data(address) => self.write_outside(address, value, next),
        }
    }

    pub fn source(&mut self, source: Source) -> Value {
        match source {
            Source::Reg(reg) => self.get(reg),
            Source::Const(value) => self.int(value),
            Source::Cell(cell) => self.read_cell(cell),
            Source::Address(offset) => {
                let location = self.frame.frm.plus(offset);
                let address = self.address_of(location);
                self.facts.ranges.insert(address, AddressRange::at(location));
                address
            }
        }
    }

    pub fn push(&mut self, value: Value) {
        self.frame.stk = self.frame.stk.plus(-CELL);
        self.write(self.frame.stk, value);
    }

    pub fn pop(&mut self) -> Value {
        let value = self.read(self.frame.stk);
        self.frame.stk = self.frame.stk.plus(CELL);
        value
    }

    pub fn pushed_constant(&mut self) -> Option<i32> {
        let top = self.frame.stk;
        let value =
            if self.is_in_register(top) { self.read(top) } else { *self.facts.cells.get(&top)? };
        self.constant(value)
    }
}

impl Translator<'_, '_> {
    pub fn has_debugger(&self) -> bool {
        self.jit.host.script.has_symbols
    }

    pub fn show_locals(&mut self) {
        if self.has_debugger() {
            let slots = self.unwritten_slots(|offset| offset < 0);
            self.show(&slots);
        }
    }

    pub fn show_arguments(&mut self) {
        if self.has_debugger() {
            self.facts.cells.clear();
            let slots = self.unwritten_arguments();
            self.show(&slots);
        }
    }

    pub fn write_changed_arguments(&mut self) {
        if self.has_debugger() {
            for (location, value) in self.unwritten_arguments() {
                self.store_cell(location, value);
            }
        }
    }

    fn unwritten_arguments(&mut self) -> Vec<(Location, Value)> {
        self.facts.cells.extend(&self.frame.arguments);
        self.unwritten_slots(|offset| offset > 0)
    }

    fn show(&mut self, slots: &[(Location, Value)]) {
        let Some(&(lowest, _)) = slots.first() else {
            return;
        };
        let done = self.cold_block();
        if lowest.offset < self.frame.reserved.start {
            let (address, heap) = (self.address_of(lowest), self.load_field(field::HEA));
            let is_free = self.b.ins().icmp(IntCC::SignedGreaterThanOrEqual, address, heap);
            let ahead = self.cold_block();
            self.b.ins().brif(is_free, ahead, &[], done, &[]);
            self.begin(ahead);
        }
        for &(location, value) in slots {
            let base = self.host_base(location.base);
            self.store_bits(value, base, location.offset);
        }
        self.b.ins().jump(done, &[]);
        self.begin(done);
    }
}

impl Translator<'_, '_> {
    pub fn access(&mut self, step: Step) {
        let next = step.next;
        match step.op {
            Op::LoadRef(reg, cell) => {
                let address = self.read_cell(cell);
                let value = self.load_ref(address, next);
                self.set(reg, value);
            }
            Op::StoreRef(cell, reg) => {
                let (address, value) = (self.read_cell(cell), self.get(reg));
                self.store_ref(address, value, next);
            }
            Op::AddIndirect(amount) => {
                let address = self.get(Reg::Pri);
                let value = self.load_ref(address, next);
                let sum = self.b.ins().iadd_imm_s(value, amount as i64);
                self.store_ref(address, sum, next);
            }
            Op::LoadIndirect(bytes) => {
                let address = self.get(Reg::Pri);
                let value = self.load(address, bytes, next);
                self.set(Reg::Pri, value);
            }
            Op::StoreIndirect(bytes) => {
                let (address, value) = (self.get(Reg::Alt), self.get(Reg::Pri));
                self.store(address, value, bytes, next);
            }
            Op::OnBlock(op, bytes) => self.work_on_block(op, bytes, step.address, next),
            Op::Bounds(limit) => self.check_bounds(limit, next),
            _ => self.move_pointers(step),
        }
    }

    pub fn range_of(&self, address: Value) -> Option<AddressRange> {
        let constant = self.constant(address).map(Location::global);
        constant.map(AddressRange::at).or_else(|| self.facts.ranges.get(&address).copied())
    }

    fn proven(&self, address: Value, bytes: i32) -> Option<AddressRange> {
        let range = self.range_of(address)?;
        let valid = match range.origin.base {
            None => 0..self.jit.host.script.heap_start,
            base if base == self.frame.frm.base => self.frame.reserved.clone(),
            _ => return None,
        };
        let is_valid =
            range.origin.offset >= valid.start && range.last() + bytes as i64 <= valid.end as i64;
        is_valid.then_some(range)
    }

    fn exact_location(&self, address: Value) -> Option<Location> {
        let range = self.proven(address, CELL)?;
        range.index.is_none().then_some(range.origin)
    }

    fn pointer_to(&mut self, address: Value, bytes: i32, checked: i32, next: u32) -> (Value, i32) {
        if let Some(range) = self.proven(address, bytes) {
            let base = self.host_base(range.origin.base);
            let Some(index) = range.index else {
                return (base, range.origin.offset);
            };
            let index = self.b.ins().uextend(I64, index);
            let index = self.b.ins().ishl_imm_u(index, range.shift as i64);
            return (self.b.ins().iadd(base, index), range.origin.offset);
        }
        if self.facts.checked.insert((address, checked)) {
            let last = self.jit.host.script.stack_top - checked;
            let ins = self.b.ins();
            let is_outside = ins.icmp_imm_u(IntCC::UnsignedGreaterThan, address, last as i64);
            self.trap_if(is_outside, error::MEMORY, next);
        }
        (self.unchecked_pointer(address), 0)
    }

    fn unchecked_pointer(&mut self, address: Value) -> Value {
        let address = self.b.ins().uextend(I64, address);
        self.b.ins().iadd(self.data, address)
    }

    fn load(&mut self, address: Value, bytes: i32, next: u32) -> Value {
        if let Some(location) = self.exact_location(address).filter(|_| bytes == CELL) {
            return self.read(location);
        }
        let (pointer, offset) = self.pointer_to(address, bytes, 1, next);
        match bytes {
            1 => self.b.ins().uload8(I32, TRUSTED, pointer, offset),
            2 => self.b.ins().uload16(I32, TRUSTED, pointer, offset),
            _ => self.load_bits(pointer, offset),
        }
    }

    fn store(&mut self, address: Value, value: Value, bytes: i32, next: u32) {
        if let Some(location) = self.exact_location(address).filter(|_| bytes == CELL) {
            return self.write(location, value);
        }

        let (pointer, offset) = self.pointer_to(address, bytes, 1, next);
        match bytes {
            1 => drop(self.b.ins().istore8(TRUSTED, value, pointer, offset)),
            2 => drop(self.b.ins().istore16(TRUSTED, value, pointer, offset)),
            _ => self.store_bits(value, pointer, offset),
        }
        match self.proven(address, bytes) {
            Some(range) => self.forget_cells(range, bytes),
            None => self.facts.cells.clear(),
        }
    }

    fn load_ref(&mut self, address: Value, next: u32) -> Value {
        if let Some(location) = self.exact_location(address) {
            return self.read(location);
        }

        let done = self.b.create_block();
        let result = self.b.append_block_param(done, I32);
        self.split_outside(address, |t| {
            let function = runtime::load_outside as *const ();
            let (value, error) = t.call_runtime(function, &[address]);
            t.trap_on(error, next);
            t.b.ins().jump(done, &[value.into()]);
        });

        let pointer = self.unchecked_pointer(address);
        let value = self.b.ins().load(I32, TRUSTED, pointer, 0);
        self.b.ins().jump(done, &[value.into()]);
        self.begin(done);
        result
    }

    fn store_ref(&mut self, address: Value, value: Value, next: u32) {
        if let Some(location) = self.exact_location(address) {
            return self.write(location, value);
        }

        let done = self.b.create_block();
        self.split_outside(address, |t| {
            t.store_outside(address, value, next);
            t.b.ins().jump(done, &[]);
        });

        let pointer = self.unchecked_pointer(address);
        self.store_bits(value, pointer, 0);
        self.b.ins().jump(done, &[]);
        self.begin(done);
        self.facts.cells.clear();
    }

    fn split_outside(&mut self, address: Value, outside: impl FnOnce(&mut Self)) {
        let end = self.jit.host.script.stack_top as i64;
        let ins = self.b.ins();
        let is_outside = ins.icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, address, end);
        self.leave_if(is_outside, outside);
    }

    fn store_outside(&mut self, address: Value, value: Value, next: u32) {
        let function = runtime::store_outside as *const ();
        let (is_changed, error) = self.call_runtime(function, &[address, value]);
        self.trap_on(error, next);
        self.follow_own_change(is_changed, next);
    }

    fn write_outside(&mut self, address: i32, value: Value, next: u32) {
        match self.jit.host.code_index(address) {
            Some(index) if self.has_block_size_at(index) => self.store_code(index, value),
            _ => {
                let address = self.int(address);
                self.store_outside(address, value, next);
            }
        }
    }

    fn load_code(&mut self, index: usize) -> Value {
        let code = self.pointer(self.jit.host.script.code.as_ptr());
        self.b.ins().load(I32, TRUSTED, code, index as i32 * CELL)
    }

    fn store_code(&mut self, index: usize, value: Value) {
        for code in [self.jit.host.script.code.as_ptr(), self.jit.host.live_code.cast_const()] {
            let code = self.pointer(code);
            self.b.ins().store(TRUSTED, value, code, index as i32 * CELL);
        }
    }
}

impl Translator<'_, '_> {
    fn work_on_block(&mut self, op: BlockOp, bytes: i32, instruction: u32, next: u32) {
        let is_inline = !self.is_baseline() && bytes <= MAX_INLINE_BYTES;
        let function = match op {
            BlockOp::Copy if is_inline => return self.copy_block(bytes, next),
            BlockOp::Fill if is_inline => return self.fill_block(bytes, next),
            BlockOp::Copy => runtime::copy_block as *const (),
            BlockOp::Fill => runtime::fill_block as *const (),
            BlockOp::Compare => runtime::compare_blocks as *const (),
        };
        let result = self.call_for_block(function, bytes, instruction, next);
        if op == BlockOp::Compare {
            self.set(Reg::Pri, result);
        }
    }

    /// Handwritten code patches the sizes of its blocks, so the baseline tier reads them each time.
    fn call_for_block(
        &mut self,
        function: *const (),
        bytes: i32,
        instruction: u32,
        next: u32,
    ) -> Value {
        let size = if self.is_baseline() {
            self.load_code((instruction as i32 / CELL) as usize + 1)
        } else {
            self.int(bytes)
        };
        let (pri, alt) = (self.get(Reg::Pri), self.get(Reg::Alt));
        let (value, error) = self.call_runtime(function, &[pri, alt, size]);
        self.trap_on(error, next);
        self.facts.cells.clear();
        value
    }

    fn copy_block(&mut self, bytes: i32, next: u32) {
        let (from, to) = (self.get(Reg::Pri), self.get(Reg::Alt));
        let (from, from_offset) = self.pointer_to(from, bytes, bytes.max(1), next);
        let (to, to_offset) = self.pointer_to(to, bytes, bytes.max(1), next);
        let mut loaded = Vec::new();
        // The blocks may overlap
        for (offset, kind) in block_parts(bytes) {
            let part = self.b.ins().load(kind, TRUSTED, from, from_offset + offset);
            loaded.push((offset, part));
        }
        for (offset, part) in loaded {
            self.b.ins().store(TRUSTED, part, to, to_offset + offset);
        }
        self.facts.cells.clear();
    }

    fn fill_block(&mut self, bytes: i32, next: u32) {
        let (value, to) = (self.get(Reg::Pri), self.get(Reg::Alt));
        let (to, to_offset) = self.pointer_to(to, bytes, bytes.max(1), next);
        let vector = self.b.ins().splat(I32X4, value);
        let (cells, in_vectors) = (bytes / CELL, bytes / CELL / 4 * 4);
        for cell in (0..in_vectors).step_by(4) {
            self.b.ins().store(TRUSTED, vector, to, to_offset + cell * CELL);
        }
        for cell in in_vectors..cells {
            self.b.ins().store(TRUSTED, value, to, to_offset + cell * CELL);
        }
        self.facts.cells.clear();
    }
}

fn block_parts(bytes: i32) -> Vec<(i32, Type)> {
    let mut parts = Vec::new();
    let mut offset = 0;
    while offset < bytes {
        let kind = match bytes - offset {
            16.. => I16X8,
            8.. => I64,
            4.. => I32,
            _ => I8,
        };
        parts.push((offset, kind));
        offset += kind.bytes() as i32;
    }
    parts
}

impl Translator<'_, '_> {
    fn move_pointers(&mut self, step: Step) {
        match step.op {
            Op::MoveStack(bytes) => self.move_stack(bytes, step.next),
            Op::MoveHeap(bytes) => self.move_heap(bytes, step.next),
            Op::FreeStack(bytes) => self.frame.stk = self.frame.stk.plus(bytes),
            Op::SetStackDepth(depth) => {
                self.frame.stk = self.frame.frm.plus(-depth);
                let top = self.address_of(self.frame.stk);
                self.set(Reg::Pri, top);
            }
            Op::LoadControl(register) => self.load_control(register, step.next),
            Op::StoreControl(register) => self.store_control(register),
            _ => self.compute(step),
        }
    }

    fn move_heap(&mut self, bytes: i32, next: u32) {
        let before = self.load_field(field::HEA);
        let after = self.b.ins().iadd_imm_s(before, bytes as i64);
        if bytes > 0 {
            self.check_heap(after, next);
        } else {
            let lowest = self.load_field(field::HLW);
            let is_low = self.b.ins().icmp(IntCC::SignedLessThan, after, lowest);
            self.trap_if(is_low, error::HEAP_LOW, next);
        }
        self.store_field(field::HEA, after);
        self.set(Reg::Alt, before);
    }

    fn move_stack(&mut self, bytes: i32, next: u32) {
        let before = self.address_of(self.frame.stk);
        self.set(Reg::Alt, before);
        self.frame.stk = self.frame.stk.plus(bytes);
        if !self.is_baseline() {
            if bytes == -CELL {
                self.facts.unset.insert(self.frame.stk.offset);
            }
            return;
        }
        if bytes < 0 {
            return self.check_stack(next);
        }

        let top = self.address_of(self.frame.stk);
        let end = self.jit.host.script.stack_top as i64;
        let is_low = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, top, end);
        self.trap_if(is_low, error::STACK_LOW, next);
    }

    pub fn check_stack(&mut self, next: u32) {
        let heap = self.load_field(field::HEA);
        self.check_heap(heap, next);
    }

    fn check_heap(&mut self, heap: Value, next: u32) {
        let bottom = if self.is_baseline() {
            self.frame.stk
        } else {
            Location { offset: self.frame.reserved.start, ..self.frame.frm }
        };
        let highest = self.address_of(bottom.plus(-STACK_MARGIN));
        let is_full = self.b.ins().icmp(IntCC::SignedGreaterThan, heap, highest);
        self.trap_if(is_full, error::STACK, next);
    }
}
