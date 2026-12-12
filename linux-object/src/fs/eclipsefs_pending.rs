//! Writes to EclipseFS files kept per file, outside the filesystem's lock.
//!
//! `EclipseFS` is one `&mut self` value: every write took the mount's lock
//! exclusively, so writers to different files queued on one another, and
//! readers queued behind them (a reader gives way to a waiting writer, see
//! `FsLock`). A `write(2)` to a regular file now only checks, with the lock
//! held shared, that the write would be allowed, and keeps the bytes here,
//! by file and page. They reach the filesystem in one batch the next time
//! anybody takes the lock exclusively: the periodic commit, `sync`, `fsync`,
//! a truncate, an ioctl, a create or a rename. Whatever the exclusive holder
//! then does, it sees every byte written before; and as nothing else changes
//! the filesystem, the batch is exactly the writes, in order.
//!
//! Readers holding the lock shared read the filesystem and then these
//! pages over it, and see the size the writes left (see
//! [`Pending::read_over`] and [`Pending::stat_over`]): nothing is flushed
//! while they hold it, so the two agree.
//!
//! Lock order: the filesystem's lock, then a shard here. A writer takes
//! both, shared and in that order; a flush holds the filesystem's
//! exclusively and so meets no writer.
//!
//! Space: a kept write is not charged when it is kept. Writes are kept only
//! while what is kept stays under half of the room the filesystem has for
//! file data as the write is kept, so the flush finds room; past that, and with quotas on, a
//! write goes the exclusive way at once and gets its `ENOSPC` itself. A
//! flush that fails anyway keeps the error for the file's next `fsync`, as
//! Linux reports a failed writeback (`filemap_check_errors`).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};
use eclipsefs::{EclipseFS, Error as EfsError, InodeStat};
use lock::Mutex;

/// Bytes per kept page.
pub(crate) const PAGE: usize = 4096;

/// Most bytes kept, all files together, before the writer that passes it
/// flushes them: the flush holds the filesystem's lock for about 0.3 ms a
/// MiB, so this bounds the wait it makes readers do (and the memory). The
/// buffer cache below writes to the disk itself past four times this, and
/// that would be with the lock held.
pub(crate) const PENDING_LIMIT: usize = 4 * 1024 * 1024;

/// Writes this long or longer are not kept: they gain nothing from a
/// batch, and kept they would only make the flush, and the wait of whoever
/// holds the lock for it, longer.
pub(crate) const KEEP_MAX: usize = 256 * 1024;

/// Longest run one call of `EclipseFS::write` is given in a flush.
const RUN_MAX: usize = 1024 * 1024;

/// One page of a file: the bytes written into it, and which ones those are
/// (bit `i` of `valid[i / 64]`). The others are not written and read from
/// the filesystem, so a partial write never reads the page first.
struct Page {
    /// Only the bytes `valid` marks were ever written, and only those are
    /// read ([`Page::bytes`]): zeroing the page first was a twentieth of a
    /// 4 KiB rewrite.
    data: Box<[MaybeUninit<u8>; PAGE]>,
    valid: [u64; PAGE / 64],
}

impl Page {
    /// Uninitialised, or `None` when the kernel heap has no page: the
    /// caller writes the exclusive way then (an allocation failure with
    /// the filesystem's spinlock held wedges the machine).
    fn new() -> Option<Self> {
        use core::alloc::Layout;
        let layout = Layout::new::<[MaybeUninit<u8>; PAGE]>();
        // SAFETY: a non-zero-sized layout; the pointer, when not null, is an
        // allocation of exactly that layout, which `Box` frees with the same
        // layout. `MaybeUninit` needs no initialisation.
        let data = unsafe {
            let p = alloc::alloc::alloc(layout) as *mut [MaybeUninit<u8>; PAGE];
            if p.is_null() {
                return None;
            }
            Box::from_raw(p)
        };
        Some(Self {
            data,
            valid: [0; PAGE / 64],
        })
    }

    /// Bytes `i..j`, every one of them written (`runs`, or `full`).
    fn bytes(&self, i: usize, j: usize) -> &[u8] {
        debug_assert!(self.runs(i, j).eq(core::iter::once((i, j))) || i == j);
        let part = &self.data[i..j];
        // SAFETY: `set` wrote every byte the caller asks for (it reads only
        // what `valid` marks), and `MaybeUninit<u8>` has `u8`'s layout.
        unsafe { core::slice::from_raw_parts(part.as_ptr().cast::<u8>(), part.len()) }
    }

    /// A word at a time: bit by bit, a 4 KiB write spent longer marking
    /// its bytes than copying them.
    fn set(&mut self, from: usize, src: &[u8]) {
        let to = from + src.len();
        let dst = &mut self.data[from..to];
        // SAFETY: `dst` and `src` are `to - from` bytes long, apart, and
        // `MaybeUninit<u8>` has `u8`'s layout.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().cast::<u8>(), src.len());
        }
        let mut i = from;
        while i < to {
            let (w, b) = (i / 64, i % 64);
            let n = (64 - b).min(to - i);
            let mask = if n == 64 {
                u64::MAX
            } else {
                ((1u64 << n) - 1) << b
            };
            self.valid[w] |= mask;
            i += n;
        }
    }

    /// The written runs of bytes `from..to`, in order, as `(start, end)`.
    fn runs(&self, from: usize, to: usize) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut i = from;
        core::iter::from_fn(move || {
            i = self.next(i, to, true);
            if i >= to {
                return None;
            }
            let s = i;
            i = self.next(i, to, false);
            Some((s, i))
        })
    }

    /// The first byte from `i` on (before `to`, else `to`) that is written
    /// if `set`, or not written if not `set`.
    fn next(&self, mut i: usize, to: usize, set: bool) -> usize {
        while i < to {
            let (w, b) = (i / 64, i % 64);
            let word = if set { self.valid[w] } else { !self.valid[w] } >> b;
            if word != 0 {
                return (i + word.trailing_zeros() as usize).min(to);
            }
            i += 64 - b;
        }
        to
    }

    /// Every byte written: the common case, copied whole.
    fn full(&self) -> bool {
        self.valid.iter().all(|&w| w == u64::MAX)
    }
}

/// What is kept of one file.
#[derive(Default)]
struct Kept {
    pages: BTreeMap<u64, Page>,
    /// The size the writes left: the file's size when the first one was
    /// kept, grown by every write that ends past it.
    size: u64,
    /// When the last one was kept.
    mtime: (u64, u32),
}

/// The writes kept for one mount; see the module documentation.
pub(crate) struct Pending {
    /// By inode, over a few locks so that writers of different files do not
    /// queue on one.
    shards: [Mutex<BTreeMap<u64, Kept>>; 16],
    /// Bytes kept (whole pages), all files together.
    bytes: AtomicUsize,
    /// What a flush could not write, by inode, for its next `fsync`.
    errors: Mutex<BTreeMap<u64, EfsError>>,
}

impl Pending {
    pub(crate) fn new() -> Self {
        Self {
            shards: Default::default(),
            bytes: AtomicUsize::new(0),
            errors: Mutex::new(BTreeMap::new()),
        }
    }

    fn shard(&self, ino: u64) -> &Mutex<BTreeMap<u64, Kept>> {
        &self.shards[(ino ^ (ino >> 4)) as usize % self.shards.len()]
    }

    /// Bytes kept, all files together.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Keep `data` for `offset` of file `ino`, whose size is `size` and
    /// whose write the filesystem would allow, and which has `room` bytes
    /// for file data (all as the caller, holding the filesystem shared, just
    /// read them). `false` when it is not kept (no room, or no memory): the
    /// caller writes it the exclusive way, which flushes whatever part of
    /// it was kept first.
    pub(crate) fn keep(
        &self,
        ino: u64,
        size: u64,
        offset: u64,
        data: &[u8],
        now: (u64, u32),
        room: u64,
    ) -> bool {
        // Half: a rewrite of data that is there takes new blocks before
        // the old ones are freed at the commit, and tree nodes come out of
        // what is left.
        if (self.bytes() + data.len()) as u64 > room / 2 {
            return false;
        }
        let mut shard = self.shard(ino).lock();
        let kept = shard.entry(ino).or_insert_with(|| Kept {
            size,
            ..Kept::default()
        });
        let mut at = offset;
        let mut rest = data;
        while !rest.is_empty() {
            let index = at / PAGE as u64;
            let from = (at % PAGE as u64) as usize;
            let n = rest.len().min(PAGE - from);
            let page = match kept.pages.entry(index) {
                alloc::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                alloc::collections::btree_map::Entry::Vacant(e) => match Page::new() {
                    Some(page) => {
                        self.bytes.fetch_add(PAGE, Ordering::Relaxed);
                        e.insert(page)
                    }
                    None => return false,
                },
            };
            page.set(from, &rest[..n]);
            at += n as u64;
            rest = &rest[n..];
            // What is kept so far is a write of its own: the size follows it.
            kept.size = kept.size.max(at);
        }
        kept.mtime = now;
        true
    }

    /// `st`, the filesystem's attributes of a file, with what is kept of it
    /// over them: its size and modification time.
    pub(crate) fn stat_over(&self, st: &mut InodeStat) {
        if self.bytes() == 0 {
            return;
        }
        if let Some(kept) = self.shard(st.ino).lock().get(&st.ino) {
            st.size = st.size.max(kept.size);
            // What the kept bytes will take, as Linux counts the blocks a
            // delayed allocation has reserved: whole pages, or the bytes of
            // a file that small (it is stored in its inode).
            let kept_bytes = (kept.pages.len() * PAGE) as u64;
            st.nbytes = st.nbytes.max(kept_bytes.min(kept.size));
            st.mtime = st.mtime.max(kept.mtime);
            st.ctime = st.ctime.max(kept.mtime);
        }
    }

    /// `buf`, read at `offset` of file `ino` from the filesystem, which
    /// gave `n` bytes (its size stops it), with what is kept of the file
    /// over it. The length of the read, which the kept size may make
    /// longer.
    pub(crate) fn read_over(&self, ino: u64, offset: u64, buf: &mut [u8], n: usize) -> usize {
        if self.bytes() == 0 {
            return n;
        }
        let shard = self.shard(ino).lock();
        let Some(kept) = shard.get(&ino) else {
            return n;
        };
        let end = (offset + buf.len() as u64).min(kept.size.max(offset + n as u64));
        let len = end.saturating_sub(offset) as usize;
        // Past what the filesystem had, up to the kept size: a hole, unless
        // a kept page says otherwise.
        if len > n {
            buf[n..len].fill(0);
        }
        let first = offset / PAGE as u64;
        let last = end.div_ceil(PAGE as u64);
        for (&index, page) in kept.pages.range(first..last) {
            let base = index * PAGE as u64;
            let s = base.max(offset);
            let t = (base + PAGE as u64).min(end);
            if s >= t {
                continue;
            }
            if page.full() {
                let (i, j) = ((s - base) as usize, (t - base) as usize);
                buf[(s - offset) as usize..(t - offset) as usize].copy_from_slice(page.bytes(i, j));
                continue;
            }
            let (lo, hi) = ((s - base) as usize, (t - base) as usize);
            for (i, j) in page.runs(lo, hi) {
                // `base + i` is at or past `s`, so at or past `offset`.
                let at = (base + i as u64 - offset) as usize;
                buf[at..at + (j - i)].copy_from_slice(page.bytes(i, j));
            }
        }
        len
    }

    /// Write everything kept into `fs`, which the caller holds exclusively.
    /// A write that fails is kept as the file's error for its `fsync` (a
    /// file freed meanwhile, with its last name and its last close, has
    /// nobody to tell and is left out).
    pub(crate) fn flush(&self, fs: &mut EclipseFS) {
        if self.bytes() == 0 {
            return;
        }
        for shard in &self.shards {
            let files = core::mem::take(&mut *shard.lock());
            for (ino, kept) in files {
                self.bytes
                    .fetch_sub(kept.pages.len() * PAGE, Ordering::Relaxed);
                if let Err(e) = write_out(fs, ino, &kept) {
                    if e != EfsError::NotFound {
                        warn!("eclipsefs: writing kept data of {} failed: {:?}", ino, e);
                        self.errors.lock().entry(ino).or_insert(e);
                    }
                }
            }
        }
    }

    /// The error a flush met writing file `ino`, once.
    pub(crate) fn take_error(&self, ino: u64) -> Option<EfsError> {
        self.errors.lock().remove(&ino)
    }
}

/// The bytes kept of file `ino` into `fs`, in runs of written bytes, given
/// [`RUN_MAX`] bytes at a time to one call ([`EclipseFS::write_many`]): the
/// inode is read and stored once a batch, not once a run, and no buffer is
/// longer than that (the kernel heap takes no big allocation).
fn write_out(fs: &mut EclipseFS, ino: u64, kept: &Kept) -> eclipsefs::Result<()> {
    let mut batch = Batch {
        bytes: Vec::new(),
        runs: Vec::new(),
        // The time of the last kept write, not of this flush: a file
        // written before another must not look newer because its batch
        // went in later (make compares them).
        at: kept.mtime,
    };
    for (&index, page) in &kept.pages {
        let base = index * PAGE as u64;
        if page.full() {
            batch.push(fs, ino, base, page.bytes(0, PAGE))?;
            continue;
        }
        for (i, j) in page.runs(0, PAGE) {
            batch.push(fs, ino, base + i as u64, page.bytes(i, j))?;
        }
    }
    // The size needs nothing of its own: it is the file's, which the
    // filesystem has, or the end of a kept byte, which these writes set.
    batch.write(fs, ino)
}

/// Runs of one file on their way to [`EclipseFS::write_many`].
struct Batch {
    bytes: Vec<u8>,
    /// `(offset, start, end)`: `bytes[start..end]` goes at `offset`.
    runs: Vec<(u64, usize, usize)>,
    /// The file's modification time they leave.
    at: (u64, u32),
}

impl Batch {
    /// Add `data` for `at`, continuing the last run when it ends there.
    fn push(
        &mut self,
        fs: &mut EclipseFS,
        ino: u64,
        at: u64,
        data: &[u8],
    ) -> eclipsefs::Result<()> {
        if self.bytes.len() + data.len() > RUN_MAX {
            self.write(fs, ino)?;
        }
        let start = self.bytes.len();
        self.bytes.extend_from_slice(data);
        match self.runs.last_mut() {
            Some((o, s, e)) if *o + (*e - *s) as u64 == at && *e == start => *e = self.bytes.len(),
            _ => self.runs.push((at, start, self.bytes.len())),
        }
        Ok(())
    }

    /// Write what is batched, and start over.
    fn write(&mut self, fs: &mut EclipseFS, ino: u64) -> eclipsefs::Result<()> {
        if self.runs.is_empty() {
            return Ok(());
        }
        let runs: Vec<(u64, &[u8])> = self
            .runs
            .iter()
            .map(|&(o, s, e)| (o, &self.bytes[s..e]))
            .collect();
        let r = fs.write_many(ino, &runs, Some(self.at));
        self.bytes.clear();
        self.runs.clear();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Marking and finding runs a word at a time against a byte map.
    #[test]
    fn runs_of_written_bytes_match_a_byte_by_byte_map() {
        let mut x: u64 = 7;
        let mut rnd = |m: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % m as u64) as usize
        };
        for _ in 0..300 {
            let mut page = Page::new().unwrap();
            let mut map = [false; PAGE];
            for _ in 0..1 + rnd(6) {
                let from = rnd(PAGE);
                let len = 1 + rnd(PAGE - from);
                page.set(from, &alloc::vec![1u8; len]);
                map[from..from + len].fill(true);
            }
            let (lo, hi) = (rnd(PAGE), PAGE - rnd(64));
            let (lo, hi) = (lo.min(hi), lo.max(hi));
            let mut got = [false; PAGE];
            let mut last_end = None;
            for (i, j) in page.runs(lo, hi) {
                assert!(lo <= i && i < j && j <= hi);
                assert!(last_end.is_none_or(|e| e < i), "runs are apart");
                last_end = Some(j);
                got[i..j].fill(true);
            }
            for i in lo..hi {
                assert_eq!(got[i], map[i], "byte {i} of {lo}..{hi}");
            }
            assert_eq!(page.full(), map.iter().all(|&b| b));
        }
    }
}
