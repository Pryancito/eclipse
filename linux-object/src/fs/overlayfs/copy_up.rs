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

impl OvlNode {
    /// Give this object an upper copy, if it has none yet.
    pub(super) fn copy_up(&self) -> Result<()> {
        if self.upper().is_some() {
            return Ok(());
        }
        let fs = self.ovl().ok_or(FsError::EntryNotFound)?;
        if !fs.writable() {
            return Err(FsError::ReadOnly);
        }
        let _copying = self.copying.lock();
        let real: Real = self.snapshot();
        if real.upper.is_some() {
            return Ok(());
        }
        if real.deleted {
            return Err(FsError::EntryNotFound);
        }
        // The root always has an upper directory when there is one.
        let parent = self.parent().ok_or(FsError::EntryNotFound)?;
        parent.copy_up()?;
        let dir = parent.upper().ok_or(FsError::EntryNotFound)?;
        let name = self.name();
        let lower = real.lowers.first().cloned().ok_or(FsError::EntryNotFound)?;
        let m = lower.metadata()?;
        let made = match m.type_ {
            FileType::Dir => {
                let d = dir.create(&name, FileType::Dir, m.mode as u32)?;
                copy_xattrs(&fs, &lower, &d)?;
                copy_attrs(&m, &d)?;
                d
            }
            type_ => {
                let (place, tmp) = match &fs.work {
                    Some(w) => (w.clone(), fs.tmp_name()),
                    None => (dir.clone(), name.clone()),
                };
                let t = place.create2(&tmp, type_, m.mode as u32, m.rdev)?;
                let filled = (|| {
                    match type_ {
                        FileType::File => copy_data(&lower, &t, m.size)?,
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
        if m.type_ != FileType::Dir {
            r.lowers.clear();
        }
        Ok(())
    }
}
