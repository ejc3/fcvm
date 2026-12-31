#!/usr/bin/env bash
# Run the unit tests of a Firecracker checkout: scripts/test-firecracker.sh DIR [nextest options].
#
# Many of its tests make network taps, which takes root. Each test also gets a network namespace
# of its own: in the host's, the host's network puts packets of its own on the taps, and a test
# that expects its packet there gets another one. Linking takes a libseccomp.a: the one that
# `fcvm setup` keeps in the store, unless RUSTFLAGS names another.
set -euo pipefail
[ -f "${1:-}/src/vmm/Cargo.toml" ] || { echo "usage: $0 FIRECRACKER_CHECKOUT [nextest options]" >&2; exit 2; }
cd "$1"; shift
for tool in cargo-nextest sudo setpriv unshare prlimit; do
    command -v "$tool" >/dev/null || { echo "BLOCKED: $tool is missing" >&2; exit 2; }
done
if [ -z "${RUSTFLAGS:-}" ]; then
    archive=$(ls -t "${FCVM_ASSETS_DIR:-/mnt/fcvm-btrfs}"/libseccomp/*/libseccomp.a 2>/dev/null | head -1 || true)
    [ -n "$archive" ] || { echo "BLOCKED: no libseccomp.a in the store; run 'make setup-fcvm' or set RUSTFLAGS" >&2; exit 2; }
    export RUSTFLAGS="-L $(dirname "$archive")"
fi
target=$(rustc -vV | sed -n 's/^host: //p')
runner="CARGO_TARGET_$(tr 'a-z-' 'A-Z_' <<<"$target")_RUNNER"
# setpriv: a test must not outlive the sudo that nextest kills (scripts/root-test-runner.sh).
export "$runner=sudo -E setpriv --pdeathsig KILL unshare --net prlimit --nofile=65536"
exec cargo nextest run -p vmm --lib --no-fail-fast "$@"
