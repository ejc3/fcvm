#!/usr/bin/env python3
"""Tests of fleet/ami/release_gate.py and the workflow that runs it (fleet-release-gate.yml and
the fleet-release-check.yml it calls)."""
import gzip
import hashlib
import subprocess
import importlib.util
import json
import os
import pathlib
import re
import shutil
import sys
import tempfile
import textwrap
import time
import io
import unittest
from contextlib import redirect_stdout
from unittest import mock

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import lambda_call  # noqa: E402
import release_gate  # noqa: E402

WORKFLOWS = ROOT / ".github/workflows"
WORKFLOW = (WORKFLOWS / "fleet-release-gate.yml").read_text()
CHECK = (WORKFLOWS / "fleet-release-check.yml").read_text()


def setUpModule():
    """The CI runner's own GITHUB_* variables stay out: release_gate.py reads GITHUB_RUN_ATTEMPT and
    GITHUB_RUN_ID, so a rerun of the job (attempt 2) decided differently in tests that set neither."""
    patcher = mock.patch.dict(os.environ)
    patcher.start()
    unittest.addModuleCleanup(patcher.stop)
    for name in [n for n in os.environ if n.startswith("GITHUB_")]:
        del os.environ[name]


class Lambda:
    """`aws lambda invoke` that records each payload and answers from a list."""

    def __init__(self, *answers):
        self.answers, self.payloads = list(answers), []

    def __call__(self, argv, **_):
        assert argv[:5] == ["aws", "lambda", "invoke", "--function-name", release_gate.FUNCTION], argv
        self.payloads.append(json.loads(argv[argv.index("--payload") + 1]))
        pathlib.Path(argv[-1]).write_text(json.dumps(self.answers.pop(0)))
        return mock.Mock(returncode=0, stdout=json.dumps({"StatusCode": 200}))


class GateTests(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.dict(os.environ, {"RELEASE_GATE": release_gate.FUNCTION}, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)

    # Placeholder instance ids: the gate's raw answer names the release's hosts and tile instances.
    HOSTS = ["i-0example0host00a", "i-0example0host00b"]
    TILES = ["i-0example0tile00a"]

    @staticmethod
    def digest(instance):
        # The attribution digest both sides compute (fleet/coord/stage-smoke.py, release_gate.py):
        # instance ids are not printed in this public repository's logs.
        return hashlib.sha256(b"fcvm-release-gate\0" + instance.encode()).hexdigest()

    # A status as ejc3/aws#862's gate returns it: the live receipt and the placement serving it.
    def status(self, **changes):
        placement = {"current": True, "settled": True, "release_hosts": list(self.HOSTS),
                     "release_tiles": list(self.TILES), "digest": "d" * 64, "changed_kinds": ["host", "tile"]}
        placement.update(changes.pop("placement", {}))
        value = {"generation": 15, "build_id": "fcvm-fleet-image-factory:example-build", "source_sha": "a" * 40,
                 "verified": False, "rollback": False, "placement": placement}
        value.update(changes)
        return value

    def attribution(self, hosts=None, instances=None, ok=True, mode="wall"):
        """What the smoke records of each probe: the digests of the host and tile instances the
        coordinator reported serving it."""
        hosts = self.HOSTS[:1] if hosts is None else hosts
        return {"mode": mode, "tile": "fcvm:1", "ok": ok,
                "verdict": "pass" if ok else "image_failure",
                "hosts": [self.digest(h) for h in hosts], "instances": [self.digest(i) for i in (instances or [])]}

    def summary(self, name="v4", failed=0, attribution=None):
        if attribution is None:
            attribution = ([self.attribution(), self.attribution(hosts=self.HOSTS[1:2]),
                            self.attribution(hosts=[], instances=self.TILES)])
            attribution += [self.attribution(mode=mode) for mode in release_gate.MODES if mode != "wall"]
            attribution += [self.attribution(ok=False) for _ in range(failed)]
        return {"family": name, "modes": ["wall", "phones", "windows", "minecraft", "potato"],
                "probes": len(attribution), "failed": failed, "attribution": attribution}

    SUMMARY = {"family": "v4", "modes": ["wall", "phones", "windows", "minecraft", "potato"], "probes": 26, "failed": 0}

    def family(self, name, failed=0, attribution=None):
        return json.dumps(self.summary(name, failed, attribution))

    def redacted(self, status):
        """The status as the status job hands it on: release instance ids replaced by digests."""
        value = json.loads(json.dumps(status))
        for key in ("release_hosts", "release_tiles"):
            if isinstance(value.get("placement"), dict) and isinstance(value["placement"].get(key), list):
                value["placement"][key] = [self.digest(i) for i in value["placement"][key]]
        return value

    def decide(self, gate, before=None, v4=None, v6=None, agents=None):
        before = self.redacted(before if before is not None else self.status())
        argv = ["decide", "--before", json.dumps(before),
                "--v4", self.family("v4") if v4 is None else v4, "--v6", self.family("v6") if v6 is None else v6]
        if agents is not None:
            argv += ["--agents", agents]
        return release_gate.main(argv, run=gate)

    def agents(self, instances=None, observed_at=1_794_780_000_000, since=1_794_770_000_000):
        """The coordinator's record of registered agents, as stage-smoke.py --agents prints it."""
        names = self.HOSTS if instances is None else instances
        return json.dumps({"since": since, "registered": sorted(self.digest(i) for i in names),
                           "observed_at": observed_at})

    def test_probes_that_decide_are_never_overruled_by_an_empty_agent_list(self):
        # A coordinator restart clears its registered agents until they reconnect (Codex on
        # #1925): an empty list next to complete, attributed probes is that, not a broken image.
        gate = Lambda(self.status(), {"status": "verified"})
        self.assertEqual(self.decide(gate, agents=self.agents(instances=[])), 0)
        self.assertEqual([p["action"] for p in gate.payloads], ["status", "verify"])
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4=self.family("v4", failed=1), agents=self.agents(instances=[])), 0)
        self.assertEqual(gate.payloads[1]["evidence"]["kind"], "image_failure")

    def test_release_hosts_without_an_agent_roll_back(self):
        # A host image that boots but never starts its agent: the smoke reaches no tile, so it
        # reports no probe summary, and the coordinator lists none of the release's hosts.
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4="", v6="", agents=self.agents(instances=[])), 0)
        self.assertEqual(gate.payloads[1], {
            "action": "rollback",
            "receipt": {"generation": 15, "build_id": "fcvm-fleet-image-factory:example-build"},
            "placement": "d" * 64,
            "evidence": {"kind": "no_agent", "hosts": sorted(self.digest(h) for h in self.HOSTS),
                         "observed_at": 1_794_780_000_000, "coordinator_since": 1_794_770_000_000}})
        # An agent of a host outside the release does not count for it.
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4="", v6="", agents=self.agents(instances=["i-0example0other0a"])), 0)
        self.assertEqual(gate.payloads[1]["evidence"]["kind"], "no_agent")

    def test_a_rejected_summary_that_names_a_release_host_vetoes_a_no_agent_rollback(self):
        # #2817 (Codex on #2816): a family summary that family_summary rejects (here a malformed
        # mode list) still says which hosts served its probes. A host that served a probe ran its
        # agent, so an empty agent list next to it is a coordinator that forgot, not a broken image.
        none = self.agents(instances=[])
        for bad in ({}, [], None, 7):
            v4, v6 = self.summary("v4"), self.summary("v6")
            v4["modes"] = v4["modes"] + [bad]
            v6["modes"] = v6["modes"] + [bad]
            with self.subTest(mode=bad):
                gate = Lambda(self.status())
                self.assertEqual(self.decide(gate, v4=json.dumps(v4), v6=json.dumps(v6), agents=none), 0)
                self.assertEqual(gate.payloads, [{"action": "status"}])
        # One rejected family naming a release host is enough, whatever the other reported.
        v4 = self.summary("v4")
        v4["probes"] = "39"
        gate = Lambda(self.status())
        self.assertEqual(self.decide(gate, v4=json.dumps(v4), v6="", agents=none), 0)
        self.assertEqual(gate.payloads, [{"action": "status"}])
        # A rejected summary that names no release host leaves the no-agent rollback as it was.
        v4 = self.summary("v4", attribution=[self.attribution(hosts=["i-0example0other0a"])])
        v4["modes"] = v4["modes"] + [{}]
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4=json.dumps(v4), v6="not json", agents=none), 0)
        self.assertEqual(gate.payloads[1]["evidence"]["kind"], "no_agent")

    def test_an_agent_on_any_release_host_leaves_the_probes_to_decide(self):
        gate = Lambda(self.status(), {"status": "verified"})
        self.assertEqual(self.decide(gate, agents=self.agents(instances=self.HOSTS[1:])), 0)
        self.assertEqual([p["action"] for p in gate.payloads], ["status", "verify"])
        gate = Lambda(self.status())
        self.assertEqual(self.decide(gate, v4="", v6="", agents=self.agents()), 0)
        self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_no_agent_decides_nothing_unless_the_release_changed_the_host_image_and_its_hosts_held_still(self):
        none = self.agents(instances=[])
        for after in (self.status(placement={"changed_kinds": ["tile"]}),
                      self.status(placement={"digest": "e" * 64, "release_hosts": self.HOSTS[:1]}),
                      self.status(placement={"digest": "e" * 64, "release_hosts": self.HOSTS + ["i-0example0host00c"]}),
                      self.status(placement={"settled": False}), self.status(generation=16)):
            with self.subTest(after=after["placement"]):
                gate = Lambda(after)
                before = self.status(placement={"changed_kinds": after["placement"]["changed_kinds"]})
                self.assertEqual(self.decide(gate, before=before, v4="", v6="", agents=none), 0)
                self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_no_agent_rolls_back_when_only_tiles_moved_during_the_probes(self):
        # Staging, 2026-11-18 (generation 21): the release host never registered, and AWS
        # interrupted one Spot tile during the 27-minute smoke. The placement digest moved, so the
        # run decided nothing and the rollback waited for an operator. The no-agent evidence names
        # only the release's hosts and their registrations, so a tile replacement does not touch
        # it: the claim is bound to the placement the agents were read against, which the gate
        # checks again under its lock.
        moved = self.status(placement={"digest": "e" * 64, "release_tiles": ["i-0example0tile00b"]})
        gate = Lambda(moved, {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4="", v6="", agents=self.agents(instances=[])), 0)
        self.assertEqual(gate.payloads[1]["action"], "rollback")
        self.assertEqual(gate.payloads[1]["placement"], "e" * 64)
        self.assertEqual(gate.payloads[1]["evidence"]["hosts"], sorted(self.digest(h) for h in self.HOSTS))
        # Probes still decide only on a placement that held still: a pass or a failure measured
        # on tiles that have since moved is not laid on the new placement.
        for v4 in (self.family("v4"), self.family("v4", failed=2)):
            with self.subTest(v4=v4):
                gate = Lambda(moved)
                self.assertEqual(self.decide(gate, v4=v4, agents=self.agents(instances=[])), 0)
                self.assertEqual(gate.payloads, [{"action": "status"}])
        # An agent on a release host still leaves the moved placement undecided.
        gate = Lambda(moved)
        self.assertEqual(self.decide(gate, v4="", v6="", agents=self.agents()), 0)
        self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_a_gate_call_the_cli_could_not_complete_is_repeated(self):
        # Staging, 2026-11-18 (generation 19): both families reported six attributed image
        # failures and no inconclusive probe, and `aws lambda invoke` exited 254. The verdict was
        # lost with no retry and no reason; the rollback came two runs and 6.5 minutes later.
        # Every gate action is safe to repeat: status reads, verify records the same receipt, and
        # the gate answers a repeated rollback of a committed receipt with the committed answer.
        throttled = ("\nAn error occurred (TooManyRequestsException) when calling the Invoke operation "
                     "(reached max retries: 4): Rate Exceeded.\n")
        for failures in (1, len(lambda_call.WAITS)):
            with self.subTest(failures=failures):
                inner = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
                calls = []

                def gate(argv, **kw):
                    calls.append(json.loads(argv[argv.index("--payload") + 1])["action"])
                    if calls.count("rollback") and calls.count("rollback") <= failures:
                        return mock.Mock(returncode=254, stdout="", stderr=throttled)
                    return inner(argv, **kw)
                err = io.StringIO()
                with mock.patch.object(release_gate.time, "sleep") as sleep, \
                        mock.patch.object(sys, "stderr", err), redirect_stdout(io.StringIO()):
                    self.assertEqual(self.decide(gate, v4=self.family("v4", failed=1)), 0)
                self.assertEqual(calls, ["status"] + ["rollback"] * (failures + 1))
                self.assertEqual([c.args[0] for c in sleep.call_args_list], list(lambda_call.WAITS[:failures]))
                self.assertIn("TooManyRequestsException", err.getvalue())
                self.assertNotIn("Rate Exceeded", err.getvalue())
        # A call that never completes stops after the last wait and fails the job.
        failing = mock.Mock(return_value=mock.Mock(returncode=254, stdout="", stderr=throttled))
        with mock.patch.object(release_gate.time, "sleep"), mock.patch.object(sys, "stderr", io.StringIO()):
            with self.assertRaisesRegex(SystemExit, r"exit 254, TooManyRequestsException"):
                release_gate.invoke({"action": "status"}, failing)
        self.assertEqual(failing.call_count, len(lambda_call.WAITS) + 1)

    def test_a_gate_call_waits_for_the_function_rather_than_invoking_it_again(self):
        # The gate function runs up to 900 s with one reserved execution (ejc3/aws
        # fcvm-fleet-ami-pipeline.tf). The CLI's default 60 s read timeout makes the CLI invoke it
        # again while a rollback is still running, which the reserved execution refuses.
        gate = Lambda(self.status())
        argv = []
        release_gate.invoke({"action": "status"}, lambda a, **kw: (argv.extend(a), gate(a, **kw))[1])
        self.assertGreater(int(argv[argv.index("--cli-read-timeout") + 1]), 900)

    def test_a_missing_or_malformed_agent_snapshot_decides_nothing_without_probes(self):
        good = {"since": 2, "registered": [], "observed_at": 3}
        for raw in ("", "not json", json.dumps(dict(good, registered=["x"])), json.dumps(dict(good, since="then")),
                    json.dumps({"registered": [], "observed_at": 3}), json.dumps(dict(good, since=0)),
                    json.dumps(dict(good, observed_at=1)), json.dumps(dict(good, extra=1)),
                    json.dumps({"agents": [], "observed_at": 3, "watched_ms": 120000})):
            with self.subTest(raw=raw):
                gate = Lambda(self.status())
                self.assertEqual(self.decide(gate, v4="", v6="", agents=raw), 0)
                self.assertNotIn("rollback", [p.get("action") for p in gate.payloads])

    def test_the_decision_reads_the_coordinators_agents_after_the_smoke(self):
        decide = CHECK.split("\n  decide:\n", 1)[1]
        self.assertIn("python3 -B fleet/coord/stage-smoke.py --agents", decide)
        # The snapshot is selected as JSON (jq), not by matching its text, and the workflow's own
        # filter passes what stage-smoke.py --agents prints (Codex on #1925: a filter on a key the
        # producer no longer writes passed nothing).
        self.assertNotIn("grep", decide)
        selector = re.search(r"\| (jq -cR '[^']+') \|", decide)
        self.assertIsNotNone(selector, decide)
        spec = importlib.util.spec_from_file_location("smoke", ROOT / "fleet/coord/stage-smoke.py")
        smoke = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(smoke)
        line = smoke.agents_line({"fleet": {"agents": {"since": 1, "hosts": [{"name": self.HOSTS[0]}]}}}, 2)
        printed = "\n".join(["step text", json.dumps({"status": "failed"}), json.dumps(line)]) + "\n"
        out = subprocess.run(["bash", "-c", selector.group(1)], input=printed, capture_output=True, text=True, check=True)
        self.assertEqual(release_gate.agent_snapshot(out.stdout.strip().splitlines()[-1]), line)
        self.assertIn('--agents "$AGENTS"', decide)
        for secret in ("CF_ACCESS_CLIENT_ID: ${{ secrets.CF_ACCESS_CLIENT_ID }}",
                       "CF_ACCESS_CLIENT_SECRET: ${{ secrets.CF_ACCESS_CLIENT_SECRET }}",
                       "STAGING_API_URL: ${{ vars.STAGING_API_URL }}"):
            self.assertIn(secret, decide)

    def test_a_pass_on_both_families_verifies_the_exact_receipt(self):
        gate = Lambda(self.status(), {"status": "verified", "generation": 15})
        self.assertEqual(self.decide(gate), 0)
        self.assertEqual(gate.payloads[0], {"action": "status"})
        self.assertEqual(gate.payloads[1], {"action": "verify",
                                            "receipt": {"generation": 15, "build_id": "fcvm-fleet-image-factory:example-build"},
                                            "placement": "d" * 64})

    def test_a_probe_failure_on_a_stable_current_placement_rolls_the_receipt_back(self):
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {"generation": 16}, "hosts": {"withdrawn_running": 1}})
        out = io.StringIO()
        with redirect_stdout(out):
            self.assertEqual(self.decide(gate, v6=self.family("v6", failed=1)), 0)
        self.assertEqual(gate.payloads[1], {"action": "rollback",
                                            "receipt": {"generation": 15, "build_id": "fcvm-fleet-image-factory:example-build"},
                                            "placement": "d" * 64, "evidence": {
                                                "kind": "image_failure", "family": "v6",
                                                "hosts": [self.digest(self.HOSTS[0])], "instances": [],
                                            }})
        # The pointer moving back and the hosts already running are reported apart.
        self.assertIn("release pointer: rolled back", out.getvalue())
        self.assertIn("running hosts:", out.getvalue())

    def test_host_only_release_ignores_failure_from_unchanged_ec2_tile(self):
        prior = self.status(placement={"changed_kinds": ["host"]})
        summary = self.summary("v6", failed=1)
        summary["attribution"][-1] = self.attribution(hosts=[], instances=self.TILES, ok=False)
        gate = Lambda(prior, {"status": "rolled_back"})
        self.assertEqual(self.decide(gate, before=prior, v6=json.dumps(summary)), 0)
        self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_release_chooses_failure_from_the_changed_image_not_a_prior_unrelated_failure(self):
        for changed_kind, first, second in (
            ("host", self.attribution(hosts=[], instances=self.TILES, ok=False), self.attribution(ok=False)),
            ("tile", self.attribution(ok=False), self.attribution(hosts=[], instances=self.TILES, ok=False)),
        ):
            with self.subTest(changed_kind=changed_kind):
                prior = self.status(placement={"changed_kinds": [changed_kind]})
                summary = self.summary("v6", failed=2)
                summary["attribution"][-2:] = [first, second]
                gate = Lambda(prior, {"status": "rolled_back"})
                self.assertEqual(self.decide(gate, before=prior, v6=json.dumps(summary)), 0)
                self.assertEqual(gate.payloads[-1]["action"], "rollback")
                self.assertEqual(gate.payloads[-1]["evidence"], {
                    "kind": "image_failure", "family": "v6", "hosts": second["hosts"], "instances": second["instances"],
                })

    def test_neither_image_changed_does_not_make_a_failure_a_pass_or_a_rollback(self):
        prior = self.status(placement={"changed_kinds": []})
        gate = Lambda(prior, {"status": "rolled_back"})
        self.assertEqual(self.decide(gate, before=prior, v6=self.family("v6", failed=1)), 0)
        self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_no_or_malformed_changed_kinds_cannot_ready_a_release(self):
        for value in (None, "host", ["no-such-kind"], ["host", "host"], [["host"]]):
            with self.subTest(value=value):
                prior = self.status(placement={"changed_kinds": value})
                gate = Lambda()
                self.assertEqual(self.decide(gate, before=prior), 0)
                self.assertEqual(gate.payloads, [])
        legacy = self.status()
        del legacy["placement"]["changed_kinds"]
        gate = Lambda()
        self.assertEqual(self.decide(gate, before=legacy), 0)
        self.assertEqual(gate.payloads, [])

    def test_an_attributed_transport_failure_does_not_roll_back(self):
        # This now happens after the coordinator supplied a known release host. A socket
        # timeout is still no answer from the application on that image.
        summary = self.summary("v6", failed=1)
        summary["attribution"][-1]["verdict"] = "inconclusive"
        gate = Lambda(self.status(), {"status": "rolled_back"})
        self.assertEqual(self.decide(gate, v6=json.dumps(summary)), 0)
        self.assertNotIn("rollback", [p["action"] for p in gate.payloads])
        self.assertNotIn("verify", [p["action"] for p in gate.payloads])

    def test_an_inconclusive_probe_blocks_even_with_another_positive_failure(self):
        summary = self.summary("v6", failed=2)
        summary["attribution"][-1]["verdict"] = "inconclusive"
        gate = Lambda(self.status(), {"status": "rolled_back"})
        self.assertEqual(self.decide(gate, v6=json.dumps(summary)), 0)
        self.assertNotIn("rollback", [p["action"] for p in gate.payloads])

    def test_missing_or_inconsistent_verdicts_do_not_trigger_gate_actions(self):
        def omit_verdict(s):
            del s["attribution"][-1]["verdict"]

        cases = (
            omit_verdict,
            lambda s: s.update(family="v4"),
            lambda s: s.update(failed=0),
            lambda s: s["attribution"][-1].update(verdict="pass"),
            lambda s: s["attribution"][-1].update(mode="aggregate"),
            lambda s: s["attribution"][-1].update(mode="potato"),
            lambda s: s["attribution"][-1].update(instances=[self.digest(self.TILES[0])]),
            lambda s: s["attribution"][-1].update(hosts=[self.digest(h) for h in self.HOSTS]),
            lambda s: s["attribution"][0].update(ok=1),
            lambda s: [e.update(mode="wall") for e in s["attribution"]],
        )
        for tamper in cases:
            with self.subTest(tamper=tamper):
                summary = self.summary("v6", failed=1)
                tamper(summary)
                gate = Lambda(self.status(), {"status": "rolled_back"})
                self.assertEqual(self.decide(gate, v6=json.dumps(summary)), 0)
                self.assertTrue(all(p["action"] == "status" for p in gate.payloads))

    def test_a_runner_or_auth_failure_decides_nothing(self):
        # A family whose job did not run, or did not get as far as its probes (setup, credentials,
        # runner, an unreachable coordinator), reports no summary.
        for v4, v6 in (("", self.family("v6")), (self.family("v4"), ""), ("", ""), ("not json", self.family("v6")),
                       (json.dumps(dict(self.SUMMARY, probes=0)), self.family("v6")),
                       (json.dumps(dict(self.SUMMARY, modes=["wall"])), self.family("v6"))):
            with self.subTest(v4=v4, v6=v6):
                gate = Lambda(self.status())
                self.assertEqual(self.decide(gate, v4=v4, v6=v6), 0)
                self.assertNotIn("verify", [p.get("action") for p in gate.payloads])
                self.assertNotIn("rollback", [p.get("action") for p in gate.payloads])

    def test_a_placement_that_changed_during_the_probe_decides_nothing(self):
        for after in (self.status(placement={"digest": "e" * 64}), self.status(generation=16),
                      self.status(build_id="fcvm-fleet-image-factory:other"),
                      self.status(placement={"changed_kinds": ["tile"]})):
            with self.subTest(after=after):
                gate = Lambda(after)
                self.assertEqual(self.decide(gate, v4=self.family("v4", failed=3)), 0)
                self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_a_mixed_unsettled_or_unobservable_placement_decides_nothing(self):
        for placement in ({"current": False}, {"settled": False}, {"release_hosts": []}, {"digest": None}):
            for which in ("before", "after"):
                with self.subTest(placement=placement, which=which):
                    bad = self.status(placement=placement)
                    gate = Lambda(bad if which == "after" else self.status())
                    self.assertEqual(self.decide(gate, before=bad if which == "before" else None,
                                                 v4=self.family("v4", failed=2)), 0)
                    self.assertEqual(gate.payloads, [] if which == "before" else [{"action": "status"}])
        # A status from a gate without the placement fields (before ejc3/aws#862's receipt patch).
        legacy = {"generation": 15, "source_sha": "a" * 40, "verified": False, "rollback": False, "current": True}
        gate = Lambda()
        self.assertEqual(self.decide(gate, before=legacy, v4=self.family("v4", failed=2)), 0)
        self.assertEqual(gate.payloads, [])

    def test_a_refused_rollback_fails_the_job(self):
        for reason in ("the live release has no previous release to roll back to", "the previous release was not verified"):
            with self.subTest(reason=reason):
                gate = Lambda(self.status(), {"status": "refused", "reason": reason})
                with self.assertRaisesRegex(SystemExit, reason):
                    self.decide(gate, v4=self.family("v4", failed=1))

    def test_a_verdict_waits_for_a_held_lock(self):
        # ejc3/aws#1450: the function answers busy while Terraform or a publisher holds the lock.
        busy, done = {"status": "busy"}, {"status": "verified", "generation": 15}
        gate = Lambda(self.status(), busy, busy, done)
        with mock.patch.object(release_gate.time, "sleep") as sleep:
            self.assertEqual(self.decide(gate), 0)
        self.assertEqual(sleep.call_args_list, [mock.call(release_gate.BUSY_WAIT)] * 2)
        # The same receipt and placement each time: the function checks both again under its lock.
        self.assertEqual(len(gate.payloads), 4)
        self.assertEqual(gate.payloads[1], gate.payloads[3])
        self.assertEqual(gate.payloads[1]["action"], "verify")

    def test_a_lock_held_throughout_gives_no_verdict_and_fails(self):
        for families, action in (({}, "verify"), ({"v4": self.family("v4", failed=1)}, "rollback")):
            with self.subTest(action=action), tempfile.NamedTemporaryFile("r") as out, \
                    mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}), \
                    mock.patch.object(release_gate.time, "sleep") as sleep:
                gate = Lambda(self.status(), *[{"status": "busy"}] * release_gate.BUSY_ATTEMPTS)
                with self.assertRaisesRegex(SystemExit, f"lock stayed held: no {action} of generation 15"):
                    self.decide(gate, **families)
                self.assertEqual(gate.answers, [])
                self.assertEqual(sleep.call_count, release_gate.BUSY_ATTEMPTS - 1)
                self.assertNotIn("verdict", out.read())

    def test_the_decision_job_outlasts_every_step_at_its_slowest(self):
        job = CHECK[CHECK.index("\n  decide:"):]
        minutes = int(re.search(r"timeout-minutes: ([0-9]+)", job).group(1))
        smoke = (ROOT / "fleet/coord/stage-smoke.py").read_text()
        # `--agents` gives up at the smoke's base deadline: no mode and no hold is added to it.
        agents = int(re.search(r"deadline = time\.monotonic\(\) \+ ([0-9]+) \+ \(path if modes else 0\)", smoke).group(1))
        # The status and the last verdict call each at the CLI's limit; the calls before it answer
        # busy at once. Five minutes for checkout and credentials.
        needed = (agents + 2 * release_gate.READ_TIMEOUT
                  + (release_gate.BUSY_ATTEMPTS - 1) * release_gate.BUSY_WAIT + 300)
        self.assertGreaterEqual(minutes * 60, needed)

    def test_status_writes_whether_the_live_release_is_ready_to_smoke(self):
        for status, ready in ((self.status(), "true"), (self.status(verified=True), "false"),
                              (self.status(placement={"settled": False}), "false"),
                              (self.status(placement={"current": False}), "false")):
            with self.subTest(status=status), tempfile.NamedTemporaryFile("r") as out, \
                    mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}):
                self.assertEqual(release_gate.main(["status"], run=Lambda(status)), 0)
                lines = dict(line.split("=", 1) for line in out.read().splitlines())
                self.assertEqual(lines["ready"], ready)
                self.assertEqual(json.loads(lines["status"]), self.redacted(status))

    def test_status_never_prints_or_hands_on_a_release_instance_id(self):
        with tempfile.NamedTemporaryFile("r") as out, mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}):
            printed = io.StringIO()
            with redirect_stdout(printed):
                self.assertEqual(release_gate.main(["status"], run=Lambda(self.status())), 0)
            handed = out.read()
        for instance in self.HOSTS + self.TILES:
            self.assertNotIn(instance, printed.getvalue())
            self.assertNotIn(instance, handed)

    def test_a_probe_on_a_host_outside_the_release_gives_no_verdict(self):
        # The placement digest stayed the same, but the coordinator said this probe's tile ran on
        # a host that is not on the release's host image, or on a tile instance not on its tile image.
        for failed in (0, 1):
            for stray in (self.attribution(hosts=["i-0example0other0a"]),
                          self.attribution(hosts=[], instances=["i-0example0other0b"]),
                          self.attribution(hosts=self.HOSTS + ["i-0example0other0a"])):
                with self.subTest(failed=failed, stray=stray):
                    summary = self.summary("v6", failed)
                    summary["attribution"].append(stray)
                    summary["probes"] += 1
                    gate = Lambda(self.status())
                    self.assertEqual(self.decide(gate, v6=json.dumps(summary)), 0)
                    self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_a_probe_without_host_attribution_gives_no_verdict(self):
        bare = self.summary("v4")
        del bare["attribution"]
        empty = self.summary("v4")
        empty["attribution"].append(self.attribution(hosts=[], instances=[]))
        empty["probes"] += 1
        short = self.summary("v4")
        short["probes"] += 1
        not_a_digest = self.summary("v4")
        not_a_digest["attribution"][0]["hosts"] = [self.HOSTS[0]]
        for summary in (bare, empty, short, not_a_digest):
            with self.subTest(summary=summary):
                gate = Lambda(self.status())
                self.assertEqual(self.decide(gate, v4=json.dumps(summary)), 0)
                self.assertEqual(gate.payloads, [{"action": "status"}])

    def test_every_probe_on_a_release_host_with_a_pass_verifies(self):
        gate = Lambda(self.status(), {"status": "verified"})
        self.assertEqual(self.decide(gate, v4=self.family("v4"), v6=self.family("v6")), 0)
        self.assertEqual([p["action"] for p in gate.payloads], ["status", "verify"])

    def test_every_probe_on_a_release_host_with_a_fail_rolls_back(self):
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4=self.family("v4", failed=2), v6=self.family("v6")), 0)
        self.assertEqual([p["action"] for p in gate.payloads], ["status", "rollback"])

    def test_a_smoke_that_also_probed_starts_still_decides(self):
        # #2768 put Starts in the staging smoke's modes (2026-12-19 12:43); the gate then read every
        # summary as missing, since its modes were no longer exactly the image modes, and the next
        # release got "no verdict" whatever the probes found.
        def with_starts(name, failed=0):
            value = self.summary(name, failed)
            value["attribution"].append(self.attribution(mode="starts"))
            value["probes"] += 1
            value["modes"] = value["modes"] + ["starts"]
            return json.dumps(value)
        gate = Lambda(self.status(), {"status": "verified", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4=with_starts("v4"), v6=with_starts("v6")), 0)
        self.assertEqual([p["action"] for p in gate.payloads], ["status", "verify"])
        gate = Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}})
        self.assertEqual(self.decide(gate, v4=with_starts("v4", failed=2), v6=with_starts("v6")), 0)
        self.assertEqual([p["action"] for p in gate.payloads], ["status", "rollback"])

    def test_a_mode_the_summary_declares_needs_a_probe(self):
        # Codex on #2816: a summary naming starts with no starts probe passed attribution.
        value = self.summary("v4")
        value["modes"] = value["modes"] + ["starts"]
        self.assertEqual(release_gate.unattributed(value, self.redacted(self.status())["placement"]),
                         "has no probe for at least one declared mode")

    def test_an_off_release_probe_is_named_in_the_reason(self):
        # #2827: four decisions on generation 38 said only that some probe was off the release's
        # images, and the run logs could not say which. The reason names the mode, the tile and
        # whether its host or its tile instance was off, never a digest.
        placement = self.redacted(self.status())["placement"]
        for named, kind in (({"hosts": ["i-0example0offhost"]}, "host"), ({"hosts": [], "instances": ["i-0example0offtile"]}, "tile instance")):
            value = self.summary()
            entry = dict(self.attribution(mode="windows"), tile="win:3",
                         **{k: [self.digest(i) for i in v] for k, v in named.items()})
            value["attribution"][3] = entry
            with self.subTest(kind=kind):
                reason = release_gate.unattributed(value, placement)
                self.assertEqual(reason, f"has a probe served by a {kind} not on the release's images (windows win:3)")
        # Codex on #2828: an aggregate's id names its host (agg:<instance id>), and a digest or an
        # instance id must never reach the public log, whatever field carries it.
        for tile in ("agg:i-0123456789abcdef0", "agg:1234", "i-0123456789abcdef0", "a" * 64, "fcvm:i-0abc"):
            value = self.summary()
            value["attribution"][3] = dict(self.attribution(hosts=["i-0example0offhost"], mode="aggregate"), tile=tile)
            with self.subTest(tile=tile):
                self.assertEqual(release_gate.unattributed(value, placement),
                                 "has a probe served by a host not on the release's images (aggregate)")
        value = self.summary()
        value["attribution"][3] = dict(self.attribution(hosts=["i-0example0offhost"]), mode="i-0123456789abcdef0")
        self.assertEqual(release_gate.unattributed(value, placement), "has a probe served by a host not on the release's images (fcvm:1)")
        # Every tile kind the coordinator names (fleet/core/src/view.rs) is printed, ec2 included.
        for tile in ("fcvm:2", "ec2:3", "lambda:1", "phone:2", "win:4", "mc:16", "mc:1 take-over"):
            value = self.summary()
            value["attribution"][3] = dict(self.attribution(hosts=["i-0example0offhost"]), tile=tile)
            with self.subTest(tile=tile):
                self.assertEqual(release_gate.unattributed(value, placement),
                                 f"has a probe served by a host not on the release's images (wall {tile})")
        # A tile id the gate would not print as is (it reaches the public log) is left out.
        value = self.summary()
        value["attribution"][3] = dict(self.attribution(hosts=["i-0example0offhost"], mode="windows"), tile="win:3 <b>\n")
        self.assertEqual(release_gate.unattributed(value, placement),
                         "has a probe served by a host not on the release's images (windows)")

    def test_a_tile_replaced_between_the_families_is_reported_as_a_moved_placement(self):
        # #2827, run 50596002806 (generation 38): every probe passed and each named an instance of
        # the placement read before the probes, but a coordinator deploy's smoke relaunched wall
        # ec2:1 between the IPv6 and the IPv4 viewer. The IPv6 viewer's probe of it then named an
        # instance the after-status no longer listed, and the run said only "v6 has a probe served
        # by a host or tile instance not on the release's images", which reads as a probe off the
        # release's images rather than a placement that moved.
        tiles = [f"i-0example0tile{n:03d}" for n in range(8)]
        def family(name, ec2_1):
            entries = [dict(self.attribution(), tile=f"fcvm:{n}") for n in range(1, 7)]
            entries += [dict(self.attribution(hosts=[], instances=[ec2_1 if n == 1 else tiles[n - 1]]), tile=f"ec2:{n}")
                        for n in range(1, 9)]
            entries += [self.attribution(mode=mode) for mode in release_gate.MODES if mode != "wall"]
            return json.dumps(self.summary(name, attribution=entries))
        before = self.status(placement={"release_tiles": tiles})
        after = self.status(placement={"release_tiles": ["i-0example0tile100"] + tiles[1:], "digest": "e" * 64})
        gate = Lambda(after)
        with redirect_stdout(io.StringIO()) as said:
            self.assertEqual(self.decide(gate, before=before, v6=family("v6", tiles[0]),
                                         v4=family("v4", "i-0example0tile100"), agents=self.agents()), 0)
        self.assertEqual(gate.payloads, [{"action": "status"}])
        self.assertIn("release_gate: no verdict: the release or its placement changed during the probes "
                      "(v6 has a probe served by a tile instance not on the release's images (wall ec2:1))",
                      said.getvalue())
        # A probe off the release on a placement that held still is still reported as such.
        gate = Lambda(before)
        with redirect_stdout(io.StringIO()) as said:
            self.assertEqual(self.decide(gate, before=before, v6=family("v6", "i-0example0tile100"),
                                         v4=family("v4", tiles[0]), agents=self.agents()), 0)
        self.assertIn("release_gate: no verdict: v6 has a probe served by a tile instance not on the release's images "
                      "(wall ec2:1)", said.getvalue())

    def test_a_summary_must_cover_every_image_mode_and_name_only_known_ones(self):
        base = self.summary("v4")
        for modes in (["wall", "phones", "windows", "minecraft"],                      # potato missing
                      base["modes"] + ["pages"],                                       # off the release
                      base["modes"] + ["starts", "starts"],                            # repeated
                      base["modes"] + ["kitesurf"]):
            with self.subTest(modes=modes):
                self.assertIsNone(release_gate.family_summary(json.dumps(dict(base, modes=modes)), "v4"))
        for modes in (base["modes"] + [{}], base["modes"] + [[]], base["modes"] + [None]):   # malformed: None, not a raise
            with self.subTest(modes=modes):
                self.assertIsNone(release_gate.family_summary(json.dumps(dict(base, modes=modes)), "v4"))
        self.assertIsNotNone(release_gate.family_summary(json.dumps(dict(base, modes=base["modes"] + ["starts"])), "v4"))
        self.assertIsNotNone(release_gate.family_summary(json.dumps(base), "v4"))

    def test_a_family_summary_is_read_from_the_smoke_lines(self):
        lines = [json.dumps({"mode": "wall", "tile": "fcvm:1", "ok": True}), json.dumps(dict(self.SUMMARY, failed=2)),
                 json.dumps({"status": "failed", "step": "viewer path"})]
        with tempfile.NamedTemporaryFile("w", delete=False) as smoke:
            smoke.write("\n".join(lines) + "\n")
        with tempfile.NamedTemporaryFile("r") as out, mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}):
            self.assertEqual(release_gate.main(["summary", smoke.name]), 0)
            self.assertEqual(json.loads(out.read().split("=", 1)[1]), dict(self.SUMMARY, failed=2))
        with open(smoke.name, "w") as handle:
            handle.write(json.dumps({"status": "failed", "step": "/live"}) + "\n")
        with tempfile.NamedTemporaryFile("r") as out, mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}):
            self.assertEqual(release_gate.main(["summary", smoke.name]), 0)
            self.assertEqual(out.read(), "summary=\n")
        os.unlink(smoke.name)

    def test_only_the_gate_function_is_invoked(self):
        with mock.patch.dict(os.environ, {"RELEASE_GATE": "fcvm-fleet-ami-publish"}):
            with self.assertRaisesRegex(SystemExit, "must name"):
                release_gate.main(["status"], run=Lambda())

    def test_a_promotion_starts_the_gate_at_once_and_the_schedule_is_the_fallback(self):
        # Whatever records a promotion starts the gate directly (repository_dispatch from the
        # publisher, or `gh workflow run` by whoever saw the new receipt), so a bad release does not
        # wait for the schedule; the schedule only catches a promotion nobody announced.
        on = WORKFLOW.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("  repository_dispatch:\n    types: [fleet-release-promoted]", on)
        self.assertIn("  workflow_dispatch:", on)
        self.assertIn("    - cron: '*/5 * * * *'", on)

    def test_the_smoke_runs_only_while_the_release_is_ready_and_its_verdicts_reach_the_decision(self):
        check = WORKFLOW.split("\n  check:\n", 1)[1].split("\n  promote:\n", 1)[0]
        self.assertIn("    if: >-\n      needs.status.outputs.ready == 'true' || (needs.status.outputs.asleep == 'true'\n"
                      "      && inputs.wake && inputs.generation == needs.status.outputs.generation)\n", check)
        smoke = CHECK.split("\n  smoke:\n", 1)[1].split("\n  decide:\n", 1)[0]
        # Not while the release still settles, nor on a sleeping fleet this run may not wake.
        self.assertIn("    if: needs.placement.outputs.unverified == 'true' && "
                      "needs.placement.outputs.smoke == 'true'\n", smoke)
        decide = CHECK.split("\n  decide:\n", 1)[1]
        self.assertIn("if: ${{ !cancelled() && needs.placement.outputs.unverified == 'true' }}", decide)
        for line in ("BEFORE: ${{ needs.placement.outputs.status }}", "V4: ${{ needs.smoke.outputs.v4 }}",
                     "V6: ${{ needs.smoke.outputs.v6 }}",
                     'release_gate.py decide --before "$BEFORE" --v4 "$V4" --v6 "$V6"'):
            self.assertIn(line, decide)
        viewer = (ROOT / ".github/workflows/fleet-viewer-smoke.yml").read_text()
        call = viewer.split("  workflow_call:\n", 1)[1].split("\n  schedule:", 1)[0]
        self.assertIn("v4:\n        value: ${{ jobs.ipv4.outputs.summary }}", call)
        self.assertIn("v6:\n        value: ${{ jobs.ipv6.outputs.summary }}", call)
        for job in ("ipv4", "ipv6"):
            body = viewer.split(f"\n  {job}:\n", 1)[1].split("\n  ipv6:\n" if job == "ipv4" else "\n  report:\n", 1)[0]
            self.assertIn("summary: ${{ steps.verdict.outputs.summary }}", body)
            self.assertIn("id: verdict", body)
            self.assertIn("if: ${{ always() }}", body)

    def test_the_gates_smoke_replaces_no_tile(self):
        # The smoke's relaunch launches a new EC2 instance for a tile and terminates the old one,
        # after the viewer path ran. That changes the placement captured before the probes, so a
        # smoke with relaunches could never reach a verdict. The gate's call turns them off, and
        # only the gate's: a deploy's and the daily smoke still relaunch.
        smoke = CHECK.split("\n  smoke:\n", 1)[1].split("\n  decide:\n", 1)[0]
        self.assertIn("\n      relaunch: false\n", smoke)
        viewer = (ROOT / ".github/workflows/fleet-viewer-smoke.yml").read_text()
        call = viewer.split("  workflow_call:\n", 1)[1].split("\n  schedule:", 1)[0]
        self.assertIn("    inputs:\n", call)
        self.assertIn("      relaunch:\n        type: boolean\n        default: true\n", call)
        ipv4 = viewer.split("\n  ipv4:\n", 1)[1].split("\n  ipv6:\n", 1)[0]
        ipv6 = viewer.split("\n  ipv6:\n", 1)[1].split("\n  report:\n", 1)[0]
        self.assertIn("RELAUNCH: ${{ inputs.relaunch }}", ipv4)
        # Unset on the schedule and on a manual run: those relaunch.
        self.assertIn('relaunch=--relaunch; [ "$RELAUNCH" = false ] && relaunch=', ipv4)
        self.assertNotIn(" --relaunch ", ipv4)
        self.assertNotIn("--relaunch", ipv6)
        for name in ("fleet-coordinator-deploy.yml", "fleet-web-deploy.yml"):
            self.assertNotIn("relaunch: false", (ROOT / ".github/workflows" / name).read_text(), name)

    def test_the_smoke_call_grants_what_the_smoke_workflow_needs(self):
        # A called workflow cannot raise its caller's permissions: the smoke's report job opens an
        # issue, so the calling job grants issues: write, as the deploy workflows that call it do.
        smoke = CHECK.split("\n  smoke:\n", 1)[1].split("\n  decide:\n", 1)[0]
        self.assertIn("    permissions:\n      contents: read\n      issues: write\n", smoke)
        check = WORKFLOW.split("\n  check:\n", 1)[1].split("\n  promote:\n", 1)[0]
        self.assertIn("    permissions:\n      contents: read\n      id-token: write\n      issues: write\n      actions: read\n", check)
        # Without it at each level the viewers get an empty Access token (SmokeWorkflowTests).
        self.assertRegex(check, r"(?m)^    secrets: inherit$")
        self.assertRegex(smoke, r"(?m)^    secrets: inherit$")

    def outputs_of(self, argv, gate):
        with tempfile.NamedTemporaryFile("r") as out, mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}), \
                redirect_stdout(io.StringIO()):
            self.assertEqual(release_gate.main(argv, run=gate), 0)
            return dict(line.split("=", 1) for line in out.read().splitlines())

    def test_status_says_whether_an_unverified_release_is_still_settling(self):
        # Staging, 2026-11-18: generation 21 was current at 09:00:23 and settled at 09:05:23,
        # but nothing looks before the schedule's next run, which came 8 to 37 minutes apart
        # (median 9.3) over 2026-11-15 to 2026-11-18. `waiting` lets the workflow look again soon.
        for status, unverified, waiting in (
                (self.status(), "true", "false"),
                (self.status(placement={"settled": False}), "true", "true"),
                (self.status(placement={"current": False}), "true", "true"),
                (self.status(placement={"release_hosts": []}), "true", "false"),
                (self.status(verified=True), "false", "false"),
                (self.status(verified=True, placement={"settled": False}), "false", "false")):
            with self.subTest(status=status):
                lines = self.outputs_of(["status"], Lambda(status))
                self.assertEqual((lines["unverified"], lines["waiting"]), (unverified, waiting))
                asleep = unverified == "true" and not status["placement"]["release_hosts"]
                self.assertEqual(lines["asleep"], "true" if asleep else "false")
                # A sleeping fleet is not smoked unless the run was started to wake it.
                self.assertEqual(lines["smoke"], "false" if asleep or waiting == "true" else "true")
                self.assertEqual(lines["generation"], "15" if unverified == "true" else "")

    def test_decide_says_whether_it_reached_a_verdict(self):
        for gate, v4, verdict in ((Lambda(self.status(), {"status": "verified"}), self.family("v4"), "verified"),
                                  (Lambda(self.status(), {"status": "rolled_back", "pointer": {}, "hosts": {}}),
                                   self.family("v4", failed=1), "rolled_back"),
                                  (Lambda(self.status(placement={"digest": "e" * 64})), self.family("v4"), "none")):
            with self.subTest(verdict=verdict):
                argv = ["decide", "--before", json.dumps(self.redacted(self.status())), "--v4", v4,
                        "--v6", self.family("v6")]
                self.assertEqual(self.outputs_of(argv, gate)["verdict"], verdict)

    class Gh:
        """`gh` that lists the gate's dispatched runs from `titles` and records each dispatch. An
        entry is a title, or (title, created at in Unix time). `reported`: when a run failed with
        the report that the wakes are used up."""

        def __init__(self, titles=(), list_status=0, reported=()):
            self.titles, self.list_status, self.calls, self.reported = list(titles), list_status, [], list(reported)
            self.on_list = lambda: None

        def __call__(self, argv, **_):
            self.calls.append(argv)
            if argv[:3] == ["gh", "run", "list"]:
                self.on_list()
                rows = [self.listed(t) for t in self.titles]
                if "--status" in argv:
                    rows = [{"databaseId": n, "createdAt": self.stamp(t)} for n, t in enumerate(self.reported)]
                return mock.Mock(returncode=self.list_status, stderr="", stdout=json.dumps(rows))
            if argv[:3] == ["gh", "run", "view"]:
                step = {"name": release_gate.GAVE_UP, "conclusion": "failure"}
                return mock.Mock(returncode=0, stdout=json.dumps({"jobs": [{"name": "Look again soon", "steps": [step]}]}))
            assert argv[:3] == ["gh", "workflow", "run"], argv
            return mock.Mock(returncode=0, stdout="", stderr="")

        @staticmethod
        def stamp(at):
            return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at))

        @classmethod
        def listed(cls, entry):
            title, created = (entry, 0) if isinstance(entry, str) else entry
            return {"displayTitle": title, "createdAt": cls.stamp(created)}

    def again(self, gh, generation="21", since="", now=10_000_000, asleep="false", said=None):
        with mock.patch.object(release_gate.time, "time", return_value=now), \
                mock.patch.object(release_gate.time, "sleep") as sleep, redirect_stdout(said or io.StringIO()):
            self.assertEqual(release_gate.main(["again", "--generation", generation, "--since", since,
                                                "--asleep", asleep], run=gh), 0)
        return sleep, [c for c in gh.calls if c[:3] == ["gh", "workflow", "run"]]

    def test_an_unsettled_or_undecided_release_is_looked_at_again_for_two_hours(self):
        now = 10_000_000
        title = "Fleet image release gate: generation {} since {}".format
        # The first look starts the clock; a later run carries it, and so does any earlier run of
        # the same generation in the history, so the schedule's own runs cannot restart it.
        for titles, since, first in (([], "", now), ([], str(now - 600), now - 600),
                                     ([title(21, now - 3000), title(20, now - 9000), "Fleet image release gate"],
                                      str(now - 600), now - 3000),
                                     ([title(21, now + 50)], "", now), ([], "not a time", now)):
            with self.subTest(titles=titles, since=since):
                sleep, dispatched = self.again(self.Gh(titles), since=since)
                self.assertEqual(dispatched, [["gh", "workflow", "run", "fleet-release-gate.yml", "--ref", "main",
                                               "-f", "generation=21", "-f", f"since={first}"]])
                self.assertEqual([c.args[0] for c in sleep.call_args_list], [release_gate.AGAIN_DELAY])
        # Two hours after the gate first saw the generation, only the schedule looks.
        for titles, since in (([title(21, now - 7200)], ""), ([], str(now - 7201))):
            with self.subTest(titles=titles, since=since):
                sleep, dispatched = self.again(self.Gh(titles), since=since)
                self.assertEqual(dispatched, [])
                sleep.assert_not_called()
        # No generation, or a history it cannot read: no dispatch (the bound cannot be checked).
        self.assertEqual(self.again(self.Gh(), generation="")[1], [])
        with self.assertRaisesRegex(SystemExit, "reading the gate's run history failed"):
            self.again(self.Gh(list_status=1))

    @staticmethod
    def wake(n, ago, generation=21, now=10_000_000):
        return (f"Fleet image release gate: generation {generation} since {now - 90_000} wake {n}", now - ago)

    def test_a_sleeping_fleet_is_woken_at_most_three_times_for_a_generation(self):
        # A release can wait for its first look longer than two hours: its first wake has no such
        # bound. Another generation's wakes are not its tries. The number is the highest one
        # listed: the first wakes have left the newest 200 runs of a long history.
        old = "Fleet image release gate: generation 21 since 9910000"
        wake = self.wake
        for titles, number in (([], 1), ([old], 1), ([wake(1, 600)], 2), ([wake(2, 600), wake(1, 1800)], 3),
                               ([old] * 199 + [wake(2, 3000)], 3), ([wake(n, 600, generation=20) for n in (1, 2, 3)], 1)):
            with self.subTest(titles=titles[-2:]):
                _, dispatched = self.again(self.Gh(titles), asleep="true")
                self.assertEqual([c[-2:] for c in dispatched], [["-f", f"wake={number}"]])
        for titles in ([wake(3, 600), wake(2, 1800), wake(1, 3000)], [old] * 199 + [wake(3, 3000)], [wake(1, 5400)], [wake(1, 5340)]):
            with self.subTest(titles=titles[-2:]):
                self.assert_ends(titles, "true")

    def test_the_wake_limit_counts_the_time_the_history_took_and_only_mains_runs(self):
        # CodeRabbit on #2869. The list is asked for the main branch: the jobs of a run of another
        # branch do not start, so its title spends nothing.
        clock = [10_000_000 - 100]
        gh = self.Gh([self.wake(1, 5300)])
        gh.on_list = lambda: clock.__setitem__(0, 10_000_000 + 50)
        with mock.patch.object(release_gate.time, "time", lambda: clock[0]), mock.patch.object(release_gate.time, "sleep"):
            self.assertIn("gave_up", self.outputs_of(["again", "--generation", "21", "--asleep", "true"], gh))
        self.assertEqual([c for c in gh.calls if c[1] == "workflow"], [])
        self.assertEqual(gh.calls[0][gh.calls[0].index("--branch") + 1], "main")

    def assert_ends(self, titles, asleep):
        """No further run: the first run to find it hands the workflow the reason to fail with,
        whoever started it, and the runs after that report only warn. A report from before this
        generation's first wake is another generation's."""
        for since in ("", "9910000"):
            for reported, first in (([], True), ([10_000_000 - 60], False), ([10_000_000 - 80_000], True)):
                gh = self.Gh(titles, reported=reported)
                with tempfile.NamedTemporaryFile("r") as out, mock.patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}):
                    said = io.StringIO()
                    self.assertEqual(self.again(gh, since=since, asleep=asleep, said=said)[1], [])
                    text = "generation 21 is unverified after [123] of 3 runs that could wake staging"
                    self.assertRegex(out.read(), f"^gave_up={text}" if first else "^$")
                    self.assertRegex(said.getvalue(), "^$" if first else f"^::warning::release_gate: {text}")

    def test_only_a_run_started_for_it_wakes_a_sleeping_fleet_within_the_bounds(self):
        # The check asks after its wait for the staging queue, so it judges by the time it is, not
        # by what held when its run was dispatched.
        asleep = self.status(generation=21, placement={"release_hosts": [], "release_tiles": []})
        gh = lambda *titles, **k: self.Gh(titles, **k)
        def smoke(gh, wake="2", generation="21", attempt="1"):
            def run(argv, **_):
                return Lambda(asleep)(argv) if argv[0] == "aws" else gh(argv)
            with mock.patch.dict(os.environ, {"GITHUB_RUN_ATTEMPT": attempt}), \
                    mock.patch.object(release_gate.time, "time", return_value=10_000_000):
                return self.outputs_of(["status", "--settle-seconds", "360", "--wake", wake, "--for-generation", generation],
                                       run)["smoke"]
        wake = self.wake
        self.assertEqual(smoke(gh(wake(1, 0)), wake="1"), "true")
        self.assertEqual(smoke(gh(wake(2, 60), wake(1, 5399))), "true")
        for name, value in (
                ("late in the queue", smoke(gh(wake(2, 900), wake(1, 5400)))),
                ("a rerun", smoke(gh(wake(2, 60), wake(1, 900)), attempt="2")),
                ("a second run with the same number", smoke(gh(wake(2, 60), wake(2, 600), wake(1, 900)))),
                ("a later wake began", smoke(gh(wake(3, 60), wake(2, 600), wake(1, 900)))),
                ("a fourth wake", smoke(gh(wake(4, 60), wake(1, 900)), wake="4")),
                ("another generation went live", smoke(gh(wake(1, 60, generation=20), wake(1, 600)), wake="1", generation="20")),
                ("a scheduled run", smoke(gh(wake(1, 900)), wake="", generation="")),
                ("an unread history", smoke(gh(wake(2, 60), wake(1, 900), list_status=1)))):
            with self.subTest(name):
                self.assertEqual(value, "false")

    def test_an_unread_history_does_not_keep_a_live_release_from_its_check(self):
        def run(argv, **_):
            return Lambda(self.status())(argv) if argv[0] == "aws" else self.Gh(list_status=1)(argv)
        self.assertEqual(self.outputs_of(["status", "--spaced"], run)["ready"], "true")

    def test_the_gates_own_runs_end_two_hours_after_the_first_wake(self):
        # However late the last wake was: every check is a viewer that keeps the fleet awake.
        titles = [self.wake(3, 1800), self.wake(2, 3600), self.wake(1, 7199)]
        self.assertEqual(len(self.again(self.Gh(titles))[1]), 1)
        self.assert_ends([self.wake(3, 1801), self.wake(2, 3601), self.wake(1, 7200)], "false")

    def test_status_waits_for_a_settling_release_only_as_long_as_it_is_told(self):
        settling, ready = self.status(placement={"settled": False}), self.status()
        clock = [0.0]
        with mock.patch.object(release_gate.time, "monotonic", lambda: clock[0]), \
                mock.patch.object(release_gate.time, "sleep", lambda s: clock.__setitem__(0, clock[0] + s)):
            gate = Lambda(settling, settling, ready)
            self.assertEqual(self.outputs_of(["status", "--settle-seconds", "360"], gate)["ready"], "true")
            self.assertEqual((len(gate.payloads), clock[0]), (3, 40))
            # Never settled: it says so at the limit, and the check decides nothing.
            clock[0] = 0.0
            gate = Lambda(*[settling] * 30)
            lines = self.outputs_of(["status", "--settle-seconds", "360"], gate)
            self.assertEqual((lines["ready"], lines["waiting"], clock[0]), ("false", "true", 360))
            # Nothing a wait can change: a sleeping fleet, a verified release. The gate's cheap
            # status job asks once.
            for argv, status in ((["status", "--settle-seconds", "360"], self.status(placement={"release_hosts": []})),
                                 (["status", "--settle-seconds", "360"], self.status(verified=True)),
                                 (["status"], settling)):
                clock[0] = 0.0
                self.outputs_of(argv, Lambda(status))
                self.assertEqual(clock[0], 0)

    def test_the_workflow_looks_again_only_at_an_unverified_release_and_only_that_job_may_dispatch(self):
        on = WORKFLOW.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("  workflow_dispatch:\n    inputs:\n", on)
        self.assertIn("      generation:\n        type: string\n", on)
        self.assertIn("      since:\n        type: string\n", on)
        # The title is the history the bound reads (release_gate.py TITLE).
        self.assertIn("      wake:\n        type: string\n", on)
        name = re.search(r"^run-name: \"\$\{\{ inputs\.generation && format\('([^']+)', inputs\.generation, "
                         r"inputs\.since, inputs\.wake && format\('([^']+)', inputs\.wake\) \|\| ''\) "
                         r"\|\| '([^']+)' \}\}\"$", WORKFLOW, re.M)
        self.assertIsNotNone(name)
        self.assertEqual(release_gate.TITLE.fullmatch(name.group(1).format(21, 1234, "")).groups(), ("21", "1234", None))
        self.assertEqual(release_gate.TITLE.fullmatch(name.group(1).format(21, 1234, name.group(2).format(2))).groups(),
                         ("21", "1234", "2"))
        self.assertEqual(name.group(3), "Fleet image release gate")
        again = WORKFLOW.split("\n  again:\n", 1)[1]
        self.assertIn("needs: [status, check]", again)
        for condition in ("!cancelled()", "needs.status.outputs.unverified == 'true'",
                          "needs.status.outputs.waiting == 'true'", "needs.check.outputs.verdict == 'none'"):
            self.assertIn(condition, again)
        self.assertIn("    permissions:\n      actions: write\n", again)
        # The other job that may dispatch starts the prod promotion after a verdict, and nothing else:
        # no checkout, no inputs, one fixed workflow.
        promote = WORKFLOW.split("\n  promote:\n", 1)[1].split("\n  again:\n", 1)[0]
        self.assertIn("    permissions:\n      actions: write\n", promote)
        self.assertIn("needs.check.outputs.verdict == 'verified'", promote)
        self.assertNotIn("uses:", promote)
        self.assertEqual(re.findall(r"(?m)^ +run: (.*)$", promote), ["gh workflow run fleet-prod-promote.yml --ref main"])
        self.assertEqual(WORKFLOW.count("actions: write"), 2)
        self.assertIn("GH_TOKEN: ${{ github.token }}", again)
        self.assertIn('release_gate.py again --generation "$GENERATION" --since "$SINCE" --asleep "$ASLEEP"', again)
        status = WORKFLOW.split("\n  status:\n", 1)[1].split("\n  check:\n", 1)[0]
        for key in ("generation", "unverified", "waiting", "asleep"):
            self.assertIn(f"{key}: ${{{{ steps.gate.outputs.{key} }}}}", status)
        self.assertIn("      verdict:\n        value: ${{ jobs.decide.outputs.verdict }}\n", CHECK)
        decide = CHECK.split("\n  decide:\n", 1)[1]
        self.assertIn("verdict: ${{ steps.decide.outputs.verdict }}", decide)
        self.assertIn("id: decide", decide)

    def test_the_smoke_installs_a_pinned_ffmpeg_not_from_apt(self):
        # Staging, 2026-11-18: apt on the hosted runner fetched ffmpeg at 75.7 kB/s for 13m50s
        # in the gate's first smoke of generation 19, between a ready release and its verdict.
        for name in ("fleet-viewer-smoke.yml", "fleet-prod-smoke.yml"):
            jobs = OneTurnTests.jobs(name)
            for job, action in (("ipv4", "./.github/actions/smoke-ffmpeg"), ("ipv6", "./fcvm/.github/actions/smoke-ffmpeg")):
                with self.subTest(workflow=name, job=job):
                    self.assertNotIn("apt-get", jobs[job])
                    self.assertIn(f"        uses: {action}\n", jobs[job])
                    self.assertLess(jobs[job].index(f"uses: {action}\n"), jobs[job].index("stage-smoke.py --"))
        action = (ROOT / ".github/actions/smoke-ffmpeg/action.yml").read_text()
        restore, install, save = (action.index(s) for s in (
            "uses: actions/cache/restore@", "\"$ROOT/fleet/coord/install-ffmpeg.sh\"", "uses: actions/cache/save@"))
        self.assertLess(restore, install)
        self.assertLess(install, save)
        # Where the install looks is what the cache steps carry from run to run.
        self.assertIn("        CACHED_DOWNLOAD_DIR: ${{ runner.temp }}/downloads\n", action)
        self.assertEqual(action.count("        path: ${{ runner.temp }}/downloads\n"), 2)
        self.assertEqual(action.count("      continue-on-error: true\n"), 2)

    def test_an_ffmpeg_download_that_stalls_ends_after_two_tries(self):
        # cached-download.sh waits 1023 s in all between its tries at a 502, and sets no limit on a
        # transfer that stalls: the viewer's job would have ended at its own 60 minutes.
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            (tmp / "curl").write_text(f"#!/bin/sh\necho try >> {tmp}/tries\nexec sleep 600\n")
            (tmp / "curl").chmod(0o755)
            env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", FFMPEG_TRY_SECONDS="1",
                       CACHED_DOWNLOAD_DIR=str(tmp / "downloads"))
            result = subprocess.run(["bash", str(ROOT / "fleet/coord/install-ffmpeg.sh"), str(tmp / "out")], env=env,
                                    capture_output=True, text=True, timeout=60)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("no ffmpeg after 2 tries of 1 s", result.stderr)
            self.assertEqual((tmp / "tries").read_text(), "try\ntry\n")
        self.assertIn("${FFMPEG_TRY_SECONDS:-120}", (ROOT / "fleet/coord/install-ffmpeg.sh").read_text())

    def test_install_ffmpeg_asks_github_for_nothing_it_already_has(self):
        # Run 50508982648, 2026-12-19: GitHub answered the ffmpeg release with 502 for 9 seconds,
        # and the IPv6 viewer failed without having checked a tile (#2606).
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            bin_, cache = tmp / "bin", tmp / "downloads"
            bin_.mkdir()
            cache.mkdir()
            (bin_ / "curl").write_text("#!/bin/sh\necho 'curl: (22) The requested URL returned error: 502' >&2\nexit 22\n")
            (bin_ / "uname").write_text("#!/bin/sh\necho aarch64\n")
            script = (ROOT / "fleet/coord/install-ffmpeg.sh").read_text()
            pinned = re.search(r"aarch64\) asset=(\S+) sha=([0-9a-f]{64})", script)
            body = gzip.compress(b"#!/bin/sh\necho ' V....D h264                 H.264'\n")
            # The same script with the checksum of this small file in the pinned one's place.
            fleet, scripts = tmp / "fleet/coord", tmp / "scripts"
            fleet.mkdir(parents=True)
            scripts.mkdir()
            sha = hashlib.sha256(body).hexdigest()
            (fleet / "install-ffmpeg.sh").write_text(script.replace(pinned.group(2), sha))
            (cache / f"{sha}-{pinned.group(1)}").write_bytes(body)
            (scripts / "cached-download.sh").write_bytes((ROOT / "scripts/cached-download.sh").read_bytes())
            for path in (bin_ / "curl", bin_ / "uname", scripts / "cached-download.sh"):
                path.chmod(0o755)
            env = dict(os.environ, PATH=f"{bin_}:{os.environ['PATH']}", CACHED_DOWNLOAD_DIR=str(cache))
            result = subprocess.run(["bash", str(fleet / "install-ffmpeg.sh"), str(tmp / "out")], env=env,
                                    capture_output=True, text=True)
            self.assertEqual((result.returncode, result.stdout), (0, f"{tmp / 'out'}\n"), result.stderr)
            self.assertTrue(os.access(tmp / "out/ffmpeg", os.X_OK))

    def test_install_ffmpeg_refuses_a_download_that_does_not_match_its_checksum(self):
        script = ROOT / "fleet/coord/install-ffmpeg.sh"
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            # A download that is a working ffmpeg with an H.264 decoder, but not the pinned one.
            fake = tmp / "fake-ffmpeg"
            fake.write_text("#!/bin/sh\necho ' V....D h264                 H.264'\n")
            bin_ = tmp / "bin"
            bin_.mkdir()
            (bin_ / "curl").write_text('#!/bin/sh\nwhile [ "$1" != -o ]; do shift; done\n'
                                       f'gzip -c {fake} > "$2"\n')
            (bin_ / "uname").write_text("#!/bin/sh\necho \"$FAKE_ARCH\"\n")
            for name in ("curl", "uname"):
                (bin_ / name).chmod(0o755)
            for arch in ("x86_64", "aarch64", "riscv64"):
                with self.subTest(arch=arch):
                    out = tmp / arch
                    env = dict(os.environ, PATH=f"{bin_}:{os.environ['PATH']}", FAKE_ARCH=arch)
                    env.pop("CACHED_DOWNLOAD_DIR", None)
                    result = subprocess.run(["bash", str(script), str(out)], env=env, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 1, result)
                    self.assertIn("no pinned ffmpeg" if arch == "riscv64" else "does not have sha256", result.stderr)
                    self.assertFalse((out / "ffmpeg").exists())
                    self.assertEqual(result.stdout, "")

    @staticmethod
    def script(body, name):
        """The shell of a job's step."""
        step = body.split(f"      - name: {name}\n", 1)[1].split("\n      - ", 1)[0]
        return textwrap.dedent(step.split("        run: |\n", 1)[1])

    def test_a_viewer_that_failed_before_its_probes_is_not_reported_as_a_failing_tile(self):
        # Run 50508982648 (#2606): the IPv6 viewer's setup failed, the issue said "IPv6 viewer:
        # failure" and named the job summary for the tiles, and the step that writes it died in jq.
        viewer = OneTurnTests.jobs("fleet-viewer-smoke.yml")
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            gh = tmp / "gh"
            gh.write_text('#!/bin/sh\nif [ "$2" = list ]; then echo 7; elif [ "$2" = comment ]; then printf %s "$5" > "$BODY"; fi\n')
            gh.chmod(0o755)
            for summary, said in (("", True), ('{"family":"v6"}', False)):
                env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", BODY=str(tmp / "body"), RUN_URL="u", SHA="s", EVENT="push",
                           WORKFLOW="w", IPV4="success", IPV6="failure", IPV4_SUMMARY="{}", IPV6_SUMMARY=summary)
                subprocess.run(["bash", "-c", self.script(viewer["report"], "Open or update the fleet-viewer-smoke issue")],
                               env=env, check=True, capture_output=True)
                lines = (tmp / "body").read_text().splitlines()
                self.assertIn("- IPv4-only viewer: success", lines)
                line = next(l for l in lines if l.startswith("- IPv6 viewer: failure"))
                self.assertEqual("it failed before its probes were done" in line, said, line)
            for job in ("ipv4", "ipv6"):
                out = tmp / f"{job}.md"
                env = dict(os.environ, RUNNER_TEMP=str(tmp), GITHUB_STEP_SUMMARY=str(out))
                result = subprocess.run(["bash", "-e", "-c", self.script(viewer[job], "Failing tiles to the job summary")],
                                        env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("no tile was checked", out.read_text())

    def test_a_dispatched_run_hands_its_first_sighting_only_to_the_same_generation(self):
        # Codex on #1949: a run dispatched for generation N that finds N+1 live must not give N+1
        # generation N's first sighting, or N+1 starts with N's spent two hours.
        again = WORKFLOW.split("\n  again:\n", 1)[1]
        self.assertIn("SINCE: ${{ inputs.generation == needs.status.outputs.generation && inputs.since || '' }}", again)
        self.assertNotIn("SINCE: ${{ inputs.since }}", again)

    def test_the_gates_smoke_waits_at_most_five_minutes_for_tiles(self):
        # Generation 21 (2026-11-18): no agent, so no tile ever ran and each family waited the
        # smoke's full 600 s, 20 of the 27 minutes of smoke. In 120 healthy family runs from
        # 2026-11-13 to 2026-11-18 the whole smoke, the wait included, took at most 290.3 s.
        smoke = CHECK.split("\n  smoke:\n", 1)[1].split("\n  decide:\n", 1)[0]
        self.assertIn("\n      settle_seconds: ${{ needs.placement.outputs.ready == 'true' && 300 || 600 }}\n", smoke)
        viewer = (ROOT / ".github/workflows/fleet-viewer-smoke.yml").read_text()
        call = viewer.split("  workflow_call:\n", 1)[1].split("\n  schedule:", 1)[0]
        self.assertIn("      settle_seconds:\n        type: number\n        default: 600\n", call)
        for job in ("ipv4", "ipv6"):
            body = viewer.split(f"\n  {job}:\n", 1)[1].split("\n  ipv6:\n" if job == "ipv4" else "\n  report:\n", 1)[0]
            self.assertIn("SETTLE_SECONDS: ${{ inputs.settle_seconds || 600 }}", body)
            self.assertIn('--settle-seconds "$SETTLE_SECONDS"', body)

    def test_the_status_run_is_cheap(self):
        # It runs every 5 minutes and mostly finds the live generation verified: a GitHub-hosted
        # runner, a short limit, and a checkout of the files it runs.
        status = WORKFLOW.split("\n  status:\n", 1)[1].split("\n  check:\n", 1)[0]
        self.assertIn("runs-on: ubuntu-24.04", status)
        self.assertIn("timeout-minutes: 5", status)
        self.assertIn("sparse-checkout-cone-mode: false", status)

    def test_a_sparse_checkout_holds_every_file_its_script_needs(self):
        # The script runs from a directory holding only what the workflow checked out.
        found = 0
        for text in (WORKFLOW, CHECK):
            for block in re.findall(r"sparse-checkout: \|\n((?: {12}\S+\n)+)", text):
                files = block.split()
                script = next(f for f in files if not f.endswith("lambda_call.py"))
                with self.subTest(script=script), tempfile.TemporaryDirectory() as tmp:
                    for name in files:
                        shutil.copy(HERE.parents[1] / name, tmp)
                    done = subprocess.run([sys.executable, "-B", os.path.join(tmp, os.path.basename(script)), "--help"],
                                          capture_output=True, text=True)
                    self.assertEqual(done.returncode, 0, done.stderr)
                found += 1
        self.assertEqual(found, len(re.findall(r"sparse-checkout:", WORKFLOW + CHECK)))


class OneTurnTests(unittest.TestCase):
    """The gate's run against the staging queue: every job of fleet-release-gate.yml and of the
    workflows it calls, in the order their `needs` give, with the concurrency group each one runs
    under, next to a coordinator deploy that waits in the group and whose smoke replaces a tile's
    instance as soon as it gets its turn. The decision is release_gate.py's own."""

    GROUP = "fleet-viewer-smoke"
    HOST, TILE, REPLACED = "i-0example0host00a", "i-0example0tile00a", "i-0example0tile00b"

    def setUp(self):
        patcher = mock.patch.dict(os.environ, {"RELEASE_GATE": release_gate.FUNCTION}, clear=False)
        patcher.start()
        self.addCleanup(patcher.stop)

    @staticmethod
    def jobs(name):
        body = (WORKFLOWS / name).read_text().split("\njobs:\n", 1)[1]
        return {m.group(1): m.group(2)
                for m in re.finditer(r"(?ms)^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)", body)}

    @staticmethod
    def group(body, inputs):
        """The concurrency group a job asks for, or None."""
        found = re.search(r"(?m)^    concurrency:\n      group: (.+)$", body)
        if not found:
            return None
        value = found.group(1)
        choice = re.fullmatch(r"\$\{\{ inputs\.(\w+) && format\('([^']+)', github\.run_id\) \|\| '([^']+)' \}\}", value)
        if choice:
            return choice.group(2).format(1) if inputs.get(choice.group(1)) == "true" else choice.group(3)
        assert "${{" not in value, value
        return value

    def leaves(self, name, inputs=None, held=(), path=()):
        """Every job that runs on a runner: its path of job names, and every (job path, group)
        that is held while it runs."""
        jobs, done, out = self.jobs(name), set(), []
        while len(done) < len(jobs):
            ready = []
            for key, body in jobs.items():
                needs = re.search(r"(?m)^    needs: \[?([^\]\n]+)\]?$", body)
                if key not in done and all(n.strip() in done for n in (needs.group(1).split(",") if needs else [])):
                    ready.append(key)
            self.assertTrue(ready, f"{name}: a job needs itself")
            for key in ready:
                done.add(key)
                body, here = jobs[key], (*path, key)
                group = self.group(body, inputs or {})
                holds = (*held, *([(here, group)] if group else []))
                called = re.search(r"(?m)^    uses: \./\.github/workflows/(\S+)$", body)
                if not called:
                    out.append((here, holds))
                    continue
                given = re.search(r"(?m)^    with:\n((?:      .*\n?)+)", body)
                given = dict(re.findall(r"(?m)^      (\w+): (.+)$", given.group(1))) if given else {}
                out += self.leaves(called.group(1), given, holds, here)
        return out

    def run_gate(self, waiting=True, replaced_before=None):
        """The gate's verdict. `waiting`: a deploy waits in the group from the start. A tile is
        replaced when that deploy gets its turn, or just before the job `replaced_before` starts
        (a Spot interruption, which waits for nobody)."""
        world = {"tile": self.TILE}
        digest = GateTests.digest

        def status():
            return {"generation": 38, "build_id": "fcvm-fleet-image-factory:example-build", "verified": False,
                    "placement": {"current": True, "settled": True, "release_hosts": [self.HOST],
                                  "release_tiles": [world["tile"]], "changed_kinds": ["host", "tile"],
                                  "digest": hashlib.sha256(world["tile"].encode()).hexdigest()}}

        def viewer(family):
            entry = {"tile": "x", "ok": True, "verdict": "pass"}
            entries = [{**entry, "mode": m, "hosts": [digest(self.HOST)], "instances": []} for m in release_gate.MODES]
            entries.append({**entry, "mode": "wall", "hosts": [], "instances": [digest(world["tile"])]})
            return json.dumps({"family": family, "modes": release_gate.MODES, "probes": len(entries), "failed": 0,
                               "attribution": entries})

        turn, statuses, summaries = None, {}, {}
        for path, holds in self.leaves("fleet-release-gate.yml"):
            job = path[-1]
            if job in ("promote", "again", "image-request", "report", "awake"):
                continue
            holders = [owner for owner, group in holds if group == self.GROUP]
            self.assertLessEqual(len(holders), 1, f"{'/'.join(path)} waits for the group its own caller holds")
            holder = holders[0] if holders else None
            if waiting and (holder is None or holder != turn) and statuses:
                world["tile"], waiting = self.REPLACED, False
            turn = holder
            if job == replaced_before:
                world["tile"] = self.REPLACED
            if job in ("status", "placement"):
                statuses[job] = release_gate.redact(status())
            elif job in ("ipv4", "ipv6"):
                summaries[job] = viewer("v" + job[-1])
            else:
                self.assertEqual(job, "decide")
                file = "fleet-release-check.yml" if len(path) > 1 else "fleet-release-gate.yml"
                before = re.search(r"BEFORE: \$\{\{ needs\.(\w+)\.outputs\.status \}\}", self.jobs(file)["decide"]).group(1)
                gate = Lambda(status(), {"status": "verified"})
                with redirect_stdout(io.StringIO()) as said:
                    release_gate.main(["decide", "--before", json.dumps(statuses[before]),
                                       "--v4", summaries["ipv4"], "--v6", summaries["ipv6"]], run=gate)
                verdict = "verified" if [p["action"] for p in gate.payloads] == ["status", "verify"] else "none"
                return verdict, said.getvalue()
        self.fail("the gate never decided")

    def test_a_deploy_that_waits_in_the_staging_queue_does_not_cost_the_release_its_verdict(self):
        # Generation 38, 2026-12-20: runs 50588278384 and 50589140656 passed all 39 probes of each
        # family and decided nothing, because each viewer queued for its own turn and a
        # coordinator deploy's smoke relaunched a tile between them.
        verdict, said = self.run_gate()
        self.assertEqual(verdict, "verified", said)

    def test_a_placement_that_changes_during_the_check_still_decides_nothing(self):
        # Holding the queue keeps the staging jobs out, not a Spot interruption: a tile replaced
        # between the placement and the first viewer, between the halves, or before the decision.
        self.assertEqual(self.run_gate(waiting=False)[0], "verified")
        for job in ("ipv6", "ipv4", "decide"):
            with self.subTest(replaced_before=job):
                verdict, said = self.run_gate(waiting=False, replaced_before=job)
                self.assertEqual(verdict, "none")
                self.assertIn("release_gate: no verdict: ", said)

    def test_every_staging_job_outside_the_gate_takes_the_queues_group(self):
        # Codex on #1949: a smoke in its own group runs beside a deploy, daily or manual smoke,
        # whose tile relaunches move the placement and whose returned Minecraft borrows reset
        # servers under the gate's probes. Only the release check, whose caller holds the group,
        # may tell the viewers not to take it.
        viewer = self.jobs("fleet-viewer-smoke.yml")
        for job in ("ipv4", "ipv6"):
            self.assertEqual(self.group(viewer[job], {}), self.GROUP)
            self.assertNotEqual(self.group(viewer[job], {"group_held": "true"}), self.GROUP)
        saying = sorted(p.name for p in WORKFLOWS.glob("*.yml") if re.search(r"(?m)^      group_held: ", p.read_text()))
        self.assertEqual(saying, ["fleet-release-check.yml"])
        callers = sorted(p.name for p in WORKFLOWS.glob("*.yml")
                         if "uses: ./.github/workflows/fleet-release-check.yml" in p.read_text())
        self.assertEqual(callers, ["fleet-release-gate.yml"])
        self.assertIn("\non:\n  workflow_call:\n", CHECK)
        self.assertNotIn("workflow_dispatch:", CHECK)
        block = (r"(?m)^    concurrency:\n      group: fleet-viewer-smoke\n      cancel-in-progress: false\n"
                 r"(?:      #.*\n)*      queue: max$")
        self.assertRegex(self.jobs("fleet-release-gate.yml")["check"], block)


class SleepingStagingTests(unittest.TestCase):
    """The gate's runs over twelve hours against a staging fleet that is asleep at first: a
    scheduled run every 9 minutes and the runs the again job starts. Each job starts as the
    workflows' own `if` lines say, with their release_gate.py commands. A check is a viewer for 5
    minutes: it wakes the fleet, which sleeps 10 minutes after it. Its IPv6 viewer first waits for a
    runner (`runner` seconds in play)."""

    START, SCHEDULE, SMOKE, IDLE = 1_800_000_000, 540, 300, 600

    class Blank(dict):
        def __missing__(self, key):
            return ""

    @staticmethod
    def starts(workflow, job, needs, inputs):
        body = workflow.split(f"\n  {job}:\n", 1)[1]
        text = " ".join(re.search(r"(?m)^    if: (?:>-\n)?((?:.+\n)(?:      .+\n)*)", body).group(1).split())
        text = re.sub(r"^\$\{\{ | \}\}$", "", text)
        text = text.replace("&&", " and ").replace("||", " or ").replace("!cancelled()", "True")
        text = re.sub(r"needs\.(\w+)\.outputs\.(\w+)", r"needs['\1']['\2']", text)
        text = re.sub(r"needs\.(\w+)\.result", r"needs['\1']['result']", text)
        text = re.sub(r"inputs\.(\w+)", r"inputs['\1']", text)
        return bool(eval(text, {"__builtins__": {}}, {"needs": needs, "inputs": inputs, "True": True}))

    @staticmethod
    def command(workflow, name, **values):
        line = re.search(rf"(?m)^        run: python3 -B fleet/ami/release_gate\.py ({name}.*)$", workflow).group(1)
        return [values[w.strip('"$')] if w.startswith('"$') else w for w in line.split()]

    @staticmethod
    def viewer(stage):
        """The IPv6 viewer's job as `gh run view` lists it: queued, in its setup, or in its smoke."""
        steps = [("Set up job", "in_progress" if stage == "setup" else "completed"),
                 ("Every mode over IPv6, take-over", "pending" if stage == "setup" else "in_progress")]
        return {"name": "Release check / Staging smoke / IPv6 viewer", "status": "queued" if stage == "queued" else "in_progress",
                "steps": [] if stage == "queued" else [{"name": n, "status": s} for n, s in steps]}

    @staticmethod
    def reads_agents(needs):
        step = CHECK.split("      - name: Registered agents\n", 1)[1].split("\n      - ", 1)[0]
        found = re.search(r"(?m)^        if: needs\.placement\.outputs\.(\w+) == '(\w+)'$", step)
        return needs["placement"][found.group(1)] == found.group(2) if found else True

    @staticmethod
    def may_join_asleep(placement):
        """Whether the check's viewers join a sleeping fleet, by the input the check gives its smoke."""
        viewer = (WORKFLOWS / "fleet-viewer-smoke.yml").read_text()
        smoke = CHECK.split("\n  smoke:\n", 1)[1].split("\n  decide:\n", 1)[0]
        given = re.search(r"(?m)^      wakes: \$\{\{ needs\.placement\.outputs\.asleep == 'true' \}\}$", smoke)
        looks = viewer.count('unless=; [ "$WAKES" = false ] && unless=--unless-asleep')
        return not (given and looks == 2) or placement["placement"]["asleep"] == "true"

    def play(self, comes_up=True, decides=True, displaced=lambda n, inputs: False, visit=None, waits=(), hours=12, runner=0, setup=0,
             idle=0, unjoined=0):
        """(minute verified or None, minutes of the wakes, (from, to) minutes each check kept the
        fleet up, minutes of the failed runs). `displaced`: whether a scheduled run takes the
        place of the nth run the gate starts. `visit`: the minute somebody opens staging, from which
        on it comes up. `waits`: how many seconds each check waits for the staging queue. `runner`:
        how many seconds each check's IPv6 viewer waits for its self-hosted runner, and `setup`:
        how many more its checkout and ffmpeg take before it joins staging. `idle`: how long the
        first ready fleet had been without a viewer when its placement was read, and `unjoined`:
        how many of keep-awake's first joins fail. Wakes by a run that was not started for one are
        in self.unbudgeted."""
        gate = GateTests()
        gate.setUp()
        self.addCleanup(gate.doCleanups)
        clock, up_until, runner_at, listed, queue = [0], [-1], [0], [], []
        wakes, spans, failed, tick, started, waits = [], [], [], 0, 0, list(waits)
        self.unbudgeted, missed = [], [unjoined]
        stamp = lambda t: GateTests.Gh.stamp(self.START + t)

        def run(argv, **_):
            if argv[0] == "aws":
                hosts = {} if clock[0] < up_until[0] else {"release_hosts": [], "release_tiles": []}
                return Lambda(gate.status(placement=hosts))(argv)
            if argv[:3] == ["gh", "run", "list"]:
                want = argv[argv.index("--status") + 1] if "--status" in argv else None
                rows = [r for r in reversed(listed) if want is None or r["updatedAt"] and want in ("completed", r["conclusion"])]
                rows = [r for r in rows if r["event"] == "workflow_dispatch" or "--event" not in argv]
                return mock.Mock(returncode=0, stdout=json.dumps(rows[:int(argv[argv.index("--limit") + 1])]))
            if argv[:3] == ["gh", "run", "view"]:
                viewer = self.viewer("queued" if clock[0] < runner_at[0] else
                                     "setup" if clock[0] < runner_at[0] + setup else "smoke")
                current = int(argv[3]) == len(listed) - 1
                return mock.Mock(returncode=0, stdout=json.dumps({"jobs": [viewer] if current else listed[int(argv[3])]["jobs"]}))
            if "--agents" in argv:
                if missed[0]:
                    missed[0] -= 1
                    return mock.Mock(returncode=1, stdout="", stderr="")
                if clock[0] >= up_until[0]:
                    if "--unless-asleep" in argv:
                        return mock.Mock(returncode=0, stdout='{"asleep": true}\n', stderr="")
                    self.unbudgeted.append(clock[0] // 60)
                up_until[0] = clock[0] + self.IDLE
                return mock.Mock(returncode=0, stdout="", stderr="")
            assert argv[:3] == ["gh", "workflow", "run"], argv
            queue.append(self.Blank(a.split("=", 1) for a in argv if "=" in a))
            return mock.Mock(returncode=0, stdout="", stderr="")

        def new(inputs, **more):
            title = "Fleet image release gate"
            if inputs:
                title += f": generation {inputs['generation']} since {inputs['since']}"
                title += f" wake {inputs['wake']}" if inputs["wake"] else ""
            listed.append({"databaseId": len(listed), "displayTitle": title, "createdAt": stamp(clock[0]), "jobs": [],
                           "event": "workflow_dispatch" if inputs else "schedule", "updatedAt": "", "conclusion": "", **more})
            return listed[-1]

        with mock.patch.object(release_gate.time, "time", lambda: self.START + clock[0]), \
                mock.patch.object(release_gate.time, "sleep", lambda s: clock.__setitem__(0, clock[0] + s)):
            while clock[0] < hours * 3600:
                if queue:
                    started += 1
                    if displaced(started, queue[0]):
                        new(queue.pop(0), updatedAt=stamp(clock[0]), conclusion="cancelled")
                else:
                    clock[0] = max(clock[0], tick)
                while tick <= clock[0]:
                    tick += self.SCHEDULE
                if visit is not None and clock[0] >= visit * 60:
                    comes_up, up_until[0], visit = True, clock[0] + self.IDLE, None
                inputs = queue.pop(0) if queue else self.Blank()
                row = new(inputs)
                needs = {"status": self.Blank(gate.outputs_of(self.command(WORKFLOW, "status"), run), result="success"),
                         "check": self.Blank(result="skipped")}
                clock[0] += 20
                if self.starts(WORKFLOW, "check", needs, inputs):
                    clock[0] += waits.pop(0) if waits else 0
                    given = self.command(CHECK, "status", WAKE=inputs["wake"], GENERATION=inputs["generation"])
                    placement = {"placement": self.Blank(gate.outputs_of(given, run))}
                    begun, bound = clock[0], placement["placement"]["ready"] == "true"
                    if bound and idle:
                        up_until[0], idle = clock[0] + self.IDLE - idle, 0
                    # The agent reader joins as a viewer too.
                    viewers = [self.starts(CHECK, "smoke", placement, inputs), self.reads_agents(placement)]
                    if viewers[0]:
                        runner_at[0] = clock[0] + runner
                        if "\n  awake:\n" in CHECK and self.starts(CHECK, "awake", placement, inputs):
                            with mock.patch.dict(os.environ, {"GITHUB_RUN_ID": str(row["databaseId"])}):
                                gate.outputs_of(self.command(CHECK, "keep-awake"), run)
                        clock[0] = max(clock[0], runner_at[0] + setup)
                    # A fleet the smoke has to wake serves it from other machines than the placement's.
                    asleep = clock[0] >= up_until[0]
                    if asleep:
                        viewers[0] = viewers[0] and self.may_join_asleep(placement)
                        viewers[1] = viewers[1] and "stage-smoke.py --agents --unless-asleep" not in CHECK
                    if any(viewers) and asleep:
                        wakes.append(clock[0] // 60)
                        if not (viewers[0] and inputs["wake"]):
                            self.unbudgeted.append(clock[0] // 60)
                    if viewers[0]:
                        if decides and bound and not asleep:
                            return clock[0] // 60, wakes, spans, failed
                        clock[0] += self.SMOKE
                        if comes_up:
                            up_until[0] = clock[0] + self.IDLE
                            spans.append((begun // 60, up_until[0] // 60))
                    row["jobs"].append({"name": "Release check / Verify or roll back", "conclusion": "success",
                                        "completedAt": stamp(clock[0]), "steps": []})
                    needs["check"] = self.Blank(result="success", verdict="none")
                row["conclusion"] = "success"
                if self.starts(WORKFLOW, "again", needs, inputs):
                    asleep = needs["status"]["asleep"] == "true" and needs["check"]["result"] == "skipped"
                    since = inputs["since"] if inputs["generation"] == needs["status"]["generation"] else ""
                    argv = self.command(WORKFLOW, "again", GENERATION=needs["status"]["generation"], SINCE=since,
                                        ASLEEP="true" if asleep else "false")
                    if gate.outputs_of(argv, run).get("gave_up"):
                        failed.append(clock[0] // 60)
                        row["conclusion"] = "failure"
                        row["jobs"].append({"name": "Look again soon", "conclusion": "failure", "completedAt": stamp(clock[0]),
                                            "steps": [{"name": release_gate.GAVE_UP, "conclusion": "failure"}]})
                row["updatedAt"] = stamp(clock[0])
        return None, wakes, spans, failed

    def test_a_release_that_finds_staging_asleep_is_woken_and_checked(self):
        # Generation 40, 2026-12-20: released while staging slept. Every run read "no live host
        # runs the release's host image", skipped the check and started nothing.
        verified, wakes, _, failed = self.play()
        self.assertIsNotNone(verified, "twelve hours without a check")
        self.assertLess(verified, 15)
        self.assertEqual((len(wakes), failed), (1, []))

    def test_a_fleet_does_not_fall_asleep_while_the_ipv6_viewer_waits_for_its_runner(self):
        # Run 50589140656 (#2827): the fleet slept between the placement read and the IPv6 viewer,
        # whose smoke then woke other machines. A self-hosted runner took 10.9 to 18.2 minutes to
        # start (fleet-viewer-smoke.yml), longer than the fleet stays up, so with no idle runner
        # every check of a release ends that way.
        verified, wakes, _, failed = self.play(runner=1092)
        self.assertIsNotNone(verified, "twelve hours without a verdict")
        self.assertEqual((self.unbudgeted, len(wakes), failed), ([], 1, []))

    def test_a_fleet_does_not_fall_asleep_while_the_ipv6_viewer_sets_up(self):
        # The viewer joins only after its checkout and its ffmpeg, whose download may take 250 s. The
        # last join before a runner that starts after 950 s is 230 s old by then.
        verified, wakes, _, failed = self.play(runner=950, setup=400)
        self.assertIsNotNone(verified, "twelve hours without a verdict")
        self.assertEqual((self.unbudgeted, len(wakes), failed), ([], 1, []))
        smoke = (WORKFLOWS / "fleet-viewer-smoke.yml").read_text().split("\n  ipv6:\n", 1)[1]
        self.assertIn(f"      - name: {release_gate.IPV6_SMOKE_STEP}\n", smoke)

    def test_no_join_of_a_check_wakes_a_fleet_that_fell_asleep_after_its_placement_was_read(self):
        # #2902: the last viewer left 9 minutes before the placement was read and keep-awake's first
        # joins fail, so the fleet sleeps before one succeeds. Every later join of the check, which was
        # not started to wake it, finds it asleep: keep-awake's own, both viewers' and the agent reader's.
        # 12 failures last until keep-awake gives up, so only the viewers and the reader are left to look.
        for unjoined in (2, 12):
            with self.subTest(unjoined=unjoined):
                verified, wakes, _, failed = self.play(runner=1092, idle=540, unjoined=unjoined, hours=3)
                self.assertEqual((self.unbudgeted, failed), ([], []))
                self.assertIsNotNone(verified)
                # Each wake is a run's that was started for it, within the generation's bounds.
                self.assertLessEqual(len(wakes), release_gate.WAKE_TRIES)

    def test_keep_awake_stops_at_a_sleeping_fleet(self):
        calls = []

        def run(argv, **_):
            if argv[:3] == ["gh", "run", "view"]:
                return mock.Mock(returncode=0, stdout=json.dumps({"jobs": [self.viewer("queued")]}))
            calls.append(argv[-2:])
            # However the line is spaced, and among the smoke's other lines.
            return mock.Mock(returncode=0, stdout='["x"]\nnot json\n{"asleep":true}\n', stderr="")

        with mock.patch.object(release_gate.time, "sleep", lambda s: self.fail("it goes on")), \
                mock.patch.dict(os.environ, {"GITHUB_RUN_ID": "1"}), redirect_stdout(io.StringIO()) as said:
            self.assertEqual(release_gate.main(["keep-awake"], run=run), 0)
        self.assertEqual(calls, [["--agents", "--unless-asleep"]])
        self.assertIn("::warning::", said.getvalue())

    def test_only_a_check_started_to_wake_the_fleet_sends_viewers_that_do(self):
        placement = CHECK.split("\n  placement:\n", 1)[1].split("\n  awake:\n", 1)[0]
        self.assertIn("      asleep: ${{ steps.gate.outputs.asleep }}\n", placement)
        viewer = (WORKFLOWS / "fleet-viewer-smoke.yml").read_text()
        # A deploy's and the daily smoke wake it: the input is true or, on the schedule, unset.
        self.assertIn("      wakes:\n        type: boolean\n        default: true\n", viewer)
        for job in viewer.split("\n  ipv4:\n", 1)[1].split("\n  report:\n", 1)[0].split("\n  ipv6:\n"):
            self.assertIn("          WAKES: ${{ inputs.wakes }}\n", job)
            self.assertRegex(job, r'unless=; \[ "\$WAKES" = false \] && unless=--unless-asleep\n +python3 .*stage-smoke\.py .*\$unless')

    def test_a_fleet_that_can_have_fallen_asleep_is_not_joined(self):
        # Only a run started for it wakes the fleet, within may_wake's bounds. Joins that fail for as
        # long as the fleet stays up without a viewer leave one that may sleep.
        core = (ROOT / "fleet/core/src/state.rs").read_text()
        self.assertIn(f"idle_scale_down_secs: {release_gate.FLEET_IDLE},", core)
        for good, hangs in ((0, False), (2, False), (2, True)):
            joins, clock = [], [0]

            def run(argv, **kwargs):
                if argv[:3] == ["gh", "run", "view"]:
                    return mock.Mock(returncode=0, stdout=json.dumps({"jobs": [self.viewer("queued")]}))
                joins.append(clock[0])
                if len(joins) <= good:
                    return mock.Mock(returncode=0, stdout="", stderr="")
                if hangs:
                    clock[0] += kwargs["timeout"]
                    raise subprocess.TimeoutExpired(argv, kwargs["timeout"])
                return mock.Mock(returncode=1, stdout="", stderr="")

            with self.subTest(good=good, hangs=hangs), mock.patch.object(release_gate.time, "time", lambda: clock[0]), \
                    mock.patch.object(release_gate.time, "sleep", lambda s: clock.__setitem__(0, clock[0] + s)), \
                    mock.patch.dict(os.environ, {"GITHUB_RUN_ID": "1"}), redirect_stdout(io.StringIO()) as said:
                self.assertEqual(release_gate.main(["keep-awake"], run=run), 0)
                last = joins[good - 1] if good else 0
                self.assertGreater(len(joins), good)
                self.assertLess(joins[-1], last + 600)
                self.assertLessEqual(clock[0], last + 600 + release_gate.KEEP_AWAKE_LOOK)
                self.assertIn("::warning::", said.getvalue())

    def test_a_runner_that_never_starts_does_not_keep_the_fleet_up(self):
        joined, looks, clock = [], [], [0]

        def run(argv, **_):
            if argv[:3] == ["gh", "run", "view"]:
                looks.append(clock[0])
                return mock.Mock(returncode=0, stdout=json.dumps({"jobs": [self.viewer("queued")]}))
            joined.append(clock[0])
            return mock.Mock(returncode=0, stdout="", stderr="")

        with mock.patch.object(release_gate.time, "time", lambda: clock[0]), \
                mock.patch.object(release_gate.time, "sleep", lambda s: clock.__setitem__(0, clock[0] + s)), \
                mock.patch.dict(os.environ, {"GITHUB_RUN_ID": "1"}), redirect_stdout(io.StringIO()) as said:
            self.assertEqual(release_gate.main(["keep-awake"], run=run), 0)
        self.assertEqual((joined[0], clock[0]), (0, release_gate.KEEP_AWAKE_SECONDS))
        self.assertIn("::warning::", said.getvalue())
        # Closer together than the 10 minutes, so the fleet has a viewer in each of them.
        self.assertLess(max(b - a for a, b in zip(joined, joined[1:])), 600)
        # Each look spends the job token's hourly requests: one a minute at most.
        self.assertLessEqual(len(looks), release_gate.KEEP_AWAKE_SECONDS // 60)

    def test_a_join_or_a_look_that_fails_is_made_again(self):
        answers, clock = [], [0]

        def run(argv, **_):
            answers.append("--agents" in argv)
            if answers.count(True) == 0 or answers.count(True) == 1 and answers[-1]:
                return mock.Mock(returncode=1, stdout="", stderr="example detail")
            viewer = self.viewer("smoke" if answers.count(True) == 2 else "queued")
            return mock.Mock(returncode=0, stderr="", stdout=json.dumps({"jobs": [viewer]}))

        with mock.patch.object(release_gate.time, "time", lambda: clock[0]), \
                mock.patch.object(release_gate.time, "sleep", lambda s: clock.__setitem__(0, clock[0] + s)), \
                mock.patch.dict(os.environ, {"GITHUB_RUN_ID": "1"}), redirect_stdout(io.StringIO()) as said:
            self.assertEqual(release_gate.main(["keep-awake"], run=run), 0)
        # look (fails), join (fails), look, join, look: started
        self.assertEqual(answers, [False, True, False, True, False])
        self.assertNotIn("example detail", said.getvalue())

    def test_a_fleet_that_does_not_come_up_is_woken_three_times_and_reported_once(self):
        verified, wakes, _, failed = self.play(comes_up=False)
        self.assertEqual((verified, len(wakes), len(failed)), (None, 3, 1))

    def test_the_report_is_made_when_a_scheduled_run_takes_the_place_of_the_gates_own(self):
        # CodeRabbit on #2869: the run after the last wake waits in the workflow's group, where the
        # next scheduled run replaces it.
        after_wakes = lambda n, inputs: n > 4 and not inputs["wake"]
        for name, shown in (("the last look", after_wakes), ("every look", lambda n, inputs: not inputs["wake"])):
            for up in (False, True):
                with self.subTest(displaced=name, comes_up=up):
                    verified, wakes, _, failed = self.play(comes_up=up, decides=False, displaced=shown)
                    self.assertEqual((verified, len(failed)), (None, 1))
                    self.assertLessEqual(len(wakes), 3)

    def test_checks_that_decide_nothing_do_not_keep_a_woken_fleet_up(self):
        # The schedule's runs come closer together than the fleet's 10 idle minutes: once the two
        # hours after the first wake are over, a check in each of them would keep it up for ever.
        verified, wakes, spans, failed = self.play(decides=False)
        self.assertEqual((verified, len(wakes), len(failed)), (None, 1, 1))
        self.assertLess(max(end for _, end in spans) - wakes[0], 160)

    def test_a_check_that_may_not_wake_the_fleet_sends_it_no_viewer(self):
        # The fleet falls asleep while the second check waits for the staging queue. That check was
        # not started to wake it, and the reader of the registered agents is a viewer as well.
        verified, wakes, _, failed = self.play(waits=(0, 900))
        self.assertEqual((self.unbudgeted, len(wakes), failed), ([], 2, []))
        self.assertIsNotNone(verified)
        # The second wake gets its turn only after the 90 minutes, and is not taken.
        _, wakes, _, failed = self.play(comes_up=False, waits=(0, 6000))
        self.assertEqual((self.unbudgeted, len(wakes), len(failed)), ([], 1, 1))

    def test_a_visit_after_the_last_wake_gets_a_check_and_the_fleet_sleeps_again(self):
        # CodeRabbit on #2869: the wakes can be used up long before the two hours.
        self.assertIsNotNone(self.play(comes_up=False, visit=40)[0])
        _, wakes, spans, failed = self.play(comes_up=False, decides=False, visit=40)
        self.assertEqual((len(wakes), len(failed), len(spans)), (3, 1, 1))
        self.assertLess(spans[0][1], 70)

    def test_the_step_that_reports_carries_the_name_the_history_is_read_for(self):
        again = WORKFLOW.split("\n  again:\n", 1)[1]
        self.assertIn(f"      - name: {release_gate.GAVE_UP}\n        if: steps.again.outputs.gave_up != ''\n", again)
        self.assertIn("      - id: again\n", again)
        self.assertRegex(again, r"echo \"::error::release_gate: \$REASON\"\n +exit 1\n")


if __name__ == "__main__":
    unittest.main()
