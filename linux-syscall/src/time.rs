//! Syscalls for time
//! - clock_gettime
//!
use crate::narrow::sigevent::SigEvent;
use crate::outparams::commit_and_report_old_with;
use crate::Syscall;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::convert::TryFrom;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use kernel_hal::{user::UserInOutPtr, user::UserInPtr, user::UserOutPtr};
use lazy_static::lazy_static;
use linux_object::error::{LxError, SysResult};
use linux_object::process::ProcessExt;
use linux_object::process::{LinuxProcess, RLimit, CAP_SYS_TIME, RLIMIT_CPU, RLIM_INFINITY};
use linux_object::signal::queue::Charge;
use linux_object::signal::{SigInfo, Signal, SignalCode};
use linux_object::thread::ThreadExt;
use linux_object::time::*;
use lock::Mutex;
use zircon_object::object::{KernelObject, KoID};
use zircon_object::task::{Process, Status, Thread, ROOT_JOB};

mod overrun;
use overrun::*;
mod stale;
pub use stale::delete_posix_timers_at_exec;

const USEC_PER_TICK: usize = 10000;

/// What `times(2)` returns: the monotonic clock in `USER_HZ` (100 Hz)
/// ticks, Linux's `jiffies_64_to_clock_t(get_jiffies_64())`. A clock that
/// nobody can set, so the difference of two calls is elapsed time whatever
/// `settimeofday` did in between.
fn clock_ticks_since_boot(monotonic: Duration) -> usize {
    (monotonic.as_micros() / USEC_PER_TICK as u128) as usize
}

/// `time(2)`: the seconds since the epoch, in the return value and, when
/// `tloc` is not NULL, in `*tloc` as well. `time(NULL)` is the usual call
/// and used to be `EINVAL`: glibc reaches this syscall when the vDSO is
/// missing, and a raw `syscall(SYS_time, 0)` got -1, the last second of
/// 1969.
#[cfg(target_arch = "x86_64")]
pub(crate) fn time_into(sec: usize, mut tloc: UserOutPtr<u64>) -> SysResult {
    tloc.write_if_not_null(sec as u64)?;
    Ok(sec)
}

#[cfg(all(test, target_arch = "x86_64"))]
mod time_tloc_tests {
    //! `time(2)` with and without its out-pointer.

    use super::*;

    /// `time(NULL)` is the usual call: the seconds come back in `rax`
    /// alone, and no pointer is touched.
    #[test]
    fn a_null_tloc_is_not_einval() {
        assert_eq!(
            time_into(1_700_000_000, UserOutPtr::from(0)),
            Ok(1_700_000_000)
        );
    }

    /// With a pointer, the same number goes in both places.
    #[test]
    fn a_tloc_gets_the_same_seconds_the_call_returns() {
        let mut out = 0u64;
        let r = time_into(
            1_700_000_000,
            UserOutPtr::from(&mut out as *mut u64 as usize),
        );
        assert_eq!(r, Ok(1_700_000_000));
        assert_eq!(out, 1_700_000_000);
    }
}

#[cfg(test)]
mod times_tests {
    use super::*;

    #[test]
    fn the_return_value_of_times_is_the_monotonic_clock_in_user_hz_ticks() {
        // 12.345 s since boot is 1234 ticks of 10 ms, the fraction dropped.
        assert_eq!(clock_ticks_since_boot(Duration::from_millis(12_345)), 1234);
        assert_eq!(clock_ticks_since_boot(Duration::ZERO), 0);
        assert_eq!(clock_ticks_since_boot(Duration::from_micros(9_999)), 0);
        assert_eq!(clock_ticks_since_boot(Duration::from_micros(10_000)), 1);
        // A year of uptime still fits.
        assert_eq!(
            clock_ticks_since_boot(Duration::from_secs(365 * 24 * 3600)),
            3_153_600_000
        );
    }

    /// `RUSAGE_THREAD` and a thread's CPU clock count its kernel time too:
    /// they were its user time alone.
    #[test]
    fn a_thread_reports_its_kernel_time_too() {
        let proc = zircon_object::task::Process::create(&ROOT_JOB, "cpu").unwrap();
        let thread = Thread::create(&proc, "t").unwrap();
        thread.time_add(5_000);
        thread.sys_time_add(2_000);
        let reported = thread_cpu_ns(&thread);
        thread.terminate_abandoned();
        assert_eq!(reported, (5_000, 2_000));
    }
}

/// Linux `struct timex` (x86_64 / LP64): `adjtimex(2)` / `clock_adjtime(2)`.
/// Layout is 208 bytes (modes u32 + pad + longs + timeval + PPS + TAI + reserved).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Timex {
    /// Mode selector (`ADJ_*` bits).
    pub modes: u32,
    /// Time offset (µs, or ns if `STA_NANO`).
    pub offset: i64,
    /// Frequency offset (scaled ppm, 2^-16 ppm units).
    pub freq: i64,
    /// Maximum error (µs).
    pub maxerror: i64,
    /// Estimated error (µs).
    pub esterror: i64,
    /// Clock command/status (`STA_*` bits).
    pub status: i32,
    /// PLL time constant.
    pub constant: i64,
    /// Clock precision (µs, read-only).
    pub precision: i64,
    /// Frequency tolerance (scaled ppm, read-only).
    pub tolerance: i64,
    /// Current time (read-only except `ADJ_SETOFFSET`).
    pub time: TimeValI64,
    /// µs between clock ticks.
    pub tick: i64,
    /// PPS frequency (scaled ppm, read-only).
    pub ppsfreq: i64,
    /// PPS jitter (µs, read-only).
    pub jitter: i64,
    /// Interval duration (s, shift, read-only).
    pub shift: i32,
    /// PPS stability (scaled ppm, read-only).
    pub stabil: i64,
    /// Jitter limit exceeded (read-only).
    pub jitcnt: i64,
    /// Calibration intervals (read-only).
    pub calcnt: i64,
    /// Calibration errors (read-only).
    pub errcnt: i64,
    /// Stability limit exceeded (read-only).
    pub stbcnt: i64,
    /// TAI offset (seconds).
    pub tai: i32,
    /// Padding to Linux's 208-byte `struct timex`.
    pub reserved: [i32; 11],
}

/// `struct timeval` with signed fields, as in the kernel `timex.time` member
/// (so `ADJ_SETOFFSET` can step the clock backwards).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TimeValI64 {
    /// Seconds.
    pub sec: i64,
    /// Microseconds, or nanoseconds if `STA_NANO` / `ADJ_NANO`.
    pub usec: i64,
}

// linux/timex.h — modes
const ADJ_OFFSET: u32 = 0x0001;
const ADJ_FREQUENCY: u32 = 0x0002;
const ADJ_MAXERROR: u32 = 0x0004;
const ADJ_ESTERROR: u32 = 0x0008;
const ADJ_STATUS: u32 = 0x0010;
const ADJ_TIMECONST: u32 = 0x0020;
const ADJ_TAI: u32 = 0x0080;
const ADJ_SETOFFSET: u32 = 0x0100;
const ADJ_MICRO: u32 = 0x1000;
const ADJ_NANO: u32 = 0x2000;
const ADJ_TICK: u32 = 0x4000;
const ADJ_OFFSET_SINGLESHOT: u32 = 0x8001;
const ADJ_OFFSET_SS_READ: u32 = 0xa001;

// linux/timex.h — status
const STA_UNSYNC: i32 = 0x0040;
const STA_NANO: i32 = 0x2000;

// linux/timex.h — return codes
const TIME_OK: usize = 0;
const TIME_ERROR: usize = 5;

/// NTP PLL knobs persisted across `adjtimex` calls. Frequency is recorded
/// (so ntpd's read-back matches what it wrote) but not slewed continuously;
/// offsets and `ADJ_SETOFFSET` step `CLOCK_REALTIME` immediately.
struct NtpState {
    freq: i64,
    maxerror: i64,
    esterror: i64,
    status: i32,
    constant: i64,
    tick: i64,
    tai: i32,
    /// Leftover µs/ns from `adjtime(3)` / `ADJ_OFFSET_SINGLESHOT`. Applied
    /// immediately, so this reads back as 0 after a set.
    offset_remain: i64,
    nano: bool,
}

impl Default for NtpState {
    fn default() -> Self {
        Self {
            freq: 0,
            maxerror: 16_000_000, // 16 s, Linux's unsync default
            esterror: 16_000_000,
            status: STA_UNSYNC,
            constant: 7,
            tick: 10_000, // USER_HZ=100
            tai: 0,
            offset_remain: 0,
            nano: false,
        }
    }
}

lazy_static! {
    static ref NTP_STATE: Mutex<NtpState> = Mutex::new(NtpState::default());
}

fn wall_clock_add_ns(delta_ns: i64) {
    let now = kernel_hal::timer::wall_clock_now();
    let new = if delta_ns >= 0 {
        now.saturating_add(Duration::from_nanos(delta_ns as u64))
    } else {
        let mag = delta_ns.unsigned_abs();
        now.saturating_sub(Duration::from_nanos(mag))
    };
    kernel_hal::timer::wall_clock_set(new);
}

/// `ADJ_ADJTIME`: this call is the old `adjtime(3)`, not the NTP interface.
/// Kernel-internal (`include/linux/timex.h`), not in the uapi header.
const ADJ_ADJTIME: u32 = 0x8000;
/// `ADJ_OFFSET_READONLY`: with `ADJ_ADJTIME`, read the leftover offset rather
/// than set one. Shares a bit with `ADJ_NANO`, which is why it only means
/// anything inside the `ADJ_ADJTIME` branch.
const ADJ_OFFSET_READONLY: u32 = 0x2000;

/// Whether these `modes` ask `adjtimex(2)` to *change* the clock, which is
/// what needs `CAP_SYS_TIME`, as opposed to merely reading its state.
///
/// The three privilege tests of `timekeeping_validate_timex`
/// (`kernel/time/timekeeping.c`), and no more:
///
/// ```c
/// if (txc->modes & ADJ_ADJTIME) {
///         if (!(txc->modes & ADJ_OFFSET_SINGLESHOT))  return -EINVAL;
///         if (!(txc->modes & ADJ_OFFSET_READONLY) &&
///             !capable(CAP_SYS_TIME))                 return -EPERM;
/// } else {
///         /* In order to modify anything, you gotta be super-user! */
///         if (txc->modes && !capable(CAP_SYS_TIME))   return -EPERM;
/// }
/// if (txc->modes & ADJ_SETOFFSET) {
///         /* In order to inject time, you gotta be super-user! */
///         if (!capable(CAP_SYS_TIME))                 return -EPERM;
/// ```
///
/// `modes == 0` is the pure read every program is entitled to, and
/// `ADJ_OFFSET_SS_READ` is the read-only `adjtime(3)`; everything else moves
/// the machine's clock.
fn adjtimex_changes_the_clock(modes: u32) -> bool {
    if modes & ADJ_SETOFFSET != 0 {
        return true;
    }
    if modes & ADJ_ADJTIME != 0 {
        modes & ADJ_OFFSET_READONLY == 0
    } else {
        modes != 0
    }
}

/// Everything `timekeeping_validate_timex` refuses, all of it before anything
/// is stored.
///
/// Linux runs this whole check first and `__do_adjtimex` only after it passes,
/// and that order is the guarantee: an `adjtimex` that answers `EINVAL`
/// changed nothing. Here the three refusals were spread through the applying
/// code with the NTP state already locked and partly written, so a rejected
/// call left half of itself behind -- and the half most likely to be first is
/// `ADJ_STATUS`, the word that says whether the clock is synchronised. A
/// chrony or ntpd doing what the header invites, `ADJ_STATUS | ADJ_SETOFFSET`
/// in one call with a `timeval` fraction out of range, got `EINVAL` with
/// `STA_UNSYNC` already replaced behind its back, and every later read
/// reported a state nobody had asked for.
///
/// `ADJ_FREQUENCY` is not here on purpose: Linux clamps that one
/// ([`clamp_freq`]) rather than refusing it.
fn adjtimex_validate(tx: &Timex) -> Result<(), LxError> {
    let modes = tx.modes;
    // `ADJ_ADJTIME` is `adjtime(3)`, which is a single-shot offset and
    // nothing else: `timekeeping_validate_timex` refuses the bit on its own
    // rather than silently doing nothing with it.
    if modes & ADJ_ADJTIME != 0 && modes & ADJ_OFFSET_SINGLESHOT != ADJ_OFFSET_SINGLESHOT {
        return Err(LxError::EINVAL);
    }
    // Linux rejects ticks outside [900000/USER_HZ, 1100000/USER_HZ].
    if modes & ADJ_TICK != 0 && (tx.tick < 9000 || tx.tick > 11000) {
        return Err(LxError::EINVAL);
    }
    if modes & ADJ_TAI != 0 && tx.tai < 0 {
        return Err(LxError::EINVAL);
    }
    if modes & ADJ_SETOFFSET != 0 {
        // The unit is this call's `ADJ_NANO`, not the stored `STA_NANO`.
        setoffset_ns(&tx.time, modes & ADJ_NANO != 0)?;
    }
    Ok(())
}

/// Apply a userspace `timex` and fill the read-only / current fields in place.
/// Returns the NTP status code (`TIME_OK` / `TIME_ERROR`), not 0-vs-errno.
///
/// Every refusal is [`adjtimex_validate`]'s and happens before this runs, so
/// from here on nothing fails and nothing is left half done.
fn adjtimex_apply(tx: &mut Timex) -> Result<usize, LxError> {
    let modes = tx.modes;
    adjtimex_validate(tx)?;
    if modes == ADJ_OFFSET_SS_READ {
        let st = NTP_STATE.lock();
        tx.offset = st.offset_remain;
        fill_timex_readonly(tx, &st, TimeSpec::now());
        return Ok(ntp_time_state(&st));
    }

    let mut st = NTP_STATE.lock();

    if modes & ADJ_NANO != 0 {
        st.nano = true;
    } else if modes & ADJ_MICRO != 0 {
        st.nano = false;
    }

    if modes & ADJ_TICK != 0 {
        st.tick = tx.tick;
    }
    if modes & ADJ_FREQUENCY != 0 {
        st.freq = clamp_freq(tx.freq);
    }
    if modes & ADJ_MAXERROR != 0 {
        st.maxerror = tx.maxerror;
    }
    if modes & ADJ_ESTERROR != 0 {
        st.esterror = tx.esterror;
    }
    if modes & ADJ_TIMECONST != 0 {
        st.constant = tx.constant;
    }
    if modes & ADJ_TAI != 0 {
        st.tai = tx.tai;
    }
    if modes & ADJ_STATUS != 0 {
        // Userspace may clear STA_UNSYNC once NTP is happy; keep STA_NANO
        // consistent with the resolution bit we own.
        st.status = tx.status & !STA_NANO;
    }

    let singleshot = (modes & ADJ_OFFSET_SINGLESHOT) == ADJ_OFFSET_SINGLESHOT;
    if modes & ADJ_SETOFFSET != 0 {
        // Checked above, in the unit this call names.
        let nsec = setoffset_ns(&tx.time, modes & ADJ_NANO != 0)?;
        wall_clock_add_ns(nsec);
    } else if singleshot || modes & ADJ_OFFSET != 0 {
        let nsec = if st.nano {
            tx.offset
        } else {
            tx.offset.saturating_mul(1_000)
        };
        wall_clock_add_ns(nsec);
        st.offset_remain = 0;
    }

    if st.nano {
        st.status |= STA_NANO;
    } else {
        st.status &= !STA_NANO;
    }

    fill_timex_readonly(tx, &st, TimeSpec::now());
    Ok(ntp_time_state(&st))
}

/// `MAXFREQ_SCALED` in `timex` units: 500 ppm, the most `ADJ_FREQUENCY` may
/// ask for, which is also the `tolerance` every read reports.
const MAXFREQ_SCALED: i64 = 500 << 16;

/// `process_adjtimex_modes` on `ADJ_FREQUENCY`: `time_freq = min(time_freq,
/// MAXFREQ_SCALED); time_freq = max(time_freq, -MAXFREQ_SCALED);`. The value
/// was stored as sent, so a daemon asking for more than the clock can do was
/// told it got it, and read the impossible number back.
fn clamp_freq(freq: i64) -> i64 {
    freq.clamp(-MAXFREQ_SCALED, MAXFREQ_SCALED)
}

/// The offset `ADJ_SETOFFSET` injects, in nanoseconds, from a `timeval` whose
/// fraction is in the unit THIS CALL names: `do_adjtimex` reads
/// `txc->modes & ADJ_NANO` for it, and `timekeeping_validate_timex` refuses
/// a fraction that is negative or a whole second or more, in that unit.
///
/// The unit came from the stored `STA_NANO` instead. chrony and ntpd set
/// `STA_NANO` once, early, and later inject a step in microseconds (a
/// `timeval`, as the header says): read as nanoseconds, the step was a
/// thousand times too small, and the clock never converged. And a negative
/// fraction passed (Linux: `EINVAL`), so `{-1, -500000}` stepped by
/// something no `timespec` normalisation would produce.
fn setoffset_ns(tv: &TimeValI64, nano: bool) -> Result<i64, LxError> {
    let frac = tv.usec;
    let limit = if nano { 1_000_000_000 } else { 1_000_000 };
    if frac < 0 || frac >= limit {
        return Err(LxError::EINVAL);
    }
    let sec_ns = tv.sec.saturating_mul(1_000_000_000);
    let frac_ns = if nano {
        frac
    } else {
        frac.saturating_mul(1_000)
    };
    Ok(sec_ns.saturating_add(frac_ns))
}

/// The fields `adjtimex(2)` hands back whatever the caller asked to change.
///
/// `now` is a parameter so a test can say what the clock reads: the unit of
/// `tx.time.usec` is the stored `STA_NANO`, and a clock nobody chooses only
/// tells the two apart by luck, once in a thousand reads.
fn fill_timex_readonly(tx: &mut Timex, st: &NtpState, now: TimeSpec) {
    tx.freq = st.freq;
    tx.maxerror = st.maxerror;
    tx.esterror = st.esterror;
    tx.status = st.status;
    tx.constant = st.constant;
    tx.precision = 1;
    tx.tolerance = MAXFREQ_SCALED;
    tx.tick = st.tick;
    tx.tai = st.tai;
    tx.time.sec = now.sec as i64;
    tx.time.usec = if st.nano {
        now.nsec as i64
    } else {
        (now.nsec / 1_000) as i64
    };
}

fn ntp_time_state(st: &NtpState) -> usize {
    if st.status & STA_UNSYNC != 0 {
        TIME_ERROR
    } else {
        TIME_OK
    }
}

impl Syscall<'_> {
    /// `clock_gettime(2)`: the time of the clock `clock` names.
    ///
    /// The wall and monotonic clocks, and the CPU clocks, which used to be
    /// `EINVAL` here (a `match` on the numbers 0, 1 and 4 to 7) while the
    /// accounting behind them was already reported by `getrusage(2)` and
    /// `times(2)`: `clock()` in glibc and musl is
    /// `clock_gettime(CLOCK_PROCESS_CPUTIME_ID)` and returned -1 to every
    /// program, and so did what `clock_getcpuclockid(3)` and
    /// `pthread_getcpuclockid(3)` hand back. See [`clock_gettime_source`].
    pub fn sys_clock_gettime(&self, clock: usize, buf: UserOutPtr<TimeSpec>) -> SysResult {
        self.clock_gettime_at(clock, buf, self.narrow_abi())
    }

    /// `clock_gettime`, with the width of the `timespec` it writes given
    /// rather than asked of the process.
    ///
    /// Everywhere else in this kernel the width is a property of the PROCESS
    /// and never of the call --- that is the whole shape of
    /// [`crate::narrow`], and Linux's `in_compat_syscall()`. The `*_time64`
    /// calls are the one family where it is a property of the call: a 32-bit
    /// program that calls `clock_gettime64` (i386 403) is asking for a
    /// `struct __kernel_timespec`, two SIXTY-FOUR-bit words, from the same
    /// process that gets eight bytes from `clock_gettime` (265). That is why
    /// Linux has two entry points and not one with a test in it, and why
    /// this takes the width as an argument: the alternative is a call site
    /// asking `narrow_abi()` and then overriding the answer, which is the
    /// same mistake in a worse place.
    pub(crate) fn clock_gettime_at(
        &self,
        clock: usize,
        mut buf: UserOutPtr<TimeSpec>,
        abi32: bool,
    ) -> SysResult {
        trace!(
            "clock_gettime: id={:?} buf={:?} abi32={}",
            clock,
            buf,
            abi32
        );
        // The clock first (EINVAL), then the read, then `put_timespec64`,
        // which is where a NULL buffer fails: EFAULT. A NULL was EINVAL
        // here, the answer for a clock that does not exist.
        let ts = match clock_gettime_source(clock)? {
            ClockSource::Wall => TimeSpec::now(),
            // As a process in a time namespace reads it (`timens_add_*`).
            ClockSource::Monotonic => TimeSpec::from_duration(
                linux_object::process::time_ns::from_host(clock, kernel_hal::timer::timer_now()),
            ),
            ClockSource::Tai => tai_time(TimeSpec::now(), NTP_STATE.lock().tai),
            ClockSource::Cpu(cpu) => {
                TimeSpec::from_duration(Duration::from_nanos(self.cpu_clock_ns(cpu)?))
            }
        };
        crate::narrow::narrow_put(abi32, &mut buf, ts)?;

        trace!("clock_gettime: {:?}", ts);

        Ok(0)
    }

    /// finds the resolution (precision) of the specified clock, and, if the
    /// buffer is non-NULL, stores it in the struct timespec pointed to by it.
    /// glibc/musl and some applications (e.g. Firefox) treat a garbage or
    /// unwritten resolution as a fatal condition, so always fill the struct.
    pub fn sys_clock_getres(&self, clock: usize, buf: UserOutPtr<TimeSpec>) -> SysResult {
        self.clock_getres_at(clock, buf, self.narrow_abi())
    }

    /// `clock_getres`, at the width the caller asked for. See
    /// [`Syscall::clock_gettime_at`].
    pub(crate) fn clock_getres_at(
        &self,
        clock: usize,
        mut buf: UserOutPtr<TimeSpec>,
        abi32: bool,
    ) -> SysResult {
        trace!("clock_getres: id={:?} buf={:?} abi32={}", clock, buf, abi32);
        // Exactly the clocks `clock_gettime` reads, and for a CPU clock the
        // same look-up of whose (`posix_cpu_clock_getres` validates the
        // task first): a resolution for a clock that cannot be read was
        // what this answered for the two CPU clocks.
        if let ClockSource::Cpu(cpu) = clock_gettime_source(clock)? {
            self.cpu_clock_ns(cpu)?;
        }
        if buf.is_null() {
            return Ok(0);
        }
        // We service these clocks from a nanosecond-granularity timer
        // source, and the CPU clocks are `posix_cpu_clock_getres`'s 1 ns.
        let res = TimeSpec { sec: 0, nsec: 1 };
        crate::narrow::narrow_put(abi32, &mut buf, res)?;
        Ok(0)
    }

    /// What a CPU clock reads now, in nanoseconds: the accounting
    /// `getrusage(2)` and `times(2)` report, [`thread_cpu_ns`] for a thread
    /// and `Process::cpu_time_ns` for a process. Whose is
    /// resolved as `pid_for_clock` does: `0` is the caller, a thread clock
    /// names a thread of the caller's own process, a process clock names any
    /// process the pid table still has, a zombie's included, and anything
    /// else is `EINVAL`.
    fn cpu_clock_ns(&self, clock: CpuClock) -> Result<u64, LxError> {
        let (utime_ns, stime_ns) = match clock.owner {
            CpuClockOwner::Thread(0) => thread_cpu_ns(self.thread),
            CpuClockOwner::Thread(tid) => {
                let thread = self
                    .zircon_process()
                    .get_child(tid as KoID)
                    .ok()
                    .and_then(|obj| obj.downcast_arc::<Thread>().ok())
                    .ok_or(LxError::EINVAL)?;
                thread_cpu_ns(&thread)
            }
            CpuClockOwner::Process(pid) => {
                // `find_task` and not the job: a child `wait4` has collected
                // can still be in its job finishing its teardown, and its
                // clock was read in that window, nearly every time right
                // after the `waitpid`, where Linux has nobody left to read.
                let proc = if pid == 0 {
                    self.zircon_process().clone()
                } else {
                    linux_object::process::find_task(pid as KoID).ok_or(LxError::EINVAL)?
                };
                proc.cpu_time_ns()
            }
        };
        Ok(clock.kind.value_ns(utime_ns, stime_ns))
    }

    /// set the time of the clock with id clockid
    pub fn sys_clock_settime(&self, clock: usize, timespec: UserInPtr<TimeSpec>) -> SysResult {
        self.clock_settime_at(clock, timespec, self.narrow_abi())
    }

    /// `clock_settime`, at the width the caller asked for. See
    /// [`Syscall::clock_gettime_at`].
    pub(crate) fn clock_settime_at(
        &self,
        clock: usize,
        timespec: UserInPtr<TimeSpec>,
        abi32: bool,
    ) -> SysResult {
        info!(
            "clock_settime: id={:?} timespec={:?} abi32={}",
            clock,
            crate::narrow::narrow_get_if_not_null(abi32, &timespec)?,
            abi32
        );
        if clock != 0 {
            return Err(LxError::EINVAL);
        }
        // `posix_clock_realtime_set` is `do_sys_settimeofday64(tp, NULL)`:
        // the time is read and judged (`timespec64_valid_settod`, EINVAL)
        // before anybody asks who is calling.
        let ts = crate::narrow::narrow_get(abi32, &timespec)?;
        let target = settod_time(ts.sec, ts.nsec)?;
        // Linux routes both clock setters through `security_settime64`, whose
        // default (`security/commoncap.c`) is the whole rule:
        //
        // ```c
        // int cap_settime(const struct timespec64 *ts, const struct timezone *tz)
        // {
        //         if (!capable(CAP_SYS_TIME))
        //                 return -EPERM;
        //         return 0;
        // }
        // ```
        if !self.linux_process().capable(CAP_SYS_TIME) {
            return Err(LxError::EPERM);
        }
        kernel_hal::timer::wall_clock_set(target);
        Ok(0)
    }

    /// `settimeofday(2)`: the wall clock, the system timezone, or both.
    ///
    /// A non-null `tz` used to be `EINVAL` outright, and that is exactly what
    /// busybox's `hwclock -s` passes (`to_sys_clock`: `settimeofday(&tv,
    /// &tz)` with `tz_minuteswest` from the C library), so Alpine's `hwclock`
    /// boot service died with `settimeofday: Invalid argument` and the RTC
    /// never reached the system clock. util-linux `hwclock --systz` is the
    /// other caller, with `tv` NULL: the one-time "warp" that turns a clock
    /// set from a local-time RTC into UTC. See [`settimeofday_plan`].
    pub fn sys_settimeofday(
        &mut self,
        tv: UserInPtr<TimeVal>,
        tz: UserInPtr<TimeZone>,
    ) -> SysResult {
        info!("settimeofday: tv={:?}, tz={:?}", tv, tz);
        // `do_sys_settimeofday64`: the time is judged first (EINVAL), then
        // the caller (EPERM), then the timezone (EINVAL), then both apply.
        let tv = self
            .get_narrow_if_not_null(&tv)?
            .map(|tv| settod_timeval(tv.sec, tv.usec))
            .transpose()?;
        let tz = tz.read_if_not_null()?;
        // The same `cap_settime` gate as `clock_settime`: one clock, one rule.
        if !self.linux_process().capable(CAP_SYS_TIME) {
            return Err(LxError::EPERM);
        }
        let plan = settimeofday_plan(tv, tz, &TZ_FIRST_TIME, kernel_hal::timer::wall_clock_now())?;
        if let Some(tz) = plan.tz {
            *SYS_TZ.lock() = tz;
        }
        if let Some(target) = plan.clock {
            kernel_hal::timer::wall_clock_set(target);
        }
        Ok(0)
    }

    /// `adjtimex(2)` — NTP clock discipline. OpenNTPD / busybox ntpd call this
    /// to step or slew `CLOCK_REALTIME` and to read STA_UNSYNC. A missing
    /// implementation logged `unknown syscall: ADJTIMEX` and returned ENOSYS,
    /// so the daemon never synced.
    pub fn sys_adjtimex(&self, mut tx: UserInOutPtr<Timex>) -> SysResult {
        if tx.is_null() {
            return Err(LxError::EINVAL);
        }
        let mut timex = tx.read()?;
        // `adjtimex` is two calls in one: a read of the NTP state, which any
        // program may do (OpenNTPD polls `STA_UNSYNC` this way), and a change
        // to the system clock, which is `CAP_SYS_TIME`. `modes` is what says
        // which -- see [`adjtimex_changes_the_clock`].
        if adjtimex_changes_the_clock(timex.modes) && !self.linux_process().capable(CAP_SYS_TIME) {
            return Err(LxError::EPERM);
        }
        let state = adjtimex_apply(&mut timex)?;
        tx.write(timex)?;
        Ok(state)
    }

    /// `clock_adjtime(2)` — `adjtimex` for a given clock. Only
    /// `CLOCK_REALTIME` is adjustable here (same as Linux for the system clock).
    pub fn sys_clock_adjtime(&self, clock: usize, tx: UserInOutPtr<Timex>) -> SysResult {
        match clock {
            0 => self.sys_adjtimex(tx), // CLOCK_REALTIME
            _ => Err(LxError::EINVAL),
        }
    }

    /// `gettimeofday(2)`: the wall clock into `tv` and the system timezone
    /// into `tz`, each only when asked for (either pointer may be NULL, as
    /// `SYSCALL_DEFINE2(gettimeofday)` allows). A non-null `tz` used to be
    /// `EINVAL`; the `struct timezone` it names is what `settimeofday` stores.
    pub fn sys_gettimeofday(
        &mut self,
        mut tv: UserOutPtr<TimeVal>,
        mut tz: UserOutPtr<TimeZone>,
    ) -> SysResult {
        trace!("gettimeofday: tv: {:?}, tz: {:?}", tv, tz);
        if !tv.is_null() {
            let timeval = TimeVal::now();
            trace!("gettimeofday: {:?}", timeval);
            self.put_narrow(&mut tv, timeval)?;
        }
        if !tz.is_null() {
            let sys_tz = *SYS_TZ.lock();
            tz.write(sys_tz)?;
        }
        Ok(0)
    }

    /// get time in seconds
    #[cfg(target_arch = "x86_64")]
    pub fn sys_time(&mut self, time: UserOutPtr<u64>) -> SysResult {
        trace!("time: time: {:?}", time);
        time_into(TimeSpec::now().sec, time)
    }

    /// get resource usage
    /// (see [linux man getrusage(2)](https://www.man7.org/linux/man-pages/man2/getrusage.2.html)).
    ///
    /// `ru_utime` and `ru_stime` are the CPU time of the caller's process
    /// (`Process::cpu_time_ns`) or of its thread ([`thread_cpu_ns`]), and
    /// `RUSAGE_CHILDREN` the reaped children's totals; `ru_nvcsw` and
    /// `ru_nivcsw` the context switches of the same tasks, which were 0.
    /// `ru_maxrss` is the process's peak resident size for `RUSAGE_SELF` and
    /// for `RUSAGE_THREAD` alike, as Linux's is, since the memory is the
    /// process's; for `RUSAGE_CHILDREN`, the largest of the reaped children's.
    /// It was 0.
    /// The previous implementation wrote the wall-clock time-since-boot into
    /// both fields, which made any "CPU used" computation (`time(1)`, build
    /// systems' self-profiling) nonsense.
    pub fn sys_getrusage(&self, who: usize, mut rusage: UserOutPtr<RUsage>) -> SysResult {
        info!("getrusage: who: {}, rusage: {:?}", who, rusage);
        use crate::intarg::RusageWho;
        // `who` is an `int`: `RUSAGE_CHILDREN` is -1, and read out of all 64
        // bits of the register it was 4294967295 (EINVAL) whenever the
        // caller's compiler had zero-extended it, which is what a varargs
        // `syscall(SYS_getrusage, RUSAGE_CHILDREN, &ru)` does.
        let usage = match getrusage_args(who, rusage.is_null())? {
            RusageWho::Process => {
                let proc = self.zircon_process();
                RUsage::of(
                    proc.cpu_time_ns(),
                    proc.context_switches(),
                    proc.minor_faults(),
                    proc.peak_resident_bytes() as u64,
                )
            }
            RusageWho::Thread => {
                let thread = self.thread;
                RUsage::of(
                    thread_cpu_ns(thread),
                    thread.context_switches(),
                    thread.minor_faults(),
                    self.zircon_process().peak_resident_bytes() as u64,
                )
            }
            // Totals of children this process has reaped, accumulated at
            // wait4/waitid time exactly like Linux does.
            RusageWho::Children => RUsage::from(self.linux_process().children_usage()),
        };
        self.put_narrow(&mut rusage, usage)?;
        Ok(0)
    }

    /// stores the current process times in the struct tms that buf points to
    /// (see [linux man times(2)](https://www.man7.org/linux/man-pages/man2/times.2.html)).
    ///
    /// `tms_utime`/`tms_stime` come from the same accounting as
    /// [`sys_getrusage`](Self::sys_getrusage), converted to clock ticks
    /// (100 Hz here); `tms_cutime`/`tms_cstime` are the reaped children's,
    /// the same totals `RUSAGE_CHILDREN` reports. The return value is the
    /// clock-tick count of the MONOTONIC clock, as Linux's
    /// `jiffies_64_to_clock_t(get_jiffies_64())`: it used to be the wall
    /// clock's, so every `settimeofday` -- `hwclock -s` at boot, an NTP step
    /// -- moved it, backwards included, under every program that measures
    /// elapsed time as the difference of two `times()` calls (the way
    /// `time(1)` in busybox and many benchmarks do).
    pub fn sys_times(&mut self, mut buf: UserOutPtr<Tms>) -> SysResult {
        info!("times: buf: {:?}", buf);

        // 10_000 us per tick (100 Hz) → 10_000_000 ns per tick.
        const NSEC_PER_TICK: u64 = USEC_PER_TICK as u64 * 1_000;

        let tick = clock_ticks_since_boot(kernel_hal::timer::timer_now());

        if !buf.is_null() {
            let (utime_ns, stime_ns) = self.zircon_process().cpu_time_ns();
            let (cutime_ns, cstime_ns) = self.linux_process().children_cpu_ns();
            let new_buf = Tms {
                tms_utime: utime_ns / NSEC_PER_TICK,
                tms_stime: stime_ns / NSEC_PER_TICK,
                tms_cutime: cutime_ns / NSEC_PER_TICK,
                tms_cstime: cstime_ns / NSEC_PER_TICK,
            };
            self.put_narrow(&mut buf, new_buf)?;
        }
        // A null `buf` is allowed: only the ticks are asked for.

        info!("tick: {:?}", tick);
        Ok(tick)
    }

    /// clock nanosleep
    pub async fn sys_clock_nanosleep(
        &mut self,
        clockid: usize,
        flags: usize,
        req: UserInPtr<TimeSpec>,
        rem: UserOutPtr<TimeSpec>,
    ) -> SysResult {
        let abi32 = self.narrow_abi();
        self.clock_nanosleep_at(clockid, flags, req, rem, abi32)
            .await
    }

    /// `clock_nanosleep`, at the width the caller asked for --- in BOTH
    /// directions: the request is read at it and the remainder a signal
    /// leaves is written at it. See [`Syscall::clock_gettime_at`].
    pub(crate) async fn clock_nanosleep_at(
        &mut self,
        clockid: usize,
        flags: usize,
        req: UserInPtr<TimeSpec>,
        rem: UserOutPtr<TimeSpec>,
        abi32: bool,
    ) -> SysResult {
        info!(
            "clock_nanosleep: clockid={}, flags={:#x}, req={:?}, rem={:?}, abi32={}",
            clockid, flags, req, rem, abi32
        );
        use kernel_hal::timer;
        // The clock before the request, as `SYSCALL_DEFINE4(clock_nanosleep)`
        // orders it: `clockid_to_kclock` (`EINVAL`) and `kc->nsleep`
        // (`EOPNOTSUPP`) before `get_timespec64` (`EFAULT`) and
        // `timespec64_valid` (`EINVAL`). Reading the request first answered
        // `EFAULT` or `EINVAL` for a clock that cannot sleep at all (gVisor
        // `ClockNanosleepTest.UnsupportedClock`, `InvalidClock`).
        linux_object::time::clock_nanosleep_can_sleep(clockid)?;
        // Same rule as `nanosleep`: reject an out-of-range `timespec`
        // instead of sleeping for whatever it happens to convert to.
        let request: Duration = crate::narrow::narrow_get(abi32, &req)?.try_into_duration()?;
        // An absolute deadline is on the caller's clock, which a time
        // namespace moves (`timens_ktime_to_host`).
        let request = if flags & TIMER_ABSTIME != 0 {
            linux_object::process::time_ns::to_host(clockid, request)
        } else {
            request
        };
        // Every decision this call makes, taken before anything sleeps. The
        // clock id and the flag word both used to go through an infallible
        // `From<usize>` ending in `unreachable!()`, so an id or a flag this
        // kernel did not list was a kernel panic from an ordinary syscall.
        let plan = plan_clock_nanosleep(
            clockid,
            flags,
            request,
            timer::timer_now(),
            timer::wall_clock_now(),
        )?;
        // `rem` only ever carries what a signal left over from a *relative*
        // sleep. Linux does not write it on success, and ignores it entirely
        // when TIMER_ABSTIME is set. The sleep itself is the interruptible
        // one of `nanosleep`: this was a plain `sleep_until`, which no
        // signal could cut short.
        let rem = if flags & TIMER_ABSTIME != 0 {
            UserOutPtr::from(0)
        } else {
            rem
        };
        // A relative sleep on the caller's own process CPU clock runs on
        // elapsed time (see `clock_nanosleep_base`), and the CPU time the
        // process is charged lags behind it by up to a tick: the sleep ended
        // a few milliseconds short of the CPU time asked for (gVisor
        // `ClockNanosleepProcessTest.SleepFiveSeconds`). So it sleeps again
        // for what is left, as long as the process's CPU time still moves.
        let on_own_cpu = flags & TIMER_ABSTIME == 0 && sleeps_on_own_process_cpu(clockid);
        let cpu_now = || {
            let (user, sys) = self.zircon_process().cpu_time_ns();
            Duration::from_nanos(user.saturating_add(sys))
        };
        let cpu_start = if on_own_cpu {
            cpu_now()
        } else {
            Duration::ZERO
        };
        if let SleepPlan::Until(deadline) = plan {
            let rem_at = rem.as_addr();
            crate::task::sleep_or_eintr(self.thread, deadline, rem, abi32).await?;
            let mut cpu_before = cpu_start;
            // `if` + `loop`, not `while on_own_cpu`: the flag never changes
            // inside, so clippy reads that condition as a mistake. The shape
            // says what this is -- enter only on the caller's own CPU clock,
            // then go round until there is no CPU time left to wait for.
            if on_own_cpu {
                loop {
                    let cpu = cpu_now();
                    match cpu_sleep_left(cpu_start, cpu_before, cpu, request) {
                        Some(left) => {
                            cpu_before = cpu;
                            let deadline = timer::timer_now().saturating_add(left);
                            let rem = UserOutPtr::from(rem_at);
                            crate::task::sleep_or_eintr(self.thread, deadline, rem, abi32).await?;
                        }
                        None => break,
                    }
                }
            }
        }
        Ok(0)
    }

    /// set value of an interval timer
    /// (see [linux man setitimer(2)](https://www.man7.org/linux/man-pages/man2/setitimer.2.html)).
    ///
    /// Full stateful semantics: the previous value (remaining time + interval)
    /// comes back through `old_value`, a non-zero `interval` re-arms the timer
    /// on every expiry, and writing a zero `value` disarms a pending timer —
    /// the piece the old fire-and-forget implementation missed, and what
    /// `alarm(0)` needs in order to actually cancel.
    ///
    /// Each timer kind delivers its own signal (SIGALRM / SIGVTALRM /
    /// SIGPROF), and counts on its own clock ([`itimer_now`]): ITIMER_REAL
    /// on the boot-monotonic one, from the timer wheel; ITIMER_VIRTUAL and
    /// ITIMER_PROF on the process's CPU time, looked at by
    /// [`run_cpu_timers`].
    pub fn sys_setitimer(
        &mut self,
        which: usize,
        new_value: UserInPtr<ITimerVal>,
        mut old_value: UserOutPtr<ITimerVal>,
    ) -> SysResult {
        let val = itimer_request(self.get_narrow_if_not_null(&new_value)?)?;
        info!(
            "setitimer: which={}, new_value={:?}, old_value={:?}",
            which, val, old_value
        );
        if which > ITIMER_PROF {
            return Err(LxError::EINVAL);
        }
        let value = Duration::from(val.value);
        let interval = Duration::from(val.interval);
        let now = itimer_now(self.zircon_process(), which);
        let owner = self.zircon_process().id();
        let (old, arm) = set_itimer(self.linux_process().itimers(), which, value, interval, now);
        if which == ITIMER_REAL {
            self.linux_process().itimers().cancel_real_timer();
        }
        // Reported LAST, after the timer is armed. Writing it here used to
        // abort the call on a faulting pointer with the slot ALREADY changed
        // and `arm_itimer` never reached: the process was left with a timer
        // that `getitimer` counts down and that never fires.
        let abi32 = self.narrow_abi();
        commit_and_report_old_with(
            old,
            |old| crate::narrow::narrow_put_if_not_null(abi32, &mut old_value, old),
            || {
                if let Some((deadline, generation)) = arm {
                    arm_itimer(owner, which, deadline, generation);
                }
                Ok(())
            },
        )?;
        Ok(0)
    }

    /// get value of an interval timer
    /// (see [linux man getitimer(2)](https://www.man7.org/linux/man-pages/man2/getitimer.2.html)).
    ///
    /// Reports the live state kept by [`sys_setitimer`](Self::sys_setitimer):
    /// time remaining until the next expiry plus the reload interval.
    pub fn sys_getitimer(&self, which: usize, mut curr_value: UserOutPtr<ITimerVal>) -> SysResult {
        info!("getitimer: which={}", which);
        if which > ITIMER_PROF {
            return Err(LxError::EINVAL);
        }
        let now = itimer_now(self.zircon_process(), which);
        let val = {
            let slots = self.linux_process().itimers().lock();
            itimerval_from_slot(&slots[which], now)
        };
        self.put_narrow(&mut curr_value, val)?;
        Ok(0)
    }

    /// Schedule SIGALRM (busybox `ping` uses this for read timeouts)
    /// (see [linux man alarm(2)](https://www.man7.org/linux/man-pages/man2/alarm.2.html)).
    ///
    /// Shares the ITIMER_REAL slot, exactly like Linux: `alarm` and
    /// `setitimer(ITIMER_REAL)` overwrite each other, `alarm(0)` cancels the
    /// pending alarm, and the return value is the seconds that were left on
    /// the previous one (rounded up, so a live timer never reports 0).
    pub fn sys_alarm(&self, seconds: usize) -> SysResult {
        // `alarm(unsigned int seconds)`: the register's upper half is not
        // the caller's. Taken whole, `syscall(SYS_alarm, -1L)` overflowed
        // `now + seconds` -- a panic with the itimer lock held, which oops
        // containment refuses, so the machine halted.
        let seconds = seconds as u32;
        info!("alarm: seconds={}", seconds);
        let now = kernel_hal::timer::timer_now();
        let owner = self.zircon_process().id();
        let (remaining_secs, arm) = {
            let mut slots = self.linux_process().itimers().lock();
            let slot = &mut slots[ITIMER_REAL];
            let remaining_secs = alarm_remaining_secs(slot_remaining(slot, now));
            let deadline =
                (seconds != 0).then(|| now.saturating_add(Duration::from_secs(seconds as u64)));
            let generation = rearm_itimer_slot(slot, deadline, Duration::ZERO);
            (
                remaining_secs,
                deadline.map(|deadline| (deadline, generation)),
            )
        };
        self.linux_process().itimers().cancel_real_timer();
        if let Some((deadline, generation)) = arm {
            arm_itimer(owner, ITIMER_REAL, deadline, generation);
        }
        Ok(remaining_secs)
    }

    /// `timer_create`: create a per-process POSIX interval timer. The notify
    /// signal comes from `sevp` (`struct sigevent`); a null `sevp` defaults to
    /// SIGALRM, `SIGEV_NONE` delivers no signal. The new timer id is written to
    /// `timerid` (an `int`, the kernel's `timer_t`).
    pub fn sys_timer_create(&self, clockid: usize, sevp: usize, timerid: usize) -> SysResult {
        let clock = match posix_timer_clock(clockid)? {
            PosixTimerClock::Cpu(cpu) => PosixTimerClock::Cpu(self.cpu_timer_clock(cpu)?),
            base => base,
        };
        let mut sigev = SIGEV_SIGNAL;
        let notify = if sevp == 0 {
            TimerNotify::SIGALRM_TO_PROCESS
        } else {
            // Every field of a `struct sigevent` sits at a different offset
            // to a 32-bit caller, and its first one is half as wide, so the
            // offsets live with the conversion in
            // [`crate::narrow::sigevent`] rather than here.
            let event = crate::narrow::sigevent::sigevent_get(self.narrow_abi(), sevp)?;
            sigev = event.notify;
            let proc = self.zircon_process();
            timer_notify_from_sigevent(&event, |tid| proc.get_child(tid).is_ok())?
        };
        // `posixtimer_init_sigqueue()`: the timer's signal entry is counted
        // against the caller's user for as long as the timer lives, and past
        // `RLIMIT_SIGPENDING` there is no timer (`EAGAIN`).
        let sigq = Charge::take(self.linux_process().signal_receiver(), false);
        let sigq = Some(sigq.ok_or(LxError::EAGAIN)?);
        ensure_posix_timers_die_with_their_owner();
        let timer = PosixTimer {
            _sigq: sigq,
            owner: self.zircon_process().id(),
            notify,
            clock,
            timens: linux_object::process::time_ns::TimensClock::of(clockid),
            interval: Duration::ZERO,
            next: Duration::ZERO,
            generation: 0,
            overrun: Overrun::default(),
            wheel: None,
            shown: TimerShownAs {
                clockid: clockid as i32,
                sigev,
            },
        };
        register_posix_timer(timer, |id| {
            let mut out: UserOutPtr<i32> = timerid.into();
            out.write(id as i32)?;
            Ok(())
        })?;
        Ok(0)
    }

    /// `timer_settime`: arm/disarm a timer. `it_value == 0` disarms; otherwise
    /// the timer fires at `it_value` (relative, or absolute with TIMER_ABSTIME)
    /// and then every `it_interval`.
    pub fn sys_timer_settime(
        &self,
        id: usize,
        flags: usize,
        new_value: UserInPtr<ITimerSpec>,
        old_value: UserOutPtr<ITimerSpec>,
    ) -> SysResult {
        self.timer_settime_at(id, flags, new_value, old_value, self.narrow_abi())
    }

    /// The core both `timer_settime` and `timer_settime64` (i386's 409)
    /// reach, with the width of the `struct itimerspec` handed in rather
    /// than asked of the process. See [`crate::compat32::time64`].
    pub(crate) fn timer_settime_at(
        &self,
        id: usize,
        flags: usize,
        new_value: UserInPtr<ITimerSpec>,
        mut old_value: UserOutPtr<ITimerSpec>,
        abi32: bool,
    ) -> SysResult {
        let owner = self.zircon_process().id();
        // `SYSCALL_DEFINE4(timer_settime)`: no new value at all is `EINVAL`,
        // before anything is read (`EFAULT` is for one that cannot be).
        if new_value.is_null() {
            return Err(LxError::EINVAL);
        }
        let spec = crate::narrow::narrow_get(abi32, &new_value)?;
        // Linux validates both timespecs of the itimerspec before arming.
        if !spec.interval.valid() || !spec.value.valid() {
            return Err(LxError::EINVAL);
        }
        // `do_timer_settime`: anything outside TIMER_ABSTIME is EINVAL.
        // Masking only the known bit used to arm a relative timer and answer
        // success when the caller asked for an unknown flag.
        let abs = timer_settime_abs(flags)?;
        let interval = timespec_to_duration(spec.interval);
        let init = timespec_to_duration(spec.value);
        // `common_timer_set`: an absolute expiry on a clock a time
        // namespace moves is on the caller's clock (`timens_ktime_to_host`),
        // and never so far back that it reads as a disarm.
        let init = match POSIX_TIMERS.lock().get(&id).filter(|t| t.owner == owner) {
            Some(t) if abs && !init.is_zero() && t.timens.is_some() => {
                linux_object::process::time_ns::current()
                    .to_host(t.timens, init)
                    .max(Duration::from_nanos(1))
            }
            _ => init,
        };
        let base = match posix_timer_clock_of(id, owner)? {
            PosixTimerClock::Base(base) => base,
            PosixTimerClock::Cpu(cpu) => {
                return self.cpu_timer_settime(
                    id,
                    cpu,
                    Arming {
                        abs,
                        init,
                        interval,
                    },
                    &mut old_value,
                    abi32,
                )
            }
        };
        // Both clocks read before the lock, so the deadline arithmetic
        // happens with the map held and no HAL call under it.
        let now = kernel_hal::timer::timer_now();
        let now_wall = kernel_hal::timer::wall_clock_now();
        let (old, arm) = set_posix_timer(id, owner, base, abs, init, interval, now, now_wall)?;
        // The owner is checked: take out the kernel timer of the arm before.
        let old_wheel = POSIX_TIMERS
            .lock()
            .get_mut(&id)
            .and_then(|t| t.wheel.take());
        if let Some(w) = old_wheel {
            kernel_hal::timer::timer_cancel(w);
        }
        stale::drop_signal_from_before(id, owner);
        // Same as `setitimer`: armed first, reported after. A faulting
        // `old_value` used to leave the timer recorded as due and never armed.
        commit_and_report_old_with(
            old,
            |old| crate::narrow::narrow_put_if_not_null(abi32, &mut old_value, old),
            || {
                if let Some((deadline, gen)) = arm {
                    arm_posix_timer(id, deadline, gen);
                }
                Ok(())
            },
        )?;
        Ok(0)
    }

    /// `timer_gettime`: report the time until next expiration and the interval.
    pub fn sys_timer_gettime(&self, id: usize, curr_value: usize) -> SysResult {
        self.timer_gettime_at(id, curr_value, self.narrow_abi())
    }

    /// The core both `timer_gettime` and `timer_gettime64` (i386's 408)
    /// reach, with the width of the `struct itimerspec` handed in rather
    /// than asked of the process. See [`crate::compat32::time64`].
    pub(crate) fn timer_gettime_at(&self, id: usize, curr_value: usize, abi32: bool) -> SysResult {
        let owner = self.zircon_process().id();
        if let PosixTimerClock::Cpu(cpu) = posix_timer_clock_of(id, owner)? {
            // `posix_cpu_timer_get`: all zeros once the task is gone.
            let out = match cpu_timer_target(self.zircon_process(), cpu) {
                Some((_, now)) => {
                    let timers = POSIX_TIMERS.lock();
                    let t = timers
                        .get(&id)
                        .filter(|t| t.owner == owner)
                        .ok_or(LxError::EINVAL)?;
                    cpu_timer_spec(t, now)
                }
                None => ITimerSpec::default(),
            };
            let mut p: UserOutPtr<ITimerSpec> = curr_value.into();
            crate::narrow::narrow_put(abi32, &mut p, out)?;
            return Ok(0);
        }
        let now = kernel_hal::timer::timer_now();
        let out = {
            let timers = POSIX_TIMERS.lock();
            let t = timers
                .get(&id)
                .filter(|t| t.owner == owner)
                .ok_or(LxError::EINVAL)?;
            let remaining = wall_timer_remaining(t.next, t.interval, t.notify.signo == 0, now);
            ITimerSpec {
                interval: TimeSpec::from_duration(t.interval),
                value: TimeSpec::from_duration(remaining),
            }
        };
        let mut p: UserOutPtr<ITimerSpec> = curr_value.into();
        crate::narrow::narrow_put(abi32, &mut p, out)?;
        Ok(0)
    }

    /// `timer_delete`: destroy a timer (cancels any pending fire via
    /// generation), and the signal it has waiting ([`stale`]).
    pub fn sys_timer_delete(&self, id: usize) -> SysResult {
        stale::delete_posix_timer(id, self.zircon_process().id())?;
        Ok(0)
    }

    /// `timer_getoverrun`: what the last signal of the timer that was taken
    /// carried in `si_overrun` ([`posix_timer_overrun`]).
    pub fn sys_timer_getoverrun(&self, id: usize) -> SysResult {
        let owner = self.zircon_process().id();
        Ok(posix_timer_overrun(id, owner)? as usize)
    }
}

impl Syscall<'_> {
    /// Whose CPU clock a timer on `clock` counts, by id, looked up once, at
    /// `timer_create` (`posix_cpu_timer_create` -> `pid_for_clock`): a
    /// thread clock names a thread of the caller's own process, and a
    /// process clock any process, by pid.
    fn cpu_timer_clock(&self, clock: CpuClock) -> Result<CpuClock, LxError> {
        let proc = self.zircon_process();
        let owner = match clock.owner {
            CpuClockOwner::Thread(0) => CpuClockOwner::Thread(self.thread.id() as usize),
            CpuClockOwner::Process(0) => CpuClockOwner::Process(proc.id() as usize),
            owner => owner,
        };
        let cpu = CpuClock {
            owner,
            kind: clock.kind,
        };
        cpu_timer_target(proc, cpu).ok_or(LxError::EINVAL)?;
        Ok(cpu)
    }

    /// `timer_settime` on a CPU clock (`posix_cpu_timer_set`): the expiry
    /// is a reading of that clock, and nothing arms the timer wheel; a
    /// thread of the process whose clock it is looks at it each time it
    /// comes back from user mode ([`run_cpu_timers`]). An expiry that has
    /// already gone by fires before this returns.
    fn cpu_timer_settime(
        &self,
        id: usize,
        cpu: CpuClock,
        arming: Arming,
        old_value: &mut UserOutPtr<ITimerSpec>,
        abi32: bool,
    ) -> SysResult {
        let Arming {
            abs,
            init,
            interval,
        } = arming;
        let owner = self.zircon_process().id();
        let (target, now) = cpu_timer_target(self.zircon_process(), cpu).ok_or(LxError::ESRCH)?;
        let old = set_cpu_timer(id, owner, &target, now, abs, init, interval)?;
        stale::drop_signal_from_before(id, owner);
        commit_and_report_old_with(
            old,
            |old| crate::narrow::narrow_put_if_not_null(abi32, old_value, old),
            || Ok(()),
        )?;
        run_cpu_timers(self.thread);
        Ok(0)
    }
}

/// What a `timer_settime` asks of a timer, as one value: Linux's
/// `it_value` and `it_interval` plus the one flag that can come with them.
///
/// Three arguments rather than a structure is what `cpu_timer_settime` had,
/// and with the width of the caller's `itimerspec` added it crossed clippy's
/// argument ceiling. Grouping them is the honest fix: they travel together
/// everywhere and they are exactly the contents of one `struct itimerspec`
/// once it has been decoded.
struct Arming {
    /// `TIMER_ABSTIME`: `init` is a time on the clock and not a length.
    abs: bool,
    /// `it_value`, the first expiry. Zero disarms.
    init: Duration,
    /// `it_interval`, every expiry after the first. Zero is one-shot.
    interval: Duration,
}

/// Point timer `id` of `owner`, on `base`'s clock, at `init` -- a length,
/// or with `abs` a time on that clock; zero disarms -- and then every
/// `interval`, with the monotonic and the wall clock reading `now` and
/// `now_wall`; and say what it was, and the deadline and generation to arm
/// the timer wheel with.
#[allow(clippy::too_many_arguments)]
fn set_posix_timer(
    id: usize,
    owner: KoID,
    base: ClockBase,
    abs: bool,
    init: Duration,
    interval: Duration,
    now: Duration,
    now_wall: Duration,
) -> Result<(ITimerSpec, Option<(Duration, u64)>), LxError> {
    let mut timers = POSIX_TIMERS.lock();
    let t = timers
        .get_mut(&id)
        .filter(|t| t.owner == owner)
        .ok_or(LxError::EINVAL)?;
    let remaining = t.next.checked_sub(now).unwrap_or(Duration::ZERO);
    let old = ITimerSpec {
        interval: TimeSpec::from_duration(t.interval),
        value: TimeSpec::from_duration(remaining),
    };
    // Bump the generation so any in-flight one-shot is dropped.
    t.generation += 1;
    t.interval = interval;
    t.overrun = Overrun::default();
    if init.is_zero() {
        t.next = Duration::ZERO;
        return Ok((old, None));
    }
    // `init` is a point on the timer's OWN clock when TIMER_ABSTIME is set,
    // and the kernel timer only takes monotonic deadlines.
    let deadline = timer_arm_deadline(base, abs, init, now, now_wall);
    // A periodic one counts its overruns from the expiry it was given, gone
    // by or not.
    (t.next, t.overrun.before_boot) = if abs && !interval.is_zero() {
        programmed_expiry(base, init, interval, now, now_wall)
    } else {
        (deadline, 0)
    };
    Ok((old, Some((deadline, t.generation))))
}

/// Point CPU timer `id` of `owner` at `init` on its clock, which belongs to
/// `target` and reads `now` -- a length, or with `abs` a reading of that
/// clock; zero disarms -- and then every `interval`; and say what it was.
fn set_cpu_timer(
    id: usize,
    owner: KoID,
    target: &Process,
    now: Duration,
    abs: bool,
    init: Duration,
    interval: Duration,
) -> Result<ITimerSpec, LxError> {
    let mut timers = POSIX_TIMERS.lock();
    let t = timers
        .get_mut(&id)
        .filter(|t| t.owner == owner)
        .ok_or(LxError::EINVAL)?;
    let old = cpu_timer_spec(t, now);
    t.generation += 1;
    t.interval = interval;
    t.overrun = Overrun::default();
    t.next = match (init.is_zero(), abs) {
        (true, _) => Duration::ZERO,
        (false, true) => init,
        (false, false) => now.saturating_add(init),
    };
    if !t.next.is_zero() {
        if let Some(lp) = target.try_linux() {
            lp.itimers().set_posix_cpu_armed(true);
        }
    }
    Ok(old)
}

/// The clock POSIX timer `id` of `owner` counts on, or `EINVAL` if `owner`
/// has no such timer.
fn posix_timer_clock_of(id: usize, owner: KoID) -> Result<PosixTimerClock, LxError> {
    POSIX_TIMERS
        .lock()
        .get(&id)
        .filter(|t| t.owner == owner)
        .map(|t| t.clock)
        .ok_or(LxError::EINVAL)
}

/// The process whose time CPU clock `cpu` counts, and what the clock reads
/// now; `None` once its task is gone. A thread clock names a thread of
/// `caller`, the process that made the timer, and a process clock any
/// process the pid table still has: a zombie, whose clock has stopped, is
/// one (`lookup_task` takes any task `find_task_by_vpid` finds), and a
/// child already collected by `wait4` is not, even while it is still in its
/// job finishing its teardown.
fn cpu_timer_target(caller: &Arc<Process>, cpu: CpuClock) -> Option<(Arc<Process>, Duration)> {
    let (proc, (user, sys)) = match cpu.owner {
        CpuClockOwner::Thread(tid) => {
            let thread = caller
                .get_child(tid as KoID)
                .ok()?
                .downcast_arc::<Thread>()
                .ok()?;
            (caller.clone(), thread_cpu_ns(&thread))
        }
        CpuClockOwner::Process(pid) => {
            let proc = if pid as KoID == caller.id() {
                caller.clone()
            } else {
                linux_object::process::find_task(pid as KoID)?
            };
            let times = proc.cpu_time_ns();
            (proc, times)
        }
    };
    Some((proc, Duration::from_nanos(cpu.kind.value_ns(user, sys))))
}

/// What `timer_gettime` reports as the time left on a wall-clock timer whose
/// next expiry is `next` (`ZERO`: disarmed), every `interval`, at `now`, as
/// `common_timer_get` works it out. A timer that is due and that the wheel
/// has not fired yet -- here the wheel can be hundreds of ms late -- is
/// still armed, and reads as 1 ns, "about to expire": only a disarmed timer
/// reads as zero, so that a program polling `timer_gettime` to see whether
/// its timer is still armed is not told it is not. The exception is
/// `SIGEV_NONE` (`sig_none`), whose expiry is never signalled: a one-shot
/// one "must return 0, when it is expired", and a periodic one is forwarded
/// (`timer_forward`) to its next period. The CPU-clock timers say the same
/// in [`cpu_timer_spec`].
fn wall_timer_remaining(
    next: Duration,
    interval: Duration,
    sig_none: bool,
    now: Duration,
) -> Duration {
    if next.is_zero() {
        return Duration::ZERO;
    }
    if next > now {
        return next - now;
    }
    match (sig_none, interval.is_zero()) {
        (true, true) => Duration::ZERO,
        (true, false) => forward_periodic(next, interval, now).0 - now,
        (false, _) => Duration::from_nanos(1),
    }
}

/// A CPU timer as `timer_gettime` reports it with its clock at `now`
/// (`__posix_cpu_timer_get`): one that is due and has not fired yet is
/// "just about to expire", 1 ns, not a disarmed timer's zero.
fn cpu_timer_spec(t: &PosixTimer, now: Duration) -> ITimerSpec {
    let value = match t.next {
        next if next.is_zero() => Duration::ZERO,
        next if next > now => next - now,
        _ => Duration::from_nanos(1),
    };
    ITimerSpec {
        interval: TimeSpec::from_duration(t.interval),
        value: TimeSpec::from_duration(value),
    }
}

/// What `timer_create(2)` was told to do on expiry: its `struct sigevent`,
/// decoded once by `good_sigevent`'s rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TimerNotify {
    /// Signal to deliver; 0 for `SIGEV_NONE`.
    signo: usize,
    /// `sigev_value`, handed back to the handler as `si_value`. glibc's
    /// `SIGEV_THREAD` helper thread keeps the timer it must run the
    /// callback for in here, so with it dropped no `SIGEV_THREAD` timer
    /// ever ran its function.
    value: usize,
    /// `SIGEV_THREAD_ID`: the one thread the signal goes to. `None` is a
    /// process-directed signal, like `kill(2)`.
    thread: Option<KoID>,
}

impl TimerNotify {
    /// A null `sevp`: `SIGALRM` to the process, `si_value` = the timer id
    /// (the kernel fills `sigev_value.sival_int` with it, timer_create(2)).
    const SIGALRM_TO_PROCESS: Self = TimerNotify {
        signo: Signal::SIGALRM as usize,
        value: 0,
        thread: None,
    };
}

const SIGEV_SIGNAL: i32 = 0;
const SIGEV_NONE: i32 = 1;
const SIGEV_THREAD: i32 = 2;
const SIGEV_THREAD_ID: i32 = 4;
const SIGRTMAX: i32 = 64;

/// `good_sigevent()`: which notifications a timer may be created with.
/// `SIGEV_THREAD_ID` names a thread of the caller's own process, or it is
/// `EINVAL`; the signal has to be a real one; `SIGEV_THREAD` reaches the
/// kernel only from a program bypassing libc, and is a plain signal there.
///
/// This used to take `sigev_signo` as it came (0 and 200 both "worked":
/// nothing was ever delivered), accept any `sigev_notify`, and read neither
/// `sigev_value` nor the thread id, so every timer fired at the process.
fn timer_notify_from_sigevent(
    event: &SigEvent,
    is_my_thread: impl Fn(KoID) -> bool,
) -> Result<TimerNotify, LxError> {
    let thread = match event.notify {
        SIGEV_NONE => {
            return Ok(TimerNotify {
                signo: 0,
                value: event.value,
                thread: None,
            })
        }
        SIGEV_SIGNAL | SIGEV_THREAD => None,
        SIGEV_THREAD_ID => {
            if event.thread_id <= 0 || !is_my_thread(event.thread_id as KoID) {
                return Err(LxError::EINVAL);
            }
            Some(event.thread_id as KoID)
        }
        _ => return Err(LxError::EINVAL),
    };
    if event.signo <= 0 || event.signo > SIGRTMAX {
        return Err(LxError::EINVAL);
    }
    Ok(TimerNotify {
        signo: event.signo as usize,
        value: event.value,
        thread,
    })
}

/// A per-process POSIX interval timer (`timer_create`).
struct PosixTimer {
    /// Its signal's entry, counted against its user while it exists; the
    /// expiries go in uncounted ([`SigQueue::send_timer`]).
    ///
    /// [`SigQueue::send_timer`]: linux_object::signal::queue::SigQueue::send_timer
    _sigq: Option<Charge>,
    /// Owning process KoID; a process may only operate on its own timers.
    owner: KoID,
    /// Where the expiry goes: signal, `si_value`, and which thread.
    notify: TimerNotify,
    /// The clock `timer_create`'s `clockid` names, which is what an
    /// absolute `timer_settime` counts against. The id used to be dropped
    /// on the floor (`_clockid`), so a `CLOCK_REALTIME` timer armed with
    /// `TIMER_ABSTIME` got a monotonic deadline of seconds-since-1970 and
    /// never fired. A CPU clock's owner is a pid or a tid, never the 0 that
    /// means the caller.
    clock: PosixTimerClock,
    /// Which of the clocks a time namespace moves the id names, if one:
    /// an absolute `timer_settime` on it is a time on the caller's clock.
    timens: Option<linux_object::process::time_ns::TimensClock>,
    /// Period for a periodic timer; `ZERO` = one-shot.
    interval: Duration,
    /// The next expiry; `ZERO` = disarmed. An absolute monotonic deadline,
    /// or on a CPU clock that clock's reading.
    next: Duration,
    /// Bumped by settime/delete to invalidate an already-scheduled one-shot
    /// (`timer_set` callbacks are not cancellable, so they check this).
    generation: u64,
    /// What `si_overrun` and `timer_getoverrun(2)` say about the expiries
    /// that went by without a signal of their own.
    overrun: Overrun,
    /// The kernel timer last set for it, taken out when it is re-armed
    /// (`timer_settime`) and when it goes (`timer_delete`, its owner's exit:
    /// `Drop`). A replaced one always expired silently (`generation`), but it
    /// stayed queued on its CPU's timer heap until its old deadline, one
    /// event and boxed closure per `timer_settime`.
    wheel: Option<kernel_hal::deadline::TimerId>,
    /// What `/proc/<pid>/timers` says it was made with.
    shown: TimerShownAs,
}

/// The `clockid` and `sigev_notify` a timer was made with, as
/// `/proc/<pid>/timers` prints them (`show_timer`).
#[derive(Debug, Clone, Copy, Default)]
struct TimerShownAs {
    clockid: i32,
    sigev: i32,
}

impl Drop for PosixTimer {
    fn drop(&mut self) {
        if let Some(id) = self.wheel.take() {
            kernel_hal::timer::timer_cancel(id);
        }
    }
}

lazy_static! {
    static ref POSIX_TIMERS: Mutex<BTreeMap<usize, PosixTimer>> = Mutex::new(BTreeMap::new());
}
static NEXT_TIMER_ID: AtomicUsize = AtomicUsize::new(1);

/// `CLOCK_TAI` (`posix_get_tai_timespec`): the wall clock plus the offset
/// `adjtimex(ADJ_TAI)` set, in whole seconds, which `ADJ_TAI` refuses to
/// make negative. Until a daemon sets it the two clocks agree, as on a
/// freshly booted Linux.
/// The `itimerval` a `setitimer` asks for, from what the caller passed.
///
/// A null `new_value` is NOT a fault: `sys_setitimer` takes it as an all-zero
/// `itimerval`, which disarms the timer, so `setitimer(which, NULL, &old)` is
/// the documented way to read the old value while cancelling (glibc's
/// `alarm(0)` on some ports, and every program that copied it). It used to be
/// `EFAULT` here, with the timer left running.
///
/// A value that is there is validated field by field, as `get_itimerval`
/// does: the microseconds have to be a fraction of a second and the seconds
/// must not be negative, on the value and on the interval alike, else
/// `EINVAL`.
fn itimer_request(new_value: Option<ITimerVal>) -> linux_object::error::LxResult<ITimerVal> {
    let val = new_value.unwrap_or_default();
    if !val.value.valid() || !val.interval.valid() {
        return Err(LxError::EINVAL);
    }
    Ok(val)
}

fn tai_time(wall: TimeSpec, tai_offset: i32) -> TimeSpec {
    TimeSpec {
        sec: wall.sec.wrapping_add(tai_offset.max(0) as usize),
        nsec: wall.nsec,
    }
}

/// The tail of `do_timer_create`: the timer goes into the table under a
/// fresh id, then the id goes to the caller through `deliver`, and if that
/// fails (`copy_to_user` of `created_timer_id`, `EFAULT`) the timer is
/// released again (`release_posix_timer(new_timer, IT_ID_SET)`), so a
/// failed `timer_create` creates nothing.
///
/// The timer was left in the table: `timer_create(clock, NULL, NULL)`
/// answered `EFAULT` and kept a timer nobody held an id for, one per
/// call, until the process exited or exec'd. A program probing whether
/// the call exists, or one handed a bad pointer, grew the table with each
/// try, and every timer of it was walked by each expiry and each exec.
fn register_posix_timer(
    timer: PosixTimer,
    deliver: impl FnOnce(usize) -> linux_object::error::LxResult<()>,
) -> linux_object::error::LxResult<()> {
    let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    POSIX_TIMERS.lock().insert(id, timer);
    if let Err(e) = deliver(id) {
        POSIX_TIMERS.lock().remove(&id);
        return Err(e);
    }
    Ok(())
}

/// Decode `timer_settime`'s `flags`: absolute or relative, or `EINVAL` for
/// any bit outside `TIMER_ABSTIME` (`do_timer_settime`).
fn timer_settime_abs(flags: usize) -> Result<bool, LxError> {
    if flags & !TIMER_ABSTIME != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(flags & TIMER_ABSTIME != 0)
}

fn timespec_to_duration(ts: TimeSpec) -> Duration {
    Duration::from_secs(ts.sec as u64) + Duration::from_nanos(ts.nsec as u64)
}

/// The CPU time of one thread, `(user, kernel)` nanoseconds, the way
/// `Process::cpu_time_ns` adds up a whole process's: both halves measured on
/// the CPU (`ThreadSwitchFuture::poll`), so a thread asleep in a syscall
/// adds nothing.
///
/// The kernel half used to be `/proc/perf`'s syscall accounting, and only a
/// process had one. That is the WALL time of one call in sixteen multiplied
/// by sixteen: a `waitpid` or a `nanosleep` that happened to be sampled
/// counted sixteen times what it slept, so a shell that had waited half a
/// second for a child had used seconds of CPU. And a thread's clock was its
/// user time alone, a quarter of a loop of syscalls.
fn thread_cpu_ns(thread: &Thread) -> (u64, u64) {
    (thread.get_time(), thread.get_sys_time())
}

/// `ITIMER_*` indices from the uapi.
const ITIMER_REAL: usize = 0;
const ITIMER_VIRTUAL: usize = 1;
const ITIMER_PROF: usize = 2;

/// The signal an expiring interval-timer slot delivers (setitimer(2)).
fn itimer_signo(which: usize) -> usize {
    match which {
        ITIMER_VIRTUAL => Signal::SIGVTALRM as usize,
        ITIMER_PROF => Signal::SIGPROF as usize,
        _ => Signal::SIGALRM as usize,
    }
}

/// Render a slot as the userspace `struct itimerval`: the reload interval plus
/// the time remaining until expiry (all zeros when disarmed). Pure, so the
/// remaining-time arithmetic is unit-testable.
fn itimerval_from_slot(slot: &ItimerSlot, now: Duration) -> ITimerVal {
    ITimerVal {
        interval: slot.interval.into(),
        value: slot_remaining(slot, now).into(),
    }
}

/// How much of `slot` is left at `now`; zero while it is disarmed.
///
/// One place, because the subtraction was written out twice -- here and in
/// [`Syscall::sys_alarm`], which is where `alarm(2)` gets the seconds it
/// returns. Round the wrong way and a caller is told how long the timer has
/// been *running* instead of how long it has left, a number that grows as the
/// deadline gets nearer, and the second copy had nothing asking it anything.
///
/// A slot whose deadline has gone by is one the wheel has not fired yet
/// (firing it moves or clears the deadline), so it is still armed and reads
/// as 1 µs: `itimer_get_remtime` (kernel/time/itimer.c) does `if
/// (hrtimer_active(timer)) { if (rem <= 0) rem = NSEC_PER_USEC; }`, and
/// `alarm(2)` then answers 1, never the 0 of no alarm pending. Linux's CPU
/// itimers (`get_cpu_itimer`) say one tick for the same case; 1 µs is the
/// same answer, armed and about to go off, in this kernel that has no tick.
fn slot_remaining(slot: &ItimerSlot, now: Duration) -> Duration {
    slot.deadline
        .map(|d| match d.checked_sub(now) {
            Some(left) if !left.is_zero() => left,
            _ => Duration::from_micros(1),
        })
        .unwrap_or_default()
}

/// The clock itimer `which` of `proc` counts on, read now: the
/// boot-monotonic one for ITIMER_REAL, and the process's CPU time for the
/// other two ([`cpu_itimer_now`]).
fn itimer_now(proc: &Process, which: usize) -> Duration {
    match which {
        ITIMER_REAL => kernel_hal::timer::timer_now(),
        _ => cpu_itimer_now(which, proc.cpu_time_ns()),
    }
}

/// What a CPU itimer reads in a process that has used `user` and `sys`
/// nanoseconds of CPU: ITIMER_VIRTUAL its user time, ITIMER_PROF the two
/// together.
fn cpu_itimer_now(which: usize, (user, sys): (u64, u64)) -> Duration {
    Duration::from_nanos(match which {
        ITIMER_VIRTUAL => user,
        _ => user.saturating_add(sys),
    })
}

/// `do_setitimer` on the slots: point `which` at `value` from `now` on its
/// own clock, then every `interval`, and say what it was and what the timer
/// wheel has to arm. That is ITIMER_REAL's expiry and nothing else: a CPU
/// timer's deadline is no point in time, the wheel would fire it on the wall
/// clock, and [`run_cpu_timers`] watches it instead.
fn set_itimer(
    itimers: &Itimers,
    which: usize,
    value: Duration,
    interval: Duration,
    now: Duration,
) -> (ITimerVal, Option<(Duration, u64)>) {
    let mut slots = itimers.lock();
    let slot = &mut slots[which];
    let old = itimerval_from_slot(slot, now);
    // A zero it_value disarms, whatever the interval says (POSIX).
    let deadline = (!value.is_zero()).then(|| now + value);
    let generation = rearm_itimer_slot(slot, deadline, interval);
    if which != ITIMER_REAL {
        if deadline.is_some() {
            itimers.set_cpu_armed(true);
        }
        return (old, None);
    }
    (old, deadline.map(|deadline| (deadline, generation)))
}

/// `run_posix_cpu_timers()`: the CPU timers `thread` running has moved.
/// It runs this each time it comes back from user mode, which for one that
/// makes no syscall is each tick of the timer interrupt -- what Linux checks
/// them on too.
///
/// Those of its process -- ITIMER_VIRTUAL, ITIMER_PROF and `RLIMIT_CPU` --
/// and the POSIX timers on its process's CPU clock and on its own
/// ([`run_posix_cpu_timers`]).
pub fn run_cpu_timers(thread: &Thread) {
    let proc = thread.proc();
    let Some(lp) = proc.try_linux() else {
        return;
    };
    let itimers = lp.itimers();
    if itimers.cpu_armed() {
        run_process_cpu_timers(proc, thread, lp, itimers);
    }
    if itimers.posix_cpu_armed() {
        run_posix_cpu_timers(proc, thread, itimers);
    }
}

/// ITIMER_VIRTUAL, ITIMER_PROF and `RLIMIT_CPU` of `proc`.
///
/// Both itimers counted on the wall clock, from the timer wheel, so a
/// profiler's SIGPROF came as fast asleep as busy, and a process went on
/// getting it while it waited. And `RLIMIT_CPU` was stored and nothing
/// looked at it: no SIGXCPU at the soft limit, no SIGKILL at the hard one,
/// so `ulimit -t` let a runaway loop run for ever.
fn run_process_cpu_timers(proc: &Process, thread: &Thread, lp: &LinuxProcess, itimers: &Itimers) {
    let cpu = proc.cpu_time_ns();
    let mut due = [None; 3];
    {
        // Everything is decided under the slots lock, the soft limit's move
        // included, so two threads back from user mode at once send one
        // signal between them.
        let mut slots = itimers.lock();
        let mut armed = false;
        for (i, &which) in [ITIMER_VIRTUAL, ITIMER_PROF].iter().enumerate() {
            let slot = &mut slots[which];
            if expire_cpu_slot(slot, cpu_itimer_now(which, cpu)) {
                due[i] = Signal::try_from(itimer_signo(which) as u8).ok();
            }
            armed |= slot.deadline.is_some();
        }
        if let Ok(limit) = lp.rlimit(RLIMIT_CPU, None, false) {
            match rlimit_cpu_due(limit, cpu.0.saturating_add(cpu.1)) {
                RlimitCpu::Within => {}
                RlimitCpu::Kill => due[2] = Some(Signal::SIGKILL),
                RlimitCpu::Xcpu => {
                    due[2] = Some(Signal::SIGXCPU);
                    // "send a SIGXCPU every second": the next one is a
                    // second on, and `getrlimit` says so.
                    let next = RLimit {
                        cur: limit.cur + 1,
                        max: limit.max,
                    };
                    let _ = lp.rlimit(RLIMIT_CPU, Some(next), true);
                }
            }
            armed |= limit.cur != RLIM_INFINITY;
        }
        itimers.set_cpu_armed(armed);
    }
    for signal in due.iter().flatten().copied() {
        let info = SigInfo::from_kernel(signal);
        // To the process, from the thread whose CPU time crossed the line:
        // it takes it when it can, so SIGPROF samples the threads that run.
        let _ = linux_object::process::send_signal_to_process_from_thread(
            proc.id() as usize,
            thread.id(),
            signal,
            Some(info),
        );
    }
}

/// The POSIX timers on `proc`'s CPU clock and on `thread`'s
/// (`check_thread_timers` and `check_process_timers` for `timer_create(2)`).
/// Another thread's own timers wait for that thread to run, which is the
/// only thing that moves its clock.
///
/// They counted on the monotonic clock, from the timer wheel: a timer on
/// `CLOCK_PROCESS_CPUTIME_ID` or `CLOCK_THREAD_CPUTIME_ID` -- Go's CPU
/// profiler arms one on each thread's clock -- went off as often asleep as
/// busy.
///
/// The table is the whole system's, so the walk costs every timer in it;
/// it is taken only while `proc` has one of these armed.
fn run_posix_cpu_timers(proc: &Process, thread: &Thread, itimers: &Itimers) {
    let pid = proc.id() as usize;
    let tid = thread.id() as usize;
    let (process_ns, thread_ns) = (proc.cpu_time_ns(), thread_cpu_ns(thread));
    let mut due = Vec::new();
    {
        let mut timers = POSIX_TIMERS.lock();
        let mut armed = false;
        for (&id, t) in timers.iter_mut() {
            let PosixTimerClock::Cpu(cpu) = t.clock else {
                continue;
            };
            let (user, sys) = match cpu.owner {
                CpuClockOwner::Process(p) if p == pid => process_ns,
                CpuClockOwner::Thread(x) if x == tid => thread_ns,
                // A thread clock is one of its timer's own process.
                CpuClockOwner::Thread(_) if t.owner == proc.id() => {
                    armed |= !t.next.is_zero();
                    continue;
                }
                _ => continue,
            };
            let now = Duration::from_nanos(cpu.kind.value_ns(user, sys));
            if let Some(expiry) = expire_cpu_posix_timer(t, now) {
                due.push((id, t.generation, t.owner, t.notify, expiry));
            }
            armed |= !t.next.is_zero();
        }
        itimers.set_posix_cpu_armed(armed);
    }
    for (id, gen, owner, notify, expiry) in due {
        signal_posix_timer_expiry(id, gen, owner, notify, expiry);
    }
}

/// One look at CPU timer `t` whose clock reads `now`: its expiry if it has
/// gone off, with a periodic one moved past `now` (`bump_cpu_timer`) and a
/// one-shot disarmed.
fn expire_cpu_posix_timer(t: &mut PosixTimer, now: Duration) -> Option<Expiry> {
    if t.next.is_zero() || t.next > now {
        return None;
    }
    let overrun = if t.interval.is_zero() {
        t.next = Duration::ZERO;
        0
    } else {
        let (next, overrun) = forward_periodic(t.next, t.interval, now);
        t.next = next;
        overrun
    };
    Some(t.overrun.expiry(overrun))
}

/// One look at a CPU itimer slot whose clock reads `now`: whether it has
/// gone off, and if so its next expiry, one interval on or none
/// (`check_cpu_itimer`: one period a look, so a slot that fell behind goes
/// off again at the next look, where the wall-clock slots skip ahead).
fn expire_cpu_slot(slot: &mut ItimerSlot, now: Duration) -> bool {
    match slot.deadline {
        Some(expiry) if expiry <= now => {
            slot.deadline = (!slot.interval.is_zero()).then(|| expiry + slot.interval);
            true
        }
        _ => false,
    }
}

/// Where a process that has used `cpu_ns` of CPU stands against its
/// `RLIMIT_CPU`, in seconds (`check_process_timers`): SIGKILL at the hard
/// limit, SIGXCPU at the soft one.
#[derive(Debug, PartialEq, Eq)]
enum RlimitCpu {
    Within,
    Xcpu,
    Kill,
}

fn rlimit_cpu_due(limit: RLimit, cpu_ns: u64) -> RlimitCpu {
    let reached = |secs: u64| secs != RLIM_INFINITY && cpu_ns >= secs.saturating_mul(1_000_000_000);
    if reached(limit.max) {
        RlimitCpu::Kill
    } else if reached(limit.cur) {
        RlimitCpu::Xcpu
    } else {
        RlimitCpu::Within
    }
}

/// Point `slot` at a new expiry (`None` disarms) and give it a generation
/// that no slot of any process has had: what the timer armed for it carries.
///
/// The generation was the slot's own count from 0, so every process that ran
/// the same code went through the same numbers, and the expiry finds its slot
/// by pid, which is recycled. A dead process's alarm still pending matched the
/// slot of whoever had been handed its pid and fired at it: `signal-probe`
/// sections died of SIGALRM well inside their own 20 s alarm.
fn rearm_itimer_slot(slot: &mut ItimerSlot, deadline: Option<Duration>, interval: Duration) -> u64 {
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    slot.generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    slot.deadline = deadline;
    slot.interval = if deadline.is_some() {
        interval
    } else {
        Duration::ZERO
    };
    slot.generation
}

/// Schedule the one-shot that fires itimer `which` of process `owner` at
/// `deadline`, valid only while the slot's generation still matches `gen`
/// (the same protocol as [`arm_posix_timer`]). A periodic timer re-arms
/// itself from the callback; the process is looked up by id each time, so an
/// exited process fails the lookup, or finds the process its pid went to,
/// whose slot never has `gen` (see [`rearm_itimer_slot`]), and the chain stops
/// without the timer wheel keeping the process object alive.
///
/// The kernel timer is put on record in the process's [`Itimers`] so that a
/// re-arm or disarm can take it out (see `Itimers::cancel_real_timer`).
/// Replaced, not cancelled, from the callback: the one on record then is
/// the one running.
fn arm_itimer(owner: KoID, which: usize, deadline: Duration, gen: u64) {
    let id = kernel_hal::timer::timer_set_cancellable(
        deadline,
        Box::new(move |now| {
            if let Some(next) = expire_itimer(owner, which, gen, now) {
                arm_itimer(owner, which, next, gen);
            }
        }),
    );
    if which == ITIMER_REAL {
        if let Some(proc) = ROOT_JOB.find_process(owner) {
            if let Some(lp) = proc.try_linux() {
                lp.itimers().set_real_timer(id, gen);
            }
        }
    }
}

/// The largest overrun count `timer_getoverrun(2)` and `si_overrun` report
/// (`DELAYTIMER_MAX`, `i32::MAX` on Linux).
const DELAYTIMER_MAX: u32 = i32::MAX as u32;

/// Where a periodic timer whose expiry was at `expiry` fires next, given
/// that the wheel got to it at `now`, and how many periods went by in
/// between without a signal of their own: `hrtimer_forward`. Drift-free
/// (the next expiry is a whole number of periods after the programmed
/// one), and never in the past.
///
/// Both timer callbacks used to step exactly one period from the
/// programmed expiry, whatever the time was: a process stopped for ten
/// seconds with a 1 ms timer got its next expiry 9 999 ms in the past, and
/// the wheel fired it again at once, and again, ten thousand back-to-back
/// expiries -- one signal per missed period, each `timer_set` with a
/// deadline already gone -- where Linux delivers ONE, with `si_overrun` and
/// `timer_getoverrun(2)` saying how many were skipped.
fn forward_periodic(expiry: Duration, interval: Duration, now: Duration) -> (Duration, u32) {
    let next = expiry + interval;
    if next > now {
        return (next, 0);
    }
    // `now - expiry` whole periods have gone by since the programmed
    // expiry; the first one is the expiry that fires now, the rest are
    // overruns, and the next expiry is the period after all of them.
    let elapsed = now - expiry;
    let periods = elapsed.as_nanos() / interval.as_nanos();
    let overrun = periods.min(DELAYTIMER_MAX as u128) as u32;
    // Saturating all the way: `interval` comes from userspace.
    let advance = (periods + 1).saturating_mul(interval.as_nanos());
    let advance = Duration::from_nanos(advance.min(u64::MAX as u128) as u64);
    (expiry.saturating_add(advance), overrun)
}

/// One expiry of the `setitimer(2)` slot `which` of `owner`, at `now`:
/// deliver its signal and say when it fires next, if it is periodic.
/// Nothing if the slot was re-armed or disarmed since (`gen`).
fn expire_itimer(owner: KoID, which: usize, gen: u64, now: Duration) -> Option<Duration> {
    let mut fire = false;
    let mut rearm = None;
    if let Some(proc) = ROOT_JOB.find_process(owner) {
        if let Some(lp) = proc.try_linux() {
            let mut slots = lp.itimers().lock();
            let slot = &mut slots[which];
            if slot.generation == gen {
                if let Some(expiry) = slot.deadline {
                    fire = true;
                    if slot.interval.is_zero() {
                        slot.deadline = None;
                    } else {
                        let (next, _overrun) = forward_periodic(expiry, slot.interval, now);
                        slot.deadline = Some(next);
                        rearm = Some(next);
                    }
                }
            }
        }
    }
    if fire {
        if let Some((signal, info)) = itimer_expiry_signal(which) {
            deliver_timer_signal(owner, None, signal, info);
        }
    }
    rearm
}

/// Disarm and delete every POSIX timer owned by `owner`, returning how many
/// there were.
///
/// `execve` must do this: timer_create(2) says timers "are not inherited by a
/// child created via fork(2), and are disarmed and deleted during an
/// execve(2)", and Linux does it in `begin_new_exec()` -> `exit_itimers()`.
/// Left behind, a timer keeps firing at the same pid -- which past the exec
/// is a DIFFERENT program. The new image takes a `SIGALRM`, or whatever
/// signal the old one registered, from a timer it never created, and the
/// default action for those is to die.
///
/// Dropping the entry is all the disarming needed: an already-scheduled
/// one-shot looks itself up by id when it fires (see `arm_posix_timer`) and
/// finds nothing.
///
/// Interval timers (`setitimer`) are deliberately NOT touched here:
/// setitimer(2) says those ARE preserved across an `execve`.
/// `owner`'s POSIX timers as `/proc/<pid>/timers` lists them, by id.
fn posix_timers_shown(owner: KoID) -> Vec<linux_object::fs::TimerShown> {
    let timers = POSIX_TIMERS.lock();
    timers
        .iter()
        .filter(|(_, t)| t.owner == owner)
        .map(|(&id, t)| linux_object::fs::TimerShown {
            id,
            signo: t.notify.signo,
            value: t.notify.value,
            notify: t.shown.sigev,
            target: t.notify.thread.unwrap_or(owner),
            clockid: t.shown.clockid,
        })
        .collect()
}

pub fn drop_posix_timers_of(owner: KoID) -> usize {
    let mut timers = POSIX_TIMERS.lock();
    let before = timers.len();
    timers.retain(|_, t| t.owner != owner);
    before - timers.len()
}

/// Whether the process-exit hook that deletes a dead process's timers is in
/// place. Registered on the first `timer_create`, once: `linux-object` runs its
/// exit hooks from the `PROCESS_TERMINATED` callback and cannot name this
/// crate's table itself.
static EXIT_HOOK_REGISTERED: AtomicBool = AtomicBool::new(false);

/// `exit_itimers()` in `do_exit()`: a process's POSIX timers die with it.
///
/// They did not. The table is keyed by the owner's pid and nothing consulted
/// it when a process ended, so a timer outlived its creator: a periodic one
/// went on re-arming itself from its own callback and firing a signal at the
/// dead pid on every period, for as long as the machine stayed up, and every
/// one-shot or disarmed entry stayed in the table. A program that runs on a
/// `timer_create` tick and is started and killed a few hundred times leaves
/// that many timers ticking behind it.
fn ensure_posix_timers_die_with_their_owner() {
    if !EXIT_HOOK_REGISTERED.swap(true, Ordering::AcqRel) {
        linux_object::process::register_process_exit_hook(|pid| {
            drop_posix_timers_of(pid);
        });
        linux_object::fs::register_timers_reporter(posix_timers_shown);
    }
}

/// Whether `pid` is a live process: present and not yet exited. A zombie
/// counts as dead, because Linux deletes the timers in `do_exit`, before the
/// parent has reaped anything.
fn process_is_alive(pid: KoID) -> bool {
    ROOT_JOB
        .find_process(pid)
        .is_some_and(|p| !matches!(p.status(), Status::Exited(_)))
}

/// What an expiring `setitimer(2)` slot delivers: its signal, sent by the
/// kernel with nobody behind it (`it_real_fn` -> `SEND_SIG_PRIV`: `SI_KERNEL`,
/// pid and uid 0).
fn itimer_expiry_signal(which: usize) -> Option<(Signal, SigInfo)> {
    let signal = Signal::try_from(itimer_signo(which) as u8).ok()?;
    Some((signal, SigInfo::from_kernel(signal)))
}

/// What an expiring POSIX timer delivers: `SI_TIMER` with the timer's id
/// and the `sigev_value` it was created with (`posix_timer_event` ->
/// `send_sigqueue`), or nothing for `SIGEV_NONE`.
fn posix_timer_expiry_signal(
    id: usize,
    notify: TimerNotify,
    overrun: u32,
) -> Option<(Signal, SigInfo)> {
    if notify.signo == 0 {
        return None;
    }
    let signal = Signal::try_from(notify.signo as u8).ok()?;
    let overrun = overrun.min(DELAYTIMER_MAX) as i32;
    Some((
        signal,
        SigInfo::timer(signal, id as i32, overrun, notify.value),
    ))
}

/// Deliver an expired timer's signal, once: to the process (`kill_pid_info`:
/// one thread that has it unblocked, else pending on the process until one
/// does) or, for `SIGEV_THREAD_ID`, to the one thread the timer named.
///
/// This used to set the bit on EVERY thread of the process, straight into
/// the pending set, with no `siginfo_t` and without the disposition being
/// looked at: a threaded program with a `SIGALRM` or `SIGPROF` handler ran
/// it once per thread per expiry, and one `alarm(2)` came back as `EINTR`
/// in every thread's blocking syscall at once.
///
/// A POSIX timer's expiry (`SI_TIMER`, which only this kernel builds here)
/// goes in the timer's own entry (`posixtimer_send_sigqueue`); an interval
/// timer's is an ordinary send (`it_real_fn` -> `kill_pid_info`).
fn deliver_timer_signal(owner: KoID, target: Option<KoID>, signal: Signal, info: SigInfo) {
    use linux_object::process::{send_signal_to_process_with_info, send_timer_signal_to_process};
    match target {
        None if info.code == SignalCode::TIMER => {
            let _ = send_timer_signal_to_process(owner as usize, signal, info);
        }
        None => {
            let _ = send_signal_to_process_with_info(owner as usize, signal, Some(info));
        }
        Some(tid) => {
            // The thread may be gone by now: a timer is deleted with its
            // process, not with one of its threads, and Linux drops the
            // signal then too.
            if let Some(proc) = ROOT_JOB.find_process(owner) {
                if let Ok(obj) = proc.get_child(tid) {
                    if let Ok(thread) = obj.downcast_arc::<Thread>() {
                        thread.lock_linux().send_timer_signal(signal, info);
                        linux_object::process::wake_signal_sleeper(&thread);
                    }
                }
            }
        }
    }
}

/// Schedule the one-shot that fires timer `id` at `deadline`, valid only while
/// the timer still exists and its generation matches `gen`. A periodic timer
/// re-arms itself from the callback.
fn arm_posix_timer(id: usize, deadline: Duration, gen: u64) {
    let wheel = kernel_hal::timer::timer_set_cancellable(
        deadline,
        Box::new(move |now| {
            if let Some(next) = expire_posix_timer(id, gen, now) {
                arm_posix_timer(id, next, gen);
            }
        }),
    );
    // On record, or out again if the timer was re-armed or deleted in the
    // meantime. Replaced, not cancelled, from the callback: the one on
    // record then is the one running.
    let stale = {
        let mut timers = POSIX_TIMERS.lock();
        match timers.get_mut(&id) {
            Some(t) if t.generation == gen => {
                t.wheel = wheel;
                None
            }
            _ => wheel,
        }
    };
    if let Some(w) = stale {
        kernel_hal::timer::timer_cancel(w);
    }
}

/// One expiry of POSIX timer `id`, at `now`: tell its owner
/// ([`signal_posix_timer_expiry`]), and say when it fires next if it is
/// periodic. Nothing if the timer was deleted or re-armed since (`gen`).
fn expire_posix_timer(id: usize, gen: u64, now: Duration) -> Option<Duration> {
    // The owner first, and outside the table's lock: `find_process` takes the
    // job's. A timer whose owner has died since it was armed (the exit hook
    // and this callback can race) is deleted here instead of fired, and a
    // periodic one is not re-armed: nothing is left to receive its signal.
    let owner = POSIX_TIMERS
        .lock()
        .get(&id)
        .filter(|t| t.generation == gen)
        .map(|t| t.owner)?;
    if !process_is_alive(owner) {
        POSIX_TIMERS.lock().remove(&id);
        return None;
    }
    let mut fire = None;
    let mut rearm = None;
    {
        let mut timers = POSIX_TIMERS.lock();
        if let Some(t) = timers.get_mut(&id) {
            if t.generation == gen {
                let overrun = if t.interval.is_zero() {
                    t.next = Duration::ZERO;
                    0
                } else {
                    let (next, overrun) = next_periodic(t.next, t.interval, now);
                    t.next = next;
                    rearm = Some(next);
                    overrun
                };
                fire = Some((t.owner, t.notify, t.overrun.expiry(overrun)));
            }
        }
    }
    if let Some((owner, notify, expiry)) = fire {
        signal_posix_timer_expiry(id, gen, owner, notify, expiry);
    }
    rearm
}

/// `struct timezone` of gettimeofday(2)/settimeofday(2): minutes WEST of
/// Greenwich, and the DST rule nobody uses any more.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeZone {
    /// `tz_minuteswest`
    pub minuteswest: i32,
    /// `tz_dsttime`
    pub dsttime: i32,
}

lazy_static! {
    /// `sys_tz`: what the last `settimeofday` with a timezone stored, read
    /// back by `gettimeofday`.
    static ref SYS_TZ: Mutex<TimeZone> = Mutex::new(TimeZone::default());
}

/// `do_sys_settimeofday64`'s `static int firsttime = 1`: the first timezone
/// ever set may warp the clock, and only the first.
static TZ_FIRST_TIME: AtomicBool = AtomicBool::new(true);

/// `KTIME_SEC_MAX`: the largest second a `ktime_t` holds.
const KTIME_SEC_MAX: i64 = i64::MAX / 1_000_000_000;

/// `timespec64_valid_settod`: a time the wall clock may be set to. The raw
/// words come from the user as unsigned, so they are judged as the signed
/// values they are on the wire: a negative second or nanosecond is EINVAL,
/// not a date in the year 584 billion, and a nanosecond of a billion or more
/// is EINVAL rather than a second silently carried.
pub(crate) fn settod_time(sec: usize, nsec: usize) -> Result<Duration, LxError> {
    let (sec, nsec) = (sec as i64, nsec as i64);
    if !(0..1_000_000_000).contains(&nsec) || !(0..=KTIME_SEC_MAX).contains(&sec) {
        return Err(LxError::EINVAL);
    }
    Ok(Duration::new(sec as u64, nsec as u32))
}

/// `settimeofday`'s `tv_usec * NSEC_PER_USEC` fed to [`settod_time`]: a
/// microsecond of a million or more, or a negative one, is EINVAL.
pub(crate) fn settod_timeval(sec: usize, usec: usize) -> Result<Duration, LxError> {
    let usec = usec as i64;
    if !(0..1_000_000).contains(&usec) {
        return Err(LxError::EINVAL);
    }
    settod_time(sec, (usec * 1_000) as usize)
}

/// What a `settimeofday(tv, tz)` ends up doing, decided as
/// `do_sys_settimeofday64` does once the time is valid and the caller is
/// allowed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SettimeofdayPlan {
    /// The value to set the wall clock to, if any.
    pub clock: Option<Duration>,
    /// The timezone to store as `sys_tz`, if any.
    pub tz: Option<TimeZone>,
}

/// ```c
/// if (tz) {
///         /* Verify we're within the +-15 hrs range */
///         if (tz->tz_minuteswest > 15*60 || tz->tz_minuteswest < -15*60)
///                 return -EINVAL;
///         sys_tz = *tz;
///         update_vsyscall_tz();
///         if (firsttime) {
///                 firsttime = 0;
///                 if (!tv)
///                         timekeeping_warp_clock();
///         }
/// }
/// if (tv)
///         return do_settimeofday64(tv);
/// ```
///
/// The warp (`timekeeping_warp_clock`) adds `tz_minuteswest * 60` seconds to
/// the clock: a clock that was set from an RTC keeping local time becomes
/// UTC. `first_time` is the `firsttime` static, consumed by the first call
/// that carries a timezone whether or not it warps.
pub(crate) fn settimeofday_plan(
    tv: Option<Duration>,
    tz: Option<TimeZone>,
    first_time: &AtomicBool,
    now: Duration,
) -> Result<SettimeofdayPlan, LxError> {
    let mut clock = tv;
    if let Some(tz) = tz {
        if !(-15 * 60..=15 * 60).contains(&tz.minuteswest) {
            return Err(LxError::EINVAL);
        }
        if first_time.swap(false, Ordering::SeqCst) && tv.is_none() && tz.minuteswest != 0 {
            let adjust = tz.minuteswest as i64 * 60;
            clock = Some(if adjust >= 0 {
                now.saturating_add(Duration::from_secs(adjust as u64))
            } else {
                now.saturating_sub(Duration::from_secs(adjust.unsigned_abs()))
            });
        }
    }
    Ok(SettimeofdayPlan { clock, tz })
}

#[cfg(test)]
mod settimeofday_tests {
    use super::*;

    const HOUR: u64 = 3600;

    fn tz(minuteswest: i32) -> TimeZone {
        TimeZone {
            minuteswest,
            dsttime: 0,
        }
    }

    #[test]
    fn timezone_matches_the_c_struct() {
        assert_eq!(core::mem::size_of::<TimeZone>(), 8);
        assert_eq!(core::mem::offset_of!(TimeZone, dsttime), 4);
    }

    #[test]
    fn a_time_is_judged_as_the_signed_value_on_the_wire() {
        assert_eq!(
            settod_time(1_700_000_000, 999_999_999),
            Ok(Duration::new(1_700_000_000, 999_999_999))
        );
        assert_eq!(settod_time(0, 0), Ok(Duration::ZERO));
        // `tv_nsec` of a billion is not "one more second".
        assert_eq!(settod_time(5, 1_000_000_000), Err(LxError::EINVAL));
        // Negative, as the C long the user wrote, not as a huge usize.
        assert_eq!(settod_time(5, (-1i64) as usize), Err(LxError::EINVAL));
        assert_eq!(settod_time((-1i64) as usize, 0), Err(LxError::EINVAL));
        assert_eq!(
            settod_time((KTIME_SEC_MAX + 1) as usize, 0),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            settod_time(KTIME_SEC_MAX as usize, 0),
            Ok(Duration::from_secs(KTIME_SEC_MAX as u64))
        );
    }

    #[test]
    fn a_timeval_is_judged_in_microseconds() {
        assert_eq!(
            settod_timeval(7, 999_999),
            Ok(Duration::new(7, 999_999_000))
        );
        assert_eq!(settod_timeval(7, 1_000_000), Err(LxError::EINVAL));
        assert_eq!(settod_timeval(7, (-1i64) as usize), Err(LxError::EINVAL));
        assert_eq!(settod_timeval((-1i64) as usize, 0), Err(LxError::EINVAL));
        // A microsecond count whose thousandfold wraps a 64-bit word back
        // into range is still out of range.
        assert_eq!(settod_timeval(7, 1 << 62), Err(LxError::EINVAL));
    }

    #[test]
    fn the_timezone_must_be_within_fifteen_hours_of_greenwich() {
        let first = AtomicBool::new(false);
        let now = Duration::from_secs(1_000_000);
        assert_eq!(
            settimeofday_plan(None, Some(tz(15 * 60)), &first, now),
            Ok(SettimeofdayPlan {
                clock: None,
                tz: Some(tz(15 * 60))
            })
        );
        assert_eq!(
            settimeofday_plan(None, Some(tz(-15 * 60)), &first, now),
            Ok(SettimeofdayPlan {
                clock: None,
                tz: Some(tz(-15 * 60))
            })
        );
        assert_eq!(
            settimeofday_plan(None, Some(tz(15 * 60 + 1)), &first, now),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            settimeofday_plan(None, Some(tz(-15 * 60 - 1)), &first, now),
            Err(LxError::EINVAL)
        );
        // A bad timezone refuses the whole call, the time included.
        assert_eq!(
            settimeofday_plan(Some(now), Some(tz(9999)), &first, now),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn busybox_hwclock_sets_the_time_and_the_timezone_in_one_call() {
        // `to_sys_clock`: `settimeofday(&tv, &tz)` with `tz_minuteswest =
        // timezone / 60`. The clock is set to `tv`, not warped, and the
        // timezone is stored; the first-time warp is spent.
        let first = AtomicBool::new(true);
        let now = Duration::from_secs(1_000_000);
        let rtc = Duration::from_secs(1_700_000_000);
        assert_eq!(
            settimeofday_plan(Some(rtc), Some(tz(-60)), &first, now),
            Ok(SettimeofdayPlan {
                clock: Some(rtc),
                tz: Some(tz(-60))
            })
        );
        assert!(!first.load(Ordering::SeqCst));
        // A later `hwclock --systz` no longer warps.
        assert_eq!(
            settimeofday_plan(None, Some(tz(-60)), &first, now),
            Ok(SettimeofdayPlan {
                clock: None,
                tz: Some(tz(-60))
            })
        );
    }

    #[test]
    fn the_first_timezone_without_a_time_warps_the_clock_once() {
        // `hwclock --systz` on a machine whose RTC keeps local time: the
        // clock was set from it as if it were UTC, and CET (one hour EAST,
        // so `tz_minuteswest` is -60) means it reads an hour ahead. The warp
        // subtracts that hour; a zone west of Greenwich adds.
        let now = Duration::from_secs(10 * HOUR);
        let first = AtomicBool::new(true);
        assert_eq!(
            settimeofday_plan(None, Some(tz(-60)), &first, now),
            Ok(SettimeofdayPlan {
                clock: Some(Duration::from_secs(9 * HOUR)),
                tz: Some(tz(-60))
            })
        );
        // Only once: the second call stores the zone and leaves the clock.
        assert_eq!(
            settimeofday_plan(None, Some(tz(-60)), &first, now),
            Ok(SettimeofdayPlan {
                clock: None,
                tz: Some(tz(-60))
            })
        );
        let first = AtomicBool::new(true);
        assert_eq!(
            settimeofday_plan(None, Some(tz(300)), &first, now),
            Ok(SettimeofdayPlan {
                clock: Some(Duration::from_secs(15 * HOUR)),
                tz: Some(tz(300))
            })
        );
        // Greenwich itself has nothing to warp, and a clock that cannot go
        // below zero stops there.
        let first = AtomicBool::new(true);
        assert_eq!(
            settimeofday_plan(None, Some(tz(0)), &first, now),
            Ok(SettimeofdayPlan {
                clock: None,
                tz: Some(tz(0))
            })
        );
        let first = AtomicBool::new(true);
        assert_eq!(
            settimeofday_plan(None, Some(tz(-15 * 60)), &first, Duration::from_secs(HOUR)),
            Ok(SettimeofdayPlan {
                clock: Some(Duration::ZERO),
                tz: Some(tz(-15 * 60))
            })
        );
    }

    #[test]
    fn a_time_alone_sets_the_clock_and_touches_no_timezone() {
        let first = AtomicBool::new(true);
        let t = Duration::from_secs(1_700_000_000);
        assert_eq!(
            settimeofday_plan(Some(t), None, &first, Duration::ZERO),
            Ok(SettimeofdayPlan {
                clock: Some(t),
                tz: None
            })
        );
        // Without a timezone the first-time warp is still available.
        assert!(first.load(Ordering::SeqCst));
        // Nothing at all is a successful nothing.
        assert_eq!(
            settimeofday_plan(None, None, &first, Duration::ZERO),
            Ok(SettimeofdayPlan {
                clock: None,
                tz: None
            })
        );
    }
}

#[cfg(test)]
mod cpu_timer_tests;

#[cfg(test)]
mod rusage_tests;

#[cfg(test)]
mod sigq_tests;

#[cfg(test)]
mod alarm_tests;

#[cfg(test)]
mod itimer_tests {
    use super::*;

    #[test]
    fn disarmed_slot_reads_all_zeros() {
        let slot = ItimerSlot::default();
        let v = itimerval_from_slot(&slot, Duration::from_secs(100));
        assert_eq!((v.value.sec, v.value.usec), (0, 0));
        assert_eq!((v.interval.sec, v.interval.usec), (0, 0));
    }

    #[test]
    fn armed_slot_reports_remaining_and_interval() {
        let slot = ItimerSlot {
            interval: Duration::from_millis(1500),
            deadline: Some(Duration::from_secs(10)),
            generation: 3,
        };
        let v = itimerval_from_slot(&slot, Duration::from_millis(7750));
        // 10s - 7.75s = 2.25s remaining.
        assert_eq!((v.value.sec, v.value.usec), (2, 250_000));
        assert_eq!((v.interval.sec, v.interval.usec), (1, 500_000));
    }

    #[test]
    fn an_expired_deadline_not_yet_fired_reads_as_one_microsecond() {
        let slot = ItimerSlot {
            interval: Duration::ZERO,
            deadline: Some(Duration::from_secs(5)),
            generation: 1,
        };
        // Past its deadline and not fired yet: still armed, so 1 µs
        // (`itimer_get_remtime`), not a disarmed timer's zero.
        let v = itimerval_from_slot(&slot, Duration::from_secs(9));
        assert_eq!((v.value.sec, v.value.usec), (0, 1));
        // Only a disarmed slot reads as zero.
        let disarmed = ItimerSlot {
            deadline: None,
            ..slot
        };
        let v = itimerval_from_slot(&disarmed, Duration::from_secs(9));
        assert_eq!((v.value.sec, v.value.usec), (0, 0));
    }

    #[test]
    fn itimer_slots_deliver_their_own_signals() {
        assert_eq!(itimer_signo(ITIMER_REAL), Signal::SIGALRM as usize);
        assert_eq!(itimer_signo(ITIMER_VIRTUAL), Signal::SIGVTALRM as usize);
        assert_eq!(itimer_signo(ITIMER_PROF), Signal::SIGPROF as usize);
    }
}

#[cfg(test)]
mod adjtimex_tests {
    extern crate std;
    use super::*;

    /// `NTP_STATE` is one global kernel state and cargo runs a crate's tests in
    /// threads, so every test that resets it takes this first.
    ///
    /// Without it `frequency_roundtrips` failed about 4% of runs on its own and
    /// once in a hundred full-suite runs: it writes a frequency and reads it
    /// back, and a neighbour's `*NTP_STATE.lock() = NtpState::default()` landing
    /// in between makes the readback 0. That reads as a real regression in
    /// `adjtimex` and is not one. CI runs with `--test-threads=1`, so it never
    /// sees any of this.
    static LOCK: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());

    fn serialised() -> self::std::sync::MutexGuard<'static, ()> {
        // A test that panics while holding this poisons it; the tests that
        // follow are not at fault, so step over the poison.
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn timex_matches_linux_x86_64_layout() {
        assert_eq!(core::mem::size_of::<Timex>(), 208);
        assert_eq!(core::mem::align_of::<Timex>(), 8);
        assert_eq!(core::mem::offset_of!(Timex, offset), 8);
        assert_eq!(core::mem::offset_of!(Timex, time), 72);
        assert_eq!(core::mem::offset_of!(Timex, tai), 160);
    }

    #[test]
    fn read_reports_unsync_and_fills_tick() {
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex::default();
        let r = adjtimex_apply(&mut tx).unwrap();
        assert_eq!(r, TIME_ERROR);
        assert_eq!(tx.tick, 10_000);
        assert_eq!(tx.status & STA_UNSYNC, STA_UNSYNC);
        assert!(tx.time.sec >= 0);
    }

    /// The ends of the ranges `timekeeping_validate_timex` allows, which is
    /// where an off-by-one lives and where nothing looked: the only tick any
    /// test named was 10000, in the middle. A tick of exactly 9000 or exactly
    /// 11000 is Linux's own limit and has to pass; one step outside has to
    /// fail. And `ADJ_TAI` refuses a *negative* offset, so zero -- which is
    /// what a machine that has never been told about leap seconds reports --
    /// has to pass.
    #[test]
    fn the_ends_of_the_ranges_adjtimex_allows_are_inside_them() {
        let tick = |t: i64| Timex {
            modes: ADJ_TICK,
            tick: t,
            ..Default::default()
        };
        assert_eq!(adjtimex_validate(&tick(9_000)), Ok(()), "el suelo entra");
        assert_eq!(adjtimex_validate(&tick(11_000)), Ok(()), "y el techo");
        assert_eq!(adjtimex_validate(&tick(8_999)), Err(LxError::EINVAL));
        assert_eq!(adjtimex_validate(&tick(11_001)), Err(LxError::EINVAL));

        let tai = |t: i32| Timex {
            modes: ADJ_TAI,
            tai: t,
            ..Default::default()
        };
        assert_eq!(adjtimex_validate(&tai(0)), Ok(()), "cero no es negativo");
        assert_eq!(adjtimex_validate(&tai(37)), Ok(()));
        assert_eq!(adjtimex_validate(&tai(-1)), Err(LxError::EINVAL));
    }

    /// What comes back in a `timex` the caller did not ask to change. The
    /// unit of `time.usec` is the stored `STA_NANO`, and with a clock nobody
    /// chooses the two only tell themselves apart once in a thousand reads,
    /// so this names the clock instead.
    #[test]
    fn a_timex_read_back_reports_its_fraction_in_the_unit_sta_nano_names() {
        let now = TimeSpec {
            sec: 1_800_000_000,
            nsec: 123_456_789,
        };
        let st = NtpState::default();
        assert!(!st.nano, "por defecto, microsegundos");

        let mut micro = Timex::default();
        fill_timex_readonly(&mut micro, &st, now);
        assert_eq!(micro.time.sec, 1_800_000_000);
        assert_eq!(micro.time.usec, 123_456, "microsegundos, truncados");
        assert_eq!(micro.precision, 1, "1 us, la precision que Linux reporta");
        assert_eq!(micro.tolerance, MAXFREQ_SCALED);

        let mut nano = Timex::default();
        fill_timex_readonly(
            &mut nano,
            &NtpState {
                nano: true,
                ..NtpState::default()
            },
            now,
        );
        assert_eq!(nano.time.usec, 123_456_789, "con STA_NANO, nanosegundos");
    }

    #[test]
    fn clearing_unsync_returns_time_ok() {
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_STATUS,
            status: 0,
            ..Default::default()
        };
        let r = adjtimex_apply(&mut tx).unwrap();
        assert_eq!(r, TIME_OK);
        assert_eq!(tx.status & STA_UNSYNC, 0);
    }

    /// `ADJ_SETOFFSET`'s fraction is in the unit of this call's `ADJ_NANO`,
    /// whatever `STA_NANO` the daemon set earlier.
    #[test]
    fn setoffset_takes_its_unit_from_this_call_and_not_from_sta_nano() {
        let tv = TimeValI64 {
            sec: 1,
            usec: 500_000,
        };
        assert_eq!(setoffset_ns(&tv, false), Ok(1_500_000_000));
        assert_eq!(setoffset_ns(&tv, true), Ok(1_000_500_000));
        // A whole second or more in the fraction is refused, in that unit.
        let big = TimeValI64 {
            sec: 0,
            usec: 999_999_999,
        };
        assert_eq!(setoffset_ns(&big, true), Ok(999_999_999));
        assert_eq!(setoffset_ns(&big, false), Err(LxError::EINVAL));
        assert_eq!(
            setoffset_ns(
                &TimeValI64 {
                    sec: 0,
                    usec: 1_000_000_000
                },
                true
            ),
            Err(LxError::EINVAL)
        );
        // And a negative fraction is refused whatever the unit.
        let neg = TimeValI64 { sec: -1, usec: -1 };
        assert_eq!(setoffset_ns(&neg, false), Err(LxError::EINVAL));
        assert_eq!(setoffset_ns(&neg, true), Err(LxError::EINVAL));
        // Through `adjtimex_apply`: with STA_NANO stored, a call without
        // ADJ_NANO is still in microseconds, so a million is refused.
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState {
            nano: true,
            ..NtpState::default()
        };
        let mut tx = Timex {
            modes: ADJ_SETOFFSET,
            time: TimeValI64 {
                sec: 0,
                usec: 1_000_000,
            },
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
        // And with ADJ_NANO on the call, the same million is a millisecond
        // of nanoseconds and is taken (the clock moves by that much here).
        let mut tx = Timex {
            modes: ADJ_SETOFFSET | ADJ_NANO,
            time: TimeValI64 {
                sec: 0,
                usec: 1_000_000,
            },
            ..Default::default()
        };
        assert!(adjtimex_apply(&mut tx).is_ok());
        // ADJ_MICRO is the other bit, and it does not make nanoseconds.
        let mut tx = Timex {
            modes: ADJ_SETOFFSET | ADJ_MICRO,
            time: TimeValI64 {
                sec: 0,
                usec: 1_000_000,
            },
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
        *NTP_STATE.lock() = NtpState::default();
    }

    /// `ADJ_FREQUENCY` is clamped to +-MAXFREQ (500 ppm), the `tolerance`
    /// the same call reports, and the clamped value is what reads back.
    #[test]
    fn frequency_is_clamped_to_the_tolerance_the_kernel_reports() {
        assert_eq!(clamp_freq(0), 0);
        assert_eq!(clamp_freq(MAXFREQ_SCALED), MAXFREQ_SCALED);
        assert_eq!(clamp_freq(MAXFREQ_SCALED + 1), MAXFREQ_SCALED);
        assert_eq!(clamp_freq(-MAXFREQ_SCALED - 1), -MAXFREQ_SCALED);
        assert_eq!(clamp_freq(i64::MAX), MAXFREQ_SCALED);
        assert_eq!(clamp_freq(i64::MIN), -MAXFREQ_SCALED);
        assert_eq!(MAXFREQ_SCALED, 32_768_000, "500 ppm << 16");
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_FREQUENCY,
            freq: i64::MAX / 2,
            ..Default::default()
        };
        adjtimex_apply(&mut tx).unwrap();
        assert_eq!(tx.freq, MAXFREQ_SCALED);
        assert_eq!(tx.tolerance, MAXFREQ_SCALED);
        *NTP_STATE.lock() = NtpState::default();
    }

    #[test]
    fn setoffset_rejects_out_of_range_usec() {
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_SETOFFSET,
            time: TimeValI64 {
                sec: 0,
                usec: 1_000_000,
            },
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
    }

    // ---- who may move the clock -------------------------------------

    #[test]
    fn a_pure_read_needs_no_privilege() {
        // `modes == 0` asks for nothing and is how OpenNTPD polls STA_UNSYNC.
        assert!(!adjtimex_changes_the_clock(0));
    }

    #[test]
    fn the_read_only_adjtime_needs_no_privilege_either() {
        // ADJ_OFFSET_SS_READ is ADJ_ADJTIME | ADJ_OFFSET_SINGLESHOT |
        // ADJ_OFFSET_READONLY: read the leftover offset, change nothing.
        assert!(!adjtimex_changes_the_clock(ADJ_OFFSET_SS_READ));
    }

    #[test]
    fn the_writing_adjtime_does() {
        // The same call without the read-only bit sets the offset.
        assert!(adjtimex_changes_the_clock(ADJ_OFFSET_SINGLESHOT));
    }

    #[test]
    fn injecting_an_offset_needs_it_even_alongside_the_read_only_bit() {
        // Linux asks about ADJ_SETOFFSET on its own, outside the ADJ_ADJTIME
        // branch, so the read-only bit does not buy a free time injection.
        assert!(adjtimex_changes_the_clock(ADJ_SETOFFSET));
        assert!(adjtimex_changes_the_clock(
            ADJ_OFFSET_SS_READ | ADJ_SETOFFSET
        ));
    }

    #[test]
    fn every_mode_that_writes_something_needs_the_privilege() {
        // "In order to modify anything, you gotta be super-user!" -- every
        // bit `adjtimex_apply` acts on, one by one, so a bit added to that
        // function without a thought lands here.
        for modes in [
            ADJ_OFFSET,
            ADJ_FREQUENCY,
            ADJ_MAXERROR,
            ADJ_ESTERROR,
            ADJ_STATUS,
            ADJ_TIMECONST,
            ADJ_TAI,
            ADJ_SETOFFSET,
            ADJ_MICRO,
            ADJ_NANO,
            ADJ_TICK,
        ] {
            assert!(
                adjtimex_changes_the_clock(modes),
                "modes {:#x} slipped through",
                modes
            );
        }
    }

    #[test]
    fn the_read_only_bit_only_means_anything_with_adjtime() {
        // It shares a bit with ADJ_NANO, which is a *change* of resolution:
        // outside the ADJ_ADJTIME branch the same 0x2000 must not excuse it.
        assert_eq!(ADJ_OFFSET_READONLY, ADJ_NANO);
        assert!(adjtimex_changes_the_clock(ADJ_NANO));
    }

    #[test]
    fn adjtime_without_its_singleshot_bit_is_rejected() {
        // `timekeeping_validate_timex`: ADJ_ADJTIME means `adjtime(3)`, which
        // is a single-shot offset and nothing else. Accepting the bare bit
        // did nothing at all and said it had worked.
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_ADJTIME,
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));

        let mut tx = Timex {
            modes: ADJ_ADJTIME | ADJ_FREQUENCY,
            freq: 1,
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
    }

    #[test]
    fn the_two_singleshot_calls_still_go_through() {
        // The bit is only refused on its own: both real spellings carry
        // ADJ_OFFSET_SINGLESHOT.
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_OFFSET_SS_READ,
            ..Default::default()
        };
        assert!(adjtimex_apply(&mut tx).is_ok());
        let mut tx = Timex {
            modes: ADJ_OFFSET_SINGLESHOT,
            ..Default::default()
        };
        assert!(adjtimex_apply(&mut tx).is_ok());
    }

    #[test]
    fn frequency_roundtrips() {
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_FREQUENCY,
            freq: 65536,
            ..Default::default()
        };
        adjtimex_apply(&mut tx).unwrap();
        let mut readback = Timex::default();
        adjtimex_apply(&mut readback).unwrap();
        assert_eq!(readback.freq, 65536);
    }

    /// The order Linux guarantees: validate the whole `timex`, then apply it.
    /// `ADJ_STATUS` is applied before the three refusals used to happen, so a
    /// rejected call left the synchronisation word replaced.
    #[test]
    fn a_rejected_adjtimex_changes_nothing_at_all() {
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let before = {
            let st = NTP_STATE.lock();
            (st.status, st.tick, st.tai, st.nano)
        };
        // Status plus an out-of-range fraction, which is what a daemon
        // injecting a step in one call looks like. The refusal is the LAST
        // thing the applying code reaches and the status the first, which is
        // why this pair is the one that showed the bug.
        let mut tx = Timex {
            modes: ADJ_STATUS | ADJ_SETOFFSET,
            status: 0,
            time: TimeValI64 {
                sec: 0,
                usec: 2_000_000,
            },
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
        let after = {
            let st = NTP_STATE.lock();
            (st.status, st.tick, st.tai, st.nano)
        };
        assert_eq!(after, before, "a rejected call left something behind");
    }

    /// Each of the three refusals on its own, from the validator, with no
    /// state to restore afterwards.
    #[test]
    fn the_three_refusals_are_decided_before_anything_is_stored() {
        let base = Timex::default();
        assert_eq!(
            adjtimex_validate(&Timex {
                modes: ADJ_TICK,
                tick: 12_000,
                ..base
            }),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            adjtimex_validate(&Timex {
                modes: ADJ_TAI,
                tai: -1,
                ..base
            }),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            adjtimex_validate(&Timex {
                modes: ADJ_SETOFFSET,
                time: TimeValI64 {
                    sec: 1,
                    usec: -500_000,
                },
                ..base
            }),
            Err(LxError::EINVAL)
        );
        // And a `timex` with none of them is accepted by the validator
        // whatever else it asks for.
        assert_eq!(
            adjtimex_validate(&Timex {
                modes: ADJ_STATUS | ADJ_FREQUENCY | ADJ_NANO,
                freq: i64::MAX,
                ..base
            }),
            Ok(())
        );
    }

    #[test]
    fn bad_tick_is_einval() {
        let _serialised = serialised();
        *NTP_STATE.lock() = NtpState::default();
        let mut tx = Timex {
            modes: ADJ_TICK,
            tick: 1,
            ..Default::default()
        };
        assert_eq!(adjtimex_apply(&mut tx), Err(LxError::EINVAL));
    }

    #[test]
    fn setoffset_ns_micro_and_nano() {
        let us = TimeValI64 {
            sec: 1,
            usec: 500_000,
        };
        assert_eq!(setoffset_ns(&us, false).unwrap(), 1_500_000_000);
        let ns = TimeValI64 { sec: 0, usec: 250 };
        assert_eq!(setoffset_ns(&ns, true).unwrap(), 250);
        let neg = TimeValI64 { sec: -1, usec: 0 };
        assert_eq!(setoffset_ns(&neg, false).unwrap(), -1_000_000_000);
    }
}

#[cfg(test)]
mod itimer_request_tests {
    use super::*;

    fn tv(sec: usize, usec: usize) -> TimeVal {
        TimeVal { sec, usec }
    }

    /// `setitimer(which, NULL, old)` is "disarm and tell me what was there",
    /// not a fault: Linux zeroes the request when the pointer is null.
    #[test]
    fn a_null_new_value_disarms_instead_of_faulting() {
        let val = itimer_request(None).expect("a null new_value is a zeroed one");
        assert_eq!((val.value.sec, val.value.usec), (0, 0));
        assert_eq!((val.interval.sec, val.interval.usec), (0, 0));
    }

    /// Both timevals are checked, and each field of each.
    #[test]
    fn a_value_that_is_there_is_validated_field_by_field() {
        let ok = ITimerVal {
            value: tv(1, 999_999),
            interval: tv(0, 500_000),
        };
        assert!(itimer_request(Some(ok)).is_ok());
        for (label, bad) in [
            (
                "value.usec",
                ITimerVal {
                    value: tv(1, 1_000_000),
                    ..ok
                },
            ),
            (
                "interval.usec",
                ITimerVal {
                    interval: tv(0, 1_000_000),
                    ..ok
                },
            ),
            (
                "value.sec",
                ITimerVal {
                    value: tv(usize::MAX, 0),
                    ..ok
                },
            ),
            (
                "interval.sec",
                ITimerVal {
                    interval: tv(usize::MAX, 0),
                    ..ok
                },
            ),
        ] {
            assert_eq!(
                itimer_request(Some(bad)).map(|_| ()),
                Err(LxError::EINVAL),
                "{}",
                label
            );
        }
    }
}

#[cfg(test)]
mod tai_tests {
    //! `clock_gettime(CLOCK_TAI)`, which was `EINVAL`.

    use super::*;

    /// TAI is the wall clock plus the whole-second offset; zero until set.
    #[test]
    fn tai_is_the_wall_clock_plus_the_offset() {
        let wall = TimeSpec {
            sec: 1_800_000_000,
            nsec: 123_456_789,
        };
        assert_eq!(tai_time(wall, 0), wall);
        assert_eq!(
            tai_time(wall, 37),
            TimeSpec {
                sec: 1_800_000_037,
                nsec: 123_456_789
            }
        );
        // The offset only shifts the seconds: the nanoseconds are shared.
        assert_eq!(tai_time(wall, 37).nsec, wall.nsec);
    }

    /// A TAI offset is only ever positive -- `ADJ_TAI` refuses a negative one
    /// -- so a negative here can only come from a field nobody set, and it
    /// has to move the clock nowhere rather than by its absolute value, which
    /// would put `CLOCK_TAI` the wrong side of the wall clock.
    #[test]
    fn a_negative_tai_offset_moves_the_clock_nowhere() {
        let wall = TimeSpec {
            sec: 1_800_000_000,
            nsec: 5,
        };
        assert_eq!(tai_time(wall, -1), wall);
        assert_eq!(tai_time(wall, -37), wall);
        assert_eq!(tai_time(wall, i32::MIN), wall, "ni el mas negativo");
    }
}

#[cfg(test)]
mod exec_timer_tests {
    //! timer_create(2): POSIX timers "are disarmed and deleted during an
    //! execve(2)". They fire at a pid, and past an exec that pid is a
    //! different program, so one left armed delivers a signal to an image
    //! that never asked for it — and the default action for `SIGALRM` is to
    //! die.
    extern crate std;
    use super::*;

    /// `POSIX_TIMERS` is one map shared by the whole test binary, so every
    /// test that writes it takes this first. CI runs with `--test-threads=1`
    /// and would never see the interference; a developer running the suite in
    /// parallel would, as a count that is off by someone else's timer.
    static LOCK: self::std::sync::Mutex<()> = self::std::sync::Mutex::new(());

    fn serialised() -> self::std::sync::MutexGuard<'static, ()> {
        // A test that panics while holding this poisons it; the tests that
        // follow are not at fault, so step over the poison.
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register an armed, periodic timer owned by `owner`, as
    /// `timer_create` + `timer_settime` would leave one.
    fn a_timer_of(owner: KoID) -> usize {
        let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
        POSIX_TIMERS.lock().insert(
            id,
            PosixTimer {
                _sigq: None,
                owner,
                notify: TimerNotify::SIGALRM_TO_PROCESS,
                clock: PosixTimerClock::Base(ClockBase::Monotonic),
                timens: None,
                interval: Duration::from_secs(1),
                next: Duration::from_secs(1),
                generation: 0,
                overrun: Overrun::default(),
                wheel: None,
                shown: Default::default(),
            },
        );
        id
    }

    fn still_there(id: usize) -> bool {
        POSIX_TIMERS.lock().contains_key(&id)
    }

    #[test]
    fn an_exec_deletes_the_timers_of_that_process_and_no_others() {
        let _guard = serialised();
        let (mine, neighbour) = (0x4711_0001, 0x4711_0002);
        let one = a_timer_of(mine);
        let two = a_timer_of(mine);
        let theirs = a_timer_of(neighbour);

        assert_eq!(drop_posix_timers_of(mine), 2);

        assert!(!still_there(one));
        assert!(!still_there(two));
        assert!(
            still_there(theirs),
            "an exec in one process took another process's timer"
        );
        POSIX_TIMERS.lock().remove(&theirs);
    }

    #[test]
    fn deleting_is_what_stops_an_already_scheduled_one_shot() {
        let _guard = serialised();
        let owner = 0x4711_0003;
        let id = a_timer_of(owner);
        drop_posix_timers_of(owner);
        // This is the whole disarm: the callback `arm_posix_timer` left in
        // the timer wheel cannot be cancelled, so when it fires it looks
        // itself up by id and does nothing at all if the entry is gone.
        assert!(POSIX_TIMERS.lock().get(&id).is_none());
    }

    #[test]
    fn a_second_exec_finds_nothing_left_to_delete() {
        let _guard = serialised();
        let owner = 0x4711_0004;
        a_timer_of(owner);
        assert_eq!(drop_posix_timers_of(owner), 1);
        assert_eq!(drop_posix_timers_of(owner), 0);
    }

    /// `do_timer_create`: a timer whose id cannot be written back
    /// (`timer_create(CLOCK_MONOTONIC, NULL, NULL)`, `EFAULT`) is released
    /// again, and one whose id is delivered is in the table by the time the
    /// caller could use the id.
    #[test]
    fn a_timer_whose_id_cannot_be_written_back_is_not_kept() {
        let _guard = serialised();
        let owner = 0x4711_0007;
        let fresh = || PosixTimer {
            _sigq: None,
            owner,
            notify: TimerNotify::SIGALRM_TO_PROCESS,
            clock: PosixTimerClock::Base(ClockBase::Monotonic),
            timens: None,
            interval: Duration::ZERO,
            next: Duration::ZERO,
            generation: 0,
            overrun: Overrun::default(),
            wheel: None,
            shown: Default::default(),
        };
        assert_eq!(
            register_posix_timer(fresh(), |_| Err(LxError::EFAULT)),
            Err(LxError::EFAULT)
        );
        assert_eq!(
            drop_posix_timers_of(owner),
            0,
            "the timer of a failed timer_create stayed in the table"
        );
        let mut delivered = None;
        assert_eq!(
            register_posix_timer(fresh(), |id| {
                assert!(
                    still_there(id),
                    "the id is handed out before the timer exists"
                );
                delivered = Some(id);
                Ok(())
            }),
            Ok(())
        );
        let id = delivered.expect("the id was delivered");
        assert!(still_there(id));
        assert_eq!(drop_posix_timers_of(owner), 1);
    }

    #[test]
    fn an_exec_in_a_process_with_no_timers_deletes_nothing() {
        let _guard = serialised();
        let theirs = a_timer_of(0x4711_0005);
        assert_eq!(drop_posix_timers_of(0x4711_0006), 0);
        assert!(still_there(theirs));
        POSIX_TIMERS.lock().remove(&theirs);
    }
}

#[cfg(test)]
mod exit_timer_tests {
    //! `exit_itimers()`: a process's POSIX timers die with it. They did not:
    //! nothing looked at the table when a process ended, so a periodic timer
    //! kept re-arming itself and firing at the dead pid for ever, and every
    //! other entry of the dead process stayed in the table.
    //!
    //! Each test owns its pids and asserts only on its own ids, so it holds
    //! with the rest of the binary running in parallel.
    use super::*;
    use linux_object::process::LinuxProcess;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::Process;

    fn a_periodic_timer_of(owner: KoID) -> usize {
        let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
        POSIX_TIMERS.lock().insert(
            id,
            PosixTimer {
                _sigq: None,
                owner,
                notify: TimerNotify::SIGALRM_TO_PROCESS,
                clock: PosixTimerClock::Base(ClockBase::Monotonic),
                timens: None,
                interval: Duration::from_secs(1),
                next: Duration::from_secs(1),
                generation: 0,
                overrun: Overrun::default(),
                wheel: None,
                shown: Default::default(),
            },
        );
        id
    }

    fn still_there(id: usize) -> bool {
        POSIX_TIMERS.lock().contains_key(&id)
    }

    /// The death of a process built the way the kernel builds them, through
    /// `create_linux`, which is where the exit callback is registered.
    #[test]
    fn a_process_that_dies_takes_its_timers_with_it_and_nobody_elses() {
        let (mine, neighbour) = (0x4712_0001, 0x4712_0002);
        let proc = Process::create_linux(&ROOT_JOB, RamFS::new(), 0, None, mine).unwrap();
        ensure_posix_timers_die_with_their_owner();
        let one = a_periodic_timer_of(mine);
        let two = a_periodic_timer_of(mine);
        let theirs = a_periodic_timer_of(neighbour);

        proc.exit(0);

        assert!(!still_there(one), "the dead process's timer is still armed");
        assert!(!still_there(two));
        assert!(
            still_there(theirs),
            "a death in one process took another process's timer"
        );
        POSIX_TIMERS.lock().remove(&theirs);
    }

    /// The hook is registered once however many timers are created: a second
    /// `timer_create` must not stack a second copy that would run at every
    /// death (the exit path of every process is not the place to grow).
    #[test]
    fn the_exit_hook_is_registered_once() {
        let before = linux_object::process::process_exit_hook_count();
        ensure_posix_timers_die_with_their_owner();
        ensure_posix_timers_die_with_their_owner();
        ensure_posix_timers_die_with_their_owner();
        let after = linux_object::process::process_exit_hook_count();
        assert!(after <= before + 1, "{} hooks stacked up", after - before);
        assert!(EXIT_HOOK_REGISTERED.load(Ordering::Acquire));
    }

    /// The callback of a timer whose owner has already died (exited, whether
    /// or not the parent has reaped it): the timer is deleted there and then,
    /// no signal goes anywhere, and there is no next expiry to arm.
    #[test]
    fn an_expiry_after_the_owners_death_deletes_the_timer_and_does_not_rearm() {
        let owner = 0x4712_0003;
        // Built without the exit callback, so the death alone leaves the
        // entry in place and it is the expiry that must clean up.
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            owner,
            "p",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        // A thread that never ran keeps the process in the job after
        // `exit`: findable, `Exited`, its threads still dying. That is the
        // zombie the check has to call dead, not only a pid that names
        // nothing any more.
        let _thread = Thread::create_linux(&proc).unwrap();
        let id = a_periodic_timer_of(owner);
        proc.exit(0);
        assert!(still_there(id), "the setup: nothing else deleted it");
        assert!(
            matches!(
                ROOT_JOB.find_process(owner).map(|p| p.status()),
                Some(Status::Exited(_))
            ),
            "the setup: the owner is a zombie the job still lists"
        );

        let next = expire_posix_timer(id, 0, Duration::from_secs(1));

        assert_eq!(next, None, "a dead owner's periodic timer was re-armed");
        assert!(!still_there(id), "and its entry was kept");
    }

    /// A pid that names no process at all, which is what the callback sees
    /// once the dead process is gone from the job.
    #[test]
    fn an_expiry_for_a_pid_that_names_no_process_deletes_the_timer() {
        let id = a_periodic_timer_of(0x4712_0004);
        assert_eq!(expire_posix_timer(id, 0, Duration::from_secs(1)), None);
        assert!(!still_there(id));
    }

    /// The other side of the check: a live owner's periodic timer goes on
    /// as before, with the next expiry a period later and the entry kept.
    #[test]
    fn a_live_owners_periodic_timer_still_rearms() {
        let owner = 0x4712_0005;
        let _proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            owner,
            "p",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let id = a_periodic_timer_of(owner);

        let next = expire_posix_timer(id, 0, Duration::from_secs(1));

        assert_eq!(next, Some(Duration::from_secs(2)));
        assert!(still_there(id), "a live owner's timer was deleted");
        POSIX_TIMERS.lock().remove(&id);
    }
}

/// A periodic timer that fell behind fired once per missed period, back to
/// back, and `timer_getoverrun` always said 0: own file for the line
/// ceiling (`xtask tamano`), no change to the tests.
#[cfg(test)]
mod overrun_tests;

#[cfg(test)]
mod timer_signal_tests {
    //! A timer that expired set its signal's bit on EVERY thread of the
    //! process, with no `siginfo_t`; `timer_create` read neither
    //! `sigev_value` nor the thread of `SIGEV_THREAD_ID`, and took any
    //! `sigev_signo` or `sigev_notify`.

    use super::*;
    use linux_object::process::LinuxProcess;
    use linux_object::signal::SignalCode;
    use rcore_fs_ramfs::RamFS;
    use zircon_object::task::Process;

    fn a_process_with_two_threads(
        pid: KoID,
    ) -> (alloc::sync::Arc<Process>, [alloc::sync::Arc<Thread>; 2]) {
        let proc = Process::create_with_fixed_id_ext(
            &ROOT_JOB,
            pid,
            "t",
            LinuxProcess::new(RamFS::new(), 0),
        )
        .unwrap();
        let a = Thread::create_linux(&proc).unwrap();
        let b = Thread::create_linux(&proc).unwrap();
        (proc, [a, b])
    }

    fn has_pending(thread: &Thread, signal: Signal) -> bool {
        thread.lock_linux().signals.contains(signal)
    }

    /// `(si_code, si_timerid, si_overrun, si_value)` where glibc reads them.
    fn timer_fields(info: &SigInfo) -> (SignalCode, i32, i32, usize) {
        let b = info.as_bytes();
        let word = |at: usize| i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let mut v = [0u8; core::mem::size_of::<usize>()];
        let n = v.len();
        v.copy_from_slice(&b[24..24 + n]);
        (info.code, word(16), word(20), usize::from_ne_bytes(v))
    }

    fn event(value: usize, signo: i32, notify: i32, thread_id: i32) -> SigEvent {
        SigEvent {
            value,
            signo,
            notify,
            thread_id,
        }
    }

    #[test]
    fn an_expired_timer_signals_one_thread_not_every_thread() {
        let (proc, threads) = a_process_with_two_threads(43_321);
        let (signal, info) = itimer_expiry_signal(ITIMER_REAL).unwrap();
        deliver_timer_signal(proc.id(), None, signal, info);
        let hit = threads
            .iter()
            .filter(|t| has_pending(t, Signal::SIGALRM))
            .count();
        assert_eq!(hit, 1, "SIGALRM pending on {} of 2 threads", hit);
    }

    #[test]
    fn sigev_thread_id_goes_to_that_thread_with_si_timer_and_the_value() {
        let (proc, [other, target]) = a_process_with_two_threads(43_322);
        let notify = TimerNotify {
            signo: 34,
            value: 0xfeed_f00d,
            thread: Some(target.id()),
        };
        let (signal, info) = posix_timer_expiry_signal(7, notify, 0).unwrap();
        deliver_timer_signal(proc.id(), notify.thread, signal, info);
        assert!(
            !has_pending(&other, signal),
            "delivered to the wrong thread"
        );
        let got = target.lock_linux().take_siginfo(signal);
        assert_eq!(
            timer_fields(&got),
            (SignalCode::TIMER, 7, 0, 0xfeed_f00d),
            "not the SI_TIMER glibc's helper thread looks for"
        );
    }

    #[test]
    fn an_interval_timer_signal_comes_from_the_kernel_not_from_a_process() {
        let (signal, info) = itimer_expiry_signal(ITIMER_PROF).unwrap();
        assert_eq!(signal, Signal::SIGPROF);
        assert_eq!(timer_fields(&info), (SignalCode::KERNEL, 0, 0, 0));
    }

    #[test]
    fn sigev_none_arms_a_timer_that_delivers_nothing() {
        let notify = timer_notify_from_sigevent(&event(5, 0, SIGEV_NONE, 0), |_| false).unwrap();
        assert_eq!(notify.signo, 0);
        assert!(posix_timer_expiry_signal(1, notify, 0).is_none());
    }

    #[test]
    fn the_sigevent_has_to_name_a_real_signal_and_a_known_notify() {
        // `sigev_signo` 0 used to be "no signal" and 200 was silently
        // dropped at expiry; `good_sigevent` refuses both up front.
        for signo in [0, -1, SIGRTMAX + 1, 200] {
            assert_eq!(
                timer_notify_from_sigevent(&event(0, signo, SIGEV_SIGNAL, 0), |_| true).err(),
                Some(LxError::EINVAL),
                "signo {}",
                signo
            );
        }
        for notify in [3, 5, 8, -1] {
            assert_eq!(
                timer_notify_from_sigevent(&event(0, 14, notify, 0), |_| true).err(),
                Some(LxError::EINVAL),
                "notify {}",
                notify
            );
        }
        let ok =
            timer_notify_from_sigevent(&event(9, SIGRTMAX, SIGEV_SIGNAL, 0), |_| false).unwrap();
        assert_eq!(
            ok,
            TimerNotify {
                signo: 64,
                value: 9,
                thread: None
            }
        );
    }

    #[test]
    fn sigev_thread_id_must_be_a_thread_of_the_caller() {
        let mine = |tid: KoID| tid == 77;
        assert_eq!(
            timer_notify_from_sigevent(&event(0, 34, SIGEV_THREAD_ID, 78), mine).err(),
            Some(LxError::EINVAL)
        );
        assert_eq!(
            timer_notify_from_sigevent(&event(0, 34, SIGEV_THREAD_ID, 0), mine).err(),
            Some(LxError::EINVAL)
        );
        let ok = timer_notify_from_sigevent(&event(1, 34, SIGEV_THREAD_ID, 77), mine).unwrap();
        assert_eq!(ok.thread, Some(77));
        assert_eq!((ok.signo, ok.value), (34, 1));
    }
}

/// What `alarm(2)` returns for the alarm it replaced: the seconds left,
/// rounded as `alarm_setitimer` (kernel/time/itimer.c) rounds them. A
/// remainder of half a second or more rounds up; below that it rounds down,
/// except that anything at all left never reads as 0, since 0 means no alarm
/// was pending. It used to round every remainder up, so an alarm with 3.2 s
/// to go reported 4.
pub(crate) fn alarm_remaining_secs(remaining: Duration) -> usize {
    let secs = remaining.as_secs() as usize;
    let nanos = remaining.subsec_nanos();
    let up = nanos >= 500_000_000 || (secs == 0 && nanos > 0);
    secs + usize::from(up)
}

/// `sys_getrusage`'s two refusals, in Linux's order: a `who` that is not
/// `RUSAGE_SELF`, `RUSAGE_CHILDREN` or `RUSAGE_THREAD` is `EINVAL`, checked
/// first; then the usage is gathered and `copy_to_user` into a null pointer
/// fails, which is `EFAULT`.
///
/// A null pointer was `EINVAL`, and checked ahead of `who`: the errno glibc's
/// tests and any program telling "bad argument" from "bad pointer" read was
/// the wrong one, and `getrusage(99, NULL)` said the pointer was fine.
fn getrusage_args(
    who: usize,
    rusage_is_null: bool,
) -> linux_object::error::LxResult<crate::intarg::RusageWho> {
    let who = crate::intarg::rusage_who(who)?;
    if rusage_is_null {
        return Err(LxError::EFAULT);
    }
    Ok(who)
}

#[cfg(test)]
mod getrusage_args_tests {
    //! What `getrusage(2)` refuses, and with which errno.

    use super::*;
    use crate::intarg::RusageWho;

    /// A null `rusage` is `EFAULT`, the errno of the failed copy, not
    /// `EINVAL`; and `who` is judged first, so `getrusage(99, NULL)` is
    /// `EINVAL`.
    #[test]
    fn a_null_rusage_is_efault_and_who_is_judged_first() {
        assert_eq!(getrusage_args(0, true), Err(LxError::EFAULT));
        assert_eq!(getrusage_args(1, true), Err(LxError::EFAULT));
        assert_eq!(getrusage_args(99, true), Err(LxError::EINVAL));
        assert_eq!(getrusage_args(0, false), Ok(RusageWho::Process));
        assert_eq!(getrusage_args(1, false), Ok(RusageWho::Thread));
        assert_eq!(getrusage_args(99, false), Err(LxError::EINVAL));
    }
}

#[cfg(test)]
mod alarm_rounding_tests {
    //! The seconds `alarm(2)` reports, rounded as Linux rounds them.

    use super::*;

    /// Half a second and up rounds up, less rounds down, and a fraction of
    /// the first second is 1 rather than "no alarm".
    #[test]
    fn the_seconds_left_round_to_nearest_and_never_to_zero() {
        let ms = Duration::from_millis;
        assert_eq!(alarm_remaining_secs(ms(0)), 0, "no alarm was pending");
        assert_eq!(alarm_remaining_secs(ms(1)), 1);
        assert_eq!(alarm_remaining_secs(ms(499)), 1);
        assert_eq!(alarm_remaining_secs(ms(3_000)), 3);
        assert_eq!(alarm_remaining_secs(ms(3_200)), 3, "used to be 4");
        assert_eq!(alarm_remaining_secs(ms(3_499)), 3);
        assert_eq!(alarm_remaining_secs(ms(3_500)), 4);
        assert_eq!(alarm_remaining_secs(ms(3_999)), 4);
    }
}

#[cfg(test)]
mod benches {
    //! The clock syscalls: `clock_gettime`'s and `gettimeofday`'s
    //! conversions, `times`, `alarm`, `setitimer`/`getitimer`,
    //! `timer_settime`, `adjtimex`, `settimeofday` and `getrusage`.
    //!
    //! Reading a clock itself is the HAL's and is not here; what is here is
    //! everything around it, which is where the wrong answers were. The one
    //! row worth the whole module is the `forward_periodic` pair: an interval
    //! timer that missed its deadline has to work out which expiry is next,
    //! and the question is whether that is a loop. It is a division, so the
    //! two rows should read the same whether one period was missed or a
    //! thousand -- and a machine that stalls under load leans on exactly
    //! that.
    //!
    //! Every row black-boxes its inputs. Two cycles (~0.6 ns) is `b.iter`'s
    //! own loop; a row there with an opaque input is a real compare and
    //! branch, with a constant input it is a call that was folded away.

    use super::*;
    use test::{black_box, Bencher};

    /// A periodic timer whose next expiry has not arrived: the common case,
    /// and no overrun to count.
    #[bench]
    fn forward_periodic_without_overrun(b: &mut Bencher) {
        let expiry = Duration::from_millis(1000);
        let interval = Duration::from_millis(10);
        let now = Duration::from_millis(1005);
        b.iter(|| {
            black_box(forward_periodic(
                black_box(expiry),
                black_box(interval),
                black_box(now),
            ))
        });
    }

    /// The same timer a thousand periods late, which is what a stalled
    /// machine hands it. If this row is a thousand times the one above, the
    /// catch-up is a loop and a stall compounds itself; if it is flat, the
    /// arithmetic is doing its job.
    #[bench]
    fn forward_periodic_a_thousand_periods_late(b: &mut Bencher) {
        let expiry = Duration::from_millis(1000);
        let interval = Duration::from_millis(10);
        let now = Duration::from_millis(11_000);
        b.iter(|| {
            black_box(forward_periodic(
                black_box(expiry),
                black_box(interval),
                black_box(now),
            ))
        });
    }

    /// And a million periods late, the arm where the overrun count
    /// saturates.
    #[bench]
    fn forward_periodic_a_million_periods_late(b: &mut Bencher) {
        let expiry = Duration::from_millis(1000);
        let interval = Duration::from_micros(10);
        let now = Duration::from_millis(11_000);
        b.iter(|| {
            black_box(forward_periodic(
                black_box(expiry),
                black_box(interval),
                black_box(now),
            ))
        });
    }

    /// `getitimer`: the slot rendered as a `struct itimerval`, which is a
    /// subtraction that was once written out twice and rounded two ways.
    #[bench]
    fn getitimer_render_slot(b: &mut Bencher) {
        let slot = ItimerSlot {
            interval: Duration::from_millis(10),
            deadline: Some(Duration::from_millis(1500)),
            generation: 7,
        };
        let now = Duration::from_millis(1234);
        b.iter(|| black_box(itimerval_from_slot(black_box(&slot), black_box(now))));
    }

    /// `alarm`'s return value, which is seconds and rounds to nearest
    /// except that any time left at all is at least one.
    #[bench]
    fn alarm_remaining_seconds(b: &mut Bencher) {
        b.iter(|| black_box(alarm_remaining_secs(black_box(Duration::from_millis(1600)))));
    }

    /// Which signal an expiring `setitimer` slot delivers.
    #[bench]
    fn itimer_signal_number(b: &mut Bencher) {
        b.iter(|| black_box(itimer_signo(black_box(0))));
    }

    /// `timer_settime`'s `TIMER_ABSTIME`.
    #[bench]
    fn timer_settime_abs_flag(b: &mut Bencher) {
        b.iter(|| black_box(timer_settime_abs(black_box(0))));
    }

    /// `times(2)`: the monotonic clock in clock ticks, which is what every
    /// `times` and every `/proc/<pid>/stat` field is expressed in.
    #[bench]
    fn clock_ticks_of_uptime(b: &mut Bencher) {
        let up = Duration::from_secs(86_400);
        b.iter(|| black_box(clock_ticks_since_boot(black_box(up))));
    }

    /// A userspace `struct timespec`, turned into the `Duration` every
    /// deadline is kept as.
    #[bench]
    fn timespec_into_duration(b: &mut Bencher) {
        let ts = TimeSpec {
            sec: 1_700_000_000,
            nsec: 123_456_789,
        };
        b.iter(|| black_box(timespec_to_duration(black_box(ts))));
    }

    /// `clock_gettime(CLOCK_TAI)`: the wall clock plus the leap-second
    /// offset.
    #[bench]
    fn tai_from_wall_clock(b: &mut Bencher) {
        let wall = TimeSpec {
            sec: 1_700_000_000,
            nsec: 123_456_789,
        };
        b.iter(|| black_box(tai_time(black_box(wall), black_box(37))));
    }

    /// `adjtimex`'s whole validation pass, which Linux runs before anything
    /// is stored and this kernel once ran in pieces afterwards. This is the
    /// call `chrony` and `ntpd` make every few seconds.
    #[bench]
    fn adjtimex_validation(b: &mut Bencher) {
        let tx = Timex {
            modes: ADJ_STATUS | ADJ_FREQUENCY,
            freq: 1 << 16,
            ..Timex::default()
        };
        b.iter(|| black_box(adjtimex_validate(black_box(&tx))));
    }

    /// The validation of the arm that refuses: `ADJ_TICK` with a tick
    /// outside the range, which must leave the NTP state untouched.
    #[bench]
    fn adjtimex_validation_refusing(b: &mut Bencher) {
        let tx = Timex {
            modes: ADJ_STATUS | ADJ_TICK,
            tick: 1,
            ..Timex::default()
        };
        b.iter(|| black_box(adjtimex_validate(black_box(&tx))));
    }

    /// Whether an `adjtimex` call is a read or a write of the clock, which
    /// decides whether it needs privilege.
    #[bench]
    fn adjtimex_write_decision(b: &mut Bencher) {
        b.iter(|| black_box(adjtimex_changes_the_clock(black_box(ADJ_SETOFFSET))));
    }

    /// `ADJ_FREQUENCY`, which Linux clamps rather than refusing.
    #[bench]
    fn adjtimex_frequency_clamp(b: &mut Bencher) {
        b.iter(|| black_box(clamp_freq(black_box(1 << 40))));
    }

    /// `ADJ_SETOFFSET`'s `timeval`, in the unit this call named.
    #[bench]
    fn adjtimex_setoffset_nanoseconds(b: &mut Bencher) {
        let tv = TimeValI64 {
            sec: 1,
            usec: 500_000,
        };
        b.iter(|| black_box(setoffset_ns(black_box(&tv), black_box(false))));
    }

    /// `settimeofday`'s plan: the timezone check, and the one-time clock
    /// step a first call with a timezone and no time implies.
    #[bench]
    fn settimeofday_planning(b: &mut Bencher) {
        let tz = TimeZone {
            minuteswest: -120,
            dsttime: 0,
        };
        let now = Duration::from_secs(1_700_000_000);
        b.iter(|| {
            // A fresh latch per iteration: the plan consumes it, and reusing
            // one would measure the second call for ever after.
            let first = AtomicBool::new(true);
            black_box(settimeofday_plan(
                black_box(None),
                black_box(Some(tz)),
                &first,
                black_box(now),
            ))
        });
    }

    /// `settimeofday`'s and `clock_settime`'s `timespec`, refused when the
    /// nanoseconds are not nanoseconds.
    #[bench]
    fn settod_time_arg(b: &mut Bencher) {
        b.iter(|| black_box(settod_time(black_box(1_700_000_000), black_box(1))));
    }

    /// `getrusage`'s two refusals, in Linux's order.
    #[bench]
    fn getrusage_arg_check(b: &mut Bencher) {
        b.iter(|| black_box(getrusage_args(black_box(0), black_box(false))));
    }
}

/// Whether `clockid` is the caller's own process CPU clock:
/// `CLOCK_PROCESS_CPUTIME_ID`, or `MAKE_PROCESS_CPUCLOCK(0, kind)`.
fn sleeps_on_own_process_cpu(clockid: usize) -> bool {
    use linux_object::time::{CpuClock, CpuClockOwner};
    const CLOCK_PROCESS_CPUTIME_ID: i32 = 2;
    clockid as u32 as i32 == CLOCK_PROCESS_CPUTIME_ID
        || matches!(
            CpuClock::from_raw(clockid),
            Ok(Some(CpuClock {
                owner: CpuClockOwner::Process(0),
                ..
            }))
        )
}

/// What is left of a sleep of `request` CPU time that began when the process
/// had used `start`, now that it has used `now` and had used `before` when
/// the last leg of the sleep began. `None` once the request is used up, and
/// also when the last leg used no CPU at all: nothing else in the process
/// runs, so its CPU time would never reach the end (Linux sleeps for ever
/// there; this ends the sleep instead).
fn cpu_sleep_left(
    start: Duration,
    before: Duration,
    now: Duration,
    request: Duration,
) -> Option<Duration> {
    let used = now.saturating_sub(start);
    if used >= request || now <= before {
        return None;
    }
    Some(request - used)
}

#[cfg(test)]
mod cpu_sleep_left_tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// A sleep whose elapsed time ran out a little before the CPU time did
    /// goes on for the difference.
    #[test]
    fn a_sleep_short_of_its_cpu_time_goes_on_for_the_rest() {
        assert_eq!(
            cpu_sleep_left(100 * MS, 100 * MS, 5096 * MS, 5000 * MS),
            Some(4 * MS)
        );
    }

    #[test]
    fn a_sleep_that_has_had_its_cpu_time_ends() {
        assert_eq!(cpu_sleep_left(0 * MS, 0 * MS, 5000 * MS, 5000 * MS), None);
        assert_eq!(cpu_sleep_left(0 * MS, 0 * MS, 6000 * MS, 5000 * MS), None);
    }

    /// No CPU used during the last leg: the clock is not moving and the
    /// sleep would never end.
    #[test]
    fn a_process_whose_cpu_time_stands_still_is_not_slept_for_ever() {
        assert_eq!(cpu_sleep_left(0 * MS, 10 * MS, 10 * MS, 5000 * MS), None);
    }

    #[test]
    fn only_the_callers_own_process_clock_sleeps_on_cpu_time() {
        assert!(sleeps_on_own_process_cpu(2));
        // MAKE_PROCESS_CPUCLOCK(0, CPUCLOCK_SCHED) = -6.
        assert!(sleeps_on_own_process_cpu((-6i32) as u32 as usize));
        assert!(!sleeps_on_own_process_cpu(1));
        assert!(!sleeps_on_own_process_cpu(0));
        // Another process's clock (pid 7, SCHED).
        assert!(!sleeps_on_own_process_cpu((!7i32 << 3 | 2) as u32 as usize));
    }
}
