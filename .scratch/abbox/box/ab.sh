#!/bin/bash
# ab.sh <run-id>: pages mode's one-fcvm and alone-fcvm regimes, fcvm 6bb1c47c7 against 8f213f769, on one boot of
# one m8gd.metal-24xl on fcvm's 7.3.8 host kernel, then a bisect of the first-parent commits between them on the
# one-fcvm median (abq.py). Stage 1 is the renders-20261212 campaign's (rr.sh): it installs the host kernel
# 8f213f769 builds, writes renders.conf's boot line and reboots; a boot unit starts this script again for stage 2.
RUN=$1; W=/mnt/work/ab-$RUN; P=$W/payload; L=$W/logs; mkdir -p "$L"; cd "$W"
exec >> "$L/job.log" 2>&1
set -x
date -u; uname -r; cat /proc/cmdline
export DEBIAN_FRONTEND=noninteractive
# The image mounts the instance NVMe during its first boot, which can end after ssh answers: wait for the
# mount itself, up to five minutes, and say what was there if it never comes.
for i in $(seq 1 300); do mountpoint -q /mnt/nvme && break; sleep 1; done
mountpoint -q /mnt/nvme || { echo "STEP-FAILED no /mnt/nvme after 300 s (launch with --local-nvme): $(lsblk -dno NAME,SIZE,MODEL | tr '\n' ';')"; echo "JOB-END-R $(date -u)"; exit 1; }
echo "/mnt/nvme mounted after $i s"
BIG=/mnt/nvme/ab-$RUN; sudo mkdir -p "$BIG" && sudo chown "$USER:$USER" "$BIG"
store() { # the btrfs store: a loop file on the NVMe, made once, mounted at every boot
  mountpoint -q /mnt/fcvm-btrfs && return 0
  sudo mkdir -p /mnt/fcvm-btrfs
  [ -f "$BIG/fcvm-btrfs.img" ] || { sudo truncate -s 1400G "$BIG/fcvm-btrfs.img" && sudo mkfs.btrfs -q -f "$BIG/fcvm-btrfs.img"; }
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
# The kernel this boot must run: the kernel A/B (abq.py) names each of its boots in boot-expect.
want=$(cat "$W/boot-expect" 2>/dev/null || cat "$W/expected-kernel" 2>/dev/null)
if [ -z "$want" ] || [ "$(uname -r)" != "$want" ]; then
  # This instance already installed and rebooted once: a second time would loop.
  [ -e /var/tmp/ab-stage1-done ] && { echo "STEP-FAILED kernel: running $(uname -r) after an install on this instance, #2506's host kernel is $want"; echo "JOB-END-R (wrong kernel) $(date -u)"; exit 1; }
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
  (cd "$M" && git fetch -q origin && git checkout -q -f 8f213f7695d259b149570249eb824c59b247bf59)
  [ "$(git -C "$M" rev-parse HEAD)" = 8f213f7695d259b149570249eb824c59b247bf59 ] || { echo "STEP-FAILED kernel tree $M is at $(git -C "$M" rev-parse --short=9 HEAD), not #2506 8f213f769"; echo "JOB-END-R (kernel tree not at #2506) $(date -u)"; exit 1; }
  (cd "$M" && git log --oneline -1 && python3 scripts/check-runner-kernel.py --print-expected | tee "$W/expected-kernel")
  case "$(cat "$W/expected-kernel")" in 7.3.8-fcvm-*) ;; *) echo "STEP-FAILED expected host kernel is $(cat "$W/expected-kernel"), not a 7.3.8 one"; echo "JOB-END-R (wrong expected kernel) $(date -u)"; exit 1;; esac
  step install-host-kernel "cd $M && make install-host-kernel" || { echo "JOB-END-R (kernel install failed) $(date -u)"; exit 1; }
  step boot-line "bash $P/bootline.sh $M" || { echo "JOB-END-R (boot line) $(date -u)"; exit 1; }
  step boot-entry "ls /boot | grep -E 'vmlinuz|Image'; sudo grub-editenv list; grep -E '^GRUB_(DEFAULT|CMDLINE)' /etc/default/grub /etc/default/grub.d/* 2>/dev/null"
  # The image mounts the NVMe array at launch only: give it an fstab entry so it is back after the reboot.
  grep -q ' /mnt/nvme ' /etc/fstab || echo "UUID=$(sudo blkid -s UUID -o value "$(findmnt -no SOURCE /mnt/nvme)") /mnt/nvme ext4 defaults,nofail 0 2" | sudo tee -a /etc/fstab
  # Start this script again at boot, once the work volume and the NVMe are mounted.
  sudo tee /etc/systemd/system/ab-job.service >/dev/null <<UNIT
[Unit]
Description=renders A/B and bisect, second stage
After=network-online.target user@$(id -u).service
Wants=user@$(id -u).service
RequiresMountsFor=/mnt/work /mnt/nvme
[Service]
Type=simple
User=$USER
Environment=XDG_RUNTIME_DIR=/run/user/$(id -u)
TasksMax=infinity
LimitNOFILE=1048576
ExecStart=/bin/bash $P/ab.sh $RUN
[Install]
WantedBy=multi-user.target
UNIT
  sudo systemctl daemon-reload && sudo systemctl enable ab-job.service
  date -u > "$W/KERNEL-INSTALLED"; sudo touch /var/tmp/ab-stage1-done; sync
  echo "STEP-OK $((N+1)) rebooting ($(date -u +%T))"
  sudo systemctl reboot
  exit 0
fi

# ---------------- stage 2, after the reboot
. "$HOME/.cargo/env"
store; host
MAINC=8f213f7695d259b149570249eb824c59b247bf59
REV=f964846eb3cf3437abe93a64cd858c0f71938200
want=$(cat "$W/boot-expect" 2>/dev/null || cat "$W/expected-kernel"); have=$(uname -r)
if [ "$want" != "$have" ]; then echo "STEP-FAILED kernel: running $have, this boot's kernel is $want"; echo "JOB-END-R (wrong kernel) $(date -u)"; exit 1; fi
case "$have" in 7.3.8-fcvm-*|7.3.6-fcvm-7cd36237ae64) ;; *) echo "STEP-FAILED kernel: running $have, neither a 7.3.8 host kernel nor the renders-20261128 one"; echo "JOB-END-R (wrong kernel) $(date -u)"; exit 1;; esac
echo "STEP-OK kernel $have is this boot's host kernel ($(date -u +%T)) | cmdline kept: $(tr ' ' '\n' < /proc/cmdline | grep -E '^(kvm-arm.mode|arm64.nv2|numa)' | tr '\n' ' ')"
sudo systemctl disable ab-job.service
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


echo "VALIDATE host ready; the queue takes over ($(date -u +%T))"
exec python3 -u "$P/abq.py" "$W" "$M" "$ITYPE"
