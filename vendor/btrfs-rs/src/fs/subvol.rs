//! Subvolumes, laid out as Linux btrfs lays them out: each one a tree of
//! its own (id 256 and up) with a `ROOT_ITEM` in the root tree, its root
//! directory inode 256, a `ROOT_REF`/`ROOT_BACKREF` pair naming where it
//! hangs, and a directory entry there whose location is the subvolume's
//! `ROOT_ITEM` key instead of an inode.
//!
//! Inode numbers start again at 256 in every subvolume, so the driver's
//! inode "handles" carry the tree: `(root << 48) | objectid`, with the top
//! level subvolume (`FS_TREE`) as root 0, so that every inode of a volume
//! without subvolumes keeps its own number as its handle.

use alloc::string::String;
use alloc::vec::Vec;

use super::Btrfs;
use crate::structs::*;
use crate::{Error, Result};

/// Where the tree sits in an inode handle.
pub(crate) const SUBVOL_SHIFT: u32 = 48;
const OBJ_MASK: u64 = (1 << SUBVOL_SHIFT) - 1;
/// Subvolume ids a handle can carry.
const MAX_SUBVOL_ID: u64 = (1 << (64 - SUBVOL_SHIFT)) - 1;

/// `BTRFS_ROOT_SUBVOL_RDONLY`.
pub const ROOT_SUBVOL_RDONLY: u64 = 1;

/// The handle of inode `objectid` of subvolume tree `root`.
pub fn ino_handle(root: u64, objectid: u64) -> u64 {
    if root == FS_TREE {
        objectid
    } else {
        (root << SUBVOL_SHIFT) | objectid
    }
}

/// The subvolume tree of an inode handle.
pub fn ino_root(handle: u64) -> u64 {
    match handle >> SUBVOL_SHIFT {
        0 => FS_TREE,
        r => r,
    }
}

/// The inode number of a handle inside its subvolume (what `stat` shows).
pub fn ino_objectid(handle: u64) -> u64 {
    handle & OBJ_MASK
}

#[inline]
pub(super) fn rt(handle: u64) -> u64 {
    ino_root(handle)
}

#[inline]
pub(super) fn ob(handle: u64) -> u64 {
    ino_objectid(handle)
}

/// What a directory entry of `dir` names: an inode of the same tree, or the
/// root directory of another subvolume.
pub(super) fn entry_target(dir: u64, location: &Key) -> Result<u64> {
    match location.item_type {
        INODE_ITEM_KEY => Ok(ino_handle(rt(dir), location.objectid)),
        ROOT_ITEM_KEY if is_subvol_id(location.objectid) => {
            Ok(ino_handle(location.objectid, FIRST_FREE_OBJECTID))
        }
        ROOT_ITEM_KEY => Err(Error::Unsupported("subvolume id past the handle range")),
        _ => Err(Error::Corrupt("dir entry location")),
    }
}

fn is_subvol_id(id: u64) -> bool {
    (FIRST_FREE_OBJECTID..=MAX_SUBVOL_ID).contains(&id)
}

/// One subvolume, as `BTRFS_IOC_GET_SUBVOL_INFO` and `btrfs subvolume
/// show/list` report it.
#[derive(Debug, Clone, Default)]
pub struct SubvolInfo {
    pub id: u64,
    /// The tree it hangs in, 0 for the top level.
    pub parent_id: u64,
    /// The directory of `parent_id` it hangs in.
    pub dirid: u64,
    pub name: Vec<u8>,
    pub generation: u64,
    pub flags: u64,
    pub uuid: [u8; 16],
    pub parent_uuid: [u8; 16],
    pub received_uuid: [u8; 16],
    pub ctransid: u64,
    pub otransid: u64,
    pub stransid: u64,
    pub rtransid: u64,
    pub ctime: (u64, u32),
    pub otime: (u64, u32),
    pub stime: (u64, u32),
    pub rtime: (u64, u32),
}

/// `ROOT_REF`/`ROOT_BACKREF` payload: dirid, sequence, name.
fn encode_root_ref(dirid: u64, sequence: u64, name: &[u8]) -> Vec<u8> {
    let mut d = alloc::vec![0u8; 18 + name.len()];
    put_u64(&mut d, 0, dirid);
    put_u64(&mut d, 8, sequence);
    put_u16(&mut d, 16, name.len() as u16);
    d[18..].copy_from_slice(name);
    d
}

fn parse_root_ref(d: &[u8]) -> Option<(u64, u64, &[u8])> {
    if d.len() < 18 {
        return None;
    }
    let len = get_u16(d, 16) as usize;
    Some((get_u64(d, 0), get_u64(d, 8), d.get(18..18 + len)?))
}

fn get_time(d: &[u8], off: usize) -> (u64, u32) {
    (get_u64(d, off), get_u32(d, off + 8))
}

fn put_time(d: &mut [u8], off: usize, t: (u64, u32)) {
    put_u64(d, off, t.0);
    put_u32(d, off + 8, t.1);
}

/// A subvolume's `ROOT_BACKREF`: parent, directory, index and name.
type RootBackref = (u64, u64, u64, Vec<u8>);

impl Btrfs {
    /// Every subvolume tree id, the top level first.
    pub fn subvolumes(&mut self) -> Result<Vec<u64>> {
        self.subvolume_ids()
    }

    /// The subvolume `ino` (a handle) lives in.
    pub fn subvol_of(&self, ino: u64) -> u64 {
        rt(ino)
    }

    /// The root directory handle of subvolume `id`.
    pub fn subvol_root_ino(&self, id: u64) -> u64 {
        ino_handle(id, FIRST_FREE_OBJECTID)
    }

    /// `..` of a subvolume's root directory: the directory it hangs in.
    /// `None` for anything else (the top level's root is its own parent).
    pub(super) fn subvol_parent(&mut self, ino: u64) -> Result<Option<u64>> {
        if rt(ino) == FS_TREE || ob(ino) != FIRST_FREE_OBJECTID {
            return Ok(None);
        }
        let back = self.root_backref(rt(ino))?;
        Ok(back.map(|(parent, dirid, _, _)| ino_handle(parent, dirid)))
    }

    /// The `ROOT_BACKREF` of `id`: (parent tree, dirid, sequence, name).
    fn root_backref(&mut self, id: u64) -> Result<Option<RootBackref>> {
        let mut out = None;
        self.tree()
            .iter_from(ROOT_TREE, Key::new(id, ROOT_BACKREF_KEY, 0), |k, d| {
                if k.objectid == id && k.item_type == ROOT_BACKREF_KEY {
                    if let Some((dirid, seq, name)) = parse_root_ref(d) {
                        out = Some((k.offset, dirid, seq, name.to_vec()));
                    }
                }
                Ok(false)
            })?;
        Ok(out)
    }

    pub(super) fn root_item_key(&mut self, id: u64) -> Result<(Key, Vec<u8>)> {
        self.tree()
            .find_first_in_range(
                ROOT_TREE,
                Key::new(id, ROOT_ITEM_KEY, 0),
                Key::new(id, ROOT_ITEM_KEY, u64::MAX),
            )?
            .ok_or(Error::NotFound)
    }

    /// What `btrfs subvolume show` prints about subvolume `id`.
    pub fn subvol_info(&mut self, id: u64) -> Result<SubvolInfo> {
        let (_, d) = self.root_item_key(id)?;
        if d.len() < 247 {
            return Err(Error::Corrupt("root item"));
        }
        let mut info = SubvolInfo {
            id,
            generation: get_u64(&d, 160),
            flags: get_u64(&d, 208),
            ..Default::default()
        };
        if d.len() >= ROOT_ITEM_LEN {
            info.uuid.copy_from_slice(&d[247..263]);
            info.parent_uuid.copy_from_slice(&d[263..279]);
            info.received_uuid.copy_from_slice(&d[279..295]);
            info.ctransid = get_u64(&d, 295);
            info.otransid = get_u64(&d, 303);
            info.stransid = get_u64(&d, 311);
            info.rtransid = get_u64(&d, 319);
            info.ctime = get_time(&d, 327);
            info.otime = get_time(&d, 339);
            info.stime = get_time(&d, 351);
            info.rtime = get_time(&d, 363);
        }
        if let Some((parent, dirid, _, name)) = self.root_backref(id)? {
            info.parent_id = parent;
            info.dirid = dirid;
            info.name = name;
        }
        Ok(info)
    }

    /// Whether subvolume `id` is read-only (a `-r` snapshot).
    pub fn subvol_read_only(&mut self, id: u64) -> Result<bool> {
        Ok(self.subvol_info(id)?.flags & ROOT_SUBVOL_RDONLY != 0)
    }

    /// `BTRFS_IOC_SUBVOL_SETFLAGS`: make subvolume `id` read-only or not.
    pub fn subvol_set_read_only(&mut self, id: u64, ro: bool) -> Result<()> {
        self.prepare_mutation()?;
        let (key, _) = self.root_item_key(id)?;
        self.tree().update_in_place(ROOT_TREE, key, |d| {
            let f = get_u64(d, 208);
            put_u64(
                d,
                208,
                if ro {
                    f | ROOT_SUBVOL_RDONLY
                } else {
                    f & !ROOT_SUBVOL_RDONLY
                },
            );
        })?;
        self.commit(true)
    }

    /// A refusal for a change inside a read-only subvolume.
    pub(super) fn check_subvol_writable(&mut self, ino: u64) -> Result<()> {
        if rt(ino) != FS_TREE && self.subvol_read_only(rt(ino))? {
            return Err(Error::ReadOnly);
        }
        Ok(())
    }

    /// The id the next subvolume gets: one past the highest object in the
    /// root tree, as Linux's `btrfs_find_free_objectid` of the tree root.
    fn next_subvol_id(&mut self) -> Result<u64> {
        let mut t = self.tree();
        let last = t.prev_item(ROOT_TREE, Key::new(LAST_FREE_OBJECTID, u8::MAX, u64::MAX))?;
        let id = match last {
            Some((k, _)) if k.objectid >= FIRST_FREE_OBJECTID => k.objectid + 1,
            _ => FIRST_FREE_OBJECTID,
        };
        if !is_subvol_id(id) {
            return Err(Error::NoSpace);
        }
        Ok(id)
    }

    /// A uuid for a new subvolume: no random source here, so a checksum of
    /// what makes it unique on this volume.
    fn new_subvol_uuid(&self, id: u64) -> [u8; 16] {
        let fsid = self.vol.sb.fsid();
        let (s, ns) = self.now();
        let mut seed = Vec::with_capacity(48);
        seed.extend_from_slice(&fsid);
        seed.extend_from_slice(&id.to_le_bytes());
        seed.extend_from_slice(&self.vol.transid.to_le_bytes());
        seed.extend_from_slice(&s.to_le_bytes());
        seed.extend_from_slice(&ns.to_le_bytes());
        let mut out = [0u8; 16];
        for (i, chunk) in out.chunks_mut(4).enumerate() {
            let c = crate::crc::crc32c_update((i as u32).wrapping_mul(0x9e37_79b9), &seed);
            chunk.copy_from_slice(&c.to_le_bytes());
        }
        // RFC 4122 version 4, variant 1, like a random uuid.
        out[6] = (out[6] & 0x0f) | 0x40;
        out[8] = (out[8] & 0x3f) | 0x80;
        out
    }

    /// A root item for a new subvolume tree whose root block is `bytenr`.
    fn new_root_item(&self, id: u64, bytenr: u64, level: u8, dir: &InodeItem) -> Vec<u8> {
        let generation = self.vol.transid;
        let mut item = alloc::vec![0u8; ROOT_ITEM_LEN];
        item[..INODE_ITEM_LEN].copy_from_slice(&dir.encode());
        put_u64(&mut item, 160, generation);
        put_u64(&mut item, 168, FIRST_FREE_OBJECTID); // root_dirid
        put_u64(&mut item, 176, bytenr);
        put_u64(&mut item, 192, self.vol.nodesize as u64); // bytes_used
        put_u32(&mut item, 216, 1); // refs
        item[238] = level;
        put_u64(&mut item, 239, generation); // generation_v2
        item[247..263].copy_from_slice(&self.new_subvol_uuid(id));
        put_u64(&mut item, 295, generation); // ctransid
        put_u64(&mut item, 303, generation); // otransid
        let now = self.now();
        put_time(&mut item, 327, now); // ctime
        put_time(&mut item, 339, now); // otime
        item
    }

    /// Hang subvolume `id` in `dir` as `name`: the `ROOT_REF`/`ROOT_BACKREF`
    /// pair and the directory entry (no `INODE_REF`: the entry points at a
    /// root, not an inode).
    fn link_subvol(&mut self, dir: u64, name: &[u8], id: u64) -> Result<()> {
        let index = self.next_dir_index(dir)?;
        let parent = rt(dir);
        let rref = encode_root_ref(ob(dir), index, name);
        {
            let mut t = self.tree();
            t.insert(ROOT_TREE, Key::new(parent, ROOT_REF_KEY, id), &rref)?;
            t.insert(ROOT_TREE, Key::new(id, ROOT_BACKREF_KEY, parent), &rref)?;
        }
        let entry = DirEntryRaw {
            location: Key::new(id, ROOT_ITEM_KEY, u64::MAX),
            transid: self.vol.transid,
            dir_type: FT_DIR,
            name: name.to_vec(),
            data: Vec::new(),
        }
        .encode();
        let hash = crate::crc::name_hash(name);
        let dir_key = Key::new(ob(dir), DIR_ITEM_KEY, hash);
        {
            let mut t = self.tree();
            match t.get(parent, dir_key)? {
                Some(mut existing) => {
                    existing.extend_from_slice(&entry);
                    t.set_item(parent, dir_key, &existing)?;
                }
                None => t.insert(parent, dir_key, &entry)?,
            }
            t.insert(parent, Key::new(ob(dir), DIR_INDEX_KEY, index), &entry)?;
        }
        let mut p = self.read_inode(dir)?;
        p.size += 2 * name.len() as u64;
        let now = self.now();
        p.mtime = now;
        p.ctime = now;
        self.write_inode(dir, &p)
    }

    /// The subvolume a mount with no `subvol=` or `subvolid=` shows: what
    /// the root tree's `default` entry names, the top level when it has none.
    pub fn default_subvol(&mut self) -> Result<u64> {
        let key = Key::new(
            ROOT_TREE_DIR,
            DIR_ITEM_KEY,
            crate::crc::name_hash(b"default"),
        );
        Ok(match self.tree().get(ROOT_TREE, key)? {
            Some(d) => parse_dir_entries(&d)
                .into_iter()
                .find(|(_, e)| e.name == b"default")
                .map_or(FS_TREE, |(_, e)| e.location.objectid),
            None => FS_TREE,
        })
    }

    /// `BTRFS_IOC_DEFAULT_SUBVOL`: make subvolume `id` (0 is the top level)
    /// the default. One that is not there is `ENOENT`.
    pub fn set_default_subvol(&mut self, id: u64) -> Result<()> {
        let id = if id == 0 { FS_TREE } else { id };
        if id != FS_TREE && !self.subvolume_ids()?.contains(&id) {
            return Err(Error::NotFound);
        }
        self.prepare_mutation()?;
        let key = Key::new(
            ROOT_TREE_DIR,
            DIR_ITEM_KEY,
            crate::crc::name_hash(b"default"),
        );
        let item = DirEntryRaw {
            location: Key::new(id, ROOT_ITEM_KEY, u64::MAX),
            transid: 0,
            dir_type: FT_DIR,
            name: b"default".to_vec(),
            data: Vec::new(),
        }
        .encode();
        {
            let mut t = self.tree();
            match t.delete(ROOT_TREE, key) {
                Ok(()) | Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
            t.insert(ROOT_TREE, key, &item)?;
        }
        let flags = self.vol.sb.incompat_flags();
        self.vol
            .sb
            .set_incompat_flags(flags | INCOMPAT_DEFAULT_SUBVOL);
        self.commit(false)
    }

    /// `BTRFS_IOC_SUBVOL_CREATE`: a new empty subvolume `name` in `dir`.
    /// Returns its id.
    pub fn subvol_create(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<u64> {
        let name = super::check_name(name)?;
        self.prepare_mutation()?;
        self.check_subvol_writable(dir)?;
        if self.read_inode(dir)?.kind() != FileKind::Dir {
            return Err(Error::NotDir);
        }
        if self.lookup_raw(dir, name)?.is_some() {
            return Err(Error::Exists);
        }
        let id = self.next_subvol_id()?;
        let generation = self.vol.transid;
        let now = self.now();
        let root_dir = InodeItem {
            generation,
            transid: generation,
            size: 0,
            nbytes: 0,
            block_group: 0,
            nlink: 1,
            uid: 0,
            gid: 0,
            mode: S_IFDIR | 0o755,
            rdev: 0,
            flags: 0,
            sequence: 0,
            atime: now,
            ctime: now,
            mtime: now,
            otime: now,
        };
        let bytenr = self.tree().new_empty_tree(id, generation)?;
        let item = {
            // The root item's own copy of the inode is what Linux leaves
            // there: a directory, one link, generation 1.
            let mut i = root_dir.clone();
            i.generation = 1;
            i.transid = 0;
            i.atime = (0, 0);
            i.ctime = (0, 0);
            i.mtime = (0, 0);
            i.otime = (0, 0);
            self.new_root_item(id, bytenr, 0, &i)
        };
        self.tree()
            .insert(ROOT_TREE, Key::new(id, ROOT_ITEM_KEY, 0), &item)?;
        let uuid: [u8; 16] = item[247..263].try_into().unwrap();
        self.uuid_tree_add(&uuid, super::uuid::UUID_KEY_SUBVOL, id)?;
        {
            let mut t = self.tree();
            t.insert(
                id,
                Key::new(FIRST_FREE_OBJECTID, INODE_ITEM_KEY, 0),
                &root_dir.encode(),
            )?;
            t.insert(
                id,
                Key::new(FIRST_FREE_OBJECTID, INODE_REF_KEY, FIRST_FREE_OBJECTID),
                &encode_inode_ref(0, b".."),
            )?;
        }
        self.link_subvol(dir, name, id)?;
        self.apply_pending()?;
        self.on_subvol_create(id)?;
        // Its top directory takes the properties of the one it is made in.
        let root = self.subvol_root_ino(id);
        self.inherit_props(dir, root)?;
        self.commit(true)?;
        Ok(id)
    }

    /// Remove subvolume `id`, named `name` in `dir`: refused while other
    /// subvolumes hang in it; its tree goes whole, data it shared with
    /// others stays theirs.
    pub(super) fn subvol_delete_entry(&mut self, dir: u64, name: &[u8], id: u64) -> Result<()> {
        self.check_subvol_writable(dir)?;
        let mut has_children = false;
        self.tree()
            .iter_from(ROOT_TREE, Key::new(id, ROOT_REF_KEY, 0), |k, _| {
                has_children = k.objectid == id && k.item_type == ROOT_REF_KEY;
                Ok(false)
            })?;
        if has_children {
            return Err(Error::NotEmpty);
        }
        if self.default_subvol()? == id {
            return Err(Error::NotPermitted);
        }
        self.remove_entry(dir, name)?;
        let parent = rt(dir);
        {
            let mut t = self.tree();
            for key in [
                Key::new(parent, ROOT_REF_KEY, id),
                Key::new(id, ROOT_BACKREF_KEY, parent),
            ] {
                match t.delete(ROOT_TREE, key) {
                    Ok(()) | Err(Error::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        self.drop_subvol_tree(id)?;
        self.commit(true)
    }

    /// `BTRFS_IOC_SNAP_DESTROY`: remove the subvolume `name` in `dir`.
    pub fn subvol_destroy(&mut self, dir: u64, name: &(impl AsRef<[u8]> + ?Sized)) -> Result<()> {
        let name = super::check_name(name)?;
        self.prepare_release()?;
        let ino = self.lookup_raw(dir, name)?.ok_or(Error::NotFound)?;
        if rt(ino) == rt(dir) || ob(ino) != FIRST_FREE_OBJECTID {
            return Err(Error::Invalid);
        }
        self.subvol_delete_entry(dir, name, rt(ino))
    }

    /// Free every block of tree `id` and drop the references its file
    /// extents hold, then its root item.
    fn drop_subvol_tree(&mut self, id: u64) -> Result<()> {
        let (root, level) = self.tree().root(id)?;
        let mut blocks = Vec::new();
        let mut data = Vec::new();
        self.walk_tree_blocks(root, level, &mut blocks, &mut data)?;
        for (bytenr, len, obj, back) in data {
            // The last reference takes its checksums too, if it had any.
            self.drop_data_ref(bytenr, len, ino_handle(id, obj), back, true)?;
        }
        for (bytenr, level) in blocks {
            self.alloc
                .free_tree_block(bytenr, id, level, BLOCK_GROUP_METADATA)?;
            self.vol.forget_block(bytenr);
        }
        let (uuid, received) = self.subvol_uuids(id)?;
        self.uuid_tree_remove(&uuid, super::uuid::UUID_KEY_SUBVOL, id)?;
        self.uuid_tree_remove(&received, super::uuid::UUID_KEY_RECEIVED_SUBVOL, id)?;
        let (key, _) = self.root_item_key(id)?;
        self.tree().delete(ROOT_TREE, key)?;
        self.roots.remove(&id);
        self.next_ino.remove(&id);
        self.apply_pending()
    }

    /// Every block under `bytenr` (at `level`), and every data extent its
    /// leaves map: (bytenr, len, objectid, backref offset).
    fn walk_tree_blocks(
        &mut self,
        bytenr: u64,
        level: u8,
        blocks: &mut Vec<(u64, u8)>,
        data: &mut Vec<(u64, u64, u64, u64)>,
    ) -> Result<()> {
        let b = self.vol.read_block(bytenr)?;
        if header::level(&b) != level {
            return Err(Error::Corrupt("tree level mismatch"));
        }
        blocks.push((bytenr, level));
        let n = header::nritems(&b) as usize;
        if level > 0 {
            let children: Vec<u64> = (0..n).map(|i| node::blockptr(&b, i)).collect();
            for c in children {
                self.walk_tree_blocks(c, level - 1, blocks, data)?;
            }
            return Ok(());
        }
        for slot in 0..n {
            let k = leaf::key(&b, slot);
            if k.item_type != EXTENT_DATA_KEY {
                continue;
            }
            if let Some(FileExtent::Regular {
                disk_bytenr,
                disk_num_bytes,
                offset,
                ..
            }) = FileExtent::parse(leaf::data(&b, slot))
            {
                if disk_bytenr != 0 {
                    data.push((
                        disk_bytenr,
                        disk_num_bytes,
                        k.objectid,
                        k.offset.wrapping_sub(offset),
                    ));
                }
            }
        }
        Ok(())
    }

    /// `BTRFS_IOC_SNAP_CREATE`: subvolume `src` as it is now, as a new
    /// subvolume `name` in `dir` (read-only with `read_only`). Returns its
    /// id.
    ///
    /// This driver edits tree blocks where they are, so a snapshot cannot
    /// share them with its source the way Linux's does: it gets a copy of
    /// every block, and one more reference to every data extent, which is
    /// what it shares.
    pub fn subvol_snapshot(
        &mut self,
        src: u64,
        dir: u64,
        name: &(impl AsRef<[u8]> + ?Sized),
        read_only: bool,
    ) -> Result<u64> {
        let name = super::check_name(name)?;
        self.prepare_mutation()?;
        self.check_subvol_writable(dir)?;
        if self.read_inode(dir)?.kind() != FileKind::Dir {
            return Err(Error::NotDir);
        }
        if self.lookup_raw(dir, name)?.is_some() {
            return Err(Error::Exists);
        }
        let (src_key, src_item) = self.root_item_key(src)?;
        if src_item.len() < ROOT_ITEM_LEN {
            return Err(Error::Unsupported("snapshot of an old root item"));
        }
        let id = self.next_subvol_id()?;
        let generation = self.vol.transid;
        let (root, level) = self.tree().root(src)?;
        // Room for the copy and for the extent tree it grows (a backref per
        // data extent): btrfs/033 ran the metadata chunk full part way
        // through its 51 snapshots of a 10240-extent file.
        let blocks = self.count_tree_blocks(root, level)?;
        self.ensure_metadata_for(2 * blocks * self.vol.nodesize as u64)?;
        let mut data = Vec::new();
        let new_root = self.copy_tree_block(root, level, id, &mut data)?;
        let mut item = src_item.clone();
        put_u64(&mut item, 160, generation);
        put_u64(&mut item, 176, new_root);
        item[238] = level;
        put_u64(&mut item, 239, generation);
        put_u32(&mut item, 216, 1); // refs
        put_u64(&mut item, 200, 0); // last_snapshot
        let flags = get_u64(&src_item, 208) & !ROOT_SUBVOL_RDONLY;
        put_u64(
            &mut item,
            208,
            if read_only {
                flags | ROOT_SUBVOL_RDONLY
            } else {
                flags
            },
        );
        let uuid = self.new_subvol_uuid(id);
        item[247..263].copy_from_slice(&uuid);
        let src_uuid: [u8; 16] = src_item[247..263].try_into().unwrap();
        item[263..279].copy_from_slice(&src_uuid); // parent_uuid
        item[279..295].fill(0); // received_uuid
        put_u64(&mut item, 295, generation); // ctransid
        put_u64(&mut item, 303, generation); // otransid
        put_u64(&mut item, 311, 0); // stransid
        put_u64(&mut item, 319, 0); // rtransid
        let now = self.now();
        put_time(&mut item, 327, now); // ctime
        put_time(&mut item, 339, now); // otime
        item[351..375].fill(0); // stime, rtime
        self.tree()
            .insert(ROOT_TREE, Key::new(id, ROOT_ITEM_KEY, generation), &item)?;
        self.uuid_tree_add(&uuid, super::uuid::UUID_KEY_SUBVOL, id)?;
        // The source remembers it was snapshotted now (`last_snapshot`).
        self.tree()
            .update_in_place(ROOT_TREE, src_key, |d| put_u64(d, 200, generation))?;
        self.apply_pending()?;
        for (bytenr, len, obj, back) in data {
            self.add_data_ref(bytenr, len, ino_handle(id, obj), back)?;
        }
        self.link_subvol(dir, name, id)?;
        self.apply_pending()?;
        self.on_subvol_create(id)?;
        self.commit(true)?;
        Ok(id)
    }

    /// Copy the block at `bytenr` (at `level`) and everything under it as
    /// blocks of tree `owner`: the copy's bytenr. The data extents the
    /// copied leaves map go into `data`, as [`Self::walk_tree_blocks`] lists
    /// them.
    /// How many blocks the tree under `bytenr` has: its leaves are counted
    /// from their parents, so only the nodes are read.
    fn count_tree_blocks(&mut self, bytenr: u64, level: u8) -> Result<u64> {
        if level == 0 {
            return Ok(1);
        }
        let b = self.vol.read_block(bytenr)?;
        let n = header::nritems(&b) as usize;
        if level == 1 {
            return Ok(1 + n as u64);
        }
        let kids: Vec<u64> = (0..n).map(|slot| node::blockptr(&b, slot)).collect();
        drop(b);
        let mut total = 1;
        for k in kids {
            total += self.count_tree_blocks(k, level - 1)?;
        }
        Ok(total)
    }

    fn copy_tree_block(
        &mut self,
        bytenr: u64,
        level: u8,
        owner: u64,
        data: &mut Vec<(u64, u64, u64, u64)>,
    ) -> Result<u64> {
        let src = self.vol.read_block(bytenr)?;
        if header::level(&src) != level {
            return Err(Error::Corrupt("tree level mismatch"));
        }
        let mut b = (*src).clone();
        drop(src);
        let n = header::nritems(&b) as usize;
        let generation = self.vol.transid;
        if level > 0 {
            for slot in 0..n {
                let child = node::blockptr(&b, slot);
                let copy = self.copy_tree_block(child, level - 1, owner, data)?;
                node::set_blockptr(&mut b, slot, copy);
                node::set_generation(&mut b, slot, generation);
            }
        } else {
            for slot in 0..n {
                let k = leaf::key(&b, slot);
                if k.item_type != EXTENT_DATA_KEY {
                    continue;
                }
                if let Some(FileExtent::Regular {
                    disk_bytenr,
                    disk_num_bytes,
                    offset,
                    ..
                }) = FileExtent::parse(leaf::data(&b, slot))
                {
                    if disk_bytenr != 0 {
                        data.push((
                            disk_bytenr,
                            disk_num_bytes,
                            k.objectid,
                            k.offset.wrapping_sub(offset),
                        ));
                    }
                }
            }
        }
        let at = self
            .alloc
            .alloc_tree_block(owner, level, BLOCK_GROUP_METADATA)?;
        header::set_bytenr(&mut b, at);
        header::set_owner(&mut b, owner);
        header::set_generation(&mut b, generation);
        self.vol.write_block(at, b)?;
        Ok(at)
    }

    /// The path of subvolume `id` from the top level, as `/proc/mounts`
    /// shows a mount of it (`subvol=/a/b`): `/` for the top level.
    pub fn subvol_path(&mut self, id: u64) -> Result<String> {
        let mut parts: Vec<String> = Vec::new();
        let mut cur = id;
        for _ in 0..4096 {
            if cur == FS_TREE {
                break;
            }
            let mut found = None;
            self.tree()
                .iter_from(ROOT_TREE, Key::new(cur, ROOT_BACKREF_KEY, 0), |k, d| {
                    if k.objectid == cur && k.item_type == ROOT_BACKREF_KEY && d.len() >= 18 {
                        let n = get_u16(d, 16) as usize;
                        found = d
                            .get(18..18 + n)
                            .map(|name| (k.offset, get_u64(d, 0), name.to_vec()));
                    }
                    Ok(false)
                })?;
            let (parent, dirid, name) = found.ok_or(Error::NotFound)?;
            let dir = self.path_in_subvol(ino_handle(parent, dirid))?;
            parts.push(alloc::format!("{}{}", dir, String::from_utf8_lossy(&name)));
            cur = parent;
        }
        let mut out = String::new();
        for p in parts.iter().rev() {
            out.push('/');
            out.push_str(p);
        }
        if out.is_empty() {
            out.push('/');
        }
        Ok(out)
    }

    /// The path of `ino` from the root of its subvolume, as
    /// `BTRFS_IOC_INO_LOOKUP` gives it: names joined by `/`, ending in `/`,
    /// empty for the subvolume's root itself.
    pub fn path_in_subvol(&mut self, ino: u64) -> Result<String> {
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut cur = ino;
        for _ in 0..4096 {
            if ob(cur) == FIRST_FREE_OBJECTID {
                break;
            }
            let mut found = None;
            self.tree()
                .iter_from(rt(cur), Key::new(ob(cur), INODE_REF_KEY, 0), |k, d| {
                    if k.objectid == ob(cur) && k.item_type == INODE_REF_KEY {
                        if let Some((_, _, name)) = parse_inode_refs(d).into_iter().next() {
                            found = Some((k.offset, name));
                        }
                    }
                    Ok(false)
                })?;
            let (parent, name) = found.ok_or(Error::NotFound)?;
            parts.push(name);
            cur = ino_handle(rt(cur), parent);
        }
        let mut out = String::new();
        for p in parts.iter().rev() {
            out.push_str(&String::from_utf8_lossy(p));
            out.push('/');
        }
        Ok(out)
    }
}
