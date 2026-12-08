import ResumeVerify.Spec

/-!
# The VMMs as they are

One rule book per VMM as fcvm pins it at `main` da5f2bb22, and the Firecracker chain #2211
moves every profile but the GPU and phone ones to (`forkChain`), every rule with the file and
line it was read from.
"Read" means read in the source at the named commit; nothing here was observed in a running
VM. Host KVM is Linux v7.3.3 for all of them (`Spec.lean`).
-/

namespace Resume

namespace Today

/-- Cloud Hypervisor, ejc3/cloud-hypervisor a354afd77 (branch fcvm-v52-sve-fix).

* **The save reads vCPU 0's redistributor and CPU interface for every vCPU of a VM that was
  booted, not restored.** The vGIC is created with `gicr_typers: vec![0; vcpu_count]`
  (hypervisor/src/kvm/aarch64/gic/mod.rs:274). `state()` passes that list to `get_redist_regs`
  and `get_icc_regs` (mod.rs:334-343), which put `typer & MPIDR_MASK` in each request
  (redist_regs.rs:114-122, icc_regs.rs:99-107). MPIDR 0 is vCPU 0 (v7.3.3
  vgic-kvm-device.c:484-509, arm.c:2931-2960). The one caller of `set_gicr_typers` is the
  restore (devices/src/gic.rs:66-71, from vmm/src/device_manager.rs:1809-1813), so a restored
  VM saves each vCPU's own.
* The image's counter is the one read at the save: `Vcpu::snapshot` calls `vcpu.state()`
  (vmm/src/cpu.rs:692-703), which reads every register of `KVM_GET_REG_LIST`
  (hypervisor/src/kvm/mod.rs:2921-2988). `pause` and `resume` leave the counter offset alone
  (vmm/src/cpu.rs:2623-2683, vmm/src/vm.rs:3256-3325): nothing in the tree issues
  `KVM_ARM_SET_COUNTER_OFFSET`.
* No request for `KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO` anywhere in the tree.
* The restore writes every register with the saved value, the clear-registers included
  (`access_redists_aux`, redist_regs.rs:132-157; `set_dist_regs`, dist_regs.rs:167-180): a bit
  the new VM has set and the image has not is not cleared. KVM enables every SGI of a new vCPU
  (v7.3.3 vgic-init.c:276-286), so an SGI the guest disabled is enabled in the clone.
* Every resume, in place or of a restored VM, raises each virtio queue's interrupt whether or
  not the queue has anything new ("to wake up the driver to avoid a livelock",
  virtio-devices/src/device.rs:404-431; still there upstream at 4969a51a3d3f, device.rs:483-485).
  Nothing else on the pause, the save or the resume writes to KVM: the pause flushes the
  pending and ITS tables into guest memory (devices/src/gic.rs:165-173) and the save reads.
* The restore makes each vCPU and restores it before it makes the next (`create_vcpu`,
  vmm/src/cpu.rs:974-1027, called per vCPU from `create_boot_vcpus`, cpu.rs:1525; vCPUs before
  devices, vmm/src/vm.rs:974, 1059): `KVM_ARM_VCPU_INIT` with `POWER_OFF` for every vCPU but
  the first (hypervisor/src/kvm/mod.rs:2607-2610), the registers in `KVM_GET_REG_LIST` order,
  in which `CNTPCT_EL0` precedes `CNTVCT_EL0` (v7.3.3 sys_regs.c:3748-3751, 5720-5733), then
  `KVM_SET_MP_STATE` (mod.rs:3150-3180). Then the vGIC: `GICD_CTLR` and the distributor, the
  redistributors of all vCPUs, the CPU interfaces of all vCPUs (gic/mod.rs:402-413). -/
def cloudHypervisor : Rules :=
  { name := "cloud-hypervisor",
    slotsFromRestore := true, cntAtPause := false, freeze := false, freezeLoaded := false,
    advance := false, levelInfo := false, clearInverted := false,
    nestedIcc := false, onSave := [], onResume := [.kick],
    restore := [.create false, .init false false, .cntp false, .cntv false, .regs false, .mp false,
                .create true, .init true true, .cntp true, .cntv true, .regs true, .mp true,
                .gic, .dist, .redist false, .redist true, .icc false, .icc true] }

/-- Cloud Hypervisor with the six upstream commits the fork is taking (branch
fcvm-v52-gic-identities, 4c327e57): each vCPU's redistributor and CPU interface addressed by
the MPIDR derived from its index, on the save as on the restore (bf326e7c, 4ae9f7c5), and the
clear-registers written with the complement of the saved bits (4c327e57). The CPU-interface
registers are read and written at their 64-bit width (35d0e9ab), which the model does not
distinguish. Nothing in the six touches the counter or the level information. -/
def cloudHypervisorRepin : Rules :=
  { cloudHypervisor with name := "cloud-hypervisor-repin", slotsFromRestore := false,
                         clearInverted := true }

/-- Cloud Hypervisor upstream, cloud-hypervisor/cloud-hypervisor 4969a51a3d3f (main, v55.0 and
117 commits), which fcvm is moving to, with `clock_restore_mode=preserve` (what fcvm will pass)
or `advance` (the default).

* Addressing and clear-registers as `cloudHypervisorRepin`
  (hypervisor/src/kvm/aarch64/gic/mod.rs:357, 428; redist_regs.rs:137; dist_regs.rs:176); the
  CPU-interface registers at 64 bits (icc_regs.rs:84, 100). Still no `LEVEL_INFO`.
* The counter is captured at the pause: `Vm::pause` reads the boot vCPU's
  `KVM_REG_ARM_TIMER_CNT` and the host's wall clock as soon as the vCPUs are quiesced
  (vmm/src/vm.rs:2915-2918; `snapshot_clock`, hypervisor/src/kvm/mod.rs:1165-1184), and the
  snapshot holds that (vm.rs:3002).
* A resume in place does nothing to it: for `SameHostResume`, `restore_clock` returns at once
  (kvm/mod.rs:1257-1268), so the counter has run through the pause.
* A restore writes one counter value through vCPU 0 at the resume, before the vCPUs run
  (`Vm::resume` calls `restore_guest_clock`, vm.rs:2877-2888, 2946-2947): the saved value for
  `preserve`, the saved value plus the wall time since the capture for `advance`
  (kvm/mod.rs:1278-1295). One write serves every vCPU because KVM's offset is the VM's
  (v7.3.3 arch_timer.c:1075-1090, include/kvm/arm_arch_timer.h:188-196). The per-vCPU register
  replay still writes each vCPU's saved counter first (kvm/mod.rs:3256-3261); the write at the
  resume is the last and wins.
* Every vCPU is created and given its `KVM_ARM_VCPU_INIT` first (`create_vcpu`,
  vmm/src/cpu.rs:1065-1094), then the saved states are replayed, on several threads
  (`create_vcpus`, cpu.rs:1169-1205; `Vcpu::restore`, cpu.rs:724-737). So no `KVM_CREATE_VCPU`
  and no `KVM_ARM_VCPU_INIT` follows a register replay: a later create would reset the VM's
  counter offsets and a later init would disarm a replayed timer (`Mutant.chInitLate`). The
  model replays vCPU 0 then vCPU 1; `upstream_replay_order` (`Proofs.lean`) is that the other
  order builds the same VM. The vGIC is made and restored after the vCPUs
  (`create_interrupt_controller` after `create_boot_vcpus`), in the order of a354afd77.
* After the first resume of a restored VM a virtio-net device announces itself: a config-change
  event with its interrupt (virtio-devices/src/net.rs:54-57, 100-106). That is an event of the
  device with its own (edge, MSI) interrupt, which the model's device may raise at any time
  once the guest runs. -/
def cloudHypervisorUpstream (advance : Bool) : Rules :=
  { name := if advance then "cloud-hypervisor-upstream-advance" else "cloud-hypervisor-upstream-preserve",
    slotsFromRestore := false, cntAtPause := true, freeze := false, freezeLoaded := !advance,
    advance := advance, levelInfo := false, clearInverted := true,
    nestedIcc := false, onSave := [], onResume := [.kick],
    restore := [.create false, .init false false, .create true, .init true true,
                .cntp false, .cntv false, .regs false, .mp false,
                .cntp true, .cntv true, .regs true, .mp true,
                .gic, .dist, .redist false, .redist true, .icc false, .icc true,
                .cntv false] }

/-- The same with the two vCPUs' states replayed in the other order. -/
def cloudHypervisorUpstreamSwapped (advance : Bool) : Rules :=
  { cloudHypervisorUpstream advance with
    restore := [.create false, .init false false, .create true, .init true true,
                .cntp true, .cntv true, .regs true, .mp true,
                .cntp false, .cntv false, .regs false, .mp false,
                .gic, .dist, .redist false, .redist true, .icc false, .icc true,
                .cntv false] }

/-- The order of a Firecracker restore (src/vmm/src/builder.rs `build_microvm_from_snapshot`):
all vCPUs made, with the vGIC after them (`Vm::create_vcpus`), then each vCPU's
`KVM_ARM_VCPU_INIT` from the saved features with `POWER_OFF` cleared
(src/vmm/src/arch/aarch64/vcpu.rs `save_state`, `restore_state`), its registers in the saved
order and `KVM_SET_MP_STATE`, then the vGIC: the distributor, then per vCPU its redistributor
and its CPU interface (src/vmm/src/arch/aarch64/gic/gicv3/regs/mod.rs `restore_state`).
Every register is written with the saved value, the clear-registers included
(src/vmm/src/arch/aarch64/gic/regs.rs:116-129; the lists at gicv3/regs/redist_regs.rs:39-49
and dist_regs.rs:36-49), as in Cloud Hypervisor. -/
def fcOrder (offset : Bool) : List Op :=
  [.create false, .create true, .gic] ++ (if offset then [.offset] else []) ++
  [.init false false, .cntp false, .cntv false, .regs false, .mp false,
   .init true false, .cntp true, .cntv true, .regs true, .mp true,
   .dist, .redist false, .icc false, .redist true, .icc true]

/-- fcvm's Firecracker fork before the fix of #630, ejc3/firecracker ba79650e (NV2 support, no
counter code): the registers are replayed as saved and nothing owns the counter offset. Each
vCPU's redistributor and CPU interface is addressed by that vCPU's saved MPIDR
(src/vmm/src/lib.rs `construct_kvm_mpidrs`, used by `save_state`).

What every pin of the fork writes to a paused source:

* At the save, before KVM's state is read (`Vmm::save_state` saves devices first,
  src/vmm/src/lib.rs), the vsock device publishes a `TRANSPORT_RESET` event in the SOURCE's
  event queue and raises its interrupt (`prepare_save` and `send_transport_reset_event`,
  src/vmm/src/devices/virtio/vsock/device.rs:479-487 and 258-291 at 091b3d9c811b, 466-474
  and 263-296 at 0f9feb269154): `.devEvent`. The
  source's vsock connections are reset by every snapshot, by Firecracker's design.
* At every resume `kick_virtio_devices` runs (src/vmm/src/lib.rs `resume_vm`). At ba79650e and
  on the nested pin up to 790258178c97 the vsock device's `kick` raises the event queue's
  interrupt whether or not an event was published (vsock/device.rs:408-424 at ba79650e and
  dbea5779): `.kick`. The default pin, and the nested pin from 0f9feb269154 on (a34d51c9,
  #2180), raise it only while a reset event waits for the guest (device.rs:408-435 at
  0f9feb269154, 436-457 at 091b3d9c811b), which in the model is the interrupt the save
  already raised.
* No `ICH_*_EL2` register is requested from the vGIC device: none is named anywhere under
  src/vmm/src/arch/aarch64 (`nestedIcc := false`). -/
def forkBefore630 : Rules :=
  { name := "fork-before-630",
    slotsFromRestore := false, cntAtPause := false, freeze := false, freezeLoaded := false,
    advance := false, levelInfo := false, clearInverted := false,
    nestedIcc := false, onSave := [.devEvent], onResume := [.kick], restore := fcOrder false }

/-- The fork as `main` (da5f2bb22) pins it for every profile but the nested ones (arm64 at
8750b5219068, amd64 at af888e7aec38) and the GPU and phone profiles, ejc3/firecracker
df341d66cfef (rootfs-config.toml `[firecracker]`): upstream 2a8d0138cdf9 and the default chain.
The default pin has been 091b3d9c811b since 615a8c691; against df341d66cfef it changes only
`Cargo.lock`, src/vmm/Cargo.toml and src/vmm/src/devices/virtio/vhost_user.rs, so this rule
book is that pin's too. Lines below are 091b3d9c811b's. It carries no counter code: for the
counter it is `forkBefore630`. Its guests are not hypervisors. Against `forkBefore630`:

* The clear-registers are written with the complement of the saved value (9e4961dad6ab:
  src/vmm/src/arch/aarch64/gic/regs.rs:136; `clears_on_write`, gicv3/regs/redist_regs.rs:66,
  dist_regs.rs:120): `clearInverted`.
* The vsock device's `kick` signals the event queue only while a reset event waits for the
  guest (src/vmm/src/devices/virtio/vsock/device.rs:436-457), which in the model is the
  interrupt the save already raised: no `.kick`. It also replays the TX queue's notification,
  which raises an interrupt only for descriptors the guest published, an event of the device
  the model's device may raise at any time once the guest runs. -/
def forkDefault : Rules :=
  { forkBefore630 with name := "fork-default", onResume := [], clearInverted := true }

/-- The fork as `main` (da5f2bb22) pins it for the nested arm64 profile, ejc3/firecracker
8750b5219068: dbea5779fb37 and one commit, which writes the clear-registers with the complement
of the saved value (src/vmm/src/arch/aarch64/gic/regs.rs:136; `clears_on_write`,
gicv3/regs/redist_regs.rs:66, dist_regs.rs:120): `clearInverted`. It is not on upstream main.
dbea5779fb37 has 0baf5b0b and 865fcab0 (the lines below are dbea5779fb37's): `KVM_ARM_SET_COUNTER_OFFSET` at boot, before the register replay of a
restore from vCPU 0's saved `CNTPCT_EL0` (src/vmm/src/builder.rs:520-535), and on `resume_vm`
moved by the time since `pause_vm` (src/vmm/src/lib.rs:478-524). A restored VM starts with
`paused_at_counter: None`, so the time between its load and its resume is not taken out.
This is the path on which the ioctl succeeds. A failed ioctl at a restore, or an image with no
`CNTPCT_EL0`, is logged and leaves the restore as `forkBefore630` does it (builder.rs:520-548);
a failed ioctl at a resume is an error and the VM stays paused.

This models 8750b5219068 and its `.kick`. The nested pin then moved to 790258178c97 (the EL2
virtual timer interrupt in the device tree, #2246, not modelled here) and to 0f9feb269154
(#2180), which adds a34d51c9: its `kick` signals the event queue only while a reset event waits, as
`forkDefault`'s does, so on that commit the `.kick` is the interrupt the save already raised. -/
def forkNested : Rules :=
  { name := "fork-nested",
    slotsFromRestore := false, cntAtPause := false, freeze := true, freezeLoaded := false,
    advance := false, levelInfo := false, clearInverted := true,
    nestedIcc := false, onSave := [.devEvent], onResume := [.kick], restore := fcOrder true }

/-- The fork's chain on upstream main with every patch fcvm carries, ejc3/firecracker
96d35ac08e49 (branch wip/fcvm-base-2a8d0138-nv2-r2: upstream 2a8d0138cdf9, the default chain to
df341d66cfef, and six commits: the x86_64 nested state, `--enable-nv2`, the counter offset, the
register dump, the dirty-log reset a slot at a time, and the `ICH_*_EL2` registers). This is
the target: #2211 moves every profile but the GPU and phone ones to it; `main` (da5f2bb22) does
not pin it yet. Read at that commit. Its counter and vGIC code is not behind `--enable-nv2`, so
it is the rule book of an ordinary guest and of a guest hypervisor. Lines are 96d35ac08e49's.

* Addressing as every pin of the fork: each vCPU's redistributor and CPU interface by that
  vCPU's saved MPIDR (`construct_kvm_mpidrs`, src/vmm/src/lib.rs:971, used by `save_state`,
  lib.rs:661).
* The clear-registers are written with the complement of the saved value
  (src/vmm/src/arch/aarch64/gic/regs.rs:154; `clears_on_write`,
  gicv3/regs/redist_regs.rs:66, dist_regs.rs:120): 9e4961dad6ab, `clearInverted`.
* A guest hypervisor's `ICH_HCR_EL2`, `ICH_VMCR_EL2`, `ICH_LR0..15_EL2` and the
  `ICH_AP0Rn_EL2`/`ICH_AP1Rn_EL2` its priority bits allow are read where the `ICC_*` registers
  are, when `KVM_HAS_DEVICE_ATTR` finds `ICH_HCR_EL2` for that MPIDR, and written after them
  (gicv3/regs/icc_regs.rs:39-66, 174-210, 214-218, 220-270): `nestedIcc`. KVM answers that
  attribute for a vCPU with a virtual EL2 only (v7.3.3 vgic-sys-reg-v3.c:366-370, 461-472),
  bounds the active-priority index as it does for `ICC_APxRn_EL1` (314-335), and its setters
  store the value and nothing else (300-305). A save that finds a vCPU with a virtual EL2 and
  no such registers is refused (lib.rs:675-682).
* The image's counter is the guest's counter at the pause: `save_state` writes the pause's
  host counter less the offset into `VmState::guest_counter_at_pause` (lib.rs:684-688); the
  vCPUs' saved `CNTPCT_EL0` are read later, at the save (src/vmm/src/arch/aarch64/vcpu.rs:233),
  and a load sets the offset from the field, not from them (src/vmm/src/builder.rs:623-629):
  `cntAtPause`. A state without the field, which an earlier build wrote, falls back to vCPU 0's
  saved `CNTPCT_EL0`; the layout mark refuses such a file anyway
  (src/vmm/src/snapshot/mod.rs:52-58).
* `pause_vm` records the host counter after the vCPUs are parked, once (lib.rs:582-596);
  `resume_vm` moves the offset on by the host time since, before the devices are kicked and the
  vCPUs run, and drops the record only once they run (lib.rs:546-575): `freeze`. A VM built
  from a snapshot is built paused with the load's host counter as its record
  (builder.rs:618, 733), so its first resume takes out the time since the load:
  `freezeLoaded`. At a boot the offset is the host counter (builder.rs:389-403).
* No request for `KVM_DEV_ARM_VGIC_GRP_LEVEL_INFO` anywhere under src/vmm/src: `levelInfo` is
  false, and break 3 stays.
* The save still publishes the vsock reset in the source's event queue and raises its
  interrupt (src/vmm/src/devices/virtio/vsock/device.rs:258-291, 479-487): `.devEvent`. A
  resume raises that queue's interrupt only while the event waits for the guest
  (device.rs:436-457), as the default pin does.
* A load: every vCPU made and the vGIC after them (`create_vcpus`,
  src/vmm/src/vstate/vm.rs:294; builder.rs:587-591), then `KVM_ARM_SET_COUNTER_OFFSET`
  (builder.rs:612-653), then for each vCPU its `KVM_ARM_VCPU_INIT`, its registers in the saved
  order and `KVM_SET_MP_STATE` (builder.rs:655-662; vcpu.rs:270), then the distributor and per
  vCPU its redistributor and its CPU interface (builder.rs:668), then the devices.
  `KVM_ARM_VCPU_INIT` is issued after the ioctl, not before it; it resets no offset (v7.3.3
  arch_timer.c `kvm_timer_vcpu_reset`). This is `fcOrder true`.
* This is the path on which the ioctl succeeds. A failed ioctl is logged and leaves the
  counters to the register replay, and the VM owns no offset (builder.rs:631-650). -/
def forkChain : Rules :=
  { name := "fork-chain",
    slotsFromRestore := false, cntAtPause := true, freeze := true, freezeLoaded := true,
    advance := false, levelInfo := false, clearInverted := true,
    nestedIcc := true, onSave := [.devEvent], onResume := [], restore := fcOrder true }

end Today

end Resume
