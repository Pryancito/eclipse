//! Where an `execve` spends its time, by stage, for `/proc/perf/kernel`.
//!
//! Every count is cumulative since boot and kept in relaxed atomics: a
//! reading before and after starting one program gives what that start cost,
//! and nothing here waits, locks or allocates on the exec path.
//!
//! The stages follow the order `sys_execve` runs them in. The program's own
//! segments ([`Stage::Segments`]) and its dynamic linker ([`Stage::Interp`])
//! are timed inside the loader, and the rest of the loader (stack, auxiliary
//! vector, relocation of a static-pie) is what [`Stage::Load`] has beyond
//! them. Time a stage waited on a disk is in it: the `file reads` line of
//! the same file says how much of the whole was the disk.

use alloc::string::String;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

/// A stage of an `execve`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Path lookup, permissions, `noexec`, the `#!` walk's targets.
    Resolve,
    /// The ELF preflight: headers read and checked, interpreters found.
    Preflight,
    /// The image: the file's page cache, or the whole file read into memory.
    Image,
    /// hunter's gates: exec policy, integrity digests, antivirus.
    Hunter,
    /// Waiting for the process's other threads to go (`de_thread`).
    DeThread,
    /// The program's segments mapped (inside [`Stage::Load`]).
    Segments,
    /// The dynamic linker or `#!` interpreter: read, appraised, mapped,
    /// relocated (inside [`Stage::Load`]).
    Interp,
    /// The whole loader: segments, interpreter, stack and the rest.
    Load,
    /// From the call to the moment the new program is about to run.
    Total,
}

const STAGES: [Stage; 9] = [
    Stage::Resolve,
    Stage::Preflight,
    Stage::Image,
    Stage::Hunter,
    Stage::DeThread,
    Stage::Segments,
    Stage::Interp,
    Stage::Load,
    Stage::Total,
];

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Stage::Resolve => "resolve",
            Stage::Preflight => "preflight",
            Stage::Image => "image",
            Stage::Hunter => "hunter",
            Stage::DeThread => "de_thread",
            Stage::Segments => "segments",
            Stage::Interp => "interp",
            Stage::Load => "load",
            Stage::Total => "total",
        }
    }
}

/// `(count, total ns, longest ns)` of each stage, in [`STAGES`] order.
static TIMES: [[AtomicU64; 3]; 9] = [const { [const { AtomicU64::new(0) }; 3] }; 9];

/// Note that `stage` took `took`.
pub fn note(stage: Stage, took: Duration) {
    let ns = took.as_nanos().min(u64::MAX as u128) as u64;
    let row = &TIMES[stage as usize];
    row[0].fetch_add(1, Ordering::Relaxed);
    row[1].fetch_add(ns, Ordering::Relaxed);
    row[2].fetch_max(ns, Ordering::Relaxed);
}

/// The time now, for [`Lap`] and [`since`].
pub fn now() -> Duration {
    kernel_hal::timer::timer_now()
}

/// The time from `start` to now.
pub fn since(start: Duration) -> Duration {
    now().saturating_sub(start)
}

/// A clock for consecutive stages: each [`lap`](Self::lap) notes the time
/// since the last one under its stage.
pub struct Lap(Duration);

impl Lap {
    /// Started now.
    pub fn start() -> Self {
        Self(now())
    }

    /// Note the time since the last lap under `stage`, and start the next.
    pub fn lap(&mut self, stage: Stage) {
        let t = now();
        note(stage, t.saturating_sub(self.0));
        self.0 = t;
    }
}

/// Why a program did not run from its page cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// `EXECLAZY=0`, or libos.
    Off,
    /// Not a regular file, or empty.
    NotFile,
    /// The file has no page cache to run from.
    NoCache,
    /// Not a 64-bit little-endian ELF: a 32-bit program, a `#!` script.
    NotElf64,
    /// A static program whose section table this does not read, or with
    /// more relocations than it copies.
    Static,
    /// Its headers lie past the first 256 KiB, or past its end.
    Headers,
}

const FALLBACKS: [Fallback; 6] = [
    Fallback::Off,
    Fallback::NotFile,
    Fallback::NoCache,
    Fallback::NotElf64,
    Fallback::Static,
    Fallback::Headers,
];

impl Fallback {
    fn name(self) -> &'static str {
        match self {
            Fallback::Off => "off",
            Fallback::NotFile => "not-file",
            Fallback::NoCache => "no-cache",
            Fallback::NotElf64 => "not-elf64",
            Fallback::Static => "static",
            Fallback::Headers => "headers",
        }
    }
}

/// Images run from the page cache, and their bytes.
static LAZY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Images read whole, and their bytes.
static WHOLE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Images read whole, by [`Fallback`].
static WHY: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// An image of `len` bytes runs from the page cache.
pub fn note_lazy(len: usize) {
    LAZY[0].fetch_add(1, Ordering::Relaxed);
    LAZY[1].fetch_add(len as u64, Ordering::Relaxed);
}

/// An image of `len` bytes was read whole, because of `why`.
pub fn note_whole(len: usize, why: Fallback) {
    WHOLE[0].fetch_add(1, Ordering::Relaxed);
    WHOLE[1].fetch_add(len as u64, Ordering::Relaxed);
    WHY[why as usize].fetch_add(1, Ordering::Relaxed);
}

/// What hunter's appraisals did: `[appraisals, integrity ns, integrity
/// bytes read, av ns, av bytes read, appraisals that read no byte]`.
static APPRAISALS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// One appraisal (a program's, an interpreter's, a boot spawn's): what its
/// integrity check and its antivirus scan each took and read. One that read
/// nothing had no digest to compare and no database to scan, or answered
/// from hunter's cache.
pub fn note_appraisal(integrity: Duration, integrity_bytes: u64, av: Duration, av_bytes: u64) {
    let ns = |d: Duration| d.as_nanos().min(u64::MAX as u128) as u64;
    APPRAISALS[0].fetch_add(1, Ordering::Relaxed);
    APPRAISALS[1].fetch_add(ns(integrity), Ordering::Relaxed);
    APPRAISALS[2].fetch_add(integrity_bytes, Ordering::Relaxed);
    APPRAISALS[3].fetch_add(ns(av), Ordering::Relaxed);
    APPRAISALS[4].fetch_add(av_bytes, Ordering::Relaxed);
    if integrity_bytes == 0 && av_bytes == 0 {
        APPRAISALS[5].fetch_add(1, Ordering::Relaxed);
    }
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

/// The `exec` lines of `/proc/perf/kernel`, or `None` before any `execve`.
pub fn lines() -> Option<String> {
    let total = &TIMES[Stage::Total as usize];
    let execs = total[0].load(Ordering::Relaxed);
    if execs == 0 {
        return None;
    }
    let mut s = String::new();
    let _ = write!(s, "exec stages:  {} execs, ms total/avg/longest:", execs);
    for stage in STAGES {
        let row = &TIMES[stage as usize];
        let (n, sum, max) = (
            row[0].load(Ordering::Relaxed),
            row[1].load(Ordering::Relaxed),
            row[2].load(Ordering::Relaxed),
        );
        let avg = if n > 0 { sum / n } else { 0 };
        let _ = write!(
            s,
            " {} {:.1}/{:.2}/{:.1}",
            stage.name(),
            ms(sum),
            ms(avg),
            ms(max)
        );
    }
    let _ = write!(
        s,
        "\nexec images:  {} from page cache ({} KiB), {} read whole ({} KiB):",
        LAZY[0].load(Ordering::Relaxed),
        LAZY[1].load(Ordering::Relaxed) / 1024,
        WHOLE[0].load(Ordering::Relaxed),
        WHOLE[1].load(Ordering::Relaxed) / 1024,
    );
    for why in FALLBACKS {
        let _ = write!(
            s,
            " {} {}",
            why.name(),
            WHY[why as usize].load(Ordering::Relaxed)
        );
    }
    let a: [u64; 6] = core::array::from_fn(|i| APPRAISALS[i].load(Ordering::Relaxed));
    let _ = write!(
        s,
        "\nexec hunter:  {} appraisals ({} read nothing), integrity {:.1} ms {} KiB, av {:.1} ms {} KiB",
        a[0],
        a[5],
        ms(a[1]),
        a[2] / 1024,
        ms(a[3]),
        a[4] / 1024,
    );
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_name_every_stage_and_every_fallback() {
        note(Stage::Total, Duration::from_millis(3));
        note(Stage::Image, Duration::from_millis(1));
        note_whole(4096, Fallback::Static);
        note_lazy(8192);
        note_appraisal(Duration::from_micros(10), 4096, Duration::ZERO, 0);
        let l = lines().expect("an exec was noted");
        for stage in STAGES {
            assert!(l.contains(&alloc::format!(" {} ", stage.name())), "{}", l);
        }
        for why in FALLBACKS {
            assert!(l.contains(&alloc::format!(" {} ", why.name())), "{}", l);
        }
        assert!(l.contains("exec hunter:"), "{}", l);
    }

    #[test]
    fn a_stage_keeps_its_longest() {
        note(Stage::DeThread, Duration::from_millis(7));
        note(Stage::DeThread, Duration::from_millis(2));
        assert!(TIMES[Stage::DeThread as usize][2].load(Ordering::Relaxed) >= 7_000_000);
    }
}
