//! `IORING_REGISTER_BPF_FILTER` (`io_uring/bpf_filter.c`): classic-BPF
//! programs, per opcode, that each request of that opcode has to pass
//! (answer non-zero) or fail with `-EACCES`. A ring's own, or with no ring
//! (`fd` -1) the task's, which every ring it creates from then on starts
//! with and its children inherit. Filters only ever add up: a later one is
//! run first, and all of them must allow.
//!
//! The program reads `struct io_uring_bpf_ctx`: the request's `user_data`,
//! opcode and flags, and for `SOCKET`, `OPENAT`/`OPENAT2` and `CONNECT`
//! what it is about to create, open or connect to.

use super::*;
use core::convert::TryInto;
use linux_object::fs::io_uring::OpFilter;
use linux_object::seccomp::{check_ctx, run_ctx, Insn, MAX_INSNS};

/// `IO_URING_BPF_CMD_FILTER`.
const IO_URING_BPF_CMD_FILTER: u16 = 1;
/// Close every opcode that has no filter yet.
const IO_URING_BPF_FILTER_DENY_REST: u32 = 1;
/// A `pdu_size` that differs from the kernel's is an error.
const IO_URING_BPF_FILTER_SZ_STRICT: u32 = 2;
/// `IORING_OP_LAST`.
const OP_LAST: usize = 66;
/// `sizeof(struct io_uring_bpf_ctx)`.
const CTX_LEN: u32 = 40;
/// `sizeof(struct io_uring_bpf)`: the header and `struct
/// io_uring_bpf_filter`.
const BPF_LEN: usize = 8 + 64;

/// `io_issue_def.filter_pdu_size`: how much of the context's union an
/// opcode fills in.
fn pdu_size(opcode: usize) -> u8 {
    match opcode as u8 {
        op::SOCKET => 12,
        op::OPENAT | op::OPENAT2 | op::CONNECT => 24,
        _ => 0,
    }
}

/// One filter, read and checked (`io_bpf_filter_import` and
/// `bpf_prog_create_from_user`): its opcode, flags and program.
pub(super) struct NewFilter {
    opcode: usize,
    flags: u32,
    prog: Arc<[Insn]>,
}

/// Read a `struct io_uring_bpf` at `arg`, writing the kernel's
/// `pdu_size` for the opcode back into it.
pub(super) fn import_filter(arg: usize) -> LxResult<NewFilter> {
    let mut b: [u8; BPF_LEN] = UserInPtr::<[u8; BPF_LEN]>::from(arg).read()?;
    let u16_at = |b: &[u8], at: usize| u16::from_ne_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_ne_bytes(b[at..at + 4].try_into().unwrap());
    if u16_at(&b, 0) != IO_URING_BPF_CMD_FILTER || u16_at(&b, 2) != 0 || u32_at(&b, 4) != 0 {
        return Err(LxError::EINVAL);
    }
    // `struct io_uring_bpf_filter` at 8: opcode, flags, filter_len,
    // pdu_size, resv[3], filter_ptr, resv2[5].
    let f = 8;
    let opcode = u32_at(&b, f) as usize;
    let flags = u32_at(&b, f + 4);
    let len = u32_at(&b, f + 8) as usize;
    if opcode >= OP_LAST
        || flags & !(IO_URING_BPF_FILTER_DENY_REST | IO_URING_BPF_FILTER_SZ_STRICT) != 0
        || b[f + 13..f + 16].iter().any(|&x| x != 0)
        || b[f + 24..f + 64].iter().any(|&x| x != 0)
        || len == 0
        || len > MAX_INSNS
    {
        return Err(LxError::EINVAL);
    }
    let want = pdu_size(opcode);
    let given = b[f + 12];
    let sized = if given == want {
        Ok(())
    } else if flags & IO_URING_BPF_FILTER_SZ_STRICT != 0 || given > want {
        Err(LxError::EMSGSIZE)
    } else {
        Ok(())
    };
    // The kernel's size goes back whatever the answer.
    b[f + 12] = want;
    UserOutPtr::<u8>::from(arg + f + 12).write(want)?;
    sized?;
    let ptr = u64::from_ne_bytes(b[f + 16..f + 24].try_into().unwrap()) as usize;
    let raw = UserInPtr::<u8>::from(ptr).read_array(len * 8)?;
    let mut prog = Vec::new();
    prog.try_reserve_exact(len).map_err(|_| LxError::ENOMEM)?;
    for c in raw.chunks_exact(8) {
        prog.push(Insn::from_bytes(c.try_into().unwrap()));
    }
    check_ctx(&prog, CTX_LEN)?;
    Ok(NewFilter {
        opcode,
        flags,
        prog: Arc::from(prog),
    })
}

/// Put `f` in `r` (`io_register_bpf_filter`): in front of the opcode's
/// others, and with `IO_URING_BPF_FILTER_DENY_REST` a deny on every opcode
/// that has nothing yet.
pub(super) fn install_filter(r: &mut Restrictions, f: NewFilter) -> LxResult<()> {
    if r.bpf.is_empty() {
        r.bpf
            .try_reserve_exact(OP_LAST)
            .map_err(|_| LxError::ENOMEM)?;
        r.bpf.resize(OP_LAST, OpFilter::default());
    }
    r.bpf[f.opcode].progs.insert(0, f.prog);
    if f.flags & IO_URING_BPF_FILTER_DENY_REST != 0 {
        for (i, o) in r.bpf.iter_mut().enumerate() {
            if i != f.opcode && o.progs.is_empty() {
                o.deny = true;
            }
        }
    }
    Ok(())
}

/// `struct io_uring_bpf_ctx` for `sqe`, as words
/// (`io_uring_populate_bpf_ctx` and the opcode's `filter_populate`).
fn bpf_ctx(sqe: &Sqe) -> [u32; CTX_LEN as usize / 4] {
    let mut b = [0u8; CTX_LEN as usize];
    b[0..8].copy_from_slice(&sqe.user_data().to_ne_bytes());
    b[8] = sqe.opcode();
    b[9] = sqe.flags() & IOSQE_ALL;
    let opcode = sqe.opcode();
    b[10] = pdu_size(opcode as usize);
    let put32 = |b: &mut [u8; CTX_LEN as usize], at: usize, v: u32| {
        b[at..at + 4].copy_from_slice(&v.to_ne_bytes())
    };
    let put64 = |b: &mut [u8; CTX_LEN as usize], at: usize, v: u64| {
        b[at..at + 8].copy_from_slice(&v.to_ne_bytes())
    };
    match opcode {
        op::SOCKET => {
            put32(&mut b, 16, sqe.fd() as u32);
            put32(&mut b, 20, sqe.off() as u32 & 0xf);
            put32(&mut b, 24, sqe.len());
        }
        op::OPENAT | op::OPENAT2 => {
            let (flags, mode, resolve) = if opcode == op::OPENAT {
                (sqe.op_flags() as u64, sqe.len() as u64, 0)
            } else {
                match UserInPtr::<[u64; 3]>::from(sqe.off() as usize).read() {
                    Ok(h) if sqe.len() >= 24 => (h[0], h[1], h[2]),
                    _ => (0, 0, 0),
                }
            };
            let (flags, mode) = open_how(flags, mode, opcode == op::OPENAT);
            put64(&mut b, 16, flags);
            put64(&mut b, 24, mode);
            put64(&mut b, 32, resolve);
        }
        op::CONNECT => {
            // Only what `addr_len` covers (`io_connect_bpf_populate`).
            let len = sqe.off() as usize;
            if len >= 2 {
                let n = len.min(28);
                if let Ok(sa) = UserInPtr::<u8>::from(sqe.addr() as usize).read_array(n) {
                    let family = u16::from_ne_bytes([sa[0], sa[1]]);
                    put32(&mut b, 16, family as u32);
                    if family == 2 && len >= 16 {
                        b[20..22].copy_from_slice(&sa[2..4]);
                        b[24..28].copy_from_slice(&sa[4..8]);
                    } else if family == 10 && len >= 24 {
                        b[20..22].copy_from_slice(&sa[2..4]);
                        b[24..40].copy_from_slice(&sa[8..24]);
                    }
                }
            }
        }
        _ => {}
    }
    let mut w = [0u32; CTX_LEN as usize / 4];
    for (i, c) in b.chunks_exact(4).enumerate() {
        w[i] = u32::from_ne_bytes(c.try_into().unwrap());
    }
    w
}

/// `build_open_how` and `__io_openat_prep`: the flags `open` knows (with
/// `O_LARGEFILE` on a 64-bit kernel), and a mode only for one that creates.
fn open_how(flags: u64, mode: u64, legacy: bool) -> (u64, u64) {
    use linux_object::fs::OpenFlags;
    const O_TMPFILE: u64 = 0o20000000;
    const O_PATH: u64 = 0o10000000;
    let mut flags = if legacy {
        flags & (OpenFlags::all().bits() as u64 | O_TMPFILE | O_PATH)
    } else {
        flags
    };
    let mode = if legacy { mode & 0o7777 } else { mode };
    let create = flags & (OpenFlags::CREATE.bits() as u64 | O_TMPFILE) != 0;
    flags |= OpenFlags::LARGEFILE.bits() as u64;
    (flags, if create || !legacy { mode } else { 0 })
}

/// Whether the filters `o` of `sqe`'s opcode let it run: `EACCES` when one
/// of them, or the deny of `IO_URING_BPF_FILTER_DENY_REST`, says no
/// (`__io_uring_run_bpf_filters`).
pub(super) fn run_filters(o: &OpFilter, sqe: &Sqe) -> LxResult<()> {
    if !o.progs.is_empty() {
        let ctx = bpf_ctx(sqe);
        for p in o.progs.iter() {
            if run_ctx(p, &ctx) == 0 {
                return Err(LxError::EACCES);
            }
        }
    }
    if o.deny {
        return Err(LxError::EACCES);
    }
    Ok(())
}

impl Syscall<'_> {
    /// `IORING_REGISTER_BPF_FILTER` with no ring
    /// (`io_register_bpf_filter_task`): only with `no_new_privs` or
    /// `CAP_SYS_ADMIN`, as for seccomp.
    pub(super) fn task_bpf_filter(&self, arg: usize, nr: u32) -> SysResult {
        let lp = self.linux_process();
        if !lp.no_new_privs()
            && !lp
                .credentials()
                .capable(linux_object::process::CAP_SYS_ADMIN)
        {
            return Err(LxError::EACCES);
        }
        if nr != 1 {
            return Err(LxError::EINVAL);
        }
        let f = import_filter(arg)?;
        lp.update_io_uring_restrict(|r| install_filter(r, f))?;
        Ok(0)
    }
}

/// `IORING_REGISTER_BPF_FILTER` on a ring.
pub(super) fn ring_bpf_filter(ring: &Arc<Ring>, arg: usize, nr: u32) -> SysResult {
    if nr != 1 {
        return Err(LxError::EINVAL);
    }
    let f = import_filter(arg)?;
    let mut slot = ring.restrictions.lock();
    install_filter(slot.get_or_insert_with(Restrictions::default), f)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ret(k: u32) -> Arc<[Insn]> {
        Arc::from(alloc::vec![Insn {
            code: 0x06,
            jt: 0,
            jf: 0,
            k
        }])
    }

    fn sqe(opcode: u8) -> Sqe {
        let mut b = [0u8; 128];
        b[0] = opcode;
        Sqe(b)
    }

    fn filter(opcode: usize, flags: u32, prog: Arc<[Insn]>) -> NewFilter {
        NewFilter {
            opcode,
            flags,
            prog,
        }
    }

    #[test]
    fn every_filter_of_an_opcode_must_allow_and_deny_rest_closes_the_others() {
        let mut r = Restrictions::default();
        install_filter(&mut r, filter(0, IO_URING_BPF_FILTER_DENY_REST, ret(1))).unwrap();
        assert_eq!(run_filters(&r.bpf[0], &sqe(0)), Ok(()));
        assert_eq!(
            run_filters(&r.bpf[op::SOCKET as usize], &sqe(op::SOCKET)),
            Err(LxError::EACCES)
        );
        // A filter put on a closed opcode later does not open it.
        install_filter(&mut r, filter(op::SOCKET as usize, 0, ret(1))).unwrap();
        assert_eq!(
            run_filters(&r.bpf[op::SOCKET as usize], &sqe(op::SOCKET)),
            Err(LxError::EACCES)
        );
        install_filter(&mut r, filter(0, 0, ret(0))).unwrap();
        assert_eq!(run_filters(&r.bpf[0], &sqe(0)), Err(LxError::EACCES));
    }

    #[test]
    fn a_child_copy_keeps_its_own_filters() {
        let mut parent = Restrictions::default();
        install_filter(&mut parent, filter(0, 0, ret(1))).unwrap();
        let mut child = parent.clone();
        install_filter(&mut child, filter(0, 0, ret(0))).unwrap();
        assert_eq!(run_filters(&parent.bpf[0], &sqe(0)), Ok(()));
        assert_eq!(run_filters(&child.bpf[0], &sqe(0)), Err(LxError::EACCES));
    }

    #[test]
    fn the_socket_context_is_laid_out_as_struct_io_uring_bpf_ctx() {
        let mut s = sqe(op::SOCKET);
        s.0[1] = IOSQE_ASYNC;
        s.0[4..8].copy_from_slice(&10u32.to_ne_bytes());
        s.0[8..16].copy_from_slice(&(1u64 | 0o4000).to_ne_bytes());
        s.0[24..28].copy_from_slice(&6u32.to_ne_bytes());
        s.0[32..40].copy_from_slice(&0x1234u64.to_ne_bytes());
        let w = bpf_ctx(&s);
        assert_eq!(w[0], 0x1234);
        assert_eq!(w[2] & 0xff, op::SOCKET as u32);
        assert_eq!(w[2] >> 8 & 0xff, IOSQE_ASYNC as u32);
        assert_eq!(w[2] >> 16 & 0xff, 12, "pdu_size");
        // family, type without its flags, protocol.
        assert_eq!(&w[4..7], &[10, 1, 6]);
    }
}
