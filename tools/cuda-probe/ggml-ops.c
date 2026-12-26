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
//   model   a whole model of the Qwen2 family, FILE, on a real prompt cut at 8,
//           12, 16 and 41 tokens: the graph llama.cpp builds, its weights in
//           one buffer, on the CPU and then on the GPU. The tensors of each
//           layer are compared in the order they are made, so the first line
//           that is wrong names the operation that breaks. ggml joins some
//           operations into one and leaves what is between them unwritten:
//           with GGML_CUDA_DISABLE_FUSION=1 every tensor is compared, without
//           it only what each layer hands to the next.
//
// Each case is run twice: a wrong answer that changes from one run to the
// next is a race, one that does not is a wrong calculation. When an answer is
// wrong it says which rows and columns are.
//
// Usage: ggml-ops OLLAMA_LIB_DIR BACKEND_SO GROUP [DEVICE [FILE]]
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
#include <stddef.h>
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
// What only the model asks for.
struct gguf_init_params {
    bool no_alloc;
    ggml_context **ctx;
};
typedef struct gguf_context gguf_context;
static gguf_context *(*f_open)(const char *, struct gguf_init_params);
static int64_t (*f_key)(const gguf_context *, const char *);
static uint32_t (*f_u32)(const gguf_context *, int64_t);
static float (*f_f32)(const gguf_context *, int64_t);
static size_t (*f_arr_n)(const gguf_context *, int64_t);
static int64_t (*f_tensor)(const gguf_context *, const char *);
static size_t (*f_offset)(const gguf_context *, int64_t);
static size_t (*f_data)(const gguf_context *);
static int (*f_type)(const gguf_context *, int64_t);
static ggml_tensor *(*g_rows)(ggml_context *, ggml_tensor *, ggml_tensor *);
static ggml_tensor *(*g_norm)(ggml_context *, ggml_tensor *, float);
static ggml_tensor *(*g_mul)(ggml_context *, ggml_tensor *, ggml_tensor *);
static ggml_tensor *(*g_add)(ggml_context *, ggml_tensor *, ggml_tensor *);
static ggml_tensor *(*g_swiglu)(ggml_context *, ggml_tensor *, ggml_tensor *);
static ggml_tensor *(*g_cpy)(ggml_context *, ggml_tensor *, ggml_tensor *);
static ggml_tensor *(*g_shape2)(ggml_context *, ggml_tensor *, int64_t, int64_t);
static ggml_tensor *(*g_shape3)(ggml_context *, ggml_tensor *, int64_t, int64_t, int64_t);
static ggml_tensor *(*g_view2)(ggml_context *, ggml_tensor *, int64_t, int64_t, size_t, size_t);
static ggml_tensor *(*g_view3)(ggml_context *, ggml_tensor *, int64_t, int64_t, int64_t, size_t, size_t, size_t);
static ggml_tensor *(*g_permute)(ggml_context *, ggml_tensor *, int, int, int, int);
static ggml_tensor *(*g_rope)(ggml_context *, ggml_tensor *, ggml_tensor *, ggml_tensor *, int, int, int, float,
                              float, float, float, float, float);
static ggml_cgraph *(*g_graph_of)(ggml_context *, size_t, bool);
static device_t (*b_reg_get)(reg_t, size_t);
static backend_t (*b_dev_init)(device_t, const char *);
static const char *(*b_dev_desc)(device_t);

static backend_t cpu, gpu;
static int failures, cases;

static void hung(int sig)
{
    (void)sig;
    static const char m[] = "  HUNG: it took too long\n";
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

// --- a whole model ---------------------------------------------------------

enum { LAYERS = 80, KEPT = 24, NODES = 8192, CELLS_OF = 256, I32 = 26 };

struct made {
    const char *name;
    ggml_tensor *t;
    int whole; // what the next layer reads: there with or without fusion
};

struct model {
    gguf_context *file;
    FILE *data;
    int64_t embd, heads, kv_heads, ff, layers, vocab;
    float base, eps;
};

struct running {
    ggml_context *weights_ctx, *ctx;
    buffer_t weights, buffer;
    ggml_tensor *input, *positions, *mask, *out_id;
    ggml_tensor *norm1[LAYERS], *norm2[LAYERS], *q[LAYERS], *k[LAYERS], *v[LAYERS], *qb[LAYERS], *kb[LAYERS],
        *vb[LAYERS], *o[LAYERS], *up[LAYERS], *gate[LAYERS], *down[LAYERS], *cache_k, *cache_v, *norm, *output;
    struct made made[LAYERS * KEPT];
    int count;
    ggml_cgraph *graph;
};

static uint32_t number_of(struct model *m, const char *key)
{
    int64_t id = f_key(m->file, key);
    if (id < 0) {
        printf("no %s in the file: not a model of the Qwen2 family\n", key);
        exit(2);
    }
    return f_u32(m->file, id);
}

static ggml_tensor *weight(struct model *m, ggml_context *ctx, const char *name, int64_t w, int64_t h)
{
    int64_t id = f_tensor(m->file, name);
    if (id < 0) {
        printf("no tensor %s\n", name);
        exit(2);
    }
    int64_t ne[4] = {w, h, 1, 1};
    return g_new(ctx, f_type(m->file, id), 4, ne);
}

static void read_weight(struct model *m, const char *name, ggml_tensor *t)
{
    size_t bytes = g_nbytes(t);
    void *p = malloc(bytes);
    long at = (long)(f_data(m->file) + f_offset(m->file, f_tensor(m->file, name)));
    if (!p || fseek(m->data, at, SEEK_SET) != 0 || fread(p, 1, bytes, m->data) != bytes) {
        printf("cannot read %s\n", name);
        exit(2);
    }
    b_set(t, p, 0, bytes);
    free(p);
}

// Every weight, once to declare it and once more to read it.
static void weights(struct model *m, struct running *r, int read)
{
    static const struct {
        const char *name;
        size_t at;
    } per_layer[] = {
        {"attn_norm.weight", offsetof(struct running, norm1)}, {"ffn_norm.weight", offsetof(struct running, norm2)},
        {"attn_q.weight", offsetof(struct running, q)},        {"attn_k.weight", offsetof(struct running, k)},
        {"attn_v.weight", offsetof(struct running, v)},        {"attn_q.bias", offsetof(struct running, qb)},
        {"attn_k.bias", offsetof(struct running, kb)},         {"attn_v.bias", offsetof(struct running, vb)},
        {"attn_output.weight", offsetof(struct running, o)},   {"ffn_up.weight", offsetof(struct running, up)},
        {"ffn_gate.weight", offsetof(struct running, gate)},   {"ffn_down.weight", offsetof(struct running, down)},
    };
    int64_t e = m->embd, kv = e / m->heads * m->kv_heads;
    const int64_t shape[][2] = {{e, 1}, {e, 1}, {e, e}, {e, kv}, {e, kv}, {e, 1},
                                {kv, 1}, {kv, 1}, {e, e}, {e, m->ff}, {e, m->ff}, {m->ff, e}};
    char name[64];
    for (int l = 0; l < m->layers; l++)
        for (size_t i = 0; i < sizeof per_layer / sizeof *per_layer; i++) {
            ggml_tensor **t = (ggml_tensor **)((char *)r + per_layer[i].at) + l;
            snprintf(name, sizeof name, "blk.%d.%s", l, per_layer[i].name);
            if (read)
                read_weight(m, name, *t);
            else
                *t = weight(m, r->weights_ctx, name, shape[i][0], shape[i][1]);
        }
    const char *out = f_tensor(m->file, "output.weight") >= 0 ? "output.weight" : "token_embd.weight";
    if (read) {
        read_weight(m, "output_norm.weight", r->norm);
        read_weight(m, out, r->output);
    } else {
        r->norm = weight(m, r->weights_ctx, "output_norm.weight", e, 1);
        r->output = weight(m, r->weights_ctx, out, e, m->vocab);
    }
}

static ggml_tensor *keep(struct running *r, const char *name, ggml_tensor *t, int is_whole)
{
    r->made[r->count++] = (struct made){name, t, is_whole};
    return t;
}

// llama.cpp's graph for Qwen2 with flash attention, for `n` tokens at once
// into an empty cache of CELLS_OF cells.
static void build(struct model *m, struct running *r, int n)
{
    struct ggml_init_params params = {64 << 20, NULL, true};
    ggml_context *c = r->ctx = g_init(params);
    int64_t e = m->embd, head = e / m->heads, kv = head * m->kv_heads, layers = m->layers;
    r->input = g_new(c, F32, 2, (int64_t[]){e, n});
    r->positions = g_new(c, I32, 1, (int64_t[]){n});
    r->mask = g_new(c, F16, 2, (int64_t[]){CELLS_OF, n});
    r->out_id = g_new(c, I32, 1, (int64_t[]){1});
    r->cache_k = g_new(c, F16, 2, (int64_t[]){kv * CELLS_OF, layers});
    r->cache_v = g_new(c, F16, 2, (int64_t[]){kv * CELLS_OF, layers});
    r->graph = g_graph_of(c, NODES, false);
    r->count = 0;
    size_t row = g_row_size(F16, kv), layer = row * CELLS_OF;
    ggml_tensor *in = r->input;
    for (int l = 0; l < layers; l++) {
        ggml_tensor *x = keep(r, "attention norm", g_mul(c, g_norm(c, in, m->eps), r->norm1[l]), 0);
        ggml_tensor *q = keep(r, "q", g_add(c, g_mul_mat(c, r->q[l], x), r->qb[l]), 0);
        ggml_tensor *k = keep(r, "k", g_add(c, g_mul_mat(c, r->k[l], x), r->kb[l]), 0);
        ggml_tensor *v = keep(r, "v", g_add(c, g_mul_mat(c, r->v[l], x), r->vb[l]), 0);
        // GGML_ROPE_TYPE_NEOX
        q = keep(r, "q turned (rope)", g_rope(c, g_shape3(c, q, head, m->heads, n), r->positions, NULL, (int)head, 2,
                                              32768, m->base, 1, 0, 1, 32, 1), 0);
        k = keep(r, "k turned (rope)", g_rope(c, g_shape3(c, k, head, m->kv_heads, n), r->positions, NULL,
                                              (int)head, 2, 32768, m->base, 1, 0, 1, 32, 1), 0);
        ggml_tensor *to_k = g_view2(c, r->cache_k, kv, n, row, layer * (size_t)l);
        ggml_tensor *to_v = g_view2(c, r->cache_v, kv, n, row, layer * (size_t)l);
        g_expand(r->graph, q);
        g_expand(r->graph, g_cpy(c, g_shape2(c, k, kv, n), to_k));
        g_expand(r->graph, g_cpy(c, v, to_v));
        size_t one = g_row_size(F16, head);
        k = g_permute(c, g_view3(c, r->cache_k, head, m->kv_heads, CELLS_OF, one, row, layer * (size_t)l), 0, 2, 1, 3);
        v = g_permute(c, g_view3(c, r->cache_v, head, m->kv_heads, CELLS_OF, one, row, layer * (size_t)l), 0, 2, 1, 3);
        x = g_flash(c, g_permute(c, q, 0, 2, 1, 3), k, v, r->mask, 1.0f / sqrtf((float)head), 0, 0);
        g_prec(x, 10); // GGML_PREC_F32
        keep(r, "flash attention", x, 0);
        x = keep(r, "attention out", g_mul_mat(c, r->o[l], g_shape2(c, x, e, n)), 0);
        if (l == layers - 1) { // only the last token goes on
            x = g_rows(c, x, r->out_id);
            in = g_rows(c, in, r->out_id);
        }
        ggml_tensor *mid = keep(r, "plus the input", g_add(c, x, in), 1);
        x = keep(r, "feed-forward norm", g_mul(c, g_norm(c, mid, m->eps), r->norm2[l]), 0);
        ggml_tensor *up = keep(r, "up", g_mul_mat(c, r->up[l], x), 0);
        ggml_tensor *gate = keep(r, "gate", g_mul_mat(c, r->gate[l], x), 0);
        x = keep(r, "up by gate (swiglu)", g_swiglu(c, gate, up), 0);
        x = keep(r, "down", g_mul_mat(c, r->down[l], x), 0);
        in = keep(r, "LAYER OUT", g_add(c, x, mid), 1);
    }
    ggml_tensor *x = keep(r, "final norm", g_mul(c, g_norm(c, in, m->eps), r->norm), 0);
    g_expand(r->graph, keep(r, "logits", g_mul_mat(c, r->output, x), 1));
}

static int start_model(struct model *m, struct running *r, backend_t on)
{
    struct ggml_init_params params = {16 << 20, NULL, true};
    r->weights_ctx = g_init(params);
    weights(m, r, 0);
    r->weights = b_alloc(r->weights_ctx, on);
    if (!r->weights)
        return 0;
    weights(m, r, 1);
    return 1;
}

static int compute(struct model *m, struct running *r, backend_t on, const float *input, int n)
{
    build(m, r, n);
    r->buffer = b_alloc(r->ctx, on);
    if (!r->buffer)
        return 0;
    size_t cells = (size_t)n * CELLS_OF;
    float *f = malloc(cells * 4);
    uint16_t *h = malloc(cells * 2);
    void *zero = calloc(1, g_nbytes(r->cache_k));
    int32_t *at = malloc((size_t)n * 4), last = n - 1;
    if (!f || !h || !zero || !at)
        exit(2);
    for (int i = 0; i < n; i++) {
        at[i] = i;
        for (int c = 0; c < CELLS_OF; c++)
            f[i * CELLS_OF + c] = c <= i ? 0.0f : -INFINITY;
    }
    g_to_f16(f, h, (int64_t)cells);
    b_set(r->input, input, 0, g_nbytes(r->input));
    b_set(r->positions, at, 0, g_nbytes(r->positions));
    b_set(r->mask, h, 0, g_nbytes(r->mask));
    b_set(r->out_id, &last, 0, 4);
    b_set(r->cache_k, zero, 0, g_nbytes(r->cache_k));
    b_set(r->cache_v, zero, 0, g_nbytes(r->cache_v));
    free(f);
    free(h);
    free(zero);
    free(at);
    return b_compute(on, r->graph) == 0;
}

static void done(struct running *r)
{
    if (r->buffer)
        b_buffer_free(r->buffer);
    r->buffer = NULL;
    g_free(r->ctx);
}

static int most_likely(const float *p, size_t n)
{
    size_t best = 0;
    for (size_t i = 1; i < n; i++)
        if (!(p[i] <= p[best]))
            best = i;
    return (int)best;
}

// "What is the capital of France? Answer with one word." as Qwen2.5's own
// chat template writes it.
static const int32_t prompt[] = {151644, 8948,  198,   2610,  525, 1207, 16948, 11,   3465,   553,    54364,
                                 14817,  13,    1446,  525,   264, 10950, 17847, 13,  151645, 198,    151644,
                                 872,    198,   3838,  374,   279, 6722, 315,   9625, 30,     21806,  448,
                                 825,    3409,  13,    151645, 198, 151644, 77091, 198};

static void model(const char *path)
{
    static struct running on_cpu, on_gpu;
    struct model m;
    memset(&m, 0, sizeof m);
    m.file = f_open(path, (struct gguf_init_params){true, NULL});
    m.data = fopen(path, "rb");
    if (!m.file || !m.data) {
        printf("cannot open %s\n", path);
        exit(2);
    }
    m.embd = number_of(&m, "qwen2.embedding_length");
    m.heads = number_of(&m, "qwen2.attention.head_count");
    m.kv_heads = number_of(&m, "qwen2.attention.head_count_kv");
    m.ff = number_of(&m, "qwen2.feed_forward_length");
    m.layers = number_of(&m, "qwen2.block_count");
    int64_t id = f_key(m.file, "qwen2.rope.freq_base");
    m.base = id >= 0 ? f_f32(m.file, id) : 1000000.0f;
    id = f_key(m.file, "qwen2.attention.layer_norm_rms_epsilon");
    m.eps = id >= 0 ? f_f32(m.file, id) : 1e-6f;
    id = f_key(m.file, "tokenizer.ggml.tokens");
    m.vocab = id >= 0 ? (int64_t)f_arr_n(m.file, id) : 0;
    if (m.layers > LAYERS || m.vocab < 1) {
        printf("%d layers and %d tokens: not a model this knows\n", (int)m.layers, (int)m.vocab);
        exit(2);
    }
    const char *off = getenv("GGML_CUDA_DISABLE_FUSION");
    int all = off && *off && strcmp(off, "0");
    printf("%d layers of %d, %d heads over %d, %s\n", (int)m.layers, (int)m.embd, (int)m.heads, (int)m.kv_heads,
           all ? "nothing fused: every tensor compared" : "as llama.cpp runs it: what each layer hands on");

    // The embeddings are looked up on the CPU, as ollama leaves them there.
    enum { MOST = sizeof prompt / sizeof *prompt };
    float *input = malloc((size_t)m.embd * MOST * 4);
    ggml_context *ctx = g_init((struct ggml_init_params){4 << 20, NULL, true});
    ggml_tensor *table = weight(&m, ctx, "token_embd.weight", m.embd, m.vocab);
    ggml_tensor *tokens = g_new(ctx, I32, 1, (int64_t[]){MOST});
    ggml_tensor *looked = g_rows(ctx, table, tokens);
    ggml_cgraph *graph = g_graph(ctx);
    g_expand(graph, looked);
    buffer_t buffer = b_alloc(ctx, cpu);
    if (!input || !buffer)
        exit(2);
    read_weight(&m, "token_embd.weight", table);
    int32_t ids[MOST];
    for (int i = 0; i < MOST; i++)
        ids[i] = prompt[i] % (int32_t)m.vocab;
    b_set(tokens, ids, 0, sizeof ids);
    b_compute(cpu, graph);
    b_get(looked, input, 0, (size_t)m.embd * MOST * 4);
    b_buffer_free(buffer);
    g_free(ctx);

    alarm(300);
    if (!start_model(&m, &on_cpu, cpu) || !start_model(&m, &on_gpu, gpu)) {
        printf("no memory for the weights\n");
        exit(2);
    }
    static const int lengths[] = {8, 12, 16, MOST};
    for (int i = 0; i < 4; i++) {
        int n = lengths[i], first = 1, wrong = 0, lines = 0;
        alarm(300);
        cases++;
        printf("  %2d tokens: ", n);
        fflush(stdout);
        if (!compute(&m, &on_cpu, cpu, input, n) || !compute(&m, &on_gpu, gpu, input, n)) {
            printf("NOT RUN\n");
            failures++;
            done(&on_cpu);
            done(&on_gpu);
            continue;
        }
        int token[2] = {0, 0};
        double most = 0;
        for (int t = 0; t < on_cpu.count; t++) {
            struct made *a = &on_cpu.made[t], *b = &on_gpu.made[t];
            if (!all && !a->whole)
                continue;
            size_t bytes = g_nbytes(a->t), count = bytes / 4, nan = 0, at = 0;
            float *want = malloc(bytes), *got = malloc(bytes);
            if (!want || !got)
                exit(2);
            b_get(a->t, want, 0, bytes);
            b_get(b->t, got, 0, bytes);
            // By token: the first one's activations are hundreds of times the
            // others', and would hide an error in those.
            int layer = t / 15, one = t >= on_cpu.count - 2 || (layer == m.layers - 1 && t % 15 >= 8);
            size_t width = count / (size_t)(one ? 1 : n);
            double err = 0, sum = 0, nmse = 0, worst = -1, big = 0;
            for (size_t k = 0; k < count; k++) {
                double d = isfinite(got[k]) ? fabs((double)got[k] - want[k]) : INFINITY;
                nan += !isfinite(got[k]);
                err += isfinite(got[k]) ? d * d : 0;
                sum += (double)want[k] * want[k];
                big = fabs(want[k]) > big ? fabs(want[k]) : big;
                if (d > worst) {
                    worst = d;
                    at = k;
                }
                if ((k + 1) % width == 0) {
                    double row = err / (sum > 0 ? sum : 1);
                    nmse = row > nmse ? row : nmse;
                    err = sum = 0;
                }
            }
            int bad = nan || nmse > 0.1;
            wrong += bad;
            most = nmse > most ? nmse : most;
            // From the first wrong one, a few in a row show how it spreads.
            if (bad && lines < 12) {
                if (first)
                    printf("WRONG\n");
                first = 0;
                lines++;
                if (t < on_cpu.count - 2)
                    printf("      layer %2d %-20s", layer, a->name);
                else
                    printf("      %-29s", a->name);
                printf(" error %.1e, %zu NaN of %zu; worst at token %zu, number %zu: %g, not %g (largest %g)\n", nmse,
                       nan, count, at / width, at % width, got[at], want[at], big);
            }
            if (t == on_cpu.count - 1) {
                token[0] = most_likely(want, count);
                token[1] = most_likely(got, count);
            }
            free(want);
            free(got);
        }
        if (!wrong)
            printf("ok, largest error %.1e, ", most);
        else
            printf("      %d tensors wrong, ", wrong);
        printf("next token %d on the CPU, %d on the GPU\n", token[0], token[1]);
        failures += wrong != 0;
        done(&on_cpu);
        done(&on_gpu);
    }
    alarm(0);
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
        printf("usage: ggml-ops OLLAMA_LIB_DIR BACKEND_SO mmq|flash|blas-f32|blas-f16|attention [DEVICE]\n"
               "       ggml-ops OLLAMA_LIB_DIR BACKEND_SO model DEVICE FILE\n");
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
    if (!strcmp(group, "model")) {
        GET(f_open, "gguf_init_from_file");
        GET(f_key, "gguf_find_key");
        GET(f_u32, "gguf_get_val_u32");
        GET(f_f32, "gguf_get_val_f32");
        GET(f_arr_n, "gguf_get_arr_n");
        GET(f_tensor, "gguf_find_tensor");
        GET(f_offset, "gguf_get_tensor_offset");
        GET(f_data, "gguf_get_data_offset");
        GET(f_type, "gguf_get_tensor_type");
        GET(g_rows, "ggml_get_rows");
        GET(g_norm, "ggml_rms_norm");
        GET(g_mul, "ggml_mul");
        GET(g_add, "ggml_add");
        GET(g_swiglu, "ggml_swiglu_split");
        GET(g_cpy, "ggml_cpy");
        GET(g_shape2, "ggml_reshape_2d");
        GET(g_shape3, "ggml_reshape_3d");
        GET(g_view2, "ggml_view_2d");
        GET(g_view3, "ggml_view_3d");
        GET(g_permute, "ggml_permute");
        GET(g_rope, "ggml_rope_ext");
        GET(g_graph_of, "ggml_new_graph_custom");
    }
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
    } else if (!strcmp(group, "model") && argc > 5) {
        model(argv[5]);
    } else {
        printf("ggml-ops: no group %s\n", group);
        return 2;
    }
    printf("%s: %d of %d wrong\n", group, failures, cases);
    return failures != 0;
}
