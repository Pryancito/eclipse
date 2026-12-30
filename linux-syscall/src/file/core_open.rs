//! `coredump_file`: the file a core dump goes to, opened as the dying
//! process would open it. A name already there is unlinked first; the new
//! one is created `O_EXCL | O_NOFOLLOW`, mode 0600, and refused unless it is
//! a regular file with one link that the process's `fsuid` owns, which keeps
//! a dump from landing in a file someone else planted.

use super::*;

impl Syscall<'_> {
    /// Open `path` for a dump; `None` when it cannot be dumped there.
    pub fn open_core_file(&self, path: &str) -> Option<Arc<dyn FileLike>> {
        let _ = self.unlinkat_path(FileDesc::CWD, path, 0);
        let flags = OpenFlags::CREATE
            | OpenFlags::WRONLY
            | OpenFlags::NOFOLLOW
            | OpenFlags::LARGEFILE
            | OpenFlags::EXCLUSIVE
            | OpenFlags::CLOEXEC;
        let proc = self.linux_process();
        let fd = FileDesc::from(
            self.openat_path(FileDesc::CWD, path, flags.bits(), 0o600, None)
                .ok()?,
        );
        let file = proc.get_file_like(fd);
        let _ = proc.close_file(fd);
        let file = file.ok()?;
        let f = file.clone().downcast_arc::<File>().ok()?;
        let m = f.metadata().ok()?;
        if m.nlinks > 1 || m.type_ != FileType::File || m.uid as u32 != proc.credentials().fsuid {
            return None;
        }
        f.set_len(0).ok()?;
        Some(file)
    }
}
