//! A unix stream connection pushed against a full queue for a long while:
//! writes of every size, short reads, peeks and descriptors in between,
//! then `SHUT_WR`. Nothing may be lost, doubled or reordered, every
//! descriptor comes out with the byte it was sent with, and the reader
//! sees the end instead of waiting for bytes that will never come.

use super::*;
use alloc::vec;

fn pair() -> (Arc<UnixSocketState>, Arc<UnixSocketState>) {
    let a = UnixSocketState::new();
    let b = UnixSocketState::new();
    UnixSocketState::connect_pair(&a, &b);
    (a, b)
}

/// A small fixed-seed generator: the same run every time.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> usize {
        (self.next() % n) as usize
    }
}

/// The byte at offset `i` of the stream.
fn byte(i: u64) -> u8 {
    (i.wrapping_mul(2_654_435_761) >> 13) as u8
}

/// A read that must not wait: there are bytes, or the writer has shut.
fn recv_now(at: &UnixSocketState, n: usize) -> (Vec<u8>, Vec<Arc<dyn FileLike>>) {
    let mut buf = vec![0u8; n];
    let (got, _, fds) = async_std::task::block_on(Socket::recv_msg(at, &mut buf, RecvFlags::NONE));
    buf.truncate(got.expect("recvmsg"));
    (buf, fds)
}

#[test]
fn a_full_stream_loses_nothing_and_ends_at_shut_wr() {
    let (a, b) = pair();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut sent, mut read) = (0u64, 0u64);
    // Offset and length of each message sent with a descriptor, and it.
    let mut owed: Vec<(u64, u64, Arc<dyn FileLike>)> = Vec::new();
    let mut full_seen = 0;

    for _ in 0..1200 {
        // Write until the queue says no, in sizes from 1 byte to 300 KiB.
        loop {
            let len = match rng.below(4) {
                0 => 1 + rng.below(16),
                1 => 1 + rng.below(4096),
                _ => 1 + rng.below(300 * 1024),
            };
            let chunk: Vec<u8> = (0..len as u64).map(|i| byte(sent + i)).collect();
            let with_fd = rng.below(8) == 0;
            let r = if with_fd {
                let f: Arc<dyn FileLike> = UnixSocketState::new();
                let mut fds = vec![f.clone()];
                let r = Socket::send_msg(&*a, &chunk, None, &mut fds);
                if let Ok(n) = r {
                    owed.push((sent, n as u64, f));
                }
                r
            } else {
                Socket::write(&*a, &chunk, None)
            };
            match r {
                Ok(n) => {
                    assert!(n > 0 && n <= len, "a write of {} said {}", len, n);
                    sent += n as u64;
                }
                Err(LxError::EAGAIN) => {
                    full_seen += 1;
                    break;
                }
                Err(e) => panic!("write of {}: {:?}", len, e),
            }
            if rng.below(3) == 0 {
                break;
            }
        }
        if sent == read {
            continue;
        }
        // A peek shows the head and takes nothing.
        if rng.below(5) == 0 {
            let mut p = vec![0u8; 1 + rng.below(512)];
            let (got, _, _) =
                async_std::task::block_on(Socket::recv_msg(&*b, &mut p, RecvFlags::PEEK));
            let got = got.expect("peek");
            for (k, &x) in p[..got].iter().enumerate() {
                assert_eq!(x, byte(read + k as u64), "peek at {}", read + k as u64);
            }
        }
        // Read some, often less than what is there.
        let want = match rng.below(3) {
            0 => 1 + rng.below(64),
            1 => 1 + rng.below(64 * 1024),
            _ => 1 + rng.below(1024 * 1024),
        };
        let (got, fds) = recv_now(&b, want);
        assert!(!got.is_empty(), "nothing read with {} queued", sent - read);
        check(&got, read, fds, &mut owed);
        read += got.len() as u64;
    }
    assert!(
        full_seen > 100,
        "the queue was full only {} times",
        full_seen
    );

    // The writer shuts its side; the reader drains to the end, then 0.
    assert_eq!(Socket::shutdown(&*a, 1), Ok(0));
    assert_eq!(
        Socket::write(&*a, &[1], None),
        Err(LxError::EPIPE),
        "a write after SHUT_WR"
    );
    loop {
        let (got, fds) = recv_now(&b, 1 + rng.below(256 * 1024));
        if got.is_empty() {
            break;
        }
        check(&got, read, fds, &mut owed);
        read += got.len() as u64;
    }
    assert_eq!(read, sent, "bytes lost at the end");
    assert!(owed.is_empty(), "{} descriptors never came", owed.len());
    // The end stays the end.
    assert!(recv_now(&b, 16).0.is_empty());
}

/// `got` is the stream from offset `at`. As `unix_stream_read_generic`:
/// the descriptors of a message come with the read that reaches it, and
/// that read stops at the message's end.
fn check(
    got: &[u8],
    at: u64,
    fds: Vec<Arc<dyn FileLike>>,
    owed: &mut Vec<(u64, u64, Arc<dyn FileLike>)>,
) {
    for (k, &x) in got.iter().enumerate() {
        if x != byte(at + k as u64) {
            panic!(
                "byte {} is {:#x}, not {:#x}",
                at + k as u64,
                x,
                byte(at + k as u64)
            );
        }
    }
    let end = at + got.len() as u64;
    let reached = owed.first().map_or(false, |(o, _, _)| *o < end);
    if !reached {
        assert!(fds.is_empty(), "descriptors came at {} with none owed", at);
        return;
    }
    let (off, len, f) = owed.remove(0);
    assert_eq!(
        fds.len(),
        1,
        "read {}..{} reached descriptors sent at {} but got {}",
        at,
        end,
        off,
        fds.len()
    );
    assert!(core::ptr::eq(
        Arc::as_ptr(&fds[0]) as *const u8,
        Arc::as_ptr(&f) as *const u8
    ));
    assert!(
        end <= off + len,
        "read {}..{} ran past the message {}..{} with descriptors",
        at,
        end,
        off,
        off + len
    );
}
