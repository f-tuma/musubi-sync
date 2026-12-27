/*
 * Preloaded into the node by tests/syncs.rs: appends a line per fsync and
 * fdatasync to the file MUSUBI_SYNCS before the call returns, "<size> <end>
 * <path>" with the size of the file when it was called and the end of the last
 * pwrite to it: the accept log writes its records into room it already has, so
 * its size does not show them.
 *
 * It counts at the system call, so SQLite, the standard library and a raw
 * syscall all pass here: a seccomp filter (no root needed) turns each into a
 * SIGSYS, and the handler does the call itself. Every other call that syncs has
 * no line of its own and ends the node: sync, syncfs, msync, sync_file_range,
 * open and openat with O_SYNC or O_DSYNC, pwritev2 with RWF_SYNC or RWF_DSYNC.
 * So does a call whose arguments the filter cannot read, whether it syncs or not:
 * openat2, open_by_handle_at, io_setup (Linux AIO), io_uring_setup and all of the
 * x32 ABI. Not seen is only ioctl, by which some file systems sync
 * (BTRFS_IOC_SYNC) or make a file synchronous (FS_IOC_SETFLAGS).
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
#include <sys/uio.h>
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

/* The handler's own fsync or fdatasync has this in the sixth argument, which the
 * kernel ignores and the filter lets through. */
#define OURS 0x6d757375

static int out = -1;

/* By descriptor: the end of its last pwrite. */
static _Atomic long long ends[1 << 16];

static void die(const char *why)
{
	(void)!write(2, why, strlen(why));
	_exit(120);
}

/* The standard library and SQLite call it by this name. */
ssize_t pwrite64(int fd, const void *buf, size_t n, off64_t at)
{
	ssize_t r = syscall(SYS_pwrite64, fd, buf, n, at);

	if (r >= 0) {
		if ((size_t)fd >= sizeof ends / sizeof *ends)
			die("syncs: descriptor out of range\n");
		ends[fd] = at + r;
	}
	return r;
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
	if ((size_t)fd >= sizeof ends / sizeof *ends)
		die("syncs: descriptor out of range\n");
	used = (size_t)snprintf(line, sizeof line, "%lld %lld ", (long long)st.st_size, ends[fd]);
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
#define RETURN(action) BPF_STMT(BPF_RET | BPF_K, (action))
/* Goes on when the loaded value is `value` (`EQUAL`) or has one of `bits` (`ANY`),
 * else skips the next `n` instructions. */
#define EQUAL(value, n) BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, (value), 0, (n))
#define ANY(bits, n) BPF_JUMP(BPF_JMP | BPF_JSET | BPF_K, (bits), 0, (n))
/* Traps the system call `nr`. */
#define TRAP(nr) EQUAL((nr), 1), RETURN(SECCOMP_RET_TRAP)
/* Traps the system call `nr` when its argument `arg` has one of `bits`. */
#define TRAP_WITH(nr, arg, bits) \
	EQUAL((nr), 4), LOAD(args[arg]), ANY((bits), 1), \
	RETURN(SECCOMP_RET_TRAP), RETURN(SECCOMP_RET_ALLOW)
/* Traps the system call `nr` unless it is the handler's own. */
#define COUNT(nr) \
	EQUAL((nr), 4), LOAD(args[5]), EQUAL(OURS, 1), \
	RETURN(SECCOMP_RET_ALLOW), RETURN(SECCOMP_RET_TRAP)

__attribute__((constructor)) static void start(void)
{
	/* The low word of an argument: both architectures are little endian. */
	struct sock_filter filter[] = {
		LOAD(arch),
		BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, ARCH, 1, 0),
		RETURN(SECCOMP_RET_KILL_PROCESS),
		LOAD(nr),
		COUNT(SYS_fsync),
		COUNT(SYS_fdatasync),
		TRAP(SYS_sync),
		TRAP(SYS_syncfs),
		TRAP(SYS_msync),
		TRAP(SYS_sync_file_range),
		TRAP(SYS_openat2),
		TRAP(SYS_open_by_handle_at),
		TRAP(SYS_io_setup),
		TRAP(SYS_io_uring_setup),
		/* O_SYNC holds the bit of O_DSYNC and one more, and either one syncs. */
		TRAP_WITH(SYS_openat, 2, O_SYNC),
		TRAP_WITH(SYS_pwritev2, 5, RWF_SYNC | RWF_DSYNC),
#if defined(__x86_64__)
		TRAP_WITH(SYS_open, 1, O_SYNC),
		ANY(0x40000000 /* __X32_SYSCALL_BIT */, 1),
		RETURN(SECCOMP_RET_TRAP),
#endif
		RETURN(SECCOMP_RET_ALLOW),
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
