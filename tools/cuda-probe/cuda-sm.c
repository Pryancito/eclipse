// Eclipse OS: does every processor (SM) of a GPU compute the same?
//
// A 7B model came out right on one card and full of NaN on another of the
// same kind, and the NaN filled whole blocks of one kernel while the blocks
// around them were right. A block runs on ONE SM, so the question is whether
// the wrong ones always run on the same one, and what they were doing there.
//
// Each step launches thousands of equal blocks, enough to fill every SM many
// times over. Each block writes down its result and the SM it ran on
// (%smid). They must all agree; the ones that do not are counted by SM.
//
//   int        32-bit integers, registers only
//   fp32       32-bit floats, registers only
//   fp16       16-bit floats, registers only
//   tensor     the tensor cores (mma m16n8k8), registers only: what cuBLAS
//              and flash attention multiply with
//   shared     24 KiB of the SM's own shared memory
//   local      1 KiB of local memory for each thread: video memory the driver
//              hands out by SM, where a kernel keeps what does not fit in
//              registers
//   calls      a function that calls itself: return addresses, which live in
//              local memory
//
// Wrong always on one SM in the steps that use only registers: that SM, or
// how it is powered. Wrong only in `local` or `calls`: the memory behind it,
// which is the kernel's to map.
//
// Usage: cuda-sm [SECONDS]   for each step (3). Every GPU in turn;
// CUDA_VISIBLE_DEVICES picks them as usual. Status 1 when a block was wrong.
//
// Build on Eclipse OS itself: cc -O2 -o /tmp/cuda-sm tools/cuda-probe/cuda-sm.c -ldl
#include <dlfcn.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef unsigned long long u64;

static int (*c_init)(unsigned);
static int (*c_count)(int *);
static int (*c_get)(int *, int);
static int (*c_name)(char *, int, int);
static int (*c_pci)(char *, int, int);
static int (*c_ctx_create)(void **, unsigned, int);
static int (*c_ctx_destroy)(void *);
static int (*c_alloc)(u64 *, size_t);
static int (*c_htod)(u64, const void *, size_t);
static int (*c_dtoh)(void *, u64, size_t);
static int (*c_sync)(void);
static int (*c_load)(void **, const void *, unsigned, int *, void **);
static int (*c_function)(void **, void *, const char *);
static int (*c_launch)(void *, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, void *, void **,
                       void **);
static int (*c_err_name)(int, const char **);

enum { BLOCKS = 8192, THREADS = 256, SMS = 512 };

// Every kernel is (out, turns): out[2 * block] is the sum of what its threads
// got and out[2 * block + 1] the SM. %r1 is the thread, %r2 the block, %r3
// the turns, %r9 the thread's result.
#define HEAD(name)                                                                                                     \
    ".visible .entry " name "(.param .u64 out, .param .u32 turns)\n{\n"                                                \
    ".reg .b32 %r<40>;\n.reg .u64 %d<12>;\n.reg .f32 %f<16>;\n.reg .f16 %h<8>;\n.reg .pred %p<4>;\n"
#define START                                                                                                          \
    "mov.u32 %r1, %tid.x;\nmov.u32 %r2, %ctaid.x;\nld.param.u32 %r3, [turns];\nmov.u32 %r9, 0;\nmov.u32 %r4, 0;\n"
#define FINISH                                                                                                         \
    "ld.param.u64 %d1, [out];\ncvta.to.global.u64 %d1, %d1;\nmul.wide.u32 %d2, %r2, 8;\nadd.s64 %d1, %d1, %d2;\n"      \
    "atom.global.add.u32 %r30, [%d1], %r9;\nmov.u32 %r31, %smid;\nst.global.u32 [%d1+4], %r31;\nret;\n}\n"
#define AGAIN "add.u32 %r4, %r4, 1;\nsetp.lt.u32 %p1, %r4, %r3;\n@%p1 bra turn;\n"

static const char ptx[] =
    ".version 6.5\n.target sm_75\n.address_size 64\n"

    HEAD("int") START
    "add.u32 %r9, %r1, 12345;\n"
    "turn:\n"
    "mad.lo.u32 %r9, %r9, 1664525, 1013904223;\nshr.u32 %r10, %r9, 13;\nxor.b32 %r9, %r9, %r10;\n"
    AGAIN FINISH

    // x = x * 0.75 + 1, and y takes in x: both stay small, every bit counts.
    HEAD("fp32") START
    "cvt.rn.f32.u32 %f1, %r1;\nmov.f32 %f2, 0f3F800000;\n"
    "turn:\n"
    "fma.rn.f32 %f1, %f1, 0f3F400000, 0f3F800000;\n"
    "fma.rn.f32 %f2, %f2, 0fBF666666, %f1;\nadd.f32 %f1, %f1, %f2;\nmul.f32 %f1, %f1, 0f3EAAAAAB;\n"
    "mov.b32 %r10, %f1;\nxor.b32 %r9, %r9, %r10;\nmul.lo.u32 %r9, %r9, 16777619;\n"
    AGAIN FINISH

    HEAD("fp16") START
    "cvt.rn.f16.u32 %h1, %r1;\ncvt.rn.f16.f32 %h2, 0f3F800000;\n"
    "cvt.rn.f16.f32 %h3, 0f3F400000;\ncvt.rn.f16.f32 %h4, 0fBF666666;\ncvt.rn.f16.f32 %h5, 0f3EAAAAAB;\n"
    "mov.b16 %h6, %h2;\n"
    "turn:\n"
    "fma.rn.f16 %h1, %h1, %h3, %h6;\nfma.rn.f16 %h2, %h2, %h4, %h1;\nadd.f16 %h1, %h1, %h2;\n"
    "mul.f16 %h1, %h1, %h5;\ncvt.f32.f16 %f1, %h1;\n"
    "mov.b32 %r10, %f1;\nxor.b32 %r9, %r9, %r10;\nmul.lo.u32 %r9, %r9, 16777619;\n"
    AGAIN FINISH

    // Halves between 1 and 2 built from the thread and the turn, so the sums
    // are never NaN on an SM that works.
    HEAD("tensor") START
    "mov.f32 %f1, 0f00000000;\nmov.f32 %f2, 0f00000000;\nmov.f32 %f3, 0f00000000;\nmov.f32 %f4, 0f00000000;\n"
    "mul.lo.u32 %r11, %r1, 40503;\n"
    "turn:\n"
    "mad.lo.u32 %r11, %r11, 1664525, 1013904223;\nshr.u32 %r12, %r11, 3;\nxor.b32 %r12, %r12, %r11;\n"
    "and.b32 %r13, %r11, 67044351;\nor.b32 %r13, %r13, 1006648320;\n" // 0x03ff03ff, 0x3c003c00
    "and.b32 %r14, %r12, 67044351;\nor.b32 %r14, %r14, 1006648320;\n"
    "mma.sync.aligned.m16n8k8.row.col.f32.f16.f16.f32 {%f5, %f6, %f7, %f8}, {%r13, %r14}, {%r14}, "
    "{%f1, %f2, %f3, %f4};\n"
    "mul.f32 %f1, %f5, 0f3F000000;\nmul.f32 %f2, %f6, 0f3F000000;\n"
    "mul.f32 %f3, %f7, 0f3F000000;\nmul.f32 %f4, %f8, 0f3F000000;\n"
    "mov.b32 %r15, %f1;\nxor.b32 %r9, %r9, %r15;\nmov.b32 %r15, %f2;\nadd.u32 %r9, %r9, %r15;\n"
    "mov.b32 %r15, %f3;\nxor.b32 %r9, %r9, %r15;\nmov.b32 %r15, %f4;\nadd.u32 %r9, %r9, %r15;\n"
    "mul.lo.u32 %r9, %r9, 16777619;\n"
    AGAIN FINISH

    // The memories hold words that say which block, thread and place wrote
    // them, so one that reads another's is wrong. The result is how many were.
    HEAD("shared") ".shared .align 4 .b8 mine[24576];\n" START
    "turn:\nmov.u32 %r10, 0;\n"
    "put:\n"
    "mad.lo.u32 %r11, %r10, 256, %r1;\nmad.lo.u32 %r12, %r2, 6144, %r11;\nadd.u32 %r12, %r12, %r4;\n"
    "mul.lo.u32 %r12, %r12, -1640531527;\nshl.b32 %r13, %r11, 2;\nmov.u32 %r14, mine;\nadd.u32 %r13, %r13, %r14;\n"
    "st.shared.u32 [%r13], %r12;\n"
    "add.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 24;\n@%p2 bra put;\n"
    "bar.sync 0;\nmov.u32 %r10, 0;\nxor.b32 %r20, %r1, 255;\n" // read by another thread
    "get:\n"
    "mad.lo.u32 %r11, %r10, 256, %r20;\nmad.lo.u32 %r12, %r2, 6144, %r11;\nadd.u32 %r12, %r12, %r4;\n"
    "mul.lo.u32 %r12, %r12, -1640531527;\nshl.b32 %r13, %r11, 2;\nmov.u32 %r14, mine;\nadd.u32 %r13, %r13, %r14;\n"
    "ld.shared.u32 %r15, [%r13];\nsetp.ne.u32 %p3, %r15, %r12;\nselp.u32 %r16, 1, 0, %p3;\nadd.u32 %r9, %r9, %r16;\n"
    "add.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 24;\n@%p2 bra get;\n"
    "bar.sync 0;\n"
    AGAIN FINISH

    HEAD("local") ".local .align 4 .b8 own[1024];\n" START
    "turn:\nmov.u32 %r10, 0;\n"
    "put:\n"
    "mad.lo.u32 %r11, %r2, 256, %r1;\nmad.lo.u32 %r12, %r11, 256, %r10;\nadd.u32 %r12, %r12, %r4;\n"
    "mul.lo.u32 %r12, %r12, -1640531527;\nshl.b32 %r13, %r10, 2;\nmov.u32 %r14, own;\nadd.u32 %r13, %r13, %r14;\n"
    "st.local.u32 [%r13], %r12;\n"
    "add.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 256;\n@%p2 bra put;\n"
    "bar.sync 0;\nmov.u32 %r10, 0;\n"
    "get:\n"
    "mad.lo.u32 %r11, %r2, 256, %r1;\nmad.lo.u32 %r12, %r11, 256, %r10;\nadd.u32 %r12, %r12, %r4;\n"
    "mul.lo.u32 %r12, %r12, -1640531527;\nshl.b32 %r13, %r10, 2;\nmov.u32 %r14, own;\nadd.u32 %r13, %r13, %r14;\n"
    "ld.local.u32 %r15, [%r13];\nsetp.ne.u32 %p3, %r15, %r12;\nselp.u32 %r16, 1, 0, %p3;\nadd.u32 %r9, %r9, %r16;\n"
    "add.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 256;\n@%p2 bra get;\n"
    AGAIN FINISH

    // f(n, x) = n ? f(n - 1, x * a + n) * 3 + x : x
    ".visible .func (.param .b32 back) f(.param .b32 n, .param .b32 x);\n"
    ".visible .func (.param .b32 back) f(.param .b32 n, .param .b32 x)\n{\n"
    ".reg .u32 %r<10>;\n.reg .pred %p1;\n"
    "ld.param.u32 %r1, [n];\nld.param.u32 %r2, [x];\nsetp.eq.u32 %p1, %r1, 0;\n@%p1 bra end;\n"
    "mad.lo.u32 %r3, %r2, 1664525, %r1;\nsub.u32 %r4, %r1, 1;\n"
    "{\n.param .b32 n1;\n.param .b32 x1;\n.param .b32 b1;\nst.param.b32 [n1], %r4;\nst.param.b32 [x1], %r3;\n"
    "call.uni (b1), f, (n1, x1);\nld.param.b32 %r5, [b1];\n}\n"
    "mad.lo.u32 %r2, %r5, 3, %r2;\n"
    "end:\nst.param.b32 [back], %r2;\nret;\n}\n"
    HEAD("calls") START
    "turn:\n"
    "and.b32 %r10, %r1, 7;\nadd.u32 %r10, %r10, 4;\nadd.u32 %r11, %r9, %r1;\n"
    "{\n.param .b32 n1;\n.param .b32 x1;\n.param .b32 b1;\nst.param.b32 [n1], %r10;\nst.param.b32 [x1], %r11;\n"
    "call.uni (b1), f, (n1, x1);\nld.param.b32 %r9, [b1];\n}\n"
    AGAIN FINISH;

static const struct {
    const char *name;
    unsigned turns;
} steps[] = {{"int", 20000}, {"fp32", 20000}, {"fp16", 20000}, {"tensor", 10000},
             {"shared", 100}, {"local", 20},  {"calls", 300}};

static const char *volatile step = "";

static void hung(int sig)
{
    (void)sig;
    static const char a[] = "  HUNG in ";
    if (write(1, a, sizeof a - 1) < 0 || write(1, step, strlen(step)) < 0 || write(1, "\n", 1) < 0)
        _exit(4);
    _exit(3);
}

static int ok(const char *what, int r)
{
    if (r == 0)
        return 1;
    const char *name = NULL;
    c_err_name(r, &name);
    printf("  %-7s %s FAILED: %d %s\n", step, what, r, name ? name : "?");
    return 0;
}

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec / 1e9;
}

static int by_value(const void *a, const void *b)
{
    unsigned x = *(const unsigned *)a, y = *(const unsigned *)b;
    return (x > y) - (x < y);
}

// The result most blocks got.
static unsigned agreed(const unsigned *out)
{
    static unsigned sorted[BLOCKS];
    for (int b = 0; b < BLOCKS; b++)
        sorted[b] = out[2 * b];
    qsort(sorted, BLOCKS, sizeof *sorted, by_value);
    return sorted[BLOCKS / 2];
}

// 1: right, 0: some block wrong, -1: a call failed, and the context with it.
static int run(void *module, int s, u64 out, double seconds)
{
    static unsigned got[2 * BLOCKS];
    static unsigned wrong[SMS], ran[SMS];
    void *f;
    step = steps[s].name;
    memset(wrong, 0, sizeof wrong);
    memset(ran, 0, sizeof ran);
    if (!ok("cuModuleGetFunction", c_function(&f, module, steps[s].name)))
        return -1;
    unsigned turns = steps[s].turns, want = 0;
    int rounds = 0, bad_rounds = 0;
    double t0 = now();
    do {
        alarm(60);
        memset(got, 0, sizeof got);
        void *args[] = {&out, &turns};
        if (!ok("cuMemcpyHtoD", c_htod(out, got, sizeof got)) ||
            !ok("cuLaunchKernel", c_launch(f, BLOCKS, 1, 1, THREADS, 1, 1, 0, NULL, args, NULL)) ||
            !ok("cuCtxSynchronize", c_sync()) || !ok("cuMemcpyDtoH", c_dtoh(got, out, sizeof got)))
            return -1;
        if (!rounds)
            want = agreed(got);
        int bad = 0;
        for (int b = 0; b < BLOCKS; b++) {
            unsigned sm = got[2 * b + 1] % SMS;
            ran[sm]++;
            if (got[2 * b] != want) {
                bad++;
                wrong[sm]++;
            }
        }
        bad_rounds += bad != 0;
        rounds++;
    } while (now() - t0 < seconds);
    alarm(0);
    int sms = 0, all = 0;
    for (int i = 0; i < SMS; i++) {
        sms += ran[i] != 0;
        all += (int)wrong[i];
    }
    printf("  %-7s %4d rounds of %d blocks on %d SMs: %s\n", step, rounds, BLOCKS, sms, all ? "WRONG" : "ok");
    if (all) {
        printf("          %d blocks wrong, in %d rounds:\n", all, bad_rounds);
        for (int i = 0; i < SMS; i++)
            if (wrong[i])
                printf("          SM %3d: %u of its %u blocks\n", i, wrong[i], ran[i]);
    }
    fflush(stdout);
    return !all;
}

int main(int argc, char **argv)
{
    double seconds = argc > 1 ? atof(argv[1]) : 3;
    void *lib = dlopen("libcuda.so.1", RTLD_NOW);
    if (!lib)
        return fprintf(stderr, "cuda-sm: %s\n", dlerror()), 2;
#define GET(var, name)                                                                                                 \
    if (!(*(void **)&var = dlsym(lib, name)))                                                                          \
    return fprintf(stderr, "cuda-sm: libcuda has no %s\n", name), 2
    GET(c_init, "cuInit");
    GET(c_count, "cuDeviceGetCount");
    GET(c_get, "cuDeviceGet");
    GET(c_name, "cuDeviceGetName");
    GET(c_pci, "cuDeviceGetPCIBusId");
    GET(c_ctx_create, "cuCtxCreate_v2");
    GET(c_ctx_destroy, "cuCtxDestroy_v2");
    GET(c_alloc, "cuMemAlloc_v2");
    GET(c_htod, "cuMemcpyHtoD_v2");
    GET(c_dtoh, "cuMemcpyDtoH_v2");
    GET(c_sync, "cuCtxSynchronize");
    GET(c_load, "cuModuleLoadDataEx");
    GET(c_function, "cuModuleGetFunction");
    GET(c_launch, "cuLaunchKernel");
    GET(c_err_name, "cuGetErrorName");
    signal(SIGALRM, hung);
    int count = 0, failed = 0;
    step = "start";
    if (!ok("cuInit", c_init(0)) || !ok("cuDeviceGetCount", c_count(&count)))
        return 2;
    for (int g = 0; g < count; g++) {
        int dev;
        char name[128] = "?", pci[32] = "?";
        void *ctx = NULL, *module;
        if (!ok("cuDeviceGet", c_get(&dev, g)))
            return 2;
        c_name(name, sizeof name, dev);
        c_pci(pci, sizeof pci, dev);
        printf("GPU %d: %s, %s\n", g, name, pci);
        for (size_t s = 0; s < sizeof steps / sizeof *steps; s++) {
            u64 out;
            step = steps[s].name;
            if (!ctx) {
                char log[2048] = "";
                int what[] = {5, 6}; // CU_JIT_ERROR_LOG_BUFFER and its size
                void *with[] = {log, (void *)sizeof log};
                if (!ok("cuCtxCreate", c_ctx_create(&ctx, 0, dev)))
                    return 2;
                if (!ok("cuModuleLoadDataEx", c_load(&module, ptx, 2, what, with)))
                    return printf("%s\n", log), 2;
                if (!ok("cuMemAlloc", c_alloc(&out, 2 * BLOCKS * 4)))
                    return 2;
            }
            int r = run(module, (int)s, out, seconds);
            failed |= r != 1;
            // An error stays with its context: the next step needs another.
            c_ctx_destroy(ctx);
            ctx = NULL;
        }
    }
    printf("%s\n", failed ? "SOME BLOCKS WRONG" : "all SMs agree");
    return failed;
}
