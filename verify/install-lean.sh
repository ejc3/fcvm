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
  "Darwin arm64") platform=darwin_aarch64 ;;
  *) echo "install-lean.sh: no slean is pinned for $(uname -sm)" >&2; exit 1 ;;
esac

to="$elan/toolchains/vjeux--slean---$tag" # elan's own name for it
archive="slean-${tag#v}-$platform.tar.zst"
want="$(awk -v a="$archive" '$2 == a { print $1 }' "$here/slean.sha256sums")"
[ -n "$want" ] || { echo "install-lean.sh: slean.sha256sums has no line for $archive" >&2; exit 1; }
[ "$(cat "$to/checked.sha256" 2> /dev/null)" = "$want" ] && exit 0

mkdir -p "$elan/toolchains"
tmp="$(mktemp -d "$elan/slean.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
curl -sSfL --retry 5 --retry-all-errors --retry-max-time 90 -o "$tmp/$archive" \
  "https://github.com/vjeux/slean/releases/download/$tag/$archive"
if command -v sha256sum > /dev/null; then got="$(sha256sum "$tmp/$archive")"; else got="$(shasum -a 256 "$tmp/$archive")"; fi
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
