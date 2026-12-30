//! What the verifier must refuse, one rule per test.

use super::*;
use crate::helpers::*;
use crate::insn::*;
use crate::prog;

fn refused(p: &[Insn], maps: &[Arc<Map>], opts: Options) -> Error {
    match load(p, maps, opts) {
        Ok(_) => panic!("loaded: {p:?}"),
        Err((e, log)) => {
            assert!(!log.is_empty(), "no log for {e:?}");
            e
        }
    }
}

#[test]
fn uninitialized_register() {
    assert_eq!(refused(&[mov64_reg(0, 2), exit()], &[], ROOT), Error::Acces);
    assert_eq!(refused(&[exit()], &[], ROOT), Error::Acces);
}

#[test]
fn frame_pointer_is_read_only() {
    assert_eq!(
        refused(&[mov64_imm(10, 0), mov64_imm(0, 0), exit()], &[], ROOT),
        Error::Acces
    );
}

#[test]
fn uninitialized_stack() {
    let p = prog![ldx_mem(DW, 0, FP, -8), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
    // One byte written of the four read.
    let p = prog![st_mem(B, FP, -4, 1), ldx_mem(W, 0, FP, -4), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
}

#[test]
fn stack_bounds_and_alignment() {
    let p = prog![st_mem(DW, FP, -520, 0), mov64_imm(0, 0), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
    let p = prog![st_mem(DW, FP, 0, 0), mov64_imm(0, 0), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
    let p = prog![st_mem(W, FP, -6, 0), mov64_imm(0, 0), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
}

#[test]
fn spilled_pointer_round_trip_and_partial_read() {
    // Spill r10, fill it back, store through it: fine.
    let ok = prog![
        stx_mem(DW, FP, FP, -8),
        ldx_mem(DW, 1, FP, -8),
        st_mem(DW, 1, -16, 0),
        mov64_imm(0, 0),
        exit()
    ];
    load(&ok, &[], USER).unwrap();
    // Half of a spilled pointer is a leak for an unprivileged caller.
    let p = prog![stx_mem(DW, FP, FP, -8), ldx_mem(W, 0, FP, -8), exit()];
    assert_eq!(refused(&p, &[], USER), Error::Acces);
    let p = prog![
        stx_mem(DW, FP, FP, -8),
        st_mem(W, FP, -8, 0),
        mov64_imm(0, 0),
        exit()
    ];
    assert_eq!(refused(&p, &[], USER), Error::Acces);
}

fn lookup_then(rest: alloc::vec::Vec<Insn>) -> alloc::vec::Vec<Insn> {
    prog![
        ld_map_fd(1, 0),
        mov64_reg(2, FP),
        alu64_imm(ADD, 2, -4),
        st_mem(W, 2, 0, 0),
        call(MAP_LOOKUP_ELEM),
        rest
    ]
}

#[test]
fn null_pointer_dereference() {
    let m = array(8, 1);
    let p = lookup_then(prog![st_mem(DW, 0, 0, 1), mov64_imm(0, 0), exit()]);
    assert_eq!(refused(&p, &[m], ROOT), Error::Acces);
}

#[test]
fn map_value_bounds() {
    let m = array(8, 1);
    for (off, ok) in [(0, true), (1, false), (-1, false), (8, false)] {
        let p = lookup_then(prog![
            jmp_imm(JEQ, 0, 0, 1),
            st_mem(DW, 0, off, 1),
            mov64_imm(0, 0),
            exit()
        ]);
        assert_eq!(load(&p, &[m.clone()], ROOT).is_ok(), ok, "off {off}");
    }
}

#[test]
fn variable_offset_bounded_by_a_check() {
    let m = array(64, 1);
    // r1 = *(u32 *)(map + 0); if r1 > 56 goto out; *(u64 *)(map + r1) = 0
    let body = |limit: i32| {
        lookup_then(prog![
            jmp_imm(JEQ, 0, 0, 5),
            ldx_mem(W, 1, 0, 0),
            jmp_imm(JGT, 1, limit, 3),
            alu64_reg(ADD, 0, 1),
            st_mem(DW, 0, 0, 0),
            ja(0),
            mov64_imm(0, 0),
            exit()
        ])
    };
    let p = load(&body(56), &[m.clone()], USER).unwrap();
    assert!(!run(&p).faulted);
    assert_eq!(refused(&body(57), &[m], USER), Error::Acces);
}

#[test]
fn pointer_leaks_for_unprivileged() {
    let m = array(8, 1);
    // map[0] = fp
    let p = lookup_then(prog![
        jmp_imm(JEQ, 0, 0, 1),
        stx_mem(DW, 0, FP, 0),
        mov64_imm(0, 0),
        exit()
    ]);
    assert_eq!(refused(&p, &[m.clone()], USER), Error::Acces);
    load(&p, &[m], ROOT).unwrap();
    // return fp
    assert_eq!(
        refused(&[mov64_reg(0, FP), exit()], &[], USER),
        Error::Acces
    );
    // if fp > 5
    let p = prog![mov64_imm(0, 0), jmp_imm(JGT, FP, 5, 0), exit()];
    assert_eq!(refused(&p, &[], USER), Error::Acces);
    // w0 = w10
    let p = prog![ins(ALU | MOV | X, 0, FP, 0, 0), exit()];
    assert_eq!(refused(&p, &[], USER), Error::Acces);
    // r0 = r10 - r10
    let p = prog![mov64_reg(0, FP), alu64_reg(SUB, 0, FP), exit()];
    assert_eq!(refused(&p, &[], USER), Error::Acces);
    load(&p, &[], ROOT).unwrap();
}

#[test]
fn pointer_bitwise_and_32_bit_arithmetic() {
    let p = prog![
        mov64_reg(1, FP),
        alu64_imm(AND, 1, 0xff),
        mov64_imm(0, 0),
        exit()
    ];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
    let p = prog![
        mov64_reg(1, FP),
        alu32_imm(ADD, 1, 1),
        mov64_imm(0, 0),
        exit()
    ];
    assert_eq!(refused(&p, &[], ROOT), Error::Acces);
}

#[test]
fn context_access() {
    // len: read ok; write no. cb[0]: write ok. data (76): no.
    load(&[ldx_mem(W, 0, 1, 0), exit()], &[], USER).unwrap();
    assert_eq!(
        refused(&[st_mem(W, 1, 0, 0), mov64_imm(0, 0), exit()], &[], USER),
        Error::Acces
    );
    load(
        &[st_mem(W, 1, 48, 7), ldx_mem(W, 0, 1, 48), exit()],
        &[],
        USER,
    )
    .unwrap();
    assert_eq!(
        refused(&[ldx_mem(W, 0, 1, 76), exit()], &[], USER),
        Error::Acces
    );
    assert_eq!(
        refused(&[ldx_mem(B, 0, 1, 0), exit()], &[], USER),
        Error::Acces
    );
}

#[test]
fn control_flow() {
    // A loop.
    assert_eq!(
        refused(&[mov64_imm(0, 0), ja(-2), exit()], &[], ROOT),
        Error::Inval
    );
    // Unreachable.
    assert_eq!(
        refused(&[mov64_imm(0, 0), exit(), exit()], &[], ROOT),
        Error::Inval
    );
    // Out of range, falling off the end.
    assert_eq!(
        refused(&[mov64_imm(0, 0), ja(5), exit()], &[], ROOT),
        Error::Inval
    );
    assert_eq!(refused(&[mov64_imm(0, 0)], &[], ROOT), Error::Inval);
    // Into the middle of a 64-bit immediate.
    let p = prog![ja(1), ld_imm64(0, 1), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::Inval);
}

#[test]
fn bad_encodings() {
    // Unknown ALU op, nonzero reserved fields, bad shift, divide by 0 const.
    assert_eq!(
        refused(&[ins(ALU64 | 0xe0, 0, 0, 0, 0), exit()], &[], ROOT),
        Error::Inval
    );
    assert_eq!(
        refused(&[ins(ALU64 | MOV | K, 0, 1, 0, 0), exit()], &[], ROOT),
        Error::Inval
    );
    assert_eq!(
        refused(&[mov64_imm(0, 1), alu64_imm(LSH, 0, 64), exit()], &[], ROOT),
        Error::Inval
    );
    assert_eq!(
        refused(&[mov64_imm(0, 1), alu64_imm(DIV, 0, 0), exit()], &[], ROOT),
        Error::Inval
    );
    // bpf-to-bpf call.
    assert_eq!(
        refused(&[ins(JMP | CALL, 0, 1, 0, 1), exit()], &[], ROOT),
        Error::Inval
    );
    // Unknown helper, and one a socket filter may not call.
    assert_eq!(refused(&[call(9999), exit()], &[], ROOT), Error::Inval);
    assert_eq!(
        refused(&[call(GET_CURRENT_PID_TGID), exit()], &[], ROOT),
        Error::Inval
    );
}

#[test]
fn map_fd_must_be_a_map() {
    let p = prog![ld_map_fd(1, 3), mov64_imm(0, 0), exit()];
    assert_eq!(refused(&p, &[], ROOT), Error::BadFd);
}

#[test]
fn ring_reference_must_be_released() {
    let r = ring(4096);
    let reserve = prog![
        ld_map_fd(1, 0),
        mov64_imm(2, 8),
        mov64_imm(3, 0),
        call(RINGBUF_RESERVE)
    ];
    // Not released on the non-NULL path.
    let p = prog![reserve.clone(), mov64_imm(0, 0), exit()];
    assert_eq!(refused(&p, &[r.clone()], USER), Error::Acces);
    // Size not a constant.
    let p = prog![
        ldx_mem(W, 2, 1, 0),
        ld_map_fd(1, 0),
        mov64_imm(3, 0),
        call(RINGBUF_RESERVE),
        mov64_imm(0, 0),
        exit()
    ];
    assert_eq!(refused(&p, &[r.clone()], USER), Error::Acces);
    // Used after it was given back.
    let p = prog![
        reserve,
        jmp_imm(JEQ, 0, 0, 5),
        mov64_reg(6, 0),
        mov64_reg(1, 0),
        mov64_imm(2, 0),
        call(RINGBUF_SUBMIT),
        st_mem(DW, 6, 0, 0),
        mov64_imm(0, 0),
        exit()
    ];
    assert_eq!(refused(&p, &[r], USER), Error::Acces);
}

#[test]
fn tracing_types_need_cap_bpf() {
    let p = [mov64_imm(0, 0), exit()];
    let mut o = USER;
    o.prog_type = prog_type::KPROBE;
    assert_eq!(load(&p, &[], o).unwrap_err().0, Error::Perm);
    o.capable = true;
    load(&p, &[], o).unwrap();
}

#[test]
fn too_long_for_unprivileged() {
    let mut p = alloc::vec![mov64_imm(0, 0); 4096];
    p.push(exit());
    assert_eq!(load(&p, &[], USER).unwrap_err().0, Error::TooBig);
    load(&p, &[], ROOT).unwrap();
}

#[test]
fn ld_abs_reads_the_packet() {
    // r6 = ctx; r0 = byte 0 of "Ahoj!": 'A'.
    let p = prog![mov64_reg(6, 1), ins(LD | ABS | B, 0, 0, 0, 0), exit()];
    let p = load(&p, &[], USER).unwrap();
    assert_eq!(run(&p).ret, b'A' as u64);
    // Past the end: the program ends with 0.
    let p = prog![
        mov64_reg(6, 1),
        ins(LD | ABS | W, 0, 0, 0, 100),
        mov64_imm(0, 9),
        exit()
    ];
    let p = load(&p, &[], USER).unwrap();
    let o = run(&p);
    assert_eq!((o.ret, o.faulted), (0, false));
    // r6 not the context.
    let p = prog![ins(LD | ABS | B, 0, 0, 0, 0), exit()];
    assert_eq!(refused(&p, &[], USER), Error::Acces);
}
