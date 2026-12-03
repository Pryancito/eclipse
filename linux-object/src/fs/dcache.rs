//! Maps a fully-resolved absolute path (symlinks followed) to its final inode
//! and what that inode is named — or to the fact that the path names nothing.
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
//! Coherence is a single global epoch: every namespace-mutating operation
//! (unlink/rename/mkdir/mknod/symlink/link, mount/umount, `O_CREAT` opens,
//! unix-socket binds — see `dcache_invalidate` call sites in linux-syscall)
//! bumps it, and a bumped epoch empties the cache on the next touch. Coarse,
//! but mutations are rare next to the lookup storms this exists for (a desktop
//! session start does thousands of absolute open/stat calls over immutable
//! library/config paths), and correctness never depends on fine-grained
//! invalidation.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use hashbrown::HashMap;
use lock::Mutex;
use rcore_fs::vfs::{INode, Walked};

/// Generation counter; see module doc.
static EPOCH: AtomicU64 = AtomicU64::new(0);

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
    /// Epoch the map contents belong to; a mismatch clears the map.
    epoch: u64,
    map: HashMap<String, Slot>,
}

lazy_static::lazy_static! {
    static ref CACHE: Mutex<Inner> = Mutex::new(Inner {
        epoch: 0,
        map: HashMap::new(),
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

/// Invalidate every cached path (a namespace mutation happened).
pub fn invalidate() {
    EPOCH.fetch_add(1, Ordering::Release);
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
        let keys: Vec<String> = c
            .map
            .iter()
            .filter(|(_, slot)| match slot {
                Slot::Found(e) => which(&e.inode) || e.gates.iter().any(|g| which(g)),
                Slot::Absent { .. } => false,
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.iter().filter_map(|k| c.map.remove(k)).collect()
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
    let now = EPOCH.load(Ordering::Acquire);
    if c.epoch != now {
        c.map.clear();
        c.epoch = now;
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
        walked.set(entry.name.as_deref().unwrap_or(path));
        return Some(inode);
    }
    // Asked with the cache let go: a file system's `metadata` takes its own
    // locks. A gate that refuses is the walk's to report, where it stops.
    let (name, gates) = (entry.name.clone(), entry.gates.clone());
    drop(c);
    for gate in &gates {
        walked.may_look_in(gate, &gate.metadata().ok()?).ok()?;
    }
    walked.set(name.as_deref().unwrap_or(path));
    Some(inode)
}

/// Whether `path` from `root` is a remembered miss.
///
/// A miss recorded for another root is not this root's, and a namespace
/// change since the entry was stored is not a miss either: the map is
/// dropped and the caller walks.
pub fn is_absent(root: &Arc<dyn INode>, path: &str) -> bool {
    let mut c = CACHE.lock();
    let now = EPOCH.load(Ordering::Acquire);
    if c.epoch != now {
        c.map.clear();
        c.epoch = now;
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
    store_found(None, root, path, inode, walked);
}

/// Keeps what `path` leads to from `root`, and `walked`, where the walk to
/// it ended, but only if `seen` is still the epoch.
///
/// `seen` is the epoch from before the walk. A name created or removed while
/// the walk ran has bumped it, and publishing the walk's answer would record
/// a file that is no longer there — or, for a miss, a file that now is.
pub fn remember(
    seen: u64,
    root: &Arc<dyn INode>,
    path: &str,
    inode: &Arc<dyn INode>,
    walked: &Walked,
) {
    store_found(Some(seen), root, path, inode, walked);
}

/// Remember that `path` from `root` names nothing, on the same terms as
/// [`remember`]: not across a namespace change, and not for a walk whose
/// answer belongs to one process.
pub fn note_absent(seen: u64, root: &Arc<dyn INode>, path: &str, walked: &Walked) {
    if path.is_empty() || walked.jumped || walked.names.first().is_some_and(|top| top == "proc") {
        return;
    }
    let Some(mut c) = admit(Some(seen)) else {
        return;
    };
    c.map
        .insert(String::from(path), Slot::Absent { root: root.clone() });
}

/// The lock, ready for an insert, or nothing when `seen` is already stale.
///
/// `None` for `seen` is the test `put`: it publishes into whatever epoch is
/// current. `Some` publishes only into that epoch, so a mutation during the
/// walk is not recorded as the truth after it.
fn admit(seen: Option<u64>) -> Option<lock::MutexGuard<'static, Inner>> {
    let mut c = CACHE.lock();
    let now = EPOCH.load(Ordering::Acquire);
    if c.epoch != now {
        c.map.clear();
        c.epoch = now;
    }
    if seen.is_some_and(|seen| seen != now) {
        return None;
    }
    if c.map.len() >= MAX_ENTRIES {
        // Full: drop everything rather than tracking recency — refill is
        // one miss per path and the storm patterns are bursty anyway.
        c.map.clear();
    }
    Some(c)
}

fn store_found(
    seen: Option<u64>,
    root: &Arc<dyn INode>,
    path: &str,
    inode: &Arc<dyn INode>,
    walked: &Walked,
) {
    if walked.jumped || walked.names.first().is_some_and(|top| top == "proc") {
        return;
    }
    let Some(mut c) = admit(seen) else {
        return;
    };
    let name = walked.path();
    let name = (name != path).then_some(name);
    c.map.insert(
        String::from(path),
        Slot::Found(Entry {
            inode: inode.clone(),
            root: root.clone(),
            name,
            gates: walked.gates.clone(),
        }),
    );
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
mod epoch_tests;
