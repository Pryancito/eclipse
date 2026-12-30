//! A volume made by the filesystem code's own `mkfs`, in memory, served as
//! the kernel asks for it -- and served again by a server that comes after
//! one that died. Each test runs on btrfs and on EclipseFS.

use super::*;
use btrfs::Btrfs;
use eclipsefs::EclipseFS;
use std::io;
use std::sync::Mutex as StdMutex;

/// A device in memory that two servers, one after the other, share.
#[derive(Clone)]
struct Platter(Arc<StdMutex<Vec<u8>>>);

impl Blocks for Platter {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.0.lock().unwrap().read_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write_at(offset, buf)
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl btrfs::BlockDevice for Platter {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> btrfs::Result<()> {
        let v = self.0.lock().unwrap();
        buf.copy_from_slice(&v[offset as usize..offset as usize + buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> btrfs::Result<()> {
        let mut v = self.0.lock().unwrap();
        v[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn sync(&self) -> btrfs::Result<()> {
        Ok(())
    }

    fn size(&self) -> u64 {
        self.0.lock().unwrap().len() as u64
    }
}

impl eclipsefs::BlockDevice for Platter {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        let v = self.0.lock().unwrap();
        buf.copy_from_slice(&v[offset as usize..offset as usize + buf.len()]);
        Ok(())
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        let mut v = self.0.lock().unwrap();
        v[offset as usize..offset as usize + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn sync(&self) -> eclipsefs::Result<()> {
        Ok(())
    }

    fn size(&self) -> u64 {
        self.0.lock().unwrap().len() as u64
    }
}

const LEN: usize = 256 << 20;

/// A filesystem a test makes a volume of.
trait Made: Tree {
    /// A new volume of it on a device of [`LEN`] bytes.
    fn platter() -> Platter;
}

impl Made for Btrfs {
    fn platter() -> Platter {
        let platter = Platter(Arc::new(StdMutex::new(vec![0u8; LEN])));
        let opts = btrfs::mkfs::MkfsOptions {
            label: "served".into(),
            fsid: [1; 16],
            chunk_uuid: [2; 16],
            dev_uuid: [3; 16],
            subvol_uuid: [4; 16],
            now: (1_700_000_000, 0),
        };
        btrfs::mkfs::format(&platter, &opts).unwrap();
        platter
    }
}

impl Made for EclipseFS {
    fn platter() -> Platter {
        let platter = Platter(Arc::new(StdMutex::new(vec![0u8; LEN])));
        let opts = eclipsefs::mkfs::MkfsOptions {
            label: "served".into(),
            fsid: [1; 16],
            chunk_uuid: [2; 16],
            dev_uuid: [3; 16],
            subvol_uuid: [4; 16],
            now: (1_700_000_000, 0),
        };
        eclipsefs::mkfs::format(&platter, &opts).unwrap();
        platter
    }
}

/// The test `$name::<F>` once for each filesystem.
macro_rules! on_both {
    ($($name:ident),* $(,)?) => {
        $(mod $name {
            #[test]
            fn btrfs() {
                super::$name::<super::Btrfs>()
            }

            #[test]
            fn eclipsefs() {
                super::$name::<super::EclipseFS>()
            }
        })*
    };
}

on_both!(
    what_is_made_and_written_lists_and_reads_back,
    a_symbolic_link_is_made_its_target_written_and_read,
    the_owner_permissions_and_time_are_kept,
    renamed_and_removed_are_where_they_were_asked_to_be,
    a_dead_servers_changes_are_the_next_ones_and_so_is_what_it_kept_of_a_file,
    the_device_has_nothing_of_it_until_the_flush,
    a_read_only_volume_changes_nothing,
    a_server_that_dies_anywhere_after_a_change_leaves_it_made,
    the_changes_since_the_trees_were_written_are_made_again_by_the_next_server,
    a_name_that_is_not_utf8_is_its_bytes_on_the_disk_and_on_the_wire,
);

/// A page of memory, aligned as a mapping's.
#[derive(Clone)]
#[repr(C, align(4096))]
struct Page([u8; 4096]);

/// The memory a mount holds, for one server and then the next.
struct Held(Vec<Page>);

impl Held {
    fn new() -> Self {
        Held(vec![Page([0; 4096]); KEPT_LEN.div_ceil(4096)])
    }

    fn memory(&mut self) -> Memory {
        // SAFETY: KEPT_LEN bytes from a page's start are this test's, used
        // by one volume at a time.
        unsafe { Memory::at(self.0.as_mut_ptr().cast::<u8>()) }
    }
}

fn open<F: Tree>(platter: &Platter, held: &mut Held) -> Volume<F, Platter> {
    Volume::open(platter.clone(), LEN as u64, held.memory(), false).unwrap()
}

/// The names and modes of a listing.
fn listing<F: Tree>(v: &mut Volume<F, Platter>, path: &str) -> Vec<(String, u32, u64)> {
    let mut out = vec![0u8; 64 * 1024];
    let mut all = Vec::new();
    let mut next = 0;
    while next != fatserve::wire::LIST_END {
        let (count, _, after) = v.list(path, next, &mut out).unwrap();
        let mut at = 0;
        for _ in 0..count {
            let rec_len = u16::from_ne_bytes([out[at], out[at + 1]]) as usize;
            let name_len = u16::from_ne_bytes([out[at + 2], out[at + 3]]) as usize;
            let mode = u32::from_ne_bytes(out[at + 4..at + 8].try_into().unwrap());
            let size = u64::from_ne_bytes(out[at + 8..at + 16].try_into().unwrap());
            // Bytes on the wire, as the kernel reads them (`wire::records`).
            let name = crate::path_bytes::bytes_to_path(
                &out[at + RECORD_HEAD..at + RECORD_HEAD + name_len],
            );
            all.push((name.into_owned(), mode, size));
            at += rec_len;
        }
        next = after;
    }
    all.sort();
    all
}

fn read_all<F: Tree>(v: &mut Volume<F, Platter>, path: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    let mut done = 0;
    while done < len {
        let n = v.read(path, done as u64, &mut out[done..]).unwrap();
        if n == 0 {
            break;
        }
        done += n;
    }
    out.truncate(done);
    out
}

fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn what_is_made_and_written_lists_and_reads_back<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("docs", 0o040750, &mut out).unwrap();
    v.create("docs/a.txt", 0o100640, &mut out).unwrap();
    let data = bytes(300_000, 1);
    // A window at a time, as the kernel sends it.
    for (i, piece) in data.chunks(64 * 1024).enumerate() {
        assert_eq!(
            v.write("docs/a.txt", (i * 64 * 1024) as u64, piece),
            Ok(piece.len())
        );
    }
    assert_eq!(read_all(&mut v, "docs/a.txt", 400_000), data);
    assert_eq!(
        listing(&mut v, ""),
        [("docs".to_string(), 0o040750, 20)]
            .into_iter()
            .map(|(n, m, _)| (n, m, listing_size(&mut v, "docs")))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        listing(&mut v, "docs"),
        [("a.txt".to_string(), 0o100640, 300_000)]
    );
}

/// The size the filesystem gives the directory `path`.
fn listing_size<F: Tree>(v: &mut Volume<F, Platter>, path: &str) -> u64 {
    let mut out = vec![0u8; 4096];
    v.stat(path, &mut out).unwrap();
    u64::from_ne_bytes(out[8..16].try_into().unwrap())
}

fn a_symbolic_link_is_made_its_target_written_and_read<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("lnk", 0o120777, &mut out).unwrap();
    v.write("lnk", 0, b"../elsewhere").unwrap();
    assert_eq!(read_all(&mut v, "lnk", 100), b"../elsewhere");
    assert_eq!(listing(&mut v, ""), [("lnk".to_string(), 0o120777, 12)]);
}

fn the_owner_permissions_and_time_are_kept<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("f", 0o100644, &mut out).unwrap();
    v.set_attr("f", 1000, 100, 0o4711).unwrap();
    v.set_time("f", 1_234_567).unwrap();
    let len = v.stat("f", &mut out).unwrap();
    assert_eq!(len, record_len("f"));
    let u32_at = |i: usize| u32::from_ne_bytes(out[i..i + 4].try_into().unwrap());
    assert_eq!(u32_at(4), 0o104711);
    assert_eq!((u32_at(40), u32_at(44), u32_at(48)), (1000, 100, 1));
    assert_eq!(
        i64::from_ne_bytes(out[16..24].try_into().unwrap()),
        1_234_567
    );
}

fn renamed_and_removed_are_where_they_were_asked_to_be<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("d", 0o040755, &mut out).unwrap();
    v.create("d/x", 0o100644, &mut out).unwrap();
    v.write("d/x", 0, b"x").unwrap();
    v.rename("d", "e", &mut out).unwrap();
    assert_eq!(read_all(&mut v, "e/x", 10), b"x");
    assert_eq!(v.read("d/x", 0, &mut out), Err(libc::ENOENT));
    assert_eq!(v.remove("e"), Err(libc::ENOTEMPTY));
    v.remove("e/x").unwrap();
    v.remove("e").unwrap();
    assert!(listing(&mut v, "").is_empty());
}

fn a_dead_servers_changes_are_the_next_ones_and_so_is_what_it_kept_of_a_file<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let data = bytes(200_000, 7);
    {
        let mut v = open::<F>(&platter, &mut held);
        let mut out = vec![0u8; 4096];
        v.create("keep", 0o040700, &mut out).unwrap();
        v.create("keep/big", 0o100600, &mut out).unwrap();
        for (i, piece) in data.chunks(50_000).enumerate() {
            v.write("keep/big", (i * 50_000) as u64, piece).unwrap();
        }
        v.create("lnk", 0o120777, &mut out).unwrap();
        v.write("lnk", 0, b"keep/big").unwrap();
        // Some of the file is still only in the tail.
        v.write("keep/big", 200_000, b"end").unwrap();
        assert!(v.tail.kept().is_some());
        // Dies: nothing is flushed, nothing reaches the device.
    }
    let mut v = open::<F>(&platter, &mut held);
    assert!(v.adopted());
    let mut want = data.clone();
    want.extend_from_slice(b"end");
    assert_eq!(read_all(&mut v, "keep/big", 300_000), want);
    assert_eq!(read_all(&mut v, "lnk", 100), b"keep/big");
    // And once it has flushed, a volume with nothing kept has it all.
    v.sync().unwrap();
    drop(v);
    let mut fresh =
        Volume::<F, _>::open(platter.clone(), LEN as u64, Memory::private(), true).unwrap();
    assert_eq!(read_all(&mut fresh, "keep/big", 300_000), want);
}

fn the_device_has_nothing_of_it_until_the_flush<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    v.flush().unwrap();
    let before = platter.0.lock().unwrap().clone();
    let mut out = vec![0u8; 4096];
    v.create("new", 0o100644, &mut out).unwrap();
    v.write("new", 0, b"hello").unwrap();
    assert!(v.is_dirty());
    assert!(*platter.0.lock().unwrap() == before);
    v.flush().unwrap();
    assert!(!v.is_dirty());
    let mut fresh =
        Volume::<F, _>::open(platter.clone(), LEN as u64, Memory::private(), true).unwrap();
    assert_eq!(read_all(&mut fresh, "new", 10), b"hello");
}

fn a_read_only_volume_changes_nothing<F: Made>() {
    let platter = F::platter();
    let mut v = Volume::<F, _>::open(platter.clone(), LEN as u64, Memory::private(), true).unwrap();
    let mut out = vec![0u8; 4096];
    assert_eq!(v.create("f", 0o100644, &mut out), Err(libc::EROFS));
    assert_eq!(v.write("f", 0, b"x"), Err(libc::EROFS));
}

#[test]
fn a_change_writes_what_the_disks_journal_holds() {
    type F = Btrfs;
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("d", 0o040755, &mut out).unwrap();
    for i in 0..400 {
        let path = format!("d/file-{i}");
        v.create(&path, 0o100644, &mut out).unwrap();
        v.write(&path, 0, &bytes(5000, i as u8)).unwrap();
        if i % 3 == 0 {
            v.rename(&path, &format!("d/moved-{i}"), &mut out).unwrap();
        }
        if i % 7 == 0 {
            v.remove(&format!("d/moved-{}", i - i % 3)).ok();
        }
    }
    eprintln!(
        "checkpoints {} largest {} bytes",
        v.checkpoints, v.largest_checkpoint
    );
    assert!(v.largest_checkpoint <= (fatserve::disk::GROUP_MAX * 512) as u64);
}

/// A copy of the device and of the kept memory, as they are now.
type Snapshot = (Vec<u8>, Vec<Page>);

fn a_server_that_dies_anywhere_after_a_change_leaves_it_made<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    // Two directories far apart in the tree, so that moving a file from
    // one to the other changes several of its blocks.
    v.create("a", 0o040755, &mut out).unwrap();
    for i in 0..300 {
        v.create(&format!("a/f{i}"), 0o100644, &mut out).unwrap();
    }
    v.create("z", 0o040755, &mut out).unwrap();
    v.write("a/f1", 0, b"one").unwrap();
    v.flush().unwrap();
    let snapshots: Arc<StdMutex<Vec<Snapshot>>> = Arc::default();
    let (shots, dev, mem) = (snapshots.clone(), platter.clone(), held.0.as_ptr() as usize);
    let words = held.0.len();
    let snap = move || {
        // SAFETY: the test's memory, read while the volume writes nothing
        // into it (it is about to write the device).
        let copy = unsafe { std::slice::from_raw_parts(mem as *const Page, words) }.to_vec();
        shots
            .lock()
            .unwrap()
            .push((dev.0.lock().unwrap().clone(), copy));
    };
    v.rename("a/f1", "z/renamed", &mut out).unwrap();
    // The rename is answered: a server dying now, or at any write of the
    // trees that follows, leaves it made.
    snap();
    *v.before_write.lock().unwrap() = Some(Box::new(snap));
    v.flush().unwrap();
    *v.before_write.lock().unwrap() = None;
    let snapshots = core::mem::take(&mut *snapshots.lock().unwrap());
    assert!(snapshots.len() > 3, "{} writes", snapshots.len());
    for (device, memory) in snapshots {
        let platter = Platter(Arc::new(StdMutex::new(device)));
        let mut held = Held(memory);
        let mut next = open::<F>(&platter, &mut held);
        assert_eq!(listing(&mut next, "z").len(), 1);
        assert_eq!(read_all(&mut next, "z/renamed", 10), b"one");
    }
}

fn the_changes_since_the_trees_were_written_are_made_again_by_the_next_server<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    {
        let mut v = open::<F>(&platter, &mut held);
        let mut out = vec![0u8; 4096];
        // Fewer changes than a writing of the trees waits for, of each kind.
        v.create("d", 0o040750, &mut out).unwrap();
        v.create("d/x", 0o100600, &mut out).unwrap();
        v.write("d/x", 0, b"first").unwrap();
        v.create("d/y", 0o100644, &mut out).unwrap();
        v.write("d/y", 10, b"scattered").unwrap();
        v.write("d/y", 0, b"front").unwrap();
        v.set_attr("d/x", 5, 6, 0o640).unwrap();
        v.set_time("d/x", 1_000_000).unwrap();
        v.rename("d/x", "d/z", &mut out).unwrap();
        v.create("d/gone", 0o100644, &mut out).unwrap();
        v.remove("d/gone").unwrap();
        v.truncate("d/y", 12).unwrap();
        v.create("d/l", 0o120777, &mut out).unwrap();
        v.write("d/l", 0, b"z").unwrap();
        assert!(v.log.records() > 0 && v.log.records() < CHECKPOINT_EVERY);
    }
    let mut v = open::<F>(&platter, &mut held);
    assert_eq!(
        listing(&mut v, "d")
            .into_iter()
            .map(|e| (e.0, e.1))
            .collect::<Vec<_>>(),
        [
            ("l".into(), 0o120777),
            ("y".into(), 0o100644),
            ("z".into(), 0o100640)
        ]
    );
    assert_eq!(read_all(&mut v, "d/z", 10), b"first");
    let mut y = b"front".to_vec();
    y.extend_from_slice(&[0; 5]);
    y.extend_from_slice(b"sc");
    assert_eq!(read_all(&mut v, "d/y", 100), y);
    assert_eq!(read_all(&mut v, "d/l", 10), b"z");
    let mut out = vec![0u8; 4096];
    v.stat("d/z", &mut out).unwrap();
    let u32_at = |i: usize| u32::from_ne_bytes(out[i..i + 4].try_into().unwrap());
    assert_eq!((u32_at(40), u32_at(44)), (5, 6));
    assert_eq!(
        i64::from_ne_bytes(out[16..24].try_into().unwrap()),
        1_000_000
    );
    // And a third server, after the second wrote the trees, has the same.
    drop(v);
    let mut v = open::<F>(&platter, &mut held);
    assert_eq!(read_all(&mut v, "d/z", 10), b"first");
    assert_eq!(listing(&mut v, "d").len(), 3);
}

#[test]
#[ignore]
fn profile_writes() {
    type F = Btrfs;
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    let piece = bytes(64 * 1024, 3);
    let t = std::time::Instant::now();
    for i in 0..32 {
        v.write("big", i * 65536, &piece).unwrap();
    }
    v.flush().unwrap();
    eprintln!("64k new: {:?} per write", t.elapsed() / 32);
    let t = std::time::Instant::now();
    for i in 0..32 {
        v.write("big", i * 65536, &piece).unwrap();
    }
    v.flush().unwrap();
    eprintln!("64k over: {:?} per write", t.elapsed() / 32);
    let small = bytes(4096, 5);
    v.create("b4", 0o100644, &mut out).unwrap();
    let t = std::time::Instant::now();
    for i in 0..512 {
        v.write("b4", i * 4096, &small).unwrap();
    }
    v.flush().unwrap();
    eprintln!("4k new: {:?} per write", t.elapsed() / 512);
    let t = std::time::Instant::now();
    let mut buf = vec![0u8; 65536];
    for i in 0..32 {
        v.read("big", i * 65536, &mut buf).unwrap();
    }
    eprintln!("64k read: {:?} per read", t.elapsed() / 32);
    let t = std::time::Instant::now();
    for i in 0..200 {
        let p = format!("s{i}");
        v.create(&p, 0o100644, &mut out).unwrap();
        v.write(&p, 0, &small).unwrap();
    }
    v.flush().unwrap();
    eprintln!(
        "create+4k: {:?} each, checkpoints {}",
        t.elapsed() / 200,
        v.checkpoints
    );
}

#[test]
#[ignore]
fn profile_scattered() {
    type F = EclipseFS;
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    let piece = bytes(64 * 1024, 3);
    for i in 0..32 {
        v.write("big", i * 65536, &piece).unwrap();
    }
    v.flush().unwrap();
    eprintln!("before: reads {}", v.device_reads());
    let t = std::time::Instant::now();
    let mut at = 12345u64;
    let small = bytes(4096, 5);
    for _ in 0..500 {
        at = at
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let offset = (at >> 20) % (2 * 1024 * 1024 - 4096);
        v.write("big", offset, &small).unwrap();
    }
    eprintln!(
        "pwrite 4k: {:?} each, reads {}",
        t.elapsed() / 500,
        v.device_reads()
    );
    let t = std::time::Instant::now();
    v.flush().unwrap();
    eprintln!("flush: {:?}, reads {}", t.elapsed(), v.device_reads());
    let t = std::time::Instant::now();
    let mut buf = vec![0u8; 65536];
    for i in 0..32 {
        v.read("big", i * 65536, &mut buf).unwrap();
    }
    eprintln!("read back: {:?}, reads {}", t.elapsed(), v.device_reads());
}

/// An ioctl's data area as the kernel fills it: the head, then the
/// argument.
fn ioctl_data(cmd: u32, euid: u32, facts: u32, arg: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    for word in [cmd, euid, facts, arg.len() as u32] {
        data.extend_from_slice(&word.to_le_bytes());
    }
    data.extend_from_slice(arg);
    data
}

#[test]
fn a_served_eclipsefs_answers_its_ioctls_and_attributes_and_a_takeover_keeps_them() {
    use eclipsefs::ioctl::{
        BTRFS_IOC_SUBVOL_CREATE, FICLONE, FS_IOC_GETFLAGS, FS_IOC_SETFLAGS, SEEK_DATA,
    };
    use fatserve::wire::{
        CHANGED_BYTES, CHANGED_DIR, FACT_ADMIN, FACT_FOWNER, FACT_READABLE, FACT_WRITABLE,
        NAMED_BASE, NAMED_READABLE, XATTR_GET, XATTR_LIST, XATTR_SET,
    };
    const NOCOW: u32 = 0x0080_0000;
    let (platter, mut held) = (EclipseFS::platter(), Held::new());
    let src = bytes(64 * 1024, 3);
    let facts = FACT_READABLE | FACT_WRITABLE | FACT_ADMIN | FACT_FOWNER;
    let mut out = vec![0u8; 64 * 1024];
    {
        let mut v = open::<EclipseFS>(&platter, &mut held);
        v.create("d", 0o040755, &mut out).unwrap();
        v.create("d/src", 0o100644, &mut out).unwrap();
        v.write("d/src", 0, &src).unwrap();
        v.create("d/dst", 0o100644, &mut out).unwrap();
        v.create("d/flagged", 0o100644, &mut out).unwrap();
        // A reflink, its source named by its path.
        let names = format!("d/dst\0{}d/src", (NAMED_BASE | NAMED_READABLE) as char);
        let data = ioctl_data(FICLONE, 0, facts, &0i32.to_le_bytes());
        let (ret, changed, _) = v.ioctl(&names, &data, &mut out).unwrap();
        assert_eq!(ret, 0);
        assert_ne!(changed & CHANGED_BYTES, 0, "the kernel is told to reload");
        // A flag, an attribute, a preallocation, a subvolume.
        let data = ioctl_data(FS_IOC_SETFLAGS, 0, facts, &NOCOW.to_le_bytes());
        v.ioctl("d/flagged", &data, &mut out).unwrap();
        let a = XATTR_SET | (facts as u64) << 16;
        assert_eq!(v.xattr("d/src\0user.color", a, b"blue", &mut out), Ok(0));
        v.fallocate("d/dst", 64 * 1024, 0, &4096u64.to_le_bytes())
            .unwrap();
        let mut arg = vec![0u8; 4096];
        arg[8..11].copy_from_slice(b"sub");
        let data = ioctl_data(BTRFS_IOC_SUBVOL_CREATE, 0, facts, &arg);
        let (_, changed, _) = v.ioctl("d", &data, &mut out).unwrap();
        assert_ne!(changed & CHANGED_DIR, 0, "the kernel is told to list again");
        assert!(listing(&mut v, "d").iter().any(|e| e.0 == "sub"));
        assert!(v.log.records() > 0 && v.log.records() < CHECKPOINT_EVERY);
        // Dies.
    }
    let mut v = open::<EclipseFS>(&platter, &mut held);
    let mut want = src.clone();
    want.extend_from_slice(&[0; 4096]);
    assert_eq!(read_all(&mut v, "d/dst", 100_000), want);
    assert_eq!(
        v.xattr("d/src\0user.color", XATTR_GET, &[], &mut out),
        Ok(4)
    );
    assert_eq!(&out[..4], b"blue");
    assert_eq!(v.xattr("d/src\0", XATTR_LIST, &[], &mut out), Ok(11));
    assert_eq!(&out[..11], b"user.color\0");
    let data = ioctl_data(FS_IOC_GETFLAGS, 0, facts, &[0; 4]);
    let (_, _, used) = v.ioctl("d/flagged", &data, &mut out).unwrap();
    assert_eq!(used, 4);
    assert_ne!(u32::from_le_bytes(out[..4].try_into().unwrap()) & NOCOW, 0);
    assert!(listing(&mut v, "d").iter().any(|e| e.0 == "sub"));
    assert_eq!(v.seek("d/src", 0, SEEK_DATA as u32), Ok(0));
    // An attribute that is not there, and a file of another filesystem.
    assert_eq!(
        v.xattr("d/src\0user.none", XATTR_GET, &[], &mut out),
        Err(libc::ENODATA)
    );
    let names = format!("d/dst\0{}", (NAMED_BASE | NAMED_READABLE | 8) as char);
    let data = ioctl_data(FICLONE, 0, facts, &0i32.to_le_bytes());
    assert_eq!(v.ioctl(&names, &data, &mut out), Err(libc::EXDEV));
}

/// btrfs answers its own ioctls (quotas, subvolumes) and nothing else of
/// the extras; what they change is made again after a takeover.
#[test]
fn a_served_btrfs_answers_its_ioctls_and_a_takeover_keeps_them() {
    use btrfs::ioctl::{
        BTRFS_IOC_GET_FSLABEL, BTRFS_IOC_QGROUP_LIMIT, BTRFS_IOC_QUOTA_CTL,
        BTRFS_IOC_SUBVOL_CREATE, BTRFS_IOC_SUBVOL_GETFLAGS,
    };
    use fatserve::wire::{CHANGED_DIR, FACT_ADMIN, FACT_READABLE, FACT_READ_ONLY};
    let (platter, mut held) = (Btrfs::platter(), Held::new());
    let facts = FACT_READABLE | FACT_ADMIN;
    let mut out = vec![0u8; 4096];
    {
        let mut v = open::<Btrfs>(&platter, &mut held);
        let data = ioctl_data(eclipsefs::ioctl::FS_IOC_GETFLAGS, 0, facts, &[0; 4]);
        assert_eq!(v.ioctl("", &data, &mut out), Err(libc::ENOTTY));
        assert_eq!(v.xattr("\0user.a", 0, &[], &mut out), Err(libc::EOPNOTSUPP));
        let data = ioctl_data(BTRFS_IOC_GET_FSLABEL, 0, facts, &[0; 256]);
        assert_eq!(v.ioctl("", &data, &mut out).map(|r| r.2), Ok(256));
        // Quotas on, a limit, a subvolume.
        let mut ctl = [0u8; 16];
        ctl[0] = 1;
        let data = ioctl_data(BTRFS_IOC_QUOTA_CTL, 0, facts, &ctl);
        assert_eq!(v.ioctl("", &data, &mut out).map(|r| r.0), Ok(0));
        let mut arg = vec![0u8; 4096];
        arg[8..11].copy_from_slice(b"sub");
        let data = ioctl_data(BTRFS_IOC_SUBVOL_CREATE, 0, facts, &arg);
        let (_, changed, _) = v.ioctl("", &data, &mut out).unwrap();
        assert_ne!(changed & CHANGED_DIR, 0, "the kernel is told to list again");
        assert!(listing(&mut v, "").iter().any(|e| e.0 == "sub"));
        let mut lim = [0u8; 48];
        lim[0..8].copy_from_slice(&5u64.to_le_bytes());
        lim[8..16].copy_from_slice(&1u64.to_le_bytes()); // MAX_RFER
        lim[16..24].copy_from_slice(&(1u64 << 30).to_le_bytes());
        let data = ioctl_data(BTRFS_IOC_QGROUP_LIMIT, 0, facts, &lim);
        v.ioctl("", &data, &mut out).unwrap();
        // Not without CAP_SYS_ADMIN, and not on a read-only mount.
        let data = ioctl_data(BTRFS_IOC_QUOTA_CTL, 0, FACT_READABLE, &ctl);
        assert_eq!(v.ioctl("", &data, &mut out), Err(libc::EPERM));
        let data = ioctl_data(BTRFS_IOC_SUBVOL_CREATE, 0, facts | FACT_READ_ONLY, &arg);
        assert_eq!(v.ioctl("", &data, &mut out), Err(libc::EROFS));
        // Dies.
    }
    let mut v = open::<Btrfs>(&platter, &mut held);
    assert!(listing(&mut v, "").iter().any(|e| e.0 == "sub"));
    let data = ioctl_data(BTRFS_IOC_SUBVOL_GETFLAGS, 0, facts, &[0; 8]);
    assert_eq!(v.ioctl("sub", &data, &mut out).map(|r| r.0), Ok(0));
    assert!(v.fs.quota_enabled());
    let five = v.fs.qgroups().into_iter().find(|g| g.id == 5).unwrap();
    assert_eq!(five.limit.max_rfer, 1 << 30);
}

/// A name that is not UTF-8 comes from the kernel as its bytes, which
/// [`crate::serve`] carries in a `str` (`path_bytes`): it goes onto the disk
/// as those bytes, comes back in a listing as them, and a server that comes
/// after a dead one makes the same name again from the log. A name sent or
/// stored as the escapes, not the bytes, would read back as another name.
fn a_name_that_is_not_utf8_is_its_bytes_on_the_disk_and_on_the_wire<F: Made>() {
    use crate::path_bytes::bytes_to_path;
    let (platter, mut held) = (F::platter(), Held::new());
    let mut out = vec![0u8; 4096];
    let name = bytes_to_path(b"caf\xe9").into_owned();
    let other = bytes_to_path(b"\xff\xfe").into_owned();
    {
        let mut v = open::<F>(&platter, &mut held);
        v.create(&name, 0o100644, &mut out).unwrap();
        v.write(&name, 0, b"hola").unwrap();
        assert_eq!(listing(&mut v, ""), [(name.clone(), 0o100644, 4)]);
        v.rename(&name, &other, &mut out).unwrap();
        assert_eq!(v.read(&name, 0, &mut out), Err(libc::ENOENT));
        // Dropped without a flush: the next server makes it again from
        // the log.
    }
    let mut v = open::<F>(&platter, &mut held);
    assert_eq!(listing(&mut v, ""), [(other.clone(), 0o100644, 4)]);
    assert_eq!(read_all(&mut v, &other, 10), b"hola");
    v.remove(&other).unwrap();
    assert!(listing(&mut v, "").is_empty());
}

// ---- review: a full volume ------------------------------------------------

/// A volume of `len` bytes, made by the filesystem's own `mkfs`.
trait Small: Made {
    fn small(len: usize) -> Platter;
}

impl Small for Btrfs {
    fn small(len: usize) -> Platter {
        let platter = Platter(Arc::new(StdMutex::new(vec![0u8; len])));
        let opts = btrfs::mkfs::MkfsOptions {
            label: "small".into(),
            fsid: [1; 16],
            chunk_uuid: [2; 16],
            dev_uuid: [3; 16],
            subvol_uuid: [4; 16],
            now: (1_700_000_000, 0),
        };
        btrfs::mkfs::format(&platter, &opts).unwrap();
        platter
    }
}

impl Small for EclipseFS {
    fn small(len: usize) -> Platter {
        let platter = Platter(Arc::new(StdMutex::new(vec![0u8; len])));
        let opts = eclipsefs::mkfs::MkfsOptions {
            label: "small".into(),
            fsid: [1; 16],
            chunk_uuid: [2; 16],
            dev_uuid: [3; 16],
            subvol_uuid: [4; 16],
            now: (1_700_000_000, 0),
        };
        eclipsefs::mkfs::format(&platter, &opts).unwrap();
        platter
    }
}

/// A file written in order until the volume is full: the bytes kept in the
/// tail that no longer fit must not wedge the mount. Removing a file (what
/// frees the space) has to work, other files have to be writable, and the
/// next server has to mount the volume.
fn a_full_volume_can_still_be_emptied<F: Small>() {
    const SMALL: usize = 48 << 20;
    let platter = F::small(SMALL);
    let mut held = Held::new();
    let mut v = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false).unwrap();
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    v.create("other", 0o100644, &mut out).unwrap();
    let piece = vec![0xabu8; 64 * 1024];
    let mut off = 0u64;
    let mut failed = None;
    for _ in 0..(2 * SMALL / piece.len()) {
        match v.write("big", off, &piece) {
            Ok(n) if n == piece.len() => off += n as u64,
            r => {
                failed = Some(r);
                break;
            }
        }
    }
    eprintln!("{}: full after {off} bytes: {failed:?}", F::NAME);
    assert!(failed.is_some(), "never filled");
    assert_eq!(v.remove("other"), Ok(()), "a removal on a full volume");
    assert_eq!(v.remove("big"), Ok(()), "removing the file that filled it");
    drop(v);
    let next = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false);
    assert!(next.is_ok(), "the next server: {:?}", next.err());
}

on_both!(a_full_volume_can_still_be_emptied);

/// The same, without removing anything: the next server (after a crash, or
/// the watcher restarting one) must still mount the volume.
fn a_full_volume_is_mounted_by_the_next_server<F: Small>() {
    const SMALL: usize = 48 << 20;
    let platter = F::small(SMALL);
    let mut held = Held::new();
    let mut v = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false).unwrap();
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    let piece = vec![0xabu8; 64 * 1024];
    let mut off = 0u64;
    while v.write("big", off, &piece) == Ok(piece.len()) {
        off += piece.len() as u64;
        assert!(off < 2 * SMALL as u64);
    }
    drop(v);
    let next = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false);
    assert!(next.is_ok(), "the next server: {:?}", next.err());
}

on_both!(a_full_volume_is_mounted_by_the_next_server);

/// Files made and written until the volume is full, then the server dies:
/// every change it answered must be there for the next one (the redo log
/// is only cleared once the trees have it).
fn what_was_answered_on_a_filling_volume_survives_a_crash<F: Small>() {
    const SMALL: usize = 48 << 20;
    let platter = F::small(SMALL);
    let mut held = Held::new();
    let mut v = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false).unwrap();
    let mut out = vec![0u8; 4096];
    let mut made = Vec::new();
    for i in 0..100_000 {
        let path = format!("f{i}");
        if v.create(&path, 0o100644, &mut out).is_err() {
            break;
        }
        made.push(path.clone());
        if v.write(&path, 0, &bytes(48 * 1024, i as u8)).is_err() {
            break;
        }
    }
    eprintln!("{}: {} files made", F::NAME, made.len());
    // Dies here.
    drop(v);
    let next = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false);
    let Ok(mut next) = next else {
        panic!("the next server does not mount: {:?}", next.err());
    };
    let there = listing(&mut next, "");
    let missing: Vec<_> = made
        .iter()
        .filter(|p| !there.iter().any(|e| &e.0 == *p))
        .collect();
    assert!(
        missing.is_empty(),
        "{} answered creates lost: {:?}",
        missing.len(),
        &missing[..missing.len().min(5)]
    );
}

on_both!(what_was_answered_on_a_filling_volume_survives_a_crash);

/// As above, with no file bytes at all (nothing goes through the tail):
/// only creates, until the trees no longer fit.
fn answered_creates_on_a_filling_volume_survive_a_crash<F: Small>() {
    const SMALL: usize = 48 << 20;
    let platter = F::small(SMALL);
    let mut held = Held::new();
    let mut v = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false).unwrap();
    let mut out = vec![0u8; 4096];
    let mut made = Vec::new();
    let mut failed = None;
    for i in 0..400_000 {
        let path = format!("{i:0>200}");
        match v.create(&path, 0o100644, &mut out) {
            Ok(_) => made.push(path),
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    eprintln!("{}: {} files made, then {failed:?}", F::NAME, made.len());
    drop(v);
    let next = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false);
    let Ok(mut next) = next else {
        panic!("the next server does not mount: {:?}", next.err());
    };
    let there = listing(&mut next, "");
    let missing = made
        .iter()
        .filter(|p| !there.iter().any(|e| &e.0 == *p))
        .count();
    assert_eq!(missing, 0, "answered creates lost");
}

on_both!(answered_creates_on_a_filling_volume_survive_a_crash);

/// `OP_STAT` of a file being written says the size the kernel was told,
/// as a listing does: the kernel takes its size from it (`size_on_server`
/// after a cut raced a write, `refresh` after fallocate/ioctl).
fn stat_of_a_file_being_written_has_its_tail<F: Made>() {
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("f", 0o100644, &mut out).unwrap();
    assert_eq!(v.write("f", 0, b"hello"), Ok(5));
    v.stat("f", &mut out).unwrap();
    let size = u64::from_ne_bytes(out[8..16].try_into().unwrap());
    assert_eq!(size, 5, "stat while the bytes are in the tail");
}

on_both!(stat_of_a_file_being_written_has_its_tail);

/// A writing of the trees is one group of the disk's journal only while it
/// fits in it (`GROUP_MAX` sectors); past that it is written as without one,
/// and a server that dies in it leaves half-written trees under the old
/// word. Removing a large file changes many tree blocks at once.
#[test]
fn removing_a_large_file_is_one_group() {
    type F = Btrfs;
    let (platter, mut held) = (F::platter(), Held::new());
    let mut v = open::<F>(&platter, &mut held);
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    let piece = bytes(64 * 1024, 3);
    let len = 160u64 << 20;
    let mut off = 0;
    while off < len {
        assert_eq!(v.write("big", off, &piece), Ok(piece.len()));
        off += piece.len() as u64;
    }
    v.flush().unwrap();
    v.largest_checkpoint = 0;
    v.remove("big").unwrap();
    v.flush().unwrap();
    eprintln!(
        "removing: largest checkpoint {} bytes",
        v.largest_checkpoint
    );
    assert!(v.largest_checkpoint <= (fatserve::disk::GROUP_MAX * 512) as u64);
}

/// After the volume filled, what else was written still reaches the device:
/// the flush (timer, `sync`, unmount) is not stopped at the tail.
fn a_full_volume_still_flushes_other_changes<F: Small>() {
    const SMALL: usize = 48 << 20;
    let platter = F::small(SMALL);
    let mut held = Held::new();
    let mut v = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false).unwrap();
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    let piece = vec![0xabu8; 64 * 1024];
    let mut off = 0u64;
    while v.write("big", off, &piece) == Ok(piece.len()) {
        off += piece.len() as u64;
        assert!(off < 2 * SMALL as u64);
    }
    assert_eq!(v.flush(), Ok(()), "flush after ENOSPC");
}

on_both!(a_full_volume_still_flushes_other_changes);

/// Bytes kept of a file that no longer fit when the volume filled were
/// answered as written: the next `sync` says they were lost, once, as
/// Linux's writeback does, and a volume whose code says how full it is
/// (EclipseFS) loses none, since nothing is kept without room for it.
fn a_full_volume_tells_the_next_sync_what_was_lost<F: Small>() {
    const SMALL: usize = 48 << 20;
    let platter = F::small(SMALL);
    let mut held = Held::new();
    let mut v = Volume::<F, _>::open(platter.clone(), SMALL as u64, held.memory(), false).unwrap();
    let mut out = vec![0u8; 4096];
    v.create("big", 0o100644, &mut out).unwrap();
    let piece = vec![0xabu8; 64 * 1024];
    let mut off = 0u64;
    let last = loop {
        match v.write("big", off, &piece) {
            Ok(n) if n == piece.len() => off += n as u64,
            last => break last,
        }
        assert!(off < 2 * SMALL as u64);
    };
    // The write the volume filled at is answered what the code says.
    assert!(matches!(last, Err(libc::ENOSPC) | Ok(_)), "{last:?}");
    let off = off + last.unwrap_or(0) as u64;
    let synced = v.sync();
    let size = listing_size(&mut v, "big");
    eprintln!("{}: {off} answered, {size} there, sync {synced:?}", F::NAME);
    match synced {
        Ok(()) => assert_eq!(size, off, "lost without a word"),
        Err(e) => {
            assert_eq!(e, libc::ENOSPC);
            assert!(F::NAME == "btrfs", "EclipseFS says when it is full");
        }
    }
    // Said once.
    assert_eq!(v.sync(), Ok(()));
    // Room made, the file can be written again.
    v.remove("big").unwrap();
    v.create("again", 0o100644, &mut out).unwrap();
    assert_eq!(v.write("again", 0, &piece), Ok(piece.len()));
    assert_eq!(v.sync(), Ok(()));
    assert_eq!(listing_size(&mut v, "again"), piece.len() as u64);
}

on_both!(a_full_volume_tells_the_next_sync_what_was_lost);
