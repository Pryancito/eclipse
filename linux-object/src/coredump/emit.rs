//! Writing a core dump out: `dump_emit`, `dump_skip`, `dump_align` and the
//! record stream of `fs/coredump.c`.
//!
//! The dump is a byte stream with holes in it. Where the holes go depends on
//! what it is written to: a file seeks over them (a sparse core file), a
//! pipe or a socket is sent zeroes, and a `@@` server that asked for
//! `COREDUMP_SPARSE` is sent a zero record that only says how long the hole
//! is. With `COREDUMP_RECORDS` every piece of data is preceded by a header
//! saying where in the dump it belongs, and a whole dump ends with an end
//! record; a dump that stopped short has none, which is how the server
//! knows.

use super::proto::{record_header, RecordType};
use alloc::boxed::Box;
use alloc::vec::Vec;
use async_trait::async_trait;

/// `PAGE_SIZE`: no record carries more data than one page.
pub const CHUNK: usize = 4096;

/// Where the bytes go.
#[async_trait]
pub trait CoreSink: Send {
    /// Write all of `buf` or fail.
    async fn write_all(&mut self, buf: &[u8]) -> bool;
    /// Move the write position `n` bytes forward without writing, leaving a
    /// hole: only a sink that can seek ([`Self::seekable`]) is asked.
    fn seek_forward(&mut self, _n: u64) -> bool {
        false
    }
    /// `FMODE_LSEEK`: a regular file.
    fn seekable(&self) -> bool {
        false
    }
    /// `dump_interrupted`: the dying process was sent `SIGKILL`.
    fn interrupted(&self) -> bool {
        false
    }
}

/// The state `struct coredump_params` keeps for writing.
pub struct Emitter<'a> {
    sink: &'a mut dyn CoreSink,
    /// Offset in the dump of the next byte (`cprm->pos`).
    pos: u64,
    /// Bytes handed to the sink, record headers included (`cprm->written`).
    written: u64,
    /// The hole waiting to be written before the next data (`to_skip`).
    to_skip: u64,
    /// `RLIMIT_CORE` for a file, no limit for a pipe or a socket.
    limit: u64,
    records: bool,
    sparse: bool,
    /// The dump stopped before it was whole.
    truncated: bool,
}

impl<'a> Emitter<'a> {
    pub fn new(sink: &'a mut dyn CoreSink, limit: u64, records: bool, sparse: bool) -> Self {
        Self {
            sink,
            pos: 0,
            written: 0,
            to_skip: 0,
            limit,
            records,
            sparse: records && sparse,
            truncated: false,
        }
    }

    /// Offset in the dump of the next byte, holes not yet written included.
    pub fn offset(&self) -> u64 {
        self.pos + self.to_skip
    }

    /// Bytes handed to the sink so far.
    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    async fn write_raw(&mut self, header: Option<[u8; 32]>, data: &[u8], advance: u64) -> bool {
        let ok = match header {
            Some(h) if !data.is_empty() => {
                let mut buf = Vec::new();
                if buf.try_reserve_exact(h.len() + data.len()).is_err() {
                    return false;
                }
                buf.extend_from_slice(&h);
                buf.extend_from_slice(data);
                self.sink.write_all(&buf).await
            }
            Some(h) => self.sink.write_all(&h).await,
            None => self.sink.write_all(data).await,
        };
        if !ok {
            return false;
        }
        self.written += data.len() as u64 + header.map_or(0, |h| h.len() as u64);
        self.pos += advance;
        true
    }

    /// One chunk of at most a page: a data record when records are on.
    async fn emit_chunk(&mut self, data: &[u8]) -> bool {
        if self.sink.interrupted() {
            return false;
        }
        let header = self
            .records
            .then(|| record_header(RecordType::Data, self.pos, data.len() as u64));
        self.write_raw(header, data, data.len() as u64).await
    }

    /// `__dump_emit`: held to the limit, in page-sized chunks.
    async fn emit_now(&mut self, mut data: &[u8]) -> bool {
        if self.written + data.len() as u64 > self.limit {
            return false;
        }
        while !data.is_empty() {
            let n = data.len().min(CHUNK);
            if !self.emit_chunk(&data[..n]).await {
                return false;
            }
            data = &data[n..];
        }
        true
    }

    /// `__dump_skip`: write a hole of `n` bytes the way the sink takes one.
    async fn skip_now(&mut self, mut n: u64) -> bool {
        if self.sparse {
            if self.sink.interrupted() {
                return false;
            }
            let h = record_header(RecordType::Zero, self.pos, n);
            return self.write_raw(Some(h), &[], n).await;
        }
        if self.sink.seekable() {
            if self.sink.interrupted() || !self.sink.seek_forward(n) {
                return false;
            }
            self.pos += n;
            return true;
        }
        static ZEROES: [u8; CHUNK] = [0; CHUNK];
        while n > 0 {
            let c = n.min(CHUNK as u64) as usize;
            if !self.emit_now(&ZEROES[..c]).await {
                return false;
            }
            n -= c as u64;
        }
        true
    }

    /// `dump_flush_skip`.
    async fn flush_skip(&mut self) -> bool {
        if self.to_skip > 0 {
            let n = self.to_skip;
            if !self.skip_now(n).await {
                return false;
            }
            self.to_skip = 0;
        }
        true
    }

    /// `dump_emit`.
    pub async fn emit(&mut self, data: &[u8]) -> bool {
        if !self.flush_skip().await {
            return false;
        }
        self.emit_now(data).await
    }

    /// `dump_skip`: a hole of `n` bytes, written lazily.
    pub fn skip(&mut self, n: u64) {
        self.to_skip += n;
    }

    /// `dump_skip_to`: holes up to dump offset `pos`.
    pub fn skip_to(&mut self, pos: u64) {
        if pos >= self.pos {
            self.to_skip = pos - self.pos;
        }
    }

    /// `dump_align`.
    pub fn align(&mut self, align: u64) -> bool {
        if !align.is_power_of_two() {
            return false;
        }
        let m = (self.pos + self.to_skip) & (align - 1);
        if m != 0 {
            self.to_skip += align - m;
        }
        true
    }

    /// The end of `coredump_write`: a trailing hole still has to be in the
    /// dump (a file gets its last byte written so its size says so), and a
    /// whole record stream gets its end record.
    pub async fn finish(&mut self) -> bool {
        let mut ok = true;
        if self.to_skip > 0 {
            if self.sink.seekable() && !self.sparse {
                self.to_skip -= 1;
                ok = self.emit(&[0]).await;
            } else {
                ok = self.flush_skip().await;
            }
            if !ok {
                self.truncated = true;
            }
        }
        if self.records && !self.truncated {
            let h = record_header(RecordType::End, self.pos, 0);
            ok &= self.write_raw(Some(h), &[], 0).await;
        }
        ok
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[allow(unused_imports)]
    use core::convert::TryInto;

    /// A sink that keeps what it is given, and can seek when asked to.
    #[derive(Default)]
    pub struct VecSink {
        pub data: Vec<u8>,
        pub at: usize,
        pub seekable: bool,
        pub writes: usize,
    }

    #[async_trait]
    impl CoreSink for VecSink {
        async fn write_all(&mut self, buf: &[u8]) -> bool {
            if self.data.len() < self.at + buf.len() {
                self.data.resize(self.at + buf.len(), 0);
            }
            self.data[self.at..self.at + buf.len()].copy_from_slice(buf);
            self.at += buf.len();
            self.writes += 1;
            true
        }
        fn seek_forward(&mut self, n: u64) -> bool {
            self.at += n as usize;
            true
        }
        fn seekable(&self) -> bool {
            self.seekable
        }
    }

    fn run<F: core::future::Future>(f: F) -> F::Output {
        async_std::task::block_on(f)
    }

    #[test]
    fn a_file_seeks_over_holes_and_writes_the_last_byte_of_a_trailing_one() {
        let mut s = VecSink {
            seekable: true,
            ..Default::default()
        };
        run(async {
            let mut e = Emitter::new(&mut s, u64::MAX, false, false);
            assert!(e.emit(b"ab").await);
            e.skip(10);
            assert!(e.emit(b"c").await);
            e.skip(5);
            assert!(e.finish().await);
        });
        assert_eq!(s.data.len(), 2 + 10 + 1 + 5);
        assert_eq!(&s.data[..2], b"ab");
        assert_eq!(s.data[12], b'c');
        assert_eq!(s.data[17], 0);
    }

    #[test]
    fn a_pipe_is_sent_the_zeroes() {
        let mut s = VecSink::default();
        run(async {
            let mut e = Emitter::new(&mut s, u64::MAX, false, false);
            assert!(e.emit(b"x").await);
            e.skip(9000);
            assert!(e.finish().await);
        });
        assert_eq!(s.data.len(), 9001);
        assert!(s.data[1..].iter().all(|&b| b == 0));
    }

    #[test]
    fn records_say_where_each_piece_goes_and_sparse_holes_carry_no_bytes() {
        let mut s = VecSink::default();
        run(async {
            let mut e = Emitter::new(&mut s, u64::MAX, true, true);
            assert!(e.emit(&[7u8; 5000]).await);
            e.skip(8192);
            assert!(e.emit(b"z").await);
            assert!(e.finish().await);
        });
        let hdr = |o: usize| {
            let w = |a: usize| u64::from_le_bytes(s.data[o + a..o + a + 8].try_into().unwrap());
            (
                u32::from_le_bytes(s.data[o + 4..o + 8].try_into().unwrap()),
                w(16),
                w(24),
            )
        };
        assert_eq!(hdr(0), (0, 0, 4096));
        let o = 32 + 4096;
        assert_eq!(hdr(o), (0, 4096, 904));
        let o = o + 32 + 904;
        assert_eq!(hdr(o), (2, 5000, 8192));
        let o = o + 32;
        assert_eq!(hdr(o), (0, 13192, 1));
        let o = o + 33;
        assert_eq!(hdr(o), (1, 13193, 0));
        assert_eq!(s.data.len(), o + 32);
    }

    #[test]
    fn records_without_sparse_send_the_hole_as_data_records() {
        let mut s = VecSink::default();
        run(async {
            let mut e = Emitter::new(&mut s, u64::MAX, true, false);
            e.skip(100);
            assert!(e.emit(b"q").await);
            assert!(e.finish().await);
        });
        // data(100 zeroes) + data(1) + end
        assert_eq!(s.data.len(), 32 + 100 + 32 + 1 + 32);
    }

    #[test]
    fn the_limit_stops_the_dump_and_a_stopped_dump_has_no_end_record() {
        let mut s = VecSink::default();
        run(async {
            let mut e = Emitter::new(&mut s, 10, true, false);
            assert!(!e.emit(&[1u8; 20]).await);
            e.mark_truncated();
            assert!(e.finish().await);
        });
        assert!(s.data.is_empty());
    }

    #[test]
    fn align_rounds_up_to_a_power_of_two() {
        let mut s = VecSink::default();
        run(async {
            let mut e = Emitter::new(&mut s, u64::MAX, false, false);
            assert!(e.emit(b"abc").await);
            assert!(e.align(4));
            assert_eq!(e.offset(), 4);
            assert!(!e.align(3));
        });
    }
}
