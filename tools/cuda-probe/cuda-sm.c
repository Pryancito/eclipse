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
//   hold       the same, kept there for a while before it is read: what
//              something else writes over it, or a context switch loses, shows
//   regs       200 registers for each thread, so the whole register file
//   diverge    the threads of a warp each going round a different number of
//              times, registers only
//   wide       `hold`, written and read 16 bytes at a time, as the compiler
//              saves registers
//   jump       a call and its return, nothing kept in memory
//   level      a function that calls itself, all threads to the same depth:
//              return addresses, which live in local memory
//   calls      the same, each thread to a different depth
//
// and, only when they are named:
//
//   stack256, stack1024, stack2048, stack4096, stack16384
//              so many bytes of local memory for each thread, written and read
//              over and over in another order each time: a small one never
//              leaves the SM's cache, large ones make the driver hand out
//              more. One wrong word of each SM is printed, with what should
//              have been there
//   depth1, depth2, depth4, depth7
//              `level`, to that depth
//
// The parts `level` is made of, each by itself:
//
//   apart      threads part ways inside a function, and meet again
//   nested     a function calls another: two returns, nothing in memory
//   twocalls   a function calls another twice, and keeps values meanwhile
//   ifcall     half of the threads make a call, the others wait for them
//   table      a jump to an address looked up in a table
//   saveret    a function that calls itself and never parts its threads: the
//              return address goes to local memory and comes back
//   savebar    the same with threads that could part: the register that says
//              who waits for whom goes to local memory too
//
// A step that ends in an error says nothing of where, so it is run again on
// half of the SMs, and on half of those, down to the ones that fail. Each time
// in another process: CUDA gives the same error for ever in one that got it.
//
// Wrong always on one SM in the steps that use only registers: that SM, or
// how it is powered. Wrong only in `local` or `calls`: the memory behind it,
// which is the kernel's to map.
//
// Usage: cuda-sm [SECONDS [STEP...]]   for each step (3), only the steps
// named and in that order. Every GPU in turn;
// CUDA_VISIBLE_DEVICES picks them as usual. Status 1 when a block was wrong.
//
//        cuda-sm --healthy   a few seconds for each GPU. Prints the GPUs that
// compute right, as CUDA_VISIBLE_DEVICES takes them, and says why the others
// do not on stderr. Status 0 when all do, 1 when some do not, 2 or 3 the same
// with some that could not be tested (no memory left), which are printed too,
// and anything else when nothing could be told. eclipse-ollama asks this before
// it starts ollama.
//
// Build on Eclipse OS itself: cc -O2 -o /tmp/cuda-sm tools/cuda-probe/cuda-sm.c -ldl
#include <dlfcn.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

typedef unsigned long long u64;

static int (*c_init)(unsigned);
static int (*c_count)(int *);
static int (*c_get)(int *, int);
static int (*c_name)(char *, int, int);
static int (*c_pci)(char *, int, int);
static int (*c_attribute)(int *, int, int);
static int (*c_uuid)(unsigned char *, int);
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

// Every kernel is (out, turns, low, high): out[2 * block] is the sum of what its threads
// got and out[2 * block + 1] the SM; the notes come after.
// Blocks on an SM below `low` or not below `high` do nothing and add 65536
// to it. %r1 is the thread, %r2 the block, %r3
// the turns, %r9 the thread's result.
#define HEAD(name) ".visible .entry " name PARAMS_AND_REGS
#define PARAMS_AND_REGS                                                                                                \
    "(.param .u64 out, .param .u32 turns, .param .u32 low, .param .u32 high)\n{\n"                                                \
    ".reg .b32 %r<40>;\n.reg .u64 %d<12>;\n.reg .f32 %f<16>;\n.reg .f16 %h<8>;\n.reg .pred %p<8>;\n"
#define START                                                                                                          \
    "mov.u32 %r1, %tid.x;\nmov.u32 %r2, %ctaid.x;\nld.param.u32 %r3, [turns];\nmov.u32 %r9, 0;\nmov.u32 %r4, 0;\n"         \
    "mov.u32 %r33, 0;\nmov.u32 %r31, %smid;\nld.param.u32 %r32, [low];\nld.param.u32 %r34, [high];\n"                   \
    "setp.lt.u32 %p4, %r31, %r32;\nsetp.ge.u32 %p5, %r31, %r34;\nor.pred %p4, %p4, %p5;\n"                             \
    "@%p4 mov.u32 %r33, 65536;\n@%p4 bra done;\n"
#define FINISH                                                                                                         \
    "done:\nld.param.u64 %d1, [out];\ncvta.to.global.u64 %d1, %d1;\nmul.wide.u32 %d2, %r2, 8;\nadd.s64 %d1, %d1, %d2;\n"      \
    "atom.global.add.u32 %r30, [%d1], %r9;\nadd.u32 %r31, %r31, %r33;\nst.global.u32 [%d1+4], %r31;\nret;\n}\n"
#define AGAIN "add.u32 %r4, %r4, 1;\nsetp.lt.u32 %p1, %r4, %r3;\n@%p1 bra turn;\n"

// Every thread writes 1 KiB of its own local memory, and then counts the words
// that are not what it wrote.
#define OWN(what, at)                                                                                                  \
    what ":\n"                                                                                                         \
    "mad.lo.u32 %r11, %r2, 256, %r1;\nmad.lo.u32 %r12, %r11, 256, %r10;\nadd.u32 %r12, %r12, " at ";\n"                  \
    "mul.lo.u32 %r12, %r12, -1640531527;\nshl.b32 %r13, %r10, 2;\nmov.u32 %r14, own;\nadd.u32 %r13, %r13, %r14;\n"
#define PUT(at)                                                                                                        \
    "mov.u32 %r10, 0;\n" OWN("put", at)                                                                                \
    "st.local.u32 [%r13], %r12;\nadd.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 256;\n@%p2 bra put;\n"
#define TAKE(at)                                                                                                       \
    "mov.u32 %r10, 0;\n" OWN("get", at)                                                                                \
    "ld.local.u32 %r15, [%r13];\nsetp.ne.u32 %p3, %r15, %r12;\nselp.u32 %r16, 1, 0, %p3;\n"                            \
    "add.u32 %r9, %r9, %r16;\nadd.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 256;\n@%p2 bra get;\n"
#define WIDE(what)                                                                                                     \
    "mov.u32 %r10, 0;\n" what ":\n"                                                                                     \
    "mad.lo.u32 %r11, %r2, 256, %r1;\nmad.lo.u32 %r12, %r11, 256, %r10;\nmul.lo.u32 %r12, %r12, -1640531527;\n"         \
    "xor.b32 %r22, %r12, 1431655765;\nadd.u32 %r23, %r12, 7919;\nnot.b32 %r24, %r12;\n"                               \
    "shl.b32 %r13, %r10, 4;\nmov.u32 %r14, own;\nadd.u32 %r13, %r13, %r14;\n"
#define CALL(depth) START "turn:\n" depth CALL_F
#define CALL_F                                                                                                         \
    "add.u32 %r11, %r9, %r1;\n"                                                                  \
    "{\n.param .b32 n1;\n.param .b32 x1;\n.param .b32 b1;\nst.param.b32 [n1], %r10;\nst.param.b32 [x1], %r11;\n"     \
    "call.uni (b1), f, (n1, x1);\nld.param.b32 %r9, [b1];\n}\n" AGAIN FINISH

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
    "turn:\n" PUT("%r4") "bar.sync 0;\n" TAKE("%r4") AGAIN FINISH

    HEAD("hold") ".local .align 4 .b8 own[1024];\n" START
    PUT("0") "mov.u32 %r20, %r1;\n"
    "turn:\n"
    "mad.lo.u32 %r20, %r20, 1664525, 1013904223;\nshr.u32 %r21, %r20, 13;\nxor.b32 %r20, %r20, %r21;\n"
    AGAIN
    TAKE("0")
    // Never true, but the compiler cannot know: the wait stays.
    "setp.eq.u32 %p2, %r20, %r4;\nsetp.eq.u32 %p3, %r3, 0;\nand.pred %p2, %p2, %p3;\n@%p2 add.u32 %r9, %r9, 1;\n"
    FINISH

    HEAD("wide") ".local .align 16 .b8 own[1024];\n" START
    WIDE("put") "st.local.v4.b32 [%r13], {%r12, %r22, %r23, %r24};\n"
    "add.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 64;\n@%p2 bra put;\n"
    "mov.u32 %r20, %r1;\n"
    "turn:\n"
    "mad.lo.u32 %r20, %r20, 1664525, 1013904223;\nshr.u32 %r21, %r20, 13;\nxor.b32 %r20, %r20, %r21;\n"
    AGAIN
    WIDE("get") "ld.local.v4.b32 {%r15, %r16, %r17, %r18}, [%r13];\n"
    "xor.b32 %r15, %r15, %r12;\nxor.b32 %r16, %r16, %r22;\nxor.b32 %r17, %r17, %r23;\nxor.b32 %r18, %r18, %r24;\n"
    "or.b32 %r15, %r15, %r16;\nor.b32 %r17, %r17, %r18;\nor.b32 %r15, %r15, %r17;\n"
    "setp.ne.u32 %p3, %r15, 0;\nselp.u32 %r16, 1, 0, %p3;\nadd.u32 %r9, %r9, %r16;\n"
    "add.u32 %r10, %r10, 1;\nsetp.lt.u32 %p2, %r10, 64;\n@%p2 bra get;\n"
    "setp.eq.u32 %p2, %r20, %r4;\nsetp.eq.u32 %p3, %r3, 0;\nand.pred %p2, %p2, %p3;\n@%p2 add.u32 %r9, %r9, 1;\n"
    FINISH

    // Two ways through each turn, and as many turns as the thread's place in
    // its warp says.
    HEAD("diverge") START
    "turn:\n"
    "and.b32 %r10, %r1, 31;\nadd.u32 %r11, %r9, %r1;\n"
    "more:\n"
    "and.b32 %r12, %r11, 1;\nsetp.eq.u32 %p2, %r12, 0;\n@%p2 bra even;\n"
    "mad.lo.u32 %r11, %r11, 1664525, 1013904223;\nbra next;\n"
    "even:\nshr.u32 %r12, %r11, 7;\nxor.b32 %r11, %r11, %r12;\nadd.u32 %r11, %r11, 1640531527;\n"
    "next:\n"
    "setp.eq.u32 %p3, %r10, 0;\nsub.u32 %r10, %r10, 1;\n@!%p3 bra more;\n"
    "mov.u32 %r9, %r11;\n"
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
    ".visible .func (.param .b32 back) leaf(.param .b32 x)\n{\n"
    ".reg .u32 %r<4>;\nld.param.u32 %r1, [x];\nmad.lo.u32 %r1, %r1, 1664525, 1013904223;\nshr.u32 %r2, %r1, 13;\n"
    "xor.b32 %r1, %r1, %r2;\nst.param.b32 [back], %r1;\nret;\n}\n"
    HEAD("jump") START
    "add.u32 %r9, %r1, 12345;\n"
    "turn:\n"
    "{\n.param .b32 x1;\n.param .b32 b1;\nst.param.b32 [x1], %r9;\n"
    "call.uni (b1), leaf, (x1);\nld.param.b32 %r9, [b1];\n}\n"
    AGAIN FINISH
    HEAD("level") CALL("mov.u32 %r10, 11;\n")
    HEAD("calls") CALL("and.b32 %r10, %r1, 7;\nadd.u32 %r10, %r10, 4;\n");

enum { REGS = 200 };

enum { RESULTS = 2 * BLOCKS + 4 * SMS };

// A wrong word: what was read, what was written there, its thread and place,
// and its block. One for each SM, after the results.
struct note {
    unsigned got, want, where, block;
};

static const unsigned stacks[] = {256, 1024, 2048, 4096, 16384};
static const unsigned depths[] = {1, 2, 4, 7};

#define FUNCTION(name, body)                                                                                           \
    ".visible .func (.param .b32 back) " name "(.param .b32 n, .param .b32 x);\n"                                       \
    ".visible .func (.param .b32 back) " name "(.param .b32 n, .param .b32 x)\n{\n"                                     \
    ".reg .b32 %r<10>;\n.reg .pred %p<4>;\nld.param.u32 %r1, [n];\nld.param.u32 %r2, [x];\n" body                      \
    "st.param.b32 [back], %r2;\nret;\n}\n"
#define TO(name, n, x, back)                                                                                           \
    "{\n.param .b32 n1;\n.param .b32 x1;\n.param .b32 b1;\nst.param.b32 [n1], " n ";\nst.param.b32 [x1], " x ";\n"      \
    "call.uni (b1), " name ", (n1, x1);\nld.param.b32 " back ", [b1];\n}\n"
#define MIX "mad.lo.u32 %r2, %r2, 1664525, %r1;\nshr.u32 %r3, %r2, 13;\nxor.b32 %r2, %r2, %r3;\n"
#define RECURSE(branch)                                                                                                \
    "mov.u32 %r5, %r2;\nsetp.eq.u32 %p1, %r1, 0;\n@%p1 " branch " end;\n" MIX "sub.u32 %r4, %r1, 1;\n"
#define PART(name, function, n)                                                                                        \
    HEAD(name) START "turn:\n" n "add.u32 %r11, %r9, %r1;\n" TO(function, "%r10", "%r11", "%r9") AGAIN FINISH

static const char parts[] =
    FUNCTION("part_leaf", MIX)
    FUNCTION("part_apart", "and.b32 %r4, %r1, 1;\nsetp.eq.u32 %p1, %r4, 0;\n@%p1 bra even;\n"
                           "more:\n" MIX "sub.u32 %r1, %r1, 1;\nsetp.gt.s32 %p2, %r1, 0;\n@%p2 bra more;\nbra end;\n"
                           "even:\nmul.lo.u32 %r2, %r2, 77;\nadd.u32 %r2, %r2, %r1;\nend:\n")
    FUNCTION("part_nested", "mov.u32 %r5, %r2;\n" TO("part_leaf", "%r1", "%r2", "%r6") "mad.lo.u32 %r2, %r6, 3, %r5;\n")
    FUNCTION("part_two", "mov.u32 %r5, %r2;\n" TO("part_leaf", "%r1", "%r2", "%r6")
                         TO("part_leaf", "%r5", "%r6", "%r7")
                         "mad.lo.u32 %r2, %r6, 3, %r5;\nadd.u32 %r2, %r2, %r7;\n")
    FUNCTION("part_ret", RECURSE("bra.uni") TO("part_ret", "%r4", "%r2", "%r6") "mad.lo.u32 %r2, %r6, 3, %r5;\nend:\n")
    FUNCTION("part_bar", RECURSE("bra") TO("part_bar", "%r4", "%r2", "%r6") "mad.lo.u32 %r2, %r6, 3, %r5;\nend:\n")
    PART("apart", "part_apart", "and.b32 %r10, %r1, 7;\n")
    PART("nested", "part_nested", "and.b32 %r10, %r1, 7;\n")
    PART("twocalls", "part_two", "and.b32 %r10, %r1, 7;\n")
    PART("saveret", "part_ret", "mov.u32 %r10, 2;\n")
    PART("savebar", "part_bar", "mov.u32 %r10, 2;\n")
    HEAD("ifcall") START
    "turn:\nand.b32 %r10, %r1, 1;\nsetp.eq.u32 %p2, %r10, 0;\n@%p2 bra over;\n"
    TO("part_leaf", "%r1", "%r9", "%r9")
    "over:\nadd.u32 %r9, %r9, %r1;\n"
    AGAIN FINISH
    HEAD("table") START
    "add.u32 %r9, %r1, 12345;\n"
    "turn:\nadd.u32 %r10, %r4, %r1;\nand.b32 %r10, %r10, 3;\n"
    "ways: .branchtargets way0, way1, way2, way3;\nbrx.idx %r10, ways;\n"
    "way0:\nmad.lo.u32 %r9, %r9, 1664525, 7;\nbra met;\n"
    "way1:\nshr.u32 %r11, %r9, 13;\nxor.b32 %r9, %r9, %r11;\nbra met;\n"
    "way2:\nmad.lo.u32 %r9, %r9, 69069, 1;\nbra met;\n"
    "way3:\nshl.b32 %r11, %r9, 5;\nxor.b32 %r9, %r9, %r11;\nadd.u32 %r9, %r9, 99;\n"
    "met:\n"
    AGAIN FINISH;

// `ptx` and the kernels that are written here. In `regs` each register takes in
// the next one, round and round.
static char *program(void)
{
    size_t room = sizeof ptx + 262144, at = sizeof ptx - 1;
    char *p = malloc(room);
    if (!p)
        exit(2);
    memcpy(p, ptx, sizeof ptx);
#define ADD(...) at += (size_t)snprintf(p + at, room - at, __VA_ARGS__)
    ADD("%s", HEAD("regs") ".reg .b32 %v<200>;\n" START);
    for (int i = 0; i < REGS; i++)
        ADD("mad.lo.u32 %%v%d, %%r1, %d, %d;\n", i, 2 * i + 40503, i * 7919);
    ADD("turn:\n");
    for (int i = 0; i < REGS; i++)
        ADD("mad.lo.u32 %%v%d, %%v%d, 1664525, %%v%d;\n", i, i, (i + 1) % REGS);
    ADD("%s", AGAIN);
    for (int i = 0; i < REGS; i++)
        ADD("mad.lo.u32 %%r9, %%r9, 16777619, %%v%d;\n", i);
    ADD("%s", FINISH);
    for (size_t i = 0; i < sizeof depths / sizeof *depths; i++)
        ADD(".visible .entry depth%u%s%sturn:\nmov.u32 %%r10, %u;\n%s", depths[i], PARAMS_AND_REGS, START, depths[i],
            CALL_F);
    ADD("%s", parts);
    // Written from place `turn` on and read from 0 on, so the compiler cannot
    // keep the words in registers.
    for (size_t i = 0; i < sizeof stacks / sizeof *stacks; i++) {
        unsigned n = stacks[i] / 4;
        ADD(".visible .entry stack%u%s", stacks[i], PARAMS_AND_REGS);
        ADD(".local .align 16 .b8 own[%u];\n%smov.u32 %%r14, own;\nmad.lo.u32 %%r20, %%r2, 256, %%r1;\n"
            "mul.lo.u32 %%r20, %%r20, 65599;\nturn:\nmov.u32 %%r10, 0;\nput:\nadd.u32 %%r11, %%r10, %%r4;\n"
            "and.b32 %%r11, %%r11, %u;\n",
            stacks[i], START, n - 1);
        for (int get = 0; get < 2; get++) {
            if (get)
                ADD("mov.u32 %%r10, 0;\nget:\nmov.u32 %%r11, %%r10;\n");
            ADD("add.u32 %%r12, %%r20, %%r11;\nmad.lo.u32 %%r12, %%r12, -1640531527, %%r4;\n"
                "shl.b32 %%r13, %%r11, 2;\nadd.u32 %%r13, %%r13, %%r14;\n");
            if (!get)
                ADD("st.local.u32 [%%r13], %%r12;\n");
            else
                ADD("ld.local.u32 %%r15, [%%r13];\nsetp.eq.u32 %%p3, %%r15, %%r12;\n@%%p3 bra fine;\n"
                    "add.u32 %%r9, %%r9, 1;\nld.param.u64 %%d3, [out];\ncvta.to.global.u64 %%d3, %%d3;\n"
                    "mul.wide.u32 %%d4, %%r31, 16;\nadd.s64 %%d3, %%d3, %%d4;\nshl.b32 %%r16, %%r1, 16;\n"
                    "or.b32 %%r16, %%r16, %%r11;\nst.global.v4.b32 [%%d3+%d], {%%r15, %%r12, %%r16, %%r2};\nfine:\n",
                    8 * BLOCKS);
            ADD("add.u32 %%r10, %%r10, 1;\nsetp.lt.u32 %%p2, %%r10, %u;\n@%%p2 bra %s;\n", n, get ? "get" : "put");
        }
        ADD("%s%s", AGAIN, FINISH);
    }
    return p;
}

static const struct {
    const char *name;
    unsigned turns;
} steps[] = {{"int", 20000}, {"fp32", 20000}, {"fp16", 20000}, {"tensor", 10000},
             {"shared", 100}, {"local", 20},  {"hold", 200000}, {"regs", 200},
             {"diverge", 1000}, {"wide", 200000}, {"jump", 3000}, {"level", 300}, {"calls", 300},
             {"depth1", 2000}, {"depth2", 1000}, {"depth4", 600}, {"depth7", 400}, {"apart", 2000}, {"nested", 2000}, {"twocalls", 2000},
             {"ifcall", 2000}, {"table", 2000}, {"saveret", 1000}, {"savebar", 1000},
             {"stack256", 3000}, {"stack1024", 500}, {"stack2048", 200}, {"stack4096", 100},
             {"stack16384", 10}};
enum { STEPS = sizeof steps / sizeof *steps, USUAL = 13 };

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

// A context with `program` in it and room for the results.
struct place {
    void *ctx, *module;
    u64 out;
};

static int enter(struct place *p, int dev)
{
    static char *text;
    char log[2048] = "";
    int what[] = {5, 6}; // CU_JIT_ERROR_LOG_BUFFER and its size
    void *with[] = {log, (void *)sizeof log};
    if (!text)
        text = program();
    alarm(60);
    if (ok("cuCtxCreate", c_ctx_create(&p->ctx, 0, dev)) &&
        ok("cuModuleLoadDataEx", c_load(&p->module, text, 2, what, with)) &&
        ok("cuMemAlloc", c_alloc(&p->out, RESULTS * 4)))
        return 1;
    printf("%s\n", log);
    return 0;
}

static unsigned got[RESULTS];

// One launch, its results in `got`: 0, or the error and the call it came from.
static int launch(struct place *p, int s, const int sms[2], const char **from)
{
    void *f;
    int e;
    unsigned turns = steps[s].turns;
    int low = sms[0], high = sms[1];
    void *args[] = {&p->out, &turns, &low, &high};
    alarm(60);
    memset(got, 0, sizeof got);
    *from = "cuModuleGetFunction";
    e = c_function(&f, p->module, steps[s].name);
    if (!e) {
        *from = "cuMemcpyHtoD";
        e = c_htod(p->out, got, sizeof got);
    }
    if (!e) {
        *from = "cuLaunchKernel";
        e = c_launch(f, BLOCKS, 1, 1, THREADS, 1, 1, 0, NULL, args, NULL);
    }
    if (!e) {
        *from = "cuCtxSynchronize";
        e = c_sync();
    }
    if (!e) {
        *from = "cuMemcpyDtoH";
        e = c_dtoh(got, p->out, sizeof got);
    }
    return e;
}

enum { RIGHT, WRONG, ENDED = 3, CANNOT = 4 };

// Whether an error says that the GPU went wrong (CUDA has those from 700 to
// 719), and not that something was missing to run at all.
static int of_the_gpu(int e)
{
    return e >= 700 && e < 720;
}

static int run(int s, int dev, double seconds)
{
    static unsigned wrong[SMS], ran[SMS];
    static struct note notes[SMS];
    struct place p;
    step = steps[s].name;
    memset(wrong, 0, sizeof wrong);
    memset(ran, 0, sizeof ran);
    if (!enter(&p, dev))
        return CANNOT;
    unsigned want = 0;
    int rounds = 0, bad_rounds = 0;
    double t0 = now();
    do {
        const char *from;
        int e = launch(&p, s, (int[]){0, SMS}, &from);
        if (e) {
            ok(from, e);
            printf("          in round %d\n", rounds + 1);
            return of_the_gpu(e) ? ENDED : CANNOT;
        }
        if (!rounds)
            want = agreed(got);
        int bad = 0;
        for (int b = 0; b < BLOCKS; b++) {
            unsigned sm = got[2 * b + 1] % SMS;
            ran[sm]++;
            if (got[2 * b] != want) {
                bad++;
                wrong[sm]++;
                memcpy(&notes[sm], got + 2 * BLOCKS + 4 * sm, sizeof *notes);
            }
        }
        bad_rounds += bad != 0;
        rounds++;
    } while (now() - t0 < seconds);
    alarm(0);
    c_ctx_destroy(p.ctx);
    int sms = 0, all = 0;
    for (int i = 0; i < SMS; i++) {
        sms += ran[i] != 0;
        all += (int)wrong[i];
    }
    printf("  %-10s %4d rounds of %d blocks on %d SMs: %s\n", step, rounds, BLOCKS, sms, all ? "WRONG" : "ok");
    if (all) {
        printf("          %d blocks wrong, in %d rounds:\n", all, bad_rounds);
        for (int i = 0; i < SMS; i++)
            if (wrong[i]) {
                printf("          SM %3d: %u of its %u blocks\n", i, wrong[i], ran[i]);
                if (notes[i].got != notes[i].want)
                    printf("                  block %u, thread %u, word %u: %#x, not %#x\n", notes[i].block,
                           notes[i].where >> 16, notes[i].where & 0xffff, notes[i].got, notes[i].want);
            }
    }
    fflush(stdout);
    return all ? WRONG : RIGHT;
}

static int named(const char *name)
{
    for (int s = 0; s < STEPS; s++)
        if (!strcmp(steps[s].name, name))
            return s;
    fprintf(stderr, "cuda-sm: no step %s\n", name);
    exit(2);
}

// This program again with `args`, to its end: its status.
static int again(char *self, char **args)
{
    int status;
    fflush(stdout);
    pid_t child = fork();
    if (child == 0) {
        execv(self, args);
        _exit(CANNOT);
    }
    if (child < 0 || waitpid(child, &status, 0) < 0)
        return CANNOT;
    return WIFEXITED(status) ? WEXITSTATUS(status) : CANNOT;
}

// Prints each SM from `low` to `high` on which the step ends in an error, and
// says how many.
static int find(char *self, int g, int s, int low, int high)
{
    char gpu[16], from[16], to[16];
    snprintf(gpu, sizeof gpu, "%d", g);
    snprintf(from, sizeof from, "%d", low);
    snprintf(to, sizeof to, "%d", high);
    int e = again(self, (char *[]){self, "--sms", gpu, (char *)steps[s].name, from, to, NULL});
    if (e == RIGHT)
        return 0;
    if (e != ENDED) {
        printf("          SMs %d to %d: not run (status %d)\n", low, high - 1, e);
        return 0;
    }
    if (high - low == 1) {
        printf("          SM %3d ends in the error\n", low);
        return 1;
    }
    int half = (low + high) / 2;
    int bad = find(self, g, s, low, half);
    bad += find(self, g, s, half, high);
    if (!bad)
        printf("          SMs %d to %d: only together\n", low, high - 1);
    return bad ? bad : high - low;
}

// Three times on some SMs only, without a word.
static int some(int s, int dev, const int sms[2])
{
    struct place p;
    const char *from;
    if (!enter(&p, dev))
        return CANNOT;
    for (int i = 0; i < 3; i++)
        if (launch(&p, s, sms, &from))
            return ENDED;
    return RIGHT;
}

// The steps of --healthy, the ones that have found something first.
static const char *const quick[] = {"apart", "savebar", "tensor", "fp16", "fp32", "int", "shared", "local", "regs"};

// Each of them three times, in one context, up to the first that fails.
static int healthy(int dev)
{
    struct place p;
    const char *from;
    if (!enter(&p, dev))
        return CANNOT;
    for (size_t i = 0; i < sizeof quick / sizeof *quick; i++) {
        int s = named(quick[i]);
        step = quick[i];
        for (int round = 0; round < 3; round++) {
            int e = launch(&p, s, (int[]){0, SMS}, &from);
            if (e) {
                ok(from, e);
                return of_the_gpu(e) ? ENDED : CANNOT;
            }
            unsigned want = agreed(got);
            for (int b = 0; b < BLOCKS; b++)
                if (got[2 * b] != want) {
                    printf("  %-7s block %d WRONG on SM %u\n", step, b, got[2 * b + 1]);
                    return WRONG;
                }
        }
    }
    return RIGHT;
}

// Usage: see the top. By itself this program also runs
//   --step GPU STEP SECONDS     one step
//   --sms GPU STEP LOW HIGH     one step on some SMs
//   --healthy GPU               the steps of --healthy on one GPU
int main(int argc, char **argv)
{
    int inner = argc > 4 && !strncmp(argv[1], "--", 2);
    int check = argc > 1 && !strcmp(argv[1], "--healthy");
    double seconds = argc > 1 && !inner ? atof(argv[1]) : 3;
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
    GET(c_attribute, "cuDeviceGetAttribute");
    GET(c_uuid, "cuDeviceGetUuid");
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
    // Only the GPUs go to the output of --healthy.
    int answer = check ? dup(1) : -1;
    if (check && (answer < 0 || dup2(2, 1) < 0))
        return CANNOT;
    if (!ok("cuInit", c_init(0)) || !ok("cuDeviceGetCount", c_count(&count)))
        return CANNOT;
    if (inner) {
        int dev, s = named(argv[3]);
        if (!ok("cuDeviceGet", c_get(&dev, atoi(argv[2]))))
            return CANNOT;
        if (!strcmp(argv[1], "--step"))
            return run(s, dev, atof(argv[4]));
        return argc > 5 ? some(s, dev, (int[]){atoi(argv[4]), atoi(argv[5])}) : CANNOT;
    }
    if (check && argc > 2) {
        int dev;
        return ok("cuDeviceGet", c_get(&dev, atoi(argv[2]))) ? healthy(dev) : CANNOT;
    }
    for (int g = 0, good = 0; check && g < count; g++) {
        int dev;
        char gpu[16];
        unsigned char id[16];
        if (!ok("cuDeviceGet", c_get(&dev, g)) || !ok("cuDeviceGetUuid", c_uuid(id, dev)))
            return CANNOT;
        snprintf(gpu, sizeof gpu, "%d", g);
        int e = again(argv[0], (char *[]){argv[0], "--healthy", gpu, NULL});
        int bad = e == WRONG || e == ENDED;
        printf("cuda-sm: GPU %d %s\n", g, bad ? "computes WRONG" : e ? "could not be tested" : "ok");
        failed |= bad ? 1 : e ? 2 : 0;
        if (bad)
            continue;
        dprintf(answer, "%sGPU-", good++ ? "," : "");
        for (int i = 0; i < 16; i++)
            dprintf(answer, "%s%02x", i == 4 || i == 6 || i == 8 || i == 10 ? "-" : "", id[i]);
    }
    if (check)
        return fflush(stdout), failed;
    for (int g = 0; g < count; g++) {
        int dev, sms = 0;
        char name[128] = "?", pci[32] = "?";
        if (!ok("cuDeviceGet", c_get(&dev, g)))
            return 2;
        c_name(name, sizeof name, dev);
        c_pci(pci, sizeof pci, dev);
        c_attribute(&sms, 16, dev); // CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT
        printf("GPU %d: %s, %s\n", g, name, pci);
        int asked = argc > 2 ? argc - 2 : USUAL;
        for (int i = 0; i < asked; i++)
        {
            char gpu[16], time[32];
            int s = argc > 2 ? named(argv[2 + i]) : i;
            snprintf(gpu, sizeof gpu, "%d", g);
            snprintf(time, sizeof time, "%g", seconds);
            int e = again(argv[0], (char *[]){argv[0], "--step", gpu, (char *)steps[s].name, time, NULL});
            failed |= e != RIGHT;
            if (e == ENDED && sms > 0)
                printf("          %d of %d SMs\n", find(argv[0], g, s, 0, sms), sms);
            else if (e > WRONG)
                printf("          %s: status %d\n", steps[s].name, e);
        }
    }
    printf("%s\n", failed ? "SOME BLOCKS WRONG" : "all SMs agree");
    return failed;
}
