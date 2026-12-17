//! The classic-BPF machine and what a chain of filters answers.
//!
//! The rules here were held against a real Linux (6.18): 20,000 random
//! programs, each installed there with `prctl(PR_SET_SECCOMP)` and here with
//! [`check`], were accepted and refused alike, and answered alike.

extern crate std;

use super::*;
use alloc::vec;

/// An instruction that does not jump.
const fn st(code: u16, k: u32) -> Insn {
    Insn {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

/// One that does.
const fn jp(code: u16, k: u32, jt: u8, jf: u8) -> Insn {
    Insn { code, jt, jf, k }
}

const fn ret(k: u32) -> Insn {
    st(op::RET_K, k)
}

/// Byte offsets into `struct seccomp_data`.
const NR: u32 = 0;
const ARCH: u32 = 4;
const ARG0_LOW: u32 = 16;
const ARG0_HIGH: u32 = 20;

fn a_call(nr: u32) -> Data {
    Data {
        nr,
        arch: ARCH_NATIVE,
        ip: 0x1111_2222_3333_4444,
        args: [0xaaaa_bbbb_cccc_dddd, 1, 2, 3, 4, 0x5555_6666_7777_8888],
    }
}

fn alone(prog: &[Insn]) -> Arc<Filter> {
    Filter::new(prog.to_vec(), None, Charge::none()).unwrap()
}

fn after(prog: &[Insn], prev: &Arc<Filter>) -> Arc<Filter> {
    Filter::new(prog.to_vec(), Some(prev.clone()), Charge::none()).unwrap()
}

/// What `prog` leaves in `A`.
fn value(prog: &[Insn]) -> u32 {
    let mut p = prog.to_vec();
    p.push(st(op::RET_A, 0));
    check(&p).unwrap();
    execute(&p, &a_call(7).words())
}

#[test]
fn a_program_reads_the_call_where_seccomp_data_has_it() {
    for (at, want) in [
        (NR, 7),
        (ARCH, ARCH_NATIVE),
        (8, 0x3333_4444),
        (12, 0x1111_2222),
        (ARG0_LOW, 0xcccc_dddd),
        (ARG0_HIGH, 0xaaaa_bbbb),
        (24, 1),
        (56, 0x7777_8888),
        (60, 0x5555_6666),
    ] {
        assert_eq!(value(&[st(op::LD_W_ABS, at)]), want, "at byte {}", at);
    }
    assert_eq!(value(&[st(op::LD_W_LEN, 0)]), 64);
}

#[test]
fn arithmetic_is_unsigned_and_wraps_at_thirty_two_bits() {
    let with = |a: u32, code: u16, k: u32| value(&[st(op::LD_IMM, a), st(code, k)]);
    assert_eq!(with(u32::MAX, op::ADD_K, 2), 1);
    assert_eq!(with(1, op::SUB_K, 2), u32::MAX);
    assert_eq!(with(0x8000_0001, op::MUL_K, 2), 2);
    assert_eq!(with(u32::MAX, op::DIV_K, 2), 0x7fff_ffff);
    assert_eq!(with(0x8000_0000, op::RSH_K, 31), 1);
    assert_eq!(with(1, op::NEG, 0), u32::MAX);
    // A shift by a register takes its count modulo 32.
    let by_x = [st(op::LDX_IMM, 33), st(op::LD_IMM, 1), st(op::LSH_X, 0)];
    assert_eq!(value(&by_x), 2);
    // And a division by a register that holds 0 ends the program with 0,
    // which is `KILL_THREAD`.
    let by_zero = alone(&[st(op::LD_IMM, 1), st(op::DIV_X, 0), ret(RET_ALLOW)]);
    assert_eq!(by_zero.run(&a_call(0)), Verdict::KillThread);
}

#[test]
fn a_program_that_might_not_end_well_is_refused() {
    let bad: &[(&str, &[Insn])] = &[
        ("empty", &[]),
        ("no answer at the end", &[st(op::LD_IMM, 0)]),
        ("a jump off the end", &[jp(op::JEQ_K, 0, 1, 0), ret(0)]),
        ("ja off the end", &[st(op::JA, 1), ret(0)]),
        ("ja that wraps", &[st(op::JA, u32::MAX), ret(0)]),
        ("past the data", &[st(op::LD_W_ABS, 64), ret(0)]),
        ("half a word", &[st(op::LD_W_ABS, 2), ret(0)]),
        ("a byte load", &[st(0x30, 0), ret(0)]),
        ("an indirect load", &[st(0x40, 0), ret(0)]),
        ("scratch word 16", &[st(op::ST, 16), ret(0)]),
        ("divide by 0", &[st(op::DIV_K, 0), ret(0)]),
        ("shift by 32", &[st(op::LSH_K, 32), ret(0)]),
        ("mod, which seccomp has not", &[st(0x94, 1), ret(0)]),
        ("scratch never written", &[st(op::LD_MEM, 0), ret(0)]),
        (
            "scratch written on one way only",
            &[
                jp(op::JEQ_K, 0, 0, 1),
                st(op::ST, 3),
                st(op::LD_MEM, 3),
                ret(0),
            ],
        ),
    ];
    for (what, prog) in bad {
        assert_eq!(check(prog), Err(LxError::EINVAL), "{}", what);
    }
    assert_eq!(check(&vec![ret(0); MAX_INSNS + 1]), Err(LxError::EINVAL));
    assert_eq!(check(&vec![ret(0); MAX_INSNS]), Ok(()));
    let both_ways = [
        jp(op::JEQ_K, 0, 0, 2),
        st(op::ST, 3),
        st(op::JA, 1),
        st(op::STX, 3),
        st(op::LD_MEM, 3),
        ret(0),
    ];
    assert_eq!(check(&both_ways), Ok(()));
}

#[test]
fn each_answer_is_what_linux_does_with_it() {
    for (answer, want) in [
        (RET_ALLOW, Verdict::Allow),
        (RET_LOG, Verdict::Log),
        (RET_ERRNO | 13, Verdict::Errno(13)),
        (RET_ERRNO, Verdict::Errno(0)),
        (RET_ERRNO | 0xffff, Verdict::Errno(4095)),
        (RET_TRAP | 0xffff, Verdict::Trap(0xffff)),
        (RET_TRACE | 1, Verdict::NobodyToAsk),
        (RET_USER_NOTIF, Verdict::NobodyToAsk),
        (RET_KILL_THREAD | 5, Verdict::KillThread),
        (RET_KILL_PROCESS, Verdict::KillProcess),
        // Not an action of Linux's.
        (0x0001_0000, Verdict::KillProcess),
    ] {
        assert_eq!(alone(&[ret(answer)]).run(&a_call(0)), want, "{:#x}", answer);
    }
}

#[test]
fn the_strictest_filter_wins_whichever_came_first() {
    let order = [
        RET_KILL_PROCESS,
        RET_KILL_THREAD,
        RET_TRAP,
        RET_ERRNO,
        RET_TRACE,
        RET_LOG,
        RET_ALLOW,
    ];
    for (i, strict) in order.iter().enumerate() {
        for loose in &order[i..] {
            let want = Verdict::of(*strict);
            let call = a_call(0);
            assert_eq!(
                after(&[ret(*loose)], &alone(&[ret(*strict)])).run(&call),
                want
            );
            assert_eq!(
                after(&[ret(*strict)], &alone(&[ret(*loose)])).run(&call),
                want
            );
        }
    }
    // Two that are as strict: the newest's data.
    let two = after(&[ret(RET_ERRNO | 2)], &alone(&[ret(RET_ERRNO | 1)]));
    assert_eq!(two.run(&a_call(0)), Verdict::Errno(2));
}

/// The shape of OpenSSH's `preauth_insns` (sandbox-seccomp-filter.c), which
/// is what this is for: the architecture first, then the number.
#[test]
fn a_filter_of_opensshs_shape_lets_through_what_it_names() {
    const READ: u32 = 0;
    const OPEN: u32 = 2;
    const SOCKET: u32 = 41;
    let f = alone(&[
        st(op::LD_W_ABS, ARCH),
        jp(op::JEQ_K, ARCH_NATIVE, 1, 0),
        ret(RET_KILL_PROCESS),
        st(op::LD_W_ABS, NR),
        jp(op::JEQ_K, OPEN, 0, 1),
        ret(RET_ERRNO | 13),
        jp(op::JEQ_K, READ, 0, 1),
        ret(RET_ALLOW),
        ret(RET_KILL_PROCESS),
    ]);
    assert_eq!(f.run(&a_call(READ)), Verdict::Allow);
    assert_eq!(f.run(&a_call(OPEN)), Verdict::Errno(13));
    assert_eq!(f.run(&a_call(SOCKET)), Verdict::KillProcess);
    for arch in [ARCH_I386, ARCH_FREEBSD] {
        let foreign = Data {
            arch,
            ..a_call(READ)
        };
        assert_eq!(f.run(&foreign), Verdict::KillProcess, "{:#x}", arch);
    }
}

#[test]
fn strict_mode_is_four_calls_by_each_tables_number() {
    let call = |arch, nr| Seccomp::Strict.verdict(&Data { arch, ..a_call(nr) });
    for nr in [3, 4, 1, 119] {
        assert_eq!(call(ARCH_I386, nr), Verdict::Allow);
    }
    // `rt_sigreturn` there is not on Linux's list.
    assert_eq!(call(ARCH_I386, 173), Verdict::KillStrict);
    #[cfg(target_arch = "x86_64")]
    for nr in 0..400 {
        let want = if [0, 1, 15, 60].contains(&nr) {
            Verdict::Allow
        } else {
            Verdict::KillStrict
        };
        assert_eq!(call(ARCH_NATIVE, nr), want, "{}", nr);
    }
    assert_eq!(call(ARCH_FREEBSD, 1), Verdict::KillStrict);
}

#[test]
fn a_chain_is_as_long_as_linuxs_and_comes_apart_without_recursing() {
    let one = [ret(RET_ALLOW)];
    let mut chain = alone(&one);
    let refused = loop {
        match Filter::new(one.to_vec(), Some(chain.clone()), Charge::none()) {
            Ok(f) => chain = f,
            Err(e) => break e,
        }
    };
    assert_eq!(refused, LxError::ENOMEM);
    // n one-instruction filters cost n + 4(n - 1).
    assert_eq!(chain.count, (MAX_INSNS_PER_PATH + INSNS_PER_FILTER) / 5);
    // On the stack a kernel thread has, not a test's.
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || drop(chain))
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn a_tail_outlives_the_heads_that_shared_it() {
    let shared = alone(&[ret(RET_ERRNO | 1)]);
    drop(after(&[ret(RET_ALLOW)], &shared));
    assert_eq!(shared.run(&a_call(0)), Verdict::Errno(1));
}

#[test]
fn a_mode_is_never_left_for_a_looser_one() {
    let older = alone(&[ret(RET_ALLOW)]);
    let newer = Seccomp::Filter(after(&[ret(RET_ALLOW)], &older));
    let older = Seccomp::Filter(older);
    let unrelated = Seccomp::Filter(alone(&[ret(RET_ALLOW)]));

    assert!(Seccomp::Disabled.may_enter_strict());
    assert!(!older.may_enter_strict());
    assert!(Seccomp::Strict.filter_to_extend().is_err());

    assert!(Seccomp::Disabled.may_be_replaced_by(&newer));
    assert!(older.may_be_replaced_by(&newer));
    assert!(older.may_be_replaced_by(&older));
    assert!(!newer.may_be_replaced_by(&older), "it would lose a filter");
    assert!(!unrelated.may_be_replaced_by(&newer));
    assert!(!older.may_be_replaced_by(&Seccomp::Disabled));
    assert!(!Seccomp::Strict.may_be_replaced_by(&newer));
}
