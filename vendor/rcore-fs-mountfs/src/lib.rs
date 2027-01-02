#![cfg_attr(not(any(test, feature = "std")), no_std)]

extern crate alloc;
#[macro_use]
extern crate log;

use alloc::{
    boxed::Box,
    collections::BTreeMap,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{any::Any, future::Future, pin::Pin};
use rcore_fs::vfs::*;
use spin::RwLock;

/// The filesystem on which all the other filesystems are mounted
pub struct MountFS {
    /// The inner file system
    inner: Arc<dyn FileSystem>,
    /// All mounted children file systems
    mountpoints: RwLock<BTreeMap<INodeId, Arc<MountFS>>>,
    /// The mount point of this file system. Behind a lock because a move
    /// takes the filesystem, with everything mounted inside it, to another
    /// one: [`MNode::move_mount`].
    self_mountpoint: RwLock<Option<Arc<MNode>>>,
    /// Weak reference to self
    self_ref: Weak<MountFS>,
    /// The inode number of the inner root, once asked.
    root_ino: spin::Once<usize>,
}

type INodeId = usize;

/// [diag] Magic stamped into every live `MNode` at construction and verified on
/// entry to hot `INode` methods (see `check_poison`). The "intermittent" kernel
/// corruption (`timeout -s TERM 1 sleep 5`) surfaces as a `#PF` in
/// `<MNode as INode>::metadata` dereferencing a garbage inner-inode vtable
/// (`0x87`). Checking this canary (plus the inode fat pointer) before the deref
/// lets the method return `EIO` instead of faulting, and logs whether the slot
/// was reused (UAF — `poison` clobbered to another allocation's data) or the
/// inode pointer alone was overwritten (targeted wild write, `poison` intact).
const MNODE_POISON: u64 = 0x4d4e_4f44_455f_4f4b; // "MNODE_OK"

/// INode for `MountFS`
///
/// [diag] `repr(C)` pins the field order so `check_poison` can inspect the raw
/// words at known offsets without dereferencing: word0 = `poison`, word1/2 =
/// the `inode` fat pointer (data ptr, vtable ptr). The recorded corruption
/// leaves `poison` intact but clobbers the inode's vtable word to a tiny value
/// (`0x87`), so validating that word — not just `poison` — is what catches it.
#[repr(C)]
pub struct MNode {
    /// [diag] Corruption canary — first field so a UAF/realloc or a wild write
    /// over the head of the struct clobbers it before the pointers.
    poison: u64,
    /// The inner INode
    inode: Arc<dyn INode>,
    /// Associated `MountFS`
    vfs: Arc<MountFS>,
    /// Weak reference to self
    self_ref: Weak<MNode>,
}

impl MNode {
    /// [defense-in-depth] Verify the corruption canary before dereferencing the
    /// inner inode. Called on entry to the hottest `INode` methods.
    ///
    /// The "intermittent" kernel corruption (`timeout -s TERM 1 sleep 5`) can
    /// leave an `MNode`'s inner `Arc<dyn INode>` fat pointer clobbered with a
    /// tiny value (`0x87`); the original code then called straight through that
    /// garbage vtable → `#PF` at `0x97` → (with the corruption already on the
    /// stack) a silent triple fault. This guard turns that machine-killing fault
    /// into a *recoverable* `EIO` for the one syscall that touched the bad node:
    /// the process gets an error, the kernel stays up. It also logs the exact
    /// clobber pattern (poison state + both halves of the inode fat pointer) so
    /// the corruption remains diagnosable.
    ///
    /// This does NOT fix the underlying wild write (whose primary victim is the
    /// executor stack, not these nodes — see `docs/README-crash-repro.md`); it
    /// is pure hardening of a known secondary crash site, in the spirit of the
    /// dedicated `#GP` IST stack.
    #[inline]
    fn check_poison(&self, who: &str) -> Result<()> {
        let raw = self as *const Self as *const u64;
        // SAFETY: self is a live &self reference; reading the first four words of
        // its own (repr(C)) storage is in-bounds even when the contents are
        // garbage. w0=poison, w1=inode.data, w2=inode.vtable, w3=vfs.
        let (w0, w1, w2, w3) = unsafe {
            (
                core::ptr::read_volatile(raw),
                core::ptr::read_volatile(raw.add(1)),
                core::ptr::read_volatile(raw.add(2)),
                core::ptr::read_volatile(raw.add(3)),
            )
        };
        // A live kernel pointer sits at 0xffff_ff00_0000_0000+ ; the corruption
        // sprays tiny values (0x01/0x87/…). Flag the inode fat pointer (data +
        // vtable) if either half is not a plausible kernel pointer — that is the
        // exact word (`0x87`) the recorded #PF dereferenced.
        //
        // "Plausible" is measured against `self`, not against a hardcoded
        // higher-half base: we are inside `self`'s own method, so its address is
        // by construction a live node in whatever address space this kernel runs
        // in. On bare metal that is the higher half and the test below is the
        // original one. Under libos the kernel is an ordinary Linux process and
        // every pointer is a low userspace address (`0x55f2…` in the CI log), so
        // the fixed floor called all of them garbage: `check_poison` guards
        // `read_at`, `write_at`, `metadata`, `find` and `get_entry`, so EVERY
        // MountFS operation returned `DeviceError`. The dynamic loader could not
        // resolve `PT_INTERP` and all 302 cases of the `Linux Libc Test Libos`
        // job failed at spawn, each logging "(poison ok) … *INODE-PTR-GARBAGE*"
        // — the canary intact, which is exactly what a false positive looks like.
        const HIGHER_HALF: u64 = 0xffff_8000_0000_0000;
        let self_addr = self as *const Self as u64;
        let bad_kptr = |w: u64| {
            if self_addr >= HIGHER_HALF {
                w < HIGHER_HALF
            } else {
                // libos: no higher half to anchor on. The wild write this guard
                // exists for sprays tiny values, and those stay caught.
                w < 0x1000
            }
        };
        let poison_bad = w0 != MNODE_POISON;
        let inode_bad = bad_kptr(w1) || bad_kptr(w2);
        if poison_bad || inode_bad {
            let poison_state = if poison_bad {
                "*POISON-CLOBBERED*"
            } else {
                "(poison ok)"
            };
            let inode_state = if inode_bad {
                "*INODE-PTR-GARBAGE*"
            } else {
                "(inode ok)"
            };
            error!(
                "[MNODE-CORRUPT] in {}: self={:p} poison={:#x} (want {:#x}) {} \
                 inode.data={:#x} inode.vtable={:#x} vfs={:#x} {} -> returning EIO \
                 instead of dereferencing (poison-intact + inode-bad == the wild \
                 write hit the inode fat pointer specifically, not a whole-slot UAF)",
                who, self, w0, MNODE_POISON, poison_state, w1, w2, w3, inode_state,
            );
            return Err(FsError::DeviceError);
        }
        Ok(())
    }
}

impl MountFS {
    /// `path_connected`: whether `node`, reached by climbing `..` in the
    /// filesystem, is still beneath this mount's root. Only a bind of a
    /// directory below its filesystem's root can lose a node that way (it
    /// was renamed out from under the bind), so a mount whose root has no
    /// parent answers at once. Linux's `follow_dotdot` then says `ENOENT`.
    pub fn reaches_root(&self, node: &Arc<dyn INode>) -> bool {
        let root = self.inner.root_inode();
        let Some(root_id) = root.node_identity() else {
            return true;
        };
        match root.find("..").ok().and_then(|p| p.node_identity()) {
            Some(up) if up != root_id => {}
            _ => return true,
        }
        let mut at = node.clone();
        for _ in 0..4096 {
            let Some(id) = at.node_identity() else {
                return true;
            };
            if id == root_id {
                return true;
            }
            let Ok(up) = at.find("..") else { return true };
            if up.node_identity() == Some(id) {
                return false;
            }
            at = up;
        }
        true
    }

    /// Whether anything is mounted on a directory of this filesystem.
    pub fn has_mounts(&self) -> bool {
        !self.mountpoints.read().is_empty()
    }

    /// The filesystem mounted at this mount point (not nested children).
    pub fn inner_fs(&self) -> Arc<dyn FileSystem> {
        self.inner.clone()
    }

    /// Create a `MountFS` wrapper for file system `fs`
    pub fn new(fs: Arc<dyn FileSystem>) -> Arc<Self> {
        MountFS {
            inner: fs,
            mountpoints: RwLock::new(BTreeMap::new()),
            self_mountpoint: RwLock::new(None),
            self_ref: Weak::default(),
            root_ino: spin::Once::new(),
        }
        .wrap()
    }

    /// Wrap pure `MountFS` with `Arc<..>`.
    fn wrap(self) -> Arc<Self> {
        let fs = Arc::new(self);
        let weak = Arc::downgrade(&fs);
        let ptr = Arc::into_raw(fs) as *mut Self;
        unsafe {
            (*ptr).self_ref = weak;
            Arc::from_raw(ptr)
        }
    }

    /// The node this filesystem is mounted on, if it is mounted.
    pub fn mountpoint(&self) -> Option<Arc<MNode>> {
        self.self_mountpoint.read().clone()
    }

    /// Strong type version of `root_inode`
    pub fn mountpoint_root_inode(&self) -> Arc<MNode> {
        MNode {
            poison: MNODE_POISON,
            inode: self.inner.root_inode(),
            vfs: self.self_ref.upgrade().unwrap(),
            self_ref: Weak::default(),
        }
        .wrap()
    }

    /// The root a lookup lands on at a mount point of this filesystem's: its
    /// own, or the top one's where more were mounted on it.
    ///
    /// A second mount on a directory goes on the root of the first, so a
    /// lookup that stopped at the first root never saw it: the mount was made,
    /// listed, and hidden under the one it covered. Linux's `follow_mount`
    /// climbs the same stack, so the last mount made on a directory is the one
    /// its path shows.
    fn top_root(self: &Arc<Self>) -> Arc<MNode> {
        let mut fs = self.clone();
        loop {
            let root = fs.mountpoint_root_inode();
            let above = match root.inode.metadata() {
                Ok(metadata) => fs.mountpoints.read().get(&metadata.inode).cloned(),
                Err(_) => None,
            };
            match above {
                Some(up) => fs = up,
                None => return root,
            }
        }
    }
}

/// What a tree copy does to each filesystem it copies.
pub type FsMapper<'a> = dyn FnMut(&Arc<dyn FileSystem>) -> Arc<dyn FileSystem> + 'a;

/// Which copy of a mount a [`MountFS::copy_tree`] made, by the mount it was
/// copied from.
pub struct TreeCopy {
    copies: Vec<(usize, Arc<MountFS>)>,
}

impl TreeCopy {
    /// `node` in the copy: the same inode of the same filesystem, reached
    /// through the copy of the mount it was reached through. `None` for a
    /// node of a mount that was not in the tree copied (one already
    /// unmounted, or of another tree).
    pub fn translate(&self, node: &MNode) -> Option<Arc<MNode>> {
        let from = Arc::as_ptr(&node.vfs) as usize;
        let (_, to) = self.copies.iter().find(|(old, _)| *old == from)?;
        Some(MNode::from_backing(to.clone(), node.inode.clone()))
    }

    /// The copy of the mount `fs` itself, if it was in the tree.
    pub fn copy_of(&self, fs: &Arc<MountFS>) -> Option<Arc<MountFS>> {
        let from = Arc::as_ptr(fs) as usize;
        self.copies
            .iter()
            .find(|(old, _)| *old == from)
            .map(|(_, to)| to.clone())
    }
}

impl MountFS {
    /// A copy of this mount and of every mount inside it, however deep, as
    /// `copy_tree` makes the mounts of a new mount namespace
    /// (`CLONE_NEWNS`): the same filesystems, mounted at the same places,
    /// in mounts of their own, so a mount or an unmount in one tree is not
    /// one in the other. The copy is mounted nowhere.
    pub fn copy_tree(self: &Arc<Self>) -> (Arc<MountFS>, TreeCopy) {
        self.copy_tree_with(&mut |fs| fs.clone())
    }

    /// [`copy_tree`](Self::copy_tree), with each copied mount's filesystem
    /// what `each` makes of the original's: a mount's flags live in a
    /// wrapper around its filesystem, and a copy's are its own
    /// (`clone_mnt` copies `mnt_flags`), so a remount in one namespace does
    /// not remount the other's.
    pub fn copy_tree_with(self: &Arc<Self>, each: &mut FsMapper<'_>) -> (Arc<MountFS>, TreeCopy) {
        let mut copy = TreeCopy { copies: Vec::new() };
        let top = self.copy_into(None, &mut copy, each);
        (top, copy)
    }

    fn copy_into(
        &self,
        mountpoint: Option<Arc<MNode>>,
        copy: &mut TreeCopy,
        each: &mut FsMapper<'_>,
    ) -> Arc<MountFS> {
        let new = MountFS {
            inner: each(&self.inner),
            mountpoints: RwLock::new(BTreeMap::new()),
            self_mountpoint: RwLock::new(mountpoint),
            self_ref: Weak::default(),
            root_ino: spin::Once::new(),
        }
        .wrap();
        copy.copies
            .push((self.self_ref.as_ptr() as usize, new.clone()));
        let children: Vec<(INodeId, Arc<MountFS>)> = self
            .mountpoints
            .read()
            .iter()
            .map(|(id, fs)| (*id, fs.clone()))
            .collect();
        for (id, child) in children {
            let Some(old_point) = child.self_mountpoint.read().clone() else {
                continue;
            };
            let point = MNode::from_backing(new.clone(), old_point.inode.clone());
            let child_copy = child.copy_into(Some(point), copy, each);
            new.mountpoints.write().insert(id, child_copy);
        }
        new
    }

    /// The mount at the top of the tree this one is in: the one mounted on
    /// nothing, which is the root mount of its tree.
    pub fn top(self: &Arc<Self>) -> Arc<MountFS> {
        let mut fs = self.clone();
        loop {
            let up = fs.self_mountpoint.read().as_ref().map(|p| p.vfs.clone());
            match up {
                Some(up) => fs = up,
                None => return fs,
            }
        }
    }

    /// Take every mount inside this one off its mount point, all the way
    /// down, and this one off its own (`umount_tree` of a namespace that is
    /// put). A mount and the ones mounted in it hold each other (its map of
    /// them, their mount point in it), so a tree no process uses any more
    /// is only freed once it is taken apart. What is open in it stays open.
    pub fn dismantle(&self) {
        *self.self_mountpoint.write() = None;
        let children = core::mem::take(&mut *self.mountpoints.write());
        for child in children.into_values() {
            child.dismantle();
        }
    }

    /// Whether this mount is mounted on another one.
    pub fn is_attached(&self) -> bool {
        self.self_mountpoint.read().is_some()
    }
}

impl MNode {
    fn wrap(self) -> Arc<Self> {
        let inode = Arc::new(self);
        let weak = Arc::downgrade(&inode);
        let ptr = Arc::into_raw(inode) as *mut Self;
        unsafe {
            (*ptr).self_ref = weak;
            Arc::from_raw(ptr)
        }
    }

    /// Mount file system `fs` at this INode
    pub fn mount(&self, fs: Arc<dyn FileSystem>) -> Result<Arc<MountFS>> {
        let metadata = self.inode.metadata()?;
        // A directory takes a directory, and a file that is not one takes a
        // filesystem whose root is not one either: a bind of `/dev/null` on
        // a file, which is how bubblewrap builds the `/dev` of a sandbox
        // (`do_loopback` asks only that both be or both not be directories).
        // (`graft_tree`: `d_is_dir(mountpoint) != d_is_dir(root)` is ENOTDIR).
        let point_is_dir = metadata.type_ == FileType::Dir;
        let root_is_dir = fs.root_inode().metadata()?.type_ == FileType::Dir;
        if root_is_dir != point_is_dir {
            return Err(FsError::NotDir);
        }
        if self.vfs.mountpoints.read().contains_key(&metadata.inode) {
            return Err(FsError::Busy);
        }
        let new_fs = MountFS {
            inner: fs,
            mountpoints: RwLock::new(BTreeMap::new()),
            self_mountpoint: RwLock::new(Some(self.self_ref.upgrade().unwrap())),
            self_ref: Weak::default(),
            root_ino: spin::Once::new(),
        }
        .wrap();
        self.vfs
            .mountpoints
            .write()
            .insert(metadata.inode, new_fs.clone());
        Ok(new_fs)
    }

    /// The mount this node was reached through.
    pub fn vfs(&self) -> Arc<MountFS> {
        self.vfs.clone()
    }

    /// Whether `other` is this same directory of this same mount.
    pub fn same_node(&self, other: &MNode) -> bool {
        Arc::ptr_eq(&self.vfs, &other.vfs)
            && (Arc::ptr_eq(&self.inode, &other.inode)
                || matches!(
                    (self.inode.metadata(), other.inode.metadata()),
                    (Ok(a), Ok(b)) if a.inode == b.inode && a.dev == b.dev
                ))
    }

    /// Take the mount at the top of what is mounted on this node off it, with
    /// everything mounted inside it, and give it back mounted nowhere.
    /// Nothing is synced: the filesystems are still mounted wherever else
    /// they were (the lazy unmount of a namespace's copy, `pivot_root`).
    pub fn detach_mounted(&self) -> Result<Arc<MountFS>> {
        let inode_id = self.inode.metadata()?.inode;
        let fs = self
            .vfs
            .mountpoints
            .write()
            .remove(&inode_id)
            .ok_or(FsError::InvalidParam)?;
        *fs.self_mountpoint.write() = None;
        Ok(fs)
    }

    /// Mount `fs`, a mount that is mounted nowhere (see
    /// [`detach_mounted`](Self::detach_mounted)), on this node.
    pub fn attach(&self, fs: Arc<MountFS>) -> Result<()> {
        let inode_id = self.inode.metadata()?.inode;
        if fs.is_attached() {
            return Err(FsError::Busy);
        }
        let mut points = self.vfs.mountpoints.write();
        if points.contains_key(&inode_id) {
            return Err(FsError::Busy);
        }
        *fs.self_mountpoint.write() = Some(self.self_ref.upgrade().unwrap());
        points.insert(inode_id, fs);
        Ok(())
    }

    /// Returns whether a child filesystem is mounted at this directory.
    ///
    /// Same rule as [`Self::overlaid_inode`], and for the same reason: a node
    /// whose id cannot be read is a node no mount can be keyed to. It used to
    /// fall back to id `0` and ask the mount table about THAT, which is a
    /// different node's answer -- 0 is an id a filesystem in this tree really
    /// hands out (every value file under `/sys` reports it), so the fallback is
    /// not a harmless placeholder.
    pub fn is_mountpoint(&self) -> bool {
        let inode_id = match self.inode.metadata() {
            Ok(metadata) => metadata.inode,
            Err(_) => return false,
        };
        self.vfs.mountpoints.read().contains_key(&inode_id)
    }

    /// Returns the mounted child filesystem, if any.
    pub fn mounted_inner_fs(&self) -> Option<Arc<dyn FileSystem>> {
        let inode_id = self.inode.metadata().ok()?.inode;
        self.vfs
            .mountpoints
            .read()
            .get(&inode_id)
            .map(|mfs| mfs.inner_fs())
    }

    /// Unmount a filesystem previously mounted at this directory.
    ///
    /// What it, and everything mounted inside it, has written goes to the
    /// device first, as Linux's `umount` syncs the filesystem it takes down. A
    /// filesystem that holds writes back (btrfs) was otherwise dropped with
    /// them. If they cannot be written it stays mounted, so they stay
    /// reachable.
    pub fn umount(&self) -> Result<()> {
        let inode_id = self.inode.metadata()?.inode;
        let fs = self.vfs.mountpoints.read().get(&inode_id).cloned();
        fs.ok_or(FsError::InvalidParam)?.sync()?;
        if self.vfs.mountpoints.write().remove(&inode_id).is_none() {
            return Err(FsError::InvalidParam);
        }
        Ok(())
    }

    /// [`umount`](Self::umount) of a filesystem whose device may be gone:
    /// what it wrote is still offered to the device, and lost if that fails,
    /// as Linux's `umount` always does. Without it a disk that went away
    /// could never be unmounted.
    pub fn force_umount(&self) -> Result<()> {
        let inode_id = self.inode.metadata()?.inode;
        let fs = self.vfs.mountpoints.write().remove(&inode_id);
        let _ = fs.ok_or(FsError::InvalidParam)?.sync();
        Ok(())
    }

    /// The root of the filesystem mounted at this directory, if one is: the
    /// next step up a stack of mounts.
    pub fn mounted_root(&self) -> Option<Arc<MNode>> {
        let inode_id = self.inode.metadata().ok()?.inode;
        let fs = self.vfs.mountpoints.read().get(&inode_id).cloned()?;
        Some(fs.mountpoint_root_inode())
    }

    /// Move the filesystem mounted at this directory onto `target`, and every
    /// filesystem mounted inside it with it: they belong to it, not to the
    /// path it was reached by, as a moved Linux mount takes its children.
    ///
    /// Nothing moves if `target` cannot take it. Mounting the filesystem
    /// afresh at `target` instead would leave what was mounted inside it
    /// behind, and `..` from a mount inside it climbing to where it was.
    pub fn move_mount(&self, target: &MNode) -> Result<()> {
        let target_meta = target.inode.metadata()?;
        if target_meta.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        if target
            .vfs
            .mountpoints
            .read()
            .contains_key(&target_meta.inode)
        {
            return Err(FsError::Busy);
        }
        let inode_id = self.inode.metadata()?.inode;
        let fs = self
            .vfs
            .mountpoints
            .write()
            .remove(&inode_id)
            .ok_or(FsError::InvalidParam)?;
        *fs.self_mountpoint.write() = Some(target.self_ref.upgrade().unwrap());
        target.vfs.mountpoints.write().insert(target_meta.inode, fs);
        Ok(())
    }

    /// The filesystem mounted over this node, or the node itself.
    ///
    /// The `metadata()` here is the one `check_poison` was put in front of, so
    /// it is fallible on purpose -- and on a real disk it is fallible anyway,
    /// because a bad sector answers `DeviceError`. It used to be `unwrap`ed,
    /// which turned a read error into a kernel PANIC in the one file whose
    /// stated job is to return `EIO` instead of dying. `find_name_by_child`
    /// calls this once per directory entry, so `getcwd` on a failing disk was
    /// enough.
    ///
    /// A node whose id cannot be read is a node no mount can be keyed to, so
    /// the answer is the same as for a node with nothing mounted over it.
    fn overlaid_inode(&self) -> Arc<MNode> {
        let inode_id = match self.metadata() {
            Ok(metadata) => metadata.inode,
            Err(_) => return self.self_ref.upgrade().unwrap(),
        };
        if let Some(sub_vfs) = self.vfs.mountpoints.read().get(&inode_id) {
            sub_vfs.mountpoint_root_inode()
        } else {
            self.self_ref.upgrade().unwrap()
        }
    }

    /// Whether this node is the root of the filesystem it belongs to.
    ///
    /// Two more of the same `unwrap`s, and this one is on the `..` path:
    /// `find(root, "..")` asks it before deciding whether to climb out to the
    /// mount point, so `cd ..` in a mounted filesystem whose disk had just
    /// failed panicked the kernel. A node that cannot say which inode it is
    /// cannot be shown to be the root, and answering `false` sends the caller
    /// down `self.inode.find("..")`, which reports the read error properly.
    fn is_mountpoint_root(&self) -> bool {
        // An inode number need not tell inodes apart (a btrfs's subvolumes
        // each have a top directory 256): what the inode says it is does.
        if let (Some(root), Some(here)) = (
            self.inode.fs().root_inode().node_identity(),
            self.inode.node_identity(),
        ) {
            return root == here;
        }
        match (
            self.inode.fs().root_inode().metadata(),
            self.inode.metadata(),
        ) {
            (Ok(root), Ok(here)) => root.inode == here.inode,
            _ => false,
        }
    }

    /// This node, as the `Arc` it lives in.
    pub fn this(&self) -> Option<Arc<MNode>> {
        self.self_ref.upgrade()
    }

    /// Whether this node is the root of the mount it was reached through:
    /// where a walk up the tree leaves this mount for the one it is mounted
    /// on (`dentry == mnt->mnt_root`).
    /// [`Self::is_mount_root`] for a node whose metadata says `ino`: a node
    /// whose number is not the root's is not it, which is all most nodes
    /// need to be asked.
    pub fn is_mount_root_numbered(&self, ino: usize) -> bool {
        let root = match self.vfs.root_ino.get() {
            Some(n) => *n,
            None => match self.vfs.inner.root_inode().metadata() {
                Ok(m) => *self.vfs.root_ino.call_once(|| m.inode),
                Err(_) => return self.is_mount_root(),
            },
        };
        root == ino && self.is_mount_root()
    }

    pub fn is_mount_root(&self) -> bool {
        let root = self.vfs.inner_fs().root_inode();
        match (root.node_identity(), self.inode.node_identity()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// Look up a direct child on the backing inode (no mount-overlay walk).
    pub fn backing_find(&self, name: &str) -> Result<Arc<Self>> {
        Ok(MNode::from_backing(
            self.vfs.clone(),
            self.inode.find(name)?,
        ))
    }

    /// The inode of the filesystem this node is, not what is mounted on it:
    /// what a bind of this directory shows, as Linux roots a bind at the
    /// dentry it was given.
    pub fn backing_inode(&self) -> Arc<dyn INode> {
        self.inode.clone()
    }

    /// The filesystem [`backing_inode`](Self::backing_inode) is in, without
    /// what is mounted inside it: a plain bind does not carry those along.
    pub fn backing_fs(&self) -> Arc<dyn FileSystem> {
        self.vfs.inner_fs()
    }

    /// Wrap a backing-store child inode without traversing mount overlays.
    pub fn from_backing(vfs: Arc<MountFS>, inode: Arc<dyn INode>) -> Arc<Self> {
        MNode {
            poison: MNODE_POISON,
            inode,
            vfs,
            self_ref: Weak::default(),
        }
        .wrap()
    }

    pub fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<Self>> {
        Ok(MNode {
            poison: MNODE_POISON,
            inode: self.inode.create(name, type_, mode)?,
            vfs: self.vfs.clone(),
            self_ref: Weak::default(),
        }
        .wrap())
    }

    pub fn find(&self, root: bool, name: &str) -> Result<Arc<Self>> {
        match name {
            "" | "." => Ok(self.self_ref.upgrade().unwrap()),
            ".." => {
                if root {
                    Ok(self.self_ref.upgrade().unwrap())
                } else if self.is_mountpoint_root() {
                    let mountpoint = self.vfs.self_mountpoint.read().clone();
                    match mountpoint {
                        Some(inode) => inode.find(root, ".."),
                        None => Ok(self.self_ref.upgrade().unwrap()),
                    }
                } else {
                    let parent = self.inode.find(name)?;
                    if !self.vfs.reaches_root(&parent) {
                        return Err(FsError::DirRemoved);
                    }
                    Ok(MNode {
                        poison: MNODE_POISON,
                        inode: parent,
                        vfs: self.vfs.clone(),
                        self_ref: Weak::default(),
                    }
                    .wrap())
                }
            }
            _ => {
                let node = MNode {
                    poison: MNODE_POISON,
                    inode: self.inode.find(name)?,
                    vfs: self.vfs.clone(),
                    self_ref: Weak::default(),
                }
                .wrap();
                // The third copy of the same rule (see `overlaid_inode` and
                // `is_mountpoint`): only a node that can say which inode it is
                // can be shown to have something mounted on it. Reading `0`
                // when the answer is an error asks the mount table about a
                // node that is not this one.
                let inode_id = match node.inode.metadata() {
                    Ok(metadata) => metadata.inode,
                    Err(_) => return Ok(node),
                };
                let sub_vfs = self.vfs.mountpoints.read().get(&inode_id).cloned();
                match sub_vfs {
                    Some(sub_vfs) => Ok(sub_vfs.top_root()),
                    None => Ok(node),
                }
            }
        }
    }

    /// Which mount this node was reached through: two nodes with the same
    /// answer are on the same mount (a bind mount of the same filesystem is
    /// another one). Only compared, never dereferenced.
    pub fn mount_id(&self) -> usize {
        Arc::as_ptr(&self.vfs) as usize
    }

    /// Whether `self` and `other` are one node: the same inode of the same
    /// mounted filesystem. An inode number alone names a node only within its
    /// filesystem, and every filesystem here reports `dev` 0.
    pub fn is_same_node(&self, other: &MNode) -> bool {
        Arc::ptr_eq(&self.vfs, &other.vfs)
            && matches!(
                (self.inode.metadata(), other.inode.metadata()),
                (Ok(a), Ok(b)) if a.inode == b.inode
            )
    }

    pub fn find_name_by_child(&self, child: &Arc<MNode>) -> Result<String> {
        for index in 0.. {
            let name = self.inode.get_entry(index)?;
            match name.as_ref() {
                "." | ".." => {}
                _ => {
                    // `find` already resolves a mount point to the root of what
                    // is mounted on it, so `overlaid_inode` answers the same
                    // node for every entry reachable this way; it is here for
                    // the contract, not for an input that needs it. Its own
                    // tests are what cover it.
                    let queryback = self.find(false, &name)?.overlaid_inode();
                    if Arc::ptr_eq(&queryback.vfs, &child.vfs)
                        && queryback.inode.metadata()?.inode == child.inode.metadata()?.inode
                    {
                        return Ok(name);
                    }
                }
            }
        }
        Err(FsError::EntryNotFound)
    }
}

impl FileSystem for MountFS {
    /// Every filesystem is synced, whichever fails: one whose writes cannot
    /// reach its device (a served mount with no server) does not keep the
    /// others' from theirs. The first failure is the answer.
    fn sync(&self) -> Result<()> {
        let mut done = self.inner.sync();
        for mount_fs in self.mountpoints.read().values() {
            let synced = mount_fs.sync();
            done = done.and(synced);
        }
        done
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        let mountpoint = self.self_mountpoint.read().clone();
        match mountpoint {
            Some(inode) => inode.vfs.root_inode(),
            None => self.mountpoint_root_inode(),
        }
    }

    fn info(&self) -> FsInfo {
        self.inner.info()
    }

    fn updates_atime(&self) -> bool {
        self.inner.updates_atime()
    }

    fn shutdown(&self, flags: u32) -> Result<()> {
        self.inner.shutdown(flags)
    }

    fn is_shut_down(&self) -> bool {
        self.inner.is_shut_down()
    }

    fn make_writable(&self) -> Result<()> {
        self.inner.make_writable()
    }
}

impl INode for MNode {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.check_poison("read_at")?;
        self.inode.read_at(offset, buf)
    }

    /// Forwarded, or the mount's access-time rule would stop here.
    fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize> {
        self.check_poison("read_at")?;
        self.inode.read_at_atime(offset, buf, atime)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.check_poison("write_at")?;
        self.inode.write_at(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus> {
        self.inode.poll()
    }

    fn async_poll<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<PollStatus>> + Send + Sync + 'a>> {
        self.inode.async_poll()
    }

    fn metadata(&self) -> Result<Metadata> {
        self.check_poison("metadata")?;
        self.inode.metadata()
    }

    fn walk_metadata(&self) -> Result<Metadata> {
        self.check_poison("metadata")?;
        self.inode.walk_metadata()
    }

    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        self.inode.set_metadata(metadata)
    }

    fn sync_all(&self) -> Result<()> {
        self.inode.sync_all()
    }

    fn sync_data(&self) -> Result<()> {
        self.inode.sync_data()
    }

    fn write_out(&self) -> Result<()> {
        self.inode.write_out()
    }

    fn write_direct(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.inode.write_direct(offset, buf)
    }

    fn privs_to_kill(&self) -> bool {
        self.inode.privs_to_kill()
    }

    fn resize(&self, len: usize) -> Result<()> {
        self.inode.resize(len)
    }

    fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
        Ok(self.create(name, type_, mode)?)
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        Ok(MNode {
            poison: MNODE_POISON,
            inode: self.inode.create2(name, type_, mode, data)?,
            vfs: self.vfs.clone(),
            self_ref: Weak::default(),
        }
        .wrap())
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        self.inode.link(name, other)
    }

    fn unlink(&self, name: &str) -> Result<()> {
        let inode_id = self.inode.find(name)?.metadata()?.inode;
        if self.vfs.mountpoints.read().contains_key(&inode_id) {
            return Err(FsError::Busy);
        }
        self.inode.unlink(name)
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        self.inode.move_(old_name, target, new_name)
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        self.inode.exchange(name, target, target_name)
    }

    fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>> {
        self.inode.preallocate(offset, len)
    }

    fn grow(&self, len: usize) -> Option<Result<()>> {
        self.inode.grow(len)
    }

    fn birth_time(&self) -> Option<Timespec> {
        self.inode.birth_time()
    }

    fn find_by_ino(&self, ino: usize) -> Option<Result<Arc<dyn INode>>> {
        let found = self.inode.find_by_ino(ino)?;
        Some(found.map(|n| MNode::from_backing(self.vfs.clone(), n) as Arc<dyn INode>))
    }

    fn fs_flags(&self) -> Option<u32> {
        self.inode.fs_flags()
    }

    fn set_fs_flags(&self, flags: u32) -> Option<Result<()>> {
        self.inode.set_fs_flags(flags)
    }

    fn write_at_dense(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.check_poison("write_at")?;
        self.inode.write_at_dense(offset, buf)
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        self.check_poison("find")?;
        Ok(self.find(false, name)?)
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        self.check_poison("get_entry")?;
        self.inode.get_entry(id)
    }

    fn get_entry_with_metadata(&self, id: usize) -> Result<(Metadata, String)> {
        self.inode.get_entry_with_metadata(id)
    }

    fn entries(&self) -> Option<Result<Arc<dyn ListedEntries>>> {
        self.inode.entries()
    }

    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        self.inode.io_control(cmd, data)
    }

    fn mmap(&self, area: MMapArea) -> Result<()> {
        self.inode.mmap(area)
    }

    fn seek_data_hole(&self, data: bool, offset: usize) -> Option<Option<usize>> {
        self.inode.seek_data_hole(data, offset)
    }

    fn device_number(&self) -> Option<usize> {
        self.inode.device_number()
    }

    fn punch_hole(&self, offset: usize, len: usize) -> Option<rcore_fs::vfs::Result<()>> {
        self.inode.punch_hole(offset, len)
    }

    fn may_write_page(&self, offset: usize) -> bool {
        self.inode.may_write_page(offset)
    }

    fn xattr(
        &self,
        call: rcore_fs::vfs::XattrCall<'_>,
    ) -> Option<rcore_fs::vfs::Result<rcore_fs::vfs::XattrOut>> {
        self.inode.xattr(call)
    }

    fn keeps_xattrs(&self) -> bool {
        self.inode.keeps_xattrs()
    }

    /// A magic link leads where it leads from wherever it is mounted:
    /// `/proc/<pid>/fd/N` is reached through the mount of `/proc` by a link
    /// such as `/dev/stdin`.
    fn jump(&self) -> Option<Result<(Arc<dyn INode>, String)>> {
        self.inode.jump()
    }

    fn follow_denied(&self) -> bool {
        self.inode.follow_denied()
    }

    fn mount_token(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.inode.mount_token()
    }

    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        self.inode.seq_text()
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        self.vfs.clone()
    }

    /// What the node really is, not the mount it was reached through.
    fn node_identity(&self) -> Option<(usize, usize)> {
        self.inode.node_identity()
    }

    fn notify_backing(&self) -> Option<Arc<dyn INode>> {
        self.inode.notify_backing()
    }

    fn as_any_ref(&self) -> &dyn Any {
        self.inode.as_any_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use rcore_fs_ramfs::RamFS;

    // ---------------------------------------------------------------- helpers

    /// A `MountFS` over a fresh ramfs, and its root node.
    fn tree() -> (Arc<MountFS>, Arc<MNode>) {
        let fs = MountFS::new(RamFS::new());
        let root = fs.mountpoint_root_inode();
        (fs, root)
    }

    fn dir_at(at: &Arc<MNode>, name: &str) -> Arc<MNode> {
        at.create(name, FileType::Dir, 0o755).unwrap()
    }

    fn file_at(at: &Arc<MNode>, name: &str) -> Arc<MNode> {
        at.create(name, FileType::File, 0o644).unwrap()
    }

    fn ino(n: &Arc<MNode>) -> usize {
        n.metadata().unwrap().inode
    }

    fn as_dyn(n: &Arc<MNode>) -> Arc<dyn INode> {
        n.clone() as Arc<dyn INode>
    }

    #[test]
    fn only_the_root_of_a_mount_is_its_mount_root() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let f = file_at(&root, "f");
        mnt.mount(RamFS::new()).unwrap();
        let inside = root.find(false, "mnt").unwrap();
        let below = dir_at(&inside, "d");
        for (n, want) in [(&root, true), (&inside, true), (&f, false), (&below, false)] {
            assert_eq!(n.is_mount_root(), want);
            assert_eq!(n.is_mount_root_numbered(ino(n)), want);
        }
        // A number that is not the node's own says no, whatever it is.
        assert!(!inside.is_mount_root_numbered(ino(&inside) + 1));
    }

    /// The names a directory lists, without `.` and `..`.
    fn entries(d: &Arc<MNode>) -> Vec<String> {
        let mut v = Vec::new();
        for i in 2.. {
            match d.get_entry(i) {
                Ok(name) => v.push(name),
                Err(_) => break,
            }
        }
        v
    }

    /// Read one word of a live `MNode`, overwrite it, run `f`, and put it back.
    ///
    /// The words are the ones [`MNode::check_poison`] reads: 0 is the canary, 1
    /// and 2 are the halves of the inner inode's fat pointer, 3 is the vfs. The
    /// recorded corruption clobbers word 2 with a tiny value; this is the only
    /// way to reach the guard that exists for it. Restored before the node is
    /// dropped, because dropping an `Arc` through a clobbered vtable is the very
    /// fault being guarded against.
    fn with_word_clobbered<T, F>(node: &Arc<MNode>, word: usize, value: u64, f: F) -> T
    where
        F: FnOnce() -> T,
    {
        let raw = Arc::as_ptr(node) as *mut u64;
        unsafe {
            let saved = core::ptr::read_volatile(raw.add(word));
            core::ptr::write_volatile(raw.add(word), value);
            let got = f();
            core::ptr::write_volatile(raw.add(word), saved);
            got
        }
    }

    /// A filesystem that wraps another one and can be told to fail `metadata()`,
    /// which is what a disk with a bad sector does (`DeviceError`).
    ///
    /// It is the only way to reach the three `unwrap`s this batch removed:
    /// nothing a ramfs does can make `metadata()` fail, so `overlaid_inode` and
    /// `is_mountpoint_root` had no reachable failure to be tested against and
    /// panicked the kernel when a real disk produced one.
    struct FlakyFS {
        inner: Arc<dyn FileSystem>,
        fail: AtomicBool,
        /// `(real id, id to report)`. A filesystem numbers its inodes however it
        /// likes, so two of them collide freely -- a devfs and a ramfs both
        /// start at 1, and every value file under `/sys` reports 0. Without this
        /// knob every id in a test comes from one global counter and no test can
        /// tell an id apart from the node it belongs to.
        renumber: RwLock<Option<(usize, usize)>>,
        /// `(real id, dev to report)`. Two filesystems number their inodes
        /// from one, and what tells their nodes apart is `dev`; a ramfs
        /// reports the same `dev` for all of its, so without this knob no
        /// test can ask what happens when only `dev` differs.
        redevice: RwLock<Option<(usize, usize)>>,
        syncs: AtomicUsize,
        self_ref: RwLock<Weak<FlakyFS>>,
    }

    impl FlakyFS {
        fn new(inner: Arc<dyn FileSystem>) -> Arc<Self> {
            let fs = Arc::new(FlakyFS {
                inner,
                fail: AtomicBool::new(false),
                renumber: RwLock::new(None),
                redevice: RwLock::new(None),
                syncs: AtomicUsize::new(0),
                self_ref: RwLock::new(Weak::default()),
            });
            *fs.self_ref.write() = Arc::downgrade(&fs);
            fs
        }

        fn break_the_disk(&self) {
            self.fail.store(true, Ordering::SeqCst);
        }

        fn report_as(&self, real: usize, reported: usize) {
            *self.renumber.write() = Some((real, reported));
        }

        fn report_dev(&self, real: usize, dev: usize) {
            *self.redevice.write() = Some((real, dev));
        }
    }

    impl FileSystem for FlakyFS {
        fn sync(&self) -> Result<()> {
            self.syncs.fetch_add(1, Ordering::SeqCst);
            self.inner.sync()
        }

        fn root_inode(&self) -> Arc<dyn INode> {
            Flaky::wrap(self.self_ref.read().clone(), self.inner.root_inode())
        }

        fn info(&self) -> FsInfo {
            self.inner.info()
        }
    }

    struct Flaky {
        fs: Weak<FlakyFS>,
        inner: Arc<dyn INode>,
    }

    impl Flaky {
        fn wrap(fs: Weak<FlakyFS>, inner: Arc<dyn INode>) -> Arc<dyn INode> {
            Arc::new(Flaky { fs, inner })
        }

        fn broken(&self) -> bool {
            self.fs
                .upgrade()
                .map(|f| f.fail.load(Ordering::SeqCst))
                .unwrap_or(false)
        }

        fn renumber(&self) -> Option<(usize, usize)> {
            self.fs.upgrade().and_then(|f| *f.renumber.read())
        }

        fn redevice(&self) -> Option<(usize, usize)> {
            self.fs.upgrade().and_then(|f| *f.redevice.read())
        }
    }

    impl INode for Flaky {
        fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
            self.inner.read_at(offset, buf)
        }
        fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
            self.inner.write_at(offset, buf)
        }
        fn poll(&self) -> Result<PollStatus> {
            self.inner.poll()
        }
        fn metadata(&self) -> Result<Metadata> {
            if self.broken() {
                return Err(FsError::DeviceError);
            }
            let mut metadata = self.inner.metadata()?;
            if let Some((real, dev)) = self.redevice() {
                if metadata.inode == real {
                    metadata.dev = dev;
                }
            }
            if let Some((real, reported)) = self.renumber() {
                if metadata.inode == real {
                    metadata.inode = reported;
                }
            }
            Ok(metadata)
        }
        fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
            self.inner.set_metadata(metadata)
        }
        fn sync_all(&self) -> Result<()> {
            self.inner.sync_all()
        }
        fn sync_data(&self) -> Result<()> {
            self.inner.sync_data()
        }
        fn resize(&self, len: usize) -> Result<()> {
            self.inner.resize(len)
        }
        fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
            Ok(Self::wrap(
                self.fs.clone(),
                self.inner.create(name, type_, mode)?,
            ))
        }
        fn create2(
            &self,
            name: &str,
            type_: FileType,
            mode: u32,
            data: usize,
        ) -> Result<Arc<dyn INode>> {
            Ok(Self::wrap(
                self.fs.clone(),
                self.inner.create2(name, type_, mode, data)?,
            ))
        }
        fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
            self.inner.link(name, other)
        }
        fn unlink(&self, name: &str) -> Result<()> {
            self.inner.unlink(name)
        }
        fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
            self.inner.move_(old_name, target, new_name)
        }
        fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
            Ok(Self::wrap(self.fs.clone(), self.inner.find(name)?))
        }
        fn get_entry(&self, id: usize) -> Result<String> {
            self.inner.get_entry(id)
        }
        fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
            self.inner.io_control(cmd, data)
        }
        fn mmap(&self, area: MMapArea) -> Result<()> {
            self.inner.mmap(area)
        }
        fn fs(&self) -> Arc<dyn FileSystem> {
            self.fs.upgrade().unwrap()
        }
        fn as_any_ref(&self) -> &dyn Any {
            self
        }
    }

    // ------------------------------------------------- namespaces (copy_tree)

    /// A filesystem whose root is one file: what a bind of a file mounts.
    struct OneFile(Arc<dyn INode>, Arc<dyn FileSystem>);
    impl FileSystem for OneFile {
        fn sync(&self) -> Result<()> {
            Ok(())
        }
        fn root_inode(&self) -> Arc<dyn INode> {
            self.0.clone()
        }
        fn info(&self) -> FsInfo {
            self.1.info()
        }
    }

    #[test]
    fn a_file_takes_a_bind_of_a_file_and_a_directory_does_not_take_one() {
        let (_top, root) = tree();
        let null = file_at(&root, "null");
        null.write_at(0, b"device").unwrap();
        let target = file_at(&root, "target");
        let one: Arc<dyn FileSystem> = Arc::new(OneFile(null.backing_inode(), null.backing_fs()));
        target.mount(one.clone()).unwrap();
        let seen = root.find(false, "target").unwrap();
        let mut buf = [0u8; 6];
        assert_eq!(seen.read_at(0, &mut buf).unwrap(), 6);
        assert_eq!(&buf, b"device");
        let d = dir_at(&root, "d");
        assert_eq!(d.mount(one).err(), Some(FsError::NotDir));
    }

    #[test]
    fn a_copied_tree_has_the_same_mounts_and_its_own_mounts_after() {
        let (top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let guest = RamFS::new();
        file_at(&guest_root(&mnt, guest.clone()), "inside");
        let (copy, map) = top.copy_tree();
        let croot = copy.mountpoint_root_inode();
        // The same mount is there in the copy.
        let over = croot.find(false, "mnt").unwrap();
        assert!(over.find(false, "inside").is_ok());
        // A mount in the copy is not one in the original.
        let cdir = croot.find(false, "mnt").unwrap();
        let sub = dir_at(&cdir, "sub");
        sub.mount(RamFS::new()).unwrap();
        let orig_sub = root.find(false, "mnt").unwrap().find(false, "sub").unwrap();
        assert!(!orig_sub.is_mountpoint(), "the copy's mount leaked");
        // An unmount in the copy leaves the original's.
        let cmnt = croot.backing_find("mnt").unwrap();
        cmnt.detach_mounted().unwrap();
        assert!(root
            .find(false, "mnt")
            .unwrap()
            .find(false, "inside")
            .is_ok());
        assert!(croot
            .find(false, "mnt")
            .unwrap()
            .find(false, "inside")
            .is_err());
        // A node translates to its copy, by mount.
        let t = map.translate(&root).unwrap();
        assert!(Arc::ptr_eq(&t.vfs(), &copy));
        assert_eq!(ino(&t), ino(&root));
    }

    fn guest_root(at: &Arc<MNode>, fs: Arc<RamFS>) -> Arc<MNode> {
        at.mount(fs).unwrap().mountpoint_root_inode()
    }

    #[test]
    fn a_detached_mount_attaches_elsewhere_with_what_is_inside_it() {
        let (_top, root) = tree();
        let a = dir_at(&root, "a");
        let b = dir_at(&root, "b");
        let groot = guest_root(&a, RamFS::new());
        let inner = dir_at(&groot, "inner");
        file_at(&guest_root(&inner, RamFS::new()), "deep");
        let fs = a.detach_mounted().unwrap();
        assert!(!fs.is_attached());
        b.attach(fs.clone()).unwrap();
        assert_eq!(b.attach(fs).err(), Some(FsError::Busy));
        let deep = root
            .find(false, "b")
            .unwrap()
            .find(false, "inner")
            .unwrap()
            .find(false, "deep");
        assert!(deep.is_ok());
        assert!(root.find(false, "a").unwrap().find(false, "inner").is_err());
    }

    // ------------------------------------------------------------- mounting

    #[test]
    fn a_mounted_directory_resolves_to_the_root_of_what_is_mounted_there() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let guest = RamFS::new();
        let guest_root_ino = guest.root_inode().metadata().unwrap().inode;
        mnt.mount(guest).unwrap();
        let over = root.find(false, "mnt").unwrap();
        assert_eq!(
            ino(&over),
            guest_root_ino,
            "walking to a mount point must arrive in the guest, not on the \
             directory it covers"
        );
        assert_ne!(ino(&over), ino(&mnt));
    }

    #[test]
    fn mounting_over_a_file_is_refused() {
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        assert_eq!(f.mount(RamFS::new()).err(), Some(FsError::NotDir));
    }

    #[test]
    fn mounting_twice_over_one_directory_is_refused() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        assert_eq!(mnt.mount(RamFS::new()).err(), Some(FsError::Busy));
    }

    #[test]
    fn what_a_mountpoint_covers_is_hidden_and_comes_back_when_it_is_unmounted() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        file_at(&mnt, "underneath");
        mnt.mount(RamFS::new()).unwrap();
        let over = root.find(false, "mnt").unwrap();
        assert_eq!(
            over.find(false, "underneath").err(),
            Some(FsError::EntryNotFound)
        );
        mnt.umount().unwrap();
        let back = root.find(false, "mnt").unwrap();
        assert!(back.find(false, "underneath").is_ok());
    }

    #[test]
    fn is_mountpoint_is_true_only_where_something_is_mounted() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let plain = dir_at(&root, "plain");
        assert!(!mnt.is_mountpoint());
        mnt.mount(RamFS::new()).unwrap();
        assert!(mnt.is_mountpoint());
        assert!(!plain.is_mountpoint());
        assert!(!root.is_mountpoint());
        mnt.umount().unwrap();
        assert!(!mnt.is_mountpoint());
    }

    #[test]
    fn mounted_inner_fs_names_the_filesystem_that_was_mounted_and_nothing_else() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        assert!(mnt.mounted_inner_fs().is_none());
        let guest: Arc<dyn FileSystem> = RamFS::new();
        mnt.mount(guest.clone()).unwrap();
        let named = mnt.mounted_inner_fs().unwrap();
        assert!(Arc::ptr_eq(&named, &guest));
        assert!(dir_at(&root, "plain").mounted_inner_fs().is_none());
    }

    #[test]
    fn umounting_a_directory_with_nothing_mounted_is_refused() {
        let (_top, root) = tree();
        let plain = dir_at(&root, "plain");
        assert_eq!(plain.umount().err(), Some(FsError::InvalidParam));
        assert_eq!(root.umount().err(), Some(FsError::InvalidParam));
    }

    #[test]
    fn unlinking_a_directory_something_is_mounted_on_is_refused() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        assert_eq!(root.unlink("mnt").err(), Some(FsError::Busy));
        mnt.umount().unwrap();
        root.unlink("mnt").unwrap();
    }

    #[test]
    fn a_mount_inside_a_mount_is_reached_through_both() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        let guest_root = root.find(false, "mnt").unwrap();
        let inner_mnt = dir_at(&guest_root, "deep");
        let innermost = RamFS::new();
        let innermost_ino = innermost.root_inode().metadata().unwrap().inode;
        inner_mnt.mount(innermost).unwrap();
        let reached = root
            .find(false, "mnt")
            .unwrap()
            .find(false, "deep")
            .unwrap();
        assert_eq!(ino(&reached), innermost_ino);
        // A file made in the innermost filesystem is visible along the whole
        // path and nowhere else.
        file_at(&reached, "leaf");
        assert!(root
            .find(false, "mnt")
            .unwrap()
            .find(false, "deep")
            .unwrap()
            .find(false, "leaf")
            .is_ok());
        assert_eq!(entries(&inner_mnt), Vec::<String>::new());
    }

    #[test]
    fn sync_reaches_the_filesystems_mounted_inside() {
        let (top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let guest = FlakyFS::new(RamFS::new());
        mnt.mount(guest.clone()).unwrap();
        top.sync().unwrap();
        assert_eq!(
            guest.syncs.load(Ordering::SeqCst),
            1,
            "a `sync(2)` that stops at the top of the tree leaves every mounted \
             filesystem unflushed"
        );
    }

    #[test]
    fn an_umount_writes_out_what_it_takes_down_first() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let outer = FlakyFS::new(RamFS::new());
        mnt.mount(outer.clone()).unwrap();
        let inside = dir_at(&root.find(false, "mnt").unwrap(), "in");
        let inner = FlakyFS::new(RamFS::new());
        inside.mount(inner.clone()).unwrap();
        mnt.umount().unwrap();
        assert_eq!(outer.syncs.load(Ordering::SeqCst), 1);
        assert_eq!(
            inner.syncs.load(Ordering::SeqCst),
            1,
            "what was mounted inside it went unflushed"
        );
    }

    /// A filesystem whose device is gone by the time it is synced.
    struct Unsyncable(Arc<dyn FileSystem>);

    impl FileSystem for Unsyncable {
        fn sync(&self) -> Result<()> {
            Err(FsError::DeviceError)
        }
        fn root_inode(&self) -> Arc<dyn INode> {
            self.0.root_inode()
        }
        fn info(&self) -> FsInfo {
            self.0.info()
        }
    }

    #[test]
    fn a_filesystem_that_cannot_be_written_out_stays_mounted() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(Arc::new(Unsyncable(fs_with("data")))).unwrap();
        assert_eq!(mnt.umount(), Err(FsError::DeviceError));
        assert!(mnt.is_mountpoint());
        assert!(root.find(false, "mnt").unwrap().find(false, "data").is_ok());
    }

    #[test]
    fn a_filesystem_that_cannot_be_written_out_does_not_keep_the_others_from_it() {
        let (top, root) = tree();
        dir_at(&root, "gone")
            .mount(Arc::new(Unsyncable(fs_with("data"))))
            .unwrap();
        let mnt = dir_at(&root, "mnt");
        let guest = FlakyFS::new(RamFS::new());
        mnt.mount(guest.clone()).unwrap();
        assert_eq!(top.sync(), Err(FsError::DeviceError));
        assert_eq!(guest.syncs.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_forced_umount_takes_it_down_all_the_same() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(Arc::new(Unsyncable(fs_with("data")))).unwrap();
        mnt.force_umount().unwrap();
        assert!(!mnt.is_mountpoint());
        assert!(root
            .find(false, "mnt")
            .unwrap()
            .find(false, "data")
            .is_err());
        assert_eq!(mnt.force_umount(), Err(FsError::InvalidParam));
        // A filesystem that can be written out still is.
        let guest = FlakyFS::new(RamFS::new());
        mnt.mount(guest.clone()).unwrap();
        mnt.force_umount().unwrap();
        assert_eq!(guest.syncs.load(Ordering::SeqCst), 1);
    }

    // -------------------------------------------------------------- the dots

    #[test]
    fn the_empty_name_and_dot_are_the_node_itself() {
        let (_top, root) = tree();
        let d = dir_at(&root, "d");
        assert!(Arc::ptr_eq(&d.find(false, "").unwrap(), &d));
        assert!(Arc::ptr_eq(&d.find(false, ".").unwrap(), &d));
    }

    #[test]
    fn dotdot_at_the_top_of_the_tree_is_the_top_of_the_tree() {
        let (_top, root) = tree();
        // The `root` flag is how the process's own root is pinned: `..` from it
        // must not escape, whatever the filesystem underneath says.
        let d = dir_at(&root, "d");
        assert!(Arc::ptr_eq(&d.find(true, "..").unwrap(), &d));
        assert!(Arc::ptr_eq(&root.find(true, "..").unwrap(), &root));
    }

    #[test]
    fn dotdot_inside_one_filesystem_stays_inside_it() {
        let (_top, root) = tree();
        let a = dir_at(&root, "a");
        let b = dir_at(&a, "b");
        assert_eq!(ino(&b.find(false, "..").unwrap()), ino(&a));
        assert_eq!(ino(&a.find(false, "..").unwrap()), ino(&root));
    }

    #[test]
    fn dotdot_at_a_mount_root_climbs_out_to_the_directory_it_was_mounted_on() {
        let (_top, root) = tree();
        let outer = dir_at(&root, "outer");
        let mnt = dir_at(&outer, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        let guest_root = root
            .find(false, "outer")
            .unwrap()
            .find(false, "mnt")
            .unwrap();
        // `cd /outer/mnt; cd ..` has to land in /outer, which is in the OTHER
        // filesystem: the guest's own `..` would answer its own root.
        let up = guest_root.find(false, "..").unwrap();
        assert_eq!(ino(&up), ino(&outer));
    }

    #[test]
    fn dotdot_at_the_root_of_a_mountfs_that_is_mounted_nowhere_is_itself() {
        let (_top, root) = tree();
        let up = root.find(false, "..").unwrap();
        assert!(
            Arc::ptr_eq(&up, &root),
            "the top of the tree is mounted on nothing, so there is nowhere to \
             climb to"
        );
    }

    // ------------------------------------------------------ naming a child

    #[test]
    fn find_name_by_child_names_the_child_the_way_its_parent_does() {
        let (_top, root) = tree();
        let d = dir_at(&root, "some-name");
        file_at(&root, "another");
        assert_eq!(root.find_name_by_child(&d).unwrap(), "some-name");
    }

    #[test]
    fn find_name_by_child_names_a_mounted_directory_by_the_name_it_covers() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        let guest_root = root.find(false, "mnt").unwrap();
        // This is what `overlaid_inode` is for: walking the parent's entries
        // gives the DIRECTORY, and the child being named is the mounted root.
        // `getcwd` inside /mnt is this call.
        assert_eq!(root.find_name_by_child(&guest_root).unwrap(), "mnt");
    }

    #[test]
    fn find_name_by_child_of_something_that_is_not_a_child_is_not_found() {
        let (_top, root) = tree();
        let a = dir_at(&root, "a");
        let stranger = dir_at(&a, "stranger");
        assert_eq!(
            root.find_name_by_child(&stranger).err(),
            Some(FsError::EntryNotFound)
        );
    }

    // ------------------------------------------------- through to the inside

    #[test]
    fn backing_find_goes_under_the_mount_and_find_goes_over_it() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let hidden = file_at(&mnt, "underneath");
        mnt.mount(RamFS::new()).unwrap();
        let under = root.backing_find("mnt").unwrap();
        assert_eq!(ino(&under), ino(&mnt));
        assert_eq!(
            ino(&under.backing_find("underneath").unwrap()),
            ino(&hidden)
        );
        assert_ne!(ino(&root.find(false, "mnt").unwrap()), ino(&mnt));
    }

    #[test]
    fn the_filesystem_of_a_node_is_the_mount_wrapper_and_not_what_is_under_it() {
        let (top, root) = tree();
        let d = dir_at(&root, "d");
        let as_inode = as_dyn(&d);
        let named = as_inode.fs();
        assert!(Arc::ptr_eq(&named, &(top.clone() as Arc<dyn FileSystem>)));
    }

    #[test]
    fn a_node_created_through_the_wrapper_is_wrapped_too() {
        let (top, root) = tree();
        let made = as_dyn(&root).create("made", FileType::File, 0o644).unwrap();
        assert!(
            made.downcast_ref::<MNode>().is_none(),
            "downcast reaches the inner inode"
        );
        assert!(Arc::ptr_eq(&made.fs(), &(top as Arc<dyn FileSystem>)));
    }

    #[test]
    fn create2_through_the_wrapper_keeps_the_device_number() {
        let (top, root) = tree();
        let node = as_dyn(&root)
            .create2("tty", FileType::CharDevice, 0o666, make_rdev(5, 0))
            .unwrap();
        assert_eq!(node.metadata().unwrap().rdev, make_rdev(5, 0));
        assert!(Arc::ptr_eq(&node.fs(), &(top as Arc<dyn FileSystem>)));
    }

    #[test]
    fn reads_writes_and_truncates_go_straight_through() {
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        assert_eq!(f.write_at(0, b"contents").unwrap(), 8);
        let mut buf = [0u8; 8];
        assert_eq!(f.read_at(0, &mut buf).unwrap(), 8);
        assert_eq!(&buf, b"contents");
        f.resize(3).unwrap();
        assert_eq!(f.metadata().unwrap().size, 3);
        assert!(f.poll().unwrap().read);
        assert!(f.sync_all().is_ok() && f.sync_data().is_ok());
    }

    #[test]
    fn a_chmod_through_the_wrapper_reaches_the_inode() {
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        let mut want = f.metadata().unwrap();
        want.mode = 0o600;
        f.set_metadata(&want).unwrap();
        assert_eq!(f.metadata().unwrap().mode, 0o600);
    }

    #[test]
    fn a_directory_lists_what_the_filesystem_under_it_lists() {
        let (_top, root) = tree();
        file_at(&root, "beta");
        dir_at(&root, "alpha");
        assert_eq!(root.get_entry(0).unwrap(), ".");
        assert_eq!(root.get_entry(1).unwrap(), "..");
        assert_eq!(
            entries(&root),
            alloc::vec![String::from("alpha"), String::from("beta")]
        );
        let (md, name) = root.get_entry_with_metadata(2).unwrap();
        assert_eq!(name, "alpha");
        assert_eq!(md.type_, FileType::Dir);
    }

    #[test]
    fn a_link_and_a_rename_go_through_to_the_filesystem_underneath() {
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        as_dyn(&root).link("g", &as_dyn(&f)).unwrap();
        assert_eq!(ino(&root.find(false, "g").unwrap()), ino(&f));
        as_dyn(&root).move_("g", &as_dyn(&root), "h").unwrap();
        assert_eq!(root.find(false, "g").err(), Some(FsError::EntryNotFound));
        assert_eq!(ino(&root.find(false, "h").unwrap()), ino(&f));
    }

    #[test]
    fn a_mountfs_reports_the_quota_of_what_is_mounted_in_it_and_names_it() {
        let inner: Arc<dyn FileSystem> = RamFS::new();
        let want = inner.info().bsize;
        let top = MountFS::new(inner.clone());
        assert_eq!(top.info().bsize, want);
        // `inner_fs` is what is mounted HERE, not what is mounted inside it:
        // `statfs` on a path has to name the filesystem the path is on.
        assert!(Arc::ptr_eq(&top.inner_fs(), &inner));
        let root = top.mountpoint_root_inode();
        let mnt = dir_at(&root, "mnt");
        let guest: Arc<dyn FileSystem> = RamFS::new();
        let guest_mountfs = mnt.mount(guest.clone()).unwrap();
        assert!(Arc::ptr_eq(&top.inner_fs(), &inner));
        assert!(Arc::ptr_eq(&guest_mountfs.inner_fs(), &guest));
    }

    #[test]
    fn the_root_inode_of_a_mounted_filesystem_is_the_top_of_the_whole_tree() {
        let (top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let guest_mountfs = mnt.mount(RamFS::new()).unwrap();
        // Not the guest's own root: a `MountFS` that was mounted somewhere
        // answers `root_inode` by climbing to the top, which is what makes an
        // absolute path resolve the same from anywhere in the tree.
        let from_guest = guest_mountfs.root_inode();
        let from_top = top.root_inode();
        assert_eq!(
            from_guest.metadata().unwrap().inode,
            from_top.metadata().unwrap().inode
        );
        assert_eq!(from_guest.metadata().unwrap().inode, ino(&root));
    }

    // ------------------------------------- a disk that cannot read its inodes

    #[test]
    fn a_node_whose_id_cannot_be_read_is_its_own_overlay() {
        let guest = FlakyFS::new(RamFS::new());
        let top = MountFS::new(guest.clone());
        let root = top.mountpoint_root_inode();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        assert!(
            !Arc::ptr_eq(&mnt.overlaid_inode(), &mnt),
            "while the disk answers, the overlay is the mounted root"
        );
        guest.break_the_disk();
        assert!(
            Arc::ptr_eq(&mnt.overlaid_inode(), &mnt),
            "a node whose id cannot be read is a node no mount can be keyed to, \
             so the answer is the node itself -- it used to be an `unwrap` and a \
             kernel panic"
        );
    }

    #[test]
    fn getcwd_over_a_disk_that_cannot_read_its_inodes_answers_an_error() {
        let guest = FlakyFS::new(RamFS::new());
        let top = MountFS::new(guest.clone());
        let root = top.mountpoint_root_inode();
        let d = dir_at(&root, "d");
        assert_eq!(root.find_name_by_child(&d).unwrap(), "d");
        guest.break_the_disk();
        // `find_name_by_child` calls `overlaid_inode` once per directory entry,
        // so `getcwd` on a failing disk was enough to panic the kernel.
        assert_eq!(
            root.find_name_by_child(&d).err(),
            Some(FsError::DeviceError),
            "the one file whose stated job is to answer EIO instead of dying"
        );
    }

    #[test]
    fn climbing_out_of_a_mounted_filesystem_that_cannot_read_its_inodes_answers() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let guest = FlakyFS::new(RamFS::new());
        mnt.mount(guest.clone()).unwrap();
        let guest_root = root.find(false, "mnt").unwrap();
        // The parent of the MOUNT POINT, not the mount point: `/mnt` and the
        // guest's root are one path component, so `/mnt/..` is `/`.
        assert_eq!(ino(&guest_root.find(false, "..").unwrap()), ino(&root));
        guest.break_the_disk();
        // `find(.., "..")` asks `is_mountpoint_root` before deciding whether to
        // climb out, and that asked the disk twice through an `unwrap`: `cd ..`
        // in a mounted filesystem whose disk had just failed took the machine
        // down. A node that cannot say which inode it is cannot be shown to be
        // the root, so the walk goes to the guest's own `..` instead, which
        // reports whatever the disk says.
        assert!(guest_root.find(false, "..").is_ok());
        assert!(!guest_root.is_mountpoint());
    }

    #[test]
    fn dotdot_in_a_subdirectory_of_a_filesystem_whose_disk_failed_stays_inside_it() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let guest = FlakyFS::new(RamFS::new());
        let guest_mountfs = mnt.mount(guest.clone()).unwrap();
        let guest_root = root.find(false, "mnt").unwrap();
        let sub = dir_at(&guest_root, "sub");
        assert_eq!(ino(&sub.find(false, "..").unwrap()), ino(&guest_root));
        guest.break_the_disk();
        // `sub` is not the root of anything, and a node that cannot say which
        // inode it is must not be TAKEN for one either: calling it a mount root
        // sends `..` out of the filesystem, so `cd /mnt/sub; cd ..` would land
        // in `/` instead of `/mnt`.
        //
        // Which filesystem the answer is in is the thing to look at, not its
        // inode number: the number is exactly what this disk can no longer say.
        let up = sub.find(false, "..").unwrap();
        assert!(
            Arc::ptr_eq(&up.vfs, &guest_mountfs),
            "`..` climbed out of the mounted filesystem"
        );
    }

    #[test]
    fn a_mount_hung_on_inode_zero_does_not_swallow_the_nodes_that_cannot_be_read() {
        let host = FlakyFS::new(RamFS::new());
        let top = MountFS::new(host.clone());
        let root = top.mountpoint_root_inode();
        let mnt = dir_at(&root, "mnt");
        let elsewhere = dir_at(&root, "elsewhere");
        // 0 is an id a filesystem in this tree really hands out, so it is a key
        // a mount really can be hung on.
        host.report_as(ino(&mnt), 0);
        assert_eq!(ino(&mnt), 0);
        mnt.mount(RamFS::new()).unwrap();
        host.break_the_disk();
        assert!(
            Arc::ptr_eq(&elsewhere.overlaid_inode(), &elsewhere),
            "a node whose id cannot be read was overlaid with whatever is \
             mounted at 0, which is a different node's answer"
        );
        assert!(!elsewhere.is_mountpoint());
        assert!(elsewhere.mounted_inner_fs().is_none());
        // And the same rule on the path every lookup takes.
        let found = root.find(false, "elsewhere").unwrap();
        assert!(Arc::ptr_eq(&found.vfs, &top));
    }

    #[test]
    fn is_same_node_is_the_same_inode_however_it_was_reached() {
        let (_top, root) = tree();
        let a = dir_at(&root, "a");
        let b = dir_at(&a, "b");
        let again = root.find(false, "a").unwrap().find(false, "b").unwrap();
        assert!(!Arc::ptr_eq(&again, &b), "two lookups, two nodes");
        assert!(again.is_same_node(&b));
        assert!(b.find(false, "..").unwrap().is_same_node(&a));
        assert!(!a.is_same_node(&b));
    }

    #[test]
    fn is_same_node_tells_apart_two_filesystems_with_the_same_numbers() {
        let (_a, root_a) = tree();
        let x = dir_at(&root_a, "x");
        let other = FlakyFS::new(RamFS::new());
        let top_b = MountFS::new(other.clone());
        let root_b = top_b.mountpoint_root_inode();
        let impostor = dir_at(&root_b, "impostor");
        other.report_as(ino(&impostor), ino(&x));
        assert_eq!(ino(&impostor), ino(&x));
        assert!(!impostor.is_same_node(&x));
        // Nor is a mount point the root of what is mounted on it.
        let mnt = dir_at(&root_a, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        let guest_root = root_a.find(false, "mnt").unwrap();
        assert!(!guest_root.is_same_node(&mnt));
    }

    #[test]
    fn find_name_by_child_will_not_name_a_node_of_another_filesystem() {
        let (_a, root_a) = tree();
        let x = dir_at(&root_a, "x");
        // A node of a different tree that reports the same inode number. Two
        // filesystems number independently, so an id alone does not identify a
        // node -- only an id together with the filesystem it came from.
        let other = FlakyFS::new(RamFS::new());
        let top_b = MountFS::new(other.clone());
        let root_b = top_b.mountpoint_root_inode();
        let impostor = dir_at(&root_b, "impostor");
        other.report_as(ino(&impostor), ino(&x));
        assert_eq!(ino(&impostor), ino(&x));
        assert_eq!(root_a.find_name_by_child(&x).unwrap(), "x");
        assert_eq!(
            root_a.find_name_by_child(&impostor).err(),
            Some(FsError::EntryNotFound),
            "`getcwd` would have answered a name from a filesystem this node is \
             not in"
        );
    }

    #[test]
    fn a_mountpoint_whose_id_cannot_be_read_is_not_reported_as_one() {
        let guest = FlakyFS::new(RamFS::new());
        let top = MountFS::new(guest.clone());
        let root = top.mountpoint_root_inode();
        let mnt = dir_at(&root, "mnt");
        mnt.mount(RamFS::new()).unwrap();
        assert!(mnt.is_mountpoint());
        assert!(mnt.mounted_inner_fs().is_some());
        guest.break_the_disk();
        assert!(!mnt.is_mountpoint());
        assert!(mnt.mounted_inner_fs().is_none());
    }

    // ----------------------------------------------------- the canary itself

    #[test]
    fn a_live_node_at_a_low_address_is_not_mistaken_for_garbage() {
        // Under libos the kernel is an ordinary Linux process and every pointer
        // is a low userspace address. A guard that measured them against a fixed
        // higher-half floor called all of them garbage, so EVERY MountFS
        // operation returned `DeviceError`: the dynamic loader could not resolve
        // `PT_INTERP` and all 302 cases of `Linux Libc Test Libos` failed at
        // spawn, each logging the canary intact -- which is what a false
        // positive looks like.
        let (_top, root) = tree();
        dir_at(&root, "d");
        assert!(
            (Arc::as_ptr(&root) as u64) < 0xffff_8000_0000_0000,
            "this test only means anything below the higher half"
        );
        assert!(root.metadata().is_ok());
        assert!(as_dyn(&root).find("d").is_ok());
        assert!(root.get_entry(0).is_ok());
        assert!(
            root.read_at(0, &mut [0u8; 1]).is_err(),
            "a directory, but not EIO"
        );
        assert_eq!(root.read_at(0, &mut [0u8; 1]).err(), Some(FsError::IsDir));
    }

    #[test]
    fn a_node_whose_canary_was_clobbered_answers_an_io_error() {
        let (_top, root) = tree();
        dir_at(&root, "d");
        let got = with_word_clobbered(&root, 0, 0, || {
            (
                root.metadata().err(),
                as_dyn(&root).find("d").err(),
                root.get_entry(0).err(),
            )
        });
        assert_eq!(got.0, Some(FsError::DeviceError));
        assert_eq!(got.1, Some(FsError::DeviceError));
        assert_eq!(got.2, Some(FsError::DeviceError));
    }

    /// A file of a mounted file system that is written out when it is read
    /// is one still through its mount: `/proc/self/stat` walked to from `/`
    /// by a relative path is reached through the mount of `/proc`.
    #[test]
    fn a_seq_file_is_one_through_its_mount() {
        struct SeqFile;
        impl INode for SeqFile {
            fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
                Ok(0)
            }
            fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
                Err(FsError::NotSupported)
            }
            fn poll(&self) -> Result<PollStatus> {
                Ok(PollStatus::default())
            }
            fn as_any_ref(&self) -> &dyn Any {
                self
            }
            fn seq_text(&self) -> Option<Result<Vec<u8>>> {
                Some(Ok(b"text".to_vec()))
            }
        }
        struct SeqFs;
        impl FileSystem for SeqFs {
            fn sync(&self) -> Result<()> {
                Ok(())
            }
            fn root_inode(&self) -> Arc<dyn INode> {
                Arc::new(SeqFile)
            }
            fn info(&self) -> FsInfo {
                RamFS::new().info()
            }
        }
        let seq = MountFS::new(Arc::new(SeqFs)).mountpoint_root_inode();
        assert_eq!(seq.seq_text().unwrap().unwrap(), b"text");
        let (_top, root) = tree();
        assert!(file_at(&root, "f").seq_text().is_none());
    }

    #[test]
    fn a_node_whose_inner_pointer_was_clobbered_answers_an_io_error() {
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        f.write_at(0, b"body").unwrap();
        // Word 2 is the inner inode's vtable half, and `0x87` is the value the
        // recorded corruption left there: calling through it faulted at `0x97`
        // and, with the corruption already on the stack, triple-faulted.
        let got = with_word_clobbered(&f, 2, 0x87, || {
            (
                f.metadata().err(),
                f.read_at(0, &mut [0u8; 4]).err(),
                f.write_at(0, b"x").err(),
            )
        });
        assert_eq!(got.0, Some(FsError::DeviceError));
        assert_eq!(got.1, Some(FsError::DeviceError));
        assert_eq!(got.2, Some(FsError::DeviceError));
        // Put back, the node works again: the guard refuses the operation, it
        // does not wreck the node.
        assert_eq!(f.read_at(0, &mut [0u8; 4]).unwrap(), 4);
    }

    #[test]
    fn a_node_whose_inner_data_pointer_was_clobbered_answers_an_io_error() {
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        let got = with_word_clobbered(&f, 1, 0x1, || f.metadata().err());
        assert_eq!(got, Some(FsError::DeviceError));
    }

    #[test]
    fn the_unguarded_methods_are_the_ones_that_touch_no_vtable_of_their_own() {
        // `poll`, `set_metadata`, `resize` and the rest carry no canary check on
        // purpose -- the guard is on the five hottest paths, which is where the
        // recorded fault landed. Pinned so that removing a check from one of the
        // five is a test failure and not a silent regression.
        let (_top, root) = tree();
        let f = file_at(&root, "f");
        for word in [0usize, 2].iter() {
            let value = if *word == 0 { 0 } else { 0x87 };
            let got = with_word_clobbered(&f, *word, value, || {
                (
                    f.metadata().err(),
                    f.read_at(0, &mut [0u8; 1]).err(),
                    f.write_at(0, b"x").err(),
                )
            });
            assert_eq!(got.0, Some(FsError::DeviceError));
            assert_eq!(got.1, Some(FsError::DeviceError));
            assert_eq!(got.2, Some(FsError::DeviceError));
        }
        let got = with_word_clobbered(&root, 0, 0, || {
            (as_dyn(&root).find("f").err(), root.get_entry(0).err())
        });
        assert_eq!(got.0, Some(FsError::DeviceError));
        assert_eq!(got.1, Some(FsError::DeviceError));
    }

    // ------------------------------------------------- stacks and moves

    /// A ramfs holding one empty file called `name`.
    fn fs_with(name: &str) -> Arc<dyn FileSystem> {
        let fs = RamFS::new();
        fs.root_inode().create(name, FileType::File, 0o644).unwrap();
        fs
    }

    #[test]
    fn a_second_mount_on_a_directory_is_the_one_its_path_shows() {
        let (_top, root) = tree();
        let d = dir_at(&root, "d");
        d.mount(fs_with("first")).unwrap();
        // Through the path, as `mount` reaches its target: onto the first one.
        let first = root.find(false, "d").unwrap();
        first.mount(fs_with("second")).unwrap();
        let shown = root.find(false, "d").unwrap();
        assert!(
            shown.find(false, "second").is_ok(),
            "the top mount is hidden"
        );
        assert!(shown.find(false, "first").is_err());
        assert_eq!(
            entries(&root.find(false, "d").unwrap()),
            ["second"],
            "a listing is the top one's"
        );
        // Taking the top one down uncovers the first.
        first.umount().unwrap();
        let shown = root.find(false, "d").unwrap();
        assert!(shown.find(false, "first").is_ok());
        assert!(shown.find(false, "second").is_err());
    }

    #[test]
    fn up_a_stack_is_one_step_at_a_time() {
        let (_top, root) = tree();
        let d = dir_at(&root, "d");
        assert!(d.mounted_root().is_none());
        d.mount(fs_with("first")).unwrap();
        let first = d.mounted_root().unwrap();
        assert!(first.find(false, "first").is_ok());
        assert!(first.mounted_root().is_none());
        first.mount(fs_with("second")).unwrap();
        let second = first.mounted_root().unwrap();
        assert!(second.find(false, "second").is_ok());
        assert!(
            d.mounted_root().unwrap().find(false, "first").is_ok(),
            "the directory's own mount is still the first"
        );
    }

    #[test]
    fn a_moved_mount_takes_what_is_mounted_inside_it() {
        let (_top, root) = tree();
        let from = dir_at(&root, "from");
        // Somewhere `..` from where it was does not also lead.
        let elsewhere = dir_at(&root, "elsewhere");
        let onto = dir_at(&elsewhere, "onto");
        from.mount(RamFS::new()).unwrap();
        let sub = dir_at(&root.find(false, "from").unwrap(), "sub");
        sub.mount(fs_with("x")).unwrap();

        from.move_mount(&onto).unwrap();
        assert!(!from.is_mountpoint());
        assert!(root
            .find(false, "from")
            .unwrap()
            .find(false, "sub")
            .is_err());
        let moved = elsewhere.find(false, "onto").unwrap();
        let inside = moved.find(false, "sub").unwrap();
        assert!(
            inside.find(false, "x").is_ok(),
            "what was inside stayed behind"
        );
        // `..` climbs to where it is now, not to where it was.
        let up = inside.find(false, "..").unwrap();
        assert!(up.find(false, "sub").is_ok());
        assert!(up.find(false, "..").unwrap().is_same_node(&elsewhere));
    }

    #[test]
    fn a_node_s_backing_parts_are_its_own_filesystem_s_and_nothing_mounted_on_it() {
        let (top, root) = tree();
        let d = dir_at(&root, "d");
        file_at(&d, "under");
        let mounted = fs_with("x");
        d.mount(mounted.clone()).unwrap();
        // The directory as its parent holds it: the one under the mount.
        let held = root.backing_find("d").unwrap();
        assert_eq!(held.backing_inode().metadata().unwrap().inode, ino(&d));
        assert!(held.backing_inode().find("under").is_ok());
        assert!(Arc::ptr_eq(&held.backing_fs(), &top.inner_fs()));
        // Through its path: the root of what is mounted there.
        let shown = root.find(false, "d").unwrap();
        assert!(shown.backing_inode().find("x").is_ok());
        assert!(Arc::ptr_eq(&shown.backing_fs(), &mounted));
        // And no further: a mount inside that one is not in its filesystem.
        let sub = dir_at(&shown, "sub");
        sub.mount(fs_with("y")).unwrap();
        let raw_sub = shown.backing_inode().find("sub").unwrap();
        assert!(raw_sub.find("y").is_err(), "it crossed into the mount");
        assert!(shown.find(false, "sub").unwrap().find(false, "y").is_ok());
    }

    #[test]
    fn a_move_onto_something_that_cannot_take_it_moves_nothing() {
        let (_top, root) = tree();
        let from = dir_at(&root, "from");
        let file = file_at(&root, "file");
        let busy = dir_at(&root, "busy");
        from.mount(fs_with("x")).unwrap();
        busy.mount(RamFS::new()).unwrap();
        assert_eq!(from.move_mount(&file), Err(FsError::NotDir));
        assert_eq!(from.move_mount(&busy), Err(FsError::Busy));
        assert!(from.is_mountpoint());
        assert!(root.find(false, "from").unwrap().find(false, "x").is_ok());
        let plain = dir_at(&root, "plain");
        assert_eq!(plain.move_mount(&file), Err(FsError::NotDir));
        let other = dir_at(&root, "other");
        assert_eq!(plain.move_mount(&other), Err(FsError::InvalidParam));
        assert!(!other.is_mountpoint());
    }

    /// `same_node` and `is_same_node` are the same question asked twice,
    /// and they differ in two points: this one short-circuits on the inode
    /// itself and compares `dev`. Both points are what makes it the one a
    /// caller holding the nodes should ask.
    #[test]
    fn same_node_mira_el_propio_inodo_y_tambien_el_dispositivo() {
        let (_top, root) = tree();
        let x = dir_at(&root, "x");
        let y = dir_at(&root, "y");
        assert!(x.same_node(&x), "un nodo es el mismo que el mismo");
        assert!(
            !x.same_node(&y),
            "dos nodos del mismo montaje no son el mismo nodo"
        );

        // The same inode reached twice, by two different `MNode`s.
        let otra_vez = root.find(false, "x").unwrap();
        assert!(x.same_node(&otra_vez), "el mismo inodo por otro camino");

        // A disk that cannot answer `metadata()` is not a reason to say two
        // nodes are different: the inode itself is the same one.
        let roto = FlakyFS::new(RamFS::new());
        let top_roto = MountFS::new(roto.clone());
        let raiz = top_roto.mountpoint_root_inode();
        let z = dir_at(&raiz, "z");
        roto.break_the_disk();
        assert!(
            z.same_node(&z),
            "con el disco roto, el propio inodo sigue siendo el propio inodo"
        );
        assert!(!z.same_node(&raiz), "y uno distinto sigue siendo distinto");
    }

    /// Two filesystems number their inodes from one, so an inode number
    /// alone names a node only within its filesystem: what tells them apart
    /// is `dev`, and dropping it from the comparison makes two nodes of two
    /// devices the same node.
    #[test]
    fn same_node_no_confunde_dos_dispositivos_con_el_mismo_numero() {
        let fs = FlakyFS::new(RamFS::new());
        let top = MountFS::new(fs.clone());
        let root = top.mountpoint_root_inode();
        let x = dir_at(&root, "x");
        let y = dir_at(&root, "y");
        // `y` now answers `x`'s inode number, but from another device. Its own
        // number is read BEFORE it is changed, and the other device is counted
        // from the real one: a fixed 99 was the ramfs's own device whenever
        // the other tests had made that many of them first.
        let (real_y, dev) = (ino(&y), x.metadata().unwrap().dev);
        fs.report_as(real_y, ino(&x));
        fs.report_dev(real_y, dev + 1);
        assert_eq!(ino(&y), ino(&x), "el mismo numero");
        assert!(
            !x.same_node(&y),
            "mismo numero y distinto dispositivo no es el mismo nodo"
        );

        // And two nodes of two mounts are not one node either, however
        // their numbers fall.
        let (_otro, root_b) = tree();
        assert!(
            !root.same_node(&root_b),
            "las raices de dos montajes son las dos el inodo 1"
        );
    }

    /// `mount_id` names the **mount** a node was reached through, which is
    /// not its inode number: the roots of two mounts are both inode 1.
    #[test]
    fn el_identificador_de_montaje_nombra_el_montaje_y_no_el_inodo() {
        let (top, root) = tree();
        let x = dir_at(&root, "x");
        assert_eq!(
            root.mount_id(),
            x.mount_id(),
            "dos nodos del mismo montaje comparten identificador"
        );
        let otra_vez = root.find(false, "x").unwrap();
        assert_eq!(x.mount_id(), otra_vez.mount_id());

        // What is mounted on a node is another mount, and its root can
        // perfectly well carry the same inode number as this one's: that
        // number is what does NOT tell them apart.
        let mnt = dir_at(&root, "mnt");
        let fs = FlakyFS::new(RamFS::new());
        mnt.mount(fs.clone()).unwrap();
        let invitado = root.find(false, "mnt").unwrap();
        fs.report_as(ino(&invitado), ino(&root));
        assert_eq!(ino(&invitado), ino(&root), "el mismo numero de inodo");
        assert_ne!(
            invitado.mount_id(),
            mnt.mount_id(),
            "la raiz de lo montado no es del montaje de su punto"
        );
        assert_ne!(invitado.mount_id(), root.mount_id());
        assert_eq!(
            invitado.mount_id(),
            invitado.vfs().mountpoint_root_inode().mount_id(),
            "y es el del montaje, se llegue a el como se llegue"
        );
        let _ = &top;
    }

    /// `copy_tree_with` is `copy_tree` with each copied mount's filesystem
    /// what `each` makes of the original's -- a mount's flags live in that
    /// wrapper -- and it has to reach **every** mount of the tree, however
    /// deep, not just the one on top.
    #[test]
    fn copiar_un_arbol_pasa_cada_sistema_de_ficheros_por_la_funcion() {
        let (top, root) = tree();
        let fs_de_arriba = top.inner_fs();
        let mnt = dir_at(&root, "mnt");
        let dentro = guest_root(&mnt, RamFS::new());
        let hondo = dir_at(&dentro, "hondo");
        hondo.mount(RamFS::new()).unwrap();

        let mut vistos: Vec<usize> = Vec::new();
        let (copia, mapa) = top.copy_tree_with(&mut |fs| {
            vistos.push(Arc::as_ptr(fs) as *const u8 as usize);
            Arc::new(Unsyncable(fs.clone())) as Arc<dyn FileSystem>
        });
        assert_eq!(vistos.len(), 3, "el de arriba y los dos de dentro");

        // Every copied mount holds what the function gave back, and the
        // originals hold what they always held.
        let croot = copia.mountpoint_root_inode();
        let cdentro = croot.find(false, "mnt").unwrap();
        assert!(
            Arc::ptr_eq(&top.inner_fs(), &fs_de_arriba),
            "el original se queda con el suyo"
        );
        for (original, copiado) in [(&top, &copia), (&dentro.vfs(), &cdentro.vfs())] {
            assert!(
                !Arc::ptr_eq(&copiado.inner_fs(), &original.inner_fs()),
                "la copia lleva el sistema de ficheros que devolvio la funcion"
            );
        }
        // The copy answers the same names, through the new wrappers.
        assert!(cdentro.find(false, "hondo").is_ok());

        // A node of a mount **inside** the tree translates to the copy of
        // that mount, not to the copy of the one on top.
        let t = mapa.translate(&hondo).unwrap();
        assert!(
            Arc::ptr_eq(&t.vfs(), &cdentro.vfs()),
            "la copia de un nodo cuelga de la copia de SU montaje"
        );
        assert!(!Arc::ptr_eq(&t.vfs(), &copia));
    }

    /// The copy of a node hangs off the copy of **its own** mount, even
    /// when another mount is stacked on that mount's root: a lookup climbs
    /// that stack, but a node that was reached through the mount below it
    /// belongs to the mount below it.
    #[test]
    fn la_copia_de_un_nodo_cuelga_de_su_montaje_aunque_encima_haya_otro() {
        let (top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let dentro = guest_root(&mnt, RamFS::new());
        let hondo = dir_at(&dentro, "hondo");
        // A second mount, on the root of the first: what a lookup of "mnt"
        // answers from now on is this one.
        dentro.mount(RamFS::new()).unwrap();

        let (_copia, mapa) = top.copy_tree();
        let copia_del_invitado = mapa.copy_of(&dentro.vfs()).expect("estaba en el arbol");
        let t = mapa.translate(&hondo).unwrap();
        assert!(
            Arc::ptr_eq(&t.vfs(), &copia_del_invitado),
            "cuelga del montaje por el que se llego al nodo, no del de encima"
        );
        assert_eq!(ino(&t), ino(&hondo));
    }

    /// `copy_of` answers which copy a mount of the tree became, and nothing
    /// for a mount that was not in it.
    #[test]
    fn la_copia_de_un_arbol_dice_en_que_se_convirtio_cada_montaje() {
        let (top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let dentro = guest_root(&mnt, RamFS::new());
        let (copia, mapa) = top.copy_tree();

        let de_arriba = mapa.copy_of(&top).expect("el de arriba estaba en el arbol");
        assert!(Arc::ptr_eq(&de_arriba, &copia));

        let de_dentro = mapa
            .copy_of(&dentro.vfs())
            .expect("el de dentro tambien estaba");
        assert!(
            !Arc::ptr_eq(&de_dentro, &copia),
            "cada montaje tiene su propia copia"
        );
        let croot = copia.mountpoint_root_inode();
        assert!(Arc::ptr_eq(
            &de_dentro,
            &croot.find(false, "mnt").unwrap().vfs()
        ));

        // A mount of another tree is in no copy of this one.
        let (ajeno, _) = tree();
        assert!(mapa.copy_of(&ajeno).is_none());
        // And neither is a copy itself.
        assert!(mapa.copy_of(&copia).is_none());
    }

    /// The copy of a tree is mounted **nowhere**, even when what was copied
    /// was itself mounted somewhere: a namespace's copy starts loose, and
    /// whoever asked for it decides where it goes.
    #[test]
    fn la_copia_de_un_arbol_no_esta_montada_en_ninguna_parte() {
        let (_top, root) = tree();
        let mnt = dir_at(&root, "mnt");
        let dentro = guest_root(&mnt, RamFS::new());
        let invitado = dentro.vfs();
        assert!(invitado.is_attached(), "el original si esta montado");

        let (copia, _mapa) = invitado.copy_tree();
        assert!(
            !copia.is_attached(),
            "la copia no, y montarla es decision de quien la pidio"
        );
        assert!(
            invitado.is_attached(),
            "y el original se queda donde estaba"
        );
    }
}
