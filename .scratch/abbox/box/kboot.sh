#!/bin/bash
# kboot.sh M VER: make GRUB boot the installed kernel VER by default (GRUB_DEFAULT, as fcvm's install-host-kernel
# writes it), with renders.conf's boot line (bootline.sh), and check the entry GRUB will boot with M's
# scripts/grub-boot-kernel.sh before anyone reboots.
set -euo pipefail
M=$1; VER=$2; H=$(dirname "$(readlink -f "$0")")
[ -e "/boot/vmlinuz-$VER" ] || { echo "no /boot/vmlinuz-$VER"; exit 1; }
sudo sed -i "s|^GRUB_DEFAULT=.*|GRUB_DEFAULT=\"Advanced options for Ubuntu>Ubuntu, with Linux $VER\"|" /etc/default/grub
grep -q '^GRUB_DEFAULT=' /etc/default/grub || echo "GRUB_DEFAULT=\"Advanced options for Ubuntu>Ubuntu, with Linux $VER\"" | sudo tee -a /etc/default/grub
grep -h '^GRUB_DEFAULT' /etc/default/grub /etc/default/grub.d/*.cfg 2>/dev/null || true
bash "$H/bootline.sh" "$M"
got=$(sudo bash "$M/scripts/grub-boot-kernel.sh")
[ "$got" = "$VER" ] || { echo "GRUB will boot '$got', not $VER"; exit 1; }
echo "GRUB boots $VER next"
