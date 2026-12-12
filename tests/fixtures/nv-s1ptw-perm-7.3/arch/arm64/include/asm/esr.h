/*
 * Verbatim line ranges from Linux v7.3.6 arch/arm64/include/asm/esr.h:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.6/arch/arm64/include/asm/esr.h
 * The file is the same in Linux v7.3.8 arch/arm64/include/asm/esr.h, which the arm64 nested guest kernel pins:
 * https://raw.githubusercontent.com/gregkh/linux/v7.3.8/arch/arm64/include/asm/esr.h
 * Complete source SHA256: 67bc565a28b88bab37cb180a906bc412e89d9fd87b8445797c4da0da84c73de5
 * Lines 44, 48, 73-76, 78-79, 87-88, 111-112, 115, 123, 140, 474-482, each range separated by one blank line.
 * tests/test_kernel_patch_invariants.rs applies
 * kernel/patches-arm64-host/nv-treat-s1ptw-permission-faults-specially.patch to these files,
 * then compiles the functions it names from them into a C harness.
 */

#define ESR_ELx_EC_IABT_LOW	UL(0x20)

#define ESR_ELx_EC_DABT_LOW	UL(0x24)

#define ESR_ELx_EC_SHIFT	(26)
#define ESR_ELx_EC_WIDTH	(6)
#define ESR_ELx_EC_MASK		(UL(0x3F) << ESR_ELx_EC_SHIFT)
#define ESR_ELx_EC(esr)		(((esr) & ESR_ELx_EC_MASK) >> ESR_ELx_EC_SHIFT)

#define ESR_ELx_IL_SHIFT	(25)
#define ESR_ELx_IL		(UL(1) << ESR_ELx_IL_SHIFT)

#define ESR_ELx_WNR_SHIFT	(6)
#define ESR_ELx_WNR		(UL(1) << ESR_ELx_WNR_SHIFT)

#define ESR_ELx_S1PTW_SHIFT	(7)
#define ESR_ELx_S1PTW		(UL(1) << ESR_ELx_S1PTW_SHIFT)

#define ESR_ELx_FSC		(0x3F)

#define ESR_ELx_FSC_PERM	(0x0C)

#define ESR_ELx_FSC_PERM_L(n)	(ESR_ELx_FSC_PERM + (n))

static inline bool esr_fsc_is_permission_fault(unsigned long esr)
{
	esr = esr & ESR_ELx_FSC;

	return (esr == ESR_ELx_FSC_PERM_L(3)) ||
	       (esr == ESR_ELx_FSC_PERM_L(2)) ||
	       (esr == ESR_ELx_FSC_PERM_L(1)) ||
	       (esr == ESR_ELx_FSC_PERM_L(0));
}
