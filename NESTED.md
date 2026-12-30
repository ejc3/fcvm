# Nested Virtualization Guide

fcvm supports running VMs inside VMs using ARM64 FEAT_NV2. Host → L1 → L2 → L3 → L4 nesting works; each level is slower than the one above it ([Performance](#performance)). This guide covers ARM64; for x86_64 see [x86_64](#x86_64).

## Requirements

| Requirement | Details |
|-------------|---------|
| **Hardware** | ARM64 with FEAT_NV2 (Graviton3+: c7g.metal, c7gn.metal, r7g.metal) |
| **Host kernel** | The nested guest kernel's Linux series (7.3; fcvm's host kernel is 7.3.8), booted with `kvm-arm.mode=nested`. An arm64 guest of a newer series than its host wedges L2 (#659). fcvm's host kernel adds patches some nested features need (Step 2) |
| **Nested kernel** | Pre-built from releases or `fcvm setup --kernel-profile nested --build-kernels` |
| **Hypervisor** | Firecracker fork with NV2 support, configured via kernel profile (Cloud Hypervisor does not support nested ARM64) |

## Setting Up an EC2 Instance

**Step 1: Launch a metal instance**

```bash
# Must be a metal instance for FEAT_NV2 hardware support
# The host kernel build needs 40 GiB free, so give the root volume room.
aws ec2 run-instances \
    --instance-type c7g.metal \
    --image-id ami-0xyz... \
    --block-device-mappings 'DeviceName=/dev/sda1,Ebs={VolumeSize=100}'
# --image-id: Ubuntu 24.04 ARM64
```

**Step 2: Build and install the host kernel**

The host kernel is built from the running kernel's config, `kernel/host-arm64.conf`, and fcvm's host patches in `kernel/patches-arm64-host/` (KVM nested virtualization, FUSE, memory management), which a stock kernel does not have. For example, `test_nested_clone_of_l1_snapshotted_while_l2_runs_keeps_l2_interrupts` needs `nv-load-shadow-s2-for-a-vcpu-restored-in-nested-context.patch`. The build needs a checkout of this repository, the packages and Rust toolchain fcvm builds with (see [Prerequisites](README.md#prerequisites)), the kernel build packages below, and 40 GiB free where it builds (`scripts/check-host-kernel-build.sh` checks the last two). It takes 15 to 30 minutes.

```bash
sudo apt-get update && sudo apt-get install -y \
    git jq qemu-utils busybox-static pkg-config libssl-dev clang libclang-dev make \
    podman skopeo uidmap slirp4netns fuse3 libfuse3-dev passt btrfs-progs musl-tools \
    iproute2 iptables e2fsprogs libseccomp-dev zstd \
    build-essential bc bison flex libelf-dev libdw-dev dwarves debhelper rsync kmod cpio patch
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y && . "$HOME/.cargo/env"
git clone https://github.com/ejc3/fcvm.git && cd fcvm
make install-host-kernel   # builds fcvm, then the kernel; writes kvm-arm.mode=nested arm64.nv2 to GRUB
sudo reboot
```

The installer writes `arm64.nv2` too; only the guest kernel acts on it. The build leaves the fcvm binary at `target/release/fcvm` in the checkout. After the reboot, the commands below use it through `FCVM`:

```bash
FCVM="$HOME/fcvm/target/release/fcvm"
```

**Step 3: Verify nested KVM is enabled**

```bash
uname -r                                  # 7.3.8-fcvm-<sha>
grep -o 'kvm-arm.mode=[a-z]*' /proc/cmdline   # kvm-arm.mode=nested
sudo dmesg | grep 'kvm \['                # ... VHE+NV2 mode initialized successfully
ls -la /dev/kvm
```

## Getting the Nested Kernel

Build fcvm first if you skipped Step 2 (`make build` in a checkout, with the packages from Step 2) and set `FCVM` as above.

If you already have a host with nested KVM enabled, first check that its kernel runs the nested guest kernel's series (7.3). If it does not, or you need the features fcvm's host patches provide, install fcvm's host kernel (Step 2) and reboot before installing the nested kernel:

```bash
uname -r   # must be a 7.3 release
make install-host-kernel   # only if not, from a checkout; then reboot

# Download pre-built kernel (~20MB)
"$FCVM" setup --kernel-profile nested

# Or build locally (~10-20 minutes)
"$FCVM" setup --kernel-profile nested --build-kernels
```

The nested kernel (7.3.8) includes CONFIG_KVM=y, EL2 support, the MMFR4 patch that lets `arm64.nv2` tell the guest it has NV2 (ID_AA64MMFR4_EL1.NV_frac = 1, NV2_ONLY; 2 would claim FEAT_NV2p1), FUSE, and TUN/VETH/netfilter for nested networking.

## Running Nested VMs

```bash
# Start outer VM with nested kernel profile. The second --map gives the outer VM the
# directory that holds the fcvm binary, so it can run /opt/fcvm/fcvm.
sudo "$FCVM" podman run \
    --name outer-vm \
    --network bridged \
    --kernel-profile nested \
    --privileged \
    --map /mnt/fcvm-btrfs:/mnt/fcvm-btrfs \
    --map "$(dirname "$FCVM")":/opt/fcvm \
    nginx:alpine

# Verify nested KVM works
sudo "$FCVM" exec --name outer-vm --vm -- dmesg | grep -i kvm
# Should show a line ending in "mode initialized successfully"

# Run inner VM
sudo "$FCVM" exec --name outer-vm --vm -- /bin/sh -c '
    mkdir -p /mnt/fcvm-btrfs/nd
    FCVM_DATA_DIR=$(mktemp -d /mnt/fcvm-btrfs/nd/XXXXXXXX) || exit 1
    mkdir "$FCVM_DATA_DIR/state" "$FCVM_DATA_DIR/vm-disks"
    export FCVM_DATA_DIR
    /opt/fcvm/fcvm podman run --name inner --network bridged alpine:latest echo "nested!"
    status=$?
    rm -rf "$FCVM_DATA_DIR"
    exit "$status"'
```

The fcvm in each outer VM needs a data directory of its own. File locks do not reach from a guest to
the host through `--map`, so an inner fcvm that shared one with the host or with another outer VM
could take their running VMs for abandoned ones and clean them up (#1393).

## How It Works

1. The nested profile's `firecracker_args = "--enable-nv2"` (`rootfs-config.toml`) is passed to Firecracker
2. The HAS_EL2 vCPU feature is enabled without HAS_EL2_E2H0, so the guest gets a virtual EL2 in VHE mode (E2H=1)
3. vCPU boots at EL2h, so the guest kernel sees `is_hyp_mode_available() == true`
4. EL2 registers initialized: HCR_EL2 (with E2H set), VMPIDR_EL2, VPIDR_EL2
5. Guest kernel initializes KVM, nested fcvm creates VMs using guest's KVM

## Performance

See [PERFORMANCE.md](PERFORMANCE.md#nested-virtualization) for full benchmarks. Summary:

- FUSE at L2 took 3.8 to 6.3 times as long as at L1, because each request crosses two FUSE layers
- Local disk at L2 took 4.5 (read) to 9.9 (write with one fsync) times as long as at L1
- Network: L1 63 to 74 Gbit/s, L2 14 to 27 Gbit/s, 2.8 to 4.6 times slower (medians of 7 runs; iperf3 table in PERFORMANCE.md)
- L2 runs at the default 2 vCPUs; at 1 vCPU, L2 egress was 2.9 Gbit/s against 7.4 Gbit/s at 2 (median, one stream, #659) on 6.18.60 kernels
- L3, measured on one c8gd.metal-24xl (host and nested guest kernel 7.3.6, main a9ba4fc0e, #2250), five runs of `test_nested_l3` and one of `test_nested_l3_network_fuse`: L2 cold-boots L3, and L3 reached its container's first output 68.1 to 76.1 s after L2 started it. `test_nested_l3` took 115.6 to 128.9 s with L1 restored from its pre-start snapshot, and 212.2 s on the run that built that snapshot. In the network run, one stream between L2 and L3 moved 164 Mbit/s out of L3 and 1008 Mbit/s into it.
- On a c8g.metal-24xl (host kernel 7.3.6, guest kernel 7.3.8), the three L3 tests take 97 to 225 s and `test_nested_l4` takes 1227 to 1424 s, most of it L4's guest booting. Graviton4 has no FEAT_FGT, so KVM traps every debug register access a guest hypervisor makes at virtual EL2; `kernel/patches-arm64/nv-debug-ownership-needs-debug-enabled.vm.patch` keeps those traps from compounding at each level, and without it L4 had not come up 54 minutes after L3 started it.

## Testing

```bash
make test-root FILTER="-E 'test(=test_kvm_available_in_vm) | test(=test_nested_run_fcvm_inside_vm) | \
  test(=test_nested_l2_with_large_files) | test(=test_nested_l2_nfs) | test(=test_vsock_integrity_nested) | \
  test(=test_nested_l2_user_space_reads_the_kernels_counter)'"

# - test_kvm_available_in_vm: verifies /dev/kvm in the guest
# - the other five are the nested tests CI runs on arm64 (CI_ROOT_BASE in the Makefile):
#   test_nested_run_fcvm_inside_vm, test_nested_l2_with_large_files, test_nested_l2_nfs,
#   test_vsock_integrity_nested, test_nested_l2_user_space_reads_the_kernels_counter

# The deeper levels, which CI does not run (on a c8g.metal-24xl: 97 to 225 s each for L3, 1227 to 1424 s for L4):
make test-root FILTER="-E 'test(=test_nested_l3) | test(=test_nested_l3_network_fuse) | \
  test(=test_nested_l3_network_nfs) | test(=test_nested_l4)'"
```

`FILTER=kvm` is a substring match on test names: it selects `test_kvm_available_in_vm` and some unit tests, and none of the nested VM tests above.

## Limitations

- This guide covers ARM64. x86_64 nests through Intel VT-x or AMD-V; see [x86_64](#x86_64).
- Requires a bare-metal instance (for example c7g.metal).
- Each level is slower than the one above it: L4 takes over 20 minutes to run its test, most of it L4's guest booting ([Performance](#performance)).

## x86_64

The `nested` profile also has an x86_64 kernel, built with `CONFIG_KVM_INTEL` and `CONFIG_KVM_AMD` (`kernel/nested-x86.conf`). The host needs Intel VT-x or AMD-V with nested virtualization enabled (`nested=1` for `kvm_intel` or `kvm_amd`), which means a bare-metal instance such as c5.metal.

What the repo's own evidence supports (#664, commit fc81ab1c):

- `/dev/kvm` is present in an x86_64 guest. `test_kvm_available_in_vm` runs on both architectures and checks that the node exists, is a character device, and is readable and writable from the guest and from the container. It does not open KVM or start an inner VM, and it does not pass `--no-snapshot`, so it says nothing about whether KVM is usable there.
- Running fcvm inside an outer VM restored from its snapshot works. Until the `nested` profile's x86 Firecracker saved KVM's nested state, it did not: Linux executes VMXON when kvm_intel loads, and a restore without that state left the guest's next VMX instruction faulting (its kernel oopsed in `kvm_spurious_fault`). In CI run 27323861536 the five L2 tests passed with the snapshot cache disabled and failed with it enabled, and the workaround was to start the outer VM with `--no-snapshot`. The `nested` profile's x86_64 kernel now runs the `[firecracker]` build (`rootfs-config.toml`), which saves and restores that state (`KVM_GET_NESTED_STATE`). In main run 50502901579 (4cdcc80a6), the Host-Root-x64-SnapshotEnabled job restored the outer VM from the snapshot cache and both `test_nested_l2_nfs` and `test_nested_run_fcvm_inside_vm` passed.
- The L2, L3 and L4 tests compile on both architectures. `test_nested_l2_user_space_reads_the_kernels_counter`, `test_nested_clone_of_l1_snapshotted_while_l2_runs_keeps_l2_interrupts` and `test_vsock_integrity_nested` are arm64 only, so x64 CI runs three of the five CI nested tests, and its SnapshotEnabled lane two.

## Known Issues

- **CI runs a subset**: CI runs the five nested tests listed under [Testing](#testing) on arm64 (three on x64) and leaves the others out; the SnapshotEnabled lane also leaves out `test_nested_l2_with_large_files` (`CI_NESTED_FILTER`). The comment above `CI_ROOT_BASE` in the Makefile lists most of the skipped tests, with a reason for some; for the three L3 tests and `test_nested_l4` it is their run time. `make test-root FILTER=nested` runs every test whose name contains "nested" except the ignored `test_nested_l2_with_benchmarks`, one at a time; with L4 it takes more than half an hour.

## Related

- [PERFORMANCE.md](PERFORMANCE.md#nested-virtualization): nested benchmarks
- [docs/reference/nested-virtualization.md](docs/reference/nested-virtualization.md): NV2 technical details, cache coherency fixes, kernel patches
