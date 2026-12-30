//! The ioctls of a seccomp listener (`seccomp_notify_ioctl`). What they do
//! to the notifications is [`linux_object::seccomp::notify`]'s; here they
//! meet user memory, the caller's descriptors and its pid namespace.

use super::*;
use core::convert::TryInto;
use linux_object::seccomp::notify::{
    AddFd, Listener, ADDFD_FLAG_SEND, ADDFD_FLAG_SETFD, ADDFD_SIZE,
};

/// `SECCOMP_IOCTL_NOTIF_RECV`: `_IOWR('!', 0, struct seccomp_notif)`.
pub(crate) const NOTIF_RECV: u32 = 0xc050_2100;
/// `SECCOMP_IOCTL_NOTIF_SEND`: `_IOWR('!', 1, struct seccomp_notif_resp)`.
pub(crate) const NOTIF_SEND: u32 = 0xc018_2101;
/// `SECCOMP_IOCTL_NOTIF_ID_VALID`: `_IOW('!', 2, __u64)`.
pub(crate) const NOTIF_ID_VALID: u32 = 0x4008_2102;
/// The same with the direction it had until 5.17, `_IOR`, which Linux
/// still takes.
pub(crate) const NOTIF_ID_VALID_WRONG_DIR: u32 = 0x8008_2102;
/// `SECCOMP_IOCTL_NOTIF_SET_FLAGS`: `_IOW('!', 4, __u64)`.
pub(crate) const NOTIF_SET_FLAGS: u32 = 0x4008_2104;
/// `SECCOMP_IOCTL_NOTIF_ADDFD` with the size field taken out: it is an
/// extensible struct, and the size is the caller's.
const NOTIF_ADDFD_NR: u32 = 0x2103;
/// `_IOC_SIZE`.
fn ioc_size(cmd: u32) -> usize {
    ((cmd >> 16) & 0x3fff) as usize
}

/// `O_CLOEXEC`, the one flag a sent descriptor may have.
const O_CLOEXEC: u32 = 0o2_000_000;

impl Syscall<'_> {
    /// An ioctl on the listener `l`.
    pub(crate) async fn sys_seccomp_notify_ioctl(
        &self,
        l: &Listener,
        request: usize,
        arg: usize,
    ) -> SysResult {
        let n = l.notifier();
        let cmd = request as u32;
        match cmd {
            NOTIF_RECV => self.notif_recv(l, arg).await,
            NOTIF_SEND => {
                let b = read_bytes::<24>(arg)?;
                let id = u64::from_ne_bytes(b[0..8].try_into().unwrap());
                let val = i64::from_ne_bytes(b[8..16].try_into().unwrap());
                let error = i32::from_ne_bytes(b[16..20].try_into().unwrap());
                let flags = u32::from_ne_bytes(b[20..24].try_into().unwrap());
                n.send(id, val, error, flags)?;
                Ok(0)
            }
            NOTIF_ID_VALID | NOTIF_ID_VALID_WRONG_DIR => {
                let id = UserInPtr::<u64>::from(arg).read_unaligned()?;
                n.id_valid(id)?;
                Ok(0)
            }
            // The flags are the argument itself.
            NOTIF_SET_FLAGS => {
                n.set_flags(arg as u64)?;
                Ok(0)
            }
            _ if cmd & 0xffff == NOTIF_ADDFD_NR => self.notif_addfd(l, arg, ioc_size(cmd)).await,
            _ => Err(LxError::EINVAL),
        }
    }

    /// `seccomp_notify_recv`: the buffer must be all zeros, for the day a
    /// field is added that the caller would have to fill.
    async fn notif_recv(&self, l: &Listener, arg: usize) -> SysResult {
        let b = read_bytes::<{ seccomp::notify::NOTIF_SIZE }>(arg)?;
        if b.iter().any(|&x| x != 0) {
            return Err(LxError::EINVAL);
        }
        let n = l.notifier();
        let got = n.recv().await?;
        let pid = self.linux_process().pid_vnr(got.tid) as u32;
        let bytes = got.to_bytes(pid);
        if UserOutPtr::<u8>::from(arg).write_array(&bytes).is_err() {
            // Not lost for that: it is read again by the next one.
            n.unrecv(got.id);
            return Err(LxError::EFAULT);
        }
        Ok(0)
    }

    /// `seccomp_notify_addfd`.
    async fn notif_addfd(&self, l: &Listener, arg: usize, size: usize) -> SysResult {
        if size < ADDFD_SIZE || size >= 4096 {
            return Err(LxError::EINVAL);
        }
        // `copy_struct_from_user`: what the caller has past the fields this
        // kernel knows must be zeros.
        let raw = UserInPtr::<u8>::from(arg).read_array(size)?;
        if raw[ADDFD_SIZE..].iter().any(|&x| x != 0) {
            return Err(LxError::E2BIG);
        }
        let word = |at: usize| u32::from_ne_bytes(raw[at..at + 4].try_into().unwrap());
        let id = u64::from_ne_bytes(raw[0..8].try_into().unwrap());
        let (flags, srcfd, newfd, newfd_flags) = (word(8), word(12), word(16), word(20));
        if newfd_flags & !O_CLOEXEC != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & !(ADDFD_FLAG_SETFD | ADDFD_FLAG_SEND) != 0 {
            return Err(LxError::EINVAL);
        }
        let setfd = flags & ADDFD_FLAG_SETFD != 0;
        if newfd != 0 && !setfd {
            return Err(LxError::EINVAL);
        }
        // `O_PATH` descriptors too, as `SCM_RIGHTS` and `pidfd_getfd` pass.
        let file = self
            .linux_process()
            .get_file_like(FileDesc::from(srcfd as usize))?;
        let req = AddFd::new(
            file,
            setfd.then_some(newfd as usize),
            newfd_flags & O_CLOEXEC != 0,
            flags & ADDFD_FLAG_SEND != 0,
        );
        Ok(l.notifier().addfd(id, req).await?)
    }
}

/// `N` bytes of user memory at `at`.
fn read_bytes<const N: usize>(at: usize) -> LxResult<[u8; N]> {
    let v = UserInPtr::<u8>::from(at).read_array(N)?;
    let mut b = [0u8; N];
    b.copy_from_slice(&v);
    Ok(b)
}
