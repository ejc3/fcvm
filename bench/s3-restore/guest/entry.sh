#!/bin/sh
# The benchmark's Chromium with an encyclopedia in memory beside it. WIKI_SOURCE is the URL
# that has the shards.
set -eu
python3 /opt/wiki.py "$WIKI_SOURCE" "${WIKI_SHARDS:-8}" 8080 &
# Chromium's health is the VM's, and a snapshot is to have all of the text in memory.
until python3 -c 'import urllib.request as r; r.urlopen("http://127.0.0.1:8080/ready")' 2>/dev/null; do
    sleep 1
done
exec /opt/bench/entry.sh
