#!/bin/bash
# Run scenarios of lab.py, each on a network of its own, side by side.
set -euo pipefail
cd "$(dirname "$0")/../.."
for tool in "${BIRD:=bird}" nft tc nsenter podman gcc sudo; do
    PATH=$PATH:/usr/sbin:/sbin command -v "$tool" >/dev/null || { echo "missing: $tool (bird is in the package bird2)" >&2; exit 2; }
done
work=target/proxy-lab
mkdir -p "$work"
gcc -O2 -static -o "$work/echo" bench/proxy-lab/echo.c
podman build -q -t localhost/fcvm-proxy-lab:latest -f bench/proxy-lab/Containerfile "$work" >/dev/null
declare -A runs
# A scenario that is stopped takes its network and its processes down.
trap 'for run in "${runs[@]}"; do sudo kill "$run" 2>/dev/null || true; done; wait' EXIT
trap 'exit 1' INT TERM
for scenario in ${*:-moves proxies faults routing loss many speed}; do
    sudo env IMAGE=localhost/fcvm-proxy-lab:latest BIRD="$BIRD" PATH="$PATH:/usr/sbin:/sbin" \
        python3 bench/proxy-lab/lab.py "$scenario" >"$work/$scenario.log" 2>&1 &
    runs[$scenario]=$!
done
failed=0
for scenario in "${!runs[@]}"; do
    status=ok
    wait "${runs[$scenario]}" || { status=FAILED; failed=1; }
    unset "runs[$scenario]"
    printf '== %s: %s\n' "$scenario" "$status"
    cat "$work/$scenario.log"
done
exit $failed
