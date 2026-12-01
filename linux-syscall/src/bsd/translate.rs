//! Say a FreeBSD program's flag words in Linux, or say that they cannot be
//! said.
//!
//! A FreeBSD binary passes FreeBSD flag bits; the `sys_*` methods this layer
//! reuses parse Linux flag bits. Handing the raw word through would silently
//! mean something else — FreeBSD `O_CREAT` is 0x0200, which on Linux is
//! `O_EXCL`, and FreeBSD `O_CLOEXEC` is 0x0010_0000, which on Linux is
//! nothing at all.
//!
//! What this module used to be was a whitelist: the bits it knew were
//! rewritten and the rest were dropped without a word. That is the same shape
//! as `bitflags::from_bits_truncate`, and it has the same consequence — the
//! kernel does a different thing from the one it was asked for and reports
//! success. A program that opens a file `O_EXLOCK` believed it held a lock; a
//! program that mapped `MAP_FIXED|MAP_EXCL` believed nothing could already be
//! at that address, which is the same "this address or nothing" that
//! `MAP_FIXED_NOREPLACE` exists for on the Linux side.
//!
//! So every bit of every word now lands in one of three piles:
//!
//! * **Translated** — Linux has a peer *and this kernel honours it*.
//! * **Ignorable** — a program cannot observe its absence. Named one at a
//!   time below with the reason, never as a catch-all.
//! * **Refused** — everything else. A flag FreeBSD defines and this kernel
//!   cannot carry out answers `EOPNOTSUPP`; a bit FreeBSD does not define at
//!   all answers `EINVAL`, which is what a FreeBSD kernel answers for it.
//!
//! The emphasis in the first pile is load-bearing. Translating a bit onto a
//! Linux bit that `OpenFlags` or `MmapFlags` does not name is the same silent
//! drop one layer down, and two of the rows here were exactly that: FreeBSD
//! `O_PATH` onto a Linux `O_PATH` that `OpenFlags` throws away, and FreeBSD
//! `MAP_STACK` onto a Linux `MAP_STACK` that `MmapFlags` throws away. The
//! tests at the bottom parse every bit this module can produce back through
//! those two types and demand that it survives.

use super::consts::{
    fcntl, lin_fcntl, lin_madv, lin_mman, lin_msync, lin_oflags, lin_wait, madv, mman, msync,
    oflags, rlimit, sig, wait,
};
use linux_object::error::{LxError, LxResult};
use linux_object::process as lin_rlimit;

/// The only page size this kernel maps with, as a shift.
const PAGE_SHIFT: i32 = 12;

/// Rewrite the bits `map` names, drop the bits `ignored` names, and refuse
/// whatever is left.
///
/// `refused` is the flags this system understands and cannot carry out, which
/// is a different answer from a bit that is not a flag anywhere.
fn sift(word: i32, map: &[(i32, i32)], ignored: i32, refused: i32) -> LxResult<i32> {
    let mut out = 0;
    let mut known = ignored | refused;
    for &(from, to) in map {
        known |= from;
        if word & from != 0 {
            out |= to;
        }
    }
    if word & refused != 0 {
        // Understood, and not doable here. Answering `Ok` would be answering
        // that it was done.
        return Err(LxError::EOPNOTSUPP);
    }
    if word & !known != 0 {
        // Not a flag on either system.
        return Err(LxError::EINVAL);
    }
    Ok(out)
}

/// FreeBSD `open(2)` bits that have a Linux peer this kernel honours.
const OPEN_MAP: &[(i32, i32)] = &[
    (oflags::O_NONBLOCK, lin_oflags::O_NONBLOCK),
    (oflags::O_APPEND, lin_oflags::O_APPEND),
    (oflags::O_ASYNC, lin_oflags::O_ASYNC),
    // FreeBSD spells one flag `O_FSYNC` and `O_SYNC` alike, and it is the
    // strong one: data *and* metadata. Linux's `O_SYNC` is two bits, and only
    // the lower of them is `O_DSYNC`.
    (oflags::O_FSYNC, lin_oflags::O_SYNC),
    (oflags::O_NOFOLLOW, lin_oflags::O_NOFOLLOW),
    (oflags::O_CREAT, lin_oflags::O_CREAT),
    (oflags::O_TRUNC, lin_oflags::O_TRUNC),
    (oflags::O_EXCL, lin_oflags::O_EXCL),
    (oflags::O_NOCTTY, lin_oflags::O_NOCTTY),
    (oflags::O_DIRECT, lin_oflags::O_DIRECT),
    (oflags::O_DIRECTORY, lin_oflags::O_DIRECTORY),
    (oflags::O_CLOEXEC, lin_oflags::O_CLOEXEC),
    (oflags::O_DSYNC, lin_oflags::O_DSYNC),
];

/// `O_TTY_INIT` asks that a terminal be reset to the system default `termios`
/// as it is opened. On anything that is not a terminal FreeBSD documents it
/// as a no-op, and the programs that set it (`getty`, `login`) follow the
/// open with a `tcsetattr` of their own, so its absence is not visible.
const OPEN_IGNORED: i32 = oflags::O_TTY_INIT;

/// `open(2)` flags that promise something this kernel cannot deliver.
const OPEN_REFUSED: i32 =
    // A lock taken by the open itself. Linux has no open flag for it, and a
    // program that asked for one and did not get it goes on to write over
    // another writer without ever finding out.
    oflags::O_SHLOCK
    | oflags::O_EXLOCK
    // "Open for execute only": the descriptor may be handed to `fexecve` and
    // to nothing else. Dropping it asks for a readable descriptor to a file
    // the caller may only have execute permission on.
    | oflags::O_EXEC
    // "Open only after the contents have been verified" (`veriexec`). A
    // security promise, so silence is the wrong answer.
    | oflags::O_VERIFY
    // A descriptor that names a file without opening it: no reads, no writes.
    // `OpenFlags` in `linux-object` does not name Linux's `O_PATH`, so
    // translating this bit would drop it one layer down and hand back a
    // descriptor the program can read from.
    | oflags::O_PATH
    // Refuse to resolve a name outside the starting directory. It is a
    // sandbox; dropping it takes the sandbox away and says nothing.
    | oflags::O_RESOLVE_BENEATH
    // An empty path means the directory descriptor itself. Linux spells that
    // `AT_EMPTY_PATH` on the `*at` calls and has no `open` flag for it, so
    // `openat(fd, "", O_EMPTY_PATH)` would become `openat(fd, "")` — ENOENT
    // where the program expected a second descriptor onto `fd`.
    | oflags::O_EMPTY_PATH
    // NFSv4 named attributes. There is no such namespace here.
    | oflags::O_NAMEDATTR
    // Close on `fork`, not on `exec`. Nothing in this kernel closes anything
    // at `fork`.
    | oflags::O_CLOFORK;

/// Translate FreeBSD `open(2)`/`openat(2)` flags to the Linux flag word that
/// [`crate::Syscall::sys_openat`] understands.
///
/// The access mode lives in the low two bits and is identical on both systems
/// (`O_RDONLY`=0, `O_WRONLY`=1, `O_RDWR`=2), so it is copied straight across;
/// every other bit is sorted into one of the three piles.
pub fn open_flags_to_linux(bsd: i32) -> LxResult<i32> {
    let mode = bsd & oflags::O_ACCMODE;
    // 3 is not an access mode on either system: FreeBSD spells "execute only"
    // with `O_EXEC`, and Linux rejects `O_WRONLY|O_RDWR` outright.
    if mode == oflags::O_ACCMODE {
        return Err(LxError::EINVAL);
    }
    let rest = sift(
        bsd & !oflags::O_ACCMODE,
        OPEN_MAP,
        OPEN_IGNORED,
        OPEN_REFUSED,
    )?;
    Ok(rest | mode)
}

/// FreeBSD `*at` bits that have a Linux peer.
///
/// Linux spells `AT_EACCESS` and `AT_REMOVEDIR` with the same bit (0x200) and
/// FreeBSD does not, so two rows here really do land on one value. No call
/// takes both, which is why Linux can afford it.
const AT_MAP: &[(i32, i32)] = &[
    (oflags::AT_EACCESS, lin_oflags::AT_EACCESS),
    (oflags::AT_SYMLINK_NOFOLLOW, lin_oflags::AT_SYMLINK_NOFOLLOW),
    (oflags::AT_SYMLINK_FOLLOW, lin_oflags::AT_SYMLINK_FOLLOW),
    (oflags::AT_REMOVEDIR, lin_oflags::AT_REMOVEDIR),
    (oflags::AT_EMPTY_PATH, lin_oflags::AT_EMPTY_PATH),
];

/// `AT_RESOLVE_BENEATH` is `O_RESOLVE_BENEATH` on the `*at` calls, and is
/// refused for the same reason: it is a sandbox.
const AT_REFUSED: i32 = oflags::AT_RESOLVE_BENEATH;

/// Translate FreeBSD `*at` flags (the `AT_*` word) to Linux.
///
/// Which `AT_*` bits a given call accepts is the Linux side's business and it
/// checks them; this only decides what each bit is called over there.
pub fn at_flags_to_linux(bsd: i32) -> LxResult<i32> {
    sift(bsd, AT_MAP, 0, AT_REFUSED)
}

/// FreeBSD `mmap(2)` bits that have a Linux peer this kernel honours.
const MMAP_MAP: &[(i32, i32)] = &[
    (mman::MAP_SHARED, lin_mman::MAP_SHARED),
    (mman::MAP_PRIVATE, lin_mman::MAP_PRIVATE),
    (mman::MAP_FIXED, lin_mman::MAP_FIXED),
    (mman::MAP_ANON, lin_mman::MAP_ANONYMOUS),
    // FreeBSD's `MAP_STACK` *implies* `MAP_ANON|MAP_PRIVATE` — `vm_mmap.c`
    // adds both, and the manual says the offset must be zero. Translating it
    // to Linux's `MAP_STACK`, which is a no-op there and a bit `MmapFlags`
    // does not even name, left a request carrying neither a backing nor a
    // sharing bit, with a file descriptor of -1. That is exactly the call
    // FreeBSD's libthr makes for every thread stack it allocates.
    (
        mman::MAP_STACK,
        lin_mman::MAP_PRIVATE | lin_mman::MAP_ANONYMOUS,
    ),
];

/// `mmap(2)` flags whose absence a program cannot see.
const MMAP_IGNORED: i32 =
    // "This region may contain semaphores." A hint left from a time when it
    // decided which pages could be wired; FreeBSD does nothing with it on any
    // architecture it still supports.
    mman::MAP_HASSEMAPHORE
    // "Page to the file but do not sync it." It changes when dirty pages
    // reach the backing store, not what any program reads back.
    | mman::MAP_NOSYNC
    // "Leave these pages out of a core dump." Nothing here writes core dumps.
    | mman::MAP_NOCORE
    // "Fault the mapping in for reading now." A hint about when the work is
    // done, and Linux's nearest thing (`MAP_POPULATE`) is a hint too.
    | mman::MAP_PREFAULT_READ;

/// `mmap(2)` flags that promise something this kernel cannot deliver.
const MMAP_REFUSED: i32 =
    // Reserve the range and fault on every access: a guard. Linux says it
    // with `PROT_NONE`, which is not in this word, so it cannot be answered
    // from here — and a guard page quietly turned into ordinary memory is a
    // stack that runs into the next one instead of faulting.
    mman::MAP_GUARD
    // "In the low 2 GiB of the address space." The programs that ask are the
    // ones that cannot address more than that. `MmapFlags` does not name it,
    // so the promise cannot be passed on.
    | mman::MAP_32BIT;

/// Translate FreeBSD `mmap(2)` flags to Linux. `PROT_*` are identical on both
/// systems and never pass through here — only the `MAP_*` word is remapped.
pub fn mmap_flags_to_linux(bsd: i32) -> LxResult<i32> {
    // `MAP_ALIGNED(n)` is a number in the top eight bits, not a flag: the
    // mapping must be aligned to 2^n.
    // Read unsigned: the top bit of the byte is the sign bit of an `i32`.
    let align = ((bsd as u32) >> mman::MAP_ALIGNMENT_SHIFT) as i32;
    match align {
        // Nothing asked for.
        0 => {}
        // `MAP_ALIGNED_SUPER` is `MAP_ALIGNED(1)`, and the manual calls it a
        // request for a superpage "if it is possible", which is a hint.
        1 => {}
        // `kern_mmap`: "Ensure alignment is at least a page and fits in a
        // pointer", refusing with `EINVAL` an `n` below `PAGE_SHIFT` or at
        // least `sizeof(void *) * NBBY`. Below a page used to be accepted
        // here as already true.
        n if !(PAGE_SHIFT..64).contains(&n) => return Err(LxError::EINVAL),
        // Every mapping this kernel hands out starts on a page boundary, so
        // a page is already true of it.
        PAGE_SHIFT => {}
        // Larger is a request, and not one this layer can pass on.
        _ => return Err(LxError::EOPNOTSUPP),
    }

    // `MAP_EXCL` only means anything beside `MAP_FIXED`; on its own it is an
    // error on FreeBSD too. Together the two are "this address or `EEXIST`",
    // which is what `MAP_FIXED_NOREPLACE` was added to Linux for.
    let excl = if bsd & mman::MAP_EXCL != 0 {
        if bsd & mman::MAP_FIXED == 0 {
            return Err(LxError::EINVAL);
        }
        lin_mman::MAP_FIXED_NOREPLACE
    } else {
        0
    };

    let word = bsd & !(mman::MAP_ALIGNMENT_MASK | mman::MAP_EXCL);
    let out = sift(word, MMAP_MAP, MMAP_IGNORED, MMAP_REFUSED)?;

    // Exactly one of shared and private, on both systems (`vm_mmap.c`
    // switches on the pair and its `default` is `EINVAL`). `MAP_STACK` counts
    // as private, because it brings private with it.
    let backing = out & (lin_mman::MAP_SHARED | lin_mman::MAP_PRIVATE);
    if backing != lin_mman::MAP_SHARED && backing != lin_mman::MAP_PRIVATE {
        return Err(LxError::EINVAL);
    }

    Ok(out | excl)
}

/// The status flags `F_SETFL` may change and `F_GETFL` reports, in both
/// spellings. `kern_fcntl` masks its argument to these and ignores the rest,
/// so an `F_SETFL` word is never refused for a bit outside them.
const STATUS_MAP: &[(i32, i32)] = &[
    (oflags::O_NONBLOCK, lin_oflags::O_NONBLOCK),
    (oflags::O_APPEND, lin_oflags::O_APPEND),
    (oflags::O_ASYNC, lin_oflags::O_ASYNC),
    (oflags::O_FSYNC, lin_oflags::O_SYNC),
    (oflags::O_DIRECT, lin_oflags::O_DIRECT),
    (oflags::O_DSYNC, lin_oflags::O_DSYNC),
];

/// The `F_SETFL` argument of a FreeBSD program, in Linux's spelling.
///
/// It used to go through untouched, and the two systems put the flags this
/// command exists for on different bits: FreeBSD's `O_NONBLOCK` is `0x4`,
/// which Linux does not use, so `fcntl(fd, F_SETFL, O_NONBLOCK)` from a
/// FreeBSD binary left the descriptor blocking and answered 0.
pub fn setfl_flags_to_linux(bsd: i32) -> i32 {
    STATUS_MAP
        .iter()
        .filter(|(from, _)| bsd & from != 0)
        .fold(0, |out, (_, to)| out | to)
}

/// The word `F_GETFL` hands a FreeBSD program: the access mode, and the
/// status flags in FreeBSD's spelling.
///
/// A Linux answer read with FreeBSD's headers was a lie bit for bit: Linux
/// `O_APPEND` (`0x400`) is FreeBSD's `O_TRUNC`, and Linux `O_NONBLOCK`
/// (`0x800`) is FreeBSD's `O_EXCL`, so a program asking whether its socket
/// was non-blocking was told about flags that do not exist on an open file.
/// A Linux bit with no peer here is dropped: FreeBSD's headers cannot name it.
pub fn open_flags_from_linux(lin: i32) -> i32 {
    let mut out = lin & oflags::O_ACCMODE;
    for &(bsd, l) in STATUS_MAP {
        // Linux `O_SYNC` is two bits, one of them `O_DSYNC`; FreeBSD reports
        // the strong one as `O_FSYNC` alone.
        if l == lin_oflags::O_DSYNC && lin & lin_oflags::O_SYNC == lin_oflags::O_SYNC {
            continue;
        }
        if lin & l == l {
            out |= bsd;
        }
    }
    out
}

/// What a FreeBSD `fcntl(2)` becomes here.
#[derive(Debug, PartialEq, Eq)]
pub enum Fcntl {
    /// The command in Linux's numbering, with its argument in Linux's
    /// spelling.
    Linux {
        /// A `lin_fcntl` command.
        cmd: usize,
        /// Its argument.
        arg: usize,
    },
    /// `F_DUP2FD` and `F_DUP2FD_CLOEXEC`: `dup2` and `dup3` by another name.
    Dup2 {
        /// The descriptor to land on.
        target: usize,
        /// Whether the new descriptor is close-on-exec.
        cloexec: bool,
    },
}

/// Translate a FreeBSD `fcntl(2)` command and argument.
///
/// The commands used to go through with their FreeBSD numbers: the five
/// lowest happen to agree with Linux, and past them `F_DUPFD_CLOEXEC` (17)
/// landed on Linux's `F_SETLEASE`, `F_DUP2FD` (10) on `F_SETSIG`, and the
/// record locks (11-13) on `F_GETSIG`/`F_SETSIG`/nothing, all of which this
/// kernel refuses with `EINVAL`. `F_SETFL` went through with FreeBSD's flag
/// bits (see [`setfl_flags_to_linux`]).
///
/// The record locks are still `EINVAL`: FreeBSD's `struct flock` lays its
/// fields out differently from Linux's (`l_start` first, `l_type` fifth), so
/// passing the pointer through would read a lock request that was never
/// made.
pub fn fcntl_to_linux(cmd: usize, arg: usize) -> LxResult<Fcntl> {
    let linux = |cmd, arg| Ok(Fcntl::Linux { cmd, arg });
    match cmd {
        fcntl::F_DUPFD => linux(lin_fcntl::F_DUPFD, arg),
        fcntl::F_GETFD => linux(lin_fcntl::F_GETFD, arg),
        // `FD_CLOEXEC` is 1 on both.
        fcntl::F_SETFD => linux(lin_fcntl::F_SETFD, arg),
        fcntl::F_GETFL => linux(lin_fcntl::F_GETFL, arg),
        fcntl::F_SETFL => linux(
            lin_fcntl::F_SETFL,
            setfl_flags_to_linux(arg as i32) as u32 as usize,
        ),
        fcntl::F_GETOWN => linux(lin_fcntl::F_GETOWN, arg),
        fcntl::F_SETOWN => linux(lin_fcntl::F_SETOWN, arg),
        fcntl::F_DUPFD_CLOEXEC => linux(lin_fcntl::F_DUPFD_CLOEXEC, arg),
        // The seal bits (`F_SEAL_SEAL`, `_SHRINK`, `_GROW`, `_WRITE`) are the
        // same four on both.
        fcntl::F_ADD_SEALS => linux(lin_fcntl::F_ADD_SEALS, arg),
        fcntl::F_GET_SEALS => linux(lin_fcntl::F_GET_SEALS, arg),
        fcntl::F_DUP2FD => Ok(Fcntl::Dup2 {
            target: arg,
            cloexec: false,
        }),
        fcntl::F_DUP2FD_CLOEXEC => Ok(Fcntl::Dup2 {
            target: arg,
            cloexec: true,
        }),
        _ => Err(LxError::EINVAL),
    }
}

/// FreeBSD `wait4(2)` option bits and their Linux peers.
const WAIT_MAP: &[(i32, i32)] = &[
    (wait::WNOHANG, lin_wait::WNOHANG),
    (wait::WUNTRACED, lin_wait::WUNTRACED),
    (wait::WCONTINUED, lin_wait::WCONTINUED),
    (wait::WNOWAIT, lin_wait::WNOWAIT),
    (wait::WLINUXCLONE, lin_wait::WCLONE),
];

/// `wait4` reports exits and traps whether or not it is asked to, on both
/// systems; Linux spells that by refusing `WEXITED` on `wait4` (it belongs
/// to `waitid`), FreeBSD by accepting it as the default it already is.
const WAIT_IGNORED: i32 = wait::WEXITED | wait::WTRAPPED;

/// Linux's `WNOWAIT` as the options word [`wait_options_to_linux`] returns
/// carries it, for the `wait4` arm that takes it back out.
pub const LINUX_WNOWAIT: u32 = lin_wait::WNOWAIT as u32;

/// Translate the options word of a FreeBSD `wait4(2)`.
///
/// It used to go through untouched, and past the two lowest bits the two
/// systems disagree: FreeBSD's `WCONTINUED` (4) is Linux's `WEXITED`, which
/// `wait4` refuses, so a FreeBSD shell asking to hear about resumed jobs
/// got `EINVAL`; and FreeBSD's `WNOWAIT` (8) is Linux's `WCONTINUED`, so a
/// program asking to look without reaping reaped.
pub fn wait_options_to_linux(bsd: i32) -> LxResult<i32> {
    sift(bsd, WAIT_MAP, WAIT_IGNORED, 0)
}

/// FreeBSD `madvise(2)` advice in Linux's numbering.
///
/// It used to go through untouched, and the two tables only agree up to 4.
/// FreeBSD's `MADV_FREE` is 5, which Linux does not have, so every purge
/// jemalloc (FreeBSD's `malloc`) made was `EINVAL`. Worse, FreeBSD's
/// `MADV_NOCORE` is 8, which is Linux's `MADV_FREE`: a program that asked for
/// its key material to stay out of core dumps (libsodium's `sodium_mlock`
/// does exactly this) was telling this kernel it could throw the pages away,
/// and it did, so the keys read back as zeros.
///
/// FreeBSD's `MADV_DONTNEED` is a paging hint that keeps the contents, not
/// Linux's, which empties the pages, so it becomes `MADV_NORMAL`: a hint not
/// taken loses nothing, a page emptied loses the program's data. `NOSYNC`,
/// `AUTOSYNC` and `PROTECT` have no Linux peer and no effect a program can
/// see, so they are accepted as hints too.
pub fn madvise_to_linux(bsd: usize) -> LxResult<usize> {
    Ok(match bsd {
        madv::MADV_NORMAL => lin_madv::MADV_NORMAL,
        madv::MADV_RANDOM => lin_madv::MADV_RANDOM,
        madv::MADV_SEQUENTIAL => lin_madv::MADV_SEQUENTIAL,
        madv::MADV_WILLNEED => lin_madv::MADV_WILLNEED,
        madv::MADV_DONTNEED => lin_madv::MADV_NORMAL,
        madv::MADV_FREE => lin_madv::MADV_FREE,
        madv::MADV_NOSYNC | madv::MADV_AUTOSYNC | madv::MADV_PROTECT => lin_madv::MADV_NORMAL,
        madv::MADV_NOCORE => lin_madv::MADV_DONTDUMP,
        madv::MADV_CORE => lin_madv::MADV_DODUMP,
        _ => return Err(LxError::EINVAL),
    })
}

/// FreeBSD `msync(2)` flags in Linux's spelling.
///
/// FreeBSD's `MS_SYNC` is `0` (`sys/sys/mman.h`): the flush is synchronous
/// whenever `MS_ASYNC` is clear, which is how `kern_msync` reads the word
/// (`vm_map_sync(.., syncio = (flags & MS_ASYNC) == 0, ..)`). Linux's
/// `MS_SYNC` is the bit `4`, and a Linux word of 0 asks for no writeback at
/// all. So the translation adds `MS_SYNC` itself when `MS_ASYNC` is absent:
/// passed through as 0, every `msync(addr, len, MS_SYNC)` from a FreeBSD
/// database or mail spool answered success and left the data in memory.
/// `MS_ASYNC` together with `MS_INVALIDATE` is `kern_msync`'s own `EINVAL`.
/// `MS_ASYNC` and `MS_INVALIDATE` have the same numbers on both systems.
pub fn msync_flags_to_linux(bsd: i32) -> LxResult<i32> {
    const KNOWN: i32 = msync::MS_ASYNC | msync::MS_INVALIDATE | msync::MS_SYNC;
    if bsd & !KNOWN != 0 {
        // Not a flag on FreeBSD (Linux's 4 and Darwin's 0x10 among them).
        return Err(LxError::EINVAL);
    }
    if bsd & (msync::MS_ASYNC | msync::MS_INVALIDATE) == msync::MS_ASYNC | msync::MS_INVALIDATE {
        return Err(LxError::EINVAL);
    }
    let mut out = 0;
    if bsd & msync::MS_INVALIDATE != 0 {
        out |= lin_msync::MS_INVALIDATE;
    }
    out |= if bsd & msync::MS_ASYNC != 0 {
        lin_msync::MS_ASYNC
    } else {
        lin_msync::MS_SYNC
    };
    Ok(out)
}

/// A FreeBSD `getrlimit(2)`/`setrlimit(2)` resource in Linux's numbering.
///
/// It used to go through untouched, and the two tables part ways at 6:
/// FreeBSD's `RLIMIT_NOFILE` is 8, which is Linux's `RLIMIT_MEMLOCK`, so
/// `sysconf(_SC_OPEN_MAX)` (FreeBSD's libc asks `getrlimit` for it) came
/// back as the locked-memory limit, and a daemon that raises its own
/// descriptor limit at startup was raising how much memory it may pin. And
/// FreeBSD's `RLIMIT_NPROC` is 7, Linux's `RLIMIT_NOFILE`: a program
/// lowering how many processes it may fork was lowering how many files it
/// may open, with itself as the first casualty.
///
/// The resources FreeBSD has and Linux does not (socket buffer bytes,
/// pseudo-terminals, swap, kqueues, umtx keys) are refused rather than
/// answered with some other limit's numbers.
pub fn rlimit_to_linux(bsd: usize) -> LxResult<usize> {
    Ok(match bsd {
        rlimit::RLIMIT_CPU => lin_rlimit::RLIMIT_CPU,
        rlimit::RLIMIT_FSIZE => lin_rlimit::RLIMIT_FSIZE,
        rlimit::RLIMIT_DATA => lin_rlimit::RLIMIT_DATA,
        rlimit::RLIMIT_STACK => lin_rlimit::RLIMIT_STACK,
        rlimit::RLIMIT_CORE => lin_rlimit::RLIMIT_CORE,
        rlimit::RLIMIT_RSS => lin_rlimit::RLIMIT_RSS,
        rlimit::RLIMIT_MEMLOCK => lin_rlimit::RLIMIT_MEMLOCK,
        rlimit::RLIMIT_NPROC => lin_rlimit::RLIMIT_NPROC,
        rlimit::RLIMIT_NOFILE => lin_rlimit::RLIMIT_NOFILE,
        rlimit::RLIMIT_VMEM => lin_rlimit::RLIMIT_AS,
        rlimit::RLIMIT_SBSIZE
        | rlimit::RLIMIT_NPTS
        | rlimit::RLIMIT_SWAP
        | rlimit::RLIMIT_KQUEUES
        | rlimit::RLIMIT_UMTXP => return Err(LxError::EOPNOTSUPP),
        _ => return Err(LxError::EINVAL),
    })
}

/// A FreeBSD signal number in Linux's numbering, for `kill(2)`.
///
/// It used to go through untouched, and the two tables agree only on the
/// old Unix signals. The ones that moved are the ones programs send on
/// purpose: FreeBSD's `SIGCONT` is 19, which is Linux's `SIGSTOP`, so a
/// FreeBSD program resuming a child was stopping it; its `SIGSTOP` is 17,
/// Linux's `SIGCHLD`, which the child ignored; its `SIGUSR1` is 30, Linux's
/// `SIGPWR`, whose default disposition is to terminate, so a `kill -USR1`
/// meant to reload a configuration killed the daemon; and its `SIGCHLD` is
/// 20, Linux's `SIGTSTP`.
///
/// Zero (a permission probe) passes as zero. The named signals with no
/// Linux peer (`SIGEMT`, `SIGINFO`, `SIGTHR`, `SIGLIBRT`) are refused.
///
/// The real-time signals are counted from each kernel's `SIGRTMIN`:
/// FreeBSD's is 65 (`sys/sys/signal.h`, up to `SIGRTMAX` 126), Linux's 32
/// (up to `_NSIG` 64), so FreeBSD 65..=97 is Linux 32..=64. They used to be
/// `EINVAL` as "past the end", but FreeBSD's `sys_kill` refuses only a
/// number past `_SIG_MAXSIG` (128): a POSIX-timer or libthr-based program
/// sending `SIGRTMIN + n` was refused a signal both systems have. A number
/// FreeBSD takes and Linux has no room for (34..=64, 98..=128) is
/// `EOPNOTSUPP`, understood and not doable; past 128 it is `kill(2)`'s own
/// `EINVAL`.
pub fn signal_to_linux(bsd: usize) -> LxResult<usize> {
    /// FreeBSD `SIGRTMIN` and `_SIG_MAXSIG`; Linux's kernel `SIGRTMIN` and
    /// `_NSIG`.
    const BSD_RTMIN: usize = 65;
    const BSD_MAXSIG: usize = 128;
    const LIN_RTMIN: usize = 32;
    const LIN_NSIG: usize = 64;
    Ok(match bsd {
        BSD_RTMIN..=BSD_MAXSIG if bsd - BSD_RTMIN + LIN_RTMIN <= LIN_NSIG => {
            bsd - BSD_RTMIN + LIN_RTMIN
        }
        34..=BSD_MAXSIG => return Err(LxError::EOPNOTSUPP),
        0..=6 | 8 | 9 | 11 | 13..=15 | 21 | 22 | 24..=28 => bsd,
        sig::SIGBUS => 7,
        sig::SIGSYS => 31,
        sig::SIGURG => 23,
        sig::SIGSTOP => 19,
        sig::SIGTSTP => 20,
        sig::SIGCONT => 18,
        sig::SIGCHLD => 17,
        sig::SIGIO => 29,
        sig::SIGUSR1 => 10,
        sig::SIGUSR2 => 12,
        sig::SIGEMT | sig::SIGINFO | sig::SIGTHR | sig::SIGLIBRT => return Err(LxError::EINVAL),
        _ => return Err(LxError::EINVAL),
    })
}

/// A Linux signal number in FreeBSD's numbering: the inverse of
/// [`signal_to_linux`], for what the kernel reports rather than what the
/// program sends. `None` for the two Linux signals FreeBSD lacks
/// (`SIGSTKFLT`, `SIGPWR`). The real-time ones, 32..=64, are FreeBSD's
/// 65..=97.
pub fn signal_from_linux(lin: usize) -> Option<usize> {
    Some(match lin {
        32..=64 => lin - 32 + 65,
        0..=6 | 8 | 9 | 11 | 13..=15 | 21 | 22 | 24..=28 => lin,
        7 => sig::SIGBUS,
        31 => sig::SIGSYS,
        23 => sig::SIGURG,
        19 => sig::SIGSTOP,
        20 => sig::SIGTSTP,
        18 => sig::SIGCONT,
        17 => sig::SIGCHLD,
        29 => sig::SIGIO,
        10 => sig::SIGUSR1,
        12 => sig::SIGUSR2,
        _ => return None,
    })
}

/// The `wait(2)` status word `sys_wait4` wrote, with its signal number in
/// FreeBSD's numbering.
///
/// The two systems encode the word mostly the same way (`sys/wait.h` is
/// older than either): low seven bits zero is an exit with the code in the
/// second byte, `0x7f` is a stop with the signal in the second byte, and
/// anything else is a death by the signal in the low seven bits, with `0x80`
/// for a core dump. Only the signal NUMBER inside it is Linux's, so a
/// FreeBSD parent whose child died of `SIGUSR1` read `WTERMSIG` as 10, its
/// `SIGBUS`, and one whose child was stopped read `WSTOPSIG` 19 as
/// `SIGCONT`. A number FreeBSD lacks is left as it is.
///
/// The continue is where they part: Linux writes `0xffff`, FreeBSD the bare
/// `SIGCONT` (`WIFCONTINUED(x) (x == 0x13)`; `kern_wait6` stores
/// `*status = SIGCONT`). Handed `0xffff`, a FreeBSD shell's macros see
/// `WIFSTOPPED` with `WSTOPSIG` 255, and its job table marks the resumed
/// job stopped.
pub fn wait_status_to_freebsd(status: i32) -> i32 {
    const CONTINUED: i32 = 0xffff;
    const STOPPED: i32 = 0x7f;
    const CORE: i32 = 0x80;
    if status == CONTINUED {
        return sig::SIGCONT as i32;
    }
    let low = status & 0x7f;
    if low == 0 {
        return status; // exited
    }
    if low == STOPPED {
        let signal = ((status >> 8) & 0xff) as usize;
        return match signal_from_linux(signal) {
            Some(bsd) => ((bsd as i32) << 8) | STOPPED,
            None => status,
        };
    }
    match signal_from_linux(low as usize) {
        Some(bsd) => (status & CORE) | bsd as i32,
        None => status,
    }
}

/// A FreeBSD `clockid_t` as the Linux `clockid_t` that `sys_clock_*` reads.
///
/// The two tables agree only on `CLOCK_REALTIME` (`sys/sys/_clock_id.h` vs
/// `include/uapi/linux/time.h`): FreeBSD `CLOCK_MONOTONIC` is 4 where Linux
/// uses 1, the CPU-time clocks are renumbered, and FreeBSD's `CLOCK_VIRTUAL`
/// (1) and `CLOCK_PROF` (2), the process's user time and its user plus
/// system time, are Linux's `CLOCK_MONOTONIC` and `CLOCK_PROCESS_CPUTIME_ID`
/// by number: a FreeBSD program timing itself with `CLOCK_VIRTUAL` read
/// the uptime. They are Linux's own CPU clocks of the calling process,
/// `MAKE_PROCESS_CPUCLOCK(0, CPUCLOCK_VIRT | PROF)`, which are negative ids
/// (`~0 << 3 | kind`). A number FreeBSD does not define (3, 6, 16 and up) is
/// `EINVAL`, as its `clock_gettime` answers, rather than whatever Linux
/// clock happens to sit at that number.
pub fn clockid_to_linux(bsd: usize) -> LxResult<usize> {
    /// `MAKE_PROCESS_CPUCLOCK(0, kind)`, read from the register as an `int`.
    const fn own_process_cpuclock(kind: i32) -> usize {
        ((!0i32 << 3) | kind) as u32 as usize
    }
    const CPUCLOCK_PROF: i32 = 0;
    const CPUCLOCK_VIRT: i32 = 1;
    Ok(match bsd {
        // REALTIME and its _PRECISE(9)/_FAST(10)/SECOND(13) variants.
        0 | 9 | 10 | 13 => 0,
        // MONOTONIC(4) and the UPTIME(5,7,8) / MONOTONIC_PRECISE(11)/_FAST(12) family.
        4 | 5 | 7 | 8 | 11 | 12 => 1,
        1 => own_process_cpuclock(CPUCLOCK_VIRT), // CLOCK_VIRTUAL
        2 => own_process_cpuclock(CPUCLOCK_PROF), // CLOCK_PROF
        15 => 2,                                  // PROCESS_CPUTIME_ID
        14 => 3,                                  // THREAD_CPUTIME_ID
        _ => return Err(LxError::EINVAL),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::MmapFlags;
    use linux_object::fs::OpenFlags;

    // ---- access mode and the bits with a peer ---------------------------

    #[test]
    fn access_mode_is_preserved() {
        assert_eq!(open_flags_to_linux(oflags::O_RDONLY).unwrap() & 3, 0);
        assert_eq!(open_flags_to_linux(oflags::O_WRONLY).unwrap() & 3, 1);
        assert_eq!(open_flags_to_linux(oflags::O_RDWR).unwrap() & 3, 2);
    }

    #[test]
    fn a_mode_of_three_is_not_a_mode() {
        assert_eq!(open_flags_to_linux(oflags::O_ACCMODE), Err(LxError::EINVAL));
    }

    #[test]
    fn create_flags_land_on_the_right_linux_bits() {
        // FreeBSD O_CREAT|O_TRUNC|O_WRONLY -> Linux O_CREAT|O_TRUNC|O_WRONLY.
        let bsd = oflags::O_WRONLY | oflags::O_CREAT | oflags::O_TRUNC;
        let lin = open_flags_to_linux(bsd).unwrap();
        assert_eq!(lin & 3, 1);
        assert_ne!(lin & lin_oflags::O_CREAT, 0);
        assert_ne!(lin & lin_oflags::O_TRUNC, 0);
        // And it must NOT accidentally set the raw FreeBSD bit positions.
        assert_eq!(lin & lin_oflags::O_NONBLOCK, 0);
    }

    #[test]
    fn cloexec_is_remapped_not_passed_through() {
        // FreeBSD O_CLOEXEC is 0x0010_0000; Linux is 0x0008_0000. A pass-through
        // would leave CLOEXEC unset on the Linux side.
        let lin = open_flags_to_linux(oflags::O_CLOEXEC).unwrap();
        assert_eq!(lin, lin_oflags::O_CLOEXEC);
    }

    /// FreeBSD has one flag for "data and metadata", and it is the one a
    /// database or a mail spool opens with. Linux's is two bits.
    #[test]
    fn the_strong_sync_stays_the_strong_one() {
        let lin = open_flags_to_linux(oflags::O_FSYNC).unwrap();
        assert_eq!(lin & lin_oflags::O_SYNC, lin_oflags::O_SYNC);
        // O_SYNC contains O_DSYNC, so the weak one must not be all there is.
        assert_ne!(lin, lin_oflags::O_DSYNC);
        // And the weak one on its own stays weak.
        let weak = open_flags_to_linux(oflags::O_DSYNC).unwrap();
        assert_eq!(weak, lin_oflags::O_DSYNC);
    }

    /// `O_ASYNC` asks for SIGIO on the descriptor. It was being dropped, so
    /// the signal simply never arrived.
    #[test]
    fn async_and_the_rest_of_the_low_word_are_translated() {
        assert_eq!(
            open_flags_to_linux(oflags::O_ASYNC).unwrap(),
            lin_oflags::O_ASYNC
        );
        assert_eq!(
            open_flags_to_linux(oflags::O_NOCTTY).unwrap(),
            lin_oflags::O_NOCTTY
        );
        assert_eq!(
            open_flags_to_linux(oflags::O_DIRECT).unwrap(),
            lin_oflags::O_DIRECT
        );
    }

    // ---- the three piles -------------------------------------------------

    /// A promise this kernel cannot keep is an error, not a silence.
    #[test]
    fn a_lock_taken_by_the_open_is_refused() {
        assert_eq!(
            open_flags_to_linux(oflags::O_RDWR | oflags::O_EXLOCK),
            Err(LxError::EOPNOTSUPP)
        );
        assert_eq!(
            open_flags_to_linux(oflags::O_RDONLY | oflags::O_SHLOCK),
            Err(LxError::EOPNOTSUPP)
        );
    }

    #[test]
    fn a_sandbox_is_never_dropped_in_silence() {
        assert_eq!(
            open_flags_to_linux(oflags::O_RDONLY | oflags::O_RESOLVE_BENEATH),
            Err(LxError::EOPNOTSUPP)
        );
        assert_eq!(
            at_flags_to_linux(oflags::AT_RESOLVE_BENEATH),
            Err(LxError::EOPNOTSUPP)
        );
    }

    #[test]
    fn every_open_flag_freebsd_defines_gets_an_answer() {
        // Not a table: the point is that no bit falls off the end.
        const ALL: &[(i32, &str)] = &[
            (oflags::O_NONBLOCK, "O_NONBLOCK"),
            (oflags::O_APPEND, "O_APPEND"),
            (oflags::O_SHLOCK, "O_SHLOCK"),
            (oflags::O_EXLOCK, "O_EXLOCK"),
            (oflags::O_ASYNC, "O_ASYNC"),
            (oflags::O_FSYNC, "O_FSYNC"),
            (oflags::O_NOFOLLOW, "O_NOFOLLOW"),
            (oflags::O_CREAT, "O_CREAT"),
            (oflags::O_TRUNC, "O_TRUNC"),
            (oflags::O_EXCL, "O_EXCL"),
            (oflags::O_NOCTTY, "O_NOCTTY"),
            (oflags::O_DIRECT, "O_DIRECT"),
            (oflags::O_DIRECTORY, "O_DIRECTORY"),
            (oflags::O_EXEC, "O_EXEC"),
            (oflags::O_TTY_INIT, "O_TTY_INIT"),
            (oflags::O_CLOEXEC, "O_CLOEXEC"),
            (oflags::O_VERIFY, "O_VERIFY"),
            (oflags::O_PATH, "O_PATH"),
            (oflags::O_RESOLVE_BENEATH, "O_RESOLVE_BENEATH"),
            (oflags::O_DSYNC, "O_DSYNC"),
            (oflags::O_EMPTY_PATH, "O_EMPTY_PATH"),
            (oflags::O_NAMEDATTR, "O_NAMEDATTR"),
            (oflags::O_CLOFORK, "O_CLOFORK"),
        ];
        for &(bit, name) in ALL {
            // Translated, ignored or EOPNOTSUPP -- but never EINVAL, which is
            // this module saying it has never heard of the bit.
            assert_ne!(
                open_flags_to_linux(bit),
                Err(LxError::EINVAL),
                "{} is a flag FreeBSD defines",
                name
            );
        }
    }

    #[test]
    fn a_bit_that_is_not_a_flag_anywhere_is_einval() {
        // 0x1000 and 0x2000 are unassigned in FreeBSD's fcntl.h.
        assert_eq!(open_flags_to_linux(0x1000), Err(LxError::EINVAL));
        assert_eq!(open_flags_to_linux(1 << 30), Err(LxError::EINVAL));
    }

    #[test]
    fn a_hint_nobody_can_miss_is_dropped_without_an_error() {
        assert_eq!(open_flags_to_linux(oflags::O_TTY_INIT), Ok(0));
        let lin = mmap_flags_to_linux(mman::MAP_PRIVATE | mman::MAP_NOCORE).unwrap();
        assert_eq!(lin, lin_mman::MAP_PRIVATE);
    }

    // ---- *at -------------------------------------------------------------

    #[test]
    fn at_nofollow_moves_from_0x200_to_0x100() {
        assert_eq!(
            at_flags_to_linux(oflags::AT_SYMLINK_NOFOLLOW).unwrap(),
            lin_oflags::AT_SYMLINK_NOFOLLOW
        );
        // AT_SYMLINK_FOLLOW happens to share 0x400 on both.
        assert_eq!(
            at_flags_to_linux(oflags::AT_SYMLINK_FOLLOW).unwrap(),
            lin_oflags::AT_SYMLINK_FOLLOW
        );
    }

    /// Linux reuses 0x200 for both, so the two FreeBSD bits meet there. It is
    /// safe only because no call takes both of them.
    #[test]
    fn eaccess_and_removedir_meet_on_one_linux_bit() {
        assert_eq!(
            at_flags_to_linux(oflags::AT_EACCESS).unwrap(),
            at_flags_to_linux(oflags::AT_REMOVEDIR).unwrap()
        );
        assert_eq!(
            at_flags_to_linux(oflags::AT_EACCESS).unwrap(),
            lin_oflags::AT_EACCESS
        );
    }

    #[test]
    fn at_empty_path_is_translated_not_dropped() {
        assert_eq!(
            at_flags_to_linux(oflags::AT_EMPTY_PATH).unwrap(),
            lin_oflags::AT_EMPTY_PATH
        );
    }

    // ---- mmap ------------------------------------------------------------

    #[test]
    fn mmap_anon_moves_from_0x1000_to_0x20() {
        let lin = mmap_flags_to_linux(mman::MAP_PRIVATE | mman::MAP_ANON).unwrap();
        assert_ne!(lin & lin_mman::MAP_PRIVATE, 0);
        assert_ne!(lin & lin_mman::MAP_ANONYMOUS, 0);
        assert_eq!(lin & !(lin_mman::MAP_PRIVATE | lin_mman::MAP_ANONYMOUS), 0);
    }

    /// The headline. FreeBSD says "this address or fail" with two flags where
    /// Linux says it with one, and the one was being dropped: the mapping
    /// landed anyway, over whatever was already there, and `mmap` said yes.
    #[test]
    fn this_address_or_nothing_survives_the_translation() {
        let bsd = mman::MAP_PRIVATE | mman::MAP_ANON | mman::MAP_FIXED | mman::MAP_EXCL;
        let lin = mmap_flags_to_linux(bsd).unwrap();
        assert_ne!(lin & lin_mman::MAP_FIXED_NOREPLACE, 0);
        assert_ne!(lin & lin_mman::MAP_FIXED, 0);
        // Without MAP_EXCL it is the ordinary "put it here, replacing".
        let plain = mmap_flags_to_linux(bsd & !mman::MAP_EXCL).unwrap();
        assert_eq!(plain & lin_mman::MAP_FIXED_NOREPLACE, 0);
    }

    #[test]
    fn excl_without_fixed_is_an_error_here_as_it_is_there() {
        let bsd = mman::MAP_PRIVATE | mman::MAP_ANON | mman::MAP_EXCL;
        assert_eq!(mmap_flags_to_linux(bsd), Err(LxError::EINVAL));
    }

    /// The call libthr makes for every thread stack: `MAP_STACK` alone, with
    /// no backing flag, because on FreeBSD it carries anonymous and private
    /// with it.
    #[test]
    fn a_stack_brings_its_backing_with_it() {
        let lin = mmap_flags_to_linux(mman::MAP_STACK).unwrap();
        assert_ne!(lin & lin_mman::MAP_PRIVATE, 0, "a stack is private");
        assert_ne!(lin & lin_mman::MAP_ANONYMOUS, 0, "a stack has no file");
    }

    #[test]
    fn a_mapping_with_no_backing_or_with_both_is_refused() {
        assert_eq!(mmap_flags_to_linux(mman::MAP_ANON), Err(LxError::EINVAL));
        assert_eq!(
            mmap_flags_to_linux(mman::MAP_SHARED | mman::MAP_PRIVATE),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn a_guard_page_is_refused_rather_than_handed_back_as_memory() {
        assert_eq!(
            mmap_flags_to_linux(mman::MAP_PRIVATE | mman::MAP_ANON | mman::MAP_GUARD),
            Err(LxError::EOPNOTSUPP)
        );
        assert_eq!(
            mmap_flags_to_linux(mman::MAP_PRIVATE | mman::MAP_ANON | mman::MAP_32BIT),
            Err(LxError::EOPNOTSUPP)
        );
    }

    /// `MAP_ALIGNED(n)` is a number, not a flag. `kern_mmap` refuses with
    /// `EINVAL` an `n` below `PAGE_SHIFT` or at least the bits of a pointer
    /// (`align >> MAP_ALIGNMENT_SHIFT < PAGE_SHIFT || >= sizeof(void *) *
    /// NBBY`), `MAP_ALIGNED_SUPER` (1) aside. A page is free, since every
    /// mapping starts on one; anything larger is a request.
    #[test]
    fn a_page_alignment_is_free_a_smaller_one_einval_and_a_bigger_one_a_request() {
        let base = mman::MAP_PRIVATE | mman::MAP_ANON;
        let aligned = |n: i32| base | (n << mman::MAP_ALIGNMENT_SHIFT);
        for n in 2..PAGE_SHIFT {
            assert_eq!(
                mmap_flags_to_linux(aligned(n)),
                Err(LxError::EINVAL),
                "MAP_ALIGNED({})",
                n
            );
        }
        assert!(mmap_flags_to_linux(aligned(PAGE_SHIFT)).is_ok());
        // MAP_ALIGNED_SUPER is MAP_ALIGNED(1) and the manual calls it a hint.
        assert!(mmap_flags_to_linux(aligned(1)).is_ok());
        // 2 MiB and 1 GiB are real requests.
        assert_eq!(mmap_flags_to_linux(aligned(21)), Err(LxError::EOPNOTSUPP));
        assert_eq!(mmap_flags_to_linux(aligned(30)), Err(LxError::EOPNOTSUPP));
        assert_eq!(mmap_flags_to_linux(aligned(63)), Err(LxError::EOPNOTSUPP));
        // No alignment wider than a pointer, including the top half of the
        // byte, which an `i32` would read as negative.
        for n in [64, 127, 128, 255] {
            assert_eq!(
                mmap_flags_to_linux(aligned(n)),
                Err(LxError::EINVAL),
                "MAP_ALIGNED({})",
                n
            );
        }
    }

    // ---- the bits actually reach the kernel ------------------------------

    /// A translation onto a bit the kernel's own parse throws away is the
    /// same silent drop, one layer down. `OpenFlags::from_bits_truncate` is
    /// where an untranslated `O_PATH` used to disappear.
    #[test]
    fn every_open_bit_this_module_produces_survives_openflags() {
        let mut produced = 0usize;
        for &(from, _) in OPEN_MAP {
            produced |= open_flags_to_linux(from).unwrap() as usize;
        }
        // O_RDWR is in the low two bits and passes through untouched.
        produced |= oflags::O_RDWR as usize;
        let kept = OpenFlags::from_bits_truncate(produced).bits();
        assert_eq!(
            kept,
            produced,
            "OpenFlags drops {:#o} of the {:#o} this module produces",
            produced & !kept,
            produced
        );
    }

    #[test]
    fn every_mmap_bit_this_module_produces_survives_mmapflags() {
        // Read the targets straight off the table: a single row on its own
        // would trip the backing check before it got here.
        let mut produced = lin_mman::MAP_FIXED_NOREPLACE as usize;
        for &(_, to) in MMAP_MAP {
            produced |= to as usize;
        }
        let kept = MmapFlags::from_bits_truncate(produced).bits();
        assert_eq!(
            kept,
            produced,
            "MmapFlags drops {:#x} of the {:#x} this module produces",
            produced & !kept,
            produced
        );
    }

    #[test]
    fn setfl_puts_nonblock_and_append_on_linux_bits() {
        assert_eq!(
            setfl_flags_to_linux(oflags::O_NONBLOCK),
            lin_oflags::O_NONBLOCK
        );
        assert_eq!(setfl_flags_to_linux(oflags::O_APPEND), lin_oflags::O_APPEND);
        assert_eq!(setfl_flags_to_linux(oflags::O_FSYNC), lin_oflags::O_SYNC);
        // Bits `F_SETFL` does not change are dropped, not refused.
        assert_eq!(setfl_flags_to_linux(oflags::O_CREAT | oflags::O_RDWR), 0);
    }

    #[test]
    fn getfl_reads_back_in_freebsd_spelling() {
        let lin = lin_oflags::O_RDWR | lin_oflags::O_NONBLOCK | lin_oflags::O_APPEND;
        assert_eq!(
            open_flags_from_linux(lin),
            oflags::O_RDWR | oflags::O_NONBLOCK | oflags::O_APPEND
        );
        assert_eq!(open_flags_from_linux(lin_oflags::O_SYNC), oflags::O_FSYNC);
        assert_eq!(open_flags_from_linux(lin_oflags::O_DSYNC), oflags::O_DSYNC);
        // A Linux bit FreeBSD's headers cannot name is not handed over.
        assert_eq!(
            open_flags_from_linux(lin_oflags::O_CLOEXEC | lin_oflags::O_WRONLY),
            oflags::O_WRONLY
        );
        // And the pair are inverses over the status flags.
        let bsd = oflags::O_NONBLOCK | oflags::O_ASYNC | oflags::O_DIRECT;
        assert_eq!(open_flags_from_linux(setfl_flags_to_linux(bsd)), bsd);
    }

    #[test]
    fn fcntl_commands_land_on_their_linux_numbers() {
        let lin = |cmd, arg| Fcntl::Linux { cmd, arg };
        assert_eq!(fcntl_to_linux(fcntl::F_GETFD, 0), Ok(lin(1, 0)));
        assert_eq!(
            fcntl_to_linux(fcntl::F_DUPFD_CLOEXEC, 10),
            Ok(lin(lin_fcntl::F_DUPFD_CLOEXEC, 10))
        );
        assert_eq!(
            fcntl_to_linux(fcntl::F_GETOWN, 0),
            Ok(lin(lin_fcntl::F_GETOWN, 0))
        );
        assert_eq!(
            fcntl_to_linux(fcntl::F_SETFL, oflags::O_NONBLOCK as usize),
            Ok(lin(lin_fcntl::F_SETFL, lin_oflags::O_NONBLOCK as usize))
        );
        assert_eq!(
            fcntl_to_linux(fcntl::F_DUP2FD, 7),
            Ok(Fcntl::Dup2 {
                target: 7,
                cloexec: false
            })
        );
        assert_eq!(
            fcntl_to_linux(fcntl::F_DUP2FD_CLOEXEC, 7),
            Ok(Fcntl::Dup2 {
                target: 7,
                cloexec: true
            })
        );
        // Record locks and anything unknown are EINVAL, as FreeBSD answers
        // for a command it does not have.
        assert_eq!(fcntl_to_linux(fcntl::F_SETLK, 0), Err(LxError::EINVAL));
        assert_eq!(fcntl_to_linux(99, 0), Err(LxError::EINVAL));
    }

    #[test]
    fn wait_options_move_to_their_linux_bits() {
        assert_eq!(wait_options_to_linux(0), Ok(0));
        assert_eq!(
            wait_options_to_linux(wait::WNOHANG | wait::WUNTRACED),
            Ok(lin_wait::WNOHANG | lin_wait::WUNTRACED)
        );
        assert_eq!(
            wait_options_to_linux(wait::WCONTINUED),
            Ok(lin_wait::WCONTINUED)
        );
        assert_eq!(wait_options_to_linux(wait::WNOWAIT), Ok(lin_wait::WNOWAIT));
        // The default interests are accepted and add nothing.
        assert_eq!(wait_options_to_linux(wait::WEXITED | wait::WTRAPPED), Ok(0));
        assert_eq!(
            wait_options_to_linux(wait::WLINUXCLONE),
            Ok(lin_wait::WCLONE)
        );
        assert_eq!(wait_options_to_linux(0x40), Err(LxError::EINVAL));
    }
}

/// `madvise(2)` and `msync(2)`, which used to hand their numbers through.
#[cfg(test)]
mod advice_tests {
    use super::*;

    #[test]
    fn the_advice_the_two_systems_agree_on_passes_unchanged() {
        for n in [0, 1, 2, 3] {
            assert_eq!(madvise_to_linux(n), Ok(n));
        }
    }

    #[test]
    fn freebsd_madv_free_is_linux_madv_free_not_an_unknown_five() {
        assert_eq!(madvise_to_linux(madv::MADV_FREE), Ok(lin_madv::MADV_FREE));
        assert_eq!(lin_madv::MADV_FREE, 8);
    }

    #[test]
    fn keeping_pages_out_of_a_core_dump_does_not_throw_them_away() {
        // FreeBSD's 8 is Linux's MADV_FREE; passed through it discarded the
        // very pages the program wanted kept private.
        assert_eq!(
            madvise_to_linux(madv::MADV_NOCORE),
            Ok(lin_madv::MADV_DONTDUMP)
        );
        assert_ne!(madvise_to_linux(madv::MADV_NOCORE), Ok(lin_madv::MADV_FREE));
        assert_eq!(madvise_to_linux(madv::MADV_CORE), Ok(lin_madv::MADV_DODUMP));
    }

    #[test]
    fn freebsd_dontneed_keeps_the_contents_so_it_is_a_hint_here() {
        assert_eq!(
            madvise_to_linux(madv::MADV_DONTNEED),
            Ok(lin_madv::MADV_NORMAL)
        );
        assert_ne!(
            madvise_to_linux(madv::MADV_DONTNEED),
            Ok(lin_madv::MADV_DONTNEED)
        );
    }

    #[test]
    fn the_hints_without_a_linux_peer_are_accepted_and_the_rest_refused() {
        for n in [madv::MADV_NOSYNC, madv::MADV_AUTOSYNC, madv::MADV_PROTECT] {
            assert_eq!(madvise_to_linux(n), Ok(lin_madv::MADV_NORMAL));
        }
        for n in [11, 16, 17, 100, usize::MAX] {
            assert_eq!(madvise_to_linux(n), Err(LxError::EINVAL), "advice {}", n);
        }
    }

    /// FreeBSD's `MS_SYNC` is no bit at all (`sys/sys/mman.h`: `MS_SYNC
    /// 0x0000`, `MS_ASYNC 0x0001`, `MS_INVALIDATE 0x0002`): a word without
    /// `MS_ASYNC` is a synchronous flush, and `kern_msync` hands
    /// `vm_map_sync` `syncio = (flags & MS_ASYNC) == 0`. Linux spells the
    /// same request with a bit (4), and a word of 0 is its no-sync call, so
    /// a FreeBSD `msync(addr, len, MS_SYNC)` passed through as 0 wrote
    /// nothing back and answered success.
    #[test]
    fn a_word_without_ms_async_is_a_synchronous_flush() {
        assert_eq!(msync::MS_SYNC, 0);
        assert_eq!(lin_msync::MS_SYNC, 4);
        assert_eq!(msync_flags_to_linux(msync::MS_SYNC), Ok(lin_msync::MS_SYNC));
        assert_eq!(
            msync_flags_to_linux(msync::MS_SYNC | msync::MS_INVALIDATE),
            Ok(lin_msync::MS_SYNC | lin_msync::MS_INVALIDATE)
        );
        assert_eq!(
            msync_flags_to_linux(msync::MS_ASYNC),
            Ok(lin_msync::MS_ASYNC)
        );
    }

    /// `kern_msync`: `(flags & (MS_ASYNC | MS_INVALIDATE)) == (MS_ASYNC |
    /// MS_INVALIDATE)` is `EINVAL`.
    #[test]
    fn ms_async_with_ms_invalidate_is_einval() {
        assert_eq!(
            msync_flags_to_linux(msync::MS_ASYNC | msync::MS_INVALIDATE),
            Err(LxError::EINVAL)
        );
    }

    #[test]
    fn a_bit_that_is_no_msync_flag_anywhere_is_einval() {
        // Linux's own MS_SYNC bit is not a FreeBSD flag, and neither is
        // Darwin's `MS_SYNC` (0x10).
        assert_eq!(msync_flags_to_linux(4), Err(LxError::EINVAL));
        assert_eq!(msync_flags_to_linux(0x10), Err(LxError::EINVAL));
        assert_eq!(msync_flags_to_linux(0x100), Err(LxError::EINVAL));
    }
}

/// `getrlimit`/`setrlimit` resources and `kill` signal numbers, which used
/// to hand their numbers through.
#[cfg(test)]
mod number_tests {
    use super::*;

    #[test]
    fn the_first_six_resources_are_the_same_on_both_systems() {
        for n in 0..=5 {
            assert_eq!(rlimit_to_linux(n), Ok(n));
        }
    }

    #[test]
    fn the_open_files_limit_is_not_the_locked_memory_limit() {
        assert_eq!(
            rlimit_to_linux(rlimit::RLIMIT_NOFILE),
            Ok(lin_rlimit::RLIMIT_NOFILE)
        );
        assert_ne!(
            rlimit_to_linux(rlimit::RLIMIT_NOFILE),
            Ok(lin_rlimit::RLIMIT_MEMLOCK)
        );
        assert_eq!(
            rlimit_to_linux(rlimit::RLIMIT_NPROC),
            Ok(lin_rlimit::RLIMIT_NPROC)
        );
        assert_eq!(
            rlimit_to_linux(rlimit::RLIMIT_MEMLOCK),
            Ok(lin_rlimit::RLIMIT_MEMLOCK)
        );
        assert_eq!(
            rlimit_to_linux(rlimit::RLIMIT_VMEM),
            Ok(lin_rlimit::RLIMIT_AS)
        );
    }

    #[test]
    fn a_resource_linux_does_not_have_is_refused_not_answered_with_another() {
        for n in [
            rlimit::RLIMIT_SBSIZE,
            rlimit::RLIMIT_NPTS,
            rlimit::RLIMIT_SWAP,
            rlimit::RLIMIT_KQUEUES,
            rlimit::RLIMIT_UMTXP,
        ] {
            assert_eq!(
                rlimit_to_linux(n),
                Err(LxError::EOPNOTSUPP),
                "resource {}",
                n
            );
        }
        assert_eq!(rlimit_to_linux(15), Err(LxError::EINVAL));
        assert_eq!(rlimit_to_linux(usize::MAX), Err(LxError::EINVAL));
    }

    #[test]
    fn the_old_unix_signals_keep_their_numbers() {
        for n in [
            0, 1, 2, 3, 4, 5, 6, 8, 9, 11, 13, 14, 15, 21, 22, 24, 25, 26, 27, 28,
        ] {
            assert_eq!(signal_to_linux(n), Ok(n), "signal {}", n);
        }
    }

    #[test]
    fn continuing_a_child_does_not_stop_it_and_stopping_it_is_not_ignored() {
        // Linux: SIGCONT 18, SIGSTOP 19, SIGCHLD 17, SIGTSTP 20.
        assert_eq!(signal_to_linux(sig::SIGCONT), Ok(18));
        assert_eq!(signal_to_linux(sig::SIGSTOP), Ok(19));
        assert_eq!(signal_to_linux(sig::SIGTSTP), Ok(20));
        assert_eq!(signal_to_linux(sig::SIGCHLD), Ok(17));
    }

    #[test]
    fn usr1_is_not_pwr_and_the_rest_of_the_moved_ones_land_on_their_names() {
        // Linux: SIGUSR1 10, SIGUSR2 12, SIGBUS 7, SIGSYS 31, SIGURG 23, SIGIO 29.
        assert_eq!(signal_to_linux(sig::SIGUSR1), Ok(10));
        assert_eq!(signal_to_linux(sig::SIGUSR2), Ok(12));
        assert_eq!(signal_to_linux(sig::SIGBUS), Ok(7));
        assert_eq!(signal_to_linux(sig::SIGSYS), Ok(31));
        assert_eq!(signal_to_linux(sig::SIGURG), Ok(23));
        assert_eq!(signal_to_linux(sig::SIGIO), Ok(29));
    }

    #[test]
    fn every_freebsd_signal_with_a_peer_lands_on_a_distinct_linux_one() {
        let mut seen = alloc::collections::BTreeSet::new();
        for n in 1..=33 {
            if let Ok(lin) = signal_to_linux(n) {
                assert!((1..=31).contains(&lin), "{} -> {}", n, lin);
                assert!(seen.insert(lin), "{} lands on {} twice", n, lin);
            }
        }
        // Linux's 1..=31 minus SIGSTKFLT (16) and SIGPWR (30), which FreeBSD lacks.
        assert_eq!(seen.len(), 29);
        assert!(!seen.contains(&16) && !seen.contains(&30));
    }

    #[test]
    fn a_named_signal_linux_does_not_have_is_einval() {
        for n in [sig::SIGEMT, sig::SIGINFO, sig::SIGTHR, sig::SIGLIBRT] {
            assert_eq!(signal_to_linux(n), Err(LxError::EINVAL), "signal {}", n);
        }
    }

    /// FreeBSD's real-time signals are `SIGRTMIN` 65 to `SIGRTMAX` 126, and
    /// `sys_kill` refuses only a number past `_SIG_MAXSIG` (128). Linux's
    /// kernel `SIGRTMIN` is 32 and its `SIGRTMAX` 64, so the first 33 of
    /// FreeBSD's land on Linux's 33 one for one, counted from each side's
    /// `SIGRTMIN`.
    #[test]
    fn a_real_time_signal_lands_on_linuxs_counted_from_sigrtmin() {
        assert_eq!(signal_to_linux(65), Ok(32));
        assert_eq!(signal_to_linux(66), Ok(33));
        assert_eq!(signal_to_linux(65 + 32), Ok(64));
        for n in 65..=97 {
            let lin = signal_to_linux(n).unwrap();
            assert_eq!(signal_from_linux(lin), Some(n), "{} -> {} -> back", n, lin);
        }
    }

    /// A number up to `_SIG_MAXSIG` is a signal FreeBSD's `kill` takes, so
    /// one with no Linux peer is understood and not doable here
    /// (`EOPNOTSUPP`); only a number past 128 is `kill(2)`'s own `EINVAL`.
    #[test]
    fn a_valid_number_without_a_peer_is_eopnotsupp_and_past_128_is_einval() {
        for n in [34, 64, 98, 126, 127, 128] {
            assert_eq!(signal_to_linux(n), Err(LxError::EOPNOTSUPP), "signal {}", n);
        }
        for n in [129, 1000, usize::MAX] {
            assert_eq!(signal_to_linux(n), Err(LxError::EINVAL), "signal {}", n);
        }
    }
}

/// What `wait4` reports, in FreeBSD's signal numbers.
#[cfg(test)]
mod wait_status_tests {
    use super::*;

    #[test]
    fn from_linux_undoes_to_linux_for_every_signal_with_a_peer() {
        for bsd in 1..=128 {
            if let Ok(lin) = signal_to_linux(bsd) {
                assert_eq!(signal_from_linux(lin), Some(bsd), "{} -> {} -> ?", bsd, lin);
            }
        }
        // And the two Linux signals FreeBSD lacks come back as nothing, as
        // does a number past Linux's last.
        assert_eq!(signal_from_linux(16), None);
        assert_eq!(signal_from_linux(30), None);
        assert_eq!(signal_from_linux(65), None);
    }

    #[test]
    fn an_exit_is_left_alone() {
        assert_eq!(wait_status_to_freebsd(0), 0);
        assert_eq!(wait_status_to_freebsd(1 << 8), 1 << 8);
        assert_eq!(wait_status_to_freebsd(255 << 8), 255 << 8);
    }

    /// Linux reports a continue as `0xffff`; FreeBSD as the bare `SIGCONT`,
    /// `0x13` (`sys/sys/wait.h`: `WIFCONTINUED(x) (x == 0x13)`, and
    /// `kern_wait6` stores `*status = SIGCONT`). Read with FreeBSD's macros,
    /// `0xffff` is `WIFSTOPPED` with `WSTOPSIG` 255.
    #[test]
    fn a_continue_is_freebsds_bare_sigcont() {
        assert_eq!(sig::SIGCONT, 0x13);
        assert_eq!(wait_status_to_freebsd(0xffff), 0x13);
    }

    #[test]
    fn a_child_killed_by_usr1_says_usr1_not_bus() {
        // Linux SIGUSR1 is 10, which is FreeBSD's SIGBUS; FreeBSD SIGUSR1 is 30.
        assert_eq!(wait_status_to_freebsd(10), 30);
        // The core-dump bit rides along.
        assert_eq!(wait_status_to_freebsd(10 | 0x80), 30 | 0x80);
        // The old Unix signals are the same number on both.
        assert_eq!(wait_status_to_freebsd(15), 15);
        assert_eq!(wait_status_to_freebsd(9), 9);
    }

    #[test]
    fn a_stopped_child_says_stop_not_cont() {
        // Linux SIGSTOP 19 is FreeBSD's SIGCONT; FreeBSD SIGSTOP is 17.
        assert_eq!(wait_status_to_freebsd((19 << 8) | 0x7f), (17 << 8) | 0x7f);
        assert_eq!(wait_status_to_freebsd((20 << 8) | 0x7f), (18 << 8) | 0x7f);
        // SIGTTIN is 21 on both.
        assert_eq!(wait_status_to_freebsd((21 << 8) | 0x7f), (21 << 8) | 0x7f);
    }

    #[test]
    fn a_signal_freebsd_lacks_keeps_its_linux_number() {
        assert_eq!(wait_status_to_freebsd(30), 30);
        assert_eq!(wait_status_to_freebsd((30 << 8) | 0x7f), (30 << 8) | 0x7f);
    }
}

/// The FreeBSD clock ids, which passed through by number where they had
/// no entry.
#[cfg(test)]
mod clockid_tests {
    use super::*;
    use linux_object::time::{clock_gettime_source, ClockSource, CpuClockKind, CpuClockOwner};

    #[test]
    fn the_wall_and_monotonic_families_map_to_realtime_and_monotonic() {
        for bsd in [0, 9, 10, 13] {
            assert_eq!(clockid_to_linux(bsd), Ok(0), "{}", bsd);
        }
        for bsd in [4, 5, 7, 8, 11, 12] {
            assert_eq!(clockid_to_linux(bsd), Ok(1), "{}", bsd);
        }
        assert_eq!(clockid_to_linux(15), Ok(2)); // PROCESS_CPUTIME_ID
        assert_eq!(clockid_to_linux(14), Ok(3)); // THREAD_CPUTIME_ID
    }

    /// `CLOCK_VIRTUAL` is the process's user time and `CLOCK_PROF` its user
    /// plus system time. They used to reach `sys_clock_gettime` as 1 and 2:
    /// the uptime, and (once that clock could be read) the scheduler's count.
    #[test]
    fn virtual_and_prof_are_the_callers_own_cpu_clocks() {
        let virt = clockid_to_linux(1).unwrap();
        let prof = clockid_to_linux(2).unwrap();
        assert_eq!(
            virt as u32 as i32, -7,
            "MAKE_PROCESS_CPUCLOCK(0, CPUCLOCK_VIRT)"
        );
        assert_eq!(
            prof as u32 as i32, -8,
            "MAKE_PROCESS_CPUCLOCK(0, CPUCLOCK_PROF)"
        );
        for (id, kind) in [(virt, CpuClockKind::Virt), (prof, CpuClockKind::Prof)] {
            match clock_gettime_source(id) {
                Ok(ClockSource::Cpu(cpu)) => {
                    assert_eq!(cpu.owner, CpuClockOwner::Process(0));
                    assert_eq!(cpu.kind, kind);
                }
                other => panic!("{:#x} reads {:?}", id, other),
            }
        }
    }

    /// The holes in FreeBSD's table (3 and 6) and everything past its end
    /// are `EINVAL`, not the Linux clock that shares the number: 3 was
    /// `CLOCK_THREAD_CPUTIME_ID` and 6 `CLOCK_MONOTONIC_COARSE`.
    #[test]
    fn a_number_freebsd_does_not_define_is_einval() {
        for bsd in [3, 6, 16, 17, 99, usize::MAX] {
            assert_eq!(clockid_to_linux(bsd), Err(LxError::EINVAL), "{}", bsd);
        }
    }
}

#[cfg(test)]
mod benches {
    //! What a FreeBSD binary pays at the ABI boundary. Every one of its
    //! syscalls goes through here twice: a flag word or two translated on the
    //! way in, and the result re-encoded on the way out.
    //!
    //! `sift` looked like the shape to watch: it walks the whole map on every
    //! call -- thirteen entries for `open` -- and rebuilds `known` out of the
    //! map as it goes although `known` is the same value every time. So the
    //! rows come in map-size order: `msync` (two entries when this was
    //! measured; now two tests and no map), `wait` (three),
    //! `at` (four), `mmap` (nine), `open` (thirteen), and the slope across
    //! them is the answer.
    //!
    //! It is **0.17 ns per map entry** (1.48 ns at two entries, 3.35 at
    //! thirteen), which is the maps being `const`: the loop is unrolled at
    //! compile time and the loop-invariant `known` folded into a constant, so
    //! there is nothing for a hand-written `const` per map to remove. The
    //! worry was wrong, and the rows are what say so.
    //!
    //! Compare every row against `crate::benches::the_second_floor_control`
    //! before reading a cost into it: a row near 6.5 ns is this harness's
    //! second floor, not a decision that costs 6.5 nanoseconds.

    use super::*;
    use test::{black_box, Bencher};

    /// What a libc `open(path, O_RDWR | O_CREAT | O_CLOEXEC, mode)` carries:
    /// an access mode and three bits that all have Linux peers, so the sift
    /// walks the map and finds three of thirteen.
    #[bench]
    fn open_flags_of_an_ordinary_open(b: &mut Bencher) {
        let word = oflags::O_RDWR | oflags::O_CREAT | oflags::O_CLOEXEC;
        b.iter(|| black_box(open_flags_to_linux(black_box(word))));
    }

    /// `O_RDONLY` alone: no bits in the map at all, so this row is the walk
    /// over thirteen entries that finds nothing. Against the row above, the
    /// difference is what matching costs; against the smaller maps below,
    /// the difference is the walk itself.
    #[bench]
    fn open_flags_of_a_bare_rdonly(b: &mut Bencher) {
        b.iter(|| black_box(open_flags_to_linux(black_box(oflags::O_RDONLY))));
    }

    /// `O_EXLOCK`: understood and not doable here, which must be
    /// `EOPNOTSUPP` and not a silent success -- a program that asked for a
    /// lock and did not get it writes over another writer without ever
    /// finding out. The refusal is tested after the whole map is walked.
    #[bench]
    fn open_flags_refused(b: &mut Bencher) {
        let word = oflags::O_RDWR | oflags::O_EXLOCK;
        b.iter(|| black_box(open_flags_to_linux(black_box(word))));
    }

    /// A bit that is not a flag on either system: `EINVAL`, and also only
    /// after the walk.
    #[bench]
    fn open_flags_unknown_bit(b: &mut Bencher) {
        b.iter(|| black_box(open_flags_to_linux(black_box(1 << 30))));
    }

    /// The same sift over a nine-entry map.
    #[bench]
    fn mmap_flags_of_an_anonymous_private_mapping(b: &mut Bencher) {
        let word = mman::MAP_PRIVATE | mman::MAP_ANON;
        b.iter(|| black_box(mmap_flags_to_linux(black_box(word))));
    }

    /// Over a four-entry map: the `*at` calls' `AT_` word.
    #[bench]
    fn at_flags_of_symlink_nofollow(b: &mut Bencher) {
        b.iter(|| black_box(at_flags_to_linux(black_box(oflags::AT_SYMLINK_NOFOLLOW))));
    }

    /// Over a three-entry map.
    #[bench]
    fn wait_options_of_wnohang(b: &mut Bencher) {
        b.iter(|| black_box(wait_options_to_linux(black_box(wait::WNOHANG))));
    }

    /// Two tests and no map: the closest thing to the fixed cost the sifts
    /// add their entries to.
    #[bench]
    fn msync_flags_of_ms_sync(b: &mut Bencher) {
        b.iter(|| black_box(msync_flags_to_linux(black_box(msync::MS_SYNC))));
    }

    /// `F_SETFL`'s word, which has no refusals and so no `Result`: the sift
    /// without its two tests.
    #[bench]
    fn setfl_flags(b: &mut Bencher) {
        b.iter(|| black_box(setfl_flags_to_linux(black_box(oflags::O_NONBLOCK))));
    }

    /// The way back out: a Linux flag word as FreeBSD's `F_GETFL` reports it.
    #[bench]
    fn open_flags_back_to_freebsd(b: &mut Bencher) {
        b.iter(|| black_box(open_flags_from_linux(black_box(2 | 0o2000))));
    }

    /// `fcntl`'s command, which is a match and not a sift.
    #[bench]
    fn fcntl_command(b: &mut Bencher) {
        b.iter(|| black_box(fcntl_to_linux(black_box(3), black_box(0))))
    }

    /// Signal numbers both ways. FreeBSD and Linux agree up to 15 and then
    /// do not, so these are the calls every `kill`, `sigaction` and delivery
    /// to a FreeBSD process goes through.
    #[bench]
    fn signal_to_linux_of_sigusr1(b: &mut Bencher) {
        b.iter(|| black_box(signal_to_linux(black_box(30))));
    }

    #[bench]
    fn signal_from_linux_of_sigusr1(b: &mut Bencher) {
        b.iter(|| black_box(signal_from_linux(black_box(10))));
    }

    /// `wait4`'s status word, re-encoded: the signal number inside it has to
    /// be translated too, so this is not a pass-through.
    #[bench]
    fn wait_status_of_a_signalled_child(b: &mut Bencher) {
        b.iter(|| black_box(wait_status_to_freebsd(black_box(9))));
    }

    #[bench]
    fn wait_status_of_a_clean_exit(b: &mut Bencher) {
        b.iter(|| black_box(wait_status_to_freebsd(black_box(0))));
    }

    #[bench]
    fn madvise_advice(b: &mut Bencher) {
        b.iter(|| black_box(madvise_to_linux(black_box(1))));
    }

    #[bench]
    fn rlimit_resource(b: &mut Bencher) {
        b.iter(|| black_box(rlimit_to_linux(black_box(0))));
    }

    #[bench]
    fn clockid(b: &mut Bencher) {
        b.iter(|| black_box(clockid_to_linux(black_box(0))));
    }
}
