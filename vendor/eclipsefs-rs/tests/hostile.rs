#![cfg(feature = "std")]
//! Hand-crafted images: fields a prepared disk sets on purpose, past every
//! checksum, against the code that reads them. That code runs in the kernel
//! (the root a boot finds, any mount that stays with the kernel) and in the
//! `eclipse-eclipsefs` server, so a panic here is a dead machine or a dead
//! server, and a name here is a name a VFS takes on trust.
//!
//! Each test builds an honest image, then rewrites bytes inside the tree
//! nodes that hold them and reseals each node's CRC32C, the way a forger
//! would: a checksum is not a MAC.

mod common;

use std::sync::Arc;

use common::*;
use eclipsefs::crc::crc32c;
use eclipsefs::device::BlockDevice;
use eclipsefs::{EclipseFS, FileKind};

/// Replace every occurrence of `from` with `to` (the same length) inside
/// the tree nodes of `disk`, resealing each node touched. Returns how many
/// were replaced.
fn forge(disk: &MemDisk, from: &[u8], to: &[u8]) -> usize {
    assert_eq!(from.len(), to.len(), "a forgery in place keeps lengths");
    let bytes = disk.bytes();
    let mut n = 0;
    for (i, b) in bytes.chunks(BLOCK).enumerate() {
        if b.len() < BLOCK || &b[0..4] != b"EFSN" {
            continue;
        }
        let mut blk = b.to_vec();
        let mut hit = false;
        let mut at = 8;
        while at + from.len() <= BLOCK {
            if &blk[at..at + from.len()] == from {
                blk[at..at + from.len()].copy_from_slice(to);
                hit = true;
                n += 1;
                at += from.len();
            } else {
                at += 1;
            }
        }
        if hit {
            let c = crc32c(&blk[8..]);
            blk[4..8].copy_from_slice(&c.to_le_bytes());
            disk.write_at((i * BLOCK) as u64, &blk).unwrap();
        }
    }
    n
}

fn mount(disk: &Arc<MemDisk>, read_only: bool) -> EclipseFS {
    let mut fs = EclipseFS::mount(disk.clone(), read_only).unwrap();
    fs.set_clock(clock);
    fs
}

/// The first bytes of the inode item of a regular file 0644 owned by
/// `id`:`id` with one link and `size` bytes: mode, uid, gid, nlink, size.
fn inode_head(id: u32, size: u64) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&0o100644u32.to_le_bytes());
    v.extend_from_slice(&id.to_le_bytes());
    v.extend_from_slice(&id.to_le_bytes());
    v.extend_from_slice(&1u32.to_le_bytes());
    v.extend_from_slice(&size.to_le_bytes());
    v
}

#[test]
fn inline_data_shorter_than_the_inode_size_reads_as_zeros_not_a_panic() {
    let (disk, mut fs) = fresh(64 << 20);
    let root = fs.root_ino();
    let ino = fs
        .create(root, "short", FileKind::Regular, 0o644, 0)
        .unwrap();
    let data = pattern(777, 3);
    write_all(&mut fs, ino, 0, &data);
    fs.set_attr(ino, None, Some(4321), Some(4321), None, None)
        .unwrap();
    fs.sync().unwrap();
    drop(fs);

    // The inode now says 1000 bytes (still inline-sized), its inline item
    // still holds 777. A read at 900 sliced `v[900..900]` out of 777 bytes.
    let n = forge(&disk, &inode_head(4321, 777), &inode_head(4321, 1000));
    assert!(n > 0, "the inode item was not found to forge");

    let mut fs = mount(&disk, true);
    // The lock-free path the kernel tries first, then the exclusive one.
    let mut back = vec![0xEEu8; 100];
    assert_eq!(fs.read_shared(ino, 900, &mut back).unwrap(), Some(100));
    assert!(
        back.iter().all(|&b| b == 0),
        "past the inline data is a hole"
    );
    let mut back = vec![0xEEu8; 100];
    assert_eq!(fs.read(ino, 900, &mut back).unwrap(), 100);
    assert!(
        back.iter().all(|&b| b == 0),
        "past the inline data is a hole"
    );
    let mut whole = vec![0u8; 1000];
    assert_eq!(fs.read(ino, 0, &mut whole).unwrap(), 1000);
    assert_eq!(&whole[..777], &data[..]);
    assert!(whole[777..].iter().all(|&b| b == 0));
}

/// Names a forger writes into a directory, each over an honest name of the
/// same length, distinctive enough to occur nowhere else on the image.
const FORGED: [(&str, &[u8]); 3] = [
    ("\u{e9}", b".."),
    ("x\u{2603}\u{2603}x", b"x/../../"),
    ("q\u{2603}q", b"q\0\0\0\0"),
];

/// Create `keep` and the honest names of [`FORGED`] in the root, forge
/// them with `forge_on`, and require the listing to hold `keep` alone.
fn listing_after_forgery(
    (disk, mut fs): (Arc<MemDisk>, EclipseFS),
    forge_on: fn(&MemDisk, &[u8], &[u8]) -> usize,
) {
    let root = fs.root_ino();
    fs.create(root, "keep", FileKind::Regular, 0o644, 0)
        .unwrap();
    for (honest, to) in FORGED {
        assert_eq!(honest.len(), to.len());
        fs.create(root, honest, FileKind::Dir, 0o755, 0).unwrap();
    }
    fs.sync().unwrap();
    drop(fs);
    for (honest, to) in FORGED {
        assert!(
            forge_on(&disk, honest.as_bytes(), to) > 0,
            "{:?} was not found to forge",
            honest
        );
    }

    let mut fs = mount(&disk, true);
    let names: Vec<String> = fs
        .readdir(fs.root_ino())
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["keep"], "the listing handed on a forged name");
}

#[test]
fn a_listing_leaves_out_names_that_are_not_one_path_component() {
    listing_after_forgery(fresh(64 << 20), forge);
}

/// [`forge`] over every block, for the v0.3 format, whose directory blocks
/// carry no checksum.
fn forge_raw(disk: &MemDisk, from: &[u8], to: &[u8]) -> usize {
    let mut bytes = disk.bytes();
    let mut n = 0;
    let mut at = 0;
    while at + from.len() <= bytes.len() {
        if &bytes[at..at + from.len()] == from {
            bytes[at..at + from.len()].copy_from_slice(to);
            n += 1;
            at += from.len();
        } else {
            at += 1;
        }
    }
    disk.write_at(0, &bytes).unwrap();
    n
}

#[test]
fn a_v3_listing_leaves_out_names_that_are_not_one_path_component() {
    listing_after_forgery(fresh_v3(64 << 20), forge_raw);
}

/// Set the chunk map length of every v0.4 superblock on `disk` (block 0 of
/// each device, and any copy elsewhere) and reseal it. Returns how many.
fn forge_chunk_map_len(disk: &MemDisk, len: impl Fn(u64, u64) -> u32) -> usize {
    let bytes = disk.bytes();
    let mut n = 0;
    for (i, b) in bytes.chunks(BLOCK).enumerate() {
        if b.len() < BLOCK || &b[0..9] != eclipsefs::format::MAGIC || b[14] != 4 {
            continue;
        }
        let mut blk = b.to_vec();
        let le64 = |at: usize| u64::from_le_bytes(blk[at..at + 8].try_into().unwrap());
        // `chunk_map` at 200, the system chunk's block count at 216 + 8.
        let l = len(le64(200), le64(224));
        blk[208..212].copy_from_slice(&l.to_le_bytes());
        let c = crc32c(&blk[..508]);
        blk[508..512].copy_from_slice(&c.to_le_bytes());
        disk.write_at((i * BLOCK) as u64, &blk).unwrap();
        n += 1;
    }
    n
}

#[test]
fn a_chunk_map_longer_than_group_0_is_refused_before_it_is_allocated() {
    use eclipsefs::{mkfs, Error, Profile};
    let disks: Vec<Arc<MemDisk>> = (0..2).map(|_| MemDisk::new(64 << 20)).collect();
    let devs = || {
        disks
            .iter()
            .map(|d| d.clone() as Arc<dyn BlockDevice>)
            .collect::<Vec<_>>()
    };
    mkfs::format_devices(&devs(), &opts(), Profile::Raid1, Profile::Raid1).unwrap();
    let mut fs = EclipseFS::mount_devices(devs(), false).unwrap();
    fs.set_clock(clock);
    fs.sync().unwrap();
    drop(fs);
    let pristine: Vec<Vec<u8>> = disks.iter().map(|d| d.bytes()).collect();

    // `chunk_map_len` is a u32 the mount allocated whole before reading the
    // map: up to 4 GiB. The map is in group 0, so one block past the end of
    // group 0 is the shortest length that cannot be a map, and u32::MAX the
    // longest.
    let cases: [(&str, fn(u64, u64) -> u32); 2] = [
        ("one block past group 0", |at, sys| {
            ((sys.min(32768) - at + 1) * BLOCK as u64) as u32
        }),
        ("u32::MAX", |_, _| u32::MAX),
    ];
    for (what, len) in cases {
        for (d, p) in disks.iter().zip(&pristine) {
            d.write_at(0, p).unwrap();
            assert!(forge_chunk_map_len(d, len) > 0, "no superblock to forge");
        }
        assert_eq!(
            EclipseFS::mount_devices(devs(), false).err(),
            Some(Error::Corrupt("chunk map location")),
            "a chunk map length of {}",
            what
        );
    }
}
