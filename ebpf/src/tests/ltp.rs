//! LTP's `testcases/kernel/syscalls/bpf`, program by program, with the
//! privilege each test runs at.

use super::*;
use crate::helpers::*;
use crate::insn::*;
use crate::prog;

/// `bpf_map01`: hash and array, lookup before and after update.
#[test]
fn bpf_map01() {
    let h = Map::new(Def {
        map_type: map_type::HASH,
        key_size: 8,
        value_size: 1024,
        max_entries: 1,
        ..Def::default()
    })
    .unwrap();
    let mut out = [b'x'; 1024];
    assert_eq!(h.lookup_copy(b"12345678", &mut out), Err(Error::NoEnt));
    let val: alloc::vec::Vec<u8> = (0..1024).map(|i| (i % 256) as u8).collect();
    h.update(b"12345678", &val, 0).unwrap();
    h.lookup_copy(b"12345678", &mut out).unwrap();
    assert_eq!(&out[..], &val[..]);

    let a = array(1024, 1);
    let mut out = [b'x'; 1024];
    a.lookup_copy(&0u32.to_ne_bytes(), &mut out).unwrap();
    assert!(out.iter().all(|&b| b == 0));
    a.update(&0u32.to_ne_bytes(), &val, 0).unwrap();
    a.lookup_copy(&0u32.to_ne_bytes(), &mut out).unwrap();
    assert_eq!(&out[..], &val[..]);
}

/// `bpf_prog01`: `map[0] = 1`.
#[test]
fn bpf_prog01() {
    let m = array(8, 1);
    let p = prog![
        ld_map_fd(1, 0),
        mov64_reg(2, FP),
        alu64_imm(ADD, 2, -8),
        st_mem(DW, 2, 0, 0),
        call(MAP_LOOKUP_ELEM),
        jmp_imm(JEQ, 0, 0, 3),
        mov64_reg(1, 0),
        st_mem(DW, 1, 0, 1),
        mov64_imm(0, 0),
        exit(),
    ];
    let p = load(&p, &[m.clone()], ROOT).unwrap();
    let o = run(&p);
    assert!(!o.faulted);
    assert_eq!(get(&m, 0), 1);
}

/// `bpf_prog02`: 64-bit arithmetic, `CAP_SYS_ADMIN` dropped.
#[test]
fn bpf_prog02() {
    const A64INT: u64 = 1 << 60;
    let m = array(8, 2);
    let p = prog![
        mov64_imm(6, 1),
        ld_map_fd(1, 0),
        mov64_reg(2, FP),
        alu64_imm(ADD, 2, -4),
        st_mem(W, 2, 0, 0),
        call(MAP_LOOKUP_ELEM),
        jmp_imm(JEQ, 0, 0, 17),
        mov64_reg(3, 0),
        ld_imm64(4, A64INT),
        alu64_reg(ADD, 4, 6),
        stx_mem(DW, 3, 4, 0),
        ld_map_fd(1, 0),
        mov64_reg(2, FP),
        alu64_imm(ADD, 2, -4),
        st_mem(W, 2, 0, 1),
        call(MAP_LOOKUP_ELEM),
        jmp_imm(JEQ, 0, 0, 5),
        mov64_reg(3, 0),
        ld_imm64(4, A64INT),
        alu64_reg(SUB, 4, 6),
        stx_mem(DW, 3, 4, 0),
        mov64_imm(0, 0),
        exit(),
    ];
    for opts in [ROOT, USER] {
        let p = load(&p, &[m.clone()], opts).unwrap();
        assert!(!run(&p).faulted);
        assert_eq!(get(&m, 0), A64INT + 1);
        assert_eq!(get(&m, 1), A64INT - 1);
    }
}

/// `bpf_prog03` (CVE-2017-16995): a sign-extension mistake would let the
/// map pointer be moved 64 bytes back, into the map's own header.
#[test]
fn bpf_prog03_refused() {
    let m = array(8, 32);
    let p = prog![
        ld_map_fd(1, 0),
        mov64_reg(8, FP),
        alu64_imm(ADD, 8, -4),
        mov32_imm(2, 0),
        stx_mem(W, 8, 2, 0),
        mov64_reg(2, 8),
        call(MAP_LOOKUP_ELEM),
        jmp_imm(JNE, 0, 0, 2),
        mov64_reg(0, 0),
        exit(),
        mov32_imm(1, -1),
        alu64_imm(ADD, 1, 1),
        alu64_imm(RSH, 1, 26),
        stx_mem(DW, 0, 1, 0),
        mov64_reg(2, 0),
        alu64_reg(SUB, 2, 1),
        mov64_imm(3, 0xdeadbeefu32 as i32),
        stx_mem(DW, 2, 3, 0),
        alu64_reg(SUB, 2, 1),
        stx_mem(DW, 2, 3, 0),
        alu64_reg(SUB, 2, 1),
        stx_mem(DW, 2, 3, 0),
        alu64_reg(SUB, 2, 1),
        stx_mem(DW, 2, 3, 0),
        mov32_imm(0, 0),
        exit(),
    ];
    for opts in [ROOT, USER] {
        let (e, log) = load(&p, &[m.clone()], opts).unwrap_err();
        assert_eq!(e, Error::Acces);
        assert!(!log.is_empty());
    }
}

/// `bpf_prog04` (CVE-2018-18445): 32-bit right shift must truncate first.
#[test]
fn bpf_prog04_refused() {
    let m = array(8, 1);
    let p = prog![
        mov64_imm(8, 2),
        alu64_imm(LSH, 8, 31),
        alu32_imm(RSH, 8, 31),
        alu32_imm(SUB, 8, 2),
        ld_map_fd(1, 0),
        mov64_reg(2, FP),
        alu64_imm(ADD, 2, -4),
        st_mem(W, 2, 0, 0),
        call(MAP_LOOKUP_ELEM),
        jmp_imm(JNE, 0, 0, 1),
        exit(),
        alu64_reg(ADD, 0, 8),
        stx_mem(DW, 0, 8, 0),
        mov64_imm(0, 0),
        exit(),
    ];
    for opts in [ROOT, USER] {
        let (e, log) = load(&p, &[m.clone()], opts).unwrap_err();
        assert_eq!(e, Error::Acces);
        assert!(!log.is_empty());
    }
}

/// `bpf_prog05` (CVE-2021-3444): 32-bit division and modulo by zero.
#[test]
fn bpf_prog05() {
    let m = array(8, 8);
    let ensure = prog![
        mov64_reg(2, FP),
        mov64_imm(3, -1),
        alu64_reg(ADD, 2, 3),
        st_mem(B, 2, 0, 0),
        mov64_imm(0, 0),
        exit(),
    ];
    let p = load(&ensure, &[], USER).unwrap();
    assert!(!run(&p).faulted);
    let p = prog![
        ld_imm64(6, 1 << 32),
        mov64_imm(7, -1),
        alu32_reg(DIV, 7, 6),
        map_array_stx(0, 0, 6),
        map_array_stx(0, 1, 7),
        ld_imm64(6, 1 << 32),
        mov64_imm(7, -1),
        alu32_reg(MOD, 7, 6),
        map_array_stx(0, 2, 6),
        map_array_stx(0, 3, 7),
        mov64_imm(0, 0),
        exit(),
    ];
    let p = load(&p, &[m.clone()], USER).unwrap();
    assert!(!run(&p).faulted);
    assert_eq!(get(&m, 0), 1 << 32);
    assert_eq!(get(&m, 1), 0);
    assert_eq!(get(&m, 2), 1 << 32);
    assert_eq!(get(&m, 3), u32::MAX as u64);
}

/// `bpf_prog06` (CVE-2021-4204): submitting a record moved back.
#[test]
fn bpf_prog06_refused() {
    let r = ring(4096);
    let p = prog![
        ld_map_fd(1, 0),
        mov64_imm(2, 0xff0),
        mov64_imm(3, 0),
        call(RINGBUF_RESERVE),
        jmp_imm(JNE, 0, 0, 2),
        mov64_imm(0, 2),
        exit(),
        alu64_imm(SUB, 0, 0x3008 - 0x38),
        mov64_reg(1, 0),
        mov64_imm(2, 1),
        call(RINGBUF_SUBMIT),
        mov64_imm(0, 0),
        exit(),
    ];
    for opts in [ROOT, USER] {
        assert_eq!(load(&p, &[r.clone()], opts).unwrap_err().0, Error::Acces);
    }
}

/// `bpf_prog07` (CVE-2022-23222): arithmetic on a maybe-NULL pointer.
#[test]
fn bpf_prog07_refused() {
    let r = ring(4096);
    let p = prog![
        ld_map_fd(1, 0),
        mov64_imm(2, 4096),
        mov64_imm(3, 0),
        call(RINGBUF_RESERVE),
        mov64_reg(1, 0),
        alu64_imm(ADD, 1, 1),
        jmp_imm(JEQ, 0, 0, 5),
        mov64_reg(1, 0),
        mov64_imm(2, 1),
        call(RINGBUF_DISCARD),
        mov64_imm(0, 2),
        exit(),
        alu64_imm(MUL, 1, 8),
        mov64_reg(3, FP),
        alu64_imm(ADD, 3, -8),
        alu64_reg(ADD, 3, 1),
        st_mem(DW, 3, 0, i32::MAX),
        mov64_imm(0, 0),
        exit(),
    ];
    for opts in [ROOT, USER] {
        assert_eq!(load(&p, &[r.clone()], opts).unwrap_err().0, Error::Acces);
    }
}

/// A ring buffer used as it should be: reserve, fill, submit.
#[test]
fn ringbuf_reserve_submit() {
    let r = ring(4096);
    let p = prog![
        ld_map_fd(1, 0),
        mov64_imm(2, 16),
        mov64_imm(3, 0),
        call(RINGBUF_RESERVE),
        jmp_imm(JNE, 0, 0, 2),
        mov64_imm(0, 0),
        exit(),
        st_mem(DW, 0, 8, 42),
        mov64_reg(1, 0),
        mov64_imm(2, 0),
        call(RINGBUF_SUBMIT),
        mov64_imm(0, 1),
        exit(),
    ];
    let p = load(&p, &[r.clone()], USER).unwrap();
    let o = run(&p);
    assert_eq!((o.ret, o.faulted), (1, false));
    assert_eq!(r.ring_query(3), 24);
}
