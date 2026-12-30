//! `core_pattern`: what a core dump is written to (`coredump_parse` and
//! `check_coredump_socket` of `fs/coredump.c`).
//!
//! Three shapes, told apart by the first byte:
//!
//! - a file name (the default, `core`), with `%` specifiers expanded;
//! - `|helper args...`: a program the kernel starts with the dump on its
//!   standard input, its argument vector split on white space BEFORE the
//!   specifiers are expanded, so a `%e` with spaces in it stays one word;
//! - `@/path`, an `AF_UNIX` stream socket the kernel connects to on the dying
//!   process's behalf, and `@@/path`, the same socket spoken to with the
//!   request/acknowledge protocol of [`super::proto`] first.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// `CORENAME_MAX_SIZE`: the sysctl keeps at most 127 bytes of a pattern.
pub const CORENAME_MAX_SIZE: usize = 128;

/// `UNIX_PATH_MAX`: a socket path must leave room for its terminating NUL.
pub const UNIX_PATH_MAX: usize = 108;

/// `COREDUMP_PIDFD_NUMBER`: the descriptor `%F` names in the helper.
pub const COREDUMP_PIDFD_NUMBER: usize = 3;

/// What the pattern says, expanded for one dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Corename {
    /// Write the dump to this file.
    File(String),
    /// Start this program (`argv[0]` is the path) with the dump on stdin.
    /// `pidfd` is whether `%F` asked for a pidfd of the dying process at
    /// descriptor [`COREDUMP_PIDFD_NUMBER`].
    Pipe { argv: Vec<String>, pidfd: bool },
    /// Connect to this socket; `request` for the `@@` protocol.
    Socket { path: String, request: bool },
}

/// Everything a `%` specifier can ask about the dying process.
#[derive(Debug, Clone, Default)]
pub struct Specifiers<'a> {
    /// `%p`: the thread-group id as its own pid namespace sees it.
    pub tgid: u64,
    /// `%P`: the thread-group id in the initial namespace.
    pub global_tgid: u64,
    /// `%i`: the dumping thread's id, as its namespace sees it.
    pub tid: u64,
    /// `%I`: the dumping thread's id in the initial namespace.
    pub global_tid: u64,
    /// `%u`, `%g`: the real ids.
    pub uid: u32,
    pub gid: u32,
    /// `%d`: the dumpable mode the dump runs under.
    pub dumpable: u8,
    /// `%s`: the signal that killed it.
    pub signo: i32,
    /// `%t`: seconds since the epoch.
    pub time: i64,
    /// `%h`: the host name.
    pub hostname: &'a str,
    /// `%e`: the command name (`comm`).
    pub comm: &'a str,
    /// `%E`, `%f`: the executable's path, when it is known.
    pub exe: Option<&'a str>,
    /// `%c`: `RLIMIT_CORE`'s soft limit (`RLIM_INFINITY` is all ones).
    pub core_limit: u64,
    /// `%C`: the CPU the task ran on.
    pub cpu: usize,
    /// `core_uses_pid`: append `.%p` to a file name without a `%p`.
    pub uses_pid: bool,
}

/// `cn_esc_printf`: a piece of the name the process chose (its `comm`, its
/// executable, the host name) must not walk the dump elsewhere. Every `/`
/// becomes `!`, a piece that is exactly `.` or `..` has its first byte made
/// `!`, and an empty piece is `!` -- an empty one could make a `//` that moves
/// the dump a directory up.
fn push_escaped(out: &mut String, piece: &str) {
    let start = out.len();
    out.push_str(piece);
    let added = &out[start..];
    if added == "." || added == ".." {
        out.replace_range(start..start + 1, "!");
    }
    if out.len() == start {
        out.push('!');
    }
    // SAFETY-free: `/` and `!` are both one ASCII byte, so the swap keeps
    // the string valid UTF-8 and the length the same.
    let tail: String = out[start..]
        .chars()
        .map(|c| if c == '/' { '!' } else { c })
        .collect();
    out.truncate(start);
    out.push_str(&tail);
}

/// `name_contains_dotdot`: `..` as a whole component of `path`.
pub fn contains_dotdot(path: &str) -> bool {
    path.split('/').any(|c| c == "..")
}

/// `check_coredump_socket`, the half of the check the sysctl write makes:
/// `@` must be followed by an absolute path, or by `@` and an absolute path,
/// shorter than [`UNIX_PATH_MAX`] and without a `..` in it. Any other
/// pattern passes. (`initial_mnt_ns` is whether the writer lives in the
/// initial mount namespace, the only one a coredump socket is looked up in.)
pub fn check_socket_pattern(pattern: &str, initial_mnt_ns: bool) -> bool {
    let Some(rest) = pattern.strip_prefix('@') else {
        return true;
    };
    if !initial_mnt_ns {
        return false;
    }
    let path = match rest.strip_prefix('@') {
        Some(p) => p,
        None => rest,
    };
    if !path.starts_with('/') {
        return false;
    }
    if path.len() >= UNIX_PATH_MAX {
        return false;
    }
    !contains_dotdot(pattern)
}

/// The bytes of a written pattern the sysctl keeps (`proc_dostring`): up to
/// the first newline or NUL, and at most `CORENAME_MAX_SIZE - 1` of them.
pub fn stored_pattern(written: &[u8]) -> &[u8] {
    let end = written
        .iter()
        .position(|&b| b == b'\n' || b == 0)
        .unwrap_or(written.len());
    &written[..end.min(CORENAME_MAX_SIZE - 1)]
}

/// `coredump_parse`: expand `pattern` for one dump. `None` where Linux gives
/// up on the dump ("format_corename failed"): a `|` or `@` with nothing
/// after it, or a socket path that is relative, has a space or a `..` in it,
/// or is too long.
pub fn parse(pattern: &str, s: &Specifiers<'_>) -> Option<Corename> {
    let bytes = pattern.as_bytes();
    match bytes.first() {
        Some(b'@') => {
            let (path, request) = match pattern[1..].strip_prefix('@') {
                Some(p) => (p, true),
                None => (&pattern[1..], false),
            };
            if path.is_empty() || !path.starts_with('/') {
                return None;
            }
            // Spaces are kept for options a later kernel may add.
            if path.contains(' ') || contains_dotdot(path) || path.len() >= UNIX_PATH_MAX {
                return None;
            }
            Some(Corename::Socket {
                path: String::from(path),
                request,
            })
        }
        Some(b'|') => {
            let body = &pattern[1..];
            if body.is_empty() {
                return None;
            }
            let mut argv: Vec<String> = Vec::new();
            let mut pidfd = false;
            let mut cur = String::new();
            let mut started = false;
            let mut was_space = false;
            let mut chars = body.chars().peekable();
            while let Some(c) = chars.next() {
                if c.is_ascii_whitespace() {
                    if started {
                        was_space = true;
                    }
                    continue;
                }
                if was_space {
                    was_space = false;
                    argv.push(core::mem::take(&mut cur));
                }
                started = true;
                if c != '%' {
                    cur.push(c);
                    continue;
                }
                match chars.next() {
                    None => break,
                    Some(spec) => {
                        if spec == 'F' {
                            pidfd = true;
                        }
                        expand(&mut cur, spec, s, true);
                    }
                }
            }
            argv.push(cur);
            // A body of nothing but spaces leaves an empty program name.
            if argv[0].is_empty() {
                return None;
            }
            Some(Corename::Pipe { argv, pidfd })
        }
        _ => {
            let mut out = String::new();
            let mut pid_in_pattern = false;
            let mut chars = pattern.chars();
            while let Some(c) = chars.next() {
                if c != '%' {
                    out.push(c);
                    continue;
                }
                match chars.next() {
                    None => break,
                    Some(spec) => {
                        if spec == 'p' {
                            pid_in_pattern = true;
                        }
                        expand(&mut out, spec, s, false);
                    }
                }
            }
            if !pid_in_pattern && s.uses_pid {
                let _ = write!(out, ".{}", s.tgid);
            }
            Some(Corename::File(out))
        }
    }
}

/// One `%` specifier. An unknown one expands to nothing, as Linux's does.
fn expand(out: &mut String, spec: char, s: &Specifiers<'_>, pipe: bool) {
    let _ = match spec {
        '%' => write!(out, "%"),
        'p' => write!(out, "{}", s.tgid),
        'P' => write!(out, "{}", s.global_tgid),
        'i' => write!(out, "{}", s.tid),
        'I' => write!(out, "{}", s.global_tid),
        'u' => write!(out, "{}", s.uid),
        'g' => write!(out, "{}", s.gid),
        'd' => write!(out, "{}", s.dumpable),
        's' => write!(out, "{}", s.signo),
        't' => write!(out, "{}", s.time),
        'c' => write!(out, "{}", s.core_limit),
        'C' => write!(out, "{}", s.cpu),
        'h' => {
            push_escaped(out, s.hostname);
            Ok(())
        }
        'e' => {
            push_escaped(out, s.comm);
            Ok(())
        }
        'f' | 'E' => {
            match s.exe {
                Some(path) => {
                    let piece = if spec == 'f' {
                        path.rsplit('/').next().unwrap_or(path)
                    } else {
                        path
                    };
                    push_escaped(out, piece);
                }
                None => {
                    let mut unknown = String::from(s.comm);
                    unknown.push_str(" (path unknown)");
                    push_escaped(out, &unknown);
                }
            }
            Ok(())
        }
        // The pidfd only exists for a helper the kernel starts.
        'F' if pipe => write!(out, "{}", COREDUMP_PIDFD_NUMBER),
        _ => Ok(()),
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn spec() -> Specifiers<'static> {
        Specifiers {
            tgid: 42,
            global_tgid: 4242,
            tid: 43,
            global_tid: 4343,
            uid: 1000,
            gid: 100,
            dumpable: 1,
            signo: 11,
            time: 1_700_000_000,
            hostname: "box",
            comm: "a b/c",
            exe: Some("/usr/bin/my prog"),
            core_limit: u64::MAX,
            cpu: 3,
            uses_pid: false,
        }
    }

    #[test]
    fn a_file_pattern_expands_every_specifier() {
        let got = parse("core.%p.%P.%i.%I.%u.%g.%d.%s.%t.%c.%C.%%.%h", &spec());
        assert_eq!(
            got,
            Some(Corename::File(String::from(
                "core.42.4242.43.4343.1000.100.1.11.1700000000.18446744073709551615.3.%.box"
            )))
        );
    }

    #[test]
    fn names_the_process_chose_cannot_walk_the_dump_elsewhere() {
        let mut s = spec();
        assert_eq!(
            parse("/tmp/%e", &s),
            Some(Corename::File("/tmp/a b!c".into()))
        );
        s.comm = "..";
        assert_eq!(parse("/tmp/%e", &s), Some(Corename::File("/tmp/!.".into())));
        s.comm = ".";
        assert_eq!(parse("/tmp/%e", &s), Some(Corename::File("/tmp/!".into())));
        s.comm = "";
        assert_eq!(
            parse("/tmp/%e/x", &s),
            Some(Corename::File("/tmp/!/x".into()))
        );
        assert_eq!(
            parse("%E", &spec()),
            Some(Corename::File("!usr!bin!my prog".into()))
        );
        assert_eq!(parse("%f", &spec()), Some(Corename::File("my prog".into())));
    }

    #[test]
    fn core_uses_pid_appends_the_pid_only_when_the_pattern_has_none() {
        let mut s = spec();
        s.uses_pid = true;
        assert_eq!(parse("core", &s), Some(Corename::File("core.42".into())));
        assert_eq!(parse("core.%p", &s), Some(Corename::File("core.42".into())));
        assert_eq!(
            parse("|/bin/h", &s),
            Some(Corename::Pipe {
                argv: vec!["/bin/h".into()],
                pidfd: false
            })
        );
    }

    #[test]
    fn a_trailing_lone_percent_is_dropped_and_unknown_ones_are_nothing() {
        assert_eq!(parse("core%", &spec()), Some(Corename::File("core".into())));
        assert_eq!(
            parse("co%zre", &spec()),
            Some(Corename::File("core".into()))
        );
    }

    #[test]
    fn a_pipe_splits_its_words_before_expanding() {
        let got = parse("|/usr/bin/helper  %p %e %F", &spec());
        assert_eq!(
            got,
            Some(Corename::Pipe {
                argv: vec![
                    "/usr/bin/helper".into(),
                    "42".into(),
                    "a b!c".into(),
                    "3".into()
                ],
                pidfd: true
            })
        );
        assert_eq!(parse("|", &spec()), None);
        assert_eq!(parse("|   ", &spec()), None);
        // `%F` names nothing outside a pipe.
        assert_eq!(
            parse("core.%F", &spec()),
            Some(Corename::File("core.".into()))
        );
    }

    #[test]
    fn a_socket_pattern_names_an_absolute_path() {
        assert_eq!(
            parse("@/tmp/s", &spec()),
            Some(Corename::Socket {
                path: "/tmp/s".into(),
                request: false
            })
        );
        assert_eq!(
            parse("@@/tmp/s", &spec()),
            Some(Corename::Socket {
                path: "/tmp/s".into(),
                request: true
            })
        );
        for bad in ["@", "@@", "@tmp/s", "@/tmp/a b", "@/tmp/../s", "@@@/tmp/s"] {
            assert_eq!(parse(bad, &spec()), None, "{}", bad);
        }
        let long = alloc::format!("@/{}", "x".repeat(UNIX_PATH_MAX));
        assert_eq!(parse(&long, &spec()), None);
    }

    /// `socket_invalid_paths` of the kselftest, and the paths it must keep.
    #[test]
    fn the_sysctl_refuses_what_could_never_be_a_coredump_socket() {
        for bad in [
            "@ /tmp/coredump.socket",
            "@/tmp/../coredump.socket",
            "@../coredump.socket",
            "@/tmp/coredump.socket/..",
            "@..",
            "@@ /tmp/coredump.socket",
            "@@/tmp/../coredump.socket",
            "@@../coredump.socket",
            "@@/tmp/coredump.socket/..",
            "@@..",
            "@@@/tmp/coredump.socket",
        ] {
            assert!(!check_socket_pattern(bad, true), "{}", bad);
        }
        for good in [
            "@/tmp/coredump.socket",
            "@@/tmp/coredump.socket",
            "core",
            "|/x ..",
            "/a/../b",
        ] {
            assert!(check_socket_pattern(good, true), "{}", good);
        }
        assert!(!check_socket_pattern("@/tmp/s", false));
        assert!(check_socket_pattern("core", false));
    }

    #[test]
    fn the_sysctl_keeps_up_to_the_first_newline_and_127_bytes() {
        assert_eq!(stored_pattern(b"core\n"), b"core");
        assert_eq!(stored_pattern(b"a\0b"), b"a");
        assert_eq!(stored_pattern(&[b'x'; 300]).len(), 127);
    }
}
