// kvm-hello-arm64: the smallest /dev/kvm client for aarch64, to test
// Eclipse's KVM on ARM (EL2, nVHE).
//
// A VM with 64 KiB of RAM at guest-physical 0, one vCPU (generic v8 target,
// PSCI 0.2) at EL1h with the MMU off, starting at 0x1000:
//
//   strb 'K' -> [0x100000]          KVM_EXIT_MMIO write, 1 byte (nothing is
//                                   mapped at 1 MiB)
//   ldr  w3, [0x100004]             MMIO read, we answer 0x5a5a1234
//   str  w3, [0x100008]             must come back as 0x5a5a1234
//   ldrh w3, [0x10000a]             MMIO read of 2 bytes, we answer 0xbeef
//   str  x3, [0x100010]             8-byte write: 0xbeef, zero-extended
//   ldr  x5, [0x4000]; str x5, [0x100018]   a value the host wrote, read back
//   mpidr_el1 -> [0x3000], id_aa64pfr0_el1 -> [0x3008]   seen in the host's
//                                   mapping (MPIDR bit 31; no GIC system
//                                   registers offered)
//   hvc PSCI_VERSION -> [0x100020]  PSCI 1.0 (0x10000)
//   virtual timer 1 ms ahead, wfi until CNTV_CTL.ISTATUS -> [0x100028]
//                                   (5: enabled + fired); user space hears
//                                   the timer's line through
//                                   device_irq_level on a KVM_EXIT_INTR
//   x10 = 0xcafe                    read back with KVM_GET_ONE_REG
//   hvc PSCI SYSTEM_OFF             KVM_EXIT_SYSTEM_EVENT shutdown
//
// Prints "kvm-hello: PASS" or what went wrong (`-v`: every exit). Test tool:
// C is fine here.
//
// Build: aarch64-linux-gnu-gcc -static -O2 -o kvm-hello-arm64 kvm-hello-arm64.c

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
        "guest_start:\n"
        "  movz x1, #0x10, lsl #16\n"
        "  mov w2, #'K'\n"
        "  strb w2, [x1]\n"
        "  ldr w3, [x1, #4]\n"
        "  str w3, [x1, #8]\n"
        "  ldrh w3, [x1, #0xa]\n"
        "  str x3, [x1, #0x10]\n"
        "  mov x4, #0x4000\n"
        "  ldr x5, [x4]\n"
        "  str x5, [x1, #0x18]\n"
        "  mov x6, #0x3000\n"
        "  mrs x7, mpidr_el1\n"
        "  str x7, [x6]\n"
        "  mrs x7, id_aa64pfr0_el1\n"
        "  str x7, [x6, #8]\n"
        "  movz w0, #0x8400, lsl #16\n"
        "  hvc #0\n"
        "  str w0, [x1, #0x20]\n"
        "  mrs x8, cntvct_el0\n"
        "  add x8, x8, #0x10, lsl #12\n"
        "  msr cntv_cval_el0, x8\n"
        "  mov x9, #1\n"
        "  msr cntv_ctl_el0, x9\n"
        "  isb\n"
        "1: mrs x9, cntv_ctl_el0\n"
        "  tbnz x9, #2, 2f\n"
        "  wfi\n"
        "  b 1b\n"
        "2: str x9, [x1, #0x28]\n"
        "  msr cntv_ctl_el0, xzr\n"
        "  isb\n"
        "  movz x10, #0xcafe\n"
        "  movz w0, #0x8400, lsl #16\n"
        "  movk w0, #8\n"
        "  hvc #0\n"
        "3: b 3b\n"
        "guest_end:\n"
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
    (KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE |                     \
     (offsetof(struct kvm_regs, x) / sizeof(uint32_t)))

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

// The MMIO exits the guest makes, in order.
struct mmio {
    uint64_t addr;
    uint32_t len;
    int write;
    uint64_t data; // written: expected; read: our answer
};
static const struct mmio want[] = {
    {0x100000, 1, 1, 'K'},
    {0x100004, 4, 0, 0x5a5a1234},
    {0x100008, 4, 1, 0x5a5a1234},
    {0x10000a, 2, 0, 0xbeef},
    {0x100010, 8, 1, 0xbeef},
    {0x100018, 8, 1, 0x1122334455667788ull},
    {0x100020, 4, 1, 0x10000},
    {0x100028, 8, 1, 5},
};
#define NWANT (sizeof(want) / sizeof(want[0]))

int main(int argc, char **argv) {
    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    if (kvm < 0)
        die("open /dev/kvm");
    CHECK(ioctl(kvm, KVM_GET_API_VERSION, 0) == KVM_API_VERSION, "API version");
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_ARM_PSCI_0_2) > 0, "no PSCI 0.2");
    CHECK(ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_ARM_USER_IRQ) > 0, "no USER_IRQ");
    int ipa = ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_ARM_VM_IPA_SIZE);
    CHECK(ipa >= 32, "IPA size %d", ipa);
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
    struct kvm_vcpu_init init;
    if (ioctl(vm, KVM_ARM_PREFERRED_TARGET, &init) < 0)
        die("KVM_ARM_PREFERRED_TARGET");
    init.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
    if (ioctl(vcpu, KVM_ARM_VCPU_INIT, &init) < 0)
        die("KVM_ARM_VCPU_INIT");
    struct kvm_reg_list probe = {.n = 0};
    CHECK(ioctl(vcpu, KVM_GET_REG_LIST, &probe) < 0 && errno == E2BIG && probe.n > 0,
          "KVM_GET_REG_LIST probe");
    set_reg(vcpu, CORE_REG(regs.pc), CODE);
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
    unsigned step = 0, intr = 0, timer_seen = 0, done = 0;
    for (int n = 0; n < 1000 && !done; n++) {
        if (ioctl(vcpu, KVM_RUN, 0) < 0) {
            if (errno != EINTR)
                die("KVM_RUN");
            // The timer's line changed: device_irq_level says how.
            intr++;
            if (run->s.regs.device_irq_level & KVM_ARM_DEV_EL1_VTIMER)
                timer_seen = 1;
            continue;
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
    CHECK(timer_seen, "timer line never reported (%u EINTR)", intr);
    CHECK(get_reg(vcpu, CORE_REG(regs.regs[10])) == 0xcafe, "x10");
    uint64_t mpidr = *(uint64_t *)(mem + 0x3000);
    uint64_t pfr0 = *(uint64_t *)(mem + 0x3008);
    CHECK(mpidr >> 31 & 1, "MPIDR 0x%llx", (unsigned long long)mpidr);
    CHECK((pfr0 >> 24 & 0xf) == 0, "ID_AA64PFR0 GIC field in 0x%llx",
          (unsigned long long)pfr0);
    printf("kvm-hello: mpidr 0x%llx pfr0 0x%llx, %u timer exits\n",
           (unsigned long long)mpidr, (unsigned long long)pfr0, intr);
    printf(fails ? "kvm-hello: FAIL (%d)\n" : "kvm-hello: PASS\n", fails);
    return fails != 0;
}
