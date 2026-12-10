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
//           mov dword [0x100000],0xdeadbeef -> KVM_EXIT_MMIO write (nothing
//                                           is mapped at 1 MiB)
//           mov ecx,[0x100004] / out 0x14 -> KVM_EXIT_MMIO read, we answer
//           movzx edx,byte [0x100008] / out 0x15 -> MMIO read of a byte
//           rep outsb (5 bytes, port 0x16) -> one KVM_EXIT_IO with count 5
//           rep insb (4 bytes, port 0x17)  -> count 4, lands in guest memory
//           sti / out 0x19              -> we ask for the interrupt window,
//                                          then KVM_INTERRUPT(0x20): its
//                                          handler does out 0x18 and iret
//           mov eax,[0x4000] / out 0x13,eax -> a value the host wrote, read back
//           mov dr0,0xcafe00 / mov dr7,1 -> the guest's own breakpoint (on an
//           out 0x1a                        address it never runs); the host
//           mov eax,dr0 / out 0x1b,eax      sleeps 50 ms (its ticks re-arm its
//           mov eax,dr7 / out 0x1c,eax      own watchpoints), and DR0 and DR7
//                                           must come back as the guest left
//                                           them, also in KVM_GET_DEBUGREGS
//           CR4.OSXSAVE = 1, cpuid(1)    -> ECX[27] (OSXSAVE) must follow CR4
//                                           though SET_CPUID2 has no leaf 1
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
    0xc7, 0x05, 0x00, 0x00, 0x10, 0x00, // mov dword [0x100000],
    0xef, 0xbe, 0xad, 0xde,             //     0xdeadbeef
    0x8b, 0x0d, 0x04, 0x00, 0x10, 0x00, // mov ecx, [0x100004]
    0x89, 0xc8, 0xe7, 0x14,             // mov eax, ecx; out 0x14, eax
    0x0f, 0xb6, 0x15, 0x08, 0x00, 0x10, 0x00, // movzx edx, byte [0x100008]
    0x89, 0xd0, 0xe7, 0x15,             // mov eax, edx; out 0x15, eax
    0xbe, 0x00, 0x50, 0x00, 0x00,       // mov esi, 0x5000
    0xb9, 0x05, 0x00, 0x00, 0x00,       // mov ecx, 5
    0x66, 0xba, 0x16, 0x00,             // mov dx, 0x16
    0xf3, 0x6e,                         // rep outsb
    0xbf, 0x00, 0x60, 0x00, 0x00,       // mov edi, 0x6000
    0xb9, 0x04, 0x00, 0x00, 0x00,       // mov ecx, 4
    0x66, 0xba, 0x17, 0x00,             // mov dx, 0x17
    0xf3, 0x6c,                         // rep insb
    0xfb,                               // sti
    0xe6, 0x19,                         // out 0x19, al
    0x90, 0x90,                         // nop; nop
    0xa1, 0x00, 0x40, 0x00, 0x00,       // mov eax, [0x4000]
    0xe7, 0x13,                         // out 0x13, eax
    0xb8, 0x00, 0xfe, 0xca, 0x00,       // mov eax, 0xcafe00
    0x0f, 0x23, 0xc0,                   // mov dr0, eax
    0xb8, 0x01, 0x00, 0x00, 0x00,       // mov eax, 1 (L0)
    0x0f, 0x23, 0xf8,                   // mov dr7, eax
    0xe6, 0x1a,                         // out 0x1a, al
    0x0f, 0x21, 0xc0,                   // mov eax, dr0
    0xe7, 0x1b,                         // out 0x1b, eax
    0x0f, 0x21, 0xf8,                   // mov eax, dr7
    0xe7, 0x1c,                         // out 0x1c, eax
    0x0f, 0x20, 0xe0,                   // mov eax, cr4
    0x0d, 0x00, 0x00, 0x04, 0x00,       // or eax, 0x40000 (OSXSAVE)
    0x0f, 0x22, 0xe0,                   // mov cr4, eax
    0xb8, 0x01, 0x00, 0x00, 0x00,       // mov eax, 1
    0x0f, 0xa2,                         // cpuid
    0x89, 0x0d, 0x04, 0x30, 0x00, 0x00, // mov [0x3004], ecx
    0xf4,                               // hlt
};

// Interrupt 0x20's handler, at 0x1200.
static const uint8_t handler[] = {
    0x50,       // push eax
    0xb0, 0x77, // mov al, 0x77
    0xe6, 0x18, // out 0x18, al
    0x58,       // pop eax
    0xcf,       // iret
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
  // Only what the kernel virtualizes: no Intel PT (CPUID.7.EBX[25]) and
  // so no leaf 0x14, or QEMU's -cpu host warns "intel-pt [bit 25]".
  int pt = 0;
  for (unsigned i = 0; i < cpuid.h.nent; i++)
    if ((cpuid.e[i].function == 7 && cpuid.e[i].index == 0 &&
         (cpuid.e[i].ebx >> 25 & 1)) ||
        cpuid.e[i].function == 0x14)
      pt = 1;
  printf("kvm-hello: %u supported CPUID entries, hypervisor bit %d, "
         "intel-pt offered %d\n",
         cpuid.h.nent, hv, pt);
  if (!hv || pt) {
    printf("kvm-hello: FAIL supported CPUID\n");
    return 1;
  }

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
  memcpy(mem + 0x1200, handler, sizeof(handler));
  memcpy(mem + 0x5000, "hello", 5);
  // IDT at 0x7000: vector 0x20 = 32-bit interrupt gate to 0x1200, CS 0x08.
  uint32_t *gate = (uint32_t *)(mem + 0x7000 + 0x20 * 8);
  gate[0] = (0x1200 & 0xffff) | (0x08 << 16);
  gate[1] = (0x1200 & 0xffff0000) | 0x8e00;
  // GDT at 0x7800: null, flat code, flat data (IRET reloads CS from it).
  uint64_t *gdt = (uint64_t *)(mem + 0x7800);
  gdt[1] = 0x00cf9b000000ffffULL;
  gdt[2] = 0x00cf93000000ffffULL;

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
  sregs.gdt.base = 0x7800;
  sregs.gdt.limit = 23;
  sregs.idt.base = 0x7000;
  sregs.idt.limit = 0x21 * 8 - 1;
  if (ioctl(vcpu, KVM_SET_SREGS, &sregs) < 0)
    return fail("KVM_SET_SREGS");

  struct kvm_regs regs = {.rip = 0x1000, .rflags = 2, .rsp = 0x8000};
  if (ioctl(vcpu, KVM_SET_REGS, &regs) < 0)
    return fail("KVM_SET_REGS");

  // State ioctls round-trip: what QEMU saves and restores.
  static struct kvm_xsave xs;
  struct kvm_fpu fpu;
  struct kvm_xcrs xcrs;
  struct kvm_vcpu_events ev;
  struct kvm_mp_state mp;
  if (ioctl(vcpu, KVM_GET_XSAVE, &xs) < 0 || ioctl(vcpu, KVM_SET_XSAVE, &xs) < 0)
    return fail("KVM_GET/SET_XSAVE");
  if (ioctl(vcpu, KVM_GET_FPU, &fpu) < 0)
    return fail("KVM_GET_FPU");
  printf("kvm-hello: fpu fcw %#x mxcsr %#x\n", fpu.fcw, fpu.mxcsr);
  fpu.fcw = 0x37f;
  if (ioctl(vcpu, KVM_SET_FPU, &fpu) < 0)
    return fail("KVM_SET_FPU");
  if (ioctl(vcpu, KVM_GET_XCRS, &xcrs) < 0 || ioctl(vcpu, KVM_SET_XCRS, &xcrs) < 0)
    return fail("KVM_GET/SET_XCRS");
  printf("kvm-hello: %u xcrs, xcr0 %#llx\n", xcrs.nr_xcrs,
         (unsigned long long)xcrs.xcrs[0].value);
  if (ioctl(vcpu, KVM_GET_VCPU_EVENTS, &ev) < 0 ||
      ioctl(vcpu, KVM_SET_VCPU_EVENTS, &ev) < 0)
    return fail("KVM_GET/SET_VCPU_EVENTS");
  if (ioctl(vcpu, KVM_GET_MP_STATE, &mp) < 0 || ioctl(vcpu, KVM_SET_MP_STATE, &mp) < 0)
    return fail("KVM_GET/SET_MP_STATE");
  // An MXCSR with reserved bits must be refused, not reach XRSTOR.
  xs.region[6] = 0xffffffff;
  if (ioctl(vcpu, KVM_SET_XSAVE, &xs) == 0) {
    printf("kvm-hello: FAIL bad MXCSR accepted\n");
    return 1;
  }

  int ok_out = 0, ok_in = 0, ok_read = 0;
  int ok_mmio_w = 0, ok_mmio_r = 0, ok_movzx = 0, ok_outs = 0, ok_irq = 0;
  int ok_dr0 = 0, ok_dr7 = 0;
  int window = 0;
  for (int trips = 0; trips < 64; trips++) {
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
      } else if (run->io.port == 0x14) {
        ok_mmio_r = *(uint32_t *)data == 0x55aa1234;
        printf("kvm-hello: out 0x14 %#x (MMIO read)\n", *(uint32_t *)data);
      } else if (run->io.port == 0x15) {
        ok_movzx = *(uint32_t *)data == 0x80;
        printf("kvm-hello: out 0x15 %#x (movzx MMIO read)\n", *(uint32_t *)data);
      } else if (run->io.port == 0x16) {
        ok_outs = run->io.count == 5 && memcmp(data, "hello", 5) == 0;
        printf("kvm-hello: rep outsb count %u '%.5s'\n", run->io.count, data);
      } else if (run->io.port == 0x17 && run->io.direction == KVM_EXIT_IO_IN) {
        printf("kvm-hello: rep insb count %u\n", run->io.count);
        memcpy(data, "abcd", run->io.count < 4 ? run->io.count : 4);
      } else if (run->io.port == 0x18) {
        ok_irq = data[0] == 0x77;
        printf("kvm-hello: interrupt handler ran (out 0x18 %#x)\n", data[0]);
      } else if (run->io.port == 0x19) {
        run->request_interrupt_window = 1;
      } else if (run->io.port == 0x1a) {
        usleep(50000);
      } else if (run->io.port == 0x1b && run->io.size == 4) {
        ok_dr0 = *(uint32_t *)data == 0xcafe00;
        printf("kvm-hello: guest dr0 %#x\n", *(uint32_t *)data);
      } else if (run->io.port == 0x1c && run->io.size == 4) {
        ok_dr7 = (*(uint32_t *)data & 0xff) == 1;
        printf("kvm-hello: guest dr7 %#x\n", *(uint32_t *)data);
      } else if (run->io.port == 0x13 && run->io.size == 4) {
        ok_read = *(uint32_t *)data == 0xcafe1234;
        printf("kvm-hello: out 0x13 %#x\n", *(uint32_t *)data);
      } else {
        printf("kvm-hello: FAIL unexpected io port %#x dir %d size %d\n",
               run->io.port, run->io.direction, run->io.size);
        return 1;
      }
      break;
    case KVM_EXIT_MMIO:
      if (run->mmio.is_write) {
        uint32_t v;
        memcpy(&v, run->mmio.data, 4);
        ok_mmio_w = run->mmio.phys_addr == 0x100000 && run->mmio.len == 4 &&
                    v == 0xdeadbeef;
        printf("kvm-hello: MMIO write %#llx len %u %#x\n",
               (unsigned long long)run->mmio.phys_addr, run->mmio.len, v);
      } else {
        uint32_t v = run->mmio.phys_addr == 0x100004 ? 0x55aa1234 : 0x80;
        memcpy(run->mmio.data, &v, 4);
        printf("kvm-hello: MMIO read %#llx len %u\n",
               (unsigned long long)run->mmio.phys_addr, run->mmio.len);
      }
      break;
    case KVM_EXIT_IRQ_WINDOW_OPEN: {
      window = run->ready_for_interrupt_injection && run->if_flag;
      printf("kvm-hello: interrupt window open (ready %d, IF %d)\n",
             run->ready_for_interrupt_injection, run->if_flag);
      struct kvm_interrupt irq = {.irq = 0x20};
      if (ioctl(vcpu, KVM_INTERRUPT, &irq) < 0)
        return fail("KVM_INTERRUPT");
      run->request_interrupt_window = 0;
      break;
    }
    case KVM_EXIT_HLT: {
      uint32_t cpuid_ebx = *(uint32_t *)(mem + 0x3000);
      uint32_t leaf1_ecx = *(uint32_t *)(mem + 0x3004);
      int ok_osxsave = (leaf1_ecx >> 27) & 1;
      printf("kvm-hello: cpuid(1) ecx %#x after CR4.OSXSAVE\n", leaf1_ecx);
      ioctl(vcpu, KVM_GET_REGS, &regs);
      printf("kvm-hello: hlt at rip %llx, cpuid ebx %#x\n",
             (unsigned long long)regs.rip, cpuid_ebx);
      struct {
        struct kvm_msrs h;
        struct kvm_msr_entry e[1];
      } msrs = {.h.nmsrs = 1};
      msrs.e[0].index = 0xc0000080; // EFER
      int got = ioctl(vcpu, KVM_GET_MSRS, &msrs);
      int ok_ins = memcmp(mem + 0x6000, "abcd", 4) == 0;
      struct kvm_debugregs dbg;
      int ok_dbg = ioctl(vcpu, KVM_GET_DEBUGREGS, &dbg) == 0 &&
                   dbg.db[0] == 0xcafe00 && (dbg.dr7 & 0xff) == 1;
      printf("kvm-hello: KVM_GET_DEBUGREGS db0 %#llx dr7 %#llx\n",
             (unsigned long long)dbg.db[0], (unsigned long long)dbg.dr7);
      int ok = ok_out && ok_in && ok_read && cpuid_ebx == 0x12345678 &&
               regs.rip == 0x1000 + sizeof(code) && got == 1 && ok_mmio_w &&
               ok_mmio_r && ok_movzx && ok_outs && ok_ins && window && ok_irq && ok_dr0 &&
               ok_dr7 && ok_dbg && ok_osxsave;
      printf("kvm-hello: %s (out %d in %d read %d msrs %d efer %llx mmio w%d "
             "r%d movzx %d outs %d ins %d window %d irq %d dr0 %d dr7 %d "
             "debugregs %d osxsave %d)\n",
             ok ? "PASS" : "FAIL", ok_out, ok_in, ok_read, got,
             (unsigned long long)msrs.e[0].data, ok_mmio_w, ok_mmio_r,
             ok_movzx, ok_outs, ok_ins, window, ok_irq, ok_dr0, ok_dr7, ok_dbg, ok_osxsave);
      return ok ? 0 : 1;
    }
    default:
      printf("kvm-hello: FAIL exit reason %u (hw %llx)\n", run->exit_reason,
             (unsigned long long)run->hw.hardware_exit_reason);
      return 1;
    }
  }
  printf("kvm-hello: FAIL no hlt after 64 exits\n");
  return 1;
}
