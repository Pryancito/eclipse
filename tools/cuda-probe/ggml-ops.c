// Eclipse OS: does the GPU give the answer the CPU gives, for each operation
// llama.cpp asks of it?
//
// cuda-stress says whether bytes and small integer kernels come out right.
// This runs ollama's OWN kernels: it loads the libggml-base and libggml-cuda
// ollama installed, asks them for one operation at a time on random numbers,
// asks ggml's CPU backend for the same, and compares. The operations are the
// ones a prompt goes through and a single token does not:
//
//   mmq     a quantized matrix times N columns. Up to 8 columns llama.cpp uses
//           one kernel (mmvq), from there on another (mmq, tensor cores);
//   flash   flash attention with N queries;
//   blas-f32, blas-f16
//           a single or half-precision matrix times N columns, which goes to
//           cuBLAS;
//   attention
//           the batched product attention does without flash attention, which
//           goes to cuBLAS too.
//
// Each case is run twice: a wrong answer that changes from one run to the
// next is a race, one that does not is a wrong calculation. When an answer is
// wrong it says which rows and columns are.
//
// Usage: ggml-ops OLLAMA_LIB_DIR BACKEND_SO GROUP [DEVICE]
//   ggml-ops /usr/local/lib/ollama /usr/local/lib/ollama/cuda_v13/libggml-cuda.so mmq 1
// One group per process: ggml ends the process when CUDA returns an error.
// LD_LIBRARY_PATH has to name both directories.
//
// Build on Eclipse OS itself: cc -O2 -o /tmp/ggml-ops tools/cuda-probe/ggml-ops.c -ldl -lm
#include <dlfcn.h>
#include <glob.h>
#include <math.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// ggml.h and ggml-backend.h, as far as this goes. Tensors, graphs and
// backends are only ever pointers here, so their layout does not matter.
typedef struct ggml_context ggml_context;
typedef struct ggml_tensor ggml_tensor;
typedef struct ggml_cgraph ggml_cgraph;
typedef struct ggml_backend *backend_t;
typedef struct ggml_backend_buffer *buffer_t;
typedef struct ggml_backend_device *device_t;
typedef struct ggml_backend_reg *reg_t;
struct ggml_init_params {
    size_t mem_size;
    void *mem_buffer;
    bool no_alloc;
};
enum { F32 = 0, F16 = 1, Q4_K = 12, Q6_K = 14 };

static ggml_context *(*g_init)(struct ggml_init_params);
static void (*g_free)(ggml_context *);
static ggml_tensor *(*g_new)(ggml_context *, int, int, const int64_t *);
static ggml_tensor *(*g_mul_mat)(ggml_context *, ggml_tensor *, ggml_tensor *);
static ggml_tensor *(*g_flash)(ggml_context *, ggml_tensor *, ggml_tensor *, ggml_tensor *, ggml_tensor *, float,
                               float, float);
static bool (*g_prec)(ggml_tensor *, int);
static ggml_cgraph *(*g_graph)(ggml_context *);
static void (*g_expand)(ggml_cgraph *, ggml_tensor *);
static size_t (*g_nbytes)(const ggml_tensor *);
static size_t (*g_row_size)(int, int64_t);
static size_t (*g_quantize)(int, const float *, void *, int64_t, int64_t, int64_t, const float *);
static void (*g_to_f16)(const float *, uint16_t *, int64_t);
static buffer_t (*b_alloc)(ggml_context *, backend_t);
static void (*b_buffer_free)(buffer_t);
static void (*b_set)(ggml_tensor *, const void *, size_t, size_t);
static void (*b_get)(const ggml_tensor *, void *, size_t, size_t);
static int (*b_compute)(backend_t, ggml_cgraph *);
static size_t (*b_reg_count)(reg_t);
static device_t (*b_reg_get)(reg_t, size_t);
static backend_t (*b_dev_init)(device_t, const char *);
static const char *(*b_dev_desc)(device_t);

static backend_t cpu, gpu;
static int failures, cases;

static void hung(int sig)
{
    (void)sig;
    static const char m[] = "  HUNG: nothing for 120 s\n";
    _exit(write(1, m, sizeof m - 1) < 0 ? 4 : 3);
}

// The same numbers on every run, roughly normal, with a few large ones as a
// model's activations have.
static uint64_t rng = 88172645463325252ull;
static float number(void)
{
    float sum = 0;
    for (int i = 0; i < 4; i++) {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        sum += (float)(rng >> 40) / 16777216.0f - 0.5f;
    }
    return sum;
}

static void numbers(float *p, size_t n)
{
    for (size_t i = 0; i < n; i++)
        p[i] = number();
}

struct input {
    int type;
    int64_t ne[4];
    const void *data;
    size_t bytes;
};

// One operation on one backend: `what` 0 is in[0] times in[1], 1 is flash
// attention over q, k, v and mask. The answer, floats, goes to `out`.
static size_t run(backend_t on, int what, const struct input *in, int inputs, float *out, size_t room)
{
    struct ggml_init_params params = {4 << 20, NULL, true};
    ggml_context *ctx = g_init(params);
    ggml_tensor *t[4], *answer;
    for (int i = 0; i < inputs; i++)
        t[i] = g_new(ctx, in[i].type, 4, in[i].ne);
    if (what == 0) {
        answer = g_mul_mat(ctx, t[0], t[1]);
        if (in[1].ne[2] > 1)
            g_prec(answer, 15); // GGML_PREC_BF16, as llama.cpp asks of attention
    } else {
        answer = g_flash(ctx, t[0], t[1], t[2], t[3], 1.0f / sqrtf((float)in[0].ne[0]), 0.0f, 0.0f);
        g_prec(answer, 10); // GGML_PREC_F32, as llama.cpp asks
    }
    ggml_cgraph *graph = g_graph(ctx);
    g_expand(graph, answer);
    buffer_t buffer = b_alloc(ctx, on);
    size_t bytes = 0;
    if (!buffer) {
        printf("no memory for it\n");
    } else {
        for (int i = 0; i < inputs; i++) {
            if (g_nbytes(t[i]) != in[i].bytes) {
                printf("this ggml lays tensors out another way: %zu bytes, not %zu\n", g_nbytes(t[i]), in[i].bytes);
                exit(2);
            }
            b_set(t[i], in[i].data, 0, in[i].bytes);
        }
        int status = b_compute(on, graph);
        bytes = g_nbytes(answer);
        if (status != 0 || bytes > room) {
            printf("not computed: status %d, %zu bytes\n", status, bytes);
            bytes = 0;
        } else {
            b_get(answer, out, 0, bytes);
        }
        b_buffer_free(buffer);
    }
    g_free(ctx);
    return bytes / sizeof(float);
}

// The CPU's answer against the GPU's two, `rows` floats to a column.
static void compare(const char *name, int what, const struct input *in, int inputs, size_t rows, size_t cols)
{
    size_t n = rows * cols;
    float *want = malloc(n * 4), *got = malloc(n * 4), *again = malloc(n * 4);
    alarm(120);
    printf("  %-44s ", name);
    fflush(stdout); // what it was doing, if ggml ends the process
    size_t a = want && got && again ? run(cpu, what, in, inputs, want, n * 4) : 0;
    size_t b = a ? run(gpu, what, in, inputs, got, n * 4) : 0;
    size_t c = b ? run(gpu, what, in, inputs, again, n * 4) : 0;
    alarm(0);
    cases++;
    if (a != n || b != n || c != n) {
        failures++;
        printf("NOT RUN (%zu, %zu, %zu of %zu numbers)\n", a, b, c, n);
        goto out;
    }
    double err = 0, all = 0;
    for (size_t i = 0; i < n; i++)
        all += (double)want[i] * want[i];
    double each = sqrt(all / n); // the size of a typical number
    size_t bad = 0, nan = 0, zero = 0, first = 0, changed = 0;
    for (size_t i = 0; i < n; i++) {
        double d = (double)got[i] - want[i];
        changed += memcmp(&got[i], &again[i], 4) != 0;
        if (!isfinite(got[i])) {
            nan++;
        } else {
            err += d * d;
        }
        if (!(fabs(d) < 0.2 * each)) {
            zero += got[i] == 0;
            if (bad++ == 0)
                first = i;
        }
    }
    double nmse = err / (all > 0 ? all : 1);
    int ok = nan == 0 && nmse < 1e-2 && bad * 1000 < n;
    printf("%s  error %.1e%s\n", ok ? "ok   " : "WRONG", nmse, changed ? "  (the two runs DIFFER)" : "");
    if (!ok) {
        failures++;
        printf("      %zu of %zu numbers off, %zu NaN, %zu zero, %zu changed between runs\n", bad, n, nan, zero,
               changed);
        printf("      first at row %zu column %zu: %g, not %g\n", first % rows, first / rows, got[first], want[first]);
        // Which stretches of rows are off, over every column, and which columns.
        enum { BANDS = 32 };
        size_t band = (rows + BANDS - 1) / BANDS;
        printf("      rows, %zu to a mark: ", band);
        for (size_t r = 0; r < rows; r += band) {
            size_t off = 0, of = 0;
            for (size_t j = 0; j < cols; j++)
                for (size_t i = r; i < r + band && i < rows; i++, of++)
                    off += !(fabs((double)got[j * rows + i] - want[j * rows + i]) < 0.2 * each);
            putchar(off == 0 ? '.' : off * 2 < of ? '+' : '#');
        }
        printf("\n      columns: ");
        for (size_t j = 0; j < cols && j < 64; j++) {
            size_t off = 0;
            for (size_t i = 0; i < rows; i++)
                off += !(fabs((double)got[j * rows + i] - want[j * rows + i]) < 0.2 * each);
            putchar(off == 0 ? '.' : off * 2 < rows ? '+' : '#');
        }
        putchar('\n');
    }
out:
    free(want);
    free(got);
    free(again);
}

// `rows` rows of `width` numbers as a matrix of `type`. Rows repeat after
// DISTINCT of them, a prime, so that quantizing a large one takes no time and
// a tile in the wrong place still shows.
static void *matrix(int type, int64_t width, int64_t rows, size_t *bytes)
{
    enum { DISTINCT = 251 };
    int64_t made = rows < DISTINCT ? rows : DISTINCT;
    size_t row = g_row_size(type, width);
    float *f = malloc((size_t)(width * made) * 4);
    char *m = malloc(row * (size_t)rows);
    if (!f || !m) {
        printf("no host memory\n");
        exit(2);
    }
    numbers(f, (size_t)(width * made));
    if (type == F32)
        memcpy(m, f, row * (size_t)made);
    else if (type == F16)
        g_to_f16(f, (uint16_t *)m, width * made);
    else
        g_quantize(type, f, m, 0, made, width, NULL);
    for (int64_t r = made; r < rows; r++)
        memcpy(m + row * (size_t)r, m + row * (size_t)(r % made), row);
    free(f);
    *bytes = row * (size_t)rows;
    return m;
}

static const char *type_name(int type)
{
    return type == F32 ? "f32" : type == F16 ? "f16" : type == Q4_K ? "q4_K" : "q6_K";
}

static void mul_mat(int type, int64_t width, int64_t rows, const int *cols, int count)
{
    size_t bytes;
    void *m = matrix(type, width, rows, &bytes);
    int64_t most = 0;
    for (int i = 0; i < count; i++)
        most = cols[i] > most ? cols[i] : most;
    float *v = malloc((size_t)(width * most) * 4);
    if (!v)
        exit(2);
    numbers(v, (size_t)(width * most));
    for (int i = 0; i < count; i++) {
        struct input in[2] = {{type, {width, rows, 1, 1}, m, bytes},
                              {F32, {width, cols[i], 1, 1}, v, (size_t)(width * cols[i]) * 4}};
        char name[96];
        snprintf(name, sizeof name, "%s %d x %d times %d columns", type_name(type), (int)width, (int)rows, cols[i]);
        compare(name, 0, in, 2, (size_t)rows, (size_t)cols[i]);
    }
    free(m);
    free(v);
}

// Attention as llama.cpp runs it without flash attention: keys of HEADS heads
// times N queries of each, batched in cuBLAS.
static void batched(int type, int queries)
{
    enum { HEAD = 128, CELLS = 256, HEADS = 4 };
    size_t kb, qb;
    void *k = matrix(type, HEAD, CELLS * HEADS, &kb);
    void *q = matrix(F32, HEAD, queries * HEADS * 7, &qb);
    struct input in[2] = {{type, {HEAD, CELLS, HEADS, 1}, k, kb}, {F32, {HEAD, queries, HEADS, 7}, q, qb}};
    char name[96];
    snprintf(name, sizeof name, "%s keys, 7 x %d heads times %d queries", type_name(type), HEADS, queries);
    compare(name, 0, in, 2, CELLS, (size_t)queries * HEADS * 7);
    free(k);
    free(q);
}

static void flash(int heads, int kv_heads, int queries)
{
    enum { HEAD = 128, CELLS = 256 };
    size_t qb, kb, vb, mb;
    void *q = matrix(F32, HEAD, queries * heads, &qb);
    void *k = matrix(F16, HEAD, CELLS * kv_heads, &kb);
    void *v = matrix(F16, HEAD, CELLS * kv_heads, &vb);
    // Query i sees the cells up to i, as in a prompt.
    float *f = malloc((size_t)CELLS * (size_t)queries * 4);
    uint16_t *m = malloc((size_t)CELLS * (size_t)queries * 2);
    if (!f || !m)
        exit(2);
    for (int i = 0; i < queries; i++)
        for (int c = 0; c < CELLS; c++)
            f[i * CELLS + c] = c <= i ? 0.0f : -INFINITY;
    g_to_f16(f, m, (int64_t)CELLS * queries);
    mb = (size_t)CELLS * (size_t)queries * 2;
    struct input in[4] = {{F32, {HEAD, queries, heads, 1}, q, qb},
                          {F16, {HEAD, CELLS, kv_heads, 1}, k, kb},
                          {F16, {HEAD, CELLS, kv_heads, 1}, v, vb},
                          {F16, {CELLS, queries, 1, 1}, m, mb}};
    char name[96];
    snprintf(name, sizeof name, "%d heads over %d, %d queries", heads, kv_heads, queries);
    // The answer is [head, heads, queries].
    compare(name, 1, in, 4, (size_t)HEAD * (size_t)heads, (size_t)queries);
    free(q);
    free(k);
    free(v);
    free(f);
    free(m);
}

static void *base;
static void *need(void *lib, const char *name)
{
    void *p = dlsym(lib, name);
    if (!p) {
        printf("ggml-ops: this ggml has no %s\n", name);
        exit(2);
    }
    return p;
}
#define GET(var, name) (var = (__typeof__(var))need(base, name))

static void *open_first(const char *dir, const char *pattern)
{
    char path[512];
    snprintf(path, sizeof path, "%s/%s", dir, pattern);
    glob_t found;
    void *lib = NULL;
    if (glob(path, 0, NULL, &found) == 0) {
        for (size_t i = 0; i < found.gl_pathc && !lib; i++)
            lib = dlopen(found.gl_pathv[i], RTLD_NOW | RTLD_GLOBAL);
        globfree(&found);
    }
    if (!lib) {
        printf("ggml-ops: no %s: %s\n", path, dlerror());
        exit(2);
    }
    return lib;
}

// The CPU backend built for the best processor this one can be.
static void *best_cpu(const char *dir)
{
    char path[512];
    snprintf(path, sizeof path, "%s/libggml-cpu*.so", dir);
    glob_t found;
    void *best = NULL;
    int best_score = -1;
    if (glob(path, 0, NULL, &found) == 0) {
        for (size_t i = 0; i < found.gl_pathc; i++) {
            void *lib = dlopen(found.gl_pathv[i], RTLD_NOW | RTLD_LOCAL);
            int (*score)(void) = lib ? (int (*)(void))dlsym(lib, "ggml_backend_score") : NULL;
            int s = score ? score() : lib ? 1 : 0;
            if (s > 0 && s > best_score) {
                best = lib;
                best_score = s;
            }
        }
        globfree(&found);
    }
    if (!best) {
        printf("ggml-ops: no CPU backend to compare with in %s\n", dir);
        exit(2);
    }
    return best;
}

static backend_t start(void *lib, size_t device, int say)
{
    reg_t (*init)(void) = (reg_t (*)(void))need(lib, "ggml_backend_init");
    reg_t reg = init();
    if (!reg || b_reg_count(reg) <= device) {
        printf("ggml-ops: the backend has no device %zu\n", device);
        exit(2);
    }
    device_t dev = b_reg_get(reg, device);
    if (say)
        printf("device %zu: %s\n", device, b_dev_desc(dev));
    backend_t b = b_dev_init(dev, NULL);
    if (!b) {
        printf("ggml-ops: device %zu did not start\n", device);
        exit(2);
    }
    return b;
}

int main(int argc, char **argv)
{
    if (argc < 4) {
        printf("usage: ggml-ops OLLAMA_LIB_DIR BACKEND_SO mmq|flash|blas-f32|blas-f16|attention [DEVICE]\n");
        return 2;
    }
    const char *group = argv[3];
    setvbuf(stdout, NULL, _IOLBF, 0);
    signal(SIGALRM, hung);
    base = open_first(argv[1], "libggml-base.so*");
    GET(g_init, "ggml_init");
    GET(g_free, "ggml_free");
    GET(g_new, "ggml_new_tensor");
    GET(g_mul_mat, "ggml_mul_mat");
    GET(g_flash, "ggml_flash_attn_ext");
    GET(g_prec, "ggml_prec_set_acc");
    GET(g_graph, "ggml_new_graph");
    GET(g_expand, "ggml_build_forward_expand");
    GET(g_nbytes, "ggml_nbytes");
    GET(g_row_size, "ggml_row_size");
    GET(g_quantize, "ggml_quantize_chunk");
    GET(g_to_f16, "ggml_fp32_to_fp16_row");
    GET(b_alloc, "ggml_backend_alloc_ctx_tensors");
    GET(b_buffer_free, "ggml_backend_buffer_free");
    GET(b_set, "ggml_backend_tensor_set");
    GET(b_get, "ggml_backend_tensor_get");
    GET(b_compute, "ggml_backend_graph_compute");
    GET(b_reg_count, "ggml_backend_reg_dev_count");
    GET(b_reg_get, "ggml_backend_reg_dev_get");
    GET(b_dev_init, "ggml_backend_dev_init");
    GET(b_dev_desc, "ggml_backend_dev_description");
    cpu = start(best_cpu(argv[1]), 0, 0);
    void *lib = dlopen(argv[2], RTLD_NOW | RTLD_LOCAL);
    if (!lib) {
        printf("ggml-ops: %s: %s\n", argv[2], dlerror());
        return 2;
    }
    gpu = start(lib, argc > 4 ? strtoul(argv[4], NULL, 0) : 0, 1);

    if (!strcmp(group, "mmq")) {
        static const int cols[] = {1, 8, 9, 12, 16, 17, 32, 41, 64, 128, 512};
        static const int few[] = {8, 16, 41};
        mul_mat(Q4_K, 1536, 256, cols, 11);
        mul_mat(Q4_K, 1536, 8960, cols, 11); // the 1.5B model's
        mul_mat(Q4_K, 3584, 3584, cols, 11); // the 7B model's
        mul_mat(Q4_K, 3584, 18944, few, 3);
        mul_mat(Q6_K, 3584, 3584, few, 3);
    } else if (!strcmp(group, "blas-f32") || !strcmp(group, "blas-f16")) {
        static const int cols[] = {1, 8, 16, 41, 128};
        int type = group[6] == '3' ? F32 : F16;
        mul_mat(type, 256, 256, cols, 5);
        mul_mat(type, 3584, 1024, cols, 5);
    } else if (!strcmp(group, "attention")) {
        batched(F16, 1);
        batched(F16, 16);
        batched(F16, 41);
        batched(F32, 41);
    } else if (!strcmp(group, "flash")) {
        static const int queries[] = {1, 2, 4, 8, 12, 16, 32, 41, 64, 256};
        for (int i = 0; i < 10; i++)
            flash(12, 2, queries[i]); // the 1.5B model's heads
        for (int i = 0; i < 10; i++)
            flash(28, 4, queries[i]); // the 7B model's
    } else {
        printf("ggml-ops: no group %s\n", group);
        return 2;
    }
    printf("%s: %d of %d wrong\n", group, failures, cases);
    return failures != 0;
}
