// kvm-hello-riscv64: the smallest /dev/kvm client for riscv64, to test
// Eclipse's KVM on RISC-V (H extension).
//
// A VM with 64 KiB of RAM at guest-physical 0, one vCPU in VS-mode with
// translation off, starting at 0x1000 with a1 = the opaque word 0x1234:
//
//   sb 'K' -> [0x100000]            KVM_EXIT_MMIO write, 1 byte
//   lw t2, [0x100004]               MMIO read, we answer 0x5a5a1234
//   sw t2 -> [0x100008]             must come back as 0x5a5a1234
//   lhu t3, [0x10000a]              MMIO read of 2 bytes, we answer 0xbeef
//   sd t3 -> [0x100010]             0xbeef, zero-extended
//   ld [0x4000] -> [0x100018]       a value the host wrote, read back
//   SBI BASE get_spec_version -> [0x100020]   1.0 (0x1000000)
//   legacy putchar 'R'              KVM_EXIT_RISCV_SBI; we answer 0x77,
//                                   which comes back in a0 -> [0x100028]
//   SBI TIME set_timer 1 ms ahead, sie.STIE, wfi until sip.STIP
//                                   -> [0x100030] (0x20)
//   s1 = 0xcafe                     read back with KVM_GET_ONE_REG
//   SBI SRST shutdown               KVM_EXIT_SYSTEM_EVENT shutdown
//
// Prints "kvm-hello: PASS" or what went wrong (`-v`: every exit). Test tool:
// C is fine here.
//
// Build: riscv64-linux-gnu-gcc -static -O2 -o kvm-hello-riscv64 kvm-hello-riscv64.c

#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define MEM_SIZE 0x10000
#define CODE 0x1000

// Global symbols: aarch64 gcc reaches a local asm label through a GOT
// entry against the section, which made both ends the same address.
extern const uint8_t guest_start[], guest_end[];
__asm__(".pushsection .rodata\n"
        ".globl guest_start\n"
        ".globl guest_end\n"
        ".balign 4\n"
        ".option push\n"
        ".option norvc\n"
        "guest_start:\n"
        "  li t0, 0x100000\n"
        "  li t1, 'K'\n"
        "  sb t1, 0(t0)\n"
        "  lw t2, 4(t0)\n"
        "  sw t2, 8(t0)\n"
        "  lhu t3, 10(t0)\n"
        "  sd t3, 16(t0)\n"
        "  li t4, 0x4000\n"
        "  ld t5, 0(t4)\n"
        "  sd t5, 24(t0)\n"
        "  li a7, 0x10\n"
        "  li a6, 0\n"
        "  ecall\n"
        "  sw a1, 32(t0)\n"
        "  li a7, 1\n"
        "  li a0, 'R'\n"
        "  ecall\n"
        "  sd a0, 40(t0)\n"
        "  rdtime a0\n"
        "  li t6, 10000\n"
        "  add a0, a0, t6\n"
        "  li a7, 0x54494d45\n"
        "  li a6, 0\n"
        "  ecall\n"
        "  li t6, 0x20\n"
        "  csrs sie, t6\n"
        "1: csrr s0, sip\n"
        "  andi s0, s0, 0x20\n"
        "  bnez s0, 2f\n"
        "  wfi\n"
        "  j 1b\n"
        "2: sd s0, 48(t0)\n"
        "  li s1, 0xcafe\n"
        "  li a7, 0x53525354\n"
        "  li a6, 0\n"
        "  li a0, 0\n"
        "  li a1, 0\n"
        "  ecall\n"
        "3: j 3b\n"
        "guest_end:\n"
        ".option pop\n"
        ".popsection\n");

static int fails;
#define CHECK(c, ...)                                                          \
    do {                                                                       \
        if (!(c)) {                                                            \
            printf("kvm-hello: FAIL: " __VA_ARGS__);                           \
            printf("\n");                                                      \
            fails++;                                                           \
        }                                                                      \
    } while (0)

static void die(const char *what) {
    printf("kvm-hello: FAIL: %s: %s\n", what, strerror(errno));
    exit(1);
}

#define CORE_REG(x)                                                            \
    (KVM_REG_RISCV | KVM_REG_SIZE_U64 | KVM_REG_RISCV_CORE |                   \
     (offsetof(struct kvm_riscv_core, x) / sizeof(unsigned long)))
#define CONFIG_REG(x)                                                          \
    (KVM_REG_RISCV | KVM_REG_SIZE_U64 | KVM_REG_RISCV_CONFIG |                 \
     (offsetof(struct kvm_riscv_config, x) / sizeof(unsigned long)))

static uint64_t get_reg(int vcpu, uint64_t id) {
    uint64_t v = 0;
    struct kvm_one_reg r = {.id = id, .addr = (uint64_t)(uintptr_t)&v};
    if (ioctl(vcpu, KVM_GET_ONE_REG, &r) < 0)
        die("KVM_GET_ONE_REG");
    return v;
}

static void set_reg(int vcpu, uint64_t id, uint64_t v) {
    struct kvm_one_reg r = {.id = id, .addr = (uint64_t)(uintptr_t)&v};
    if (ioctl(vcpu, KVM_SET_ONE_REG, &r) < 0)
        die("KVM_SET_ONE_REG");
}

struct mmio {
    uint64_t addr;
    uint32_t len;
    int write;
    uint64_t data;
};
static const struct mmio want[] = {
    {0x100000, 1, 1, 'K'},
    {0x100004, 4, 0, 0x5a5a1234},
    {0x100008, 4, 1, 0x5a5a1234},
    {0x10000a, 2, 0, 0xbeef},
    {0x100010, 8, 1, 0xbeef},
    {0x100018, 8, 1, 0x1122334455667788ull},
    {0x100020, 4, 1, 0x1000000},
    {0x100028, 8, 1, 0x77},
    {0x100030, 8, 1, 0x20},
};
#define NWANT (sizeof(want) / sizeof(want[0]))

int main(int argc, char **argv) {
    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    if (kvm < 0)
        die("open /dev/kvm");
    CHECK(ioctl(kvm, KVM_GET_API_VERSION, 0) == KVM_API_VERSION, "API version");
    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    if (vm < 0)
        die("KVM_CREATE_VM");

    uint8_t *mem = mmap(NULL, MEM_SIZE, PROT_READ | PROT_WRITE,
                        MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    if (mem == MAP_FAILED)
        die("mmap guest memory");
    memcpy(mem + CODE, guest_start, guest_end - guest_start);
    CHECK(guest_end - guest_start > 16 &&
              memcmp(mem + CODE, guest_start, guest_end - guest_start) == 0,
          "the guest's code did not land in its memory");
    *(uint64_t *)(mem + 0x4000) = 0x1122334455667788ull;
    struct kvm_userspace_memory_region region = {
        .slot = 0,
        .guest_phys_addr = 0,
        .memory_size = MEM_SIZE,
        .userspace_addr = (uint64_t)(uintptr_t)mem,
    };
    if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &region) < 0)
        die("KVM_SET_USER_MEMORY_REGION");

    int vcpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    if (vcpu < 0)
        die("KVM_CREATE_VCPU");
    uint64_t isa = get_reg(vcpu, CONFIG_REG(isa));
    CHECK(isa & (1 << ('i' - 'a')), "isa 0x%llx", (unsigned long long)isa);
    set_reg(vcpu, CORE_REG(regs.pc), CODE);
    set_reg(vcpu, CORE_REG(regs.a1), 0x1234);
    set_reg(vcpu, CORE_REG(mode), KVM_RISCV_MODE_S);
    CHECK(get_reg(vcpu, CORE_REG(regs.pc)) == CODE, "pc read back");

    int mmap_size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    struct kvm_run *run =
        mmap(NULL, mmap_size, PROT_READ | PROT_WRITE, MAP_SHARED, vcpu, 0);
    if (run == MAP_FAILED)
        die("mmap kvm_run");

    // `kvm-hello -v`: every exit on stderr, for a guest that hangs.
    int verbose = argc > 1 && strcmp(argv[1], "-v") == 0;
    if (verbose)
        fprintf(stderr, "kvm-hello: vCPU ready, running\n");
    unsigned step = 0, sbi = 0, done = 0;
    for (int n = 0; n < 1000 && !done; n++) {
        if (ioctl(vcpu, KVM_RUN, 0) < 0) {
            if (errno == EINTR)
                continue;
            die("KVM_RUN");
        }
        if (verbose)
            fprintf(stderr, "kvm-hello: exit %u\n", run->exit_reason);
        switch (run->exit_reason) {
        case KVM_EXIT_MMIO: {
            if (step >= NWANT) {
                CHECK(0, "unexpected MMIO at 0x%llx", (unsigned long long)run->mmio.phys_addr);
                done = 1;
                break;
            }
            const struct mmio *w = &want[step++];
            CHECK(run->mmio.phys_addr == w->addr && run->mmio.len == w->len &&
                      !!run->mmio.is_write == w->write,
                  "MMIO %u: got %s 0x%llx len %u, want %s 0x%llx len %u", step - 1,
                  run->mmio.is_write ? "write" : "read",
                  (unsigned long long)run->mmio.phys_addr, run->mmio.len,
                  w->write ? "write" : "read", (unsigned long long)w->addr, w->len);
            if (w->write) {
                uint64_t v = 0;
                memcpy(&v, run->mmio.data, run->mmio.len <= 8 ? run->mmio.len : 8);
                CHECK(v == w->data, "MMIO write %u: 0x%llx, want 0x%llx", step - 1,
                      (unsigned long long)v, (unsigned long long)w->data);
            } else {
                memcpy(run->mmio.data, &w->data, 8);
            }
            break;
        }
        case KVM_EXIT_RISCV_SBI:
            sbi++;
            CHECK(run->riscv_sbi.extension_id == 1 && run->riscv_sbi.args[0] == 'R',
                  "SBI exit ext %lu arg 0x%lx", run->riscv_sbi.extension_id,
                  run->riscv_sbi.args[0]);
            run->riscv_sbi.ret[0] = 0x77;
            break;
        case KVM_EXIT_SYSTEM_EVENT:
            CHECK(run->system_event.type == KVM_SYSTEM_EVENT_SHUTDOWN,
                  "system event %u", run->system_event.type);
            done = 1;
            break;
        case KVM_EXIT_INTERNAL_ERROR:
            CHECK(0, "internal error %u", run->internal.suberror);
            done = 1;
            break;
        default:
            CHECK(0, "exit reason %u", run->exit_reason);
            done = 1;
        }
    }
    CHECK(done, "guest never shut down");
    CHECK(step == NWANT, "%u of %zu MMIO exits", step, NWANT);
    CHECK(sbi == 1, "%u SBI exits", sbi);
    CHECK(get_reg(vcpu, CORE_REG(regs.s1)) == 0xcafe, "s1");
    printf(fails ? "kvm-hello: FAIL (%d)\n" : "kvm-hello: PASS\n", fails);
    return fails != 0;
}
