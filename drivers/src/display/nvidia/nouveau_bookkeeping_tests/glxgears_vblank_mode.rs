//! `glxgears` under `vblank_mode=0`, as this kernel sees it: the fixed
//! per-frame ioctl sequence of a zink/NVK client on X11 (DRI3 with
//! explicit sync) against a labwc that composites at the refresh and
//! flips through the NVC57E ladder. No pixels and no GPU: the fake RM's
//! direct-submit channels, the PBDMA of `run_gpu`, the syncobj table
//! and the fake display front end, all on the test clock.
//!
//! One thread, virtual time:
//! - The client draws into a swapchain of `IMAGES` buffers. A frame is
//!   EXEC(wait = the image's acquire semaphore, sig = the swapchain
//!   timeline at the frame's point); the GPU is a serial engine that
//!   lands each frame `render_us` after the one before. The acquire
//!   semaphore is built the way Mesa's `wsi_create_sync_for_image_syncobj`
//!   builds it: the image's previous present AND the compositor's release
//!   of it, merged and imported into the semaphore.
//! - Every present is a commit for the compositor. It serves a commit
//!   once the frame's point has landed (its `SYNCOBJ_EVENTFD`) and, when
//!   the commit replaces the buffer it held, lets the old one go: through
//!   the fence of the pass still reading it, or at once (wlroots
//!   `wlr_buffer_unlock`).
//! - At every vblank it renders the buffer it holds (EXEC on the
//!   compositor's channel, waiting on that frame's point) and flips.
//! - The compositor is one thread: while it is inside an ioctl it serves
//!   nothing, so an ioctl that waits is time the client's buffers stay
//!   held. That is the coupling `vblank_mode=0` at 60 fps was made of.
//!
//! The surfaceflip globals these drive (`SERIAL` over there) sit behind
//! the same `crate::test_globals::LOCK` every test here takes, so one
//! `LOCK.lock()` covers them: taking it twice would be a self-deadlock.
//!
//! A child of `nouveau_bookkeeping_tests` for the harness; a file of its
//! own because the parent is at its size ceiling (`xtask tamano`).

use super::super::rm_host_shims::{reset_fake_hwflip, FAKE_HWFLIP};
use super::*;
use crate::nvme::nvme_queue::test_clock;
use crate::scheme::syncobj;
use std::collections::VecDeque;

/// zink on X11 acquires up to `minImageCount + 1` images: three.
const IMAGES: usize = 3;
/// The client's GPU work per frame: 500 frames a second unthrottled.
const RENDER_US: u64 = 2_000;
/// The compositor's pass over the scene.
const COMPOSITE_US: u64 = 1_000;
/// A 60 Hz panel.
const VBLANK_US: u64 = 16_667;
/// How long the display front end takes to fetch a flip: most of a
/// frame, what the NVC57E flip used to wait out inside the ioctl.
const FETCH_US: u64 = 15_000;
const FRAMES: u64 = 240;
const FB: u32 = 7;
const H_MEMORY: u32 = 0x1234;
/// A client waiting longer than this for a buffer is a kernel that
/// lost the release, not a slow panel.
const STUCK_US: u64 = 1_000_000;

/// How the kernel's fence waits look for the point they are parked
/// on.
///
/// A client blocked in `SYNCOBJ_WAIT` does NOT see its buffer come
/// free the instant the compositor releases it: there is no interrupt
/// behind a syncobj on this hardware, so the wait is a poll, and what
/// the client actually sees is its next probe. Every wait on this
/// path used to probe on a flat 1 ms tick, which is more than a
/// glxgears frame costs the GPU -- so the poll, not the card, was
/// setting the frame rate. This is the knob that shows it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Poll {
    /// What the kernel does now: a few yields, then a sleep that
    /// starts at the timer's arming floor and backs off
    /// ([`syncobj::fence_poll_step`]).
    Backoff,
    /// The flat tick it replaced, in microseconds.
    FixedTick(u64),
}

/// How many times one probe of a parked wait walks the pending-fence
/// list.
///
/// `SYNCOBJ_WAIT` and the atomic commit's fence both have an async
/// pre-wait in `drm_scheme.rs` that loops "look, sleep, look". Every
/// look used to be TWO walks of the table: a `poll_pending()` and
/// then the `wait_ready()` right behind it, which takes the same lock
/// and runs the same `resolve_locked`. A walk is not bookkeeping --
/// it reads the landing zone of every fence still in flight, and a
/// landing zone is uncached pinned sysmem, so each read leaves the
/// CPU. This is the knob that shows what the second walk cost.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Resolve {
    /// One walk per look: what the pre-waits do now.
    Once,
    /// The `poll_pending()` + `wait_ready()` pair they used to do.
    Duplicated,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Swap {
    /// `vblank_mode=0`: present as soon as the frame is drawn.
    Immediate,
    /// `vblank_mode=1`: the next frame starts once the compositor has
    /// taken this one to the panel.
    Vsync,
}

/// The compositor's pass over the scene, on the GPU.
struct Pass {
    fence: u32,
    image: usize,
    lands_at: u64,
}

struct Desktop<'a> {
    gpu: &'a NvidiaGpu,
    ch_client: u32,
    ch_comp: u32,
    /// The context index each of the two holds. The compositor is a DRM
    /// client like the other one now, so neither has a fixed one.
    ctx_client: u32,
    ctx_comp: u32,
    render_us: u64,
    composite_us: u64,
    swap: Swap,
    poll: Poll,
    resolve: Resolve,
    /// The swapchain timeline: frame `f` signals point `f + 1`.
    present_tl: u32,
    /// Per image, the compositor's release timeline: use `u` of the
    /// image is released at point `u`.
    release_tl: [u32; IMAGES],
    /// Per image, the acquire semaphore Mesa imports the merge into.
    sem: [u32; IMAGES],
    uses: [u64; IMAGES],
    last_point: [Option<u64>; IMAGES],
    /// Frames on the client's GPU: `(point, lands_at)`.
    client_queue: VecDeque<(u64, u64)>,
    client_landed: u64,
    client_gpu_free_at: u64,
    /// Commits the compositor has not served yet: `(image, point)`.
    inbox: VecDeque<(usize, u64)>,
    /// The buffer the compositor holds for its next pass.
    held: Option<(usize, u64)>,
    pass: Option<Pass>,
    comp_busy_until: u64,
    /// The highest point the compositor has taken to the panel.
    comp_consumed: u64,
    next_vblank: u64,
    commits_served: u64,
    frames_composited: u64,
    flips: u64,
    flip_cost_max_us: u64,
    client_stalls: u64,
    releases_through_a_fence: u64,
}

/// The desktop's GPU: the fake RM's direct submit, the panel on this
/// GPU, `nvidia.surfaceflip` opted in and the compositor's output
/// buffer registered as a VRAM framebuffer.
fn desktop_gpu() -> NvidiaGpu {
    let gpu = gpu_rm_ladder();
    reset_fake_hwflip();
    FAKE_HWFLIP.lock().fetch_delay_us = FETCH_US;
    for c in [
        &SURFACEFLIP_FLIPS,
        &SURFACEFLIP_DRAIN_WAITS,
        &SURFACEFLIP_DRAIN_US,
        &SURFACEFLIP_DRAIN_MAX_US,
        &SURFACEFLIP_SUBMIT_MAX_US,
        &SURFACEFLIP_STUCK,
        &SURFACEFLIP_BUSY_REFUSED,
    ] {
        c.store(0, Ordering::Relaxed);
    }
    test_clock::set(1_000_000);
    // Every read of the clock is a microsecond: an ioctl that polls
    // costs what it polls, and one that waits costs what it waits.
    test_clock::set_auto_advance(1);
    nv::set_surfaceflip_enabled(true);
    set_boot_fb_info(0x1000, 1920, 1080, 1920 * 4);
    assert!(gpu.drives_boot_display());
    gpu.kms_framebuffers.lock().push(NvidiaKmsFramebuffer {
        id: FB,
        handle_id: 1,
        width: 1920,
        height: 1080,
        pitch: 1920 * 4,
        phys_addr: 0,
        size: 0,
        h_memory: H_MEMORY,
        vram_offset: Some(0),
        block_linear: None,
    });
    super::super::surfaceflip_tests::back_with_gem(1);
    gpu
}

impl<'a> Desktop<'a> {
    fn new(gpu: &'a NvidiaGpu, swap: Swap) -> Self {
        let ch_comp = client_with_pushbuf(gpu, COMP);
        let ch_client = client_with_pushbuf(gpu, A);
        let ctx_comp = ctx_of(gpu, COMP).unwrap().0;
        let ctx_client = ctx_of(gpu, A).unwrap().0;
        let now = test_clock::now();
        Desktop {
            gpu,
            ch_client,
            ch_comp,
            ctx_client,
            ctx_comp,
            render_us: RENDER_US,
            composite_us: COMPOSITE_US,
            swap,
            poll: Poll::Backoff,
            resolve: Resolve::Once,
            present_tl: syncobj::create(false),
            release_tl: core::array::from_fn(|_| syncobj::create(false)),
            sem: core::array::from_fn(|_| syncobj::create(false)),
            uses: [0; IMAGES],
            last_point: [None; IMAGES],
            client_queue: VecDeque::new(),
            client_landed: 0,
            client_gpu_free_at: now,
            inbox: VecDeque::new(),
            held: None,
            pass: None,
            comp_busy_until: now,
            comp_consumed: 0,
            next_vblank: now + VBLANK_US,
            commits_served: 0,
            frames_composited: 0,
            flips: 0,
            flip_cost_max_us: 0,
            client_stalls: 0,
            releases_through_a_fence: 0,
        }
    }

    fn now() -> u64 {
        test_clock::now()
    }

    /// The next moment anything happens: a landing, a vblank, or the
    /// compositor back from an ioctl with commits waiting.
    fn next_event(&self) -> u64 {
        let mut t = self.next_vblank;
        if let Some(&(_, at)) = self.client_queue.front() {
            t = t.min(at);
        }
        if let Some(p) = &self.pass {
            t = t.min(p.lands_at);
        }
        if !self.inbox.is_empty() && self.comp_busy_until > Self::now() {
            t = t.min(self.comp_busy_until);
        }
        t
    }

    /// Move the clock to `target`, handling every event on the way,
    /// in order. The clock never moves backwards.
    fn advance_to(&mut self, target: u64) {
        loop {
            let next = self.next_event();
            if next > target {
                break;
            }
            if next > Self::now() {
                test_clock::set(next);
            }
            self.events_due();
        }
        if target > Self::now() {
            test_clock::set(target);
        }
        self.serve_commits();
    }

    /// One turn of a parked fence wait: let time pass to this
    /// wait's next probe, handling every event on the way.
    ///
    /// A yield costs no wall clock, so the waiter sees the next
    /// event as it happens; a sleep means the waiter is blind until
    /// it wakes, however early the thing it waits for arrived.
    /// One look of a parked wait, the way the async pre-wait in
    /// `drm_scheme.rs` takes it: the `wait_ready` that answers, and
    /// under [`Resolve::Duplicated`] the redundant `poll_pending`
    /// that used to run in front of it.
    fn look(&self, handle: u32) -> bool {
        if self.resolve == Resolve::Duplicated {
            syncobj::poll_pending();
        }
        matches!(
            syncobj::wait_ready(&[handle], None, true, Self::now() + 1_000),
            Some(Ok(_))
        )
    }

    fn poll_wait(&mut self, probes: &mut u32) {
        let delay = match self.poll {
            Poll::Backoff => match syncobj::fence_poll_step(*probes) {
                syncobj::PollStep::Yield => 0,
                syncobj::PollStep::Sleep { us } => us,
            },
            Poll::FixedTick(us) => us,
        };
        *probes = probes.saturating_add(1);
        if delay == 0 {
            let next = self.next_event();
            self.advance_to(next);
        } else {
            let wake = Self::now() + delay;
            self.advance_to(wake);
        }
    }

    fn events_due(&mut self) {
        let now = Self::now();
        while let Some(&(point, at)) = self.client_queue.front() {
            if at > now {
                break;
            }
            self.client_queue.pop_front();
            let fetched = run_gpu_frames(self.ctx_client, 1);
            assert!(
                fetched.iter().any(|f| matches!(f, Fetched::Release { .. })),
                "frame {}: no fence behind it on the client's ring ({:?})",
                point,
                fetched
            );
            syncobj::poll_pending();
            self.client_landed = point;
        }
        if self.pass.as_ref().is_some_and(|p| p.lands_at <= now) {
            let fetched = run_gpu_frames(self.ctx_comp, 1);
            assert!(
                fetched.iter().any(|f| matches!(f, Fetched::Release { .. })),
                "the compositor's pass left no fence on its ring ({:?})",
                fetched
            );
            syncobj::poll_pending();
            let p = self.pass.take().unwrap();
            assert!(syncobj::destroy(p.fence));
        }
        if self.next_vblank <= now {
            self.vblank();
        }
        self.serve_commits();
    }

    /// The output's frame event: render what is held, flip.
    fn vblank(&mut self) {
        self.next_vblank += VBLANK_US;
        let Some((image, point)) = self.held else {
            return;
        };
        if self.pass.is_some() {
            // The previous pass is still on the GPU: this frame is
            // skipped, as wlroots skips it.
            return;
        }
        let fence = syncobj::create(false);
        assert_eq!(
            exec(
                self.gpu,
                COMP,
                self.ch_comp,
                &[push(PUSH_VA, 16)],
                &[sync_tl(self.present_tl, point)],
                &[sync(fence)]
            ),
            Ok(0),
            "the compositor's pass over frame {}",
            point
        );
        self.pass = Some(Pass {
            fence,
            image,
            lands_at: Self::now() + self.composite_us,
        });
        let before = Self::now();
        assert!(self.gpu.page_flip(FB), "flip {} refused", self.flips);
        let cost = Self::now().wrapping_sub(before);
        self.flip_cost_max_us = self.flip_cost_max_us.max(cost);
        self.flips += 1;
        self.frames_composited += 1;
        self.comp_consumed = self.comp_consumed.max(point);
        self.comp_busy_until = Self::now();
    }

    /// The compositor's event loop: every commit whose frame has
    /// landed, in order.
    fn serve_commits(&mut self) {
        if Self::now() < self.comp_busy_until {
            return;
        }
        while let Some(&(image, point)) = self.inbox.front() {
            match syncobj::wait_ready(
                &[self.present_tl],
                Some(&[point]),
                true,
                Self::now() + 1_000,
            ) {
                Some(Ok(_)) => {}
                None | Some(Err(syncobj::WaitOutcome::Timeout)) => break,
                Some(Err(_)) => panic!("frame {}: the swapchain timeline vanished", point),
            }
            assert!(
                self.client_landed >= point,
                "frame {}: the compositor's eventfd fired while the GPU was still \
                 drawing it (landed up to {})",
                point,
                self.client_landed
            );
            self.inbox.pop_front();
            if let Some((old, _)) = self.held.replace((image, point)) {
                self.release(old);
            }
            self.commits_served += 1;
        }
    }

    /// wlroots lets go of the buffer a commit replaced: through the
    /// fence of the pass still reading it, or at once.
    fn release(&mut self, image: usize) {
        let point = self.uses[image];
        let reading = self
            .pass
            .as_ref()
            .filter(|p| p.image == image && p.lands_at > Self::now())
            .map(|p| p.fence);
        let ok = match reading {
            Some(fence) => {
                self.releases_through_a_fence += 1;
                syncobj::transfer(self.release_tl[image], point, fence, 1)
            }
            None => syncobj::timeline_signal(self.release_tl[image], point),
        };
        assert!(ok, "release of image {} at point {}", image, point);
    }

    /// One glxgears frame: acquire, draw, present.
    fn frame(&mut self, f: u64) {
        let image = (f as usize) % IMAGES;
        let point = f + 1;
        let mut waits = Vec::new();
        if let Some(prev) = self.last_point[image] {
            // Mesa: the image's previous present AND its release,
            // merged, imported into the acquire semaphore, and the
            // surrogate closed on the spot.
            let merged = syncobj::merge_fences(&[
                (self.present_tl, prev),
                (self.release_tl[image], self.uses[image]),
            ]);
            assert!(syncobj::import_snapshot(self.sem[image], merged, 1));
            assert!(syncobj::destroy(merged));
            let t0 = Self::now();
            let mut stalled = false;
            let mut probes = 0u32;
            loop {
                if self.look(self.sem[image]) {
                    break;
                }
                assert!(
                    syncobj::query(self.sem[image]).is_some(),
                    "frame {}: the acquire semaphore of image {} vanished",
                    f,
                    image
                );
                stalled = true;
                assert!(
                    Self::now().wrapping_sub(t0) < STUCK_US,
                    "frame {}: image {} (use {}) was never released to the client",
                    f,
                    image,
                    self.uses[image]
                );
                self.poll_wait(&mut probes);
            }
            if stalled {
                self.client_stalls += 1;
            }
            waits.push(sync(self.sem[image]));
        }
        // Drawing into a buffer the compositor holds, or is still
        // reading, is a torn desktop.
        assert_ne!(
            self.held.map(|h| h.0),
            Some(image),
            "frame {}: draws into image {} while the compositor holds it",
            f,
            image
        );
        if let Some(p) = &self.pass {
            assert!(
                !(p.image == image && p.lands_at > Self::now()),
                "frame {}: draws into image {} while the compositor's pass is still reading it",
                f,
                image
            );
        }
        assert_eq!(
            exec(
                self.gpu,
                A,
                self.ch_client,
                &[push(PUSH_VA, 16)],
                &waits,
                &[sync_tl(self.present_tl, point)]
            ),
            Ok(0),
            "frame {}",
            f
        );
        let start = self.client_gpu_free_at.max(Self::now());
        let lands_at = start + self.render_us;
        self.client_gpu_free_at = lands_at;
        self.client_queue.push_back((point, lands_at));
        self.uses[image] += 1;
        self.last_point[image] = Some(point);
        self.inbox.push_back((image, point));
        self.serve_commits();
        if self.swap == Swap::Vsync {
            let t0 = Self::now();
            let mut probes = 0u32;
            while self.comp_consumed < point {
                assert!(
                    Self::now().wrapping_sub(t0) < STUCK_US,
                    "frame {} never reached the panel",
                    f
                );
                self.poll_wait(&mut probes);
            }
        }
    }

    /// `frames` frames of glxgears; the frame rate they made.
    fn run(&mut self, frames: u64) -> f64 {
        let t0 = Self::now();
        for f in 0..frames {
            self.frame(f);
        }
        while let Some(&(_, at)) = self.client_queue.front() {
            self.advance_to(at);
        }
        let elapsed = Self::now().wrapping_sub(t0);
        frames as f64 * 1_000_000.0 / elapsed as f64
    }

    fn finish(mut self) {
        if let Some(at) = self.pass.as_ref().map(|p| p.lands_at) {
            self.advance_to(at);
        }
        assert!(self.pass.is_none());
        assert!(syncobj::destroy(self.present_tl));
        for h in self.release_tl.iter().chain(self.sem.iter()) {
            assert!(syncobj::destroy(*h));
        }
        self.gpu.nouveau_release_process(A);
        self.gpu.nouveau_release_process(COMP);
        test_clock::set_auto_advance(0);
        nv::set_surfaceflip_enabled(false);
        assert_eq!(FAKE_RM.lock().bad, 0);
    }
}

/// What the second walk of the pending-fence list cost a frame.
///
/// A client parked on its acquire semaphore takes several looks per
/// frame, and every look used to run `poll_pending()` and then
/// `wait_ready()`: the same lock twice, the same `resolve_locked`
/// twice, and -- the part that leaves the CPU -- the landing zone of
/// every fence still in flight read twice. Removing the first of the
/// two changes no answer the wait can give, because the second one
/// resolves the table itself before it reads it. This pins that: the
/// same desktop, the same frames, the same frame rate, and fewer
/// trips to the fence (about three a frame here, and one lock
/// acquisition a look, which this bench cannot price).
#[test]
fn a_parked_wait_walks_the_pending_fences_once_a_look_and_not_twice() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();

    let run = |resolve: Resolve| {
        let gpu = desktop_gpu();
        let mut d = Desktop::new(&gpu, Swap::Immediate);
        d.resolve = resolve;
        // The same Turing-sized frame the poll-tick measurement uses:
        // short enough that the client really does park on its
        // acquire semaphore every frame.
        d.render_us = 100;
        syncobj::FENCE_READS.store(0, Ordering::Relaxed);
        let settled = syncobj::table_len();
        let fps = d.run(FRAMES);
        // Mesa builds and closes a surrogate syncobj every frame. If
        // the closed ones piled up, every linear walk of the table
        // would get longer with every frame the desktop runs -- the
        // kind of slowdown that only shows after an hour of uptime,
        // which is exactly when nobody is looking. The desktop's own
        // handles (a present timeline, and a release timeline and an
        // acquire semaphore per image) are what `settled` counts.
        assert!(
            syncobj::table_len() <= settled + IMAGES,
            "{:?}: the table went from {} to {} objects over {} frames",
            resolve,
            settled,
            syncobj::table_len(),
            FRAMES
        );
        let reads = syncobj::FENCE_READS.load(Ordering::Relaxed);
        let stalls = d.client_stalls;
        assert_eq!(
            d.commits_served, FRAMES,
            "{:?}: a present was lost",
            resolve
        );
        d.finish();
        (fps, reads, stalls)
    };

    let (old_fps, old_reads, old_stalls) = run(Resolve::Duplicated);
    let (new_fps, new_reads, new_stalls) = run(Resolve::Once);

    // Without a stall there is no parked wait and this measures
    // nothing at all.
    assert!(old_stalls > 0 && new_stalls > 0, "the client never waited");

    // The answer does not change: same frames on the panel, same
    // rate. Only the work behind each look does.
    assert!(
        (old_fps - new_fps).abs() / old_fps < 0.02,
        "{:.0} -> {:.0} fps: dropping the second walk changed what the wait answers",
        old_fps,
        new_fps
    );
    // Measured: 6957 -> 6238 over 240 frames, about three reads a
    // frame. Not half, and the reason is worth keeping written down:
    // `poll_pending()` bails out on a lock-free counter when no
    // hardware fence is in flight, and most looks of this desktop
    // fall in that window. What it always paid, in flight or not, was
    // the second acquisition of the table lock -- and that one is not
    // counted here, because a uniprocessor bench cannot measure a
    // lock the other CPU wants. Two saved reads a frame is the floor
    // that a reinstated `poll_pending()` cannot clear -- and the floor
    // checked below is one, because the zone cache absorbed part of
    // what the second walk used to cost: it reads a zone once per
    // resolve whichever resolve asked, so the duplicate's second walk
    // now finds the word already in hand more often than not. Measured
    // over these 240 frames after that change: 19.0 -> 17.0.
    assert!(
        old_reads >= new_reads + FRAMES,
        "{} -> {} reads of a fence landing zone over {} frames \
         ({:.1} -> {:.1} a frame): the second walk is still there",
        old_reads,
        new_reads,
        FRAMES,
        old_reads as f64 / FRAMES as f64,
        new_reads as f64 / FRAMES as f64
    );

    // And the ceiling, which is what holds the other half of this
    // change: `resolve_locked` runs its passes to a fixed point, and
    // it used to re-read every landing zone on every pass although
    // what the later passes re-decide is whether a landed fence is
    // still HELD, not whether it landed. And what the cache holds is
    // the WORD, not a verdict, so two fences of one channel -- one
    // semaphore word, two payloads -- cost one read and not two.
    // Measured over these 240 frames: 26.0 reads a frame with no
    // cache at all, 24.0 with a verdict cached per (address,
    // payload), 17.0 with the word cached per address. The ceiling
    // sits between the last two, so a cache that goes back to keying
    // on the payload fails here.
    assert!(
        new_reads <= FRAMES * 18,
        "{:.1} reads of a fence landing zone a frame: a resolve is \
         reading the same zone more than once again",
        new_reads as f64 / FRAMES as f64
    );
}

/// The measurement this whole knob exists for: the same desktop,
/// the same GPU, the same compositor, and the only difference is how
/// soon a client parked in `SYNCOBJ_WAIT` looks at its fence again.
///
/// With the flat 1 ms tick every one of the client's acquire stalls
/// was rounded up to a millisecond, so a 2 ms frame became ~3 ms and
/// the frame rate landed near 300 -- the number Moebius measures on
/// his own card, from a kernel whose GPU work is far faster than 2 ms
/// and whose frame rate was therefore set almost entirely by this
/// tick. With the backoff the first probes cost no timer at all, so
/// the client sees the release when it happens and the rate goes back
/// to the GPU's own.
#[test]
fn the_fence_poll_tick_and_not_the_gpu_was_setting_the_frame_rate() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();

    let rate = |poll: Poll| {
        let gpu = desktop_gpu();
        let mut d = Desktop::new(&gpu, Swap::Immediate);
        d.poll = poll;
        // A glxgears frame on a Turing card, not the 2 ms the other
        // tests use: 100 us is well under the old poll tick, which is
        // the whole point -- a client slower than the tick hides it,
        // a client faster than it is paced by it.
        d.render_us = 100;
        let fps = d.run(FRAMES);
        let stalls = d.client_stalls;
        assert_eq!(d.commits_served, FRAMES, "{:?}: a present was lost", poll);
        d.finish();
        (fps, stalls)
    };

    let (old_fps, old_stalls) = rate(Poll::FixedTick(1_000));
    let (new_fps, new_stalls) = rate(Poll::Backoff);

    // The client really does park on its fence in both runs: without
    // stalls this measures nothing at all.
    // The client really does park on its fence in both runs: without
    // stalls this measures nothing at all.
    assert!(old_stalls > 0 && new_stalls > 0, "the client never waited");

    // What each run spends per frame, against the 100 us the GPU
    // needs. Everything above that is the client sitting on a fence
    // that had already landed, waiting to be allowed to look.
    let old_us = 1_000_000.0 / old_fps;
    let new_us = 1_000_000.0 / new_fps;
    assert!(
        old_us > 400.0,
        "{:.0} us a frame on a flat 1 ms tick: the tick is no longer what it was",
        old_us
    );
    assert!(
        new_us < 120.0,
        "{:.0} us a frame with the backoff, for 100 us of GPU work: \
         the client is still being paced by its poll",
        new_us
    );
    assert!(
        new_fps > old_fps * 3.0,
        "{:.0} -> {:.0} fps ({:.0} -> {:.0} us a frame), which is not worth the code",
        old_fps,
        new_fps,
        old_us,
        new_us
    );
}

/// The frame rate is the GPU's, not the panel's: a 2 ms frame gives
/// ~500 fps against a 60 Hz compositor whose flips take the front end
/// 15 ms to fetch. Nothing the client or the compositor asks of the
/// kernel waits for a vblank.
#[test]
fn glxgears_with_vblank_mode_0_runs_at_the_speed_of_the_gpu_not_of_the_panel() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();
    let gpu = desktop_gpu();
    let mut d = Desktop::new(&gpu, Swap::Immediate);
    let fps = d.run(FRAMES);
    assert!(
        fps > 400.0,
        "{:.0} fps: the client is paced by something other than its own frames",
        fps
    );
    assert_eq!(
        d.commits_served, FRAMES,
        "every present reached the compositor"
    );
    // ~29 vblanks in 480 ms: one flip each, none of them waiting
    // for the panel, and no drain before the next one either (the
    // front end had a whole frame to fetch).
    assert!(
        (25..=32).contains(&d.flips),
        "{} flips in {} frames",
        d.flips,
        FRAMES
    );
    assert!(
        d.flip_cost_max_us < 200,
        "a flip cost {} us of the compositor's time",
        d.flip_cost_max_us
    );
    assert_eq!(SURFACEFLIP_FLIPS.load(Ordering::Relaxed), d.flips);
    assert_eq!(SURFACEFLIP_DRAIN_WAITS.load(Ordering::Relaxed), 0);
    assert_eq!(SURFACEFLIP_STUCK.load(Ordering::Relaxed), 0);
    assert_eq!(SURFACEFLIP_BUSY_REFUSED.load(Ordering::Relaxed), 0);
    d.finish();
}

/// The same client with `vblank_mode=1`: one frame per vblank,
/// exactly the refresh, and every frame reaches the panel.
#[test]
fn glxgears_with_vblank_mode_1_runs_at_exactly_the_refresh() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();
    let gpu = desktop_gpu();
    let mut d = Desktop::new(&gpu, Swap::Vsync);
    let fps = d.run(FRAMES);
    assert!((fps - 60.0).abs() < 0.5, "{:.2} fps with vsync", fps);
    assert_eq!(d.commits_served, FRAMES);
    assert_eq!(d.flips, FRAMES, "one flip per frame");
    assert_eq!(d.client_stalls, 0, "with vsync the images are always free");
    d.finish();
}

/// A compositor pass that reads a buffer for most of a frame: the
/// release rides the pass's fence, and the client, three images
/// deep, waits for exactly that image and no other -- never drawing
/// into one the GPU is still sampling.
#[test]
fn the_client_never_draws_into_a_buffer_the_compositor_is_still_reading() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();
    let gpu = desktop_gpu();
    let mut d = Desktop::new(&gpu, Swap::Immediate);
    d.composite_us = 12_000;
    let fps = d.run(FRAMES);
    assert!(
        d.releases_through_a_fence > 0,
        "no release ever waited for a pass"
    );
    assert!(
        d.client_stalls > 0,
        "the client never had to wait for a release"
    );
    assert!(fps > 200.0, "{:.0} fps", fps);
    assert_eq!(d.commits_served, FRAMES);
    d.finish();
}

/// A scene heavier than a frame (30 ms on the GPU): the compositor
/// takes a frame only once it has landed, the panel repeats the last
/// one meanwhile, and the rate is the GPU's 33 fps -- below the
/// refresh, but not snapped to a divisor of it.
#[test]
fn a_frame_reaches_the_compositor_only_once_the_gpu_has_drawn_it() {
    let _g = LOCK.lock();
    let _live = LiveBytes::hold();
    let gpu = desktop_gpu();
    let mut d = Desktop::new(&gpu, Swap::Immediate);
    d.render_us = 30_000;
    let fps = d.run(60);
    assert!((fps - 33.3).abs() < 1.0, "{:.2} fps", fps);
    assert_eq!(d.commits_served, 60);
    assert!(d.flips > 60, "the panel kept refreshing between frames");
    d.finish();
}
