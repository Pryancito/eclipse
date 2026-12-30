//! fs-verity on a btrfs mount: what Linux's `fs/btrfs/verity.c` gives
//! `fs/verity`, over [`btrfs::verity`]'s items, and the check of every block
//! read from a verity file.
//!
//! The ioctls themselves (who may enable, which errno first) are the
//! syscall layer's (`linux-syscall`'s `file/verity.rs`); the tree, the
//! descriptor and the digests are `fsverity`'s. What is here is the state of
//! one mount: which files have verity (and their checked descriptors),
//! which are being enabled, and how many writers each file has, which is
//! what `deny_write_access` asks.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use core::sync::atomic::{AtomicBool, Ordering};

use btrfs::structs::INODE_RO_VERITY;
use btrfs::{Btrfs, VerityItems};
use fsverity::{Info, VerifiedBlocks, VerifyError};
use lock::Mutex;
use rcore_fs::vfs::{FsError, INode, Result};

use super::{map_err, BtrfsMountFs, BtrfsMountINode};
use crate::error::{LxError, LxResult};

/// `MAX_LFS_FILESIZE`, btrfs's `s_maxbytes`.
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64;
/// Where the tree is cached past EOF on Linux (`merkle_file_pos`): what a
/// tree has to fit under `s_maxbytes` with.
const MERKLE_START_ALIGN: u64 = 65536;
/// The page size fs-verity's limits are counted in.
const PAGE_SHIFT: u32 = 12;
/// Verified tree blocks kept per file.
const VERIFIED_KEPT: usize = 1 << 20;

/// One verity file of the mount.
pub struct VerityFile {
    pub info: Info,
    verified: Mutex<VerifiedBlocks>,
    /// What its signature check said when it was loaded
    /// (`fsverity_verify_signature`): an open fails with it.
    pub signature: LxResult<()>,
}

/// The verity state of one mount.
#[derive(Default)]
pub(super) struct VerityFiles {
    /// Some file of the mount has verity: until then a read pays one load.
    any: AtomicBool,
    files: Mutex<BTreeMap<u64, Arc<VerityFile>>>,
    enabling: Mutex<BTreeSet<u64>>,
    writers: Mutex<BTreeMap<u64, usize>>,
    /// Verity files whose descriptor was refused (`fsverity_create_info`
    /// failed): they do not open, with this error, and are never read
    /// unverified.
    refused: Mutex<BTreeMap<u64, LxError>>,
}

impl VerityFiles {
    pub(super) fn get(&self, ino: u64) -> Option<Arc<VerityFile>> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        self.files.lock().get(&ino).cloned()
    }

    /// What a `stat` of `ino` says about it (its flags): a verity file is
    /// loaded the first time it is seen, as `fsverity_file_open` does.
    pub(super) fn note_flags(&self, fs: &mut Btrfs, ino: u64, size: u64, flags: u64) -> Result<()> {
        if flags & INODE_RO_VERITY == 0 || self.get(ino).is_some() || self.refused(ino).is_some() {
            return Ok(());
        }
        let desc = fs.verity_descriptor(ino).map_err(map_err)?;
        let bits = fs.sectorsize().trailing_zeros();
        let info = match Info::from_descriptor(&desc, size, bits, PAGE_SHIFT) {
            Ok(i) => i,
            Err(e) => {
                warn!("btrfs: verity descriptor of inode {} refused: {:?}", ino, e);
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

    fn insert(&self, ino: u64, info: Info, signature: LxResult<()>) {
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
    pub(super) fn refused(&self, ino: u64) -> Option<LxError> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        self.refused.lock().get(&ino).copied()
    }

    /// Whether any verity file of the mount was seen.
    pub(super) fn seen_any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// The file is gone.
    pub(super) fn forget(&self, ino: u64) {
        if self.any.load(Ordering::Acquire) {
            self.files.lock().remove(&ino);
            self.refused.lock().remove(&ino);
        }
    }

    pub(super) fn enabling(&self, ino: u64) -> bool {
        self.enabling.lock().contains(&ino)
    }
}

/// A read of a verity file: whole tree blocks of data off the disk, each
/// checked, then the bytes asked for. A block that does not check is `EIO`
/// for the whole read, as Linux fails the folio.
pub(super) fn read_verified(
    fs: &mut Btrfs,
    file: &VerityFile,
    ino: u64,
    offset: usize,
    buf: &mut [u8],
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
    let mut data = vec![0u8; (to - from) as usize];
    let mut got = 0usize;
    while got < data.len() {
        let n = fs
            .read(ino, from + got as u64, &mut data[got..])
            .map_err(map_err)?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if got < data.len() {
        // The file is shorter than its descriptor says.
        return Err(FsError::DeviceError);
    }
    let mut verified = file.verified.lock();
    for index in first..=last {
        let at = ((index - first) * bs) as usize;
        let len = (bs.min(size - index * bs)) as usize;
        let mut read_tree = |pos: u64, out: &mut [u8]| -> btrfs::Result<()> {
            let n = fs.verity_read(ino, VerityItems::MerkleTree, pos, out)?;
            if n != out.len() {
                return Err(btrfs::Error::Corrupt("short Merkle tree"));
            }
            Ok(())
        };
        match file
            .info
            .verify_block(&mut verified, index, &data[at..at + len], &mut read_tree)
        {
            Ok(()) => {}
            Err(VerifyError::Mismatch) => {
                warn!(
                    "btrfs: fs-verity: inode {} block {} does not match its Merkle tree",
                    ino, index
                );
                return Err(FsError::DeviceError);
            }
            Err(VerifyError::Read(e)) => {
                warn!("btrfs: fs-verity: inode {} Merkle tree: {:?}", ino, e);
                return Err(FsError::DeviceError);
            }
        }
    }
    let skip = (offset - from) as usize;
    let n = (end - offset) as usize;
    buf[..n].copy_from_slice(&data[skip..skip + n]);
    Ok(n)
}

/// A file of a btrfs mount, as the verity ioctls see it.
pub struct BtrfsVerity {
    fs: Arc<BtrfsMountFs>,
    ino: u64,
}

/// The btrfs file behind `inode`, if it is one.
pub fn btrfs_verity_target(inode: &Arc<dyn INode>) -> Option<BtrfsVerity> {
    let i = inode.as_any_ref().downcast_ref::<BtrfsMountINode>()?;
    Some(BtrfsVerity {
        fs: i.fs.clone(),
        ino: i.ino,
    })
}

/// An open file of `inode` that may write it came and went
/// (`get_write_access` / `put_write_access`).
pub fn note_writer(inode: &dyn INode, opened: bool) {
    let Some(i) = inode.as_any_ref().downcast_ref::<BtrfsMountINode>() else {
        return;
    };
    let mut writers = i.fs.verity.writers.lock();
    let n = writers.entry(i.ino).or_insert(0);
    if opened {
        *n += 1;
    } else {
        *n = n.saturating_sub(1);
        if *n == 0 {
            writers.remove(&i.ino);
        }
    }
}

impl BtrfsVerity {
    /// The checked descriptor of a verity file, `None` for any other.
    pub fn info(&self) -> LxResult<Option<Arc<VerityFile>>> {
        let mut fs = self.fs.inner.lock();
        let st = fs.stat(self.ino).map_err(map_err)?;
        self.fs
            .verity
            .note_flags(&mut fs, self.ino, st.size, st.flags)?;
        if let Some(e) = self.fs.verity.refused(self.ino) {
            return Err(e);
        }
        Ok(self.fs.verity.get(self.ino))
    }

    /// Open files that may write it.
    pub fn writers(&self) -> usize {
        self.fs
            .verity
            .writers
            .lock()
            .get(&self.ino)
            .copied()
            .unwrap_or(0)
    }

    /// The filesystem block, in bits.
    pub fn block_bits(&self) -> u32 {
        self.fs.inner.lock().sectorsize().trailing_zeros()
    }

    pub fn page_shift(&self) -> u32 {
        PAGE_SHIFT
    }

    /// `btrfs_begin_enable_verity`, with the `IS_VERITY` check before it:
    /// `EEXIST` for a verity file, `EBUSY` while another enable runs, then
    /// whatever an earlier attempt left dropped.
    pub fn begin(&self, inode: &Arc<dyn INode>) -> LxResult<()> {
        // What is still only in the page cache is hashed too.
        crate::fs::file::cache_flush(inode, 0, usize::MAX);
        let mut fs = self.fs.inner.lock();
        self.fs.flush_inode(&mut fs, self.ino)?;
        if fs.is_verity(self.ino).map_err(map_err)? {
            return Err(LxError::EEXIST);
        }
        if !self.fs.verity.enabling.lock().insert(self.ino) {
            return Err(LxError::EBUSY);
        }
        let dropped = fs
            .verity_drop(self.ino, VerityItems::Descriptor)
            .and_then(|_| fs.verity_drop(self.ino, VerityItems::MerkleTree));
        if let Err(e) = dropped {
            self.fs.verity.enabling.lock().remove(&self.ino);
            return Err(map_err(e).into());
        }
        Ok(())
    }

    /// The file's bytes, as stored (what the tree is built over).
    pub fn read_data(&self, offset: u64, buf: &mut [u8]) -> LxResult<usize> {
        let mut fs = self.fs.inner.lock();
        let mut got = 0;
        while got < buf.len() {
            let n = fs
                .read(self.ino, offset + got as u64, &mut buf[got..])
                .map_err(map_err)?;
            if n == 0 {
                break;
            }
            got += n;
        }
        Ok(got)
    }

    /// `btrfs_write_merkle_tree_block`: `EFBIG` for a block that would end
    /// past `s_maxbytes` once the tree is put after the data.
    pub fn write_tree(&self, data_size: u64, pos: u64, block: &[u8]) -> LxResult<()> {
        let merkle_pos = data_size
            .checked_next_multiple_of(MERKLE_START_ALIGN)
            .filter(|&p| p <= MAX_FILE_SIZE)
            .ok_or(LxError::EFBIG)?;
        let room = MAX_FILE_SIZE
            .checked_sub(pos)
            .and_then(|r| r.checked_sub(block.len() as u64));
        if room.is_none_or(|r| merkle_pos > r) {
            return Err(LxError::EFBIG);
        }
        let mut fs = self.fs.inner.lock();
        fs.verity_write(self.ino, VerityItems::MerkleTree, pos, block)
            .map_err(|e| map_err(e).into())
    }

    /// `btrfs_end_enable_verity` with a descriptor: in place, and the file
    /// verity from now on.
    pub fn finish(&self, desc: &[u8], info: Info) -> LxResult<()> {
        let res = {
            let mut fs = self.fs.inner.lock();
            fs.verity_finish(self.ino, desc).map_err(map_err)
        };
        self.fs.forget_flags(self.ino);
        match res {
            Ok(()) => {
                self.fs.verity.insert(self.ino, info, Ok(()));
                self.fs.verity.enabling.lock().remove(&self.ino);
                Ok(())
            }
            Err(e) => {
                self.rollback();
                Err(e.into())
            }
        }
    }

    /// `rollback_verity`: the items dropped, the file as it was.
    pub fn rollback(&self) {
        {
            let mut fs = self.fs.inner.lock();
            for kind in [VerityItems::Descriptor, VerityItems::MerkleTree] {
                if let Err(e) = fs.verity_drop(self.ino, kind) {
                    warn!("btrfs: verity rollback of inode {}: {:?}", self.ino, e);
                }
            }
        }
        self.fs.verity.enabling.lock().remove(&self.ino);
    }

    /// The tree's bytes at `pos` (`read_merkle_tree_page`).
    pub fn read_tree(&self, pos: u64, buf: &mut [u8]) -> LxResult<usize> {
        let mut fs = self.fs.inner.lock();
        fs.verity_read(self.ino, VerityItems::MerkleTree, pos, buf)
            .map_err(|e| map_err(e).into())
    }
}
