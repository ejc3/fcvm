/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Runs the 7.3 choice of stage-2 MMU when a vCPU of a VM with nested
 * virtualization is loaded: kvm_vcpu_load_hw_mmu() from arch/arm64/kvm/nested.c,
 * with kvm_is_nested_s2_mmu() from kvm_mmu.h, each the release's own text, with
 * or without
 * kernel/patches-arm64-host/nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch
 * applied. The excerpts are included below, after the stubs for what they need
 * and do not define.
 *
 * kvm_arch_vcpu_create() points hw_mmu at the VM's canonical MMU, and a put
 * clears it unless the vCPU was preempted outside WFI. Each row is one load:
 * the context the vCPU is in (the guest hypervisor's, or its nested guest's)
 * and the MMU it holds. A vCPU in its nested guest's context must run on a
 * shadow MMU. A vCPU that userspace restored in that context and never ran
 * holds the canonical MMU, and without the patch it enters the nested guest on
 * the guest hypervisor's stage-2 (fcvm #2179).
 *
 *   matrix   every row; exits 1 naming each row whose MMU is wrong.
 */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef uint64_t u64;

struct kvm_s2_mmu {
	int refcnt;
};

struct kvm {
	struct {
		struct kvm_s2_mmu mmu;
	} arch;
	struct kvm_s2_mmu nested_mmu;
	int mmu_lock;
	int lock_held;
};

struct kvm_vcpu {
	struct kvm *kvm;
	bool hyp_ctxt;
	u64 hcr_el2;
	bool vncr_request;
	struct {
		struct kvm_s2_mmu *hw_mmu;
	} arch;
};

static bool is_hyp_ctxt(const struct kvm_vcpu *vcpu)
{
	return vcpu->hyp_ctxt;
}

/* kvm_host.h: the lock is held for the guarded statement only. */
#define write_lock 0
#define scoped_guard(type, lock)                                           \
	for (int _once = ((*(lock))++, vcpu->kvm->lock_held++, 1); _once;  \
	     _once = 0, vcpu->kvm->lock_held--)

/* nested.c: takes a reference on a shadow MMU, under the mmu_lock. */
static struct kvm_s2_mmu *get_s2_mmu_nested(struct kvm_vcpu *vcpu)
{
	if (!vcpu->kvm->lock_held) {
		fprintf(stderr, "get_s2_mmu_nested() called without the mmu_lock\n");
		return NULL;
	}
	vcpu->kvm->nested_mmu.refcnt++;
	return &vcpu->kvm->nested_mmu;
}

#define HCR_EL2 0
#define HCR_NV (1UL << 42)
#define __vcpu_sys_reg(vcpu, reg) ((vcpu)->hcr_el2)
#define KVM_REQ_MAP_L1_VNCR_EL2 0
static void kvm_make_request(int req, struct kvm_vcpu *vcpu)
{
	(void)req;
	vcpu->vncr_request = true;
}

#include "arch/arm64/include/asm/kvm_mmu.h"
#include "arch/arm64/kvm/nested.c"

enum held { HELD_NULL, HELD_CANONICAL, HELD_NESTED };

static const char *const held_name[] = { "no MMU", "the canonical MMU", "a shadow MMU" };

/* One load: the vCPU's context and the MMU it holds before it. */
static int row(bool hyp_ctxt, enum held held)
{
	struct kvm kvm = { 0 };
	struct kvm_vcpu vcpu = { .kvm = &kvm, .hyp_ctxt = hyp_ctxt, .hcr_el2 = HCR_NV };
	struct kvm_s2_mmu *want;
	int refs_before;

	if (held == HELD_CANONICAL)
		vcpu.arch.hw_mmu = &kvm.arch.mmu;
	if (held == HELD_NESTED) {
		kvm.nested_mmu.refcnt = 1;
		vcpu.arch.hw_mmu = &kvm.nested_mmu;
	}
	refs_before = kvm.nested_mmu.refcnt;

	kvm_vcpu_load_hw_mmu(&vcpu);

	want = hyp_ctxt ? &kvm.arch.mmu : &kvm.nested_mmu;
	/* A guest hypervisor keeps a shadow MMU it held across a preemption. */
	if (hyp_ctxt && held == HELD_NESTED)
		want = &kvm.nested_mmu;
	const char *ctxt = hyp_ctxt ? "guest hypervisor context" : "nested guest context";
	if (vcpu.arch.hw_mmu != want) {
		fprintf(stderr, "%s holding %s: loaded %s, want %s\n", ctxt, held_name[held],
			vcpu.arch.hw_mmu == &kvm.arch.mmu ? "the canonical MMU" :
			vcpu.arch.hw_mmu == &kvm.nested_mmu ? "a shadow MMU" : "no MMU",
			want == &kvm.arch.mmu ? "the canonical MMU" : "a shadow MMU");
		return 1;
	}
	/* One reference per shadow MMU taken, none taken again for one already held. */
	int refs_want = refs_before + (!hyp_ctxt && held != HELD_NESTED);
	if (kvm.nested_mmu.refcnt != refs_want) {
		fprintf(stderr, "%s holding %s: shadow MMU references %d, want %d\n", ctxt,
			held_name[held], kvm.nested_mmu.refcnt, refs_want);
		return 1;
	}
	if (!hyp_ctxt && !vcpu.vncr_request) {
		fprintf(stderr, "%s holding %s: no request to map L1's VNCR page\n", ctxt,
			held_name[held]);
		return 1;
	}
	return 0;
}

int main(int argc, char **argv)
{
	int failed = 0;

	if (argc != 2 || strcmp(argv[1], "matrix")) {
		fprintf(stderr, "usage: %s matrix\n", argv[0]);
		return 2;
	}
	for (int hyp = 0; hyp <= 1; hyp++)
		for (int held = HELD_NULL; held <= HELD_NESTED; held++)
			failed |= row(hyp, held);
	return failed;
}
