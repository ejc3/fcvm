# Pages mode: fcvm 6bb1c47c7 against 8f213f769 on the 7.3.8 host kernel, then a bisect

Why: renders-20261212 (#2506, 3edda11b7) measured fcvm's one-in-flight median at 392.8 ms against
304.0 ms in renders-20261128 (fcvm 6bb1c47c7 on 7.3.6), about +100 ms on every page, with Kitesurf
unchanged. Both the host kernel and fcvm's source (149 first-parent commits) changed between them.

What runs (box/ab.sh, then box/abq.py; the docstring of abq.py is the plan):
- one on-demand m8gd.metal-24xl, slot 8, booted into the 7.3.8 host kernel that 8f213f769 builds,
  with renders.conf's boot line and the renders host settings (stage 1 is rr.sh's);
- A/B: ab{1,2}-{O,N}-{one,alone}, O = 6bb1c47c7, N = 8f213f769;
  one = MAX_FCVM=4 MAX_ENGINES=0 LEVELS=1,0 SECONDS_RUN=180 (scored after 30 s),
  alone = MAX_FCVM=40 MAX_ENGINES=0 LEVELS=16,0 SECONDS_RUN=300 (scored after 60 s);
- if N's one-fcvm median is 40 ms or more above O's: bisect the first-parent commits on the one-fcvm
  median, #2211's merge (901d453c1) and its parent first (jobs bi-<sha9>-N), then confirm the first
  bad merge C against its parent P (cf{1,2}-{P,C}-one).
- if N's one-fcvm median is within 40 ms of O's, a kernel A/B follows by itself: O on
  7.3.6-fcvm-7cd36237ae64 (renders-20261128's host kernel, installed with 6bb1c47c7's
  install-host-kernel) against O on 7.3.8, one boot each, 7.3.6, 7.3.8, 7.3.6, 7.3.8 (jobs
  kab{1..4}-{one,alone}). box/kboot.sh sets GRUB's default for each boot and checks it with
  scripts/grub-boot-kernel.sh; $W/boot-expect names the kernel ab.sh must find after the reboot.
  The last BISECT lines say whether the kernel moves the median and which range to bisect;
- every revision is built in its own worktree on the box, with its own guest kernel, rootfs,
  Firecracker and snapshot (TAG=ab-<sha9>), after a 60 s warm-up run that is not scored.

Units on this host (outlive the session; the account has linger):
- ab-watch (watcher.sh, log watcher.log): every 60 s rsyncs /mnt/work/ab-<run>/ (not payload/) into
  cb/: logs/job.log, results/<job>/ (renders.jsonl, samples.jsonl, summary.json, teardown.json,
  host-record.txt, analysis.json, result.json), done/<job>, bisect.json, failed/. It takes the box
  down by instance id (box.env ID=) at `^JOB-END-R`, at DEADLINE (launch + 8h50m), on a failed
  bring-up or after 30 failed copies, then disables itself.
- The queue resumes from done/ markers: if the box is lost, relaunch with session.sh and copy the
  copied-back done/ and results/ into the new box's /mnt/work/ab-<run>/ first (or just rerun: jobs are
  short).

Reading the results:
- `grep -aE '^(RATE|BISECT|STEP-FAILED|JOB-END)' cb/logs/job.log`
- `cat cb/bisect.json` (A/B medians, threshold, classified revisions, good/bad).
- Per job: cb/results/<job>/result.json (median, p90, rate, per-page medians).
- Analysis of a run: `python3 bench/chromium/renders_analyze.py cb/results/<job> --skip-s 30`.

Launch (done once): `systemd-run --user --unit=ab-session --setenv=PBOX_OWNER=... bash session.sh 8 a1`.
Dry run of the order (put the 7.3.8 release in <W>/expected-kernel first): `ABQ_FAKE=<first bad index> [ABQ_FAKE_KERNEL=1] ABQ_SRCROOT=/tmp/x ABQ_RUNROOT=/tmp/y python3 box/abq.py <W> <fcvm checkout> m8gd.metal-24xl`.
