#!/bin/bash
# store-prune.sh STORE SETUP_OUTPUT...: remove the guest root disks (rootfs/layer2-*.raw) and
# NVIDIA driver images (nvidia/nvidia-*.ext4) of earlier builds from the store before it is
# packed.
#
# A build from a base image starts on that image's store, and setup adds a file under a new
# content key whenever an input changes and leaves the old one. Every host restored them all at
# each boot: on the 2027-01-01 image, 6 root disks (11 GB) and 13 driver images (13 GB), of
# which a host uses one and two.
#
# What stays is what this build's own setup runs said they made or found: each SETUP_OUTPUT is
# the output of one `fcvm setup --kernel-profile P` of a profile with an NVIDIA driver, which
# prints both paths. Never the newest file: a reverted input reuses an old one. An output that
# does not name both files, or names one that is not there, fails the build with nothing removed.
set -euo pipefail
STORE=$1; shift
[ $# -gt 0 ] || { echo "store-prune: no setup output given"; exit 1; }
declare -A keep
for out in "$@"; do
  for what in "Rootfs ready: $STORE/rootfs/layer2-" "NVIDIA driver image ready: $STORE/nvidia/nvidia-"; do
    path=$(grep -F "$what" "$out" | tail -n 1 | sed 's/^.* ready: //') || true
    [ -n "$path" ] && [ -s "$path" ] ||
      { echo "store-prune: $out names no file of the store after '${what%%:*}:'"; exit 1; }
    keep[$path]=1
  done
done
for f in "$STORE"/rootfs/layer2-*.raw "$STORE"/nvidia/nvidia-*.ext4; do
  [ -f "$f" ] || continue
  if [ -z "${keep[$f]:-}" ]; then
    echo "removing $f, which no setup of this build uses"
    rm -f "$f"
  fi
done
