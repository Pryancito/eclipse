//! What the mount keeps in memory and when it has to let go of it: the
//! attributes it answers `stat` from, the count of open inodes, the
//! listings of a directory and the devices of a volume.

extern crate std;

use super::*;

/// The switch of the attribute cache is one static for the whole test
/// binary: the tests that turn it off take this.
static STATS_SWITCH: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// And so is the one that decides what a reader does with a writer
/// waiting, which the module's own tests switch too: one lock for all.
use super::tests::READ_WAIT_TESTS as READ_WAIT_SWITCH;

fn a_stat(ino: u64, size: u64) -> eclipsefs::InodeStat {
    eclipsefs::InodeStat {
        ino,
        kind: FileKind::Regular,
        mode: 0o644,
        nlink: 1,
        uid: 0,
        gid: 0,
        size,
        nbytes: size,
        rdev: 0,
        atime: (1, 0),
        mtime: (2, 0),
        ctime: (3, 0),
    }
}

/// Attributes are kept under the generation they were read at, and a
/// generation that has moved means a writer has been through: what was
/// kept then says nothing about the tree now, so it is not answered with.
#[test]
fn attributes_kept_under_one_generation_are_not_answered_under_another() {
    let stats = Stats::default();
    stats.keep(7, &a_stat(11, 100));
    assert_eq!(stats.get(11, 7).map(|st| st.size), Some(100));
    assert!(stats.get(11, 8).is_none(), "a writer has been through");
    assert!(
        stats.get(12, 7).is_none(),
        "and another inode is not this one"
    );

    // Kept again under the new generation, it answers again.
    stats.keep(8, &a_stat(11, 200));
    assert_eq!(stats.get(11, 8).map(|st| st.size), Some(200));
    assert!(stats.get(11, 7).is_none());
}

/// With the cache turned off (`EFSSTATS=0`) nothing is kept and nothing is
/// answered: the switch is the whole of it, on both sides.
#[test]
fn the_attribute_cache_switched_off_keeps_nothing_and_answers_nothing() {
    let _one_at_a_time = STATS_SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let stats = Stats::default();

    // Kept while it was on, and then turned off: it answers nothing, so
    // every attribute is read from the tree as it was before the cache.
    set_stat_cache(true);
    stats.keep(1, &a_stat(11, 100));
    assert_eq!(stats.get(11, 1).map(|st| st.size), Some(100));
    set_stat_cache(false);
    assert!(stats.get(11, 1).is_none(), "nothing is answered");

    // And nothing is kept while it is off either.
    stats.keep(1, &a_stat(12, 200));
    set_stat_cache(true);
    assert!(stats.get(12, 1).is_none(), "and nothing was kept");
    stats.keep(1, &a_stat(12, 200));
    assert_eq!(stats.get(12, 1).map(|st| st.size), Some(200));
}

/// A part of the cache that is full lets go of what the generation has
/// left behind, and of everything if that was not enough: a part that
/// grew without bound is a mount's worth of attributes kept for a tree
/// that has moved on. An inode already in the part is only an update, so
/// it does not go through any of that.
#[test]
fn a_full_part_of_the_cache_lets_go_of_what_a_writer_left_behind() {
    let _one_at_a_time = STATS_SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    set_stat_cache(true);
    let stats = Stats::default();
    // Every inode of one part: the part is `(ino ^ (ino >> 4)) % 16`, and
    // multiples of 16 whose high bits are zero all land in part 0.
    let same_part = |n: u64| n * 16 * 16;
    for i in 0..STATS_PART_MAX as u64 {
        stats.keep(1, &a_stat(same_part(i + 1), i));
    }
    assert_eq!(stats.get(same_part(1), 1).map(|st| st.size), Some(0));

    // One more of the same generation: nothing to let go of, so the part
    // is emptied and the newcomer is what is left.
    stats.keep(1, &a_stat(same_part(9_999), 1));
    assert!(stats.get(same_part(1), 1).is_none(), "the part was emptied");
    assert_eq!(stats.get(same_part(9_999), 1).map(|st| st.size), Some(1));

    // Fill it with a mix and come with one of the NEWER generation: what
    // the older one left behind goes, and what was kept under this one
    // stays. (A part full of nothing but the older generation is emptied
    // either way, so a mix is what tells the two apart.)
    let stats = Stats::default();
    for i in 0..STATS_PART_MAX as u64 - 8 {
        stats.keep(1, &a_stat(same_part(i + 1), i));
    }
    for i in 0..8u64 {
        stats.keep(2, &a_stat(same_part(1_000 + i), 1_000 + i));
    }
    stats.keep(2, &a_stat(same_part(8_888), 2));
    assert!(
        stats.get(same_part(1), 1).is_none(),
        "the old generation went"
    );
    assert_eq!(
        stats.get(same_part(1_000), 2).map(|st| st.size),
        Some(1_000),
        "and what this generation kept is still there"
    );
    assert_eq!(stats.get(same_part(8_888), 2).map(|st| st.size), Some(2));

    // And an inode the part already holds is an update, not a newcomer:
    // the rest of the part is left alone.
    let stats = Stats::default();
    for i in 0..STATS_PART_MAX as u64 {
        stats.keep(3, &a_stat(same_part(i + 1), i));
    }
    stats.keep(3, &a_stat(same_part(1), 77));
    assert_eq!(stats.get(same_part(1), 3).map(|st| st.size), Some(77));
    assert_eq!(
        stats.get(same_part(2), 3).map(|st| st.size),
        Some(1),
        "its neighbours are still there"
    );
}

/// The cache is split by inode number so that the CPUs reading attributes
/// side by side do not queue on one lock: inodes that differ land in
/// different parts.
#[test]
fn the_attribute_cache_is_split_by_inode() {
    let stats = Stats::default();
    let parts: alloc::collections::BTreeSet<usize> = (1u64..64)
        .map(|ino| stats.part(ino) as *const _ as usize)
        .collect();
    assert!(parts.len() > 1, "not one part for every inode");
}

/// The count of open inodes is a count: two opens of one file are two, and
/// the file is held until the second goes. Replacing it instead frees a
/// file that something still has open.
#[test]
fn the_count_of_open_inodes_counts() {
    let live = Live::default();
    assert!(!live.held(5));
    live.hold(5);
    live.hold(5);
    assert!(live.held(5));
    live.release(5);
    assert!(live.held(5), "one holder is still there");
    live.release(5);
    assert!(!live.held(5), "and now nobody is");
    // One inode's holders are not another's.
    live.hold(6);
    assert!(live.held(6) && !live.held(5));
    live.release(6);
    assert!(!live.held(6));
}

/// And it is split by inode too, for the same reason: every path walk
/// makes one and drops one.
#[test]
fn the_count_of_open_inodes_is_split_by_inode() {
    let live = Live::default();
    let shards: alloc::collections::BTreeSet<usize> = (1u64..64)
        .map(|ino| live.shard(ino) as *const _ as usize)
        .collect();
    assert!(shards.len() > 1, "not one shard for every inode");
    // Inodes 1 and 2 are a sharding function that reads the LOW bits
    // apart; one that only reads the high ones puts every small inode
    // together, which is every inode a small mount has.
    assert_ne!(
        live.shard(1) as *const _ as usize,
        live.shard(2) as *const _ as usize
    );
}

/// A block device registered under a name it already had replaces it: the
/// volume scan reads every registered device, so a `sda2` registered twice
/// would be probed twice and counted as two members of its volume.
#[test]
fn a_device_registered_again_replaces_the_one_of_that_name() {
    let before = BLOCK_DEVICES.lock().len();
    let first = super::testdisk::blank(1 << 20);
    let second = super::testdisk::blank(1 << 20);
    register_block_device("test-dup-dev", first.clone());
    register_block_device("test-dup-dev", second.clone());
    {
        let devs = BLOCK_DEVICES.lock();
        let ours: Vec<_> = devs.iter().filter(|(n, _)| n == "test-dup-dev").collect();
        assert_eq!(ours.len(), 1, "one entry for the name");
        assert!(
            Arc::ptr_eq(&ours[0].1, &(second as Arc<dyn BlockScheme>)),
            "and it is the one registered last"
        );
    }
    forget_block_device("test-dup-dev");
    assert_eq!(BLOCK_DEVICES.lock().len(), before);
}

/// Five ticks in a row that find the lock busy, and only then does the
/// committer wait for it: that is a second a tick, so a mount that is read
/// without pause still gets a commit within a few seconds, and one that is
/// read in bursts is never waited for at all. And a tick that got the lock
/// starts the count again, or a mount busy every few seconds reaches the
/// limit anyway and the committer waits for a lock it never had to.
#[test]
fn the_committer_misses_five_ticks_before_it_waits_and_counts_from_zero_again() {
    let disk = super::testdisk::formatted(16 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();

    // A reader that holds it shared for a while, so a tick that waits is
    // a tick that is seen to wait.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let reader = {
        let fs = fs.clone();
        std::thread::spawn(move || {
            let g = fs.inner.shared().unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(g);
        })
    };
    held_rx.recv().unwrap();

    let mut missed = 0;
    for tick in 1..=4 {
        assert!(
            fs.inner.commit_lock(&mut missed).is_none(),
            "tick {} of the first four goes home",
            tick
        );
        assert_eq!(missed, tick);
    }
    // The fifth waits for the reader instead of going home again.
    assert!(fs.inner.commit_lock(&mut missed).is_some());
    assert_eq!(missed, 0);
    reader.join().unwrap();

    // With the lock free, a tick gets it at once and the count is zero:
    // a miss and then a tick that got it is not a miss standing.
    let mut missed = 2;
    assert!(fs.inner.commit_lock(&mut missed).is_some());
    assert_eq!(missed, 0, "a tick that got it forgets the misses before it");
}

/// Every exclusive hold of the filesystem moves the generation, which is
/// what every kept attribute is kept under: without that, attributes read
/// before a write are answered after it and `stat` shows the old size for
/// as long as they are kept.
#[test]
fn an_exclusive_hold_moves_the_generation_the_attributes_are_kept_under() {
    let disk = super::testdisk::formatted(8 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let before = fs.inner.gen.load(Ordering::SeqCst);
    drop(fs.inner.lock());
    let after = fs.inner.gen.load(Ordering::SeqCst);
    assert!(after > before, "{} is not past {}", after, before);

    // And a reader does not move it: what was kept under it stands.
    let shared = fs.inner.shared().expect("shared");
    assert_eq!(fs.inner.gen.load(Ordering::SeqCst), after);
    drop(shared);

    // End to end: the size `stat` gives follows a write made the
    // exclusive way, with the attributes of the file already kept.
    let root = fs.root_inode();
    let file = root.create("size", FileType::File, 0o644).unwrap();
    assert_eq!(file.metadata().unwrap().size, 0);
    let big = alloc::vec![7u8; KEEP_MAX + 1];
    assert_eq!(file.write_at(0, &big).unwrap(), big.len());
    assert_eq!(file.metadata().unwrap().size, big.len());
}

/// With `EFSREADWAIT=0` a reader that finds a writer waiting does not read
/// at all: the caller takes the exclusive way instead, which is what the
/// kernel did before. Reading shared regardless puts the reader in front of
/// a writer that is already waiting for the lock.
#[test]
fn with_the_switch_off_a_reader_gives_up_while_a_writer_waits() {
    let _one_at_a_time = READ_WAIT_SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let disk = super::testdisk::formatted(8 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    set_read_after_writers(false);

    assert!(fs.inner.shared().is_some(), "nobody is writing");
    fs.inner.writers.fetch_add(1, Ordering::SeqCst);
    // The writer goes away shortly, so that a reader which waited for it
    // (which is what the switch turns off) is a reader seen to wait.
    let writer = {
        let fs = fs.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            fs.inner.writers.fetch_sub(1, Ordering::SeqCst);
        })
    };
    assert!(
        fs.inner.shared().is_none(),
        "a writer is waiting: this reader gives up at once"
    );
    writer.join().unwrap();
    assert!(fs.inner.shared().is_some(), "and it has gone");
    set_read_after_writers(true);
}

/// And with it on --- the default --- the reader waits for that writer and
/// then reads beside the other readers, rather than giving up: giving up
/// sends it the exclusive way, and then every reader that came while one
/// thread wrote went through one at a time (about a millisecond an
/// `openat` on real hardware).
#[test]
fn with_the_switch_on_a_reader_waits_for_the_writer_and_then_reads() {
    let _one_at_a_time = READ_WAIT_SWITCH.lock().unwrap_or_else(|e| e.into_inner());
    let disk = super::testdisk::formatted(8 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    set_read_after_writers(true);

    fs.inner.writers.fetch_add(1, Ordering::SeqCst);
    let waiting = {
        let fs = fs.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            fs.inner.writers.fetch_sub(1, Ordering::SeqCst);
        })
    };
    assert!(
        fs.inner.shared().is_some(),
        "it waited for the writer instead of giving up"
    );
    waiting.join().unwrap();
}

/// `commit=0` is the default commit interval, as btrfs reads it, and the
/// default is ext4's five seconds: a mount that commits every half minute
/// loses half a minute of work to a power cut.
#[test]
fn a_commit_interval_of_zero_is_the_default_of_five_seconds() {
    assert_eq!(EfsOptions::parse("commit=0").unwrap().commit, Some(5));
    assert_eq!(EfsOptions::parse("commit=11").unwrap().commit, Some(11));
    assert_eq!(DEFAULT_COMMIT_SECS, 5);
}

/// What `getdents` says each entry is: `.` and `..` are the directory and
/// its parent, and every name after them carries the kind the directory
/// item itself holds. A `d_type` of `DT_REG` for everything sends `find`
/// and `ls -F` into a `stat` of every name --- or, worse, past a directory
/// without descending into it.
#[test]
fn every_entry_of_a_directory_says_what_it_is() {
    let disk = super::testdisk::formatted(8 * 1024 * 1024);
    let fs = EclipseMountFs::open(&MountBackend::Block(disk), false).unwrap();
    let root = fs.root_inode();
    let dir = root.create("sub", FileType::Dir, 0o755).unwrap();
    root.create("file", FileType::File, 0o644).unwrap();
    let link = root.create("link", FileType::SymLink, 0o777).unwrap();
    link.write_at(0, b"file").unwrap();

    let entries = root.entries().expect("a listing").unwrap();
    let mut by_name = alloc::collections::BTreeMap::new();
    for i in 0..entries.len() {
        let e = entries.get(i).expect("entry");
        by_name.insert(e.name.clone(), (e.type_, e.inode));
    }
    assert_eq!(by_name.len(), 5, "., .., and the three names");
    assert_eq!(by_name["."].0, FileType::Dir);
    assert_eq!(by_name[".."].0, FileType::Dir);
    assert_eq!(by_name["sub"].0, FileType::Dir);
    assert_eq!(by_name["file"].0, FileType::File);
    assert_eq!(by_name["link"].0, FileType::SymLink);
    assert_eq!(
        by_name["."].1,
        root.metadata().unwrap().inode,
        "`.` is the directory itself"
    );
    assert_eq!(
        by_name["sub"].1,
        dir.metadata().unwrap().inode,
        "and a name is its own inode"
    );
}

/// A mount dropping what it has cached of an inode drops its own: two
/// mounts of the same image have a file each with one inode number, and
/// one of them letting go of inode N must not take the other's away.
#[test]
fn a_mount_drops_what_it_cached_of_its_own_files_alone() {
    use crate::fs::dcache;
    use rcore_fs::vfs::Walked;

    let one = EclipseMountFs::open(
        &MountBackend::Block(super::testdisk::formatted(8 * 1024 * 1024)),
        false,
    )
    .unwrap();
    let two = EclipseMountFs::open(
        &MountBackend::Block(super::testdisk::formatted(8 * 1024 * 1024)),
        false,
    )
    .unwrap();
    let (root_one, root_two) = (one.root_inode(), two.root_inode());
    let file_one = root_one.create("f", FileType::File, 0o644).unwrap();
    let file_two = root_two.create("f", FileType::File, 0o644).unwrap();
    let ino = file_one.metadata().unwrap().inode;
    assert_eq!(
        ino,
        file_two.metadata().unwrap().inode,
        "the same image twice: the same inode number"
    );

    // The cache is keyed by path, so the two are cached under paths of
    // their own, as two mounts of one image are reached by.
    let walked = Walked::default();
    dcache::put(&root_one, "/mnt/one/f", &file_one, &walked);
    dcache::put(&root_two, "/mnt/two/f", &file_two, &walked);
    assert!(dcache::get(&root_one, "/mnt/one/f", &mut Walked::default()).is_some());
    assert!(dcache::get(&root_two, "/mnt/two/f", &mut Walked::default()).is_some());

    one.drop_cached(&[ino as u64]);
    assert!(
        dcache::get(&root_one, "/mnt/one/f", &mut Walked::default()).is_none(),
        "its own went"
    );
    assert!(
        dcache::get(&root_two, "/mnt/two/f", &mut Walked::default()).is_some(),
        "and the other mount's stayed"
    );
}
