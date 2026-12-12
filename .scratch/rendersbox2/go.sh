#!/usr/bin/env bash
# go.sh SLOT: start the renders re-record for #2506 once #2531 is on main.
# 1. Rebuild the source: #2506's two kernel commits (6c0b90c20, 8f213f769) cherry-picked onto origin/main, which must
#    contain #2531's merge; push it as branch up/host-kernel-7.3.8-rr2 so the box can fetch it.
# 2. Write box/source-rev and box/campaign-id (renders-<UTC date>, or renders-<date>-2 when the records repository
#    already holds that name, as it does for renders-20261212).
# 3. Install the user units rr2-watch and rr2-autoretry, and launch the box with session.sh as user unit rr2-session.
set -euo pipefail
H=$(dirname "$(readlink -f "$0")"); SLOT=${1:?slot}; T=/home/ubuntu/src/fcvm-rr2; REC=/home/ubuntu/src/fcvm-bench-records
cd "$H"
[ ! -e box.env ] || { echo "box.env exists: a campaign was already launched from here"; exit 1; }
state=$(gh pr view 2531 --json state,mergeCommit -q '"\(.state) \(.mergeCommit.oid)"')
case "$state" in MERGED\ *) ;; *) echo "#2531 is not merged: $state"; exit 1;; esac
FIX=${state#MERGED }
git -C "$T" fetch -q origin
git -C "$T" merge-base --is-ancestor "$FIX" origin/main || { echo "#2531's merge $FIX is not on origin/main"; exit 1; }
git -C "$T" checkout -q --detach origin/main
git -C "$T" cherry-pick 6c0b90c20
git -C "$T" cherry-pick 8f213f769
git -C "$T" switch -q -C up/host-kernel-7.3.8-rr2
git -C "$T" push -q -f origin up/host-kernel-7.3.8-rr2
SRC=$(git -C "$T" rev-parse HEAD)
git -C "$REC" fetch -q origin
id=renders-$(date -u +%Y%m%d)
git -C "$REC" cat-file -e "origin/main:bench/chromium/results/$id" 2>/dev/null && id=$id-2
echo "$SRC" > box/source-rev; echo "$id" > box/campaign-id
echo "source $SRC (main $(git -C "$T" rev-parse --short=9 origin/main) + #2506's kernel commits), campaign $id"
U=~/.config/systemd/user
sed -e "s#/home/ubuntu/src/fcvm-host-kernel/.scratch/rendersbox#$H#g" -e 's#(#2506): pbox watcher#(#2506, re-record with #2531): pbox watcher#' "$U/rr-watch.service" > "$U/rr2-watch.service"
sed -e "s#/home/ubuntu/src/fcvm-host-kernel/.scratch/rendersbox#$H#g" "$U/rr-autoretry.service" > "$U/rr2-autoretry.service"
grep -q "$H/watcher.sh" "$U/rr2-watch.service" && grep -q "$H/autoretry.sh" "$U/rr2-autoretry.service"
systemctl --user daemon-reload
OWNER=$(sed -nE 's/^Environment=PBOX_OWNER=(.*)/\1/p' "$U/rr-watch.service")
systemd-run --user --unit=rr2-session --working-directory="$H" --setenv=PBOX_OWNER="$OWNER" --setenv=HOME=/home/ubuntu \
  --setenv=PATH=/home/ubuntu/.local/bin:/usr/local/bin:/usr/bin:/bin:/snap/bin \
  -p StandardOutput=append:"$H/session.log" -p StandardError=append:"$H/session.log" /bin/bash "$H/session.sh" "$SLOT" r2
echo "launched: tail -f $H/session.log $H/watcher.log"
