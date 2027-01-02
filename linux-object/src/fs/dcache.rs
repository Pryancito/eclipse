//! Maps a fully-resolved absolute path (symlinks followed) to its final inode
//! and what that inode is named — or to the fact that the path names nothing.
//! A walk that leaves the last link alone (`lstat`, `readlink`) is kept
//! under [`nofollow_key`] of its path.
//!
//! The dynamic linker probes `/lib/<soname>` before `/usr/lib/<soname>` for
//! every library of every process. The first probe is `ENOENT`, and without
//! a negative entry it walked the filesystem again on the next program.
//! Measured on hardware, that probe was a large part of a multi-second
//! start. A create, unlink or rename bumps the epoch, so a name that appears
//! afterwards is not stuck as missing.
//!
//! Only paths that reach the real-FS branch of `lookup_inode_at_walk` are
//! ever cached — `/proc`, `/sys` and `/dev` are intercepted earlier by
//! `lookup_virtual_fs`. A link on the real FS can still lead into `/proc`
//! (to `/proc/self/stat`, say), or through one of its magic links, and what
//! such a walk finds is another file to each process, so it is not kept: the
//! first process to look used to hand its own to every other.
//!
//! Coherence: each entry keeps what its walk depended on, every name it
//! looked up as the directory's `(dev, inode)` and the name
//! ([`Walked::deps`]). A change to one name (create, unlink, rename, link,
//! symlink, mknod, `O_CREAT`, a unix-socket bind: `dcache_invalidate_name`)
//! drops the entries that looked that name up, and only those. It used to
//! empty the whole cache, so during a build or a package install, which
//! create files all the time, it hardly ever answered. What changes more
//! than names (mount, umount, chroot) still empties it all
//! (`dcache_invalidate`), as does a full map.
//!
//! A path that is not here is walked from its directory when that one is
//! ([`walk`]), and depends on all the directory's own walk looked up.
//!
//! [`epoch`] moves on with every change of either kind: a walk publishes
//! its answer only if nothing changed while it ran.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use hashbrown::hash_map::Entry as MapEntry;
use hashbrown::HashMap;
use lock::Mutex;
use rcore_fs::vfs::{Deps, FsError, INode, Walked};

/// Moves on with every change of a name or of the whole namespace; see the
/// module doc.
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Moves on with every change that empties the whole cache.
static CLEARS: AtomicU64 = AtomicU64::new(0);

/// Whether walks that leave the last link alone are kept as well
/// (`DCACHELSTAT=0` turns it off).
static NOFOLLOW: AtomicBool = AtomicBool::new(true);

/// Keep walks that do not follow the last link, or not.
pub fn set_nofollow(on: bool) {
    NOFOLLOW.store(on, Ordering::Relaxed);
}

/// Whether walks that do not follow the last link are kept.
pub fn nofollow_kept() -> bool {
    NOFOLLOW.load(Ordering::Relaxed)
}

/// The key a walk of `path` that does not follow its last link is kept
/// under. Not the path: where the path ends in a link, that walk finds the
/// link, and the one that follows finds where it leads. A path never holds
/// a NUL, so no path is this key. The key is not a name either, so the
/// entry always keeps the name the walk ended at (see `store_found`).
pub fn nofollow_key(path: &str) -> String {
    let mut key = String::with_capacity(path.len() + 1);
    key.push('\0');
    key.push_str(path);
    key
}

/// What a walk depended on: a name looked up in the directory `(dev,
/// inode)`, kept as a hash of the name in lower case (see [`dep`]).
///
/// A hash and not the name: a stored walk used to copy every name it looked
/// up into the index, which was most of why a `stat` of a file the cache had
/// not seen got slower with the index (#3138). Two names with one hash only
/// make a change to one of them drop the other's paths too, and a dropped
/// path only costs a walk.
type Dep = (usize, usize, u64);

/// The [`Dep`] for `name` in the directory `(dev, inode)`. In lower case:
/// on FAT, `FOO` is the file `foo` that an `unlink("foo")` removes, so
/// names that differ only in case are one name here. On a filesystem that
/// tells them apart that only drops an entry more than needed.
fn dep(dev: usize, inode: usize, name: &str) -> Dep {
    (dev, inode, fold_hash(name))
}

/// The [`Dep`] of each name a walk looked up.
fn hashed(deps: &Deps) -> impl Iterator<Item = Dep> + '_ {
    deps.iter().map(|(dev, inode, name)| dep(dev, inode, name))
}

/// FNV-1a over `name` in lower case, with nothing allocated for it.
fn fold_hash(name: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    if name.is_ascii() {
        name.bytes().for_each(|b| eat(b.to_ascii_lowercase()));
    } else {
        let mut utf8 = [0u8; 4];
        for c in name.chars().flat_map(char::to_lowercase) {
            c.encode_utf8(&mut utf8).bytes().for_each(&mut eat);
        }
    }
    h
}

/// The paths stored for one [`Dep`]. Most names are looked up by one stored
/// walk only (a file's own name), so that one needs no list of its own.
enum Paths {
    One(Arc<str>),
    Many(Vec<Arc<str>>),
}

impl Paths {
    fn push(&mut self, path: Arc<str>) {
        match self {
            Paths::One(first) => {
                let first = first.clone();
                *self = Paths::Many(alloc::vec![first, path]);
            }
            Paths::Many(v) => v.push(path),
        }
    }

    fn as_slice(&self) -> &[Arc<str>] {
        match self {
            Paths::One(p) => core::slice::from_ref(p),
            Paths::Many(v) => v,
        }
    }
}

/// An inode, the root the walk that found it started from, and its name
/// where that is not the path it was looked up by.
///
/// The root is part of what a cached path MEANS: `/etc/passwd` names one
/// inode under one root and another inode under another, so an entry put in
/// from one root is not an answer for a lookup from a different one. The
/// kernel has a single root today, where this never misses. The test binary
/// does not: it gives every process its own `RamFS`, and without the root in
/// the entry one test's absolute `open` was served another test's inode --
/// `/` among them, which is the parent an `O_CREAT` resolves through, so the
/// new file landed in the wrong filesystem and the next open of it came back
/// `ENOENT`. That was one red round in four of `linux-syscall --lib` at 16
/// threads.
struct Entry {
    inode: Arc<dyn INode>,
    /// Held, not compared as a bare address: a freed root could be replaced
    /// by a new one at the same address, and `ptr_eq` would then say yes to
    /// the wrong root.
    root: Arc<dyn INode>,
    name: Option<String>,
    /// The directories on the way that not everybody may search, asked
    /// again for whoever looks the path up: the walk that put it in asked
    /// them for someone else.
    gates: Vec<Arc<dyn INode>>,
    /// What the walk looked up, for the walks that go on from this inode.
    deps: Arc<[Dep]>,
}

/// A path that was walked, and what the walk found.
enum Slot {
    /// The inode the path leads to.
    Found(Entry),
    /// The path names nothing. Same root rule as [`Entry`]: a miss under one
    /// root is not a miss under another.
    Absent { root: Arc<dyn INode> },
}

struct Inner {
    /// [`CLEARS`] the map contents belong to; a mismatch clears the map.
    clears: u64,
    map: HashMap<Arc<str>, Slot>,
    /// The paths whose walk looked each name up. Not kept exact: an entry
    /// dropped or put in again leaves its old paths here, and dropping a
    /// path for one of them only costs a walk. Emptied with the map. The
    /// path is the map's own key, shared: one allocation for a stored walk,
    /// not one more for each name it looked up.
    by_dep: HashMap<Dep, Paths>,
    /// How many paths `by_dep` holds, all lists together.
    indexed: usize,
}

/// What an emptied cache held. Drop it only with [`CACHE`] let go: the
/// entries hold inodes, and an inode's `Drop` may take its filesystem's
/// locks -- the last reference to an unmounted filesystem's inode flushes
/// and syncs it, which on a served disk parks this task, and `CACHE` is an
/// interrupts-off spin lock.
struct Stale {
    _map: HashMap<Arc<str>, Slot>,
    _by_dep: HashMap<Dep, Paths>,
}

impl Inner {
    /// Empty, for [`CLEARS`] at `clears`. What it held comes back, to be
    /// dropped once the lock is let go.
    #[must_use]
    fn clear(&mut self, clears: u64) -> Stale {
        self.indexed = 0;
        self.clears = clears;
        Stale {
            _map: core::mem::take(&mut self.map),
            _by_dep: core::mem::take(&mut self.by_dep),
        }
    }

    /// Emptied if a whole-cache change happened since it was last touched:
    /// then what it held comes back, to be dropped once the lock is let go.
    #[must_use]
    fn current(&mut self) -> Option<Stale> {
        let now = CLEARS.load(Ordering::Acquire);
        if self.clears != now {
            return Some(self.clear(now));
        }
        None
    }
}

lazy_static::lazy_static! {
    static ref CACHE: Mutex<Inner> = Mutex::new(Inner {
        clears: 0,
        map: HashMap::new(),
        by_dep: HashMap::new(),
        indexed: 0,
    });
}

/// Entry bound: pins each cached inode `Arc` in memory, so keep it to the
/// working set of a session start rather than letting it grow unbounded.
/// 4096, not 1024: a desktop session start (ldso across ~50 libraries +
/// xkb + fontconfig + icon themes) touches more than 1024 distinct paths,
/// and hitting the cap drops the WHOLE cache mid-storm — exactly when the
/// hits matter most. An inode Arc is small; 4096 entries stay in the
/// hundreds of KiB. A name is kept only for a path that went through a link
/// or a `.`, `..` or doubled slash, which a library search path seldom does.
const MAX_ENTRIES: usize = 4096;

/// Invalidate every cached path (the namespace changed more than one name:
/// a mount, an unmount, a `chroot`).
pub fn invalidate() {
    CLEARS.fetch_add(1, Ordering::Release);
    EPOCH.fetch_add(1, Ordering::Release);
}

/// The name `name` in directory `dir` changed (created, removed, renamed
/// to or from): drop what was found by looking it up. Call it after the
/// change. A directory whose attributes cannot be read empties the whole
/// cache instead.
pub fn invalidate_name(dir: &Arc<dyn INode>, name: &str) {
    let Ok(meta) = dir.walk_metadata() else {
        invalidate();
        return;
    };
    let dep = dep(meta.dev, meta.inode, name);
    let gone: Vec<Slot> = {
        let mut c = CACHE.lock();
        // Inside the lock, so that a walk which publishes after this
        // returns has seen the change (see `admit`).
        EPOCH.fetch_add(1, Ordering::Release);
        if let Some(stale) = c.current() {
            drop(c);
            drop(stale);
            return;
        }
        match c.by_dep.remove(&dep) {
            Some(paths) => {
                let paths = paths.as_slice();
                c.indexed -= paths.len();
                paths.iter().filter_map(|p| c.map.remove(&**p)).collect()
            }
            None => Vec::new(),
        }
    };
    // With the lock down: an inode's `Drop` may take its filesystem's locks.
    drop(gone);
}

/// Drop now -- not at the next touch, as [`invalidate`] does -- every entry
/// that holds an inode `which` picks (the inode found, or a directory on
/// the way), so that the entry no longer keeps it alive. For a key that is
/// being removed: Linux drops the key's unused dentries first
/// (`shrink_dcache_sb` in `try_to_lock_encrypted_files`), and a cached path
/// here would otherwise count as a user of the file for ever. The entries
/// die with the lock down: an inode's `Drop` may take its filesystem's
/// locks.
pub fn forget_where(which: &dyn Fn(&Arc<dyn INode>) -> bool) {
    let gone: Vec<Slot> = {
        let mut c = CACHE.lock();
        let keys: Vec<Arc<str>> = c
            .map
            .iter()
            .filter(|(_, slot)| match slot {
                Slot::Found(e) => which(&e.inode) || e.gates.iter().any(which),
                Slot::Absent { .. } => false,
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.iter().filter_map(|k| c.map.remove(&**k)).collect()
    };
    drop(gone);
}

/// The epoch now: while it stays the same, no name has changed.
pub fn epoch() -> u64 {
    EPOCH.load(Ordering::Acquire)
}

/// The inode `path` leads to from `root`, with `walked` at it.
pub fn get(root: &Arc<dyn INode>, path: &str, walked: &mut Walked) -> Option<Arc<dyn INode>> {
    let mut c = CACHE.lock();
    if let Some(stale) = c.current() {
        drop(c);
        drop(stale);
        return None;
    }
    let Slot::Found(entry) = c.map.get(path)? else {
        // A remembered miss is not an inode. `is_absent` is what answers it.
        return None;
    };
    // Another root's answer to the same path is not this root's.
    if !Arc::ptr_eq(&entry.root, root) {
        return None;
    }
    let inode = entry.inode.clone();
    if entry.gates.is_empty() {
        // Where it is, only for a caller that asks: splitting it into
        // names was a third of a cached `stat`.
        if !walked.nameless {
            walked.set(entry.name.as_deref().unwrap_or(path));
        }
        return Some(inode);
    }
    // Asked with the cache let go: a file system's `metadata` takes its own
    // locks. A gate that refuses is the walk's to report, where it stops.
    let (name, gates) = (entry.name.clone(), entry.gates.clone());
    drop(c);
    for gate in &gates {
        walked.may_look_in(gate, &gate.walk_metadata().ok()?).ok()?;
    }
    if !walked.nameless {
        walked.set(name.as_deref().unwrap_or(path));
    }
    Some(inode)
}

/// A directory to go on from, and what its own walk looked up.
type Parent = (Arc<dyn INode>, Arc<[Dep]>);

/// The directory `path` is in, if the cache has it, with `walked` at it, and
/// what its own walk looked up.
///
/// `None` sends the caller down the whole path: also for a directory reached
/// through a link or a `..`, whose walk spent some of the links a walk may
/// follow, and where a gate refuses, which is the whole walk's to report.
fn parent(root: &Arc<dyn INode>, path: &str, walked: &mut Walked) -> Option<Parent> {
    let (dir, name) = path.rsplit_once('/')?;
    if dir.is_empty() || matches!(name, "" | "." | "..") {
        return None;
    }
    let (inode, gates, deps) = {
        let mut c = CACHE.lock();
        if let Some(stale) = c.current() {
            drop(c);
            drop(stale);
            return None;
        }
        match c.map.get(dir)? {
            Slot::Found(e) if e.name.is_none() && Arc::ptr_eq(&e.root, root) => {
                (e.inode.clone(), e.gates.clone(), e.deps.clone())
            }
            _ => return None,
        }
    };
    let asked = walked.gates.len();
    for gate in &gates {
        let may = gate
            .walk_metadata()
            .and_then(|m| walked.may_look_in(gate, &m));
        if may.is_err() {
            walked.gates.truncate(asked);
            return None;
        }
    }
    walked.set(dir);
    Some((inode, deps))
}

/// Walks the absolute `path` from `root`, which the cache did not answer,
/// and keeps what it finds, or that it finds nothing, under `key`. `seen` is
/// the [`epoch`] from before the call.
///
/// From the directory the path is in, when the cache has that one. Whoever
/// goes over a tree (`find`, `tar`, `ls -lR`, a compiler) asks for each file
/// once, just after its directory, and every one of them was looked up name
/// by name from the root: five lookups in the disk's tree for each file
/// `find` printed.
pub fn walk(
    seen: u64,
    root: &Arc<dyn INode>,
    path: &str,
    key: &str,
    follow_times: usize,
    walked: &mut Walked,
) -> rcore_fs::vfs::Result<Arc<dyn INode>> {
    walked.deps = Some(Deps::default());
    let none: Arc<[Dep]>;
    let (found, above) = match parent(root, path, walked) {
        Some((dir, above)) => {
            let name = &path[path.rfind('/').map_or(0, |i| i + 1)..];
            let found = dir.lookup_walked(name, follow_times, Some(walked));
            (found, above)
        }
        None => {
            none = Arc::new([]);
            (root.lookup_walked(path, follow_times, Some(walked)), none)
        }
    };
    match &found {
        Ok(inode) => store_found(Some(seen), root, key, inode, walked, &above),
        Err(FsError::EntryNotFound) => store_absent(seen, root, key, walked, &above),
        Err(_) => {}
    }
    found
}

/// Whether `path` from `root` is a remembered miss.
///
/// A miss recorded for another root is not this root's, and a name that
/// was created since is not a miss either: its entry was dropped then.
pub fn is_absent(root: &Arc<dyn INode>, path: &str) -> bool {
    let mut c = CACHE.lock();
    if let Some(stale) = c.current() {
        drop(c);
        drop(stale);
        return false;
    }
    match c.map.get(path) {
        Some(Slot::Absent { root: cached }) => Arc::ptr_eq(cached, root),
        _ => false,
    }
}

/// Keeps what `path` leads to from `root`, and `walked`, where the walk to
/// it ended, unless it is another file to each process.
///
/// Publishes into whatever epoch is current. Lookups call [`remember`], which
/// publishes only into the epoch the walk started in; a test calls this.
#[cfg(test)]
pub fn put(root: &Arc<dyn INode>, path: &str, inode: &Arc<dyn INode>, walked: &Walked) {
    store_found(None, root, path, inode, walked, &[]);
}

/// Keeps what `path` leads to from `root`, and `walked`, where the walk to
/// it ended, but only if `seen` is still the epoch.
///
/// `seen` is the epoch from before the walk. A name created or removed while
/// the walk ran has bumped it, and publishing the walk's answer would record
/// a file that is no longer there — or, for a miss, a file that now is.
#[cfg(test)]
pub fn remember(
    seen: u64,
    root: &Arc<dyn INode>,
    path: &str,
    inode: &Arc<dyn INode>,
    walked: &Walked,
) {
    store_found(Some(seen), root, path, inode, walked, &[]);
}

/// Remember that `path` from `root` names nothing, on the same terms as
/// [`remember`]: not across a namespace change, and not for a walk whose
/// answer belongs to one process.
#[cfg(test)]
pub fn note_absent(seen: u64, root: &Arc<dyn INode>, path: &str, walked: &Walked) {
    store_absent(seen, root, path, walked, &[]);
}

/// [`note_absent`], for a walk that went on from a directory whose own walk
/// looked `above` up.
fn store_absent(seen: u64, root: &Arc<dyn INode>, path: &str, walked: &Walked, above: &[Dep]) {
    if path.is_empty() || walked.jumped || walked.top() == Some("proc") {
        return;
    }
    if on_cgroupfs(walked, None) || on_fuse(walked, None) || through_fscrypt(walked) {
        return;
    }
    // A miss keeps no gates to ask each walker again, as a found entry does,
    // and `is_absent` is asked before the walk: one behind a directory not
    // everybody may search would answer `ENOENT` to a walker the directory
    // refuses (`EACCES`), telling it what the directory holds.
    if !walked.gates.is_empty() {
        return;
    }
    // A walk that did not say what it looked up could never be dropped.
    let Some(deps) = walked.deps.as_ref() else {
        return;
    };
    let (c, stale) = admit(Some(seen));
    let deps = above.iter().copied().chain(hashed(deps));
    let replaced = c.map(|mut c| c.insert(path, Slot::Absent { root: root.clone() }, deps));
    // The guard is gone (dropped inside the `map`): now what it guarded.
    drop(stale);
    drop(replaced);
}

/// The lock, ready for an insert, or nothing when `seen` is already stale;
/// beside it, what was emptied out of the cache on the way, which the
/// caller drops only after the guard (see [`Stale`]).
///
/// `None` for `seen` is the test `put`: it publishes into whatever epoch is
/// current. `Some` publishes only into that epoch, so a mutation during the
/// walk is not recorded as the truth after it.
fn admit(seen: Option<u64>) -> (Option<lock::MutexGuard<'static, Inner>>, Option<Stale>) {
    let mut c = CACHE.lock();
    let mut stale = c.current();
    if seen.is_some_and(|seen| seen != EPOCH.load(Ordering::Acquire)) {
        drop(c);
        return (None, stale);
    }
    // Full: drop everything rather than tracking recency — refill is one
    // miss per path and the storm patterns are bursty anyway. The index
    // keeps paths of entries long gone, so it has a bound of its own.
    // (Just emptied by `current`, it cannot be full: `stale` is free.)
    if stale.is_none() && (c.map.len() >= MAX_ENTRIES || c.indexed >= MAX_ENTRIES * 16) {
        let clears = c.clears;
        stale = Some(c.clear(clears));
    }
    (Some(c), stale)
}

impl Inner {
    /// `slot` for `path`, found by looking `deps` up. The entry it replaced
    /// comes back, to be dropped with the lock let go (see [`Stale`]).
    ///
    /// It allocates the path once and nothing for the names: a `stat` of a
    /// new file stores a walk of every component of its path, and a copy of
    /// the path and of each name for each of them made such a `stat` ~12 %
    /// slower than before the index (#3138).
    #[must_use]
    fn insert(&mut self, path: &str, slot: Slot, deps: impl Iterator<Item = Dep>) -> Option<Slot> {
        let path: Arc<str> = Arc::from(path);
        for dep in deps {
            match self.by_dep.entry(dep) {
                MapEntry::Occupied(mut e) => e.get_mut().push(path.clone()),
                MapEntry::Vacant(e) => {
                    e.insert(Paths::One(path.clone()));
                }
            }
            self.indexed += 1;
        }
        self.map.insert(path, slot)
    }
}

/// Whether a walk went through a cgroup filesystem, or ends on one: its
/// files are made per lookup, and come and go with the controllers.
///
/// tracefs's too, when it is mounted somewhere a walk caches: its files come
/// and go with the probes.
fn on_cgroupfs(walked: &Walked, inode: Option<&Arc<dyn INode>>) -> bool {
    use super::cgroupfs::{any_mounted, is_cgroup_dev};
    use super::tracefs::{is_tracefs_dev, mounted_elsewhere};
    let (cg, tr) = (any_mounted(), mounted_elsewhere());
    if !cg && !tr {
        return false;
    }
    let made_per_lookup = |dev: usize| (cg && is_cgroup_dev(dev)) || (tr && is_tracefs_dev(dev));
    walked
        .deps
        .as_ref()
        .is_some_and(|d| d.iter().any(|(dev, _, _)| made_per_lookup(dev)))
        || inode
            .and_then(|i| i.walk_metadata().ok())
            .is_some_and(|m| made_per_lookup(m.dev))
}

/// Whether a walk went through a FUSE mount, or ends on one: only its
/// server knows its names, and for how long they hold (`entry_valid`).
fn on_fuse(walked: &Walked, inode: Option<&Arc<dyn INode>>) -> bool {
    if !super::fuse::any_mounted() {
        return false;
    }
    walked.deps.as_ref().is_some_and(|d| {
        d.iter()
            .any(|(dev, _, _)| super::fuse::conn::is_fuse_dev(dev))
    }) || inode.is_some_and(super::fuse::is_fuse_inode)
}

/// A walk through an ext4 that encrypts: a name there means something
/// else once a key comes or goes, by an ioctl or by a keyring the key
/// service changes (`fscrypt_d_revalidate`), so it is not kept.
fn through_fscrypt(walked: &Walked) -> bool {
    walked
        .deps
        .as_ref()
        .is_some_and(|d| d.iter().any(|(dev, _, _)| super::ext4_mount::encrypts(dev)))
}

fn store_found(
    seen: Option<u64>,
    root: &Arc<dyn INode>,
    path: &str,
    inode: &Arc<dyn INode>,
    walked: &Walked,
    above: &[Dep],
) {
    if walked.jumped || walked.top() == Some("proc") {
        return;
    }
    if on_fuse(walked, Some(inode)) || on_cgroupfs(walked, Some(inode)) || through_fscrypt(walked) {
        return;
    }
    // A walk that did not say what it looked up could never be dropped;
    // only the test `put` (no `seen`) stores one, with nothing to drop it
    // but `invalidate`.
    let none = Deps::default();
    let deps = match (&walked.deps, seen) {
        (Some(deps), _) => deps,
        (None, None) => &none,
        (None, Some(_)) => return,
    };
    let deps: Arc<[Dep]> = above.iter().copied().chain(hashed(deps)).collect();
    let (c, stale) = admit(seen);
    let replaced = c.map(|mut c| {
        let name = (!walked.is_at(path)).then(|| walked.path());
        let slot = Slot::Found(Entry {
            inode: inode.clone(),
            root: root.clone(),
            name,
            gates: walked.gates.clone(),
            deps: deps.clone(),
        });
        c.insert(path, slot, deps.iter().copied())
    });
    // The guard is gone (dropped inside the `map`): now what it guarded.
    drop(stale);
    drop(replaced);
}

/// Serialises the tests that assert about the process-wide cache.
#[cfg(test)]
pub(crate) mod test_globals {
    extern crate std;

    /// `EPOCH` and `CACHE` belong to the process, and every test of this
    /// module either invalidates them or asserts what they hold. Two of them
    /// at once see each other: a round another test invalidated proves
    /// nothing, and when every round is interrupted the test has nothing
    /// left to assert and says so by failing.
    static LOCK: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());

    /// Take it. A test that panics while holding it poisons the lock; that is
    /// not a failure for the tests that follow, so step over the poison.
    pub(crate) fn lock() -> self::std::sync::MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod absent_gate_tests;
#[cfg(test)]
mod epoch_tests;
#[cfg(test)]
mod parent_tests;

#[cfg(test)]
mod key_tests {
    use super::*;

    /// The index keys a name by a hash of it in lower case, with nothing
    /// allocated: `FOO` on FAT is the `foo` an `unlink("foo")` removes, in
    /// ASCII and outside it.
    #[test]
    fn a_name_and_its_case_are_one_key() {
        assert_eq!(dep(1, 2, "Eb_000001"), dep(1, 2, "eb_000001"));
        assert_eq!(dep(1, 2, "ÁRBOL"), dep(1, 2, "árbol"));
        assert_ne!(dep(1, 2, "a"), dep(1, 2, "b"));
        assert_ne!(dep(1, 2, "a"), dep(1, 3, "a"));
        assert_ne!(dep(1, 2, "ab"), dep(1, 2, "a"));
    }

    #[test]
    fn one_path_needs_no_list_and_a_second_makes_one() {
        let mut p = Paths::One(Arc::from("/a"));
        assert_eq!(p.as_slice().len(), 1);
        p.push(Arc::from("/b"));
        p.push(Arc::from("/c"));
        let got: Vec<&str> = p.as_slice().iter().map(|s| &**s).collect();
        assert_eq!(got, ["/a", "/b", "/c"]);
    }

    #[test]
    fn deps_give_back_each_lookup_in_order() {
        let mut d = Deps::default();
        d.push(1, 2, "mnt");
        d.push(1, 7, "");
        d.push(3, 4, "eb_000001");
        let got: Vec<(usize, usize, &str)> = d.iter().collect();
        assert_eq!(got, [(1, 2, "mnt"), (1, 7, ""), (3, 4, "eb_000001")]);
        assert_eq!(d.len(), 3);
    }
}
