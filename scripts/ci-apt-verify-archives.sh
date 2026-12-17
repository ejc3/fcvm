#!/usr/bin/env bash
# Check the .deb files restored into an apt archives directory against the hashes in the file
# `apt-get install --print-uris` wrote, remove every one that does not match, and print how
# many matched.
#
# apt takes a file already in its archives directory on size alone, so a stale or truncated
# restored file would be installed. Each line of the uris file is
#   'URL' FILENAME SIZE ALGORITHM:HASH
# and the algorithm is whatever apt chose for that package, not always SHA256: on Ubuntu 24.04
# (apt 2.8.4) it prints MD5Sum for archive packages. A check that knew only SHA256 removed
# every restored file and the cache never saved a download (from_cache=0, #2356).
# A line with an algorithm this script does not know counts as a mismatch.
#
# Usage: scripts/ci-apt-verify-archives.sh <archives dir> <uris file>
# SUDO exists for tests; it removes files the runner's user does not own.
set -uo pipefail

dir=${1:?archives directory}
uris=${2:?print-uris file}
sudo_cmd=${SUDO-sudo}

cached=0
while read -r _ name _ hash; do
  f="$dir/$name"
  [ -f "$f" ] || continue
  want=${hash#*:}
  case "$hash" in
    MD5Sum:*) tool=md5sum ;;
    SHA1:*) tool=sha1sum ;;
    SHA256:*) tool=sha256sum ;;
    SHA512:*) tool=sha512sum ;;
    *) tool= ;;
  esac
  if [ -n "$tool" ] && [ "$($tool < "$f" | cut -d' ' -f1)" = "$want" ]; then
    cached=$((cached + 1))
  else
    $sudo_cmd rm -f "$f" || exit 1
  fi
done < "$uris"
echo "$cached"
