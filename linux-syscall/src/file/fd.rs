//! File descriptor operations
//!
//! - open(at)
//! - close
//! - dup2
//! - pipe

use super::*;
use crate::outparams::{commit_and_report_old_with, hand_out_pair};
use alloc::string::String;
use alloc::sync::Arc;
use linux_object::error::LxResult;
use linux_object::fs::{FdObject, SignalFd, TimerFd, UprobeFile};
use linux_object::time::{timerfd_clock_base, TimeSpec};
use rcore_fs::vfs::INode;

/// `struct itimerspec` for `timerfd_settime`/`timerfd_gettime`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ITimerSpec {
    it_interval: TimeSpec,
    it_value: TimeSpec,
}

/// The `timerfd` pair is two `timespec`s, so its 32-bit image is the same
/// halving as every other one: see [`crate::narrow`]. The fields are private
/// here, which is why the implementation lives next to them.
impl crate::narrow::Narrow for ITimerSpec {
    const WORDS: usize = 4;

    fn to_words(self, out: &mut [u64]) {
        crate::narrow::Narrow::to_words(self.it_interval, &mut out[0..2]);
        crate::narrow::Narrow::to_words(self.it_value, &mut out[2..4]);
    }

    fn from_words(words: &[u64]) -> Self {
        Self {
            it_interval: crate::narrow::Narrow::from_words(&words[0..2]),
            it_value: crate::narrow::Narrow::from_words(&words[2..4]),
        }
    }
}

impl ITimerSpec {
    /// Saturating: the fields come straight from userspace, where
    /// `sec * 1_000_000_000` overflows a `u64` well inside the range a
    /// `time_t` can hold. Callers validate first; this is the backstop.
    fn value_ns(&self) -> u64 {
        (self.it_value.sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(self.it_value.nsec as u64)
    }
    fn interval_ns(&self) -> u64 {
        (self.it_interval.sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(self.it_interval.nsec as u64)
    }
    fn from_ns(interval_ns: u64, value_ns: u64) -> Self {
        let ts = |ns: u64| TimeSpec {
            sec: (ns / 1_000_000_000) as usize,
            nsec: (ns % 1_000_000_000) as usize,
        };
        ITimerSpec {
            it_interval: ts(interval_ns),
            it_value: ts(value_ns),
        }
    }
}

/// `owner` is the fsuid of whoever opens: a new pty pair is theirs.
fn prepare_open_inode(inode: Arc<dyn INode>, owner: u32, group: u32) -> LxResult<Arc<dyn INode>> {
    // A socket or an anonymous object reached through `/proc/<pid>/fd/N`
    // has no open to call again: `sock_no_open` and the anonymous inodes
    // answer `ENXIO`.
    if inode.downcast_ref::<FdObject>().is_some() {
        return Err(LxError::ENXIO);
    }
    // `/dev/nvidiactl` and `/dev/nvidia<N>`: every open is its own RM file
    // (its clients are freed when it closes), and a GPU the RM never brought
    // up does not open at all.
    #[cfg(target_arch = "x86_64")]
    if let Some(nv) = inode.downcast_ref::<linux_object::fs::devfs::NvidiaDev>() {
        return nv.open_client().map_err(LxError::from);
    }
    // `/dev/nvidia-uvm`: every open is its own, a VA space once initialised.
    #[cfg(target_arch = "x86_64")]
    if let Some(uvm) = inode.downcast_ref::<linux_object::fs::devfs::nvidia_uvm::UvmDev>() {
        return Ok(uvm.open_client());
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(tools) = inode.downcast_ref::<linux_object::fs::devfs::nvidia_uvm::UvmToolsDev>() {
        return Ok(tools.open_client());
    }
    Ok(
        if inode
            .downcast_ref::<linux_object::fs::pty::PtmxINode>()
            .is_some()
        {
            linux_object::fs::pty::alloc_ptmx(owner)
        } else if let Some(ptmx) = inode.downcast_ref::<linux_object::fs::pty::devpts::PtmxNode>() {
            // The `ptmx` of a `newinstance` devpts mount: a pair of its own.
            ptmx.open_master(owner, group)
        } else if let Some(pts) = inode.downcast_ref::<linux_object::fs::pty::devpts::PtsNode>() {
            // `/dev/pts/N`, by whatever name it was reached: its slave; or,
            // reached through a descriptor of the name once its master is
            // closed, `EIO`, as `pts_unix98_lookup` says ("Master must be
            // open before slave").
            pts.open().ok_or(LxError::EIO)?
        } else if let Some(ptmx) = inode.downcast_ref::<linux_object::fs::devfs::PtmxINode>() {
            ptmx.open_master().map_err(LxError::from)?
        } else if let Some(c) = inode.downcast_ref::<linux_object::fs::ublk::UblkChar>() {
            // `/dev/ublkcN`: its server's, one open at a time.
            c.claim()?;
            inode
        } else if let Some(pcm) = inode.downcast_ref::<linux_object::fs::devfs::PcmDev>() {
            // Raw ALSA hw PCMs are single-client: while one fd owns
            // `/dev/snd/pcmC*D0p`, the next open must fail with EBUSY.
            pcm.open_client().map_err(LxError::from)?
        } else if let Some(dsp) = inode.downcast_ref::<linux_object::fs::devfs::DspDev>() {
            // `/dev/dsp<N>` shares that claim: the OSS node and the native
            // PCM are two front ends onto one unmixed hardware ring, so
            // whichever is second gets EBUSY. That is what makes a bare
            // `mpg123 file.mp3` fall through from OSS to ALSA (and the
            // daemon) instead of playing into PulseAudio's ring.
            dsp.open_client().map_err(LxError::from)?
        } else if let Some(timer) = inode.downcast_ref::<linux_object::fs::devfs::TimerDev>() {
            // `/dev/snd/timer` too: every open is its own ALSA timer
            // instance (selection, params, event queue), as on Linux.
            timer.open_client()
        } else if let Some(drm) = inode.downcast_ref::<linux_object::fs::devfs::DrmDev>() {
            // `/dev/dri/card*` / `renderD*`: per-open ATOMIC_CLIENT + event
            // queue (F-M7). GEM handles remain global for now.
            drm.open_client()
        } else {
            inode
        },
    )
}

/// The three commands `flock(2)` accepts, after `LOCK_NB` is taken off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlockCmd {
    /// `LOCK_SH`: shared, read lock.
    Shared,
    /// `LOCK_EX`: exclusive, write lock.
    Exclusive,
    /// `LOCK_UN`: drop whatever this fd held.
    Unlock,
}

/// `flock_translate_cmd()`, which is a `switch` on three exact values and not
/// a bitmask.
///
/// Reading the argument through a `bitflags` type accepted three things Linux
/// refuses, each of which came back as "lock acquired": `flock(fd, 0)`, which
/// names no command at all; `flock(fd, LOCK_SH | LOCK_EX)`, which names two;
/// and any high bit, because the argument was first truncated to a byte, so
/// `flock(fd, 0x102)` took an exclusive lock on the strength of its low byte.
fn flock_translate(operation: usize) -> LxResult<(FlockCmd, bool)> {
    const LOCK_SH: u32 = 1;
    const LOCK_EX: u32 = 2;
    const LOCK_NB: u32 = 4;
    const LOCK_UN: u32 = 8;
    // `SYSCALL_DEFINE2(flock, unsigned int, fd, unsigned int, cmd)`: 32 bits,
    // not 8.
    let cmd = operation as u32;
    let nonblock = cmd & LOCK_NB != 0;
    let cmd = match cmd & !LOCK_NB {
        LOCK_SH => FlockCmd::Shared,
        LOCK_EX => FlockCmd::Exclusive,
        LOCK_UN => FlockCmd::Unlock,
        _ => return Err(LxError::EINVAL),
    };
    Ok((cmd, nonblock))
}

/// `O_CLOEXEC`, as every anonymous-fd constructor spells it: `EFD_CLOEXEC`,
/// `TFD_CLOEXEC`, `SFD_CLOEXEC`, `IN_CLOEXEC`, `EPOLL_CLOEXEC` and
/// `SOCK_CLOEXEC` are all the same bit, and all land on `OpenFlags::CLOEXEC`.
/// `dup3(2)`'s only flag is that same bit under its plain name, and reads it
/// from here.
pub(crate) const ANON_CLOEXEC: usize = 0o2_000_000;
/// `O_NONBLOCK`, likewise: `EFD_NONBLOCK`, `TFD_NONBLOCK`, `SFD_NONBLOCK`,
/// `IN_NONBLOCK`. Lands on `OpenFlags::NON_BLOCK`.
pub(crate) const ANON_NONBLOCK: usize = 0o4_000;

/// `EFD_SEMAPHORE` (`<linux/eventfd.h>`: `1 << 0`), the one flag `eventfd2`
/// has of its own. `OpenFlags` spells that bit `WRONLY`, which is why
/// `EventFd` reads it back under that name.
///
/// It used to be declared inside `sys_eventfd2`, where no test could name it,
/// while the test module below carried a second copy of the literal: the two
/// agreed, and nothing checked that they went on agreeing.
pub(crate) const EFD_SEMAPHORE: usize = 1;

/// `timerfd_settime(2)`'s flags (`<linux/timerfd.h>`): read the deadline as
/// absolute rather than as an offset from now.
const TFD_TIMER_ABSTIME: usize = 1;
/// See [`TFD_TIMER_ABSTIME`]. Accepted and ignored: it asks to be woken with
/// `ECANCELED` when the realtime clock is stepped, and nothing here steps it
/// behind a timer's back.
const TFD_TIMER_CANCEL_ON_SET: usize = 2;

/// `TFD_SETTIME_FLAGS`: whether `timerfd_settime` accepts this flag word.
/// Anything else is `EINVAL`, which is how a caller finds out the kernel is
/// older than the flag it asked for.
fn timerfd_settime_flags_ok(flags: usize) -> bool {
    flags & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) == 0
}

/// `close_range(2)`'s flags (`<linux/close_range.h>`).
const CLOSE_RANGE_UNSHARE: usize = 1 << 1;
/// See [`CLOSE_RANGE_UNSHARE`].
const CLOSE_RANGE_CLOEXEC: usize = 1 << 2;

/// What a `close_range(2)` call turns out to be asking for. The two are not
/// variations on one another: one of them leaves every descriptor open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseRangeAction {
    /// `CLOSE_RANGE_CLOEXEC`: mark the range close-on-exec, leave it open.
    MarkCloexec,
    /// No `CLOSE_RANGE_CLOEXEC`: close the range.
    Close,
}

/// All of `close_range(2)`'s decision, with the clamped range beside it.
///
/// `flags` is load-bearing and must NOT be dropped:
/// - `CLOSE_RANGE_CLOEXEC` means "MARK this range close-on-exec"; the
///   descriptors stay open and usable. Treating it as "close" turns a routine
///   hardening call (glibc, dbus, systemd and GLib all make one) into a mass
///   close of live fds -- which is also what these two numbers standing in
///   for each other would do, because the kernel would then see no flag here
///   at all and fall to the closing branch.
/// - `CLOSE_RANGE_UNSHARE` asks for a private fd table first; this kernel
///   never shares one between processes, so it is a no-op rather than an
///   error.
/// - Any other bit must be `EINVAL`, which is how callers detect an old
///   kernel and fall back.
fn close_range_action(
    first: usize,
    last: usize,
    flags: usize,
) -> LxResult<(CloseRangeAction, FileDesc, FileDesc)> {
    if flags & !(CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC) != 0 || first > last {
        return Err(LxError::EINVAL);
    }
    let action = if flags & CLOSE_RANGE_CLOEXEC != 0 {
        CloseRangeAction::MarkCloexec
    } else {
        CloseRangeAction::Close
    };
    // `FileDesc` is an i32, so the canonical `close_range(3, ~0U, 0)` idiom
    // would wrap `last` to -1 and silently match nothing. Clamp.
    Ok((
        action,
        FileDesc::from(first.min(i32::MAX as usize)),
        FileDesc::from(last.min(i32::MAX as usize)),
    ))
}

/// `dup3(2)`'s argument check: the two things it refuses where `dup2` does
/// not. Its only flag is `O_CLOEXEC`, the same bit as [`ANON_CLOEXEC`], read
/// from there rather than written out a third time.
fn dup3_args_ok(fd1: usize, fd2: usize, flags: usize) -> bool {
    fd1 != fd2 && flags & !ANON_CLOEXEC == 0
}

/// The open flags an anonymous-fd constructor was asked for, or `EINVAL` if
/// the caller set a bit that syscall does not have.
///
/// `OpenFlags::from_bits_truncate` alone answers the wrong question: it drops
/// what it does not recognise in silence, so `eventfd2(0, 0x4000_0000)` used
/// to hand back an ordinary eventfd instead of the `EINVAL` Linux answers.
/// Each of these syscalls checks its own word against its own set
/// (`EFD_FLAGS_SET`, `TFD_CREATE_FLAGS`, `SFD_FLAGS_SET`, ...), and this is
/// that check, written once. `inotify_init1` was the only one of the five
/// doing it.
pub(crate) fn anon_fd_flags(flags: usize, allowed: usize) -> Result<OpenFlags, LxError> {
    if flags & !allowed != 0 {
        return Err(LxError::EINVAL);
    }
    // Truncating is right now that the word is known to hold nothing else:
    // a bit inside `allowed` that `OpenFlags` does not name is the syscall's
    // own (`EFD_SEMAPHORE`), read back through its own name by whoever owns
    // it.
    Ok(OpenFlags::from_bits_truncate(flags))
}

/// Decode an `open`/`openat` flag word as `build_open_flags` does.
///
/// A bit Linux does not define is dropped, as `open(2)` drops it. The one it
/// defines and this kernel cannot honour is `O_TMPFILE`: `EINVAL` when it is
/// malformed, `EOPNOTSUPP` when it is not, but never a normal fd to a named
/// file. Also used by `TIOCGPTPEER`, after its own narrower check.
pub(crate) fn open_flags(flags: usize) -> Result<OpenFlags, LxError> {
    // `build_open_how`: `how.flags = flags & VALID_OPEN_FLAGS`. `open` and
    // `openat` drop a bit they do not know without a word (only `openat2`
    // refuses one), so a program built against newer headers still opens
    // its file.
    let flags = flags & (OpenFlags::all().bits() | O_TMPFILE_BIT);
    // Linux 6.4+: "Block bugs where O_DIRECTORY | O_CREAT created regular
    // files", ahead of everything else `build_open_flags` looks at.
    let create_dir = OpenFlags::CREATE.bits() | OpenFlags::DIRECTORY.bits();
    if flags & create_dir == create_dir {
        return Err(LxError::EINVAL);
    }
    if flags & O_TMPFILE_BIT != 0 {
        // `O_TMPFILE` is `__O_TMPFILE | O_DIRECTORY`; the bit alone (or with
        // `O_CREAT`) is `EINVAL`, and so is an unnamed file nobody may write.
        let tmpfile = O_TMPFILE_BIT | OpenFlags::DIRECTORY.bits();
        if flags & (tmpfile | OpenFlags::CREATE.bits()) != tmpfile || flags & 0b11 == 0 {
            return Err(LxError::EINVAL);
        }
        // A well-formed one asks for an unnamed file, which no filesystem
        // here can make: what `vfs_tmpfile` answers for a directory with
        // no `->tmpfile`, and what glibc and systemd take to mean "fall
        // back to a named temporary file". A normal fd would be a lie.
        return Err(LxError::EOPNOTSUPP);
    }
    Ok(path_open_flags(OpenFlags::from_bits_truncate(flags)))
}

/// `__O_TMPFILE`, which `OpenFlags` does not name: nothing here creates an
/// unnamed file.
const O_TMPFILE_BIT: usize = 0o20000000;

/// `MAXSYMLINKS`: how many links one walk follows before it is `ELOOP`.
const FOLLOW_MAX_LINKS: usize = 40;

/// Where `open(O_CREAT)` goes on after the dangling link `link`, found in
/// `dir_path`: its target, read the way the walk reads it -- from the root
/// when it starts with `/`, from the link's own directory otherwise.
fn dangling_link_target(link: &Arc<dyn INode>, dir_path: &str) -> LxResult<String> {
    let mut buf = [0u8; 4096];
    let len = link.read_at(0, &mut buf)?;
    // The bytes as the walk reads them (`rcore_fs::path_bytes`).
    let target = kernel_hal::user_path::bytes_to_path(&buf[..len]);
    let target: &str = &target;
    if target.is_empty() {
        return Err(LxError::ENOENT);
    }
    Ok(if target.starts_with('/') {
        String::from(target)
    } else {
        alloc::format!("{}/{}", dir_path.trim_end_matches('/'), target)
    })
}

/// `/sys` and `/proc/sys`, whose read-only files refuse a writer at open.
fn kernfs_like(path: &str) -> bool {
    path.starts_with("/sys/") || path.starts_with("/proc/sys/")
}

/// What `may_open` asks of the inode for an access mode: `ACC_MODE` maps
/// the mode `3`, which opens neither for reading nor for writing (ioctl-only
/// opens, `fdformat`), to BOTH permissions, so it is no way round them.
fn open_needs(flags: OpenFlags) -> (bool, bool) {
    if flags.is_path() {
        return (false, false);
    }
    if flags.bits() & 0b11 == 0b11 {
        return (true, true);
    }
    (flags.readable(), flags.writable())
}

/// What `open`/`openat` keep of a flag word: [`open_flags`], plus the
/// `O_LARGEFILE` that `build_open_how` adds on every 64-bit kernel
/// (`force_o_largefile`), which `O_PATH` then takes away again with the
/// rest. glibc does not pass it (musl does, on every `open`), so `F_GETFL`
/// of a file a glibc program opened said it was missing, where Linux 6.18
/// reports `0100000` for an `O_RDONLY` one.
fn openat_flags(flags: usize) -> Result<OpenFlags, LxError> {
    open_flags(flags | OpenFlags::LARGEFILE.bits())
}

/// `build_open_flags`: under `O_PATH` the kernel keeps `O_DIRECTORY`,
/// `O_NOFOLLOW` and `O_CLOEXEC` and **drops every other bit**, the access
/// mode among them.
///
/// Dropping them is not tidiness. `open("/proc/self", O_PATH|O_RDWR)` must
/// not take write permission on `/proc/self`, `O_PATH|O_TRUNC` must not
/// truncate, and `O_PATH|O_CREAT` must not create: a path descriptor opens
/// no file, so no flag about an open file can apply to it.
fn path_open_flags(flags: OpenFlags) -> OpenFlags {
    if !flags.is_path() {
        return flags;
    }
    flags & (OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW | OpenFlags::CLOEXEC)
}

impl Syscall<'_> {
    /// `timerfd_create(2)`: a timer delivered through a readable fd. The
    /// `wl_event_loop` (libwayland) arms one for all its timers.
    pub fn sys_timerfd_create(&self, clockid: usize, flags: usize) -> SysResult {
        info!("timerfd_create: clockid={}, flags={:#x}", clockid, flags);
        // The `clockid` used to be logged and then dropped, so every timerfd
        // ran on the monotonic clock whatever the caller asked for. An
        // absolute `CLOCK_REALTIME` deadline -- seconds since 1970 -- was
        // then armed as monotonic nanoseconds since boot, i.e. decades away:
        // the timer simply never fired.
        let clock = timerfd_clock_base(clockid)?;
        let open_flags = anon_fd_flags(flags, ANON_CLOEXEC | ANON_NONBLOCK)?;
        // `O_RDWR`, as `anon_inode_getfile` is given for every anonymous
        // object but inotify's: it is what `F_GETFL` reports and what the
        // mode of the `/proc/<pid>/fd` link says.
        let tfd = TimerFd::new_on(
            open_flags | OpenFlags::RDWR,
            clock,
            linux_object::process::time_ns::TimensClock::of(clockid),
        );
        let fd = self.linux_process().add_file(tfd)?;
        Ok(fd.into())
    }

    /// `timerfd_settime(2)`: arm/disarm the timer (`TFD_TIMER_ABSTIME` = bit 0).
    pub fn sys_timerfd_settime(
        &self,
        fd: FileDesc,
        flags: usize,
        new_value: UserInPtr<ITimerSpec>,
        old_value: UserOutPtr<ITimerSpec>,
    ) -> SysResult {
        self.timerfd_settime_at(fd, flags, new_value, old_value, self.narrow_abi())
    }

    /// `timerfd_settime`, with the width of the two `struct timespec`s given
    /// rather than asked of the process, so that i386's `timerfd_settime64`
    /// (411) is this call with `abi32 = false`. See
    /// [`crate::compat32::time64`].
    pub(crate) fn timerfd_settime_at(
        &self,
        fd: FileDesc,
        flags: usize,
        new_value: UserInPtr<ITimerSpec>,
        mut old_value: UserOutPtr<ITimerSpec>,
        abi32: bool,
    ) -> SysResult {
        // `SYSCALL_DEFINE4(timerfd_settime)` copies the new value in first
        // (`EFAULT`); `do_timerfd_settime` then refuses a bad flag or an
        // out-of-range `timespec` (`EINVAL`, the same rule as
        // `timer_settime`) before it looks the descriptor up (`EBADF`, or
        // `EINVAL` for one that is no timerfd).
        let v = crate::narrow::narrow_get(abi32, &new_value)?;
        if !timerfd_settime_flags_ok(flags) || !v.it_interval.valid() || !v.it_value.valid() {
            return Err(LxError::EINVAL);
        }
        let file_like = self.linux_process().get_open_file_like(fd)?;
        let tfd = file_like.downcast_ref::<TimerFd>().ok_or(LxError::EINVAL)?;
        let (iv, rem) = tfd.get_time();
        let old = ITimerSpec::from_ns(iv, rem);
        // The old value is reported LAST, after the timer is set, as
        // timerfd_settime(2) does.
        commit_and_report_old_with(
            old,
            |old| crate::narrow::narrow_put_if_not_null(abi32, &mut old_value, old),
            || {
                info!(
                    "timerfd_settime: fd={:?}, flags={:#x}, value_ns={}, interval_ns={}",
                    fd,
                    flags,
                    v.value_ns(),
                    v.interval_ns()
                );
                let abs = flags & TFD_TIMER_ABSTIME != 0;
                let mut value_ns = v.value_ns();
                // An absolute expiry on a clock a time namespace moves is on
                // the caller's clock (`timens_ktime_to_host`), and never so
                // far back that it reads as a disarm.
                if abs && value_ns != 0 && tfd.timens_clock().is_some() {
                    let own = core::time::Duration::from_nanos(value_ns);
                    let host =
                        linux_object::process::time_ns::current().to_host(tfd.timens_clock(), own);
                    value_ns = (host.as_nanos() as u64).max(1);
                }
                tfd.set_time(value_ns, v.interval_ns(), abs);
                Ok(())
            },
        )?;
        Ok(0)
    }

    /// `timerfd_gettime(2)`: report the time until the next expiration.
    pub fn sys_timerfd_gettime(
        &self,
        fd: FileDesc,
        curr_value: UserOutPtr<ITimerSpec>,
    ) -> SysResult {
        self.timerfd_gettime_at(fd, curr_value, self.narrow_abi())
    }

    /// `timerfd_gettime`, with the width given rather than asked of the
    /// process: i386's `timerfd_gettime64` (410) is this call with
    /// `abi32 = false`. See [`crate::compat32::time64`].
    pub(crate) fn timerfd_gettime_at(
        &self,
        fd: FileDesc,
        mut curr_value: UserOutPtr<ITimerSpec>,
        abi32: bool,
    ) -> SysResult {
        let file_like = self.linux_process().get_open_file_like(fd)?;
        let tfd = file_like.downcast_ref::<TimerFd>().ok_or(LxError::EINVAL)?;
        let (iv, rem) = tfd.get_time();
        crate::narrow::narrow_put(abi32, &mut curr_value, ITimerSpec::from_ns(iv, rem))?;
        Ok(0)
    }

    /// `signalfd4(2)`: accept the signals in `mask` through a readable fd. With
    /// `fd == -1` a new signalfd is created; otherwise the existing fd's mask is
    /// replaced. The caller is expected to also block those signals
    /// (`sigprocmask`) so they stay pending for the fd — which libwayland does.
    ///
    /// The order below is Linux's: `sizemask`, then the set itself, then
    /// (in `do_signalfd4`) the flag word.
    pub fn sys_signalfd4(
        &self,
        fd: FileDesc,
        mask: UserInPtr<u64>,
        sizemask: usize,
        flags: usize,
    ) -> SysResult {
        // How wide the caller's `sigset_t` is. Every other syscall in this
        // tree that takes one asks (see [`check_sigsetsize`]); this one took
        // the word, named it `_sizemask`, and read eight bytes regardless.
        // `SYSCALL_DEFINE4(signalfd4)` asks it, then copies the mask in,
        // and only then does `do_signalfd4` look at the flag word -- which
        // is refused whether or not `fd` names an existing signalfd.
        crate::signal::check_sigsetsize(sizemask)?;
        let sigmask = mask.read()?;
        let open_flags = anon_fd_flags(flags, ANON_CLOEXEC | ANON_NONBLOCK)?;
        info!(
            "signalfd4: fd={:?}, mask={:#x}, flags={:#x}",
            fd, sigmask, flags
        );
        let proc = self.linux_process();
        // Only `-1` asks for a new one: any other number is a descriptor
        // to look up (`fdget`), so `-2` is `EBADF`, not a new signalfd.
        if <FileDesc as Into<i32>>::into(fd) != -1 {
            // Update an existing signalfd's accepted-signal set.
            let file_like = proc.get_open_file_like(fd)?;
            let sfd = file_like
                .downcast_ref::<SignalFd>()
                .ok_or(LxError::EINVAL)?;
            sfd.set_mask(sigmask);
            return Ok(fd.into());
        }
        let sfd = SignalFd::new(sigmask, open_flags | OpenFlags::RDWR);
        let new_fd = proc.add_file(sfd)?;
        Ok(new_fd.into())
    }
    /// Opens or creates a file, depending on the flags passed to the call. Returns an integer with the file descriptor.
    pub async fn sys_open(&self, path: UserInPtr<u8>, flags: usize, mode: usize) -> SysResult {
        self.sys_openat_waiting(FileDesc::CWD, path, flags, mode)
            .await
    }

    /// `creat(2)`, an `open` with `O_CREAT | O_WRONLY | O_TRUNC`. glibc's
    /// `creat` makes it by number here.
    #[cfg(target_arch = "x86_64")]
    pub async fn sys_creat(&self, path: UserInPtr<u8>, mode: usize) -> SysResult {
        let flags = OpenFlags::CREATE | OpenFlags::WRONLY | OpenFlags::TRUNCATE;
        self.sys_open(path, flags.bits(), mode).await
    }

    /// `openat(2)` as the dispatchers make it: [`sys_openat`](Self::sys_openat),
    /// and, for a FIFO opened without `O_NONBLOCK` with nobody at its other
    /// end, the wait for someone (`fifo_open`). A signal ends the wait with
    /// `EINTR`, which an `SA_RESTART` handler turns into the open again.
    pub async fn sys_openat_waiting(
        &self,
        dir_fd: FileDesc,
        path: UserInPtr<u8>,
        flags: usize,
        mode: usize,
    ) -> SysResult {
        let path = path.as_c_path()?;
        self.openat_path_waiting(dir_fd, &path, flags, mode).await
    }

    /// [`sys_openat_waiting`](Self::sys_openat_waiting) of a path already
    /// read from the caller: what `openat2` opens once it has judged the
    /// walk (see `openat2`).
    pub(super) async fn openat_path_waiting(
        &self,
        dir_fd: FileDesc,
        path: &str,
        flags: usize,
        mode: usize,
    ) -> SysResult {
        let mut waits = None;
        let ret = self.openat_path(dir_fd, path, flags, mode, Some(&mut waits));
        let Some((file, partner)) = waits else {
            if let Ok(fd) = ret {
                // `do_dentry_open`: the permission listeners, then the leases.
                // An open defers its `IN_OPEN` only while one listens.
                if super::inotify_hooks::defers_open() {
                    self.open_permission_of(FileDesc::from(fd)).await?;
                }
                self.break_leases_of_open(FileDesc::from(fd), flags).await?;
            }
            return ret;
        };
        let inode = file.inode();
        let end = inode.downcast_ref::<Pipe>().ok_or(LxError::EINVAL)?;
        // Dropping `file` on the way out takes its end of the pipe back.
        linux_object::process::interruptible(end.partner(partner)).await?;
        let fd = self.linux_process().add_file(file)?;
        Ok(fd.into())
    }

    /// fanotify's `FAN_OPEN_PERM` for the file just opened as `fd`, and its
    /// `FAN_OPEN`: on a refusal the descriptor is closed again.
    async fn open_permission_of(&self, fd: FileDesc) -> LxResult<()> {
        let proc = self.linux_process();
        let Ok(file) = proc.get_file_like(fd)?.downcast_arc::<File>() else {
            return Ok(());
        };
        let hook: core::pin::Pin<
            alloc::boxed::Box<dyn core::future::Future<Output = LxResult<()>> + Send + '_>,
        > = alloc::boxed::Box::pin(super::inotify_hooks::open_permission(&file));
        let res = hook.await;
        if res.is_err() {
            let _ = proc.close_file(fd);
        }
        res
    }

    /// `break_lease` of `do_dentry_open`, for the file just opened as `fd`:
    /// on failure the descriptor is closed again.
    async fn break_leases_of_open(&self, fd: FileDesc, flags: usize) -> LxResult<()> {
        if !super::lease::active() {
            return Ok(());
        }
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        let open = file_like.flags();
        if open.is_path() {
            return Ok(());
        }
        let Some(file) = file_like.downcast_ref::<File>() else {
            return Ok(());
        };
        let meta = file.inode().metadata()?;
        if meta.type_ != FileType::File {
            return Ok(());
        }
        let writes = open.writable() || flags & OpenFlags::TRUNCATE.bits() != 0;
        let res = self
            .break_leases(
                (meta.dev, meta.inode),
                Some(&file_like),
                writes,
                open.non_block(),
            )
            .await;
        if res.is_err() {
            let _ = proc.close_file(fd);
        }
        res
    }

    /// open file relative to directory file descriptor
    ///
    /// All of `openat(2)` but one wait: a FIFO with nobody at its other end
    /// is opened at once, as [`sys_openat_waiting`](Self::sys_openat_waiting)
    /// opens it once someone comes.
    pub fn sys_openat(
        &self,
        dir_fd: FileDesc,
        path: UserInPtr<u8>,
        flags: usize,
        mode: usize,
    ) -> SysResult {
        self.openat(dir_fd, path, flags, mode, None)
    }

    /// What an open of `/dev/tty`, by any name, opens: the caller's
    /// controlling terminal, and `ENXIO` with none (`tty_open_current_tty`):
    /// sudo, ssh and pinentry take that answer as "ask some other way"
    /// instead of prompting on a VT nobody is looking at.
    ///
    /// With `tty.ctty=0` the record is not trusted and the guess from before
    /// comes back. A process RUNNING ON A PTY (the shell inside
    /// foot/alacritty) must get its own pts back, not the VT: busybox ash
    /// opens /dev/tty for job control, and handing it the VT read and wrote
    /// ANOTHER terminal's foreground pgrp (the first pty shell's tcsetpgrp()
    /// stamped its pid into the VT's fg_pgrp, and every later pty shell spun
    /// in killpg(0, SIGTTIN) without a prompt). So stdin/stdout/stderr on a
    /// pts means that pty; anything else is the caller's own VT, never the
    /// active one (a background-VT shell's `tcgetpgrp` would never match its
    /// own group, and busybox spun on `SIGTTIN` on every spare VT).
    fn dev_tty_inode(&self) -> LxResult<Arc<dyn INode>> {
        let proc = self.linux_process();
        if linux_object::fs::ctty::strict() {
            return linux_object::fs::ctty::controlling_inode(proc);
        }
        let pts = (0i32..3).find_map(|n| {
            let f = proc.get_file_like(FileDesc::from(n)).ok()?;
            let file = f.downcast_ref::<File>()?;
            let inode = file.inode();
            let slave = inode.as_any_ref().downcast_ref::<pty::PtySlave>()?;
            pty::reopen_pts(slave.pty_id())
        });
        Ok(pts.unwrap_or_else(|| linux_object::fs::stdio::vt_stdin(proc.vt())))
    }

    /// [`sys_openat`](Self::sys_openat), which hands a FIFO end that has to
    /// wait for the other side to `waits`, when there is one, instead of
    /// opening it.
    fn openat(
        &self,
        dir_fd: FileDesc,
        path: UserInPtr<u8>,
        flags: usize,
        mode: usize,
        waits: Option<&mut Option<(Arc<File>, FifoPartner)>>,
    ) -> SysResult {
        let path = path.as_c_path()?;
        self.openat_path(dir_fd, &path, flags, mode, waits)
    }

    /// [`openat`](Self::openat) of a path already read from the caller.
    pub(super) fn openat_path(
        &self,
        dir_fd: FileDesc,
        path: &str,
        flags: usize,
        mode: usize,
        mut waits: Option<&mut Option<(Arc<File>, FifoPartner)>>,
    ) -> SysResult {
        let proc = self.linux_process();
        if super::tmpfile::wants_tmpfile(flags & (OpenFlags::all().bits() | O_TMPFILE_BIT))? {
            return self.open_tmpfile(dir_fd, path, flags, mode);
        }
        let flags = openat_flags(flags)?;
        info!(
            "openat: dir_fd={:?}, path={:?}, flags={:?}, mode={:#o}",
            dir_fd, path, flags, mode
        );
        let follow = !flags.contains(OpenFlags::NOFOLLOW);

        // The whole resolution runs inside a closure so its many `?`/`return`
        // exit points funnel into one `ret`, which the boot-trace recorder
        // (below) sees — including the ENOENT misses that reveal how ld.so
        // probes its library search path. The closure is a zero-cost wrapper:
        // no allocation, no extra work, just structure.
        let ret: SysResult = (|| {
            // Pseudo-terminals. Opening `/dev/ptmx` mints a brand-new master (each
            // open must yield an independent PTY pair). `/dev/pts/N` is not
            // special: devpts finds it, and the open below checks who may
            // open it, as for any other node.
            // Every path handled specially below hands back a character
            // device, so an `O_DIRECTORY` over one of them is answered before
            // the work of minting a PTY starts.
            // ... unless this is an `O_PATH` open, which opens no file at
            // all: Linux never calls `f_op->open` for one, so it mints no
            // PTY and claims no single-client device. The generic path below
            // hands back the node itself, which is what a path descriptor is.
            let open_file = !flags.is_path();
            if open_file && (path == "/dev/ptmx" || path == "/dev/tty") {
                open_resolved_type(flags, FileType::CharDevice)?;
            }
            if open_file && path == "/dev/ptmx" {
                let inode = pty::alloc_ptmx(proc.fsuid());
                let file = File::new(inode, flags, String::from("/dev/ptmx"));
                let fd = proc.add_file(file)?;
                return Ok(fd.into());
            }
            // `/dev/tty` by its own name: the caller's terminal, without a
            // walk ([`Self::dev_tty_inode`]). Any other name of the node
            // comes to the same answer after the walk, below.
            if open_file && path == "/dev/tty" {
                let file = File::new(self.dev_tty_inode()?, flags, String::from("/dev/tty"));
                let fd = proc.add_file(file)?;
                return Ok(fd.into());
            }

            // `walked` is where the walk ended: what the file is named.
            // A creation in a FUSE directory is its server's `CREATE`,
            // which opens the file too: kept until the open takes it.
            let mut fuse_create = None;
            let (inode, created, walked) = if flags.contains(OpenFlags::CREATE) {
                // A dangling link names the file to create: the name the walk
                // goes on with, once one was followed, and how many were.
                let mut through_link: Option<String> = None;
                let mut hops = 0usize;
                loop {
                    let path: &str = through_link.as_deref().unwrap_or(path);
                    // `open("", O_CREAT)` is `ENOENT`; `open("/", O_CREAT)`, like
                    // `.` and `..`, names a directory, `EISDIR`. Split as a plain
                    // name, either used to create a file called "" in the working
                    // directory.
                    let (dir_path, last) = super::dir::last_component(path)?;
                    let file_name = last.to_open_create(super::dir::has_trailing_slash(path))?;
                    // relative to cwd
                    let (dir_inode, mut walked) = proc.lookup_parent_walked(dir_fd, dir_path)?;
                    let dir_metadata = dir_inode.metadata()?;
                    // Only a name to make needs `w` on the directory: `lookup_open`
                    // keeps `may_o_create`'s error for a name that is not there,
                    // so `O_CREAT` opens one that is, and `O_EXCL` is EEXIST.
                    // `O_EXCL`: what the server says now, not what was kept.
                    if flags.contains(OpenFlags::EXCLUSIVE) {
                        linux_object::fs::fuse::forget_name(&dir_inode, file_name);
                    }
                    break match dir_inode.find(file_name) {
                        Ok(file_inode) => {
                            if flags.contains(OpenFlags::EXCLUSIVE) {
                                return Err(LxError::EEXIST);
                            }
                            // `may_create_in_sticky`: another user's file or
                            // FIFO in a sticky directory others may write to
                            // (`fs.protected_regular`, `fs.protected_fifos`).
                            let found = file_inode.metadata()?;
                            if found.type_ != FileType::SymLink {
                                linux_object::fs::protected::may_open_in_sticky(
                                    &dir_metadata,
                                    &found,
                                    proc.credentials().fsuid,
                                )?;
                            }
                            // `O_CREAT` over a name that is already a symbolic
                            // link still opens what the link points AT:
                            // `open_last_lookups` resolves the final component
                            // like any other open, and only `O_EXCL` (the EEXIST
                            // above) or `O_NOFOLLOW` stop it. `find` hands back
                            // the link's own inode, so without this the write
                            // went into the link and not into the file.
                            let file_inode = if file_inode.metadata()?.type_ == FileType::SymLink {
                                if !follow {
                                    return Err(LxError::ELOOP);
                                }
                                match proc.lookup_inode_walked(dir_fd, path, true) {
                                    Ok((file_inode, at)) => {
                                        walked = at;
                                        file_inode
                                    }
                                    // `open_last_lookups` follows a link whose
                                    // target is not there and creates the
                                    // target: `ln -s new l; echo > l` makes
                                    // `new`. Only `O_EXCL` (above) and
                                    // `O_NOFOLLOW` keep it from doing so.
                                    Err(LxError::ENOENT) => {
                                        hops += 1;
                                        if hops > FOLLOW_MAX_LINKS {
                                            return Err(LxError::ELOOP);
                                        }
                                        let next = dangling_link_target(&file_inode, dir_path)?;
                                        through_link = Some(next);
                                        continue;
                                    }
                                    Err(e) => return Err(e),
                                }
                            } else {
                                walked.enter(String::from(file_name));
                                file_inode
                            };
                            let metadata = file_inode.metadata()?;
                            // `do_open`: what the name turned out to be is judged
                            // before what the caller may do with it.
                            open_resolved_type(flags, metadata.type_)?;
                            let (read, write) = open_needs(flags);
                            if write || flags.contains(OpenFlags::TRUNCATE) {
                                proc.check_access_of(&file_inode, &metadata, 0o2, true)?;
                            }
                            if read {
                                proc.check_access_of(&file_inode, &metadata, 0o4, true)?;
                            }
                            (file_inode, false, walked)
                        }
                        Err(FsError::EntryNotFound) => {
                            super::dir::missing_in_proc(&dir_inode)?;
                            // `lookup_open`: `security_path_mknod` of a
                            // regular file, before `may_o_create`.
                            super::dir::landlock_in_dir(
                                proc,
                                &walked,
                                &dir_inode,
                                linux_object::landlock::access_fs::MAKE_REG,
                            )?;
                            proc.check_access(&dir_metadata, 0o3, true)?;
                            // `build_open_flags`: `op->mode = mode & S_IALLUGO`.
                            // Without the mask, `open(..., O_CREAT, 0o100644)`
                            // left `S_IFREG` in the inode mode. `mknod` shares
                            // this mask; `mkdir` has a narrower one of its own
                            // (`mkdir_perm`), which also drops the set-id bits.
                            let create_mode =
                                proc.create_mode(&dir_metadata, super::dir::create_perm(mode));
                            // `lookup_open`: a directory with no `->create`
                            // (`/proc`, `/sys`) is `EACCES` to `O_CREAT`.
                            fuse_create = Some(linux_object::fs::fuse::creating(
                                &dir_inode,
                                flags.bits() as u32,
                                proc.umask() as u32,
                            ));
                            let inode = match dir_inode.create(
                                file_name,
                                FileType::File,
                                create_mode as u32,
                            ) {
                                Ok(inode) => inode,
                                // Another open made the name between the
                                // `find` and here (two threads opening one
                                // new path `O_CREAT`, generic/209): without
                                // `O_EXCL` that is the file to open, as
                                // `lookup_open` finds it under the
                                // directory's lock. Looked up again, a
                                // bounded number of times.
                                Err(FsError::EntryExist)
                                    if !flags.contains(OpenFlags::EXCLUSIVE)
                                        && hops < FOLLOW_MAX_LINKS =>
                                {
                                    hops += 1;
                                    continue;
                                }
                                Err(FsError::NotSupported) => return Err(LxError::EACCES),
                                Err(e) => return Err(e.into()),
                            };
                            linux_object::fs::dcache_invalidate_name(&dir_inode, file_name);
                            // A FUSE server makes the file as it was asked
                            // (`CREATE` carries the mode and the caller's
                            // ids): nothing to set after.
                            if !linux_object::fs::fuse::is_fuse_inode(&inode) {
                                super::dir::undo_create_on_err(
                                    &dir_inode,
                                    file_name,
                                    proc.initialize_created_metadata(
                                        &inode,
                                        Some(&dir_metadata),
                                        create_mode,
                                        false,
                                    ),
                                )?;
                            }
                            walked.enter(String::from(file_name));
                            (inode, true, walked)
                        }
                        Err(e) => return Err(LxError::from(e)),
                    };
                }
            } else {
                // `O_NOFOLLOW` refuses a symbolic link as the LAST component
                // and nothing else: a path through `/var/log` where that is
                // itself a link resolves as usual. Asking the resolution not
                // to follow anything would answer the wrong question, because
                // its budget covers every hop, so the last component is asked
                // about on its own -- and only when the flag is there, so the
                // ordinary open pays nothing for it.
                //
                // `O_PATH|O_NOFOLLOW` is the one combination that does NOT
                // refuse: it is the documented way to get a descriptor for
                // the LINK itself, which is how a caller `fstat`s or
                // `readlinkat`s a symbolic link it holds by descriptor
                // (`path_openat` routes it to `do_o_path` with the link as
                // the result). Every other `O_NOFOLLOW` open is `ELOOP`.
                let o_path_link = o_path_holds_the_link(flags, follow, path);
                if !follow && !o_path_link {
                    let (dir_path, file_name) = split_path(path);
                    let dir_inode = proc.lookup_parent_at(dir_fd, dir_path)?;
                    if matches!(
                        dir_inode.find(file_name).map(|i| i.metadata()),
                        Ok(Ok(m)) if m.type_ == FileType::SymLink
                    ) {
                        return Err(LxError::ELOOP);
                    }
                }
                // ... and only that combination stops short of the link.
                //
                // It cannot be done by asking the walk not to follow: that
                // budget covers EVERY hop, so a link met on the WAY would be
                // left in place too and the next component would come back
                // `ENOTDIR` (`lookup_with_budget` in `vendor/rcore-fs/src/
                // vfs.rs`, and the `lookup("l3/x") == NotDir` its own test
                // asserts). Linux clears `LOOKUP_FOLLOW` for the LAST
                // component alone, so the directory is resolved the ordinary
                // way and the last name is looked up inside it.
                let (inode, walked) = if o_path_link {
                    let (dir_path, file_name) = split_path(path);
                    let (dir_inode, mut walked) = proc.lookup_parent_walked(dir_fd, dir_path)?;
                    let inode = dir_inode.find(file_name)?;
                    walked.enter(String::from(file_name));
                    (inode, walked)
                } else {
                    proc.lookup_inode_walked(dir_fd, path, true)?
                };
                let metadata = inode.metadata()?;
                // `may_open`: the type's refusals (ELOOP, EISDIR) come before
                // `inode_permission`.
                open_resolved_type(flags, metadata.type_)?;
                let (read, write) = open_needs(flags);
                if read {
                    let verdict = proc.check_access_of(&inode, &metadata, 0o4, true);
                    linux_object::fs::fd_permission(verdict, &inode, self.zircon_process())?;
                }
                if write {
                    // `sb_permission` before the mode bits: a file on a
                    // read-only mount is `EROFS` to any writer. Asked only
                    // once the mode has refused.
                    proc.check_access_of(&inode, &metadata, 0o2, true)
                        .map_err(|e| {
                            let mount_refuses = e == LxError::EACCES
                                && matches!(
                                    metadata.type_,
                                    FileType::File | FileType::Dir | FileType::SymLink
                                )
                                && linux_object::fs::path_is_read_only(&walked.path());
                            if mount_refuses {
                                LxError::EROFS
                            } else {
                                e
                            }
                        })?;
                }
                (inode, false, walked)
            };
            let metadata = inode.metadata()?;
            open_resolved_type(flags, metadata.type_)?;
            // `proc_mem_open`: `maps`, `environ` and `auxv` of a process the
            // caller may not read are `EACCES` to open, though `stat` sees them.
            if !flags.is_path() {
                linux_object::fs::proc_open_check(&*inode)?;
            }
            // `may_open`: `case S_IFBLK: case S_IFCHR: if (!may_open_dev(path))
            // return -EACCES;`. Here, because every branch above funnels through
            // this line, so one check covers all of them.
            //
            // `/tmp`, `/run` and `/dev/shm` are mounted `nodev` and have said so
            // in `/proc/mounts` all along, while a device node `mknod`ed there
            // opened perfectly well. `/dev` itself is deliberately not `nodev` --
            // it is where the nodes live -- and `/dev/pts` is a plain directory
            // rather than a mount, so a pty slave answers to `/dev`.
            //
            // The type test comes first and short-circuits: an ordinary file
            // open pays one comparison, not a mount-table lock.
            //
            // What decides is the mount the walk ended on, so a device node
            // is judged by its own path and not by the link it was reached
            // through: a link in `/tmp` to `/dev/null` opens it.
            let opened = walked.path();
            if nodev_blocks(flags, metadata.type_) && linux_object::fs::path_is_nodev(&opened) {
                return Err(LxError::EACCES);
            }
            // `sb_permission` and `mnt_want_write`: a file, a directory or a
            // link on a read-only mount opens for reading only. The write
            // used to be refused later, so `touch` there got a descriptor
            // and then failed to set the times (xfstests generic/294).
            // Devices, fifos and sockets are not the mount's to refuse.
            if !flags.is_path()
                && !created
                && (open_needs(flags).1 || flags.contains(OpenFlags::TRUNCATE))
                && matches!(
                    metadata.type_,
                    FileType::File | FileType::Dir | FileType::SymLink
                )
                && linux_object::fs::path_is_read_only(&opened)
            {
                return Err(LxError::EROFS);
            }
            // `kernfs_fop_open` and `proc_sys_permission`: on `/sys` and
            // `/proc/sys` a file with no write bit cannot be opened for
            // writing at all, root included (`CAP_DAC_OVERRIDE` does not
            // reach them). Elsewhere in `/proc` root opens it and the write
            // says what it says.
            if (open_needs(flags).1 || flags.contains(OpenFlags::TRUNCATE))
                && metadata.mode & 0o222 == 0
                && kernfs_like(&opened)
            {
                return Err(LxError::EACCES);
            }
            // `inode_permission` and `may_open`: an immutable file opens for
            // reading only, an append-only one for writing only with
            // `O_APPEND` and never with `O_TRUNC` (chattr +i / +a).
            if !flags.is_path() && !created {
                if let Some(fl) = inode.fs_flags() {
                    let (_, writes) = open_needs(flags);
                    let trunc = flags.contains(OpenFlags::TRUNCATE);
                    if fl & 0x10 != 0 && (writes || trunc) {
                        return Err(LxError::EPERM);
                    }
                    if fl & 0x20 != 0 && ((writes && !flags.contains(OpenFlags::APPEND)) || trunc) {
                        return Err(LxError::EPERM);
                    }
                    // `fsverity_file_open`: a verity file opens for
                    // reading only (and `O_TRUNC` is a size change,
                    // `fsverity_prepare_setattr`).
                    if fl & linux_object::fs::FS_VERITY_FL != 0 {
                        if writes || trunc {
                            return Err(LxError::EPERM);
                        }
                        // `ensure_verity_info`: its signature, as checked
                        // when it was loaded.
                        if let Some(t) = linux_object::fs::verity_target(&inode) {
                            if let Some(file) = t.info()? {
                                file.signature?;
                            }
                        }
                    }
                }
            }
            // `fscrypt_file_open`: an encrypted file opens only with its key.
            if !flags.is_path() {
                linux_object::fs::fscrypt_file_open(&inode)?;
            }
            // `ovl_open`: an overlay's file opened to be changed is
            // copied up first.
            if !flags.is_path()
                && (open_needs(flags).1 || flags.contains(OpenFlags::TRUNCATE))
                && metadata.type_ == FileType::File
            {
                linux_object::fs::overlayfs::copy_up_for_write(&inode)?;
            }
            // `may_open`: "O_NOATIME can only be set by the owner or
            // superuser", after the permission checks.
            if flags.contains(OpenFlags::NOATIME) {
                proc.check_owner_or_capable(&metadata)?;
            }
            // `hook_file_open`, after the permission checks, and the
            // `TRUNCATE` of `O_TRUNC` it remembers (`hook_file_truncate`).
            let landlock_allowed = if flags.is_path() {
                None
            } else {
                let (read, write) = open_needs(flags);
                let mut request = 0;
                if read {
                    request |= if metadata.type_ == FileType::Dir {
                        linux_object::landlock::access_fs::READ_DIR
                    } else {
                        linux_object::landlock::access_fs::READ_FILE
                    };
                }
                if write && !(read && metadata.type_ == FileType::Dir) {
                    request |= linux_object::landlock::access_fs::WRITE_FILE;
                }
                let device = matches!(metadata.type_, FileType::CharDevice | FileType::BlockDevice);
                // The directory the file was found in, for a walk that has
                // to go by parents (its name no longer leads to it).
                let parent = (linux_object::landlock::current().is_some()
                    && metadata.type_ != FileType::Dir)
                    .then(|| {
                        proc.lookup_inode_at(dir_fd, linux_object::fs::split_path(path).0, true)
                            .ok()
                    })
                    .flatten();
                linux_object::landlock::fs::open_check(
                    &proc.root_inode(),
                    &opened,
                    &inode,
                    parent.as_ref(),
                    request,
                    device,
                )?
            };
            // `O_EXCL` of a block device is an exclusive open of the disk,
            // which a mount or swap of it holds: mkfs, e2fsck and resize2fs
            // learn so that it is in use, and do not write under it.
            if flags.contains(OpenFlags::EXCLUSIVE)
                && !created
                && metadata.type_ == FileType::BlockDevice
                && linux_object::fs::disk_held_exclusively(&inode)
            {
                return Err(LxError::EBUSY);
            }
            let truncated = truncates_on_open(flags, metadata.type_, created);
            if truncated {
                if let Some(g) = landlock_allowed.as_ref() {
                    let trunc = linux_object::landlock::access_fs::TRUNCATE;
                    if g.allowed & trunc == 0 {
                        if let Some(d) = &g.denied {
                            d.log(trunc, &opened, None);
                        }
                        return Err(LxError::EACCES);
                    }
                }
            }
            if truncated {
                proc.check_access(&metadata, 0o2, true)?;
                // `do_truncate` goes through `shmem_setattr`, which asks the
                // seals: a memfd reopened by its `/proc/self/fd` link must
                // not be emptied past `F_SEAL_SHRINK` (memfd_create01).
                if !linux_object::fs::memfd_resize_allowed(&inode, 0) {
                    return Err(LxError::EPERM);
                }
                linux_object::fs::swap::deny_change(&*inode)?;
                linux_object::fs::setid::remove_privs_of(proc, &inode, &metadata)?;
                linux_object::fs::resize_cached(&inode, 0)?;
            }
            // A FIFO opens an end of the pipe its node stands for, and so does
            // an end of one reopened through `/proc/<pid>/fd/N`, which is its
            // node again (`fifo_open`); an end of a `pipe2` pipe reopened that
            // way is that same end, below. It is named by its path.
            let fifo = match inode.downcast_ref::<Pipe>() {
                Some(pipe) => pipe.fifo_node(),
                None => (metadata.type_ == FileType::NamedPipe).then(|| inode.clone()),
            };
            if let Some(node) = fifo.filter(|_| !flags.is_path()) {
                let (end, partner) = Pipe::open_fifo(node, flags)?;
                let file = File::new(Arc::new(end), flags, opened);
                if let Some(g) = &landlock_allowed {
                    file.set_landlock_grant(g);
                }
                if let (Some(partner), Some(waits)) = (partner, waits.as_deref_mut()) {
                    *waits = Some((file, partner));
                    return Ok(0);
                }
                let fd = proc.add_file(file)?;
                return Ok(fd.into());
            }
            // `/dev/ptmx` is a cloning device: each open allocates a fresh PTY
            // master (and publishes its slave at `/dev/pts/N`). Prefer the
            // `fs/pty` registry (absolute opens already special-cased above); the
            // legacy `devfs::PtmxINode` path remains for any leftover node.
            // `/dev/dsp` opened without write access asks for a capture
            // stream, and there is none: Linux's OSS emulation answers
            // EINVAL when neither direction the open asked for exists.
            if inode
                .downcast_ref::<linux_object::fs::devfs::DspDev>()
                .is_some()
                && !flags.writable()
                && !flags.is_path()
            {
                return Err(LxError::EINVAL);
            }
            // `f_op->open` is not called for an `O_PATH` descriptor, so the
            // cloning and single-client devices are not claimed by one.
            // `/dev/tty` reached by any name is the caller's terminal
            // (`tty_open_current_tty`), never a terminal it takes.
            // A node that only names a device (`mknod` on a tmpfs) opens
            // that device (`chrdev_open`), or `ENXIO` when there is none.
            let inode = match inode.device_number().filter(|_| !flags.is_path()) {
                Some(rdev) => linux_object::fs::node_device::wrap(
                    inode.clone(),
                    linux_object::fs::device_of_number(rdev).ok_or(LxError::ENXIO)?,
                ),
                None => inode,
            };
            let dev_tty = !flags.is_path() && linux_object::fs::ctty::is_dev_tty(&*inode);
            let inode = if flags.is_path() {
                inode
            } else if metadata.type_ == FileType::Socket {
                // A socket's name opens nothing: `sock_no_open` answers
                // `ENXIO`, after the permission checks above. It used to
                // open the bare inode (gVisor `SocketOpenTest.Unix`).
                return Err(LxError::ENXIO);
            } else if dev_tty {
                self.dev_tty_inode()?
            } else if let Some(served) = inode.downcast_ref::<linux_object::fs::devfs::ServedNode>()
            {
                // A node a process serves: every open is the server's to
                // take, told how it is opened (`O_ACCMODE`).
                served.open_client(flags.bits() & 3)?
            } else {
                prepare_open_inode(inode, proc.fsuid(), proc.fsgid())?
            };
            // A pipe reopened through `/proc/<pid>/fd/N` (or `/dev/stdin`) is
            // the same pipe, under the same name; so is the object an
            // `O_PATH` open takes hold of through the link of a socket.
            let abs_path = if let Some(pipe) = inode.downcast_ref::<Pipe>() {
                pipe.link_name()
            } else if let Some(object) = inode.downcast_ref::<FdObject>() {
                object.0.link_name()
            } else {
                opened
            };
            // `/dev/kmsg`: every open reads the records from a position of
            // its own.
            if !flags.is_path() {
                if let Some(dev) = inode.downcast_ref::<linux_object::fs::kmsg::KmsgDev>() {
                    let kmsg = linux_object::fs::kmsg::KmsgFile::new(flags, dev.inode_id());
                    let fd = proc.add_file(kmsg)?;
                    return Ok(fd.into());
                }
            }
            // `/dev/net/tun`: every open is a file of its own, attached to
            // no interface until `TUNSETIFF`.
            if !flags.is_path()
                && inode
                    .downcast_ref::<linux_object::net::tun::TunDev>()
                    .is_some()
            {
                let tun = linux_object::net::tun::TunFile::new(flags);
                let fd = proc.add_file(tun)?;
                return Ok(fd.into());
            }
            // `/dev/fuse`: every open is a file of its own, attached to no
            // connection until a mount or `FUSE_DEV_IOC_CLONE`.
            if !flags.is_path() {
                if let Some(dev) = inode.downcast_ref::<linux_object::fs::fuse::dev::FuseDev>() {
                    let f = linux_object::fs::fuse::dev::FuseDevFile::new(flags, dev);
                    let fd = proc.add_file(f)?;
                    return Ok(fd.into());
                }
            }
            // A FUSE file is opened on its server (`OPEN`), or was by the
            // `CREATE` that made it.
            let inode = if flags.is_path() {
                inode
            } else {
                linux_object::fs::fuse::opened(inode, flags.bits() as u32)?
            };
            drop(fuse_create);
            let file = File::new(inode, flags, abs_path.clone());
            if let Some(g) = &landlock_allowed {
                file.set_landlock_grant(g);
            }
            // A served file being removed while this opened it: the open
            // waited for the removal (`served::holds`), and comes after it.
            if linux_object::fs::served::removed(&*file.inode()) {
                return Err(LxError::ENOENT);
            }
            let fd = proc.add_file(file.clone())?;
            if !flags.is_path() {
                let defer = waits.is_some() && super::inotify_hooks::defers_open();
                super::inotify_hooks::opened(&file, &metadata, created, truncated, defer);
            }
            // A session leader with no terminal takes the first one it opens
            // (`tty_open_proc_set_tty`); `O_NOCTTY` and `O_PATH` take none.
            // Once the descriptor is in: an open that fails (`EMFILE`) must
            // not have taken a terminal.
            if !flags.is_path() && !dev_tty {
                linux_object::fs::ctty::on_open(self.zircon_process(), &*file, flags, &abs_path);
            }
            Ok(fd.into())
        })();

        // Boot-time file-access recorder. Gated on a single relaxed atomic that
        // is false unless `BOOTTRACE=<comm>` was on the kernel command line, so
        // this is free on every open when tracing is off. When on, it records
        // this open (path + result + timestamp) for the one process whose
        // `comm` matches — the raw material for /proc/bootprofile and the
        // desktop preload list. `comm` is computed lazily inside record_open.
        // A FIFO handed to `waits` is recorded as 0 before its wait: the
        // trace is of which paths a boot opens, not of descriptors.
        if linux_object::boot_trace::enabled() {
            let pid = self.zircon_process().id();
            let code = match &ret {
                Ok(v) => (*v).min(i32::MAX as usize) as i32,
                Err(e) => -(*e as i32),
            };
            linux_object::boot_trace::record_open(
                pid,
                || {
                    let p = self.linux_process().execute_path();
                    String::from(p.rsplit('/').next().unwrap_or(p.as_str()))
                },
                path,
                code,
            );
        }
        ret
    }

    /// Closes a file descriptor, so that it no longer refers to any file and may be reused.
    pub fn sys_close(&self, fd: FileDesc) -> SysResult {
        info!("close: fd={:?}", fd);
        let proc = self.linux_process();
        // DRM diagnostics: removal of a DRM/dmabuf fd, with the pid, so a
        // stale-fd DRM ioctl can be traced to whoever closed it. debug level:
        // closing card0 is normal application behavior (X and every DRM client
        // probe-and-close at startup); available under LOG=debug when hunting.
        let mut flushed = Ok(());
        if let Ok(f) = proc.get_file_like(fd) {
            // `filp_close`: a FUSE file's server hears of every close
            // (`FLUSH`), and its error is the close's.
            if linux_object::fs::fuse::any_mounted() {
                if let Some(file) = f.downcast_ref::<File>() {
                    flushed = linux_object::fs::fuse::flush(&file.inode());
                }
            }
            if linux_object::fs::record_lock::posix_ever_taken() {
                for owner in proc.fd_table_sharers(self.zircon_process().id()) {
                    linux_object::fs::record_lock::release_on_close(&*f, owner);
                }
            }
            self.mq_flush(&f);
            if let Some(desc) = linux_object::fs::drm_fd_desc(&f) {
                debug!(
                    "[drm] pid={} close(fd={:?}) of {}",
                    self.zircon_process().id(),
                    fd,
                    desc
                );
            }
        }

        proc.close_file(fd)?;
        flushed?;
        Ok(0)
    }

    /// `close_range(2)`: act on every open descriptor in `[first, last]`.
    /// What the flag word decides, and why it must not be dropped, is
    /// [`close_range_action`].
    pub fn sys_close_range(&self, first: usize, last: usize, flags: usize) -> SysResult {
        let proc = self.linux_process();
        // Diagnostic at klog level: a mass close of a live fd table is
        // invisible at the default log level otherwise.
        kernel_hal::klog_info!(
            "[close-range] proc={:?} first={} last={} flags={:#x}",
            proc.execute_path(),
            first,
            last,
            flags
        );
        let (action, first, last) = close_range_action(first, last, flags)?;
        match action {
            CloseRangeAction::MarkCloexec => proc.set_range_cloexec(first, last),
            // The record locks go with the files actually removed, not with
            // a clone of the whole table filtered by range.
            CloseRangeAction::Close => {
                let pid = self.zircon_process().id();
                proc.close_range_with(first, last, |f| {
                    linux_object::fs::record_lock::release_on_close(&**f, pid)
                })
            }
        }
        Ok(0)
    }

    /// `dup3(2)`: like dup2, but equal descriptors are an error and
    /// `O_CLOEXEC` can be applied atomically to the new descriptor — the whole
    /// reason the syscall exists, and what the old alias-to-dup2 dropped.
    pub fn sys_dup3(&self, fd1: FileDesc, fd2: usize, flags: usize) -> SysResult {
        info!("dup3: from {:?} to {} flags {:#o}", fd1, fd2, flags);
        let fd2 = dup_register(fd2);
        if !dup3_args_ok(usize::from(fd1), fd2 as usize, flags) {
            return Err(LxError::EINVAL);
        }
        let proc = self.linux_process();
        let fd2 = dup_target(fd2, proc.file_limit().cur)?;
        let file_like = proc.get_file_like(fd1)?;
        // Install with CLOEXEC in the same table lock as the replace: a
        // separate `dup2` then `set_fd_cloexec` left a window where `execve`
        // on another thread kept the new fd despite `O_CLOEXEC`.
        let old = proc.replace_file(fd2, file_like, flags & ANON_CLOEXEC != 0)?;
        if let Some(old) = old {
            linux_object::fs::record_lock::release_on_close(&*old, self.zircon_process().id());
        }
        Ok(fd2.into())
    }

    /// create a copy of the file descriptor oldfd.
    ///
    /// `fd2` arrives as the raw register: Linux (`ksys_dup3`) answers `EBADF`
    /// to a target at or past `RLIMIT_NOFILE` before it looks at anything
    /// else, on the `unsigned int` the target is: `-1` is 0xffffffff and
    /// EBADF, never a table entry at -1, and `1 << 32 | 1` is fd 1, as the
    /// `__se_sys` wrapper makes it in Linux.
    pub fn sys_dup2(&self, fd1: FileDesc, fd2: usize) -> SysResult {
        info!("dup2: from {:?} to {}", fd1, fd2);
        let proc = self.linux_process();
        let fd2 = dup_target(dup_register(fd2), proc.file_limit().cur)?;
        if fd1 == fd2 {
            let _ = proc.get_file_like(fd1)?;
            return Ok(fd2.into());
        }
        // `dup2(2)` installs the SAME open file description under `fd2`, not a
        // copy of it: `fs/file.c`'s `do_dup2` does `get_file(file)` and stores
        // that pointer. So the two descriptors share the file offset and the
        // status flags -- which is what makes `prog >log 2>&1` write one log
        // instead of two streams overwriting each other from offset 0 -- and
        // the only thing the new descriptor gets of its own is `FD_CLOEXEC`,
        // which `dup2` clears (POSIX; `dup3(2)` sets it back when asked).
        let file_like = proc.get_file_like(fd1)?;
        // Atomic replace (Linux dup2 semantics). The previous close-then-insert
        // pair took the fd-table lock twice, leaving a window where fd2 was
        // absent — a concurrent syscall on fd2 in that window got a spurious
        // EBADF.
        let old = proc.replace_file(fd2, file_like, false)?;
        if let Some(old) = old {
            linux_object::fs::record_lock::release_on_close(&*old, self.zircon_process().id());
            if let Some(desc) = linux_object::fs::drm_fd_desc(&old) {
                error!(
                    "[drm] pid={} dup2 clobbered fd={:?} ({})",
                    self.zircon_process().id(),
                    fd2,
                    desc
                );
            }
        }
        Ok(fd2.into())
    }

    /// `fcntl(F_DUPFD)`: the copy goes to the lowest free descriptor at or
    /// above `start`, which is also checked against `RLIMIT_NOFILE` the way
    /// `f_dupfd` does. Before the check, a start of `-1` (every "no minimum"
    /// mistake spells it that way) reached the allocator as `usize::MAX`: the
    /// first call installed the copy at descriptor -1 and the second walked
    /// the open range off the end of `usize`, which is a kernel panic from a
    /// process with no privileges.
    pub fn sys_dupfd(&self, fd1: FileDesc, start: usize) -> SysResult {
        self.sys_dupfd_cloexec(fd1, start, false)
    }

    /// `fcntl(F_DUPFD)` / `F_DUPFD_CLOEXEC`: pick and install under one lock.
    pub fn sys_dupfd_cloexec(&self, fd1: FileDesc, start: usize, cloexec: bool) -> SysResult {
        let proc = self.linux_process();
        let nofile = proc.file_limit().cur;
        let start = dupfd_start(start, nofile)?;
        // Pick and install under one lock: `get_free_fd_from` then `dup2`
        // let two concurrent F_DUPFD callers claim the same number, and a
        // separate CLOEXEC set after install raced with `execve`.
        let file_like = proc.get_file_like(fd1)?;
        let new_fd = proc.add_file_from_cloexec(file_like, cloexec, start)?;
        let new_fd = dupfd_picked(new_fd.into(), nofile)?;
        Ok(new_fd.into())
    }

    /// create a copy of the file descriptor fd, and uses the lowest-numbered unused descriptor for the new descriptor.
    pub fn sys_dup(&self, fd1: FileDesc) -> SysResult {
        info!("dup: from {:?}", fd1);
        let proc = self.linux_process();
        // Same open file description, lowest free descriptor, `FD_CLOEXEC`
        // clear (see `sys_dup2`).
        let file_like = proc.get_file_like(fd1)?;
        let fd2 = proc.add_file_cloexec(file_like, false)?;
        Ok(fd2.into())
    }

    /// Creates a pipe, a unidirectional data channel that can be used for interprocess communication.
    pub fn sys_pipe(&self, fds: UserOutPtr<[i32; 2]>) -> SysResult {
        self.sys_pipe2(fds, 0)
    }

    /// Creates a pipe, a unidirectional data channel that can be used for interprocess communication.
    pub fn sys_pipe2(&self, mut fds: UserOutPtr<[i32; 2]>, flags: usize) -> SysResult {
        info!("pipe2: fds={:?}, flags: {:#x}", fds, flags);

        // Every bit outside these three is EINVAL (`do_pipe2`). `O_DIRECT`
        // is packet mode (Linux 3.4+): each write a message, each read at
        // most one. The 64-bit Steam client opens its controller pipe with
        // it, and stopped on an assert when this answered EINVAL.
        let base_flags = anon_fd_flags(
            flags,
            ANON_CLOEXEC | ANON_NONBLOCK | OpenFlags::DIRECT.bits(),
        )?;
        let proc = self.linux_process();
        let (read, write) = Pipe::create_pair_for(proc.fsuid(), proc.fsgid());
        read.set_packet(base_flags.contains(OpenFlags::DIRECT));
        // `alloc_pipe_info`: past `fs.pipe-max-size`, a user without
        // `CAP_SYS_RESOURCE` gets a pipe of that size instead (LTP fcntl35).
        let max = linux_object::sysctl::pipe_max_size();
        if max < linux_object::fs::PIPE_DEFAULT_CAPACITY
            && !proc.capable(linux_object::process::CAP_SYS_RESOURCE)
        {
            let _ = read.set_capacity(max);
        }
        // What `/proc/<pid>/fd/N` says of both ends, `pipe:[ino]`. It said
        // `pipe_r:[]` and `pipe_w:[]`, with no number to tell one pipe from
        // another or to match against `fstat`.
        let name = read.link_name();
        let read_fd = proc.add_file(File::new(
            Arc::new(read),
            base_flags | OpenFlags::RDONLY,
            name.clone(),
        ))?;

        // The descriptors only belong to the caller once it has their numbers:
        // until then a failure has to take them back, or they sit in the fd
        // table with nothing left that can close them. See `hand_out_pair`.
        hand_out_pair(
            read_fd,
            || {
                proc.add_file(File::new(
                    Arc::new(write),
                    base_flags | OpenFlags::WRONLY,
                    name.clone(),
                ))
            },
            |read_fd, write_fd| {
                fds.write([read_fd.into(), write_fd.into()])?;
                info!("pipe2: created rfd={:?} wfd={:?}", read_fd, write_fd);
                Ok(())
            },
            |fd| {
                let _ = proc.close_file(fd);
            },
        )?;

        Ok(0)
    }

    /// apply or remove an advisory lock on an open file
    /// (see [linux man flock(2)](https://man7.org/linux/man-pages/man2/flock.2.html)).
    ///
    /// The lock is held by the open file description, which here is the
    /// `Arc<File>` behind the fd: `dup`ed and inherited descriptors share it,
    /// and the drop of the last of them releases it (`fs::flock`). A
    /// conflicting lock makes the call wait, unless `LOCK_NB` asks for
    /// `EWOULDBLOCK` instead; a signal ends the wait with `EINTR`.
    ///
    /// It used to validate the request and answer 0 without taking anything,
    /// so two `LOCK_EX` on the same file both succeeded: `flock(1)`, dpkg's
    /// and apt's frontend locks and every `LOCK_EX | LOCK_NB` "is another
    /// instance running?" probe found the file free every time.
    pub async fn sys_flock(&self, fd: FileDesc, operation: usize) -> SysResult {
        use linux_object::fs::flock;
        let (cmd, nonblock) = flock_translate(operation)?;
        info!(
            "flock: fd: {:?}, cmd: {:?}, nonblock: {}",
            fd, cmd, nonblock
        );
        let file = self.linux_process().get_open_file(fd)?;
        let meta = file.metadata()?;
        let key = (meta.dev, meta.inode);
        let owner = Arc::as_ptr(&file) as usize;
        let exclusive = match cmd {
            FlockCmd::Unlock => {
                flock::unlock(key, owner);
                return Ok(0);
            }
            FlockCmd::Shared => false,
            FlockCmd::Exclusive => true,
        };
        loop {
            match flock::try_lock_by(key, owner, exclusive, self.zircon_process().id()) {
                Ok(()) => return Ok(0),
                Err(since) => {
                    if nonblock {
                        return Err(LxError::EAGAIN);
                    }
                    flock::wait_for_change(since).await?;
                }
            }
        }
    }

    /// `memfd_create(2)`: create an anonymous in-RAM file referred to by the
    /// returned fd. Supports `ftruncate`, `mmap` and `read`/`write`; seals
    /// (`fcntl` `F_ADD_SEALS`) are accepted as no-ops. Wayland/wlroots/Mesa use
    /// it to share xkb keymaps and shm pools.
    pub fn sys_memfd_create(&self, name: UserInPtr<u8>, flags: usize) -> SysResult {
        // A name that cannot be read is EFAULT, as it is for every other
        // syscall that takes a string. Substituting a default for it -- which
        // is what `unwrap_or("memfd")` did -- handed back a working fd for a
        // pointer the caller got wrong, and the name is the one thing a memfd
        // carries for the rest of its life.
        let name = name.as_c_str()?;
        info!("memfd_create: name={:?}, flags={:#x}", name, flags);
        let file = linux_object::fs::new_memfd(&name, flags)?;
        let fd = self.linux_process().add_file(file)?;
        Ok(fd.into())
    }

    /// creates an eventfd object that can be used as an event notification mechanism by user-space applications,
    /// and by the kernel to notify user-space applications of events.
    pub fn sys_eventfd2(&self, initval: u32, flags: usize) -> SysResult {
        info!("eventfd2: initval={}, flags={:#x}", initval, flags);
        // `EFD_FLAGS_SET`, with `EFD_SEMAPHORE` taken from module scope so
        // that the number is the same one a test can read.
        let flags = anon_fd_flags(flags, EFD_SEMAPHORE | ANON_CLOEXEC | ANON_NONBLOCK)?;
        let proc = self.linux_process();
        let eventfd = EventFd::new(initval, flags);
        let fd = proc.add_file(eventfd)?;
        Ok(fd.into())
    }

    /// `inotify_init1(2)`: create an inotify instance. `flags` may carry
    /// `IN_NONBLOCK` (0o4000) / `IN_CLOEXEC` (0o2000000), sharing the
    /// `O_NONBLOCK` / `O_CLOEXEC` bit values. `inotify_init(2)` is this with
    /// flags = 0. labwc and GTK apps call this to watch their config dirs.
    pub fn sys_inotify_init1(&self, flags: usize) -> SysResult {
        info!("inotify_init1: flags={:#x}", flags);
        let flags = anon_fd_flags(flags, ANON_CLOEXEC | ANON_NONBLOCK)?;
        // One of the caller's `fs.inotify.max_user_instances`, by its
        // effective user (`inotify_new_group`): `EMFILE` past it.
        let euid = self.linux_process().euid();
        let inotify = linux_object::fs::Inotify::new_for(flags, euid)?;
        let fd = self.linux_process().add_file(inotify)?;
        Ok(fd.into())
    }

    /// `inotify_add_watch(2)`: add `pathname` to the watch list of the inotify
    /// instance `fd`, returning a watch descriptor.
    pub fn sys_inotify_add_watch(
        &self,
        fd: usize,
        pathname: UserInPtr<u8>,
        mask: u32,
    ) -> SysResult {
        info!("inotify_add_watch: fd={}, mask={:#x}", fd, mask);
        // `inotify_add_watch`, in its order: the mask, the fd, the
        // `IN_MASK_ADD|IN_MASK_CREATE` contradiction, whether the fd is an
        // inotify, then the path (`inotify_find_inode`: `user_path_at` with
        // `LOOKUP_FOLLOW` unless `IN_DONT_FOLLOW` and `LOOKUP_DIRECTORY` for
        // `IN_ONLYDIR`, then `inode_permission(MAY_READ)`). The path was
        // never looked up: `inotifywait /nonexistent` reported success and
        // waited forever. And it was read FIRST, so a bad pointer answered
        // EFAULT where Linux says EINVAL for the mask or EBADF for the fd.
        let lookup = linux_object::fs::inotify_watch_lookup(mask)?;
        let proc = self.linux_process();
        let file = proc.get_file_like(fd.into())?;
        linux_object::fs::inotify_mask_contradiction(mask)?;
        let inotify = file
            .downcast_arc::<linux_object::fs::Inotify>()
            .map_err(|_| LxError::EINVAL)?;
        let path = &*pathname.as_c_path()?;
        let inode = proc.lookup_inode_at(FileDesc::CWD, path, lookup.follow)?;
        let metadata = inode.metadata()?;
        if lookup.only_dir && metadata.type_ != FileType::Dir {
            return Err(LxError::ENOTDIR);
        }
        proc.check_access(&metadata, 0o4, true)?; // MAY_READ
        let key = linux_object::fs::inotify::registry::key_of(&*inode).ok_or(LxError::ENOENT)?;
        inotify.add_watch(key, mask)
    }

    /// `inotify_rm_watch(2)`: remove watch descriptor `wd` from inotify `fd`.
    pub fn sys_inotify_rm_watch(&self, fd: usize, wd: i32) -> SysResult {
        info!("inotify_rm_watch: fd={}, wd={}", fd, wd);
        let file = self.linux_process().get_file_like(fd.into())?;
        let inotify = file
            .downcast_arc::<linux_object::fs::Inotify>()
            .map_err(|_| LxError::EINVAL)?;
        inotify.rm_watch(wd)
    }

    /// `perf_event_open(2)`: open a performance-monitoring file descriptor.
    ///
    /// Implements software CPU-clock sampling (no hardware PMU). The returned fd
    /// supports `mmap` (ring buffer), `ioctl(ENABLE/DISABLE/...)`, `poll` and
    /// `read`; the timer tick feeds `PERF_RECORD_SAMPLE` records into the ring.
    pub fn sys_perf_event_open(
        &self,
        attr_ptr: usize,
        pid: i32,
        cpu: i32,
        group_fd: i32,
        flags: usize,
    ) -> SysResult {
        info!(
            "perf_event_open: attr={:#x} pid={} cpu={} group_fd={} flags={:#x}",
            attr_ptr, pid, cpu, group_fd, flags
        );
        // The flag word first, as `SYSCALL_DEFINE5(perf_event_open)` reads
        // it before the attr. It used to go through
        // `OpenFlags::from_bits_truncate`, which reads `PERF_FLAG_*` bits as
        // `O_*` bits: `PERF_FLAG_FD_CLOEXEC` (8) is no open flag, so the fd
        // `perf record` opens with it survived the `execve` of the profiled
        // program; `PERF_FLAG_FD_NO_GROUP` (1) read as `O_WRONLY`; and a
        // flag this kernel had never heard of was accepted. Only that is
        // asked before the attr: the `PERF_FLAG_PID_CGROUP` rules, the
        // descriptors and the cpu all come after `perf_copy_attr`, so the
        // rest of the plan waits for it.
        if flags & !PERF_FLAG_ALL != 0 {
            return Err(LxError::EINVAL);
        }
        if attr_ptr == 0 {
            return Err(LxError::EFAULT);
        }
        // `attr.size` is the u32 at byte offset 4. It used to be clamped to
        // a window, which answers a request this kernel cannot honour by
        // quietly reading a different struct than the one the caller built.
        let attr_size = perf_attr_size(UserInPtr::<u32>::from(attr_ptr + 4).read()?)?;
        let attr_bytes = UserInPtr::<u8>::from(attr_ptr).read_array(attr_size)?;
        if !crate::extensible_tail_is_empty(attr_bytes.get(PERF_ATTR_SIZE_VER1..).unwrap_or(&[])) {
            return Err(LxError::E2BIG);
        }
        let plan = perf_open_plan(flags, pid, cpu, group_fd, kernel_hal::online_cpu_count())?;
        // `perf_fget_light`: a `group_fd` other than -1 has to be an open
        // perf event, or the call is EBADF. It was not looked at, so a
        // bogus one opened an event anyway. Groups themselves are not
        // modelled (every event samples on its own), so the leader is only
        // checked, not joined.
        if let Some(group_fd) = plan.group_fd {
            self.linux_process()
                .get_file_like(group_fd.into())?
                .downcast_arc::<PerfEvent>()
                .map_err(|_| LxError::EBADF)?;
        }
        // A `pid` of 0 means "the calling process", not "the process whose id
        // is zero" — which is how `perf record ./prog` and every program that
        // profiles itself opens the event. Passing the literal 0 through made
        // the sampler compare it against the real pid of whoever was running,
        // so it matched nothing and the profile came out empty.
        let pid = if pid == 0 {
            self.zircon_process().id() as i32
        } else {
            pid
        };
        // Any other pid than -1 is `find_lively_task_by_vpid`, right after
        // the leader (kernel/events/core.c): a pid that names no live task,
        // process or thread, is `ESRCH` ("attempting to attach to a process
        // that does not exist", perf_event_open(2)). It was not looked up,
        // so `perf stat -p <gone>` got a working fd and an empty profile.
        // A zombie is no lively task either: it has `PF_EXITING`.
        if pid != -1 && !perf_target_is_alive(pid) {
            return Err(LxError::ESRCH);
        }
        self.may_perf_target(pid)?;
        self.may_perf_scope(pid, &attr_bytes)?;
        let uprobe = self.uprobe_target(&attr_bytes)?;
        let event = PerfEvent::new(&attr_bytes, pid, cpu, plan.open_flags | OpenFlags::RDWR);
        if let Some((file, offset, ret)) = uprobe {
            event.attach_uprobe(&perf_uprobe_targets(pid), file, offset, ret)?;
        }
        let fd = self.linux_process().add_file(event)?;
        Ok(fd.into())
    }

    /// What a `uprobe` PMU event (`perf_uprobe_init`) is on: the file
    /// `config1` names, the offset in it in `config2`, and whether
    /// `config` asks for the return (`format/retprobe`, bit 0). `None` for
    /// any other PMU.
    fn uprobe_target(&self, attr: &[u8]) -> LxResult<Option<(UprobeFile, u64, bool)>> {
        let word = |at: usize| {
            let mut w = [0u8; 8];
            if let Some(b) = attr.get(at..at + 8) {
                w.copy_from_slice(b);
            }
            u64::from_ne_bytes(w)
        };
        let pmu = word(0) as u32;
        if !cfg!(target_arch = "x86_64") || pmu != linux_object::uprobe::PMU_TYPE {
            return Ok(None);
        }
        // `perf_uprobe_event_init`: `if (!perfmon_capable()) return
        // -EACCES;`. A probe goes into the text of every process that maps
        // the file, root's included, whatever `perf_event_paranoid` says.
        let lp = self.linux_process();
        if !lp.capable(CAP_PERFMON) && !lp.capable(linux_object::process::CAP_SYS_ADMIN) {
            return Err(LxError::EACCES);
        }
        let (config, path, offset) = (word(8), word(56), word(64));
        let path = UserInPtr::<u8>::from(path as usize).as_c_str()?;
        let meta = self.linux_process().lookup_inode(&path)?.metadata()?;
        // `uprobe_register`: a regular file, and an offset inside it.
        if meta.type_ != rcore_fs::vfs::FileType::File || offset > meta.size as u64 {
            return Err(LxError::EINVAL);
        }
        let ret = config & (1 << linux_object::uprobe::RETPROBE_BIT) != 0;
        Ok(Some(((meta.dev as u64, meta.inode as u64), offset, ret)))
    }
}

/// `CAP_PERFMON`.
const CAP_PERFMON: u32 = 38;

impl Syscall<'_> {
    /// `perf_check_permission` -> `ptrace_may_access(task,
    /// PTRACE_MODE_READ_REALCREDS)`: an event on another process samples
    /// where it runs (`EACCES` when the caller may not read it), at every
    /// `perf_event_paranoid`. `pid` is a live process or thread, or -1.
    fn may_perf_target(&self, pid: i32) -> LxResult<()> {
        let Ok(id) = u64::try_from(pid) else {
            return Ok(());
        };
        let Some(proc) = linux_object::process::find_task(id)
            .or_else(|| linux_object::process::find_thread(id).map(|(p, _)| p))
        else {
            return Err(LxError::ESRCH);
        };
        if proc.id() == self.zircon_process().id() {
            return Ok(());
        }
        let target = proc.try_linux().ok_or(LxError::ESRCH)?;
        if !linux_object::process::LinuxProcess::may_attach_to(
            &self.linux_process().credentials(),
            &target.credentials(),
            false,
            target.dumpable(),
        ) || !linux_object::landlock::may_ptrace_process(&proc)
        {
            return Err(LxError::EACCES);
        }
        Ok(())
    }
}

impl Syscall<'_> {
    /// `perf_event_paranoid` (2 by default, as on Linux), for a caller
    /// without `CAP_PERFMON` (or `CAP_SYS_ADMIN`): above 1 an event must
    /// leave the kernel out (`perf_allow_kernel`: `exclude_kernel`, bit 5
    /// of the flag word at byte 40), above 0 it must watch one process and
    /// not the whole machine (`perf_allow_cpu`, pid -1). `EACCES` either
    /// way.
    fn may_perf_scope(&self, pid: i32, attr: &[u8]) -> LxResult<()> {
        let paranoid = linux_object::sysctl::perf_event_paranoid();
        if paranoid <= -1 {
            return Ok(());
        }
        let lp = self.linux_process();
        let perfmon =
            || lp.capable(CAP_PERFMON) || lp.capable(linux_object::process::CAP_SYS_ADMIN);
        let exclude_kernel = attr.get(40).is_some_and(|b| b & (1 << 5) != 0);
        if (paranoid > 1 && !exclude_kernel || paranoid > 0 && pid == -1) && !perfmon() {
            return Err(LxError::EACCES);
        }
        Ok(())
    }
}

/// The processes a `uprobe` event for `pid` puts its probe into: that
/// one (`pid` may be any of its threads), or every one for -1.
fn perf_uprobe_targets(pid: i32) -> alloc::vec::Vec<Arc<Process>> {
    match u64::try_from(pid) {
        Ok(id) => linux_object::process::find_task(id)
            .or_else(|| linux_object::process::find_thread(id).map(|(p, _)| p))
            .into_iter()
            .collect(),
        Err(_) => linux_object::process::all_live_processes(),
    }
}

/// Whether `pid` names a live process or thread, which is what
/// `find_lively_task_by_vpid` asks of a `perf_event_open` target. A
/// negative one other than -1 names nobody.
fn perf_target_is_alive(pid: i32) -> bool {
    use zircon_object::task::Status;
    let Ok(id) = u64::try_from(pid) else {
        return false;
    };
    linux_object::process::find_task(id)
        .is_some_and(|proc| !matches!(proc.status(), Status::Exited(_)))
        || linux_object::process::find_thread(id).is_some()
}

/// `PERF_FLAG_FD_NO_GROUP`: `group_fd` is checked but the event is its own
/// leader.
const PERF_FLAG_FD_NO_GROUP: usize = 1;
/// `PERF_FLAG_FD_OUTPUT` (2): the event writes into the leader's ring
/// buffer. Accepted and not modelled: every event here has its own ring.
/// `PERF_FLAG_PID_CGROUP`: `pid` is the fd of a cgroup directory.
const PERF_FLAG_PID_CGROUP: usize = 4;
/// `PERF_FLAG_FD_CLOEXEC`: the new fd is close-on-exec.
const PERF_FLAG_FD_CLOEXEC: usize = 8;
const PERF_FLAG_ALL: usize =
    PERF_FLAG_FD_NO_GROUP | 2 | PERF_FLAG_PID_CGROUP | PERF_FLAG_FD_CLOEXEC;

/// What `perf_event_open(2)` decided from its flag word, `pid` and `cpu`
/// before it read anything from user memory.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PerfOpenPlan {
    /// The open flags of the new fd: `O_CLOEXEC` when `PERF_FLAG_FD_CLOEXEC`
    /// asked for it, nothing otherwise. The perf flags are not open flags.
    pub open_flags: OpenFlags,
    /// The group leader to check: `group_fd` when it is not -1.
    pub group_fd: Option<i32>,
}

/// The checks `perf_event_open` makes on its arguments alone, in Linux's
/// order: a flag outside `PERF_FLAG_ALL` is `EINVAL`; with
/// `PERF_FLAG_PID_CGROUP` neither `pid` nor `cpu` may be -1 (`EINVAL`),
/// and then `pid` is a cgroup directory's fd, which this kernel has none
/// of, so the `fdget` in `perf_cgroup_connect` finds no cgroup: `EBADF`.
/// An event with no task (`pid == -1`) needs a CPU, and a CPU has to exist:
/// `find_get_context` answers `EINVAL` for `cpu < 0 || cpu >= nr_cpu_ids`,
/// and a task event with a `cpu` other than -1 goes through the same test.
pub(crate) fn perf_open_plan(
    flags: usize,
    pid: i32,
    cpu: i32,
    group_fd: i32,
    ncpus: usize,
) -> Result<PerfOpenPlan, LxError> {
    if flags & !PERF_FLAG_ALL != 0 {
        return Err(LxError::EINVAL);
    }
    if flags & PERF_FLAG_PID_CGROUP != 0 {
        if pid == -1 || cpu == -1 {
            return Err(LxError::EINVAL);
        }
        return Err(LxError::EBADF);
    }
    if pid == -1 && cpu == -1 {
        return Err(LxError::EINVAL);
    }
    if cpu != -1 && (cpu < 0 || cpu as usize >= ncpus) {
        return Err(LxError::EINVAL);
    }
    let open_flags = if flags & PERF_FLAG_FD_CLOEXEC != 0 {
        OpenFlags::CLOEXEC
    } else {
        OpenFlags::empty()
    };
    // `perf_fget_light` runs on any `group_fd` other than -1 before either
    // `PERF_FLAG_FD_NO_GROUP` or `PERF_FLAG_FD_OUTPUT` is looked at, so the
    // fd is checked whatever the flags say; `FD_NO_GROUP` only means the
    // event is not joined to it, which is all this kernel does anyway.
    let group_fd = (group_fd != -1).then_some(group_fd);
    Ok(PerfOpenPlan {
        open_flags,
        group_fd,
    })
}

use kernel_hal::PAGE_SIZE;

/// Size of `struct perf_event_attr` version 0 (Linux `PERF_ATTR_SIZE_VER0`).
pub(crate) const PERF_ATTR_SIZE_VER0: usize = 64;
/// Version 1 (`PERF_ATTR_SIZE_VER1`), which adds `config2`, the offset of a
/// `uprobe`: the whole of what this kernel reads of the struct.
pub(crate) const PERF_ATTR_SIZE_VER1: usize = 72;

/// How many bytes of `struct perf_event_attr` `perf_event_open` will read, or
/// the errno Linux answers for that `size`.
///
/// `perf_copy_attr` and `sched_copy_attr` give the same two answers -- a zero
/// `size` means version 0, and anything else out of range is `E2BIG` -- which
/// is not what `clone3` does (`EINVAL` below the minimum) and not what
/// `sched_getattr` does (`EINVAL` at both ends). Four syscalls, four answers,
/// all of them deliberate; the one this code used to give was a fifth, and it
/// was to clamp, which is not an answer at all.
pub(crate) fn perf_attr_size(size: u32) -> Result<usize, LxError> {
    let size = if size == 0 {
        PERF_ATTR_SIZE_VER0
    } else {
        size as usize
    };
    if !(PERF_ATTR_SIZE_VER0..=PAGE_SIZE).contains(&size) {
        return Err(LxError::E2BIG);
    }
    Ok(size)
}

/// `fcntl(F_DUPFD, start)`: `f_dupfd` answers `EINVAL` to a start at or past
/// the soft `RLIMIT_NOFILE`, before looking for a free descriptor.
fn dupfd_start(start: usize, nofile: u64) -> Result<usize, LxError> {
    if start as u64 >= nofile || start > i32::MAX as usize {
        return Err(LxError::EINVAL);
    }
    Ok(start)
}

/// The descriptor `F_DUPFD`'s search settled on, which `alloc_fd` refuses
/// with `EMFILE` when it is past the limit: the search starts below it but
/// every number from there up may be taken.
fn dupfd_picked(fd: usize, nofile: u64) -> Result<FileDesc, LxError> {
    if fd as u64 >= nofile {
        return Err(LxError::EMFILE);
    }
    Ok(FileDesc::from(fd))
}

/// `dup2`/`dup3`'s target out of its register. It is an `unsigned int`
/// (`SYSCALL_DEFINE2(dup2, unsigned int, oldfd, unsigned int, newfd)`), so
/// the `__se_sys` wrapper keeps the low 32 bits and `ksys_dup3` never sees
/// the rest: `1 << 32 | 1` is descriptor 1 in Linux too.
fn dup_register(newfd: usize) -> u32 {
    newfd as u32
}

/// `dup2`/`dup3`'s target, which `ksys_dup3` answers `EBADF` to at or past
/// the soft `RLIMIT_NOFILE`. Checked as the `unsigned int` it is: a negative
/// `int` from the caller is 0xffffffff here and must not become descriptor
/// -1.
fn dup_target(newfd: u32, nofile: u64) -> Result<FileDesc, LxError> {
    if u64::from(newfd) >= nofile || newfd > i32::MAX as u32 {
        return Err(LxError::EBADF);
    }
    Ok(FileDesc::from(newfd as usize))
}

/// The descriptors with no file behind them, reached through the syscall:
/// where each flag word ends up, in what order the arguments are judged, and
/// what a refusal leaves behind.
#[cfg(test)]
mod anon_fd_wiring_tests;

/// One open file description and the descriptors that name it: what a copy
/// shares, what it gets of its own, and the lock `flock` hangs on the
/// description rather than on the descriptor.
#[cfg(test)]
mod shared_description_tests;

/// `perf_event_open` through the syscall: what it judges before it reads the
/// attr, how much of the attr it reads, and what of that image reaches the
/// event.
#[cfg(test)]
mod perf_event_wiring_tests;

/// `open` and `openat` through the syscall: the `O_LARGEFILE` the kernel adds
/// of its own accord, the refusals that have to arrive before anything is
/// created or emptied, and the mode arriving at the inode through the umask.
#[cfg(test)]
mod open_wiring_tests;

#[cfg(test)]
mod close_shared_table_tests;
#[cfg(test)]
mod fifo_tests;
#[cfg(test)]
mod memfd_seal_open_tests;
#[cfg(test)]
mod mknod_device_tests;

#[cfg(test)]
mod dup_limit_tests {
    //! The three `RLIMIT_NOFILE` checks the dup family did not have. The
    //! limit is the process's soft one, 1024 by default; every value here is
    //! what a C caller's `int` becomes in the syscall register.

    use super::{dup_register, dup_target, dupfd_picked, dupfd_start, FileDesc, LxError};

    const NOFILE: u64 = 1024;
    /// `(int)-1`, sign-extended into the register.
    const MINUS_ONE: usize = usize::MAX;

    #[test]
    fn a_dupfd_start_at_or_past_the_limit_is_einval() {
        // `fcntl(fd, F_DUPFD, -1)` used to hand the allocator `usize::MAX`;
        // the copy landed at descriptor -1 and the second call panicked the
        // kernel walking off the end of the open range.
        assert_eq!(dupfd_start(MINUS_ONE, NOFILE), Err(LxError::EINVAL));
        assert_eq!(dupfd_start(1024, NOFILE), Err(LxError::EINVAL));
        assert_eq!(dupfd_start(1023, NOFILE), Ok(1023));
        assert_eq!(dupfd_start(0, NOFILE), Ok(0));
        // A raised limit widens the window; a huge one still cannot admit a
        // start that is not a descriptor number.
        assert_eq!(dupfd_start(1024, 4096), Ok(1024));
        assert_eq!(dupfd_start(MINUS_ONE, u64::MAX), Err(LxError::EINVAL));
        assert_eq!(dupfd_start(1 << 32, u64::MAX), Err(LxError::EINVAL));
    }

    /// With `RLIMIT_NOFILE` unlimited the soft limit stops deciding
    /// anything, and the only thing left is that a descriptor has to fit in
    /// the `int` that `fcntl` and `dup2` hand back. Both helpers draw that
    /// line at exactly `INT_MAX`, which is *allowed*, and moving either `>`
    /// to `>=` passed green: every other case here uses a small `nofile`,
    /// where the first half of the condition refuses long before the second
    /// one is reached, so only an unlimited process can tell them apart.
    #[test]
    fn the_largest_descriptor_number_is_int_max_even_with_no_limit() {
        const NO_LIMIT: u64 = u64::MAX;
        const INT_MAX: usize = i32::MAX as usize;

        assert_eq!(dupfd_start(INT_MAX, NO_LIMIT), Ok(INT_MAX));
        assert_eq!(dupfd_start(INT_MAX + 1, NO_LIMIT), Err(LxError::EINVAL));
        assert_eq!(
            dup_target(INT_MAX as u32, NO_LIMIT),
            Ok(FileDesc::from(INT_MAX))
        );
        assert_eq!(
            dup_target(INT_MAX as u32 + 1, NO_LIMIT),
            Err(LxError::EBADF)
        );

        // And where the limit is the lower of the two, it is the one that
        // answers -- with its own errno, which is not the same errno.
        assert_eq!(dupfd_start(INT_MAX, NOFILE), Err(LxError::EINVAL));
        assert_eq!(dup_target(INT_MAX as u32, NOFILE), Err(LxError::EBADF));
    }

    #[test]
    fn a_dupfd_that_lands_past_the_limit_is_emfile_not_a_descriptor() {
        // Start 1000 with 1000..1023 all open: the lowest free number is
        // 1024, which is not a descriptor this process may hold.
        assert_eq!(dupfd_picked(1024, NOFILE), Err(LxError::EMFILE));
        assert_eq!(dupfd_picked(1023, NOFILE), Ok(FileDesc::from(1023usize)));
        assert_eq!(dupfd_picked(3, NOFILE), Ok(FileDesc::from(3usize)));
    }

    #[test]
    fn a_dup2_target_at_or_past_the_limit_is_ebadf() {
        // `dup2(fd, -1)` installed the copy at descriptor -1. The target is
        // an `unsigned int`, so -1 is 0xffffffff, and `1 << 32 | 1` is 1.
        assert_eq!(dup_register(MINUS_ONE), u32::MAX);
        assert_eq!(dup_register((1 << 32) | 1), 1);
        assert_eq!(
            dup_target(dup_register(MINUS_ONE), NOFILE),
            Err(LxError::EBADF)
        );
        assert_eq!(dup_target(1024, NOFILE), Err(LxError::EBADF));
        assert_eq!(dup_target(1023, NOFILE), Ok(FileDesc::from(1023usize)));
        assert_eq!(dup_target(1, NOFILE), Ok(FileDesc::from(1usize)));
        assert_eq!(dup_target(2048, 4096), Ok(FileDesc::from(2048usize)));
        // The int guard stands on its own: with a limit that would admit
        // the number, past `INT_MAX` is still no descriptor.
        assert_eq!(
            dup_target(i32::MAX as u32 + 1, u64::MAX),
            Err(LxError::EBADF)
        );
        assert_eq!(dup_target(u32::MAX, u64::MAX), Err(LxError::EBADF));
        // Not EINVAL: `dup2` and `dup3` say EBADF here, and `F_DUPFD` says
        // EINVAL, and callers tell the two apart.
        assert_ne!(dup_target(u32::MAX, NOFILE), Err(LxError::EINVAL));
    }
}

#[cfg(test)]
mod itimerspec_tests {
    //! `timerfd_settime` and `timerfd_gettime` convert between `struct
    //! itimerspec` and the nanoseconds the timer itself runs on, and nothing
    //! asked them to: four mutations passed green. Both multipliers moved
    //! from a second to a millisecond, the two halves changed places, and `/`
    //! swapped with `%` -- each of which is a timer that fires at the wrong
    //! moment, or a `timerfd_gettime` that answers a time nobody armed.

    use super::{ITimerSpec, TimeSpec};

    const NS: u64 = 1_000_000_000;

    fn spec(iv: (usize, usize), val: (usize, usize)) -> ITimerSpec {
        ITimerSpec {
            it_interval: TimeSpec {
                sec: iv.0,
                nsec: iv.1,
            },
            it_value: TimeSpec {
                sec: val.0,
                nsec: val.1,
            },
        }
    }

    #[test]
    fn a_second_on_the_way_in_is_a_thousand_million_nanoseconds() {
        // A timerfd armed for five seconds must not fire in five
        // milliseconds: `sec` is scaled by 1e9, not by 1e6.
        assert_eq!(spec((0, 0), (5, 0)).value_ns(), 5 * NS);
        assert_eq!(spec((2, 0), (0, 0)).interval_ns(), 2 * NS);
        // And the nanoseconds ride along with the seconds rather than
        // replacing them.
        assert_eq!(spec((0, 0), (1, 500_000_000)).value_ns(), NS + 500_000_000);
        assert_eq!(spec((3, 250), (0, 0)).interval_ns(), 3 * NS + 250);
    }

    #[test]
    fn the_interval_and_the_first_shot_never_change_places() {
        // `it_interval` is how often it repeats; `it_value` is when it first
        // fires. Reading either for the other turns a one-shot into a
        // repeating timer, and makes `timerfd_gettime` report the two the
        // wrong way round.
        let s = spec((7, 0), (3, 0));
        assert_eq!(s.interval_ns(), 7 * NS);
        assert_eq!(s.value_ns(), 3 * NS);

        let out = ITimerSpec::from_ns(7 * NS, 3 * NS);
        assert_eq!(
            out.it_interval.sec, 7,
            "the interval came back as the value"
        );
        assert_eq!(out.it_value.sec, 3, "the value came back as the interval");
    }

    #[test]
    fn nanoseconds_split_back_into_whole_seconds_and_the_rest() {
        // The way out: `sec` is the quotient and `nsec` the remainder.
        let out = ITimerSpec::from_ns(0, 2 * NS + 250_000_000);
        assert_eq!(
            out.it_value,
            TimeSpec {
                sec: 2,
                nsec: 250_000_000
            }
        );
        assert_eq!(out.it_interval, TimeSpec { sec: 0, nsec: 0 });

        // Less than a second is all remainder and no quotient.
        let out = ITimerSpec::from_ns(999, 0);
        assert_eq!(out.it_interval, TimeSpec { sec: 0, nsec: 999 });

        // And it is a round trip: what `timerfd_settime` reads is what
        // `timerfd_gettime` gives back.
        let armed = spec((4, 5), (6, 7));
        let back = ITimerSpec::from_ns(armed.interval_ns(), armed.value_ns());
        assert_eq!(back.it_interval, TimeSpec { sec: 4, nsec: 5 });
        assert_eq!(back.it_value, TimeSpec { sec: 6, nsec: 7 });
    }
}

#[cfg(test)]
mod open_inode_tests {
    use super::*;
    use kernel_hal::sync::Mutex;
    use linux_object::fs::devfs::PcmDev;
    use zcore_drivers::{scheme::AudioScheme, DeviceResult};

    struct FakeAudio {
        queued: Mutex<usize>,
        cap: usize,
    }

    impl FakeAudio {
        fn new(cap: usize) -> Self {
            Self {
                queued: Mutex::new(0),
                cap,
            }
        }
    }

    impl zcore_drivers::scheme::Scheme for FakeAudio {
        fn name(&self) -> &str {
            "fake-audio"
        }
    }

    impl AudioScheme for FakeAudio {
        fn set_params(&self, rate: u32, channels: u8) -> DeviceResult<(u32, u8)> {
            Ok((rate, channels))
        }

        fn params(&self) -> (u32, u8) {
            (48_000, 2)
        }

        fn write(&self, pcm: &[u8]) -> DeviceResult<usize> {
            let mut queued = self.queued.lock();
            let n = self.cap.saturating_sub(*queued).min(pcm.len());
            *queued += n;
            Ok(n)
        }

        fn free_bytes(&self) -> usize {
            self.cap.saturating_sub(*self.queued.lock())
        }

        fn buffer_bytes(&self) -> usize {
            self.cap
        }

        fn queued_bytes(&self) -> usize {
            *self.queued.lock()
        }

        fn reset(&self) -> DeviceResult {
            *self.queued.lock() = 0;
            Ok(())
        }
    }

    #[test]
    fn pcm_inode_open_and_close_enforce_exclusivity() {
        let inode: Arc<dyn INode> = Arc::new(PcmDev::new(Arc::new(FakeAudio::new(4096)), 0));
        let first = prepare_open_inode(inode.clone(), 0, 0).unwrap();
        let file = File::new(first, OpenFlags::RDONLY, String::from("/dev/snd/pcmC0D0p"));
        assert!(matches!(
            prepare_open_inode(inode.clone(), 0, 0),
            Err(LxError::EBUSY)
        ));
        drop(file);
        assert!(prepare_open_inode(inode, 0, 0).is_ok());
    }
}

/// `flock(2)` is a `switch` on three exact values in Linux, and here it was a
/// bitmask over a truncated byte — so three requests the kernel refuses all
/// came back as "lock acquired".
///
/// The lock still is not taken (see `sys_flock`); what these pin down is that
/// a request Linux rejects is rejected here too, because reporting success is
/// how a caller decides the feature works.
#[cfg(test)]
mod flock_translate_tests {
    use super::*;

    #[test]
    fn the_three_commands_translate() {
        assert_eq!(flock_translate(1), Ok((FlockCmd::Shared, false)));
        assert_eq!(flock_translate(2), Ok((FlockCmd::Exclusive, false)));
        assert_eq!(flock_translate(8), Ok((FlockCmd::Unlock, false)));
    }

    #[test]
    fn lock_nb_rides_along_with_each_of_them() {
        // `cmd & ~LOCK_NB` is what the switch sees, and LOCK_NB itself is the
        // difference between blocking and EWOULDBLOCK. Dropping it here would
        // make every lock blocking, which is a hang, not an error.
        assert_eq!(flock_translate(1 | 4), Ok((FlockCmd::Shared, true)));
        assert_eq!(flock_translate(2 | 4), Ok((FlockCmd::Exclusive, true)));
        assert_eq!(flock_translate(8 | 4), Ok((FlockCmd::Unlock, true)));
    }

    #[test]
    fn naming_no_command_is_einval() {
        // `flock(fd, 0)` and `flock(fd, LOCK_NB)` name nothing to do. Through a
        // `bitflags` both parsed as the empty set and reported success.
        assert_eq!(flock_translate(0), Err(LxError::EINVAL));
        assert_eq!(flock_translate(4), Err(LxError::EINVAL));
    }

    #[test]
    fn naming_two_commands_at_once_is_einval() {
        // Linux switches on the exact value, so no pair of them is a command.
        for pair in [1 | 2, 1 | 8, 2 | 8, 1 | 2 | 8] {
            assert_eq!(flock_translate(pair), Err(LxError::EINVAL), "{:#x}", pair);
        }
    }

    #[test]
    fn a_high_bit_is_not_dropped_on_the_way_in() {
        // This is the truncation: 0x102 has low byte 2, so it took an
        // exclusive lock. `unsigned int` keeps 32 bits, so it is EINVAL.
        assert_eq!(flock_translate(0x102), Err(LxError::EINVAL));
        assert_eq!(flock_translate(0x100), Err(LxError::EINVAL));
        assert_eq!(flock_translate(usize::MAX), Err(LxError::EINVAL));
    }

    #[test]
    fn the_high_half_of_the_register_is_dropped_the_way_linux_drops_it() {
        // `cmd` is declared `unsigned int`, so the top 32 bits never reach the
        // switch. Being stricter than the kernel here would reject a caller
        // the kernel accepts.
        assert_eq!(
            flock_translate(0xdead_beef_0000_0002),
            Ok((FlockCmd::Exclusive, false))
        );
    }
}

#[cfg(test)]
mod fd_abi_number_tests {
    //! The flag words `timerfd_settime`, `close_range` and `dup3` are handed
    //! by userspace, each of which used to be checked against constants
    //! declared inside the syscall method -- where no test could name them,
    //! and no test could call the check either, because a `Syscall` needs a
    //! live process. Every number here is written out from the uapi header
    //! rather than taken from the tree, and every call below passes the raw
    //! number rather than the constant, so that two constants swapping
    //! places is a failure and not a rename.

    use super::*;

    #[test]
    fn the_timerfd_settime_flags_are_the_numbers_linux_timerfd_h_gives() {
        // `#define TFD_TIMER_ABSTIME (1 << 0)`
        // `#define TFD_TIMER_CANCEL_ON_SET (1 << 1)`
        assert_eq!(TFD_TIMER_ABSTIME, 1);
        assert_eq!(TFD_TIMER_CANCEL_ON_SET, 2);
        // They are a different flag word from `timerfd_create`'s, which is
        // why `TFD_CLOEXEC` and `TFD_NONBLOCK` may share their bits and a
        // settime call must still refuse them.
        assert!(!timerfd_settime_flags_ok(ANON_CLOEXEC));
        assert!(!timerfd_settime_flags_ok(ANON_NONBLOCK));
    }

    #[test]
    fn the_only_flags_timerfd_settime_accepts_are_those_two() {
        // Raw numbers: the whole of `TFD_SETTIME_FLAGS` is 0b11.
        for accepted in [0usize, 1, 2, 3] {
            assert!(timerfd_settime_flags_ok(accepted), "flags {:#x}", accepted);
        }
        // And anything else is EINVAL, which is how a caller detects a kernel
        // older than the flag it wanted. Including alongside a valid one,
        // which is how the whole word gets dropped rather than one bit.
        for refused in [4usize, 8, 3 | 4, 1 << 30, 1 << 63, usize::MAX] {
            assert!(!timerfd_settime_flags_ok(refused), "flags {:#x}", refused);
        }
    }

    #[test]
    fn the_close_range_flags_are_the_numbers_linux_close_range_h_gives() {
        // `#define CLOSE_RANGE_UNSHARE (1U << 1)`
        // `#define CLOSE_RANGE_CLOEXEC (1U << 2)`
        assert_eq!(CLOSE_RANGE_UNSHARE, 2);
        assert_eq!(CLOSE_RANGE_CLOEXEC, 4);
        // Bit 0 belongs to neither, so it is one of the strays below.
        assert_eq!(CLOSE_RANGE_UNSHARE & CLOSE_RANGE_CLOEXEC, 0);
    }

    /// The one that costs: the two flags standing in for each other makes
    /// `close_range(3, ~0U, CLOSE_RANGE_CLOEXEC)` -- which glibc, dbus,
    /// systemd and GLib all make -- see no flag it knows and fall to the
    /// closing branch, so a hardening call becomes a mass close of every
    /// live descriptor the process had.
    ///
    /// Every flag word here is the raw number, never the constant: a test
    /// that passes `CLOSE_RANGE_CLOEXEC` cannot see the two swap places.
    #[test]
    fn the_cloexec_flag_marks_the_range_and_never_closes_it() {
        let action = |flags| close_range_action(3, 100, flags).unwrap().0;
        assert_eq!(
            action(4),
            CloseRangeAction::MarkCloexec,
            "CLOSE_RANGE_CLOEXEC"
        );
        assert_eq!(
            action(2),
            CloseRangeAction::Close,
            "CLOSE_RANGE_UNSHARE alone"
        );
        assert_eq!(action(0), CloseRangeAction::Close, "no flags at all");
        assert_eq!(action(2 | 4), CloseRangeAction::MarkCloexec, "both");
    }

    #[test]
    fn a_bit_close_range_does_not_have_is_einval() {
        for stray in [1usize, 8, 16, 1 << 31, usize::MAX] {
            assert_eq!(
                close_range_action(3, 100, stray).err(),
                Some(LxError::EINVAL),
                "flags {:#x}",
                stray
            );
        }
        // Including beside a flag it does have, so the stray is not simply
        // dropped and the rest honoured.
        assert_eq!(
            close_range_action(3, 100, 4 | 8).err(),
            Some(LxError::EINVAL)
        );
    }

    #[test]
    fn the_range_is_clamped_to_an_i32_and_an_inverted_one_is_einval() {
        // `FileDesc` is an i32, so the canonical `close_range(3, ~0U, 0)`
        // idiom would wrap `last` to -1 and match nothing at all.
        let (_, first, last) = close_range_action(3, usize::MAX, 0).unwrap();
        assert_eq!(first, FileDesc::from(3usize));
        assert_eq!(last, FileDesc::from(i32::MAX as usize));
        // A single descriptor is a legal range; an inverted one is not.
        let (_, first, last) = close_range_action(5, 5, 0).unwrap();
        assert_eq!(first, last);
        assert_eq!(
            close_range_action(100, 3, 0).err(),
            Some(LxError::EINVAL),
            "first > last"
        );
    }

    #[test]
    fn dup3_refuses_its_own_descriptor_and_every_flag_but_cloexec() {
        assert!(dup3_args_ok(3, 4, 0));
        // `O_CLOEXEC` written out, so that reading it from the wrong
        // constant is a failure here.
        assert!(dup3_args_ok(3, 4, 0o2_000_000));
        // The two things `dup2` allows and `dup3` does not.
        assert!(!dup3_args_ok(4, 4, 0), "equal descriptors");
        for stray in [1usize, 0o4_000, 0o2_000_000 | 1, 1 << 30] {
            assert!(!dup3_args_ok(3, 4, stray), "flags {:#o}", stray);
        }
    }
}

#[cfg(test)]
mod anon_fd_flag_tests {
    //! `eventfd2`, `timerfd_create`, `signalfd4`, `inotify_init1`,
    //! `epoll_create1` and `pipe2` are each handed a flag word by userspace
    //! and each has its own short list of bits. Five of the six used to run
    //! the word through `OpenFlags::from_bits_truncate` and keep whatever was
    //! left, so a flag this kernel had never heard of was not an error — it
    //! was nothing at all. `inotify_init1` was the one that checked.

    use super::*;

    /// The sets each caller passes, spelled as the uapi headers spell them.
    /// `EFD_SEMAPHORE` comes from module scope on purpose: a second copy here
    /// agreed with production's by luck, and that is what the pin below is
    /// for.
    const EFD_FLAGS: usize = EFD_SEMAPHORE | ANON_CLOEXEC | ANON_NONBLOCK;
    const TFD_FLAGS: usize = ANON_CLOEXEC | ANON_NONBLOCK;
    const EPOLL_FLAGS: usize = ANON_CLOEXEC;
    const PIPE_FLAGS: usize = ANON_CLOEXEC | ANON_NONBLOCK;
    /// `O_DIRECT`, which on Linux puts a pipe in packet mode.
    const O_DIRECT: usize = 0o40_000;

    /// `EFD_CLOEXEC`, `TFD_CLOEXEC`, `SFD_CLOEXEC`, `IN_CLOEXEC` and
    /// `EPOLL_CLOEXEC` are all `O_CLOEXEC`, and the NONBLOCK ones are all
    /// `O_NONBLOCK`. If these two constants drift from `OpenFlags`, every
    /// one of those syscalls silently stops honouring its flag: the fd would
    /// survive an `execve` it was asked to close on.
    #[test]
    fn the_shared_bits_are_the_open_flags_they_claim_to_be() {
        assert_eq!(ANON_CLOEXEC, 0o2_000_000);
        assert_eq!(ANON_NONBLOCK, 0o4_000);
        assert_eq!(OpenFlags::CLOEXEC.bits(), ANON_CLOEXEC);
        assert_eq!(OpenFlags::NON_BLOCK.bits(), ANON_NONBLOCK);
    }

    /// `#define EFD_SEMAPHORE (1 << 0)`, the one bit `eventfd2` has of its
    /// own, and the one `OpenFlags` happens to spell `WRONLY`.
    ///
    /// There used to be two copies of this number -- production's inside
    /// `sys_eventfd2`, and this module's own, a few lines above -- and the
    /// test built `EFD_FLAGS` from its own copy. So it compared the number
    /// against itself: production could have said anything.
    #[test]
    fn the_eventfd_flag_is_the_bit_eventfd_h_gives() {
        assert_eq!(EFD_SEMAPHORE, 1);
        assert_eq!(EFD_SEMAPHORE, OpenFlags::WRONLY.bits());
        assert_eq!(EFD_FLAGS, 1 | 0o2_000_000 | 0o4_000);
    }

    #[test]
    fn the_two_shared_flags_come_through_as_open_flags() {
        let f = anon_fd_flags(ANON_CLOEXEC | ANON_NONBLOCK, TFD_FLAGS).unwrap();
        assert!(f.close_on_exec());
        assert!(f.non_block());
        let none = anon_fd_flags(0, TFD_FLAGS).unwrap();
        assert!(!none.close_on_exec());
        assert!(!none.non_block());
    }

    /// The bug: a bit the syscall does not have was dropped in silence.
    #[test]
    fn a_bit_the_syscall_does_not_have_is_einval_and_not_ignored() {
        for stray in [1usize << 30, 1 << 21, 0o10, 1 << 63] {
            assert_eq!(
                anon_fd_flags(stray, TFD_FLAGS),
                Err(LxError::EINVAL),
                "flag {:#x}",
                stray
            );
            // ... including alongside a flag that IS valid, which is how a
            // truncating read hides it.
            assert_eq!(
                anon_fd_flags(stray | ANON_CLOEXEC, TFD_FLAGS),
                Err(LxError::EINVAL),
                "flag {:#x}",
                stray
            );
        }
    }

    /// Each caller's list is its own. `EFD_SEMAPHORE` is bit 0 and belongs
    /// to `eventfd2` alone; `epoll_create1` has no NONBLOCK at all.
    #[test]
    fn each_syscall_is_held_to_its_own_list() {
        assert!(anon_fd_flags(EFD_SEMAPHORE, EFD_FLAGS).is_ok());
        assert_eq!(
            anon_fd_flags(EFD_SEMAPHORE, TFD_FLAGS),
            Err(LxError::EINVAL)
        );
        assert!(anon_fd_flags(ANON_CLOEXEC, EPOLL_FLAGS).is_ok());
        assert_eq!(
            anon_fd_flags(ANON_NONBLOCK, EPOLL_FLAGS),
            Err(LxError::EINVAL)
        );
    }

    /// `pipe2`'s own list, and the bit that made it worth checking:
    /// `O_DIRECT` asks for packet mode, which this kernel does not have.
    /// Masked away, the caller got a byte stream and believed it had message
    /// boundaries.
    #[test]
    fn a_pipe_asking_for_packet_mode_is_told_no_rather_than_given_a_byte_stream() {
        assert_eq!(anon_fd_flags(O_DIRECT, PIPE_FLAGS), Err(LxError::EINVAL));
        assert_eq!(
            anon_fd_flags(O_DIRECT | ANON_CLOEXEC, PIPE_FLAGS),
            Err(LxError::EINVAL)
        );
        // The two it does have still come through.
        let f = anon_fd_flags(ANON_CLOEXEC | ANON_NONBLOCK, PIPE_FLAGS).unwrap();
        assert!(f.close_on_exec() && f.non_block());
    }

    /// `EFD_SEMAPHORE` shares bit 0 with `OpenFlags::WRONLY`, and `EventFd`
    /// reads it back by that bit. Masking it away here would turn every
    /// semaphore eventfd into an ordinary counting one, which is a silent
    /// behaviour change in a synchronisation primitive.
    #[test]
    fn the_eventfd_semaphore_bit_survives_the_check() {
        let f = anon_fd_flags(EFD_SEMAPHORE | ANON_NONBLOCK, EFD_FLAGS).unwrap();
        assert_eq!(f.bits() & EFD_SEMAPHORE, EFD_SEMAPHORE);
        assert!(f.non_block());
    }
}

#[cfg(test)]
mod perf_attr_size_tests {
    //! `perf_event_attr` is the fourth extensible struct this kernel takes
    //! from userspace with a `size` beside it. It used to `clamp` that size,
    //! which is not one of the answers Linux gives: it reads a different
    //! struct than the one the caller built and reports success.

    use super::*;

    /// The window the clamp used to impose, as errors.
    #[test]
    fn a_size_outside_the_window_is_e2big_and_not_a_clamp() {
        // Too small: the clamp read 64 bytes of a struct the caller said was
        // 8 bytes long, so 56 bytes of whatever followed became the attr.
        assert_eq!(perf_attr_size(8), Err(LxError::E2BIG));
        assert_eq!(
            perf_attr_size(PERF_ATTR_SIZE_VER0 as u32 - 1),
            Err(LxError::E2BIG)
        );
        // Too big: the clamp read a page of a struct the caller said was
        // bigger, and then acted on it as if nothing had been left out.
        assert_eq!(perf_attr_size(PAGE_SIZE as u32 + 1), Err(LxError::E2BIG));
        assert_eq!(perf_attr_size(u32::MAX), Err(LxError::E2BIG));
    }

    /// `perf_copy_attr` has `sched_copy_attr`'s zero quirk, and for the same
    /// reason: the field postdates the syscall's first users.
    #[test]
    fn a_perf_attr_with_no_size_at_all_is_version_zero() {
        assert_eq!(perf_attr_size(0), Ok(PERF_ATTR_SIZE_VER0));
        assert_eq!(PERF_ATTR_SIZE_VER0, 64);
    }

    /// Everything from version 0 up to a page is read, and vetted.
    #[test]
    fn a_perf_attr_may_be_anything_from_version_zero_up_to_a_page() {
        for size in [PERF_ATTR_SIZE_VER0, 72, 96, 112, 128, PAGE_SIZE] {
            assert_eq!(perf_attr_size(size as u32), Ok(size), "{size}");
        }
    }
}

/// What the type of the inode an `open(2)` resolved to means for the flags it
/// was given.
///
/// Three of the refusals `may_open` and `do_open` make come down to the type
/// alone, and they come in this order upstream: `O_DIRECTORY` over a
/// non-directory, then a symbolic link the resolution stopped at, then a
/// directory opened for writing. Only the last of the three was made here,
/// because the first two flags never reached this far: `OpenFlags` did not
/// name `O_DIRECTORY` or `O_NOFOLLOW`, and `from_bits_truncate` drops what it
/// cannot name.
///
/// That `O_DIRECTORY` goes first matters for the one case where two of them
/// apply at once: a symbolic link opened with `O_DIRECTORY` is `ENOTDIR`, not
/// `ELOOP`, because it is not a directory whatever it points at.
/// Which file types the `nodev` mount option is about.
///
/// `may_open`'s switch names `S_IFBLK` and `S_IFCHR` and nothing else. The set
/// is narrow on purpose and worth pinning, because the mounts that carry
/// `nodev` -- `/tmp`, `/run`, `/dev/shm` -- are exactly where FIFOs and Unix
/// sockets live: a `NamedPipe` or a `Socket` added to this list would stop
/// every one of them opening, on the mounts where they are most used.
pub(crate) fn nodev_applies_to(type_: FileType) -> bool {
    matches!(type_, FileType::CharDevice | FileType::BlockDevice)
}

/// Whether this open must come back holding the symbolic link itself rather
/// than what it points at.
///
/// `O_PATH|O_NOFOLLOW` is the documented way to get a descriptor for a link
/// (`path_openat` routes it to `do_o_path` with the link as the result), and
/// the only `O_NOFOLLOW` open that is not `ELOOP`.
///
/// A trailing slash is the exception, and it is not cosmetic: `link_path_walk`
/// turns one into `LOOKUP_DIRECTORY | LOOKUP_FOLLOW` on the last component, so
/// `open("l/", O_PATH|O_NOFOLLOW)` follows `l` like every other caller does --
/// what the caller named is a directory, not a link. Answering with the link
/// there would hand back a descriptor for something the path did not name.
pub(crate) fn o_path_holds_the_link(flags: OpenFlags, follow: bool, path: &str) -> bool {
    flags.is_path() && !follow && !path.ends_with('/')
}

/// Whether a `nodev` mount may refuse this open.
///
/// `may_open` is where Linux calls `may_open_dev`, and `path_openat` routes an
/// `O_PATH` open to `do_o_path` INSTEAD of `do_open`, so `may_open` never runs
/// for one. A path descriptor opens no device: it names the node, which is
/// exactly what a caller wants in order to `fstat` a node on `/tmp`, `/run` or
/// `/dev/shm` that it may not open, and refusing it would be a rule Linux does
/// not have.
pub(crate) fn nodev_blocks(flags: OpenFlags, type_: FileType) -> bool {
    !flags.is_path() && nodev_applies_to(type_)
}

pub(crate) fn open_resolved_type(flags: OpenFlags, type_: FileType) -> Result<(), LxError> {
    // `do_open`: `if (open_flag & O_CREAT) { ... if (d_is_dir(dentry))
    // return -EISDIR; }`, ahead of the `O_DIRECTORY` test. An `O_CREAT`
    // over a name that is a directory used to open the directory.
    if flags.contains(OpenFlags::CREATE) && type_ == FileType::Dir {
        return Err(LxError::EISDIR);
    }
    if flags.contains(OpenFlags::DIRECTORY) && type_ != FileType::Dir {
        return Err(LxError::ENOTDIR);
    }
    // Resolution only ever stops at a symbolic link when `O_NOFOLLOW` told it
    // to, so reaching one here is that flag's answer -- except under `O_PATH`,
    // where the pair is not a refusal but a request: it is how a caller takes
    // hold of the LINK rather than of what it points at, and the only way to
    // `fstat` or `readlinkat` one by descriptor. The `O_DIRECTORY` test above
    // still answers first, so `O_PATH|O_NOFOLLOW|O_DIRECTORY` over a link is
    // `ENOTDIR`, as in Linux.
    if type_ == FileType::SymLink && !(flags.is_path() && flags.contains(OpenFlags::NOFOLLOW)) {
        return Err(LxError::ELOOP);
    }
    // `build_open_flags`: `if (flags & O_TRUNC) acc_mode |= MAY_WRITE;` and
    // `may_open`: `case S_IFDIR: if (acc_mode & MAY_WRITE) return -EISDIR;`.
    // A read-only `O_TRUNC` of a directory used to open it, truncating
    // nothing and saying nothing.
    if type_ == FileType::Dir && (flags.writable() || flags.contains(OpenFlags::TRUNCATE)) {
        return Err(LxError::EISDIR);
    }
    Ok(())
}

/// Whether this open truncates what it opened: `O_TRUNC` on a regular file
/// that the open did not itself just create.
///
/// `do_open`: `if (file->f_mode & FMODE_CREATED) { /* Don't check for write
/// permission, don't truncate */ open_flag &= ~O_TRUNC; acc_mode = 0; }`. A
/// file created by this very call is empty already and belongs to whoever
/// created it, whatever mode they gave it; asking it for write permission
/// made `open("new", O_WRONLY|O_CREAT|O_TRUNC, 0444)` fail with `EACCES`
/// for its own creator (a `umask 222` shell's `> file`). On the other types
/// `may_open` drops the flag (`flag &= ~O_TRUNC`).
pub(crate) fn truncates_on_open(flags: OpenFlags, type_: FileType, created: bool) -> bool {
    !created && flags.contains(OpenFlags::TRUNCATE) && type_ == FileType::File
}

#[cfg(test)]
mod open_flag_tests {
    use super::*;

    /// The numbers are UABI and every one of them is a bit userspace sends.
    /// A constant with the wrong value here is not a compile error anywhere:
    /// it is a flag that quietly means something else.
    #[test]
    fn the_flags_carry_the_numbers_userspace_sends() {
        for (flag, value) in [
            (OpenFlags::WRONLY, 0o1),
            (OpenFlags::RDWR, 0o2),
            (OpenFlags::CREATE, 0o100),
            (OpenFlags::EXCLUSIVE, 0o200),
            (OpenFlags::NOCTTY, 0o400),
            (OpenFlags::TRUNCATE, 0o1000),
            (OpenFlags::APPEND, 0o2000),
            (OpenFlags::NON_BLOCK, 0o4000),
            (OpenFlags::DSYNC, 0o10000),
            (OpenFlags::ASYNC, 0o20000),
            (OpenFlags::DIRECT, 0o40000),
            (OpenFlags::LARGEFILE, 0o100000),
            (OpenFlags::DIRECTORY, 0o200000),
            (OpenFlags::NOFOLLOW, 0o400000),
            (OpenFlags::NOATIME, 0o1000000),
            (OpenFlags::CLOEXEC, 0o2000000),
            (OpenFlags::SYNC, 0o4010000),
        ] {
            assert_eq!(flag.bits(), value, "{flag:?}");
        }
    }

    #[test]
    /// `nodev` is about device nodes and nothing else.
    ///
    /// `may_open`'s switch names `S_IFBLK` and `S_IFCHR`. The mounts that carry
    /// `nodev` here -- `/tmp`, `/run`, `/dev/shm` -- are precisely where FIFOs
    /// and Unix sockets live, so a type added to this set does not fail
    /// somewhere obscure: it stops the desktop's own sockets opening.
    fn nodev_is_about_device_nodes_and_nothing_else() {
        assert!(nodev_applies_to(FileType::CharDevice));
        assert!(nodev_applies_to(FileType::BlockDevice));
        for other in [
            FileType::File,
            FileType::Dir,
            FileType::SymLink,
            FileType::NamedPipe,
            FileType::Socket,
        ] {
            assert!(
                !nodev_applies_to(other),
                "{:?} is not a device node; a nodev mount must still open it",
                other
            );
        }
    }

    /// The two that used to fall out of `from_bits_truncate` are the two that
    /// change what the call does.
    #[test]
    fn the_flags_that_decide_survive_being_parsed() {
        let parsed = OpenFlags::from_bits_truncate(0o200000 | 0o400000 | 0o2);
        assert!(parsed.contains(OpenFlags::DIRECTORY));
        assert!(parsed.contains(OpenFlags::NOFOLLOW));
        assert!(parsed.writable());
    }

    /// `O_TMPFILE` stays unnamed on purpose: it changes what the call
    /// CREATES, and nothing here creates it. Truncating it used to hand back
    /// a normal readable fd; `open_flags` answers `EINVAL` instead of that
    /// silent lie.
    #[test]
    fn the_flags_this_kernel_does_not_honour_are_einval() {
        let bit = 0o20000000usize;
        assert_eq!(
            open_flags(bit),
            Err(LxError::EINVAL),
            "flag {bit:#o} must not open as a normal fd"
        );
        assert_eq!(
            open_flags(bit | OpenFlags::RDONLY.bits() | OpenFlags::CLOEXEC.bits()),
            Err(LxError::EINVAL),
            "a valid bit must not hide flag {bit:#o}"
        );
        // Known flags still parse.
        let ok = open_flags(OpenFlags::RDWR.bits() | OpenFlags::CLOEXEC.bits()).unwrap();
        assert!(ok.readable() && ok.writable() && ok.close_on_exec());
    }

    /// `O_PATH` is the one procps opens `/proc/self` with, and `EINVAL` on it
    /// is what made `ps aux` print "Error, do this: mount -t proc proc /proc"
    /// and exit 47 with `/proc` mounted the whole time.
    #[test]
    fn o_path_opens_and_is_neither_readable_nor_writable() {
        const O_PATH: usize = 0o10000000;
        const O_DIRECTORY: usize = 0o200000;
        // What `look_up_our_self` asks for.
        let f = open_flags(O_PATH | O_DIRECTORY).expect("O_PATH|O_DIRECTORY must open");
        assert!(f.is_path());
        assert!(f.contains(OpenFlags::DIRECTORY));
        // Neither: `read(2)` and `write(2)` on a path descriptor are EBADF,
        // and every reader here answers off these two.
        assert!(!f.readable(), "a path descriptor reads nothing");
        assert!(!f.writable(), "a path descriptor writes nothing");
    }

    /// `O_PATH` is decided in `open_flags`, before the path is looked at, so
    /// it is not a procfs affair: the same descriptor opens on sysfs,
    /// devtmpfs, tmpfs and the real disk. These are the two per-filesystem
    /// rules the open path still applies, and both had to learn about it.
    ///
    /// First: `O_PATH|O_NOFOLLOW` opens the LINK, where every other
    /// `O_NOFOLLOW` open is `ELOOP`. That is the combination `fstat` and
    /// `readlinkat` on a descriptor need, and sysfs is built out of symbolic
    /// links (`/sys/class/*/*`, `subsystem`, `device`), so refusing it there
    /// refuses the normal way to walk that tree.
    #[test]
    fn o_path_with_nofollow_takes_hold_of_the_link_itself() {
        const O_PATH: usize = 0o10000000;
        let path_nofollow = open_flags(O_PATH | OpenFlags::NOFOLLOW.bits()).unwrap();
        assert_eq!(
            open_resolved_type(path_nofollow, FileType::SymLink),
            Ok(()),
            "O_PATH|O_NOFOLLOW is how a caller holds a symbolic link"
        );
        // Without O_PATH it stays ELOOP, and so does O_PATH on its own --
        // that one follows the link like any other open and never sees it.
        assert_eq!(
            open_resolved_type(OpenFlags::NOFOLLOW, FileType::SymLink),
            Err(LxError::ELOOP)
        );
        assert_eq!(
            open_resolved_type(open_flags(O_PATH).unwrap(), FileType::SymLink),
            Err(LxError::ELOOP)
        );
        // `O_DIRECTORY` still answers first: a link is not a directory
        // whatever it points at.
        let with_dir =
            open_flags(O_PATH | OpenFlags::NOFOLLOW.bits() | OpenFlags::DIRECTORY.bits()).unwrap();
        assert_eq!(
            open_resolved_type(with_dir, FileType::SymLink),
            Err(LxError::ENOTDIR)
        );
    }

    /// The resolution itself: `O_PATH|O_NOFOLLOW` has to stop at the LAST
    /// component, never at the first link on the way. Asking the walk not to
    /// follow anything would do the latter -- `lookup_with_budget` leaves
    /// every link in place with a zero budget, and the component after one is
    /// `NotDir`, which `vendor/rcore-fs/src/vfs.rs` asserts for itself
    /// (`lookup("l3/x") == NotDir`). So `sysfs/.../device/driver`, where
    /// `device` is a link, must still resolve.
    #[test]
    fn o_path_stops_at_the_last_component_and_not_at_the_first_link() {
        const O_PATH: usize = 0o10000000;
        let path_nofollow = open_flags(O_PATH | OpenFlags::NOFOLLOW.bits()).unwrap();
        assert!(
            o_path_holds_the_link(path_nofollow, false, "through-link/final-link"),
            "the walk must resolve `through-link` and then look `final-link` up in it"
        );
        assert!(o_path_holds_the_link(path_nofollow, false, "link"));

        // A trailing slash names a directory, so the link is followed.
        assert!(
            !o_path_holds_the_link(path_nofollow, false, "link/"),
            "`LOOKUP_DIRECTORY | LOOKUP_FOLLOW` on the last component"
        );
        assert!(!o_path_holds_the_link(path_nofollow, false, "/"));

        // And every other open resolves the ordinary way, O_PATH on its own
        // included: without O_NOFOLLOW it follows the link like any open.
        assert!(!o_path_holds_the_link(
            open_flags(O_PATH).unwrap(),
            true,
            "link"
        ));
        assert!(!o_path_holds_the_link(OpenFlags::NOFOLLOW, false, "link"));
        assert!(!o_path_holds_the_link(OpenFlags::RDONLY, true, "link"));
    }

    /// Second: a `nodev` mount refuses to OPEN a device node, and `/tmp`,
    /// `/run` and `/dev/shm` are all mounted `nodev` here. An `O_PATH`
    /// descriptor opens no device, so `may_open_dev` never runs for one
    /// (`path_openat` sends it to `do_o_path` instead of `do_open`) and the
    /// node can still be named, which is what `fstat`ing it needs.
    #[test]
    fn a_nodev_mount_does_not_refuse_a_path_descriptor() {
        const O_PATH: usize = 0o10000000;
        let path = open_flags(O_PATH).unwrap();
        let plain = open_flags(OpenFlags::RDONLY.bits()).unwrap();
        for dev in [FileType::CharDevice, FileType::BlockDevice] {
            assert!(
                nodev_blocks(plain, dev),
                "{:?} opened for real is still what nodev is about",
                dev
            );
            assert!(
                !nodev_blocks(path, dev),
                "{:?} named by an O_PATH descriptor is not an open",
                dev
            );
        }
        // And the types `nodev` was never about stay out of it, path
        // descriptor or not: FIFOs and Unix sockets live on exactly those
        // mounts.
        for other in [
            FileType::File,
            FileType::Dir,
            FileType::SymLink,
            FileType::NamedPipe,
            FileType::Socket,
        ] {
            assert!(!nodev_blocks(plain, other), "{:?}", other);
            assert!(!nodev_blocks(path, other), "{:?}", other);
        }
    }

    /// `build_open_flags` drops every other bit under `O_PATH`. Keeping them
    /// would have `O_PATH|O_RDWR` take write permission on the name, and
    /// `O_PATH|O_TRUNC` empty the file it was only supposed to point at.
    #[test]
    fn o_path_keeps_only_cloexec_directory_and_nofollow() {
        const O_PATH: usize = 0o10000000;
        let kept = open_flags(
            O_PATH
                | OpenFlags::DIRECTORY.bits()
                | OpenFlags::NOFOLLOW.bits()
                | OpenFlags::CLOEXEC.bits(),
        )
        .unwrap();
        assert_eq!(
            kept,
            OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW | OpenFlags::CLOEXEC
        );
        for dropped in [
            OpenFlags::RDWR,
            OpenFlags::WRONLY,
            OpenFlags::TRUNCATE,
            OpenFlags::APPEND,
            OpenFlags::CREATE,
            OpenFlags::NON_BLOCK,
            OpenFlags::NOATIME,
        ] {
            let f = open_flags(O_PATH | dropped.bits()).unwrap();
            assert_eq!(f, OpenFlags::PATH, "{dropped:?} must not survive O_PATH");
            assert!(!f.readable() && !f.writable());
        }
        // Without O_PATH nothing is dropped.
        let plain = open_flags(OpenFlags::RDWR.bits() | OpenFlags::TRUNCATE.bits()).unwrap();
        assert!(plain.contains(OpenFlags::TRUNCATE) && plain.writable());
    }

    #[test]
    fn a_directory_open_wants_a_directory() {
        let dir_only = OpenFlags::DIRECTORY;
        assert_eq!(open_resolved_type(dir_only, FileType::Dir), Ok(()));
        for other in [
            FileType::File,
            FileType::CharDevice,
            FileType::BlockDevice,
            FileType::NamedPipe,
            FileType::Socket,
        ] {
            assert_eq!(
                open_resolved_type(dir_only, other),
                Err(LxError::ENOTDIR),
                "{other:?}"
            );
        }
    }

    /// A symbolic link is not a directory whatever it points at, so the two
    /// flags together answer ENOTDIR and not ELOOP.
    #[test]
    fn a_link_asked_for_as_a_directory_is_not_a_directory() {
        assert_eq!(
            open_resolved_type(OpenFlags::DIRECTORY, FileType::SymLink),
            Err(LxError::ENOTDIR)
        );
        assert_eq!(
            open_resolved_type(OpenFlags::NOFOLLOW, FileType::SymLink),
            Err(LxError::ELOOP)
        );
    }

    /// Reaching a symbolic link at all means `O_NOFOLLOW` stopped there.
    #[test]
    fn a_link_reached_by_the_open_is_the_end_of_it() {
        assert_eq!(
            open_resolved_type(OpenFlags::RDONLY, FileType::SymLink),
            Err(LxError::ELOOP)
        );
    }

    /// The one check that was already here keeps its answer, and its place
    /// after the other two.
    #[test]
    fn a_directory_still_cannot_be_opened_for_writing() {
        assert_eq!(open_resolved_type(OpenFlags::RDONLY, FileType::Dir), Ok(()));
        assert_eq!(
            open_resolved_type(OpenFlags::WRONLY, FileType::Dir),
            Err(LxError::EISDIR)
        );
        assert_eq!(
            open_resolved_type(OpenFlags::RDWR, FileType::Dir),
            Err(LxError::EISDIR)
        );
        // And with O_DIRECTORY beside it the directory is still the thing it
        // asked for; only the write is wrong.
        assert_eq!(
            open_resolved_type(OpenFlags::DIRECTORY | OpenFlags::WRONLY, FileType::Dir),
            Err(LxError::EISDIR)
        );
    }

    #[test]
    fn an_ordinary_open_of_an_ordinary_file_is_none_of_their_business() {
        for flags in [
            OpenFlags::RDONLY,
            OpenFlags::RDWR,
            OpenFlags::NOFOLLOW,
            OpenFlags::NOATIME | OpenFlags::DIRECT | OpenFlags::LARGEFILE,
        ] {
            assert_eq!(
                open_resolved_type(flags, FileType::File),
                Ok(()),
                "{flags:?}"
            );
        }
    }

    #[test]
    fn o_creat_over_a_directory_is_eisdir_whatever_else_was_asked() {
        // `do_open`: `if (open_flag & O_CREAT) { ... if (d_is_dir(...))
        // return -EISDIR; }` -- even a read-only open, which used to succeed.
        assert_eq!(
            open_resolved_type(OpenFlags::CREATE, FileType::Dir),
            Err(LxError::EISDIR)
        );
        assert_eq!(
            open_resolved_type(OpenFlags::CREATE | OpenFlags::DIRECTORY, FileType::Dir),
            Err(LxError::EISDIR)
        );
        // Over anything else `O_CREAT` is none of this function's business.
        assert_eq!(
            open_resolved_type(OpenFlags::CREATE, FileType::File),
            Ok(())
        );
        assert_eq!(
            open_resolved_type(OpenFlags::CREATE | OpenFlags::DIRECTORY, FileType::File),
            Err(LxError::ENOTDIR)
        );
    }

    #[test]
    fn o_trunc_counts_as_a_write_where_a_directory_is_concerned() {
        assert_eq!(
            open_resolved_type(OpenFlags::RDONLY | OpenFlags::TRUNCATE, FileType::Dir),
            Err(LxError::EISDIR)
        );
        // And nowhere else: on a file it is the truncation, on a device or a
        // pipe `may_open` drops it.
        for type_ in [FileType::File, FileType::CharDevice, FileType::NamedPipe] {
            assert_eq!(
                open_resolved_type(OpenFlags::RDONLY | OpenFlags::TRUNCATE, type_),
                Ok(()),
                "{type_:?}"
            );
        }
    }

    #[test]
    fn a_file_the_open_just_created_is_not_truncated_and_not_asked_for_write_permission() {
        let flags = OpenFlags::WRONLY | OpenFlags::CREATE | OpenFlags::TRUNCATE;
        assert!(truncates_on_open(flags, FileType::File, false));
        assert!(!truncates_on_open(flags, FileType::File, true));
        // Without the flag nothing is truncated; on other types the flag is
        // dropped.
        assert!(!truncates_on_open(
            OpenFlags::WRONLY | OpenFlags::CREATE,
            FileType::File,
            false
        ));
        assert!(!truncates_on_open(flags, FileType::CharDevice, false));
        assert!(!truncates_on_open(flags, FileType::NamedPipe, false));
    }
}

/// `perf_event_open(2)`'s flag word, which was read as open flags.
#[cfg(test)]
mod perf_open_flag_tests {
    use super::*;

    fn plan(flags: usize) -> Result<PerfOpenPlan, LxError> {
        perf_open_plan(flags, 0, -1, -1, 4)
    }

    /// `perf record` opens every event with `PERF_FLAG_FD_CLOEXEC` (perf
    /// tools probe for it since Linux 3.14): the fd must not reach the
    /// profiled program's `execve`. Read as an open flag, 8 is nothing,
    /// so it did.
    #[test]
    fn fd_cloexec_is_close_on_exec_and_nothing_else_is() {
        assert_eq!(
            plan(PERF_FLAG_FD_CLOEXEC).unwrap().open_flags,
            OpenFlags::CLOEXEC
        );
        assert_eq!(plan(0).unwrap().open_flags, OpenFlags::empty());
        // `PERF_FLAG_FD_NO_GROUP` is 1, which is `O_WRONLY`: it is not.
        assert_eq!(
            plan(PERF_FLAG_FD_NO_GROUP).unwrap().open_flags,
            OpenFlags::empty()
        );
        assert_eq!(plan(2).unwrap().open_flags, OpenFlags::empty());
        assert!(plan(PERF_FLAG_FD_CLOEXEC)
            .unwrap()
            .open_flags
            .close_on_exec());
    }

    /// A flag Linux does not define is EINVAL, whatever else is set.
    #[test]
    fn an_unknown_flag_is_einval() {
        for flags in [16, 32, 0x100, PERF_FLAG_FD_CLOEXEC | 16, usize::MAX] {
            assert_eq!(plan(flags), Err(LxError::EINVAL), "{:#x}", flags);
        }
        assert!(plan(PERF_FLAG_ALL & !PERF_FLAG_PID_CGROUP).is_ok());
    }

    /// `group_fd` is checked whenever it is not -1, `FD_NO_GROUP` or not:
    /// Linux does `perf_fget_light` first and reads the flag after.
    #[test]
    fn a_group_fd_other_than_minus_one_is_checked() {
        assert_eq!(perf_open_plan(0, 0, -1, -1, 4).unwrap().group_fd, None);
        assert_eq!(perf_open_plan(0, 0, -1, 7, 4).unwrap().group_fd, Some(7));
        assert_eq!(
            perf_open_plan(PERF_FLAG_FD_NO_GROUP, 0, -1, 7, 4)
                .unwrap()
                .group_fd,
            Some(7)
        );
        // A closed or negative fd is still handed over: the lookup says EBADF.
        assert_eq!(perf_open_plan(0, 0, -1, -2, 4).unwrap().group_fd, Some(-2));
    }

    /// `PERF_FLAG_PID_CGROUP`: -1 for either of `pid`/`cpu` is EINVAL first;
    /// then `pid` is a cgroup fd, and there are no cgroups here: EBADF.
    #[test]
    fn a_cgroup_event_is_einval_without_a_cpu_and_ebadf_with_one() {
        assert_eq!(
            perf_open_plan(PERF_FLAG_PID_CGROUP, -1, 0, -1, 4),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            perf_open_plan(PERF_FLAG_PID_CGROUP, 3, -1, -1, 4),
            Err(LxError::EINVAL)
        );
        assert_eq!(
            perf_open_plan(PERF_FLAG_PID_CGROUP, 3, 0, -1, 4),
            Err(LxError::EBADF)
        );
    }

    /// No task and no CPU is nothing to count (`find_get_context`: EINVAL),
    /// and a CPU number has to exist.
    #[test]
    fn an_event_needs_a_task_or_a_cpu_and_the_cpu_must_exist() {
        assert_eq!(perf_open_plan(0, -1, -1, -1, 4), Err(LxError::EINVAL));
        assert!(perf_open_plan(0, -1, 0, -1, 4).is_ok());
        assert!(perf_open_plan(0, -1, 3, -1, 4).is_ok());
        assert_eq!(perf_open_plan(0, -1, 4, -1, 4), Err(LxError::EINVAL));
        assert_eq!(perf_open_plan(0, 0, 4, -1, 4), Err(LxError::EINVAL));
        assert_eq!(perf_open_plan(0, 0, -2, -1, 4), Err(LxError::EINVAL));
        assert!(perf_open_plan(0, 0, -1, -1, 4).is_ok());
    }
}

#[cfg(test)]
mod benches {
    //! `open`, `openat`, `dup`, `dup2`, `dup3` and `fcntl`, measured at the
    //! part that is the syscall's own: the flag word, the descriptor number,
    //! and the rules that decide what the resolved inode may be opened as.
    //! The path resolution these calls do first is `linux-object`'s and is
    //! benched in `linux-object/benches/vfs.rs`.
    //!
    //! Every row black-boxes its inputs, so the figures are the real
    //! instruction counts of a few bitfield tests -- which is the finding:
    //! an `open` does not spend its time here, and these numbers are what
    //! the rest of the call is measured against.

    use super::*;
    use test::{black_box, Bencher};

    const NOFILE: u64 = 1024;

    /// `open(path, O_RDONLY)`: the flag word of the commonest open there is.
    #[bench]
    fn open_flags_rdonly(b: &mut Bencher) {
        b.iter(|| black_box(open_flags(black_box(0))));
    }

    /// `open(path, O_WRONLY|O_CREAT|O_TRUNC)`: what a shell redirection
    /// sends.
    #[bench]
    fn open_flags_create_trunc(b: &mut Bencher) {
        let raw = (OpenFlags::WRONLY | OpenFlags::CREATE | OpenFlags::TRUNCATE).bits();
        b.iter(|| black_box(open_flags(black_box(raw))));
    }

    /// `open(path, O_PATH|O_RDWR|O_TRUNC)`: the arm that *drops* bits, which
    /// is a second pass over the word.
    #[bench]
    fn open_flags_o_path_drops_bits(b: &mut Bencher) {
        let raw = (OpenFlags::PATH | OpenFlags::RDWR | OpenFlags::TRUNCATE).bits();
        b.iter(|| black_box(open_flags(black_box(raw))));
    }

    /// A flag word with a bit nobody defined: dropped, as `build_open_how`
    /// drops it, at the cost of one mask.
    #[bench]
    fn open_flags_unknown_bit(b: &mut Bencher) {
        b.iter(|| black_box(open_flags(black_box(1 << 31))));
    }

    /// The flag word of `eventfd2`, `timerfd_create`, `signalfd4`, `pipe2`
    /// and `epoll_create1`, which each accept their own small set.
    #[bench]
    fn anon_fd_flag_check(b: &mut Bencher) {
        let allowed = (OpenFlags::CLOEXEC | OpenFlags::NON_BLOCK).bits();
        b.iter(|| {
            black_box(anon_fd_flags(
                black_box(OpenFlags::CLOEXEC.bits()),
                black_box(allowed),
            ))
        });
    }

    /// What the resolved inode may be opened as: four rules, run once per
    /// `open` that got as far as an inode.
    #[bench]
    fn open_resolved_type_of_a_file(b: &mut Bencher) {
        b.iter(|| {
            black_box(open_resolved_type(
                black_box(OpenFlags::RDONLY),
                black_box(FileType::File),
            ))
        });
    }

    /// The same for a directory opened `O_DIRECTORY|O_RDONLY`, which is what
    /// `opendir` sends.
    #[bench]
    fn open_resolved_type_of_a_directory(b: &mut Bencher) {
        let flags = OpenFlags::RDONLY | OpenFlags::DIRECTORY;
        b.iter(|| {
            black_box(open_resolved_type(
                black_box(flags),
                black_box(FileType::Dir),
            ))
        });
    }

    /// Whether this open truncates, and whether a `nodev` mount may refuse
    /// it: two more per-open tests.
    #[bench]
    fn open_truncate_and_nodev_decisions(b: &mut Bencher) {
        let flags = OpenFlags::WRONLY | OpenFlags::TRUNCATE;
        b.iter(|| {
            black_box((
                truncates_on_open(
                    black_box(flags),
                    black_box(FileType::File),
                    black_box(false),
                ),
                nodev_blocks(black_box(flags), black_box(FileType::File)),
            ))
        });
    }

    /// Whether an `O_PATH` open takes hold of the link rather than its
    /// target, which reads the path's last byte.
    #[bench]
    fn o_path_link_decision(b: &mut Bencher) {
        let flags = OpenFlags::PATH | OpenFlags::NOFOLLOW;
        b.iter(|| {
            black_box(o_path_holds_the_link(
                black_box(flags),
                black_box(false),
                black_box("/usr/bin/awk"),
            ))
        });
    }

    /// `fcntl(fd, F_DUPFD, start)`: the start number, bounded by the
    /// process's `RLIMIT_NOFILE`.
    #[bench]
    fn dupfd_start_arg(b: &mut Bencher) {
        b.iter(|| black_box(dupfd_start(black_box(3), black_box(NOFILE))));
    }

    /// `dup2(fd, newfd)` / `dup3`: the target number, which has its own
    /// errno.
    #[bench]
    fn dup2_target_arg(b: &mut Bencher) {
        b.iter(|| black_box(dup_target(black_box(10), black_box(NOFILE))));
    }

    /// `flock(fd, op)`: the operation word, which carries both a command and
    /// `LOCK_NB`.
    #[bench]
    fn flock_operation(b: &mut Bencher) {
        b.iter(|| black_box(flock_translate(black_box(1))));
    }
}
#[cfg(test)]
mod itimerspec_layout_tests {
    //! `struct itimerspec` as `timerfd_settime(2)` reads it and
    //! `timerfd_gettime(2)` writes it back.
    //!
    //! The interval comes first and the value second, which is the opposite
    //! of the order the names suggest, and the two are the same type -- so a
    //! swap compiles clean and turns a one-shot timer into a repeating one,
    //! and back. Nothing pinned it, here or on the `TimeSpec` it is made of:
    //! `linux_object::time::TimeSpec` is a different struct from the
    //! `TimeSpec` of `stat.rs`, and it is the one of the two that had no
    //! layout test.
    //!
    //! Against `include/uapi/linux/time.h`. The numbers are the 64-bit ones,
    //! which is every arch this kernel builds for.

    use super::*;
    use core::mem::{align_of, offset_of, size_of};

    #[test]
    fn itimerspec_is_the_interval_and_then_the_value() {
        assert_eq!(size_of::<ITimerSpec>(), 32);
        assert_eq!(align_of::<ITimerSpec>(), 8);
        assert_eq!(offset_of!(ITimerSpec, it_interval), 0);
        assert_eq!(offset_of!(ITimerSpec, it_value), 16);
        assert_eq!(offset_of!(ITimerSpec, it_value) + 16, 32);
    }

    /// And the `struct timespec` it carries twice: two words, seconds first.
    #[test]
    fn the_timespec_of_an_itimerspec_is_two_words_seconds_first() {
        assert_eq!(size_of::<TimeSpec>(), 16);
        assert_eq!(align_of::<TimeSpec>(), 8);
        assert_eq!(offset_of!(TimeSpec, sec), 0);
        assert_eq!(offset_of!(TimeSpec, nsec), 8);
    }
}

/// An `O_PATH` descriptor: `EBADF` for everything `fdget` serves.
#[cfg(test)]
mod opath_tests;
