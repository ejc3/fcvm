#!/bin/bash
# Put the fcvm store (/mnt/fcvm-btrfs) on this instance's local NVMe at boot. The NVMe is
# wiped by every stop and start, so the store is rebuilt each boot from the copy the AMI
# carries (/var/lib/fcvm-fleet/store/: kernels, rootfs, initrd, Firecracker, the NVIDIA
# driver image, the renderer image's export and the warmed snapshot cache, packed by
# store-pack.py into parts that are extracted at once). Never formats the disk that holds /.
#
# Once the store is restored it writes READY (the agent's --store-ready-file): a JSON object
# of the boot's times in Unix milliseconds, which the agent reports in its hello
# (fleet/PROTOCOL.md, "Agent to coordinator") and the coordinator logs for each wake.
set -euo pipefail
M=/mnt/fcvm-btrfs
ARCHIVE=/var/lib/fcvm-fleet/store
READY=${STORE_READY_FILE:-/var/lib/fcvm-fleet/store-ready}
t0=$(date +%s%N)
# PARTIAL is there from before the mount until the whole store is restored. A restore that failed
# or was killed leaves the store mounted with only some of its files, and starting the agent
# starts this unit again (Requires=): a mount that still has PARTIAL is restored again from
# nothing, never taken for a store. /run, like the NVMe, starts empty at each boot. The lock makes
# a second caller wait for a restore in progress instead of finding its mount.
PARTIAL=${STORE_PARTIAL_FILE:-/run/fcvm-fleet/store-partial}
mkdir -p "$(dirname "$PARTIAL")"
exec 9> "$PARTIAL.lock"
flock 9
if mountpoint -q "$M"; then
  if [ ! -e "$PARTIAL" ]; then echo "$M already mounted"; exit 0; fi
  echo "$M holds a restore that did not finish; restoring it again"
  umount "$M"
fi
: > "$PARTIAL"
rm -f "$READY"
root_disk=$(lsblk -no PKNAME "$(findmnt -no SOURCE /)")
mapfile -t devs < <(lsblk -dno NAME,MODEL | awk '/Instance Storage/ {print "/dev/"$1}')
[ "${#devs[@]}" -gt 0 ] || { echo "no instance-store NVMe on this instance"; exit 1; }
for d in "${devs[@]}"; do [ "$d" != "/dev/$root_disk" ] || { echo "REFUSING: $d backs /"; exit 1; }; done
# -K: no discard of the whole devices first. A g4dn.metal's two 900 GB disks took 2.9 to 3.0 s with
# it and 0.05 to 0.09 s without (2027-01-01, three runs each), and the mount discards what is freed.
if [ "${#devs[@]}" -gt 1 ]; then mkfs.btrfs -q -K -f -d raid0 -m raid0 "${devs[@]}"; else mkfs.btrfs -q -K -f "${devs[0]}"; fi
mkdir -p "$M"
mount -o noatime "${devs[0]}" "$M"
t1=$(date +%s%N)
# The parts are fetched from S3 when the AMI names a location (/etc/fcvm-fleet/store.env:
# STORE_S3_BUCKET, STORE_S3_PREFIX, STORE_S3_REGION; part <name> is the object
# <prefix><name>.tar.zst): a volume restored from the AMI's snapshot reads its blocks lazily
# from S3, which measured 4.6 MB/s (1.9 GB in 419 s), while the instance role reads the
# objects at network speed. The AMI's own copy is the fallback.
#
# Each part is extracted into a tmpfs staging directory of its own and then copied into
# the btrfs with `cp -a` (which keeps hard links and holes). GNU tar writing the store's
# sparse images straight into the btrfs ran at about 270 MB/s: on a g4dn.metal (2026-10-25,
# the bdaa0003 store, 12.7 GB of tar stream) the one stream took 51.8 s at boot, while the
# same stream into tmpfs took 21.6 s and one copy into the btrfs 7.8 s. One zstd stream
# decompresses on one core, so the store is packed in parts (16 by default), each fetched,
# decompressed, extracted and copied while the others are: on the same box and store the
# restore from S3 took 10.2 to 11.8 s, against 30.4 to 30.9 s for one stream through tmpfs.
# A file of more than 256 MiB of data is packed as pieces spread over the parts
# (store-pack.py, `.fcvm-segments`), each written into the file at its offset as its part
# is extracted: one 6.4 GiB phone snapshot image had been a whole part, and its decompress,
# extract and copy, on one core each, bounded the restore. With the 2026-11-05 store
# (12.7 GB of parts, 93 GB apparent) restored from local copies on an m5dn.24xlarge, three
# runs each: 37.1 to 37.6 s whole, 25.1 to 27.5 s in pieces, the trees identical.
# The staging needs the uncompressed parts in flight in memory; with less than STAGE_MIN_KB
# free in /dev/shm the parts are extracted into the btrfs directly.
STAGE_MIN_KB=$((48 * 1024 * 1024))
stage=""
if [ "$(df --output=avail -k /dev/shm 2>/dev/null | tail -1)" -ge "$STAGE_MIN_KB" ] 2>/dev/null; then
  stage=$(mktemp -d /dev/shm/fcvm-fleet-store.XXXXXX)
  trap 'rm -rf "$stage"' EXIT
fi
# --- restore functions (fleet/ami/check.sh runs these on a fixture) ---
# untar DIR: a tar stream on stdin into DIR. --ignore-zeros reads on past the end of the
# part's tar archive into the archive of pieces store-pack.py appends to it.
# PART names the part whose pieces land in DIR/.fcvm-seg-PART, apart from other parts'.
untar() { tar -x --ignore-zeros --sparse --same-owner --numeric-owner ${2:+--transform="s|^\./\.fcvm-seg/|./.fcvm-seg-$2/|"} -C "$1"; }
# SEGS: the list of split files and their pieces (store-pack.py), out of `dirs`.
SEGS=""
# pieces DIR PART: write each piece DIR/.fcvm-seg-PART/<n> into its file at its offset
# (holes stay holes), then remove them.
pieces() {
  local n off len rel f d="$1/.fcvm-seg-$2"
  [ -d "$d" ] || return 0
  while IFS=$'\t' read -r n _ off len rel; do
    f="$d/$n"
    [ -f "$f" ] && [ "$(stat -c %s "$f")" = "$len" ] || return 1
    dd if="$f" of="$M/$rel" bs=1M seek="$off" oflag=seek_bytes conv=notrunc,sparse status=none || return 1
    rm -f "$f"
  done < <(awk -F '\t' -v p="$2" '$1 == "seg" && $3 == p {print $2 "\t" $3 "\t" $4 "\t" $5 "\t" $6}' "$SEGS")
  # Empty now unless the part carried a piece the list does not name for it.
  rmdir "$d"
}
# part FETCH PART: one part into the store: through a staging directory of its own, which
# is copied into the store and removed once the part is extracted, or straight in without
# staging. The part's hard links stay links: all names of an inode are in one part.
part() {
  if [ -n "$stage" ]; then
    mkdir "$stage/$2" && "$1" "$2" | zstd -q -d | untar "$stage/$2" "$2" && pieces "$stage/$2" "$2" &&
      cp -a --sparse=always "$stage/$2/." "$M/" && rm -rf "${stage:?}/$2"
  else
    "$1" "$2" | zstd -q -d | untar "$M" "$2" && pieces "$M" "$2"
  fi
}
# split_files create: each split file at its size before its pieces land (a hole until they
# do). split_files meta: its mode, owner and mtime (to the nanosecond, whatever its digits
# or sign) once they have, all in one process.
split_files() {
  local kind size rel
  if [ "$1" = meta ]; then
    python3 - "$M" "$SEGS" <<'PY'
import os, sys
root, segs = sys.argv[1], sys.argv[2]
for line in open(segs):
    f = line.rstrip("\n").split("\t", 6)
    if f[0] != "file":
        continue
    path = os.path.join(root, f[6])
    os.chown(path, int(f[3]), int(f[4]))
    os.chmod(path, int(f[2], 8))
    os.utime(path, ns=(os.stat(path).st_atime_ns, int(f[5])))
PY
    return
  fi
  while IFS=$'\t' read -r kind size _ _ _ _ rel; do
    [ "$kind" = file ] || continue
    : > "$M/$rel" && truncate -s "$size" "$M/$rel" || return 1
  done < "$SEGS"
}
# restore FETCH PART...: every PART at once, each one's .tar.zst written to stdout by
# `FETCH PART`. Fails if any part fails. The part `dirs` holds every directory and is
# extracted twice: before the parts, so that every directory exists and no part creates
# one, and after them, to set each directory's mode, owner and times once nothing is
# written in it any more. Extracted only after, a directory that a part had created and
# that holds a directory only `dirs` creates kept the time of that creation (tar sets an
# existing directory's times at once, then makes the new one in it).
restore() {
  local fetch=$1 p rc=0 pids=()
  shift
  "$fetch" dirs | zstd -q -d | untar "$M" || return 1
  SEGS=$(mktemp)
  if [ -e "$M/.fcvm-segments" ]; then mv "$M/.fcvm-segments" "$SEGS" || return 1; fi
  split_files create || return 1
  for p in "$@"; do
    part "$fetch" "$p" &
    pids+=($!)
  done
  for p in "${pids[@]}"; do wait "$p" || rc=1; done
  [ "$rc" = 0 ] || return 1
  split_files meta || return 1
  # Without the list this time: removing it would move the store root's time again.
  "$fetch" dirs | zstd -q -d | tar -x --ignore-zeros --sparse --same-owner --numeric-owner \
    --exclude=./.fcvm-segments -C "$M" || return 1
  rm -f "$SEGS"
}
# empty: what a failed restore left, before the fallback.
empty() {
  find "$M" -mindepth 1 -delete
  if [ -n "$stage" ]; then find "$stage" -mindepth 1 -delete; fi
}
# --- end of restore functions ---
from_s3() { /usr/local/lib/fcvm-fleet/s3-cat.py "$STORE_S3_REGION" "$STORE_S3_BUCKET" "$STORE_S3_PREFIX$1.tar.zst"; }
from_ami() { cat "$ARCHIVE/$1.tar.zst"; }
# The unit starts once networkd has, not once the host is online: networkd calls the uplink
# configured only when its IPv6 link-local address has passed duplicate address detection, 1 to 2 s
# after the IPv4 lease that the fetch needs. s3_resolves waits for what it does need: an answer for
# the endpoint's name, which takes the address, the route and the resolver. After 120 s (the bound
# of systemd-networkd-wait-online) the fetch is tried anyway, and the AMI's copy is its fallback.
# A query lost while the link comes up is asked again after 1 s, not the resolver's 5.
s3_resolves() {
  local end=$((SECONDS + ${STORE_NETWORK_SECS:-120}))
  until RES_OPTIONS="timeout:1 attempts:1" timeout 5 getent ahostsv4 "s3.$STORE_S3_REGION.amazonaws.com" > /dev/null; do
    [ "$SECONDS" -lt "$end" ] || { echo "s3.$STORE_S3_REGION.amazonaws.com does not resolve"; return 0; }
    sleep 0.05
  done
}
# No parts (the AMI build's first boot, before bake): the store is mounted empty.
parts=()
if [ -s "$ARCHIVE/parts" ]; then mapfile -t parts < "$ARCHIVE/parts"; fi
src=none
if [ "${#parts[@]}" -gt 0 ] && [ -r /etc/fcvm-fleet/store.env ]; then
  . /etc/fcvm-fleet/store.env
  s3_resolves
  if restore from_s3 "${parts[@]}"; then
    src=s3
  else
    echo "fetching the store from s3://$STORE_S3_BUCKET/$STORE_S3_PREFIX failed; restoring from the AMI's copy"
    empty
  fi
fi
if [ "${#parts[@]}" -gt 0 ] && [ "$src" = none ]; then
  restore from_ami "${parts[@]}"
  src=ami
fi
if [ -n "$stage" ]; then rm -rf "$stage"; src="$src via tmpfs"; fi
chown ubuntu:ubuntu "$M"
t2=$(date +%s%N)
echo "fcvm-fleet-store: mkfs+mount $(( (t1 - t0) / 1000000 )) ms, restore of ${#parts[@]} parts from $src $(( (t2 - t1) / 1000000 )) ms, $(du -sh --apparent-size "$M" | cut -f1) apparent"
rm -f "$PARTIAL"
mkdir -p "$(dirname "$READY")"
printf '{"store_started_at": %d, "store_mounted_at": %d, "store_source": "%s"}\n' \
  $((t0 / 1000000)) $((t1 / 1000000)) "$src" > "$READY.tmp"
mv -f "$READY.tmp" "$READY"
