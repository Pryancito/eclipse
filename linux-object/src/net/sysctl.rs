//! `/proc/sys/net`: the network's knobs, as Linux names them, with
//! Linux's defaults and ranges (`net/ipv4/sysctl_net_ipv4.c`,
//! `net/core/sysctl_net_core.c`). `fs::procfs` shows them; the stack and
//! the kernel's sockets read them with [`get`] and [`int`].
//!
//! A write out of a knob's range is `EINVAL` and changes nothing, as on
//! Linux. Knobs whose meaning the stack does not have yet keep what they
//! are given, so that a program that sets one and reads it back sees what
//! it set.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use lock::Mutex;

/// What a knob holds, and what a write to it may say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// One whole number, from `.0` to `.1`.
    Int(i64, i64),
    /// `.0` whole numbers, each from `.1` to `.2`, shown apart by tabs.
    Ints(usize, i64, i64),
    /// One of these words.
    Choice(&'static [&'static str]),
    /// Any text of one line.
    Text,
    /// Read only.
    Fixed,
}

/// A knob: its directory under `/proc/sys/net`, its name, what it holds
/// at boot, and what may be written to it.
pub struct Knob {
    pub dir: &'static str,
    pub name: &'static str,
    pub default: &'static str,
    pub kind: Kind,
}

const I32: i64 = i32::MAX as i64;
const U32: i64 = u32::MAX as i64;
const BOOL: Kind = Kind::Int(0, 1);
const INT: Kind = Kind::Int(0, I32);
const CONGESTION: &[&str] = &["reno", "cubic"];

const fn k(dir: &'static str, name: &'static str, default: &'static str, kind: Kind) -> Knob {
    Knob {
        dir,
        name,
        default,
        kind,
    }
}

/// Every knob, by directory and then in the order Linux lists them
/// (alphabetical within a directory).
pub static KNOBS: &[Knob] = &[
    k("core", "busy_poll", "0", INT),
    k("core", "busy_read", "0", INT),
    k(
        "core",
        "default_qdisc",
        "pfifo_fast",
        Kind::Choice(&["pfifo_fast", "pfifo", "fq", "fq_codel"]),
    ),
    k("core", "dev_weight", "64", Kind::Int(1, I32)),
    k("core", "message_burst", "10", INT),
    k("core", "message_cost", "5", INT),
    k("core", "netdev_max_backlog", "1000", INT),
    k("core", "optmem_max", "131072", INT),
    k("core", "rmem_default", "212992", Kind::Int(4608, I32)),
    k("core", "rmem_max", "212992", Kind::Int(4608, I32)),
    k("core", "somaxconn", "4096", INT),
    k("core", "wmem_default", "212992", Kind::Int(4608, I32)),
    k("core", "wmem_max", "212992", Kind::Int(4608, I32)),
    k("ipv4", "fwmark_reflect", "0", BOOL),
    k("ipv4", "icmp_echo_ignore_all", "0", BOOL),
    k("ipv4", "icmp_echo_ignore_broadcasts", "1", BOOL),
    k("ipv4", "icmp_ratelimit", "1000", INT),
    k("ipv4", "icmp_ratemask", "6168", INT),
    k("ipv4", "ip_default_ttl", "64", Kind::Int(1, 255)),
    k("ipv4", "ip_early_demux", "1", BOOL),
    k("ipv4", "ip_forward", "0", BOOL),
    k(
        "ipv4",
        "ip_local_port_range",
        "32768\t60999",
        Kind::Ints(2, 1, 65535),
    ),
    k("ipv4", "ip_local_reserved_ports", "", Kind::Text),
    k("ipv4", "ip_no_pmtu_disc", "0", Kind::Int(0, 3)),
    k("ipv4", "ip_nonlocal_bind", "0", BOOL),
    k(
        "ipv4",
        "ip_unprivileged_port_start",
        "1024",
        Kind::Int(0, 65535),
    ),
    k("ipv4", "ping_group_range", "1\t0", Kind::Ints(2, 0, I32)),
    k("ipv4", "tcp_abort_on_overflow", "0", BOOL),
    k("ipv4", "tcp_adv_win_scale", "1", Kind::Int(-31, 31)),
    k(
        "ipv4",
        "tcp_allowed_congestion_control",
        "reno cubic",
        Kind::Text,
    ),
    k("ipv4", "tcp_app_win", "31", Kind::Int(0, 31)),
    k("ipv4", "tcp_autocorking", "1", BOOL),
    k(
        "ipv4",
        "tcp_available_congestion_control",
        "reno cubic",
        Kind::Fixed,
    ),
    k("ipv4", "tcp_base_mss", "1024", INT),
    k("ipv4", "tcp_challenge_ack_limit", "2147483647", INT),
    k(
        "ipv4",
        "tcp_comp_sack_delay_ns",
        "1000000",
        Kind::Int(0, i64::MAX),
    ),
    k("ipv4", "tcp_comp_sack_nr", "44", Kind::Int(0, 255)),
    k(
        "ipv4",
        "tcp_congestion_control",
        "cubic",
        Kind::Choice(CONGESTION),
    ),
    k("ipv4", "tcp_dsack", "1", BOOL),
    k("ipv4", "tcp_early_retrans", "3", Kind::Int(0, 4)),
    k("ipv4", "tcp_ecn", "2", Kind::Int(0, 2)),
    k("ipv4", "tcp_ecn_fallback", "1", BOOL),
    k("ipv4", "tcp_ecn_option", "2", Kind::Int(0, 2)),
    k("ipv4", "tcp_fack", "0", BOOL),
    k("ipv4", "tcp_fastopen", "1", INT),
    k("ipv4", "tcp_fastopen_blackhole_timeout_sec", "0", INT),
    // The most servers whose Fast Open cookies are kept; writing it
    // forgets them all, as `ip tcp_metrics flush` does (what packetdrill's
    // scripts write to start afresh).
    k("ipv4", "tcp_fastopen_cookies", "1024", Kind::Int(0, U32)),
    k(
        "ipv4",
        "tcp_fastopen_key",
        "00000000-00000000-00000000-00000000",
        Kind::Text,
    ),
    k("ipv4", "tcp_fin_timeout", "60", INT),
    k("ipv4", "tcp_frto", "2", Kind::Int(0, 2)),
    k("ipv4", "tcp_invalid_ratelimit", "500", INT),
    k("ipv4", "tcp_keepalive_intvl", "75", Kind::Int(1, 32767)),
    k("ipv4", "tcp_keepalive_probes", "9", Kind::Int(1, 127)),
    k("ipv4", "tcp_keepalive_time", "7200", Kind::Int(1, 32767)),
    k("ipv4", "tcp_limit_output_bytes", "1048576", INT),
    k("ipv4", "tcp_max_orphans", "65536", INT),
    k("ipv4", "tcp_max_syn_backlog", "4096", INT),
    k("ipv4", "tcp_max_tw_buckets", "262144", INT),
    k(
        "ipv4",
        "tcp_mem",
        "92820\t123762\t185640",
        Kind::Ints(3, 0, i64::MAX),
    ),
    k("ipv4", "tcp_min_rtt_wlen", "300", Kind::Int(0, 86400)),
    k("ipv4", "tcp_min_snd_mss", "48", Kind::Int(48, 65535)),
    k("ipv4", "tcp_min_tso_segs", "2", Kind::Int(1, 255)),
    k("ipv4", "tcp_moderate_rcvbuf", "1", BOOL),
    k("ipv4", "tcp_mtu_probe_floor", "48", Kind::Int(48, 65535)),
    k("ipv4", "tcp_mtu_probing", "0", Kind::Int(0, 2)),
    k("ipv4", "tcp_no_metrics_save", "0", BOOL),
    k("ipv4", "tcp_notsent_lowat", "4294967295", Kind::Int(0, U32)),
    k("ipv4", "tcp_orphan_retries", "0", Kind::Int(0, 255)),
    k("ipv4", "tcp_pacing_ca_ratio", "120", Kind::Int(0, 1000)),
    k("ipv4", "tcp_pacing_ss_ratio", "200", Kind::Int(0, 1000)),
    k("ipv4", "tcp_probe_interval", "600", Kind::Int(0, U32)),
    k("ipv4", "tcp_probe_threshold", "8", INT),
    k("ipv4", "tcp_recovery", "1", INT),
    k("ipv4", "tcp_reordering", "3", Kind::Int(1, 300)),
    k("ipv4", "tcp_retries1", "3", Kind::Int(0, 255)),
    k("ipv4", "tcp_retries2", "15", Kind::Int(0, 255)),
    k("ipv4", "tcp_rfc1337", "0", BOOL),
    k(
        "ipv4",
        "tcp_rmem",
        "4096\t131072\t6291456",
        Kind::Ints(3, 1, I32),
    ),
    k("ipv4", "tcp_sack", "1", BOOL),
    k("ipv4", "tcp_slow_start_after_idle", "1", BOOL),
    k("ipv4", "tcp_syn_retries", "6", Kind::Int(1, 127)),
    k("ipv4", "tcp_synack_retries", "5", Kind::Int(0, 255)),
    k("ipv4", "tcp_syncookies", "1", Kind::Int(0, 2)),
    k("ipv4", "tcp_thin_linear_timeouts", "0", BOOL),
    k("ipv4", "tcp_timestamps", "1", Kind::Int(0, 2)),
    k("ipv4", "tcp_tso_win_divisor", "3", Kind::Int(1, 255)),
    k("ipv4", "tcp_tw_reuse", "2", Kind::Int(0, 2)),
    k("ipv4", "tcp_window_scaling", "1", BOOL),
    k(
        "ipv4",
        "tcp_wmem",
        "4096\t16384\t4194304",
        Kind::Ints(3, 1, I32),
    ),
    k("ipv4", "tcp_workaround_signed_windows", "0", BOOL),
    k(
        "ipv4",
        "udp_mem",
        "185640\t247523\t371280",
        Kind::Ints(3, 0, i64::MAX),
    ),
    k("ipv4", "udp_rmem_min", "4096", Kind::Int(1, I32)),
    k("ipv4", "udp_wmem_min", "4096", Kind::Int(1, I32)),
    k("ipv6", "bindv6only", "0", BOOL),
    k("ipv6", "flowlabel_consistency", "1", BOOL),
    k("ipv6", "ip_nonlocal_bind", "0", BOOL),
    // `tcp_cubic`'s module parameters (`/sys/module/tcp_cubic/parameters`),
    // not under `/proc/sys/net`.
    k("tcp_cubic", "beta", "717", Kind::Int(1, 1023)),
    k("tcp_cubic", "bic_scale", "41", Kind::Int(1, I32)),
    k("tcp_cubic", "fast_convergence", "1", INT),
    k("tcp_cubic", "hystart", "1", INT),
    k("tcp_cubic", "hystart_ack_delta_us", "2000", INT),
    k("tcp_cubic", "hystart_detect", "3", Kind::Int(0, 3)),
    k("tcp_cubic", "hystart_low_window", "16", INT),
    k("tcp_cubic", "tcp_friendliness", "1", INT),
];

/// The directories under `/proc/sys/net`, in the order Linux lists them.
pub const DIRS: &[&str] = &["core", "ipv4", "ipv6"];

/// What was written, by place in [`KNOBS`]; a knob not there has its
/// default.
static SET: Mutex<BTreeMap<usize, String>> = Mutex::new(BTreeMap::new());

/// The place of `dir/name` in [`KNOBS`].
pub fn find(dir: &str, name: &str) -> Option<usize> {
    KNOBS.iter().position(|k| k.dir == dir && k.name == name)
}

/// The knobs of `dir`, as places in [`KNOBS`].
pub fn of(dir: &str) -> impl Iterator<Item = usize> + '_ {
    KNOBS
        .iter()
        .enumerate()
        .filter(move |(_, k)| k.dir == dir)
        .map(|(i, _)| i)
}

/// What knob `at` holds now, as its file shows it (no newline).
pub fn value(at: usize) -> String {
    SET.lock()
        .get(&at)
        .cloned()
        .unwrap_or_else(|| KNOBS[at].default.to_string())
}

/// What `dir/name` holds now.
pub fn get(dir: &str, name: &str) -> Option<String> {
    find(dir, name).map(value)
}

/// The number `dir/name` holds now (the first, of a knob of several).
pub fn int(dir: &str, name: &str) -> Option<i64> {
    get(dir, name).and_then(|v| v.split_whitespace().next().and_then(parse_int))
}

/// A whole number as `proc_dointvec` reads one: decimal, `0x` hex or a
/// leading `0` for octal, with a sign.
fn parse_int(word: &str) -> Option<i64> {
    let (minus, digits) = match word.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, word.strip_prefix('+').unwrap_or(word)),
    };
    let n = if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16).ok()?
    } else if digits.len() > 1 && digits.starts_with('0') {
        i64::from_str_radix(&digits[1..], 8).ok()?
    } else {
        digits.parse::<i64>().ok()?
    };
    Some(if minus { -n } else { n })
}

/// Why a write was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Out of range, or not what the knob holds (`EINVAL`).
    Invalid,
    /// A congestion control there is none of (`ENOENT`).
    NoSuch,
    /// A knob nobody writes (`EPERM`).
    ReadOnly,
}

/// Write `text` to knob `at`.
pub fn set(at: usize, text: &str) -> Result<(), Refused> {
    let knob = &KNOBS[at];
    let text = text.trim_end_matches('\n').trim_end_matches('\0');
    let stored = match knob.kind {
        Kind::Fixed => return Err(Refused::ReadOnly),
        Kind::Int(min, max) => {
            let n = parse_int(text.trim()).ok_or(Refused::Invalid)?;
            if n < min || n > max {
                return Err(Refused::Invalid);
            }
            n.to_string()
        }
        Kind::Ints(count, min, max) => {
            let words: Vec<&str> = text.split_whitespace().collect();
            // Fewer than all of them changes those it says.
            if words.is_empty() || words.len() > count {
                return Err(Refused::Invalid);
            }
            let now = value(at);
            let mut all: Vec<String> = now.split_whitespace().map(String::from).collect();
            for (i, w) in words.iter().enumerate() {
                let n = parse_int(w).ok_or(Refused::Invalid)?;
                if n < min || n > max {
                    return Err(Refused::Invalid);
                }
                all[i] = n.to_string();
            }
            all.join("\t")
        }
        Kind::Choice(words) => {
            let word = text.trim();
            if !words.contains(&word) {
                return Err(if knob.name == "tcp_congestion_control" {
                    Refused::NoSuch
                } else {
                    Refused::Invalid
                });
            }
            word.to_string()
        }
        // `proc_tcp_fastopen_key`: four words of hex, and a backup.
        Kind::Text if knob.name == "tcp_fastopen_key" => {
            let key = crate::net::user_stack::fastopen_key_bytes(text).ok_or(Refused::Invalid)?;
            crate::net::user_stack::fastopen_key_text(&key)
        }
        Kind::Text => text.trim().to_string(),
    };
    SET.lock().insert(at, stored);
    Ok(())
}

/// Whether the stack process wants to hear of a write to knob `at`: its
/// TCP's ([`stack_text`]).
pub fn for_stack(at: usize) -> bool {
    let knob = &KNOBS[at];
    (knob.dir == "ipv4" && knob.name.starts_with("tcp_"))
        || knob.dir == "tcp_cubic"
        || (knob.dir == "core" && matches!(knob.name, "rmem_max" | "wmem_max"))
}

/// What the stack process is told of the knobs its TCP reads: one
/// `dir/name=value` line each.
pub fn stack_text() -> String {
    let mut text = String::new();
    for (at, knob) in KNOBS.iter().enumerate() {
        if for_stack(at) {
            text.push_str(knob.dir);
            text.push('/');
            text.push_str(knob.name);
            text.push('=');
            text.push_str(&value(at));
            text.push('\n');
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knobs_read_their_default_and_keep_what_is_written_in_range() {
        let at = find("ipv4", "tcp_reordering").unwrap();
        assert_eq!(value(at), "3");
        assert_eq!(set(at, "0\n"), Err(Refused::Invalid));
        assert_eq!(set(at, "lots"), Err(Refused::Invalid));
        assert_eq!(value(at), "3");
        assert_eq!(set(at, "3\n"), Ok(()));
        let fo = find("ipv4", "tcp_fastopen").unwrap();
        assert_eq!(set(fo, "0x70403"), Ok(()));
        assert_eq!(value(fo), "459779");
        assert_eq!(set(fo, "1"), Ok(()));
    }

    #[test]
    fn a_triple_takes_some_or_all_of_its_numbers() {
        let at = find("ipv4", "ip_local_port_range").unwrap();
        assert_eq!(set(at, "1000 2000"), Ok(()));
        assert_eq!(value(at), "1000\t2000");
        assert_eq!(set(at, "1000 2000 3000"), Err(Refused::Invalid));
        assert_eq!(set(at, "32768\t60999"), Ok(()));
        assert_eq!(int("ipv4", "ip_local_port_range"), Some(32768));
    }

    #[test]
    fn congestion_control_is_one_there_is() {
        let at = find("ipv4", "tcp_congestion_control").unwrap();
        assert_eq!(set(at, "bbr"), Err(Refused::NoSuch));
        assert_eq!(set(at, "reno"), Ok(()));
        assert_eq!(value(at), "reno");
        assert_eq!(set(at, "cubic"), Ok(()));
        let fixed = find("ipv4", "tcp_available_congestion_control").unwrap();
        assert_eq!(set(fixed, "x"), Err(Refused::ReadOnly));
    }
}
