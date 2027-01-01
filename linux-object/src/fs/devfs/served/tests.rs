//! The kernel's side against a server that is a thread: an echo device,
//! each open with its own queue of what was written to it.

extern crate std;

use super::wire::{Iov, Msg, IOCTL_FETCH, MSG, OP_READY, SLOTS, SLOT_LEN};
use super::*;
use alloc::vec;
use core::convert::TryInto;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use zircon_object::ZxError;

/// `_IOWR('T', 1, [u8; 16])`: the 16 bytes come back reversed, and the
/// call returns 7.
const REVERSE: u32 = 0xc010_5401;
/// `_IO('T', 2)`: returns its argument plus one.
const PLUS_ONE: u32 = 0x5402;
/// `_IOW('T', 3, {addr: u64, len: u64})`: the sum of the `len` bytes at
/// `addr`, as a `u64` over the argument. The server asks for them.
const SUM: u32 = 0x4010_5403;
/// `_IO('T', 4)`: `EAGAIN` the first time, and the open is said to be
/// writable a little after; 5 the next.
const LATER: u32 = 0x5404;
/// `_IOWR('T', 5, u32)`: the open's rate, at most 48000, which comes back;
/// part of the open's setup ([`super::wire::IOCTL_KEEP`]).
const SET_RATE: u32 = 0xc004_5405;
/// `_IO('T', 6)`: returns the open's rate, 0 before one is set.
const GET_RATE: u32 = 0x5406;
/// `_IO('T', 7)`: the open starts, `EBADFD` before it has a rate; kept too.
const START: u32 = 0x5407;
/// `_IO('T', 8)`: returns how many times the open was started.
const STARTS: u32 = 0x5408;

struct Echo {
    node: Arc<ServedNode>,
    released: Arc<AtomicUsize>,
    server: Option<thread::JoinHandle<ZxError>>,
    /// The server's end, to be closed by [`Echo::kill`].
    servers: Arc<std::sync::Mutex<Option<Arc<Fifo>>>>,
}

/// Wait until the next server has opened again everything that was open of
/// the node: [`Core::take_over`] does that in a task of its own, so a test
/// that asks right after it would be asking a server that has not got the
/// open yet.
fn opened_again(echo: &Echo) {
    for _ in 0..100_000 {
        if echo.node.0.until.load(Ordering::Acquire) == 0 {
            return;
        }
        thread::yield_now();
    }
    panic!("the next server never opened what was open of the node");
}

fn send(fifo: &Fifo, m: Msg) {
    fifo.write(MSG, &m.encode(), 1).unwrap();
}

/// A server whose opens are echo queues. `quiet` opens are said to be
/// readable before the open's answer goes, as a server may.
fn echo() -> Echo {
    echo_at("test/echo0", rcore_fs::vfs::make_rdev(240, 1))
}

/// [`echo`], of a node at `name` numbered `rdev`.
fn echo_at(name: &str, rdev: usize) -> Echo {
    let (link, released, server, servers) = echo_server();
    let node = ServedNode::new(link, name, rdev, 0o660);
    node.vmos_from(alloc::boxed::Box::new(|handle| match handle {
        5 => Some((device_memory(), true)),
        6 => Some((device_memory(), false)),
        _ => None,
    }));
    Echo {
        node,
        released,
        server: Some(server),
        servers,
    }
}

/// The echo server alone, and the kernel's link to it: how many closes it
/// was told, the thread, and its end of the FIFO.
#[allow(clippy::type_complexity)]
fn echo_server() -> (
    Arc<Link>,
    Arc<AtomicUsize>,
    thread::JoinHandle<ZxError>,
    Arc<std::sync::Mutex<Option<Arc<Fifo>>>>,
) {
    echo_server_with(false)
}

/// [`echo_server`], one that refuses every rate if `no_rates`.
#[allow(clippy::type_complexity)]
fn echo_server_with(
    no_rates: bool,
) -> (
    Arc<Link>,
    Arc<AtomicUsize>,
    thread::JoinHandle<ZxError>,
    Arc<std::sync::Mutex<Option<Arc<Fifo>>>>,
) {
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let link = Arc::new(Link::new(ours, window.clone()).unwrap());
    let released = Arc::new(AtomicUsize::new(0));
    let servers = Arc::new(std::sync::Mutex::new(Some(theirs.clone())));
    let rel = released.clone();
    let server = thread::spawn(move || {
        let mut queues: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
        // Each open's rate and starts.
        let mut rates: BTreeMap<u32, (u32, i64)> = BTreeMap::new();
        let mut next = 7u32;
        let mut later = 0;
        loop {
            let mut m = [0u8; MSG];
            match theirs.read(MSG, &mut m, 1) {
                Ok(_) => {}
                Err(ZxError::SHOULD_WAIT) => {
                    thread::yield_now();
                    continue;
                }
                Err(e) => return e,
            }
            let req = Msg::decode(&m);
            let slot = (req.reqid as usize & (SLOTS - 1)) * SLOT_LEN;
            let mut reply = Msg {
                op: req.op,
                reqid: req.reqid,
                fh: req.fh,
                ..Msg::default()
            };
            let status: i64 = match req.op {
                OP_OPEN => {
                    next += 1;
                    queues.insert(next, Vec::new());
                    reply.fh = next;
                    reply.a = POLLOUT;
                    0
                }
                OP_RELEASE => {
                    queues.remove(&req.fh);
                    rel.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
                OP_WRITE => {
                    let mut got = vec![0u8; req.len as usize];
                    window.read(slot, &mut got).unwrap();
                    let q = queues.get_mut(&req.fh).unwrap();
                    q.extend_from_slice(&got);
                    // Readable, said before the answer.
                    send(
                        &theirs,
                        Msg {
                            op: OP_READY,
                            fh: req.fh,
                            a: POLLIN | POLLOUT,
                            ..Msg::default()
                        },
                    );
                    got.len() as i64
                }
                OP_READ => {
                    let q = queues.get_mut(&req.fh).unwrap();
                    if q.is_empty() {
                        -11
                    } else {
                        let n = q.len().min(req.len as usize);
                        let out: Vec<u8> = q.drain(..n).collect();
                        window.write(slot, &out).unwrap();
                        reply.len = n as u32;
                        if q.is_empty() {
                            send(
                                &theirs,
                                Msg {
                                    op: OP_READY,
                                    fh: req.fh,
                                    a: POLLOUT,
                                    ..Msg::default()
                                },
                            );
                        }
                        n as i64
                    }
                }
                OP_IOCTL if req.a == REVERSE as u64 => {
                    let mut got = vec![0u8; req.len as usize];
                    window.read(slot, &mut got).unwrap();
                    got.reverse();
                    window.write(slot, &got).unwrap();
                    reply.len = got.len() as u32;
                    7
                }
                OP_IOCTL if req.a == PLUS_ONE as u64 => req.b as i64 + 1,
                OP_IOCTL if req.a == SUM as u64 => {
                    let mut got = [0u8; 16];
                    window.read(slot, &mut got).unwrap();
                    let iov = Iov {
                        ins: vec![(
                            u64::from_ne_bytes(got[..8].try_into().unwrap()),
                            u64::from_ne_bytes(got[8..].try_into().unwrap()),
                        )],
                        outs: vec![(req.b, 8)],
                    }
                    .encode();
                    window.write(slot, &iov).unwrap();
                    reply.len = iov.len() as u32;
                    reply.a = IOCTL_FETCH;
                    0
                }
                super::wire::OP_IOCTL_IOV if req.a == SUM as u64 => {
                    let mut got = vec![0u8; req.len as usize];
                    window.read(slot, &mut got).unwrap();
                    let iov = Iov::decode(&got).unwrap();
                    let at = Iov::len_of(1, 1);
                    let sum: u64 = got[at..at + iov.ins[0].1 as usize]
                        .iter()
                        .map(|b| *b as u64)
                        .sum();
                    window.write(slot, &sum.to_ne_bytes()).unwrap();
                    reply.len = 8;
                    0
                }
                OP_IOCTL if req.a as u32 == LATER => {
                    later += 1;
                    // The open that waits is said to.
                    assert_eq!(req.a & super::wire::IOCTL_WAITS != 0, later > 2);
                    if later % 2 == 1 {
                        reply.b = (-11i64) as u64;
                        send(&theirs, reply);
                        thread::sleep(std::time::Duration::from_millis(20));
                        send(
                            &theirs,
                            Msg {
                                op: OP_READY,
                                fh: req.fh,
                                a: POLLOUT,
                                ..Msg::default()
                            },
                        );
                        continue;
                    }
                    5
                }
                OP_IOCTL if req.a == SET_RATE as u64 => {
                    let mut got = [0u8; 4];
                    window.read(slot, &mut got).unwrap();
                    let rate = u32::from_ne_bytes(got).min(48_000);
                    if no_rates || rate == 0 {
                        -22
                    } else {
                        rates.entry(req.fh).or_default().0 = rate;
                        window.write(slot, &rate.to_ne_bytes()).unwrap();
                        reply.len = 4;
                        reply.a = super::wire::IOCTL_KEEP;
                        0
                    }
                }
                OP_IOCTL if req.a == GET_RATE as u64 => {
                    rates.get(&req.fh).map_or(0, |r| r.0 as i64)
                }
                OP_IOCTL if req.a == START as u64 => match rates.get_mut(&req.fh) {
                    Some(r) if r.0 != 0 => {
                        r.1 += 1;
                        reply.a = super::wire::IOCTL_KEEP;
                        0
                    }
                    _ => -77,
                },
                OP_IOCTL if req.a == STARTS as u64 => rates.get(&req.fh).map_or(0, |r| r.1),
                OP_IOCTL => -25,
                // The device's memory: page 0 is the second page of the
                // writable VMO (handle 5), page 1 the read-only one
                // (handle 6) from its start; nothing past them.
                super::wire::OP_MMAP if req.a == 0 && req.b <= 4096 => {
                    window.write(slot, &4096u64.to_ne_bytes()).unwrap();
                    reply.len = 8;
                    reply.a = 5;
                    0
                }
                super::wire::OP_MMAP if req.a == 4096 => {
                    reply.a = 6;
                    0
                }
                // A handle that names nothing.
                super::wire::OP_MMAP if req.a == 8192 => {
                    reply.a = 99;
                    0
                }
                super::wire::OP_MMAP => -6,
                _ => -22,
            };
            reply.b = status as u64;
            send(&theirs, reply);
        }
    });
    (link, released, server, servers)
}

impl Echo {
    /// The server dies: its end of the FIFO closes.
    fn kill(&mut self) {
        self.servers.lock().unwrap().take();
        self.node.server_left();
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        self.node.server_left();
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

/// The memory the echo device maps: two pages, the second starting `M`.
fn device_memory() -> Arc<VmObject> {
    static MEM: std::sync::OnceLock<Arc<VmObject>> = std::sync::OnceLock::new();
    MEM.get_or_init(|| {
        let vmo = VmObject::new_paged(2);
        vmo.write(4096, b"M").unwrap();
        vmo
    })
    .clone()
}

fn ready(open: &Arc<dyn INode>) -> (bool, bool, bool, bool) {
    let p = open.poll().unwrap();
    (p.read, p.write, p.error, p.hangup)
}

#[test]
fn an_open_is_the_servers_and_starts_as_it_says() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    assert_eq!(ready(&open), (false, true, false, false));
    let meta = open.metadata().unwrap();
    assert_eq!(meta.type_, FileType::CharDevice);
    assert_eq!(meta.rdev, rcore_fs::vfs::make_rdev(240, 1));
    assert_eq!(meta.mode, 0o660);
}

#[test]
fn a_read_with_nothing_there_is_eagain_and_what_was_written_reads_back() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let mut buf = [0u8; 16];
    assert!(matches!(open.read_at(0, &mut buf), Err(FsError::Again)));
    assert_eq!(open.write_at(0, b"hola").unwrap(), 4);
    // The readiness came before the answer: the open is readable now.
    assert_eq!(ready(&open), (true, true, false, false));
    assert_eq!(open.read_at(0, &mut buf).unwrap(), 4);
    assert_eq!(&buf[..4], b"hola");
    assert_eq!(ready(&open), (false, true, false, false));
}

#[test]
fn each_open_has_its_own_readiness() {
    let echo = echo();
    let one = echo.node.open_client(2).unwrap();
    let two = echo.node.open_client(2).unwrap();
    one.write_at(0, b"x").unwrap();
    assert!(ready(&one).0);
    assert!(!ready(&two).0);
}

#[test]
fn a_write_longer_than_a_slot_goes_a_slot_at_a_time() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let big: Vec<u8> = (0..SLOT_LEN * 2 + 100).map(|i| (i % 251) as u8).collect();
    assert_eq!(open.write_at(0, &big).unwrap(), big.len());
    let mut back = Vec::new();
    let mut buf = vec![0u8; SLOT_LEN * 3];
    while back.len() < big.len() {
        let n = open.read_at(0, &mut buf).unwrap();
        assert!(n <= SLOT_LEN);
        back.extend_from_slice(&buf[..n]);
    }
    assert_eq!(back, big);
}

#[test]
fn an_ioctl_carries_what_its_number_says_and_returns_the_servers_answer() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let mut arg: [u8; 16] = core::array::from_fn(|i| i as u8);
    assert_eq!(open.ioctl(REVERSE, arg.as_mut_ptr() as usize).unwrap(), 7);
    let want: [u8; 16] = core::array::from_fn(|i| 15 - i as u8);
    assert_eq!(arg, want);
    assert_eq!(open.ioctl(PLUS_ONE, 41).unwrap(), 42);
    assert_eq!(open.ioctl(0x5403, 0), Err(LxError::ENOTTY));
}

#[test]
fn an_ioctl_whose_argument_points_further_reads_and_writes_what_the_server_asks() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let samples: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
    let want: u64 = samples.iter().map(|b| *b as u64).sum();
    let mut arg = [0u64; 2];
    arg[0] = samples.as_ptr() as u64;
    arg[1] = samples.len() as u64;
    assert_eq!(open.ioctl(SUM, arg.as_mut_ptr() as usize).unwrap(), 0);
    assert_eq!(arg[0], want);
}

#[test]
fn an_ioctl_that_cannot_be_done_yet_waits_for_the_server_on_an_open_that_waits() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    // One that does not wait is told.
    assert_eq!(open.ioctl(LATER, 0), Err(LxError::EAGAIN));
    assert_eq!(open.ioctl(LATER, 0).unwrap(), 5);
    // One that waits is asked again once the server has said something,
    // which the kernel reads as it does once the FIFO is readable.
    let node = echo.node.clone();
    let done = Arc::new(core::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let looker = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            node.look();
            thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    let start = std::time::Instant::now();
    let got = async_std::task::block_on(open.ioctl_waiting(LATER, 0));
    done.store(true, Ordering::SeqCst);
    looker.join().unwrap();
    assert_eq!(got.unwrap(), 5);
    assert!(start.elapsed() >= std::time::Duration::from_millis(15));
}

#[test]
fn an_mmap_is_the_window_of_the_vmo_the_server_names() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let (vmo, at, read_only) = open.map(0, 4096, true, true).unwrap();
    assert_eq!((at, read_only), (4096, false));
    let mut b = [0u8; 1];
    vmo.read(at, &mut b).unwrap();
    assert_eq!(&b, b"M");
    // A window the VMO does not hold from where the server says.
    assert_eq!(open.map(0, 8192, true, false).err(), Some(LxError::ENXIO));
}

#[test]
fn an_mmap_of_a_read_only_vmo_is_read_only_and_never_shared_writable() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let (_, at, read_only) = open.map(4096, 4096, true, false).unwrap();
    assert_eq!((at, read_only), (0, true));
    assert!(open.map(4096, 4096, false, true).unwrap().2);
    assert_eq!(
        open.map(4096, 4096, true, true).err(),
        Some(LxError::EACCES)
    );
}

#[test]
fn an_mmap_the_server_refuses_or_names_no_vmo_for_fails() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    assert_eq!(open.map(8192, 4096, true, false).err(), Some(LxError::EIO));
    assert_eq!(
        open.map(12288, 4096, true, false).err(),
        Some(LxError::ENXIO)
    );
}

#[test]
fn a_node_with_no_way_to_find_vmos_cannot_be_mapped() {
    let echo = echo();
    *echo.node.0.vmos.lock() = None;
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    assert_eq!(open.map(0, 4096, true, false).err(), Some(LxError::ENODEV));
}

#[test]
fn a_closed_open_is_told_to_the_server() {
    let echo = echo();
    let open = echo.node.open_client(0).unwrap();
    drop(open);
    // Told, not asked: it arrives a moment later.
    for _ in 0..1000 {
        if echo.released.load(Ordering::SeqCst) == 1 {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("the server was not told of the close");
}

#[test]
fn readiness_said_before_the_open_is_known_is_kept_for_it() {
    let echo = echo();
    // Fh 8 is the next open's; say it is readable before it is opened.
    echo.node.0.ready(8, POLLIN);
    let open = echo.node.open_client(2).unwrap();
    assert_eq!(ready(&open), (true, false, false, false));
}

#[test]
fn when_the_server_goes_its_opens_hang_up_and_ask_nothing() {
    let mut echo = echo();
    let open = echo.node.open_client(2).unwrap();
    echo.kill();
    assert_eq!(ready(&open), (false, false, true, true));
    let mut buf = [0u8; 4];
    assert!(matches!(open.read_at(0, &mut buf), Err(FsError::NoDevice)));
    assert!(matches!(open.write_at(0, b"x"), Err(FsError::NoDevice)));
    assert_eq!(
        echo.node.open_client(2).err(),
        Some(LxError::ENODEV),
        "nobody to open it"
    );
}

#[test]
fn a_name_is_a_few_plain_names() {
    for good in [
        "input/event4",
        "dsp",
        "snd/pcmC0D0p",
        "a/b/c/d",
        "bus-1_x.y",
    ] {
        assert!(valid_name(good), "{}", good);
    }
    for bad in [
        "",
        "/input",
        "input/",
        "a//b",
        "../x",
        "a/./b",
        "a/b/c/d/e",
        "sp ace",
        "ñ",
    ] {
        assert!(!valid_name(bad), "{}", bad);
    }
}

/// A request on a bare link whose server, a thread, reads `len` bytes of
/// the asker's memory at `addr` while the request waits, writes them back
/// upper-cased, and answers with how many it read. What the server saw
/// of the request (its id) comes back for the checks after the answer.
fn lend(asker: Option<Arc<VmAddressRegion>>, addr: u64, len: u64) -> (i64, u32, Arc<Fifo>) {
    use crate::process::remote_memory;
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let koid = ours.id();
    let link = Arc::new(Link::new(ours, window).unwrap());
    remember(koid, &link);
    let server_end = theirs.clone();
    let server = thread::spawn(move || loop {
        let mut m = [0u8; MSG];
        match theirs.read(MSG, &mut m, 1) {
            Ok(_) => {}
            Err(ZxError::SHOULD_WAIT) => {
                thread::yield_now();
                continue;
            }
            Err(e) => panic!("{:?}", e),
        }
        let req = Msg::decode(&m);
        // Another request's id, or another FIFO, reaches nothing.
        assert!(asker_of(theirs.as_ref(), req.reqid ^ (1 << 20)).is_none());
        let status = match asker_of(theirs.as_ref(), req.reqid) {
            None => -14,
            Some(vmar) => {
                let mut got = vec![0u8; req.b as usize];
                let n = remote_memory::read(&vmar, req.a as usize, &mut got);
                got.make_ascii_uppercase();
                remote_memory::write(&vmar, req.a as usize, &got[..n]);
                n as i64
            }
        };
        let reply = Msg {
            op: req.op,
            reqid: req.reqid,
            fh: req.fh,
            b: status as u64,
            ..Msg::default()
        };
        send(&theirs, reply);
        return req.reqid;
    });
    let answer = link.call_for(asker, OP_IOCTL, 1, 0, addr, len, &[]);
    let reqid = server.join().unwrap();
    let status = match answer {
        Ok(a) => a.count as i64,
        Err(Fail::Said(e)) => -(e as i64),
        Err(Fail::Gone) => panic!("gone"),
    };
    (status, reqid, server_end)
}

/// An address space with `text` at the address returned.
fn asker_with(text: &[u8]) -> (Arc<VmAddressRegion>, Arc<VmObject>, u64) {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    vmo.write(0, text).unwrap();
    let flags = zircon_object::vm::MMUFlags::READ | zircon_object::vm::MMUFlags::WRITE;
    // Over a page of the host's own, as `nvidia/pin/tests.rs` does: on libos
    // a root VMAR starts at 0, so `map(None, ..)` picks address 0, which the
    // host refuses (EPERM, `vm.mmap_min_addr`) to anyone but root.
    let page = core::alloc::Layout::from_size_align(4096, 4096).unwrap();
    let at = unsafe { std::alloc::alloc_zeroed(page) } as usize;
    vmar.map_at(at - vmar.addr(), vmo.clone(), 0, 4096, flags)
        .unwrap();
    (vmar, vmo, at as u64)
}

#[test]
fn a_waiting_ioctl_lends_its_memory_to_the_server_until_it_is_answered() {
    let (vmar, vmo, at) = asker_with(b"hello, nvidia");
    let (status, reqid, server_end) = lend(Some(vmar), at, 5);
    assert_eq!(status, 5);
    let mut back = [0u8; 13];
    vmo.read(0, &mut back).unwrap();
    assert_eq!(&back, b"HELLO, nvidia");
    // Answered: out of reach again.
    assert!(asker_of(server_end.as_ref(), reqid).is_none());
}

#[test]
fn the_server_reads_no_further_than_the_asker_could() {
    let (vmar, _vmo, at) = asker_with(b"edge");
    // The page after the mapping is a hole: the copy stops at it.
    let (status, _, _) = lend(Some(vmar), at + 4096 - 2, 8);
    assert_eq!(status, 2);
}

#[test]
fn a_request_that_lent_nothing_reaches_nothing() {
    let (status, _, _) = lend(None, 0x1000, 4);
    assert_eq!(status, -14);
}

/// An evdev node, served by [`echo_server`].
fn input_echo() -> Echo {
    echo_at("input/event0", rcore_fs::vfs::make_rdev(13, 64))
}

#[test]
fn an_input_node_keeps_what_is_open_of_it_for_the_next_server() {
    let mut echo = input_echo();
    let open = echo.node.open_client(2).unwrap();
    let other = echo.node.open_client(2).unwrap();
    // The server dies: the node waits for the next, and what is open of it
    // has not hung up.
    let turn = echo.node.server_went().expect("an evdev node waits");
    let _ = echo.server.take().unwrap().join();
    assert_eq!(ready(&open), (false, true, false, false));
    // A request meanwhile waits for the next server.
    let writer = thread::spawn(move || {
        let wrote = open.write_at(0, b"hi");
        (open, wrote)
    });
    thread::sleep(std::time::Duration::from_millis(20));
    let (link, _released, server, _servers) = echo_server();
    echo.node.0.take_over(link);
    echo.server = Some(server);
    let (open, wrote) = writer.join().unwrap();
    assert_eq!(wrote, Ok(2));
    // Each open is the next server's own open now: what one wrote is its
    // own, and readable.
    let mut buf = [0u8; 4];
    assert_eq!(open.read_at(0, &mut buf), Ok(2));
    assert_eq!(&buf[..2], b"hi");
    assert!(matches!(other.read_at(0, &mut buf), Err(FsError::Again)));
    assert!(echo.node.taken_over_since(turn));
    // A new open is the next server's too.
    assert!(echo.node.open_client(2).is_ok());
}

#[test]
fn an_input_node_whose_server_never_comes_back_hangs_up_after_the_wait() {
    let mut echo = input_echo();
    let open = echo.node.open_client(2).unwrap();
    let turn = echo.node.server_went().unwrap();
    let _ = echo.server.take().unwrap().join();
    assert!(!echo.node.taken_over_since(turn), "none came");
    assert_eq!(ready(&open), (false, false, true, true));
    let mut buf = [0u8; 4];
    assert!(matches!(open.read_at(0, &mut buf), Err(FsError::NoDevice)));
}

#[test]
fn any_other_node_hangs_up_as_soon_as_its_server_goes() {
    let mut echo = echo();
    let open = echo.node.open_client(2).unwrap();
    assert_eq!(echo.node.server_went(), None);
    let _ = echo.server.take().unwrap().join();
    assert_eq!(ready(&open), (false, false, true, true));
}

/// A sound card's PCM node, served by [`echo_server`].
fn sound_echo() -> Echo {
    echo_at("snd/pcmC0D0p", rcore_fs::vfs::make_rdev(116, 16))
}

#[test]
fn a_sound_node_tells_the_next_server_the_setup_of_each_open() {
    let mut echo = sound_echo();
    let open = echo.node.open_client(2).unwrap();
    let other = echo.node.open_client(2).unwrap();
    {
        let open = open.downcast_ref::<ServedOpen>().unwrap();
        // What comes back is what is kept: the rate the server settled on.
        let mut rate = 96_000u32;
        open.ioctl(SET_RATE, &mut rate as *mut u32 as usize)
            .unwrap();
        assert_eq!(rate, 48_000);
        open.ioctl(START, 0).unwrap();
        // The latest of a command goes last, as a stream set up again is
        // started again after.
        let mut rate = 44_100u32;
        open.ioctl(SET_RATE, &mut rate as *mut u32 as usize)
            .unwrap();
        open.ioctl(START, 0).unwrap();
        // Refused: not kept.
        let mut zero = 0u32;
        assert_eq!(
            open.ioctl(SET_RATE, &mut zero as *mut u32 as usize),
            Err(LxError::EINVAL)
        );
        assert_eq!(open.ioctl(GET_RATE, 0).unwrap(), 44_100);
    }
    let turn = echo.node.server_went().expect("a sound node waits");
    let _ = echo.server.take().unwrap().join();
    let (link, _released, server, _servers) = echo_server();
    echo.node.0.take_over(link);
    echo.server = Some(server);
    opened_again(&echo);
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    // The next server was told the setup, in order: the rate first, so the
    // start it was told after was one it took.
    assert_eq!(open.ioctl(GET_RATE, 0).unwrap(), 44_100);
    assert_eq!(open.ioctl(STARTS, 0).unwrap(), 1);
    // An open with nothing kept is opened again, and nothing more.
    let other = other.downcast_ref::<ServedOpen>().unwrap();
    assert_eq!(other.ioctl(GET_RATE, 0).unwrap(), 0);
    assert!(echo.node.taken_over_since(turn));
}

#[test]
fn an_open_the_next_server_will_not_set_up_again_hangs_up() {
    let mut echo = sound_echo();
    let open = echo.node.open_client(2).unwrap();
    let mut rate = 8_000u32;
    open.downcast_ref::<ServedOpen>()
        .unwrap()
        .ioctl(SET_RATE, &mut rate as *mut u32 as usize)
        .unwrap();
    let plain = echo.node.open_client(2).unwrap();
    let _ = echo.node.server_went().unwrap();
    let _ = echo.server.take().unwrap().join();
    let (link, released, server, _servers) = echo_server_with(true);
    echo.node.0.take_over(link);
    echo.server = Some(server);
    // The one it refused hangs up, and is let go of on the next server;
    // the other goes on.
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    assert_eq!(open.ioctl(GET_RATE, 0), Err(LxError::ENODEV));
    assert_eq!(ready(&plain), (false, true, false, false));
    for _ in 0..200 {
        if released.load(Ordering::SeqCst) == 1 {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

#[test]
fn the_nodes_that_outlive_their_server_are_input_and_sound() {
    let input = rcore_fs::vfs::make_rdev(13, 64);
    assert!(outlives_server("input/event0", input));
    assert!(outlives_server("dsp", 0));
    assert!(outlives_server("dsp1", 0));
    assert!(outlives_server("snd/pcmC1D0p", 0));
    assert!(outlives_server("snd/controlC0", 0));
    assert!(!outlives_server("dspx", 0));
    assert!(!outlives_server("test/echo0", 0));
    assert!(!outlives_server(
        "input/event0",
        rcore_fs::vfs::make_rdev(240, 1)
    ));
}

#[test]
fn the_limits_are_the_ones_the_header_promises() {
    // A node whose server died waits for the next as long as a served disk
    // or mount does, longer than init's longest pause between two starts of
    // a service that keeps dying (8 s).
    assert_eq!(SERVER_GRACE_MS, 10_000);
    assert_eq!(ServedNode::GRACE_MS, SERVER_GRACE_MS);
    // Readiness said of opens the kernel does not know yet.
    assert_eq!(EARLY_KEPT, 64);
    // The setup of an open the next server is told again, and how many
    // times a server may ask for more of the caller's memory before the
    // call is failed.
    assert_eq!(wire::OPEN_SETUP_MAX, 16);
    assert_eq!(wire::FETCH_ROUNDS, 4);
}

/// An open of no node, for what [`Open`] answers by itself.
fn bare_open() -> Open {
    Open {
        fh: AtomicU32::new(8),
        turn: AtomicU64::new(0),
        flags: 0,
        bus: EventBus::new(),
        lost: AtomicBool::new(false),
        setup: Mutex::new(Vec::new()),
        lean: Mutex::new(pcm_lean::Page::default()),
    }
}

#[test]
fn the_setup_kept_is_the_latest_of_each_command_and_the_newest_of_them() {
    let open = bare_open();
    for cmd in 1..=wire::OPEN_SETUP_MAX as u32 {
        open.keep(cmd, cmd as u64, vec![cmd as u8]);
    }
    assert_eq!(open.setup.lock().len(), wire::OPEN_SETUP_MAX);
    // The latest of a command is the only one kept of it, and goes last: a
    // stream set up again is started again after it is tuned.
    open.keep(1, 99, vec![9]);
    {
        let setup = open.setup.lock();
        assert_eq!(setup.len(), wire::OPEN_SETUP_MAX);
        assert_eq!(setup.last().map(|k| (k.cmd, k.arg)), Some((1, 99)));
        assert_eq!(setup.first().map(|k| k.cmd), Some(2));
    }
    // One command more than fit: the oldest goes, not the newest.
    open.keep(100, 0, vec![]);
    let setup = open.setup.lock();
    assert_eq!(setup.len(), wire::OPEN_SETUP_MAX);
    assert_eq!(setup.first().map(|k| k.cmd), Some(3));
    assert_eq!(setup.last().map(|k| k.cmd), Some(100));
}

#[test]
fn a_readiness_with_nothing_ready_still_says_something() {
    let echo = echo();
    let open = echo.node.open_client(2).unwrap();
    let bus = open.downcast_ref::<ServedOpen>().unwrap().bus();
    // Fh 8 is the first open's, as the echo server names them.
    let seq = bus.lock().seq();
    echo.node.0.ready(8, 0);
    assert_eq!(ready(&open), (false, false, false, false));
    assert_eq!(
        bus.lock().seq(),
        seq + 1,
        "a READY with nothing ready still ends the wait it was sent for"
    );
    // And one that says something ready says it once.
    let seq = bus.lock().seq();
    echo.node.0.ready(8, POLLIN);
    assert_eq!(ready(&open), (true, false, false, false));
    assert_eq!(bus.lock().seq(), seq + 1);
}

#[test]
fn readiness_said_early_is_kept_by_name_and_the_latest_of_each_name() {
    let echo = echo();
    // Fhs 8 and 9 are the next two opens'.
    echo.node.0.ready(9, POLLIN);
    echo.node.0.ready(8, POLLIN);
    // The latest word about one open says nothing about the other's.
    echo.node.0.ready(8, POLLOUT);
    let one = echo.node.open_client(2).unwrap();
    let two = echo.node.open_client(2).unwrap();
    assert_eq!(ready(&one), (false, true, false, false));
    assert_eq!(ready(&two), (true, false, false, false));
    assert!(
        echo.node.0.early.lock().is_empty(),
        "each word was taken by the open it was about, not kept for another"
    );
}

#[test]
fn past_what_is_kept_of_the_early_readiness_the_oldest_word_goes() {
    let echo = echo();
    // Fh 8 is the next open's, said first and crowded out by a word about
    // EARLY_KEPT opens that are not it.
    echo.node.0.ready(8, POLLIN);
    for fh in 100..100 + EARLY_KEPT as u32 {
        echo.node.0.ready(fh, POLLIN);
    }
    assert_eq!(echo.node.0.early.lock().len(), EARLY_KEPT);
    let open = echo.node.open_client(2).unwrap();
    assert_eq!(
        ready(&open),
        (false, true, false, false),
        "the oldest word went, not the newest: the open is as its answer said"
    );
}

#[test]
fn an_open_let_go_of_takes_only_its_own_name_with_it() {
    let echo = echo();
    // Two opens that the server named the same, in turn: the one the node
    // knows under that name is the one that has it now.
    let mine = Arc::new(bare_open());
    let theirs = Arc::new(bare_open());
    echo.node.0.opens.lock().insert(8, Arc::downgrade(&theirs));
    drop(ServedOpen {
        node: echo.node.0.clone(),
        open: mine,
    });
    assert!(
        echo.node.0.opens.lock().contains_key(&8),
        "the other open's name is not this one's to take"
    );
}

/// `_IOR('T', 0x11, [u8; 16])`: sixteen bytes out, of which the liar
/// answers four.
const GIVE: u32 = 0x8010_5411;
/// `_IO('T', 0x12)`: the liar asks for two ranges of the caller's memory
/// and answers enough for one.
const TWO: u32 = 0x5412;
/// `_IO('T', 0x13)`: the liar asks for more, round after round, for ever.
const GREEDY: u32 = 0x5413;
/// `_IO('T', 0x14)`: never done, however often it is asked.
const NEVER: u32 = 0x5414;
/// `SNDRV_PCM_IOCTL_HW_PARAMS`: `_IOWR('A', 0x11, struct snd_pcm_hw_params)`,
/// which the liar answers with the frame size below.
const HW_PARAMS: u32 = 0xc260_4111;

/// A `struct snd_pcm_hw_params` whose frame is `bits` bits: flags, 3 masks
/// and 5 reserved ones of 32 bytes, then the intervals of 12 bytes from
/// SAMPLE_BITS on (`snd::hw_params_frame_bytes`).
fn hw_params(bits: u32) -> Vec<u8> {
    let at = 4 + 8 * 32 + 12;
    let mut p = vec![0u8; 608];
    p[at..at + 4].copy_from_slice(&bits.to_ne_bytes());
    p[at + 4..at + 8].copy_from_slice(&bits.to_ne_bytes());
    p
}

/// A server that overstates every answer: a `read` of more bytes than were
/// asked for, a `write` of more than it was given, an `ioctl` that says it
/// gave more than it did, and one that keeps asking for more of the
/// caller's memory. [`Echo::released`] counts the rounds of the last.
fn liar() -> Echo {
    liar_at("test/liar0", rcore_fs::vfs::make_rdev(240, 2))
}

/// [`liar`], of a node at `name` numbered `rdev`.
fn liar_at(name: &str, rdev: usize) -> Echo {
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let link = Arc::new(Link::new(ours, window.clone()).unwrap());
    let rounds = Arc::new(AtomicUsize::new(0));
    let servers = Arc::new(std::sync::Mutex::new(Some(theirs.clone())));
    let count = rounds.clone();
    let server = thread::spawn(move || loop {
        let mut m = [0u8; MSG];
        match theirs.read(MSG, &mut m, 1) {
            Ok(_) => {}
            Err(ZxError::SHOULD_WAIT) => {
                thread::yield_now();
                continue;
            }
            Err(e) => return e,
        }
        let req = Msg::decode(&m);
        let slot = (req.reqid as usize & (SLOTS - 1)) * SLOT_LEN;
        let mut reply = Msg {
            op: req.op,
            reqid: req.reqid,
            fh: req.fh,
            ..Msg::default()
        };
        let status: i64 = match req.op {
            OP_OPEN => {
                reply.fh = 8;
                reply.a = POLLIN | POLLOUT;
                0
            }
            OP_RELEASE => continue,
            // Four bytes, said to be two thousand.
            OP_READ => {
                window.write(slot, b"abcd").unwrap();
                reply.len = 4;
                2000
            }
            // Ten more than it was given.
            OP_WRITE => req.len as i64 + 10,
            // Four bytes of the sixteen the command carries out.
            OP_IOCTL if req.a as u32 == GIVE => {
                window.write(slot, b"WXYZ").unwrap();
                reply.len = 4;
                0
            }
            // Two ranges of the caller's asked for, one of them answered.
            OP_IOCTL if req.a as u32 == TWO => {
                let iov = Iov {
                    ins: vec![],
                    outs: vec![(req.b, 4), (req.b + 4, 4)],
                }
                .encode();
                window.write(slot, &iov).unwrap();
                reply.len = iov.len() as u32;
                reply.a = IOCTL_FETCH;
                0
            }
            super::wire::OP_IOCTL_IOV if req.a as u32 == TWO => {
                window.write(slot, b"ZZZZQQQQ").unwrap();
                reply.len = 4;
                0
            }
            // Nothing is ever enough.
            OP_IOCTL | super::wire::OP_IOCTL_IOV if req.a as u32 == GREEDY => {
                if req.op == super::wire::OP_IOCTL_IOV {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                let iov = Iov {
                    ins: vec![],
                    outs: vec![],
                }
                .encode();
                window.write(slot, &iov).unwrap();
                reply.len = iov.len() as u32;
                reply.a = IOCTL_FETCH;
                0
            }
            // Never done: each ask counted.
            OP_IOCTL if req.a as u32 == NEVER => {
                count.fetch_add(1, Ordering::SeqCst);
                -11
            }
            // The frame the card settled on, over the argument.
            OP_IOCTL if req.a as u32 == HW_PARAMS => {
                let p = hw_params(32);
                window.write(slot, &p).unwrap();
                reply.len = p.len() as u32;
                0
            }
            _ => -25,
        };
        reply.b = status as u64;
        send(&theirs, reply);
    });
    let node = ServedNode::new(link, name, rdev, 0o660);
    Echo {
        node,
        released: rounds,
        server: Some(server),
        servers,
    }
}

#[test]
fn what_a_server_says_it_gave_is_cut_to_what_was_asked_of_it() {
    let echo = liar();
    let open = echo.node.open_client(2).unwrap();
    // A read is what was asked for at most, whatever the server says it
    // put there.
    let mut buf = [0u8; 4];
    assert_eq!(open.read_at(0, &mut buf), Ok(4));
    assert_eq!(&buf, b"abcd");
    // A write took no more than it was given.
    assert_eq!(open.write_at(0, b"four"), Ok(4));
    // An `ioctl` gives back what the server answered, not what the command
    // says it carries: the rest of the argument is the program's own.
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let mut arg = [b'.'; 16];
    assert_eq!(open.ioctl(GIVE, arg.as_mut_ptr() as usize), Ok(0));
    assert_eq!(&arg, b"WXYZ............");
    // The kernel's own `ioctl` reads the answer it was given.
    let mut out = [0u8; 8];
    assert_eq!(open.ioctl_read(GIVE, &mut out), Ok(4));
    assert_eq!(&out, b"WXYZ\0\0\0\0");
}

#[test]
fn a_fetch_answered_short_leaves_the_ranges_it_did_not_fill_alone() {
    let echo = liar();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let mut arg = [0u8; 8];
    assert_eq!(open.ioctl(TWO, arg.as_mut_ptr() as usize), Ok(0));
    assert_eq!(
        &arg, b"ZZZZ\0\0\0\0",
        "the second range was not answered for: it is the program's own"
    );
}

#[test]
fn a_server_that_keeps_asking_for_more_is_failed_after_its_rounds() {
    let echo = liar();
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    assert_eq!(open.ioctl(GREEDY, 0), Err(LxError::EIO));
    assert_eq!(
        echo.released.load(Ordering::SeqCst),
        wire::FETCH_ROUNDS,
        "asked for more as many times as it is let, and no more"
    );
}

#[test]
fn a_hw_params_a_served_card_answered_says_the_frame_of_its_stream() {
    // A card of its own: the others' frame sizes are other tests'.
    let card = 5;
    let name = alloc::format!("snd/pcmC{}D0p", card);
    super::super::snd::SERVED_FRAME_BYTES[card].store(0, Ordering::Relaxed);
    let echo = liar_at(&name, rcore_fs::vfs::make_rdev(116, 16));
    let open = echo.node.open_client(2).unwrap();
    let open = open.downcast_ref::<ServedOpen>().unwrap();
    let mut arg = hw_params(0);
    assert_eq!(open.ioctl(HW_PARAMS, arg.as_mut_ptr() as usize), Ok(0));
    assert_eq!(
        super::super::snd::served_frame_bytes(&name),
        Some(4),
        "the period the card settled on is the one its timer ticks by"
    );
    super::super::snd::SERVED_FRAME_BYTES[card].store(0, Ordering::Relaxed);
}

#[test]
fn a_waiting_ioctl_asks_again_only_once_the_server_has_said_something() {
    let echo = liar();
    let open = echo.node.open_client(2).unwrap();
    let asks = echo.released.clone();
    let waiter = thread::spawn(move || {
        let served = open.downcast_ref::<ServedOpen>().unwrap();
        async_std::task::block_on(served.ioctl_waiting(NEVER, 0))
    });
    // Asked once, and the wait is on the server now: nothing is asked of
    // it again until it says something of the open.
    thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(asks.load(Ordering::SeqCst), 1, "asked once and waiting");
    {
        let held = echo.servers.lock().unwrap();
        let server_end = held.as_ref().unwrap();
        send(
            server_end,
            Msg {
                op: OP_READY,
                fh: 8,
                a: POLLOUT,
                ..Msg::default()
            },
        );
    }
    echo.node.look();
    for _ in 0..200 {
        if asks.load(Ordering::SeqCst) == 2 {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        asks.load(Ordering::SeqCst),
        2,
        "said something: asked again"
    );
    // The server goes: the wait ends with it.
    echo.node.server_left();
    assert_eq!(waiter.join().unwrap(), Err(LxError::ENODEV));
}

/// A waker that counts what it was woken for.
struct Counted(Arc<AtomicUsize>);

impl std::task::Wake for Counted {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn a_wait_for_the_server_to_say_something_parks_until_it_does() {
    let bus = EventBus::new();
    // A READY with nothing ready moves the bus's own counter and none of
    // the four bits': what a wait parks against is the bits' own, so that
    // a word about the other direction does not end it at once.
    bus.lock().touch();
    let seen = bus.lock().seq();
    let woken = Arc::new(AtomicUsize::new(0));
    let waker = core::task::Waker::from(Arc::new(Counted(woken.clone())));
    let mut cx = core::task::Context::from_waker(&waker);
    let mut said = alloc::boxed::Box::pin(SaidSince {
        bus: bus.clone(),
        seen,
        sub: None,
    });
    assert!(
        said.as_mut().poll(&mut cx).is_pending(),
        "the server has said nothing since"
    );
    assert_eq!(woken.load(Ordering::SeqCst), 0, "parked, not woken");
    bus.lock().change(READINESS, Event::READABLE);
    assert_eq!(woken.load(Ordering::SeqCst), 1, "the server said something");
    assert!(said.as_mut().poll(&mut cx).is_ready());
}

#[test]
fn a_name_of_a_node_is_sixty_four_bytes_a_part_at_most() {
    let long = alloc::string::String::from_utf8(vec![b'x'; 64]).unwrap();
    assert!(valid_name(&long));
    assert!(valid_name(&alloc::format!("snd/{}", long)));
    assert!(!valid_name(&alloc::format!("{}x", long)));
    assert!(!valid_name(&alloc::format!("snd/{}x", long)));
}

#[test]
fn the_next_server_hears_the_readiness_of_the_opens_it_opened_again() {
    let mut echo = input_echo();
    let open = echo.node.open_client(2).unwrap();
    // A word about an open that is not this one is not this one's.
    echo.node.0.ready(99, POLLIN);
    let turn = echo.node.server_went().unwrap();
    let _ = echo.server.take().unwrap().join();
    let (link, _released, server, _servers) = echo_server();
    echo.node.0.take_over(link);
    echo.server = Some(server);
    opened_again(&echo);
    assert_eq!(
        ready(&open),
        (false, true, false, false),
        "the open is as the next server's answer said, and no more"
    );
    // What is written to it makes it readable: the next server's word about
    // it reaches it under the name that server gave it.
    assert_eq!(open.write_at(0, b"hi"), Ok(2));
    assert_eq!(ready(&open), (true, true, false, false));
    assert!(echo.node.taken_over_since(turn));
}

#[test]
fn the_names_the_dead_server_gave_are_not_the_next_servers() {
    let mut echo = input_echo();
    let open = echo.node.open_client(2).unwrap();
    // An open the dead server named 50: the next one names it its own way.
    let ghost = Arc::new(bare_open());
    echo.node.0.opens.lock().insert(50, Arc::downgrade(&ghost));
    let turn = echo.node.server_went().unwrap();
    let _ = echo.server.take().unwrap().join();
    let (link, _released, server, _servers) = echo_server();
    echo.node.0.take_over(link);
    echo.server = Some(server);
    opened_again(&echo);
    assert!(
        !echo.node.0.opens.lock().contains_key(&50),
        "the dead server's names are gone: the next one's may be the same \
         numbers for other opens"
    );
    assert_eq!(echo.node.0.opens.lock().len(), 2);
    assert!(echo.node.taken_over_since(turn));
    drop(open);
}

#[test]
fn a_node_taken_over_waits_again_while_its_opens_are_opened_again() {
    let mut echo = input_echo();
    let open = echo.node.open_client(2).unwrap();
    // Nobody asked it to wait: what the next server's taking over gives it
    // is a wait of its own, while it opens the open again, so that a
    // request meanwhile waits for that instead of being told ENODEV.
    assert_eq!(echo.node.0.until.load(Ordering::Acquire), 0);
    echo.kill();
    let _ = echo.server.take().unwrap().join();
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    echo.node
        .0
        .take_over(Arc::new(Link::new(ours, window).unwrap()));
    assert!(
        echo.node.0.waits(),
        "what is open of it waits while it is opened again"
    );
    // Nobody answers for it after all: the open hangs up and the wait ends.
    drop(theirs);
    for _ in 0..600 {
        if echo.node.0.until.load(Ordering::Acquire) == 0 {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(echo.node.0.until.load(Ordering::Acquire), 0);
    assert_eq!(ready(&open), (false, false, true, true));
}

#[test]
fn an_open_the_dead_server_answered_after_the_take_over_is_asked_of_the_next() {
    let mut echo = input_echo();
    // A server that holds the answer to one open until told to give it,
    // naming it 8, as the next echo server names its first open too.
    let (ours, theirs) = Fifo::create(SLOTS * 2, MSG);
    let window = VmObject::new_paged((SLOTS * SLOT_LEN).div_ceil(4096));
    let slow = Arc::new(Link::new(ours, window).unwrap());
    let (asked_tx, asked_rx) = std::sync::mpsc::channel::<()>();
    let (answer_tx, answer_rx) = std::sync::mpsc::channel::<()>();
    let slow_server = thread::spawn(move || {
        let mut m = [0u8; MSG];
        loop {
            match theirs.read(MSG, &mut m, 1) {
                Ok(_) => break,
                Err(ZxError::SHOULD_WAIT) => thread::yield_now(),
                Err(e) => panic!("{:?}", e),
            }
        }
        let req = Msg::decode(&m);
        assert_eq!(req.op, OP_OPEN);
        asked_tx.send(()).unwrap();
        answer_rx.recv().unwrap();
        send(
            &theirs,
            Msg {
                op: req.op,
                reqid: req.reqid,
                fh: 8,
                a: POLLOUT,
                ..Msg::default()
            },
        );
        // Kept open until the test is done with the link.
        theirs
    });
    echo.kill();
    let _ = echo.server.take().unwrap().join();
    echo.node.0.take_over(slow);
    opened_again(&echo);
    let node = echo.node.clone();
    let opener = thread::spawn(move || node.open_client(2));
    asked_rx.recv().unwrap();
    // While that server holds its answer, the next server takes over.
    let (link, _released, server, _servers) = echo_server();
    echo.node.0.take_over(link);
    echo.server = Some(server);
    opened_again(&echo);
    answer_tx.send(()).unwrap();
    let open = opener.join().unwrap().expect("the next server opens it");
    let _theirs = slow_server.join().unwrap();
    // The open is the next server's: it answers for it, and its name in
    // the node's map is that server's.
    assert_eq!(open.write_at(0, b"hi"), Ok(2));
    let mut buf = [0u8; 4];
    assert_eq!(open.read_at(0, &mut buf), Ok(2));
    assert_eq!(&buf[..2], b"hi");
    assert_eq!(echo.node.0.opens.lock().len(), 1);
    let other = echo.node.open_client(2).unwrap();
    assert_eq!(other.write_at(0, b"x"), Ok(1));
    assert_eq!(ready(&open), (false, true, false, false), "not the other's");
}
