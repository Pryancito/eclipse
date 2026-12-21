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
/// An EMPTY `what` is accepted and means "nothing", exactly as logind takes
/// it: `gdbus call ... Inhibit "" ...` is a lock that holds nothing off but is
/// still a lock, and refusing it would break a caller that builds the string
/// from an empty list of its own.
pub fn parse_what(text: &str) -> Result<Vec<String>, Failure> {
    let mut seen: Vec<&str> = Vec::new();
    for part in text.split(':') {
        if part.is_empty() {
            continue;
        }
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
    if held >= MAX_INHIBITORS {
        return Err(Failure {
            name: "org.freedesktop.login1.OperationInProgress".to_string(),
            text: format!("Too many inhibitors held ({MAX_INHIBITORS})"),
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

/// What a method call on this service is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    Inhibit,
    ListInhibitors,
    /// A `Can…` method, with the word it answers about.
    Can(Capability),
    /// `PowerOff(b)` / `Reboot(b)`: accepted and answered, not yet wired.
    Action(&'static str),
    PropertiesGet,
    PropertiesGetAll,
    Introspect,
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
pub fn classify(path: &str, iface: Option<&str>, member: Option<&str>) -> Call {
    let Some(member) = member else {
        return Call::NoSuchMethod;
    };
    if member == "Ping" && matches!(iface, None | Some("org.freedesktop.DBus.Peer")) {
        return Call::Ping;
    }
    if path != PATH {
        return Call::NoSuchObject;
    }
    match (iface, member) {
        (None | Some("org.freedesktop.DBus.Introspectable"), "Introspect") => Call::Introspect,
        (Some("org.freedesktop.DBus.Properties"), "Get") => Call::PropertiesGet,
        (Some("org.freedesktop.DBus.Properties"), "GetAll") => Call::PropertiesGetAll,
        (None | Some(IFACE), "Inhibit") => Call::Inhibit,
        (None | Some(IFACE), "ListInhibitors") => Call::ListInhibitors,
        (None | Some(IFACE), "CanPowerOff") => Call::Can(Capability::PowerOff),
        (None | Some(IFACE), "CanReboot") => Call::Can(Capability::Reboot),
        (None | Some(IFACE), "CanHalt") => Call::Can(Capability::Halt),
        (None | Some(IFACE), "CanSuspend") => Call::Can(Capability::Suspend),
        (None | Some(IFACE), "CanHibernate") => Call::Can(Capability::Hibernate),
        (None | Some(IFACE), "CanHybridSleep") => Call::Can(Capability::HybridSleep),
        (None | Some(IFACE), "CanSuspendThenHibernate") => {
            Call::Can(Capability::SuspendThenHibernate)
        }
        (None | Some(IFACE), "PowerOff") => Call::Action("PowerOff"),
        (None | Some(IFACE), "Reboot") => Call::Action("Reboot"),
        (None | Some(IFACE), "Halt") => Call::Action("Halt"),
        _ => Call::NoSuchMethod,
    }
}

/// Every property of the manager this service answers, in the order
/// `GetAll` returns them.
pub fn properties(locks: &[Inhibitor], states: &str) -> Vec<(String, Arg)> {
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

/// One property by name, for `org.freedesktop.DBus.Properties.Get`.
pub fn property(name: &str, locks: &[Inhibitor], states: &str) -> Option<Arg> {
    properties(locks, states)
        .into_iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v)
}

/// The introspection XML of the manager object. Only what this service
/// actually answers is listed: a caller that trusts the XML and then gets
/// `UnknownMethod` is worse off than one that was told the truth.
pub fn introspection() -> String {
    format!(
        "<!DOCTYPE node PUBLIC \"-//freedesktop//DTD D-BUS Object Introspection 1.0//EN\" \
         \"http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd\">\n<node>\n  \
         <interface name=\"org.freedesktop.DBus.Introspectable\">\n    \
         <method name=\"Introspect\"><arg name=\"xml\" type=\"s\" direction=\"out\"/></method>\n  \
         </interface>\n  \
         <interface name=\"org.freedesktop.DBus.Properties\">\n    \
         <method name=\"Get\"><arg name=\"interface\" type=\"s\" direction=\"in\"/>\
         <arg name=\"property\" type=\"s\" direction=\"in\"/>\
         <arg name=\"value\" type=\"v\" direction=\"out\"/></method>\n    \
         <method name=\"GetAll\"><arg name=\"interface\" type=\"s\" direction=\"in\"/>\
         <arg name=\"properties\" type=\"a{{sv}}\" direction=\"out\"/></method>\n    \
         <signal name=\"PropertiesChanged\"><arg name=\"interface\" type=\"s\"/>\
         <arg name=\"changed\" type=\"a{{sv}}\"/><arg name=\"invalidated\" type=\"as\"/></signal>\n  \
         </interface>\n  <interface name=\"{IFACE}\">\n    \
         <method name=\"Inhibit\"><arg name=\"what\" type=\"s\" direction=\"in\"/>\
         <arg name=\"who\" type=\"s\" direction=\"in\"/>\
         <arg name=\"why\" type=\"s\" direction=\"in\"/>\
         <arg name=\"mode\" type=\"s\" direction=\"in\"/>\
         <arg name=\"fd\" type=\"h\" direction=\"out\"/></method>\n    \
         <method name=\"ListInhibitors\">\
         <arg name=\"inhibitors\" type=\"a(ssssuu)\" direction=\"out\"/></method>\n    \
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
         <property name=\"BlockInhibited\" type=\"s\" access=\"read\"/>\n    \
         <property name=\"DelayInhibited\" type=\"s\" access=\"read\"/>\n    \
         <property name=\"PreparingForSleep\" type=\"b\" access=\"read\"/>\n    \
         <property name=\"PreparingForShutdown\" type=\"b\" access=\"read\"/>\n  \
         </interface>\n</node>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(inhibited(&[lock.clone()], Mode::Delay), "sleep");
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
        assert_eq!(parse_what("").unwrap(), Vec::<String>::new());
        assert_eq!(parse_what(":::").unwrap(), Vec::<String>::new());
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
        assert!(over.text.contains("Too many"), "{}", over.text);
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
            classify("/org/freedesktop/login1/session/_30", None, Some("Lock")),
            Call::NoSuchObject
        );
        assert_eq!(classify(PATH, None, Some("Suspend")), Call::NoSuchMethod);
        assert_eq!(classify(PATH, None, Some("Inhibit")), Call::Inhibit);
        assert_eq!(classify(PATH, Some(IFACE), Some("Inhibit")), Call::Inhibit);
        assert_eq!(
            classify(PATH, Some("org.freedesktop.DBus.Properties"), Some("Get")),
            Call::PropertiesGet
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
        let xml = introspection();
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
        let all = properties(&[lock.clone()], "mem");
        for (k, v) in &all {
            assert_eq!(property(k, &[lock.clone()], "mem").as_ref(), Some(v), "{k}");
        }
        assert_eq!(
            property("BlockInhibited", &[lock], "mem"),
            Some(Arg::Str("shutdown".into()))
        );
        assert_eq!(property("NoSuchProperty", &[], ""), None);
    }
}
