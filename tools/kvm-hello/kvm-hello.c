// kvm-hello: the smallest /dev/kvm client, to test Eclipse's KVM (phase 3).
//
// Builds a VM with 64 KiB of RAM, one vCPU in 32-bit paged protected mode
// (paged because QEMU's TCG emulation of AMD's NPT skips the nested table
// while the guest has paging off), and runs:
//
//   0x1000: mov al,'K' / out 0x10,al     -> KVM_EXIT_IO out, data 'K'
//           in al,0x11                   -> KVM_EXIT_IO in, we answer 0x5a
//           out 0x12,al                  -> must come back as 0x5a
//           xor eax,eax / cpuid          -> answered by the kernel from SET_CPUID2
//           mov [0x3000],ebx             -> a write the host sees in its mapping
//           mov eax,[0x4000] / out 0x13,eax -> a value the host wrote, read back
//           hlt                          -> KVM_EXIT_HLT
//
// Prints "kvm-hello: PASS" or what went wrong. Test tool: C is fine here.
//
// Build: gcc -static -O2 -o kvm-hello kvm-hello.c

#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <unistd.h>

#define MEM_SIZE 0x10000

static const uint8_t code[] = {
    0xb0, 'K',                          // mov al, 'K'
    0xe6, 0x10,                         // out 0x10, al
    0xe4, 0x11,                         // in al, 0x11
    0xe6, 0x12,                         // out 0x12, al
    0x31, 0xc0,                         // xor eax, eax
    0x0f, 0xa2,                         // cpuid
    0x89, 0x1d, 0x00, 0x30, 0x00, 0x00, // mov [0x3000], ebx
    0xa1, 0x00, 0x40, 0x00, 0x00,       // mov eax, [0x4000]
    0xe7, 0x13,                         // out 0x13, eax
    0xf4,                               // hlt
};

static int fail(const char *what) {
  printf("kvm-hello: FAIL %s (errno %d %s)\n", what, errno, strerror(errno));
  return 1;
}

int main(void) {
  int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
  if (kvm < 0)
    return fail("open /dev/kvm");
  int api = ioctl(kvm, KVM_GET_API_VERSION, 0);
  if (api != 12) {
    printf("kvm-hello: FAIL api version %d\n", api);
    return 1;
  }
  printf("kvm-hello: api %d, user memory cap %d, mmap size %d\n", api,
         ioctl(kvm, KVM_CHECK_EXTENSION, KVM_CAP_USER_MEMORY),
         ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0));

  // The supported CPUID: must have leaf 0 and the hypervisor bit in leaf 1.
  struct {
    struct kvm_cpuid2 h;
    struct kvm_cpuid_entry2 e[128];
  } cpuid = {.h.nent = 128};
  if (ioctl(kvm, KVM_GET_SUPPORTED_CPUID, &cpuid) < 0)
    return fail("KVM_GET_SUPPORTED_CPUID");
  int hv = 0;
  for (unsigned i = 0; i < cpuid.h.nent; i++)
    if (cpuid.e[i].function == 1 && (cpuid.e[i].ecx >> 31))
      hv = 1;
  printf("kvm-hello: %u supported CPUID entries, hypervisor bit %d\n",
         cpuid.h.nent, hv);

  int vm = ioctl(kvm, KVM_CREATE_VM, 0);
  if (vm < 0)
    return fail("KVM_CREATE_VM");

  uint8_t *mem = mmap(NULL, MEM_SIZE, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
  if (mem == MAP_FAILED)
    return fail("mmap guest memory");
  memcpy(mem + 0x1000, code, sizeof(code));
  *(uint32_t *)(mem + 0x2000) = 0x83; // PDE 0: 4 MiB page at 0, RW, present
  *(uint32_t *)(mem + 0x4000) = 0xcafe1234;

  struct kvm_userspace_memory_region region = {
      .slot = 0,
      .guest_phys_addr = 0,
      .memory_size = MEM_SIZE,
      .userspace_addr = (uint64_t)(uintptr_t)mem,
  };
  if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &region) < 0)
    return fail("KVM_SET_USER_MEMORY_REGION");

  int vcpu = ioctl(vm, KVM_CREATE_VCPU, 0);
  if (vcpu < 0)
    return fail("KVM_CREATE_VCPU");
  int run_size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
  struct kvm_run *run =
      mmap(NULL, run_size, PROT_READ | PROT_WRITE, MAP_SHARED, vcpu, 0);
  if (run == MAP_FAILED)
    return fail("mmap kvm_run");

  // CPUID leaf 0 answers 0x12345678 in EBX.
  struct {
    struct kvm_cpuid2 h;
    struct kvm_cpuid_entry2 e[1];
  } mine = {.h.nent = 1};
  mine.e[0].function = 0;
  mine.e[0].eax = 1;
  mine.e[0].ebx = 0x12345678;
  if (ioctl(vcpu, KVM_SET_CPUID2, &mine) < 0)
    return fail("KVM_SET_CPUID2");

  struct kvm_sregs sregs;
  if (ioctl(vcpu, KVM_GET_SREGS, &sregs) < 0)
    return fail("KVM_GET_SREGS");
  printf("kvm-hello: reset CS %04x base %llx, CR0 %llx\n", sregs.cs.selector,
         (unsigned long long)sregs.cs.base, (unsigned long long)sregs.cr0);
  struct kvm_segment flat = {
      .base = 0, .limit = 0xffffffff, .selector = 0x10, .type = 3,
      .present = 1, .dpl = 0, .db = 1, .s = 1, .l = 0, .g = 1,
  };
  sregs.ds = sregs.es = sregs.fs = sregs.gs = sregs.ss = flat;
  flat.selector = 0x08;
  flat.type = 11;
  sregs.cs = flat;
  sregs.cr0 = 0x80000011; // PG | ET | PE
  sregs.cr3 = 0x2000;
  sregs.cr4 = 0x10; // PSE
  sregs.efer = 0;
  if (ioctl(vcpu, KVM_SET_SREGS, &sregs) < 0)
    return fail("KVM_SET_SREGS");

  struct kvm_regs regs = {.rip = 0x1000, .rflags = 2, .rsp = 0x8000};
  if (ioctl(vcpu, KVM_SET_REGS, &regs) < 0)
    return fail("KVM_SET_REGS");

  int ok_out = 0, ok_in = 0, ok_read = 0;
  for (int trips = 0; trips < 32; trips++) {
    if (ioctl(vcpu, KVM_RUN, 0) < 0)
      return fail("KVM_RUN");
    uint8_t *data = (uint8_t *)run + run->io.data_offset;
    switch (run->exit_reason) {
    case KVM_EXIT_IO:
      if (run->io.direction == KVM_EXIT_IO_OUT && run->io.port == 0x10) {
        ok_out = data[0] == 'K';
        printf("kvm-hello: out 0x10 '%c'\n", data[0]);
      } else if (run->io.direction == KVM_EXIT_IO_IN && run->io.port == 0x11) {
        data[0] = 0x5a;
      } else if (run->io.port == 0x12) {
        ok_in = data[0] == 0x5a;
        printf("kvm-hello: out 0x12 %#x\n", data[0]);
      } else if (run->io.port == 0x13 && run->io.size == 4) {
        ok_read = *(uint32_t *)data == 0xcafe1234;
        printf("kvm-hello: out 0x13 %#x\n", *(uint32_t *)data);
      } else {
        printf("kvm-hello: FAIL unexpected io port %#x dir %d size %d\n",
               run->io.port, run->io.direction, run->io.size);
        return 1;
      }
      break;
    case KVM_EXIT_HLT: {
      uint32_t cpuid_ebx = *(uint32_t *)(mem + 0x3000);
      ioctl(vcpu, KVM_GET_REGS, &regs);
      printf("kvm-hello: hlt at rip %llx, cpuid ebx %#x\n",
             (unsigned long long)regs.rip, cpuid_ebx);
      struct {
        struct kvm_msrs h;
        struct kvm_msr_entry e[1];
      } msrs = {.h.nmsrs = 1};
      msrs.e[0].index = 0xc0000080; // EFER
      int got = ioctl(vcpu, KVM_GET_MSRS, &msrs);
      int ok = ok_out && ok_in && ok_read && cpuid_ebx == 0x12345678 &&
               regs.rip == 0x1000 + sizeof(code) && got == 1;
      printf("kvm-hello: %s (out %d in %d read %d msrs %d efer %llx)\n",
             ok ? "PASS" : "FAIL", ok_out, ok_in, ok_read, got,
             (unsigned long long)msrs.e[0].data);
      return ok ? 0 : 1;
    }
    default:
      printf("kvm-hello: FAIL exit reason %u (hw %llx)\n", run->exit_reason,
             (unsigned long long)run->hw.hardware_exit_reason);
      return 1;
    }
  }
  printf("kvm-hello: FAIL no hlt after 32 exits\n");
  return 1;
}
