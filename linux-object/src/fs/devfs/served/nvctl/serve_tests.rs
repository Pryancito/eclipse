//! The life of an RM a process serves, as the kernel sees it: who may serve
//! one, what refuses it, what it makes reachable (its system memory, its
//! OS events, its loans) and what its going takes away again.
//!
//! The process here is a FIFO nobody answers on: nothing in this file
//! calls the RM, so nothing waits for an answer.

extern crate std;

use super::super::wire::{MSG, SLOTS, SLOT_LEN};
use super::*;
use crate::fs::devfs::drm;
use zcore_drivers::display::nvctl::remote::{hello_of, ServedCard};
use zcore_drivers::display::nvctl::Card;

/// The process's id, as its gateway names it; no other test serves one.
const SERVER: u64 = 0x5e_0001;

/// The one GPU the process says it has, up.
fn hello() -> Vec<u8> {
    let card = Card {
        minor: 0,
        domain: 0,
        bus: 0x5b,
        slot: 0,
        device_id: 0x1f06,
        reg_address: 0,
        reg_size: 0,
        fb_address: 0,
        fb_size: 0,
        instance: Some(0),
    };
    hello_of(
        true,
        &[ServedCard {
            card,
            gpu_id: 0x5b00,
            uuid: Some([0x5b; 16]),
        }],
    )
}

fn server() -> Server {
    Server {
        owns: Arc::new(|_, _| None),
        lend: Arc::new(|_| None),
        id: SERVER,
    }
}

/// The memory the process pinned: one page, at physical 0x8000.
fn pinned() -> (Arc<VmObject>, SystemVmo) {
    let vmo = VmObject::new_paged(1);
    let mine = vmo.clone();
    let system: SystemVmo =
        Arc::new(move |start, len| (start == 0x8000 && len <= 4096).then(|| mine.clone()));
    (vmo, system)
}

fn fifo_and_window() -> (Arc<Fifo>, Arc<Fifo>, Arc<VmObject>) {
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    (ours, theirs, window)
}

fn root() -> LinuxProcess {
    LinuxProcess::new(rcore_fs_ramfs::RamFS::new(), 0)
}

/// `nvidia.nvidiactl` on for the test, put back after.
struct NvctlOn(bool);
impl NvctlOn {
    fn new(on: bool) -> Self {
        let was = zcore_drivers::display::nvctl::enabled();
        zcore_drivers::display::nvctl::set_enabled(on);
        NvctlOn(was)
    }
}
impl Drop for NvctlOn {
    fn drop(&mut self) {
        zcore_drivers::display::nvctl::set_enabled(self.0);
    }
}

fn errno(r: LxResult<ServedRm>) -> Option<i32> {
    r.err().map(|e| e as i32)
}

#[test]
fn a_served_rm_is_reachable_until_its_process_goes() {
    let _globals = drm::test_globals::lock();
    let _on = NvctlOn::new(true);
    let (ours, _theirs, window) = fifo_and_window();
    let (vmo, system) = pinned();
    assert!(system_vmo(0x8000, 4096).is_none(), "no RM in a process yet");

    let rm = serve_rm(&root(), ours, window, &hello(), server(), system).expect("served");
    assert!(rm.look(), "its process is there");
    assert!(remote::is_server(SERVER));
    assert!(!remote::is_server(SERVER + 1));
    // Its GPU is a card of the RM's now.
    assert!(zcore_drivers::display::nvctl::cards()
        .iter()
        .any(|c| c.bus == 0x5b && c.device_id == 0x1f06));
    // A system-memory mapping is the memory the process pinned, the very
    // VMO; memory it did not pin maps as nothing.
    match system_vmo(0x8000, 4096) {
        Some(Some(got)) => assert!(Arc::ptr_eq(&got, &vmo)),
        other => panic!(
            "expected the pinned VMO, got {:?}",
            other.map(|o| o.is_some())
        ),
    }
    assert!(matches!(system_vmo(0x9000, 4096), Some(None)));
    // A loan it was never lent is not its to give back.
    assert!(!give_back(SERVER, 77));
    // Only the server posts OS events.
    assert!(!post_event(SERVER + 1, 0, None));

    rm.gone();
    assert!(!rm.look(), "the link is closed");
    assert!(!remote::is_server(SERVER));
    assert!(system_vmo(0x8000, 4096).is_none(), "and its memory with it");
    assert!(!give_back(SERVER, 77));
}

#[test]
fn a_second_process_cannot_serve_an_rm_while_one_does() {
    let _globals = drm::test_globals::lock();
    let _on = NvctlOn::new(true);
    // Made before any RM is served: a process's root file system lists
    // the RM's GPU nodes, and asking a served RM that nobody answers here
    // would wait out the link's patience.
    let (one, two, three) = (root(), root(), root());
    let (a, _a_end, wa) = fifo_and_window();
    let (_, sa) = pinned();
    let first = serve_rm(&one, a, wa, &hello(), server(), sa).expect("served");
    let (b, _b_end, wb) = fifo_and_window();
    let (_, sb) = pinned();
    let second = serve_rm(&two, b, wb, &hello(), server(), sb);
    assert_eq!(errno(second), Some(LxError::EEXIST as i32));
    first.gone();
    // Once it is gone another may.
    let (c, _c_end, wc) = fifo_and_window();
    let (_, sc) = pinned();
    let again = serve_rm(&three, c, wc, &hello(), server(), sc).expect("served again");
    again.gone();
}

#[test]
fn what_cannot_serve_an_rm_is_refused_before_anything_is_served() {
    let _globals = drm::test_globals::lock();
    let _on = NvctlOn::new(true);

    // A process without CAP_SYS_ADMIN.
    let proc = root();
    proc.change_capabilities(|caps| {
        caps.effective &= !(1u64 << crate::process::CAP_SYS_ADMIN);
        Ok(())
    })
    .unwrap();
    let (f, _e, w) = fifo_and_window();
    let (_, s) = pinned();
    assert_eq!(
        errno(serve_rm(&proc, f, w, &hello(), server(), s)),
        Some(LxError::EPERM as i32)
    );

    // A hello that does not parse.
    let (f, _e, w) = fifo_and_window();
    let (_, s) = pinned();
    assert_eq!(
        errno(serve_rm(&root(), f, w, b"no", server(), s)),
        Some(LxError::EINVAL as i32)
    );

    // No /dev/nvidiactl on this boot.
    zcore_drivers::display::nvctl::set_enabled(false);
    let (f, _e, w) = fifo_and_window();
    let (_, s) = pinned();
    assert_eq!(
        errno(serve_rm(&root(), f, w, &hello(), server(), s)),
        Some(LxError::ENODEV as i32)
    );

    assert!(!remote::is_server(SERVER), "none of them is serving");
    assert!(system_vmo(0x8000, 4096).is_none());
}

#[test]
fn a_driver_process_is_told_the_boot_display_and_its_switches() {
    // What the process reads when it starts: both encode to something it
    // can parse, of the size it expects.
    assert_eq!(boot_display().len(), BOOT_DISPLAY_LEN);
    let flags = driver_flags();
    assert!(!flags.is_empty());
}
