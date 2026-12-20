#!/bin/bash
# cargo-carry.sh save|restore STATE TARGET KEY: carry a cargo target across the reboot between a
# recipe's prep and build phases. cargo-carry.sh key, run as the build user in the checkout, prints
# KEY.
#
#   STATE   root's directory on the root volume for the carried target (it survives a reboot)
#   TARGET  the cargo target directory, resolved (readlink -f of the checkout's target link)
#   KEY     the compile's inputs in one line: the checkout's tree, the machine, the toolchain
#
# The target is on the instance-store NVMe, which fcvm-fleet-store.service formats at every boot
# (host/store.sh), so prep's `make build` was thrown away by the reboot and the build phase
# compiled the same commit again: 677 to 693 s on the GPU host, 450 to 455 s on the renders host
# (the builders' archived step times, 2026-12-19).
#
# save writes the target's contents as a posix tar (nanosecond mtimes: cargo compares them) with
# its sha256 and the key, into STATE.tmp, then renames it to STATE, so a half-written carry is
# never read. restore extracts it into an empty TARGET when the key and the digest match, and
# removes STATE whatever happens. Cargo decides freshness by mtimes, not content, so the key is
# what makes a restored target safe to trust: any difference and nothing is restored. Neither
# mode fails its caller over the carry: every miss leaves TARGET as it found it, or empty, and
# the caller's `make build` compiles. The one exception is a target that a failed or interrupted
# restore left partial and that cannot be emptied: restore exits 1 then, since a build over it would
# trust the partial tree.
set -uo pipefail
if [ "${1:-}" = key ] && [ "$#" = 1 ]; then
  # rustc and cargo as the checkout's rust-toolchain.toml selects them.
  tree=$(git rev-parse 'HEAD^{tree}') && toolchain=$({ rustc -vV && cargo -V; } | sha256sum | cut -d' ' -f1) &&
    echo "tree=$tree machine=$(uname -m) toolchain=$toolchain"
  exit
fi
MODE=${1:-}; STATE=${2:-}; TARGET=${3:-}; KEY=${4:-}
case "$#:$MODE" in 4:save|4:restore) ;; *) echo "usage: cargo-carry.sh save|restore STATE TARGET KEY, or cargo-carry.sh key" >&2; exit 2 ;; esac
case "$STATE" in /*) ;; *) echo "cargo carry: STATE must be an absolute path" >&2; exit 2 ;; esac
say() { echo "cargo carry: $*"; }

# An empty or odd key or target (the key command failed, the link did not resolve) is a miss.
usable() { [[ "$KEY" =~ ^tree=[0-9a-f]{40,64}\ machine=[a-z0-9_]+\ toolchain=[0-9a-f]{64}$ ]] && [[ "$TARGET" == /* ]] &&
  [[ "$TARGET" != *$'\n'* ]]; }

if [ "$MODE" = save ]; then
  rm -rf -- "$STATE" "$STATE.tmp"
  usable || { say "no key or no target ('$KEY', '$TARGET'), nothing saved"; exit 0; }
  if [ ! -d "$TARGET" ] || [ -L "$TARGET" ]; then say "no target at $TARGET, nothing saved"; exit 0; fi
  # The root volume also holds a base image's packed store until the build phase drops it: the
  # carry is skipped unless the root keeps CARRY_ROOM_GIB free with the uncompressed target on it.
  size=$(du -s --apparent-size -B1 -- "$TARGET" | cut -f1)
  avail=$(df --output=avail -B1 -- "$(dirname -- "$STATE")" | tail -n 1 | tr -d ' ')
  if ! [[ "$size" =~ ^[0-9]+$ && "$avail" =~ ^[0-9]+$ ]] || [ $((avail - size)) -lt $(( ${CARRY_ROOM_GIB:-8} * 1024 * 1024 * 1024 )) ]; then
    say "the root has ${avail:-?} bytes free for a ${size:-?} byte target, nothing saved"; exit 0
  fi
  t0=$EPOCHSECONDS
  if install -d -m 0700 -- "$STATE.tmp" &&
     tar --format=posix --numeric-owner -C "$TARGET" -cf - . | zstd -q -T0 -1 -o "$STATE.tmp/target.tar.zst" &&
     sha=$(sha256sum "$STATE.tmp/target.tar.zst" | cut -d' ' -f1) &&
     printf 'key %s\ntarget %s\nsha256 %s\n' "$KEY" "$TARGET" "$sha" > "$STATE.tmp/key" &&
     mv -T -- "$STATE.tmp" "$STATE"; then
    say "saved $TARGET ($(stat -c %s "$STATE/target.tar.zst") bytes) in $((EPOCHSECONDS - t0)) s"
  else
    rm -rf -- "$STATE.tmp"
    say "saving $TARGET failed; the build phase will compile"
  fi
  exit 0
fi

# restore
done_with() { rm -rf -- "$STATE" "$STATE.tmp"; say "$*"; exit 0; }
# A restore marks TARGET before it extracts and unmarks it last, holding an exclusive lock on the mark
# that its extraction children inherit. A marked target is partial, whatever the carry says now, and
# an extraction a killed restore left running still holds the lock: the next restore waits for it,
# then empties the target (the mark goes last, so a cleanup that stops part way is still marked).
MARK="$TARGET/.cargo-carry-restoring"
empty_target() { find "$TARGET" -mindepth 1 ! -path "$MARK" -delete && rm -f -- "$MARK"; }
if [[ "$TARGET" == /* && "$TARGET" != *$'\n'* ]] && [ -d "$TARGET" ] && [ ! -L "$TARGET" ] && [ -e "$MARK" ] &&
   { exec 9<"$MARK"; } 2>/dev/null; then
  { flock -x 9 && empty_target; } || { say "cannot empty $TARGET after an interrupted restore"; exit 1; }
  exec 9<&-
fi
[ -f "$STATE/key" ] || done_with "nothing carried; compiling"
usable || done_with "no key or no target ('$KEY', '$TARGET'); compiling"
want=$(printf 'key %s\ntarget %s\n' "$KEY" "$TARGET")
have=$(head -n 2 "$STATE/key")
[ "$have" = "$want" ] || done_with "carried for other inputs; compiling"
if [ ! -d "$TARGET" ] || [ -L "$TARGET" ]; then done_with "no target directory at $TARGET; compiling"; fi
# A listing that fails is not an empty target.
listing=$(find "$TARGET" -mindepth 1 -maxdepth 1 -print -quit) || done_with "cannot list $TARGET; compiling"
[ -z "$listing" ] || done_with "$TARGET is not empty; left to cargo"
sha=$(sed -n 's/^sha256 \([0-9a-f]\{64\}\)$/\1/p' "$STATE/key")
if [ -z "$sha" ] || [ "$(sha256sum "$STATE/target.tar.zst" 2>/dev/null | cut -d' ' -f1)" != "$sha" ]; then
  done_with "the carried archive does not match its digest; compiling"
fi
t0=$EPOCHSECONDS
{ exec 9>"$MARK"; } 2>/dev/null && flock -x 9 || done_with "cannot mark $TARGET; compiling"
if zstd -q -d -c "$STATE/target.tar.zst" | tar -x --numeric-owner -C "$TARGET" && rm -f -- "$MARK"; then
  done_with "restored $TARGET in $((EPOCHSECONDS - t0)) s"
fi
# A partial tree must not stand for a build: empty it, and keep the directory itself, which the
# checkout's target link points at (cargo does not create a directory through a dangling link). A
# target that cannot be emptied fails the restore: the caller must not compile over it.
empty_target || { say "extracting into $TARGET failed and it cannot be emptied"; exit 1; }
done_with "extracting into $TARGET failed; emptied it, compiling"
