//! `/proc/<pid>/uid_map`, `gid_map` and `setgroups`: the maps of the user
//! namespace a process is in, and whether `setgroups(2)` may be called in it
//! ([`UserNamespace`]).
//!
//! Each map is written once, by one `write` of every line. bubblewrap, run by
//! an ordinary user, writes its own: `deny` to `setgroups`, then one line
//! mapping its real uid and gid. Who may write what is
//! [`UserNamespace::write_map`]; here the writer is the process making the
//! `write` (Linux asks the credentials the file was opened with, which for
//! every user of these files is the same process).

use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;

use rcore_fs::vfs::{FileSystem, FileType, FsError, INode, Metadata, PollStatus, Result};

use super::{current_process, link_metadata, owner, pid_inode, PID_NS_DIR_SLOT};
use crate::error::LxError;
use crate::process::{IdKind, ProcessExt, UserNamespace, CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};

/// The three files, after the namespace links' slots.
pub(super) const NAMES: [&str; 3] = ["uid_map", "gid_map", "setgroups"];

/// What a map write may hold: Linux reads at most a page.
const MAX_WRITE: usize = 4096;

/// One of the three files of process `pid`.
pub(super) struct IdMapFile {
    pid: u64,
    which: usize,
}

impl IdMapFile {
    /// `name`'s file of `pid`, if `name` is one of [`NAMES`].
    pub(super) fn new(pid: u64, name: &str) -> Option<Self> {
        let which = NAMES.iter().position(|n| *n == name)?;
        Some(Self { pid, which })
    }

    fn ns(&self) -> Result<Arc<UserNamespace>> {
        let proc = crate::process::find_task(self.pid as _).ok_or(FsError::EntryNotFound)?;
        let lp = proc.try_linux().ok_or(FsError::EntryNotFound)?;
        Ok(lp.user_ns())
    }

    fn kind(&self) -> IdKind {
        if self.which == 0 {
            IdKind::Uid
        } else {
            IdKind::Gid
        }
    }

    fn text(&self) -> Result<String> {
        let ns = self.ns()?;
        if self.which == 2 {
            return Ok(String::from(ns.setgroups_text()));
        }
        let reader = current_process()
            .and_then(|p| p.try_linux().map(|lp| lp.user_ns()))
            .unwrap_or_else(UserNamespace::initial);
        Ok(ns.map_text(self.kind(), &reader))
    }
}

fn fs_error(e: LxError) -> FsError {
    match e {
        LxError::EINVAL => FsError::InvalidParam,
        // `map_write` and `proc_setgroups_write` refuse with `EPERM`, which
        // LTP userns03 checks; it came out as `EACCES`.
        LxError::EPERM => FsError::NotPermitted,
        _ => FsError::NoPermission,
    }
}

impl INode for IdMapFile {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let text = self.text()?;
        let bytes = text.as_bytes();
        let start = offset.min(bytes.len());
        let n = (bytes.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    /// `O_TRUNC` of `fopen(path, "w")`, which is how LTP's `SAFE_FILE_PRINTF`
    /// and most programs write a map: in Linux `proc_setattr` takes the size
    /// change and does nothing with it. The default (`ENOSYS`) failed the
    /// open, and every test that maps ids in a new user namespace with it.
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }

    /// Only from the start, all of it in one `write` (`map_write` refuses a
    /// write at an offset with `EINVAL`).
    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if offset != 0 || buf.len() >= MAX_WRITE {
            return Err(FsError::InvalidParam);
        }
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        let ns = self.ns()?;
        let writer = current_process().ok_or(FsError::NoPermission)?;
        let lp = writer.try_linux().ok_or(FsError::NoPermission)?;
        let creds = lp.credentials();
        // `proc_setgroups_open` / `map_write`: CAP_SYS_ADMIN over the
        // namespace whose file it is.
        let admin = creds.ns_capable(&ns, CAP_SYS_ADMIN);
        if self.which == 2 {
            if !admin {
                return Err(FsError::NotPermitted);
            }
            ns.write_setgroups(text).map_err(fs_error)?;
            return Ok(buf.len());
        }
        let cap = if self.which == 0 {
            CAP_SETUID
        } else {
            CAP_SETGID
        };
        let cap_in_parent = ns.parent().is_some_and(|p| creds.ns_capable(p, cap));
        ns.write_map(
            self.kind(),
            text,
            &creds.user_ns,
            (creds.euid, creds.egid),
            cap_in_parent,
            admin,
        )
        .map_err(fs_error)?;
        Ok(buf.len())
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        let metadata = Metadata {
            type_: FileType::File,
            mode: 0o644,
            ..link_metadata(pid_inode(self.pid, PID_NS_DIR_SLOT + 8 + self.which), 0)
        };
        Ok(owner::of_pid(self.pid, metadata))
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_files_have_slots_of_their_own_inside_the_pids_range() {
        assert_eq!(NAMES.len(), 3);
        // The namespace directory and its seven links come first.
        assert!(PID_NS_DIR_SLOT + 8 + NAMES.len() <= super::super::PID_INODE_SLOTS);
        assert!(IdMapFile::new(1, "uid_map").is_some());
        assert!(IdMapFile::new(1, "projid_map").is_none());
    }

    /// `fopen(path, "w")` opens with `O_TRUNC`, and `/proc` takes the size
    /// change and does nothing with it (#3518, from LTP userns02/userns07).
    #[test]
    fn a_truncating_open_is_accepted() {
        for name in NAMES {
            let f = IdMapFile::new(1, name).unwrap();
            assert_eq!(f.resize(0), Ok(()), "{}", name);
        }
    }

    /// `map_write` and `proc_setgroups_write` refuse with `EPERM`, not
    /// `EACCES` (#3518, from LTP userns03): the errno a refused write of a
    /// map reaches the program as.
    #[test]
    fn a_refused_map_write_is_eperm() {
        assert_eq!(LxError::from(fs_error(LxError::EPERM)), LxError::EPERM);
        assert_eq!(LxError::from(fs_error(LxError::EINVAL)), LxError::EINVAL);
    }
}
