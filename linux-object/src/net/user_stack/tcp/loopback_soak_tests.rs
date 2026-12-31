//! A TCP connection within this machine pushed against its full window
//! for a long while, in both directions, with writes and reads of every
//! size, then a half close each way. Nothing may be lost, doubled or
//! reordered, and each reader sees the end once its peer has shut its
//! side, instead of a connection that waits for ever.

use super::super::tests::{any, at, stack};
use super::*;
use crate::net::NET_TEST_LOCK as LOCK;

fn stream(link: &Arc<StackLink>) -> ServedTcpSocket {
    let s = ServedTcpSocket::new(link.clone(), false).unwrap();
    FileLike::set_flags(&s, OpenFlags::NON_BLOCK).unwrap();
    s
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n) as usize
    }
}

fn byte(dir: u64, i: u64) -> u8 {
    (i.wrapping_mul(2_654_435_761).wrapping_add(dir * 77) >> 11) as u8
}

/// One direction of the connection: what went in and what came out.
struct Way {
    dir: u64,
    sent: u64,
    read: u64,
}

impl Way {
    fn write(&mut self, from: &dyn Socket, rng: &mut Rng) -> bool {
        let len = match rng.below(3) {
            0 => 1 + rng.below(64),
            1 => 1 + rng.below(16 * 1024),
            _ => 1 + rng.below(512 * 1024),
        };
        let chunk: Vec<u8> = (0..len as u64)
            .map(|i| byte(self.dir, self.sent + i))
            .collect();
        match Socket::write(from, &chunk, None) {
            Ok(n) => {
                assert!(n > 0 && n <= len, "a write of {} said {}", len, n);
                self.sent += n as u64;
                true
            }
            Err(LxError::EAGAIN) => false,
            Err(e) => panic!("write of {}: {:?}", len, e),
        }
    }

    /// Read once; `None` is the end of the stream.
    fn read(&mut self, at: &dyn Socket, rng: &mut Rng) -> Option<usize> {
        let mut buf = alloc::vec![0u8; 1 + rng.below(256 * 1024)];
        match async_std::task::block_on(Socket::read(at, &mut buf)).0 {
            Ok(0) => None,
            Ok(n) => {
                for (k, &x) in buf[..n].iter().enumerate() {
                    let i = self.read + k as u64;
                    if x != byte(self.dir, i) {
                        panic!("way {} byte {} is {:#x}", self.dir, i, x);
                    }
                }
                self.read += n as u64;
                Some(n)
            }
            Err(LxError::EAGAIN) => Some(0),
            Err(e) => panic!("read: {:?}", e),
        }
    }
}

#[test]
fn a_full_connection_on_lo_loses_nothing_and_ends_at_each_half_close() {
    let _lock = LOCK.lock();
    let stack = stack();
    let l = stream(&stack.link);
    assert_eq!(Socket::bind(&l, any(8282)), Ok(0));
    assert_eq!(Socket::listen(&l), Ok(0));
    while stack.told().is_some() {}
    let c = stream(&stack.link);
    let to = Endpoint::Ip(at([127, 0, 0, 1], 8282));
    assert_eq!(
        async_std::task::block_on(Socket::connect(&c, to)),
        Err(LxError::EINPROGRESS)
    );
    let (accepted, _) = async_std::task::block_on(Socket::accept(&l)).unwrap();
    let s = accepted.as_socket().unwrap();

    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut up = Way {
        dir: 1,
        sent: 0,
        read: 0,
    };
    let mut down = Way {
        dir: 2,
        sent: 0,
        read: 0,
    };
    let mut full = 0;
    for _ in 0..300 {
        for _ in 0..1 + rng.below(4) {
            if !up.write(&c, &mut rng) {
                full += 1;
                break;
            }
        }
        for _ in 0..1 + rng.below(4) {
            if !down.write(s, &mut rng) {
                full += 1;
                break;
            }
        }
        if up.sent > up.read {
            assert_ne!(up.read(s, &mut rng), None);
        }
        if down.sent > down.read {
            assert_ne!(down.read(&c, &mut rng), None);
        }
    }
    assert!(full > 50, "the window was full only {} times", full);

    // The client shuts its sending side: the server reads all of it and
    // then the end, while it can still send to the client.
    assert_eq!(Socket::shutdown(&c, 1), Ok(0));
    drain(&mut up, s, &mut rng);
    assert_eq!(up.read, up.sent, "bytes lost before the client's FIN");
    for _ in 0..20 {
        down.write(s, &mut rng);
        while down.sent > down.read {
            assert_ne!(down.read(&c, &mut rng), None);
        }
    }
    // Then the server shuts its own, and the client reads the end.
    assert_eq!(s.shutdown(1), Ok(0));
    drain(&mut down, &c, &mut rng);
    assert_eq!(down.read, down.sent, "bytes lost before the server's FIN");
    drop((c, accepted, l));
    while stack.told().is_some() {}
}

/// Read `way` at `at` until the end, which must come.
fn drain(way: &mut Way, at: &dyn Socket, rng: &mut Rng) {
    for _ in 0..100_000 {
        if way.read(at, rng).is_none() {
            return;
        }
    }
    panic!(
        "way {}: no end after {} of {} bytes",
        way.dir, way.read, way.sent
    );
}
