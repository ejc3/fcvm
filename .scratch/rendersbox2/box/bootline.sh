#!/bin/bash
# bootline.sh SRC: GRUB's boot line as fleet/ami/renders/build.sh prep writes it, renders.conf's RENDERS_BOOT_PARAMS
# in place of the host kernel's own boot_args, then update-grub.
set -euo pipefail
. "$1/fleet/ami/renders/renders.conf"
printf '# fcvm renders host: the recorded campaign'"'"'s boot line (renders.conf)\nGRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT %s"\n' \
  "$RENDERS_BOOT_PARAMS" | sudo tee /etc/default/grub.d/99-fcvm.cfg
sudo update-grub
