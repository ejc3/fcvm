#!/bin/bash
# install-fcvm.sh RELEASE DEST: install a `make build`'s fcvm and fc-agent from RELEASE (the
# build's target/release, symlinks resolved) into DEST, with the config that build wrote for
# them beside the installed fcvm (DEST/build-config).
#
# `make build` writes its config beside its own binary and no longer to ~/.config/fcvm (#2288),
# and fcvm reads the config beside its binary before any user's (src/setup/rootfs.rs,
# find_config_file). An fcvm installed without it reads whatever ~/.config/fcvm the machine
# holds: on a builder from an earlier image that is the earlier build's, and on 2026-12-12 the
# host build's warm VM failed on one written on 2026-12-02 (ejc3/aws#1315). A build whose config
# is missing fails here instead.
#
# The checkout's path is installed the same way (build-config/checkout, which `make build` writes).
# The gpu and phone profiles have no published kernel, so fcvm names theirs by hashing files of the
# checkout, and it is started from other directories (warm.sh, warm-root.sh, the agent's unit).
set -euo pipefail
RELEASE=$1; DEST=$2
# fcvm finds fc-agent (the guest agent, musl) beside its own executable.
for b in fcvm fc-agent; do install -m 0755 "$RELEASE/$b" "$DEST/$b"; done
install -D -m 0644 "$RELEASE/build-config/rootfs-config.toml" "$DEST/build-config/rootfs-config.toml"
install -m 0644 "$RELEASE/build-config/checkout" "$DEST/build-config/checkout"
