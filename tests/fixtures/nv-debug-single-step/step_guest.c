/*
 * Runs a KVM guest that does what Linux does to single-step a user program, and prints how many
 * times the guest left its vCPU: "steps <N> exits <E>".
 *
 * For each step the kernel sets MDSCR_EL1.SS on the way to user space and clears it on the way
 * back (enable_step_tsk and disable_step_tsk, arch/arm64/include/asm/assembler.h): two reads and
 * two writes. KDE and MDE stay clear. KVM traps the first access. It then either gives the guest
 * the debug registers, and traps no more until the next vcpu_load(), or traps all four of each
 * step.
 */
#include <err.h>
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

#define STEPS 10000
#define STR_(x) #x
#define STR(x) STR_(x)
#define RAM 0x40000000UL
#define DONE 0x10000000UL /* no memory there, so a store to it ends KVM_RUN */

/* hidden: through the GOT, the distance between the two came out as 0 in a static binary. */
extern const char guest_start[], guest_end[] __attribute__((visibility("hidden")));
asm(".pushsection .rodata\n"
    ".balign 4\n"
    "guest_start:\n"
    "	mov	x0, #" STR(STEPS) "\n"
    "1:	mrs	x1, mdscr_el1\n"
    "	orr	x1, x1, #1\n"
    "	msr	mdscr_el1, x1\n"
    "	isb\n"
    "	mrs	x1, mdscr_el1\n"
    "	bic	x1, x1, #1\n"
    "	msr	mdscr_el1, x1\n"
    "	isb\n"
    "	subs	x0, x0, #1\n"
    "	b.ne	1b\n"
    "	mov	x2, #0x10000000\n"
    "	str	w0, [x2]\n"
    "	b	.\n"
    "guest_end:\n"
    ".popsection\n");

static uint64_t vcpu_exits(int vcpu)
{
	struct kvm_stats_header header;
	int fd = ioctl(vcpu, KVM_GET_STATS_FD, NULL);

	if (fd < 0)
		err(1, "KVM_GET_STATS_FD");
	if (pread(fd, &header, sizeof(header), 0) != sizeof(header))
		err(1, "read the statistics header");

	size_t size = sizeof(struct kvm_stats_desc) + header.name_size;
	struct kvm_stats_desc *desc = malloc(size);

	for (uint32_t i = 0; i < header.num_desc; i++) {
		uint64_t value;

		if (pread(fd, desc, size, header.desc_offset + i * size) != (ssize_t)size)
			err(1, "read a statistics descriptor");
		if (strcmp(desc->name, "exits"))
			continue;
		if (pread(fd, &value, sizeof(value), header.data_offset + desc->offset) != sizeof(value))
			err(1, "read the exits statistic");
		free(desc);
		close(fd);
		return value;
	}
	errx(1, "KVM has no exits statistic");
}

int main(void)
{
	int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
	if (kvm < 0)
		err(1, "/dev/kvm");
	int vm = ioctl(kvm, KVM_CREATE_VM, 0);
	if (vm < 0)
		err(1, "KVM_CREATE_VM");

	size_t len = 1 << 16;
	void *ram = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
	if (ram == MAP_FAILED)
		err(1, "mmap");
	memcpy(ram, guest_start, guest_end - guest_start);
	__builtin___clear_cache(ram, (char *)ram + len);
	struct kvm_userspace_memory_region region = {
		.guest_phys_addr = RAM, .memory_size = len, .userspace_addr = (uintptr_t)ram,
	};
	if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &region))
		err(1, "KVM_SET_USER_MEMORY_REGION");

	int vcpu = ioctl(vm, KVM_CREATE_VCPU, 0);
	if (vcpu < 0)
		err(1, "KVM_CREATE_VCPU");
	struct kvm_vcpu_init init;
	if (ioctl(vm, KVM_ARM_PREFERRED_TARGET, &init) || ioctl(vcpu, KVM_ARM_VCPU_INIT, &init))
		err(1, "KVM_ARM_VCPU_INIT");
	uint64_t pc = RAM;
	struct kvm_one_reg reg = {
		.id = KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE |
		      (offsetof(struct kvm_regs, regs.pc) / sizeof(uint32_t)),
		.addr = (uintptr_t)&pc,
	};
	if (ioctl(vcpu, KVM_SET_ONE_REG, &reg))
		err(1, "KVM_SET_ONE_REG(pc)");

	int size = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
	struct kvm_run *run = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, vcpu, 0);
	if (run == MAP_FAILED)
		err(1, "mmap kvm_run");

	uint64_t before = vcpu_exits(vcpu);
	alarm(60); /* a guest that took an exception never stops by itself */
	if (ioctl(vcpu, KVM_RUN, 0))
		err(1, "KVM_RUN");
	if (run->exit_reason != KVM_EXIT_MMIO || run->mmio.phys_addr != DONE)
		errx(1, "the guest stopped with exit reason %u", run->exit_reason);
	printf("steps %d exits %llu\n", STEPS, (unsigned long long)(vcpu_exits(vcpu) - before));
	return 0;
}
