#!/usr/bin/env python3
"""Request an immutable main build. AWS owns batching, deadlines and promotion.

    request.py --sha SHA --priority PRIORITY   (fleet-ami-pipeline.yml)
    request.py --state                         (fleet-release-gate.yml: what became of the newest requests)
"""
import argparse
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time
import urllib.request

from lambda_call import WAITS, lambda_call

CRITICAL_LABELS = {"critical", "security:critical", "priority:critical", "priority:p0", "p0"}
STATUSES = {"queued", "building", "preempting", "awaiting-publish", "promoted",
            "failed", "superseded", "disabled"}


def need(condition, message):
    if not condition:
        raise ValueError(message)


class Refused(ValueError):
    """The factory refused the request and said why (its message is a fixed string)."""


def tree_digest(sha, run=subprocess.check_output):
    need(re.fullmatch(r"[0-9a-f]{40}", sha), "Expected an immutable source commit")
    records = run(["git", "ls-tree", "-rz", sha, "--"], timeout=30)
    need(records, "Source tree has no image inputs")
    return hashlib.sha256(b"fcvm-fleet-ami-source-v1\0" + records).hexdigest()


def priority_for_prs(prs):
    need(isinstance(prs, list) and len(prs) <= 100, "Invalid associated pull requests")
    for pr in prs:
        need(isinstance(pr, dict) and isinstance(pr.get("labels", []), list), "Invalid pull request labels")
        if any(isinstance(label, dict) and str(label.get("name", "")).lower() in CRITICAL_LABELS
               for label in pr.get("labels", [])):
            return "critical"
    return "normal"


def github_json(path, token):
    request = urllib.request.Request(
        "https://api.github.com/repos/ejc3/fcvm/" + path,
        headers={"Authorization": "Bearer " + token, "Accept": "application/vnd.github+json",
                 "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "fcvm-image-request"})
    with urllib.request.urlopen(request, timeout=20) as response:
        body = response.read(1024 * 1024 + 1)
        need(len(body) <= 1024 * 1024, "GitHub response is too large")
    return json.loads(body)


def associated_priority(sha, token, fetch=github_json):
    # A failed label lookup must not silently delay a critical security fix.
    return priority_for_prs(fetch("commits/" + sha + "/pulls?per_page=100", token))


def is_ancestor(sha, head="HEAD"):
    """Whether sha is head or an ancestor of it, in this full-history checkout of main."""
    result = subprocess.run(["git", "merge-base", "--is-ancestor", sha, head], capture_output=True, text=True)
    need(result.returncode in (0, 1), "git merge-base failed: " + result.stderr.strip()[:200])
    return result.returncode == 0


def not_requestable(sha, token, fetch=github_json, named=False, ancestor=is_ancestor):
    """Why this revision should not be requested now, or None.

    A revision the dispatcher named (workflow_dispatch's source_sha): requested when it is on main
    and its own CI passed, whatever main has done since. A critical request otherwise names main's
    head, whose CI a busy main cancels with every merge, so it could not go in at all
    (2026-12-19: one waited three hours while two earlier revisions passed CI).

    The head of main: skipped while its own CI still runs (the weekly schedule can fire then),
    since that CI's completion requests it. A revision main has moved past: requested, because
    the factory admits a recent ancestor of main with its own successful CI. Skipping it waited
    for the newer revision's CI to complete, and on a busy main every merge cancels the CI run
    before it (ci.yml's concurrency), so from 2026-11-12 21:16 no request was sent for a day
    while two revisions passed CI (ejc3/aws#823). It is skipped only when a newer revision of
    main has passed CI too, whose completion requested its own image."""
    if named:
        # The dispatch checks out main (full history) and runs main's request.py, so main's
        # history answers locally; the compare API's body (patches) outgrows github_json's cap.
        if not ancestor(sha):
            return "the named revision " + sha + " is not on main"
        runs = fetch("actions/workflows/ci.yml/runs?branch=main&head_sha=" + sha + "&status=success&per_page=1", token)
        runs = runs.get("workflow_runs")
        need(isinstance(runs, list), "Invalid CI runs")
        if not any(r.get("conclusion") == "success" for r in runs):
            return "the named revision " + sha + " has no successful main CI run"
        return None
    head = fetch("git/ref/heads/main", token).get("object", {}).get("sha")
    need(isinstance(head, str) and re.fullmatch(r"[0-9a-f]{40}", head), "Invalid main revision")
    if head != sha:
        runs = fetch("actions/workflows/ci.yml/runs?branch=main&status=success&per_page=20", token)
        runs = runs.get("workflow_runs")
        need(isinstance(runs, list), "Invalid CI runs")
        for run in runs:
            newer = run.get("head_sha")
            if run.get("conclusion") != "success" or newer == sha or not (
                    isinstance(newer, str) and re.fullmatch(r"[0-9a-f]{40}", newer)):
                continue
            comparison = fetch("compare/" + sha + "..." + newer, token)
            if comparison.get("status") == "ahead" and comparison.get("behind_by") == 0:
                return "main's newer revision " + newer + " passed CI and requested its own image"
        return None
    runs = fetch("actions/workflows/ci.yml/runs?branch=main&head_sha=" + sha + "&per_page=20", token)
    runs = runs.get("workflow_runs")
    need(isinstance(runs, list), "Invalid CI runs")
    if any(r.get("conclusion") == "success" for r in runs):
        return None
    if any(r.get("status") in ("queued", "in_progress", "waiting", "pending", "requested") for r in runs):
        return "main CI for " + sha + " is still running; its completion requests this image"
    return None


def request_digest(content, priority, run_id, now):
    need(re.fullmatch(r"[0-9a-f]{64}", content), "Invalid source input digest")
    need(priority in ("normal", "critical"), "Invalid image build priority")
    # Routine source-identical builds share a weekly refresh key. A deliberate
    # critical request gets a new key even when only upstream packages changed.
    if priority == "critical":
        need(re.fullmatch(r"[0-9]{1,24}", run_id), "Critical requests require a GitHub run identity")
        refresh = "critical:" + run_id
    else:
        calendar = now.isocalendar()
        refresh = "week:" + str(calendar.year) + ":" + str(calendar.week)
    return hashlib.sha256(("fcvm-fleet-ami-request-v1\0" + content + "\0" + refresh).encode()).hexdigest()


def call(function, payload, run=subprocess.run, waits=None):
    need(re.fullmatch(r"arn:aws:lambda:us-west-1:[0-9]{12}:function:[A-Za-z0-9_-]+:request", function),
         "Expected the fixed request alias")
    environment = {key: value for key, value in os.environ.items() if not key.startswith("AWS_ENDPOINT_URL")}
    # Admission is idempotent by input key and a status only reads, so a repeated call cannot
    # replay an EC2 launch. lambda_call.py's waits outlast the CLI's own three attempts.
    environment.update(AWS_RETRY_MODE="standard", AWS_MAX_ATTEMPTS="3", AWS_PAGER="")
    return lambda_call("image request", "the image factory", function, payload,
                       ("--region", "us-west-1", "--output", "json", "--no-cli-pager"), run, waits, timeout=120, env=environment)


# What the factory answers (ejc3/aws dispatch.py trusted_ci) when GitHub's list of successful CI runs
# does not hold this revision's run. 2026-12-30: a request sent 50 s after main's CI passed was refused
# with the first, and the revision got no image until someone asked again by hand; the run was in the
# list later. So these are asked again: 6 min in all, which with one budget of the CLI's own waits
# (WAITS, under 2 min) for all the calls stays within the job's 10.
CI_NOT_LISTED = {"non-documentation changes require successful CI for this exact revision",
                 "trusted CI comparison is incomplete or outside its bound",
                 "no successful trusted main CI covers these image inputs"}
CI_LIST_WAITS = (60, 120, 180)


def invoke(function, payload, run=subprocess.run, sleep=time.sleep):
    waits, call_waits = list(CI_LIST_WAITS), list(WAITS)
    while True:
        response = call(function, payload, run, call_waits)
        if not (isinstance(response, dict) and response.get("status") == "refused"):
            break
        message = response.get("message")
        need(isinstance(message, str) and len(message) <= 200, "Invalid image request refusal")
        if message not in CI_NOT_LISTED or not waits:
            raise Refused("The image factory refused the request: " + message)
        wait = waits.pop(0)
        print(f"image request: refused ({message}); asking again in {wait} s", file=sys.stderr, flush=True)
        sleep(wait)
    need(isinstance(response, dict) and response.get("status") in STATUSES, "Invalid image request status")
    need(response.get("request_id") == payload["input_sha256"], "Image request identity changed")
    need(response.get("input_sha256") == payload["input_sha256"], "Image inputs changed")
    # A docs-only main revision can share already queued/built immutable inputs.
    # Preserve the actual build commit instead of misreporting it as the caller's.
    need(re.fullmatch(r"[0-9a-f]{40}", response.get("source_sha", "")), "Invalid actual build source")
    need(response.get("status") not in ("failed", "disabled"), "Image pipeline is not accepting builds")
    return response


# A build that failed was silent: generation 36 stayed live while its successors' builds failed, and
# nothing public said so until someone asked how old the image was. --state asks the factory what
# became of the newest requests.
REQUEST_WORKFLOW = "fleet-ami-pipeline.yml"
STATE_RUNS = 15
ISSUE_LABEL = "fleet-image-build"
ISSUE_TITLE = "The fleet image build fails"
WORD = re.compile(r"[a-z][a-z0-9_-]{0,60}")
TRAIL = re.compile(r"[A-Za-z0-9 ():_-]{1,120}")


def requests(runs, log):
    """The requests the newest runs of the request workflow made, newest first: each run's own
    record (main's JSON line), with when the run started and its id. A run that skipped made none."""
    seen = set()
    for run in runs:
        for line in reversed(log(run["id"]).splitlines()):
            at = line.find('{"build_source_sha"')
            if at < 0:
                continue
            record = json.loads(line[at:])
            if record["request_id"] not in seen:
                seen.add(record["request_id"])
                asked = dt.datetime.fromisoformat(run["created_at"])
                yield {"request_id": record["request_id"], "source_sha": record["build_source_sha"],
                       "priority": record["priority"], "asked": asked, "run_id": run["id"]}
            break


def ago(then, now):
    minutes = max(0, int((now - then).total_seconds() // 60))
    return f"{minutes // 60} h {minutes % 60} min ago" if minutes >= 60 else f"{minutes} min ago"


def failure_words(failure):
    """The factory's fixed-word account of a failure (ejc3/aws dispatch.py publish_failure) as list
    items. Anything that has not the form of its words is left out: the issue is public."""
    if not isinstance(failure, dict):
        return []
    out = []
    step, phase, script = failure.get("step"), failure.get("phase"), failure.get("script")
    if isinstance(step, dict) and all(isinstance(step.get(k), str) and WORD.fullmatch(step[k]) for k in ("slot", "step")):
        out.append(f"step: {step['slot']}, {step['step']}")
    if (isinstance(phase, dict) and phase.get("kind") in ("host", "tile", "renders") and isinstance(script, dict)
            and type(script.get("line")) is int and type(script.get("exit")) is int
            and re.fullmatch(r"[0-9a-f]{40}", str(failure.get("source_sha")))):
        path = f"fleet/ami/{phase['kind']}/build.sh"
        out.append(f"script: [{path} line {script['line']}](https://github.com/ejc3/fcvm/blob/{failure['source_sha']}/{path}"
                   f"#L{script['line']}), exit {script['exit']}")
    for key in ("reason", "executor_error"):
        if isinstance(failure.get(key), str) and WORD.fullmatch(failure[key]):
            out.append(f"{key.replace('_', ' ')}: {failure[key]}")
    codes = failure.get("diagnostic_codes")
    if isinstance(codes, list) and codes and all(isinstance(c, str) and WORD.fullmatch(c) for c in codes):
        out.append("found in the log: " + ", ".join(codes))
    trail = failure.get("trail")
    if isinstance(trail, list):
        out += ["log: " + line for line in trail[:20] if isinstance(line, str) and TRAIL.fullmatch(line)]
    return out


def describe(entry, answer, now):
    """One request in a sentence, and whether it needs a person."""
    status = answer.get("status")
    head = (f"{entry['source_sha'][:9]}, requested {ago(entry['asked'], now)} "
            f"({entry['priority']}, run {entry['run_id']}): ")
    if status == "promoted":
        return head + "its image is released", False
    if status == "building":
        end = answer.get("deadline_unix")
        late = type(end) is int and now.timestamp() > end
        until = dt.datetime.fromtimestamp(end, dt.timezone.utc).strftime("%H:%M UTC") if type(end) is int else "an unknown time"
        return head + ("its build is past its deadline of " if late else "being built, until at most ") + until, late
    if status == "failed":
        message = answer.get("message")
        return head + "NO IMAGE, the build failed" + (f" ({message})" if isinstance(message, str) and len(message) <= 200 else ""), True
    words = {"queued": "waiting to be built", "awaiting-publish": "built, being released",
             "superseded": "not built, a newer request replaced it"}
    return head + words.get(status, "the factory gives no state for it"), status not in words


def report_failure(entry, answer, run=subprocess.run):
    """One open issue for the failing build: a comment for each further request that fails."""
    def gh(*arguments):
        return run(["gh", *arguments], check=True, capture_output=True, text=True, timeout=60).stdout
    issues = json.loads(gh("issue", "list", "--label", ISSUE_LABEL, "--state", "all", "--limit", "20",
                           "--json", "number,state,body,comments"))
    if any(entry["request_id"] in text for issue in issues
           for text in (issue["body"], *(comment["body"] for comment in issue["comments"]))):
        return False
    message = answer.get("message")
    lines = [f"The image build of {entry['source_sha']} failed, so the fleet keeps its previous image.", "",
             f"- factory's answer: {message if isinstance(message, str) and len(message) <= 200 else 'no reason given'}",
             *("- " + words for words in failure_words(answer.get("failure"))),
             f"- requested {entry['asked'].strftime('%Y-%m-%d %H:%M UTC')} ({entry['priority']}): "
             f"https://github.com/ejc3/fcvm/actions/runs/{entry['run_id']}",
             f"- request: `{entry['request_id']}`", "",
             "The build's full log stays private. Close this issue when a later request's image is released."]
    body = "\n".join(lines)
    standing = next((issue["number"] for issue in issues if issue["state"] == "OPEN"), None)
    if standing is not None:
        gh("issue", "comment", str(standing), "--body", body)
    else:
        gh("label", "create", ISSUE_LABEL, "--force", "--color", "B60205", "--description", "A fleet image build failed")
        gh("issue", "create", "--title", ISSUE_TITLE, "--label", ISSUE_LABEL, "--body", body)
    return True


def state(function, token, now, fetch=github_json, run=subprocess.run):
    """Print the newest request and the ones before it back to the newest that ended, with an image
    or without: their age and what became of them. A request that a newer one replaced says nothing,
    unless it is the newest. A failed build is a warning on the run and an issue; the run itself
    passes, since the live release is as good as before."""
    runs = fetch("actions/workflows/" + REQUEST_WORKFLOW + "/runs?branch=main&status=success&per_page="
                 + str(STATE_RUNS), token).get("workflow_runs")
    need(isinstance(runs, list), "Invalid request runs")

    def log(run_id):
        need(type(run_id) is int, "Invalid run id")
        return run(["gh", "run", "view", str(run_id), "--log"], check=True, capture_output=True, text=True, timeout=120).stdout

    lines = []
    # One retry budget for every call: the job has 10 minutes, and one that is cancelled gives no reason.
    waits = list(WAITS)
    for entry in requests(runs, log):
        answer = call(function, {"action": "status", "request_id": entry["request_id"]}, run, waits)
        need(isinstance(answer, dict), "Invalid image request status")
        status = answer.get("status")
        if lines and status == "superseded":
            continue
        text, alarm = describe(entry, answer, now)
        lines.append(("Newest image request: " if not lines else "Before it: ") + text)
        print(("::warning title=Fleet image::" if alarm else "") + lines[-1])
        if status == "failed":
            for words in failure_words(answer.get("failure")):
                print("  " + words)
            report_failure(entry, answer, run)
        if status in ("failed", "promoted"):
            break
    if not lines:
        lines.append(f"The newest {STATE_RUNS} runs of the image request workflow requested no image")
        print("::warning title=Fleet image::" + lines[-1])
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as stream:
            stream.write("".join("- " + line + "\n" for line in lines))
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sha")
    parser.add_argument("--named", action="store_true",
                        help="the dispatcher named this revision: on main with its own successful CI")
    parser.add_argument("--priority", choices=("auto", "normal", "critical"))
    parser.add_argument("--state", action="store_true")
    args = parser.parse_args()
    need(os.environ.get("GITHUB_REPOSITORY") == "ejc3/fcvm", "Unexpected repository")
    if args.state:
        state(os.environ["AMI_PIPELINE_DISPATCH"], os.environ["GH_TOKEN"], dt.datetime.now(dt.timezone.utc))
        return
    need(args.sha and args.priority, "A request needs --sha and --priority")
    need(re.fullmatch(r"[0-9a-f]{40}", args.sha), "Invalid source commit")
    skip = not_requestable(args.sha, os.environ["GH_TOKEN"], named=args.named)
    if skip:
        print(json.dumps({"requested_source_sha": args.sha, "skipped": skip}, sort_keys=True))
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary:
            with open(summary, "a") as stream:
                stream.write("Fleet image request skipped: " + skip + ".\n")
        return
    priority = associated_priority(args.sha, os.environ["GH_TOKEN"]) if args.priority == "auto" else args.priority
    source = tree_digest(args.sha)
    key = request_digest(source, priority, os.environ["GITHUB_RUN_ID"], dt.datetime.now(dt.timezone.utc))
    payload = {"action": "request", "source_sha": args.sha, "input_sha256": key, "priority": priority}
    result = invoke(os.environ["AMI_PIPELINE_DISPATCH"], payload)
    # A queued request is not a published image. The fixed AWS executor reports
    # final validation/promotion independently and retains the previous pair on failure.
    print(json.dumps({"request_id": key, "status": result["status"], "requested_source_sha": args.sha,
                      "build_source_sha": result["source_sha"],
                      "source_tree_sha256": source, "priority": priority}, sort_keys=True))
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as stream:
            stream.write("Fleet image request `" + key + "`: **" + result["status"] + "** (" + priority + ").\n\n")
            stream.write("Publication follows the AWS build and boot-validation checks; this request alone does not publish an image.\n")


if __name__ == "__main__":
    main()
