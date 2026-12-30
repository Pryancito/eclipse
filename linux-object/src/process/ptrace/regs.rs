//! The registers as `ptrace(2)` hands them out: x86_64's
//! `struct user_regs_struct` (`PTRACE_GETREGS`, `NT_PRSTATUS`) and the
//! offsets of `struct user` (`PTRACE_PEEKUSER`).

/// The 27 words of `struct user_regs_struct`, in its order.
pub const NREGS: usize = 27;

/// `sizeof(struct user_regs_struct)`.
pub const REGS_SIZE: usize = NREGS * 8;

/// `offsetof(struct user, u_debugreg)` on x86_64.
pub const DEBUGREG_OFFSET: usize = 848;

/// `sizeof(struct user)` on x86_64.
pub const USER_SIZE: usize = 912;

/// `sizeof(struct user_fpregs_struct)`: the FXSAVE image.
pub const FPREGS_SIZE: usize = 512;

/// Index of each register in `struct user_regs_struct`.
pub mod idx {
    pub const R15: usize = 0;
    pub const R14: usize = 1;
    pub const R13: usize = 2;
    pub const R12: usize = 3;
    pub const RBP: usize = 4;
    pub const RBX: usize = 5;
    pub const R11: usize = 6;
    pub const R10: usize = 7;
    pub const R9: usize = 8;
    pub const R8: usize = 9;
    pub const RAX: usize = 10;
    pub const RCX: usize = 11;
    pub const RDX: usize = 12;
    pub const RSI: usize = 13;
    pub const RDI: usize = 14;
    pub const ORIG_RAX: usize = 15;
    pub const RIP: usize = 16;
    pub const CS: usize = 17;
    pub const EFLAGS: usize = 18;
    pub const RSP: usize = 19;
    pub const SS: usize = 20;
    pub const FS_BASE: usize = 21;
    pub const GS_BASE: usize = 22;
    pub const DS: usize = 23;
    pub const ES: usize = 24;
    pub const FS: usize = 25;
    pub const GS: usize = 26;
}

/// `__USER_CS` and `__USER_DS` of x86_64 Linux.
pub const USER_CS: u64 = 0x33;
pub const USER_DS: u64 = 0x2b;

/// The flags a tracer may change (`FLAG_MASK` of `arch/x86/kernel/ptrace.c`):
/// the arithmetic ones, TF, DF, OF, NT, RF and AC. IF and IOPL stay.
pub const FLAG_MASK: u64 =
    0x1 | 0x4 | 0x10 | 0x40 | 0x80 | 0x100 | 0x400 | 0x800 | 0x4000 | 0x10000 | 0x40000;

/// The highest user address plus one (`TASK_SIZE_MAX`): a base at or above
/// it is `EIO`.
pub const TASK_SIZE_MAX: u64 = (1 << 47) - 4096;

/// The general registers as one flat array, x86_64's order; `orig_rax` is
/// the system call the thread is in (-1 outside one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserRegs(pub [u64; NREGS]);

impl UserRegs {
    pub fn as_bytes(&self) -> [u8; REGS_SIZE] {
        let mut out = [0u8; REGS_SIZE];
        for (i, w) in self.0.iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < REGS_SIZE {
            return None;
        }
        let mut r = [0u64; NREGS];
        for (i, w) in r.iter_mut().enumerate() {
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[i * 8..i * 8 + 8]);
            *w = u64::from_le_bytes(a);
        }
        Some(UserRegs(r))
    }
}

/// The thread's general registers, in the order this module needs them
/// (the 20 words of the kernel's own frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Frame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub rsp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
    pub fsbase: u64,
    pub gsbase: u64,
}

/// `PTRACE_GETREGS`: the frame and `orig_rax` as `user_regs_struct`.
pub fn to_user(f: &Frame, orig_rax: i64) -> UserRegs {
    use idx::*;
    let mut r = [0u64; NREGS];
    r[R15] = f.r15;
    r[R14] = f.r14;
    r[R13] = f.r13;
    r[R12] = f.r12;
    r[RBP] = f.rbp;
    r[RBX] = f.rbx;
    r[R11] = f.r11;
    r[R10] = f.r10;
    r[R9] = f.r9;
    r[R8] = f.r8;
    r[RAX] = f.rax;
    r[RCX] = f.rcx;
    r[RDX] = f.rdx;
    r[RSI] = f.rsi;
    r[RDI] = f.rdi;
    r[ORIG_RAX] = orig_rax as u64;
    r[RIP] = f.rip;
    r[CS] = USER_CS;
    r[EFLAGS] = f.rflags;
    r[RSP] = f.rsp;
    r[SS] = USER_DS;
    r[FS_BASE] = f.fsbase;
    r[GS_BASE] = f.gsbase;
    UserRegs(r)
}

/// `PTRACE_SETREGS`: `u` into the frame, as `putreg()` checks it: the
/// segment selectors must be the user ones (or zero for the data ones),
/// the bases user addresses, and only [`FLAG_MASK`] of the flags change.
/// Returns the new `orig_rax`, or `None` (`EIO`) for a value Linux refuses.
pub fn from_user(f: &mut Frame, u: &UserRegs) -> Option<i64> {
    use idx::*;
    let r = &u.0;
    if r[CS] != USER_CS || r[SS] != USER_DS {
        return None;
    }
    if [DS, ES, FS, GS]
        .iter()
        .any(|&i| r[i] != 0 && r[i] != USER_DS)
    {
        return None;
    }
    if r[FS_BASE] >= TASK_SIZE_MAX || r[GS_BASE] >= TASK_SIZE_MAX {
        return None;
    }
    let mut n = *f;
    n.r15 = r[R15];
    n.r14 = r[R14];
    n.r13 = r[R13];
    n.r12 = r[R12];
    n.rbp = r[RBP];
    n.rbx = r[RBX];
    n.r11 = r[R11];
    n.r10 = r[R10];
    n.r9 = r[R9];
    n.r8 = r[R8];
    n.rax = r[RAX];
    n.rcx = r[RCX];
    n.rdx = r[RDX];
    n.rsi = r[RSI];
    n.rdi = r[RDI];
    n.rip = r[RIP];
    n.rflags = (f.rflags & !FLAG_MASK) | (r[EFLAGS] & FLAG_MASK);
    n.rsp = r[RSP];
    n.fsbase = r[FS_BASE];
    n.gsbase = r[GS_BASE];
    *f = n;
    Some(r[ORIG_RAX] as i64)
}

/// What a `PTRACE_PEEKUSER` / `PTRACE_POKEUSER` at `offset` reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserSlot {
    /// One of the general registers ([`idx`]).
    Reg(usize),
    /// `u_debugreg[n]`.
    DebugReg(usize),
    /// Another word of `struct user`: reads as zero, a write is ignored.
    Other,
}

/// The word of `struct user` at `offset`; `None` (`EIO`) when it is not a
/// whole word inside it.
pub fn user_slot(offset: u64) -> Option<UserSlot> {
    if !offset.is_multiple_of(8) || offset >= USER_SIZE as u64 {
        return None;
    }
    let off = offset as usize;
    Some(if off < REGS_SIZE {
        UserSlot::Reg(off / 8)
    } else if (DEBUGREG_OFFSET..DEBUGREG_OFFSET + 64).contains(&off) {
        UserSlot::DebugReg((off - DEBUGREG_OFFSET) / 8)
    } else {
        UserSlot::Other
    })
}
