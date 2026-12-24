#!/usr/bin/env python3
"""Promote the set staging smoked together to the production fleet (.github/workflows/fleet-prod-*.yml).

The set is staging's coordinator image, its web commit and the host and tile image generation the
image release gate verified. Prod takes it only when one staging viewer smoke (both families) ran
against exactly that set: the smoke started after the last of the coordinator and web releases
finished, and after the gate verified the generation (or it is the gate's own verifying smoke),
and staging still runs all three. The release functions are ejc3/aws fcvm-fleet-prod-ci.tf's:
COORDINATOR_RELEASE (release.py, STACK=prod) and IMAGE_RELEASE (publish.py, ProdPublisher).

    prod_release.py enabled WORKFLOW        is the prod stack on, and does no waiting run go before this one
    prod_release.py decide                  the staging set, prod's current release, what changes
    prod_release.py hold --image BOOL       wait (up to HOLD_SECONDS) until prod may change
    prod_release.py image-promote RECEIPT   move prod's templates to a gate-verified receipt
    prod_release.py image-rollback RECEIPT  return prod's templates to their previous release
    prod_release.py record RELEASE          write /fcvm-fleet/prod/release
    prod_release.py current                 the release record, for a manual rollback

The renders image (Pages' and Starts' own hosts) is a track of its own, promoted by
fleet-prod-renders-promote.yml through IMAGE_RELEASE's renders actions (ProdRendersPublisher):

    prod_release.py renders-decide new|again|check|back
                                                    staging's renders release and prod's, and what to do
    prod_release.py renders-hold                    as hold --image true, for the renders hosts too; an hour
                                                    at most in a scheduled run
    prod_release.py renders-promote RECEIPT         move prod's renders templates to staging's release
    prod_release.py renders-rollback RECEIPT PRIOR  return them to the release before
    prod_release.py renders-record RECEIPT PAGES_V4 PAGES_V6 STARTS_V4 STARTS_V6
                                                    record what prod's smoke checked on the release

Each subcommand writes its results to $GITHUB_OUTPUT. Exit 3 means held: nothing changed.
Output carries commits, digests, generations, build ids and run ids: no host, address or account.
"""
import datetime
import importlib.util
import json
import os
import re
import sys
import time
import urllib.parse
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("publish", HERE / "publish.py")
publish = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(publish)

COMMIT = re.compile(r"[0-9a-f]{40}\Z")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}\Z")
VERSION_ID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\Z")
HELD = publish.HELD

# The staging workflows, by file; each one's job that changes staging, and the step in it that does.
WORKFLOWS = {"coordinator": "fleet-coordinator-deploy.yml", "web": "fleet-web-deploy.yml",
             "gate": "fleet-release-gate.yml", "smoke": "fleet-viewer-smoke.yml"}
RELEASES = {"coordinator": ("deploy", "Publish and release the staging coordinator"),
            "web": ("Deploy fcvm-fleet-stage", "Deploy")}
VERIFY_JOB = "Verify or roll back"
VIEWERS = ("IPv4-only viewer", "IPv6 viewer")
RUNS = 30
# The gate writes its record inside its verify job; the two clocks are AWS's and GitHub's.
SKEW_SECONDS = 60
# IMAGE_RELEASE's actions for each track: its status, promotion and rollback.
PAIR = ("prod-status", "promote-prod", "rollback-prod")
RENDERS = ("renders-status", "promote-renders", "rollback-renders")
# Prod's two CPU host classes, as the release function names them, and the variable that says prod has each.
CLASSES = {"renders": "PROD_PAGES_HOST", "starts": "PROD_STARTS_HOST"}
# The workflows of the group fleet-prod-release, and how a renders `back` reads in the list of its runs.
ROLLBACK_WORKFLOW, RENDERS_WORKFLOW = "fleet-prod-rollback.yml", "fleet-prod-renders-promote.yml"
RENDERS_BACK = "Fleet prod renders promote (back)"
# One GitHub-hosted job runs at most 6 hours; the hold leaves the rest of it for the release.
HOLD_SECONDS = 350 * 60
# The daily renders promotion is never urgent: it gives the group back sooner.
SCHEDULED_RENDERS_HOLD_SECONDS = 60 * 60
POLL_SECONDS = 60


class Skip(Exception):
    """Nothing to promote, for a stated reason. Not a failure."""


def output(**values):
    """Write step outputs (JSON for anything but a string) and echo them."""
    lines = [f"{k}={v if isinstance(v, str) else json.dumps(v, sort_keys=True)}" for k, v in values.items()]
    path = os.environ.get("GITHUB_OUTPUT")
    if path:
        with open(path, "a") as handle:
            handle.write("".join(line + "\n" for line in lines))
    for line in lines:
        print(line, flush=True)


def notice(text):
    print(f"::notice::{text}", flush=True)


def when(text):
    """A GitHub timestamp, as seconds since the epoch; None when absent."""
    if not text:
        return None
    return datetime.datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp()


def api(path):
    """GET one GitHub REST resource of this repository."""
    request = urllib.request.Request(
        f"https://api.github.com/repos/{os.environ['GITHUB_REPOSITORY']}/{path}",
        headers={"Authorization": "Bearer " + os.environ["GH_TOKEN"], "Accept": "application/vnd.github+json",
                 "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "fcvm-prod-release"})
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


def runs(workflow):
    """The newest runs of a staging workflow on this repository's main, newest first."""
    repo = os.environ["GITHUB_REPOSITORY"]
    found = api(f"actions/workflows/{workflow}/runs?branch=main&per_page={RUNS}")["workflow_runs"]
    return [r for r in found if r.get("head_branch") == "main" and r.get("event") != "pull_request"
            and (r.get("head_repository") or {}).get("full_name") == repo and COMMIT.fullmatch(r.get("head_sha", ""))]


def jobs(run_id):
    return api(f"actions/runs/{int(run_id)}/jobs?filter=latest&per_page=100")["jobs"]


def job(listed, name):
    """A job by its name, also as a called workflow's job (`<caller job> / <name>`)."""
    found = [j for j in listed if j.get("name") == name or str(j.get("name", "")).endswith(" / " + name)]
    return found[0] if len(found) == 1 else None


def released(kind):
    """The commit staging runs for `kind` and when its release finished: of the listed runs (their
    latest attempts), the release step that succeeded last, since a rerun of an older run can deploy
    after a newer one. A release still running stops the promotion; a failed one left the previous."""
    job_name, step_name = RELEASES[kind]
    latest = None
    for run in runs(WORKFLOWS[kind]):
        found = job(jobs(run["id"]), job_name)
        if found is None or found.get("conclusion") == "skipped":
            continue
        if found.get("status") != "completed":
            raise Skip(f"a staging {kind} release is in progress")
        step = next((s for s in found.get("steps", []) if s.get("name") == step_name), None)
        # A failed wrangler deploy leaves the previous Worker version, and a failed coordinator release
        # restores the previous image (decide() checks staging's pointer against the commit found here).
        if step is None or step.get("conclusion") != "success":
            continue
        finished = when(step["completed_at"])
        if latest is None or finished > latest[1]:
            latest = (run["head_sha"], finished)
    if latest is None:
        raise Skip(f"no staging {kind} release among the last {RUNS} runs")
    return latest


def smokes(since):
    """Every staging viewer smoke whose IPv4 and IPv6 viewers both passed, in a run updated after `since`."""
    found = []
    for kind, workflow in WORKFLOWS.items():
        for run in runs(workflow):
            if run.get("status") != "completed" or (when(run.get("updated_at")) or 0) < since:
                continue
            listed = jobs(run["id"])
            v4, v6 = job(listed, VIEWERS[0]), job(listed, VIEWERS[1])
            if not (v4 and v6 and v4.get("conclusion") == v6.get("conclusion") == "success"):
                continue
            verify = job(listed, VERIFY_JOB) if kind == "gate" else None
            # The smoke runs from its first viewer's start (IPv6's, fleet-viewer-smoke.yml) to its
            # last viewer's end; an unreadable time leaves the bound unknown (covers() refuses it).
            starts = [when(v["started_at"]) for v in (v4, v6)]
            ends = [when(v["completed_at"]) for v in (v4, v6)]
            found.append({"run": int(run["id"]), "workflow": kind,
                          "start": None if None in starts else min(starts),
                          "end": None if None in ends else max(ends),
                          "verify": (when(verify["started_at"]), when(verify["completed_at"]))
                          if verify and verify.get("conclusion") == "success" else None})
    return found


def covers(smoke, floor, verified_at):
    """Whether `smoke` ran against the set: after both releases, and against the verified generation."""
    if smoke["start"] is None or smoke["end"] is None or smoke["start"] < floor:
        return False
    if smoke["start"] >= verified_at:
        return True
    verify = smoke["verify"]
    return bool(verify) and verify[0] - SKEW_SECONDS <= verified_at <= verify[1] + SKEW_SECONDS


def lambda_result(function_env, payload):
    result = publish.invoke(os.environ[function_env], payload)
    if not isinstance(result, dict):
        raise RuntimeError("release function gave no object")
    return result


def entry(release):
    """A release record entry without its own previous."""
    return {k: v for k, v in release.items() if k != "previous"}


def decide():
    """The staging set, prod's current release and what would change; Skip when nothing should."""
    candidate = lambda_result("COORDINATOR_RELEASE", {"action": "candidate"})
    status = lambda_result("IMAGE_RELEASE", {"action": "prod-status"})
    if candidate.get("status") != "ok" or status.get("status") != "ok":
        raise RuntimeError("a release function refused to describe the releases")
    if not status["stage_verified"]:
        raise Skip("staging runs a host and tile generation the image release gate has not verified")
    verified = status["verified"]
    coordinator, coordinator_at = released("coordinator")
    if coordinator not in candidate["stage"]["commits"]:
        raise Skip("staging's coordinator image is not its last successful staging release")
    web, web_at = released("web")
    floor = max(coordinator_at, web_at)
    covering = [s for s in smokes(floor) if covers(s, floor, status["verified_at"])]
    if not covering:
        raise Skip("no staging smoke has run against this set yet")
    smoke = max(covering, key=lambda s: s["end"])
    target = {"coordinator": {"commit": coordinator, "digest": candidate["stage"]["digest"]}, "web_commit": web,
              "generation": verified["generation"], "build_id": verified["build_id"], "smoke_run": smoke["run"]}
    # With the prod lane on, the set carries the lane image staging runs. What a stack runs comes from its
    # release function (the running task's FLEET_LAMBDA_IMAGE); the lane repository's tags only protect images,
    # and stay moved after a cancelled deploy or a hand selection. The candidate is read again here, after the
    # in-progress and smoke checks above, so it describes the staging those checks saw.
    lane = publish.lane_setting("FLEET_LAMBDA_LANE_PROD")
    prior_lane = None
    if lane:
        now = lambda_result("COORDINATOR_RELEASE", {"action": "candidate"})
        if now.get("status") != "ok":
            raise RuntimeError("a release function refused to describe the releases")
        if now["stage"]["digest"] != candidate["stage"]["digest"]:
            raise Skip("staging's coordinator changed while the promotion was deciding")
        for stack in ("stage", "prod"):
            if now[stack].get("lane_error"):
                raise Skip(f"the release function could not read the lane image {stack} runs "
                           f"({now[stack]['lane_error']})")
        staged = now["stage"].get("lambda_digest")
        if not staged:
            raise Skip("staging runs no lane image")
        lane_module, ecr = publish.staging_lane()
        selection = ecr.tagged(lane_module.current("stage"))
        if selection is None or selection.digest != staged:
            raise Skip("staging's lane selection (keep-stage-current) is not the lane image it runs")
        target["lambda_digest"] = staged
        prior_lane = now["prod"].get("lambda_digest") or ""

    record = candidate.get("release")
    prod_receipt = status["prod"]
    if record is not None:
        if record["coordinator"]["digest"] != candidate["prod"]["digest"] \
                or {"generation": record["generation"], "build_id": record["build_id"]} != prod_receipt:
            raise Skip("prod changed outside a promotion: its release record does not describe it")
        # With the lane on, an entry without lambda_digest names no lane image ("").
        if lane and record.get("lambda_digest", "") != prior_lane:
            raise Skip("prod changed outside a promotion: its record names another lane image than it runs")
        # Passed back byte for byte: the record's compare-and-swap takes it as the record it replaces.
        prior = entry(record)
    else:
        commits = candidate["prod"]["commits"]
        prior = {"coordinator": {"commit": commits[0] if len(commits) == 1 else None, "digest": candidate["prod"]["digest"]},
                 "web_commit": None, "worker_version": None, "generation": prod_receipt["generation"],
                 "build_id": prod_receipt["build_id"], "smoke_run": None}
    changes = {"image": {"generation": target["generation"], "build_id": target["build_id"]} != prod_receipt,
               "coordinator": target["coordinator"]["digest"] != prior["coordinator"]["digest"],
               "web": prior["web_commit"] != web}
    if lane:
        # Against what prod runs (empty before its first lane image), never a value written into `prior`.
        changes["lane"] = target["lambda_digest"] != prior_lane
    if not any(changes.values()):
        raise Skip("prod already runs the staging set")
    return target, prior, changes, prior_lane


def classes_on():
    return [kind for kind, name in CLASSES.items() if os.environ.get(name) == "true"]


def unproven():
    """The host classes that prod's smoke has not passed on yet, on the renders release prod runs. The pair's promotion
    leaves them out of its smoke: their first check is the renders promotion's, and must not roll the pair back. A
    renders track that is not there, or cannot say, proves nothing and does not stop the pair either."""
    if os.environ.get("PROD_PAGES_HOST") not in ("true", "false"):
        return list(CLASSES)
    try:
        status = lambda_result("IMAGE_RELEASE", {"action": RENDERS[0]})
        if status.get("status") != "ok":
            raise RuntimeError("refused")
        left = [kind for kind in CLASSES if kind not in status["smoked"]]
    except Exception as error:
        print("::warning::the release function did not say what prod's smoke has passed on "
              f"({type(error).__name__}): this run checks none of prod's own hosts for Pages and Starts", flush=True)
        return list(CLASSES)
    if set(left) & set(classes_on()):
        notice(f"this run does not check prod's own hosts for {', '.join(left)}: no smoke has passed on them yet "
               "(fleet-prod-renders-promote.yml checks them)")
    return left


def renders_record(receipt, pages, starts):
    """Record the classes that a passed smoke checked on `receipt` over both families; whether that is every class prod
    has. The Starts host is not checked while EC2 has none to give, and such a smoke passes."""
    checked = [kind for kind, results, word in (("renders", pages, "success"), ("starts", starts, "passed"))
               if kind in classes_on() and set(results) == {word}]
    if checked:
        result = lambda_result("IMAGE_RELEASE", {"action": "record-renders", "receipt": receipt, "classes": checked})
        if result.get("status") != "recorded":
            raise RuntimeError(f"what prod's smoke checked was not recorded ({result.get('status')})")
    missing = [kind for kind in classes_on() if kind not in checked]
    if missing or not checked:
        print(f"::error::renders release {receipt['generation']} is NOT verified on prod for {', '.join(missing) or 'any class'}. "
              "Prod keeps it, and the next run checks it again", flush=True)
    return bool(checked) and not missing


def renders_decide(request):
    """Staging's renders release and prod's, as (action, receipt, prior): "promote" prod from `prior` to staging's
    `receipt`, or, asked to go `back`, "return" prod from its `receipt` to its `prior`, or, asked to `check`, smoke the
    `receipt` prod runs. Skip when nothing should. A `new` run checks the release prod runs first, while prod has a class
    that no smoke has passed on with it: the class was just created, a run was cancelled, or EC2 had no Starts host.

    A smoke proves the release staging runs only while no staging host is left on an earlier image, which the release
    function says here and checks again before it moves prod. A release prod was returned from is promoted `again` only
    by hand."""
    if os.environ.get("PROD_PAGES_HOST") not in ("true", "false"):
        raise Skip("prod has no renders track yet (ejc3/aws fcvm-fleet-prod-renders.tf)")
    status = lambda_result("IMAGE_RELEASE", {"action": RENDERS[0]})
    if status.get("status") != "ok":
        raise RuntimeError("the release function refused to describe the renders releases")
    stage, prod, previous = status["stage"], status["prod"], status["previous"]
    if request == "back":
        if not previous.get("generation"):
            raise RuntimeError("prod has no earlier renders release to return to")
        # Only one release before is kept, and a return makes the one it left that one.
        if previous["generation"] > prod["generation"]:
            raise RuntimeError(f"prod was already returned from renders release {previous['generation']} to "
                               f"{prod['generation']}, and no earlier one is kept; dispatch with request `again` to promote staging's release")
        return "return", prod, previous
    if request == "check":
        if not prod["generation"] or not classes_on():
            raise RuntimeError("prod has no renders release, or no host class to check it on")
        return "check", prod, previous
    if request == "new" and prod["generation"] and not set(classes_on()) <= set(status["smoked"]):
        return "check", prod, previous
    if not stage["generation"]:
        raise Skip("staging has no renders release")
    if stage == prod:
        raise Skip("prod already runs staging's renders release")
    if stage == previous and request != "again":
        raise Skip("prod was returned from staging's renders release; dispatch this workflow with request again to retry it")
    if status["stage_on_release"] is not True:
        raise Skip("a staging renders or Starts host still runs an earlier image: no smoke can prove the release yet")
    return "promote", stage, prod


def hold(image, deadline=None, clock=time.time, sleep=time.sleep, track=PAIR):
    """Wait until prod may change: asleep when its images change, else no active viewer for 5 minutes.
    Returns whether it may; never changes anything."""
    deadline = deadline or clock() + HOLD_SECONDS
    while True:
        if image:
            status = lambda_result("IMAGE_RELEASE", {"action": track[0]})
            ok, reason = status.get("asleep") is True, status.get("reason")
        else:
            status = lambda_result("COORDINATOR_RELEASE", {"action": "quiet"})
            ok, reason = status.get("status") == "quiet", status.get("reason")
        if ok:
            return True
        if clock() >= deadline:
            notice(f"held: prod did not become free to change ({reason if isinstance(reason, str) else 'unknown'}); "
                   "nothing changed, and the next promotion run tries again")
            return False
        sleep(POLL_SECONDS)


def renders_hold(clock=time.time, sleep=time.sleep):
    seconds = SCHEDULED_RENDERS_HOLD_SECONDS if os.environ.get("GITHUB_EVENT_NAME") == "schedule" else HOLD_SECONDS
    return hold(True, deadline=clock() + seconds, clock=clock, sleep=sleep, track=RENDERS)


def receipt_of(value):
    receipt = {"generation": value["generation"], "build_id": value["build_id"]}
    if type(receipt["generation"]) is not int or not isinstance(receipt["build_id"], str):
        raise ValueError("a receipt is a generation and a build id")
    return receipt


# The image release function takes Terraform's backend lock, as the coordinator release does (publish.release). With
# ejc3/aws#1014 applied it answers busy while someone else holds the lock (an apply, a plan, another release), and the
# call is made again a minute later; until then a held lock is still a function error, as in run 45149811634.
BUSY_ATTEMPTS = 11


class LockHeld(RuntimeError):
    """The image release answered busy every time: Terraform's lock stayed held, and nothing ran."""


def image_call(payload, sleep=None, deadline=None, clock=time.time):
    """One image release call, made again while the function answers busy: at most BUSY_ATTEMPTS calls, and none
    after `deadline`."""
    sleep = sleep or time.sleep
    for attempt in range(BUSY_ATTEMPTS):
        result = lambda_result("IMAGE_RELEASE", payload)
        if result.get("status") != "busy":
            return result
        if attempt == BUSY_ATTEMPTS - 1:
            break
        if deadline is not None and clock() >= deadline:
            raise LockHeld("Terraform's lock stayed held until the deadline: the image release did not run")
        print(f"Terraform's lock is held; asking the image release again in {POLL_SECONDS} seconds", flush=True)
        sleep(POLL_SECONDS)
    raise LockHeld("Terraform's lock stayed held: the image release did not run")


def image_prod(track=PAIR):
    """The receipt prod's image pointer names (prod-status takes no lock)."""
    return lambda_result("IMAGE_RELEASE", {"action": track[0]}).get("prod")


def image_promote(receipt, sleep=None, track=PAIR):
    before = image_prod(track)
    try:
        result = image_call({"action": track[1], "receipt": receipt}, sleep)
    except LockHeld:
        # Busy every time is not proof that nothing moved: publish.invoke retries a call that ended without a result
        # while the function went on, and that first call may have completed (or been killed holding the lock).
        # The function writes prod's pointer last, after every template moved (ProdPublisher.move), and a later
        # promote-prod answers "unchanged" for exactly that state, so a pointer naming the receipt is the completed
        # promotion (checked first: a rerun can find prod on the receipt before and after). A pointer still naming
        # what prod ran before the call is held: no rollback, and the next promotion tries again. Anything else is
        # a failure, and the rollback runs; that includes a prod-status that named no receipt (refused), because
        # two unreadable answers are not "nothing moved".
        now = image_prod(track)
        if now is not None and now == receipt:
            return "unchanged"
        if before is not None and now == before:
            raise publish.Held("Terraform's lock stayed held before prod's images moved") from None
        raise RuntimeError("Terraform's lock stayed held, and prod's images name neither the release it ran nor the "
                           "promoted one") from None
    status = result.get("status")
    if status == "held":
        # Prod woke; or, for the renders image, staging moved on or put a host on an earlier image.
        raise publish.Held("prod's images could not move yet")
    if status not in ("promoted", "unchanged") or receipt_of(result) != receipt:
        raise RuntimeError(f"the prod image promotion did not complete ({status})")
    return status


def image_rollback(receipt, want, deadline=None, clock=time.time, sleep=None, track=PAIR):
    """Return prod's images from `receipt` to their previous release, which must be `want`; waits for
    prod to sleep (the templates change only then) until the deadline."""
    sleep = sleep or time.sleep
    deadline = deadline or clock() + HOLD_SECONDS
    current = image_prod(track)
    if current == want:
        return "unchanged"  # the promotion never moved them
    if current != receipt:
        raise RuntimeError("prod's images are neither the promoted release nor the previous one")
    while True:
        # Terraform's lock held: keep asking every minute until the rollback's own deadline, as for a prod that is
        # awake. A rollback that could not run by then fails (LockHeld is a RuntimeError, never held).
        try:
            result = image_call({"action": track[2], "receipt": receipt}, sleep, deadline, clock)
        except LockHeld:
            if clock() >= deadline:
                raise
            sleep(POLL_SECONDS)
            continue
        status = result.get("status")
        if status in ("rolled_back", "unchanged"):
            if receipt_of(result) != want:
                raise RuntimeError("prod's images returned to a release other than the previous one")
            return status
        if status != "held":
            raise RuntimeError(f"the prod image rollback did not complete ({status})")
        if clock() >= deadline:
            raise RuntimeError("prod did not sleep, so its images could not be rolled back")
        sleep(POLL_SECONDS)


def record(target, worker_version, previous):
    release = {**target, "worker_version": worker_version or None,
               "previous": previous if previous and (previous.get("coordinator") or {}).get("commit") else None}
    result = lambda_result("COORDINATOR_RELEASE", {"action": "record", "release": release})
    if result.get("status") not in ("recorded", "unchanged"):
        raise RuntimeError(f"the release record was not written ({result.get('status')})")
    return result["status"]


def enabled():
    """Whether to look for a promotion at all: not while the prod stack is off."""
    if os.environ.get("ENABLED") != "true":
        notice("the prod stack is off (repository variable FLEET_PROD_ENABLED is not true): nothing to promote, "
               "and staging is untouched")
        return False
    return True


def waiting(workflow):
    """Its runs that wait. This run holds the group, so a run of a member that has neither started nor ended waits for it."""
    return [r for r in runs(workflow) if r.get("status") not in ("in_progress", "completed")]


def superseded(workflow):
    """Why this run of `workflow` ends now that it has the group, or None. Every waiting run keeps its place, so an
    automatic run ends for a waiting rollback, and for a newer run of its own, which decides afresh. A run someone
    dispatched never does; the image release gate's dispatch is automatic. No answer from GitHub ends nothing."""
    if os.environ.get("GITHUB_EVENT_NAME") == "workflow_dispatch" and os.environ.get("GITHUB_ACTOR") != "github-actions[bot]":
        return None
    try:
        waits = {name: waiting(name) for name in {ROLLBACK_WORKFLOW, RENDERS_WORKFLOW, workflow}}
        if waits[ROLLBACK_WORKFLOW] or any(r.get("display_title") == RENDERS_BACK for r in waits[RENDERS_WORKFLOW]):
            return "a rollback is waiting"
        if any(r["run_number"] > int(os.environ["GITHUB_RUN_NUMBER"]) for r in waits[workflow]):
            return "a newer run of this workflow is waiting"
    except Exception as error:
        print(f"::warning::GitHub did not say which prod releases are waiting ({type(error).__name__}): this run goes on", flush=True)
    return None


def go_on(workflow):
    if not enabled():
        return False
    reason = superseded(workflow)
    if reason is None:
        return True
    text = f"Superseded: {reason}. This run ended before it looked at staging or prod, and changed nothing."
    notice(text)
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a") as handle:
            handle.write(text + "\n")
    return False


def main(argv):
    action, rest = argv[0], argv[1:]
    try:
        if action == "enabled":
            output(run="true" if go_on(rest[0]) else "false")
        elif action == "decide":
            try:
                target, prior, changes, prior_lane = decide()
            except Skip as skip:
                notice(f"nothing promoted: {skip}")
                output(promote="false")
                return 0
            output(promote="true", target=target, prior=prior, image=str(changes["image"]).lower(),
                   coordinator=str(changes["coordinator"]).lower(), web=str(changes["web"]).lower(),
                   lane=str(changes.get("lane", False)).lower(),
                   # The lane image prod ran before (empty: none), for a rollback; set only with the prod lane on.
                   **({"prior_lane": prior_lane} if prior_lane is not None else {}), unproven=",".join(unproven()))
        elif action == "hold":
            if rest[:1] != ["--image"] or rest[1:] not in (["true"], ["false"]):
                raise ValueError("hold --image true|false")
            output(free="true" if hold(rest[1] == "true") else "false")
        elif action == "image-promote":
            output(image=image_promote(receipt_of(json.loads(rest[0]))))
        elif action == "image-rollback":
            output(image=image_rollback(receipt_of(json.loads(rest[0])), receipt_of(json.loads(rest[1]))))
        elif action == "renders-decide":
            if rest not in (["new"], ["again"], ["check"], ["back"]):
                raise ValueError("renders-decide new|again|check|back")
            try:
                what, receipt, prior = renders_decide(*rest)
            except Skip as skip:
                notice(f"no renders image promoted: {skip}")
                output(action="none")
                return 0
            # Prod's smoke has something to check only once a class exists there.
            output(action=what, receipt=receipt, prior=prior, classes=str(bool(classes_on())).lower())
        elif action == "renders-hold":
            output(free="true" if renders_hold() else "false")
        elif action == "renders-promote":
            output(image=image_promote(receipt_of(json.loads(rest[0])), track=RENDERS))
        elif action == "renders-rollback":
            output(image=image_rollback(receipt_of(json.loads(rest[0])), receipt_of(json.loads(rest[1])), track=RENDERS))
        elif action == "renders-record":
            return 0 if renders_record(receipt_of(json.loads(rest[0])), rest[1:3], rest[3:5]) else 1
        elif action == "record":
            output(record=record(json.loads(rest[0]), rest[1] or None, json.loads(rest[2])))
        elif action == "current":
            answer = lambda_result("COORDINATOR_RELEASE", {"action": "candidate"})
            release = answer.get("release")
            if not release or not release.get("previous"):
                raise RuntimeError("prod has no recorded previous release to roll back to")
            # The lane flag comes from both entries: the previous set's lane image when it names one, else none
            # when the set being left names one, else no flag (today's release, which leaves FLEET_LAMBDA_IMAGE
            # alone and so needs no lane read).
            previous = release["previous"]
            back = previous.get("lambda_digest")
            lane = back if back else "none" if release.get("lambda_digest") else ""
            if back or release.get("lambda_digest"):
                # What prod runs must be what the record's current entry names (an entry without lambda_digest names
                # none), or what its previous one names with its coordinator: a rollback whose Coordinator step
                # applied and whose later step failed, so the record job did not run. A rerun finishes it.
                runs = answer.get("prod") or {}
                if runs.get("lane_error"):
                    raise RuntimeError(f"the release function could not read the lane image prod runs ({runs['lane_error']})")
                running = runs.get("lambda_digest") or ""
                resumed = runs.get("digest") == previous["coordinator"]["digest"] and running == (back or "")
                if running != release.get("lambda_digest", "") and not resumed:
                    raise RuntimeError("prod runs another lane image than its release record names; recover by hand: "
                                       "publish.py --stack prod --force --commit C --digest D --lambda-digest <the "
                                       "lane digest to run, or none>, then prod_release.py record")
            output(current=entry(release), previous=release["previous"], lane=lane)
        else:
            raise ValueError("unknown action")
    except publish.Held:
        print(json.dumps({"status": "held"}), flush=True)
        return HELD
    except Exception as error:
        # Fixed text and the error type only: never a response body or a credential.
        print(json.dumps({"status": "failed", "action": action, "errorType": type(error).__name__,
                          "error": str(error) if isinstance(error, (RuntimeError, ValueError)) and not isinstance(
                              error, publish.CommandFailed) else None,
                          **({"code": error.code} if isinstance(error, publish.CommandFailed) and error.code else {})}),
              flush=True)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
