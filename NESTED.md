# Nested Virtualization Guide

fcvm supports running VMs inside VMs using ARM64 FEAT_NV2. Host → L1 → L2 nesting works. This guide covers ARM64; for x86_64 see [x86_64](#x86_64). L3+ is blocked by FUSE-over-FUSE latency (~5x per level).

## Requirements

| Requirement | Details |
|-------------|---------|
| **Hardware** | ARM64 with FEAT_NV2 (Graviton3+: c7g.metal, c7gn.metal, r7g.metal) |
| **Host kernel** | The nested guest kernel's Linux series (7.3; fcvm's host kernel is 7.3.8), with `kvm-arm.mode=nested` boot parameter. An arm64 guest of a newer series than its host wedges L2 (#659) |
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
# Configures GRUB with kvm-arm.mode=nested
sudo ./fcvm setup --kernel-profile nested --install-host-kernel
sudo reboot
```

**Step 3: Verify nested KVM is enabled**

```bash
uname -r                                  # Should show 6.18-nested
cat /sys/module/kvm/parameters/mode       # Should show "nested"
ls -la /dev/kvm
```

<details>
<summary>Manual kernel build (alternative)</summary>

```bash
sudo apt-get install -y build-essential flex bison bc libelf-dev libssl-dev

cd /tmp
wget https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.18.2.tar.xz
tar xf linux-6.18.2.tar.xz && cd linux-6.18.2

make defconfig
./scripts/config --enable VIRTUALIZATION
./scripts/config --enable KVM
./scripts/config --enable CONFIG_FUSE_FS

make -j$(nproc)
sudo make modules_install && sudo make install

sudo sed -i 's/GRUB_CMDLINE_LINUX_DEFAULT="/GRUB_CMDLINE_LINUX_DEFAULT="kvm-arm.mode=nested /' /etc/default/grub
sudo update-grub && sudo reboot
```

</details>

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
2. HAS_EL2 + HAS_EL2_E2H0 vCPU features enabled (virtual EL2, nVHE mode)
3. vCPU boots at EL2h — guest kernel sees `is_hyp_mode_available() == true`
4. EL2 registers initialized: HCR_EL2, CNTHCTL_EL2, VMPIDR_EL2, VPIDR_EL2
5. Guest kernel initializes KVM, nested fcvm creates VMs using guest's KVM

## Performance

See [PERFORMANCE.md](PERFORMANCE.md#nested-virtualization) for full benchmarks. Summary:

- ~5-7x FUSE overhead at L2 due to FUSE-over-FUSE chaining
- Local disk ~4-7x overhead (virtio block only)
- L1: 40-53 Gbps network, L2: 8-13 Gbps (~4-5x overhead)
- L2 runs at the default 2 vCPUs; at 1 vCPU, L2 egress was 2.9 Gbit/s against 7.4 Gbit/s at 2 (median, one stream, #659)

## Testing

```bash
make test-root FILTER="-E 'test(=test_kvm_available_in_vm) | test(=test_nested_run_fcvm_inside_vm) | \
  test(=test_nested_l2_with_large_files) | test(=test_nested_l2_nfs) | test(=test_vsock_integrity_nested) | \
  test(=test_nested_l2_user_space_reads_the_kernels_counter)'"

# - test_kvm_available_in_vm: Verifies /dev/kvm in guest
# - test_nested_run_fcvm_inside_vm: Full fcvm-in-fcvm test
# - the other four: the nested tests CI keeps (CI_ROOT_BASE in the Makefile)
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

- **Nested tests disabled in CI**: L2/L3 tests pass individually but are slow (~5 min each) and occasionally timeout. Run manually with `make test-root FILTER=nested`.

## Related

- [PERFORMANCE.md](PERFORMANCE.md#nested-virtualization) — Nested benchmarks
- [.claude/CLAUDE.md](.claude/CLAUDE.md) — NV2 technical details, cache coherency fixes, kernel patches
