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
use alloc::string::String;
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
        || crate::fs::fanotify::marks::active()
        || crate::fs::dnotify::active()
}

/// Whether any inotify watch exists (fanotify's marks aside).
fn inotify_active() -> bool {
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
    // dnotify hears of the same events, on the same inodes.
    crate::fs::dnotify::event(key, crate::fs::dnotify::from_inotify(what.mask));
    if !inotify_active() {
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
        crate::fs::fanotify::fsnotify(crate::fs::fanotify::Source::Inode {
            obj: crate::fs::fanotify::Obj::of(inode, key, None),
            mask,
        });
        notify(
            key,
            What {
                mask: mask | isdir,
                ..Default::default()
            },
        );
    }
}

/// An event its directory `parent` reports of `inode` by `name`
/// (`fsnotify_parent`, one level up only), and `inode` reports itself.
pub fn file_event(inode: &dyn INode, parent: Option<WatchKey>, name: &str, mask: u32) {
    if !active() {
        return;
    }
    let isdir = if is_dir(inode) { super::IN_ISDIR } else { 0 };
    let unlinked = inode.metadata().map(|m| m.nlinks == 0).unwrap_or(false);
    let key = key_of(inode);
    if let Some(k) = key {
        crate::fs::fanotify::fsnotify(crate::fs::fanotify::Source::Child {
            obj: crate::fs::fanotify::Obj::of(inode, k, None),
            parent,
            name,
            mask,
        });
    }
    // The directory first, then the inode, as `fsnotify_parent` and then
    // `fsnotify` report them (gVisor `NestedWatches`).
    if let Some(parent) = parent.filter(|p| Some(*p) != key) {
        notify(
            parent,
            What {
                mask: mask | isdir,
                name: Some(name),
                cookie: 0,
                unlinked,
            },
        );
    }
    if let Some(key) = key {
        notify(
            key,
            What {
                mask: mask | isdir,
                ..Default::default()
            },
        );
    }
}

/// `inode` lost its last name: `IN_DELETE_SELF`, then every watch on it
/// goes with `IN_IGNORED` (`fsnotify_inoderemove`).
pub fn inode_removed(key: WatchKey, dir: bool) {
    if !active() {
        return;
    }
    crate::fs::fanotify::inode_removed(key, dir);
    for (inst, wd) in targets(key) {
        inst.deliver(
            wd,
            &What {
                mask: super::IN_DELETE_SELF,
                ..Default::default()
            },
        );
        inst.drop_watch(wd);
    }
}

/// The filesystem of device `dev` was unmounted: every watch on one of
/// its inodes hears `IN_UNMOUNT` and goes with `IN_IGNORED`
/// (`fsnotify_unmount_inodes`).
pub fn unmounted(dev: usize) {
    if !inotify_active() {
        return;
    }
    let keys: Vec<WatchKey> = WATCHES
        .lock()
        .range((dev, 0)..=(dev, usize::MAX))
        .map(|(k, _)| *k)
        .collect();
    for key in keys {
        for (inst, wd) in targets(key) {
            inst.deliver(
                wd,
                &What {
                    mask: super::IN_UNMOUNT,
                    ..Default::default()
                },
            );
            inst.drop_watch(wd);
        }
    }
}

/// How many open files each inode has, in shards: an inode that lost its
/// last name says `IN_DELETE_SELF` only once the last of them closes, as
/// Linux's does when it is finally evicted (gVisor `ExcludeUnlink`,
/// `RmdirWithOpenDirFdDefersDeleteSelfUntilClose`). Every `open` by name
/// counts here, watches or not: a file opened before the watch was made
/// keeps the inode just the same.
const SHARDS: usize = 16;
/// Each inode's open files, and how many of them write.
static OPEN: [Mutex<BTreeMap<WatchKey, (u32, u32)>>; SHARDS] =
    [const { Mutex::new(BTreeMap::new()) }; SHARDS];
/// Inodes with no name left and a file still open on them, and whether
/// each is a directory.
static DOOMED: Mutex<BTreeMap<WatchKey, bool>> = Mutex::new(BTreeMap::new());

fn shard(key: WatchKey) -> &'static Mutex<BTreeMap<WatchKey, (u32, u32)>> {
    &OPEN[(key.0 ^ key.1.wrapping_mul(0x9e37_79b9)) % SHARDS]
}

/// Open inodes a `rename` moved since: their directory and name now,
/// which their open files report under (`d_name` of the dentry).
static RENAMED: Mutex<BTreeMap<WatchKey, (Option<WatchKey>, String)>> = Mutex::new(BTreeMap::new());
/// How many entries [`RENAMED`] has, so the usual case takes no lock.
static RENAMED_COUNT: AtomicU32 = AtomicU32::new(0);

/// `key` is now `name` in `parent`: remembered while a file is open on it.
pub fn renamed(key: WatchKey, parent: Option<WatchKey>, name: &str) {
    if !shard(key).lock().contains_key(&key) {
        return;
    }
    if RENAMED
        .lock()
        .insert(key, (parent, String::from(name)))
        .is_none()
    {
        RENAMED_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Where a `rename` moved the open inode `key`, if one did.
pub fn renamed_to(key: WatchKey) -> Option<(Option<WatchKey>, String)> {
    if RENAMED_COUNT.load(Ordering::Relaxed) == 0 {
        return None;
    }
    RENAMED.lock().get(&key).cloned()
}

fn forget_rename(key: WatchKey) {
    if RENAMED_COUNT.load(Ordering::Relaxed) != 0 && RENAMED.lock().remove(&key).is_some() {
        RENAMED_COUNT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A file was opened on `key`, for writing if `writes`.
pub fn opened(key: WatchKey, writes: bool) {
    let mut map = shard(key).lock();
    let e = map.entry(key).or_insert((0, 0));
    e.0 += 1;
    e.1 += writes as u32;
}

/// Whether any file is open on `key`.
pub fn is_open(key: WatchKey) -> bool {
    shard(key).lock().contains_key(&key)
}

/// Whether a file open for writing is on `key` (`inode_is_open_for_write`).
pub fn open_for_write(key: WatchKey) -> bool {
    shard(key).lock().get(&key).is_some_and(|e| e.1 > 0)
}

/// A file on `key` closed: the deferred `IN_DELETE_SELF` if it was the
/// last and the inode has no name left.
pub fn closed(key: WatchKey, writes: bool) {
    let last = {
        let mut map = shard(key).lock();
        match map.get_mut(&key) {
            Some(n) if n.0 > 1 => {
                n.0 -= 1;
                n.1 = n.1.saturating_sub(writes as u32);
                false
            }
            Some(_) => {
                map.remove(&key);
                true
            }
            None => false,
        }
    };
    if last {
        forget_rename(key);
        if let Some(dir) = DOOMED.lock().remove(&key) {
            inode_removed(key, dir);
        }
    }
}

/// `key` lost its last name: `IN_DELETE_SELF` now, or at the last close of
/// a file still open on it.
pub fn last_name_gone(key: WatchKey, dir: bool) {
    if shard(key).lock().contains_key(&key) {
        DOOMED.lock().insert(key, dir);
    } else {
        inode_removed(key, dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deferral: no `IN_DELETE_SELF` while a file is open on the
    /// inode, and it comes with the last close.
    #[test]
    fn a_nameless_inode_goes_with_its_last_open_file() {
        let key = (0x7e57, 41);
        opened(key, false);
        opened(key, true);
        assert!(open_for_write(key));
        last_name_gone(key, false);
        assert!(DOOMED.lock().contains_key(&key));
        closed(key, true);
        assert!(!open_for_write(key));
        assert!(DOOMED.lock().contains_key(&key));
        closed(key, false);
        assert!(!DOOMED.lock().contains_key(&key));
        assert!(!shard(key).lock().contains_key(&key));
        // With nothing open, at once.
        last_name_gone(key, false);
        assert!(!DOOMED.lock().contains_key(&key));
    }
}
