#!/usr/bin/env bash
# The machine's side of box.py. setup.sh: packages, limits and the store; `build ARM`: an fcvm tree; `kernel ARM`: fcvm's
# host kernel; `store`: after a reboot, the store and what a reboot forgets. Each prints its own -DONE line last.
set -euxo pipefail
STORE=/mnt/fcvm-btrfs

# A store on the first local disk, or in memory where there is none. bench/results/store.txt says which.
make_store() {
  mountpoint -q $STORE && return
  sudo mkdir -p $STORE
  if [ -e ~/bench/store-uuid ]; then # the disk's name can change over a reboot, and it can come up late
    for _ in $(seq 30); do sudo mount -U "$(cat ~/bench/store-uuid)" $STORE && return; sleep 2; done
  fi
  local root disk hold m
  root=$(lsblk -no PKNAME "$(findmnt -no SOURCE /)")
  disk=$(lsblk -dno NAME,MODEL | awk -v root="$root" '/Instance Storage/ && $1 != root {print "/dev/"$1; exit}')
  if [ -n "$disk" ]; then
    # The launch may have joined the local disks into an array; nothing is on it.
    for hold in $(ls "/sys/block/${disk#/dev/}/holders"); do
      for m in $(lsblk -no MOUNTPOINT "/dev/$hold"); do sudo umount "$m"; done
      case $hold in md*) sudo mdadm --stop "/dev/$hold" ;; dm-*) sudo dmsetup remove "/dev/$hold" ;; esac
    done
    for m in $(lsblk -no MOUNTPOINT "$disk"); do sudo umount "$m"; done
    sudo wipefs -q -a "$disk"; sudo mkfs.btrfs -q -f "$disk"; sudo mount -o noatime "$disk" $STORE
    findmnt -no UUID $STORE > ~/bench/store-uuid
  else
    sudo mkdir -p /mnt/ramstore; sudo mount -t tmpfs -o size=60% tmpfs /mnt/ramstore
    sudo truncate -s "$(df --output=avail -B1 /mnt/ramstore | tail -1)" /mnt/ramstore/store.img
    sudo mkfs.btrfs -q -f /mnt/ramstore/store.img; sudo mount -o loop,noatime /mnt/ramstore/store.img $STORE
  fi
}

prepare_store() {
  make_store
  sudo chown "$(id -un):$(id -gn)" $STORE
  findmnt -no FSTYPE $STORE | grep -qx btrfs
  { lsblk -o NAME,FSTYPE,SIZE,MOUNTPOINT,MODEL; findmnt -no SOURCE,FSTYPE,OPTIONS $STORE; } > ~/bench/results/store.txt
}

case ${1:-setup} in
setup)
  sudo systemctl disable --now unattended-upgrades apt-daily.timer apt-daily-upgrade.timer || true
  sudo usermod -aG kvm "$(id -un)"
  printf '%s\n' kernel.unprivileged_userns_clone=1 kernel.apparmor_restrict_unprivileged_userns=0 vm.unprivileged_userfaultfd=1 \
    'net.ipv4.ping_group_range=0 2147483647' fs.inotify.max_user_instances=65536 fs.inotify.max_user_watches=4194304 kernel.pid_max=4194304 \
    kernel.threads-max=4194304 vm.max_map_count=1048576 net.ipv4.neigh.default.gc_thresh3=65536 net.ipv6.neigh.default.gc_thresh3=65536 \
    net.core.somaxconn=65535 | sudo tee /etc/sysctl.d/99-fcvm.conf
  sudo sysctl -e -p /etc/sysctl.d/99-fcvm.conf
  export DEBIAN_FRONTEND=noninteractive
  sudo -E apt-get -o DPkg::Lock::Timeout=900 update -q
  # The second line is what building fcvm's host kernel needs.
  sudo -E apt-get -o DPkg::Lock::Timeout=900 install -y -q build-essential git jq qemu-utils busybox-static pkg-config libssl-dev clang cmake make \
    bc bison flex libelf-dev libdw-dev dwarves debhelper rsync kmod cpio patch zstd \
    podman skopeo uidmap slirp4netns fuse3 passt btrfs-progs xfsprogs libseccomp-dev musl-tools sysstat numactl bpftrace strace iptables autoconf automake libtool
  grep -Eq '^[[:space:]]*user_allow_other[[:space:]]*$' /etc/fuse.conf || echo user_allow_other | sudo tee -a /etc/fuse.conf
  printf '%s\n' '* soft nofile 1048576' '* hard nofile 1048576' '* soft nproc unlimited' '* hard nproc unlimited' | sudo tee /etc/security/limits.d/99-fcvm.conf
  sudo mkdir -p /etc/systemd/system/user-.slice.d
  printf '[Slice]\nTasksMax=infinity\n' | sudo tee /etc/systemd/system/user-.slice.d/99-tasks.conf
  sudo systemctl daemon-reload
  [ -x ~/.cargo/bin/cargo ] || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y -q
  prepare_store
  echo SETUP-DONE ;;
build)
  set +x; . ~/.cargo/env; set -x
  src=~/bench/src/$2; rm -rf "$src"; mkdir -p "$src"; tar -C "$src" -xf ~/bench/"$2".tar; cd "$src"
  git init -q .; git add -A; git -c user.name=bench -c user.email=bench@example.com commit -qm "$2"
  make build
  sha256sum target/release/fcvm target/release/fc-agent > ~/bench/results/"$2".sha256
  echo BUILD-DONE ;;
kernel)
  cd ~/bench/src/"$2"; mkdir -p $STORE/kernel-build # /tmp is too small for it
  sudo -E env FCVM_HOST_KERNEL_BUILD_DIR=$STORE/kernel-build TMPDIR=$STORE/kernel-build ./target/release/fcvm setup \
    --kernel-profile nested --build-kernels --install-host-kernel --config "$PWD/rootfs-config.toml"
  ls /boot | grep -e '-fcvm-'
  echo KERNEL-DONE ;;
store)
  prepare_store
  [ -e /dev/userfaultfd ] || sudo mknod /dev/userfaultfd c 10 126
  sudo chmod 666 /dev/userfaultfd
  { uname -r; nproc; lscpu | grep -E 'Model name|NUMA'; free -g; uptime; } > ~/bench/results/machine.txt
  echo STORE-DONE ;;
esac
