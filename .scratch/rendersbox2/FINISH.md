# #2506's renders re-record on main with #2531 (rendersbox2)

Why: renders-20261212 (3edda11b7) measured fcvm with #2469's restore cost (+84 ms per render at one in flight);
#2531 removes it. The coordinator asked for the campaign again on main with #2531, 7.3.8 host, same recipe and box
type, then one push to #2506: the new record, the commit message reworded to the attribution, the body updated.

## Start (once #2531 is merged)

    cd /home/ubuntu/src/fcvm-host-kernel/.scratch/rendersbox2 && ./go.sh 8    # or 6 if slot 8 is not down

go.sh refuses unless #2531 is MERGED and its merge commit is on origin/main. It builds the source in worktree
/home/ubuntu/src/fcvm-rr2 (origin/main + cherry-picks of 6c0b90c20 and 8f213f769), pushes it as branch
up/host-kernel-7.3.8-rr2, writes box/source-rev and box/campaign-id, installs rr2-watch/rr2-autoretry and launches
session.sh as user unit rr2-session (log session.log). The box runs box/rr.sh (the renders-20261212 driver with its
source taken from payload/source-rev): stage 1 installs that tree's 7.3.8 host kernel and reboots; stage 2 runs the
17 regimes, each after a quiet minute, and ends with JOB-END-R. rr2-watch copies /mnt/work/rr-r2 into cb/ every 60 s
and takes the box down by instance id at JOB-END-R or launch + 7h50m. rr2-autoretry answers a failed regime with RETRY
up to try 4.

## Check

`grep -aE '^(RATE|STEP-FAILED regime|JOB-END)' cb/logs/job.log`; `tail watcher.log autoretry.log`; `./w.sh`.

## After JOB-END-R: the one push to #2506

1. Levels: post.sh names bm-*-38 and labels bundle-*-38 for Kitesurf ending on 38. If search-a ended elsewhere, edit
   RUNS and the --regime labels in post.sh first.
2. `./post.sh A` (copies the runs into fcvm-rr2's bench/chromium/results/<id>, records.py move into the records
   checkout); commit and push the records checkout (`git -C ../../../fcvm-bench-records add --sparse -A`, commit, push).
3. `./post.sh B` (manifest, summary, renders-reference.gen.ts, removes renders-20261128).
4. In fcvm-rr2 carry over 3edda11b7's non-record edits (ARCHITECTURE.md) with the new campaign's numbers, run the
   tests 3edda11b7's message lists, and commit with the reworded message (#2469 the cause, #2531 the fix, #2211 no
   measurable cost; numbers from ../../../fcvm-renders-ab/.scratch/abbox and the new campaign).
5. Force-push fcvm-rr2's HEAD to up/host-kernel-7.3.8 (#2506), one push; update #2506's body from ../pr.md.
