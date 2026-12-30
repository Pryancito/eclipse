//! The instruction analyser on encodings taken from `objdump -d` of real
//! code: their lengths, and how a probe on each goes on.

use super::insn::*;
use core::convert::TryInto;

fn ok(b: &[u8]) -> Insn {
    analyze(b).unwrap_or_else(|e| panic!("{:02x?}: {:?}", b, e))
}

fn len(b: &[u8]) -> usize {
    ok(b).len
}

#[test]
fn the_nops_and_endbr_are_skipped() {
    assert_eq!(ok(&[0x90]).plan, Plan::Skip);
    assert_eq!(
        ok(&[0x0f, 0x1f, 0x44, 0x00, 0x00]),
        Insn {
            len: 5,
            plan: Plan::Skip
        }
    );
    assert_eq!(ok(&[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00]).len, 6);
    assert_eq!(
        ok(&[0x66, 0x2e, 0x0f, 0x1f, 0x84, 0, 0, 0, 0, 0]),
        Insn {
            len: 10,
            plan: Plan::Skip
        }
    );
    assert_eq!(
        ok(&[0xf3, 0x0f, 0x1e, 0xfa]),
        Insn {
            len: 4,
            plan: Plan::Skip
        }
    );
    // `xchg r8, rax` is no nop.
    assert!(matches!(ok(&[0x49, 0x90]).plan, Plan::Xol { .. }));
}

#[test]
fn relative_branches_are_emulated_with_their_displacement() {
    assert_eq!(
        ok(&[0xe8, 0x10, 0, 0, 0]),
        Insn {
            len: 5,
            plan: Plan::Call(0x10)
        }
    );
    assert_eq!(ok(&[0xe9, 0xfb, 0xff, 0xff, 0xff]).plan, Plan::Jmp(-5));
    assert_eq!(
        ok(&[0xeb, 0xfe]),
        Insn {
            len: 2,
            plan: Plan::Jmp(-2)
        }
    );
    assert_eq!(ok(&[0x74, 0x05]).plan, Plan::Jcc(4, 5));
    assert_eq!(
        ok(&[0x0f, 0x85, 0x00, 0x01, 0, 0]),
        Insn {
            len: 6,
            plan: Plan::Jcc(5, 0x100)
        }
    );
    // `bnd jmp` and a branch hint are fine; a 16-bit branch is not.
    assert_eq!(ok(&[0xf2, 0xe9, 0, 0, 0, 0]).len, 6);
    assert_eq!(analyze(&[0x66, 0xe9, 0, 0]), Err(Refusal::Unsupported));
}

#[test]
fn the_rest_runs_out_of_line_with_its_length() {
    // mov eax, 1 ; ret ; push rbp ; mov rbp, rsp ; sub rsp, 0x20
    assert_eq!(len(&[0xb8, 1, 0, 0, 0]), 5);
    assert_eq!(len(&[0xc3]), 1);
    assert_eq!(len(&[0x55]), 1);
    assert_eq!(len(&[0x48, 0x89, 0xe5]), 3);
    assert_eq!(len(&[0x48, 0x83, 0xec, 0x20]), 4);
    // movabs rax, imm64 ; mov dword [rbp-4], 7 ; test byte [rdi], 1
    assert_eq!(len(&[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8]), 10);
    assert_eq!(len(&[0xc7, 0x45, 0xfc, 7, 0, 0, 0]), 7);
    assert_eq!(len(&[0xf6, 0x07, 0x01]), 3);
    // mov rax, [rsp+rbx*8+0x12345678] ; call [rax] ; jmp rax
    assert_eq!(len(&[0x48, 0x8b, 0x84, 0xdc, 0x78, 0x56, 0x34, 0x12]), 8);
    assert_eq!(ok(&[0xff, 0x10]).plan, Plan::Xol { rip_disp: None });
    assert_eq!(len(&[0xff, 0xe0]), 2);
    // syscall ; cpuid ; movzx eax, byte [rdi] ; imul eax, ecx, 0x10
    assert_eq!(len(&[0x0f, 0x05]), 2);
    assert_eq!(len(&[0x0f, 0xa2]), 2);
    assert_eq!(len(&[0x0f, 0xb6, 0x07]), 3);
    assert_eq!(len(&[0x6b, 0xc1, 0x10]), 3);
    // pshufd xmm0, xmm1, 0x1b ; pshufb xmm0, [rdi] ; palignr xmm0, xmm1, 4
    assert_eq!(len(&[0x66, 0x0f, 0x70, 0xc1, 0x1b]), 5);
    assert_eq!(len(&[0x66, 0x0f, 0x38, 0x00, 0x07]), 5);
    assert_eq!(len(&[0x66, 0x0f, 0x3a, 0x0f, 0xc1, 0x04]), 6);
    // vmovdqu ymm0, [rsi] ; vpcmpeqb ymm1, ymm0, [rdi+0x20] ; vzeroupper
    assert_eq!(len(&[0xc5, 0xfe, 0x6f, 0x06]), 4);
    assert_eq!(len(&[0xc5, 0xfd, 0x74, 0x4f, 0x20]), 5);
    assert_eq!(len(&[0xc5, 0xf8, 0x77]), 3);
    // vpermq ymm0, ymm1, 0x4e (VEX.0F3A, imm8)
    assert_eq!(len(&[0xc4, 0xe3, 0xfd, 0x00, 0xc1, 0x4e]), 6);
    // vmovdqu64 zmm0, [rsi+0x40] (EVEX, compressed disp8)
    assert_eq!(len(&[0x62, 0xf1, 0xfe, 0x48, 0x6f, 0x46, 0x01]), 7);
}

#[test]
fn a_rip_relative_operand_says_where_its_displacement_is() {
    // lea rax, [rip+0x1000]
    assert_eq!(
        ok(&[0x48, 0x8d, 0x05, 0x00, 0x10, 0, 0]),
        Insn {
            len: 7,
            plan: Plan::Xol { rip_disp: Some(3) }
        }
    );
    // cmp dword [rip+0x10], 5: the disp comes before the immediate.
    assert_eq!(
        ok(&[0x83, 0x3d, 0x10, 0, 0, 0, 5]),
        Insn {
            len: 7,
            plan: Plan::Xol { rip_disp: Some(2) }
        }
    );
    // movaps xmm0, [rip+0x20]
    assert_eq!(
        ok(&[0x0f, 0x28, 0x05, 0x20, 0, 0, 0]).plan,
        Plan::Xol { rip_disp: Some(3) }
    );
    // A SIB with no base is no RIP-relative operand: mov eax, [0x1000+rcx*4]
    assert_eq!(
        ok(&[0x8b, 0x04, 0x8d, 0, 0x10, 0, 0]).plan,
        Plan::Xol { rip_disp: None }
    );
}

#[test]
fn what_cannot_carry_a_probe_is_refused() {
    for b in [
        &[0xcc][..],
        &[0xcd, 0x80],
        &[0xf1],
        &[0xf4],
        &[0xcf],
        &[0xe2, 0xfe],
        &[0xe3, 0x00],
        &[0xec],
        &[0xfa],
        &[0x0f, 0x0b],
        &[0x0f, 0x01, 0xd0],
        &[0x0f, 0x30],
        &[0xff, 0x18],
        &[0xff, 0x28],
    ] {
        assert_eq!(analyze(b), Err(Refusal::Unsupported), "{:02x?}", b);
    }
    for b in [
        &[0x06][..],
        &[0x60],
        &[0x9a, 0, 0, 0, 0, 0, 0],
        &[0xd6],
        &[0x0f, 0x04],
    ] {
        assert_eq!(analyze(b), Err(Refusal::Invalid), "{:02x?}", b);
    }
    assert_eq!(analyze(&[0x48, 0x8b]), Err(Refusal::Short));
    assert_eq!(analyze(&[0xe8, 1, 2]), Err(Refusal::Short));
    assert_eq!(analyze(&[]), Err(Refusal::Short));
}

#[test]
fn every_condition_reads_the_flags_as_the_cpu_does() {
    const CF: u64 = 1;
    const ZF: u64 = 1 << 6;
    const SF: u64 = 1 << 7;
    const OF: u64 = 1 << 11;
    assert!(condition(0x4, ZF) && !condition(0x4, 0));
    assert!(condition(0x5, 0) && !condition(0x5, ZF));
    assert!(condition(0x2, CF) && condition(0x3, 0));
    assert!(condition(0x6, ZF) && condition(0x7, 0) && !condition(0x7, CF));
    assert!(condition(0xc, SF) && !condition(0xc, SF | OF));
    assert!(condition(0xd, SF | OF));
    assert!(condition(0xe, ZF) && condition(0xf, 0) && !condition(0xf, SF));
    assert!(condition(0x0, OF) && condition(0x1, 0));
}

#[test]
fn a_slot_holds_the_copy_and_the_jump_back() {
    let code = [0x48, 0x89, 0xe5];
    let insn = ok(&code);
    let s = slot_bytes(&code, insn, 0x40_1000, 0x7000_0020).unwrap();
    assert_eq!(&s[..3], &code);
    assert_eq!(&s[3..9], &[0xff, 0x25, 0, 0, 0, 0]);
    assert_eq!(u64::from_le_bytes(s[9..17].try_into().unwrap()), 0x40_1003);
}

#[test]
fn a_moved_rip_relative_operand_still_names_the_same_byte() {
    // lea rax, [rip+0x1000] at 0x40_0000 names 0x40_1007.
    let code = [0x48, 0x8d, 0x05, 0x00, 0x10, 0, 0];
    let insn = ok(&code);
    let slot = 0x40_0000 + 0x7000_0000;
    let s = slot_bytes(&code, insn, 0x40_0000, slot).unwrap();
    let disp = i32::from_le_bytes(s[3..7].try_into().unwrap()) as i64;
    assert_eq!(slot as i64 + 7 + disp, 0x40_1007);
    // Too far for 32 bits.
    assert!(slot_bytes(&code, insn, 0x40_0000, 0x40_0000 + 0x9000_0000).is_none());
}
