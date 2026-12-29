use super::*;
use alloc::vec;
use core::sync::atomic::AtomicUsize as Counter;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

/// A loop device no other test uses: indices from 2000 up, one per call.
fn fresh() -> Arc<LoopBlock> {
    static NEXT: Counter = Counter::new(2000);
    let i = NEXT.fetch_add(1, Ordering::Relaxed);
    add(i).expect("a fresh index")
}

/// A ramfs file of `len` bytes, each byte its offset mod 251.
fn image(len: usize) -> Arc<dyn INode> {
    let fs = RamFS::new();
    let f = fs
        .root_inode()
        .create("img", FileType::File, 0o644)
        .unwrap();
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    f.write_at(0, &data).unwrap();
    // Keep the filesystem alive with the file: ramfs inodes hold it weakly.
    core::mem::forget(fs);
    f
}

fn backing(inode: &Arc<dyn INode>, writable: bool) -> BackingFile {
    BackingFile {
        inode: inode.clone(),
        path: String::from("/tmp/img"),
        writable,
    }
}

fn info(offset: u64, sizelimit: u64, flags: u32) -> LoopInfo64 {
    LoopInfo64 {
        offset,
        sizelimit,
        flags,
        ..LoopInfo64::default()
    }
}

#[test]
fn the_device_is_the_file_from_its_offset() {
    let f = image(64 * 1024);
    let dev = fresh();
    dev.bind(backing(&f, true), true, Some((&info(4096, 0, 0), 0)))
        .unwrap();
    assert_eq!(dev.block_count(), (64 * 1024 - 4096) / 512);
    let mut buf = vec![0u8; 1024];
    dev.read_block(2, &mut buf).unwrap();
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b as usize, (4096 + 1024 + i) % 251);
    }
    // And a write lands in the file at the same place.
    dev.write_block(0, &[0xaa; 512]).unwrap();
    let mut back = [0u8; 512];
    f.read_at(4096, &mut back).unwrap();
    assert!(back.iter().all(|&b| b == 0xaa));
    // The byte before the offset is untouched.
    let mut before = [0u8; 1];
    f.read_at(4095, &mut before).unwrap();
    assert_eq!(before[0] as usize, 4095 % 251);
}

#[test]
fn sizelimit_cuts_the_device_and_reads_past_it_are_refused() {
    let f = image(64 * 1024);
    let dev = fresh();
    dev.bind(backing(&f, true), true, Some((&info(0, 8192, 0), 0)))
        .unwrap();
    assert_eq!(dev.block_count(), 16);
    let mut buf = vec![0u8; 1024];
    assert!(dev.read_block(15, &mut buf).is_err());
    assert!(dev.read_block(14, &mut buf).is_ok());
}

#[test]
fn the_size_is_measured_at_binding_and_at_set_capacity_only() {
    let f = image(8192);
    let dev = fresh();
    dev.bind(backing(&f, true), true, None).unwrap();
    assert_eq!(dev.block_count(), 16);
    f.resize(16384).unwrap();
    assert_eq!(dev.block_count(), 16, "as Linux, until LOOP_SET_CAPACITY");
    dev.set_capacity().unwrap();
    assert_eq!(dev.block_count(), 32);
}

#[test]
fn a_hole_or_a_shrunk_file_reads_as_zeros() {
    let f = image(8192);
    let dev = fresh();
    dev.bind(backing(&f, true), true, None).unwrap();
    f.resize(1024).unwrap();
    let mut buf = vec![0xffu8; 2048];
    dev.read_block(0, &mut buf).unwrap();
    assert_eq!(buf[1023] as usize, 1023 % 251);
    assert!(buf[1024..].iter().all(|&b| b == 0));
}

#[test]
fn a_file_not_open_for_writing_makes_a_read_only_device() {
    let f = image(8192);
    let dev = fresh();
    dev.bind(backing(&f, false), true, None).unwrap();
    assert!(dev.read_only());
    assert_eq!(
        dev.status().unwrap().flags & LO_FLAGS_READ_ONLY,
        LO_FLAGS_READ_ONLY
    );
    assert!(dev.write_block(0, &[0; 512]).is_err());
    let node = BlockDev::new_loop(dev.clone());
    assert_eq!(node.write_at(0, &[1; 512]), Err(FsError::NotPermitted));
    let mut ro = [0u8; 4];
    f.read_at(0, &mut ro).unwrap();
    assert_eq!(ro, [0, 1, 2, 3], "nothing was written");
}

#[test]
fn so_does_a_node_open_only_for_reading() {
    let f = image(8192);
    let dev = fresh();
    dev.bind(backing(&f, true), false, None).unwrap();
    assert!(dev.read_only());
}

#[test]
fn a_bound_device_is_busy_and_an_unbound_one_has_no_status() {
    let f = image(8192);
    let dev = fresh();
    assert_eq!(dev.status().err(), Some(LxError::ENXIO));
    assert_eq!(dev.clear().err(), Some(LxError::ENXIO));
    assert_eq!(dev.set_status(&info(0, 0, 0)).err(), Some(LxError::ENXIO));
    dev.bind(backing(&f, true), true, None).unwrap();
    assert_eq!(
        dev.bind(backing(&f, true), true, None).err(),
        Some(LxError::EBUSY)
    );
    dev.clear().unwrap();
    assert!(!dev.is_bound());
    assert_eq!(dev.block_count(), 0);
    dev.bind(backing(&f, true), true, None).unwrap();
}

#[test]
fn only_files_and_disks_can_back_a_device() {
    let fs = RamFS::new();
    let dir = fs.root_inode().create("d", FileType::Dir, 0o755).unwrap();
    let dev = fresh();
    assert_eq!(
        dev.bind(backing(&dir, true), true, None).err(),
        Some(LxError::EINVAL)
    );
}

#[test]
fn a_device_cannot_be_its_own_backing_even_through_another() {
    let f = image(8192);
    let a = fresh();
    let b = fresh();
    let a_node: Arc<dyn INode> = Arc::new(BlockDev::new_loop(a.clone()));
    let b_node: Arc<dyn INode> = Arc::new(BlockDev::new_loop(b.clone()));
    assert_eq!(
        a.bind(backing(&a_node, true), true, None).err(),
        Some(LxError::EINVAL)
    );
    a.bind(backing(&f, true), true, None).unwrap();
    // b on a is fine, and reads a's file.
    b.bind(backing(&a_node, true), true, None).unwrap();
    let mut buf = [0u8; 512];
    b.read_block(1, &mut buf).unwrap();
    assert_eq!(buf[0] as usize, 512 % 251);
    // a on b would be a circle.
    a.clear().unwrap();
    assert_eq!(
        a.bind(backing(&b_node, true), true, None).err(),
        Some(LxError::EINVAL)
    );
}

#[test]
fn clearing_a_mounted_device_waits_for_the_mount_to_go() {
    let f = image(8192);
    let dev = fresh();
    dev.bind(backing(&f, true), true, None).unwrap();
    let node = BlockDev::new_loop(dev.clone());
    let mount = node.block_scheme();
    assert_eq!(dev.users(), 1);
    dev.clear().unwrap();
    assert!(dev.is_bound(), "held: only marked");
    assert_ne!(dev.status().unwrap().flags & LO_FLAGS_AUTOCLEAR, 0);
    // The mount still reads.
    let mut buf = [0u8; 512];
    mount.read_block(0, &mut buf).unwrap();
    drop(mount);
    assert!(!dev.is_bound(), "the last user let go");
}

#[test]
fn an_autoclear_device_lets_go_with_its_last_user() {
    let f = image(8192);
    let dev = fresh();
    dev.bind(
        backing(&f, true),
        true,
        Some((&info(0, 0, LO_FLAGS_AUTOCLEAR), 0)),
    )
    .unwrap();
    let node = BlockDev::new_loop(dev.clone());
    let one = node.block_scheme();
    let two = node.block_scheme();
    drop(one);
    assert!(dev.is_bound());
    drop(two);
    assert!(!dev.is_bound());
}

#[test]
fn set_status_keeps_what_it_may_not_change() {
    let f = image(64 * 1024);
    let dev = fresh();
    dev.bind(
        backing(&f, false),
        true,
        Some((&info(0, 0, LO_FLAGS_PARTSCAN | LO_FLAGS_AUTOCLEAR), 0)),
    )
    .unwrap();
    // Asks for nothing: AUTOCLEAR goes, PARTSCAN and READ_ONLY stay.
    dev.set_status(&info(1024, 4096, 0)).unwrap();
    let s = dev.status().unwrap();
    assert_eq!(s.flags, LO_FLAGS_PARTSCAN | LO_FLAGS_READ_ONLY);
    assert_eq!((s.offset, s.sizelimit), (1024, 4096));
    assert_eq!(dev.block_count(), 8);
    // DIRECT_IO cannot be set this way.
    dev.set_status(&info(1024, 4096, LO_FLAGS_DIRECT_IO | LO_FLAGS_AUTOCLEAR))
        .unwrap();
    assert_eq!(
        dev.status().unwrap().flags,
        LO_FLAGS_PARTSCAN | LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR
    );
    // Encryption is gone from Linux: refused.
    let mut enc = info(0, 0, 0);
    enc.encrypt_type = 1;
    assert_eq!(dev.set_status(&enc).err(), Some(LxError::EINVAL));
}

#[test]
fn configure_refuses_unknown_flags_and_bad_block_sizes() {
    let f = image(8192);
    let dev = fresh();
    let bad = info(0, 0, 0x100);
    assert_eq!(
        dev.bind(backing(&f, true), true, Some((&bad, 0))).err(),
        Some(LxError::EINVAL)
    );
    for bs in [256u32, 768, 8192] {
        assert_eq!(
            dev.bind(backing(&f, true), true, Some((&info(0, 0, 0), bs)))
                .err(),
            Some(LxError::EINVAL),
            "{bs}"
        );
    }
    assert!(!dev.is_bound(), "a refused configure binds nothing");
    dev.bind(backing(&f, true), true, Some((&info(0, 0, 0), 4096)))
        .unwrap();
    assert_eq!(dev.logical_block_size(), 4096);
    dev.set_block_size(1024).unwrap();
    assert_eq!(dev.logical_block_size(), 1024);
    dev.clear().unwrap();
    assert_eq!(dev.logical_block_size(), 512, "back to the default");
}

#[test]
fn direct_io_needs_an_offset_on_the_block() {
    let f = image(64 * 1024);
    let dev = fresh();
    dev.bind(backing(&f, true), true, Some((&info(512, 0, 0), 4096)))
        .unwrap();
    assert_eq!(dev.set_direct_io(true).err(), Some(LxError::EINVAL));
    dev.set_block_size(512).unwrap();
    dev.set_direct_io(true).unwrap();
    assert_ne!(dev.status().unwrap().flags & LO_FLAGS_DIRECT_IO, 0);
    dev.set_direct_io(false).unwrap();
    assert_eq!(dev.status().unwrap().flags & LO_FLAGS_DIRECT_IO, 0);
}

#[test]
fn change_fd_is_for_read_only_devices_and_same_sized_files() {
    let f = image(8192);
    let g = image(8192);
    let h = image(4096);
    let dev = fresh();
    dev.bind(backing(&f, true), true, None).unwrap();
    assert_eq!(
        dev.change_fd(backing(&g, false)).err(),
        Some(LxError::EINVAL)
    );
    dev.clear().unwrap();
    dev.bind(backing(&f, false), true, None).unwrap();
    assert_eq!(
        dev.change_fd(backing(&h, false)).err(),
        Some(LxError::EINVAL)
    );
    g.write_at(0, &[9; 512]).unwrap();
    dev.change_fd(backing(&g, false)).unwrap();
    let mut buf = [0u8; 512];
    dev.read_block(0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 9));
}

#[test]
fn status_names_the_backing_file() {
    let f = image(8192);
    let dev = fresh();
    let mut given = info(0, 0, 0);
    given.file_name[..8].copy_from_slice(b"/tmp/img");
    dev.bind(backing(&f, true), true, Some((&given, 0)))
        .unwrap();
    let s = dev.status().unwrap();
    let md = f.metadata().unwrap();
    assert_eq!(s.number as usize, dev.index());
    assert_eq!((s.device, s.inode), (md.dev as u64, md.inode as u64));
    assert_eq!(&s.file_name[..9], b"/tmp/img\0");
    assert_eq!(dev.backing_path().as_deref(), Some("/tmp/img"));
}

#[test]
fn loop_info64_is_laid_out_as_linux_has_it() {
    let mut i = info(0x1122, 0x3344, LO_FLAGS_AUTOCLEAR);
    i.number = 7;
    i.device = 0x0801;
    i.file_name[0] = b'x';
    i.crypt_name[0] = b'y';
    i.init = [5, 6];
    let b = i.to_bytes();
    assert_eq!(b.len(), 232);
    assert_eq!(le64(&b, 0), 0x0801);
    assert_eq!(le64(&b, 24), 0x1122);
    assert_eq!(le64(&b, 32), 0x3344);
    assert_eq!(le32(&b, 40), 7);
    assert_eq!(le32(&b, 52), LO_FLAGS_AUTOCLEAR);
    assert_eq!(b[56], b'x');
    assert_eq!(b[120], b'y');
    assert_eq!(le64(&b, 216), 5);
    assert_eq!(LoopInfo64::from_bytes(&b), i);
    assert_eq!(LOOP_CONFIG_SIZE, 304);
}

#[test]
fn the_old_loop_info_goes_both_ways_and_refuses_what_does_not_fit() {
    let mut i = info(4096, 0, LO_FLAGS_READ_ONLY);
    i.number = 3;
    i.inode = 99;
    i.file_name[..3].copy_from_slice(b"abc");
    let b = old_info::to_bytes(&i).unwrap();
    assert_eq!(b.len(), old_info::SIZE);
    let back = old_info::from_bytes(&b);
    assert_eq!(
        (back.number, back.inode, back.offset, back.flags),
        (3, 99, 4096, LO_FLAGS_READ_ONLY)
    );
    assert_eq!(&back.file_name[..3], b"abc");
    assert!(
        old_info::to_bytes(&info(1 << 33, 0, 0)).is_none(),
        "EOVERFLOW"
    );
}

#[test]
fn control_adds_removes_and_finds_free_devices() {
    let dev = fresh();
    let i = dev.index();
    assert_eq!(add(i).err(), Some(LxError::EEXIST));
    assert_eq!(control_ioctl(LOOP_CTL_ADD, i).err(), Some(LxError::EEXIST));
    let f = image(8192);
    dev.bind(backing(&f, true), true, None).unwrap();
    assert_eq!(
        control_ioctl(LOOP_CTL_REMOVE, i).err(),
        Some(LxError::EBUSY)
    );
    dev.clear().unwrap();
    assert_eq!(control_ioctl(LOOP_CTL_REMOVE, i), Ok(i));
    assert!(by_name(&alloc::format!("loop{i}")).is_none());
    assert_eq!(
        control_ioctl(LOOP_CTL_REMOVE, i).err(),
        Some(LxError::ENODEV)
    );
    assert_eq!(control_ioctl(LOOP_CTL_ADD, i), Ok(i));
    let free = control_ioctl(LOOP_CTL_GET_FREE, 0).unwrap();
    assert!(devices().iter().any(|d| d.index() == free));
    assert_eq!(control_ioctl(0x4C99, 0).err(), Some(LxError::ENOTTY));
}

#[test]
fn names_parse_only_as_the_kernel_prints_them() {
    let dev = fresh();
    let name = alloc::format!("loop{}", dev.index());
    assert!(by_name(&name).is_some());
    assert!(by_name(&alloc::format!("loop0{}", dev.index())).is_none());
    assert!(by_name("loop").is_none());
    assert!(by_name("loopx").is_none());
}

#[test]
fn the_node_is_block_major_seven_and_reads_nothing_while_unbound() {
    let dev = fresh();
    let node = BlockDev::new_loop(dev.clone());
    let md = node.metadata().unwrap();
    assert_eq!(md.type_, FileType::BlockDevice);
    assert_eq!(md.rdev, rcore_fs::vfs::make_rdev(LOOP_MAJOR, dev.index()));
    assert_eq!(md.size, 0);
    let mut buf = [0u8; 512];
    assert_eq!(node.read_at(0, &mut buf), Ok(0));
}

#[test]
fn the_node_reads_and_writes_the_file_and_stops_at_its_end() {
    let f = image(4096);
    let dev = fresh();
    dev.bind(backing(&f, true), true, None).unwrap();
    let node = BlockDev::new_loop(dev.clone());
    // Unaligned, through the node's read-modify-write.
    node.write_at(100, b"hello").unwrap();
    let mut got = [0u8; 5];
    f.read_at(100, &mut got).unwrap();
    assert_eq!(&got, b"hello");
    let mut buf = [0u8; 1024];
    assert_eq!(node.read_at(3584, &mut buf), Ok(512));
    assert_eq!(node.write_at(4096, &[1]), Err(FsError::NoDeviceSpace));
    assert_eq!(node.write_at(4000, &[1; 200]), Ok(96), "cut at the end");
}
