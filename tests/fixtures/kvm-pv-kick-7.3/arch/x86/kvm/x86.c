/*
 * Verbatim line range from Linux v7.3.9 arch/x86/kvm/x86.c:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.9/arch/x86/kvm/x86.c
 * The excerpted lines are the same in Linux v7.3.8 arch/x86/kvm/x86.c, which the host kernel pins:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.8/arch/x86/kvm/x86.c
 * Complete source SHA256: 335f58ab5589aae1dd26677c5b9b994a5a075e162ed0028e9d0c4b12705a0ad8 (v7.3.9; v7.3.8 is
 * 78e9346f86e794c71ba1f5a85849b8a0dcf7d3b54a1ea749abe99301757c9efd, and differs only in
 * WRITE_ONCE(vcpu->cpu, cpu) at line 2619, outside the lines used here)
 * Lines 10589-10614.
 * tests/test_kernel_patch_invariants.rs applies
 * kernel/patches-x86-host/0003-kvm-x86-keep-a-pending-pv-kick-across-async-page-ready.patch
 * to this file, then compiles the function it names from it into a C harness.
 */
void kvm_arch_async_page_present(struct kvm_vcpu *vcpu,
				 struct kvm_async_pf *work)
{
	struct kvm_lapic_irq irq = {
		.delivery_mode = APIC_DM_FIXED,
		.vector = vcpu->arch.apf.vec
	};

	if (work->wakeup_all)
		work->arch.token = ~0; /* broadcast wakeup */
	else
		kvm_del_async_pf_gfn(vcpu, work->arch.gfn);
	trace_kvm_async_pf_ready(work->arch.token, work->cr2_or_gpa);

	if ((work->wakeup_all || work->notpresent_injected) &&
	    kvm_pv_async_pf_enabled(vcpu) &&
	    !apf_put_user_ready(vcpu, work->arch.token)) {
		WRITE_ONCE(vcpu->arch.apf.pageready_pending, true);
		kvm_apic_set_irq(vcpu, &irq, NULL);
	}

	vcpu->arch.apf.halted = false;
	kvm_set_mp_state(vcpu, KVM_MP_STATE_RUNNABLE);
}

void kvm_arch_async_page_present_queued(struct kvm_vcpu *vcpu)
