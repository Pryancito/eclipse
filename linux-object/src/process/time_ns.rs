//! Time namespaces (`CLONE_NEWTIME`, Linux's `kernel/time/namespace.c`).
//!
//! A time namespace moves two clocks of the processes in it: the monotonic
//! clock (`CLOCK_MONOTONIC`, `_RAW`, `_COARSE`) and the boot clock
//! (`CLOCK_BOOTTIME`, `_ALARM`), each by its own offset. Nothing else is
//! moved: the wall clock, `CLOCK_TAI` and the CPU clocks are the machine's
//! everywhere. Containers use it so that a checkpointed program, restored on
//! another machine, sees its monotonic clock carry on where it was.
//!
//! The offsets are written through `/proc/<pid>/timens_offsets`, which is
//! the namespace `pid`'s children are made in (`time_for_children`), and
//! only until a process has entered it: [`TimeNamespace::freeze`] is
//! `timens_commit`'s `frozen_offsets`, after which a write is `EACCES`.
//!
//! Inside the kernel every timer still runs on the machine's monotonic
//! clock. A time the caller gives on its own clock (an absolute
//! `clock_nanosleep`, `timerfd_settime` or `timer_settime`) is turned into
//! the machine's by [`TimeNamespace::to_host`], and every time handed back is
//! turned the other way by [`TimeNamespace::from_host`].

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use lazy_static::lazy_static;

use super::UserNamespace;
use crate::error::{LxError, LxResult};

/// `/proc/<pid>/ns/time` of the machine's (`PROC_TIME_INIT_INO`).
pub const TIME_INIT_INUM: u64 = 0xEFFF_FFFA;

const NSEC_PER_SEC: i64 = 1_000_000_000;

/// `KTIME_SEC_MAX`: the most seconds a 64-bit count of nanoseconds holds.
const KTIME_SEC_MAX: i64 = i64::MAX / NSEC_PER_SEC;

/// The two clocks a time namespace moves.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum TimensClock {
    /// `CLOCK_MONOTONIC`, `CLOCK_MONOTONIC_RAW` and `CLOCK_MONOTONIC_COARSE`.
    Monotonic,
    /// `CLOCK_BOOTTIME` and `CLOCK_BOOTTIME_ALARM`.
    Boottime,
}

impl TimensClock {
    /// The clock of the two that `clockid` reads, or `None` for one that no
    /// time namespace moves (`timens_add_monotonic`, `timens_add_boottime`).
    pub fn of(clockid: usize) -> Option<Self> {
        match clockid {
            1 | 4 | 6 => Some(Self::Monotonic),
            7 | 9 => Some(Self::Boottime),
            _ => None,
        }
    }
}

/// The offsets of a time namespace, in nanoseconds added to the machine's
/// clocks (`struct timens_offsets`).
#[derive(Debug, Copy, Clone, Default, Eq, PartialEq)]
pub struct TimeOffsets {
    pub monotonic_ns: i64,
    pub boottime_ns: i64,
}

impl TimeOffsets {
    fn of(&self, clock: TimensClock) -> i64 {
        match clock {
            TimensClock::Monotonic => self.monotonic_ns,
            TimensClock::Boottime => self.boottime_ns,
        }
    }
}

/// A time namespace: see the module.
pub struct TimeNamespace {
    inum: u64,
    /// Who holds `CAP_SYS_TIME` over its offsets and `CAP_SYS_ADMIN` to
    /// `setns` into it: the user namespace of the process that made it.
    user_ns: Arc<UserNamespace>,
    offsets: spin::Mutex<TimeOffsets>,
    /// `frozen_offsets`: a process has entered it, so its clocks are
    /// running and may no longer jump.
    frozen: AtomicBool,
}

impl core::fmt::Debug for TimeNamespace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "TimeNamespace({:#x}, {:?})",
            self.inum,
            *self.offsets.lock()
        )
    }
}

/// Numbers of the time namespaces made here, apart from the machine's.
static NEXT_INUM: AtomicU64 = AtomicU64::new(0xF580_0000);

lazy_static! {
    static ref INITIAL: Arc<TimeNamespace> = Arc::new(TimeNamespace {
        inum: TIME_INIT_INUM,
        user_ns: UserNamespace::initial(),
        offsets: spin::Mutex::new(TimeOffsets::default()),
        frozen: AtomicBool::new(true),
    });
}

impl TimeNamespace {
    /// The machine's, whose offsets are zero and stay so.
    pub fn initial() -> Arc<Self> {
        INITIAL.clone()
    }

    /// Whether this is the machine's.
    pub fn is_initial(&self) -> bool {
        self.inum == TIME_INIT_INUM
    }

    /// A new one owned by `user_ns`, starting from the offsets of `from`
    /// (`clone_time_ns`), and not yet frozen.
    pub fn new_from(from: &TimeNamespace, user_ns: Arc<UserNamespace>) -> Arc<Self> {
        Arc::new(Self {
            inum: NEXT_INUM.fetch_add(1, Ordering::Relaxed),
            user_ns,
            offsets: spin::Mutex::new(from.offsets()),
            frozen: AtomicBool::new(false),
        })
    }

    pub fn inum(&self) -> u64 {
        self.inum
    }

    pub fn user_ns(&self) -> &Arc<UserNamespace> {
        &self.user_ns
    }

    pub fn offsets(&self) -> TimeOffsets {
        *self.offsets.lock()
    }

    /// A process has entered it (`timens_commit`): its offsets are set for
    /// good.
    pub fn freeze(&self) {
        // Under the lock, so that a write that already passed the check
        // lands before the first process reads the clocks.
        let _guard = self.offsets.lock();
        self.frozen.store(true, Ordering::Release);
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen.load(Ordering::Acquire)
    }

    /// `host`, a reading of the machine's clock under `clock`, as a process
    /// in this namespace reads it. Never below zero.
    pub fn from_host(&self, clock: Option<TimensClock>, host: Duration) -> Duration {
        match clock {
            Some(clock) => shift(host, self.offsets().of(clock)),
            None => host,
        }
    }

    /// `own`, a time on this namespace's `clock`, as the machine's clock
    /// counts it (`timens_ktime_to_host`): what an absolute deadline given
    /// by a process here is armed at. Never below zero, so a deadline from
    /// before the machine's boot is one that has gone by.
    pub fn to_host(&self, clock: Option<TimensClock>, own: Duration) -> Duration {
        match clock {
            Some(clock) => shift(own, self.offsets().of(clock).saturating_neg()),
            None => own,
        }
    }

    /// `/proc/<pid>/timens_offsets` as read (`proc_timens_show_offsets`).
    pub fn offsets_text(&self) -> String {
        let o = self.offsets();
        let mut text = String::new();
        for (name, ns) in [("monotonic", o.monotonic_ns), ("boottime", o.boottime_ns)] {
            text.push_str(&alloc::format!(
                "{:<10} {:>10} {:>9}\n",
                name,
                ns.div_euclid(NSEC_PER_SEC),
                ns.rem_euclid(NSEC_PER_SEC)
            ));
        }
        text
    }

    /// Set the offsets `requests` names (`proc_timens_set_offset`), where
    /// `now` is the machine's monotonic (and boot) clock and `may_set` is
    /// whether the writer holds `CAP_SYS_TIME` over [`Self::user_ns`].
    ///
    /// `EPERM` without the right, `ERANGE` for an offset that would put the
    /// clock below zero or past half of what 64 bits of nanoseconds hold,
    /// and `EACCES` once a process has entered the namespace. Either every
    /// offset is set or none is.
    pub fn set_offsets(
        &self,
        requests: &[(TimensClock, i64, i64)],
        now: Duration,
        may_set: bool,
    ) -> LxResult<()> {
        if !may_set {
            return Err(LxError::EPERM);
        }
        let now_sec = now.as_secs() as i64;
        let now_nsec = now.subsec_nanos() as i64;
        for &(_, sec, nsec) in requests {
            if !(-KTIME_SEC_MAX..=KTIME_SEC_MAX).contains(&sec) {
                return Err(LxError::ERANGE);
            }
            // `timespec64_add`, normalized.
            let mut s = now_sec + sec;
            if now_nsec + nsec >= NSEC_PER_SEC {
                s += 1;
            }
            if !(0..=KTIME_SEC_MAX / 2).contains(&s) {
                return Err(LxError::ERANGE);
            }
        }
        let mut offsets = self.offsets.lock();
        if self.frozen.load(Ordering::Acquire) {
            return Err(LxError::EACCES);
        }
        for &(clock, sec, nsec) in requests {
            let ns = sec * NSEC_PER_SEC + nsec;
            match clock {
                TimensClock::Monotonic => offsets.monotonic_ns = ns,
                TimensClock::Boottime => offsets.boottime_ns = ns,
            }
        }
        Ok(())
    }
}

/// `t` moved by `by` nanoseconds, kept at zero or above.
fn shift(t: Duration, by: i64) -> Duration {
    if by >= 0 {
        t.saturating_add(Duration::from_nanos(by as u64))
    } else {
        t.saturating_sub(Duration::from_nanos(by.unsigned_abs()))
    }
}

/// What a write to `/proc/<pid>/timens_offsets` asks for
/// (`proc_timens_offsets_write`): up to two lines of `<clock> <sec>
/// <nsec>`, the clock by name (`monotonic`, `boottime`) or number (1, 7).
/// `EINVAL` for anything else, a page or more, or nanoseconds of a second or
/// more. A third line and what follows it are not read, and the count of
/// bytes the write takes is returned beside the requests.
#[allow(clippy::type_complexity)]
pub fn parse_offsets(buf: &[u8]) -> LxResult<(alloc::vec::Vec<(TimensClock, i64, i64)>, usize)> {
    if buf.len() >= 4096 {
        return Err(LxError::EINVAL);
    }
    // `memdup_user_nul`: the string ends at the first NUL.
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let text = &buf[..end];
    let mut out = alloc::vec::Vec::new();
    let mut count = buf.len();
    let mut pos = 0;
    loop {
        let rest = &text[pos..];
        let (line, next) = match rest.iter().position(|&b| b == b'\n') {
            Some(i) => {
                let next = pos + i + 1;
                (
                    &rest[..i],
                    if next >= text.len() { None } else { Some(next) },
                )
            }
            None => (rest, None),
        };
        out.push(parse_line(line).ok_or(LxError::EINVAL)?);
        if out.len() == 2 {
            if let Some(next) = next {
                count = next;
            }
            break;
        }
        match next {
            Some(next) => pos = next,
            None => break,
        }
    }
    Ok((out, count))
}

/// One line, as `sscanf(pos, "%9s %lld %lu", ...)` reads it.
fn parse_line(line: &[u8]) -> Option<(TimensClock, i64, i64)> {
    let mut i = 0;
    let skip_space = |i: &mut usize| {
        while *i < line.len() && line[*i].is_ascii_whitespace() {
            *i += 1;
        }
    };
    skip_space(&mut i);
    let start = i;
    while i < line.len() && !line[i].is_ascii_whitespace() && i - start < 9 {
        i += 1;
    }
    let clock = match &line[start..i] {
        b"monotonic" | b"1" => TimensClock::Monotonic,
        b"boottime" | b"7" => TimensClock::Boottime,
        _ => return None,
    };
    skip_space(&mut i);
    let (neg, digits_at) = match line.get(i) {
        Some(b'-') => (true, i + 1),
        Some(b'+') => (false, i + 1),
        _ => (false, i),
    };
    let (sec, after) = digits(line, digits_at)?;
    let sec = <i64 as core::convert::TryFrom<u128>>::try_from(sec)
        .ok()
        .map(|s| if neg { -s } else { s })?;
    i = after;
    skip_space(&mut i);
    // `%lu` takes a sign too, and a negative count wraps past
    // `NSEC_PER_SEC`: refused either way.
    let digits_at = match line.get(i) {
        Some(b'-') => return None,
        Some(b'+') => i + 1,
        _ => i,
    };
    let (nsec, _) = digits(line, digits_at)?;
    if nsec >= NSEC_PER_SEC as u128 {
        return None;
    }
    Some((clock, sec, nsec as i64))
}

/// The decimal number at `at` in `line` and where it ends, or `None` for no
/// digit there.
fn digits(line: &[u8], at: usize) -> Option<(u128, usize)> {
    let mut i = at;
    let mut n: u128 = 0;
    while i < line.len() && line[i].is_ascii_digit() {
        n = n
            .saturating_mul(10)
            .saturating_add(u128::from(line[i] - b'0'));
        i += 1;
    }
    (i > at).then_some((n, i))
}

/// The time namespace the calling thread reads its clocks in, the machine's
/// for a caller that is not a process.
pub fn current() -> Arc<TimeNamespace> {
    super::current_nsproxy()
        .map(|ns| ns.time)
        .unwrap_or_else(TimeNamespace::initial)
}

/// `host`, a reading of the machine's clock under `clockid`, as the caller
/// reads it.
pub fn from_host(clockid: usize, host: Duration) -> Duration {
    match TimensClock::of(clockid) {
        Some(clock) => current().from_host(Some(clock), host),
        None => host,
    }
}

/// `own`, an absolute time the caller gave on `clockid`, as the machine's
/// clock counts it.
pub fn to_host(clockid: usize, own: Duration) -> Duration {
    match TimensClock::of(clockid) {
        Some(clock) => current().to_host(Some(clock), own),
        None => own,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> LxResult<alloc::vec::Vec<(TimensClock, i64, i64)>> {
        parse_offsets(s.as_bytes()).map(|(v, _)| v)
    }

    /// LTP `timens01`'s table: everything it writes is refused, and with
    /// the errno it expects.
    #[test]
    fn ltp_timens01_cases() {
        for bad in [
            "not an offset",
            "1 10",
            "1 10 -10",
            "1 10 1000000001",
            "0 10 0",
            "1 10 0\na",
        ] {
            assert_eq!(parse(bad).unwrap_err(), LxError::EINVAL, "{:?}", bad);
        }
        let ns = TimeNamespace::new_from(&TimeNamespace::initial(), UserNamespace::initial());
        let now = Duration::from_secs(100);
        for bad in ["1 9223372036 0", "1 -9223372036 0"] {
            let req = parse(bad).unwrap();
            assert_eq!(
                ns.set_offsets(&req, now, true).unwrap_err(),
                LxError::ERANGE
            );
        }
        assert_eq!(ns.offsets(), TimeOffsets::default());
    }

    #[test]
    fn names_and_numbers_are_the_same_clock() {
        assert_eq!(
            parse("monotonic 5 1\nboottime -3 2\n").unwrap(),
            parse("1 5 1\n7 -3 2").unwrap()
        );
    }

    #[test]
    fn a_third_line_is_left_unread() {
        let text = "1 1 0\n7 2 0\ngarbage";
        let (v, count) = parse_offsets(text.as_bytes()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(count, "1 1 0\n7 2 0\n".len());
    }

    #[test]
    fn offsets_are_read_back_as_linux_prints_them() {
        let ns = TimeNamespace::new_from(&TimeNamespace::initial(), UserNamespace::initial());
        let now = Duration::from_secs(1000);
        ns.set_offsets(&parse("1 -10 500\n7 3600 0").unwrap(), now, true)
            .unwrap();
        assert_eq!(
            ns.offsets_text(),
            "monotonic         -10       500\nboottime         3600         0\n"
        );
    }

    #[test]
    fn frozen_offsets_refuse_a_write_and_keep_theirs() {
        let ns = TimeNamespace::new_from(&TimeNamespace::initial(), UserNamespace::initial());
        let now = Duration::from_secs(50);
        ns.set_offsets(&parse("1 10 0").unwrap(), now, true)
            .unwrap();
        ns.freeze();
        assert_eq!(
            ns.set_offsets(&parse("1 20 0").unwrap(), now, true)
                .unwrap_err(),
            LxError::EACCES
        );
        assert_eq!(ns.offsets().monotonic_ns, 10 * NSEC_PER_SEC);
        // A child namespace starts from them, unfrozen.
        let child = TimeNamespace::new_from(&ns, UserNamespace::initial());
        assert!(!child.is_frozen());
        assert_eq!(child.offsets(), ns.offsets());
    }

    #[test]
    fn without_cap_sys_time_nothing_is_set() {
        let ns = TimeNamespace::new_from(&TimeNamespace::initial(), UserNamespace::initial());
        assert_eq!(
            ns.set_offsets(&parse("1 10 0").unwrap(), Duration::from_secs(5), false)
                .unwrap_err(),
            LxError::EPERM
        );
    }

    #[test]
    fn deadlines_go_back_and_forth_and_stay_at_or_above_zero() {
        let ns = TimeNamespace::new_from(&TimeNamespace::initial(), UserNamespace::initial());
        let now = Duration::from_secs(100);
        ns.set_offsets(&parse("1 -50 0\n7 10 0").unwrap(), now, true)
            .unwrap();
        let mono = Some(TimensClock::Monotonic);
        let boot = Some(TimensClock::Boottime);
        assert_eq!(ns.from_host(mono, now), Duration::from_secs(50));
        assert_eq!(ns.to_host(mono, Duration::from_secs(50)), now);
        assert_eq!(ns.from_host(boot, now), Duration::from_secs(110));
        assert_eq!(ns.to_host(boot, Duration::from_secs(5)), Duration::ZERO);
        assert_eq!(ns.from_host(None, now), now);
        // A monotonic offset that would put the clock below zero is refused.
        assert_eq!(
            ns.set_offsets(&parse("1 -101 0").unwrap(), now, true)
                .unwrap_err(),
            LxError::ERANGE
        );
    }

    #[test]
    fn which_clocks_move() {
        for (id, clock) in [
            (0, None),
            (1, Some(TimensClock::Monotonic)),
            (2, None),
            (3, None),
            (4, Some(TimensClock::Monotonic)),
            (5, None),
            (6, Some(TimensClock::Monotonic)),
            (7, Some(TimensClock::Boottime)),
            (8, None),
            (9, Some(TimensClock::Boottime)),
            (11, None),
        ] {
            assert_eq!(TimensClock::of(id), clock, "clock {}", id);
        }
    }
}
