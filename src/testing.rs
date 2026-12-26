use std::backtrace::Backtrace;
use std::collections::HashMap;
use std::ffi::c_long;
use std::mem::MaybeUninit;
use std::ptr;

use crate::amx::{error, Amx, Interpreter, AMX_FLAG_DEBUG, CELL};
use crate::jit::Jit;
use crate::opcode::MNEMONICS;
use crate::runtime;

type Native = unsafe extern "C" fn(*mut Amx, *const i32) -> i32;

const NATIVES: [(&str, Native); 16] = [
    ("join", join_digits),
    ("join_calls", join_calls),
    ("is_deeper", is_deeper),
    ("fail", fail),
    ("float", float),
    ("floatadd", floatadd),
    ("floatsub", floatsub),
    ("floatmul", floatmul),
    ("floatdiv", floatdiv),
    ("floatcmp", floatcmp),
    ("floatsqroot", floatsqroot),
    ("floatabs", floatabs),
    ("floatfract", floatfract),
    ("floatround", floatround),
    ("min", min),
    ("max", max),
];

pub const INTERPRETED: i32 = 99;
pub const INTERPRETER: Interpreter = Interpreter { exec: interpret, callback: call_native };
const ENTRY: i32 = 8;
const HEADER_CELLS: usize = 14;
pub const GLOBALS: i32 = 64;
pub const STACK_TOP: i32 = 64 * 1024;
const TABLE_MNEMONICS: [(&str, i32); 2] = [("switch", 129), ("casetbl", 130)];

pub fn assemble(source: &str) -> Vec<i32> {
    let mut names = labels(source, 0);
    names.extend(MNEMONICS.iter().chain(&TABLE_MNEMONICS).copied());
    names.extend(NATIVES.iter().zip(0..).map(|((name, _), index)| (*name, index)));
    let cell = |word: &str| {
        let float = || word.parse().ok().map(|float: f32| float.to_bits() as i32);
        let value = names.get(word).copied().or_else(|| word.parse().ok()).or_else(float);
        value.unwrap_or_else(|| panic!("{word} is neither a name nor a number"))
    };
    let instructions = lines(source).filter(|line| !line.ends_with(':'));
    instructions.flat_map(str::split_whitespace).map(cell).collect()
}

fn labels(source: &str, start: i32) -> HashMap<&str, i32> {
    let mut address = start;
    let mut labels = HashMap::new();
    for line in lines(source) {
        match line.strip_suffix(':') {
            Some(label) => drop(labels.insert(label, address)),
            None => address += CELL * line.split_whitespace().count() as i32,
        }
    }
    labels
}

fn lines(source: &str) -> impl Iterator<Item = &str> {
    source.lines().map(str::trim).filter(|line| !line.is_empty())
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Optimized,
    Baseline,
    Emulated,
}

pub const MODES: [Mode; 3] = [Mode::Optimized, Mode::Baseline, Mode::Emulated];

pub struct Machine {
    pub amx: Box<Amx>,
    image: Vec<i32>,
    code: usize,
    data: usize,
}

impl Machine {
    pub fn new(source: &str) -> Self {
        let pointers = NATIVES.iter().flat_map(|&(_, native)| {
            let native = native as *const () as usize;
            [native as i32, (native >> 32) as i32]
        });
        let names = NATIVES.iter().flat_map(|(name, _)| name.bytes().chain([0]));
        let names: Vec<u8> = [31, 0].into_iter().chain(names).collect();
        let names = names
            .chunks(4)
            .map(|part| part.iter().rev().fold(0, |cell, &byte| cell << 8 | byte as i32));
        let mut image = vec![0; HEADER_CELLS];
        image.extend([ENTRY, 0]);
        image.extend(pointers);
        let name_table = image.len();
        image.extend(names);
        let code = image.len();
        image.extend(assemble(&format!("halt 0\n{source}")));
        let data = image.len();
        image.resize(data + (STACK_TOP / CELL) as usize + 1, 0);

        let [code_offset, data_offset, name_table] =
            [code, data, name_table].map(|cell| cell as i32 * CELL);
        let publics = HEADER_CELLS as i32 * CELL;
        let end = data_offset + STACK_TOP + CELL;
        let segments = [code_offset, data_offset, data_offset + GLOBALS, end, -1];
        let tables = [publics, publics + 8, name_table, name_table, name_table, name_table];
        image[3..HEADER_CELLS].copy_from_slice(&[&segments[..], &tables[..]].concat());

        let mut amx = Box::new(MaybeUninit::<Amx>::zeroed());
        let amx = unsafe {
            let fields = amx.as_mut_ptr();
            (*fields).base = image.as_mut_ptr().cast();
            (*fields).callback = call_native;
            ((*fields).hea, (*fields).hlw) = (GLOBALS, GLOBALS);
            ((*fields).stk, (*fields).stp) = (STACK_TOP, STACK_TOP);
            Box::from_raw(Box::into_raw(amx).cast())
        };
        Self { amx, image, code, data }
    }

    pub fn attach_debugger(&mut self) {
        self.image[2] = AMX_FLAG_DEBUG as i32;
        self.amx.debug = Some(see_statement);
    }

    pub fn follow_natives(&mut self) {
        self.amx.callback = see_native;
    }

    pub fn followed_natives(&self) -> c_long {
        self.amx.user_tags[1]
    }

    pub fn trace(&self) -> Trace {
        let cells = |from: i32, bytes: i32| {
            let [from, count] = [from, bytes].map(|bytes| (bytes / CELL) as usize);
            self.image[self.data..].get(from..from.wrapping_add(count)).unwrap_or_default()
        };
        let mut frm = self.amx.frm;
        let locals = cells(self.amx.stk, frm - self.amx.stk).to_vec();
        let mut calls = Vec::new();
        while let &[caller, next, size] = cells(frm, 3 * CELL) {
            calls.push((next, cells(frm + 3 * CELL, size).to_vec()));
            if caller <= frm {
                break;
            }
            frm = caller;
        }
        Trace { statement: self.amx.user_tags[0], next: self.amx.cip, locals, calls }
    }

    pub fn compile(&mut self, mode: Mode) -> Box<Jit> {
        let mut jit = unsafe { Jit::new(&mut *self.amx, INTERPRETER) };
        jit.compile(1, if mode == Mode::Baseline { 100 } else { 0 });
        if mode == Mode::Emulated {
            jit.discard_code();
        }
        unsafe { jit.install() };
        jit
    }

    pub fn code(&self) -> &[i32] {
        &self.image[self.code..self.data]
    }

    pub fn call(&mut self, arguments: &[i32]) -> Result<i32, i32> {
        let start = self.code + (ENTRY / CELL) as usize;
        let [37, 123, function, 48] = self.image[start..start + 4] else {
            return Err(INTERPRETED);
        };
        let stack = [&[self.amx.alt, 0, CELL * arguments.len() as i32], arguments].concat();
        let top = self.data + (self.amx.stk / CELL) as usize - stack.len();
        self.image[top..top + stack.len()].copy_from_slice(&stack);

        let mut value = 0;
        let callback = self.amx.callback;
        let frame = &raw mut self.image[top];
        match unsafe { callback(&mut *self.amx, function, &mut value, frame) } {
            0 => Ok(value),
            error => Err(error),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Trace {
    pub statement: c_long,
    pub next: i32,
    pub locals: Vec<i32>,
    pub calls: Vec<(i32, Vec<i32>)>,
}

pub fn run(source: &str, arguments: &[i32]) -> Result<i32, i32> {
    let mut machine = Machine::new(source);
    let _jit = machine.compile(Mode::Optimized);
    let result = machine.call(arguments);
    let [optimized, baseline, emulated] = MODES.map(|mode| {
        let mut machine = Machine::new(source);
        machine.attach_debugger();
        let _jit = machine.compile(mode);
        let result = machine.call(arguments);
        let has_trace = result.is_err_and(|error| error != error::STACK);
        (result, has_trace.then(|| machine.trace()))
    });
    assert_eq!(optimized, baseline, "the tiers disagree on {arguments:?}");
    assert_eq!(emulated, baseline, "the emulator disagrees on {arguments:?}");
    assert_eq!(result, optimized.0, "debug information changes the result for {arguments:?}");
    result
}

pub fn assert_trace(source: &str, arguments: &[i32], locals: &[i32], calls: &[(&str, &[i32])]) {
    let labels = labels(source, ENTRY);
    let calls = calls.iter().map(|&(label, arguments)| (labels[label], arguments.to_vec()));
    let expected = Trace {
        statement: labels["statement"] as c_long,
        next: labels["failed"],
        locals: locals.to_vec(),
        calls: calls.chain([(0, arguments.to_vec())]).collect(),
    };
    for mode in MODES {
        let mut machine = Machine::new(source);
        machine.attach_debugger();
        let _jit = machine.compile(mode);
        machine.call(arguments).expect_err("the script fails");
        assert_eq!(machine.trace(), expected);
    }
}

unsafe extern "C" fn see_statement(amx: *mut Amx) -> i32 {
    (*amx).user_tags[0] = (*amx).cip as c_long;
    0
}

unsafe extern "C" fn see_native(
    amx: *mut Amx,
    index: i32,
    value: *mut i32,
    parameters: *mut i32,
) -> i32 {
    (*amx).user_tags[1] += 1;
    call_native(amx, index, value, parameters)
}

unsafe extern "C" fn interpret(amx: *mut Amx, value: *mut i32, _index: i32) -> i32 {
    let base = (*amx).base as *mut i32;
    let [code, data] = [3, 4].map(|field| base.byte_offset(*base.add(field) as isize));
    let cell = |address: i32| data.byte_offset(address as isize);
    let Amx { mut cip, mut frm, mut stk, mut pri, mut alt, .. } = *amx;
    loop {
        let [opcode, operand] = (code.byte_offset(cip as isize) as *const [i32; 2]).read();
        let (name, _) = MNEMONICS.iter().find(|(_, number)| *number == opcode).unwrap_or(&("", 0));
        cip += if ["add", "proc"].contains(name) { CELL } else { 2 * CELL };
        match *name {
            "load.s.pri" => pri = *cell(frm + operand),
            "load.s.alt" => alt = *cell(frm + operand),
            "const.pri" => pri = operand,
            "stack" => stk += operand,
            "add" => pri += alt,
            "add.c" => pri += operand,
            "proc" => {
                stk -= CELL;
                *cell(stk) = frm;
                frm = stk;
            }
            "retn" => {
                let size = *cell(stk + 2 * CELL);
                (frm, cip) = (*cell(stk), *cell(stk + CELL));
                stk += 3 * CELL + size;
            }
            "halt" if operand == 0 => {
                *value = pri;
                return 0;
            }
            _ => return INTERPRETED,
        }
    }
}

unsafe extern "C" fn call_native(
    amx: *mut Amx,
    index: i32,
    value: *mut i32,
    parameters: *mut i32,
) -> i32 {
    (*amx).error = 0;
    *value = NATIVES[index as usize].1(amx, parameters);
    (*amx).error
}

unsafe extern "C" fn join_digits(_amx: *mut Amx, parameters: *const i32) -> i32 {
    *parameters.add(1) * 10 + *parameters.add(2)
}

unsafe extern "C" fn join_calls(amx: *mut Amx, parameters: *const i32) -> i32 {
    let data = parameters.byte_offset(-((*amx).stk as isize));
    let mut frm = (*amx).frm;
    let mut digits = 0;
    while frm != 0 {
        let frame = data.byte_offset(frm as isize) as *const [i32; 4];
        let [caller, _, _, argument] = frame.read_unaligned();
        digits = digits * 10 + argument;
        frm = caller;
    }
    digits
}

unsafe extern "C" fn is_deeper(_amx: *mut Amx, parameters: *const i32) -> i32 {
    (stack_depth() > *parameters.add(1)) as i32
}

pub fn stack_depth() -> i32 {
    Backtrace::force_capture().to_string().lines().count() as i32
}

unsafe extern "C" fn fail(amx: *mut Amx, _parameters: *const i32) -> i32 {
    (*amx).error = error::MEMORY;
    0
}

macro_rules! natives {
    ($($name:ident($($argument:ident),+) $result:expr;)+) => {
        $(unsafe extern "C" fn $name(_amx: *mut Amx, parameters: *const i32) -> i32 {
            let mut parameters = (1..).map(|index| parameters.add(index).read());
            $(let $argument = parameters.next().expect("there is no end");)+
            $result
        })+
    };
}

natives! {
    float(value) of_float(value as f32);
    floatadd(left, right) of_float(as_float(left) + as_float(right));
    floatsub(left, right) of_float(as_float(left) - as_float(right));
    floatmul(left, right) of_float(as_float(left) * as_float(right));
    floatdiv(left, right) of_float(as_float(left) / as_float(right));
    floatcmp(left, right) {
        as_float(left).partial_cmp(&as_float(right)).map_or(-1, |order| order as i32)
    };
    floatsqroot(value) of_float(as_float(value).sqrt());
    floatabs(value) if as_float(value) >= 0.0 { value } else { of_float(-as_float(value)) };
    floatfract(value) of_float(as_float(value).fract());
    floatround(value, method) runtime::round(ptr::null_mut(), value, method) as i32;
    min(left, right) left.min(right);
    max(left, right) left.max(right);
}

fn as_float(value: i32) -> f32 {
    f32::from_bits(value as u32)
}

fn of_float(value: f32) -> i32 {
    value.to_bits() as i32
}
