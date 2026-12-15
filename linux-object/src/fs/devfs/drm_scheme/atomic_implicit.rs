//! The planes of an atomic commit that wait implicitly for their buffer:
//! `drm_gem_plane_helper_prepare_fb` takes the `DMA_RESV_USAGE_WRITE`
//! fences of the framebuffer's reservation unless the plane carries an
//! `IN_FENCE_FD` ("explicit fencing overrules implicit fencing"), in which
//! case only the kernel's own (`DMA_RESV_USAGE_KERNEL`, none here). The
//! atomic path used to wait for the `IN_FENCE_FD` alone and scan a plane
//! without one out at once. `drm.atomic_implicit_sync=off` restores that.
//! Out of `drm_scheme.rs` for its size ceiling.

use super::*;
use alloc::vec::Vec;

/// The framebuffers `req` puts on planes with no `IN_FENCE_FD` (the -1
/// sentinel is none), once each: what waits implicitly. Empty for a
/// TEST_ONLY probe (it presents nothing) and for a request the walk
/// refuses (the sync arm answers it). An `FB_ID` of 0 turns the plane off
/// and waits for nothing.
pub(super) fn implicit_fbs(req: &DrmModeAtomic) -> Vec<u32> {
    if req.flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
        return Vec::new();
    }
    // Per object: its id, its FB_ID, and whether it names a real fence.
    let mut planes: Vec<(u32, Option<u32>, bool)> = Vec::new();
    let walked = walk_atomic_props(req, |obj_id, prop_id, value| {
        let at = match planes.iter().position(|p| p.0 == obj_id) {
            Some(i) => i,
            None => {
                planes.push((obj_id, None, false));
                planes.len() - 1
            }
        };
        match prop_id {
            PROP_FB_ID => planes[at].1 = Some(value as u32),
            PROP_IN_FENCE_FD if (value as i32) >= 0 => planes[at].2 = true,
            _ => {}
        }
        Ok(())
    });
    if walked.is_err() {
        return Vec::new();
    }
    let mut fbs: Vec<u32> = planes
        .iter()
        .filter(|p| !p.2)
        .filter_map(|p| p.1)
        .filter(|&fb| fb != 0)
        .collect();
    fbs.sort_unstable();
    fbs.dedup();
    fbs
}

impl DrmDev {
    /// [`implicit_fbs`] of the commit at `data`, for a client that is
    /// atomic and a request that can be read; empty otherwise.
    pub(super) fn atomic_implicit_fbs(&self, data: usize) -> Vec<u32> {
        if !self.file.atomic_client() {
            return Vec::new();
        }
        if ucheck(data, core::mem::size_of::<DrmModeAtomic>()).is_err() {
            return Vec::new();
        }
        let req = unsafe { *(data as *const DrmModeAtomic) };
        implicit_fbs(&req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(objs: &[u32], counts: &[u32], props: &[u32], values: &[u64], flags: u32) -> Vec<u32> {
        let r = DrmModeAtomic {
            flags,
            count_objs: objs.len() as u32,
            objs_ptr: objs.as_ptr() as u64,
            count_props_ptr: counts.as_ptr() as u64,
            props_ptr: props.as_ptr() as u64,
            prop_values_ptr: values.as_ptr() as u64,
            reserved: 0,
            user_data: 0,
        };
        implicit_fbs(&r)
    }

    /// A plane without `IN_FENCE_FD`, or with the -1 sentinel, waits for
    /// its buffer; a plane with a fence does not; another plane of the
    /// same commit without one still does (the rule is per plane).
    #[test]
    fn a_plane_waits_implicitly_unless_it_names_a_fence() {
        let (p1, p2) = (31, 32);
        assert_eq!(req(&[p1], &[1], &[PROP_FB_ID], &[7], 0), [7]);
        assert_eq!(
            req(
                &[p1],
                &[2],
                &[PROP_FB_ID, PROP_IN_FENCE_FD],
                &[7, u64::MAX],
                0
            ),
            [7],
            "-1 is no fence"
        );
        assert_eq!(
            req(&[p1], &[2], &[PROP_FB_ID, PROP_IN_FENCE_FD], &[7, 5], 0),
            [] as [u32; 0],
            "explicit fencing overrules implicit"
        );
        assert_eq!(
            req(
                &[p1, p2],
                &[2, 1],
                &[PROP_FB_ID, PROP_IN_FENCE_FD, PROP_FB_ID],
                &[7, 5, 8],
                0
            ),
            [8],
            "per plane"
        );
    }

    /// Nothing to wait for: a probe, a plane turned off, a request that
    /// does not walk.
    #[test]
    fn a_probe_an_off_plane_or_a_bad_request_waits_for_nothing() {
        assert_eq!(
            req(&[31], &[1], &[PROP_FB_ID], &[7], DRM_MODE_ATOMIC_TEST_ONLY),
            [] as [u32; 0]
        );
        assert_eq!(req(&[31], &[1], &[PROP_FB_ID], &[0], 0), [] as [u32; 0]);
        assert_eq!(req(&[31], &[65], &[PROP_FB_ID], &[7], 0), [] as [u32; 0]);
    }
}
