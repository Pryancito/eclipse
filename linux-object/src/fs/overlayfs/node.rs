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
    /// `upper` is the index entry of a lower hard link (`index=on`), not
    /// yet linked at this name in the upper layer (`ovl_link_up` does).
    pub index_only: bool,
    /// `<prefix>redirect` of its upper directory: where in the lower layers
    /// its contents are, if not at its name (`redirect_dir`): a name in
    /// its parent's lower directories, or a path from their roots.
    pub redirect: Option<String>,
    /// `metacopy=on`: the file whose data it shows, when that is not its
    /// top object (an upper one, or a lower one, that holds only its
    /// metadata and `<prefix>metacopy`).
    pub data: Option<Arc<dyn INode>>,
    /// A metacopy file whose data, said to be in a data-only layer, is not
    /// there: its metadata shows, its data cannot be read (`ENOENT`).
    pub lost: bool,
}

/// How many links origin `o` of an object (whose upper object is `u`) has:
/// 1 when it cannot be found.
fn origin_nlinks(u: &Arc<dyn INode>, real: &Real, o: (usize, usize)) -> usize {
    let lower = match real.lowers.first() {
        Some(l) => Some(l.clone()),
        None => match u.find_by_ino(o.1) {
            Some(Ok(l)) => Some(l),
            _ => None,
        },
    };
    lower
        .and_then(|l| l.metadata().ok())
        .filter(|m| (m.dev, m.inode) == o)
        .map_or(1, |m| m.nlinks.max(1))
}

/// Where `ovl_lookup` asks the lower layers next.
enum Look {
    /// At `name` in the directory's lower directories, from `at` on.
    Dirs { at: usize, name: String },
    /// At `path` from the roots of the lower layers, from `floor` on.
    Roots { path: String, floor: usize },
}

impl Look {
    /// Follow redirect `r`, said in layer `floor - 1` (or above them all).
    fn redirect(&mut self, r: &str, floor: usize) {
        if r.starts_with('/') {
            *self = Look::Roots {
                path: r.to_string(),
                floor,
            };
            return;
        }
        match self {
            Look::Dirs { name, .. } => *name = r.to_string(),
            Look::Roots { path, .. } => {
                let cut = path.rfind('/').unwrap_or(0);
                path.truncate(cut);
                path.push('/');
                path.push_str(r);
            }
        }
    }

    /// Where in the directory's lower directories the next one is asked.
    fn dirs_at(&self) -> usize {
        match self {
            Look::Dirs { at, .. } => *at,
            Look::Roots { .. } => usize::MAX,
        }
    }

    fn next(
        &mut self,
        dirs: &[Arc<dyn INode>],
        roots: &dyn Fn() -> Vec<Arc<dyn INode>>,
        redirect_of: &dyn Fn(&Arc<dyn INode>) -> Option<String>,
    ) -> Result<Option<Found>> {
        match self {
            Look::Dirs { at, name } => {
                while *at < dirs.len() {
                    let d = &dirs[*at];
                    *at += 1;
                    match d.find(name) {
                        Ok(c) => return Ok(Some((d.clone(), c))),
                        Err(FsError::EntryNotFound) => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(None)
            }
            Look::Roots { path, floor } => {
                let roots = roots();
                while *floor < roots.len() {
                    let k = *floor;
                    *floor += 1;
                    let mut at = roots[k].clone();
                    let mut parent = at.clone();
                    let mut there = true;
                    let parts: Vec<String> = path
                        .split('/')
                        .filter(|p| !p.is_empty())
                        .map(String::from)
                        .collect();
                    // `ovl_lookup_single` on the way: a directory of the
                    // path that was moved there says where the rest of the
                    // path is in the layers below this one.
                    let mut moved: Vec<String> = Vec::new();
                    let mut redirected = false;
                    for (i, p) in parts.iter().enumerate() {
                        match at.find(p) {
                            Ok(c) => {
                                parent = core::mem::replace(&mut at, c);
                            }
                            Err(_) => {
                                // The rest of the path is asked below.
                                moved.extend(parts[i..].iter().cloned());
                                there = false;
                                break;
                            }
                        }
                        let r = (i + 1 < parts.len()).then(|| redirect_of(&at)).flatten();
                        match r {
                            Some(r) if r.starts_with('/') => {
                                moved = r
                                    .split('/')
                                    .filter(|p| !p.is_empty())
                                    .map(String::from)
                                    .collect();
                                redirected = true;
                            }
                            Some(r) => {
                                moved.push(r);
                                redirected = true;
                            }
                            None => moved.push(p.clone()),
                        }
                    }
                    if redirected {
                        *path = alloc::format!("/{}", moved.join("/"));
                    }
                    if there {
                        return Ok(Some((parent, at)));
                    }
                }
                Ok(None)
            }
        }
    }
}

/// Where the data of a metacopy file is.
pub(super) enum Data {
    Found(Arc<dyn INode>),
    /// Said to be in a data-only layer, but not there.
    Lost,
    /// Nowhere it could be.
    Missing,
}

/// A directory found in a lower layer and the object found in it.
type Found = (Arc<dyn INode>, Arc<dyn INode>);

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
    pub(super) type_: FileType,
    pub(super) place: Mutex<Place>,
    pub(super) real: Mutex<Real>,
    /// The names looked up in it, while anything holds what they found.
    children: Mutex<BTreeMap<String, Weak<OvlNode>>>,
    /// Held while it is copied up.
    pub(super) copying: YieldingMutex<()>,
    /// How many links its origin has (0: not asked yet).
    origin_links: core::sync::atomic::AtomicUsize,
}

/// The whiteout every whiteout links to with `index=on`.
const SHARED_WHITEOUT: &str = "#whiteout";

/// `FS_IMMUTABLE_FL | FS_APPEND_FL`: no name of it, or in it, goes.
const KEEPS_NAMES: u32 = 0x10 | 0x20;

/// `OVL_PROT_FS_FLAGS_MASK`: the flags an upper object keeps in
/// `<prefix>protattr` instead of having them.
pub(super) const PROT_FLAGS: u32 = 0x10 | 0x20;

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
                index_only: false,
                redirect: None,
                data: None,
                lost: false,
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
            origin_links: core::sync::atomic::AtomicUsize::new(0),
        })
    }

    pub(super) fn ovl(&self) -> Option<Arc<OvlFs>> {
        self.fs.upgrade()
    }

    pub(super) fn ovl_or(&self) -> Result<Arc<OvlFs>> {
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

    /// Its immutable and append-only flags, kept or real.
    fn prot(&self) -> u32 {
        self.fs_flags().unwrap_or(0) & PROT_FLAGS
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

    pub(super) fn is_deleted(&self) -> bool {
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

    /// The upper object, with its data: a change of the data copies a
    /// metacopy file's data up first.
    fn upper_for_data(&self) -> Result<Arc<dyn INode>> {
        self.writable()?;
        self.arc().copy_up_data()?;
        self.upper().ok_or(FsError::EntryNotFound)
    }

    /// The object its data is read from: [`Self::top`], unless that holds
    /// only metadata (`metacopy=on`).
    pub(crate) fn data_or_top(&self) -> Arc<dyn INode> {
        let data = self.real.lock().data.clone();
        data.unwrap_or_else(|| self.top())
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
        let mut redirect: Option<String> = None;
        if let Some(u) = &me.upper {
            match u.find(name) {
                Ok(c) => {
                    let m = c.metadata()?;
                    if is_whiteout(&m) || (fs.is_xwhiteout(&c, &m) && fs.has_xwhiteouts(u)) {
                        return Ok(None);
                    }
                    if m.type_ == FileType::Dir {
                        fs.check_trap(&c)?;
                        opaque = fs.is_opaque(&c);
                        if !opaque && fs.redirect.follows() {
                            redirect = fs
                                .get_mark(&c, "redirect")
                                .and_then(|v| String::from_utf8(v).ok())
                                .filter(|r| !r.is_empty());
                        }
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
        // Where the lower layers are asked: at the name in this directory's
        // lower directories, or where a redirect says (a name in them, or
        // a path from the roots of the layers below the one that says it).
        let dirs = me.lowers.clone();
        let roots = || fs.root.snapshot().lowers;
        let mut look = Look::Dirs {
            at: 0,
            name: name.to_string(),
        };
        if let Some(r) = &redirect {
            look.redirect(r, 0);
        }
        let mut found_at = 0;
        if goes_on {
            loop {
                let redirect_of = |d: &Arc<dyn INode>| {
                    fs.redirect
                        .follows()
                        .then(|| fs.get_mark(d, "redirect"))
                        .flatten()
                        .and_then(|v| String::from_utf8(v).ok())
                        .filter(|r| !r.is_empty())
                };
                let Some((parent, c)) = look.next(&dirs, &roots, &redirect_of)? else {
                    break;
                };
                let m = c.metadata()?;
                if is_whiteout(&m) || (fs.is_xwhiteout(&c, &m) && fs.has_xwhiteouts(&parent)) {
                    break;
                }
                let first = type_.is_none();
                if first {
                    type_ = Some(m.type_);
                    found_at = look.dirs_at();
                } else if m.type_ != FileType::Dir {
                    // Only directories merge, down to an opaque one.
                    break;
                }
                let dir = m.type_ == FileType::Dir;
                if dir {
                    fs.check_trap(&c)?;
                }
                let stop = !dir || fs.is_opaque(&c);
                // `ovl_lookup_single`: a lower directory that was moved
                // there says where the rest of it is.
                if dir && !stop && fs.redirect.follows() {
                    if let Some(r) = fs
                        .get_mark(&c, "redirect")
                        .and_then(|v| String::from_utf8(v).ok())
                        .filter(|r| !r.is_empty())
                    {
                        let floor = roots()
                            .iter()
                            .position(|root| is_under(&c, root))
                            .map_or(usize::MAX, |k| k + 1);
                        look.redirect(&r, floor);
                    }
                }
                lowers.push(c);
                if stop {
                    break;
                }
            }
        }
        // `metacopy=on`: a file that holds only metadata shows the data of
        // a file further down.
        let mut data = None;
        let mut lost = false;
        if type_ == Some(FileType::File) && fs.follows_metacopy() {
            let (top, from) = match &upper {
                Some(u) => (Some(u.clone()), 0),
                None => (lowers.first().cloned(), found_at),
            };
            if let Some(top) = top.filter(|t| fs.get_mark(t, "metacopy").is_some()) {
                if upper.is_some() {
                    redirect = fs
                        .get_mark(&top, "redirect")
                        .and_then(|v| String::from_utf8(v).ok())
                        .filter(|r| !r.is_empty());
                }
                let (chain, found) =
                    self.find_data(&fs, &top, upper.is_some(), &dirs, from, name)?;
                lowers.extend(chain);
                match found {
                    Data::Found(d) => data = Some(d),
                    Data::Lost => lost = true,
                    // `ovl_lookup`: a metacopy file with no data anywhere.
                    Data::Missing => return Err(FsError::DeviceError),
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
                    index_only: false,
                    redirect,
                    data,
                    lost,
                },
            )
        }))
    }

    /// `ovl_lookup` of the data of `top`, a metacopy file: down the layers
    /// below it, at its name in `dirs` (from `from` on) or where a redirect
    /// says, to the first file that is not metacopy itself; then in the
    /// data-only layers, by its path. Gives the files met on the way, and
    /// the data one.
    fn find_data(
        &self,
        fs: &OvlFs,
        top: &Arc<dyn INode>,
        top_is_upper: bool,
        dirs: &[Arc<dyn INode>],
        from: usize,
        name: &str,
    ) -> Result<(Vec<Arc<dyn INode>>, Data)> {
        let roots = fs.root.snapshot().lowers;
        let walk = |root: &Arc<dyn INode>, path: &str| -> Option<Arc<dyn INode>> {
            let mut at = root.clone();
            for p in path.split('/').filter(|p| !p.is_empty()) {
                at = at.find(p).ok()?;
            }
            Some(at)
        };
        // The layer below the one a directory `d` is in.
        let below = |d: &Arc<dyn INode>| {
            roots
                .iter()
                .position(|r| is_under(d, r))
                .map_or(usize::MAX, |k| k + 1)
        };
        let mut chain = Vec::new();
        let mut name = name.to_string();
        let mut abs: Option<String> = None;
        let mut floor = 0;
        let mut at = from;
        let mut cur = top.clone();
        // Where an absolute redirect said in `cur` is looked up from.
        let mut cur_floor = match (top_is_upper, from.checked_sub(1).and_then(|i| dirs.get(i))) {
            (true, _) => 0,
            (false, Some(d)) => below(d),
            (false, None) => usize::MAX,
        };
        loop {
            if let Some(r) = fs
                .get_mark(&cur, "redirect")
                .and_then(|v| String::from_utf8(v).ok())
                .filter(|r| !r.is_empty())
            {
                if r.starts_with('/') {
                    floor = cur_floor;
                    abs = Some(r);
                } else if let Some(a) = &mut abs {
                    let cut = a.rfind('/').unwrap_or(0);
                    a.truncate(cut);
                    a.push('/');
                    a.push_str(&r);
                } else {
                    name = r;
                }
            }
            let next = match &abs {
                Some(p) => {
                    let mut found = None;
                    for (k, root) in roots.iter().enumerate().skip(floor) {
                        if let Some(f) = walk(root, p) {
                            floor = k + 1;
                            cur_floor = k + 1;
                            found = Some(f);
                            break;
                        }
                    }
                    found
                }
                None => {
                    let mut found = None;
                    while at < dirs.len() {
                        let d = &dirs[at];
                        at += 1;
                        match d.find(&name) {
                            Ok(c) => {
                                cur_floor = below(d);
                                found = Some(c);
                                break;
                            }
                            Err(FsError::EntryNotFound) => continue,
                            Err(e) => return Err(e),
                        }
                    }
                    found
                }
            };
            let Some(c) = next else { break };
            if c.metadata()?.type_ != FileType::File {
                return Ok((chain, Data::Missing));
            }
            chain.push(c.clone());
            if fs.get_mark(&c, "metacopy").is_none() {
                return Ok((chain, Data::Found(c)));
            }
            cur = c;
        }
        // `ovl_lookup_data_layers`: only an absolute redirect leads into
        // the data-only layers.
        let Some(path) = abs.filter(|_| !fs.data.is_empty()) else {
            return Ok((chain, Data::Missing));
        };
        for d in &fs.data {
            if let Some(f) = walk(d, &path) {
                if f.metadata()?.type_ == FileType::File && fs.get_mark(&f, "metacopy").is_none() {
                    return Ok((chain, Data::Found(f)));
                }
            }
        }
        Ok((chain, Data::Lost))
    }

    /// Where this directory's contents are in the lower layers, as a path
    /// from their roots (`ovl_get_redirect`): its name under its parent's,
    /// unless a redirect says otherwise.
    pub(super) fn lower_path(&self) -> String {
        let Some(parent) = self.parent() else {
            return String::new();
        };
        match self.snapshot().redirect {
            Some(r) if r.starts_with('/') => r,
            Some(r) => alloc::format!("{}/{}", parent.lower_path(), r),
            None => alloc::format!("{}/{}", parent.lower_path(), self.name()),
        }
    }

    /// The child `name`, looked up.
    pub(super) fn child(&self, name: &str) -> Result<Arc<OvlNode>> {
        self.check_dir()?;
        if let Some(c) = self.cached_child(name) {
            return Ok(c);
        }
        let fs = self.ovl_or()?;
        let (type_, mut real) = self.lookup_real(name)?.ok_or(FsError::EntryNotFound)?;
        // `ovl_lookup_index`: a lower hard link copied up under another
        // name is its index entry here too.
        if real.upper.is_none() && type_ != FileType::Dir {
            if let Some(l) = real.lowers.first() {
                if let Ok(m) = l.metadata() {
                    if m.nlinks > 1 {
                        if let Some(e) = fs.index_entry((m.dev, m.inode)) {
                            // Its data is the entry's, unless that is a
                            // metacopy one.
                            if fs.get_mark(&e, "metacopy").is_none() {
                                real.data = None;
                            } else if real.data.is_none() {
                                real.data = Some(l.clone());
                            }
                            real.upper = Some(e);
                            real.origin = Some((m.dev, m.inode));
                            real.index_only = true;
                        }
                    }
                }
            }
        }
        if let Some(u) = real.upper.as_ref().filter(|_| !real.index_only) {
            real.origin = fs
                .origin_of(u.node_identity())
                .or_else(|| fs.origin_mark(u));
            // `ovl_lookup` of a merged directory without an origin: it is
            // given the one of the lower directory it covers, and its
            // parent is marked as holding such an entry.
            if real.origin.is_none() && type_ == FileType::Dir && fs.writable() {
                if let (Some(l), Some(pu)) = (real.lowers.first(), self.upper()) {
                    if let Ok(m) = l.metadata() {
                        if fs.set_origin_mark(u, (m.dev, m.inode)).is_ok() {
                            real.origin = Some((m.dev, m.inode));
                            let _ = fs.set_impure(&pu);
                        }
                    }
                }
            }
        }
        // `ovl_verify_inode`: an object is known by its origin (a file by
        // one with no other links), so a second upper object that claims
        // the origin of one in use (a copy of a redirected one, say) is
        // stale.
        let links = match (&real.upper, real.origin) {
            (Some(u), Some(o)) if type_ != FileType::Dir => origin_nlinks(u, &real, o),
            _ => 0,
        };
        let dir_origin = real
            .origin
            .filter(|_| real.upper.is_some() && !real.index_only)
            .filter(|_| type_ == FileType::Dir || links == 1);
        if let Some(o) = dir_origin {
            if let Some(other) = fs.dir_of_origin(o) {
                let theirs = other.snapshot();
                let ident = |r: &Real| r.upper.as_ref().and_then(|u| u.node_identity());
                if !theirs.deleted && ident(&theirs) != ident(&real) {
                    return Err(FsError::StaleHandle);
                }
            }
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
        if links != 0 {
            node.origin_links
                .store(links, core::sync::atomic::Ordering::Relaxed);
        }
        if let Some(o) = dir_origin {
            fs.note_dir_origin(o, &node);
        }
        if fs.index.is_some() && type_ != FileType::Dir {
            if let Some(l) = node.snapshot().lowers.first() {
                if let Ok(m) = l.metadata() {
                    if m.nlinks > 1 {
                        fs.note_alias((m.dev, m.inode), &node);
                    }
                }
            }
        }
        let mut children = self.children.lock();
        // Another walk may have found it meanwhile: one node for one name.
        if let Some(c) = children.get(name).and_then(Weak::upgrade) {
            if !c.is_deleted() {
                return Ok(c);
            }
        }
        children.insert(name.to_string(), Arc::downgrade(&node));
        drop(children);
        fs.keep(&node);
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
    pub(super) fn merged(&self) -> Result<Vec<(String, FileType, usize)>> {
        self.check_dir()?;
        let fs = self.ovl_or()?;
        let me = self.snapshot();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        let layers = me.upper.iter().chain(me.lowers.iter());
        for dir in layers {
            let xwhiteouts = fs.has_xwhiteouts(dir);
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
                if xwhiteouts && type_ == FileType::File {
                    if let Ok(c) = dir.find(&name) {
                        if c.metadata().is_ok_and(|m| fs.is_xwhiteout(&c, &m)) {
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
        // `ovl_whiteout`: with an index, every whiteout is a link to one,
        // kept there; a filesystem that will not link it gets its own.
        if let Some(index) = &fs.index {
            let shared = match index.find(SHARED_WHITEOUT) {
                Ok(w) => Some(w),
                Err(_) => index
                    .create2(SHARED_WHITEOUT, FileType::CharDevice, 0, 0)
                    .ok()
                    .inspect(|w| {
                        if let Ok(mut m) = w.metadata() {
                            m.uid = fs.owner.0;
                            m.gid = fs.owner.1;
                            let _ = w.set_metadata(&m);
                        }
                    }),
            };
            if let Some(w) = shared {
                if upper_dir.link(name, &w).is_ok() {
                    crate::fs::dcache_invalidate_name(upper_dir, name);
                    return Ok(());
                }
            }
        }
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
    pub(super) fn remove_whiteout(upper_dir: &Arc<dyn INode>, name: &str) -> Result<bool> {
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
    /// The links of origin `o` of this object (whose upper object is `u`),
    /// asked once: 1 when it cannot be found.
    fn origin_links(&self, u: &Arc<dyn INode>, real: &Real, o: (usize, usize)) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        let known = self.origin_links.load(Relaxed);
        if known != 0 {
            return known;
        }
        let n = origin_nlinks(u, real, o);
        self.origin_links.store(n, Relaxed);
        n
    }

    fn map_numbers(&self, fs: &OvlFs, m: &mut Metadata, real: &Real) {
        // `ovl_getattr`: a copy of a lower hard link that is not in the
        // index keeps its own number: the other names of its origin were
        // copied up apart, and each copy is another object.
        let origin = match &real.upper {
            Some(u) if self.type_ != FileType::Dir && !real.index_only && real.origin.is_some() => {
                real.origin
                    .filter(|o| self.origin_links(u, real, *o) <= 1 || fs.nlink_offset(u).is_some())
            }
            _ => real.origin,
        };
        if fs.samefs {
            m.dev = fs.dev;
            if let Some((_, ino)) = origin {
                m.inode = ino;
            }
            return;
        }
        let (dev, ino) = origin.unwrap_or((m.dev, m.inode));
        if let Some((d, i)) = fs.xino_numbers(dev, ino) {
            m.dev = d;
            m.inode = i;
        } else if self.type_ == FileType::Dir {
            m.dev = fs.dev;
            m.inode = self.id;
        } else {
            m.dev = fs.pseudo_dev(dev);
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
            if real.lost {
                return Err(FsError::EntryNotFound);
            }
            match (&real.data, &real.upper) {
                (Some(d), _) => (d.clone(), true),
                (None, Some(u)) => (u.clone(), false),
                (None, None) => (real.lowers[0].clone(), true),
            }
        };
        let atime = if lower { AtimeMode::Never } else { atime };
        top.read_at_atime(offset, buf, atime)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        if self.prot() & 0x10 != 0 {
            return Err(FsError::NotPermitted);
        }
        self.upper_for_data()?.write_at(offset, buf)
    }

    fn write_at_dense(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.upper_for_data()?.write_at_dense(offset, buf)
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
        // `ovl_getattr`: a metacopy file has the blocks of its data.
        if let Some(d) = &real.data {
            m.blocks = d.metadata()?.blocks;
        } else if real.lost {
            // What it would take, as `ovl_getattr` guesses before the
            // data is looked up.
            m.blocks = m.size.div_ceil(512);
        }
        let real_numbers = (m.dev, m.inode);
        self.map_numbers(&fs, &mut m, &real);
        fs.note_shown((m.dev, m.inode), real_numbers);
        if fs.nfs_export {
            fs.note_exported(m.inode, &self.arc());
        }
        // `ovl_getattr`: a merged directory counts one link, as it cannot
        // know how many its layers add up to.
        if self.type_ == FileType::Dir && real.upper.is_some() && !real.lowers.is_empty() {
            m.nlinks = 1;
        }
        // `ovl_get_nlink`: an indexed hard link counts what the overlay
        // says it has.
        if self.type_ != FileType::Dir && fs.index.is_some() {
            if let Some(u) = &real.upper {
                if fs.nlink_offset(u).is_some() {
                    m.nlinks = fs.overlay_nlink(u)?;
                }
            }
        }
        Ok(m)
    }

    /// `ovl_setattr`. A change of the access time alone of an object that
    /// is not copied up is not made (`ovl_update_time` touches only an upper
    /// one): reading a lower directory must not copy it up.
    fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        // `notify_change`: nothing of an immutable or append-only object
        // changes (its upper copy does not have the flags to refuse).
        if self.prot() != 0 {
            let now = self.metadata()?;
            if (now.mode, now.uid, now.gid) != (metadata.mode, metadata.uid, metadata.gid) {
                return Err(FsError::NotPermitted);
            }
        }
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

    fn write_direct(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.upper_for_data()?.write_direct(offset, buf)
    }

    fn privs_to_kill(&self) -> bool {
        self.top().privs_to_kill()
    }

    fn resize(&self, len: usize) -> Result<()> {
        // `do_truncate`: nothing of an immutable or append-only file (its
        // upper copy does not have the flags to refuse).
        if self.prot() != 0 {
            return Err(FsError::NotPermitted);
        }
        if self.type_ != FileType::File {
            return self.top().resize(len);
        }
        self.upper_for_data()?.resize(len)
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
        // `may_create`: nothing new in an immutable directory.
        if self.prot() & 0x10 != 0 {
            return Err(FsError::NotPermitted);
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
                index_only: false,
                redirect: None,
                data: None,
                lost: false,
            },
        );
        self.children
            .lock()
            .insert(name.to_string(), Arc::downgrade(&node));
        if let Some(fs) = self.ovl() {
            fs.keep(&node);
        }
        Ok(node)
    }

    fn create(&self, name: &str, type_: FileType, mode: u32) -> Result<Arc<dyn INode>> {
        self.create2(name, type_, mode, 0)
    }

    fn link(&self, name: &str, other: &Arc<dyn INode>) -> Result<()> {
        self.check_dir()?;
        let other = self.same_overlay(other)?;
        let fs = self.writable()?;
        if self.child(name).is_ok() {
            return Err(FsError::EntryExist);
        }
        // `may_create`, `vfs_link`: no new name in an immutable directory,
        // none for an immutable or append-only object.
        if self.prot() & 0x10 != 0 || other.prot() != 0 {
            return Err(FsError::NotPermitted);
        }
        other.copy_up()?;
        let target = other.upper().ok_or(FsError::EntryNotFound)?;
        // `ovl_set_link_redirect`: a metacopy file linked elsewhere says
        // where its data is from its root.
        if other.snapshot().data.is_some() {
            let r = other.lower_path();
            fs.set_mark(&target, "redirect", r.as_bytes())?;
            other.real.lock().redirect = Some(r);
        }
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
        // `may_delete`: an append-only or immutable directory keeps its
        // names, and such a name stays, before anything else is asked.
        if [self.fs_flags(), child.fs_flags()]
            .iter()
            .any(|f| f.unwrap_or(0) & KEEPS_NAMES != 0)
        {
            return Err(FsError::NotPermitted);
        }
        if child.type_ == FileType::Dir && !child.is_empty_dir()? {
            return Err(FsError::DirNotEmpty);
        }
        let upper = self.upper_for_change()?;
        child.index_up()?;
        let whiteout = self.lower_positive(name)?;
        let index_only = child.snapshot().index_only;
        match child.upper() {
            // A name of an indexed hard link that is only in the lower
            // layer: the overlay counts one link less (`ovl_nlink_end`).
            Some(cu) if index_only => Self::one_link_less(&fs, &cu)?,
            Some(cu) => {
                // `ovl_do_remove`: the upper name must still be the object
                // the overlay knows.
                if upper.find(name).ok().and_then(|f| f.node_identity()) != cu.node_identity() {
                    return Err(FsError::StaleHandle);
                }
                if child.type_ == FileType::Dir {
                    Self::clear_whiteouts(&cu)?;
                }
                upper.unlink(name)?;
                crate::fs::dcache_invalidate_name(&upper, name);
            }
            None => {}
        }
        if whiteout {
            self.make_whiteout(&fs, &upper, name)?;
        }
        Self::index_cleanup(&fs, &child)?;
        child.real.lock().deleted = true;
        fs.unkeep(&child);
        self.forget_child(name);
        Ok(())
    }

    fn move_(&self, old_name: &str, target: &Arc<dyn INode>, new_name: &str) -> Result<()> {
        self.check_dir()?;
        let target = self.same_overlay(target)?;
        target.check_dir()?;
        let fs = self.writable()?;
        let src = self.child(old_name)?;
        let dst_flags = target.child(new_name).ok().and_then(|d| d.fs_flags());
        if [
            self.fs_flags(),
            target.fs_flags(),
            src.fs_flags(),
            dst_flags,
        ]
        .iter()
        .any(|f| f.unwrap_or(0) & KEEPS_NAMES != 0)
        {
            return Err(FsError::NotPermitted);
        }
        let dst = target.child(new_name).ok();
        if let Some(dst) = &dst {
            if Arc::ptr_eq(dst, &src) {
                return Ok(());
            }
        }
        let src_dir = src.type_ == FileType::Dir;
        // `ovl_can_move`: without `redirect_dir`, a directory with anything
        // in a lower layer stays where it is.
        let merged_src = src_dir && !src.snapshot().lowers.is_empty();
        if merged_src && !fs.redirect.makes() {
            return Err(FsError::NotSameFs);
        }
        // `ovl_set_redirect`: where its lower contents are, said before it
        // moves; one already absolute, or one in the same directory, stays.
        let samedir = core::ptr::eq(self, &*target);
        let redirect = match src.snapshot().redirect {
            _ if !merged_src => None,
            Some(r) if samedir || r.starts_with('/') => Some(r),
            _ if samedir => Some(old_name.to_string()),
            _ => Some(src.lower_path()),
        };
        if let Some(dst) = &dst {
            match (src_dir, dst.type_ == FileType::Dir) {
                (true, false) => return Err(FsError::NotDir),
                (false, true) => return Err(FsError::IsDir),
                (true, true) if !dst.is_empty_dir()? => return Err(FsError::DirNotEmpty),
                _ => {}
            }
        }
        src.copy_up()?;
        // A metacopy file says where its data is too; a hard link's name
        // is no place to say it from (`ovl_set_redirect`).
        let redirect = match redirect {
            None if !src_dir && src.snapshot().data.is_some() => {
                let linked = src
                    .upper()
                    .is_some_and(|u| u.metadata().is_ok_and(|m| m.nlinks > 1));
                Some(match src.snapshot().redirect {
                    Some(r) if r.starts_with('/') || (samedir && !linked) => r,
                    _ if samedir && !linked => old_name.to_string(),
                    _ => src.lower_path(),
                })
            }
            r => r,
        };
        let from = self.upper_for_change()?;
        let to = target.upper_for_change()?;
        // A lower hard link renamed over counts its links in its index
        // entry from now on.
        if let Some(d) = dst.as_ref().filter(|d| d.type_ != FileType::Dir) {
            d.index_up()?;
        }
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
        let mark = src_dir
            && !merged_src
            && !src.snapshot().opaque
            && !target.snapshot().lowers.is_empty();
        if let (Some(r), Some(u)) = (&redirect, src.upper()) {
            fs.set_mark(&u, "redirect", r.as_bytes())?;
        }
        if mark {
            if let Some(u) = src.upper() {
                fs.set_opaque(&u).map_err(|e| match e {
                    FsError::OpNotSupported | FsError::NotSupported => FsError::NotSameFs,
                    e => e,
                })?;
            }
        }
        from.move_(old_name, &to, new_name)?;
        // `ovl_rename`: an entry with an origin makes its new directory
        // impure.
        if src.snapshot().origin.is_some() && !Arc::ptr_eq(&from, &to) {
            let _ = fs.set_impure(&to);
        }
        crate::fs::dcache_invalidate_name(&from, old_name);
        crate::fs::dcache_invalidate_name(&to, new_name);
        if old_whiteout {
            self.make_whiteout(&fs, &from, old_name)?;
        }
        if mark {
            src.real.lock().opaque = true;
        }
        if redirect.is_some() {
            src.real.lock().redirect = redirect;
        }
        if let Some(dst) = &dst {
            let r = dst.snapshot();
            if let (true, Some(e)) = (r.index_only, &r.upper) {
                Self::one_link_less(&fs, e)?;
            }
            Self::index_cleanup(&fs, dst)?;
            dst.real.lock().deleted = true;
            fs.unkeep(dst);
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
        let fs = self.writable()?;
        let a = self.child(name)?;
        let b = target.child(target_name)?;
        let samedir = core::ptr::eq(self, &*target);
        let mut redirects = Vec::new();
        for (n, old) in [(&a, name), (&b, target_name)] {
            if n.type_ == FileType::Dir && !n.snapshot().lowers.is_empty() {
                if !fs.redirect.makes() {
                    return Err(FsError::NotSameFs);
                }
                let r = match n.snapshot().redirect {
                    Some(r) if samedir || r.starts_with('/') => r,
                    _ if samedir => old.to_string(),
                    _ => n.lower_path(),
                };
                redirects.push((n.clone(), r));
            }
        }
        a.copy_up()?;
        b.copy_up()?;
        for (n, r) in &redirects {
            if let Some(u) = n.upper() {
                fs.set_mark(&u, "redirect", r.as_bytes())?;
            }
        }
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
        match self.upper_for_data() {
            Ok(u) => u.preallocate(offset, len),
            Err(e) => Some(Err(e)),
        }
    }

    fn grow(&self, len: usize) -> Option<Result<()>> {
        match self.upper_for_data() {
            Ok(u) => u.grow(len),
            Err(e) => Some(Err(e)),
        }
    }

    fn birth_time(&self) -> Option<Timespec> {
        self.top().birth_time()
    }

    /// `ovl_fileattr_get`: an upper object's flags, with the immutable and
    /// append-only ones it keeps in `<prefix>protattr`.
    fn fs_flags(&self) -> Option<u32> {
        let upper = self.upper();
        let Some(u) = upper else {
            return self.top().fs_flags();
        };
        let prot = self.ovl().map_or(0, |fs| fs.prot_flags(&u));
        match u.fs_flags() {
            Some(f) => Some(f | prot),
            None if prot != 0 => Some(prot),
            None => None,
        }
    }

    /// `ovl_fileattr_set`: the immutable and append-only flags go to
    /// `<prefix>protattr` (the upper object itself must stay changeable).
    fn set_fs_flags(&self, flags: u32) -> Option<Result<()>> {
        let fs = match self.writable() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        let u = match self.upper_for_change() {
            Ok(u) => u,
            Err(e) => return Some(Err(e)),
        };
        let done = u.set_fs_flags(flags & !PROT_FLAGS)?;
        Some(done.and_then(|()| fs.set_prot_flags(&u, flags & PROT_FLAGS)))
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
        self.data_or_top().mmap(area)
    }

    fn seek_data_hole(&self, data: bool, offset: usize) -> Option<Option<usize>> {
        self.data_or_top().seek_data_hole(data, offset)
    }

    fn punch_hole(&self, offset: usize, len: usize) -> Option<Result<()>> {
        match self.upper_for_data() {
            Ok(u) => u.punch_hole(offset, len),
            Err(e) => Some(Err(e)),
        }
    }

    /// The upper object's attributes, or the lower one's until it is
    /// copied up. The overlay's own (`<prefix>*`) are not shown; one of that
    /// name set through it is kept escaped, as `<prefix>overlay.*`, and
    /// shown by its name (`ovl_xattr_get`, `ovl_listxattr`).
    /// The upper object's, or the lower one's until it is copied up, as
    /// [`Self::xattr`] answers; an overlay gone is one that answers, with
    /// its error.
    fn keeps_xattrs(&self) -> bool {
        self.ovl_or().is_err() || self.top().keeps_xattrs()
    }

    fn xattr(&self, call: XattrCall<'_>) -> Option<Result<XattrOut>> {
        let fs = match self.ovl_or() {
            Ok(fs) => fs,
            Err(e) => return Some(Err(e)),
        };
        // `xattr_permission`: an immutable or append-only object keeps
        // its attributes.
        if matches!(call, XattrCall::Set { .. } | XattrCall::Remove(_)) && self.prot() != 0 {
            return Some(Err(FsError::NotPermitted));
        }
        let escaped = match call {
            XattrCall::Get(name) | XattrCall::Remove(name) | XattrCall::Set { name, .. } => {
                fs.escape_xattr(name)
            }
            XattrCall::List => None,
        };
        let call = match (call, escaped.as_deref()) {
            (XattrCall::Get(_), Some(e)) => XattrCall::Get(e),
            (XattrCall::Remove(_), Some(e)) => XattrCall::Remove(e),
            (XattrCall::Set { value, flags, .. }, Some(e)) => XattrCall::Set {
                name: e,
                value,
                flags,
            },
            (c, _) => c,
        };
        match call {
            XattrCall::Get(_) => self.top().xattr(call),
            XattrCall::List => match self.top().xattr(call)? {
                Ok(XattrOut::Names(names)) => {
                    let mut out = Vec::with_capacity(names.len());
                    for n in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
                        match core::str::from_utf8(n).map(|s| fs.shown_xattr(s)) {
                            Ok(Some(shown)) => out.extend_from_slice(shown.as_bytes()),
                            Ok(None) => continue,
                            Err(_) => out.extend_from_slice(n),
                        }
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

    /// `ovl_export_operations`, with `nfs_export=on` only.
    fn find_by_ino(&self, ino: usize) -> Option<Result<Arc<dyn INode>>> {
        let fs = self.ovl()?;
        if !fs.nfs_export {
            return None;
        }
        Some(fs.exported(ino))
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
        // `ovl_iterate_real`: in an impure directory some entries have the
        // numbers of their origin, which only a lookup tells.
        let impure = self.upper().filter(|u| fs.get_mark(u, "impure").is_some());
        let mut any_origin = false;
        for (name, type_, ino) in merged {
            // What a lookup made of it already says; otherwise what its
            // layer says, unless numbers are the overlay's own.
            let inode = match self.cached_child(&name) {
                Some(c) if impure.is_some() => {
                    any_origin |= c.snapshot().origin.is_some();
                    c.metadata()?.inode
                }
                Some(c) => c.metadata()?.inode,
                None if impure.is_some() => {
                    let c = self.child(&name)?;
                    any_origin |= c.snapshot().origin.is_some();
                    c.metadata()?.inode
                }
                None if fs.samefs || type_ != FileType::Dir => ino,
                None => self.child(&name)?.id,
            };
            out.push(ListedEntry { inode, type_, name });
        }
        // `ovl_dir_read_impure`: nothing in it has an origin any more.
        if let Some(u) = impure.filter(|_| !any_origin && fs.writable()) {
            fs.clear_mark(&u, "impure");
        }
        Ok(Arc::new(out))
    }
}
