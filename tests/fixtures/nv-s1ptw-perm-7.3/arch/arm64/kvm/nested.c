/*
 * Verbatim line ranges from Linux v7.3.6 arch/arm64/kvm/nested.c:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.6/arch/arm64/kvm/nested.c
 * The file is the same in Linux v7.3.8 arch/arm64/kvm/nested.c, which the arm64 nested guest kernel pins:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.8/arch/arm64/kvm/nested.c
 * Complete source SHA256: 579ee0f507258d3c8acc9a3e0f7f551763181aebf5633b0478dc2dedff430154
 * Lines 957-986, each range separated by one blank line.
 * tests/test_kernel_patch_invariants.rs applies
 * kernel/patches-arm64-host/nv-treat-s1ptw-permission-faults-specially.patch to these files,
 * then compiles the functions it names from them into a C harness.
 */

/*
 * Returns non-zero if permission fault is handled by injecting it to the next
 * level hypervisor.
 */
int kvm_s2_handle_perm_fault(struct kvm_vcpu *vcpu, struct kvm_s2_trans *trans)
{
	bool forward_fault = false;

	trans->esr = 0;

	if (!kvm_vcpu_trap_is_permission_fault(vcpu))
		return 0;

	if (kvm_vcpu_trap_is_iabt(vcpu)) {
		if (vcpu_mode_priv(vcpu))
			forward_fault = !kvm_s2_trans_exec_el1(vcpu->kvm, trans);
		else
			forward_fault = !kvm_s2_trans_exec_el0(vcpu->kvm, trans);
	} else {
		bool write_fault = kvm_is_write_fault(vcpu);

		forward_fault = ((write_fault && !trans->writable) ||
				 (!write_fault && !trans->readable));
	}

	if (forward_fault)
		trans->esr = esr_s2_fault(vcpu, trans->level, ESR_ELx_FSC_PERM);

	return forward_fault;
}
