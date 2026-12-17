/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Runs the 7.3 debug register ownership decisions from arch/arm64/kvm/debug.c,
 * kvm_vcpu_load_debug() and kvm_debug_set_guest_ownership(), each the
 * release's own text, with or without
 * kernel/patches-arm64/nv-debug-ownership-needs-debug-enabled.vm.patch
 * applied. The excerpt is included below, after stubs for what it needs and
 * does not define.
 *
 * kvm_debug_set_guest_ownership() runs after a trapped guest access to a
 * breakpoint, watchpoint or MDSCR_EL1 register. With MDSCR_EL1.KDE and MDE
 * clear, nothing a breakpoint or watchpoint register holds can fire, and
 * kvm_vcpu_load_debug() leaves the registers free. The trap must do the same:
 * a VHE guest hypervisor reads and writes MDSCR_EL1 on every entry to and exit
 * from its own guest, and on a host without FEAT_FGT each of those accesses
 * traps. Making the registers guest-owned on them made the level above switch
 * every debug register on each of its own entries and exits, which at L4
 * kept L0 at about 1.2 million sysreg traps a second.
 *
 *   matrix   every row; exits 1 naming each row whose ownership is wrong.
 */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint64_t u64;

/* arch/arm64/include/asm/sysreg.h */
#define MDSCR_EL1_SS (1UL << 0)
#define MDSCR_EL1_KDE (1UL << 13)
#define MDSCR_EL1_MDE (1UL << 15)
/* arch/arm64/include/asm/debug-monitors.h */
#define DBG_SPSR_SS (1UL << 21)
/* arch/arm64/include/uapi/asm/kvm.h */
#define KVM_GUESTDBG_SINGLESTEP (1 << 1)
#define KVM_GUESTDBG_USE_HW (1 << 17)

enum vcpu_debug_owner {
	VCPU_DEBUG_FREE,
	VCPU_DEBUG_HOST_OWNED,
	VCPU_DEBUG_GUEST_OWNED,
};

enum sysreg { MDSCR_EL1 };

enum vcpu_flag {
	SYSREGS_ON_CPU,
	GUEST_SS_ACTIVE_PENDING,
	HOST_SS_ACTIVE_PENDING,
};

struct kvm {
	int unused;
};

struct kvm_vcpu {
	struct kvm *kvm;
	unsigned int guest_debug;
	bool os_lock;
	unsigned int flags;
	u64 cpsr;
	u64 mdscr_el1;
	int setup_mdcr_calls;
	struct {
		enum vcpu_debug_owner debug_owner;
		u64 external_mdscr_el1;
	} arch;
};

static u64 host_mdcr_el2;

#define KVM_BUG_ON(cond, kvm) ((void)(kvm), (void)(cond))
#define likely(x) __builtin_expect(!!(x), 1)
#define vcpu_read_sys_reg(vcpu, reg) ((void)(reg), (vcpu)->mdscr_el1)
#define vcpu_get_flag(vcpu, flag) (!!((vcpu)->flags & (1U << (flag))))
#define vcpu_set_flag(vcpu, flag) ((vcpu)->flags |= (1U << (flag)))
#define vcpu_clear_flag(vcpu, flag) ((vcpu)->flags &= ~(1U << (flag)))
#define vcpu_cpsr(vcpu) (&(vcpu)->cpsr)
#define has_vhe() true
#define host_data_ptr(field) (&host_mdcr_el2)
#define read_sysreg(reg) 0UL
#define write_sysreg(val, reg) ((void)(val))

static bool kvm_vcpu_os_lock_enabled(struct kvm_vcpu *vcpu)
{
	return vcpu->os_lock;
}

/* arch/arm64/include/asm/kvm_host.h */
static bool kvm_host_owns_debug_regs(struct kvm_vcpu *vcpu)
{
	return vcpu->arch.debug_owner == VCPU_DEBUG_HOST_OWNED;
}

static void kvm_arm_setup_mdcr_el2(struct kvm_vcpu *vcpu)
{
	vcpu->setup_mdcr_calls++;
}

void kvm_vcpu_load_debug(struct kvm_vcpu *vcpu);
void kvm_vcpu_put_debug(struct kvm_vcpu *vcpu);
void kvm_debug_set_guest_ownership(struct kvm_vcpu *vcpu);

#include "arch/arm64/kvm/debug.c"

static const char *owner_name(enum vcpu_debug_owner owner)
{
	switch (owner) {
	case VCPU_DEBUG_FREE:
		return "free";
	case VCPU_DEBUG_HOST_OWNED:
		return "host-owned";
	case VCPU_DEBUG_GUEST_OWNED:
		return "guest-owned";
	}
	return "?";
}

struct row {
	const char *name;
	/* MDSCR_EL1 at vcpu load, and when the trapped access has been emulated. */
	u64 mdscr, mdscr_at_trap;
	unsigned int guest_debug;
	bool os_lock;
	/* What kvm_vcpu_load_debug() decides, then what a trapped access leaves. */
	enum vcpu_debug_owner at_load, after_trap;
};

static const struct row rows[] = {
	{ "debug exceptions disabled, a trapped MDSCR_EL1 access (guest hypervisor world switch)",
	  0, 0, 0, false, VCPU_DEBUG_FREE, VCPU_DEBUG_FREE },
	{ "MDSCR_EL1.SS alone, a trapped access",
	  MDSCR_EL1_SS, MDSCR_EL1_SS, 0, false, VCPU_DEBUG_FREE, VCPU_DEBUG_FREE },
	{ "MDSCR_EL1.MDE set, a trapped access",
	  MDSCR_EL1_MDE, MDSCR_EL1_MDE, 0, false, VCPU_DEBUG_GUEST_OWNED, VCPU_DEBUG_GUEST_OWNED },
	{ "MDSCR_EL1.KDE set, a trapped access",
	  MDSCR_EL1_KDE, MDSCR_EL1_KDE, 0, false, VCPU_DEBUG_GUEST_OWNED, VCPU_DEBUG_GUEST_OWNED },
	{ "debug disabled at load, the trapped MDSCR_EL1 write sets MDE",
	  0, MDSCR_EL1_MDE, 0, false, VCPU_DEBUG_FREE, VCPU_DEBUG_GUEST_OWNED },
	{ "debug disabled at load, the trapped MDSCR_EL1 write sets KDE",
	  0, MDSCR_EL1_KDE, 0, false, VCPU_DEBUG_FREE, VCPU_DEBUG_GUEST_OWNED },
	{ "userspace uses hardware breakpoints",
	  0, 0, KVM_GUESTDBG_USE_HW, false, VCPU_DEBUG_HOST_OWNED, VCPU_DEBUG_HOST_OWNED },
	{ "the guest holds the OS Lock",
	  MDSCR_EL1_MDE, MDSCR_EL1_MDE, 0, true, VCPU_DEBUG_HOST_OWNED, VCPU_DEBUG_HOST_OWNED },
};

int main(int argc, char **argv)
{
	int failures = 0;

	if (argc != 2 || strcmp(argv[1], "matrix")) {
		fprintf(stderr, "usage: %s matrix\n", argv[0]);
		return 2;
	}
	for (unsigned int i = 0; i < sizeof(rows) / sizeof(rows[0]); i++) {
		const struct row *r = &rows[i];
		struct kvm kvm = { 0 };
		int calls;
		struct kvm_vcpu vcpu = {
			.kvm = &kvm,
			.guest_debug = r->guest_debug,
			.os_lock = r->os_lock,
			.mdscr_el1 = r->mdscr,
		};

		kvm_vcpu_load_debug(&vcpu);
		if (vcpu.arch.debug_owner != r->at_load) {
			fprintf(stderr, "%s: %s at vcpu load, expected %s\n", r->name,
				owner_name(vcpu.arch.debug_owner), owner_name(r->at_load));
			failures++;
			continue;
		}
		/* The trap handler writes the emulated register before this hook runs. */
		vcpu.mdscr_el1 = r->mdscr_at_trap;
		calls = vcpu.setup_mdcr_calls;
		kvm_debug_set_guest_ownership(&vcpu);
		if (vcpu.arch.debug_owner != r->after_trap) {
			fprintf(stderr, "%s: %s after the trap, expected %s\n", r->name,
				owner_name(vcpu.arch.debug_owner), owner_name(r->after_trap));
			failures++;
		} else if (r->at_load != r->after_trap && vcpu.setup_mdcr_calls != calls + 1) {
			fprintf(stderr, "%s: ownership changed without a new MDCR_EL2 setup\n",
				r->name);
			failures++;
		}
	}
	return failures ? 1 : 0;
}
