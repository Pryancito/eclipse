//! `GETRESOURCES` through the ioctl, on each node of a two-card box.
//!
//! The decision and its resolution are tested next to themselves, in
//! `drm::topology`. What is tested here is the arm: that this entry point
//! asks for the node it arrived on, that the counts it reports are that
//! node's, and that `drmIsKMS` therefore passes on the card with the monitor
//! and fails on the one without a scanout.
//!
//! This arm had **no multi-card test at all** before. The index-based special
//! case it used to start with -- zeros for every node past 0 -- was the thing
//! keeping a compositor on `card0`, and every existing GETRESOURCES test opens
//! minor 0 on a one-card host, where that case never fired. Deleting it broke
//! nothing in the suite, which is not the same as it having been covered.

use super::gl_client_sequence_tests::{blank_card_res, Client};
use super::*;
use crate::fs::devfs::kms_emu::{self, EmuGpu};

/// Leaves the node table empty however the test ends: one left behind holds an
/// `Arc` to a dead emulated GPU and decides what later tests' nodes answer.
/// Declared AFTER the `Screen` so it drops BEFORE it, while the DRM test lock
/// is still held.
struct NodeTable;
impl Drop for NodeTable {
    fn drop(&mut self) {
        drm::clear_gpu_nodes_for_test();
    }
}

/// The counts `drmIsKMS` reads, as one open node reports them.
fn kms_counts(minor: u32) -> (u32, u32, u32) {
    let client = Client::open(minor);
    let mut res = blank_card_res();
    client
        .ioctl(DRM_IOCTL_MODE_GETRESOURCES, &mut res)
        .expect("GETRESOURCES");
    (res.count_crtcs, res.count_connectors, res.count_encoders)
}

/// **The two-card box, end to end.** `card0` is the card with the monitor and
/// `card1` is the headless one, and each reports its own card.
///
/// It used to be the other way round and for the wrong reason: `card0`
/// reported the whole machine's topology because it was index 0 and `card1`
/// reported zeros because it was not, so the compositor opened the card that
/// cannot scan out and the kernel blitted to the other one underneath. Making
/// each node answer for its own card fixed the answer and broke the desktop,
/// because `card0` was still the last-probed card: the node the session opens
/// then honestly reported no CRTCs and labwc exited. Both halves are here now
/// -- the node that says it is a KMS card is the one whose card can scan out,
/// and that node is the one userspace opens.
#[test]
fn getresources_answers_for_the_node_it_arrived_on() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _console = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-console")
            .console_at(0x01, 0x00)
            .with_topology(&[2101], &[2102]),
    );
    let _compute = screen.attach_gpu(EmuGpu::new("emu-compute").compute_at(0x65, 0x00));
    drm::build_gpu_nodes();

    assert_eq!(
        kms_counts(0),
        (1, 1, 1),
        "card0 has the monitor: drmIsKMS has to pass here"
    );
    assert_eq!(
        kms_counts(1),
        (0, 0, 0),
        "card1 cannot scan out: drmIsKMS has to fail here"
    );
}

/// Two cards that can both scan out get one output each, and the ids are the
/// card's own. With one list per machine the de-duplication in the merged walk
/// collapsed two cards into one topology; a node that answers for itself does
/// not have the question.
#[test]
fn two_cards_that_can_both_scan_out_each_report_their_own_ids() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _second = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-second")
            .console_at(0x01, 0x00)
            .with_topology(&[2101], &[2102]),
    );
    let _first = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-first")
            .console_at(0x65, 0x00)
            .with_topology(&[2001, 2003], &[2002]),
    );
    drm::build_gpu_nodes();

    assert_eq!(kms_counts(0), (2, 1, 1), "card0 lists its own two CRTCs");
    assert_eq!(kms_counts(1), (1, 1, 1), "card1 lists its own one");
}

/// Two cards that can both scan out, with ids that tell them apart: `card0`
/// has CRTC 2001 / connector 2002 / plane 2003, `card1` the 21xx ones.
fn two_scanout_cards(screen: &kms_emu::Screen) -> (kms_emu::Gpu, kms_emu::Gpu) {
    let second = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-second")
            .console_at(0x01, 0x00)
            .with_ids(2101, 2102, 2103),
    );
    let first = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-first")
            .console_at(0x65, 0x00)
            .with_ids(2001, 2002, 2003),
    );
    drm::build_gpu_nodes();
    (first, second)
}

/// **Properties, atomic objects and leases look in the node's own card**, as
/// `drm_mode_object_find` looks in one device: `card1` does not find
/// `card0`'s CRTC, connector or plane, and finds its own.
#[test]
fn object_lookups_behind_properties_atomic_and_leases_are_per_node() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);

    for id in [2001, 2002, 2003] {
        assert!(
            mode_object_kind(0, id).is_some(),
            "card0 lost its own {}",
            id
        );
        assert!(
            mode_object_kind(1, id).is_none(),
            "card1 found card0's {}",
            id
        );
        assert!(
            atomic_object(1, id).is_none(),
            "card1 staged card0's {}",
            id
        );
        assert!(find_mode_object(1, id, DRM_MODE_OBJECT_ANY, true).is_none());
    }
    assert_eq!(mode_object_kind(1, 2101), Some(DRM_MODE_OBJECT_CRTC));
    assert_eq!(mode_object_kind(1, 2102), Some(DRM_MODE_OBJECT_CONNECTOR));
    assert_eq!(mode_object_kind(1, 2103), Some(DRM_MODE_OBJECT_PLANE));

    assert!(
        matches!(
            lease_objects(1, &[2001, 2002], false),
            Err(FsError::EntryNotFound)
        ),
        "card1 leased card0's CRTC and connector"
    );
    let leased = lease_objects(1, &[2101, 2102], false).expect("card1 leases its own pipe");
    assert!(
        leased.contains(&2103),
        "the CRTC's primary plane comes along"
    );
}

/// `WAIT_VBLANK` on a secondary pipe is measured against the node's own
/// CRTCs: `card0` has two, `card1` one.
#[test]
fn a_secondary_vblank_pipe_is_counted_on_the_nodes_own_card() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _second = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-second")
            .console_at(0x01, 0x00)
            .with_topology(&[2101], &[2102]),
    );
    let _first = screen.attach_gpu(
        EmuGpu::hardware_kms("emu-first")
            .console_at(0x65, 0x00)
            .with_topology(&[2001, 2003], &[2002]),
    );
    drm::build_gpu_nodes();

    let secondary = 0x1 | _DRM_VBLANK_SECONDARY; // _DRM_VBLANK_RELATIVE
    assert!(wait_vblank_check(0, secondary).is_ok());
    assert!(
        wait_vblank_check(1, secondary).is_err(),
        "card1 has one pipe; pipe 1 was counted against the whole machine"
    );
}

/// `SETCRTC` with `fb_id` on `crtc`/`connector` of the node `c` has open.
fn setcrtc(c: &Client, crtc: u32, connector: u32, fb_id: u32) -> Result<usize> {
    let connectors = [connector];
    let mut req = DrmModeGetCrtc {
        set_connectors_ptr: connectors.as_ptr() as u64,
        count_connectors: 1,
        crtc_id: crtc,
        fb_id,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 1,
        mode: make_modeinfo(64, 16),
    };
    c.ioctl(DRM_IOCTL_MODE_SETCRTC, &mut req)
}

/// The framebuffer `GETCRTC` on `crtc` reports through `c`.
fn getcrtc_fb(c: &Client, crtc: u32) -> u32 {
    let mut res = DrmModeGetCrtc {
        set_connectors_ptr: 0,
        count_connectors: 0,
        crtc_id: crtc,
        fb_id: 0,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 0,
        mode: [0; 68],
    };
    c.ioctl(DRM_IOCTL_MODE_GETCRTC, &mut res).expect("GETCRTC");
    res.fb_id
}

/// **Each card's CRTC has its own framebuffer**, as each `drm_device` has its
/// own `crtc->primary->state->fb`. A frame set and flipped on `card1` is what
/// `card1`'s `GETCRTC` reads back, and it is not on `card0`'s CRTC, not on the
/// panel, and its `RMFB` does not turn the panel off. With one framebuffer for
/// the machine, a client on the second card rebound `card0`'s CRTC and blitted
/// over its desktop.
#[test]
fn a_frame_on_card1_stays_on_card1() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);
    let c1 = Client::open(1);
    let c0 = Client::open(0);

    let buf = c1.create_dumb(64, 16);
    let fb = c1.addfb2(&buf);
    assert_eq!(setcrtc(&c1, 2101, 2102, fb), Ok(0), "SETCRTC on card1");
    assert_eq!(getcrtc_fb(&c1, 2101), fb, "card1 reads its own frame back");
    assert_ne!(getcrtc_fb(&c0, 2001), fb, "card0's CRTC took card1's frame");
    assert_eq!(drm::crtc_fb_on(drm::PANEL_CARD), 0);
    assert_ne!(
        drm::panel_fb_for_test(),
        fb,
        "card1's frame was blitted onto the panel"
    );

    let back = c1.addfb2(&c1.create_dumb(64, 16));
    c1.page_flip(2101, back, 7).expect("PAGE_FLIP on card1");
    assert_eq!(getcrtc_fb(&c1, 2101), back);
    assert_ne!(drm::panel_fb_for_test(), back, "and so was its flip");

    let blanked = drm::crtc_blanked();
    c1.rmfb(back).expect("RMFB");
    assert_eq!(
        getcrtc_fb(&c1, 2101),
        0,
        "RMFB of card1's scanout unbinds it"
    );
    assert_eq!(drm::crtc_blanked(), blanked, "and leaves the panel alone");
}

/// The other way round: the panel's frame is not what `card1` reports.
#[test]
fn a_frame_on_card0_is_not_card1s() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);
    let c0 = Client::open(0);
    let c1 = Client::open(1);

    let fb = c0.addfb2(&c0.create_dumb(64, 16));
    assert_eq!(setcrtc(&c0, 2001, 2002, fb), Ok(0), "SETCRTC on card0");
    assert_eq!(getcrtc_fb(&c0, 2001), fb);
    assert_eq!(getcrtc_fb(&c1, 2101), 0, "card1 reported card0's frame");
}

/// `SETPLANE` with `fb_id` on `plane`/`crtc` of the node `c` has open,
/// scanning out the whole 64x16 fb at the origin.
fn setplane(c: &Client, plane: u32, crtc: u32, fb_id: u32) -> Result<usize> {
    let mut req = DrmModeSetPlane {
        plane_id: plane,
        crtc_id: crtc,
        fb_id,
        flags: 0,
        crtc_x: 0,
        crtc_y: 0,
        crtc_w: 64,
        crtc_h: 16,
        src_x: 0,
        src_y: 0,
        src_h: 16 << 16,
        src_w: 64 << 16,
    };
    c.ioctl(DRM_IOCTL_MODE_SETPLANE, &mut req)
}

/// **`SETPLANE` measures `possible_crtcs` against the node's own CRTCs.**
/// The mask bit is the CRTC's index in the list `GETRESOURCES` gave on this
/// node (`drm_crtc_mask` counts in one device), and that is what `GETPLANE`
/// advertises. The index was taken in the whole machine's list, where
/// `card1`'s only CRTC is not first, so its own primary plane on its own
/// CRTC was "not usable on this CRTC", EINVAL.
#[test]
fn setplane_on_card1_uses_card1s_crtc_index() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);
    let c1 = Client::open(1);
    let fb = c1.addfb2(&c1.create_dumb(64, 16));
    assert_eq!(
        setplane(&c1, 2103, 2101, fb),
        Ok(0),
        "card1's plane on card1's CRTC"
    );
    let c0 = Client::open(0);
    let fb0 = c0.addfb2(&c0.create_dumb(64, 16));
    assert_eq!(
        setplane(&c0, 2003, 2001, fb0),
        Ok(0),
        "and card0's on card0's"
    );
}

/// **`SETCRTC` bounds its connector list by the node's own connectors**
/// (`dev->mode_config.num_connector`). `card1` has one, so a list of two is
/// EINVAL before any id in it is read; it was measured against every card's
/// connectors together, and took the list.
#[test]
fn setcrtc_connector_count_is_the_nodes_own() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);
    let c1 = Client::open(1);
    let fb = c1.addfb2(&c1.create_dumb(64, 16));
    let connectors = [2102u32, 2102];
    let mut req = DrmModeGetCrtc {
        set_connectors_ptr: connectors.as_ptr() as u64,
        count_connectors: 2,
        crtc_id: 2101,
        fb_id: fb,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 1,
        mode: make_modeinfo(64, 16),
    };
    assert_eq!(
        c1.ioctl(DRM_IOCTL_MODE_SETCRTC, &mut req),
        Err(FsError::InvalidParam),
        "two connectors on a card that has one"
    );
    assert_eq!(setcrtc(&c1, 2101, 2102, fb), Ok(0), "its one connector");
}

/// `DPMS` = `value` on connector `conn` through `c`.
fn set_dpms(c: &Client, conn: u32, value: u64) -> Result<usize> {
    let mut req = DrmModeObjSetProperty {
        value,
        prop_id: PROP_DPMS,
        obj_id: conn,
        obj_type: DRM_MODE_OBJECT_CONNECTOR,
    };
    c.ioctl(DRM_IOCTL_MODE_OBJ_SETPROPERTY, &mut req)
}

/// **DPMS on the second card's connector stays on the second card.** It
/// blanked the panel, which is the first card's: a compositor turning off
/// the monitor on `card1` turned off the desktop on `card0`. And each
/// connector reads back its own card's level.
#[test]
fn dpms_off_on_card1_leaves_the_panel_lit() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);
    let c0 = Client::open(0);
    let c1 = Client::open(1);
    let fb = c0.addfb2(&c0.create_dumb(64, 16));
    assert_eq!(setcrtc(&c0, 2001, 2002, fb), Ok(0));
    let panel_blanked = drm::crtc_blanked();

    assert_eq!(set_dpms(&c1, 2102, 3), Ok(0), "DPMS Off on card1");
    let after = drm::crtc_blanked();
    let dpms0 = connector_props(0, 2002, false)[0];
    let dpms1 = connector_props(1, 2102, false)[0];
    let vblank0 = drm::crtc_blanked_on(0);
    let vblank1 = drm::crtc_blanked_on(1);
    assert_eq!(set_dpms(&c1, 2102, 0), Ok(0), "and On again");
    let back = drm::crtc_blanked_on(1);

    assert!(!panel_blanked);
    assert!(!after, "card1's DPMS blanked card0's panel");
    assert_eq!(dpms0, (PROP_DPMS, 0), "card0 still reads On");
    assert_eq!(dpms1, (PROP_DPMS, 3), "card1 reads its own Off");
    assert!(!vblank0 && vblank1, "only card1's pipe is off");
    assert!(!back);
}

/// **`GETCRTC` on the second card reads the second card's pipe.** With the
/// panel turned off by its own compositor (SETCRTC with no mode on
/// `card0`), `card1`'s CRTC, which a client just set, still reports its fb
/// and a mode. Both came from the panel's enable, so it read back empty.
#[test]
fn getcrtc_on_card1_does_not_follow_the_panels_enable() {
    let screen = kms_emu::attach(64, 16);
    let _table = NodeTable;
    let _cards = two_scanout_cards(&screen);
    let c0 = Client::open(0);
    let c1 = Client::open(1);
    let mut off = DrmModeGetCrtc {
        set_connectors_ptr: 0,
        count_connectors: 0,
        crtc_id: 2001,
        fb_id: 0,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: 0,
        mode: [0; 68],
    };
    assert_eq!(c0.ioctl(DRM_IOCTL_MODE_SETCRTC, &mut off), Ok(0));
    let fb = c1.addfb2(&c1.create_dumb(64, 16));
    assert_eq!(setcrtc(&c1, 2101, 2102, fb), Ok(0));
    let mut res = DrmModeGetCrtc {
        crtc_id: 2101,
        ..off
    };
    c1.ioctl(DRM_IOCTL_MODE_GETCRTC, &mut res).expect("GETCRTC");
    assert_eq!(res.fb_id, fb, "card1's fb");
    assert_eq!(res.mode_valid, 1, "and the mode set on it");
}
