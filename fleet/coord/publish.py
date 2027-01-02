#!/usr/bin/env python3
"""Publish an immutable coordinator image and invoke a stack's image-only releaser.

    publish.py                                  staging: push GITHUB_SHA's image, release it (with
                                                FLEET_LAMBDA_LANE=on, and the lane build paired with
                                                this commit)
    publish.py --stack prod --commit C --digest D [--force]
                                                prod: release an image staging already published
                                                (exit 3: held for viewers, nothing changed)
    publish.py ... --await-handover             then wait until the stack's coordinator is the released commit

The prod releaser (ejc3/aws fcvm-fleet-prod-ci.tf) goes ahead only while the prod fleet has had no
active viewer for 5 minutes; `--force` skips that, for a rollback to an image prod ran before.
"""
import argparse
import functools
import importlib.util
import json
import os
import re
import subprocess
import tempfile
import time
from pathlib import Path

TOKEN = re.compile(r"[A-Za-z0-9.:_-]{1,64}")
FUNCTIONS = {"stage": "fcvm-coordinator-release", "prod": "fcvm-coordinator-release-prod"}
HELD = 3
# How long --await-handover waits for the released coordinator to answer, and how often it asks.
HANDOVER_SECONDS, HANDOVER_POLL_SECONDS = 180, 2


# The AWS CLI's "An error occurred (<code>) when calling ...": the code is a fixed token AWS defines;
# the rest of the line can name resources and is never repeated.
AWS_ERROR = re.compile(r"An error occurred \(([A-Za-z0-9]{1,64})\)")


class CommandFailed(RuntimeError):
    def __init__(self, name, returncode, code=None):
        super().__init__("command failed: " + name)
        self.returncode = returncode
        # The AWS error code the CLI reported, when it reported one.
        self.code = code


class Failure(RuntimeError):
    """A failure of this script itself: its message is fixed text and a commit or status token, so the failure line
    repeats it. Other exceptions print their type only (their messages can carry subprocess output)."""


class Held(RuntimeError):
    """The prod releaser held the release: viewers, or no viewer data. Nothing changed."""


def command(args, *, body=None, env=None, allow_missing=False):
    result = subprocess.run(args, input=body, capture_output=True, text=True, env=env)
    if result.returncode:
        if allow_missing and "ImageNotFoundException" in result.stderr:
            return None
        found = AWS_ERROR.search(result.stderr or "")
        raise CommandFailed(args[0], result.returncode, found.group(1) if found else None)
    return result.stdout


def attribution(result):
    """The release function's failed step and AWS error code: the only fields of its result repeated here."""
    return {k: result[k] for k in ("step", "code") if isinstance(result.get(k), str) and TOKEN.fullmatch(result[k])}


def invoke(function, payload, *, attempts=11):
    """Invoke a release function and return its result. A call that ends without a result is
    retried: the function is serialized and idempotent, so a later invocation reports busy, then
    the finished release."""
    with tempfile.TemporaryDirectory(prefix="coordinator-release-") as tmp:
        output = Path(tmp) / "result.json"  # Only status, task ARN and image digest; no credentials.
        for attempt in range(attempts):
            try:
                meta = json.loads(command(["aws", "lambda", "invoke", "--region", "us-west-1",
                    "--function-name", function, "--cli-binary-format", "raw-in-base64-out",
                    "--payload", "file:///dev/stdin", "--cli-read-timeout", "910", str(output)],
                    body=json.dumps(payload)))
            except CommandFailed as error:
                # The call can end while the function keeps running (its connection was dropped, then the
                # CLI's own retries were throttled by the function's single reserved slot).
                # 252 (command syntax) and 253 (configuration): the CLI refused the call before
                # invoking anything, and the same call is refused again.
                if attempt == attempts - 1 or error.returncode in (252, 253):
                    raise
                code = f", {error.code}" if error.code else ""
                print(f"The release invocation ended without a result (aws exit {error.returncode}{code}); "
                      "retrying in 60 seconds", flush=True)
                time.sleep(60)
                continue
            if meta.get("FunctionError"):
                # The payload is the function's own error: only its type, when it is a plain token.
                try:
                    kind = json.loads(output.read_text()).get("errorType")
                except (OSError, ValueError, AttributeError):
                    kind = None
                raise Failure("release function failed" + (f": {kind}" if isinstance(kind, str) and TOKEN.fullmatch(kind) else ""))
            return json.loads(output.read_text())
    raise Failure("release function gave no result")


@functools.cache
def lane_release():
    """fleet/lambda/release.py, which moves the lane image's protected tags (loaded once)."""
    spec = importlib.util.spec_from_file_location("lane_release", Path(__file__).resolve().parent.parent / "lambda" / "release.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@functools.cache
def smoke():
    """stage-smoke.py, which owns how the stack's coordinator is reached and asked for its commit (loaded once)."""
    spec = importlib.util.spec_from_file_location("stage_smoke", Path(__file__).resolve().parent / "stage-smoke.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def coordinator_answer(stack, commit):
    """How to ask the stack's coordinator which commit it is: a function that returns the commit GET /version
    names now, or None when the request fails or names none. The URL and Access settings are the stack's
    smoke's; they are read here, so a missing one fails before any release."""
    (api, _), _, headers = smoke().live_target(stack)
    return lambda: smoke().commit_attribution(api, headers, commit)["tested_commit"]


def await_handover(commit, answer, *, seconds=HANDOVER_SECONDS, clock=time.monotonic, sleep=time.sleep):
    """Wait until the coordinator answers with `commit`. The release function returns once ECS is steady, and
    with a standby coordinator that is before the new one takes the lease: until then the old one answers,
    and a smoke would test it."""
    deadline, answered = clock() + seconds, None
    while True:
        now = answer()
        if now == commit:
            print(json.dumps({"handover": "done", "commit": commit}), flush=True)
            return
        answered = now or answered
        if clock() >= deadline:
            raise Failure(f"the coordinator did not hand over to {commit} in {seconds} seconds: "
                          f"/version answers {answered or 'no commit'}")
        sleep(HANDOVER_POLL_SECONDS)


def lane_setting(name="FLEET_LAMBDA_LANE"):
    """FLEET_LAMBDA_LANE (staging's release) or FLEET_LAMBDA_LANE_PROD (prod's promotion decision): "on" carries
    the stack's lane image; unset, empty or "off" releases exactly as without a lane."""
    value = os.environ.get(name, "")
    if value not in ("", "off", "on"):
        raise ValueError(f"{name} is on, off or unset")
    return value == "on"


def lane_repository(stack):
    """The stack's own lane repository (ejc3/aws fcvm-fleet-lambda.tf: one per stack), from LAMBDA_TILE_REPO, which each
    stack's GitHub environment sets to its own repository. Refused when unset or naming another repository, so a
    staging run never touches prod's repository and a prod release never names staging's."""
    lane = lane_release()
    url = os.environ.get("LAMBDA_TILE_REPO", "")
    if not lane.REPOSITORY_URLS[stack].fullmatch(url):
        raise ValueError(f"LAMBDA_TILE_REPO is not the {stack} lane repository")
    return lane, lane.Ecr(lane.REPOSITORIES[stack], registry=url.split(".", 1)[0])


def staging_lane():
    """Prod's read of staging's lane repository (the same account as prod's), on prod CI's credentials, which may
    only read there: decide checks staging's selection, and the promotion copies the tested digest from it."""
    lane, own = lane_repository("prod")
    return lane, lane.Ecr(lane.REPOSITORIES["stage"], registry=own.registry)


def pair_lane(commit):
    """The lane build that pairs with `commit` (fleet/lambda/release.py paired_build: built from it, or from a
    commit on its line with the same lane inputs; it waits, bounded, for this commit's lane build). Asked once, by
    the order step, whose answer the release step uses: keep-built moving on afterwards changes neither."""
    lane, ecr = lane_repository("stage")
    return lane.paired_build(ecr, commit)


def select_lane(stack, running, new):
    """Select `new`, the lane build the order step paired with this release, for the stack, keeping `running`,
    the digest its coordinator runs, as the rollback target. Returns the selected digest and the stack's tags
    before the selection, which restore_lane puts back if the release fails."""
    lane, ecr = lane_repository("stage")
    before = lane.snapshot(ecr, stack)
    lane.select(ecr, stack, new, running)
    return new, before


def select_prod_lane(running, digest):
    """Select `digest` for prod (the lane image of the set prod takes, or of the set it returns to), keeping
    `running` as prod's previous. Returns it and prod's tags before the selection. Prod's repository only: a
    promotion copied the digest there first (fleet/lambda/release.py copy), and a rollback returns to an image
    prod's repository already holds, or is refused."""
    lane, ecr = lane_repository("prod")
    before = lane.snapshot(ecr, "prod")
    lane.select(ecr, "prod", digest, running)
    return digest, before


def restore_lane(stack, before):
    lane, ecr = lane_repository(stack)
    lane.reset(ecr, stack, before)


def lane_state(function):
    """What the stack's coordinator runs, from the release function's read-only `lane` action: the lane image
    digest (None before its first lane release) and the commit tags of its coordinator image."""
    result = invoke(function, {"action": "lane"})
    running, commits = result.get("lambda_digest", ""), result.get("commits")
    if (result.get("status") != "ok"
            or not (running is None or isinstance(running, str) and re.fullmatch(r"sha256:[0-9a-f]{64}", running))
            or not isinstance(commits, list) or not commits
            or not all(isinstance(c, str) and re.fullmatch(r"[0-9a-f]{40}", c) for c in commits)):
        # No commit for the running image (it carries no commit tag): the release cannot be ordered.
        if attribution(result):
            print(json.dumps({"lane": attribution(result)}), flush=True)
        raise Failure("the release function did not report what the coordinator runs")
    return running, commits


def lane_running(function):
    return lane_state(function)[0]


def commit_is_ancestor(older, newer):
    """Whether `older` is an ancestor of `newer`, a commit staging runs. `newer` must be on main: one this
    checkout's main lacks (a main commit pushed after the checkout) is fetched first, and one main does not
    contain after that (another branch's, which a full-history checkout can hold) stops the release."""
    def on_main(commit):
        return subprocess.run(["git", "merge-base", "--is-ancestor", commit, "origin/main"],
                              capture_output=True).returncode == 0
    if not on_main(newer):
        if subprocess.run(["git", "fetch", "--quiet", "origin", "main"], capture_output=True).returncode:
            raise Failure(f"could not fetch main to order this release after {newer}, which staging runs")
        if not on_main(newer):
            raise Failure(f"staging runs {newer}, which main does not contain: the release cannot be ordered")
    result = subprocess.run(["git", "merge-base", "--is-ancestor", older, newer], capture_output=True, text=True)
    if result.returncode not in (0, 1):
        raise Failure(f"git merge-base failed ({result.returncode})")
    return result.returncode == 0


def lane_run_will_release(commit):
    """Whether the lane workflow run that built `commit` has succeeded (a run still going can fail after recording): only then does its completion start
    the staging release at main's head that replaces a skipped one. A run that failed after recording (the record's
    read-back can) starts none. Any answer this cannot read is no: the release step then refuses, and the run stays red."""
    import urllib.request
    url = (f"https://api.github.com/repos/{os.environ['GITHUB_REPOSITORY']}/actions/workflows/"
           f"fleet-lambda-image.yml/runs?head_sha={commit}&per_page=20")
    try:
        request = urllib.request.Request(url, headers={"Authorization": "Bearer " + os.environ["GITHUB_TOKEN"],
                                                       "Accept": "application/vnd.github+json"})
        with urllib.request.urlopen(request, timeout=30) as response:
            runs = json.load(response)["workflow_runs"]
        # The deploy workflow's own workflow_run predicates (fleet-coordinator-deploy.yml): a run on another
        # branch or from a fork starts no deploy.
        return any(r["status"] == "completed" and r["conclusion"] == "success"
                   and r["head_branch"] == "main" and r["event"] in ("push", "workflow_dispatch")
                   and r["head_repository"]["full_name"] == os.environ["GITHUB_REPOSITORY"] for r in runs)
    except Exception:
        return False


def stranded_behind(commit):
    """The commit of a lane build keep-built holds that is a strict descendant of `commit` with other lane inputs
    (fleet/lambda/release.py newer_lane_build) and whose lane run will start a release, or None. Such a commit can
    never pair with a lane build, and the descendant's release takes staging past it."""
    lane, ecr = lane_repository("stage")
    newer = lane.newer_lane_build(ecr, commit)
    return newer if newer is not None and lane_run_will_release(newer) else None


def release_with_lane(function, payload, digest, name, stack, selected, before):
    """Release with payload["lambda_digest"] = `selected`, the stack's tags having been moved from `before`. A
    release that fails leaves the coordinator on its old lane image, and the selection must say so (a promotion
    takes staging's selection; a rollback, prod's record). A call that ended without a result may still have
    released, so ask what runs; when nothing answers, leave the tags and raise the release's own error."""
    payload["lambda_digest"] = selected
    try:
        return release(function, payload, digest, name)
    except Exception as failure:
        try:
            now = lane_running(function)
        except Exception:
            print(json.dumps({"lane": "selection left: the running lane image is unknown"}), flush=True)
            raise failure from None
        if now != selected:
            restore_lane(stack, before)
        raise


def release(function, payload, digest, name):
    """Run one release to completion: busy (Terraform holds the lock) waits a minute and asks again."""
    for attempt in range(11):
        result = invoke(function, payload)
        status = result.get("status")
        if status == "busy" and attempt < 10:
            print(f"Terraform is running; retrying the {name} release in 60 seconds", flush=True)
            time.sleep(60)
            continue
        if status == "held":
            reason = result.get("reason") if isinstance(result.get("reason"), str) and TOKEN.fullmatch(result["reason"]) else None
            print(json.dumps({"status": "held", "reason": reason}), flush=True)
            raise Held("the release was held")
        if status not in ("deployed", "unchanged") or result.get("digest") != digest \
                or "lambda_digest" in payload and ("lambda_digest" not in result
                                                   or result["lambda_digest"] != payload["lambda_digest"]):
            if attribution(result):
                print(json.dumps({"release": attribution(result)}), flush=True)
            seen = f" (status {status})" if isinstance(status, str) and TOKEN.fullmatch(status) else ""
            raise Failure(f"{name} release did not complete{seen}")
        return status
    raise Failure(f"{name} release did not complete")


def main():
    lane = lane_setting()
    commit, repo = os.environ["GITHUB_SHA"], os.environ["COORDINATOR_REPO"]
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("a full commit is required")
    if not re.fullmatch(r"[0-9]{12}\.dkr\.ecr\.us-east-2\.amazonaws\.com/fcvm-fleet/coordinator", repo):
        raise ValueError("unexpected coordinator repository")
    if os.environ["COORDINATOR_RELEASE"] != FUNCTIONS["stage"]:
        raise ValueError("unexpected release function")
    describe = ["aws", "ecr", "describe-images", "--region", "us-east-2", "--registry-id", repo.split(".")[0],
                "--repository-name", "fcvm-fleet/coordinator", "--image-ids", "imageTag=" + commit, "--output", "json"]
    existing = command(describe, allow_missing=True)
    if existing is None:
        with tempfile.TemporaryDirectory(prefix="coordinator-docker-") as config:
            env = dict(os.environ, DOCKER_CONFIG=config)
            password = command(["aws", "ecr", "get-login-password", "--region", "us-east-2"])
            registry = repo.split("/")[0]
            try:
                command(["docker", "login", "--username", "AWS", "--password-stdin", registry], body=password, env=env)
                password = None
                command(["docker", "tag", "fcvm-fleet-coordinator:" + commit, repo + ":" + commit], env=env)
                command(["docker", "push", repo + ":" + commit], env=env)
            finally:
                command(["docker", "logout", registry], env=env)
        existing = command(describe)
    images = json.loads(existing)["imageDetails"]
    if len(images) != 1 or not re.fullmatch(r"sha256:[0-9a-f]{64}", images[0]["imageDigest"]):
        raise ValueError("unexpected published digest")
    digest = images[0]["imageDigest"]
    payload = {"commit": commit, "digest": digest}
    function = os.environ["COORDINATOR_RELEASE"]
    if not lane:
        status = release(function, payload, digest, "staging")
    else:
        # Releases are ordered here, under the deploy job's fleet-viewer-smoke group (one release at a time):
        # a commit that is a strict ancestor of one staging runs is not released over it.
        running, commits = lane_state(function)
        if any(c != commit and commit_is_ancestor(commit, c) for c in commits):
            # The order step skips such a release before this step runs; finding it here means staging moved
            # in between. Fail rather than conclude success for a release this run did not make.
            raise Failure(f"staging runs a descendant of {commit}: this release was not made")
        # The function refuses a lane digest that keep-stage-current does not hold, so the selection
        # comes first; the running digest stays protected as keep-stage-previous.
        paired = os.environ.get("PAIRED_LANE_DIGEST", "")
        if not re.fullmatch(r"sha256:[0-9a-f]{64}", paired):
            raise Failure("the order step did not pair a lane build with this release")
        selected, before = select_lane("stage", running, paired)
        status = release_with_lane(function, payload, digest, "staging", "stage", selected, before)
    print(json.dumps({"status": status, "commit": commit, "digest": digest,
                      **({"lambda_digest": payload["lambda_digest"]} if lane else {})}))


def order():
    """The deploy workflow's order step, before any release call: whether this run's release is skipped
    because staging runs a descendant of its commit (invariant 1), or no lane build can pair with it because a
    descendant's is recorded. Writes skip=true|false, and with the lane on the paired lane_digest, to $GITHUB_OUTPUT;
    the release step runs only on skip=false, so a skipped run's release step concludes "skipped", which
    prod's release discovery (prod_release.released) ignores. Lane off: skip=false, nothing asked."""
    commit = os.environ["GITHUB_SHA"]
    if not re.fullmatch(r"[0-9a-f]{40}", commit):
        raise ValueError("a full commit is required")
    skip, detail, paired = False, {}, None
    if lane_setting():
        if os.environ["COORDINATOR_RELEASE"] != FUNCTIONS["stage"]:
            raise ValueError("unexpected release function")
        _, commits = lane_state(os.environ["COORDINATOR_RELEASE"])
        skip = any(c != commit and commit_is_ancestor(commit, c) for c in commits)
        if skip:
            detail = {"reason": "staging-runs-a-descendant"}
        else:
            # The lane build is paired here, before the release step, which uses this digest and pairs nothing:
            # keep-built moving to a descendant's build after this point cannot fail the release. When no build
            # can pair because keep-built holds a descendant's whose lane run will release, this release is skipped
            # here, not by a release step that exits 0, which prod's release discovery would take for a release.
            # Any other refusal fails the step, as before.
            try:
                paired = pair_lane(commit)
            except lane_release().Refusal:
                newer = stranded_behind(commit)
                if newer is None:
                    raise
                skip, detail = True, {"reason": "behind-a-newer-lane-build", "newer_lane_build": newer}
    print(json.dumps({"order": "skip" if skip else "release", "commit": commit, **(detail if skip else {})}))
    with open(os.environ["GITHUB_OUTPUT"], "a") as out:
        out.write(f"skip={'true' if skip else 'false'}\n")
        if paired:
            out.write(f"lane_digest={paired}\n")


def main_prod(commit, digest, force, lambda_digest=None):
    """Release an image staging already published to prod; nothing is pushed (the prod role cannot). With
    `lambda_digest` (the workflows pass it when the prod set carries one: prod_release.py decide, with
    FLEET_LAMBDA_LANE_PROD on), also select that lane image for prod and release it with the coordinator."""
    if not re.fullmatch(r"[0-9a-f]{40}", commit) or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise ValueError("a full commit and image digest are required")
    if lambda_digest is not None and lambda_digest != "none" and not re.fullmatch(r"sha256:[0-9a-f]{64}", lambda_digest):
        raise ValueError("--lambda-digest is an image digest, or none")
    if os.environ["COORDINATOR_RELEASE"] != FUNCTIONS["prod"]:
        raise ValueError("unexpected release function")
    if lambda_digest is not None:
        # Refused before any call when LAMBDA_TILE_REPO is unset or names staging's repository.
        lane_repository("prod")
    payload = {"commit": commit, "digest": digest, **({"force": True} if force else {})}
    if lambda_digest is None:
        status = release(FUNCTIONS["prod"], payload, digest, "prod")
    elif lambda_digest == "none":
        # A rollback to a set that ran no lane image: the function removes FLEET_LAMBDA_IMAGE. No tag moves (tags
        # only protect images; nothing runs one now).
        payload["lambda_digest"] = None
        status = release(FUNCTIONS["prod"], payload, digest, "prod")
    else:
        selected, before = select_prod_lane(lane_running(FUNCTIONS["prod"]), lambda_digest)
        status = release_with_lane(FUNCTIONS["prod"], payload, digest, "prod", "prod", selected, before)
    print(json.dumps({"status": status, "commit": commit, "digest": digest, "force": force,
                      **({"lambda_digest": payload.get("lambda_digest")} if lambda_digest else {})}))


def arguments(argv=None):
    parser = argparse.ArgumentParser(description="Publish and release a coordinator image (module docstring).")
    parser.add_argument("--stack", choices=sorted(FUNCTIONS), default="stage")
    parser.add_argument("--order", action="store_true", help="staging: only decide whether to skip the release")
    parser.add_argument("--commit")
    parser.add_argument("--digest")
    parser.add_argument("--force", action="store_true", help="prod rollback: skip the viewer hold")
    parser.add_argument("--lambda-digest", help="prod: the lane image of the set prod takes or returns to, or none "
                        "to return to running no lane image")
    parser.add_argument("--await-handover", action="store_true", help="after the release, wait until the "
                        "coordinator's /version names the released commit")
    args = parser.parse_args(argv)
    if args.stack == "stage" and (args.commit or args.digest or args.force or args.lambda_digest):
        parser.error("staging publishes GITHUB_SHA's image; --commit, --digest, --force and --lambda-digest are for prod")
    if args.stack == "prod" and not (args.commit and args.digest):
        parser.error("prod releases an image staging published: give --commit and --digest")
    return args


def run(argv=None):
    args = arguments(argv)
    try:
        answer = None
        if args.await_handover and not args.order:
            commit = args.commit if args.stack == "prod" else os.environ["GITHUB_SHA"]
            answer = coordinator_answer(args.stack, commit)
        if args.order:
            if args.stack != "stage":
                raise ValueError("--order is for the staging release")
            order()
        elif args.stack == "prod":
            main_prod(args.commit, args.digest, args.force, args.lambda_digest)
        else:
            main()
        if answer:
            await_handover(commit, answer)
    except Held:
        raise SystemExit(HELD)
    except Exception as error:
        # Never repeat subprocess output, request headers or a credential-bearing environment.
        # The lane repository's commands (fleet/lambda/release.py) raise their own CommandFailed, with the same code.
        failed = isinstance(error, (CommandFailed, lane_release().CommandFailed))
        own = isinstance(error, (Failure, lane_release().Refusal))
        print(json.dumps({"status": "failed", "errorType": type(error).__name__,
                          **({"code": error.code} if failed and error.code else {}),
                          **({"error": str(error)} if own else {})}))
        raise SystemExit(1)


if __name__ == "__main__":
    run()
