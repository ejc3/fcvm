#!/bin/bash
# Records which pages of the browser's files the recorded sites use, by drawing each site in a container of the guest's own image.
#
#   touched.sh IMAGE OUT       OUT/SITE.list for every site, to be joined with touched.py join
#
# Run between campaigns, on the machine min.sh start prepared: it sets the kernel's fault-around to one page while it runs,
# and serves the browser's directory from a tmpfs, whose cache is in single pages: other file systems cache a program in
# 64 KiB blocks that one fault maps whole.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"; ROOT="$(cd "$HERE/../.." && pwd -P)"; WORK="${WORK:-$HOME/bb}"; export PATH="$WORK/node/bin:$PATH"
# shellcheck source-path=SCRIPTDIR source=warm.sh
. "$HERE/warm.sh"
IMG="$1"; O="$2"; mkdir -p "$O"; F=/sys/kernel/debug/fault_around_bytes; was="$(sudo cat $F)"; id=""; T="$(mktemp -d /dev/shm/touched.XXXXXX)"
[[ "$(cat /sys/kernel/mm/transparent_hugepage/shmem_enabled)" =~ \[(never|advise)\] ]] || { echo "BLOCKED: this machine's tmpfs may use large pages" >&2; exit 2; }
# Every step of the clean-up runs, whatever the one before it did, and a step that fails fails the run.
trap 'rc=$?; set +e; echo "$was" | sudo tee $F >/dev/null || rc=1; [ -z "$id" ] || podman rm -f -t 0 "$id" >/dev/null || rc=1; rm -rf "$T" || rc=1; exit $rc' EXIT; echo 4096 | sudo tee $F >/dev/null
SITES="$(sed -n 's/^URLS="\(https[^"]*\)".*/\1/p' "$ROOT/bench/chromium/corpus_campaign.sh" | head -1)"; [ -n "$SITES" ] || { echo "BLOCKED: no recorded sites listed" >&2; exit 2; }
# Not logged: podman puts a container's stdout in journald, and a stream this size trips its rate limit, which then drops
# the warm-up line of the next container.
podman run --rm --log-driver=none --entrypoint tar "$IMG" -C /opt/shell -cf - . | tar -C "$T" -xf -
echo 'nameserver 127.0.0.2' > "$WORK/resolv.conf"
for u in ${SITES//,/ }; do
    n="$(sed 's,https://,,;s,/*$,,;s,/,_,g' <<<"$u")"
    id="$(podman run -d --network host --shm-size 512m -v "$T:/opt/shell:ro" -v "$WORK/resolv.conf:/etc/resolv.conf:ro" -e "CHROMIUM_EXTRA_FLAGS=--force-color-profile=srgb --disable-lcd-text --font-render-hinting=slight --force-device-scale-factor=1 --lang=en-US" "$IMG")"
    warmed "$id"; sleep 1
    CDP=127.0.0.1:9222 node "$HERE/draw.mjs" "$u" >/dev/null; sleep 1
    sudo python3 -I "$HERE/touched.py" scan "$(podman inspect -f '{{.State.Pid}}' "$id")" > "$O/$n.list"
    podman rm -f -t 0 "$id" >/dev/null; id=""; echo "$n $(awk -F'\t' '{s+=$3} END{printf "%.1f MiB in %d runs", s/256, NR}' "$O/$n.list")"
done
