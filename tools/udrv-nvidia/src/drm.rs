//! The card this process drives, served to the kernel's DRM core
//! (`ECLIPSE_DRM_SERVE`): every call the core makes of it is a request on
//! the node's FIFO, answered by `drm_remote::answer` on the driver, which
//! is the kernel's own driver and does not know the difference.
use std::sync::{Arc, Mutex};

use udrivers::served::{Msg, Node, SLOT_LEN};
use zcore_drivers::scheme::drm_remote::{self, EINVAL};
use zcore_drivers::scheme::{times, DrmScheme};

/// Serve `card` until the kernel lets go of it. Only returns then, with
/// why; `Err` when it could not be served at all.
pub fn serve(card: Arc<dyn DrmScheme>) -> Result<String, String> {
    reaper(&card);
    let node = Node::serve_drm(&drm_remote::hello(&*card))?;
    let why = node.run_pool(WORKERS, waits, |node, req| {
        let answer = if matches!(
            req.op,
            drm_remote::op::CONSOLE_BRINGUP
                | drm_remote::op::CONSOLE_GR_LADDER
                | drm_remote::op::NVKMS_LOAD
        ) {
            crate::stderr_log::loud(|| reply(&*card, node, req))
        } else {
            reply(&*card, node, req)
        };
        if req.op == drm_remote::op::NVKMS_LOAD {
            nvkms_timers(&card);
        }
        // A file closing, a process gone: told, and answered by nothing.
        (req.reqid != NO_REPLY).then_some(answer)
    });
    Ok(format!("{why}"))
}

/// The threads a card's requests that wait are answered on: as many as
/// programs submitting to it at once, near enough. The kernel has 16 in
/// flight at most.
const WORKERS: usize = 4;

/// Whether request `req` may wait in the driver, and goes to a thread of
/// its own ([`Node::run_pool`]): a bind, which waits for the fences it is
/// given; a wait for the buffer to be idle; a wait for the vertical blank.
/// The rest answer at once, and a close or a process gone must stay in the
/// FIFO's order.
///
/// An EXEC answers at once too. The kernel slept on its CPU waits before
/// it sent it (`exec_wait_sleep`, EIO when they time out), and the waits
/// left to it go to the GPU, so it does not wait here. Handing it to a
/// thread of the pool cost more than the whole submit: ~180 us of 265 in
/// QEMU, for an EXEC that did nothing.
fn waits(req: &Msg) -> bool {
    const DRM_TYPE: u64 = 0x64;
    const WAIT_VBLANK_NR: u64 = 0x3a;
    // `DRM_COMMAND_BASE + DRM_NOUVEAU_*` (`nouveau_drm.h`): GEM_CPU_PREP
    // is 0x42 there, not 0x04. With 0x04 the pool took nr 0x44, which no
    // driver arm waits on (GROBJ_ALLOC), and a CPU_PREP -- which waits up to 30 s for every
    // process that maps the buffer -- was answered on the thread that reads
    // the FIFO, holding back every other request to the card meanwhile.
    const NOUVEAU_GEM_CPU_PREP: u64 = 0x40 + 0x42;
    const NOUVEAU_VM_BIND: u64 = 0x40 + 0x11;
    match req.op {
        drm_remote::op::WAIT_VBLANK => true,
        drm_remote::op::IOCTL if (req.a >> 8) & 0xff == DRM_TYPE => matches!(
            req.a & 0xff,
            WAIT_VBLANK_NR | NOUVEAU_GEM_CPU_PREP | NOUVEAU_VM_BIND
        ),
        _ => false,
    }
}

/// The `reqid` of a message the kernel waits on no answer for
/// (`served::link::NO_REPLY`).
const NO_REPLY: u32 = u32::MAX;

/// The cards nvidia-modeset was asked to take (`drm_remote::op::NVKMS_LOAD`).
static NVKMS_CARDS: Mutex<Vec<Arc<dyn DrmScheme>>> = Mutex::new(Vec::new());

/// Between two looks at nvidia-modeset's timers: no less, so a timer due at
/// once does not spin a thread; no more, for a timer a later call queues
/// while the thread sleeps, since nothing wakes it.
const TIMERS_EVERY: std::ops::RangeInclusive<u64> = 1_000..=100_000;

/// Run nvidia-modeset's timers from now on, on a thread of their own: Linux
/// runs them from nvidia-modeset's kthread, and the kernel's driver from
/// the task that loaded it. They are one queue for every card, so one
/// thread, started by the first card asked; a card nvidia-modeset did not
/// take runs none (`nvkms_service` is `None`), and the next is asked.
fn nvkms_timers(card: &Arc<dyn DrmScheme>) {
    let mut cards = NVKMS_CARDS.lock().unwrap();
    let first = cards.is_empty();
    if !cards.iter().any(|c| Arc::ptr_eq(c, card)) {
        cards.push(card.clone());
    }
    drop(cards);
    if !first {
        return;
    }
    // Named, as every thread of the process, so that
    // `/proc/<pid>/task/<tid>/stat` says which one spends the CPU.
    crate::spawn_named("nv-timers", || loop {
        let cards = NVKMS_CARDS.lock().unwrap().clone();
        let next = cards.iter().filter_map(|card| card.nvkms_service()).min();
        let wait = next
            .unwrap_or(*TIMERS_EVERY.end())
            .clamp(*TIMERS_EVERY.start(), *TIMERS_EVERY.end());
        std::thread::sleep(std::time::Duration::from_micros(wait));
    });
}

/// The cards whose closed buffers the reaper thread frees.
static REAP_CARDS: Mutex<Vec<Arc<dyn DrmScheme>>> = Mutex::new(Vec::new());

/// Between two looks while something is waiting on a ring: soon, so the
/// memory goes back about when it would have inline; and while nothing is.
const REAP_BUSY_US: u64 = 1_000;
const REAP_IDLE_US: u64 = 5_000;

/// Free the closed buffers and dead contexts whose rings have passed them
/// from a thread of this process (`DrmScheme::reap_service`), as Linux runs
/// TTM's delayed destroy from a work queue: then no submit or close of any
/// program pays for another buffer's unmap and free in the RM. One thread
/// for every card, started with the first.
fn reaper(card: &Arc<dyn DrmScheme>) {
    let mut cards = REAP_CARDS.lock().unwrap();
    let first = cards.is_empty();
    if !cards.iter().any(|c| Arc::ptr_eq(c, card)) {
        cards.push(card.clone());
    }
    drop(cards);
    if !first {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    zcore_drivers::display::set_reaper_thread(true);
    crate::spawn_named("nv-reap", || loop {
        let cards = REAP_CARDS.lock().unwrap().clone();
        let busy = cards
            .iter()
            .fold(false, |busy, card| card.reap_service() | busy);
        let wait = if busy { REAP_BUSY_US } else { REAP_IDLE_US };
        std::thread::sleep(std::time::Duration::from_micros(wait));
    });
}

/// The requests answered so far, for `drm-check` to say how many calls an
/// ioctl costs.
pub static ANSWERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The card's flags ([`drm_remote::Flags::of`]) for a reply: asked again
/// for every reply but an EXEC's, which takes the last ones asked, asked
/// again every [`FLAGS_EVERY`] EXECs. They are a dozen calls of the driver,
/// some of them into the RM, and change only as the card comes up, which
/// is not when a program submits frame after frame.
fn flags_of(card: &dyn DrmScheme, exec: bool) -> u64 {
    static SEEN: Mutex<Vec<(usize, u64, u32)>> = Mutex::new(Vec::new());
    let key = card as *const dyn DrmScheme as *const () as usize;
    if exec {
        let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = seen.iter_mut().find(|e| e.0 == key) {
            entry.2 += 1;
            if entry.2 < FLAGS_EVERY {
                return entry.1;
            }
        }
    }
    let flags = drm_remote::Flags::of(card).0;
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    match seen.iter_mut().find(|e| e.0 == key) {
        Some(entry) => *entry = (key, flags, 0),
        None => seen.push((key, flags, 0)),
    }
    flags
}

/// How many EXECs take the flags last asked before they are asked again.
const FLAGS_EVERY: u32 = 64;

/// The answer to one request, its bytes put in its slot.
fn reply(card: &dyn DrmScheme, node: &Node, req: &Msg) -> Msg {
    ANSWERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let slot = node.slot_of(req);
    let carried = (req.len as usize).min(SLOT_LEN);
    let mut out = Vec::new();
    let exec = req.op == drm_remote::op::IOCTL && req.a as u32 == check::EXEC;
    let start = times::now();
    let result = drm_remote::answer(card, req.op, req.a, req.b, &slot[..carried], &mut out);
    let mut reply = Msg {
        op: req.op,
        reqid: req.reqid,
        // The card's flags, with every answer: the kernel reads them
        // under its DRM lock, where it must not call.
        fh: flags_of(card, exec) as u32,
        ..Msg::default()
    };
    if exec {
        // `/proc/gpulink`'s `drv exec` rows: where an EXEC's time goes.
        times::note(times::EXEC_ANSWER, start);
        times::send_due();
    }
    match result {
        Ok(word) if out.len() <= SLOT_LEN => {
            slot[..out.len()].copy_from_slice(&out);
            reply.a = word;
            reply.len = out.len() as u32;
        }
        Ok(_) => reply.b = (-(EINVAL as i64)) as u64,
        Err(errno) => reply.b = (-(errno as i64)) as u64,
    }
    reply
}

/// A card with nothing behind it, for `udrv-nvidia drm-check`: one CRTC
/// and one connector, by numbers no other card uses, and framebuffers
/// and flips it only counts.
pub mod check {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use zcore_drivers::scheme::drm::{DrmCaps, DrmConnector, DrmCrtc, DrmPlane};
    use zcore_drivers::scheme::{DrmScheme, Scheme};

    pub const CRTC: u32 = 0x5a_0031;

    /// `DRM_IOCTL_NOUVEAU_EXEC`: `_IOWR('d', 0x52, struct drm_nouveau_exec)`.
    pub const EXEC: u32 = 0xc028_6452;

    /// `struct drm_nouveau_exec`.
    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug, PartialEq)]
    pub struct Exec {
        pub channel: u32,
        pub push_count: u32,
        pub wait_count: u32,
        pub sig_count: u32,
        pub wait_ptr: u64,
        pub sig_ptr: u64,
        pub push_ptr: u64,
    }
    pub const CONNECTOR: u32 = 0x5a_0041;

    #[derive(Default)]
    pub struct Card {
        pub flips: AtomicU32,
        /// Buffers the kernel made and told it of, and then freed.
        pub imported: AtomicU32,
        pub freed: AtomicU32,
        /// The kernel asked which of an EXEC's waits are the CPU's.
        pub waits_asked: AtomicU32,
        /// Where it says it is on the bus: nowhere, but for `nvkms-check`,
        /// which the kernel asks what it asks the card of a GPU.
        pub place: Option<(u32, u8, u8, u8)>,
        /// It says it scans out the console: the card nvidia-modeset is
        /// asked for.
        pub console: bool,
        /// The times nvidia-modeset was asked for, and the phases of the
        /// boot its heads were asked at.
        pub nvkms_loads: AtomicU32,
        pub liveness: std::sync::Mutex<Vec<String>>,
        /// The kernel asked it to bring the console GPU up, and then for
        /// its GR ladder: a client can use it, as far as it says.
        pub brought_up: AtomicBool,
        pub ladder: AtomicBool,
    }

    impl Scheme for Card {
        fn name(&self) -> &str {
            "udrv-nvidia-check"
        }
    }

    impl DrmScheme for Card {
        fn get_caps(&self) -> DrmCaps {
            DrmCaps {
                has_3d: false,
                has_cursor: false,
                max_width: 1024,
                max_height: 768,
            }
        }
        // Its own monitors, so its node lists them, and no hardware KMS,
        // so the panel stays where it is.
        fn drives_own_display(&self) -> bool {
            true
        }
        fn pci_bdf(&self) -> Option<(u32, u8, u8, u8)> {
            self.place
        }
        fn is_console_gpu(&self) -> bool {
            self.console
        }
        /// As the NVIDIA driver answers: nothing for a GPU that does not
        /// scan out the console, and ready once the boot brought it up.
        fn console_gpu_ready(&self) -> Option<(bool, String)> {
            let up = self.brought_up.load(Ordering::Relaxed) && self.ladder.load(Ordering::Relaxed);
            self.console.then(|| (up, String::new()))
        }
        fn deferred_console_bringup(&self) -> String {
            if !self.console {
                return String::new();
            }
            self.brought_up.store(true, Ordering::Relaxed);
            "udrv-nvidia-check: asked to bring the console GPU up".into()
        }
        fn build_console_gr_ladder(&self) -> String {
            if !self.console {
                return String::new();
            }
            self.ladder.store(true, Ordering::Relaxed);
            "udrv-nvidia-check: asked for the console GPU's GR ladder".into()
        }
        fn nvkms_load(&self) -> Vec<String> {
            let time = self.nvkms_loads.fetch_add(1, Ordering::Relaxed) + 1;
            vec![format!(
                "udrv-nvidia-check: asked for nvidia-modeset, time {time}"
            )]
        }
        fn scanout_liveness(&self, phase: &str) -> String {
            self.liveness.lock().unwrap().push(phase.into());
            format!("[udrv-nvidia-check] {phase}: a card with no head\n")
        }
        fn create_fb(&self, handle: u32, _w: u32, _h: u32, _pitch: u32) -> Option<u32> {
            Some(0x5a_0000 + handle)
        }
        fn import_buffer(&self, h: zcore_drivers::scheme::drm::GemHandle) -> bool {
            self.imported.fetch_add(1, Ordering::Relaxed);
            h.phys_addr != 0
        }
        fn free_buffer(&self, _h: zcore_drivers::scheme::drm::GemHandle) {
            self.freed.fetch_add(1, Ordering::Relaxed);
        }
        /// Every wait of an `EXEC` is the CPU's, read from its array as
        /// the real driver reads it.
        fn exec_cpu_waits(&self, arg: usize, _pid: u64) -> Option<(Vec<u32>, Vec<u64>)> {
            self.waits_asked.fetch_add(1, Ordering::Relaxed);
            // SAFETY: what the kernel's end copied: the struct, and
            // `wait_count` waits where `wait_ptr` says.
            let e = unsafe { &*(arg as *const Exec) };
            if e.wait_count == 0 {
                return None;
            }
            let waits = unsafe {
                core::slice::from_raw_parts(e.wait_ptr as *const [u32; 4], e.wait_count as usize)
            };
            Some((waits.iter().map(|w| w[1]).collect(), vec![1; waits.len()]))
        }
        fn page_flip(&self, _fb: u32) -> bool {
            self.flips.fetch_add(1, Ordering::Relaxed);
            true
        }
        fn set_cursor(&self, _: u32, _: i32, _: i32, _: u32, _: u32) -> bool {
            false
        }
        fn wait_vblank(&self, crtc: u32) -> bool {
            crtc == CRTC
        }
        /// `EXEC` ([`Exec`]): the sum of its pushes' `va`, in `channel`,
        /// read from the arrays as the real driver reads them, through the
        /// pointers in its struct. Every other ioctl is ENOSYS.
        fn ioctl_file(&self, cmd: u32, arg: usize, _pid: u64, _file: usize) -> Result<usize, i32> {
            if cmd != EXEC {
                return Err(38);
            }
            // SAFETY: what the kernel's end copied: `_IOC_SIZE` bytes of
            // struct, and `push_count` pushes where `push_ptr` says.
            let e = unsafe { &mut *(arg as *mut Exec) };
            let pushes = match e.push_count {
                0 => &[][..],
                n => unsafe {
                    core::slice::from_raw_parts(e.push_ptr as *const [u64; 2], n as usize)
                },
            };
            e.channel = pushes.iter().map(|p| p[0] as u32).sum();
            Ok(0)
        }
        fn get_resources(&self) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
            (vec![], vec![CRTC], vec![CONNECTOR])
        }
        fn get_connector(&self, id: u32) -> Option<DrmConnector> {
            (id == CONNECTOR).then_some(DrmConnector {
                id,
                connected: true,
                mm_width: 300,
                mm_height: 200,
                connector_type: 14,
            })
        }
        fn get_crtc(&self, id: u32) -> Option<DrmCrtc> {
            (id == CRTC).then_some(DrmCrtc {
                id,
                fb_id: 0,
                x: 0,
                y: 0,
            })
        }
        fn get_plane(&self, _: u32) -> Option<DrmPlane> {
            None
        }
        fn get_planes(&self) -> Vec<u32> {
            vec![]
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `_IOC(dir, 'd', nr, size)` as libdrm encodes a DRM ioctl.
    fn ioc(nr: u64, size: u64) -> u64 {
        (3 << 30) | (size << 16) | (0x64 << 8) | nr
    }

    fn ioctl(cmd: u64) -> Msg {
        Msg {
            op: drm_remote::op::IOCTL,
            a: cmd,
            ..Msg::default()
        }
    }

    /// The requests that wait in the driver go to the pool, by the numbers
    /// `nouveau_drm.h` gives them; the ones that answer at once do not.
    #[test]
    fn the_requests_that_wait_are_the_ones_nouveau_numbers_so() {
        // DRM_IOCTL_NOUVEAU_GEM_CPU_PREP: nr 0x40 + 0x42, 16 bytes.
        assert!(waits(&ioctl(ioc(0x40 + 0x42, 16))), "GEM_CPU_PREP");
        // DRM_IOCTL_NOUVEAU_VM_BIND: nr 0x40 + 0x11.
        assert!(waits(&ioctl(ioc(0x40 + 0x11, 48))), "VM_BIND");
        // DRM_IOCTL_WAIT_VBLANK: core nr 0x3a.
        assert!(waits(&ioctl(ioc(0x3a, 24))), "WAIT_VBLANK");
        // GEM_INFO (0x40 + 0x44), GEM_NEW (0x40 + 0x40), EXEC (0x40 + 0x12)
        // and GEM_CPU_FINI (0x40 + 0x43) answer at once.
        for nr in [0x40 + 0x44, 0x40 + 0x40, 0x40 + 0x12, 0x40 + 0x43] {
            assert!(!waits(&ioctl(ioc(nr, 16))), "nr {nr:#x}");
        }
    }

    /// A console card whose flags change once the boot brings it up and
    /// builds its GR ladder.
    fn console_card() -> check::Card {
        check::Card {
            console: true,
            ..check::Card::default()
        }
    }

    const BRINGUP_FLAGS: u64 =
        drm_remote::Flags::DRIVES_OWN_DISPLAY | drm_remote::Flags::CONSOLE_GPU;

    /// Every reply but an EXEC's asks the card again, so a change shows at
    /// once.
    #[test]
    fn a_reply_that_is_not_an_exec_asks_the_card_every_time() {
        let card = console_card();
        assert_eq!(flags_of(&card, false), BRINGUP_FLAGS);
        assert!(!card.deferred_console_bringup().is_empty());
        assert!(!card.build_console_gr_ladder().is_empty());
        assert_eq!(
            flags_of(&card, false),
            BRINGUP_FLAGS | drm_remote::Flags::CONSOLE_READY
        );
    }

    /// An EXEC takes the flags last asked, and asks again only every
    /// `FLAGS_EVERY` EXECs: a frame's submit is not where the flags change.
    #[test]
    fn an_exec_takes_the_last_flags_until_its_turn_to_ask_again() {
        let card = console_card();
        assert_eq!(flags_of(&card, true), BRINGUP_FLAGS, "first: asked");
        card.deferred_console_bringup();
        card.build_console_gr_ladder();
        for n in 1..FLAGS_EVERY {
            assert_eq!(flags_of(&card, true), BRINGUP_FLAGS, "exec {n}: cached");
        }
        let ready = BRINGUP_FLAGS | drm_remote::Flags::CONSOLE_READY;
        assert_eq!(flags_of(&card, true), ready, "the 64th asks again");
        assert_eq!(flags_of(&card, true), ready);
    }

    /// A reply that is not an EXEC refreshes what the EXECs after it take.
    #[test]
    fn a_reply_that_asks_refreshes_what_the_next_execs_take() {
        let card = console_card();
        assert_eq!(flags_of(&card, true), BRINGUP_FLAGS);
        card.deferred_console_bringup();
        card.build_console_gr_ladder();
        assert_eq!(flags_of(&card, true), BRINGUP_FLAGS, "still cached");
        let ready = BRINGUP_FLAGS | drm_remote::Flags::CONSOLE_READY;
        assert_eq!(flags_of(&card, false), ready);
        assert_eq!(flags_of(&card, true), ready, "the EXEC takes the new ones");
    }

    /// Each card has its own: one card's EXECs do not hand out another's
    /// flags, whatever the number of cards.
    #[test]
    fn every_card_keeps_its_own_flags() {
        let cards: Vec<check::Card> = (0..3)
            .map(|i| check::Card {
                console: i == 1,
                ..check::Card::default()
            })
            .collect();
        for _ in 0..3 {
            for (i, card) in cards.iter().enumerate() {
                let want = if i == 1 {
                    BRINGUP_FLAGS
                } else {
                    drm_remote::Flags::DRIVES_OWN_DISPLAY
                };
                assert_eq!(flags_of(card, true), want, "card {i}");
            }
        }
    }

    /// The check card a `drm-check` serves: an EXEC sums its pushes' `va`
    /// into `channel`, read through the struct's pointers, and every other
    /// ioctl is ENOSYS.
    #[test]
    fn the_check_card_reads_an_exec_through_its_pointers() {
        let card = check::Card::default();
        let pushes: [[u64; 2]; 3] = [[5, 0], [7, 0], [30, 0]];
        let mut e = check::Exec {
            push_count: 3,
            push_ptr: pushes.as_ptr() as u64,
            ..check::Exec::default()
        };
        let arg = |e: &mut check::Exec| e as *mut check::Exec as usize;
        assert_eq!(card.ioctl_file(check::EXEC, arg(&mut e), 0, 0), Ok(0));
        assert_eq!(e.channel, 42);
        e.push_count = 0;
        assert_eq!(card.ioctl_file(check::EXEC, arg(&mut e), 0, 0), Ok(0));
        assert_eq!(e.channel, 0, "no pushes, nothing summed");
        assert_eq!(card.ioctl_file(0xc010_6440, arg(&mut e), 0, 0), Err(38));
    }

    #[test]
    fn the_check_card_says_every_wait_of_an_exec_is_the_cpus() {
        let card = check::Card::default();
        let waits: [[u32; 4]; 2] = [[0, 11, 0, 0], [0, 12, 0, 0]];
        let mut e = check::Exec {
            wait_count: 2,
            wait_ptr: waits.as_ptr() as u64,
            ..check::Exec::default()
        };
        let arg = |e: &mut check::Exec| e as *mut check::Exec as usize;
        assert_eq!(
            card.exec_cpu_waits(arg(&mut e), 0),
            Some((vec![11, 12], vec![1, 1]))
        );
        e.wait_count = 0;
        assert_eq!(card.exec_cpu_waits(arg(&mut e), 0), None);
        assert_eq!(
            card.waits_asked.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
    }

    /// Its one CRTC and connector, by numbers no other card uses, and
    /// nothing else.
    #[test]
    fn the_check_card_lists_one_crtc_and_one_connector() {
        let card = check::Card::default();
        assert_eq!(
            card.get_resources(),
            (vec![], vec![check::CRTC], vec![check::CONNECTOR])
        );
        assert!(card.get_connector(check::CONNECTOR).unwrap().connected);
        assert!(card.get_connector(check::CRTC).is_none());
        assert_eq!(card.get_crtc(check::CRTC).unwrap().id, check::CRTC);
        assert!(card.get_crtc(check::CONNECTOR).is_none());
        assert!(card.wait_vblank(check::CRTC));
        assert!(!card.wait_vblank(check::CRTC + 1));
        assert_eq!(card.create_fb(3, 1, 1, 4), Some(0x5a_0003));
        assert!(card.page_flip(1));
        assert_eq!(card.flips.load(std::sync::atomic::Ordering::Relaxed), 1);
        // Not a console card: asked to bring it up, it does nothing.
        assert!(card.deferred_console_bringup().is_empty());
        assert!(card.build_console_gr_ladder().is_empty());
        assert_eq!(card.console_gpu_ready(), None);
    }
}
