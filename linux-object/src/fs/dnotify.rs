//! dnotify (`fcntl(F_NOTIFY)`, `fs/notify/dnotify/dnotify.c`): a directory
//! descriptor asks to be told, by a signal to its owner, when the
//! directory or one of its entries is used, changed, made, removed or
//! renamed. The events are inotify's ([`crate::fs::inotify::registry`]
//! hands each one here, by the inode it is reported on); the signal is the
//! descriptor's `F_SETSIG` one, sent by the system call layer's `send_sigio`.

use crate::fs::inotify::{self, WatchKey};
use crate::fs::FileLike;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use lock::Mutex;

pub const DN_ACCESS: u32 = 0x0000_0001;
pub const DN_MODIFY: u32 = 0x0000_0002;
pub const DN_CREATE: u32 = 0x0000_0004;
pub const DN_DELETE: u32 = 0x0000_0008;
pub const DN_RENAME: u32 = 0x0000_0010;
pub const DN_ATTRIB: u32 = 0x0000_0020;
pub const DN_MULTISHOT: u32 = 0x8000_0000;

/// What sends a descriptor's signal: `send_sigio(&filp->f_owner, fd,
/// POLL_MSG)`, which the system call layer keeps.
pub type Send = fn(&Arc<dyn FileLike>, i32);

struct Entry {
    file: Weak<dyn FileLike>,
    fd: i32,
    mask: u32,
}

static MARKS: Mutex<BTreeMap<WatchKey, Vec<Entry>>> = Mutex::new(BTreeMap::new());
static COUNT: AtomicUsize = AtomicUsize::new(0);
static SEND: Mutex<Option<Send>> = Mutex::new(None);

/// Whether any directory is watched.
pub fn active() -> bool {
    COUNT.load(Ordering::Relaxed) != 0
}

fn same(entry: &Weak<dyn FileLike>, file: &Arc<dyn FileLike>) -> bool {
    core::ptr::addr_eq(entry.as_ptr(), Arc::as_ptr(file))
}

/// `fcntl_dirnotify` once the descriptor is known to be `key`'s
/// directory: watch it for `arg` (replacing what this descriptor asked
/// before), or with no event in `arg` stop watching.
pub fn set(key: WatchKey, file: &Arc<dyn FileLike>, fd: i32, arg: u32, send: Send) {
    *SEND.lock() = Some(send);
    if arg & !DN_MULTISHOT == 0 {
        flush(file);
        return;
    }
    let mut all = MARKS.lock();
    let list = all.entry(key).or_default();
    if let Some(e) = list.iter_mut().find(|e| same(&e.file, file)) {
        e.mask = arg;
        e.fd = fd;
        return;
    }
    list.push(Entry {
        file: Arc::downgrade(file),
        fd,
        mask: arg,
    });
    COUNT.fetch_add(1, Ordering::Relaxed);
}

/// `dnotify_flush`: every watch `file` set goes.
pub fn flush(file: &Arc<dyn FileLike>) {
    if !active() {
        return;
    }
    let mut all = MARKS.lock();
    all.retain(|_, list| {
        let before = list.len();
        list.retain(|e| !same(&e.file, file));
        COUNT.fetch_sub(before - list.len(), Ordering::Relaxed);
        !list.is_empty()
    });
}

/// The dnotify events an inotify `mask` stands for (`convert_arg`, read
/// the other way).
pub fn from_inotify(mask: u32) -> u32 {
    let mut dn = 0;
    if mask & inotify::IN_ACCESS != 0 {
        dn |= DN_ACCESS;
    }
    if mask & inotify::IN_MODIFY != 0 {
        dn |= DN_MODIFY;
    }
    if mask & inotify::IN_ATTRIB != 0 {
        dn |= DN_ATTRIB;
    }
    if mask & (inotify::IN_CREATE | inotify::IN_MOVED_TO) != 0 {
        dn |= DN_CREATE;
    }
    if mask & (inotify::IN_DELETE | inotify::IN_MOVED_FROM) != 0 {
        dn |= DN_DELETE;
    }
    dn
}

/// `dnotify_handle_event`: `dn` happened in (or to) the directory `key`.
/// Each watch that asked for any of it signals its owner; one without
/// `DN_MULTISHOT` goes after that.
pub fn event(key: WatchKey, dn: u32) {
    if dn == 0 || !active() {
        return;
    }
    let mut due = Vec::new();
    {
        let mut all = MARKS.lock();
        let Some(list) = all.get_mut(&key) else {
            return;
        };
        let before = list.len();
        list.retain(|e| {
            let Some(file) = e.file.upgrade() else {
                return false;
            };
            if e.mask & dn == 0 {
                return true;
            }
            due.push((file, e.fd));
            e.mask & DN_MULTISHOT != 0
        });
        COUNT.fetch_sub(before - list.len(), Ordering::Relaxed);
        if list.is_empty() {
            all.remove(&key);
        }
    }
    let send = *SEND.lock();
    if let Some(send) = send {
        for (file, fd) in due {
            send(&file, fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::AtomicU32;

    static SENT: AtomicU32 = AtomicU32::new(0);

    fn count(_: &Arc<dyn FileLike>, fd: i32) {
        SENT.fetch_add(fd as u32, Ordering::Relaxed);
    }

    #[test]
    fn a_one_shot_watch_signals_once_and_a_multishot_one_stays() {
        let a: Arc<dyn FileLike> = crate::fs::EventFd::new(0, crate::fs::OpenFlags::empty());
        let b: Arc<dyn FileLike> = crate::fs::EventFd::new(0, crate::fs::OpenFlags::empty());
        let key = (0xd0_0001, 1);
        set(key, &a, 1, DN_ATTRIB, count);
        set(key, &b, 100, DN_ATTRIB | DN_MULTISHOT, count);
        event(key, DN_MODIFY);
        assert_eq!(SENT.load(Ordering::Relaxed), 0, "nobody asked for MODIFY");
        event(key, from_inotify(inotify::IN_ATTRIB));
        assert_eq!(SENT.load(Ordering::Relaxed), 101);
        event(key, DN_ATTRIB);
        assert_eq!(SENT.load(Ordering::Relaxed), 201, "the one-shot one went");
        // No events: the watch goes.
        set(key, &b, 100, DN_MULTISHOT, count);
        event(key, DN_ATTRIB);
        assert_eq!(SENT.load(Ordering::Relaxed), 201);
        assert!(!MARKS.lock().contains_key(&key));
    }
}
