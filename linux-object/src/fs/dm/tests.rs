//! Device-mapper: the tables, the targets and the ioctl buffers, against
//! what Linux's `dm-ioctl.c` and the targets do with the same input.

use super::target::{self, Opener, Under};
use super::*;
use alloc::string::ToString;
use zcore_drivers::scheme::BlockScheme;

/// A disk in memory, which counts its flushes.
struct MemDisk {
    data: Mutex<Vec<u8>>,
    flushes: AtomicUsize,
}

impl MemDisk {
    fn new(sectors: usize) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(vec![0u8; sectors * SECTOR]),
            flushes: AtomicUsize::new(0),
        })
    }
    fn bytes(&self, at: usize, len: usize) -> Vec<u8> {
        self.data.lock()[at..at + len].to_vec()
    }
}

impl Scheme for MemDisk {
    fn name(&self) -> &str {
        "mem"
    }
}

impl BlockScheme for MemDisk {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        let d = self.data.lock();
        let at = block_id * SECTOR;
        if at + buf.len() > d.len() {
            return Err(DeviceError::InvalidParam);
        }
        buf.copy_from_slice(&d[at..at + buf.len()]);
        Ok(())
    }
    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        let mut d = self.data.lock();
        let at = block_id * SECTOR;
        if at + buf.len() > d.len() {
            return Err(DeviceError::InvalidParam);
        }
        d[at..at + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> DeviceResult {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn block_count(&self) -> usize {
        self.data.lock().len() / SECTOR
    }
}

/// Disks by name: `a` is 7:0, `b` 7:1, and so on.
struct Disks(Vec<(&'static str, Arc<MemDisk>)>);

impl Opener for Disks {
    fn open(&self, spec: &str) -> LxResult<Under> {
        let i = self
            .0
            .iter()
            .position(|(n, _)| *n == spec)
            .ok_or(LxError::ENXIO)?;
        Ok(Under {
            rdev: rcore_fs::vfs::make_rdev(7, i),
            block: self.0[i].1.clone(),
        })
    }
}

fn table(lines: &[(u64, u64, &str, &str)], disks: &dyn Opener) -> LxResult<Table> {
    let specs: Vec<(u64, u64, String, String)> = lines
        .iter()
        .map(|(s, l, t, a)| (*s, *l, t.to_string(), a.to_string()))
        .collect();
    build_table(&specs, false, disks)
}

#[test]
fn a_linear_table_reads_and_writes_the_disk_from_its_offset() {
    let a = MemDisk::new(64);
    let disks = Disks(vec![("a", a.clone())]);
    let t = table(&[(0, 16, "linear", "a 8")], &disks).unwrap();
    assert_eq!(t.sectors(), 16);
    let mut buf = vec![0x5au8; 1024];
    t.each(2, 1024, |s, at, r| s.target.write(at, &buf[r]))
        .unwrap();
    assert_eq!(a.bytes(10 * SECTOR, 1024), vec![0x5a; 1024]);
    buf.fill(0);
    let len = buf.len();
    t.each(2, len, |s, at, r| s.target.read(at, &mut buf[r]))
        .unwrap();
    assert_eq!(buf, vec![0x5a; 1024]);
    assert_eq!(t.slots[0].target.status(true), "7:0 8");
}

#[test]
fn a_request_across_two_targets_is_cut_where_the_first_ends() {
    let a = MemDisk::new(16);
    let b = MemDisk::new(16);
    let disks = Disks(vec![("a", a.clone()), ("b", b.clone())]);
    let t = table(&[(0, 4, "linear", "a 0"), (4, 4, "linear", "b 0")], &disks).unwrap();
    let buf: Vec<u8> = (0..4 * SECTOR).map(|i| (i / SECTOR) as u8 + 1).collect();
    t.each(2, buf.len(), |s, at, r| s.target.write(at, &buf[r]))
        .unwrap();
    assert_eq!(a.bytes(2 * SECTOR, SECTOR), vec![1; SECTOR]);
    assert_eq!(a.bytes(3 * SECTOR, SECTOR), vec![2; SECTOR]);
    assert_eq!(b.bytes(0, SECTOR), vec![3; SECTOR]);
    assert_eq!(b.bytes(SECTOR, SECTOR), vec![4; SECTOR]);
    // Past the end of the table is no sector of it.
    assert!(t.each(7, 2 * SECTOR, |_, _, _| Ok(())).is_err());
}

#[test]
fn a_table_with_a_gap_an_empty_target_or_an_unknown_type_is_refused() {
    let disks = Disks(vec![("a", MemDisk::new(16))]);
    let gap = table(&[(0, 4, "linear", "a 0"), (5, 4, "linear", "a 4")], &disks);
    assert_eq!(gap.err(), Some(LxError::EINVAL));
    let not_at_zero = table(&[(1, 4, "linear", "a 0")], &disks);
    assert_eq!(not_at_zero.err(), Some(LxError::EINVAL));
    let empty = table(&[(0, 0, "zero", "")], &disks);
    assert_eq!(empty.err(), Some(LxError::EINVAL));
    let unknown = table(&[(0, 4, "snapshot-merge", "a")], &disks);
    assert_eq!(unknown.err(), Some(LxError::EINVAL));
    // `device_area_is_invalid`: more of the disk than it has.
    let too_big = table(&[(0, 16, "linear", "a 1")], &disks);
    assert_eq!(too_big.err(), Some(LxError::EINVAL));
    let no_disk = table(&[(0, 4, "linear", "zz 0")], &disks);
    assert_eq!(no_disk.err(), Some(LxError::ENXIO));
}

#[test]
fn error_fails_everything_and_zero_reads_zeros_and_keeps_nothing() {
    let disks = Disks(vec![("a", MemDisk::new(16))]);
    let t = table(&[(0, 4, "error", "a 0"), (4, 4, "zero", "")], &disks).unwrap();
    let mut buf = vec![7u8; SECTOR];
    assert!(t.slots[0].target.read(0, &mut buf).is_err());
    assert!(t.slots[0].target.write(0, &buf).is_err());
    t.slots[1].target.write(0, &buf).unwrap();
    t.slots[1].target.read(0, &mut buf).unwrap();
    assert_eq!(buf, vec![0; SECTOR]);
}

#[test]
fn flakey_down_with_drop_writes_acks_writes_and_keeps_none_but_reads_the_disk() {
    let a = MemDisk::new(16);
    a.write_block(0, &[9u8; SECTOR]).unwrap();
    let disks = Disks(vec![("a", a.clone())]);
    // xfstests' FLAKEY_TABLE_DROP: always down, writes dropped.
    let t = table(&[(0, 16, "flakey", "a 0 0 180 1 drop_writes")], &disks).unwrap();
    let f = &t.slots[0].target;
    f.write(0, &[1u8; SECTOR]).unwrap();
    f.flush().unwrap();
    assert_eq!(a.bytes(0, SECTOR), vec![9; SECTOR], "the write was dropped");
    assert_eq!(a.flushes.load(Ordering::Relaxed), 0, "so was the flush");
    let mut buf = vec![0u8; SECTOR];
    f.read(0, &mut buf).unwrap();
    assert_eq!(buf, vec![9; SECTOR]);
    assert_eq!(f.status(true), "7:0 0 0 180 1 drop_writes");
}

#[test]
fn flakey_up_passes_everything_and_down_with_no_feature_fails_everything() {
    let a = MemDisk::new(16);
    let disks = Disks(vec![("a", a.clone())]);
    // FLAKEY_TABLE: always up.
    let up = table(&[(0, 16, "flakey", "a 0 180 0")], &disks).unwrap();
    up.slots[0].target.write(1, &[3u8; SECTOR]).unwrap();
    assert_eq!(a.bytes(SECTOR, SECTOR), vec![3; SECTOR]);
    // No features: down fails everything, and the table says so.
    assert_eq!(
        up.slots[0].target.status(true),
        "7:0 0 180 0 2 error_reads error_writes"
    );
    let down = table(&[(0, 16, "flakey", "a 0 0 1")], &disks).unwrap();
    let mut buf = vec![0u8; SECTOR];
    assert!(down.slots[0].target.read(1, &mut buf).is_err());
    assert!(down.slots[0].target.write(1, &buf).is_err());
    assert_eq!(
        down.slots[0].target.status(true),
        "7:0 0 0 1 2 error_reads error_writes"
    );
    let err_w = table(&[(0, 16, "flakey", "a 0 0 1 1 error_writes")], &disks).unwrap();
    err_w.slots[0].target.read(1, &mut buf).unwrap();
    assert!(err_w.slots[0].target.write(1, &buf).is_err());
}

#[test]
fn flakey_refuses_what_linux_refuses() {
    let disks = Disks(vec![("a", MemDisk::new(16))]);
    for args in [
        "a 0 0 0",
        "a 0 1",
        "a 0 0 1 2 drop_writes error_writes",
        "a 0 0 1 1 bogus",
        "a 0 0 1 2 drop_writes",
        "a 0 0 1 5 corrupt_bio_byte 1 w 0 0 drop_writes",
    ] {
        assert!(
            table(&[(0, 16, "flakey", args)], &disks).is_err(),
            "{} must be refused",
            args
        );
    }
}

#[test]
fn flakey_corrupt_bio_byte_on_reads_changes_that_byte_while_down() {
    let a = MemDisk::new(16);
    a.write_block(0, &[1u8; SECTOR]).unwrap();
    let disks = Disks(vec![("a", a.clone())]);
    let t = table(
        &[(0, 16, "flakey", "a 0 0 1 5 corrupt_bio_byte 3 r 255 0")],
        &disks,
    )
    .unwrap();
    let mut buf = vec![0u8; SECTOR];
    t.slots[0].target.read(0, &mut buf).unwrap();
    assert_eq!(&buf[..4], &[1, 1, 255, 1]);
    assert_eq!(a.bytes(2, 1), vec![1], "the disk is as it was");
}

/// The entries of a log-writes log: `(sector, nr_sectors, flags, mark)`.
fn log_entries(log: &MemDisk) -> Vec<(u64, u64, u64, String)> {
    let sb = log.bytes(0, 32);
    assert_eq!(rd64(&sb, 0), target::WRITE_LOG_MAGIC);
    assert_eq!(rd64(&sb, 8), target::WRITE_LOG_VERSION);
    let n = rd64(&sb, 16);
    let mut out = Vec::new();
    let mut at = 1usize;
    for _ in 0..n {
        let e = log.bytes(at * SECTOR, SECTOR);
        let (sector, nr, flags, dlen) = (rd64(&e, 0), rd64(&e, 8), rd64(&e, 16), rd64(&e, 24));
        let mark = match flags & target::LOG_MARK_FLAG {
            0 => String::new(),
            _ => String::from(core::str::from_utf8(&e[32..32 + dlen as usize]).unwrap()),
        };
        out.push((sector, nr, flags, mark));
        at += 1 + nr as usize;
    }
    out
}

#[test]
fn log_writes_logs_writes_at_their_flush_and_marks_in_between() {
    let dev = MemDisk::new(64);
    let log = MemDisk::new(256);
    let disks = Disks(vec![("d", dev.clone()), ("l", log.clone())]);
    let t = table(&[(0, 64, "log-writes", "d l")], &disks).unwrap();
    let lw = &t.slots[0].target;
    lw.write(4, &[0xab; 2 * SECTOR]).unwrap();
    assert_eq!(
        dev.bytes(4 * SECTOR, SECTOR),
        vec![0xab; SECTOR],
        "the disk has it at once"
    );
    // A mark before the flush comes before the write in the log, as in
    // Linux, where unflushed writes wait for their flush.
    assert_eq!(lw.message(&["mark", "one"]), Ok(None));
    lw.flush().unwrap();
    lw.message(&["mark", "two"]).unwrap();
    let e = log_entries(&log);
    assert_eq!(e.len(), 4);
    assert_eq!(e[0], (0, 0, target::LOG_MARK_FLAG, String::from("one")));
    assert_eq!(e[1], (4, 2, 0, String::new()));
    assert_eq!(
        log.bytes(3 * SECTOR, SECTOR),
        vec![0xab; SECTOR],
        "its data after it"
    );
    assert_eq!(e[2].2, target::LOG_FLUSH_FLAG | target::LOG_FUA_FLAG);
    assert_eq!(e[3].3, "two");
    assert_eq!(lw.status(false), "4 6");
    assert_eq!(lw.status(true), "7:0 7:1");
    assert!(lw.message(&["bogus", "x"]).is_err());
    // The table going is the log's end, with what was still waiting.
    lw.write(0, &[1u8; SECTOR]).unwrap();
    drop(t);
    let e = log_entries(&log);
    assert_eq!(e.len(), 6);
    assert_eq!(e[4].0, 0);
    assert_eq!(e[5].3, "dm-log-writes-end");
}

#[test]
fn split_args_keeps_an_escaped_space_in_its_word() {
    assert_eq!(
        split_args("  a\\ b  c\t d "),
        vec![String::from("a b"), String::from("c"), String::from("d")]
    );
    assert!(split_args("   ").is_empty());
}

/// A `DM_TABLE_LOAD` buffer as libdevmapper builds it: specs after the
/// `struct dm_ioctl`, each `next` from the start of the one before.
fn load_buffer(name: &str, lines: &[(u64, u64, &str, &str)]) -> Vec<u8> {
    let mut b = vec![0u8; DM_IOCTL_SIZE];
    put_cstr(&mut b[O_NAME..O_NAME + DM_NAME_LEN], name);
    for (start, len, ty, args) in lines {
        let at = b.len();
        let size = align8(SPEC_SIZE + args.len() + 1);
        b.resize(at + size, 0);
        wr64(&mut b, at, *start);
        wr64(&mut b, at + 8, *len);
        wr32(&mut b, at + 20, size as u32);
        put_cstr(&mut b[at + 24..at + 40], ty);
        b[at + SPEC_SIZE..at + SPEC_SIZE + args.len()].copy_from_slice(args.as_bytes());
    }
    let n = b.len();
    wr32(&mut b, 0, VERSION[0]);
    wr32(&mut b, 4, VERSION[1]);
    wr32(&mut b, O_DATA_SIZE, n as u32);
    wr32(&mut b, O_DATA_START, DM_IOCTL_SIZE as u32);
    wr32(&mut b, O_TARGET_COUNT, lines.len() as u32);
    b
}

#[test]
fn parse_specs_reads_what_libdevmapper_writes() {
    let b = load_buffer(
        "x",
        &[(0, 8, "linear", "/dev/loop0 0"), (8, 8, "error", "")],
    );
    let specs = parse_specs(&b, DM_IOCTL_SIZE, 2).unwrap();
    assert_eq!(
        specs[0],
        (0, 8, String::from("linear"), String::from("/dev/loop0 0"))
    );
    assert_eq!(specs[1], (8, 8, String::from("error"), String::new()));
    // A count past what is there, or none at all.
    assert!(parse_specs(&b, DM_IOCTL_SIZE, 3).is_err());
    assert!(parse_specs(&b, DM_IOCTL_SIZE, 0).is_err());
    // A first spec inside the `struct dm_ioctl`, or not aligned.
    assert!(parse_specs(&b, 8, 1).is_err());
    assert!(parse_specs(&b, DM_IOCTL_SIZE + 4, 1).is_err());
}

/// A host whose disks are none: tables here are of `error` and `zero`.
struct NoDisks;

impl DmHost for NoDisks {
    fn lookup(&self, _path: &str) -> LxResult<Arc<dyn INode>> {
        Err(LxError::ENOENT)
    }
    fn sync(&self) {}
}

fn call(nr: u32, buf: Vec<u8>) -> (LxResult, Params) {
    let mut p = Params { buf };
    let r = handle(nr, &mut p, &NoDisks);
    (r, p)
}

fn named(name: &str, extra: usize) -> Vec<u8> {
    let mut b = vec![0u8; DM_IOCTL_SIZE + extra];
    put_cstr(&mut b[O_NAME..O_NAME + DM_NAME_LEN], name);
    let n = b.len();
    wr32(&mut b, O_DATA_SIZE, n as u32);
    b
}

#[test]
fn create_load_resume_status_and_remove_as_dmsetup_does_them() {
    let name = "dmtest-cycle";
    let (r, p) = call(DM_DEV_CREATE_CMD, named(name, 0));
    r.unwrap();
    let (major, minor) = decode_dev(p.dev());
    assert_eq!(major, DM_MAJOR);
    assert_eq!(p.flags() & DM_ACTIVE_PRESENT_FLAG, 0, "no table yet");
    // The same name again is EBUSY.
    assert_eq!(
        call(DM_DEV_CREATE_CMD, named(name, 0)).0,
        Err(LxError::EBUSY)
    );

    let (r, p) = call(DM_TABLE_LOAD_CMD, load_buffer(name, &[(0, 16, "zero", "")]));
    r.unwrap();
    assert_ne!(p.flags() & DM_INACTIVE_PRESENT_FLAG, 0);
    let dev = by_minor(minor).unwrap();
    assert_eq!(
        dev.block_count(),
        0,
        "a loaded table is not live until the resume"
    );

    let (r, p) = call(DM_DEV_SUSPEND_CMD, named(name, 0));
    r.unwrap();
    assert_ne!(p.flags() & DM_ACTIVE_PRESENT_FLAG, 0);
    assert_eq!(p.flags() & DM_INACTIVE_PRESENT_FLAG, 0);
    assert_eq!(dev.block_count(), 16);
    assert_eq!(p.target_count(), 1);

    // `dmsetup table`: one spec, and its text.
    let mut b = named(name, 4096);
    wr32(&mut b, O_FLAGS, DM_STATUS_TABLE_FLAG);
    let (r, p) = call(DM_TABLE_STATUS_CMD, b);
    r.unwrap();
    let start = p.data_start();
    assert_eq!(start, DM_IOCTL_SIZE);
    assert_eq!(rd64(&p.buf, start + 8), 16);
    assert_eq!(cstr(&p.buf[start + 24..start + 40]), "zero");
    assert_eq!(p.data_size(), start + SPEC_SIZE + 1);

    // Suspended and back.
    let mut b = named(name, 0);
    wr32(&mut b, O_FLAGS, DM_SUSPEND_FLAG | DM_SKIP_LOCKFS_FLAG);
    let (r, p) = call(DM_DEV_SUSPEND_CMD, b);
    r.unwrap();
    assert_ne!(p.flags() & DM_SUSPEND_FLAG, 0);
    assert!(dev.suspended());
    call(DM_DEV_SUSPEND_CMD, named(name, 0)).0.unwrap();
    assert!(!dev.suspended());

    // Held, it stays; deferred, it goes with its holder.
    let user = DmUser::new(dev.clone());
    assert_eq!(
        call(DM_DEV_REMOVE_CMD, named(name, 0)).0,
        Err(LxError::EBUSY)
    );
    let mut b = named(name, 0);
    wr32(&mut b, O_FLAGS, DM_DEFERRED_REMOVE);
    let (r, p) = call(DM_DEV_REMOVE_CMD, b);
    r.unwrap();
    assert_ne!(p.flags() & DM_DEFERRED_REMOVE, 0, "still there, marked");
    assert!(by_name(name).is_some());
    drop(user);
    assert!(by_name(name).is_none(), "gone with its last holder");
    assert_eq!(
        call(DM_DEV_STATUS_CMD, named(name, 0)).0,
        Err(LxError::ENXIO)
    );
}

#[test]
fn list_devices_and_versions_are_laid_out_as_linux_lays_them() {
    let (r, _) = call(DM_DEV_CREATE_CMD, named("dmtest-list-a", 0));
    r.unwrap();
    let mut b = vec![0u8; DM_IOCTL_SIZE + 4096];
    let n = b.len();
    wr32(&mut b, O_DATA_SIZE, n as u32);
    put_cstr(&mut b[O_NAME..O_NAME + DM_NAME_LEN], "dmtest-list-");
    let (r, p) = call(DM_LIST_DEVICES_CMD, b.clone());
    r.unwrap();
    let at = p.data_start();
    assert_ne!(rd64(&p.buf, at), 0);
    assert_eq!(rd32(&p.buf, at + 8), 0, "one device: no next");
    assert_eq!(cstr(&p.buf[at + 12..]), "dmtest-list-a");

    let (r, p) = call(DM_LIST_VERSIONS_CMD, b);
    r.unwrap();
    let mut at = p.data_start();
    let mut names = Vec::new();
    loop {
        names.push(String::from(cstr(&p.buf[at + 16..])));
        let next = rd32(&p.buf, at) as usize;
        if next == 0 {
            break;
        }
        at += next;
    }
    for t in ["linear", "error", "zero", "flakey", "log-writes"] {
        assert!(names.iter().any(|n| n == t), "{} in {:?}", t, names);
    }
    let minor = by_name("dmtest-list-a").unwrap().minor;
    remove_device(minor, false).unwrap();
}

#[test]
fn rename_moves_the_name_and_a_uuid_is_set_once() {
    call(DM_DEV_CREATE_CMD, named("dmtest-ren-a", 0)).0.unwrap();
    let mut b = named("dmtest-ren-a", 64);
    wr32(&mut b, O_DATA_START, DM_IOCTL_SIZE as u32);
    b[DM_IOCTL_SIZE..DM_IOCTL_SIZE + 12].copy_from_slice(b"dmtest-ren-b");
    call(DM_DEV_RENAME_CMD, b).0.unwrap();
    assert!(by_name("dmtest-ren-a").is_none());
    let d = by_name("dmtest-ren-b").unwrap();
    let mut b = named("dmtest-ren-b", 64);
    wr32(&mut b, O_DATA_START, DM_IOCTL_SIZE as u32);
    wr32(&mut b, O_FLAGS, DM_UUID_FLAG);
    b[DM_IOCTL_SIZE..DM_IOCTL_SIZE + 4].copy_from_slice(b"U-01");
    call(DM_DEV_RENAME_CMD, b.clone()).0.unwrap();
    assert_eq!(d.uuid().as_deref(), Some("U-01"));
    // A second one is refused; the same one is taken (EBUSY), as in Linux.
    assert_eq!(call(DM_DEV_RENAME_CMD, b.clone()).0, Err(LxError::EBUSY));
    b[DM_IOCTL_SIZE..DM_IOCTL_SIZE + 4].copy_from_slice(b"U-02");
    assert_eq!(call(DM_DEV_RENAME_CMD, b).0, Err(LxError::EINVAL));
    remove_device(d.minor, false).unwrap();
}

#[test]
fn names_dmsetup_cannot_make_a_node_of_are_refused() {
    for bad in ["control", "a/b", ".", ".."] {
        assert_eq!(
            create(bad, None, None).err(),
            Some(LxError::EINVAL),
            "{}",
            bad
        );
    }
}

#[test]
fn the_dev_field_encodes_as_huge_encode_dev() {
    assert_eq!(encode_dev(rcore_fs::vfs::make_rdev(253, 3)), (253 << 8) | 3);
    assert_eq!(decode_dev((253 << 8) | 3), (253, 3));
    assert_eq!(decode_dev((7 << 8) | 0x12 | (0x100 << 12)), (7, 0x112));
}

/// Disks for the thin tests, numbered 7:200 on: the pools are found by
/// their metadata disk's number, which no other test uses.
struct ThinDisks(Vec<(&'static str, Arc<MemDisk>)>);

impl ThinDisks {
    fn rdev(&self, name: &str) -> usize {
        let i = self.0.iter().position(|(n, _)| *n == name).unwrap();
        rcore_fs::vfs::make_rdev(7, 200 + i)
    }
}

impl Opener for ThinDisks {
    fn open(&self, spec: &str) -> LxResult<Under> {
        let i = self
            .0
            .iter()
            .position(|(n, _)| *n == spec)
            .ok_or(LxError::ENXIO)?;
        Ok(Under {
            rdev: rcore_fs::vfs::make_rdev(7, 200 + i),
            block: self.0[i].1.clone(),
        })
    }
}

#[test]
fn thin_devices_fill_their_blocks_on_write_share_them_with_snapshots_and_persist() {
    use super::thin::{ThinDev, ThinPool};
    // 16 blocks of 64 KiB; `p` stands for the pool's own mapped device.
    let (m, d) = (MemDisk::new(8192), MemDisk::new(128 * 16));
    let disks = ThinDisks(vec![
        ("m", m.clone()),
        ("d", d.clone()),
        ("p", MemDisk::new(8)),
    ]);
    let pool = ThinPool::new(&["m", "d", "128", "4"], 128 * 16, &disks).unwrap();
    // No pool is bound to `p` until its table goes live.
    assert!(ThinDev::new(&["p", "1"], &disks).is_err());
    pool.preresume(disks.rdev("p")).unwrap();
    assert_eq!(
        ThinDev::new(&["p", "1"], &disks).err(),
        Some(LxError::ENODATA)
    );
    assert_eq!(pool.message(&["create_thin", "1"]).unwrap(), None);
    assert_eq!(pool.message(&["create_thin", "1"]), Err(LxError::EEXIST));
    assert_eq!(pool.status(true), "7:200 7:201 128 4 0 ");
    let t1 = ThinDev::new(&["p", "1"], &disks).unwrap();
    assert_eq!(t1.status(false), "0 -");
    assert_eq!(t1.status(true), "7:202 1");

    let mut buf = vec![0xffu8; 1024];
    t1.read(130, &mut buf).unwrap();
    assert_eq!(buf, vec![0; 1024], "nothing written reads zeros");
    t1.write(130, &[0x11; 1024]).unwrap();
    assert_eq!(t1.status(false), "128 255");
    t1.read(130, &mut buf).unwrap();
    assert_eq!(buf, vec![0x11; 1024]);
    // Data block 0, two sectors in; the rest of the block zeroed.
    assert_eq!(d.bytes(2 * SECTOR, 1024), vec![0x11; 1024]);

    pool.message(&["create_snap", "2", "1"]).unwrap();
    let t2 = ThinDev::new(&["p", "2"], &disks).unwrap();
    t1.write(130, &[0x22; 512]).unwrap();
    t2.read(130, &mut buf).unwrap();
    assert_eq!(buf, vec![0x11; 1024], "the snapshot keeps what was shared");
    t1.read(130, &mut buf).unwrap();
    assert_eq!(&buf[..512], &[0x22; 512][..]);
    assert_eq!(
        &buf[512..],
        &[0x11; 512][..],
        "the copy has the rest of the block"
    );
    let st = pool.status(false);
    let meta: Vec<&str> = st.split(' ').nth(1).unwrap().split('/').collect();
    assert_eq!(meta[1], "1024");
    assert!(meta[0].parse::<u64>().unwrap() > 1, "{}", st);
    assert!(
        st.ends_with(" 2/16 - rw discard_passdown queue_if_no_space - 256 "),
        "{}",
        st
    );
    pool.flush().unwrap();
    thin_check(&m);
    assert_eq!(pool.message(&["delete", "2"]), Err(LxError::EBUSY));

    // Out of space: the write fails and the pool says so.
    let mut failed = false;
    for vb in 2..40u64 {
        if t1.write(vb * 128, &[1; 512]).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed);
    assert!(pool.status(false).contains(" 16/16 - out_of_data_space "));

    // What it knows is on the metadata disk: a pool made again finds it.
    t1.flush().unwrap();
    drop((t1, t2, pool));
    let pool = ThinPool::new(
        &["m", "d", "128", "4", "1", "error_if_no_space"],
        128 * 32,
        &disks,
    )
    .unwrap();
    pool.preresume(disks.rdev("p")).unwrap();
    assert!(
        pool.status(false).contains(" 16/32 "),
        "{}",
        pool.status(false)
    );
    assert_eq!(pool.status(true), "7:200 7:201 128 4 1 error_if_no_space ");
    let t2 = ThinDev::new(&["p", "2"], &disks).unwrap();
    t2.read(130, &mut buf).unwrap();
    assert_eq!(buf, vec![0x11; 1024]);
    drop(t2);
    pool.message(&["delete", "2"]).unwrap();
    thin_check(&m);
    assert!(
        pool.status(false).contains(" 15/32 "),
        "{}",
        pool.status(false)
    );
    // A smaller pool than it was is refused on resume.
    let small = ThinPool::new(&["m", "d", "128", "4"], 128 * 8, &disks).unwrap();
    assert_eq!(small.preresume(disks.rdev("p")), Err(LxError::EINVAL));
    // Block sizes that are not multiples of 64 KiB are refused.
    assert!(ThinPool::new(&["m", "d", "100", "4"], 128 * 8, &disks).is_err());
}

#[test]
fn a_snapshot_keeps_the_origin_as_it_was_and_goes_invalid_when_its_cow_fills() {
    use super::snap::{Origin, Snapshot};
    // 7:200+ numbering; the origin is `o` (64 KiB), chunks of 8 sectors.
    let (o, cow) = (MemDisk::new(128), MemDisk::new(8 * 6));
    let disks = ThinDisks(vec![
        ("pad0", MemDisk::new(8)),
        ("pad1", MemDisk::new(8)),
        ("pad2", MemDisk::new(8)),
        ("pad3", MemDisk::new(8)),
        ("o", o.clone()),
        ("c", cow.clone()),
    ]);
    o.write_block(0, &[0xaa; 128 * SECTOR]).unwrap();
    assert!(
        Snapshot::new(&["o", "o", "P", "8"], &disks).is_err(),
        "COW = origin"
    );
    assert!(
        Snapshot::new(&["o", "c", "P", "6"], &disks).is_err(),
        "not a power of 2"
    );
    assert!(Snapshot::new(&["o", "c", "X", "8"], &disks).is_err());
    let snap = Snapshot::new(&["o", "c", "P", "8"], &disks).unwrap();
    // A new store: the header ("SnAp", valid, version 1, chunk 8).
    assert_eq!(&cow.bytes(0, 4), &0x7041_6e53u32.to_le_bytes());
    assert_eq!(snap.status(true), "7:204 7:205 P 8");
    assert_eq!(snap.status(false), "16/48 16");
    snap.preresume(0).unwrap();
    let origin = Origin::new(&["o"], 128, &disks).unwrap();

    // The origin changes chunk 1: the snapshot still reads the old bytes.
    origin.write(9, &[0x11; SECTOR]).unwrap();
    let mut buf = vec![0u8; 2 * SECTOR];
    snap.read(8, &mut buf).unwrap();
    assert_eq!(buf, vec![0xaa; 2 * SECTOR]);
    origin.read(8, &mut buf).unwrap();
    assert_eq!(&buf[SECTOR..], &[0x11; SECTOR][..]);
    // Chunk 2 of the COW (0 header, 1 metadata) has the copy, and the
    // metadata area says so: old 1, new 2.
    assert_eq!(cow.bytes(2 * 8 * SECTOR, SECTOR), vec![0xaa; SECTOR]);
    assert_eq!(
        cow.bytes(8 * SECTOR, 16),
        [1u64.to_le_bytes(), 2u64.to_le_bytes()].concat()
    );
    assert_eq!(snap.status(false), "24/48 16");

    // A write to the snapshot is its own; the origin keeps its bytes.
    snap.write(16, &[0x22; SECTOR]).unwrap();
    snap.read(16, &mut buf).unwrap();
    assert_eq!(&buf[..SECTOR], &[0x22; SECTOR][..]);
    assert_eq!(
        &buf[SECTOR..],
        &[0xaa; SECTOR][..],
        "the rest of the chunk copied"
    );
    origin.read(16, &mut buf).unwrap();
    assert_eq!(buf, vec![0xaa; 2 * SECTOR]);

    // Read back from the disk: the same exceptions.
    let again = Snapshot::new(&["o", "c", "P", "8"], &disks).unwrap();
    again.read(8, &mut buf).unwrap();
    assert_eq!(buf, vec![0xaa; 2 * SECTOR]);
    assert_eq!(again.status(false), "32/48 16");
    drop(again);

    // Six COW chunks: two more copies fill it, the next invalidates it.
    origin.write(24, &[3; SECTOR]).unwrap();
    origin.write(32, &[4; SECTOR]).unwrap();
    origin.write(40, &[5; SECTOR]).unwrap();
    assert_eq!(snap.status(false), "Invalid");
    assert!(snap.read(0, &mut buf).is_err());
    origin.read(40, &mut buf).unwrap();
    assert_eq!(
        &buf[..SECTOR],
        &[5; SECTOR][..],
        "the origin goes on without it"
    );
    assert_eq!(
        &cow.bytes(4, 4),
        &0u32.to_le_bytes(),
        "the header says invalid"
    );
}

#[test]
fn striped_takes_chunks_from_each_disk_in_turn() {
    let (a, b) = (MemDisk::new(64), MemDisk::new(64));
    let disks = Disks(vec![("a", a.clone()), ("b", b.clone())]);
    assert!(
        table(&[(0, 30, "striped", "2 8 a 0 b 0")], &disks).is_err(),
        "not whole chunks"
    );
    assert!(table(&[(0, 32, "striped", "2 8 a 0")], &disks).is_err());
    let t = table(&[(0, 32, "striped", "2 8 a 0 b 4")], &disks).unwrap();
    // Sectors 6..10: the end of chunk 0 (a) and the start of chunk 1 (b).
    let data: Vec<u8> = (0..4 * SECTOR).map(|i| (i / SECTOR) as u8 + 1).collect();
    t.each(6, data.len(), |s, at, r| s.target.write(at, &data[r]))
        .unwrap();
    assert_eq!(a.bytes(6 * SECTOR, SECTOR), vec![1; SECTOR]);
    assert_eq!(a.bytes(7 * SECTOR, SECTOR), vec![2; SECTOR]);
    assert_eq!(b.bytes(4 * SECTOR, SECTOR), vec![3; SECTOR]);
    assert_eq!(b.bytes(5 * SECTOR, SECTOR), vec![4; SECTOR]);
    let mut back = vec![0u8; data.len()];
    let len = back.len();
    t.each(6, len, |s, at, r| s.target.read(at, &mut back[r]))
        .unwrap();
    assert_eq!(back, data);
    assert_eq!(t.slots[0].target.status(true), "2 8 7:0 0 7:1 4");
    assert_eq!(t.slots[0].target.status(false), "2 7:0 7:1 1 AA");
}

/// Disks that are mapped devices (major 253), as LVM's `-real` is.
struct Mapped(Vec<Arc<MemDisk>>);

impl Opener for Mapped {
    fn open(&self, spec: &str) -> LxResult<Under> {
        let i: usize = spec.parse().map_err(|_| LxError::ENXIO)?;
        Ok(Under {
            rdev: rcore_fs::vfs::make_rdev(DM_MAJOR, i),
            block: self.0.get(i).ok_or(LxError::ENXIO)?.clone(),
        })
    }
}

#[test]
fn a_mapped_disk_with_no_live_table_yet_is_sized_at_resume_not_at_load() {
    // LVM loads `base` as `snapshot-origin base-real` while `base-real`
    // has only an inactive table, so a size of 0, and resumes after.
    let empty = MemDisk::new(0);
    let disks = Mapped(vec![empty.clone()]);
    for (ty, args) in [
        ("linear", "0 0"),
        ("snapshot-origin", "0"),
        ("striped", "1 8 0 0"),
    ] {
        let t = table(&[(0, 64, ty, args)], &disks).expect(ty);
        assert_eq!(
            target::check_table_areas(&t.slots).err(),
            Some(LxError::EINVAL),
            "{ty}"
        );
    }
    // Live by the time it resumes: then it fits.
    *empty.data.lock() = vec![0u8; 64 * SECTOR];
    let t = table(&[(0, 64, "linear", "0 0")], &disks).unwrap();
    assert!(target::check_table_areas(&t.slots).is_ok());
    let t = table(&[(0, 64, "linear", "0 8")], &disks).unwrap();
    assert_eq!(
        target::check_table_areas(&t.slots).err(),
        Some(LxError::EINVAL)
    );
}

/// `thin_check` of the host, if it has one, passes the metadata disk `m`:
/// Linux's tools read what the pool wrote.
fn thin_check(m: &MemDisk) {
    extern crate std;
    use std::process::Command;
    if Command::new("thin_check").arg("-V").output().is_err() {
        return;
    }
    let path = std::env::temp_dir().join(format!("eclipse-thin-{}", std::process::id()));
    std::fs::write(&path, &*m.data.lock()).unwrap();
    let out = Command::new("thin_check").arg(&path).output().unwrap();
    if std::env::var_os("ECLIPSE_THIN_KEEP").is_none() {
        let _ = std::fs::remove_file(&path);
    }
    assert!(
        out.status.success(),
        "thin_check: {}{}",
        std::string::String::from_utf8_lossy(&out.stdout),
        std::string::String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_pool_reads_the_metadata_linux_tools_wrote_with_shared_snapshot_nodes() {
    extern crate std;
    use super::thin::{ThinDev, ThinPool};
    use std::process::Command;
    if Command::new("thin_restore").arg("-V").output().is_err() {
        return;
    }
    // Device 2 is a snapshot of 1 that then wrote block 10 of its own:
    // thin_restore shares the nodes the two have in common, as Linux does.
    let xml = r#"<superblock uuid="" time="1" transaction="7" flags="0" version="2" data_block_size="128" nr_data_blocks="16">
  <device dev_id="1" mapped_blocks="5" transaction="3" creation_time="0" snap_time="1">
    <range_mapping origin_begin="0" data_begin="0" length="5" time="0"/>
  </device>
  <device dev_id="2" mapped_blocks="6" transaction="5" creation_time="1" snap_time="1">
    <range_mapping origin_begin="0" data_begin="0" length="5" time="0"/>
    <single_mapping origin_block="10" data_block="9" time="1"/>
  </device>
</superblock>
"#;
    let dir = std::env::temp_dir();
    let (x, f) = (
        dir.join(format!("eclipse-thin-xml-{}", std::process::id())),
        dir.join(format!("eclipse-thin-rst-{}", std::process::id())),
    );
    std::fs::write(&x, xml).unwrap();
    std::fs::write(&f, vec![0u8; 4 << 20]).unwrap();
    let out = Command::new("thin_restore")
        .arg("-i")
        .arg(&x)
        .arg("-o")
        .arg(&f)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        std::string::String::from_utf8_lossy(&out.stderr)
    );
    let m = MemDisk::new(8192);
    *m.data.lock() = std::fs::read(&f).unwrap();
    let _ = (std::fs::remove_file(&x), std::fs::remove_file(&f));
    // Numbers of their own, apart from the other pool tests' (pools are
    // found again by their metadata disk's number).
    let mut v: Vec<(&'static str, Arc<MemDisk>)> =
        (0..12).map(|_| ("-", MemDisk::new(8))).collect();
    v.push(("m", m.clone()));
    v.push(("d", MemDisk::new(128 * 16)));
    v.push(("p", MemDisk::new(8)));
    let disks = ThinDisks(v);
    let pool = ThinPool::new(&["m", "d", "128", "0"], 128 * 16, &disks).unwrap();
    pool.preresume(disks.rdev("p")).unwrap();
    let st = pool.status(false);
    assert!(st.starts_with("7 ") && st.contains(" 6/16 "), "{}", st);
    let t1 = ThinDev::new(&["p", "1"], &disks).unwrap();
    let t2 = ThinDev::new(&["p", "2"], &disks).unwrap();
    assert_eq!(t1.status(false), "640 639");
    assert_eq!(t2.status(false), "768 1407");
    drop((t1, t2));
    // What it writes back, Linux's checker takes.
    pool.message(&["delete", "1"]).unwrap();
    thin_check(&m);
}
