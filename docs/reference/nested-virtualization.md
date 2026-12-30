## Nested Virtualization

fcvm supports running inside another fcvm VM using ARM64 FEAT_NV2.
Recursive nesting (Host → L1 → L2 → ...) is enabled via the `arm64.nv2` kernel boot parameter.

### Requirements

- **Hardware**: ARM64 with FEAT_NV2 (Graviton3+, c7g.metal)
- **Host kernel**: 7.3.8 with `kvm-arm.mode=nested`, built from `kernel/patches-arm64-host`.
  The host must not be older than the L1 guest kernel: a 6.19 or later L1 on a 6.18 host
  wedges L2 (#659)
- **Nested kernel**: Custom kernel with CONFIG_KVM=y (use `--kernel-profile nested`)

### Host Kernel

**Install host kernel**: `make install-host-kernel` (builds kernel, installs to /boot, updates GRUB).
Patches from `kernel/patches-arm64-host/` are applied automatically during the build: the
patches it shares with the 7.3.8 nested guest, linked from `kernel/patches-arm64/`, and the
host-only KVM exit patches.

**Current patches**:
- `nv2-targeted-shadow-s2-unmap.patch`: upstream e6084aecaeef and its series, so an
  MMU notifier invalidation unmaps only the shadow stage-2 mappings of the invalidated range
  (#1274): the v7.4-rc1 series ported onto 7.3.8, plus one record per shadow block
- `mmfr4-override.vm.patch`: ID register override for recursive nesting (guest only)

**VM Graceful Shutdown (PSCI)**:
- fc-agent uses `poweroff -f` to trigger PSCI SYSTEM_OFF (function ID 0x84000008)
- KVM forwards this to Firecracker via KVM_EXIT_SYSTEM_EVENT
- NOTE: `halt -f` does NOT trigger PSCI - it just enters a WFI loop without calling PSCI

### How It Works

1. The nested profile sets `firecracker_args = "--enable-nv2"` (`rootfs-config.toml`)
2. fcvm passes `--enable-nv2` to Firecracker, which enables the `HAS_EL2` vCPU feature
3. vCPU boots at EL2h in VHE mode (E2H=1) so guest kernel sees HYP mode available
4. EL2 registers are initialized: HCR_EL2, VMPIDR_EL2, VPIDR_EL2
5. Guest kernel initializes KVM: "VHE mode initialized successfully"
6. `arm64.nv2` boot param overrides MMFR4 to advertise NV2 support
7. L1 KVM reports `KVM_CAP_ARM_EL2=1`, enabling recursive L2+ VMs

### Running Nested VMs

```bash
# Build nested kernel (first time only, ~10-20 min)
fcvm setup --kernel-profile nested --build-kernels

# Run outer VM with nested kernel profile
sudo fcvm podman run \
    --name outer \
    --network bridged \
    --kernel-profile nested \
    --privileged \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    nginx:alpine

# Inside outer VM, run inner fcvm
fcvm podman run --name inner --network bridged alpine:latest
```

### Key Firecracker Changes

Firecracker fork with NV2 support (configured in kernel profile)

- `HAS_EL2` (bit 7): Enables virtual EL2 for guest in VHE mode
- Boot at EL2h: Guest kernel must see CurrentEL=EL2 on boot
- VHE mode (E2H=1): Required for NV2 support in guest (nVHE mode doesn't support NV2)
- VMPIDR_EL2/VPIDR_EL2: Proper processor IDs for nested guests

### Tests

```bash
make test-root FILTER="-E 'test(=test_kvm_available_in_vm) | test(=test_nested_run_fcvm_inside_vm) | \
  test(=test_nested_l2_with_large_files) | test(=test_nested_l2_nfs) | test(=test_vsock_integrity_nested) | \
  test(=test_nested_l2_user_space_reads_the_kernels_counter)'"
```

- `test_kvm_available_in_vm`: Verifies /dev/kvm works in guest
- `test_nested_run_fcvm_inside_vm`: Full nested virtualization test
- the other four are the nested tests CI keeps (`CI_ROOT_BASE` in the Makefile)

`FILTER=kvm` is a substring match on test names. On arm64 it selects `test_kvm_available_in_vm`
and four unit tests, and none of the nested VM tests above.

### Recursive Nesting: The ID Register Problem (Solved)

**Problem**: L1's KVM initially reported `KVM_CAP_ARM_EL2=0`, blocking L2+ VMs.

**Root cause**: ARM architecture provides no mechanism to virtualize ID registers for virtual EL2.

1. Host KVM stores correct emulated ID values in `kvm->arch.id_regs[]`
2. `HCR_EL2.TID3` controls trapping of ID register reads - but only for **EL1 reads**
3. When guest runs at virtual EL2 (with NV2), ID register reads are EL2-level accesses
4. EL2-level accesses don't trap via TID3 - they read hardware directly
5. Guest sees `MMFR4=0` (hardware), not `MMFR4=NV2_ONLY` (emulated)

**Solution**: Use kernel's ID register override mechanism with `arm64.nv2` boot parameter.

1. Added `arm64.nv2` alias for `id_aa64mmfr4.nv_frac=1` (NV2_ONLY)
2. Changed `FTR_LOWER_SAFE` to `FTR_HIGHER_SAFE` for MMFR4 to allow upward overrides
3. Kernel patch: `kernel/patches-arm64/mmfr4-override.vm.patch` (guest kernels only)

**The value is 1, and 2 is a different feature.** ID_AA64MMFR4_EL1.NV_frac is 0 NV_NV2,
1 NV2_ONLY, 2 NV2P1, 3 NV3 (`arch/arm64/tools/sysreg`, Linux 7.3.3). The alias set 2 until
2026-11-28, which told every nested guest it had FEAT_NV2p1 on CPUs that have not.
Measured on a c8gd.metal-24xl (#2249), reading CNTVCT_EL0 at EL0 against the kernel's
`cycle_last` in the vDSO data page:

| nested kernel | host | L1 | L2 | L3 |
|---|---|---|---|---|
| NV_frac = 2 (L1 logs `FEAT_NV2p1`) | +0.4 to +1.6 ms | +5 to +15 ms | -9 to -73 s | not read |
| NV_frac = 1 | +0.3 to +1.6 ms | +0.8 to +15 ms | +5 to +15 ms | +13 ms |

With 2, the counter L2's user space reads is behind the one its kernel keeps time with by
L1's counter at L2's creation. The vDSO's difference wraps through the 56-bit clocksource
mask and overflows, so every vDSO clock in L2 was up to 2^41 ns (2199 s) from the kernel's
and jumped by multiples of 2^33 ns (8.59 s) whenever NTP moved the multiplier: 38 jumps in
179 samples. Anything in L2 that waits for an absolute monotonic deadline taken from the
vDSO waits out that gap (a Python `time.sleep(0.5)` took the test's whole 1140 s), and
tokio's timers fire at once or not for half an hour: "Firecracker socket not ready after 5
seconds", and #2246's restore watcher retrying 520 times a second. It needs no counter
offset from the VMM: a Firecracker that never calls KVM_ARM_SET_COUNTER_OFFSET shows the
same gap. Which FEAT_NV2p1-conditional path in L1's KVM makes the two counters differ has
not been traced (candidates in 7.3.3: `timer_set_traps` writing CNTKCTL_EL1 instead of
CNTHCTL_EL2, the save of a guest hypervisor's CNTHCTL_EL2, the CPACR_EL1 trap).

**Why the kernel and the vDSO read different counters at all: the device tree.** That
gap needs two things, and the false FEAT_NV2p1 was the second. The first was in the
device tree Firecracker gave a guest with EL2: its timer node listed four interrupts
(PPIs 13, 14, 11, 10) and not the EL2 virtual timer's (PPI 12, INTID 28). A kernel at EL2
with VHE then prints `arch_timer: [Firmware Bug]: VHE-capable CPU without EL2 virtual
timer interrupt`, takes its tick from the EL2 physical timer (`cp15 timer running at ...
(hyp-phys)`) and keeps time on the physical counter, while its vDSO reads the virtual
one. nested.arm64's Firecracker lists PPI 12 for a guest started with `--enable-nv2`
since 790258178c97; the kernel then runs on the EL2 virtual timer (`hyp-virt`) and reads
the counter its vDSO reads. Measured on one boot of a c8gd.metal-24xl (host
7.3.3-fcvm-57abeebe8d9c) with the nested kernel that still set NV_frac to 2, in L2:

| nested Firecracker | mode | L2 kernel timer | CNTVCT_EL0 - `cycle_last` | vDSO - syscall |
|---|---|---|---|---|
| 8750b5219068, four interrupts | snapshot | hyp-phys | -71.389 s | +2127.630 s |
| 8750b5219068 | `FCVM_NO_SNAPSHOT=1` | hyp-phys | -64.314 s | +2134.699 s |
| 790258178c97, five | snapshot | hyp-virt | +0.009 s | +7 us |
| 790258178c97 | `FCVM_NO_SNAPSHOT=1` | hyp-virt | +0.018 s | +6 us |

Both fixes stay: a guest must not be told it has FEAT_NV2p1, and a guest with EL2 must be
told its EL2 virtual timer's interrupt. The fifth interrupt also shortens nested boots:
`test_nested_l3`, five runs each in rotated order on that boot with today's nested kernel
(NV_frac 1), took 276.7 s from L2's marker to L3's on 8750b5219068 (261.3 to 297.0) and
202.5 s on 790258178c97 (196.9 to 206.8); L1 to L2 77.3 s against 76.0 s.
`test_a_guest_with_el2_gets_the_hypervisor_virtual_timer_interrupt` reads the timer node
and the kernel's `arch_timer` interrupt in a guest of the nested profile. Only that
profile starts Firecracker with `--enable-nv2`, so only its pin moved.

An override may tell a guest about a feature the hypervisor below emulates, never about
one it does not.
`the_nv2_boot_parameter_claims_nv2_only` pins the value, and
`test_nested_l2_user_space_reads_the_kernels_counter` reads the counters and each level's
FEAT_NV2p1 detection.

**Why it's safe**: The host KVM *does* provide NV2 emulation - we're just fixing the guest's
view of this capability. We're not faking a feature, we're correcting a visibility issue.

**Verification**:
```
$ dmesg | grep mmfr4
CPU features: SYS_ID_AA64MMFR4_EL1[23:20]: forced to 1

$ check_kvm_caps
KVM_CAP_ARM_EL2 (cap 240) = 1
  -> Nested virtualization IS supported by KVM (VHE mode)
```

### Known NV2 Architectural Limitations

ARM's FEAT_NV2 has fundamental architectural issues acknowledged by Linux kernel maintainers.
These affect memory visibility, register access, and timer emulation under nested virtualization.

**Kernel source citations** (from `torvalds/linux` master branch):

From [`arch/arm64/kvm/nested.c`](https://github.com/torvalds/linux/blob/master/arch/arm64/kvm/nested.c):
> "In yet another example where FEAT_NV2 is fscking broken, accesses to MDSCR_EL1 are redirected to the VNCR despite having an effect at EL2."

> "One of the many architectural bugs in FEAT_NV2 is that the guest hypervisor can write to HCR_EL2 behind our back"

From [`arch/arm64/kvm/arch_timer.c`](https://github.com/torvalds/linux/blob/master/arch/arm64/kvm/arch_timer.c):
> "Paper over NV2 brokenness by publishing the interrupt status bit. This still results in a poor quality of emulation"

> "NV2 badly breaks the timer semantics by redirecting accesses to the EL1 timer state to memory"

**Impact on fcvm**: Under L2 (nested) VMs, vsock packet fragmentation can trigger memory visibility
issues due to double Stage 2 translation (L2 GPA → L1 S2 → L1 HPA → L0 S2 → physical). Large writes
that fragment into multiple vsock packets may see stale/zero data instead of actual content.

**Status on 6.18.60**: the two DSB patches below were dropped in #770. Host and guest kernels
built without them (and without the WFx and PSCI debug patches) passed 13 rounds of five
nested checks on a c8g.metal-48xl (65 of 65, 2026-11-08): `test_kvm_available_in_vm`,
`test_nested_run_fcvm_inside_vm`, `test_nested_l2_nfs`, `test_nested_l2_with_large_files` and
`test_vsock_integrity_nested`. FUSE max_write stays unbounded. If the corruption below comes back, `FCVM_FUSE_MAX_WRITE=32768`
limits writes to 32 KB.

### L2 Cache Coherency Fix (2026-01, on 6.18.3; patches dropped on 6.18.60)

**Problem**: L2 FUSE-over-FUSE corrupted with unbounded max_write (~1MB). After ~3-10MB
transferred, L1 reads all zeros where L2's data should be.

**Error pattern**:
```
STREAM CORRUPTION: zero-length message at count=67 after 10489619 bytes
peek_bytes=128 hex=00 00 00 00 00 00 00 ... (128 bytes of zeros)
```

**Data path**:
1. L2 app writes to FUSE → L2 fc-agent multiplexer → L2 vsock → virtio ring
2. L2 kicks virtio (trap to L1 KVM)
3. L1 Firecracker reads from virtio ring (mmap of guest memory)
4. L1 VolumeServer writes to L1 FUSE → Host FS

**Investigation**:
- Raw vsock works fine (2MB packets, 4480/4480 tests pass)
- Only FUSE-over-FUSE path triggers corruption (many small requests/responses)
- Corruption happens when L1 reads virtio ring and sees stale/zero data

**Root cause**: Under double Stage 2 translation, L2's writes to the virtio ring weren't
visible to L1's mmap reads due to missing cache synchronization at nested guest exit.

**Solution**: Add `dsb(sy)` in `kvm_nested_sync_hwstate()` - a full system data synchronization
barrier that ensures all L2 writes complete and are visible before returning to L1.

```c
// In arch/arm64/kvm/nested.c
dsb(sy);  // Full system barrier - ensures L2 writes visible to L1
```

**Why it works**: The DSB SY barrier forces cache coherency across the entire system, including
the mmap'd guest memory that Firecracker reads. ISH (inner-shareable) barriers weren't sufficient
because the double S2 translation creates a cross-domain cache coherency issue.

**Test results**: With the DSB SY patch, 100MB file copies through FUSE-over-FUSE complete
successfully with unbounded max_write (~1MB packets). Test: `make test-root FILTER=nested_l2_with_large`

**Dropped on 6.18.60 (#770)**: `test_nested_l2_with_large_files`, which now copies 32 MiB of random
data each way through FUSE-over-FUSE at unbounded max_write and compares the round trip (past the
~10 MB where the corruption appeared), `test_vsock_integrity_nested` and the other nested tests
pass on 6.18.60 host and guest kernels built without either barrier
(`nv2-vsock-cache-sync.patch` in `kvm_nested_sync_hwstate()`, `nv2-vsock-rx-barrier.patch` in
`virtio_transport_rx_work()`). Which change between 6.18.3 and 6.18.60 removed the need for them
was not identified.

### NV2 Snapshot Lifecycle: Timer Coherence + One Restore Path (#630, 2026-06)

The "nested tests are too slow/flaky" disables (Jan 2026) traced to TWO snapshot-lifecycle
bugs, both fixed. Neither was an inherent NV2 limitation:

**1. The guest's clock ran while it was paused (firecracker fork fix).** Nothing owned the
VM's counter offset, so the guest's counter kept running while the vCPUs were out of
`KVM_RUN`: a VM resumed in place after a snapshot had its clock ahead by the whole pause, and
every timer that came due in that time fired at once. A restore's register replay does not
move the clock forward: on a `CNTVCT`/`CNTPCT` write KVM stores `now - value` in the VM-wide
physical offset and keeps nothing in `CNTVOFF_EL2` storage (read at v6.18.3 and v7.3.3;
measured by `verify/probe` on v7.3.3 only), so the counters continue from the saved values,
except that a saved `CNTVOFF_EL2` of X on the last vCPU replayed leaves the physical counter X
behind. Why restore-hit boots measured slow before the fix and fast after is not explained by
this and is open. `kvm_timer_emulate` at about 14k a second can be the exit rate of a guest
hypervisor without FEAT_ECV (read: both EL1 timers are emulated again on every exit whether
or not one fires), so that count alone does not show timers firing; the trace's `should_fire`
field would. Fix: firecracker owns the VM-wide counter offset via `KVM_ARM_SET_COUNTER_OFFSET`.
It is set at boot (zero-based counters), set before the register replay on restore, and
advanced by the pause duration on resume, so the guest clock FREEZES while a VM is paused
(fcvm's pre-start snapshot pauses VMs for many seconds). The reading and the measurement are
in `verify/ResumeVerify/REPAIRS.md`, 7 (`make verify-counter-probe`).

**2. Event-loop starvation after pause→save→resume (fcvm design fix).** Resuming the VM that
just produced a snapshot intermittently left Firecracker's single device event-loop thread
spinning (94 CPU-seconds measured), starving every virtio queue: `NETDEV WATCHDOG: transmit
queue 0 timed out` in the guest, stalled FUSE-over-vsock, apparent 100x guest slowdowns that
self-heal minutes later. Restored VMs never storm (fresh process, fresh event loop):
create+resume stormed 3/3 under load; restore was clean 12/12. Fix: the snapshot-miss path
CONVERGES on the restore path — create the pre-start snapshot, tear the throwaway VM down,
and relaunch by restoring it. Snapshot hit and miss now run the exact same flow.

**Copy-on-write on the File backend (2026-09).** In CI's arm64 SnapshotEnabled lane
`test_nested_run_fcvm_inside_vm` took 470 to 708 s, against 22 s in the SnapshotDisabled lane
on the same heads. The only difference is that the SnapshotEnabled L1 is restored from its
pre-start snapshot, and that restore used Firecracker's File backend. File maps memory.bin
MAP_PRIVATE, so L1's first write to each page is a host copy-on-write. On arm64 the
MMU-notifier invalidate for that copy reaches `kvm_unmap_gfn_range`, which calls
`kvm_nested_s2_unmap` and unmaps every nested stage-2 MMU over its whole range, so each first
write by L1 discards all of L2's translations. NV2 restores therefore page in through an
implicit UFFD copy server (`direct_restore_memory` in `src/commands/snapshot.rs`), which fills
anonymous memory that later writes do not copy. The chain is from reading
arch/arm64/kvm/mmu.c and nested.c; it has not been traced on hardware.

**Copy-on-write after a Full snapshot of the source (#1264).** The same invalidation reaches a
cold-booted NV2 source through `snapshot create`. A Full snapshot that reads every guest page
maps each page the guest never wrote to the shared zero page (a 1 GiB L1: 0 such pages before
the dump, 144,696 after), so after the resume each first write to one is a copy-on-write that
unmaps every shadow stage-2: ~600k exits/s on one IPA, guest soft lockups of 74 s, and
`--resume-snapshot-network` unacknowledged for 40 s or more, in 12 of 337 pre-start snapshots
on a pbox. The NV2 fork's Full dump leaves those pages as holes without reading them (pagemap
and mincore say they have no page table entry), so the source keeps them unmapped and its
first write is an ordinary anonymous fault. It still reads every page of a restore through a
userfaultfd, of file-backed memory, and of a memory file it overwrites in place.
`test_snapshot_create_leaves_nv2_source_pages_unmapped` (tests/test_kvm.rs) counts the
zero-page pages across one snapshot.

**Targeted shadow stage-2 unmap (#1274).** `kernel/patches-arm64/nv2-targeted-shadow-s2-unmap.patch`
carries upstream e6084aecaeef and its series (v7.4-rc1) on the 7.3.8 host and nested
kernels: KVM records
each shadow mapping's canonical and nested IPA ranges, and an MMU-notifier invalidation unmaps
only the shadow mappings that overlap the invalidated canonical range. With the host compacting
memory every second, `test_nested_l2_with_large_files` passed in 32 s on the patched host
(206,243 invalidations, none through `kvm_nested_s2_unmap`); on the unpatched host its first try
failed after 849 s. The hand port's differences from upstream are in the patch description;
`nv2_invalidation_unmaps_only_the_shadow_mappings_of_the_invalidated_range`
(tests/test_kernel_patch_invariants.rs) runs each pinned kernel's patched functions in a C
harness, against excerpts in `tests/fixtures/nv2-s2-tracking-<series>/`. CI
runners get the patched host kernel only from a runner AMI built after the patch reaches main.

**Debugging these**: guest `dd if=/dev/zero of=/dev/null` per-CPU (healthy ≈ 19 GB/s on
Graviton3; storms read 0.07-0.3 GB/s), host `ftrace` on `kvm:kvm_timer_emulate`, per-thread
CPU of the firecracker process (`/proc/<fc>/task/*/stat` field 14+15), and the fork's
env-gated `FC_DEBUG_REG_DUMP` / `FC_DEBUG_REG_DIFF` register instrumentation.

**Historical note — "L2 single vCPU requirement"**: multi-vCPU L2 VMs hitting NETDEV
WATCHDOG (TX queue not serviced) was previously attributed to NV2 cross-vCPU interrupt
issues. That symptom matches bug 2 (host event loop starvation, which always reports the
watchdog on the queue's CPU). The `--cpu 1` default for L2 launches was removed in #659:
on 6.18.60 host and guest kernels, 40 runs of the L2 NFS, large-file and network tests at
2 vCPUs passed, and each L2's own `dmesg` held no NETDEV WATCHDOG or queue timeout. L2
egress with one stream went from a median 2.9 Gbit/s at 1 vCPU to 7.4 Gbit/s at 2.
