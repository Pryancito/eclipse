//! Settings that survive a reboot: the switches changed while the system ran.
//!
//! Everything hunter holds in lists already has a file the kernel reads back
//! at boot (`/etc/hunter/{whitelist,blacklist,hashes,firewall,ports,keys}`,
//! `/var/lib/hunter/learned`), and the clients write to those files as they
//! change the lists. The switches did not: a `mode exec enforce` from the
//! shield menu, `learning off` from lunarhunter or `hunterctl media-lock on`
//! changed the running kernel only, and the next boot was back to
//! `policy.conf` and the built-in defaults, without a word. Unless the person
//! remembered lunarhunter's "save as boot policy" button, every session
//! started from scratch.
//!
//! The kernel still never writes the filesystem. Instead:
//!
//! 1. At boot, once `policy.conf` has been applied, [`mark_baseline`] notes
//!    where every switch stands: the stance the operator *wrote*.
//! 2. `/proc/hunter` shows, in its `settings` section, the switches that now
//!    stand elsewhere ([`changed`]): the stance the person *chose since*,
//!    already spelled in the control language.
//! 3. hunterd copies that section to `/var/lib/hunter/settings` whenever it
//!    changes (see `hunterctl daemon`).
//! 4. The next boot hands the file to [`restore`] right after `policy.conf`,
//!    so a choice made live outlasts the reboot.
//!
//! Only what differs from the baseline goes to disk, and not the whole
//! stance, so that `policy.conf` stays the place to edit: a switch nobody
//! touched live follows whatever the file says at the next boot, and a switch
//! put back to the file's value drops out of the saved settings by itself.
//!
//! [`restore`] takes switches and nothing else. A list entry (`trust`,
//! `deny`, a firewall rule, ...) has its own file, and `seal` is
//! deliberately not carried over: a latch the person engaged live, saved and
//! replayed at every boot, could only be undone by editing a root file from a
//! rescue system. `policy.conf` is where a permanent seal belongs.

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use lazy_static::lazy_static;
use lock::Mutex;

use crate::control::{self, Directive, ParseError};
use crate::event_log::{record, Severity};
use crate::firewall::{self, NetDirective};
use crate::{behavior, feed, heuristics, integrity, media, policy};

/// Where hunterd keeps the settings and the kernel reads them back.
pub const SETTINGS_FILE: &str = "/var/lib/hunter/settings";

lazy_static! {
    /// The stance once the boot policy was applied; `None` before then.
    static ref BASELINE: Mutex<Option<Vec<String>>> = Mutex::new(None);
}

fn onoff(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// Every switch as it stands now, one control-language line each, always in
/// the same order. A line names its switch by everything but its last word.
pub fn current() -> Vec<String> {
    let modes = [
        ("syscall", policy::syscall_mode()),
        ("wx", policy::wx_mode()),
        ("exec", policy::exec_mode()),
        ("anomaly", policy::anomaly_mode()),
        ("integrity", policy::integrity_mode()),
        ("av", policy::av_mode()),
        ("net", firewall::net_mode()),
        ("behavior", behavior::mode()),
    ];
    let mut out: Vec<String> = modes
        .iter()
        .map(|(d, m)| format!("mode {} {}", d, m.as_str()))
        .collect();
    out.push(format!(
        "learning {}",
        onoff(policy::exec_learning_enabled())
    ));
    out.push(format!(
        "anomaly-detection {}",
        onoff(heuristics::anomaly_detection_enabled())
    ));
    out.push(format!(
        "privileged-deny {}",
        onoff(heuristics::privileged_deny_enabled())
    ));
    out.push(format!("require-hash {}", onoff(integrity::require_hash())));
    out.push(format!("media-scan {}", onoff(media::auto_scan())));
    out.push(format!("media-lock {}", onoff(media::lock_enabled())));
    out.push(format!(
        "require-signed-feeds {}",
        onoff(feed::require_signed())
    ));
    out.push(format!("net timeout {}", firewall::ask_timeout_secs()));
    out
}

/// Notes the boot stance. The kernel's loader calls it once `policy.conf` is
/// in; calling it again moves the baseline (the tests do).
pub fn mark_baseline() {
    *BASELINE.lock() = Some(current());
}

/// The switches that stand elsewhere than at boot. Before any baseline was
/// marked (a kernel whose loader never ran) that is every one of them: there
/// is no boot stance to leave out.
pub fn changed() -> Vec<String> {
    let base = BASELINE.lock();
    current()
        .into_iter()
        .filter(|l| base.as_ref().map_or(true, |b| !b.contains(l)))
        .collect()
}

/// The `settings` section of `/proc/hunter`: a header that is always there
/// (so hunterd can tell "nothing changed" from a kernel without this
/// section), then one indented directive per changed switch.
pub fn render() -> String {
    let lines = changed();
    let mut out = format!("settings ({}):\n", lines.len());
    for l in &lines {
        out.push_str("  ");
        out.push_str(l);
        out.push('\n');
    }
    out
}

/// Whether a directive is a switch this file may carry.
fn is_switch(d: &Directive) -> bool {
    matches!(
        d,
        Directive::Mode(..)
            | Directive::Learning(_)
            | Directive::AnomalyDetection(_)
            | Directive::PrivilegedDeny(_)
            | Directive::RequireHash(_)
            | Directive::MediaScan(_)
            | Directive::MediaLock(_)
            | Directive::RequireSignedFeeds(_)
            | Directive::Net(NetDirective::Timeout(_))
    )
}

/// Applies a saved settings file, all or nothing like any script. A line
/// that is not a switch rejects the file (it was not hunterd that wrote it).
/// Switches already where the file puts them are skipped, so the usual boot,
/// with nothing changed live, records nothing; the rest go through the
/// ordinary setters, seal and all. Answers how many were applied.
pub fn restore(text: &str, origin: &str) -> Result<usize, ParseError> {
    let reject = |e: ParseError| {
        record(
            0,
            Severity::Critical,
            "CONTROL",
            "REJECTED",
            format!(
                "{}: line {}: {}; nothing applied",
                origin, e.line, e.message
            ),
        );
        e
    };
    let mut saved = Vec::new();
    for (i, line) in text.lines().enumerate() {
        match control::parse_line(line) {
            Ok(None) => {}
            Ok(Some(d)) if is_switch(&d) => saved.push(d),
            Ok(Some(_)) => {
                return Err(reject(ParseError {
                    line: i + 1,
                    message: format!("'{}' is not a setting", line.trim()),
                }))
            }
            Err(message) => {
                return Err(reject(ParseError {
                    line: i + 1,
                    message,
                }))
            }
        }
    }
    let now: Vec<Directive> = current()
        .iter()
        .filter_map(|l| control::parse_line(l).ok().flatten())
        .collect();
    saved.retain(|d| !now.contains(d));
    if saved.is_empty() {
        return Ok(0);
    }
    record(
        0,
        Severity::Notice,
        "CONTROL",
        "CONFIG",
        format!("{}: restoring {} setting(s)", origin, saved.len()),
    );
    for d in &saved {
        control::apply(d);
    }
    Ok(saved.len())
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *BASELINE.lock() = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Mode;
    use crate::test_globals;

    fn reset() {
        policy::reset_for_test();
        behavior::reset_for_test();
        media::reset_for_test();
        feed::reset_for_test();
        firewall::reset_for_test();
        heuristics::set_anomaly_detection(false);
        heuristics::set_privileged_deny(false);
        crate::event_log::reset_for_test();
        reset_for_test();
    }

    /// Every line `current` writes is one `restore` takes back: a switch
    /// added to one and not the other would be saved and then refused.
    #[test]
    fn current_round_trips() {
        let _g = test_globals::lock();
        reset();
        let text = current().join("\n");
        for l in text.lines() {
            let d = control::parse_line(l).unwrap().unwrap();
            assert!(is_switch(&d), "{l}");
        }
        assert_eq!(restore(&text, "test"), Ok(0));
    }

    #[test]
    fn only_changes_since_the_baseline_are_shown() {
        let _g = test_globals::lock();
        reset();
        mark_baseline();
        assert!(changed().is_empty());
        assert_eq!(render(), "settings (0):\n");

        policy::set_exec_mode(Mode::Enforce);
        media::set_lock(true);
        assert_eq!(changed(), ["mode exec enforce", "media-lock on"]);
        assert_eq!(
            render(),
            "settings (2):\n  mode exec enforce\n  media-lock on\n"
        );

        // Back where the boot put it: no longer a change worth keeping.
        media::set_lock(false);
        assert_eq!(changed(), ["mode exec enforce"]);
    }

    #[test]
    fn restore_brings_back_a_saved_stance() {
        let _g = test_globals::lock();
        reset();
        let saved =
            "# kept by hunterd\nmode exec enforce\nlearning on\nmedia-lock on\nnet timeout 45\n";
        assert_eq!(restore(saved, SETTINGS_FILE), Ok(4));
        assert_eq!(policy::exec_mode(), Mode::Enforce);
        assert!(policy::exec_learning_enabled());
        assert!(media::lock_enabled());
        assert_eq!(firewall::ask_timeout_secs(), 45);
        // A second time everything is already there: nothing is applied.
        assert_eq!(restore(saved, SETTINGS_FILE), Ok(0));
    }

    #[test]
    fn restore_takes_switches_only() {
        let _g = test_globals::lock();
        reset();
        for bad in [
            "mode exec enforce\ntrust /tmp/\n",
            "seal\n",
            "net allow /usr/bin/nc\n",
            "canary /home/u/x\n",
        ] {
            let e = restore(bad, SETTINGS_FILE).unwrap_err();
            assert!(e.message.contains("not a setting"), "{bad}: {e:?}");
        }
        // All or nothing: the good line before the bad one was not applied.
        assert_eq!(policy::exec_mode(), Mode::Report);
        assert!(!policy::is_tighten_only());
        assert!(restore("mode exec bogus\n", SETTINGS_FILE).is_err());
    }

    /// The seal still holds over a saved relaxation, and says so.
    #[test]
    fn restore_goes_through_the_seal() {
        let _g = test_globals::lock();
        reset();
        policy::set_exec_mode(Mode::Enforce);
        policy::seal_tighten_only();
        assert_eq!(restore("mode exec report\n", SETTINGS_FILE), Ok(1));
        assert_eq!(policy::exec_mode(), Mode::Enforce);
    }
}
