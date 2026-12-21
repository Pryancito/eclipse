//! `eclipse-logind` — Eclipse OS's `org.freedesktop.login1` service.
//!
//! It owns `org.freedesktop.login1` on the SYSTEM bus and answers the part of
//! logind that this desktop's programs actually call: inhibitor locks, the
//! `Can…` questions, and the properties a session manager reads before it
//! offers a power button.
//!
//! Without it the bus answers every caller
//!
//! ```text
//! The name org.freedesktop.login1 was not provided by any .service files
//! ```
//!
//! which is what `upowerd` printed the moment Firefox woke UPower up.
//!
//! The decisions are in `eclipse_dbusd::login1`, which is pure and tested.
//! What is here is the socket, the pipes and the bookkeeping.
//!
//! ```text
//! eclipse-logind [--address=unix:path=/run/dbus/system_bus_socket]
//!                [--states=/sys/power/state]
//! ```

use std::os::unix::io::RawFd;
use std::time::Duration;

use eclipse_dbusd::client::Client;
use eclipse_dbusd::login1::{self, Call, Failure, Inhibitor, Session, SessionAction, SessionType};
use eclipse_dbusd::message::{Arg, Message, MSG_METHOD_CALL};

/// How long one turn of the loop waits on the socket before looking at the
/// inhibitor pipes. A lock whose holder died is forgotten within this.
const SLICE: Duration = Duration::from_millis(250);

fn log(msg: &str) {
    println!("[eclipse-logind] {msg}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
}

/// One lock and the end of the pipe that says when it is over.
struct Held {
    lock: Inhibitor,
    /// The READ end. The caller holds the write end; when it closes it (or
    /// dies, which closes it too) this reports a hang-up and the lock goes.
    fd: RawFd,
}

fn main() {
    let mut address: Option<String> = None;
    let mut states_path = login1::SLEEP_STATES.to_string();
    for a in std::env::args().skip(1) {
        if let Some(v) = a.strip_prefix("--address=") {
            address = Some(v.to_string());
        } else if let Some(v) = a.strip_prefix("--states=") {
            states_path = v.to_string();
        } else {
            match a.as_str() {
                "--version" => {
                    println!("eclipse-logind {}", env!("CARGO_PKG_VERSION"));
                    return;
                }
                "--help" | "-h" => {
                    println!(
                        "usage: eclipse-logind [--address=unix:path=...] [--states=PATH]\n\
                         \n\
                         \x20 serves org.freedesktop.login1 on the system bus: inhibitor\n\
                         \x20 locks, the Can... questions and the manager properties."
                    );
                    return;
                }
                other => {
                    eprintln!("eclipse-logind: unknown option {other}");
                    std::process::exit(2);
                }
            }
        }
    }

    // A client whose peer disappears mid-write must not take the daemon with
    // it; every write path here reports the error instead.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    // `true`: this is the SYSTEM bus, so `DBUS_SESSION_BUS_ADDRESS` is
    // ignored. Inside a desktop session that variable names the session
    // socket, and following it would put login1 on the wrong bus, where
    // upowerd and polkitd would never find it.
    let address = eclipse_dbusd::chosen_address(address, true, None);
    let Some(path) = eclipse_dbusd::socket_path(&address) else {
        eprintln!("eclipse-logind: no unix:path= in {address}");
        std::process::exit(2);
    };
    let mut bus = match Client::connect(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("eclipse-logind: {e}");
            std::process::exit(1);
        }
    };
    match bus.request_name(login1::NAME) {
        Ok(true) => log(&format!("{} on unix:path={path}", login1::NAME)),
        Ok(false) => {
            // Somebody else (a real logind, another copy of this) owns it.
            // Parked rather than exited: init respawns a service that exits,
            // and a loop of "name taken" lines helps nobody.
            log(&format!("{} ya tiene dueno; no hago nada", login1::NAME));
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        Err(e) => {
            // Almost always one thing: the system bus denies the name
            // because no file under `system.d` allows it. `dbus-daemon`'s own
            // `system.conf` carries `<deny own="*"/>`, so the image has to
            // ship `org.freedesktop.login1.conf` -- `xtask`'s
            // `write_login1_policy` writes it.
            //
            // Parked rather than exited, and for the same reason as above:
            // init respawns a service that exits, and a policy is not going
            // to change between one respawn and the next, so exiting would
            // buy a tight loop and bury the one line that says what to fix.
            let msg = format!(
                "eclipse-logind: RequestName: {e}\n                 eclipse-logind: si es AccessDenied, al bus de sistema le falta\n                 /usr/share/dbus-1/system.d/org.freedesktop.login1.conf;\n                 reconstruye la rootfs para que se instale."
            );
            eprintln!("{msg}");
            log(&msg);
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
    }

    let mut held: Vec<Held> = Vec::new();
    let mut backlog: Vec<Message> = Vec::new();
    // The only piece of session state nothing on the machine can be asked
    // about: whoever called `SetIdleHint` last said it.
    let mut idle = false;
    loop {
        let msg = match backlog.pop() {
            Some(m) => Some(m),
            None => match bus.poll(SLICE) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("eclipse-logind: {e}");
                    std::process::exit(1);
                }
            },
        };
        // BEFORE serving, not after: a caller that closed its descriptor and
        // then asked `BlockInhibited` would otherwise be told its own lock is
        // still held, because the sweep had not run since the close.
        reap(&mut bus, &mut held);
        if let Some(msg) = msg {
            if msg.kind == MSG_METHOD_CALL {
                // The session is re-read for every call, and the idle hint
                // is the one thing that does not come from the machine, so
                // it is carried across.
                let mut session = read_session(idle);
                serve(
                    &mut bus,
                    &msg,
                    &mut held,
                    &mut backlog,
                    &states_path,
                    &mut session,
                );
                idle = session.idle;
            }
        }
    }
}

/// The kernel's sleep states, read fresh: a driver loaded after boot can add
/// one, and an answer cached at startup would be wrong for the rest of the
/// run. It is one small read per `Can…`, which nobody calls in a loop.
fn states(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Drop every lock whose holder has closed its end, and say so on the bus if
/// that changed what is inhibited.
fn reap(bus: &mut Client, held: &mut Vec<Held>) {
    let before = snapshot(held);
    held.retain(|h| {
        if gone(h.fd) {
            // SAFETY: the descriptor is this process's own, taken from the
            // pipe below, and nothing else holds it.
            unsafe { libc::close(h.fd) };
            false
        } else {
            true
        }
    });
    announce(bus, held, &before);
}

/// Has the far end of `fd` been closed? A pipe whose only writer is gone
/// reports `POLLHUP`; one the caller wrote into reports `POLLIN` and is still
/// held, so the bytes are read and thrown away rather than counted as an end.
fn gone(fd: RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid `pollfd` for the duration of the call, no wait.
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    if n <= 0 {
        return false;
    }
    if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return true;
    }
    if pfd.revents & libc::POLLIN != 0 {
        let mut buf = [0u8; 64];
        // SAFETY: a buffer this process owns, with its own length.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        // Zero bytes on a readable pipe is end of file: the writer is gone.
        return n == 0;
    }
    false
}

/// `(BlockInhibited, DelayInhibited)` as they stand.
fn snapshot(held: &[Held]) -> (String, String) {
    let locks: Vec<Inhibitor> = held.iter().map(|h| h.lock.clone()).collect();
    (
        login1::inhibited(&locks, login1::Mode::Block),
        login1::inhibited(&locks, login1::Mode::Delay),
    )
}

/// Emit `PropertiesChanged` when, and only when, one of the two inhibited
/// sets moved. A session manager caches them and watches that signal; a
/// daemon that never emitted it would have the manager believe a shutdown is
/// still blocked long after the lock went.
fn announce(bus: &mut Client, held: &[Held], before: &(String, String)) {
    let now = snapshot(held);
    if &now == before {
        return;
    }
    let mut m = Message::signal(
        login1::PATH,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
    );
    m.set_body(&[
        Arg::Str(login1::IFACE.to_string()),
        Arg::DictSV(vec![
            ("BlockInhibited".to_string(), Arg::Str(now.0.clone())),
            ("DelayInhibited".to_string(), Arg::Str(now.1.clone())),
        ]),
        Arg::StrArray(Vec::new()),
    ]);
    if let Err(e) = bus.send(m) {
        eprintln!("eclipse-logind: PropertiesChanged: {e}");
    }
}

/// Answer one method call.
fn serve(
    bus: &mut Client,
    msg: &Message,
    held: &mut Vec<Held>,
    backlog: &mut Vec<Message>,
    states_path: &str,
    session: &mut Session,
) {
    let call = login1::classify(
        msg.path.as_deref().unwrap_or(""),
        msg.interface.as_deref(),
        msg.member.as_deref(),
    );
    let locks: Vec<Inhibitor> = held.iter().map(|h| h.lock.clone()).collect();
    let st = states(states_path);
    let mut reply = Message::method_return(msg);
    match call {
        Call::Ping => {}
        Call::Introspect(object) => {
            reply.set_body(&[Arg::Str(login1::introspection(&object, session))])
        }
        Call::ListInhibitors => reply.set_body(&[login1::inhibitor_rows(&locks)]),
        Call::Can(what) => reply.set_body(&[Arg::Str(what.answer(&st).to_string())]),
        Call::ListSessions => reply.set_body(&[login1::session_rows(session)]),
        Call::ListSeats => reply.set_body(&[login1::seat_rows(session)]),
        Call::ListUsers => reply.set_body(&[login1::user_rows(session)]),
        Call::Get(which) => match login1::lookup(&which, &msg.args(), session) {
            Ok(path) => reply.set_body(&[path]),
            Err(f) => reply = Message::error(msg, &f.name, &f.text),
        },
        Call::Session(action) => match act(bus, msg, action, session) {
            Ok(()) => {}
            Err(f) => reply = Message::error(msg, &f.name, &f.text),
        },
        Call::PropertiesGet(object) => {
            let name = match msg.args().get(1) {
                Some(Arg::Str(s)) => s.clone(),
                _ => String::new(),
            };
            match login1::property(&object, &name, &locks, &st, session) {
                Some(v) => reply.set_body(&[Arg::Variant(Box::new(v))]),
                None => {
                    reply = Message::error(
                        msg,
                        "org.freedesktop.DBus.Error.UnknownProperty",
                        &format!("No such property {name}"),
                    );
                }
            }
        }
        Call::PropertiesGetAll(object) => match login1::properties(&object, &locks, &st, session) {
            Some(p) => reply.set_body(&[Arg::DictSV(p)]),
            None => {
                reply = Message::error(
                    msg,
                    "org.freedesktop.DBus.Error.UnknownObject",
                    &format!(
                        "No such object {}",
                        msg.path.as_deref().unwrap_or("(sin ruta)")
                    ),
                );
            }
        },
        Call::Action(what) => {
            // Batch 3 wires these to `eclipse-init`'s own halt path. Until
            // then the honest answer is that it is not implemented: a silent
            // success would have a session manager believe the machine is
            // going down and tear the desktop apart for nothing.
            reply = Message::error(
                msg,
                "org.freedesktop.DBus.Error.NotSupported",
                &format!("{what} is not wired up on Eclipse yet"),
            );
        }
        Call::Inhibit => {
            let before = snapshot(held);
            match take_lock(bus, msg, backlog, held.len()) {
                Ok((lock, read_fd, write_fd)) => {
                    reply.set_body(&[Arg::UnixFd(0)]);
                    if let Err(e) = bus.send_with_fds(reply, &[write_fd]) {
                        eprintln!("eclipse-logind: Inhibit reply: {e}");
                        // SAFETY: both descriptors are this process's own and
                        // nothing else holds them; the reply never left.
                        unsafe {
                            libc::close(read_fd);
                            libc::close(write_fd);
                        }
                        return;
                    }
                    // The caller has its own reference now; this copy is not
                    // ours to keep, and keeping it would mean the pipe never
                    // reports a hang-up and the lock never ends.
                    // SAFETY: our own descriptor, sent (not moved) above.
                    unsafe { libc::close(write_fd) };
                    log(&format!(
                        "lock {} de {} ({}) en modo {}",
                        lock.what_str(),
                        lock.who,
                        lock.pid,
                        lock.mode.as_str()
                    ));
                    held.push(Held { lock, fd: read_fd });
                    announce(bus, held, &before);
                }
                Err(f) => {
                    let e = Message::error(msg, &f.name, &f.text);
                    if let Err(e) = bus.send(e) {
                        eprintln!("eclipse-logind: {e}");
                    }
                }
            }
            return;
        }
        Call::NoSuchObject => {
            reply = Message::error(
                msg,
                "org.freedesktop.DBus.Error.UnknownObject",
                &format!(
                    "No such object {}",
                    msg.path.as_deref().unwrap_or("(sin ruta)")
                ),
            );
        }
        Call::NoSuchMethod => {
            reply = Message::error(
                msg,
                "org.freedesktop.DBus.Error.UnknownMethod",
                &format!(
                    "No such method {}",
                    msg.member.as_deref().unwrap_or("(sin miembro)")
                ),
            );
        }
    }
    if let Err(e) = bus.send(reply) {
        eprintln!("eclipse-logind: {e}");
    }
}

/// Do what was asked of the session, or say why not.
///
/// `Lock` and `Unlock` are the two that matter and they are PURE SIGNALS:
/// logind does not lock anything itself, it tells whoever is listening to.
/// On Eclipse that listener is whatever screen locker the session runs, and
/// the contract is exactly this signal on this object.
fn act(
    bus: &mut Client,
    msg: &Message,
    action: SessionAction,
    session: &mut Session,
) -> Result<(), Failure> {
    // Through the manager the session id is the first argument, and a call
    // naming a session that does not exist has to fail rather than act on
    // the one that does. Through the session object there is no argument and
    // the path already said which session it is.
    if let Some(Arg::Str(_)) = msg.args().first() {
        login1::lookup(&login1::Lookup::Session, &msg.args(), session)?;
    }
    match action {
        SessionAction::Lock | SessionAction::Unlock => {
            let member = if action == SessionAction::Lock {
                "Lock"
            } else {
                "Unlock"
            };
            let m = Message::signal(
                &login1::session_path(&session.id),
                login1::IFACE_SESSION,
                member,
            );
            if let Err(e) = bus.send(m) {
                eprintln!("eclipse-logind: {member}: {e}");
            }
            log(&format!("{member} de la sesion {}", session.id));
            Ok(())
        }
        // Already the session in front, so this succeeds and changes
        // nothing. An error here would have a caller believe the machine
        // refused to switch to a session it is already showing.
        SessionAction::Activate => Ok(()),
        SessionAction::SetIdleHint => {
            // Through the manager the bool is the SECOND argument (the id is
            // first); on the session object it is the only one.
            let args = msg.args();
            let idle = args.iter().find_map(|a| match a {
                Arg::Bool(b) => Some(*b),
                _ => None,
            });
            match idle {
                Some(b) => {
                    session.idle = b;
                    Ok(())
                }
                None => Err(Failure {
                    name: "org.freedesktop.DBus.Error.InvalidArgs".to_string(),
                    text: "SetIdleHint takes a boolean".to_string(),
                }),
            }
        }
        // Nothing here owns the session's processes: Eclipse has no login
        // manager and `eclipse-init` is what started everything. Killing the
        // session would mean killing the desktop, and saying so is better
        // than a success that does nothing.
        SessionAction::Terminate => Err(Failure {
            name: "org.freedesktop.DBus.Error.NotSupported".to_string(),
            text: "Eclipse has one session and nothing to hand it back to".to_string(),
        }),
    }
}

/// The session as it stands, read from the machine.
///
/// Read afresh rather than remembered, for the same reason as the sleep
/// states: the compositor's socket appears SECONDS after this daemon starts
/// (it waits for the GPU), so a session type decided at startup would say
/// `tty` for the rest of the boot and a program that asked would never open
/// a window.
fn read_session(idle: bool) -> Session {
    let vtnr = std::fs::read_to_string(login1::ACTIVE_TTY)
        .map(|l| login1::parse_active_tty(&l))
        .unwrap_or(0);
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/0".to_string());
    let wayland = std::path::Path::new(&format!("{runtime}/wayland-0")).exists();
    // The X server's socket, which is where `DISPLAY=:0` resolves to.
    let x11 = std::path::Path::new("/tmp/.X11-unix/X0").exists();
    let mut s = Session::console(SessionType::of(wayland, x11), vtnr);
    s.idle = idle;
    s
}

/// Validate an `Inhibit`, find out who is asking, and make the pipe.
///
/// Returns `(lock, read end, write end)`. The caller of THIS function owns
/// both ends until it has sent the write end away.
fn take_lock(
    bus: &mut Client,
    msg: &Message,
    backlog: &mut Vec<Message>,
    held: usize,
) -> Result<(Inhibitor, RawFd, RawFd), Failure> {
    let sender = msg.sender.clone().unwrap_or_default();
    let uid = credential(bus, backlog, "GetConnectionUnixUser", &sender);
    let pid = credential(bus, backlog, "GetConnectionUnixProcessID", &sender);
    let lock = login1::plan_inhibit(&msg.args(), uid, pid, held)?;

    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: a two-element array this function owns, which is what `pipe2`
    // writes into. `O_CLOEXEC` so a lock cannot outlive this daemon through
    // a child it never meant to have.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(Failure {
            name: "org.freedesktop.DBus.Error.NoMemory".to_string(),
            text: format!("pipe: {}", std::io::Error::last_os_error()),
        });
    }
    Ok((lock, fds[0], fds[1]))
}

/// Ask the bus for one credential of `sender`. A bus that will not say
/// answers 0, which is what a row of `ListInhibitors` then shows: the lock is
/// still real and still held, and refusing it over a missing uid would break
/// a caller for a cosmetic field.
///
/// Messages that arrive while the answer is awaited are kept in `backlog` and
/// served afterwards. Dropping them is what a plain `call` here would do, and
/// a method call dropped on the floor is a caller hung for its whole timeout.
fn credential(bus: &mut Client, backlog: &mut Vec<Message>, member: &str, sender: &str) -> u32 {
    if sender.is_empty() {
        return 0;
    }
    let mut m = Message::method_call(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        member,
    );
    m.set_body(&[Arg::Str(sender.to_string())]);
    let Ok(serial) = bus.send(m) else {
        return 0;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        match bus.poll(SLICE) {
            Ok(Some(r)) if r.reply_serial == Some(serial) => {
                return match r.args().first() {
                    Some(Arg::U32(v)) => *v,
                    _ => 0,
                };
            }
            // Pushed to the front of the queue is wrong: the backlog is
            // drained with `pop`, so what arrived first has to go in last.
            Ok(Some(other)) => backlog.insert(0, other),
            Ok(None) => {}
            Err(_) => return 0,
        }
    }
    0
}
