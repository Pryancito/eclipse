//! Where the system calls tell `inotify` what they did (`fsnotify_*`).
//!
//! The calls that only use or change a file report from the dispatcher,
//! after they succeed ([`after`]), from their arguments: they can look the
//! file up again, which an `unlink` or a `rename` cannot, so those report
//! from inside ([`Removal`], [`moved`]). While no watch exists anywhere
//! none of this looks anything up.

use crate::{Sys, SysResult, Syscall};
use alloc::string::String;
use alloc::sync::Arc;
use core::convert::TryFrom;
use linux_object::fs::fanotify::{self, fsnotify, Obj, Source};
use linux_object::fs::inotify::registry::{self, WatchKey, What};
use linux_object::fs::inotify::*;
use linux_object::fs::{File, FileDesc, FileWatch};
use rcore_fs::vfs::{FileType, INode, Metadata};

/// What an `open` reports, and the keys its file reports under from now
/// on (`fsnotify_create`, then `fsnotify_modify` of an `O_TRUNC`, then
/// `fsnotify_open`). With `defer_open` the open itself is left to
/// [`open_permission`], which first asks fanotify's permission listeners.
pub(crate) fn opened(
    file: &Arc<File>,
    metadata: &Metadata,
    created: bool,
    truncated: bool,
    defer_open: bool,
) {
    use linux_object::fs::FileLike;
    let writes = file.flags().writable();
    registry::opened((metadata.dev, metadata.inode), writes);
    file.set_watch(FileWatch {
        key: (metadata.dev, metadata.inode),
        parent: None,
        is_dir: metadata.type_ == FileType::Dir,
        resolve_parent: true,
        is_reg: metadata.type_ == FileType::File,
        writes,
        silent: false,
        exec: false,
        open_pending: defer_open,
    });
    if !registry::active() {
        return;
    }
    if created {
        file.watch_created();
    } else if truncated {
        file.watch_event(IN_MODIFY);
    }
    if !defer_open {
        file.watch_event(IN_OPEN);
    }
}

/// Whether an open should leave its `IN_OPEN` to [`open_permission`].
pub(crate) fn defers_open() -> bool {
    fanotify::marks::perm_active()
}

/// `fsnotify_open_perm` and then `fsnotify_open` of `file`, an open whose
/// `IN_OPEN` was deferred: a listener's refusal silences the file and
/// comes back as its error (the caller closes the descriptor).
pub(crate) async fn open_permission(file: &Arc<File>) -> crate::LxResult<()> {
    if !file.watch_take_open_pending() {
        return Ok(());
    }
    let exec = file.watch_is_exec();
    let mut res = Ok(());
    if exec {
        res = file.fanotify_perm(fanotify::FAN_OPEN_EXEC_PERM).await;
    }
    if res.is_ok() {
        res = file.fanotify_perm(fanotify::FAN_OPEN_PERM).await;
    }
    if let Err(e) = res {
        file.watch_silence();
        return Err(e);
    }
    let exec_bit = if exec { fanotify::FAN_OPEN_EXEC } else { 0 };
    file.watch_event_with(IN_OPEN, exec_bit);
    Ok(())
}

/// `do_open_execat` for fanotify and inotify: the program `execve` opens,
/// reported as opened to execute, and asked of the permission listeners.
pub(crate) async fn exec_opened(inode: &Arc<dyn INode>, path: &str) -> crate::LxResult<()> {
    if !registry::active() {
        return Ok(());
    }
    let Ok(metadata) = inode.metadata() else {
        return Ok(());
    };
    let file = File::new(
        inode.clone(),
        linux_object::fs::OpenFlags::RDONLY,
        String::from(path),
    );
    opened(&file, &metadata, false, false, true);
    file.watch_mark_exec();
    let res = open_permission(&file).await;
    // The program's file is the new image's from here on: its last close
    // is not reported.
    file.watch_silence();
    res
}

/// A name about to go: what is known of it before (`unlink`, `rmdir`, a
/// `rename` over it).
pub(crate) struct Removal {
    parent: Option<WatchKey>,
    key: Option<WatchKey>,
    is_dir: bool,
    is_reg: bool,
    last_link: bool,
}

impl Removal {
    /// `name` in `dir`, if any watch could care.
    pub(crate) fn of(dir: &Arc<dyn INode>, name: &str) -> Option<Self> {
        if !registry::active() {
            return None;
        }
        let inode = dir.find(name).ok()?;
        let m = inode.metadata().ok()?;
        let is_dir = m.type_ == FileType::Dir;
        Some(Self {
            parent: registry::key_of(&**dir),
            key: Some((m.dev, m.inode)),
            is_dir,
            is_reg: m.type_ == FileType::File,
            last_link: is_dir || m.nlinks <= 1,
        })
    }

    /// The inode's own events once its name is gone: a file's link count
    /// changed (`IN_ATTRIB`, `fsnotify_link_count`), and with its last name
    /// it goes (`IN_DELETE_SELF`, `IN_IGNORED`).
    fn obj(&self, key: WatchKey) -> Obj<'static> {
        Obj {
            key,
            is_dir: self.is_dir,
            reg_or_dir: self.is_dir || self.is_reg,
            target: None,
        }
    }

    fn inode_side(&self) {
        let Some(key) = self.key else { return };
        if !self.is_dir {
            fsnotify(Source::Inode {
                obj: self.obj(key),
                mask: fanotify::FAN_ATTRIB,
            });
            registry::notify(
                key,
                What {
                    mask: IN_ATTRIB,
                    ..Default::default()
                },
            );
        }
        if self.last_link {
            registry::last_name_gone(key, self.is_dir);
        }
    }

    /// `unlink`/`rmdir` succeeded: the inode's events, then the
    /// directory's `IN_DELETE` (gVisor `RmdirGeneratesDeleteSelfBeforeParentDelete`).
    pub(crate) fn done(self, name: &str) {
        self.inode_side();
        if let Some(parent) = self.parent {
            if let Some(key) = self.key {
                fsnotify(Source::Dirent {
                    dir: parent,
                    name,
                    child: self.obj(key),
                    mask: fanotify::FAN_DELETE,
                    moved: None,
                });
            }
            let mask = IN_DELETE | if self.is_dir { IN_ISDIR } else { 0 };
            registry::notify(
                parent,
                What {
                    mask,
                    name: Some(name),
                    ..Default::default()
                },
            );
        }
    }
}

/// `rename` succeeded (`fsnotify_move`): `IN_MOVED_FROM` and `IN_MOVED_TO`
/// with one cookie, the replaced file's events, then the moved inode's
/// `IN_MOVE_SELF`.
pub(crate) fn moved(
    old_dir: &Arc<dyn INode>,
    old_name: &str,
    new_dir: &Arc<dyn INode>,
    new_name: &str,
    replaced: Option<Removal>,
) {
    if !registry::active() {
        return;
    }
    let Ok(inode) = new_dir.find(new_name) else {
        return;
    };
    let isdir = if registry::is_dir(&*inode) {
        IN_ISDIR
    } else {
        0
    };
    let cookie = registry::new_cookie();
    let old_key = registry::key_of(&**old_dir);
    let new_key = registry::key_of(&**new_dir);
    let child = registry::key_of(&*inode).map(|k| Obj::of(&*inode, k, None));
    // `fsnotify_move`: the `FAN_RENAME` with both names, then each
    // directory's side.
    if let (Some(od), Some(nd), Some(c)) = (old_key, new_key, child) {
        fsnotify(Source::Dirent {
            dir: od,
            name: old_name,
            child: c,
            mask: fanotify::FAN_RENAME,
            moved: Some((nd, new_name)),
        });
        fsnotify(Source::Dirent {
            dir: od,
            name: old_name,
            child: c,
            mask: fanotify::FAN_MOVED_FROM,
            moved: None,
        });
        fsnotify(Source::Dirent {
            dir: nd,
            name: new_name,
            child: c,
            mask: fanotify::FAN_MOVED_TO,
            moved: None,
        });
    }
    // `FS_DN_RENAME`: a rename within one directory.
    if let Some(key) = old_key.filter(|k| Some(*k) == new_key) {
        linux_object::fs::dnotify::event(key, linux_object::fs::dnotify::DN_RENAME);
    }
    if let Some(key) = old_key {
        let what = What {
            mask: IN_MOVED_FROM | isdir,
            name: Some(old_name),
            cookie,
            unlinked: false,
        };
        registry::notify(key, what);
    }
    if let Some(key) = new_key {
        let what = What {
            mask: IN_MOVED_TO | isdir,
            name: Some(new_name),
            cookie,
            unlinked: false,
        };
        registry::notify(key, what);
    }
    if let Some(r) = replaced {
        r.inode_side();
    }
    if let Some(c) = child {
        // Its open files are named by where it went from now on.
        registry::renamed(c.key, new_key, new_name);
        fsnotify(Source::Inode {
            obj: c,
            mask: fanotify::FAN_MOVE_SELF,
        });
        registry::notify(
            c.key,
            What {
                mask: IN_MOVE_SELF,
                ..Default::default()
            },
        );
    }
}

/// What `utimensat` with `times` reports (`fsnotify_change`): both times
/// set is `IN_ATTRIB`, the access time alone `IN_ACCESS`, the modification
/// time alone `IN_MODIFY`, neither nothing (gVisor `Utimensat`).
fn utime_mask(times: usize) -> u32 {
    const UTIME_OMIT: i64 = (1 << 30) - 2;
    if times == 0 {
        return IN_ATTRIB;
    }
    let Ok(ts) = crate::UserInPtr::<[i64; 4]>::from(times).read() else {
        return 0;
    };
    match (ts[1] != UTIME_OMIT, ts[3] != UTIME_OMIT) {
        (true, true) => IN_ATTRIB,
        (true, false) => IN_ACCESS,
        (false, true) => IN_MODIFY,
        (false, false) => 0,
    }
}

/// `AT_SYMLINK_NOFOLLOW`.
const NOFOLLOW: usize = 0x100;
/// `AT_EMPTY_PATH`.
const EMPTY_PATH: usize = 0x1000;

impl Syscall<'_> {
    /// The open file `fd` names, if it is one.
    fn watched_file(&self, fd: usize) -> Option<Arc<File>> {
        let fd = FileDesc::from(i32::try_from(fd as isize).ok()?);
        self.linux_process()
            .get_file_like(fd)
            .ok()?
            .downcast_arc::<File>()
            .ok()
    }

    fn fd_event(&self, fd: usize, mask: u32) {
        if let Some(file) = self.watched_file(fd) {
            file.watch_event(mask);
        }
    }

    /// The path at `(dirfd, path)`: its directory's key, its name, and the
    /// inode (followed through a last link when `follow`).
    fn named(
        &self,
        dirfd: usize,
        path: usize,
        follow: bool,
    ) -> Option<(Option<WatchKey>, String, Arc<dyn INode>)> {
        let dirfd = FileDesc::from(dirfd as i32);
        let path = crate::UserInPtr::<u8>::from(path).as_c_path().ok()?;
        let proc = self.linux_process();
        let trimmed = path.trim_end_matches('/');
        let (dir, name) = match trimmed.rfind('/') {
            Some(0) => ("/", &trimmed[1..]),
            Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
            None => (".", trimmed),
        };
        let parent = proc.lookup_parent_at(dirfd, dir).ok();
        let inode = proc.lookup_inode_at(dirfd, &path, follow).ok()?;
        let parent = parent.and_then(|p| registry::key_of(&*p));
        Some((parent, String::from(name), inode))
    }

    /// An event on the file at `(dirfd, path)` and in its directory.
    fn path_event(&self, dirfd: usize, path: usize, follow: bool, mask: u32) {
        if let Some((parent, name, inode)) = self.named(dirfd, path, follow) {
            registry::file_event(&*inode, parent, &name, mask);
        }
    }

    /// `IN_CREATE` for the name just made at `(dirfd, path)`.
    fn created(&self, dirfd: usize, path: usize) {
        if let Some((Some(parent), name, inode)) = self.named(dirfd, path, false) {
            if let Some(key) = registry::key_of(&*inode) {
                fsnotify(Source::Dirent {
                    dir: parent,
                    name: &name,
                    child: Obj::of(&*inode, key, None),
                    mask: fanotify::FAN_CREATE,
                    moved: None,
                });
            }
            let mask = IN_CREATE
                | if registry::is_dir(&*inode) {
                    IN_ISDIR
                } else {
                    0
                };
            registry::notify(
                parent,
                What {
                    mask,
                    name: Some(&name),
                    ..Default::default()
                },
            );
        }
    }

    /// `link` succeeded: the inode's link count changed, and the directory
    /// has a new name (gVisor `LinkGeneratesAttribAndCreateEvents`).
    fn linked(
        &self,
        olddirfd: usize,
        oldpath: usize,
        newdirfd: usize,
        newpath: usize,
        follow: bool,
    ) {
        if let Some((_, _, inode)) = self.named(olddirfd, oldpath, follow) {
            registry::inode_event(&*inode, IN_ATTRIB);
        }
        self.created(newdirfd, newpath);
    }
}

/// The dispatcher's hook before call `call` with `args`: the permission
/// fanotify's listeners give a read (`fsnotify_file_area_perm`, and
/// `iterate_dir`'s `fsnotify_file_perm`).
pub(crate) async fn before(sys: &Syscall<'_>, call: Sys, args: &[usize; 6]) -> crate::LxResult<()> {
    use linux_object::fs::FileLike;
    let fd = match call {
        Sys::READ | Sys::PREAD64 | Sys::READV | Sys::PREADV | Sys::PREADV2 | Sys::GETDENTS64 => {
            args[0]
        }
        Sys::SPLICE | Sys::COPY_FILE_RANGE => args[0],
        Sys::SENDFILE => args[1],
        #[cfg(target_arch = "x86_64")]
        Sys::GETDENTS => args[0],
        _ => return Ok(()),
    };
    let Some(file) = sys.watched_file(fd) else {
        return Ok(());
    };
    if !file.flags().readable() {
        return Ok(());
    }
    file.fanotify_perm(fanotify::FAN_ACCESS_PERM).await
}

/// The dispatcher's hook: what call `num` with `args` did, now that it
/// answered `ret`.
pub(crate) fn after(sys: &Syscall<'_>, num: u32, args: &[usize; 6], ret: &SysResult) {
    let Ok(n) = *ret else { return };
    let Ok(call) = Sys::try_from(num) else { return };
    let [a0, a1, a2, a3, a4, _] = *args;
    let cwd = usize::from(FileDesc::CWD);
    match call {
        Sys::READ | Sys::PREAD64 | Sys::READV | Sys::PREADV | Sys::PREADV2 if n > 0 => {
            sys.fd_event(a0, IN_ACCESS)
        }
        Sys::GETDENTS64 => sys.fd_event(a0, IN_ACCESS),
        Sys::WRITE | Sys::PWRITE64 | Sys::WRITEV | Sys::PWRITEV | Sys::PWRITEV2 if n > 0 => {
            sys.fd_event(a0, IN_MODIFY)
        }
        Sys::FTRUNCATE | Sys::FALLOCATE => sys.fd_event(a0, IN_MODIFY),
        Sys::SENDFILE if n > 0 => {
            sys.fd_event(a1, IN_ACCESS);
            sys.fd_event(a0, IN_MODIFY);
        }
        Sys::SPLICE | Sys::COPY_FILE_RANGE if n > 0 => {
            sys.fd_event(a0, IN_ACCESS);
            sys.fd_event(a2, IN_MODIFY);
        }
        Sys::FCHMOD | Sys::FCHOWN | Sys::FSETXATTR | Sys::FREMOVEXATTR => {
            sys.fd_event(a0, IN_ATTRIB)
        }
        Sys::TRUNCATE => sys.path_event(cwd, a0, true, IN_MODIFY),
        Sys::SETXATTR | Sys::REMOVEXATTR => sys.path_event(cwd, a0, true, IN_ATTRIB),
        Sys::LSETXATTR | Sys::LREMOVEXATTR => sys.path_event(cwd, a0, false, IN_ATTRIB),
        Sys::FCHMODAT => sys.path_event(a0, a1, true, IN_ATTRIB),
        Sys::FCHMODAT2 | Sys::FCHOWNAT => {
            let flags = if call == Sys::FCHOWNAT { a4 } else { a3 };
            if flags & EMPTY_PATH != 0
                && crate::UserInPtr::<u8>::from(a1)
                    .as_c_path()
                    .is_ok_and(|p| p.is_empty())
            {
                sys.fd_event(a0, IN_ATTRIB)
            } else {
                sys.path_event(a0, a1, flags & NOFOLLOW == 0, IN_ATTRIB)
            }
        }
        Sys::UTIMENSAT => {
            let mask = utime_mask(a2);
            if mask != 0 && a1 == 0 {
                sys.fd_event(a0, mask)
            } else if mask != 0 {
                sys.path_event(a0, a1, a3 & NOFOLLOW == 0, mask)
            }
        }
        Sys::MKDIRAT | Sys::MKNODAT => sys.created(a0, a1),
        Sys::SYMLINKAT => sys.created(a1, a2),
        Sys::LINKAT => sys.linked(a0, a1, a2, a3, a4 & 0x400 != 0),
        _ => legacy(sys, call, args),
    }
}

/// The x86_64 calls the other architectures make through an `*at` one.
#[cfg(target_arch = "x86_64")]
fn legacy(sys: &Syscall<'_>, call: Sys, args: &[usize; 6]) {
    let [a0, a1, ..] = *args;
    let cwd = usize::from(FileDesc::CWD);
    match call {
        Sys::GETDENTS => sys.fd_event(a0, IN_ACCESS),
        Sys::CHMOD | Sys::CHOWN | Sys::UTIME | Sys::UTIMES => {
            sys.path_event(cwd, a0, true, IN_ATTRIB)
        }
        Sys::LCHOWN => sys.path_event(cwd, a0, false, IN_ATTRIB),
        Sys::FUTIMESAT => sys.path_event(a0, a1, true, IN_ATTRIB),
        Sys::MKDIR | Sys::MKNOD => sys.created(cwd, a0),
        Sys::SYMLINK => sys.created(cwd, a1),
        Sys::LINK => sys.linked(cwd, a0, cwd, a1, false),
        _ => {}
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn legacy(_: &Syscall<'_>, _: Sys, _: &[usize; 6]) {}

#[cfg(test)]
mod tests;
