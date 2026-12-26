use std::collections::BTreeSet;
use std::ops::Range;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::Opcode;

use crate::amx::{error, CELL};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    Pri,
    Alt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mem {
    Data(i32),
    Frame(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Reg(Reg),
    Const(i32),
    Cell(Mem),
    Address(i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Nop,
    Break,
    Set(Reg, Source),
    Push(Source),
    Store(Mem, Source),
    Add(Mem, i32),
    LoadRef(Reg, Mem),
    StoreRef(Mem, Reg),
    Exchange,
    LoadIndirect(i32),
    StoreIndirect(i32),
    AddIndirect(i32),
    IndexAddress(i32),
    OnBlock(BlockOp, i32),
    SignExtend(Reg),
    Binary(Opcode, Reg),
    BinaryConst(Opcode, Reg, i32),
    Divide { divisor: Reg, signed: bool },
    Compare(IntCC),
    EqualsConst(Reg, i32),
    Pop(Reg),
    Swap(Reg),
    MoveStack(i32),
    MoveHeap(i32),
    FreeStack(i32),
    SetStackDepth(i32),
    Proc,
    Return { frees_arguments: bool },
    Call(u32),
    CallPri,
    Native(i32),
    NativePri,
    Jump(u32),
    JumpPri,
    Branch(IntCC, u32),
    BranchZero(IntCC, u32),
    Switch(u32),
    Bounds(i32),
    Halt(i32),
    LoadControl(Control),
    StoreControl(Control),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockOp {
    Copy,
    Fill,
    Compare,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Code,
    Data,
    Heap,
    StackTop,
    Stack,
    Frame,
    Instruction,
    Flags,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub address: u32,
    pub next: u32,
    pub op: Op,
}

pub struct CaseTable {
    pub cases: Vec<(i32, u32)>,
    pub default: u32,
}

use Mem::{Data, Frame};
use Op::*;
use Reg::{Alt, Pri};
use Source::{Address, Cell, Const};

macro_rules! instructions {
    ($($opcode:literal $mnemonic:literal $([$($operand:ident)+])? => $($op:expr),+;)*) => {
        fn decode_fixed(
            opcode: i32,
            operands: &[i32],
            emit: &mut impl FnMut(Op),
        ) -> Option<usize> {
            match opcode {
                $($opcode => {
                    #[allow(unused_mut)]
                    let mut length = 1;
                    $($(let $operand = *operands.get(length - 1)?; length += 1;)+)?
                    $(emit($op);)+
                    Some(length)
                })*
                _ => None,
            }
        }

        #[cfg(test)]
        pub const MNEMONICS: &[(&str, i32)] = &[$(($mnemonic, $opcode)),*];
    };
}

instructions! {
      1 "load.pri" [n] => Set(Pri, Cell(Data(n)));
      2 "load.alt" [n] => Set(Alt, Cell(Data(n)));
      3 "load.s.pri" [n] => Set(Pri, Cell(Frame(n)));
      4 "load.s.alt" [n] => Set(Alt, Cell(Frame(n)));
      5 "lref.pri" [n] => LoadRef(Pri, Data(n));
      6 "lref.alt" [n] => LoadRef(Alt, Data(n));
      7 "lref.s.pri" [n] => LoadRef(Pri, Frame(n));
      8 "lref.s.alt" [n] => LoadRef(Alt, Frame(n));
      9 "load.i" => LoadIndirect(CELL);
     10 "lodb.i" [n] => LoadIndirect(width(n)?);
     11 "const.pri" [n] => Set(Pri, Const(n));
     12 "const.alt" [n] => Set(Alt, Const(n));
     13 "addr.pri" [n] => Set(Pri, Address(n));
     14 "addr.alt" [n] => Set(Alt, Address(n));
     15 "stor.pri" [n] => Store(Data(n), Source::Reg(Pri));
     16 "stor.alt" [n] => Store(Data(n), Source::Reg(Alt));
     17 "stor.s.pri" [n] => Store(Frame(n), Source::Reg(Pri));
     18 "stor.s.alt" [n] => Store(Frame(n), Source::Reg(Alt));
     19 "sref.pri" [n] => StoreRef(Data(n), Pri);
     20 "sref.alt" [n] => StoreRef(Data(n), Alt);
     21 "sref.s.pri" [n] => StoreRef(Frame(n), Pri);
     22 "sref.s.alt" [n] => StoreRef(Frame(n), Alt);
     23 "stor.i" => StoreIndirect(CELL);
     24 "strb.i" [n] => StoreIndirect(width(n)?);
     25 "lidx" => IndexAddress(2), LoadIndirect(CELL);
     26 "lidx.b" [n] => IndexAddress(n), LoadIndirect(CELL);
     27 "idxaddr" => IndexAddress(2);
     28 "idxaddr.b" [n] => IndexAddress(n);
     29 "align.pri" [n] => align(Pri, n);
     30 "align.alt" [n] => align(Alt, n);
     31 "lctrl" [n] => control(n).map_or(Nop, LoadControl);
     32 "sctrl" [n] => control(n).map_or(Nop, StoreControl);
     33 "move.pri" => Set(Pri, Source::Reg(Alt));
     34 "move.alt" => Set(Alt, Source::Reg(Pri));
     35 "xchg" => Exchange;
     36 "push.pri" => Push(Source::Reg(Pri));
     37 "push.alt" => Push(Source::Reg(Alt));
     39 "push.c" [n] => Push(Const(n));
     40 "push" [n] => Push(Cell(Data(n)));
     41 "push.s" [n] => Push(Cell(Frame(n)));
     42 "pop.pri" => Pop(Pri);
     43 "pop.alt" => Pop(Alt);
     44 "stack" [n] => MoveStack(n);
     45 "heap" [n] => MoveHeap(n);
     46 "proc" => Proc;
     47 "ret" => Return { frees_arguments: false };
     48 "retn" => Return { frees_arguments: true };
     49 "call" [n] => Call(n as u32);
     50 "call.pri" => CallPri;
     51 "jump" [n] => Jump(n as u32);
     53 "jzer" [n] => BranchZero(IntCC::Equal, n as u32);
     54 "jnz" [n] => BranchZero(IntCC::NotEqual, n as u32);
     55 "jeq" [n] => Branch(IntCC::Equal, n as u32);
     56 "jneq" [n] => Branch(IntCC::NotEqual, n as u32);
     57 "jless" [n] => Branch(IntCC::UnsignedLessThan, n as u32);
     58 "jleq" [n] => Branch(IntCC::UnsignedLessThanOrEqual, n as u32);
     59 "jgrtr" [n] => Branch(IntCC::UnsignedGreaterThan, n as u32);
     60 "jgeq" [n] => Branch(IntCC::UnsignedGreaterThanOrEqual, n as u32);
     61 "jsless" [n] => Branch(IntCC::SignedLessThan, n as u32);
     62 "jsleq" [n] => Branch(IntCC::SignedLessThanOrEqual, n as u32);
     63 "jsgrtr" [n] => Branch(IntCC::SignedGreaterThan, n as u32);
     64 "jsgeq" [n] => Branch(IntCC::SignedGreaterThanOrEqual, n as u32);
     65 "shl" => Binary(Opcode::Ishl, Pri);
     66 "shr" => Binary(Opcode::Ushr, Pri);
     67 "sshr" => Binary(Opcode::Sshr, Pri);
     68 "shl.c.pri" [n] => BinaryConst(Opcode::Ishl, Pri, n);
     69 "shl.c.alt" [n] => BinaryConst(Opcode::Ishl, Alt, n);
     70 "shr.c.pri" [n] => BinaryConst(Opcode::Ushr, Pri, n);
     71 "shr.c.alt" [n] => BinaryConst(Opcode::Ushr, Alt, n);
     72 "smul" => Binary(Opcode::Imul, Pri);
     73 "sdiv" => Divide { divisor: Alt, signed: true };
     74 "sdiv.alt" => Divide { divisor: Pri, signed: true };
     75 "umul" => Binary(Opcode::Imul, Pri);
     76 "udiv" => Divide { divisor: Alt, signed: false };
     77 "udiv.alt" => Divide { divisor: Pri, signed: false };
     78 "add" => Binary(Opcode::Iadd, Pri);
     79 "sub" => Binary(Opcode::Isub, Pri);
     80 "sub.alt" => Binary(Opcode::Isub, Alt);
     81 "and" => Binary(Opcode::Band, Pri);
     82 "or" => Binary(Opcode::Bor, Pri);
     83 "xor" => Binary(Opcode::Bxor, Pri);
     84 "not" => EqualsConst(Pri, 0);
     85 "neg" => BinaryConst(Opcode::Imul, Pri, -1);
     86 "invert" => BinaryConst(Opcode::Bxor, Pri, -1);
     87 "add.c" [n] => BinaryConst(Opcode::Iadd, Pri, n);
     88 "smul.c" [n] => BinaryConst(Opcode::Imul, Pri, n);
     89 "zero.pri" => Set(Pri, Const(0));
     90 "zero.alt" => Set(Alt, Const(0));
     91 "zero" [n] => Store(Data(n), Const(0));
     92 "zero.s" [n] => Store(Frame(n), Const(0));
     93 "sign.pri" => SignExtend(Pri);
     94 "sign.alt" => SignExtend(Alt);
     95 "eq" => Compare(IntCC::Equal);
     96 "neq" => Compare(IntCC::NotEqual);
     97 "less" => Compare(IntCC::UnsignedLessThan);
     98 "leq" => Compare(IntCC::UnsignedLessThanOrEqual);
     99 "grtr" => Compare(IntCC::UnsignedGreaterThan);
    100 "geq" => Compare(IntCC::UnsignedGreaterThanOrEqual);
    101 "sless" => Compare(IntCC::SignedLessThan);
    102 "sleq" => Compare(IntCC::SignedLessThanOrEqual);
    103 "sgrtr" => Compare(IntCC::SignedGreaterThan);
    104 "sgeq" => Compare(IntCC::SignedGreaterThanOrEqual);
    105 "eq.c.pri" [n] => EqualsConst(Pri, n);
    106 "eq.c.alt" [n] => EqualsConst(Alt, n);
    107 "inc.pri" => BinaryConst(Opcode::Iadd, Pri, 1);
    108 "inc.alt" => BinaryConst(Opcode::Iadd, Alt, 1);
    109 "inc" [n] => Add(Data(n), 1);
    110 "inc.s" [n] => Add(Frame(n), 1);
    111 "inc.i" => AddIndirect(1);
    112 "dec.pri" => BinaryConst(Opcode::Iadd, Pri, -1);
    113 "dec.alt" => BinaryConst(Opcode::Iadd, Alt, -1);
    114 "dec" [n] => Add(Data(n), -1);
    115 "dec.s" [n] => Add(Frame(n), -1);
    116 "dec.i" => AddIndirect(-1);
    117 "movs" [n] => OnBlock(BlockOp::Copy, n);
    118 "cmps" [n] => OnBlock(BlockOp::Compare, n);
    119 "fill" [n] => OnBlock(BlockOp::Fill, n);
    120 "halt" [n] => Halt(n);
    121 "bounds" [n] => Bounds(n);
    122 "sysreq.pri" => NativePri;
    123 "sysreq.c" [n] => Native(n);
    128 "jump.pri" => JumpPri;
    131 "swap.pri" => Swap(Pri);
    132 "swap.alt" => Swap(Alt);
    133 "push.adr" [n] => Push(Address(n));
    134 "nop" => Nop;
    135 "sysreq.n" [n bytes] => Push(Const(bytes)), Native(n), FreeStack(bytes.wrapping_add(CELL));
    137 "break" => Break;
    154 "load.both" [n m] => Set(Pri, Cell(Data(n))), Set(Alt, Cell(Data(m)));
    155 "load.s.both" [n m] => Set(Pri, Cell(Frame(n))), Set(Alt, Cell(Frame(m)));
    156 "const" [n value] => Store(Data(n), Const(value));
    157 "const.s" [n value] => Store(Frame(n), Const(value));
}

const JUMP_RELATIVE: i32 = 52;
const SWITCH: i32 = 129;
const CASE_TABLE: i32 = 130;
const FIRST_PUSH_MANY: i32 = 138;
const LAST_PUSH_MANY: i32 = 153;

fn control(register: i32) -> Option<Control> {
    use Control::*;
    let first = [Code, Data, Heap, StackTop, Stack, Frame, Instruction];
    let found = first.get(register as usize).copied();
    found.or((register == 9).then_some(Flags))
}

fn width(bytes: i32) -> Option<i32> {
    matches!(bytes, 1 | 2 | CELL).then_some(bytes)
}

fn align(reg: Reg, bytes: i32) -> Op {
    if (0..CELL).contains(&bytes) {
        BinaryConst(Opcode::Bxor, reg, CELL - bytes)
    } else {
        Nop
    }
}

fn decode_at(code: &[i32], at: usize, emit: &mut impl FnMut(Op)) -> Option<usize> {
    let (&opcode, operands) = code.get(at..)?.split_first()?;
    let operand = operands.first().copied().unwrap_or(-1);
    match opcode {
        JUMP_RELATIVE => {
            emit(Jump((at as i32 + 2).wrapping_mul(CELL).wrapping_add(operand) as u32));
            Some(2)
        }
        SWITCH => case_table(code, operand as u32).map(|_| {
            emit(Switch(operand as u32));
            2
        }),
        CASE_TABLE => case_table(code, at as u32 * CELL as u32).map(|table| {
            emit(Halt(error::INSTRUCTION));
            3 + 2 * table.cases.len()
        }),
        FIRST_PUSH_MANY..=LAST_PUSH_MANY => push_many(opcode - FIRST_PUSH_MANY, operands, emit),
        _ => decode_fixed(opcode, operands, emit),
    }
}

fn push_many(kind: i32, operands: &[i32], emit: &mut impl FnMut(Op)) -> Option<usize> {
    let sources: [fn(i32) -> Source; 4] = [Const, |n| Cell(Data(n)), |n| Cell(Frame(n)), Address];
    let source = sources[kind as usize % 4];
    let count = kind as usize / 4 + 2;
    operands.get(..count)?.iter().for_each(|&operand| emit(Push(source(operand))));
    Some(1 + count)
}

/// The Pawn compiler writes `lctrl 5; add.c n; sctrl 4` at labels.
fn join_label(steps: &mut Vec<Step>) {
    let ops: Vec<Op> = steps.iter().rev().take(3).map(|step| step.op).collect();
    let (length, offset) = match ops[..] {
        [StoreControl(Control::Stack), LoadControl(Control::Frame), ..] => (2, 0),
        [StoreControl(Control::Stack), BinaryConst(Opcode::Iadd, Pri, offset), LoadControl(Control::Frame)] => {
            (3, offset)
        }
        _ => return,
    };
    let next = steps[steps.len() - 1].next;
    steps.truncate(steps.len() - length + 1);
    if let Some(label) = steps.last_mut() {
        *label = Step { next, op: SetStackDepth(-offset), ..*label };
    }
}

pub fn decode(code: &[i32], range: Range<u32>) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut address = range.start;
    while address < range.end {
        let first = steps.len();
        let next = decode_instruction(code, address, &mut steps);
        let Some(next) = next.filter(|&next| next <= range.end) else {
            steps.truncate(first);
            break;
        };
        join_label(&mut steps);
        address = next;
    }

    steps
}

pub fn decode_instruction(code: &[i32], address: u32, steps: &mut Vec<Step>) -> Option<u32> {
    let first = steps.len();
    let length = decode_at(code, (address / CELL as u32) as usize, &mut |op| {
        steps.push(Step { address, next: address, op })
    });
    let next = address + length? as u32 * CELL as u32;
    steps[first..].iter_mut().for_each(|step| step.next = next);
    Some(next)
}

pub fn case_table(code: &[i32], address: u32) -> Option<CaseTable> {
    let table = code.get((address / CELL as u32) as usize..)?;
    let &[CASE_TABLE, count, default, ..] = table else {
        return None;
    };
    let cases = table[3..].get(..usize::try_from(count).ok()?.checked_mul(2)?)?;
    Some(CaseTable {
        cases: cases.chunks(2).map(|case| (case[0], case[1] as u32)).collect(),
        default: default as u32,
    })
}

pub fn step_at(steps: &[Step], address: u32) -> Option<usize> {
    let index = steps.partition_point(|step| step.address < address);
    steps.get(index).filter(|step| step.address == address).map(|_| index)
}

/// A script may have patched the `PROC` of a function away, and completes each `call 0` later.
pub fn find_functions(code: &[i32], entry_points: &[u32]) -> BTreeSet<u32> {
    let end = code.len() as u32 * CELL as u32;
    let mut starts: BTreeSet<u32> = entry_points.iter().copied().collect();
    let mut address = 0;
    while address < end {
        let steps = decode(code, address..end);
        let stop = steps.last().map_or(address, |step| step.next);
        starts.extend(steps.iter().filter_map(|step| match step.op {
            Proc => Some(step.address),
            Call(target) => Some(target),
            _ => None,
        }));
        address = starts.range(stop + 1..).next().copied().unwrap_or(end);
    }
    starts.retain(|&start| (1..end).contains(&start) && start % CELL as u32 == 0);
    starts
}

impl Reg {
    pub const fn bit(self) -> u8 {
        1 << self as u8
    }

    pub fn other(self) -> Reg {
        match self {
            Pri => Alt,
            Alt => Pri,
        }
    }
}

const PRI: u8 = Pri.bit();
const ALT: u8 = Alt.bit();

impl Op {
    pub fn targets(self, code: &[i32]) -> Vec<u32> {
        match self {
            Jump(target) | Branch(_, target) | BranchZero(_, target) => vec![target],
            Switch(table) => case_table(code, table)
                .map(|table| table.cases.iter().map(|case| case.1).chain([table.default]).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub fn ends_block(self) -> bool {
        matches!(self, Branch(..) | BranchZero(..)) || !self.falls_through()
    }

    pub fn falls_through(self) -> bool {
        !matches!(self, Jump(_) | Switch(_) | Return { .. } | Halt(_))
    }

    pub fn cell(self) -> Option<Mem> {
        match self {
            Set(_, Cell(cell))
            | Push(Cell(cell))
            | Store(cell, _)
            | Add(cell, _)
            | LoadRef(_, cell)
            | StoreRef(cell, _) => Some(cell),
            _ => None,
        }
    }

    pub fn taken_address(self) -> Option<i32> {
        match self {
            Set(_, Address(offset)) | Push(Address(offset)) => Some(offset),
            _ => None,
        }
    }

    pub fn reads(self) -> u8 {
        match self {
            Set(_, Source::Reg(reg))
            | Push(Source::Reg(reg))
            | Store(_, Source::Reg(reg))
            | StoreRef(_, reg)
            | SignExtend(reg)
            | BinaryConst(_, reg, _)
            | EqualsConst(reg, _)
            | Swap(reg) => reg.bit(),
            LoadIndirect(_)
            | AddIndirect(_)
            | Bounds(_)
            | BranchZero(..)
            | Switch(_)
            | Return { .. }
            | StoreControl(_)
            | JumpPri
            | CallPri
            | NativePri => PRI,
            StoreIndirect(_)
            | IndexAddress(_)
            | OnBlock(..)
            | Binary(..)
            | Divide { .. }
            | Compare(_)
            | Branch(..) => PRI | ALT,
            _ => 0,
        }
    }

    pub fn writes(self) -> u8 {
        match self {
            Set(reg, _)
            | LoadRef(reg, _)
            | Pop(reg)
            | SignExtend(reg)
            | BinaryConst(_, reg, _)
            | Swap(reg) => reg.bit(),
            LoadIndirect(_)
            | IndexAddress(_)
            | OnBlock(BlockOp::Compare, _)
            | Binary(..)
            | Compare(_)
            | EqualsConst(..)
            | SetStackDepth(_)
            | Native(_)
            | NativePri
            | LoadControl(_) => PRI,
            MoveStack(_) | MoveHeap(_) => ALT,
            Divide { .. } | Call(_) | CallPri => PRI | ALT,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::assemble;

    fn ops(code: &[i32]) -> Vec<Op> {
        let steps = decode(code, 0..code.len() as u32 * CELL as u32);
        steps.into_iter().map(|step| step.op).collect()
    }

    #[test]
    fn joins_the_instructions_of_a_label() {
        let steps = decode(&assemble("lctrl 5\n add.c -8\n sctrl 4\n lctrl 5\n sctrl 4"), 0..40);
        let label = |address, next, depth| Step { address, next, op: SetStackDepth(depth) };
        assert_eq!(steps, [label(0, 24, 8), label(24, 40, 0)]);
    }

    #[test]
    fn splits_instructions_with_many_operands() {
        let push_two_cells = [FIRST_PUSH_MANY + 2, 12, 16];
        assert_eq!(ops(&push_two_cells), [Push(Cell(Frame(12))), Push(Cell(Frame(16)))]);
        assert_eq!(ops(&assemble("sysreq.n 3 8")), [Push(Const(8)), Native(3), FreeStack(12)]);
    }

    #[test]
    fn aligns_addresses_within_a_cell() {
        let adjusted = BinaryConst(Opcode::Bxor, Alt, 3);
        assert_eq!(ops(&assemble("align.alt 1\n align.pri 4")), [adjusted, Nop]);
    }

    #[test]
    fn stops_at_what_is_no_instruction() {
        assert_eq!(ops(&[9, -1, 9]), [LoadIndirect(CELL)]);
        assert_eq!(ops(&[9, 11]), [LoadIndirect(CELL)]);
        assert_eq!(ops(&[SWITCH, 8, CASE_TABLE, 1000, 0]), [Nop; 0]);
    }

    #[test]
    fn finds_functions_after_data() {
        let code = assemble("halt 0\n proc\n call other\n retn\n -1\n other:\n nop\n retn");
        assert_eq!(find_functions(&code, &[8]), BTreeSet::from([8, 28]));
    }

    #[test]
    fn leaves_out_the_end_of_the_script() {
        let code = assemble("halt 0\n halt 14\n proc\n call 0\n retn");
        assert_eq!(find_functions(&code, &[16]), BTreeSet::from([16]));
    }
}
