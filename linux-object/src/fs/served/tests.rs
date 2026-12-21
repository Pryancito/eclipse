//! The kernel's side against a server that is a thread: what is asked, what
//! is kept, and what a server that lies or dies gets.

extern crate std;

use super::wire::{self, MSG, NAME_AREA, RECORD_HEAD, SLOTS, SLOT_LEN};
use super::*;
use alloc::vec;
use core::sync::atomic::AtomicUsize;
use std::thread;
use zircon_object::ZxError;

/// The bytes of the files the fake server has: byte `i` is `i % 251`.
fn content(offset: usize, len: usize) -> Vec<u8> {
    (offset..offset + len).map(|i| (i % 251) as u8).collect()
}

const BIG: usize = 200_000;

/// What the fake server has: each path from the top, whether it is a
/// directory, and a file's bytes, in the order they were made.
type Tree = Vec<(String, bool, Vec<u8>)>;

/// The most bytes `full.bin` takes: the fake volume is full after them.
const ROOM: usize = 100_000;

fn tree() -> Tree {
    let mut tree = vec![
        (String::from("Readme.TXT"), false, content(0, 10_000)),
        (String::from("docs"), true, Vec::new()),
        (String::from("big.bin"), false, content(0, BIG)),
        (String::from("evil"), true, Vec::new()),
        (String::from("gone.txt"), false, content(0, 5)),
        (String::from("full.bin"), false, Vec::new()),
    ];
    tree.extend((0..300).map(|i| (alloc::format!("docs/file-{i:03}"), false, content(0, i))));
    tree
}

fn record(name: &str, mode: u32, size: u64) -> Vec<u8> {
    // The tree keeps names as the kernel carries them; on the wire they are
    // the bytes they stand for, as a real server's disk has them.
    let name = kernel_hal::user_path::path_to_bytes(name);
    let rec_len = (RECORD_HEAD + name.len()).next_multiple_of(8);
    let mut r = vec![0u8; rec_len];
    r[0..2].copy_from_slice(&(rec_len as u16).to_ne_bytes());
    r[2..4].copy_from_slice(&(name.len() as u16).to_ne_bytes());
    r[4..8].copy_from_slice(&mode.to_ne_bytes());
    r[8..16].copy_from_slice(&size.to_ne_bytes());
    r[16..24].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
    r[RECORD_HEAD..RECORD_HEAD + name.len()].copy_from_slice(&name);
    r
}

fn record_of(path: &str, is_dir: bool, bytes: &[u8]) -> Vec<u8> {
    let mode = if is_dir { MODE_DIR | 0o755 } else { 0o100644 };
    record(split_path(path).1, mode, bytes.len() as u64)
}

/// One request to the fake server: `(status, a, data)`.
fn serve(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    const OK: (i64, u64, Vec<u8>) = (0, 0, Vec::new());
    let errno = |e: i64| (-e, 0, Vec::new());
    let (path, to) = names.split_once('\0').unwrap_or((names, ""));
    let at = tree.iter().position(|(p, _, _)| p == path);
    let is_dir =
        |tree: &Tree, path: &str| path.is_empty() || tree.iter().any(|(p, d, _)| p == path && *d);
    match op {
        // A name that would lead out of the mount.
        OP_LIST if path == "evil" => (1, LIST_END, record("../escape", 0o100644, 1)),
        OP_LIST if !is_dir(tree, path) => errno(2),
        OP_LIST => {
            let entries: Vec<_> = tree
                .iter()
                .filter(|(p, _, _)| split_path(p).0 == path)
                .collect();
            // A hundred to a reply, so that a long listing takes several.
            let from = (a as usize).min(entries.len());
            let upto = (from + 100).min(entries.len());
            let data = entries[from..upto]
                .iter()
                .flat_map(|(p, d, bytes)| record_of(p, *d, bytes))
                .collect();
            let next = if upto == entries.len() {
                LIST_END
            } else {
                upto as u64
            };
            ((upto - from) as i64, next, data)
        }
        OP_STATFS => {
            let numbers = [1024u64, 5000, 1200 - tree.len() as u64, 255, 0x4d44];
            (0, 0, numbers.iter().flat_map(|n| n.to_ne_bytes()).collect())
        }
        OP_SYNC => OK,
        OP_CREATE if at.is_some() => errno(17),
        OP_CREATE if !is_dir(tree, split_path(path).0) => errno(2),
        OP_CREATE => {
            tree.push((String::from(path), a == MODE_DIR as u64, Vec::new()));
            (1, 0, record_of(path, a == MODE_DIR as u64, &[]))
        }
        _ if at.is_none() || path == "gone.txt" => errno(2),
        OP_READ => {
            let bytes = &tree[at.unwrap()].2;
            let from = (a as usize).min(bytes.len());
            let n = b.min(bytes.len() - from).min(DATA_AREA);
            (n as i64, 0, bytes[from..from + n].to_vec())
        }
        OP_WRITE => {
            let bytes = &mut tree[at.unwrap()].2;
            let room = if path == "full.bin" {
                ROOM.saturating_sub(a as usize)
            } else {
                usize::MAX
            };
            let n = b.min(room);
            if n == 0 {
                return errno(28);
            }
            let end = a as usize + n;
            if bytes.len() < end {
                bytes.resize(end, 0);
            }
            bytes[a as usize..end].copy_from_slice(&data[..n]);
            (n as i64, 0, Vec::new())
        }
        OP_TRUNCATE => {
            tree[at.unwrap()].2.resize(a as usize, 0);
            OK
        }
        OP_SETTIME => OK,
        OP_REMOVE if tree.iter().any(|(p, _, _)| split_path(p).0 == path) => errno(39),
        OP_REMOVE => {
            tree.remove(at.unwrap());
            OK
        }
        OP_RENAME => {
            tree.retain(|(p, _, _)| p != to);
            for (p, _, _) in tree.iter_mut() {
                if let Some(rest) = under(p, path) {
                    *p = alloc::format!("{to}{rest}");
                }
            }
            let (p, d, bytes) = tree.iter().find(|(p, _, _)| p == to).unwrap();
            (1, 0, record_of(p, *d, bytes))
        }
        _ => errno(38),
    }
}

/// How a fake server ends: on the first request `op` it gets, after doing
/// it or before, it goes without answering -- or, when it `hangs`, stays
/// and answers nothing more.
#[derive(Clone, Copy)]
struct DiesOn {
    op: u32,
    done_first: bool,
    hangs: bool,
}

/// A fake server of `tree` as a thread, and the kernel's link to it.
fn server(
    tree: &Arc<std::sync::Mutex<Tree>>,
    asked: &Arc<[AtomicUsize; 16]>,
    dies_on: Option<DiesOn>,
) -> (Arc<Link>, thread::JoinHandle<ZxError>) {
    server_with(tree, asked, dies_on, serve)
}

/// How a fake server answers one request: [`serve`]'s shape.
type Answers = fn(&mut Tree, u32, &str, u64, usize, &[u8]) -> (i64, u64, Vec<u8>);

/// [`server`], answering with `answers`.
fn server_with(
    tree: &Arc<std::sync::Mutex<Tree>>,
    asked: &Arc<[AtomicUsize; 16]>,
    dies_on: Option<DiesOn>,
    answers: Answers,
) -> (Arc<Link>, thread::JoinHandle<ZxError>) {
    server_deferring(tree, asked, dies_on, answers, None)
}

/// [`server_with`], which answers a request `defer` once it has done it
/// and answered the request after it: the answers come back in another
/// order than the server did what was asked.
fn server_deferring(
    tree: &Arc<std::sync::Mutex<Tree>>,
    asked: &Arc<[AtomicUsize; 16]>,
    dies_on: Option<DiesOn>,
    answers: Answers,
    defer: Option<u32>,
) -> (Arc<Link>, thread::JoinHandle<ZxError>) {
    let (ours, servers) = Fifo::create(SLOTS, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let link = Arc::new(Link::new(ours, window.clone()).unwrap());
    let (t, n) = (tree.clone(), asked.clone());
    let server = thread::spawn(move || {
        let mut deferred: Option<[u8; MSG]> = None;
        loop {
            let mut m = [0u8; MSG];
            match servers.read(MSG, &mut m, 1) {
                Ok(_) => {}
                Err(ZxError::SHOULD_WAIT) => {
                    thread::yield_now();
                    continue;
                }
                // The kernel's end is gone: the mount is.
                Err(e) => return e,
            }
            let op = u32::from_ne_bytes([m[0], m[1], m[2], m[3]]);
            let request = wire::decode(&m);
            let names = u32::from_ne_bytes([m[20], m[21], m[22], m[23]]) as usize;
            let slot = (request.reqid as usize & (SLOTS - 1)) * SLOT_LEN;
            let mut path = vec![0u8; names];
            window.read(slot, &mut path).unwrap();
            // Bytes on the wire, read back into the `str` the tree keeps.
            // A name sent as escapes rather than as its bytes would read back
            // as another name, and not be found.
            let path = kernel_hal::user_path::bytes_to_path(&path).into_owned();
            let path = path.as_str();
            let mut sent = vec![
                0u8;
                if op == OP_WRITE {
                    request.b as usize
                } else {
                    0
                }
            ];
            window.read(slot + NAME_AREA, &mut sent).unwrap();
            let dies = dies_on.filter(|d| d.op == op);
            if dies.is_some_and(|d| d.hangs) {
                // Its end of the FIFO stays open, as a process's does that is
                // stopped or spins, until the kernel lets go of the other.
                let mut closed = [0u8; MSG];
                while servers.read(MSG, &mut closed, 1) != Err(ZxError::PEER_CLOSED) {
                    thread::yield_now();
                }
                return ZxError::TIMED_OUT;
            }
            if dies.is_some_and(|d| !d.done_first) {
                return ZxError::CANCELED;
            }
            n[op as usize].fetch_add(1, Ordering::Relaxed);
            let (status, a, data) = answers(
                &mut t.lock().unwrap(),
                op,
                path,
                request.a,
                request.b as usize,
                &sent,
            );
            if dies.is_some() {
                return ZxError::CANCELED;
            }
            window.write(slot + NAME_AREA, &data).unwrap();
            m[8..16].copy_from_slice(&a.to_ne_bytes());
            m[16..20].copy_from_slice(&(data.len() as u32).to_ne_bytes());
            m[24..32].copy_from_slice(&status.to_ne_bytes());
            if defer == Some(op) && deferred.is_none() {
                deferred = Some(m);
                continue;
            }
            servers.write(MSG, &m, 1).unwrap();
            if let Some(m) = deferred.take() {
                // Long enough for the kernel to be done with the answer before.
                thread::sleep(std::time::Duration::from_millis(50));
                servers.write(MSG, &m, 1).unwrap();
            }
        }
    });
    (link, server)
}

/// A mount of the fake server's tree, and how many requests of each kind it
/// has answered.
struct Mount {
    fs: Arc<ServedFs>,
    tree: Arc<std::sync::Mutex<Tree>>,
    asked: Arc<[AtomicUsize; 16]>,
    servers: Vec<thread::JoinHandle<ZxError>>,
}

impl Mount {
    fn new() -> Self {
        Self::with(false, None)
    }

    fn with(read_only: bool, dies_on: Option<DiesOn>) -> Self {
        let tree = Arc::new(std::sync::Mutex::new(tree()));
        let asked = Arc::new([const { AtomicUsize::new(0) }; 16]);
        let (link, server) = server(&tree, &asked, dies_on);
        let fs = ServedFs::new(link, true, read_only);
        fs.mounted.store(true, Ordering::Release);
        Mount {
            fs,
            tree,
            asked,
            servers: vec![server],
        }
    }

    /// A mount whose first server goes on its first request `op`.
    fn dying_on(op: u32, done_first: bool) -> Self {
        Self::with(
            false,
            Some(DiesOn {
                op,
                done_first,
                hangs: false,
            }),
        )
    }

    /// Another server of the same tree takes the mount over: whether it
    /// was let.
    fn next_server(&mut self) -> bool {
        let (link, server) = server(&self.tree, &self.asked, None);
        let taken = self.fs.take_over(link.clone()).is_some();
        if !taken {
            link.close();
        }
        self.servers.push(server);
        taken
    }

    /// The server of the moment goes, as a process that is killed does.
    fn kill_server(&mut self) {
        self.fs.link().close();
        for server in self.servers.drain(..) {
            let _ = server.join();
        }
    }

    /// The same mount, taken over by another server `after_ms` from now.
    fn next_server_in(mut self, after_ms: u64) -> thread::JoinHandle<Self> {
        thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(after_ms));
            // The one before is seen to be gone first: a request may be
            // what finds out.
            while !self.next_server() {
                thread::yield_now();
            }
            self
        })
    }

    /// How many requests `op` the server has answered.
    fn asked(&self, op: u32) -> usize {
        self.asked[op as usize].load(Ordering::Relaxed)
    }

    /// The bytes the server has for the file `path`.
    fn on_server(&self, path: &str) -> Option<Vec<u8>> {
        let tree = self.tree.lock().unwrap();
        tree.iter()
            .find(|(p, _, _)| p == path)
            .map(|(_, _, bytes)| bytes.clone())
    }

    /// The names an open directory reads, from the place `at` on.
    fn names_from(dir: &Arc<dyn INode>, mut at: usize) -> Vec<String> {
        let mut names = Vec::new();
        while let Some(Ok((_, name, next))) = entry_at(&**dir, at) {
            names.push(name);
            at = next;
        }
        names
    }

    fn root(&self) -> Arc<dyn INode> {
        self.fs.root_inode()
    }

    /// Unmount, and what the server's end of the FIFO then said.
    fn unmount(mut self) -> ZxError {
        self.fs.mounted.store(false, Ordering::Release);
        self.fs.link().close();
        self.servers.pop().unwrap().join().unwrap()
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.fs.mounted.store(false, Ordering::Release);
        self.fs.link().close();
        for server in self.servers.drain(..) {
            let _ = server.join();
        }
    }
}

#[test]
fn a_directory_is_what_the_server_listed_and_is_asked_for_once() {
    let mount = Mount::new();
    let root = mount.root();
    assert_eq!(root.get_entry(0).unwrap(), ".");
    assert_eq!(root.get_entry(1).unwrap(), "..");
    assert_eq!(root.get_entry(2).unwrap(), "Readme.TXT");
    assert_eq!(root.get_entry(3).unwrap(), "docs");
    assert_eq!(root.get_entry(8), Err(FsError::EntryNotFound));
    let readme = root.find("Readme.TXT").unwrap();
    let meta = readme.metadata().unwrap();
    assert_eq!((meta.size, meta.type_), (10_000, FileType::File));
    assert_eq!(meta.mtime.sec, 1_700_000_000);
    assert_eq!(meta.blk_size, 1024);
    assert_eq!(root.find("nothing").err(), Some(FsError::EntryNotFound));
    // All of that was one listing.
    assert_eq!(mount.asked(OP_LIST), 1);
}

#[test]
fn a_name_matches_whatever_its_case_and_keeps_the_directorys_spelling() {
    let mount = Mount::new();
    let root = mount.root();
    let a = root.find("readme.txt").unwrap().metadata().unwrap();
    let b = root.find("Readme.TXT").unwrap().metadata().unwrap();
    // One file, however it was asked for: the same inode number.
    assert_eq!(a.inode, b.inode);
    assert_eq!(a.dev, b.dev);
}

/// A name the server has as bytes that are not UTF-8 is listed, opened,
/// renamed and removed: the listing carries it as `user_path` escapes and
/// every request sends it back as its bytes (the fake reads the wire as
/// bytes, so a name sent as escapes would be another name it does not have).
#[test]
fn a_name_that_is_not_utf8_is_listed_opened_renamed_and_removed() {
    let mount = Mount::new();
    let root = mount.root();
    let name = kernel_hal::user_path::bytes_to_path(b"caf\xe9").into_owned();
    root.create(&name, FileType::File, 0o644).unwrap();
    let names: Vec<String> = (0..9).filter_map(|i| root.get_entry(i).ok()).collect();
    assert!(names.contains(&name), "{:?}", names);
    let file = root.find(&name).unwrap();
    file.write_at(0, b"hola").unwrap();
    let mut buf = [0u8; 4];
    assert_eq!(file.read_at(0, &mut buf).unwrap(), 4);
    let to = kernel_hal::user_path::bytes_to_path(b"\xff\xfe").into_owned();
    root.move_(&name, &root, &to).unwrap();
    assert_eq!(root.find(&name).err(), Some(FsError::EntryNotFound));
    assert!(root.find(&to).is_ok());
    root.unlink(&to).unwrap();
    assert_eq!(root.find(&to).err(), Some(FsError::EntryNotFound));
}

#[test]
fn a_listing_that_takes_several_replies_is_whole() {
    let mount = Mount::new();
    let docs = mount.root().find("docs").unwrap();
    assert_eq!(docs.metadata().unwrap().type_, FileType::Dir);
    let (meta, name) = docs.get_entry_with_metadata(2 + 299).unwrap();
    assert_eq!((name.as_str(), meta.size), ("file-299", 299));
    assert_eq!(docs.get_entry(2 + 300), Err(FsError::EntryNotFound));
    // The top once, `docs` in three replies.
    assert_eq!(mount.asked(OP_LIST), 4);
    // `..` of a directory is the directory above, by number too.
    let up = docs.find("..").unwrap().metadata().unwrap();
    assert_eq!(up.inode, mount.root().metadata().unwrap().inode);
    let (dotdot, _) = docs.get_entry_with_metadata(1).unwrap();
    assert_eq!(dotdot.inode, up.inode);
}

#[test]
fn a_file_reads_what_the_server_has_a_window_at_a_time() {
    let mount = Mount::new();
    let big = mount.root().find("big.bin").unwrap();
    let mut buf = vec![0u8; 150_000];
    assert_eq!(big.read_at(60_000, &mut buf), Ok(140_000));
    assert_eq!(buf[..140_000], content(60_000, 140_000)[..]);
    // 140000 bytes are three windows of 64 KiB.
    assert_eq!(mount.asked(OP_READ), 3);
    assert_eq!(big.read_at(BIG, &mut buf), Ok(0));
    assert_eq!(big.read_at(BIG + 5, &mut buf), Ok(0));
    assert_eq!(mount.asked(OP_READ), 3);
    assert_eq!(mount.root().read_at(0, &mut buf), Err(FsError::IsDir));
}

#[test]
fn the_servers_errno_is_the_error() {
    let mount = Mount::new();
    let gone = mount.root().find("gone.txt").unwrap();
    assert_eq!(gone.read_at(0, &mut [0u8; 8]), Err(FsError::EntryNotFound));
}

#[test]
fn a_listing_with_a_name_that_leads_out_is_refused_whole() {
    let mount = Mount::new();
    let evil = mount.root().find("evil").unwrap();
    assert_eq!(evil.get_entry(2), Err(FsError::DeviceError));
    assert!(evil.find("../escape").is_err());
    assert!(evil.find("escape").is_err());
}

#[test]
fn the_numbers_are_the_servers() {
    let mount = Mount::new();
    let info = mount.fs.info();
    assert_eq!((info.bsize, info.blocks, info.bfree), (1024, 5000, 894));
    assert_eq!((info.namemax, info.ftype), (255, 0x4d44));
}

#[test]
fn a_filesystem_being_mounted_is_asked_nothing() {
    let (ours, _servers) = Fifo::create(SLOTS, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let fs = ServedFs::new(Arc::new(Link::new(ours, window).unwrap()), false, false);
    // Nobody answers on the other end: these return at once all the same.
    assert_eq!(fs.info().bsize, 4096);
    let meta = fs.root_inode().metadata().unwrap();
    assert_eq!((meta.type_, meta.blk_size), (FileType::Dir, 4096));
}

#[test]
fn what_was_listed_outlives_the_server_and_the_rest_is_an_error() {
    let mount = Mount::new();
    let root = mount.root();
    let readme = root.find("Readme.TXT").unwrap();
    let fs = mount.fs.clone();
    // The mount goes: the server sees its FIFO closed.
    assert_eq!(mount.unmount(), ZxError::PEER_CLOSED);
    assert_eq!(readme.metadata().unwrap().size, 10_000);
    assert_eq!(root.get_entry(3).unwrap(), "docs");
    assert_eq!(readme.read_at(0, &mut [0u8; 8]), Err(FsError::DeviceError));
    assert!(root.find("docs").unwrap().get_entry(2).is_err());
    drop(fs);
}

#[test]
fn a_server_that_dies_with_none_after_it_is_an_error_once_the_wait_is_over() {
    let (ours, servers) = Fifo::create(SLOTS, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let fs = ServedFs::new(Arc::new(Link::new(ours, window).unwrap()), false, false);
    fs.mounted.store(true, Ordering::Release);
    fs.grace_ms.store(30, Ordering::Relaxed);
    drop(servers);
    let before = std::time::Instant::now();
    assert_eq!(fs.root_inode().get_entry(2), Err(FsError::DeviceError));
    assert!(before.elapsed() >= std::time::Duration::from_millis(30));
    // And at once from then on.
    let before = std::time::Instant::now();
    assert_eq!(fs.root_inode().get_entry(2), Err(FsError::DeviceError));
    assert!(before.elapsed() < std::time::Duration::from_millis(30));
}

/// A server that holds its end of the FIFO and answers nothing: the
/// request that waited as long as a request waits has it killed, and is
/// answered by the server that takes the mount over.
#[test]
fn a_server_that_hangs_is_killed_and_the_next_one_answers() {
    let hangs = DiesOn {
        op: OP_READ,
        done_first: false,
        hangs: true,
    };
    let mount = Mount::with(false, Some(hangs));
    let readme = mount.root().find("Readme.TXT").unwrap();
    let killed = Arc::new(AtomicUsize::new(0));
    let kills = killed.clone();
    mount.fs.server_killed_with(
        1,
        Box::new(move || {
            kills.fetch_add(1, Ordering::Relaxed);
        }),
    );
    mount.fs.link().hung_after_ms.store(60, Ordering::Relaxed);
    // No server may have the mount while that one has it.
    let first = mount.fs.link();
    let coming = mount.next_server_in(0);
    let before = std::time::Instant::now();
    let mut buf = [0u8; 100];
    assert_eq!(readme.read_at(5000, &mut buf), Ok(100));
    assert_eq!(buf[..], content(5000, 100)[..]);
    assert!(before.elapsed() >= std::time::Duration::from_millis(60));
    assert_eq!(killed.load(Ordering::Relaxed), 1);
    assert!(first.is_dead());
    let mount = coming.join().unwrap();
    // The one that hung saw its FIFO closed, as a killed one's is.
    assert!(!Arc::ptr_eq(&first, &mount.fs.link()));
    assert_eq!(mount.asked(OP_READ), 1);
}

#[test]
fn a_request_with_no_server_waits_for_the_next_one() {
    let mut mount = Mount::new();
    let readme = mount.root().find("Readme.TXT").unwrap();
    mount.kill_server();
    let coming = mount.next_server_in(50);
    // Asked while there is no server: answered by the one that comes.
    let mut buf = [0u8; 100];
    assert_eq!(readme.read_at(5000, &mut buf), Ok(100));
    assert_eq!(buf[..], content(5000, 100)[..]);
    let mount = coming.join().unwrap();
    // What was listed before is still what the mount has.
    assert_eq!(mount.asked(OP_LIST), 1);
    assert_eq!(
        mount.root().find("docs").unwrap().get_entry(2).unwrap(),
        "file-000"
    );
}

#[test]
fn a_mount_with_a_server_is_not_taken_over() {
    let mut mount = Mount::new();
    assert!(!mount.next_server());
    assert_eq!(mount.root().get_entry(2).unwrap(), "Readme.TXT");
    mount.kill_server();
    assert!(mount.next_server());
    assert_eq!(
        mount.root().find("docs").unwrap().get_entry(2).unwrap(),
        "file-000"
    );
}

/// A sync with no server, and none on its way, does not say that what the
/// last one answered reached the device while it is only in the memory the
/// mount keeps for the next: `fsync` would lie, and a plain unmount (which
/// syncs first) would let go of that memory. A server that comes later
/// still finds the mount, and syncs it.
#[test]
fn a_server_that_comes_after_the_wait_still_finds_the_mount() {
    let mut mount = Mount::new();
    *mount.fs.kept.lock() = Some(VmObject::new_paged(1));
    mount.fs.grace_ms.store(0, Ordering::Relaxed);
    let root = mount.root();
    root.create("new", FileType::File, 0o644).unwrap();
    mount.kill_server();
    thread::sleep(std::time::Duration::from_millis(5));
    assert!(root.find("elsewhere").is_err());
    assert_eq!(mount.fs.sync(), Err(FsError::DeviceError));
    assert!(mount.next_server());
    assert_eq!(root.find("docs").unwrap().get_entry(2).unwrap(), "file-000");
    assert_eq!(mount.fs.sync(), Ok(()));
}

/// With no memory kept, a server that is gone took what it had with it:
/// there is nothing of the kernel's to write.
#[test]
fn a_deserted_mount_with_nothing_kept_syncs() {
    let mut mount = Mount::new();
    mount.fs.grace_ms.store(0, Ordering::Relaxed);
    mount.root().create("new", FileType::File, 0o644).unwrap();
    mount.kill_server();
    thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(mount.fs.sync(), Ok(()));
}

/// A fake mount helper on a thread that answers one `OP_ADOPT` by having
/// the next server of `mount` take it over, and gives back the mount and
/// what it was asked: the names and the options.
fn adopting_helper(mut mount: Mount) -> thread::JoinHandle<(Mount, String, String)> {
    let (ours, theirs) = Fifo::create(SLOTS, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let link = Arc::new(Link::new(ours, window.clone()).unwrap());
    let installed = helper::install(link);
    thread::spawn(move || {
        let mut m = [0u8; MSG];
        while theirs.read(MSG, &mut m, 1).is_err() {
            thread::yield_now();
        }
        assert_eq!(
            u32::from_ne_bytes([m[0], m[1], m[2], m[3]]),
            helper::OP_ADOPT
        );
        let request = wire::decode(&m);
        let names = u32::from_ne_bytes([m[20], m[21], m[22], m[23]]) as usize;
        let slot = (request.reqid as usize & (SLOTS - 1)) * SLOT_LEN;
        let mut path = vec![0u8; names];
        window.read(slot, &mut path).unwrap();
        let mut data = vec![0u8; request.b as usize];
        window.read(slot + NAME_AREA, &mut data).unwrap();
        // The request that asked for it waits for it as long as it would
        // for any next server.
        let waiting = mount.fs.adoption.lock().waiting_until;
        assert!(
            waiting > link::now_ms(),
            "the requests wait for the server the helper is starting"
        );
        // The server it starts takes the mount over before the answer.
        assert!(mount.next_server());
        m[24..32].copy_from_slice(&0i64.to_ne_bytes());
        theirs.write(MSG, &m, 1).unwrap();
        installed.left();
        (
            mount,
            String::from_utf8(path).unwrap(),
            String::from_utf8(data).unwrap(),
        )
    })
}

#[test]
fn a_mount_whose_watcher_died_too_gets_its_next_server_from_the_helper() {
    let _one = helper::TEST_LOCK.lock();
    let at = "/served-test/adopted";
    let mut mount = Mount::new();
    mount.fs.adopt_after_ms.store(20, Ordering::Relaxed);
    mount.fs.grace_ms.store(5_000, Ordering::Relaxed);
    *mount.fs.shown.lock() = (String::from("/dev/vdb1"), String::from("vfat"), 0);
    MOUNTS.lock().push((String::from(at), mount.fs.clone()));
    made_with_options(at, "utf8");
    let fs = mount.fs.clone();
    let readme = mount.root().find("Readme.TXT").unwrap();
    // The server dies, and no watcher starts another: the helper is asked
    // for one, and the request waits for it.
    mount.kill_server();
    let helper = adopting_helper(mount);
    let mut buf = [0u8; 100];
    assert_eq!(readme.read_at(5000, &mut buf), Ok(100));
    assert_eq!(buf[..], content(5000, 100)[..]);
    let (mut mount, names, options) = helper.join().unwrap();
    assert_eq!(names, "/dev/vdb1\0/served-test/adopted\0vfat");
    assert_eq!(options, "utf8");
    // The requests wait for the server asked for as long as for any next
    // one.

    // Its server dies again at once: the helper is not asked again so soon,
    // and once the wait is over the request fails.
    fs.grace_ms.store(100, Ordering::Relaxed);
    mount.kill_server();
    assert!(readme.read_at(0, &mut buf).is_err());
    assert_eq!(
        fs.adoption.lock().turn,
        1,
        "one mount whose servers die as soon as they start does not keep \
         the helper busy"
    );
    MOUNTS.lock().retain(|(place, _)| place != at);
}

#[test]
fn a_write_the_server_died_under_is_written_by_the_next() {
    for done_first in [false, true] {
        let mount = Mount::dying_on(OP_WRITE, done_first);
        let file = mount.root().find("Readme.TXT").unwrap();
        let coming = mount.next_server_in(20);
        assert_eq!(file.write_at(3, b"written"), Ok(7));
        let mount = coming.join().unwrap();
        assert_eq!(
            mount.on_server("Readme.TXT").unwrap()[..10],
            *b"\x00\x01\x02written"
        );
        assert_eq!(file.metadata().unwrap().size, 10_000);
    }
}

#[test]
fn a_file_the_dead_server_made_is_the_file_that_was_asked_for() {
    for done_first in [false, true] {
        let mount = Mount::dying_on(OP_CREATE, done_first);
        let root = mount.root();
        root.get_entry(2).unwrap();
        let coming = mount.next_server_in(20);
        // The second server says it exists, when the first made it: that
        // is the answer to the first request, not a refusal.
        let made = root.create("new.txt", FileType::File, 0o644).unwrap();
        let mount = coming.join().unwrap();
        assert_eq!(mount.on_server("new.txt").unwrap(), b"");
        assert_eq!(made.write_at(0, b"abc"), Ok(3));
        assert_eq!(mount.on_server("new.txt").unwrap(), b"abc");
        // And one that is there is still refused.
        assert_eq!(
            root.create("new.txt", FileType::File, 0o644).err(),
            Some(FsError::EntryExist)
        );
    }
}

#[test]
fn a_file_the_dead_server_removed_is_removed() {
    for done_first in [false, true] {
        let mount = Mount::dying_on(OP_REMOVE, done_first);
        let root = mount.root();
        let coming = mount.next_server_in(20);
        assert_eq!(root.unlink("Readme.TXT"), Ok(()));
        let mount = coming.join().unwrap();
        assert!(mount.on_server("Readme.TXT").is_none());
        assert!(root.find("Readme.TXT").is_err());
        assert_eq!(root.unlink("Readme.TXT"), Err(FsError::EntryNotFound));
    }
}

#[test]
fn a_file_the_dead_server_renamed_is_under_its_new_name() {
    for done_first in [false, true] {
        let mount = Mount::dying_on(OP_RENAME, done_first);
        let root = mount.root();
        let file = root.find("Readme.TXT").unwrap();
        let coming = mount.next_server_in(20);
        assert_eq!(root.move_("Readme.TXT", &root, "here.txt"), Ok(()));
        let mount = coming.join().unwrap();
        assert!(mount.on_server("Readme.TXT").is_none());
        assert_eq!(mount.on_server("here.txt").unwrap(), content(0, 10_000));
        assert!(root.find("Readme.TXT").is_err());
        // The open file is the renamed one.
        assert_eq!(file.write_at(10_000, b"!"), Ok(1));
        assert_eq!(mount.on_server("here.txt").unwrap().len(), 10_001);
    }
}

#[test]
fn a_window_too_short_for_a_slot_is_not_a_link() {
    let (ours, _servers) = Fifo::create(SLOTS, MSG);
    assert!(Link::new(ours, VmObject::new_paged(4)).is_err());
    let (ours, _servers) = Fifo::create(SLOTS, MSG + 8);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    assert!(Link::new(ours, window).is_err());
}

#[test]
fn an_unmount_closes_the_mounts_at_and_under_the_place() {
    let mount_at = |at: &str| {
        let (ours, servers) = Fifo::create(SLOTS, MSG);
        let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
        let link = Arc::new(Link::new(ours, window).unwrap());
        let fs = ServedFs::new(link.clone(), false, false);
        fs.mounted.store(true, Ordering::Release);
        MOUNTS.lock().push((String::from(at), fs));
        (link, servers)
    };
    let (a, _a_end) = mount_at("/served-test/a");
    let (under, _under_end) = mount_at("/served-test/a/deep/er");
    let (beside, _beside_end) = mount_at("/served-test/ab");
    unmounted("/served-test/a");
    assert!(a.is_dead() && under.is_dead());
    assert!(!beside.is_dead());
    unmounted("/served-test/ab");
    assert!(beside.is_dead());
}

#[test]
fn a_write_is_the_servers_when_it_returns_and_the_size_is_the_files() {
    let mount = Mount::new();
    let root = mount.root();
    let readme = root.find("Readme.TXT").unwrap();
    assert_eq!(readme.write_at(9_990, &[7; 30]), Ok(30));
    assert_eq!(mount.on_server("Readme.TXT").unwrap()[9_990..], [7; 30]);
    // Every inode of the file has the new size, and nobody was asked.
    assert_eq!(readme.metadata().unwrap().size, 10_020);
    assert_eq!(
        root.find("readme.txt").unwrap().metadata().unwrap().size,
        10_020
    );
    assert!(readme.metadata().unwrap().mtime.sec > 1_700_000_000);
    assert_eq!(mount.asked(OP_LIST), 1);
    let mut back = [0u8; 40];
    assert_eq!(readme.read_at(9_985, &mut back), Ok(35));
    assert_eq!(back[5..35], [7; 30]);
    // A long write goes a window at a time.
    let long = content(3, 150_000);
    assert_eq!(readme.write_at(0, &long), Ok(150_000));
    assert_eq!(mount.asked(OP_WRITE), 1 + 3);
    assert_eq!(mount.on_server("Readme.TXT").unwrap(), long);
    assert_eq!(readme.write_at(0, &[]), Ok(0));
    assert_eq!(root.write_at(0, b"x"), Err(FsError::IsDir));
}

#[test]
fn a_volume_that_fills_up_is_a_short_write_and_then_no_space() {
    let mount = Mount::new();
    let full = mount.root().find("full.bin").unwrap();
    let piece = vec![1u8; 150_000];
    assert_eq!(full.write_at(0, &piece), Ok(ROOM));
    assert_eq!(full.metadata().unwrap().size, ROOM);
    assert_eq!(full.write_at(ROOM, &piece), Err(FsError::NoDeviceSpace));
    assert_eq!(full.metadata().unwrap().size, ROOM);
}

#[test]
fn a_file_is_cut_and_grown() {
    let mount = Mount::new();
    let big = mount.root().find("big.bin").unwrap();
    big.resize(1000).unwrap();
    assert_eq!(big.metadata().unwrap().size, 1000);
    assert_eq!(mount.on_server("big.bin").unwrap(), content(0, 1000));
    big.resize(3000).unwrap();
    let mut back = vec![1u8; 4000];
    assert_eq!(big.read_at(0, &mut back), Ok(3000));
    assert!(back[1000..3000].iter().all(|b| *b == 0));
    assert_eq!(mount.root().resize(0), Err(FsError::IsDir));
}

#[test]
fn what_is_made_is_in_the_listing_without_asking_for_it_again() {
    let mount = Mount::new();
    let root = mount.root();
    let made = root.create("new.txt", FileType::File, 0o644).unwrap();
    assert_eq!(made.metadata().unwrap().type_, FileType::File);
    assert_eq!(made.write_at(0, b"hello"), Ok(5));
    let found = root.find("NEW.TXT").unwrap().metadata().unwrap();
    assert_eq!(
        (found.size, found.inode),
        (5, made.metadata().unwrap().inode)
    );
    let dir = root.create("sub", FileType::Dir, 0o755).unwrap();
    assert_eq!(dir.metadata().unwrap().type_, FileType::Dir);
    // A directory just made is listed, and is empty.
    let inside = dir.create("inside", FileType::File, 0o644).unwrap();
    assert_eq!(inside.write_at(0, b"x"), Ok(1));
    assert_eq!(mount.on_server("sub/inside").unwrap(), b"x");
    assert_eq!(Mount::names_from(&dir, 2), ["inside"]);
    assert_eq!(root.get_entry(2 + 7).unwrap(), "sub");
    // A place left empty is the next one taken.
    root.unlink("big.bin").unwrap();
    root.create("small.bin", FileType::File, 0o644).unwrap();
    assert_eq!(root.get_entry(2 + 2).unwrap(), "small.bin");
    // The top was listed once; `sub` once, empty.
    assert_eq!(mount.asked(OP_LIST), 2);
    // What is there is not made again, and the server is not asked.
    assert_eq!(
        root.create("Docs", FileType::File, 0o644).err(),
        Some(FsError::EntryExist)
    );
    assert_eq!(
        root.create("a/b", FileType::File, 0o644).err(),
        Some(FsError::InvalidParam)
    );
    assert_eq!(
        root.create("link", FileType::SymLink, 0o777).err(),
        Some(FsError::NotSupported)
    );
    assert_eq!(
        made.create("x", FileType::File, 0o644).err(),
        Some(FsError::NotDir)
    );
    assert_eq!(mount.asked(OP_CREATE), 4);
}

#[test]
fn a_directory_read_while_it_is_emptied_misses_nothing() {
    let mount = Mount::new();
    let docs = mount.root().find("docs").unwrap();
    // As `rm -r` does: read some names, remove them, read on.
    let mut at = 0;
    let mut removed = 0;
    loop {
        let mut names = Vec::new();
        while names.len() < 40 {
            match entry_at(&*docs, at) {
                Some(Ok((_, name, next))) => {
                    names.push(name);
                    at = next;
                }
                _ => break,
            }
        }
        if names.is_empty() {
            break;
        }
        for name in names.iter().filter(|n| *n != "." && *n != "..") {
            docs.unlink(name).unwrap();
            removed += 1;
        }
    }
    assert_eq!(removed, 300);
    assert_eq!(Mount::names_from(&docs, 0), [".", ".."]);
    assert_eq!(docs.get_entry(2), Err(FsError::EntryNotFound));
    mount.root().unlink("docs").unwrap();
    assert_eq!(
        mount.root().find("docs").err(),
        Some(FsError::EntryNotFound)
    );
    assert!(mount.on_server("docs/file-000").is_none());
}

#[test]
fn a_removed_file_is_nobodys_and_its_name_is_free() {
    let mount = Mount::new();
    let root = mount.root();
    let readme = root.find("Readme.TXT").unwrap();
    assert_eq!(root.unlink("docs"), Err(FsError::DirNotEmpty));
    assert_eq!(root.unlink("nothing"), Err(FsError::EntryNotFound));
    root.unlink("readme.txt").unwrap();
    assert_eq!(root.find("Readme.TXT").err(), Some(FsError::EntryNotFound));
    // Whoever still holds it is told, and the server is not asked about a
    // path that may be another file's by now.
    assert_eq!(readme.metadata().unwrap().nlinks, 0);
    let asked = (mount.asked(OP_READ), mount.asked(OP_WRITE));
    assert_eq!(
        readme.read_at(0, &mut [0u8; 8]),
        Err(FsError::EntryNotFound)
    );
    assert_eq!(readme.write_at(0, b"x"), Err(FsError::EntryNotFound));
    assert_eq!((mount.asked(OP_READ), mount.asked(OP_WRITE)), asked);
    let again = root.create("Readme.TXT", FileType::File, 0o644).unwrap();
    assert_ne!(
        again.metadata().unwrap().inode,
        readme.metadata().unwrap().inode
    );
    assert_eq!(again.metadata().unwrap().size, 0);
}

#[test]
fn a_renamed_file_is_the_same_file_under_its_new_name() {
    let mount = Mount::new();
    let root = mount.root();
    let docs = root.find("docs").unwrap();
    let readme = root.find("Readme.TXT").unwrap();
    let ino = readme.metadata().unwrap().inode;
    root.move_("Readme.TXT", &docs, "moved.txt").unwrap();
    assert_eq!(root.find("Readme.TXT").err(), Some(FsError::EntryNotFound));
    assert_eq!(
        docs.find("moved.txt").unwrap().metadata().unwrap().inode,
        ino
    );
    // The inode held from before goes on, under the new path.
    assert_eq!(readme.write_at(0, b"still here"), Ok(10));
    assert_eq!(
        mount.on_server("docs/moved.txt").unwrap()[..10],
        *b"still here"
    );
    // Over a file that is there: that one is gone.
    let victim = docs.find("file-007").unwrap();
    docs.move_("moved.txt", &docs, "file-007").unwrap();
    assert_eq!(victim.metadata().unwrap().nlinks, 0);
    assert_eq!(
        victim.read_at(0, &mut [0u8; 8]),
        Err(FsError::EntryNotFound)
    );
    let now = docs.find("file-007").unwrap().metadata().unwrap();
    assert_eq!((now.inode, now.size), (ino, 10_000));
    assert_eq!(Mount::names_from(&docs, 2).len(), 300);
    assert_eq!(
        root.move_("nothing", &docs, "x"),
        Err(FsError::EntryNotFound)
    );
    assert_eq!(root.move_("big.bin", &readme, "x"), Err(FsError::NotDir));
    // To the name it has: nothing to do, and nothing asked.
    let renames = mount.asked(OP_RENAME);
    root.move_("big.bin", &root, "big.bin").unwrap();
    assert_eq!(mount.asked(OP_RENAME), renames);
}

#[test]
fn a_renamed_directory_takes_what_was_listed_below_it() {
    let mount = Mount::new();
    let root = mount.root();
    let docs = root.find("docs").unwrap();
    let file = docs.find("file-100").unwrap();
    let lists = mount.asked(OP_LIST);
    root.move_("docs", &root, "papers").unwrap();
    assert_eq!(root.find("docs").err(), Some(FsError::EntryNotFound));
    // The directory held from before, and the file in it, go on.
    assert_eq!(
        docs.find("file-100").unwrap().metadata().unwrap().inode,
        file.metadata().unwrap().inode
    );
    let mut back = [0u8; 100];
    assert_eq!(file.read_at(0, &mut back), Ok(100));
    assert_eq!(back[..], content(0, 100)[..]);
    let made = docs.create("new", FileType::File, 0o644).unwrap();
    assert_eq!(made.write_at(0, b"x"), Ok(1));
    assert_eq!(mount.on_server("papers/new").unwrap(), b"x");
    let papers = root.find("papers").unwrap();
    assert_eq!(Mount::names_from(&papers, 2).len(), 301);
    // None of it was listed again.
    assert_eq!(mount.asked(OP_LIST), lists);
    // Not into itself.
    assert_eq!(
        root.move_("papers", &papers, "inside"),
        Err(FsError::InvalidParam)
    );
}

#[test]
fn a_read_only_mount_is_asked_for_no_change() {
    let mount = Mount::with(true, None);
    let root = mount.root();
    let readme = root.find("Readme.TXT").unwrap();
    assert_eq!(readme.write_at(0, b"x"), Err(FsError::ReadOnly));
    assert_eq!(readme.resize(0), Err(FsError::ReadOnly));
    assert_eq!(
        root.create("x", FileType::File, 0o644).err(),
        Some(FsError::ReadOnly)
    );
    assert_eq!(root.unlink("Readme.TXT"), Err(FsError::ReadOnly));
    assert_eq!(root.move_("Readme.TXT", &root, "x"), Err(FsError::ReadOnly));
    mount.fs.sync().unwrap();
    let changes = [
        OP_WRITE,
        OP_TRUNCATE,
        OP_CREATE,
        OP_REMOVE,
        OP_RENAME,
        OP_SYNC,
    ];
    assert!(changes.iter().all(|op| mount.asked(*op) == 0));
}

#[test]
fn a_sync_is_the_servers_to_do_and_a_dead_server_has_nothing_to_sync() {
    let mount = Mount::new();
    let readme = mount.root().find("Readme.TXT").unwrap();
    readme.write_at(0, b"x").unwrap();
    readme.sync_all().unwrap();
    readme.write_at(0, b"y").unwrap();
    mount.fs.sync().unwrap();
    assert_eq!(mount.asked(OP_SYNC), 2);
    let fs = mount.fs.clone();
    mount.unmount();
    assert_eq!(fs.sync(), Ok(()));
}

#[test]
fn free_space_is_asked_for_again_after_a_change_and_the_block_size_is_not() {
    let mount = Mount::new();
    let root = mount.root();
    assert_eq!(mount.fs.info().bfree, 894);
    root.create("one-more", FileType::File, 0o644).unwrap();
    assert_eq!(root.metadata().unwrap().blk_size, 1024);
    assert_eq!(mount.asked(OP_STATFS), 1);
    assert_eq!(mount.fs.info().bfree, 893);
    assert_eq!(mount.asked(OP_STATFS), 2);
}

#[test]
fn bytes_fetched_while_the_file_was_written_are_not_kept() {
    let mount = Mount::new();
    let readme = mount.root().find("Readme.TXT").unwrap();
    let token = read_token(&*readme).unwrap();
    let mut kept = false;
    assert!(if_unchanged(&*readme, token, || kept = true) && kept);
    // A write between the fetch and the keeping.
    let token = read_token(&*readme).unwrap();
    readme.write_at(0, b"x").unwrap();
    assert!(!if_unchanged(&*readme, token, || panic!("kept")));
    // A cut too.
    let token = read_token(&*readme).unwrap();
    readme.resize(10).unwrap();
    assert!(!if_unchanged(&*readme, token, || panic!("kept")));
    let token = read_token(&*readme).unwrap();
    assert!(if_unchanged(&*readme, token, || ()));
    // While a write is with the server there is nothing to keep.
    let writing = Changing::new(&readme.downcast_ref::<ServedINode>().unwrap().node);
    assert!(read_token(&*readme).is_none());
    drop(writing);
    assert!(read_token(&*readme).is_some());
}

#[test]
fn an_open_file_reads_what_was_written_from_its_pages() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let inode = mount.root().find("big.bin").unwrap();
    let file = File::new(inode.clone(), OpenFlags::RDWR, String::from("/mnt/big.bin"));
    let read = |at: usize, len: usize| {
        let mut buf = vec![0u8; len];
        let n = block_on(FileLike::read_at(&*file, at as u64, &mut buf)).unwrap();
        buf.truncate(n);
        buf
    };
    // The first window, from the server, once.
    assert_eq!(read(100, 5000), content(100, 5000));
    assert_eq!(read(0, 100), content(0, 100));
    assert_eq!(mount.asked(OP_READ), 1);
    // A write over pages that are kept changes them, and the server.
    assert_eq!(FileLike::write_at(&*file, 4000, &[9; 300]), Ok(300));
    assert_eq!(mount.on_server("big.bin").unwrap()[4000..4300], [9; 300]);
    let back = read(3990, 320);
    assert_eq!(back[..10], content(3990, 10)[..]);
    assert_eq!(back[10..310], [9; 300]);
    assert_eq!(back[310..], content(4300, 10)[..]);
    assert_eq!(mount.asked(OP_READ), 1);
    // A write over pages that are not kept: they come from the server
    // with it when they are read.
    assert_eq!(FileLike::write_at(&*file, 150_000, &[8; 10]), Ok(10));
    assert_eq!(read(150_000, 10), [8; 10]);
    // Past the end: the file is longer, zeros between, to every reader.
    assert_eq!(
        FileLike::write_at(&*file, BIG as u64 + 5000, b"tail"),
        Ok(4)
    );
    assert_eq!(inode.metadata().unwrap().size, BIG + 5004);
    let back = read(BIG - 10, 6000);
    assert_eq!(back.len(), 5014);
    assert_eq!(back[..10], content(BIG - 10, 10)[..]);
    assert!(back[10..5010].iter().all(|b| *b == 0));
    assert_eq!(&back[5010..], b"tail");
    // Cut: what was past the cut is gone from the pages too, and is zeros
    // when the file grows again.
    file.set_len(2000).unwrap();
    assert_eq!(read(1990, 100), content(1990, 10));
    file.set_len(6000).unwrap();
    let back = read(1990, 5000);
    assert_eq!(back.len(), 4010);
    assert!(back[10..].iter().all(|b| *b == 0));
}

#[test]
fn a_removed_file_that_is_open_keeps_its_pages_and_bytes() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let root = mount.root();
    let inode = root.find("Readme.TXT").unwrap();
    let file = File::new(
        inode.clone(),
        OpenFlags::RDWR,
        String::from("/mnt/Readme.TXT"),
    );
    let mut buf = [0u8; 100];
    assert_eq!(block_on(FileLike::read_at(&*file, 0, &mut buf)), Ok(100));
    let (kept, _) = crate::fs::file::shared_file_vmo_stats();
    root.unlink("Readme.TXT").unwrap();
    assert_eq!(crate::fs::file::shared_file_vmo_stats().0, kept);
    // The open file reads and writes what it had, past what was kept too.
    assert_eq!(block_on(FileLike::read_at(&*file, 0, &mut buf)), Ok(100));
    assert_eq!(buf[..], content(0, 100)[..]);
    assert_eq!(FileLike::write_at(&*file, 9000, b"end"), Ok(3));
    let mut tail = [0u8; 3];
    assert_eq!(block_on(FileLike::read_at(&*file, 9000, &mut tail)), Ok(3));
    assert_eq!(&tail, b"end");
}

/// A POSIX record: [`wire::RECORD_HEAD_POSIX`] bytes, then the name.
fn posix_record(name: &str, mode: u32, uid: u32, size: u64) -> Vec<u8> {
    let head = wire::RECORD_HEAD_POSIX;
    let rec_len = (head + name.len()).next_multiple_of(8);
    let mut r = vec![0u8; rec_len];
    r[0..2].copy_from_slice(&(rec_len as u16).to_ne_bytes());
    r[2..4].copy_from_slice(&(name.len() as u16).to_ne_bytes());
    r[4..8].copy_from_slice(&mode.to_ne_bytes());
    r[8..16].copy_from_slice(&size.to_ne_bytes());
    r[40..44].copy_from_slice(&uid.to_ne_bytes());
    r[44..48].copy_from_slice(&(uid + 1).to_ne_bytes());
    r[48..52].copy_from_slice(&1u32.to_ne_bytes());
    r[head..head + name.len()].copy_from_slice(name.as_bytes());
    r
}

/// A fake POSIX server: the top (mode 0o750, of user 7) holds the symbolic
/// link `lnk` of user 1000, to `target`. What it is asked to change is
/// written down in the tree, as a path `!` and what was asked.
fn serve_posix(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    let note = |tree: &mut Tree, what: String| tree.push((what, false, Vec::new()));
    match op {
        OP_STAT if names.is_empty() => (1, 0, posix_record("top", MODE_DIR | 0o750, 7, 0)),
        OP_LIST if names.is_empty() => {
            (1, LIST_END, posix_record("lnk", MODE_LINK | 0o777, 1000, 6))
        }
        OP_READ if names == "lnk" => {
            let bytes = &b"target"[a as usize..];
            let n = b.min(bytes.len());
            (n as i64, 0, bytes[..n].to_vec())
        }
        OP_CREATE => {
            note(tree, alloc::format!("!create {names} {a:o}"));
            let name = split_path(names).1;
            (1, 0, posix_record(name, a as u32, 0, 0))
        }
        OP_WRITE => {
            note(
                tree,
                alloc::format!(
                    "!write {names} {}",
                    core::str::from_utf8(&data[..b]).unwrap()
                ),
            );
            (b as i64, 0, Vec::new())
        }
        OP_SETATTR => {
            note(
                tree,
                alloc::format!("!setattr {names} {}:{} {b:o}", a >> 32, a & 0xffff_ffff),
            );
            (0, 0, Vec::new())
        }
        OP_SETTIME => {
            note(tree, alloc::format!("!settime {names} {a}"));
            (0, 0, Vec::new())
        }
        _ => (-38, 0, Vec::new()),
    }
}

/// A POSIX mount of [`serve_posix`].
fn posix_mount() -> Mount {
    let tree = Arc::new(std::sync::Mutex::new(Tree::new()));
    let asked = Arc::new([const { AtomicUsize::new(0) }; 16]);
    let (link, server) = server_with(&tree, &asked, None, serve_posix);
    let fs = ServedFs::with_flags(link, SERVE_POSIX);
    fs.mounted.store(true, Ordering::Release);
    Mount {
        fs,
        tree,
        asked,
        servers: vec![server],
    }
}

impl Mount {
    /// What the fake POSIX server was asked to change.
    fn notes(&self) -> Vec<String> {
        let tree = self.tree.lock().unwrap();
        tree.iter()
            .map(|(p, _, _)| p.clone())
            .filter(|p| p.starts_with('!'))
            .collect()
    }
}

#[test]
fn a_posix_mount_has_owners_permissions_and_symbolic_links() {
    let m = posix_mount();
    let root = m.root().metadata().unwrap();
    assert_eq!(
        (root.type_, root.mode, root.uid, root.gid),
        (FileType::Dir, 0o750, 7, 8)
    );
    // Asked once.
    m.root().metadata().unwrap();
    assert_eq!(m.asked(OP_STAT), 1);
    let link = m.root().find("lnk").unwrap();
    let meta = link.metadata().unwrap();
    assert_eq!(
        (meta.type_, meta.mode, meta.uid, meta.gid),
        (FileType::SymLink, 0o777, 1000, 1001)
    );
    let mut target = [0u8; 16];
    assert_eq!(link.read_at(0, &mut target).unwrap(), 6);
    assert_eq!(&target[..6], b"target");
}

#[test]
fn a_posix_mount_makes_the_kind_asked_for_with_its_permissions() {
    let m = posix_mount();
    // A link is all permissions, whatever the mask left.
    let made = m.root().create("new", FileType::SymLink, 0o755).unwrap();
    made.write_at(0, b"elsewhere").unwrap();
    assert_eq!(made.metadata().unwrap().type_, FileType::SymLink);
    assert_eq!(made.metadata().unwrap().size, 9);
    m.root().create("fifo", FileType::NamedPipe, 0o640).unwrap();
    assert_eq!(
        m.root().create("dev", FileType::CharDevice, 0o600).err(),
        Some(FsError::NotSupported)
    );
    assert_eq!(
        m.notes(),
        [
            "!create new 120777",
            "!write new elsewhere",
            "!create fifo 10640"
        ]
    );
}

#[test]
fn a_posix_mount_keeps_the_owner_and_the_mode_it_is_given_and_asks_once() {
    let m = posix_mount();
    let link = m.root().find("lnk").unwrap();
    let mut meta = link.metadata().unwrap();
    // Nothing changed: nothing asked.
    link.set_metadata(&meta).unwrap();
    assert!(m.notes().is_empty());
    // A link's owner changes; its permissions stay all of them.
    meta.uid = 0;
    meta.mode = 0o700;
    link.set_metadata(&meta).unwrap();
    assert_eq!(m.notes(), ["!setattr lnk 0:1001 777"]);
    let now = link.metadata().unwrap();
    assert_eq!(
        (now.uid, now.mode, now.type_),
        (0, 0o777, FileType::SymLink)
    );
    // A file's permissions change.
    let file = m.root().create("plain", FileType::File, 0o644).unwrap();
    let mut meta = file.metadata().unwrap();
    meta.mode = 0o600;
    file.set_metadata(&meta).unwrap();
    assert_eq!(m.notes().last().unwrap(), "!setattr plain 0:1 600");
    assert_eq!(file.metadata().unwrap().mode, 0o600);
    // A directory's time is the server's too.
    let mut top = m.root().metadata().unwrap();
    top.mtime.sec = 1234;
    m.root().set_metadata(&top).unwrap();
    assert_eq!(m.notes().last().unwrap(), "!settime  1234");
}

#[test]
fn a_mount_that_is_not_posix_is_files_and_directories_of_roots() {
    let m = Mount::new();
    let file = m.root().find("readme.txt").unwrap().metadata().unwrap();
    assert_eq!(
        (file.type_, file.mode, file.uid, file.nlinks),
        (FileType::File, 0o644, 0, 1)
    );
    let dir = m.root().find("docs").unwrap().metadata().unwrap();
    assert_eq!((dir.type_, dir.mode, dir.nlinks), (FileType::Dir, 0o755, 2));
    // Nothing is asked of the top.
    m.root().metadata().unwrap();
    assert_eq!(m.asked(OP_STAT), 0);
}

/// The open file whose lock [`serve_watching`] looks at while it answers,
/// and how many of its answers found it held.
static WATCHED: std::sync::Mutex<Option<Arc<crate::fs::File>>> = std::sync::Mutex::new(None);
static ANSWERED_UNDER_THE_LOCK: AtomicUsize = AtomicUsize::new(0);

/// [`serve`], noting each answer given while the watched file's lock is
/// held: a request asked with it held.
fn serve_watching(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    if let Some(file) = WATCHED.lock().unwrap().as_ref() {
        if !file.lock_is_free() {
            ANSWERED_UNDER_THE_LOCK.fetch_add(1, Ordering::SeqCst);
        }
    }
    serve(tree, op, names, a, b, data)
}

impl Mount {
    /// A mount of the usual tree whose server answers with `answers`.
    fn answering(answers: Answers) -> Self {
        let tree = Arc::new(std::sync::Mutex::new(tree()));
        let asked = Arc::new([const { AtomicUsize::new(0) }; 16]);
        let (link, server) = server_with(&tree, &asked, None, answers);
        let fs = ServedFs::new(link, true, false);
        fs.mounted.store(true, Ordering::Release);
        Mount {
            fs,
            tree,
            asked,
            servers: vec![server],
        }
    }
}

/// The server is asked with the open file's lock let go. In the kernel the
/// wait for its answer gives the CPU to other tasks, and one of them that
/// wrote to the same open file spun on that lock under the wait that held
/// it: `make -j4`, whose jobs all write to one `t.out`, stopped the machine.
#[test]
fn the_server_is_asked_with_the_open_files_lock_let_go() {
    use crate::fs::{File, FileLike, OpenFlags};
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::answering(serve_watching);
    let root = mount.root();
    let watch = |file: &Arc<File>| *WATCHED.lock().unwrap() = Some(file.clone());

    let out = File::new(
        root.find("big.bin").unwrap(),
        OpenFlags::RDWR,
        String::from("/mnt/big.bin"),
    );
    watch(&out);
    assert_eq!(FileLike::write(&*out, b"one"), Ok(3));
    assert_eq!(FileLike::write_at(&*out, 10, b"two"), Ok(3));
    out.set_len(50).unwrap();
    assert_eq!(
        &mount.on_server("big.bin").unwrap()[..13],
        b"one\x03\x04\x05\x06\x07\x08\x09two"
    );
    assert_eq!(mount.on_server("big.bin").unwrap().len(), 50);
    // The offset is the file's still: the next write goes on from the last.
    assert_eq!(FileLike::write(&*out, b"three"), Ok(5));
    assert_eq!(&mount.on_server("big.bin").unwrap()[3..8], b"three");
    out.sync_data().unwrap();
    out.sync_all().unwrap();

    let docs = File::new(
        root.find("docs").unwrap(),
        OpenFlags::RDONLY,
        String::from("/mnt/docs"),
    );
    watch(&docs);
    let mut names = Vec::new();
    while let Ok((_, name)) = docs.read_entry_with_metadata() {
        names.push(name);
    }
    assert_eq!(names.len(), 302);
    mount.fs.dirs.lock().listed.clear();
    assert!(docs.lookup_follow("file-007", 1).is_ok());
    *WATCHED.lock().unwrap() = None;

    assert!(mount.asked(OP_WRITE) >= 3 && mount.asked(OP_LIST) >= 2);
    assert!(mount.asked(OP_SYNC) >= 1);
    assert_eq!(ANSWERED_UNDER_THE_LOCK.load(Ordering::SeqCst), 0);
}

/// Two writers of one open file, each `write(2)` with its turn as the
/// syscall takes it: every byte lands, none over another's.
#[test]
fn two_writers_of_one_served_file_take_turns_and_lose_nothing() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let file = File::new(
        mount.root().find("full.bin").unwrap(),
        OpenFlags::WRONLY,
        String::from("/mnt/full.bin"),
    );
    let writers: Vec<_> = [b'a', b'b']
        .iter()
        .map(|&byte| {
            let file = file.clone();
            thread::spawn(move || {
                for _ in 0..200 {
                    block_on(async {
                        let _turn = file.served_write_turn().await;
                        assert!(_turn.is_some());
                        assert_eq!(FileLike::write(&*file, &[byte; 7]), Ok(7));
                    });
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let bytes = mount.on_server("full.bin").unwrap();
    assert_eq!(bytes.len(), 2 * 200 * 7);
    assert_eq!(bytes.iter().filter(|b| **b == b'a').count(), 200 * 7);
    for record in bytes.chunks(7) {
        assert!(record.iter().all(|b| *b == record[0]));
    }
}

/// The temporary file of SQLite, `tmpfile(3)` and the like: made, removed
/// at once, and used open. Its bytes are under a name no listing shows, and
/// the server removes it once the last who has it let go.
#[test]
fn a_file_removed_while_open_is_hidden_and_removed_after_its_last_close() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let root = mount.root();
    let tmp = File::new(
        root.create("etilqs_1", FileType::File, 0o600).unwrap(),
        OpenFlags::RDWR,
        String::from("/mnt/etilqs_1"),
    );
    let removes = mount.asked(OP_REMOVE);
    root.unlink("etilqs_1").unwrap();
    assert_eq!(mount.asked(OP_REMOVE), removes);
    let hidden: Vec<String> = mount
        .tree
        .lock()
        .unwrap()
        .iter()
        .map(|(p, _, _)| p.clone())
        .filter(|p| p.starts_with(HIDDEN))
        .collect();
    assert_eq!(hidden.len(), 1);
    assert_eq!(tmp.inode().metadata().unwrap().nlinks, 0);
    assert_eq!(FileLike::write_at(&*tmp, 0, &[7; 5000]), Ok(5000));
    let mut back = [0u8; 5000];
    assert_eq!(block_on(FileLike::read_at(&*tmp, 0, &mut back)), Ok(5000));
    assert!(back.iter().all(|b| *b == 7));
    assert_eq!(mount.on_server(&hidden[0]).unwrap().len(), 5000);
    // No listing has it, this mount's or the next one's.
    mount.fs.dirs.lock().listed.clear();
    assert!(Mount::names_from(&root, 2)
        .iter()
        .all(|n| !n.starts_with(HIDDEN)));
    // The last close; the next change to a directory removes it.
    drop(tmp);
    assert!(mount.on_server(&hidden[0]).is_some());
    root.create("other", FileType::File, 0o600).unwrap();
    assert_eq!(mount.on_server(&hidden[0]), None);
    assert_eq!(mount.asked(OP_REMOVE), removes + 1);
}

/// A hidden file an earlier mount left (it went down with the file still
/// open) is removed by this one when it lists the directory.
#[test]
fn a_hidden_file_an_earlier_mount_left_is_removed() {
    let mount = Mount::new();
    let stale = alloc::format!("{HIDDEN}12345-7");
    mount
        .tree
        .lock()
        .unwrap()
        .push((stale.clone(), false, content(0, 10)));
    let root = mount.root();
    assert!(Mount::names_from(&root, 2).iter().all(|n| *n != stale));
    root.create("other", FileType::File, 0o600).unwrap();
    assert_eq!(mount.on_server(&stale), None);
}

/// How many syncs the server did for a `fsync` of `inode`.
fn syncs_for(mount: &Mount, inode: &Arc<dyn INode>) -> usize {
    let before = mount.asked(OP_SYNC);
    inode.sync_all().unwrap();
    mount.asked(OP_SYNC) - before
}

/// Whether everything the server was told of `inode` is on the device.
fn synced(mount: &Mount, inode: &Arc<dyn INode>) -> bool {
    let served = inode.as_any_ref().downcast_ref::<ServedINode>().unwrap();
    mount.fs.is_synced(&served.node)
}

#[test]
fn a_file_not_changed_since_the_last_sync_asks_for_none() {
    let mount = Mount::new();
    let readme = mount.root().find("Readme.TXT").unwrap();
    assert_eq!(syncs_for(&mount, &readme), 0);
    mount.fs.sync().unwrap();
    assert_eq!(mount.asked(OP_SYNC), 0);
    readme.write_at(0, b"x").unwrap();
    assert_eq!(syncs_for(&mount, &readme), 1);
    assert_eq!(syncs_for(&mount, &readme), 0);
    readme.sync_data().unwrap();
    mount.fs.sync().unwrap();
    assert_eq!(mount.asked(OP_SYNC), 1);
    // A read is no change.
    let mut buf = [0u8; 4];
    readme.read_at(0, &mut buf).unwrap();
    assert_eq!(syncs_for(&mount, &readme), 0);
}

#[test]
fn another_file_being_written_does_not_make_this_ones_fsync_a_sync() {
    let mount = Mount::new();
    let root = mount.root();
    let readme = root.find("Readme.TXT").unwrap();
    let big = root.find("big.bin").unwrap();
    readme.write_at(0, b"x").unwrap();
    big.write_at(0, b"y").unwrap();
    // One sync has both.
    assert_eq!(syncs_for(&mount, &readme), 1);
    assert_eq!(syncs_for(&mount, &big), 0);
    big.write_at(1, b"y").unwrap();
    assert_eq!(syncs_for(&mount, &readme), 0);
    assert_eq!(syncs_for(&mount, &big), 1);
}

#[test]
fn every_change_makes_what_it_changed_sync_again_and_nothing_else() {
    let mount = Mount::new();
    let root = mount.root();
    let docs = root.find("docs").unwrap();
    let readme = root.find("Readme.TXT").unwrap();
    let big = root.find("big.bin").unwrap();
    let all = || [&root, &docs, &readme, &big].map(|i| synced(&mount, i));
    let sync = || {
        mount.fs.sync().unwrap();
        assert_eq!(all(), [true; 4]);
    };
    assert_eq!(all(), [true; 4]);

    readme.resize(3).unwrap();
    assert_eq!(all(), [true, true, false, true]);
    sync();

    let mut meta = readme.metadata().unwrap();
    meta.mtime.sec += 100;
    readme.set_metadata(&meta).unwrap();
    assert_eq!(all(), [true, true, false, true]);
    sync();

    let made = docs.create("made", FileType::File, 0o644).unwrap();
    assert_eq!(all(), [true, false, true, true]);
    assert!(!synced(&mount, &made));
    sync();
    assert!(synced(&mount, &made));

    docs.unlink("made").unwrap();
    assert_eq!(all(), [true, false, true, true]);
    sync();

    root.move_("Readme.TXT", &docs, "moved").unwrap();
    assert_eq!(all(), [false, false, false, true]);
    sync();
    assert_eq!(mount.asked(OP_SYNC), 5);
}

#[test]
fn a_file_a_new_node_stands_for_is_synced_again() {
    let mount = Mount::new();
    let root = mount.root();
    let docs = root.find("docs").unwrap();
    let file = docs.find("file-007").unwrap();
    file.write_at(0, b"x").unwrap();
    // What was listed is forgotten: the next look makes another node of
    // the same file, which has the write too.
    mount.fs.dirs.lock().listed.clear();
    let again = docs.find("file-007").unwrap();
    assert_eq!(syncs_for(&mount, &again), 1);
    // A node made when nothing was waiting is synced already.
    mount.fs.dirs.lock().listed.clear();
    let third = docs.find("file-007").unwrap();
    assert_eq!(syncs_for(&mount, &third), 0);
    // A change through a node that is gone may be any node's.
    mount.fs.dirs.lock().listed.clear();
    root.find("docs").unwrap();
    let served = file.as_any_ref().downcast_ref::<ServedINode>().unwrap();
    served.node.gone.store(true, Ordering::Release);
    mount.fs.dirtied(&served.node);
    assert_eq!(syncs_for(&mount, &third), 1);
}

/// Every request answered as [`serve`] does, but a sync, which fails.
fn serve_failing_sync(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    match op {
        OP_SYNC => (-5, 0, Vec::new()),
        _ => serve(tree, op, names, a, b, data),
    }
}

#[test]
fn a_sync_that_failed_is_asked_for_again() {
    let mount = Mount::answering(serve_failing_sync);
    let readme = mount.root().find("Readme.TXT").unwrap();
    readme.write_at(0, b"x").unwrap();
    assert!(readme.sync_all().is_err());
    assert!(readme.sync_all().is_err());
    assert!(mount.fs.sync().is_err());
    assert_eq!(mount.asked(OP_SYNC), 3);
}

/// A cut and a write with the server at the same time, answered in another
/// order than the server did them: the cut first, then the write, but the
/// cut's answer last. The size the kernel keeps is the server's all the
/// same, and not the 0 the cut's answer said last.
#[test]
fn a_cut_answered_after_a_write_done_later_leaves_the_servers_size() {
    let tree = Arc::new(std::sync::Mutex::new(tree()));
    let asked = Arc::new([const { AtomicUsize::new(0) }; 16]);
    let (link, server) = server_deferring(&tree, &asked, None, serve, Some(OP_TRUNCATE));
    let fs = ServedFs::new(link, true, false);
    fs.mounted.store(true, Ordering::Release);
    let mount = Mount {
        fs,
        tree,
        asked,
        servers: vec![server],
    };
    let inode = mount.root().find("big.bin").unwrap();
    let cutter = {
        let inode = inode.clone();
        thread::spawn(move || inode.resize(0))
    };
    while !mount.on_server("big.bin").unwrap().is_empty() {
        thread::yield_now();
    }
    assert_eq!(inode.write_at(0, b"after"), Ok(5));
    cutter.join().unwrap().unwrap();
    assert_eq!(mount.on_server("big.bin").unwrap(), b"after");
    assert_eq!(inode.metadata().unwrap().size, 5);
    // Writes alone, the usual case, ask the server for no size.
    let lists = mount.asked(OP_LIST);
    assert_eq!(inode.write_at(5, b"more"), Ok(4));
    assert_eq!(inode.metadata().unwrap().size, 9);
    assert_eq!(mount.asked(OP_LIST), lists);
}

/// Two open files of one served log, each `O_APPEND`, each `write(2)` with
/// its turns as the syscall takes them: the size each reads is the one the
/// other's last write left, so no record lands over another.
#[test]
fn two_open_files_appending_to_one_served_log_lose_nothing() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let log = mount.root().find("full.bin").unwrap();
    let writers: Vec<_> = [b'a', b'b']
        .iter()
        .map(|&byte| {
            let file = File::new(
                log.clone(),
                OpenFlags::WRONLY | OpenFlags::APPEND,
                String::from("/mnt/full.bin"),
            );
            thread::spawn(move || {
                for _ in 0..100 {
                    block_on(async {
                        let _turn = file.served_write_turn().await;
                        assert_eq!(FileLike::write(&*file, &[byte; 7]), Ok(7));
                    });
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let bytes = mount.on_server("full.bin").unwrap();
    assert_eq!(bytes.len(), 2 * 100 * 7);
    assert_eq!(bytes.iter().filter(|b| **b == b'a').count(), 100 * 7);
    for record in bytes.chunks(7) {
        assert!(record.iter().all(|b| *b == record[0]));
    }
}

/// A listing made while a directory is being changed is not kept, and is
/// made again each time: its entries are still the nodes the kernel knows,
/// one number and one size for each file, and a file renamed into a
/// directory whose listing is not kept is still the file that is open.
#[test]
fn a_listing_that_is_not_kept_gives_the_nodes_that_are_known() {
    let mount = Mount::new();
    let root = mount.root();
    let changing = mount.fs.changing_dirs();
    let one = root.find("Readme.TXT").unwrap();
    let two = root.find("Readme.TXT").unwrap();
    assert!(mount.fs.dirs.lock().listed.is_empty());
    assert_eq!(one.metadata().unwrap().inode, two.metadata().unwrap().inode);
    assert_eq!(one.write_at(10_000, b"grown"), Ok(5));
    assert_eq!(two.metadata().unwrap().size, 10_005);
    // Renamed into a directory whose listing is not kept: the same file.
    let docs = root.find("docs").unwrap();
    root.move_("Readme.TXT", &docs, "moved").unwrap();
    let moved = docs.find("moved").unwrap();
    assert_eq!(
        moved.metadata().unwrap().inode,
        one.metadata().unwrap().inode
    );
    let mut buf = [0u8; 5];
    assert_eq!(one.read_at(10_000, &mut buf), Ok(5));
    assert_eq!(&buf, b"grown");
    drop(changing);
}

/// The names of the server's hidden files.
fn hidden_on(mount: &Mount) -> Vec<String> {
    mount
        .tree
        .lock()
        .unwrap()
        .iter()
        .map(|(p, _, _)| p.clone())
        .filter(|p| split_path(p).1.starts_with(HIDDEN))
        .collect()
}

/// A mapping of `name` made through an open file that is then closed, as
/// `ld.so` maps a library: no page of it touched yet.
fn mapped_and_closed(root: &Arc<dyn INode>, name: &str) -> Arc<VmObject> {
    use crate::fs::{File, FileLike, OpenFlags};
    let file = File::new(
        root.find(name).unwrap(),
        OpenFlags::RDONLY,
        alloc::format!("/mnt/{name}"),
    );
    let vmo = FileLike::get_vmo(&*file, 0, 3 * 4096).unwrap();
    drop(file);
    vmo
}

/// A library mapped and closed, then removed: its pages are its bytes for
/// as long as it is mapped, under a hidden name, which the server removes
/// once the mapping is gone.
#[test]
fn a_removed_file_that_is_mapped_keeps_its_bytes_until_the_mapping_goes() {
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let root = mount.root();
    let vmo = mapped_and_closed(&root, "Readme.TXT");
    root.unlink("Readme.TXT").unwrap();
    assert!(root.find("Readme.TXT").is_err());
    let hidden = hidden_on(&mount);
    assert_eq!(hidden.len(), 1);
    let mut page = vec![0u8; 4096];
    vmo.read(4096, &mut page).unwrap();
    assert_eq!(page, content(4096, 4096));
    drop(vmo);
    root.create("other", FileType::File, 0o600).unwrap();
    assert!(hidden_on(&mount).is_empty());
}

/// A library mapped and closed, and a new version renamed over it, as a
/// package upgrade does: the mapping reads the old bytes, the name the new.
#[test]
fn a_file_renamed_over_one_that_is_mapped_leaves_the_mapping_its_bytes() {
    use crate::fs::{File, FileLike, OpenFlags};
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let root = mount.root();
    let vmo = mapped_and_closed(&root, "Readme.TXT");
    let new = root.create("Readme.new", FileType::File, 0o644).unwrap();
    assert_eq!(new.write_at(0, b"new version"), Ok(11));
    root.move_("Readme.new", &root, "Readme.TXT").unwrap();
    assert_eq!(mount.on_server("Readme.TXT").unwrap(), b"new version");
    let mut page = vec![0u8; 4096];
    vmo.read(8192, &mut page).unwrap();
    assert_eq!(page[..10_000 - 8192], content(8192, 10_000 - 8192)[..]);
    // An open file of the old one reads it too, while the name is the new.
    let file = File::new(
        root.find("Readme.TXT").unwrap(),
        OpenFlags::RDONLY,
        String::from("/mnt/Readme.TXT"),
    );
    let mut buf = [0u8; 11];
    assert_eq!(
        async_std::task::block_on(FileLike::read_at(&*file, 0, &mut buf)),
        Ok(11)
    );
    assert_eq!(&buf, b"new version");
    drop(file);
    assert_eq!(hidden_on(&mount).len(), 1);
    drop(vmo);
    root.create("other", FileType::File, 0o600).unwrap();
    assert!(hidden_on(&mount).is_empty());
}

/// Removed while open, then closed while still mapped: the hidden name
/// stays for the mapping, and goes with it.
#[test]
fn a_hidden_file_stays_for_a_mapping_after_its_last_close() {
    use crate::fs::{File, FileLike, OpenFlags};
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let root = mount.root();
    let file = File::new(
        root.find("big.bin").unwrap(),
        OpenFlags::RDONLY,
        String::from("/mnt/big.bin"),
    );
    let vmo = FileLike::get_vmo(&*file, 0, 40 * 4096).unwrap();
    root.unlink("big.bin").unwrap();
    drop(file);
    root.create("other", FileType::File, 0o600).unwrap();
    assert_eq!(hidden_on(&mount).len(), 1);
    let mut page = vec![0u8; 4096];
    vmo.read(30 * 4096, &mut page).unwrap();
    assert_eq!(page, content(30 * 4096, 4096));
    drop(vmo);
    root.create("other2", FileType::File, 0o600).unwrap();
    assert!(hidden_on(&mount).is_empty());
}

/// An open of a file found before its removal that comes while the file is
/// being removed outright waits for the removal, and is of a removed file.
#[test]
fn an_open_that_comes_while_the_file_is_removed_is_of_a_removed_file() {
    use crate::fs::{File, OpenFlags};
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let root = mount.root();
    let inode = root.find("Readme.TXT").unwrap();
    let node = inode.downcast_ref::<ServedINode>().unwrap().node.clone();
    let claim = holds::claim(&mount.fs, &node);
    assert!(matches!(claim, holds::Claim::Free(_)));
    let opener = thread::spawn(move || {
        let file = File::new(inode, OpenFlags::RDONLY, String::from("/mnt/Readme.TXT"));
        removed(&*file.inode())
    });
    thread::sleep(std::time::Duration::from_millis(20));
    assert!(!opener.is_finished());
    node.gone.store(true, Ordering::SeqCst);
    drop(claim);
    assert!(opener.join().unwrap());
}

#[test]
fn the_limits_are_the_ones_the_header_promises() {
    // A mount whose server died waits for the next as long as a served
    // disk does, longer than the longest pause init puts between two
    // starts of a service that keeps dying (8 s); the helper is asked for
    // one after a watcher would have started one, and no more often than
    // this.
    assert_eq!(SERVER_GRACE_MS, 10_000);
    assert_eq!(ADOPT_AFTER_MS, 5_000);
    assert_eq!(ADOPT_EVERY_MS, 30_000);
    // The most entries of one directory the kernel takes, and the fewest
    // nodes it sweeps at.
    assert_eq!(MAX_ENTRIES, 1 << 20);
    assert_eq!(NODES_SWEEP_MIN, 64);
    // What is said of a filesystem that has not been asked.
    assert_eq!(UNASKED.bsize, 4096);
    assert_eq!(UNASKED.namemax, 255);
    let mount = Mount::new();
    assert_eq!(mount.fs.grace_ms.load(Ordering::Relaxed), SERVER_GRACE_MS);
    assert_eq!(
        mount.fs.adopt_after_ms.load(Ordering::Relaxed),
        ADOPT_AFTER_MS
    );
}

/// An entry as a server lists it: a file of `size` bytes, or a directory.
fn entry_named(name: &str, is_dir: bool, size: u64) -> Entry {
    Entry {
        name: String::from(name),
        is_dir,
        size,
        mtime: 1,
        atime: 2,
        ctime: 3,
        mode: if is_dir { MODE_DIR | 0o755 } else { 0o100644 },
        uid: 0,
        gid: 0,
        nlink: 1,
        rdev: 0,
    }
}

#[test]
fn a_place_a_removed_entry_leaves_stays_unless_it_was_the_last() {
    let mount = Mount::new();
    let slot = |n: &str| Slot {
        name: String::from(n),
        node: mount.fs.root.clone(),
    };
    let mut listing: Listing = (0..4)
        .map(|i| Some(slot(&alloc::format!("f{i}"))))
        .collect();
    // One in the middle: its place stays, empty, so that a directory being
    // read while it is emptied goes on from where it was.
    assert_eq!(
        take_slot(&mut listing, 1).map(|s| s.name),
        Some(String::from("f1"))
    );
    assert_eq!(listing.len(), 4);
    assert!(listing[1].is_none());
    // The last ones: every empty place at the end goes with them, so a
    // directory is never longer than the most entries it had.
    take_slot(&mut listing, 3);
    take_slot(&mut listing, 2);
    assert_eq!(listing.len(), 1);
    // What is made takes the first empty place, or the end.
    listing.push(None);
    put_slot(&mut listing, slot("new"));
    assert_eq!(
        listing[1].as_ref().map(|s| s.name.clone()),
        Some(String::from("new"))
    );
    put_slot(&mut listing, slot("last"));
    assert_eq!(listing.len(), 3);
}

#[test]
fn the_nodes_known_by_their_paths_are_swept_once_they_double() {
    let mount = Mount::new();
    let mut nodes = Nodes {
        by_path: BTreeMap::new(),
        sweep_at: NODES_SWEEP_MIN,
    };
    let live: Vec<Arc<Node>> = (0..NODES_SWEEP_MIN)
        .map(|i| {
            let path = alloc::format!("f{i}");
            let node = mount
                .fs
                .new_node(path.clone(), &entry_named(&path, false, 0));
            ServedFs::put_node(&mut nodes, path, &node);
            node
        })
        .collect();
    // The sweep is at the last of them, and keeps every node that is still
    // somebody's.
    assert_eq!(nodes.by_path.len(), NODES_SWEEP_MIN);
    assert_eq!(
        nodes.sweep_at,
        NODES_SWEEP_MIN * 2,
        "the next sweep is at twice what is known now"
    );
    // The ones nobody has any more go at the next sweep.
    drop(live);
    for i in 0..NODES_SWEEP_MIN {
        let path = alloc::format!("g{i}");
        let node = mount
            .fs
            .new_node(path.clone(), &entry_named(&path, false, 0));
        ServedFs::put_node(&mut nodes, path, &node);
    }
    assert!(
        nodes.by_path.len() < NODES_SWEEP_MIN,
        "what is known is what is still somebody's"
    );
}

#[test]
fn a_node_known_by_a_path_it_no_longer_has_is_not_that_paths_file() {
    let mount = Mount::new();
    let root = mount.root();
    let readme = root.find("Readme.TXT").unwrap();
    let ino = readme.metadata().unwrap().inode;
    // Renamed: it is known by its new path, and its old one is free for
    // another file, which is a file of its own.
    root.move_("Readme.TXT", &root, "renamed.txt").unwrap();
    let made = root.create("Readme.TXT", FileType::File, 0o644).unwrap();
    assert_ne!(
        made.metadata().unwrap().inode,
        ino,
        "the renamed file is not the one made where it was"
    );
}

#[test]
fn a_directory_has_no_size_and_a_node_just_known_is_one_a_sync_has_yet_to_have() {
    let mount = Mount::new();
    let dir = mount
        .fs
        .new_node(String::from("docs"), &entry_named("docs", true, 4096));
    assert_eq!(
        dir.size.load(Ordering::Relaxed),
        0,
        "a directory's size is not the server's to say"
    );
    // Whatever was changed before a node was known as this node, by
    // whichever node that was, is older than it: a sync has yet to have it.
    mount
        .root()
        .find("Readme.TXT")
        .unwrap()
        .write_at(0, b"x")
        .unwrap();
    let stamp = mount.fs.stamp.load(Ordering::SeqCst);
    assert!(stamp > 0);
    let node = mount
        .fs
        .new_node(String::from("later"), &entry_named("later", false, 1));
    assert_eq!(node.dirtied.load(Ordering::SeqCst), stamp);
    assert!(!mount.fs.is_synced(&node));
}

#[test]
fn a_cut_that_may_have_been_made_has_the_size_asked_of_the_server() {
    let mount = Mount::new();
    let node = mount
        .fs
        .new_node(String::from("one"), &entry_named("one", false, 10));
    // A cut that failed may have been made, or not: the size is the
    // server's to say.
    {
        let _cut = Changing::sizing(&node, true);
        assert!(
            node.end_sizing(true, true, |_| {}),
            "a cut that failed leaves the size unsure"
        );
        // That ask is a change to the size of its own, and the last of
        // them leaves nothing to ask.
        assert!(!node.end_sizing(true, false, |_| {}));
    }
    // A cut that has been answered is not one still with the server: two
    // writes after it leave the size no doubt.
    let _a = Changing::sizing(&node, false);
    let _b = Changing::sizing(&node, false);
    assert!(!node.end_sizing(false, false, |_| {}));
    assert!(
        !node.end_sizing(false, false, |_| {}),
        "no cut is with the server: the size is what the writes made of it"
    );
}

/// [`serve`], of a server that says it read or wrote more than it did.
fn says_more_than_it_gave(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    let (n, next, bytes) = serve(tree, op, names, a, b, data);
    match op {
        // Half the bytes, said to be a thousand more than were asked for.
        OP_READ => (n + 1000, next, bytes[..bytes.len() / 2].to_vec()),
        OP_WRITE => (n + 1000, next, bytes),
        _ => (n, next, bytes),
    }
}

#[test]
fn what_a_server_says_it_read_or_wrote_is_cut_to_what_it_gave() {
    let mount = Mount::answering(says_more_than_it_gave);
    let readme = mount.root().find("Readme.TXT").unwrap();
    // Half the bytes each round, and said to be a thousand more than were
    // asked for: what is read is what came, and the last round that came
    // empty ends it.
    let mut buf = [0u8; 16];
    assert_eq!(
        readme.read_at(0, &mut buf),
        Ok(15),
        "no more than the server put there"
    );
    assert_eq!(&buf[..15], &content(0, 15)[..]);
    assert_eq!(
        readme.write_at(0, b"four"),
        Ok(4),
        "no more than it was given"
    );
}

/// [`serve`], of a server whose listing of `docs` never gets anywhere: a
/// hundred entries and the same place to go on from.
fn never_gets_anywhere(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    let (n, next, bytes) = serve(tree, op, names, a, b, data);
    match op {
        OP_LIST if names == "docs" => (n, a, bytes),
        _ => (n, next, bytes),
    }
}

#[test]
fn a_listing_that_never_gets_anywhere_is_asked_for_once() {
    let mount = Mount::answering(never_gets_anywhere);
    let docs = mount.root().find("docs").unwrap();
    let before = mount.asked(OP_LIST);
    assert_eq!(docs.find("file-000").err(), Some(FsError::DeviceError));
    assert_eq!(
        mount.asked(OP_LIST) - before,
        1,
        "an answer that goes nowhere would be asked for again for ever"
    );
}

#[test]
fn the_numbers_are_ones_a_program_can_live_with() {
    let mount = Mount::answering(mad_numbers);
    let info = mount.fs.info();
    assert_eq!(info.bsize, 512, "a block size its readers can live with");
    assert_eq!(info.frsize, 512);
    assert_eq!(info.bfree, 10, "no more free blocks than there are blocks");
    assert_eq!(info.bavail, 10);
    assert_eq!(info.namemax, 1, "a name is at least one byte long");
}

/// [`serve`], of a server whose numbers are not ones a program could use.
fn mad_numbers(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    if op == OP_STATFS {
        let numbers = [8u64, 10, 99, 0, 0x4d44];
        return (0, 0, numbers.iter().flat_map(|n| n.to_ne_bytes()).collect());
    }
    serve(tree, op, names, a, b, data)
}

#[test]
fn the_free_space_is_asked_for_once_after_a_change_and_not_again() {
    let mount = Mount::new();
    mount.fs.info();
    let asked = mount.asked(OP_STATFS);
    mount
        .root()
        .find("Readme.TXT")
        .unwrap()
        .write_at(0, b"x")
        .unwrap();
    mount.fs.info();
    assert_eq!(
        mount.asked(OP_STATFS),
        asked + 1,
        "something was written: the free space is another number"
    );
    mount.fs.info();
    assert_eq!(
        mount.asked(OP_STATFS),
        asked + 1,
        "and nothing since: the numbers are the ones it has"
    );
}

#[test]
fn a_read_is_no_change_for_a_sync_to_make() {
    let mount = Mount::new();
    let readme = mount.root().find("Readme.TXT").unwrap();
    readme.write_at(0, b"x").unwrap();
    mount.fs.sync().unwrap();
    let synced = mount.asked(OP_SYNC);
    let mut buf = [0u8; 4];
    readme.read_at(0, &mut buf).unwrap();
    readme.metadata().unwrap();
    mount.root().find("docs").unwrap().get_entry(2).unwrap();
    mount.fs.sync().unwrap();
    assert_eq!(
        mount.asked(OP_SYNC),
        synced,
        "nothing was changed since the last sync"
    );
}

#[test]
fn the_blocks_a_file_takes_count_the_part_of_a_unit_at_its_end() {
    let mount = Mount::new();
    let meta = mount.root().find("Readme.TXT").unwrap().metadata().unwrap();
    assert_eq!(meta.size, 10_000);
    assert_eq!(
        meta.blocks, 20,
        "units of 512 bytes, whatever the block size, and the last part is one"
    );
    assert_eq!(meta.blk_size, 1024, "which is the server's");
}

#[test]
fn a_name_a_directory_cannot_have_is_refused_before_the_server() {
    let mount = Mount::new();
    let root = mount.root();
    let asked = mount.asked(OP_CREATE);
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert_eq!(
            root.create(bad, FileType::File, 0o644).err(),
            Some(FsError::InvalidParam),
            "{bad}"
        );
    }
    assert_eq!(mount.asked(OP_CREATE), asked, "the server was not asked");
}

#[test]
fn only_the_server_of_that_turn_is_told_to_go() {
    let mut mount = Mount::new();
    let root = mount.root();
    assert_eq!(mount.fs.server.lock().turns, 1);
    mount.kill_server();
    assert!(mount.next_server());
    assert_eq!(
        mount.fs.server.lock().turns,
        2,
        "one more server, one more turn"
    );
    // The dead server's turn is not the one serving now.
    mount.fs.server_left(1);
    assert!(
        root.find("Readme.TXT").is_ok(),
        "the server of the moment was not told to go"
    );
    mount.fs.server_left(2);
    assert!(mount.fs.link().is_dead(), "and that one was");
}

/// [`serve`], of a server that makes every name in lower case, as one on a
/// volume that folds case may.
fn creates_in_lower_case(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    let lower = names.to_ascii_lowercase();
    let names = if op == OP_CREATE { &lower } else { names };
    serve(tree, op, names, a, b, data)
}

impl Mount {
    /// Another server of the same tree, answering with `answers`, takes the
    /// mount over: whether it was let.
    fn next_server_answering(&mut self, answers: Answers) -> bool {
        let (link, server) = server_with(&self.tree, &self.asked, None, answers);
        let taken = self.fs.take_over(link.clone()).is_some();
        if !taken {
            link.close();
        }
        self.servers.push(server);
        taken
    }

    /// A mount answering with `answers`, whose first server goes on its
    /// first request `op`, having done it first.
    fn dying_on_answering(op: u32, answers: Answers) -> Self {
        let tree = Arc::new(std::sync::Mutex::new(tree()));
        let asked = Arc::new([const { AtomicUsize::new(0) }; 16]);
        let dies_on = Some(DiesOn {
            op,
            done_first: true,
            hangs: false,
        });
        let (link, server) = server_with(&tree, &asked, dies_on, answers);
        let fs = ServedFs::new(link, true, false);
        fs.mounted.store(true, Ordering::Release);
        Mount {
            fs,
            tree,
            asked,
            servers: vec![server],
        }
    }
}

/// What the dead server made is looked for by the name the program asked
/// for, which on a mount that folds case is whatever case the server gave
/// it.
#[test]
fn a_file_the_dead_server_made_under_another_case_is_the_one_asked_for() {
    let mut mount = Mount::dying_on_answering(OP_CREATE, creates_in_lower_case);
    let root = mount.root();
    let made = thread::scope(|s| {
        let making = s.spawn(|| root.create("NEW.TXT", FileType::File, 0o644));
        while !mount.next_server_answering(creates_in_lower_case) {
            thread::yield_now();
        }
        making.join().unwrap()
    });
    let made = made.expect("the file the first server made is the one asked for");
    assert_eq!(made.metadata().unwrap().size, 0);
    assert_eq!(mount.on_server("new.txt"), Some(Vec::new()));
    assert_eq!(
        mount.on_server("NEW.TXT"),
        None,
        "one file, in the case the server gave it"
    );
    assert!(
        mount.root().find("NEW.TXT").is_ok(),
        "and it is in the listing"
    );
}

/// [`serve_posix`], of a server that is not ready to say what the top of
/// the mount is the first time it is asked.
fn the_top_is_not_ready_at_first(
    tree: &mut Tree,
    op: u32,
    names: &str,
    a: u64,
    b: usize,
    data: &[u8],
) -> (i64, u64, Vec<u8>) {
    static ASKED: AtomicUsize = AtomicUsize::new(0);
    if op == OP_STAT && names.is_empty() && ASKED.fetch_add(1, Ordering::SeqCst) == 0 {
        return (-5, 0, Vec::new());
    }
    serve_posix(tree, op, names, a, b, data)
}

#[test]
fn the_top_of_a_posix_mount_is_asked_for_again_when_the_server_would_not_say() {
    let tree = Arc::new(std::sync::Mutex::new(Tree::new()));
    let asked = Arc::new([const { AtomicUsize::new(0) }; 16]);
    let (link, server) = server_with(&tree, &asked, None, the_top_is_not_ready_at_first);
    let fs = ServedFs::with_flags(link, SERVE_POSIX);
    fs.mounted.store(true, Ordering::Release);
    let mount = Mount {
        fs,
        tree,
        asked,
        servers: vec![server],
    };
    // The server was on its way: what the top is stays to be asked.
    let root = mount.root();
    assert_eq!(root.metadata().unwrap().uid, 0);
    assert_eq!(
        (root.metadata().unwrap().mode, root.metadata().unwrap().uid),
        (0o750, 7),
        "asked again next time, and the top is the server's own"
    );
    assert_eq!(mount.asked(OP_STAT), 2, "and asked no more after that");
}

/// A read of a served file fetches WHOLE windows, and keeps only the pages
/// the file has. Two facts about the fetch were unmeasured, and both are
/// bytes a program reads:
///
/// - a window where SOME pages are already kept still has to fetch the
///   rest. Asking whether they are ALL missing instead skips the fetch as
///   soon as one page of the window is there, and the read comes back with
///   zeros for the pages that were not;
/// - a read that starts exactly AT the end of the file is `Ok(0)`, with
///   nothing asked of the server. Past-the-end is the common case for a
///   reader that loops until it reads nothing.
#[test]
fn a_partly_kept_window_still_fetches_the_pages_that_are_missing() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let inode = mount.root().find("big.bin").unwrap();
    let file = File::new(inode.clone(), OpenFlags::RDWR, String::from("/mnt/big.bin"));
    let read = |at: usize, len: usize| {
        let mut buf = vec![0u8; len];
        let n = block_on(FileLike::read_at(&*file, at as u64, &mut buf)).unwrap();
        buf.truncate(n);
        buf
    };

    // One page of the first window, which fetches that window.
    assert_eq!(read(0, 100), content(0, 100));
    let asked = mount.asked(OP_READ);
    // A page of the SECOND window, with the first still kept: the window
    // this read needs is the one that has to be fetched.
    let second = crate::fs::served::wire::DATA_AREA;
    assert_eq!(
        read(second + 10, 100),
        content(second + 10, 100),
        "the bytes of a window fetched after another one"
    );
    assert!(mount.asked(OP_READ) > asked, "and the server was asked");

    // And the case that tells "are any of these pages missing?" from "are
    // they all missing?": a write puts ONE page of a window that was never
    // fetched into the cache. A read across that page and its neighbours
    // has to fetch the rest of the window; skipping it because one page is
    // there hands the reader zeros for the others.
    let far = 2 * crate::fs::served::wire::DATA_AREA + 4096;
    assert_eq!(FileLike::write_at(&*file, far as u64, &[7; 16]), Ok(16));
    let back = read(far - 64, 128);
    assert_eq!(
        back[..64],
        content(far - 64, 64)[..],
        "the page before the written one came from the server"
    );
    assert_eq!(back[64..80], [7; 16]);
    assert_eq!(
        back[80..],
        content(far + 16, 48)[..],
        "and so did the bytes after it"
    );
}

#[test]
fn a_read_that_starts_at_the_end_of_the_file_asks_nothing() {
    use crate::fs::{File, FileLike, OpenFlags};
    use async_std::task::block_on;
    let _registry = crate::fs::file::REGISTRY_TEST_LOCK.lock();
    let mount = Mount::new();
    let inode = mount.root().find("big.bin").unwrap();
    let size = inode.metadata().unwrap().size;
    let file = File::new(inode, OpenFlags::RDONLY, String::from("/mnt/big.bin"));
    let mut buf = [0u8; 64];
    assert_eq!(
        block_on(FileLike::read_at(&*file, size as u64, &mut buf)),
        Ok(0),
        "at the end there is nothing to read"
    );
    assert_eq!(
        block_on(FileLike::read_at(&*file, size as u64 + 4096, &mut buf)),
        Ok(0),
        "and past it neither"
    );
    assert_eq!(mount.asked(OP_READ), 0, "the server was not asked");
}
