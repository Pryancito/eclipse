//! `/proc/sys/fs/verity`: `require_signatures`, 0 or 1
//! (`fs/verity/init.c`'s `fsverity_sysctl_table`; any other value is
//! `EINVAL`).

use super::*;
use crate::fs::verity_sig::REQUIRE_SIGNATURES;
use core::sync::atomic::Ordering;

const DIR_INODE: usize = 194;

fn gen_require() -> String {
    alloc::format!("{}\n", REQUIRE_SIGNATURES.load(Ordering::Relaxed) as u8)
}

fn store_require(text: &str) -> Result<()> {
    match text.trim() {
        "0" => REQUIRE_SIGNATURES.store(false, Ordering::Relaxed),
        "1" => REQUIRE_SIGNATURES.store(true, Ordering::Relaxed),
        _ => return Err(FsError::InvalidParam),
    }
    Ok(())
}

/// The directory.
pub(super) struct ProcSysFsVerityDirINode;

impl INode for ProcSysFsVerityDirINode {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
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
        Ok(dir_metadata(DIR_INODE, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(ProcSysFsVerityDirINode)),
            ".." => Ok(PROC_SYS_FS_DIR.clone()),
            "require_signatures" => Ok(Arc::new(ProcSysWritableINode {
                inode: DIR_INODE + 1,
                generate: gen_require,
                store: store_require,
            })),
            _ => Err(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            2 => Ok("require_signatures".into()),
            _ => Err(FsError::EntryNotFound),
        }
    }
}

/// `/proc/keys`: the keys the reader may view (`proc_keys_show`).
pub(super) fn proc_keys_content() -> String {
    let creds = current_process()
        .map(|p| p.linux().credentials())
        .unwrap_or_default();
    let mut out = String::new();
    for key in crate::process::keys::all_keys() {
        if key.permits(&creds, false, crate::process::keys::KeyNeed::View) {
            out.push_str(&key.proc_line(Arc::strong_count(&key) - 1));
            out.push('\n');
        }
    }
    out
}
