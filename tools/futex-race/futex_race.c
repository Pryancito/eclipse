// Futex-vs-munmap race test, PID 1 of a tiny SFS root.
//
// Worker threads loop over futex operations on a word in page P while a
// remapper thread munmaps / mmaps / mprotects P in a tight loop. A kernel that
// validates the word and then dereferences it without fault recovery halts
// with "[KERNEL PAGE FAULT] ... unresolved by the user vmar" when the page
// goes away between the check and the access. A kernel with an exception
// table must keep running, and every futex call must answer one of the
// errnos below.
//
// Run as PID 1 of a tiny SFS initramfs, at -smp 4 without -icount (the
// window is narrow); prints `SB ...` lines and powers off. -DSECS=n sets the
// run length. x86_64: gcc -O2 -static -pthread -o init futex_race.c.
// futex_race_rv.c is the same test for riscv64 without a libc.
#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/reboot.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#ifndef SECS
#define SECS 20
#endif
#define NWORK 3
#define PAGE ((char *)0x20000000)

static atomic_int stop;
static atomic_long remaps;
static long cnt[NWORK][8][140];  // [thread][op][errno]
static const char *opname[8] = {"WAIT", "WAIT0", "LOCK_PI", "UNLOCK_PI", "CMP_REQUEUE", "WAKE_OP", "TRYLOCK_PI", "WAKE"};

static long fx(void *uaddr, int op, int val, void *ts_or_val2, void *uaddr2, int val3) {
    long r = syscall(SYS_futex, uaddr, op, val, ts_or_val2, uaddr2, val3);
    return r < 0 ? -errno : r;
}

static void *remapper(void *a) {
    (void)a;
    unsigned k = 0;
    while (!atomic_load(&stop)) {
        switch (k++ % 4) {
        case 0:
            munmap(PAGE, 4096);
            break;
        case 1:
            mmap(PAGE, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
            break;
        case 2:
            mprotect(PAGE, 4096, PROT_NONE);
            break;
        case 3:
            if (mprotect(PAGE, 4096, PROT_READ | PROT_WRITE) == 0)
                *(volatile int *)PAGE = 0;  // populate (or fault: then SIGSEGV)
            break;
        }
        atomic_fetch_add(&remaps, 1);
    }
    return 0;
}

static void *worker(void *a) {
    long id = (long)a;
    int *w = (int *)PAGE;
    int *w2 = (int *)(PAGE + 64);
    struct timespec tiny = {0, 1000};
    unsigned k = 0;
    while (!atomic_load(&stop)) {
        int op = k++ % 8;
        long r;
        switch (op) {
        case 0: r = fx(w, FUTEX_WAIT_PRIVATE, 12345, &tiny, 0, 0); break;
        case 1: r = fx(w, FUTEX_WAIT_PRIVATE, 0, &tiny, 0, 0); break;
        case 2: r = fx(w, FUTEX_LOCK_PI_PRIVATE, 0, &tiny, 0, 0); break;  // absolute ts in the past
        case 3: r = fx(w, FUTEX_UNLOCK_PI_PRIVATE, 0, 0, 0, 0); break;
        case 4: r = fx(w, FUTEX_CMP_REQUEUE_PRIVATE, 1, (void *)1, w2, 0); break;
        case 5: r = fx(w, FUTEX_WAKE_OP_PRIVATE, 1, (void *)1, w2, FUTEX_OP(FUTEX_OP_ADD, 1, FUTEX_OP_CMP_GT, 0)); break;
        case 6: r = fx(w, FUTEX_TRYLOCK_PI_PRIVATE, 0, 0, 0, 0); break;
        default: r = fx(w, FUTEX_WAKE_PRIVATE, 1, 0, 0, 0); break;
        }
        int e = r < 0 ? (int)-r : 0;
        if (e >= 140) e = 139;
        cnt[id][op][e]++;
    }
    return 0;
}

int main(void) {
    mmap(PAGE, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);

    // Deterministic part first: a PROT_NONE word must be EFAULT, never a halt.
    mprotect(PAGE, 4096, PROT_NONE);
    printf("SB det WAIT on PROT_NONE: %ld\n", fx(PAGE, FUTEX_WAIT_PRIVATE, 0, 0, 0, 0));
    printf("SB det LOCK_PI on PROT_NONE: %ld\n", fx(PAGE, FUTEX_LOCK_PI_PRIVATE, 0, 0, 0, 0));
    mprotect(PAGE, 4096, PROT_READ);
    printf("SB det LOCK_PI on PROT_READ: %ld\n", fx(PAGE, FUTEX_LOCK_PI_PRIVATE, 0, 0, 0, 0));
    mprotect(PAGE, 4096, PROT_READ | PROT_WRITE);
    printf("SB det LOCK_PI on RW: %ld\n", fx(PAGE, FUTEX_LOCK_PI_PRIVATE, 0, 0, 0, 0));
    printf("SB det UNLOCK_PI on RW: %ld\n", fx(PAGE, FUTEX_UNLOCK_PI_PRIVATE, 0, 0, 0, 0));
    fflush(stdout);

    pthread_t rm, th[NWORK];
    pthread_create(&rm, 0, remapper, 0);
    for (long i = 0; i < NWORK; i++) pthread_create(&th[i], 0, worker, (void *)i);
    for (int s = 0; s < SECS; s++) {
        sleep(1);
        printf("SB t=%d remaps=%ld\n", s + 1, atomic_load(&remaps));
        fflush(stdout);
    }
    atomic_store(&stop, 1);
    pthread_join(rm, 0);
    for (int i = 0; i < NWORK; i++) pthread_join(th[i], 0);

    int bad = 0;
    long total = 0;
    for (int op = 0; op < 8; op++) {
        long sum[140] = {0};
        for (int i = 0; i < NWORK; i++)
            for (int e = 0; e < 140; e++) sum[e] += cnt[i][op][e];
        printf("SB %-11s", opname[op]);
        for (int e = 0; e < 140; e++) {
            if (!sum[e]) continue;
            total += sum[e];
            printf(" %s=%ld", e ? strerrorname_np(e) : "ok", sum[e]);
            switch (e) {
            case 0: case EAGAIN: case EFAULT: case ETIMEDOUT: case EPERM: case EDEADLK: case EINTR: case ESRCH: break;
            default: bad++;
            }
        }
        printf("\n");
    }
    printf("SB calls=%ld remaps=%ld\n", total, atomic_load(&remaps));
    printf("SB RACE %s\n", bad ? "FAIL (unexpected errno)" : "OK (kernel survived)");
    fflush(stdout);
    sync();
    reboot(RB_POWER_OFF);
    for (;;) pause();
}
