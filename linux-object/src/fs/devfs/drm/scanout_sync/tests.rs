//! The buffer's reservation as a scanout and `EXPORT_SYNC_FILE` read it,
//! with a fake driver whose allocator ring and mapper rings are two
//! landing zones the test lands by hand. Both flag states of
//! `drm.scanout_fence` and `drm.export_sync_file`.

use super::*;
use alloc::boxed::Box;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::resv::{set_export_mode, ExportMode};
use zcore_drivers::scheme::syncobj::{self, HwFence};
use zcore_drivers::scheme::{DrmScheme, Scheme};

/// A nouveau-range handle no GPU slice in the test binary hands out, and
/// not tracked in `gem_mmap` (so a dma-buf of it takes no reference).
const H: u32 = 0xbfff_00b0;

/// The process that allocated every buffer of [`Rings`], and the one that
/// maps them (whose rings `queued_fences` probes).
const OWNER_PID: u64 = 0x5c_0001;
const MAPPER_PID: u64 = 0x5c_0002;
/// A process with nothing to do with the buffer.
const STRANGER_PID: u64 = 0x5c_0003;

/// A GPU whose allocator ring for every buffer is `owner` and whose mapper
/// rings (`queued_fences`) are `mapper`: two landing zones, payload 1.
struct Rings {
    owner: usize,
    mapper: usize,
}

impl Scheme for Rings {
    fn name(&self) -> &str {
        "fake-rings"
    }
}

impl DrmScheme for Rings {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: false,
            has_cursor: false,
            max_width: 4096,
            max_height: 4096,
        }
    }
    fn render_fence_for_scanout(&self, _: u32, _: u64) -> Option<(usize, u32)> {
        Some((self.owner, 1))
    }
    fn queued_fences(&self, _: u32) -> Vec<HwFence> {
        alloc::vec![HwFence {
            fence_va: self.mapper,
            fence_gpu_va: 0,
            payload: 1,
            ctx_idx: 2,
        }]
    }
    fn job_pids(&self, _: u32, allocator: bool) -> Vec<u64> {
        if allocator {
            alloc::vec![OWNER_PID, MAPPER_PID]
        } else {
            alloc::vec![MAPPER_PID]
        }
    }
    fn create_fb(&self, _: u32, _: u32, _: u32, _: u32) -> Option<u32> {
        None
    }
    fn page_flip(&self, _: u32) -> bool {
        false
    }
    fn set_cursor(&self, _: u32, _: i32, _: i32, _: u32, _: u32) -> bool {
        false
    }
    fn wait_vblank(&self, _: u32) -> bool {
        false
    }
    fn get_resources(&self) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
        (Vec::new(), Vec::new(), Vec::new())
    }
    fn get_connector(&self, _: u32) -> Option<DrmConnector> {
        None
    }
    fn get_crtc(&self, _: u32) -> Option<DrmCrtc> {
        None
    }
    fn get_plane(&self, _: u32) -> Option<DrmPlane> {
        None
    }
    fn get_planes(&self) -> Vec<u32> {
        Vec::new()
    }
    #[allow(clippy::too_many_arguments)]
    fn set_plane(
        &self,
        _: u32,
        _: u32,
        _: u32,
        _: i32,
        _: i32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
    ) -> bool {
        false
    }
}

/// The fake card, registered for the test, and the switches and the table
/// entries put back however it ends. Declare it AFTER the locks.
struct Card {
    card: Arc<dyn DrmScheme>,
    owner: usize,
    mapper: usize,
}

impl Card {
    fn attach() -> Card {
        let owner = Box::leak(Box::new(0u32)) as *mut u32 as usize;
        let mapper = Box::leak(Box::new(0u32)) as *mut u32 as usize;
        let card: Arc<dyn DrmScheme> = Arc::new(Rings { owner, mapper });
        register_driver(card.clone());
        Card {
            card,
            owner,
            mapper,
        }
    }

    fn zones(&self) -> (usize, usize) {
        (self.owner, self.mapper)
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        unregister_driver(&self.card);
        set_scanout_fence_mappers(true);
        set_export_mode(ExportMode::Linux);
        let mut state = DRM_STATE.lock();
        state.handles.retain(|(h, _, _)| h.id != 9404);
        state.framebuffers.retain(|fb| fb.gem_handle_id != 9404);
    }
}

/// A framebuffer over a planted GEM entry.
fn framebuffer() -> u32 {
    let vmo = VmObject::new_paged(16);
    DRM_STATE.lock().handles.push((
        GemHandle {
            id: 9404,
            size: 64 * 1024,
            phys_addr: 0,
        },
        vmo,
        78_004,
    ));
    create_fb(9404, 64, 4, 256).unwrap()
}

/// As Linux (`drm_gem_plane_helper_prepare_fb` takes the WRITE fences, and
/// nouveau's `EXEC` puts one on every external object of the VM), a
/// scanout waits for the ring of every process that maps the buffer as
/// well as its allocator's; `drm.scanout_fence=owner` for the allocator's
/// alone, as before.
#[test]
fn a_scanout_waits_for_the_mappers_rings_unless_told_owner() {
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    let fb = framebuffer();
    let (owner, mapper) = card.zones();
    let mut both = alloc::vec![(owner, 1), (mapper, 1)];
    both.sort_unstable();
    assert_eq!(
        scanout_render_fence(fb),
        both,
        "the allocator and the mappers"
    );
    set_scanout_fence_mappers(false);
    assert_eq!(scanout_render_fence(fb), [(owner, 1)], "owner: as before");
    set_scanout_fence_mappers(true);
    assert_eq!(scanout_render_fence(fb + 1000), [], "not a framebuffer");
    drop(card);
}

/// `EXPORT_SYNC_FILE` of a driver's buffer carries its mappers' GPU work,
/// read or write alike (it is WRITE usage), and is ready once those rings
/// have passed; `drm.export_sync_file=imported` leaves it out.
#[test]
fn an_export_carries_the_mappers_work_unless_told_imported() {
    let _serial = crate::fs::syncobj_eventfd::hardware_fence_tests::TEST_SERIAL.lock();
    let _serialised = super::test_globals::lock();
    let card = Card::attach();
    let d = crate::fs::DmaBuf::from_prime(
        H,
        0x9_1000_0000,
        4096,
        VmObject::new_paged(1),
        crate::fs::devfs::drm_scheme::DRM_RDWR,
    );
    let ready = |f: &crate::fs::SyncobjHandle| {
        let _ = syncobj::poll_pending();
        syncobj::query(f.handle).is_some_and(|p| p >= f.sync_file_point.unwrap())
    };
    let read = d.export_sync_file(false);
    let write = d.export_sync_file(true);
    assert!(!ready(&read), "a reader waits for an EXEC: it is a write");
    assert!(!ready(&write));
    set_export_mode(ExportMode::Imported);
    assert!(ready(&d.export_sync_file(true)), "imported: no GPU work");
    set_export_mode(ExportMode::Linux);
    // SAFETY: the leaked landing zone `Card::attach` made.
    unsafe { core::ptr::write_volatile(card.zones().1 as *mut u32, 1) };
    assert!(ready(&read) && ready(&write), "the mapper's ring passed");
    drop(d);
    drop(card);
}

mod deferred_exec;
