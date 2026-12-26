use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;

use crate::amx::{error, Script, CELL};
use crate::opcode::{
    decode, find_functions, step_at, BlockOp, Control, Mem, Op, Reg, Source, Step,
};

pub const ARGUMENT_SIZE: i32 = 2 * CELL;

const FRAME_NATIVES: [&str; 3] = ["numargs", "getarg", "setarg"];

#[derive(Debug)]
pub struct BasicBlock {
    pub steps: Range<usize>,
    pub predecessors: Vec<usize>,
    successors: Vec<usize>,
    is_entry: bool,
}

impl BasicBlock {
    pub fn is_closed_at(&self, position: usize) -> bool {
        !self.is_entry && self.predecessors.iter().all(|&from| from < position)
    }
}

pub fn basic_blocks(
    code: &[i32],
    steps: &[Step],
    entries: &[usize],
    is_left: impl Fn(Op) -> bool,
) -> Vec<BasicBlock> {
    let targets = |step: &Step| {
        step.op.targets(code).into_iter().filter_map(|address| step_at(steps, address))
    };
    let mut starts: BTreeSet<usize> = entries.iter().copied().collect();
    for (index, step) in steps.iter().enumerate() {
        starts.extend(targets(step));
        if step.op.ends_block() || is_left(step.op) {
            starts.insert(index + 1);
        }
    }

    let end = |start: usize| starts.range(start + 1..).next().copied().unwrap_or(steps.len());
    let successors = |start: usize| {
        let next = end(start);
        let last = &steps[next - 1];
        let following = Some(next).filter(|&next| last.op.falls_through() && next < steps.len());
        targets(last).chain(following).collect::<Vec<_>>()
    };
    let order = reverse_postorder(entries, successors);
    let positions: HashMap<_, _> =
        order.iter().enumerate().map(|(position, &start)| (start, position)).collect();
    let mut blocks: Vec<BasicBlock> = order
        .iter()
        .map(|&start| BasicBlock {
            steps: start..end(start),
            successors: successors(start).iter().map(|next| positions[next]).collect(),
            predecessors: Vec::new(),
            is_entry: entries.contains(&start),
        })
        .collect();
    for position in 0..blocks.len() {
        for successor in blocks[position].successors.clone() {
            blocks[successor].predecessors.push(position);
        }
    }
    blocks
}

pub fn dominators(blocks: &[BasicBlock]) -> Vec<Option<usize>> {
    let mut found: Vec<Option<usize>> = vec![None; blocks.len()];
    let mut is_reached: Vec<bool> = blocks.iter().map(|block| block.is_entry).collect();
    loop {
        let before = found.clone();
        for (position, block) in blocks.iter().enumerate().filter(|(_, block)| !block.is_entry) {
            let ways =
                block.predecessors.iter().copied().filter(|&from| is_reached[from]).map(Some);
            found[position] = ways.reduce(|one, other| meet(&found, one, other)).flatten();
            is_reached[position] = true;
        }
        if found == before {
            return found;
        }
    }
}

fn meet(
    dominators: &[Option<usize>],
    mut one: Option<usize>,
    mut other: Option<usize>,
) -> Option<usize> {
    while one != other {
        let later = if one > other { &mut one } else { &mut other };
        *later = dominators[(*later)?];
    }
    one
}

fn reverse_postorder(entries: &[usize], successors: impl Fn(usize) -> Vec<usize>) -> Vec<usize> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    for &entry in entries.iter().rev().filter(|&&entry| seen.insert(entry)).collect::<Vec<_>>() {
        let mut path = vec![(entry, successors(entry))];
        while let Some((node, remaining)) = path.last_mut() {
            match remaining.pop() {
                Some(next) if seen.insert(next) => path.push((next, successors(next))),
                Some(_) => {}
                None => {
                    order.push(*node);
                    path.pop();
                }
            }
        }
    }
    order.reverse();
    order
}

pub fn argument_bytes(steps: &[Step], call: usize) -> Option<i32> {
    match steps[call.checked_sub(1)?].op {
        Op::Push(Source::Const(bytes)) if bytes >= 0 && bytes % CELL == 0 => Some(bytes),
        _ => None,
    }
}

pub fn kept_addresses(steps: &[Step]) -> impl Iterator<Item = u32> + '_ {
    let is_kept = |pair: &&[Step]| {
        pair[0].op == Op::LoadControl(Control::Instruction)
            && matches!(pair[1].op, Op::Store(_, Source::Reg(Reg::Pri)))
    };
    steps.windows(2).filter(is_kept).map(|pair| pair[1].address)
}

#[derive(Debug)]
pub struct FrameLayout {
    pub depths: Vec<i32>,
    pub size: i32,
    pub slots: Vec<i32>,
    pub has_memory: bool,
    pub arguments_pinned: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct State {
    depth: i32,
    defined: u8,
}

struct Walk<'a> {
    script: &'a Script,
    steps: &'a [Step],
    size: i32,
    pushed: BTreeSet<i32>,
    pinned: BTreeSet<i32>,
    arrays: BTreeSet<(i32, i32)>,
    arguments_pinned: bool,
}

fn frame_layout(
    script: &Script,
    steps: &[Step],
    blocks: &[BasicBlock],
) -> Result<FrameLayout, &'static str> {
    if steps.first().is_none_or(|step| step.op != Op::Proc) {
        return Err("does not start with PROC");
    }

    let mut walk = Walk {
        script,
        steps,
        size: 0,
        pushed: BTreeSet::new(),
        pinned: BTreeSet::new(),
        arrays: BTreeSet::new(),
        arguments_pinned: false,
    };
    let depths = walk.solve(blocks)?;
    let is_scalar = |offset: &i32| {
        !walk.pinned.contains(offset)
            && !walk.arrays.iter().any(|&(low, high)| (low..high).contains(offset))
    };
    Ok(FrameLayout {
        depths,
        size: walk.size,
        slots: walk.pushed.iter().copied().filter(is_scalar).collect(),
        has_memory: !walk.pinned.is_empty() || !walk.arrays.is_empty(),
        arguments_pinned: walk.arguments_pinned,
    })
}

impl Walk<'_> {
    fn solve(&mut self, blocks: &[BasicBlock]) -> Result<Vec<i32>, &'static str> {
        let mut states = vec![None; blocks.len()];
        let mut pending = BTreeSet::from([0]);
        states[0] = Some(State { depth: 0, defined: 0 });
        while let Some(position) = pending.pop_first() {
            let mut state = states[position].expect("only blocks with a state are pending");
            for index in blocks[position].steps.clone() {
                self.visit(index, &mut state)?;
            }
            for &successor in &blocks[position].successors {
                let depth = match self.steps[blocks[successor].steps.start].op {
                    Op::SetStackDepth(depth) => depth,
                    _ => state.depth,
                };
                if merge(&mut states[successor], State { depth, ..state })? {
                    pending.insert(successor);
                }
            }
        }
        Ok(states.iter().flatten().map(|state| state.depth).collect())
    }

    fn visit(&mut self, index: usize, state: &mut State) -> Result<(), &'static str> {
        let op = self.steps[index].op;
        let is_inside = |&target: &u32| step_at(self.steps, target).is_some_and(|step| step != 0);
        if !op.targets(&self.script.code).iter().all(is_inside) {
            return Err("jumps out of the function");
        }
        if op.falls_through() && index + 1 == self.steps.len() {
            return Err("runs past its end");
        }

        self.check_origin(op, index, state.depth)?;
        self.visit_memory(op, state.depth)?;
        self.visit_registers(op, &mut state.defined)?;
        self.visit_stack(op, index, &mut state.depth)
    }

    fn check_origin(&self, op: Op, index: usize, depth: i32) -> Result<(), &'static str> {
        match op {
            Op::Native(native) => self.check_native(native, index),
            Op::Return { frees_arguments: true } if depth == 0 => Ok(()),
            Op::Return { .. }
            | Op::CallPri
            | Op::JumpPri
            | Op::NativePri
            | Op::LoadControl(_)
            | Op::StoreControl(_)
            | Op::StoreRef(Mem::Data(_), _)
            | Op::Store(Mem::Frame(ARGUMENT_SIZE), _)
            | Op::Add(Mem::Frame(ARGUMENT_SIZE), _)
            | Op::OnBlock(BlockOp::Compare, _) => Err("is written by hand"),
            Op::OnBlock(_, bytes) if !self.script.is_data(bytes) => {
                Err("has a block of impossible size")
            }
            _ => Ok(()),
        }
    }

    fn check_native(&self, native: i32, call: usize) -> Result<(), &'static str> {
        self.arguments_of(call)?;
        match self.script.natives.get(native as usize) {
            None => Err("calls a native that does not exist"),
            Some(name) if FRAME_NATIVES.contains(&name.as_str()) => {
                Err("calls a native that reads its frame")
            }
            Some(_) => Ok(()),
        }
    }

    fn visit_memory(&mut self, op: Op, depth: i32) -> Result<(), &'static str> {
        match op.cell() {
            Some(Mem::Data(address)) if !self.script.is_data(address) || address % CELL != 0 => {
                return Err("names a cell outside the data")
            }
            Some(Mem::Frame(offset)) => self.visit_frame_cell(offset, depth)?,
            _ => {}
        }
        op.taken_address().map_or(Ok(()), |offset| self.pin(offset, depth))
    }

    fn pin(&mut self, offset: i32, depth: i32) -> Result<(), &'static str> {
        self.visit_frame_cell(offset, depth)?;
        match offset {
            ..0 => drop(self.pinned.insert(offset)),
            ARGUMENT_SIZE => return Err("names the size of its arguments"),
            _ => self.arguments_pinned = true,
        }
        Ok(())
    }

    fn visit_frame_cell(&mut self, offset: i32, depth: i32) -> Result<(), &'static str> {
        if offset % CELL != 0 || offset < -depth {
            return Err("names a cell outside its frame");
        }
        if (0..ARGUMENT_SIZE).contains(&offset) {
            return Err("names the frame of its caller");
        }
        self.arguments_pinned |= offset == ARGUMENT_SIZE;
        Ok(())
    }

    fn visit_registers(&mut self, op: Op, defined: &mut u8) -> Result<(), &'static str> {
        const BOTH: u8 = Reg::Pri.bit() | Reg::Alt.bit();
        if op.reads() & !*defined != 0 {
            return Err("reads a register before setting it");
        }
        *defined = match op {
            Op::Exchange if matches!(*defined, 0 | BOTH) => *defined,
            Op::Exchange => *defined ^ BOTH,
            Op::Call(_) => Reg::Pri.bit(),
            _ => *defined | op.writes(),
        };
        Ok(())
    }

    fn visit_stack(&mut self, op: Op, index: usize, depth: &mut i32) -> Result<(), &'static str> {
        *depth = match op {
            Op::Push(_) => *depth + CELL,
            Op::Pop(_) => *depth - CELL,
            Op::MoveStack(bytes) | Op::FreeStack(bytes) => *depth - bytes,
            Op::SetStackDepth(depth) => depth,
            Op::Call(_) => *depth - CELL - self.arguments_of(index)?,
            _ => *depth,
        };
        self.size = self.size.max(*depth);
        self.visit_top(op, *depth)
    }

    fn visit_top(&mut self, op: Op, depth: i32) -> Result<(), &'static str> {
        match op {
            Op::Push(_) | Op::MoveStack(..0) if depth % CELL != 0 => {
                return Err("splits a cell of the stack")
            }
            Op::Push(_) | Op::MoveStack(-4) => drop(self.pushed.insert(-depth)),
            Op::MoveStack(bytes @ ..0) => drop(self.arrays.insert((-depth, -depth - bytes))),
            _ if depth < 0 => return Err("frees more stack than it uses"),
            _ => {}
        }
        Ok(())
    }

    fn arguments_of(&self, call: usize) -> Result<i32, &'static str> {
        argument_bytes(self.steps, call).ok_or("passes a variable number of arguments")
    }
}

fn jumps_out(code: &[i32], steps: &[Step], blocks: &[BasicBlock], range: Range<u32>) -> Vec<u32> {
    let runs_on = |op: Op| {
        op.falls_through() && !matches!(op, Op::JumpPri | Op::StoreControl(Control::Instruction))
    };
    let lasts = blocks.iter().map(|block| steps[block.steps.end - 1]);
    lasts
        .flat_map(|last| {
            let following = runs_on(last.op).then_some(last.next);
            last.op.targets(code).into_iter().chain(following)
        })
        .filter(|address| !range.contains(address))
        .collect()
}

fn last_argument(steps: &[Step], cell: impl Fn(Op) -> Option<Mem>) -> i32 {
    let offset = |step: &Step| match cell(step.op) {
        Some(Mem::Frame(offset)) => Some(offset),
        _ => None,
    };
    let last = steps.iter().filter_map(offset).max();
    last.map_or(0, |offset| (offset - ARGUMENT_SIZE).max(0) / CELL)
}

fn named_cell(op: Op) -> Option<Mem> {
    op.cell().or(op.taken_address().map(Mem::Frame))
}

fn changed_cell(op: Op) -> Option<Mem> {
    match op {
        Op::Store(cell, _) | Op::Add(cell, _) => Some(cell),
        _ => None,
    }
}

fn merge(known: &mut Option<State>, state: State) -> Result<bool, &'static str> {
    let merged = match *known {
        Some(before) if before.depth != state.depth => {
            return Err("joins paths with different stacks")
        }
        Some(before) => State { defined: before.defined & state.defined, ..before },
        None => state,
    };
    Ok(known.replace(merged) != Some(merged))
}

pub struct Function {
    pub end: u32,
    pub steps: Vec<Step>,
    pub blocks: Vec<BasicBlock>,
    pub layout: Result<FrameLayout, &'static str>,
    pub arguments: i32,
    pub changed_arguments: i32,
    pub callers: Vec<u32>,
    jumps: Vec<u32>,
    pub is_called: bool,
}

struct Call {
    caller: u32,
    step: usize,
    callee: u32,
    passed: i32,
}

pub struct Program {
    pub functions: BTreeMap<u32, Function>,
    pub interpreted: HashSet<u32>,
    pub patchers: HashSet<u32>,
    pub linked: HashSet<u32>,
    pub resumed: HashSet<u32>,
}

impl Program {
    pub fn new(script: &Script) -> Self {
        let mut program = Self {
            functions: read_functions(script),
            interpreted: HashSet::new(),
            patchers: HashSet::new(),
            linked: HashSet::new(),
            resumed: HashSet::new(),
        };
        program.interpreted =
            program.leading_to(|op| matches!(op, Op::Halt(error::EXIT | error::SLEEP)));
        program.patchers =
            program.leading_to(|op| matches!(op, Op::LoadControl(Control::Code | Control::Data)));

        program.linked = &program.patchers | &program.leading_to(walks_frames);

        let ending = program.leading_to(|op| matches!(op, Op::Halt(0) | Op::Call(0)));
        let calls = program.calls();
        let walks = |call: &&Call| program.functions[&call.callee].has(walks_frames);
        program.resumed = calls.iter().filter(walks).map(|call| call.caller).collect();
        let functions = &program.functions;
        let reading_alt = calls.iter().filter(|call| {
            let caller = &functions[&call.caller];
            caller.layout.is_err() && reads_alt_after(&script.code, &caller.steps, call.step)
        });
        let short = calls.iter().filter(|call| call.passed < functions[&call.callee].arguments);
        let taken =
            calls.iter().filter(|call| call.passed < functions[&call.callee].changed_arguments);

        let refused: [(HashSet<u32>, _); 5] = [
            (program.interpreted.clone(), "may exit or sleep"),
            (ending, "may end the script"),
            (reading_alt.map(|call| call.callee).collect(), "returns a value in ALT"),
            (short.map(|call| call.caller).collect(), "passes too few arguments"),
            (taken.map(|call| call.callee).collect(), "changes what its caller keeps"),
        ];
        for (addresses, reason) in refused {
            program.refuse(addresses, reason);
        }
        program
    }

    fn refuse(&mut self, functions: HashSet<u32>, reason: &'static str) {
        for address in functions {
            if let Some(Function { layout: layout @ Ok(_), .. }) = self.functions.get_mut(&address)
            {
                *layout = Err(reason);
            }
        }
    }

    pub fn leading_to(&self, is_kind: impl Fn(Op) -> bool) -> HashSet<u32> {
        let functions = self.functions.iter().filter(|(_, function)| function.has(&is_kind));
        self.reach(functions.map(|(&address, _)| address).collect(), |function| &function.callers)
    }

    fn reach(&self, mut pending: Vec<u32>, next: impl Fn(&Function) -> &[u32]) -> HashSet<u32> {
        let mut found = HashSet::new();
        while let Some(address) = pending.pop() {
            if let Some(function) = self.functions.get(&address).filter(|_| found.insert(address)) {
                pending.extend(next(function));
            }
        }
        found
    }

    fn calls(&self) -> Vec<Call> {
        let calls = self.functions.iter().flat_map(|(&caller, function)| {
            function.calls().map(move |(step, target)| {
                let passed = argument_bytes(&function.steps, step).unwrap_or(0) / CELL;
                (target, Call { caller, step, callee: target, passed })
            })
        });
        calls
            .flat_map(|(target, call)| {
                let callees = self.reach(vec![target], |function| &function.jumps);
                callees.into_iter().map(move |callee| Call { callee, ..call })
            })
            .collect()
    }
}

impl Function {
    fn read(script: &Script, range: Range<u32>, is_called: bool) -> Self {
        let steps = decode(&script.code, range.clone());
        let entry: Vec<usize> = (0..steps.len()).take(1).collect();
        let blocks = basic_blocks(&script.code, &steps, &entry, |_| false);
        Self {
            end: range.end,
            layout: frame_layout(script, &steps, &blocks),
            arguments: last_argument(&steps, named_cell),
            changed_arguments: last_argument(&steps, changed_cell),
            jumps: jumps_out(&script.code, &steps, &blocks, range),
            callers: Vec::new(),
            blocks,
            steps,
            is_called,
        }
    }

    fn has(&self, is_kind: impl Fn(Op) -> bool) -> bool {
        self.steps.iter().any(|step| is_kind(step.op))
    }

    fn leads_to(&self, address: u32) -> bool {
        step_at(&self.steps, address)
            .is_some_and(|step| self.blocks.iter().any(|block| block.steps.contains(&step)))
    }

    fn calls(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.steps.iter().enumerate().filter_map(|(index, step)| match step.op {
            Op::Call(target) => Some((index, target)),
            _ => None,
        })
    }
}

fn read_functions(script: &Script) -> BTreeMap<u32, Function> {
    let code_end = script.code.len() as u32 * CELL as u32;
    let called = find_functions(&script.code, &script.entry_points);
    let mut starts = called.clone();
    let mut functions: BTreeMap<u32, Function> = BTreeMap::new();
    while functions.len() < starts.len() {
        let ends = starts.iter().copied().skip(1).chain([code_end]);
        for (&start, end) in starts.iter().zip(ends) {
            if functions.get(&start).is_none_or(|function| function.end != end) {
                let is_called = called.contains(&start);
                functions.insert(start, Function::read(script, start..end, is_called));
            }
        }
        let is_code = |&to: &u32| (1..code_end).contains(&to) && to.is_multiple_of(CELL as u32);
        let is_reached = |to| {
            let around = functions.range(..=to).next_back();
            around.is_some_and(|(_, function)| function.leads_to(to))
        };
        let jumps = functions.values().flat_map(|function| &function.jumps).copied();
        starts.extend(jumps.filter(is_code).filter(|&to| !is_reached(to)));
    }
    link(&mut functions, &starts);
    functions
}

fn link(functions: &mut BTreeMap<u32, Function>, starts: &BTreeSet<u32>) {
    let mut callers: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&start, function) in functions.iter_mut() {
        let around = |&to: &u32| starts.range(..=to).next_back().copied();
        function.jumps = function.jumps.iter().filter_map(around).collect();
        let calls = function.calls().map(|(_, target)| target);
        for to in calls.chain(function.jumps.iter().copied()) {
            callers.entry(to).or_default().push(start);
        }
    }
    for (address, callers) in callers {
        functions.entry(address).and_modify(|function| function.callers = callers);
    }
}

fn walks_frames(op: Op) -> bool {
    let is_link = |offset| (0..ARGUMENT_SIZE).contains(&offset);
    match op {
        Op::LoadControl(register) | Op::StoreControl(register) => {
            matches!(register, Control::Stack | Control::Frame)
        }
        _ => {
            matches!(op.cell(), Some(Mem::Frame(offset)) if is_link(offset))
                || op.taken_address().is_some_and(is_link)
        }
    }
}

fn reads_alt_after(code: &[i32], steps: &[Step], call: usize) -> bool {
    let mut pending = vec![call + 1];
    let mut seen = HashSet::new();
    while let Some(index) = pending.pop() {
        let Some(step) = steps.get(index).filter(|_| seen.insert(index)) else {
            continue;
        };
        if step.op.reads() & Reg::Alt.bit() != 0 || step.op == Op::Exchange {
            return true;
        }
        if step.op.writes() & Reg::Alt.bit() == 0 {
            pending.extend(
                step.op.targets(code).into_iter().filter_map(|target| step_at(steps, target)),
            );
            pending.extend(step.op.falls_through().then_some(index + 1));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Machine;

    #[test]
    fn splits_code_that_only_jumps_reach() {
        let source = "
            proc
            jump generated
            retn
            proc
            retn
            nop
            nop
            generated:
            jump elsewhere
            nop
            elsewhere:
            retn";
        let machine = Machine::new(source);
        let functions = read_functions(&unsafe { Script::read(&machine.amx) });
        let starts = functions.iter().map(|(&start, function)| (start, function.is_called));
        assert_eq!(starts.collect::<Vec<_>>(), [(8, true), (24, true), (40, false)]);
        assert_eq!(functions[&40].callers, [8]);
    }
}
