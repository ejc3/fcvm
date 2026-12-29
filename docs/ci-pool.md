# Pooled CI

The self-hosted lanes of `ci.yml` (the Host, Host-Root and Container jobs) run on metal
instances. Testing every pull request alone runs them once per pull request per push.
A pool tests several pull requests in one run of those lanes: if the pool passes, every
member passed, and if it fails, a few further runs of the failed lanes find the member
that broke it. `scripts/ci-pool/ci_pool.py` builds pools and accounts for the cost.

## What a pool is

A pool is a chain of open pull requests of this repository. Each member's base is the
branch of the member below it, the bottom's base is `main`, and each member's branch
contains the branch below it by merge. Nothing else records membership: the pull
requests' bases are the list, so every session reads the same pool from GitHub.

Because each branch contains the ones below, a member's head is the tree of a prefix of
the pool: the bottom's head is the bottom alone, the top's head is every member.
`scripts/ci-pr-scope.sh` already runs the self-hosted lanes only on a chain's top; the
lower members' runs defer to it.

Only a ready pull request whose branch is in this repository and whose author is a
collaborator can be a member. A pool's run has the repository's secrets and runners, so
a fork's pull request never joins one. A draft runs no CI and defers nothing, so it can
sit above a pool's top but not inside the chain.

## Commands

```bash
python3 scripts/ci-pool/ci_pool.py build 2101 2102 2103   # bottom to top
python3 scripts/ci-pool/ci_pool.py build --of 2102        # rebuild the pool #2102 is in
python3 scripts/ci-pool/ci_pool.py build --sync-main --of 2102
python3 scripts/ci-pool/ci_pool.py publish                # this checkout's commits, into its pool
python3 scripts/ci-pool/ci_pool.py status
python3 scripts/ci-pool/ci_pool.py cost --days 7
python3 scripts/ci-pool/ci_pool.py failures --days 7
```

`build` merges each member into the one above it in a temporary work tree, sets each
pull request's base, and pushes every branch that changed in one atomic push. It never
rebases and never forces a push: a branch that moved since the lookup blocks the build
or refuses the push, and the answer to both is to run it again. `--sync-main` also merges
`main` into the bottom, which is what makes the top's tree the tree a merge to `main`
produces.

A member that conflicts with the pool below it is reported with the conflicting files
and left out: it is not merged and not pushed, and the members above it are built on the
member below it. If a later member already contains the conflicting one (the pool was
built before and the conflict is new), leaving it out would keep its commits in the pool
under another member's name, so the build stops and pushes nothing. In both cases the
owner of the conflicting member merges the branch below into theirs, resolves, and
publishes.

`publish` is how a member's owner adds commits: commit locally, then publish. It builds
the pool starting that member from the local commits, so the member and every member
above it move in the same push and only the top runs the lanes. A plain `git push` of a
branch in the middle starts that member's own run of the lanes, because the member above
does not contain the new commit yet.

Fixes to several members go in together: `build --of <top> --pending <branch>=<commit>`,
once per member, starts each named member from that commit (it must contain the member's
remote branch) and pushes every branch in the same atomic push, so the top's run restarts
once however many members changed.

`status` prints each pool bottom to top with the `ci/pool` commit status on every
member's head.

## What a run states: the `ci/pool` status

Every pull request run of `ci.yml` ends with the `Pool status` job (`ci_pool.py mark`),
which states what the run showed:

- `pending` on its own head when it tested nothing (a draft, or a lower member whose
  lanes run on the top). The pull request then shows a pending status, not a row of
  green checks under `Summary (deferred)`.
- `success` on its own head, and on the head of every lower member that head contains,
  when its `Summary` passed. The description names the run, and any lane that passed
  only on a rerun. The walk down stops at the first member whose head is not an ancestor
  of the tested head.
- `failure` on its own head only when its `Summary` failed, naming the failed lanes or
  the other job that failed and how many lanes passed. Which member broke a pool is not
  known from one run, so no lower member is marked.

The status is a display for people and sessions. Nothing reads it to decide what to
skip or land: `plan` and `land` read the runs. A success is stated only by the run that
passed; the one status the tool posts from a session is the `failure` that `bisect`
puts on a first failing prefix.

## When the top is red

`ci_pool.py bisect --of <member>` reads the runs on every member's head and prints what
they show and the next step. With `--go` it takes that step. It keeps no state: run it
again after the run it started has finished, from any session.

1. The failure's facts: the failed lanes of the top, and for each the tests its log ends
   with (as `failures` reads them).
2. One rerun of the failed jobs, when a failure has been seen once. Not when the same
   test already failed on two lanes: those were two hosts. A cause that is not a test (a
   lost runner, a setup step, a missing log) is always run again, however many lanes it
   took.
3. If the rerun passes, the pool is not simply green: the lane failed and passed on one
   commit. A lane whose earlier attempt was cancelled and whose rerun passed counts the
   same way (GitHub reports a job over its time limit as cancelled); the issue and the
   landing message then say "was cancelled", and cite the run it was cancelled in. Each cause is appended to the open issue that owns it (an issue body lists
   the causes it owns as `<!-- ci-pool-cause: X -->`; X also owns causes that start with
   X and a space, so one issue can own every case of a test binary), or a new issue is
   opened. The pool may land with that issue open; `main` runs those lanes again,
   because a lane that failed in any run on the landed commit is not proven for it.
4. If it fails again, the failing lanes are run on a lower member's branch
   (`workflow_dispatch` with `lanes`), halving the unknown prefixes each time: about
   log2 of the pool size runs, each of one or two lanes, not of the matrix. The lanes
   are the cheapest that between them show every failing cause. Runs that already exist
   count: a member that was the top earlier has its lanes on record. If exactly one
   member changed the failing test's file, the prefixes around it are run first. That
   only orders the runs.
5. The verdict is the first failing prefix: the member at which the failure appears,
   given the members below it. `bisect --go` puts a `ci/pool` failure on that member's
   head. It does not say the member fails alone, because no run shows that: on
   2026-11-25 a pool of nine failed one test that the member which wrote it and the
   member above it each passed without the other. The fix goes forward: the owner
   publishes a repair, or a revert of the member on its own branch, and the pool's next
   run is the confirmation. Two culprits take two rounds.

A verdict needs a prefix that passes. When every prefix fails, down to the bottom, the
bottom is named only if the commit of `main` the pool is based on passes the same lanes:
the merge base of the bottom with `main` (not `main`'s tip, which has moved on), read
from the runs on that commit and on the tested head that landed as it, since `main`
skips the lanes a landing proved. With nothing passing there, the failure may be older
than the pool and nobody is marked.

A failure is the same failure only when its cause was read and matches. A failed lane
whose log could not be fetched, or whose log shows no failure, is compared with nothing:
`bisect` says so and reads it again the next time it is run.

A red top may cost 8 extra runs (reruns and probes, counted from the runs themselves; a
job that GitHub lists again under a later attempt because another job was rerun is not
a run). Past that, or when a prefix both failed and passed, a longer prefix passes above
one that fails, a prefix fails for another cause or for one that could not be read, or
the commit the pool is based on fails those lanes or is not shown to pass them, the
outcome is `NOT-ISOLATED`: no member is named and none is called tested.

`bisect` never dispatches on `main`, and it never cancels a run.

## A run that was stopped

A lane whose job ended cancelled, or with any conclusion that is not a verdict, is
`cancelled`: it neither passed nor failed, and a top whose lanes were only cancelled is
not green. After a run was cancelled by hand, `bisect` goes on from the lanes that
failed in it. If they failed for one test on two lanes, that is two hosts and no rerun
is spent. Otherwise one failed lane's job is run again alone
(`actions/jobs/<id>/rerun`: "the run's failed jobs" would run every cancelled lane as
well, before it is known whether the failure repeats), one job per step, because a run
takes one attempt at a time. If what failed passes, the cancelled lanes have still never
run and nothing would start them, so the next step runs them (`rerun-failed-jobs` on
that run), counted against the cap like any other extra run.

No job stops a run by itself. One was built and measured, and taken out: on the pull
request runs of the week of 2026-11-19, cancelling a run once the unit step
(`test-unit`, `container-test-unit`) had failed on two lanes would have stopped 20 runs
and saved $11.01 of their $41.32 of lane time; cancelling at the first failed unit step
would have stopped 28 and saved $25.17 of $57.84, and in 2 of the 8 runs where one lane
failed the step the other lane passed it. That does not pay for a job that holds write
access to Actions. Anyone who reopens the question should bring new numbers.

## What is and is not a verdict

`ci/pool` on a member's head is the verdict. GitHub's own roll-up of a pull request's
checks, and `gh pr checks`, are not, for a stack member:

- A lower member's run reports `Summary (deferred)`, which passes having tested nothing.
- GitHub sometimes starts two runs for one push (two `synchronize` events in the same
  second: 18 of 588 heads in the week of 2026-11-19, five of nine on 2026-11-26). The
  second cancels the first, and the first run's cancelled jobs stay on the head. Until
  2026-11-26 its `Summary` also ran and failed, and on a lower member nothing ever
  replaced it, because the second run's is named `Summary (deferred)`: the roll-up read
  FAILURE for good. `Summary` now does not run when the run itself was cancelled.
- So a cancelled run has no `Summary`. Nothing may take that for a pass: `plan` counts
  lanes and a `Summary` that succeeded, `land` needs a finished, uncancelled run that
  reported `Summary`, and `mark` does not run in a cancelled run.

A lane job that ends `cancelled` while its run goes on (its own `timeout-minutes`, a lost
runner) is different: the run was not cancelled, `Summary` runs, and its gate fails on
the cancelled result (run 45243521397, 2026-11-23: `Host-x64` over its hour, `Summary`
failed).

## Landing

`ci_pool.py land --of <member>` lands a pool with one push to `main`: it sets every
member's base to `main` (a base edit starts no run), then merges the top pull request
with one merge commit of the tested head, which closes every member as merged. Without
`--go` it only says what it would do.

It lands nothing unless, on the head that would land:

- every lane a pull request takes passed (`bisect` would say GREEN or PASSED ON RERUN),
  and no run on the head is unfinished: lanes can read green in a run whose other jobs
  have not failed yet. A run that named some lanes with the `lanes` input does not count
  for the others;
- Host-x64 passed too, when the change against `main` touches the VMM's confinement
  (the paths `scripts/ci-pr-scope.sh` lists; a test keeps the tool's copy equal to the
  script's). The lanes a head must show are read from the change, not from the lanes its
  own run happened to list: a lower member's run is deferred and lists none, and a
  dispatch names its lanes. A comparison that lists no file, or 300 or more, is taken to
  touch confinement;
- a run on the head reached a verdict: it finished, was not cancelled, and reported
  `Summary` (or `Summary (some lanes)`). A deferred run tested nothing, and a cancelled
  run reports no Summary at all, so neither is one;
- the head contains `main`'s tip. Then the merge commit has the head's tree, and `main`'s
  planner finds the lanes proven for it. `build --sync-main` gets a pool there; that
  moves the top, so its run has to finish again. If `main` moves between the check and
  the merge, the merge still happens, the tree that lands is one no run tested, `land`
  says so, and `main` runs every lane;
- the head contains every member's head;
- no other job of the newest such run failed or was cancelled. A failed job that is not a lane
  can be accepted by name, with the issue that owns the failure:
  `--despite "Fleet Web=#2177"`. The merge commit's message records it. A lane cannot be
  accepted this way.

If GitHub refuses the merge, or a base edit, the bases already moved are put back and
`land` exits 2 with the pool as it was. If one cannot be put back it exits 4 and names
the pull request and the base to restore.

A pool that passed only on a rerun lands with an issue filed or appended for each cause,
named in the merge commit's message, and `main` runs those lanes again.

`--through <member>` lands the lower part of a pool up to that member. Its head needs a
run of its own first: as a lower member it deferred, so dispatch `ci.yml` on its branch
and let that finish. The member above it is then based on `main`.

The merge commit's message lists the members, the tested head and the run that shows
each lane.

## What main runs after a landing

`ci_pool.py plan` is the `skip-check` job of `ci.yml`: it decides which self-hosted lanes
a run takes. A pull request takes Host-arm64, Container-arm64 and Host-Root-SnapshotEnabled
on both architectures (and Host-x64 when it touches the VMM's confinement). A dispatch takes the lanes named
in its `lanes` input, by exact job name, all of them by default; a name that is not a
lane fails the job. A push to `main` adds Host-x64 and Host-Root-arm64-SnapshotDisabled,
and takes each of these lanes that is not already proven for its tree; anything the planner cannot look up counts as not proven.

A lane is proven for a pushed commit by a job of exactly that lane's name that succeeded
on its first attempt, in a run of `.github/workflows/ci.yml`, when the lane never failed
in any attempt of any counted run on that commit, whether or not the attempt after the
failure finished (a second run that passes does not undo a first that
failed), on a commit for which all of this holds:

- It is one of the pushed commit's other parents, or the head of a pull request of this
  repository that GitHub ties to the pushed commit. This is how the evidence is found:
  by the commit, not by searching recent runs.
- Its tree is the pushed commit's tree. The tree is read from the commit, never from
  anything the run reported.
- It contains `main` as it was before the push. "Before the push" is the push event's
  own `before`, not the pushed commit's first parent: after a fast-forward of several
  commits the first parent already holds part of the change. A push that names no
  earlier commit proves nothing.
- The run recorded the pushed commit's tree as the tree it tested. A pull request's run
  tests the merge of its head into its base, and the Actions API records only the head.
  The same head can be run against a base it does not contain: a second pull request of
  the same commit into another branch, or a stack member whose lower branch had moved.
  Such a run tested a tree that never lands, under that base's Makefile. So every run of
  the planner writes the tree of the commit it was given as a notice titled
  `ci-pool tested tree` on the `Skip Check` job, and the planner on `main` reads it back
  from that job and no other (`Skip Check` runs no test, so nothing a test prints can
  write it). A run with no record, or with two that differ, counts for nothing, neither
  for a lane nor against one.
- Between `main` before the push and that commit, no file that defines the lanes changed.
  A pull request's run executes the pull request's own copy of the workflow, the Makefile
  and the scripts, so a change to one of them could produce a job with a lane's name that
  tested nothing. Such a landing runs every lane on `main`, under the files that landed.
  A comparison of 300 files or more may be cut short by the API and proves nothing
  either, and neither does one that says the commit is ahead and lists no file.

Which files define the lanes is derived, not listed by hand: `ci_pool.py lane-files`
reads `ci.yml` and the Makefile and gives

- `ci.yml`, the Makefile, `.config/nextest.toml`, `rust-toolchain.toml`, `.cargo/` and
  every Containerfile;
- the local actions used by the jobs that are lanes or decide which lanes run
  (`changes`, `skip-check`, `host`, `host-root`, `container`);
- every script those jobs name, every script named by the Makefile text that runs when
  a target they make is made (recipes, prerequisites, the targets recipes make in turn,
  the variables all of that uses, and definitions that run a shell command when the
  Makefile is read), and every script those scripts name in turn, by path or, within one
  directory, by file name. A name followed by a glob or a variable, and a directory's
  name, stand for everything that starts with them.

The result is committed as `scripts/ci-pool/lane-defining.txt`, and a test fails when the
committed list is not what the derivation gives, so a script that `ci.yml` or the
Makefile starts to call cannot stay off it. `ci.yml`, the Makefile and everything under
`scripts/ci-pool/` count whatever the list says. When the list cannot be read or is
empty, everything under `.github/` and `scripts/` counts. The derivation cannot follow a
script whose name is built at run time; a new way of calling one is a change to `ci.yml`,
the Makefile or a listed script. A Makefile target that cannot be followed makes the
whole Makefile's scripts count.

Each lane is judged alone. A lane that passed in a run whose `Summary` failed for another
job is proven; a lane that passed only when it was run again is not, and runs on `main`.
The one case where a run speaks for all lanes: a pull request's run that reported
`Summary` (never `Summary (deferred)`) with every self-hosted job skipped by its own
scope means the tree needs no lane.

The record of the tested tree is written by the run's own copy of the tool. A run whose
merge held another copy (a base branch with an edited `scripts/ci-pool/`) could write a
false one; that takes a deliberate edit, which is what review of changes to those files
is for. A base with an older copy writes none, and its runs count for nothing.

In the week of 2026-11-19, 114 first-parent commits on `main` touched code. 17 of them
changed a file on the list (7 the Makefile, 6 `ci.yml`, 4 a listed script) and would run
every lane on `main`. Counting everything under `.github/` and `scripts/` instead, it
would be 31.

## Lanes that fail together

Two lanes whose failures come together are worth one run. Measured on 2026-12-29 from the
failed, cancelled and rerun `ci.yml` runs of 2026-11-01 to 2026-12-29: 320 attempts with a
failed test step, and the failed tests in their logs. "Only one to fail" counts the
attempts where no other lane failed.

| Lane | Only one to fail | Median minutes | Taken by |
|---|---|---|---|
| Host-Root-arm64-SnapshotEnabled | 20 | 37 | pull request |
| Host-Root-arm64-SnapshotDisabled | 7 | 42 | `main` |
| Host-Root-x64-SnapshotEnabled | 28 | 39 | pull request |
| Host-Root-x64-SnapshotDisabled | 1 | 25 | dispatch, kernel build |
| Container-arm64 | 21 | 18 | pull request |
| Container-x64 | 2 | 19 | dispatch, kernel build |
| Host-arm64 | 15 | 18 | pull request |
| Host-x64 | 4 | 19 | `main`, a change to confinement |

- `Host-Root-arm64-SnapshotDisabled` was the longest lane of a pull request's run. Its 7
  are 6 commits. On 2 of them no other lane finished. On 3 the test was wrong, not fcvm:
  2 expected what only a run with snapshots does, and 1 measured memory the shipped build
  profile had optimised away. The last was a race in a network pool test that every lane
  runs (#3047). It also found a defect no other lane showed on 2026-11-07 (a restored clone
  kept file attributes from its source), in runs that were red anyway. So it still runs,
  after the landing.
- `Host-Root-x64-SnapshotDisabled` failed alone once, for a test that measured the wrong
  rule on an older kernel. `Container-x64` failed alone twice, on one test of a kernel patch.
- A defect that only `Host-x64` or `Host-Root-arm64-SnapshotDisabled` shows is found on
  `main`. One that only `Host-Root-x64-SnapshotDisabled` or `Container-x64` shows is found at
  the next dispatch that takes them or after a kernel build.

## Cost

`cost` lists the workflow runs created in a date range and every job of each (all
attempts), and prints runs, jobs, runner minutes and dollars by workflow, event and
runner type, and by lane. Dollars are job minutes at an hourly price recorded in the
script with its source and date. There is no pricing call, and a host also bills while
it boots and while it waits for its next job, which the Actions API does not report, so
the figure is a lower bound on the bill.

The account fails closed. The runs API returns at most 1000 runs per search and reports
the true count only in `total_count`, so each window's listing is checked against it and
a window at the cap is halved. A finished run whose jobs cannot be read makes the account
`INCOMPLETE` with exit status 3. Job lists of finished runs are cached under the git
directory, without runner names, so a second call asks only for what is new;
`--max-requests` bounds what one call may spend of the account's hourly API limit, and
`--skip-short MINUTES` leaves out first-attempt runs whose whole wall time was under
MINUTES (a deferred member's run, a schedule that found nothing to do), printing how many
and their total wall time. In the week of 2026-11-19 that was 1,758 of 2,914 runs and 783
minutes at 3 minutes.

It also prints how often a pull request's run of the lanes failed on its first attempt,
p, and the expected runs per member for pool sizes 2 to 16:

- two-stage (Dorfman): `1/k + 1 - (1-p)^k`, cheapest near `1/sqrt(p)`;
- with this tool's red path: `(1 + q*f/(1-q))/k + m * (f * (1 + ceil(log2 k)) + 1)`, against
  `(1 + m)/(1 - q)` for a pull request tested alone. f is the share of a run's cost that
  the failed lanes were. q is the rate at which a run fails for a cause of its own (a lost
  runner, a test that does not always pass), which a pool meets once whatever its size.
  m is the rate at which a change is itself broken: each such member costs a rerun of the
  failed lanes, a bisect, and one more pool run after its fix.

p is split into q and m by what reruns showed: a failed run that passed when the same
commit ran again counts toward q, one that failed again toward m. With fewer than ten
reruns in the range there is no split and every failure is charged to the change, the
case least favourable to pooling. Both columns are printed. The recommendation is the smallest
size within 10% of the fewest expected runs under the split, or none when no size beats
testing alone: a larger pool also holds every member back while one culprit is fixed,
which a count of runs does not price. Runs that someone chose to rerun are not a random sample of failures, so the split
is an estimate; once failed pools are always rerun once, it stops being a selected one.

## Every workflow, by what it costs

Runs created 2026-11-19 to 2026-11-25. Dollars are from `cost`; run counts and wall
times are from the run list as of 2026-11-25 22:00 UTC. A run that skipped everything
counts as a run. `claude.yml` and `claude-lint.yml` had no run in that week.

| workflow | triggers | runner | runs | median wall minutes | self-hosted USD |
|---|---|---|---|---|---|
| `ci.yml` | pull_request | self-hosted lanes, GitHub-hosted checks | 817 | 0.9 (34 to 57 a lane when lanes run) | 497.30 |
| `ci.yml` | push to main | same | 145 | 34.0 | 264.52 |
| `ci.yml` | workflow_dispatch | same | 35 | 128.4 | 116.00 |
| `ci.yml` | after Build Kernels | same | 13 | 47.8 | 19.28 |
| `weekly.yml` (Daily) | schedule | self-hosted | 7 | 97.5 | 13.05 |
| `fleet-coordinator-deploy.yml` | push to main, after the lane image | GitHub-hosted, one self-hosted smoke | 124 | 32.5 on a push | 0.90 |
| `fleet-prod-promote.yml` | after a staging deploy, schedule | GitHub-hosted, one self-hosted smoke | 170 | 0.0 | 0.90 |
| `fleet-web-deploy.yml` | push to main | GitHub-hosted, one self-hosted smoke | 23 | 13.0 | 0.39 |
| `kernels.yml` | push to main (kernel paths) | self-hosted | 14 | 74.0 | 0.54 |
| `fleet-release-gate.yml` | schedule every 5 minutes, dispatch | GitHub-hosted, one self-hosted smoke | 951 | 0.4 | 0.39 |
| `fleet-viewer-smoke.yml`, `fleet-prod-smoke.yml` | schedule, dispatch, called | self-hosted | 33 | 1.8 to 4.7 | 0.21 |
| `fleet-lambda-image.yml` | pull_request and push to main (paths) | GitHub-hosted | 328 | 11.7 | 0 |
| `build-runner-ami.yml` | after Build Kernels, dispatch | GitHub-hosted | 16 | 47.6 | 0 |
| `verify.yml`, `pages.yml`, `fleet-ami-pipeline.yml`, `fleet-ops-terraform.yml`, `verify-kernel-releases.yml` | various | GitHub-hosted | 220 | under 2 | 0 |

`ci.yml` is $897 of the $913. It is the only workflow that runs a self-hosted job once
per pull request or per pushed branch, and a test fails if another one starts to
(`per_branch_self_hosted`): such a workflow would pay per pull request again, outside
the pool. The workflows that run per pull request on GitHub-hosted runners
(`fleet-lambda-image.yml`, `verify.yml`) cost nothing on a public
repository and were not waiting for runners either: a GitHub-hosted job waited a median
of 2 seconds for its runner that week (90th percentile 4 seconds), a self-hosted one a
median of 61 minutes on 2026-11-24. `cost` prints those waits by day. So they are left
as they are.

## Failures

`failures` lists, for the same kind of date range, every failed attempt of a self-hosted
lane by cause: the tests nextest lists as not passed at the end of the job's log, or, when
there is none, the error GitHub recorded and the step it ended (a lost runner, a job time
limit, a setup step). For each cause it prints how many attempts failed, how many were run
again in the same run and passed, the first and last day seen, the lanes, and the dollars
of the failed attempts. A job with several failed tests counts once for each and its
dollars are split between them.

It reads the last 3 MB of each job's log, once, and caches only the causes. A runner that
vanishes uploads no log, so a job without one is classified from GitHub's annotation on it
(`runner lost: no contact`). A job with neither is a row of its own (`log not available`) and makes the table
`INCOMPLETE`; a log that shows no failure in its last 3 MB says so. A cause is never
guessed. `CI_POOL_LOGS` names a directory of `<job id>.log` files to read instead.

## When a publish goes in

Every push to a pool's top cancels the top's run and starts another. With publishes
arriving at rate r while a run of length T is in flight (T is 57 minutes, the longest
lane's median), a run finishes with probability e^(-rT), and the runner time spent per
finished run is (e^(rT) - 1)/(rT) runs:

| publishes per hour into the pool | a run finishes | cost per finished run, cancelling | hours to a finished run | cost per publish, queued |
|---|---|---|---|---|
| 0.5 | 0.62 | $3.84 | 1.2 | $3.00 |
| 1 | 0.39 | $5.01 | 1.6 | $3.00 |
| 2 | 0.15 | $8.98 | 2.8 | $1.58 |
| 4 | 0.02 | $34.50 | 10.9 | $0.79 |
| 8 | 0.00 | $788 | 250 | $0.39 |

In the week of 2026-11-19, before pooling, 164 of 265 pull request runs of the lanes
were cancelled by a newer push ($165 of $478): one pull request alone already sat near
the second row. A pool of eight members each publishing at that rate is the last row:
its run never finishes. So a pool cannot take publishes as they come.

`publish` therefore looks at the top's own run first. If it is in flight and no lane of
it has failed, the publish is queued: the commit goes to `refs/ci-pool/pending/<branch>`
on the remote, which starts no run, is visible to every session (`status` lists it) and
is never dropped (a later publish of the same branch must contain the queued commit).
`flush --of <member>` puts everything queued into the pool with one build and one push,
and does nothing while the run is still in flight. So a run that started finishes, each
run costs one run, and a publish gets its verdict within one to two run lengths (57 to
114 minutes at the medians).

A publish goes in at once when there is nothing to wait for: no run in flight, or a
run in which a lane has already failed (its verdict is known, and what is being
published may be the fix). `--now` on `publish` or `flush` goes in regardless. A publish
that goes in takes everything queued for the pool with it in the same push: it rebuilds
every member above, and a commit left queued for one of them would no longer contain
its branch.

A queue entry is removed once its commit is inside its branch, and only while it still
names that commit (`--force-with-lease` on the removal of that one ref, never on a
branch). A publish queued for the same branch in the meantime contains the first and
stays queued.

A new member that joins on top moves no member below it, so the old top's run keeps
going while the new top starts its own. That costs a second run and buys the prefix
evidence a bisect would otherwise have to pay for: on 2026-11-25 the seven-member top's
run finished green while the nine-member top went red, and one probe was left.

Nothing flushes by itself. A job in CI could not: a push made with the workflow's own
token starts no run. Whoever watches the top's run flushes when it ends.

## Moving an existing stack to this tool

A stack kept by hand or by another script is already a pool if its pull requests' bases
form the chain and each branch contains the one below: `status` reads it as it is, with
nothing to convert. From then on `publish` and `build --of` replace whatever merged and
pushed it before. The tool keeps no list of its own, so there is no state to carry over.

## API use

The account's REST limit is shared by every session. `build`, `publish` and `status` make
one paginated listing of the open pull requests per call and one status read per member.
`cost` and `failures` list runs once per day of the range, and read a finished run's jobs
and a failed job's log once ever: both are cached under the git directory.

## Tests

`make test-ci-pool` (`scripts/test-ci-pool.py`, run by the `actionlint` job) drives the
tool against a fake `gh` and git repositories in a temporary directory.
