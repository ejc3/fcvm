#!/bin/bash
# Builds the strace that scripts/ci-trigger-paths.py traces CI steps with and puts it first
# on the job's PATH.
#
# Every released strace (v7.3 and before) dies when PTRACE_GETSIGINFO on a signal-delivery
# stop fails with ESRCH: it takes the stop for a group-stop, PTRACE_LISTEN returns EIO, and
# strace exits, killing every tracee. A SIGTERM to a process group followed at once by
# SIGKILL does it (#2410): bench/chromium's phase supervisor ended main's Bench Harness Tests
# job that way on all three runs `record` allows. Upstream fixed it after v7.3 (strace
# 3a4f0c7c3969); this builds v7.3 with that change (scripts/strace/getsiginfo-esrch.patch)
# until a release carries it.
#
# Usage: scripts/ci-install-strace.sh [PREFIX]. PREFIX defaults to
# ~/.cache/fcvm-strace/<version>-<patch digest>; a PREFIX that already holds the binary is
# not rebuilt, which is what the workflow's cache restores. Prints the directory that holds
# the binary on stdout and nothing else there; the build's output goes to stderr.
set -euo pipefail

VERSION=7.3
SHA256=529634c40910895a9a1f3c5c1e65da2ca9ed72fb158dfc4bcc89efdf05e39b72
HERE=$(cd "$(dirname "$0")" && pwd)
PATCH="$HERE/strace/getsiginfo-esrch.patch"
digest=$(sha256sum "$PATCH" | cut -c1-12)
PREFIX=${1:-$HOME/.cache/fcvm-strace/$VERSION-$digest}

if [ ! -x "$PREFIX/bin/strace" ]; then
    exec 3>&1 1>&2
    # Built and installed in a directory beside PREFIX and renamed onto it, so a run that
    # finds PREFIX finds it whole: two first runs never write the same binary.
    mkdir -p "$(dirname "$PREFIX")"
    work=$(mktemp -d "$(dirname "$PREFIX")/.build.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    curl -fsSL --retry 3 -o "$work/strace.tar.xz" \
        "https://github.com/strace/strace/releases/download/v$VERSION/strace-$VERSION.tar.xz"
    echo "$SHA256  $work/strace.tar.xz" | sha256sum -c --quiet -
    tar -xJf "$work/strace.tar.xz" -C "$work"
    cd "$work/strace-$VERSION"
    patch -p1 --forward < "$PATCH"
    ./configure --quiet --prefix="$PREFIX" --enable-mpers=no
    make -s -j"$(nproc)"
    make -s install DESTDIR="$work/stage"
    # rename(2) refuses a PREFIX that another run has installed meanwhile; that one is whole.
    mv -T "$work/stage$PREFIX" "$PREFIX" 2>/dev/null || [ -x "$PREFIX/bin/strace" ]
    exec 1>&3 3>&-
fi

"$PREFIX/bin/strace" -V | head -n1 >&2
echo "$PREFIX/bin"
if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$PREFIX/bin" >> "$GITHUB_PATH"
fi
