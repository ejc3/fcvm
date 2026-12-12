#!/usr/bin/env bash
# rendersbox2 session.sh SLOT RUN: launch an m8gd.metal-24xl in SLOT (kvm-96 --local-nvme --min-memory 384, on demand),
# check the instance is this call's and of that type, hand it to the watcher unit rr2-watch at once (box.env), copy
# box/ to the slot's work volume and start box/rr.sh there. rr.sh carries itself across its reboot.
set -uo pipefail
H=$(dirname "$(readlink -f "$0")"); SLOT=$1; RUN=$2; cd "$H"
SSHO="-i $HOME/.ssh/dev_hop -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=10 -o ServerAliveInterval=15 -o BatchMode=yes"
log() { echo "$(date -u +%FT%TZ) $*"; }
FLAVOR="kvm-96 --local-nvme --min-memory 384 --lease 8h --on-demand"
st0=$(pbox status $SLOT 2>&1); echo "$st0" | grep -qE "state:[[:space:]]+down" || { log "slot $SLOT is not down; nothing launched"; exit 2; }
called=$(date -u +%s)
log "calling pbox up $SLOT $FLAVOR"
pbox up $SLOT $FLAVOR > pbox-up.log 2>&1
if ! grep -q "^launched box=" pbox-up.log; then
  log "pbox up failed: $(tail -5 pbox-up.log | tr '\n' ' ' | cut -c1-400)"
  lid=$(sed -n 's/.*Launched [^ ]* as \(i-[0-9a-f]*\).*/\1/p' pbox-up.log | tail -1)
  [ -n "$lid" ] && { log "taking down the half-launched $lid"; pbox down $SLOT --instance "$lid" 2>&1 | tail -2; }
  echo "BRINGUP-FAILED no launch" > bringup.failed; exit 1
fi
ID=$(sed -n 's/^launched box=.* id=\(i-[0-9a-f]*\).*/\1/p' pbox-up.log | tail -1)
IP=$(sed -n 's/^launched box=.* ip=\([0-9.]*\) .*/\1/p' pbox-up.log | tail -1)
TYPE=$(sed -n 's/^launched box=.* type=\([^ ]*\) .*/\1/p' pbox-up.log | tail -1)
REGION=$(sed -n 's/^launched box=.* region=\([^ ]*\) .*/\1/p' pbox-up.log | tail -1)
[ -n "$ID" ] && [ -n "$IP" ] || { log "no instance id or ip in pbox up output"; exit 1; }
lt=$(aws ec2 describe-instances --region "$REGION" --instance-ids "$ID" --query 'Reservations[0].Instances[0].LaunchTime' --output text)
if [ "$(date -u -d "$lt" +%s)" -lt "$called" ]; then log "NOT MINE: $ID launched at $lt, before this call; nothing run on it"; exit 3; fi
if [ "$TYPE" != m8gd.metal-24xl ]; then
  log "WRONG TYPE: $TYPE, not m8gd.metal-24xl; taking it down"; pbox down $SLOT --instance "$ID" 2>&1 | tail -2
  echo "BRINGUP-FAILED type $TYPE" > bringup.failed; exit 4
fi
DEADLINE=$(( $(date -u -d "$lt" +%s) + 8 * 3600 - 600 ))
echo "ID=$ID; SLOT=$SLOT; IP=$IP; REGION=$REGION; TYPE=$TYPE; RUN=$RUN; LAUNCHED=$(date -u -d "$lt" +%s); DEADLINE=$DEADLINE" > box.env
log "launched $TYPE at $lt (after the call); deadline $(date -u -d @$DEADLINE +%FT%TZ)"
systemctl --user enable --now rr2-watch.service && log "watcher started"
systemctl --user enable --now rr2-autoretry.service && log "autoretry started"
R="timeout 600 ssh $SSHO ubuntu@$IP"
fail() { log "BRINGUP FAILED: $1"; echo "BRINGUP-FAILED $1" > bringup.failed; exit 5; }
for _ in $(seq 1 80); do $R true 2>/dev/null && break; sleep 15; done
$R true || fail "no ssh"
log "boot: $($R 'uname -r; nproc; findmnt -no SOURCE /mnt/work' 2>&1 | tr '\n' ' ')"
W=/mnt/work/rr-$RUN
$R "mkdir -p $W/payload" && timeout 600 rsync -a --timeout=120 -e "ssh $SSHO" box/ "ubuntu@${IP}:$W/payload/" || fail "rsync failed"
$R "sudo systemd-run --unit=rr-stage1 -p User=ubuntu -E HOME=/home/ubuntu -p TasksMax=infinity -p LimitNOFILE=1048576 /bin/bash $W/payload/rr.sh $RUN; sleep 5; pgrep -f 'payload/r[r][.]sh' >/dev/null && echo started" | grep -q started || fail "could not start rr.sh"
log "rr.sh started; the watcher takes it from here"
