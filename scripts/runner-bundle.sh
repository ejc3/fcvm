#!/bin/bash
# runner-bundle.yml's build step: inside rust:1-bookworm, build fcvm, run
# `fcvm setup --runner-bundle`, and pack the result as a reproducible tarball (sorted names, mtime 0, owner 0) at
# /out/fcvm-runner-bundle-<arch>.tar.gz with its .sha256 beside it.
# usage: runner-bundle.sh <arch>
set -euo pipefail
arch=$1
sudo mkdir -p /out && sudo chown "$(id -u):$(id -g)" /out
# The store goes under /out: the runner has no btrfs, and no asset's name depends on where the
# store is.
sed -e 's#^assets_dir = .*#assets_dir = "/out/store"#' -e 's#^data_dir = .*#data_dir = "/out/data"#' \
  rootfs-config.toml > /out/bundle-config.toml
grep -q '^assets_dir = "/out/store"' /out/bundle-config.toml || { echo "rootfs-config.toml has no assets_dir line to point at /out" >&2; exit 1; }
docker run --rm -v "$PWD:/workspace/fcvm" -v /out:/out -w /workspace/fcvm \
  -e "HOST_UID=$(id -u)" -e "HOST_GID=$(id -g)" docker.io/library/rust:1-bookworm bash -euo pipefail -c '
    apt-get update -q
    apt-get install -y -q build-essential clang libclang-dev pkg-config libssl-dev libfuse3-dev \
      musl-tools gperf busybox-static cpio xz-utils git curl
    rustup target add "$(uname -m)-unknown-linux-musl"
    # setup runs directly, as in vmm-build.sh: the Makefile setup targets mount the btrfs store
    # and read the config of this checkout; this runner has no btrfs and uses the /out store.
    make build
    ./target/release/fcvm setup --runner-bundle /out/bundle --config /out/bundle-config.toml
    # Every binary in the bundle runs on this glibc. fcvm names the pasta and Firecracker it
    # resolves after the runtime libc (`ldd --version`), so the bundle serves an image whose
    # libc tag is the one MANIFEST records, Debian 12 (glibc 2.36) here.
    /out/bundle/fcvm --version
    /out/bundle/assets/firecracker/firecracker-default-*.bin --version | head -1
    /out/bundle/assets/pasta/pasta-*.bin --version | head -1
    tar -C /out/bundle --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf - . |
      gzip -n -9 > /out/fcvm-runner-bundle-'"$arch"'.tar.gz
    chown -R "$HOST_UID:$HOST_GID" /out'
cd /out
sha256sum "fcvm-runner-bundle-$arch.tar.gz" | tee "fcvm-runner-bundle-$arch.tar.gz.sha256"
cat bundle/MANIFEST
