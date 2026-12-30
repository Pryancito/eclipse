//! Marks: which group watches which inode, mount or filesystem, and what
//! `fanotify_mark` checks before it adds or takes one away.

use super::*;
use crate::fs::inotify::WatchKey;
use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use lock::Mutex;

/// What a mark is on (`FSNOTIFY_OBJ_TYPE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObjKey {
    Inode(WatchKey),
    /// A mount, by [`crate::fs::mount_id_of`].
    Mount(usize),
    /// A filesystem, by its device.
    Sb(usize),
}

/// `FSNOTIFY_MARK_FLAG_HAS_IGNORE_FLAGS`: the ignore mask's `FAN_ONDIR` and
/// `FAN_EVENT_ON_CHILD` mean what they say (`FAN_MARK_IGNORE`).
pub const HAS_IGNORE_FLAGS: u32 = 1;
/// `FSNOTIFY_MARK_FLAG_IGNORED_SURV_MODIFY`.
pub const SURV_MODIFY: u32 = 2;
/// `FSNOTIFY_MARK_FLAG_NO_IREF`: an evictable mark.
pub const NO_IREF: u32 = 4;
/// `FSNOTIFY_MARK_FLAG_WEAK_FSID`.
pub const WEAK_FSID: u32 = 8;

/// One group's mark on one object.
pub struct Mark {
    pub(crate) state: Mutex<MarkState>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MarkState {
    pub mask: u32,
    pub ignore: u32,
    pub flags: u32,
}

impl MarkState {
    /// `fsnotify_ignored_events`.
    fn ignored_events(&self) -> u32 {
        self.ignore & ALL_FSNOTIFY_EVENTS
    }

    /// `fsnotify_calc_mask`: what the object must report for this mark.
    pub fn calc_mask(&self) -> u32 {
        let mut mask = self.mask;
        if self.ignored_events() == 0 {
            return mask;
        }
        if self.flags & SURV_MODIFY == 0 {
            mask |= FAN_MODIFY;
        }
        mask | self.ignore
    }

    /// `fsnotify_ignore_mask`.
    fn ignore_mask(&self) -> u32 {
        let mut ignore = self.ignore;
        if self.flags & HAS_IGNORE_FLAGS != 0 {
            return ignore;
        }
        ignore |= FAN_ONDIR;
        ignore &= !FAN_EVENT_ON_CHILD;
        ignore |= self.mask & FAN_EVENT_ON_CHILD;
        ignore
    }

    /// `fsnotify_effective_ignore_mask`.
    pub fn effective_ignore(&self, is_dir: bool, kind: IterType) -> u32 {
        let ignore = self.ignored_events();
        if ignore == 0 {
            return 0;
        }
        if !is_dir && kind != IterType::Parent {
            return ignore;
        }
        let ignore = self.ignore_mask();
        if !mask_applicable(ignore, is_dir, kind) {
            return 0;
        }
        ignore & ALL_FSNOTIFY_EVENTS
    }
}

/// How a mark took part in an event (`FSNOTIFY_ITER_TYPE_*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IterType {
    Inode = 0,
    Mount = 1,
    Sb = 2,
    Parent = 3,
    Inode2 = 4,
}

/// `fsnotify_mask_applicable`.
pub fn mask_applicable(mask: u32, is_dir: bool, kind: IterType) -> bool {
    if is_dir && mask & FAN_ONDIR == 0 {
        return false;
    }
    if kind == IterType::Parent && mask & FAN_EVENT_ON_CHILD == 0 {
        return false;
    }
    true
}

/// A mark as the registry holds it.
#[derive(Clone)]
pub(crate) struct Entry {
    pub gid: u64,
    pub group: Weak<Fanotify>,
    pub mark: Arc<Mark>,
    /// Its group may take permission events ([`PERM_COUNT`]).
    pub perm: bool,
}

/// Every mark on the machine, by object.
static MARKS: Mutex<BTreeMap<ObjKey, Vec<Entry>>> = Mutex::new(BTreeMap::new());
/// How many marks exist: zero lets every hook skip.
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// How many marks belong to groups that may take permission events.
static PERM_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Whether any mark exists.
pub fn active() -> bool {
    COUNT.load(Ordering::Relaxed) != 0
}

/// Whether any group that may ask permission has a mark: what a read,
/// an open or an exec asks before it waits for anybody.
pub fn perm_active() -> bool {
    PERM_COUNT.load(Ordering::Relaxed) != 0
}

/// The marks on `key`, copied out.
pub(crate) fn on(key: ObjKey) -> Vec<Entry> {
    MARKS.lock().get(&key).cloned().unwrap_or_default()
}

/// The union of what every mark on `key` asks for
/// (`fsnotify_conn_mask`), for the cheap checks of a hook.
pub(crate) fn conn_mask(key: ObjKey) -> u32 {
    let all = MARKS.lock();
    all.get(&key).map_or(0, |list| {
        list.iter()
            .fold(0, |m, e| m | e.mark.state.lock().calc_mask())
    })
}

fn attach(key: ObjKey, group: &Arc<Fanotify>, mark: &Arc<Mark>) {
    MARKS.lock().entry(key).or_default().push(Entry {
        gid: group.id(),
        group: Arc::downgrade(group),
        mark: mark.clone(),
        perm: group.priority != Priority::Normal,
    });
    COUNT.fetch_add(1, Ordering::Relaxed);
    if group.priority != Priority::Normal {
        PERM_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Takes group `gid`'s `mark` off `key`.
pub(crate) fn detach(key: ObjKey, gid: u64, mark: &Arc<Mark>) {
    let mut all = MARKS.lock();
    if let Some(list) = all.get_mut(&key) {
        if let Some(i) = list
            .iter()
            .position(|e| e.gid == gid && Arc::ptr_eq(&e.mark, mark))
        {
            let e = list.remove(i);
            COUNT.fetch_sub(1, Ordering::Relaxed);
            // Asked of the entry: a group being dropped has no strong
            // reference left to ask.
            if e.perm {
                PERM_COUNT.fetch_sub(1, Ordering::Relaxed);
            }
        }
        if list.is_empty() {
            all.remove(&key);
        }
    }
}

/// Every mark on the inode `key` goes (`__fsnotify_inode_delete`): the
/// inode is gone.
pub fn inode_gone(key: WatchKey) {
    if !active() {
        return;
    }
    for e in on(ObjKey::Inode(key)) {
        if let Some(g) = e.group.upgrade() {
            g.forget_mark(ObjKey::Inode(key));
        } else {
            detach(ObjKey::Inode(key), e.gid, &e.mark);
        }
    }
}

/// The evictable marks on inode `key` go: its inode left the caches.
pub fn inode_evicted(key: WatchKey) {
    if !active() {
        return;
    }
    for e in on(ObjKey::Inode(key)) {
        if e.mark.state.lock().flags & NO_IREF == 0 {
            continue;
        }
        if let Some(g) = e.group.upgrade() {
            g.forget_mark(ObjKey::Inode(key));
        }
    }
}

/// `drop_caches`: every inode with only evictable marks and no open file
/// leaves the caches, and its marks with it.
pub fn drop_evictable() {
    if !active() {
        return;
    }
    for key in evictable_inodes() {
        if !crate::fs::inotify::registry::is_open(key) {
            inode_evicted(key);
        }
    }
}

/// The inodes with evictable marks, for `drop_caches` to drop.
pub fn evictable_inodes() -> Vec<WatchKey> {
    let all = MARKS.lock();
    all.iter()
        .filter_map(|(k, list)| match k {
            ObjKey::Inode(key)
                if list
                    .iter()
                    .all(|e| e.mark.state.lock().flags & NO_IREF != 0) =>
            {
                Some(*key)
            }
            _ => None,
        })
        .collect()
}

/// What the system call found the mark to be on.
pub struct MarkTarget {
    /// The inode's key.
    pub key: WatchKey,
    pub is_dir: bool,
    /// A regular file or a directory (pre-content events take nothing
    /// else).
    pub is_reg: bool,
    /// Its filesystem's device, what a filesystem mark is on.
    pub dev: usize,
    /// The mount it was reached through.
    pub mount: usize,
    /// `statfs`'s `f_fsid` of it, and of its filesystem's root.
    pub fsid: Fsid,
    pub root_fsid: Fsid,
    /// Its filesystem can encode a handle of it, and find it by one.
    pub handles: bool,
    /// An internal filesystem no mount shows (`SB_NOUSER`): pipes, sockets.
    pub nouser: bool,
    /// Permission events would deadlock on its filesystem
    /// (`FS_DISALLOW_NOTIFY_PERM`: procfs).
    pub no_perm: bool,
    /// Its filesystem takes pre-content events (`SB_I_ALLOW_HSM`).
    pub hsm: bool,
    /// Somebody has it open for writing.
    pub open_for_write: bool,
    /// The caller has `CAP_SYS_ADMIN` in the filesystem's user namespace.
    pub admin_in_fs_ns: bool,
}

/// What `fanotify_mark` checks of its flags and mask alone, before it
/// looks at the descriptor: the mask it will use and the bits a remove
/// may not take (`umask`).
pub fn check_args(flags: u32, mask: u64) -> LxResult<(u32, u32)> {
    if mask >> 32 != 0 {
        return Err(LxError::EINVAL);
    }
    let mut mask = mask as u32;
    if flags & !FANOTIFY_MARK_FLAGS != 0 {
        return Err(LxError::EINVAL);
    }
    let mark_type = flags & FANOTIFY_MARK_TYPE_BITS;
    if ![
        FAN_MARK_INODE,
        FAN_MARK_MOUNT,
        FAN_MARK_FILESYSTEM,
        FAN_MARK_MNTNS,
    ]
    .contains(&mark_type)
    {
        return Err(LxError::EINVAL);
    }
    match flags & FANOTIFY_MARK_CMD_BITS {
        FAN_MARK_ADD | FAN_MARK_REMOVE => {
            if mask == 0 {
                return Err(LxError::EINVAL);
            }
        }
        FAN_MARK_FLUSH => {
            if flags & !(FANOTIFY_MARK_TYPE_BITS | FAN_MARK_FLUSH) != 0 {
                return Err(LxError::EINVAL);
            }
        }
        _ => return Err(LxError::EINVAL),
    }
    let valid = FANOTIFY_EVENTS | FANOTIFY_EVENT_FLAGS | FANOTIFY_PERM_EVENTS;
    if mask & !valid != 0 {
        return Err(LxError::EINVAL);
    }
    let ignore = flags & FANOTIFY_MARK_IGNORE_BITS;
    if ignore == FANOTIFY_MARK_IGNORE_BITS {
        return Err(LxError::EINVAL);
    }
    let mut umask = 0;
    if ignore == FAN_MARK_IGNORED_MASK {
        mask &= !FANOTIFY_EVENT_FLAGS;
        umask = FANOTIFY_EVENT_FLAGS;
    }
    Ok((mask, umask))
}

impl Fanotify {
    /// What `fanotify_mark` checks against the group, once it has it.
    /// `admin` is `CAP_SYS_ADMIN` in the user namespace the group was
    /// made in.
    pub fn check_mark(&self, flags: u32, mask: u32, admin: bool) -> LxResult<()> {
        let mark_type = flags & FANOTIFY_MARK_TYPE_BITS;
        if self.has(FAN_REPORT_MNT) {
            if mask & !FANOTIFY_MOUNT_EVENTS != 0 {
                return Err(LxError::EINVAL);
            }
            if mark_type != FAN_MARK_MNTNS {
                return Err(LxError::EINVAL);
            }
        } else {
            if mask & FANOTIFY_MOUNT_EVENTS != 0 {
                return Err(LxError::EINVAL);
            }
            if mark_type == FAN_MARK_MNTNS {
                return Err(LxError::EINVAL);
            }
        }
        if (!admin || self.has(FANOTIFY_UNPRIV)) && mark_type != FAN_MARK_INODE {
            return Err(LxError::EPERM);
        }
        if mask & FANOTIFY_PERM_EVENTS != 0 && self.priority == Priority::Normal {
            return Err(LxError::EINVAL);
        }
        if mask & FANOTIFY_PRE_CONTENT_EVENTS != 0 && self.priority == Priority::Content {
            return Err(LxError::EINVAL);
        }
        if mask & FAN_FS_ERROR != 0 && mark_type != FAN_MARK_FILESYSTEM {
            return Err(LxError::EINVAL);
        }
        if flags & FAN_MARK_EVICTABLE != 0 && mark_type != FAN_MARK_INODE {
            return Err(LxError::EINVAL);
        }
        let fid_mode = self.fid_mode();
        if mask & !(FANOTIFY_FD_EVENTS | FANOTIFY_MOUNT_EVENTS | FANOTIFY_EVENT_FLAGS) != 0
            && (fid_mode == 0 || mark_type == FAN_MARK_MOUNT)
        {
            return Err(LxError::EINVAL);
        }
        if mask & FAN_RENAME != 0 && fid_mode & FAN_REPORT_NAME == 0 {
            return Err(LxError::EINVAL);
        }
        if mask & FANOTIFY_PRE_CONTENT_EVENTS != 0 && mask & FAN_ONDIR != 0 {
            return Err(LxError::EINVAL);
        }
        Ok(())
    }

    /// `FAN_MARK_FLUSH`: every mark of one type goes.
    pub fn flush(&self, flags: u32) {
        let mark_type = flags & FANOTIFY_MARK_TYPE_BITS;
        let gone: Vec<(ObjKey, Arc<Mark>)> = {
            let mut inner = self.inner.lock();
            let keys: Vec<ObjKey> = inner
                .marks
                .keys()
                .filter(|k| match k {
                    ObjKey::Inode(_) => mark_type == FAN_MARK_INODE,
                    ObjKey::Mount(_) => mark_type == FAN_MARK_MOUNT,
                    ObjKey::Sb(_) => mark_type == FAN_MARK_FILESYSTEM,
                })
                .copied()
                .collect();
            keys.into_iter()
                .filter_map(|k| inner.marks.remove(&k).map(|m| (k, m)))
                .collect()
        };
        for (k, m) in gone {
            detach(k, self.id(), &m);
            self.mark_put();
        }
    }

    /// The mark on `key` goes without a word.
    pub(crate) fn forget_mark(&self, key: ObjKey) {
        let m = self.inner.lock().marks.remove(&key);
        if let Some(m) = m {
            detach(key, self.id(), &m);
            self.mark_put();
        }
    }

    /// The rest of `fanotify_mark` once the path is found: an add or a
    /// remove of `mask` on `t`.
    pub fn apply_mark(
        &self,
        flags: u32,
        mut mask: u32,
        mut umask: u32,
        t: &MarkTarget,
    ) -> LxResult<()> {
        let mark_type = flags & FANOTIFY_MARK_TYPE_BITS;
        let cmd = flags & FANOTIFY_MARK_CMD_BITS;
        let ignore = flags & FANOTIFY_MARK_IGNORE_BITS;
        let fid_mode = self.fid_mode();
        if cmd == FAN_MARK_ADD {
            self.events_supported(t, mask, flags)?;
        }
        let mut weak = false;
        if fid_mode != 0 {
            // `fanotify_test_fsid`
            if t.fsid == (0, 0) {
                weak = true;
                if mark_type != FAN_MARK_INODE {
                    return Err(LxError::ENODEV);
                }
            } else if t.fsid != t.root_fsid {
                weak = true;
                if mark_type != FAN_MARK_INODE {
                    return Err(LxError::EXDEV);
                }
            }
            // `fanotify_test_fid`
            if !t.handles {
                return Err(LxError::EOPNOTSUPP);
            }
        }
        let obj = match mark_type {
            FAN_MARK_MOUNT => {
                if !t.admin_in_fs_ns {
                    return Err(LxError::EPERM);
                }
                ObjKey::Mount(t.mount)
            }
            FAN_MARK_FILESYSTEM => {
                if !t.admin_in_fs_ns {
                    return Err(LxError::EPERM);
                }
                ObjKey::Sb(t.dev)
            }
            _ => ObjKey::Inode(t.key),
        };
        let inode = matches!(obj, ObjKey::Inode(_));
        if cmd == FAN_MARK_ADD && ignore != 0 && flags & FAN_MARK_IGNORED_SURV_MODIFY == 0 {
            if ignore == FAN_MARK_IGNORE && (!inode || t.is_dir) {
                return Err(if inode {
                    LxError::EISDIR
                } else {
                    LxError::EINVAL
                });
            }
            if inode && t.open_for_write {
                return Ok(());
            }
        }
        if !inode || !t.is_dir {
            mask &= !FAN_EVENT_ON_CHILD;
            umask = FAN_EVENT_ON_CHILD;
            if fid_mode & FAN_REPORT_DIR_FID != 0 && cmd == FAN_MARK_ADD && ignore == 0 {
                mask |= FAN_EVENT_ON_CHILD;
            }
        }
        match cmd {
            FAN_MARK_ADD => self.add_mark(obj, mask, flags, weak),
            _ => self.remove_mark(obj, mask, flags, umask),
        }
    }

    /// `fanotify_events_supported`.
    fn events_supported(&self, t: &MarkTarget, mask: u32, flags: u32) -> LxResult<()> {
        let mark_type = flags & FANOTIFY_MARK_TYPE_BITS;
        let strict = self.has(FAN_REPORT_TARGET_FID)
            || mask & FAN_RENAME != 0
            || flags & FAN_MARK_IGNORE != 0;
        if mask & FANOTIFY_PRE_CONTENT_EVENTS != 0 {
            if !t.hsm {
                return Err(LxError::EOPNOTSUPP);
            }
            if !t.is_dir && !t.is_reg {
                return Err(LxError::EINVAL);
            }
        }
        if mask & FANOTIFY_PERM_EVENTS != 0 && t.no_perm {
            return Err(LxError::EINVAL);
        }
        if mark_type != FAN_MARK_INODE && t.nouser {
            return Err(LxError::EINVAL);
        }
        if strict
            && mark_type == FAN_MARK_INODE
            && !t.is_dir
            && mask & FANOTIFY_DIRONLY_EVENT_BITS != 0
        {
            return Err(LxError::ENOTDIR);
        }
        Ok(())
    }

    fn add_mark(&self, obj: ObjKey, mask: u32, flags: u32, weak: bool) -> LxResult<()> {
        let Some(me) = self.me() else {
            return Err(LxError::EBADF);
        };
        let mut inner = self.inner.lock();
        let (mark, new) = match inner.marks.get(&obj) {
            Some(m) => (m.clone(), false),
            None => {
                // `fanotify_set_mark_fsid`: weak and strong fsids do not
                // mix in one group.
                if let Some(other) = inner.marks.values().next() {
                    let other_weak = other.state.lock().flags & WEAK_FSID != 0;
                    if self.fid_mode() != 0 && other_weak != weak {
                        return Err(LxError::EXDEV);
                    }
                }
                if !self.mark_get() {
                    return Err(LxError::ENOSPC);
                }
                let mut st = MarkState::default();
                if flags & FAN_MARK_EVICTABLE != 0 {
                    st.flags |= NO_IREF;
                }
                if weak {
                    st.flags |= WEAK_FSID;
                }
                let m = Arc::new(Mark {
                    state: Mutex::new(st),
                });
                inner.marks.insert(obj, m.clone());
                (m, true)
            }
        };
        let res = {
            let mut st = mark.state.lock();
            // `fanotify_may_update_existing_mark`
            if flags & FAN_MARK_EVICTABLE != 0 && st.flags & NO_IREF == 0 {
                Err(LxError::EEXIST)
            } else if flags & FAN_MARK_IGNORED_MASK != 0 && st.flags & HAS_IGNORE_FLAGS != 0 {
                Err(LxError::EEXIST)
            } else if flags & FAN_MARK_IGNORE != 0
                && flags & FAN_MARK_IGNORED_SURV_MODIFY == 0
                && st.flags & SURV_MODIFY != 0
            {
                Err(LxError::EEXIST)
            } else if (mask | st.mask) & FANOTIFY_PRE_CONTENT_EVENTS != 0
                && (mask | st.mask) & FAN_ONDIR != 0
            {
                Err(LxError::EEXIST)
            } else {
                let ignore = flags & FANOTIFY_MARK_IGNORE_BITS;
                if ignore == 0 {
                    st.mask |= mask;
                } else {
                    st.ignore |= mask;
                }
                if ignore == FAN_MARK_IGNORE {
                    st.flags |= HAS_IGNORE_FLAGS;
                }
                if ignore != 0 && flags & FAN_MARK_IGNORED_SURV_MODIFY != 0 {
                    st.flags |= SURV_MODIFY;
                }
                if flags & FAN_MARK_EVICTABLE == 0 {
                    st.flags &= !NO_IREF;
                }
                Ok(())
            }
        };
        drop(inner);
        if new {
            attach(obj, &me, &mark);
        }
        res
    }

    fn remove_mark(&self, obj: ObjKey, mask: u32, flags: u32, umask: u32) -> LxResult<()> {
        let mut inner = self.inner.lock();
        let Some(mark) = inner.marks.get(&obj).cloned() else {
            return Err(LxError::ENOENT);
        };
        let destroy = {
            let mut st = mark.state.lock();
            let mask = mask & !umask;
            if flags & FANOTIFY_MARK_IGNORE_BITS == 0 {
                st.mask &= !mask;
            } else {
                st.ignore &= !mask;
            }
            (st.mask | st.ignore) & !umask == 0
        };
        if destroy {
            inner.marks.remove(&obj);
        }
        drop(inner);
        if destroy {
            detach(obj, self.id(), &mark);
            self.mark_put();
        }
        Ok(())
    }
}
