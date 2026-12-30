//! Where an AF_UNIX pathname socket lives in the filesystem, and who may
//! reach it there.
//!
//! The sockets themselves are found through the in-kernel registry, by
//! name. That name used to be the literal `sun_path`, and the filesystem
//! was never asked anything at `connect` or `sendto`: a socket in a
//! directory the caller could not search, or whose node it could not write,
//! was reachable all the same (`unix_find_bsd` does `kern_path` and
//! `path_permission(MAY_WRITE)`); a socket whose file had been unlinked
//! still answered; and a relative `sun_path` named one socket for every
//! working directory.
//!
//! Now a relative name is made absolute against the caller's working
//! directory, at `bind` and at `connect`/`sendto` alike, and the socket
//! remembers the node `bind` made for it. A `connect` or a `sendto` to a
//! socket with a node walks the path as the caller (search permission on
//! the way), and needs that very node at the end, a socket, writable by
//! the caller. Abstract names (leading NUL) have no file and are untouched.

use super::*;
use alloc::string::String;
use linux_object::fs::vfs::{FileType, FsError};

/// `MAY_WRITE`: what `unix_find_bsd` asks of the socket's node.
const ACCESS_WRITE: u16 = 0o2;
/// `may_create` on the parent: write and search.
const ACCESS_WRITE_SEARCH: u16 = 0o3;

/// `path` as a name from the root: a relative one is joined to `cwd`, and
/// `.`, `..` and repeated slashes are folded away, so every spelling of
/// one place gives one registry key. Lexical, as a key needs to be: the
/// node itself is found by walking the path the caller gave.
pub(super) fn absolute_unix_path(cwd: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let joined = (!path.starts_with('/')).then_some(cwd);
    for comp in joined
        .into_iter()
        .chain(core::iter::once(path))
        .flat_map(|p| p.split('/'))
    {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    let mut out = String::with_capacity(path.len() + cwd.len() + 1);
    for name in &parts {
        out.push('/');
        out.push_str(name);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// A pathname: not abstract (leading NUL) and not unnamed.
fn is_pathname(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('\0')
}

/// Errors from making the node that mean "this filesystem cannot hold a
/// socket node", where the socket is still bound, in the registry only.
fn fs_cannot_hold_sockets(err: &LxError) -> bool {
    matches!(err, LxError::ENOSYS | LxError::EOPNOTSUPP)
}

impl Syscall<'_> {
    /// The registry key for `path`: absolute for a pathname, unchanged for
    /// an abstract name.
    pub(super) fn unix_key(&self, path: &str) -> String {
        if is_pathname(path) && !path.starts_with('/') {
            absolute_unix_path(&self.linux_process().current_working_directory(), path)
        } else if is_pathname(path) {
            absolute_unix_path("/", path)
        } else {
            String::from(path)
        }
    }

    /// `bind(2)` of a pathname: the socket's node (`unix_bind_bsd`), made in
    /// a directory the caller may write, owned by the caller, with the
    /// socket's mode `0777` less the umask. Answers the node's
    /// `(dev, inode)`, or `None` on a filesystem that cannot hold one, and
    /// whether this call made it (and so must take it back if the bind
    /// fails).
    ///
    /// A node already there is `EADDRINUSE`, unless it is a socket node
    /// left by a socket that is gone, which is taken over (this kernel kept
    /// that leniency from before it made nodes). The node used to be made
    /// with every error ignored, owner root and mode `0666`, so a bind into
    /// a directory the caller could not write still took the name.
    pub(super) fn unix_bind_node(
        &self,
        key: &str,
        perm: u16,
    ) -> LxResult<(Option<(usize, usize)>, bool)> {
        let proc = self.linux_process();
        let (dir_path, file_name) = split_path(key);
        let dir = proc.lookup_inode_at(FileDesc::CWD, dir_path, true)?;
        let dir_metadata = dir.metadata()?;
        if let Ok(old) = dir.find(file_name) {
            let md = old.metadata()?;
            if md.type_ != FileType::Socket || UnixSocketState::lookup(key).is_some() {
                return Err(LxError::EADDRINUSE);
            }
            return Ok((Some((md.dev, md.inode)), false));
        }
        proc.check_access(&dir_metadata, ACCESS_WRITE_SEARCH, true)?;
        // `unix_bind_bsd`: `SOCK_INODE(sock)->i_mode` less the umask, so a
        // socket `fchmod`ed before its `bind` gives the node that mode.
        let mode = proc.create_mode(&dir_metadata, perm);
        let created = match dir.create(file_name, FileType::Socket, mode as u32) {
            Ok(created) => created,
            Err(FsError::NotSupported) => return Ok((None, false)),
            Err(e) => {
                let err = LxError::from(e);
                return if fs_cannot_hold_sockets(&err) {
                    Ok((None, false))
                } else {
                    Err(err)
                };
            }
        };
        linux_object::fs::dcache_invalidate_name(&dir, file_name);
        proc.initialize_created_metadata(&created, Some(&dir_metadata), mode, false)?;
        let md = created.metadata()?;
        Ok((Some((md.dev, md.inode)), true))
    }

    /// Take back the node [`Self::unix_bind_node`] made, for a bind that
    /// failed after it (`unix_bind_bsd`'s `out_unlink`).
    pub(super) fn unix_unbind_node(&self, key: &str) {
        let (dir_path, file_name) = split_path(key);
        if let Ok(dir) = self
            .linux_process()
            .lookup_inode_at(FileDesc::CWD, dir_path, true)
        {
            if dir.unlink(file_name).is_ok() {
                linux_object::fs::dcache_invalidate_name(&dir, file_name);
            }
        }
    }

    /// The registry key a `connect` or `sendto` to `path` reaches, once the
    /// caller is allowed to reach it (`unix_find_bsd`): the path walked as
    /// the caller, the node at its end the bound socket's own, a socket, and
    /// writable by the caller. `ENOENT` when the node is gone (unlinked),
    /// `ECONNREFUSED` when it is not that socket's, `EACCES` when it may not
    /// be written or the walk may not search a directory.
    ///
    /// A socket with no node (bound in the registry only, or by the kernel)
    /// is reached by name, as before.
    pub(super) fn unix_reach(&self, path: &str) -> LxResult<String> {
        let key = self.unix_key(path);
        if !is_pathname(path) {
            return Ok(key);
        }
        let Some(sock) = UnixSocketState::lookup(&key) else {
            return self.unix_reach_by_node(path, key);
        };
        let Some(node) = sock.fs_node() else {
            return Ok(key);
        };
        let proc = self.linux_process();
        let (inode, walked) = proc.lookup_inode_walked(FileDesc::CWD, path, true)?;
        let md = inode.metadata()?;
        if md.type_ != FileType::Socket || (md.dev, md.inode) != node {
            return Err(LxError::ECONNREFUSED);
        }
        proc.check_access(&md, ACCESS_WRITE, true)?;
        // `security_unix_find`.
        let server = sock.landlock_domain().cloned();
        drop(sock);
        linux_object::landlock::fs::unix_find(
            &proc.root_inode(),
            &walked.path(),
            &inode,
            server.as_deref(),
        )?;
        Ok(key)
    }

    /// No socket is bound by the name `key`: the socket node at `path`
    /// may still be a bound socket's, reached by another path than the one
    /// it was bound by. bubblewrap binds the session bus
    /// (`$XDG_RUNTIME_DIR/bus`) to `/run/pressure-vessel/bus` and Flatpak
    /// to `/run/flatpak/bus`; on Linux `connect` walks to the inode and
    /// finds the socket there. Answers that socket's name, or `key` when the
    /// walk ends at no bound socket node (the caller's `ENOENT`).
    fn unix_reach_by_node(&self, path: &str, key: String) -> LxResult<String> {
        let proc = self.linux_process();
        let Ok((inode, walked)) = proc.lookup_inode_walked(FileDesc::CWD, path, true) else {
            return Ok(key);
        };
        // Something is there, but no bound socket: a file that is not a
        // socket (`unix_find_bsd`: `!S_ISSOCK` is `ECONNREFUSED`, gVisor
        // `ConnectToFilePath`) or a socket node nobody listens behind any
        // more, which is the stale file PulseAudio unlinks on that answer.
        let md = inode.metadata()?;
        if md.type_ != FileType::Socket {
            return Err(LxError::ECONNREFUSED);
        }
        let Some(name) = UnixSocketState::name_of_node((md.dev, md.inode)) else {
            return Err(LxError::ECONNREFUSED);
        };
        proc.check_access(&md, ACCESS_WRITE, true)?;
        let server = UnixSocketState::lookup(&name).and_then(|s| s.landlock_domain().cloned());
        linux_object::landlock::fs::unix_find(
            &proc.root_inode(),
            &walked.path(),
            &inode,
            server.as_deref(),
        )?;
        Ok(name)
    }

    /// [`Self::unix_reach`] for an address a datagram is sent to.
    pub(super) fn unix_reach_endpoint(&self, endpoint: Endpoint) -> LxResult<Endpoint> {
        match endpoint {
            Endpoint::Unix(path) if is_pathname(&path) => {
                Ok(Endpoint::Unix(self.unix_reach(&path)?))
            }
            other => Ok(other),
        }
    }
}

#[cfg(test)]
mod reach_tests;

#[cfg(test)]
mod tests {
    use super::absolute_unix_path;

    #[test]
    fn a_relative_name_is_joined_to_the_working_directory() {
        assert_eq!(absolute_unix_path("/home/u", "sock"), "/home/u/sock");
        assert_eq!(
            absolute_unix_path("/home/u/", "./run/sock"),
            "/home/u/run/sock"
        );
        assert_eq!(absolute_unix_path("/home/u", "../v/sock"), "/home/v/sock");
        assert_eq!(absolute_unix_path("/", "sock"), "/sock");
    }

    #[test]
    fn an_absolute_name_is_only_folded() {
        assert_eq!(
            absolute_unix_path("/home/u", "/run//x/./sock"),
            "/run/x/sock"
        );
        assert_eq!(absolute_unix_path("/home/u", "/../sock"), "/sock");
    }
}
