// Eclipse OS: where does a word of managed memory go wrong when 512 MiB of it
// are in video memory? The same words are changed by a kernel in memory of
// each kind and read by each way there is, so what is right says which part
// is not to blame; what is wrong is told by where it is and what it holds.
//
// Usage: cuda-managed-where MIB
#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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
static int (*c_htod)(u64, const void *, size_t);
static int (*c_prefetch)(u64, size_t, int, void *);
static int (*c_stream)(void **, unsigned);
static int (*c_stream_sync)(void *);
static int (*c_load)(void **, const void *, unsigned, int *, void **);
static int (*c_function)(void **, void *, const char *);
static int (*c_launch)(void *, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, unsigned, void *, void **,
                       void **);
static int (*c_err_name)(int, const char **);

enum { TO_CPU = -1, THREADS = 256, WORDS_2M = 1 << 19, PAGE = 1024 };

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
    "add.u32 %r3, %r3, 1;\nsetp.lt.u32 %p1, %r3, 64;\n@%p1 bra next;\nret;\n}\n"
    ".visible .entry copy(.param .u64 data, .param .u64 out)\n{\n"
    ".reg .b32 %r<20>;\n.reg .b64 %d<12>;\n.reg .pred %p<4>;\n"
    "ld.param.u64 %d1, [data];\nld.param.u64 %d2, [out];\n"
    "mov.u32 %r1, %tid.x;\nmov.u32 %r2, %ctaid.x;\nmov.u32 %r3, 0;\n"
    "next:\nmad.lo.u32 %r4, %r3, 256, %r1;\n"
    "mul.wide.u32 %d3, %r2, 65536;\nmul.wide.u32 %d4, %r4, 4;\nadd.u64 %d3, %d3, %d4;\nadd.u64 %d5, %d3, %d2;\n"
    "add.u64 %d3, %d3, %d1;\nld.global.u32 %r6, [%d3];\nst.global.u32 [%d5], %r6;\n"
    "add.u32 %r3, %r3, 1;\nsetp.lt.u32 %p1, %r3, 64;\n@%p1 bra next;\nret;\n}\n";

static void *f_sum, *f_change, *f_copy, *stream;
static u64 total; // where `sum` adds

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

static void words16(const char *who, const unsigned *at)
{
    printf("        %-4s", who);
    for (int i = 0; i < 16; i++)
        printf(" %08x", at[i]);
    puts("");
}

// `got` against `want`: how much is wrong, where, and what is there instead.
// `old` is what the words were before the last change.
static void look(const char *step, const unsigned *got, const unsigned *want, const unsigned *old, size_t words)
{
    size_t bad = 0, is_old = 0, zero = 0, pages[3] = {0};
    size_t off[16] = {0}, back[12] = {0};
    for (size_t p = 0; p < words; p += PAGE) {
        size_t here = 0;
        for (size_t i = p; i < p + PAGE; i++) {
            if (got[i] == want[i])
                continue;
            here++;
            off[i & 15]++;
            is_old += got[i] == old[i];
            zero += !got[i];
            for (int b = 0; b < 12; b++)
                back[b] += (i & (1ul << b)) && got[i] == want[i ^ (1ul << b)];
        }
        bad += here;
        pages[here == 0 ? 0 : here < PAGE / 2 ? 1 : 2]++;
    }
    if (!bad) {
        printf("  %-34s ok\n", step);
        fflush(stdout);
        return;
    }
    wrong = 1;
    printf("  %-34s WRONG: %zu words of %zu; pages: %zu right, %zu less than half wrong, %zu more\n", step, bad, words,
           pages[0], pages[1], pages[2]);
    printf("      they hold: the old word %zu, zero %zu, the word at -1,-2,-4...:", is_old, zero);
    for (int b = 0; b < 12; b++)
        printf(" %zu", back[b]);
    printf("\n      by place in 64 bytes:");
    for (int i = 0; i < 16; i++)
        printf(" %zu", off[i]);
    printf("\n      wrong in each 2 MiB, in %%:");
    for (size_t b = 0; b < words; b += WORDS_2M) {
        size_t here = 0;
        for (size_t i = b; i < b + WORDS_2M; i++)
            here += got[i] != want[i];
        printf("%s%zu", b / WORDS_2M % 32 ? " " : "\n      ", (here * 100 + WORDS_2M - 1) / WORDS_2M);
    }
    puts("");
    size_t shown = 0;
    for (size_t i = 0; i < words && shown < 4; i++) {
        if (got[i] == want[i])
            continue;
        size_t line = i & ~15ul;
        printf("      at byte 0x%zx\n", line * 4);
        words16("is", got + line);
        words16("want", want + line);
        words16("was", old + line);
        shown++;
        i = (i | (words / 4 - 1)); // the next quarter
    }
    fflush(stdout);
}

static void sums(const char *step, u64 at, const unsigned *want, size_t words)
{
    int ok = gpu_sum(at, words, 1) == cpu_sum(want, words);
    printf("  %-34s %s\n", step, ok ? "ok" : "WRONG");
    fflush(stdout);
    wrong |= !ok;
}

static void gpu_copy(u64 from, u64 to, size_t words)
{
    void *args[] = {&from, &to};
    must("copy", c_launch(f_copy, words / 16384, 1, 1, THREADS, 1, 1, 0, stream, args, 0));
    settle();
}

static void change_both(u64 at, unsigned *want, unsigned *old, size_t words, unsigned add)
{
    memcpy(old, want, words * 4);
    gpu_change(at, words, add, stream);
    settle();
    cpu_change(want, words, add);
}

int main(int argc, char **argv)
{
    size_t mib = argc > 1 ? strtoul(argv[1], 0, 0) & ~1ul : 0;
    if (mib < 8 || mib > 1024) {
        fprintf(stderr, "usage: cuda-managed-where MIB   from 8 to 1024\n");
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
    SYM(c_dtoh, "cuMemcpyDtoH_v2") SYM(c_htod, "cuMemcpyHtoD_v2") SYM(c_prefetch, "cuMemPrefetchAsync")
    SYM(c_stream, "cuStreamCreate") SYM(c_stream_sync, "cuStreamSynchronize") SYM(c_load, "cuModuleLoadDataEx")
    SYM(c_function, "cuModuleGetFunction") SYM(c_launch, "cuLaunchKernel") SYM(c_err_name, "cuGetErrorName")

    int dev = 0;
    void *ctx, *module;
    must("cuInit", c_init(0));
    must("cuDeviceGet", c_get(&dev, 0));
    must("cuCtxCreate", c_ctx_create(&ctx, 0, dev));
    must("cuModuleLoadDataEx", c_load(&module, ptx, 0, 0, 0));
    must("cuModuleGetFunction", c_function(&f_sum, module, "sum"));
    must("cuModuleGetFunction", c_function(&f_change, module, "change"));
    must("cuModuleGetFunction", c_function(&f_copy, module, "copy"));
    must("cuStreamCreate", c_stream(&stream, 0));
    must("cuMemAlloc", c_alloc(&total, 8));

    size_t bytes = mib << 20, words = bytes / 4;
    unsigned *want = malloc(bytes), *old = malloc(bytes), *got = malloc(bytes);
    u64 plain = 0, m = 0;
    if (!want || !old || !got) {
        printf("no memory\n");
        return 1;
    }
    size_t left = 0, all = 0;
    must("cuMemGetInfo", c_info(&left, &all));
    printf("%zu MiB; video memory free: %zu of %zu MiB\n", mib, left >> 20, all >> 20);
    for (size_t i = 0; i < words; i++)
        want[i] = (unsigned)i * 2654435761u;

    // Video memory as every program has it: the GPU itself, and libcuda's
    // copies.
    must("cuMemAlloc", c_alloc(&plain, bytes));
    must("cuMemcpyHtoD", c_htod(plain, want, bytes));
    change_both(plain, want, old, words, 7);
    sums("plain: changed, the GPU adds up", plain, want, words);
    must("cuMemcpyDtoH", c_dtoh(got, plain, bytes));
    look("plain: changed, copied out", got, want, old, words);

    must("cuMemAllocManaged", c_managed(&m, bytes, 1));
    unsigned *p = (unsigned *)(size_t)m;
    memcpy(p, want, bytes);

    // Where the CPU wrote it.
    change_both(m, want, old, words, 11);
    look("system: changed, the CPU reads", p, want, old, words);
    memcpy(p, want, bytes);

    for (int round = 1; round <= 3; round++) {
        printf(" round %d\n", round);
        // There and back with nobody writing meanwhile.
        move(m, bytes, dev);
        sums("moved, the GPU adds up", m, want, words);
        gpu_copy(m, plain, words);
        must("cuMemcpyDtoH", c_dtoh(got, plain, bytes));
        look("moved, a kernel copies it out", got, want, old, words);
        look("moved, the CPU reads", p, want, old, words);
        memcpy(p, want, bytes);

        move(m, bytes, dev);
        change_both(m, want, old, words, round);
        sums("changed there, the GPU adds up", m, want, words);
        gpu_copy(m, plain, words);
        must("cuMemcpyDtoH", c_dtoh(got, plain, bytes));
        look("changed there, a kernel copies it", got, want, old, words);
        look("changed there, the CPU reads", p, want, old, words);
        look("the CPU reads again", p, want, old, words);
        memcpy(p, want, bytes);

        // Back by a prefetch, which copies the same without a fault.
        move(m, bytes, dev);
        change_both(m, want, old, words, round + 100);
        move(m, bytes, TO_CPU);
        look("changed there, a prefetch back", p, want, old, words);
        memcpy(p, want, bytes);
    }
    puts(wrong ? "SOMETHING WAS WRONG" : "ALL RIGHT");
    return wrong;
}
