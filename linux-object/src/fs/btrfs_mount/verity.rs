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

use alloc::sync::Arc;

use btrfs::structs::INODE_RO_VERITY;
use btrfs::{Btrfs, VerityItems};
use fsverity::Info;
use rcore_fs::vfs::{INode, Result};

use super::{map_err, BtrfsMountFs, BtrfsMountINode};
use crate::error::{LxError, LxResult};
use crate::fs::verity_files::{VerityFile, VerityTarget, MERKLE_START_ALIGN};

pub(super) use crate::fs::verity_files::VerityFiles;

/// `MAX_LFS_FILESIZE`, btrfs's `s_maxbytes`.
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64;

/// What a `stat` of `ino` says about it (its flags): a verity file is
/// loaded the first time it is seen, as `fsverity_file_open` does.
pub(super) fn note_flags(
    v: &VerityFiles,
    fs: &mut Btrfs,
    ino: u64,
    size: u64,
    flags: u64,
) -> Result<()> {
    let bits = fs.sectorsize().trailing_zeros();
    v.note(
        ino,
        flags & INODE_RO_VERITY != 0,
        size,
        bits,
        "btrfs",
        || fs.verity_descriptor(ino).map_err(map_err),
    )
}

/// A read of a verity file, each block checked against its tree.
pub(super) fn read_verified(
    fs: &mut Btrfs,
    file: &VerityFile,
    ino: u64,
    offset: usize,
    buf: &mut [u8],
) -> Result<usize> {
    let fs = core::cell::RefCell::new(fs);
    crate::fs::verity_files::read_verified(
        file,
        "btrfs",
        ino,
        offset,
        buf,
        &mut |pos, out| fs.borrow_mut().read(ino, pos, out).map_err(map_err),
        &mut |pos: u64, out: &mut [u8]| -> btrfs::Result<()> {
            let n = fs
                .borrow_mut()
                .verity_read(ino, VerityItems::MerkleTree, pos, out)?;
            if n != out.len() {
                return Err(btrfs::Error::Corrupt("short Merkle tree"));
            }
            Ok(())
        },
    )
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
    i.fs.verity.note_writer(i.ino, opened);
}

impl VerityTarget for BtrfsVerity {
    /// The checked descriptor of a verity file, `None` for any other.
    fn info(&self) -> LxResult<Option<Arc<VerityFile>>> {
        let mut fs = self.fs.inner.lock();
        let st = fs.stat(self.ino).map_err(map_err)?;
        note_flags(&self.fs.verity, &mut fs, self.ino, st.size, st.flags)?;
        if let Some(e) = self.fs.verity.refused(self.ino) {
            return Err(e);
        }
        Ok(self.fs.verity.get(self.ino))
    }

    /// Open files that may write it.
    fn writers(&self) -> usize {
        self.fs.verity.writers(self.ino)
    }

    /// The filesystem block, in bits.
    fn block_bits(&self) -> u32 {
        self.fs.inner.lock().sectorsize().trailing_zeros()
    }

    /// `btrfs_begin_enable_verity`, with the `IS_VERITY` check before it:
    /// `EEXIST` for a verity file, `EBUSY` while another enable runs, then
    /// whatever an earlier attempt left dropped.
    fn begin(&self, inode: &Arc<dyn INode>) -> LxResult<()> {
        // What is still only in the page cache is hashed too.
        crate::fs::file::cache_flush(inode, 0, usize::MAX);
        let mut fs = self.fs.inner.lock();
        self.fs.flush_inode(&mut fs, self.ino)?;
        if fs.is_verity(self.ino).map_err(map_err)? {
            return Err(LxError::EEXIST);
        }
        self.fs.verity.start(self.ino)?;
        let dropped = fs
            .verity_drop(self.ino, VerityItems::Descriptor)
            .and_then(|_| fs.verity_drop(self.ino, VerityItems::MerkleTree));
        if let Err(e) = dropped {
            self.fs.verity.done(self.ino);
            return Err(map_err(e).into());
        }
        Ok(())
    }

    /// The file's bytes, as stored (what the tree is built over).
    fn read_data(&self, offset: u64, buf: &mut [u8]) -> LxResult<usize> {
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
    fn write_tree(&self, data_size: u64, pos: u64, block: &[u8]) -> LxResult<()> {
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
    fn finish(&self, desc: &[u8], info: Info) -> LxResult<()> {
        let res = {
            let mut fs = self.fs.inner.lock();
            fs.verity_finish(self.ino, desc).map_err(map_err)
        };
        self.fs.forget_flags(self.ino);
        match res {
            Ok(()) => {
                self.fs.verity.insert(self.ino, info, Ok(()));
                self.fs.verity.done(self.ino);
                Ok(())
            }
            Err(e) => {
                self.rollback();
                Err(e.into())
            }
        }
    }

    /// `rollback_verity`: the items dropped, the file as it was.
    fn rollback(&self) {
        {
            let mut fs = self.fs.inner.lock();
            for kind in [VerityItems::Descriptor, VerityItems::MerkleTree] {
                if let Err(e) = fs.verity_drop(self.ino, kind) {
                    warn!("btrfs: verity rollback of inode {}: {:?}", self.ino, e);
                }
            }
        }
        self.fs.verity.done(self.ino);
    }

    /// The tree's bytes at `pos` (`read_merkle_tree_page`).
    fn read_tree(&self, pos: u64, buf: &mut [u8]) -> LxResult<usize> {
        let mut fs = self.fs.inner.lock();
        fs.verity_read(self.ino, VerityItems::MerkleTree, pos, buf)
            .map_err(|e| map_err(e).into())
    }
}
