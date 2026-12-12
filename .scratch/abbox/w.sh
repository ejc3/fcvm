#!/bin/bash
# w.sh: wait up to 165 s for a new regime result, failure or end; print only when one arrives.
D=$(dirname "$(readlink -f "$0")"); J=$D/cb/logs/job.log; S=$D/.wcount; P='^(RATE |JOB-END|STEP-FAILED|BISECT )'
[ -f "$S" ] || grep -acE "$P" "$J" > "$S"
n0=$(cat "$S"); end=$(( $(date +%s) + 165 ))
while [ "$(date +%s)" -lt "$end" ]; do
  n=$(grep -acE "$P" "$J"); if [ "$n" -gt "$n0" ]; then echo "$n" > "$S"; grep -aE "$P" "$J" | tail -$((n-n0)) | cut -c1-400; exit 0; fi
  sleep 15
done
echo "$(date -u +%T) nothing new"
