#!/usr/bin/env bash
# Install the static ffmpeg the viewer smoke decodes with (stage-smoke.py decode) into DIR, from
# a pinned ffmpeg-static GitHub release checked against its SHA-256, and print DIR.
#
# Not apt: on the GitHub-hosted runner the Azure Ubuntu mirror served ffmpeg's 62.8 MB at
# 75.7 kB/s for 13m50s in the release gate's first smoke of 2026-11-18, on the path to a rollback.
# The viewer smokes call it through .github/actions/smoke-ffmpeg, which keeps the download.
#
#     fleet/coord/install-ffmpeg.sh DIR
set -euo pipefail

dir=${1:?usage: install-ffmpeg.sh DIR}
release=https://github.com/eugeneware/ffmpeg-static/releases/download/b6.1.1
case "$(uname -m)" in
  x86_64) asset=ffmpeg-linux-x64.gz sha=bfe8a8fc511530457b528c48d77b5737527b504a3797a9bc4866aeca69c2dffa ;;
  aarch64) asset=ffmpeg-linux-arm64.gz sha=754a678672298bc68156adff58aa7385a592c2b30b1d0ae8750c45c915c4bac0 ;;
  *) echo "install-ffmpeg.sh: no pinned ffmpeg for $(uname -m)" >&2; exit 1 ;;
esac

mkdir -p "$dir"
rm -f "$dir/ffmpeg"
# A copy that is already in the download directory is used without a request to GitHub, whose 502s
# failed a viewer before its first probe (run 50508982648). It exits 1 on a wrong checksum.
export CACHED_DOWNLOAD_DIR="${CACHED_DOWNLOAD_DIR:-$dir/downloads}"
# Two tries of 120 s at most: cached-download.sh alone waits 1023 s in all between its tries at a 502
# and has no limit on a transfer that stalls. Any other failure ends it at once.
try_seconds=${FFMPEG_TRY_SECONDS:-120}
for try in 1 2; do
  status=0
  timeout -k 5 "$try_seconds" "$(dirname "${BASH_SOURCE[0]}")/../../scripts/cached-download.sh" \
    "$release/$asset" "$sha" "$dir/$asset" || status=$?
  [ "$status" = 124 ] || [ "$status" = 137 ] || break
done
case $status in
  0) ;;
  124|137) echo "install-ffmpeg.sh: no ffmpeg after 2 tries of $try_seconds s" >&2; exit 1 ;;
  *) exit "$status" ;;
esac
gzip -dc "$dir/$asset" > "$dir/ffmpeg.tmp"
rm -f "$dir/$asset"
chmod 755 "$dir/ffmpeg.tmp"
mv "$dir/ffmpeg.tmp" "$dir/ffmpeg"
# The smoke decodes H.264 only.
if ! "$dir/ffmpeg" -hide_banner -decoders | awk '$2 == "h264" { found = 1 } END { exit !found }'; then
  echo "install-ffmpeg.sh: the installed ffmpeg has no H.264 decoder" >&2
  exit 1
fi
echo "$dir"
