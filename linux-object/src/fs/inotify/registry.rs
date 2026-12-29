//! Which inotify instances watch which inode, machine-wide, and the calls
//! the rest of the kernel makes to tell them something happened
//! (`fsnotify`).
//!
//! A watch is on an inode, not on a path: `(st_dev, st_ino)` names it, so
//! two hard links share one watch (gVisor `HardlinksReuseSameWatch`) and a
//! renamed file keeps its watch. Nothing is looked up while no watch exists
//! anywhere: [`active`] is one relaxed load, and every hook asks it first.

use super::Inotify;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use lock::Mutex;
use rcore_fs::vfs::{FileType, INode};

/// An inode as watches name it: its device and inode numbers.
pub type WatchKey = (usize, usize);

/// One instance's watch on one inode.
struct Entry {
    /// The instance, by address: what [`forget_instance`] matches on once
    /// the instance can no longer be upgraded.
    id: usize,
    inst: Weak<Inotify>,
    wd: i32,
}

/// Every watch on the machine, by inode.
static WATCHES: Mutex<BTreeMap<WatchKey, Vec<Entry>>> = Mutex::new(BTreeMap::new());
/// How many entries [`WATCHES`] holds: zero is what lets every hook skip.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// The last rename cookie handed out (`inotify_get_cookie`), never 0.
static COOKIE: AtomicU32 = AtomicU32::new(0);

/// Whether any watch exists: hooks that would have to look something up
/// to report an event ask this first.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed) != 0
}

/// The key of `inode`, if it can say what it is.
pub fn key_of(inode: &dyn INode) -> Option<WatchKey> {
    inode.metadata().ok().map(|m| (m.dev, m.inode))
}

/// Whether `inode` is a directory, for `IN_ISDIR`.
pub fn is_dir(inode: &dyn INode) -> bool {
    inode
        .metadata()
        .map(|m| m.type_ == FileType::Dir)
        .unwrap_or(false)
}

/// A cookie that ties an `IN_MOVED_FROM` to its `IN_MOVED_TO`.
pub fn new_cookie() -> u32 {
    loop {
        let c = COOKIE.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if c != 0 {
            return c;
        }
    }
}

pub(super) fn add(key: WatchKey, inst: &Arc<Inotify>, wd: i32) {
    let mut all = WATCHES.lock();
    all.entry(key).or_default().push(Entry {
        id: Arc::as_ptr(inst) as usize,
        inst: Arc::downgrade(inst),
        wd,
    });
    ACTIVE.fetch_add(1, Ordering::Relaxed);
}

/// Takes watch `wd` of instance `id` off `key`.
pub(super) fn remove(key: WatchKey, id: usize, wd: i32) {
    let mut all = WATCHES.lock();
    if let Some(list) = all.get_mut(&key) {
        let before = list.len();
        list.retain(|e| !(e.id == id && e.wd == wd));
        ACTIVE.fetch_sub(before - list.len(), Ordering::Relaxed);
        if list.is_empty() {
            all.remove(&key);
        }
    }
}

/// Takes every watch of instance `id` off the machine (its last close).
pub(super) fn forget_instance(id: usize, keys: impl Iterator<Item = WatchKey>) {
    let mut all = WATCHES.lock();
    for key in keys {
        if let Some(list) = all.get_mut(&key) {
            let before = list.len();
            list.retain(|e| e.id != id);
            ACTIVE.fetch_sub(before - list.len(), Ordering::Relaxed);
            if list.is_empty() {
                all.remove(&key);
            }
        }
    }
}

/// The instances watching `key`, with their descriptors: copied out, so
/// that no instance's lock is ever taken under the registry's.
fn targets(key: WatchKey) -> Vec<(Arc<Inotify>, i32)> {
    let all = WATCHES.lock();
    all.get(&key)
        .map(|list| {
            list.iter()
                .filter_map(|e| Some((e.inst.upgrade()?, e.wd)))
                .collect()
        })
        .unwrap_or_default()
}

/// What happened, for [`notify`].
#[derive(Clone, Copy, Default)]
pub struct What<'a> {
    /// The event bits (`IN_*`), `IN_ISDIR` included when it applies.
    pub mask: u32,
    /// The child's name, for an event a directory reports of a child.
    pub name: Option<&'a str>,
    /// The rename cookie, or 0.
    pub cookie: u32,
    /// The child has no name left (`IN_EXCL_UNLINK` drops its events).
    pub unlinked: bool,
}

/// Tells every watch on `key` that `what` happened.
pub fn notify(key: WatchKey, what: What<'_>) {
    if !active() {
        return;
    }
    for (inst, wd) in targets(key) {
        inst.deliver(wd, &what);
    }
}

/// `inode` itself: `mask` with `IN_ISDIR` for a directory.
pub fn inode_event(inode: &dyn INode, mask: u32) {
    if !active() {
        return;
    }
    if let Some(key) = key_of(inode) {
        let isdir = if is_dir(inode) { super::IN_ISDIR } else { 0 };
        notify(key, What { mask: mask | isdir, ..Default::default() });
    }
}

/// An event `inode` reports on itself and its directory `parent` reports of
/// it by `name` (`fsnotify_parent`, one level up only).
pub fn file_event(inode: &dyn INode, parent: Option<WatchKey>, name: &str, mask: u32) {
    if !active() {
        return;
    }
    let isdir = if is_dir(inode) { super::IN_ISDIR } else { 0 };
    let unlinked = inode.metadata().map(|m| m.nlinks == 0).unwrap_or(false);
    if let Some(key) = key_of(inode) {
        notify(key, What { mask: mask | isdir, ..Default::default() });
    }
    if let Some(parent) = parent {
        if Some(parent) != key_of(inode) {
            notify(
                parent,
                What { mask: mask | isdir, name: Some(name), cookie: 0, unlinked },
            );
        }
    }
}

/// `inode` lost its last name: `IN_DELETE_SELF`, then every watch on it
/// goes with `IN_IGNORED` (`fsnotify_inoderemove`).
pub fn inode_removed(key: WatchKey) {
    if !active() {
        return;
    }
    for (inst, wd) in targets(key) {
        inst.deliver(wd, &What { mask: super::IN_DELETE_SELF, ..Default::default() });
        inst.drop_watch(wd);
    }
}
