/*
 * Verbatim line ranges from Linux v7.3.6 arch/arm64/include/asm/kvm_nested.h:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.6/arch/arm64/include/asm/kvm_nested.h
 * The file is the same in Linux v7.3.8 arch/arm64/include/asm/kvm_nested.h, which the arm64 nested guest kernel pins:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.8/arch/arm64/include/asm/kvm_nested.h
 * Complete source SHA256: c15ab343081d711ecd1a3399ecd307553542c06f2ab18bb2ca4c46f9b74fc62e
 * Lines 90-98, 131-161, each range separated by one blank line.
 * tests/test_kernel_patch_invariants.rs applies
 * kernel/patches-arm64-host/nv-treat-s1ptw-permission-faults-specially.patch to these files,
 * then compiles the functions it names from them into a C harness.
 */

struct kvm_s2_trans {
	phys_addr_t output;
	unsigned long block_size;
	bool writable;
	bool readable;
	int level;
	u32 esr;
	u64 desc;
};

static inline bool kvm_s2_trans_exec_el0(struct kvm *kvm, struct kvm_s2_trans *trans)
{
	u8 xn = FIELD_GET(KVM_PTE_LEAF_ATTR_HI_S2_XN, trans->desc);

	if (!kvm_has_xnx(kvm))
		xn &= 0b10;

	switch (xn) {
	case 0b00:
	case 0b01:
		return true;
	default:
		return false;
	}
}

static inline bool kvm_s2_trans_exec_el1(struct kvm *kvm, struct kvm_s2_trans *trans)
{
	u8 xn = FIELD_GET(KVM_PTE_LEAF_ATTR_HI_S2_XN, trans->desc);

	if (!kvm_has_xnx(kvm))
		xn &= 0b10;

	switch (xn) {
	case 0b00:
	case 0b11:
		return true;
	default:
		return false;
	}
}
