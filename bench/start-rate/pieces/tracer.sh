#!/usr/bin/env bash
# Prints the path of the bpftrace script to use on this kernel: kernel.bt needs the running
# kernel's BTF (fentry and fexit), kernel-kprobe.bt does not. The choice goes to stderr.
# FCVM_BTF_PATH names the BTF file to look for (default /sys/kernel/btf/vmlinux).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
btf=${FCVM_BTF_PATH:-/sys/kernel/btf/vmlinux}
if [ -e "$btf" ]; then
  echo "tracer: kernel.bt (BTF at $btf)" >&2
  echo "$here/kernel.bt"
else
  echo "tracer: kernel-kprobe.bt (no BTF at $btf; rtnl_mutex part only, see its header)" >&2
  echo "$here/kernel-kprobe.bt"
fi
