//! Backref walks for `BTRFS_IOC_LOGICAL_INO(_V2)` (which files map a
//! logical address) and `BTRFS_IOC_INO_PATHS` (the paths of an inode), as
//! `btrfs inspect-internal logical-resolve` / `inode-resolve` use them
//! (Linux's `backref.c`: `iterate_inodes_from_logical`, `inode_to_path`).

use super::*;

/// The longest chain of parents walked for one path.
const MAX_DEPTH: usize = 4096;

impl Btrfs {
    /// Every `(inode, file offset, root)` whose data maps logical address
    /// `logical`: the file offset is the one `logical` is at, or with
    /// `ignore_offset` that of the start of each mapping of the extent.
    /// `NotFound` when no data extent holds `logical`.
    pub fn logical_ino(
        &mut self,
        logical: u64,
        ignore_offset: bool,
    ) -> Result<Vec<(u64, u64, u64)>> {
        // The extent item at or before `logical`: keyed backrefs and tree
        // blocks' items sort between, so walk back over them (a data extent
        // is at most 128 MiB).
        let mut cur = Key::new(logical, EXTENT_ITEM_KEY, u64::MAX);
        let (bytenr, item) = loop {
            let Some((k, d)) = self.tree().prev_item(EXTENT_TREE, cur)? else {
                return Err(Error::NotFound);
            };
            if k.item_type == EXTENT_ITEM_KEY {
                if logical < k.objectid + k.offset
                    && d.len() >= EXTENT_ITEM_LEN
                    && get_u64(&d, 16) & EXTENT_FLAG_DATA != 0
                {
                    break (k.objectid, d);
                }
                return Err(Error::NotFound);
            }
            if k.objectid.saturating_add(128 << 20) < logical || k.objectid == 0 {
                return Err(Error::NotFound);
            }
            cur = if k.item_type > EXTENT_ITEM_KEY {
                Key::new(k.objectid, EXTENT_ITEM_KEY, u64::MAX)
            } else {
                Key::new(k.objectid - 1, u8::MAX, u64::MAX)
            };
        };
        // The (root, inode) pairs that refer to it: inline refs, then keyed
        // ones. A shared (parent block) ref names a leaf, whose owner and
        // items say the same.
        let mut owners: Vec<(u64, u64)> = Vec::new();
        let mut parents: Vec<u64> = Vec::new();
        let mut p = crate::squota::data_refs_start(&item);
        while p < item.len() {
            match item[p] {
                EXTENT_DATA_REF_KEY if p + 29 <= item.len() => {
                    owners.push((get_u64(&item, p + 1), get_u64(&item, p + 9)));
                    p += 29;
                }
                SHARED_DATA_REF_KEY if p + 13 <= item.len() => {
                    parents.push(get_u64(&item, p + 1));
                    p += 13;
                }
                _ => break,
            }
        }
        self.tree().iter_from(
            EXTENT_TREE,
            Key::new(bytenr, EXTENT_DATA_REF_KEY, 0),
            |k, d| {
                if k.objectid != bytenr {
                    return Ok(false);
                }
                match k.item_type {
                    EXTENT_DATA_REF_KEY if d.len() >= 16 => {
                        owners.push((get_u64(d, 0), get_u64(d, 8)));
                    }
                    SHARED_DATA_REF_KEY => parents.push(k.offset),
                    _ => {}
                }
                Ok(true)
            },
        )?;
        for parent in parents {
            let block = self.vol.read_block(parent)?;
            let owner = crate::structs::header::owner(&block);
            for slot in 0..crate::structs::header::nritems(&block) as usize {
                let k = crate::structs::leaf::key(&block, slot);
                if k.item_type == EXTENT_DATA_KEY {
                    owners.push((owner, k.objectid));
                }
            }
        }
        owners.sort_unstable();
        owners.dedup();
        let pos = logical - bytenr;
        let mut out = Vec::new();
        for (root, objectid) in owners {
            let mut hits = Vec::new();
            let r = self
                .tree()
                .iter_from(root, Key::new(objectid, EXTENT_DATA_KEY, 0), |k, d| {
                    if k.objectid != objectid || k.item_type != EXTENT_DATA_KEY {
                        return Ok(false);
                    }
                    if d.len() >= FILE_EXTENT_REG_LEN
                        && d[20] != FILE_EXTENT_INLINE
                        && get_u64(d, 21) == bytenr
                    {
                        let (off, len) = (get_u64(d, 37), get_u64(d, 45));
                        if ignore_offset {
                            hits.push(k.offset);
                        } else if off <= pos && pos < off + len {
                            hits.push(k.offset + pos - off);
                        }
                    }
                    Ok(true)
                });
            match r {
                Ok(()) => {}
                // A root that is gone (a deleted subvolume being cleaned).
                Err(Error::NotFound) => continue,
                Err(e) => return Err(e),
            }
            out.extend(hits.into_iter().map(|o| (objectid, o, root)));
        }
        Ok(out)
    }

    /// The paths of inode `objectid` of subvolume `root`, from that
    /// subvolume's top: one per name it has.
    pub fn ino_paths(&mut self, root: u64, objectid: u64) -> Result<Vec<Vec<u8>>> {
        let mut out = Vec::new();
        for (parent, name) in self.names_of(root, objectid)? {
            let mut parts = alloc::vec![name];
            let mut dir = parent;
            for _ in 0..MAX_DEPTH {
                if dir == FIRST_FREE_OBJECTID {
                    break;
                }
                let Some((up, n)) = self.names_of(root, dir)?.into_iter().next() else {
                    return Err(Error::NotFound);
                };
                parts.push(n);
                dir = up;
            }
            let mut path = Vec::new();
            for (i, p) in parts.iter().rev().enumerate() {
                if i > 0 {
                    path.push(b'/');
                }
                path.extend_from_slice(p);
            }
            out.push(path);
        }
        Ok(out)
    }

    /// Every (parent directory, name) of an inode, from its `INODE_REF`
    /// and `INODE_EXTREF` items.
    fn names_of(&mut self, root: u64, objectid: u64) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut out = Vec::new();
        self.tree()
            .iter_from(root, Key::new(objectid, INODE_REF_KEY, 0), |k, d| {
                if k.objectid != objectid || k.item_type > INODE_EXTREF_KEY {
                    return Ok(false);
                }
                let mut p = 0;
                match k.item_type {
                    INODE_REF_KEY => {
                        // index u64, name_len u16, name
                        while p + 10 <= d.len() {
                            let n = u16::from_le_bytes([d[p + 8], d[p + 9]]) as usize;
                            let Some(name) = d.get(p + 10..p + 10 + n) else {
                                break;
                            };
                            out.push((k.offset, name.to_vec()));
                            p += 10 + n;
                        }
                    }
                    INODE_EXTREF_KEY => {
                        // parent u64, index u64, name_len u16, name
                        while p + 18 <= d.len() {
                            let parent = get_u64(d, p);
                            let n = u16::from_le_bytes([d[p + 16], d[p + 17]]) as usize;
                            let Some(name) = d.get(p + 18..p + 18 + n) else {
                                break;
                            };
                            out.push((parent, name.to_vec()));
                            p += 18 + n;
                        }
                    }
                    _ => {}
                }
                Ok(true)
            })?;
        Ok(out)
    }
}
