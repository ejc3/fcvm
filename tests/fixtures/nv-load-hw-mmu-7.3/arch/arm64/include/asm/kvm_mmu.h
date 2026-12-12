/*
 * Verbatim line ranges from Linux v7.3.6 arch/arm64/include/asm/kvm_mmu.h:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.6/arch/arm64/include/asm/kvm_mmu.h
 * Complete source SHA256: e12adc7da9652a9c5ca445f5396068319c43b0a750821088a75b60632ba80034
 * Lines 350-357.
 */

static inline bool kvm_is_nested_s2_mmu(struct kvm *kvm, struct kvm_s2_mmu *mmu)
{
	/*
	 * Be careful, mmu may not be fully initialised so do look at
	 * *any* of its fields.
	 */
	return &kvm->arch.mmu != mmu;
}
