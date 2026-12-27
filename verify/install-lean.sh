#!/usr/bin/env bash
# Installs the Lean toolchain the models are checked with: ELAN_TOOLCHAIN if it is set, else the pin
# in lean-toolchain. `make verify` and .github/workflows/verify.yml run it before anything calls lake.
#
# The pin is slean (https://github.com/vjeux/slean, a Lean 4 toolchain written in Rust). elan would
# download a third party's release and run it unchecked, so this downloads it, compares its SHA-256
# with slean.sha256sums, and unpacks it where elan looks. A copy that elan fetched by itself has no
# record of a check and is replaced. elan's default toolchain is not touched. The official Lean is
# elan's own to install.
#
# To take another slean, change lean-toolchain and slean.sha256sums (from the release's SHA256SUMS)
# together. A release with no line there is refused.
#
# Linux only: the lock that keeps two runs sharing ELAN_HOME from replacing each other's toolchain is
# `flock`.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
pin="${ELAN_TOOLCHAIN:-$(tr -d '[:space:]' < "$here/lean-toolchain")}"
elan="${ELAN_HOME:-$HOME/.elan}"

case "$pin" in
  leanprover/lean4:v*)
    [ -x "$elan/toolchains/leanprover--lean4---${pin#leanprover/lean4:}/bin/lean" ] && exit 0
    exec "$(command -v elan || echo "$elan/bin/elan")" toolchain install "$pin"
    ;;
  vjeux/slean:v*-slean.*) tag="${pin#vjeux/slean:}" ;;
  *) echo "install-lean.sh: do not know how to install $pin" >&2; exit 1 ;;
esac
case "$(uname -sm)" in
  "Linux x86_64") platform=linux ;;
  "Linux aarch64") platform=linux_aarch64 ;;
  *) echo "install-lean.sh: no slean is pinned for $(uname -sm)" >&2; exit 1 ;;
esac

to="$elan/toolchains/vjeux--slean---$tag" # elan's own name for it
archive="slean-${tag#v}-$platform.tar.zst"
want="$(awk -v a="$archive" '$2 == a { print $1 }' "$here/slean.sha256sums")"
[ -n "$want" ] || { echo "install-lean.sh: slean.sha256sums has no line for $archive" >&2; exit 1; }
mkdir -p "$elan/toolchains"
# Held from before the marker is read until the toolchain is in place: a run that waited here finds
# the marker and leaves the toolchain that another run is now using.
exec 9> "$elan/vjeux--slean---$tag.lock"
flock 9
[ "$(cat "$to/checked.sha256" 2> /dev/null)" = "$want" ] && exit 0

tmp="$(mktemp -d "$elan/slean.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
curl -sSfL --retry 5 --retry-all-errors --retry-max-time 90 -o "$tmp/$archive" \
  "https://github.com/vjeux/slean/releases/download/$tag/$archive"
got="$(sha256sum "$tmp/$archive")"
if [ "${got%% *}" != "$want" ]; then
  echo "install-lean.sh: $archive is ${got%% *}, not the $want of slean.sha256sums: not installed" >&2
  exit 1
fi
mkdir "$tmp/toolchain"
tar --zstd -xf "$tmp/$archive" -C "$tmp/toolchain" --strip-components=1
# slean expands Lean's library (0.9 GB) on its first start: here, once.
"$tmp/toolchain/bin/lean" --stdin < /dev/null
echo "$want" > "$tmp/toolchain/checked.sha256"
rm -rf "$to"
mv "$tmp/toolchain" "$to"
echo "$pin is installed, its archive's SHA-256 as pinned"
