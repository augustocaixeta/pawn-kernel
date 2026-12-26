use std::collections::HashSet;
use std::mem;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{Block, Function, InstBuilder, Signature, UserFuncName, Value};
use cranelift_codegen::isa::TargetFrontendConfig;
use cranelift_frontend::{FunctionBuilderContext, Switch, Variable};

use super::memory::{Facts, FloatCells, Location};
use super::stubs::store_registers;
use super::translator::{field, Frame, Translator, TRUSTED};
use super::{baseline_signature, emit_call, optimized_signature, start};
use crate::amx::{error, CELL};
use crate::analysis::{
    self, argument_bytes, basic_blocks, dominators, kept_addresses, BasicBlock, FrameLayout,
    Program, ARGUMENT_SIZE,
};
use crate::jit::{Jit, Tier};
use crate::opcode::{case_table, step_at, Control, Op, Reg, Source, Step};
use crate::runtime;

const MAX_INLINE_STEPS: usize = 40;
const MAX_INLINE_DEPTH: usize = 4;

pub enum Exit {
    Optimized,
    Inlined { done: Block, caller: Caller, returns: Vec<(Value, Facts)> },
    Baseline { stk: Variable, frm: Variable, block_sizes: HashSet<usize> },
}

#[derive(Clone, Copy)]
pub struct Caller {
    failed: Block,
    frm: Location,
    next: u32,
    size: Value,
}

#[derive(Clone)]
struct BlockEnd {
    facts: Facts,
    stk: Location,
    frm: Location,
}

pub fn optimized(
    jit: &Jit,
    program: &Program,
    address: u32,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
) -> Function {
    let signature = optimized_signature(jit.passed_arguments(address));
    translate(jit, Some(program), signature, context, config, |t, parameters| {
        t.optimized_body(program, address, &parameters[2..]);
    })
}

pub fn baseline(
    jit: &Jit,
    program: Option<&Program>,
    entries: &[u32],
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
) -> Function {
    let steps = jit.decode_function(entries[0]);
    let starts: Vec<usize> = entries.iter().filter_map(|&entry| step_at(&steps, entry)).collect();
    let blocks = basic_blocks(&jit.host.script.code, &steps, &starts, |op| jit.is_left_by(op));
    translate(jit, program, baseline_signature(), context, config, |t, parameters| {
        t.baseline_body(&steps, &blocks, entries, parameters);
    })
}

fn translate(
    jit: &Jit,
    program: Option<&Program>,
    signature: Signature,
    context: &mut FunctionBuilderContext,
    config: TargetFrontendConfig,
    body: impl Fn(&mut Translator, &[Value]),
) -> Function {
    let mut floats = FloatCells::default();
    loop {
        let name = UserFuncName::default();
        let mut function = Function::with_name_signature(name, signature.clone());
        let (b, parameters) = start(&mut function, context);
        let mut translator = Translator::new(jit, program, b, &parameters, floats);
        body(&mut translator, &parameters);
        translator.b.finalize(config);
        match translator.floats.for_next_pass() {
            Some(next) => floats = next,
            None => return function,
        }
    }
}

impl Translator<'_, '_> {
    fn optimized_body(&mut self, program: &Program, address: u32, arguments: &[Value]) {
        let function = &program.functions[&address];
        let layout = function.layout.as_ref().expect("the function can be optimized");
        let frm = self.frame.frm;
        self.chain.push(address);
        for &offset in &layout.slots {
            self.new_slot(frm.plus(offset), None);
        }
        let is_on_stack =
            self.jit.linked.contains(&address) || self.jit.seen_by_debuggers.contains(&address);
        for (index, &value) in arguments.iter().enumerate() {
            let location = frm.plus(ARGUMENT_SIZE + CELL * (index as i32 + 1));
            self.new_slot(location, Some(value));
            if is_on_stack {
                self.facts.cells.insert(location, value);
            }
            if is_on_stack && index >= function.changed_arguments as usize {
                self.frame.arguments.insert(location, value);
            }
        }
        self.reserve_stack(function, layout);
        self.frame.changes = self.count_changes();
        self.create_labels(&function.steps, &function.blocks);
        self.go(address);
        self.translate_blocks(&function.steps, &function.blocks, &layout.depths);
        self.write_failures();
        self.chain.pop();
    }

    fn reserve_stack(&mut self, function: &analysis::Function, layout: &FrameLayout) {
        let steps = &function.steps;
        let frm = self.frame.frm.offset;
        let uses_stack =
            layout.has_memory || (0..steps.len()).any(|index| self.uses_stack(steps, index));
        let end = frm + ARGUMENT_SIZE + CELL * (function.arguments + 1);
        self.frame.reserved.end = self.frame.reserved.end.max(end);
        if uses_stack && frm - layout.size < self.frame.reserved.start {
            self.frame.reserved.start = frm - layout.size;
            self.check_stack(steps[0].next);
        }
    }

    fn uses_stack(&self, steps: &[Step], index: usize) -> bool {
        let bytes = || argument_bytes(steps, index).unwrap_or(-1);
        match steps[index].op {
            Op::MoveHeap(_) => true,
            Op::Native(native) => self.find_intrinsic(native, bytes()).is_none(),
            Op::Call(target) => {
                self.has_debugger()
                    || self.jit.linked.contains(&target)
                    || !matches!(
                        self.jit.tier(target),
                        Some(Tier::Optimized { arguments: Some(_) })
                    )
            }
            _ => false,
        }
    }

    fn baseline_body(
        &mut self,
        steps: &[Step],
        blocks: &[BasicBlock],
        entries: &[u32],
        parameters: &[Value],
    ) {
        let &[_, _, stk, pri, alt, address] = parameters else {
            unreachable!("the signature has six parameters")
        };
        let blocks_of_data = steps.iter().filter(|step| matches!(step.op, Op::OnBlock(..)));
        self.chain.push(entries[0]);
        self.frame.stk = Location::stack(stk);
        self.frame.exit = Exit::Baseline {
            stk: self.b.declare_var(I64),
            frm: self.b.declare_var(I64),
            block_sizes: blocks_of_data
                .map(|step| (step.address as i32 / CELL) as usize + 1)
                .collect(),
        };
        self.set(Reg::Pri, pri);
        self.set(Reg::Alt, alt);
        self.frame.changes = self.count_changes();
        self.create_labels(steps, blocks);
        self.go_to_entry(entries, address);
        self.translate_blocks(steps, blocks, &[]);
        self.write_ways_out();
        self.write_failures();
    }

    fn go_to_entry(&mut self, entries: &[u32], address: Value) {
        let (first, others) = (entries[0], &entries[1..]);
        if !others.is_empty() {
            let is_other = self.b.ins().icmp_imm_u(IntCC::NotEqual, address, first as i64);
            self.leave_if(is_other, |t| t.go_to_other_entry(others, address));
        }
        self.go(first);
    }

    fn go_to_other_entry(&mut self, entries: &[u32], address: Value) {
        let mut switch = Switch::new();
        for &entry in entries {
            switch.set_entry(entry as u128, self.label(entry));
        }
        let default = self.label(entries[0]);
        self.settle();
        switch.emit(&mut self.b, address, default);
    }

    fn inline(
        &mut self,
        program: &Program,
        target: u32,
        frm: Location,
        arguments: &[Value],
        next: u32,
    ) -> Value {
        let done = self.b.create_block();
        let value = self.b.append_block_param(done, I32);
        let caller = Caller {
            failed: self.frame.callee_failed,
            frm: self.frame.frm,
            next,
            size: self.read(self.frame.stk),
        };
        let exit = Exit::Inlined { done, caller, returns: Vec::new() };
        let mut frame = Frame::new(&mut self.b, frm, exit);
        frame.reserved = self.frame.reserved.clone();

        let facts = self.facts.clone();
        let caller = mem::replace(&mut self.frame, frame);
        self.optimized_body(program, target, arguments);

        let callee = mem::replace(&mut self.frame, caller);
        let Exit::Inlined { mut returns, .. } = callee.exit else {
            unreachable!("an inlined function keeps its exit")
        };
        self.begin(done);
        if returns.len() == 1 {
            let (value, facts) = returns.remove(0);
            self.facts = facts;
            return value;
        }
        self.facts = facts;
        self.facts.cells.clear();
        value
    }
}

impl Translator<'_, '_> {
    fn create_labels(&mut self, steps: &[Step], blocks: &[BasicBlock]) {
        for block in blocks {
            let label = self.b.create_block();
            self.frame.labels.insert(steps[block.steps.start].address, label);
        }
    }

    fn label(&mut self, address: u32) -> Block {
        if let Some(&label) = self.frame.labels.get(&address) {
            return label;
        }
        let label = self.cold_block();
        self.frame.labels.insert(address, label);
        self.frame.outside.push(address);
        label
    }

    fn translate_blocks(&mut self, steps: &[Step], blocks: &[BasicBlock], depths: &[i32]) {
        let mut ends: Vec<BlockEnd> = Vec::with_capacity(blocks.len());
        let mut open = Vec::new();
        let dominators = dominators(blocks);
        for (position, block) in blocks.iter().enumerate() {
            let label = self.frame.labels[&steps[block.steps.start].address];
            self.b.switch_to_block(label);
            if block.is_closed_at(position) {
                self.b.seal_block(label);
            } else {
                open.push(label);
            }
            match block.predecessors[..] {
                [] if !self.is_baseline() => {}
                [from] if block.is_closed_at(position) => self.restore_state(ends[from].clone()),
                _ => {
                    self.reset_state(depths.get(position).copied());
                    if let Some(dominator) = dominators[position] {
                        self.facts = ends[dominator].facts.clone();
                        self.facts.cells.clear();
                        self.facts.unset.clear();
                    }
                }
            }
            self.translate_block(steps, block);
            ends.push(self.take_state());
        }
        open.into_iter().for_each(|label| self.b.seal_block(label));
    }

    fn translate_block(&mut self, steps: &[Step], block: &BasicBlock) {
        for index in block.steps.clone() {
            self.step(steps, index);
        }
        let last = steps[block.steps.end - 1];
        if !last.op.ends_block() && !(self.is_baseline() && self.jit.is_left_by(last.op)) {
            self.go(last.next);
        }
    }

    fn take_state(&mut self) -> BlockEnd {
        BlockEnd { facts: mem::take(&mut self.facts), stk: self.frame.stk, frm: self.frame.frm }
    }

    fn restore_state(&mut self, state: BlockEnd) {
        self.facts = state.facts;
        (self.frame.stk, self.frame.frm) = (state.stk, state.frm);
    }

    fn reset_state(&mut self, depth: Option<i32>) {
        self.facts = Facts::default();
        if let Exit::Baseline { stk, frm, .. } = self.frame.exit {
            self.frame.stk = Location::stack(self.b.use_var(stk));
            self.frame.frm = Location::stack(self.b.use_var(frm));
        } else if let Some(depth) = depth {
            self.frame.stk = self.frame.frm.plus(-depth);
        }
    }

    fn settle(&mut self) {
        if let Exit::Baseline { stk, frm, .. } = self.frame.exit {
            let top = self.wide_address_of(self.frame.stk);
            let base = self.wide_address_of(self.frame.frm);
            self.b.def_var(stk, top);
            self.b.def_var(frm, base);
        }
    }

    fn go(&mut self, address: u32) {
        let label = self.label(address);
        self.settle();
        self.b.ins().jump(label, &[]);
    }

    fn branch(&mut self, condition: Value, target: u32, next: u32) {
        let (taken, other) = (self.label(target), self.label(next));
        self.settle();
        self.b.ins().brif(condition, taken, &[], other, &[]);
    }

    fn switch(&mut self, table: u32) {
        let table = case_table(&self.jit.host.script.code, table).expect("it was decoded");
        let mut switch = Switch::new();
        let mut seen = HashSet::new();
        // The interpreter takes the first matching case
        for (value, target) in table.cases {
            if seen.insert(value) {
                switch.set_entry(value as u32 as u128, self.label(target));
            }
        }

        let (value, default) = (self.get(Reg::Pri), self.label(table.default));
        self.settle();
        switch.emit(&mut self.b, value, default);
    }

    fn step(&mut self, steps: &[Step], index: usize) {
        let step = steps[index];
        match step.op {
            Op::Nop | Op::Break => {}
            Op::Proc => self.enter(step),
            Op::Return { frees_arguments } => self.give_back(frees_arguments),
            Op::Halt(error) => self.halt(error, step.next),
            Op::Jump(target) => self.go(target),
            Op::JumpPri | Op::StoreControl(Control::Instruction) => {
                self.go_back(steps, step.address);
                self.go_to_pri(index.checked_sub(1).map(|previous| steps[previous].op), step.next);
            }
            Op::Switch(table) => self.switch(table),
            _ => self.branch_or_call(step),
        }
    }

    fn branch_or_call(&mut self, step: Step) {
        let next = step.next;
        match step.op {
            Op::Branch(condition, target) => {
                let condition = self.compare_registers(condition);
                self.branch(condition, target, next);
            }
            Op::BranchZero(condition, target) => {
                let (value, zero) = (self.get(Reg::Pri), self.int(0));
                let condition = self.compare(condition, value, zero);
                self.branch(condition, target, next);
            }
            Op::Call(target) => self.call(target, next),
            Op::CallPri => {
                let address = self.get(Reg::Pri);
                self.push_and_call(address, next);
            }
            Op::Native(native) => self.native(native, next),
            Op::NativePri => {
                let native = self.get(Reg::Pri);
                self.native_by_index(native, next);
            }
            _ => self.operate(step),
        }
    }
}

impl Translator<'_, '_> {
    fn call(&mut self, target: u32, next: u32) {
        let address = self.int(target as i32);
        match self.jit.tier(target) {
            _ if self.jit.linked.contains(&target) && !self.is_baseline() => {
                self.call_linked(target, next)
            }
            Some(Tier::Optimized { arguments }) if !self.jit.linked.contains(&target) => {
                self.call_optimized(target, arguments, next)
            }
            _ if self.is_baseline() => self.push_and_call(address, next),
            _ => self.call_baseline(address, next),
        }
    }

    fn call_optimized(&mut self, target: u32, arguments: Option<i32>, next: u32) {
        let top = self.frame.stk;
        let frm = top.plus(-ARGUMENT_SIZE);
        let size = self.read(top);
        let passed =
            (1..=arguments.unwrap_or(0)).map(|argument| self.read(top.plus(CELL * argument)));
        let passed: Vec<Value> = passed.collect();
        let is_visible = self.jit.seen_by_debuggers.contains(&target);
        if arguments.is_none() || is_visible || self.is_any_ignored(passed.len()) {
            self.write_arguments();
        }
        if is_visible {
            self.write_changed_arguments();
            self.write_link(frm, next);
        }

        let value = match self.program.filter(|program| self.is_inlined(program, target)) {
            Some(program) => self.inline(program, target, frm, &passed, next),
            None => {
                let (value, error) = self.call_directly(target, frm, &passed, next);
                self.leave_if(error, |t| t.fail_call(error, frm, next, size));
                self.facts.cells.clear();
                value
            }
        };
        let zero = self.int(0);
        self.free_arguments(size);
        self.set(Reg::Pri, value);
        self.set(Reg::Alt, zero);
        if self.is_baseline() {
            self.leave_if_patched(next);
        }
    }

    fn is_any_ignored(&mut self, passed: usize) -> bool {
        let pushed = self.pushed_constant().unwrap_or(0) / CELL;
        self.has_debugger() && pushed as usize > passed
    }

    fn call_directly(
        &mut self,
        target: u32,
        frm: Location,
        passed: &[Value],
        next: u32,
    ) -> (Value, Value) {
        self.check_thread_stack(target, next);
        let address = self.wide_address_of(frm);
        emit_call(&mut self.b, target, &[&[self.data, address], passed].concat())
    }

    fn is_inlined(&self, program: &Program, target: u32) -> bool {
        let is_small = program.functions[&target].steps.len() <= MAX_INLINE_STEPS;
        is_small && self.chain.len() <= MAX_INLINE_DEPTH && !self.chain.contains(&target)
    }

    /// Every recursion has a call to the same or a higher address.
    fn check_thread_stack(&mut self, target: u32, next: u32) {
        let caller = self.chain[0];
        if target >= caller && self.jit.is_optimized(caller) {
            let is_low = self.is_thread_stack_low();
            self.trap_if(is_low, error::STACK, next);
        }
    }

    fn is_thread_stack_low(&mut self) -> Value {
        let here = self.b.ins().get_stack_pointer(I64);
        let limit = self.pointer(self.jit.host.stack_limit);
        self.b.ins().icmp(IntCC::UnsignedLessThan, here, limit)
    }

    fn fail_call(&mut self, error: Value, callee: Location, next: u32, size: Value) {
        let caller = Caller { failed: self.frame.callee_failed, frm: self.frame.frm, next, size };
        self.fail_to(caller, error, callee);
    }

    fn fail_to(&mut self, caller: Caller, error: Value, callee: Location) {
        let (callee, frm) = (self.address_of(callee), self.address_of(caller.frm));
        let next = self.int(caller.next as i32);
        let arguments = [error, callee, frm, next, caller.size].map(Into::into);
        self.b.ins().jump(caller.failed, &arguments);
    }

    fn call_baseline(&mut self, address: Value, next: u32) {
        let callee = self.frame.stk.plus(-ARGUMENT_SIZE);
        let (size, zero, back) = (self.read(self.frame.stk), self.int(0), self.int(next as i32));
        self.write_arguments();
        self.write_changed_arguments();
        self.store_cell(self.frame.stk.plus(-CELL), back);

        let frm = self.wide_address_of(self.frame.frm);
        let stk = self.wide_address_of(self.frame.stk.plus(-CELL));
        let state = self.call_code(&[self.data, frm, stk, zero, zero, address]);
        self.facts.cells.clear();
        self.free_arguments(size);

        let is_elsewhere = self.b.ins().icmp(IntCC::NotEqual, state[0], back);
        let value = self.replace_if(is_elsewhere, state[3], |t| {
            let arguments = [&state[..], &[back]].concat();
            let (value, error) = t.call_runtime(runtime::finish as *const (), &arguments);
            t.leave_if(error, |t| t.fail_call(error, callee, next, size));
            value
        });
        self.set(Reg::Pri, value);
    }

    fn call_linked(&mut self, target: u32, next: u32) {
        let value = match self.jit.tier(target) {
            Some(Tier::Optimized { arguments }) => {
                self.call_linked_optimized(target, arguments.unwrap_or(0), next)
            }
            _ => self.call_linked_baseline(target, next),
        };
        let zero = self.int(0);
        self.set(Reg::Pri, value);
        self.set(Reg::Alt, zero);
        self.leave_if_patched(next);
        self.read_frame();
    }

    fn call_linked_baseline(&mut self, target: u32, next: u32) -> Value {
        let (size, zero, next) = (self.read(self.frame.stk), self.int(0), self.int(next as i32));
        self.write_frame();
        self.store_cell(self.frame.stk.plus(-CELL), next);

        let address = self.int(target as i32);
        let frm = self.wide_address_of(self.frame.frm);
        let stk = self.wide_address_of(self.frame.stk.plus(-CELL));
        let state = self.call_code(&[self.data, frm, stk, zero, zero, address]);
        self.facts.cells.clear();
        self.free_arguments(size);

        let top = self.wide_address_of(self.frame.stk);
        let is_elsewhere = self.is_any_different(&state[..3], &[next, frm, top]);
        self.leave_if(is_elsewhere, |t| t.leave_with(&state));
        state[3]
    }

    /// The script may change the callee at any time, so the call goes through a pointer.
    fn call_linked_optimized(&mut self, target: u32, arguments: i32, next: u32) -> Value {
        let top = self.frame.stk;
        let callee = top.plus(-ARGUMENT_SIZE);
        let size = self.read(top);
        let passed: Vec<Value> =
            (1..=arguments).map(|argument| self.read(top.plus(CELL * argument))).collect();
        self.write_frame();
        let (frame, link) = self.write_link(callee, next);

        let (value, error) = self.call_through_pointer(target, callee, &passed, next);
        self.facts.cells.clear();
        self.free_arguments(size);

        let [link_now, size_now] = [(I64, 0), (I32, ARGUMENT_SIZE)]
            .map(|(kind, offset)| self.b.ins().load(kind, TRUSTED, frame, offset));
        let zero = self.int(0);
        let is_special = self.is_any_different(&[error, link_now, size_now], &[zero, link, size]);
        self.replace_if(is_special, value, |t| {
            let (target, next) = (t.int(target as i32), t.int(next as i32));
            let places = [callee, t.frame.frm, t.frame.stk].map(|place| t.address_of(place));
            let arguments = [&[value, error, target, next], &places[..]].concat();
            let (value, error) = t.call_runtime(runtime::finish_call as *const (), &arguments);
            t.leave_if(error, |t| {
                t.b.ins().return_(&[error, error]);
            });
            value
        })
    }

    fn call_through_pointer(
        &mut self,
        target: u32,
        frm: Location,
        passed: &[Value],
        next: u32,
    ) -> (Value, Value) {
        self.check_thread_stack(target, next);
        let code = self.pointer(&raw const self.jit.functions[&target].code);
        let code = self.b.ins().load(I64, TRUSTED, code, 0);
        let signature = self.b.import_signature(optimized_signature(passed.len() as i32));
        let address = self.wide_address_of(frm);
        let arguments = [&[self.data, address], passed].concat();
        let call = self.b.ins().call_indirect(signature, code, &arguments);
        let results = self.b.inst_results(call);
        (results[0], results[1])
    }

    fn is_any_different(&mut self, values: &[Value], others: &[Value]) -> Value {
        let pairs = values.iter().zip(others);
        let bits: Vec<Value> =
            pairs.map(|(&one, &other)| self.b.ins().icmp(IntCC::NotEqual, one, other)).collect();
        let any = bits.into_iter().reduce(|any, bit| self.b.ins().bor(any, bit));
        any.expect("there is something to compare")
    }

    fn write_arguments(&mut self) {
        let bytes = self.pushed_constant().unwrap_or(0);
        for offset in (0..=bytes).step_by(CELL as usize) {
            let location = self.frame.stk.plus(offset);
            if self.is_in_register(location) {
                let value = self.read(location);
                self.store_cell(location, value);
            }
        }
    }

    fn free_arguments(&mut self, size: Value) {
        let top = self.frame.stk.plus(CELL);
        self.frame.stk = match self.constant(size) {
            Some(bytes) => top.plus(bytes),
            None => {
                let size = self.b.ins().sextend(I64, size);
                let base = top.base.map(|base| self.b.ins().iadd(base, size));
                Location { base, ..top }
            }
        };
    }

    fn native(&mut self, native: i32, next: u32) {
        let bytes = self.pushed_constant().unwrap_or(-1);
        if let Some((count, intrinsic)) = self.find_intrinsic(native, bytes) {
            let arguments =
                (1..=count as i32).map(|cell| self.read(self.frame.stk.plus(cell * CELL)));
            let arguments: Vec<Value> = arguments.collect();
            let value = intrinsic(self, &arguments);
            return self.set(Reg::Pri, value);
        }

        self.write_arguments();
        self.write_changed_arguments();
        let Some(entry) = self.jit.host.native_entry(native) else {
            let native = self.int(native);
            return self.native_by_index(native, next);
        };

        let heap = self.load_field(field::HEA);
        let (frm, stk) = (self.address_of(self.frame.frm), self.address_of(self.frame.stk));
        let (next_address, zero) = (self.int(next as i32), self.int(0));
        for (offset, value) in
            [(field::CIP, next_address), (field::FRM, frm), (field::STK, stk), (field::ERROR, zero)]
        {
            self.store_field(offset, value);
        }

        let entry = self.pointer(entry);
        let function = self.b.ins().load(I64, TRUSTED, entry, 0);
        let (amx, parameters) =
            (self.pointer(self.jit.host.amx), self.host_address_of(self.frame.stk));
        let value = self.call_host(function, &[amx, parameters], I32);
        let error = self.load_field(field::ERROR);
        self.store_field(field::HEA, heap);
        self.trap_on(error, next);
        self.facts.cells.clear();
        self.set(Reg::Pri, value);
    }

    fn native_by_index(&mut self, native: Value, next: u32) {
        let (frm, stk) = (self.address_of(self.frame.frm), self.address_of(self.frame.stk));
        let next_address = self.int(next as i32);
        let (value, error) = self
            .call_runtime(runtime::native_by_index as *const (), &[native, stk, frm, next_address]);
        self.trap_on(error, next);
        self.facts.cells.clear();
        self.set(Reg::Pri, value);
    }
}

impl Translator<'_, '_> {
    fn give_back(&mut self, frees_arguments: bool) {
        if self.is_baseline() {
            return self.give_back_state(frees_arguments);
        }
        let (value, zero) = (self.get(Reg::Pri), self.int(0));
        if let Exit::Inlined { done, returns, .. } = &mut self.frame.exit {
            returns.push((value, mem::take(&mut self.facts)));
            self.b.ins().jump(*done, &[value.into()]);
        } else {
            self.b.ins().return_(&[value, zero]);
        }
    }

    fn give_back_state(&mut self, frees_arguments: bool) {
        let (caller, next) = (self.pop(), self.pop());
        if frees_arguments {
            let size = self.read(self.frame.stk);
            self.free_arguments(size);
        }
        self.frame.frm = Location::stack(self.b.ins().uextend(I64, caller));
        self.leave_to(next);
    }

    fn halt(&mut self, error: i32, next: u32) {
        let error_value = self.int(error);
        if error == 0 && self.is_baseline() {
            self.leave_to(error_value);
        } else {
            self.trap(error_value, next);
        }
    }

    fn write_failures(&mut self) {
        let callee_failed = self.frame.callee_failed;
        self.begin(callee_failed);
        let parameters = self.b.block_params(callee_failed).to_vec();
        self.call_runtime(runtime::link_frame as *const (), &parameters[1..]);
        self.show_arguments();
        self.fail(parameters[0]);

        let trap = self.frame.trap;
        self.begin(trap);
        let parameters = self.b.block_params(trap).to_vec();
        self.show_arguments();
        let failed = self.pointer(&raw const self.jit.failed);
        store_registers(&mut self.b, failed, &parameters[1..]);
        self.fail(parameters[0]);
    }

    fn fail(&mut self, error: Value) {
        let zero = self.int(0);
        match self.frame.exit {
            Exit::Optimized => drop(self.b.ins().return_(&[zero, error])),
            Exit::Inlined { caller, .. } => self.fail_to(caller, error, self.frame.frm),
            Exit::Baseline { .. } => {
                let (failure, nowhere) = (self.b.ins().bnot(error), self.b.ins().iconst(I64, 0));
                self.b.ins().return_(&[failure, nowhere, nowhere, zero, zero]);
            }
        }
    }
}

impl Translator<'_, '_> {
    fn machine_state(&mut self) -> [Value; 4] {
        let (frm, stk) =
            (self.wide_address_of(self.frame.frm), self.wide_address_of(self.frame.stk));
        [frm, stk, self.get(Reg::Pri), self.get(Reg::Alt)]
    }

    fn leave_to(&mut self, address: Value) {
        let state = self.machine_state();
        self.leave_with(&[&[address], &state[..]].concat());
    }

    fn leave_with(&mut self, state: &[Value]) {
        if self.is_baseline() {
            self.b.ins().return_(state);
            return;
        }
        let left = self.pointer(&raw const self.jit.left);
        store_registers(&mut self.b, left, state);
        let error = self.int(runtime::LEFT);
        self.b.ins().return_(&[error, error]);
    }

    fn code_at(&mut self, address: Value) -> Value {
        let table = self.pointer(self.jit.code_table.as_ptr());
        if let Some(address) = self.constant(address) {
            let offset = self.jit.table_index(address) * size_of::<usize>();
            return self.b.ins().load(I64, TRUSTED, table, offset as i32);
        }

        let last = self.int(self.jit.code_table.len() as i32 - 1);
        let index = self.b.ins().rotr_imm_u(address, CELL.trailing_zeros() as i64);
        let index = self.b.ins().umin(index, last);
        let index = self.b.ins().uextend(I64, index);
        let offset = self.b.ins().ishl_imm_u(index, 3);
        let entry = self.b.ins().iadd(table, offset);
        self.b.ins().load(I64, TRUSTED, entry, 0)
    }

    fn call_code(&mut self, arguments: &[Value; 6]) -> Vec<Value> {
        let code = self.code_at(arguments[5]);
        let signature = self.b.import_signature(baseline_signature());
        let call = self.b.ins().call_indirect(signature, code, arguments);
        self.b.inst_results(call).to_vec()
    }

    fn push_and_call(&mut self, address: Value, next: u32) {
        let returned = self.int(next as i32);
        self.push(returned);
        self.call_at(address, next);
    }

    fn call_at(&mut self, address: Value, next: u32) {
        let [frm, stk, pri, alt] = self.machine_state();
        let state = self.call_code(&[self.data, frm, stk, pri, alt, address]);
        self.frame.frm = Location::stack(state[1]);
        self.frame.stk = Location::stack(state[2]);
        self.set(Reg::Pri, state[3]);
        self.set(Reg::Alt, state[4]);
        let is_elsewhere = self.b.ins().icmp_imm_u(IntCC::NotEqual, state[0], next as i64);
        self.leave_if(is_elsewhere, |t| t.leave_to(state[0]));
        self.leave_if_patched(next);
        self.go(next);
    }

    fn jump_to(&mut self, address: Value) {
        let code = self.code_at(address);
        let [frm, stk, pri, alt] = self.machine_state();
        let signature = self.b.import_signature(baseline_signature());
        let arguments = [self.data, frm, stk, pri, alt, address];
        self.b.ins().return_call_indirect(signature, code, &arguments);
    }

    fn go_back(&mut self, steps: &[Step], from: u32) {
        let mut kept: Vec<u32> = kept_addresses(steps).collect();
        kept.sort_by_key(|&address| from.wrapping_sub(address));
        for address in kept {
            let (value, other) = (self.get(Reg::Pri), self.b.create_block());
            let is_here = self.b.ins().icmp_imm_u(IntCC::Equal, value, address as i64);
            let label = self.label(address);
            self.settle();
            self.b.ins().brif(is_here, label, &[], other, &[]);
            self.begin(other);
        }
    }

    fn go_to_pri(&mut self, previous: Option<Op>, next: u32) {
        let address = self.get(Reg::Pri);
        if self.pushed_constant() == Some(next as i32) {
            return self.call_at(address, next);
        }
        match previous {
            Some(Op::Set(Reg::Pri, Source::Cell(_)) | Op::Pop(Reg::Pri) | Op::Swap(Reg::Pri)) => {
                self.leave_to(address)
            }
            _ => self.jump_to(address),
        }
    }

    fn write_ways_out(&mut self) {
        for address in mem::take(&mut self.frame.outside) {
            let label = self.frame.labels[&address];
            self.begin(label);
            self.reset_state(None);
            let address = self.int(address as i32);
            self.jump_to(address);
        }
    }

    fn enter(&mut self, Step { address, next, .. }: Step) {
        if !self.is_baseline() {
            return;
        }
        let is_low = self.is_thread_stack_low();
        self.leave_if(is_low, |t| {
            let address = t.int(address as i32);
            t.leave_to(address);
        });
        let caller = self.address_of(self.frame.frm);
        self.push(caller);
        self.frame.frm = self.frame.stk;
        self.check_stack(next);
    }

    pub fn load_control(&mut self, register: Control, next: u32) {
        let script = &self.jit.host.script;
        let value = match register {
            Control::Code => self.int(script.code_offset),
            Control::Data => self.int(script.data_offset),
            Control::Heap => self.load_field(field::HEA),
            Control::StackTop => self.int(script.stack_top),
            Control::Stack => self.address_of(self.frame.stk),
            Control::Frame => self.address_of(self.frame.frm),
            Control::Instruction => self.int(next as i32),
            Control::Flags => self.load_field(field::FLAGS),
        };
        self.set(Reg::Pri, value);
    }

    pub fn store_control(&mut self, register: Control) {
        let value = self.get(Reg::Pri);
        match register {
            Control::Heap => self.store_field(field::HEA, value),
            Control::Stack => self.frame.stk = Location::stack(self.b.ins().uextend(I64, value)),
            Control::Frame => self.frame.frm = Location::stack(self.b.ins().uextend(I64, value)),
            _ => {}
        }
    }

    pub fn has_block_size_at(&self, index: usize) -> bool {
        matches!(&self.frame.exit, Exit::Baseline { block_sizes, .. } if block_sizes.contains(&index))
    }

    fn count_changes(&mut self) -> Option<Value> {
        let address = *self.chain.last()?;
        self.jit.patchers.contains(&address).then(|| {
            let changes = self.pointer(&raw const self.jit.functions[&address].changes);
            self.b.ins().load(I32, TRUSTED, changes, 0)
        })
    }

    fn leave_if_patched(&mut self, next: u32) {
        if let Some((before, now)) = self.frame.changes.zip(self.count_changes()) {
            let is_changed = self.b.ins().icmp(IntCC::NotEqual, now, before);
            self.leave_if_changed(is_changed, next);
        }
    }

    fn leave_if_changed(&mut self, is_changed: Value, next: u32) {
        self.leave_if(is_changed, |t| {
            let next = t.int(next as i32);
            t.leave_to(next);
        });
    }

    pub fn follow_own_change(&mut self, is_changed: Value, next: u32) {
        if self.is_baseline() {
            self.leave_if_changed(is_changed, next);
        }
    }
}
