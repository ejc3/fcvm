#!/bin/bash
# box.sh DIR COMMAND...: COMMAND in the build container: no network, no capabilities (enter.sh drops the few it starts with, which hold only in the container's own user namespace), only DIR (as /b) and these scripts (as /s, read-only) mounted, a clean environment, low priority and a memory limit.
set -euo pipefail
B=$(realpath "$1"); shift; HERE=$(cd "$(dirname "$0")" && pwd)
# An unlimited stack: x86-64 programs expect addresses below 2^47, and rustc keeps bits above that in its pointers. The emulator passes on what the arm64 kernel gives it, which is higher unless the older layout is chosen, which an unlimited stack does.
# --cgroups=disabled keeps the container's processes in this scope, whose limits are then theirs.
exec systemd-run --user --scope -q -p MemoryMax="${MEM:-220G}" -p MemorySwapMax=0 -p CPUWeight=20 nice -n 15 env -u HTTPS_PROXY -u https_proxy \
  podman --root "$B/podman" --runroot "$B/podman-run" --cgroup-manager cgroupfs run --rm --http-proxy=false --network none --cgroups=disabled --cap-drop all --cap-add SYS_ADMIN,SETUID,SETGID,SETPCAP,DAC_OVERRIDE \
  --userns keep-id --user 0:0 -e BUILD_UID=$(id -u) --pids-limit=-1 --ulimit nofile=65536:65536 --ulimit stack=-1:-1 --shm-size 8g -v "$B:/b" -v "$HERE/..:/s:ro" -e HOME=/b/home -e TMPDIR=/b/tmp -e JOBS="${JOBS:-80}" -w /b localhost/cm-build /s/build/enter.sh "$@"
