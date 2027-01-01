#!/bin/bash
# Offline checks of the fleet image recipes. CI does not run them (a path under fleet/
# outside fleet/core runs only the renderer's host tests); run before changing a recipe:
#   bash fleet/ami/check.sh
set -uo pipefail
cd "$(dirname "$0")/../.." || exit 2
fail=0
no() { echo "FAIL: $*"; fail=1; }
scripts=(fleet/ami/*.sh fleet/ami/common/*.sh fleet/ami/host/*.sh fleet/ami/tile/*.sh fleet/ami/renders/*.sh fleet/tools/gpubox.sh fleet/tools/g-admission.sh fleet/tools/issue-cert.sh fleet/tools/viewer-acceptance.sh)
for f in "${scripts[@]}"; do bash -n "$f" || no "bash -n $f"; done
if command -v shellcheck >/dev/null; then
  shellcheck -S warning "${scripts[@]}" || no "shellcheck -S warning"
else
  no "shellcheck is not installed"
fi
python3 -m py_compile fleet/ami/common/cve-2026-98432-mitigation.py fleet/ami/renders/host-check.py fleet/ami/host/s3-cat.py fleet/ami/host/store-pack.py fleet/ami/tile/fetch-cert.py fleet/ami/tile/resident.py fleet/ami/tile/spot-notice.py || no "py_compile"
python3 -B fleet/ami/test_ip_options.py || no "fleet image IP-options guard tests"
python3 -B fleet/ami/test_pipeline.py || no "fleet image pipeline tests"
python3 -B fleet/ami/test_request.py || no "fleet image request tests"

# `build-ami.sh start` must clear the phase's markers before it launches the phase:
# `wait` reads <phase>.done / <phase>.failed, and a builder from a BASE_AMI (or a
# repeated phase) still holds the previous run's, which `wait` would report at once.
start=$(sed -n '/^start)/,/;;/p' fleet/ami/build-ami.sh)
# A command of its own (`;`), so it has run when the SSM command returns; joined with `&&`
# it would be part of the backgrounded list and race the next `wait`.
clear_at=$(grep -bo 'rm -f /var/lib/fleet-ami/\$4.done /var/lib/fleet-ami/\$4.failed;' <<<"$start" | head -1 | cut -d: -f1)
launch_at=$(grep -bo 'nohup setsid' <<<"$start" | head -1 | cut -d: -f1)
[ -n "$clear_at" ] && [ -n "$launch_at" ] && [ "$clear_at" -lt "$launch_at" ] ||
  no "build-ami.sh start does not clear <phase>.done and <phase>.failed before launching the phase"

# The tile's image phase must fail when the renderer never serves a ready frame: the
# health endpoint answers 200 whatever its state, so the check is jq -e on its body.
ready='.ready == true and .frame > 0'
jq -e "$ready" <<<'{"ready":false,"frame":0,"gpu":{}}' >/dev/null && no "readiness predicate accepts a renderer that is not ready"
jq -e "$ready" <<<'{"ready":true,"frame":12,"gpu":{}}' >/dev/null || no "readiness predicate refuses a ready renderer"
image=$(sed -n '/^image)/,/;;/p' fleet/ami/tile/build.sh)
grep -qF "| jq -e '$ready' >/dev/null || { echo \"renderer not ready after 300 s\"" <<<"$image" ||
  no "tile image phase does not fail when the renderer is not ready after the wait"
# Exercise the emitted projection: a failed GPU must retain its reason and startup
# counters in the private phase archive, without dumping unrelated health fields.
projection=$(sed -n "s/.*| jq -c '\([^']*\)'$/\1/p" <<<"$image")
failed_health='{"ready":false,"frame":0,"gpu":{},"error":"GPU init failed: cudaSetDevice(0): initialization error","startup_ms":{"gpu_ready":0,"first_frame_drawn":0,"first_frame_sent":0},"unrelated_sentinel":"omit"}'
diagnostic=$(jq -c "$projection" <<<"$failed_health") &&
  jq -e '.ready == false and .frame == 0 and .gpu == {} and
    .error == "GPU init failed: cudaSetDevice(0): initialization error" and
    .startup_ms == {gpu_ready:0,first_frame_drawn:0,first_frame_sent:0} and
    keys == ["error","frame","gpu","ready","startup_ms"]' <<<"$diagnostic" >/dev/null ||
  no "tile image health projection drops the GPU failure diagnostic or includes unrelated fields"

# gpubox passes its lease script to `aws ec2 run-instances --user-data` as the script
# itself: the CLI base64-encodes user data, so a pre-encoded script reaches cloud-init as
# base64 text and the lease timer is never installed (seen 2026-10-24: describing a
# test instance's userData and decoding it once gave base64 text back).
grep -qE 'ud=\$\(lease_userdata "\$lease"\)$' fleet/tools/gpubox.sh ||
  no "gpubox.sh must pass the lease script to --user-data unencoded"

# measure-boot.sh must not report a timing for a command that failed on the instance: its
# ssm() fails unless the invocation ended Success. Run its ssm() against a stub `A` whose
# invocation ended Failed.
ssm_def=$(sed -n '/^ssm() {/,/^}/p' fleet/ami/measure-boot.sh)
if [ -z "$ssm_def" ]; then
  no "measure-boot.sh has no ssm() to test"
elif (
  A() { case "$*" in *send-command*) echo cmd-1 ;; *"--query Status"*) echo Failed ;; *) echo "warm: ok=0" ;; esac; }
  export id=i-1234567890abcdef0  # read by the eval'd ssm()
  eval "$ssm_def"
  ssm "true" >/dev/null 2>&1
); then
  no "measure-boot.sh ssm() returns success for an invocation that ended Failed"
fi
# The host warm-up command runs on the instance under `sh` (AWS-RunShellScript; dash on
# Ubuntu, which has no pipefail) and must end with warm.sh's status. Run the command as the
# instance receives it, under dash, with a stub prlimit standing in for the warm-up.
raw=$(sed -n 's/^  ssm "\(.*G0=.*\)" ||$/\1/p' fleet/ami/measure-boot.sh)
stub=$(mktemp -d)
printf '#!/bin/sh\necho "warm: ok=$WARM_OK"\n[ "$WARM_OK" = 1 ]\n' > "$stub/prlimit"; chmod +x "$stub/prlimit"
if [ -z "$raw" ] || ! command -v dash >/dev/null; then
  no "measure-boot.sh host warm-up command not found, or no dash to run it"
else
  remote=""; eval "remote=\"$raw\""
  # fcvm logs its snapshot-cache line at info and only warnings by default.
  grep -qF 'RUST_LOG=fcvm=info bash -c' <<<"$remote" || no "measure-boot warm-up does not log fcvm's info lines"
  # Its files go to the scratch directory, not the instance's /tmp.
  remote=${remote//\/tmp\//$stub/}
  WARM_OK=1 PATH="$stub:$PATH" dash -c "$remote" >/dev/null 2>&1 || no "measure-boot warm-up command fails under dash for a good warm-up"
  WARM_OK=0 PATH="$stub:$PATH" dash -c "$remote" >/dev/null 2>&1 && no "measure-boot warm-up command succeeds under dash for a failed warm-up"
  # It prints fcvm's restored record whole, and hit or miss from fcvm's last
  # snapshot-cache line (a hit whose load fails logs a miss after it and boots cold).
  record='{"status":"restored","name":"warm","snapshot":"0123456789ab","vm_id":"vm-0","backend":"uffd","hypervisor":"firecracker","ack_ms":4157,"guest_phases":{"gpu_ms":3337.4,"total_ms":4100}}'
  hit='2026-10-24T00:00:00.000000Z  INFO fcvm: Pre-start snapshot hit! Restoring from cached snapshot snapshot_key=0123456789ab image=localhost/fcvm-renderer:fleet'
  miss='2026-10-24T00:00:01.000000Z  INFO fcvm: Snapshot miss, will create snapshot after image load snapshot_key=0123456789ab image=localhost/fcvm-renderer:fleet'
  report() { printf '%s\n' "$@" > "$stub/warm.log"; WARM_OK=1 PATH="$stub:$PATH" dash -c "$remote" 2>/dev/null; }
  out=$(report "$hit" '{"status":"starting"}' 'not json {' "$record")
  grep -qxF "$record" <<<"$out" || no "measure-boot host does not print the whole restored record"
  grep -qx 'snapshot: hit' <<<"$out" || no "measure-boot host does not report a snapshot hit"
  out=$(report "$hit" "$miss" "$record")
  grep -qx 'snapshot: miss' <<<"$out" || no "measure-boot host reports a hit whose restore fell back to a cold boot"
  out=$(report "$miss" "$record")
  grep -qx 'snapshot: miss' <<<"$out" || no "measure-boot host does not report a snapshot miss"
fi
rm -rf "$stub"
grep -qF '{ echo "host: the first GPU VM failed"; exit 1; }' fleet/ami/measure-boot.sh ||
  no "measure-boot.sh host does not stop when the warm-up fails"

# host/build.sh must check out $FCVM_COMMIT even when the builder's source tree (from a
# BASE_AMI) holds untracked files that commit tracks: on 2026-10-24 an untracked
# fleet/ami/ stopped the build with "untracked working tree files would be overwritten".
# Run build.sh's own checkout command in a scratch clone in that state.
checkout=$(sed -n 's/^  as_user "\(cd \$SRC && git fetch .*git checkout.*\)"$/\1/p' fleet/ami/host/build.sh)
gt=$(mktemp -d)
if [ -z "$checkout" ]; then
  no "host/build.sh has no source checkout command to test"
else
  (
    set -e
    g() { git -c user.email=check@example.invalid -c user.name=check -c init.defaultBranch=main "$@"; }
    g init -q "$gt/origin"; cd "$gt/origin"
    echo a > a; g add a; g commit -qm a; old=$(git rev-parse HEAD)
    mkdir -p fleet/ami; echo tracked > fleet/ami/warm.sh; g add fleet; g commit -qm b
    new=$(git rev-parse HEAD)
    g clone -q "$gt/origin" "$gt/src"; cd "$gt/src"; git checkout -q --detach "$old"
    mkdir -p fleet/ami; echo stray > fleet/ami/warm.sh; echo stray > leftover
    export SRC="$gt/src" FCVM_COMMIT="$new"  # read by the eval'd command
    c=""; eval "c=\"$checkout\""
    bash -c "$c" 2>&1 >/dev/null | sed "s/^/  checkout: /" >&2
    [ "$(git -C "$gt/src" rev-parse HEAD)" = "$new" ] && [ "$(cat "$gt/src/fleet/ami/warm.sh")" = tracked ] && [ ! -e "$gt/src/leftover" ]
  ) || no "host/build.sh's checkout does not reach FCVM_COMMIT cleanly over untracked files"
fi
rm -rf "$gt"

# The store unit writes the file the agent reads as --store-ready-file (the host's agent
# arguments, fleet/PROTOCOL.md "Running it"), with the boot times the agent reports. Nothing
# wrote it before, so every hello carried no store time.
agent_file=$(grep '^FLEET_AGENT_ARGS=' fleet/PROTOCOL.md | grep -o -- '--store-ready-file [^ ]*' | head -1 | cut -d' ' -f2)
store_file=$(sed -n 's/^READY=\${STORE_READY_FILE:-\([^}]*\)}$/\1/p' fleet/ami/host/store.sh)
[ -n "$agent_file" ] && [ "$agent_file" = "$store_file" ] ||
  no "store.sh writes '${store_file}', the agent reads --store-ready-file '${agent_file}'"
grep -q 'mv -f "$READY.tmp" "$READY"' fleet/ami/host/store.sh || no "store.sh does not replace the ready file by rename"
st=$(mktemp -d)
sed -n '/^printf .{"store_started_at"/,/> "\$READY.tmp"/p' fleet/ami/host/store.sh |
  sed "s|\$READY|$st/ready|; s|\$((t0 / 1000000))|1|; s|\$((t1 / 1000000))|2|; s|\"\$src\"|s3|" > "$st/w.sh"
bash "$st/w.sh" 2>/dev/null && jq -e '.store_started_at == 1 and .store_mounted_at == 2' "$st/ready.tmp" >/dev/null 2>&1 ||
  no "store.sh's ready file is not a JSON object of the store's times"
rm -rf "$st"
# The tile's boot path (certificate, TLS, renderer, first-frame log) must not wait for
# cloud-init's network stage: cloud-init.service is ordered before sysinit.target and
# network-online.target, so a unit with default dependencies (after sysinit.target), or one
# ordered after network-online.target or any cloud-init unit, starts only once that stage is
# done (about 8 s into a tile's first boot, issue #1257). The distribution's nginx.service is
# ordered after network-online.target, so the tile must run fcvm-fleet-nginx.service instead.
late='network-online.target|sysinit.target|basic.target|multi-user.target|cloud-[a-z-]*\.(service|target)|nginx\.service'
for u in fcvm-fleet-tls fcvm-fleet-renderer fcvm-fleet-nginx fcvm-fleet-first-frame fcvm-fleet-spot-notice; do
  f=fleet/ami/tile/$u.service
  [ -f "$f" ] || { no "$f is missing"; continue; }
  unit=$(sed -n '/^\[Unit\]/,/^\[/p' "$f")
  grep -qx 'DefaultDependencies=no' <<<"$unit" ||
    no "$u.service has default dependencies, so it starts after sysinit.target and cloud-init's network stage"
  bad=$(grep -E '^(After|Requires|Wants|BindsTo|Requisite)=' <<<"$unit" | grep -oE "(^|[= ])($late)" | tr -d '= ' | sort -u | paste -sd' ')
  [ -z "$bad" ] || no "$u.service waits for $bad, which waits for cloud-init's network stage"
done
enable=$(grep -E '^ *systemctl enable ' fleet/ami/tile/build.sh)
grep -qw 'fcvm-fleet-nginx.service' <<<"$enable" || no "tile/build.sh does not enable fcvm-fleet-nginx.service"
grep -qE '(^| )nginx\.service' <<<"$enable" && no "tile/build.sh enables the distribution's nginx.service, which waits for network-online.target"

# The tile's scene token (fleet/PROTOCOL.md, "Access"): fetch-cert.py writes the secret's
# scene_token to its own directory, mode 0600, and fails on a secret without one; the
# renderer's unit mounts that directory, not the key's, and names the file.
ct=$(mktemp -d)
mkdir -p "$ct/boto3"
cat > "$ct/boto3/__init__.py" <<'PY'
import json, os
class _C:
    def get_secret_value(self, SecretId):
        return {"SecretString": os.environ["FAKE_SECRET"]}
def client(*a, **k):
    return _C()
PY
run_fetch() { FAKE_SECRET=$1 PYTHONPATH="$ct" FLEET_TLS_DIR="$ct/tls" FLEET_SCENE_DIR="$ct/scene" python3 -I -c 'import runpy, sys; sys.path.insert(0, sys.argv[1]); runpy.run_path(sys.argv[2], run_name="__main__")' "$ct" fleet/ami/tile/fetch-cert.py 2>/dev/null; }
run_fetch '{"cert":"C","key":"K","scene_token":"s-1"}' && [ "$(cat "$ct/scene/token" 2>/dev/null)" = s-1 ] &&
  [ "$(stat -c %a "$ct/scene/token")" = 600 ] && [ "$(cat "$ct/tls/key.pem")" = K ] ||
  no "fetch-cert.py does not write the scene token beside the certificate"
rm -rf "$ct/scene"
run_fetch '{"cert":"C","key":"K"}' && no "fetch-cert.py succeeds on a secret without a scene token"
rm -rf "$ct"
unit=fleet/ami/tile/fcvm-fleet-renderer.service
grep -q -- '-v /etc/fcvm-fleet/scene:/run/fleet-scene:ro -e SCENE_TOKEN_FILE=/run/fleet-scene/token' "$unit" ||
  no "the renderer unit does not give the renderer its scene token"
grep -q '/etc/fcvm-fleet/tls' <<<"$(grep '^ExecStart=' "$unit")" && no "the renderer unit mounts the certificate's key"

# The tile's spot interruption notice (#3189): spot-notice.py asks IMDSv2 until there is one, then
# writes the file the renderer's unit mounts read-only and names. The fake answers 404 twice.
grep -qw 'fcvm-fleet-spot-notice.service' <<<"$enable" || no "tile/build.sh does not enable fcvm-fleet-spot-notice.service"
grep -q -- '-v /run/fcvm-fleet-spot:/run/fleet-spot:ro -e SPOT_NOTICE_FILE=/run/fleet-spot/notice' "$unit" ||
  no "the renderer unit does not give the renderer the spot notice"
sn=$(mktemp -d)
timeout 60 python3 -I - fleet/ami/tile/spot-notice.py "$sn/notice" <<'PY' || no "spot-notice.py does not write EC2's notice, or writes one before there is any"
import http.server, os, subprocess, sys, threading
script, path = sys.argv[1:]
asked = []
class Metadata(http.server.BaseHTTPRequestHandler):
    def answer(self, status, body=b""):
        self.send_response(status); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
    def do_PUT(self):
        self.answer(200 if self.path == "/latest/api/token" else 404, b"t-1")
    def do_GET(self):
        if self.path != "/latest/meta-data/spot/instance-action" or self.headers["X-aws-ec2-metadata-token"] != "t-1":
            return self.answer(401)
        asked.append(os.path.exists(path))
        self.answer(404) if len(asked) < 3 else self.answer(200, b'{"action": "stop", "time": "2026-12-29T15:47:00Z"}')
    def log_message(self, *a): pass
server = http.server.HTTPServer(("127.0.0.1", 0), Metadata)
threading.Thread(target=server.serve_forever, daemon=True).start()
subprocess.run([sys.executable, "-I", script], check=True, timeout=50, stderr=subprocess.DEVNULL,
               env={"SPOT_METADATA_URL": f"http://127.0.0.1:{server.server_port}", "SPOT_NOTICE_FILE": path, "SPOT_POLL_SECONDS": "0.01"})
assert asked == [False] * 3 and '"stop"' in open(path).read()
PY
rm -rf "$sn"

# issue-cert.sh keeps the secret's scene token, and stores nothing when it cannot read the
# secret (a certificate without the token would leave every renderer refusing scenes). Fakes
# of aws and lego on PATH; openssl makes the certificate lego would.
ic=$(mktemp -d)
mkdir -p "$ic/bin"
cat > "$ic/bin/lego" <<'SH'
#!/bin/bash
while [ $# -gt 0 ]; do [ "$1" = --path ] && p=$2; shift; done
mkdir -p "$p/certificates"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 30 -subj /CN=example.test \
  -addext "subjectAltName=DNS:*.example.test,DNS:example.test" \
  -keyout "$p/certificates/_.example.test.key" -out "$p/certificates/_.example.test.crt" 2>/dev/null
SH
cat > "$ic/bin/aws" <<'SH'
#!/bin/bash
case "$*" in
  *cloudflare-dns-token*) echo token ;;
  *get-secret-value*) case "$FAKE_READ" in ok) echo '{"cert":"old","key":"old","scene_token":"s-keep"}' ;; missing) echo "An error occurred (ResourceNotFoundException)" >&2; exit 254 ;; *) echo "An error occurred (AccessDeniedException)" >&2; exit 254 ;; esac ;;
  *put-secret-value*) for a in "$@"; do case "$a" in file://*) cp "${a#file://}" "$FAKE_OUT" ;; esac; done; echo v-1 ;;
esac
SH
chmod +x "$ic/bin/lego" "$ic/bin/aws"
issue() { FAKE_READ=$1 FAKE_OUT="$ic/stored.json" PATH="$ic/bin:$PATH" ZONE=example.test bash fleet/tools/issue-cert.sh >/dev/null 2>&1; }
issue ok && [ "$(jq -r .scene_token "$ic/stored.json" 2>/dev/null)" = s-keep ] ||
  no "issue-cert.sh does not keep the secret's scene token"
rm -f "$ic/stored.json"
issue denied && no "issue-cert.sh stores a certificate when it cannot read the secret"
[ -e "$ic/stored.json" ] && no "issue-cert.sh stored a certificate without reading the secret"
issue missing && [ "$(jq -r 'has("scene_token")' "$ic/stored.json" 2>/dev/null)" = false ] ||
  no "issue-cert.sh does not store a first certificate"
rm -rf "$ic"

# store-pack.py packs the store into parts and store.sh restores them all at once, each
# part decompressed and extracted while the others are (one zstd stream decompresses on one
# core), then the directories, then the staging copy. Both ways (staged and direct) the
# restore must give the tree one tar of the store gives: names, types, modes, owners,
# mtimes (directories' too, and to the nanosecond: fcvm's cached image digests in
# version-cache/ are valid for the image's exact mtime, so a whole-second mtime makes a host
# hash its images again, #1219), hard links, holes, bytes. The fetch below holds every part
# until all of them have been asked for, so a restore that takes the parts one by one fails.
fx=$(mktemp -d)
# Each step ends in `|| exit 1`: `set -e` does nothing in a subshell that is part of `||`.
(
  mkdir -p "$fx/src/d/e" "$fx/src/vm-disks/x" "$fx/src/f" || exit 1
  printf 'one' > "$fx/src/d/a" && ln "$fx/src/d/a" "$fx/src/d/e/a-link" && ln -s ../a "$fx/src/d/e/sym" || exit 1
  ln -s d/e "$fx/src/dir-link" && printf 'x' > "$fx/src/vm-disks/x/disk" && printf 'l' > "$fx/src/f/k.lock" || exit 1
  for i in 1 2 3 4 5 6; do head -c $((i * 4096)) /dev/urandom > "$fx/src/f/file$i" || exit 1; done
  # Hard links of equal size: split across parts, a name's link would become a copy.
  for i in 1 2 3 4; do printf 'h%s' "$i" > "$fx/src/f/h$i" && ln "$fx/src/f/h$i" "$fx/src/f/h$i-link" || exit 1; done
  truncate -s 64M "$fx/src/d/sparse" || exit 1
  printf 'tail' | dd of="$fx/src/d/sparse" bs=1 seek=$((32 << 20)) conv=notrunc status=none || exit 1
  # A file with more data than --split-mib 1: cut into pieces that land in several parts,
  # with its own mode and a time to the nanosecond. Its 1 MiB hole is inside a run (it
  # travels as zeros and comes back a hole); its 10 MiB hole is between runs.
  truncate -s 16M "$fx/src/d/big" || exit 1
  for at in 0 2 13 14; do
    head -c $((1 << 20)) /dev/urandom | dd of="$fx/src/d/big" bs=1M seek=$at conv=notrunc status=none || exit 1
  done
  chmod 0640 "$fx/src/d/big" && touch -d '2026-01-04 05:06:07.987654321' "$fx/src/d/big" || exit 1
  # Split too, with an mtime of fewer than ten digits of nanoseconds (0.1 s after the epoch).
  head -c $((2 << 20)) /dev/urandom > "$fx/src/d/old" && touch -d @0.1 "$fx/src/d/old" || exit 1
  # Large, with a carriage return in its name: archived whole (the list of pieces is line based).
  head -c $((2 << 20)) /dev/urandom > "$fx/src/d/cr$(printf '\r')name" || exit 1
  chmod 0750 "$fx/src/d/e" && touch -d '2026-01-02 03:04:05.123456789' "$fx/src/d/a" || exit 1
  # A directory that holds a file (so a part creates it) and an empty directory (which only
  # the directory pass creates): its mtime must survive the empty one being made in it.
  mkdir -p "$fx/src/g/empty" && printf 'g' > "$fx/src/g/file" || exit 1
  touch -d '2026-01-03 00:00:00' "$fx/src/d" "$fx/src/d/e" "$fx/src/f" "$fx/src/g/empty" "$fx/src/g" "$fx/src" || exit 1
  ex=(--exclude=./vm-disks --exclude='./*.lock')
  tar -c --sparse --numeric-owner --format=posix "${ex[@]}" -C "$fx/src" . > "$fx/one.tar" || exit 1
  mkdir "$fx/one" && tar -x --sparse --same-owner --numeric-owner -C "$fx/one" < "$fx/one.tar" || exit 1
  python3 fleet/ami/host/store-pack.py "$fx/src" "$fx/pack" 3 --split-mib 1 "${ex[@]}" > "$fx/pack.out" || exit 1
  grep -qx 'store-pack: 2 files split into 7 pieces of at most 1 MiB' "$fx/pack.out" || exit 1
  # The pieces are spread: at least two parts hold one.
  [ "$(grep -cE '^store-pack: part-[0-9]+: .* [1-9][0-9]* pieces' "$fx/pack.out")" -ge 2 ] || exit 1
  mapfile -t parts < "$fx/pack/parts"
  [ "${#parts[@]}" = 3 ] || exit 1
  fns=$(sed -n '/^# --- restore functions/,/^# --- end of restore functions/p' fleet/ami/host/store.sh)
  [ -n "$fns" ] || exit 1
  for mode in direct staged; do
    M="$fx/$mode"; mkdir "$M" "$fx/seen-$mode" || exit 1; stage=""
    if [ "$mode" = staged ]; then stage=$(mktemp -d) || exit 1; fi
    fetch() {
      if [ "$1" != dirs ]; then
        touch "$fx/seen-$mode/$1"
        for _ in $(seq 100); do
          [ "$(find "$fx/seen-$mode" -type f | wc -l)" -ge "${#parts[@]}" ] && break
          sleep 0.1
        done
        [ "$(find "$fx/seen-$mode" -type f | wc -l)" -ge "${#parts[@]}" ] || return 1
      fi
      cat "$fx/pack/$1.tar.zst"
    }
    eval "$fns"
    restore fetch "${parts[@]}" || exit 1
    if [ -n "$stage" ]; then rm -rf "$stage"; fi
  done
  tree() { (cd "$1" && find . -printf '%p %y %m %U %G %T@ %n %s %l\n' | sort && find . -type f -exec sha256sum {} + | sort -k2); }
  for mode in direct staged; do
    [ "$(stat -c %y "$fx/$mode/d/a")" = "$(stat -c %y "$fx/src/d/a")" ] || { touch "$fx/mtime-lost"; exit 1; }
    diff <(tree "$fx/one") <(tree "$fx/$mode") >&2 || exit 1
    [ "$(stat -c %h "$fx/$mode/d/a")" = 2 ] || exit 1
    # The hole stays a hole: far fewer blocks than the 64 MiB the file spans.
    [ "$(stat -c %b "$fx/$mode/d/sparse")" -lt 1024 ] || exit 1
    [ "$(stat -c %b "$fx/$mode/d/big")" -le $(( (4 << 20) / 512 + 64 )) ] || exit 1
    [ "$(stat -c %y "$fx/$mode/d/big")" = "$(stat -c %y "$fx/src/d/big")" ] || { touch "$fx/mtime-lost"; exit 1; }
    [ "$(stat -c %y "$fx/$mode/d/old")" = "$(stat -c %y "$fx/src/d/old")" ] || { touch "$fx/mtime-lost"; exit 1; }
  done
) 2>/dev/null || no "store.sh does not restore store-pack.py's parts at once into the tree one tar gives"
[ -e "$fx/mtime-lost" ] && no "the store parts drop the fraction of a modification time"
# A data map that cannot be read (SEEK_DATA failing with anything but ENXIO) fails the pack;
# taken as the end of the data, a split file would come back all zeros.
python3 - "$fx" <<'PY' 2>/dev/null || no "store-pack.py takes a failed SEEK_DATA as the end of a file's data"
import errno, importlib.util, os, sys
spec = importlib.util.spec_from_file_location("store_pack", "fleet/ami/host/store-pack.py")
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
path = os.path.join(sys.argv[1], "src", "d", "big")
real = os.lseek
def failing(fd, off, how):
    if how == os.SEEK_DATA:
        raise OSError(errno.EIO, "I/O error")
    return real(fd, off, how)
m.os.lseek = failing
try:
    m.extents(path)
except OSError as e:
    sys.exit(0 if e.errno == errno.EIO else 1)
sys.exit(1)
PY
rm -rf "$fx"

# The store starts with networkd (store.sh waits for S3's name) and waits for nothing else of
# the boot: with default dependencies
# it waited for sysinit.target and basic.target, so for cloud-init's network stage (2.1 s of
# a cold g4dn.metal boot), and multi-user.target, so cloud-final, waited for the store.
su=fleet/ami/host/fcvm-fleet-store.service
after=$(sed -n 's/^After=//p' "$su" | tr ' ' '\n')
grep -qx 'DefaultDependencies=no' "$su" &&
  grep -qx 'systemd-networkd.service' <<<"$after" && grep -qx 'nss-lookup.target' <<<"$after" &&
  grep -qx 'local-fs.target' <<<"$after" && ! grep -qE '^(cloud-init|sysinit|basic|network-online|systemd-networkd-wait-online)' <<<"$after" &&
  grep -qx 'Conflicts=shutdown.target' "$su" && grep -qx 'Before=shutdown.target' "$su" ||
  no "fcvm-fleet-store.service must order itself after networkd, not after the host is online (DefaultDependencies=no)"
# The agent is enabled in the image, so a host whose boot wrote agent.env starts it as soon
# as the store is restored, without waiting for the user data's `systemctl start`.
sed -n '/^prep)/,/;;/p' fleet/ami/host/build.sh | grep -qE '^  systemctl reenable fcvm-fleet-agent\.service$' ||
  no "host/build.sh prep does not enable fcvm-fleet-agent.service"
# The boot's prefetch starts from init= (host/boot-init.c): the host boots without an
# initramfs, so that is the first program the kernel runs from the root. The kernel panics when
# init= cannot run: prep builds both static binaries before the boot line names boot-init.
prep=$(sed -n '/^prep)/,/;;/p' fleet/ami/host/build.sh)
gi=$(grep -n 'gcc .*-static .*-o /usr/local/lib/fcvm-fleet/boot-init .*boot-init\.c' <<<"$prep" | head -1 | cut -d: -f1)
gp=$(grep -n 'gcc .*-static .*-o /usr/local/lib/fcvm-fleet/prefetch .*prefetch\.c' <<<"$prep" | head -1 | cut -d: -f1)
gc=$(grep -n "init=/usr/local/lib/fcvm-fleet/boot-init\"' > /etc/default/grub.d/" <<<"$prep" | head -1 | cut -d: -f1)
gu=$(grep -n '^  update-grub$' <<<"$prep" | head -1 | cut -d: -f1)
[ -n "$gi" ] && [ -n "$gp" ] && [ -n "$gc" ] && [ -n "$gu" ] && [ "$gi" -lt "$gc" ] && [ "$gp" -lt "$gc" ] && [ "$gc" -lt "$gu" ] ||
  no "host/build.sh prep must build boot-init and prefetch before the boot line names init=/usr/local/lib/fcvm-fleet/boot-init"
grep -qF 'rm -f /etc/fcvm-fleet/boot-prefetch.list' <<<"$prep" ||
  no "host/build.sh prep must remove the boot list, so the boot after it reads on its own"
# warm-root.sh lists the prefetch from a launch that restores the snapshot (what a woken
# host's slots run), not from the first launch, which also boots and exports the image.
wr=fleet/ami/host/warm-root.sh
first=$(grep -n '^launch ||' "$wr" | head -1 | cut -d: -f1)
traced=$(grep -n '^launch trace ||' "$wr" | head -1 | cut -d: -f1)
# fcvm logs the hit at info and its default filter is warn: the launches set RUST_LOG.
# A hit is logged before the load, and a failed load falls back to a cold boot: the traced
# launch's own log must hold the hit and no miss.
[ -n "$first" ] && [ -n "$traced" ] && [ "$first" -lt "$traced" ] &&
  grep -qF "grep -q 'Pre-start snapshot hit' \"\$LOG.trace\" && ! grep -q 'Snapshot miss' \"\$LOG.trace\"" "$wr" &&
  grep -qE 'RUST_LOG=[^ ]*info[^ ]* +"\$\{trace\[@\]\}"|RUST_LOG=info' "$wr" ||
  no "warm-root.sh must list the prefetch from a second, traced launch that hits the first one's snapshot"
# boot-init.c compiles statically, and execs /sbin/init whatever happens to the prefetch.
bi=$(mktemp -d)
if gcc -O2 -Wall -Wextra -Werror -static -o "$bi/boot-init" fleet/ami/host/boot-init.c 2>"$bi/gcc.log"; then
  grep -qF '#define INIT "/sbin/init"' fleet/ami/host/boot-init.c || no "boot-init.c does not exec /sbin/init"
else
  no "boot-init.c does not compile statically: $(cat "$bi/gcc.log")"
fi
rm -rf "$bi"

# The tile reads its first boot's root volume pieces early (issue: a tile launched from the
# AMI spent 35 s in systemd-modules-load and 14 s starting the container, each block fetched
# from S3 on its first read, 2026-10-27). The unit must run in the first transaction, beside
# the units that need the pieces: ordered after nothing (a unit ordered after anything, or
# after sysinit.target by default dependencies, starts after cloud-init's network stage or
# the modules load it was meant to precede), and nothing waits for it (a hint).
tu=fleet/ami/tile/fcvm-fleet-prefetch.service
unit=$(sed -n '/^\[Unit\]/,/^\[/p' "$tu")
grep -qx 'DefaultDependencies=no' <<<"$unit" && ! grep -qE '^(After|Requires|Wants|BindsTo|Requisite|PartOf)=' <<<"$unit" ||
  no "fcvm-fleet-prefetch.service (tile) must have DefaultDependencies=no and be ordered after nothing, to run beside systemd-modules-load"
grep -qx 'WantedBy=sysinit.target' "$tu" || no "fcvm-fleet-prefetch.service (tile) must be wanted by sysinit.target, in the first transaction"
grep -qx 'ConditionPathExists=/etc/fcvm-fleet/prefetch.list' "$tu" || no "fcvm-fleet-prefetch.service (tile) must be conditioned on its list"
grep -qE '^ExecStart=/usr/local/lib/fcvm-fleet/prefetch /etc/fcvm-fleet/prefetch\.list( |$)' "$tu" ||
  no "fcvm-fleet-prefetch.service (tile) must run the static prefetch binary on /etc/fcvm-fleet/prefetch.list"
grep -lE 'fcvm-fleet-prefetch' fleet/ami/tile/*.service | grep -qv 'fcvm-fleet-prefetch.service' &&
  no "a tile unit refers to fcvm-fleet-prefetch.service: nothing may wait for the prefetch"
grep -qE '^ *systemctl enable .*fcvm-fleet-prefetch\.service' fleet/ami/tile/build.sh || no "tile/build.sh does not enable fcvm-fleet-prefetch.service"
grep -qE 'gcc .*-static .*-o /usr/local/lib/fcvm-fleet/prefetch .*prefetch\.c' fleet/ami/tile/build.sh ||
  no "tile/build.sh does not build the static prefetch binary"
# The renderer must wait for the device node the CDI spec lists before podman starts it.
rn=$(grep -n 'nvidia-uvm-tools' fleet/ami/tile/fcvm-fleet-renderer.service | grep ExecStartPre | head -1 | cut -d: -f1)
rs=$(grep -n '^ExecStart=/usr/bin/podman' fleet/ami/tile/fcvm-fleet-renderer.service | head -1 | cut -d: -f1)
[ -n "$rn" ] && [ -n "$rs" ] && [ "$rn" -lt "$rs" ] ||
  no "fcvm-fleet-renderer.service does not wait for /dev/nvidia-uvm-tools before starting the container"
# bake refuses an image without a list unless the first image of a lineage says so; trace
# refuses a boot that already prefetched (its page cache would keep every old piece).
# nvidia-persistenced runs as soon as the driver's modules are inserted, and its first
# nvidia-modprobe failed on every boot (2026-11-02, the e32ad48d and 38d63412 tile images:
# exit 1 6 ms after systemd-modules-load finished, before the kernel module had initialised).
# Nothing started it again until the renderer's start had waited 10 s for /dev/nvidia-uvm-tools
# and failed, which cost a cold tile 13 s. It retries on its own, and it is a unit file that a
# revision (`build.sh units`) installs too.
pu=fleet/ami/tile/nvidia-persistenced.service
[ -f "$pu" ] || no "the tile's nvidia-persistenced.service is not a unit file that install_units installs"
grep -qx 'Restart=on-failure' "$pu" 2>/dev/null || no "nvidia-persistenced.service (tile) must retry a failed start (Restart=on-failure)"
grep -qE '^RestartSec=[0-9.]+(ms)?$' "$pu" 2>/dev/null || no "nvidia-persistenced.service (tile) must name its retry delay"
grep -q 'cat > /etc/systemd/system/nvidia-persistenced.service' fleet/ami/tile/build.sh &&
  no "tile/build.sh writes its own nvidia-persistenced.service, which a revision would not install"
# The tile's GPU runs a busy kernel at its maximum clock, not a T4's 585 MHz default
# (fleet/renderer/README.md, "GPU clocks"); the VM's agent does the same (fc-agent/src/gpu.rs).
grep -qF "ExecStartPost=-/bin/sh -c 'nvidia-smi --query-gpu=index,clocks.max.memory,clocks.max.graphics --format=csv,noheader,nounits | while IFS=\", \" read -r i m g; do nvidia-smi -i \"\$i\" -ac \"\$m,\$g\"; done'" "$pu" ||
  no "nvidia-persistenced.service (tile) does not set the GPU's application clocks to its maximum"
bake=$(sed -n '/^bake)/,/;;/p' fleet/ami/tile/build.sh)
grep -qF '[ ! -s /etc/fcvm-fleet/prefetch.list ] && [ "${NO_PREFETCH_LIST:-}" != 1 ]' <<<"$bake" ||
  no "tile/build.sh bake does not refuse an image without a prefetch list"
trace=$(sed -n '/^trace)/,/;;/p' fleet/ami/tile/build.sh)
grep -qF '[ ! -e /run/fcvm-fleet-prefetched ]' <<<"$trace" &&
  grep -qF "ExecStartPost=/bin/sh -c ': > /run/fcvm-fleet-prefetched'" fleet/ami/tile/fcvm-fleet-prefetch.service &&
  ! grep -q 'ActiveEnterTimestampMonotonic' <<<"$trace" &&
  grep -qF '/resident.py" /etc/fcvm-fleet/prefetch.list' <<<"$trace" ||
  no "tile/build.sh trace does not list a boot that did not prefetch with resident.py"
# prefetch.c reads exactly the listed pieces (a piece longer than the chunk in several reads,
# a missing file skipped and counted), under the root prefix it is given.
pt=$(mktemp -d)
if gcc -O2 -Wall -Wextra -Werror -static -pthread -o "$pt/prefetch" fleet/ami/tile/prefetch.c 2>"$pt/gcc.log"; then
  mkdir -p "$pt/root/d"
  head -c $((2 * 1048576 + 1)) /dev/zero > "$pt/root/d/a"
  printf '/d/a\t0\t%s\n/d/a\t1048576\t5\n/d/missing\t0\t7\n' $((2 * 1048576 + 1)) > "$pt/list"
  out=$("$pt/prefetch" "$pt/list" 3 1048576 "$pt/root" 2>&1)
  # 2 MiB + 1 byte in 3 pieces, then 5 bytes more of the same file, then a file that is not there.
  grep -qF "read $((2 * 1048576 + 1 + 5)) of $((2 * 1048576 + 1 + 5 + 7)) listed bytes" <<<"$out" && grep -qF 'in 5 pieces' <<<"$out" && grep -qF '(1 files not opened)' <<<"$out" ||
    no "prefetch.c did not read the listed pieces: $out"
  [ "$("$pt/prefetch" "$pt/none" 2>&1 | head -1)" = "fcvm-fleet-prefetch: no $pt/none" ] || no "prefetch.c does not skip a missing list"
else
  no "prefetch.c does not compile statically: $(cat "$pt/gcc.log")"
fi
rm -rf "$pt"
# resident.py lists the pages of a file that the page cache holds, as merged byte ranges, and
# leaves out a file a boot wrote (modified after the boot began) and the paths it is told to skip.
# /var/tmp is disk backed; a tmpfs keeps every page, so nothing would be dropped.
rd=$(mktemp -d -p /var/tmp)
python3 - "$rd" <<'PY' || no "resident.py fixture setup failed"
import os, sys
d = sys.argv[1]
os.makedirs(d + "/skipme")
os.makedirs(d + "/usr/lib/modules/k")
for name, in_cache in (("old", True), ("skipme/old", True), ("new", True), ("usr/lib/modules/k/m.ko", True)):
    p = f"{d}/{name}"
    with open(p, "wb") as f:
        f.write(os.urandom(10 * 4096))
    os.sync()
    fd = os.open(p, os.O_RDONLY)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    os.pread(fd, 4096, 3 * 4096)      # page 3
    os.pread(fd, 4096, 7 * 4096)      # page 7
    os.pread(fd, 4096, 8 * 4096)      # page 8, adjacent to 7
    os.close(fd)
    if name != "new":
        os.utime(p, (1577836800, 1577836800))   # long before this boot
PY
python3 fleet/ami/tile/resident.py "$rd/list" "$rd" /skipme/ 2>/dev/null
# Pages 3, 7 and 8 are read, and a read may bring neighbours in with it (readahead): the
# ranges must hold those pages, be merged, and name only the old file outside the skip.
python3 - "$rd/list" <<'PY' || no "resident.py did not list the pages a read left in the cache for the old file only: $(cat "$rd/list")"
import sys
rows = [l.rstrip("\n").split("\t") for l in open(sys.argv[1])]
assert rows and {r[0] for r in rows} == {"/old", "/usr/lib/modules/k/m.ko"}, rows
# the modules, which a boot waits for first, lead the list; the pieces of a file follow in order
assert rows[0][0] == "/usr/lib/modules/k/m.ko" and rows[-1][0] == "/old", rows
cover = set()
for _, off, ln in (r for r in rows if r[0] == "/old"):
    off, ln = int(off), int(ln)
    assert off % 4096 == 0 and ln % 4096 == 0 and ln > 0
    cover.update(range(off // 4096, (off + ln) // 4096))
assert {3, 7, 8} <= cover, rows
ends = sorted((int(o), int(o) + int(l)) for n, o, l in rows if n == "/old")
assert all(a[1] < b[0] for a, b in zip(ends, ends[1:])), "ranges not merged"
PY
rm -rf "$rd"

# The host bake must leave /tmp and /var/tmp empty: every boot empties /tmp before the
# store starts, on a root volume read from S3 block by block, and a kernel build tree left
# there cost 40.7 s of every boot (issue 1437). The step runs after everything else in the
# bake, right before the final sync.
bake=$(sed -n '/^bake)/,/^  ;;/p' fleet/ami/host/build.sh)
empty_at=$(grep -n '^  find /tmp /var/tmp -mindepth 1 -delete$' <<<"$bake" | head -1 | cut -d: -f1)
sync_at=$(grep -n '^  sync$' <<<"$bake" | tail -1 | cut -d: -f1)
[ -n "$empty_at" ] && [ -n "$sync_at" ] && [ $((sync_at - empty_at)) = 1 ] ||
  no "host bake does not empty /tmp and /var/tmp right before its final sync"

[ "$fail" = 0 ] && echo "fleet/ami checks: ok"
exit "$fail"
