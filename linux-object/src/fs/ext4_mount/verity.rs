//! fs-verity on an ext4 mount: what Linux's `fs/ext4/verity.c` gives
//! `fs/verity`, over [`ext4::verity`]'s layout (the tree and descriptor in
//! the file's blocks past its end), and the check of every block read
//! from a verity file. The metadata of an encrypted file is encrypted with
//! its key, as its data is.

use alloc::boxed::Box;
use alloc::sync::Arc;

use ext4::layout::FL_VERITY;
use ext4::verity::metadata_pos;
use ext4::Ext4;
use fsverity::Info;
use rcore_fs::vfs::{FsError, INode, Result};

use super::crypt::with_blocks;
use super::{map_err, Ext4MountFs, Ext4MountINode};
use crate::error::{LxError, LxResult};
use crate::fs::verity_files::{VerityFile, VerityTarget};

/// `f` over the blocks of `ino`, with its cipher when it is encrypted
/// (`ENOKEY` without its key).
pub(super) fn with_crypt<R>(
    mount: &Ext4MountFs,
    fs: &mut Ext4,
    ino: u64,
    f: impl FnOnce(&mut Ext4, Option<&ext4::Crypt>) -> R,
) -> Result<R> {
    match mount.crypt_of(fs, ino)?.need_key()? {
        None => Ok(f(fs, None)),
        Some(u) => {
            let bb = fs.block_size().trailing_zeros() as u8;
            Ok(with_blocks(&u, bb, |c| f(fs, Some(c))))
        }
    }
}

impl Ext4MountFs {
    /// The verity file `ino` (of `flags`), loaded the first time it is seen.
    pub(super) fn verity_file(
        &self,
        fs: &mut Ext4,
        ino: u64,
        flags: u32,
    ) -> Result<Option<Arc<VerityFile>>> {
        if flags & FL_VERITY == 0 {
            return Ok(None);
        }
        let size = fs.stat(ino).map_err(map_err)?.size;
        let bits = fs.block_size().trailing_zeros();
        self.verity.note(ino, true, size, bits, "ext4", || {
            with_crypt(self, fs, ino, |fs, c| fs.verity_descriptor(ino, c))?.map_err(map_err)
        })?;
        if self.verity.refused(ino).is_some() {
            return Err(FsError::DeviceError);
        }
        Ok(self.verity.get(ino))
    }

    /// A read of the verity file `ino`, each block checked against its tree.
    pub(super) fn read_verity(
        &self,
        fs: &mut Ext4,
        file: &VerityFile,
        ino: u64,
        offset: usize,
        buf: &mut [u8],
    ) -> Result<usize> {
        let size = file.info.params.data_size();
        let at = metadata_pos(size);
        with_crypt(self, fs, ino, |fs, c| {
            let fs = core::cell::RefCell::new(fs);
            crate::fs::verity_files::read_verified(
                file,
                "ext4",
                ino,
                offset,
                buf,
                &mut |pos, out| {
                    let mut fs = fs.borrow_mut();
                    match c {
                        None => fs.read(ino, pos, out),
                        Some(c) => fs.read_crypt(ino, pos, out, c),
                    }
                    .map_err(map_err)
                },
                &mut |pos: u64, out: &mut [u8]| fs.borrow_mut().verity_read(ino, at + pos, out, c),
            )
        })?
    }
}

/// A file of an ext4 mount, as the verity ioctls see it.
pub struct Ext4Verity {
    fs: Arc<Ext4MountFs>,
    ino: u64,
}

/// The ext4 file behind `inode`, if it is one.
pub fn ext4_verity_target(inode: &Arc<dyn INode>) -> Option<Box<dyn VerityTarget>> {
    let i = inode.as_any_ref().downcast_ref::<Ext4MountINode>()?;
    Some(Box::new(Ext4Verity {
        fs: i.fs.clone(),
        ino: i.ino,
    }))
}

/// An open file that may write `inode` came and went.
pub fn ext4_note_writer(inode: &dyn INode, opened: bool) {
    if let Some(i) = inode.as_any_ref().downcast_ref::<Ext4MountINode>() {
        i.fs.verity.note_writer(i.ino, opened);
    }
}

impl Ext4Verity {
    fn lock(&self) -> Result<impl core::ops::DerefMut<Target = Ext4> + '_> {
        let fs = self.fs.locked();
        self.fs.up()?;
        Ok(fs)
    }

    fn size(&self, fs: &mut Ext4) -> Result<u64> {
        Ok(fs.stat(self.ino).map_err(map_err)?.size)
    }
}

impl VerityTarget for Ext4Verity {
    /// `EOPNOTSUPP` on a volume without the `verity` feature (`ext4_ioctl`).
    fn supported(&self) -> LxResult<()> {
        if self.fs.locked().has_feature_verity() {
            Ok(())
        } else {
            Err(LxError::EOPNOTSUPP)
        }
    }

    fn info(&self) -> LxResult<Option<Arc<VerityFile>>> {
        let mut fs = self.lock()?;
        let flags = fs.inode_flags(self.ino).map_err(map_err)?;
        if flags & FL_VERITY != 0 {
            if let Some(e) = self.fs.verity.refused(self.ino) {
                return Err(e);
            }
        }
        Ok(self.fs.verity_file(&mut fs, self.ino, flags)?)
    }

    fn writers(&self) -> usize {
        self.fs.verity.writers(self.ino)
    }

    fn block_bits(&self) -> u32 {
        self.fs.locked().block_size().trailing_zeros()
    }

    /// `ext4_begin_enable_verity`: no blocks left past the end.
    fn begin(&self, inode: &Arc<dyn INode>) -> LxResult<()> {
        crate::fs::file::cache_flush(inode, 0, usize::MAX);
        let mut fs = self.lock()?;
        if fs.is_verity(self.ino).map_err(map_err)? {
            return Err(LxError::EEXIST);
        }
        // An encrypted file is hashed in plaintext, and its tree encrypted:
        // both need its key.
        self.fs.crypt_of(&mut fs, self.ino)?.need_key()?;
        self.fs.verity.start(self.ino)?;
        if let Err(e) = fs.verity_drop(self.ino) {
            self.fs.verity.done(self.ino);
            return Err(map_err(e).into());
        }
        Ok(())
    }

    fn read_data(&self, offset: u64, buf: &mut [u8]) -> LxResult<usize> {
        let mut fs = self.lock()?;
        let mut got = 0;
        while got < buf.len() {
            let n = with_crypt(&self.fs, &mut fs, self.ino, |fs, c| match c {
                None => fs.read(self.ino, offset + got as u64, &mut buf[got..]),
                Some(c) => fs.read_crypt(self.ino, offset + got as u64, &mut buf[got..], c),
            })?
            .map_err(map_err)?;
            if n == 0 {
                break;
            }
            got += n;
        }
        Ok(got)
    }

    /// `ext4_write_merkle_tree_block`: `EFBIG` past `s_maxbytes`.
    fn write_tree(&self, data_size: u64, pos: u64, block: &[u8]) -> LxResult<()> {
        let mut fs = self.lock()?;
        let at = metadata_pos(data_size)
            .checked_add(pos)
            .and_then(|p| p.checked_add(block.len() as u64))
            .filter(|&end| end <= fs.max_file_size())
            .ok_or(LxError::EFBIG)?;
        let at = at - block.len() as u64;
        with_crypt(&self.fs, &mut fs, self.ino, |fs, c| {
            fs.verity_write(self.ino, at, block, c)
        })?
        .map_err(|e| map_err(e).into())
    }

    fn finish(&self, desc: &[u8], info: Info) -> LxResult<()> {
        let tree = info.params.tree_size;
        let res = {
            let mut fs = self.lock()?;
            with_crypt(&self.fs, &mut fs, self.ino, |fs, c| {
                fs.verity_finish(self.ino, tree, desc, c)
            })?
            .map_err(map_err)
        };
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

    fn rollback(&self) {
        {
            let mut fs = self.fs.locked();
            if let Err(e) = fs.verity_drop(self.ino) {
                warn!("ext4: verity rollback of inode {}: {:?}", self.ino, e);
            }
        }
        self.fs.verity.done(self.ino);
    }

    fn read_tree(&self, pos: u64, buf: &mut [u8]) -> LxResult<usize> {
        let mut fs = self.lock()?;
        let at = metadata_pos(self.size(&mut fs)?) + pos;
        with_crypt(&self.fs, &mut fs, self.ino, |fs, c| {
            fs.verity_read(self.ino, at, buf, c)
        })?
        .map_err(map_err)?;
        Ok(buf.len())
    }
}
