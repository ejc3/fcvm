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
# of the SHA-256 over every file in scripts/container-runtime/ and then this script (each its
# name, a NUL, its bytes, a NUL; the directory's files in name order). Those files are the
# whole build's input: the source and toolchain pins, the builder image, the conmon patch,
# the build steps and the packing. The build runs in the pinned
# ubuntu:noble image under $CONTAINER_ENGINE (default podman); it needs network, no KVM.
set -euo pipefail
cd "$(dirname "$0")/.."
in=scripts/container-runtime

key=$({
    (cd "$in" && LC_ALL=C ls | while read -r f; do printf '%s\0' "$f"; cat "$f"; printf '\0'; done)
    printf '%s\0' container-runtime-build.sh
    cat scripts/container-runtime-build.sh
    printf '\0'
} | sha256sum | cut -c1-12)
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
# The build has a deadline, so a stalled fetch cannot hold fcvm setup, and the rootfs lock
# it holds around this build, for good. Healthy local builds took 153 to 177 s in CI (five
# Host and Container jobs, 2026-12-12); the default is ten times the slowest.
build_secs=${FCVM_CONTAINER_RUNTIME_BUILD_SECS:-1800}
container=fcvm-runtime-build-$(od -An -N6 -tx1 /dev/urandom | tr -d ' \n')
# timeout stops the engine's client; the container can outlive it, so it is removed by name.
# The container goes first: under set -e a failed rm (a tree the builder left owned by another
# user) would end the trap before it.
trap '"${CONTAINER_ENGINE:-podman}" rm -f "$container" >/dev/null 2>&1 || true; rm -rf "$work" "$stage"' EXIT
mkdir "$work/out"
# The host's proxy, and with it the host's CA bundle, reach the builder as they reach fcvm
# setup's package download (src/setup/rootfs.rs, apt_transport): build-in-container.sh points
# apt at the archive over HTTPS through the proxy when both are there. Each variable goes by
# name, and the engine reads its value from this script's environment (container_env in
# src/setup/mod.rs does the same): a proxy URL can carry credentials, and an argument is
# readable by every local user.
engine_args=()
for var in http_proxy HTTP_PROXY https_proxy HTTPS_PROXY no_proxy NO_PROXY; do
    if [ -n "${!var:-}" ]; then
        export "${var?}"
        engine_args+=(-e "$var")
    fi
done
if [ ${#engine_args[@]} -gt 0 ]; then
    for ca in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt; do
        if [ -f "$ca" ]; then engine_args+=(-v "$ca:/run/fcvm-host-ca.crt:ro"); break; fi
    done
fi
# No pids limit: podman's default of 2048 stopped Go's compile of podman with "fork/exec ...
# resource temporarily unavailable" on a 96-core host.
status=0
timeout --kill-after=30 "$build_secs" \
    "${CONTAINER_ENGINE:-podman}" run --rm --name "$container" --network=host --pids-limit=-1 \
    -v "$PWD/$in:/in:ro" -v "$work/out:/out" "${engine_args[@]}" \
    "$BUILDER_IMAGE" /in/build-in-container.sh || status=$?
if [ "$status" -eq 124 ] || [ "$status" -eq 137 ]; then
    echo "the container runtime build did not finish within ${build_secs} s;" \
        "FCVM_CONTAINER_RUNTIME_BUILD_SECS sets the limit" >&2
fi
[ "$status" -eq 0 ] || exit "$status"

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
