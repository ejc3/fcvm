#!/bin/bash
# install-fcvm.sh RELEASE DEST: install a `make build`'s fcvm and fc-agent from RELEASE (the
# build's target/release, symlinks resolved) into DEST, with the files that build wrote for
# them beside the installed fcvm: DEST/build-config/rootfs-config.toml and
# DEST/build-config/checkout.
#
# `make build` writes its config beside its own binary and no longer to ~/.config/fcvm (#2288),
# and fcvm reads the config beside its binary before any user's (src/setup/rootfs.rs,
# find_config_file). An fcvm installed without it reads whatever ~/.config/fcvm the machine
# holds: on a builder from an earlier image that is the earlier build's, and on 2026-12-12 the
# host build's warm VM failed on one written on 2026-12-02 (ejc3/aws#1315).
#
# `checkout` names the source checkout the build came from. fcvm no longer compiles that path
# in (#2626); it reads this file to find the checkout when run from outside it
# (src/setup/kernel.rs, find_repo_root), and an unpublished kernel profile such as gpu.amd64
# hashes its build_inputs from that checkout. Without it, every `fcvm podman run
# --kernel-profile gpu` from outside the checkout (warm.sh, and a booted host's agent) fails with
# "kernel build_inputs pattern 'kernel/gpu-x86.conf' matched no files" (#2702).
#
# A build missing either file fails here instead.
set -euo pipefail
RELEASE=$1; DEST=$2
# fcvm finds fc-agent (the guest agent, musl) beside its own executable.
for b in fcvm fc-agent; do install -m 0755 "$RELEASE/$b" "$DEST/$b"; done
for f in rootfs-config.toml checkout; do
  install -D -m 0644 "$RELEASE/build-config/$f" "$DEST/build-config/$f"
done
