//! `openat2(2)`: `openat` with a `struct open_how` and the `RESOLVE_*`
//! rules for the walk.
//!
//! GNU tar 1.35 (Ubuntu) opens every directory it extracts into with
//! `openat2(dirfd, "usr/", {O_PATH|O_DIRECTORY|O_NOFOLLOW, RESOLVE_BENEATH})`
//! and has no fallback for `ENOSYS`: without this call `dpkg-deb -x`
//! failed on the first nested directory of every package ("./usr/lib:
//! Cannot mkdir: Function not implemented"), which stopped Eclipse from
//! building Eclipse.
//!
//! The walk is judged name by name ([`resolve_beneath`]), then opened in
//! two steps that a rename or a link swapped in between cannot steer
//! elsewhere: the parent the walk reached is opened and checked to be the
//! very node the walk judged, and the last name is opened inside it with
//! `O_NOFOLLOW`.

use super::*;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use linux_object::fs::vfs::{FileType, INode};

/// `struct open_how` version 0: `flags`, `mode`, `resolve`, all `u64`.
pub(crate) const OPEN_HOW_SIZE_VER0: usize = 24;

/// Do not cross a mount point (bind mounts included).
pub(crate) const RESOLVE_NO_XDEV: u64 = 0x01;
/// Do not follow procfs's magic links (`/proc/<pid>/fd/N`, `exe`, ...).
pub(crate) const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
/// Do not follow any symbolic link.
pub(crate) const RESOLVE_NO_SYMLINKS: u64 = 0x04;
/// Never leave `dirfd`: no absolute path, no `..` above it, no link out.
pub(crate) const RESOLVE_BENEATH: u64 = 0x08;
/// `dirfd` is the root: `/` and `..` above it stay at it.
pub(crate) const RESOLVE_IN_ROOT: u64 = 0x10;
/// Only from the dentry cache, `EAGAIN` otherwise.
pub(crate) const RESOLVE_CACHED: u64 = 0x20;
const RESOLVE_ALL: u64 = RESOLVE_NO_XDEV
    | RESOLVE_NO_MAGICLINKS
    | RESOLVE_NO_SYMLINKS
    | RESOLVE_BENEATH
    | RESOLVE_IN_ROOT
    | RESOLVE_CACHED;
/// The rules that need the walk judged here.
const RESOLVE_WALK: u64 = RESOLVE_ALL & !RESOLVE_CACHED;

/// Links one walk follows before `ELOOP` (`MAXSYMLINKS`).
const MAX_LINKS: usize = 40;

/// `O_TMPFILE`'s own bit, which `OpenFlags` does not name.
const O_TMPFILE_BIT: u64 = 0o20000000;

/// `struct open_how`, as the caller passed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OpenHow {
    pub flags: u64,
    pub mode: u64,
    pub resolve: u64,
}

impl OpenHow {
    fn has(&self, flag: OpenFlags) -> bool {
        self.flags & flag.bits() as u64 != 0
    }
}

/// `build_open_how` + the `openat2` checks of `build_open_flags`: what
/// `openat` lets through without a word is `EINVAL` here.
pub(crate) fn check_open_how(how: &OpenHow) -> LxResult<()> {
    let valid = OpenFlags::all().bits() as u64 | O_TMPFILE_BIT;
    if how.flags & !valid != 0 {
        return Err(LxError::EINVAL);
    }
    // `openat` drops what `O_PATH` does not go with; `openat2` refuses it.
    if how.has(OpenFlags::PATH) {
        let path_flags =
            OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW | OpenFlags::CLOEXEC;
        if how.flags & !(path_flags.bits() as u64) != 0 {
            return Err(LxError::EINVAL);
        }
    }
    // A mode only means something to a call that may create.
    let creates = how.flags & (OpenFlags::CREATE.bits() as u64 | O_TMPFILE_BIT) != 0;
    if how.mode & !0o7777 != 0 || (!creates && how.mode != 0) {
        return Err(LxError::EINVAL);
    }
    if how.resolve & !RESOLVE_ALL != 0 {
        return Err(LxError::EINVAL);
    }
    if how.resolve & RESOLVE_BENEATH != 0 && how.resolve & RESOLVE_IN_ROOT != 0 {
        return Err(LxError::EINVAL);
    }
    // There is no lookup cache to answer from; `EAGAIN` is Linux's "do it
    // again without `RESOLVE_CACHED`", which is what every caller does.
    if how.resolve & RESOLVE_CACHED != 0 {
        return Err(LxError::EAGAIN);
    }
    Ok(())
}

/// Which node: its mount and its inode number. Every filesystem here
/// reports `dev` 0, so the mount is what tells two filesystems apart (and
/// a bind mount from what it binds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NodeId {
    pub mount: usize,
    pub ino: usize,
}

/// One step of the walk, as [`resolve_beneath`] asks it of the filesystem.
pub(crate) struct Step {
    pub id: NodeId,
    /// Its link text, when the node is a symbolic link.
    pub link: Option<String>,
    /// Whether that link is one of procfs's magic ones.
    pub magic: bool,
}

/// Where a judged walk ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// From the root (`true`) or from `dirfd`.
    pub absolute: bool,
    /// The names from there, every link spelled out and every `..` taken
    /// (a `..` stays only where the walk may go above `dirfd`).
    pub names: Vec<String>,
    /// What the walk found at each name of `names`, but a last one that is
    /// not there yet (`O_CREAT`).
    pub ids: Vec<NodeId>,
    /// The node the walk starts at: `dirfd`, or the root.
    pub start: NodeId,
    /// The path ended in `/`, `/.` or `/..`: what it names must be a
    /// directory, and a link there is followed.
    pub dir: bool,
}

impl Resolved {
    /// The path of the first `n` names.
    fn path_of(&self, n: usize) -> String {
        let names = self.names[..n].join("/");
        match (self.absolute, n) {
            (true, _) => alloc::format!("/{names}"),
            (false, 0) => String::from("."),
            (false, _) => names,
        }
    }

    /// The path of the parent of the last name, and the node it must be.
    fn parent(&self) -> Option<(String, NodeId)> {
        let n = self.names.len().checked_sub(1)?;
        let id = match n {
            0 => self.start,
            _ => *self.ids.get(n - 1)?,
        };
        Some((self.path_of(n), id))
    }
}

/// Judge the walk of `path` under the `RESOLVE_*` rules.
///
/// `look(p)` describes the node at `p` (relative to `dirfd`, `"."` being
/// `dirfd` itself, or absolute) without following a link at its end, and
/// answers as the real walk would (`ENOTDIR`, `EACCES`, ...); `ENOENT` for
/// the last name is fine (`O_CREAT` makes it). `follow_last` says whether a
/// link at the end is followed.
pub(crate) fn resolve_beneath(
    path: &str,
    resolve: u64,
    follow_last: bool,
    look: &mut dyn FnMut(&str) -> LxResult<Step>,
) -> LxResult<Resolved> {
    let beneath = resolve & RESOLVE_BENEATH != 0;
    let in_root = resolve & RESOLVE_IN_ROOT != 0;
    if path.is_empty() {
        return Err(LxError::ENOENT);
    }
    if path.starts_with('/') && beneath {
        return Err(LxError::EXDEV);
    }
    // `.`, `..` or nothing at the end: a directory is named, and a link
    // there must be followed to get to it.
    let dir = matches!(path.rsplit('/').next(), Some("" | "." | ".."));
    let mut r = Resolved {
        absolute: path.starts_with('/') && !in_root,
        names: Vec::new(),
        ids: Vec::new(),
        start: NodeId { mount: 0, ino: 0 },
        dir,
    };
    // An absolute path starts at the root and leaves `dirfd` alone.
    r.start = look(if r.absolute { "/" } else { "." })?.id;
    let no_xdev = resolve & RESOLVE_NO_XDEV != 0;
    // `RESOLVE_NO_XDEV`: the mount the path starts on.
    let mount = r.start.mount;
    let same_mount = |id: NodeId| match no_xdev && id.mount != mount {
        true => Err(LxError::EXDEV),
        false => Ok(()),
    };
    let mut todo: VecDeque<String> = split(path);
    let mut links = 0usize;
    while let Some(name) = todo.pop_front() {
        let last = todo.is_empty();
        if name == ".." {
            // What `..` climbs out of must be a directory the caller may
            // search: ask the real walk, which says ENOTDIR or EACCES.
            let here = r.path_of(r.names.len());
            let up = look(&alloc::format!("{here}/.."))?;
            match r.names.last().map(String::as_str) {
                Some(n) if n != ".." => {
                    r.names.pop();
                    r.ids.pop();
                }
                _ if beneath => return Err(LxError::EXDEV),
                // Above the root is the root, and above `dirfd` under
                // `RESOLVE_IN_ROOT` is `dirfd`.
                _ if in_root || r.absolute => {}
                _ => {
                    same_mount(up.id)?;
                    r.names.push(name);
                    r.ids.push(up.id);
                }
            }
            continue;
        }
        r.names.push(name);
        let step = match look(&r.path_of(r.names.len())) {
            Err(LxError::ENOENT) if last => break,
            other => other?,
        };
        same_mount(step.id)?;
        let Some(text) = step.link else {
            r.ids.push(step.id);
            continue;
        };
        if last && !follow_last && !r.dir {
            r.ids.push(step.id);
            continue;
        }
        if resolve & RESOLVE_NO_SYMLINKS != 0 {
            return Err(LxError::ELOOP);
        }
        if step.magic {
            // A magic link leads to an object, not to a path: no rule about
            // where the walk goes can be checked through one.
            let refused = RESOLVE_NO_MAGICLINKS | RESOLVE_BENEATH | RESOLVE_IN_ROOT;
            return Err(match resolve & refused {
                0 => LxError::EXDEV,
                _ => LxError::ELOOP,
            });
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(LxError::ELOOP);
        }
        r.names.pop();
        if text.starts_with('/') {
            if beneath {
                return Err(LxError::EXDEV);
            }
            r.names.clear();
            r.ids.clear();
            // Under `RESOLVE_IN_ROOT` the root is `dirfd`; otherwise the walk
            // goes on from the real root.
            if !in_root && !r.absolute {
                r.absolute = true;
                r.start = look("/")?.id;
                same_mount(r.start)?;
            }
        }
        for (i, n) in split(&text).into_iter().enumerate() {
            todo.insert(i, n);
        }
    }
    Ok(r)
}

/// The names of `path`, without the empty ones and `.`.
fn split(path: &str) -> VecDeque<String> {
    path.split('/')
        .filter(|n| !n.is_empty() && *n != ".")
        .map(ToString::to_string)
        .collect()
}

impl Syscall<'_> {
    /// `openat2(dirfd, path, how, size)`.
    pub async fn sys_openat2(
        &self,
        dir_fd: FileDesc,
        path: UserInPtr<u8>,
        how: UserInPtr<u64>,
        size: usize,
    ) -> SysResult {
        // `copy_struct_from_user`: smaller than version 0 is `EINVAL`, a
        // larger one is fine only when what this kernel does not know of is
        // zero.
        if size < OPEN_HOW_SIZE_VER0 {
            return Err(LxError::EINVAL);
        }
        if size > kernel_hal::PAGE_SIZE {
            return Err(LxError::E2BIG);
        }
        if size > OPEN_HOW_SIZE_VER0 {
            let tail = UserInPtr::<u8>::from(how.as_addr() + OPEN_HOW_SIZE_VER0)
                .read_array(size - OPEN_HOW_SIZE_VER0)?;
            if !crate::extensible_tail_is_empty(&tail) {
                return Err(LxError::E2BIG);
            }
        }
        let words = how.read_array(3)?;
        let how = OpenHow {
            flags: words[0],
            mode: words[1],
            resolve: words[2],
        };
        let path = path.as_c_path()?;
        info!(
            "openat2: dir_fd={:?}, path={:?}, how={:?}",
            dir_fd, path, how
        );
        check_open_how(&how)?;
        let (flags, mode) = (how.flags as usize, how.mode as usize);
        if how.resolve & RESOLVE_WALK == 0 {
            return self.openat_path_waiting(dir_fd, &path, flags, mode).await;
        }
        // `O_CREAT|O_EXCL` never follows a link at the end: a dangling one
        // is `EEXIST`, as it is for `openat`.
        let follow_last = !how.has(OpenFlags::NOFOLLOW)
            && !(how.has(OpenFlags::CREATE) && how.has(OpenFlags::EXCLUSIVE));
        let proc = self.linux_process();
        let walked = resolve_beneath(&path, how.resolve, follow_last, &mut |p| {
            step_of(&proc.lookup_inode_at(dir_fd, p, false)?)
        })?;
        let Some((parent, parent_id)) = walked.parent() else {
            // The walk ends where it starts: `dirfd` itself, or the root.
            let mut at = walked.path_of(0);
            if walked.dir && !at.ends_with('/') {
                at.push('/');
            }
            return self.openat_path_waiting(dir_fd, &at, flags, mode).await;
        };
        // The parent the walk judged, by whatever way it is reached now ...
        let path_dir = OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::CLOEXEC;
        let pfd = FileDesc::from(self.openat_path(dir_fd, &parent, path_dir.bits(), 0, None)?);
        let same = proc
            .get_file_like(pfd)
            .ok()
            .and_then(|f| f.downcast_ref::<File>().map(File::inode))
            .and_then(|inode| step_of(&inode).ok())
            .is_some_and(|s| s.id == parent_id);
        let ret = if !same {
            // Moved while this looked: Linux answers `EAGAIN` when a rename
            // races a `RESOLVE_BENEATH` walk, and so does this.
            Err(LxError::EAGAIN)
        } else {
            // ... and the last name inside it, where no link is followed:
            // the walk spelled out every one it had to follow.
            let mut last = walked.names.last().cloned().unwrap_or_default();
            if walked.dir {
                last.push('/');
            }
            let nofollow = flags | OpenFlags::NOFOLLOW.bits();
            self.openat_path_waiting(pfd, &last, nofollow, mode).await
        };
        let _ = self.sys_close(pfd);
        ret
    }
}

/// What the walk needs of `inode`.
fn step_of(inode: &Arc<dyn INode>) -> LxResult<Step> {
    let md = inode.metadata()?;
    let link = match md.type_ {
        FileType::SymLink => {
            let mut buf = crate::try_zeroed_buf(kernel_hal::PAGE_SIZE)?;
            let len = inode.read_at(0, &mut buf)?;
            Some(kernel_hal::user_path::bytes_to_path(&buf[..len]).into_owned())
        }
        _ => None,
    };
    Ok(Step {
        id: NodeId {
            mount: linux_object::fs::mount_id_of(inode),
            ino: md.inode,
        },
        magic: link.is_some() && linux_object::fs::is_magic_link(&**inode),
        link,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(path, mount, link text, a directory)`.
    type Tree = [(&'static str, usize, Option<&'static str>, bool)];

    /// A lookup over `tree`. `x/..` fails as the real walk does when `x` is
    /// no directory.
    fn look_in(tree: &Tree, p: &str) -> LxResult<Step> {
        let (p, up) = match p.strip_suffix("/..") {
            Some(base) => (base, true),
            None => (p, false),
        };
        let p = if p.is_empty() { "." } else { p };
        let i = tree
            .iter()
            .position(|(n, ..)| *n == p)
            .ok_or(LxError::ENOENT)?;
        let (_, mount, link, is_dir) = tree[i];
        if up && !is_dir {
            return Err(LxError::ENOTDIR);
        }
        Ok(Step {
            id: NodeId { mount, ino: i },
            link: link.filter(|_| !up).map(String::from),
            magic: false,
        })
    }

    /// The path [`resolve_beneath`] gives for `path` in `tree`.
    fn walk(tree: &Tree, path: &str, resolve: u64, follow_last: bool) -> LxResult<String> {
        let r = resolve_beneath(path, resolve, follow_last, &mut |p| look_in(tree, p))?;
        let mut s = r.path_of(r.names.len());
        if r.dir {
            s.push('/');
        }
        Ok(s)
    }

    const TREE: &Tree = &[
        (".", 1, None, true),
        ("/", 1, None, true),
        ("usr", 1, None, true),
        ("usr/lib", 1, None, true),
        ("file", 1, None, false),
        ("lib", 1, Some("usr/lib"), false),
        ("out", 1, Some("../etc"), false),
        ("abs", 1, Some("/etc"), false),
        ("/etc", 1, None, true),
        ("/etc/x", 3, None, true),
        ("mnt", 2, None, true),
    ];

    /// Lo que hace tar: `openat2(fd, "usr/", O_PATH|O_DIRECTORY|O_NOFOLLOW,
    /// RESOLVE_BENEATH)`.
    #[test]
    fn tar_opens_a_directory_beneath() {
        assert_eq!(walk(TREE, "usr/", RESOLVE_BENEATH, false).unwrap(), "usr/");
        assert_eq!(
            walk(TREE, "usr/lib/x", RESOLVE_BENEATH, false).unwrap(),
            "usr/lib/x"
        );
    }

    #[test]
    fn beneath_refuses_every_way_out() {
        for p in ["/etc", "..", "usr/../..", "out", "abs/x"] {
            assert_eq!(
                walk(TREE, p, RESOLVE_BENEATH, true),
                Err(LxError::EXDEV),
                "{p}"
            );
        }
        // Un enlace que se queda dentro, si.
        assert_eq!(
            walk(TREE, "lib/x", RESOLVE_BENEATH, true).unwrap(),
            "usr/lib/x"
        );
        assert_eq!(walk(TREE, "usr/..", RESOLVE_BENEATH, true).unwrap(), "./");
    }

    #[test]
    fn in_root_keeps_the_walk_at_dirfd() {
        assert_eq!(walk(TREE, "/usr", RESOLVE_IN_ROOT, true).unwrap(), "usr");
        assert_eq!(
            walk(TREE, "../../usr", RESOLVE_IN_ROOT, true).unwrap(),
            "usr"
        );
        // `/etc` del enlace es `etc` bajo dirfd, que aqui no existe aun.
        assert_eq!(walk(TREE, "abs", RESOLVE_IN_ROOT, true).unwrap(), "etc");
    }

    #[test]
    fn no_symlinks_and_no_xdev() {
        assert_eq!(
            walk(TREE, "lib/x", RESOLVE_NO_SYMLINKS, true),
            Err(LxError::ELOOP)
        );
        // El ultimo sin seguir (O_NOFOLLOW) no es seguir un enlace ...
        assert_eq!(
            walk(TREE, "lib", RESOLVE_NO_SYMLINKS, false).unwrap(),
            "lib"
        );
        // ... pero `lib/.` nombra un directorio: hay que seguirlo.
        assert_eq!(
            walk(TREE, "lib/.", RESOLVE_NO_SYMLINKS, false),
            Err(LxError::ELOOP)
        );
        assert_eq!(
            walk(TREE, "mnt/x", RESOLVE_NO_XDEV, true),
            Err(LxError::EXDEV)
        );
        assert_eq!(walk(TREE, "usr/x", RESOLVE_NO_XDEV, true).unwrap(), "usr/x");
    }

    #[test]
    fn dot_dot_asks_the_directory_it_climbs_out_of() {
        assert_eq!(
            walk(TREE, "file/../usr", RESOLVE_BENEATH, true),
            Err(LxError::ENOTDIR)
        );
        // `file/.` pide un directorio: el open final, con la barra, dice
        // ENOTDIR.
        assert_eq!(
            walk(TREE, "file/.", RESOLVE_BENEATH, true).unwrap(),
            "file/"
        );
    }

    #[test]
    fn an_absolute_link_goes_on_from_the_root() {
        assert_eq!(
            walk(TREE, "abs/y", RESOLVE_NO_SYMLINKS, false),
            Err(LxError::ELOOP)
        );
        assert_eq!(
            walk(TREE, "abs/y", RESOLVE_NO_XDEV, true).unwrap(),
            "/etc/y"
        );
        assert_eq!(
            walk(TREE, "abs/x", RESOLVE_NO_XDEV, true),
            Err(LxError::EXDEV)
        );
        assert_eq!(
            walk(TREE, "/../etc", RESOLVE_NO_XDEV, true).unwrap(),
            "/etc"
        );
    }

    #[test]
    fn a_loop_of_links_is_eloop() {
        let tree: &Tree = &[(".", 1, None, true), ("a", 1, Some("a"), false)];
        assert_eq!(walk(tree, "a", RESOLVE_BENEATH, true), Err(LxError::ELOOP));
    }

    /// El open final abre este padre y comprueba que es este nodo.
    #[test]
    fn the_parent_is_the_last_node_the_walk_judged() {
        let r =
            resolve_beneath("lib/new", RESOLVE_BENEATH, true, &mut |p| look_in(TREE, p)).unwrap();
        assert_eq!(
            r.parent(),
            Some((String::from("usr/lib"), NodeId { mount: 1, ino: 3 }))
        );
        let top = resolve_beneath("new", RESOLVE_BENEATH, true, &mut |p| look_in(TREE, p)).unwrap();
        assert_eq!(
            top.parent(),
            Some((String::from("."), NodeId { mount: 1, ino: 0 }))
        );
    }

    #[test]
    fn the_struct_is_checked_strictly() {
        let ok = OpenHow {
            flags: 0,
            mode: 0,
            resolve: RESOLVE_BENEATH,
        };
        assert_eq!(check_open_how(&ok), Ok(()));
        let path = OpenFlags::PATH.bits() as u64;
        let bad = [
            OpenHow {
                flags: 1 << 40,
                ..ok
            },
            OpenHow { mode: 0o644, ..ok },
            OpenHow {
                resolve: 1 << 9,
                ..ok
            },
            OpenHow {
                resolve: RESOLVE_BENEATH | RESOLVE_IN_ROOT,
                ..ok
            },
            OpenHow {
                flags: path | OpenFlags::RDWR.bits() as u64,
                ..ok
            },
            OpenHow {
                flags: path | OpenFlags::TRUNCATE.bits() as u64,
                ..ok
            },
        ];
        for how in bad {
            assert_eq!(check_open_how(&how), Err(LxError::EINVAL), "{how:?}");
        }
        let tar = OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW | OpenFlags::CLOEXEC;
        assert_eq!(
            check_open_how(&OpenHow {
                flags: tar.bits() as u64,
                ..ok
            }),
            Ok(())
        );
        let create = OpenHow {
            flags: OpenFlags::CREATE.bits() as u64,
            mode: 0o644,
            resolve: 0,
        };
        assert_eq!(check_open_how(&create), Ok(()));
        assert_eq!(
            check_open_how(&OpenHow {
                resolve: RESOLVE_CACHED,
                ..ok
            }),
            Err(LxError::EAGAIN)
        );
    }
}
