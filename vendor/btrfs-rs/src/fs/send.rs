//! `BTRFS_IOC_SEND`: a read-only subvolume as a send stream (version 1),
//! whole or as the changes from a parent snapshot, for `btrfs receive`.
//!
//! The stream is made in two steps. [`Btrfs::send_begin`] compares the two
//! trees inode by inode (inode numbers are what a snapshot keeps) and plans
//! the commands: structure first, then file data, then attributes. File
//! data is not in the plan, only where to read it: [`Btrfs::send_next`]
//! reads it as it goes, so the stream comes out in pieces the caller writes
//! out between calls, without holding the volume.
//!
//! The plan, against what the receiver has (the parent, or an empty
//! subvolume):
//! 1. Names that go away are freed: an inode that loses every name it had
//!    and lives on is moved to an orphan name in the top directory
//!    (`o<ino>-<gen>-0`, as Linux names them), a directory that goes away
//!    too (it may still hold what moves out of it); other names are
//!    unlinked.
//! 2. The new tree is walked from its root, parents first: each new name is
//!    created (a new inode), renamed from the orphan name, or linked. Data
//!    of new and changed files is written, whole (a changed file is cut to
//!    nothing first). Extended attributes are set or removed.
//! 3. Orphan names left over are removed, directories that went away
//!    `rmdir`ed.
//! 4. Owner, mode and times, children before their directory.

use super::*;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};

/// `btrfs_ioctl_send_args.flags`.
pub const SEND_FLAG_NO_FILE_DATA: u64 = 0x1;
pub const SEND_FLAG_OMIT_STREAM_HEADER: u64 = 0x2;
pub const SEND_FLAG_OMIT_END_CMD: u64 = 0x4;
pub const SEND_FLAG_VERSION: u64 = 0x8;
pub const SEND_FLAG_COMPRESSED: u64 = 0x10;

// Commands (`enum btrfs_send_cmd`).
const C_SUBVOL: u16 = 1;
const C_SNAPSHOT: u16 = 2;
const C_MKFILE: u16 = 3;
const C_MKDIR: u16 = 4;
const C_MKNOD: u16 = 5;
const C_MKFIFO: u16 = 6;
const C_MKSOCK: u16 = 7;
const C_SYMLINK: u16 = 8;
const C_RENAME: u16 = 9;
const C_LINK: u16 = 10;
const C_UNLINK: u16 = 11;
const C_RMDIR: u16 = 12;
const C_SET_XATTR: u16 = 13;
const C_REMOVE_XATTR: u16 = 14;
const C_WRITE: u16 = 15;
const C_CLONE: u16 = 16;
const C_TRUNCATE: u16 = 17;
const C_CHMOD: u16 = 18;
const C_CHOWN: u16 = 19;
const C_UTIMES: u16 = 20;
const C_END: u16 = 21;

// Attributes (`enum btrfs_send_attr`).
const A_UUID: u16 = 1;
const A_CTRANSID: u16 = 2;
const A_INO: u16 = 3;
const A_SIZE: u16 = 4;
const A_MODE: u16 = 5;
const A_UID: u16 = 6;
const A_GID: u16 = 7;
const A_RDEV: u16 = 8;
const A_CTIME: u16 = 9;
const A_MTIME: u16 = 10;
const A_ATIME: u16 = 11;
const A_XATTR_NAME: u16 = 13;
const A_XATTR_DATA: u16 = 14;
const A_PATH: u16 = 15;
const A_PATH_TO: u16 = 16;
const A_PATH_LINK: u16 = 17;
const A_FILE_OFFSET: u16 = 18;
const A_DATA: u16 = 19;
const A_CLONE_UUID: u16 = 20;
const A_CLONE_CTRANSID: u16 = 21;
const A_CLONE_PATH: u16 = 22;
const A_CLONE_OFFSET: u16 = 23;
const A_CLONE_LEN: u16 = 24;

/// File data per `WRITE` (`BTRFS_SEND_READ_SIZE`).
const SEND_READ_SIZE: usize = 48 * 1024;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFIFO: u32 = 0o010000;
const S_IFSOCK: u32 = 0o140000;

/// One command being put together.
struct Cmd(Vec<u8>);

impl Cmd {
    fn new(cmd: u16) -> Self {
        let mut b = alloc::vec![0u8; 10];
        b[4..6].copy_from_slice(&cmd.to_le_bytes());
        Cmd(b)
    }
    fn attr(mut self, ty: u16, data: &[u8]) -> Self {
        self.0.extend_from_slice(&ty.to_le_bytes());
        self.0.extend_from_slice(&(data.len() as u16).to_le_bytes());
        self.0.extend_from_slice(data);
        self
    }
    fn u64(self, ty: u16, v: u64) -> Self {
        self.attr(ty, &v.to_le_bytes())
    }
    fn path(self, ty: u16, p: &[u8]) -> Self {
        self.attr(ty, p)
    }
    fn time(self, ty: u16, t: (u64, u32)) -> Self {
        let mut b = [0u8; 12];
        b[..8].copy_from_slice(&t.0.to_le_bytes());
        b[8..].copy_from_slice(&t.1.to_le_bytes());
        self.attr(ty, &b)
    }
    fn finish(mut self) -> Vec<u8> {
        let len = (self.0.len() - 10) as u32;
        self.0[0..4].copy_from_slice(&len.to_le_bytes());
        let crc = crate::crc::crc32c_update(0, &self.0);
        self.0[6..10].copy_from_slice(&crc.to_le_bytes());
        self.0
    }
}

/// What the stream needs of one inode.
#[derive(Clone, Debug, Default)]
struct Ino {
    generation: u64,
    size: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    rdev: u64,
    atime: (u64, u32),
    mtime: (u64, u32),
    ctime: (u64, u32),
    /// Birth time: with the generation, what tells an inode from a later
    /// one with the same number (this volume never moves its generation
    /// on, so a number used again after a delete keeps the old one).
    otime: (u64, u32),
    /// (parent directory, name), sorted.
    refs: Vec<(u64, Vec<u8>)>,
}

impl Ino {
    fn is_dir(&self) -> bool {
        self.mode & S_IFMT == S_IFDIR
    }
}

/// One step of the plan.
enum Op {
    Cmd(Vec<u8>),
    /// Write the file's data in `[off, end)`, read from `handle`, to `path`.
    Data {
        path: Vec<u8>,
        handle: u64,
        off: u64,
        end: u64,
    },
}

/// A send in progress (see [`Btrfs::send_begin`]).
pub struct SendStream {
    ops: VecDeque<Op>,
}

/// Where an extent's bytes are: (in the parent?, inode, file offset,
/// offset in the extent, length, file size).
type ExtentAt = (bool, u64, u64, u64, u64, u64);

/// Where a data extent can be cloned from on the receiving side, as
/// Linux's `find_extent_clone`: a file of this stream whose data went out
/// before, or a file of the parent snapshot.
struct Clones {
    /// The uuid and ctransid the stream gives this subvolume and its parent.
    me: ([u8; 16], u64),
    parent: Option<([u8; 16], u64)>,
    /// The parent's names as they are there, untouched.
    parent_names: Names,
    /// disk_bytenr -> where its bytes are: (in the parent?, inode, file
    /// offset, offset in the extent, length, file size).
    at: BTreeMap<u64, Vec<ExtentAt>>,
}

/// One regular extent of a file: (file offset, disk_bytenr, offset in the
/// extent, length), holes and inline ones left out.
fn regular_extents(items: &[(Key, Vec<u8>)]) -> Vec<(u64, u64, u64, u64)> {
    items
        .iter()
        .filter(|(_, d)| d.len() >= FILE_EXTENT_REG_LEN && d[20] == FILE_EXTENT_REG)
        .filter(|(_, d)| get_u64(d, 21) != 0)
        .map(|(k, d)| (k.offset, get_u64(d, 21), get_u64(d, 37), get_u64(d, 45)))
        .collect()
}

/// The receiver's view of names while the plan is made.
#[derive(Default)]
struct Names {
    refs: BTreeMap<u64, Vec<(u64, Vec<u8>)>>,
}

impl Names {
    fn path(&self, ino: u64) -> Vec<u8> {
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut cur = ino;
        let mut guard = 0;
        while cur != FIRST_FREE_OBJECTID && guard < 4096 {
            let Some((p, n)) = self.refs.get(&cur).and_then(|r| r.first()) else {
                break;
            };
            parts.push(n);
            cur = *p;
            guard += 1;
        }
        let mut out = Vec::new();
        for (i, p) in parts.iter().rev().enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(p);
        }
        out
    }
    fn path_of(&self, parent: u64, name: &[u8]) -> Vec<u8> {
        let mut p = self.path(parent);
        if !p.is_empty() {
            p.push(b'/');
        }
        p.extend_from_slice(name);
        p
    }
}

/// Marks, in `Names`, an inode of the parent that goes away.
const DEAD: u64 = 1 << 63;

fn orphan_name(ino: u64, gen: u64) -> Vec<u8> {
    alloc::format!("o{}-{}-0", ino, gen).into_bytes()
}

/// The (name, data) pairs packed in one `XATTR_ITEM`.
fn xattr_entries(d: &[u8], out: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
    let mut off = 0;
    while off + 30 <= d.len() {
        let data_len = get_u16(d, off + 25) as usize;
        let name_len = get_u16(d, off + 27) as usize;
        let n0 = off + 30;
        if n0 + name_len + data_len > d.len() {
            return;
        }
        out.insert(
            d[n0..n0 + name_len].to_vec(),
            d[n0 + name_len..n0 + name_len + data_len].to_vec(),
        );
        off = n0 + name_len + data_len;
    }
}

impl Btrfs {
    /// Every inode of subvolume tree `root`, with its names.
    fn send_inodes(&mut self, root: u64) -> Result<BTreeMap<u64, Ino>> {
        let mut out: BTreeMap<u64, Ino> = BTreeMap::new();
        self.tree().iter_from(root, Key::MIN, |k, d| {
            if k.objectid < FIRST_FREE_OBJECTID {
                return Ok(true);
            }
            match k.item_type {
                INODE_ITEM_KEY if d.len() >= INODE_ITEM_LEN => {
                    let i = out.entry(k.objectid).or_default();
                    i.generation = get_u64(d, 0);
                    i.size = get_u64(d, 16);
                    i.uid = get_u32(d, 44);
                    i.gid = get_u32(d, 48);
                    i.mode = get_u32(d, 52);
                    i.rdev = get_u64(d, 56);
                    i.atime = (get_u64(d, 112), get_u32(d, 120));
                    i.ctime = (get_u64(d, 124), get_u32(d, 132));
                    i.mtime = (get_u64(d, 136), get_u32(d, 144));
                    i.otime = (get_u64(d, 148), get_u32(d, 156));
                }
                INODE_REF_KEY if k.objectid != FIRST_FREE_OBJECTID => {
                    let i = out.entry(k.objectid).or_default();
                    let mut off = 0;
                    while off + 10 <= d.len() {
                        let n = get_u16(d, off + 8) as usize;
                        if off + 10 + n > d.len() {
                            break;
                        }
                        i.refs.push((k.offset, d[off + 10..off + 10 + n].to_vec()));
                        off += 10 + n;
                    }
                }
                INODE_EXTREF_KEY => {
                    let i = out.entry(k.objectid).or_default();
                    let mut off = 0;
                    while off + 18 <= d.len() {
                        let parent = get_u64(d, off);
                        let n = get_u16(d, off + 16) as usize;
                        if off + 18 + n > d.len() {
                            break;
                        }
                        i.refs.push((parent, d[off + 18..off + 18 + n].to_vec()));
                        off += 18 + n;
                    }
                }
                _ => {}
            }
            Ok(true)
        })?;
        for i in out.values_mut() {
            i.refs.sort();
        }
        // Inodes with no name (open and unlinked when the snapshot was
        // taken) are not in the stream; the root has none and stays.
        out.retain(|&ino, i| ino == FIRST_FREE_OBJECTID || !i.refs.is_empty());
        Ok(out)
    }

    /// The items of type `ty` of inode `ino` in tree `root`.
    fn send_items(&mut self, root: u64, ino: u64, ty: u8) -> Result<Vec<(Key, Vec<u8>)>> {
        let mut out = Vec::new();
        self.tree().iter_from(root, Key::new(ino, ty, 0), |k, d| {
            if k.objectid != ino || k.item_type != ty {
                return Ok(false);
            }
            out.push((*k, d.to_vec()));
            Ok(true)
        })?;
        Ok(out)
    }

    fn send_xattrs(&mut self, root: u64, ino: u64) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let mut out = BTreeMap::new();
        for (_, d) in self.send_items(root, ino, XATTR_ITEM_KEY)? {
            xattr_entries(&d, &mut out);
        }
        Ok(out)
    }

    /// The name subvolume `id` has in its parent directory.
    fn send_subvol_name(&mut self, id: u64) -> Result<Vec<u8>> {
        let mut name = None;
        self.tree()
            .iter_from(ROOT_TREE, Key::new(id, ROOT_BACKREF_KEY, 0), |k, d| {
                if k.objectid == id && k.item_type == ROOT_BACKREF_KEY && d.len() >= 18 {
                    let n = get_u16(d, 16) as usize;
                    name = d.get(18..18 + n).map(|s| s.to_vec());
                }
                Ok(false)
            })?;
        Ok(name.unwrap_or_default())
    }

    /// Plan a send of read-only subvolume `root`, the changes since
    /// read-only `parent` if there is one. `flags` are `SEND_FLAG_*`.
    pub fn send_begin(&mut self, root: u64, parent: Option<u64>, flags: u64) -> Result<SendStream> {
        if flags & SEND_FLAG_VERSION != 0 || flags & SEND_FLAG_COMPRESSED != 0 {
            // Only version 1 of the stream is made here.
            return Err(Error::Unsupported("send stream version"));
        }
        for id in core::iter::once(root).chain(parent) {
            let info = self.subvol_info(id)?;
            if info.flags & super::subvol::ROOT_SUBVOL_RDONLY == 0 {
                return Err(Error::NotPermitted);
            }
        }
        // Everything this mount still holds goes in first: the trees are
        // read below.
        self.commit(false)?;
        let mut ops: VecDeque<Op> = VecDeque::new();
        if flags & SEND_FLAG_OMIT_STREAM_HEADER == 0 {
            let mut h = b"btrfs-stream\0".to_vec();
            h.extend_from_slice(&1u32.to_le_bytes());
            ops.push_back(Op::Cmd(h));
        }
        let info = self.subvol_info(root)?;
        let name = self.send_subvol_name(root)?;
        // A subvolume that was itself received is known by where it came
        // from, as the sender's parent is (Linux's `send_subvol_begin`):
        // a chain of sends then finds its parents all the way down.
        let known = |u: [u8; 16], r: [u8; 16]| if r.iter().any(|&b| b != 0) { r } else { u };
        let uuid = known(info.uuid, info.received_uuid);
        let begin = match parent {
            None => Cmd::new(C_SUBVOL)
                .path(A_PATH, &name)
                .attr(A_UUID, &uuid)
                .u64(A_CTRANSID, info.ctransid),
            Some(p) => {
                let pi = self.subvol_info(p)?;
                Cmd::new(C_SNAPSHOT)
                    .path(A_PATH, &name)
                    .attr(A_UUID, &uuid)
                    .u64(A_CTRANSID, info.ctransid)
                    .attr(A_CLONE_UUID, &known(pi.uuid, pi.received_uuid))
                    .u64(A_CLONE_CTRANSID, pi.ctransid)
            }
        };
        ops.push_back(Op::Cmd(begin.finish()));
        let parent_ids = match parent {
            Some(p) => {
                let pi = self.subvol_info(p)?;
                Some((known(pi.uuid, pi.received_uuid), pi.ctransid))
            }
            None => None,
        };
        let mut clones = Clones {
            me: (uuid, info.ctransid),
            parent: parent_ids,
            parent_names: Names::default(),
            at: BTreeMap::new(),
        };
        self.send_plan(root, parent, flags, &mut clones, &mut ops)?;
        if flags & SEND_FLAG_OMIT_END_CMD == 0 {
            ops.push_back(Op::Cmd(Cmd::new(C_END).finish()));
        }
        Ok(SendStream { ops })
    }

    fn send_plan(
        &mut self,
        root: u64,
        parent: Option<u64>,
        flags: u64,
        clones: &mut Clones,
        ops: &mut VecDeque<Op>,
    ) -> Result<()> {
        let now = self.send_inodes(root)?;
        let old = match parent {
            Some(p) => self.send_inodes(p)?,
            None => {
                // What `SUBVOL` gives the receiver: an empty top directory.
                let mut m = BTreeMap::new();
                if let Some(r) = now.get(&FIRST_FREE_OBJECTID) {
                    m.insert(
                        FIRST_FREE_OBJECTID,
                        Ino {
                            generation: r.generation,
                            mode: S_IFDIR | 0o755,
                            ..Default::default()
                        },
                    );
                }
                m
            }
        };
        // The parent's files can be cloned from: it is on the receiver as it
        // is here.
        if let Some(p) = parent {
            for (&ino, i) in &old {
                clones.parent_names.refs.insert(ino, i.refs.clone());
                if i.mode & S_IFMT != S_IFREG {
                    continue;
                }
                for (off, bytenr, eoff, len) in
                    regular_extents(&self.send_items(p, ino, EXTENT_DATA_KEY)?)
                {
                    clones
                        .at
                        .entry(bytenr)
                        .or_default()
                        .push((true, ino, off, eoff, len, i.size));
                }
            }
        }
        let push = |ops: &mut VecDeque<Op>, c: Cmd| ops.push_back(Op::Cmd(c.finish()));
        // The same inode in both: same number, generation, birth time and
        // kind.
        let same = |ino: u64| match (old.get(&ino), now.get(&ino)) {
            (Some(a), Some(b)) => {
                a.generation == b.generation
                    && (ino == FIRST_FREE_OBJECTID
                        || (a.otime == b.otime && a.mode & S_IFMT == b.mode & S_IFMT))
            }
            _ => false,
        };
        // Symlinks whose target changed are made again.
        let mut remade: BTreeSet<u64> = BTreeSet::new();
        if let Some(p) = parent {
            for (&ino, i) in &now {
                if same(ino) && i.mode & S_IFMT == S_IFLNK {
                    let a = self.send_items(p, ino, EXTENT_DATA_KEY)?;
                    let b = self.send_items(root, ino, EXTENT_DATA_KEY)?;
                    if a != b {
                        remade.insert(ino);
                    }
                }
            }
        }
        let kept = |ino: u64| same(ino) && !remade.contains(&ino);
        // Where `names` keeps an inode of the parent: its own number, or,
        // for one that goes away while its number may be used again, the
        // number with the top bit set.
        let key = |ino: u64| if kept(ino) { ino } else { ino | DEAD };
        let mut names = Names::default();
        for (&ino, i) in &old {
            let refs = i.refs.iter().map(|(p, n)| (key(*p), n.clone())).collect();
            names.refs.insert(key(ino), refs);
        }

        // 1. Free the names that go away.
        let mut orphans: Vec<(u64, bool, u64)> = Vec::new(); // (ino, dir, generation)
                                                             // A name stays only if the directory it is in stays too (an inode
                                                             // number used again for a new directory is another directory).
        let staying = |ino: u64| -> Vec<(u64, Vec<u8>)> {
            if !kept(ino) {
                return Vec::new();
            }
            now[&ino]
                .refs
                .iter()
                .filter(|r| r.0 == FIRST_FREE_OBJECTID || kept(r.0))
                .cloned()
                .collect()
        };
        for (&ino, oi) in &old {
            if ino == FIRST_FREE_OBJECTID {
                continue;
            }
            let new_refs = staying(ino);
            let gone: Vec<(u64, Vec<u8>)> = oi
                .refs
                .iter()
                .filter(|r| !new_refs.contains(r))
                .map(|(p, n)| (key(*p), n.clone()))
                .collect();
            let k = key(ino);
            if gone.is_empty() {
                continue;
            }
            let survives = kept(ino);
            if oi.is_dir() || (survives && gone.len() == oi.refs.len()) {
                // Keep the inode (or its contents) under an orphan name.
                let from = names.path(k);
                let to_name = orphan_name(ino, oi.generation);
                let to = names.path_of(FIRST_FREE_OBJECTID, &to_name);
                push(
                    ops,
                    Cmd::new(C_RENAME).path(A_PATH, &from).path(A_PATH_TO, &to),
                );
                let r = names.refs.entry(k).or_default();
                r.retain(|x| !gone.contains(x));
                // The orphan name goes first: it is the one paths use.
                r.insert(0, (FIRST_FREE_OBJECTID, to_name));
                for g in gone.iter().skip(1) {
                    let p = names.path_of(g.0, &g.1);
                    push(ops, Cmd::new(C_UNLINK).path(A_PATH, &p));
                }
                orphans.push((k, oi.is_dir(), oi.generation));
            } else {
                for g in &gone {
                    let p = names.path_of(g.0, &g.1);
                    push(ops, Cmd::new(C_UNLINK).path(A_PATH, &p));
                }
                let r = names.refs.entry(k).or_default();
                r.retain(|x| !gone.contains(x));
            }
        }

        // 2. The new tree, parents first.
        let mut children: BTreeMap<u64, Vec<(Vec<u8>, u64)>> = BTreeMap::new();
        for (&ino, i) in &now {
            for (p, n) in &i.refs {
                children.entry(*p).or_default().push((n.clone(), ino));
            }
        }
        let mut order: Vec<u64> = alloc::vec![FIRST_FREE_OBJECTID];
        let mut queue: VecDeque<u64> = VecDeque::from([FIRST_FREE_OBJECTID]);
        let mut seen: BTreeSet<u64> = BTreeSet::from([FIRST_FREE_OBJECTID]);
        let mut created: BTreeSet<u64> = BTreeSet::new();
        let mut changed: BTreeSet<u64> = BTreeSet::new();
        // Inodes the receiver changed under us (data written again): their
        // times are sent even where the sender's stayed.
        let mut rewritten: BTreeSet<u64> = BTreeSet::new();
        while let Some(dir) = queue.pop_front() {
            let Some(kids) = children.get(&dir).cloned() else {
                continue;
            };
            for (name, ino) in kids {
                let i = &now[&ino];
                let path = names.path_of(dir, &name);
                let r = (dir, name.clone());
                if !kept(ino) && !created.contains(&ino) {
                    // A new inode, made here.
                    let kind = i.mode & S_IFMT;
                    let c = match kind {
                        S_IFDIR => Cmd::new(C_MKDIR).path(A_PATH, &path).u64(A_INO, ino),
                        S_IFREG => Cmd::new(C_MKFILE).path(A_PATH, &path).u64(A_INO, ino),
                        S_IFLNK => {
                            let target = self.read_link(ino_handle(root, ino))?;
                            Cmd::new(C_SYMLINK)
                                .path(A_PATH, &path)
                                .u64(A_INO, ino)
                                .path(A_PATH_LINK, &target)
                        }
                        S_IFIFO => Cmd::new(C_MKFIFO)
                            .path(A_PATH, &path)
                            .u64(A_INO, ino)
                            .u64(A_MODE, i.mode as u64)
                            .u64(A_RDEV, i.rdev),
                        S_IFSOCK => Cmd::new(C_MKSOCK)
                            .path(A_PATH, &path)
                            .u64(A_INO, ino)
                            .u64(A_MODE, i.mode as u64)
                            .u64(A_RDEV, i.rdev),
                        _ => Cmd::new(C_MKNOD)
                            .path(A_PATH, &path)
                            .u64(A_INO, ino)
                            .u64(A_MODE, i.mode as u64)
                            .u64(A_RDEV, i.rdev),
                    };
                    push(ops, c);
                    names.refs.insert(ino, alloc::vec![r]);
                    created.insert(ino);
                    if kind == S_IFREG && flags & SEND_FLAG_NO_FILE_DATA == 0 {
                        self.send_data(root, ino, i.size, &path, &names, clones, ops)?;
                        if i.size > 0 {
                            push(
                                ops,
                                Cmd::new(C_TRUNCATE).path(A_PATH, &path).u64(A_SIZE, i.size),
                            );
                        }
                    }
                    for (n, v) in self.send_xattrs(root, ino)? {
                        push(
                            ops,
                            Cmd::new(C_SET_XATTR)
                                .path(A_PATH, &path)
                                .attr(A_XATTR_NAME, &n)
                                .attr(A_XATTR_DATA, &v),
                        );
                    }
                } else {
                    let cur = names.refs.get(&ino).cloned().unwrap_or_default();
                    if !cur.contains(&r) {
                        let orphaned = cur.len() == 1
                            && cur[0].0 == FIRST_FREE_OBJECTID
                            && orphans.iter().any(|o| o.0 == ino);
                        let from = names.path(ino);
                        if orphaned {
                            push(
                                ops,
                                Cmd::new(C_RENAME)
                                    .path(A_PATH, &from)
                                    .path(A_PATH_TO, &path),
                            );
                            orphans.retain(|o| o.0 != ino);
                            names.refs.insert(ino, alloc::vec![r]);
                        } else {
                            push(
                                ops,
                                Cmd::new(C_LINK)
                                    .path(A_PATH, &path)
                                    .path(A_PATH_LINK, &from),
                            );
                            names.refs.entry(ino).or_default().push(r);
                        }
                    }
                    if parent.is_some() && kept(ino) && !changed.contains(&ino) {
                        changed.insert(ino);
                        #[allow(clippy::unnecessary_unwrap)]
                        let p = parent.unwrap();
                        if self
                            .send_changes(root, p, ino, &old[&ino], i, &names, flags, clones, ops)?
                        {
                            rewritten.insert(ino);
                        }
                    }
                }
                if seen.insert(ino) {
                    order.push(ino);
                    if i.is_dir() {
                        queue.push_back(ino);
                    }
                }
            }
        }
        // The top directory's own extended attributes.
        if let Some(p) = parent {
            if let (Some(a), Some(b)) =
                (old.get(&FIRST_FREE_OBJECTID), now.get(&FIRST_FREE_OBJECTID))
            {
                let (a, b) = (a.clone(), b.clone());
                self.send_changes(
                    root,
                    p,
                    FIRST_FREE_OBJECTID,
                    &a,
                    &b,
                    &names,
                    flags,
                    clones,
                    ops,
                )?;
                // Orphan names come and go in the top directory.
                rewritten.insert(FIRST_FREE_OBJECTID);
            }
        } else {
            for (n, v) in self.send_xattrs(root, FIRST_FREE_OBJECTID)? {
                push(
                    ops,
                    Cmd::new(C_SET_XATTR)
                        .path(A_PATH, b"")
                        .attr(A_XATTR_NAME, &n)
                        .attr(A_XATTR_DATA, &v),
                );
            }
        }

        // 3. Orphan names still there: the inodes have their new names, or
        // are gone.
        for &(ino, dir, gen) in &orphans {
            if dir {
                continue;
            }
            let p = names.path(ino);
            push(ops, Cmd::new(C_UNLINK).path(A_PATH, &p));
            let o = (FIRST_FREE_OBJECTID, orphan_name(ino & !DEAD, gen));
            if let Some(r) = names.refs.get_mut(&ino) {
                r.retain(|x| *x != o);
            }
        }
        for &(ino, dir, _) in orphans.iter().rev() {
            if dir {
                let p = names.path(ino);
                push(ops, Cmd::new(C_RMDIR).path(A_PATH, &p));
            }
        }

        // 4. Owner, mode, times: children before their directory.
        for &ino in order.iter().rev() {
            let i = &now[&ino];
            let o = old
                .get(&ino)
                .filter(|_| kept(ino) && !created.contains(&ino));
            let path = names.path(ino);
            let link = i.mode & S_IFMT == S_IFLNK;
            if o.is_none_or(|o| o.uid != i.uid || o.gid != i.gid) {
                push(
                    ops,
                    Cmd::new(C_CHOWN)
                        .path(A_PATH, &path)
                        .u64(A_UID, i.uid as u64)
                        .u64(A_GID, i.gid as u64),
                );
            }
            if !link && o.is_none_or(|o| o.mode != i.mode || o.uid != i.uid || o.gid != i.gid) {
                push(
                    ops,
                    Cmd::new(C_CHMOD)
                        .path(A_PATH, &path)
                        .u64(A_MODE, (i.mode & 0o7777) as u64),
                );
            }
            // A name in or out of a directory, or of the inode itself,
            // moves the receiver's times too.
            let moved = o.is_some_and(|o| o.refs != i.refs) || i.is_dir();
            let touched = rewritten.contains(&ino)
                || moved
                || o.is_none_or(|o| {
                    o.atime != i.atime
                        || o.mtime != i.mtime
                        || o.ctime != i.ctime
                        || o.size != i.size
                });
            if touched {
                push(
                    ops,
                    Cmd::new(C_UTIMES)
                        .path(A_PATH, &path)
                        .time(A_ATIME, i.atime)
                        .time(A_MTIME, i.mtime)
                        .time(A_CTIME, i.ctime),
                );
            }
        }
        Ok(())
    }

    /// What changed in inode `ino`, kept from the parent: data (written
    /// whole) and extended attributes.
    #[allow(clippy::too_many_arguments)]
    fn send_changes(
        &mut self,
        root: u64,
        parent: u64,
        ino: u64,
        o: &Ino,
        i: &Ino,
        names: &Names,
        flags: u64,
        clones: &mut Clones,
        ops: &mut VecDeque<Op>,
    ) -> Result<bool> {
        let path = names.path(ino);
        let before = ops.len();
        if i.mode & S_IFMT == S_IFREG {
            let a = self.send_items(parent, ino, EXTENT_DATA_KEY)?;
            let b = self.send_items(root, ino, EXTENT_DATA_KEY)?;
            if a != b && flags & SEND_FLAG_NO_FILE_DATA == 0 {
                ops.push_back(Op::Cmd(
                    Cmd::new(C_TRUNCATE)
                        .path(A_PATH, &path)
                        .u64(A_SIZE, 0)
                        .finish(),
                ));
                self.send_data(root, ino, i.size, &path, names, clones, ops)?;
            }
            if a != b || o.size != i.size {
                ops.push_back(Op::Cmd(
                    Cmd::new(C_TRUNCATE)
                        .path(A_PATH, &path)
                        .u64(A_SIZE, i.size)
                        .finish(),
                ));
            }
        }
        let xa = self.send_xattrs(parent, ino)?;
        let xb = self.send_xattrs(root, ino)?;
        for (n, v) in &xb {
            if xa.get(n) != Some(v) {
                ops.push_back(Op::Cmd(
                    Cmd::new(C_SET_XATTR)
                        .path(A_PATH, &path)
                        .attr(A_XATTR_NAME, n)
                        .attr(A_XATTR_DATA, v)
                        .finish(),
                ));
            }
        }
        for n in xa.keys() {
            if !xb.contains_key(n) {
                ops.push_back(Op::Cmd(
                    Cmd::new(C_REMOVE_XATTR)
                        .path(A_PATH, &path)
                        .attr(A_XATTR_NAME, n)
                        .finish(),
                ));
            }
        }
        Ok(ops.len() != before)
    }

    /// Plan the data of file `ino`: the ranges its extents map (holes and
    /// preallocated space are left out; the final truncate covers them).
    #[allow(clippy::too_many_arguments)]
    fn send_data(
        &mut self,
        root: u64,
        ino: u64,
        size: u64,
        path: &[u8],
        names: &Names,
        clones: &mut Clones,
        ops: &mut VecDeque<Op>,
    ) -> Result<()> {
        let handle = ino_handle(root, ino);
        let items = self.send_items(root, ino, EXTENT_DATA_KEY)?;
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let flush = |ranges: &mut Vec<(u64, u64)>, ops: &mut VecDeque<Op>| {
            for (off, end) in ranges.drain(..) {
                ops.push_back(Op::Data {
                    path: path.to_vec(),
                    handle,
                    off,
                    end,
                });
            }
        };
        for (k, d) in &items {
            if d.len() < FILE_EXTENT_HDR_LEN {
                continue;
            }
            let start = k.offset;
            let end = match d[20] {
                FILE_EXTENT_INLINE => start + get_u64(d, 8),
                FILE_EXTENT_REG if d.len() >= FILE_EXTENT_REG_LEN => {
                    if get_u64(d, 21) == 0 {
                        continue; // a hole
                    }
                    start + get_u64(d, 45)
                }
                _ => continue, // preallocated: reads as zeroes
            };
            let end = end.min(size);
            if end <= start {
                continue;
            }
            if d[20] == FILE_EXTENT_REG {
                let (bytenr, eoff) = (get_u64(d, 21), get_u64(d, 37));
                // Piece by piece: each part a file the receiver has holds
                // goes as a clone of it, the rest as data (Linux's
                // `send_extent_data` after `find_extent_clone`).
                let mut at = start;
                while at < end {
                    let e = eoff + (at - start);
                    let Some((c, n)) =
                        self.clone_source(clones, names, ino, at, bytenr, e, end - at)
                    else {
                        break;
                    };
                    flush(&mut ranges, ops);
                    ops.push_back(Op::Cmd(
                        c.path(A_PATH, path)
                            .u64(A_FILE_OFFSET, at)
                            .u64(A_CLONE_LEN, n)
                            .finish(),
                    ));
                    at += n;
                }
                if at == end {
                    continue;
                }
                clones.at.entry(bytenr).or_default().push((
                    false,
                    ino,
                    at,
                    eoff + (at - start),
                    end - at,
                    size,
                ));
                match ranges.last_mut() {
                    Some(last) if last.1 >= at => last.1 = last.1.max(end),
                    _ => ranges.push((at, end)),
                }
                continue;
            }
            match ranges.last_mut() {
                Some(last) if last.1 >= start => last.1 = last.1.max(end),
                _ => ranges.push((start, end)),
            }
        }
        flush(&mut ranges, ops);
        Ok(())
    }

    /// A `CLONE` (without the destination) for `len` bytes of extent
    /// `bytenr` from `eoff`, if a file the receiver already has holds them
    /// at an offset it can clone from: sector-aligned, or ending at that
    /// file's end.
    #[allow(clippy::too_many_arguments)]
    fn clone_source(
        &self,
        clones: &Clones,
        names: &Names,
        ino: u64,
        start: u64,
        bytenr: u64,
        eoff: u64,
        len: u64,
    ) -> Option<(Cmd, u64)> {
        let sector = self.vol.sb.sectorsize() as u64;
        if !start.is_multiple_of(sector) {
            return None;
        }
        let mut best: Option<(bool, u64, u64, u64)> = None; // (in parent, inode, from, len)
        for &(in_parent, src, soff, seoff, slen, ssize) in clones.at.get(&bytenr)? {
            // The source must hold the first byte asked for.
            if eoff < seoff || eoff >= seoff + slen {
                continue;
            }
            let from = soff + (eoff - seoff);
            // As much as it holds, never past its end of file (`EINVAL`).
            let mut n = len.min(seoff + slen - eoff).min(ssize.saturating_sub(from));
            if n % sector != 0 && from + n != ssize {
                n -= n % sector;
            }
            if n == 0 || !from.is_multiple_of(sector) {
                continue;
            }
            // Not over itself.
            if !in_parent && src == ino && from + n > start && start + n > from {
                continue;
            }
            if best.is_none_or(|b| n > b.3) {
                best = Some((in_parent, src, from, n));
            }
        }
        let (in_parent, src, from, n) = best?;
        let (ids, path) = if in_parent {
            (clones.parent?, clones.parent_names.path(src))
        } else {
            (clones.me, names.path(src))
        };
        Some((
            Cmd::new(C_CLONE)
                .attr(A_CLONE_UUID, &ids.0)
                .u64(A_CLONE_CTRANSID, ids.1)
                .path(A_CLONE_PATH, &path)
                .u64(A_CLONE_OFFSET, from),
            n,
        ))
    }

    pub fn send_next(&mut self, s: &mut SendStream, max: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = alloc::vec![0u8; SEND_READ_SIZE];
        while out.len() < max {
            let Some(op) = s.ops.pop_front() else {
                break;
            };
            match op {
                Op::Cmd(c) => out.extend_from_slice(&c),
                Op::Data {
                    path,
                    handle,
                    off,
                    end,
                } => {
                    let n = ((end - off) as usize).min(SEND_READ_SIZE);
                    let got = self.read(handle, off, &mut buf[..n])?;
                    if got > 0 && buf[..got].iter().any(|&b| b != 0) {
                        let c = Cmd::new(C_WRITE)
                            .path(A_PATH, &path)
                            .u64(A_FILE_OFFSET, off)
                            .attr(A_DATA, &buf[..got]);
                        out.extend_from_slice(&c.finish());
                    }
                    let next = off + got.max(1) as u64;
                    if got > 0 && next < end {
                        s.ops.push_front(Op::Data {
                            path,
                            handle,
                            off: next,
                            end,
                        });
                    }
                }
            }
        }
        Ok(out)
    }
}
