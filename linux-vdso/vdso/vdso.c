// Eclipse's Linux-compatible vDSO: the userspace half of `clock_gettime`.
//
// Reading the clock is one of the most frequently issued operations any real
// program performs — every log line, every timeout, every animation frame — and
// on Eclipse it cost a full trap into the kernel: 8597 ns measured against
// Linux's 199 ns under identical emulation, a 43x gap and by a wide margin the
// largest one left. That gap is not closable by making the trap cheaper.
// Eclipse's trap is already about three times cheaper than Linux's; Linux simply
// does not take one. It maps a tiny shared library into every process and
// answers the call in userspace off the TSC.
//
// So does this. The kernel publishes the TSC scaling factor and the wall-clock
// offset into `_vdso_data` (which lives inside this image, so the kernel writes
// it once through the shared VM object and every process sees it), and the code
// below converts a `rdtsc` into a timespec without leaving ring 3.
//
// ## Contract with the C library
//
// musl finds this through `AT_SYSINFO_EHDR` in the aux vector and
// `__vdsosym("LINUX_2.6", "__vdso_clock_gettime")` (musl/src/internal/vdso.c).
// Two details of that lookup shape this file:
//
//  * It needs `DT_SYMTAB`, `DT_STRTAB` and one of `DT_HASH` / `DT_GNU_HASH`.
//  * It compares the version it asks for against `DT_VERDEF`, and skips the
//    comparison entirely when the image defines no versions (`if (!verdef)
//    versym = 0;`).
//
// That second shortcut is why this image shipped for a long time with no
// symbol-version script at all. It no longer does, and the reason is a reader
// that is not a C library: the Go runtime parses the vDSO itself, and
// `runtime.vdsoFindVersion` dereferences `info.verdef` without checking it for
// null — because on Linux a vDSO that parses at all defines `LINUX_2.6`.
// Against an image without one it read address 0x2 in `sysargs`, before any
// signal handler exists, so every Go program on Eclipse died with a bare
// "Segmentation fault" and no output at all. `vdso.lds` defines the version
// now, exactly as Linux's own `vdso.lds.S` does, and both readers are happy:
// Go matches it, and musl asks for precisely that name.
//
// And on the return path, musl treats any error except `-EINVAL` as "the vDSO
// could not answer" and falls through to the real syscall:
//
//      r = f(clk, ts);
//      if (!r) return r;
//      if (r == -EINVAL) return __syscall_ret(r);
//      /* Fall through on errors other than EINVAL. */
//
// glibc makes no such promise, and it is the C library of the Ubuntu rootfs.
// Its `clock_gettime` trusts the vDSO the way it may on Linux, whose vDSO
// issues the syscall itself for whatever it cannot answer:
//
//      r = INTERNAL_VSYSCALL_CALL (vdso_time64, 2, clock_id, tp);
//      if (r == 0) return 0;
//      return INLINE_SYSCALL_ERROR_RETURN_VALUE (-r);
//
// and its `time` and `gettimeofday` are IFUNCs bound straight to the symbols
// here, with no fallback of any kind. So a -ENOSYS returned from this file was
// not "ask the kernel" to a glibc program: it was `clock_gettime(
// CLOCK_BOOTTIME)` failing with ENOSYS, for every clock outside the five
// below, and every clock at all on a machine whose TSC is unusable. Firefox
// reads CLOCK_BOOTTIME for its process uptime and release-asserts on the
// answer the moment a tab turns audible (`ProcessUptimeMs().value()`), which
// is what closed it a second into every video.
//
// So this file does what Linux's does. Every path it cannot serve — the kernel
// having disabled it, a clock id it does not implement — makes the system call
// from here (`vdso_syscall`) and returns the kernel's own answer, errno and
// all. No reader has to know how to fall back; the worst outcome of a bug here
// is no speedup, never a wrong time.
//
// ## Position independence without a dynamic linker
//
// Nothing relocates this image after the kernel maps it, so it must contain no
// dynamic relocations at all. That is why everything here is `hidden` except
// the three entry points: hidden symbols are reached RIP-relative, while a
// default-visibility object like `_vdso_data` would be routed through a GOT
// slot that nobody would ever fill in. The build script rejects the image if
// any dynamic relocation survives, so this cannot regress quietly.
//
// Built freestanding: no libc, no relocations against anything external, and
// nothing that could call into libgcc (the 64x64->128 multiply and the
// divisions by 1e9 all compile to inline instructions on x86_64).

#define VDSO_EXPORT __attribute__((visibility("default")))

#include <stdint.h>

// Keep in sync with `linux_vdso::VdsoData` on the kernel side.
struct vdso_data {
    // Non-zero when the fields below are valid and usable. The kernel clears
    // it when the TSC is not a usable time source (not invariant, or its
    // frequency was never calibrated), and this file then declines every
    // request so the caller falls back to the syscall.
    volatile uint32_t enabled;
    // Non-zero when `__vdso_getcpu` may read IA32_TSC_AUX. Independent of
    // `enabled`, which vouches only for the clock.
    volatile uint32_t getcpu_enabled;
    // Monotonic nanoseconds = ((rdtsc() - tsc_base) * tsc_mult) >> 32. Same
    // fixed-point multiplier the kernel's own `timer_now` uses.
    volatile uint64_t tsc_mult;
    // Added to monotonic nanoseconds to obtain CLOCK_REALTIME.
    volatile uint64_t wall_off_ns;
    // The rdtsc() reading the kernel calls time zero for this boot, subtracted
    // before scaling. The TSC is not zero when the kernel takes over (firmware
    // ran first, and a warm reboot never resets it), so without this the clock
    // reports the time since the machine was last powered on -- 8.2 days on the
    // machine the bug was found on -- as uptime.
    volatile uint64_t tsc_base;
};

// No seqlock. Both payload fields are naturally-aligned 64-bit quantities, and
// on x86_64 an aligned 64-bit load cannot tear, so each is individually
// consistent. They are also independent of one another — reading a fresh
// `wall_off_ns` alongside a stale `tsc_mult` (or the reverse) yields a time that
// is correct for the instant it is read, which is all a clock owes its caller.
// The kernel writes them at boot and on `settimeofday`, i.e. essentially never.
__attribute__((section(".vdso_data"), aligned(64))) struct vdso_data _vdso_data;

// The ELF note Linux's own vDSO carries (`ELFNOTE(Linux, 0,
// LINUX_VERSION_CODE)` in `arch/x86/entry/vdso/vdso-note.S`): name "Linux",
// type 0, one word of `KERNEL_VERSION(a, b, c)`. glibc before 2.36 reads it in
// `_dl_discover_osversion` and only falls back to parsing `uname -r` when it
// is missing. `uname -r` here is Eclipse's own version ("0.9.0"), which those
// glibcs take for a kernel older than 3.2 and refuse with "FATAL: kernel too
// old": every program of Steam's runtime (glibc 2.31) died that way. The
// number is the Linux ABI this kernel implements (6.6, see
// `linux_object::uname`), not a version anyone reads.
#define VDSO_LINUX_ABI ((6u << 16) | (6u << 8) | 0u)
__attribute__((section(".note.Linux"), aligned(4), used)) static const struct {
    uint32_t namesz, descsz, type;
    char name[8];
    uint32_t desc;
} vdso_linux_note = {6, 4, 0, "Linux", VDSO_LINUX_ABI};

#define VDSO_CLOCK_REALTIME 0
#define VDSO_CLOCK_MONOTONIC 1
#define VDSO_CLOCK_MONOTONIC_RAW 4
#define VDSO_CLOCK_REALTIME_COARSE 5
#define VDSO_CLOCK_MONOTONIC_COARSE 6

// The calls this image stands in for, by x86_64 syscall number.
#define VDSO_NR_GETTIMEOFDAY 96
#define VDSO_NR_TIME 201
#define VDSO_NR_CLOCK_GETTIME 228
#define VDSO_NR_GETCPU 309

// The real system call, for whatever cannot be answered here. Returns what the
// kernel returned: 0 or a value, or a negative errno -- the same convention
// every entry point of this file already has. `syscall` clobbers rcx and r11.
static inline long vdso_syscall(long nr, long a0, long a1, long a2) {
    long ret;
    __asm__ __volatile__("syscall"
                         : "=a"(ret)
                         : "a"(nr), "D"(a0), "S"(a1), "d"(a2)
                         : "rcx", "r11", "memory");
    return ret;
}

struct vdso_timespec {
    long tv_sec;
    long tv_nsec;
};

struct vdso_timeval {
    long tv_sec;
    long tv_usec;
};

struct vdso_timezone {
    int tz_minuteswest;
    int tz_dsttime;
};

static inline uint64_t vdso_rdtsc(void) {
    uint32_t lo, hi;
    __asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
    return ((uint64_t)hi << 32) | (uint64_t)lo;
}

// ns = ((tsc - base) * mult) >> 32, in 128 bits — exactly what the kernel's
// `tsc_to_ns` does (`kernel_hal::common::tsc_cal::mono_ns`). The 64x64->128
// multiply is a single `mulq`; going through 64-bit arithmetic instead would
// overflow after about 71 days of uptime, which is the bug that shape was
// chosen to avoid in the first place. The subtraction saturates, so a reading
// below the base -- a sibling CPU a few cycles behind the one that latched it
// -- is zero rather than an enormous wrapped span.
static inline uint64_t vdso_tsc_to_ns(uint64_t tsc, uint64_t base, uint64_t mult) {
    uint64_t ticks = tsc > base ? tsc - base : 0;
    return (uint64_t)(((unsigned __int128)ticks * (unsigned __int128)mult) >> 32);
}

// Returns 0 and fills `ns`, or non-zero if this clock cannot be served here
// and the caller has to make the system call instead.
static inline int vdso_now_ns(int clk, uint64_t *ns) {
    struct vdso_data *d = &_vdso_data;
    if (!d->enabled)
        return 1;
    uint64_t mono = vdso_tsc_to_ns(vdso_rdtsc(), d->tsc_base, d->tsc_mult);
    switch (clk) {
    case VDSO_CLOCK_MONOTONIC:
    case VDSO_CLOCK_MONOTONIC_RAW:
    case VDSO_CLOCK_MONOTONIC_COARSE:
        *ns = mono;
        return 0;
    case VDSO_CLOCK_REALTIME:
    case VDSO_CLOCK_REALTIME_COARSE:
        *ns = mono + d->wall_off_ns;
        return 0;
    default:
        // Not an error: the kernel serves clocks this file does not
        // (CLOCK_BOOTTIME, the CPU-time clocks, CLOCK_TAI), and only the
        // kernel knows which numbers name no clock at all.
        return 1;
    }
}

VDSO_EXPORT int __vdso_clock_gettime(int clk, struct vdso_timespec *ts) {
    uint64_t ns;
    if (vdso_now_ns(clk, &ns))
        return (int)vdso_syscall(VDSO_NR_CLOCK_GETTIME, clk, (long)ts, 0);
    ts->tv_sec = (long)(ns / 1000000000ull);
    ts->tv_nsec = (long)(ns % 1000000000ull);
    return 0;
}

// `sched_getcpu()` cost a full trap here -- 13 us against Linux's 83 ns under
// the same emulator -- and its callers are allocators and thread pools sharding
// per CPU, so every one of those traps sits on a hot path. Linux answers it in
// userspace: the kernel writes each CPU's id into IA32_TSC_AUX and `rdtscp`
// hands that word back in ECX without leaving ring 3. The CPU is the low 12
// bits, the NUMA node above them (`kernel_hal::getcpu`).
//
// A machine without `rdtscp` -- or a kernel that could not encode some CPU's
// id -- keeps the trap: it is taken from here, like the clock's.
VDSO_EXPORT int __vdso_getcpu(unsigned *cpu, unsigned *node, void *unused) {
    if (!_vdso_data.getcpu_enabled)
        return (int)vdso_syscall(VDSO_NR_GETCPU, (long)cpu, (long)node, (long)unused);
    uint32_t aux;
    uint32_t lo, hi;
    __asm__ __volatile__("rdtscp" : "=a"(lo), "=d"(hi), "=c"(aux));
    (void)lo;
    (void)hi;
    if (cpu)
        *cpu = aux & 0xfffu;
    if (node)
        *node = aux >> 12;
    return 0;
}

// glibc-linked programs call this one directly. musl routes `gettimeofday`
// through `clock_gettime` and so is already covered, but the symbol costs a
// dozen instructions and makes the image useful to both.
VDSO_EXPORT int __vdso_gettimeofday(struct vdso_timeval *tv, struct vdso_timezone *tz) {
    if (tv) {
        uint64_t ns;
        if (vdso_now_ns(VDSO_CLOCK_REALTIME, &ns))
            return (int)vdso_syscall(VDSO_NR_GETTIMEOFDAY, (long)tv, (long)tz, 0);
        tv->tv_sec = (long)(ns / 1000000000ull);
        tv->tv_usec = (long)((ns % 1000000000ull) / 1000ull);
    }
    if (tz) {
        // Every kernel that still answers this returns UTC with no DST, and
        // callers that pass a non-NULL `tz` universally ignore the contents.
        tz->tz_minuteswest = 0;
        tz->tz_dsttime = 0;
    }
    return 0;
}

// `time(2)` — whole seconds of CLOCK_REALTIME. Returns the value, and on
// failure returns a negative errno, which the caller checks the same way.
VDSO_EXPORT long __vdso_time(long *t) {
    uint64_t ns;
    if (vdso_now_ns(VDSO_CLOCK_REALTIME, &ns))
        return vdso_syscall(VDSO_NR_TIME, (long)t, 0, 0);
    long secs = (long)(ns / 1000000000ull);
    if (t)
        *t = secs;
    return secs;
}
