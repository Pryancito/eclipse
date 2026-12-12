// Eclipse OS: do the bytes llama.cpp sends to the GPU, and reads back from
// it, arrive as they were -- every time, not only the first?
//
// `cuda-probe -d` copies each kind of memory once. A model whose answers turn
// to NaN ("????" and "prediction aborted" in ollama) needs more: the same
// buffers used again and again with new contents, the way llama.cpp's CUDA
// backend uses its pinned staging buffers and reads the logits back after
// every token. A buffer the GPU reads from memory while the newest bytes are
// still in a CPU cache (or a buffer the CPU reads from its cache after the GPU
// wrote memory) gives the OLD contents back: here that shows as a round that
// gets the seed of an earlier round. Every word is checked, and a wrong round
// says which seed it got instead.
//
//   pinned     cuMemAllocHost source and destination, filled by the CPU with
//              a new seed each round, HtoD then DtoH on a stream;
//   wc         the same with a write-combined source (cuMemHostAlloc
//              CU_MEMHOSTALLOC_WRITECOMBINED), as libcuda's staging may be;
//   registered memory of the program's own, cuMemHostRegister-ed once and
//              reused (llama.cpp's pinned host buffer for the KV cache and
//              outputs);
//   gpuwrite   the GPU writes the seed (cuMemsetD32Async) and it is read back
//              into the same pinned buffer the CPU has just read: what the
//              logits of each token are;
//   pageable   plain malloc memory, synchronous copies of sizes from 4 KiB to
//              64 MiB (how a model is loaded without mmap);
//   load       a model-sized load: SIZE MiB of device memory in 512 MiB
//              allocations, filled from ordinary memory in 16 MiB copies and
//              then read back whole.
//
// Usage: cuda-stress [ROUNDS [LOAD_MiB]]   (200 rounds; load = 4096 MiB,
// clipped to what the GPU has free). Every GPU in turn; CUDA_VISIBLE_DEVICES
// picks them as usual.
//
// Build on Eclipse OS itself: cc -O2 -o /tmp/cuda-stress tools/cuda-probe/cuda-stress.c -ldl
#include <dlfcn.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUstream;
typedef unsigned long long CUdeviceptr;

static void *cuda;
static CUresult (*c_init)(unsigned);
static CUresult (*c_count)(int *);
static CUresult (*c_get)(CUdevice *, int);
static CUresult (*c_name)(char *, int, CUdevice);
static CUresult (*c_ctx_create)(CUcontext *, unsigned, CUdevice);
static CUresult (*c_ctx_destroy)(CUcontext);
static CUresult (*c_mem_info)(size_t *, size_t *);
static CUresult (*c_alloc)(CUdeviceptr *, size_t);
static CUresult (*c_free)(CUdeviceptr);
static CUresult (*c_htod)(CUdeviceptr, const void *, size_t);
static CUresult (*c_dtoh)(void *, CUdeviceptr, size_t);
static CUresult (*c_htod_async)(CUdeviceptr, const void *, size_t, CUstream);
static CUresult (*c_dtoh_async)(void *, CUdeviceptr, size_t, CUstream);
static CUresult (*c_memset32_async)(CUdeviceptr, unsigned, size_t, CUstream);
static CUresult (*c_alloc_host)(void **, size_t);
static CUresult (*c_host_alloc)(void **, size_t, unsigned);
static CUresult (*c_free_host)(void *);
static CUresult (*c_register)(void *, size_t, unsigned);
static CUresult (*c_unregister)(void *);
static CUresult (*c_stream_create)(CUstream *, unsigned);
static CUresult (*c_stream_destroy)(CUstream);
static CUresult (*c_stream_sync)(CUstream);
static CUresult (*c_err_name)(CUresult, const char **);

static const char *volatile step = "";

static void hung(int sig)
{
    (void)sig;
    static const char a[] = "  HUNG in ";
    static const char b[] = ": nothing for 120 s\n";
    if (write(1, a, sizeof a - 1) < 0 || write(1, step, strlen(step)) < 0 || write(1, b, sizeof b - 1) < 0)
        _exit(4);
    _exit(3);
}

static int call(const char *what, CUresult r)
{
    if (r == 0)
        return 1;
    const char *name = "?";
    if (c_err_name)
        c_err_name(r, &name);
    printf("  %-10s %s FAILED: %d %s\n", step, what, r, name ? name : "?");
    return 0;
}

// The word at index `i` of a buffer filled with `seed`: different for every
// word and every seed, so a word from another round or another place in the
// buffer is told apart.
static inline unsigned word(unsigned seed, size_t i)
{
    uint64_t z = ((uint64_t)seed << 32) ^ i;
    z = (z ^ (z >> 31)) * 0x7fb5d329728ea185ull;
    z = (z ^ (z >> 27)) * 0x81dadef4bc2dd44dull;
    return (unsigned)(z ^ (z >> 33));
}

static void fill(unsigned *p, size_t n, unsigned seed)
{
    for (size_t i = 0; i < n; i++)
        p[i] = word(seed, i);
}

// Whether `p` holds seed `seed`; if not, says where and what it holds,
// naming an earlier round's seed when the word is one of those (a stale
// copy) and how many words are wrong.
static int check(const unsigned *p, size_t n, unsigned seed, unsigned first_seed, int round)
{
    size_t bad = 0, first = 0;
    for (size_t i = 0; i < n; i++)
        if (p[i] != word(seed, i) && bad++ == 0)
            first = i;
    if (!bad)
        return 1;
    unsigned got = p[first];
    const char *what = "garbage";
    char from[64] = "";
    for (unsigned s = first_seed; s < seed; s++)
        if (got == word(s, first)) {
            what = "an EARLIER ROUND (stale copy)";
            snprintf(from, sizeof from, " of round %u", s - first_seed);
            break;
        }
    if (got == 0)
        what = "zero";
    printf("  %-10s round %d: %zu of %zu words wrong, first at byte %#zx = %#x: %s%s\n", step, round, bad, n,
           first * 4, got, what, from);
    return 0;
}

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

enum { BUF_WORDS = 8 << 20, BUF_BYTES = BUF_WORDS * 4 }; // 32 MiB

// CPU fills `src` with a new seed, the GPU gets it and gives it back into
// `dst`, the CPU checks: `rounds` times on the same buffers.
static int round_trip(const char *name, unsigned *src, unsigned *dst, CUdeviceptr dev, CUstream s, int rounds)
{
    step = name;
    int bad = 0;
    double t0 = now();
    for (int r = 0; r < rounds && bad < 5; r++) {
        alarm(120);
        unsigned seed = 1000 + r;
        fill(src, BUF_WORDS, seed);
        if (!call("HtoDAsync", c_htod_async(dev, src, BUF_BYTES, s)) ||
            !call("DtoHAsync", c_dtoh_async(dst, dev, BUF_BYTES, s)) || !call("sync", c_stream_sync(s)))
            return 0;
        bad += !check(dst, BUF_WORDS, seed, 1000, r);
    }
    alarm(0);
    printf("  %-10s %d rounds of 32 MiB there and back: %s (%.1f s)\n", name, rounds, bad ? "WRONG" : "ok",
           now() - t0);
    return !bad;
}

static int gpu_writes(unsigned *dst, CUdeviceptr dev, CUstream s, int rounds)
{
    step = "gpuwrite";
    int bad = 0;
    double t0 = now();
    for (int r = 0; r < rounds && bad < 5; r++) {
        alarm(120);
        unsigned v = 0x40000000u + r;
        if (!call("memset", c_memset32_async(dev, v, BUF_WORDS, s)) ||
            !call("DtoHAsync", c_dtoh_async(dst, dev, BUF_BYTES, s)) || !call("sync", c_stream_sync(s)))
            return 0;
        size_t wrong = 0, first = 0;
        for (size_t i = 0; i < BUF_WORDS; i++)
            if (dst[i] != v && wrong++ == 0)
                first = i;
        if (wrong) {
            unsigned got = dst[first];
            printf("  %-10s round %d: %zu of %d words wrong, first at byte %#zx = %#x (want %#x)%s\n", step, r,
                   wrong, BUF_WORDS, first * 4, got, v,
                   got >= 0x40000000u && got < v ? ": an EARLIER ROUND (stale copy)" : "");
            bad++;
        }
    }
    alarm(0);
    printf("  %-10s %d rounds of 32 MiB written by the GPU, read by the CPU: %s (%.1f s)\n", step, rounds,
           bad ? "WRONG" : "ok", now() - t0);
    return !bad;
}

static int pageable(CUdeviceptr dev, int rounds)
{
    step = "pageable";
    unsigned *a = malloc(BUF_BYTES), *b = malloc(BUF_BYTES);
    if (!a || !b)
        return printf("  pageable no host memory\n"), 0;
    int bad = 0, r = 0;
    double t0 = now();
    for (; r < rounds && bad < 5; r++) {
        alarm(120);
        size_t bytes = (size_t)4096 << (r % 14); // 4 KiB .. 32 MiB
        size_t words = bytes / 4;
        unsigned seed = 5000 + r;
        fill(a, words, seed);
        memset(b, 0, bytes);
        if (!call("HtoD", c_htod(dev, a, bytes)) || !call("DtoH", c_dtoh(b, dev, bytes)))
            break;
        bad += !check(b, words, seed, 5000, r);
    }
    alarm(0);
    free(a);
    free(b);
    printf("  %-10s %d rounds, 4 KiB to 32 MiB: %s (%.1f s)\n", step, r, bad ? "WRONG" : "ok", now() - t0);
    return !bad && r == rounds;
}

// What loading a model does: many big device buffers filled from ordinary
// memory, then (here) every byte read back.
static int load(size_t mib)
{
    step = "load";
    size_t freeb = 0, total = 0;
    if (!call("cuMemGetInfo", c_mem_info(&freeb, &total)))
        return 0;
    size_t room = freeb > (768u << 20) ? (freeb - (768u << 20)) >> 20 : 0;
    if (mib > room)
        mib = room;
    enum { PIECE_MIB = 512, CHUNK = 16 << 20 };
    size_t pieces = (mib + PIECE_MIB - 1) / PIECE_MIB;
    CUdeviceptr *dev = calloc(pieces ? pieces : 1, sizeof *dev);
    unsigned *buf = malloc(CHUNK);
    if (!dev || !buf)
        return printf("  load       no host memory\n"), 0;
    double t0 = now();
    int ok = 1;
    size_t n = 0;
    for (; ok && n < pieces; n++)
        ok = call("cuMemAlloc", c_alloc(&dev[n], (size_t)PIECE_MIB << 20));
    if (!ok)
        n--;
    // Seed = which 16 MiB chunk of the whole load: a chunk landing in the
    // wrong place is named.
    for (size_t p = 0; ok && p < n; p++)
        for (size_t c = 0; ok && c < ((size_t)PIECE_MIB << 20) / CHUNK; c++) {
            alarm(120);
            fill(buf, CHUNK / 4, 0x10000 + (unsigned)(p * 64 + c));
            ok = call("HtoD", c_htod(dev[p] + c * CHUNK, buf, CHUNK));
        }
    double t1 = now();
    int bad = 0;
    for (size_t p = 0; ok && p < n && bad < 5; p++)
        for (size_t c = 0; ok && c < ((size_t)PIECE_MIB << 20) / CHUNK && bad < 5; c++) {
            alarm(120);
            ok = call("DtoH", c_dtoh(buf, dev[p] + c * CHUNK, CHUNK));
            unsigned seed = 0x10000 + (unsigned)(p * 64 + c);
            if (ok && !check(buf, CHUNK / 4, seed, 0x10000, (int)(p * 64 + c))) {
                printf("  load       (that is %zu MiB into the load)\n", p * PIECE_MIB + c * 16);
                bad++;
            }
        }
    alarm(0);
    for (size_t p = 0; p < n; p++)
        c_free(dev[p]);
    free(dev);
    free(buf);
    printf("  load       %zu MiB to the GPU in %.1f s, read back in %.1f s: %s\n", n * PIECE_MIB, t1 - t0,
           now() - t1, !ok ? "FAILED" : bad ? "WRONG" : "ok");
    return ok && !bad;
}

#define SYM(var, name) ((var = (__typeof__(var))dlsym(cuda, name)) || (printf("libcuda has no %s\n", name), 0))

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? atoi(argv[1]) : 200;
    size_t load_mib = argc > 2 ? strtoul(argv[2], NULL, 0) : 4096;
    setvbuf(stdout, NULL, _IOLBF, 0);
    signal(SIGALRM, hung);
    cuda = dlopen("libcuda.so.1", RTLD_NOW);
    if (!cuda)
        return printf("cuda-stress: no libcuda.so.1: %s\n", dlerror()), 2;
    c_err_name = dlsym(cuda, "cuGetErrorName");
    if (!(SYM(c_init, "cuInit") && SYM(c_count, "cuDeviceGetCount") && SYM(c_get, "cuDeviceGet") &&
          SYM(c_name, "cuDeviceGetName") && SYM(c_ctx_create, "cuCtxCreate_v2") &&
          SYM(c_ctx_destroy, "cuCtxDestroy_v2") && SYM(c_mem_info, "cuMemGetInfo_v2") &&
          SYM(c_alloc, "cuMemAlloc_v2") && SYM(c_free, "cuMemFree_v2") && SYM(c_htod, "cuMemcpyHtoD_v2") &&
          SYM(c_dtoh, "cuMemcpyDtoH_v2") && SYM(c_htod_async, "cuMemcpyHtoDAsync_v2") &&
          SYM(c_dtoh_async, "cuMemcpyDtoHAsync_v2") && SYM(c_memset32_async, "cuMemsetD32Async") &&
          SYM(c_alloc_host, "cuMemAllocHost_v2") && SYM(c_host_alloc, "cuMemHostAlloc") &&
          SYM(c_free_host, "cuMemFreeHost") && SYM(c_register, "cuMemHostRegister_v2") &&
          SYM(c_unregister, "cuMemHostUnregister") && SYM(c_stream_create, "cuStreamCreate") &&
          SYM(c_stream_destroy, "cuStreamDestroy_v2") && SYM(c_stream_sync, "cuStreamSynchronize")))
        return 2;
    step = "init";
    int n = 0;
    if (!call("cuInit", c_init(0)) || !call("cuDeviceGetCount", c_count(&n)))
        return 2;
    int failed = 0;
    for (int g = 0; g < n; g++) {
        CUdevice dev;
        CUcontext ctx;
        char name[128] = "?";
        step = "context";
        if (!call("cuDeviceGet", c_get(&dev, g)))
            return 2;
        c_name(name, sizeof name, dev);
        printf("GPU %d: %s\n", g, name);
        if (!call("cuCtxCreate", c_ctx_create(&ctx, 0, dev)))
            return 2;
        CUstream s;
        CUdeviceptr d;
        void *p = NULL, *q = NULL, *w = NULL;
        unsigned *r = aligned_alloc(4096, BUF_BYTES);
        int ok = call("cuStreamCreate", c_stream_create(&s, 1)) && call("cuMemAlloc", c_alloc(&d, BUF_BYTES)) &&
                 call("cuMemAllocHost", c_alloc_host(&p, BUF_BYTES)) &&
                 call("cuMemAllocHost", c_alloc_host(&q, BUF_BYTES)) &&
                 call("cuMemHostAlloc", c_host_alloc(&w, BUF_BYTES, 4 /* WRITECOMBINED */)) && r;
        if (!ok)
            return 2;
        int all = 1;
        all &= round_trip("pinned", p, q, d, s, rounds);
        all &= round_trip("wc", w, q, d, s, rounds);
        step = "registered";
        if (call("cuMemHostRegister", c_register(r, BUF_BYTES, 0))) {
            all &= round_trip("registered", r, q, d, s, rounds);
            all &= round_trip("registered", p, r, d, s, rounds / 4 + 1); // and as the destination
            c_unregister(r);
        } else {
            all = 0;
        }
        all &= gpu_writes(q, d, s, rounds);
        all &= pageable(d, rounds);
        c_free_host(p);
        c_free_host(q);
        c_free_host(w);
        free(r);
        c_free(d);
        c_stream_destroy(s);
        all &= load(load_mib);
        c_ctx_destroy(ctx);
        printf("GPU %d: %s\n", g, all ? "all ok" : "WRONG BYTES (see above)");
        failed |= !all;
    }
    return failed;
}
