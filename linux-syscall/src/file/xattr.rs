//! The extended-attribute syscalls: `getxattr`, `setxattr`, `listxattr`,
//! `removexattr` and their `l*` and `f*` forms.
//!
//! EclipseFS keeps extended attributes (`linux_object::fs::eclipsefs_xattr`);
//! every other filesystem here answers as one without them. The twelve used
//! to be answered from the dispatcher without reading a single argument: `listxattr` was 0, `getxattr` and `removexattr` `ENODATA`,
//! `setxattr` `EOPNOTSUPP`. That is the right answer for a file that exists,
//! asked with a name that is one. `fs/xattr.c` reads the name and the flags
//! first, then looks the file up, and only then asks the filesystem, so
//! `getxattr("/no/such/file", "user.x")` is `ENOENT`, `fsetxattr(-1, ...)`
//! is `EBADF`, a name over `XATTR_NAME_MAX` is `ERANGE`, and a value over
//! `XATTR_SIZE_MAX` is `E2BIG`. Here all four were the filesystem's answer.

use super::*;
use alloc::string::String;
use alloc::vec::Vec;
use linux_object::fs::vfs::INode;
use linux_object::fs::{XattrReply, XattrRequest};

/// `XATTR_NAME_MAX` (`include/uapi/linux/limits.h`): the longest attribute
/// name, without its NUL.
const XATTR_NAME_MAX: usize = 255;
/// `XATTR_SIZE_MAX`: the largest value `setxattr` takes.
const XATTR_SIZE_MAX: usize = 65536;
/// `XATTR_CREATE` and `XATTR_REPLACE`: the only two bits `setxattr` knows.
const XATTR_FLAGS_KNOWN: usize = 1 | 2;

/// Which of the four operations, with the arguments `fs/xattr.c` judges
/// before it looks the file up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XattrOp {
    /// `getxattr`: `size` is only a buffer length, and one over
    /// `XATTR_SIZE_MAX` is clamped, not refused.
    Get,
    /// `setxattr`, with its value length and its flags word.
    Set { size: usize, flags: usize },
    /// `listxattr`: no name to judge.
    List,
    /// `removexattr`.
    Remove,
}

/// The file an xattr syscall names: a path (followed or not) or a descriptor.
#[derive(Debug)]
pub(crate) enum XattrTarget {
    /// `getxattr`/`setxattr`/`listxattr`/`removexattr` follow a final
    /// symlink; the `l*` forms do not.
    Path(UserInPtr<u8>, bool),
    /// The `f*` forms.
    Fd(FileDesc),
}

/// What `setxattr_copy`, `getxattr` and `removexattr` check before the file
/// is looked up, in their order: the flags word (`EINVAL`), then the name
/// (`ERANGE` when empty or longer than `XATTR_NAME_MAX`), then, for a
/// `setxattr`, the value (`E2BIG` past `XATTR_SIZE_MAX`). `listxattr` has
/// none of the three.
pub(crate) fn xattr_precheck(op: XattrOp, name: Option<&str>) -> LxResult<()> {
    if let XattrOp::Set { flags, .. } = op {
        if flags & !XATTR_FLAGS_KNOWN != 0 {
            return Err(LxError::EINVAL);
        }
    }
    if let Some(name) = name {
        let bytes = kernel_hal::user_path::path_to_bytes(name).len();
        if bytes == 0 || bytes > XATTR_NAME_MAX {
            return Err(LxError::ERANGE);
        }
    }
    if let XattrOp::Set { size, .. } = op {
        if size > XATTR_SIZE_MAX {
            return Err(LxError::E2BIG);
        }
    }
    Ok(())
}

/// The filesystem's answer, once the file is known to exist: an attribute
/// that is not there for `getxattr` and `removexattr`, no attributes for
/// `listxattr`, and no way to set one.
pub(crate) fn xattr_answer(op: XattrOp) -> SysResult {
    match op {
        XattrOp::Get | XattrOp::Remove => Err(LxError::ENODATA),
        XattrOp::List => Ok(0),
        XattrOp::Set { .. } => Err(LxError::EOPNOTSUPP),
    }
}

impl Syscall<'_> {
    /// The twelve `*xattr` syscalls: the checks `fs/xattr.c` makes before it
    /// asks the filesystem, then the filesystem's answer. `buf` and `size`
    /// are the value (get, set) or the list (list) buffer.
    pub(crate) fn sys_xattr(
        &self,
        op: XattrOp,
        target: XattrTarget,
        name: UserInPtr<u8>,
        buf: usize,
        size: usize,
    ) -> SysResult {
        let name = if op == XattrOp::List {
            None
        } else {
            // A name is bytes, as a path is: one that is not UTF-8 is kept
            // with its bytes escaped (generic/454's "urk\xc0\xafmoo").
            Some(name.as_c_path()?.into_owned())
        };
        let name = name.as_deref();
        info!("xattr: op={:?}, target={:?}, name={:?}", op, target, name);
        xattr_precheck(op, name)?;
        let proc = self.linux_process();
        let (inode, path) = match target {
            XattrTarget::Path(path, follow) => {
                let path = &*path.as_c_path()?;
                let inode = proc.lookup_inode_at(FileDesc::CWD, path, follow)?;
                let path = if path.starts_with('/') {
                    String::from(path)
                } else {
                    format!("{}/{}", proc.current_working_directory(), path)
                };
                (Some(inode), path)
            }
            XattrTarget::Fd(fd) => {
                let file = proc.get_file_like(fd)?;
                match file.downcast_ref::<File>() {
                    Some(file) => (Some(file.inode()), file.path().clone()),
                    None => (None, String::new()),
                }
            }
        };
        let Some(inode) = inode else {
            return xattr_answer(op);
        };
        let value;
        let request = match (op, name) {
            (XattrOp::Get, Some(name)) => XattrRequest::Get(name),
            (XattrOp::Set { flags, .. }, Some(name)) => {
                value = UserInPtr::<u8>::from(buf).read_array(size)?;
                XattrRequest::Set {
                    name,
                    value: &value,
                    flags: flags as u32,
                }
            }
            (XattrOp::Remove, Some(name)) => XattrRequest::Remove(name),
            _ => XattrRequest::List,
        };
        let euid = proc.euid();
        let admin = xattr_admin(proc, &request);
        match linux_object::fs::eclipsefs_xattr(&inode, &path, request, euid, admin) {
            None => self.stored_xattr(&inode, &path, request, buf, size),
            Some(reply) => match reply? {
                XattrReply::Value(bytes) | XattrReply::Names(bytes) => {
                    xattr_copy_out(&bytes, buf, size)
                }
                XattrReply::Done => Ok(0),
            },
        }
    }
}

/// Whether the caller has `CAP_SYS_ADMIN` for `request`, asked only when
/// the request needs it: a `trusted.*` attribute, or a change to a
/// `security.*` one. A list asks quietly (`simple_xattr_list` uses
/// `ns_capable_noaudit`): it only chooses which names to show.
fn xattr_admin(proc: &linux_object::process::LinuxProcess, request: &XattrRequest) -> bool {
    let name = match request {
        XattrRequest::List => return proc.capable_noaudit(CAP_SYS_ADMIN),
        XattrRequest::Get(n) | XattrRequest::Remove(n) | XattrRequest::Set { name: n, .. } => n,
    };
    let write = !matches!(request, XattrRequest::Get(_));
    (name.starts_with("trusted.") || (write && name.starts_with("security.")))
        && proc.capable(CAP_SYS_ADMIN)
}

/// The namespaces a filesystem that keeps its own attributes (a tmpfs)
/// takes, as `shmem_xattr_handlers` lists them: `user.`, `trusted.` and
/// `security.`, and the two POSIX ACLs of `system.`. Any other name is
/// `EOPNOTSUPP`, before any permission.
pub(crate) fn stored_namespace(name: &str) -> Option<&'static str> {
    if name == ACL_ACCESS || name == ACL_DEFAULT {
        return Some("system.");
    }
    ["user.", "trusted.", "security."]
        .iter()
        .copied()
        .find(|p| name.starts_with(*p) && name.len() > p.len())
}

/// `xattr_permission()` and `cap_inode_setxattr()` for `name` on a file of
/// type `kind`, in their order: `Some(Err)` ends the call, `Some(Ok)` is
/// allowed without the mode bits, `None` leaves them to be asked
/// (`inode_permission`, only for `user.*`).
pub(crate) fn stored_precheck(
    name: &str,
    write: bool,
    kind: FileType,
    sticky_dir_not_owner: bool,
    admin: bool,
) -> Option<LxResult<()>> {
    if name.starts_with("security.") || name.starts_with("system.") {
        // No restriction from the VFS; the capability module asks
        // `CAP_SYS_ADMIN` to change a `security.*` one.
        if write && name.starts_with("security.") && !admin {
            return Some(Err(LxError::EPERM));
        }
        return Some(Ok(()));
    }
    if name.starts_with("trusted.") {
        if !admin {
            return Some(Err(if write {
                LxError::EPERM
            } else {
                LxError::ENODATA
            }));
        }
        return Some(Ok(()));
    }
    if !matches!(kind, FileType::File | FileType::Dir) {
        return Some(Err(if write {
            LxError::EPERM
        } else {
            LxError::ENODATA
        }));
    }
    if write && sticky_dir_not_owner {
        return Some(Err(LxError::EPERM));
    }
    None
}

impl Syscall<'_> {
    /// The attributes of a filesystem that keeps them itself
    /// ([`INode::xattr`]): the namespace, `EROFS`, `xattr_permission()` and
    /// the mode bits are judged here, the store only stores. A filesystem
    /// without a store answers as before. The two ACL names are POSIX ACLs
    /// (`linux_object::fs::acl`).
    fn stored_xattr(
        &self,
        inode: &Arc<dyn INode>,
        path: &str,
        request: XattrRequest<'_>,
        buf: usize,
        size: usize,
    ) -> SysResult {
        use linux_object::fs::vfs::{XattrCall, XattrOut};
        let op = match request {
            XattrRequest::Get(_) => XattrOp::Get,
            XattrRequest::Set { value, flags, .. } => XattrOp::Set {
                size: value.len(),
                flags: flags as usize,
            },
            XattrRequest::List => XattrOp::List,
            XattrRequest::Remove(_) => XattrOp::Remove,
        };
        // Whether the filesystem keeps attributes at all. Not by listing
        // them: on btrfs a list reads every attribute's item, and
        // generic/449 sets them one by one into the thousands, each set
        // paying for a list of all the others. A `listxattr` lists anyway,
        // and answers the same question with its one list.
        if !matches!(request, XattrRequest::List) && !inode.keeps_xattrs() {
            return xattr_answer(op);
        }
        let proc = self.linux_process();
        let admin = xattr_admin(proc, &request);
        let name = match request {
            XattrRequest::Get(n) | XattrRequest::Set { name: n, .. } | XattrRequest::Remove(n) => n,
            XattrRequest::List => {
                let Some(listed) = inode.xattr(XattrCall::List) else {
                    return xattr_answer(op);
                };
                let XattrOut::Names(all) = listed? else {
                    return Ok(0);
                };
                let mut out = Vec::new();
                for n in all.split(|b| *b == 0).filter(|n| !n.is_empty()) {
                    if n.starts_with(b"trusted.") && !admin {
                        continue;
                    }
                    // A filesystem that keeps names as text keeps such a
                    // name escaped: its bytes go back out.
                    match core::str::from_utf8(n) {
                        Ok(text) => {
                            out.extend_from_slice(&kernel_hal::user_path::path_to_bytes(text))
                        }
                        Err(_) => out.extend_from_slice(n),
                    }
                    out.push(0);
                }
                return xattr_copy_out(&out, buf, size);
            }
        };
        if name.starts_with("btrfs.") {
            return self.btrfs_prop_xattr(inode, path, name, request, buf, size);
        }
        if stored_namespace(name).is_none() {
            // `xattr_resolve_name()`: a known prefix with nothing after it
            // is `EINVAL`, an unknown one `EOPNOTSUPP`.
            let bare = ["user.", "trusted.", "security."].contains(&name);
            return Err(if bare {
                LxError::EINVAL
            } else {
                LxError::EOPNOTSUPP
            });
        }
        let write = request.changes();
        if write && linux_object::fs::path_is_read_only(path) {
            return Err(LxError::EROFS);
        }
        if name == FCAPS {
            return self.stored_fcaps(inode, request, buf, size);
        }
        let meta = inode.metadata()?;
        // A symlink has no ACLs of its own (no `set_acl`/`get_acl` for it):
        // `lsetxattr` and friends on one are `EOPNOTSUPP`, before any
        // permission is asked.
        if (name == ACL_ACCESS || name == ACL_DEFAULT) && meta.type_ == FileType::SymLink {
            return Err(LxError::EOPNOTSUPP);
        }
        let owner = proc.credentials().fsuid == meta.uid as u32 || proc.capable(CAP_FOWNER);
        let sticky_dir_not_owner = meta.type_ == FileType::Dir && meta.mode & 0o1000 != 0 && !owner;
        match stored_precheck(name, write, meta.type_, sticky_dir_not_owner, admin) {
            Some(r) => r?,
            None => proc.check_access(&meta, if write { 0o2 } else { 0o4 }, true)?,
        }
        if name == ACL_ACCESS || name == ACL_DEFAULT {
            return self.stored_acl(inode, &meta, name, request, owner, buf, size);
        }
        let caps = name == fscaps::NAME;
        let converted = match request {
            XattrRequest::Set { value, .. } if caps => fscaps::on_set(value, &proc.user_ns())?,
            _ => None,
        };
        let call = match request {
            XattrRequest::Get(n) => XattrCall::Get(n),
            XattrRequest::Set { name, value, flags } => XattrCall::Set {
                name,
                value: converted.as_deref().unwrap_or(value),
                flags,
            },
            XattrRequest::Remove(n) => XattrCall::Remove(n),
            XattrRequest::List => XattrCall::List,
        };
        match inode
            .xattr(call)
            .unwrap_or(Err(FsError::NotSupported))
            .map_err(absent)?
        {
            XattrOut::Value(v) if caps => {
                xattr_copy_out(&fscaps::on_get(v, &proc.user_ns())?, buf, size)
            }
            XattrOut::Value(v) | XattrOut::Names(v) => xattr_copy_out(&v, buf, size),
            XattrOut::Done => Ok(0),
        }
    }

    /// `security.capability` on a filesystem that keeps it: a change needs
    /// `CAP_SETFCAP` over the file (`capable_wrt_inode_uidgid`), a value
    /// set from a user namespace records that namespace's root
    /// (`cap_convert_nscap`), and a reader in one sees the root id as its
    /// namespace names it (`cap_inode_getsecurity`).
    fn stored_fcaps(
        &self,
        inode: &Arc<dyn INode>,
        request: XattrRequest<'_>,
        buf: usize,
        size: usize,
    ) -> SysResult {
        use linux_object::fs::vfs::{XattrCall, XattrOut};
        let creds = self.linux_process().credentials();
        let ns = &creds.user_ns;
        let may_set = || -> LxResult<()> {
            let meta = inode.metadata()?;
            let mapped = ns.up(IdKind::Uid, meta.uid as u32).is_some()
                && ns.up(IdKind::Gid, meta.gid as u32).is_some();
            if mapped && creds.ns_capable(ns, CAP_SETFCAP) {
                Ok(())
            } else {
                Err(LxError::EPERM)
            }
        };
        let call = |c: XattrCall<'_>| {
            inode
                .xattr(c)
                .unwrap_or(Err(FsError::NotSupported))
                .map_err(absent)
        };
        match request {
            XattrRequest::Set { name, value, flags } => {
                may_set()?;
                let stored = fcaps_to_store(value, ns)?;
                let stored = match linux_object::fs::idmap::idmap_of(inode) {
                    Some(map) => fcaps_through_mount_store(&stored, &map)?,
                    None => stored,
                };
                call(XattrCall::Set {
                    name,
                    value: &stored,
                    flags,
                })?;
                Ok(0)
            }
            XattrRequest::Remove(name) => {
                may_set()?;
                call(XattrCall::Remove(name))?;
                Ok(0)
            }
            XattrRequest::Get(name) => match call(XattrCall::Get(name))? {
                XattrOut::Value(v) => {
                    let v = match linux_object::fs::idmap::idmap_of(inode) {
                        Some(map) => fcaps_through_mount_show(v, &map)?,
                        None => v,
                    };
                    xattr_copy_out(&fcaps_for_reader(v, ns)?, buf, size)
                }
                XattrOut::Names(v) => xattr_copy_out(&v, buf, size),
                XattrOut::Done => Ok(0),
            },
            XattrRequest::List => Ok(0),
        }
    }

    /// A `btrfs.` name: a property of a file on a btrfs mount
    /// (`btrfs_xattr_handler_{get,set}_prop`), `EOPNOTSUPP` anywhere else.
    /// Changing one is the owner's (or `CAP_FOWNER`'s), on a writable mount.
    fn btrfs_prop_xattr(
        &self,
        inode: &Arc<dyn INode>,
        path: &str,
        name: &str,
        request: XattrRequest<'_>,
        buf: usize,
        size: usize,
    ) -> SysResult {
        use linux_object::fs::PropRequest;
        let req = match request {
            XattrRequest::Get(_) => PropRequest::Get,
            XattrRequest::Set { value, .. } => PropRequest::Set(value),
            XattrRequest::Remove(_) => PropRequest::Remove,
            XattrRequest::List => return Err(LxError::EINVAL),
        };
        if !matches!(req, PropRequest::Get) {
            if linux_object::fs::path_is_read_only(path) {
                return Err(LxError::EROFS);
            }
            let proc = self.linux_process();
            let meta = inode.metadata()?;
            if proc.credentials().fsuid != meta.uid as u32 && !proc.capable(CAP_FOWNER) {
                return Err(LxError::EPERM);
            }
        }
        match linux_object::fs::btrfs_prop(inode, name, req)? {
            Some(v) => xattr_copy_out(&v, buf, size),
            None => Ok(0),
        }
    }

    /// `posix_acl_xattr_get` / `set_posix_acl` on a tmpfs file.
    #[allow(clippy::too_many_arguments)]
    fn stored_acl(
        &self,
        inode: &Arc<dyn INode>,
        meta: &Metadata,
        name: &str,
        request: XattrRequest<'_>,
        owner: bool,
        buf: usize,
        size: usize,
    ) -> SysResult {
        use linux_object::fs::acl::{self, Acl, AclError};
        use linux_object::fs::vfs::{XattrCall, XattrOut};
        let access = name == ACL_ACCESS;
        let value = match request {
            XattrRequest::Get(_) => {
                let v = match inode.xattr(XattrCall::Get(name)) {
                    Some(Ok(XattrOut::Value(v))) => v,
                    Some(Err(e)) => return Err(absent(e)),
                    _ => return Err(LxError::ENODATA),
                };
                // The owner, mask and other entries are the mode's bits, and
                // the named ids are the caller's namespace's.
                let proc = self.linux_process();
                // Through an idmapped mount, as the mount shows the ids.
                let map = linux_object::fs::idmap::idmap_of(inode);
                let up = |tag, id| {
                    let kind = if tag == acl::USER {
                        IdKind::Uid
                    } else {
                        IdKind::Gid
                    };
                    // `posix_acl_to_xattr` names an id nobody here maps
                    // `-1` (`from_kuid`), not the overflow id.
                    let id = match &map {
                        Some(m) => m.to_vfs(kind, id),
                        None => Some(id),
                    };
                    id.and_then(|id| proc.credentials().user_ns.up(kind, id))
                        .unwrap_or(u32::MAX)
                };
                let v = match Acl::parse(&v) {
                    Ok(Some(a)) if access => a.with_mode(meta.mode & 0o777).to_xattr_mapped(up),
                    Ok(Some(a)) => a.to_xattr_mapped(up),
                    _ => v,
                };
                return xattr_copy_out(&v, buf, size);
            }
            XattrRequest::Set { value, flags, .. } => {
                // `XATTR_CREATE` and `XATTR_REPLACE` mean nothing to an ACL.
                let _ = flags;
                // An empty value clears the ACL, as `removexattr` does
                // (`posix_acl_xattr_set`, Linux 6.2 on).
                (!value.is_empty()).then_some(value)
            }
            _ => None,
        };
        let acl = match value {
            None => None,
            Some(v) => {
                let proc = self.linux_process();
                let map = linux_object::fs::idmap::idmap_of(inode);
                let down = |tag, id| {
                    let kind = if tag == acl::USER {
                        IdKind::Uid
                    } else {
                        IdKind::Gid
                    };
                    let id = proc.id_down(kind, id).ok()?;
                    match &map {
                        Some(m) => m.from_vfs(kind, id),
                        None => Some(id),
                    }
                };
                Acl::parse_mapped(v, down)
            }
            .map_err(|e| match e {
                AclError::Invalid => LxError::EINVAL,
                AclError::Version => LxError::EOPNOTSUPP,
            })?,
        };
        // `set_posix_acl`: a default ACL only means something on a
        // directory, and clearing one elsewhere is anybody's no-op; then
        // only the owner (or `CAP_FOWNER`) changes an ACL.
        if !access && meta.type_ != FileType::Dir {
            return if acl.is_some() {
                Err(LxError::EACCES)
            } else {
                Ok(0)
            };
        }
        if !owner {
            return Err(LxError::EPERM);
        }
        // Removing an ACL that is not there does nothing (`simple_set_acl`),
        // except on an overlay object still only in its lower layer.
        if acl.is_none() && linux_object::fs::overlayfs::lower_only_lacks(inode, name) {
            return Err(LxError::ENODATA);
        }
        if !access {
            acl::store(inode, meta, name, acl)?;
            return Ok(0);
        }
        let Some(a) = acl else {
            acl::store(inode, meta, name, None)?;
            // Clearing the access ACL drops the set-group-ID bit as a change
            // of it does, for a caller outside the file's group without
            // `CAP_FSETID` (gVisor `RemoveACLClearsSGID`).
            let proc = self.linux_process();
            if meta.mode & 0o2000 != 0
                && !proc.in_group(meta.gid as u32)
                && !proc.capable(linux_object::process::CAP_FSETID)
            {
                let mut meta = meta.clone();
                meta.mode &= !0o2000;
                inode.set_metadata(&meta)?;
            }
            return Ok(0);
        };
        // `posix_acl_update_mode`: the mode follows the ACL, and an ACL a
        // mode can say is not kept. The ACL is stored first: when there is
        // no room for it, nothing changes, the mode included.
        let mut meta = meta.clone();
        let mut mode = (meta.mode & !0o777) | a.mode_bits();
        let proc = self.linux_process();
        if !proc.in_group(meta.gid as u32) && !proc.capable(linux_object::process::CAP_FSETID) {
            mode &= !0o2000;
        }
        acl::store(inode, &meta, name, a.equiv_mode().is_none().then_some(a))?;
        meta.mode = mode;
        let now = linux_object::time::TimeSpec::now();
        meta.ctime = linux_object::fs::vfs::Timespec {
            sec: now.sec as i64,
            nsec: now.nsec as i32,
        };
        // As `chmod`: the path cache has to hear of a directory's mode.
        linux_object::fs::set_mode(inode, &meta)?;
        Ok(0)
    }
}

/// A missing attribute is `ENODATA`, not `ENOENT`.
fn absent(e: FsError) -> LxError {
    match e {
        FsError::EntryNotFound => LxError::ENODATA,
        e => LxError::from(e),
    }
}

use linux_object::fs::acl::{ACL_ACCESS, ACL_DEFAULT};
use linux_object::fs::vfs::Metadata;
use linux_object::process::IdKind;

/// The file capabilities attribute.
const FCAPS: &str = "security.capability";

/// `CAP_SETFCAP`, which a change of [`FCAPS`] needs.
const CAP_SETFCAP: u32 = 31;

const VFS_CAP_REVISION_MASK: u32 = 0xff00_0000;
const VFS_CAP_REVISION_2: u32 = 0x0200_0000;
const VFS_CAP_REVISION_3: u32 = 0x0300_0000;
const VFS_CAP_SZ_2: usize = 20;
const VFS_CAP_SZ_3: usize = 24;

fn le32(v: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([v[at], v[at + 1], v[at + 2], v[at + 3]])
}

/// `cap_convert_nscap`: what is stored for `value` set by a caller in
/// `ns`. From the initial namespace a value is kept as given; from another
/// one, its root (the namespace's uid 0, or the root id a v3 value names)
/// is recorded in a v3 value as a kernel id.
fn fcaps_to_store(
    value: &[u8],
    ns: &Arc<linux_object::process::UserNamespace>,
) -> LxResult<Vec<u8>> {
    let rev = match value.len() {
        VFS_CAP_SZ_2 | VFS_CAP_SZ_3 => le32(value, 0) & VFS_CAP_REVISION_MASK,
        _ => return Err(LxError::EINVAL),
    };
    let ok = (rev == VFS_CAP_REVISION_2 && value.len() == VFS_CAP_SZ_2)
        || (rev == VFS_CAP_REVISION_3 && value.len() == VFS_CAP_SZ_3);
    if !ok {
        return Err(LxError::EINVAL);
    }
    if ns.is_initial() && rev == VFS_CAP_REVISION_2 {
        return Ok(value.to_vec());
    }
    let root = if rev == VFS_CAP_REVISION_3 {
        le32(value, VFS_CAP_SZ_2)
    } else {
        0
    };
    let kroot = ns.down(IdKind::Uid, root).ok_or(LxError::EINVAL)?;
    let mut out = value[..VFS_CAP_SZ_2].to_vec();
    let magic = (le32(value, 0) & !VFS_CAP_REVISION_MASK) | VFS_CAP_REVISION_3;
    out[..4].copy_from_slice(&magic.to_le_bytes());
    out.extend_from_slice(&kroot.to_le_bytes());
    Ok(out)
}

/// `cap_inode_getsecurity`: `stored` as a reader in `ns` sees it. A root id
/// that is the reader's own root reads as a v2 value, another one it maps
/// as a v3 value naming it in its terms; one it cannot name is `EOVERFLOW`.
fn fcaps_for_reader(
    stored: Vec<u8>,
    ns: &Arc<linux_object::process::UserNamespace>,
) -> LxResult<Vec<u8>> {
    if stored.len() < VFS_CAP_SZ_2 {
        return Ok(stored);
    }
    let rev = le32(&stored, 0) & VFS_CAP_REVISION_MASK;
    let kroot = match (rev, stored.len()) {
        (VFS_CAP_REVISION_3, VFS_CAP_SZ_3) => le32(&stored, VFS_CAP_SZ_2),
        (VFS_CAP_REVISION_2, VFS_CAP_SZ_2) => 0,
        _ => return Ok(stored),
    };
    if ns.is_initial() && rev == VFS_CAP_REVISION_2 {
        return Ok(stored);
    }
    let magic_bits = le32(&stored, 0) & !VFS_CAP_REVISION_MASK;
    match ns.up(IdKind::Uid, kroot) {
        Some(0) => {
            let mut out = stored[..VFS_CAP_SZ_2].to_vec();
            out[..4].copy_from_slice(&(magic_bits | VFS_CAP_REVISION_2).to_le_bytes());
            Ok(out)
        }
        Some(root) => {
            let mut out = stored[..VFS_CAP_SZ_2].to_vec();
            out[..4].copy_from_slice(&(magic_bits | VFS_CAP_REVISION_3).to_le_bytes());
            out.extend_from_slice(&root.to_le_bytes());
            Ok(out)
        }
        None => Err(LxError::EOVERFLOW),
    }
}

/// The root id of a stored file capability value (v2: 0), and its bytes
/// without one.
fn fcaps_root(v: &[u8]) -> Option<(u32, u32)> {
    if v.len() < VFS_CAP_SZ_2 {
        return None;
    }
    let rev = le32(v, 0) & VFS_CAP_REVISION_MASK;
    match (rev, v.len()) {
        (VFS_CAP_REVISION_3, VFS_CAP_SZ_3) => Some((le32(v, VFS_CAP_SZ_2), le32(v, 0))),
        (VFS_CAP_REVISION_2, VFS_CAP_SZ_2) => Some((0, le32(v, 0))),
        _ => None,
    }
}

/// A v3 file capability value of `v` (its first 20 bytes) whose root is
/// `root`.
fn fcaps_v3(v: &[u8], magic: u32, root: u32) -> Vec<u8> {
    let mut out = v[..VFS_CAP_SZ_2].to_vec();
    let magic = (magic & !VFS_CAP_REVISION_MASK) | VFS_CAP_REVISION_3;
    out[..4].copy_from_slice(&magic.to_le_bytes());
    out.extend_from_slice(&root.to_le_bytes());
    out
}

/// `cap_convert_nscap` through an idmapped mount: the root id of `value`
/// (as the mount shows it) as the filesystem stores it. One the mount
/// cannot store is `EINVAL`.
fn fcaps_through_mount_store(
    value: &[u8],
    map: &linux_object::fs::idmap::MntIdmap,
) -> LxResult<Vec<u8>> {
    let Some((root, magic)) = fcaps_root(value) else {
        return Ok(value.to_vec());
    };
    let kroot = map.from_vfs(IdKind::Uid, root).ok_or(LxError::EINVAL)?;
    if kroot == 0 && value.len() == VFS_CAP_SZ_2 {
        return Ok(value.to_vec());
    }
    Ok(fcaps_v3(value, magic, kroot))
}

/// `cap_inode_getsecurity` through an idmapped mount: the stored root id as
/// the mount shows it. One it does not map is `EOVERFLOW`.
fn fcaps_through_mount_show(
    stored: Vec<u8>,
    map: &linux_object::fs::idmap::MntIdmap,
) -> LxResult<Vec<u8>> {
    let Some((kroot, magic)) = fcaps_root(&stored) else {
        return Ok(stored);
    };
    let root = map.to_vfs(IdKind::Uid, kroot).ok_or(LxError::EOVERFLOW)?;
    Ok(fcaps_v3(&stored, magic, root))
}

/// `CAP_FOWNER`, which lets a caller set `user.*` attributes on another's
/// directory in a sticky one, and any file's ACL.
const CAP_FOWNER: u32 = 3;

/// `CAP_SYS_ADMIN`, which `trusted.*` attributes need.
const CAP_SYS_ADMIN: u32 = 21;

/// What `getxattr` and `listxattr` return: with `size` 0 only the length
/// the value or list needs, `ERANGE` when the buffer is too small for it,
/// else the bytes copied.
fn xattr_copy_out(bytes: &[u8], buf: usize, size: usize) -> SysResult {
    if size == 0 {
        return Ok(bytes.len());
    }
    if size < bytes.len() {
        return Err(LxError::ERANGE);
    }
    UserOutPtr::<u8>::from(buf).write_array(bytes)?;
    Ok(bytes.len())
}

/// The twelve, each one made by number through the dispatch table: which file
/// each number names (the `l*` forms differ by one `bool`, and only a dangling
/// symlink can tell them apart), the order the arguments are judged in, and
/// which of the two user buffers each call touches.
mod fscaps;
#[cfg(test)]
mod keeps_tests;
#[cfg(test)]
mod wiring_tests;

#[cfg(test)]
mod xattr_tests {
    //! What the xattr syscalls judge before the filesystem gets a say. They
    //! used to judge nothing: the dispatcher answered them by name.

    use super::*;

    /// `setxattr_copy`: a flag bit past `XATTR_CREATE | XATTR_REPLACE` is
    /// `EINVAL`, before the name is read.
    #[test]
    fn a_setxattr_flag_past_create_and_replace_is_einval() {
        for flags in [0, 1, 2, 3] {
            assert_eq!(
                xattr_precheck(XattrOp::Set { size: 4, flags }, Some("user.a")),
                Ok(())
            );
        }
        // Alone or beside a known bit: `flags & ~(XATTR_CREATE | XATTR_REPLACE)`.
        for flags in [4, 1 | 4, 2 | 8, 1 << 31] {
            assert_eq!(
                xattr_precheck(XattrOp::Set { size: 4, flags }, Some("user.a")),
                Err(LxError::EINVAL),
                "{:#x}",
                flags
            );
        }
        // Before the name: a bad flag with a bad name is still EINVAL.
        assert_eq!(
            xattr_precheck(XattrOp::Set { size: 4, flags: 8 }, Some("")),
            Err(LxError::EINVAL)
        );
    }

    /// `strncpy_from_user` into `char kname[XATTR_NAME_MAX + 1]`: a length of
    /// 0 or of the whole buffer is `ERANGE`, for get, set and remove alike.
    #[test]
    fn an_empty_or_overlong_name_is_erange() {
        let longest = "u".repeat(XATTR_NAME_MAX);
        let too_long = "u".repeat(XATTR_NAME_MAX + 1);
        for op in [
            XattrOp::Get,
            XattrOp::Set { size: 0, flags: 0 },
            XattrOp::Remove,
        ] {
            assert_eq!(xattr_precheck(op, Some("user.a")), Ok(()), "{:?}", op);
            assert_eq!(xattr_precheck(op, Some(&longest)), Ok(()), "{:?}", op);
            assert_eq!(
                xattr_precheck(op, Some("")),
                Err(LxError::ERANGE),
                "{:?}",
                op
            );
            assert_eq!(
                xattr_precheck(op, Some(&too_long)),
                Err(LxError::ERANGE),
                "{:?}",
                op
            );
        }
        assert_eq!(xattr_precheck(XattrOp::List, None), Ok(()));
    }

    /// `setxattr`: a value over `XATTR_SIZE_MAX` is `E2BIG`, judged after
    /// the name. `getxattr` takes any buffer length.
    #[test]
    fn a_value_over_xattr_size_max_is_e2big_for_setxattr_only() {
        let set = |size| XattrOp::Set { size, flags: 0 };
        assert_eq!(xattr_precheck(set(XATTR_SIZE_MAX), Some("user.a")), Ok(()));
        assert_eq!(
            xattr_precheck(set(XATTR_SIZE_MAX + 1), Some("user.a")),
            Err(LxError::E2BIG)
        );
        assert_eq!(
            xattr_precheck(set(XATTR_SIZE_MAX + 1), Some("")),
            Err(LxError::ERANGE),
            "the name comes first"
        );
        assert_eq!(xattr_precheck(XattrOp::Get, Some("user.a")), Ok(()));
    }

    /// The four answers of a filesystem without attributes.
    #[test]
    fn the_answers_of_a_filesystem_without_attributes() {
        assert_eq!(xattr_answer(XattrOp::Get), Err(LxError::ENODATA));
        assert_eq!(xattr_answer(XattrOp::Remove), Err(LxError::ENODATA));
        assert_eq!(xattr_answer(XattrOp::List), Ok(0));
        assert_eq!(
            xattr_answer(XattrOp::Set { size: 1, flags: 0 }),
            Err(LxError::EOPNOTSUPP)
        );
    }

    /// The two limits are the numbers the uapi gives, and not whatever this
    /// file happens to say they are.
    ///
    /// Both tests above are written in terms of the constants
    /// (`"u".repeat(XATTR_NAME_MAX)`, `set(XATTR_SIZE_MAX + 1)`), so they
    /// hold for any value at all: 255 changed to 256, or 65536 to 65535,
    /// left the whole module green. The numbers are part of the ABI --
    /// userspace sizes its own buffers by them -- so they are pinned here by
    /// number, and the boundary is counted out by hand rather than named.
    #[test]
    fn the_two_limits_are_the_numbers_the_uapi_gives() {
        // `include/uapi/linux/limits.h`.
        assert_eq!(XATTR_NAME_MAX, 255);
        assert_eq!(XATTR_SIZE_MAX, 65536);
        // `XATTR_CREATE | XATTR_REPLACE`, the only two `setxattr` knows.
        assert_eq!(XATTR_FLAGS_KNOWN, 0b11);

        // The name's edge: 255 characters is a name, 256 is not.
        let name_255 = "u".repeat(255);
        let name_256 = "u".repeat(256);
        assert_eq!(xattr_precheck(XattrOp::Get, Some(&name_255)), Ok(()));
        assert_eq!(
            xattr_precheck(XattrOp::Get, Some(&name_256)).err(),
            Some(LxError::ERANGE)
        );

        // And the value's: 65536 bytes is a value, 65537 is `E2BIG`.
        let set = |size| XattrOp::Set { size, flags: 0 };
        assert_eq!(xattr_precheck(set(65536), Some("user.a")), Ok(()));
        assert_eq!(
            xattr_precheck(set(65537), Some("user.a")).err(),
            Some(LxError::E2BIG)
        );
    }
}

#[cfg(test)]
mod fcaps_tests {
    use super::*;
    use linux_object::process::UserNamespace;

    fn v2() -> Vec<u8> {
        let mut v = (VFS_CAP_REVISION_2 | 1).to_le_bytes().to_vec();
        v.extend_from_slice(&[0x80, 0, 0, 0]); // CAP_SETUID permitted
        v.resize(VFS_CAP_SZ_2, 0);
        v
    }

    /// A namespace whose uid `inner` is the machine's `outer`.
    fn child(inner: u32, outer: u32) -> Arc<UserNamespace> {
        let init = UserNamespace::initial();
        let ns = UserNamespace::new_child(&init, 0, 0).unwrap();
        let map = alloc::format!("{} {} 1", inner, outer);
        ns.write_map(IdKind::Uid, &map, &init, (0, 0), true, true)
            .unwrap();
        ns
    }

    #[test]
    fn the_initial_namespace_keeps_and_reads_a_v2_value_as_it_is() {
        let init = UserNamespace::initial();
        assert_eq!(fcaps_to_store(&v2(), &init).unwrap(), v2());
        assert_eq!(fcaps_for_reader(v2(), &init).unwrap(), v2());
    }

    #[test]
    fn a_reader_in_a_namespace_sees_the_root_in_its_own_terms() {
        let got = fcaps_for_reader(v2(), &child(1000, 0)).unwrap();
        assert_eq!(got.len(), VFS_CAP_SZ_3);
        assert_eq!(le32(&got, 0) & VFS_CAP_REVISION_MASK, VFS_CAP_REVISION_3);
        assert_eq!(le32(&got, VFS_CAP_SZ_2), 1000);
        // Where the machine's root is the namespace's own, a v2 value.
        assert_eq!(fcaps_for_reader(v2(), &child(0, 0)).unwrap(), v2());
        // And one that cannot name it is refused.
        assert_eq!(
            fcaps_for_reader(v2(), &child(0, 5)),
            Err(LxError::EOVERFLOW)
        );
    }

    #[test]
    fn a_value_set_in_a_namespace_records_its_root() {
        let stored = fcaps_to_store(&v2(), &child(0, 4242)).unwrap();
        assert_eq!(stored.len(), VFS_CAP_SZ_3);
        assert_eq!(le32(&stored, VFS_CAP_SZ_2), 4242);
        assert_eq!(fcaps_for_reader(stored, &child(0, 4242)).unwrap(), v2());
    }

    #[test]
    fn a_value_of_the_wrong_size_or_revision_is_einval() {
        let init = UserNamespace::initial();
        assert_eq!(fcaps_to_store(&[0; 8], &init), Err(LxError::EINVAL));
        let mut bad = v2();
        bad[3] = 0x03; // says v3 but is v2-sized
        assert_eq!(fcaps_to_store(&bad, &init), Err(LxError::EINVAL));
    }
}

#[cfg(test)]
mod benches {
    //! The twelve xattr syscalls answer from a table in this kernel -- no
    //! filesystem here keeps extended attributes -- so what they cost IS
    //! `xattr_precheck` and `xattr_answer`, and nothing else. That makes
    //! these rows the whole of `getxattr`, minus the path lookup.
    //!
    //! It also makes the order observable: `fs/xattr.c` judges the flags,
    //! then the name, then the value, and these helpers keep that order
    //! because a caller that is wrong twice over must hear the same reason
    //! Linux gives.
    //!
    //! Every row black-boxes its inputs. Two cycles (~0.6 ns) is `b.iter`'s
    //! own loop; a row there with an opaque input is a real compare and
    //! branch, a row there with a constant input is a call that was folded
    //! away and never ran.

    use super::*;
    use test::{black_box, Bencher};

    /// A `user.` name of the length a real attribute has.
    const NAME: &str = "user.selinux.context";

    /// `getxattr`'s check: a name to measure and nothing else.
    #[bench]
    fn precheck_get(b: &mut Bencher) {
        b.iter(|| {
            black_box(xattr_precheck(
                black_box(XattrOp::Get),
                black_box(Some(NAME)),
            ))
        })
    }

    /// `setxattr`'s: the flags word, the name, then the value length -- all
    /// three, which is the longest path through this function.
    #[bench]
    fn precheck_set(b: &mut Bencher) {
        b.iter(|| {
            black_box(xattr_precheck(
                black_box(XattrOp::Set { size: 64, flags: 1 }),
                black_box(Some(NAME)),
            ))
        })
    }

    /// `listxattr`, which has none of the three: the floor of this family,
    /// and what the dispatcher used to answer for all twelve.
    #[bench]
    fn precheck_list(b: &mut Bencher) {
        b.iter(|| black_box(xattr_precheck(black_box(XattrOp::List), black_box(None))))
    }

    /// A flags word with a bit neither `XATTR_CREATE` nor `XATTR_REPLACE`:
    /// refused first, before the name is looked at.
    #[bench]
    fn precheck_set_with_unknown_flags(b: &mut Bencher) {
        b.iter(|| {
            black_box(xattr_precheck(
                black_box(XattrOp::Set { size: 64, flags: 4 }),
                black_box(Some(NAME)),
            ))
        })
    }

    /// A name one byte over `XATTR_NAME_MAX`, which is `ERANGE`. The check is
    /// a length compare, not a walk, so it costs the same as a short name --
    /// the row exists to show that.
    #[bench]
    fn precheck_name_too_long(b: &mut Bencher) {
        let long = alloc::string::String::from_utf8(alloc::vec![b'x'; XATTR_NAME_MAX + 1]).unwrap();
        b.iter(|| {
            black_box(xattr_precheck(
                black_box(XattrOp::Get),
                black_box(Some(long.as_str())),
            ))
        })
    }

    /// The empty name, which is `ERANGE` too: `getxattr(path, "", ...)`.
    #[bench]
    fn precheck_empty_name(b: &mut Bencher) {
        b.iter(|| black_box(xattr_precheck(black_box(XattrOp::Get), black_box(Some("")))))
    }

    /// A value over `XATTR_SIZE_MAX`, which is `E2BIG` and is judged last.
    #[bench]
    fn precheck_value_too_big(b: &mut Bencher) {
        b.iter(|| {
            black_box(xattr_precheck(
                black_box(XattrOp::Set {
                    size: XATTR_SIZE_MAX + 1,
                    flags: 0,
                }),
                black_box(Some(NAME)),
            ))
        })
    }

    /// The answer itself, once the file is known to exist.
    #[bench]
    fn answer_get(b: &mut Bencher) {
        b.iter(|| black_box(xattr_answer(black_box(XattrOp::Get))))
    }

    #[bench]
    fn answer_list(b: &mut Bencher) {
        b.iter(|| black_box(xattr_answer(black_box(XattrOp::List))))
    }
}
