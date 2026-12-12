// Eclipse OS: do a thread's x87, SSE and AVX registers survive the kernel?
//
// The kernel saves them when a thread comes in and, on the way out, loads
// them back only if the CPU is holding something else (see `FpOwner` in
// vendor/trapframe). Getting that wrong is silent: every call returns what it
// should and some other thread's numbers are in the registers. A compiler
// keeps anything in them -- a memcpy in flight, a loop counter, a double --
// so the symptom is corrupted data far from the cause.
//
// Each check loads a pattern of its own into xmm0-15 (the whole ymm where
// there is AVX; zmm0-31 and the opmask registers k0-7 where there is
// AVX-512), an x87 value and an MXCSR rounding mode, makes a system call from
// the same block of assembly, and compares what the registers hold
// afterwards:
//
//   * one thread alone, call after call (the kernel loads nothing);
//   * four processes, then four threads, yielding and sleeping (the kernel
//     must load each one's own every time, on whichever CPU);
//   * fork, where both sides come back with the parent's;
//   * a signal handler that dirties every register, every millisecond;
//   * twice as many threads as CPUs, each holding its registers through long
//     loops with no system call at all, so that only interrupts take it into
//     the kernel (how a matrix product, llama.cpp's, meets it). `FP_SPIN=N`
//     sets the turns of each loop (20000000).
//
// Every check is one Linux holds: `make linux` and run it there.
//
// x86_64 only. `fp-probe noavx` checks xmm alone on a CPU that has AVX, and
// `fp-probe noavx512` ymm alone on one that has AVX-512.
#define _GNU_SOURCE
#include <cpuid.h>
#include <stddef.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int have_avx, have_avx512;
// The registers a check loads and reads back. Laid out for the widest case,
// AVX-512: zmm0-31 (64 bytes each), then k0-7; the AVX and SSE paths use the
// low 32 or 16 bytes of the first 16.
struct regs {
    uint8_t v[32][64];
    uint64_t k[8];
    long double st0;
    uint32_t mxcsr;
};
#define OFF_K 2048
#define OFF_ST 2112
#define OFF_MX 2128
_Static_assert(offsetof(struct regs, k) == OFF_K, "k");
_Static_assert(offsetof(struct regs, st0) == OFF_ST, "st0");
_Static_assert(offsetof(struct regs, mxcsr) == OFF_MX, "mxcsr");
#define S_(x) #x
#define S(x) S_(x)
static void fill(struct regs *r, uint64_t seed) {
    for (int i = 0; i < 32; i++)
        for (int k = 0; k < 64; k++)
            r->v[i][k] = (uint8_t)(seed * 131 + i * 17 + k * 7 + (seed >> 8));
    for (int i = 0; i < 8; i++)
        r->k[i] = (seed * 0x9e3779b97f4a7c15ull) ^ ((uint64_t)i << 56) ^ (seed >> 3);
    r->st0 = (long double)seed * 1.25L + 0.5L;
    r->mxcsr = 0x1f80 | ((seed & 3) << 13);
}
// What happens between loading the registers and reading them back: system
// call `nr` with argument `a0` or, with `nr` < 0, `a0` turns of an empty loop
// in user mode, where only an interrupt (a timer, a reschedule) takes the
// thread into the kernel -- the way a long computation such as a matrix
// product meets it.
#define MIDDLE                                                                                       \
    "test %%rax, %%rax\n js 2f\n syscall\n jmp 3f\n"                                                 \
    "2: mov %%rdi, %%rcx\n 1: dec %%rcx\n jnz 1b\n xor %%eax, %%eax\n 3:\n"
// The AVX-512 one apart: the compiler takes zmm16-31 and k0-7 as clobbers
// only in a function built for AVX-512, and the rest of the probe must run on
// a CPU without it.
__attribute__((noinline, target("avx512f"))) static long across512(const struct regs *in, struct regs *out, long nr,
                                                                  long a0) {
    long ret;
#define LZ(n) "vmovdqu64 " S(n) "*64(%[i]), %%zmm" S(n) "\n"
#define SZ(n) "vmovdqu64 %%zmm" S(n) ", " S(n) "*64(%[o])\n"
#define LK(n) "kmovq " S(OFF_K) "+" S(n) "*8(%[i]), %%k" S(n) "\n"
#define SK(n) "kmovq %%k" S(n) ", " S(OFF_K) "+" S(n) "*8(%[o])\n"
        __asm__ volatile(
            LZ(0) LZ(1) LZ(2) LZ(3) LZ(4) LZ(5) LZ(6) LZ(7) LZ(8) LZ(9) LZ(10) LZ(11) LZ(12) LZ(13) LZ(14) LZ(15)
            LZ(16) LZ(17) LZ(18) LZ(19) LZ(20) LZ(21) LZ(22) LZ(23) LZ(24) LZ(25) LZ(26) LZ(27) LZ(28) LZ(29) LZ(30) LZ(31)
            LK(0) LK(1) LK(2) LK(3) LK(4) LK(5) LK(6) LK(7)
            "fldt " S(OFF_ST) "(%[i])\n ldmxcsr " S(OFF_MX) "(%[i])\n"
            MIDDLE
            SZ(0) SZ(1) SZ(2) SZ(3) SZ(4) SZ(5) SZ(6) SZ(7) SZ(8) SZ(9) SZ(10) SZ(11) SZ(12) SZ(13) SZ(14) SZ(15)
            SZ(16) SZ(17) SZ(18) SZ(19) SZ(20) SZ(21) SZ(22) SZ(23) SZ(24) SZ(25) SZ(26) SZ(27) SZ(28) SZ(29) SZ(30) SZ(31)
            SK(0) SK(1) SK(2) SK(3) SK(4) SK(5) SK(6) SK(7)
            "fstpt " S(OFF_ST) "(%[o])\n stmxcsr " S(OFF_MX) "(%[o])\n vzeroupper\n"
            "ldmxcsr %[dflt]\n"
            : "=a"(ret), "+D"(a0)
            : "a"(nr), [i] "r"(in), [o] "r"(out), [dflt] "m"((uint32_t){0x1f80})
            : "rcx", "r11", "memory", "cc", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8",
              "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15", "xmm16", "xmm17", "xmm18", "xmm19",
              "xmm20", "xmm21", "xmm22", "xmm23", "xmm24", "xmm25", "xmm26", "xmm27", "xmm28", "xmm29", "xmm30",
              "xmm31", "k0", "k1", "k2", "k3", "k4", "k5", "k6", "k7", "st");
    return ret;
}
// Load `in`, do the middle part, store what the registers hold into `out`.
// Returns the call's result.
__attribute__((noinline)) static long across(const struct regs *in, struct regs *out, long nr, long a0) {
    long ret;
    if (have_avx512) {
        ret = across512(in, out, nr, a0);
    } else if (have_avx) {
#define LY(n) "vmovdqu " S(n) "*64(%[i]), %%ymm" S(n) "\n"
#define SY(n) "vmovdqu %%ymm" S(n) ", " S(n) "*64(%[o])\n"
        __asm__ volatile(
            LY(0) LY(1) LY(2) LY(3) LY(4) LY(5) LY(6) LY(7) LY(8) LY(9) LY(10) LY(11) LY(12) LY(13) LY(14) LY(15)
            "fldt " S(OFF_ST) "(%[i])\n ldmxcsr " S(OFF_MX) "(%[i])\n"
            MIDDLE
            SY(0) SY(1) SY(2) SY(3) SY(4) SY(5) SY(6) SY(7) SY(8) SY(9) SY(10) SY(11) SY(12) SY(13) SY(14) SY(15)
            "fstpt " S(OFF_ST) "(%[o])\n stmxcsr " S(OFF_MX) "(%[o])\n vzeroupper\n"
            "ldmxcsr %[dflt]\n"
            : "=a"(ret), "+D"(a0)
            : "a"(nr), [i] "r"(in), [o] "r"(out), [dflt] "m"((uint32_t){0x1f80})
            : "rcx", "r11", "memory", "cc", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8",
              "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15", "st");
    } else {
#define LX(n) "movdqu " S(n) "*64(%[i]), %%xmm" S(n) "\n"
#define SX(n) "movdqu %%xmm" S(n) ", " S(n) "*64(%[o])\n"
        __asm__ volatile(
            LX(0) LX(1) LX(2) LX(3) LX(4) LX(5) LX(6) LX(7) LX(8) LX(9) LX(10) LX(11) LX(12) LX(13) LX(14) LX(15)
            "fldt " S(OFF_ST) "(%[i])\n ldmxcsr " S(OFF_MX) "(%[i])\n"
            MIDDLE
            SX(0) SX(1) SX(2) SX(3) SX(4) SX(5) SX(6) SX(7) SX(8) SX(9) SX(10) SX(11) SX(12) SX(13) SX(14) SX(15)
            "fstpt " S(OFF_ST) "(%[o])\n stmxcsr " S(OFF_MX) "(%[o])\n"
            "ldmxcsr %[dflt]\n"
            : "=a"(ret), "+D"(a0)
            : "a"(nr), [i] "r"(in), [o] "r"(out), [dflt] "m"((uint32_t){0x1f80})
            : "rcx", "r11", "memory", "cc", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8",
              "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15", "st");
    }
    return ret;
}
static int same(const struct regs *a, const struct regs *b) {
    int n = have_avx512 ? 32 : 16, w = have_avx512 ? 64 : have_avx ? 32 : 16;
    for (int i = 0; i < n; i++)
        if (memcmp(a->v[i], b->v[i], w))
            return 0;
    if (have_avx512 && memcmp(a->k, b->k, sizeof a->k))
        return 0;
    return a->st0 == b->st0 && (a->mxcsr & 0x6000) == (b->mxcsr & 0x6000);
}
static volatile sig_atomic_t alarms;
static void on_alarm(int s) {
    (void)s;
    // Dirty every register the interrupted code may have been holding.
    struct regs junk, out;
    fill(&junk, 0xdead0000 + alarms);
    across(&junk, &out, 39 /* getpid */, 0);
    alarms++;
}
static long worker(uint64_t seed, long rounds, int with_sleep) {
    struct regs in, out;
    long bad = 0;
    struct timespec ms = {0, 1000000};
    for (long k = 0; k < rounds; k++) {
        fill(&in, seed + k);
        if (with_sleep && k % 997 == 0)
            nanosleep(&ms, NULL);
        across(&in, &out, k % 4 == 3 ? 24 /* sched_yield */ : 110 /* getppid */, 0);
        if (!same(&in, &out))
            bad++;
    }
    return bad;
}
#define SPIN_ROUNDS 200
static long spin_iters = 20000000;
static void *spin_main(void *arg) {
    struct regs in, out;
    long bad = 0;
    for (int k = 0; k < SPIN_ROUNDS; k++) {
        fill(&in, (uint64_t)(uintptr_t)arg + k);
        across(&in, &out, -1, spin_iters);
        if (!same(&in, &out))
            bad++;
    }
    return (void *)bad;
}
static void *thread_main(void *arg) {
    return (void *)worker((uint64_t)(uintptr_t)arg, 20000, 1);
}
int main(int argc, char **argv) {
    unsigned a, b, c, d;
    __cpuid(1, a, b, c, d);
    have_avx = (c & (1u << 28)) && (c & (1u << 27));
    if (have_avx) {
        // AVX-512F in CPUID, and opmask + both zmm halves on in XCR0.
        unsigned xlo, xhi;
        __asm__ volatile("xgetbv" : "=a"(xlo), "=d"(xhi) : "c"(0));
        __cpuid_count(7, 0, a, b, c, d);
        have_avx512 = (b & (1u << 16)) && (xlo & 0xe6) == 0xe6;
    }
    if (argc > 1 && !strcmp(argv[1], "noavx"))
        have_avx = have_avx512 = 0;
    if (argc > 1 && !strcmp(argv[1], "noavx512"))
        have_avx512 = 0;
    long total = 0;
    if (getenv("FP_SPIN"))
        spin_iters = atol(getenv("FP_SPIN"));
    // 1. One thread alone: the registers come back from every call.
    long bad = worker(1000, 50000, 0);
    printf("fp-probe: alone, 50000 calls: %ld bad\n", bad);
    total += bad;
    // 2. Four processes taking turns.
    pid_t kids[4];
    for (int i = 0; i < 4; i++) {
        kids[i] = fork();
        if (kids[i] == 0)
            _exit(worker(5000 + i * 100000, 20000, 1) ? 1 : 0);
    }
    bad = 0;
    for (int i = 0; i < 4; i++) {
        int st;
        waitpid(kids[i], &st, 0);
        bad += !WIFEXITED(st) || WEXITSTATUS(st) != 0;
    }
    printf("fp-probe: four processes taking turns: %ld bad\n", bad);
    total += bad;
    // 3. Four threads of one process.
    pthread_t t[4];
    for (int i = 0; i < 4; i++)
        pthread_create(&t[i], NULL, thread_main, (void *)(uintptr_t)(900000 + i * 100000));
    bad = 0;
    for (int i = 0; i < 4; i++) {
        void *r;
        pthread_join(t[i], &r);
        bad += (long)r;
    }
    printf("fp-probe: four threads taking turns: %ld bad\n", bad);
    total += bad;
    // 4. fork: both sides come back with the registers the parent had.
    bad = 0;
    for (int k = 0; k < 200; k++) {
        struct regs in, out;
        fill(&in, 77000 + k);
        long pid = across(&in, &out, 57 /* fork */, 0);
        if (pid == 0)
            _exit(same(&in, &out) ? 0 : 1);
        int st;
        waitpid((pid_t)pid, &st, 0);
        bad += !same(&in, &out);
        bad += !WIFEXITED(st) || WEXITSTATUS(st) != 0;
    }
    printf("fp-probe: 200 forks, parent and child: %ld bad\n", bad);
    total += bad;
    // 5. A signal handler that dirties everything, every millisecond.
    signal(SIGALRM, on_alarm);
    struct itimerval it = {{0, 1000}, {0, 1000}};
    setitimer(ITIMER_REAL, &it, NULL);
    bad = worker(3000000, 50000, 0);
    it = (struct itimerval){{0, 0}, {0, 0}};
    setitimer(ITIMER_REAL, &it, NULL);
    printf("fp-probe: under %d signals whose handler dirties the registers: %ld bad\n", (int)alarms, bad);
    total += bad;
    // 6. More threads than CPUs, each holding its registers through long
    // loops with no system call: only interrupts take them into the kernel,
    // and the kernel moves them between CPUs as it likes.
    long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
    int nspin = ncpu < 2 ? 4 : (int)(ncpu * 2 > 64 ? 64 : ncpu * 2);
    pthread_t st[64];
    for (int i = 0; i < nspin; i++)
        pthread_create(&st[i], NULL, spin_main, (void *)(uintptr_t)(7000000 + i * 1000));
    bad = 0;
    for (int i = 0; i < nspin; i++) {
        void *r;
        pthread_join(st[i], &r);
        bad += (long)r;
    }
    printf("fp-probe: %d threads computing with no system call, %d rounds each: %ld bad\n", nspin, SPIN_ROUNDS, bad);
    total += bad;
    printf("fp-probe: %s (%s)\n", total ? "FAIL" : "all checks passed",
           have_avx512 ? "zmm + k" : have_avx ? "ymm" : "xmm");
    return total != 0;
}
