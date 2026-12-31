//! Swap areas as xfstests' swap group (and `swapon(8)`) see them, on a
//! btrfs made in RAM by the driver's own `mkfs`. Each test names the case
//! that needs it; they are written from what Linux documents and does,
//! not from the suite's code.

extern crate std;

use super::*;
use crate::fs::block_mount::MountBackend;
use crate::fs::btrfs_mount::byte_name_tests::Formatter;
use crate::fs::btrfs_mount::BtrfsMountFs;
use crate::fs::eclipsefs_mount::testdisk::RamDisk;
use crate::fs::{File, FileLike, OpenFlags};
use alloc::string::ToString;
use alloc::vec;

/// The areas, and the swap store an area in a file now installs, are one
/// for the whole kernel: one test at a time, with the other swap tests.
use crate::swap_reclaim::SERIAL;

/// A fresh btrfs of 64 MiB, mounted read-write, with a volume id of its
/// own (`seed`): its files are not the same as another test's.
fn mounted(seed: u8) -> Arc<BtrfsMountFs> {
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(vec![0u8; 64 * 1024 * 1024]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "S".into(),
        fsid: [seed; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    BtrfsMountFs::open(&MountBackend::Block(disk), false).unwrap()
}

/// The first page `mkswap` writes for an area of `pages` pages, with
/// `bad` pages listed.
fn header(pages: usize, bad: &[u32]) -> Vec<u8> {
    let mut p = vec![0u8; PAGE];
    p[PAGE - 10..].copy_from_slice(b"SWAPSPACE2");
    p[1024..1028].copy_from_slice(&1u32.to_ne_bytes());
    p[1028..1032].copy_from_slice(&((pages - 1) as u32).to_ne_bytes());
    p[1032..1036].copy_from_slice(&(bad.len() as u32).to_ne_bytes());
    for (i, b) in bad.iter().enumerate() {
        let at = BADPAGES + 4 * i;
        p[at..at + 4].copy_from_slice(&b.to_ne_bytes());
    }
    p
}

/// `_format_swapfile`: a `chattr +C` file of `len` bytes written whole,
/// then `mkswap` over its whole length.
fn swapfile(fs: &Arc<BtrfsMountFs>, name: &str, len: usize) -> Arc<dyn INode> {
    let f = fs.root_inode().create(name, FileType::File, 0o600).unwrap();
    f.set_fs_flags(FS_NOCOW_FL).unwrap().unwrap();
    f.write_at(0, &vec![0x61u8; len]).unwrap();
    f.write_at(0, &header(len / PAGE, &[])).unwrap();
    f
}

fn on(f: &Arc<dyn INode>, path: &str) -> LxResult<()> {
    activate(f.clone(), path.to_string(), 0)
}

fn line_of(path: &str) -> Option<String> {
    proc_swaps()
        .lines()
        .find(|l| l.starts_with(path))
        .map(String::from)
}

/// generic/472, 643: a file made with `mkswap` swaps on, `/proc/swaps`
/// lists it with the pages its header gives less the header page, and
/// `swapoff` lets it go.
#[test]
fn a_formatted_nocow_file_swaps_on_and_off() {
    let _one = SERIAL.lock();
    let fs = mounted(0x31);
    let f = swapfile(&fs, "swap", 2 << 20);
    on(&f, "/mnt/s1/swap").unwrap();
    let line = line_of("/mnt/s1/swap").expect("not listed in /proc/swaps");
    let cols: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(cols, ["/mnt/s1/swap", "file", "2044", "0", cols[4]]);
    assert!(cols[4].parse::<i32>().unwrap() < 0, "no default priority");
    assert!(is_swap(&*f));
    deactivate(&*f).unwrap();
    assert!(!is_swap(&*f));
    assert!(line_of("/mnt/s1/swap").is_none());
}

/// generic/643: a file grown after `mkswap` gives the pages its header
/// says, not its size.
#[test]
fn an_area_is_as_long_as_its_header_not_its_file() {
    let _one = SERIAL.lock();
    let fs = mounted(0x32);
    let f = swapfile(&fs, "386spart.par", 1 << 20);
    f.write_at(1 << 20, &vec![0u8; 1 << 20]).unwrap();
    on(&f, "/s2/386spart.par").unwrap();
    let line = line_of("/s2/386spart.par").unwrap();
    assert_eq!(line.split_whitespace().nth(2), Some("1020"));
    deactivate(&*f).unwrap();
}

/// generic/472 "tiny swap": three pages are one header and two to use.
/// generic/636: a header page alone is an empty area, `EINVAL`.
#[test]
fn two_pages_after_the_header_are_enough_none_is_not() {
    let _one = SERIAL.lock();
    let fs = mounted(0x33);
    let tiny = swapfile(&fs, "tiny", 3 * PAGE);
    on(&tiny, "/s3/tiny").unwrap();
    deactivate(&*tiny).unwrap();
    let empty = fs
        .root_inode()
        .create("empty", FileType::File, 0o600)
        .unwrap();
    empty.set_fs_flags(FS_NOCOW_FL).unwrap().unwrap();
    empty.write_at(0, &header(1, &[])).unwrap();
    assert_eq!(on(&empty, "/s3/empty"), Err(LxError::EINVAL));
    assert!(!is_swap(&*empty), "a refused area stayed claimed");
}

/// generic/495: a file with holes (`truncate` then `mkswap`) is `EINVAL`.
#[test]
fn a_file_with_holes_is_no_area() {
    let _one = SERIAL.lock();
    let fs = mounted(0x34);
    let f = fs
        .root_inode()
        .create("holes", FileType::File, 0o600)
        .unwrap();
    f.set_fs_flags(FS_NOCOW_FL).unwrap().unwrap();
    f.resize(10 * PAGE).unwrap();
    f.write_at(0, &header(10, &[])).unwrap();
    assert_eq!(on(&f, "/s4/holes"), Err(LxError::EINVAL));
}

/// btrfs swaps only on a file written in place (`chattr +C`).
#[test]
fn a_copy_on_write_btrfs_file_is_no_area() {
    let _one = SERIAL.lock();
    let fs = mounted(0x35);
    let f = fs
        .root_inode()
        .create("cow", FileType::File, 0o600)
        .unwrap();
    f.write_at(0, &vec![0x61u8; 16 * PAGE]).unwrap();
    f.write_at(0, &header(16, &[])).unwrap();
    assert_eq!(on(&f, "/s5/cow"), Err(LxError::EINVAL));
}

/// generic/357: a file that shares its extents with a reflinked copy is
/// `EINVAL`; generic/370: once the copy is gone it swaps on.
#[test]
fn shared_extents_keep_a_file_from_swapping_until_they_are_not() {
    let _one = SERIAL.lock();
    let fs = mounted(0x36);
    let f = swapfile(&fs, "file1", 32 * PAGE);
    let g = fs
        .root_inode()
        .create("file2", FileType::File, 0o600)
        .unwrap();
    g.set_fs_flags(FS_NOCOW_FL).unwrap().unwrap();
    f.sync_all().unwrap();
    let (src, dst) = (f.metadata().unwrap().inode, g.metadata().unwrap().inode);
    fs.remap(src as u64, 0, dst as u64, 0, 0, false).unwrap();
    assert_eq!(on(&f, "/s6/file1"), Err(LxError::EINVAL));
    drop(g);
    fs.root_inode().unlink("file2").unwrap();
    fs.root_inode().sync_all().unwrap();
    on(&f, "/s6/file1").unwrap();
    deactivate(&*f).unwrap();
}

/// generic/569, 494, 554: an area is not written, truncated or
/// reallocated; `swapon` of it again is `EBUSY`; after `swapoff` it is a
/// file like any other.
#[test]
fn an_active_area_is_kept_still() {
    let _one = SERIAL.lock();
    let fs = mounted(0x37);
    let f = swapfile(&fs, "kept", 20 * PAGE);
    let open = File::new(f.clone(), OpenFlags::RDWR, "/s7/kept".to_string());
    on(&f, "/s7/kept").unwrap();
    assert_eq!(on(&f, "/s7/kept"), Err(LxError::EBUSY));
    assert_eq!(open.write_at(PAGE as u64, b"Y"), Err(LxError::ETXTBSY));
    assert_eq!(open.write_at(PAGE as u64, b""), Err(LxError::ETXTBSY));
    assert_eq!(open.set_len(18 * PAGE as u64), Err(LxError::ETXTBSY));
    assert_eq!(deny_change(&*f), Err(LxError::ETXTBSY));
    // `may_delete`.
    assert!(is_swap_file(&f.metadata().unwrap()));
    deactivate(&*f).unwrap();
    assert_eq!(deactivate(&*f), Err(LxError::EINVAL));
    assert_eq!(open.write_at(PAGE as u64, b"Y"), Ok(1));
    assert_eq!(open.set_len(18 * PAGE as u64), Ok(()));
}

/// generic/569 verbs 3 and 4: what was stored through a shared mapping
/// before `swapon` is in the file once it is swap, and a store after it
/// through that mapping is refused (`SIGBUS`).
#[test]
fn stores_through_an_older_mapping_reach_the_file_then_fault() {
    let _one = SERIAL.lock();
    let fs = mounted(0x38);
    let f = swapfile(&fs, "mapped", 64 * PAGE);
    let (vmo, _registry) = crate::fs::store_through_mapping(&f, 16 * PAGE, b"XXXX");
    assert!(!vmo.fault_write_refused(16));
    on(&f, "/s8/mapped").unwrap();
    let mut back = [0u8; 4];
    f.read_at(16 * PAGE, &mut back).unwrap();
    assert_eq!(&back, b"XXXX", "the mapping's store was not written back");
    assert!(
        vmo.fault_write_refused(16),
        "a store into the area is allowed"
    );
    deactivate(&*f).unwrap();
    assert!(!vmo.fault_write_refused(16));
}

/// The header checks: magic, version in either byte order, bad pages.
#[test]
fn headers_are_read_as_linux_reads_them() {
    assert_eq!(
        parse_header(&header(10, &[3])).unwrap(),
        Header {
            last_page: 9,
            bad: vec![3]
        }
    );
    let mut old = header(10, &[]);
    old[PAGE - 10..].copy_from_slice(b"SWAP-SPACE");
    assert_eq!(parse_header(&old), Err(LxError::EINVAL));
    let mut v2 = header(10, &[]);
    v2[1024..1028].copy_from_slice(&2u32.to_ne_bytes());
    assert_eq!(parse_header(&v2), Err(LxError::EINVAL));
    // Written on a machine of the other byte order.
    let mut other = header(10, &[]);
    other[1024..1028].copy_from_slice(&1u32.swap_bytes().to_ne_bytes());
    other[1028..1032].copy_from_slice(&9u32.swap_bytes().to_ne_bytes());
    assert_eq!(parse_header(&other).unwrap().last_page, 9);
    // A bad page 0 (the header) or past the end.
    assert_eq!(parse_header(&header(10, &[0])), Err(LxError::EINVAL));
    assert_eq!(parse_header(&header(10, &[10])), Err(LxError::EINVAL));
    let mut many = header(10, &[]);
    many[1032..1036].copy_from_slice(&((MAX_BADPAGES + 1) as u32).to_ne_bytes());
    assert_eq!(parse_header(&many), Err(LxError::EINVAL));
    // Shorter than the header says, and all pages bad.
    let h = parse_header(&header(10, &[])).unwrap();
    assert_eq!(usable_pages(&h, 9 * PAGE), Err(LxError::EINVAL));
    assert_eq!(usable_pages(&h, 10 * PAGE + 3), Ok(9));
    let all_bad = parse_header(&header(3, &[1, 2])).unwrap();
    assert_eq!(usable_pages(&all_bad, 3 * PAGE), Err(LxError::EINVAL));
}

/// What an area cannot be on: a gap, or an extent of the wrong kind
/// (shared, inline, compressed); preallocated room is fine (generic/496).
#[test]
fn extents_must_cover_the_file() {
    assert!(extents_cover(
        vec![(0, 4096, true), (4096, 8192, true)],
        12288
    ));
    assert!(!extents_cover(
        vec![(0, 4096, true), (8192, 4096, true)],
        12288
    ));
    assert!(!extents_cover(vec![(0, 12288, false)], 12288));
    assert!(!extents_cover(vec![(0, 8192, true)], 12288));
    assert!(!extents_cover(vec![], 4096));
}

/// `/proc/swaps` escapes what would split its fields.
#[test]
fn paths_are_escaped() {
    assert_eq!(escape("/a b\\c"), "/a\\040b\\134c");
}

/// A disk of `pages` pages, formatted as a swap area, as its `/dev` node.
fn swap_disk(name: &str, pages: usize) -> (Arc<RamDisk>, Arc<dyn INode>) {
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(vec![0u8; pages * PAGE]),
    });
    disk.bytes.lock()[..PAGE].copy_from_slice(&header(pages, &[]));
    let node: Arc<dyn INode> = Arc::new(crate::fs::devfs::BlockDev::new(
        0,
        disk.clone(),
        name.to_string(),
    ));
    (disk, node)
}

/// generic/570: a disk is an area as a file is (`partition` in
/// `/proc/swaps`), and while it is one it is not written, a writable
/// shared mapping of it is refused, and a store through an older one
/// faults; it maps at all, as a disk does on Linux.
#[test]
fn a_disk_swaps_on_and_is_kept_still() {
    let _one = SERIAL.lock();
    let (disk, node) = swap_disk("swapdisk0", 64);
    let open = File::new(node.clone(), OpenFlags::RDWR, "/dev/swapdisk0".to_string());
    let (shared, _) = open
        .get_vmo_shared(0, 16 * PAGE)
        .expect("a disk does not map");
    shared.write(PAGE, b"before").unwrap();
    on(&node, "/dev/swapdisk0").unwrap();
    let line = line_of("/dev/swapdisk0").unwrap();
    let cols: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(&cols[1..4], ["partition", "252", "0"]);
    assert!(is_swap_disk("swapdisk0"));
    assert_eq!(&disk.bytes.lock()[PAGE..PAGE + 6], b"before");
    assert!(shared.fault_write_refused(1));
    assert_eq!(open.write_at(PAGE as u64, b"Y"), Err(LxError::ETXTBSY));
    deactivate(&*node).unwrap();
    assert!(!is_swap_disk("swapdisk0"));
    assert_eq!(open.write_at(PAGE as u64, b"Y"), Ok(1));
}

/// After generic/570 a mapping of the disk was gone but its page cache
/// stayed, and the next reader of the node (`btrfs check`, after a
/// filesystem on the disk had been written under it) read the old bytes:
/// at the last close, with nothing mapped, the stores are on the disk and
/// the cache is gone.
#[test]
fn a_disk_mapping_leaves_no_stale_cache_behind() {
    let _one = SERIAL.lock();
    let (disk, node) = swap_disk("staledisk0", 32);
    let open = File::new(node.clone(), OpenFlags::RDWR, "/dev/staledisk0".to_string());
    let (shared, _) = open.get_vmo_shared(0, 16 * PAGE).unwrap();
    shared.write(16 * 4096 - 8, b"mapped!!").unwrap();
    drop(shared);
    drop(open);
    assert_eq!(&disk.bytes.lock()[16 * 4096 - 8..16 * 4096], b"mapped!!");
    // Written under the node, as a mounted filesystem writes it.
    disk.bytes.lock()[16 * 4096 - 8..16 * 4096].copy_from_slice(b"from fs!");
    let again = File::new(
        node.clone(),
        OpenFlags::RDONLY,
        "/dev/staledisk0".to_string(),
    );
    let mut back = [0u8; 8];
    async_std::task::block_on(FileLike::read_at(&*again, 16 * 4096 - 8, &mut back)).unwrap();
    assert_eq!(&back, b"from fs!");
}

/// Pages of `bytes` equal to `page`, at page boundaries: where on a disk a
/// page out went.
fn found(bytes: &[u8], page: &[u8]) -> Vec<usize> {
    bytes
        .chunks(PAGE)
        .enumerate()
        .filter(|(_, c)| *c == page)
        .map(|(i, _)| i * PAGE)
        .collect()
}

/// A page that is neither the file's filler nor zeros.
fn marked(i: u8) -> Vec<u8> {
    (0..PAGE)
        .map(|b| i.wrapping_mul(31).wrapping_add((b % 251) as u8))
        .collect()
}

/// Pages out of a swap file land in its own blocks, `want` of them, on
/// `disk` under its filesystem, and come back from there.
pub(crate) fn pages_go_to_the_files_blocks(
    disk: &RamDisk,
    extents: &[(u64, u64, u64)],
    want: usize,
) {
    use zircon_object::vm::VmObject;
    assert!(
        zircon_object::vm::swap::store().is_some(),
        "a swap file installed no store"
    );
    let vmo = VmObject::new_paged(want);
    vmo.set_anon_private();
    for p in 0..want {
        vmo.write(p * PAGE, &marked(p as u8)).unwrap();
    }
    assert_eq!(vmo.swap_out(0, want).unwrap(), want);
    for p in 0..want {
        let mut waited = 0;
        let at = loop {
            let at = found(&disk.bytes.lock(), &marked(p as u8));
            if !at.is_empty() {
                break at;
            }
            assert!(waited < 500, "page {} reached the disk in no 5 s", p);
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited += 1;
        };
        assert_eq!(at.len(), 1, "page {} written more than once", p);
        let at = at[0] as u64;
        assert!(
            extents.iter().any(|&(file, dev, len)| {
                dev <= at && at + PAGE as u64 <= dev + len && file + (at - dev) >= PAGE as u64
            }),
            "page {} went to {:#x}, outside the file past its header",
            p,
            at
        );
    }
    vmo.swap_in_all().unwrap();
    for p in 0..want {
        let mut b = vec![0u8; PAGE];
        vmo.read(p * PAGE, &mut b).unwrap();
        assert_eq!(b, marked(p as u8));
    }
}

/// generic/472 and every swap test after it: an area in a btrfs file takes
/// pages, into the file's own blocks, and nothing else of the disk.
#[test]
fn a_btrfs_swap_file_takes_pages_into_its_own_blocks() {
    let _one = SERIAL.lock();
    zircon_object::vm::swap::set_store(None);
    let disk = Arc::new(RamDisk {
        bytes: Mutex::new(vec![0u8; 64 * 1024 * 1024]),
    });
    let opts = btrfs::mkfs::MkfsOptions {
        label: "S".into(),
        fsid: [0x3a; 16],
        chunk_uuid: [1; 16],
        dev_uuid: [2; 16],
        subvol_uuid: [3; 16],
        now: (1_700_000_000, 0),
    };
    btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
    let fs = BtrfsMountFs::open(&MountBackend::Block(disk.clone()), false).unwrap();
    let f = swapfile(&fs, "swap", 1 << 20);
    on(&f, "/mnt/s9/swap").unwrap();
    let (_, extents) = crate::fs::btrfs_mount::btrfs_inode_of(&f)
        .unwrap()
        .swap_extents(1 << 20)
        .unwrap()
        .unwrap();
    pages_go_to_the_files_blocks(&disk, &extents, 8);
    deactivate(&*f).unwrap();
    assert!(zircon_object::vm::swap::store().is_none());
}
