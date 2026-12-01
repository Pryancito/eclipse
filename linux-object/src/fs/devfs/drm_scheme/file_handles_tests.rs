//! GEM handles belong to the open file that got them, as in Linux, where
//! each `drm_file` has its own `object_idr`: `drm_gem_handle_delete` on a
//! handle the file does not hold is EINVAL, a PRIME import the file already
//! holds is the same handle and no new reference
//! (`drm_prime_lookup_buf_handle`), and `drm_gem_release` drops whatever
//! the file still holds when it closes. Here the references are counted by
//! pid (`gem_mmap`), and these are the sequences where that let one file
//! take another file's reference, or kept a closed file's.
//!
//! The driver is a fake whose `GEM_NEW` registers the object in `gem_mmap`
//! and whose `GEM_CLOSE` is `gem_mmap::dec_ref`, which is all of the NVIDIA
//! driver's bookkeeping these sequences touch.
use super::gl_client_sequence_tests::Client;
use super::*;
use alloc::vec::Vec;
use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
use zcore_drivers::scheme::gem_mmap::{self, DecRef};
use zcore_drivers::scheme::{DrmScheme, Scheme};

/// A nouveau-range handle no GPU slice in the test binary hands out.
const H: u32 = 0xbfff_0090;

/// `DRM_IOWR(DRM_COMMAND_BASE + DRM_NOUVEAU_GEM_NEW, struct drm_nouveau_gem_new)`.
const GEM_NEW: u32 = 0xC030_6480;

/// `struct drm_nouveau_gem_new`: the `drm_nouveau_gem_info` (handle first),
/// then `channel_hint` and `align`.
#[repr(C)]
#[derive(Default)]
struct GemNew {
    handle: u32,
    domain: u32,
    size: u64,
    offset: u64,
    map_handle: u64,
    tile_mode: u32,
    tile_flags: u32,
    channel_hint: u32,
    align: u32,
}

const _: () = assert!(core::mem::size_of::<GemNew>() == 48);

/// The caller's struct rewritten after the driver's store (see
/// `ioctl_file`), and the number written there.
static REWRITE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
const OTHER: u32 = 0xbfff_00a0;

/// A GPU that does nouveau's GEM bookkeeping and nothing else.
struct Nouveau;

impl Scheme for Nouveau {
    fn name(&self) -> &str {
        "fake-nouveau"
    }
}

#[allow(unsafe_code)]
impl DrmScheme for Nouveau {
    fn get_caps(&self) -> DrmCaps {
        DrmCaps {
            has_3d: false,
            has_cursor: false,
            max_width: 4096,
            max_height: 4096,
        }
    }
    fn ioctl_file(
        &self,
        cmd: u32,
        arg: usize,
        pid: u64,
        _file: usize,
    ) -> core::result::Result<usize, i32> {
        if cmd & 0xff != 0x80 {
            return Err(22);
        }
        let req = unsafe { &mut *(arg as *mut GemNew) };
        gem_mmap::register(H, 0x3000_0000, 4096, pid);
        req.handle = H;
        req.size = 4096;
        zcore_drivers::scheme::drm::gem_new_made(pid, arg, H);
        // What another thread of the caller can do between the driver's
        // store and the core's look: put another number there.
        if REWRITE.load(core::sync::atomic::Ordering::Relaxed) {
            req.handle = OTHER;
        }
        Ok(0)
    }
    fn nouveau_gem_close(&self, handle: u32, pid: u64) -> bool {
        matches!(
            gem_mmap::dec_ref(handle, pid),
            DecRef::StillReferenced(_) | DecRef::Freed
        )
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

/// The fake card, registered for as long as the test runs, and the object
/// and the switch put back however it ends. Declare it AFTER the lock, so
/// it drops before it.
struct Card(Arc<dyn DrmScheme>);

impl Card {
    fn attach() -> Card {
        let card: Arc<dyn DrmScheme> = Arc::new(Nouveau);
        drm::register_driver(card.clone());
        Card(card)
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        drm::file_handles::drain_closed_files();
        while gem_mmap::unregister(H) {}
        drm::unregister_driver(&self.0);
        drm::file_handles::set_gem_per_file_enabled(true);
    }
}

fn gem_new(c: &Client) -> u32 {
    let mut req = GemNew::default();
    assert_eq!(c.ioctl(GEM_NEW, &mut req), Ok(0), "GEM_NEW");
    assert_eq!(req.handle, H);
    req.handle
}

fn gem_close(c: &Client, handle: u32) -> Result<usize> {
    let mut h = handle;
    c.ioctl(DRM_IOCTL_GEM_CLOSE, &mut h)
}

/// `PRIME_FD_TO_HANDLE` of an export of `H`, as `sys_drm_prime` resolves a
/// self-import of a nouveau object.
fn import(c: &Client) -> Option<u32> {
    drm::nouveau_gem_import_ref(H, c.file_state())
}

/// The reviewer's chain. B creates the object, A and C import it, C
/// closes its handle and then closes it again. In Linux the second close
/// is EINVAL (`idr_replace` finds nothing in C's table); here it took
/// another file's reference, and the object went under A's mapping once
/// B let go.
#[test]
fn a_second_close_by_the_same_file_is_einval_and_keeps_the_sibling_files_reference() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let (a, b, c) = (Client::open(0), Client::open(0), Client::open(0));
    gem_new(&b);
    assert_eq!(import(&a), Some(2));
    assert_eq!(import(&c), Some(3));
    assert_eq!(gem_close(&c, H), Ok(0));
    assert_eq!(gem_mmap::ref_count(H), Some(2));
    assert_eq!(gem_close(&c, H), Err(FsError::InvalidParam));
    assert_eq!(
        gem_mmap::ref_count(H),
        Some(2),
        "C took a sibling's reference"
    );
    assert_eq!(gem_close(&b, H), Ok(0));
    assert_eq!(gem_mmap::ref_count(H), Some(1), "A's import is still there");
}

/// Case (4) of the design: a handle only a sibling file holds is not this
/// file's to close.
#[test]
fn a_file_cannot_close_a_handle_only_its_sibling_holds() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let (a, b) = (Client::open(0), Client::open(0));
    gem_new(&b);
    assert_eq!(gem_close(&a, H), Err(FsError::InvalidParam));
    assert_eq!(gem_mmap::ref_count(H), Some(1), "A freed B's object");
    assert_eq!(gem_close(&b, H), Ok(0));
    assert_eq!(gem_mmap::ref_count(H), None);
}

/// `drm_gem_release`: what a file still holds goes when it closes, not
/// when its process exits. The close itself is a driver call, so it runs
/// at the next DRM ioctl (any file, any node), not in the destructor.
#[test]
fn closing_a_file_releases_what_it_still_holds_at_the_next_ioctl() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let (a, b) = (Client::open(0), Client::open(0));
    gem_new(&a);
    assert_eq!(import(&b), Some(2));
    drop(a);
    assert_eq!(gem_close(&b, 0), Err(FsError::InvalidParam), "any ioctl");
    assert_eq!(gem_mmap::ref_count(H), Some(1), "A's reference outlived A");
    drop(b);
    drm::file_handles::drain_closed_files();
    assert_eq!(gem_mmap::ref_count(H), None, "and B's outlived B");
}

/// A re-import into the file that created the object is that file's own
/// handle (`drm_prime_fd_to_handle` finds it in the file's prime table,
/// where `drm_gem_prime_export` put it). Mesa closes it once, so the
/// second reference it used to take was never given back.
#[test]
fn an_import_into_the_file_that_created_the_object_takes_no_reference() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let b = Client::open(0);
    gem_new(&b);
    assert_eq!(import(&b), Some(1));
    assert_eq!(gem_close(&b, H), Ok(0));
    assert_eq!(gem_mmap::ref_count(H), None);
}

/// A PRIME import into a second file is a reference of that file's, and
/// its close takes exactly that one.
#[test]
fn an_import_into_a_second_file_is_closed_by_that_file_alone() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let (a, b) = (Client::open(0), Client::open(0));
    gem_new(&b);
    assert_eq!(import(&a), Some(2));
    assert_eq!(import(&a), Some(2), "a repeat import is the same handle");
    assert_eq!(gem_close(&a, H), Ok(0));
    assert_eq!(gem_close(&a, H), Err(FsError::InvalidParam));
    assert_eq!(gem_mmap::ref_count(H), Some(1));
    assert_eq!(import(&a), Some(2), "after its close it counts again");
}

/// `GEM_OPEN` of a flinked nouveau object is a reference of the opening
/// file's: it closes it once, and a second close is EINVAL.
#[test]
fn a_gem_open_is_closed_once_by_the_file_that_opened_it() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let (a, b) = (Client::open(0), Client::open(0));
    gem_new(&b);
    let name = drm::gem_flink(H).expect("FLINK");
    let mut req = super::gem_name::DrmGemOpen {
        name,
        handle: 0,
        size: 0,
    };
    assert_eq!(a.ioctl(DRM_IOCTL_GEM_OPEN, &mut req), Ok(0));
    assert_eq!(req.handle, H);
    assert_eq!(gem_mmap::ref_count(H), Some(2));
    assert_eq!(gem_close(&a, H), Ok(0));
    assert_eq!(gem_close(&a, H), Err(FsError::InvalidParam));
    assert_eq!(gem_mmap::ref_count(H), Some(1), "B's own is still there");
    assert_eq!(gem_close(&b, H), Ok(0));
    assert_eq!(gem_mmap::ref_count(H), None);
}

/// `drm.gem_per_file=0`: the behaviour before, every close of the process
/// good for any of its references, and nothing released at file close.
#[test]
fn with_the_switch_off_closes_are_counted_by_pid_as_before() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    drm::file_handles::set_gem_per_file_enabled(false);
    let (a, b) = (Client::open(0), Client::open(0));
    gem_new(&b);
    assert_eq!(import(&b), Some(2), "self-import took a reference");
    assert_eq!(gem_close(&a, H), Ok(0), "a sibling's close counts");
    drop(b);
    assert_eq!(gem_close(&a, 0), Err(FsError::InvalidParam));
    assert_eq!(gem_mmap::ref_count(H), Some(1), "nothing at file close");
}

/// The file notes the handle the driver made, not whatever the caller's
/// struct holds once the call is back: another of its threads may have
/// rewritten it (to another process's handle), and the file noted that
/// number and lost the one it was given.
#[test]
fn gem_new_notes_the_handle_the_driver_made_not_the_one_in_the_callers_struct() {
    let _serialised = drm::test_globals::lock();
    let _card = Card::attach();
    let b = Client::open(0);
    REWRITE.store(true, core::sync::atomic::Ordering::Relaxed);
    let mut req = GemNew::default();
    let r = b.ioctl(GEM_NEW, &mut req);
    REWRITE.store(false, core::sync::atomic::Ordering::Relaxed);
    assert_eq!(r, Ok(0));
    assert_eq!(req.handle, OTHER, "the caller's struct was rewritten");
    assert!(b.file_state().holds_handle(H), "the handle made is noted");
    assert!(
        !b.file_state().holds_handle(OTHER),
        "the rewritten one is not"
    );
    assert_eq!(gem_close(&b, OTHER), Err(FsError::InvalidParam));
    assert_eq!(gem_close(&b, H), Ok(0));
    assert_eq!(gem_mmap::ref_count(H), None);
}
