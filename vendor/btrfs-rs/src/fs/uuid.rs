//! The UUID tree (`BTRFS_UUID_TREE_OBJECTID`): which subvolume has a given
//! uuid, and which ones were received from a subvolume with a given uuid.
//! `btrfs receive` finds the parent of an incremental stream there, and
//! `btrfs send -p` the parent's own.
//!
//! An item is keyed by the uuid (its first eight bytes as the objectid, the
//! last eight as the offset, both little-endian) and holds the ids of the
//! subvolumes, eight bytes each.

use super::*;

pub const UUID_KEY_SUBVOL: u8 = 251;
pub const UUID_KEY_RECEIVED_SUBVOL: u8 = 252;

fn uuid_key(uuid: &[u8; 16], ty: u8) -> Key {
    Key::new(get_u64(uuid, 0), ty, get_u64(uuid, 8))
}

impl Btrfs {
    fn has_uuid_tree(&mut self) -> bool {
        self.tree().root(UUID_TREE).is_ok()
    }

    /// Record that subvolume `id` has (or was received from) `uuid`.
    pub(crate) fn uuid_tree_add(&mut self, uuid: &[u8; 16], ty: u8, id: u64) -> Result<()> {
        if uuid.iter().all(|&b| b == 0) || !self.has_uuid_tree() {
            return Ok(());
        }
        let key = uuid_key(uuid, ty);
        let mut t = self.tree();
        match t.get(UUID_TREE, key)? {
            Some(mut ids) => {
                if ids.as_chunks::<8>().0.iter().any(|c| get_u64(c, 0) == id) {
                    return Ok(());
                }
                ids.extend_from_slice(&id.to_le_bytes());
                t.set_item(UUID_TREE, key, &ids)?;
            }
            None => t.insert(UUID_TREE, key, &id.to_le_bytes())?,
        }
        self.apply_pending()
    }

    /// Forget that subvolume `id` has (or was received from) `uuid`.
    pub(crate) fn uuid_tree_remove(&mut self, uuid: &[u8; 16], ty: u8, id: u64) -> Result<()> {
        if uuid.iter().all(|&b| b == 0) || !self.has_uuid_tree() {
            return Ok(());
        }
        let key = uuid_key(uuid, ty);
        let mut t = self.tree();
        if let Some(ids) = t.get(UUID_TREE, key)? {
            let rest: Vec<u8> = ids
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|c| get_u64(&c[..], 0) != id)
                .flatten()
                .copied()
                .collect();
            if rest.is_empty() {
                t.delete(UUID_TREE, key)?;
            } else if rest.len() != ids.len() {
                t.set_item(UUID_TREE, key, &rest)?;
            }
        }
        self.apply_pending()
    }

    /// The uuid and received uuid of subvolume `id`'s root item.
    pub(crate) fn subvol_uuids(&mut self, id: u64) -> Result<([u8; 16], [u8; 16])> {
        let (_, item) = self.root_item_key(id)?;
        if item.len() < 295 {
            return Ok(([0; 16], [0; 16]));
        }
        let mut u = [0u8; 16];
        let mut r = [0u8; 16];
        u.copy_from_slice(&item[247..263]);
        r.copy_from_slice(&item[279..295]);
        Ok((u, r))
    }

    /// `BTRFS_IOC_SET_RECEIVED_SUBVOL` on subvolume `id`: it was received
    /// from the subvolume `uuid` as it was at `stransid` / `stime`. Returns
    /// the generation and time it was received at (`rtransid`, `rtime`).
    pub fn set_received_subvol(
        &mut self,
        id: u64,
        uuid: [u8; 16],
        stransid: u64,
        stime: (u64, u32),
    ) -> Result<(u64, (u64, u32))> {
        self.prepare_mutation()?;
        let (key, item) = self.root_item_key(id)?;
        if item.len() < ROOT_ITEM_LEN {
            return Err(Error::Unsupported("old root item"));
        }
        if get_u64(&item, 208) & super::subvol::ROOT_SUBVOL_RDONLY != 0 {
            return Err(Error::ReadOnly);
        }
        let old: [u8; 16] = item[279..295].try_into().unwrap();
        self.uuid_tree_remove(&old, UUID_KEY_RECEIVED_SUBVOL, id)?;
        let rtransid = self.vol.transid;
        let now = self.now();
        self.tree().update_in_place(ROOT_TREE, key, |d| {
            d[279..295].copy_from_slice(&uuid);
            put_u64(d, 311, stransid);
            put_u64(d, 319, rtransid);
            put_u64(d, 351, stime.0);
            put_u32(d, 359, stime.1);
            put_u64(d, 363, now.0);
            put_u32(d, 371, now.1);
        })?;
        self.uuid_tree_add(&uuid, UUID_KEY_RECEIVED_SUBVOL, id)?;
        self.commit(true)?;
        Ok((rtransid, now))
    }
}
