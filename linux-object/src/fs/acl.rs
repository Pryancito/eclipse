//! POSIX ACLs (`system.posix_acl_access`, `system.posix_acl_default`) on a
//! filesystem that keeps its own extended attributes (a tmpfs), as
//! `fs/posix_acl.c` gives them to `shmem`.
//!
//! The attribute in the inode's store is the truth: `getfacl` reads it and
//! `cp -a` copies it. Every permission check here is made on metadata
//! alone (`(dev, ino)`, owner, mode), so the parsed form of each ACL is also
//! kept in [`REGISTRY`], which only the files that have one are in. A check
//! of a file with no ACL costs one relaxed load ([`ANY`]).
//!
//! As in Linux, the owner, mask (or group, without a mask) and other entries
//! are the mode's bits: they are read from the mode at each check and
//! written back into the attribute at each read, so `chmod` needs no hook.

use crate::error::{LxError, LxResult};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use lock::Mutex;
use rcore_fs::vfs::{FsError, INode, Metadata, XattrCall};

/// The attribute names.
pub const ACL_ACCESS: &str = "system.posix_acl_access";
pub const ACL_DEFAULT: &str = "system.posix_acl_default";

/// `POSIX_ACL_XATTR_VERSION`.
const VERSION: u32 = 2;
/// The entry tags (`include/uapi/linux/posix_acl.h`).
pub const USER_OBJ: u16 = 0x01;
pub const USER: u16 = 0x02;
pub const GROUP_OBJ: u16 = 0x04;
pub const GROUP: u16 = 0x08;
pub const MASK: u16 = 0x10;
pub const OTHER: u16 = 0x20;
/// `ACL_UNDEFINED_ID`.
const UNDEFINED_ID: u32 = u32::MAX;

/// One entry: tag, permission bits (`0o7`), and the id of a named entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

/// A parsed, valid ACL, entries in the order `posix_acl_valid` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Acl(pub Vec<Entry>);

/// Why an attribute value is not an ACL: `EINVAL` (or `EOPNOTSUPP` for a
/// version this does not know, as `posix_acl_from_xattr` answers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AclError {
    Invalid,
    Version,
}

impl Acl {
    /// `posix_acl_from_xattr` + `posix_acl_valid`. `Ok(None)` is an empty
    /// value (a header and no entries), which removes the ACL.
    pub fn parse(value: &[u8]) -> Result<Option<Acl>, AclError> {
        Self::parse_mapped(value, |_, id| Some(id))
    }

    /// [`Self::parse`] with the id of each named entry turned into a kernel
    /// id by `down(tag, id)` (the caller's user namespace), before the order
    /// is judged: an id the namespace does not map is `EINVAL`.
    pub fn parse_mapped(
        value: &[u8],
        down: impl Fn(u16, u32) -> Option<u32>,
    ) -> Result<Option<Acl>, AclError> {
        if value.len() < 4 {
            return Err(AclError::Invalid);
        }
        if u32::from_le_bytes([value[0], value[1], value[2], value[3]]) != VERSION {
            return Err(AclError::Version);
        }
        let body = &value[4..];
        if !body.len().is_multiple_of(8) {
            return Err(AclError::Invalid);
        }
        if body.is_empty() {
            return Ok(None);
        }
        let mut entries = Vec::with_capacity(body.len() / 8);
        for e in body.as_chunks::<8>().0 {
            let tag = u16::from_le_bytes([e[0], e[1]]);
            let perm = u16::from_le_bytes([e[2], e[3]]);
            let id = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
            if perm & !0o7 != 0 {
                return Err(AclError::Invalid);
            }
            let id = match tag {
                USER | GROUP => down(tag, id).ok_or(AclError::Invalid)?,
                USER_OBJ | GROUP_OBJ | MASK | OTHER => UNDEFINED_ID,
                _ => return Err(AclError::Invalid),
            };
            entries.push(Entry { tag, perm, id });
        }
        let acl = Acl(entries);
        acl.valid()?;
        Ok(Some(acl))
    }

    /// `posix_acl_valid`: one owner, one group and one other entry, a mask
    /// when there is any named entry, tags in ascending order and the ids of
    /// each named kind ascending. The same id twice is taken, as Linux takes
    /// it (gVisor `SetACLNonUniqueID`).
    fn valid(&self) -> Result<(), AclError> {
        let mut state = USER_OBJ;
        let mut last_id: Option<u32> = None;
        let (mut named, mut mask) = (false, false);
        for e in &self.0 {
            match e.tag {
                USER_OBJ if state == USER_OBJ => state = USER,
                USER if state == USER => {
                    if last_id.is_some_and(|l| e.id < l) {
                        return Err(AclError::Invalid);
                    }
                    last_id = Some(e.id);
                    named = true;
                }
                GROUP_OBJ if state == USER => {
                    state = GROUP;
                    last_id = None;
                }
                GROUP if state == GROUP => {
                    if last_id.is_some_and(|l| e.id < l) {
                        return Err(AclError::Invalid);
                    }
                    last_id = Some(e.id);
                    named = true;
                }
                MASK if state == GROUP => {
                    state = OTHER;
                    mask = true;
                }
                OTHER if state == OTHER || state == GROUP => {
                    state = 0;
                }
                _ => return Err(AclError::Invalid),
            }
        }
        if state != 0 || (named && !mask) {
            return Err(AclError::Invalid);
        }
        Ok(())
    }

    /// `posix_acl_to_xattr`.
    pub fn to_xattr(&self) -> Vec<u8> {
        self.to_xattr_mapped(|_, id| id)
    }

    /// [`Self::to_xattr`] with each named id as `up(tag, id)` shows it.
    pub fn to_xattr_mapped(&self, up: impl Fn(u16, u32) -> u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + 8 * self.0.len());
        out.extend_from_slice(&VERSION.to_le_bytes());
        for e in &self.0 {
            out.extend_from_slice(&e.tag.to_le_bytes());
            out.extend_from_slice(&e.perm.to_le_bytes());
            let id = match e.tag {
                USER | GROUP => up(e.tag, e.id),
                _ => e.id,
            };
            out.extend_from_slice(&id.to_le_bytes());
        }
        out
    }

    /// `posix_acl_equiv_mode`: the mode bits when the ACL says no more than
    /// a mode can (only the three base entries), else `None`.
    pub fn equiv_mode(&self) -> Option<u16> {
        let mut mode = 0;
        for e in &self.0 {
            match e.tag {
                USER_OBJ => mode |= e.perm << 6,
                GROUP_OBJ => mode |= e.perm << 3,
                OTHER => mode |= e.perm,
                _ => return None,
            }
        }
        Some(mode)
    }

    /// The `0o777` the ACL puts in the mode (`posix_acl_update_mode`): the
    /// owner, the mask (or the group, without one) and other entries.
    pub fn mode_bits(&self) -> u16 {
        let (mut u, mut g, mut m, mut o) = (0, 0, None, 0);
        for e in &self.0 {
            match e.tag {
                USER_OBJ => u = e.perm,
                GROUP_OBJ => g = e.perm,
                MASK => m = Some(e.perm),
                OTHER => o = e.perm,
                _ => {}
            }
        }
        (u << 6) | (m.unwrap_or(g) << 3) | o
    }

    /// The same ACL with its owner, mask (or group) and other entries taken
    /// from `mode`: what the attribute says after a `chmod`
    /// (`posix_acl_chmod`), and what a new file's ACL is after
    /// `posix_acl_create_masq` has been given the masked mode.
    pub fn with_mode(&self, mode: u16) -> Acl {
        let has_mask = self.0.iter().any(|e| e.tag == MASK);
        let mut acl = self.clone();
        for e in &mut acl.0 {
            match e.tag {
                USER_OBJ => e.perm = (mode >> 6) & 7,
                MASK => e.perm = (mode >> 3) & 7,
                GROUP_OBJ if !has_mask => e.perm = (mode >> 3) & 7,
                OTHER => e.perm = mode & 7,
                _ => {}
            }
        }
        acl
    }

    /// `posix_acl_create_masq`: the mode a new file gets from its
    /// directory's default ACL and the mode it asked for (no umask).
    pub fn create_mode(&self, asked: u16) -> u16 {
        self.mode_bits() & asked & 0o777
    }

    /// The ACL as an idmapped mount shows it (`make_vfsuid` of each named
    /// entry); an id the mount does not map matches nobody.
    pub fn through(&self, map: &super::idmap::MntIdmap) -> Acl {
        use crate::process::IdKind;
        Acl(self
            .0
            .iter()
            .map(|e| {
                let kind = match e.tag {
                    USER => Some(IdKind::Uid),
                    GROUP => Some(IdKind::Gid),
                    _ => None,
                };
                let id = kind.map_or(e.id, |k| map.to_vfs(k, e.id).unwrap_or(u32::MAX));
                Entry { id, ..*e }
            })
            .collect())
    }

    /// `posix_acl_permission`, after the owner (who gets the mode's owner
    /// bits, as without an ACL): whether `want` (`0o7`) is granted to a
    /// caller who is `uid` and in the groups `in_group` says, the file being
    /// `owner_uid:owner_gid` with mode `mode`.
    pub fn permits(
        &self,
        uid: u32,
        in_group: impl Fn(u32) -> bool,
        owner_uid: u32,
        owner_gid: u32,
        mode: u16,
        want: u16,
    ) -> bool {
        let acl = self.with_mode(mode);
        let mask = acl.0.iter().find(|e| e.tag == MASK).map(|e| e.perm);
        let masked = |p: u16| p & mask.unwrap_or(7);
        let has = |p: u16| p & want == want;
        if uid == owner_uid {
            return has((mode >> 6) & 7);
        }
        if let Some(e) = acl.0.iter().find(|e| e.tag == USER && e.id == uid) {
            return has(masked(e.perm));
        }
        let mut found = false;
        for e in &acl.0 {
            let member = match e.tag {
                GROUP_OBJ => in_group(owner_gid),
                GROUP => in_group(e.id),
                _ => false,
            };
            if member {
                if has(masked(e.perm)) {
                    return true;
                }
                found = true;
            }
        }
        if found {
            return false;
        }
        has(mode & 7)
    }
}

/// The ACLs of every file that has one, by `(dev, ino)`: the access ACL and
/// the default one.
#[derive(Default, Clone)]
struct Acls {
    access: Option<Arc<Acl>>,
    default: Option<Arc<Acl>>,
}

lazy_static::lazy_static! {
    static ref REGISTRY: Mutex<BTreeMap<(usize, usize), Acls>> = Mutex::new(BTreeMap::new());
}
/// Whether any file has ever had an ACL: the cost of a check without one.
static ANY: AtomicBool = AtomicBool::new(false);

/// Install the hook that forgets the ACLs of a file the filesystem frees.
fn hook() {
    rcore_fs::vfs::set_xattr_gone_hook(forget);
}

/// The file `(dev, ino)` is gone: its ACLs with it.
fn forget(dev: usize, ino: usize) {
    if ANY.load(Ordering::Relaxed) {
        REGISTRY.lock().remove(&(dev, ino));
    }
}

/// Record (or, with `None`, drop) the ACL of kind `name` of `(dev, ino)`.
pub fn remember(dev: usize, ino: usize, name: &str, acl: Option<Acl>) {
    if acl.is_some() && !ANY.swap(true, Ordering::Relaxed) {
        hook();
    }
    if !ANY.load(Ordering::Relaxed) {
        return;
    }
    let mut reg = REGISTRY.lock();
    let slot = reg.entry((dev, ino)).or_default();
    let acl = acl.map(Arc::new);
    if name == ACL_DEFAULT {
        slot.default = acl;
    } else {
        slot.access = acl;
    }
    if slot.access.is_none() && slot.default.is_none() {
        reg.remove(&(dev, ino));
    }
}

/// The access ACL of `(dev, ino)`, if it has one.
pub fn access_acl(dev: usize, ino: usize) -> Option<Arc<Acl>> {
    if !ANY.load(Ordering::Relaxed) {
        return None;
    }
    // Through an overlay: the ACL of the object it stands for.
    let (dev, ino) = crate::fs::overlayfs::real_identity(dev, ino).unwrap_or((dev, ino));
    REGISTRY
        .lock()
        .get(&(dev, ino))
        .and_then(|a| a.access.clone())
}

/// The default ACL of directory `(dev, ino)`, if it has one.
pub fn default_acl(dev: usize, ino: usize) -> Option<Arc<Acl>> {
    if !ANY.load(Ordering::Relaxed) {
        return None;
    }
    // Through an overlay: the ACL of the object it stands for.
    let (dev, ino) = crate::fs::overlayfs::real_identity(dev, ino).unwrap_or((dev, ino));
    REGISTRY
        .lock()
        .get(&(dev, ino))
        .and_then(|a| a.default.clone())
}

/// Write (or, with `None`, take away) the ACL `name` of `inode`, whose
/// metadata is `meta`: the attribute in its store and the registry both.
pub fn store(
    inode: &Arc<dyn INode>,
    meta: &Metadata,
    name: &str,
    acl: Option<Acl>,
) -> LxResult<()> {
    let done = match &acl {
        Some(a) => inode.xattr(XattrCall::Set {
            name,
            value: &a.to_xattr(),
            flags: 0,
        }),
        None => inode.xattr(XattrCall::Remove(name)),
    };
    match done {
        None => return Err(LxError::EOPNOTSUPP),
        Some(Ok(_)) | Some(Err(FsError::EntryNotFound)) => {}
        Some(Err(e)) => return Err(e.into()),
    }
    remember(meta.dev, meta.inode, name, acl);
    Ok(())
}

/// A new file (`meta` already holds its masked mode) under a directory
/// whose default ACL is `def`: its access ACL, unless a mode says as much,
/// and for a directory the default ACL too (`posix_acl_create`).
pub fn inherit(inode: &Arc<dyn INode>, meta: &Metadata, def: &Acl, is_dir: bool) -> LxResult<()> {
    let access = def.with_mode(meta.mode & 0o777);
    if access.equiv_mode().is_none() {
        store(inode, meta, ACL_ACCESS, Some(access))?;
    }
    if is_dir {
        store(inode, meta, ACL_DEFAULT, Some(def.clone()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        Acl(entries
            .iter()
            .map(|&(tag, perm, id)| Entry { tag, perm, id })
            .collect())
        .to_xattr()
    }

    #[test]
    fn a_minimal_acl_is_a_mode() {
        let v = acl(&[(USER_OBJ, 6, 0), (GROUP_OBJ, 4, 0), (OTHER, 0, 0)]);
        let a = Acl::parse(&v).unwrap().unwrap();
        assert_eq!(a.equiv_mode(), Some(0o640));
        assert_eq!(a.mode_bits(), 0o640);
    }

    #[test]
    fn a_named_entry_needs_a_mask_and_order() {
        let no_mask = acl(&[
            (USER_OBJ, 6, 0),
            (USER, 6, 5),
            (GROUP_OBJ, 4, 0),
            (OTHER, 0, 0),
        ]);
        assert_eq!(Acl::parse(&no_mask), Err(AclError::Invalid));
        let unsorted = acl(&[
            (USER_OBJ, 6, 0),
            (USER, 6, 9),
            (USER, 6, 5),
            (GROUP_OBJ, 4, 0),
            (MASK, 6, 0),
            (OTHER, 0, 0),
        ]);
        assert_eq!(Acl::parse(&unsorted), Err(AclError::Invalid));
        let mut bad = acl(&[(USER_OBJ, 6, 0), (GROUP_OBJ, 4, 0), (OTHER, 0, 0)]);
        bad[0] = 1;
        assert_eq!(Acl::parse(&bad), Err(AclError::Version));
        assert_eq!(Acl::parse(&VERSION.to_le_bytes()), Ok(None));
    }

    #[test]
    fn a_named_user_is_limited_by_the_mask() {
        let v = acl(&[
            (USER_OBJ, 7, 0),
            (USER, 7, 1000),
            (GROUP_OBJ, 0, 0),
            (MASK, 5, 0),
            (OTHER, 0, 0),
        ]);
        let a = Acl::parse(&v).unwrap().unwrap();
        let mode = a.mode_bits();
        assert_eq!(mode, 0o750);
        let none = |_| false;
        assert!(a.permits(1000, none, 0, 0, mode, 4));
        assert!(!a.permits(1000, none, 0, 0, mode, 2));
        assert!(!a.permits(1001, none, 0, 0, mode, 4));
        // chmod g-x moves the mask, and the named user with it.
        assert!(!a.permits(1000, none, 0, 0, 0o740, 1));
        assert_eq!(a.with_mode(0o740).mode_bits(), 0o740);
    }

    #[test]
    fn a_group_entry_that_matches_but_does_not_grant_denies() {
        let v = acl(&[
            (USER_OBJ, 7, 0),
            (GROUP_OBJ, 0, 0),
            (GROUP, 4, 50),
            (MASK, 7, 0),
            (OTHER, 7, 0),
        ]);
        let a = Acl::parse(&v).unwrap().unwrap();
        let in50 = |g| g == 50;
        assert!(a.permits(1, in50, 0, 0, a.mode_bits(), 4));
        assert!(!a.permits(1, in50, 0, 0, a.mode_bits(), 2));
        assert!(a.permits(1, |_| false, 0, 0, a.mode_bits(), 2));
    }

    #[test]
    fn a_new_file_gets_the_default_masked_by_its_mode() {
        let v = acl(&[
            (USER_OBJ, 7, 0),
            (USER, 5, 7),
            (GROUP_OBJ, 5, 0),
            (MASK, 7, 0),
            (OTHER, 5, 0),
        ]);
        let a = Acl::parse(&v).unwrap().unwrap();
        assert_eq!(a.create_mode(0o666), 0o664);
        assert_eq!(a.with_mode(0o664).0[3].perm, 6);
    }
}
