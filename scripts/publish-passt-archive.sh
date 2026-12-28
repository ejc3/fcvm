#!/bin/bash
# Make fcvm's pasta source archive and upload it as a release asset of ejc3/fcvm.
#
# The archive is passt.top's snapshot of the [pasta] commit in rootfs-config.toml, with the
# patches fcvm carries applied in the order PATCHES lists them, packed so that the same
# inputs always give the same bytes. `fcvm setup` (src/setup/pasta.rs) and
# scripts/build-passt.sh build that archive as it is. The patch files are input to this
# script only, so the fcvm binary carries none of passt's code (passt is GPL-2.0-or-later).
#
# After the pin moves, first set [pasta] commit, verify the new commit's snapshot archive
# (https://passt.top/passt/snapshot/passt-<commit>.tar.xz) yourself, and set its sha256 as
# UPSTREAM_SHA256 here and in tests/test_pasta_pin.rs. Then, as after a patch change:
#   scripts/publish-passt-archive.sh --print   makes the archive and prints its name and sha256
# then set [pasta] archive_sha256 and archives (and the same in scripts/build-passt.sh), and
#   scripts/publish-passt-archive.sh           makes it again and uploads it
# The upload refuses an archive whose sha256 is not the one rootfs-config.toml pins.
set -euo pipefail
cd "$(dirname "$0")/.."

# The upstream snapshot archive of the pinned commit, and where to get it. The first copy is
# an asset of the same release (passt.top refused TLS handshakes for hours on 2026-09-24, #1008).
UPSTREAM_SHA256="9343080edb28514ab6a89d602ab7e1240c1956ac71f2bcadc82a6cd2f5ae5656"
PATCHES=(
    scripts/passt-no-neigh-notify.patch
    scripts/passt-control-1-forget-guest.patch
    scripts/passt-control-2-async-conf-socket.patch
    scripts/passt-control-3-reset-request.patch
    scripts/passt-control-4-reset-test.patch
    scripts/passt-skip-empty-fwd-sync.patch
    scripts/passt-guest-mac.patch
    scripts/passt-flow-table-walks.patch
    scripts/passt-pool-init.patch
    scripts/passt-window-1-underflow.patch
    scripts/passt-window-2-local.patch
)

# pack_tree <parent> <name> <out>
#
# Pack <parent>/<name> into the xz archive <out>. Names are sorted and every member gets the
# same time, owner and mode bits, so the bytes depend only on the tree's paths and contents
# (and the tar and xz versions).
pack_tree() {
    local parent="$1" name="$2" out="$3"
    LC_ALL=C tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
        --mode=u+rwX,go=rX --format=gnu -C "$parent" -cf - "$name" | xz -T1 -6 -c > "$out"
}

commit=$(awk -F'"' '/^\[pasta\]/{p=1} p && /^commit = /{print $2; exit}' rootfs-config.toml)
pinned=$(awk -F'"' '/^\[pasta\]/{p=1} p && /^archive_sha256 = /{print $2; exit}' rootfs-config.toml)
[[ "$commit" =~ ^[0-9a-f]{40}$ && "$pinned" =~ ^[0-9a-f]{64}$ ]] ||
    { echo "cannot read the [pasta] commit and archive_sha256 from rootfs-config.toml" >&2; exit 1; }
tag="passt-${commit:0:12}"
patchset=$(cat "${PATCHES[@]}" | sha256sum | cut -c1-12)
name="passt-${commit}-fcvm-${patchset}"
file="$name.tar.xz"

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
upstream="passt-${commit}.tar.xz"
for url in "https://github.com/ejc3/fcvm/releases/download/$tag/$upstream" \
    "https://passt.top/passt/snapshot/$upstream"; do
    if curl -fsSL --retry 5 --retry-all-errors --retry-delay 2 -o "$dir/$upstream" "$url" &&
        echo "$UPSTREAM_SHA256  $dir/$upstream" | sha256sum -c --status -; then
        break
    fi
    rm -f "$dir/$upstream"
done
[ -f "$dir/$upstream" ] || { echo "no source served $upstream with sha256 $UPSTREAM_SHA256" >&2; exit 1; }
mkdir "$dir/$name"
tar -xJf "$dir/$upstream" -C "$dir/$name" --strip-components=1
for p in "${PATCHES[@]}"; do
    patch -p1 --fuzz=0 --no-backup-if-mismatch -d "$dir/$name" < "$p"
done
pack_tree "$dir" "$name" "$dir/$file"
sha=$(sha256sum "$dir/$file" | cut -d' ' -f1)
echo "$file $sha"
[ "${1:-}" != --print ] || exit 0

[ "$sha" = "$pinned" ] || {
    echo "rootfs-config.toml pins archive_sha256 $pinned, and this archive is $sha; pin it first" >&2
    exit 1
}
if gh release view "$tag" -R ejc3/fcvm --json assets --jq '.assets[].name' 2>/dev/null | grep -qx "$file"; then
    echo "==> $tag already holds $file"
    exit 0
fi
if gh release view "$tag" -R ejc3/fcvm >/dev/null 2>&1; then
    gh release upload "$tag" "$dir/$file" -R ejc3/fcvm
else
    gh release create "$tag" "$dir/$file" -R ejc3/fcvm --title "passt source ${commit:0:12}" \
        --notes "passt commit $commit with fcvm's carried patches applied. scripts/build-passt.sh and fcvm setup verify the sha256 rootfs-config.toml pins." --latest=false
fi
echo "==> uploaded $file to $tag"
