//! The hub code run against a hub made of memory: a thread that plays the
//! hub's endpoint 0 and the controller's command ring, and writes down
//! every request the driver made. The pure helpers (`hub_change_features`,
//! `hub_port_tries`, `debounce`...) have tests of their own in `tests.rs`;
//! these check that `hub_port` and `hub_own_changes` put them together in
//! the order and with the arguments USB 2.0 §11.24 and USB 3.2 §10.16 ask
//! for.
use super::tests::{fake, Fake};
use super::*;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// One request the hub was sent: bmRequestType, bRequest, wValue, wIndex.
type Req = (u8, u8, u16, u16);

/// What the hub answers a request: the data of an IN one, or a stall.
enum Reply {
    Data(Vec<u8>),
    Stall,
}

/// The hub of slot `slot` (a device of `f`), answered by `hub` from
/// another thread until the returned handle is joined. Every command on
/// the command ring is answered with the completion code and the slot
/// `command` gives for its TRB.
struct Player {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<(Vec<Req>, Vec<u32>, usize)>,
}

fn play(
    f: &Fake,
    slot: u8,
    mut hub: impl FnMut(Req) -> Reply + Send + 'static,
    mut command: impl FnMut(&Trb) -> (u32, u32) + Send + 'static,
) -> Player {
    let d = &f.x.devices[f.x.device(slot).unwrap()];
    let ep0 = (
        d.ep0.ptr as usize,
        d.ep0.at.enq,
        d.ep0.at.cycle,
        d.ep0.at.len,
    );
    let cmd = (
        f.x.cmd.ptr as usize,
        f.x.cmd.at.enq,
        f.x.cmd.at.cycle,
        f.x.cmd.at.len,
    );
    let events = f.x.events as usize;
    let mut posted = f.posted();
    let stop = Arc::new(AtomicBool::new(false));
    let done = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut reqs = Vec::new();
        let mut cmds = Vec::new();
        // Where each ring's producer is, as this side follows it.
        let (mut e_at, mut e_cycle) = (ep0.1, ep0.2);
        let (mut c_at, mut c_cycle) = (cmd.1, cmd.2);
        let mut setup: Option<(Req, u16)> = None;
        let mut data: Option<(u64, usize)> = None;
        let post = |posted: &mut usize, ev: Trb| {
            let i = *posted;
            *posted += 1;
            let cycle = (i / EVENT_LEN).is_multiple_of(2) as u32;
            // SAFETY: entry `i` of the event ring, which the test keeps
            // until it joins this thread; word 3, with the cycle bit,
            // goes last.
            unsafe {
                let e = (events as *mut u32).add((i % EVENT_LEN) * 4);
                std::ptr::write_volatile(e, ev[0]);
                std::ptr::write_volatile(e.add(1), ev[1]);
                std::ptr::write_volatile(e.add(2), ev[2]);
                fence(Ordering::SeqCst);
                std::ptr::write_volatile(e.add(3), ev[3] | cycle);
            }
        };
        let next = |base: usize, at: &mut usize, cycle: &mut bool, len: usize| {
            // SAFETY: entry `at` of a ring the test keeps.
            let t = unsafe { std::ptr::read_volatile((base as *const Trb).add(*at)) };
            if t[3] & TRB_CYCLE != *cycle as u32 || trb_type(&t) == 0 {
                return None;
            }
            let addr = (base + *at * 16) as u64;
            *at += 1;
            if *at == len - 1 {
                *at = 0;
                *cycle = !*cycle;
            }
            Some((addr, t))
        };
        while !done.load(Ordering::SeqCst) {
            let mut idle = true;
            while let Some((at, t)) = next(cmd.0, &mut c_at, &mut c_cycle, cmd.3) {
                idle = false;
                let ty = trb_type(&t);
                cmds.push(ty);
                let (cc, slot) = command(&t);
                post(
                    &mut posted,
                    [
                        at as u32,
                        (at >> 32) as u32,
                        cc << 24,
                        EV_COMMAND << 10 | slot << 24,
                    ],
                );
            }
            while let Some((at, t)) = next(ep0.0, &mut e_at, &mut e_cycle, ep0.3) {
                idle = false;
                let ev = |cc: u32, rest: u32| {
                    [
                        at as u32,
                        (at >> 32) as u32,
                        cc << 24 | rest,
                        EV_TRANSFER << 10 | (slot as u32) << 24 | 1 << 16,
                    ]
                };
                match trb_type(&t) {
                    TRB_SETUP => {
                        let r = (
                            t[0] as u8,
                            (t[0] >> 8) as u8,
                            (t[0] >> 16) as u16,
                            t[1] as u16,
                        );
                        setup = Some((r, (t[1] >> 16) as u16));
                        data = None;
                    }
                    TRB_DATA => data = Some((at, t[0] as usize | (t[1] as usize) << 32)),
                    TRB_STATUS => {
                        let Some((r, len)) = setup.take() else {
                            continue;
                        };
                        reqs.push(r);
                        match hub(r) {
                            Reply::Stall => post(&mut posted, ev(CC_STALL, 0)),
                            Reply::Data(bytes) => {
                                if let Some((data_at, buf)) = data.take() {
                                    let n = bytes.len().min(len as usize);
                                    // SAFETY: the device's page, which the
                                    // data TRB names, `len` bytes of it.
                                    unsafe {
                                        std::ptr::copy_nonoverlapping(
                                            bytes.as_ptr(),
                                            buf as *mut u8,
                                            n,
                                        )
                                    };
                                    if n < len as usize {
                                        post(
                                            &mut posted,
                                            [
                                                data_at as u32,
                                                (data_at >> 32) as u32,
                                                CC_SHORT << 24 | (len as u32 - n as u32),
                                                EV_TRANSFER << 10 | (slot as u32) << 24 | 1 << 16,
                                            ],
                                        );
                                    }
                                }
                                post(&mut posted, ev(CC_SUCCESS, 0));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if idle {
                std::thread::yield_now();
            }
        }
        (reqs, cmds, posted)
    });
    Player { stop, thread }
}

impl Player {
    /// Every request the hub got and every command the controller did.
    fn end(self, f: &mut Fake) -> (Vec<Req>, Vec<u32>) {
        self.stop.store(true, Ordering::SeqCst);
        let (reqs, cmds, posted) = self.thread.join().unwrap();
        f.set_posted(posted);
        (reqs, cmds)
    }
}

/// Every command done, for the slot it names.
fn done(t: &Trb) -> (u32, u32) {
    (CC_SUCCESS, t[3] >> 24)
}

/// No slot for a new device (No Slots Available Error); the rest done.
fn no_slot(t: &Trb) -> (u32, u32) {
    if trb_type(t) == TRB_ENABLE_SLOT {
        (9, 0)
    } else {
        done(t)
    }
}

/// A port status as GET_STATUS answers it: wPortStatus, wPortChange.
fn port(status: u16, change: u16) -> Reply {
    let [a, b] = status.to_le_bytes();
    let [c, d] = change.to_le_bytes();
    Reply::Data(vec![a, b, c, d])
}

const GET_PORT_STATUS: u8 = 0xa3;
const PORT_REQUEST: u8 = 0x23;
/// PORT_POWER, as a USB 2 hub's port reports it.
const POWERED: u16 = 1 << 8;

/// A hub in slot 3 with 4 ports, and a device in slot 5 on its port 2.
fn hub_with_child() -> (Fake, usize) {
    let mut f = fake(256 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    f.device(5);
    let c = f.x.device(5).unwrap();
    f.x.devices[c].parent = Some((3, 2));
    (f, h)
}

#[test]
fn a_device_unplugged_from_a_hub_port_is_forgotten_and_the_change_cleared() {
    let (mut f, h) = hub_with_child();
    f.x.hubs[h].as_mut().unwrap().tries[2] = 3;
    let p = play(
        &f,
        3,
        |r| match r {
            (GET_PORT_STATUS, REQ_GET_STATUS, 0, 2) => port(POWERED, HUB_CHANGE_CONNECTION),
            _ => Reply::Data(Vec::new()),
        },
        done,
    );
    let out = f.x.hub_port_look(h, 2);
    let (reqs, cmds) = p.end(&mut f);
    assert!(out.is_ok(), "{:?}", out.err().map(|_| ()));
    assert_eq!(
        reqs,
        [
            (GET_PORT_STATUS, REQ_GET_STATUS, 0, 2),
            (PORT_REQUEST, REQ_CLEAR_FEATURE, HUB_C_PORT_CONNECTION, 2),
        ]
    );
    assert_eq!(cmds, [TRB_DISABLE_SLOT], "its slot goes back");
    assert_eq!(f.x.device(5), None, "the device is forgotten");
    assert!(f.x.device(3).is_some(), "the hub is not");
    assert_eq!(
        f.x.hubs[h].as_ref().unwrap().tries[2],
        0,
        "an empty port is owed its tries again"
    );
}

#[test]
fn a_device_still_on_its_hub_port_is_left_as_it_is() {
    let (mut f, h) = hub_with_child();
    let p = play(
        &f,
        3,
        |r| match r {
            (GET_PORT_STATUS, REQ_GET_STATUS, 0, 2) => {
                port(POWERED | HUB_STATUS_CONNECTED | 1 << 1, 0)
            }
            _ => Reply::Data(Vec::new()),
        },
        done,
    );
    let out = f.x.hub_port_look(h, 2);
    let (reqs, cmds) = p.end(&mut f);
    let Ok(out) = out else {
        panic!("the hub answered")
    };
    assert!(out.added.is_empty() && out.gone.is_empty());
    assert_eq!(reqs, [(GET_PORT_STATUS, REQ_GET_STATUS, 0, 2)]);
    assert!(cmds.is_empty(), "nothing reset, nothing enumerated");
    assert!(f.x.device(5).is_some());
}

#[test]
fn a_hub_port_that_used_up_its_tries_is_not_reset_again() {
    let mut f = fake(256 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    f.x.hubs[h].as_mut().unwrap().tries[1] = PORT_INIT_TRIES;
    let p = play(
        &f,
        3,
        |r| match r {
            (GET_PORT_STATUS, REQ_GET_STATUS, 0, 1) => port(POWERED | HUB_STATUS_CONNECTED, 0),
            _ => Reply::Data(Vec::new()),
        },
        done,
    );
    let out = f.x.hub_port_look(h, 1);
    let (reqs, cmds) = p.end(&mut f);
    assert!(out.is_ok());
    assert_eq!(reqs, [(GET_PORT_STATUS, REQ_GET_STATUS, 0, 1)]);
    assert!(cmds.is_empty());
    assert_eq!(f.x.hubs[h].as_ref().unwrap().tries[1], PORT_INIT_TRIES);
}

/// What a port plugged in answers: connected and its connection change
/// raised until it is cleared, then, once the reset is asked for,
/// enabled and C_PORT_RESET raised. A hub may raise the connection
/// change again across the reset; `after_reset` is what it says then.
fn plugged(
    super_speed: bool,
    status: u16,
    reset: u16,
    after_reset: u16,
) -> impl FnMut(Req) -> Reply {
    plugged_at(1, super_speed, status, reset, after_reset)
}

/// [`plugged`], on port `at`.
fn plugged_at(
    at: u16,
    super_speed: bool,
    status: u16,
    reset: u16,
    after_reset: u16,
) -> impl FnMut(Req) -> Reply {
    let mut changed = true;
    let mut reset_asked = false;
    move |r| match r {
        (GET_PORT_STATUS, REQ_GET_STATUS, 0, p) if p == at => {
            if reset_asked {
                port(status | 1 << 1, after_reset)
            } else {
                port(status, if changed { HUB_CHANGE_CONNECTION } else { 0 })
            }
        }
        (PORT_REQUEST, REQ_CLEAR_FEATURE, HUB_C_PORT_CONNECTION, p) if p == at => {
            changed = false;
            Reply::Data(Vec::new())
        }
        (PORT_REQUEST, REQ_SET_FEATURE, f, p) if f == reset && p == at => {
            reset_asked = true;
            Reply::Data(Vec::new())
        }
        (PORT_REQUEST, REQ_SET_FEATURE, f, _) => {
            panic!("a reset of feature {f}, superspeed {super_speed}")
        }
        _ => Reply::Data(Vec::new()),
    }
}

/// The requests of `reqs` that are not GET_STATUS: what the driver did to
/// the port, in order.
fn acts(reqs: &[Req]) -> Vec<Req> {
    reqs.iter()
        .copied()
        .filter(|r| r.1 != REQ_GET_STATUS)
        .collect()
}

#[test]
fn a_device_plugged_into_a_hub_port_is_debounced_reset_and_enumerated() {
    let mut f = fake(256 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    let status = POWERED | HUB_STATUS_CONNECTED;
    let p = play(
        &f,
        3,
        plugged(
            false,
            status,
            HUB_PORT_RESET,
            HUB_CHANGE_RESET | HUB_CHANGE_CONNECTION,
        ),
        // No slot for it: the enumeration stops at its first command.
        no_slot,
    );
    let start = std::time::Instant::now();
    let out = f.x.hub_port_look(h, 1);
    let took = start.elapsed();
    let (reqs, cmds) = p.end(&mut f);
    assert!(
        matches!(out, Err(PortError::Port(_))),
        "the port's own failure, not the hub's"
    );
    assert!(
        took >= DEBOUNCE_STABLE,
        "reset only once its connection held for {DEBOUNCE_STABLE:?}, not after {took:?}"
    );
    assert_eq!(
        acts(&reqs),
        [
            (PORT_REQUEST, REQ_CLEAR_FEATURE, HUB_C_PORT_CONNECTION, 1),
            (PORT_REQUEST, REQ_SET_FEATURE, HUB_PORT_RESET, 1),
            // Only the reset's change: a connection change raised across
            // the reset is the hub's to keep for the next look.
            (PORT_REQUEST, REQ_CLEAR_FEATURE, 20, 1),
        ]
    );
    assert_eq!(cmds, [TRB_ENABLE_SLOT]);
    assert_eq!(
        f.x.hubs[h].as_ref().unwrap().tries[1],
        1,
        "a try that did not drive it counts"
    );
}

#[test]
fn a_superspeed_hub_port_with_its_link_inactive_gets_the_warm_reset() {
    let mut f = fake(256 * 1024);
    f.device(3);
    let d = f.x.device(3).unwrap();
    f.x.devices[d].speed = 4;
    let h = f.hub(3, 4);
    f.x.hubs[h].as_mut().unwrap().super_speed = true;
    // Connected, PORT_POWER at bit 9 on a SuperSpeed hub, link 6: SS.Inactive.
    let status = HUB_STATUS_CONNECTED | 1 << 9 | 6 << 5;
    let p = play(
        &f,
        3,
        plugged(true, status, warm::HUB_PORT_BH_RESET, 1 << 5),
        no_slot,
    );
    let out = f.x.hub_port_look(h, 1);
    let (reqs, _) = p.end(&mut f);
    assert!(matches!(out, Err(PortError::Port(_))));
    assert_eq!(
        acts(&reqs),
        [
            (PORT_REQUEST, REQ_CLEAR_FEATURE, HUB_C_PORT_CONNECTION, 1),
            (PORT_REQUEST, REQ_SET_FEATURE, warm::HUB_PORT_BH_RESET, 1),
            // C_BH_PORT_RESET ends it and is cleared by its own feature.
            (PORT_REQUEST, REQ_CLEAR_FEATURE, 29, 1),
        ]
    );
}

#[test]
fn a_hub_that_stalls_a_port_status_is_the_hubs_failure() {
    let (mut f, h) = hub_with_child();
    let p = play(&f, 3, |_| Reply::Stall, done);
    let out = f.x.hub_port_look(h, 2);
    let (_, cmds) = p.end(&mut f);
    assert!(matches!(out, Err(PortError::Hub(_))));
    // Its endpoint 0 is brought back; the device on the port is not
    // forgotten for what the hub failed to say.
    assert_eq!(cmds, [TRB_RESET_EP, TRB_SET_TR_DEQUEUE]);
    assert!(f.x.device(5).is_some());
}

#[test]
fn a_hub_clears_the_power_and_over_current_changes_it_reports_of_itself() {
    let mut f = fake(256 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    let p = play(
        &f,
        3,
        |r| match r {
            // wHubStatus 0, wHubChange: local power and over-current.
            (0xa0, REQ_GET_STATUS, 0, 0) => Reply::Data(vec![0, 0, 3, 0]),
            _ => Reply::Data(Vec::new()),
        },
        done,
    );
    let out = f.x.hub_own_look(h);
    let (reqs, _) = p.end(&mut f);
    assert_eq!(out, Ok(()));
    assert_eq!(
        reqs,
        [
            (0xa0, REQ_GET_STATUS, 0, 0),
            // C_HUB_LOCAL_POWER and C_HUB_OVER_CURRENT, to the hub itself
            // (class request to the device, not to a port).
            (0x20, REQ_CLEAR_FEATURE, 0, 0),
            (0x20, REQ_CLEAR_FEATURE, 1, 0),
        ]
    );
}

/// A hub's configuration: one hub interface, its status change endpoint
/// 1 IN (QEMU's `usb-hub`).
const HUB_CONFIG: [u8; 25] = [
    9, 2, 25, 0, 1, 1, 0, 0xe0, 0, // configuration 1
    9, 4, 0, 0, 1, 9, 0, 0, 0, // interface 0: hub
    7, 5, 0x81, 3, 1, 0, 255, // interrupt IN 1, 1 byte
];

/// A USB 2 hub's descriptor with `ports` ports and bPwrOn2PwrGood 50
/// (100 ms).
fn hub_descriptor(ports: u8) -> Reply {
    Reply::Data(vec![9, 0x29, ports, 0, 0, 50, 0, 0, 0xff])
}

fn started(ports: u8) -> (Fake, Result<Vec<usize>, String>, Vec<Req>, Vec<u32>) {
    let mut f = fake(256 * 1024);
    f.device(3);
    let p = play(
        &f,
        3,
        move |r| match r {
            (0xa0, REQ_GET_DESCRIPTOR, 0x2900, 0) => hub_descriptor(ports),
            _ => Reply::Data(Vec::new()),
        },
        done,
    );
    let d = f.x.device(3).unwrap();
    let out = f.x.hub_start(d, &HUB_CONFIG, "hub");
    let (reqs, cmds) = p.end(&mut f);
    (f, out, reqs, cmds)
}

#[test]
fn a_hub_is_configured_its_ports_powered_and_left_to_be_walked() {
    let (mut f, out, reqs, cmds) = started(4);
    assert_eq!(out, Ok(Vec::new()), "nothing is enumerated under the lock");
    let mut want = vec![
        (0, REQ_SET_CONFIGURATION, 1, 0),
        (0xa0, REQ_GET_DESCRIPTOR, 0x2900, 0),
    ];
    want.extend((1..=4).map(|p| (PORT_REQUEST, REQ_SET_FEATURE, HUB_PORT_POWER, p)));
    assert_eq!(reqs, want);
    assert_eq!(cmds, [TRB_CONFIGURE_EP]);
    let h = f.x.hubs.len() - 1;
    assert_eq!(f.x.hub_ports(h), 4);
    // Its status change endpoint, IN 1, is DCI 3.
    assert_eq!(f.x.hubs[h].as_ref().unwrap().ep.dci, 3);
    // bPwrOn2PwrGood is in units of 2 ms: 100 ms, and 20 ms on top.
    assert_eq!(f.x.take_fresh_hubs(), [(h, Duration::from_millis(120))]);
    // The slot context says it is a hub (bit 26) with its 4 ports.
    let d = f.x.device(3).unwrap();
    let slot_ctx = f.x.input(d, 1);
    // SAFETY: words 0 and 1 of the slot context of the input context.
    let (w0, w1) = unsafe { (slot_ctx.read(), slot_ctx.add(1).read()) };
    assert_ne!(w0 & 1 << 26, 0, "a hub");
    assert_eq!(
        w0 >> 27,
        3,
        "its last context is the status change endpoint"
    );
    assert_eq!(w1 >> 24, 4);
}

#[test]
fn a_hub_with_more_ports_than_a_route_reaches_powers_only_those_it_drives() {
    let (f, out, reqs, _) = started(20);
    assert!(out.is_ok());
    let powered: Vec<u16> = reqs
        .iter()
        .filter(|r| r.1 == REQ_SET_FEATURE && r.2 == HUB_PORT_POWER)
        .map(|r| r.3)
        .collect();
    assert_eq!(powered, (1..=ROUTE_PORTS as u16).collect::<Vec<_>>());
    assert_eq!(f.x.hub_ports(f.x.hubs.len() - 1), ROUTE_PORTS);
}

#[test]
fn a_port_status_cut_short_is_the_hubs_failure() {
    let (mut f, h) = hub_with_child();
    let p = play(&f, 3, |_| Reply::Data(vec![1, 1]), done);
    let out = f.x.hub_port_look(h, 2);
    p.end(&mut f);
    assert!(matches!(out, Err(PortError::Hub(_))));
    assert!(f.x.device(5).is_some());
}

#[test]
fn a_device_replugged_between_two_looks_is_forgotten_and_the_new_one_enumerated() {
    let (mut f, h) = hub_with_child();
    // Port 2 still says a device, but its connection changed: what is
    // there now is another plug, maybe another device.
    let p = play(
        &f,
        3,
        plugged_at(
            2,
            false,
            POWERED | HUB_STATUS_CONNECTED,
            HUB_PORT_RESET,
            HUB_CHANGE_RESET,
        ),
        no_slot,
    );
    let out = f.x.hub_port_look(h, 2);
    let (_, cmds) = p.end(&mut f);
    assert!(matches!(out, Err(PortError::Port(_))));
    assert_eq!(cmds, [TRB_DISABLE_SLOT, TRB_ENABLE_SLOT]);
    assert_eq!(f.x.device(5), None);
}

#[test]
fn a_device_gone_while_its_connection_is_debounced_is_not_reset() {
    let mut f = fake(256 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    let mut looks = 0;
    let p = play(
        &f,
        3,
        move |r| match r {
            (GET_PORT_STATUS, REQ_GET_STATUS, 0, 1) => {
                looks += 1;
                // Connected at the first look, gone from the second.
                if looks == 1 {
                    port(POWERED | HUB_STATUS_CONNECTED, HUB_CHANGE_CONNECTION)
                } else {
                    port(POWERED, 0)
                }
            }
            (PORT_REQUEST, REQ_SET_FEATURE, f, _) => panic!("feature {f} set"),
            _ => Reply::Data(Vec::new()),
        },
        done,
    );
    let out = f.x.hub_port_look(h, 1);
    let (reqs, cmds) = p.end(&mut f);
    let Ok(out) = out else {
        panic!("nothing failed")
    };
    assert!(out.added.is_empty());
    assert!(cmds.is_empty());
    assert!(
        acts(&reqs).iter().all(|r| r.1 != REQ_SET_FEATURE),
        "{reqs:?}"
    );
}

#[test]
fn a_hub_that_never_ends_the_reset_of_a_port_fails_that_port() {
    let mut f = fake(256 * 1024);
    f.device(3);
    let h = f.hub(3, 4);
    // Once the reset is asked for, the port never says C_PORT_RESET.
    let p = play(
        &f,
        3,
        plugged(false, POWERED | HUB_STATUS_CONNECTED, HUB_PORT_RESET, 0),
        done,
    );
    let start = std::time::Instant::now();
    let out = f.x.hub_port_look(h, 1);
    let took = start.elapsed();
    let (_, cmds) = p.end(&mut f);
    match out {
        Err(PortError::Port(why)) => assert!(why.contains("never reset"), "{why}"),
        _ => panic!("the port's failure"),
    }
    assert!(took >= Duration::from_nanos(DEADLINE_NS), "{took:?}");
    assert!(cmds.is_empty(), "nothing enumerated");
}

/// The slot context words 0-2 that Address Device was given for a device
/// plugged into port 3 of a hub of speed `hub_speed`, the device
/// reporting `status`.
fn addressed(hub_speed: u32, status: u16) -> [u32; 3] {
    let mut f = fake(256 * 1024);
    f.device(3);
    let d = f.x.device(3).unwrap();
    f.x.devices[d].speed = hub_speed;
    let h = f.hub(3, 4);
    let seen = Arc::new(std::sync::Mutex::new(None));
    let got = seen.clone();
    let ctx = f.x.ctx;
    let p = play(
        &f,
        3,
        plugged_at(3, false, status, HUB_PORT_RESET, HUB_CHANGE_RESET),
        move |t| match trb_type(t) {
            TRB_ENABLE_SLOT => (CC_SUCCESS, 7),
            TRB_ADDRESS_DEVICE => {
                let ictx = t[0] as usize | (t[1] as usize) << 32;
                // SAFETY: the input context the command names, in the
                // test's memory: its slot context is the second one.
                let w = unsafe {
                    let s = (ictx + ctx) as *const u32;
                    [
                        s.read_volatile(),
                        s.add(1).read_volatile(),
                        s.add(2).read_volatile(),
                    ]
                };
                *got.lock().unwrap() = Some(w);
                // Refused, which ends the enumeration there.
                (4, 7)
            }
            _ => done(t),
        },
    );
    let out = f.x.hub_port_look(h, 3);
    p.end(&mut f);
    assert!(matches!(out, Err(PortError::Port(_))));
    let w = seen.lock().unwrap().take().expect("an address device");
    w
}

#[test]
fn a_full_speed_device_behind_a_high_speed_hub_is_addressed_through_its_translator() {
    let [w0, w1, w2] = addressed(SPEED_HIGH, POWERED | HUB_STATUS_CONNECTED);
    assert_eq!(w0 & 0xf_ffff, 3, "route: port 3 of a hub on a root port");
    assert_eq!(w0 >> 20 & 0xf, SPEED_FULL);
    assert_eq!(w1 >> 16 & 0xff, 1, "the root port the hub is on");
    // The TT: the hub's slot, and the port of the hub the device is on.
    assert_eq!(w2 & 0xffff, 3 | 3 << 8);
}

#[test]
fn a_high_speed_device_behind_a_high_speed_hub_needs_no_translator() {
    let [w0, _, w2] = addressed(
        SPEED_HIGH,
        POWERED | HUB_STATUS_CONNECTED | HUB_STATUS_HIGH_SPEED,
    );
    assert_eq!(w0 >> 20 & 0xf, SPEED_HIGH);
    assert_eq!(w2 & 0xffff, 0);
}

#[test]
fn a_device_behind_a_full_speed_hub_keeps_the_hubs_translator() {
    // The hub itself is behind no translator here (tt 0): a full-speed
    // hub has none to offer, so its devices get what it has.
    let [w0, _, w2] = addressed(
        SPEED_FULL,
        POWERED | HUB_STATUS_CONNECTED | HUB_STATUS_LOW_SPEED,
    );
    assert_eq!(w0 >> 20 & 0xf, SPEED_LOW);
    assert_eq!(w2 & 0xffff, 0);
}

/// A hub of speed `speed` at tier `tier` started, its hub descriptor
/// `descriptor`: what it was asked, the Configure Endpoint TRB, and the
/// driver.
fn start_one(
    speed: u32,
    tier: u32,
    descriptor: Vec<u8>,
) -> (Fake, Result<Vec<usize>, String>, Vec<Req>, Option<Trb>) {
    let mut f = fake(256 * 1024);
    f.device(3);
    let d = f.x.device(3).unwrap();
    f.x.devices[d].speed = speed;
    f.x.devices[d].tier = tier;
    let kind = if speed > SPEED_HIGH { 0x2a00 } else { 0x2900 };
    let seen = Arc::new(std::sync::Mutex::new(None));
    let got = seen.clone();
    let p = play(
        &f,
        3,
        move |r| match r {
            (0xa0, REQ_GET_DESCRIPTOR, k, 0) if k == kind => Reply::Data(descriptor.clone()),
            _ => Reply::Data(Vec::new()),
        },
        move |t| {
            if trb_type(t) == TRB_CONFIGURE_EP {
                *got.lock().unwrap() = Some(*t);
            }
            done(t)
        },
    );
    let out = f.x.hub_start(d, &HUB_CONFIG, "hub");
    let (reqs, _) = p.end(&mut f);
    let configure = seen.lock().unwrap().take();
    (f, out, reqs, configure)
}

/// Word `w` of context `i` of the input context of the device in slot 3.
fn input_word(f: &Fake, i: usize, w: usize) -> u32 {
    let d = f.x.device(3).unwrap();
    // SAFETY: a word of a context of the input context, which has 33.
    unsafe { f.x.input(d, i).add(w).read() }
}

#[test]
fn a_high_speed_hub_gets_its_status_change_endpoint_and_its_think_time() {
    // wHubCharacteristics bits 6:5 = 2: its translator thinks 24 FS bit
    // times.
    let (f, out, _, configure) =
        start_one(SPEED_HIGH, 0, vec![9, 0x29, 4, 2 << 5, 0, 50, 0, 0, 0xff]);
    assert!(out.is_ok(), "{out:?}");
    let t = configure.expect("a configure endpoint");
    let ictx = f.x.devices[f.x.device(3).unwrap()].input_ctx.1;
    assert_eq!(t[0] as u64 | (t[1] as u64) << 32, ictx);
    assert_eq!(t[3] >> 24, 3, "for the hub's slot");
    // Add the slot context and DCI 3, the status change endpoint.
    assert_eq!(input_word(&f, 0, 1), 1 | 1 << 3);
    assert_eq!(input_word(&f, 1, 0) >> 20 & 0xf, SPEED_HIGH);
    assert_eq!(input_word(&f, 1, 1) >> 16 & 0xff, 1, "its root port");
    assert_eq!(
        input_word(&f, 1, 2),
        2 << 16,
        "TT think time, no TT of its own"
    );
    // The endpoint context, as every interrupt IN endpoint gets it.
    let words = interrupt_in_context(SPEED_HIGH, 255, 1, Burst::default());
    assert_eq!(input_word(&f, 4, 0), words[0]);
    assert_eq!(input_word(&f, 4, 1), words[1]);
    assert_eq!(input_word(&f, 4, 4), words[2]);
    let deq = input_word(&f, 4, 2) as u64 | (input_word(&f, 4, 3) as u64) << 32;
    assert_eq!(
        deq,
        f.x.hubs[0].as_ref().unwrap().ep.ring.daddr | 1,
        "its ring, cycle 1"
    );
}

#[test]
fn a_superspeed_hub_is_told_its_depth_and_has_no_think_time() {
    let (f, out, reqs, _) = start_one(4, 2, vec![12, 0x2a, 4, 2 << 5, 0, 50, 0, 0, 0, 0, 0, 0]);
    assert!(out.is_ok(), "{out:?}");
    assert_eq!(
        reqs[..3],
        [
            (0, REQ_SET_CONFIGURATION, 1, 0),
            (0xa0, REQ_GET_DESCRIPTOR, 0x2a00, 0),
            (0x20, REQ_SET_HUB_DEPTH, 2, 0),
        ]
    );
    assert!(f.x.hubs[0].as_ref().unwrap().super_speed);
    assert_eq!(input_word(&f, 1, 2) >> 16 & 3, 0);
}

#[test]
fn a_hub_descriptor_cut_short_is_refused_before_anything_is_configured() {
    let (f, out, reqs, configure) = start_one(SPEED_FULL, 0, vec![9, 0x29, 4, 0, 0, 50]);
    assert!(out.is_err());
    assert!(configure.is_none());
    assert!(
        reqs.iter().all(|r| r.1 != REQ_SET_FEATURE),
        "no port powered"
    );
    assert!(f.x.hubs.is_empty());
}

#[test]
fn a_hub_descriptor_of_the_seven_bytes_every_hub_has_is_enough() {
    // bLength, bDescriptorType, bNbrPorts, wHubCharacteristics,
    // bPwrOn2PwrGood, bHubContrCurrent: what is left is per port.
    let (f, out, _, configure) = start_one(SPEED_FULL, 0, vec![7, 0x29, 2, 0, 0, 50, 0]);
    assert!(out.is_ok(), "{out:?}");
    assert!(configure.is_some());
    assert_eq!(f.x.hub_ports(0), 2);
}
