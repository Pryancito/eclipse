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
    /// A regular file (fanotify reports open files of these and of
    /// directories only).
    pub is_reg: bool,
    /// Opened for writing: what the inode's writers count (and the last
    /// close reports as `IN_CLOSE_WRITE`).
    pub writes: bool,
    /// Reports nothing (`FMODE_NONOTIFY`): a file fanotify opened for a
    /// listener. It still keeps its inode open.
    pub silent: bool,
    /// Opened by `execve` (`__FMODE_EXEC`): its open is also
    /// `FAN_OPEN_EXEC`.
    pub exec: bool,
    /// Its `IN_OPEN` waits for fanotify's permission listeners.
    pub open_pending: bool,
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
        self.report(&inode, mask, 0);
    }

    /// [`Self::watch_event`] with bits only fanotify has (`FAN_OPEN_EXEC`)
    /// in the same event.
    pub fn watch_event_with(&self, mask: u32, fanotify_only: u32) {
        if !registry::active() {
            return;
        }
        let inode = self.inner.read().inode.clone();
        self.report(&inode, mask, fanotify_only);
    }

    /// Reports `mask` to fanotify alone (`FAN_OPEN_EXEC`, which inotify
    /// has no bit for).
    pub fn fanotify_event(&self, mask: u32) {
        if !crate::fs::fanotify::marks::active() {
            return;
        }
        let inode = self.inner.read().inode.clone();
        if let Some(w) = self.keys() {
            self.fanotify_report(&inode, &w, mask);
        }
    }

    /// What fanotify is told of `mask` on this file.
    fn fanotify_report(&self, inode: &Arc<dyn INode>, w: &FileWatch, mask: u32) {
        use crate::fs::fanotify::{fsnotify, Obj, Source, Target};
        if !crate::fs::fanotify::marks::active() || w.silent {
            return;
        }
        let target = Target {
            inode: inode.clone(),
            path: self.path.clone(),
            key: w.key,
            mount: crate::fs::mount_id_of(inode),
        };
        let name = self.name_now(w);
        fsnotify(Source::Child {
            obj: Obj {
                key: w.key,
                is_dir: w.is_dir,
                reg_or_dir: w.is_dir || w.is_reg,
                target: Some(&target),
            },
            parent: w.parent,
            name: &name,
            mask: mask & !IN_ISDIR,
        });
    }

    /// A permission event for this file (`FAN_OPEN_PERM`,
    /// `FAN_ACCESS_PERM`, `FAN_OPEN_EXEC_PERM`): what the access is told.
    pub async fn fanotify_perm(&self, mask: u32) -> LxResult<()> {
        use crate::fs::fanotify::{fsnotify_perm, Obj, Source, Target};
        if !crate::fs::fanotify::marks::perm_active() {
            return Ok(());
        }
        let Some(w) = self.keys() else {
            return Ok(());
        };
        if w.silent {
            return Ok(());
        }
        let inode = self.inner.read().inode.clone();
        let target = Target {
            inode: inode.clone(),
            path: self.path.clone(),
            key: w.key,
            mount: crate::fs::mount_id_of(&inode),
        };
        let name = self.name_now(&w);
        fsnotify_perm(Source::Child {
            obj: Obj {
                key: w.key,
                is_dir: w.is_dir,
                reg_or_dir: w.is_dir || w.is_reg,
                target: Some(&target),
            },
            parent: w.parent,
            name: &name,
            mask,
        })
        .await
    }

    /// Whether `execve` opened this file.
    pub fn watch_is_exec(&self) -> bool {
        self.watch.lock().as_ref().is_some_and(|w| w.exec)
    }

    /// Whether the open's own event was left for later, which this
    /// answers once.
    pub fn watch_take_open_pending(&self) -> bool {
        self.watch
            .lock()
            .as_mut()
            .is_some_and(|w| core::mem::take(&mut w.open_pending))
    }

    /// Marks the file as `execve`'s (`__FMODE_EXEC`).
    pub fn watch_mark_exec(&self) {
        if let Some(w) = self.watch.lock().as_mut() {
            w.exec = true;
        }
    }

    /// Never reports anything again: a file whose open was refused.
    pub fn watch_silence(&self) {
        if let Some(w) = self.watch.lock().as_mut() {
            w.silent = true;
        }
    }

    /// This file's keys, its directory's found now if it was left for later.
    fn keys(&self) -> Option<FileWatch> {
        let mut w = (*self.watch.lock())?;
        if w.resolve_parent {
            w.parent = parent_of(&self.path);
            w.resolve_parent = false;
            *self.watch.lock() = Some(w);
        }
        if let Some((parent, _)) = registry::renamed_to(w.key) {
            w.parent = parent;
        }
        Some(w)
    }

    /// The name the file has in its directory now: the one it was opened
    /// by, unless a `rename` moved it since (the dentry's name).
    fn name_now(&self, w: &FileWatch) -> String {
        match registry::renamed_to(w.key) {
            Some((_, name)) => name,
            None => String::from(self.path.rsplit('/').next().unwrap_or("")),
        }
    }

    /// `IN_CREATE` in the directory, for the file an `open` just made.
    pub fn watch_created(&self) {
        if !registry::active() {
            return;
        }
        let Some(w) = self.keys() else { return };
        if w.silent {
            return;
        }
        if let Some(parent) = w.parent {
            let name = self.name_now(&w);
            let name = name.as_str();
            if crate::fs::fanotify::marks::active() {
                use crate::fs::fanotify::{fsnotify, Obj, Source};
                fsnotify(Source::Dirent {
                    dir: parent,
                    name,
                    child: Obj {
                        key: w.key,
                        is_dir: w.is_dir,
                        reg_or_dir: w.is_dir || w.is_reg,
                        target: None,
                    },
                    mask: crate::fs::fanotify::FAN_CREATE,
                    moved: None,
                });
            }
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

    fn report(&self, inode: &Arc<dyn INode>, mask: u32, fanotify_only: u32) {
        let Some(w) = self.keys() else {
            return;
        };
        if w.silent {
            return;
        }
        self.fanotify_report(inode, &w, mask | fanotify_only);
        let mask = mask | if w.is_dir { IN_ISDIR } else { 0 };
        // The directory first, as `fsnotify_parent` reports it.
        if let Some(parent) = w.parent.filter(|p| *p != w.key) {
            let unlinked = inode.metadata().map(|m| m.nlinks == 0).unwrap_or(false);
            let name = self.name_now(&w);
            registry::notify(
                parent,
                What {
                    mask,
                    name: Some(&name),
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
        // The real file under an overlay's is opened, read and closed too.
        if let Some(real) = inode.notify_backing() {
            registry::inode_event(&*real, mask);
        }
    }

    /// The last close: its `IN_CLOSE_WRITE` or `IN_CLOSE_NOWRITE`
    /// (`fsnotify_close`), and the inode has one open file fewer.
    pub(super) fn watch_closed(&mut self) {
        let Some((key, writes)) = self.watch.get_mut().map(|w| (w.key, w.writes)) else {
            return;
        };
        self.closed_event();
        registry::closed(key, writes);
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
        self.report(&inode, mask, 0);
    }
}
