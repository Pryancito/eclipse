//! `fanotify(7)`: notification groups with marks on inodes, mounts and
//! whole filesystems, events that carry an open file or file handles, and
//! permission events a listener answers before the access goes on.
//!
//! It shares its sources with `inotify` (the hooks of
//! [`super::inotify::registry`] and the system calls that report through
//! them), and follows Linux's `fs/notify/fanotify` in what it reports:
//! [`marks`] keeps who watches what, [`notify`] turns one thing that
//! happened into each group's event, [`event`] is what a group queues and
//! how a read hands it out, and [`perm`] is the wait of an access for its
//! answer.

use super::*;
use crate::sync::{Event as BusEvent, EventBus};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use lock::Mutex;
use zircon_object::object::*;

pub mod event;
pub mod marks;
pub mod notify;
pub mod perm;

pub use event::{fsid_of, handle_of, Fh, Fsid, Target, HANDLE_BYTES, HANDLE_TYPE};
pub use marks::{MarkTarget, ObjKey};
pub use notify::{fsnotify, fsnotify_perm, Obj, Source};

// Event bits, `<linux/fanotify.h>`: the `FS_*` bits of `fsnotify_backend.h`.
pub const FAN_ACCESS: u32 = 0x0000_0001;
pub const FAN_MODIFY: u32 = 0x0000_0002;
pub const FAN_ATTRIB: u32 = 0x0000_0004;
pub const FAN_CLOSE_WRITE: u32 = 0x0000_0008;
pub const FAN_CLOSE_NOWRITE: u32 = 0x0000_0010;
pub const FAN_OPEN: u32 = 0x0000_0020;
pub const FAN_MOVED_FROM: u32 = 0x0000_0040;
pub const FAN_MOVED_TO: u32 = 0x0000_0080;
pub const FAN_CREATE: u32 = 0x0000_0100;
pub const FAN_DELETE: u32 = 0x0000_0200;
pub const FAN_DELETE_SELF: u32 = 0x0000_0400;
pub const FAN_MOVE_SELF: u32 = 0x0000_0800;
pub const FAN_OPEN_EXEC: u32 = 0x0000_1000;
pub const FAN_Q_OVERFLOW: u32 = 0x0000_4000;
pub const FAN_FS_ERROR: u32 = 0x0000_8000;
pub const FAN_OPEN_PERM: u32 = 0x0001_0000;
pub const FAN_ACCESS_PERM: u32 = 0x0002_0000;
pub const FAN_OPEN_EXEC_PERM: u32 = 0x0004_0000;
pub const FAN_PRE_ACCESS: u32 = 0x0010_0000;
pub const FAN_MNT_ATTACH: u32 = 0x0100_0000;
pub const FAN_MNT_DETACH: u32 = 0x0200_0000;
pub const FAN_EVENT_ON_CHILD: u32 = 0x0800_0000;
pub const FAN_RENAME: u32 = 0x1000_0000;
pub const FAN_ONDIR: u32 = 0x4000_0000;

pub const FAN_CLOSE: u32 = FAN_CLOSE_WRITE | FAN_CLOSE_NOWRITE;
pub const FAN_MOVE: u32 = FAN_MOVED_FROM | FAN_MOVED_TO;

// `fanotify_init` flags.
pub const FAN_CLOEXEC: u32 = 0x0000_0001;
pub const FAN_NONBLOCK: u32 = 0x0000_0002;
pub const FAN_CLASS_NOTIF: u32 = 0x0000_0000;
pub const FAN_CLASS_CONTENT: u32 = 0x0000_0004;
pub const FAN_CLASS_PRE_CONTENT: u32 = 0x0000_0008;
pub const FAN_UNLIMITED_QUEUE: u32 = 0x0000_0010;
pub const FAN_UNLIMITED_MARKS: u32 = 0x0000_0020;
pub const FAN_ENABLE_AUDIT: u32 = 0x0000_0040;
pub const FAN_REPORT_PIDFD: u32 = 0x0000_0080;
pub const FAN_REPORT_TID: u32 = 0x0000_0100;
pub const FAN_REPORT_FID: u32 = 0x0000_0200;
pub const FAN_REPORT_DIR_FID: u32 = 0x0000_0400;
pub const FAN_REPORT_NAME: u32 = 0x0000_0800;
pub const FAN_REPORT_TARGET_FID: u32 = 0x0000_1000;
pub const FAN_REPORT_FD_ERROR: u32 = 0x0000_2000;
pub const FAN_REPORT_MNT: u32 = 0x0000_4000;

// `fanotify_mark` flags.
pub const FAN_MARK_ADD: u32 = 0x0000_0001;
pub const FAN_MARK_REMOVE: u32 = 0x0000_0002;
pub const FAN_MARK_DONT_FOLLOW: u32 = 0x0000_0004;
pub const FAN_MARK_ONLYDIR: u32 = 0x0000_0008;
pub const FAN_MARK_MOUNT: u32 = 0x0000_0010;
pub const FAN_MARK_IGNORED_MASK: u32 = 0x0000_0020;
pub const FAN_MARK_IGNORED_SURV_MODIFY: u32 = 0x0000_0040;
pub const FAN_MARK_FLUSH: u32 = 0x0000_0080;
pub const FAN_MARK_FILESYSTEM: u32 = 0x0000_0100;
pub const FAN_MARK_EVICTABLE: u32 = 0x0000_0200;
pub const FAN_MARK_IGNORE: u32 = 0x0000_0400;
pub const FAN_MARK_INODE: u32 = 0x0000_0000;
pub const FAN_MARK_MNTNS: u32 = 0x0000_0110;

// Responses.
pub const FAN_ALLOW: u32 = 0x01;
pub const FAN_DENY: u32 = 0x02;
pub const FAN_AUDIT: u32 = 0x10;
pub const FAN_INFO: u32 = 0x20;
const FAN_ERRNO_SHIFT: u32 = 24;
const FAN_ERRNO_MASK: u32 = 0xff;
pub const FAN_NOFD: i32 = -1;
pub const FAN_NOPIDFD: i32 = -1;
pub const FAN_EPIDFD: i32 = -2;

/// The group's own flag for a group made without `CAP_SYS_ADMIN`.
pub const FANOTIFY_UNPRIV: u32 = 0x8000_0000;

pub const FANOTIFY_PERM_CLASSES: u32 = FAN_CLASS_CONTENT | FAN_CLASS_PRE_CONTENT;
pub const FANOTIFY_CLASS_BITS: u32 = FAN_CLASS_NOTIF | FANOTIFY_PERM_CLASSES;
pub const FAN_REPORT_DFID_NAME: u32 = FAN_REPORT_DIR_FID | FAN_REPORT_NAME;
pub const FANOTIFY_FID_BITS: u32 = FAN_REPORT_FID | FAN_REPORT_DFID_NAME | FAN_REPORT_TARGET_FID;
pub const FANOTIFY_INFO_MODES: u32 = FANOTIFY_FID_BITS | FAN_REPORT_PIDFD | FAN_REPORT_MNT;
pub const FANOTIFY_ADMIN_INIT_FLAGS: u32 = FANOTIFY_PERM_CLASSES
    | FAN_REPORT_TID
    | FAN_REPORT_PIDFD
    | FAN_REPORT_FD_ERROR
    | FAN_UNLIMITED_QUEUE
    | FAN_UNLIMITED_MARKS;
pub const FANOTIFY_USER_INIT_FLAGS: u32 =
    FAN_CLASS_NOTIF | FANOTIFY_FID_BITS | FAN_REPORT_MNT | FAN_CLOEXEC | FAN_NONBLOCK;
pub const FANOTIFY_INIT_FLAGS: u32 = FANOTIFY_ADMIN_INIT_FLAGS | FANOTIFY_USER_INIT_FLAGS;

pub const FANOTIFY_MARK_TYPE_BITS: u32 =
    FAN_MARK_INODE | FAN_MARK_MOUNT | FAN_MARK_FILESYSTEM | FAN_MARK_MNTNS;
pub const FANOTIFY_MARK_CMD_BITS: u32 = FAN_MARK_ADD | FAN_MARK_REMOVE | FAN_MARK_FLUSH;
pub const FANOTIFY_MARK_IGNORE_BITS: u32 = FAN_MARK_IGNORED_MASK | FAN_MARK_IGNORE;
pub const FANOTIFY_MARK_FLAGS: u32 = FANOTIFY_MARK_TYPE_BITS
    | FANOTIFY_MARK_CMD_BITS
    | FANOTIFY_MARK_IGNORE_BITS
    | FAN_MARK_DONT_FOLLOW
    | FAN_MARK_ONLYDIR
    | FAN_MARK_IGNORED_SURV_MODIFY
    | FAN_MARK_EVICTABLE;

pub const FANOTIFY_PATH_EVENTS: u32 =
    FAN_ACCESS | FAN_MODIFY | FAN_CLOSE | FAN_OPEN | FAN_OPEN_EXEC;
pub const FANOTIFY_DIRENT_EVENTS: u32 = FAN_MOVE | FAN_CREATE | FAN_DELETE | FAN_RENAME;
pub const FANOTIFY_CONTENT_PERM_EVENTS: u32 = FAN_OPEN_PERM | FAN_OPEN_EXEC_PERM | FAN_ACCESS_PERM;
pub const FANOTIFY_PRE_CONTENT_EVENTS: u32 = FAN_PRE_ACCESS;
pub const FANOTIFY_PERM_EVENTS: u32 = FANOTIFY_CONTENT_PERM_EVENTS | FANOTIFY_PRE_CONTENT_EVENTS;
pub const FANOTIFY_FD_EVENTS: u32 = FANOTIFY_PATH_EVENTS | FANOTIFY_PERM_EVENTS;
pub const FANOTIFY_INODE_EVENTS: u32 =
    FANOTIFY_DIRENT_EVENTS | FAN_ATTRIB | FAN_MOVE_SELF | FAN_DELETE_SELF;
pub const FANOTIFY_ERROR_EVENTS: u32 = FAN_FS_ERROR;
pub const FANOTIFY_MOUNT_EVENTS: u32 = FAN_MNT_ATTACH | FAN_MNT_DETACH;
pub const FANOTIFY_EVENTS: u32 =
    FANOTIFY_PATH_EVENTS | FANOTIFY_INODE_EVENTS | FANOTIFY_ERROR_EVENTS | FANOTIFY_MOUNT_EVENTS;
pub const FANOTIFY_EVENT_FLAGS: u32 = FAN_EVENT_ON_CHILD | FAN_ONDIR;
pub const FANOTIFY_OUTGOING_EVENTS: u32 =
    FANOTIFY_EVENTS | FANOTIFY_PERM_EVENTS | FAN_Q_OVERFLOW | FAN_ONDIR;
pub const FANOTIFY_DIRONLY_EVENT_BITS: u32 =
    FANOTIFY_DIRENT_EVENTS | FAN_EVENT_ON_CHILD | FAN_ONDIR;

/// `ALL_FSNOTIFY_EVENTS`: every bit that is an event and not a flag.
pub const ALL_FSNOTIFY_EVENTS: u32 = FANOTIFY_DIRENT_EVENTS
    | FS_EVENTS_POSS_ON_CHILD
    | FAN_DELETE_SELF
    | FAN_MOVE_SELF
    | FAN_Q_OVERFLOW
    | FAN_FS_ERROR
    | FANOTIFY_MOUNT_EVENTS
    | 0x0000_2000
    | 0x0000_8000;
/// `FS_EVENTS_POSS_ON_CHILD`: what a directory may hear of its children.
pub const FS_EVENTS_POSS_ON_CHILD: u32 = FANOTIFY_PERM_EVENTS
    | FAN_ACCESS
    | FAN_MODIFY
    | FAN_ATTRIB
    | FAN_CLOSE_WRITE
    | FAN_CLOSE_NOWRITE
    | FAN_OPEN
    | FAN_OPEN_EXEC;

/// `event_f_flags` a group may ask its event files to be opened with
/// (`FANOTIFY_INIT_ALL_EVENT_F_BITS`).
const EVENT_F_BITS: u32 = 0o3 // O_ACCMODE
    | 0o2000 // O_APPEND
    | 0o4000 // O_NONBLOCK
    | 0o4010000 // O_SYNC (__O_SYNC | O_DSYNC)
    | 0o10000 // O_DSYNC
    | 0o2000000 // O_CLOEXEC
    | 0o100000 // O_LARGEFILE
    | 0o1000000; // O_NOATIME

/// `/proc/sys/fs/fanotify/max_queued_events`.
pub static MAX_QUEUED_EVENTS: AtomicUsize = AtomicUsize::new(16384);
/// `/proc/sys/fs/fanotify/max_user_groups`.
pub static MAX_USER_GROUPS: AtomicUsize = AtomicUsize::new(128);
/// `/proc/sys/fs/fanotify/max_user_marks`: Linux sizes it from memory
/// within `[8192, 1048576]`.
pub static MAX_USER_MARKS: AtomicUsize = AtomicUsize::new(65536);

/// The group priority, `FSNOTIFY_PRIO_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Normal = 0,
    Content = 1,
    PreContent = 2,
}

/// Who the group is charged to: its creator's user, in its user
/// namespace (`inc_ucount(user_ns, euid, ...)`), for the group and mark
/// limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Owner {
    pub userns: usize,
    pub euid: u32,
}

/// What `fanotify_init` is told about its caller.
pub struct Caller {
    pub sys_admin: bool,
    pub audit_write: bool,
    pub owner: Owner,
    /// The user namespaces that contain the caller's, innermost first,
    /// each with the limit it sets: a group counts against every one.
    pub userns_chain: Vec<usize>,
    /// The caller's user namespace (`group->user_ns`).
    pub user_ns: Arc<crate::process::UserNamespace>,
}

/// Per-user counts of groups and marks, per user namespace.
static UCOUNTS: Mutex<BTreeMap<(usize, u32), (usize, usize)>> = Mutex::new(BTreeMap::new());
/// Per-namespace limits other than the initial one's (`max_fanotify_groups`
/// and `max_fanotify_marks` of `/proc/sys/user`), by namespace id.
pub static NS_LIMITS: Mutex<BTreeMap<usize, (usize, usize)>> = Mutex::new(BTreeMap::new());

/// The number a user namespace is counted under: 0 for the initial one.
pub fn ns_key(ns: &crate::process::UserNamespace) -> usize {
    if ns.is_initial() {
        0
    } else {
        ns.inum() as usize
    }
}

/// The limit namespace `ns` sets on each of its users' groups (or marks):
/// the initial one's are `/proc/sys/fs/fanotify`'s, a new one sets none
/// of its own (`INT_MAX`) until `/proc/sys/user` is written in it.
pub fn ns_limit(ns: usize, marks: bool) -> usize {
    if ns == 0 {
        return if marks {
            MAX_USER_MARKS.load(Ordering::Relaxed)
        } else {
            MAX_USER_GROUPS.load(Ordering::Relaxed)
        };
    }
    match NS_LIMITS.lock().get(&ns) {
        Some((g, m)) => {
            if marks {
                *m
            } else {
                *g
            }
        }
        None => i32::MAX as usize,
    }
}

/// Sets namespace `ns`'s limit on groups (or marks).
pub fn set_ns_limit(ns: usize, marks: bool, value: usize) {
    if ns == 0 {
        let limit = if marks {
            &MAX_USER_MARKS
        } else {
            &MAX_USER_GROUPS
        };
        limit.store(value, Ordering::Relaxed);
        return;
    }
    let mut all = NS_LIMITS.lock();
    let e = all
        .entry(ns)
        .or_insert((i32::MAX as usize, i32::MAX as usize));
    if marks {
        e.1 = value;
    } else {
        e.0 = value;
    }
}

/// Takes one group (or mark) of `euid` in every namespace of `chain`, or
/// none if any is full.
fn ucount_get(chain: &[usize], euid: u32, marks: bool) -> bool {
    let mut all = UCOUNTS.lock();
    for ns in chain {
        let limit = ns_limit(*ns, marks);
        let have = all.get(&(*ns, euid)).copied().unwrap_or((0, 0));
        let n = if marks { have.1 } else { have.0 };
        if n >= limit {
            return false;
        }
    }
    for ns in chain {
        let e = all.entry((*ns, euid)).or_insert((0, 0));
        if marks {
            e.1 += 1;
        } else {
            e.0 += 1;
        }
    }
    true
}

fn ucount_put(chain: &[usize], euid: u32, marks: bool) {
    let mut all = UCOUNTS.lock();
    for ns in chain {
        if let Some(e) = all.get_mut(&(*ns, euid)) {
            if marks {
                e.1 = e.1.saturating_sub(1);
            } else {
                e.0 = e.0.saturating_sub(1);
            }
            if *e == (0, 0) {
                all.remove(&(*ns, euid));
            }
        }
    }
}

/// The order groups were made in: within one priority Linux reports to
/// groups in a fixed order, and this is it.
static NEXT_GROUP: AtomicU64 = AtomicU64::new(1);
/// How many groups exist: a `read` asks whether its descriptor is one
/// only while any does.
static GROUPS: AtomicUsize = AtomicUsize::new(0);

/// Whether any fanotify group exists.
pub fn groups_exist() -> bool {
    GROUPS.load(Ordering::Relaxed) != 0
}

/// A notification group: the object behind a `fanotify_init` descriptor.
pub struct Fanotify {
    base: KObjectBase,
    me: Weak<Fanotify>,
    /// [`NEXT_GROUP`] at its making.
    id: u64,
    /// `fanotify_init`'s flags, with [`FANOTIFY_UNPRIV`].
    flags: u32,
    /// What event files are opened with.
    event_f_flags: OpenFlags,
    pub(crate) priority: Priority,
    max_events: usize,
    owner: Owner,
    userns_chain: Vec<usize>,
    user_ns: Arc<crate::process::UserNamespace>,
    /// The descriptor's own flags (`O_NONBLOCK`, `F_SETFL`).
    file_flags: Mutex<OpenFlags>,
    pub(crate) inner: Mutex<Inner>,
    eventbus: Arc<Mutex<EventBus>>,
}

pub(crate) struct Inner {
    /// What has happened and not been read.
    pub(crate) queue: VecDeque<event::Event>,
    /// An overflow event is in [`Self::queue`].
    pub(crate) overflow_queued: bool,
    /// Its marks, by what they are on.
    pub(crate) marks: BTreeMap<ObjKey, Arc<marks::Mark>>,
    /// Permission events read and not answered yet, by the fd they were
    /// read with.
    pub(crate) access: Vec<Arc<perm::Perm>>,
    /// Its descriptor is closing: nothing more is queued.
    pub(crate) shutdown: bool,
}

impl_kobject!(Fanotify);

/// What `fanotify_init(flags, event_f_flags)` refuses before it makes
/// anything, in Linux's order.
pub fn check_init(flags: u32, event_f_flags: u32, caller: &Caller) -> LxResult<u32> {
    let fid_mode = flags & FANOTIFY_FID_BITS;
    let class = flags & FANOTIFY_CLASS_BITS;
    let mut internal = 0;
    if !caller.sys_admin {
        if flags & FANOTIFY_ADMIN_INIT_FLAGS != 0
            || flags & (FANOTIFY_FID_BITS | FAN_REPORT_MNT) == 0
        {
            return Err(LxError::EPERM);
        }
        internal |= FANOTIFY_UNPRIV;
    }
    if flags & !(FANOTIFY_INIT_FLAGS | FAN_ENABLE_AUDIT) != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & FAN_REPORT_PIDFD != 0 && flags & FAN_REPORT_TID != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & FAN_REPORT_MNT != 0 {
        if class != FAN_CLASS_NOTIF {
            return Err(LxError::EINVAL);
        }
        if flags & (FANOTIFY_FID_BITS | FAN_REPORT_FD_ERROR) != 0 {
            return Err(LxError::EINVAL);
        }
    }
    if event_f_flags & !EVENT_F_BITS != 0 {
        return Err(LxError::EINVAL);
    }
    if event_f_flags & 3 == 3 {
        return Err(LxError::EINVAL);
    }
    if fid_mode != 0 && class != FAN_CLASS_NOTIF {
        return Err(LxError::EINVAL);
    }
    if fid_mode & FAN_REPORT_NAME != 0 && fid_mode & FAN_REPORT_DIR_FID == 0 {
        return Err(LxError::EINVAL);
    }
    if fid_mode & FAN_REPORT_TARGET_FID != 0
        && (fid_mode & FAN_REPORT_NAME == 0 || fid_mode & FAN_REPORT_FID == 0)
    {
        return Err(LxError::EINVAL);
    }
    if class == FANOTIFY_PERM_CLASSES {
        return Err(LxError::EINVAL);
    }
    Ok(flags | internal)
}

impl Fanotify {
    /// `fanotify_init`: a new group, counted against its creator's user.
    pub fn new(flags: u32, event_f_flags: u32, caller: &Caller) -> LxResult<Arc<Self>> {
        let flags = check_init(flags, event_f_flags, caller)?;
        if !ucount_get(&caller.userns_chain, caller.owner.euid, false) {
            return Err(LxError::EMFILE);
        }
        if flags & FAN_ENABLE_AUDIT != 0 && !caller.audit_write {
            ucount_put(&caller.userns_chain, caller.owner.euid, false);
            return Err(LxError::EPERM);
        }
        let priority = match flags & FANOTIFY_CLASS_BITS {
            FAN_CLASS_CONTENT => Priority::Content,
            FAN_CLASS_PRE_CONTENT => Priority::PreContent,
            _ => Priority::Normal,
        };
        let max_events = if flags & FAN_UNLIMITED_QUEUE != 0 {
            usize::MAX
        } else {
            MAX_QUEUED_EVENTS.load(Ordering::Relaxed)
        };
        let mut file_flags = OpenFlags::RDWR;
        if flags & FAN_CLOEXEC != 0 {
            file_flags |= OpenFlags::CLOEXEC;
        }
        if flags & FAN_NONBLOCK != 0 {
            file_flags |= OpenFlags::NON_BLOCK;
        }
        // `force_o_largefile`: a 64-bit kernel opens every file large.
        let event_f_flags = OpenFlags::from_bits_truncate(event_f_flags as usize)
            | OpenFlags::from_bits_truncate(0o100000);
        GROUPS.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new_cyclic(|me| Fanotify {
            base: KObjectBase::new(),
            me: me.clone(),
            id: NEXT_GROUP.fetch_add(1, Ordering::Relaxed),
            flags,
            event_f_flags,
            priority,
            max_events,
            owner: caller.owner,
            userns_chain: caller.userns_chain.clone(),
            user_ns: caller.user_ns.clone(),
            file_flags: Mutex::new(file_flags),
            inner: Mutex::new(Inner {
                queue: VecDeque::new(),
                overflow_queued: false,
                marks: BTreeMap::new(),
                access: Vec::new(),
                shutdown: false,
            }),
            eventbus: EventBus::new(),
        }))
    }

    /// The user namespace the group was made in.
    pub fn user_ns(&self) -> &Arc<crate::process::UserNamespace> {
        &self.user_ns
    }

    /// Whether `fanotify_init` was given `flag`.
    pub fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    /// `FANOTIFY_FID_BITS` of its flags.
    pub fn fid_mode(&self) -> u32 {
        self.flags & FANOTIFY_FID_BITS
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn me(&self) -> Option<Arc<Fanotify>> {
        self.me.upgrade()
    }

    pub fn owner(&self) -> Owner {
        self.owner
    }

    /// A mark more for this group's user, unless the group is unlimited.
    pub(crate) fn mark_get(&self) -> bool {
        self.has(FAN_UNLIMITED_MARKS) || ucount_get(&self.userns_chain, self.owner.euid, true)
    }

    pub(crate) fn mark_put(&self) {
        if !self.has(FAN_UNLIMITED_MARKS) {
            ucount_put(&self.userns_chain, self.owner.euid, true);
        }
    }

    /// Wakes the readers when there is something to read.
    pub(crate) fn readable(&self) {
        let any = !self.inner.lock().queue.is_empty();
        let mut bus = self.eventbus.lock();
        if any {
            bus.set(BusEvent::READABLE);
        } else {
            bus.clear(BusEvent::READABLE);
        }
    }

    /// `fsnotify_insert_event`: queue `ev`, or merge it into one queued
    /// (`fanotify_merge`), or stand an overflow in for it once the queue
    /// is full. `false` when it was not queued as itself.
    pub(crate) fn insert(&self, ev: event::Event) -> bool {
        let queued = {
            let mut inner = self.inner.lock();
            if inner.shutdown {
                return false;
            }
            if inner.queue.len() >= self.max_events {
                if !inner.overflow_queued {
                    inner.overflow_queued = true;
                    inner.queue.push_back(event::Event::overflow());
                }
                false
            } else if !ev.is_perm() && event::merge(&mut inner.queue, &ev) {
                false
            } else {
                inner.queue.push_back(ev);
                true
            }
        };
        self.readable();
        queued
    }

    /// The first event, if a read of `room` bytes can take it.
    fn take_one(&self, room: usize) -> LxResult<Option<event::Event>> {
        let mut inner = self.inner.lock();
        let Some(ev) = inner.queue.front() else {
            return Ok(None);
        };
        if ev.len(self.flags & FANOTIFY_INFO_MODES) > room {
            return Err(LxError::EINVAL);
        }
        let ev = inner.queue.pop_front().unwrap();
        if ev.is_overflow() {
            inner.overflow_queued = false;
        }
        if let Some(p) = ev.perm() {
            p.reported();
        }
        Ok(Some(ev))
    }

    /// The flags its event files open with.
    pub fn event_f_flags(&self) -> OpenFlags {
        self.event_f_flags
    }

    /// `process_access_response` of a write.
    fn respond(&self, fd: i32, response: u32, info_len: usize) -> LxResult<usize> {
        let errno = (response >> FAN_ERRNO_SHIFT) & FAN_ERRNO_MASK;
        let valid =
            FAN_ALLOW | FAN_DENY | FAN_AUDIT | FAN_INFO | (FAN_ERRNO_MASK << FAN_ERRNO_SHIFT);
        if response & !valid != 0 {
            return Err(LxError::EINVAL);
        }
        match response & (FAN_ALLOW | FAN_DENY) {
            FAN_ALLOW => {
                if errno != 0 {
                    return Err(LxError::EINVAL);
                }
            }
            FAN_DENY => {
                if errno != 0 && self.priority != Priority::PreContent {
                    return Err(LxError::EINVAL);
                }
                match errno {
                    0 => {}
                    e if [
                        LxError::EIO as u32,
                        LxError::EPERM as u32,
                        LxError::EBUSY as u32,
                        LxError::ETXTBSY as u32,
                        LxError::EAGAIN as u32,
                        LxError::ENOSPC as u32,
                        LxError::EDQUOT as u32,
                    ]
                    .contains(&e) => {}
                    _ => return Err(LxError::EINVAL),
                }
            }
            _ => return Err(LxError::EINVAL),
        }
        if response & FAN_AUDIT != 0 && !self.has(FAN_ENABLE_AUDIT) {
            return Err(LxError::EINVAL);
        }
        let ret = if response & FAN_INFO != 0 {
            // Only `FAN_RESPONSE_INFO_AUDIT_RULE` (12 bytes) exists, and it
            // is what the caller passed whole or nothing.
            if info_len != 12 {
                return Err(LxError::EINVAL);
            }
            if fd == FAN_NOFD {
                return Ok(info_len);
            }
            info_len
        } else {
            0
        };
        if fd < 0 {
            return Err(LxError::EINVAL);
        }
        let found = {
            let mut inner = self.inner.lock();
            let at = inner.access.iter().position(|p| p.fd() == fd);
            at.map(|i| inner.access.remove(i))
        };
        match found {
            Some(p) => {
                p.answer(response & !FAN_INFO);
                Ok(ret)
            }
            None => Err(LxError::ENOENT),
        }
    }

    /// `fanotify_release`: what the last close does: every permission
    /// event, read or not, is allowed, and every mark goes.
    fn release(&self) {
        let (access, queued, marks) = {
            let mut inner = self.inner.lock();
            inner.shutdown = true;
            let access: Vec<_> = core::mem::take(&mut inner.access);
            let queued: Vec<_> = inner.queue.drain(..).collect();
            let marks: Vec<_> = core::mem::take(&mut inner.marks).into_iter().collect();
            (access, queued, marks)
        };
        for p in access {
            p.answer(FAN_ALLOW);
        }
        for ev in queued {
            if let Some(p) = ev.perm() {
                p.answer(FAN_ALLOW);
            }
        }
        for (key, mark) in marks {
            marks::detach(key, self.id, &mark);
            self.mark_put();
        }
        self.readable();
    }
}

impl Drop for Fanotify {
    fn drop(&mut self) {
        GROUPS.fetch_sub(1, Ordering::Relaxed);
        self.release();
        ucount_put(&self.userns_chain, self.owner.euid, false);
    }
}

/// The reader's side: what a read needs to open event files and pidfds.
pub trait Reader: Sync {
    /// A descriptor for `target`, opened with `flags` and reporting nothing.
    fn open_event_file(&self, target: &Target, flags: OpenFlags) -> LxResult<i32>;
    /// A pidfd of the process `koid`, if it still has one to give
    /// (`FAN_NOPIDFD` when it is gone, `FAN_EPIDFD` when it cannot).
    fn open_pidfd(&self, pid: &event::Pid) -> LxResult<i32>;
    /// Closes `fd` again, for a read that failed after opening it.
    fn close(&self, fd: i32);
    /// `pid_vnr`: how the reader names the process or thread `koid`.
    fn pid_vnr(&self, koid: u64) -> u32;
    /// The reader's own process.
    fn tgid(&self) -> u64;
}

impl Fanotify {
    /// `fanotify_read` into `buf`, with `reader` to open what the events
    /// carry.
    pub async fn read_events(&self, buf: &mut [u8], reader: &dyn Reader) -> LxResult<usize> {
        let mut at = 0;
        loop {
            let ev = match self.take_one(buf.len() - at) {
                Ok(Some(ev)) => ev,
                Ok(None) => {
                    self.readable();
                    if at > 0 {
                        return Ok(at);
                    }
                    if self.file_flags.lock().non_block() {
                        return Err(LxError::EAGAIN);
                    }
                    let bus = self.eventbus.clone();
                    crate::sync::wait_for_event(bus, BusEvent::READABLE).await?;
                    continue;
                }
                Err(e) => {
                    self.readable();
                    return if at > 0 { Ok(at) } else { Err(e) };
                }
            };
            let res = ev.copy_out(self, &mut buf[at..], reader);
            if let Some(p) = ev.perm() {
                match res {
                    Ok(_) if p.fd() >= 0 => self.inner.lock().access.push(p.clone()),
                    _ => p.answer(FAN_DENY),
                }
            }
            match res {
                Ok(n) => at += n,
                Err(e) => {
                    self.readable();
                    return if at > 0 && e != LxError::EFAULT {
                        Ok(at)
                    } else {
                        Err(e)
                    };
                }
            }
        }
    }

    /// The group's flags, for `fdinfo` and the reader.
    pub fn flags(&self) -> u32 {
        self.flags
    }
}

#[async_trait]
impl FileLike for Fanotify {
    fn flags(&self) -> OpenFlags {
        *self.file_flags.lock()
    }

    fn link_name(&self) -> String {
        String::from("anon_inode:[fanotify]")
    }

    /// `fanotify_show_fdinfo`: the group's flags, then a line per mark.
    fn fdinfo(&self) -> String {
        use core::fmt::Write;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "fanotify flags:{:x} event-flags:{:x}",
            self.flags & FANOTIFY_INIT_FLAGS,
            self.event_f_flags.bits()
        );
        let marks: Vec<(ObjKey, marks::MarkState)> = self
            .inner
            .lock()
            .marks
            .iter()
            .map(|(k, m)| (*k, *m.state.lock()))
            .collect();
        for (key, st) in marks {
            let mut mflags = 0;
            if st.flags & marks::SURV_MODIFY != 0 {
                mflags |= FAN_MARK_IGNORED_SURV_MODIFY;
            }
            if st.flags & marks::NO_IREF != 0 {
                mflags |= FAN_MARK_EVICTABLE;
            }
            if st.flags & marks::HAS_IGNORE_FLAGS != 0 {
                mflags |= FAN_MARK_IGNORE;
            }
            let tail = alloc::format!(
                "mflags:{:x} mask:{:x} ignored_mask:{:x}",
                mflags,
                st.mask,
                st.ignore
            );
            match key {
                ObjKey::Inode((dev, ino)) => {
                    let fh = handle_of((dev, ino));
                    let mut hex = String::new();
                    for b in fh.bytes.iter() {
                        let _ = write!(hex, "{:02x}", b);
                    }
                    let _ = writeln!(
                        out,
                        "fanotify ino:{:x} sdev:{:x} {} fhandle-bytes:{:x} fhandle-type:{:x} f_handle:{}",
                        ino, dev, tail, HANDLE_BYTES, fh.ty, hex
                    );
                }
                ObjKey::Mount(id) => {
                    let _ = writeln!(out, "fanotify mnt_id:{:x} {}", id as u32, tail);
                }
                ObjKey::Sb(dev) => {
                    let _ = writeln!(out, "fanotify sdev:{:x} {}", dev, tail);
                }
            }
        }
        out
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.file_flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, _buf: &mut [u8]) -> LxResult<usize> {
        // Reads come through `sys_read`, which knows the reader.
        Err(LxError::EINVAL)
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        if buf.len() < 8 {
            return Err(LxError::EINVAL);
        }
        let fd = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let response = u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let info = buf.len() - 8;
        if response & FAN_INFO != 0 && info == 12 {
            // `struct fanotify_response_info_audit_rule`: its header must
            // say what it is.
            let (ty, pad, len) = (buf[8], buf[9], u16::from_ne_bytes([buf[10], buf[11]]));
            if ty != 1 || pad != 0 || len != 12 {
                return Err(LxError::EINVAL);
            }
        }
        let n = self.respond(fd, response, info)?;
        Ok(8 + n)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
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
            crate::sync::wait_for_event(bus, BusEvent::READABLE).await?;
        }
    }

    fn ioctl(&self, request: usize, arg1: usize, _arg2: usize, _arg3: usize) -> LxResult<usize> {
        match request {
            super::ioctl::FIONREAD => {
                // Linux counts a metadata length per queued event.
                let v = (self.inner.lock().queue.len() * event::METADATA_LEN) as i32;
                kernel_hal::user::UserOutPtr::<i32>::from(arg1)
                    .write(v)
                    .map_err(|_| LxError::EFAULT)?;
                Ok(0)
            }
            _ => Err(LxError::ENOTTY),
        }
    }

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

/// The inode `key` is gone for good (`fsnotify_inoderemove`): its
/// `FAN_DELETE_SELF`, then its marks go.
pub fn inode_removed(key: crate::fs::inotify::WatchKey, dir: bool) {
    if !marks::active() {
        return;
    }
    fsnotify(Source::Inode {
        obj: Obj {
            key,
            is_dir: dir,
            reg_or_dir: true,
            target: None,
        },
        mask: FAN_DELETE_SELF,
    });
    marks::inode_gone(key);
}

#[cfg(test)]
mod tests;
