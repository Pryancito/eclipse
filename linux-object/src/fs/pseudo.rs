//! Pseudo file system INode

use alloc::vec::Vec;
use core::any::Any;

use rcore_fs::vfs::*;

/// Pseudo INode struct
pub struct Pseudo {
    content: Vec<u8>,
    type_: FileType,
    dev: usize,
}

impl Pseudo {
    /// create a Pseudo INode
    ///
    /// A link's text is a pathname, and is kept as the bytes it stands for
    /// (`path_to_bytes`): `/proc/<pid>/cwd`, `exe` and `fd/N` of a file with
    /// a name that is not UTF-8 read back as that name's bytes, and the walk
    /// that follows them reads them back into the same `str`.
    pub fn new(s: &str, type_: FileType) -> Self {
        let bytes = if type_ == FileType::SymLink {
            kernel_hal::user_path::path_to_bytes(s).into_owned()
        } else {
            Vec::from(s.as_bytes())
        };
        Self::new_bytes(bytes, type_)
    }

    /// create a Pseudo INode with binary content
    pub fn new_bytes(content: Vec<u8>, type_: FileType) -> Self {
        Pseudo {
            content,
            type_,
            dev: 0,
        }
    }

    /// This node, reporting `dev` as the device it is on: the one of the
    /// filesystem it was put in.
    pub fn on(self, dev: usize) -> Self {
        Pseudo { dev, ..self }
    }
}

impl INode for Pseudo {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        if offset >= self.content.len() {
            return Ok(0);
        }
        let len = (self.content.len() - offset).min(buf.len());
        buf[..len].copy_from_slice(&self.content[offset..offset + len]);
        Ok(len)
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
        Ok(Metadata {
            dev: self.dev,
            inode: 0,
            size: self.content.len(),
            blk_size: 0,
            blocks: 0,
            atime: Timespec { sec: 0, nsec: 0 },
            mtime: Timespec { sec: 0, nsec: 0 },
            ctime: Timespec { sec: 0, nsec: 0 },
            type_: self.type_,
            mode: match self.type_ {
                FileType::Dir => 0o555,
                FileType::SymLink => 0o777,
                _ => 0o444,
            },
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        })
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}
