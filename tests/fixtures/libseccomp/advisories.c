/*
 * Runs the reproducers of libseccomp's 2.6.2 advisories against the library it is
 * linked with, one case per argument, and prints one line per case:
 * "<case> ok" or "<case> FAILED: <what happened>". Exits 0 only when every case
 * named is ok. tests/test_libseccomp_pin.rs links it with the pinned archive.
 *
 * It declares the few calls it makes instead of including seccomp.h: the store
 * holds only libseccomp.a, and a host's seccomp.h (2.5.5 on Ubuntu 24.04) lacks
 * the transaction calls.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

typedef void *scmp_filter_ctx;
struct scmp_arg_cmp {
	unsigned int arg;
	int op;
	uint64_t datum_a;
	uint64_t datum_b;
};
scmp_filter_ctx seccomp_init(uint32_t def_action);
void seccomp_release(scmp_filter_ctx ctx);
int seccomp_arch_add(scmp_filter_ctx ctx, uint32_t arch_token);
int seccomp_load(scmp_filter_ctx ctx);
int seccomp_syscall_resolve_name(const char *name);
int seccomp_rule_add(scmp_filter_ctx ctx, uint32_t action, int syscall,
		     unsigned int arg_cnt, ...);
void seccomp_transaction_reject(scmp_filter_ctx ctx);

#define SCMP_ACT_KILL 0x00000000U
#define SCMP_ACT_ALLOW 0x7fff0000U
#define SCMP_ACT_ERRNO(x) (0x00050000U | ((x) & 0x0000ffffU))
#define SCMP_ARCH_X32 0x4000003eU /* EM_X86_64 | __AUDIT_ARCH_LE */
#define CMP_LT 2
#define CMP_EQ 4
#define CMP_GT 6
#define A(n, op, v) ((struct scmp_arg_cmp){ (n), (op), (v), 0 })

/* A case that can hang or crash runs in a child; this one waits for it. */
static const char *child_outcome(pid_t pid, char *buf, size_t len)
{
	int status;
	if (waitpid(pid, &status, 0) != pid)
		return "waitpid failed";
	if (WIFEXITED(status) && WEXITSTATUS(status) == 0)
		return NULL;
	if (WIFEXITED(status))
		snprintf(buf, len, "exited %d", WEXITSTATUS(status));
	else if (WIFSIGNALED(status) && WTERMSIG(status) == SIGALRM)
		snprintf(buf, len, "did not return within the 30 s hang guard");
	else if (WIFSIGNALED(status))
		snprintf(buf, len, "killed by signal %d", WTERMSIG(status));
	else
		snprintf(buf, len, "wait status %#x", status);
	return buf;
}

/*
 * GHSA-35x7-vh54-jvqf: two 64-bit range rules on one argument. getppid is
 * allowed for a0 < 5 or a0 > 0x300000000; affected releases also allow
 * 5..0xffffffff. The child loads the filter and calls getppid(6).
 */
static const char *accumulator(char *buf, size_t len)
{
	pid_t pid = fork();
	if (pid < 0)
		return "fork failed";
	if (pid == 0) {
		scmp_filter_ctx ctx = seccomp_init(SCMP_ACT_ERRNO(EPERM));
		int nr = seccomp_syscall_resolve_name("getppid");
		if (!ctx || nr < 0 ||
		    seccomp_rule_add(ctx, SCMP_ACT_ALLOW, seccomp_syscall_resolve_name("exit_group"), 0) ||
		    seccomp_rule_add(ctx, SCMP_ACT_ALLOW, nr, 1, A(0, CMP_LT, 5ULL)) ||
		    seccomp_rule_add(ctx, SCMP_ACT_ALLOW, nr, 1, A(0, CMP_GT, 0x300000000ULL)) ||
		    seccomp_load(ctx))
			_exit(10);
		long below = syscall(SYS_getppid, 4UL);
		long inside = syscall(SYS_getppid, 6UL);
		int denied = inside == -1 && errno == EPERM;
		syscall(SYS_exit_group, below < 0 ? 11 : denied ? 0 : 12);
	}
	const char *r = child_outcome(pid, buf, len);
	if (r && strcmp(r, "exited 12") == 0)
		return "getppid(6) was allowed by a filter that allows only a0 < 5 or a0 > 0x300000000";
	if (r && strcmp(r, "exited 11") == 0)
		return "getppid(4) was denied by a filter that allows a0 < 5";
	return r;
}

/*
 * GHSA-q75f-27j4-2h7j: when the first syscall in the sorted list is skipped for an
 * architecture (_llseek exists on neither x86_64 nor aarch64), affected releases
 * emit no load of the syscall number for that architecture, so its rules compare
 * against the architecture word and fall through to the default action. The
 * advisory's filter (native and x32) is loaded in a child, and getppid(7) must
 * get the rule's errno.
 */
static const char *nr_load(char *buf, size_t len)
{
	pid_t pid = fork();
	if (pid < 0)
		return "fork failed";
	if (pid == 0) {
		scmp_filter_ctx ctx = seccomp_init(SCMP_ACT_ALLOW);
		if (!ctx || seccomp_arch_add(ctx, SCMP_ARCH_X32) ||
		    seccomp_rule_add(ctx, SCMP_ACT_KILL, seccomp_syscall_resolve_name("_llseek"), 0) ||
		    seccomp_rule_add(ctx, SCMP_ACT_ERRNO(3999), seccomp_syscall_resolve_name("getppid"), 1,
				     A(0, CMP_EQ, 7ULL)) ||
		    seccomp_load(ctx))
			_exit(10);
		long r = syscall(SYS_getppid, 7UL);
		_exit(r == -1 && errno == 3999 ? 0 : 12);
	}
	const char *r = child_outcome(pid, buf, len);
	if (r && strcmp(r, "exited 12") == 0)
		return "getppid(7) was allowed by a filter whose rule returns errno 3999 for it";
	return r;
}

/*
 * GHSA-qxh5-4cq9-6mjx: the second of two rules that share a 64-bit comparison
 * and add another one never returns from seccomp_rule_add().
 */
static const char *merge_hang(char *buf, size_t len)
{
	pid_t pid = fork();
	if (pid < 0)
		return "fork failed";
	if (pid == 0) {
		alarm(30);
		/* Never loaded. A rule whose action is the default action is refused. */
		scmp_filter_ctx ctx = seccomp_init(SCMP_ACT_KILL);
		int nr = seccomp_syscall_resolve_name("getppid");
		if (!ctx ||
		    seccomp_rule_add(ctx, SCMP_ACT_ALLOW, nr, 2, A(0, CMP_GT, 5), A(1, CMP_EQ, 7)) ||
		    seccomp_rule_add(ctx, SCMP_ACT_ALLOW, nr, 2, A(0, CMP_GT, 5), A(2, CMP_EQ, 9)))
			_exit(10);
		seccomp_release(ctx);
		_exit(0);
	}
	return child_outcome(pid, buf, len);
}

/*
 * GHSA-84vx-jqqr-h4f2: seccomp_transaction_reject() without a transaction, after
 * a rule was added, dereferences NULL.
 */
static const char *reject_unmatched(char *buf, size_t len)
{
	pid_t pid = fork();
	if (pid < 0)
		return "fork failed";
	if (pid == 0) {
		scmp_filter_ctx ctx = seccomp_init(SCMP_ACT_ALLOW);
		if (!ctx || seccomp_rule_add(ctx, SCMP_ACT_ERRNO(1), seccomp_syscall_resolve_name("getppid"), 0))
			_exit(10);
		seccomp_transaction_reject(ctx);
		seccomp_release(ctx);
		_exit(0);
	}
	return child_outcome(pid, buf, len);
}

int main(int argc, char **argv)
{
	static const struct {
		const char *name;
		const char *(*run)(char *, size_t);
	} cases[] = {
		{ "GHSA-35x7-vh54-jvqf", accumulator },
		{ "GHSA-q75f-27j4-2h7j", nr_load },
		{ "GHSA-qxh5-4cq9-6mjx", merge_hang },
		{ "GHSA-84vx-jqqr-h4f2", reject_unmatched },
	};
	int failed = 0, ran = 0;
	for (int i = 1; i < argc; i++) {
		size_t c;
		for (c = 0; c < sizeof(cases) / sizeof(cases[0]); c++)
			if (strcmp(argv[i], cases[c].name) == 0)
				break;
		if (c == sizeof(cases) / sizeof(cases[0])) {
			printf("%s FAILED: no such case\n", argv[i]);
			failed++;
			continue;
		}
		char buf[160];
		const char *r = cases[c].run(buf, sizeof(buf));
		ran++;
		if (r) {
			printf("%s FAILED: %s\n", argv[i], r);
			failed++;
		} else {
			printf("%s ok\n", argv[i]);
		}
		fflush(stdout);
	}
	return failed || ran == 0;
}
