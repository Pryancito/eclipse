// Freestanding riscv64 version of ftest.c (no libc in this container for
// riscv): raw ecalls, threads via clone(CLONE_VM|CLONE_THREAD...).
// clang --target=riscv64-unknown-linux-gnu -march=rv64gc -O2 -ffreestanding
//   -fno-stack-protector -fno-pic -nostdlib -static -fuse-ld=lld
//   -Wl,--no-rosegment -o init futex_race_rv.c
typedef unsigned long ul;
#define SYS_write 64
#define SYS_mmap 222
#define SYS_munmap 215
#define SYS_mprotect 226
#define SYS_futex 98
#define SYS_clone 220
#define SYS_exit 93
#define SYS_nanosleep 101
#define SYS_reboot 142
#define SYS_sync 81
#define SYS_gettid 178

#ifndef SECS
#define SECS 20
#endif
#define NWORK 3
#define PAGE ((char *)0x20000000)

static long sc6(long n, long a, long b, long c, long d, long e, long f) {
    register long a0 __asm__("a0") = a;
    register long a1 __asm__("a1") = b;
    register long a2 __asm__("a2") = c;
    register long a3 __asm__("a3") = d;
    register long a4 __asm__("a4") = e;
    register long a5 __asm__("a5") = f;
    register long a7 __asm__("a7") = n;
    __asm__ volatile("ecall" : "+r"(a0) : "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5), "r"(a7) : "memory");
    return a0;
}
#define sc(n, a, b, c) sc6(n, (long)(a), (long)(b), (long)(c), 0, 0, 0)

static void spawn(void (*fn)(long), long arg, char *stack_top) {
    register long a0 __asm__("a0") = 0x00010000 | 0x00000100 | 0x00000200 | 0x00000400 | 0x00000800 | 0x00040000;
    register long a1 __asm__("a1") = (long)stack_top;
    register long a2 __asm__("a2") = 0;
    register long a3 __asm__("a3") = 0;
    register long a4 __asm__("a4") = 0;
    register long a5 __asm__("a5") = (long)fn;
    register long a6 __asm__("a6") = arg;
    register long a7 __asm__("a7") = SYS_clone;
    __asm__ volatile(
        "ecall\n"
        "bnez a0, 1f\n"
        "mv a0, a6\n"
        "jalr a5\n"
        "li a0, 0\n"
        "li a7, 93\n"
        "ecall\n"
        "1:\n"
        : "+r"(a0)
        : "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5), "r"(a6), "r"(a7)
        : "memory", "ra");
}

static void puts_(const char *s) {
    ul n = 0;
    while (s[n]) n++;
    sc(SYS_write, 1, s, n);
}
static void putn(long v) {
    char b[24];
    int i = 23;
    int neg = v < 0;
    if (neg) v = -v;
    b[i] = 0;
    do { b[--i] = '0' + v % 10; v /= 10; } while (v);
    if (neg) b[--i] = '-';
    puts_(b + i);
}

static volatile int stop;
static volatile long remaps;
static long cnt[NWORK][8][140];
static const char *opname[8] = {"WAIT", "WAIT0", "LOCK_PI", "UNLOCK_PI", "CMP_REQUEUE", "WAKE_OP", "TRYLOCK_PI", "WAKE"};
static volatile int done_threads;
static char stacks[NWORK + 1][65536] __attribute__((aligned(16)));

struct ts { long s, ns; };

static long fx(void *uaddr, int op, int val, void *ts, void *uaddr2, int val3) {
    return sc6(SYS_futex, (long)uaddr, op, val, (long)ts, (long)uaddr2, val3);
}

static void remapper(long a) {
    (void)a;
    unsigned k = 0;
    while (!stop) {
        switch (k++ % 4) {
        case 0: sc(SYS_munmap, PAGE, 4096, 0); break;
        case 1: sc6(SYS_mmap, (long)PAGE, 4096, 3, 0x22 | 0x10, -1, 0); break;
        case 2: sc(SYS_mprotect, PAGE, 4096, 0); break;
        case 3: if (sc(SYS_mprotect, PAGE, 4096, 3) == 0) *(volatile int *)PAGE = 0; break;
        }
        __atomic_fetch_add(&remaps, 1, __ATOMIC_SEQ_CST);
    }
    __atomic_fetch_add(&done_threads, 1, __ATOMIC_SEQ_CST);
}

#define FUTEX_PRIVATE 128
static void worker(long id) {
    int *w = (int *)PAGE;
    int *w2 = (int *)(PAGE + 64);
    struct ts tiny = {0, 1000};
    unsigned k = 0;
    while (!stop) {
        int op = k++ % 8;
        long r;
        switch (op) {
        case 0: r = fx(w, 0 | FUTEX_PRIVATE, 12345, &tiny, 0, 0); break;
        case 1: r = fx(w, 0 | FUTEX_PRIVATE, 0, &tiny, 0, 0); break;
        case 2: r = fx(w, 6 | FUTEX_PRIVATE, 0, &tiny, 0, 0); break;
        case 3: r = fx(w, 7 | FUTEX_PRIVATE, 0, 0, 0, 0); break;
        case 4: r = fx(w, 4 | FUTEX_PRIVATE, 1, (void *)1, w2, 0); break;
        case 5: r = fx(w, 5 | FUTEX_PRIVATE, 1, (void *)1, w2, (1 << 28) | (4 << 24) | (1 << 12)); break;
        case 6: r = fx(w, 8 | FUTEX_PRIVATE, 0, 0, 0, 0); break;
        default: r = fx(w, 1 | FUTEX_PRIVATE, 1, 0, 0, 0); break;
        }
        int e = r < 0 ? (int)-r : 0;
        if (e >= 140) e = 139;
        cnt[id][op][e]++;
    }
    __atomic_fetch_add(&done_threads, 1, __ATOMIC_SEQ_CST);
}

static void det(const char *what, long r) { puts_("SB det "); puts_(what); puts_(": "); putn(r); puts_("\n"); }

void _start_c(void) {
    sc6(SYS_mmap, (long)PAGE, 4096, 3, 0x22 | 0x10, -1, 0);
    sc(SYS_mprotect, PAGE, 4096, 0);
    det("WAIT on PROT_NONE", fx(PAGE, 0 | FUTEX_PRIVATE, 0, 0, 0, 0));
    det("LOCK_PI on PROT_NONE", fx(PAGE, 6 | FUTEX_PRIVATE, 0, 0, 0, 0));
    sc(SYS_mprotect, PAGE, 4096, 1);
    det("LOCK_PI on PROT_READ", fx(PAGE, 6 | FUTEX_PRIVATE, 0, 0, 0, 0));
    sc(SYS_mprotect, PAGE, 4096, 3);
    det("LOCK_PI on RW", fx(PAGE, 6 | FUTEX_PRIVATE, 0, 0, 0, 0));
    det("UNLOCK_PI on RW", fx(PAGE, 7 | FUTEX_PRIVATE, 0, 0, 0, 0));

    spawn(remapper, 0, stacks[0] + sizeof stacks[0]);
    for (long i = 0; i < NWORK; i++) spawn(worker, i, stacks[i + 1] + sizeof stacks[i + 1]);
    for (int s = 0; s < SECS; s++) {
        struct ts one = {1, 0};
        sc(SYS_nanosleep, &one, 0, 0);
        puts_("SB t="); putn(s + 1); puts_(" remaps="); putn(remaps); puts_("\n");
    }
    stop = 1;
    while (done_threads < NWORK + 1) {
        struct ts ms = {0, 1000000};
        sc(SYS_nanosleep, &ms, 0, 0);
    }
    int bad = 0;
    long total = 0;
    for (int op = 0; op < 8; op++) {
        puts_("SB "); puts_(opname[op]);
        for (int e = 0; e < 140; e++) {
            long sum = 0;
            for (int i = 0; i < NWORK; i++) sum += cnt[i][op][e];
            if (!sum) continue;
            total += sum;
            puts_(" e"); putn(e); puts_("="); putn(sum);
            switch (e) {
            case 0: case 11: case 14: case 110: case 1: case 35: case 4: case 3: break;
            default: bad++;
            }
        }
        puts_("\n");
    }
    puts_("SB calls="); putn(total); puts_(" remaps="); putn(remaps); puts_("\n");
    puts_(bad ? "SB RACE FAIL (unexpected errno)\n" : "SB RACE OK (kernel survived)\n");
    sc(SYS_sync, 0, 0, 0);
    sc6(SYS_reboot, 0xfee1dead, 672274793, 0x4321fedc, 0, 0, 0);
    for (;;) sc(SYS_exit, 0, 0, 0);
}

__asm__(".globl _start\n_start:\n  .option push\n  .option norelax\n  la gp, __global_pointer$\n  .option pop\n  andi sp, sp, -16\n  call _start_c\n");
