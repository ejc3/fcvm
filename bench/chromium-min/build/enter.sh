#!/bin/bash
# enter.sh COMMAND...: the container's first process. Registers a current x86-64 emulator for this container's own user namespace only (Linux 6.7 and later keep such registrations apart), then gives up every capability and runs COMMAND.
# The emulator the machine itself has registered (8.2.2) crashes on rustc and bindgen; that registration is left as it is.
set -euo pipefail
mkdir -p /run/binfmt; mount -t binfmt_misc none /run/binfmt
printf '%s' ':x64:M::\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00:\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff:/b/qemu/qemu-x86_64:F' > /run/binfmt/register
exec setpriv --reuid "$BUILD_UID" --regid "$BUILD_UID" --clear-groups --bounding-set=-all --inh-caps=-all --no-new-privs "$@"
