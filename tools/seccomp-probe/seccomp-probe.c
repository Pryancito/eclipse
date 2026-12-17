/* seccomp-probe: whether a process that gives up system calls has given them
 * up. Every check holds on Linux; see README.md. Exits with how many failed. */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>

/* Own copies: a musl cross compiler comes without <linux/...>. */
struct insn { unsigned short code; unsigned char jt, jf; unsigned k; };
struct prog { unsigned short len; struct insn *insns; };

#define KILL_PROCESS 0x80000000u
#define KILL_THREAD 0u
#define TRAP 0x00030000u
#define ERRNO 0x00050000u
#define ALLOW 0x7fff0000u

#define LD(at) { 0x20, 0, 0, at }
#define RET(k) { 0x06, 0, 0, k }
/* `nr` gets `answer`; anything else goes on. */
#define ON(nr, answer) { 0x15, 0, 1, nr }, RET(answer)

#if defined(__x86_64__)
#define ARCH 0xc000003eu
#elif defined(__aarch64__)
#define ARCH 0xc00000b7u
#elif defined(__riscv)
#define ARCH 0xc00000f3u
#endif

/* The call the checks refuse: harmless, and no libc makes it by itself. */
#define CALL SYS_getppid

static int refuse(unsigned answer, int flags)
{
	struct insn f[] = { LD(0), ON(CALL, answer), RET(ALLOW) };
	struct prog p = { sizeof f / sizeof *f, f };
	prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
	return syscall(SYS_seccomp, 1, flags, &p);
}

static int refused_with(int e)
{
	errno = 0;
	return syscall(CALL) == -1 && errno == e;
}

static void handler(int sig, siginfo_t *i, void *c)
{
	ucontext_t *u = c;
	if (sig != SIGSYS || i->si_code != 1 || i->si_errno != 9 ||
	    i->si_syscall != CALL || i->si_arch != ARCH)
		return;
#if defined(__x86_64__)
	u->uc_mcontext.gregs[REG_RAX] = 4242;
#elif defined(__aarch64__)
	u->uc_mcontext.regs[0] = 4242;
#elif defined(__riscv)
	u->uc_mcontext.__gregs[10] = 4242;
#endif
}

static void trap(void)
{
	struct sigaction a = { .sa_sigaction = handler, .sa_flags = SA_SIGINFO };
	sigaction(SIGSYS, &a, 0);
	if (refuse(TRAP | 9, 0))
		_exit(1);
	_exit(syscall(CALL) == 4242 ? 0 : 2);
}

static void kill_process(void)
{
	refuse(KILL_PROCESS, 0);
	syscall(CALL);
}

static void strict_ok(void)
{
	char c;
	prctl(PR_SET_SECCOMP, 1);
	syscall(SYS_read, -1, &c, 1);
	syscall(SYS_exit, 5);
}

static void strict_bad(void)
{
	prctl(PR_SET_SECCOMP, 1);
	syscall(SYS_getpid);
}

static void inherited(void)
{
	int s;
	pid_t p;
	if (refuse(ERRNO | 77, 0))
		_exit(1);
	if (!(p = fork()))
		_exit(refused_with(77) ? 0 : 1);
	waitpid(p, &s, 0);
	if (s)
		_exit(2);
	execl("/proc/self/exe", "seccomp-probe", "--after-exec", (char *)0);
	_exit(3);
}

static volatile int go;

static void *waits_then_calls(void *unused)
{
	(void)unused;
	while (!go)
		usleep(1000);
	return refused_with(55) ? (void *)1 : 0;
}

static void tsync(void)
{
	pthread_t t;
	void *r = 0;
	pthread_create(&t, 0, waits_then_calls, 0);
	if (refuse(ERRNO | 55, 1))
		_exit(1);
	go = 1;
	pthread_join(t, &r);
	_exit(r ? 0 : 2);
}

static void *calls(void *unused)
{
	(void)unused;
	syscall(CALL);
	_exit(8); /* it was to be dead */
}

static void kill_thread(void)
{
	pthread_t t;
	refuse(KILL_THREAD, 0);
	pthread_create(&t, 0, calls, 0);
	usleep(200000);
	_exit(9);
}

static void only_tightens(void)
{
	if (refuse(ERRNO | 1, 0) || refuse(ALLOW, 0))
		_exit(1);
	_exit(refused_with(1) && prctl(PR_SET_SECCOMP, 1) == -1 ? 0 : 2);
}

/* The shape and the order of OpenSSH's sandbox-seccomp-filter.c. */
static void openssh(void)
{
	struct rlimit none = { 0, 0 };
	struct insn f[] = {
		LD(4), { 0x15, 1, 0, ARCH }, RET(KILL_PROCESS), LD(0),
		ON(SYS_openat, ERRNO | EACCES), ON(SYS_read, ALLOW),
		ON(SYS_write, ALLOW), ON(SYS_exit_group, ALLOW),
		RET(KILL_PROCESS),
	};
	struct prog p = { sizeof f / sizeof *f, f };
	if (setrlimit(RLIMIT_FSIZE, &none) || setrlimit(RLIMIT_NPROC, &none))
		_exit(1);
	if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) || prctl(PR_SET_SECCOMP, 2, &p))
		_exit(2);
	errno = 0;
	if (syscall(SYS_openat, -100, "/", 0) != -1 || errno != EACCES)
		_exit(3);
	syscall(SYS_socket, 1, 1, 0);
	_exit(4);
}

#define EXITS(n) ((n) << 8)

static const struct { const char *what; void (*run)(void); int status; } checks[] = {
	{ "a trapped call reaches its handler, which answers it", trap, EXITS(0) },
	{ "kill_process is a death by SIGSYS", kill_process, SIGSYS },
	{ "strict mode lets read and exit through", strict_ok, EXITS(5) },
	{ "strict mode kills with SIGKILL for getpid", strict_bad, SIGKILL },
	{ "a filter is kept over fork and execve", inherited, EXITS(0) },
	{ "TSYNC reaches a thread already running", tsync, EXITS(0) },
	{ "kill_thread leaves the process running", kill_thread, EXITS(9) },
	{ "a second filter cannot loosen the first", only_tightens, EXITS(0) },
	{ "OpenSSH's sandbox goes in, and bites", openssh, SIGSYS },
};

int main(int argc, char **argv)
{
	int failed = 0;
	if (argc > 1 && !strcmp(argv[1], "--after-exec"))
		return !refused_with(77);
	for (unsigned i = 0; i < sizeof checks / sizeof *checks; i++) {
		int s = -1;
		pid_t p = fork();
		if (!p) {
			checks[i].run();
			_exit(7);
		}
		waitpid(p, &s, 0);
		s &= ~0x80; /* whether it dumped core is not the question */
		int ok = s == checks[i].status;
		failed += !ok;
		printf("%s %s", ok ? "PASS" : "FAIL", checks[i].what);
		if (!ok)
			printf(" (status %#x, not %#x)", s, checks[i].status);
		printf("\n");
		fflush(stdout);
	}
	printf("%d failed\n", failed);
	return failed;
}
