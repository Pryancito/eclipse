//! `clone3(CLONE_INTO_CGROUP)`: the child starts in the cgroup a directory
//! descriptor names (`cgroup_css_set_fork`), and the fields of `struct
//! clone_args` past version 0 that say so.
//!
//! The cgroup is found while `clone3` reads its arguments and handed to the
//! fork through a slot of the calling thread, taken by
//! [`Syscall::new_child_process`]: `clone_with` is the body of `clone(2)`
//! too, which has no such field.

use super::*;
use alloc::collections::BTreeMap;
use core::convert::TryInto;
use linux_object::cgroup::Cgroup;
use lock::Mutex;

/// `CLONE_INTO_CGROUP`.
pub(super) const CLONE_INTO_CGROUP: u64 = 1 << 33;
/// `CLONE_ARGS_SIZE_VER2`: the size with the `cgroup` field.
const CLONE_ARGS_SIZE_VER2: usize = 88;

/// The cgroup a thread's `clone3` asked for, by thread id, until its fork
/// takes it.
static PENDING: Mutex<BTreeMap<KoID, Arc<Cgroup>>> = Mutex::new(BTreeMap::new());

/// The cgroup `tid`'s fork goes into, if its `clone3` named one.
pub(super) fn take(tid: KoID) -> Option<Arc<Cgroup>> {
    PENDING.lock().remove(&tid)
}

impl Syscall<'_> {
    /// The part of `clone_args` past version 0, of a `size` the caller gave:
    /// `set_tid` and anything past the `cgroup` field must be zero
    /// (`E2BIG`), and `CLONE_INTO_CGROUP` in `flags` (taken out of it here)
    /// needs a `cgroup` field naming a cgroup2 directory.
    pub(super) fn clone3_tail(&self, uargs: usize, size: usize, flags: &mut u64) -> LxResult<()> {
        let mut cgroup_fd = None;
        if size > CLONE_ARGS_SIZE_VER0 {
            let tail = UserInPtr::<u8>::from(uargs + CLONE_ARGS_SIZE_VER0)
                .read_array(size - CLONE_ARGS_SIZE_VER0)?;
            let (set_tid, rest) = tail.split_at(16.min(tail.len()));
            let (cgroup, rest) = rest.split_at(8.min(rest.len()));
            if !extensible_tail_is_empty(set_tid) || !extensible_tail_is_empty(rest) {
                return Err(LxError::E2BIG);
            }
            if cgroup.len() == 8 {
                cgroup_fd = Some(u64::from_ne_bytes(cgroup.try_into().unwrap()));
            }
        }
        if *flags & CLONE_INTO_CGROUP == 0 {
            return Ok(());
        }
        let fd = match cgroup_fd {
            Some(fd) if fd <= i32::MAX as u64 && size >= CLONE_ARGS_SIZE_VER2 => fd,
            _ => return Err(LxError::EINVAL),
        };
        let file = self
            .linux_process()
            .get_file(FileDesc::from(fd as usize))
            .map_err(|_| LxError::EBADF)?;
        let dst = file
            .inode()
            .downcast_ref::<linux_object::fs::cgroupfs::CgDir>()
            .and_then(|d| d.cgroup())
            .ok_or(LxError::EBADF)?;
        if dst.is_removed() {
            return Err(LxError::ENOENT);
        }
        let src = self.linux_process().cgroup_link().cgroup();
        let creds = self.linux_process().credentials();
        linux_object::fs::cgroupfs::attach_permission(
            &src,
            &dst,
            Some(&creds),
            linux_object::cgroup::ns::current_inum(),
        )?;
        // `cgroup_migrate_vet_dst`: no processes where controllers are
        // handed down.
        if !dst.is_root() && !dst.st.lock().subtree_control.is_empty() {
            return Err(LxError::EBUSY);
        }
        PENDING.lock().insert(self.thread.id(), dst);
        *flags &= !CLONE_INTO_CGROUP;
        Ok(())
    }

    /// The slot [`Self::clone3_tail`] filled, emptied after the clone.
    pub(super) fn clone3_done(&self) {
        PENDING.lock().remove(&self.thread.id());
    }
}
