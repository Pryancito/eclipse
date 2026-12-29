//! Restartable sequences (`rseq(2)`): the decisions, kept apart from the
//! user memory they are made about so each can be tested on its own.
//!
//! A thread registers a `struct rseq` in its own memory. The kernel keeps
//! the CPU it runs on in that structure (`cpu_id_start`, `cpu_id`), and when
//! the thread is interrupted -- preempted, given a signal, moved -- while
//! its instruction pointer is inside the critical section `rseq_cs` names,
//! sends it to that section's abort handler instead of back where it was.

use crate::error::{LxError, LxResult};

/// `RSEQ_FLAG_UNREGISTER`.
pub const RSEQ_FLAG_UNREGISTER: u32 = 1;
/// `ORIG_RSEQ_SIZE`: the 32 bytes of the first `struct rseq`, which is
/// also its alignment.
pub const ORIG_RSEQ_SIZE: u32 = 32;
/// `RSEQ_CPU_ID_UNINITIALIZED`, what `cpu_id` reads while unregistered.
pub const RSEQ_CPU_ID_UNINITIALIZED: u32 = u32::MAX;

/// Where the fields of `struct rseq` are.
pub mod offset {
    /// `cpu_id_start`, `u32`.
    pub const CPU_ID_START: usize = 0;
    /// `cpu_id`, `u32`.
    pub const CPU_ID: usize = 4;
    /// `rseq_cs`, a `u64` pointer to the `struct rseq_cs` in use.
    pub const RSEQ_CS: usize = 8;
    /// `node_id`, `u32`.
    pub const NODE_ID: usize = 20;
    /// `mm_cid`, `u32`.
    pub const MM_CID: usize = 24;
}

/// One thread's registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RseqArea {
    /// The user address of its `struct rseq`.
    pub addr: usize,
    /// The length it was registered with.
    pub len: u32,
    /// The signature every abort handler must be preceded by.
    pub sig: u32,
}

/// What an `rseq(2)` call does once [`rseq_request`] has taken it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RseqRequest {
    /// Register this area.
    Register(RseqArea),
    /// Take the current registration away.
    Unregister,
}

/// `sys_rseq`'s checks, in its order: unregistering needs the same area,
/// length (`EINVAL`) and signature (`EPERM`); registering again is `EBUSY`
/// for the same area and signature, `EINVAL`/`EPERM` otherwise; a new area
/// must be at least [`ORIG_RSEQ_SIZE`] long and aligned to 32 bytes
/// (`EINVAL`). Whether the memory is there is asked afterwards (`EFAULT`).
pub fn rseq_request(
    current: Option<RseqArea>,
    addr: usize,
    len: u32,
    flags: u32,
    sig: u32,
) -> LxResult<RseqRequest> {
    if flags & RSEQ_FLAG_UNREGISTER != 0 {
        if flags & !RSEQ_FLAG_UNREGISTER != 0 {
            return Err(LxError::EINVAL);
        }
        let cur = current.ok_or(LxError::EINVAL)?;
        if cur.addr != addr || cur.len != len {
            return Err(LxError::EINVAL);
        }
        if cur.sig != sig {
            return Err(LxError::EPERM);
        }
        return Ok(RseqRequest::Unregister);
    }
    if flags != 0 {
        return Err(LxError::EINVAL);
    }
    if let Some(cur) = current {
        if cur.addr != addr || cur.len != len {
            return Err(LxError::EINVAL);
        }
        if cur.sig != sig {
            return Err(LxError::EPERM);
        }
        return Err(LxError::EBUSY);
    }
    if len < ORIG_RSEQ_SIZE || !addr.is_multiple_of(ORIG_RSEQ_SIZE as usize) {
        return Err(LxError::EINVAL);
    }
    Ok(RseqRequest::Register(RseqArea { addr, len, sig }))
}

/// A `struct rseq_cs` as read from user memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct RseqCs {
    /// Must be 0.
    pub version: u32,
    /// `RSEQ_CS_FLAG_*`, unused since Linux 6.0.
    pub flags: u32,
    /// The first instruction of the critical section.
    pub start_ip: u64,
    /// How long the section is, up to and not including its commit.
    pub post_commit_offset: u64,
    /// Where an abort sends the thread.
    pub abort_ip: u64,
}

/// What an interruption does to a thread with a registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fixup {
    /// No critical section in use: only the CPU numbers are written.
    Nothing,
    /// A section is named but the thread is not in it: `rseq_cs` is cleared.
    Clear,
    /// The thread is in it: `rseq_cs` is cleared and the thread resumes at
    /// this address.
    Abort(usize),
    /// The section, or reading it, is wrong: the thread gets `SIGSEGV`.
    Segv,
}

/// `rseq_ip_fixup`: what an interruption at `ip` does, where `cs` is the
/// section `rseq_cs` names (`None` for a null pointer, `Some(Err(()))` when
/// it could not be read), `signature_at` reads the `u32` before an abort
/// handler and `task_size` is where user addresses end.
///
/// `rseq_get_rseq_cs` judges the section before anything looks at `ip`, so
/// a bad one is `SIGSEGV` even when the thread is not inside it: a version
/// but 0, an address past `task_size`, a length that wraps, an abort
/// handler inside the section, or a signature that is not the registered
/// one.
pub fn fixup(
    cs: Option<Result<RseqCs, ()>>,
    ip: usize,
    sig: u32,
    task_size: u64,
    signature_at: impl FnOnce(u64) -> Option<u32>,
) -> Fixup {
    let cs = match cs {
        None => return Fixup::Nothing,
        Some(Err(())) => return Fixup::Segv,
        Some(Ok(cs)) => cs,
    };
    let Some(end) = cs.start_ip.checked_add(cs.post_commit_offset) else {
        return Fixup::Segv;
    };
    if cs.version > 0
        || cs.start_ip >= task_size
        || end >= task_size
        || cs.abort_ip >= task_size
        || cs.abort_ip.wrapping_sub(cs.start_ip) < cs.post_commit_offset
        || cs.abort_ip < 4
    {
        return Fixup::Segv;
    }
    if signature_at(cs.abort_ip - 4) != Some(sig) {
        return Fixup::Segv;
    }
    if (ip as u64).wrapping_sub(cs.start_ip) < cs.post_commit_offset {
        Fixup::Abort(cs.abort_ip as usize)
    } else {
        Fixup::Clear
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: RseqArea = RseqArea {
        addr: 0x1000,
        len: 32,
        sig: 7,
    };

    #[test]
    fn a_registration_is_checked_as_linux_checks_it() {
        assert_eq!(
            rseq_request(None, 0x1000, 32, 0, 7),
            Ok(RseqRequest::Register(AREA))
        );
        assert_eq!(rseq_request(None, 0x1001, 32, 0, 7), Err(LxError::EINVAL));
        assert_eq!(rseq_request(None, 0x1010, 32, 0, 7), Err(LxError::EINVAL));
        assert_eq!(rseq_request(None, 0x1000, 16, 0, 7), Err(LxError::EINVAL));
        assert_eq!(rseq_request(None, 0x1000, 32, 2, 7), Err(LxError::EINVAL));
        assert_eq!(
            rseq_request(Some(AREA), 0x1000, 32, 0, 7),
            Err(LxError::EBUSY)
        );
        assert_eq!(
            rseq_request(Some(AREA), 0x2000, 32, 0, 7),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            rseq_request(Some(AREA), 0x1000, 32, 0, 8),
            Err(LxError::EPERM)
        );
    }

    #[test]
    fn an_unregistration_names_the_same_area_and_signature() {
        let un = RSEQ_FLAG_UNREGISTER;
        assert_eq!(
            rseq_request(Some(AREA), 0x1000, 32, un, 7),
            Ok(RseqRequest::Unregister)
        );
        assert_eq!(rseq_request(None, 0x1000, 32, un, 7), Err(LxError::EINVAL));
        assert_eq!(
            rseq_request(Some(AREA), 0x2000, 32, un, 7),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            rseq_request(Some(AREA), 0x1000, 64, un, 7),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            rseq_request(Some(AREA), 0x1000, 32, un, 8),
            Err(LxError::EPERM)
        );
        assert_eq!(
            rseq_request(Some(AREA), 0x1000, 32, un | 2, 7),
            Err(LxError::EINVAL)
        );
    }

    const TOP: u64 = 0x8000_0000_0000;

    fn cs(start: u64, len: u64, abort: u64) -> Option<Result<RseqCs, ()>> {
        Some(Ok(RseqCs {
            start_ip: start,
            post_commit_offset: len,
            abort_ip: abort,
            ..RseqCs::default()
        }))
    }

    #[test]
    fn an_interruption_inside_the_section_aborts_it_and_outside_clears_it() {
        let good = |_| Some(7);
        assert_eq!(fixup(None, 0x5000, 7, TOP, good), Fixup::Nothing);
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x5020), 0x5000, 7, TOP, good),
            Fixup::Abort(0x5020)
        );
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x5020), 0x500f, 7, TOP, good),
            Fixup::Abort(0x5020)
        );
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x5020), 0x5010, 7, TOP, good),
            Fixup::Clear
        );
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x4ff0), 0x4fff, 7, TOP, good),
            Fixup::Clear
        );
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x4ff0), 0x5001, 7, TOP, good),
            Fixup::Abort(0x4ff0)
        );
    }

    #[test]
    fn a_bad_section_is_sigsegv_wherever_the_thread_is() {
        let good = |_| Some(7);
        assert_eq!(fixup(Some(Err(())), 0x5000, 7, TOP, good), Fixup::Segv);
        // Abort handler inside the section.
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x5008), 0x9000, 7, TOP, good),
            Fixup::Segv
        );
        // Wrong signature.
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x5020), 0x9000, 7, TOP, |_| Some(8)),
            Fixup::Segv
        );
        assert_eq!(
            fixup(cs(0x5000, 0x10, 0x5020), 0x9000, 7, TOP, |_| None),
            Fixup::Segv
        );
        // Past user space, or wrapping.
        assert_eq!(
            fixup(cs(TOP, 0x10, 0x5020), 0x9000, 7, TOP, good),
            Fixup::Segv
        );
        assert_eq!(
            fixup(cs(0x5000, u64::MAX, 0x5020), 0x9000, 7, TOP, good),
            Fixup::Segv
        );
        let mut v = cs(0x5000, 0x10, 0x5020);
        if let Some(Ok(c)) = v.as_mut() {
            c.version = 1;
        }
        assert_eq!(fixup(v, 0x9000, 7, TOP, good), Fixup::Segv);
    }

    #[test]
    fn the_signature_is_read_just_before_the_abort_handler() {
        let mut asked = 0;
        let _ = fixup(cs(0x5000, 0x10, 0x5020), 0x5000, 7, TOP, |at| {
            asked = at;
            Some(7)
        });
        assert_eq!(asked, 0x501c);
    }
}
