//! `SO_PEERPIDFD` and `SO_PEERPIDFD_THREAD` (`sk_getsockopt_peerpidfd`): a
//! pidfd of the process, or of the thread, that was on the other end when
//! the socket was wired. A coredump server reads the dumping task off it.

use super::*;
use linux_object::fs::PidFd;

/// `SO_PEERPIDFD`.
pub(super) const SO_PEERPIDFD: usize = 77;
/// `SO_PEERPIDFD_THREAD`.
pub(super) const SO_PEERPIDFD_THREAD: usize = 87;

impl Syscall<'_> {
    /// `getsockopt` of one of the two: `EINVAL` for a buffer smaller than an
    /// `int` (the caller could not close a descriptor whose number it did
    /// not get), `ENODATA` with no peer, `EOPNOTSUPP` for the thread on
    /// anything but a unix socket.
    pub(super) fn get_peer_pidfd(
        &mut self,
        sockfd: usize,
        optname: usize,
        mut optval: UserOutPtr<u32>,
        mut optlen: impl super::OptLen,
    ) -> SysResult {
        let file_like = self.linux_process().get_file_like(sockfd.into())?;
        let socket = file_like.as_socket()?;
        let unix = socket
            .downcast_ref::<linux_object::net::UnixSocketState>()
            .is_some();
        if optname == SO_PEERPIDFD_THREAD && !unix {
            return Err(LxError::EOPNOTSUPP);
        }
        if (optlen.read()? as usize) < 4 {
            return Err(LxError::EINVAL);
        }
        let cred = socket.peer_cred().ok_or(LxError::ENODATA)?;
        let pid = u32::from_ne_bytes([cred[0], cred[1], cred[2], cred[3]]) as u64;
        let process = linux_object::process::find_process(pid).ok_or(LxError::ESRCH)?;
        let flags = OpenFlags::CLOEXEC;
        let pidfd = match socket.peer_tid().filter(|_| optname == SO_PEERPIDFD_THREAD) {
            Some(tid) => {
                let thread = process
                    .get_child(tid)
                    .ok()
                    .and_then(|t| t.downcast_arc::<zircon_object::task::Thread>().ok())
                    .ok_or(LxError::ESRCH)?;
                PidFd::of_thread(process, thread, flags)
            }
            None if optname == SO_PEERPIDFD_THREAD => {
                PidFd::new(process, flags | OpenFlags::EXCLUSIVE)
            }
            None => PidFd::new(process, flags),
        };
        let fd = self.linux_process().add_file_cloexec(pidfd, true)?;
        let n: i32 = fd.into();
        if optval.write(n as u32).is_err() || optlen.write(4).is_err() {
            let _ = self.linux_process().close_file(fd);
            return Err(LxError::EFAULT);
        }
        Ok(0)
    }
}
