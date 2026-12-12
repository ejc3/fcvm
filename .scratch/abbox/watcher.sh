#!/usr/bin/env bash
# abbox watcher (systemd --user unit ab-watch.service, enabled: it outlives the Claude session and a reboot of this
# host, and picks the same instance up again from box.env by its id). Every 60 s: copy the box's logs and kept records
# ($W/logs, $W/results, $W/done, bisect.json) to cb/ and every run's kept clone log to cb/runs/, and take the box down by instance id at JOB-END-R, a failed bring-up, an
# unreachable box or the deadline. When the box is down it disables itself.
H=$(dirname "$(readlink -f "$0")"); cd "$H"
log() { echo "$(date -u +%FT%TZ) $*"; }
while [ ! -f box.env ]; do [ -f bringup.failed ] && exit 0; sleep 20; done
source box.env
W=/mnt/work/ab-$RUN; C=$H/cb; mkdir -p "$C"
SSH="ssh -i $HOME/.ssh/dev_hop -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=10 -o ServerAliveInterval=15 -o BatchMode=yes"
state() { aws ec2 describe-instances --region "$REGION" --instance-ids "$ID" --query 'Reservations[0].Instances[0].[State.Name,PublicIpAddress]' --output text 2>/dev/null; }
sync() { timeout 900 rsync -a --partial --timeout=300 --exclude payload -e "$SSH" "ubuntu@${IP}:$W/" "$C/" && runs; }
# One clone's debug log per run (renders_bench keeps it under logs/clones), for the restore's per-step timings.
runs() { mkdir -p "$C/runs"; timeout 600 rsync -a --timeout=300 --prune-empty-dirs --include='*/' --include='*/logs/clones/**' --exclude='*' -e "$SSH" "ubuntu@${IP}:/mnt/fcvm-btrfs/ab-runs/" "$C/runs/" || true; }
finish() { systemctl --user disable ab-watch.service 2>/dev/null; log WATCHER-EXIT; exit 0; }
down() {
  log "taking the box down: $1"
  sync && log "final copy ok" || { sleep 10; sync && log "final copy ok (2nd try)" || log "final copy FAILED"; }
  local i st; for i in 1 2 3 4 5 6; do pbox down $SLOT --instance $ID 2>&1 | tail -2; st=$(state | cut -f1); log "instance state: $st"; case "$st" in shutting-down|terminated|stopped|stopping) break;; esac; sleep 30; done
  finish
}
fails=0; log "watcher start for slot $SLOT instance $ID ($TYPE), deadline $(date -u -d @$DEADLINE +%FT%TZ)"
while :; do
  now=$(date -u +%s)
  [ "$now" -ge "$DEADLINE" ] && down "deadline reached"
  st=$(state); sname=$(echo "$st" | cut -f1); nip=$(echo "$st" | cut -f2)
  case "$nip" in [0-9]*) [ "$nip" != "$IP" ] && { log "public ip changed"; IP=$nip; };; esac
  case "$sname" in shutting-down|terminated) log "instance is $sname (reclaimed or taken down elsewhere)"; finish;; esac
  [ -f bringup.failed ] && down "bring-up failed: $(cat bringup.failed)"
  if sync; then
    fails=0
    m=$(grep -a '^JOB-END-R' "$C/logs/job.log" 2>/dev/null | tail -1)
    [ -n "$m" ] && down "marker $m"
    log "copied; last: $(grep -a -E '^(STEP-|VALIDATE|RATE|JOB-)' "$C/logs/job.log" 2>/dev/null | tail -1 | cut -c1-200)"
  else
    fails=$((fails + 1)); log "copy failed ($fails), instance $sname"
    [ $fails -ge 30 ] && down "unreachable for $fails tries"
  fi
  sleep 60
done
