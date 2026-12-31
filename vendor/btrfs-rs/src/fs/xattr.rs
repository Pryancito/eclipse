//! Extended attributes, kept as Linux btrfs keeps them: `XATTR_ITEM`s keyed
//! `(ino, XATTR_ITEM, name_hash(name))`, laid out like directory entries
//! (a zero location, the name, then the value), several to an item when
//! their names collide. Namespaces and permissions are the caller's.

use alloc::vec::Vec;

use super::Btrfs;
use crate::structs::*;
use crate::{Error, Result};

/// `XATTR_CREATE`: refuse a name already there.
pub const XATTR_CREATE: u32 = 1;
/// `XATTR_REPLACE`: refuse a name not there.
pub const XATTR_REPLACE: u32 = 2;

/// Items a leaf holds besides one xattr's: the header and one item header,
/// with the entry's own header (`BTRFS_MAX_XATTR_SIZE`).
const LEAF_HEADER: usize = 101;
const ITEM_HEADER: usize = 25;

impl Btrfs {
    fn xattr_key(ino: u64, name: &[u8]) -> Key {
        Key::new(super::ob(ino), XATTR_ITEM_KEY, crate::crc::name_hash(name))
    }

    /// The value of `name` on `ino`, `None` when it has none.
    pub fn get_xattr(&mut self, ino: u64, name: &[u8]) -> Result<Option<Vec<u8>>> {
        self.read_inode(ino)?;
        let item = self
            .tree()
            .get(super::rt(ino), Self::xattr_key(ino, name))?;
        Ok(item.and_then(|b| {
            parse_dir_entries(&b)
                .into_iter()
                .find(|(_, e)| e.name == name)
                .map(|(_, e)| e.data)
        }))
    }

    /// Every attribute name of `ino`.
    pub fn list_xattrs(&mut self, ino: u64) -> Result<Vec<Vec<u8>>> {
        self.read_inode(ino)?;
        let mut names = Vec::new();
        let mut t = self.tree();
        t.iter_from(
            super::rt(ino),
            Key::new(super::ob(ino), XATTR_ITEM_KEY, 0),
            |key, data| {
                if key.objectid != super::ob(ino) || key.item_type != XATTR_ITEM_KEY {
                    return Ok(false);
                }
                for (_, e) in parse_dir_entries(data) {
                    names.push(e.name);
                }
                Ok(true)
            },
        )?;
        Ok(names)
    }

    /// Set `name` to `value` (`flags`: [`XATTR_CREATE`], [`XATTR_REPLACE`]).
    /// `Exists` / `NotFound` for what the flags refuse, `NoSpace` for a
    /// name and value no leaf could hold.
    pub fn set_xattr(&mut self, ino: u64, name: &[u8], value: &[u8], flags: u32) -> Result<()> {
        if name.is_empty() || name.len() > 255 {
            return Err(Error::Invalid);
        }
        let max = self.nodesize() - LEAF_HEADER - ITEM_HEADER - DIR_ITEM_HDR_LEN;
        if name.len() + value.len() > max {
            return Err(Error::NoSpace);
        }
        self.prepare_mutation()?;
        self.check_subvol_writable(ino)?;
        self.qgroup_reserve_meta(ino)?;
        let mut inode = self.read_inode(ino)?;
        let key = Self::xattr_key(ino, name);
        let old = self.tree().get(super::rt(ino), key)?;
        let mut kept = Vec::new();
        let mut found = false;
        if let Some(b) = &old {
            for (range, e) in parse_dir_entries(b) {
                if e.name == name {
                    found = true;
                } else {
                    kept.extend_from_slice(&b[range]);
                }
            }
        }
        if found && flags & XATTR_CREATE != 0 {
            return Err(Error::Exists);
        }
        if !found && flags & XATTR_REPLACE != 0 {
            return Err(Error::NotFound);
        }
        let entry = DirEntryRaw {
            location: Key::new(0, 0, 0),
            transid: self.vol.transid,
            dir_type: FT_XATTR,
            name: name.to_vec(),
            data: value.to_vec(),
        };
        kept.extend_from_slice(&entry.encode());
        {
            let mut t = self.tree();
            match old {
                Some(_) => t.set_item(super::rt(ino), key, &kept)?,
                None => t.insert(super::rt(ino), key, &kept)?,
            }
        }
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }

    /// Remove `name` from `ino`: `NotFound` when it has no such attribute.
    pub fn remove_xattr(&mut self, ino: u64, name: &[u8]) -> Result<()> {
        self.prepare_mutation()?;
        let mut inode = self.read_inode(ino)?;
        let key = Self::xattr_key(ino, name);
        let Some(b) = self.tree().get(super::rt(ino), key)? else {
            return Err(Error::NotFound);
        };
        let mut kept = Vec::new();
        let mut found = false;
        for (range, e) in parse_dir_entries(&b) {
            if e.name == name {
                found = true;
            } else {
                kept.extend_from_slice(&b[range]);
            }
        }
        if !found {
            return Err(Error::NotFound);
        }
        {
            let mut t = self.tree();
            if kept.is_empty() {
                t.delete(super::rt(ino), key)?;
            } else {
                t.set_item(super::rt(ino), key, &kept)?;
            }
        }
        inode.ctime = self.now();
        self.write_inode(ino, &inode)?;
        self.commit(false)
    }
}
