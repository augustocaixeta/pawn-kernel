use std::mem::{self, offset_of};
use std::ops::Range;
use std::ptr;

use crate::amx::{error, Amx, CELL};
use crate::emulator;
use crate::jit::{Entered, Jit};

const AMX_EXEC_CONT: i32 = -2;
const ERROR_COMPLEMENTS: Range<i32> = -64..0;
pub const LEFT: i32 = -1;
pub const GONE: i32 = -2;
const MIN_FREE_STACK: usize = 64 * 1024;
/// Takes as long to emulate as a function takes to compile.
const MAX_EMULATED: u32 = 50_000;

pub type Enter = unsafe extern "C" fn(*mut u8, *mut Registers, usize);
/// `(data, frm, stk) -> value | error << 32`
pub type Entry = unsafe extern "C" fn(*mut u8, i64, i64) -> u64;

/// After a failure, `next` holds `!error`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Registers {
    pub next: i32,
    pub pri: i32,
    pub alt: i32,
    pub stk: i64,
    pub frm: i64,
}

impl Registers {
    pub const NEXT: i32 = offset_of!(Registers, next) as i32;
    pub const PRI: i32 = offset_of!(Registers, pri) as i32;
    pub const ALT: i32 = offset_of!(Registers, alt) as i32;
    pub const STK: i32 = offset_of!(Registers, stk) as i32;
    pub const FRM: i32 = offset_of!(Registers, frm) as i32;

    fn is_same_place(&self, other: &Self) -> bool {
        (self.next, self.stk, self.frm) == (other.next, other.stk, other.frm)
    }
}

#[derive(PartialEq)]
enum Outcome {
    Finished,
    Returned,
}

const fn result(value: i32, error: i32) -> u64 {
    value as u32 as u64 | (error as u32 as u64) << 32
}

pub unsafe extern "C" fn callback(
    jit: *mut Jit,
    index: i32,
    value: *mut i32,
    parameters: *mut i32,
) -> i32 {
    if index >= 0 {
        return ((*jit).host.callback)((*jit).host.amx, index, value, parameters);
    }

    let error = call(jit, (&(*jit).entered)[!index as usize], value, parameters);
    if error != 0 {
        report_failure(jit);
    }
    error
}

unsafe fn call(jit: *mut Jit, function: Entered, value: *mut i32, parameters: *mut i32) -> i32 {
    let Entered { address, arguments, entry } = function;
    let pushed = parameters as *mut [i32; 3];
    // A wider load would stall on the separate stores of the interpreter
    let [alt, next, size] = [0, 1, 2].map(|cell| parameters.add(cell).read_volatile());
    let frm = (*(*jit).host.amx).frm as i64;
    let top = parameters as i64 - (*jit).host.data as i64 + CELL as i64;
    let top = pass_missing_arguments(jit, arguments, top);
    let mut state = Registers { next: address as i32, pri: *value, alt, stk: top, frm };
    if let Some(entry) = entry {
        if is_stack_low((*jit).host.stack_limit) {
            return error::STACK;
        }

        let result = entry((*jit).host.data, frm, top);
        let error = (result >> 32) as i32;
        if error != LEFT {
            *value = result as i32;
            pushed.write_unaligned((*jit).host.cell(top as i32 - CELL).cast::<[i32; 3]>().read());
            return error;
        }
        state = (*jit).left;
    }

    let stk = top + (2 * CELL + size) as i64;
    let caller = Registers { next, stk, frm, ..Default::default() };
    match run(jit, &mut state, &caller) {
        Err(error) => return error,
        Ok(Outcome::Returned) => pushed.write_unaligned([frm as i32, next, size]),
        Ok(Outcome::Finished) => pushed.write_unaligned([0; 3]),
    }
    *value = state.pri;
    0
}

unsafe fn report_failure(jit: *mut Jit) {
    let Registers { next, frm, stk, .. } = mem::take(&mut (*jit).failed);
    if next == 0 {
        return;
    }

    let amx = (*jit).host.amx;
    (*amx).frm = frm as i32;
    (*amx).stk = stk as i32;
    if let Some(debug) = (*amx).debug.filter(|_| (*jit).host.script.has_symbols) {
        (*amx).cip = (*jit).statement_at(next).unwrap_or(next);
        debug(amx);
    }
    (*amx).cip = next;
}

unsafe fn pass_missing_arguments(jit: *mut Jit, arguments: i32, top: i64) -> i64 {
    let expected = (2 + arguments) as i64;
    let end = (*jit).host.script.stack_top as i64;
    let excess = top + expected * CELL as i64 - end;
    if excess <= 0 {
        return top;
    }

    let data = (*jit).host.data;
    let moved = top - excess;
    let kept = (end - top).max(0) as usize;
    ptr::copy(data.offset(top as isize), data.offset(moved as isize), kept);
    ptr::write_bytes(data.offset((end - excess) as isize), 0, excess as usize);
    moved
}

unsafe fn run(jit: *mut Jit, state: &mut Registers, caller: &Registers) -> Result<Outcome, i32> {
    while state.next != 0 {
        if caller.is_same_place(state) && (*jit).code_for(state.next).is_none() {
            return Ok(Outcome::Returned);
        }
        run_part(jit, state)?;
    }
    Ok(Outcome::Finished)
}

unsafe fn run_part(jit: *mut Jit, state: &mut Registers) -> Result<(), i32> {
    if ERROR_COMPLEMENTS.contains(&state.next) {
        return Err(!state.next);
    }
    if is_stack_low((*jit).host.stack_limit) {
        return Err(error::STACK);
    }
    if let Some(code) = (*jit).code_for(state.next) {
        ((*jit).enter)((*jit).host.data, state, code);
    } else if !emulate(jit, state) && !(*jit).compile_at(state.next as u32) {
        interpret(jit, state)?;
    }
    Ok(())
}

unsafe fn emulate(jit: *mut Jit, state: &mut Registers) -> bool {
    let address = state.next as u32;
    let Some((start, function)) = (*jit).function_at(address) else {
        return false;
    };
    let (range, limit) = (start..function.end, MAX_EMULATED.saturating_sub(function.emulated));
    let count = emulator::run(jit, state, range, limit);
    if count > 0 {
        (*jit).request(start, address, count);
    }
    count > 0
}

fn is_stack_low(limit: *const u8) -> bool {
    let here = 0u8;
    (&raw const here as usize) < limit as usize + MIN_FREE_STACK
}

unsafe fn interpret(jit: *mut Jit, state: &mut Registers) -> Result<(), i32> {
    let amx: *mut Amx = (*jit).host.amx;
    if !(*jit).host.script.has_code_at(state.next) {
        return Err(error::MEMORY);
    }

    let last = end_before_registers(jit, state.frm as i32);
    (*amx).cip = state.next;
    (*amx).stk = state.stk as i32;
    (*amx).frm = state.frm as i32;
    (*amx).pri = state.pri;
    (*amx).alt = state.alt;
    (*amx).reset_stk = (*amx).stk;
    (*amx).reset_hea = (*amx).hea;
    (*amx).error = 0;
    let error = ((*jit).host.exec)(amx, &mut state.pri, AMX_EXEC_CONT);
    state.next = 0;
    if let Some((frame, back)) = last {
        (*jit).host.cell(frame + CELL).write_unaligned(back);
        *state = Registers { alt: (*amx).alt, ..returned_state(jit, frame, state.pri) };
    }
    match error {
        0 => Ok(()),
        error => Err(error),
    }
}

unsafe fn end_before_registers(jit: *mut Jit, mut frame: i32) -> Option<(i32, i32)> {
    while (*jit).host.script.is_data(frame + CELL) {
        let link = (*jit).host.cell(frame) as *mut [i32; 2];
        let [caller, back] = link.read_unaligned();
        if (*jit).has_registers_at(back) {
            link.write_unaligned([caller, 0]);
            return Some((frame, back));
        }
        if caller <= frame {
            break;
        }
        frame = caller;
    }
    None
}

pub unsafe extern "C" fn finish(
    jit: *mut Jit,
    next: i32,
    frm: i64,
    stk: i64,
    pri: i32,
    alt: i32,
    back: i32,
) -> u64 {
    let mut state = Registers { next, pri, alt, stk, frm };
    while ![0, back].contains(&state.next) {
        if let Err(error) = run_part(jit, &mut state) {
            return result(0, error);
        }
    }
    result(state.pri, 0)
}

#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn finish_call(
    jit: *mut Jit,
    value: i32,
    error: i32,
    target: i32,
    next: i32,
    callee: i32,
    frm: i32,
    stk: i32,
) -> u64 {
    let caller = Registers { next, frm: frm as i64, stk: stk as i64, ..Default::default() };
    let mut state = match error {
        LEFT => (*jit).left,
        GONE => Registers { next: target, stk: (callee + CELL) as i64, ..caller },
        0 => returned_state(jit, callee, value),
        _ => return result(0, error),
    };
    while !state.is_same_place(&caller) {
        if state.stk > caller.stk || state.next == 0 {
            (*jit).left = state;
            return result(0, LEFT);
        }
        if let Err(error) = run_part(jit, &mut state) {
            return result(0, error);
        }
    }
    result(state.pri, 0)
}

unsafe fn returned_state(jit: *mut Jit, frame: i32, value: i32) -> Registers {
    let [frm, next, size] = (*jit).host.cell(frame).cast::<[i32; 3]>().read();
    Registers { next, frm: frm as i64, stk: (frame + 3 * CELL + size) as i64, pri: value, alt: 0 }
}

pub unsafe extern "C" fn link_frame(
    jit: *mut Jit,
    frm: i32,
    caller: i32,
    next: i32,
    size: i32,
) -> u64 {
    if frm >= (*(*jit).host.amx).hea && (*jit).host.script.is_data(frm + 2 * CELL) {
        ((*jit).host.cell(frm) as *mut [i32; 3]).write_unaligned([caller, next, size]);
    }
    0
}

pub unsafe extern "C" fn load_outside(jit: *mut Jit, address: i32) -> u64 {
    match (*jit).host.code_index(address) {
        Some(index) => result((&(*jit).host.script.code)[index], 0),
        None if (*jit).host.script.is_image(address) => {
            result((*jit).host.cell(address).read_unaligned(), 0)
        }
        None => result(0, error::MEMORY),
    }
}

pub unsafe extern "C" fn store_outside(jit: *mut Jit, address: i32, value: i32) -> u64 {
    match (*jit).host.code_index(address) {
        Some(index) => result((*jit).change_code(index, value) as i32, 0),
        None if (*jit).host.script.is_image(address) => {
            (*jit).host.cell(address).write_unaligned(value);
            0
        }
        None => result(0, error::MEMORY),
    }
}

pub unsafe extern "C" fn copy_block(jit: *mut Jit, from: i32, to: i32, bytes: i32) -> u64 {
    let host = &(*jit).host;
    if !host.script.has_block(from, bytes) || !host.script.has_block(to, bytes) {
        return result(0, error::MEMORY);
    }
    ptr::copy(host.cell(from) as *const u8, host.cell(to) as *mut u8, bytes as usize);
    0
}

pub unsafe extern "C" fn fill_block(jit: *mut Jit, value: i32, to: i32, bytes: i32) -> u64 {
    let host = &(*jit).host;
    if !host.script.has_block(to, bytes) {
        return result(0, error::MEMORY);
    }
    for cell in 0..(bytes / CELL) as usize {
        host.cell(to).add(cell).write_unaligned(value);
    }
    0
}

pub unsafe extern "C" fn compare_blocks(jit: *mut Jit, right: i32, left: i32, bytes: i32) -> u64 {
    let host = &(*jit).host;
    if !host.script.has_block(right, bytes) || !host.script.has_block(left, bytes) {
        return result(0, error::MEMORY);
    }
    let block =
        |address| std::slice::from_raw_parts(host.cell(address) as *const u8, bytes as usize);
    result(block(left).cmp(block(right)) as i32, 0)
}

pub unsafe extern "C" fn native_by_index(
    jit: *mut Jit,
    index: i32,
    stk: i32,
    frm: i32,
    next: i32,
) -> u64 {
    let amx = (*jit).host.amx;
    let heap = (*amx).hea;
    let mut value = 0;
    (*amx).cip = next;
    (*amx).frm = frm;
    (*amx).stk = stk;

    let error = ((*jit).host.callback)(amx, index, &mut value, (*jit).host.cell(stk));
    (*amx).hea = heap;
    result(value, error)
}

pub extern "C" fn round(_jit: *mut Jit, value: i32, method: i32) -> u64 {
    let value = f32::from_bits(value as u32) as f64;
    let whole = match method {
        1 => value.floor(),
        2 => value.ceil(),
        3 => value.trunc(),
        _ => (value + 0.5).floor(),
    } as f32;
    let fits = (i32::MIN as f32..-(i32::MIN as f32)).contains(&whole);
    result(if fits { whole as i32 } else { i32::MIN }, 0)
}
