use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::mem;
use std::ptr;
use std::time::{Duration, Instant};

use cranelift_frontend::FunctionBuilderContext;

use crate::amx::{self, Amx, Callback, Exec, Interpreter, Script, CELL};
use crate::analysis::{kept_addresses, Function, Program};
use crate::cache::CodeCache;
use crate::codegen::{is_intrinsic, Compiler, Draft, MachineCode, Unit};
use crate::opcode::{decode, step_at, Control, Op, Step};
use crate::platform;
use crate::runtime::{Enter, Entry, Registers};

const PUSH_ALT: i32 = 37;
const RETN: i32 = 48;
const SYSREQ_C: i32 = 123;

const fn way_in(number: usize) -> [i32; 4] {
    [PUSH_ALT, SYSREQ_C, !(number as i32), RETN]
}

const WAY_IN_CELLS: usize = way_in(0).len();

#[derive(Clone)]
pub struct Host {
    pub amx: *mut Amx,
    pub data: *mut u8,
    pub live_code: *mut i32,
    pub exec: Exec,
    pub callback: Callback,
    pub is_watched: bool,
    pub stack_limit: *const u8,
    pub script: Script,
}

impl Host {
    pub fn code_index(&self, address: i32) -> Option<usize> {
        let Script { data_offset, code_offset, code, .. } = &self.script;
        let offset = usize::try_from(address.wrapping_add(data_offset - code_offset)).ok()?;
        let index = offset / CELL as usize;
        (offset % CELL as usize == 0 && index < code.len()).then_some(index)
    }

    pub fn native_entry(&self, native: i32) -> Option<*const u8> {
        let index = usize::try_from(native).ok()?;
        let offset = self.script.natives_offset as usize + index * amx::TABLE_ENTRY;
        (!self.is_watched && index < self.script.natives.len())
            .then(|| unsafe { (*self.amx).base.cast_const().add(offset) })
    }

    pub unsafe fn cell(&self, address: i32) -> *mut i32 {
        self.data.offset(address as isize) as *mut i32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    Optimized { arguments: Option<i32> },
    Baseline,
}

pub struct CompiledFunction {
    pub code: usize,
    pub changes: i32,
    pub emulated: u32,
    pub end: u32,
    has_way_in: bool,
    tier: Tier,
    callers: Vec<u32>,
    number: Option<usize>,
}

#[derive(Clone, Copy)]
pub struct Entered {
    pub address: u32,
    pub arguments: i32,
    pub entry: Option<Entry>,
}

pub struct Jit {
    pub host: Host,
    pub functions: BTreeMap<u32, CompiledFunction>,
    pub patchers: HashSet<u32>,
    pub linked: HashSet<u32>,
    pub seen_by_debuggers: HashSet<u32>,
    /// The last element serves every address outside the script.
    pub code_table: Box<[usize]>,
    missing: usize,
    gone: usize,
    pub enter: Enter,
    callback: Option<Callback>,
    pub entered: Vec<Entered>,
    pub left: Registers,
    pub failed: Registers,
    is_outdated: bool,
    changed: HashSet<usize>,
    found_entries: BTreeSet<u32>,
    wanted: BTreeSet<u32>,
    drafted: Vec<(Vec<u32>, i32)>,
    compiler: Compiler,
    cache: CodeCache,
}

// SAFETY: only the thread of the script uses the pointers.
unsafe impl Send for Jit {}
unsafe impl Sync for Jit {}

unsafe extern "C" fn enter_nothing(_data: *mut u8, _state: *mut Registers, _code: usize) {}

impl Jit {
    pub unsafe fn new(amx: *mut Amx, Interpreter { exec, callback }: Interpreter) -> Box<Self> {
        let script = Script::read(&*amx);
        Self::with_host(Host {
            amx,
            data: amx::data(&*amx),
            live_code: amx::code(&*amx).as_ptr().cast_mut(),
            exec,
            callback: (*amx).callback,
            is_watched: !ptr::fn_addr_eq((*amx).callback, callback),
            stack_limit: platform::stack_limit(),
            script,
        })
    }

    pub fn renewed(&mut self) -> Box<Self> {
        self.changed.clear();
        let mut jit = Self::with_host(self.host.clone());
        jit.found_entries.clone_from(&self.found_entries);
        jit
    }

    /// Boxed because compiled code holds its address.
    fn with_host(host: Host) -> Box<Self> {
        let code_table = vec![0; host.script.code.len() + 1].into();
        Box::new(Self {
            host,
            functions: BTreeMap::new(),
            patchers: HashSet::new(),
            linked: HashSet::new(),
            seen_by_debuggers: HashSet::new(),
            code_table,
            missing: 0,
            gone: 0,
            enter: enter_nothing,
            callback: None,
            entered: Vec::new(),
            left: Registers::default(),
            failed: Registers::default(),
            is_outdated: false,
            changed: HashSet::new(),
            found_entries: BTreeSet::new(),
            wanted: BTreeSet::new(),
            drafted: Vec::new(),
            compiler: Compiler::new(),
            cache: CodeCache::new(),
        })
    }

    pub fn compile(&mut self, threads: usize, baseline_share: u32) -> Summary {
        let start = Instant::now();
        let program = Program::new(&self.host.script);
        let is_compiled = |address: &u32| !program.interpreted.contains(address);
        let functions = program.functions.iter().filter(|(address, _)| is_compiled(address));
        self.functions = functions
            .map(|(&address, function)| {
                (address, CompiledFunction::new(address, function, baseline_share))
            })
            .collect();
        self.patchers.clone_from(&program.patchers);
        self.linked.clone_from(&program.linked);
        if self.host.script.has_symbols {
            self.seen_by_debuggers = program.leading_to(|op| self.calls_native(op));
        }
        self.number_functions();

        let units = self.units(&program.resumed);
        let codes = self.compiler.compile_all(self, &program, &units, threads);
        let optimized = units.iter().filter(|unit| matches!(unit, Unit::Optimized(_))).count();
        let bytes: usize = codes.iter().map(|code| code.bytes.len()).sum();
        let summary = Summary {
            functions: self.functions.len() as u32,
            optimized: optimized as u32,
            bytes: bytes as u32,
            seconds: start.elapsed().as_secs_f32(),
        };
        self.add(units, &codes);
        summary
    }

    fn calls_native(&self, op: Op) -> bool {
        let name = |native: i32| self.host.script.natives.get(native as usize);
        match op {
            Op::Native(native) => !name(native).is_some_and(|name| is_intrinsic(name)),
            _ => op == Op::NativePri,
        }
    }

    fn number_functions(&mut self) {
        for (&address, function) in &mut self.functions {
            if function.has_way_in {
                function.number = Some(self.entered.len());
                self.entered.push(Entered {
                    address,
                    arguments: function.passed_arguments(),
                    entry: None,
                });
            }
        }
    }

    fn units(&self, resumed: &HashSet<u32>) -> Vec<Unit> {
        let functions = self.functions.iter().flat_map(|(&address, function)| {
            let is_optimized = self.is_optimized(address);
            let has_found_entries =
                self.found_entries.range(address..function.end).next().is_some();
            let has_baseline = !is_optimized || resumed.contains(&address) || has_found_entries;
            let steps = if has_baseline { self.decode_function(address) } else { Vec::new() };
            [
                is_optimized.then_some(Unit::Optimized(address)),
                is_optimized.then_some(Unit::Adapter(address)),
                (!steps.is_empty()).then(|| Unit::Baseline(self.entries(address, &steps))),
            ]
        });
        let entry_points = self.host.script.entry_points.iter();
        let entries = entry_points
            .filter(|&&address| self.is_optimized(address))
            .filter_map(|address| self.functions[address].number.map(Unit::Entry));
        [Unit::Missing, Unit::Gone, Unit::Enter, Unit::Callback]
            .into_iter()
            .chain(functions.flatten())
            .chain(entries)
            .collect()
    }

    fn add(&mut self, units: Vec<Unit>, codes: &[MachineCode]) {
        let starts = self.cache.add(&units, codes);
        for (unit, start) in units.into_iter().zip(starts) {
            unsafe { self.publish(unit, start) };
        }
    }

    unsafe fn publish(&mut self, unit: Unit, start: usize) {
        match unit {
            Unit::Missing => {
                self.missing = start;
                self.code_table.fill(start);
            }
            Unit::Gone => self.gone = start,
            Unit::Enter => self.enter = mem::transmute::<usize, Enter>(start),
            Unit::Callback => self.callback = Some(mem::transmute::<usize, Callback>(start)),
            Unit::Optimized(address) => {
                self.functions.entry(address).and_modify(|function| function.code = start);
            }
            Unit::Entry(number) => {
                self.entered[number].entry = Some(mem::transmute::<usize, Entry>(start))
            }
            Unit::Adapter(address) => self.code_table[cell(address)] = start,
            Unit::Baseline(entries) => {
                let skipped = self.is_optimized(entries[0]) as usize;
                for &entry in &entries[skipped..] {
                    self.code_table[cell(entry)] = start;
                }
                self.functions.entry(entries[0]).and_modify(|function| function.emulated = 0);
            }
        }
    }

    /// The script must not be running.
    pub unsafe fn catch_up(&mut self, running: Option<&Self>) {
        let code = &self.host.script.code;
        let changed: Vec<(usize, i32)> = match running {
            Some(jit) => {
                jit.changed.iter().map(|&index| (index, jit.host.script.code[index])).collect()
            }
            None => {
                let cells = amx::code(&*self.host.amx).iter().copied().enumerate();
                cells.filter(|&(index, value)| code[index] != value).collect()
            }
        };
        for (index, value) in changed {
            self.change_code(index, value);
        }

        let found =
            running.iter().flat_map(|jit| jit.found_entries.difference(&self.found_entries));
        for entry in found.copied().collect::<Vec<_>>() {
            if let Some((start, _)) = self.function_at(entry) {
                self.request(start, entry, 0);
            }
        }
    }

    /// The script must not be running.
    pub unsafe fn install(&mut self) {
        let Some(callback) = self.callback else {
            return;
        };
        for (number, function) in self.entered.iter().enumerate() {
            (self.host.live_code.add(cell(function.address)) as *mut [i32; 4])
                .write(way_in(number));
        }
        (*self.host.amx).callback = callback;
    }

    /// The script must not be running.
    pub unsafe fn uninstall(&mut self) {
        for function in mem::take(&mut self.entered) {
            let start = cell(function.address);
            let code = &self.host.script.code[start..start + WAY_IN_CELLS];
            self.host.live_code.add(start).copy_from_nonoverlapping(code.as_ptr(), code.len());
        }
        (*self.host.amx).callback = self.host.callback;
    }

    #[cfg(test)]
    pub fn discard_code(&mut self) {
        self.code_table.fill(self.missing);
        self.entered.iter_mut().for_each(|function| function.entry = None);
    }

    pub fn is_outdated(&self) -> bool {
        self.is_outdated
    }
}

impl Jit {
    pub fn tier(&self, address: u32) -> Option<Tier> {
        self.functions.get(&address).map(|function| function.tier)
    }

    pub fn is_optimized(&self, address: u32) -> bool {
        matches!(self.tier(address), Some(Tier::Optimized { .. }))
    }

    pub fn passed_arguments(&self, address: u32) -> i32 {
        self.functions[&address].passed_arguments()
    }

    pub fn is_left_by(&self, op: Op) -> bool {
        match op {
            Op::Call(target) => !self.is_optimized(target) || self.linked.contains(&target),
            Op::CallPri | Op::JumpPri | Op::StoreControl(Control::Instruction) => true,
            _ => false,
        }
    }

    pub fn decode_function(&self, start: u32) -> Vec<Step> {
        decode(&self.host.script.code, start..self.functions[&start].end)
    }

    pub fn table_index(&self, address: i32) -> usize {
        let index = (address as u32).rotate_right(CELL.trailing_zeros()) as usize;
        index.min(self.code_table.len() - 1)
    }

    pub fn code_for(&self, address: i32) -> Option<usize> {
        Some(self.code_table[self.table_index(address)]).filter(|&code| code != self.missing)
    }

    pub fn function_at(&self, address: u32) -> Option<(u32, &CompiledFunction)> {
        let (&start, function) = self.functions.range(..=address).next_back()?;
        (address < function.end).then_some((start, function))
    }

    pub fn has_registers_at(&self, address: i32) -> bool {
        let address = address as u32;
        let function = self.function_at(address).filter(|&(start, _)| self.is_optimized(start));
        function.is_some_and(|(start, _)| {
            let steps = self.decode_function(start);
            let call = steps.iter().find(|step| step.next == address).map(|step| step.op);
            !matches!(call, Some(Op::Call(target)) if self.linked.contains(&target))
        })
    }

    pub fn statement_at(&self, next: i32) -> Option<i32> {
        let next = next as u32;
        let (start, _) = self.function_at(next.checked_sub(1)?)?;
        let steps = self.decode_function(start);
        let mut starts = steps.iter().filter(|step| step.op == Op::Break).map(|step| step.next);
        let first = starts.next()?;
        Some(starts.take_while(|&start| start < next).last().unwrap_or(first) as i32)
    }

    fn entries(&self, start: u32, steps: &[Step]) -> Vec<u32> {
        let found = self.found_entries.range(start..self.functions[&start].end);
        let returns = steps.iter().filter(|step| self.is_left_by(step.op)).map(|step| step.next);
        let mut entries: BTreeSet<u32> =
            returns.chain(kept_addresses(steps)).chain(found.copied()).collect();
        entries.retain(|&entry| entry != start && step_at(steps, entry).is_some());
        [start].into_iter().chain(entries).collect()
    }

    pub fn request(&mut self, start: u32, address: u32, instructions: u32) {
        if address != start {
            self.found_entries.insert(address);
        }
        if let Some(function) = self.functions.get_mut(&start) {
            function.emulated += instructions;
        }
        self.wanted.insert(start);
    }

    pub fn draft(&mut self, time: Duration) -> Vec<Draft> {
        let started = Instant::now();
        let mut context = FunctionBuilderContext::new();
        let mut drafts = Vec::new();
        self.drafted.clear();
        while let Some(start) = self.wanted.pop_first() {
            let entries = self.entries(start, &self.decode_function(start));
            if entries.iter().any(|&entry| self.code_for(entry as i32).is_none()) {
                let unit = Unit::Baseline(entries.clone());
                drafts.push(self.compiler.translate(self, None, &unit, &mut context));
                self.drafted.push((entries, self.functions[&start].changes));
            }
            if started.elapsed() >= time {
                break;
            }
        }
        drafts
    }

    pub fn add_drafted(&mut self, codes: Vec<MachineCode>) {
        let drafted = mem::take(&mut self.drafted).into_iter().zip(codes);
        let (units, codes): (Vec<_>, Vec<_>) = drafted
            .filter(|((entries, changes), _)| self.functions[&entries[0]].changes == *changes)
            .map(|((entries, _), code)| (Unit::Baseline(entries), code))
            .unzip();
        if !units.is_empty() {
            self.add(units, &codes);
        }
    }

    pub fn compile_at(&mut self, address: u32) -> bool {
        let Some((start, _)) = self.function_at(address) else {
            return false;
        };
        let steps = self.decode_function(start);
        if step_at(&steps, address).is_none() {
            return false;
        }
        self.request(start, address, 0);
        let unit = Unit::Baseline(self.entries(start, &steps));
        let draft = self.compiler.translate(self, None, &unit, &mut FunctionBuilderContext::new());
        self.add(vec![unit], &[draft.assemble()]);
        true
    }

    pub fn change_code(&mut self, index: usize, value: i32) -> bool {
        if mem::replace(&mut self.host.script.code[index], value) == value {
            return false;
        }

        self.changed.insert(index);
        let function = self.function_at((index as i32 * CELL) as u32);
        let is_way_in = |&(start, function): &(u32, &CompiledFunction)| {
            function.number.is_some() && index < cell(start) + WAY_IN_CELLS
        };
        if !function.as_ref().is_some_and(is_way_in) {
            unsafe { self.host.live_code.add(index).write(value) };
        }

        let Some(start) =
            function.map(|(start, _)| start).filter(|&start| !self.is_block_size(start, index))
        else {
            return false;
        };
        self.outdate(start);
        true
    }

    fn is_block_size(&self, start: u32, index: usize) -> bool {
        let is_it =
            |step: &Step| matches!(step.op, Op::OnBlock(..)) && cell(step.address) + 1 == index;
        self.tier(start) == Some(Tier::Baseline) && self.decode_function(start).iter().any(is_it)
    }

    fn outdate(&mut self, start: u32) {
        let mut pending = vec![start];
        while let Some(address) = pending.pop() {
            let Some(function) = self.functions.get_mut(&address) else {
                continue;
            };
            function.code = self.gone;
            function.changes += 1;
            if mem::replace(&mut function.tier, Tier::Baseline) != Tier::Baseline {
                self.is_outdated = true;
                if !self.linked.contains(&address) {
                    pending.extend(&function.callers);
                }
            }
            if let Some(number) = function.number {
                self.entered[number].entry = None;
            }
            self.code_table[cell(address)..cell(function.end)].fill(self.missing);
        }
    }
}

impl CompiledFunction {
    fn new(address: u32, function: &Function, baseline_share: u32) -> Self {
        let tier = match &function.layout {
            Ok(layout) if hash(address) % 100 >= baseline_share => Tier::Optimized {
                arguments: (!layout.arguments_pinned).then_some(function.arguments),
            },
            _ => Tier::Baseline,
        };
        let way_in = address..address + WAY_IN_CELLS as u32 * CELL as u32;
        let mut covered = function.steps.iter().take_while(|step| way_in.contains(&step.address));
        let is_reserved_for_later = covered.any(|step| step.op == Op::Nop);
        Self {
            code: 0,
            changes: 0,
            emulated: 0,
            end: function.end,
            has_way_in: function.is_called && way_in.end <= function.end && !is_reserved_for_later,
            tier,
            callers: function.callers.clone(),
            number: None,
        }
    }

    fn passed_arguments(&self) -> i32 {
        match self.tier {
            Tier::Optimized { arguments: Some(arguments) } => arguments,
            _ => 0,
        }
    }
}

fn hash(address: u32) -> u32 {
    address.wrapping_mul(0x9E37_79B1) >> 16
}

fn cell(address: u32) -> usize {
    address as usize / CELL as usize
}

#[repr(C)]
pub struct Summary {
    functions: u32,
    optimized: u32,
    bytes: u32,
    seconds: f32,
}

impl std::fmt::Display for Summary {
    fn fmt(&self, text: &mut std::fmt::Formatter) -> std::fmt::Result {
        let Self { functions, optimized, bytes, seconds } = self;
        let (kilobytes, milliseconds) = (bytes / 1024, seconds * 1000.0);
        write!(
            text,
            "{functions} functions ({optimized} optimized), {kilobytes} KB in {milliseconds:.0} ms"
        )
    }
}
