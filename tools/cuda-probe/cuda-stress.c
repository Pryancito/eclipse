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
// Copies are only half of what a model does. The other half is RUNNING: a
// token is a long chain of kernels, each reading what the one before it
// wrote, and llama.cpp built with USE_GRAPHS captures that chain into a CUDA
// graph once and REPLAYS it for every token. A missed dependency, a replay
// that starts before the host's new bytes are there, or a launch that reads
// what the previous one left gives no CUDA error at all: it gives wrong
// numbers, which is what `????` and `prediction aborted` are. These three
// steps run that shape with arithmetic whose answer is known exactly (an LCG
// over every word, integers, so a single wrong bit is caught):
//
//   chain      CHAIN kernels on a stream, each reading the words the one
//              before it wrote, with the host putting a new seed in first:
//              one "token" per round, launched one by one;
//   graph      the same chain captured into a CUDA graph once and replayed
//              every round with new bytes underneath -- what ollama does for
//              every token it writes;
//   long       one kernel that runs for tens of milliseconds, to see whether
//              a kernel that outlives a display blit or a timer still ends
//              with the right answer;
//   big        ONE allocation bigger than 4 GiB -- what ggml makes for the
//              weights of a 7B model (4168 MiB in one buffer, from ollama's
//              own log) -- written whole, read back whole, and then worked on
//              by kernels at the start, on both sides of the 4 GiB mark and
//              at the far end. `load` never did this: it asks for 512 MiB at
//              a time, so anything that counts pages or offsets of a single
//              huge allocation in 32 bits goes unseen there. Then it is
//              written again, one kernel is launched over EVERY 16 MiB of it,
//              and all of it is read back: the windows alone are a few MiB;
//   reuse      device memory allocated, worked on by kernels and freed, over
//              and over in different sizes, as ollama does while it tries how
//              many layers fit. The same addresses come back with other
//              memory behind them, and a kernel that still reached the old
//              memory (a stale translation, which the copy engine need not
//              share) would give wrong numbers and no error;
//   pool       llama.cpp's buffer pool, which holds what a prompt needs while
//              it runs: a 32 GiB reservation with memory mapped onto its end
//              piece by piece (cuMemCreate, cuMemMap, cuMemSetAccess) WHILE
//              kernels work on the pieces already there. After each growth a
//              kernel goes over the whole pool, seams included. A 7B model
//              outgrows its first 2 MiB piece on a short prompt;
//   ring       a load as llama.cpp does it without mmap: four pinned buffers
//              in turn, each copied asynchronously and used again once its
//              CUDA EVENT is done. No other step waits on an event. With FILE
//              (the model's own blob) the bytes come from read() straight
//              into the pinned buffers, and what the GPU holds at the end is
//              compared with the file.
//
// Usage: cuda-stress [ROUNDS [LOAD_MiB [FILE]]]   (200 rounds; load = 4096
// MiB, clipped to what the GPU has free). Every GPU in turn; CUDA_VISIBLE_DEVICES
// picks them as usual.
//
// Build on Eclipse OS itself: cc -O2 -o /tmp/cuda-stress tools/cuda-probe/cuda-stress.c -ldl
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

typedef int CUresult;
typedef int CUdevice;
typedef void *CUcontext;
typedef void *CUstream;
typedef void *CUmodule;
typedef void *CUfunction;
typedef void *CUgraph;
typedef void *CUevent;
typedef void *CUgraphExec;
typedef unsigned long long CUdeviceptr;
typedef unsigned long long CUmemHandle;
// cuda.h's CUmemLocation, CUmemAllocationProp and CUmemAccessDesc.
typedef struct {
    int type;
    int id;
} CUmemLocation;
typedef struct {
    int type;
    int requestedHandleTypes;
    CUmemLocation location;
    void *win32HandleMetaData;
    unsigned char compressionType;
    unsigned char gpuDirectRDMACapable;
    unsigned short usage;
    unsigned char reserved[4];
} CUmemAllocationProp;
typedef struct {
    CUmemLocation location;
    int flags;
} CUmemAccessDesc;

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
// The kernel and graph half: every one of these is optional, so a libcuda
// without them still runs the copy steps.
static CUresult (*c_module_load)(CUmodule *, const void *);
static CUresult (*c_module_get)(CUfunction *, CUmodule, const char *);
static CUresult (*c_module_unload)(CUmodule);
static CUresult (*c_launch)(CUfunction, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned,
                            CUstream, void **, void **);
static CUresult (*c_capture_begin)(CUstream, unsigned);
static CUresult (*c_capture_end)(CUstream, CUgraph *);
static CUresult (*c_graph_inst)(CUgraphExec *, CUgraph, unsigned long long);
static CUresult (*c_graph_launch)(CUgraphExec, CUstream);
static CUresult (*c_graph_exec_destroy)(CUgraphExec);
static CUresult (*c_graph_destroy)(CUgraph);
static CUresult (*c_event_create)(CUevent *, unsigned);
static CUresult (*c_event_record)(CUevent, CUstream);
static CUresult (*c_event_sync)(CUevent);
static CUresult (*c_event_destroy)(CUevent);
static CUresult (*c_granularity)(size_t *, const CUmemAllocationProp *, int);
static CUresult (*c_reserve)(CUdeviceptr *, size_t, size_t, CUdeviceptr, unsigned long long);
static CUresult (*c_address_free)(CUdeviceptr, size_t);
static CUresult (*c_mem_create)(CUmemHandle *, size_t, const CUmemAllocationProp *, unsigned long long);
static CUresult (*c_mem_release)(CUmemHandle);
static CUresult (*c_mem_map)(CUdeviceptr, size_t, size_t, CUmemHandle, unsigned long long);
static CUresult (*c_mem_unmap)(CUdeviceptr, size_t);
static CUresult (*c_set_access)(CUdeviceptr, size_t, const CUmemAccessDesc *, size_t);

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

// The kernel both running steps launch, as PTX so that nothing but libcuda
// (and its PTX JIT, which the image carries) is needed to build this file.
//
//   lcg(unsigned *b, unsigned k, unsigned n, unsigned iters)
//
// walks `iters` rounds of an LCG over word `i` of `b`, mixing `k` in, and
// writes it back. Integer arithmetic only: the answer after any number of
// launches is exactly reproducible on the host, so a wrong bit is a wrong
// bit and not a rounding difference.
static const char lcg_ptx[] =
    ".version 6.0\n"
    ".target sm_50\n"
    ".address_size 64\n"
    ".visible .entry lcg(\n"
    "  .param .u64 lcg_b,\n"
    "  .param .u32 lcg_k,\n"
    "  .param .u32 lcg_n,\n"
    "  .param .u32 lcg_iters\n"
    ")\n"
    "{\n"
    "  .reg .pred %p<4>;\n"
    "  .reg .b32 %r<16>;\n"
    "  .reg .b64 %rd<6>;\n"
    "  ld.param.u64 %rd1, [lcg_b];\n"
    "  ld.param.u32 %r1, [lcg_k];\n"
    "  ld.param.u32 %r2, [lcg_n];\n"
    "  ld.param.u32 %r3, [lcg_iters];\n"
    "  cvta.to.global.u64 %rd2, %rd1;\n"
    "  mov.u32 %r4, %ctaid.x;\n"
    "  mov.u32 %r5, %ntid.x;\n"
    "  mov.u32 %r6, %tid.x;\n"
    "  mad.lo.s32 %r7, %r4, %r5, %r6;\n"
    "  setp.ge.u32 %p1, %r7, %r2;\n"
    "  @%p1 bra $Ldone;\n"
    "  mul.wide.u32 %rd3, %r7, 4;\n"
    "  add.s64 %rd4, %rd2, %rd3;\n"
    "  ld.global.u32 %r8, [%rd4];\n"
    "  mov.u32 %r9, 0;\n"
    "  setp.ge.u32 %p2, %r9, %r3;\n"
    "  @%p2 bra $Lstore;\n"
    "$Lloop:\n"
    "  mul.lo.s32 %r10, %r8, 1664525;\n"
    "  add.s32 %r11, %r10, 1013904223;\n"
    "  add.s32 %r8, %r11, %r1;\n"
    "  add.s32 %r9, %r9, 1;\n"
    "  setp.lt.u32 %p3, %r9, %r3;\n"
    "  @%p3 bra $Lloop;\n"
    "$Lstore:\n"
    "  st.global.u32 [%rd4], %r8;\n"
    "$Ldone:\n"
    "  ret;\n"
    "}\n";

enum {
    K_WORDS = 256 << 10, // 1 MiB: the chain is about order, not bandwidth
    K_BYTES = K_WORDS * 4,
    K_THREADS = 256,
    CHAIN = 16,          // kernels per "token"
    L_WORDS = 256,       // the long kernel: one block, so it lasts
    L_ITERS = 2000000,
};

// What word `v` holds after `steps` launches of `iters` rounds each, launch
// `j` mixing in `j`: the host's copy of what the GPU is asked to do.
static unsigned lcg_expect(unsigned v, int steps, unsigned iters)
{
    for (int j = 0; j < steps; j++)
        for (unsigned t = 0; t < iters; t++)
            v = v * 1664525u + 1013904223u + (unsigned)j;
    return v;
}

static int lcg_launch(CUfunction f, CUdeviceptr d, unsigned k, unsigned n, unsigned iters, CUstream s)
{
    void *args[] = {&d, &k, &n, &iters};
    return call("cuLaunchKernel", c_launch(f, (n + K_THREADS - 1) / K_THREADS, 1, 1, K_THREADS, 1, 1, 0, s,
                                           args, NULL));
}

// Whether `p` holds what the chain should have left, from a buffer the host
// filled with `seed`.
static int chain_check(const unsigned *p, size_t n, unsigned seed, int steps, unsigned iters, int round)
{
    size_t bad = 0, first = 0;
    for (size_t i = 0; i < n; i++)
        if (p[i] != lcg_expect(word(seed, i), steps, iters) && bad++ == 0)
            first = i;
    if (!bad)
        return 1;
    unsigned got = p[first], want = lcg_expect(word(seed, first), steps, iters);
    const char *what = "garbage";
    if (got == word(seed, first))
        what = "THE INPUT UNTOUCHED (no launch ran, or the copy back raced it)";
    else if (got == 0)
        what = "zero";
    else
        for (int j = 1; j < steps; j++)
            if (got == lcg_expect(word(seed, first), j, iters)) {
                what = "the answer of a SHORTER CHAIN (a launch was lost)";
                break;
            }
    printf("  %-10s round %d: %zu of %zu words wrong, first at byte %#zx = %#x (want %#x): %s\n", step, round,
           bad, n, first * 4, got, want, what);
    return 0;
}

// One "token" per round: a chain of dependent launches over a buffer the
// host has just refilled. With `ge`, the chain is replayed from a captured
// graph instead of launched kernel by kernel.
static int chain_rounds(const char *name, CUfunction f, CUgraphExec ge, CUdeviceptr d, unsigned *host,
                        CUstream s, int rounds)
{
    step = name;
    int bad = 0;
    double t0 = now();
    for (int r = 0; r < rounds && bad < 5; r++) {
        alarm(120);
        unsigned seed = 7000 + r;
        fill(host, K_WORDS, seed);
        if (!call("HtoDAsync", c_htod_async(d, host, K_BYTES, s)))
            return 0;
        if (ge) {
            if (!call("cuGraphLaunch", c_graph_launch(ge, s)))
                return 0;
        } else {
            for (int j = 0; j < CHAIN; j++)
                if (!lcg_launch(f, d, (unsigned)j, K_WORDS, 1, s))
                    return 0;
        }
        if (!call("DtoHAsync", c_dtoh_async(host, d, K_BYTES, s)) || !call("sync", c_stream_sync(s)))
            return 0;
        bad += !chain_check(host, K_WORDS, seed, CHAIN, 1, r);
    }
    alarm(0);
    printf("  %-10s %d rounds of %d dependent launches over 1 MiB: %s (%.1f s)\n", name, rounds, CHAIN,
           bad ? "WRONG" : "ok", now() - t0);
    return !bad;
}

// One kernel long enough to outlive whatever else the machine does to the
// card meanwhile.
static int long_kernel(CUfunction f, CUdeviceptr d, unsigned *host, CUstream s)
{
    step = "long";
    alarm(120);
    fill(host, L_WORDS, 9000);
    double t0 = now();
    if (!call("HtoDAsync", c_htod_async(d, host, L_WORDS * 4, s)) ||
        !lcg_launch(f, d, 0, L_WORDS, L_ITERS, s) ||
        !call("DtoHAsync", c_dtoh_async(host, d, L_WORDS * 4, s)) || !call("sync", c_stream_sync(s)))
        return 0;
    double t1 = now();
    int ok = chain_check(host, L_WORDS, 9000, 1, L_ITERS, 0);
    alarm(0);
    printf("  %-10s one kernel of %d rounds over %d words, %.0f ms: %s\n", step, L_ITERS, L_WORDS,
           (t1 - t0) * 1000, ok ? "ok" : "WRONG");
    return ok;
}

// Whether a wrong word is what the whole-allocation write left at that byte:
// then this window's own copy never landed there, or the kernel worked
// somewhere else -- which is a mapping that does not agree with itself, not
// arithmetic that came out wrong.
static int left_by_the_big_write(unsigned got, unsigned long long at_byte)
{
    enum { CHUNK = 16 << 20 };
    unsigned chunk = (unsigned)(at_byte / CHUNK);
    size_t i = (size_t)((at_byte % CHUNK) / 4);
    unsigned was = word(0x20000 + chunk, i);
    // Raw, or taken through the chain: the launches run on whatever is there,
    // so both say the same thing about the copy.
    return got == was || got == lcg_expect(was, CHAIN, 1);
}

// Where a value belongs in this window, or -1: the expected answers put in a
// table so that a word that came back wrong can be looked up in it. If the
// bytes that come back are the RIGHT answers in the WRONG places, the memory
// is being read with a different layout (a pitch mapping read as block
// linear, say), which is a mapping that disagrees with the one the copies
// used -- not arithmetic that came out wrong.
enum { TABLE_BITS = 19, TABLE_SIZE = 1 << TABLE_BITS };

static unsigned *expected_table(unsigned seed)
{
    unsigned *t = calloc(TABLE_SIZE, sizeof *t);
    if (!t)
        return NULL;
    for (size_t i = 0; i < K_WORDS; i++) {
        unsigned v = lcg_expect(word(seed, i), CHAIN, 1);
        size_t h = (v * 2654435761u) >> (32 - TABLE_BITS);
        while (t[h])
            h = (h + 1) & (TABLE_SIZE - 1);
        t[h] = (unsigned)i + 1; // 0 is "empty", so indices are stored +1
    }
    return t;
}

static long table_find(const unsigned *t, unsigned seed, unsigned got)
{
    size_t h = (got * 2654435761u) >> (32 - TABLE_BITS);
    for (size_t n = 0; n < TABLE_SIZE && t[h]; n++, h = (h + 1) & (TABLE_SIZE - 1)) {
        size_t i = t[h] - 1;
        if (lcg_expect(word(seed, i), CHAIN, 1) == got)
            return (long)i;
    }
    return -1;
}

// A 1 MiB window of a buffer, taken through the same dependent chain as the
// `chain` step: what a kernel sees at this offset, as opposed to what a copy
// sees. `in_big` tells the diagnosis that the window is inside the big
// allocation, so a word can be compared with what the big write put there.
static int window(CUfunction f, CUdeviceptr at, unsigned *host, CUstream s, const char *where,
                  unsigned long long off, int in_big)
{
    unsigned seed = 8000 + (unsigned)(off >> 20);
    fill(host, K_WORDS, seed);
    alarm(120);
    // Everything on the one stream. The stream is NON_BLOCKING, so a copy on
    // the legacy stream is NOT ordered against launches here, and a plain
    // cuMemcpyHtoD from pageable memory may return with its DMA still in
    // flight: the kernels would then race the copy and read whatever had not
    // landed yet, which is a question about this program, not about the card.
    if (!call("HtoDAsync", c_htod_async(at, host, K_BYTES, s)))
        return 0;
    for (int j = 0; j < CHAIN; j++)
        if (!lcg_launch(f, at, (unsigned)j, K_WORDS, 1, s))
            return 0;
    if (!call("DtoHAsync", c_dtoh_async(host, at, K_BYTES, s)) || !call("sync", c_stream_sync(s)))
        return 0;
    size_t bad = 0, first = K_WORDS;
    for (size_t i = 0; i < K_WORDS; i++)
        if (host[i] != lcg_expect(word(seed, i), CHAIN, 1)) {
            if (first == K_WORDS)
                first = i;
            bad++;
        }
    alarm(0);
    if (!bad) {
        printf("  %-10s %-26s (byte %#llx) ok\n", step, where, off);
        return 1;
    }
    unsigned got = host[first];
    const char *what = "garbage";
    if (got == word(seed, first))
        what = "the input untouched: no launch reached it";
    else if (got == 0)
        what = "zero";
    else if (in_big && left_by_the_big_write(got, off + (unsigned long long)first * 4))
        what = "what the WHOLE-ALLOCATION WRITE left here: this window's copy never landed";
    else
        for (int j = 1; j < CHAIN; j++)
            if (got == lcg_expect(word(seed, first), j, 1)) {
                what = "the answer of a SHORTER CHAIN: a launch was lost";
                break;
            }
    printf("  %-10s %-26s (byte %#llx) WRONG: %zu of %d words, from word %zu (byte %#llx) = %#x: %s\n", step,
           where, off, bad, K_WORDS, first, off + (unsigned long long)first * 4, got, what);
    // And the question that tells a bad mapping from bad arithmetic: are
    // these the right answers, in the wrong places?
    unsigned *t = expected_table(seed);
    if (t) {
        size_t moved = 0, looked = 0;
        long shown = table_find(t, seed, got);
        for (size_t i = first; i < K_WORDS && looked < 4096; i++)
            if (host[i] != lcg_expect(word(seed, i), CHAIN, 1)) {
                looked++;
                moved += table_find(t, seed, host[i]) >= 0;
            }
        if (shown >= 0)
            printf("  %-10s   that word belongs at word %ld, %+ld bytes from where it was read\n", step,
                   shown, ((long)shown - (long)first) * 4);
        printf("  %-10s   %zu of the first %zu wrong words hold an answer that belongs ELSEWHERE in this "
               "window: %s\n",
               step, moved, looked,
               moved * 4 >= looked * 3 ? "the memory is read with a DIFFERENT LAYOUT, not miscomputed"
                                       : "so most of them are not just displaced");
        free(t);
    }
    return 0;
}

// Every byte of the allocation read and written by a kernel, not only by the
// copy engine: filled again (the windows above left their answers in it), one
// launch over each 16 MiB, all of it read back.
static int whole(CUfunction f, CUdeviceptr d, size_t bytes, unsigned *buf, CUstream s)
{
    enum { CHUNK = 16 << 20, WORDS = CHUNK / 4 };
    size_t chunks = bytes / CHUNK;
    double t0 = now();
    for (size_t c = 0; c < chunks; c++) {
        alarm(120);
        fill(buf, WORDS, 0x40000 + (unsigned)c);
        if (!call("HtoDAsync", c_htod_async(d + c * CHUNK, buf, CHUNK, s)) || !call("sync", c_stream_sync(s)))
            return 0;
    }
    for (size_t c = 0; c < chunks; c++)
        if (!lcg_launch(f, d + c * CHUNK, 0, WORDS, 1, s))
            return 0;
    int bad = 0;
    for (size_t c = 0; c < chunks && bad < 5; c++) {
        alarm(120);
        if (!call("DtoHAsync", c_dtoh_async(buf, d + c * CHUNK, CHUNK, s)) || !call("sync", c_stream_sync(s)))
            return 0;
        if (!chain_check(buf, WORDS, 0x40000 + (unsigned)c, 1, 1, (int)c)) {
            printf("  %-10s (that is %zu MiB into the allocation)\n", step, c * 16);
            bad++;
        }
    }
    alarm(0);
    printf("  %-10s a kernel over every byte of the %zu MiB: %s (%.1f s)\n", step, bytes >> 20,
           bad ? "WRONG" : "ok", now() - t0);
    return !bad;
}

// ONE allocation bigger than 4 GiB, the shape ggml gives a model's weights.
static int big(CUfunction f, CUstream s)
{
    step = "big";
    size_t freeb = 0, total = 0;
    if (!call("cuMemGetInfo", c_mem_info(&freeb, &total)))
        return 0;
    size_t mib = freeb > (768u << 20) ? (freeb - (768u << 20)) >> 20 : 0;
    if (mib > 8192)
        mib = 8192;
    if (mib < 4352) {
        printf("  big        %zu MiB free is not enough to cross 4 GiB: skipped\n", mib);
        return 1;
    }
    enum { CHUNK = 16 << 20 };
    mib &= ~15ull; // whole 16 MiB chunks
    size_t bytes = (size_t)mib << 20, chunks = bytes / CHUNK;
    step = "big";
    CUdeviceptr d = 0;
    unsigned *buf = malloc(CHUNK);
    if (!buf)
        return printf("  big        no host memory\n"), 0;
    double t0 = now();
    // What is free is not always what one allocation can have, so come down
    // to just over 4 GiB rather than call a refusal a failure: crossing the
    // mark is the whole point, the rest is extra.
    while (c_alloc(&d, bytes) != 0) {
        printf("  big        one allocation of %zu MiB refused\n", mib);
        if (mib <= 4352) {
            free(buf);
            return 0;
        }
        mib = mib / 2 > 4352 ? mib / 2 : 4352;
        mib &= ~15ull;
        bytes = (size_t)mib << 20;
        chunks = bytes / CHUNK;
    }
    int ok = 1, bad = 0;
    for (size_t c = 0; ok && c < chunks; c++) {
        alarm(120);
        fill(buf, CHUNK / 4, 0x20000 + (unsigned)c);
        ok = call("HtoD", c_htod(d + (CUdeviceptr)c * CHUNK, buf, CHUNK));
    }
    double t1 = now();
    for (size_t c = 0; ok && c < chunks && bad < 3; c++) {
        alarm(120);
        ok = call("DtoH", c_dtoh(buf, d + (CUdeviceptr)c * CHUNK, CHUNK));
        if (ok && !check(buf, CHUNK / 4, 0x20000 + (unsigned)c, 0x20000, (int)c)) {
            printf("  big        (that is byte %#llx of the allocation, %zu MiB in)\n",
                   (unsigned long long)c * CHUNK, c * 16);
            bad++;
        }
    }
    alarm(0);
    printf("  big        one allocation of %zu MiB written in %.1f s, read back in %.1f s: %s\n", mib,
           t1 - t0, now() - t1, !ok ? "FAILED" : bad ? "WRONG" : "ok");
    // And what the kernels see there, which is a different path from the copy
    // engine's: the start, both sides of the 4 GiB mark, and the far end.
    if (ok && !bad && f) {
        // The control first, and it is the one that matters: the very same
        // window code on a small allocation of its own. Wrong here too and
        // the probe is what is broken; right here and wrong inside the big
        // allocation, and it is the big allocation.
        CUdeviceptr own = 0;
        if (call("cuMemAlloc", c_alloc(&own, (size_t)K_BYTES * 4))) {
            ok &= window(f, own, buf, s, "control: its own 4 MiB", 0, 0);
            c_free(own);
        }
        // Then where inside the allocation it starts going wrong, which is
        // the number that names the bug.
        const unsigned long long g4 = 4ull << 30;
        unsigned long long marks[16];
        int nm = 0;
        marks[nm++] = 0;
        for (unsigned long long m = 64ull << 20; m <= 3ull << 30 && nm < 12; m *= 2)
            marks[nm++] = m;
        if (bytes > g4 + K_BYTES) {
            marks[nm++] = g4 - K_BYTES;
            marks[nm++] = g4;
        }
        marks[nm++] = bytes - K_BYTES;
        for (int k = 0; k < nm; k++) {
            if (marks[k] + K_BYTES > bytes)
                continue;
            char name[48];
            snprintf(name, sizeof name, "%llu MiB in%s", marks[k] >> 20,
                     marks[k] == g4            ? ", just over 4 GiB"
                     : marks[k] == g4 - K_BYTES ? ", just under 4 GiB"
                     : marks[k] == 0            ? " (the start)"
                                                : "");
            ok &= window(f, d + marks[k], buf, s, name, marks[k], 1);
        }
    }
    if (ok && !bad && f)
        ok &= whole(f, d, bytes, buf, s);
    c_free(d);
    free(buf);
    return ok && !bad;
}

// Device memory made, used by kernels and freed, in sizes that change from
// one round to the next so that an address comes back with other memory
// behind it. The far end of each allocation is worked on too.
static int reuse(CUfunction f, unsigned *host, CUstream s, int rounds)
{
    static const int sizes[] = {2, 64, 600, 34, 8, 1100, 2, 300, 130};
    enum { SIZES = sizeof sizes / sizeof *sizes };
    step = "reuse";
    int bad = 0, seen = 0;
    CUdeviceptr was[SIZES] = {0};
    double t0 = now();
    for (int r = 0; r < rounds && bad < 5; r++) {
        CUdeviceptr d;
        size_t bytes = (size_t)sizes[r % SIZES] << 20;
        if (!call("cuMemAlloc", c_alloc(&d, bytes)))
            return 0;
        for (int k = 0; k < SIZES; k++)
            if (was[k] == d) {
                seen++;
                break;
            }
        was[r % SIZES] = d;
        const size_t at[2] = {0, bytes - K_BYTES};
        for (int e = 0; e < 2; e++) {
            unsigned seed = 11000 + 2 * r + e;
            alarm(120);
            fill(host, K_WORDS, seed);
            if (!call("HtoDAsync", c_htod_async(d + at[e], host, K_BYTES, s)))
                return 0;
            for (int j = 0; j < CHAIN; j++)
                if (!lcg_launch(f, d + at[e], (unsigned)j, K_WORDS, 1, s))
                    return 0;
            if (!call("DtoHAsync", c_dtoh_async(host, d + at[e], K_BYTES, s)) || !call("sync", c_stream_sync(s)))
                return 0;
            if (!chain_check(host, K_WORDS, seed, CHAIN, 1, r)) {
                printf("  %-10s (at %#llx, %zu MiB, %s)\n", step, d, bytes >> 20, e ? "its end" : "its start");
                bad++;
            }
        }
        if (!call("cuMemFree", c_free(d)))
            return 0;
    }
    alarm(0);
    printf("  %-10s %d rounds of memory made, used and freed, %d at an address used before: %s (%.1f s)\n", step,
           rounds, seen, bad ? "WRONG" : "ok", now() - t0);
    return !bad;
}

// llama.cpp's pool (ggml_cuda_pool_vmm), growing while the GPU works on it.
// `host` holds BUF_BYTES, which is as far as the pool grows.
static int pool(CUfunction f, unsigned *host, CUstream s, CUdevice dev)
{
    static const int grow[] = {1, 1, 2, 1, 4, 1, 6}; // in granules: 16 in all
    enum { GROWTHS = sizeof grow / sizeof *grow, ROUNDS = 8 };
    step = "pool";
    if (!c_granularity || !c_reserve || !c_address_free || !c_mem_create || !c_mem_release || !c_mem_map ||
        !c_mem_unmap || !c_set_access) {
        printf("  pool       libcuda has no virtual memory calls: skipped\n");
        return 1;
    }
    CUmemAllocationProp prop;
    memset(&prop, 0, sizeof prop);
    prop.type = 1;          // CU_MEM_ALLOCATION_TYPE_PINNED
    prop.location.type = 1; // CU_MEM_LOCATION_TYPE_DEVICE
    prop.location.id = dev;
    CUmemAccessDesc access = {{1, dev}, 3}; // CU_MEM_ACCESS_FLAGS_PROT_READWRITE
    const size_t reserved = (size_t)32 << 30;
    size_t granule = 0;
    if (!call("cuMemGetAllocationGranularity", c_granularity(&granule, &prop, 1)))
        return 0;
    int bad = 0, ok = 1, checked = 0;
    double t0 = now();
    for (int r = 0; ok && r < ROUNDS && bad < 5; r++) {
        CUdeviceptr base = 0;
        size_t size = 0;
        if (!call("cuMemAddressReserve", c_reserve(&base, reserved, 0, 0, 0)))
            return 0;
        for (int g = 0; ok && g < GROWTHS && bad < 5; g++) {
            size_t more = grow[g] * granule;
            if (size + more > BUF_BYTES)
                break;
            alarm(120);
            // The GPU is busy in the pool while it grows.
            if (size && !lcg_launch(f, base, 0, L_WORDS, L_ITERS / 4, s)) {
                ok = 0;
                break;
            }
            CUmemHandle h;
            if (!call("cuMemCreate", c_mem_create(&h, more, &prop, 0))) {
                ok = 0;
                break;
            }
            int mapped = call("cuMemMap", c_mem_map(base + size, more, 0, h, 0));
            ok = call("cuMemRelease", c_mem_release(h)) && mapped;
            if (!mapped)
                break;
            size_t was = size;
            size += more;
            ok = ok && call("cuMemSetAccess", c_set_access(base + was, more, &access, 1));
            // Kernels first, with no copy in between: a copy and a wait could
            // hide a translation that is only late.
            unsigned seed = 0x50000 + (unsigned)(r * GROWTHS + g);
            unsigned words = (unsigned)(size / 4);
            ok = ok && call("memset", c_memset32_async(base, seed, words, s)) &&
                 lcg_launch(f, base, 1, words, 1, s) &&
                 call("DtoHAsync", c_dtoh_async(host, base, size, s)) && call("sync", c_stream_sync(s));
            if (!ok)
                break;
            unsigned want = seed * 1664525u + 1013904223u + 1u;
            size_t wrong = 0, first = 0;
            for (size_t i = 0; i < words; i++)
                if (host[i] != want && wrong++ == 0)
                    first = i;
            // Then every word different, so that two addresses that reach the
            // same memory do not pass for two.
            if (!wrong) {
                fill(host, words, seed);
                ok = call("HtoDAsync", c_htod_async(base, host, size, s)) && lcg_launch(f, base, 0, words, 1, s) &&
                     call("DtoHAsync", c_dtoh_async(host, base, size, s)) && call("sync", c_stream_sync(s));
                if (!ok)
                    break;
                bad += !chain_check(host, words, seed, 1, 1, r);
            } else {
                printf("  %-10s round %d: %zu of %u words wrong, first at byte %#zx = %#x (want %#x); the pool had just "
                       "grown from %zu to %zu KiB\n",
                       step, r, wrong, words, first * 4, host[first], want, was >> 10, size >> 10);
                bad++;
            }
            checked++;
        }
        c_stream_sync(s);
        if (size)
            ok &= call("cuMemUnmap", c_mem_unmap(base, size));
        ok &= call("cuMemAddressFree", c_address_free(base, reserved));
    }
    alarm(0);
    printf("  %-10s grown %d times by pieces of %zu KiB and up under running kernels: %s (%.1f s)\n", step, checked,
           granule >> 10, !ok ? "FAILED" : bad ? "WRONG" : "ok", now() - t0);
    return ok && !bad;
}

// `n` bytes of the source at `off`: the file's, or the seed's of that chunk.
static int source(int fd, unsigned *to, size_t n, unsigned long long off, unsigned seed)
{
    if (fd < 0) {
        fill(to, n / 4, seed);
        return 1;
    }
    for (size_t got = 0; got < n;) {
        ssize_t k = pread(fd, (char *)to + got, n - got, (off_t)(off + got));
        if (k < 0 && errno == EINTR)
            continue;
        if (k <= 0)
            return printf("  %-10s read at byte %#llx: %s\n", step, off + got, k ? strerror(errno) : "end of file"),
                   0;
        got += (size_t)k;
    }
    return 1;
}

// The model loader of llama.cpp without mmap: RING pinned buffers used in
// turn, each waited for by the event recorded after its last copy.
static int ring(CUstream s, size_t mib, const char *file)
{
    enum { RING = 4, CHUNK = 16 << 20 };
    step = "ring";
    if (!c_event_create || !c_event_record || !c_event_sync || !c_event_destroy) {
        printf("  ring       libcuda has no events: skipped\n");
        return 1;
    }
    int fd = -1;
    size_t bytes = mib << 20, freeb = 0, total = 0;
    if (file) {
        struct stat st;
        fd = open(file, O_RDONLY);
        if (fd < 0 || fstat(fd, &st) != 0) {
            printf("  ring       %s: %s\n", file, strerror(errno));
            if (fd >= 0)
                close(fd);
            return 0;
        }
        bytes = (size_t)st.st_size;
    }
    int ok = call("cuMemGetInfo", c_mem_info(&freeb, &total));
    size_t room = freeb > (768u << 20) ? freeb - (768u << 20) : 0;
    if (bytes > room)
        bytes = room;
    bytes &= ~(size_t)4095;
    CUdeviceptr d = 0;
    void *buf[RING] = {0};
    CUevent ev[RING] = {0};
    unsigned *want = malloc(CHUNK), *got = malloc(CHUNK);
    ok = ok && want && got && bytes && call("cuMemAlloc", c_alloc(&d, bytes));
    for (int k = 0; ok && k < RING; k++)
        ok = call("cuMemAllocHost", c_alloc_host(&buf[k], CHUNK)) && call("cuEventCreate", c_event_create(&ev[k], 0));
    double t0 = now();
    int k = 0;
    for (size_t at = 0; ok && at < bytes; at += CHUNK, k = (k + 1) % RING) {
        size_t n = bytes - at < CHUNK ? bytes - at : CHUNK;
        alarm(120);
        ok = call("cuEventSynchronize", c_event_sync(ev[k])) &&
             source(fd, buf[k], n, at, 0x30000 + (unsigned)(at / CHUNK)) &&
             call("HtoDAsync", c_htod_async(d + at, buf[k], n, s)) && call("cuEventRecord", c_event_record(ev[k], s));
    }
    ok = ok && call("sync", c_stream_sync(s));
    double t1 = now();
    int bad = 0;
    for (size_t at = 0; ok && at < bytes && bad < 5; at += CHUNK) {
        size_t n = bytes - at < CHUNK ? bytes - at : CHUNK;
        alarm(120);
        ok = source(fd, want, n, at, 0x30000 + (unsigned)(at / CHUNK)) && call("DtoH", c_dtoh(got, d + at, n));
        if (!ok || memcmp(want, got, n) == 0)
            continue;
        size_t wrong = 0, first = 0;
        for (size_t i = 0; i < n / 4; i++)
            if (want[i] != got[i] && wrong++ == 0)
                first = i;
        printf("  %-10s %zu of %zu words wrong in the 16 MiB at byte %#zx, first at byte %#zx = %#x (want %#x)\n",
               step, wrong, n / 4, at, at + first * 4, got[first], want[first]);
        // A buffer used again too soon shows the chunk RING later.
        size_t later = at + (size_t)RING * CHUNK;
        if (later + n <= bytes && source(fd, want, n, later, 0x30000 + (unsigned)(later / CHUNK)) &&
            want[first] == got[first])
            printf("  %-10s   that is what the buffer held NEXT: its event was done before the copy was\n", step);
        bad++;
    }
    alarm(0);
    printf("  %-10s %zu MiB %s through %d pinned buffers and events in %.1f s, checked in %.1f s: %s\n", step,
           bytes >> 20, file ? "of the file" : "made up", RING, t1 - t0, now() - t1,
           !ok ? "FAILED" : bad ? "WRONG" : "ok");
    for (k = 0; k < RING; k++) {
        if (ev[k])
            c_event_destroy(ev[k]);
        if (buf[k])
            c_free_host(buf[k]);
    }
    if (d)
        c_free(d);
    if (fd >= 0)
        close(fd);
    free(want);
    free(got);
    return ok && !bad;
}

// The chain, launched and then replayed from a graph. Everything here is
// skipped (and said so) when libcuda is missing a piece.
static int running(CUdeviceptr d, unsigned *host, CUstream s, CUdevice dev, int rounds)
{
    step = "kernels";
    if (!c_module_load || !c_module_get || !c_launch) {
        printf("  kernels    libcuda has no module or launch calls: skipped\n");
        return big(NULL, s); // the big allocation needs no kernel of ours
    }
    CUmodule m;
    CUfunction f;
    if (!call("cuModuleLoadData", c_module_load(&m, lcg_ptx)) ||
        !call("cuModuleGetFunction", c_module_get(&f, m, "lcg")))
        return 0;
    int all = chain_rounds("chain", f, NULL, d, host, s, rounds);
    if (c_capture_begin && c_capture_end && c_graph_inst && c_graph_launch) {
        step = "graph";
        CUgraph g = NULL;
        CUgraphExec ge = NULL;
        // CU_STREAM_CAPTURE_MODE_RELAXED, as llama.cpp captures.
        if (call("cuStreamBeginCapture", c_capture_begin(s, 2))) {
            int built = 1;
            for (int j = 0; j < CHAIN && built; j++)
                built = lcg_launch(f, d, (unsigned)j, K_WORDS, 1, s);
            if (call("cuStreamEndCapture", c_capture_end(s, &g)) && built &&
                call("cuGraphInstantiate", c_graph_inst(&ge, g, 0)))
                all &= chain_rounds("graph", f, ge, d, host, s, rounds);
            else
                all = 0;
        } else {
            all = 0;
        }
        if (ge && c_graph_exec_destroy)
            c_graph_exec_destroy(ge);
        if (g && c_graph_destroy)
            c_graph_destroy(g);
    } else {
        printf("  graph      libcuda has no stream capture: skipped\n");
    }
    all &= long_kernel(f, d, host, s);
    all &= reuse(f, host, s, rounds);
    all &= pool(f, host, s, dev);
    all &= big(f, s);
    if (c_module_unload)
        c_module_unload(m);
    return all;
}

#define SYM(var, name) ((var = (__typeof__(var))dlsym(cuda, name)) || (printf("libcuda has no %s\n", name), 0))

int main(int argc, char **argv)
{
    int rounds = argc > 1 ? atoi(argv[1]) : 200;
    const char *file = argc > 3 ? argv[3] : NULL;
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
    // Optional: a libcuda without these runs the copy steps and says so.
    c_module_load = (__typeof__(c_module_load))dlsym(cuda, "cuModuleLoadData");
    c_module_get = (__typeof__(c_module_get))dlsym(cuda, "cuModuleGetFunction");
    c_module_unload = (__typeof__(c_module_unload))dlsym(cuda, "cuModuleUnload");
    c_launch = (__typeof__(c_launch))dlsym(cuda, "cuLaunchKernel");
    c_capture_begin = (__typeof__(c_capture_begin))dlsym(cuda, "cuStreamBeginCapture_v2");
    c_capture_end = (__typeof__(c_capture_end))dlsym(cuda, "cuStreamEndCapture");
    c_graph_inst = (__typeof__(c_graph_inst))dlsym(cuda, "cuGraphInstantiateWithFlags");
    c_graph_launch = (__typeof__(c_graph_launch))dlsym(cuda, "cuGraphLaunch");
    c_graph_exec_destroy = (__typeof__(c_graph_exec_destroy))dlsym(cuda, "cuGraphExecDestroy");
    c_graph_destroy = (__typeof__(c_graph_destroy))dlsym(cuda, "cuGraphDestroy");
    c_event_create = (__typeof__(c_event_create))dlsym(cuda, "cuEventCreate");
    c_event_record = (__typeof__(c_event_record))dlsym(cuda, "cuEventRecord");
    c_event_sync = (__typeof__(c_event_sync))dlsym(cuda, "cuEventSynchronize");
    c_event_destroy = (__typeof__(c_event_destroy))dlsym(cuda, "cuEventDestroy_v2");
    c_granularity = (__typeof__(c_granularity))dlsym(cuda, "cuMemGetAllocationGranularity");
    c_reserve = (__typeof__(c_reserve))dlsym(cuda, "cuMemAddressReserve");
    c_address_free = (__typeof__(c_address_free))dlsym(cuda, "cuMemAddressFree");
    c_mem_create = (__typeof__(c_mem_create))dlsym(cuda, "cuMemCreate");
    c_mem_release = (__typeof__(c_mem_release))dlsym(cuda, "cuMemRelease");
    c_mem_map = (__typeof__(c_mem_map))dlsym(cuda, "cuMemMap");
    c_mem_unmap = (__typeof__(c_mem_unmap))dlsym(cuda, "cuMemUnmap");
    c_set_access = (__typeof__(c_set_access))dlsym(cuda, "cuMemSetAccess");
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
        all &= running(d, q, s, dev, rounds);
        c_free_host(p);
        c_free_host(q);
        c_free_host(w);
        free(r);
        c_free(d);
        all &= ring(s, load_mib, file);
        c_stream_destroy(s);
        all &= load(load_mib);
        c_ctx_destroy(ctx);
        printf("GPU %d: %s\n", g, all ? "all ok" : "WRONG BYTES (see above)");
        failed |= !all;
    }
    return failed;
}
