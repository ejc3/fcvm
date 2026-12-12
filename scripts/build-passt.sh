#!/bin/bash
# Build and install the pasta `fcvm setup` builds: the archive rootfs-config.toml's
# [pasta] section pins, which is upstream commit PASST_COMMIT with fcvm's carried
# patches applied (scripts/publish-passt-archive.sh makes and uploads it; the
# patches are listed there). The checksum verifies the archive, and nothing is
# patched here. The commit includes the addr_seen fix for #661, the earlier netlink
# neighbour-sync fix, the fix that keeps -a, -g and -n on a host without IPv4, and
# the fix that keeps flow_log_() from reading the state of a NULL flow (e055de0).
set -euo pipefail

PASST_COMMIT="f65ebe0cb0ae6f7c1cfa75721b749c4a8368d919"
# A release asset of this repository: passt.top serves only the unpatched snapshot.
PASST_TARBALL_URLS="https://github.com/ejc3/fcvm/releases/download/passt-${PASST_COMMIT:0:12}/passt-${PASST_COMMIT}-fcvm-27720e36dd54.tar.xz"
PASST_TARBALL_SHA256="31b880a7f1758688b11c7944979a04a6ec509a155ae00bc18db87676cb44adb4"
# Key the kept source on the archive so a tree from an older pin or patch set is
# never picked up.
BUILD_DIR="${BUILD_DIR:-/tmp/passt-build-${PASST_TARBALL_SHA256:0:12}}"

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

# fill_build_dir <kept> <build> <urls> <sha256>
#
# <urls> is a space-separated list, tried in order by fetch_archive.
#
# Fill <build>, an empty directory only this run uses, with the verified source.
#
# <kept> holds that source between runs, so a later run needs no download. A tree
# gets that name in one rename, after it has been verified, extracted and marked,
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
    local kept="$1" build="$2" urls="$3" sha256="$4" complete=".fcvm-source-complete" stage
    if [ -f "$kept/$complete" ]; then
        cp -a "$kept/." "$build/"
        return
    fi
    # shellcheck disable=SC2086 # the URL list is split on spaces on purpose
    fetch_archive "$build/passt.orig.tar.xz" "$sha256" $urls
    tar -xJf "$build/passt.orig.tar.xz" -C "$build" --strip-components=1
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

echo "==> Building passt from upstream commit ${PASST_COMMIT} with fcvm's carried patches..."

mkdir -p "$(dirname "$BUILD_DIR")"
RUN_DIR="$(mktemp -d "${BUILD_DIR}.build.XXXXXXXX")"
trap 'rm -rf "$RUN_DIR"' EXIT
fill_build_dir "$BUILD_DIR" "$RUN_DIR" "$PASST_TARBALL_URLS" "$PASST_TARBALL_SHA256"

cd "$RUN_DIR"
make -j"$(nproc)" VERSION="$PASST_COMMIT"

# Install (atomic rename avoids ETXTBSY when pasta/passt are running)
for bin in pasta passt; do
    sudo cp "$bin" "/usr/local/bin/${bin}.tmp.$$"
    sudo mv -f "/usr/local/bin/${bin}.tmp.$$" "/usr/local/bin/${bin}"
done
echo "==> Installed pasta $(./pasta --version 2>&1 | head -1) to /usr/local/bin/"
