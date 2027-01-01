//! What `mkfs.eclipsefs` and `fsck.eclipsefs` share: the device they open
//! (an image file or a block device, read with `pread` and written with
//! `pwrite`, no cache of their own) and how they read their arguments.
//!
//! Both are the tools a Linux system has for its own filesystems
//! (`mkfs.ext4`, `fsck.ext4`), so `mkfs -t eclipsefs` and
//! `fsck -t eclipsefs` find them, and so do test suites such as xfstests,
//! which format and check the disk around every test.

use eclipsefs::device::BlockDevice;
use eclipsefs::{Error, Result};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// An image file or a block device. `size` may be less than the device
/// (`mkfs.eclipsefs DEVICE SIZE`): the filesystem then uses only its start.
pub struct Device {
    file: File,
    size: u64,
}

impl Device {
    pub fn open(path: &Path, writable: bool) -> std::io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        // `metadata().len()` is 0 for a block device; its end is right for both.
        let size = file.seek(SeekFrom::End(0))?;
        Ok(Self { file, size })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Use only the first `size` bytes; refuses a size past the end.
    pub fn limit(&mut self, size: u64) -> bool {
        if size > self.size {
            return false;
        }
        self.size = size;
        true
    }
}

impl BlockDevice for Device {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .map_or(true, |end| end > self.size)
        {
            return Err(Error::Io);
        }
        self.file.read_exact_at(buf, offset).map_err(|_| Error::Io)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if offset
            .checked_add(buf.len() as u64)
            .map_or(true, |end| end > self.size)
        {
            return Err(Error::Io);
        }
        self.file.write_all_at(buf, offset).map_err(|_| Error::Io)
    }
    fn sync(&self) -> Result<()> {
        self.file.sync_all().map_err(|_| Error::Io)
    }
    fn size(&self) -> u64 {
        self.size
    }
}

/// A size as `mkfs` takes it: a number of KiB (as `mkfs.ext4 DEVICE
/// fs-size`), or bytes with a suffix k, m, g, t (powers of 1024).
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().last()? {
        (i, c) if c.is_ascii_alphabetic() => {
            let mult = match c.to_ascii_lowercase() {
                'b' => 1,
                'k' => 1 << 10,
                'm' => 1 << 20,
                'g' => 1 << 30,
                't' => 1 << 40,
                _ => return None,
            };
            (&s[..i], mult)
        }
        _ => (s, 1 << 10),
    };
    num.parse::<u64>().ok()?.checked_mul(mult)
}

/// A UUID written as `uuidgen` writes it (hyphens optional).
pub fn parse_uuid(s: &str) -> Option<[u8; 16]> {
    let hex: Vec<u8> = s.bytes().filter(|&b| b != b'-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, pair) in hex.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

/// A random version-4 UUID, from the kernel's random numbers.
pub fn random_uuid() -> [u8; 16] {
    let mut u = [0u8; 16];
    let mut filled = false;
    if let Ok(f) = File::open("/dev/urandom") {
        filled = f.read_exact_at(&mut u, 0).is_ok();
    }
    if !filled {
        // No /dev/urandom (a bare rescue shell): the clock and our pid,
        // enough to tell two filesystems apart.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        u[..8].copy_from_slice(&(now.as_nanos() as u64).to_le_bytes());
        u[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    }
    u[6] = (u[6] & 0x0f) | 0x40;
    u[8] = (u[8] & 0x3f) | 0x80;
    u
}

pub fn error_text(e: &Error) -> String {
    match e {
        Error::Io => "input/output error".into(),
        Error::BadSuperblock => "no EclipseFS superblock".into(),
        Error::Corrupt(what) => format!("corrupt: {what}"),
        Error::Unsupported(what) => format!("unsupported: {what}"),
        Error::NoSpace => "the device is too small".into(),
        Error::Invalid => "invalid argument".into(),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_kib_unless_a_suffix_says_otherwise() {
        assert_eq!(parse_size("1024"), Some(1 << 20));
        assert_eq!(parse_size("64m"), Some(64 << 20));
        assert_eq!(parse_size("2G"), Some(2 << 30));
        assert_eq!(parse_size("512b"), Some(512));
        assert_eq!(parse_size("12x"), None);
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("99999999999999999999t"), None);
    }

    #[test]
    fn uuids_parse_with_or_without_hyphens() {
        let u = parse_uuid("0123456789abcdef0123456789ABCDEF").unwrap();
        assert_eq!(u[0], 0x01);
        assert_eq!(u[15], 0xef);
        assert_eq!(parse_uuid("01234567-89ab-cdef-0123-456789abcdef"), Some(u));
        assert_eq!(parse_uuid("0123"), None);
        assert_eq!(parse_uuid("zz23456789abcdef0123456789abcdef"), None);
    }

    #[test]
    fn random_uuids_are_version_4() {
        let u = random_uuid();
        assert_eq!(u[6] >> 4, 4);
        assert_eq!(u[8] >> 6, 2);
        assert_ne!(random_uuid(), u);
    }

    #[test]
    fn the_device_refuses_io_past_its_limit() {
        let dir = std::env::temp_dir().join(format!("progs-dev-{}", std::process::id()));
        std::fs::write(&dir, vec![0u8; 8192]).unwrap();
        let mut d = Device::open(&dir, true).unwrap();
        assert_eq!(d.size(), 8192);
        assert!(!d.limit(8193));
        assert!(d.limit(4096));
        let mut b = [0u8; 16];
        assert!(d.read_at(4080, &mut b).is_ok());
        assert_eq!(d.read_at(4090, &mut b), Err(Error::Io));
        assert_eq!(d.write_at(u64::MAX, &b), Err(Error::Io));
        std::fs::remove_file(&dir).unwrap();
    }
}

/// The filesystem `mkfs.eclipsefs` would overwrite on a device whose first
/// 68 KiB are `head` (as `mkfs.xfs` and `mkfs.btrfs` look before they
/// write, and refuse without `-f`: generic/740), by the magic numbers of
/// the formats a disk here is likely to hold. `None` for a blank or
/// unknown start.
pub fn existing_filesystem(head: &[u8]) -> Option<&'static str> {
    let at = |off: usize, magic: &[u8]| head.get(off..off + magic.len()) == Some(magic);
    if at(0, eclipsefs::format::MAGIC) {
        return Some("eclipsefs");
    }
    if at(1080, &[0x53, 0xef]) {
        return Some("ext2/ext3/ext4");
    }
    if at(65536 + 64, b"_BHRfS_M") {
        return Some("btrfs");
    }
    if at(0, b"XFSB") {
        return Some("xfs");
    }
    if at(3, b"NTFS    ") {
        return Some("ntfs");
    }
    if at(510, &[0x55, 0xaa]) && (at(54, b"FAT") || at(82, b"FAT32")) {
        return Some("vfat");
    }
    if at(4096 - 10, b"SWAPSPACE2") || at(4096 - 10, b"SWAP-SPACE") {
        return Some("swap");
    }
    None
}

/// What [`existing_filesystem`] looks at: the first 68 KiB of `dev`, or
/// what there is of them; the read error of a device that cannot be read.
pub fn device_head(dev: &dyn BlockDevice) -> Result<Vec<u8>> {
    let len = (68u64 << 10).min(dev.size()) as usize;
    let mut head = vec![0u8; len];
    // A device that cannot be read is not a blank one: a formatter that
    // took it for one would write over whatever it holds.
    dev.read_at(0, &mut head)?;
    Ok(head)
}

#[cfg(test)]
mod existing_tests {
    use super::{device_head, existing_filesystem};
    use eclipsefs::device::BlockDevice;
    use eclipsefs::{Error, Result};

    /// A disk whose reads all fail.
    struct Unreadable;

    impl BlockDevice for Unreadable {
        fn read_at(&self, _: u64, _: &mut [u8]) -> Result<()> {
            Err(Error::Io)
        }
        fn write_at(&self, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn sync(&self) -> Result<()> {
            Ok(())
        }
        fn size(&self) -> u64 {
            1 << 30
        }
    }

    /// A disk that cannot be read is not taken for a blank one, which
    /// mkfs would write over without `-f`.
    #[test]
    fn an_unreadable_disk_is_an_error_not_a_blank_one() {
        assert_eq!(device_head(&Unreadable).err(), Some(Error::Io));
    }

    fn with(off: usize, magic: &[u8]) -> Vec<u8> {
        let mut head = vec![0u8; 68 << 10];
        head[off..off + magic.len()].copy_from_slice(magic);
        head
    }

    #[test]
    fn the_filesystems_a_disk_may_hold_are_told_apart_from_a_blank_one() {
        assert_eq!(existing_filesystem(&vec![0u8; 68 << 10]), None);
        assert_eq!(existing_filesystem(&[]), None);
        assert_eq!(
            existing_filesystem(&with(1080, &[0x53, 0xef])),
            Some("ext2/ext3/ext4")
        );
        assert_eq!(
            existing_filesystem(&with(65600, b"_BHRfS_M")),
            Some("btrfs")
        );
        assert_eq!(existing_filesystem(&with(0, b"XFSB")), Some("xfs"));
        assert_eq!(
            existing_filesystem(&with(0, b"ECLIPSEFS")),
            Some("eclipsefs")
        );
        let mut fat = with(510, &[0x55, 0xaa]);
        fat[82..87].copy_from_slice(b"FAT32");
        assert_eq!(existing_filesystem(&fat), Some("vfat"));
        // A boot signature alone (an MBR) is not a filesystem.
        assert_eq!(existing_filesystem(&with(510, &[0x55, 0xaa])), None);
    }
}
