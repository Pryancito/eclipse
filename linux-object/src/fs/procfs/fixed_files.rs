//! Fixed files of `/proc` whose content Linux defines and gVisor's
//! `proc_test` reads: `devices`, the `mounts` link and a few `sys` values.

use super::*;

/// A link of `/proc` whose target is always the same text.
pub(super) struct ProcFixedLinkINode {
    pub(super) inode: usize,
    pub(super) target: &'static str,
}

impl INode for ProcFixedLinkINode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        slice_read_at(self.target.as_bytes(), offset, buf)
    }

    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::NotSupported)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }

    fn metadata(&self) -> Result<Metadata> {
        Ok(link_metadata(self.inode, 0))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
}

/// `/proc/devices`: the character and block majors in use. "1 mem" is
/// what gVisor `ProcDevices.ExpectedLines` and `MAKEDEV`-style scripts look
/// for; the rest are the majors this kernel's nodes carry.
pub(super) fn proc_devices_content() -> String {
    String::from(
        "Character devices:\n  1 mem\n  4 /dev/vc/0\n  4 tty\n  5 /dev/tty\n  5 /dev/console\n  5 /dev/ptmx\n 10 misc\n 13 input\n 29 fb\n116 alsa\n136 pts\n226 drm\n\nBlock devices:\n  7 loop\n  8 sd\n253 device-mapper\n259 blkext\n",
    )
}

/// `/proc/misc`: the minors of the misc char major (10) this kernel's
/// nodes carry. `libdevmapper` finds `/dev/mapper/control`'s here.
fn proc_misc_content() -> String {
    String::from("234 btrfs-control\n236 device-mapper\n237 loop-control\n")
}

/// The `/proc/misc` node.
pub(super) fn proc_misc() -> Arc<dyn INode> {
    Arc::new(ProcSeqINode {
        inode: 188,
        generate: proc_misc_content,
    })
}

/// `fs.file-max`, which `file-nr` repeats as its third field.
pub(super) const FILE_MAX: usize = 1_048_576;

/// `fs.file-nr`: the open files, the free ones (always 0 since 2.6) and
/// `file-max`. Linux counts open file objects; this counts descriptors in
/// every live process, which moves the same way as files open and close
/// (gVisor `ProcSysFsFileNr`).
pub(super) fn proc_sys_file_nr_content() -> String {
    let open: usize = all_processes()
        .iter()
        .filter_map(|p| p.try_linux().map(|l| l.fd_count()))
        .sum();
    file_nr_text(open)
}

pub(super) fn file_nr_text(open: usize) -> String {
    format!("{}\t0\t{}\n", open, FILE_MAX)
}

/// `kernel.cap_last_cap`: the highest capability this kernel knows,
/// `CAP_CHECKPOINT_RESTORE` (40), which libcap and container runtimes read
/// to size their capability sets.
pub(super) fn proc_sys_cap_last_cap_content() -> String {
    String::from("40\n")
}

/// `kernel.randomize_va_space`: 0, since this kernel places stacks and
/// mappings at the same addresses every time. Saying 2 would tell a
/// hardening check something that is not so.
pub(super) fn proc_sys_randomize_va_space_content() -> String {
    String::from("0\n")
}

/// `vm.mmap_min_addr`: the lowest address `mmap` hands out or takes,
/// `MMAP_MIN_ADDR` in `linux-syscall`'s `vm`.
pub(super) fn proc_sys_mmap_min_addr_content() -> String {
    String::from("65536\n")
}

pub(super) fn proc_sys_nr_open_content() -> String {
    String::from("1048576\n")
}

/// `/proc`'s own inode number: `PROC_ROOT_INO`, 1, which `stat /proc` shows
/// and gVisor's `RootInodeNumber` checks. Nothing else in `/proc` has it:
/// the fixed numbers start at 10.
pub(super) const PROC_ROOT_INO: usize = 1;
