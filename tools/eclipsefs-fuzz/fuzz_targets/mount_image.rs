//! A hostile disk against the EclipseFS driver: a small, honest image with
//! a bit of everything (directories, a file of many extents, a symlink, a
//! hard link, xattrs, an fsync log), changed where the fuzzer says, and
//! then mounted, walked, read, checked, scrubbed and written to.
//!
//! The kernel mounts any disk it is given with this same code, so every
//! panic, endless loop or runaway allocation found here is a machine taken
//! down by a USB stick. An error is fine: that is what a bad disk is for.
//!
//! The input is a list of patches: `[flags u8] { [where u32] [len u8]
//! [bytes] }*`. `where` picks one of the blocks the honest image uses
//! (high bits) and a byte in it (low 12 bits), so changes land on the
//! superblock, tree nodes and data, not on the empty rest. Bit 0 of
//! `flags` reseals every superblock and tree node checksum after patching,
//! as a forger would (a CRC is not a MAC), so the parsers behind the
//! checksums are reached too; bit 1 also runs the writable half.

#![no_main]

use eclipsefs::crc::crc32c;
use eclipsefs::device::BlockDevice;
use eclipsefs::{mkfs, EclipseFS, Error, FileKind};
use libfuzzer_sys::fuzz_target;
use std::sync::{Arc, Mutex, OnceLock};

const BLOCK: usize = 4096;
const IMAGE: usize = 1 << 20;
/// Superblock layout: crc32c of bytes 0..508 at 508 (`cowfmt::SB_CRC`).
const SB_CRC: usize = 508;
const MAGIC: &[u8] = b"EclipseFS";
const NODE_MAGIC: &[u8] = b"EFSN";

struct Disk(Mutex<Vec<u8>>);

impl BlockDevice for Disk {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        let d = self.0.lock().unwrap();
        let end = offset.checked_add(buf.len() as u64).ok_or(Error::Io)?;
        if end > d.len() as u64 {
            return Err(Error::Io);
        }
        buf.copy_from_slice(&d[offset as usize..end as usize]);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        let mut d = self.0.lock().unwrap();
        let end = offset.checked_add(buf.len() as u64).ok_or(Error::Io)?;
        if end > d.len() as u64 {
            return Err(Error::Io);
        }
        d[offset as usize..end as usize].copy_from_slice(buf);
        Ok(())
    }
    fn sync(&self) -> eclipsefs::Result<()> {
        Ok(())
    }
    fn size(&self) -> u64 {
        self.0.lock().unwrap().len() as u64
    }
}

fn clock() -> (u64, u32) {
    (1_700_000_000, 0)
}

/// The honest image and the blocks it uses.
struct Seed {
    image: Vec<u8>,
    used: Vec<usize>,
}

fn seed() -> &'static Seed {
    static SEED: OnceLock<Seed> = OnceLock::new();
    SEED.get_or_init(|| {
        let disk = Arc::new(Disk(Mutex::new(vec![0u8; IMAGE])));
        let opts = mkfs::MkfsOptions {
            label: "fuzz".into(),
            fsid: [7; 16],
            chunk_uuid: [0; 16],
            dev_uuid: [0; 16],
            subvol_uuid: [0; 16],
            now: clock(),
        };
        mkfs::format(&*disk, &opts).unwrap();
        {
            let mut fs = EclipseFS::mount(disk.clone(), false).unwrap();
            fs.set_clock(clock);
            let root = fs.root_ino();
            let d = fs.create(root, "dir", FileKind::Dir, 0o755, 0).unwrap();
            for i in 0..40 {
                let f = fs
                    .create(
                        d,
                        format!("file-{i:02}").as_str(),
                        FileKind::Regular,
                        0o644,
                        0,
                    )
                    .unwrap();
                fs.write(f, 0, format!("contents of {i}").as_bytes())
                    .unwrap();
            }
            let big = fs.create(root, "big", FileKind::Regular, 0o600, 0).unwrap();
            for i in 0..24u64 {
                // Holes between the pieces: many extents.
                let piece = vec![i as u8 ^ 0x5a; 3000];
                fs.write(big, i * 8192, &piece).unwrap();
            }
            fs.symlink(root, "link", b"dir/file-07").unwrap();
            let f7 = fs.lookup(d, "file-07").unwrap();
            fs.link(root, "hard", f7).unwrap();
            fs.set_xattr(f7, "user.note", b"a value", 0).unwrap();
            fs.create(root, "fifo", FileKind::Fifo, 0o644, 0).unwrap();
            fs.sync().unwrap();
            // Something left in the fsync log for the next mount to replay.
            let late = fs
                .create(root, "late", FileKind::Regular, 0o644, 0)
                .unwrap();
            fs.write(late, 0, b"written after the commit").unwrap();
            fs.fsync(late).unwrap();
            std::mem::forget(fs); // no unmount commit: the log stays
        }
        let image = disk.0.lock().unwrap().clone();
        let used = image
            .chunks(BLOCK)
            .enumerate()
            .filter(|(_, b)| b.iter().any(|&x| x != 0))
            .map(|(i, _)| i)
            .collect();
        Seed { image, used }
    })
}

fn reseal(img: &mut [u8]) {
    for b in img.chunks_mut(BLOCK) {
        if b.starts_with(MAGIC) {
            let c = crc32c(&b[..SB_CRC]);
            b[SB_CRC..SB_CRC + 4].copy_from_slice(&c.to_le_bytes());
        } else if b.starts_with(NODE_MAGIC) {
            let c = crc32c(&b[8..]);
            b[4..8].copy_from_slice(&c.to_le_bytes());
        }
    }
}

/// Everything a reader of the mounted tree can do, bounded.
fn walk(fs: &mut EclipseFS) {
    let mut todo = vec![(fs.root_ino(), 0u32)];
    let mut seen = 0usize;
    let mut buf = vec![0u8; 64 << 10];
    while let Some((dir, depth)) = todo.pop() {
        let Ok(entries) = fs.readdir(dir) else {
            continue;
        };
        for e in entries {
            seen += 1;
            if seen > 4096 {
                return;
            }
            if e.name_bytes == b"." || e.name_bytes == b".." {
                continue;
            }
            let _ = fs.lookup(dir, e.name_bytes.as_slice());
            let Ok(st) = fs.stat(e.ino) else { continue };
            if let Ok(names) = fs.list_xattrs(e.ino) {
                for n in names.iter().take(16) {
                    let _ = fs.get_xattr(e.ino, n);
                }
            }
            match st.kind {
                FileKind::Dir if depth < 16 => todo.push((e.ino, depth + 1)),
                FileKind::Regular => {
                    let mut off = 0u64;
                    while off < st.size.min(1 << 20) {
                        match fs.read(e.ino, off, &mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => off += n as u64,
                        }
                    }
                    // And past the end, and at the far end of the range.
                    let _ = fs.read(e.ino, st.size.saturating_add(1), &mut buf[..16]);
                    let _ = fs.read(e.ino, u64::MAX - 8, &mut buf[..16]);
                }
                FileKind::Symlink => {
                    let _ = fs.read_link(e.ino);
                }
                _ => {}
            }
        }
    }
}

fn writes(fs: &mut EclipseFS) {
    let root = fs.root_ino();
    if let Ok(f) = fs.create(root, "new", FileKind::Regular, 0o644, 0) {
        let _ = fs.write(f, 0, &[1u8; 9000]);
        let _ = fs.write(f, 1 << 20, b"far");
        let _ = fs.truncate(f, 5000);
        let _ = fs.fsync(f);
    }
    let _ = fs.rename(root, "big", root, "big2");
    let _ = fs.unlink(root, "hard");
    if let Ok(d) = fs.lookup(root, "dir") {
        let _ = fs.unlink(d, "file-03");
        let _ = fs.create(d, "file-99", FileKind::Regular, 0o600, 0);
    }
    let _ = fs.sync();
    let _ = fs.check();
}

fuzz_target!(|data: &[u8]| {
    let seed = seed();
    let Some((&flags, mut rest)) = data.split_first() else {
        return;
    };
    let mut img = seed.image.clone();
    while rest.len() >= 5 {
        let at = u32::from_le_bytes(rest[0..4].try_into().unwrap());
        let len = rest[4] as usize;
        rest = &rest[5..];
        let bytes = &rest[..len.min(rest.len())];
        rest = &rest[bytes.len()..];
        let block = seed.used[(at >> 12) as usize % seed.used.len()];
        let start = block * BLOCK + (at as usize & (BLOCK - 1));
        let end = (start + bytes.len()).min(img.len());
        img[start..end].copy_from_slice(&bytes[..end - start]);
    }
    if flags & 1 != 0 {
        reseal(&mut img);
    }
    let disk = Arc::new(Disk(Mutex::new(img)));
    if let Ok(mut fs) = EclipseFS::mount(disk.clone(), true) {
        fs.set_clock(clock);
        walk(&mut fs);
        let _ = fs.check();
        let _ = fs.scrub();
    }
    if flags & 2 != 0 {
        if let Ok(mut fs) = EclipseFS::mount(disk, false) {
            fs.set_clock(clock);
            walk(&mut fs);
            writes(&mut fs);
        }
    }
});
