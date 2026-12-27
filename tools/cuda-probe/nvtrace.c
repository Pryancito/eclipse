// nvtrace: an LD_PRELOAD library that logs, with a timestamp and a thread
// id, every ioctl, poll, sleep and yield a CUDA program makes, for a system
// without ptrace (no strace). A test tool, so C.
//
//   cc -O2 -shared -fPIC -o /tmp/nvtrace.so tools/cuda-probe/nvtrace.c -ldl
//   NVTRACE=/tmp/nv.txt LD_PRELOAD=/tmp/nvtrace.so /tmp/cuda-probe -d
//
// NVIDIA escapes (ioctl type 'F') are decoded: the escape number, and for
// RM_CONTROL (0x2a) the control command, RM_ALLOC (0x2b) the class (and a
// memory class's attributes, before and after), RM_FREE (0x29) the object,
// VID_HEAP_CONTROL (0x4a) an allocation's attributes, ALLOC_MEMORY (0x27)
// and MAP_MEMORY (0x4e) their flags. nvidia-uvm ioctls show their number. Every
// call is logged twice, on entry ("> ") and on return ("< " with the
// result), so a call that never returns shows as an entry alone. cuda-probe's
// steps show as "step ..." lines.
//
// With NVTRACE_DATA=1 the parameters of every RM_CONTROL and RM_ALLOC follow
// the entry and the return, in hexadecimal ("data" lines, up to 4 KiB), and
// the first 64 bytes of a nvidia-uvm ioctl's: what the driver was asked and
// what it said, to set beside the same program's on Linux.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static int log_fd = -1;

static void say(const char *fmt, ...)
{
    if (log_fd == -2)
        return;
    if (log_fd == -1) {
        const char *path = getenv("NVTRACE");
        log_fd = open(path ? path : "/tmp/nvtrace.txt", O_WRONLY | O_CREAT | O_TRUNC | O_APPEND | O_CLOEXEC, 0644);
        if (log_fd < 0) {
            log_fd = -2;
            return;
        }
    }
    char line[256];
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    int n = snprintf(line, sizeof line, "%ld.%06ld %ld ", (long)t.tv_sec, t.tv_nsec / 1000, (long)syscall(SYS_gettid));
    va_list ap;
    va_start(ap, fmt);
    n += vsnprintf(line + n, sizeof line - n, fmt, ap);
    va_end(ap);
    if (n > (int)sizeof line - 2)
        n = sizeof line - 2;
    line[n++] = '\n';
    int saved = errno;
    syscall(SYS_write, log_fd, line, n);
    errno = saved;
}

// The real function behind `name`, looked up once.
#define REAL(name, ret, ...)                                                                                 \
    static ret (*real_##name)(__VA_ARGS__);                                                                  \
    if (!real_##name)                                                                                        \
        real_##name = (ret(*)(__VA_ARGS__))dlsym(RTLD_NEXT, #name);

// What an NVIDIA escape is about: the control command, the class, or the
// object, read from the start of its parameters.
static void escape_detail(unsigned nr, void *arg, char *out, size_t len)
{
    const uint32_t *p = arg;
    out[0] = 0;
    if (!p)
        return;
    switch (nr) {
    case 0x2a: // NVOS54: hClient, hObject, cmd
        snprintf(out, len, " ctrl %#x obj %#x", p[2], p[1]);
        break;
    case 0x2b: // NVOS21/64: hRoot, hObjectParent, hObjectNew, hClass
        snprintf(out, len, " class %#x new %#x", p[3], p[2]);
        break;
    case 0x29: // NVOS00: hRoot, hObjectParent, hObjectOld
        snprintf(out, len, " free %#x", p[2]);
        break;
    case 0x27: // NVOS02 (+fd): hClass at 12, flags at 16
        snprintf(out, len, " class %#x flags %#x", p[3], p[4]);
        break;
    case 0x4e: // NVOS33 (+fd): hMemory at 8, flags at 44
        snprintf(out, len, " mem %#x flags %#x", p[2], p[11]);
        break;
    case 0x4a: // NVOS32: function at 8; ALLOC_SIZE(2)/_RANGE(14): type 48 flags 52 attr 56 attr2 144
        if (p[2] == 2 || p[2] == 14)
            snprintf(out, len, " heap fn %u type %u flags %#x attr %#x attr2 %#x", p[2], p[12], p[13],
                     p[14], p[36]);
        else
            snprintf(out, len, " heap fn %u", p[2]);
        break;
    }
}

// RM_ALLOC of a memory class: its NV_MEMORY_ALLOCATION_PARAMS (pointer at
// byte 16 of NVOS21/64), whose attr (byte 24) says where the memory lives
// (bits 26:25, 1 = system) and how the CPU caches it (bits 31:29: 0
// uncached, 1 cached, 2 write-combined, 5 write-back).
static void mem_attr(unsigned nr, void *arg, const char *when)
{
    const uint32_t *p = arg;
    if (nr != 0x2b || !p || (p[3] != 0x3e && p[3] != 0x40))
        return;
    const uint32_t *m = *(uint32_t *const *)((const char *)arg + 16);
    if (!m)
        return;
    say("%s mem class %#x type %u flags %#x attr %#x (location %u coherency %u) attr2 %#x", when, p[3], m[1],
        m[2], m[6], (m[6] >> 25) & 3, m[6] >> 29, m[7]);
}

// `size` bytes at `at` as "data" lines of 64, those all zero left out.
static void data(const char *when, const void *at, size_t size)
{
    const uint32_t *p = at;
    if (!at)
        return;
    if (size > 4096)
        size = 4096;
    for (size_t i = 0; i + 4 <= size; i += 64) {
        char hex[16 * 9 + 1];
        int n = 0;
        uint32_t any = 0;
        for (size_t k = i; k < i + 64 && k + 4 <= size; k += 4) {
            n += snprintf(hex + n, sizeof hex - n, " %08x", p[k / 4]);
            any |= p[k / 4];
        }
        if (any)
            say("%s data %#zx:%s", when, i, hex);
    }
}

static void all_data(const char *when, unsigned type, unsigned nr, unsigned size, void *arg)
{
    static int on = -1;
    if (on < 0)
        on = getenv("NVTRACE_DATA") != NULL;
    if (!on || !arg)
        return;
    const uint32_t *p = arg;
    // NVOS54, NVOS21 and NVOS64 keep the pointer at byte 16. The size is at
    // 24 in the first two and at 32 in NVOS64.
    if (type == 'F' && nr == 0x2a)
        data(when, *(void *const *)(p + 4), p[6]);
    else if (type == 'F' && nr == 0x2b)
        data(when, *(void *const *)(p + 4), size >= 48 ? p[8] : p[6]);
    else if (type == 0 && nr > 1)
        data(when, arg, 64);
}

int ioctl(int fd, unsigned long req, ...)
{
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    REAL(ioctl, int, int, unsigned long, void *);
    unsigned type = (req >> 8) & 0xff, nr = req & 0xff;
    char detail[128] = "";
    if (type == 'F')
        escape_detail(nr, arg, detail, sizeof detail);
    if (type == 'F')
        say("> ioctl fd %d nv %#x%s", fd, nr, detail);
    else
        say("> ioctl fd %d req %#lx", fd, req);
    if (type == 'F')
        mem_attr(nr, arg, ">");
    all_data(">", type, nr, (req >> 16) & 0x3fff, arg);
    int r = real_ioctl(fd, req, arg);
    int e = errno;
    if (type == 'F')
        mem_attr(nr, arg, "<");
    all_data("<", type, nr, (req >> 16) & 0x3fff, arg);
    // RM_CONTROL/ALLOC/FREE carry their RM status in the parameters.
    if (type == 'F' && arg && (nr == 0x2a || nr == 0x2b || nr == 0x29)) {
        const uint32_t *p = arg;
        unsigned size = (req >> 16) & 0x3fff;
        // NVOS54 and NVOS21 keep it at byte 28, NVOS64 (48 bytes) at 40,
        // NVOS00 at 12.
        uint32_t status = nr == 0x29 ? p[3] : nr == 0x2b && size >= 48 ? p[10] : p[7];
        say("< ioctl fd %d nv %#x = %d status %#x", fd, nr, r, status);
    } else {
        say("< ioctl fd %d = %d%s", fd, r, r < 0 ? strerror(e) : "");
    }
    errno = e;
    return r;
}

int poll(struct pollfd *fds, nfds_t n, int timeout)
{
    REAL(poll, int, struct pollfd *, nfds_t, int);
    say("> poll n %lu fd0 %d timeout %d", (unsigned long)n, n ? fds[0].fd : -1, timeout);
    int r = real_poll(fds, n, timeout);
    int e = errno;
    say("< poll = %d rev0 %#x", r, n ? fds[0].revents : 0);
    errno = e;
    return r;
}

int ppoll(struct pollfd *fds, nfds_t n, const struct timespec *t, const sigset_t *mask)
{
    REAL(ppoll, int, struct pollfd *, nfds_t, const struct timespec *, const sigset_t *);
    say("> ppoll n %lu fd0 %d timeout %ld ms", (unsigned long)n, n ? fds[0].fd : -1,
        t ? (long)(t->tv_sec * 1000 + t->tv_nsec / 1000000) : -1L);
    int r = real_ppoll(fds, n, t, mask);
    int e = errno;
    say("< ppoll = %d rev0 %#x", r, n ? fds[0].revents : 0);
    errno = e;
    return r;
}

int nanosleep(const struct timespec *req, struct timespec *rem)
{
    REAL(nanosleep, int, const struct timespec *, struct timespec *);
    say("> nanosleep %ld us", req ? (long)(req->tv_sec * 1000000 + req->tv_nsec / 1000) : -1L);
    int r = real_nanosleep(req, rem);
    say("< nanosleep = %d", r);
    return r;
}

int clock_nanosleep(clockid_t clock, int flags, const struct timespec *req, struct timespec *rem)
{
    REAL(clock_nanosleep, int, clockid_t, int, const struct timespec *, struct timespec *);
    say("> clock_nanosleep %ld us%s", req ? (long)(req->tv_sec * 1000000 + req->tv_nsec / 1000) : -1L,
        flags ? " abs" : "");
    int r = real_clock_nanosleep(clock, flags, req, rem);
    say("< clock_nanosleep = %d", r);
    return r;
}

int usleep(useconds_t us)
{
    REAL(usleep, int, useconds_t);
    say("> usleep %u us", us);
    int r = real_usleep(us);
    say("< usleep = %d", r);
    return r;
}

// A mark: cuda-probe writes each step's name to fd -1 (EBADF, nothing
// happens without this library), so the steps show in the log.
ssize_t write(int fd, const void *buf, size_t len)
{
    if (fd == -1) {
        say("step %.*s", (int)(len > 100 ? 100 : len), (const char *)buf);
        errno = EBADF;
        return -1;
    }
    return syscall(SYS_write, fd, buf, len);
}

// sched_yield runs in tight loops: count it, log every 100000th.
int sched_yield(void)
{
    REAL(sched_yield, int, void);
    static unsigned long yields;
    if (++yields % 100000 == 1)
        say("sched_yield #%lu", yields);
    return real_sched_yield();
}
