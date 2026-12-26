#!/usr/bin/env python3
"""The image release gate's client: .github/workflows/fleet-release-gate.yml runs it.

The gate is a Lambda in the control account (ejc3/aws fcvm-fleet-ami-pipeline.tf,
`fcvm_ami_release_gate`; publish.py `gate_handler`). Its status names the live release receipt
(`generation`, `build_id`) and the placement serving it: `current` (every live host and tile runs
the receipt's images), `settled` (every live host has been up long enough to serve),
`release_hosts` and `release_tiles` (the instance ids of the live hosts on the release's host
image and of the live EC2 tiles on its tile image), and a `digest` of that placement.
`changed_kinds` lists which image kinds differ from the previous release. `verify` and `rollback` take the receipt and the digest and the gate refuses either if the live receipt or
the placement has moved (ejc3/aws#862). Instance ids are never printed or handed on: `status`
replaces them by digests (attribution_digest), the form the smoke records them in.

    release_gate.py status [--settle-seconds N]  (N: ask again while the release is still settling)
    release_gate.py status --spaced              (not ready while QUIET_SECONDS holds a check back)
    release_gate.py status --settle-seconds N --wake NUMBER --for-generation N
                                               (in the check: whether it may wake a sleeping fleet)
    release_gate.py keep-awake                 (in the check: until its IPv6 viewer's smoke starts)
    release_gate.py summary SMOKE.jsonl        (in each smoke family's job)
    release_gate.py decide --before STATUS --v4 SUMMARY --v6 SUMMARY
    release_gate.py again --generation N --since UNIX_TIME [--asleep true]
                                               (start the next gate run soon)

Only a verdict the release caused decides anything:
- both families ran every mode's probes (each reported its summary line),
- every probe is attributed: the smoke recorded, for each, the hosts or EC2 tile instances /live
  said served it, every host is one of the after-status's release hosts and every tile instance
  one of its release tiles, and
- the placement was ready before the probes and is identical after them: the same receipt, the
  same digest, current and settled. A no-agent rollback (no release host registered, and no probe
  names one) needs only the same receipt and release hosts: tiles may have moved meanwhile.
All passes verify the receipt. An attributed, positive application failure rolls it back
only if that probe served a changed image and neither family has an inconclusive probe.
Failure on an unchanged image alone does not verify or roll back the receipt. A socket, DNS, TLS, authentication,
setup, decoder, timeout or coordinator failure still fails the smoke, but it does not prove
the release failed. Missing or ambiguous evidence decides nothing, and a later run retries.
The rollback includes the failing family's hashed host and tile attribution so the gate can
validate it again against the live placement under the publication lock.
"""
import argparse
import calendar
import hashlib
import json
import re
import os
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))  # when a test loads this file by path
from lambda_call import lambda_call  # noqa: E402

FUNCTION = "fcvm-fleet-ami-release-gate"
MODES = ["wall", "phones", "windows", "minecraft", "potato"]
# Modes the staging smoke also probes that a release host serves: Starts runs on the GPU host
# (#2768). Pages runs on the renders host, outside the release's placement, so it is not one.
ALSO_PROBED = ["starts"]
NOT_CURRENT = "a live host or tile runs an image other than the release's"
NOT_SETTLED = "a live host is still coming up"
NO_HOST = "no live host runs the release's host image"
OFF_RELEASE = "has a probe served by a"

# An unverified generation that is still settling, or whose run decided nothing, is looked at
# again AGAIN_DELAY seconds after the run instead of at the schedule's next run (8 to 37 minutes
# apart, median 9.3, from 2026-11-15 to 2026-11-18). It stops AGAIN_SECONDS after the gate first
# saw the generation; the schedule keeps looking after that. The first sighting is carried in
# each dispatched run's `since` input and title (fleet-release-gate.yml run-name), so a scheduled
# run that takes a dispatched one's place in the queue cannot restart the clock.
WORKFLOW_FILE = "fleet-release-gate.yml"
AGAIN_DELAY = 60
SETTLE_POLL = 20  # seconds between two looks at a placement that is still settling
AGAIN_SECONDS = 2 * 3600
TITLE = re.compile(r"Fleet image release gate: generation ([0-9]+) since ([0-9]+)(?: wake ([0-9]+))?")

# A release that finds staging asleep has no host to smoke, and nothing else wakes staging for it:
# generation 40 (2026-12-20) stood unverified with every run skipping the check. A look that
# finds no release host therefore starts one run that may wake the fleet: its check's smoke
# connects as a viewer, and the run after it finds the hosts up. Each wake starts a GPU host, and
# each check keeps it up, so both are bounded per generation: at most WAKE_TRIES such runs, none
# later than WAKE_SECONDS after the first, and no further run of the gate's own AGAIN_SECONDS
# after the first. The half hour between the two leaves the last wake time for its check. A run's
# title carries its number, so the bounds are read from the history. A cancelled run counts too:
# one whose job hit its time limit is listed as cancelled and has woken the fleet. The check asks
# may_wake once it has its turn on staging, and its smoke wakes nothing without a yes.
WAKE_TRIES = 3
WAKE_SECONDS = 90 * 60
# The step that fails when those bounds are used up. Its name is the record, in the history, that
# this was reported: the first run to find them used up fails, whoever started it, and later ones
# only warn.
GAVE_UP = "Report that staging's wakes are used up"
# The schedule goes on after that, and its runs come closer together than the 10 minutes the
# fleet stays up after a viewer: a check in each would keep up a fleet the gate itself woke. So
# from then on a run checks only when no check ended in the last QUIET_SECONDS. A fleet still up
# after them is kept up by somebody else.
QUIET_SECONDS = 20 * 60

# A verdict is bound to the placement read before the probes, and the IPv6 viewer probes only once
# a self-hosted runner has started for it: 10.9 to 18.2 minutes when none is idle
# (fleet-viewer-smoke.yml). The fleet sleeps 10 minutes after its last viewer, so it fell asleep in
# between and the smoke woke other machines (run 50589140656, #2827). Until that viewer's smoke step
# starts (its checkout and ffmpeg come after the runner), keep-awake joins staging as a viewer every
# KEEP_AWAKE_JOIN seconds, for KEEP_AWAKE_SECONDS at most: a runner that never starts must not keep
# staging up. A look reads the run's jobs from GitHub, out of the job token's hourly requests.
KEEP_AWAKE_JOIN = 240
KEEP_AWAKE_LOOK = 60
KEEP_AWAKE_SECONDS = 30 * 60
# The coordinator's --idle-scale-down default: a fleet without a viewer for this long may sleep, and
# a join would wake it outside may_wake's bounds.
FLEET_IDLE = 600
IPV6_VIEWER = "/ IPv6 viewer"
IPV6_SMOKE_STEP = "Every mode over IPv6, take-over"
SMOKE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../coord/stage-smoke.py")

# Longer than the gate function's own 900 s timeout, so the CLI waits for a long rollback
# instead of invoking the function again while it runs.
READ_TIMEOUT = 905
# A verdict is asked for again while Terraform or a publisher holds the lock it needs.
BUSY_ATTEMPTS = 11
BUSY_WAIT = 60


def invoke(payload, run=subprocess.run):
    """One gate call, made again when the CLI could not complete it. Every gate action is safe to
    repeat: status reads, verify records the same receipt, and the gate answers a repeated rollback
    of a committed receipt with the committed answer (ejc3/aws publish.py `gate`)."""
    if os.environ.get("RELEASE_GATE") != FUNCTION:
        raise SystemExit(f"release_gate: RELEASE_GATE must name {FUNCTION}")
    return lambda_call("release_gate", FUNCTION, FUNCTION, payload, ("--cli-read-timeout", str(READ_TIMEOUT)), run)


def verdict_call(payload, run=subprocess.run):
    """One verify or rollback, made again while the function answers busy (nothing ran). The function
    checks the receipt and the placement again under its lock, so a verdict that waited is still
    about the release that was smoked."""
    for attempt in range(BUSY_ATTEMPTS):
        answer = invoke(payload, run)
        if answer.get("status") != "busy":
            return answer
        if attempt < BUSY_ATTEMPTS - 1:
            print(f"release_gate: the publication lock is held; trying again in {BUSY_WAIT} s", flush=True)
            time.sleep(BUSY_WAIT)
    raise SystemExit(f"release_gate: the publication lock stayed held: no {payload['action']} of generation "
                     f"{payload['receipt']['generation']}")


DIGEST = re.compile(r"[0-9a-f]{64}")


def attribution_digest(instance):
    """An instance id as the smoke and the status output name it (fleet/coord/stage-smoke.py
    computes the same one; fleet/coord/test_release.py pins the two together)."""
    return hashlib.sha256(b"fcvm-release-gate\0" + instance.encode()).hexdigest()


def redact(status):
    """The status with its release instance ids replaced by their digests."""
    value = json.loads(json.dumps(status))
    placement = value.get("placement") if isinstance(value, dict) else None
    if isinstance(placement, dict):
        for key in ("release_hosts", "release_tiles"):
            if isinstance(placement.get(key), list):
                placement[key] = [attribution_digest(i) if isinstance(i, str) else None for i in placement[key]]
    return value


def outputs(values):
    path = os.environ.get("GITHUB_OUTPUT")
    if path:
        with open(path, "a") as handle:
            for key, value in values.items():
                handle.write(f"{key}={value}\n")


def receipt(status):
    """The receipt a status names, or None when it names none."""
    if (isinstance(status, dict) and type(status.get("generation")) is int
            and isinstance(status.get("build_id"), str) and status["build_id"]):
        return {"generation": status["generation"], "build_id": status["build_id"]}
    return None


def placement_problem(status):
    """Why a status's placement cannot carry a verdict, or None when it can."""
    if receipt(status) is None:
        return "the status names no release receipt"
    p = status.get("placement")
    if not isinstance(p, dict):
        return "the status reports no placement"
    if p.get("current") is not True:
        return NOT_CURRENT
    if p.get("settled") is not True:
        return NOT_SETTLED
    for key in ("release_hosts", "release_tiles"):
        if not isinstance(p.get(key), list) or not all(isinstance(i, str) and DIGEST.fullmatch(i) for i in p[key]):
            return f"the placement does not list its {key}"
    if not p["release_hosts"]:
        return NO_HOST
    if not isinstance(p.get("digest"), str) or not p["digest"]:
        return "the placement has no digest"
    kinds = p.get("changed_kinds")
    if (not isinstance(kinds, list) or any(kind not in ("host", "tile") for kind in kinds)
            or len(set(kinds)) != len(kinds)):
        return "the placement does not identify its changed image kinds"
    return None


def family_summary(raw, family):
    """A family's smoke summary, or None when that family did not report one."""
    try:
        value = json.loads(raw) if raw else None
    except ValueError:
        return None
    if (isinstance(value, dict) and value.get("family") == family
            and type(value.get("probes")) is int and value["probes"] > 0
            and type(value.get("failed")) is int and 0 <= value["failed"] <= value["probes"]
            and isinstance(value.get("modes"), list) and all(isinstance(m, str) for m in value["modes"])
            and len(set(value["modes"])) == len(value["modes"])
            and set(MODES) <= set(value["modes"]) <= set(MODES) | set(ALSO_PROBED)):
        return value
    return None


def unattributed(summary, placement):
    """Why a family's probes cannot be laid on the release, or None when each one can: every probe
    names a host or tile instance, every host is a release host and every tile instance a release
    tile. A probe that ran on something else, or that /live named nothing for, is no evidence
    about the release, whatever it found."""
    entries = summary.get("attribution")
    if not isinstance(entries, list) or len(entries) != summary["probes"]:
        return "does not attribute every probe"
    hosts, tiles = set(placement["release_hosts"]), set(placement["release_tiles"])
    modes = set()
    failed = 0
    for entry in entries:
        named = (entry.get("hosts"), entry.get("instances")) if isinstance(entry, dict) else (None, None)
        if not all(isinstance(n, list) and all(isinstance(i, str) and DIGEST.fullmatch(i) for i in n) for n in named):
            return "has a probe without host attribution"
        if not named[0] and not named[1]:
            return "has a probe /live named no host or tile instance for"
        if not set(named[0]) <= hosts or not set(named[1]) <= tiles:
            # Which probe, in words the public run log may carry (#2827): its mode and tile, never a digest.
            # A mode the gate knows, and a tile only as a coordinator id `<kind>:<number>` of the kinds
            # fleet/core/src/view.rs names (an aggregate's id names its host, so it is never printed).
            mode, tile = entry.get("mode"), entry.get("tile")
            where = " ".join(w for w in (mode if mode in (*MODES, "aggregate", *ALSO_PROBED) else None,
                                         tile if isinstance(tile, str) and re.fullmatch(r"(?:fcvm|ec2|lambda|phone|win|mc):[0-9]{1,4}( take-over)?", tile) else None)
                             if w)
            kind = "host" if not set(named[0]) <= hosts else "tile instance"
            return f"{OFF_RELEASE} {kind} not on the release's images" + (f" ({where})" if where else "")
        mode, verdict, ok = entry.get("mode"), entry.get("verdict"), entry.get("ok")
        if mode not in (*MODES, "aggregate", *ALSO_PROBED):
            return "has a probe for an unknown mode"
        if verdict not in ("pass", "image_failure", "inconclusive") or ok is not (verdict == "pass"):
            return "has a probe without a valid verdict"
        if verdict == "image_failure" and (mode in ("aggregate", "potato")
                or len(named[0]) + len(named[1]) != 1 or (named[1] and mode != "wall")):
            return "has an image failure without one direct host or tile instance"
        modes.add(mode)
        failed += not ok
    if not set(MODES) <= modes:
        return "has no probe for at least one required mode"
    if not set(summary["modes"]) <= modes:
        return "has no probe for at least one declared mode"
    if failed != summary["failed"]:
        return "has a failure count inconsistent with its probes"
    return None


def agent_snapshot(raw):
    """The coordinator's record of registered agents (fleet/coord/stage-smoke.py --agents):
    {"since": ms, "registered": [digests], "observed_at": ms}, every host whose agent said hello
    since `since` (the coordinator's start or resume), or None when there is none to read."""
    try:
        value = json.loads(raw) if raw else None
    except ValueError:
        return None
    if (isinstance(value, dict) and set(value) == {"since", "registered", "observed_at"}
            and isinstance(value["registered"], list)
            and all(isinstance(a, str) and DIGEST.fullmatch(a) for a in value["registered"])
            and type(value["since"]) is int and value["since"] > 0
            and type(value["observed_at"]) is int and value["observed_at"] >= value["since"]):
        return value
    return None


def named_hosts(raw):
    """The host digests a family's smoke output says served its probes, whether or not
    family_summary accepts it as a summary (#2817): a summary rejected for its mode list or its
    counts still says which hosts served."""
    try:
        value = json.loads(raw) if raw else None
    except ValueError:
        return set()
    entries = value.get("attribution") if isinstance(value, dict) else None
    named = set()
    for entry in entries if isinstance(entries, list) else []:
        hosts = entry.get("hosts") if isinstance(entry, dict) else None
        if isinstance(hosts, list):
            named |= {h for h in hosts if isinstance(h, str)}
    return named


def served(named, hosts):
    """Whether a reported probe names one of `hosts`: a host that served a probe ran its agent,
    whatever the coordinator's record says. `named` is each family's named_hosts."""
    return any(set(hosts) & family for family in named.values())


def decide(before, v4, v6, run, agents=""):
    problem = placement_problem(before)
    if problem:
        return None, f"no verdict: before the probes {problem}"
    summaries = {"v4": family_summary(v4, "v4"), "v6": family_summary(v6, "v6")}
    missing = [name for name, value in summaries.items() if value is None]
    snapshot = agent_snapshot(agents)
    if missing and snapshot is None:
        return None, (f"no verdict: {' and '.join(missing)} reported no probe summary "
                      "(setup, credentials, runner or coordinator)")
    after = redact(invoke({"action": "status"}, run))
    problem = placement_problem(after)
    if problem:
        return None, f"no verdict: after the probes {problem}"
    changed = set(after["placement"]["changed_kinds"])
    if receipt(after) != receipt(before) or changed != set(before["placement"]["changed_kinds"]):
        return None, "no verdict: the release or its placement changed during the probes"
    # Probes decide only on the placement they ran on. A no-agent claim names only the release's
    # hosts, so a tile replaced meanwhile (a Spot interruption) does not touch it as long as the
    # release hosts held still; it is bound to the placement after the probes, the one the
    # agents were read against.
    held = after["placement"]["digest"] == before["placement"]["digest"]
    hosts_held = set(after["placement"]["release_hosts"]) == set(before["placement"]["release_hosts"])
    # Probes that can be laid on the release decide. Only when they cannot (no summary, or probes
    # /live named no release host for) does the coordinator's record of registrations: a host
    # image that boots but never starts its agent leaves the smoke no tile to probe, and the record
    # then holds none of the release's hosts. The gate (ejc3/aws publish.py) checks the hosts are
    # exactly the live release hosts, launched after the record began and long enough before the
    # read that an agent would have registered.
    problem = (f"no verdict: {' and '.join(missing)} reported no probe summary "
               "(setup, credentials, runner or coordinator)") if missing else None
    for name, summary in summaries.items():
        if problem is None:
            reason = unattributed(summary, after["placement"])
            problem = f"no verdict: {name} {reason}" if reason else None
            if reason and not held and reason.startswith(OFF_RELEASE):
                # Checked against the placement after the probes, a probe of an instance replaced
                # since is off it (#2827): say the placement moved, and which probe it moved under.
                problem = f"no verdict: the release or its placement changed during the probes ({name} {reason})"
    if problem is None and not held:
        # Probes that all name release instances say the release's hosts served; they decide on
        # the placement they ran on or not at all, and are never read as a missing agent.
        return None, "no verdict: the release or its placement changed during the probes"
    if problem is not None:
        hosts = after["placement"]["release_hosts"]
        named = {"v4": named_hosts(v4), "v6": named_hosts(v6)}
        if snapshot is None or set(hosts) & set(snapshot["registered"]) or served(named, hosts):
            return None, problem
        if not hosts_held:
            return None, "no verdict: no release host registered an agent, but the release hosts changed during the probes"
        if "host" not in changed:
            return None, "no verdict: no release host registered an agent, but this release did not change the host image"
        # The gate checks the coordinator's record began before every release host launched, so
        # "not registered since `since`" covers each host's whole life.
        return {"action": "rollback", "receipt": receipt(before), "placement": after["placement"]["digest"],
                "evidence": {"kind": "no_agent", "hosts": sorted(hosts), "observed_at": snapshot["observed_at"],
                             "coordinator_since": snapshot["since"]}}, None
    evidence = None
    saw_failure = False
    for family, summary in summaries.items():
        for entry in summary["attribution"]:
            if entry["verdict"] == "inconclusive":
                return None, f"no verdict: {family} has an inconclusive probe"
            if entry["verdict"] != "image_failure":
                continue
            saw_failure = True
            # Each positive failure names one direct instance. An unchanged image does
            # not prove why this release fails and cannot mask an eligible proof later.
            kind = "host" if entry["hosts"] else "tile"
            if evidence is None and kind in changed:
                evidence = {"kind": "image_failure", "family": family,
                            "hosts": entry["hosts"], "instances": entry["instances"]}
    if saw_failure and evidence is None:
        return None, "no verdict: the failed probes served only unchanged images"
    payload = {"action": "rollback" if evidence else "verify", "receipt": receipt(before),
               "placement": before["placement"]["digest"]}
    if evidence:
        payload["evidence"] = evidence
    return payload, None


class HistoryUnread(SystemExit):
    """The gate's own run history could not be read."""


def gh_json(run, *argv):
    result = run(["gh", "run", *argv], capture_output=True, text=True)
    if result.returncode != 0:
        raise HistoryUnread(f"release_gate: reading the gate's run history failed (gh run {argv[0]}, exit "
                            f"{result.returncode}); without it neither the two-hour bound nor the wakes can be checked")
    return json.loads(result.stdout or "[]")


def unix(text):
    """GitHub's timestamp in Unix time."""
    return calendar.timegm(time.strptime(text, "%Y-%m-%dT%H:%M:%SZ"))


def history(generation, run):
    """What the titles of the gate's dispatched runs say of `generation`: when it was first seen (a
    list), and each listed wake as (number, when it began). A run of another branch is not the
    gate's: its jobs do not start."""
    seen, wakes = [], []
    for item in gh_json(run, "list", "--workflow", WORKFLOW_FILE, "--event", "workflow_dispatch",
                        "--branch", "main", "--limit", "200", "--json", "displayTitle,createdAt"):
        match = TITLE.fullmatch(str(item.get("displayTitle", "")) if isinstance(item, dict) else "")
        if match and match.group(1) == generation:
            seen.append(int(match.group(2)))
            if match.group(3):
                wakes.append((int(match.group(3)), unix(item["createdAt"])))
    return seen, wakes


def jobs_of(runs, run):
    for item in runs:
        yield from gh_json(run, "view", str(item["databaseId"]), "--json", "jobs")["jobs"]


def gave_up(wakes, run):
    """Whether a run since the first of `wakes` reported that they are used up."""
    if not wakes:
        return False
    failed = gh_json(run, "list", "--workflow", WORKFLOW_FILE, "--status", "failure", "--limit", "50",
                     "--json", "databaseId,createdAt")
    begun = min(at for _, at in wakes)
    return any(step["name"] == GAVE_UP and step["conclusion"] == "failure"
               for job in jobs_of([f for f in failed if unix(f["createdAt"]) >= begun], run) for step in job["steps"])


def checked_lately(now, run):
    """Whether a job of any gate run's release check ended in the last QUIET_SECONDS."""
    recent = [r for r in gh_json(run, "list", "--workflow", WORKFLOW_FILE, "--status", "completed", "--limit", "50",
                                 "--json", "databaseId,updatedAt") if now - unix(r["updatedAt"]) < QUIET_SECONDS]
    return any(job["name"].startswith("Release check /") and job["conclusion"] != "skipped"
               and now - unix(job["completedAt"]) < QUIET_SECONDS for job in jobs_of(recent, run))


def may_wake(generation, authority, number, run):
    """Why this check may not wake the sleeping fleet for the live `generation`, or None when it
    may. `authority` and `number` are the generation and the wake its run was started with. It is
    asked once the check has its turn on staging, which can be long after the run began."""
    if not re.fullmatch(r"[1-9][0-9]*", number or ""):
        return "this run was not started to wake it"
    if authority != generation:
        return f"this run was started to wake it for generation {authority}"
    if os.environ.get("GITHUB_RUN_ATTEMPT", "1") != "1":
        return "this run is a rerun, and its wake is spent"
    try:
        wakes = history(generation, run)[1]
    except HistoryUnread as unread:
        return str(unread)
    # Its own title is the only one with this number or a higher one.
    if int(number) > WAKE_TRIES or sum(n >= int(number) for n, _ in wakes) != 1:
        return f"wake {number} is not the next of {WAKE_TRIES}"
    if int(time.time()) - min(at for _, at in wakes) >= WAKE_SECONDS:
        return f"the first wake was {WAKE_SECONDS // 60} minutes ago or more"
    return None


def again(generation, since, run=subprocess.run, asleep=False):
    """Dispatch the next gate run for an unverified `generation`, unless the gate first saw it
    AGAIN_SECONDS ago or more. `asleep`: this run found no release host and woke none, so the
    next one may wake the fleet. From a generation's first wake on, AGAIN_SECONDS count from that
    wake, and the first run to find the wakes or the time used up hands the workflow the reason
    to fail with (gave_up)."""
    if not re.fullmatch(r"[1-9][0-9]*", generation or ""):
        print("release_gate: no unverified generation; the schedule looks again")
        return 0
    earlier, wakes = history(generation, run)
    now = int(time.time())
    seen = [now] + ([int(since)] if re.fullmatch(r"[0-9]+", since or "") else [])
    first = min(t for t in seen + earlier if t <= now)
    # The highest number, not how many are listed: older runs leave the list.
    last = max((n for n, _ in wakes), default=0)
    spent = now - min(at for _, at in wakes) if wakes else 0
    if wakes and (spent >= AGAIN_SECONDS
                  or asleep and (last >= WAKE_TRIES or spent + AGAIN_DELAY >= WAKE_SECONDS)):
        stuck = (f"generation {generation} is unverified after {last} of {WAKE_TRIES} runs that could wake staging, "
                 f"the first {spent // 60} minutes ago; the gate wakes it no more. See the Release check jobs of "
                 "those runs. A visit or a deploy that wakes staging still lets the gate check it")
        if gave_up(wakes, run):
            print(f"::warning::release_gate: {stuck}")
        else:
            outputs({"gave_up": stuck})
        return 0
    if not asleep and not wakes and now - first >= AGAIN_SECONDS:
        print(f"release_gate: generation {generation} first seen {now - first} s ago; the schedule looks again")
        return 0
    time.sleep(AGAIN_DELAY)
    result = run(["gh", "workflow", "run", WORKFLOW_FILE, "--ref", "main",
                  "-f", f"generation={generation}", "-f", f"since={first}",
                  *(["-f", f"wake={last + 1}"] if asleep else [])], capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(f"release_gate: dispatching the next gate run failed (exit {result.returncode})")
    print(f"release_gate: generation {generation} unverified for {now - first} s; started the next gate run"
          + (f", which may wake staging (wake {last + 1} of {WAKE_TRIES})" if asleep else ""))
    return 0


def ipv6_viewer_started(run):
    """Whether this run's IPv6 viewer has started its smoke, or ended without one. A look that fails
    has not seen it start."""
    try:
        jobs = gh_json(run, "view", os.environ["GITHUB_RUN_ID"], "--json", "jobs")["jobs"]
    except HistoryUnread:
        return False
    return any(job["name"].endswith(IPV6_VIEWER)
               and (job["status"] == "completed"
                    or any(step["name"] == IPV6_SMOKE_STEP and step["status"] in ("in_progress", "completed")
                           for step in job.get("steps") or []))
               for job in jobs)


def says_asleep(output):
    """Whether a smoke with --unless-asleep printed that it left a sleeping fleet asleep."""
    for line in output.splitlines():
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict) and value.get("asleep") is True:
            return True
    return False


def keep_awake(run=subprocess.run):
    """Keep the fleet from falling asleep between the placement read and the IPv6 viewer. It fails
    nothing: a fleet that slept all the same costs the check its verdict (decide)."""
    begun = time.time()
    # A join wakes a sleeping fleet, so each one looks first and leaves it asleep (--unless-asleep).
    # The fleet was up at the placement read; `seen` is when it last surely had a viewer after that.
    join_at, seen, joins = begun, begun, 0
    while time.time() - begun < KEEP_AWAKE_SECONDS:
        if ipv6_viewer_started(run):
            print(f"release_gate: the IPv6 viewer runs; joined staging {joins} times while it waited")
            return 0
        now = time.time()
        left = seen + FLEET_IDLE - now
        if left <= 0:
            print(f"::warning::release_gate: no join of staging succeeded for {FLEET_IDLE // 60} minutes; it may be "
                  "asleep, and this job does not wake it")
            return 0
        if now >= join_at:
            # The reader of the registered agents joins as a viewer, which restarts the fleet's idle time.
            try:
                done = run([sys.executable, "-B", SMOKE, "--agents", "--unless-asleep"], capture_output=True, text=True,
                           timeout=left)
                joined, asleep = done.returncode == 0, says_asleep(done.stdout)
            except subprocess.TimeoutExpired:
                joined = asleep = False
            if joined and asleep:
                print("::warning::release_gate: staging fell asleep; this job does not wake it")
                return 0
            if joined:
                join_at, seen, joins = time.time() + KEEP_AWAKE_JOIN, now, joins + 1
            else:
                print("release_gate: joining staging failed; trying again", flush=True)
        time.sleep(KEEP_AWAKE_LOOK)
    print(f"::warning::release_gate: the IPv6 viewer had not started its smoke after {KEEP_AWAKE_SECONDS // 60} "
          "minutes; staging is no longer kept awake for it")
    return 0


def main(argv=None, run=subprocess.run):
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    s = sub.add_parser("status")
    s.add_argument("--settle-seconds", type=int, default=0)
    s.add_argument("--spaced", action="store_true")
    s.add_argument("--wake", default="")
    s.add_argument("--for-generation", default="")
    summary = sub.add_parser("summary")
    summary.add_argument("smoke")
    d = sub.add_parser("decide")
    d.add_argument("--before", required=True)
    d.add_argument("--v4", default="")
    d.add_argument("--v6", default="")
    d.add_argument("--agents", default="")
    a = sub.add_parser("again")
    a.add_argument("--generation", default="")
    a.add_argument("--since", default="")
    a.add_argument("--asleep", default="")
    sub.add_parser("keep-awake")
    args = parser.parse_args(argv)
    if args.command == "keep-awake":
        return keep_awake(run)
    if args.command == "again":
        return again(args.generation, args.since, run, args.asleep == "true")
    if args.command == "status":
        until = time.monotonic() + args.settle_seconds
        while True:
            status = redact(invoke({"action": "status"}, run))
            problem = placement_problem(status)
            unverified = status.get("verified") is False and receipt(status) is not None
            ready = unverified and problem is None
            # Not ready only because the release is still reaching or settling on its placement.
            waiting = unverified and problem in (NOT_CURRENT, NOT_SETTLED)
            if not waiting or time.monotonic() >= until:
                break
            time.sleep(SETTLE_POLL)
        print(json.dumps(status))
        live = str(receipt(status)["generation"]) if unverified else ""
        asleep = unverified and problem == NO_HOST
        if ready and args.spaced:
            try:
                held = gave_up(history(live, run)[1], run) and checked_lately(int(time.time()), run)
            except HistoryUnread as unread:
                # A staging that is up gets its check, as if no wake were recorded.
                print(f"::warning::{unread}; checking all the same")
                held = False
            if held:
                print(f"release_gate: no check now: the gate gave up waking staging for generation {live}, and a check "
                      f"ended less than {QUIET_SECONDS // 60} minutes ago")
                ready = False
        refused = may_wake(live, args.for_generation, args.wake, run) if asleep and not args.spaced else None
        if refused:
            print(f"release_gate: staging is asleep and this check does not wake it: {refused}")
        outputs({"ready": "true" if ready else "false", "status": json.dumps(status, separators=(",", ":")),
                 "generation": live,
                 "unverified": "true" if unverified else "false", "waiting": "true" if waiting else "false",
                 "asleep": "true" if asleep else "false", "smoke": "false" if waiting or refused else "true"})
        return 0
    if args.command == "summary":
        last = ""
        try:
            with open(args.smoke) as handle:
                for line in handle:
                    try:
                        value = json.loads(line)
                    except ValueError:
                        continue
                    if isinstance(value, dict) and "probes" in value and "family" in value:
                        last = json.dumps(value, separators=(",", ":"))
        except OSError:
            last = ""
        outputs({"summary": last})
        return 0
    try:
        before = json.loads(args.before)
    except ValueError:
        before = None
    payload, why = decide(before, args.v4, args.v6, run, args.agents)
    if payload is None:
        print(f"release_gate: {why}; a later run smokes the release again")
        outputs({"verdict": "none"})
        return 0
    answer = verdict_call(payload, run)
    print(json.dumps(answer))
    if answer.get("status") in ("verified", "rolled_back"):
        outputs({"verdict": answer["status"]})
    if answer.get("status") == "verified":
        print(f"release_gate: verified generation {payload['receipt']['generation']} ({payload['receipt']['build_id']})")
        return 0
    if answer.get("status") == "rolled_back":
        # Moving the release pointer back is one thing; hosts already running the withdrawn image
        # are another, recovered by the fleet as they are replaced.
        print(f"release_gate: release pointer: rolled back to {json.dumps(answer.get('pointer', 'not reported'))}")
        print(f"release_gate: running hosts: {json.dumps(answer.get('hosts', 'not reported'))}")
        return 0
    raise SystemExit(f"release_gate: the gate refused {payload['action']} of generation "
                     f"{payload['receipt']['generation']}: {answer.get('reason', answer)}")


if __name__ == "__main__":
    sys.exit(main())
