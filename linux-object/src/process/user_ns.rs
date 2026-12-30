//! User namespaces (`CLONE_NEWUSER`, `unshare(CLONE_NEWUSER)`,
//! `/proc/<pid>/{uid_map,gid_map,setgroups}`).
//!
//! As in Linux, the ids a process holds ([`Credentials`]) and the ids a file
//! is owned by are the kernel's own, the ids of the initial namespace. A user
//! namespace is a window onto them: its `uid_map` and `gid_map` say which
//! kernel ids its processes see, and by which numbers. A process sees a
//! kernel id the map leaves out as the overflow id (65534, `nobody`), and
//! cannot take one on.
//!
//! What a user namespace gives is capabilities over what it owns, and
//! nothing else. Its first process holds every capability *in it*: over the
//! mount namespaces it owns (bubblewrap's mounts and `pivot_root`), over the
//! namespaces made under it, and to move between the ids its maps allow. A
//! check against the machine ([`Credentials::capable`]) still asks for the
//! capability in the initial namespace, which a process in another one never
//! holds. So an unprivileged user that makes one gets a sandbox to build, and
//! no more power over the rest of the machine than it had.
//!
//! Not here yet: a capability over an inode by its own ids
//! (`capable_wrt_inode_uidgid`, `CAP_DAC_OVERRIDE` or `CAP_CHOWN` inside the
//! namespace over files whose owner it maps) is refused; ids in socket
//! credentials (`SO_PEERCRED`, `SCM_CREDENTIALS`) are not translated.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use kernel_hal::sync::RwLock;
use lazy_static::lazy_static;
use lock::Mutex;

use crate::error::{LxError, LxResult};

/// The id a process sees for a kernel id its namespace does not map
/// (`/proc/sys/kernel/overflowuid`).
pub const OVERFLOW_ID: u32 = 65534;

/// How deep namespaces may nest: Linux's 32 levels below the initial one.
pub const MAX_DEPTH: u32 = 32;

/// How many extents one map may have (`UID_GID_MAP_MAX_EXTENTS`).
pub const MAX_EXTENTS: usize = 340;

/// `/proc/<pid>/ns/user` of the initial namespace (`PROC_USER_INIT_INO`).
pub const INIT_INUM: u64 = 0xEFFF_FFFD;

static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF100_0000);

/// How many user namespaces may exist beside the initial one
/// (`/proc/sys/user/max_user_namespaces`).
pub static MAX_USER_NAMESPACES: AtomicU32 = AtomicU32::new(63_000);
static USER_NAMESPACES: AtomicU32 = AtomicU32::new(0);

lazy_static! {
    static ref INITIAL: Arc<UserNamespace> = Arc::new(UserNamespace {
        parent: None,
        level: 0,
        owner: 0,
        group: 0,
        inum: INIT_INUM,
        uid_map: RwLock::new(None),
        gid_map: RwLock::new(None),
        setgroups_denied: AtomicBool::new(false),
        writing: Mutex::new(()),
    });
}

/// One run of a map: `count` ids from `first` in the namespace are the
/// kernel ids from `lower`. (In `/proc/<pid>/uid_map` the second column
/// names `lower` as the parent namespace sees it.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub first: u32,
    pub lower: u32,
    pub count: u32,
}

impl Extent {
    fn down(&self, id: u32) -> Option<u32> {
        let off = id.checked_sub(self.first)?;
        (off < self.count).then(|| self.lower + off)
    }

    fn up(&self, kid: u32) -> Option<u32> {
        let off = kid.checked_sub(self.lower)?;
        (off < self.count).then(|| self.first + off)
    }
}

/// Which of the two maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdKind {
    Uid,
    Gid,
}

/// A user namespace: see the module.
pub struct UserNamespace {
    parent: Option<Arc<UserNamespace>>,
    level: u32,
    /// The kernel uid and gid of the process that made it, which hold
    /// every capability in it from its parent (`ns->owner`, `ns->group`).
    owner: u32,
    group: u32,
    inum: u64,
    /// Written once; `None` until then (and in the initial namespace, which
    /// maps every id to itself).
    uid_map: RwLock<Option<Arc<Vec<Extent>>>>,
    gid_map: RwLock<Option<Arc<Vec<Extent>>>>,
    /// `/proc/<pid>/setgroups` says `deny`: nobody in it may call
    /// `setgroups(2)`, which is what lets an unprivileged owner map its own
    /// gid (it could otherwise drop a group that denies it a file).
    setgroups_denied: AtomicBool,
    /// Held while a map or `setgroups` is written, so a map is written once.
    writing: Mutex<()>,
}

impl core::fmt::Debug for UserNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "UserNamespace({:#x}, level {})", self.inum, self.level)
    }
}

/// Two credentials are in the same namespace when it is the same one.
impl PartialEq for UserNamespace {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::eq(self, other)
    }
}
impl Eq for UserNamespace {}

impl Drop for UserNamespace {
    fn drop(&mut self) {
        if self.parent.is_some() {
            USER_NAMESPACES.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl UserNamespace {
    /// The namespace of the machine.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    pub fn is_initial(&self) -> bool {
        self.parent.is_none()
    }

    pub fn inum(&self) -> u64 {
        self.inum
    }

    /// The kernel uid and gid that made it (`NS_GET_OWNER_UID`).
    pub fn owner(&self) -> (u32, u32) {
        (self.owner, self.group)
    }

    pub fn parent(&self) -> Option<&Arc<UserNamespace>> {
        self.parent.as_ref()
    }

    /// A namespace under `parent`, owned by the kernel ids `owner` and
    /// `group` (`create_user_ns`). `EUSERS` past [`MAX_DEPTH`], `ENOSPC`
    /// past [`MAX_USER_NAMESPACES`].
    pub fn new_child(parent: &Arc<Self>, owner: u32, group: u32) -> LxResult<Arc<Self>> {
        if parent.level >= MAX_DEPTH {
            return Err(LxError::EUSERS);
        }
        let max = MAX_USER_NAMESPACES.load(Ordering::Relaxed);
        if USER_NAMESPACES.fetch_add(1, Ordering::Relaxed) >= max {
            USER_NAMESPACES.fetch_sub(1, Ordering::Relaxed);
            return Err(LxError::ENOSPC);
        }
        Ok(Arc::new(Self {
            parent: Some(parent.clone()),
            level: parent.level + 1,
            owner,
            group,
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            uid_map: RwLock::new(None),
            gid_map: RwLock::new(None),
            setgroups_denied: AtomicBool::new(parent.setgroups_denied.load(Ordering::Relaxed)),
            writing: Mutex::new(()),
        }))
    }

    fn map(&self, kind: IdKind) -> Option<Arc<Vec<Extent>>> {
        match kind {
            IdKind::Uid => self.uid_map.read().clone(),
            IdKind::Gid => self.gid_map.read().clone(),
        }
    }

    /// Whether both its uid and its gid maps have been written.
    pub fn has_maps(&self) -> bool {
        self.map(IdKind::Uid).is_some_and(|m| !m.is_empty())
            && self.map(IdKind::Gid).is_some_and(|m| !m.is_empty())
    }

    /// Whether `other` maps every uid and gid as this one does.
    pub fn same_maps(&self, other: &UserNamespace) -> bool {
        self.map(IdKind::Uid) == other.map(IdKind::Uid)
            && self.map(IdKind::Gid) == other.map(IdKind::Gid)
    }

    /// Whether its `kind` map has been written.
    pub fn has_map(&self, kind: IdKind) -> bool {
        self.is_initial() || self.map(kind).is_some()
    }

    /// The kernel id `id` names in this namespace (`make_kuid`), if any.
    pub fn down(&self, kind: IdKind, id: u32) -> Option<u32> {
        if self.is_initial() {
            return (id != u32::MAX).then_some(id);
        }
        self.map(kind)?.iter().find_map(|e| e.down(id))
    }

    /// The id the kernel id `kid` is in this namespace (`from_kuid`), if it
    /// maps it.
    pub fn up(&self, kind: IdKind, kid: u32) -> Option<u32> {
        if self.is_initial() {
            return Some(kid);
        }
        self.map(kind)?.iter().find_map(|e| e.up(kid))
    }

    /// [`Self::up`], or the overflow id (`from_kuid_munged`).
    pub fn up_or_overflow(&self, kind: IdKind, kid: u32) -> u32 {
        self.up(kind, kid).unwrap_or(OVERFLOW_ID)
    }

    /// Whether this namespace is `other` or one of its ancestors.
    pub fn is_ancestor_of(self: &Arc<Self>, other: &Arc<Self>) -> bool {
        let mut ns = other;
        loop {
            if Arc::ptr_eq(ns, self) {
                return true;
            }
            match &ns.parent {
                Some(p) if p.level >= self.level => ns = p,
                _ => return false,
            }
        }
    }

    /// `cap_capable()`: whether credentials in `cred_ns`, with kernel euid
    /// `euid` and `cap` in their effective set, hold `cap` over what `self`
    /// owns. They do in their own namespace, and in every namespace under
    /// it; in one made by their euid straight under their own namespace
    /// they hold every capability.
    pub fn grants(self: &Arc<Self>, cred_ns: &Arc<Self>, euid: u32, has_cap: bool) -> bool {
        let mut ns = self;
        loop {
            if Arc::ptr_eq(ns, cred_ns) {
                return has_cap;
            }
            if ns.level <= cred_ns.level {
                return false;
            }
            let parent = ns.parent.as_ref().expect("level > 0 has a parent");
            if Arc::ptr_eq(parent, cred_ns) && ns.owner == euid {
                return true;
            }
            ns = parent;
        }
    }

    /// Whether `setgroups(2)` may be called in it (`userns_may_setgroups`):
    /// its gid map is written and `setgroups` does not say `deny`.
    pub fn may_setgroups(&self) -> bool {
        self.is_initial()
            || (self.has_map(IdKind::Gid) && !self.setgroups_denied.load(Ordering::Relaxed))
    }

    /// `/proc/<pid>/setgroups`.
    pub fn setgroups_text(&self) -> &'static str {
        if self.setgroups_denied.load(Ordering::Relaxed) {
            "deny\n"
        } else {
            "allow\n"
        }
    }

    /// A write of `/proc/<pid>/setgroups` by someone who holds
    /// `CAP_SYS_ADMIN` over it (`proc_setgroups_write`): `deny` before the
    /// gid map is written; `allow` only where it already allows.
    pub fn write_setgroups(&self, text: &str) -> LxResult<()> {
        let deny = match text.trim_end_matches('\n') {
            "allow" => false,
            "deny" => true,
            _ => return Err(LxError::EINVAL),
        };
        let _w = self.writing.lock();
        if deny {
            if self.has_map(IdKind::Gid) {
                return Err(LxError::EPERM);
            }
            self.setgroups_denied.store(true, Ordering::Relaxed);
        } else if self.setgroups_denied.load(Ordering::Relaxed) {
            return Err(LxError::EPERM);
        }
        Ok(())
    }

    /// `/proc/<pid>/{uid,gid}_map` as `reader_ns` reads it: each extent's
    /// lower ids as the parent sees them when the reader is in this
    /// namespace, as the reader sees them otherwise (`uid_m_show`).
    pub fn map_text(self: &Arc<Self>, kind: IdKind, reader_ns: &Arc<Self>) -> String {
        let mut out = String::new();
        if self.is_initial() {
            let _ = writeln!(out, "{:>10} {:>10} {:>10}", 0, 0, u32::MAX);
            return out;
        }
        let lower_ns = if Arc::ptr_eq(reader_ns, self) {
            self.parent.clone().expect("not initial")
        } else {
            reader_ns.clone()
        };
        for e in self.map(kind).iter().flat_map(|m| m.iter()) {
            let lower = lower_ns.up(kind, e.lower).unwrap_or(u32::MAX);
            let _ = writeln!(out, "{:>10} {:>10} {:>10}", e.first, lower, e.count);
        }
        out
    }

    /// A write of `/proc/<pid>/{uid,gid}_map` (`map_write` and
    /// `new_idmap_permitted`). `writer_ns` is the writer's namespace,
    /// `writer` its kernel euid and egid, and `cap_in_parent` whether it
    /// holds `CAP_SETUID` (`CAP_SETGID` for the gid map) over the parent.
    /// `cap_in_self` is whether it holds `CAP_SYS_ADMIN` over this one.
    ///
    /// The map is written once. Its lower ids are read in the parent and
    /// must be mapped there. Without the capability over the parent, the
    /// owner may map exactly one id, its own euid (its own egid, once
    /// `setgroups` says `deny`).
    pub fn write_map(
        self: &Arc<Self>,
        kind: IdKind,
        text: &str,
        writer_ns: &Arc<Self>,
        writer: (u32, u32),
        cap_in_parent: bool,
        cap_in_self: bool,
    ) -> LxResult<()> {
        let parent = self.parent.clone().ok_or(LxError::EPERM)?;
        if !Arc::ptr_eq(writer_ns, self) && !Arc::ptr_eq(writer_ns, &parent) {
            return Err(LxError::EPERM);
        }
        let _w = self.writing.lock();
        if self.map(kind).is_some() {
            return Err(LxError::EPERM);
        }
        if !cap_in_self {
            return Err(LxError::EPERM);
        }
        let asked = parse_map(text)?;
        // Lower ids are the parent's: make them the kernel's.
        let mut map = Vec::with_capacity(asked.len());
        for e in &asked {
            let lower = parent
                .down_range(kind, e.lower, e.count)
                .ok_or(LxError::EPERM)?;
            map.push(Extent { lower, ..*e });
        }
        let (euid, egid) = writer;
        let own_one = map.len() == 1
            && map[0].count == 1
            && self.owner == euid
            && match kind {
                IdKind::Uid => map[0].lower == euid,
                IdKind::Gid => {
                    self.setgroups_denied.load(Ordering::Relaxed) && map[0].lower == egid
                }
            };
        if !own_one && !cap_in_parent {
            return Err(LxError::EPERM);
        }
        let map = Some(Arc::new(map));
        match kind {
            IdKind::Uid => *self.uid_map.write() = map,
            IdKind::Gid => *self.gid_map.write() = map,
        }
        Ok(())
    }

    /// The kernel ids `count` ids from `first` name, if they are one run
    /// in this namespace (`map_id_range_down`).
    fn down_range(&self, kind: IdKind, first: u32, count: u32) -> Option<u32> {
        let last = first.checked_add(count - 1)?;
        let lo = self.down(kind, first)?;
        let hi = self.down(kind, last)?;
        (hi.checked_sub(lo)? == count - 1).then_some(lo)
    }
}

/// The lines of a map write: `first lower count`, at most
/// [`MAX_EXTENTS`], none empty, none overflowing, no two overlapping on
/// either side.
pub fn parse_map(text: &str) -> LxResult<Vec<Extent>> {
    let mut out: Vec<Extent> = Vec::new();
    for line in text.lines() {
        let mut words = line.split_ascii_whitespace();
        let mut num = || -> LxResult<u32> {
            words
                .next()
                .and_then(|w| w.parse().ok())
                .ok_or(LxError::EINVAL)
        };
        let e = Extent {
            first: num()?,
            lower: num()?,
            count: num()?,
        };
        if words.next().is_some() || e.count == 0 {
            return Err(LxError::EINVAL);
        }
        let ends = |a: u32| a.checked_add(e.count - 1).filter(|&x| x != u32::MAX);
        if ends(e.first).is_none() || ends(e.lower).is_none() {
            return Err(LxError::EINVAL);
        }
        let overlap = |a: u32, b: u32, n: u32| a < b + n && b < a + e.count;
        if out
            .iter()
            .any(|o| overlap(e.first, o.first, o.count) || overlap(e.lower, o.lower, o.count))
        {
            return Err(LxError::EINVAL);
        }
        out.push(e);
        if out.len() > MAX_EXTENTS {
            return Err(LxError::EINVAL);
        }
    }
    if out.is_empty() {
        return Err(LxError::EINVAL);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
