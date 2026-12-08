// kvm-load: how well the host still serves its own threads while vCPUs run
// guests that never stop. Test tool: C is fine here.
//
//   kvm-load VCPUS SECONDS [SPINNERS]
//
// Starts VCPUS vCPUs of one VM, each in a 32-bit paged guest spinning on
// `jmp $` (it never exits on its own: only host interrupts take it out), and
// SPINNERS ordinary threads spinning in user mode. Meanwhile the main thread
// sleeps 5 ms at a time, as udrv-hda's follower and PulseAudio's timer do,
// and says how late each wake-up was: what a sound server sees on a busy
// machine. It also counts how far one ordinary spinner got, to see whether
// the vCPUs leave the CPUs to the rest.
//
// Build: gcc -static -O2 -pthread -o kvm-load kvm-load.c

#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define MEM_SIZE 0x10000

static volatile int stop;
static volatile uint64_t spins[64];
static int vm, kvm, run_size;
static uint64_t exits[64];

static uint64_t now_ns(void) {
  struct timespec t;
  clock_gettime(CLOCK_MONOTONIC, &t);
  return (uint64_t)t.tv_sec * 1000000000ull + t.tv_nsec;
}

static void *vcpu_thread(void *arg) {
  int id = (int)(intptr_t)arg;
  int vcpu = ioctl(vm, KVM_CREATE_VCPU, id);
  if (vcpu < 0) {
    printf("kvm-load: KVM_CREATE_VCPU %d: %s\n", id, strerror(errno));
    return NULL;
  }
  struct kvm_run *run =
      mmap(NULL, run_size, PROT_READ | PROT_WRITE, MAP_SHARED, vcpu, 0);
  struct kvm_sregs s;
  ioctl(vcpu, KVM_GET_SREGS, &s);
  struct kvm_segment flat = {.base = 0, .limit = 0xffffffff, .selector = 0x10,
                             .type = 3, .present = 1, .db = 1, .s = 1, .g = 1};
  s.ds = s.es = s.fs = s.gs = s.ss = flat;
  flat.selector = 0x08;
  flat.type = 11;
  s.cs = flat;
  s.cr0 = 0x80000011;
  s.cr3 = 0x2000;
  s.cr4 = 0x10;
  s.efer = 0;
  ioctl(vcpu, KVM_SET_SREGS, &s);
  struct kvm_regs r = {.rip = 0x1000, .rflags = 2, .rsp = 0x8000};
  ioctl(vcpu, KVM_SET_REGS, &r);
  while (!stop) {
    // A signal-free way out: the guest never exits, so KVM_RUN returns
    // only on immediate_exit, which the main thread sets at the end.
    if (ioctl(vcpu, KVM_RUN, 0) < 0 && errno != EINTR) {
      printf("kvm-load: KVM_RUN %d: %s\n", id, strerror(errno));
      return NULL;
    }
    exits[id]++;
    if (run->exit_reason != KVM_EXIT_INTR) {
      printf("kvm-load: vcpu %d exit %u\n", id, run->exit_reason);
      return NULL;
    }
  }
  return NULL;
}


static void *spinner(void *arg) {
  int id = (int)(intptr_t)arg;
  while (!stop)
    spins[id]++;
  return NULL;
}

int main(int argc, char **argv) {
  int nv = argc > 1 ? atoi(argv[1]) : 0;
  int secs = argc > 2 ? atoi(argv[2]) : 10;
  int ns = argc > 3 ? atoi(argv[3]) : 1;
  if (nv > 63 || ns > 63 || ns < 1)
    return 2;
  pthread_t vt[64], st[64];
  if (nv > 0) {
    kvm = open("/dev/kvm", O_RDWR);
    if (kvm < 0) {
      perror("kvm-load: /dev/kvm");
      return 1;
    }
    vm = ioctl(kvm, KVM_CREATE_VM, 0);
    run_size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    uint8_t *mem = mmap(NULL, MEM_SIZE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    mem[0x1000] = 0xeb; // jmp $
    mem[0x1001] = 0xfe;
    *(uint32_t *)(mem + 0x2000) = 0x83;
    struct kvm_userspace_memory_region reg = {
        .slot = 0, .memory_size = MEM_SIZE,
        .userspace_addr = (uint64_t)(uintptr_t)mem};
    if (vm < 0 || ioctl(vm, KVM_SET_USER_MEMORY_REGION, &reg) < 0) {
      perror("kvm-load: VM");
      return 1;
    }
    for (int i = 0; i < nv; i++)
      pthread_create(&vt[i], NULL, vcpu_thread, (void *)(intptr_t)i);
  }
  for (int i = 0; i < ns; i++)
    pthread_create(&st[i], NULL, spinner, (void *)(intptr_t)i);
  usleep(200000);
  uint64_t s0 = spins[0];
  // The 5 ms sleeps: how late each one woke.
  enum { B = 9 };
  static const uint64_t edge_us[B] = {100, 500, 1000, 2000, 5000, 10000, 20000, 50000, ~0ull};
  uint64_t hist[B] = {0}, n = 0, sum = 0, worst = 0;
  uint64_t t_end = now_ns() + (uint64_t)secs * 1000000000ull;
  uint64_t t0 = now_ns();
  while (now_ns() < t_end) {
    uint64_t a = now_ns();
    struct timespec d = {0, 5000000};
    nanosleep(&d, NULL);
    uint64_t late = (now_ns() - a - 5000000) / 1000;
    for (int b = 0; b < B; b++)
      if (late < edge_us[b]) {
        hist[b]++;
        break;
      }
    n++;
    sum += late;
    if (late > worst)
      worst = late;
  }
  double el = (now_ns() - t0) / 1e9;
  uint64_t s1 = spins[0];
  stop = 1;
  printf("kvm-load: vcpus %d spinners %d: %llu sleeps of 5 ms in %.1f s, late "
         "avg %llu us, worst %llu us\n",
         nv, ns, (unsigned long long)n, el, (unsigned long long)(n ? sum / n : 0),
         (unsigned long long)worst);
  printf("kvm-load: late <0.1ms %llu <0.5 %llu <1 %llu <2 %llu <5 %llu <10 %llu "
         "<20 %llu <50 %llu >=50 %llu\n",
         (unsigned long long)hist[0], (unsigned long long)hist[1],
         (unsigned long long)hist[2], (unsigned long long)hist[3],
         (unsigned long long)hist[4], (unsigned long long)hist[5],
         (unsigned long long)hist[6], (unsigned long long)hist[7],
         (unsigned long long)hist[8]);
  printf("kvm-load: spinner 0 %.1f M/s\n", (s1 - s0) / el / 1e6);
  uint64_t ex = 0;
  for (int i = 0; i < nv; i++)
    ex += exits[i];
  printf("kvm-load: vcpu exits to user space %llu\n", (unsigned long long)ex);
  fflush(stdout);
  _exit(0); // the vCPU threads stay in KVM_RUN: leave without joining
}
