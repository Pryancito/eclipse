//! The mount API of file descriptors (`fs/fsopen.c`, `fs/namespace.c`):
//! `fsopen(2)`, `fsconfig(2)`, `fsmount(2)`, `open_tree(2)` and
//! `move_mount(2)`.
//!
//! A filesystem context (`fsopen`) gathers the type, the source and the
//! options of a mount one `fsconfig` at a time, and `FSCONFIG_CMD_CREATE`
//! closes it. `fsmount` turns it into a detached mount: a descriptor for a
//! mount that is nowhere yet, which `move_mount` attaches at a path.
//! `open_tree(OPEN_TREE_CLONE)` is the same for a copy of a tree that is
//! already mounted (a bind that has not been put anywhere yet), and
//! `move_mount` of a path moves a mount, as `mount(MS_MOVE)` does.
//!
//! The mount table here names mounts by path, so a detached mount is kept
//! as what it will become: the `mount(2)` it stands for, made when it is
//! attached. A cloned tree's descriptor is an `O_PATH` one of its root, so
//! that what is under it can be reached through it in the meantime.

use super::*;
use alloc::string::String;
use alloc::sync::Weak;
use alloc::vec::Vec;
use linux_object::fs::mount_fd::{in_caller_tree, in_tree, is_detached_path, kept_path};
use linux_object::fs::mount_fd::{
    Built, ContextInner, DetachedMount, FsContext, Pending, Phase, SetAttr,
};
use linux_object::fs::{mount_fs, mount_setattr, mount_setattr_in, MS_MOVE};
use linux_object::process::CAP_SYS_ADMIN;
use lock::Mutex;

const FSOPEN_CLOEXEC: usize = 0x1;
const FSMOUNT_CLOEXEC: usize = 0x1;
const FSMOUNT_NAMESPACE: usize = 0x2;

const FSCONFIG_SET_FLAG: usize = 0;
const FSCONFIG_SET_STRING: usize = 1;
const FSCONFIG_SET_BINARY: usize = 2;
const FSCONFIG_SET_PATH: usize = 3;
const FSCONFIG_SET_PATH_EMPTY: usize = 4;
const FSCONFIG_SET_FD: usize = 5;
const FSCONFIG_CMD_CREATE: usize = 6;
const FSCONFIG_CMD_RECONFIGURE: usize = 7;
const FSCONFIG_CMD_CREATE_EXCL: usize = 8;

const OPEN_TREE_CLONE: usize = 0x1;
const OPEN_TREE_NAMESPACE: usize = 0x2;
const AT_SYMLINK_NOFOLLOW: usize = 0x100;
const AT_NO_AUTOMOUNT: usize = 0x800;
const AT_EMPTY_PATH: usize = 0x1000;
const AT_RECURSIVE: usize = 0x8000;

const MOVE_MOUNT_F_SYMLINKS: usize = 0x1;
const MOVE_MOUNT_F_AUTOMOUNTS: usize = 0x2;
const MOVE_MOUNT_F_EMPTY_PATH: usize = 0x4;
const MOVE_MOUNT_T_SYMLINKS: usize = 0x10;
const MOVE_MOUNT_T_AUTOMOUNTS: usize = 0x20;
const MOVE_MOUNT_T_EMPTY_PATH: usize = 0x40;
const MOVE_MOUNT_SET_GROUP: usize = 0x100;
const MOVE_MOUNT_BENEATH: usize = 0x200;
const MOVE_MOUNT_MASK: usize = 0x377;

const MOUNT_ATTR_RDONLY: usize = 0x1;
const MOUNT_ATTR_NOSUID: usize = 0x2;
const MOUNT_ATTR_NODEV: usize = 0x4;
const MOUNT_ATTR_NOEXEC: usize = 0x8;
const MOUNT_ATTR__ATIME: usize = 0x70;
const MOUNT_ATTR_RELATIME: usize = 0x0;
const MOUNT_ATTR_NOATIME: usize = 0x10;
const MOUNT_ATTR_STRICTATIME: usize = 0x20;
const MOUNT_ATTR_NODIRATIME: usize = 0x80;
const MOUNT_ATTR_NOSYMFOLLOW: usize = 0x20_0000;

const MS_RDONLY: usize = 1;
const MS_NOSUID: usize = 2;
const MS_NODEV: usize = 4;
const MS_NOEXEC: usize = 8;
const MS_NOATIME: usize = 0x400;
const MS_NODIRATIME: usize = 0x800;
const MS_RELATIME: usize = 0x20_0000;
const MS_STRICTATIME: usize = 1 << 24;
const MS_NOSYMFOLLOW: usize = 0x100;

/// A descriptor and the detached copy it holds.
type CloneHeld = (Weak<dyn FileLike>, Arc<Built>);

lazy_static::lazy_static! {
    /// The `O_PATH` descriptors `open_tree(OPEN_TREE_CLONE)` handed out,
    /// with the copy each holds, until `move_mount` attaches it: the copy
    /// goes away with the last of them, as Linux dissolves an anonymous
    /// namespace nobody holds.
    static ref CLONES: Mutex<Vec<CloneHeld>> = Mutex::new(Vec::new());
}

/// Which `open_tree(OPEN_TREE_CLONE)` tree `fd` is the root of, as an
/// identity: a path walked from it is on that detached mount, not on the
/// one it was cloned from.
pub(crate) fn clone_of(proc: &LinuxProcess, fd: FileDesc) -> Option<usize> {
    let f = proc.get_file_like(fd).ok()?;
    let clones = CLONES.lock();
    clones
        .iter()
        .any(|(w, _)| same_file(&f, w))
        .then_some(Arc::as_ptr(&f) as *const u8 as usize)
}

/// `EXDEV` when the two ends of a `linkat`/`renameat` walk from different
/// mounts by way of a cloned tree's descriptor.
pub(crate) fn across_clones(
    proc: &LinuxProcess,
    (fd1, path1): (FileDesc, &str),
    (fd2, path2): (FileDesc, &str),
) -> LxResult<()> {
    let of = |fd, path: &str| {
        if path.starts_with('/') {
            None
        } else {
            clone_of(proc, fd)
        }
    };
    // A descriptor's magic link (`linkat` of an `O_TMPFILE` by
    // `/proc/self/fd/N`) is on whatever mount its file was opened from,
    // which this does not follow: no refusal for it (generic/696).
    let magic = |path: &str| {
        path.strip_prefix("/proc/")
            .and_then(|rest| rest.split_once("/fd/"))
            .is_some_and(|(pid, n)| {
                (pid == "self" || pid == "thread-self" || pid.bytes().all(|b| b.is_ascii_digit()))
                    && !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_digit())
            })
    };
    if magic(path1) || magic(path2) {
        return Ok(());
    }
    if of(fd1, path1) != of(fd2, path2) {
        return Err(LxError::EXDEV);
    }
    Ok(())
}

fn same_file(a: &Arc<dyn FileLike>, b: &Weak<dyn FileLike>) -> bool {
    core::ptr::eq(Arc::as_ptr(a) as *const u8, Weak::as_ptr(b) as *const u8)
}

/// `struct mount_attr`'s first version: `attr_set`, `attr_clr`,
/// `propagation`, `userns_fd`.
const MOUNT_ATTR_SIZE_VER0: usize = 32;
const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;
const PROPAGATION_TYPES: u64 = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20);

/// `struct mount_attr` from user memory, as `build_mount_kattr` reads it:
/// `copy_struct_from_user` (`EINVAL` below the first version, `E2BIG` for
/// bytes past what this kernel knows that are not zero, or past a page),
/// at most one propagation type, and no bit nobody has.
fn read_mount_attr(uattr: UserInPtr<u8>, size: usize) -> LxResult<SetAttr> {
    if size < MOUNT_ATTR_SIZE_VER0 {
        return Err(LxError::EINVAL);
    }
    if size > 4096 {
        return Err(LxError::E2BIG);
    }
    let bytes = uattr.read_array(size)?;
    if bytes[MOUNT_ATTR_SIZE_VER0..].iter().any(|&b| b != 0) {
        return Err(LxError::E2BIG);
    }
    let word = |i: usize| {
        u64::from_ne_bytes(core::convert::TryInto::try_into(&bytes[i * 8..i * 8 + 8]).unwrap())
    };
    let (set, clr, propagation) = (word(0), word(1), word(2));
    if propagation & !PROPAGATION_TYPES != 0 || propagation.count_ones() > 1 {
        return Err(LxError::EINVAL);
    }
    if (set | clr) >> 32 != 0 {
        return Err(LxError::EINVAL);
    }
    // `MOUNT_ATTR_IDMAP` is set by itself (`mount_idmap.rs`).
    let set = set & !MOUNT_ATTR_IDMAP;
    // An atime mode is set only where the old one is cleared, the whole
    // field at once, and is one mode (`build_attr_flags`).
    let (set_atime, clr_atime) = (
        set as usize & MOUNT_ATTR__ATIME,
        clr as usize & MOUNT_ATTR__ATIME,
    );
    if set_atime != 0 && clr_atime != MOUNT_ATTR__ATIME
        || clr_atime != 0 && clr_atime != MOUNT_ATTR__ATIME
        || !matches!(
            set_atime,
            MOUNT_ATTR_RELATIME | MOUNT_ATTR_NOATIME | MOUNT_ATTR_STRICTATIME
        )
    {
        return Err(LxError::EINVAL);
    }
    let set_ms = attr_to_ms(set as usize)?;
    let mut clear_ms = attr_to_ms(clr as usize & !MOUNT_ATTR__ATIME)? & !MS_RELATIME;
    if clr as usize & MOUNT_ATTR__ATIME != 0 {
        clear_ms |= MS_NOATIME | MS_STRICTATIME | MS_RELATIME;
    }
    // A plain `attr_set` with no atime word: the mode is left alone.
    let set_ms = if clr as usize & MOUNT_ATTR__ATIME == 0 {
        set_ms & !MS_RELATIME
    } else {
        set_ms
    };
    Ok(SetAttr {
        set: set_ms,
        clear: clear_ms,
        propagation: propagation as usize,
    })
}

/// What `mount_setattr` asked of a detached mount, made once it is at
/// `target`.
fn apply_kept(target: &str, attrs: SetAttr, recursive: bool) -> LxResult<()> {
    if attrs.is_empty() {
        return Ok(());
    }
    mount_setattr(target, attrs.set, attrs.clear, attrs.propagation, recursive)
}

/// The flags of a `mount(2)` the attribute bits of `fsmount` stand for.
fn attr_to_ms(attr: usize) -> LxResult<usize> {
    let known = MOUNT_ATTR_RDONLY
        | MOUNT_ATTR_NOSUID
        | MOUNT_ATTR_NODEV
        | MOUNT_ATTR_NOEXEC
        | MOUNT_ATTR__ATIME
        | MOUNT_ATTR_NODIRATIME
        | MOUNT_ATTR_NOSYMFOLLOW;
    if attr & !known != 0 {
        return Err(LxError::EINVAL);
    }
    let mut ms = 0;
    for (a, m) in [
        (MOUNT_ATTR_RDONLY, MS_RDONLY),
        (MOUNT_ATTR_NOSUID, MS_NOSUID),
        (MOUNT_ATTR_NODEV, MS_NODEV),
        (MOUNT_ATTR_NOEXEC, MS_NOEXEC),
        (MOUNT_ATTR_NODIRATIME, MS_NODIRATIME),
        (MOUNT_ATTR_NOSYMFOLLOW, MS_NOSYMFOLLOW),
    ] {
        if attr & a != 0 {
            ms |= m;
        }
    }
    ms |= match attr & MOUNT_ATTR__ATIME {
        MOUNT_ATTR_RELATIME => MS_RELATIME,
        MOUNT_ATTR_NOATIME => MS_NOATIME,
        MOUNT_ATTR_STRICTATIME => MS_STRICTATIME,
        _ => return Err(LxError::EINVAL),
    };
    Ok(ms)
}

impl Syscall<'_> {
    fn may_mount_api(&self) -> LxResult<()> {
        let proc = self.linux_process();
        if proc
            .credentials()
            .ns_capable(proc.mnt_ns().user_ns(), CAP_SYS_ADMIN)
        {
            Ok(())
        } else {
            Err(LxError::EPERM)
        }
    }

    /// The path `dfd` + `path` names, `""` with `empty` meaning `dfd`
    /// itself; and the descriptor, when it was one.
    fn mount_api_path(
        &self,
        dfd: FileDesc,
        path: &str,
        empty: bool,
        follow: bool,
    ) -> LxResult<(String, Option<Arc<dyn FileLike>>)> {
        let proc = self.linux_process();
        if path.is_empty() {
            if !empty {
                return Err(LxError::ENOENT);
            }
            let file_like = proc.get_file_like(dfd)?;
            if let Ok(file) = file_like.clone().downcast_arc::<File>() {
                return Ok((kept_path(file.path()), Some(file_like)));
            }
            // A mount `fsmount` made that is a mount already is named as
            // what is found from it is.
            if let Ok(d) = file_like.clone().downcast_arc::<DetachedMount>() {
                if let Some(built) = d.built.lock().clone() {
                    return Ok((kept_path(&built.opened().1), Some(file_like)));
                }
            }
            return Ok((String::new(), Some(file_like)));
        }
        let (_, walked) = proc.lookup_inode_walked(dfd, path, follow)?;
        Ok((kept_path(&walked.path()), None))
    }

    /// `fsopen(2)`.
    pub fn sys_fsopen(&self, fsname: UserInPtr<u8>, flags: usize) -> SysResult {
        if flags & !FSOPEN_CLOEXEC != 0 {
            return Err(LxError::EINVAL);
        }
        self.may_mount_api()?;
        let fstype = fsname.as_c_str()?;
        if !linux_object::fs::fstype_known(&fstype) {
            return Err(LxError::ENODEV);
        }
        let ctx = Arc::new(FsContext::new(
            fstype,
            ContextInner {
                source: None,
                options: Vec::new(),
                phase: Phase::Config,
            },
        ));
        let fd = self
            .linux_process()
            .add_file_cloexec(ctx, flags & FSOPEN_CLOEXEC != 0)?;
        Ok(fd.into())
    }

    /// `fsconfig(2)`.
    pub fn sys_fsconfig(
        &self,
        fd: FileDesc,
        cmd: usize,
        key: UserInPtr<u8>,
        value: UserInPtr<u8>,
        aux: usize,
    ) -> SysResult {
        // `SYSCALL_DEFINE5(fsconfig)`: the arguments each command takes.
        let aux = aux as i32;
        match cmd {
            FSCONFIG_SET_FLAG => {
                if key.is_null() || !value.is_null() || aux != 0 {
                    return Err(LxError::EINVAL);
                }
            }
            FSCONFIG_SET_STRING => {
                if key.is_null() || value.is_null() || aux != 0 {
                    return Err(LxError::EINVAL);
                }
            }
            FSCONFIG_SET_BINARY => {
                if key.is_null() || value.is_null() || aux <= 0 || aux > 1024 * 1024 {
                    return Err(LxError::EINVAL);
                }
            }
            FSCONFIG_SET_PATH | FSCONFIG_SET_PATH_EMPTY => {
                if key.is_null() || value.is_null() {
                    return Err(LxError::EINVAL);
                }
            }
            FSCONFIG_SET_FD => {
                if key.is_null() || !value.is_null() || aux < 0 {
                    return Err(LxError::EINVAL);
                }
            }
            FSCONFIG_CMD_CREATE | FSCONFIG_CMD_RECONFIGURE | FSCONFIG_CMD_CREATE_EXCL => {
                if !key.is_null() || !value.is_null() || aux != 0 {
                    return Err(LxError::EINVAL);
                }
            }
            _ => return Err(LxError::EOPNOTSUPP),
        }
        let file_like = self.linux_process().get_file_like(fd)?;
        let ctx = file_like
            .downcast_arc::<FsContext>()
            .map_err(|_| LxError::EINVAL)?;
        let mut inner = ctx.inner.lock();
        match cmd {
            FSCONFIG_CMD_CREATE | FSCONFIG_CMD_CREATE_EXCL => {
                if inner.phase != Phase::Config {
                    return Err(LxError::EBUSY);
                }
                linux_object::fs::idmap::check_overlay_create(
                    self.linux_process(),
                    &ctx.fstype,
                    &inner.options,
                )?;
                inner.phase = Phase::Created;
                Ok(0)
            }
            FSCONFIG_CMD_RECONFIGURE => Err(LxError::EOPNOTSUPP),
            _ => {
                if inner.phase == Phase::Failed {
                    return Err(LxError::EBUSY);
                }
                if inner.phase != Phase::Config {
                    return Err(LxError::EBUSY);
                }
                let key = key.as_c_str()?;
                if key.is_empty() {
                    return Err(LxError::EINVAL);
                }
                match cmd {
                    // `ovl_parse_param`: `override_creds` takes the
                    // credentials of whoever sets it, for the overlay to act
                    // as; it gets their effective capabilities.
                    FSCONFIG_SET_FLAG
                        if key == "override_creds"
                            && ctx.fstype.eq_ignore_ascii_case("overlay") =>
                    {
                        let caps = self.linux_process().credentials().caps.effective;
                        inner
                            .options
                            .push(alloc::format!("override_creds={:x}", caps));
                    }
                    FSCONFIG_SET_FLAG => {
                        inner.options.push(key);
                    }
                    FSCONFIG_SET_STRING => {
                        let value = value.as_c_str()?;
                        if key == "source" {
                            if inner.source.is_some() {
                                return Err(LxError::EINVAL);
                            }
                            inner.source = Some(value);
                        } else {
                            layer_room(&ctx.fstype, &key, &inner.options)?;
                            inner.options.push(alloc::format!("{}={}", key, value));
                        }
                    }
                    FSCONFIG_SET_PATH | FSCONFIG_SET_PATH_EMPTY => {
                        let value = value.as_c_path()?;
                        let dfd = FileDesc::from(aux as i64 as usize);
                        let empty = cmd == FSCONFIG_SET_PATH_EMPTY;
                        drop(inner);
                        let (path, _) = self.mount_api_path(dfd, &value, empty, true)?;
                        let mut inner = ctx.inner.lock();
                        if key == "source" {
                            if inner.source.is_some() {
                                return Err(LxError::EINVAL);
                            }
                            inner.source = Some(path);
                        } else {
                            layer_room(&ctx.fstype, &key, &inner.options)?;
                            inner.options.push(alloc::format!("{}={}", key, path));
                        }
                    }
                    // `fsparam_fd`: a place given by a descriptor, for the
                    // options that take one.
                    FSCONFIG_SET_FD => {
                        if !fd_param(&ctx.fstype, &key) {
                            return Err(LxError::EINVAL);
                        }
                        let dfd = FileDesc::from(aux as usize);
                        drop(inner);
                        let (_, path) = self.linux_process().dir_of_fd(dfd)?;
                        let path = linux_object::fs::mount_fd::kept_path(&path);
                        let mut inner = ctx.inner.lock();
                        if inner.phase != Phase::Config {
                            return Err(LxError::EBUSY);
                        }
                        layer_room(&ctx.fstype, &key, &inner.options)?;
                        inner.options.push(alloc::format!("{}={}", key, path));
                    }
                    // No filesystem here takes a binary blob as an option.
                    _ => return Err(LxError::EINVAL),
                }
                Ok(0)
            }
        }
    }

    /// `fsmount(2)`.
    pub fn sys_fsmount(&self, fs_fd: FileDesc, flags: usize, attr_flags: usize) -> SysResult {
        self.may_mount_api()?;
        if flags & !(FSMOUNT_CLOEXEC | FSMOUNT_NAMESPACE) != 0 {
            return Err(LxError::EINVAL);
        }
        let ms = attr_to_ms(attr_flags)?;
        let file_like = self.linux_process().get_file_like(fs_fd)?;
        let ctx = file_like
            .downcast_arc::<FsContext>()
            .map_err(|_| LxError::EINVAL)?;
        let (source, data) = {
            let inner = ctx.inner.lock();
            if inner.phase != Phase::Created {
                return Err(LxError::EINVAL);
            }
            (inner.source.clone(), inner.options.join(","))
        };
        // The mount is held by a mount namespace of its own
        // (`hook_namespace_init`, `CLONE_NEWNS`).
        linux_object::landlock::check_ns(0x0002_0000)?;
        ctx.inner.lock().phase = Phase::Mounted;
        let mnt = Arc::new(DetachedMount::new(Pending::New {
            fstype: ctx.fstype.clone(),
            source,
            data,
            flags: ms,
            attrs: SetAttr::default(),
        }));
        // `vfs_get_tree`: an overlay is made here, and layers that cannot be
        // one are this call's error, not a later `move_mount`'s.
        if ctx.fstype.eq_ignore_ascii_case("overlay") {
            mnt.build(self.linux_process())?;
        }
        let fd = self
            .linux_process()
            .add_file_cloexec(mnt, flags & FSMOUNT_CLOEXEC != 0)?;
        Ok(fd.into())
    }

    /// `open_tree(2)`.
    pub fn sys_open_tree(&self, dfd: FileDesc, filename: UserInPtr<u8>, flags: usize) -> SysResult {
        let cloexec = OpenFlags::CLOEXEC.bits();
        let known = AT_EMPTY_PATH
            | AT_NO_AUTOMOUNT
            | AT_RECURSIVE
            | AT_SYMLINK_NOFOLLOW
            | OPEN_TREE_CLONE
            | OPEN_TREE_NAMESPACE
            | cloexec;
        if flags & !known != 0 {
            return Err(LxError::EINVAL);
        }
        let detached = flags & (OPEN_TREE_CLONE | OPEN_TREE_NAMESPACE) != 0;
        if flags & (OPEN_TREE_CLONE | OPEN_TREE_NAMESPACE) == OPEN_TREE_CLONE | OPEN_TREE_NAMESPACE
        {
            return Err(LxError::EINVAL);
        }
        if flags & AT_RECURSIVE != 0 && !detached {
            return Err(LxError::EINVAL);
        }
        if detached {
            self.may_mount_api()?;
        }
        let name = filename.as_c_path()?;
        let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
        let empty = flags & AT_EMPTY_PATH != 0;
        let proc = self.linux_process();
        // What the descriptor is: an `O_PATH` one of the tree's root.
        let mut file_like: Arc<dyn FileLike> = if name.is_empty() {
            if !empty {
                return Err(LxError::ENOENT);
            }
            let f = proc.get_file_like(dfd)?;
            // A clone is a mount of its own: its descriptor is a new one,
            // not the one it was made from (`linkat` across the two is
            // `EXDEV`, generic/633).
            match f.downcast_ref::<File>() {
                Some(file) if detached => {
                    File::new(file.inode(), OpenFlags::PATH, file.path().clone())
                }
                _ => f,
            }
        } else {
            let mut oflags = OpenFlags::PATH;
            if !follow {
                oflags |= OpenFlags::NOFOLLOW;
            }
            let fd = self.openat_path(dfd, &name, oflags.bits(), 0, None)?;
            let fd = FileDesc::from(fd);
            let f = proc.get_file_like(fd)?;
            proc.close_file(fd)?;
            f
        };
        if detached {
            // A mount `fsmount` made is copied as the mount it is now.
            if let Ok(d) = file_like.clone().downcast_arc::<DetachedMount>() {
                d.build(proc)?;
            }
            let (path, _) = self.mount_api_path(dfd, &name, empty, follow)?;
            if path.is_empty() {
                return Err(LxError::EINVAL);
            }
            linux_object::landlock::check_ns(0x0002_0000)?;
            // A copy is a mount of its own, nowhere yet: what is found from
            // it is named from its root, not from the tree it copies.
            let built = linux_object::fs::clone_tree(&path, flags & AT_RECURSIVE != 0)?;
            let (root, name) = built.opened();
            file_like = File::new(root, OpenFlags::PATH, name);
            let mut clones = CLONES.lock();
            clones.retain(|(w, _)| w.strong_count() > 0);
            clones.push((Arc::downgrade(&file_like), built));
        }
        let fd = proc.add_file_cloexec(file_like, flags & cloexec != 0)?;
        Ok(fd.into())
    }

    /// `mount_setattr(2)`: change the flags and the propagation of the mount
    /// at `dfd` + `path` (and with `AT_RECURSIVE` of every mount under it),
    /// or of a detached one, whose change is kept until it is attached.
    pub fn sys_mount_setattr(
        &self,
        dfd: FileDesc,
        path: UserInPtr<u8>,
        flags: usize,
        uattr: UserInPtr<u8>,
        usize_: usize,
    ) -> SysResult {
        if flags & !(AT_EMPTY_PATH | AT_RECURSIVE | AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT) != 0 {
            return Err(LxError::EINVAL);
        }
        let idmap_at = UserInPtr::<u8>::from(uattr.as_addr());
        let attrs = read_mount_attr(uattr, usize_)?;
        let idmap = super::mount_idmap::read_idmap(self, idmap_at, usize_)?;
        // `do_mount_setattr` is not reached for a request of nothing.
        if attrs.is_empty() && idmap.is_none() {
            return Ok(0);
        }
        self.may_mount_api()?;
        let name = path.as_c_path()?;
        let (target, file) = self.mount_api_path(
            dfd,
            &name,
            flags & AT_EMPTY_PATH != 0,
            flags & AT_SYMLINK_NOFOLLOW == 0,
        )?;
        if let Some(map) = idmap {
            self.idmap_on(&target, file.as_ref(), map, flags & AT_RECURSIVE != 0)?;
            if attrs.is_empty() {
                return Ok(0);
            }
        }
        self.setattr_on(&target, file.as_ref(), attrs, flags & AT_RECURSIVE != 0)?;
        Ok(0)
    }

    /// `open_tree_attr(2)`: `open_tree(OPEN_TREE_CLONE)` with a
    /// `mount_setattr` of the copy before anyone has it.
    pub fn sys_open_tree_attr(
        &self,
        dfd: FileDesc,
        filename: UserInPtr<u8>,
        flags: usize,
        uattr: UserInPtr<u8>,
        usize_: usize,
    ) -> SysResult {
        let (attrs, idmap) = if uattr.is_null() {
            (SetAttr::default(), None)
        } else {
            let idmap_at = UserInPtr::<u8>::from(uattr.as_addr());
            let attrs = read_mount_attr(uattr, usize_)?;
            (
                attrs,
                super::mount_idmap::read_idmap(self, idmap_at, usize_)?,
            )
        };
        // Attributes go on a copy only.
        if (!attrs.is_empty() || idmap.is_some()) && flags & OPEN_TREE_CLONE == 0 {
            return Err(LxError::EINVAL);
        }
        let fd = self.sys_open_tree(dfd, filename, flags)?;
        let proc = self.linux_process();
        if let Some(map) = idmap {
            let file = proc.get_file_like(FileDesc::from(fd))?;
            let recursive = flags & AT_RECURSIVE != 0;
            if let Err(e) = self.idmap_on("", Some(&file), map, recursive) {
                let _ = proc.close_file(FileDesc::from(fd));
                return Err(e);
            }
        }
        if !attrs.is_empty() {
            let file = proc.get_file_like(FileDesc::from(fd))?;
            if let Err(e) = self.setattr_on("", Some(&file), attrs, flags & AT_RECURSIVE != 0) {
                let _ = proc.close_file(FileDesc::from(fd));
                return Err(e);
            }
        }
        Ok(fd)
    }

    /// The change `attrs` of a detached mount (`file`, kept with it) or of
    /// the mount at `target`.
    fn setattr_on(
        &self,
        target: &str,
        file: Option<&Arc<dyn FileLike>>,
        attrs: SetAttr,
        recursive: bool,
    ) -> LxResult<()> {
        if let Some(f) = file {
            if let Ok(d) = f.clone().downcast_arc::<DetachedMount>() {
                let mut pending = d.pending.lock();
                let pending = pending.as_mut().ok_or(LxError::EINVAL)?;
                pending.attrs_mut().and_then(attrs);
                return Ok(());
            }
            // `do_mount_setattr`: `check_mnt` or `is_anon_ns`, the mount of
            // a descriptor from another namespace is not changed.
            if let Ok(file) = f.clone().downcast_arc::<File>() {
                if !is_detached_path(file.path()) && !in_caller_tree(&file.inode()) {
                    return Err(LxError::EINVAL);
                }
                // `open_tree_attr`: the copy its descriptor is the root of.
                if target.is_empty() {
                    return self.setattr_on(&kept_path(file.path()), None, attrs, recursive);
                }
            }
        }
        if target.is_empty() {
            return Err(LxError::EINVAL);
        }
        // A tree nowhere yet is changed where its lines are until then.
        if let Some((built, below)) = in_tree(target) {
            if !built.made_here() {
                return Err(LxError::EINVAL);
            }
            return mount_setattr_in(
                built.namespace(),
                &below,
                attrs.set,
                attrs.clear,
                attrs.propagation,
                recursive,
            );
        }
        if is_detached_path(target) {
            return Err(LxError::EINVAL);
        }
        mount_setattr(target, attrs.set, attrs.clear, attrs.propagation, recursive)
    }

    /// `move_mount(2)`.
    pub fn sys_move_mount(
        &self,
        from_dfd: FileDesc,
        from_path: UserInPtr<u8>,
        to_dfd: FileDesc,
        to_path: UserInPtr<u8>,
        flags: usize,
    ) -> SysResult {
        if flags & !MOVE_MOUNT_MASK != 0 {
            return Err(LxError::EINVAL);
        }
        if flags & (MOVE_MOUNT_BENEATH | MOVE_MOUNT_SET_GROUP)
            == MOVE_MOUNT_BENEATH | MOVE_MOUNT_SET_GROUP
        {
            return Err(LxError::EINVAL);
        }
        self.may_mount_api()?;
        let from = from_path.as_c_path()?;
        let to = to_path.as_c_path()?;
        let (from_name, from_file) = self.mount_api_path(
            from_dfd,
            &from,
            flags & MOVE_MOUNT_F_EMPTY_PATH != 0,
            flags & MOVE_MOUNT_F_SYMLINKS != 0,
        )?;
        let (to_name, _) = self.mount_api_path(
            to_dfd,
            &to,
            flags & MOVE_MOUNT_T_EMPTY_PATH != 0,
            flags & MOVE_MOUNT_T_SYMLINKS != 0,
        )?;
        let _ = (MOVE_MOUNT_F_AUTOMOUNTS, MOVE_MOUNT_T_AUTOMOUNTS);
        super::mount::landlock_topology(self.linux_process(), &to_name, false)?;
        if flags & MOVE_MOUNT_SET_GROUP != 0 {
            // Every mount here is in the one peer group there is.
            return Ok(0);
        }
        let proc = self.linux_process();
        let onto_tree = is_detached_path(&to_name);
        // A detached mount that was used as a directory is a mount already:
        // that one goes there, with the files opened in it. One that goes
        // onto another tree nowhere yet is made first.
        let detached = from_file
            .as_ref()
            .and_then(|f| f.clone().downcast_arc::<DetachedMount>().ok());
        if let Some(d) = detached {
            if onto_tree {
                d.build(proc)?;
            }
            let built = d.built.lock().clone();
            if let Some(built) = built {
                let attrs = match d.pending.lock().clone() {
                    Some(Pending::New { attrs, .. }) => attrs,
                    None => return Err(LxError::EINVAL),
                };
                linux_object::fs::attach_detached(&built, &to_name)?;
                d.pending.lock().take();
                if !onto_tree {
                    apply_kept(&to_name, attrs, false)?;
                }
                linux_object::fs::dcache_invalidate();
                return Ok(0);
            }
            if onto_tree {
                return Err(LxError::EINVAL);
            }
            let Some(Pending::New {
                fstype,
                source,
                data,
                flags: ms,
                attrs,
            }) = d.pending.lock().take()
            else {
                return Err(LxError::EINVAL);
            };
            mount_fs(proc, source.as_deref(), &to_name, &fstype, ms, &data)?;
            apply_kept(&to_name, attrs, false)?;
            *d.placed.lock() = Some(to_name.clone());
            linux_object::fs::dcache_invalidate();
            return Ok(0);
        }
        // A copy `open_tree` made goes there whole.
        let clone = from_file.as_ref().and_then(|f| {
            let clones = CLONES.lock();
            clones
                .iter()
                .find(|(w, _)| same_file(f, w))
                .map(|(_, b)| b.clone())
        });
        if let Some(built) = clone {
            linux_object::fs::attach_detached(&built, &to_name)?;
            CLONES.lock().retain(|(_, b)| !Arc::ptr_eq(b, &built));
            linux_object::fs::dcache_invalidate();
            return Ok(0);
        }
        // `do_move_mount`: what is moved is a mount of the caller's
        // namespace, onto one of it too. A mount inside a tree nowhere yet
        // goes only with that tree, and a mounted one does not go into one.
        if from_name.is_empty() || onto_tree || is_detached_path(&from_name) {
            return Err(LxError::EINVAL);
        }
        // `do_move_mount`: a mount is not moved onto itself (the copy a
        // second descriptor of it already put there).
        if from_name == to_name {
            return Err(LxError::ELOOP);
        }
        mount_fs(proc, Some(&from_name), &to_name, "", MS_MOVE, "")?;
        linux_object::fs::dcache_invalidate();
        Ok(0)
    }
}

/// Whether option `key` of a `fstype` context takes a descriptor
/// (`FSCONFIG_SET_FD`): overlayfs's layers do (`fsparam_fd` in
/// `ovl_parameter_spec`), all but `lowerdir`, which is a string only.
fn fd_param(fstype: &str, key: &str) -> bool {
    fstype.eq_ignore_ascii_case("overlay")
        && matches!(key, "upperdir" | "workdir" | "lowerdir+" | "datadir+")
}

/// `OVL_MAX_STACK`: an overlay takes 500 lower layers, data layers
/// included, and the one after that is `EINVAL` when it is given
/// (`ovl_ctx_realloc_lower`).
fn layer_room(fstype: &str, key: &str, options: &[String]) -> LxResult<()> {
    const OVL_MAX_STACK: usize = 500;
    if !fstype.eq_ignore_ascii_case("overlay") || !matches!(key, "lowerdir+" | "datadir+") {
        return Ok(());
    }
    let layers = options
        .iter()
        .filter(|o| o.starts_with("lowerdir+=") || o.starts_with("datadir+="))
        .count();
    if layers >= OVL_MAX_STACK {
        return Err(LxError::EINVAL);
    }
    Ok(())
}
