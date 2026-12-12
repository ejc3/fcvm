/*
 * Verbatim line ranges from Linux v7.3.6 arch/arm64/kvm/nested.c:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.6/arch/arm64/kvm/nested.c
 * Complete source SHA256: 579ee0f507258d3c8acc9a3e0f7f551763181aebf5633b0478dc2dedff430154
 * Lines 881-899.
 * tests/test_kernel_patch_invariants.rs applies
 * kernel/patches-arm64-host/nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch
 * to these files, then compiles them into a C harness.
 */

void kvm_vcpu_load_hw_mmu(struct kvm_vcpu *vcpu)
{
	/*
	 * If the vCPU kept its reference on the MMU after the last put,
	 * keep rolling with it.
	 */
	if (is_hyp_ctxt(vcpu)) {
		if (!vcpu->arch.hw_mmu)
			vcpu->arch.hw_mmu = &vcpu->kvm->arch.mmu;
	} else {
		if (!vcpu->arch.hw_mmu) {
			scoped_guard(write_lock, &vcpu->kvm->mmu_lock)
				vcpu->arch.hw_mmu = get_s2_mmu_nested(vcpu);
		}

		if (__vcpu_sys_reg(vcpu, HCR_EL2) & HCR_NV)
			kvm_make_request(KVM_REQ_MAP_L1_VNCR_EL2, vcpu);
	}
}
