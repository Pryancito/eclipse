//! Memory a program shares with others: map values and ring buffer data.
//!
//! In Linux a map value is plain memory that programs on several CPUs and
//! the `bpf(2)` caller read and write at once, without a lock. Here it is a
//! run of `AtomicU64` words: the same "racy but never torn inside a word"
//! behaviour, in safe Rust. A store narrower than its word is a CAS loop, so
//! two programs storing to different bytes of one word never lose a byte.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// A byte buffer of atomic words. Its length is `len` bytes; the last word
/// may be partly unused.
pub struct Bytes {
    words: Vec<AtomicU64>,
    len: usize,
}

impl core::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Bytes({})", self.len)
    }
}

const ORD: Ordering = Ordering::Relaxed;

impl Bytes {
    /// `len` zero bytes, or `None` when the memory is not there.
    pub fn zeroed(len: usize) -> Option<Bytes> {
        let n = len.div_ceil(8);
        let mut words = Vec::new();
        words.try_reserve_exact(n).ok()?;
        words.resize_with(n, || AtomicU64::new(0));
        Some(Bytes { words, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn in_range(&self, off: usize, n: usize) -> bool {
        off.checked_add(n).is_some_and(|end| end <= self.len)
    }

    /// Copy `out.len()` bytes from `off`. `false` (and nothing read) when
    /// that is past the end.
    pub fn read(&self, off: usize, out: &mut [u8]) -> bool {
        if !self.in_range(off, out.len()) {
            return false;
        }
        let mut i = 0;
        while i < out.len() {
            let at = off + i;
            let w = self.words[at / 8].load(ORD).to_le_bytes();
            let start = at % 8;
            let take = (8 - start).min(out.len() - i);
            out[i..i + take].copy_from_slice(&w[start..start + take]);
            i += take;
        }
        true
    }

    /// Copy `data` in at `off`. `false` (and nothing written) when that is
    /// past the end.
    pub fn write(&self, off: usize, data: &[u8]) -> bool {
        if !self.in_range(off, data.len()) {
            return false;
        }
        let mut i = 0;
        while i < data.len() {
            let at = off + i;
            let start = at % 8;
            let take = (8 - start).min(data.len() - i);
            let word = &self.words[at / 8];
            if take == 8 {
                let mut b = [0u8; 8];
                b.copy_from_slice(&data[i..i + 8]);
                word.store(u64::from_le_bytes(b), ORD);
            } else {
                let mut cur = word.load(ORD);
                loop {
                    let mut b = cur.to_le_bytes();
                    b[start..start + take].copy_from_slice(&data[i..i + take]);
                    match word.compare_exchange_weak(cur, u64::from_le_bytes(b), ORD, ORD) {
                        Ok(_) => break,
                        Err(now) => cur = now,
                    }
                }
            }
            i += take;
        }
        true
    }

    /// Zero `n` bytes at `off`.
    pub fn zero(&self, off: usize, n: usize) -> bool {
        if !self.in_range(off, n) {
            return false;
        }
        let zeros = [0u8; 64];
        let mut done = 0;
        while done < n {
            let k = (n - done).min(64);
            self.write(off + done, &zeros[..k]);
            done += k;
        }
        true
    }

    /// A load of `size` bytes (1, 2, 4 or 8) at `off`, zero-extended.
    pub fn load(&self, off: usize, size: usize) -> Option<u64> {
        let mut b = [0u8; 8];
        if !self.read(off, &mut b[..size]) {
            return None;
        }
        Some(from_ne(&b[..size]))
    }

    /// A store of the low `size` bytes of `v` at `off`.
    pub fn store(&self, off: usize, size: usize, v: u64) -> bool {
        self.write(off, &to_ne(v)[..size])
    }

    /// An atomic read-modify-write of the aligned 4- or 8-byte value at
    /// `off`: `f` gets the old value and answers the new one (or `None` to
    /// leave it, for a failed compare-exchange). Answers the old value.
    pub fn atomic(&self, off: usize, size: usize, f: impl Fn(u64) -> Option<u64>) -> Option<u64> {
        if !self.in_range(off, size) || !off.is_multiple_of(size) || !(size == 4 || size == 8) {
            return None;
        }
        let word = &self.words[off / 8];
        let shift = if size == 8 { 0 } else { (off % 8) * 8 };
        let mask: u64 = if size == 8 {
            u64::MAX
        } else {
            0xffff_ffff << shift
        };
        let mut cur = word.load(Ordering::SeqCst);
        loop {
            let old = (cur & mask) >> shift;
            let Some(new) = f(old) else {
                return Some(old);
            };
            let next = (cur & !mask) | ((new << shift) & mask);
            match word.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(old),
                Err(now) => cur = now,
            }
        }
    }
}

/// The value of `b` (at most 8 bytes), little-endian as every machine this
/// kernel runs on is.
pub fn from_ne(b: &[u8]) -> u64 {
    let mut w = [0u8; 8];
    w[..b.len()].copy_from_slice(b);
    u64::from_le_bytes(w)
}

/// The bytes of `v`, as [`from_ne`] reads them: the first `n` bytes of the
/// answer are its low `n`-byte value.
pub fn to_ne(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}
