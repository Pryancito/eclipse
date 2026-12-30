//! `/dev/kmsg` (char 1:11): the kernel log as records, the interface of
//! `Documentation/ABI/testing/dev-kmsg`.
//!
//! Every record has a sequence number, and every open file a position of
//! its own: a `read` returns one whole record,
//! `"<prio>,<seq>,<usec>,<flags>;<text>\n"`, or `EINVAL` when the buffer is
//! too small for it; `EPIPE` once the records the file was about to read
//! have been overwritten (and the file moves on to the oldest one there
//! is); `EAGAIN` with `O_NONBLOCK` and nothing new, a wait without. A
//! `write` logs one record, at the level and facility of a `<N>` prefix if
//! it has one, and at `kernel.printk`'s default message level and
//! `LOG_USER` otherwise. `lseek` takes offset 0 with `SEEK_SET` (the oldest
//! record), `SEEK_END` (after the newest) and `SEEK_DATA` (after the last
//! `syslog(SYSLOG_ACTION_CLEAR)`).
//!
//! The records are kept in a ring of [`RING_BYTES`] (Linux's
//! `CONFIG_LOG_BUF_SHIFT` 17), apart from the byte log `dmesg` reads with
//! `syslog(2)`: the kernel's own lines (`klog_*!`) reach both, through the
//! tap `kernel_hal::console::klog_set_tap` installs. A tap may run in an
//! interrupt, so the ring is a fixed array under an interrupt-safe lock
//! and an append allocates nothing.

use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus, SeekFrom};
use crate::sync::{wait_for_event_until, Event, EventBus};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use async_trait::async_trait;
use core::any::Any;
use core::convert::TryInto;
use core::time::Duration;
use lock::Mutex;
use rcore_fs::vfs::{FileType, FsError, INode, Metadata, Timespec};
use zircon_object::object::*;

/// Bytes of records the ring holds.
pub const RING_BYTES: usize = 1 << 17;
/// `PRINTKRB_RECORD_MAX` less the prefix: the longest text a record keeps.
/// A longer write is `EINVAL`, as `devkmsg_write` answers past
/// `LOG_LINE_MAX`.
pub const LINE_MAX: usize = 1024 - 32;
/// A record's header in the ring: total length (u16), prio (u8), sequence
/// (u64), microseconds (u64).
const HEADER: usize = 2 + 1 + 8 + 8;

/// `LOG_USER`: a write's facility unless its prefix names one.
const LOG_USER: u8 = 1;

struct Ring {
    buf: [u8; RING_BYTES],
    /// Where the oldest record starts, and where the next one goes.
    start: usize,
    end: usize,
    /// Bytes the records take.
    used: usize,
    /// The oldest record's number, and the next one's.
    first_seq: u64,
    next_seq: u64,
    /// After the last `SYSLOG_ACTION_CLEAR`: its number and where it is.
    clear_seq: u64,
    clear_off: usize,
}

impl Ring {
    const fn new() -> Self {
        Ring {
            buf: [0; RING_BYTES],
            start: 0,
            end: 0,
            used: 0,
            first_seq: 0,
            next_seq: 0,
            clear_seq: 0,
            clear_off: 0,
        }
    }

    fn put(&mut self, off: usize, data: &[u8]) {
        for (i, b) in data.iter().enumerate() {
            self.buf[(off + i) % RING_BYTES] = *b;
        }
    }

    fn get(&self, off: usize, out: &mut [u8]) {
        for (i, b) in out.iter_mut().enumerate() {
            *b = self.buf[(off + i) % RING_BYTES];
        }
    }

    fn len_at(&self, off: usize) -> usize {
        let mut l = [0u8; 2];
        self.get(off, &mut l);
        u16::from_le_bytes(l) as usize
    }

    /// Log one record; the oldest ones go to make room.
    fn append(&mut self, prio: u8, usec: u64, text: &[u8]) {
        let text = &text[..text.len().min(LINE_MAX)];
        let len = HEADER + text.len();
        while self.used + len > RING_BYTES {
            let old = self.len_at(self.start);
            self.start = (self.start + old) % RING_BYTES;
            self.used -= old;
            self.first_seq += 1;
        }
        let mut head = [0u8; HEADER];
        head[..2].copy_from_slice(&(len as u16).to_le_bytes());
        head[2] = prio;
        head[3..11].copy_from_slice(&self.next_seq.to_le_bytes());
        head[11..19].copy_from_slice(&usec.to_le_bytes());
        let at = self.end;
        self.put(at, &head);
        self.put(at + HEADER, text);
        self.end = (at + len) % RING_BYTES;
        self.used += len;
        self.next_seq += 1;
    }

    /// The record at `pos` (`(seq, offset)`), laid out for a reader in
    /// `out`: its length, or `None` when `pos` is past the newest record.
    /// `Err(pos)` when it was overwritten: `pos` is then the oldest record.
    #[allow(clippy::type_complexity)]
    fn read(
        &self,
        pos: (u64, usize),
        out: &mut [u8],
    ) -> Result<Option<(usize, (u64, usize))>, (u64, usize)> {
        let (seq, off) = pos;
        if seq < self.first_seq {
            return Err((self.first_seq, self.start));
        }
        if seq >= self.next_seq {
            return Ok(None);
        }
        let mut head = [0u8; HEADER];
        self.get(off, &mut head);
        let len = u16::from_le_bytes([head[0], head[1]]) as usize;
        let prio = head[2];
        let usec = u64::from_le_bytes(head[11..19].try_into().unwrap());
        let mut text = [0u8; LINE_MAX];
        let text = &mut text[..len - HEADER];
        self.get(off + HEADER, text);
        let n = format_record(prio, seq, usec, text, out);
        Ok(Some((n, (seq + 1, (off + len) % RING_BYTES))))
    }
}

/// `"<prio>,<seq>,<usec>,-;<text>\n"`, with every byte of the text that is
/// not printable written `\xNN` (`msg_print_ext_body`). The length, or 0
/// when `out` cannot hold it.
fn format_record(prio: u8, seq: u64, usec: u64, text: &[u8], out: &mut [u8]) -> usize {
    struct W<'a> {
        out: &'a mut [u8],
        n: usize,
        full: bool,
    }
    impl core::fmt::Write for W<'_> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let b = s.as_bytes();
            if self.n + b.len() > self.out.len() {
                self.full = true;
                return Err(core::fmt::Error);
            }
            self.out[self.n..self.n + b.len()].copy_from_slice(b);
            self.n += b.len();
            Ok(())
        }
    }
    use core::fmt::Write;
    let mut w = W {
        out,
        n: 0,
        full: false,
    };
    let _ = write!(w, "{},{},{},-;", prio, seq, usec);
    for &c in text {
        let _ = if !(b' '..127).contains(&c) || c == b'\\' {
            write!(w, "\\x{:02x}", c)
        } else {
            w.write_char(c as char)
        };
    }
    let _ = w.write_str("\n");
    if w.full {
        0
    } else {
        w.n
    }
}

static RING: Mutex<Ring> = Mutex::new(Ring::new());

fn now_usec() -> u64 {
    kernel_hal::timer::timer_now().as_micros() as u64
}

/// Log a kernel line at syslog `priority` (facility 0, `LOG_KERN`): the
/// tap of `klog_emit`. Safe in an interrupt.
pub fn kernel_line(priority: u8, msg: &str) {
    let text = msg.trim_end_matches('\n').as_bytes();
    RING.lock().append(priority & 7, now_usec(), text);
}

/// `SYSLOG_ACTION_CLEAR`: `SEEK_DATA` finds what is logged from now on.
pub fn clear() {
    let mut r = RING.lock();
    r.clear_seq = r.next_seq;
    r.clear_off = r.end;
}

/// Route the kernel's own log lines here too.
pub fn install_tap() {
    kernel_hal::console::klog_set_tap(kernel_line);
}

/// `devkmsg_write`'s reading of a line: a `<N>` prefix gives the level (its
/// low three bits) and, when not 0, the facility; then the text, without
/// the newline that ends it. `None` past [`LINE_MAX`].
pub fn parse_user_line(line: &[u8], default_level: u8) -> Option<(u8, &[u8])> {
    if line.len() > LINE_MAX {
        return None;
    }
    let mut level = default_level & 7;
    let mut facility = LOG_USER;
    let mut text = line;
    if line.first() == Some(&b'<') {
        let digits = line[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && line.get(1 + digits) == Some(&b'>') {
            if let Some(u) = core::str::from_utf8(&line[1..1 + digits])
                .ok()
                .and_then(|d| d.parse::<u32>().ok())
            {
                level = (u & 7) as u8;
                if (u >> 3) & 0xff != 0 {
                    facility = ((u >> 3) & 0xff) as u8;
                }
                text = &line[2 + digits..];
            }
        }
    }
    while text.last() == Some(&b'\n') {
        text = &text[..text.len() - 1];
    }
    Some(((facility << 3) | level, text))
}

/// The `/dev/kmsg` node: each open is a [`KmsgFile`].
pub struct KmsgDev {
    inode_id: usize,
}

impl KmsgDev {
    pub fn new() -> Self {
        KmsgDev {
            inode_id: rcore_fs_devfs::DevFS::new_inode_id(),
        }
    }

    /// The node's inode number, which every open reports.
    pub fn inode_id(&self) -> usize {
        self.inode_id
    }
}

impl Default for KmsgDev {
    fn default() -> Self {
        Self::new()
    }
}

fn kmsg_metadata(inode: usize) -> Metadata {
    Metadata {
        dev: rcore_fs::vfs::DEVFS_DEV,
        inode,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::CharDevice,
        mode: 0o644,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev: rcore_fs::vfs::make_rdev(1, 11),
    }
}

impl INode for KmsgDev {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> rcore_fs::vfs::Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> rcore_fs::vfs::Result<usize> {
        Err(FsError::InvalidParam)
    }
    fn poll(&self) -> rcore_fs::vfs::Result<rcore_fs::vfs::PollStatus> {
        Ok(rcore_fs::vfs::PollStatus::default())
    }
    fn metadata(&self) -> rcore_fs::vfs::Result<Metadata> {
        Ok(kmsg_metadata(self.inode_id))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
}

/// An open `/dev/kmsg`: its position in the records.
pub struct KmsgFile {
    base: KObjectBase,
    flags: Mutex<OpenFlags>,
    /// The next record to read: its number and where it is in the ring.
    pos: Mutex<(u64, usize)>,
    inode_id: usize,
}

impl_kobject!(KmsgFile);

impl KmsgFile {
    /// A new open, at the oldest record (`devkmsg_open`).
    pub fn new(flags: OpenFlags, inode_id: usize) -> Arc<Self> {
        let pos = {
            let r = RING.lock();
            (r.first_seq, r.start)
        };
        Arc::new(KmsgFile {
            base: KObjectBase::new(),
            flags: Mutex::new(flags),
            pos: Mutex::new(pos),
            inode_id,
        })
    }

    /// One read without waiting: `None` for nothing new.
    fn read_now(&self, buf: &mut [u8]) -> LxResult<Option<usize>> {
        let mut out = [0u8; 4 * LINE_MAX + 64];
        let mut pos = self.pos.lock();
        let got = RING.lock().read(*pos, &mut out);
        match got {
            Err(oldest) => {
                *pos = oldest;
                Err(LxError::EPIPE)
            }
            Ok(None) => Ok(None),
            Ok(Some((n, next))) => {
                if n == 0 || n > buf.len() {
                    return Err(LxError::EINVAL);
                }
                buf[..n].copy_from_slice(&out[..n]);
                *pos = next;
                Ok(Some(n))
            }
        }
    }

    fn has_news(&self) -> bool {
        let pos = *self.pos.lock();
        pos.0 < RING.lock().next_seq
    }

    /// `devkmsg_llseek` with `SEEK_DATA` (offset 0): after the last clear.
    pub fn seek_data(&self) {
        let r = RING.lock();
        *self.pos.lock() = if r.clear_seq < r.first_seq {
            (r.first_seq, r.start)
        } else {
            (r.clear_seq, r.clear_off)
        };
    }

    /// Wait a little for a record, or a signal (`EINTR`).
    async fn nap(&self) -> LxResult<()> {
        let deadline = kernel_hal::timer::timer_now() + Duration::from_millis(100);
        match wait_for_event_until(EventBus::new(), Event::READABLE, Some(deadline)).await {
            Ok(_) | Err(LxError::EAGAIN) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[async_trait]
impl FileLike for KmsgFile {
    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    fn link_name(&self) -> String {
        String::from("/dev/kmsg")
    }

    fn metadata(&self) -> LxResult<Metadata> {
        Ok(kmsg_metadata(self.inode_id))
    }

    fn is_char_device(&self) -> bool {
        true
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        loop {
            if let Some(n) = self.read_now(buf)? {
                return Ok(n);
            }
            if self.flags().non_block() {
                return Err(LxError::EAGAIN);
            }
            self.nap().await?;
        }
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        let level = crate::sysctl::default_message_loglevel().clamp(0, 7) as u8;
        let (prio, text) = parse_user_line(buf, level).ok_or(LxError::EINVAL)?;
        RING.lock().append(prio, now_usec(), text);
        Ok(buf.len())
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    /// `devkmsg_llseek`: only offset 0 (`ESPIPE` else), from the oldest
    /// record or after the newest; any other whence but `SEEK_DATA` (which
    /// the `lseek` system call hands to [`Self::seek_data`]) is `EINVAL`.
    fn seek(&self, pos: SeekFrom) -> LxResult<u64> {
        let r = RING.lock();
        let to = match pos {
            SeekFrom::Start(0) => (r.first_seq, r.start),
            SeekFrom::End(0) => (r.next_seq, r.end),
            SeekFrom::Start(_) | SeekFrom::End(_) => return Err(LxError::ESPIPE),
            SeekFrom::Current(_) => return Err(LxError::EINVAL),
        };
        drop(r);
        *self.pos.lock() = to;
        Ok(0)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: self.has_news(),
            write: true,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        loop {
            let status = self.poll(events)?;
            if status.read || events.contains(PollEvents::OUT) {
                return Ok(status);
            }
            self.nap().await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;

    fn read_one(ring: &Ring, pos: (u64, usize)) -> (std::string::String, (u64, usize)) {
        let mut out = [0u8; 2048];
        let (n, next) = ring.read(pos, &mut out).unwrap().unwrap();
        (
            std::string::String::from_utf8(out[..n].to_vec()).unwrap(),
            next,
        )
    }

    #[test]
    fn a_record_reads_with_its_prefix_and_escapes() {
        let mut ring = Box::new(Ring::new());
        ring.append(14, 1_500_000, b"hello\tworld");
        let (text, next) = read_one(&ring, (0, 0));
        assert_eq!(text, "14,0,1500000,-;hello\\x09world\n");
        assert_eq!(ring.read(next, &mut [0u8; 64]), Ok(None));
    }

    #[test]
    fn the_oldest_records_go_and_a_late_reader_is_told() {
        let mut ring = Box::new(Ring::new());
        let line = [b'x'; 100];
        for _ in 0..(RING_BYTES / (HEADER + 100)) + 10 {
            ring.append(6, 0, &line);
        }
        assert!(ring.first_seq > 0, "records were overwritten");
        assert!(ring.used <= RING_BYTES);
        let oldest = ring.read((0, 0), &mut [0u8; 256]).unwrap_err();
        assert_eq!(oldest, (ring.first_seq, ring.start));
        // From there the records read in order up to the newest.
        let mut pos = oldest;
        let mut count = 0;
        while let Some((_, next)) = ring.read(pos, &mut [0u8; 256]).unwrap() {
            assert_eq!(next.0, pos.0 + 1);
            pos = next;
            count += 1;
        }
        assert_eq!(pos.0, ring.next_seq);
        assert_eq!(count as u64, ring.next_seq - ring.first_seq);
    }

    #[test]
    fn a_buffer_too_small_for_the_record_reads_nothing() {
        let mut ring = Box::new(Ring::new());
        ring.append(6, 0, b"a long enough line");
        assert_eq!(
            ring.read((0, 0), &mut [0u8; 4]),
            Ok(Some((0, (1, HEADER + 18))))
        );
    }

    #[test]
    fn a_users_line_takes_its_prefix_or_the_default() {
        assert_eq!(
            parse_user_line(b"<3>boom\n", 4),
            Some((3 | 8, &b"boom"[..]))
        );
        // Facility 0 in the prefix is LOG_USER all the same.
        assert_eq!(parse_user_line(b"<5>x", 4), Some((13, &b"x"[..])));
        assert_eq!(parse_user_line(b"<127>x", 4), Some((127, &b"x"[..])));
        assert_eq!(parse_user_line(b"plain\n", 4), Some((12, &b"plain"[..])));
        assert_eq!(parse_user_line(b"<x>y", 4), Some((12, &b"<x>y"[..])));
        assert_eq!(parse_user_line(&[b'a'; LINE_MAX + 1], 4), None);
    }
}
