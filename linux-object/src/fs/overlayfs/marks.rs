//! The overlay's own attributes on upper objects (`fs/overlayfs/namei.c`,
//! `util.c`), which make what it knows outlive a mount:
//!
//! - `origin`: the lower object an upper one was copied up from (or, for a
//!   merged directory, the lower directory it covers), as a file handle in
//!   the layout of `struct ovl_fb`. Its inode number is what the overlay
//!   shows for the upper one, before and after a remount.
//! - `impure`: an upper directory holds entries with an origin, so its
//!   listing has to say their numbers the way `stat` does.
//! - `uuid`: the overlay's own identity, kept in the upper root.
//!
//! The handle's file id is this kernel's own: the lower inode's number and
//! device (`OVL_FH_FID_TYPE`), which the lower filesystem can be asked for
//! again by number.

use super::*;

/// `OVL_FH_VERSION`, `OVL_FH_MAGIC`.
const FH_VERSION: u8 = 0;
const FH_MAGIC: u8 = 0xfb;
/// `OVL_FH_FLAG_ANY_ENDIAN`: the file id is little-endian on every CPU.
const FH_FLAG_ANY_ENDIAN: u8 = 1 << 1;
/// The type of the file id this kernel writes: number and device.
const FH_FID_TYPE: u8 = 0xe0;
/// `offsetof(struct ovl_fb, fid)`: version, magic, len, flags, type, uuid.
const FB_HEADER: usize = 5 + 16;

/// The handle of lower object `(dev, ino)` of a filesystem known as `uuid`.
pub(super) fn encode_origin(dev: usize, ino: usize, uuid: &[u8; 16]) -> Vec<u8> {
    let mut fb = Vec::with_capacity(FB_HEADER + 16);
    fb.extend_from_slice(&[FH_VERSION, FH_MAGIC, 0, FH_FLAG_ANY_ENDIAN, FH_FID_TYPE]);
    fb.extend_from_slice(uuid);
    fb.extend_from_slice(&(ino as u64).to_le_bytes());
    fb.extend_from_slice(&(dev as u64).to_le_bytes());
    fb[2] = fb.len() as u8;
    fb
}

/// The `(dev, ino)` an origin handle names, if it is one this kernel wrote
/// and it is whole (`ovl_check_fb_len`).
pub(super) fn decode_origin(fb: &[u8]) -> Option<(usize, usize)> {
    if fb.len() != FB_HEADER + 16
        || fb[0] != FH_VERSION
        || fb[1] != FH_MAGIC
        || fb[2] as usize != fb.len()
        || fb[4] != FH_FID_TYPE
    {
        return None;
    }
    let ino = u64::from_le_bytes(fb[FB_HEADER..FB_HEADER + 8].try_into().ok()?);
    let dev = u64::from_le_bytes(fb[FB_HEADER + 8..].try_into().ok()?);
    Some((dev as usize, ino as usize))
}

/// The hex name of the index entry of a handle (`ovl_get_index_name_fh`).
pub(super) fn hex_name(fb: &[u8]) -> String {
    let mut s = String::with_capacity(fb.len() * 2 + 2);
    // An index name is the `struct ovl_fh` one: three bytes of padding
    // before the `ovl_fb`.
    s.push_str("000000");
    for b in fb {
        s.push_str(&alloc::format!("{:02x}", b));
    }
    s
}

impl OvlFs {
    /// The value of the overlay's attribute `what` on `inode`, if it has one.
    pub(super) fn get_mark(&self, inode: &Arc<dyn INode>, what: &str) -> Option<Vec<u8>> {
        match inode.xattr(XattrCall::Get(&self.xattr_name(what))) {
            Some(Ok(XattrOut::Value(v))) => Some(v),
            _ => None,
        }
    }

    /// Give `inode` (of the upper layer) the overlay's attribute `what`. A
    /// layer that keeps no attributes is taken as it is, as Linux does with
    /// `ovl_check_setxattr` once it has found out.
    pub(super) fn set_mark(&self, inode: &Arc<dyn INode>, what: &str, value: &[u8]) -> Result<()> {
        match inode.xattr(XattrCall::Set {
            name: &self.xattr_name(what),
            value,
            flags: 0,
        }) {
            Some(Err(FsError::NotSupported | FsError::OpNotSupported)) | None => Ok(()),
            Some(Err(e)) => Err(e),
            Some(Ok(_)) => Ok(()),
        }
    }

    /// Take the overlay's attribute `what` off `inode`, if it is there.
    pub(super) fn clear_mark(&self, inode: &Arc<dyn INode>, what: &str) {
        let _ = inode.xattr(XattrCall::Remove(&self.xattr_name(what)));
    }

    /// Note on `upper` that it came from lower `(dev, ino)` (`ovl_set_origin`).
    pub(super) fn set_origin_mark(
        &self,
        upper: &Arc<dyn INode>,
        origin: (usize, usize),
    ) -> Result<()> {
        let fb = encode_origin(origin.0, origin.1, &self.lower_uuid);
        self.set_mark(upper, "origin", &fb)
    }

    /// What `upper` says it came from (`ovl_check_origin`).
    pub(super) fn origin_mark(&self, upper: &Arc<dyn INode>) -> Option<(usize, usize)> {
        decode_origin(&self.get_mark(upper, "origin")?)
    }

    /// Mark upper directory `dir` impure (`ovl_set_impure`), once.
    pub(super) fn set_impure(&self, dir: &Arc<dyn INode>) -> Result<()> {
        if self.get_mark(dir, "impure").is_some() {
            return Ok(());
        }
        self.set_mark(dir, "impure", b"y")
    }
}

impl OvlFs {
    /// The index entry name of lower object `(dev, ino)`.
    pub(super) fn index_name(&self, origin: (usize, usize)) -> String {
        hex_name(&encode_origin(origin.0, origin.1, &self.lower_uuid))
    }

    /// The index entry of lower hard link `(dev, ino)`, if it was copied up.
    pub(super) fn index_entry(&self, origin: (usize, usize)) -> Option<Arc<dyn INode>> {
        let e = self.index.as_ref()?.find(&self.index_name(origin)).ok()?;
        // A whiteout there: every name of it is gone.
        match e.metadata() {
            Ok(m) if is_whiteout(&m) => None,
            _ => Some(e),
        }
    }

    /// `trusted.overlay.nlink` of an indexed upper object: how many links
    /// the overlay counts beyond (or short of) the upper ones, as `U%+d`.
    pub(super) fn nlink_offset(&self, upper: &Arc<dyn INode>) -> Option<isize> {
        let v = self.get_mark(upper, "nlink")?;
        let s = core::str::from_utf8(&v).ok()?;
        s.strip_prefix('U')?.trim_start_matches('+').parse().ok()
    }

    /// Say that the overlay counts `nlink` links of indexed `upper`
    /// (`ovl_set_nlink_upper`).
    pub(super) fn set_nlink(&self, upper: &Arc<dyn INode>, nlink: usize) -> Result<()> {
        let real = upper.metadata()?.nlinks as isize;
        let v = alloc::format!("U{:+}", nlink as isize - real);
        self.set_mark(upper, "nlink", v.as_bytes())
    }

    /// The links the overlay counts of indexed `upper`.
    pub(super) fn overlay_nlink(&self, upper: &Arc<dyn INode>) -> Result<usize> {
        let real = upper.metadata()?.nlinks as isize;
        Ok((real + self.nlink_offset(upper).unwrap_or(0)).max(0) as usize)
    }
}

impl OvlFs {
    /// Note `node` as a name of lower hard link `origin`.
    pub(super) fn note_alias(&self, origin: (usize, usize), node: &Arc<OvlNode>) {
        let mut all = self.aliases.lock();
        let v = all.entry(origin).or_default();
        v.retain(|w| w.strong_count() > 0);
        v.push(Arc::downgrade(node));
    }

    /// The immutable (`i`) and append-only (`a`) flags `upper` keeps in
    /// `<prefix>protattr`.
    pub(super) fn prot_flags(&self, upper: &Arc<dyn INode>) -> u32 {
        self.get_mark(upper, "protattr").map_or(0, |v| {
            v.iter().fold(0, |f, c| match c {
                b'a' => f | 0x20,
                b'i' => f | 0x10,
                _ => f,
            })
        })
    }

    /// Keep `flags` (immutable, append-only) in `<prefix>protattr` of
    /// `upper` (`ovl_set_protattr`).
    pub(super) fn set_prot_flags(&self, upper: &Arc<dyn INode>, flags: u32) -> Result<()> {
        let mut v = Vec::new();
        if flags & 0x20 != 0 {
            v.push(b'a');
        }
        if flags & 0x10 != 0 {
            v.push(b'i');
        }
        if v.is_empty() {
            if self.get_mark(upper, "protattr").is_some() {
                self.clear_mark(upper, "protattr");
            }
            Ok(())
        } else {
            self.set_mark(upper, "protattr", &v)
        }
    }

    /// The live directory node that has lower directory `origin`.
    pub(super) fn dir_of_origin(&self, origin: (usize, usize)) -> Option<Arc<OvlNode>> {
        self.dir_origins
            .lock()
            .get(&origin)
            .and_then(|w| w.upgrade())
    }

    /// Note `node` as the directory that has lower directory `origin`.
    pub(super) fn note_dir_origin(&self, origin: (usize, usize), node: &Arc<OvlNode>) {
        let mut all = self.dir_origins.lock();
        all.retain(|_, w| w.strong_count() > 0);
        all.insert(origin, Arc::downgrade(node));
    }

    /// Every live name of lower hard link `origin` but `but`.
    pub(super) fn aliases_of(&self, origin: (usize, usize), but: &OvlNode) -> Vec<Arc<OvlNode>> {
        self.aliases
            .lock()
            .get(&origin)
            .map(|v| {
                v.iter()
                    .filter_map(Weak::upgrade)
                    .filter(|n| !core::ptr::eq(&**n, but))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl OvlFs {
    /// Make the index entry of `origin` a whiteout: none of its names
    /// shows any more (`ovl_cleanup_index`).
    /// `ovl_indexdir_cleanup` at mount: an index entry of a hard link the
    /// overlay counts no link of any more (its last names went while it
    /// was not mounted) goes.
    pub(super) fn clean_index(&self) {
        let Some(index) = &self.index else {
            return;
        };
        let Some(Ok(entries)) = index.entries() else {
            return;
        };
        let names: Vec<alloc::string::String> = (0..entries.len())
            .filter_map(|i| entries.get(i))
            .map(|e| e.name.clone())
            .filter(|n| n != "." && n != "..")
            .collect();
        for name in names {
            let Ok(e) = index.find(&name) else {
                continue;
            };
            let Ok(m) = e.metadata() else {
                continue;
            };
            if m.type_ == FileType::Dir || is_whiteout(&m) || m.nlinks != 1 {
                continue;
            }
            let orphan = match self.nlink_offset(&e) {
                None => true,
                Some(_) => self.overlay_nlink(&e).map_or(false, |n| n == 0),
            };
            if orphan {
                let _ = index.unlink(&name);
            }
        }
    }

    pub(super) fn whiteout_index(&self, origin: (usize, usize)) -> Result<()> {
        let Some(index) = &self.index else {
            return Ok(());
        };
        let name = self.index_name(origin);
        index.unlink(&name)?;
        index.create2(&name, FileType::CharDevice, 0, 0)?;
        Ok(())
    }
}
