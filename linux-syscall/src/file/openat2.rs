//! `openat2(2)`: `openat` with a `struct open_how` and the `RESOLVE_*`
//! rules for the walk.
//!
//! GNU tar 1.35 (Ubuntu) opens every directory it extracts into with
//! `openat2(dirfd, "usr/", {O_PATH|O_DIRECTORY|O_NOFOLLOW, RESOLVE_BENEATH})`
//! and has no fallback for `ENOSYS`: without this call `dpkg-deb -x`
//! failed on the first nested directory of every package ("./usr/lib:
//! Cannot mkdir: Function not implemented"), which stopped Eclipse from
//! building Eclipse.

use super::*;
use alloc::collections::VecDeque;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use linux_object::fs::vfs::FileType;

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

/// `build_open_how` + the `openat2` checks of `build_open_flags`: what
/// `openat` lets through without a word is `EINVAL` here.
pub(crate) fn check_open_how(how: &OpenHow) -> LxResult<()> {
    let valid = OpenFlags::all().bits() as u64 | O_TMPFILE_BIT;
    if how.flags & !valid != 0 {
        return Err(LxError::EINVAL);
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
    // Creating or truncating is never done cached either.
    if how.resolve & RESOLVE_CACHED != 0 {
        return Err(LxError::EAGAIN);
    }
    Ok(())
}

/// One step of the walk, as [`resolve_beneath`] asks it of the filesystem.
pub(crate) struct Step {
    /// The node's device: a mount point changes it.
    pub dev: usize,
    /// Its link text, when the node is a symbolic link.
    pub link: Option<String>,
    /// Whether that link is one of procfs's magic ones.
    pub magic: bool,
}

/// Judge the walk of `path` from `dirfd` under the `RESOLVE_*` rules, and
/// give back the path to open: every link the walk follows spelled out and
/// every `..` taken, so that the open itself walks only plain names.
///
/// `look(p)` describes the node at `p` (relative to `dirfd`, `""` being
/// `dirfd` itself) without following a link at its end; `ENOENT` for the
/// last name is fine (`O_CREAT` makes it). `follow_last` says whether a
/// link at the end is followed.
pub(crate) fn resolve_beneath(
    path: &str,
    resolve: u64,
    follow_last: bool,
    look: &mut dyn FnMut(&str) -> LxResult<Step>,
) -> LxResult<String> {
    let beneath = resolve & RESOLVE_BENEATH != 0;
    let in_root = resolve & RESOLVE_IN_ROOT != 0;
    if path.is_empty() {
        return Err(LxError::ENOENT);
    }
    let trailing_slash = path.ends_with('/');
    if path.starts_with('/') && beneath {
        return Err(LxError::EXDEV);
    }
    let start_dev = if resolve & RESOLVE_NO_XDEV != 0 {
        Some(look("")?.dev)
    } else {
        None
    };
    let mut todo: VecDeque<String> = split(path);
    // Names from `dirfd` (from the root when `absolute`); `..` only when the
    // walk may go above `dirfd`.
    let mut out: Vec<String> = Vec::new();
    let mut absolute = path.starts_with('/') && !in_root;
    let root_ok = |look: &mut dyn FnMut(&str) -> LxResult<Step>| match start_dev {
        Some(dev) if look("/")?.dev != dev => Err(LxError::EXDEV),
        _ => Ok(()),
    };
    if absolute {
        root_ok(look)?;
    }
    let at = |absolute: bool, out: &[String]| {
        let names = out.join("/");
        if absolute {
            alloc::format!("/{names}")
        } else {
            names
        }
    };
    let mut links = 0usize;
    while let Some(name) = todo.pop_front() {
        let last = todo.is_empty();
        if name == ".." {
            match out.last().map(String::as_str) {
                Some(n) if n != ".." => {
                    out.pop();
                }
                _ if beneath => return Err(LxError::EXDEV),
                // Above the root is the root, and above `dirfd` under
                // `RESOLVE_IN_ROOT` is `dirfd`.
                _ if in_root || absolute => {}
                _ => out.push(name),
            }
            if let Some(dev) = start_dev {
                if look(&at(absolute, &out))?.dev != dev {
                    return Err(LxError::EXDEV);
                }
            }
            continue;
        }
        out.push(name);
        let here = at(absolute, &out);
        let step = match look(&here) {
            Err(LxError::ENOENT) if last => break,
            other => other?,
        };
        if let Some(dev) = start_dev {
            if step.dev != dev {
                return Err(LxError::EXDEV);
            }
        }
        let Some(text) = step.link else { continue };
        if last && !follow_last && !trailing_slash {
            continue;
        }
        if resolve & RESOLVE_NO_SYMLINKS != 0 {
            return Err(LxError::ELOOP);
        }
        if step.magic {
            // A magic link leads to an object, not to a path: no rule about
            // where the walk goes can be checked through one.
            if resolve & (RESOLVE_NO_MAGICLINKS | RESOLVE_BENEATH | RESOLVE_IN_ROOT) != 0 {
                return Err(LxError::ELOOP);
            }
        }
        links += 1;
        if links > MAX_LINKS {
            return Err(LxError::ELOOP);
        }
        out.pop();
        if text.starts_with('/') {
            if beneath {
                return Err(LxError::EXDEV);
            }
            out.clear();
            // Under `RESOLVE_IN_ROOT` the root is `dirfd`; otherwise the walk
            // goes on from the real root.
            absolute = !in_root;
            if absolute {
                root_ok(look)?;
            }
        }
        for (i, n) in split(&text).into_iter().enumerate() {
            todo.insert(i, n);
        }
    }
    let mut joined = match (absolute, out.is_empty()) {
        (false, true) => String::from("."),
        _ => at(absolute, &out),
    };
    if trailing_slash {
        joined.push('/');
    }
    Ok(joined)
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
        let walk = RESOLVE_NO_XDEV
            | RESOLVE_NO_MAGICLINKS
            | RESOLVE_NO_SYMLINKS
            | RESOLVE_BENEATH
            | RESOLVE_IN_ROOT;
        let path = if how.resolve & walk == 0 {
            path.into_owned()
        } else {
            let proc = self.linux_process();
            let follow_last = how.flags & OpenFlags::NOFOLLOW.bits() as u64 == 0;
            resolve_beneath(&path, how.resolve, follow_last, &mut |p| {
                let p = if p.is_empty() { "." } else { p };
                let inode = proc.lookup_inode_at(dir_fd, p, false)?;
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
                    dev: md.dev,
                    magic: link.is_some() && linux_object::fs::is_magic_link(&*inode),
                    link,
                })
            })?
        };
        self.openat_path_waiting(dir_fd, &path, how.flags as usize, how.mode as usize)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tree for [`resolve_beneath`]: `(path, dev, link text)`.
    fn walk(
        tree: &[(&str, usize, Option<&str>)],
        path: &str,
        resolve: u64,
        follow_last: bool,
    ) -> LxResult<String> {
        resolve_beneath(path, resolve, follow_last, &mut |p| {
            let p = if p.is_empty() { "." } else { p };
            tree.iter()
                .find(|(n, _, _)| *n == p)
                .map(|(_, dev, link)| Step {
                    dev: *dev,
                    link: link.map(String::from),
                    magic: false,
                })
                .ok_or(LxError::ENOENT)
        })
    }

    const TREE: &[(&str, usize, Option<&str>)] = &[
        (".", 1, None),
        ("usr", 1, None),
        ("usr/lib", 1, None),
        ("lib", 1, Some("usr/lib")),
        ("out", 1, Some("../etc")),
        ("abs", 1, Some("/etc")),
        ("mnt", 2, None),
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
        // Un enlace que se queda dentro, sí.
        assert_eq!(
            walk(TREE, "lib/x", RESOLVE_BENEATH, true).unwrap(),
            "usr/lib/x"
        );
        assert_eq!(walk(TREE, "usr/..", RESOLVE_BENEATH, true).unwrap(), ".");
    }

    #[test]
    fn in_root_keeps_the_walk_at_dirfd() {
        assert_eq!(walk(TREE, "/usr", RESOLVE_IN_ROOT, true).unwrap(), "usr");
        assert_eq!(
            walk(TREE, "../../usr", RESOLVE_IN_ROOT, true).unwrap(),
            "usr"
        );
        assert_eq!(walk(TREE, "abs", RESOLVE_IN_ROOT, true).unwrap(), "etc");
    }

    #[test]
    fn no_symlinks_and_no_xdev() {
        assert_eq!(
            walk(TREE, "lib/x", RESOLVE_NO_SYMLINKS, true),
            Err(LxError::ELOOP)
        );
        // El ultimo sin seguir (O_NOFOLLOW) no es seguir un enlace.
        assert_eq!(
            walk(TREE, "lib", RESOLVE_NO_SYMLINKS, false).unwrap(),
            "lib"
        );
        assert_eq!(
            walk(TREE, "mnt/x", RESOLVE_NO_XDEV, true),
            Err(LxError::EXDEV)
        );
        assert_eq!(walk(TREE, "usr/x", RESOLVE_NO_XDEV, true).unwrap(), "usr/x");
    }

    #[test]
    fn an_absolute_link_goes_on_from_the_root() {
        let tree: &[(&str, usize, Option<&str>)] = &[
            (".", 1, None),
            ("abs", 1, Some("/etc")),
            ("/", 1, None),
            ("/etc", 1, None),
            ("/etc/x", 3, None),
        ];
        assert_eq!(
            walk(tree, "abs/y", RESOLVE_NO_SYMLINKS, false),
            Err(LxError::ELOOP)
        );
        assert_eq!(
            walk(tree, "abs/y", RESOLVE_NO_XDEV, true).unwrap(),
            "/etc/y"
        );
        assert_eq!(
            walk(tree, "abs/x", RESOLVE_NO_XDEV, true),
            Err(LxError::EXDEV)
        );
        assert_eq!(
            walk(tree, "/../etc", RESOLVE_NO_XDEV, true).unwrap(),
            "/etc"
        );
    }

    #[test]
    fn a_loop_of_links_is_eloop() {
        let tree: &[(&str, usize, Option<&str>)] = &[(".", 1, None), ("a", 1, Some("a"))];
        assert_eq!(walk(tree, "a", RESOLVE_BENEATH, true), Err(LxError::ELOOP));
    }

    #[test]
    fn the_struct_is_checked_strictly() {
        let ok = OpenHow {
            flags: 0,
            mode: 0,
            resolve: RESOLVE_BENEATH,
        };
        assert_eq!(check_open_how(&ok), Ok(()));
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
        ];
        for how in bad {
            assert_eq!(check_open_how(&how), Err(LxError::EINVAL), "{how:?}");
        }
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
