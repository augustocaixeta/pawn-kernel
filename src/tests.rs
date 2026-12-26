use std::time::Duration;

use crate::amx::error;
use crate::codegen::Draft;
use crate::jit::Jit;
use crate::testing::{
    assemble, assert_trace, run, stack_depth, Machine, Mode, GLOBALS, INTERPRETED, INTERPRETER,
    MODES, STACK_TOP,
};

fn compute(instructions: &str, pri: i32, alt: i32) -> Result<i32, i32> {
    run(&format!("proc\n load.s.pri 12\n load.s.alt 16\n {instructions}\n retn"), &[pri, alt])
}

fn call_native(name: &str, arguments: &[i32], instructions: &str) -> Result<i32, i32> {
    let offsets = (0..arguments.len()).rev().map(|argument| 12 + 4 * argument);
    let pushes: String = offsets.map(|offset| format!("push.s {offset}\n")).collect();
    let bytes = 4 * arguments.len();
    let call = format!("{pushes} push.c {bytes}\n sysreq.c {name}\n stack {}", bytes + 4);
    run(&format!("proc\n {call}\n {instructions}\n retn"), arguments)
}

#[test]
fn computes() {
    let results = [
        ("add", -17),
        ("sub", -23),
        ("sub.alt", 23),
        ("smul", -60),
        ("umul", -60),
        ("udiv", 1_431_655_758),
        ("udiv\n move.pri", 2),
        ("and", 0),
        ("or", -17),
        ("xor", -17),
        ("shl", -160),
        ("shr", 536_870_909),
        ("sshr", -3),
        ("neg", 20),
        ("not", 0),
        ("invert", 19),
        ("add.c 5", -15),
        ("smul.c 5", -100),
        ("shl.c.pri 1", -40),
        ("shr.c.pri 28", 15),
        ("shl.c.alt 2\n move.pri", 12),
        ("inc.pri", -19),
        ("dec.alt\n move.pri", 2),
        ("sign.pri", -20),
        ("const.pri 384\n sign.pri", -128),
        ("eq", 0),
        ("neq", 1),
        ("less", 0),
        ("sless", 1),
        ("grtr", 1),
        ("sgeq", 0),
        ("eq.c.pri -20", 1),
        ("eq.c.alt -20", 0),
        ("xchg", 3),
        ("push.pri\n swap.alt\n pop.pri", 3),
        ("push.pri\n swap.alt\n move.pri", -20),
    ];
    for (instructions, result) in results {
        assert_eq!(compute(instructions, -20, 3), Ok(result), "{instructions}");
    }
}

#[test]
fn divides_rounding_down() {
    let pairs =
        [(7, 2), (-7, 2), (7, -2), (-7, -2), (6, -2), (0, -5), (i32::MIN, -1), (i32::MIN, 3)];
    for (value, by) in pairs {
        let quotient = (value as f64 / by as f64).floor() as i64 as i32;
        let remainder = value.wrapping_sub(quotient.wrapping_mul(by));
        assert_eq!(compute("sdiv", value, by), Ok(quotient), "{value} / {by}");
        assert_eq!(compute("sdiv\n move.pri", value, by), Ok(remainder), "{value} % {by}");
        assert_eq!(compute("sdiv.alt", by, value), Ok(quotient), "{value} / {by}");
    }
    assert_eq!(compute("const.alt 8\n sdiv", -9, 0), Ok(-2));
    assert_eq!(compute("const.alt 8\n sdiv\n move.pri", -9, 0), Ok(7));
    assert_eq!(compute("const.alt -4\n sdiv", 9, 0), Ok(-3));
}

#[test]
fn stops_at_errors() {
    let errors = [
        ("zero.alt\n sdiv", error::DIVIDE),
        ("bounds 9", error::BOUNDS),
        ("const.pri -1\n bounds 9", error::BOUNDS),
        ("const.pri -4\n load.i", error::MEMORY),
        ("load.i", error::MEMORY),
        ("move.alt\n stor.i", error::MEMORY),
        ("sctrl 6", error::MEMORY),
        ("heap 1000000", error::STACK),
        ("heap -4", error::HEAP_LOW),
        ("stack 1000000", error::STACK_LOW),
        ("halt 9", 9),
    ];
    for (instructions, error) in errors {
        assert_eq!(compute(instructions, i32::MAX, 0), Err(error), "{instructions}");
    }
    assert_eq!(compute("bounds 9", 9, 0), Ok(9));
}

#[test]
fn compares_floats_like_the_native() {
    let floats = [-1.5f32, -0.0, 0.0, 2.0, f32::INFINITY, f32::NAN];
    for (left, right) in floats.into_iter().flat_map(|left| floats.map(|right| (left, right))) {
        let order = left.partial_cmp(&right).map_or(-1, |order| order as i32);
        let results = [
            ("nop", order),
            ("not", (order == 0) as i32),
            ("zero.alt\n sless", (order < 0) as i32),
            ("zero.alt\n sleq", (order <= 0) as i32),
            ("zero.alt\n sgrtr", (order > 0) as i32),
            ("zero.alt\n sgeq", (order >= 0) as i32),
        ];
        let arguments = [left, right].map(|float| float.to_bits() as i32);
        for (instructions, result) in results {
            let found = call_native("floatcmp", &arguments, instructions);
            assert_eq!(found, Ok(result), "{left} {right} {instructions}");
        }
    }
}

#[test]
fn rounds_floats_by_method() {
    let cases = [
        (2.5f32, [3, 2, 3, 2]),
        (-2.5, [-2, -3, -2, -2]),
        (3e9, [i32::MIN; 4]),
        (f32::NAN, [i32::MIN; 4]),
    ];
    for (float, results) in cases {
        let bits = float.to_bits() as i32;
        for (method, result) in (0..).zip(results) {
            let fixed = format!(
                "proc\n push.c {method}\n push.s 12\n push.c 8\n sysreq.c floatround\n stack 12\n retn"
            );
            assert_eq!(run(&fixed, &[bits]), Ok(result), "{float} by {method}");
            assert_eq!(call_native("floatround", &[bits, method], "nop"), Ok(result));
        }
    }
}

#[test]
fn computes_floats() {
    let results: [(&str, &[f32], f32); 8] = [
        ("floatadd", &[1.5, -0.25], 1.25),
        ("floatsub", &[1.5, -0.25], 1.75),
        ("floatmul", &[1.5, -2.0], -3.0),
        ("floatdiv", &[3.0, -2.0], -1.5),
        ("floatsqroot", &[6.25], 2.5),
        ("floatabs", &[-1.5], 1.5),
        ("floatabs", &[-0.0], -0.0),
        ("floatfract", &[-1.75], -0.75),
    ];
    for (name, floats, result) in results {
        let arguments: Vec<i32> = floats.iter().map(|float| float.to_bits() as i32).collect();
        assert_eq!(call_native(name, &arguments, "nop"), Ok(result.to_bits() as i32), "{name}");
    }
    assert_eq!(call_native("float", &[-7], "nop"), Ok((-7f32).to_bits() as i32));
}

#[test]
fn calls_natives() {
    assert_eq!(call_native("join", &[4, 2], "nop"), Ok(42));
    assert_eq!(call_native("fail", &[], "nop"), Err(error::MEMORY));
    assert_eq!(call_native("min", &[4, -2], "nop"), Ok(-2));
    assert_eq!(call_native("max", &[4, -2], "nop"), Ok(4));
    assert_eq!(compute("push.alt\n push.pri\n sysreq.n join 8", 4, 2), Ok(42));
    assert_eq!(
        compute("push.alt\n push.pri\n push.c 8\n const.pri join\n sysreq.pri\n stack 12", 4, 2),
        Ok(42)
    );
}

#[test]
fn reads_control_registers() {
    let frame = STACK_TOP - 5 * 4;
    let registers =
        [(2, GLOBALS), (3, STACK_TOP), (4, frame), (5, frame), (6, 44), (7, -1), (9, 0)];
    for (register, value) in registers {
        let instructions = format!("const.pri -1\n lctrl {register}");
        assert_eq!(compute(&instructions, 0, 0), Ok(value), "register {register}");
    }
}

macro_rules! scripts {
    ($($name:ident { $($arguments:expr => $result:expr),+ } $source:literal)+) => {$(
        #[test]
        fn $name() {
            $(assert_eq!(run($source, &$arguments), $result);)+
        }
    )+};
}

scripts! {
    sums_squares_in_a_loop { [4] => Ok(1 + 4 + 9), [0] => Ok(0) } "
        proc
        push.c 0
        push.c 0
        jump test
        again:
        load.s.pri -8
        load.s.alt -8
        smul
        load.s.alt -4
        add
        stor.s.pri -4
        inc.s -8
        test:
        load.s.pri -8
        load.s.alt 12
        jsless again
        load.s.pri -4
        stack 8
        retn"

    keeps_floats_in_loops { [6] => Ok(1.5f32.to_bits() as i32) } "
        proc
        push.c 0.0
        again:
        push.c 0.25
        push.s -4
        push.c 8
        sysreq.c floatadd
        stack 12
        stor.s.pri -4
        dec.s 12
        load.s.pri 12
        jnz again
        load.s.pri -4
        stack 4
        retn"

    takes_the_first_matching_case { [1] => Ok(10), [-5] => Ok(20), [2] => Ok(30) } "
        proc
        load.s.pri 12
        switch table
        table:
        casetbl 3 other
        1 first
        -5 second
        1 other
        first:
        const.pri 10
        retn
        second:
        const.pri 20
        retn
        other:
        const.pri 30
        retn"

    frees_the_stack_at_labels { [0] => Ok(7), [1] => Ok(7) } "
        proc
        push.c 7
        load.s.pri 12
        jzer done
        push.c 1
        push.c 2
        done:
        lctrl 5
        add.c -4
        sctrl 4
        pop.pri
        retn"

    indexes_arrays { [2] => Ok(5), [1] => Ok(0), [4] => Err(error::BOUNDS) } "
        proc
        const 24 5
        const.alt 16
        load.s.pri 12
        bounds 3
        lidx
        retn"

    indexes_two_arrays_alike { [1] => Ok(42), [3] => Ok(0), [-1] => Err(error::BOUNDS) } "
        proc
        const 20 30
        const 36 12
        const.alt 16
        load.s.pri 12
        bounds 3
        lidx
        push.pri
        const.alt 32
        load.s.pri 12
        bounds 3
        lidx
        pop.alt
        add
        retn"

    indexes_by_the_sum_of_two_indexes { [1, 2] => Ok(5), [0, 0] => Ok(0) } "
        proc
        const 28 5
        load.s.pri 12
        bounds 3
        move.alt
        load.s.pri 16
        bounds 3
        add
        const.alt 16
        lidx
        retn"

    writes_local_arrays { [2, 2] => Ok(9), [2, 1] => Ok(0), [4, 0] => Err(error::BOUNDS) } "
        proc
        stack -16
        zero.pri
        addr.alt -16
        fill 16
        addr.alt -16
        load.s.pri 12
        bounds 3
        idxaddr
        move.alt
        const.pri 9
        stor.i
        addr.alt -16
        load.s.pri 16
        bounds 3
        lidx
        stack 16
        retn"

    works_on_parts_of_cells { [0x1234_5678] => Ok(0x56) } "
        proc
        load.s.pri 12
        const.alt 16
        strb.i 2
        const.pri 17
        lodb.i 1
        retn"

    copies_blocks { [4] => Ok(6), [12] => Ok(5), [16] => Ok(0) } "
        proc
        const.pri 5
        zero.alt
        fill 12
        inc 0
        zero.pri
        const.alt 4
        movs 12
        load.s.pri 12
        load.i
        retn"

    copies_large_blocks { [1020] => Ok(5), [1024] => Ok(0) } "
        proc
        const.pri 5
        const.alt 256
        fill 256
        const.pri 256
        const.alt 768
        movs 256
        load.s.pri 12
        load.i
        retn"

    compares_blocks { [0] => Ok(1), [8] => Ok(0), [16] => Ok(-1), [-4] => Err(error::MEMORY) } "
        proc
        const 16 3
        load.s.pri 12
        const.alt 8
        cmps 12
        retn"

    calls_itself { [15] => Ok(610) } "
        proc
        load.s.pri 12
        const.alt 2
        jsless done
        add.c -1
        push.pri
        push.c 4
        call 8
        push.pri
        load.s.pri 12
        add.c -2
        push.pri
        push.c 4
        call 8
        pop.alt
        add
        done:
        retn"

    stops_endless_recursion { [] => Err(error::STACK) } "
        proc
        push.c 0
        call 8
        add.c 1
        retn"

    passes_cells_by_reference { [21] => Ok(42) } "
        proc
        push.s 12
        push.adr -4
        push.c 4
        call double
        load.s.pri -4
        stack 4
        retn
        double:
        proc
        lref.s.pri 12
        shl.c.pri 1
        sref.s.pri 12
        retn"

    passes_values_by_reference { [21] => Ok(22) } "
        proc
        heap 4
        load.s.pri 12
        stor.i
        push.alt
        push.c 4
        call increase
        heap -4
        retn
        increase:
        proc
        load.s.pri 12
        inc.i
        lref.s.pri 12
        retn"

    returns_arrays { [5] => Ok(5) } "
        proc
        heap 4
        push.alt
        push.s 12
        push.c 4
        call wrap
        pop.pri
        load.i
        heap -4
        retn
        wrap:
        proc
        lctrl 2
        load.s.pri 12
        sref.s.pri 16
        retn"

    changes_what_the_caller_keeps { [5] => Ok(5) } "
        proc
        push.c 0
        push.s 12
        push.c 4
        call change
        pop.pri
        retn
        change:
        proc
        load.s.pri 12
        stor.s.pri 16
        retn"

    changes_by_hand_what_the_caller_keeps { [5] => Ok(5) } "
        proc
        push.c 0
        push.s 12
        push.c 4
        call change
        pop.pri
        retn
        change:
        proc
        lctrl 2
        load.s.pri 12
        stor.s.pri 16
        retn"

    calls_by_address { [4] => Ok(9) } "
        proc
        push.s 12
        push.c 4
        const.pri double
        call.pri
        add.c 1
        retn
        double:
        proc
        load.s.pri 12
        shl.c.pri 1
        retn"

    calls_by_jumping { [4] => Ok(9) } "
        proc
        push.s 12
        push.c 4
        push.c back
        const.pri double
        sctrl 6
        back:
        add.c 1
        retn
        double:
        proc
        load.s.pri 12
        shl.c.pri 1
        retn"

    calls_through_a_function_that_jumps { [4] => Ok(18) } "
        proc
        push.c 10
        push.s 12
        push.c double
        push.c 8
        call apply
        pop.alt
        add
        retn
        apply:
        proc
        push.s 16
        push.c 4
        lctrl 6
        add.c 28
        push.pri
        load.s.pri 12
        sctrl 6
        break
        retn
        double:
        proc
        load.s.pri 12
        shl.c.pri 1
        retn"

    jumps_back_to_a_kept_address { [1000] => Ok(1000) } "
        proc
        zero 4
        lctrl 6
        stor.pri 0
        inc 4
        load.pri 4
        load.s.alt 12
        jsgeq done
        load.pri 0
        sctrl 6
        done:
        load.pri 4
        retn"

    jumps_past_code_that_keeps_an_address { [] => Ok(5) } "
        proc
        push.c 5
        const.pri kept
        sctrl 6
        retn
        lctrl 6
        kept:
        stor.pri 0
        pop.pri
        retn"

    calls_functions_that_continue_elsewhere { [0] => Ok(42), [1] => Err(9) } "
        proc
        push.s 12
        push.c 4
        call leaving
        add.c 1
        retn
        leaving:
        proc
        const 0 elsewhere
        load.pri 0
        jump.pri
        elsewhere:
        proc
        load.s.pri 16
        jnz failed
        const.pri 41
        stack 4
        retn
        failed:
        halt 9"

    returns_past_the_caller { [] => Ok(42) } "
        proc
        push.c 0
        call middle
        add.c 1
        retn
        middle:
        proc
        push.c 0
        call inner
        const.pri 100
        retn
        inner:
        proc
        load.s.pri 0
        sctrl 5
        sctrl 4
        const.pri 41
        retn"

    returns_past_the_caller_of_states { [] => Ok(42) } "
        proc
        push.c 0
        call middle
        add.c 1
        retn
        middle:
        proc
        push.c 0
        call states
        const.pri 100
        retn
        states:
        load.pri 0
        switch table
        table:
        casetbl 0 inner
        inner:
        proc
        load.s.pri 0
        sctrl 5
        sctrl 4
        const.pri 41
        retn"

    returns_past_the_caller_to_handwritten_code { [] => Ok(42) } "
        proc
        lctrl 5
        push.c 0
        call middle
        add.c 1
        retn
        middle:
        proc
        push.c 0
        call inner
        const.pri 100
        retn
        inner:
        proc
        load.s.pri 0
        sctrl 5
        sctrl 4
        const.pri 41
        retn"

    changes_a_local_of_the_caller { [5] => Ok(15) } "
        proc
        push.s 12
        push.c 0
        call double
        load.s.pri -4
        load.s.alt 12
        add
        stack 4
        retn
        double:
        proc
        load.s.pri 0
        add.c -4
        move.alt
        load.i
        shl.c.pri 1
        stor.i
        retn"

    changes_an_argument_two_calls_up { [5] => Ok(6) } "
        proc
        push.c 0
        call middle
        load.s.pri 12
        retn
        middle:
        proc
        push.c 0
        call inner
        const.pri 100
        retn
        inner:
        proc
        load.s.pri 0
        load.i
        add.c 12
        inc.i
        retn"

    changes_where_the_caller_returns { [] => Ok(52) } "
        proc
        push.c 0
        call middle
        const.pri 100
        retn
        elsewhere:
        add.c 10
        retn
        middle:
        proc
        push.c 0
        call inner
        add.c 1
        retn
        inner:
        proc
        load.s.pri 0
        add.c 4
        move.alt
        const.pri elsewhere
        stor.i
        const.pri 41
        retn"

    follows_changes_that_a_callee_makes { [7] => Ok(7), [9] => Ok(9) } "
        proc
        push.s 12
        push.c 4
        call patch
        push.c 0
        call other
        retn
        patch:
        proc
        lctrl 1
        move.alt
        lctrl 0
        sub
        add.c constant
        stor.pri 0
        load.s.pri 12
        sref.pri 0
        retn
        other:
        proc
        const.pri
        constant:
        1
        retn"

    follows_changes_that_a_callee_makes_to_it { [7] => Ok(7), [9] => Ok(9) } "
        proc
        push.s 12
        push.c 4
        call patch
        const.pri
        constant:
        1
        retn
        patch:
        proc
        lctrl 1
        move.alt
        lctrl 0
        sub
        add.c constant
        stor.pri 0
        load.s.pri 12
        sref.pri 0
        retn"

    calls_changed_functions_that_walk_frames { [7] => Ok(7), [9] => Ok(9) } "
        proc
        push.s 12
        push.c 4
        call patch
        push.c 0
        call middle
        retn
        middle:
        proc
        push.c 0
        call inner
        const.pri
        constant:
        1
        retn
        inner:
        proc
        load.s.pri 0
        retn
        patch:
        proc
        lctrl 1
        move.alt
        lctrl 0
        sub
        add.c constant
        stor.pri 0
        load.s.pri 12
        sref.pri 0
        retn"

    stops_in_callees_that_walk_frames { [0] => Err(9), [1] => Err(8) } "
        proc
        push.s 12
        push.c 4
        call middle
        retn
        middle:
        proc
        push.s 12
        push.c 4
        call inner
        halt 8
        inner:
        proc
        load.s.pri 0
        load.s.pri 12
        jnz back
        halt 9
        back:
        retn"

    returns_arrays_from_states { [5] => Ok(5) } "
        proc
        heap 4
        push.alt
        push.s 12
        push.c 4
        call states
        pop.pri
        load.i
        heap -4
        retn
        states:
        load.pri 0
        switch table
        table:
        casetbl 0 wrap
        wrap:
        proc
        load.s.pri 12
        sref.s.pri 16
        retn"

    moves_the_heap { [7] => Ok(7) } "
        proc
        heap 8
        load.s.pri 12
        stor.i
        lctrl 2
        add.c -8
        sctrl 2
        heap 4
        move.pri
        load.i
        retn"

    ends_the_script { [3] => Ok(3) } "
        proc
        push.c 0
        call last
        const.pri 100
        retn
        last:
        proc
        load.s.pri 0
        add.c 12
        load.i
        halt 0"

    leaves_code_in_the_data_to_the_interpreter { [] => Err(INTERPRETED) } "
        proc
        const.pri 1000
        sctrl 6"

    returns_from_code_in_the_data { [4] => Ok(13) } "
        proc
        const 0 46
        const 4 3
        const 8 12
        const 12 87
        const 16 1
        const 20 48
        push.s 12
        push.c 0
        call size_of_code
        push.pri
        push.c 8
        call add_to_double
        retn
        size_of_code:
        proc
        lctrl 0
        move.alt
        lctrl 1
        sub
        retn
        add_to_double:
        proc
        load.s.pri 16
        shl.c.pri 1
        push.pri
        push.s 16
        push.s 12
        push.c 8
        call apply
        load.s.alt -4
        add
        stack 4
        retn
        apply:
        proc
        push.s 16
        push.c 4
        push.c back
        load.s.pri 12
        sctrl 6
        back:
        retn"

    returns_from_code_in_the_data_to_a_linked_function { [4] => Ok(10) } "
        proc
        const 0 46
        const 4 11
        const 8 5
        const 12 48
        push.s 12
        push.c 0
        call size_of_code
        inc.s -4
        push.pri
        push.c 4
        call jump_to
        load.s.alt -4
        add
        stack 4
        retn
        size_of_code:
        proc
        lctrl 0
        move.alt
        lctrl 1
        sub
        retn
        jump_to:
        proc
        push.c 0
        push.c back
        load.s.pri 12
        sctrl 6
        back:
        retn"

    reads_its_own_code { [-4] => Ok(48), [-100_000] => Err(error::MEMORY) } "
        proc
        lref.s.pri 12
        retn"
}

macro_rules! traces {
    ($(
        $name:ident { $arguments:expr => $locals:expr $(, $label:literal $passed:expr)* }
        $source:literal
    )+) => {$(
        #[test]
        fn $name() {
            assert_trace($source, &$arguments, &$locals, &[$(($label, &$passed)),*]);
        }
    )+};
}

traces! {
    shows_debuggers_the_function_that_failed { [8] => [8, 5] } "
        proc
        break
        push.c 5
        break
        statement:
        load.s.pri 12
        push.pri
        bounds 3
        failed:
        stack 8
        retn"

    shows_debuggers_the_callers_of_inlined_code { [1, 9] => [], "chosen" [10], "back" [7, 10] } "
        proc
        break
        push.c 5
        push.s 16
        push.c 7
        push.c 8
        call choose
        back:
        stack 4
        retn
        choose:
        proc
        break
        inc.s 16
        push.s 16
        push.c 4
        call pick
        chosen:
        retn
        pick:
        proc
        break
        statement:
        load.s.pri 12
        bounds 3
        failed:
        retn"

    shows_debuggers_every_call_of_a_recursion { [2] => [], "again" [0], "again" [1], "first" [2] } "
        proc
        break
        push.s 12
        push.c 4
        call descend
        first:
        retn
        descend:
        proc
        break
        load.s.pri 12
        jnz deeper
        break
        statement:
        zero.alt
        sdiv
        failed:
        retn
        deeper:
        add.c -1
        push.pri
        push.c 4
        call descend
        again:
        retn"

    shows_debuggers_the_native_that_failed { [6] => [4, 6] } "
        proc
        break
        statement:
        push.s 12
        push.c 4
        sysreq.c fail
        failed:
        stack 8
        retn"
}

#[test]
fn shows_debuggers_the_function_that_found_no_stack() {
    let source = "
        proc
        break
        const.pri 1
        push.pri
        push.c 4
        call 8
        retn";
    for mode in MODES {
        let mut machine = Machine::new(source);
        machine.attach_debugger();
        let _jit = machine.compile(mode);
        assert_eq!(machine.call(&[1]), Err(error::STACK));

        let trace = machine.trace();
        assert_eq!((trace.statement, &trace.calls[0]), (16, &(44, vec![1])));
    }
}

#[test]
fn shows_natives_their_callers() {
    let source = "
        proc
        inc.s 12
        push.c 2
        push.c 4
        call inner
        retn
        inner:
        proc
        inc.s 12
        push.c 0
        sysreq.c join_calls
        stack 4
        retn";
    for mode in MODES {
        let mut machine = Machine::new(source);
        machine.attach_debugger();
        let _jit = machine.compile(mode);
        assert_eq!(machine.call(&[3]), Ok(34));
    }
}

#[test]
fn lets_crash_reports_through_compiled_code() {
    assert_eq!(call_native("is_deeper", &[stack_depth()], ""), Ok(1));
}

#[test]
fn leads_natives_through_a_replaced_callback() {
    let source = "proc\n push.c 2\n push.s 12\n push.c 8\n sysreq.c join\n stack 12\n retn";
    for mode in MODES {
        let mut machine = Machine::new(source);
        machine.follow_natives();
        let _jit = machine.compile(mode);
        assert_eq!(machine.call(&[4]), Ok(42));
        assert_eq!(machine.followed_natives(), 1);
    }
}

#[test]
fn ends_the_script_with_a_call_to_its_end() {
    assert_eq!(compute("push.c 0\n call 0\n const.pri 5", 7, 0), Ok(7));
}

#[test]
fn passes_zero_for_missing_arguments() {
    let mut machine = Machine::new("proc\n load.s.pri 12\n load.s.alt 40\n add\n retn");
    let _jit = machine.compile(Mode::Optimized);
    assert_eq!(machine.call(&[7]), Ok(7));
}

#[test]
fn follows_changes_to_the_code() {
    let source = "
        proc
        lctrl 1
        move.alt
        lctrl 0
        sub
        add.c constant
        stor.pri 0
        load.s.pri 12
        sref.pri 0
        push.c 0
        call other
        retn
        other:
        proc
        const.pri
        constant:
        1
        retn";
    let mut machine = Machine::new(source);
    let mut jit = machine.compile(Mode::Optimized);
    assert_eq!([7, 9].map(|value| machine.call(&[value])), [Ok(7), Ok(9)]);
    assert!(jit.is_outdated());

    unsafe { jit.uninstall() };
    let changed = source.replace("1\n        retn", "9\n        retn");
    assert_eq!(machine.code(), assemble(&format!("halt 0\n{changed}")));
}

#[test]
fn follows_changes_during_the_compilation() {
    let mut machine = Machine::new("proc\n const.pri 1\n retn");
    let mut jit = unsafe { Jit::new(&mut *machine.amx, INTERPRETER) };
    jit.compile(1, 0);
    let constant = machine.code().iter().rposition(|&cell| cell == 1).expect("it is there");
    unsafe {
        jit.host.live_code.add(constant).write(9);
        jit.catch_up(None);
        jit.install();
    }
    assert_eq!(machine.call(&[]), Ok(9));
    assert!(jit.is_outdated());
}

#[test]
fn leaves_reserved_code_as_it_is() {
    let source = "
        proc
        lctrl 1
        move.alt
        lctrl 0
        sub
        add.c space
        stor.pri 0
        load.s.pri 12
        sref.pri 0
        retn
        proc
        space:
        nop
        nop
        nop
        retn";
    let mut machine = Machine::new(source);
    let _jit = machine.compile(Mode::Optimized);
    assert_eq!(machine.call(&[48]), Ok(48));
    assert!(machine.code().ends_with(&assemble("proc\n retn\n nop\n nop\n retn")));
}

#[test]
fn drops_drafts_of_functions_that_change() {
    let mut machine = Machine::new("proc\n const.pri 1\n retn");
    let mut jit = machine.compile(Mode::Baseline);
    jit.discard_code();
    assert_eq!(machine.call(&[]), Ok(1));
    let constant = jit.host.script.code.iter().rposition(|&cell| cell == 1).expect("it is there");
    for (value, is_compiled) in [(9, false), (9, true)] {
        let codes = jit.draft(Duration::ZERO).into_iter().map(Draft::assemble).collect();
        jit.change_code(constant, value);
        jit.add_drafted(codes);
        assert_eq!(jit.code_for(8).is_some(), is_compiled);
        assert_eq!(machine.call(&[]), Ok(value));
    }
}

#[test]
fn compiles_what_would_take_long_to_emulate() {
    let source = "
        proc
        load.s.pri 12
        again:
        dec.pri
        jnz again
        retn";
    let mut machine = Machine::new(source);
    let mut jit = machine.compile(Mode::Baseline);
    jit.discard_code();
    assert_eq!(machine.call(&[1000]), Ok(0));
    assert!(jit.code_for(8).is_none());
    assert_eq!(machine.call(&[100_000]), Ok(0));
    assert!(jit.code_for(8).is_some());
}

#[test]
fn compiles_what_ran_past_the_limit_of_emulation() {
    let mut machine = Machine::new("proc\n const.pri 1\n retn");
    let mut jit = machine.compile(Mode::Baseline);
    jit.discard_code();
    jit.request(8, 8, 90_000);
    assert_eq!(machine.call(&[]), Ok(1));
    assert!(jit.code_for(8).is_some());
}

#[test]
fn follows_changes_to_block_sizes() {
    let source = "proc\n load.s.pri 12\n stor.pri -16\n zero.alt\n fill 0\n load.pri 8\n retn";
    let mut machine = Machine::new(source);
    let jit = machine.compile(Mode::Optimized);
    assert_eq!([8, 12].map(|bytes| machine.call(&[bytes])), [Ok(0), Ok(12)]);
    assert!(!jit.is_outdated());
}

#[test]
fn leaves_functions_that_sleep_to_the_interpreter() {
    let mut machine = Machine::new("proc\n halt 12\n retn");
    let code = machine.code().to_vec();
    let _jit = machine.compile(Mode::Optimized);
    assert_eq!(machine.call(&[]), Err(INTERPRETED));
    assert_eq!(machine.code(), code);
}
