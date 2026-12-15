//! Whether Xwayland FLIPS an X11 client's frames to the compositor or COPIES
//! them, told from the dma-buf traffic the kernel already sees.
//!
//! A GL/Vulkan client under Xwayland (zink -> Vulkan WSI -> DRI3/Present)
//! hands each swapchain image to Xwayland once: the client exports it
//! (`PRIME_HANDLE_TO_FD`) and Xwayland imports it (`PRIME_FD_TO_HANDLE`).
//! What Xwayland does next with every frame decides the frame rate:
//!
//! - **Flip** (`xwl_present_flip`): Xwayland wraps the client's buffer in a
//!   `wl_buffer` -- it EXPORTS the object again (`gbm_bo_get_fd_for_plane`)
//!   and the COMPOSITOR imports it. A flip completes on one round trip to the
//!   compositor, so an unthrottled client runs at thousands of frames a
//!   second, as on Linux.
//! - **Copy** (`present_execute_copy`): Xwayland copies the buffer into the
//!   window's own pixmap and the frame only completes at the next msc, which
//!   for a window that does not flip is Xwayland's `TIMER_LEN_COPY` (17 ms):
//!   about 52-58 frames a second whatever the GPU does.
//!
//! Which way it goes leaves three patterns, and each names a different
//! fault:
//!
//! 1. Xwayland re-exports the client's buffers and the compositor imports
//!    them: flips are POSSIBLE. Not proof of flips: `xwl_present_check_flip`
//!    calls `xwl_pixmap_get_wl_buffer` (re-export + compositor import) before
//!    its geometry/clip checks, so a refused flip leaves the same trace. On
//!    real hw (2026-12-14) this read "FLIP" while Xwayland touched only 7
//!    sync files in 3 s: a handful of flips, then copies.
//! 2. Xwayland re-exports them (on every frame: the `wl_buffer` is only kept
//!    when it was made) and the compositor never imports one:
//!    `xwl_pixmap_get_wl_buffer` built the dma-buf parameters and then found
//!    the format/modifier missing from the compositor's dma-buf feedback.
//! 3. Xwayland never re-exports them: `xwl_present_check_flip` refused the
//!    flip before it reached the `wl_buffer` (geometry, clipping, a
//!    redirected window, no implicit or explicit sync).
//!
//! The answer is one `dmesg` line per client, once its pattern has had a few
//! seconds to show, and again only if the pattern changes. Nothing here
//! changes what any ioctl does.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use kernel_hal::sync::Mutex;

/// How long after Xwayland first imports a client's buffer the pattern is
/// judged: long enough for the first frames to have been presented.
const SETTLE_US: u64 = 3_000_000;

/// Objects remembered at most; past this the table starts over (a leak
/// guard, not a limit anyone should reach: a swapchain is 3-4 images).
const MAX_OBJECTS: usize = 4096;

/// Clients remembered at most.
const MAX_CLIENTS: usize = 32;

/// The process name Xwayland runs under.
fn is_xwayland(comm: &str) -> bool {
    comm == "Xwayland" || comm.ends_with("/Xwayland")
}

/// What the dma-buf traffic says Xwayland does with a client's frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The compositor imported the client's buffers from Xwayland.
    Flip,
    /// Xwayland re-exported the buffers and the compositor never took one.
    WlBufferRefused,
    /// Xwayland never re-exported them: the flip was refused before.
    CopyBeforeWlBuffer,
}

impl Verdict {
    fn says(self) -> &'static str {
        match self {
            Verdict::Flip => {
                "FLIP POSSIBLE: the compositor imported the client's buffers from Xwayland's \
                 wl_buffers -- that only says xwl_pixmap_get_wl_buffer ran (check_flip makes the \
                 wl_buffer BEFORE its geometry/clip checks), not that frames are flipped; with a \
                 compositor without linux-drm-syncobj each real flip costs Xwayland a sync-file \
                 import + export, so 'Xwayland' sync files far below 2 per frame mean COPIES"
            }
            Verdict::WlBufferRefused => {
                "COPY: Xwayland tries to flip (re-exports the buffers) but the compositor never \
                 imports one -- the wl_buffer was refused, most likely a format/modifier missing \
                 from the compositor's dma-buf feedback; each frame waits for Xwayland's 17 ms timer"
            }
            Verdict::CopyBeforeWlBuffer => {
                "COPY: Xwayland never re-exports the buffers -- xwl_present_check_flip refused the \
                 flip before the wl_buffer (size, clipping, redirected window or no sync); each \
                 frame waits for Xwayland's 17 ms timer"
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Client {
    pid: u64,
    comm: String,
    /// When Xwayland first imported one of its buffers, 0 before.
    first_xw_import_us: u64,
    xw_imports: u64,
    xw_exports: u64,
    compositor_imports: u64,
    /// Sync files Xwayland took from or put on the client's buffers.
    xw_sync_files: u64,
    /// Sync files the client put on its own buffers (one per present under
    /// implicit sync).
    client_sync_files: u64,
    reported: Option<Verdict>,
}

impl Client {
    fn verdict(&self) -> Verdict {
        if self.compositor_imports > 0 {
            Verdict::Flip
        } else if self.xw_exports > 0 {
            Verdict::WlBufferRefused
        } else {
            Verdict::CopyBeforeWlBuffer
        }
    }
}

#[derive(Default)]
struct Watch {
    /// nouveau handle -> the pid whose buffer it is (its first exporter
    /// that is not Xwayland).
    origin: BTreeMap<u32, u64>,
    clients: Vec<Client>,
}

impl Watch {
    fn client(&mut self, pid: u64) -> Option<&mut Client> {
        self.clients.iter_mut().find(|c| c.pid == pid)
    }

    fn export(&mut self, pid: u64, comm: &str, handle: u32) {
        if is_xwayland(comm) {
            if let Some(&owner) = self.origin.get(&handle) {
                if owner != pid {
                    if let Some(c) = self.client(owner) {
                        c.xw_exports += 1;
                    }
                }
            }
            return;
        }
        if self.origin.contains_key(&handle) {
            return;
        }
        if self.origin.len() >= MAX_OBJECTS {
            self.origin.clear();
        }
        self.origin.insert(handle, pid);
        if self.client(pid).is_none() {
            if self.clients.len() >= MAX_CLIENTS {
                self.clients.remove(0);
            }
            self.clients.push(Client {
                pid,
                comm: String::from(comm),
                ..Client::default()
            });
        }
    }

    fn import(&mut self, pid: u64, comm: &str, handle: u32, now_us: u64) {
        let Some(&owner) = self.origin.get(&handle) else {
            return;
        };
        if owner == pid {
            return;
        }
        let xwayland = is_xwayland(comm);
        let Some(c) = self.client(owner) else {
            return;
        };
        if xwayland {
            super::x11_pace::activate();
            c.xw_imports += 1;
            if c.first_xw_import_us == 0 {
                c.first_xw_import_us = now_us.max(1);
            }
        } else if c.xw_imports > 0 {
            // Anyone else importing an X11 client's buffer is the
            // compositor taking it from Xwayland's wl_buffer.
            c.compositor_imports += 1;
        }
    }

    fn sync_file(&mut self, pid: u64, comm: &str, handle: u32) {
        let Some(&owner) = self.origin.get(&handle) else {
            return;
        };
        let xwayland = is_xwayland(comm);
        let Some(c) = self.client(owner) else {
            return;
        };
        if owner == pid {
            c.client_sync_files += 1;
        } else if xwayland {
            c.xw_sync_files += 1;
        }
    }

    /// Lines for the clients whose pattern has settled and is new.
    fn due(&mut self, now_us: u64) -> Vec<String> {
        let mut lines = Vec::new();
        for c in &mut self.clients {
            if c.first_xw_import_us == 0 || now_us.saturating_sub(c.first_xw_import_us) < SETTLE_US
            {
                continue;
            }
            let v = c.verdict();
            if c.reported == Some(v) {
                continue;
            }
            c.reported = Some(v);
            lines.push(alloc::format!(
                "[x11-present] pid {} ({}): {} [Xwayland imports={} re-exports={}, compositor \
                 imports={}, sync files: client={} Xwayland={}]",
                c.pid,
                c.comm,
                v.says(),
                c.xw_imports,
                c.xw_exports,
                c.compositor_imports,
                c.client_sync_files,
                c.xw_sync_files,
            ));
        }
        lines
    }
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Watch) -> R) -> R {
    let mut g = WATCH.lock();
    f(g.get_or_insert_with(Watch::default))
}

fn emit(lines: Vec<String>) {
    for line in lines {
        kernel_hal::klog_warn!("{}", line);
    }
}

fn now_us() -> u64 {
    kernel_hal::timer::timer_now().as_micros() as u64
}

/// The pid and name of the calling process, or `None` outside one.
fn caller() -> Option<(u64, String)> {
    use zircon_object::object::KernelObject;
    let t = kernel_hal::thread::get_current_thread()?
        .downcast::<zircon_object::task::Thread>()
        .ok()?;
    let p = t.proc();
    Some((p.id(), p.name()))
}

/// `PRIME_HANDLE_TO_FD` of the nouveau object `handle` by the caller.
pub fn on_export(handle: u32) {
    let Some((pid, comm)) = caller() else { return };
    let now = now_us();
    emit(with(|w| {
        w.export(pid, &comm, handle);
        w.due(now)
    }));
}

/// `PRIME_FD_TO_HANDLE` that resolved to the nouveau object `handle`.
pub fn on_import(handle: u32) {
    let Some((pid, comm)) = caller() else { return };
    let now = now_us();
    emit(with(|w| {
        w.import(pid, &comm, handle, now);
        w.due(now)
    }));
}

/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE` on a dma-buf of
/// the nouveau object `handle`: per-frame traffic, which is also what lets
/// a settled pattern be reported while the client keeps running.
pub fn on_sync_file(handle: u32) {
    let Some((pid, comm)) = caller() else { return };
    let now = now_us();
    emit(with(|w| {
        w.sync_file(pid, &comm, handle);
        w.due(now)
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: u64 = 10;
    const XW: u64 = 20;
    const COMP: u64 = 30;

    fn shared(w: &mut Watch, handles: &[u32]) {
        for &h in handles {
            w.export(CLIENT, "glmark2", h);
            w.import(XW, "Xwayland", h, 1_000);
        }
    }

    #[test]
    fn nothing_is_said_before_the_pattern_settles() {
        let mut w = Watch::default();
        shared(&mut w, &[1, 2, 3]);
        assert!(w.due(1_000 + SETTLE_US - 1).is_empty());
        assert_eq!(w.due(1_000 + SETTLE_US).len(), 1);
    }

    #[test]
    fn a_client_xwayland_never_re_exports_is_copied_before_the_wl_buffer() {
        let mut w = Watch::default();
        shared(&mut w, &[1, 2, 3]);
        for _ in 0..50 {
            w.sync_file(XW, "Xwayland", 1);
        }
        let lines = w.due(10_000_000);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("never re-exports"), "{}", lines[0]);
        assert!(lines[0].contains("pid 10 (glmark2)"), "{}", lines[0]);
        assert!(lines[0].contains("Xwayland=50"), "{}", lines[0]);
    }

    #[test]
    fn re_exports_nobody_imports_are_a_refused_wl_buffer() {
        let mut w = Watch::default();
        shared(&mut w, &[1, 2, 3]);
        for _ in 0..40 {
            w.export(XW, "Xwayland", 2);
        }
        let lines = w.due(10_000_000);
        assert!(
            lines[0].contains("compositor never imports"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("re-exports=40"), "{}", lines[0]);
    }

    #[test]
    fn the_compositor_taking_the_buffer_is_a_flip_and_a_change_is_said_again() {
        let mut w = Watch::default();
        shared(&mut w, &[1, 2, 3]);
        assert!(w.due(10_000_000)[0].contains("never re-exports"));
        w.export(XW, "Xwayland", 1);
        w.import(COMP, "labwc", 1, 10_000_000);
        let lines = w.due(10_000_001);
        assert!(lines[0].contains("FLIP"), "{}", lines[0]);
        assert!(w.due(20_000_000).is_empty(), "said once per pattern");
    }

    #[test]
    fn a_wayland_client_the_compositor_imports_is_not_an_x11_client() {
        let mut w = Watch::default();
        w.export(CLIENT, "es2gears", 7);
        w.import(COMP, "labwc", 7, 1_000);
        assert!(w.due(100_000_000).is_empty());
    }

    #[test]
    fn xwayland_exporting_its_own_buffers_makes_it_no_client() {
        let mut w = Watch::default();
        w.export(XW, "Xwayland", 9);
        w.import(COMP, "labwc", 9, 1_000);
        assert!(w.clients.is_empty());
        assert!(w.due(100_000_000).is_empty());
    }

    #[test]
    fn a_self_import_counts_for_nothing() {
        let mut w = Watch::default();
        w.export(CLIENT, "glmark2", 4);
        w.import(CLIENT, "glmark2", 4, 1_000);
        assert_eq!(w.clients[0].xw_imports, 0);
        assert!(w.due(100_000_000).is_empty());
    }
}
