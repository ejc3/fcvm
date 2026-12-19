# Nested Virtualization Guide

fcvm supports running VMs inside VMs using ARM64 FEAT_NV2. Host → L1 → L2 → L3 → L4 nesting works; each level is slower than the one above it ([Performance](#performance)). This guide covers ARM64; for x86_64 see [x86_64](#x86_64).

## Requirements

| Requirement | Details |
|-------------|---------|
| **Hardware** | ARM64 with FEAT_NV2 (Graviton3+: c7g.metal, c7gn.metal, r7g.metal) |
| **Host kernel** | The nested guest kernel's Linux series (7.3; fcvm's host kernel is 7.3.8), with the boot parameters `kvm-arm.mode=nested arm64.nv2`. An arm64 guest of a newer series than its host wedges L2 (#659) |
| **Nested kernel** | Pre-built from releases or `fcvm setup --kernel-profile nested --build-kernels` |
| **Hypervisor** | Firecracker fork with NV2 support, configured via kernel profile (Cloud Hypervisor does not support nested ARM64) |

## Setting Up an EC2 Instance

**Step 1: Launch a metal instance**

```bash
# Must be a metal instance for FEAT_NV2 hardware support
aws ec2 run-instances \
    --instance-type c7g.metal \
    --image-id ami-0xyz...  # Ubuntu 24.04 ARM64
```

**Step 2: Install fcvm and set up host kernel**

```bash
cargo install fcvm

# Download nested kernel profile and install as host kernel
# Configures GRUB with kvm-arm.mode=nested arm64.nv2
sudo ./fcvm setup --kernel-profile nested --install-host-kernel
sudo reboot
```

**Step 3: Verify nested KVM is enabled**

```bash
uname -r                                  # Should show 7.3.8-fcvm-<sha> (a 7.3 release, 7.3.8 or later)
cat /sys/module/kvm/parameters/mode       # Should show "nested"
ls -la /dev/kvm
```

From a checkout of this repository, `make install-host-kernel` builds the same host kernel and installs it. It carries fcvm's host KVM patches (`kernel/patches-arm64-host/`), which a stock kernel does not have, and writes `kvm-arm.mode=nested arm64.nv2` to GRUB.

## Getting the Nested Kernel

If you already have a host with nested KVM enabled, first check that its kernel runs the nested guest kernel's series (7.3). If it is older, install fcvm's host kernel and reboot before installing the nested kernel:

```bash
uname -r   # must be 7.3.8 or a later 7.3 release
sudo ./fcvm setup --kernel-profile nested --install-host-kernel   # only if older; then reboot

# Download pre-built kernel (~20MB)
./fcvm setup --kernel-profile nested

# Or build locally (~10-20 minutes)
./fcvm setup --kernel-profile nested --build-kernels
```

The nested kernel (7.3.8) includes CONFIG_KVM=y, EL2 support, the MMFR4 patch that lets `arm64.nv2` tell the guest it has NV2 (ID_AA64MMFR4_EL1.NV_frac = 1, NV2_ONLY; 2 would claim FEAT_NV2p1), FUSE, and TUN/VETH/netfilter for nested networking.

## Running Nested VMs

```bash
# Start outer VM with nested kernel profile
sudo ./fcvm podman run \
    --name outer-vm \
    --network bridged \
    --kernel-profile nested \
    --privileged \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    # Map the directory containing the fcvm binary so the inner VM can run /opt/fcvm/fcvm
    --map "$(dirname "$(command -v fcvm)")":/opt/fcvm \
    nginx:alpine

# Verify nested KVM works
./fcvm exec --pid <outer_pid> --vm -- dmesg | grep -i kvm
# Should show: "kvm [1]: VHE mode initialized successfully"

# Run inner VM
./fcvm exec --pid <outer_pid> --vm -- \
    /opt/fcvm/fcvm podman run --name inner --network bridged alpine:latest echo "nested!"
```

## How It Works

1. `FCVM_NV2=1` (auto-set with `--kernel-profile nested`) passes `--enable-nv2` to Firecracker
2. The HAS_EL2 vCPU feature is enabled without HAS_EL2_E2H0, so the guest gets a virtual EL2 in VHE mode (E2H=1)
3. vCPU boots at EL2h — guest kernel sees `is_hyp_mode_available() == true`
4. EL2 registers initialized: HCR_EL2 (with E2H set), VMPIDR_EL2, VPIDR_EL2
5. Guest kernel initializes KVM, nested fcvm creates VMs using guest's KVM

## Performance

See [PERFORMANCE.md](PERFORMANCE.md#nested-virtualization) for full benchmarks. Summary:

- ~5-7x FUSE overhead at L2 due to FUSE-over-FUSE chaining
- Local disk ~4-7x overhead (virtio block only)
- L1: 40-53 Gbps network, L2: 8-13 Gbps (~4-5x overhead)
- L2 runs at the default 2 vCPUs; at 1 vCPU, L2 egress was 2.9 Gbit/s against 7.4 Gbit/s at 2 (median, one stream, #659)
- L3, measured on one c8gd.metal-24xl (host and nested guest kernel 7.3.6, main a9ba4fc0e, six runs, #2250): L2 cold-boots L3, and L3 reached its container's first output 68.1 to 76.1 s after L2 started it. `test_nested_l3` took 115.6 to 128.9 s with L1 restored from its pre-start snapshot, and 212.2 s on the run that built that snapshot. Between L2 and L3, one stream moved 164 Mbit/s out of L3 and 1008 Mbit/s into it.

## Testing

```bash
make test-root FILTER="-E 'test(=test_kvm_available_in_vm) | test(=test_nested_run_fcvm_inside_vm) | \
  test(=test_nested_l2_with_large_files) | test(=test_nested_l2_nfs) | test(=test_vsock_integrity_nested) | \
  test(=test_nested_l2_user_space_reads_the_kernels_counter)'"

# - test_kvm_available_in_vm: Verifies /dev/kvm in guest
# - test_nested_run_fcvm_inside_vm and the four after it: the five nested tests CI runs (CI_ROOT_BASE in the Makefile)

# The deeper levels, which CI does not run (97 to 225 s each for L3, 1227 to 1424 s for L4):
make test-root FILTER="-E 'test(=test_nested_l3) | test(=test_nested_l3_network_fuse) | \
  test(=test_nested_l3_network_nfs) | test(=test_nested_l4)'"
```

`FILTER=kvm` is a substring match on test names: it selects `test_kvm_available_in_vm` and some unit tests, and none of the nested VM tests above.

## Limitations

- This guide and the L2 tests cover ARM64. x86_64 nests through Intel VT-x or AMD-V and has the restriction under [x86_64](#x86_64).
- Requires bare-metal instance (c7g.metal)
- Depth: on a c8g.metal-24xl (host kernel 7.3.6, guest kernel 7.3.8) the three L3 tests take 97 to 225 s and `test_nested_l4` takes 1227 to 1424 s, most of it L4's guest booting. Graviton4 has no FEAT_FGT, so KVM traps every debug register access a guest hypervisor makes at virtual EL2; `kernel/patches-arm64/nv-debug-ownership-needs-debug-enabled.vm.patch` keeps those traps from compounding at each level, and without it L4 had not come up 54 minutes after L3 started it

## x86_64

The `nested` profile also has an x86_64 kernel, built with `CONFIG_KVM_INTEL` and `CONFIG_KVM_AMD` (`kernel/nested-x86.conf`). The host needs Intel VT-x or AMD-V with nested virtualization enabled (`nested=1` for `kvm_intel` or `kvm_amd`), which means a bare-metal instance such as c5.metal.

What the repo's own evidence supports (#664, commit fc81ab1c):

- `/dev/kvm` is present in an x86_64 guest. `test_kvm_available_in_vm` runs on both architectures and checks that the node exists, is a character device, and is readable and writable from the guest and from the container. It does not open KVM or start an inner VM, and it does not pass `--no-snapshot`, so it says nothing about whether KVM is usable there.
- Running fcvm inside that guest works only when the outer VM cold booted. In CI run 27323861536 the five L2 tests passed on the x64 runner with the snapshot cache disabled and failed with it enabled: an outer VM restored from the snapshot cache has no usable VMX, and the inner VM's start times out.
- Start the outer VM with `--no-snapshot` (or `FCVM_NO_SNAPSHOT=1`) so it never restores from the cache.
- The cause was Firecracker not saving KVM's nested state: Linux executes VMXON when kvm_intel loads, and a restore without that state leaves the guest's next VMX instruction faulting (its kernel oopses in `kvm_spurious_fault`). The `phone` profile's Firecracker (ejc3/firecracker#23, merged into `agent/vfio-uffd-populate`) saves and restores it, and `make phone-test` runs a VM inside a restored phone VM (docs/fleet/ARCHITECTURE.md, "Phones mode"). The `nested` profile's x86 Firecracker does not have the change yet.
- The L2 tests are compiled for aarch64 only, so CI does not cover the x86_64 inner-VM flow.

## Known Issues

- **CI runs a subset**: CI runs the five nested tests listed under [Testing](#testing) and leaves the others out. The comment above `CI_ROOT_BASE` in the Makefile gives the reason for each; for the three L3 tests and `test_nested_l4` it is their run time. `make test-root FILTER=nested` runs every test whose name contains "nested".

## Related

- [PERFORMANCE.md](PERFORMANCE.md#nested-virtualization) — Nested benchmarks
- [.claude/CLAUDE.md](.claude/CLAUDE.md) — NV2 technical details, cache coherency fixes, kernel patches
