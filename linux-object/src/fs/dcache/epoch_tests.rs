//! The cache that decides what inode an absolute `open` gets back, and what
//! that inode is called.
//!
//! It had no test of its own. Of the two things it has to get right, only
//! one was reached at all, and from far away: three tests elsewhere call
//! `dcache_invalidate` and so notice if an invalidation does nothing. The
//! other -- that a hit gives back the inode that was put in, under the name
//! the walk ended at -- was reached by nothing, so a cache that never hit,
//! or that emptied itself on every insert, was indistinguishable from this
//! one by the whole suite.
//!
//! The cache is GLOBAL and `cargo test` runs in parallel, so no assertion
//! here asks whether something is absent *because of us*: an absence a
//! concurrent namespace mutation could also have caused is asserted
//! directly, and anything that has to be PRESENT is asked for in a loop
//! that keeps the first round another test did not clear.
//!
//! That loop was not enough, because the tests that interrupt each other
//! most are the ones in THIS file: every one of them invalidates the cache
//! or asserts what it holds, so at sixteen threads all 64 rounds of a loop
//! could be cleared and the test had nothing left to assert. So each test
//! takes [`super::test_globals::lock`] for its whole body, and the loop is
//! left for the invalidations that come from elsewhere in the suite --
//! thirty-odd callers of `dcache_invalidate`, in tests and in syscalls.

use super::*;
use alloc::format;
use rcore_fs::vfs::FileSystem;
use rcore_fs_ramfs::RamFS;

fn an_inode() -> Arc<dyn INode> {
    RamFS::new().root_inode()
}

/// A walk that says what it looked up (here, nothing), as the walks the
/// cache keeps do.
fn tracked() -> Walked {
    Walked {
        deps: Some(rcore_fs::vfs::Deps::default()),
        ..Walked::default()
    }
}

#[test]
fn a_hit_gives_back_the_inode_under_the_name_the_walk_ended_at() {
    let _serial = test_globals::lock();
    let inode = an_inode();
    let root = an_inode();
    // A path that is its own name, and one that went through a link, which
    // is the only reason a name is kept beside the inode.
    let plain = "/dcache-test/by-its-own-name";
    let link = "/dcache-test/through-a-link";
    let leads_to = "/dcache-test/where-the-link-leads";
    let mut rounds = 0;
    for _ in 0..64 {
        put(&root, plain, &inode, &Walked::at(plain));
        put(&root, link, &inode, &Walked::at(leads_to));
        let mut one = Walked {
            root: Some(root.clone()),
            ..Walked::default()
        };
        let mut two = Walked::at("/");
        // Both in the same round: a cache that cleared itself before every
        // insert would answer one of the two and never both.
        let (Some(a), Some(b)) = (get(&root, plain, &mut one), get(&root, link, &mut two)) else {
            continue;
        };
        assert!(Arc::ptr_eq(&a, &inode), "the inode that was put in");
        assert!(Arc::ptr_eq(&b, &inode));
        assert_eq!(one.path(), plain, "a path that is its own name");
        assert_eq!(
            two.path(),
            leads_to,
            "the name the walk ended at, not the path asked for"
        );
        // Where an absolute symlink target starts over is the root of whoever
        // walks, which a hit leaves as it was.
        assert!(one.root.as_ref().is_some_and(|r| Arc::ptr_eq(r, &root)));
        assert!(two.root.is_none());
        rounds += 1;
    }
    assert!(rounds > 0, "not one round of 64 cached anything");
}

#[test]
fn an_invalidation_is_not_undone_by_the_lookup_that_notices_it() {
    let _serial = test_globals::lock();
    let inode = an_inode();
    let root = an_inode();
    let path = "/dcache-test/unlinked-right-after";
    put(&root, path, &inode, &Walked::at(path));
    invalidate();
    // The lookup that sees the epoch move answers `None`. What must not
    // happen is that it leaves the entry behind, because the lookup after
    // that one is in the new epoch with the old contents and would serve the
    // inode of a path that has just been unlinked, renamed or mounted over.
    assert!(
        get(&root, path, &mut Walked::default()).is_none(),
        "the lookup that notices"
    );
    assert!(
        get(&root, path, &mut Walked::default()).is_none(),
        "the one after it"
    );
    assert!(
        get(&root, path, &mut Walked::default()).is_none(),
        "and the one after that"
    );
}

#[test]
fn a_session_start_fits_and_a_full_cache_goes_whole() {
    let _serial = test_globals::lock();
    let inode = an_inode();
    let root = an_inode();
    let first = "/dcache-test/cap/the-first-one";
    // 4096 entries, and the number is the point: a desktop session start
    // (ldso across some fifty libraries, xkb, fontconfig, icon themes)
    // touches more than 1024 distinct paths, and reaching the cap drops the
    // WHOLE cache in the middle of exactly that storm. Written out here
    // rather than taken from `MAX_ENTRIES`, which is the constant this pins.
    let fits = 2000;
    let mut held = false;
    for _ in 0..4 {
        // From an empty map, as any namespace mutation leaves it.
        invalidate();
        put(&root, first, &inode, &Walked::at(first));
        for i in 0..fits {
            let p = format!("/dcache-test/cap/{}", i);
            put(&root, &p, &inode, &Walked::at(&p));
        }
        if get(&root, first, &mut Walked::default()).is_some() {
            held = true;
            break;
        }
    }
    assert!(held, "2001 paths have to fit under a cap of 4096");

    // And past the cap everything goes at once: refilling is one miss per
    // path, which is cheaper than keeping track of which path was used last.
    for i in 0..4100 {
        let p = format!("/dcache-test/over/{}", i);
        put(&root, &p, &inode, &Walked::at(&p));
    }
    assert!(
        get(&root, first, &mut Walked::default()).is_none(),
        "a full cache is dropped whole"
    );
}

/// The same absolute path under two roots names two different files, and the
/// cache was keyed by the path alone: a lookup from the second root was
/// served the first root's inode.
///
/// The kernel has one root, so there it never came up. This binary gives
/// every process its own `RamFS`, and there it did: `/` itself is the parent
/// an `O_CREAT` resolves through, so a test's new file was created in
/// another test's filesystem and its own next open of it was `ENOENT`.
#[test]
fn a_path_put_in_from_one_root_is_not_an_answer_for_another() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let other_root = an_inode();
    let inode = an_inode();
    assert!(!Arc::ptr_eq(&root, &other_root), "two different roots");
    let path = "/dcache-test/two-roots/the-same-name";
    let mut rounds = 0;
    for _ in 0..64 {
        put(&root, path, &inode, &Walked::at(path));
        // Asked for from the other root this is a miss, which a concurrent
        // invalidation would also give -- so it is asserted as the absence
        // it is, in either case.
        assert!(
            get(&other_root, path, &mut Walked::default()).is_none(),
            "another root was served this root's inode"
        );
        let Some(got) = get(&root, path, &mut Walked::default()) else {
            continue;
        };
        assert!(Arc::ptr_eq(&got, &inode), "and its own root still hits");
        rounds += 1;
    }
    assert!(rounds > 0, "not one round of 64 cached anything");
}

#[test]
fn a_walk_through_proc_or_a_magic_link_is_not_kept() {
    let _serial = test_globals::lock();
    let inode = an_inode();
    let root = an_inode();
    let plain = "/dcache-test/kept-beside-them";
    let into_proc = "/dcache-test/link-to-proc-self-stat";
    let jumped = "/dcache-test/link-to-proc-self-cwd-f";
    let mut rounds = 0;
    for _ in 0..64 {
        // What each finds is another file to each process: `/proc/self/stat`
        // is the stat of whoever opens it, and a magic link leads to what the
        // process holds.
        put(&root, into_proc, &inode, &Walked::at("/proc/45/stat"));
        let mut through = Walked::at("/home/f");
        through.jumped = true;
        put(&root, jumped, &inode, &through);
        put(&root, plain, &inode, &Walked::at(plain));
        // Only a round where the plain one was kept says anything about the
        // other two: an invalidation from a test alongside empties all three.
        if get(&root, plain, &mut Walked::default()).is_none() {
            continue;
        }
        assert!(
            get(&root, into_proc, &mut Walked::default()).is_none(),
            "into /proc"
        );
        assert!(
            get(&root, jumped, &mut Walked::default()).is_none(),
            "through a magic link"
        );
        rounds += 1;
    }
    assert!(rounds > 0, "not one round of 64 cached anything");
}

/// ld.so asks for `/lib/libfoo.so` on every process, and the answer is
/// ENOENT. The second ask has to be the cache, not another filesystem walk,
/// until a name is created or removed.
#[test]
fn a_path_that_names_nothing_is_remembered_until_a_name_changes() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let other = an_inode();
    let path = "/dcache-test/absent/libfoo.so";
    let mut rounds = 0;
    for _ in 0..64 {
        let seen = epoch();
        note_absent(seen, &root, path, &tracked());
        if !is_absent(&root, path) {
            continue;
        }
        assert!(
            !is_absent(&other, path),
            "a miss under one root was a miss under another"
        );
        assert!(
            get(&root, path, &mut Walked::default()).is_none(),
            "a miss was handed back as an inode"
        );
        invalidate();
        // A test alongside may record the same path again after this
        // invalidation; that round says nothing, the next one does.
        if is_absent(&root, path) {
            continue;
        }
        rounds += 1;
    }
    assert!(rounds > 0, "not one round of 64 remembered a miss");
}

/// The walk and the publish are not one step. A file created in between has
/// bumped the epoch, and the miss the walk already decided must not be stored.
///
/// Every round, unconditionally. The path is this test's own and the root a
/// fresh inode, so nothing running alongside can store a miss for it; all a
/// concurrent test can do is invalidate, which removes entries. A stored miss
/// here is therefore only ever the bug. The version this replaces skipped
/// every round in which the stale miss WAS stored and passed if one of 64 was
/// not -- which one concurrent `dcache_invalidate` landing between the store
/// and the check provided, with `note_absent` ignoring `seen` altogether.
#[test]
fn a_miss_from_before_a_namespace_change_is_not_stored() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let path = "/dcache-test/absent/created-while-we-walked";
    for round in 0..64 {
        let seen = epoch();
        invalidate();
        note_absent(seen, &root, path, &Walked::default());
        assert!(
            !is_absent(&root, path),
            "round {}: a miss from before the namespace change was stored",
            round
        );
    }
}

/// A magic link's answer is a different file for each process. A miss through
/// one is too: it is not the filesystem's answer.
#[test]
fn a_miss_through_a_magic_link_is_not_kept() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let path = "/dcache-test/absent/through-proc-self-fd";
    let mut through = Walked::default();
    through.jumped = true;
    note_absent(epoch(), &root, path, &through);
    assert!(!is_absent(&root, path), "a magic-link miss was cached");
}

/// What `path` leads to from `root`, walked the way the syscalls walk it,
/// and kept: the inode, or the miss.
fn walk_and_keep(root: &Arc<dyn INode>, path: &str) -> Option<Arc<dyn INode>> {
    let seen = epoch();
    let mut walked = tracked();
    walked.root = Some(root.clone());
    match root.lookup_walked(path, 8, Some(&mut walked)) {
        Ok(inode) => {
            remember(seen, root, path, &inode, &walked);
            Some(inode)
        }
        Err(rcore_fs::vfs::FsError::EntryNotFound) => {
            note_absent(seen, root, path, &walked);
            None
        }
        Err(e) => panic!("{}: {:?}", path, e),
    }
}

/// A file created in one directory drops what was found by looking that
/// name up, and nothing else: a build or a package install creates files
/// all the time, and each one used to empty the whole cache.
#[test]
fn a_change_to_a_name_drops_only_what_looked_it_up() {
    use rcore_fs::vfs::FileType;
    let _serial = test_globals::lock();
    let fs = RamFS::new();
    let root = fs.root_inode();
    let usr = root.create("usr", FileType::Dir, 0o755).unwrap();
    let lib = usr.create("lib", FileType::Dir, 0o755).unwrap();
    lib.create("libc.so", FileType::File, 0o644).unwrap();
    let tmp = root.create("tmp", FileType::Dir, 0o777).unwrap();
    // `/lib` is a link to `usr/lib`: an entry through it depends on the
    // link's name too.
    root.create("lib", FileType::SymLink, 0o777)
        .unwrap()
        .write_at(0, b"usr/lib")
        .unwrap();
    let mut rounds = 0;
    for _ in 0..64 {
        // Another test's `invalidate` may land anywhere in a round; a round
        // it emptied proves nothing, the next one does.
        if tmp.find("new").is_ok() {
            tmp.unlink("new").unwrap();
        }
        invalidate();
        let libc = walk_and_keep(&root, "/usr/lib/libc.so").unwrap();
        walk_and_keep(&root, "/lib/libc.so").unwrap();
        assert!(walk_and_keep(&root, "/tmp/new").is_none());
        assert!(walk_and_keep(&root, "/usr/lib/libm.so").is_none());
        // A file appears in /tmp.
        tmp.create("new", FileType::File, 0o644).unwrap();
        invalidate_name(&tmp, "new");
        assert!(
            !is_absent(&root, "/tmp/new"),
            "the miss of what was created"
        );
        let kept = get(&root, "/usr/lib/libc.so", &mut Walked::default());
        if kept.is_none() || !is_absent(&root, "/usr/lib/libm.so") {
            continue;
        }
        assert!(Arc::ptr_eq(&kept.unwrap(), &libc));
        assert!(get(&root, "/lib/libc.so", &mut Walked::default()).is_some());
        // The library goes: the entries that found it go with it, by either
        // path, and the miss of the other library stays.
        lib.unlink("libc.so").unwrap();
        invalidate_name(&lib, "libc.so");
        assert!(get(&root, "/usr/lib/libc.so", &mut Walked::default()).is_none());
        assert!(get(&root, "/lib/libc.so", &mut Walked::default()).is_none());
        // The link is renamed: what went through it goes.
        lib.create("libc.so", FileType::File, 0o644).unwrap();
        invalidate_name(&lib, "libc.so");
        walk_and_keep(&root, "/lib/libc.so").unwrap();
        root.move_("lib", &root, "lib.old").unwrap();
        invalidate_name(&root, "lib");
        invalidate_name(&root, "lib.old");
        assert!(get(&root, "/lib/libc.so", &mut Walked::default()).is_none());
        root.move_("lib.old", &root, "lib").unwrap();
        invalidate_name(&root, "lib.old");
        invalidate_name(&root, "lib");
        // A directory on the way is renamed: everything under it goes.
        walk_and_keep(&root, "/usr/lib/libc.so").unwrap();
        root.move_("usr", &root, "usr2").unwrap();
        invalidate_name(&root, "usr");
        invalidate_name(&root, "usr2");
        assert!(get(&root, "/usr/lib/libc.so", &mut Walked::default()).is_none());
        assert!(!is_absent(&root, "/usr/lib/libm.so"));
        root.move_("usr2", &root, "usr").unwrap();
        invalidate_name(&root, "usr2");
        invalidate_name(&root, "usr");
        rounds += 1;
    }
    assert!(rounds > 0, "not one round of 64 kept anything");
}

/// Names that differ only in case are one name to this cache: on FAT,
/// `unlink("foo")` removes what `/mnt/FOO` found.
#[test]
fn names_that_differ_in_case_are_one_name() {
    use rcore_fs::vfs::FileType;
    let _serial = test_globals::lock();
    let fs = RamFS::new();
    let root = fs.root_inode();
    let dir = root.create("d", FileType::Dir, 0o755).unwrap();
    for round in 0..64 {
        let name = format!("Foo{}", round);
        assert!(walk_and_keep(&root, &format!("/d/{}", name)).is_none());
        invalidate_name(&dir, &name.to_uppercase());
        assert!(
            !is_absent(&root, &format!("/d/{}", name)),
            "round {}: a miss outlived the same name in other case",
            round
        );
    }
}

/// A walk that does not say what it looked up is not kept: nothing could
/// ever drop it but a whole-cache change.
#[test]
fn a_walk_that_kept_no_dependencies_is_not_kept() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let inode = an_inode();
    let path = "/dcache-test/untracked";
    remember(epoch(), &root, path, &inode, &Walked::default());
    assert!(get(&root, path, &mut Walked::default()).is_none());
    note_absent(
        epoch(),
        &root,
        "/dcache-test/untracked-miss",
        &Walked::default(),
    );
    assert!(!is_absent(&root, "/dcache-test/untracked-miss"));
}

/// An inode that, on its last drop, checks whether the cache's lock can be
/// taken. On the kernel that lock is an interrupts-off spin lock, and an
/// inode's `Drop` may flush its filesystem to a served disk, which parks the
/// task: so no cached inode may die with the lock held.
struct DiesUnlocked {
    inner: Arc<dyn INode>,
    held: Arc<core::sync::atomic::AtomicBool>,
}

impl INode for DiesUnlocked {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        self.inner.read_at(offset, buf)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        self.inner.write_at(offset, buf)
    }
    fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
        self.inner.poll()
    }
    fn metadata(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::Metadata> {
        self.inner.metadata()
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

impl Drop for DiesUnlocked {
    fn drop(&mut self) {
        extern crate std;
        // Another test's thread may hold the lock for a moment; this
        // thread, holding it, never lets it go: so retry, but not for ever.
        for _ in 0..10_000 {
            if CACHE.try_lock().is_some() {
                return;
            }
            std::thread::yield_now();
        }
        self.held.store(true, Ordering::SeqCst);
    }
}

fn dies_unlocked() -> (Arc<dyn INode>, Arc<core::sync::atomic::AtomicBool>) {
    let held = Arc::new(core::sync::atomic::AtomicBool::new(false));
    let inode: Arc<dyn INode> = Arc::new(DiesUnlocked {
        inner: an_inode(),
        held: held.clone(),
    });
    (inode, held)
}

/// `sys_umount2` empties the cache; the next lookup drops what it held. The
/// last reference to an unmounted filesystem's inode is often there, and
/// its `Drop` flushes to disk: not under the cache's lock.
#[test]
fn an_emptied_cache_drops_its_inodes_with_the_lock_let_go() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let path = "/dcache-test/dies-on-clear";
    let (inode, held) = dies_unlocked();
    put(&root, path, &inode, &Walked::at(path));
    drop(inode);
    invalidate();
    // The next touch empties the map, and with it the last reference.
    assert!(get(&root, path, &mut Walked::default()).is_none());
    assert!(
        !held.load(Ordering::SeqCst),
        "an inode died under the cache's lock"
    );
}

/// The entry an insert replaces dies with the lock let go too.
#[test]
fn a_replaced_entry_dies_with_the_lock_let_go() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let other = an_inode();
    let path = "/dcache-test/dies-on-replace";
    let (inode, held) = dies_unlocked();
    put(&root, path, &inode, &Walked::at(path));
    drop(inode);
    put(&root, path, &other, &Walked::at(path));
    assert!(
        !held.load(Ordering::SeqCst),
        "a replaced inode died under the cache's lock"
    );
}

/// A miss under `/proc` is another file's absence to each process, exactly
/// as a hit there is another file: `/proc/<pid>/task/<tid>/…` names
/// something for one process and nothing for the next, and a remembered
/// `ENOENT` would answer for all of them.
///
/// `a_walk_through_proc_or_a_magic_link_is_not_kept` measures the same rule
/// for a walk that FOUND something; this is the other half of the pair, and
/// the one `note_absent` carries its own copy of.
#[test]
fn a_miss_under_proc_is_not_kept_either() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let path = "/dcache-test/absent/link-to-proc-self-task";
    let mut under_proc = Walked::at("/proc/45/task/45/does-not-exist");
    under_proc.deps = Some(rcore_fs::vfs::Deps::default());
    note_absent(epoch(), &root, path, &under_proc);
    assert!(
        !is_absent(&root, path),
        "a miss under /proc was remembered for every process"
    );
    // And the same walk outside /proc IS kept, so what is refused is where
    // the walk ended and not every miss. Asked in rounds, as everything
    // that has to be PRESENT is here: a test alongside may empty the cache
    // between the store and the look.
    let kept = "/dcache-test/absent/link-to-home";
    let mut outside = Walked::at("/home/f/does-not-exist");
    outside.deps = Some(rcore_fs::vfs::Deps::default());
    let mut rounds = 0;
    for _ in 0..64 {
        note_absent(epoch(), &root, kept, &outside);
        if is_absent(&root, kept) {
            rounds += 1;
            break;
        }
    }
    assert!(
        rounds > 0,
        "not one round of 64 remembered a miss outside /proc"
    );
}

/// The walk and the publish are not one step, and the change that happens
/// in between is usually a NAME, not a whole namespace: a file created by
/// another process while ld.so walked to it. `invalidate_name` bumps the
/// epoch for exactly that, and `admit` refuses to publish into an epoch
/// that has moved.
///
/// `a_miss_from_before_a_namespace_change_is_not_stored` is the other door
/// (`invalidate`, which empties the cache and is caught by `current`), so a
/// kernel that ignored `seen` altogether, or one whose `invalidate_name`
/// did not move the epoch, stayed green: both halves of this one are the
/// name-sized change.
#[test]
fn neither_a_miss_nor_a_hit_from_before_a_name_changed_is_stored() {
    let _serial = test_globals::lock();
    let fs = RamFS::new();
    let root = fs.root_inode();
    let inode = an_inode();
    let missing = "/dcache-test/name-race/absent";
    let found = "/dcache-test/name-race/found";
    for round in 0..64 {
        let seen = epoch();
        // A name changed while the walk ran.
        invalidate_name(&root, &format!("created-{}", round));
        note_absent(seen, &root, missing, &tracked());
        assert!(
            !is_absent(&root, missing),
            "round {}: a miss decided before the name changed was stored",
            round
        );
        let seen = epoch();
        invalidate_name(&root, &format!("created-again-{}", round));
        remember(seen, &root, found, &inode, &tracked());
        assert!(
            get(&root, found, &mut Walked::default()).is_none(),
            "round {}: a hit found before the name changed was stored",
            round
        );
    }
}

/// `indexed` is what the index HOLDS, not how much has ever gone into it:
/// the cap that empties the whole cache (`MAX_ENTRIES * 16`) is measured
/// against it, so a count that only grows empties the cache mid-storm --
/// the one thing the cap's own comment says not to do -- and does it
/// sooner every time.
///
/// The invariant is asked of the map itself rather than of a number this
/// test remembers, so a test running alongside that stores or drops a path
/// of its own cannot make it fail: every writer keeps the same invariant.
#[test]
fn the_index_count_is_what_the_index_holds() {
    let _serial = test_globals::lock();
    let fs = RamFS::new();
    let root = fs.root_inode();
    let meta = root.metadata().unwrap();
    let inode = an_inode();
    // Three walks that all looked the same name up, so the drop below takes
    // more than one path out of one list.
    let mut deps = rcore_fs::vfs::Deps::default();
    deps.push(meta.dev, meta.inode, "shared-name");
    let walked = Walked {
        deps: Some(deps),
        ..Walked::default()
    };
    for n in 0..3 {
        remember(
            epoch(),
            &root,
            &format!("/dcache-test/indexed/{}", n),
            &inode,
            &walked,
        );
    }
    invalidate_name(&root, "shared-name");

    let (counted, held) = {
        let c = CACHE.lock();
        let held: usize = c.by_dep.values().map(|p| p.as_slice().len()).sum();
        (c.indexed, held)
    };
    assert_eq!(
        counted, held,
        "the index count is not what the index holds, so the cap that \
         empties the whole cache is measured against the wrong number"
    );
}

/// `forget_where` has to let go of an inode a cached walk holds as a GATE
/// on the way, not just one it holds as the answer. An unmount asks it
/// (`eclipsefs_mount`) so that nothing of the filesystem being unmounted is
/// kept alive by a cached path, and a directory on the way is kept by its
/// entry exactly as the file at the end is.
#[test]
fn forgetting_an_inode_forgets_the_paths_that_only_pass_through_it() {
    let _serial = test_globals::lock();
    let root = an_inode();
    let gate = an_inode();
    let inode = an_inode();
    let path = "/dcache-test/forget/through-a-gate";
    let walked = Walked {
        deps: Some(rcore_fs::vfs::Deps::default()),
        gates: alloc::vec![gate.clone()],
        ..Walked::default()
    };
    put(&root, path, &inode, &walked);
    // The entry is in (another test's invalidation would take it out, and
    // then there is nothing to measure).
    if get(&root, path, &mut Walked::default()).is_some() {
        let gate_addr = Arc::as_ptr(&gate) as *const () as usize;
        forget_where(&|i| Arc::as_ptr(i) as *const () as usize == gate_addr);
        assert!(
            get(&root, path, &mut Walked::default()).is_none(),
            "the entry still holds a directory on its way that the caller \
             asked to be let go of"
        );
    }
}
