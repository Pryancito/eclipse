//! `inotify(7)`: watches on inodes, and the events the filesystem calls
//! report to them.
//!
//! labwc, GTK's `GFileMonitor`, systemd path units and every editor that
//! reloads a changed file watch through it. It used to be a stub that took
//! watches and never had anything to say; now the calls that change or use
//! a file report it ([`registry`]), each instance queues what its watches
//! asked for, and a read hands out whole `struct inotify_event` records.

use super::*;
use crate::sync::{Event, EventBus};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use lock::Mutex;
use zircon_object::object::*;

pub mod registry;
pub use registry::{WatchKey, What};

/// The event bits, `<linux/inotify.h>`.
pub const IN_ACCESS: u32 = 0x0000_0001;
pub const IN_MODIFY: u32 = 0x0000_0002;
pub const IN_ATTRIB: u32 = 0x0000_0004;
pub const IN_CLOSE_WRITE: u32 = 0x0000_0008;
pub const IN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const IN_OPEN: u32 = 0x0000_0020;
pub const IN_MOVED_FROM: u32 = 0x0000_0040;
pub const IN_MOVED_TO: u32 = 0x0000_0080;
pub const IN_CREATE: u32 = 0x0000_0100;
pub const IN_DELETE: u32 = 0x0000_0200;
pub const IN_DELETE_SELF: u32 = 0x0000_0400;
pub const IN_MOVE_SELF: u32 = 0x0000_0800;
pub const IN_Q_OVERFLOW: u32 = 0x0000_4000;
/// `IN_UNMOUNT`: the filesystem of the watched inode was unmounted.
pub const IN_UNMOUNT: u32 = 0x0000_2000;
pub const IN_IGNORED: u32 = 0x0000_8000;

/// `/proc/sys/fs/inotify/max_queued_events`: past it one `IN_Q_OVERFLOW`
/// stands for everything that did not fit.
pub const MAX_QUEUED_EVENTS: usize = 16384;

/// `sizeof(struct inotify_event)`: `wd`, `mask`, `cookie`, `len`.
const EVENT_HEADER: usize = 16;

/// inotify instance backing an `inotify_init1(2)` fd.
pub struct Inotify {
    base: KObjectBase,
    /// Itself, for the registry's entries.
    me: Weak<Inotify>,
    inner: Arc<Mutex<InotifyInner>>,
    eventbus: Arc<Mutex<EventBus>>,
    /// Behind a lock so `fcntl(F_SETFL)` can change it after creation.
    flags: Mutex<OpenFlags>,
    /// The user this instance counts against, one of its
    /// `fs.inotify.max_user_instances` (`None`: uncounted, the tests').
    counted_for: Option<u32>,
}

/// The inotify instances each user holds (`UCOUNT_INOTIFY_INSTANCES`).
static INSTANCES: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

/// Take one of `uid`'s instances, `EMFILE` past `limit` (`inotify_new_group`).
fn take_instance(uid: u32, limit: usize) -> LxResult<()> {
    let mut all = INSTANCES.lock();
    let n = all.entry(uid).or_insert(0);
    if *n >= limit {
        return Err(LxError::EMFILE);
    }
    *n += 1;
    Ok(())
}

/// Give one of `uid`'s instances back.
fn give_instance(uid: u32) {
    let mut all = INSTANCES.lock();
    if let Some(n) = all.get_mut(&uid) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            all.remove(&uid);
        }
    }
}

/// One watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Watch {
    key: WatchKey,
    /// What it reports: events, `IN_ONESHOT` and `IN_EXCL_UNLINK`.
    mask: u32,
}

/// One queued event.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Queued {
    wd: i32,
    mask: u32,
    cookie: u32,
    name: Option<String>,
}

impl Queued {
    /// Its `len` field: the name, NUL-padded to a whole header's size
    /// (`round_event_name_len`), or 0.
    fn name_len(&self) -> usize {
        self.name
            .as_ref()
            .map_or(0, |n| (n.len() + 1).div_ceil(EVENT_HEADER) * EVENT_HEADER)
    }

    fn size(&self) -> usize {
        EVENT_HEADER + self.name_len()
    }

    fn encode(&self, out: &mut [u8]) {
        let len = self.name_len();
        out[0..4].copy_from_slice(&self.wd.to_ne_bytes());
        out[4..8].copy_from_slice(&self.mask.to_ne_bytes());
        out[8..12].copy_from_slice(&self.cookie.to_ne_bytes());
        out[12..16].copy_from_slice(&(len as u32).to_ne_bytes());
        let name = &mut out[EVENT_HEADER..EVENT_HEADER + len];
        name.fill(0);
        if let Some(n) = &self.name {
            name[..n.len()].copy_from_slice(n.as_bytes());
        }
    }
}

struct InotifyInner {
    /// Next watch descriptor to hand out. Linux watch descriptors are small
    /// positive ints, unique per inotify instance and monotonically assigned.
    next_wd: i32,
    /// wd -> watch.
    watches: BTreeMap<i32, Watch>,
    /// The same watches by inode: `inotify_add_watch` on an inode already
    /// watched returns its wd, whatever path reached it.
    by_key: BTreeMap<WatchKey, i32>,
    /// The process every watch is charged to, [`WATCH_COST`] each and one
    /// of its [`MAX_USER_WATCHES`]: the one that made this instance, which
    /// is the one that calls `inotify_add_watch` unless the descriptor was
    /// passed on. Linux charges the mark to the caller's memory cgroup and
    /// counts it against the user's `max_user_watches`.
    account: Option<Arc<crate::kmem::KmemAccount>>,
    /// What has happened and not been read.
    queue: VecDeque<Queued>,
    /// The bytes a read of the whole queue would return (`FIONREAD`).
    queued_bytes: usize,
}

/// `/proc/sys/fs/inotify/max_user_watches`: how many watches one process may
/// hold, over every instance it made (Linux counts them per user). Past it
/// `inotify_add_watch` is `ENOSPC`, as in Linux.
pub const MAX_USER_WATCHES: usize = 65536;

/// What a watch costs the kernel, as charged: its entries here and in the
/// registry.
pub const WATCH_COST: usize = 2 * core::mem::size_of::<(i32, Watch)>() + 32;

impl Drop for InotifyInner {
    fn drop(&mut self) {
        if let Some(acct) = &self.account {
            acct.uncharge(WATCH_COST * self.watches.len());
            acct.inotify_watches_put(self.watches.len());
        }
    }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        if let Some(uid) = self.counted_for {
            give_instance(uid);
        }
        let keys: alloc::vec::Vec<WatchKey> =
            self.inner.lock().watches.values().map(|w| w.key).collect();
        registry::forget_instance(self as *const Inotify as usize, keys.into_iter());
    }
}

impl_kobject!(Inotify);

/// `IN_ALL_EVENTS`: the twelve event bits a watch may ask for.
pub const IN_ALL_EVENTS: u32 = 0x0000_0fff;
/// `IN_UNMOUNT`, `IN_Q_OVERFLOW`, `IN_IGNORED`: the three the kernel sends
/// on its own, which a caller may name in a mask without it being an error.
const IN_KERNEL_EVENTS: u32 = 0x0000_2000 | 0x0000_4000 | 0x0000_8000;
/// `IN_ONLYDIR`: watch the path only if it is a directory (`ENOTDIR`).
pub const IN_ONLYDIR: u32 = 0x0100_0000;
/// `IN_DONT_FOLLOW`: do not dereference a symlink at the end of the path.
pub const IN_DONT_FOLLOW: u32 = 0x0200_0000;
/// `IN_EXCL_UNLINK`: stop events for children once they are unlinked.
pub const IN_EXCL_UNLINK: u32 = 0x0400_0000;
/// `IN_MASK_CREATE`: this call must create a watch, `EEXIST` if one exists.
pub const IN_MASK_CREATE: u32 = 0x1000_0000;
/// `IN_MASK_ADD`: merge the events into an existing watch's mask.
pub const IN_MASK_ADD: u32 = 0x2000_0000;
/// `IN_ISDIR`: an event flag the kernel sets; harmless in a mask.
pub const IN_ISDIR: u32 = 0x4000_0000;
/// `IN_ONESHOT`: remove the watch after its first event.
pub const IN_ONESHOT: u32 = 0x8000_0000;
/// `ALL_INOTIFY_BITS`: every bit `inotify_add_watch` knows. A mask with no
/// bit in it, or with any bit outside it, is `EINVAL`.
pub const ALL_INOTIFY_BITS: u32 = IN_ALL_EVENTS
    | IN_KERNEL_EVENTS
    | IN_ONLYDIR
    | IN_DONT_FOLLOW
    | IN_EXCL_UNLINK
    | IN_MASK_CREATE
    | IN_MASK_ADD
    | IN_ISDIR
    | IN_ONESHOT;

/// How `inotify_add_watch` must look the path up, decided from the mask
/// before the path is touched.
#[derive(Debug, PartialEq, Eq)]
pub struct WatchLookup {
    /// Dereference a trailing symlink (`!IN_DONT_FOLLOW`, `LOOKUP_FOLLOW`).
    pub follow: bool,
    /// The path must be a directory (`IN_ONLYDIR`, `LOOKUP_DIRECTORY`).
    pub only_dir: bool,
}

/// `inotify_add_watch`'s first mask refusals, in Linux's order: any unknown
/// bit (`mask & ~ALL_INOTIFY_BITS`, `EINVAL`), then no known bit at all
/// (`EINVAL`). Then how to look the path up. `IN_MASK_ADD` together with
/// `IN_MASK_CREATE` is refused later, after `fdget`
/// ([`inotify_mask_contradiction`]).
///
/// Nothing was checked, and the path was never looked up at all: a mask of
/// zero took a watch, `IN_MASK_ADD|IN_MASK_CREATE` took one, and
/// `inotifywait /nonexistent` reported success and waited forever where
/// Linux says `ENOENT`, which is the answer glib's `GFileMonitor`, systemd's
/// path units and Python's watchdog read to fall back to watching the
/// parent directory. Unknown bits beside a known one used to be ignored too.
pub fn inotify_watch_lookup(mask: u32) -> LxResult<WatchLookup> {
    if mask & !ALL_INOTIFY_BITS != 0 {
        return Err(LxError::EINVAL);
    }
    if mask & ALL_INOTIFY_BITS == 0 {
        return Err(LxError::EINVAL);
    }
    Ok(WatchLookup {
        follow: mask & IN_DONT_FOLLOW == 0,
        only_dir: mask & IN_ONLYDIR != 0,
    })
}

/// `IN_MASK_ADD` and `IN_MASK_CREATE` together, which contradict each other
/// (`EINVAL`). `SYSCALL_DEFINE3(inotify_add_watch)` asks it after `fdget`
/// and before it checks that the file is an inotify, so a descriptor nobody
/// opened is `EBADF` whatever the mask says.
pub fn inotify_mask_contradiction(mask: u32) -> LxResult {
    if mask & IN_MASK_ADD != 0 && mask & IN_MASK_CREATE != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

impl Inotify {
    /// Create an inotify instance. `flags` carries `IN_NONBLOCK`/`IN_CLOEXEC`,
    /// which share the `O_NONBLOCK`/`O_CLOEXEC` bit values.
    pub fn new(flags: OpenFlags) -> Arc<Self> {
        Self::make(flags, None)
    }

    /// `inotify_init1` by a process whose real user is `uid`: one of the
    /// user's `fs.inotify.max_user_instances`, `EMFILE` past it.
    pub fn new_for(flags: OpenFlags, uid: u32) -> LxResult<Arc<Self>> {
        take_instance(uid, crate::sysctl::inotify_max_user_instances())?;
        Ok(Self::make(flags, Some(uid)))
    }

    fn make(flags: OpenFlags, counted_for: Option<u32>) -> Arc<Self> {
        Arc::new_cyclic(|me| Inotify {
            base: KObjectBase::new(),
            me: me.clone(),
            inner: Arc::new(Mutex::new(InotifyInner {
                next_wd: 1,
                watches: BTreeMap::new(),
                by_key: BTreeMap::new(),
                account: crate::kmem::current(),
                queue: VecDeque::new(),
                queued_bytes: 0,
            })),
            eventbus: EventBus::new(),
            flags: Mutex::new(flags),
            counted_for,
        })
    }

    /// Add or update the watch on the inode `key` names. Returns the watch
    /// descriptor. Re-watching an inode already watched returns its wd, and
    /// what happens to its mask is `inotify_update_existing_watch`'s:
    /// `IN_MASK_CREATE` refuses with `EEXIST` (the caller asked for a new
    /// watch and there is one), `IN_MASK_ADD` merges the events into the old
    /// mask, and neither replaces it. What is stored is
    /// `inotify_arg_to_mask`'s share of the word: the events, `IN_ONESHOT`
    /// and `IN_EXCL_UNLINK`; the lookup flags (`IN_ONLYDIR`,
    /// `IN_DONT_FOLLOW`) and the two `IN_MASK_*` are consumed by the call.
    pub fn add_watch(&self, key: WatchKey, mask: u32) -> LxResult<usize> {
        let stored = mask & (IN_ALL_EVENTS | IN_ONESHOT | IN_EXCL_UNLINK);
        let mut inner = self.inner.lock();
        let existing = inner
            .by_key
            .get(&key)
            .and_then(|wd| Some((*wd, inner.watches.get(wd)?.mask)));
        if let Some((wd, old)) = existing {
            if mask & IN_MASK_CREATE != 0 {
                return Err(LxError::EEXIST);
            }
            let new = if mask & IN_MASK_ADD != 0 {
                old | stored
            } else {
                stored
            };
            if let Some(watch) = inner.watches.get_mut(&wd) {
                watch.mask = new;
            }
            return Ok(wd as usize);
        }
        if let Some(acct) = &inner.account {
            acct.inotify_watches_get(crate::sysctl::inotify_max_user_watches())?;
            if let Err(why) = acct.try_charge(WATCH_COST) {
                acct.inotify_watches_put(1);
                return Err(why.into());
            }
        }
        let wd = inner.next_wd;
        inner.next_wd += 1;
        inner.watches.insert(wd, Watch { key, mask: stored });
        inner.by_key.insert(key, wd);
        drop(inner);
        if let Some(me) = self.me.upgrade() {
            registry::add(key, &me, wd);
        }
        Ok(wd as usize)
    }

    /// Remove a watch by descriptor, with the `IN_IGNORED` that says so.
    /// `EINVAL` if it is not a live descriptor, as Linux does.
    pub fn rm_watch(&self, wd: i32) -> LxResult<usize> {
        if self.drop_watch(wd) {
            Ok(0)
        } else {
            Err(LxError::EINVAL)
        }
    }

    /// Takes watch `wd` away and queues its `IN_IGNORED`; false if there
    /// was none.
    fn drop_watch(&self, wd: i32) -> bool {
        let key = {
            let mut inner = self.inner.lock();
            let Some(watch) = inner.watches.remove(&wd) else {
                return false;
            };
            inner.by_key.remove(&watch.key);
            if let Some(acct) = &inner.account {
                acct.uncharge(WATCH_COST);
                acct.inotify_watches_put(1);
            }
            Self::queue(
                &mut inner,
                Queued {
                    wd,
                    mask: IN_IGNORED,
                    cookie: 0,
                    name: None,
                },
            );
            watch.key
        };
        registry::remove(key, self as *const Inotify as usize, wd);
        self.readable();
        true
    }

    /// Queues `ev`, as `inotify_merge` and `fsnotify_insert_event` do: an
    /// event the same as the last one queued is not queued twice, and a
    /// full queue ends with one `IN_Q_OVERFLOW`.
    fn queue(inner: &mut InotifyInner, ev: Queued) {
        if inner.queue.back() == Some(&ev) {
            return;
        }
        if inner.queue.len() >= crate::sysctl::inotify_max_queued_events() {
            let overflow = Queued {
                wd: -1,
                mask: IN_Q_OVERFLOW,
                cookie: 0,
                name: None,
            };
            if inner.queue.back() != Some(&overflow) {
                inner.queued_bytes += overflow.size();
                inner.queue.push_back(overflow);
            }
            return;
        }
        inner.queued_bytes += ev.size();
        inner.queue.push_back(ev);
    }

    /// Tells the bus whether there is something to read.
    fn readable(&self) {
        let any = !self.inner.lock().queue.is_empty();
        let mut bus = self.eventbus.lock();
        if any {
            bus.set(Event::READABLE);
        } else {
            bus.clear(Event::READABLE);
        }
    }

    /// Watch `wd` saw `what`; queued if its mask asks for it. A one-shot
    /// watch goes after its first event.
    pub(crate) fn deliver(&self, wd: i32, what: &What<'_>) {
        let oneshot = {
            let mut inner = self.inner.lock();
            let Some(watch) = inner.watches.get(&wd).copied() else {
                return;
            };
            // `IN_UNMOUNT` reaches every watch (`inotify_arg_to_mask`
            // always adds `FS_UNMOUNT`).
            let wanted = watch.mask | IN_UNMOUNT;
            let events = what.mask & (IN_ALL_EVENTS | IN_UNMOUNT);
            if events & wanted == 0 {
                return;
            }
            if what.name.is_some() && what.unlinked && watch.mask & IN_EXCL_UNLINK != 0 {
                return;
            }
            let mask = what.mask & (IN_ALL_EVENTS | IN_UNMOUNT | IN_ISDIR) & (wanted | IN_ISDIR);
            let ev = Queued {
                wd,
                mask,
                cookie: what.cookie,
                name: what.name.map(String::from),
            };
            Self::queue(&mut inner, ev);
            watch.mask & IN_ONESHOT != 0
        };
        if oneshot {
            self.drop_watch(wd);
        }
        self.readable();
    }

    /// Moves whole events out of the queue into `buf`: `EINVAL` when the
    /// first does not fit (`inotify_read`), what fits otherwise.
    fn take_events(&self, buf: &mut [u8]) -> LxResult<usize> {
        let mut inner = self.inner.lock();
        let mut at = 0;
        while let Some(ev) = inner.queue.front() {
            let size = ev.size();
            if at + size > buf.len() {
                if at == 0 {
                    return Err(LxError::EINVAL);
                }
                break;
            }
            ev.encode(&mut buf[at..at + size]);
            at += size;
            inner.queued_bytes -= size;
            inner.queue.pop_front();
        }
        Ok(at)
    }
}

#[async_trait]
impl FileLike for Inotify {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    /// `inotify_init1` names it `anon_inode_getfd("inotify", ...)`, without brackets.
    fn link_name(&self) -> String {
        String::from("anon_inode:inotify")
    }

    /// `inotify_show_fdinfo`: a line per watch, with the handle
    /// `name_to_handle_at` would give its inode.
    fn fdinfo(&self) -> String {
        use core::fmt::Write;
        let watches: alloc::vec::Vec<(i32, Watch)> = self
            .inner
            .lock()
            .watches
            .iter()
            .map(|(wd, w)| (*wd, *w))
            .collect();
        let mut out = String::new();
        for (wd, w) in watches {
            let (dev, ino) = w.key;
            let fh = crate::fs::fanotify::handle_of(w.key);
            let _ = write!(
                out,
                "inotify wd:{:x} ino:{:x} sdev:{:x} mask:{:x} ignored_mask:0 fhandle-bytes:{:x} fhandle-type:{:x} f_handle:",
                wd,
                ino,
                dev,
                w.mask,
                crate::fs::fanotify::HANDLE_BYTES,
                fh.ty
            );
            for b in fh.bytes.iter() {
                let _ = write!(out, "{:02x}", b);
            }
            out.push('\n');
        }
        out
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        loop {
            let n = self.take_events(buf)?;
            self.readable();
            if n > 0 {
                return Ok(n);
            }
            if self.flags().non_block() {
                return Err(LxError::EAGAIN);
            }
            let bus = self.eventbus.clone();
            crate::sync::wait_for_event(bus, Event::READABLE).await?;
        }
    }

    fn write(&self, _buf: &[u8]) -> LxResult<usize> {
        // inotify fds are opened `O_RDONLY`: `vfs_write` refuses a file
        // without `FMODE_WRITE` with `EBADF` (gVisor `IllegalWrite`).
        Err(LxError::EBADF)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        // inotify is not seekable; pwrite must be ESPIPE (write stays EINVAL).
        Err(LxError::ESPIPE)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        // inotify is not seekable; pread must be ESPIPE.
        Err(LxError::ESPIPE)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: !self.inner.lock().queue.is_empty(),
            write: false,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let status = self.poll(events)?;
            if status.read {
                return Ok(status);
            }
            let bus = self.eventbus.clone();
            crate::sync::wait_for_event(bus, Event::READABLE).await?;
        }
    }

    /// `FIONREAD`: the bytes a read of the whole queue would return.
    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        match request {
            super::ioctl::FIONREAD => {
                let v = self.inner.lock().queued_bytes as i32;
                kernel_hal::user::UserOutPtr::<i32>::from(arg1)
                    .write(v)
                    .map_err(|_| LxError::EFAULT)?;
                Ok(0)
            }
            _ => Err(LxError::ENOTTY),
        }
    }

    /// A readiness subscription on the eventbus, as `EventFd` has: without
    /// one, `poll`/`epoll_wait` on a set holding an inotify fd -- every GTK
    /// app and labwc have one -- kept the whole set on the 4 ms re-scan tick.
    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = super::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.eventbus,
            mask,
            waker,
        ))
    }
}

#[cfg(test)]
mod tests {
    //! Host tests for the inotify stub.
    //!
    //! No events are ever delivered here, so what these pin down is the watch
    //! bookkeeping and the "quiescent fd" contract: a client that adds a watch
    //! and then polls must get a clean never-ready fd rather than an error or
    //! a busy loop. labwc and GTK both do exactly that at startup, and getting
    //! it wrong took the compositor down before it came up.

    use super::*;
    use async_std::task::block_on;

    fn inotify(flags: OpenFlags) -> Arc<Inotify> {
        Inotify::new(flags)
    }

    /// `fcntl(F_SETFL, O_NONBLOCK)` on an inotify fd made without
    /// `IN_NONBLOCK` used to change nothing, so a read parked on the bus that
    /// never fires instead of answering EAGAIN. If this test hangs, that is
    /// the bug back.
    #[test]
    fn set_flags_turns_a_blocking_inotify_non_blocking() {
        let i = inotify(OpenFlags::empty());
        assert!(!i.flags().non_block());
        i.set_flags(OpenFlags::NON_BLOCK).unwrap();
        assert!(i.flags().non_block());
        let mut buf = [0u8; 64];
        assert_eq!(block_on(i.read(&mut buf)), Err(LxError::EAGAIN));
    }

    /// An inotify fd parks a readiness subscription, so an epoll set holding
    /// one is covered and not kept on the short re-scan tick; it never fires.
    #[test]
    fn an_inotify_fd_takes_a_readiness_subscription_that_stays_quiet() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        struct Count(AtomicUsize);
        impl alloc::task::Wake for Count {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let waker = core::task::Waker::from(count.clone());
        let i = inotify(OpenFlags::empty());
        let sub = i.subscribe_readiness(PollEvents::IN, &waker);
        assert!(sub.is_some());
        assert_eq!(count.0.load(Ordering::SeqCst), 0);
    }

    fn watched(i: &Inotify) -> alloc::vec::Vec<(i32, WatchKey, u32)> {
        i.inner
            .lock()
            .watches
            .iter()
            .map(|(wd, w)| (*wd, w.key, w.mask))
            .collect()
    }

    /// A made-up inode for a name: device 7, so no real one is touched.
    fn k(path: &str) -> WatchKey {
        (
            7,
            path.bytes()
                .fold(5381usize, |h, b| h.wrapping_mul(33) ^ b as usize),
        )
    }

    #[test]
    fn watch_descriptors_start_at_one_and_never_repeat() {
        let i = inotify(OpenFlags::empty());
        // Linux watch descriptors are small positive ints; zero is a valid fd
        // number and several clients treat a wd of 0 as "no watch", so the
        // first one handed out must be 1.
        assert_eq!(i.add_watch(k("/etc"), IN_MODIFY).unwrap(), 1);
        assert_eq!(i.add_watch(k("/home"), IN_MODIFY).unwrap(), 2);
        assert_eq!(i.add_watch(k("/tmp"), IN_MODIFY).unwrap(), 3);
        // Removing one does not put its number back in circulation: a client
        // holding the old wd would otherwise start seeing another path's
        // events.
        i.rm_watch(2).unwrap();
        assert_eq!(i.add_watch(k("/var"), IN_MODIFY).unwrap(), 4);
    }

    #[test]
    fn re_watching_a_path_keeps_its_descriptor_and_takes_the_new_mask() {
        let i = inotify(OpenFlags::empty());
        let wd = i.add_watch(k("/etc/labwc"), IN_MODIFY).unwrap();
        // `inotify_add_watch` on a path already watched updates the existing
        // watch rather than making a second one; a client that re-registers
        // on every config reload would otherwise leak a descriptor each time.
        assert_eq!(i.add_watch(k("/etc/labwc"), IN_CREATE).unwrap(), wd);
        assert_eq!(watched(&i).len(), 1);
        // The mask is replaced, not merged, unless IN_MASK_ADD asks.
        assert_eq!(watched(&i)[0].2, IN_CREATE);
    }

    /// `inotify_update_existing_watch`: `IN_MASK_CREATE` on a watched path
    /// is `EEXIST`, `IN_MASK_ADD` merges, and the lookup flags are never
    /// stored in the mask.
    #[test]
    fn mask_create_refuses_a_watched_path_and_mask_add_merges() {
        let i = inotify(OpenFlags::empty());
        let wd = i
            .add_watch(k("/etc/labwc"), IN_MODIFY | IN_ONLYDIR)
            .unwrap();
        assert_eq!(watched(&i)[0].2, IN_MODIFY, "IN_ONLYDIR is a lookup flag");
        assert_eq!(
            i.add_watch(k("/etc/labwc"), IN_CREATE | IN_MASK_CREATE),
            Err(LxError::EEXIST)
        );
        assert_eq!(
            watched(&i)[0].2,
            IN_MODIFY,
            "and the refusal changed nothing"
        );
        assert_eq!(
            i.add_watch(k("/etc/labwc"), IN_CREATE | IN_MASK_ADD)
                .unwrap(),
            wd
        );
        assert_eq!(watched(&i)[0].2, IN_MODIFY | IN_CREATE);
        // A new path with IN_MASK_CREATE is simply created.
        assert_eq!(
            i.add_watch(k("/etc/foot"), IN_MODIFY | IN_MASK_CREATE | IN_ONESHOT)
                .unwrap(),
            wd + 1
        );
        assert_eq!(watched(&i)[1].2, IN_MODIFY | IN_ONESHOT);
    }

    /// The mask checks `inotify_add_watch` makes before it looks anything
    /// up, and what it decides about the lookup.
    #[test]
    fn a_mask_needs_a_known_bit_and_may_not_both_add_and_create() {
        assert_eq!(inotify_watch_lookup(0), Err(LxError::EINVAL));
        assert_eq!(inotify_watch_lookup(0x0000_1000), Err(LxError::EINVAL));
        assert_eq!(inotify_watch_lookup(0x0080_0000), Err(LxError::EINVAL));
        assert_eq!(
            inotify_mask_contradiction(IN_MODIFY | IN_MASK_ADD | IN_MASK_CREATE),
            Err(LxError::EINVAL)
        );
        assert_eq!(inotify_mask_contradiction(IN_MODIFY | IN_MASK_ADD), Ok(()));
        assert_eq!(
            inotify_watch_lookup(IN_MODIFY),
            Ok(WatchLookup {
                follow: true,
                only_dir: false
            })
        );
        // An unknown bit beside a known one is EINVAL in Linux
        // (`mask & ~ALL_INOTIFY_BITS`), not a silently truncated success.
        assert_eq!(
            inotify_watch_lookup(IN_MODIFY | 0x0000_1000 | IN_DONT_FOLLOW | IN_ONLYDIR),
            Err(LxError::EINVAL)
        );
        // The lookup flags alone are a mask with a known bit.
        assert!(inotify_watch_lookup(IN_ONLYDIR).is_ok());
        assert!(inotify_watch_lookup(IN_MASK_CREATE).is_ok());
        assert_eq!(ALL_INOTIFY_BITS, 0xf700_efff);
    }

    /// `umount` of the filesystem a watch is on: `IN_UNMOUNT` even though
    /// the watch did not ask for it, then `IN_IGNORED`, and the watch is
    /// gone; a watch on another device hears nothing (LTP `inotify03`).
    #[test]
    fn an_unmount_says_so_and_ends_the_watches_on_that_device() {
        let i = inotify(OpenFlags::NON_BLOCK);
        let wd = i.add_watch((0x7e57_0001, 12), IN_MODIFY).unwrap() as i32;
        i.add_watch((0x7e57_0002, 12), IN_MODIFY).unwrap();
        registry::unmounted(0x7e57_0001);
        let mut buf = [0u8; 256];
        let n = block_on(i.read(&mut buf)).unwrap();
        assert_eq!(n, 32, "two bare events");
        let ev = |at: usize| {
            let w = i32::from_ne_bytes(core::convert::TryInto::try_into(&buf[at..at + 4]).unwrap());
            let m =
                u32::from_ne_bytes(core::convert::TryInto::try_into(&buf[at + 4..at + 8]).unwrap());
            (w, m)
        };
        assert_eq!(ev(0), (wd, IN_UNMOUNT));
        assert_eq!(ev(16), (wd, IN_IGNORED));
        assert_eq!(watched(&i).len(), 1);
    }

    #[test]
    fn distinct_paths_keep_distinct_watches() {
        let i = inotify(OpenFlags::empty());
        let a = i.add_watch(k("/etc/labwc"), IN_MODIFY).unwrap();
        let b = i.add_watch(k("/etc/labwc/rc.xml"), IN_MODIFY).unwrap();
        assert_ne!(a, b, "a path that merely shares a prefix is a new watch");
        assert_eq!(watched(&i).len(), 2);
    }

    #[test]
    fn removing_a_watch_twice_is_einval_and_so_is_one_never_handed_out() {
        let i = inotify(OpenFlags::empty());
        let wd = i.add_watch(k("/etc"), IN_MODIFY).unwrap() as i32;
        assert_eq!(i.rm_watch(wd), Ok(0));
        assert!(watched(&i).is_empty());
        assert_eq!(i.rm_watch(wd), Err(LxError::EINVAL));
        assert_eq!(i.rm_watch(0), Err(LxError::EINVAL));
        assert_eq!(i.rm_watch(-1), Err(LxError::EINVAL));
        assert_eq!(i.rm_watch(99), Err(LxError::EINVAL));
    }

    #[test]
    fn a_quiescent_instance_polls_clean_and_never_goes_ready() {
        let i = inotify(OpenFlags::NON_BLOCK);
        i.add_watch(k("/etc/labwc"), IN_MODIFY).unwrap();
        let s = i.poll(PollEvents::IN | PollEvents::OUT).unwrap();
        // Not readable (nothing happens), not writable (read-only), and above
        // all no error and no hangup: an event loop that saw either would tear
        // the watcher down and, in labwc's case, give up on its config.
        assert!(!s.read && !s.write && !s.error && !s.hangup);
        // A non-blocking read is the ordinary "nothing pending" answer rather
        // than an error the client has to understand.
        let mut buf = [0u8; 256];
        assert_eq!(block_on(i.read(&mut buf)), Err(LxError::EAGAIN));
    }

    #[test]
    fn an_inotify_fd_is_read_only() {
        let i = inotify(OpenFlags::NON_BLOCK);
        assert_eq!(i.write(b"anything"), Err(LxError::EBADF));
        let mut buf = [0u8; 256];
        assert_eq!(block_on(i.read_at(0, &mut buf)), Err(LxError::ESPIPE));
        assert_eq!(i.write_at(0, b"anything"), Err(LxError::ESPIPE));
    }

    #[test]
    fn a_dup_shares_the_watch_table() {
        let i = inotify(OpenFlags::NON_BLOCK);
        let d = i.clone();
        let wd = i.add_watch(k("/etc"), IN_MODIFY).unwrap() as i32;
        // Same instance underneath, so a watch added through one fd is
        // removable through the other.
        assert_eq!(watched(&d).len(), 1);
        assert_eq!(d.rm_watch(wd), Ok(0));
        assert!(watched(&i).is_empty());
        assert_eq!(d.flags(), i.flags());
    }
}

#[cfg(test)]
mod mask_bit_tests {
    //! The mask bits, one literal each.
    //!
    //! `ALL_INOTIFY_BITS` is already asserted against a literal above, and
    //! that pins the union: move any one of these bits and the union changes.
    //! What it cannot see is two of them swapped, because the union comes out
    //! the same, and every other test here names the bits instead of writing
    //! them. `IN_MASK_ADD` and `IN_MASK_CREATE` are the pair that costs:
    //! swapped, a second `inotify_add_watch` on a path already watched gets
    //! `EEXIST` where it asked to merge, and glib's `GFileMonitor` and
    //! systemd's path units drop the watch instead of widening it.

    use super::*;

    #[test]
    fn every_mask_bit_is_the_one_inotify_h_gives() {
        // The twelve event bits are bits 0 to 11 -- `IN_ACCESS` 0x1 through
        // `IN_MOVE_SELF` 0x800 -- and the three the kernel raises on its own
        // sit at 13, 14 and 15. Bit 12 is not defined, which is why a mask
        // carrying it is `EINVAL`.
        assert_eq!(IN_ALL_EVENTS, 0x0000_0fff);
        assert_eq!(IN_KERNEL_EVENTS, 0x0000_e000);
        assert_eq!(IN_ALL_EVENTS.count_ones(), 12);
        assert_eq!(IN_KERNEL_EVENTS.count_ones(), 3);

        // The control bits, which live in the top byte and change how the
        // call behaves rather than what it reports.
        assert_eq!(IN_ONLYDIR, 0x0100_0000);
        assert_eq!(IN_DONT_FOLLOW, 0x0200_0000);
        assert_eq!(IN_EXCL_UNLINK, 0x0400_0000);
        assert_eq!(IN_MASK_CREATE, 0x1000_0000);
        assert_eq!(IN_MASK_ADD, 0x2000_0000);
        assert_eq!(IN_ISDIR, 0x4000_0000);
        assert_eq!(IN_ONESHOT, 0x8000_0000);
    }

    #[test]
    fn no_control_bit_lands_on_an_event_bit_or_on_another_one() {
        let control = [
            ("IN_ONLYDIR", IN_ONLYDIR),
            ("IN_DONT_FOLLOW", IN_DONT_FOLLOW),
            ("IN_EXCL_UNLINK", IN_EXCL_UNLINK),
            ("IN_MASK_CREATE", IN_MASK_CREATE),
            ("IN_MASK_ADD", IN_MASK_ADD),
            ("IN_ISDIR", IN_ISDIR),
            ("IN_ONESHOT", IN_ONESHOT),
        ];
        for (i, &(na, a)) in control.iter().enumerate() {
            assert_eq!(a.count_ones(), 1, "{} is not a single bit", na);
            assert_eq!(a & IN_ALL_EVENTS, 0, "{} is also an event", na);
            assert_eq!(a & IN_KERNEL_EVENTS, 0, "{} is also an event", na);
            for &(nb, b) in &control[i + 1..] {
                assert_ne!(a, b, "{} and {} are the same bit", na, nb);
            }
        }
    }
}
