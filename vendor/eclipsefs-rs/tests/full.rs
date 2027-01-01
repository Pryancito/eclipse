#![cfg(feature = "std")]
//! Volumes filled to the last block, in every way space can run out: data
//! chunks, metadata chunks, the fast tier, compressed runs. Whatever runs
//! out first, the filesystem answers `NoSpace` (or a short write), stays
//! consistent, and keeps what it had.

mod common;

use std::sync::Arc;

use common::*;
use eclipsefs::device::BlockDevice;
use eclipsefs::{mkfs, Compression, EclipseFS, Error, FileKind, Profile, Tier};

fn volume(sizes: &[(usize, Tier)], data: Profile, meta: Profile) -> (Vec<Arc<MemDisk>>, EclipseFS) {
    let d: Vec<Arc<MemDisk>> = sizes.iter().map(|&(m, _)| MemDisk::new(m * MIB)).collect();
    let devs: Vec<Arc<dyn BlockDevice>> = d
        .iter()
        .map(|x| x.clone() as Arc<dyn BlockDevice>)
        .collect();
    let tiers: Vec<Tier> = sizes.iter().map(|&(_, t)| t).collect();
    mkfs::format_devices_tiered(&devs, &opts(), data, meta, &tiers).unwrap();
    let mut fs = EclipseFS::mount_devices(devs, false).unwrap();
    fs.set_clock(clock);
    (d, fs)
}

/// What [`fill`] writes into each file of `size`.
fn contents(size: usize, algo: Option<Compression>) -> Vec<u8> {
    match algo {
        Some(_) => (0..size)
            .map(|i| b"squeeze me "[i % 11])
            .collect::<Vec<u8>>(),
        None => pattern(size, 3),
    }
}

/// Write files of `size` until the filesystem refuses; returns how many
/// went in whole.
///
/// The refusal is the write's or the create's. A commit (the `sync` every
/// eighth file) must not be the one to refuse: Linux btrfs reserves the
/// metadata a write will need when the write is made, so that the commit
/// cannot run out (fs/btrfs/delalloc-space.c, block-rsv.c), and a commit
/// that does is a transaction abort. A sync that fails after the writes
/// before it returned success drops writes that were told they succeeded.
fn fill(fs: &mut EclipseFS, prefix: &str, size: usize, algo: Option<Compression>) -> usize {
    let root = fs.root_ino();
    let data = contents(size, algo);
    for i in 0.. {
        let f = match fs.create(
            root,
            &format!("{}{}", prefix, i),
            FileKind::Regular,
            0o644,
            0,
        ) {
            Ok(f) => f,
            Err(Error::NoSpace) => return i,
            Err(e) => panic!("{:?}", e),
        };
        if algo.is_some() && fs.set_compression(f, algo).is_err() {
            return i;
        }
        let mut at = 0;
        while at < data.len() {
            match fs.write(f, at as u64, &data[at..]) {
                Ok(0) | Err(Error::NoSpace) => return i,
                Ok(n) => at += n,
                Err(e) => panic!("{:?}", e),
            }
        }
        if i % 8 == 7 {
            fs.sync()
                .unwrap_or_else(|e| panic!("commit after {} files: {:?}", i + 1, e));
        }
    }
    unreachable!()
}

/// Commit, check, and read back from what a power cut now would leave
/// every file in `whole` (name and contents) that a write said went in.
///
/// The commit must succeed, for the reason [`fill`] gives. An earlier
/// version ignored its result (`let _ = fs.sync()`), and read nothing
/// back, so a full disk that dropped acknowledged writes passed.
fn settle(d: &[Arc<MemDisk>], fs: &mut EclipseFS, whole: &[(String, Vec<u8>)]) {
    fs.sync().unwrap();
    fs.check().unwrap();
    let copies: Vec<Arc<dyn BlockDevice>> =
        d.iter().map(|x| x.copy() as Arc<dyn BlockDevice>).collect();
    let mut after = EclipseFS::mount_devices(copies, false).unwrap();
    after.check().unwrap();
    let root = after.root_ino();
    for (name, want) in whole {
        let f = after
            .lookup(root, name)
            .unwrap_or_else(|e| panic!("{}: {:?}", name, e));
        assert!(
            read_all(&mut after, f) == *want,
            "{} came back changed",
            name
        );
    }
}

/// The `n` files [`fill`] reported whole, named `prefix0..`.
fn filled(
    prefix: &str,
    n: usize,
    size: usize,
    algo: Option<Compression>,
) -> Vec<(String, Vec<u8>)> {
    let data = contents(size, algo);
    (0..n)
        .map(|i| (format!("{}{}", prefix, i), data.clone()))
        .collect()
}

#[test]
fn a_small_fast_tier_overflows_into_the_slow_one() {
    let (d, mut fs) = volume(
        &[(24, Tier::Fast), (96, Tier::Slow)],
        Profile::Single,
        Profile::Single,
    );
    let zstd = Some(Compression::Zstd);
    let n = fill(&mut fs, "z", 256 * 1024, zstd);
    assert!(n > 4);
    let z = filled("z", n, 256 * 1024, zstd);
    settle(&d, &mut fs, &z);
    // Free some of it and fill the gaps with plain data.
    let root = fs.root_ino();
    for i in (0..n).step_by(2) {
        fs.unlink(root, &format!("z{}", i)).unwrap();
    }
    fs.sync().unwrap();
    let m = fill(&mut fs, "p", 512 * 1024, None);
    assert!(m > 0);
    let mut kept: Vec<(String, Vec<u8>)> = z.into_iter().skip(1).step_by(2).collect();
    kept.extend(filled("p", m, 512 * 1024, None));
    settle(&d, &mut fs, &kept);
}

#[test]
fn compressed_writes_fill_an_untiered_volume() {
    let (d, mut fs) = volume(
        &[(32, Tier::Any), (32, Tier::Any)],
        Profile::Raid1,
        Profile::Raid1,
    );
    let lz4 = Some(Compression::Lz4);
    let n = fill(&mut fs, "z", 1 << 20, lz4);
    assert!(n > 0);
    settle(&d, &mut fs, &filled("z", n, 1 << 20, lz4));
}

#[test]
fn many_small_files_exhaust_metadata() {
    let (d, mut fs) = volume(
        &[(32, Tier::Fast), (32, Tier::Slow)],
        Profile::Single,
        Profile::Dup,
    );
    let n = fill(&mut fs, "s", 2000, None);
    assert!(n > 100);
    settle(&d, &mut fs, &filled("s", n, 2000, None));
    let (d, mut fs) = volume(
        &[(32, Tier::Any), (32, Tier::Any)],
        Profile::Raid0,
        Profile::Raid1,
    );
    let n = fill(&mut fs, "s", 3000, None);
    assert!(n > 100);
    settle(&d, &mut fs, &filled("s", n, 3000, None));
}

#[test]
fn data_stops_before_the_metadata_reserve() {
    let (d, mut fs) = volume(
        &[(40, Tier::Any), (40, Tier::Any)],
        Profile::Raid0,
        Profile::Raid1,
    );
    let n = fill(&mut fs, "b", 4 << 20, None);
    let whole = filled("b", n, 4 << 20, None);
    settle(&d, &mut fs, &whole);
    // Names still work at the end: the reserve is there for them. An
    // earlier version accepted `NoSpace` here too, which is the failure
    // the reserve exists to rule out.
    let root = fs.root_ino();
    let dir = fs
        .create(root, "still-room", FileKind::Dir, 0o755, 0)
        .expect("the metadata reserve has room for a name");
    fs.rename(root, "still-room", root, "renamed").unwrap();
    fs.create(dir, "inside", FileKind::Regular, 0o644, 0)
        .unwrap();
    fs.unlink(dir, "inside").unwrap();
    settle(&d, &mut fs, &whole);
}

/// Small files eat metadata, not data. Before the headroom check they took
/// the last metadata block and every later commit failed with `NoSpace`,
/// for good: on a single device with inline files and on every volume.
fn small_files_leave_room_to_commit(fs: &mut EclipseFS) {
    let root = fs.root_ino();
    let mut made = 0;
    for i in 0.. {
        let name = format!("a-rather-long-name-to-eat-metadata-{}", i);
        let f = match fs.create(root, &name, FileKind::Regular, 0o644, 0) {
            Ok(f) => f,
            Err(Error::NoSpace) => break,
            Err(e) => panic!("{:?}", e),
        };
        match fs.write(f, 0, &[7u8; 900]) {
            Ok(900) => {}
            Ok(_) | Err(Error::NoSpace) => break,
            Err(e) => panic!("{:?}", e),
        }
        match fs.set_xattr(f, "user.pad", &[1u8; 200], 0) {
            Ok(()) | Err(Error::NoSpace) => {}
            Err(e) => panic!("{:?}", e),
        }
        made = i + 1;
        if i % 8 == 7 {
            fs.sync().unwrap();
        }
    }
    assert!(made > 100);
    fs.sync().unwrap();
    fs.check().unwrap();
    // Deleting works on the full filesystem and gives room back.
    for i in 0..made / 2 {
        fs.unlink(root, &format!("a-rather-long-name-to-eat-metadata-{}", i))
            .unwrap();
    }
    fs.sync().unwrap();
    let f = fs
        .create(root, "after", FileKind::Regular, 0o644, 0)
        .unwrap();
    assert_eq!(fs.write(f, 0, b"room again").unwrap(), 10);
    fs.sync().unwrap();
    fs.check().unwrap();
}

#[test]
fn a_full_single_device_still_commits() {
    let (_d, mut fs) = fresh(16 * MIB);
    small_files_leave_room_to_commit(&mut fs);
}

#[test]
fn a_full_volume_still_commits() {
    for (spec, d, m) in [
        (
            vec![(32, Tier::Any), (32, Tier::Any)],
            Profile::Single,
            Profile::Dup,
        ),
        (
            vec![(32, Tier::Any), (32, Tier::Any)],
            Profile::Raid0,
            Profile::Raid1,
        ),
        (
            vec![(32, Tier::Fast), (32, Tier::Slow)],
            Profile::Single,
            Profile::Dup,
        ),
    ] {
        let (_d, mut fs) = volume(&spec, d, m);
        small_files_leave_room_to_commit(&mut fs);
    }
}

/// Growing a small file past the inline limit moves its bytes to a block.
/// On a full device that used to delete the inline item and then fail to
/// write the block, so the refused write left the file's bytes as zeros.
/// Symlinks whose target could not be stored stayed behind, cut short.
#[test]
fn refused_writes_keep_inline_data_and_leave_no_half_symlinks() {
    let (disk, mut fs) = fresh(4 * MIB);
    let root = fs.root_ino();
    let small = fs
        .create(root, "small", FileKind::Regular, 0o644, 0)
        .unwrap();
    write_all(&mut fs, small, 0, b"eclipsefs ecl");
    fill(&mut fs, "f", 64 * 1024, None);
    fill(&mut fs, "g", 4096, None);
    match fs.write(small, 0, &[7; 2576]) {
        Err(Error::NoSpace) => {}
        r => panic!("expected NoSpace, got {:?}", r),
    }
    assert_eq!(read_all(&mut fs, small), b"eclipsefs ecl");
    for i in 0..64 {
        let name = format!("l{}", i);
        match fs.symlink(root, &name, &[b'x'; 4000]) {
            Ok(l) => assert_eq!(fs.read_link(l).unwrap(), vec![b'x'; 4000]),
            Err(Error::NoSpace) => {
                assert_eq!(fs.lookup(root, &name), Err(Error::NotFound))
            }
            Err(e) => panic!("symlink: {:?}", e),
        }
    }
    fs.check().unwrap();
    let mut fs = remount(&disk, fs);
    assert_eq!(read_all(&mut fs, small), b"eclipsefs ecl");
    fs.check().unwrap();
}

/// generic/103: `statfs` says how much a file may still take. A program
/// that reserves what `f_bavail` reports, less a little, gets it: the
/// blocks held back for the tree were counted as available, so such a
/// `fallocate` failed with `ENOSPC` on an otherwise empty disk.
#[test]
fn what_statfs_calls_available_can_be_reserved() {
    for mib in [64, 256, 1600] {
        let (_d, mut fs) = fresh(mib * MIB);
        let root = fs.root_ino();
        for i in 0..64 {
            fs.create(root, &format!("x.{i}"), FileKind::Regular, 0o644, 0)
                .unwrap();
        }
        let st = fs.fsinfo();
        let avail = st.avail_bytes;
        assert!(avail <= st.total_bytes - st.bytes_used);
        let f = fs.create(root, "spc", FileKind::Regular, 0o644, 0).unwrap();
        let want = avail - 512 * 1024;
        fs.fallocate(f, 0, 0, want).unwrap_or_else(|e| {
            panic!("{mib} MiB: fallocate of {want} of {avail} available: {e:?}")
        });
        fs.sync().unwrap();
        // And no more than that is promised: what is left is the slack.
        let after = fs.fsinfo().avail_bytes;
        assert!(after <= 512 * 1024, "{mib} MiB: {after} still available");
    }
}

/// generic/173: whether a store through a shared mapping will find room
/// when it is written back. Every write goes to new blocks, so on a full
/// volume the answer is no (and the store is `SIGBUS`), and once room is
/// made it is yes again.
#[test]
fn a_store_on_a_full_volume_is_refused_before_it_is_made() {
    let (_d, mut fs) = fresh(16 * MIB);
    let root = fs.root_ino();
    let f = fs.create(root, "big", FileKind::Regular, 0o644, 0).unwrap();
    write_all(&mut fs, f, 0, &pattern(1024 * 1024, 2));
    fs.sync().unwrap();
    assert_eq!(fs.can_store(f, 0, 4096), Ok(true));
    let spc = fs.create(root, "spc", FileKind::Regular, 0o644, 0).unwrap();
    let mut at = 0;
    loop {
        let avail = fs.fsinfo().avail_bytes;
        if avail == 0 || fs.fallocate(spc, 0, at, avail).is_err() {
            break;
        }
        at += avail;
        fs.sync().unwrap();
    }
    assert_eq!(
        fs.can_store(f, 0, 4096),
        Ok(false),
        "{} left",
        fs.fsinfo().avail_bytes
    );
    // A directory has no data to store.
    assert_eq!(fs.can_store(root, 0, 4096), Ok(true));
    fs.unlink(root, "spc").unwrap();
    fs.sync().unwrap();
    assert_eq!(fs.can_store(f, 0, 4096), Ok(true));
}

/// The space of files removed a moment ago is there for the next write and
/// `fallocate` (generic/371): one removed while open and closed since, and
/// one whose blocks the last commit still holds, are given back before the
/// disk is said to be full.
#[test]
fn a_full_disk_first_gives_back_what_removed_files_still_hold() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_disk, mut fs) = fresh(64 * MIB);
    let root = fs.root_ino();
    let open = std::sync::Arc::new(AtomicBool::new(true));
    let held = open.clone();
    let mut big = 0;
    let room = |fs: &mut EclipseFS| fs.fsinfo().avail_bytes;
    let half = room(&mut fs) / 2 / BLOCK as u64 * BLOCK as u64;
    let a = fs.create(root, "a", FileKind::Regular, 0o644, 0).unwrap();
    fs.fallocate(a, 0, 0, half).unwrap();
    fs.set_open_check(Some(std::sync::Arc::new(move |h| {
        h == a && held.load(Ordering::SeqCst)
    })));
    fs.sync().unwrap();
    fs.unlink(root, "a").unwrap();
    open.store(false, Ordering::SeqCst);
    let b = fs.create(root, "b", FileKind::Regular, 0o644, 0).unwrap();
    fs.fallocate(b, 0, 0, half).unwrap();
    fs.sync().unwrap();
    fs.unlink(root, "b").unwrap();
    let c = fs.create(root, "c", FileKind::Regular, 0o644, 0).unwrap();
    fs.fallocate(c, 0, 0, half).unwrap();
    let chunk = vec![0x5au8; MIB];
    let d = fs.create(root, "d", FileKind::Regular, 0o644, 0).unwrap();
    while big + (MIB as u64) < half {
        assert_eq!(fs.write(d, big, &chunk).unwrap(), MIB, "at {big}");
        big += MIB as u64;
    }
    fs.check().unwrap();
}
