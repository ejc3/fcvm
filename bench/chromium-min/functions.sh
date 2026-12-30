#!/bin/bash
# Records which functions of the browser run while the recorded sites are drawn, for build/order.py.
#
#   functions.sh IMAGE TABLE OUT [REPS]     TABLE from order.py --table for that very build; OUT/SITE.hits has a byte per function
#
# In a container of the guest's image, on the machine min.sh start prepared. build/fnrec.c is built here and loaded into the browser.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"; ROOT="$(cd "$HERE/../.." && pwd -P)"; WORK="${WORK:-$HOME/bb}"; export PATH="$WORK/node/bin:$PATH"
IMG="$1"; T="$(realpath "$2")"; mkdir -p "$3"; O="$(realpath "$3")"; REPS="${4:-3}"; id=""; trap '[ -z "$id" ] || podman rm -f -t 0 "$id" >/dev/null' EXIT
gcc -O2 -shared -fPIC -Wno-unused-result -o "$O/fnrec.so" "$HERE/build/fnrec.c" -ldl
SITES="$(sed -n 's/^URLS="\(https[^"]*\)".*/\1/p' "$ROOT/bench/chromium/corpus_campaign.sh" | head -1)"; [ -n "$SITES" ] || { echo "BLOCKED: no recorded sites listed" >&2; exit 2; }
echo 'nameserver 127.0.0.2' > "$WORK/resolv.conf"
for r in $(seq "$REPS"); do for u in ${SITES//,/ }; do
    n="$(sed 's,https://,,;s,/*$,,;s,/,_,g' <<<"$u")"
    id="$(podman run -d --network host --shm-size 512m -v "$WORK/resolv.conf:/etc/resolv.conf:ro" -v "$O:/rec" -v "$T:/rec.table:ro" \
        -e LD_PRELOAD=/rec/fnrec.so -e FNREC=/rec.table -e "FNREC_HITS=/rec/$n.hits" -e FNREC_NAME=chrome-headless-shell \
        -e "CHROMIUM_EXTRA_FLAGS=--force-color-profile=srgb --disable-lcd-text --font-render-hinting=slight --force-device-scale-factor=1 --lang=en-US" "$IMG")"
    for i in $(seq 300); do curl -sf -m 2 http://127.0.0.1:9222/json/version >/dev/null && break; sleep .1; done; sleep 1
    CDP=127.0.0.1:9222 node "$HERE/draw.mjs" "$u" >/dev/null || { podman logs "$id" 2>&1 | tail -n 5 >&2; exit 3; }; sleep 1
    podman rm -f -t 0 "$id" >/dev/null; id=""; echo "$r $n $(tr -d '\0' < "$O/$n.hits" | wc -c) functions"
done; done
