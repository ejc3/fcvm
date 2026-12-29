#!/bin/bash
# image.sh DIR: the build container, localhost/cm-build in a store under DIR. Packages are fetched on the host into DIR and nothing is installed there; the image build has no network.
set -euo pipefail
B="$(realpath "$1")"; HERE=$(cd "$(dirname "$0")" && pwd); P=(podman --root "$B/podman" --runroot "$B/podman-run" --cgroup-manager cgroupfs); A=$B/apt; BASE=docker.io/library/ubuntu:24.04
podman image exists $BASE || podman pull -q $BASE; "${P[@]}" image exists $BASE || podman save $BASE | "${P[@]}" load -q
mkdir -p "$A"/{apt-state/lists/partial,cache/archives/partial,etc/preferences.d,etc/apt.conf.d} "$B/debs"
"${P[@]}" run --rm --network none --cgroups=disabled $BASE cat /var/lib/dpkg/status > "$A/apt-state/status"
K=/usr/share/keyrings/ubuntu-archive-keyring.gpg; : > "$A/etc/sources.list"
for s in noble noble-updates noble-security; do
  echo "deb [arch=arm64 signed-by=$K] http://ports.ubuntu.com/ubuntu-ports $s main universe" >> "$A/etc/sources.list"
  echo "deb [arch=amd64 signed-by=$K] http://archive.ubuntu.com/ubuntu $s main universe" >> "$A/etc/sources.list"; done
O=(-o Dir::Etc="$A/etc" -o Dir::Etc::sourcelist="$A/etc/sources.list" -o Dir::Etc::sourceparts=- -o Dir::State="$A/apt-state" -o Dir::State::status="$A/apt-state/status" -o Dir::Cache="$A/cache" -o APT::Architecture=arm64 -o APT::Architectures::=arm64 -o APT::Architectures::=amd64 -o APT::Sandbox::User= -o Debug::NoLocking=1)
apt-get "${O[@]}" update -q > "$B/logs/apt.log" 2>&1 || { tail "$B/logs/apt.log"; exit 1; }
apt-get "${O[@]}" install -y -q --download-only --no-install-recommends python3 git perl gperf bison flex file pkg-config xz-utils zstd unzip patch make binutils ca-certificates procps \
  clang-18 lld-18 llvm-18 cmake ninja-build zlib1g-dev libzstd-dev libstdc++-13-dev libc6-dev \
  libc6:amd64 libstdc++6:amd64 libgcc-s1:amd64 zlib1g:amd64 libzstd1:amd64 libexpat1:amd64 libglib2.0-0t64:amd64 libnss3:amd64 libdbus-1-3:amd64 libudev1:amd64 libdrm2:amd64 libffi8:amd64 libxcb1:amd64 libx11-6:amd64 libxcomposite1:amd64 libxdamage1:amd64 libxext6:amd64 libxfixes3:amd64 libxrandr2:amd64 libxkbcommon0:amd64 libgbm1:amd64 libasound2t64:amd64 libatk1.0-0t64:amd64 libatk-bridge2.0-0t64:amd64 libatspi2.0-0t64:amd64 libcups2t64:amd64 libpango-1.0-0:amd64 libcairo2:amd64 >> "$B/logs/apt.log" 2>&1 || { tail -20 "$B/logs/apt.log"; exit 1; }
rm -rf "$B/image"; mkdir -p "$B/image/debs"; cp "$A"/cache/archives/*.deb "$B/image/debs/"; cp "$HERE/Containerfile" "$B/image/"
"${P[@]}" build --network none --cgroupns private --format docker -q -t localhost/cm-build -f "$B/image/Containerfile" "$B/image"
