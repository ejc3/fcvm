#!/bin/bash
# rr.sh <run-id>: the pages-mode renders campaign again on fcvm's 7.3.8 host kernel (ejc3/fcvm#2506), on #2506's kernel
# commits rebased onto main with #2531 (payload/source-rev names the commit, payload/campaign-id the campaign): one boot of
# one m8gd.metal-24xl, the recorded campaign's 17 regimes with its arguments, in its order, a measured quiet minute
# before each. Nothing else runs on the box. Launch with `kvm-96 --local-nvme --min-memory 384`. Stage 1 installs
# the host kernel #2506's head builds (make install-host-kernel), writes renders.conf's RENDERS_BOOT_PARAMS to
# GRUB as fleet/ami/renders/build.sh prep does, and reboots; a boot unit starts this script again for stage 2.
# Adapted from the driver of the renders-20261128 campaign.
RUN=$1; W=/mnt/work/rr-$RUN; P=$W/payload; L=$W/logs; mkdir -p "$L"; cd "$W"
SOURCE=$(cat "$P/source-rev")
exec >> "$L/job.log" 2>&1
set -x
date -u; uname -r; cat /proc/cmdline
export DEBIAN_FRONTEND=noninteractive
# The image mounts the instance NVMe during its first boot, which can end after ssh answers: wait for the
# mount itself, up to five minutes, and say what was there if it never comes.
for i in $(seq 1 300); do mountpoint -q /mnt/nvme && break; sleep 1; done
mountpoint -q /mnt/nvme || { echo "STEP-FAILED no /mnt/nvme after 300 s (launch with --local-nvme): $(lsblk -dno NAME,SIZE,MODEL | tr '\n' ';')"; echo "JOB-END-R $(date -u)"; exit 1; }
echo "/mnt/nvme mounted after $i s"
BIG=/mnt/nvme/rr-$RUN; sudo mkdir -p "$BIG" && sudo chown "$USER:$USER" "$BIG"
store() { # the btrfs store: a loop file on the NVMe, made once, mounted at every boot
  mountpoint -q /mnt/fcvm-btrfs && return 0
  sudo mkdir -p /mnt/fcvm-btrfs
  [ -f "$BIG/fcvm-btrfs.img" ] || { sudo truncate -s 600G "$BIG/fcvm-btrfs.img" && sudo mkfs.btrfs -q -f "$BIG/fcvm-btrfs.img"; }
  sudo mount -o loop "$BIG/fcvm-btrfs.img" /mnt/fcvm-btrfs && sudo chown "$USER:$USER" /mnt/fcvm-btrfs
}
host() { # host settings that do not survive a reboot or a fresh root
  sudo tee /etc/sysctl.d/99-fcvm.conf >/dev/null <<'SYSCTL'
kernel.unprivileged_userns_clone=1
kernel.apparmor_restrict_unprivileged_userns=0
net.ipv6.conf.all.forwarding=1
SYSCTL
  sudo sysctl -q -p /etc/sysctl.d/99-fcvm.conf
  grep -Eq '^[[:space:]]*user_allow_other[[:space:]]*$' /etc/fuse.conf || echo user_allow_other | sudo tee -a /etc/fuse.conf
  [ -e /dev/userfaultfd ] || sudo mknod /dev/userfaultfd c 10 126
  sudo chmod 666 /dev/userfaultfd /dev/kvm; sudo sysctl -q -w vm.unprivileged_userfaultfd=1
  cat /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages  # the pool is this queue's own 34000; never shrunk here
  ip -6 -o addr show | awk '{print $2, "scope", $6}' | sort | uniq -c
}
N=$(grep -a -c -E "^(STEP-OK|STEP-FAILED) " "$L/job.log")
step() {
  if [ -e "$L/RECLAIM" ]; then echo "JOB-STOPPED before $1: spot interruption notice ($(head -c 200 "$L/RECLAIM" | tr '\n' ' '))"; sync; exit 0; fi
  N=$((N+1)); local name=$1; shift; local rc=0
  echo "=== STEP $N $name: $* ($(date -u +%T))"
  bash -c ". $HOME/.cargo/env; $*" > "$L/$(printf %02d $N)-$name.log" 2>&1 < /dev/null || rc=$?
  if [ $rc -eq 0 ]; then echo "STEP-OK $N $name ($(date -u +%T))"; else echo "STEP-FAILED $N $name rc=$rc ($(date -u +%T))"; fi
  cat /proc/loadavg; df -h /mnt/fcvm-btrfs | tail -1
  # On the work volume as the step ends: its marker (the queue's state), and the per-test logs it left.
  mkdir -p "$W/done" "$W/test-logs"; echo "rc=$rc $(date -u +%F_%T) $(uname -r)" > "$W/done/$name"
  if [ -n "$(sudo ls -A /tmp/fcvm-test-logs 2>/dev/null)" ]; then
    sudo tar -C /tmp -czf "$W/test-logs/$name.tgz" fcvm-test-logs 2>/dev/null && sudo find /tmp/fcvm-test-logs -mindepth 1 -delete
  fi
  return $rc
}
# No interruption poller here: the box is on-demand, and nothing but the campaign runs on it.
# A step whose result an earlier boot of this slot left on the work volume is not run again.
stepr() { if [ -e "$W/done/$1" ]; then echo "STEP-SKIPPED $1: $(cat "$W/done/$1")"; return 0; fi; step "$@"; }
touch "$W/.pbox-keep"
KBUILD=/mnt/fcvm-btrfs/kernel-build-host
M=/mnt/fcvm-btrfs/rr-fcvm

# This queue may take over a box that already runs an older host kernel of fcvm's: forget that kernel once, so
# stage 1 installs the one main names now, and keep a marker of its own against a reboot loop.
mkdir -p "$W/done"
want=$(cat "$W/expected-kernel" 2>/dev/null)
if [ -z "$want" ] || [ "$(uname -r)" != "$want" ]; then
  # This instance already installed and rebooted once: a second time would loop.
  [ -e /var/tmp/rr-stage1-done ] && { echo "STEP-FAILED kernel: running $(uname -r) after an install on this instance, #2506's host kernel is $want"; echo "JOB-END-R (wrong kernel) $(date -u)"; exit 1; }
  # ---------------- stage 1, on the image's kernel
  cloud-init status --wait || true
  sudo apt-get -o DPkg::Lock::Timeout=900 update -q
  sudo apt-get -o DPkg::Lock::Timeout=900 install -y -q build-essential git jq pkg-config uidmap slirp4netns btrfs-progs \
    fuse3 libfuse3-dev libclang-dev clang musl-tools iproute2 iptables passt dnsmasq qemu-utils e2fsprogs parted patch podman \
    skopeo busybox-static cpio zstd autoconf automake libtool cmake libseccomp-dev nfs-kernel-server iperf3 auditd flex bison bc \
    libelf-dev libssl-dev sysstat libdw-dev debhelper rsync kmod dpkg-dev > "$L/apt.log" 2>&1 || echo "STEP-FAILED apt"
  sudo usermod -aG kvm "$USER" || true
  # Rootless podman needs /run/user/<uid>, which exists without a login only with lingering on.
  sudo loginctl enable-linger "$USER"
  store; host
  command -v cargo >/dev/null 2>&1 || [ -x "$HOME/.cargo/bin/cargo" ] || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  [ -d "$M" ] || git clone -q https://github.com/ejc3/fcvm.git "$M"
    # Builds a queue before this one left running would compete with the kernel install and die at the reboot.
  pkill -f 'l3/prep[.]sh'; pkill -x cargo; pkill -x rustc; sleep 2
  (cd "$M" && git fetch -q origin && git fetch -q origin "$SOURCE" && git checkout -q -f "$SOURCE")
  [ "$(git -C "$M" rev-parse HEAD)" = "$SOURCE" ] || { echo "STEP-FAILED kernel tree $M is at $(git -C "$M" rev-parse --short=9 HEAD), not $SOURCE"; echo "JOB-END-R (kernel tree not at the source) $(date -u)"; exit 1; }
  (cd "$M" && git log --oneline -1 && python3 scripts/check-runner-kernel.py --print-expected | tee "$W/expected-kernel")
  case "$(cat "$W/expected-kernel")" in 7.3.8-fcvm-*) ;; *) echo "STEP-FAILED expected host kernel is $(cat "$W/expected-kernel"), not a 7.3.8 one"; echo "JOB-END-R (wrong expected kernel) $(date -u)"; exit 1;; esac
  step install-host-kernel "cd $M && make install-host-kernel" || { echo "JOB-END-R (kernel install failed) $(date -u)"; exit 1; }
  step boot-line "bash $P/bootline.sh $M" || { echo "JOB-END-R (boot line) $(date -u)"; exit 1; }
  step boot-entry "ls /boot | grep -E 'vmlinuz|Image'; sudo grub-editenv list; grep -E '^GRUB_(DEFAULT|CMDLINE)' /etc/default/grub /etc/default/grub.d/* 2>/dev/null"
  # The image mounts the NVMe array at launch only: give it an fstab entry so it is back after the reboot.
  grep -q ' /mnt/nvme ' /etc/fstab || echo "UUID=$(sudo blkid -s UUID -o value "$(findmnt -no SOURCE /mnt/nvme)") /mnt/nvme ext4 defaults,nofail 0 2" | sudo tee -a /etc/fstab
  # Start this script again at boot, once the work volume and the NVMe are mounted.
  sudo tee /etc/systemd/system/rr-job.service >/dev/null <<UNIT
[Unit]
Description=renders campaign, second stage
After=network-online.target user@$(id -u).service
Wants=user@$(id -u).service
RequiresMountsFor=/mnt/work /mnt/nvme
[Service]
Type=simple
User=$USER
Environment=XDG_RUNTIME_DIR=/run/user/$(id -u)
TasksMax=infinity
LimitNOFILE=1048576
ExecStart=/bin/bash $P/rr.sh $RUN
[Install]
WantedBy=multi-user.target
UNIT
  sudo systemctl daemon-reload && sudo systemctl enable rr-job.service
  date -u > "$W/KERNEL-INSTALLED"; sudo touch /var/tmp/rr-stage1-done; sync
  echo "STEP-OK $((N+1)) rebooting ($(date -u +%T))"
  sudo systemctl reboot
  exit 0
fi

# ---------------- stage 2, after the reboot
. "$HOME/.cargo/env"
store; host
MAINC=$SOURCE
REV=f964846eb3cf3437abe93a64cd858c0f71938200
want=$(cat "$W/expected-kernel"); have=$(uname -r)
if [ "$want" != "$have" ]; then echo "STEP-FAILED kernel: running $have, #2506's host kernel is $want"; echo "JOB-END-R (wrong kernel) $(date -u)"; exit 1; fi
case "$have" in 7.3.8-fcvm-*) ;; *) echo "STEP-FAILED kernel: running $have, not a 7.3.8 host kernel"; echo "JOB-END-R (wrong kernel) $(date -u)"; exit 1;; esac
echo "STEP-OK kernel $have is #2506's host kernel ($(date -u +%T)) | cmdline kept: $(tr ' ' '\n' < /proc/cmdline | grep -E '^(kvm-arm.mode|arm64.nv2|numa)' | tr '\n' ' ')"
sudo systemctl disable rr-job.service
mkdir -p "$W/test-logs" "$W/done"
# The instance type, asked of the instance: the campaign's records name it, and the pin wants m8gd.metal-24xl.
tok=$(curl -fsS -m 3 -X PUT -H "X-aws-ec2-metadata-token-ttl-seconds: 300" http://169.254.169.254/latest/api/token)
ITYPE=$(curl -fsS -m 3 -H "X-aws-ec2-metadata-token: $tok" http://169.254.169.254/latest/meta-data/instance-type)
[ "$ITYPE" = m8gd.metal-24xl ] || { echo "STEP-FAILED instance type is '$ITYPE', not m8gd.metal-24xl"; echo "JOB-END-R (wrong instance type) $(date -u)"; exit 1; }
# The 2 MiB pool the recorded campaign reserved, before memory fragments (fleet/ami/renders/hugepages.sh).
for try in 1 2 3; do
  [ "$(cat /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages)" = 34000 ] && { got=34000; break; }
  [ $try = 1 ] || echo 1 | sudo tee /proc/sys/vm/compact_memory >/dev/null
  echo 34000 | sudo tee /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages >/dev/null
  got=$(cat /sys/kernel/mm/hugepages/hugepages-2048kB/nr_hugepages); [ "$got" = 34000 ] && break
done
[ "$got" = 34000 ] || { echo "STEP-FAILED the kernel reserved $got of 34000 2 MiB pages"; echo "JOB-END-R (huge pages) $(date -u)"; exit 1; }
# What the renders image's build sets beyond this queue's own host settings (fleet/ami/renders/build.sh prep).
sudo tee /etc/sysctl.d/98-fcvm-renders.conf >/dev/null <<'X'
vm.unprivileged_userfaultfd=1
net.ipv4.ip_unprivileged_port_start=0
net.core.somaxconn=65535
fs.inotify.max_user_instances=65536
fs.inotify.max_user_watches=4194304
X
sudo sysctl -q -p /etc/sysctl.d/98-fcvm-renders.conf
kept=$(python3 -c "import sys; sys.path.insert(0, '$M/bench/chromium'); import renders_host_record as r; print(r.kept_parameters(open('/proc/cmdline').read()))")
[ "$kept" = "kvm-arm.mode=nested numa=off arm64.nv2" ] || { echo "STEP-FAILED the kernel parameters a host record keeps are '$kept', not the recorded campaign's 'kvm-arm.mode=nested numa=off arm64.nv2'"; echo "JOB-END-R (kernel parameters) $(date -u)"; exit 1; }
echo "VALIDATE host: $ITYPE | kernel $have | huge pages $got | $(nproc) CPUs | $(awk '/MemTotal/{printf "%.0f GiB", $2/1048576}' /proc/meminfo) | load $(cut -d' ' -f1-3 /proc/loadavg)"

SRC=$M; K=/mnt/fcvm-btrfs/kitesurf; BC=$SRC/bench/chromium
[ "$(git -C "$SRC" rev-parse HEAD)" = "$MAINC" ] && [ -z "$(git -C "$SRC" status --porcelain --untracked-files=no)" ] || { echo "STEP-FAILED $SRC is not a clean checkout of $MAINC: $(git -C "$SRC" rev-parse --short=9 HEAD) $(git -C "$SRC" status --porcelain --untracked-files=no | head -3 | tr '\n' ';')"; echo "JOB-END-R (source) $(date -u)"; exit 1; }
[ -s "$W/campaign-id" ] || cp "$P/campaign-id" "$W/campaign-id"
ID=$(cat "$W/campaign-id"); OUTROOT=/mnt/fcvm-btrfs/renders/$ID; KEEP=$W/test-logs/$ID
mkdir -p "$OUTROOT" "$KEEP"
# Kitesurf's default-mode bundle while fcvm builds, as the renders image's build does.
sudo mkdir -p "$K" /mnt/fcvm-btrfs/renders && sudo chown "$USER:$USER" "$K" /mnt/fcvm-btrfs/renders
if [ ! -e "$W/done/r-kitesurf" ]; then
  ( env PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" bash "$SRC/fleet/ami/renders/kitesurf-dist.sh" "$SRC" "$K" "$K/dist-default" "$REV" > "$L/kitesurf-default.log" 2>&1; echo "rc=$?" > "$W/kitesurf-default.rc" ) &
fi
stepr r-build "cd $SRC && make build"
stepr r-setup "cd $SRC && make setup-default"
stepr r-image "cd $SRC && make bench-chromium-request-build"
wait
if [ ! -e "$W/done/r-kitesurf" ]; then
  [ "$(cat "$W/kitesurf-default.rc" 2>/dev/null)" = "rc=0" ] || { echo "STEP-FAILED Kitesurf's default bundle: $(tail -3 "$L/kitesurf-default.log" | tr '\n' ';' | cut -c1-300)"; echo "JOB-END-R (kitesurf) $(date -u)"; exit 1; }
  date -u > "$W/done/r-kitesurf"
fi
echo "VALIDATE kitesurf default: $(tail -1 "$L/kitesurf-default.log" | cut -c1-160)"
# The same bundle with -c opt, for the bundle regimes: the dist script's own commands with that one flag.
kopt() {
  local node nodebin out
  node=$(ls "$K"/tools/node-*-linux-*/bin/node); nodebin=$(dirname "$node")
  local be=(env PATH="$K/tools/bin:$nodebin:$K/tools/npm/bin:/usr/bin:/bin" XDG_CACHE_HOME="$K/cache" BAZELISK_HOME="$K/bazelisk" PNPM_HOME="$K/tools/pnpm-home")
  cd "$K/src" || return 1
  "${be[@]}" bazel --output_user_root="$K/bazel-root" build -c opt //packages/engine:dist > "$K/dist-opt.log" 2>&1 || { tail -30 "$K/dist-opt.log"; return 1; }
  out=$("${be[@]}" bazel --output_user_root="$K/bazel-root" cquery -c opt --output=files //packages/engine:dist 2>/dev/null | head -1)
  [ -n "$out" ] && [ -f "$out/index.js" ] || { echo "the opt bundle has no index.js ($out)"; return 1; }
  rm -f "$K/dist-opt"; ln -s "$(readlink -f "$out")" "$K/dist-opt"; echo "$out" > "$K/dist-opt.out"
  out=$("${be[@]}" bazel --output_user_root="$K/bazel-root" cquery --output=files //packages/engine:dist 2>/dev/null | head -1)
  echo "$out" > "$K/dist-default.out"
  "${be[@]}" bazel --output_user_root="$K/bazel-root" shutdown
}
if [ ! -e "$W/done/r-kitesurf-opt" ]; then
  ( kopt ) > "$L/kitesurf-opt.log" 2>&1 || { echo "STEP-FAILED Kitesurf's opt bundle: $(tail -3 "$L/kitesurf-opt.log" | tr '\n' ';' | cut -c1-300)"; echo "JOB-END-R (kitesurf opt) $(date -u)"; exit 1; }
  date -u > "$W/done/r-kitesurf-opt"
fi
# A run without DIST takes $K/dist, as the recorded campaign's did: the default-mode bundle.
[ -e "$K/dist" ] || ln -s dist-default "$K/dist"
[ -f "$K/dist/index.js" ] && [ -f "$K/dist-opt/index.js" ] || { echo "STEP-FAILED a bundle is missing: $(ls -la "$K" | grep dist | tr '\n' ';' | cut -c1-300)"; echo "JOB-END-R (bundles) $(date -u)"; exit 1; }
{
  for b in default opt; do
    echo "== $b"; echo "OUT $(cat "$K/dist-$b.out" 2>/dev/null)"
    ( cd "$(readlink -f "$K/dist-$b")" && sha256sum ./* && du -sh . )
    git -C "$K/src" rev-parse HEAD; date -u "+%F %T %z"
  done
} > "$OUTROOT/kitesurf-bundles.txt"
cp "$OUTROOT/kitesurf-bundles.txt" "$KEEP/"
echo "VALIDATE bundles: default index.js $(sha256sum "$K/dist-default/index.js" | cut -c1-16) | opt index.js $(sha256sum "$K/dist-opt/index.js" | cut -c1-16) | kitesurf $(git -C "$K/src" rev-parse --short=12 HEAD)"

# The box's idle share over the 60 s before a regime, from /proc/stat's first line (idle and iowait over all
# fields), with the load average, the leftover processes and the free huge pages. A regime starts only after a
# minute that was 99% idle or more; five such minutes without one stop the queue for the operator.
QUIET="$OUTROOT/quiet-before.txt"
quiet() { # quiet <run>
  local run=$1 try a b idle
  [ -e "$W/done/r-$run" ] && return 0
  for try in 1 2 3 4 5; do
    a=$(head -1 /proc/stat); sleep 60; b=$(head -1 /proc/stat)
    idle=$(python3 -c "
a='$a'.split()[1:]; b='$b'.split()[1:]
d=[int(y)-int(x) for x,y in zip(a,b)]
print('%.2f' % (100.0*(d[3]+d[4])/sum(d)))")
    line="$run: idle $idle% of $(nproc) CPUs over the 60 s ending $(date -u +%FT%TZ); load average $(cut -d' ' -f1-3 /proc/loadavg); fcvm or firecracker processes $(pgrep -c -x 'fcvm|firecracker' || true); free 2 MiB pages $(cat /sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages)"
    echo "$line" >> "$QUIET"; cp "$QUIET" "$KEEP/quiet-before.txt"
    echo "VALIDATE quiet before $line"
    python3 -c "import sys; sys.exit(0 if float('$idle') >= 99.0 else 1)" && return 0
  done
  hold "the box was not 99% idle in any of five minutes before $run" || true
}
hold() { # a failed step: wait up to 20 minutes for the operator's word in $W: RETRY (returns 2), GO-ON (returns 0), or nothing (ends the queue)
  echo "STEP-FAILED $1: holding up to 20 minutes for $W/RETRY or $W/GO-ON"
  for _ in $(seq 1 240); do
    [ -e "$W/RETRY" ] && { rm -f "$W/RETRY"; echo "VALIDATE retrying after $1"; return 2; }
    [ -e "$W/GO-ON" ] && { rm -f "$W/GO-ON"; echo "VALIDATE going on after $1"; return 0; }
    sleep 5
  done
  echo "JOB-END-R (stopped at $1) $(date -u)"; exit 1
}
# One regime: the module through its own make target, then its host record, then a copy on the work volume.
reg() { # reg <run> <NAME=value ...>
  local run=$1; shift; local args="$*" out="$OUTROOT/$run" f k
  local try=0 word
  while :; do
    try=$((try+1))
    quiet "$run"
    if stepr "r-$run" "cd $SRC && env $args KITESURF=$K OUT=$out make fleet-renders-bench" && [ -f "$out/summary.json" ]; then break; fi
    word=0; hold "regime $run (try $try): $(tail -2 "$(ls "$L"/*-"r-$run".log | tail -1)" | tr '\n' ';' | cut -c1-200)" || word=$?
    [ "$word" = 2 ] || return 0
    # A failed try is discarded whole: its records go outside the campaign, and its quiet minute is marked.
    mkdir -p "$W/failed"; [ -e "$out" ] && sudo mv "$out" "$W/failed/$run-try$try.$(date -u +%H%M%S)"
    sudo rm -f "$out.status.json"; rm -f "$W/done/r-$run"
    sed -i "s/^$run: /$run (discarded try $try): /" "$QUIET"; cp "$QUIET" "$KEEP/quiet-before.txt"
  done
  [ -f "$out/host-record.txt" ] || python3 "$BC/renders_host_record.py" "$out" --source "$MAINC" --kitesurf "$REV" --instance-type "$ITYPE" --arguments "$args" || hold "host record of $run"
  mkdir -p "$KEEP/$run" && cp -a "$out/." "$KEEP/$run/" && sync
  f=$(jq -r '.sides.fcvm | if . then "\(.renders_per_s) renders/s, \(.render_ms|floor) ms, \(.failed) of \(.done) failed" else "not run" end' "$out/summary.json")
  k=$(jq -r '.sides.kitesurf | if . then "\(.renders_per_s) renders/s, \(.render_ms|floor) ms, \(.failed) of \(.done) failed" else "not run" end' "$out/summary.json")
  echo "RATE $run ($args): fcvm $f | kitesurf $k | levels $(jq -c '.module.levels' "$out/summary.json") | teardown $(jq -c 'if type=="object" then (.left // .) else . end' "$out/teardown.json" 2>/dev/null | cut -c1-80)"
}
# A module an earlier queue left running is stopped, and what it left is waited out, before anything is measured.
if systemctl is-active --quiet fcvm-renders.service; then
  echo "VALIDATE stopping the module an earlier queue left running ($(date -u +%T))"
  sudo systemctl stop fcvm-renders.service
fi
for _ in $(seq 1 120); do
  [ "$(pgrep -c -x 'fcvm|firecracker' || true)" = 0 ] && [ "$(cat /sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages)" = 34000 ] && break; sleep 2
done
echo "VALIDATE before the regimes: fcvm or firecracker processes $(pgrep -c -x 'fcvm|firecracker' || true) | free 2 MiB pages $(cat /sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages) | renders unit $(systemctl is-active fcvm-renders.service 2>&1)"
[ "$(pgrep -c -x 'fcvm|firecracker' || true)" = 0 ] && [ "$(cat /sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages)" = 34000 ] || { echo "STEP-FAILED the box is not clean before the regimes"; echo "JOB-END-R (not clean) $(date -u)"; exit 1; }
if [ ! -e "$W/done/r-search-a" ] && [ -e "$OUTROOT/search-a" ]; then
  mkdir -p "$OUTROOT.stopped" && sudo mv "$OUTROOT/search-a" "$OUTROOT.stopped/search-a.$(date -u +%H%M%S)"; sudo rm -f "$OUTROOT/search-a.status.json"
  echo "VALIDATE the stopped first search's partial records are set aside, outside the campaign's directory"
fi
B="MAX_FCVM=40 MAX_ENGINES=48"
reg search-a $B SECONDS_RUN=1800
F=$(jq -r '.module.levels.fcvm' "$OUTROOT/search-a/summary.json"); E=$(jq -r '.module.levels.kitesurf' "$OUTROOT/search-a/summary.json")
case "$F,$E" in [0-9]*,[0-9]*) ;; *) echo "STEP-FAILED the first search ended on no levels ($F,$E)"; echo "JOB-END-R (levels) $(date -u)"; exit 1;; esac
echo "VALIDATE the first search ended on $F fcvm and $E kitesurf renders in flight (the recorded campaign's: 15 and 38)"
reg held-a $B LEVELS=$F,$E SECONDS_RUN=360
reg search-b $B SECONDS_RUN=1200
reg search-c $B SECONDS_RUN=1200
reg alone-fcvm MAX_FCVM=40 MAX_ENGINES=0 LEVELS=$F,0 SECONDS_RUN=300
reg alone-kitesurf MAX_FCVM=0 MAX_ENGINES=48 LEVELS=0,$E SECONDS_RUN=300
reg one-fcvm MAX_FCVM=4 MAX_ENGINES=0 LEVELS=1,0 SECONDS_RUN=180
reg one-kitesurf MAX_FCVM=0 MAX_ENGINES=4 LEVELS=0,1 SECONDS_RUN=180
reg held-b $B LEVELS=$F,$E SECONDS_RUN=360
reg bm-default-1 MAX_FCVM=0 MAX_ENGINES=1 LEVELS=0,1 SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-default
reg bm-default-$E MAX_FCVM=0 MAX_ENGINES=48 LEVELS=0,$E SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-default
reg bm-opt-1 MAX_FCVM=0 MAX_ENGINES=1 LEVELS=0,1 SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-opt
reg bm-opt-$E MAX_FCVM=0 MAX_ENGINES=48 LEVELS=0,$E SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-opt
reg bm-opt2-1 MAX_FCVM=0 MAX_ENGINES=1 LEVELS=0,1 SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-opt
reg bm-opt2-$E MAX_FCVM=0 MAX_ENGINES=48 LEVELS=0,$E SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-opt
reg bm-default2-1 MAX_FCVM=0 MAX_ENGINES=1 LEVELS=0,1 SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-default
reg bm-default2-$E MAX_FCVM=0 MAX_ENGINES=48 LEVELS=0,$E SECONDS_RUN=150 RECYCLE_MIB=0 DIST=$K/dist-default
# The stage kills, in the same session, after the last regime.
stepr r-teardown-check "cd $SRC && env $B KITESURF=$K OUT=$OUTROOT/teardown make test-fleet-renders-teardown" || echo "STEP-FAILED the teardown check (the regimes are kept)"
[ -f "$OUTROOT/teardown.teardown-check.json" ] && cp "$OUTROOT/teardown.teardown-check.json" "$KEEP/teardown-check.json" && echo "VALIDATE teardown check: $(jq -c '{stages: (.stages|length), with_something_left}' "$KEEP/teardown-check.json" | cut -c1-200)"
# The day's 10-minute CPU records of the box (sysstat), beside the per-regime minutes.
sar -u -f "/var/log/sysstat/sa$(date -u +%d)" > "$KEEP/sar-cpu.txt" 2>&1 || true
( cd "$KEEP" && find . -type f | sort | xargs sha256sum > "$W/test-logs/$ID.sha256" ); sync
echo "VALIDATE kept: $(find "$KEEP" -type f | wc -l) files, $(du -sh "$KEEP" | cut -f1)"
echo "JOB-END-R (queue finished) $(date -u)"
