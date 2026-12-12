#!/bin/bash
# Answers a failed regime's hold with RETRY (a failed regime is discarded whole and rerun), up to try 4 of one regime.
# Every retry is logged to autoretry.log with the failure that caused it. Ends when the watcher has taken the box down.
D=$(dirname "$(readlink -f "$0")"); J=$D/cb/logs/job.log; LOG=$D/autoretry.log
log() { echo "$(date -u +%FT%TZ) $*" >> "$LOG"; }
log "autoretry start"
while :; do
  systemctl --user is-active --quiet rr2-watch.service || { log "watcher inactive; autoretry ends"; exit 0; }
  last=$(grep -aE '^(STEP-FAILED regime|VALIDATE retrying|VALIDATE going on|JOB-END|RATE )' "$J" 2>/dev/null | tail -1)
  case "$last" in
    "STEP-FAILED regime "*)
      try=$(sed -nE 's/^STEP-FAILED regime [^ ]+ \(try ([0-9]+)\).*/\1/p' <<<"$last")
      key=$(md5sum <<<"$last" | cut -c1-12)
      if ! grep -q "$key" "$LOG"; then
        if [ "${try:-9}" -lt 4 ]; then
          if "$D/boxsh.sh" 'touch /mnt/work/rr-r2/RETRY'; then log "RETRY $key after: $last"; fi
        else
          log "NO-RETRY $key (try $try is the last): $last"
        fi
      fi ;;
  esac
  sleep 30
done
