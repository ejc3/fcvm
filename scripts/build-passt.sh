#!/bin/bash
# Build the same upstream commit as rootfs-config.toml, plus the patches fcvm
# carries. This commit includes the addr_seen fix for #661, the earlier
# netlink neighbour-sync fix, and the fix that keeps -a, -g and -n on a host
# without IPv4. The checksum verifies the immutable upstream archive.
#
# Local patches (passt-*.patch, kept next to this script) are applied on top, in order:
#   - passt-flow-log-null-flow.patch: flow_log_() no longer reads the state of a
#     NULL flow, so udp_sock_errs() on a published UDP port's listening socket
#     does not crash pasta on a socket error. Prepared for upstream; git format-patch
#     output, unchanged.
#   - passt-no-neigh-notify.patch: --no-neigh-notify, for the pastas of a namespace
#     pool (fcvm netpool serve).
#   - passt-control-1..4-*.patch: a reset over the control socket, for the same
#     pastas (src/network/pesto.rs), as a series prepared for upstream (git
#     format-patch output, unchanged): forgetting the guest (every flow closed,
#     the guest addresses as at start), an asynchronous control socket, a request
#     code with a reset request answered by a status byte (protocol version 4),
#     and tests for them in passt's test/ framework.
set -euo pipefail

PASST_COMMIT="a39d958da8eb1ca6b582648f328408623f0a04e4"
# The same archive from two places, tried in order. passt.top refused TLS
# handshakes from the runners for hours on 2026-09-24 (#1008), so the first
# copy is a release asset of this repository; scripts/publish-passt-archive.sh
# uploads it when the pin moves. The checksum, not the host, decides what is
# built.
PASST_TARBALL_URLS="https://github.com/ejc3/fcvm/releases/download/passt-${PASST_COMMIT:0:12}/passt-${PASST_COMMIT}.tar.xz https://passt.top/passt/snapshot/passt-${PASST_COMMIT}.tar.xz"
PASST_TARBALL_SHA256="156080a3260005ca99f428caa800c52e7e326d49ef55d9d8783992a01715eff3"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PASST_PATCHES=(
    "$SCRIPT_DIR/passt-flow-log-null-flow.patch"
    "$SCRIPT_DIR/passt-no-neigh-notify.patch"
    "$SCRIPT_DIR/passt-control-1-forget-guest.patch"
    "$SCRIPT_DIR/passt-control-2-async-conf-socket.patch"
    "$SCRIPT_DIR/passt-control-3-reset-request.patch"
    "$SCRIPT_DIR/passt-control-4-reset-test.patch"
)
# Key the kept source on the tarball and patch contents so a tree from an older
# pin or patch set is never picked up.
BUILD_FINGERPRINT="$({ echo "$PASST_TARBALL_SHA256"; cat "${PASST_PATCHES[@]}"; } | sha256sum | cut -c1-12)"
BUILD_DIR="${BUILD_DIR:-/tmp/passt-build-${BUILD_FINGERPRINT}}"

# fetch_archive <dest> <sha256> <url...>
#
# Download the archive to <dest> from the first URL that serves it with
# <sha256>. Each URL gets three attempts, PASST_FETCH_RETRY_DELAY seconds apart
# (doubling), so a dropped TLS handshake costs a retry instead of the job.
fetch_archive() {
    local dest="$1" sha256="$2" url attempt delay
    shift 2
    for url in "$@"; do
        delay="${PASST_FETCH_RETRY_DELAY:-2}"
        for attempt in 1 2 3; do
            if curl -fsSL --connect-timeout 20 --max-time 600 -o "$dest" "$url" &&
                echo "$sha256  $dest" | sha256sum -c --status -; then
                return 0
            fi
            echo "==> passt archive: attempt $attempt of $url failed" >&2
            rm -f "$dest"
            [ "$attempt" = 3 ] || sleep "$delay"
            delay=$((delay * 2))
        done
    done
    echo "==> passt archive: no source served sha256 $sha256: $*" >&2
    return 1
}

# fill_build_dir <kept> <build> <urls> <sha256> [patch...]
#
# <urls> is a space-separated list, tried in order by fetch_archive.
#
# Fill <build>, an empty directory only this run uses, with the verified and
# patched source.
#
# <kept> holds that source between runs, so a later run needs no download. A tree
# gets that name in one rename, after it has been verified, patched and marked,
# and is never written to afterwards. A directory under that name that carries
# the mark is therefore a finished tree. Anything else under it is neither
# trusted nor touched. A run that is killed leaves directories under names of its
# own, which no run looks up. When two runs fetch at once, both rename: the
# second rename fails, because the name then holds a directory that is not empty,
# and that run removes its copy. No lock is involved.
#
# Nothing is built in <kept>: two runs of make in one directory would each remove
# and rewrite the binaries the other is about to install.
fill_build_dir() {
    local kept="$1" build="$2" urls="$3" sha256="$4" complete=".fcvm-source-complete" stage p
    shift 4
    if [ -f "$kept/$complete" ]; then
        cp -a "$kept/." "$build/"
        return
    fi
    # shellcheck disable=SC2086 # the URL list is split on spaces on purpose
    fetch_archive "$build/passt.orig.tar.xz" "$sha256" $urls
    tar -xJf "$build/passt.orig.tar.xz" -C "$build" --strip-components=1
    for p in "$@"; do
        patch -p1 -d "$build" < "$p"
    done
    touch "$build/$complete"
    # Keeping the source saves the next run a download. A run that cannot keep it
    # still builds.
    stage="$(mktemp -d "$kept.stage.XXXXXXXX")"
    if ! { cp -a "$build/." "$stage/" && mv -T "$stage" "$kept" 2>/dev/null; }; then
        rm -rf "$stage"
        [ -f "$kept/$complete" ] ||
            echo "==> Not keeping the source: $kept is not a finished tree and is left alone" >&2
    fi
}

echo "==> Building passt from upstream commit ${PASST_COMMIT}..."

mkdir -p "$(dirname "$BUILD_DIR")"
RUN_DIR="$(mktemp -d "${BUILD_DIR}.build.XXXXXXXX")"
trap 'rm -rf "$RUN_DIR"' EXIT
fill_build_dir "$BUILD_DIR" "$RUN_DIR" "$PASST_TARBALL_URLS" "$PASST_TARBALL_SHA256" "${PASST_PATCHES[@]}"

cd "$RUN_DIR"
make -j"$(nproc)" VERSION="$PASST_COMMIT"

# Install (atomic rename avoids ETXTBSY when pasta/passt are running)
for bin in pasta passt; do
    sudo cp "$bin" "/usr/local/bin/${bin}.tmp.$$"
    sudo mv -f "/usr/local/bin/${bin}.tmp.$$" "/usr/local/bin/${bin}"
done
echo "==> Installed pasta $(./pasta --version 2>&1 | head -1) to /usr/local/bin/"
