//! What an open file knows for `inotify`: its inode's key and its
//! directory's, taken when it was opened by name, so that a read, a write
//! or the last close can tell both without looking anything up
//! (`fsnotify_parent` reports to the parent of the dentry the file was
//! opened through).

use super::*;
use crate::fs::inotify::{registry, WatchKey, What, IN_CLOSE_NOWRITE, IN_CLOSE_WRITE, IN_ISDIR};
use crate::fs::FileDesc;
use crate::process::ProcessExt;

/// The keys an open file reports events under.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileWatch {
    /// Its inode's.
    pub key: WatchKey,
    /// The directory it was opened in, if it was opened by name.
    pub parent: Option<WatchKey>,
    /// Whether it is a directory (`IN_ISDIR`).
    pub is_dir: bool,
    /// `parent` is to be found from the file's path, by the process that
    /// reports the first event: an open pays nothing for it while no watch
    /// exists anywhere.
    pub resolve_parent: bool,
}

/// The key of the directory `path` names, as the current process reaches
/// it.
fn parent_of(path: &str) -> Option<WatchKey> {
    let dir = match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => return None,
    };
    let thread = kernel_hal::thread::get_current_thread()?
        .downcast::<zircon_object::task::Thread>()
        .ok()?;
    let proc = thread.proc().clone();
    let lp = proc.try_linux()?;
    let inode = lp.lookup_inode_at(FileDesc::CWD, dir, true).ok()?;
    registry::key_of(&*inode)
}

impl File {
    /// Records the keys for this file's events (done by `openat`).
    pub fn set_watch(&self, watch: FileWatch) {
        *self.watch.lock() = Some(watch);
    }

    /// Reports `mask` (`IN_ACCESS`, `IN_MODIFY`, `IN_ATTRIB`, `IN_OPEN`...)
    /// to the watches on this file and on its directory.
    pub fn watch_event(&self, mask: u32) {
        if !registry::active() {
            return;
        }
        let inode = self.inner.read().inode.clone();
        self.report(&*inode, mask);
    }

    /// This file's keys, its directory's found now if it was left for later.
    fn keys(&self) -> Option<FileWatch> {
        let mut w = (*self.watch.lock())?;
        if w.resolve_parent {
            w.parent = parent_of(&self.path);
            w.resolve_parent = false;
            *self.watch.lock() = Some(w);
        }
        Some(w)
    }

    /// `IN_CREATE` in the directory, for the file an `open` just made.
    pub fn watch_created(&self) {
        if !registry::active() {
            return;
        }
        if let Some(parent) = self.keys().and_then(|w| w.parent) {
            let name = self.path.rsplit('/').next().unwrap_or("");
            registry::notify(
                parent,
                What {
                    mask: crate::fs::inotify::IN_CREATE,
                    name: Some(name),
                    ..Default::default()
                },
            );
        }
    }

    fn report(&self, inode: &dyn INode, mask: u32) {
        let Some(w) = self.keys() else {
            return;
        };
        let mask = mask | if w.is_dir { IN_ISDIR } else { 0 };
        // The directory first, as `fsnotify_parent` reports it.
        if let Some(parent) = w.parent.filter(|p| *p != w.key) {
            let unlinked = inode.metadata().map(|m| m.nlinks == 0).unwrap_or(false);
            let name = self.path.rsplit('/').next().unwrap_or("");
            registry::notify(
                parent,
                What {
                    mask,
                    name: Some(name),
                    cookie: 0,
                    unlinked,
                },
            );
        }
        registry::notify(
            w.key,
            What {
                mask,
                ..Default::default()
            },
        );
    }

    /// The last close: its `IN_CLOSE_WRITE` or `IN_CLOSE_NOWRITE`
    /// (`fsnotify_close`), and the inode has one open file fewer.
    pub(super) fn watch_closed(&mut self) {
        let Some(key) = self.watch.get_mut().map(|w| w.key) else {
            return;
        };
        self.closed_event();
        registry::closed(key);
    }

    fn closed_event(&mut self) {
        if !registry::active() {
            return;
        }
        let inner = self.inner.get_mut();
        let mask = if inner.flags.writable() {
            IN_CLOSE_WRITE
        } else {
            IN_CLOSE_NOWRITE
        };
        let inode = inner.inode.clone();
        self.report(&*inode, mask);
    }
}
