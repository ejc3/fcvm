/* SPDX-License-Identifier: GPL-2.0-only */
/*
 * Runs the 7.3 decision whether a stage-2 permission fault taken by a nested
 * guest (L2) goes to its guest hypervisor (L1): kvm_s2_handle_perm_fault()
 * from arch/arm64/kvm/nested.c, with the ESR helpers it calls from
 * kvm_emulate.h and esr.h and the exec checks from kvm_nested.h, each the
 * release's own text, with or without
 * kernel/patches-arm64-host/nv-treat-s1ptw-permission-faults-specially.patch
 * applied. The excerpts are included below, after the stubs for what they
 * need and do not define.
 *
 * Each row is one fault: its exception class, ESR_EL2.S1PTW and WnR, and L1's
 * stage-2 entry for the page (readable, writable, XN). On a permission fault
 * during L2's stage-1 walk (S1PTW set) the page holds L2's descriptors, so L1's
 * read and write permissions decide, never its exec permission, whatever the
 * exception class. A fault L1's entry does not allow must be forwarded, or the
 * host relaxes its shadow entry to L1's permissions, which leaves it as it
 * was, and L2 takes the same fault again (fcvm #2476: an instruction abort
 * with S1PTW on a descriptor page L1 maps R|X).
 *
 *   matrix   every row; exits 1 naming each row whose forwarding is wrong.
 */
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
typedef u64 phys_addr_t;

#define UL(x) (x##UL)
#define GENMASK(h, l) (((~0UL) << (l)) & (~0UL >> (63 - (h))))
#define FIELD_GET(mask, reg) (((reg) & (mask)) >> __builtin_ctzll(mask))
/* arch/arm64/include/asm/kvm_pgtable.h */
#define KVM_PTE_LEAF_ATTR_HI_S2_XN GENMASK(54, 53)

struct kvm {
	bool xnx;
};

struct kvm_vcpu {
	struct kvm *kvm;
	bool priv;
	struct {
		struct {
			u64 esr_el2;
		} fault;
	} arch;
};

/* cpus_have_final_cap(ARM64_HAS_XNX) && the VM's ID_AA64MMFR1_EL1.XNX */
static inline bool kvm_has_xnx(struct kvm *kvm)
{
	return kvm->xnx;
}

/* The vCPU's PSTATE mode is not EL0. */
static inline bool vcpu_mode_priv(const struct kvm_vcpu *vcpu)
{
	return vcpu->priv;
}

#include "arch/arm64/include/asm/esr.h"
#include "arch/arm64/include/asm/kvm_nested.h"
#include "arch/arm64/include/asm/kvm_emulate.h"

/* The release builds the forwarded ESR from the original with the FSC replaced. */
static int esr_s2_fault(struct kvm_vcpu *vcpu, int level, u32 fsc)
{
	return (kvm_vcpu_get_esr(vcpu) & ~ESR_ELx_FSC) | (fsc + level);
}

#include "arch/arm64/kvm/nested.c"

#define IABT ESR_ELx_EC_IABT_LOW
#define DABT ESR_ELx_EC_DABT_LOW
#define XN_NONE 0
#define XN_ALL 2

struct row {
	const char *name;
	u64 ec;
	bool s1ptw, wnr, permission;
	bool readable, writable;
	u8 xn;
	bool priv;
	bool forward;
};

static const struct row rows[] = {
	{ "S1PTW instruction abort at EL0, L1 maps the descriptor page R|X (#2476)",
	  IABT, true, false, true, true, false, XN_NONE, false, true },
	{ "S1PTW instruction abort at EL1, L1 maps the descriptor page R|X (#2476)",
	  IABT, true, false, true, true, false, XN_NONE, true, true },
	{ "S1PTW instruction abort, L1 maps the descriptor page R|W and never executable",
	  IABT, true, false, true, true, true, XN_ALL, false, false },
	{ "S1PTW instruction abort, L1 maps the descriptor page W|X without R",
	  IABT, true, false, true, false, true, XN_NONE, false, true },
	{ "S1PTW data abort, L1 maps the descriptor page R only",
	  DABT, true, false, true, true, false, XN_NONE, false, true },
	{ "S1PTW data abort, L1 maps the descriptor page R|W",
	  DABT, true, false, true, true, true, XN_ALL, false, false },
	{ "instruction abort at EL0, L1 maps the page R|W and never executable",
	  IABT, false, false, true, true, true, XN_ALL, false, true },
	{ "instruction abort at EL1, L1 maps the page R|W and never executable",
	  IABT, false, false, true, true, true, XN_ALL, true, true },
	{ "instruction abort, L1 maps the page R|X",
	  IABT, false, false, true, true, false, XN_NONE, false, false },
	{ "data read, L1 maps the page R only",
	  DABT, false, false, true, true, false, XN_NONE, false, false },
	{ "data read, L1 maps the page W without R",
	  DABT, false, false, true, false, true, XN_NONE, false, true },
	{ "data write, L1 maps the page R only",
	  DABT, false, true, true, true, false, XN_NONE, false, true },
	{ "data write, L1 maps the page R|W",
	  DABT, false, true, true, true, true, XN_NONE, false, false },
	{ "S1PTW translation fault is not a permission fault",
	  IABT, true, false, false, false, false, XN_ALL, false, false },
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
		struct kvm kvm = { .xnx = false };
		struct kvm_vcpu vcpu = { .kvm = &kvm, .priv = r->priv };
		/* A level 3 permission fault, or a level 3 translation fault (0x07). */
		u64 fsc = r->permission ? ESR_ELx_FSC_PERM_L(3) : 0x07;
		struct kvm_s2_trans trans = {
			.readable = r->readable,
			.writable = r->writable,
			.level = 3,
			.esr = 0xdead,
			.desc = (u64)r->xn << 53,
		};
		int forwarded;

		vcpu.arch.fault.esr_el2 = (r->ec << ESR_ELx_EC_SHIFT) | ESR_ELx_IL |
					  (r->s1ptw ? ESR_ELx_S1PTW : 0) |
					  (r->wnr ? ESR_ELx_WNR : 0) | fsc;
		forwarded = kvm_s2_handle_perm_fault(&vcpu, &trans);
		if (!!forwarded != r->forward) {
			fprintf(stderr, "%s (ESR_EL2 %#llx): %s, expected %s\n", r->name,
				(unsigned long long)vcpu.arch.fault.esr_el2,
				forwarded ? "forwarded to L1" : "kept by the host",
				r->forward ? "forwarded to L1" : "kept by the host");
			failures++;
		} else if (forwarded && !esr_fsc_is_permission_fault(trans.esr)) {
			fprintf(stderr, "%s: forwarded with ESR %#x, not a permission fault\n",
				r->name, trans.esr);
			failures++;
		} else if (!forwarded && trans.esr != 0) {
			fprintf(stderr, "%s: kept by the host with ESR %#x left in trans\n",
				r->name, trans.esr);
			failures++;
		}
	}
	return failures ? 1 : 0;
}
