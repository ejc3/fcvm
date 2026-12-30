#!/usr/bin/env python3
"""Offline tests for priority, immutable inputs and the restricted request boundary."""
import contextlib
import datetime as dt
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location("image_request", Path(__file__).with_name("request.py"))
request = importlib.util.module_from_spec(spec)
spec.loader.exec_module(request)
pipeline_spec = importlib.util.spec_from_file_location("image_pipeline", Path(__file__).with_name("pipeline.py"))
pipeline = importlib.util.module_from_spec(pipeline_spec)
pipeline_spec.loader.exec_module(pipeline)


class RequestTests(unittest.TestCase):
    def test_critical_labels_bypass_routine_batching(self):
        for name in request.CRITICAL_LABELS:
            self.assertEqual(request.priority_for_prs([{"labels": [{"name": name.upper()}]}]), "critical")
        self.assertEqual(request.priority_for_prs([{"labels": [{"name": "documentation"}]}]), "normal")

    def test_invalid_label_response_fails_instead_of_delaying_security_work(self):
        for value in (None, {}, [{"labels": "critical"}]):
            with self.subTest(value=value), self.assertRaises(ValueError):
                request.priority_for_prs(value)

    def test_source_identity_uses_git_objects_not_checkout_timestamps(self):
        calls = []
        def git(arguments, **kwargs):
            calls.append(arguments)
            return b"100644 blob " + b"b" * 40 + b"\tCargo.lock\0"
        self.assertEqual(request.tree_digest("a" * 40, git), request.tree_digest("c" * 40, git))
        self.assertEqual(calls[0], ["git", "ls-tree", "-rz", "a" * 40, "--"])

    def test_untrusted_source_cannot_become_a_git_option(self):
        with self.assertRaises(ValueError):
            request.tree_digest("--upload-pack=bad", lambda *a, **k: self.fail("Git must not run"))

    def test_all_tracked_inputs_change_the_real_git_fingerprint_and_executor_agrees(self):
        with tempfile.TemporaryDirectory(prefix="fcvm-image-inputs-") as directory:
            root = Path(directory)

            def git(*arguments):
                return subprocess.check_output(["git", "-C", directory,
                    "-c", "user.name=fixture", "-c", "user.email=fixture",
                    "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *arguments],
                    stderr=subprocess.DEVNULL)

            def snapshot():
                git("add", ".")
                git("commit", "-qm", "fixture")
                sha = git("rev-parse", "HEAD").decode().strip()
                digest = request.tree_digest(sha,
                    lambda command, **kwargs: subprocess.check_output(command, cwd=directory, **kwargs))
                self.assertEqual(pipeline.input_digest(root, sha)[0], digest)
                return digest

            git("init", "-q")
            (root / "Cargo.toml").write_text("[package]\nname='fixture'\nversion='0.1.0'\n")
            inputs = (".cargo/config.toml", "rust-toolchain.toml", "build-wrapper", "README.md",
                      "fuse-pipe/lib.rs", "exec-proto/lib.rs", "failpoint/lib.rs")
            for name in inputs:
                path = root / name
                path.parent.mkdir(exist_ok=True, parents=True)
                path.write_text("fixture version 1\n")
            baseline = snapshot()
            for name in inputs:
                with self.subTest(path=name):
                    (root / name).write_text("fixture version 2\n")
                    changed = snapshot()
                    self.assertNotEqual(changed, baseline, "Every tracked file belongs to the image fingerprint")
                    baseline = changed
            before = git("rev-parse", "HEAD").decode().strip()
            git("commit", "--allow-empty", "-qm", "same tree")
            after = git("rev-parse", "HEAD").decode().strip()
            self.assertNotEqual(after, before)
            digest = request.tree_digest(after,
                lambda command, **kwargs: subprocess.check_output(command, cwd=directory, **kwargs))
            self.assertEqual(digest, baseline)
            self.assertEqual(pipeline.input_digest(root, after)[0], baseline)

    def test_routine_identical_inputs_share_weekly_refresh(self):
        day = dt.datetime(2026, 10, 31, tzinfo=dt.timezone.utc)
        first = request.request_digest("a" * 64, "normal", "1", day)
        self.assertEqual(first, request.request_digest("a" * 64, "normal", "2", day))
        self.assertNotEqual(first, request.request_digest("a" * 64, "normal", "2", day + dt.timedelta(days=7)))

    def test_critical_upstream_fixes_can_rebuild_identical_source_immediately(self):
        day = dt.datetime(2026, 10, 31, tzinfo=dt.timezone.utc)
        self.assertNotEqual(request.request_digest("a" * 64, "critical", "1", day),
                            request.request_digest("a" * 64, "critical", "2", day))

    def invoke(self, status="queued", wrong_source=False, wrong_input=False, function_error=False, message=None):
        payload = {"action": "request", "source_sha": "a" * 40, "input_sha256": "b" * 64, "priority": "normal"}
        def aws(arguments, **kwargs):
            self.assertEqual(arguments[:3], ["aws", "lambda", "invoke"])
            self.assertNotIn("--debug", arguments)
            body = {"status": status, "request_id": "b" * 64, "input_sha256": ("c" if wrong_input else "b") * 64,
                    "source_sha": "c" * 40 if wrong_source else "a" * 40}
            if message is not None:
                body = {"status": status, "message": message}
            Path(arguments[-1]).write_text(json.dumps(body))
            return SimpleNamespace(returncode=0, stdout=json.dumps({"StatusCode": 200, **({"FunctionError": "Unhandled"} if function_error else {})}))
        return request.invoke("arn:aws:lambda:us-west-1:123456789012:function:fleet-images:request", payload, aws)

    def test_queue_acknowledgement_remains_queued(self):
        self.assertEqual(self.invoke()["status"], "queued")

    def test_source_identical_cache_reports_the_actual_build_commit(self):
        for status in ("queued", "building", "promoted"):
            with self.subTest(status=status):
                self.assertEqual(self.invoke(status=status, wrong_source=True)["source_sha"], "c" * 40)

    def test_disabled_or_failed_pipeline_does_not_report_success(self):
        for status in ("disabled", "failed", "unknown"):
            with self.subTest(status=status), self.assertRaises(ValueError):
                self.invoke(status)

    def test_function_errors_and_foreign_inputs_are_rejected(self):
        with self.assertRaises(ValueError):
            self.invoke(wrong_input=True)
        with self.assertRaisesRegex(SystemExit, "^image request: the image factory raised Unhandled$"):
            self.invoke(function_error=True)

    ARN = "arn:aws:lambda:us-west-1:123456789012:function:fleet-images:request"

    def failing(self, failures, code="TooManyRequestsException"):
        """`failures` calls exit 254, as the CLI does for an error AWS answered, then one succeeds:
        its answer or the exit's text, what was printed, the waits and the number of calls."""
        calls, printed = [], io.StringIO()

        def aws(arguments, **kwargs):
            calls.append(arguments)
            if len(calls) <= failures:
                stderr = f"\nAn error occurred ({code}) when calling the Invoke operation: denied for {self.ARN}\n"
                if kwargs.get("check"):
                    raise subprocess.CalledProcessError(254, arguments, "", stderr)
                return SimpleNamespace(returncode=254, stdout="", stderr=stderr)
            Path(arguments[-1]).write_text(json.dumps({"status": "building"}))
            return SimpleNamespace(returncode=0, stdout=json.dumps({"StatusCode": 200}))
        with mock.patch("time.sleep") as sleep, contextlib.redirect_stderr(printed):
            try:
                answer = request.call(self.ARN, {"action": "status", "request_id": "b" * 64}, aws)
            except SystemExit as stopped:
                answer = str(stopped)
        return answer, printed.getvalue(), [call.args[0] for call in sleep.call_args_list], len(calls)

    def test_a_throttled_call_is_made_again_after_a_longer_wait(self):
        # Runs 50672600422 and 50973483370: one exit 254 failed the job.
        self.assertEqual(self.failing(1), (
            {"status": "building"},
            "image request: invoking the image factory failed (exit 254, TooManyRequestsException); "
            "attempt 1, trying again in 5 s\n", [5], 2))

    def test_a_call_that_keeps_failing_stops_and_names_only_the_error_code(self):
        answer, printed, waits, calls = self.failing(99, "AccessDeniedException")
        self.assertEqual(answer, "image request: invoking the image factory failed "
                                 "(exit 254, AccessDeniedException); attempt 5, no retries left")
        self.assertEqual((waits, calls), ([5, 15, 30, 60], 5))
        self.assertNotIn("arn:", printed + answer)
        self.assertNotIn("denied for", printed + answer)

    def test_an_error_code_with_digits_is_named(self):
        self.assertIn("(exit 254, EC2ThrottledException)", self.failing(1, "EC2ThrottledException")[1])

    def test_the_state_has_one_retry_budget_for_all_its_calls(self):
        # Fifteen calls that each waited 110 s would pass the job's 10 minutes, and a cancelled job
        # does not say why.
        superseded = [(letter, 1, {"status": "superseded"}) for letter in "abcdef"]
        with mock.patch("time.sleep") as sleep, contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaisesRegex(SystemExit, "TooManyRequestsException.*no retries left"):
                self.state(superseded, throttle_each=1)
        self.assertEqual([call.args[0] for call in sleep.call_args_list], [5, 15, 30, 60])

    def test_a_call_without_an_answer_does_not_print_its_command(self):
        def aws(arguments, **kwargs):
            raise subprocess.TimeoutExpired(arguments, kwargs["timeout"])
        with self.assertRaisesRegex(SystemExit, "^image request: invoking the image factory gave no answer in 120 s$"):
            request.call(self.ARN, {"action": "status"}, aws)

    def test_a_refusal_fails_with_the_factory_reason(self):
        # 2026-11-02: two runs failed with "Invalid image request status", which hid the reason
        with self.assertRaises(request.Refused) as caught:
            self.invoke("refused", message="only the current main revision can enter the factory")
        self.assertIn("only the current main revision can enter the factory", str(caught.exception))

    def asked_until(self, refusals, message):
        """invoke() against a factory that refuses this many times: its result, and the waits."""
        payload = {"action": "request", "source_sha": "a" * 40, "input_sha256": "b" * 64, "priority": "normal"}
        answers = [{"status": "refused", "message": message}] * refusals + [
            {"request_id": "b" * 64, "input_sha256": "b" * 64, "source_sha": "a" * 40, "status": "queued"}]
        waits = []
        with mock.patch.object(request, "call", side_effect=answers):
            try:
                return request.invoke(self.ARN, payload, sleep=waits.append)["status"], waits
            except request.Refused as error:
                return str(error), waits

    def test_a_request_the_ci_list_does_not_show_yet_is_made_again(self):
        # 2026-12-30: refused 50 s after its CI passed, and nothing asked again.
        for message in request.CI_NOT_LISTED:
            self.assertEqual(self.asked_until(1, message), ("queued", [60]))
            text, waits = self.asked_until(4, message)
            self.assertIn(message, text)
            self.assertEqual(waits, [60, 120, 180])
        text, waits = self.asked_until(1, "only main or a recent ancestor of it can enter the factory")
        self.assertIn("recent ancestor", text)
        self.assertEqual(waits, [], "any other refusal is final")

    def test_the_calls_of_one_request_share_the_cli_wait_budget(self):
        # The job has 10 minutes: 110 s of the CLI's waits for each of four calls would outlast it.
        message = "trusted CI comparison is incomplete or outside its bound"
        slept, given = [], []
        def call(function, payload, run, waits=None):
            given.append(waits)
            while waits:
                slept.append(waits.pop(0))
            return {"status": "refused", "message": message}
        with mock.patch.object(request, "call", call), self.assertRaises(request.Refused):
            request.invoke(self.ARN, {"input_sha256": "b" * 64}, sleep=slept.append)
        self.assertEqual((len(given), sum(slept)), (4, 110 + 360))

    def github(self, head, runs, passed=(), descendants=()):
        def fetch(path, token):
            if path == "git/ref/heads/main":
                return {"object": {"sha": head}}
            if path == "actions/workflows/ci.yml/runs?branch=main&status=success&per_page=20":
                return {"workflow_runs": [{"head_sha": sha, "conclusion": "success"} for sha in passed]}
            if path.startswith("compare/"):
                base, newer = path[len("compare/"):].split("...")
                return ({"status": "ahead", "behind_by": 0} if newer in descendants
                        else {"status": "behind", "behind_by": 1})
            self.assertTrue(path.startswith("actions/workflows/ci.yml/runs?branch=main&head_sha="))
            return {"workflow_runs": runs}
        return fetch

    def test_a_revision_main_moved_past_is_requested_unless_a_newer_one_passed_ci(self):
        # ejc3/aws#823: every merge cancels the CI run before it, so a revision main moved past
        # waited for a newer CI completion that never came (8d46a0ee passed CI behind 9c22f734
        # on 2026-11-13, run 43431415595, and no request was sent).
        self.assertIsNone(request.not_requestable("a" * 40, "t", self.github("b" * 40, [])))
        # an older revision that passed CI is no reason to skip
        self.assertIsNone(request.not_requestable("a" * 40, "t", self.github("b" * 40, [], passed=["c" * 40])))
        reason = request.not_requestable("a" * 40, "t", self.github("b" * 40, [], passed=["c" * 40, "d" * 40],
                                                                   descendants=["d" * 40]))
        self.assertIn("d" * 40 + " passed CI", reason)

    def test_a_named_revision_is_requested_when_on_main_with_its_own_ci_passed(self):
        # 2026-12-19: a critical request could only name main's head, which a busy main never let
        # pass CI before the next merge; the dispatcher now names a green revision.
        green = [{"status": "completed", "conclusion": "success"}]
        on_main = lambda sha: True
        # behind the head, with a newer revision that passed CI: still requested, since it was named
        self.assertIsNone(request.not_requestable("a" * 40, "t", self.github("b" * 40, green, passed=["d" * 40]),
                                                  named=True, ancestor=on_main))
        reason = request.not_requestable("a" * 40, "t", self.github("b" * 40, green), named=True, ancestor=lambda sha: False)
        self.assertIn("is not on main", reason)
        # the CI query asks for a success only, so cancelled runs cannot push it off the page
        asked = []
        fetch = self.github("b" * 40, green)
        request.not_requestable("a" * 40, "t", lambda p, t: asked.append(p) or fetch(p, t), named=True, ancestor=on_main)
        self.assertIn("actions/workflows/ci.yml/runs?branch=main&head_sha=" + "a" * 40 + "&status=success&per_page=1", asked)
        self.assertFalse([p for p in asked if p.startswith("compare/")])
        for runs in ([], [{"status": "in_progress", "conclusion": None}], [{"status": "completed", "conclusion": "failure"}]):
            with self.subTest(runs=runs):
                reason = request.not_requestable("a" * 40, "t", self.github("b" * 40, runs), named=True, ancestor=on_main)
                self.assertIn("no successful main CI run", reason)

    def test_the_ancestor_check_reads_the_checkouts_history(self):
        with tempfile.TemporaryDirectory() as root:
            git = lambda *a: subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *a],
                                            cwd=root, check=True, capture_output=True, text=True).stdout.strip()
            git("init", "-q")
            git("commit", "-q", "--allow-empty", "-m", "one")
            first = git("rev-parse", "HEAD")
            git("commit", "-q", "--allow-empty", "-m", "two")
            git("checkout", "-q", "-b", "side", first)
            git("commit", "-q", "--allow-empty", "-m", "side")
            side = git("rev-parse", "HEAD")
            git("checkout", "-q", "-")
            cwd = os.getcwd()
            os.chdir(root)
            try:
                self.assertTrue(request.is_ancestor(first))
                self.assertFalse(request.is_ancestor(side))
                with self.assertRaises(ValueError):
                    request.is_ancestor("f" * 40)
            finally:
                os.chdir(cwd)

    def test_the_request_workflow_checks_a_named_revision_before_using_it(self):
        workflow = (Path(__file__).parents[2] / ".github/workflows/fleet-ami-pipeline.yml").read_text()
        name = "- name: Check the named revision"
        self.assertLess(workflow.index(name), workflow.index("actions/checkout@"))
        block = workflow[workflow.index(name):].split("\n      - ", 1)[0]
        script = "\n".join(line[10:] for line in block.split("run: |\n", 1)[1].splitlines())
        for named, ok in (("", True), ("a" * 40, True), ("a" * 39, False), ("--output=/tmp/x", False),
                          ("main", False), ("A" * 40, False), ("a" * 40 + "\nb", False)):
            with self.subTest(named=named):
                result = subprocess.run(["bash", "-c", script], env={"NAMED": named, "PATH": "/usr/bin:/bin"},
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, ok, result.stdout + result.stderr)
        self.assertIn("request.py --sha \"$SOURCE_SHA\" --priority \"$REQUEST_PRIORITY\" ${NAMED:+--named}", workflow)
        self.assertEqual(workflow.count("inputs.source_sha || github.sha"), 2)
        # the checkout is main, never the named revision: an older request.py has no --named
        checkout = workflow[workflow.index("actions/checkout@"):].split("\n      - ", 1)[0]
        self.assertNotIn("source_sha", checkout)
        self.assertIn("github.sha", checkout)

    def test_the_schedule_skips_a_head_whose_ci_still_runs(self):
        # the weekly schedule at 02:24 fired on 38d63412 while its CI ran (run 41377552783)
        reason = request.not_requestable("a" * 40, "t", self.github("a" * 40, [{"status": "in_progress", "conclusion": None}]))
        self.assertIn("still running", reason)

    def test_the_head_with_successful_ci_is_requested(self):
        for runs in ([{"status": "completed", "conclusion": "success"}], [],
                     [{"status": "completed", "conclusion": "failure"}]):
            with self.subTest(runs=runs):
                self.assertIsNone(request.not_requestable("a" * 40, "t", self.github("a" * 40, runs)))

    def test_ordinary_ci_cannot_invoke_the_build_alias(self):
        with self.assertRaises(ValueError):
            request.invoke("arn:aws:lambda:us-west-1:123456789012:function:fleet-images:build", {},
                           lambda *a, **k: self.fail("AWS must not run"))


    # What became of the newest requests: the request runs' own log lines (main's record), the factory's
    # status answers and gh's issue list, each in the form the real one has.
    NOW = dt.datetime(2026, 12, 19, 1, 0, tzinfo=dt.timezone.utc)
    FAILURE = {"version": 1, "source_sha": "a" * 40, "status": "failed", "reason": "build_failed_or_expired",
               "executor_error": "builder_command_failed", "step": {"slot": "host-build", "step": "build"},
               "phase": {"kind": "host", "phase": "build"}, "script": {"exit": 2, "line": 331},
               "trail": ["make starts-image (line 742): exit 2", "phase build failed: exit 2 at line 331"],
               "diagnostic_codes": ["disk_full"], "unavailable": []}

    def state(self, requests, issues=(), throttle_each=0):
        """`requests`: newest first, (commit letter, hours ago, status answer) or None for a run that skipped.
        `throttle_each`: how many times each request's status call is throttled before its answer."""
        runs, logs, answers, calls, asks = [], {}, {}, [], {}
        for number, item in enumerate(requests, 100):
            hours = item[1] if item else 1
            runs.append({"id": number, "created_at": (self.NOW - dt.timedelta(hours=hours)).strftime("%Y-%m-%dT%H:%M:%SZ")})
            record = {"requested_source_sha": "f" * 40, "skipped": "main CI is still running"}
            if item:
                record = {"request_id": item[0] * 64, "status": "queued", "requested_source_sha": item[0] * 40,
                          "build_source_sha": item[0] * 40, "source_tree_sha256": "9" * 64, "priority": "normal"}
                answers[item[0] * 64] = item[2]
            logs[str(number)] = ("request\tRequest the immutable main image build\t2026-12-18T18:48:07.1Z ##[group]Run python3\n"
                                 "request\tRequest the immutable main image build\t2026-12-18T18:48:09.1Z "
                                 + json.dumps(record, sort_keys=True) + "\n")

        def run(arguments, **kwargs):
            if arguments[0] == "aws":
                asked = json.loads(arguments[arguments.index("--payload") + 1])
                self.assertEqual(set(asked), {"action", "request_id"})
                self.assertEqual(asked["action"], "status")
                asks[asked["request_id"]] = asks.get(asked["request_id"], 0) + 1
                if asks[asked["request_id"]] <= throttle_each:
                    return SimpleNamespace(returncode=254, stdout="", stderr="An error occurred (TooManyRequestsException) when")
                Path(arguments[-1]).write_text(json.dumps(answers[asked["request_id"]]))
                return SimpleNamespace(returncode=0, stdout=json.dumps({"StatusCode": 200}))
            self.assertEqual(arguments[0], "gh")
            if arguments[1:3] == ["run", "view"]:
                return SimpleNamespace(stdout=logs[arguments[3]])
            calls.append(arguments[1:])
            return SimpleNamespace(stdout=json.dumps(list(issues)) if arguments[1:3] == ["issue", "list"] else "")
        printed = io.StringIO()
        with contextlib.redirect_stdout(printed):
            request.state("arn:aws:lambda:us-west-1:123456789012:function:fleet-images:request", "t", self.NOW,
                          lambda path, token: {"workflow_runs": runs}, run)
        return printed.getvalue().splitlines(), calls

    def test_the_state_names_the_newest_request_and_goes_back_to_the_last_build_that_ended(self):
        end = int(self.NOW.timestamp()) + 3600
        lines, calls = self.state([None, ("c", 0.5, {"status": "queued"}), ("b", 3, {"status": "building", "deadline_unix": end}),
                                   ("d", 4, {"status": "superseded"}), ("a", 30, {"status": "promoted"}), ("e", 40, {"status": "failed"})])
        self.assertEqual(lines, [
            "Newest image request: ccccccccc, requested 30 min ago (normal, run 101): waiting to be built",
            "Before it: bbbbbbbbb, requested 3 h 0 min ago (normal, run 102): being built, until at most 02:00 UTC",
            "Before it: aaaaaaaaa, requested 30 h 0 min ago (normal, run 104): its image is released"])
        self.assertEqual(calls, [])

    def test_a_failed_build_is_a_warning_and_one_issue(self):
        failed = {"status": "failed", "message": "factory stopped or reached its fixed deadline", "failure": self.FAILURE}
        requests = [("b", 1, {"status": "queued"}), ("a", 8, failed)]
        lines, calls = self.state(requests)
        self.assertEqual(lines[1], "::warning title=Fleet image::Before it: aaaaaaaaa, requested 8 h 0 min ago (normal, run 101): "
                                   "NO IMAGE, the build failed (factory stopped or reached its fixed deadline)")
        self.assertEqual([call[:2] for call in calls], [["issue", "list"], ["label", "create"], ["issue", "create"]])
        body = calls[2][-1]
        for words in ("- step: host-build, build", "- found in the log: disk_full", "- log: make starts-image (line 742): exit 2",
                      "[fleet/ami/host/build.sh line 331](https://github.com/ejc3/fcvm/blob/" + "a" * 40 + "/fleet/ami/host/build.sh#L331), exit 2",
                      "actions/runs/101", "a" * 64):
            self.assertIn(words, body)
        # The next run finds the request in the issue, or in one of its comments, open or closed, and adds nothing.
        for issue in ({"number": 7, "state": "CLOSED", "body": body, "comments": []},
                      {"number": 7, "state": "OPEN", "body": "an earlier one", "comments": [{"body": body}]}):
            self.assertEqual([call[:2] for call in self.state(requests, [issue])[1]], [["issue", "list"]])
        # Another request's failure is a comment on the open issue.
        _, calls = self.state(requests, [{"number": 7, "state": "OPEN", "body": "an earlier one", "comments": []}])
        self.assertEqual([call[:3] for call in calls[1:]], [["issue", "comment", "7"]])

    def test_a_build_past_its_deadline_and_no_request_at_all_are_warnings(self):
        late = {"status": "building", "deadline_unix": int(self.NOW.timestamp()) - 60}
        self.assertIn("::warning title=Fleet image::Newest image request: aaaaaaaaa", self.state([("a", 7, late)])[0][0])
        self.assertIn("requested no image", self.state([None, None])[0][0])

    def test_an_issue_takes_only_the_factorys_own_words(self):
        private = "https://private.invalid/?token=abc"
        self.assertEqual(request.failure_words({"step": {"slot": private, "step": "build"}, "reason": private, "executor_error": 7,
            "phase": {"kind": "host"}, "script": {"line": private, "exit": 1}, "source_sha": "a" * 40, "diagnostic_codes": [private],
            "trail": [private, "a" * 200, "curl: exit 22"]}), ["log: curl: exit 22"])
        self.assertEqual(request.failure_words(None), [])

    def test_the_release_check_asks_for_the_state_with_the_requests_role(self):
        workflow = (Path(__file__).parents[2] / ".github/workflows/fleet-release-gate.yml").read_text()
        job = workflow.split("\n  image-request:\n", 1)[1]
        for line in ("environment: fleet-ami-publish", "actions: read", "issues: write", "id-token: write",
                     "run: python3 -B fleet/ami/request.py --state",
                     "AMI_PIPELINE_DISPATCH: ${{ secrets.AMI_PIPELINE_DISPATCH }}", "github.event_name == 'schedule'"):
            self.assertIn(line, job)
        self.assertNotIn("needs:", job, "a smoke never delays it")

    def test_the_request_workflow_refuses_a_source_without_the_boot_fix_and_launch_gate(self):
        # ejc3/aws#823: generation twelve booted without its user data. Until a source has ENA
        # built into the host kernel and the launch-path acceptance, no revision is requested.
        workflow = (Path(__file__).parents[2] / ".github/workflows/fleet-ami-pipeline.yml").read_text()
        name = "- name: Refuse a source without the boot fix and the launch-path acceptance"
        self.assertIn(name, workflow)
        self.assertLess(workflow.index(name), workflow.index("aws-actions/configure-aws-credentials"))
        self.assertLess(workflow.index(name), workflow.index("- name: Request the immutable main image build"))
        block = workflow[workflow.index(name):].split("\n      - ", 1)[0]
        script = block.split("run: |\n", 1)[1]
        script = "\n".join(line[10:] for line in script.splitlines())

        def gate(files):
            with tempfile.TemporaryDirectory() as root:
                run = lambda *a: subprocess.run(a, cwd=root, check=True, capture_output=True)
                run("git", "init", "-q")
                for path, text in files.items():
                    Path(root, path).parent.mkdir(parents=True, exist_ok=True)
                    Path(root, path).write_text(text)
                run("git", "add", "-A")
                run("git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "-m", "s")
                sha = subprocess.run(["git", "rev-parse", "HEAD"], cwd=root, check=True, capture_output=True, text=True).stdout.strip()
                return subprocess.run(["bash", "-c", script], cwd=root, env={"SOURCE_SHA": sha, "PATH": "/usr/bin:/bin"},
                                      capture_output=True, text=True)

        fixed = {"kernel/host-x86.conf": "CONFIG_ENA_ETHERNET=y\n",
                 "fleet/ami/pipeline_guest.py": "def launch_path_proof(image):\n    pass\n"}
        self.assertEqual(gate(fixed).returncode, 0)
        for missing, text in (("kernel/host-x86.conf", None), ("kernel/host-x86.conf", "CONFIG_ENA_ETHERNET=m\n"),
                              ("fleet/ami/pipeline_guest.py", None), ("fleet/ami/pipeline_guest.py", "def verify():\n    pass\n")):
            with self.subTest(missing=missing, text=text):
                files = dict(fixed)
                if text is None:
                    del files[missing]
                else:
                    files[missing] = text
                result = gate(files)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("not requested", result.stdout)
        # this repository's own main is refused today
        here = gate({"README.md": "x\n"})
        self.assertNotEqual(here.returncode, 0)

if __name__ == "__main__":
    unittest.main(buffer=True)
