/*
 * Preloaded into the node by tests/syncs.rs: appends a line per fsync and
 * fdatasync to the file MUSUBI_SYNCS before the call returns, "<size> <path>"
 * with the size of the file when it was called.
 *
 * It counts at the system call, so SQLite, the standard library and a raw
 * syscall all pass here: a seccomp filter (no root needed) turns each into a
 * SIGSYS, and the handler does the call itself. A way to sync that has no line
 * of its own (sync, syncfs, msync, sync_file_range, O_SYNC and O_DSYNC, io_uring)
 * ends the node, so nothing is left uncounted.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/seccomp.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>

#if defined(__x86_64__)
#define ARCH AUDIT_ARCH_X86_64
#define ARG0(c) ((c)->uc_mcontext.gregs[REG_RDI])
#define RESULT(c) ((c)->uc_mcontext.gregs[REG_RAX])
#elif defined(__aarch64__)
#define ARCH AUDIT_ARCH_AARCH64
#define ARG0(c) ((c)->uc_mcontext.regs[0])
#define RESULT(c) ((c)->uc_mcontext.regs[0])
#else
#error "count.c: add the registers of this architecture"
#endif

/* The handler's own call has this in the sixth argument, which the kernel
 * ignores and the filter lets through. */
#define OURS 0x6d757375

static int out = -1;

static void die(const char *why)
{
	(void)!write(2, why, strlen(why));
	_exit(120);
}

static void on_sync(int sig, siginfo_t *info, void *context)
{
	ucontext_t *c = context;
	int saved = errno, fd = (int)ARG0(c), call = info->si_syscall;
	char link[64], line[4200];
	struct stat st;
	size_t used;
	ssize_t n;
	long r;

	(void)sig;
	if (call != SYS_fsync && call != SYS_fdatasync)
		die("syncs: a sync that is not counted\n");
	if (fstat(fd, &st))
		die("syncs: no size\n");
	used = (size_t)snprintf(line, sizeof line, "%lld ", (long long)st.st_size);
	snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
	n = readlink(link, line + used, sizeof line - used - 1);
	if (n < 0)
		die("syncs: no path\n");
	used += (size_t)n;
	line[used++] = '\n';
	r = syscall(call, fd, 0L, 0L, 0L, 0L, (long)OURS);
	RESULT(c) = r < 0 ? -errno : r;
	if (write(out, line, used) != (ssize_t)used)
		die("syncs: cannot write the count\n");
	errno = saved;
}

#define LOAD(field) BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, field))
/* Traps the system call `nr`. */
#define TRAP(nr) \
	BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (nr), 0, 1), \
	BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP)

__attribute__((constructor)) static void start(void)
{
	/* The low word of an argument: both architectures are little endian. */
	struct sock_filter filter[] = {
		LOAD(arch),
		BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ARCH, 1, 0),
		BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_KILL_PROCESS),
		LOAD(args[5]),
		BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, OURS, 0, 1),
		BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
		LOAD(nr),
		TRAP(SYS_fsync),
		TRAP(SYS_fdatasync),
		TRAP(SYS_sync),
		TRAP(SYS_syncfs),
		TRAP(SYS_msync),
		TRAP(SYS_sync_file_range),
		TRAP(SYS_io_uring_setup),
		BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_openat, 0, 3),
		LOAD(args[2]),
		BPF_JUMP(BPF_JMP | BPF_JSET | BPF_K, O_DSYNC, 0, 1),
		BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
		BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
	};
	struct sock_fprog prog = { sizeof filter / sizeof *filter, filter };
	struct sigaction action = { .sa_sigaction = on_sync, .sa_flags = SA_SIGINFO };
	const char *path = getenv("MUSUBI_SYNCS");

	if (!path || (out = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600)) < 0)
		die("syncs: cannot open MUSUBI_SYNCS\n");
	if (sigaction(SIGSYS, &action, NULL) ||
	    prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
	    prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &prog))
		die("syncs: cannot install the filter\n");
}
