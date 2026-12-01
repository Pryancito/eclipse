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
