#!/bin/bash
# requeue.sh RUN: restart the queue (abq.py) with the payload's current abq.py, at a point where no measured run is
# in flight: right after the next RATE line, when abq.py is in its quiet minute or a prep. The new queue reads the done
# markers back and resumes. Runs as a transient unit (ab-requeue) on the box.
set -u
RUN=$1; W=/mnt/work/ab-$RUN; P=$W/payload; J=$W/logs/job.log
M=/mnt/fcvm-btrfs/rr-fcvm; ITYPE=$(cat "$W/instance-type" 2>/dev/null || echo m8gd.metal-24xl)
n0=$(grep -ac '^RATE ' "$J")
until [ "$(grep -ac '^RATE ' "$J")" -gt "$n0" ]; do sleep 2; done
echo "REQUEUE stopping the queue after $(grep -a '^RATE ' "$J" | tail -1 | cut -d' ' -f2) ($(date -u +%T))" >> "$J"
sudo systemctl stop ab-job.service
sudo systemd-run --unit=ab-q2 -p User=ubuntu -p Environment=XDG_RUNTIME_DIR=/run/user/1000 -p TasksMax=infinity \
  -p LimitNOFILE=1048576 -p StandardOutput=append:"$J" -p StandardError=append:"$J" \
  /bin/bash -c ". \$HOME/.cargo/env; exec python3 -u $P/abq.py $W $M $ITYPE"
echo "REQUEUE started abq.py again as ab-q2 ($(date -u +%T))" >> "$J"
