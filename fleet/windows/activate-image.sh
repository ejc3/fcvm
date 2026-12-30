#!/bin/bash
# Activate an installed Windows image on the machine its sandboxes run on, and prove it lasts.
#
#   activate-image.sh DISK FIRMWARE SETUP_LOG
#
# Windows binds the evaluation's activation to the hardware it is done on. An image activated in
# QEMU read "Licensed" there, 10 days of grace in a sandbox, and "expired" after them (#3211).
# So DISK, which fcvm-finish.ps1's install stage has powered off, boots twice more, each time
# with `fcvm vm run --guest windows`: the VMM, devices, CPUs and memory a sandbox has.
#
#   activate   with a way out: pasta joins the VM's namespace for this boot. The guest activates
#              online (slmgr /ato), closes its outbound firewall and powers off.
#   check      with no way out, as every sandbox: the guest must still read "Licensed".
#
# DISK is replaced by the disk the check boot powered off, and SETUP_LOG by the guest's whole
# setup log. DISK must be on fcvm's store: each VM runs a reflink copy of it, which a hard link
# keeps when fcvm removes the VM's directory.
#
#   FCVM   the fcvm binary (default: target/release/fcvm of this checkout), with the Cloud
#          Hypervisor `fcvm setup --cloud-hypervisor` installs
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
DISK=$(realpath "$1") FIRMWARE=$(realpath "$2") SETUP_LOG=$(realpath -m "$3")
FCVM=${FCVM:-$HERE/../../target/release/fcvm}
# What the fleet agent gives a sandbox (src/fleet/agent/windows.rs).
CPUS=2
MEM_MIB=4096
# Each boot took under 2 minutes; a guest that has not powered off by then is stuck.
BOOT_DEADLINE_SECS=${WINDOWS_BOOT_DEADLINE_SECS:-900}

say() { echo "activate-image: $*" >&2; }
die() { say "$*"; exit 1; }
umask 077
RUN=$DISK.activate.$$
mkdir "$RUN"
PIDS=()
cleanup() {
  local pid
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  for pid in "${PIDS[@]}"; do wait "$pid" 2>/dev/null || true; done
  PIDS=()
}
trap 'cleanup; rm -rf "$RUN"' EXIT

boot() { # STAGE
  local stage=$1 t0=$SECONDS t1 vm state holder dir live report pasta root=()
  # fcvm stays in the caller's cgroup, so stopping the caller's unit stops the VM too.
  FCVM_CGROUP_PARENT=none "$FCVM" vm run --name "windows-image-$stage-$$" --firmware "$FIRMWARE" --disk "$DISK" \
    --cpu "$CPUS" --mem "$MEM_MIB" --guest windows > "$RUN/$stage.log" 2>&1 &
  vm=$!; PIDS+=("$vm")
  fail() { tail -n 40 "$RUN/$stage.log" >&2; die "$stage: $*"; }
  until state=$("$FCVM" ls --json | jq -ce --argjson pid "$vm" '.[] | select(.pid == $pid and .holder_pid != null and .config.vm_disk_dir != null)'); do
    kill -0 "$vm" 2>/dev/null || fail "fcvm exited before the VM started"
    [ $((SECONDS - t0)) -lt 60 ] || fail "the VM did not start within 60 s"
    sleep 0.2
  done
  holder=$(jq -r .holder_pid <<< "$state")
  dir=$(jq -r .config.vm_disk_dir <<< "$state")
  live=$(find "$dir" -type f -name rootfs.raw)
  ln "$live" "$RUN/$stage.raw" || fail "$DISK is not on fcvm's store"
  local ns=(nsenter -t "$holder" -U -n --preserve-credentials --)
  "${ns[@]}" python3 "$HERE/image_tool.py" collect 10.0.2.1 4601 "$RUN/$stage.report" &
  report=$!; PIDS+=("$report")
  if [ "$stage" = activate ]; then
    # The addresses the guest agent sets: gateway and resolver 10.0.2.2. pasta answers for both
    # on a tap of its own, bridged to the VM's. Nothing reaches the host's loopback but DNS.
    [ "$(id -u)" != 0 ] || root=(--runas 0:0)
    pasta --foreground --quiet "${root[@]}" --ipv4-only --ns-ifname pasta0 -a 10.0.2.100 -n 255.255.255.0 -g 10.0.2.2 \
      --dns-forward 10.0.2.2 --no-map-gw --no-dhcp -m 1500 -t none -u none -T none -U none "$holder" 2> "$RUN/pasta.log" &
    pasta=$!; PIDS+=("$pasta")
    until "${ns[@]}" ip link set pasta0 master br0 up 2>/dev/null; do
      kill -0 "$pasta" 2>/dev/null || { cat "$RUN/pasta.log" >&2; fail "pasta exited"; }
      sleep 0.1
    done
  fi
  while kill -0 "$vm" 2>/dev/null; do
    [ $((SECONDS - t0)) -lt "$BOOT_DEADLINE_SECS" ] || fail "the guest did not power off within $BOOT_DEADLINE_SECS s"
    sleep 1
  done
  wait "$vm" || fail "fcvm exited with status $?"
  # The collector writes the report once the guest has sent all of it, which can be after the VM is
  # gone; one that never got a report waits for ever.
  t1=$SECONDS
  while kill -0 "$report" 2>/dev/null; do
    [ $((SECONDS - t1)) -lt "${WINDOWS_REPORT_DEADLINE_SECS:-30}" ] || fail "the guest powered off and sent no report"
    sleep 0.1
  done
  wait "$report" || fail "the report's collector exited with status $?"
  python3 "$HERE/image_tool.py" setuplog "$RUN/$stage.report" "$SETUP_LOG" || fail "no report from the guest"
  cleanup
  mv -f "$RUN/$stage.raw" "$DISK"
  say "$stage: $((SECONDS - t0)) s"
}

boot activate
python3 "$HERE/image_tool.py" licensed "$SETUP_LOG" activate || { cat "$SETUP_LOG" >&2; die "the evaluation was not activated"; }
boot check
python3 "$HERE/image_tool.py" licensed "$SETUP_LOG" check || { cat "$SETUP_LOG" >&2; die "the activation did not last to the next boot"; }
