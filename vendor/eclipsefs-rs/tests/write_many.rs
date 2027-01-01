#![cfg(feature = "std")]
//! `EclipseFS::write_many`: several runs of one file in one call, the inode
//! stored once. It must leave what the same runs written one `write` at a
//! time leave, pass `check`, and keep snapshots and reflinks whole (the
//! rewrites inside an extent take one walk down the tree, see
//! `CowFs::map_inside`).

mod common;

use common::*;
use eclipsefs::{EclipseFS, FileKind};

/// The same random workload on two filesystems: runs given to
/// `write_many` on one, to `write` one by one on the other.
fn same_as_writes(seed: u64, quota: bool) {
    let (disk_a, mut a) = fresh(64 * 1024 * 1024);
    let (_disk_b, mut b) = fresh(64 * 1024 * 1024);
    if quota {
        a.quota_enable().unwrap();
        b.quota_enable().unwrap();
    }
    let root = a.root_ino();
    let mut rng = Lcg(seed);
    let mut files = Vec::new();
    for i in 0..4 {
        let fa = a
            .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        let fb = b
            .create(root, &format!("f{i}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        // A first big extent to cut into.
        let len = 1 + rng.below(2 * 1024 * 1024) as usize;
        a.write_many(fa, &[(0, &pattern(len, i))], None).unwrap();
        write_all(&mut b, fb, 0, &pattern(len, i));
        files.push((fa, fb));
    }
    for step in 0..400usize {
        let (fa, fb) = files[rng.below(files.len() as u64) as usize];
        match rng.below(12) {
            0 => {
                // A snapshot: what follows copies shared tree nodes.
                let name = format!("s{}", rng.below(3));
                let _ = a.delete_subvolume(root, &name);
                let _ = b.delete_subvolume(root, &name);
                a.snapshot(root, root, &name, false).unwrap();
                b.snapshot(root, root, &name, false).unwrap();
            }
            1 => {
                // A reflink: extents shared with another file.
                let (ga, gb) = files[rng.below(files.len() as u64) as usize];
                let len = a.stat(fa).unwrap().size / 4096 * 4096;
                if ga != fa && len > 0 {
                    a.clone_range(fa, 0, ga, 0, len).unwrap();
                    b.clone_range(fb, 0, gb, 0, len).unwrap();
                }
            }
            2 => {
                a.sync().unwrap();
                b.sync().unwrap();
            }
            _ => {
                // Mostly 4 KiB blocks, aligned, in the file and past it;
                // some unaligned and longer, some touching.
                let size = a.stat(fa).unwrap().size;
                let n = 1 + rng.below(40) as usize;
                let mut runs = Vec::new();
                for k in 0..n {
                    let at = if rng.below(4) == 0 {
                        rng.below(size + 100_000)
                    } else {
                        rng.below(size / 4096 + 8) * 4096
                    };
                    let len = if rng.below(5) == 0 {
                        1 + rng.below(70_000) as usize
                    } else {
                        4096
                    };
                    runs.push((at, pattern(len, step * 64 + k)));
                }
                if step % 2 == 0 {
                    // In file order without overlaps, as the kernel's kept
                    // writes come: the short gaps between them get joined.
                    runs.sort_by_key(|r| r.0);
                    let mut end = 0;
                    runs.retain(|(o, d)| {
                        let keep = *o >= end;
                        if keep {
                            end = *o + d.len() as u64;
                        }
                        keep
                    });
                }
                let refs: Vec<(u64, &[u8])> =
                    runs.iter().map(|(o, d)| (*o, d.as_slice())).collect();
                a.write_many(fa, &refs, None).unwrap();
                for (o, d) in &runs {
                    write_all(&mut b, fb, *o, d);
                }
            }
        }
        if step % 50 == 0 {
            a.check().unwrap();
        }
    }
    for &(fa, fb) in &files {
        assert_eq!(read_all(&mut a, fa), read_all(&mut b, fb));
        assert_eq!(a.stat(fa).unwrap().size, b.stat(fb).unwrap().size);
    }
    // Both whole. Not the same blocks in use: commits fall elsewhere, and
    // the trees split their nodes differently.
    a.check().unwrap();
    b.check().unwrap();
    // And all of it on the disk.
    let mut a = remount(&disk_a, a);
    a.check().unwrap();
    for &(fa, fb) in &files {
        assert_eq!(read_all(&mut a, fa), read_all(&mut b, fb));
    }
}

#[test]
fn write_many_leaves_what_writes_one_by_one_leave() {
    same_as_writes(1, false);
    same_as_writes(0xC0FFEE, false);
}

#[test]
fn write_many_keeps_quota_counters_right() {
    same_as_writes(7, true);
}

#[test]
fn write_many_of_nothing_changes_nothing() {
    let (_d, mut fs) = fresh(16 * 1024 * 1024);
    let root = fs.root_ino();
    let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
    fs.write_many(f, &[], None).unwrap();
    fs.write_many(f, &[(10, &[][..])], None).unwrap();
    assert_eq!(fs.stat(f).unwrap().size, 0);
    // A directory is refused as `write` refuses it.
    assert_eq!(
        fs.write_many(root, &[(0, &[1u8][..])], None).unwrap_err(),
        fs.write(root, 0, &[1u8]).unwrap_err()
    );
}

/// Rewrites in the middle of a file and at the start of extents leave the
/// data, on disk too, on a filesystem `check` passes.
#[test]
fn rewrites_inside_extents_keep_the_file_whole() {
    let (disk, mut fs) = fresh(32 * 1024 * 1024);
    let root = fs.root_ino();
    let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
    let mut model = pattern(4 * 1024 * 1024, 3);
    write_all(&mut fs, f, 0, &model);
    fs.sync().unwrap();
    let mut rng = Lcg(42);
    for round in 0..20 {
        let mut runs = Vec::new();
        for k in 0..64 {
            let at = rng.below(1024) * 4096;
            runs.push((at, pattern(4096, round * 100 + k)));
        }
        let refs: Vec<(u64, &[u8])> = runs.iter().map(|(o, d)| (*o, d.as_slice())).collect();
        fs.write_many(f, &refs, None).unwrap();
        for (o, d) in &runs {
            model[*o as usize..*o as usize + d.len()].copy_from_slice(d);
        }
        if round % 5 == 4 {
            fs.sync().unwrap();
        }
    }
    assert_eq!(read_all(&mut fs, f), model);
    fs.check().unwrap();
    let mut fs: EclipseFS = remount(&disk, fs);
    assert_eq!(read_all(&mut fs, f), model);
    fs.check().unwrap();
}

/// With a time, the file shows it, as `write_at_time` leaves it.
#[test]
fn write_many_stamps_the_time_it_is_given() {
    let (_d, mut fs) = fresh(16 * 1024 * 1024);
    let root = fs.root_ino();
    let f = fs.create(root, "f", FileKind::Regular, 0o644, 0).unwrap();
    let g = fs.create(root, "g", FileKind::Regular, 0o644, 0).unwrap();
    let at = (1_234_567, 89);
    fs.write_many(f, &[(0, &[1u8; 10][..]), (8192, &[2u8; 10][..])], Some(at))
        .unwrap();
    fs.write_at_time(g, 0, &[1u8; 10], at).unwrap();
    fs.write_at_time(g, 8192, &[2u8; 10], at).unwrap();
    let (sf, sg) = (fs.stat(f).unwrap(), fs.stat(g).unwrap());
    assert_eq!((sf.mtime, sf.ctime, sf.size), (sg.mtime, sg.ctime, sg.size));
    assert_eq!(read_all(&mut fs, f), read_all(&mut fs, g));
}
