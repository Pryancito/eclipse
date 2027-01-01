#![cfg(feature = "std")]
//! Power cuts at every point of a workload that makes its changes durable
//! with `fsync` (the fsync log) as much as with commits: overwrites,
//! appends, truncates, punched holes, preallocations and reflinks between
//! a few files, each followed now and then by an `fsync` of the file and
//! more rarely by a `sync`. A crash image is the disk as it was at the last
//! device flush, plus any part of the writes since, in any order (a disk
//! cache loses what it likes of them). Every image must mount, pass the
//! check and the scrub, and each file must hold what it held after some
//! operation at or after its last `fsync` that had returned: what `fsync`
//! promised is never lost, and nothing the file never held shows up.

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use eclipsefs::cowfmt::{FALLOC_FL_KEEP_SIZE, FALLOC_FL_PUNCH_HOLE};
use eclipsefs::device::BlockDevice;
use eclipsefs::{mkfs, EclipseFS, Error, FileKind};

#[derive(Clone)]
enum Event {
    Write(u64, Vec<u8>),
    Sync,
}

/// A RAM disk that logs every write and flush.
struct Recorder {
    data: Mutex<Vec<u8>>,
    log: Mutex<Vec<Event>>,
}

impl BlockDevice for Recorder {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> eclipsefs::Result<()> {
        let d = self.data.lock().unwrap();
        let o = offset as usize;
        buf.copy_from_slice(d.get(o..o + buf.len()).ok_or(Error::Io)?);
        Ok(())
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> eclipsefs::Result<()> {
        let o = offset as usize;
        self.data
            .lock()
            .unwrap()
            .get_mut(o..o + buf.len())
            .ok_or(Error::Io)?
            .copy_from_slice(buf);
        self.log
            .lock()
            .unwrap()
            .push(Event::Write(offset, buf.to_vec()));
        Ok(())
    }
    fn sync(&self) -> eclipsefs::Result<()> {
        self.log.lock().unwrap().push(Event::Sync);
        Ok(())
    }
    fn size(&self) -> u64 {
        self.data.lock().unwrap().len() as u64
    }
}

const FILES: usize = 4;

/// What the operation was, for what it makes durable.
enum Last {
    Fsync,
    Sync,
    Other,
}
const BS: u64 = BLOCK as u64;

struct Run {
    base: Vec<u8>,
    log: Vec<Event>,
    inos: Vec<u64>,
    /// `history[f][i]`: file `f` after operation `i` (0 = before any).
    history: Vec<Vec<Vec<u8>>>,
    /// Per file, `(log length when the fsync returned, operation)`.
    fsyncs: Vec<Vec<(usize, usize)>>,
    /// `(log length before operation i started)`, one per operation.
    started: Vec<usize>,
    /// The log length once the files are made and committed: cuts before
    /// it are the setup's.
    ready: usize,
}

fn workload(seed: u64, ops: usize) -> Run {
    let disk = MemDisk::new(24 * MIB);
    mkfs::format(&*disk, &opts()).unwrap();
    let base = disk.bytes();
    let rec = Arc::new(Recorder {
        data: Mutex::new(base.clone()),
        log: Mutex::new(Vec::new()),
    });
    let events = |r: &Recorder| r.log.lock().unwrap().len();
    let mut fs = EclipseFS::mount(rec.clone(), false).unwrap();
    fs.set_clock(clock);
    let root = fs.root_ino();
    let mut inos = Vec::new();
    for f in 0..FILES {
        let ino = fs
            .create(root, &format!("f{f}"), FileKind::Regular, 0o644, 0)
            .unwrap();
        write_all(&mut fs, ino, 0, &pattern(20_000 + 9_000 * f, f));
        inos.push(ino);
    }
    fs.sync().unwrap();
    let mut history: Vec<Vec<Vec<u8>>> = inos.iter().map(|&i| vec![read_all(&mut fs, i)]).collect();
    let mut fsyncs: Vec<Vec<(usize, usize)>> = vec![vec![(events(&rec), 0)]; FILES];
    let mut started = Vec::new();
    let mut rng = Lcg(seed);
    for op in 1..=ops {
        started.push(events(&rec));
        let f = rng.below(FILES as u64) as usize;
        let ino = inos[f];
        let size = fs.stat(ino).unwrap().size;
        let at = |rng: &mut Lcg, max: u64| rng.below(max.max(1) + 1);
        let mut last = Last::Other;
        match rng.below(12) {
            0..=3 => {
                let off = at(&mut rng, size + 8_000);
                let len = 1 + rng.below(30_000) as usize;
                write_all(&mut fs, ino, off, &pattern(len, op));
            }
            4 => {
                let _ = fs.truncate(ino, at(&mut rng, size + 20_000));
            }
            5 => {
                let off = at(&mut rng, size) / BS * BS;
                let len = (1 + rng.below(8)) * BS;
                let _ = fs.fallocate(ino, FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE, off, len);
            }
            6 => {
                let off = at(&mut rng, size + 8_000);
                let len = 1 + rng.below(40_000);
                let keep = if rng.below(2) == 0 {
                    FALLOC_FL_KEEP_SIZE
                } else {
                    0
                };
                let _ = fs.fallocate(ino, keep, off, len);
            }
            7 => {
                // A reflink from another file, block-aligned, to its end.
                let s = inos[(f + 1 + rng.below(FILES as u64 - 1) as usize) % FILES];
                let ssize = fs.stat(s).unwrap().size;
                if ssize >= BS {
                    let soff = rng.below(ssize / BS) * BS;
                    let doff = at(&mut rng, size) / BS * BS;
                    let _ = fs.clone_range(s, soff, ino, doff, 0);
                }
            }
            8..=10 => {
                fs.fsync(ino).unwrap();
                last = Last::Fsync;
            }
            _ => {
                fs.sync().unwrap();
                last = Last::Sync;
            }
        }
        for (g, &i) in inos.iter().enumerate() {
            history[g].push(read_all(&mut fs, i));
        }
        let now = events(&rec);
        match last {
            Last::Fsync => fsyncs[f].push((now, op)),
            Last::Sync => fsyncs.iter_mut().for_each(|l| l.push((now, op))),
            Last::Other => {}
        }
    }
    drop(fs);
    let log = rec.log.lock().unwrap().clone();
    Run {
        base,
        log,
        inos,
        ready: fsyncs[0][0].0,
        history,
        fsyncs,
        started,
    }
}

fn apply(image: &mut [u8], ev: &Event) {
    if let Event::Write(off, data) = ev {
        let o = *off as usize;
        image[o..o + data.len()].copy_from_slice(data);
    }
}

fn verify(run: &Run, image: Vec<u8>, cut: usize) {
    let disk = MemDisk::from_bytes(image);
    let mut fs = EclipseFS::mount(disk.clone(), false)
        .unwrap_or_else(|e| panic!("mount after a cut at {cut}: {e:?}"));
    fs.set_clock(clock);
    fs.check()
        .unwrap_or_else(|e| panic!("check after a cut at {cut}: {e:?}"));
    let r = fs.scrub().unwrap();
    assert!(r.is_clean(), "scrub after a cut at {cut}: {r:?}");
    // Operations that may have reached the disk, in part or whole.
    let begun = run.started.iter().filter(|&&s| s <= cut).count();
    for (f, &ino) in run.inos.iter().enumerate() {
        let durable = run.fsyncs[f]
            .iter()
            .filter(|(at, _)| *at <= cut)
            .map(|(_, op)| *op)
            .max()
            .unwrap_or(0);
        let got = read_all(&mut fs, ino);
        let hist = &run.history[f];
        assert!(
            (durable..=begun).any(|j| hist[j] == got),
            "cut at {cut}: f{f} ({} bytes) is none of its states after operation {durable} \
             (the last fsync that returned) up to {begun}; it matches {:?}",
            got.len(),
            (0..hist.len())
                .filter(|&j| hist[j] == got)
                .collect::<Vec<_>>()
        );
    }
    // And the filesystem goes on working.
    write_all(&mut fs, run.inos[0], 0, &pattern(5_000, 77));
    fs.fsync(run.inos[0]).unwrap();
    fs.check().unwrap();
}

/// A cut after every event of the log, nothing lost.
fn cut_everywhere(seed: u64, ops: usize) {
    let run = workload(seed, ops);
    let mut image = run.base.clone();
    for (i, ev) in run.log.iter().enumerate() {
        if i >= run.ready {
            verify(&run, image.clone(), i);
        }
        apply(&mut image, ev);
    }
    verify(&run, image, run.log.len());
}

/// Cuts anywhere, each losing a random part of what came after the last
/// flush before it.
fn cut_losing_unflushed(seed: u64, ops: usize, cuts: usize) {
    let run = workload(seed, ops);
    let mut rng = Lcg(seed ^ 0x5eed);
    let flushes: Vec<usize> = run
        .log
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::Sync))
        .map(|(i, _)| i)
        .collect();
    for _ in 0..cuts {
        let cut = run.ready + rng.below((run.log.len() - run.ready) as u64 + 1) as usize;
        let stable = flushes
            .iter()
            .copied()
            .filter(|&s| s < cut)
            .max()
            .map_or(0, |s| s + 1);
        let mut image = run.base.clone();
        for ev in &run.log[..stable] {
            apply(&mut image, ev);
        }
        for ev in &run.log[stable..cut] {
            if rng.below(2) == 0 {
                apply(&mut image, ev);
            }
        }
        verify(&run, image, cut);
    }
}

/// A second power cut during the recovery from the first: the mount that
/// replays the fsync log and commits it is itself cut after any of its
/// writes (and loses what it had not flushed). What the first image
/// promised must still be there after either.
fn cut_during_recovery(seed: u64, ops: usize, firsts: usize) {
    let run = workload(seed, ops);
    let mut rng = Lcg(seed ^ 0xdead);
    for _ in 0..firsts {
        let cut = run.ready + rng.below((run.log.len() - run.ready) as u64 + 1) as usize;
        let mut first = run.base.clone();
        for ev in &run.log[..cut] {
            apply(&mut first, ev);
        }
        let rec = Arc::new(Recorder {
            data: Mutex::new(first.clone()),
            log: Mutex::new(Vec::new()),
        });
        let fs = EclipseFS::mount(rec.clone(), false).unwrap();
        // The power goes again right after the mount: what the unmount
        // commit writes comes after this and is not looked at.
        let again = rec.log.lock().unwrap().clone();
        drop(fs);
        let mut image = first.clone();
        // The image at the last flush of the recovering mount, and where
        // in its log that was.
        let (mut flushed, mut last_flush) = (first, 0);
        for (k, ev) in again.iter().enumerate() {
            verify(&run, image.clone(), cut);
            if k > last_flush {
                let mut lossy = flushed.clone();
                for e in &again[last_flush..k] {
                    if rng.below(2) == 0 {
                        apply(&mut lossy, e);
                    }
                }
                verify(&run, lossy, cut);
            }
            apply(&mut image, ev);
            if matches!(ev, Event::Sync) {
                last_flush = k + 1;
                flushed = image.clone();
            }
        }
        verify(&run, image, cut);
    }
}

#[test]
fn a_cut_after_any_write_keeps_what_fsync_promised() {
    cut_everywhere(1, 120);
}

#[test]
fn a_cut_after_any_write_of_another_workload_keeps_what_fsync_promised() {
    cut_everywhere(0xC0FFEE, 120);
}

#[test]
fn a_cut_during_the_recovery_keeps_what_fsync_promised() {
    // Seed 102 is one that caught replayed records' blocks being written
    // over by a recovery cut short (fixed with them held until it commits).
    for seed in [6, 7, 102] {
        cut_during_recovery(seed, 200, 20);
    }
}

#[test]
fn a_cut_that_loses_unflushed_writes_keeps_what_fsync_promised() {
    for seed in [3, 4, 5] {
        cut_losing_unflushed(seed, 150, 120);
    }
}

/// A longer soak, off by default: `CRASH_SOAK=<seeds>` runs that many
/// workloads of each kind.
#[test]
fn soak() {
    let Some(n) = std::env::var("CRASH_SOAK")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return;
    };
    for seed in 100..100 + n {
        let run = workload(seed, 200);
        let records = run.fsyncs.iter().map(|l| l.len()).sum::<usize>();
        eprintln!(
            "seed {seed}: {} events, {records} durable points",
            run.log.len()
        );
        drop(run);
        cut_everywhere(seed, 200);
        cut_losing_unflushed(seed, 200, 200);
        cut_during_recovery(seed, 200, 20);
    }
}
