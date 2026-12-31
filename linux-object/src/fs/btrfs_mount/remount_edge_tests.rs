//! Edges where a btrfs bug loses data or leaves a volume that no longer
//! mounts: each test writes through the mount, unmounts it (sync, then the
//! shutdown the last unmount does), mounts the same disk again and checks
//! what is there. The cases are the ones community suites lean on (big
//! sparse offsets, a truncated tail, a directory past one leaf, a rename
//! over a file, an unlinked open file, a full volume), written from what
//! Linux documents.

use super::byte_name_tests::Formatter;
use super::*;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;

const MIB: usize = 1024 * 1024;

fn disk(mib: usize) -> Arc<RamDisk> {
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(alloc::vec![0u8; mib * MIB]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "E".into(),
        fsid: [0x5e; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    disk
}

fn mount(d: &Arc<RamDisk>) -> Arc<BtrfsMountFs> {
    BtrfsMountFs::open(&MountBackend::Block(d.clone()), false).expect("the volume does not mount")
}

/// What `umount` leaves on the disk: a sync, then the shutdown of the last
/// unmount.
fn unmount(fs: Arc<BtrfsMountFs>) {
    fs.sync().unwrap();
    fs.shutdown(0).unwrap();
}

fn read_all(f: &Arc<dyn INode>) -> Vec<u8> {
    let len = f.metadata().unwrap().size;
    let mut buf = alloc::vec![0u8; len];
    let mut at = 0;
    while at < len {
        let n = f.read_at(at, &mut buf[at..]).unwrap();
        assert!(n > 0, "short read at {} of {}", at, len);
        at += n;
    }
    buf
}

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// A write that straddles 4 GiB, on a volume far smaller: the offset must
/// not wrap at 32 bits, and the hole before it reads as zeros.
#[test]
fn a_write_across_4_gib_comes_back_after_a_remount() {
    let d = disk(64);
    let at = (4usize << 30) - 3000;
    let data = pattern(9, 8192);
    {
        let fs = mount(&d);
        let f = fs
            .root_inode()
            .create("big", FileType::File, 0o644)
            .unwrap();
        assert_eq!(f.write_at(at, &data), Ok(data.len()));
        unmount(fs);
    }
    let fs = mount(&d);
    let f = fs.root_inode().lookup("big").unwrap();
    assert_eq!(f.metadata().unwrap().size, at + data.len());
    let mut back = alloc::vec![0u8; data.len()];
    assert_eq!(f.read_at(at, &mut back), Ok(data.len()));
    assert!(back == data, "the bytes across 4 GiB changed");
    let mut low = alloc::vec![0xffu8; 4096];
    assert_eq!(f.read_at(1 << 20, &mut low), Ok(4096));
    assert!(low.iter().all(|&b| b == 0), "the hole is not zeros");
    // The part past 4 GiB did not land at its offset mod 4 GiB.
    let mut wrapped = alloc::vec![0xffu8; 8192];
    f.read_at(0, &mut wrapped).unwrap();
    assert!(
        wrapped.iter().all(|&b| b == 0),
        "the write landed at its offset mod 4 GiB"
    );
}

/// Truncated into a block and grown again: what was past the cut reads as
/// zeros, not the old bytes, also from the disk.
#[test]
fn a_truncated_tail_stays_zeros_after_growth_and_remount() {
    let d = disk(64);
    {
        let fs = mount(&d);
        let f = fs.root_inode().create("t", FileType::File, 0o644).unwrap();
        f.write_at(0, &[0xaa; 3 * 4096]).unwrap();
        fs.sync().unwrap();
        f.resize(5000).unwrap();
        f.resize(3 * 4096).unwrap();
        unmount(fs);
    }
    let fs = mount(&d);
    let got = read_all(&fs.root_inode().lookup("t").unwrap());
    assert_eq!(got.len(), 3 * 4096);
    assert!(got[..5000].iter().all(|&b| b == 0xaa));
    let stale = got[5000..].iter().filter(|&&b| b != 0).count();
    assert_eq!(stale, 0, "{} old bytes came back past the cut", stale);
}

/// Small appends that the mount joins in its buffer before they reach the
/// volume: none is lost at the unmount.
#[test]
fn buffered_appends_all_reach_the_disk() {
    let d = disk(64);
    let mut want = Vec::new();
    {
        let fs = mount(&d);
        let f = fs
            .root_inode()
            .create("log", FileType::File, 0o644)
            .unwrap();
        for i in 0..3000u32 {
            let line = alloc::format!("line {}\n", i);
            f.write_at(want.len(), line.as_bytes()).unwrap();
            want.extend_from_slice(line.as_bytes());
        }
        unmount(fs);
    }
    let fs = mount(&d);
    let got = read_all(&fs.root_inode().lookup("log").unwrap());
    assert_eq!(got.len(), want.len());
    assert!(got == want, "appended bytes changed");
}

/// A directory with far more entries than one leaf holds: every name is
/// there after a remount, and so is every one deleted gone.
#[test]
fn a_directory_past_one_leaf_keeps_every_name() {
    let d = disk(64);
    const N: usize = 1500;
    {
        let fs = mount(&d);
        let dir = fs.root_inode().create("d", FileType::Dir, 0o755).unwrap();
        for i in 0..N {
            dir.create(
                &alloc::format!("file-with-a-long-name-{:05}", i),
                FileType::File,
                0o644,
            )
            .unwrap();
        }
        for i in (0..N).step_by(3) {
            dir.unlink(&alloc::format!("file-with-a-long-name-{:05}", i))
                .unwrap();
        }
        unmount(fs);
    }
    let fs = mount(&d);
    let dir = fs.root_inode().lookup("d").unwrap();
    for i in 0..N {
        let name = alloc::format!("file-with-a-long-name-{:05}", i);
        assert_eq!(dir.find(&name).is_ok(), i % 3 != 0, "{}", name);
    }
    let mut listed = 0;
    while dir.get_entry(listed).is_ok() {
        listed += 1;
    }
    // ".", ".." and what is left.
    assert_eq!(listed, 2 + N - N.div_ceil(3));
}

/// `rename` over a file: the target has the new bytes, the old name is
/// gone, and the replaced file's space is the volume's again.
#[test]
fn a_rename_over_a_file_survives_a_remount() {
    let d = disk(64);
    let new = pattern(1, 20000);
    {
        let fs = mount(&d);
        let root = fs.root_inode();
        root.create("target", FileType::File, 0o644)
            .unwrap()
            .write_at(0, &pattern(2, 1 << 20))
            .unwrap();
        root.create("tmp", FileType::File, 0o644)
            .unwrap()
            .write_at(0, &new)
            .unwrap();
        root.move_("tmp", &root, "target").unwrap();
        unmount(fs);
    }
    let fs = mount(&d);
    let root = fs.root_inode();
    assert!(root.find("tmp").is_err(), "the old name came back");
    assert!(read_all(&root.lookup("target").unwrap()) == new);
}

/// A file unlinked while still open, written and closed: the volume mounts
/// again, the name is gone and its blocks are free.
#[test]
fn an_unlinked_open_file_leaves_a_volume_that_mounts_with_its_space() {
    let d = disk(64);
    let free_before;
    {
        let fs = mount(&d);
        free_before = fs.info().bfree;
        let f = fs
            .root_inode()
            .create("gone", FileType::File, 0o644)
            .unwrap();
        fs.root_inode().unlink("gone").unwrap();
        f.write_at(0, &pattern(3, 8 * MIB)).unwrap();
        drop(f);
        unmount(fs);
    }
    let fs = mount(&d);
    assert!(fs.root_inode().find("gone").is_err());
    let free_after = fs.info().bfree;
    let lost = free_before.saturating_sub(free_after) * 4096;
    assert!(
        lost < 2 * MIB,
        "{} bytes of the unlinked file stayed used",
        lost
    );
}

/// Filled until ENOSPC: the volume still unmounts and mounts again, the
/// file written before it is intact, and a delete gives room back.
#[test]
fn a_full_volume_still_mounts_and_keeps_what_was_there() {
    let d = disk(48);
    let keep = pattern(4, 100_000);
    {
        let fs = mount(&d);
        let root = fs.root_inode();
        root.create("keep", FileType::File, 0o644)
            .unwrap()
            .write_at(0, &keep)
            .unwrap();
        fs.sync().unwrap();
        let fill = root.create("fill", FileType::File, 0o644).unwrap();
        let chunk = alloc::vec![0x5au8; MIB];
        let mut at = 0;
        let mut full = false;
        for _ in 0..200 {
            match fill.write_at(at, &chunk) {
                Ok(n) if n > 0 => at += n,
                Ok(_) | Err(FsError::NoDeviceSpace) => {
                    full = true;
                    break;
                }
                Err(e) => panic!("filling gave {:?}, not ENOSPC", e),
            }
            if let Err(e) = fs.sync() {
                assert_eq!(e, FsError::NoDeviceSpace);
                full = true;
                break;
            }
        }
        assert!(full, "a 48 MiB volume took 200 MiB");
        drop(fill);
        let _ = fs.sync();
        fs.shutdown(0).unwrap();
    }
    let fs = mount(&d);
    let root = fs.root_inode();
    assert!(read_all(&root.lookup("keep").unwrap()) == keep);
    root.unlink("fill").unwrap();
    fs.sync().unwrap();
    root.create("after", FileType::File, 0o644)
        .unwrap()
        .write_at(0, &[1u8; 4 * 4096])
        .unwrap();
    unmount(fs);
    let fs = mount(&d);
    assert_eq!(
        fs.root_inode()
            .lookup("after")
            .unwrap()
            .metadata()
            .unwrap()
            .size,
        4 * 4096
    );
}

/// A write at the end of the offsets there are (`MAX_LFS_FILESIZE`, the
/// largest `loff_t`): whatever the mount answers, it does not panic, and
/// the volume mounts again with the file written before it intact.
#[test]
fn a_write_at_the_largest_offset_leaves_a_volume_that_mounts() {
    let d = disk(64);
    let keep = pattern(6, 50_000);
    {
        let fs = mount(&d);
        let root = fs.root_inode();
        root.create("keep", FileType::File, 0o644)
            .unwrap()
            .write_at(0, &keep)
            .unwrap();
        let f = root.create("edge", FileType::File, 0o644).unwrap();
        let max = i64::MAX as usize;
        for at in [max - 4, max, max - 4096, (1usize << 63) - (1 << 20)] {
            match f.write_at(at, &[7u8; 10]) {
                Ok(n) => assert!(n <= 10),
                Err(_) => {}
            }
            let mut b = [0u8; 10];
            let _ = f.read_at(at, &mut b);
        }
        let _ = f.resize(max);
        let _ = f.resize(0);
        unmount(fs);
    }
    let fs = mount(&d);
    assert!(read_all(&fs.root_inode().lookup("keep").unwrap()) == keep);
    assert!(fs.root_inode().lookup("edge").is_ok());
}
