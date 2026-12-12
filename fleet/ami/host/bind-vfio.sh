#!/bin/bash
# Bind every NVIDIA PCI function to vfio-pci and check each one is passable: on vfio-pci,
# with its /dev/vfio group node, in a group holding nothing a host driver owns (VFIO opens a
# group only when every member is unbound or on vfio-pci, pci-stub or pcieport). Writes one
# line per GPU to /run/fcvm-fleet/gpus. Exits non-zero when any GPU is not passable, so the
# unit fails and the agent (which requires it) does not start on a half-bound host.
#
# Run at a fleet host's boot (fcvm-fleet-vfio.service) and by `make gpu-host`, which every
# GPU test target depends on, so it changes host state only where the state differs from
# what it wants, prints one line for each change, and a second run changes nothing. It
# never unbinds a function some process has open through its driver (an nvidia GPU that
# nvidia-persistenced or a CUDA program holds): it names the holder and leaves the GPU.
#
# FCVM_GPU_HOST_ROOT prefixes every /sys, /proc, /dev, /run and /var path, for the tests
# (tests/test_gpu_host_target.rs). Unset on a host.
set -uo pipefail
shopt -s nullglob
R=${FCVM_GPU_HOST_ROOT:-}
changed=0
say() { echo "fcvm-fleet-vfio: $*"; changed=1; }

# Processes holding one of a PCI function's device nodes open, as "pid (comm)". The nodes
# are the DRM and sound nodes the function's sysfs directory lists and, on the nvidia
# driver, /dev/nvidia<minor>, which nvidia creates without a sysfs entry.
holders() {
  local d=$1 dev=${1##*/} nodes=() match=() fds=() n minor fd t pid found=()
  for n in "$d"/drm/*; do [ -e "$n/dev" ] && nodes+=("/dev/dri/${n##*/}"); done
  for n in "$d"/sound/card*/*; do [ -e "$n/dev" ] && nodes+=("/dev/snd/${n##*/}"); done
  minor=$(awk -F: '/^Device Minor/ {gsub(/[ \t]/, "", $2); print $2}' \
    "$R/proc/driver/nvidia/gpus/$dev/information" 2>/dev/null)
  [ -n "$minor" ] && nodes+=("/dev/nvidia$minor")
  [ "${#nodes[@]}" -gt 0 ] || return 0
  match=()
  for n in "${nodes[@]}"; do match+=(${match[0]+-o} -lname "$n"); done
  # One find over every process's descriptors, not a readlink per descriptor.
  fds=("$R"/proc/[0-9]*/fd)
  [ "${#fds[@]}" -gt 0 ] || return 0
  while read -r fd t; do
    pid=${fd#"$R"/proc/}; pid=${pid%%/*}
    found+=("$pid ($(cat "$R/proc/$pid/comm" 2>/dev/null)) has $t open")
  done < <(find "${fds[@]}" -maxdepth 1 \( "${match[@]}" \) -printf '%h %l\n' 2>/dev/null)
  [ "${#found[@]}" -gt 0 ] && printf "%s; " "${found[@]}"
  return 0
}

mkdir -p "$R/run/fcvm-fleet"
if [ ! -d "$R/sys/bus/pci/drivers/vfio-pci" ]; then
  modprobe vfio-pci && say "loaded vfio-pci"
fi
out=$R/run/fcvm-fleet/gpus; report=; bad=0; n=0; rebound=0
for d in "$R"/sys/bus/pci/devices/*; do
  [ "$(cat "$d/vendor")" = 0x10de ] || continue
  dev=${d##*/}; n=$((n + 1))
  cur=$(readlink "$d/driver" 2>/dev/null); cur=${cur##*/}
  [ "$cur" = vfio-pci ] && [ "$(cat "$d/driver_override")" = vfio-pci ] && continue
  if [ -n "$cur" ] && [ "$cur" != vfio-pci ]; then
    held=$(holders "$d")
    if [ -n "$held" ]; then
      echo "fcvm-fleet-vfio: refusing to unbind $dev from $cur: ${held%; }. Stop it, then run this again."
      bad=1; continue
    fi
  fi
  if [ "$(cat "$d/driver_override")" != vfio-pci ]; then
    echo vfio-pci > "$d/driver_override"
    say "$dev: driver_override set to vfio-pci"
  fi
  if [ "$cur" != vfio-pci ]; then
    if [ -n "$cur" ]; then
      echo "$dev" > "$d/driver/unbind"
      say "$dev: unbound from $cur"
    fi
    echo "$dev" > "$R/sys/bus/pci/drivers_probe"
    say "$dev: probed for vfio-pci"; rebound=1
  fi
done
[ "$rebound" = 0 ] || udevadm settle
for d in "$R"/sys/bus/pci/devices/*; do
  [ "$(cat "$d/vendor")" = 0x10de ] || continue
  dev=${d##*/}; drv=$(readlink "$d/driver" 2>/dev/null); grp=$(readlink "$d/iommu_group" 2>/dev/null)
  report+="$dev driver=${drv##*/} iommu_group=${grp##*/}"$'\n'
  # fcvm reads the same link (src/gpu/mod.rs), on Intel and AMD IOMMUs alike.
  [ -n "$grp" ] || echo "fcvm-fleet-vfio: $dev has no IOMMU group; the host IOMMU is off (x86: boot with intel_iommu=on or amd_iommu=on)"
  if [ "${drv##*/}" != vfio-pci ] || [ -z "$grp" ] || [ ! -c "$R/dev/vfio/${grp##*/}" ]; then bad=1; continue; fi
  for m in "$R/sys/kernel/iommu_groups/${grp##*/}/devices"/*; do
    md=$(readlink "$m/driver" 2>/dev/null); md=${md##*/}
    case "$md" in ""|vfio-pci|pci-stub|pcieport) ;; *) report+="$dev: group ${grp##*/} also holds ${m##*/} on $md"$'\n'; bad=1 ;; esac
  done
done
# Rewritten only when it differs, so a run that changes nothing writes nothing.
if ! [ -f "$out" ] || [ "$(cat "$out")" != "${report%$'\n'}" ]; then
  printf '%s' "$report" > "$out.tmp" && mv "$out.tmp" "$out"
fi
printf '%s' "$report"
# Each GPU's lock file, readable by every user. A VM's shared lease on it keeps
# `fcvm gpu scrub` off a GPU the VM holds, and a rootless run cannot create it here.
# Opened for append, never replaced: a launch may already hold its lease on the file's
# inode, and a new inode under the same name would let a scrub lock it.
make_lock_file() { : >> "$1" && chmod 0644 "$1"; }
if [ ! -d "$R/var/lib/fcvm/gpu" ]; then
  install -d -m 0755 "$R/var/lib/fcvm/gpu" && say "created /var/lib/fcvm/gpu" || bad=1
fi
for d in "$R"/sys/bus/pci/devices/*; do
  [ "$(cat "$d/vendor")" = 0x10de ] || continue
  for f in "/var/lib/fcvm/gpu/${d##*/}.lock" "/var/lib/fcvm/gpu/${d##*/}.handoff"; do
    [ -f "$R$f" ] && [ "$(stat -c %a "$R$f")" = 644 ] && continue
    make_lock_file "$R$f" && say "created $f (mode 0644)" || bad=1
  done
done
# GPU guest memory is 2 MiB hugepages (fcvm's hugepage spares, src/storage/hugepage_spares.rs).
# Surplus pages come from the host's allocator when a spare or a GPU VM needs one and go back
# when it is freed, so nothing is held for them at boot; this is only the ceiling, three
# quarters of memory. fcvm keeps its spares above its own floor of available memory.
mt=$(awk '/^MemTotal:/ {print $2}' "$R/proc/meminfo")
want=$(( mt * 3 / 4 / 2048 )); have=$(cat "$R/proc/sys/vm/nr_overcommit_hugepages")
if [ "$have" != "$want" ]; then
  echo "$want" > "$R/proc/sys/vm/nr_overcommit_hugepages" \
    && say "vm.nr_overcommit_hugepages $have -> $want" || bad=1
fi
[ "$n" -gt 0 ] || { echo "no NVIDIA function found"; bad=1; }
[ "$changed" = 1 ] || echo "fcvm-fleet-vfio: nothing to change"
echo "fcvm-fleet-vfio: $n NVIDIA functions, passable=$([ $bad = 0 ] && echo yes || echo no)"
exit $bad
