//! The FUSE wire, as `include/uapi/linux/fuse.h` lays it out: what the
//! kernel writes to `/dev/fuse` and what the server writes back. Every
//! number is little-endian, every struct is packed the way the C header
//! packs it (no implicit padding: each has its padding fields spelled out).

use alloc::vec::Vec;
use core::convert::TryInto;

/// The protocol this kernel speaks: 7.41. A server that answers `INIT` with
/// a lower minor is spoken to at its minor where the layouts differ.
pub const KERNEL_VERSION: u32 = 7;
pub const KERNEL_MINOR_VERSION: u32 = 41;

/// The root's node id, which no `LOOKUP` may answer.
pub const ROOT_ID: u64 = 1;

/// The least buffer a server may read a request into
/// (`FUSE_MIN_READ_BUFFER`): a read with less is `EINVAL`.
pub const MIN_READ_BUFFER: usize = 8192;

/// The bit of `unique` that marks an `INTERRUPT` (`FUSE_INT_REQ_BIT`); the
/// requests' own ids step by two, so theirs is always clear.
pub const INT_REQ_BIT: u64 = 1;

pub const IN_HEADER: usize = 40;
pub const OUT_HEADER: usize = 16;
pub const ATTR_LEN: usize = 88;
pub const ENTRY_OUT: usize = 40 + ATTR_LEN;
pub const ATTR_OUT: usize = 16 + ATTR_LEN;
pub const OPEN_OUT: usize = 16;
pub const KSTATFS: usize = 80;
pub const INIT_IN: usize = 64;
pub const READ_IN: usize = 40;
pub const WRITE_IN: usize = 40;
pub const SETATTR_IN: usize = 88;

// Opcodes.
pub const LOOKUP: u32 = 1;
pub const FORGET: u32 = 2;
pub const GETATTR: u32 = 3;
pub const SETATTR: u32 = 4;
pub const READLINK: u32 = 5;
pub const SYMLINK: u32 = 6;
pub const MKNOD: u32 = 8;
pub const MKDIR: u32 = 9;
pub const UNLINK: u32 = 10;
pub const RMDIR: u32 = 11;
pub const RENAME: u32 = 12;
pub const LINK: u32 = 13;
pub const OPEN: u32 = 14;
pub const READ: u32 = 15;
pub const WRITE: u32 = 16;
pub const STATFS: u32 = 17;
pub const RELEASE: u32 = 18;
pub const FSYNC: u32 = 20;
pub const SETXATTR: u32 = 21;
pub const GETXATTR: u32 = 22;
pub const LISTXATTR: u32 = 23;
pub const REMOVEXATTR: u32 = 24;
pub const FLUSH: u32 = 25;
pub const INIT: u32 = 26;
pub const OPENDIR: u32 = 27;
pub const READDIR: u32 = 28;
pub const RELEASEDIR: u32 = 29;
pub const FSYNCDIR: u32 = 30;
pub const ACCESS: u32 = 34;
pub const CREATE: u32 = 35;
pub const INTERRUPT: u32 = 36;
pub const DESTROY: u32 = 38;
pub const BATCH_FORGET: u32 = 42;
pub const FALLOCATE: u32 = 43;
pub const RENAME2: u32 = 45;
pub const LSEEK: u32 = 46;

// `INIT` flags this kernel offers and understands.
pub const ASYNC_READ: u32 = 1 << 0;
pub const ATOMIC_O_TRUNC: u32 = 1 << 3;
pub const BIG_WRITES: u32 = 1 << 5;
pub const DONT_MASK: u32 = 1 << 6;
pub const ASYNC_DIO: u32 = 1 << 15;
pub const NO_OPEN_SUPPORT: u32 = 1 << 17;
pub const PARALLEL_DIROPS: u32 = 1 << 18;
pub const MAX_PAGES: u32 = 1 << 22;
pub const NO_OPENDIR_SUPPORT: u32 = 1 << 24;
pub const INIT_EXT: u32 = 1 << 30;

// `fuse_open_out.open_flags`.
pub const FOPEN_DIRECT_IO: u32 = 1 << 0;
pub const FOPEN_NONSEEKABLE: u32 = 1 << 2;

// `fuse_setattr_in.valid`.
pub const FATTR_MODE: u32 = 1 << 0;
pub const FATTR_UID: u32 = 1 << 1;
pub const FATTR_GID: u32 = 1 << 2;
pub const FATTR_SIZE: u32 = 1 << 3;
pub const FATTR_ATIME: u32 = 1 << 4;
pub const FATTR_MTIME: u32 = 1 << 5;
pub const FATTR_FH: u32 = 1 << 6;
pub const FATTR_CTIME: u32 = 1 << 10;

/// `fuse_getattr_in.getattr_flags`: `fh` names the open file asked about.
pub const GETATTR_FH: u32 = 1;
/// `fuse_release_in.release_flags`: the lock owner is set; `flush` too.
pub const RELEASE_FLUSH: u32 = 1;

/// `FUSE_DEV_IOC_CLONE`: `_IOR(229, 0, uint32_t)`.
pub const DEV_IOC_CLONE: u32 = 0x8004_e500;

/// The header of each request.
#[derive(Clone, Copy, Debug, Default)]
pub struct InHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub nodeid: u64,
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
}

impl InHeader {
    pub fn put(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.opcode.to_le_bytes());
        out.extend_from_slice(&self.unique.to_le_bytes());
        out.extend_from_slice(&self.nodeid.to_le_bytes());
        out.extend_from_slice(&self.uid.to_le_bytes());
        out.extend_from_slice(&self.gid.to_le_bytes());
        out.extend_from_slice(&self.pid.to_le_bytes());
        // total_extlen, padding
        out.extend_from_slice(&[0; 4]);
    }
}

/// The header of each reply.
#[derive(Clone, Copy, Debug)]
pub struct OutHeader {
    pub len: u32,
    pub error: i32,
    pub unique: u64,
}

impl OutHeader {
    pub fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            len: u32_at(b, 0)?,
            error: u32_at(b, 4)? as i32,
            unique: u64_at(b, 8)?,
        })
    }
}

pub fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

pub fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

pub fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

/// A request body, built a field at a time.
#[derive(Default)]
pub struct Body(pub Vec<u8>);

impl Body {
    pub fn new() -> Self {
        Self(Vec::new())
    }
    pub fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    /// A name, with the NUL the server looks for after it.
    pub fn name(mut self, name: &str) -> Self {
        self.0.extend_from_slice(name.as_bytes());
        self.0.push(0);
        self
    }
    pub fn bytes(mut self, b: &[u8]) -> Self {
        self.0.extend_from_slice(b);
        self
    }
    pub fn zeros(mut self, n: usize) -> Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }
}

/// `struct fuse_attr`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

impl Attr {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < ATTR_LEN {
            return None;
        }
        Some(Self {
            ino: u64_at(b, 0)?,
            size: u64_at(b, 8)?,
            blocks: u64_at(b, 16)?,
            atime: u64_at(b, 24)?,
            mtime: u64_at(b, 32)?,
            ctime: u64_at(b, 40)?,
            atimensec: u32_at(b, 48)?,
            mtimensec: u32_at(b, 52)?,
            ctimensec: u32_at(b, 56)?,
            mode: u32_at(b, 60)?,
            nlink: u32_at(b, 64)?,
            uid: u32_at(b, 68)?,
            gid: u32_at(b, 72)?,
            rdev: u32_at(b, 76)?,
            blksize: u32_at(b, 80)?,
        })
    }

    /// `fuse_invalid_attr`: a type the kernel does not know, or a size past
    /// what a file offset can say.
    pub fn invalid(&self) -> bool {
        !valid_type(self.mode) || self.size > i64::MAX as u64
    }
}

/// `fuse_valid_type`.
pub fn valid_type(mode: u32) -> bool {
    matches!(
        mode & 0o170000,
        0o100000 | 0o040000 | 0o120000 | 0o020000 | 0o060000 | 0o010000 | 0o140000
    )
}

/// `struct fuse_entry_out`.
#[derive(Clone, Copy, Debug, Default)]
pub struct EntryOut {
    pub nodeid: u64,
    pub generation: u64,
    pub entry_valid: u64,
    pub attr_valid: u64,
    pub entry_valid_nsec: u32,
    pub attr_valid_nsec: u32,
    pub attr: Attr,
}

impl EntryOut {
    pub fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            nodeid: u64_at(b, 0)?,
            generation: u64_at(b, 8)?,
            entry_valid: u64_at(b, 16)?,
            attr_valid: u64_at(b, 24)?,
            entry_valid_nsec: u32_at(b, 32)?,
            attr_valid_nsec: u32_at(b, 36)?,
            attr: Attr::parse(b.get(40..)?)?,
        })
    }
}

/// `struct fuse_attr_out`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AttrOut {
    pub attr_valid: u64,
    pub attr_valid_nsec: u32,
    pub attr: Attr,
}

impl AttrOut {
    pub fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            attr_valid: u64_at(b, 0)?,
            attr_valid_nsec: u32_at(b, 8)?,
            attr: Attr::parse(b.get(16..)?)?,
        })
    }
}

/// `struct fuse_open_out`.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOut {
    pub fh: u64,
    pub open_flags: u32,
}

impl OpenOut {
    pub fn parse(b: &[u8]) -> Option<Self> {
        Some(Self {
            fh: u64_at(b, 0)?,
            open_flags: u32_at(b, 8)?,
        })
    }
}

/// A validity in seconds and nanoseconds, as milliseconds from now; a
/// huge one is forever.
pub fn valid_ms(sec: u64, nsec: u32) -> u64 {
    sec.saturating_mul(1000)
        .saturating_add((nsec.min(999_999_999) / 1_000_000) as u64)
}

/// A name the server may be asked about: what `fuse_lookup` refuses with
/// `ENAMETOOLONG` (`FUSE_NAME_MAX`) is longer than 1024 bytes.
pub const NAME_MAX: usize = 1024;

/// `fuse_dirent`: the entries of a `READDIR` reply, each padded to eight.
pub fn dirents(b: &[u8]) -> Vec<(u64, u64, u32, &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 24 <= b.len() {
        let (Some(ino), Some(off), Some(namelen), Some(typ)) = (
            u64_at(b, at),
            u64_at(b, at + 8),
            u32_at(b, at + 16),
            u32_at(b, at + 20),
        ) else {
            break;
        };
        let namelen = namelen as usize;
        if namelen == 0 || namelen > NAME_MAX || at + 24 + namelen > b.len() {
            break;
        }
        out.push((ino, off, typ, &b[at + 24..at + 24 + namelen]));
        at += (24 + namelen + 7) & !7;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_is_forty_bytes() {
        let mut v = Vec::new();
        InHeader {
            len: 40,
            opcode: GETATTR,
            unique: 2,
            nodeid: 1,
            uid: 3,
            gid: 4,
            pid: 5,
        }
        .put(&mut v);
        assert_eq!(v.len(), IN_HEADER);
        assert_eq!(u32_at(&v, 4), Some(GETATTR));
        assert_eq!(u64_at(&v, 16), Some(1));
        assert_eq!(u32_at(&v, 32), Some(5));
    }

    #[test]
    fn an_entry_reply_carries_its_attributes_after_forty_bytes() {
        let mut b = alloc::vec![0u8; ENTRY_OUT];
        b[0..8].copy_from_slice(&7u64.to_le_bytes());
        b[40..48].copy_from_slice(&42u64.to_le_bytes());
        b[40 + 60..40 + 64].copy_from_slice(&0o100644u32.to_le_bytes());
        let e = EntryOut::parse(&b).unwrap();
        assert_eq!(e.nodeid, 7);
        assert_eq!(e.attr.ino, 42);
        assert!(!e.attr.invalid());
        assert!(EntryOut::parse(&b[..ENTRY_OUT - 1]).is_none());
    }

    #[test]
    fn a_mode_of_no_type_is_invalid() {
        assert!(Attr::default().invalid());
        assert!(valid_type(0o040755));
        assert!(!valid_type(0o000755));
    }

    #[test]
    fn dirents_are_padded_to_eight() {
        let mut b = Vec::new();
        for (ino, name) in [(5u64, "ab"), (6, "cdefghijk")] {
            b.extend_from_slice(&ino.to_le_bytes());
            b.extend_from_slice(&ino.to_le_bytes());
            b.extend_from_slice(&(name.len() as u32).to_le_bytes());
            b.extend_from_slice(&8u32.to_le_bytes());
            b.extend_from_slice(name.as_bytes());
            while b.len() % 8 != 0 {
                b.push(0);
            }
        }
        let d = dirents(&b);
        assert_eq!(d.len(), 2);
        assert_eq!(d[1].3, b"cdefghijk");
    }
}
