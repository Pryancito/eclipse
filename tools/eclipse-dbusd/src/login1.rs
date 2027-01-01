//! The logic of Eclipse's `org.freedesktop.login1` service, apart from the
//! socket and the descriptors.
//!
//! What it is for
//! --------------
//! On a Linux desktop the name `org.freedesktop.login1` is systemd-logind, and
//! it is the one place a program asks "is the machine about to sleep?", "hold
//! the shutdown until I have saved", "which seat is this?". Eclipse has no
//! systemd, so nobody provided the name and every caller got
//!
//! ```text
//! GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown:
//!   The name org.freedesktop.login1 was not provided by any .service files
//! ```
//!
//! which is what `upowerd` printed on Moebius's screen on 21-dec-2026 the
//! moment Firefox woke UPower up. Of the whole interface, `upower 1.90.9` uses
//! exactly two things -- `Manager.Inhibit` and the `PrepareForSleep` signal --
//! and that is what this module is built around. `elogind` is the same idea at
//! a much larger size; this is the subset Eclipse's own desktop asks for.
//!
//! The shape of one inhibitor
//! --------------------------
//! ```text
//! -> Inhibit(s what, s who, s why, s mode)
//! <- (h fd)                        a pipe end the caller now owns
//! ... the caller holds the descriptor for as long as it wants the lock
//! ... the caller closes it (or dies); the read end reports a hang-up
//! <- the lock is gone, and BlockInhibited/DelayInhibited change
//! ```
//!
//! Everything here is pure: a function of what came in off the bus. The loop,
//! the pipes and the hang-up watching live in `src/bin/eclipse-logind.rs`.

use crate::message::Arg;

/// The well-known name. Owning it on the SYSTEM bus is the whole point: that
/// is where `upowerd` and `polkitd` live.
pub const NAME: &str = "org.freedesktop.login1";
/// The manager object, and its interface.
pub const PATH: &str = "/org/freedesktop/login1";
pub const IFACE: &str = "org.freedesktop.login1.Manager";

/// Where the kernel says which sleep states it has. Empty or missing means
/// this machine cannot sleep, which is the honest answer for Eclipse today.
pub const SLEEP_STATES: &str = "/sys/power/state";

/// Inhibitors held at once. A program that leaks locks in a loop would
/// otherwise take a descriptor per call until the daemon ran out.
pub const MAX_INHIBITORS: usize = 64;

/// The `what` values systemd defines, in the order it lists them. A `what`
/// outside this set is refused, as logind refuses it: a caller that asks to
/// inhibit something nobody honours should hear so, not get a lock that means
/// nothing.
pub const WHATS: [&str; 8] = [
    "shutdown",
    "sleep",
    "idle",
    "handle-power-key",
    "handle-suspend-key",
    "handle-hibernate-key",
    "handle-lid-switch",
    "handle-reboot-key",
];

/// `block` holds the action off for as long as the lock is held; `delay` only
/// buys the caller a moment between `PrepareForSleep(true)` and the sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Block,
    Delay,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Block => "block",
            Mode::Delay => "delay",
        }
    }
}

/// One lock, as `ListInhibitors` describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inhibitor {
    /// The `what` as it was asked for, normalised: known names, no duplicates,
    /// in [`WHATS`] order.
    pub what: Vec<String>,
    pub who: String,
    pub why: String,
    pub mode: Mode,
    pub uid: u32,
    pub pid: u32,
}

impl Inhibitor {
    /// The colon-joined `what`, which is the form that goes on the bus.
    pub fn what_str(&self) -> String {
        self.what.join(":")
    }

    /// One row of `ListInhibitors`: `(ssssuu)`.
    pub fn row(&self) -> Arg {
        Arg::Struct(vec![
            Arg::Str(self.what_str()),
            Arg::Str(self.who.clone()),
            Arg::Str(self.why.clone()),
            Arg::Str(self.mode.as_str().to_string()),
            Arg::U32(self.uid),
            Arg::U32(self.pid),
        ])
    }
}

/// A D-Bus error, named the way logind names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub name: String,
    pub text: String,
}

impl Failure {
    fn invalid(text: &str) -> Failure {
        Failure {
            name: "org.freedesktop.DBus.Error.InvalidArgs".to_string(),
            text: text.to_string(),
        }
    }
}

/// Read a `what` off the bus: a colon-separated list, every name known, each
/// name once, put back in [`WHATS`] order so two callers that asked for the
/// same set are the same set.
///
/// An EMPTY `what`, or an empty name between two colons, is refused, as
/// logind refuses it (`inhibit_what_from_string` splits with
/// `EXTRACT_DONT_COALESCE_SEPARATORS`, so `sleep::idle` carries an empty
/// word, and `method_inhibit` answers `InvalidArgs` for a `what` of no
/// bits): a lock on nothing would hold a descriptor and protect nothing.
pub fn parse_what(text: &str) -> Result<Vec<String>, Failure> {
    let mut seen: Vec<&str> = Vec::new();
    if text.is_empty() {
        return Err(Failure::invalid("Invalid what specification "));
    }
    for part in text.split(':') {
        if !WHATS.contains(&part) {
            return Err(Failure::invalid(&format!(
                "Invalid what specification {part}"
            )));
        }
        if !seen.contains(&part) {
            seen.push(part);
        }
    }
    Ok(WHATS
        .iter()
        .filter(|w| seen.contains(w))
        .map(|w| (*w).to_string())
        .collect())
}

/// Read a `mode` off the bus. Anything but `block` and `delay` is refused.
pub fn parse_mode(text: &str) -> Result<Mode, Failure> {
    match text {
        "block" => Ok(Mode::Block),
        "delay" => Ok(Mode::Delay),
        other => Err(Failure::invalid(&format!(
            "Invalid mode specification {other}"
        ))),
    }
}

/// Turn the four strings of an `Inhibit` call plus the caller's credentials
/// into the lock to record, or into the error to answer with.
///
/// `held` is how many locks are already out, so the cap is decided here rather
/// than in the loop: it is the same kind of decision as a bad `what`, and the
/// test for it belongs with the others.
pub fn plan_inhibit(args: &[Arg], uid: u32, pid: u32, held: usize) -> Result<Inhibitor, Failure> {
    let text = |n: usize| match args.get(n) {
        Some(Arg::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let (Some(what), Some(who), Some(why), Some(mode)) = (text(0), text(1), text(2), text(3))
    else {
        return Err(Failure::invalid(
            "Inhibit takes four strings: what, who, why, mode",
        ));
    };
    let what = parse_what(&what)?;
    let mode = parse_mode(&mode)?;
    // logind: "Delay is only supported for shutdown/sleep". A delay lock on
    // anything else would be listed in `DelayInhibited` and nothing would
    // ever wait for it.
    if mode == Mode::Delay && what.iter().any(|w| w != "shutdown" && w != "sleep") {
        return Err(Failure::invalid(
            "Delay inhibitors only supported for shutdown and sleep",
        ));
    }
    if held >= MAX_INHIBITORS {
        // logind's own error for the same wall (`SD_BUS_ERROR_LIMITS_EXCEEDED`).
        return Err(Failure {
            name: "org.freedesktop.DBus.Error.LimitsExceeded".to_string(),
            text: format!(
                "Maximum number of inhibitors ({MAX_INHIBITORS}) reached, refusing further inhibitors."
            ),
        });
    }
    Ok(Inhibitor {
        what,
        who,
        why,
        mode,
        uid,
        pid,
    })
}

/// The colon-joined union of every `what` held in `mode`, in [`WHATS`] order.
/// This is what the `BlockInhibited` and `DelayInhibited` properties are, and
/// a session manager reads them to find out whether it may power off.
pub fn inhibited(locks: &[Inhibitor], mode: Mode) -> String {
    let mut out: Vec<&str> = Vec::new();
    for w in WHATS {
        if locks
            .iter()
            .any(|l| l.mode == mode && l.what.iter().any(|h| h == w))
        {
            out.push(w);
        }
    }
    out.join(":")
}

/// `ListInhibitors`'s whole answer: `a(ssssuu)`.
pub fn inhibitor_rows(locks: &[Inhibitor]) -> Arg {
    Arg::Array(
        "(ssssuu)".to_string(),
        locks.iter().map(|l| l.row()).collect(),
    )
}

/// What one `Can…` method answers. logind's four words, and the difference
/// matters to a caller: `na` ("not available") greys the button out for good,
/// while `no` means the machine could but is not allowed to right now.
pub const YES: &str = "yes";
pub const NO: &str = "no";
pub const NOT_AVAILABLE: &str = "na";

/// Can this machine reach `state` (`mem`, `disk`, …)?
///
/// `states` is the content of [`SLEEP_STATES`], whose format is the words the
/// kernel accepts separated by spaces, e.g. `freeze mem disk`. A machine with
/// no such file at all passes `""` and gets `na` for everything, which is the
/// honest answer on Eclipse today: there is no suspend path, and claiming
/// `yes` would have a session manager offer a button that hangs the machine.
pub fn can_sleep(states: &str, state: &str) -> &'static str {
    if states.split_whitespace().any(|s| s == state) {
        YES
    } else {
        NOT_AVAILABLE
    }
}

/// Can this machine power off or reboot? It can: `eclipse-init` is PID 1 and
/// does both on a signal, and the kernel has `reboot(2)`. Written as a
/// function with the reason attached rather than a bare constant, because
/// batch 3 is where the wiring lands and this is the line that has to change
/// with it if the answer ever stops being `yes`.
pub fn can_power_off() -> &'static str {
    YES
}

// ---------------------------------------------------------------------------
// Seats, sessions and users
// ---------------------------------------------------------------------------

/// The interfaces of the three objects that hang off the manager.
pub const IFACE_SEAT: &str = "org.freedesktop.login1.Seat";
pub const IFACE_SESSION: &str = "org.freedesktop.login1.Session";
pub const IFACE_USER: &str = "org.freedesktop.login1.User";

/// Eclipse has one seat, and it is the one every program assumes exists.
/// A machine with a second graphics card and a second keyboard would have a
/// second; nothing here creates one, and saying so is better than pretending.
pub const SEAT: &str = "seat0";

/// Where the kernel says which virtual terminal is in the foreground. One
/// line, `ttyN`.
pub const ACTIVE_TTY: &str = "/sys/class/tty/tty0/active";

/// A name as it goes INTO an object path. D-Bus paths take only
/// `[A-Za-z0-9_]`, so logind writes every other byte as `_` and two hex
/// digits, and also escapes a LEADING digit -- which is why the session `1`
/// is at `/org/freedesktop/login1/session/_31` and the user `0` at
/// `.../user/_30`, and why a client that built `.../session/1` finds nothing.
pub fn escape_path(name: &str) -> String {
    let mut out = String::new();
    for (i, b) in name.bytes().enumerate() {
        // ALPHANUMERIC only. An underscore is not plain even though a path
        // may contain one: it is the escape character, so leaving it alone
        // would make `_` and `_5f` the same component and `unescape_path`
        // could not read either back.
        let plain = b.is_ascii_alphanumeric();
        // A path component may not START with a digit: `_3` + the digit.
        if plain && !(i == 0 && b.is_ascii_digit()) {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
}

/// The object path of a seat, a session and a user.
pub fn seat_path(id: &str) -> String {
    format!("{PATH}/seat/{}", escape_path(id))
}
pub fn session_path(id: &str) -> String {
    format!("{PATH}/session/{}", escape_path(id))
}
pub fn user_path(uid: u32) -> String {
    format!("{PATH}/user/{}", escape_path(&uid.to_string()))
}

/// Which object a path names. `None` is "no such object", which is a
/// different answer from "no such method" and clients tell them apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Object {
    Manager,
    /// A node that holds nothing itself and only names its children, by its
    /// own path: the three branches (`.../login1/seat`, `session`, `user`)
    /// and the ancestors above the manager (`/`, `/org`,
    /// `/org/freedesktop`).
    ///
    /// They exist because D-Bus introspection lists only IMMEDIATE children
    /// and a tree walker starts at `/`: without them `busctl tree` answers
    /// `Failed to introspect object / ... No objects discovered`, with every
    /// object right there and answering when asked by name. Measured against
    /// a real `busctl` on 21-dic-2026, which is how the gap was found.
    Branch(String),
    Seat(String),
    Session(String),
    User(u32),
}

/// Undo [`escape_path`]. A component this function cannot read is not an
/// object: a half-written `_3` at the end, or a `_zz`, names nothing.
pub fn unescape_path(comp: &str) -> Option<String> {
    let b = comp.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'_' {
            let hex = comp.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The object a path names, if this service has one there.
pub fn object_at(path: &str) -> Option<Object> {
    if path == PATH {
        return Some(Object::Manager);
    }
    // An ancestor of the manager: it names the way down and nothing else.
    if path == "/" || PATH.starts_with(&format!("{path}/")) {
        return Some(Object::Branch(path.to_string()));
    }
    let rest = path.strip_prefix(PATH)?.strip_prefix('/')?;
    let Some((kind, comp)) = rest.split_once('/') else {
        return match rest {
            "seat" | "session" | "user" => Some(Object::Branch(path.to_string())),
            _ => None,
        };
    };
    if comp.contains('/') {
        return None;
    }
    let name = unescape_path(comp)?;
    match kind {
        "seat" => Some(Object::Seat(name)),
        "session" => Some(Object::Session(name)),
        "user" => Some(Object::User(name.parse().ok()?)),
        _ => None,
    }
}

/// How a session reaches its screen. `tty` is the honest answer when nothing
/// graphical is up, and it is what a program uses to decide whether it may
/// open a window at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionType {
    Wayland,
    X11,
    Tty,
}

impl SessionType {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionType::Wayland => "wayland",
            SessionType::X11 => "x11",
            SessionType::Tty => "tty",
        }
    }

    /// Wayland wins when both sockets are there, because on Eclipse the X
    /// server of that case is Xwayland: a client told `x11` would skip the
    /// Wayland protocols it could have used.
    pub fn of(wayland: bool, x11: bool) -> SessionType {
        if wayland {
            SessionType::Wayland
        } else if x11 {
            SessionType::X11
        } else {
            SessionType::Tty
        }
    }
}

/// The one session this machine has.
///
/// Eclipse boots straight into one session of one user on one seat: there is
/// no login manager, no second user and no way to switch. So rather than a
/// table that is always one row long, this is that row -- and
/// `GetSessionByPID` can answer it for ANY pid, which on this machine is not
/// a shortcut but the truth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub uid: u32,
    pub user_name: String,
    pub seat: String,
    pub kind: SessionType,
    /// The foreground virtual terminal, 0 when there is none to read.
    pub vtnr: u32,
    /// `:0` for an X11 session, empty otherwise.
    pub display: String,
    /// The pid init started the session's first program with. 1 when it is
    /// init itself, which is the case here: nothing else forks the session.
    pub leader: u32,
    /// Set by `SetIdleHint`. Nothing on Eclipse measures idleness by itself,
    /// so this is whatever the last caller said and `false` until one does.
    pub idle: bool,
}

impl Session {
    /// The session of a machine that has just booted: ids as logind numbers
    /// them from one, root, seat0.
    pub fn console(kind: SessionType, vtnr: u32) -> Session {
        Session {
            id: "1".to_string(),
            uid: 0,
            user_name: "root".to_string(),
            seat: SEAT.to_string(),
            kind,
            vtnr,
            display: if kind == SessionType::X11 {
                ":0".to_string()
            } else {
                String::new()
            },
            leader: 1,
            idle: false,
        }
    }

    /// `ttyN` for a session on a virtual terminal, empty when there is none.
    pub fn tty(&self) -> String {
        if self.vtnr == 0 {
            String::new()
        } else {
            format!("tty{}", self.vtnr)
        }
    }

    /// One row of `ListSessions`: `(susso)` -- id, uid, user, seat, path.
    pub fn row(&self) -> Arg {
        Arg::Struct(vec![
            Arg::Str(self.id.clone()),
            Arg::U32(self.uid),
            Arg::Str(self.user_name.clone()),
            Arg::Str(self.seat.clone()),
            Arg::Path(session_path(&self.id)),
        ])
    }

    /// The properties of `org.freedesktop.login1.Session`.
    pub fn properties(&self) -> Vec<(String, Arg)> {
        vec![
            ("Id".to_string(), Arg::Str(self.id.clone())),
            (
                "User".to_string(),
                Arg::Struct(vec![Arg::U32(self.uid), Arg::Path(user_path(self.uid))]),
            ),
            ("Name".to_string(), Arg::Str(self.user_name.clone())),
            (
                "Seat".to_string(),
                Arg::Struct(vec![
                    Arg::Str(self.seat.clone()),
                    Arg::Path(seat_path(&self.seat)),
                ]),
            ),
            ("VTNr".to_string(), Arg::U32(self.vtnr)),
            ("TTY".to_string(), Arg::Str(self.tty())),
            ("Display".to_string(), Arg::Str(self.display.clone())),
            ("Remote".to_string(), Arg::Bool(false)),
            ("Type".to_string(), Arg::Str(self.kind.as_str().to_string())),
            // `user` is the class of a session a person is sitting at;
            // `greeter` and `lock-screen` are the other two, and Eclipse has
            // neither, having no login manager.
            ("Class".to_string(), Arg::Str("user".to_string())),
            ("Leader".to_string(), Arg::U32(self.leader)),
            // The only session on the only seat is always the one in front.
            ("Active".to_string(), Arg::Bool(true)),
            ("State".to_string(), Arg::Str("active".to_string())),
            ("IdleHint".to_string(), Arg::Bool(self.idle)),
        ]
    }

    /// The properties of `org.freedesktop.login1.User`, for the one user this
    /// session belongs to.
    pub fn user_properties(&self) -> Vec<(String, Arg)> {
        vec![
            ("UID".to_string(), Arg::U32(self.uid)),
            ("GID".to_string(), Arg::U32(self.uid)),
            ("Name".to_string(), Arg::Str(self.user_name.clone())),
            (
                "RuntimePath".to_string(),
                Arg::Str(format!("/run/user/{}", self.uid)),
            ),
            (
                "Display".to_string(),
                Arg::Struct(vec![
                    Arg::Str(self.id.clone()),
                    Arg::Path(session_path(&self.id)),
                ]),
            ),
            ("State".to_string(), Arg::Str("active".to_string())),
            ("Sessions".to_string(), self.session_refs()),
            ("IdleHint".to_string(), Arg::Bool(self.idle)),
        ]
    }

    /// The properties of `org.freedesktop.login1.Seat`.
    pub fn seat_properties(&self) -> Vec<(String, Arg)> {
        vec![
            ("Id".to_string(), Arg::Str(self.seat.clone())),
            (
                "ActiveSession".to_string(),
                Arg::Struct(vec![
                    Arg::Str(self.id.clone()),
                    Arg::Path(session_path(&self.id)),
                ]),
            ),
            ("Sessions".to_string(), self.session_refs()),
            // The seat has a screen whenever the session is not a bare
            // terminal: a greeter reads this to decide whether to start at
            // all.
            (
                "CanGraphical".to_string(),
                Arg::Bool(self.kind != SessionType::Tty),
            ),
            ("CanTTY".to_string(), Arg::Bool(true)),
            ("IdleHint".to_string(), Arg::Bool(self.idle)),
        ]
    }

    /// `a(so)` with this session in it, which is what both `Seat.Sessions`
    /// and `User.Sessions` are.
    fn session_refs(&self) -> Arg {
        Arg::Array(
            "(so)".to_string(),
            vec![Arg::Struct(vec![
                Arg::Str(self.id.clone()),
                Arg::Path(session_path(&self.id)),
            ])],
        )
    }
}

/// Read `/sys/class/tty/tty0/active` (`tty3\n`) as a terminal number. A line
/// that is not a `ttyN` -- a serial console says `ttyS0`, and there is no VT
/// behind it -- is no terminal, which is `0`, the number logind uses for "not
/// on a VT".
pub fn parse_active_tty(line: &str) -> u32 {
    line.trim()
        .strip_prefix("tty")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// `ListSessions`, `ListSeats` and `ListUsers`, each with the one row it has.
pub fn session_rows(s: &Session) -> Arg {
    Arg::Array("(susso)".to_string(), vec![s.row()])
}
pub fn seat_rows(s: &Session) -> Arg {
    Arg::Array(
        "(so)".to_string(),
        vec![Arg::Struct(vec![
            Arg::Str(s.seat.clone()),
            Arg::Path(seat_path(&s.seat)),
        ])],
    )
}
pub fn user_rows(s: &Session) -> Arg {
    Arg::Array(
        "(uso)".to_string(),
        vec![Arg::Struct(vec![
            Arg::U32(s.uid),
            Arg::Str(s.user_name.clone()),
            Arg::Path(user_path(s.uid)),
        ])],
    )
}

/// What one of the manager's `Get…` methods was asked for, and the object it
/// answers with -- or the error, which clients DO look at: logind answers
/// `NoSuchSession` and a caller that asked about a pid of a session that
/// ended tells that apart from a failure.
pub fn lookup(which: &Lookup, args: &[Arg], s: &Session) -> Result<Arg, Failure> {
    let no = |kind: &str, what: String| Failure {
        name: format!("org.freedesktop.login1.NoSuch{kind}"),
        text: what,
    };
    match which {
        // Every pid on this machine is in the one session, and every pid
        // belongs to the one user. That is not a shortcut: nothing here can
        // make a second of either.
        Lookup::SessionByPid | Lookup::SeatOfCaller => Ok(Arg::Path(session_path(&s.id))),
        Lookup::UserByPid => Ok(Arg::Path(user_path(s.uid))),
        Lookup::Session => match args.first() {
            // logind takes the empty id as "the caller's own session".
            Some(Arg::Str(id)) if id.is_empty() || *id == s.id => {
                Ok(Arg::Path(session_path(&s.id)))
            }
            Some(Arg::Str(id)) => Err(no("Session", format!("No session '{id}' known"))),
            _ => Err(Failure::invalid("GetSession takes a session id")),
        },
        Lookup::User => match args.first() {
            Some(Arg::U32(uid)) if *uid == s.uid => Ok(Arg::Path(user_path(s.uid))),
            Some(Arg::U32(uid)) => Err(no("User", format!("No user {uid} known"))),
            _ => Err(Failure::invalid("GetUser takes a uid")),
        },
        Lookup::Seat => match args.first() {
            Some(Arg::Str(id)) if id.is_empty() || *id == s.seat => {
                Ok(Arg::Path(seat_path(&s.seat)))
            }
            Some(Arg::Str(id)) => Err(no("Seat", format!("No seat '{id}' known"))),
            _ => Err(Failure::invalid("GetSeat takes a seat id")),
        },
    }
}

/// Which `Get…` of the manager was called.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Session,
    SessionByPid,
    User,
    UserByPid,
    Seat,
    /// `GetSessionByPID` under its other spelling.
    SeatOfCaller,
}

/// What a session can be asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAction {
    /// Emits `Lock`/`Unlock` on the session object; a screen locker listens
    /// for them and that is the whole contract.
    Lock,
    Unlock,
    /// Already the active session, so this is a no-op that SUCCEEDS: a
    /// caller that got an error would believe the machine refused to switch.
    Activate,
    /// Nothing here manages the session's processes, so an honest refusal.
    Terminate,
    /// `SetIdleHint(b)`: remembered and answered in the properties.
    SetIdleHint,
}

/// What a method call on this service is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Inhibit,
    ListInhibitors,
    /// A `Can…` method, with the word it answers about.
    Can(Capability),
    /// `PowerOff(b)` / `Reboot(b)`: accepted and answered, not yet wired.
    Action(&'static str),
    ListSessions,
    ListSeats,
    ListUsers,
    /// One of the manager's `Get…` methods, answered by [`lookup`].
    Get(Lookup),
    /// Something asked of the one session, whether through the session
    /// object or through the manager's `LockSession`-style shortcuts.
    Session(SessionAction),
    PropertiesGet(Object),
    PropertiesGetAll(Object),
    Introspect(Object),
    Ping,
    NoSuchObject,
    NoSuchMethod,
}

/// The actions `Can…` is asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    PowerOff,
    Reboot,
    Halt,
    Suspend,
    Hibernate,
    HybridSleep,
    SuspendThenHibernate,
}

impl Capability {
    /// The answer, given the kernel's sleep states.
    pub fn answer(self, states: &str) -> &'static str {
        match self {
            Capability::PowerOff | Capability::Reboot | Capability::Halt => can_power_off(),
            Capability::Suspend => can_sleep(states, "mem"),
            Capability::Hibernate => can_sleep(states, "disk"),
            // Both halves have to be there, or the machine would suspend and
            // then fail to hibernate with the user gone.
            Capability::HybridSleep | Capability::SuspendThenHibernate => {
                if can_sleep(states, "mem") == YES && can_sleep(states, "disk") == YES {
                    YES
                } else {
                    NOT_AVAILABLE
                }
            }
        }
    }
}

/// Classify an incoming method call. A call without an interface is legal and
/// is matched on the member alone, as in the other two servers of this crate.
///
/// The PATH is read first, so a call on an object that does not exist is
/// `NoSuchObject` and not `NoSuchMethod`: a client walking the tree tells the
/// two apart, and told the wrong one it looks for the method somewhere else.
pub fn classify(path: &str, iface: Option<&str>, member: Option<&str>) -> Call {
    let Some(member) = member else {
        return Call::NoSuchMethod;
    };
    if member == "Ping" && matches!(iface, None | Some("org.freedesktop.DBus.Peer")) {
        return Call::Ping;
    }
    let Some(object) = object_at(path) else {
        return Call::NoSuchObject;
    };
    if member == "Introspect" && matches!(iface, None | Some("org.freedesktop.DBus.Introspectable"))
    {
        return Call::Introspect(object);
    }
    if iface == Some("org.freedesktop.DBus.Properties") {
        return match member {
            "Get" => Call::PropertiesGet(object),
            "GetAll" => Call::PropertiesGetAll(object),
            _ => Call::NoSuchMethod,
        };
    }
    // The interface an object answers on. `None` is allowed everywhere, as
    // above; a name that belongs to ANOTHER of these objects is not, or
    // `Terminate` on a seat would be served as `Terminate` on a session.
    let own = match &object {
        Object::Manager => IFACE,
        Object::Seat(_) => IFACE_SEAT,
        Object::Session(_) => IFACE_SESSION,
        Object::User(_) => IFACE_USER,
        // A branch has no interface of its own; `Introspect` above is the
        // only thing it answers.
        Object::Branch(_) => return Call::NoSuchMethod,
    };
    if iface.is_some() && iface != Some(own) {
        return Call::NoSuchMethod;
    }
    match object {
        Object::Manager => match member {
            "Inhibit" => Call::Inhibit,
            "ListInhibitors" => Call::ListInhibitors,
            "ListSessions" => Call::ListSessions,
            "ListSeats" => Call::ListSeats,
            "ListUsers" => Call::ListUsers,
            "GetSession" => Call::Get(Lookup::Session),
            "GetSessionByPID" => Call::Get(Lookup::SessionByPid),
            "GetUser" => Call::Get(Lookup::User),
            "GetUserByPID" => Call::Get(Lookup::UserByPid),
            "GetSeat" => Call::Get(Lookup::Seat),
            // The manager's shortcuts for the session object's methods: the
            // id goes in the body, and `lookup` is what checks it.
            "LockSession" => Call::Session(SessionAction::Lock),
            "UnlockSession" => Call::Session(SessionAction::Unlock),
            "ActivateSession" => Call::Session(SessionAction::Activate),
            "TerminateSession" => Call::Session(SessionAction::Terminate),
            "CanPowerOff" => Call::Can(Capability::PowerOff),
            "CanReboot" => Call::Can(Capability::Reboot),
            "CanHalt" => Call::Can(Capability::Halt),
            "CanSuspend" => Call::Can(Capability::Suspend),
            "CanHibernate" => Call::Can(Capability::Hibernate),
            "CanHybridSleep" => Call::Can(Capability::HybridSleep),
            "CanSuspendThenHibernate" => Call::Can(Capability::SuspendThenHibernate),
            "PowerOff" => Call::Action("PowerOff"),
            "Reboot" => Call::Action("Reboot"),
            "Halt" => Call::Action("Halt"),
            _ => Call::NoSuchMethod,
        },
        Object::Session(_) => match member {
            "Lock" => Call::Session(SessionAction::Lock),
            "Unlock" => Call::Session(SessionAction::Unlock),
            "Activate" => Call::Session(SessionAction::Activate),
            "Terminate" => Call::Session(SessionAction::Terminate),
            "SetIdleHint" => Call::Session(SessionAction::SetIdleHint),
            _ => Call::NoSuchMethod,
        },
        // A seat and a user answer their properties and nothing else. The
        // XML says the same, so nobody is told otherwise.
        Object::Seat(_) | Object::User(_) | Object::Branch(_) => Call::NoSuchMethod,
    }
}

/// Every property of the manager this service answers, in the order
/// `GetAll` returns them.
pub fn manager_properties(locks: &[Inhibitor], states: &str) -> Vec<(String, Arg)> {
    vec![
        (
            "BlockInhibited".to_string(),
            Arg::Str(inhibited(locks, Mode::Block)),
        ),
        (
            "DelayInhibited".to_string(),
            Arg::Str(inhibited(locks, Mode::Delay)),
        ),
        // Microseconds a `delay` lock may hold the machine, as a `t`: logind's
        // type, and a caller reads the signature before the value.
        ("InhibitDelayMaxUSec".to_string(), Arg::U64(5_000_000)),
        ("PreparingForShutdown".to_string(), Arg::Bool(false)),
        ("PreparingForSleep".to_string(), Arg::Bool(false)),
        ("IdleHint".to_string(), Arg::Bool(false)),
        ("Docked".to_string(), Arg::Bool(false)),
        (
            "HandleLidSwitch".to_string(),
            Arg::Str("ignore".to_string()),
        ),
        ("HandlePowerKey".to_string(), Arg::Str("ignore".to_string())),
        (
            "CanSuspend".to_string(),
            Arg::Str(Capability::Suspend.answer(states).to_string()),
        ),
        (
            "CanHibernate".to_string(),
            Arg::Str(Capability::Hibernate.answer(states).to_string()),
        ),
    ]
}

/// The properties of whichever object was asked, or `None` when the object
/// is one this machine does not have -- a seat or session id that is not the
/// one there is. `GetAll` on a missing object has to be an error, not an
/// empty dictionary, or a caller reads "no properties" as "no screen".
pub fn properties(
    object: &Object,
    locks: &[Inhibitor],
    states: &str,
    session: &Session,
) -> Option<Vec<(String, Arg)>> {
    match object {
        Object::Manager => Some(manager_properties(locks, states)),
        Object::Seat(id) if *id == session.seat => Some(session.seat_properties()),
        Object::Session(id) if *id == session.id => Some(session.properties()),
        Object::User(uid) if *uid == session.uid => Some(session.user_properties()),
        _ => None,
    }
}

/// The immediate children of a branch node, as the `<node name=…>` lines of
/// its XML. `path` is the branch's own object path.
pub fn branch_children(path: &str, session: &Session) -> Vec<String> {
    match path {
        p if p == format!("{PATH}/seat") => vec![escape_path(&session.seat)],
        p if p == format!("{PATH}/session") => vec![escape_path(&session.id)],
        p if p == format!("{PATH}/user") => vec![escape_path(&session.uid.to_string())],
        // An ancestor of the manager: the next component of the manager's
        // own path, and only that one. `/` names `org`, `/org` names
        // `freedesktop`, and so down to `login1`.
        "/" => PATH[1..]
            .split('/')
            .next()
            .map(str::to_string)
            .into_iter()
            .collect(),
        p if PATH.starts_with(&format!("{p}/")) => PATH[p.len() + 1..]
            .split('/')
            .next()
            .map(str::to_string)
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// One property by name, for `org.freedesktop.DBus.Properties.Get`.
pub fn property(
    object: &Object,
    name: &str,
    locks: &[Inhibitor],
    states: &str,
    session: &Session,
) -> Option<Arg> {
    properties(object, locks, states, session)?
        .into_iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v)
}

/// The two interfaces every object here answers, as introspection XML.
fn common_xml() -> String {
    "  <interface name=\"org.freedesktop.DBus.Introspectable\">\n    \
     <method name=\"Introspect\"><arg name=\"xml\" type=\"s\" direction=\"out\"/></method>\n  \
     </interface>\n  \
     <interface name=\"org.freedesktop.DBus.Properties\">\n    \
     <method name=\"Get\"><arg name=\"interface\" type=\"s\" direction=\"in\"/>\
     <arg name=\"property\" type=\"s\" direction=\"in\"/>\
     <arg name=\"value\" type=\"v\" direction=\"out\"/></method>\n    \
     <method name=\"GetAll\"><arg name=\"interface\" type=\"s\" direction=\"in\"/>\
     <arg name=\"properties\" type=\"a{sv}\" direction=\"out\"/></method>\n    \
     <signal name=\"PropertiesChanged\"><arg name=\"interface\" type=\"s\"/>\
     <arg name=\"changed\" type=\"a{sv}\"/><arg name=\"invalidated\" type=\"as\"/></signal>\n  \
     </interface>\n"
        .to_string()
}

/// The header and footer of a node's XML.
fn node_xml(body: &str) -> String {
    format!(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" \
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>\n{}{body}</node>\n",
        common_xml()
    )
}

/// The introspection XML of `object`. Only what this service actually
/// answers is listed: a caller that trusts the XML and then gets
/// `UnknownMethod` is worse off than one that was told the truth.
///
/// The manager's node also names its CHILDREN. A client that walks the tree
/// -- which is how `d-feet`, `busctl tree` and GLib's object manager find
/// anything -- reads only the `<node name=...>` lines, so a tree without
/// them is a manager with no seats and no sessions however well the objects
/// answer when asked directly.
pub fn introspection(object: &Object, session: &Session) -> String {
    match object {
        Object::Manager => manager_introspection(),
        Object::Branch(name) => {
            let kids: String = branch_children(name, session)
                .iter()
                .map(|k| format!("  <node name=\"{k}\"/>\n"))
                .collect();
            node_xml(&kids)
        }
        Object::Seat(_) => node_xml(&format!(
            "  <interface name=\"{IFACE_SEAT}\">\n    \
             <property name=\"Id\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"ActiveSession\" type=\"(so)\" access=\"read\"/>\n    \
             <property name=\"Sessions\" type=\"a(so)\" access=\"read\"/>\n    \
             <property name=\"CanGraphical\" type=\"b\" access=\"read\"/>\n    \
             <property name=\"CanTTY\" type=\"b\" access=\"read\"/>\n    \
             <property name=\"IdleHint\" type=\"b\" access=\"read\"/>\n  \
             </interface>\n"
        )),
        Object::Session(_) => node_xml(&format!(
            "  <interface name=\"{IFACE_SESSION}\">\n    \
             <method name=\"Lock\"/>\n    \
             <method name=\"Unlock\"/>\n    \
             <method name=\"Activate\"/>\n    \
             <method name=\"Terminate\"/>\n    \
             <method name=\"SetIdleHint\"><arg name=\"idle\" type=\"b\" direction=\"in\"/></method>\n    \
             <signal name=\"Lock\"/>\n    \
             <signal name=\"Unlock\"/>\n    \
             <property name=\"Id\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"User\" type=\"(uo)\" access=\"read\"/>\n    \
             <property name=\"Name\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Seat\" type=\"(so)\" access=\"read\"/>\n    \
             <property name=\"VTNr\" type=\"u\" access=\"read\"/>\n    \
             <property name=\"TTY\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Display\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Remote\" type=\"b\" access=\"read\"/>\n    \
             <property name=\"Type\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Class\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Leader\" type=\"u\" access=\"read\"/>\n    \
             <property name=\"Active\" type=\"b\" access=\"read\"/>\n    \
             <property name=\"State\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"IdleHint\" type=\"b\" access=\"read\"/>\n  \
             </interface>\n"
        )),
        Object::User(_) => node_xml(&format!(
            "  <interface name=\"{IFACE_USER}\">\n    \
             <property name=\"UID\" type=\"u\" access=\"read\"/>\n    \
             <property name=\"GID\" type=\"u\" access=\"read\"/>\n    \
             <property name=\"Name\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"RuntimePath\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Display\" type=\"(so)\" access=\"read\"/>\n    \
             <property name=\"State\" type=\"s\" access=\"read\"/>\n    \
             <property name=\"Sessions\" type=\"a(so)\" access=\"read\"/>\n    \
             <property name=\"IdleHint\" type=\"b\" access=\"read\"/>\n  \
             </interface>\n"
        )),
    }
}

fn manager_introspection() -> String {
    let body = format!(
        "  <interface name=\"{IFACE}\">\n    \
         <method name=\"Inhibit\"><arg name=\"what\" type=\"s\" direction=\"in\"/>\
         <arg name=\"who\" type=\"s\" direction=\"in\"/>\
         <arg name=\"why\" type=\"s\" direction=\"in\"/>\
         <arg name=\"mode\" type=\"s\" direction=\"in\"/>\
         <arg name=\"fd\" type=\"h\" direction=\"out\"/></method>\n    \
         <method name=\"ListInhibitors\">\
         <arg name=\"inhibitors\" type=\"a(ssssuu)\" direction=\"out\"/></method>\n    \
         <method name=\"ListSessions\">\
         <arg name=\"sessions\" type=\"a(susso)\" direction=\"out\"/></method>\n    \
         <method name=\"ListSeats\"><arg name=\"seats\" type=\"a(so)\" direction=\"out\"/></method>\n    \
         <method name=\"ListUsers\"><arg name=\"users\" type=\"a(uso)\" direction=\"out\"/></method>\n    \
         <method name=\"GetSession\"><arg name=\"session_id\" type=\"s\" direction=\"in\"/>\
         <arg name=\"object_path\" type=\"o\" direction=\"out\"/></method>\n    \
         <method name=\"GetSessionByPID\"><arg name=\"pid\" type=\"u\" direction=\"in\"/>\
         <arg name=\"object_path\" type=\"o\" direction=\"out\"/></method>\n    \
         <method name=\"GetUser\"><arg name=\"uid\" type=\"u\" direction=\"in\"/>\
         <arg name=\"object_path\" type=\"o\" direction=\"out\"/></method>\n    \
         <method name=\"GetUserByPID\"><arg name=\"pid\" type=\"u\" direction=\"in\"/>\
         <arg name=\"object_path\" type=\"o\" direction=\"out\"/></method>\n    \
         <method name=\"GetSeat\"><arg name=\"seat_id\" type=\"s\" direction=\"in\"/>\
         <arg name=\"object_path\" type=\"o\" direction=\"out\"/></method>\n    \
         <method name=\"LockSession\"><arg name=\"session_id\" type=\"s\" direction=\"in\"/></method>\n    \
         <method name=\"UnlockSession\"><arg name=\"session_id\" type=\"s\" direction=\"in\"/></method>\n    \
         <method name=\"ActivateSession\"><arg name=\"session_id\" type=\"s\" direction=\"in\"/></method>\n    \
         <method name=\"TerminateSession\"><arg name=\"session_id\" type=\"s\" direction=\"in\"/></method>\n    \
         <method name=\"CanPowerOff\"><arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"CanReboot\"><arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"CanHalt\"><arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"CanSuspend\"><arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"CanHibernate\"><arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"CanHybridSleep\"><arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"CanSuspendThenHibernate\">\
         <arg name=\"result\" type=\"s\" direction=\"out\"/></method>\n    \
         <method name=\"PowerOff\"><arg name=\"interactive\" type=\"b\" direction=\"in\"/></method>\n    \
         <method name=\"Reboot\"><arg name=\"interactive\" type=\"b\" direction=\"in\"/></method>\n    \
         <method name=\"Halt\"><arg name=\"interactive\" type=\"b\" direction=\"in\"/></method>\n    \
         <signal name=\"PrepareForSleep\"><arg name=\"start\" type=\"b\"/></signal>\n    \
         <signal name=\"PrepareForShutdown\"><arg name=\"start\" type=\"b\"/></signal>\n    \
         <signal name=\"SessionNew\"><arg name=\"session_id\" type=\"s\"/>\
         <arg name=\"object_path\" type=\"o\"/></signal>\n    \
         <signal name=\"SessionRemoved\"><arg name=\"session_id\" type=\"s\"/>\
         <arg name=\"object_path\" type=\"o\"/></signal>\n    \
         <property name=\"BlockInhibited\" type=\"s\" access=\"read\"/>\n    \
         <property name=\"DelayInhibited\" type=\"s\" access=\"read\"/>\n    \
         <property name=\"PreparingForSleep\" type=\"b\" access=\"read\"/>\n    \
         <property name=\"PreparingForShutdown\" type=\"b\" access=\"read\"/>\n  \
         </interface>\n  \
         <node name=\"seat\"/>\n  <node name=\"session\"/>\n  <node name=\"user\"/>\n"
    );
    node_xml(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The session this machine boots into, as the tests use it.
    fn demo() -> Session {
        Session::console(SessionType::Wayland, 2)
    }

    /// The escaping is not decoration: `1` as a path component is
    /// `_31`, and a client that built `.../session/1` finds nothing. The
    /// rule catches a LEADING digit even though a digit is otherwise a plain
    /// character, which is the part that is easy to get wrong.
    #[test]
    fn a_name_in_a_path_is_escaped_the_way_logind_escapes_it() {
        assert_eq!(escape_path("1"), "_31");
        assert_eq!(escape_path("0"), "_30");
        assert_eq!(
            escape_path("seat0"),
            "seat0",
            "el digito NO inicial va tal cual"
        );
        assert_eq!(escape_path("c1"), "c1");
        assert_eq!(escape_path("a-b"), "a_2db");
        assert_eq!(escape_path("a.b"), "a_2eb");
        assert_eq!(session_path("1"), "/org/freedesktop/login1/session/_31");
        assert_eq!(user_path(0), "/org/freedesktop/login1/user/_30");
        assert_eq!(seat_path("seat0"), "/org/freedesktop/login1/seat/seat0");
    }

    /// And it comes back: every name this service puts in a path has to be
    /// readable out of the path a client sends back, or a call on an object
    /// this very service advertised is answered `NoSuchObject`.
    #[test]
    fn every_escaped_name_reads_back_as_itself() {
        for name in ["1", "0", "seat0", "c1", "a-b", "a.b", "_", "x_1"] {
            assert_eq!(
                unescape_path(&escape_path(name)).as_deref(),
                Some(name),
                "{name}"
            );
        }
        // Half an escape is not a name: it must not be read as one.
        assert_eq!(unescape_path("_3"), None);
        assert_eq!(unescape_path("_zz"), None);
    }

    /// The path decides which object a call is about. Getting this wrong in
    /// either direction is a bug a client cannot work around: an unknown
    /// path answered as the manager, or a real object answered as missing.
    #[test]
    fn a_path_names_exactly_one_object() {
        assert_eq!(object_at(PATH), Some(Object::Manager));
        assert_eq!(
            object_at("/org/freedesktop/login1/session/_31"),
            Some(Object::Session("1".into()))
        );
        assert_eq!(
            object_at("/org/freedesktop/login1/seat/seat0"),
            Some(Object::Seat("seat0".into()))
        );
        assert_eq!(
            object_at("/org/freedesktop/login1/user/_30"),
            Some(Object::User(0))
        );
        // The branches exist so a tree walker can get past them.
        assert_eq!(
            object_at("/org/freedesktop/login1/seat"),
            Some(Object::Branch("/org/freedesktop/login1/seat".into()))
        );
        // And so do the ancestors, which is where a tree walker starts.
        for a in ["/", "/org", "/org/freedesktop"] {
            assert_eq!(object_at(a), Some(Object::Branch(a.into())), "{a}");
        }
        // And nothing else is an object.
        for path in [
            "/org/freedesktop/login1/nada",
            "/org/otracosa",
            "/org/freedesktop/login1/session/_31/extra",
            "/org/freedesktop/login12",
            // A user id that is not a number names no user.
            "/org/freedesktop/login1/user/root",
        ] {
            assert_eq!(object_at(path), None, "{path} salio como objeto");
        }
    }

    /// Eclipse has ONE session, so every pid is in it and every lookup of
    /// the one id or the empty id answers it. A lookup of something else is
    /// `NoSuchSession`, which a caller tells apart from a failure.
    #[test]
    fn the_one_session_answers_for_every_pid_and_nothing_else() {
        let s = demo();
        let want = Arg::Path(session_path("1"));
        assert_eq!(
            lookup(&Lookup::SessionByPid, &[Arg::U32(9999)], &s),
            Ok(want.clone())
        );
        assert_eq!(
            lookup(&Lookup::Session, &[Arg::Str(String::new())], &s),
            Ok(want.clone())
        );
        assert_eq!(
            lookup(&Lookup::Session, &[Arg::Str("1".into())], &s),
            Ok(want)
        );
        let e = lookup(&Lookup::Session, &[Arg::Str("7".into())], &s).unwrap_err();
        assert_eq!(e.name, "org.freedesktop.login1.NoSuchSession");
        assert!(e.text.contains('7'), "{}", e.text);
        // The user and the seat work the same way.
        assert_eq!(
            lookup(&Lookup::User, &[Arg::U32(0)], &s),
            Ok(Arg::Path(user_path(0)))
        );
        assert_eq!(
            lookup(&Lookup::User, &[Arg::U32(1000)], &s)
                .unwrap_err()
                .name,
            "org.freedesktop.login1.NoSuchUser"
        );
        assert_eq!(
            lookup(&Lookup::Seat, &[Arg::Str("seat0".into())], &s),
            Ok(Arg::Path(seat_path("seat0")))
        );
        assert_eq!(
            lookup(&Lookup::Seat, &[Arg::Str("seat1".into())], &s)
                .unwrap_err()
                .name,
            "org.freedesktop.login1.NoSuchSeat"
        );
        // An argument of the wrong type is InvalidArgs, not "no such".
        assert_eq!(
            lookup(&Lookup::User, &[Arg::Str("0".into())], &s)
                .unwrap_err()
                .name,
            "org.freedesktop.DBus.Error.InvalidArgs"
        );
    }

    /// The session type decides whether a program may open a window at all.
    /// Wayland wins over X11 because on Eclipse the X server of that case is
    /// Xwayland, and a client told `x11` skips protocols it could have used.
    #[test]
    fn the_session_type_comes_from_the_sockets_that_exist() {
        assert_eq!(SessionType::of(true, false), SessionType::Wayland);
        assert_eq!(SessionType::of(true, true), SessionType::Wayland);
        assert_eq!(SessionType::of(false, true), SessionType::X11);
        assert_eq!(SessionType::of(false, false), SessionType::Tty);
        // And only an X11 session has a DISPLAY.
        assert_eq!(Session::console(SessionType::X11, 2).display, ":0");
        assert_eq!(Session::console(SessionType::Wayland, 2).display, "");
    }

    /// `/sys/class/tty/tty0/active` is a line, not a number, and a serial
    /// console puts `ttyS0` there -- which is NOT virtual terminal 0, it is
    /// no virtual terminal. Parsing it as a number would put the session on
    /// a VT that does not exist.
    #[test]
    fn the_active_terminal_is_read_as_a_number_or_as_none() {
        assert_eq!(parse_active_tty("tty2\n"), 2);
        assert_eq!(parse_active_tty("  tty11  "), 11);
        assert_eq!(parse_active_tty("ttyS0\n"), 0);
        assert_eq!(parse_active_tty("ttyAMA0"), 0);
        assert_eq!(parse_active_tty(""), 0);
        assert_eq!(parse_active_tty("console"), 0);
        // And a session with no VT has no TTY either.
        assert_eq!(Session::console(SessionType::Tty, 0).tty(), "");
        assert_eq!(Session::console(SessionType::Tty, 3).tty(), "tty3");
    }

    /// The rows of the three `List…` methods carry the TYPES their
    /// signatures promise. A `(susso)` whose uid came out as a string is a
    /// parse error on the client, not a wrong number.
    #[test]
    fn the_list_rows_match_the_signatures_they_promise() {
        let s = demo();
        for (got, sig) in [
            (session_rows(&s), "(susso)"),
            (seat_rows(&s), "(so)"),
            (user_rows(&s), "(uso)"),
        ] {
            let Arg::Array(elem, items) = got else {
                panic!("{sig} no salio como array");
            };
            assert_eq!(elem, sig);
            assert_eq!(items.len(), 1, "{sig}: una fila, la que hay");
        }
        let Arg::Array(_, items) = session_rows(&s) else {
            unreachable!()
        };
        assert_eq!(
            items[0],
            Arg::Struct(vec![
                Arg::Str("1".into()),
                Arg::U32(0),
                Arg::Str("root".into()),
                Arg::Str("seat0".into()),
                Arg::Path(session_path("1")),
            ])
        );
    }

    /// Every object answers its own properties, and an object this machine
    /// does not have answers NONE -- not an empty dictionary, which a caller
    /// would read as "a seat with no screen".
    #[test]
    fn each_object_answers_its_own_properties_and_a_missing_one_answers_none() {
        let s = demo();
        let get = |o: &Object, k: &str| property(o, k, &[], "", &s);
        assert_eq!(
            get(&Object::Session("1".into()), "Type"),
            Some(Arg::Str("wayland".into()))
        );
        assert_eq!(
            get(&Object::Session("1".into()), "TTY"),
            Some(Arg::Str("tty2".into()))
        );
        assert_eq!(
            get(&Object::Session("1".into()), "Active"),
            Some(Arg::Bool(true))
        );
        assert_eq!(
            get(&Object::User(0), "RuntimePath"),
            Some(Arg::Str("/run/user/0".into()))
        );
        assert_eq!(
            get(&Object::Seat("seat0".into()), "CanGraphical"),
            Some(Arg::Bool(true))
        );
        // A `tty` session is a seat with no screen, and a greeter reads
        // exactly this to decide whether to start.
        let bare = Session::console(SessionType::Tty, 1);
        assert_eq!(
            property(
                &Object::Seat("seat0".into()),
                "CanGraphical",
                &[],
                "",
                &bare
            ),
            Some(Arg::Bool(false))
        );
        // And the ones that do not exist.
        for o in [
            Object::Session("7".into()),
            Object::Seat("seat1".into()),
            Object::User(1000),
            Object::Branch(format!("{PATH}/seat")),
        ] {
            assert_eq!(properties(&o, &[], "", &s), None, "{o:?}");
        }
    }

    /// A reference to another object carries its PATH, and that path has to
    /// be one `object_at` reads back: `Session.User` pointing at a path this
    /// service answers `NoSuchObject` for is a dead end a client follows.
    #[test]
    fn every_reference_points_at_an_object_this_service_serves() {
        let s = demo();
        let paths: Vec<String> = [
            Object::Session("1".into()),
            Object::Seat("seat0".into()),
            Object::User(0),
        ]
        .iter()
        .flat_map(|o| properties(o, &[], "", &s).unwrap())
        .flat_map(|(_, v)| collect_paths(&v))
        .collect();
        assert!(paths.len() >= 5, "casi ninguna referencia: {paths:?}");
        for p in paths {
            assert!(object_at(&p).is_some(), "{p} no es un objeto de aqui");
        }
    }

    /// Every path inside a value, however deep.
    fn collect_paths(v: &Arg) -> Vec<String> {
        match v {
            Arg::Path(p) => vec![p.clone()],
            Arg::Struct(m) => m.iter().flat_map(collect_paths).collect(),
            Arg::Array(_, items) => items.iter().flat_map(collect_paths).collect(),
            Arg::Variant(inner) => collect_paths(inner),
            _ => Vec::new(),
        }
    }

    /// A method of one object must not be served on another: `Terminate` on
    /// a seat is not `Terminate` on a session, and an interface that names
    /// the wrong object is a caller's mistake worth reporting.
    #[test]
    fn a_member_is_only_served_on_its_own_object_and_interface() {
        let sp = session_path("1");
        assert_eq!(
            classify(&sp, None, Some("Lock")),
            Call::Session(SessionAction::Lock)
        );
        assert_eq!(
            classify(&sp, Some(IFACE_SESSION), Some("SetIdleHint")),
            Call::Session(SessionAction::SetIdleHint)
        );
        // The manager's own shortcut for the same thing.
        assert_eq!(
            classify(PATH, None, Some("LockSession")),
            Call::Session(SessionAction::Lock)
        );
        // `Lock` is the SESSION's; the manager does not have it.
        assert_eq!(classify(PATH, None, Some("Lock")), Call::NoSuchMethod);
        // And the session does not have the manager's.
        assert_eq!(classify(&sp, None, Some("Inhibit")), Call::NoSuchMethod);
        // The wrong interface on the right object is not served either.
        assert_eq!(classify(&sp, Some(IFACE), Some("Lock")), Call::NoSuchMethod);
        assert_eq!(
            classify(PATH, Some(IFACE_SESSION), Some("ListSessions")),
            Call::NoSuchMethod
        );
        // A seat and a user answer properties only.
        assert_eq!(
            classify(&seat_path("seat0"), None, Some("Terminate")),
            Call::NoSuchMethod
        );
        assert_eq!(
            classify(&user_path(0), None, Some("Terminate")),
            Call::NoSuchMethod
        );
    }

    /// The manager's node has to NAME its children, because a tree walker
    /// (`busctl tree`, `d-feet`, GLib's object manager) reads only the
    /// `<node name=…>` lines: without them the manager looks like a service
    /// with no seats and no sessions, however well the objects answer when
    /// asked directly.
    #[test]
    fn the_tree_can_be_walked_from_the_manager_down_to_every_object() {
        let s = demo();
        // From `/` down to the manager: a walker starts at the root.
        let mut at = String::from("/");
        for step in ["org", "freedesktop", "login1"] {
            let xml = introspection(&Object::Branch(at.clone()), &s);
            assert!(
                xml.contains(&format!("<node name=\"{step}\"/>")),
                "{at} no nombra {step}:\n{xml}"
            );
            at = if at == "/" {
                format!("/{step}")
            } else {
                format!("{at}/{step}")
            };
        }
        assert_eq!(at, PATH);

        let xml = introspection(&Object::Manager, &s);
        for branch in ["seat", "session", "user"] {
            assert!(
                xml.contains(&format!("<node name=\"{branch}\"/>")),
                "el manager no nombra {branch}:\n{xml}"
            );
            // And each branch names the one object under it, by its ESCAPED
            // name: `_31`, not `1`.
            let b = Object::Branch(format!("{PATH}/{branch}"));
            let kid = introspection(&b, &s);
            let want = match branch {
                "seat" => "seat0",
                "session" => "_31",
                _ => "_30",
            };
            assert!(
                kid.contains(&format!("<node name=\"{want}\"/>")),
                "{branch} no nombra {want}:\n{kid}"
            );
        }
    }

    /// Every method and property the XML of each object promises has to be
    /// one that object actually answers.
    #[test]
    fn each_objects_xml_promises_only_what_that_object_serves() {
        let s = demo();
        for (object, iface) in [
            (Object::Session("1".into()), IFACE_SESSION),
            (Object::Seat("seat0".into()), IFACE_SEAT),
            (Object::User(0), IFACE_USER),
        ] {
            let xml = introspection(&object, &s);
            assert!(
                xml.contains(&format!("<interface name=\"{iface}\">")),
                "{xml}"
            );
            let path = match &object {
                Object::Session(id) => session_path(id),
                Object::Seat(id) => seat_path(id),
                Object::User(u) => user_path(*u),
                _ => unreachable!(),
            };
            // Every promised property answers.
            let names = s.clone();
            for (name, _) in properties(&object, &[], "", &names).unwrap() {
                assert!(
                    xml.contains(&format!("<property name=\"{name}\"")),
                    "{iface} contesta {name} y el XML no lo promete"
                );
            }
            // And every promised method is served. Only the object's OWN
            // interface: `Introspect` and `Get` belong to the two standard
            // ones, which are answered whatever the object is.
            let own = xml
                .split(&format!("<interface name=\"{iface}\">"))
                .nth(1)
                .unwrap_or("");
            for member in own
                .split("<method name=\"")
                .skip(1)
                .map(|t| t.split('"').next().unwrap().to_string())
            {
                assert_ne!(
                    classify(&path, Some(iface), Some(&member)),
                    Call::NoSuchMethod,
                    "{iface} promete {member} y classify no lo conoce"
                );
            }
        }
    }

    /// The one call that made Moebius open this thread: `upowerd` asks to
    /// delay sleep, and has to get a lock rather than an error.
    #[test]
    fn the_inhibit_upower_sends_is_accepted() {
        let args = [
            Arg::Str("sleep".into()),
            Arg::Str("UPower".into()),
            Arg::Str("Pause device polling".into()),
            Arg::Str("delay".into()),
        ];
        let lock = plan_inhibit(&args, 0, 3506, 0).expect("upower's own Inhibit was refused");
        assert_eq!(lock.what, ["sleep"]);
        assert_eq!(lock.who, "UPower");
        assert_eq!(lock.mode, Mode::Delay);
        assert_eq!(lock.pid, 3506);
        // And it shows up where a session manager looks for it.
        assert_eq!(inhibited(std::slice::from_ref(&lock), Mode::Delay), "sleep");
        assert_eq!(inhibited(&[lock], Mode::Block), "");
    }

    /// `what` is a SET, not a string: the same names in another order, or
    /// twice, are one lock over the same things. Without the normalisation
    /// `BlockInhibited` would answer `sleep:sleep` and a caller that compares
    /// against `sleep` would read it as a different lock.
    #[test]
    fn what_is_normalised_to_a_set_in_a_fixed_order() {
        assert_eq!(parse_what("idle:sleep").unwrap(), ["sleep", "idle"]);
        assert_eq!(parse_what("sleep:idle").unwrap(), ["sleep", "idle"]);
        assert_eq!(parse_what("sleep:sleep").unwrap(), ["sleep"]);
    }

    /// logind refuses a `what` that names nothing (`w <= 0` in
    /// `method_inhibit`) and, splitting without coalescing the colons, an
    /// empty name between two of them: such a lock would hold a descriptor
    /// and protect nothing.
    #[test]
    fn a_what_that_names_nothing_is_refused_the_way_logind_refuses_it() {
        for what in ["", ":", ":::", "sleep::idle", "sleep:", ":sleep"] {
            let bad = parse_what(what).unwrap_err();
            assert_eq!(
                bad.name, "org.freedesktop.DBus.Error.InvalidArgs",
                "{what:?}"
            );
        }
    }

    /// A delay lock is only for shutdown and sleep: nothing waits on a delay
    /// of `idle` or of a key, so logind refuses it instead of listing it.
    #[test]
    fn a_delay_lock_is_only_for_shutdown_and_sleep() {
        let call = |what: &str, mode: &str| {
            let args = [
                Arg::Str(what.into()),
                Arg::Str("w".into()),
                Arg::Str("y".into()),
                Arg::Str(mode.into()),
            ];
            plan_inhibit(&args, 0, 1, 0)
        };
        assert!(call("shutdown:sleep", "delay").is_ok());
        assert!(call("sleep", "delay").is_ok());
        for what in ["idle", "sleep:idle", "handle-lid-switch"] {
            let bad = call(what, "delay").unwrap_err();
            assert_eq!(bad.name, "org.freedesktop.DBus.Error.InvalidArgs", "{what}");
            assert!(call(what, "block").is_ok(), "{what} as a block lock");
        }
    }

    /// A `what` nobody honours is an error, not a lock: logind refuses it, and
    /// a caller told `yes` would wait for a protection that is not there.
    #[test]
    fn an_unknown_what_or_mode_is_refused_the_way_logind_refuses_it() {
        let bad = parse_what("sleep:nap").unwrap_err();
        assert_eq!(bad.name, "org.freedesktop.DBus.Error.InvalidArgs");
        assert!(bad.text.contains("nap"), "{}", bad.text);
        let bad = parse_mode("maybe").unwrap_err();
        assert_eq!(bad.name, "org.freedesktop.DBus.Error.InvalidArgs");
        assert!(bad.text.contains("maybe"), "{}", bad.text);
        assert_eq!(parse_mode("block").unwrap(), Mode::Block);
        assert_eq!(parse_mode("delay").unwrap(), Mode::Delay);
    }

    /// Four strings, and all four: a call one short used to reach the pipe and
    /// leak a descriptor for a lock that was never recorded.
    #[test]
    fn inhibit_needs_its_four_strings() {
        for n in 0..4 {
            let args: Vec<Arg> = (0..n).map(|_| Arg::Str("sleep".into())).collect();
            assert!(
                plan_inhibit(&args, 0, 1, 0).is_err(),
                "{n} argumentos bastaron"
            );
        }
        // A number where a string belongs is the same kind of wrong.
        let args = [
            Arg::Str("sleep".into()),
            Arg::Str("who".into()),
            Arg::Str("why".into()),
            Arg::U32(1),
        ];
        assert!(plan_inhibit(&args, 0, 1, 0).is_err());
    }

    /// The cap is a wall against a caller that locks in a loop: past it the
    /// answer is an error, not another descriptor.
    #[test]
    fn past_the_cap_a_lock_is_refused_instead_of_taking_a_descriptor() {
        let args = [
            Arg::Str("sleep".into()),
            Arg::Str("w".into()),
            Arg::Str("y".into()),
            Arg::Str("block".into()),
        ];
        assert!(plan_inhibit(&args, 0, 1, MAX_INHIBITORS - 1).is_ok());
        let over = plan_inhibit(&args, 0, 1, MAX_INHIBITORS).unwrap_err();
        // logind's name for it: a caller that retries on `LimitsExceeded`
        // must not see `OperationInProgress`, which means something else.
        assert_eq!(over.name, "org.freedesktop.DBus.Error.LimitsExceeded");
        assert!(over.text.contains("Maximum number"), "{}", over.text);
    }

    /// `block` and `delay` are separate sets. A session manager reads
    /// `BlockInhibited` to decide whether it may power off at all, so a delay
    /// lock leaking into it would stop a shutdown nobody asked to stop.
    #[test]
    fn block_and_delay_are_counted_apart_and_keep_the_canonical_order() {
        let lock = |what: &str, mode: Mode| Inhibitor {
            what: parse_what(what).unwrap(),
            who: "w".into(),
            why: "y".into(),
            mode,
            uid: 0,
            pid: 1,
        };
        let locks = [
            lock("idle", Mode::Block),
            lock("shutdown:sleep", Mode::Block),
            lock("sleep", Mode::Delay),
        ];
        // WHATS order, not the order the locks were taken in.
        assert_eq!(inhibited(&locks, Mode::Block), "shutdown:sleep:idle");
        assert_eq!(inhibited(&locks, Mode::Delay), "sleep");
    }

    /// This machine has no `/sys/power/state`, and saying `yes` would have a
    /// session manager offer a suspend button that hangs it. `na` is the word
    /// that greys the button out.
    #[test]
    fn sleep_is_answered_from_the_kernels_own_list() {
        assert_eq!(Capability::Suspend.answer(""), NOT_AVAILABLE);
        assert_eq!(Capability::Hibernate.answer(""), NOT_AVAILABLE);
        assert_eq!(Capability::Suspend.answer("freeze mem"), YES);
        assert_eq!(Capability::Hibernate.answer("freeze mem"), NOT_AVAILABLE);
        assert_eq!(Capability::Hibernate.answer("freeze mem disk"), YES);
        // Hybrid needs BOTH halves, or the machine sleeps and never hibernates.
        assert_eq!(Capability::HybridSleep.answer("freeze mem"), NOT_AVAILABLE);
        assert_eq!(Capability::HybridSleep.answer("mem disk"), YES);
        // Powering off it can do: init is PID 1 and the kernel has reboot(2).
        assert_eq!(Capability::PowerOff.answer(""), YES);
        assert_eq!(Capability::Reboot.answer(""), YES);
    }

    /// A substring is not a state: `memory` is not `mem`, and a kernel that
    /// listed only `freeze` used to answer `yes` to suspend with a `contains`.
    #[test]
    fn a_sleep_state_is_matched_whole() {
        assert_eq!(can_sleep("memory", "mem"), NOT_AVAILABLE);
        assert_eq!(can_sleep("disks", "disk"), NOT_AVAILABLE);
        assert_eq!(can_sleep("mem", "mem"), YES);
        assert_eq!(can_sleep("freeze\tmem\ndisk", "disk"), YES);
    }

    /// `Ping` is answered on any path (it is the connection that is pinged,
    /// not the object), and a call on another path is `NoSuchObject` rather
    /// than `NoSuchMethod`: a caller that walks the tree has to be able to
    /// tell the two apart.
    #[test]
    fn calls_are_classified_by_path_then_member() {
        assert_eq!(classify("/anything", None, Some("Ping")), Call::Ping);
        assert_eq!(
            classify("/org/freedesktop/login1/nada", None, Some("Lock")),
            Call::NoSuchObject
        );
        assert_eq!(classify(PATH, None, Some("Suspend")), Call::NoSuchMethod);
        assert_eq!(classify(PATH, None, Some("Inhibit")), Call::Inhibit);
        assert_eq!(classify(PATH, Some(IFACE), Some("Inhibit")), Call::Inhibit);
        assert_eq!(
            classify(PATH, Some("org.freedesktop.DBus.Properties"), Some("Get")),
            Call::PropertiesGet(Object::Manager)
        );
        assert_eq!(
            classify(PATH, None, Some("CanSuspendThenHibernate")),
            Call::Can(Capability::SuspendThenHibernate)
        );
        assert_eq!(classify(PATH, None, None), Call::NoSuchMethod);
    }

    /// Every method and signal the XML promises has to be one this service
    /// answers, or a caller that introspects first is told a lie.
    #[test]
    fn the_introspection_promises_only_what_is_served() {
        let xml = introspection(&Object::Manager, &demo());
        for member in [
            "Inhibit",
            "ListInhibitors",
            "CanPowerOff",
            "CanReboot",
            "CanHalt",
            "CanSuspend",
            "CanHibernate",
            "CanHybridSleep",
            "CanSuspendThenHibernate",
            "PowerOff",
            "Reboot",
            "Halt",
        ] {
            assert!(
                xml.contains(&format!("name=\"{member}\"")),
                "{member} no esta en el XML"
            );
            assert_ne!(
                classify(PATH, Some(IFACE), Some(member)),
                Call::NoSuchMethod,
                "el XML promete {member} y classify no lo conoce"
            );
        }
        // `Inhibit` answers a DESCRIPTOR. The whole point of the method is the
        // `h`: an `u` there would hand upower a number where it expects a lock.
        assert!(xml.contains("name=\"fd\" type=\"h\" direction=\"out\""));
        assert!(xml.contains("type=\"a(ssssuu)\""));
        // The DTD line and the braces of `a{sv}` survive the `format!`.
        assert!(xml.contains("<!DOCTYPE node PUBLIC"));
        assert!(xml.contains("type=\"a{sv}\""));
        assert!(!xml.contains("{{"), "braces escapadas sin desescapar");
    }

    /// `ListInhibitors` of nothing is an EMPTY array of the right type, not an
    /// empty body: a caller reads `a(ssssuu)` and an absent argument is a
    /// parse error on its side.
    #[test]
    fn listing_no_inhibitors_still_carries_the_element_type() {
        let Arg::Array(sig, items) = inhibitor_rows(&[]) else {
            panic!("ListInhibitors no devolvio un array");
        };
        assert_eq!(sig, "(ssssuu)");
        assert!(items.is_empty());
    }

    /// A row carries the colon-joined `what`, not the list: the wire type is
    /// four strings and two numbers.
    #[test]
    fn a_row_is_four_strings_and_two_numbers() {
        let lock = Inhibitor {
            what: parse_what("shutdown:sleep").unwrap(),
            who: "xfce4-session".into(),
            why: "Saving".into(),
            mode: Mode::Block,
            uid: 0,
            pid: 42,
        };
        assert_eq!(
            lock.row(),
            Arg::Struct(vec![
                Arg::Str("shutdown:sleep".into()),
                Arg::Str("xfce4-session".into()),
                Arg::Str("Saving".into()),
                Arg::Str("block".into()),
                Arg::U32(0),
                Arg::U32(42),
            ])
        );
    }

    /// `Get` and `GetAll` answer out of ONE table, so a property that moves
    /// cannot answer one way to a `Get` and another inside a `GetAll`.
    #[test]
    fn get_and_getall_answer_out_of_the_same_table() {
        let lock = Inhibitor {
            what: parse_what("shutdown").unwrap(),
            who: "w".into(),
            why: "y".into(),
            mode: Mode::Block,
            uid: 0,
            pid: 1,
        };
        let s = demo();
        let m = Object::Manager;
        let one = std::slice::from_ref(&lock);
        let all = properties(&m, one, "mem", &s).unwrap();
        for (k, v) in &all {
            assert_eq!(property(&m, k, one, "mem", &s).as_ref(), Some(v), "{k}");
        }
        assert_eq!(
            property(&m, "BlockInhibited", one, "mem", &s),
            Some(Arg::Str("shutdown".into()))
        );
        assert_eq!(property(&m, "NoSuchProperty", &[], "", &s), None);
    }
}
