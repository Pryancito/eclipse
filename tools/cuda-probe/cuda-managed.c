// Eclipse OS: does managed memory (cudaMallocManaged) go to video memory and
// come back whole?
//
// cuMemPrefetchAsync to the GPU moves it there; the first touch of the CPU
// brings back the 2 MiB it touches. Each step prints `ok` or what was wrong:
//
//   pcie       a kernel adds up the whole range where the CPU wrote it
//   move       the prefetch, and how much video memory it took
//   vram       the same sum again: many times faster when it did move
//   gpu-wrote  a kernel changes every word there, and the CPU reads them all
//   touch      moved again, the CPU changes a word here and there while the
//              rest stays, and a kernel adds up both kinds together
//   busy       moved both ways, over and over, while kernels of another
//              stream work on their own memory, which must come out right
//   there-back random pieces moved to either side and changed by either one
//   profiler   what /dev/nvidia-uvm-tools counted of all that
//   free       managed memory freed while it is in video memory
//   sparse     a sparse array with no memory given to it: it reads as zeroes
//
// Usage: cuda-managed [MIB]   (256). The first GPU of CUDA_VISIBLE_DEVICES.
// Status 0 when all is right and it moved, 1 when a word was wrong or a call
// failed, 3 when all is right but the memory did not move.
//
// Build on Eclipse OS itself:
//   cc -O2 -o /tmp/cuda-managed tools/cuda-probe/cuda-managed.c -ldl
#include <dirent.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

typedef unsigned long long u64;

static int (*c_init)(unsigned);
static int (*c_get)(int *, int);
static int (*c_name)(char *, int, int);
static int (*c_ctx_create)(void **, unsigned, int);
static int (*c_info)(size_t *, size_t *);
static int (*c_managed)(u64 *, size_t, unsigned);
static int (*c_alloc)(u64 *, size_t);
static int (*c_free)(u64);
static int (*c_set)(u64, unsigned, size_t);
static int (*c_dtoh)(void *, u64, size_t);
static int (*c_prefetch)(u64, size_t, int, void *);
static int (*c_stream)(void **, unsigned);
static int (*c_stream_sync)(void *);
static int (*c_load)(void **, const void *, unsigned, int *, void **);
static int (*c_function)(void **, void *, const char *);
static int (*c_launch)(void *, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, void *, void **,
                       void **);
static int (*c_err_name)(int, const char **);

struct array { // CUDA_ARRAY3D_DESCRIPTOR
    size_t width, height, depth;
    unsigned format, channels, flags;
};
struct copy { // CUDA_MEMCPY2D
    size_t src_x, src_y;
    unsigned src_type;
    const void *src_host;
    u64 src_device;
    void *src_array;
    size_t src_pitch, dst_x, dst_y;
    unsigned dst_type;
    void *dst_host;
    u64 dst_device;
    void *dst_array;
    size_t dst_pitch, width, height;
};
static int (*c_array)(void **, const struct array *);
static int (*c_copy)(const struct copy *);

enum { TO_CPU = -1, THREADS = 256, WORDS_2M = 1 << 19 };

// sum(data, out): out[0] += every word.
// change(data, add): word i = word i * 3 + add + i.
// A block of threads takes 64 KiB, 16384 words: each thread, one in 256.
static const char ptx[] =
    ".version 6.5\n.target sm_60\n.address_size 64\n"
    ".visible .entry sum(.param .u64 data, .param .u64 out)\n{\n"
    ".reg .b32 %r<20>;\n.reg .b64 %d<12>;\n.reg .pred %p<4>;\n"
    "ld.param.u64 %d1, [data];\nld.param.u64 %d2, [out];\n"
    "mov.u32 %r1, %tid.x;\nmov.u32 %r2, %ctaid.x;\nmov.u64 %d5, 0;\nmov.u32 %r3, 0;\n"
    "next:\nmad.lo.u32 %r4, %r3, 256, %r1;\n"
    "mul.wide.u32 %d3, %r2, 65536;\nmul.wide.u32 %d4, %r4, 4;\nadd.u64 %d3, %d3, %d4;\nadd.u64 %d3, %d3, %d1;\n"
    "ld.volatile.global.u32 %r6, [%d3];\ncvt.u64.u32 %d6, %r6;\nadd.u64 %d5, %d5, %d6;\n"
    "add.u32 %r3, %r3, 1;\nsetp.lt.u32 %p1, %r3, 64;\n@%p1 bra next;\n"
    "atom.global.add.u64 %d7, [%d2], %d5;\nret;\n}\n"
    ".visible .entry change(.param .u64 data, .param .u32 add)\n{\n"
    ".reg .b32 %r<20>;\n.reg .b64 %d<12>;\n.reg .pred %p<4>;\n"
    "ld.param.u64 %d1, [data];\nld.param.u32 %r10, [add];\n"
    "mov.u32 %r1, %tid.x;\nmov.u32 %r2, %ctaid.x;\nmov.u32 %r3, 0;\n"
    "next:\nmad.lo.u32 %r4, %r3, 256, %r1;\n"
    "mul.wide.u32 %d3, %r2, 65536;\nmul.wide.u32 %d4, %r4, 4;\nadd.u64 %d3, %d3, %d4;\nadd.u64 %d3, %d3, %d1;\n"
    "mad.lo.u32 %r7, %r2, 16384, %r4;\nadd.u32 %r7, %r7, %r10;\n"
    "ld.global.u32 %r6, [%d3];\nmad.lo.u32 %r6, %r6, 3, %r7;\nst.global.u32 [%d3], %r6;\n"
    "add.u32 %r3, %r3, 1;\nsetp.lt.u32 %p1, %r3, 64;\n@%p1 bra next;\nret;\n}\n";

static void *f_sum, *f_change, *stream, *other;
static u64 total; // where `sum` adds

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

static void must(const char *what, int error)
{
    if (!error)
        return;
    const char *name = "?";
    if (c_err_name)
        c_err_name(error, &name);
    printf("%s: %s (%d)\n", what, name, error);
    exit(1);
}

static void settle(void) { must("cuStreamSynchronize", c_stream_sync(stream)); }

static void move(u64 at, size_t bytes, int to)
{
    must("cuMemPrefetchAsync", c_prefetch(at, bytes, to, stream));
    settle();
}

// The sum of `words` words at `at`, as the GPU reads them `turns` times.
static u64 gpu_sum(u64 at, size_t words, unsigned turns)
{
    void *args[] = {&at, &total};
    must("cuMemsetD32", c_set(total, 0, 2));
    for (unsigned i = 0; i < turns; i++)
        must("sum", c_launch(f_sum, words / 16384, 1, 1, THREADS, 1, 1, 0, stream, args, 0));
    settle();
    u64 got = 0;
    must("cuMemcpyDtoH", c_dtoh(&got, total, 8));
    return got;
}

static void gpu_change(u64 at, size_t words, unsigned add, void *on)
{
    void *args[] = {&at, &add};
    must("change", c_launch(f_change, words / 16384, 1, 1, THREADS, 1, 1, 0, on, args, 0));
}

// The same on the CPU, on what it expects to find.
static void cpu_change(unsigned *at, size_t words, unsigned add)
{
    for (size_t i = 0; i < words; i++)
        at[i] = at[i] * 3 + (unsigned)i + add;
}

static u64 cpu_sum(const unsigned *at, size_t words)
{
    u64 sum = 0;
    for (size_t i = 0; i < words; i++)
        sum += at[i];
    return sum;
}

static int wrong;

static void result(const char *step, int ok, const char *more)
{
    printf("  %-11s%s%s\n", step, ok ? "ok  " : "WRONG  ", more);
    fflush(stdout);
    wrong |= !ok;
}

// Reads the managed words by the CPU against `want`.
static int same(const char *step, const unsigned *got, const unsigned *want, size_t words)
{
    size_t bad = 0, first = 0;
    for (size_t i = 0; i < words; i++)
        if (got[i] != want[i] && !bad++)
            first = i;
    if (bad)
        printf("  %s: %zu words wrong of %zu, the first at byte 0x%zx: 0x%08x and not 0x%08x\n", step, bad, words,
               first * 4, got[first], want[first]);
    return !bad;
}

static size_t free_video(void)
{
    size_t left = 0, all = 0;
    must("cuMemGetInfo", c_info(&left, &all));
    return left;
}

// The counters of UVM for this process, as a profiler asks for them, in the
// page at `counters`; -1 with a line on why when there are none.
static int profile(u64 *counters)
{
    char path[300], to[300];
    int uvm = -1;
    DIR *dir = opendir("/proc/self/fd");
    for (struct dirent *e; dir && uvm < 0 && (e = readdir(dir));) {
        snprintf(path, sizeof path, "/proc/self/fd/%s", e->d_name);
        ssize_t n = readlink(path, to, sizeof to - 1);
        if (n > 0 && (to[n] = 0, !strcmp(to, "/dev/nvidia-uvm")))
            uvm = atoi(e->d_name);
    }
    if (dir)
        closedir(dir);
    int tools = open("/dev/nvidia-uvm-tools", O_RDWR);
    if (uvm < 0 || tools < 0) {
        printf("  profiler   no %s\n", uvm < 0 ? "open of /dev/nvidia-uvm found" : "/dev/nvidia-uvm-tools");
        return -1;
    }
    struct {
        u64 queue, entries, control;
        unsigned char processor[16];
        unsigned all, uvm, status;
    } init = {.control = (size_t)counters, .all = 1, .uvm = uvm};
    struct {
        u64 which;
        unsigned status;
    } enable = {.which = 7}; // bytes to the GPU, bytes from it, CPU faults
    // UVM_TOOLS_INIT_EVENT_TRACKER, UVM_TOOLS_ENABLE_COUNTERS
    if (ioctl(tools, 56, &init) || init.status || ioctl(tools, 60, &enable) || enable.status) {
        printf("  profiler   refused: 0x%x 0x%x\n", init.status, enable.status);
        return -1;
    }
    return tools;
}

int main(int argc, char **argv)
{
    size_t mib = argc > 1 ? strtoul(argv[1], 0, 0) : 256;
    mib = (mib + 1) & ~1ul;
    if (mib < 8 || mib > 4096) {
        fprintf(stderr, "usage: cuda-managed [MIB]   from 8 to 4096\n");
        return 2;
    }
    void *lib = dlopen("libcuda.so.1", RTLD_NOW);
    if (!lib) {
        printf("%s\n", dlerror());
        return 1;
    }
#define SYM(p, name)                                                                                                   \
    if (!(*(void **)&p = dlsym(lib, name))) {                                                                          \
        printf("libcuda has no %s\n", name);                                                                           \
        return 1;                                                                                                      \
    }
    SYM(c_init, "cuInit") SYM(c_get, "cuDeviceGet") SYM(c_name, "cuDeviceGetName")
    SYM(c_ctx_create, "cuCtxCreate_v2") SYM(c_info, "cuMemGetInfo_v2") SYM(c_managed, "cuMemAllocManaged")
    SYM(c_alloc, "cuMemAlloc_v2") SYM(c_free, "cuMemFree_v2") SYM(c_set, "cuMemsetD32_v2")
    SYM(c_dtoh, "cuMemcpyDtoH_v2") SYM(c_prefetch, "cuMemPrefetchAsync") SYM(c_stream, "cuStreamCreate")
    SYM(c_stream_sync, "cuStreamSynchronize") SYM(c_load, "cuModuleLoadDataEx")
    SYM(c_array, "cuArray3DCreate_v2") SYM(c_copy, "cuMemcpy2D_v2")
    SYM(c_function, "cuModuleGetFunction") SYM(c_launch, "cuLaunchKernel") SYM(c_err_name, "cuGetErrorName")

    int dev = 0;
    char name[96] = "", more[160];
    void *ctx, *module;
    must("cuInit", c_init(0));
    must("cuDeviceGet", c_get(&dev, 0));
    c_name(name, sizeof name, dev);
    must("cuCtxCreate", c_ctx_create(&ctx, 0, dev));
    must("cuModuleLoadDataEx", c_load(&module, ptx, 0, 0, 0));
    must("cuModuleGetFunction", c_function(&f_sum, module, "sum"));
    must("cuModuleGetFunction", c_function(&f_change, module, "change"));
    must("cuStreamCreate", c_stream(&stream, 0));
    must("cuStreamCreate", c_stream(&other, 0));
    must("cuMemAlloc", c_alloc(&total, 8));
    printf("%s, %zu MiB of managed memory\n", name, mib);

    size_t bytes = mib << 20, words = bytes / 4;
    u64 m = 0;
    must("cuMemAllocManaged", c_managed(&m, bytes, 1)); // CU_MEM_ATTACH_GLOBAL
    unsigned *p = (unsigned *)(size_t)m, *want = malloc(bytes);
    if (!want) {
        printf("no memory\n");
        return 1;
    }
    for (size_t i = 0; i < words; i++)
        p[i] = want[i] = (unsigned)i * 2654435761u;

    enum { TURNS = 8 };
    u64 sum = cpu_sum(want, words);
    gpu_sum(m, 16384, 1); // the first launch is slower
    double t = now();
    int ok = gpu_sum(m, words, TURNS) == sum * TURNS;
    double pcie = bytes * (double)TURNS / (now() - t) / 1e9;
    snprintf(more, sizeof more, "%.1f GB/s", pcie);
    result("pcie", ok, more);

    u64 *counters = aligned_alloc(4096, 4096);
    memset(counters, 0, 4096);
    int tools = profile(counters);
    wrong |= tools < 0;

    size_t before = free_video();
    t = now();
    move(m, bytes, dev);
    double took = now() - t;
    size_t after = free_video();
    int moved = before > after && before - after >= bytes / 2;
    snprintf(more, sizeof more, "%.0f ms, %.1f GB/s; video memory taken: %lld MiB%s", took * 1e3, bytes / took / 1e9,
             ((long long)before - (long long)after) / (1 << 20), moved ? "" : "  <- IT DID NOT MOVE");
    result("move", 1, more);

    t = now();
    ok = gpu_sum(m, words, TURNS) == sum * TURNS;
    double vram = bytes * (double)TURNS / (now() - t) / 1e9;
    snprintf(more, sizeof more, "%.1f GB/s, %.1f times the first", vram, vram / pcie);
    result("vram", ok, more);

    gpu_change(m, words, 7, stream);
    settle();
    cpu_change(want, words, 7);
    t = now();
    ok = same("gpu-wrote", p, want, words);
    took = now() - t;
    snprintf(more, sizeof more, "back in %.0f ms, %.1f GB/s; video memory still taken: %lld MiB", took * 1e3,
             bytes / took / 1e9, ((long long)before - (long long)free_video()) / (1 << 20));
    result("gpu-wrote", ok, more);

    move(m, bytes, dev);
    for (size_t i = 12345; i < words; i += 3 * WORDS_2M + 4096)
        p[i] = want[i] = ~want[i];
    ok = gpu_sum(m, words, 1) == cpu_sum(want, words);
    result("touch", ok && same("touch", p, want, words), "");

    // Work of its own for the other stream, always queued while blocks move.
    size_t own_words = 16u << 18;
    unsigned *own_want = malloc(own_words * 4), *own_got = malloc(own_words * 4);
    u64 own = 0;
    if (!own_want || !own_got) {
        printf("no memory\n");
        return 1;
    }
    must("cuMemAlloc", c_alloc(&own, own_words * 4));
    must("cuMemsetD32", c_set(own, 5, own_words));
    for (size_t i = 0; i < own_words; i++)
        own_want[i] = 5;
    unsigned launches = 0;
    size_t part = bytes < (64u << 20) ? bytes : 64u << 20;
    for (int round = 0; round < 10; round++) {
        for (int i = 0; i < 40; i++, launches++)
            gpu_change(own, own_words, launches, other);
        move(m, part, dev);
        for (int i = 0; i < 40; i++, launches++)
            gpu_change(own, own_words, launches, other);
        move(m, part, TO_CPU);
    }
    must("cuStreamSynchronize", c_stream_sync(other));
    for (unsigned i = 0; i < launches; i++)
        cpu_change(own_want, own_words, i);
    must("cuMemcpyDtoH", c_dtoh(own_got, own, own_words * 4));
    ok = same("busy (theirs)", own_got, own_want, own_words) & same("busy (moved)", p, want, words);
    snprintf(more, sizeof more, "%u kernels while %zu MiB moved 20 times", launches, part >> 20);
    result("busy", ok, more);

    // 64 KiB pieces, so that the ends of a prefetch fall inside blocks.
    unsigned dice = 1;
#define DICE(n) ((dice = dice * 1664525 + 1013904223) >> 8) % (n)
    size_t pieces = words / 16384;
    int rounds = 400;
    for (int round = 0; round < rounds; round++) {
        size_t first = DICE(pieces), count = 1 + DICE(64);
        if (count > pieces - first)
            count = pieces - first;
        size_t at = first * 16384, many = count * 16384;
        switch (DICE(4)) {
        case 0:
            move(m + at * 4, many * 4, dev);
            break;
        case 1:
            move(m + at * 4, many * 4, TO_CPU);
            break;
        case 2:
            gpu_change(m + at * 4, many, round, stream);
            settle();
            cpu_change(want + at, many, round);
            break;
        default:
            for (size_t i = at; i < at + many; i += 1021)
                p[i] = want[i] = want[i] + round;
        }
    }
    ok = gpu_sum(m, words, 1) == cpu_sum(want, words);
    snprintf(more, sizeof more, "%d random moves and changes", rounds);
    result("there-back", ok & same("there-back", p, want, words), more);

    if (tools >= 0) {
        // At least the whole range there and back once.
        snprintf(more, sizeof more, "%llu MiB to the GPU, %llu MiB back, %llu CPU faults", counters[0] >> 20,
                 counters[1] >> 20, counters[2]);
        result("profiler", !moved || (counters[0] >= bytes && counters[1] >= bytes && counters[2]), more);
    }

    move(m, bytes, dev);
    must("cuMemFree", c_free(m));
    must("cuMemFree", c_free(own));
    long long kept = ((long long)before - (long long)free_video()) / (1 << 20);
    snprintf(more, sizeof more, "freed while in video memory; not given back: %lld MiB", kept);
    result("free", kept < 32, more);

    enum { SIDE = 1024 };
    // CU_AD_FORMAT_UNSIGNED_INT32, CUDA_ARRAY3D_SPARSE
    struct array shape = {.width = SIDE, .height = SIDE, .format = 3, .channels = 1, .flags = 0x40};
    // CU_MEMORYTYPE_ARRAY to CU_MEMORYTYPE_HOST
    struct copy out = {.src_type = 3, .dst_type = 1, .dst_host = own_got, .dst_pitch = SIDE * 4, .width = SIDE * 4,
                       .height = SIDE};
    must("cuArray3DCreate (sparse)", c_array(&out.src_array, &shape));
    memset(own_got, 0xff, SIDE * SIDE * 4);
    memset(own_want, 0, SIDE * SIDE * 4);
    must("cuMemcpy2D (sparse)", c_copy(&out));
    result("sparse", same("sparse", own_got, own_want, SIDE * SIDE), "");

    puts(wrong ? "SOMETHING WAS WRONG" : moved ? "ALL RIGHT" : "all right, but nothing moved");
    return wrong ? 1 : moved ? 0 : 3;
}
