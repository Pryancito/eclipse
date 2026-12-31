//! The inodes of an overlay.
//!
//! An [`OvlNode`] stands for one name of the merged tree. It knows what it
//! is in each layer: its upper object, once there is one, and the objects of
//! the lower layers that show through (all of them for a merged directory,
//! the topmost for anything else). Reads go to the topmost real object;
//! anything that changes a lower object copies it up first.
//!
//! No lock of a node is held while a layer is asked anything: a layer may
//! be a filesystem served by a process, whose answer is waited for with the
//! CPU given away. The state is copied out, the layer asked, and the result
//! put back. Copy-up is serialised per node by a lock that gives the CPU
//! away while it waits ([`YieldingMutex`]).

use super::*;
use crate::fs::yielding::YieldingMutex;
use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::string::ToString;
use core::any::Any;
use core::future::Future;
use core::pin::Pin;
use rcore_fs::vfs::{AtimeMode, ListedEntries, ListedEntry, MMapArea, PollStatus, Timespec};

/// What a node is in the layers.
#[derive(Clone)]
pub(super) struct Real {
    pub upper: Option<Arc<dyn INode>>,
    /// The lower objects that show through, topmost first.
    pub lowers: Vec<Arc<dyn INode>>,
    /// `(dev, ino)` of the lower object a copy-up was made from.
    pub origin: Option<(usize, usize)>,
    /// A directory whose lower layers do not show (its upper is opaque).
    pub opaque: bool,
    /// Removed: no name leads to it any more.
    pub deleted: bool,
}

/// Where a node is: its directory and its name there.
#[derive(Clone)]
pub(super) struct Place {
    pub parent: Option<Arc<OvlNode>>,
    pub name: String,
}

/// One object of the merged tree.
pub struct OvlNode {
    fs: Weak<OvlFs>,
    this: Weak<OvlNode>,
    /// The overlay's own number for it: what [`INode::node_identity`] says.
    id: usize,
    type_: FileType,
    pub(super) place: Mutex<Place>,
    pub(super) real: Mutex<Real>,
    /// The names looked up in it, while anything holds what they found.
    children: Mutex<BTreeMap<String, Weak<OvlNode>>>,
    /// Held while it is copied up.
    pub(super) copying: YieldingMutex<()>,
}

impl OvlNode {
    pub(super) fn root(
        fs: Weak<OvlFs>,
        upper: Option<Arc<dyn INode>>,
        lowers: Vec<Arc<dyn INode>>,
    ) -> Arc<Self> {
        Self::make(
            fs,
            1,
            FileType::Dir,
            Place {
                parent: None,
                name: String::new(),
            },
            Real {
                upper,
                lowers,
                origin: None,
                opaque: false,
                deleted: false,
            },
        )
    }

    fn make(fs: Weak<OvlFs>, id: usize, type_: FileType, place: Place, real: Real) -> Arc<Self> {
        Arc::new_cyclic(|this| OvlNode {
            fs,
            this: this.clone(),
            id,
            type_,
            place: Mutex::new(place),
            real: Mutex::new(real),
            children: Mutex::new(BTreeMap::new()),
            copying: YieldingMutex::new(()),
        })
    }

    pub(super) fn ovl(&self) -> Option<Arc<OvlFs>> {
        self.fs.upgrade()
    }

    fn ovl_or(&self) -> Result<Arc<OvlFs>> {
        self.fs.upgrade().ok_or(FsError::EntryNotFound)
    }

    pub(super) fn arc(&self) -> Arc<OvlNode> {
        self.this
            .upgrade()
            .expect("an inode asked something is held")
    }

    pub(super) fn snapshot(&self) -> Real {
        self.real.lock().clone()
    }

    /// The object reads go to: the upper one, or the topmost lower one.
    pub(crate) fn top(&self) -> Arc<dyn INode> {
        let real = self.real.lock();
        real.upper
            .clone()
            .or_else(|| real.lowers.first().cloned())
            .expect("a node is in some layer")
    }

    pub(super) fn upper(&self) -> Option<Arc<dyn INode>> {
        self.real.lock().upper.clone()
    }

    pub(super) fn parent(&self) -> Option<Arc<OvlNode>> {
        self.place.lock().parent.clone()
    }

    pub(super) fn name(&self) -> String {
        self.place.lock().name.clone()
    }

    fn is_deleted(&self) -> bool {
        self.real.lock().deleted
    }

    fn check_dir(&self) -> Result<()> {
        if self.type_ != FileType::Dir {
            return Err(FsError::NotDir);
        }
        if self.is_deleted() {
            return Err(FsError::EntryNotFound);
        }
        Ok(())
    }

    fn writable(&self) -> Result<Arc<OvlFs>> {
        let fs = self.ovl_or()?;
        if !fs.writable() {
            return Err(FsError::ReadOnly);
        }
        Ok(fs)
    }

    /// The upper object, copied up first if there is none.
    fn upper_for_change(&self) -> Result<Arc<dyn INode>> {
        self.writable()?;
        self.arc().copy_up()?;
        self.upper().ok_or(FsError::EntryNotFound)
    }

    fn forget_child(&self, name: &str) {
        self.children.lock().remove(name);
    }

    fn cached_child(&self, name: &str) -> Option<Arc<OvlNode>> {
        let children = self.children.lock();
        children
            .get(name)
            .and_then(Weak::upgrade)
            .filter(|c| !c.is_deleted())
    }

    /// What `name` is in this directory, looked up in the layers
    /// (`ovl_lookup`): `None` when nothing (or a whiteout) is there.
    fn lookup_real(&self, name: &str) -> Result<Option<(FileType, Real)>> {
        let fs = self.ovl_or()?;
        let me = self.snapshot();
        let mut type_ = None;
        let mut upper = None;
        let mut lowers = Vec::new();
        let mut opaque = false;
        if let Some(u) = &me.upper {
            match u.find(name) {
                Ok(c) => {
                    let m = c.metadata()?;
                    if is_whiteout(&m) {
                        return Ok(None);
                    }
                    if m.type_ == FileType::Dir {
                        opaque = fs.is_opaque(&c);
                    }
                    type_ = Some(m.type_);
                    upper = Some(c);
                }
                Err(FsError::EntryNotFound) => {}
                Err(e) => return Err(e),
            }
        }
        let goes_on = match type_ {
            None => true,
            Some(t) => t == FileType::Dir && !opaque,
        };
        if goes_on {
            for l in &me.lowers {
                let c = match l.find(name) {
                    Ok(c) => c,
                    Err(FsError::EntryNotFound) => continue,
                    Err(e) => return Err(e),
                };
                let m = c.metadata()?;
                if is_whiteout(&m) {
                    break;
                }
                match type_ {
                    None => {
                        type_ = Some(m.type_);
                        let dir = m.type_ == FileType::Dir;
                        let stop = !dir || fs.is_opaque(&c);
                        lowers.push(c);
                        if stop {
                            break;
                        }
                    }
                    Some(_) => {
                        // Only directories merge, down to an opaque one.
                        if m.type_ != FileType::Dir {
                            break;
                        }
                        let stop = fs.is_opaque(&c);
                        lowers.push(c);
                        if stop {
                            break;
                        }
                    }
                }
            }
        }
        Ok(type_.map(|t| {
            (
                t,
                Real {
                    upper,
                    lowers,
                    origin: None,
                    opaque,
                    deleted: false,
                },
            )
        }))
    }

    /// The child `name`, looked up.
    pub(super) fn child(&self, name: &str) -> Result<Arc<OvlNode>> {
        self.check_dir()?;
        if let Some(c) = self.cached_child(name) {
            return Ok(c);
        }
        let fs = self.ovl_or()?;
        let (type_, mut real) = self.lookup_real(name)?.ok_or(FsError::EntryNotFound)?;
        if let Some(u) = &real.upper {
            real.origin = fs.origin_of(u.node_identity());
        }
        let identity = real
            .upper
            .as_ref()
            .or(real.lowers.first())
            .and_then(|i| i.node_identity());
        let id = fs.id_of(identity);
        let node = Self::make(
            self.fs.clone(),
            id,
            type_,
            Place {
                parent: Some(self.arc()),
                name: name.to_string(),
            },
            real,
        );
        let mut children = self.children.lock();
        // Another walk may have found it meanwhile: one node for one name.
        if let Some(c) = children.get(name).and_then(Weak::upgrade) {
            if !c.is_deleted() {
                return Ok(c);
            }
        }
        children.insert(name.to_string(), Arc::downgrade(&node));
        Ok(node)
    }

    /// `ovl_lower_positive`: does `name` show in a lower layer of this
    /// directory, so that removing it from the upper one needs a whiteout?
    pub(super) fn lower_positive(&self, name: &str) -> Result<bool> {
        let lowers = self.real.lock().lowers.clone();
        for l in &lowers {
            match l.find(name) {
                Ok(c) => return Ok(!is_whiteout(&c.metadata()?)),
                Err(FsError::EntryNotFound) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(false)
    }

    /// The merged listing: every name that shows, with what it is and its
    /// number in its layer (`ovl_iterate`).
    fn merged(&self) -> Result<Vec<(String, FileType, usize)>> {
        self.check_dir()?;
        let me = self.snapshot();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let layers = me.upper.iter().chain(me.lowers.iter());
        for dir in layers {
            for (name, type_, ino) in listing(dir)? {
                if !seen.insert(name.clone()) {
                    continue;
                }
                if type_ == FileType::CharDevice {
                    if let Ok(c) = dir.find(&name) {
                        if c.metadata().is_ok_and(|m| is_whiteout(&m)) {
                            continue;
                        }
                    }
                }
                out.push((name, type_, ino));
            }
        }
        Ok(out)
    }

    /// Nothing shows in it (whiteouts aside): what `rmdir` needs.
    pub(super) fn is_empty_dir(&self) -> Result<bool> {
        Ok(self.merged()?.is_empty())
    }

    /// Make a whiteout for `name` in `upper_dir` (of this directory).
    pub(super) fn make_whiteout(
        &self,
        fs: &OvlFs,
        upper_dir: &Arc<dyn INode>,
        name: &str,
    ) -> Result<()> {
        let w = upper_dir.create2(name, FileType::CharDevice, 0, 0)?;
        if let Ok(mut m) = w.metadata() {
            m.uid = fs.owner.0;
            m.gid = fs.owner.1;
            let _ = w.set_metadata(&m);
        }
        crate::fs::dcache_invalidate_name(upper_dir, name);
        Ok(())
    }

    /// Take a whiteout at `name` out of `upper_dir`, if there is one: what
    /// is made there next takes its place. Whether there was one.
    fn remove_whiteout(upper_dir: &Arc<dyn INode>, name: &str) -> Result<bool> {
        match upper_dir.find(name) {
            Ok(c) if is_whiteout(&c.metadata()?) => {
                upper_dir.unlink(name)?;
                crate::fs::dcache_invalidate_name(upper_dir, name);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Empty an upper directory that holds only whiteouts.
    fn clear_whiteouts(dir: &Arc<dyn INode>) -> Result<()> {
        for (name, type_, _) in listing(dir)? {
            if type_ == FileType::CharDevice {
                let c = dir.find(&name)?;
                if is_whiteout(&c.metadata()?) {
                    dir.unlink(&name)?;
                    crate::fs::dcache_invalidate_name(dir, &name);
                    continue;
                }
            }
            return Err(FsError::DirNotEmpty);
        }
        Ok(())
    }

    /// The node `inode` is, if it is one of this overlay's.
    fn same_overlay(&self, inode: &Arc<dyn INode>) -> Result<Arc<OvlNode>> {
        let n = inode.downcast_ref::<OvlNode>().ok_or(FsError::NotSameFs)?;
        if !Weak::ptr_eq(&n.fs, &self.fs) {
            return Err(FsError::NotSameFs);
        }
        Ok(n.arc())
    }

    /// The number this object shows, as `ovl_getattr` maps it.
    fn map_numbers(&self, fs: &OvlFs, m: &mut Metadata, real: &Real) {
        if fs.samefs {
            m.dev = fs.dev;
            if let Some((_, ino)) = real.origin {
                m.inode = ino;
            }
        } else if self.type_ == FileType::Dir {
            m.dev = fs.dev;
            m.inode = self.id;
        } else if let Some((dev, ino)) = real.origin {
            m.dev = dev;
            m.inode = ino;
        }
    }
}

impl INode for OvlNode {
    /// The real file its reads and writes go to: watches on it hear of
    /// them, as `backing_file_open` with events makes it on Linux.
    fn notify_backing(&self) -> Option<Arc<dyn INode>> {
        Some(self.top())
    }

    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.read_at_atime(offset, buf, AtimeMode::Relatime)
    }

    /// A lower file is read without moving its access time, as
    /// `ovl_open_realfile` opens it `O_NOATIME`.
    fn read_at_atime(&self, offset: usize, buf: &mut [u8], atime: AtimeMode) -> Result<usize> {
        let (top, lower) = {
            let real = self.real.lock();
            match &real.upper {
                Some(u) => (u.clone(), false),
                None => (real.lowers[0].clone(), true),
            }
        };
        let atime = if lower { AtimeMode::Never } else { atime };
        top.read_at_atime(offset, buf, atime)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.upper_for_change()?.write_at(offset, buf)
    }

    fn write_at_dense(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.upper_for_change()?.write_at_dense(offset, buf)
    }

    fn poll(&self) -> Result<PollStatus> {
        self.top().poll()
    }

    fn async_poll<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<PollStatus>> + Send + Sync + 'a>> {
        Box::pin(async move { self.poll() })
    }

    fn metadata(&self) -> Result<Metadata> {
        let fs = self.ovl_or()?;
        let real = self.snapshot();
        let top = real
            .upper
            .clone()
            .or_else(|| real.lowers.first().cloned())
            .ok_or(FsError::EntryNotFound)?;
        let mut m = top.metadata()?;
        self.map_numbers(&fs, &mut m, &real);
        // `ovl_getattr`: a merged directory counts one link, as it cannot
        // know how many its layers add up to.
        if self.type_ == FileType::Dir && real.upper.is_some() && !real.lowers.is_empty() {
            m.nlinks = 1;
        }
        Ok(m)
    }

    /// `ovl_setattr`. A change of the access time alone of an object that
    /// is not copied up is not made (`ovl_update_time` touches only an upper
    /// one): reading a lower directory must not copy it up.
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        if self.upper().is_none() {
            let now = self.metadata()?;
            if (now.mode, now.uid, now.gid, now.mtime)
                == (metadata.mode, metadata.uid, metadata.gid, metadata.mtime)
                && now.atime != metadata.atime
                && now.ctime == metadata.ctime
            {
                return Ok(());
            }
        }
        self.upper_for_change()?.set_metadata(metadata)
    }

    fn sync_all(&self) -> Result<()> {
        self.top().sync_all()
    }

    fn sync_data(&self) -> Result<()> {
        self.top().sync_data()
    }

    fn write_out(&self) -> Result<()> {
        self.top().write_out()
    }

    fn privs_to_kill(&self) -> bool {
        self.top().privs_to_kill()
    }

    fn resize(&self, len: usize) -> Result<()> {
        if self.type_ != FileType::File {
            return self.top().resize(len);
        }
        self.upper_for_change()?.resize(len)
    }

    fn create2(
        &self,
        name: &str,
        type_: FileType,
        mode: u32,
        data: usize,
    ) -> Result<Arc<dyn INode>> {
        self.check_dir()?;
        let fs = self.writable()?;
        if self.child(name).is_ok() {
            return Err(FsError::EntryExist);
        }
        // `ovl_create_object` makes it with the overlay's credentials.
        if matches!(type_, FileType::CharDevice | FileType::BlockDevice) && !fs.may_mknod() {
            return Err(FsError::NotPermitted);
        }
        let upper = self.upper_for_change()?;
        let over_whiteout = Self::remove_whiteout(&upper, name)?;
        let made = upper.create2(name, type_, mode, data)?;
        crate::fs::dcache_invalidate_name(&upper, name);
        // `ovl_create_over_whiteout`: a directory made where a lower one
        // was removed does not show what that one held.
        let opaque = type_ == FileType::Dir && over_whiteout;
        if opaque {
            fs.set_opaque(&made)?;
        }
        fs.forget(made.node_identity());
        let id = fs.id_of(made.node_identity());
        let node = Self::make(
            self.fs.clone(),
            id,
            type_,
            Place {
                parent: Some(self.arc()),
                name: name.to_string(),
            },
            Real {
                upper: Some(made),
                lowers: Vec::new(),
                origin: None,
                opaque,
                deleted: false,
            },
        );
        self.children
            .lock()
            .insert(name.to_string(), Arc::downgrade(&node));
        Ok(node)
    }

    fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
        self.create2(name, type_, mode, 0)
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        self.check_dir()?;
        let other = self.same_overlay(other)?;
        self.writable()?;
        if self.child(name).is_ok() {
            return Err(FsError::EntryExist);
        }
        other.copy_up()?;
        let target = other.upper().ok_or(FsError::EntryNotFound)?;
        let upper = self.upper_for_change()?;
        Self::remove_whiteout(&upper, name)?;
        upper.link(name, &target)?;
        crate::fs::dcache_invalidate_name(&upper, name);
        self.forget_child(name);
        Ok(())
    }

    fn unlink(&self, name: &str) -> Result<()> {
        self.check_dir()?;
        let fs = self.writable()?;
        let child = self.child(name)?;
        if child.type_ == FileType::Dir && !child.is_empty_dir()? {
            return Err(FsError::DirNotEmpty);
        }
        let upper = self.upper_for_change()?;
        let whiteout = self.lower_positive(name)?;
        if let Some(cu) = child.upper() {
            if child.type_ == FileType::Dir {
                Self::clear_whiteouts(&cu)?;
            }
            upper.unlink(name)?;
            crate::fs::dcache_invalidate_name(&upper, name);
        }
        if whiteout {
            self.make_whiteout(&fs, &upper, name)?;
        }
        child.real.lock().deleted = true;
        self.forget_child(name);
        Ok(())
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        self.check_dir()?;
        let target = self.same_overlay(target)?;
        target.check_dir()?;
        let fs = self.writable()?;
        let src = self.child(old_name)?;
        let dst = target.child(new_name).ok();
        if let Some(dst) = &dst {
            if Arc::ptr_eq(dst, &src) {
                return Ok(());
            }
        }
        let src_dir = src.type_ == FileType::Dir;
        // `ovl_can_move`: without `redirect_dir`, a directory with anything
        // in a lower layer stays where it is.
        if src_dir && !src.snapshot().lowers.is_empty() {
            return Err(FsError::NotSameFs);
        }
        if let Some(dst) = &dst {
            match (src_dir, dst.type_ == FileType::Dir) {
                (true, false) => return Err(FsError::NotDir),
                (false, true) => return Err(FsError::IsDir),
                (true, true) if !dst.is_empty_dir()? => return Err(FsError::DirNotEmpty),
                _ => {}
            }
        }
        src.copy_up()?;
        let from = self.upper_for_change()?;
        let to = target.upper_for_change()?;
        let old_whiteout = self.lower_positive(old_name)?;
        // What is in the way in the upper layer: a whiteout goes, an empty
        // directory loses its whiteouts and is replaced.
        if !Self::remove_whiteout(&to, new_name)? {
            if let Some(du) = dst.as_ref().and_then(|d| d.upper()) {
                if dst.as_ref().is_some_and(|d| d.type_ == FileType::Dir) {
                    Self::clear_whiteouts(&du)?;
                }
            }
        }
        // `ovl_rename`: a directory only in the upper layer that lands in a
        // merged one is made opaque first, unless it is already, so that
        // nothing of the lower layers shows through it there. A refusal
        // stops the rename; a layer without attributes says `EXDEV`.
        let mark = src_dir && !src.snapshot().opaque && !target.snapshot().lowers.is_empty();
        if mark {
            if let Some(u) = src.upper() {
                fs.set_opaque(&u).map_err(|e| match e {
                    FsError::OpNotSupported | FsError::NotSupported => FsError::NotSameFs,
                    e => e,
                })?;
            }
        }
        from.move_(old_name, &to, new_name)?;
        crate::fs::dcache_invalidate_name(&from, old_name);
        crate::fs::dcache_invalidate_name(&to, new_name);
        if old_whiteout {
            self.make_whiteout(&fs, &from, old_name)?;
        }
        if mark {
            src.real.lock().opaque = true;
        }
        if let Some(dst) = &dst {
            dst.real.lock().deleted = true;
        }
        self.forget_child(old_name);
        target.forget_child(new_name);
        *src.place.lock() = Place {
            parent: Some(target.clone()),
            name: new_name.to_string(),
        };
        target
            .children
            .lock()
            .insert(new_name.to_string(), Arc::downgrade(&src));
        Ok(())
    }

    fn exchange(&self, name: &str, target: &Arc<dyn INode>, target_name: &str) -> Result<()> {
        self.check_dir()?;
        let target = self.same_overlay(target)?;
        target.check_dir()?;
        self.writable()?;
        let a = self.child(name)?;
        let b = target.child(target_name)?;
        for n in [&a, &b] {
            if n.type_ == FileType::Dir && !n.snapshot().lowers.is_empty() {
                return Err(FsError::NotSameFs);
            }
        }
        a.copy_up()?;
        b.copy_up()?;
        let from = self.upper_for_change()?;
        let to = target.upper_for_change()?;
        from.exchange(name, &to, target_name)?;
        crate::fs::dcache_invalidate_name(&from, name);
        crate::fs::dcache_invalidate_name(&to, target_name);
        self.forget_child(name);
        target.forget_child(target_name);
        Ok(())
    }

    fn preallocate(&self, offset: usize, len: usize) -> Option<Result<()>> {
        match self.upper_for_change() {
            Ok(u) => u.preallocate(offset, len),
            Err(e) => Some(Err(e)),
        }
    }

    fn grow(&self, len: usize) -> Option<Result<()>> {
        match self.upper_for_change() {
            Ok(u) => u.grow(len),
            Err(e) => Some(Err(e)),
        }
    }

    fn birth_time(&self) -> Option<Timespec> {
        self.top().birth_time()
    }

    fn fs_flags(&self) -> Option<u32> {
        self.top().fs_flags()
    }

    fn set_fs_flags(&self, flags: u32) -> Option<Result<()>> {
        match self.upper_for_change() {
            Ok(u) => u.set_fs_flags(flags),
            Err(e) => Some(Err(e)),
        }
    }

    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." | "" => {
                self.check_dir()?;
                Ok(self.arc())
            }
            ".." => {
                if self.type_ != FileType::Dir {
                    return Err(FsError::NotDir);
                }
                Ok(match self.parent() {
                    Some(p) => p,
                    None => self.arc(),
                })
            }
            _ => Ok(self.child(name)?),
        }
    }

    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(String::from(".")),
            1 => Ok(String::from("..")),
            i => self
                .merged()?
                .into_iter()
                .nth(i - 2)
                .map(|(n, _, _)| n)
                .ok_or(FsError::EntryNotFound),
        }
    }

    fn entries(&self) -> Option<Result<Arc<dyn ListedEntries>>> {
        Some(self.listed())
    }

    fn io_control(&self, cmd: u32, data: usize) -> Result<usize> {
        self.top().io_control(cmd, data)
    }

    fn mmap(&self, area: MMapArea) -> Result<()> {
        self.top().mmap(area)
    }

    fn seek_data_hole(&self, data: bool, offset: usize) -> Option<Option<usize>> {
        self.top().seek_data_hole(data, offset)
    }

    fn punch_hole(&self, offset: usize, len: usize) -> Option<Result<()>> {
        match self.upper_for_change() {
            Ok(u) => u.punch_hole(offset, len),
            Err(e) => Some(Err(e)),
        }
    }

    /// The upper object's attributes, or the lower one's until it is
    /// copied up; the overlay's own (`trusted.overlay.*`) are not shown
    /// and cannot be set through it (`ovl_own_xattr_get`).
    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        let fs = match self.ovl_or() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        match call {
            XattrCall::Get(name) | XattrCall::Remove(name) if fs.own_xattr(name) => {
                return Some(Err(FsError::OpNotSupported));
            }
            XattrCall::Set { name, .. } if fs.own_xattr(name) => {
                return Some(Err(FsError::OpNotSupported));
            }
            _ => {}
        }
        match call {
            XattrCall::Get(_) => self.top().xattr(call),
            XattrCall::List => match self.top().xattr(call)? {
                Ok(XattrOut::Names(names)) => {
                    let mut out = Vec::with_capacity(names.len());
                    for n in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
                        if core::str::from_utf8(n).is_ok_and(|s| fs.own_xattr(s)) {
                            continue;
                        }
                        out.extend_from_slice(n);
                        out.push(0);
                    }
                    Some(Ok(XattrOut::Names(out)))
                }
                other => Some(other),
            },
            XattrCall::Remove(name) => {
                // `ovl_xattr_set`: removing what a lower file does not have
                // is `ENODATA`, with nothing copied up.
                if self.upper().is_none() {
                    match self.top().xattr(XattrCall::Get(name))? {
                        Ok(_) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
                match self.upper_for_change() {
                    Ok(u) => u.xattr(call),
                    Err(e) => Some(Err(e)),
                }
            }
            XattrCall::Set { .. } => {
                // A layer that keeps no attributes is answered as one.
                self.top().xattr(XattrCall::List)?.ok();
                match self.upper_for_change() {
                    Ok(u) => u.xattr(call),
                    Err(e) => Some(Err(e)),
                }
            }
        }
    }

    fn device_number(&self) -> Option<usize> {
        self.top().device_number()
    }

    fn fs(&self) -> Arc<dyn FileSystem> {
        match self.fs.upgrade() {
            Some(fs) => fs,
            None => rcore_fs::vfs::no_fs(),
        }
    }

    fn node_identity(&self) -> Option<(usize, usize)> {
        Some((self.fs.as_ptr() as *const () as usize, self.id))
    }

    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

impl OvlNode {
    /// The listing `getdents` reads: `.`, `..` and the merged names, each
    /// with the number `stat` would show for it.
    fn listed(&self) -> Result<Arc<dyn ListedEntries>> {
        let fs = self.ovl_or()?;
        let merged = self.merged()?;
        let mut out = Vec::with_capacity(merged.len() + 2);
        let me = self.metadata()?;
        out.push(ListedEntry {
            inode: me.inode,
            type_: FileType::Dir,
            name: String::from("."),
        });
        let up = match self.parent() {
            Some(p) => p.metadata()?.inode,
            None => me.inode,
        };
        out.push(ListedEntry {
            inode: up,
            type_: FileType::Dir,
            name: String::from(".."),
        });
        for (name, type_, ino) in merged {
            // What a lookup made of it already says; otherwise what its
            // layer says, unless numbers are the overlay's own.
            let inode = match self.cached_child(&name) {
                Some(c) => c.metadata()?.inode,
                None if fs.samefs || type_ != FileType::Dir => ino,
                None => self.child(&name)?.id,
            };
            out.push(ListedEntry { inode, type_, name });
        }
        Ok(Arc::new(out))
    }
}
