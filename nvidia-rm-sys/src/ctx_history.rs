//! What the RM did to each per-process GR context, for the FECS hang report.
//!
//! A FECS context-switch hang in RESTORE with no MMU fault is a context
//! image, or a buffer the context needs, gone or unmapped from under a
//! context that is still scheduled. On hardware it hit only one process's
//! context (Firefox's, while glmark2 ran) and never with Firefox closed.
//! Several NVK devices of one process share that process's context here
//! (one RM channel; each device allocates its own class objects on it and
//! frees them when it goes), which Linux never does: there every device has
//! its own channel. So the question the next hang has to answer is what
//! happened to the hung context before it: which class objects came and
//! went, and with which status.
//!
//! Every [`crate::rm_init`] entry that builds, primes, adds to, takes from
//! or frees a context records one line here, per `(device, ctx)`; the hang
//! report prints the hung context's last [`KEEP`] lines.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use lock::Mutex;

/// Lines kept per context.
pub const KEEP: usize = 24;

/// Contexts remembered at most (across devices).
const MAX_CTXS: usize = 64;

struct Ctx {
    device: u32,
    ctx: u32,
    lines: VecDeque<String>,
}

static HISTORY: Mutex<Vec<Ctx>> = Mutex::new(Vec::new());

/// One event on context `ctx` of `device`.
pub fn record(device: u32, ctx: u32, what: core::fmt::Arguments<'_>) {
    let ms = crate::hooks::clock_ns() / 1_000_000;
    let line = alloc::format!("{}.{:03} s {}", ms / 1000, ms % 1000, what);
    let mut h = HISTORY.lock();
    let i = match h.iter().position(|c| c.device == device && c.ctx == ctx) {
        Some(i) => i,
        None => {
            if h.len() >= MAX_CTXS {
                h.remove(0);
            }
            h.push(Ctx {
                device,
                ctx,
                lines: VecDeque::new(),
            });
            h.len() - 1
        }
    };
    let lines = &mut h[i].lines;
    if lines.len() >= KEEP {
        lines.pop_front();
    }
    lines.push_back(line);
}

/// The recorded lines of context `ctx` of `device`, oldest first.
pub fn lines(device: u32, ctx: u32) -> Vec<String> {
    HISTORY
        .lock()
        .iter()
        .find(|c| c.device == device && c.ctx == ctx)
        .map(|c| c.lines.iter().cloned().collect())
        .unwrap_or_default()
}

/// The recorded lines of context `ctx` on every device that has one,
/// each prefixed with its device, oldest first per device.
pub fn lines_any_device(ctx: u32) -> Vec<String> {
    let h = HISTORY.lock();
    let mut out = Vec::new();
    for c in h.iter().filter(|c| c.ctx == ctx) {
        for l in c.lines.iter() {
            out.push(alloc::format!("dev{} {}", c.device, l));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_lines_per_context() {
        for i in 0..(KEEP as u32 + 3) {
            record(90, 4, format_args!("class_alloc #{}", i));
        }
        record(90, 5, format_args!("ctx_alloc"));
        let l = lines(90, 4);
        assert_eq!(l.len(), KEEP);
        assert!(l[0].ends_with("class_alloc #3"));
        assert!(l[KEEP - 1].ends_with(&alloc::format!("class_alloc #{}", KEEP + 2)));
        assert_eq!(lines(90, 5).len(), 1);
        assert!(lines(91, 4).is_empty());
        assert!(lines_any_device(5).iter().any(|l| l.starts_with("dev90 ")));
    }
}
