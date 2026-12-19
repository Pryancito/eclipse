//! The bare-metal backend of [`crate::uaccess`]: leaf functions in assembly
//! whose user-memory instructions are registered in `__ex_table`.
//!
//! Every function returns a `u64`: the 32-bit word it read (zero-extended on
//! x86_64 and aarch64, sign-extended on riscv64), or
//! [`FAULT_WORD`](crate::uaccess::FAULT_WORD) from its fixup. `copy_bytes`
//! returns the number of bytes it did not copy. Each primitive exists twice,
//! once per [`ExKind`](crate::uaccess::ExKind): the code is identical, only
//! the table records differ (`_nf` = `NoFault`, kind 1).
//!
//! Supervisor access to user pages: this kernel enables neither SMAP
//! (x86_64, CR4.SMAP is never set) nor PAN (aarch64), and runs with
//! `sstatus.SUM` set (riscv64, see `context.rs`), which is how every plain
//! user-pointer dereference in the kernel already works. The primitives do the
//! same plain accesses -- no `stac`/`clac`, `LDTR`, or SUM toggling.

macro_rules! uaccess_fns {
    // $sfx: symbol suffix; $kind: the `ExKind` number in the records.
    ($asm:ident, $sfx:literal, $kind:literal) => {
        $asm!($sfx, $kind);
    };
}

#[cfg(target_arch = "x86_64")]
#[rustfmt::skip]
macro_rules! arch_asm {
    ($sfx:literal, $kind:literal) => {
        core::arch::global_asm!(concat!(
            "
    .pushsection .text.uaccess, \"ax\"

    .p2align 4
    .globl __eclipse_uaccess_read_u32", $sfx, "
    .hidden __eclipse_uaccess_read_u32", $sfx, "
__eclipse_uaccess_read_u32", $sfx, ":
.Lrd", $sfx, ":
    mov eax, dword ptr [rdi]
    ret
.Lrd_fix", $sfx, ":
    movabs rax, 0x100000000
    ret

    .p2align 4
    .globl __eclipse_uaccess_write_u32", $sfx, "
    .hidden __eclipse_uaccess_write_u32", $sfx, "
__eclipse_uaccess_write_u32", $sfx, ":
.Lwr", $sfx, ":
    xchg dword ptr [rdi], esi
    xor eax, eax
    ret
.Lwr_fix", $sfx, ":
    movabs rax, 0x100000000
    ret

    .p2align 4
    .globl __eclipse_uaccess_cmpxchg_u32", $sfx, "
    .hidden __eclipse_uaccess_cmpxchg_u32", $sfx, "
__eclipse_uaccess_cmpxchg_u32", $sfx, ":
    mov eax, esi
.Lcx", $sfx, ":
    lock cmpxchg dword ptr [rdi], edx
    ret
.Lcx_fix", $sfx, ":
    movabs rax, 0x100000000
    ret

    .p2align 4
    .globl __eclipse_uaccess_fetch_add_u32", $sfx, "
    .hidden __eclipse_uaccess_fetch_add_u32", $sfx, "
__eclipse_uaccess_fetch_add_u32", $sfx, ":
    mov eax, esi
.Lfa", $sfx, ":
    lock xadd dword ptr [rdi], eax
    ret
.Lfa_fix", $sfx, ":
    movabs rax, 0x100000000
    ret

    .popsection

    .pushsection __ex_table, \"a\"
    .balign 8
    .quad .Lrd", $sfx, ", .Lrd_fix", $sfx, ", ", $kind, "
    .quad .Lwr", $sfx, ", .Lwr_fix", $sfx, ", ", $kind, "
    .quad .Lcx", $sfx, ", .Lcx_fix", $sfx, ", ", $kind, "
    .quad .Lfa", $sfx, ", .Lfa_fix", $sfx, ", ", $kind, "
    .popsection
"
        ));
    };
}

#[cfg(target_arch = "aarch64")]
#[rustfmt::skip]
macro_rules! arch_asm {
    ($sfx:literal, $kind:literal) => {
        core::arch::global_asm!(concat!(
            "
    .pushsection .text.uaccess, \"ax\"

    .p2align 4
    .globl __eclipse_uaccess_read_u32", $sfx, "
    .hidden __eclipse_uaccess_read_u32", $sfx, "
__eclipse_uaccess_read_u32", $sfx, ":
.Lrd", $sfx, ":
    ldar w0, [x0]
    ret
.Lrd_fix", $sfx, ":
    movz x0, #1, lsl #32
    ret

    .p2align 4
    .globl __eclipse_uaccess_write_u32", $sfx, "
    .hidden __eclipse_uaccess_write_u32", $sfx, "
__eclipse_uaccess_write_u32", $sfx, ":
.Lwr", $sfx, ":
    stlr w1, [x0]
    mov x0, xzr
    ret
.Lwr_fix", $sfx, ":
    movz x0, #1, lsl #32
    ret

    .p2align 4
    .globl __eclipse_uaccess_cmpxchg_u32", $sfx, "
    .hidden __eclipse_uaccess_cmpxchg_u32", $sfx, "
__eclipse_uaccess_cmpxchg_u32", $sfx, ":
.Lcx", $sfx, ":
    ldaxr w3, [x0]
    cmp w3, w1
    b.ne .Lcx_done", $sfx, "
.Lcx_st", $sfx, ":
    stlxr w4, w2, [x0]
    cbnz w4, .Lcx", $sfx, "
.Lcx_done", $sfx, ":
    mov w0, w3
    ret
.Lcx_fix", $sfx, ":
    movz x0, #1, lsl #32
    ret

    .p2align 4
    .globl __eclipse_uaccess_fetch_add_u32", $sfx, "
    .hidden __eclipse_uaccess_fetch_add_u32", $sfx, "
__eclipse_uaccess_fetch_add_u32", $sfx, ":
.Lfa", $sfx, ":
    ldaxr w3, [x0]
    add w4, w3, w1
.Lfa_st", $sfx, ":
    stlxr w5, w4, [x0]
    cbnz w5, .Lfa", $sfx, "
    mov w0, w3
    ret
.Lfa_fix", $sfx, ":
    movz x0, #1, lsl #32
    ret

    .popsection

    .pushsection __ex_table, \"a\"
    .balign 8
    .quad .Lrd", $sfx, ", .Lrd_fix", $sfx, ", ", $kind, "
    .quad .Lwr", $sfx, ", .Lwr_fix", $sfx, ", ", $kind, "
    .quad .Lcx", $sfx, ", .Lcx_fix", $sfx, ", ", $kind, "
    .quad .Lcx_st", $sfx, ", .Lcx_fix", $sfx, ", ", $kind, "
    .quad .Lfa", $sfx, ", .Lfa_fix", $sfx, ", ", $kind, "
    .quad .Lfa_st", $sfx, ", .Lfa_fix", $sfx, ", ", $kind, "
    .popsection
"
        ));
    };
}

#[cfg(target_arch = "riscv64")]
#[rustfmt::skip]
macro_rules! arch_asm {
    ($sfx:literal, $kind:literal) => {
        core::arch::global_asm!(concat!(
            "
    .pushsection .text.uaccess, \"ax\"

    .p2align 2
    .globl __eclipse_uaccess_read_u32", $sfx, "
    .hidden __eclipse_uaccess_read_u32", $sfx, "
__eclipse_uaccess_read_u32", $sfx, ":
    fence rw, rw
.Lrd", $sfx, ":
    lw a0, 0(a0)
    fence r, rw
    ret
.Lrd_fix", $sfx, ":
    li a0, 1
    slli a0, a0, 32
    ret

    .p2align 2
    .globl __eclipse_uaccess_write_u32", $sfx, "
    .hidden __eclipse_uaccess_write_u32", $sfx, "
__eclipse_uaccess_write_u32", $sfx, ":
.Lwr", $sfx, ":
    amoswap.w.aqrl zero, a1, (a0)
    li a0, 0
    ret
.Lwr_fix", $sfx, ":
    li a0, 1
    slli a0, a0, 32
    ret

    .p2align 2
    .globl __eclipse_uaccess_cmpxchg_u32", $sfx, "
    .hidden __eclipse_uaccess_cmpxchg_u32", $sfx, "
__eclipse_uaccess_cmpxchg_u32", $sfx, ":
    addiw a1, a1, 0
.Lcx", $sfx, ":
    lr.w.aqrl t0, (a0)
    bne t0, a1, .Lcx_done", $sfx, "
.Lcx_st", $sfx, ":
    sc.w.rl t1, a2, (a0)
    bnez t1, .Lcx", $sfx, "
.Lcx_done", $sfx, ":
    mv a0, t0
    ret
.Lcx_fix", $sfx, ":
    li a0, 1
    slli a0, a0, 32
    ret

    .p2align 2
    .globl __eclipse_uaccess_fetch_add_u32", $sfx, "
    .hidden __eclipse_uaccess_fetch_add_u32", $sfx, "
__eclipse_uaccess_fetch_add_u32", $sfx, ":
.Lfa", $sfx, ":
    amoadd.w.aqrl a0, a1, (a0)
    ret
.Lfa_fix", $sfx, ":
    li a0, 1
    slli a0, a0, 32
    ret

    .popsection

    .pushsection __ex_table, \"a\"
    .balign 8
    .quad .Lrd", $sfx, ", .Lrd_fix", $sfx, ", ", $kind, "
    .quad .Lwr", $sfx, ", .Lwr_fix", $sfx, ", ", $kind, "
    .quad .Lcx", $sfx, ", .Lcx_fix", $sfx, ", ", $kind, "
    .quad .Lcx_st", $sfx, ", .Lcx_fix", $sfx, ", ", $kind, "
    .quad .Lfa", $sfx, ", .Lfa_fix", $sfx, ", ", $kind, "
    .popsection
"
        ));
    };
}

uaccess_fns!(arch_asm, "", 0);
uaccess_fns!(arch_asm, "_nf", 1);

// The byte copy: resolving kind only. Returns the bytes left uncopied, which
// is also what its fixup returns -- the count register says how far it got.
//
// Every `UserPtr` read and write goes through it (MK-04), so it moves 8-byte
// words while it can. On x86_64 that is `rep movsq` and then `rep movsb` for
// the tail, the shape of `compiler_builtins`' `memcpy` that the plain copies
// used: a bare `rep movsb` measured +45 % on a 4 KiB `read` of `/dev/zero`
// under QEMU icount (it counts one step per byte) and +168 % at 64 KiB. A
// fault in the word part leaves `rcx` words and the tail in `rdx` uncopied,
// which is what its fixup answers. On aarch64 and riscv64 it moves 8-byte
// words while it can (both ends 8-aligned, which a
// `Vec` and most user buffers are) and bytes only for the tail: a byte loop
// for a 64 KiB `write()` staging chunk was 64 Ki iterations. A word that
// faults has not been counted off yet, so the count stays exact enough: the
// bytes before it were copied, the ones from it on were not.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    "
    .pushsection .text.uaccess, \"ax\"
    .p2align 4
    .globl __eclipse_uaccess_copy_bytes
    .hidden __eclipse_uaccess_copy_bytes
__eclipse_uaccess_copy_bytes:
    mov rcx, rdx
    shr rcx, 3
    and edx, 7
.Lcpq:
    rep movsq
    mov rcx, rdx
.Lcp:
    rep movsb
    xor eax, eax
    ret
.Lcpq_fix:
    lea rax, [rdx + rcx * 8]
    ret
.Lcp_fix:
    mov rax, rcx
    ret
    .popsection
    .pushsection __ex_table, \"a\"
    .balign 8
    .quad .Lcpq, .Lcpq_fix, 0
    .quad .Lcp, .Lcp_fix, 0
    .popsection
"
);

#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    "
    .pushsection .text.uaccess, \"ax\"
    .p2align 4
    .globl __eclipse_uaccess_copy_bytes
    .hidden __eclipse_uaccess_copy_bytes
__eclipse_uaccess_copy_bytes:
    cbz x2, .Lcp_done
    orr x3, x0, x1
    tst x3, #7
    b.ne .Lcp_ld
.Lcp_w:
    cmp x2, #8
    b.lo .Lcp_tail
.Lcp_wld:
    ldr x3, [x1], #8
.Lcp_wst:
    str x3, [x0], #8
    sub x2, x2, #8
    b .Lcp_w
.Lcp_tail:
    cbz x2, .Lcp_done
.Lcp_ld:
    ldrb w3, [x1], #1
.Lcp_st:
    strb w3, [x0], #1
    subs x2, x2, #1
    b.ne .Lcp_ld
.Lcp_done:
    mov x0, x2
    ret
.Lcp_fix:
    mov x0, x2
    ret
    .popsection
    .pushsection __ex_table, \"a\"
    .balign 8
    .quad .Lcp_wld, .Lcp_fix, 0
    .quad .Lcp_wst, .Lcp_fix, 0
    .quad .Lcp_ld, .Lcp_fix, 0
    .quad .Lcp_st, .Lcp_fix, 0
    .popsection
"
);

#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    "
    .pushsection .text.uaccess, \"ax\"
    .p2align 2
    .globl __eclipse_uaccess_copy_bytes
    .hidden __eclipse_uaccess_copy_bytes
__eclipse_uaccess_copy_bytes:
    beqz a2, .Lcp_done
    or t1, a0, a1
    andi t1, t1, 7
    bnez t1, .Lcp_ld
.Lcp_w:
    li t1, 8
    bltu a2, t1, .Lcp_tail
.Lcp_wld:
    ld t0, 0(a1)
.Lcp_wst:
    sd t0, 0(a0)
    addi a0, a0, 8
    addi a1, a1, 8
    addi a2, a2, -8
    j .Lcp_w
.Lcp_tail:
    beqz a2, .Lcp_done
.Lcp_ld:
    lb t0, 0(a1)
.Lcp_st:
    sb t0, 0(a0)
    addi a0, a0, 1
    addi a1, a1, 1
    addi a2, a2, -1
    bnez a2, .Lcp_ld
.Lcp_done:
    mv a0, a2
    ret
.Lcp_fix:
    mv a0, a2
    ret
    .popsection
    .pushsection __ex_table, \"a\"
    .balign 8
    .quad .Lcp_wld, .Lcp_fix, 0
    .quad .Lcp_wst, .Lcp_fix, 0
    .quad .Lcp_ld, .Lcp_fix, 0
    .quad .Lcp_st, .Lcp_fix, 0
    .popsection
"
);

unsafe extern "C" {
    fn __eclipse_uaccess_read_u32(addr: usize) -> u64;
    fn __eclipse_uaccess_read_u32_nf(addr: usize) -> u64;
    fn __eclipse_uaccess_write_u32(addr: usize, val: u32) -> u64;
    fn __eclipse_uaccess_write_u32_nf(addr: usize, val: u32) -> u64;
    fn __eclipse_uaccess_cmpxchg_u32(addr: usize, old: u32, new: u32) -> u64;
    fn __eclipse_uaccess_cmpxchg_u32_nf(addr: usize, old: u32, new: u32) -> u64;
    fn __eclipse_uaccess_fetch_add_u32(addr: usize, val: u32) -> u64;
    fn __eclipse_uaccess_fetch_add_u32_nf(addr: usize, val: u32) -> u64;
    fn __eclipse_uaccess_copy_bytes(dst: usize, src: usize, len: usize) -> usize;
}

// SAFETY (all below): the callers in `uaccess` pass a 4-byte-aligned word
// that is a user address or mapped kernel memory; a fault on the user access
// is caught by the table and comes back as `FAULT_WORD`.

#[inline(always)]
pub(crate) unsafe fn read_u32<const NOFAULT: u8>(addr: usize) -> u64 {
    unsafe {
        if NOFAULT == 1 {
            __eclipse_uaccess_read_u32_nf(addr)
        } else {
            __eclipse_uaccess_read_u32(addr)
        }
    }
}

#[inline(always)]
pub(crate) unsafe fn write_u32<const NOFAULT: u8>(addr: usize, val: u32) -> u64 {
    unsafe {
        if NOFAULT == 1 {
            __eclipse_uaccess_write_u32_nf(addr, val)
        } else {
            __eclipse_uaccess_write_u32(addr, val)
        }
    }
}

#[inline(always)]
pub(crate) unsafe fn cmpxchg_u32<const NOFAULT: u8>(addr: usize, old: u32, new: u32) -> u64 {
    unsafe {
        if NOFAULT == 1 {
            __eclipse_uaccess_cmpxchg_u32_nf(addr, old, new)
        } else {
            __eclipse_uaccess_cmpxchg_u32(addr, old, new)
        }
    }
}

#[inline(always)]
pub(crate) unsafe fn fetch_add_u32<const NOFAULT: u8>(addr: usize, val: u32) -> u64 {
    unsafe {
        if NOFAULT == 1 {
            __eclipse_uaccess_fetch_add_u32_nf(addr, val)
        } else {
            __eclipse_uaccess_fetch_add_u32(addr, val)
        }
    }
}

#[inline(always)]
pub(crate) unsafe fn copy_bytes(dst: usize, src: usize, len: usize) -> usize {
    unsafe { __eclipse_uaccess_copy_bytes(dst, src, len) }
}
