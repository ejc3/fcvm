/* The GPU host's init= (fleet/ami/host/build.sh, /etc/default/grub.d/91-fcvm-fleet-boot-init.cfg):
 * start the prefetch of the boot's root volume pieces, then become systemd.
 *
 * The root volume of an instance made from the image fetches each block from S3 the first
 * time it is read, about 85 ms a block one at a time and 370 blocks a second 64 at a time
 * (g4dn.metal, us-west-2, 2026-12-13). A cold boot reads systemd, its generators, cloud-init's
 * Python, networkd and the store's tools one block after another: 39 s from the kernel's start
 * to the store's on that boot. The host boots without an initramfs, so the first program the
 * kernel runs from the root is the earliest a read can start: this one, as PID 1. It forks a
 * child that runs the prefetch (fleet/ami/tile/prefetch.c) on /etc/fcvm-fleet/boot-prefetch.list
 * and execs /sbin/init in its own place, so systemd is PID 1 with the kernel's arguments and
 * environment, and reaps the child when it ends, as it reaps any orphan.
 *
 * Nothing may stop the boot here: the kernel panics when the program named by init= returns,
 * so every failure (no list, no prefetch binary, a failed fork) only skips the prefetch. The
 * child sends its output to /dev/kmsg, so the prefetch's summary reaches the journal.
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <unistd.h>

/* Overridable for fleet/ami/test_pipeline.py only; the image builds the defaults. */
#ifndef PREFETCH
#define PREFETCH "/usr/local/lib/fcvm-fleet/prefetch"
#endif
#ifndef LIST
#define LIST "/etc/fcvm-fleet/boot-prefetch.list"
#endif
#ifndef INIT
#define INIT "/sbin/init"
#endif

extern char **environ;

int main(int argc, char **argv)
{
	(void)argc;
	if (getpid() == 1 && access(PREFETCH, X_OK) == 0 && access(LIST, R_OK) == 0 && fork() == 0) {
		int fd = open("/dev/kmsg", O_WRONLY | O_CLOEXEC);
		if (fd >= 0) {
			dup2(fd, 1);
			dup2(fd, 2);
		}
		setsid();
		char *const args[] = {"fcvm-fleet-boot-prefetch", LIST, "64", "1048576", NULL};
		execve(PREFETCH, args, environ);
		_exit(127);
	}
	argv[0] = INIT;
	execve(INIT, argv, environ);
	execve("/lib/systemd/systemd", argv, environ);
	return 1;
}
