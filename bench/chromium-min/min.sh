#!/bin/bash
# Memory and speed of one Chromium under other settings and builds, on the host and in fcvm clones.
#
#   min.sh setup                       browsers, fonts and pages at pinned versions (bench/blood-browser/run.sh setup)
#   min.sh start                       the replay of the recorded sites, the namespace pool, the images' base
#   min.sh variant NAME [k=v ...]      names a Chromium: shell=DIR flags="..." env="A=1 B=2" snaps=3 cpus=8 run="fcvm prepare arguments"
#                                      drop="--a --b" leaves out switches the harness gives, in host arms only
#   min.sh MODE OUT ARM... [-- ARGS]   guard | clones | alone | stack | isolation | dump; ARM is host:NAME, vm:NAME, blood or bloodvm
#   min.sh image NAME                  the container image that holds a variant's browser, for touched.sh
#   min.sh stop
#
# Needs what bench/blood-browser/run.sh needs.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"; ROOT="$(cd "$HERE/../.." && pwd -P)"; BB="$ROOT/bench/blood-browser"
export WORK="${WORK:-$HOME/bb}" FCVM="${FCVM:-$ROOT/target/release/fcvm}" POOL_PAGES="${POOL_PAGES:-0}"
V="$WORK/variants"; H="$WORK/holds"; CGROUP=/sys/fs/cgroup/cm; MEM="${MEM:-1024}"; CPUS="${CPUS:-8}"
export PATH="$WORK/node/bin:$PATH" BB_LAB="$WORK/lab"
SITES="$(sed -n 's/^URLS="\(https[^"]*\)".*/\1/p' "$ROOT/bench/chromium/corpus_campaign.sh" | head -1)"
[ -n "$SITES" ] || { echo "BLOCKED: no recorded sites listed" >&2; exit 2; }
log() { echo "$(date -u +%T) $*" >&2; }
stock() { dirname "$(find "$WORK/pwb" -type f \( -name chrome-headless-shell -o -name headless_shell \) | head -1)"; }
binary() { ls -d "$1/chrome-headless-shell" "$1/headless_shell" 2>/dev/null | head -1; }

variant() {
    local name="$1" x; shift; local shell flags="" drop="" env="" snaps=3 cpus="$CPUS" run=""; shell="$(stock)"
    for x in "$@"; do case "${x%%=*}" in shell|flags|drop|env|snaps|cpus|run) printf -v "${x%%=*}" '%s' "${x#*=}";; *) echo "BLOCKED: $x" >&2; exit 2;; esac; done
    [ -x "$(binary "$shell")" ] || { echo "BLOCKED: no browser in $shell" >&2; exit 2; }
    mkdir -p "$V"; jq -n --arg name "$name" --arg dir "$shell" --arg shell "$(binary "$shell")" --arg flags "$flags" --arg drop "$drop" --arg env "$env" --argjson snaps "$snaps" --arg cpus "$cpus" --arg run "$run" \
        '{name:$name,dir:$dir,shell:$shell,flags:($flags|split(" ")|map(select(.!=""))),drop:($drop|split(" ")|map(select(.!=""))),env:($env|split(" ")|map(select(.!="")|split("=")|{(.[0]):(.[1:]|join("="))})|add // {}),snaps:$snaps,cpus:$cpus,run:$run}' > "$V/$name.json"
    log "variant $name"
}
image() { # DIR -> the image that holds that browser
    local tag d="$1" i base; base="$(podman image inspect -f '{{.Id}}' localhost/bb-chromium)" || exit 3
    tag="localhost/cm-$( { (cd "$d" && find . -type f -print0 | sort -z | xargs -0 sha256sum); cat "$HERE/Containerfile" "$HERE/chromium.sh"; echo "$base"; } | sha256sum | cut -c1-12)"
    # A directory of its own for each build: two at once must not read each other's browser.
    podman image exists "$tag" || ( i="$(mktemp -d "$WORK/img-cm.XXXXXX")" && trap 'rm -rf "$i"' EXIT && mkdir "$i/shell" && cp -r "$d/." "$i/shell/" && cp "$HERE/chromium.sh" "$i/" && podman build --format docker -q -t "$tag" -f "$HERE/Containerfile" "$i" >/dev/null ) || exit 3
    echo "$tag"
}
BASE_FLAGS="--force-color-profile=srgb --disable-lcd-text --font-render-hinting=slight --force-device-scale-factor=1 --lang=en-US"
locked() { local f="$WORK/$1.lock"; shift; ( flock 9 && "$@" ) 9> "$f"; } # TAG COMMAND...: one at a time for each snapshot; what the command leaves running must close 9
prepared() { # TAG KEY ARGS...: the snapshot, made again when KEY is not the one it was made with; what held the old one's memory ends first
    local tag="$1" key="$2"; shift 2; [ "$(cat "$WORK/$tag.ok" 2>/dev/null)" != "$key" ] || return 0
    rm -f "$WORK/$tag.ok"; unhold "$tag"; log "snapshot $tag"
    "$FCVM" podman prepare --tag "$tag" --force --no-record-working-set --name "prep-$tag" "$@" > "$WORK/log/$tag.json" 2> "$WORK/log/$tag.log" 9>&- || { tail -5 "$WORK/log/$tag.log" >&2; exit 3; }
    echo "$key" > "$WORK/$tag.ok"
}
snapshots() { # NAME: independent snapshots of the variant, the browser started and warm, no test page loaded
    local n="$1" k j="$V/$1.json" img key e cpus="$CPUS"; local -a more=()
    if [ "$n" = blood ]; then img=localhost/bb-blood; else cpus="$(jq -r --arg d "$CPUS" '.cpus // $d' "$j")"; img="$(image "$(jq -r .dir "$j")")" || exit 3; read -r -a more <<< "$(jq -r .run "$j")"
        while read -r e; do more+=(--env "$e"); done < <(jq -r '.env|to_entries[]|"\(.key)=\(.value)"' "$j"); more+=(--env "CHROMIUM_EXTRA_FLAGS=$BASE_FLAGS $(jq -r '.flags|join(" ")' "$j")"); fi
    more=(--cpu "$cpus" --mem "$MEM" --network rootless --rootless-stack tun --dns 10.0.2.2 --publish 9222:9222 "${more[@]}" "$img"); key="$(printf '%s\0' "${more[@]}" | sha256sum | cut -d' ' -f1)"
    mkdir -p "$WORK/log"; for k in $(seq "$(count "$n")"); do locked "cm-$n-$k" prepared "cm-$n-$k" "$key" "${more[@]}" || exit 3; done
}
count() { [ "$1" = blood ] && echo 3 || jq -r .snaps "$V/$1.json"; }
hold() { # TAG -> the file that holds the snapshot's memory, which its clones share; called under the snapshot's lock
    local l="$WORK/log/hold-$1" i pid; mkdir -p "$H"
    if [ -s "$H/$1" ] && kill -0 "$(cut -d' ' -f1 "$H/$1")" 2>/dev/null; then cut -d' ' -f2 "$H/$1"; return; fi
    rm -f "$l.out"; setsid "$FCVM" snapshot hold "$1" > "$l.out" 2> "$l.log" < /dev/null 9>&- & pid=$!
    for i in $(seq "${HOLD_TRIES:-600}"); do [ -s "$l.out" ] && { rm -f "$("$FCVM" paths --json | jq -er .data_dir)/snapshots/$1/memory.bin.prefault"; echo "$pid $(jq -r .memory_base "$l.out")" > "$H/$1"; cut -d' ' -f2 "$H/$1"; return; }; kill -0 "$pid" 2>/dev/null || break; sleep .1; done
    # A holder that is still starting would go on to hold the memory with nobody to end it.
    kill -TERM "$pid" 2>/dev/null || true; for i in $(seq 100); do kill -0 "$pid" 2>/dev/null || break; sleep .1; done; kill -KILL "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true
    echo "BLOCKED: the memory of $1 is not held" >&2; tail -5 "$l.log" >&2; exit 3
}
unhold() { local f="$H/$1" p; [ -s "$f" ] || return 0; p="$(cut -d' ' -f1 "$f")"; kill -TERM "$p" 2>/dev/null || true; while [ -e "/proc/$p" ]; do sleep .1; done; rm -f "$f"; }
drop() { local f; for f in "$H"/*; do [ ! -e "$f" ] || locked "${f##*/}" unhold "${f##*/}"; done; }
arm() { local n="${1#*:}" k tag base snaps="" kind="${1%%:*}"
    case "$1" in blood) echo '{"name":"blood","kind":"blood"}'; return;; bloodvm) kind=vm; n=blood;; esac
    [ "$n" = blood ] || [ -f "$V/$n.json" ] || { echo "BLOCKED: no variant $n" >&2; exit 2; }
    [ "$kind" != vm ] || [ "$n" = blood ] || [ "$(jq -r '.drop|length' "$V/$n.json")" = 0 ] || { echo "BLOCKED: variant $n has drop=, which a VM arm does not apply" >&2; exit 2; }
    if [ "$kind" = vm ]; then snapshots "$n"; for k in $(seq "$(count "$n")"); do tag="cm-$n-$k"; base="$(locked "$tag" hold "$tag")" || exit 3; snaps+="$(jq -nc --arg tag "$tag" --arg base "$base" '{tag:$tag,base:$base}')"$'\n'; done
        jq -nc --arg name "$1" --slurpfile s <(printf '%s' "$snaps") '{name:$name,kind:"vm",http:($name=="bloodvm"),snaps:$s}'
    else jq -c --arg name "$1" '{name:$name,kind:"host",shell,flags,drop,env}' "$V/$n.json"; fi; }
# How a program's file got into the page cache decides the size of its pages there, and that is worth 4% of the CPU time of a small page.
# So every browser's files are dropped and read again by the same reader before a run.
reread() { local d; sync; echo 1 | sudo tee /proc/sys/vm/drop_caches >/dev/null; for d in $(jq -r '.arms[]|select(.kind=="host")|.shell' "$1" | xargs -r -n1 dirname | sort -u) "$WORK/blood-browser"; do find "$d" -maxdepth 1 -type f -exec cat {} + > /dev/null; done; }
quiet() { local i; for i in $(seq 60); do awk '{exit !($1 < 1)}' /proc/loadavg && return; sleep 5; done; echo "BLOCKED: this machine is busy ($(cat /proc/loadavg))" >&2; exit 3; }
measure() {
    local mode="$1" out a lines=""; out="$(realpath -m "$2")"; shift 2; [ ! -e "$out/rows.jsonl" ] || { echo "BLOCKED: $out already holds a run" >&2; exit 2; }; mkdir -p "$out"
    while [ $# -gt 0 ] && [ "$1" != -- ]; do a="$(arm "$1")"; lines+="$a"$'\n'; shift; done; [ "${1:-}" != -- ] || shift
    printf '%s' "$lines" | jq -s --arg fcvm "$FCVM" --arg blood "$WORK/blood-browser" --arg repo "$WORK/repo" --arg sites "$SITES" --arg cg "$CGROUP" --argjson port 21000 --argjson mem "$MEM" '{arms:.,mem_mib:$mem,fcvm:$fcvm,blood:$blood,repo:$repo,sites:($sites|split(",")),first_port:$port,cgroup:$cg}' > "$out/arms.json"
    echo 'nameserver 127.0.0.2' > "$WORK/resolv.conf"; reread "$out/arms.json"; quiet
    # The replay's resolver in a mount namespace of its own; the harness inside the cgroup its browsers' cgroups are made in.
    sudo -E env "PATH=$PATH" "BB_LAB=$BB_LAB" unshare -m bash -c 'echo $$ > "$1/harness/cgroup.procs"; mount --bind "$2" /etc/resolv.conf && exec setpriv --reuid "$3" --regid "$4" --init-groups "${@:5}"' _ \
        "$CGROUP" "$WORK/resolv.conf" "$(id -u)" "$(id -g)" node "$HERE/min.mjs" "$mode" --arms "$out/arms.json" --out "$out" "$@"
}
start() {
    bash "$BB/run.sh" start; rm -f "$WORK"/cm-*.ok
    echo '+memory +cpu' | sudo tee /sys/fs/cgroup/cgroup.subtree_control >/dev/null; sudo mkdir -p $CGROUP/harness; echo '+memory +cpu' | sudo tee $CGROUP/cgroup.subtree_control >/dev/null
    sudo chown "$(id -u):$(id -g)" $CGROUP $CGROUP/cgroup.procs $CGROUP/harness $CGROUP/harness/cgroup.procs
    variant stock
}
cmd="${1:-}"; [ $# -gt 0 ] && shift
case "$cmd" in setup) bash "$BB/run.sh" setup;; start) start;; variant) variant "$@";; image) image "$(jq -r .dir "$V/$1.json")";; hold) mkdir -p "$WORK/log"; locked "$1" hold "$1";; drop) drop;; stop) drop; bash "$BB/run.sh" stop;;
    guard|clones|alone|stack|isolation|dump) measure "$cmd" "$@";; *) sed -n '2,13s/^# \{0,1\}//p' "$0"; exit 2;; esac
