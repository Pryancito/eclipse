use super::scanout_pin::{now_us, ScanoutPin, SCANOUT_RETIRE_GRACE_US};
use super::*;
use zcore_drivers::scheme::gem_mmap::{self, DecRef};

const CLIENT: u64 = 88_301;
const OTHER_PROCESS: u64 = 88_302;

/// A nouveau GEM object as `GEM_NEW` makes it, an fb over it, and the
/// client's own handle closed right away (wlroots' order): the fb's
/// reference is the only one left.
fn fb_over_fresh_gem(handle: u32) -> u32 {
    gem_mmap::register(handle, 0x40_0000, 4096, CLIENT);
    let fb_id = create_fb(handle, 1, 1, 4).expect("ADDFB2 over a nouveau GEM object");
    assert_eq!(
        gem_mmap::dec_ref(handle, CLIENT),
        DecRef::StillReferenced(1)
    );
    fb_id
}

fn alive(handle: u32) -> bool {
    gem_mmap::lookup(handle).is_some()
}

/// What a driver flip the driver accepted does to the bookkeeping, at `t`.
fn hw_flip(card: u32, fb_id: u32) {
    let (_, pin) = ScanoutPin::take(fb_id).expect("the fb exists");
    pin.latch_on(card);
}

fn reap(card: u32, at: u64, pending: bool) {
    // Its own statement: `finish` must run with `DRM_STATE` unlocked.
    let released = DRM_STATE.lock().scanout_pins.reap(card, at, pending);
    released.finish();
}

/// 1 and 2. RMFB while a CPU blit (or a CE copy, which runs inside the same
/// `scanout_region_checked` to `ce_finish`) reads a nouveau GEM. Before, the
/// snapshot had nothing to hold for a nouveau object and RMFB freed it.
#[test]
fn rmfb_during_a_cpu_or_ce_present_keeps_the_gem_alive() {
    let _serialised = super::test_globals::lock();
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x91;
    let fb_id = fb_over_fresh_gem(handle);

    let present = snapshot_fb_for_present(fb_id).expect("the fb exists");
    assert!(rmfb(fb_id));
    assert!(get_fb(fb_id).is_none(), "the id is gone, as on Linux");
    assert!(alive(handle), "the blit in flight still reads this memory");

    drop(present);
    assert!(!alive(handle), "the last reader let go: now it is freed");
}

/// 3. RMFB right after a surface flip was submitted: `hwflip_surface` has
/// returned, the front end has not fetched it yet (`hwflip_pending`).
#[test]
fn rmfb_right_after_a_hardware_flip_does_not_free_the_surface() {
    let _serialised = super::test_globals::lock();
    let card = 901;
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x92;
    let fb_id = fb_over_fresh_gem(handle);
    hw_flip(card, fb_id);

    assert!(rmfb(fb_id));
    assert!(alive(handle), "the display engine is reading it");
    // Being the surface on screen, no amount of time frees it: only a flip
    // to something else does.
    reap(card, now_us() + 10 * SCANOUT_RETIRE_GRACE_US, false);
    assert!(alive(handle), "still the last flip: still on screen");

    let next = gem_mmap::DRIVER_HANDLE_BASE + 0x93;
    let next_fb = fb_over_fresh_gem(next);
    hw_flip(card, next_fb);
    // The new flip not fetched yet: the old surface may still be on screen.
    reap(card, now_us() + 10 * SCANOUT_RETIRE_GRACE_US, true);
    assert!(
        alive(handle),
        "hwflip_pending: the replacement has not landed"
    );
    reap(card, now_us() + SCANOUT_RETIRE_GRACE_US / 2, false);
    assert!(alive(handle), "not a frame's grace since it was replaced");
    reap(card, now_us() + SCANOUT_RETIRE_GRACE_US + 1, false);
    assert!(!alive(handle), "replaced and landed: freed");

    assert!(rmfb(next_fb));
    assert!(alive(next), "the new surface is on screen");
    DRM_STATE.lock().scanout_pins = Default::default();
    gem_mmap::dec_ref(next, u64::MAX);
}

/// 4. CLOSEFB (which never turns the CRTC off) on the framebuffer on screen.
#[test]
fn closefb_of_the_active_framebuffer_keeps_its_memory() {
    let _serialised = super::test_globals::lock();
    let card = 902;
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x94;
    let fb_id = fb_over_fresh_gem(handle);
    hw_flip(card, fb_id);

    assert!(rmfb_for(fb_id, current_pid()), "CLOSEFB by the owner");
    assert!(get_fb(fb_id).is_none(), "the userspace id is gone");
    assert!(alive(handle), "the active plane still needs it");
    assert!(
        !rmfb_for(fb_id, current_pid()),
        "a second CLOSEFB is ENOENT, not a second drop"
    );
    assert!(alive(handle));
    DRM_STATE.lock().scanout_pins = Default::default();
    gem_mmap::dec_ref(handle, u64::MAX);
}

/// 5. Flip A -> B: A is released only after B landed; A -> B -> A keeps A
/// pinned once, not twice.
#[test]
fn a_replaced_framebuffer_goes_only_after_the_drain() {
    let _serialised = super::test_globals::lock();
    let card = 903;
    let a_h = gem_mmap::DRIVER_HANDLE_BASE + 0x95;
    let b_h = gem_mmap::DRIVER_HANDLE_BASE + 0x96;
    let a = fb_over_fresh_gem(a_h);
    let b = fb_over_fresh_gem(b_h);

    hw_flip(card, a);
    hw_flip(card, b);
    hw_flip(card, a); // back to A before B's grace
    assert_eq!(DRM_STATE.lock().scanout_pins.current_on(card), a);
    assert!(rmfb(a) && rmfb(b));
    reap(card, now_us() + SCANOUT_RETIRE_GRACE_US + 1, false);
    assert!(!alive(b_h), "B was replaced and landed");
    assert!(alive(a_h), "A is on screen again");
    assert!(
        DRM_STATE.lock().scanout_pins.is_pinned(a),
        "A is pinned by the hardware"
    );
    DRM_STATE.lock().scanout_pins = Default::default();
    gem_mmap::dec_ref(a_h, u64::MAX);
}

/// 6. The owner of the framebuffer on screen exits while another process
/// keeps the display: the exit sweep retires it, and does not free it.
#[test]
fn owner_exit_does_not_free_the_framebuffer_on_screen() {
    let _serialised = super::test_globals::lock();
    let card = 904;
    let handle = gem_mmap::DRIVER_HANDLE_BASE + 0x97;
    gem_mmap::register(handle, 0x40_0000, 4096, OTHER_PROCESS);
    gem_mmap::add_ref(handle, super::KMS_FB_HOLDER);
    let fb_id = 9701;
    DRM_STATE.lock().framebuffers.push(DrmFramebuffer {
        pixel_format: DRM_FORMAT_XRGB8888,
        id: fb_id,
        driver_fb_id: None,
        gem_handle_id: handle,
        width: 1,
        height: 1,
        pitch: 4,
        phys_addr: 0x40_0000,
        size: 4096,
        layout: ScanoutLayout::Linear,
        owner: OTHER_PROCESS,
    });
    hw_flip(card, fb_id);

    release_process(OTHER_PROCESS);
    gem_mmap::release_pid(OTHER_PROCESS);
    assert!(get_fb(fb_id).is_none(), "the dead owner's fb is retired");
    assert!(alive(handle), "but the panel still shows it");

    let next_h = gem_mmap::DRIVER_HANDLE_BASE + 0x98;
    let next = fb_over_fresh_gem(next_h);
    hw_flip(card, next);
    reap(card, now_us() + SCANOUT_RETIRE_GRACE_US + 1, false);
    assert!(
        !alive(handle),
        "replaced by the new owner's flip: freed once"
    );
    assert!(rmfb(next));
    DRM_STATE.lock().scanout_pins = Default::default();
    gem_mmap::dec_ref(next_h, u64::MAX);
}

/// A dumb buffer's pin is its `Arc`: retired on RMFB while on screen, the
/// memory goes with the last pin.
#[test]
fn a_dumb_framebuffer_on_screen_keeps_its_vmo() {
    let _serialised = super::test_globals::lock();
    let card = 905;
    let vmo = VmObject::new_paged(1);
    {
        let mut state = DRM_STATE.lock();
        state.framebuffers.push(DrmFramebuffer {
            pixel_format: DRM_FORMAT_XRGB8888,
            id: 9702,
            driver_fb_id: None,
            gem_handle_id: 11,
            width: 1,
            height: 1,
            pitch: 4,
            phys_addr: 0,
            size: 4096,
            layout: ScanoutLayout::Linear,
            owner: current_pid(),
        });
        state.fb_backing.push((9702, vmo.clone()));
    }
    hw_flip(card, 9702);
    assert!(rmfb(9702));
    assert_eq!(Arc::strong_count(&vmo), 2, "the test's and the hardware's");
    let released = DRM_STATE.lock().scanout_pins.unpin(9702);
    assert!(!released.is_empty());
    released.finish();
    assert_eq!(Arc::strong_count(&vmo), 1);
    DRM_STATE.lock().scanout_pins = Default::default();
}
