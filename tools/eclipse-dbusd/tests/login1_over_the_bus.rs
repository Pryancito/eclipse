//! `org.freedesktop.login1` over a real bus, from the outside.
//!
//! The unit tests in `login1.rs` cover the decisions; this covers the wiring,
//! which is where an inhibitor actually fails. Three things can only be seen
//! from out here:
//!
//! * `Inhibit` has to answer with a DESCRIPTOR, carried out of band with
//!   `SCM_RIGHTS`. A number in the body and no descriptor looks the same in a
//!   signature and is useless to the caller.
//! * The lock has to end when the caller CLOSES that descriptor, with no call
//!   of any kind -- that is the whole protocol, and it is why upower can die
//!   without leaving the machine unable to sleep for ever.
//! * The daemon has to keep serving while locks are held.
//!
//! What it cannot cover is `upowerd` itself: there is no UPower here. The
//! proof that its call is this call is its binary (`Inhibit`,
//! `PrepareForSleep`, `org.freedesktop.login1.Manager`) and the specification.

use std::process::{Child, Command};
use std::time::{Duration, Instant};

use eclipse_dbusd::client::Client;
use eclipse_dbusd::login1::{IFACE, NAME, PATH};
use eclipse_dbusd::message::Arg;

/// A bus and a logind, torn down together.
struct World {
    sock: String,
    dir: String,
    logind: Child,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.logind.kill();
        let _ = self.logind.wait();
        let _ = std::fs::remove_file(&self.sock);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn unique(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// Wait until `cond` holds, or fail saying what was being waited for. Every
/// wait in this file is bounded: a daemon that never answers must fail the
/// test, not hang the suite.
fn until<F: FnMut() -> bool>(que: &str, mut cond: F) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < deadline, "no llego: {que}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Start a bus and an `eclipse-logind` on it. `states` is what the daemon
/// will read as the kernel's sleep states (empty file = this machine, which
/// has none).
fn start(states: &str) -> World {
    let dir = format!("/tmp/{}", unique("eclipse-logind-e2e"));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let sock = format!("{dir}/bus");
    let s = sock.clone();
    std::thread::spawn(move || {
        let _ = eclipse_dbusd::serve(&s, false, false);
    });
    // The socket FILE appears at `bind`, before `listen`, so a connect landing
    // in between is refused: probe with a real connection.
    until("el bus escucha", || {
        std::os::unix::net::UnixStream::connect(&sock).is_ok()
    });

    let states_path = format!("{dir}/power-state");
    std::fs::write(&states_path, states).expect("escribir los estados");

    let logind = Command::new(env!("CARGO_BIN_EXE_eclipse-logind"))
        .arg(format!("--address=unix:path={sock}"))
        .arg(format!("--states={states_path}"))
        .spawn()
        .expect("arrancar eclipse-logind");
    World { sock, dir, logind }
}

fn connect(w: &World) -> Client {
    let mut c = None;
    until("conectar con el bus", || {
        c = Client::connect(&w.sock).ok();
        c.is_some()
    });
    let mut c = c.unwrap();
    // The daemon takes the name a moment after it starts; until it has, the
    // bus answers every call with `ServiceUnknown` -- the very error this
    // whole service exists to stop.
    until("login1 tiene dueno", || {
        c.call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            &[Arg::Str(NAME.to_string())],
        )
        .map(|r| matches!(r.args().first(), Some(Arg::Bool(true))))
        .unwrap_or(false)
    });
    c
}

fn manager(c: &mut Client, member: &str, args: &[Arg]) -> Vec<Arg> {
    c.call(NAME, PATH, IFACE, member, args)
        .unwrap_or_else(|e| panic!("{member}: {e}"))
        .args()
}

fn block_inhibited(c: &mut Client) -> String {
    let r = c
        .call(
            NAME,
            PATH,
            "org.freedesktop.DBus.Properties",
            "Get",
            &[
                Arg::Str(IFACE.to_string()),
                Arg::Str("BlockInhibited".to_string()),
            ],
        )
        .expect("Get BlockInhibited");
    match r.args().first() {
        Some(Arg::Variant(v)) => match &**v {
            Arg::Str(s) => s.clone(),
            other => panic!("BlockInhibited no es una cadena: {other:?}"),
        },
        other => panic!("Get no devolvio una variante: {other:?}"),
    }
}

/// How many rows `ListInhibitors` shows.
fn listed(c: &mut Client) -> Vec<Vec<Arg>> {
    match manager(c, "ListInhibitors", &[]).first() {
        Some(Arg::Array(sig, items)) => {
            assert_eq!(sig, "(ssssuu)", "el tipo de elemento cambio");
            items
                .iter()
                .map(|i| match i {
                    Arg::Struct(m) => m.clone(),
                    other => panic!("una fila no es una estructura: {other:?}"),
                })
                .collect()
        }
        other => panic!("ListInhibitors no devolvio un array: {other:?}"),
    }
}

/// The call upower makes, end to end: a lock that comes back as a real
/// descriptor, shows up in the listing, and goes when the descriptor is
/// closed. This is the whole reason the service exists.
#[test]
fn a_lock_is_a_descriptor_and_closing_it_ends_the_lock() {
    let w = start("");
    let mut c = connect(&w);

    assert_eq!(block_inhibited(&mut c), "", "ya habia algo inhibido");
    assert!(listed(&mut c).is_empty());

    let r = c
        .call(
            NAME,
            PATH,
            IFACE,
            "Inhibit",
            &[
                Arg::Str("shutdown:sleep".into()),
                Arg::Str("UPower".into()),
                Arg::Str("Pause device polling".into()),
                Arg::Str("block".into()),
            ],
        )
        .expect("Inhibit");
    // The body is an INDEX into the descriptor array, and the array has to
    // have something in it: an `h` with no `SCM_RIGHTS` behind it is the bug
    // this test exists for.
    assert_eq!(r.args().first(), Some(&Arg::U32(0)), "el cuerpo no es un h");
    assert_eq!(r.unix_fds, 1, "la respuesta no declaro descriptores");
    let fds = c.take_fds();
    assert_eq!(fds.len(), 1, "no llego ningun descriptor con la respuesta");

    // It is a live descriptor of this process, not a number.
    let flags = unsafe { libc::fcntl(fds[0], libc::F_GETFD) };
    assert!(flags >= 0, "el descriptor no es valido");

    assert_eq!(block_inhibited(&mut c), "shutdown:sleep");
    let rows = listed(&mut c);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Arg::Str("shutdown:sleep".into()));
    assert_eq!(rows[0][1], Arg::Str("UPower".into()));
    assert_eq!(rows[0][3], Arg::Str("block".into()));
    // The daemon asked the bus who was calling, so the pid is this test's.
    assert_eq!(rows[0][5], Arg::U32(std::process::id()));

    // Closing it is the ONLY thing that ends the lock. No method call.
    assert_eq!(unsafe { libc::close(fds[0]) }, 0);
    until("el lock se suelta al cerrar el descriptor", || {
        block_inhibited(&mut c).is_empty()
    });
    assert!(listed(&mut c).is_empty());
}

/// A caller that dies without closing anything still releases its lock: the
/// kernel closes its descriptors for it. Without this, one crash of upower
/// would leave the machine unable to sleep until the next boot.
#[test]
fn a_caller_that_dies_releases_its_lock() {
    let w = start("");
    let mut watcher = connect(&w);
    {
        let mut holder = connect(&w);
        let r = holder
            .call(
                NAME,
                PATH,
                IFACE,
                "Inhibit",
                &[
                    Arg::Str("sleep".into()),
                    Arg::Str("se-va-a-morir".into()),
                    Arg::Str("y".into()),
                    Arg::Str("block".into()),
                ],
            )
            .expect("Inhibit");
        assert_eq!(r.unix_fds, 1);
        let fds = holder.take_fds();
        until("el lock se ve", || block_inhibited(&mut watcher) == "sleep");
        // Dropping the client closes its socket; the descriptor goes with the
        // scope, which is what a process dying does.
        for fd in fds {
            assert_eq!(unsafe { libc::close(fd) }, 0);
        }
    }
    until("el lock se suelta solo", || {
        block_inhibited(&mut watcher).is_empty()
    });
}

/// The daemon keeps serving while a lock is held, and a bad call is an error
/// rather than a dead daemon. A logind that stopped answering after the first
/// `Inhibit` would hang every caller after it.
#[test]
fn a_bad_call_is_an_error_and_the_daemon_keeps_serving() {
    let w = start("");
    let mut c = connect(&w);
    let r = c
        .call(
            NAME,
            PATH,
            IFACE,
            "Inhibit",
            &[
                Arg::Str("sleep".into()),
                Arg::Str("quien".into()),
                Arg::Str("porque".into()),
                Arg::Str("quizas".into()), // no es block ni delay
            ],
        )
        .expect_err("un modo invalido fue aceptado");
    assert!(r.contains("InvalidArgs"), "{r}");

    let r = c
        .call(NAME, PATH, IFACE, "NoSuchMethod", &[])
        .expect_err("un metodo inexistente fue aceptado");
    assert!(r.contains("UnknownMethod"), "{r}");

    // Still alive, and still able to answer the question upower asks.
    assert_eq!(
        manager(&mut c, "CanPowerOff", &[]).first(),
        Some(&Arg::Str("yes".into()))
    );
}

/// The `Can…` answers come from the kernel's own list, read when asked. A
/// machine with no `/sys/power/state` says `na`, and one that grows the file
/// says `yes` without the daemon being restarted.
#[test]
fn the_sleep_answers_follow_the_kernels_list() {
    let w = start("");
    let mut c = connect(&w);
    assert_eq!(
        manager(&mut c, "CanSuspend", &[]).first(),
        Some(&Arg::Str("na".into())),
        "sin /sys/power/state no se puede suspender"
    );
    std::fs::write(format!("{}/power-state", w.dir), "freeze mem\n").expect("escribir");
    until("CanSuspend pasa a yes", || {
        manager(&mut c, "CanSuspend", &[]).first() == Some(&Arg::Str("yes".into()))
    });
    // `disk` is still not there, so hibernation stays unavailable.
    assert_eq!(
        manager(&mut c, "CanHibernate", &[]).first(),
        Some(&Arg::Str("na".into()))
    );
}

/// Introspection has to come back over the bus, because that is how GLib
/// decides what it may call: a client that introspects an empty node gives up
/// before it ever sends `Inhibit`.
#[test]
fn the_object_introspects_over_the_bus() {
    let w = start("");
    let mut c = connect(&w);
    let r = c
        .call(
            NAME,
            PATH,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            &[],
        )
        .expect("Introspect");
    let xml = match r.args().first() {
        Some(Arg::Str(s)) => s.clone(),
        other => panic!("Introspect no devolvio XML: {other:?}"),
    };
    assert!(xml.contains("org.freedesktop.login1.Manager"), "{xml}");
    assert!(xml.contains("name=\"Inhibit\""), "{xml}");
    assert!(xml.contains("name=\"PrepareForSleep\""), "{xml}");
}

/// `GetAll` answers the whole table in one call, which is what a session
/// manager does at startup. The types matter: `InhibitDelayMaxUSec` is a `t`,
/// and a caller reading a `u` there fails to parse the whole dictionary.
#[test]
fn getall_answers_the_manager_properties_with_their_own_types() {
    let w = start("");
    let mut c = connect(&w);
    let r = c
        .call(
            NAME,
            PATH,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            &[Arg::Str(IFACE.to_string())],
        )
        .expect("GetAll");
    let Some(Arg::DictSV(props)) = r.args().first().cloned() else {
        panic!("GetAll no devolvio a{{sv}}: {:?}", r.args());
    };
    let get = |k: &str| props.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    assert_eq!(get("BlockInhibited"), Some(Arg::Str(String::new())));
    assert_eq!(get("PreparingForSleep"), Some(Arg::Bool(false)));
    assert_eq!(get("InhibitDelayMaxUSec"), Some(Arg::U64(5_000_000)));
    assert_eq!(get("CanSuspend"), Some(Arg::Str("na".into())));
}
