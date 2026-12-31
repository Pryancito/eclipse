//! Copy-up (`fs/overlayfs/copy_up.c`): the upper copy of a lower object,
//! made before anything changes it.
//!
//! Its directory is copied up first, all the way up. A directory is made in
//! its place in the upper layer at once. Anything else is made in
//! `<workdir>/work` under a scratch name, given its data, attributes and
//! owner there, and only then moved to its name: a copy that stops half way
//! is never what the name shows.

use super::node::Real;
use super::*;

/// What copy-up reads and writes at a time.
const CHUNK: usize = 32 * 1024;

/// Copy the data of `from` to `to` (both regular files), keeping holes
/// where `from` can say where they are.
fn copy_data(from: &Arc<dyn INode>, to: &Arc<dyn INode>, size: usize) -> Result<()> {
    let mut buf = alloc::vec![0u8; CHUNK.min(size.max(1))];
    let mut pos = 0;
    while pos < size {
        // The next data from here, where the filesystem knows its holes.
        let (start, end) = match from.seek_data_hole(true, pos) {
            Some(Some(d)) => {
                let h = match from.seek_data_hole(false, d) {
                    Some(Some(h)) => h,
                    _ => size,
                };
                (d, h.min(size))
            }
            Some(None) => break,
            None => (pos, size),
        };
        // A filesystem whose answers do not move us forward (data before
        // `pos`, a hole right at the data) is copied densely from here on:
        // a copy-up that loops never ends.
        let (start, end) = if start < pos || end <= start {
            (pos, size)
        } else {
            (start, end)
        };
        let mut at = start;
        while at < end {
            let want = buf.len().min(end - at);
            let n = from.read_at_atime(at, &mut buf[..want], rcore_fs::vfs::AtimeMode::Never)?;
            if n == 0 {
                break;
            }
            let mut done = 0;
            while done < n {
                let w = to.write_at_dense(at + done, &buf[done..n])?;
                if w == 0 {
                    return Err(FsError::NoDeviceSpace);
                }
                done += w;
            }
            at += n;
        }
        pos = end.max(at);
    }
    // A hole at the end is length, not data.
    if to.metadata()?.size != size {
        to.resize(size)?;
    }
    Ok(())
}

/// A metacopy upper file (`metacopy=on`): as long as its data, holding
/// none of it, and marked.
fn make_metacopy(fs: &OvlFs, to: &Arc<dyn INode>, size: usize) -> Result<()> {
    to.resize(size)?;
    fs.set_mark(to, "metacopy", b"")
}

/// Copy the attributes of `from` that are not the overlay's own.
fn copy_xattrs(fs: &OvlFs, from: &Arc<dyn INode>, to: &Arc<dyn INode>) -> Result<()> {
    let names = match from.xattr(XattrCall::List) {
        Some(Ok(XattrOut::Names(n))) => n,
        _ => return Ok(()),
    };
    for raw in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        let Ok(name) = core::str::from_utf8(raw) else {
            continue;
        };
        if fs.own_xattr(name) {
            continue;
        }
        if let Some(Ok(XattrOut::Value(v))) = from.xattr(XattrCall::Get(name)) {
            match to.xattr(XattrCall::Set {
                name,
                value: &v,
                flags: 0,
            }) {
                Some(Err(FsError::NotSupported | FsError::OpNotSupported)) | None => {}
                Some(Err(e)) => return Err(e),
                Some(Ok(_)) => {}
            }
        }
    }
    Ok(())
}

/// Owner, mode and times of `m` on `to`.
fn copy_attrs(m: &Metadata, to: &Arc<dyn INode>) -> Result<()> {
    let mut now = to.metadata()?;
    now.mode = m.mode;
    now.uid = m.uid;
    now.gid = m.gid;
    now.atime = m.atime;
    now.mtime = m.mtime;
    to.set_metadata(&now)
}

/// The index entry of lower hard link `lower` (`index=on`), made if it is
/// not there yet: a copy of it (or a metacopy one) that counts its links.
fn index_entry_made(
    fs: &Arc<OvlFs>,
    lower: &Arc<dyn INode>,
    m: &Metadata,
    data: Option<&Arc<dyn INode>>,
    meta: bool,
) -> Result<Arc<dyn INode>> {
    let index = fs.index.clone().ok_or(FsError::EntryNotFound)?;
    let origin = (m.dev, m.inode);
    Ok(match fs.index_entry(origin) {
        Some(e) => e,
        None => {
            let ix = fs.index_name(origin);
            let place = index.clone();
            let tmp = fs.tmp_name();
            let t = place.create2(&tmp, m.type_, m.mode as u32, m.rdev)?;
            let filled = (|| {
                if m.type_ == FileType::File {
                    if meta {
                        make_metacopy(fs, &t, m.size)?;
                    } else {
                        copy_data(data.unwrap_or(lower), &t, m.size)?;
                    }
                }
                copy_xattrs(fs, lower, &t)?;
                fs.set_origin_mark(&t, origin)?;
                copy_attrs(m, &t)?;
                place.move_(&tmp, &index, &ix)
            })();
            if let Err(e) = filled {
                let _ = place.unlink(&tmp);
                return Err(e);
            }
            let e = index.find(&ix)?;
            // The overlay counts the lower links; the index holds one.
            fs.set_nlink(&e, m.nlinks)?;
            e
        }
    })
}

impl OvlNode {
    /// Copy-up of a lower hard link with `index=on`: its index entry is
    /// made if it is the first of its names, and linked at `name` in `dir`.
    #[allow(clippy::too_many_arguments)]
    fn copy_up_indexed(
        &self,
        fs: &Arc<OvlFs>,
        dir: &Arc<dyn INode>,
        name: &str,
        lower: &Arc<dyn INode>,
        m: &Metadata,
        data: Option<Arc<dyn INode>>,
        meta: bool,
    ) -> Result<()> {
        let origin = (m.dev, m.inode);
        let entry = index_entry_made(fs, lower, m, data.as_ref(), meta)?;
        // An entry there already says by itself whether it has its data.
        let data = if fs.get_mark(&entry, "metacopy").is_some() {
            Some(data.unwrap_or_else(|| lower.clone()))
        } else {
            None
        };
        let counted = fs.overlay_nlink(&entry)?;
        Self::remove_whiteout(dir, name)?;
        dir.link(name, &entry)?;
        crate::fs::dcache_invalidate_name(dir, name);
        // A name more in the upper layer, none more in the overlay.
        fs.set_nlink(&entry, counted)?;
        fs.set_impure(dir)?;
        let made = dir.find(name).unwrap_or(entry.clone());
        fs.set_origin(made.node_identity(), origin);
        // The other names of it now read and write the copy too.
        for other in fs.aliases_of(origin, self) {
            let mut r = other.real.lock();
            if r.upper.is_none() {
                r.upper = Some(entry.clone());
                r.origin = Some(origin);
                r.index_only = true;
                r.data = data.clone();
            }
        }
        let mut r = self.real.lock();
        r.upper = Some(made);
        r.origin = Some(origin);
        r.index_only = false;
        if data.is_none() {
            r.lowers.clear();
        }
        r.data = data;
        Ok(())
    }

    /// `ovl_nlink_end` for a name of an indexed hard link that is only in
    /// the lower layer: the overlay counts one link less, never fewer than
    /// the names the upper layer holds (the lower layer may have gained
    /// links meanwhile).
    pub(super) fn one_link_less(fs: &OvlFs, entry: &Arc<dyn INode>) -> Result<()> {
        let n = fs.overlay_nlink(entry)?;
        let named = entry.metadata()?.nlinks.saturating_sub(1);
        fs.set_nlink(entry, n.saturating_sub(1).max(named))
    }

    /// `ovl_cleanup_index`: the last name of an indexed hard link is gone;
    /// its index entry becomes a whiteout.
    pub(super) fn index_cleanup(fs: &OvlFs, gone: &OvlNode) -> Result<()> {
        if let (Some(origin), true) = (gone.snapshot().origin, fs.index.is_some()) {
            if let Some(e) = fs
                .index_entry(origin)
                .filter(|e| fs.nlink_offset(e).is_some())
            {
                if fs.overlay_nlink(&e)? == 0 {
                    fs.whiteout_index(origin)?;
                }
            }
        }
        Ok(())
    }

    /// `ovl_nlink_start`: before a name of a lower hard link goes with
    /// `index=on`, its index entry is made (with no name in the upper layer
    /// yet), so that the overlay's count of its links has a place.
    pub(super) fn index_up(&self) -> Result<()> {
        let fs = self.ovl().ok_or(FsError::EntryNotFound)?;
        if fs.index.is_none() || self.type_ == FileType::Dir {
            return Ok(());
        }
        let _copying = self.copying.lock();
        let real = self.snapshot();
        if real.upper.is_some() {
            return Ok(());
        }
        let Some(lower) = real.lowers.first().cloned() else {
            return Ok(());
        };
        let m = lower.metadata()?;
        if m.nlinks <= 1 {
            return Ok(());
        }
        let origin = (m.dev, m.inode);
        let entry = index_entry_made(&fs, &lower, &m, real.data.as_ref(), fs.metacopy)?;
        let data = if fs.get_mark(&entry, "metacopy").is_some() {
            Some(real.data.clone().unwrap_or(lower))
        } else {
            None
        };
        for other in fs
            .aliases_of(origin, self)
            .iter()
            .map(|o| &**o)
            .chain([self])
        {
            let mut r = other.real.lock();
            if r.upper.is_none() {
                r.upper = Some(entry.clone());
                r.origin = Some(origin);
                r.index_only = true;
                r.data = data.clone();
            }
        }
        Ok(())
    }

    /// Give this object an upper copy with its data: one that holds only
    /// metadata gets its data now (`ovl_copy_up_meta_inode_data`).
    pub(super) fn copy_up_data(&self) -> Result<()> {
        self.copy_up_as(false)?;
        let Some(data) = self.snapshot().data else {
            return Ok(());
        };
        let fs = self.ovl().ok_or(FsError::EntryNotFound)?;
        let _copying = self.copying.lock();
        let real = self.snapshot();
        let Some(upper) = real.upper.clone().filter(|_| real.data.is_some()) else {
            return Ok(());
        };
        if fs.get_mark(&upper, "metacopy").is_some() {
            let size = upper.metadata()?.size;
            copy_data(&data, &upper, size)?;
            fs.clear_mark(&upper, "metacopy");
        }
        let id = upper.node_identity();
        if let Some(origin) = real.origin {
            for other in fs.aliases_of(origin, self) {
                let mut r = other.real.lock();
                if r.upper.as_ref().and_then(|u| u.node_identity()) == id {
                    r.data = None;
                }
            }
        }
        self.real.lock().data = None;
        Ok(())
    }

    /// Give this object an upper copy, if it has none yet: with
    /// `metacopy=on`, a regular file's holds only its metadata.
    /// `ovl_connect_layer`, before a handle of a lower directory is made
    /// with `nfs_export=on`: a handle of it is found again by walking up
    /// its lower ancestors to one the index knows or the root, so the
    /// topmost of them below an upper directory the index does not know
    /// is copied up (and so indexed).
    pub(super) fn connect_for_handle(&self) -> Result<()> {
        let fs = self.ovl_or()?;
        let real = self.snapshot();
        if !fs.nfs_export
            || fs.upper.is_none()
            || self.type_ != FileType::Dir
            || real.upper.is_some()
            || real.lowers.is_empty()
        {
            return Ok(());
        }
        // An upper directory the index knows: one this overlay copied up,
        // not one made in the upper layer beside a lower one.
        let indexed = |n: &OvlNode| n.upper().is_some_and(|u| fs.is_indexed_dir(&u));
        // The lower layer (counted from 1, topmost first) of a node's top
        // lower object.
        let roots = fs.root.snapshot().lowers;
        let layer_of = |n: &OvlNode| {
            n.snapshot().lowers.first().and_then(|l| {
                roots
                    .iter()
                    .position(|r| super::is_under(l, r))
                    .map(|k| k + 1)
            })
        };
        // `ovl_connectable_layer`: the lowest layer from which the overlay
        // can find a node again: any from the root, none from an upper
        // directory the index does not know.
        let connectable = |n: &OvlNode| {
            if n.place.lock().parent.is_none() {
                usize::MAX
            } else if n.upper().is_some() && !indexed(n) {
                0
            } else {
                layer_of(n).unwrap_or(0)
            }
        };
        let Some(origin_layer) = layer_of(self) else {
            return Ok(());
        };
        // `ovl_connect_layer`: copy up the topmost ancestor that its own
        // parent cannot lead to in the directory's layer.
        let mut next = self.arc();
        loop {
            let parent = match next.place.lock().parent.clone() {
                Some(p) => p,
                None => return Ok(()),
            };
            if connectable(&parent) < origin_layer {
                return next.copy_up();
            }
            if parent.place.lock().parent.is_none() || indexed(&parent) {
                return Ok(());
            }
            next = parent;
        }
    }

    pub(super) fn copy_up(&self) -> Result<()> {
        self.copy_up_as(true)
    }

    fn copy_up_as(&self, meta_ok: bool) -> Result<()> {
        if self.upper().is_some() && !self.snapshot().index_only {
            return Ok(());
        }
        let fs = self.ovl().ok_or(FsError::EntryNotFound)?;
        if !fs.writable() {
            return Err(FsError::ReadOnly);
        }
        let _copying = self.copying.lock();
        let real: Real = self.snapshot();
        if real.upper.is_some() && !real.index_only {
            return Ok(());
        }
        // A metacopy file whose data is not there has nothing to copy.
        if real.deleted || real.lost {
            return Err(FsError::EntryNotFound);
        }
        // The root always has an upper directory when there is one.
        let parent = self.parent().ok_or(FsError::EntryNotFound)?;
        parent.copy_up()?;
        let dir = parent.upper().ok_or(FsError::EntryNotFound)?;
        let name = self.name();
        let lower = real.lowers.first().cloned().ok_or(FsError::EntryNotFound)?;
        let m = lower.metadata()?;
        // `ovl_need_meta_copy_up`
        let meta = meta_ok && fs.metacopy && m.type_ == FileType::File;
        let data = real.data.clone();
        // `index=on`: a lower hard link is copied up once, into the index,
        // and each of its names is a link to that copy (`ovl_link_up`).
        if m.type_ != FileType::Dir && m.nlinks > 1 && fs.index.is_some() {
            return self.copy_up_indexed(&fs, &dir, &name, &lower, &m, data, meta);
        }
        let made = match m.type_ {
            FileType::Dir => {
                let d = dir.create(&name, FileType::Dir, m.mode as u32)?;
                copy_xattrs(&fs, &lower, &d)?;
                fs.set_origin_mark(&d, (m.dev, m.inode))?;
                copy_attrs(&m, &d)?;
                if fs.nfs_export {
                    fs.note_indexed_dir(&d);
                }
                d
            }
            type_ => {
                // With an index, scratch copies are made in it (`work` is
                // not needed then).
                let (place, tmp) = match fs.index.as_ref().or(fs.work.as_ref()) {
                    Some(w) => (w.clone(), fs.tmp_name()),
                    None => (dir.clone(), name.clone()),
                };
                let t = place.create2(&tmp, type_, m.mode as u32, m.rdev)?;
                let filled = (|| {
                    match type_ {
                        FileType::File if meta => make_metacopy(&fs, &t, m.size)?,
                        FileType::File => copy_data(data.as_ref().unwrap_or(&lower), &t, m.size)?,
                        FileType::SymLink => {
                            let mut target = alloc::vec![0u8; m.size.max(1)];
                            let n = lower.read_at_atime(
                                0,
                                &mut target,
                                rcore_fs::vfs::AtimeMode::Never,
                            )?;
                            t.write_at(0, &target[..n])?;
                        }
                        _ => {}
                    }
                    copy_xattrs(&fs, &lower, &t)?;
                    fs.set_origin_mark(&t, (m.dev, m.inode))?;
                    copy_attrs(&m, &t)
                })();
                if let Err(e) = filled {
                    let _ = place.unlink(&tmp);
                    return Err(e);
                }
                if !Arc::ptr_eq(&place, &dir) {
                    if let Err(e) = place.move_(&tmp, &dir, &name) {
                        let _ = place.unlink(&tmp);
                        return Err(e);
                    }
                }
                t
            }
        };
        crate::fs::dcache_invalidate_name(&dir, &name);
        // `ovl_copy_up_inode` ends with the parent marked: it now holds an
        // entry whose numbers are its origin's.
        fs.set_impure(&dir)?;
        // `ovl_copy_fileattr`: the inode flags go last, when the copy is in
        // place (an immutable scratch copy would not move).
        // The immutable and append-only ones are only said
        // (`ovl_set_protattr`): the copy must take its marks and names.
        if let Some(flags) = lower.fs_flags().filter(|&f| f != 0) {
            let real = flags & !super::node::PROT_FLAGS;
            if real != 0 {
                if let Some(Err(e)) = made.set_fs_flags(real) {
                    if !matches!(e, FsError::NotSupported | FsError::OpNotSupported) {
                        return Err(e);
                    }
                }
            }
            fs.set_prot_flags(&made, flags & super::node::PROT_FLAGS)?;
        }
        // The copy is found by the upper lookup of the name from now on,
        // which hands back the layer's own inode: that one, not `made`
        // (which may be the scratch one), is what is kept.
        let made = dir.find(&name).unwrap_or(made);
        fs.alias_id(
            made.node_identity(),
            self.node_identity().map_or(0, |(_, id)| id),
        );
        fs.set_origin(made.node_identity(), (m.dev, m.inode));
        let mut r = self.real.lock();
        r.upper = Some(made);
        r.origin = Some((m.dev, m.inode));
        if meta {
            r.data = Some(data.unwrap_or(lower));
        } else if m.type_ != FileType::Dir {
            r.lowers.clear();
            r.data = None;
        }
        Ok(())
    }
}
