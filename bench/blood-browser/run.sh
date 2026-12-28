#!/bin/bash
# Blood Browser and Chromium, a fresh browser for every page, on the host and in fcvm clones.
#
#   run.sh all OUT      every step below, then stop
#   run.sh setup        browsers, fonts and test pages, at pinned versions, into $WORK
#   run.sh start        the replay of the recorded sites, the images and the snapshots
#   run.sh tune OUT     short runs over fcvm's settings, to choose TUNED
#   run.sh run OUT      the measured runs, both page sets
#   run.sh memory OUT   memory of each browser and of each added clone
#   run.sh density OUT  how many pages a second, then how many open browsers in FILL GiB (start with SLOTS=1400 REPLAYS=32)
#   run.sh report OUT   tables from the records
#   run.sh stop         ends what start started
#
# Needs a built fcvm that is set up (make build setup-default), sudo, podman, and ports 53, 80 and
# 443 of 127.0.0.1 and 127.0.0.2 free. Use a machine that does nothing else: `run` refuses a load
# above 1. The machine's own resolver is not changed: the harness runs in a mount namespace.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"; ROOT="$(cd "$HERE/../.." && pwd -P)"
WORK="${WORK:-$HOME/blood-browser-bench}"; FCVM="${FCVM:-$ROOT/target/release/fcvm}"; REPS="${REPS:-10}"
MEM="${MEM:-1024}"; POOL_PAGES="${POOL_PAGES:-14336}"; FIRST_PORT="${FIRST_PORT:-21000}"
TUNED="${TUNED:-8 huge copy tun}"     # vCPUs, page size, memory server mode (or held: no server, `snapshot hold`), rootless stack
TUNE="${TUNE:-8,huge,copy,pasta 8,4k,copy,tun 8,huge,minor,tun 4,huge,copy,tun 16,huge,copy,tun 8,huge,copy,tun,chromium 8,huge,copy,tun}"
KITESURF="${KITESURF:-}"               # NAME=DIR ...: Kitesurf builds (fleet/ami/renders/kitesurf-dist.sh, bundle in DIR/dist-default) to run beside them
SUITES="${SUITES:-sites blood}"
BLOOD_VERSION=v0.1.2; BLOOD_COMMIT=a01bcd63f2c8909e2489ef8fb0df81f714053602
NODE_VERSION=v24.12.0; PLAYWRIGHT_VERSION=1.66.1
SITES="$(sed -n 's/^URLS="\(https[^"]*\)".*/\1/p' "$ROOT/bench/chromium/corpus_campaign.sh" | head -1)"
[ -n "$SITES" ] || { echo "BLOCKED: no recorded sites listed in bench/chromium/corpus_campaign.sh" >&2; exit 2; }
export PATH="$WORK/node/bin:$PATH" BB_LAB="$WORK/lab"
case "$(uname -m)" in aarch64) arch=arm64;; x86_64) arch=x64;; *) echo "BLOCKED: $(uname -m)" >&2; exit 2;; esac
log() { echo "$(date -u +%T) $*" >&2; }

setup() {
    mkdir -p "$WORK/dl"; cd "$WORK"
    if [ ! -x node/bin/node ]; then
        local f="node-$NODE_VERSION-linux-$arch.tar.xz"
        curl -fsSL -o "dl/$f" "https://nodejs.org/dist/$NODE_VERSION/$f"
        curl -fsSL "https://nodejs.org/dist/$NODE_VERSION/SHASUMS256.txt" | grep " $f\$" | (cd dl && sha256sum -c -)
        mkdir -p node && tar -C node --strip-components=1 -xf "dl/$f"
    fi
    if [ ! -x blood-browser ]; then
        local g="blood-browser-linux-$arch.gz" u="https://github.com/context-dot-dev/blood-browser/releases/download/$BLOOD_VERSION"
        curl -fsSL -o "dl/$g" "$u/$g"; curl -fsSL "$u/SHA256SUMS" | grep " $g\$" | (cd dl && sha256sum -c -)
        gzip -dc "dl/$g" > blood-browser.tmp && chmod 755 blood-browser.tmp && mv blood-browser.tmp blood-browser
    fi
    [ -d repo ] || git clone -q --depth 1 --branch "$BLOOD_VERSION" https://github.com/context-dot-dev/blood-browser repo
    [ "$(git -C repo rev-parse HEAD)" = "$BLOOD_COMMIT" ] || { echo "BLOCKED: $BLOOD_VERSION is not $BLOOD_COMMIT" >&2; exit 2; }
    sudo DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=900 install -y -q fontconfig fonts-liberation fonts-dejavu-core unzip time
    (cd repo && tests/lab/setup.sh)
    mkdir -p pw && cd pw && { [ -f package.json ] || npm init -y >/dev/null; } && npm i --no-fund --no-audit "playwright@$PLAYWRIGHT_VERSION"
    export PLAYWRIGHT_BROWSERS_PATH="$WORK/pwb"
    sudo -E env "PATH=$PATH" npx playwright install-deps chromium-headless-shell
    npx playwright install chromium-headless-shell
    cd ../repo && node tests/corpus/generate.mjs >/dev/null && { [ -f "$BB_LAB/corpus/apps/index.json" ] || tests/run apps; }
    log "setup done"
}

replay() { # guests resolve every name to 10.0.2.2, the host arms to 127.0.0.1. The two name servers serve no pages; eight processes share those
    local c=(sudo setsid python3 "$ROOT/bench/chromium/corpus_serve.py" --root "$ROOT/bench/chromium/corpus-live" --http11 --reuse-port --tls-cert-dir "$WORK/certs") i
    mkdir -p "$WORK/log"
    "${c[@]}" --http-addr 127.0.0.3 --dns-addr 127.0.0.1 --answer-ip 10.0.2.2 > "$WORK/log/replay-0.log" 2>&1 < /dev/null 9>&- &
    for i in $(seq 200); do sudo test -s "$WORK/certs/ca.pem" && break; sleep .1; done
    "${c[@]}" --http-addr 127.0.0.3 --dns-addr 127.0.0.2 --answer-ip 127.0.0.1 > "$WORK/log/replay-1.log" 2>&1 < /dev/null 9>&- &
    for i in $(seq 2 $((${REPLAYS:-8} + 1))); do "${c[@]}" --http-addr 127.0.0.1 --dns-addr 127.0.0.2 --dns-port 0 > "$WORK/log/replay-$i.log" 2>&1 < /dev/null 9>&- & done
    sudo install -m 644 "$WORK/certs/ca.pem" "$WORK/ca.crt"
    for i in $(seq 200); do
        [ "$(curl -s --noproxy '*' --cacert "$WORK/ca.crt" --resolve example.com:443:127.0.0.1 -o /dev/null -w '%{http_code}' https://example.com/)" = 200 ] && return; sleep .1
    done
    echo "BLOCKED: the replay does not answer; see $WORK/log/replay-*.log" >&2; exit 3
}

headless_shell() { find "$WORK/pwb" -type f \( -name chrome-headless-shell -o -name headless_shell \) | head -1; }
images() {
    local d
    cd "$ROOT" && podman build --format docker -q -t localhost/chromium-bench -f Containerfile.chromium-bench .
    for d in chromium blood shell; do rm -rf "$WORK/img-$d"; mkdir -p "$WORK/img-$d/fonts"; cp -r /usr/local/share/fonts/bb-lab /usr/share/fonts/truetype/liberation* "$WORK/img-$d/fonts/"; done
    cp "$WORK/ca.crt" "$WORK/blood-browser" "$HERE/blood-start.sh" "$WORK/img-blood/"
    mkdir "$WORK/img-shell/shell"; cp -r "$(dirname "$(headless_shell)")/." "$WORK/img-shell/shell/"
    for d in chromium blood shell; do podman build --format docker -q -t "localhost/bb-$d" -f "$HERE/Containerfile.$d" "$WORK/img-$d"; done
    sudo cp "$WORK/ca.crt" /usr/local/share/ca-certificates/fcvm-bench-replay.crt; sudo update-ca-certificates >/dev/null
}

snapshot() { # ENGINE CPUS PAGES STACK: the browser started and warm, none of the test pages loaded. Made on the
    # stack its clones run on: a clone of a snapshot from the other one rewrites its route to the gateway, over 100 ms.
    local tag="bb-$1-$2-$3-$4" huge=(); [ -f "$WORK/$tag.json" ] && return; log "snapshot $tag"
    [ "$3" != huge ] || huge=(--hugepages)
    "$FCVM" podman prepare --tag "$tag" --force "${huge[@]}" --name "prep-$tag" --cpu "$2" --mem "$MEM" \
        --network rootless --rootless-stack "$4" --dns 10.0.2.2 --publish 9222:9222 "localhost/bb-$1" > "$WORK/$tag.json.tmp" 2> "$WORK/log/$tag.log"
    mv "$WORK/$tag.json.tmp" "$WORK/$tag.json"
}

serves=()
serve() { # ENGINE CPUS PAGES STACK MODE KEY -> pid. One recorded working set per page set.
    local tag="bb-$1-$2-$3-$4" l="$WORK/log/serve-$1-$2-$3-$4-$5-$6.log" i
    rm -f "$l"; FCVM_UFFD_WORKING_SET_KEY="$6" setsid "$FCVM" snapshot serve "$tag" --uffd-mode "$5" --uffd-prefetch on > "$l" 2>&1 < /dev/null 9>&- & pid=$!
    serves+=("$pid"); echo "$pid" >> "$WORK/serves"
    for i in $(seq 600); do grep -q 'Waiting for VMs' "$l" && return; kill -0 "$pid" 2>/dev/null || break; sleep .1; done
    echo "BLOCKED: no memory server for $tag" >&2; tail -5 "$l" >&2; exit 3
}
hold() { # ENGINE CPUS PAGES STACK -> pid, base: the snapshot's memory in one shared file, and no list of pages yet: neither an earlier run's nor one that the hold made
    local tag="bb-$1-$2-$3-$4" l="$WORK/log/hold-$1-$2-$3-$4" i store; store="$("$FCVM" paths --json | jq -er .data_dir)"
    rm -f "$l.out"
    setsid "$FCVM" snapshot hold "$tag" > "$l.out" 2> "$l.log" < /dev/null 9>&- & pid=$!
    serves+=("$pid"); echo "$pid" >> "$WORK/serves"
    for i in $(seq 600); do [ -s "$l.out" ] && { base="$(jq -r .memory_base "$l.out")"; rm -f "$store/snapshots/$tag/memory.bin.prefault"; return; }; kill -0 "$pid" 2>/dev/null || break; sleep .1; done
    echo "BLOCKED: the memory of $tag is not held" >&2; tail -5 "$l.log" >&2; exit 3
}
unserve() { local p; for p in "${serves[@]}"; do kill -TERM "$p" 2>/dev/null || true; done; for p in "${serves[@]}"; do wait "$p" 2>/dev/null || true; done; serves=(); }

arm() { # NAME ENGINE CPUS PAGES MODE STACK KEY
    local base=""; snapshot "$2" "$3" "$4" "$6"
    if [ "$5" = held ]; then hold "$2" "$3" "$4" "$6"; else serve "$2" "$3" "$4" "$6" "$5" "$7"; fi
    jq -nc --arg name "$1" --arg engine "$2" --argjson cpus "$3" --arg pages "$4" --arg mode "$5" --arg stack "$6" --argjson serve "$pid" --arg base "$base" --arg tag "bb-$2-$3-$4-$6" '{name:$name,kind:"vm",engine:$engine,cpus:$cpus,pages:$pages,mode:$mode,stack:$stack,serve:$serve,base:$base,tag:$tag}'
}
harness() { # ARMS-LINES SUITE OUT [more]: with the replay's resolver, in a mount namespace of its own
    local lines="$1" suite="$2" out="$3"; shift 3; mkdir -p "$out"
    [ ! -e "$out/rows.jsonl" ] || { echo "BLOCKED: $out already holds a run" >&2; exit 2; }
    printf '%s\n' "$lines" | jq -s --arg fcvm "$FCVM" --arg blood "$WORK/blood-browser" --arg repo "$WORK/repo" --arg sites "$SITES" --argjson port "$FIRST_PORT" \
        --arg shell "$(headless_shell)" --arg ca "$WORK/ca.crt" \
        '{arms:.,ca:$ca,fcvm:$fcvm,blood:$blood,repo:$repo,shell:$shell,sites:($sites|split(",")),first_port:$port,lab_port:($port-1)}' > "$out/arms.json"
    echo 'nameserver 127.0.0.2' > "$WORK/resolv.conf"
    sudo -E env "PATH=$PATH" "BB_LAB=$BB_LAB" unshare -m bash -c 'mount --bind "$1" /etc/resolv.conf && shift && exec setpriv --reuid "$1" --regid "$2" --init-groups "${@:3}"' _ \
        "$WORK/resolv.conf" "$(id -u)" "$(id -g)" node "$HERE/bench.mjs" --suite "$suite" --arms "$out/arms.json" --out "$out" "$@"
}
quiet() { local i; for i in $(seq 60); do awk '{exit !($1 < 1)}' /proc/loadavg && return; sleep 5; done; echo "BLOCKED: this machine is busy ($(cat /proc/loadavg))" >&2; exit 3; }

# Set the 2 MiB pages aside. The kernel gives fewer without an error when memory is in pieces, and clones that run out of them stall.
pool() { sudo sysctl -qw vm.drop_caches=3 vm.compact_memory=1 "vm.nr_hugepages=$1"
    [ "$(cat /proc/sys/vm/nr_hugepages)" = "$1" ] || { echo "BLOCKED: the kernel gave $(cat /proc/sys/vm/nr_hugepages) of $1 2 MiB pages" >&2; exit 3; }; }

start() {
    stop; mkdir -p "$WORK/log"; pool "$POOL_PAGES"
    replay; images; rm -f "$WORK"/bb-*.json
    # Namespaces built ahead of time. A clone on the TUN stack takes one; one on pasta builds its own.
    setsid "$FCVM" netpool serve --slots "${SLOTS:-24}" --rootless-stack tun > "$WORK/log/netpool.log" 2>&1 < /dev/null 9>&- & echo "$!" >> "$WORK/serves"
    local i; for i in $(seq 300); do [ "$("$FCVM" netpool stats 2>/dev/null | jq -r .ready)" = "${SLOTS:-24}" ] && { log started; return; }; sleep .1; done
    echo "BLOCKED: the namespace pool did not fill; see $WORK/log/netpool.log" >&2; exit 3
}
tune() { local t lines="" x; : > "$WORK/arms.tmp"; for t in $TUNE; do IFS=, read -r -a x <<< "$t"; arm "$t" "${x[4]:-shell}" "${x[@]:0:4}" "tune-$(tr , - <<< "$t")" >> "$WORK/arms.tmp"; done
    lines="$(cat "$WORK/arms.tmp")"; rm "$WORK/arms.tmp"; quiet; harness "$lines" sites "$1/tune" --reps "${TUNE_REPS:-4}"; unserve; }
measure() { local s t k; read -r -a t <<< "$TUNED"
    for s in $SUITES; do : > "$WORK/arms.tmp"
        for k in $KITESURF; do jq -nc --arg name "${k%%=*}" --arg dir "${k#*=}" '{name:$name,kind:"kitesurf",kitesurf:$dir}' >> "$WORK/arms.tmp"; done
        echo '{"name":"blood-host","kind":"blood-cold"}
{"name":"chromium-host","kind":"shell-cold"}' >> "$WORK/arms.tmp"
        arm chromium-fcvm shell "${t[@]}" "$s" >> "$WORK/arms.tmp"; arm blood-fcvm blood "${t[@]}" "$s" >> "$WORK/arms.tmp"
        quiet; harness "$(cat "$WORK/arms.tmp")" "$s" "$1/$s" --reps "$REPS" --pictures; unserve; done; rm -f "$WORK/arms.tmp"; }
memory() { local t e n; read -r -a t <<< "$TUNED"
    echo '{"name":"blood-host","kind":"blood-cold"}
{"name":"chromium-host","kind":"shell-cold"}' > "$WORK/arms.tmp"
    for e in shell blood; do n="${e/shell/chromium}"; arm "$n-fcvm" "$e" "${t[@]}" sites >> "$WORK/arms.tmp"; arm "$n-fcvm-4k-shared" "$e" "${t[0]}" 4k minor "${t[3]}" mem4k >> "$WORK/arms.tmp"
        arm "$n-fcvm-4k-held" "$e" "${t[0]}" 4k held "${t[3]}" - >> "$WORK/arms.tmp"; done
    harness "$(cat "$WORK/arms.tmp")" sites "$1/memory" --memory; unserve; rm -f "$WORK/arms.tmp"; }
density() { local e o="$1" x; read -r -a x <<< "$TUNED"; ulimit -n "$(ulimit -Hn)"
    hosts='{"name":"blood-host","kind":"blood-cold"}
{"name":"chromium-host","kind":"shell-cold"}'
    printf '%s\n' "$hosts" > "$WORK/arms.tmp"; arm chromium-fcvm shell "${x[@]}" load >> "$WORK/arms.tmp"
    for e in shell blood; do arm "${e/shell/chromium}-fcvm-held" "$e" "${x[0]}" 4k held "${x[3]}" - >> "$WORK/arms.tmp"; done
    pool "$POOL_PAGES"; quiet; harness "$(cat "$WORK/arms.tmp")" sites "$o/load" --load "${LOAD:-1,16,48,96,144}" --secs "${SECS:-15}"; unserve
    # The 2 MiB pages are set aside, so each kind of memory is filled with the other given back.
    arm chromium-fcvm shell "${x[@]}" load > "$WORK/arms.tmp"; pool $((${FILL:-128} * 576))
    harness "$(cat "$WORK/arms.tmp")" sites "$o/fill-huge" --fill "${FILL:-128}"; unserve; sudo sysctl -qw vm.nr_hugepages=0
    printf '%s\n' "$hosts" > "$WORK/arms.tmp"; for e in shell blood; do arm "${e/shell/chromium}-fcvm-held" "$e" "${x[0]}" 4k held "${x[3]}" - >> "$WORK/arms.tmp"; done
    harness "$(cat "$WORK/arms.tmp")" sites "$o/fill" --fill "${FILL:-128}"; unserve; rm -f "$WORK/arms.tmp"; }
stop() { local p; [ ! -f "$WORK/serves" ] || while read -r p; do grep -qzE '^(snapshot|netpool)$' "/proc/$p/cmdline" 2>/dev/null && kill -TERM "$p" && while [ -e "/proc/$p" ]; do sleep .1; done; done < "$WORK/serves" || true
    rm -f "$WORK/serves"; sudo pkill -f "corpus_serv[e].py .*$WORK/certs" || true
    while pgrep -f "corpus_serv[e].py .*$WORK/certs" >/dev/null; do sleep .1; done   # its ports are the next start's
    sudo rm -rf "$WORK/certs"
    sudo rm -f /usr/local/share/ca-certificates/fcvm-bench-replay.crt; sudo update-ca-certificates >/dev/null 2>&1 || true; }

cmd="${1:-}"; [ $# -gt 0 ] && shift
for t in jq podman sudo curl git python3 flock; do command -v "$t" >/dev/null || { echo "BLOCKED: '$t' missing" >&2; exit 2; }; done
# One of these at a time: they share the servers, the snapshots and the files under $WORK. The servers do not hold the lock.
case "$cmd" in setup|start|tune|run|memory|density|all) mkdir -p "$WORK"; exec 9> "$WORK/lock"; flock -n 9 || { echo "BLOCKED: another run.sh is using $WORK" >&2; exit 3; };; esac
case "$cmd" in setup|start|stop) "$cmd";; tune|memory|density) "$cmd" "$(realpath -m "${1:?OUT}")";; run) measure "$(realpath -m "${1:?OUT}")";;
    report) python3 -I "$HERE/report.py" "${1:?OUT}";;
    all) o="$(realpath -m "${1:?OUT}")"; trap stop EXIT; setup; start; tune "$o"; measure "$o"; memory "$o"; python3 -I "$HERE/report.py" "$o" | tee "$o/report.txt";;
    *) sed -n '2,20s/^# \{0,1\}//p' "$0"; exit 2;; esac
