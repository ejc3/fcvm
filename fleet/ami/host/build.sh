#!/bin/bash
# Build the fcvm fleet GPU host AMI's contents on a g4dn.metal launched from Ubuntu 24.04
# (fleet/ami/build-ami.sh launches it and drives these phases through SSM). Run as root:
#
#   build.sh prep    packages, host settings, IOMMU on the kernel command line, boot units,
#                    and fcvm's host kernel as the default; the caller reboots the instance
#                    afterwards
#   build.sh build   fcvm at $FCVM_COMMIT (make build, make setup-gpu), the renderer image,
#                    one GPU VM to first frame (warms the image export and snapshot cache),
#                    and the renderer image's export at /mnt/fcvm-btrfs/renderer.oci.tar.zst;
#                    then the phones: the phone profile, the emulator and system image built
#                    from source, Robot Park, the web browser, the phone image, and the warm snapshot of a
#                    running phone every phone of a host is a clone of (warm-phone.sh);
#                    then the Windows sandboxes: Cloud Hypervisor, the evaluation image
#                    installed from Microsoft's media (fleet/windows/build-image.sh), and the
#                    bridge image
#   build.sh bake    packs the store into /var/lib/fcvm-fleet/store/ (store-pack.py) and cleans up
#                    for imaging
#
# Every phase logs to /var/log/fleet-ami/<phase>.log and leaves <phase>.done or
# <phase>.failed in /var/lib/fleet-ami.
set -euo pipefail
PHASE=$1
HERE=$(cd "$(dirname "$0")" && pwd)
U=ubuntu; UH=/home/$U; SRC=$UH/fcvm
S=/var/lib/fleet-ami; L=/var/log/fleet-ami
install -d -m 0700 "$S"
install -d -o root -g "$U" -m 0710 "$L"
[ -f "$S/env" ] && . "$S/env"
exec > >(tee -a "$L/$PHASE.log") 2>&1
# shellcheck source=../common/steps.sh
. "$HERE/../common/steps.sh"
steps_start
# The build phase's background jobs run as transient systemd units of fixed names (bg_start):
# stopping one stops its whole cgroup (sudo, make, podman, QEMU), waits for it, and escalates
# to SIGKILL after TimeoutStopSec, and a name is never another process's. Every way out of
# a phase stops them, so a failed phase leaves nothing writing to the checkout or the store
# while it is retried.
BG_UNITS="fleet-ami-windows-image fleet-ami-minecraft-image"
bg_stop() { systemctl stop $BG_UNITS 2>/dev/null || true; systemctl reset-failed $BG_UNITS 2>/dev/null || true; }
# bg_start UNIT LOG [systemd-run options] -- COMMAND...: run COMMAND as UNIT, its output in LOG.
# The unit stays loaded once its command ends (RemainAfterExit), so bg_wait reads its result.
bg_start() {
  local unit=$1 log=$2; shift 2
  local opts=()
  while [ "$1" != -- ]; do opts+=("$1"); shift; done; shift
  # A builder from a base image keeps the previous build's log, whose lines the result is read
  # from: empty it first. Both streams append, so neither overwrites the other's lines.
  : > "$log"
  systemd-run --quiet --unit="$unit" --property=RemainAfterExit=yes --property=TimeoutStopSec=30 \
    --property=KillMode=control-group --property=StandardOutput="append:$log" \
    --property=StandardError="append:$log" "${opts[@]}" "$@"
}
# bg_wait UNIT LOG: until UNIT's command has ended; fails, with LOG's tail, unless it exited 0.
bg_wait() {
  while [ "$(systemctl show -p SubState --value "$1")" = running ]; do sleep 5; done
  if [ "$(systemctl show -p Result --value "$1")" != success ] ||
     [ "$(systemctl show -p ExecMainStatus --value "$1")" != 0 ]; then
    tail -n 40 "$2"; echo "$1 failed"; return 1
  fi
}
# The line of this script that runs, which names the failed step in the phase's last word: the build's log
# stays private, and this line is public. Commands in a function keep their caller's line, and a trap
# runs at line 1.
PHASE_LINE=0
trap '[ "$LINENO" = 1 ] || PHASE_LINE=$LINENO' DEBUG
# EXIT, not ERR: an ERR trap does not fire for a failure inside a function under set -e.
# shellcheck disable=SC2154 # rc is assigned inside the trap string
trap 'rc=$?; bg_stop; [ $rc = 0 ] || { echo "PHASE $PHASE FAILED (exit $rc) at line $PHASE_LINE"; touch "$S/$PHASE.failed"; }; steps_end $rc || true' EXIT
# A phase retried after one that could not run its trap (a killed shell) stops what it left.
bg_stop
rm -f "$S/$PHASE.done" "$S/$PHASE.failed"
echo "== $PHASE start $(date -u +%FT%TZ)"
export DEBIAN_FRONTEND=noninteractive
APT="apt-get -o DPkg::Lock::Timeout=600"
# store_settled: the store as this boot's fcvm-fleet-store.service leaves it. On a builder from a
# BASE_AMI that unit restores the base image's store at boot, after mounting it, and SSM answers
# (the reboot step's test) long before it finishes: a store.sh called meanwhile finds the store
# mounted and returns, and the phase then works in a store the restore is still writing. On
# 2026-11-12 the build phase removed an old Windows installation the restore was copying, the
# restore from S3 failed on it and emptied the store before falling back to the AMI's copy, and
# took the cargo target make build had just made with it (ejc3/fcvm#1825). So wait while the
# unit is activating, and fail if it failed; then store.sh mounts the empty store when the unit
# did not run (a builder from Ubuntu, whose image has no store parts yet).
store_settled() {
  local unit=fcvm-fleet-store.service state
  while state=$(systemctl is-active "$unit" 2>/dev/null); [ "$state" = activating ]; do sleep 5; done
  if [ "$state" = failed ]; then
    systemctl status --no-pager "$unit" | tail -n 20 || true
    echo "this boot's store restore ($unit) failed"; return 1
  fi
  /usr/local/lib/fcvm-fleet/store.sh
}
# A host still writes to the root after the image is made: journals, packages, a host kernel
# install. The image keeps its packed store (about 28 GB) on the root as the S3 restore's
# fallback, and a gpubox from the cad0ddad image, whose root is 64 GB, had 416 MB free there:
# installing a 7.3.3 host kernel failed. The bake fails unless ROOT_FREE_MIN_GIB stay free.
root_has_room() {
  local avail min=$(( ${ROOT_FREE_MIN_GIB:-8} * 1024 * 1024 * 1024 ))
  avail=$(df --output=avail -B1 / | tail -n 1 | tr -d ' ')
  [[ "$avail" =~ ^[0-9]+$ ]] || { echo "could not read the root's free space: '$avail'"; return 1; }
  [ "$avail" -ge "$min" ] && return 0
  echo "the root has $(( avail / 1024 / 1024 )) MiB free once the image is baked; ${ROOT_FREE_MIN_GIB:-8} GiB must stay free"
  df -h /
  return 1
}
# next_kernel_has MODULE: stop unless the kernel GRUB boots next is fcvm's and has MODULE, loadable
# or built in.
next_kernel_has() {
  local release
  release=$(sed -n 's/^GRUB_DEFAULT="Advanced options for Ubuntu>Ubuntu, with Linux \(.*\)"$/\1/p' /etc/default/grub)
  case "$release" in *-fcvm-*) ;; *) echo "GRUB's default is not fcvm's host kernel: '$release'"; return 1 ;; esac
  modinfo -k "$release" "$1" > /dev/null 2>&1 && return 0
  grep -q "/$1\.ko" "/lib/modules/$release/modules.builtin" && return 0
  echo "the kernel $release, which this image boots, has no $1 module"
  return 1
}
# Rootless podman needs the user's systemd instance and runtime directory (lingering, set in prep).
as_user() {
  local uid; uid=$(id -u "$U")
  sudo -u "$U" -H env PATH="$UH/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    XDG_RUNTIME_DIR=/run/user/$uid DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$uid/bus bash -c "$1"
}

# carry save|restore: prep's cargo target across the reboot to the build phase (common/cargo-carry.sh).
# A key or target that cannot be read is passed empty, which the script takes as a miss.
carry() {
  local target key
  target=$(as_user "cd $SRC && make -s cargo-target-link >&2 && readlink -f target") || target=
  key=$(as_user "cd $SRC && bash $HERE/../common/cargo-carry.sh key") || key=
  CARRY_ROOM_GIB="${CARRY_ROOM_GIB:-8}" bash "$HERE/../common/cargo-carry.sh" "$1" "$S/cargo-carry" "$target" "$key"
}
case "$PHASE" in
prep)
  step packages
  bash "$HERE/../common/install-ip-options.sh"
  # The AMI's kernel must not move under the store and the NVIDIA-free host: no unattended upgrades.
  systemctl disable --now unattended-upgrades.service apt-daily.timer apt-daily-upgrade.timer || true
  $APT update
  $APT install -y build-essential git jq qemu-utils busybox-static pkg-config libssl-dev clang make \
    podman skopeo uidmap slirp4netns fuse3 passt btrfs-progs bc bison flex dwarves libelf-dev libseccomp-dev \
    curl zstd ffmpeg python3-pil python3-boto3 strace openjdk-17-jdk-headless \
    qemu-system-x86 ovmf genisoimage
  step settings
  # AGENTS.md "Fresh Bare-Metal Box Quickstart", steps 1, 1b, 1c and 4, made persistent.
  usermod -aG kvm "$U"
  loginctl enable-linger "$U"
  cat > /etc/sysctl.d/99-fcvm.conf <<'X'
kernel.unprivileged_userns_clone=1
kernel.apparmor_restrict_unprivileged_userns=0
vm.unprivileged_userfaultfd=1
# Routed VMs: the host forwards every packet between a VM's veth and the uplink, and the
# kernel forwards IPv6 only with this set. systemd-networkd handles the uplink's router
# advertisements itself (the kernel's accept_ra is 0 there), so its default route stays.
net.ipv6.conf.all.forwarding=1
# The Starts demo's VMs are on fcvm's bridged network, which refuses to start with this off
# (src/network/portmap.rs). podman turns it on with its first bridge container, a Windows
# sandbox here, but the demo must not wait for one.
net.ipv4.ip_forward=1
# The kernel keeps one IPv6 and one IPv4 neighbour table for every network namespace on the
# host, and every routed VM adds to both: 512 Minecraft servers held 8,513 IPv6 entries and
# 1,026 IPv4 ones (docs/fleet/minecraft.md, "What the host needs for hundreds of servers"). At
# gc_thresh3 the kernel drops packets ("neighbor table overflow"); its defaults are 128, 512
# and 1024. The agent refuses a Minecraft fleet these limits have no room for, at 24 IPv6 and
# 4 IPv4 entries a server (src/fleet/agent/minecraft.rs): 32768 holds about 1,300 of them.
# This image carries that agent too (the fcvm installed below), so a host gets both at once.
net.ipv6.neigh.default.gc_thresh1=8192
net.ipv6.neigh.default.gc_thresh2=28672
net.ipv6.neigh.default.gc_thresh3=32768
net.ipv4.neigh.default.gc_thresh1=8192
net.ipv4.neigh.default.gc_thresh2=28672
net.ipv4.neigh.default.gc_thresh3=32768
X
  # -e: fcvm's host kernel, which a revised image already boots, has neither Ubuntu's
  # apparmor key nor Debian's userns_clone key; both only open user namespaces, checked here.
  sysctl -e -p /etc/sysctl.d/99-fcvm.conf
  runuser -u "$U" -- unshare -U -r true
  grep -Eq '^[[:space:]]*user_allow_other[[:space:]]*$' /etc/fuse.conf || echo user_allow_other >> /etc/fuse.conf
  cat > /etc/udev/rules.d/70-fcvm-fleet.rules <<'X'
KERNEL=="userfaultfd", MODE="0666"
SUBSYSTEM=="vfio", GROUP="kvm", MODE="0660"
X
  printf '%s soft memlock unlimited\n%s hard memlock unlimited\n' "$U" "$U" > /etc/security/limits.d/90-vfio-memlock.conf
  # cloud-init asks for an address with dhcpcd before networkd starts, and dhcpcd waits a random
  # time of up to 2 s before its first request, which spreads clients that power up together.
  grep -qx nodelay /etc/dhcpcd.conf || echo nodelay >> /etc/dhcpcd.conf
  # GPUs: the Intel IOMMU on (iommu=pt keeps the host's own devices untranslated), nouveau
  # never loaded, vfio-pci loaded early; fcvm-fleet-vfio.service binds every NVIDIA function.
  echo 'GRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT intel_iommu=on iommu=pt"' > /etc/default/grub.d/90-fcvm-fleet-iommu.cfg
  printf 'blacklist nouveau\noptions nouveau modeset=0\nsoftdep nouveau pre: vfio-pci\n' > /etc/modprobe.d/fcvm-fleet-vfio.conf
  # Phones run an Android Emulator on KVM inside their VMs: nested virtualization on (the
  # kernel's default since 4.20, set here so a host never depends on it).
  echo 'options kvm_intel nested=1' > /etc/modprobe.d/fcvm-fleet-nested.conf
  echo vfio-pci > /etc/modules-load.d/vfio-pci.conf
  # The base image holds the kernels of earlier builds; they filled /boot (ejc3/aws#1315).
  bash "$HERE/../common/purge-old-kernels.sh" --packages / "$(uname -r)"
  update-initramfs -u
  step units
  install -d /usr/local/lib/fcvm-fleet /var/lib/fcvm-fleet /etc/fcvm-fleet
  # The boot's prefetch starts from init= (boot-init.c), the first program the kernel runs
  # from the root: the host boots without an initramfs. The kernel panics when init= cannot be
  # run, so both static binaries are in place before the boot line names one of them.
  gcc -O2 -Wall -static -pthread -o /usr/local/lib/fcvm-fleet/prefetch "$HERE/../tile/prefetch.c"
  gcc -O2 -Wall -static -o /usr/local/lib/fcvm-fleet/boot-init "$HERE/boot-init.c"
  echo 'GRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT init=/usr/local/lib/fcvm-fleet/boot-init"' > /etc/default/grub.d/91-fcvm-fleet-boot-init.cfg
  update-grub
  # The reboot after prep records the boot's reads (the build phase's first step), so it must
  # read on its own: a base image's lists, and its older prefetch unit, go.
  rm -f /etc/fcvm-fleet/boot-prefetch.list /etc/fcvm-fleet/prefetch.list
  if [ -e /etc/systemd/system/fcvm-fleet-prefetch.service ]; then systemctl disable fcvm-fleet-prefetch.service; fi
  rm -f /etc/systemd/system/fcvm-fleet-prefetch.service /usr/local/lib/fcvm-fleet/prefetch.sh
  install -m 0755 "$HERE/bind-vfio.sh" "$HERE/store.sh" "$HERE/s3-cat.py" "$HERE/warm-root.sh" "$HERE/warm-phone.sh" "$HERE/log-ship.py" /usr/local/lib/fcvm-fleet/
  install -m 0644 "$HERE/fcvm-fleet-vfio.service" "$HERE/fcvm-fleet-store.service" "$HERE/fcvm-fleet-agent.service" \
    "$HERE/fcvm-fleet-log-ship.service" /etc/systemd/system/
  systemctl daemon-reload
  # Conditional on the log.env a launch's user data writes; the builder has none.
  systemctl enable fcvm-fleet-log-ship.service
  # The agent starts once the store is restored, on a host whose boot wrote agent.env.
  systemctl enable fcvm-fleet-vfio.service fcvm-fleet-store.service
  # reenable: the agent is wanted by the store, and a builder from a base image still holds
  # the multi-user.target symlink an older image enabled.
  systemctl reenable fcvm-fleet-agent.service
  # Units a GPU host does not use. At the first boot each reads its files from the lazily
  # loaded root volume while the store is restored (podman's own units, apport, fwupd,
  # ModemManager, udisks2 and the rest started within 1 s of the store on a cold boot).
  # podman runs inside the guests; the host only exports and loads images.
  unused=(podman.service podman.socket podman-auto-update.timer podman-auto-update.service \
    podman-restart.service podman-clean-transient.service udisks2.service ModemManager.service \
    apport.service apport-autoreport.path apport-autoreport.timer apport-forward.socket fwupd-refresh.timer \
    multipathd.service multipathd.socket open-iscsi.service iscsid.socket lxd-installer.socket \
    open-vm-tools.service vgauth.service pollinate.service ubuntu-advantage.service ua-reboot-cmds.service \
    ua-timer.timer motd-news.timer update-notifier-download.timer update-notifier-motd.timer man-db.timer \
    hibinit-agent.service lvm2-monitor.service dm-event.socket lvm2-lvmpolld.socket mdcheck_continue.timer \
    mdcheck_start.timer mdmonitor-oneshot.timer snapd.autoimport.service e2scrub_all.timer e2scrub_reap.service \
    dpkg-db-backup.timer)
  mapfile -t unused < <(systemctl list-unit-files --no-legend --plain "${unused[@]}" | awk '{print $1}')
  [ "${#unused[@]}" = 0 ] || systemctl disable "${unused[@]}"
  # The host runs fcvm's host kernel ([kernel_profiles.nested.amd64.host_kernel]: the pinned
  # release with kernel/patches-x86-host, configured from Ubuntu's own), not Ubuntu's. Ubuntu's 7.0
  # kernel lacks Linux 25ae123db10b, so tearing down many VMs at once held RTNL for seconds
  # and stalled every namespace creation (#1563, kernel/README.md). It is built on the instance
  # store (store.sh mounts it empty), installed to /boot as GRUB's default, and booted by the
  # reboot after prep, so the build phase builds and warms everything on it.
  step checkout
  $APT install -y libdw-dev debhelper rsync kmod cpio patch
  store_settled
  [ -x "$UH/.cargo/bin/cargo" ] || as_user 'curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal'
  [ -d "$SRC/.git" ] || as_user "git clone -q https://github.com/ejc3/fcvm.git $SRC"
  as_user "cd $SRC && git fetch -q origin && git checkout -q -f --detach $FCVM_COMMIT && git clean -q -fd && git log --oneline -1"
  # store.sh mounted the store as root's: hand it to the user before the first cargo build,
  # or the build falls back to a target beside the checkout (see the build phase).
  as_user "cd $SRC && make setup-btrfs"
  step compile
  as_user "cd $SRC && make build"
  step host-kernel
  as_user "cd $SRC && make install-host-kernel"
  # The agent runs no VM without its nftables rules (src/fleet/agent/guest_reach.rs), which need
  # this module. The validator loads the rules themselves (pipeline_guest.py guest_rules_proof).
  next_kernel_has nft_fib_inet
  step carry
  # The reboot formats the store and the cargo target on it: the compile above goes to the root
  # volume, for the build phase's compile of the same commit (common/cargo-carry.sh).
  carry save
  ;;
build)
  step store
  # prep installed fcvm's host kernel; a build on any other kernel would bake the wrong one
  case "$(uname -r)" in
    *-fcvm-*) echo "host kernel $(uname -r)" ;;
    *) echo "the build phase runs on $(uname -r), not fcvm's host kernel (prep installs it)"; exit 1 ;;
  esac
  loginctl enable-linger "$U"
  for _ in $(seq 1 30); do [ -S "/run/user/$(id -u "$U")/bus" ] && break; sleep 1; done
  /usr/local/lib/fcvm-fleet/bind-vfio.sh
  store_settled   # a base image's store, restored at boot; else the empty NVMe store
  # What this boot read from the root volume, before this phase reads anything else: the boot
  # after prep ran with no prefetch list (prep removed it), so the page cache holds the boot's
  # own reads: systemd and its generators, cloud-init, networkd, the store's restore and its
  # tools. boot-init.c reads these pieces at the next boot of the image (bake adds the GPU VM
  # launch's files), in boot-list.py's order.
  python3 "$HERE/../tile/resident.py" "$S/boot-pieces.list" / /var/lib/fcvm-fleet/store/ /home/ /root/ /boot/ /usr/src/
  python3 "$HERE/boot-list.py" order "$S/boot-pieces.list"
  # A builder from a base image carries that image's packed store on its root volume
  # (/var/lib/fcvm-fleet/store: 24 GB for the 853eb034 image, whose store holds a Windows
  # installation). The boot restore has unpacked it, bake removes and rewrites it, and in
  # between it filled the 61 GB root: the Minecraft image's build ran out of space there on
  # 2026-11-12. Drop the parts once the restore is done; the list and /etc/fcvm-fleet/store.env
  # stay, so a reboot before bake still restores the store from S3.
  # A builder from Ubuntu has no store directory; a deletion that fails stops the phase.
  if [ -d /var/lib/fcvm-fleet/store ]; then find /var/lib/fcvm-fleet/store -maxdepth 1 -name '*.tar.zst' -delete; fi
  step checkout
  # VFIO maps all guest memory for DMA, which counts against the caller's memlock limit;
  # children inherit it through sudo.
  prlimit --pid $$ --memlock=unlimited:unlimited
  [ -x "$UH/.cargo/bin/cargo" ] || as_user 'curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal'
  [ -d "$SRC/.git" ] || as_user "git clone -q https://github.com/ejc3/fcvm.git $SRC"
  # The tree must be exactly $FCVM_COMMIT. A builder from a BASE_AMI keeps the previous
  # build's checkout, whose untracked files can block the checkout or be built: force the
  # checkout over them and remove untracked files (ignored ones, the cargo target, stay).
  as_user "cd $SRC && git fetch -q origin && git checkout -q -f --detach $FCVM_COMMIT && git clean -q -fd && git log --oneline -1"
  # The Windows sandboxes' image needs nothing else this phase builds until it is installed, and takes about
  # 20 minutes (the evaluation media's download and an 18-minute install in QEMU): it runs
  # beside the rest of the phase, which waits for it where it installs it. fe5ccbfc's build,
  # with it in line, sealed the host image 3 h 15 min into the factory's fixed 4 h. The
  # bridge stays in line: rootless podman's build runs outside a unit's cgroup, so stopping
  # the unit would not stop it.
  # A build from a base image inherits its store, an installation included, and build-image.sh
  # reuses an installation of the same recipe. One more than 30 days old is installed again, so
  # every published host image has at least 140 days before the agent refuses its sandboxes
  # (pipeline_guest.py windows_image_publishable checks the same before publishing).
  for d in /mnt/fcvm-btrfs/windows/image-*; do
    [ -d "$d" ] || continue
    at=$(jq -r '.installed_at // empty' "$d/manifest.json" 2>/dev/null || true)
    if [ -z "$at" ] || [ $(( $(date -u +%s) - $(date -u -d "$at" +%s) )) -gt $(( 30 * 86400 )) ]; then
      echo "removing the Windows installation $d (installed ${at:-at an unknown time})"
      rm -rf "$d"
    fi
  done
  # The exports of earlier builds' container images, which nothing in this build or on a host
  # opens: each launch below exports its own image, and the snapshots that name the old ones are
  # removed before the first warm start. 80 of them had gathered by the 2027-01-01 image (19 GB),
  # and every host restored them at each boot. Before the jobs below, which launch VMs.
  rm -rf /mnt/fcvm-btrfs/image-cache/*
  # store.sh mounted the store as root's, and make build's target lives on it: with the store
  # still root's, the first build fell back to a target beside the checkout and setup-gpu's
  # build compiled fcvm and fc-agent again on the store (6 min 1 s and 1 min 0 s on 2026-11-07,
  # cargo's own figures, in every build phase from fb2f5c36's on). setup-btrfs hands the store
  # to the user first, so each is compiled once. It runs before the Windows job, which writes
  # into the store as root, so setup-btrfs's ownership pass cannot meet that job's files.
  as_user "cd $SRC && make setup-btrfs"
  # build-image.sh prints the image directory last on stdout, after its log lines on stderr.
  # After the install it boots the disk with this build's fcvm and Cloud Hypervisor, to activate
  # Windows on the machine the sandboxes run on: it waits for the file made below once both are in.
  rm -f "$S/windows-fcvm.ready"
  bg_start fleet-ami-windows-image "$L/windows-image.log" --setenv=FCVM=/usr/local/bin/fcvm --setenv=FCVM_READY="$S/windows-fcvm.ready" \
    -- bash "$SRC/fleet/windows/build-image.sh" /mnt/fcvm-btrfs/windows
  # Minecraft mode's tile image (docs/fleet/minecraft.md: Pumpkin built from its pinned commit,
  # and mctile) depends on nothing else this phase builds, and in line it was the phase's longest
  # step: 19 min of a 44 min phase on 2026-11-09 (Pumpkin's cargo build 17 min). It runs beside
  # the rest and the phase waits for it where it used to build it. It is built as root, straight
  # into root's store, the agent's: a rootful build runs inside its unit's cgroup, so stopping
  # the unit stops it (rootless podman's would not, see the bridge below). make refuses to run as
  # root: the build user's make runs the recipe with MINECRAFT_PODMAN="sudo podman".
  bg_start fleet-ami-minecraft-image "$L/minecraft-image.log" -- sudo -u "$U" -H env PATH="$UH/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin" \
    bash -c "cd $SRC && make minecraft-image MINECRAFT_IMAGE=localhost/fcvm-minecraft:fleet MINECRAFT_PODMAN='sudo podman'"
  step compile
  # The reboot formatted the store and the cargo target on it; prep's compile of this commit
  # comes back from the root volume when its key matches, and make build finds it fresh.
  carry restore
  as_user "cd $SRC && make build"
  step setup-gpu
  as_user "cd $SRC && make setup-gpu" | tee "$S/setup-gpu.txt"
  step renderer-image
  as_user "cd $SRC && make -C fleet/renderer image TAG=fleet"
  # fcvm and fc-agent, and the config this build wrote for them, which the installed fcvm reads
  # before any user's (a builder from an earlier image keeps that build's ~/.config/fcvm).
  bash "$HERE/../common/install-fcvm.sh" "$(as_user "cd $SRC && readlink -f target/release")" /usr/local/bin
  step cloud-hypervisor
  # Windows sandboxes (docs/fleet/windows-sandboxes.md) run on Cloud Hypervisor, and the Windows
  # image's build, still installing beside this, needs it and the fcvm just installed.
  as_user "cd $SRC && make setup-cloud-hypervisor"
  touch "$S/windows-fcvm.ready"
  step warm
  # One GPU VM to first frame, as fleet/tools/gpurun.sh warms a host: exports the renderer
  # image into the store and leaves the pre-start snapshot that later starts restore from.
  G0=
  for d in /sys/bus/pci/drivers/vfio-pci/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do G0=${d##*/}; break; done
  install -o "$U" -g "$U" -m 0600 /dev/null "$L/warm.log"
  # Snapshots restored from a BASE_AMI's store are keyed by its fcvm and boot arguments, so a
  # revision would carry them unused and grow the archive: start the snapshot cache empty.
  rm -rf /mnt/fcvm-btrfs/snapshots/*
  as_user "bash $HERE/warm.sh $G0 $L/warm.log"
  step warm-root
  # The tile AMI loads this export; build-ami.sh uploads it with a fresh presigned URL.
  as_user "podman save --format oci-archive localhost/fcvm-renderer:fleet -o /mnt/fcvm-btrfs/renderer.oci.tar"
  # The agent runs as root (routed VMs): root's podman store needs the image. Its fcvm, the one
  # installed above, reads the config installed beside it.
  podman load -q -i /mnt/fcvm-btrfs/renderer.oci.tar
  # One GPU VM as root, launched as the agent launches a slot: the pre-start snapshot the
  # agent's restores hit, and the list of root volume files the launch read, which bake adds to
  # the boot's prefetch list.
  bash "$HERE/warm-root.sh" "$G0" "$S/launch-files.list"
  step potato-image
  # Potato mode (docs/fleet/ARCHITECTURE.md, "Potato mode"): the player image, in root's store
  # for the agent (--potato-players). The agent makes its player snapshot when it starts.
  as_user "cd $SRC && make potato-image POTATO_IMAGE=localhost/fcvm-potato:fleet"
  as_user "podman save --format oci-archive localhost/fcvm-potato:fleet -o /mnt/fcvm-btrfs/potato.oci.tar"
  podman load -q -i /mnt/fcvm-btrfs/potato.oci.tar
  rm -f /mnt/fcvm-btrfs/potato.oci.tar
  step starts-image
  # Starts mode: the vsock ping/state guest image, in root's store for the agent (--starts-image).
  # The starts-demo child makes its base snapshot when it starts.
  as_user "cd $SRC && make starts-image STARTS_IMAGE=localhost/fcvm-starts:fleet"
  as_user "podman save --format oci-archive localhost/fcvm-starts:fleet -o /mnt/fcvm-btrfs/starts.oci.tar"
  podman load -q -i /mnt/fcvm-btrfs/starts.oci.tar
  rm -f /mnt/fcvm-btrfs/starts.oci.tar
  # The rate is this host's: it shares its cores with the wall and the other modes, and shows the
  # board while no Starts host serves (it is booting, say, or EC2 has none to give). At 300 the CPUs
  # were 87 to 91% busy and every Potato ring dropped on its first lap (#2913).
  printf 'STARTS_AGENT_ARGS="--starts-image localhost/fcvm-starts:fleet --starts-rate 150"\n' > /etc/fcvm-fleet/starts.env
  step minecraft-image
  # Minecraft mode: the tile image, in root's store for the agent (--minecraft), started after
  # the checkout. The agent makes its gold snapshot when it starts.
  bg_wait fleet-ami-minecraft-image "$L/minecraft-image.log"
  podman image exists localhost/fcvm-minecraft:fleet || { echo "root's store has no localhost/fcvm-minecraft:fleet"; exit 1; }
  # minecraft.env says the servers carry the public join limits only when the tree the image was
  # built from has them: the agent's per-source FCVM-MC-JOIN chain (#1844) and Pumpkin's player cap
  # and login timeout. The host bootstrap's Java guard (ejc3/aws modules/fcvm-fleet-region) opens
  # TCP 25565 on an image off its list only with this line. An empty file says nothing.
  limits=
  if grep -qF '"--connlimit-above",' "$SRC/src/fleet/agent/joinguard.rs" &&
    grep -qF '"--hashlimit-above",' "$SRC/src/fleet/agent/joinguard.rs" &&
    grep -qF 'pub const MAX_PLAYERS: u32' "$SRC/fleet/minecraft/src/pumpkin.rs" &&
    grep -qF 'pub const LOGIN_TIMEOUT_SECS: u64' "$SRC/fleet/minecraft/src/pumpkin.rs"; then
    limits='MINECRAFT_JOIN_LIMITS=enforced\n'
  fi
  # It also says how many servers the image's agent runs on one host, when its Minecraft range of
  # fleet/published-ports.json is not published (each server's IPv4 path is the front on 443,
  # #2119). The host bootstrap gives --minecraft past 4 only to an image with this line: an agent
  # from before it published 4 Minecraft ports and refuses a fifth server.
  servers=$(jq -r '[.gpu_host_ipv4.ranges[] | select(.mode == "minecraft" and .published == false) | .count] | first // empty' "$SRC/fleet/published-ports.json")
  [ -z "$servers" ] || limits="${limits}MINECRAFT_SERVERS_MAX=$servers\n"
  printf "$limits" > /etc/fcvm-fleet/minecraft.env
  step phone-profile
  # Phones (docs/fleet/ARCHITECTURE.md, "Phones mode"): the phone profile, the emulator and the
  # system image built from source, and Robot Park, built with the AOSP build's tools.
  as_user "cd $SRC && make setup-phone" | tee "$S/setup-phone.txt"
  step phone-emulator
  as_user "cd $SRC && make phone-emulator"
  step phone-system
  as_user "cd $SRC && ./scripts/phone/aosp.sh"
  step phone-apps
  as_user "cd $SRC && ./scripts/phone/app.sh"
  # the phones' web browser (scripts/phone/browser.sh: a pinned release, checked by SHA-256)
  as_user "cd $SRC && ./scripts/phone/browser.sh"
  step phone-image
  as_user "cd $SRC && make -C fleet/phone image TAG=fleet"
  as_user "podman save --format oci-archive localhost/fcvm-phone:fleet -o /mnt/fcvm-btrfs/phone.oci.tar"
  podman load -q -i /mnt/fcvm-btrfs/phone.oci.tar
  rm -f /mnt/fcvm-btrfs/phone.oci.tar
  step phone-warm
  G1=
  for d in /sys/bus/pci/drivers/vfio-pci/[0-9a-f][0-9a-f][0-9a-f][0-9a-f]:*; do [ "${d##*/}" = "$G0" ] || { G1=${d##*/}; break; }; done
  bash "$HERE/warm-phone.sh" "$G0" "$G1" "$(as_user "cd $SRC && ./scripts/phone/aosp.sh --root-path")" \
    "$(as_user "cd $SRC && ./scripts/phone/emulator.sh --path")" "$(as_user "cd $SRC && ./scripts/phone/app.sh --apk-path")" \
    /etc/fcvm-fleet/phone.env "$(as_user "cd $SRC && ./scripts/phone/browser.sh --apk-path")"
  step windows-image
  # Windows sandboxes (docs/fleet/windows-sandboxes.md): the image and the bridge. The image is
  # installed here, from Microsoft's evaluation media, so every host image carries a new
  # installation and its 180-day evaluation starts at this build; it is built as root, the user
  # the agent runs fcvm as, and its files are root's alone (mode 0600). It started after the
  # checkout.
  bg_wait fleet-ami-windows-image "$L/windows-image.log"
  WIN_IMAGE=$(grep -E '^/mnt/fcvm-btrfs/windows/image-[0-9a-f]+$' "$L/windows-image.log" | tail -n 1)
  [ -d "$WIN_IMAGE" ] || { echo "the Windows image build named no image directory"; exit 1; }
  # The store carries the installation windows.env names and no other. A base image's
  # installation of an earlier recipe stays beside a new one otherwise, and every host
  # restores both: on 2026-12-19 the windows directory held 87 GB against 41 GB, and the
  # packed store was 33.1 GB against 24.5 GB.
  for d in /mnt/fcvm-btrfs/windows/image-*; do
    [ "$d" = "$WIN_IMAGE" ] || { echo "removing the Windows installation $d, which windows.env does not name"; rm -rf "$d"; }
  done
  step windows-bridge
  as_user "cd $SRC && make -C fleet/windows bridge-image TAG=fleet"
  # windows.env says the bridge refuses /still on the public ports (ejc3/fcvm#1839) only when the
  # tree the bridge image was built from carries both halves: the bridge's override and the
  # server's 404 for it (CI's bridge and renderer host tests run them on every main commit the
  # factory builds). The host bootstrap (ejc3/aws modules/fcvm-fleet-region) starts Windows on an
  # image off its allowlist only with this line.
  still=
  if grep -qF 'bool allows_fleet_still() const override { return false; }' "$SRC/fleet/windows/bridge/bridge.h" &&
    grep -qF 'if (fleet() && !p_.allows_fleet_still()) return respond(c, 404, "Not Found", "");' "$SRC/fleet/renderer/src/server.cpp"; then
    still='WINDOWS_BRIDGE_STILL=refused\n'
  fi
  jq -r '"windows image \(.id): installed \(.installed_at), evaluation expires \(.eval_expires)"' "$WIN_IMAGE/manifest.json"
  as_user "podman save --format oci-archive localhost/fcvm-windows-bridge:fleet -o /mnt/fcvm-btrfs/windows-bridge.oci.tar"
  podman load -q -i /mnt/fcvm-btrfs/windows-bridge.oci.tar
  rm -f /mnt/fcvm-btrfs/windows-bridge.oci.tar
  printf 'WINDOWS_AGENT_ARGS="--windows-image %s --windows-bridge-image localhost/fcvm-windows-bridge:fleet"\n'"$still" "$WIN_IMAGE" \
    > /etc/fcvm-fleet/windows.env
  cat /etc/fcvm-fleet/windows.env
  step renderer-export
  zstd -q -T0 -f --rm /mnt/fcvm-btrfs/renderer.oci.tar -o /mnt/fcvm-btrfs/renderer.oci.tar.zst
  sha256sum /mnt/fcvm-btrfs/renderer.oci.tar.zst | tee "$S/renderer.sha256"
  as_user "podman image inspect localhost/fcvm-renderer:fleet --format '{{.Id}}'" | tee "$S/renderer.id"
  ;;
bake)
  step units
  bash "$HERE/../common/install-ip-options.sh"
  pkill -TERM -x fcvm || true; sleep 2
  install -m 0755 "$HERE/warm.sh" "$HERE/store.sh" "$HERE/s3-cat.py" "$HERE/warm-root.sh" "$HERE/warm-phone.sh" "$HERE/log-ship.py" /usr/local/lib/fcvm-fleet/
  install -m 0644 "$HERE/fcvm-fleet-agent.service" "$HERE/fcvm-fleet-log-ship.service" /etc/systemd/system/
  systemctl daemon-reload
  systemctl enable fcvm-fleet-log-ship.service
  # The pieces boot-init.c reads at boot: the boot's own reads (recorded at the build phase's
  # start), then the files a GPU VM launch reads (warm-root.sh), which the agent's first launches
  # after a wake need. boot-list.py refuses a boot list without the store's tools unless the
  # build env (sourced, not exported) sets BOOT_LIST_WITHOUT_STORE=1 for a lineage's first image.
  BOOT_LIST_WITHOUT_STORE="${BOOT_LIST_WITHOUT_STORE:-}" python3 "$HERE/boot-list.py" assemble "$S/boot-pieces.list" "$S/launch-files.list" /etc/fcvm-fleet/boot-prefetch.list
  grep -q 'init=/usr/local/lib/fcvm-fleet/boot-init' /proc/cmdline && [ -x /usr/local/lib/fcvm-fleet/boot-init ] ||
    { echo "this boot did not start from /usr/local/lib/fcvm-fleet/boot-init (prep installs it)"; exit 1; }
  [ -s /etc/fcvm-fleet/phone.env ] || { echo "no /etc/fcvm-fleet/phone.env: run the build phase (warm-phone.sh)"; exit 1; }
  [ -s /etc/fcvm-fleet/windows.env ] || { echo "no /etc/fcvm-fleet/windows.env: run the build phase (the Windows image)"; exit 1; }
  step prune
  # Where the store's parts are fetched at boot (<prefix><part>.tar.zst); they are uploaded
  # there after bake (fleet/ami/README.md).
  if [ -n "${STORE_S3_PREFIX:-}" ]; then
    printf 'STORE_S3_REGION=%s\nSTORE_S3_BUCKET=%s\nSTORE_S3_PREFIX=%s\n' "$STORE_S3_REGION" "$STORE_S3_BUCKET" "$STORE_S3_PREFIX" > /etc/fcvm-fleet/store.env
  fi
  bash "$HERE/store-prune.sh" /mnt/fcvm-btrfs "$S/setup-gpu.txt" "$S/setup-phone.txt"
  # What a host needs to run GPU VMs without building: everything in the store except
  # per-VM and per-run state, build caches and downloads that only setup reads.
  cd /mnt/fcvm-btrfs
  du -sh --apparent-size ./* 2>/dev/null | sort -h | tee "$S/store-du.txt"
  # STORE_PARTS parts, extracted at once at boot (store.sh). store-pack.py writes them with
  # --format=posix, which keeps modification times to the nanosecond. fcvm keys the snapshot
  # cache by each driver and overlay image's SHA-256 and caches that digest in
  # version-cache/ under the image's path, mtime and length, so with whole-second mtimes a
  # host would hash the images again on its first GPU VM (#1219).
  # Images a build left untagged, in root's podman store and the build user's: a build from a
  # base image inherits the base's and adds its own, every generation. On 2026-11-13 they filled
  # the 61 GB root while this phase packed part 10 of 16 (the 9993fb79 build: 66 untagged images
  # in the user's store, 15 GB of it with the CUDA base), so the packed store, which is written to
  # the root, no longer fit. Tagged images stay, the renderer's base and this build's own among
  # them, and so do the phone app's build image of this checkout's Containerfile; the others go.
  podman image prune -f >/dev/null
  as_user "podman image prune -f >/dev/null"
  # Build-only state no host reads: the compiler cache (4.1 GB on the cad0ddad image). Every
  # byte left on the root is hydrated from the snapshot when a host first reads it, and it
  # leaves the pack less room.
  rm -rf "$UH/.cache/sccache"
  app=$(sha256sum "$SRC/fleet/phone-app/Containerfile" | cut -c1-16)
  as_user "podman images --format '{{.Repository}}:{{.Tag}}' | grep '^localhost/fcvm-phone-app-build:' | grep -vx 'localhost/fcvm-phone-app-build:$app' | xargs -r podman rmi >/dev/null"
  df -h / | tee "$S/root-before-pack.txt"
  step pack
  rm -rf /var/lib/fcvm-fleet/store
  # A snapshot's disk-shards/ holds eight reflinks of its disk.raw (src/storage/disk.rs). They
  # share its blocks here, but a pack reads each as a disk of its own and a host would restore
  # eight more full disks. A clone uses disk.raw itself where the directory is missing.
  python3 "$HERE/store-pack.py" /mnt/fcvm-btrfs /var/lib/fcvm-fleet/store "${STORE_PARTS:-16}" \
      --exclude=./vm-disks --exclude=./state --exclude=./cache --exclude='./cargo-target*' \
      --exclude=./renderer.oci.tar --exclude=./renderer.oci.tar.zst --exclude='./*.lock' \
      --exclude='./android-emulator/*/src' --exclude='./android-aosp/*/.downloads' \
      --exclude='./snapshots/*/disk-shards' \
      --exclude=./windows/src
  ls -la /var/lib/fcvm-fleet/store
  # Each part goes to S3 in one presigned PUT, which S3 refuses above 5 GiB; a host whose
  # S3 restore fails falls back to the AMI's copy, which took 1006 s against 78 s (2026-10-24).
  for f in /var/lib/fcvm-fleet/store/*.tar.zst; do
    [ "$(stat -c %s "$f")" -lt $((5 * 1024 * 1024 * 1024)) ] || { echo "$f is 5 GiB or more: one PUT cannot upload it"; exit 1; }
  done
  step clean
  # The user's rootless podman storage keeps the renderer image (the store holds its export).
  # The Rust toolchain only builds (2.9 GB with ~/.cargo); no host runs cargo, and prep and
  # build install it again when a builder's base image has none. Nor does a host read the
  # build's journal.
  rm -rf "$UH/.cargo" "$UH/.rustup"
  journalctl --rotate >/dev/null 2>&1 || true
  journalctl --vacuum-time=1s >/dev/null 2>&1 || true
  rm -f "$SRC/target"
  rm -rf "$S/cargo-carry" "$S/cargo-carry.tmp"
  $APT clean
  cloud-init clean --logs --seed
  rm -f /var/lib/fcvm-fleet/log-ship.json
  truncate -s 0 /etc/machine-id
  rm -f /var/lib/fleet-ami/env
  # Every boot empties /tmp (systemd-tmpfiles-setup, `D /tmp`), and the store waits for it
  # (nss-lookup.target after systemd-resolved after tmpfiles-setup), on a root volume whose
  # blocks come from S3 on first read. The 67d383ea image kept the gpu kernel's build tree
  # there (/tmp/kernel-build-gpu-*, 210,696 files): 40.7 s of every boot, against 1.7 s for
  # the same pass over the 7f5fb7e6 image's volume. Empty both here, where it costs nothing.
  find /tmp /var/tmp -mindepth 1 -delete
  sync
  root_has_room
  ;;
*) echo "unknown phase $PHASE"; exit 2 ;;
esac
echo "== $PHASE done $(date -u +%FT%TZ)"
touch "$S/$PHASE.done"
