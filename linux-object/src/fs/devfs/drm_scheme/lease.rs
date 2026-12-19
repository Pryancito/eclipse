//! The DRM file's side of `drm_lease.c`: making a lease and the lessee's
//! own open (`CREATE_LEASE`), and what a lessee may name. Out of
//! `drm_scheme.rs` for its size ceiling.

use super::*;

impl DrmDev {
    /// `DRM_IOCTL_MODE_CREATE_LEASE` with an fd table to install the
    /// lessee's fd in: the whole of `drm_mode_create_lease_ioctl` but that
    /// install, which is the syscall layer's. `cmd` and `data` are the
    /// caller's, reconciled like any DRM ioctl's; the reply (`lessee_id`)
    /// is written back, `fd` is left for the caller to fill.
    ///
    /// The answer is the lessee's own open (its own `drm_file`, see
    /// [`drm::DrmFileState::for_lessee`]), and the lease lives exactly as
    /// long as it does: wrapped in a file and installed, it goes with that
    /// file's last close; dropped because the fd could not be installed,
    /// it goes at once and leaves no lease behind.
    pub fn create_lease(&self, cmd: u32, data: usize) -> Result<Arc<dyn INode>> {
        drm::file_handles::drain_closed_files();
        let mut lessee = None;
        drm_ioctl_reconciled(cmd, data, |canon, kdata| {
            if canon != DRM_IOCTL_MODE_CREATE_LEASE {
                return Err(FsError::InvalidParam);
            }
            lessee = Some(self.lease_create_ioctl(kdata)?);
            Ok(0)
        })?;
        let lessee = lessee.ok_or(FsError::InvalidParam)?;
        Ok(Arc::new(lessee))
    }

    /// `drm_mode_create_lease_ioctl` up to the fd: a `DRM_MASTER` ioctl
    /// (EACCES; and not one a render node allows), a flag other than the
    /// fd's own is EINVAL, a lessee cannot lease further (EINVAL, "Do not
    /// allow sub-leases"), the object list is read (EFAULT) and validated
    /// ([`lease_objects`]), and the lessee gets its own open and its id.
    /// An object a live lessee of this master still holds is EBUSY
    /// (`_drm_has_leased`); the lessee's open made for it is then dropped
    /// with nothing recorded.
    #[allow(unsafe_code)]
    pub(super) fn lease_create_ioctl(&self, data: usize) -> Result<DrmDev> {
        if self.minor >= drm::RENDER_MINOR_BASE {
            return Err(FsError::NoPermission);
        }
        if !drm::is_master(self.minor, self.file_owner()) {
            return Err(FsError::NoPermission);
        }
        let req = unsafe { *(data as *const DrmModeCreateLease) };
        if req.flags & !(O_CLOEXEC | O_NONBLOCK) != 0 {
            return Err(FsError::InvalidParam);
        }
        if self.file.is_lessee() {
            return Err(FsError::InvalidParam);
        }
        let objects = if req.object_count == 0 {
            alloc::vec::Vec::new()
        } else {
            let count = req.object_count as usize;
            ucheck_n::<u32>(req.object_ids as usize, count)?;
            let ids: alloc::vec::Vec<u32> = unsafe { uget_vec::<u32>(req.object_ids, count)? };
            lease_objects(self.minor, &ids, self.file.universal_planes())?
        };
        let lessee = DrmDev {
            inode_id: self.inode_id,
            minor: self.minor,
            file: drm::DrmFileState::for_lessee(self.minor),
        };
        master_check::note_open(lessee.file_owner(), master_check::caller_pid(), false);
        // In Linux the fd is taken before `drm_lease_create`, so a full fd
        // table answers EMFILE first; here the fd is the syscall layer's,
        // one step later, and a lease it cannot install goes with the open.
        let lessee_id =
            drm::lease_create(self.minor, self.file_owner(), lessee.file_owner(), objects)
                .ok_or(FsError::Busy)?;
        unsafe {
            (*(data as *mut DrmModeCreateLease)).lessee_id = lessee_id;
        }
        Ok(lessee)
    }

    /// Whether this open is a lessee that may not name `id`: a CRTC, a
    /// connector or a plane (`drm_mode_object_lease_required`) its lease
    /// does not hold. Always `false` for an open that is not a lessee.
    pub(super) fn lease_hides(&self, id: u32) -> bool {
        self.file.is_lessee()
            && matches!(
                mode_object_kind(self.minor, id),
                Some(DRM_MODE_OBJECT_CRTC | DRM_MODE_OBJECT_CONNECTOR | DRM_MODE_OBJECT_PLANE)
            )
            && !drm::lease_holds(self.file_owner(), id)
    }

    /// `drm_lease_filter_crtcs`: a `possible_crtcs` mask (bit = the CRTC's
    /// index in the node's CRTC list) with the bits of the CRTCs this
    /// lessee's lease does not hold cleared. The mask unchanged for an open
    /// that is not a lessee.
    pub(super) fn lease_filter_crtcs(&self, mask: u32) -> u32 {
        if !self.file.is_lessee() {
            return mask;
        }
        let crtcs = drm::resources_for_node(self.minor).0;
        let mut out = mask;
        for (index, &id) in crtcs.iter().enumerate().take(32) {
            if out & (1 << index) != 0 && self.lease_hides(id) {
                out &= !(1 << index);
            }
        }
        out
    }

    /// The CRTC an encoder or a plane reports it is on, as a lessee may see
    /// it: 0 when its lease does not hold that CRTC (`drm_mode_getencoder`
    /// and `drm_mode_getplane` check `drm_lease_held`).
    pub(super) fn lease_visible_crtc(&self, crtc_id: u32) -> u32 {
        if crtc_id != 0 && self.lease_hides(crtc_id) {
            0
        } else {
            crtc_id
        }
    }

    /// The lease check of a lessee's ioctl that names a CRTC, a connector
    /// or a plane in its argument struct: ENOENT when the lease does not
    /// hold it. `None` for anyone else and any other ioctl, which go on
    /// with `data` untouched; otherwise the struct copied into the kernel,
    /// which the arm works on and which is copied back when it is done
    /// (`drm_ioctl` copies `kdata` out whatever the handler answered).
    /// The arrays a struct points to (`SETCRTC`'s connectors, `ATOMIC`'s
    /// objects) are checked where the arm reads them.
    #[allow(unsafe_code)]
    pub(super) fn lessee_gate(&self, cmd: u32, data: usize) -> Result<Option<LesseeBounce>> {
        if !self.file.is_lessee() {
            return Ok(None);
        }
        let size = ioc_size(cmd);
        let named: fn(&[u8]) -> [u32; 2] = match cmd {
            DRM_IOCTL_MODE_GETCRTC | DRM_IOCTL_MODE_SETCRTC => |b| [word(b, 12), 0],
            DRM_IOCTL_MODE_PAGE_FLIP
            | DRM_IOCTL_MODE_GETGAMMA
            | DRM_IOCTL_MODE_SETGAMMA
            | DRM_IOCTL_CRTC_GET_SEQUENCE
            | DRM_IOCTL_CRTC_QUEUE_SEQUENCE
            | DRM_IOCTL_MODE_GETPLANE => |b| [word(b, 0), 0],
            DRM_IOCTL_MODE_CURSOR | DRM_IOCTL_MODE_CURSOR2 => |b| [word(b, 4), 0],
            DRM_IOCTL_MODE_SETPLANE => |b| [word(b, 0), word(b, 4)],
            DRM_IOCTL_MODE_GETCONNECTOR => |b| [word(b, 48), 0],
            DRM_IOCTL_MODE_OBJ_GETPROPERTIES => |b| [word(b, 20), 0],
            DRM_IOCTL_MODE_OBJ_SETPROPERTY | DRM_IOCTL_MODE_SETPROPERTY => |b| [word(b, 12), 0],
            _ => return Ok(None),
        };
        let mut buf = alloc::vec![0u8; size];
        // SAFETY: `data` is `_IOC_SIZE(cmd)` readable bytes (checked by
        // `drm_ioctl_reconciled`, or a kernel buffer it made).
        unsafe { core::ptr::copy_nonoverlapping(data as *const u8, buf.as_mut_ptr(), size) };
        if named(&buf).iter().any(|&id| self.lease_hides(id)) {
            return Err(FsError::EntryNotFound);
        }
        Ok(Some(LesseeBounce { user: data, buf }))
    }
}

/// A lessee's ioctl struct copied into the kernel by
/// [`DrmDev::lessee_gate`]: the arm works on it, and it is copied back to
/// where it came from when dropped, on success and on error alike.
pub(super) struct LesseeBounce {
    user: usize,
    buf: alloc::vec::Vec<u8>,
}

impl LesseeBounce {
    pub(super) fn ptr(&self) -> usize {
        self.buf.as_ptr() as usize
    }
}

impl Drop for LesseeBounce {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `user` held `buf.len()` writable bytes when the gate read it.
        unsafe {
            core::ptr::copy_nonoverlapping(self.buf.as_ptr(), self.user as *mut u8, self.buf.len())
        };
    }
}

/// The native-endian `u32` at byte `at` of an ioctl struct, 0 past its end.
fn word(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |w| u32::from_ne_bytes([w[0], w[1], w[2], w[3]]))
}

/// Whether `prop_id` is an object property (`CRTC_ID`, `FB_ID`): its value
/// names a mode object, which a lessee's lookup filters like the object
/// it is set on.
pub(super) fn prop_is_object(prop_id: u32) -> bool {
    prop_spec(prop_id).is_some_and(|s| s.flags & 0x0000_ffc0 == DRM_MODE_PROP_OBJECT)
}

/// `fill_object_idr` + `validate_lease`: the object ids a lease over `ids`
/// holds, or why it cannot. Every id has to name an object (ENOENT) of a
/// type a lease can hold (`drm_mode_object_lease_required`: CRTC, connector
/// or plane; EINVAL for an encoder), the set has to hold at least one CRTC
/// and one connector, and a plane too when the lessor asked for universal
/// planes (EINVAL). Without universal planes each CRTC brings its primary
/// and cursor planes along (`crtc->primary`, `crtc->cursor`: here the
/// primary and cursor planes whose `possible_crtcs` has the CRTC's bit), and
/// an id that lands in the set twice is the `idr_alloc` collision, ENOSPC.
pub(super) fn lease_objects(
    minor: u32,
    ids: &[u32],
    universal_planes: bool,
) -> Result<alloc::vec::Vec<u32>> {
    // As long as the caller's list, which is as long as the caller said:
    // asked for fallibly, like the list itself (`uget_vec`).
    let mut kinds = alloc::vec::Vec::new();
    kinds
        .try_reserve_exact(ids.len())
        .map_err(|_| FsError::NoMemory)?;
    for &id in ids {
        let kind = mode_object_kind(minor, id).ok_or(FsError::EntryNotFound)?;
        if !matches!(
            kind,
            DRM_MODE_OBJECT_CRTC | DRM_MODE_OBJECT_CONNECTOR | DRM_MODE_OBJECT_PLANE
        ) {
            return Err(FsError::InvalidParam);
        }
        kinds.push(kind);
    }
    if !kinds.contains(&DRM_MODE_OBJECT_CRTC) || !kinds.contains(&DRM_MODE_OBJECT_CONNECTOR) {
        return Err(FsError::InvalidParam);
    }
    if universal_planes && !kinds.contains(&DRM_MODE_OBJECT_PLANE) {
        return Err(FsError::InvalidParam);
    }
    let (crtcs, planes) = if universal_planes {
        (alloc::vec::Vec::new(), alloc::vec::Vec::new())
    } else {
        (
            drm::resources_for_node(minor).0,
            drm::get_planes_typed_on(minor),
        )
    };
    let mut leased = alloc::vec::Vec::new();
    leased
        .try_reserve(ids.len())
        .map_err(|_| FsError::NoMemory)?;
    let mut add = |id: u32| -> Result<()> {
        if leased.contains(&id) {
            return Err(FsError::NoDeviceSpace);
        }
        leased.push(id);
        Ok(())
    };
    for (&id, &kind) in ids.iter().zip(&kinds) {
        add(id)?;
        if kind != DRM_MODE_OBJECT_CRTC {
            continue;
        }
        let Some(index) = crtcs.iter().position(|&c| c == id) else {
            continue;
        };
        for plane in planes
            .iter()
            .filter(|p| p.possible_crtcs & (1 << index) != 0 && matches!(p.plane_type, 1 | 2))
        {
            add(plane.id)?;
        }
    }
    Ok(leased)
}
