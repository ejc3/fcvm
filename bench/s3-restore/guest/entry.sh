#!/bin/sh
# The benchmark's Chromium with an encyclopedia in memory beside it. WIKI_SOURCE is the URL
# that has the shards.
set -eu
python3 /opt/wiki.py "$WIKI_SOURCE" "${WIKI_SHARDS:-8}" 8080 &
exec /opt/bench/entry.sh
