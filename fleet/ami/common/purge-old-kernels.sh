#!/bin/bash
# Remove every kernel but the running one before a factory build regenerates an initramfs.
#
#   purge-old-kernels.sh [--packages] ROOT KEEP
#
# A factory build starts from the released image of its kind (ejc3/aws dispatch.py,
# base_image), so the kernels of earlier builds stay in it: Ubuntu's kernels that a newer
# one replaced, and fcvm's host kernels of earlier sources. They filled the image's /boot
# until update-initramfs failed with "No space left on device" (ejc3/aws#1315).
#
# KEEP is the version of the kernel the builder runs (uname -r), the one the image boots
# until prep installs another; it is never removed. With --packages, Ubuntu's kernel
# packages apt no longer needs (apt-get autoremove's list, versioned linux-* only) and every fcvm
# kernel package other than KEEP's are purged. Then the files of fcvm kernels (*-fcvm-*)
# other than KEEP that no package removed are deleted from ROOT/boot and ROOT/lib/modules.
# Nothing to remove is not an error. Free space is printed before and after.
set -euo pipefail
packages=
if [ "${1:-}" = --packages ]; then packages=1; shift; fi
[ $# = 2 ] || { echo "usage: $0 [--packages] ROOT KEEP" >&2; exit 2; }
root=${1%/}
keep=$2
[ -n "$keep" ] || { echo "$0: no kernel to keep" >&2; exit 2; }
[ -d "$root/boot" ] || { echo "$0: $root/boot is not a directory" >&2; exit 2; }

show_space() { df -h "${root:-/}" "$root/boot"; }

echo "kernels: keeping $keep; space before:"
show_space

if [ -n "$packages" ]; then
  export DEBIAN_FRONTEND=noninteractive
  APT="apt-get -o DPkg::Lock::Timeout=600"
  purge=()
  # Ubuntu's kernels apt itself no longer needs. apt never lists the running kernel.
  autoremove=$($APT -s autoremove --purge)
  while read -r verb name _; do
    case "$verb" in Purg|Remv) ;; *) continue ;; esac
    # A kernel's own packages carry its version; linux-firmware and the like do not.
    [[ "$name" =~ ^linux-.*[0-9]+\.[0-9]+\.[0-9]+-[0-9]+ ]] || continue
    case "$name" in *"$keep"*) continue ;; esac
    purge+=("$name")
  done <<< "$autoremove"
  # fcvm's kernels are installed with dpkg -i, so apt counts them as wanted: name them.
  fcvm=$(dpkg-query -W -f '${db:Status-Abbrev}|${Package}\n' 'linux-*-fcvm-*' 2>/dev/null || true)
  while IFS='|' read -r status name; do
    [ -n "$name" ] || continue
    case "$status" in u*) continue ;; esac
    case "$name" in *-"$keep") continue ;; esac
    purge+=("$name")
  done <<< "$fcvm"
  if [ "${#purge[@]}" -gt 0 ]; then
    echo "kernels: purging ${purge[*]}"
    $APT purge -y "${purge[@]}"
  else
    echo "kernels: no kernel package to purge"
  fi
fi

shopt -s nullglob
for path in "$root"/boot/vmlinuz-*-fcvm-* "$root"/boot/initrd.img-*-fcvm-* \
            "$root"/boot/System.map-*-fcvm-* "$root"/boot/config-*-fcvm-*; do
  version=${path##*/}
  version=${version#*-}
  version=${version%.bak}
  [ "$version" = "$keep" ] && continue
  echo "kernels: removing $path"
  rm -f -- "$path"
done
for path in "$root"/lib/modules/*-fcvm-*; do
  [ "${path##*/}" = "$keep" ] && continue
  echo "kernels: removing $path"
  rm -rf -- "$path"
done

echo "kernels: space after:"
show_space
