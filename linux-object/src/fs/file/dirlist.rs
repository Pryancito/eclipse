//! The copy of a directory's listing that an open directory reads from.
//!
//! A directory was read by asking `get_entry_with_metadata(pos)` for the
//! entry at `pos`, and most filesystems number their entries by where they
//! stand in the listing now (ramfs `keys().nth(pos - 2)`, EclipseFS and
//! btrfs an index into the directory's items). The loop of `rm -r` and
//! systemd's `rm_rf_children` -- read a batch, unlink it, read on -- moved
//! every name still to come back by as many as were removed, so the read
//! skipped one name per name removed and `rmdir` answered `ENOTEMPTY`.
//!
//! The read takes a copy of the whole listing when it starts (at position
//! 0: the first `getdents`, and again after `rewinddir` or an `lseek` to 0)
//! and every later read, and every `lseek` to a position `telldir` gave,
//! indexes that copy. POSIX lets an entry added or removed after the read
//! started show or not; one neither added nor removed comes out exactly
//! once. The copy goes with the open file, or with the next read from 0.

use alloc::{string::String, sync::Arc, vec::Vec};

use rcore_fs::vfs::{FileType, INode, ListedEntries, ListedEntry, Metadata, Timespec};

use crate::error::LxError;

/// A directory's entries as a read of it started, and how the listing
/// ended: `ENOENT` at its end, or the error the filesystem gave there.
pub(super) struct Listing {
    entries: Arc<dyn ListedEntries>,
    end: LxError,
}

impl Listing {
    /// The listing of `inode` now: all at once where the filesystem can give
    /// it so ([`INode::entries`]), else one `get_entry_with_metadata` at a
    /// time until the end.
    pub(super) fn take(inode: &dyn INode) -> Result<Listing, LxError> {
        if let Some(entries) = inode.entries() {
            return Ok(Listing {
                entries: entries?,
                end: LxError::ENOENT,
            });
        }
        let mut entries = Vec::new();
        let end = loop {
            let id = entries.len();
            match inode.get_entry_with_metadata(id) {
                Ok((meta, name)) => entries.push(ListedEntry {
                    inode: meta.inode,
                    type_: meta.type_,
                    name,
                }),
                // `get_entry_with_metadata`'s default implementation resolves
                // the entry's metadata via `find(name)`, which can fail even
                // though the entry exists — e.g. the devfs root's ".." has no
                // parent, so `find("..")` returns EntryNotFound. Treating that
                // as end-of-directory truncates the listing (this made
                // `ls /dev` appear empty). Distinguish the two: if the name
                // still resolves, list it as a directory; only a missing name
                // means we reached the end.
                Err(e) => match inode.get_entry(id) {
                    Ok(name) => entries.push(ListedEntry {
                        inode: 0,
                        type_: FileType::Dir,
                        name,
                    }),
                    Err(_) => break LxError::from(e),
                },
            }
        };
        // Nothing listed and not the end: not something to read at all
        // (`ENOTDIR`), or a directory that cannot be read now.
        if entries.is_empty() && end != LxError::ENOENT {
            return Err(end);
        }
        Ok(Listing {
            entries: Arc::new(entries),
            end,
        })
    }

    /// The entry at `pos` with what `getdents` says of it (only `inode`
    /// and `type_` of the metadata are filled in), or how the listing ended.
    pub(super) fn at(&self, pos: usize) -> Result<(Metadata, String), LxError> {
        let entry = self.entries.get(pos).ok_or(self.end)?;
        Ok((entry_metadata(entry.inode, entry.type_), entry.name))
    }

    /// Whether `pos` is past the entries and the listing ended in an error
    /// rather than at the end of the directory: a copy worth taking again.
    pub(super) fn failed_at(&self, pos: usize) -> bool {
        pos >= self.entries.len() && self.end != LxError::ENOENT
    }
}

fn entry_metadata(inode: usize, type_: FileType) -> Metadata {
    let zero = Timespec { sec: 0, nsec: 0 };
    Metadata {
        dev: 0,
        inode,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: zero,
        mtime: zero,
        ctime: zero,
        type_,
        mode: 0,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
    }
}
