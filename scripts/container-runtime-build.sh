#!/bin/bash
# Build the guest's container runtime (podman, crun, conmon and netavark from upstream, see
# scripts/container-runtime/pins.env) for this machine's architecture, and pack it.
#
#   scripts/container-runtime-build.sh --name   prints the archive's name and exits
#   scripts/container-runtime-build.sh OUT_DIR  builds OUT_DIR/<name>, writes OUT_DIR/manifest.json
#                                               (fcvm setup's [vmm_artifacts] entry for it) and
#                                               prints "<name> <sha256>"
#
# The name is container-runtime-<key>-<arch>.tar.xz, where <key> is the first 12 hex digits
# of the SHA-256 over every file in scripts/container-runtime/ (its name, a NUL, its bytes,
# a NUL, in name order). Those files are the whole build's input: the source and toolchain
# pins, the builder image, the conmon patch and the build steps. The build runs in the pinned
# ubuntu:noble image under $CONTAINER_ENGINE (default podman); it needs network, no KVM.
set -euo pipefail
cd "$(dirname "$0")/.."
in=scripts/container-runtime

key=$(cd "$in" && LC_ALL=C ls | while read -r f; do printf '%s\0' "$f"; cat "$f"; printf '\0'; done |
    sha256sum | cut -c1-12)
name="container-runtime-${key}-$(uname -m).tar.xz"
if [ "${1:-}" = --name ]; then
    echo "$name"
    exit 0
fi
out=${1:?usage: $0 --name | OUT_DIR}
mkdir -p "$out"
out=$(cd "$out" && pwd)

. "$in/pins.env"
work=$(mktemp -d)
# The pack is staged beside OUT_DIR's files, so moving it in is a rename on one filesystem.
stage=$(mktemp -d "$out/.pack.XXXXXX")
trap 'rm -rf "$work" "$stage"' EXIT
mkdir "$work/out"
# No pids limit: podman's default of 2048 stopped Go's compile of podman with "fork/exec ...
# resource temporarily unavailable" on a 96-core host.
"${CONTAINER_ENGINE:-podman}" run --rm --network=host --pids-limit=-1 \
    -v "$PWD/$in:/in:ro" -v "$work/out:/out" \
    "$BUILDER_IMAGE" /in/build-in-container.sh

# Names sorted, one time, owner and mode bits for every member: the bytes depend only on the
# tree (and the tar and xz versions), as scripts/publish-passt-archive.sh packs passt.
# The archive and manifest are written in $stage and renamed into OUT_DIR only once both are
# whole, so a failed pack leaves OUT_DIR as an earlier build left it. The old manifest goes
# first: an interrupted move leaves no manifest rather than one naming the wrong archive.
LC_ALL=C tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner \
    --mode=u+rwX,go=rX --format=gnu -C "$work/out/root" -cf - . | xz -T1 -6 -c > "$stage/$name"
sha=$(sha256sum "$stage/$name" | cut -d' ' -f1)
# libc is Ubuntu 24.04's, the builder image's. Every value is a name or hex digits, so it
# needs no JSON escaping.
printf '[{"name":"%s","commit":"%s","arch":"%s","libc":"libc-2.39","sha256":"%s"}]\n' \
    "$name" "$PODMAN_COMMIT" "$(uname -m)" "$sha" > "$stage/manifest.json"
rm -f "$out/manifest.json"
mv "$stage/$name" "$out/$name"
mv "$stage/manifest.json" "$out/manifest.json"
echo "$name $sha"
