//! fs-verity state shared by the filesystems that keep it (btrfs, ext4):
//! which files of a mount have verity, with their checked descriptors,
//! which are being enabled, how many writers each has (what
//! `deny_write_access` asks), and the check of every block read from a
//! verity file. Where a filesystem keeps its tree and descriptor is its
//! own; the ioctls go through [`VerityTarget`].

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use fsverity::{Info, VerifiedBlocks, VerifyError};
use lock::Mutex;
use rcore_fs::vfs::{FsError, INode, Result};

use crate::error::{LxError, LxResult};

/// The page size fs-verity's limits are counted in.
pub const PAGE_SHIFT: u32 = 12;
/// Where the tree is cached past EOF on Linux (`merkle_file_pos`): what a
/// tree has to fit under `s_maxbytes` with.
pub const MERKLE_START_ALIGN: u64 = 65536;
/// Verified tree blocks kept per file.
const VERIFIED_KEPT: usize = 1 << 20;

/// One verity file of a mount.
pub struct VerityFile {
    pub info: Info,
    verified: Mutex<VerifiedBlocks>,
    /// What its signature check said when it was loaded
    /// (`fsverity_verify_signature`): an open fails with it.
    pub signature: LxResult<()>,
}

/// The verity state of one mount.
#[derive(Default)]
pub struct VerityFiles {
    /// Some file of the mount has verity: until then a read pays one load.
    any: AtomicBool,
    files: Mutex<BTreeMap<u64, Arc<VerityFile>>>,
    pub(crate) enabling: Mutex<BTreeSet<u64>>,
    pub(crate) writers: Mutex<BTreeMap<u64, usize>>,
    /// Verity files whose descriptor was refused (`fsverity_create_info`
    /// failed): they do not open, with this error, and are never read
    /// unverified.
    refused: Mutex<BTreeMap<u64, LxError>>,
}

impl VerityFiles {
    pub fn get(&self, ino: u64) -> Option<Arc<VerityFile>> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        self.files.lock().get(&ino).cloned()
    }

    /// A file seen with its verity flag (`verity`): loaded the first time,
    /// from its descriptor (`desc`), as `fsverity_file_open` does.
    pub fn note(
        &self,
        ino: u64,
        verity: bool,
        size: u64,
        block_bits: u32,
        what: &str,
        desc: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<()> {
        if !verity || self.get(ino).is_some() || self.refused(ino).is_some() {
            return Ok(());
        }
        let desc = desc()?;
        let info = match Info::from_descriptor(&desc, size, block_bits, PAGE_SHIFT) {
            Ok(i) => i,
            Err(e) => {
                warn!(
                    "{}: verity descriptor of inode {} refused: {:?}",
                    what, ino, e
                );
                let errno = match e {
                    fsverity::Error::MsgSize => LxError::EMSGSIZE,
                    fsverity::Error::TooBig => LxError::EFBIG,
                    fsverity::Error::Overflow => LxError::EOVERFLOW,
                    _ => LxError::EINVAL,
                };
                self.refused.lock().insert(ino, errno);
                self.any.store(true, Ordering::Release);
                return Ok(());
            }
        };
        let signature = crate::fs::verity_sig::check(&info);
        self.insert(ino, info, signature);
        Ok(())
    }

    pub fn insert(&self, ino: u64, info: Info, signature: LxResult<()>) {
        let file = Arc::new(VerityFile {
            info,
            verified: Mutex::new(VerifiedBlocks::new(VERIFIED_KEPT)),
            signature,
        });
        self.files.lock().insert(ino, file);
        self.any.store(true, Ordering::Release);
    }

    /// Why `ino`, a verity file, does not open, when its descriptor was
    /// refused.
    pub fn refused(&self, ino: u64) -> Option<LxError> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        self.refused.lock().get(&ino).copied()
    }

    /// Whether any verity file of the mount was seen.
    pub fn seen_any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// The file is gone.
    pub fn forget(&self, ino: u64) {
        if self.any.load(Ordering::Acquire) {
            self.files.lock().remove(&ino);
            self.refused.lock().remove(&ino);
        }
    }

    pub fn enabling(&self, ino: u64) -> bool {
        self.enabling.lock().contains(&ino)
    }

    /// `ino` starts being enabled: `EBUSY` while another enable runs.
    pub fn start(&self, ino: u64) -> LxResult<()> {
        if !self.enabling.lock().insert(ino) {
            return Err(LxError::EBUSY);
        }
        Ok(())
    }

    /// The enable of `ino` ended.
    pub fn done(&self, ino: u64) {
        self.enabling.lock().remove(&ino);
    }

    /// Open files that may write `ino`.
    pub fn writers(&self, ino: u64) -> usize {
        self.writers.lock().get(&ino).copied().unwrap_or(0)
    }

    /// An open file that may write `ino` came (`opened`) or went.
    pub fn note_writer(&self, ino: u64, opened: bool) {
        let mut writers = self.writers.lock();
        let n = writers.entry(ino).or_insert(0);
        if opened {
            *n += 1;
        } else {
            *n = n.saturating_sub(1);
            if *n == 0 {
                writers.remove(&ino);
            }
        }
    }
}

/// A read of a verity file: whole tree blocks of data, each checked, then
/// the bytes asked for. A block that does not check is `EIO` for the whole
/// read, as Linux fails the folio. `data` reads the file's bytes, `tree`
/// its Merkle tree.
#[allow(clippy::type_complexity)]
pub fn read_verified<E: core::fmt::Debug>(
    file: &VerityFile,
    what: &str,
    ino: u64,
    offset: usize,
    buf: &mut [u8],
    data: &mut dyn FnMut(u64, &mut [u8]) -> Result<usize>,
    tree: &mut dyn FnMut(u64, &mut [u8]) -> core::result::Result<(), E>,
) -> Result<usize> {
    let size = file.info.params.data_size();
    let offset = offset as u64;
    if offset >= size || buf.is_empty() {
        return Ok(0);
    }
    let bs = file.info.params.block_size as u64;
    let end = (offset + buf.len() as u64).min(size);
    let first = offset / bs;
    let last = (end - 1) / bs;
    let from = first * bs;
    let to = ((last + 1) * bs).min(size);
    let mut bytes = vec![0u8; (to - from) as usize];
    let mut got = 0usize;
    while got < bytes.len() {
        let n = data(from + got as u64, &mut bytes[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if got < bytes.len() {
        // The file is shorter than its descriptor says.
        return Err(FsError::DeviceError);
    }
    let mut verified = file.verified.lock();
    for index in first..=last {
        let at = ((index - first) * bs) as usize;
        let len = (bs.min(size - index * bs)) as usize;
        match file
            .info
            .verify_block(&mut verified, index, &bytes[at..at + len], &mut *tree)
        {
            Ok(()) => {}
            Err(VerifyError::Mismatch) => {
                warn!(
                    "{}: fs-verity: inode {} block {} does not match its Merkle tree",
                    what, ino, index
                );
                return Err(FsError::DeviceError);
            }
            Err(VerifyError::Read(e)) => {
                warn!("{}: fs-verity: inode {} Merkle tree: {:?}", what, ino, e);
                return Err(FsError::DeviceError);
            }
        }
    }
    let skip = (offset - from) as usize;
    let n = (end - offset) as usize;
    buf[..n].copy_from_slice(&bytes[skip..skip + n]);
    Ok(n)
}

/// A file of a filesystem with fs-verity, as the verity ioctls see it.
pub trait VerityTarget: Send + Sync {
    /// Whether the filesystem takes the verity ioctls at all
    /// (`EOPNOTSUPP` before anything else when not).
    fn supported(&self) -> LxResult<()> {
        Ok(())
    }
    /// The checked descriptor of a verity file, `None` for any other.
    fn info(&self) -> LxResult<Option<Arc<VerityFile>>>;
    /// Open files that may write it.
    fn writers(&self) -> usize;
    /// The filesystem block, in bits.
    fn block_bits(&self) -> u32;
    fn page_shift(&self) -> u32 {
        PAGE_SHIFT
    }
    /// `begin_enable_verity`, with the `IS_VERITY` check before it:
    /// `EEXIST` for a verity file, `EBUSY` while another enable runs, then
    /// whatever an earlier attempt left dropped.
    fn begin(&self, inode: &Arc<dyn INode>) -> LxResult<()>;
    /// The file's bytes (what the tree is built over).
    fn read_data(&self, offset: u64, buf: &mut [u8]) -> LxResult<usize>;
    /// `write_merkle_tree_block`.
    fn write_tree(&self, data_size: u64, pos: u64, block: &[u8]) -> LxResult<()>;
    /// `end_enable_verity` with a descriptor: the file verity from now on.
    fn finish(&self, desc: &[u8], info: Info) -> LxResult<()>;
    /// `rollback_verity`: the file as it was.
    fn rollback(&self);
    /// The tree's bytes at `pos` (`read_merkle_tree_page`).
    fn read_tree(&self, pos: u64, buf: &mut [u8]) -> LxResult<usize>;
}

/// The file behind `inode` as the verity ioctls see it, on a filesystem
/// that has verity.
pub fn verity_target(inode: &Arc<dyn INode>) -> Option<Box<dyn VerityTarget>> {
    if let Some(t) = super::btrfs_mount::verity::btrfs_verity_target(inode) {
        return Some(Box::new(t));
    }
    super::ext4_mount::ext4_verity_target(inode)
}

/// An open file that may write `inode` came and went
/// (`get_write_access` / `put_write_access`).
pub fn note_writer(inode: &dyn INode, opened: bool) {
    super::btrfs_mount::verity::note_writer(inode, opened);
    super::ext4_mount::ext4_note_writer(inode, opened);
}
