#!/usr/bin/env python3
"""Offline broker/SSM failure tests. No AWS SDK, credentials or paid instances."""
import hashlib
import concurrent.futures
import contextlib
import copy
import errno
import importlib.util
import io
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import tarfile
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import patch


HERE = Path(__file__).resolve().parent


def botocore_error(name, *bases, **attrs):
    """A stand-in for a botocore exception class (the tests run without botocore): the driver
    matches transport errors by class name and module along the class chain."""
    return type(name, bases or (Exception,), {"__module__": "botocore.exceptions", **attrs})


BotocoreConnectionError = botocore_error("ConnectionError", response=None)
BotocoreHTTPClientError = botocore_error("HTTPClientError", response=None)


def module(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


pipeline = module("pipeline")
guest = module("pipeline_guest")
SOURCE = "1" * 40
IMAGE = "sha256:" + "2" * 64
RENDERS_RECORD = {"fcvm_commit": SOURCE, "kitesurf_commit": "9" * 40, "bundle_sha256": "a" * 64,
    "kernel_release": "7.3.3-fcvm-0123456789ab", "boot_params": "kvm-arm.mode=nested arm64.nv2",
    "hugepages": 34000}
CONFIG = {"build_id": "fleet-images:example", "source_commit": SOURCE, "capability": "c" * 64,
    "broker_arn": "arn:aws:lambda:us-west-1:111111111111:function:example:build",
    "bucket": "example-images", "final_store_bucket": "example-runtime", "final_store_region": "us-east-2",
    "region": "us-east-1", "asset_region": "us-west-1", "secret_region": "us-east-1",
    "tls_build_arn": "arn:aws:secretsmanager:us-east-1:111111111111:secret:example/build-a",
    "tls_test_arn": "arn:aws:secretsmanager:us-east-1:111111111111:secret:example/test-b",
    "document": "fcvm-fleet-ami-build"}


def phase_rows(text):
    """The executor's JSON rows other than its stage times (factoryStage, which every stage prints)."""
    return [row for row in map(json.loads, text.splitlines()) if "factoryStage" not in row]


class Broker:
    def __init__(self):
        self.lock = threading.RLock()
        self.slots = {}
        self.candidates = {}
        self.calls = []
        self.deadline = 9100
        self.input_sha = "3" * 64
        self.source = SOURCE
        self.hide_cleanup_slot = False
        self.change_cleanup_owner = False
        self.existing = False
        self.ready_after = 0
        self.status_reads = 0
        self.midwait_change = None
        self.slow_final_cleanup = False
        self.final_cleanup_had_manifest = []
        self.track = "pair"

    def invoke(self, **arguments):
        request = json.loads(arguments["Payload"])
        with self.lock:
            self.calls.append(request)
            action, slot = request["action"], request.get("slot")
            assert request["build_id"] == CONFIG["build_id"]
            assert set(request) == {"action", "build_id", "capability"} | ({"slot"} if slot else set()) | ({"command_id"} if action == "command_status" else set())
            if request.get("capability") != CONFIG["capability"]:
                return {"Payload": io.BytesIO(b'{"status":"refused","message":"invalid capability"}')}
            if action == "launch":
                assert slot not in self.slots, "a failed slot is never replaced"
                if slot.endswith("-verify"):
                    assert self.slots[slot.replace("-verify", "-build")]["state"] == "terminated"
                self.slots[slot] = {"slot": slot, "instance_id": "i-" + f"{len(self.slots) + 1:017x}",
                    "state": "running", "deadline_unix": self.deadline, "boot": 1}
                self.slots[slot]["asset_prefix"] = "builders/arn:aws:ec2:us-east-1:111111111111:instance/" + self.slots[slot]["instance_id"] + "/"
                reply = self.slots[slot].copy()
            elif action in {"stop", "start", "reboot"}:
                if action == "stop":
                    self.slots[slot]["state"] = "stopped"
                else:
                    self.slots[slot]["state"] = "running"
                    self.slots[slot]["boot"] += 1
                reply = self.slots[slot].copy()
            elif action == "seal":
                assert slot.endswith("-build") and self.slots[slot]["state"] == "stopped"
                kind = slot.split("-")[0]
                image = "ami-" + {"host": "a", "tile": "b", "renders": "c"}[kind] * 17
                self.candidates[kind] = image
                self.slots[slot]["image_state"] = "available"
                reply = {"image_id": image, "state": "available"}
            elif action == "cleanup":
                final = any(name.endswith("-verify") for name in self.slots)
                if final:
                    self.final_cleanup_had_manifest.append(any(key.endswith("manifest.json") for key in self.worker.objects))
                for value in self.slots.values():
                    value["state"] = "shutting-down" if final and self.slow_final_cleanup else "terminated"
                reply = {"cleaned": True}
            elif action == "status":
                if slot:
                    reply = self.slots[slot].copy()
                else:
                    self.status_reads += 1
                    slots = {name: value.copy() for name, value in self.slots.items()}
                    if self.existing:
                        slots["host-build"] = {"state": "running"}
                    if self.hide_cleanup_slot and slots and all(value["state"] == "terminated" for value in slots.values()):
                        slots.pop(next(iter(slots)))
                    if self.change_cleanup_owner and slots and all(value["state"] == "terminated" for value in slots.values()):
                        slots[next(iter(slots))]["instance_id"] = "i-" + "f" * 17
                    reply = {"build_id": CONFIG["build_id"], "deadline_unix": self.deadline,
                        "input_sha256": self.input_sha, "source_commit": self.source,
                        "slots": slots, "candidates": self.candidates.copy(), "ready": self.status_reads > self.ready_after}
                    if self.midwait_change and self.status_reads == 2:
                        reply.update(self.midwait_change)
            elif action == "command_status":
                response = self.worker.responses[request["command_id"]]
                reply = {"status": response["Status"], "response_code": response["ResponseCode"],
                    "standard_output": response["StandardOutputContent"]}
            else:
                raise AssertionError(action)
            return {"Payload": io.BytesIO(json.dumps(reply).encode())}


class Worker:
    def __init__(self, broker):
        self.broker = broker
        broker.worker = self
        self.commands = []
        self.objects = {}
        self.responses = {}
        self.regions = []
        self.uncertain = False
        self.fail_phase = False
        self.fail_command = None
        self.bad_proof = None
        self.viewer_asks = []
        self.bad_renderer = False
        self.stale_boots = False
        self.invalidated = 0
        self.tls = {}
        self.artifact_fault, self.closed_copies = None, 0
        self.copy_error = BotocoreHTTPClientError
        self.renders_asks = []
        self.renders_drop = ()
        self.renders_kernel = RENDERS_RECORD["kernel_release"]
        self.renders_record = dict(RENDERS_RECORD)
        # renders-boot-state's answers by mode, one per call in order (the last repeats): a dict
        # merged into the receipt, or a string sent as the raw output. A builder from Canonical's
        # image unless a test makes it a factory renders image.
        self.renders_boot = {mode: [{"reusable": False, "reasons": ["not-fcvm-kernel"]}] for mode in ("booted", "next")}
        self.renders_reset = {"store": "reset"}
        self.secret_writes = 0

    def invalidate(self):
        self.invalidated += 1

    def client(self, name, region=None):
        assert name in {"s3", "ssm", "secretsmanager"}, "the executor never mutates EC2 directly"
        self.regions.append((name, region))
        return self

    def put_object(self, **arguments):
        assert arguments["Bucket"] == CONFIG["bucket"]
        assert arguments["IfNoneMatch"] == "*"
        key = arguments["Key"]
        assert key.startswith("runs/" + hashlib.sha256(CONFIG["build_id"].encode()).hexdigest() + "/")
        assert key not in self.objects
        if key.endswith("manifest.json") and self.broker.track == "renders":
            assert set(self.broker.slots) == set(pipeline.RENDERS_SLOTS)
            assert self.broker.slots["renders-build"]["state"] == "terminated"
            assert sum("pipeline_guest.py verify-renders" in item["Parameters"]["commands"][0] for item in self.commands) == 3
        elif key.endswith("manifest.json"):
            assert set(self.broker.slots) == set(pipeline.SLOTS)
            assert all(self.broker.slots[kind + "-build"]["state"] == "terminated" for kind in ("host", "tile"))
            assert sum("pipeline_guest.py verify " in item["Parameters"]["commands"][0] for item in self.commands) == 6
        self.objects[key] = arguments["Body"]
        return {}

    def generate_presigned_url(self, operation, **arguments):
        assert operation == "get_object" and 0 < arguments["ExpiresIn"] <= 3600
        return "https://example.invalid/archive"

    def copy_object(self, **arguments):
        assert arguments["Bucket"] == CONFIG["bucket"]
        assert arguments["CopySource"]["Key"].startswith("builders/arn:aws:ec2:")
        assert arguments["Key"].startswith("runs/")
        version = arguments["CopySource"]["VersionId"]
        assert version and version != "null"
        if self.closed_copies:
            self.closed_copies -= 1
            raise self.copy_error("no answer to the copy")
        if self.artifact_fault == "uncertain-copy":
            raise TimeoutError("copy delivery unknown")
        if self.artifact_fault == "different-source":
            return {"VersionId": "staged-version", "CopySourceVersionId": "another-version"}
        name = arguments["Key"].split("/")[-1]
        checksum = pipeline.base64.b64encode(bytes.fromhex("4" * 64 if name == "renderer.oci.tar.zst" else "7" * 64)).decode()
        assert arguments["ChecksumAlgorithm"] == "SHA256"
        return {"VersionId": "staged-" + version, "CopySourceVersionId": version,
            "CopyObjectResult": {"ChecksumSHA256": "wrong" if self.artifact_fault == "bad-checksum" else checksum}}

    def put_secret_value(self, **arguments):
        self.secret_writes += 1
        assert not self.broker.slots, "initialize isolated canaries before any paid launch"
        variant = "build" if arguments["SecretId"] == CONFIG["tls_build_arn"] else "test"
        assert arguments["SecretId"] == CONFIG["tls_" + variant + "_arn"]
        document = json.loads(arguments["SecretString"])
        assert set(document) == {"cert", "key", "scene_token"}
        self.tls[variant + "_cert_sha256"] = hashlib.sha256(pipeline.ssl.PEM_cert_to_DER_cert(document["cert"])).hexdigest()
        return {"VersionId": arguments["ClientRequestToken"]}

    def describe_instance_information(self, **arguments):
        return {"InstanceInformationList": [{"PingStatus": "Online"}]}

    def send_command(self, **arguments):
        assert len(arguments["InstanceIds"]) == 1
        assert arguments["DocumentName"] == "fcvm-fleet-ami-build"
        assert 0 < int(arguments["Parameters"]["executionTimeout"][0]) <= 9000
        with self.broker.lock:
            self.commands.append(arguments)
            if self.uncertain:
                raise TimeoutError("delivery unknown")
            instance = arguments["InstanceIds"][0]
            slot = next(name for name, value in self.broker.slots.items() if value["instance_id"] == instance)
            command = arguments["Parameters"]["commands"][0]
            value = None
            status = "Failed" if self.fail_phase and "/build.sh" in command and \
                (self.fail_phase is True or self.fail_phase in command) else "Success"
            if self.fail_command and self.fail_command[0] == slot and self.fail_command[1] in command:
                status = "Failed"
            if pipeline.GUEST in command:
                import shlex
                args = shlex.split(command.splitlines()[-1])
                action = args[2]
                count = 1 if self.stale_boots else self.broker.slots[slot]["boot"]
                identity = "00000000-0000-4000-8000-" + f"{count:012d}"
                if action == "boot":
                    value = {"boot_id": identity}
                elif action == "export-renderer":
                    value = {"sha256": "4" * 64, "image_id": IMAGE, "version_id": "renderer-v1", "size": 123}
                    if self.artifact_fault == "unversioned":
                        value["version_id"] = "null"
                elif action == "export-store":
                    names = [*(f"part-{index:02d}.tar.zst" for index in range(16)), "dirs.tar.zst", "parts", "sha256.json"]
                    value = {"objects": {name: {"sha256": "7" * 64, "version_id": "store-" + name, "size": 10} for name in names}}
                elif action == "export-diagnostics":
                    value = {"sha256": "8" * 64, "version_id": "diagnostics-v1", "size": 123,
                        "unexpected_log": "private-log-canary"}
                elif action == "export-steps":
                    value = {"sha256": "9" * 64, "version_id": "steps-v1", "size": 45,
                        "unexpected_log": "private-log-canary"}
                elif action == "renderer":
                    value = {"image_id": "sha256:" + "5" * 64 if self.bad_renderer else IMAGE}
                elif action == "verify":
                    value = {"boot_id": identity, "guard": True, "frames": True, "launch_path": True, "tls_rotation": True,
                        "sanitized": True, "phone_clone": slot.startswith("host-"), "guest_rules": slot.startswith("host-"),
                        "windows_sandbox": slot.startswith("host-"), "viewer_path": "viewer-path" in args[3:]}
                    self.viewer_asks.append((slot, "viewer-path" in args[3:]))
                    value.update(self.tls)
                    if self.bad_proof:
                        value[self.bad_proof] = False
                elif action == "verify-renders":
                    cold = "renders-agent" in args[3:]
                    self.renders_asks.append(tuple(args[3:]))
                    value = {"boot_id": identity, "guard": True, "sanitized": True, "launch_path": True,
                        "kernel_release": self.renders_kernel, "renders_host": True, "renders_host_problem_count": 0,
                        "renders_agent": cold, "renders_unit": "renders-unit" in args[3:],
                        "starts_unit": "starts-unit" in args[3:]}
                    if cold:
                        value["renders_agent_failure_count"] = 0
                    if "renders-unit" in args[3:]:
                        value["renders_unit_failure_count"] = 0
                    if "starts-unit" in args[3:]:
                        value["starts_unit_failure_count"] = 0
                    if self.bad_proof in value:
                        value[self.bad_proof] = False
                        label = "problem" if self.bad_proof == "renders_host" else "failure"
                        value[self.bad_proof + "_" + label + "s"] = ["held:engines", "kill:running"]
                        value[self.bad_proof + "_" + label + "_count"] = 2
                    for key in self.renders_drop:
                        value.pop(key, None)
                elif action == "renders-record":
                    value = dict(self.renders_record)
                elif action == "renders-boot-state":
                    answers = self.renders_boot[args[3]]
                    answer = answers.pop(0) if len(answers) > 1 else answers[0]
                    value = answer if isinstance(answer, str) else \
                        {"boot_id": identity, "boot_sha256": "b" * 64, **answer}
                elif action == "renders-store-reset":
                    value = self.renders_reset
                else:
                    value = {"ok": True}
            command_id = "00000000-0000-4000-8000-" + f"{len(self.commands):012d}"
            self.responses[command_id] = {"Status": status, "ResponseCode": 0 if status == "Success" else 1,
                "StandardOutputContent": value if isinstance(value, str) else json.dumps(value) if value is not None else "",
                "StandardErrorContent": "this must never reach the caller: secret"}
            return {"Command": {"CommandId": command_id}}

class PipelineTests(unittest.TestCase):
    def setUp(self):
        self.broker = Broker()
        self.worker = Worker(self.broker)
        self.now = 100
        self.driver = pipeline.Pipeline(self.broker, self.worker, CONFIG,
            root=HERE.parents[1], clock=lambda: self.now, sleep=self.advance)

    def advance(self, seconds):
        self.now += seconds

    def run_driver(self):
        with patch.object(pipeline, "input_digest", return_value=("6" * 64, b"immutable archive")):
            return self.driver.run()

    def no_manifest(self):
        self.assertFalse(any(name.endswith("manifest.json") for name in self.worker.objects))

    def test_the_renders_track_asks_for_no_tls_identity(self):
        env = {"FLEET_AMI_BROKER_ARN": "b", "FLEET_AMI_BUCKET": "k", "FLEET_AMI_REGION": "r",
               "FLEET_AMI_ASSET_REGION": "r", "FLEET_AMI_SECRET_REGION": "r",
               "FLEET_AMI_PUBLISHED_ASSET_BUCKET": "p", "FLEET_AMI_PUBLISHED_ASSET_REGION": "r",
               "CODEBUILD_BUILD_ID": "i", "CODEBUILD_RESOLVED_SOURCE_VERSION": "c",
               "FLEET_AMI_CAPABILITY": "x"}
        config = pipeline.read_config({**env, "FLEET_AMI_TRACK": "renders"})
        self.assertEqual(config["track"], "renders")
        self.assertNotIn("tls_build_arn", config)
        with self.assertRaises(KeyError):
            pipeline.read_config(env)
        tls = {"FLEET_AMI_TLS_BUILD_ARN": "a", "FLEET_AMI_TLS_TEST_ARN": "b"}
        self.assertEqual(pipeline.read_config({**env, **tls})["tls_test_arn"], "b")

    def test_pair_requires_fresh_hardware_three_boots_then_cleanup(self):
        result = self.run_driver()
        self.assertEqual(result["input_sha256"], "3" * 64)
        self.assertEqual(result["source_tree_sha256"], "6" * 64)
        self.assertEqual(len(result["store"]["objects"]), 19)
        self.assertEqual(result["store"]["destination"], {"bucket": "example-runtime", "region": "us-east-2",
            "prefix": "factory/" + "3" * 64 + "/store/"})
        self.assertTrue(all(item["version_id"].startswith("staged-") for item in result["store"]["objects"].values()))
        self.assertEqual(self.worker.invalidated, 4)
        self.assertNotEqual(result["tls"]["build_cert_sha256"], result["tls"]["test_cert_sha256"])
        self.assertEqual(set(self.broker.slots), set(pipeline.SLOTS))
        for kind in ("host", "tile"):
            proof = result["images"][kind]["validation"]
            self.assertEqual(len(set(proof["boot_ids"])), 3)
            self.assertTrue(proof["guard"] and proof["frames"] and proof["tls_rotation"])
        self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
        self.assertIn(("s3", "us-west-1"), self.worker.regions)
        self.assertEqual(sum(call["action"] == "launch" for call in self.broker.calls), 4)
        for command in self.worker.commands:
            slot = next(name for name, value in self.broker.slots.items()
                if value["instance_id"] == command["InstanceIds"][0])
            if slot.endswith("-verify"):
                self.assertNotIn("cat > /var/lib/fleet-ami/env", command["Parameters"]["commands"][0])
        for kind in ("host", "tile"):
            identifier = self.broker.slots[kind + "-build"]["instance_id"]
            commands = [entry["Parameters"]["commands"][0] for entry in self.worker.commands
                        if entry["InstanceIds"] == [identifier]]
            upgrade = next(index for index, text in enumerate(commands) if "--with-new-pkgs upgrade" in text)
            prep = next(index for index, text in enumerate(commands) if "/build.sh prep" in text)
            self.assertLess(upgrade, prep)

    def stage_rows(self, text):
        return [row["factoryStage"] for row in map(json.loads, text.splitlines()) if "factoryStage" in row]

    def test_every_stage_of_the_pair_is_timed_under_a_fixed_name(self):
        # aws#1396: nothing the fcvm side could read said how long the factory's own stages took.
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = self.run_driver()
        rows = self.stage_rows(output.getvalue())
        self.assertTrue(rows)
        for row in rows:
            self.assertEqual(set(row), {"slot", "stage", "start", "seconds", "ok"})
            self.assertIn(row["stage"], pipeline.STAGES)
            self.assertIn(row["slot"], {pipeline.FACTORY, *pipeline.SLOTS})
            self.assertTrue(type(row["start"]) is int and type(row["seconds"]) is int and row["seconds"] >= 0 and row["ok"] is True)
        by_slot = {}
        for row in rows:
            by_slot.setdefault(row["slot"], []).append(row["stage"])
        build = ["launch", "install", "security-update", "reboot", "prep", "archive", "reboot"]
        sealed = ["seal", "stop", "create-image"]
        self.assertEqual(by_slot, {
            pipeline.FACTORY: ["await-ready", "source", "tls", "cleanup", "manifest"],
            # The GPU host boots once before its build phase: the reboot after prep.
            "host-build": ["launch", "install", "security-update", "prep", "archive", "reboot", "build", "archive",
                           "export-renderer", "stage-renderer", "bake", "archive", "export-store", "stage-store"] + sealed,
            "tile-build": build + ["wait-renderer", "tile-tls", "image", "archive", "tile-ready", "renderer", "trace",
                                   "archive", "bake", "archive"] + sealed,
            "host-verify": ["launch", "install", "verify", "reboot", "verify", "stop-start", "verify"],
            "tile-verify": ["launch", "install", "tile-tls", "tile-ready", "verify", "reboot", "verify", "stop-start", "verify"]})
        # The manifest carries every stage that ended before it was written, in the order they ended.
        self.assertEqual(result["stages"], [[row["slot"], row["stage"], row["start"], row["seconds"]] for row in rows[:-1]])
        stored = json.loads(self.worker.objects[self.driver.prefix + "manifest.json"])
        self.assertEqual(stored["stages"], result["stages"])
        with self.assertRaisesRegex(RuntimeError, "unknown factory stage"):
            with self.driver.timed("host-build", "free text"):
                pass

    def test_a_failed_stage_is_reported_after_the_failure_report(self):
        # The failed stage's row comes last: printing it between the failure and report_failure's
        # cancellation would give the other side time to launch.
        self.worker.fail_phase = "host/build.sh build"
        output = io.StringIO()
        with contextlib.redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "isolated builder command failed"):
            self.run_driver()
        rows = list(map(json.loads, output.getvalue().splitlines()))
        failed = [index for index, row in enumerate(rows) if row.get("factoryStage", {}).get("ok") is False]
        reported = [index for index, row in enumerate(rows) if "factoryStepFailed" in row]
        self.assertEqual(len(reported), 1)
        self.assertTrue(failed and min(failed) > reported[0])
        self.assertIn({"slot": "host-build", "stage": "build", "ok": False},
                      [{key: rows[index]["factoryStage"][key] for key in ("slot", "stage", "ok")} for index in failed])
        self.no_manifest()

    def test_stages_that_would_pass_the_publishers_bound_are_left_out_of_the_manifest(self):
        self.assertEqual(pipeline.MANIFEST_LIMIT, 32768)   # ejc3/aws publish.py's bound on the manifest
        output = io.StringIO()
        with patch.object(pipeline, "MANIFEST_LIMIT", 2048), contextlib.redirect_stdout(output):
            result = self.run_driver()
        self.assertNotIn("stages", result)
        stored = json.loads(self.worker.objects[self.driver.prefix + "manifest.json"])
        self.assertNotIn("stages", stored)
        rows = [row for row in map(json.loads, output.getvalue().splitlines()) if "factoryStagesOmitted" in row]
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["factoryStagesOmitted"]["limit"], 2048)

    def test_validated_manifest_survives_final_shutdown_past_the_compute_deadline(self):
        self.broker.slow_final_cleanup = True
        try:
            result = self.run_driver()
        except RuntimeError:
            result = None
        self.assertIsNotNone(result, "EC2 final shutdown latency discarded completed validation")
        self.assertIn(self.driver.prefix + "manifest.json", self.worker.objects)
        self.assertTrue(all(self.broker.final_cleanup_had_manifest))
        self.assertEqual({value["state"] for name, value in self.broker.slots.items() if name.endswith("-verify")}, {"shutting-down"})
        self.assertLess(self.now, self.broker.deadline)
        self.now = self.broker.deadline + 600
        self.assertEqual(len(self.worker.commands), len(self.worker.responses))
        self.assertEqual(sum(call["action"] == "launch" for call in self.broker.calls), 4)

    def test_failed_manifest_upload_still_requests_final_cleanup_without_success(self):
        put = self.worker.put_object
        def fail_manifest(**arguments):
            if arguments["Key"].endswith("manifest.json"):
                raise TimeoutError("manifest storage unavailable")
            return put(**arguments)
        with patch.object(self.worker, "put_object", side_effect=fail_manifest), self.assertRaises(TimeoutError):
            self.run_driver()
        self.no_manifest()
        self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
        self.assertEqual(self.broker.calls[-1]["action"], "cleanup")

    def test_isolated_sdk_bootstrap_precedes_every_guest_on_all_four_slots(self):
        self.run_driver()
        for slot, value in self.broker.slots.items():
            commands = [item["Parameters"]["commands"][0] for item in self.worker.commands
                        if item["InstanceIds"] == [value["instance_id"]]]
            unpack = next(index for index, text in enumerate(commands) if 'tar -xf "$t"' in text)
            bootstraps = [index for index, text in enumerate(commands) if "python3 -m venv /opt/fcvm-image-sdk" in text]
            self.assertTrue(bootstraps, "the disposable builder never installed the pinned SDK")
            bootstrap = bootstraps[0]
            first_guest = next(index for index, text in enumerate(commands) if pipeline.GUEST in text)
            self.assertLess(unpack, bootstrap)
            self.assertLess(bootstrap, first_guest)
            self.assertIn("--isolated install --no-input --only-binary=:all: --require-hashes", commands[bootstrap])
            self.assertIn(pipeline.REMOTE + "/fleet/ami/requirements-pipeline.txt", commands[bootstrap])
            self.assertLess(commands[bootstrap].index("cloud-init status --wait"), commands[bootstrap].index("apt-get"))
            for text in commands[first_guest:]:
                if pipeline.GUEST in text:
                    self.assertIn(pipeline.GUEST_PYTHON + " " + pipeline.GUEST, text)

    def test_reused_tile_traces_a_boot_without_the_inherited_prefetch_profile(self):
        events = []
        invoke, send = self.broker.invoke, self.worker.send_command
        def broker(**arguments):
            value = json.loads(arguments["Payload"])
            events.append((value["action"], value.get("slot"), None))
            return invoke(**arguments)
        def command(**arguments):
            slot = next(name for name, value in self.broker.slots.items()
                        if value["instance_id"] == arguments["InstanceIds"][0])
            events.append(("command", slot, arguments["Parameters"]["commands"][0]))
            return send(**arguments)
        with patch.object(self.broker, "invoke", side_effect=broker), \
             patch.object(self.worker, "send_command", side_effect=command):
            self.run_driver()
        recipe = (HERE / "tile/build.sh").read_text()
        unit = (HERE / "tile/fcvm-fleet-prefetch.service").read_text()
        self.assertIn("ConditionPathExists=/etc/fcvm-fleet/prefetch.list", unit)
        self.assertIn("ExecStartPost=/bin/sh -c ': > /run/fcvm-fleet-prefetched'", unit)
        self.assertIn("systemctl enable fcvm-fleet-prefetch.service", recipe)
        trace = recipe.split("\ntrace)\n", 1)[1].split("\n  ;;", 1)[0]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            config = root / "etc/fcvm-fleet"; config.mkdir(parents=True)
            profile = config / "prefetch.list"; profile.write_text("inherited profile\n")
            marker = root / "prefetched"; marker.touch()
            framed = root / "first-frame.log"; framed.write_text("ready\n")
            (root / "resident.py").write_text("from pathlib import Path\nimport sys\n"
                "Path(sys.argv[1]).write_text('fresh profile\\n')\n")
            prepared = rebooted = False
            for action, slot, text in events:
                if slot != "tile-build":
                    continue
                if action == "command":
                    if "/tile/build.sh prep" in text:
                        prepared = True
                    for line in text.splitlines():
                        if line == "rm -f /etc/fcvm-fleet/prefetch.list":
                            self.assertTrue(prepared)
                            subprocess.run(["bash", "-c", line.replace("/etc/fcvm-fleet/prefetch.list", str(profile))],
                                check=True, capture_output=True)
                if action == "reboot" and prepared:
                    # /run is fresh after the actual prep reboot. The unchanged
                    # unit runs only if its inherited profile still exists.
                    marker.unlink()
                    if profile.exists():
                        marker.touch()
                    rebooted = True
                    break
            self.assertTrue(rebooted)
            actual = trace.replace("/etc/fcvm-fleet", str(config)).replace(
                "/run/fcvm-fleet-prefetched", str(marker)).replace("/var/log/fcvm-fleet-first-frame.log", str(framed))
            result = subprocess.run(["bash", "-c", "set -eu\nstep() { :; }\n" + actual],
                env={"PATH": "/usr/bin:/bin", "HERE": str(root)}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(profile.read_text(), "fresh profile\n")
            self.assertFalse(marker.exists())

    def test_actual_source_install_discards_deleted_recipe_files_without_following_a_symlink(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target, binary, archive = root / "source", root / "bin", root / "archive.tar"
            target.mkdir(); binary.mkdir()
            (target / "deleted.service").write_text("old recipe")
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode="w") as bundle:
                value = b"current source"
                entry = tarfile.TarInfo("current.txt"); entry.size = len(value)
                bundle.addfile(entry, io.BytesIO(value))
            archive.write_bytes(stream.getvalue())
            (binary / "curl").write_text("#!/usr/bin/python3\nimport shutil,sys\nshutil.copyfile("
                + repr(str(archive)) + ",sys.argv[sys.argv.index('-o')+1])\n")
            # Model the root-owned disposable builder; every other real shell/tar
            # operation runs against this private fixture directory as ourselves.
            (binary / "stat").write_text("#!/bin/sh\n[ \"$1\" = -c ] && [ \"$2\" = %u ] || exit 90\nprintf '0\\n'\n")
            for path in binary.iterdir(): path.chmod(0o700)
            self.driver.archive = archive.read_bytes()
            self.driver.input_sha = "3" * 64
            self.driver.deadline = 9100
            commands = []
            with patch.object(self.driver, "shell", side_effect=lambda slot, text, **kwargs: commands.append(text)):
                self.driver.install("host-build")
            actual = commands[0].replace(pipeline.REMOTE, str(target))
            environment = {"PATH": str(binary) + ":/usr/bin:/bin"}
            subprocess.run(["bash", "-c", "set -eu\n" + actual], check=True, env=environment, capture_output=True)
            self.assertFalse((target / "deleted.service").exists())
            self.assertEqual((target / "current.txt").read_text(), "current source")
            (target / "current.txt").unlink(); target.rmdir()
            external = root / "outside"; external.mkdir()
            (external / "preserve.txt").write_text("not the factory source")
            target.symlink_to(external, target_is_directory=True)
            result = subprocess.run(["bash", "-c", "set -eu\n" + actual], env=environment, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual((external / "preserve.txt").read_text(), "not the factory source")

    def test_actual_installed_recipe_is_readable_but_not_writable_by_the_build_user(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            root.chmod(0o755)  # The second identity must reach the fixture's source root.
            target, binary, archive = root / "source", root / "bin", root / "archive.tar"
            binary.mkdir()
            stream = io.BytesIO()
            with tarfile.open(fileobj=stream, mode="w") as bundle:
                value = b'test ! -w "$(dirname "$0")" && test ! -w "$0" && printf "recipe-readable\\n"\n'
                entry = tarfile.TarInfo("warm.sh"); entry.size = len(value); entry.mode = 0o644
                bundle.addfile(entry, io.BytesIO(value))
            archive.write_bytes(stream.getvalue())
            curl = binary / "curl"
            curl.write_text("#!/usr/bin/python3\nimport shutil,sys\nshutil.copyfile("
                + repr(str(archive)) + ",sys.argv[sys.argv.index('-o')+1])\n")
            curl.chmod(0o700)
            self.driver.archive = archive.read_bytes()
            self.driver.input_sha = "3" * 64
            self.driver.deadline = 9100
            commands = []
            with patch.object(self.driver, "shell", side_effect=lambda slot, text, **kwargs: commands.append(text)):
                self.driver.install("host-build")
            actual = commands[0].replace(pipeline.REMOTE, str(target))
            subprocess.run(["bash", "-c", "set -eu\n" + actual], check=True,
                env={"PATH": str(binary) + ":/usr/bin:/bin"}, capture_output=True)
            # SSM installs as root; a distinct Unix identity models the recipe's
            # sudo -u ubuntu warm-up without running any build or cloud command.
            result = subprocess.run(["sudo", "-n", "-u", "nobody", "--", "env", "-i",
                "PATH=/usr/bin:/bin", "bash", str(target / "warm.sh")], cwd="/",
                env={"PATH": "/usr/bin:/bin"}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "recipe-readable\n")

    def test_uncertain_ssm_send_is_not_replayed_and_always_cleans_up(self):
        # The tile build runs beside the host build, so whether its first send happens before the
        # host's failure stops it depends on the threads' schedule: 8 of 30 runs sent it once the
        # executor printed its stage times. What must hold either way is that no slot's send is
        # replayed and no slot is launched twice or replaced.
        self.worker.uncertain = True
        with self.assertRaises(TimeoutError):
            self.run_driver()
        sent = [command["InstanceIds"][0] for command in self.worker.commands]
        launches = [call["slot"] for call in self.broker.calls if call["action"] == "launch"]
        builders = {self.broker.slots[slot]["instance_id"] for slot in launches}
        self.assertTrue(sent, "a send is the failure")
        self.assertLessEqual(set(sent), builders, "a send went to a launched builder")
        self.assertEqual(len(sent), len(set(sent)), "an uncertain send was replayed")
        self.assertTrue(launches)
        self.assertEqual(len(launches), len(set(launches)))
        self.assertLessEqual(set(launches), {"host-build", "tile-build"})
        self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
        self.no_manifest()

    def test_host_prep_installs_fcvms_host_kernel_and_build_refuses_another(self):
        # Ubuntu's kernel lacks the bridge rcu_barrier removal (#1563): prep installs fcvm's
        # host kernel as GRUB's default before the reboot, and the build phase, which warms
        # every snapshot the image carries, runs only on it.
        source = (HERE / "host/build.sh").read_text()
        phases = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))
        prep, build = phases["prep"], phases["build"]
        self.assertIn('as_user "cd $SRC && make install-host-kernel"', prep)
        self.assertLess(prep.index("store.sh"), prep.index("make install-host-kernel"))
        self.assertLess(prep.index("update-grub"), prep.index("make install-host-kernel"))
        guard = build.split("\n")[1:6]
        self.assertTrue(any('case "$(uname -r)" in' in line for line in guard), guard)
        self.assertIn("*-fcvm-*)", build.split("make build")[0])

    def test_host_prep_stops_when_the_next_kernel_lacks_the_guest_rules_module(self):
        # The agent's rules look a player's address up in the routes (nft_fib_inet), and an agent
        # that cannot load its rules runs no VM.
        source = (HERE / "host/build.sh").read_text()
        prep = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["prep"]
        self.assertIn("\n  next_kernel_has nft_fib_inet\n", prep)
        self.assertLess(prep.index("make install-host-kernel"), prep.index("next_kernel_has nft_fib_inet"))
        function = re.search(r"^next_kernel_has\(\) \{\n.*?\n\}\n", source, re.S | re.M).group(0)
        default = 'GRUB_DEFAULT="Advanced options for Ubuntu>Ubuntu, with Linux 7.3.6-fcvm-aaaaaaaaaaaa"\n'
        for name, grub, module, builtin, passes in (
                ("a module", default, True, "", True),
                ("built in", default, False, "kernel/net/netfilter/nft_fib_inet.ko\n", True),
                ("missing", default, False, "kernel/net/netfilter/nft_fib_inet_other.ko\n", False),
                ("another kernel is next", "GRUB_DEFAULT=0\n", True, "", False)):
            with self.subTest(name), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                modules = root / "lib/modules/7.3.6-fcvm-aaaaaaaaaaaa"
                modules.mkdir(parents=True)
                (modules / "modules.builtin").write_text(builtin)
                (root / "etc/default").mkdir(parents=True)
                (root / "etc/default/grub").write_text(grub)
                # modinfo answers for the kernel it is asked about, not the running one.
                (root / "modinfo").write_text(
                    '#!/bin/bash\n[ "$*" = "-k 7.3.6-fcvm-aaaaaaaaaaaa nft_fib_inet" ] && ' + str(module).lower() + "\n")
                (root / "modinfo").chmod(0o755)
                body = function.replace("/etc/default/grub", str(root / "etc/default/grub")).replace("/lib/modules", str(root / "lib/modules"))
                result = subprocess.run(["bash", "-c", "set -euo pipefail\n" + body + "next_kernel_has nft_fib_inet\necho went on"],
                                        env=dict(os.environ, PATH=f"{root}:{os.environ['PATH']}"),
                                        capture_output=True, text=True, timeout=30)
                self.assertEqual("went on" in result.stdout, passes, result.stdout + result.stderr)
                self.assertEqual(result.returncode == 0, passes)
                if not passes:
                    self.assertRegex(result.stdout, "nft_fib_inet|not fcvm's host kernel")

    def test_the_windows_image_builds_beside_the_rest_of_the_host_build(self):
        # fe5ccbfc's host build took 1 h 45 min, the Windows install 1066 s of it after the
        # media download, and the host image was sealed 3 h 15 min into the factory's fixed
        # 4 h, leaving the tile and the validation 45 min. The Windows install depends on
        # nothing else the phase builds, so it starts right after the checkout and the phase
        # waits for it only where it installs it.
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        checkout = build.index("git checkout -q -f --detach $FCVM_COMMIT")
        image = build.index("bg_start fleet-ami-windows-image")
        first_build = build.index('as_user "cd $SRC && make build"')
        self.assertLess(checkout, image)
        self.assertLess(image, first_build, "the Windows image starts before fcvm's own build")
        self.assertIn('build-image.sh" /mnt/fcvm-btrfs/windows', build[image:build.index("bg_start fleet-ami-minecraft-image")])
        env = build.index("/etc/fcvm-fleet/windows.env")
        self.assertLess(build.index("bg_wait fleet-ami-windows-image"), env)
        # The bridge stays in line: rootless podman's build runs outside a unit's cgroup, so
        # stopping a unit would not stop it (Codex on #1778).
        self.assertNotIn("bg_start fleet-ami-windows-bridge", build)
        self.assertLess(build.index("make -C fleet/windows bridge-image TAG=fleet"), env)
        self.assertLess(build.index("rm -rf \"$d\""), image, "an aging installation is removed before the build reuses it")

    def test_the_windows_image_is_activated_with_the_vmm_its_sandboxes_run(self):
        # Activated in QEMU, every sandbox read "expired" 10 days after its image was built
        # (#3211). The install starts before fcvm is built, so its last boots wait for this
        # build's fcvm and Cloud Hypervisor, and the wait must end before the phase waits for it.
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        order = [build.index(text) for text in (
            'rm -f "$S/windows-fcvm.ready"', "bg_start fleet-ami-windows-image",
            '--setenv=FCVM=/usr/local/bin/fcvm --setenv=FCVM_READY="$S/windows-fcvm.ready"',
            "common/install-fcvm.sh", "make setup-cloud-hypervisor", 'touch "$S/windows-fcvm.ready"',
            "bg_wait fleet-ami-windows-image")]
        self.assertEqual(order, sorted(order))
        self.assertEqual(build.count("make setup-cloud-hypervisor"), 1)

    def test_a_warm_launch_ends_only_its_own_fcvm(self):
        # The Windows image's build runs fcvm as root beside them: `pkill -x fcvm` ended its VM.
        for name in ("warm-root.sh", "warm-phone.sh"):
            with self.subTest(script=name):
                kills = re.findall(r"pkill [^;\n]*", (HERE / "host" / name).read_text())
                self.assertEqual(len(kills), 1)
                self.assertRegex(kills[0], r'^pkill -TERM -x -s "\$(wp|session)" fcvm')

    def test_the_store_carries_only_the_windows_installation_the_host_runs(self):
        # A build from a base image inherits its Windows installation; a new recipe installs
        # another beside it. On 2026-12-19 both went into the store (87 GB against 41 GB), and
        # every host would have restored the one windows.env does not name.
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        named = build.index('WIN_IMAGE=$(grep -E')
        prune = build.index('[ "$d" = "$WIN_IMAGE" ] || {', named)
        self.assertIn("for d in /mnt/fcvm-btrfs/windows/image-*; do", build[named:prune])
        self.assertIn('rm -rf "$d"', build[prune:build.index("\n", prune)])
        self.assertLess(prune, build.index("/etc/fcvm-fleet/windows.env"))
        # After the job ended and named a directory that exists: an empty WIN_IMAGE would
        # remove every installation.
        self.assertLess(build.index("bg_wait fleet-ami-windows-image"), prune)
        self.assertLess(build.index('[ -d "$WIN_IMAGE" ] ||'), prune)
        loop = build[build.rindex("\n", 0, build.index("for d in /mnt/fcvm-btrfs/windows/image-*; do", named)) + 1:
                     build.index("\n  done", prune) + len("\n  done")]
        with tempfile.TemporaryDirectory() as root:
            for name in ("image-aaa", "image-bbb", "src"):
                os.makedirs(os.path.join(root, "windows", name))
            # A minimal environment (BASH_ENV would be sourced) and a quoted root.
            subprocess.run(["bash", "-euc", loop.replace("/mnt/fcvm-btrfs", shlex.quote(root))], check=True,
                           env={"PATH": os.environ["PATH"], "WIN_IMAGE": os.path.join(root, "windows", "image-bbb")},
                           stdout=subprocess.DEVNULL)
            self.assertEqual(sorted(os.listdir(os.path.join(root, "windows"))), ["image-bbb", "src"])

    def test_the_build_exports_its_own_images_into_an_empty_cache(self):
        # A build from a base image inherited every earlier build's container image exports: 80 of
        # them, 19 GB, in the 2027-01-01 image, which every host restored at each boot (#2344).
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        clear = build.index("\n  rm -rf /mnt/fcvm-btrfs/image-cache/*\n")
        self.assertLess(build.index("store_settled"), clear)
        # Before anything that launches a VM, and so exports an image the host needs.
        for launch in ("bg_start ", "warm.sh", "warm-root.sh", "warm-phone.sh"):
            with self.subTest(launch=launch):
                self.assertLess(clear, build.index(launch, build.index("make setup-btrfs")))
                self.assertNotIn(launch, re.sub(r"(?m)^ *#.*", "", build[:clear]))
        self.assertLess(build.index("rm -rf /mnt/fcvm-btrfs/snapshots/*"), build.index("bash $HERE/warm.sh"))

    def test_the_bake_prunes_what_this_builds_setups_do_not_name(self):
        source = (HERE / "host/build.sh").read_text()
        phases = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))
        for profile in ("gpu", "phone"):
            self.assertIn(f'as_user "cd $SRC && make setup-{profile}" | tee "$S/setup-{profile}.txt"', phases["build"])
        # tee must not hide a setup that failed
        self.assertIn("\nset -euo pipefail\n", source)
        prune = phases["bake"].index(
            'bash "$HERE/store-prune.sh" /mnt/fcvm-btrfs "$S/setup-gpu.txt" "$S/setup-phone.txt"')
        self.assertLess(prune, phases["bake"].index('python3 "$HERE/store-pack.py"'))
        # the words it reads are the ones fcvm setup prints
        setup = (HERE.parents[1] / "src/commands/setup.rs").read_text()
        self.assertIn("NVIDIA driver image ready: {}", setup)
        self.assertIn("Rootfs ready: {}", setup)

    def test_store_prune_keeps_what_the_setups_name_and_nothing_else(self):
        with tempfile.TemporaryDirectory() as root:
            store = Path(root) / "store"
            names = ["rootfs/layer2-old.raw", "rootfs/layer2-now.raw", "nvidia/nvidia-1-gpu-old.ext4",
                     "nvidia/nvidia-1-gpu-now.ext4", "nvidia/nvidia-1-phone-now.ext4", "kernels/vmlinux-old.bin"]
            for name in names:
                (store / name).parent.mkdir(parents=True, exist_ok=True)
                (store / name).write_text(name)

            def prune(*outputs):
                files = []
                for i, text in enumerate(outputs):
                    files.append(Path(root) / f"setup-{i}.txt")
                    files[-1].write_text(text)
                done = subprocess.run(["bash", str(HERE / "host/store-prune.sh"), str(store), *map(str, files)],
                                      stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                return done.returncode, sorted(str(f.relative_to(store)) for f in store.rglob("*") if f.is_file())

            def setup(profile, driver="now", rootfs="now"):
                return (f"noise\n  ✓ NVIDIA driver image ready: {store}/nvidia/nvidia-1-{profile}-{driver}.ext4\n"
                        f"  ✓ Rootfs ready: {store}/rootfs/layer2-{rootfs}.raw\nSetup complete\n")
            # Nothing is removed unless every setup names two files that are there.
            for case, outputs in {"no output": (), "an empty output": (setup("gpu"), ""),
                                  "a driver image that is not there": (setup("gpu"), setup("phone", driver="gone")),
                                  "a root disk that is not there": (setup("gpu", rootfs="gone"), setup("phone")),
                                  "no root disk named": (setup("gpu").split("  ✓ Rootfs")[0], setup("phone"))}.items():
                with self.subTest(case=case):
                    self.assertEqual(prune(*outputs), (1, sorted(names)))
            self.assertEqual(prune(setup("gpu"), setup("phone")),
                             (0, sorted(name for name in names if name not in
                                        ("rootfs/layer2-old.raw", "nvidia/nvidia-1-gpu-old.ext4"))))

    def test_the_store_is_the_users_before_the_first_cargo_build_of_each_phase(self):
        # store.sh mounts the store as root's. A make build with the store still root's puts its
        # target beside the checkout (scripts/cargo-target-link.sh's fallback), and the next make
        # after setup-btrfs compiled fcvm and fc-agent again on the store: two full compiles of
        # each in every build phase, logged on 2026-11-07 (6 min 1 s and 1 min 0 s the second time).
        source = (HERE / "host/build.sh").read_text()
        phases = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))
        for name, first in (("prep", 'as_user "cd $SRC && make install-host-kernel"'),
                            ("build", 'as_user "cd $SRC && make build"')):
            with self.subTest(phase=name):
                phase = phases[name]
                setup = phase.index('as_user "cd $SRC && make setup-btrfs"')
                self.assertLess(phase.index("store_settled"), setup)
                self.assertLess(phase.index("git checkout -q -f --detach $FCVM_COMMIT"), setup)
                self.assertLess(setup, phase.index(first))
                if name == "build":
                    self.assertLess(setup, phase.index("bg_start fleet-ami-windows-image"))

    def test_the_bake_clears_untagged_images_before_it_packs_onto_the_root(self):
        # Every generation built from a base image inherits its untagged images and adds its own;
        # on 2026-11-13 they filled the 61 GB root during the pack (part 10 of 16). Both podman
        # stores are pruned, and the phone app's stale build images removed, before the pack.
        source = (HERE / "host/build.sh").read_text()
        bake = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["bake"]
        pack = bake.index('python3 "$HERE/store-pack.py"')
        for step in ("podman image prune -f", 'as_user "podman image prune -f',
                     "grep -vx 'localhost/fcvm-phone-app-build:$app' | xargs -r podman rmi"):
            with self.subTest(step=step):
                self.assertLess(bake.index(step), pack)
        self.assertIn('app=$(sha256sum "$SRC/fleet/phone-app/Containerfile" | cut -c1-16)', bake)

    def test_the_packs_hold_a_snapshots_disk_once(self):
        # fcvm keeps eight reflinks of a snapshot's disk beside it, and the pack read each as a
        # full disk: with six snapshots the packed store was 26.8 GiB instead of 8.0.
        shards = re.search(r'SNAPSHOT_DISK_SHARDS_SUBDIR: &str = "([^"]+)"',
                           (HERE.parents[1] / "src/storage/snapshot.rs").read_text())[1]
        spec = importlib.util.spec_from_file_location("store_pack", HERE / "host/store-pack.py")
        packer = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(packer)
        with tempfile.TemporaryDirectory() as root:
            for name in ("disk/disk.raw", "memory.bin", *(f"{shards}/{i}.raw" for i in range(8))):
                path = Path(root, "snapshots/warm", name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"x")
            for kind in ("host", "renders"):
                with self.subTest(kind=kind):
                    source = (HERE / kind / "build.sh").read_text().replace("\\\n", " ")
                    call = re.search(r'^  python3 "\$HERE/\S*store-pack\.py" .*$', source, re.M)[0]
                    excludes = [word.partition("=")[2] for word in shlex.split(call) if word.startswith("--exclude=")]
                    dirs, groups = packer.walk(root, excludes)
                    self.assertEqual({name for _, names in groups for name in names},
                                     {"./snapshots/warm/disk/disk.raw", "./snapshots/warm/memory.bin"})
                    self.assertNotIn("./snapshots/warm/" + shards, dirs)

    def test_windows_env_says_the_bridge_refuses_still_only_when_the_tree_does(self):
        # The host bootstrap (ejc3/aws modules/fcvm-fleet-region) starts Windows on an image that is
        # not on its allowlist only when windows.env says the bridge refuses /still on the public
        # ports (ejc3/fcvm#1839). The build says so only when the tree the bridge image was built
        # from has both halves of that refusal, and the halves it looks for are the tree's own
        # lines (CI's bridge and renderer host tests exercise them).
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        image = build.index('make -C fleet/windows bridge-image TAG=fleet')
        env = build.index("> /etc/fcvm-fleet/windows.env")
        check = build.index("still=\n", image)
        self.assertLess(check, env)
        block = build[check:env]
        override = 'bool allows_fleet_still() const override { return false; }'
        refusal = 'if (fleet() && !p_.allows_fleet_still()) return respond(c, 404, "Not Found", "");'
        self.assertIn(f"grep -qF '{override}' \"$SRC/fleet/windows/bridge/bridge.h\"", block)
        self.assertIn(f"grep -qF '{refusal}' \"$SRC/fleet/renderer/src/server.cpp\"", block)
        self.assertIn(override, (HERE.parents[1] / "fleet/windows/bridge/bridge.h").read_text())
        self.assertIn(refusal, (HERE.parents[1] / "fleet/renderer/src/server.cpp").read_text())
        self.assertIn("still='WINDOWS_BRIDGE_STILL=refused\\n'", block)
        self.assertIn("\\n'\"$still\" \"$WIN_IMAGE\"", block)

    def test_minecraft_env_says_the_join_limits_are_enforced_only_when_the_tree_has_them(self):
        # The host bootstrap's Java guard (ejc3/aws modules/fcvm-fleet-region) opens TCP 25565 on an
        # image off its list only when the image says its servers carry the join limits: the agent's
        # per-source FCVM-MC-JOIN chain (#1844, src/fleet/agent/joinguard.rs) and Pumpkin's player cap
        # and login timeout (fleet/minecraft/src/pumpkin.rs). The build says so only when the tree the
        # Minecraft image was built from has them, and the lines it looks for are the tree's own.
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        image = build.index("podman image exists localhost/fcvm-minecraft:fleet")
        env = build.index("> /etc/fcvm-fleet/minecraft.env")
        check = build.index("limits=\n", image)
        self.assertLess(check, env)
        block = build[check:env]
        root = HERE.parents[1]
        for path, line in (("src/fleet/agent/joinguard.rs", '"--connlimit-above",'),
                           ("src/fleet/agent/joinguard.rs", '"--hashlimit-above",'),
                           ("fleet/minecraft/src/pumpkin.rs", "pub const MAX_PLAYERS: u32"),
                           ("fleet/minecraft/src/pumpkin.rs", "pub const LOGIN_TIMEOUT_SECS: u64")):
            with self.subTest(line=line):
                self.assertIn(f"grep -qF '{line}' \"$SRC/{path}\"", block)
                self.assertIn(line, (root / path).read_text())
        self.assertIn("limits='MINECRAFT_JOIN_LIMITS=enforced\\n'", block)
        self.assertIn("printf \"$limits\" > /etc/fcvm-fleet/minecraft.env", build)

    def test_minecraft_env_says_how_many_servers_the_agent_runs_behind_the_front(self):
        # The host bootstrap (ejc3/aws modules/fcvm-fleet-region) gives an image --minecraft past 4
        # only when minecraft.env says its agent runs that many: an agent from before #2119 had 4
        # published Minecraft ports and refuses a fifth server, and the host's agent does not
        # start. The build reads the count from the tree's own fleet/published-ports.json, and
        # only from a Minecraft range that is not published (reached through the front on 443).
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        start = build.index("  servers=$(")
        end = build.index("\n", build.index("MINECRAFT_SERVERS_MAX=", start))
        self.assertLess(end, build.index("> /etc/fcvm-fleet/minecraft.env"))
        snippet = build[start:end]
        declared = json.loads((HERE.parents[1] / "fleet/published-ports.json").read_text())
        published = copy.deepcopy(declared)
        for r in published["gpu_host_ipv4"]["ranges"]:
            if r["mode"] == "minecraft":
                r.update(offset=12, count=4, published=True)
        before = copy.deepcopy(published)
        for r in before["gpu_host_ipv4"]["ranges"]:
            r.pop("published")
        want = {r["mode"]: r["count"] for r in declared["gpu_host_ipv4"]["ranges"]}["minecraft"]
        for name, doc, line in (("this tree", declared, f"MINECRAFT_SERVERS_MAX={want}\\n"),
                                ("a published range", published, ""),
                                ("a tree from before published", before, "")):
            with self.subTest(name), tempfile.TemporaryDirectory() as src:
                (Path(src) / "fleet").mkdir()
                (Path(src) / "fleet/published-ports.json").write_text(json.dumps(doc))
                out = subprocess.run(["bash", "-euc", f'limits=\n{snippet}\nprintf %s "$limits"'],
                                     env={"SRC": src, "PATH": os.environ["PATH"]},
                                     capture_output=True, text=True, check=True).stdout
                self.assertEqual(out, line)

    def test_the_bake_drops_build_only_state_from_the_root(self):
        # A host hydrates every root block it reads from the image's snapshot, and the image is
        # what every host boots: the compiler cache (4.1 GB on the cad0ddad image), the Rust
        # toolchain (2.9 GB) and the build's journal are build-only. The cache goes before the
        # pack, which needs the room; prep and build install the toolchain again when it is
        # missing.
        source = (HERE / "host/build.sh").read_text()
        phases = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))
        bake = phases["bake"]
        self.assertLess(bake.index('rm -rf "$UH/.cache/sccache"'), bake.index('python3 "$HERE/store-pack.py"'))
        self.assertIn('rm -rf "$UH/.cargo" "$UH/.rustup"', bake)
        self.assertIn("journalctl --vacuum-time=1s", bake)
        self.assertLess(bake.index('rm -rf "$UH/.cargo" "$UH/.rustup"'), bake.index("\n  root_has_room"))
        for phase in ("prep", "build"):
            with self.subTest(phase=phase):
                self.assertIn('[ -x "$UH/.cargo/bin/cargo" ] || as_user', phases[phase])

    def test_the_bake_fails_unless_the_root_keeps_room(self):
        # The image keeps its packed store on the root, which every host inherits; a gpubox from
        # the cad0ddad image had 416 MB free there and a 7.3.3 host kernel install failed. The
        # bake checks the root's free space last, once the store is packed and /tmp emptied, and
        # fails under ROOT_FREE_MIN_GIB (8).
        source = (HERE / "host/build.sh").read_text()
        bake = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["bake"]
        check = bake.index("\n  root_has_room")
        self.assertLess(bake.index('python3 "$HERE/store-pack.py"'), check)
        self.assertLess(bake.index("find /tmp /var/tmp -mindepth 1 -delete"), check)
        # fleet/ami/check.sh holds the /tmp cleanup right before the final sync; the check is a
        # read and comes after both.
        self.assertLess(bake.index("\n  sync\n"), check)
        fn = re.search(r"^root_has_room\(\) \{\n.*?^\}\n", source, re.S | re.M)
        self.assertIsNotNone(fn, "build.sh defines no root_has_room")
        with tempfile.TemporaryDirectory() as tmp:
            df = Path(tmp) / "df"

            def run(avail_bytes):
                df.write_text(f"#!/bin/sh\nprintf 'Avail\\n%s\\n' '{avail_bytes}'\n")
                df.chmod(0o755)
                return subprocess.run(["bash", "-c", fn.group(0) + "root_has_room"], capture_output=True, text=True,
                                      env={"PATH": f"{tmp}:/usr/bin:/bin"})

            low = run(416 * 1024 * 1024)
            self.assertNotEqual(low.returncode, 0)
            self.assertIn("416 MiB free", low.stdout)
            self.assertEqual(run(9 * 1024 ** 3).returncode, 0)
            self.assertNotEqual(run("").returncode, 0, "an unreadable df must fail, not pass")

    def test_the_minecraft_image_builds_beside_the_rest_into_roots_store(self):
        # In line it was the build phase's longest step (19 of 44 min on 2026-11-09). It starts
        # after the checkout, as root (a rootful build stays in its unit's cgroup), and the phase
        # waits for it where it used to build it, before the phones.
        source = (HERE / "host/build.sh").read_text()
        build = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["build"]
        start = build.index("bg_start fleet-ami-minecraft-image")
        self.assertLess(build.index("git checkout -q -f --detach $FCVM_COMMIT"), start)
        self.assertLess(start, build.index('as_user "cd $SRC && make build"'))
        unit = build[start:build.index("\n", build.index("\n", start) + 1)]
        self.assertIn("make minecraft-image MINECRAFT_IMAGE=localhost/fcvm-minecraft:fleet MINECRAFT_PODMAN='sudo podman'", unit)
        self.assertIn('sudo -u "$U"', unit, "make refuses to run as root")
        recipe = (HERE.parents[1] / "Makefile").read_text().split("\nminecraft-image:\n", 1)[1].split("\n\n", 1)[0]
        self.assertTrue(recipe.lstrip().startswith("$(MINECRAFT_PODMAN) build "), recipe)
        wait = build.index('bg_wait fleet-ami-minecraft-image "$L/minecraft-image.log"')
        self.assertLess(wait, build.index("make setup-phone"))
        self.assertLess(wait, build.index("podman image exists localhost/fcvm-minecraft:fleet"))
        # no second build, and no copy through the build user's store
        self.assertNotIn('as_user "cd $SRC && make minecraft-image', build)
        self.assertNotIn("minecraft.oci.tar", build)

    def test_background_jobs_are_named_units_stopped_on_every_way_out(self):
        # A failed phase must not leave a job writing to the checkout or the store while it is
        # retried (Codex on #1778): the jobs are transient systemd units of fixed names, the
        # EXIT trap stops them (their whole cgroup, escalating to SIGKILL), and a phase starts
        # by stopping any a phase that could not run its trap left behind.
        source = (HERE / "host/build.sh").read_text()
        preamble = source.split('\ncase "$PHASE" in\n', 1)[0]
        self.assertIn('BG_UNITS="fleet-ami-windows-image fleet-ami-minecraft-image"', preamble)
        trap = [line for line in preamble.splitlines() if line.startswith("trap ") and line.endswith(" EXIT")]
        self.assertEqual(len(trap), 1)
        self.assertIn("bg_stop;", trap[0])
        self.assertIn("\nbg_stop\n", preamble[preamble.index(trap[0]):])
        start = re.search(r"\nbg_start\(\) \{\n(.*?)\n\}\n", preamble, re.S).group(1)
        # A builder from a base image keeps the previous build's log, and the image directory is
        # read from the log's last matching line (Codex on #1778): the log is emptied first, and
        # both streams append (a truncate: stdout overwrote stderr's lines from offset 0).
        self.assertLess(start.index(': > "$log"'), start.index("systemd-run"))
        for prop in ("RemainAfterExit=yes", "TimeoutStopSec=30", "KillMode=control-group",
                     'StandardOutput="append:$log"', 'StandardError="append:$log"'):
            self.assertIn(prop, start)
        self.assertNotIn(" & ", re.sub(r"#.*", "", source), "no shell background jobs: only named units")

    def test_host_prep_runs_on_fcvms_host_kernel_too(self):
        # Revising a host image that already boots fcvm's host kernel runs prep on it, and that
        # kernel has neither Ubuntu's apparmor_restrict_unprivileged_userns nor Debian's
        # unprivileged_userns_clone: a plain `sysctl -p` exits 1 on the missing keys. Prep skips
        # keys the kernel lacks and checks what they are for, a user namespace the build user
        # can open.
        source = (HERE / "host/build.sh").read_text()
        prep = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))["prep"]
        applies = [line.strip() for line in prep.splitlines() if re.match(r"\s*sysctl\b", line)]
        self.assertEqual(applies, ["sysctl -e -p /etc/sysctl.d/99-fcvm.conf"])
        self.assertLess(prep.index("sysctl -e -p"), prep.index('runuser -u "$U" -- unshare -U -r true'))

    def test_host_image_has_room_for_hundreds_of_routed_vms_neighbours(self):
        # The neighbour tables, IPv6 and IPv4, are shared by every network namespace: at the
        # kernel's 1024, 512 routed Minecraft servers overflowed the IPv6 one
        # (docs/fleet/minecraft.md). The agent refuses a fleet a limit has no room for, at the
        # entries a VM its constants name (src/fleet/agent/minecraft.rs), so the image's limits
        # are checked against those constants: room for 512 servers and 64 other VMs, twice over.
        source = (HERE / "host/build.sh").read_text()
        conf = re.search(r"cat > /etc/sysctl\.d/99-fcvm\.conf <<'X'\n(.*?)\nX\n", source, re.S).group(1)
        keys = dict(line.split("=", 1) for line in conf.splitlines() if "=" in line and not line.startswith("#"))
        agent = (HERE.parent.parent / "src/fleet/agent/minecraft.rs").read_text()
        for family, const in (("ipv6", "NEIGH_PER_VM"), ("ipv4", "NEIGH_PER_VM_V4")):
            per = int(re.search(rf"pub const {const}: u64 = (\d+);", agent).group(1))
            limits = [int(keys[f"net.{family}.neigh.default.gc_thresh{n}"]) for n in (1, 2, 3)]
            self.assertEqual(limits, sorted(limits), family)
            self.assertGreaterEqual(limits[2], 2 * (512 + 64) * per, family)
        # counted on a host: 16.5 IPv6 entries and 2.0 IPv4 entries a server
        self.assertGreaterEqual(int(re.search(r"pub const NEIGH_PER_VM: u64 = (\d+);", agent).group(1)), 20)
        self.assertGreaterEqual(int(re.search(r"pub const NEIGH_PER_VM_V4: u64 = (\d+);", agent).group(1)), 3)

    def test_host_image_forwards_ipv4_for_the_bridged_starts_vms(self):
        # The Starts demo's base VM is bridged when the agent is root, and fcvm refuses bridged
        # networking on a host with net.ipv4.ip_forward off (require_ip_forwarding,
        # src/network/portmap.rs). podman turns it on with its first bridge container, so without
        # the image's own setting the demo waited for a Windows sandbox (#2780).
        source = (HERE / "host/build.sh").read_text()
        conf = re.search(r"cat > /etc/sysctl\.d/99-fcvm\.conf <<'X'\n(.*?)\nX\n", source, re.S).group(1)
        self.assertIn("net.ipv4.ip_forward=1", conf.splitlines())

    def test_the_agent_starts_after_the_sysctls_are_applied(self):
        # The agent reads the neighbour limits when it starts. /etc/sysctl.d is applied by
        # systemd-sysctl before sysinit.target, and a unit with systemd's default dependencies
        # is ordered after that target. A unit that opts out of them (as the store's does) is not.
        unit = (HERE / "host/fcvm-fleet-agent.service").read_text()
        settings = [line.split("=", 1)[0].strip() for line in unit.splitlines() if "=" in line and not line.lstrip().startswith("#")]
        self.assertNotIn("DefaultDependencies", settings)
        self.assertIn("DefaultDependencies=no", (HERE / "host/fcvm-fleet-store.service").read_text())

    def test_multi_user_target_does_not_wait_for_the_store_through_the_agent(self):
        # A target orders itself after every unit it wants that has default dependencies. The
        # agent keeps them (the test above) and orders itself after the store, so an agent
        # wanted by multi-user.target held multi-user.target, and cloud-final after it, until
        # the store was restored: on a gpubox from the host image multi-user.target was reached
        # within 10 ms of the store's end on a cold and a warm boot (2026-12-03, #2344). The
        # fleet's user data runs in cloud-final and writes agent.env, so the agent started only
        # after the user data ran behind the restore (1.7 s from store ready to agent on a
        # staging wake) instead of at the restore's end. The store wants the agent instead, and
        # each build re-enables it so a builder from a base image drops the old symlink.
        for family, unit, build in (("host", "host/fcvm-fleet-agent.service", "host/build.sh"),
                                    ("renders", "renders/fcvm-fleet-renders-agent.service", "renders/build.sh"),
                                    ("starts", "renders/fcvm-fleet-starts-agent.service", "renders/build.sh")):
            with self.subTest(family=family):
                text = (HERE / unit).read_text()
                settings = [line.split("=", 1) for line in text.splitlines()
                            if "=" in line and not line.lstrip().startswith("#")]
                self.assertNotIn("DefaultDependencies", [k.strip() for k, _ in settings])
                self.assertIn("fcvm-fleet-store.service",
                              " ".join(v for k, v in settings if k.strip() == "After").split())
                wanted_by = " ".join(v for k, v in settings if k.strip() in ("WantedBy", "RequiredBy")).split()
                self.assertEqual(wanted_by, ["fcvm-fleet-store.service"])
                name = unit.rsplit("/", 1)[1]
                source = (HERE / build).read_text()
                self.assertIn(f"systemctl reenable {name}", source)
                self.assertNotRegex(source, rf"systemctl enable [^\n]*{re.escape(name)}")

    def test_a_failed_warm_launch_puts_the_vms_reason_in_the_phase_log(self):
        # build.sh sends warm.sh's own output to the phase log, which the factory archives, and
        # the VM's output to warm.log, which it does not. On 2026-12-12 the phase log ended at
        # "warm: ok=0 first_frame_ms=10086" with the reason only in warm.log (ejc3/aws#1315).
        with tempfile.TemporaryDirectory(prefix="fleet-warm-failure-") as directory:
            bin_dir, log = Path(directory, "bin"), Path(directory, "warm.log")
            bin_dir.mkdir()
            for name, body in (("fcvm", "echo 'Error: example reason the warm VM stopped' >&2\nexit 1\n"),
                               ("curl", "exit 7\n")):
                (bin_dir / name).write_text("#!/bin/bash\n" + body)
                (bin_dir / name).chmod(0o755)
            result = subprocess.run(["bash", str(HERE / "host/warm.sh"), "0000:00:00.0", str(log)],
                                    env={"PATH": f"{bin_dir}:/usr/bin:/bin"}, capture_output=True,
                                    text=True, timeout=60)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("warm: ok=0", result.stdout)
        self.assertIn("Error: example reason the warm VM stopped", result.stdout)

    def test_the_installed_fcvm_reads_the_config_its_build_wrote(self):
        # `make build` writes its config beside its own binary (target/release/build-config, #2288)
        # and fcvm reads that file before any user's. An fcvm installed elsewhere without it read
        # the ~/.config/fcvm a base image carried: on 2026-12-12 the host build's warm VM failed on
        # one written on 2026-12-02 by an older build (ejc3/aws#1315).
        rootfs = (HERE.parent.parent / "src/setup/rootfs.rs").read_text()
        self.assertIn('exe.parent()?.join("build-config").join(CONFIG_FILE)', rootfs)
        # It also reads its checkout's path there. The gpu and phone profiles name their kernels by
        # hashing files of the checkout, and the warm VMs start outside it: without the record they
        # stopped at "kernel build_inputs pattern 'kernel/gpu-x86.conf' matched no files".
        self.assertIn('exe.parent()?.join("build-config").join("checkout")', rootfs)
        for build in ("host/build.sh", "renders/build.sh"):
            with self.subTest(build=build), tempfile.TemporaryDirectory(prefix="fleet-install-fcvm-") as directory:
                root = Path(directory)
                release, dest = root / "src/target/release", root / "bin"
                (release / "build-config").mkdir(parents=True)
                dest.mkdir()
                for name in ("fcvm", "fc-agent"):
                    (release / name).write_text("#!/bin/sh\n")
                    (release / name).chmod(0o755)
                (release / "build-config/rootfs-config.toml").write_text("# this build's config\n")
                (release / "build-config/checkout").write_text(str(root / "src"))
                source = (HERE / build).read_text()
                steps = [line for line in source.splitlines()
                         if "target/release" in line and "/usr/local/bin" in line and not line.lstrip().startswith("#")]
                self.assertEqual(len(steps), 1, steps)
                script = "\n".join([
                    "set -euo pipefail",
                    f"HERE={shlex.quote(str((HERE / build).parent))}",
                    f"SRC={shlex.quote(str(root / 'src'))}",
                    'as_user() { bash -c "$1"; }',
                    steps[0].replace("/usr/local/bin", str(dest)),
                ])
                result = subprocess.run(["bash", "-c", script], env={"PATH": "/usr/bin:/bin"},
                                        capture_output=True, text=True, timeout=30)
                self.assertEqual(result.returncode, 0, result.stderr)
                for name in ("fcvm", "fc-agent"):
                    self.assertTrue(os.access(dest / name, os.X_OK), name)
                installed = dest / "build-config/rootfs-config.toml"
                self.assertTrue(installed.is_file(), "no config beside the installed fcvm")
                self.assertEqual(installed.read_text(), "# this build's config\n")
                record = dest / "build-config/checkout"
                self.assertTrue(record.is_file(), "the installed fcvm does not know its checkout")
                self.assertEqual(record.read_text(), str(root / "src"))
                (release / "build-config/checkout").unlink()
                result = subprocess.run(["bash", "-c", script], env={"PATH": "/usr/bin:/bin"},
                                        capture_output=True, text=True, timeout=30)
                self.assertNotEqual(result.returncode, 0, "installed an fcvm without its checkout's record")

    def test_build_user_can_open_only_its_private_warm_log_under_the_actual_preamble(self):
        source = (HERE / "host/build.sh").read_text()
        preamble, _ = source.split('\ncase "$PHASE" in\n', 1)
        warm = [line.strip() for line in source.splitlines()
                if line.strip().startswith('install -o "$U"') and line.endswith('"$L/warm.log"')]
        self.assertEqual(len(warm), 1)
        user = pwd.getpwuid(os.getuid()) if os.getuid() != 0 else pwd.getpwnam("nobody")
        other = pwd.getpwnam("nobody" if user.pw_name != "nobody" else "daemon")
        # The privileged child touches only its own temporary directory. It runs
        # the actual preamble and warm-file install, never a recipe phase.
        fixture = r'''
import json, os, pathlib, stat, subprocess, sys, tempfile
value = json.load(sys.stdin)
uid, gid, other_uid, other_gid = (value[key] for key in ("uid", "gid", "other_uid", "other_gid"))
assert os.geteuid() == 0 and uid != 0 and other_uid not in (0, uid)
with tempfile.TemporaryDirectory(prefix="fleet-warm-log-permissions-") as directory:
    root = pathlib.Path(directory)
    root.chmod(0o755)
    state, logs = root / "state", root / "logs"
    state.mkdir(mode=0o700)
    environment = state / "env"
    environment.write_text("ROOT_ONLY=fixture\n")
    environment.chmod(0o600)
    preamble = "\n".join(line for line in value["preamble"].splitlines() if not line.lstrip().startswith("#"))
    assert preamble.count("/var/lib/fleet-ami") == preamble.count("/var/log/fleet-ami") == 1
    assert preamble.count("U=ubuntu;") == 1
    preamble = preamble.replace("/var/lib/fleet-ami", str(state)).replace("/var/log/fleet-ami", str(logs))
    preamble = preamble.replace("U=ubuntu;", "U=" + value["user"] + ";")
    # The CI identity's primary group need not have the same name as its user.
    preamble = preamble.replace('-g "$U"', '-g ' + str(gid))
    preamble = preamble.replace('"$HERE/../common/steps.sh"', repr(value["steps"]))
    warm = value["warm"].replace('-g "$U"', '-g ' + str(gid))
    script = root / "fixture.sh"
    script.write_text("umask 077\n" + preamble + "\n" + warm + "\nexit 0\n")
    result = subprocess.run(["bash", str(script), "build"], env={"PATH": "/usr/bin:/bin"}, capture_output=True, text=True, timeout=15)
    assert result.returncode == 0, result.stderr
    warm_path, root_log = logs / "warm.log", logs / "build.log"
    def child(code, selected_uid=uid, selected_gid=gid):
        return subprocess.run([sys.executable, "-I", "-c", code], user=selected_uid, group=selected_gid,
            extra_groups=[], cwd="/", env={"PATH": "/usr/bin:/bin"}, capture_output=True, text=True, timeout=10)
    # First reproduce the real failure: the recipe's unprivileged user must open
    # the warm log, rather than only satisfying a mode-string assertion.
    opened = child("open(" + repr(str(warm_path)) + ", 'ab').write(b'warm fixture\\n')")
    assert opened.returncode == 0, opened.stderr
    denied = "import os\nfor path in " + repr([str(root_log), str(environment)]) + ":\n" + \
        " try: open(path, 'rb')\n except PermissionError: pass\n else: raise AssertionError('root file readable')\n" + \
        "try: os.listdir(" + repr(str(logs)) + ")\nexcept PermissionError: pass\nelse: raise AssertionError('root logs listable')\n"
    private = child(denied)
    assert private.returncode == 0, private.stderr
    unrelated = child("open(" + repr(str(warm_path)) + ", 'ab')", other_uid, other_gid)
    assert unrelated.returncode != 0 and "PermissionError" in unrelated.stderr
    assert stat.S_IMODE(logs.stat().st_mode) == 0o710 and logs.stat().st_uid == 0 and logs.stat().st_gid == gid
    assert stat.S_IMODE(warm_path.stat().st_mode) == 0o600 and warm_path.stat().st_uid == uid
    assert stat.S_IMODE(state.stat().st_mode) == 0o700 and stat.S_IMODE(environment.stat().st_mode) == 0o600
print("warm-log-permissions-pass")
'''
        result = subprocess.run(["sudo", "-n", "--", sys.executable, "-I", "-c", fixture],
            input=json.dumps({"preamble": preamble, "warm": warm[0], "user": user.pw_name, "steps": str(HERE / "common/steps.sh"),
                "uid": user.pw_uid, "gid": user.pw_gid, "other_uid": other.pw_uid, "other_gid": other.pw_gid}),
            cwd="/", env={"PATH": "/usr/bin:/bin"}, capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.strip(), "warm-log-permissions-pass")

    def test_parallel_validators_serialize_the_single_concurrency_broker(self):
        boundary = threading.Event()
        entered = threading.Event()
        class Throttled(Exception):
            response = {"Error": {"Code": "TooManyRequestsException"}}

        class ObservedLock:
            def __init__(self):
                self.lock = threading.Lock()
            def __enter__(self):
                if not self.lock.acquire(blocking=False):
                    boundary.set()
                    self.lock.acquire()
                return self
            def __exit__(self, *args):
                self.lock.release()

        class Broker:
            def __init__(self):
                self.active = threading.Lock()
                self.count = 0
                self.overlaps = 0
            def invoke(self, **arguments):
                if not self.active.acquire(blocking=False):
                    self.overlaps += 1
                    boundary.set()
                    raise Throttled()
                self.count += 1
                if self.count == 1:
                    entered.set()
                    if not boundary.wait(timeout=5):
                        self.active.release()
                        raise RuntimeError("the second validator never reached the broker boundary")
                owner = self
                class Payload:
                    # A stream: the body once, then the end.
                    body = b'{"ok":true}'
                    def read(self, limit):
                        if not self.body:
                            return b""
                        body, self.body = self.body, b""
                        owner.active.release()
                        return body
                return {"Payload": Payload()}

        broker = Broker()
        self.driver.broker = broker
        self.driver.call_lock = ObservedLock()
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
            first = executor.submit(self.driver.call, "status")
            self.assertTrue(entered.wait(timeout=5))
            second = executor.submit(self.driver.call, "status")
            results = []
            for future in (first, second):
                try:
                    results.append(future.result(timeout=5))
                except Exception as error:
                    results.append(type(error).__name__)
        self.assertEqual(results, [{"ok": True}, {"ok": True}])
        self.assertEqual(broker.overlaps, 0)
        self.assertEqual(broker.count, 2)

    def test_failed_validator_cancels_a_waiting_peer_and_fences_a_late_launch(self):
        for peer in ("waiting", "late-launch"):
            with self.subTest(peer=peer):
                self.setUp()
                waiting, cleaned = threading.Event(), threading.Event()
                invoke = self.broker.invoke

                def observed(**arguments):
                    request = json.loads(arguments["Payload"])
                    response = invoke(**arguments)
                    if request["action"] == "cleanup" and waiting.is_set():
                        cleaned.set()
                    return response

                def verify(kind, renderer):
                    if kind == "host":
                        self.assertTrue(waiting.wait(timeout=5), "the second validator never started")
                        raise RuntimeError("candidate validation failed")
                    waiting.set()
                    if peer == "late-launch":
                        self.assertTrue(cleaned.wait(timeout=5), "failure did not trigger cleanup")
                        self.driver.launch("tile-verify")
                    else:
                        self.driver.wait(lambda: False)

                def sleep(seconds):
                    if threading.current_thread() is not threading.main_thread():
                        self.assertTrue(cleaned.wait(timeout=5), "failure did not trigger cleanup")
                    self.advance(seconds)

                with patch.object(self.broker, "invoke", side_effect=observed), \
                     patch.object(self.driver, "verify", side_effect=verify), \
                     patch.object(self.driver, "sleep", side_effect=sleep):
                    with self.assertRaises(RuntimeError):
                        self.run_driver()
                self.assertLess(self.now, 200, "a failed peer waited out the paid build deadline")
                self.assertEqual([call["slot"] for call in self.broker.calls if call["action"] == "launch"],
                    ["host-build", "tile-build"], "a validator launched after failure cleanup")
                self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
                self.no_manifest()

    def test_cancelled_cleanup_still_waits_for_actual_termination_with_the_same_deadline(self):
        self.driver.deadline = self.broker.deadline
        with patch.object(self.driver, "install"):
            self.driver.launch("host-build")
        self.driver.cancelled = threading.Event()
        self.driver.cancelled.set()
        invoke = self.broker.invoke
        polls = []

        def delayed(**arguments):
            request = json.loads(arguments["Payload"])
            if request["action"] == "status":
                polls.append(request)
                if len(polls) >= 2:
                    self.broker.slots["host-build"]["state"] = "terminated"
            response = invoke(**arguments)
            if request["action"] == "cleanup":
                self.broker.slots["host-build"]["state"] = "shutting-down"
            return response

        with patch.object(self.broker, "invoke", side_effect=delayed):
            self.driver.cleanup()
        self.assertEqual(len(polls), 2)
        self.assertEqual(self.broker.slots["host-build"]["state"], "terminated")
        self.assertEqual(self.driver.deadline, self.broker.deadline)
        self.assertLess(self.now, self.driver.deadline)

    def test_only_definite_lambda_throttling_retries_within_the_fixed_limit(self):
        class Throttled(Exception):
            response = {"Error": {"Code": "TooManyRequestsException"}}
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            if len(calls) <= 2:
                raise Throttled()
            return {"Payload": io.BytesIO(b'{"ok":true}')}
        self.driver.broker = SimpleNamespace(invoke=invoke)
        self.assertEqual(self.driver.call("status"), {"ok": True})
        self.assertEqual(len(calls), 3)
        self.assertLessEqual(self.now, 160)

    def test_throttle_retries_stop_at_sixty_seconds_or_the_build_deadline(self):
        class Throttled(Exception):
            response = {"Error": {"Code": "TooManyRequestsException"}}
        for deadline in (0, 101):
            with self.subTest(deadline=deadline):
                self.setUp()
                calls = []
                def invoke(**arguments):
                    calls.append(arguments)
                    raise Throttled()
                self.driver.broker = SimpleNamespace(invoke=invoke)
                self.driver.deadline = deadline
                with self.assertRaises(Throttled):
                    self.driver.call("status")
                self.assertGreater(len(calls), 1)
                self.assertLessEqual(self.now, deadline or 160)

    def test_a_lost_connection_on_a_status_read_is_asked_again(self):
        # botocore's ConnectionClosedError carries response=None, not a missing attribute: the
        # 2026-12-18 and 12-19 builds died polling the seal command on exactly that.
        ConnectionClosed = botocore_error("ConnectionClosedError", BotocoreHTTPClientError)
        for action, arguments in (("status", ()), ("command_status", ("host-build", "0" * 8 + "-0000-0000-0000-" + "0" * 12))):
            with self.subTest(action=action):
                self.setUp()
                calls = []
                def invoke(**arguments):
                    calls.append(arguments)
                    if len(calls) <= 2:
                        raise ConnectionClosed("Connection was closed before we received a valid response")
                    return {"Payload": io.BytesIO(b'{"ok":true}')}
                self.driver.broker = SimpleNamespace(invoke=invoke)
                self.assertEqual(self.driver.call(action, *arguments), {"ok": True})
                self.assertEqual(len(calls), 3)

    def test_a_status_read_is_asked_again_only_for_transport_errors(self):
        # The positive list: botocore's ConnectionError and HTTPClientError (and subclasses) and OSError.
        # Anything else without an AWS code (a credentials error, a bug's TypeError) fails at once
        # instead of after the 60 s window.
        NoCredentials = botocore_error("NoCredentialsError", response=None)
        ReadTimeout = botocore_error("ReadTimeoutError", BotocoreHTTPClientError)
        IncompleteRead = botocore_error("IncompleteReadError", response=None)
        CredentialRetrieval = botocore_error("CredentialRetrievalError", response=None)
        lost = {"connection": BotocoreConnectionError("closed"), "http client": ReadTimeout("timed out"),
                "os": OSError("reset"), "incomplete read": IncompleteRead("short body"),
                "credential retrieval": CredentialRetrieval("metadata service")}
        other = {"no credentials": NoCredentials("none"), "type error": TypeError("bug"),
                 # same name, but not botocore's
                 "foreign ConnectionError": type("ConnectionError", (Exception,), {"response": None})("x")}
        for kind, error in {**lost, **other}.items():
            with self.subTest(kind=kind):
                self.setUp()
                calls = []
                def invoke(**arguments):
                    calls.append(arguments)
                    if len(calls) == 1:
                        raise error
                    return {"Payload": io.BytesIO(b'{"ok":true}')}
                self.driver.broker = SimpleNamespace(invoke=invoke)
                if kind in lost:
                    self.assertEqual(self.driver.call("status"), {"ok": True})
                    self.assertEqual(len(calls), 2)
                else:
                    with self.assertRaises(type(error)):
                        self.driver.call("status")
                    self.assertEqual(len(calls), 1)

    def test_a_status_read_that_times_out_after_the_read_timeout_is_asked_again(self):
        # The client's read_timeout is 60 s, as long as the retry window: a window counted from the
        # first send had closed by the time the timeout surfaced, so the read was never asked again.
        ReadTimeout = botocore_error("ReadTimeoutError", BotocoreHTTPClientError)
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            if len(calls) == 1:
                self.now += 60
                raise ReadTimeout("Read timeout on endpoint URL")
            return {"Payload": io.BytesIO(b'{"ok":true}')}
        self.driver.broker = SimpleNamespace(invoke=invoke)
        self.assertEqual(self.driver.call("status"), {"ok": True})
        self.assertEqual(len(calls), 2)

    def test_a_status_body_cut_short_is_asked_again(self):
        # A body cut short after some bytes: botocore's StreamingBody returns the bytes it has and
        # raises IncompleteReadError only on the read that finds the end.
        IncompleteRead = botocore_error("IncompleteReadError", response=None)
        class ShortBody:
            def __init__(self):
                self.parts = [b'{"ok":tr']
            def read(self, amount=None):
                if self.parts:
                    return self.parts.pop()
                raise IncompleteRead("Expected 100 bytes, got 8")
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            return {"Payload": ShortBody() if len(calls) == 1 else io.BytesIO(b'{"ok":true}')}
        self.driver.broker = SimpleNamespace(invoke=invoke)
        self.assertEqual(self.driver.call("status"), {"ok": True})
        self.assertEqual(len(calls), 2)

    def test_a_slow_first_failure_after_the_build_deadline_is_not_asked_again(self):
        # The window is min(first failure + 60 s, the build deadline): a read that times out past
        # the deadline is raised, not retried.
        ReadTimeout = botocore_error("ReadTimeoutError", BotocoreHTTPClientError)
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            self.now += 60
            raise ReadTimeout("Read timeout on endpoint URL")
        self.driver.broker = SimpleNamespace(invoke=invoke)
        self.driver.deadline = self.now + 30
        with self.assertRaises(ReadTimeout):
            self.driver.call("status")
        self.assertEqual(len(calls), 1)

    def test_a_status_reply_without_a_payload_is_invoked_once(self):
        # KeyError is an answer (a malformed reply), not a lost connection.
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            return {}
        self.driver.broker = SimpleNamespace(invoke=invoke)
        with self.assertRaises(KeyError):
            self.driver.call("status")
        self.assertEqual(len(calls), 1)

    def test_a_status_read_the_broker_answered_is_not_asked_again(self):
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            return {"FunctionError": "Unhandled", "Payload": io.BytesIO(b'{}')}
        self.driver.broker = SimpleNamespace(invoke=invoke)
        with self.assertRaises(RuntimeError):
            self.driver.call("status")
        self.assertEqual(len(calls), 1)

    def test_a_lost_connection_on_an_action_raises_itself_once(self):
        ConnectionClosed = botocore_error("ConnectionClosedError", BotocoreHTTPClientError)
        for action in ("launch", "reboot", "stop", "start", "seal", "cleanup", "credentials"):
            with self.subTest(action=action):
                self.setUp()
                calls = []
                def invoke(**arguments):
                    calls.append(arguments)
                    raise ConnectionClosed("Connection was closed before we received a valid response")
                self.driver.broker = SimpleNamespace(invoke=invoke)
                with self.assertRaises(ConnectionClosed):
                    self.driver.call(action, None if action == "cleanup" else "host-build")
                self.assertEqual(len(calls), 1)

    def test_a_status_read_refused_or_unreadable_is_not_asked_again(self):
        class Denied(Exception):
            response = {"Error": {"Code": "AccessDeniedException"}}
        for failure in ("denied", "unparsable", "refused"):
            with self.subTest(failure=failure):
                self.setUp()
                calls = []
                def invoke(**arguments):
                    calls.append(arguments)
                    if failure == "denied":
                        raise Denied()
                    return {"Payload": io.BytesIO(b"not json" if failure == "unparsable" else b'{"status":"refused"}')}
                self.driver.broker = SimpleNamespace(invoke=invoke)
                with self.assertRaises((Denied, ValueError, RuntimeError)):
                    self.driver.call("status")
                self.assertEqual(len(calls), 1)

    def test_a_status_answer_lost_while_reading_it_is_asked_again(self):
        calls = []
        def invoke(**arguments):
            calls.append(arguments)
            if len(calls) <= 2:
                def read(limit):
                    raise ConnectionResetError("response body lost")
                return {"Payload": SimpleNamespace(read=read)}
            return {"Payload": io.BytesIO(b'{"ok":true}')}
        self.driver.broker = SimpleNamespace(invoke=invoke)
        self.assertEqual(self.driver.call("status"), {"ok": True})
        self.assertEqual(len(calls), 3)

    def test_unknown_transport_and_executed_function_errors_are_never_replayed(self):
        for failure in ("transport", "function", "payload"):
            with self.subTest(failure=failure):
                self.setUp()
                calls = []
                def invoke(**arguments):
                    calls.append(arguments)
                    if failure == "transport":
                        raise TimeoutError("response lost after execution")
                    if failure == "function":
                        return {"FunctionError": "Unhandled", "Payload": io.BytesIO(b'{}')}
                    def read(limit):
                        raise ConnectionResetError("response body lost after execution")
                    return {"Payload": SimpleNamespace(read=read)}
                self.driver.broker = SimpleNamespace(invoke=invoke)
                with self.assertRaises((RuntimeError, TimeoutError, ConnectionResetError)):
                    self.driver.call("launch", "host-build")
                self.assertEqual(len(calls), 1)

    def test_retries_obey_the_earliest_deadline_and_stop_when_the_build_is_cancelled(self):
        # One rule for every caller of call(): the retry window ends at the earliest of the first
        # failure + 60 s, the build deadline and the command's own deadline, is rechecked after
        # the backoff, and a slot's own retries stop once the build is cancelled. The status
        # reads cleanup makes (no slot) go on.
        ConnectionClosed = botocore_error("ConnectionClosedError", BotocoreHTTPClientError)
        command = "0" * 8 + "-0000-0000-0000-" + "0" * 12
        def lost_then_ok(calls, hook=lambda: None):
            def invoke(**arguments):
                calls.append(arguments)
                hook()
                if len(calls) == 1:
                    raise ConnectionClosed("Connection was closed before we received a valid response")
                return {"Payload": io.BytesIO(b'{"ok":true}')}
            return invoke
        def command_deadline():
            # lost 310 s into a 300 s command: the retry may not run past the command's deadline
            self.driver.deadline = self.now + 3600
            calls = []
            def invoke(**arguments):
                calls.append(arguments)
                self.now += 310
                raise ConnectionClosed("Connection was closed before we received a valid response")
            self.driver.broker = SimpleNamespace(invoke=invoke)
            with self.assertRaises(ConnectionClosed):
                self.driver.call("command_status", "host-build", command, until=self.now + 300)
            return len(calls)
        def late_wakeup():
            # a delayed wakeup after the backoff lands past the deadline: no further request
            self.driver.deadline = self.now + 1
            self.driver.sleep = lambda seconds: self.advance(seconds + 1)
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls))
            with self.assertRaises(ConnectionClosed):
                self.driver.call("status")
            return len(calls)
        def late_wakeup_command():
            self.driver.deadline = self.now + 3600
            self.driver.sleep = lambda seconds: self.advance(seconds + 10)
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls))
            with self.assertRaises(ConnectionClosed):
                self.driver.call("command_status", "host-build", command, until=self.now + 5)
            return len(calls)
        def cancelled_slot_read():
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls, self.driver.cancelled.set))
            with self.assertRaises((ConnectionClosed, RuntimeError)):
                self.driver.call("command_status", "host-build", command)
            return len(calls)
        def cancelled_slot_status():
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls, self.driver.cancelled.set))
            with self.assertRaises(ConnectionClosed):
                self.driver.call("status", "host-build")
            return len(calls)
        def cancelled_cleanup_status():
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls, self.driver.cancelled.set))
            self.assertEqual(self.driver.call("status"), {"ok": True})
            return len(calls)
        def first_poll_past_the_deadline():
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls))
            with self.assertRaises(TimeoutError):
                self.driver.call("command_status", "host-build", command, until=self.now - 1)
            return len(calls)
        def waiting_for_the_turn():
            calls = []
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls))
            held, release = threading.Event(), threading.Event()
            def hold():
                with self.driver.call_lock:
                    held.set()
                    release.wait(120)
            holder = threading.Thread(target=hold)
            holder.start()
            held.wait(120)
            try:
                with self.assertRaises(TimeoutError):
                    self.driver.call("command_status", "host-build", command, until=self.now + 1)
            finally:
                release.set()
                holder.join()
            return len(calls)
        def cancelled_during_the_backoff():
            calls = []
            self.driver.sleep = lambda seconds: (self.driver.cancelled.set(), self.advance(seconds))
            self.driver.broker = SimpleNamespace(invoke=lost_then_ok(calls))
            with self.assertRaises((ConnectionClosed, RuntimeError)):
                self.driver.call("status", "host-build")
            return len(calls)
        for name, work, calls in (("the first poll past the command's deadline", first_poll_past_the_deadline, 0),
                                  ("the wait for the broker's turn", waiting_for_the_turn, 0),
                                  ("cancelled during the backoff", cancelled_during_the_backoff, 1),
                                  ("the command's deadline", command_deadline, 1),
                                  ("a late wakeup, build deadline", late_wakeup, 1),
                                  ("a late wakeup, command deadline", late_wakeup_command, 1),
                                  ("a cancelled slot read", cancelled_slot_read, 1),
                                  ("a cancelled slot status", cancelled_slot_status, 1),
                                  ("the cleanup's status reads", cancelled_cleanup_status, 2)):
            with self.subTest(name):
                self.setUp()
                self.assertEqual(work(), calls)

    def test_shell_passes_its_command_deadline_to_every_poll(self):
        self.driver.instances["host-build"] = "i-" + "0" * 17
        self.driver.deadline = self.now + 100000
        sent = {"Command": {"CommandId": "0" * 8 + "-0000-0000-0000-" + "0" * 12}}
        self.driver.worker = SimpleNamespace(client=lambda *a: SimpleNamespace(send_command=lambda **k: sent))
        polls = []
        def call(action, slot=None, command_id=None, **options):
            polls.append(options)
            return {"status": "Success", "response_code": 0, "standard_output": ""}
        with patch.object(self.driver, "call", side_effect=call):
            self.driver.shell("host-build", "true", limit=300)
            self.driver.shell("host-build", "true")
        self.assertEqual(polls, [{"until": 100 + 300}, {"until": None}])

    def test_every_json_record_goes_through_one_writer(self):
        class Slow(io.StringIO):
            def write(output, text):
                time.sleep(0.0005)
                return super().write(text)
        driver = self.driver
        driver.deadline = self.now + 100000
        driver.builder_prefixes["host-build"] = "builders/example/"
        output = Slow()
        stop, started = threading.Event(), threading.Event()
        def stages():
            while not stop.is_set():
                with driver.timed("host-build", "launch"):
                    pass
                started.set()
        def receipt(slot, action, *arguments, **options):
            return {"sha256": "8" * 64, "version_id": "v1", "size": 1}
        thread = threading.Thread(target=stages)
        with patch.object(driver, "guest", side_effect=receipt), contextlib.redirect_stdout(output):
            thread.start()
            started.wait(120)
            for _ in range(40):
                driver.archive_phase("host-build", "host", "prep", failed=False)
            stop.set()
            thread.join()
        records = [json.loads(line) for line in output.getvalue().splitlines()]
        self.assertGreaterEqual(sum("factoryStage" in record for record in records), 1)
        self.assertEqual(sum("phaseLog" in record for record in records), 40)
        self.assertEqual(sum("phaseSteps" in record for record in records), 40)

    def test_a_failed_validation_is_not_reported_as_a_passed_stage(self):
        self.worker.bad_proof = "guard"
        output = io.StringIO()
        with contextlib.redirect_stdout(output), self.assertRaises(RuntimeError):
            self.run_driver()
        rows = [row["factoryStage"] for row in map(json.loads, output.getvalue().splitlines()) if "factoryStage" in row]
        verifies = [row for row in rows if row["stage"] == "verify"]
        self.assertTrue(verifies)
        self.assertEqual([row["ok"] for row in verifies], [False] * len(verifies))

    def test_a_failed_archive_is_reported_as_a_failed_stage_and_does_not_fail_the_build(self):
        self.worker.fail_command = ("host-build", "export-diagnostics")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = self.run_driver()
        rows = [row["factoryStage"] for row in map(json.loads, output.getvalue().splitlines()) if "factoryStage" in row]
        archives = [row for row in rows if row["stage"] == "archive" and row["slot"] == "host-build"]
        self.assertTrue(archives)
        self.assertEqual({row["ok"] for row in archives}, {False})
        tile = [row for row in rows if row["stage"] == "archive" and row["slot"] == "tile-build"]
        self.assertEqual({row["ok"] for row in tile}, {True}, "the other builder archived")
        self.assertIn("images", result)

    def test_a_failed_phase_stops_the_other_side_before_its_archive_timing_row(self):
        class Output(io.StringIO):
            def write(output, text):
                if ('"stage": "archive"' in text and '"slot": "host-build"' in text) \
                        or ('"phase"' in text and '"kind": "host"' in text):
                    archived.append(self.driver.cancelled.is_set())
                return super().write(text)
        archived = []
        self.worker.fail_command = ("host-build", "host/build.sh prep")
        with contextlib.redirect_stdout(Output()), self.assertRaises(RuntimeError):
            self.run_driver()
        self.assertEqual(archived, [True] * 3, "the failed phase's archive rows wait for the stop")

    def test_a_failed_stage_is_timed_before_it_waits_for_the_output_lock(self):
        test = self
        class Contended:
            def __init__(self):
                self.lock = threading.Lock()
            def __enter__(self):
                test.now += 20      # another thread is printing
                self.lock.acquire()
            def __exit__(self, *arguments):
                self.lock.release()
        self.driver.stage_lock = Contended()
        with self.assertRaises(ValueError):
            with self.driver.timed("host-build", "launch"):
                self.now += 1
                raise ValueError("failed")
        self.assertEqual(self.driver.failed_stages[0][3], 1)

    def test_failed_recipe_is_not_retried_or_published_and_logs_stay_private(self):
        self.worker.fail_phase = True
        with self.assertRaisesRegex(RuntimeError, "isolated builder command failed") as error:
            self.run_driver()
        self.assertNotIn("secret", str(error.exception))
        # both builders may launch before the failure stops the other; none is replaced
        launched = [call["slot"] for call in self.broker.calls if call["action"] == "launch"]
        self.assertEqual(len(launched), len(set(launched)))
        self.assertLessEqual(set(launched), {"host-build", "tile-build"})
        self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
        self.no_manifest()

    def test_a_build_side_stalled_past_the_deadline_cannot_hold_the_cleanup(self):
        # Codex on #1802: a host build stalled before its renderer export held the pair, and so
        # run()'s cleanup, past the deadline. The pair waits only until the deadline.
        stall = threading.Event()
        original = self.driver.build_host
        def stalled(renderer_ready=None):
            stall.wait(30)
            return original(renderer_ready)
        self.broker.deadline = self.now + 3600
        with patch.object(self.driver, "build_host", side_effect=stalled), \
                patch.object(self.driver, "remaining", side_effect=lambda cleanup=False: 1):
            started = time.monotonic()
            with self.assertRaisesRegex(RuntimeError, "deadline"):
                self.driver.build_pair()
            self.assertLess(time.monotonic() - started, 10)
        stall.set()

    def test_a_failure_beside_a_stalled_side_is_the_one_raised(self):
        # Codex on #1802: the tile's prep failed while the host stalled, and the deadline error
        # hid the failure.
        stall = threading.Event()
        def stalled(renderer_ready=None):
            stall.wait(30)
        def broken():
            raise ValueError("tile prep failed")
        with patch.object(self.driver, "build_host", side_effect=stalled), \
                patch.object(self.driver, "build_tile_prep", side_effect=broken), \
                patch.object(self.driver, "remaining", side_effect=lambda cleanup=False: 1):
            with self.assertRaisesRegex(ValueError, "tile prep failed"):
                self.driver.build_pair()
        stall.set()

    def test_failed_phase_archives_metadata_before_cleanup_without_repeating_the_phase(self):
        self.worker.fail_phase = "host/build.sh build"
        original = self.driver.guest
        def guest_call(slot, action, *arguments, **options):
            if action == "export-diagnostics" and slot == "host-build":
                self.assertEqual(self.broker.slots[slot]["state"], "running")
                self.assertIn(arguments, [(CONFIG["bucket"], self.driver.builder_prefixes[slot],
                    CONFIG["asset_region"], "host", phase) for phase in ("prep", "build")])
                self.assertEqual(options, {"limit": pipeline.ARCHIVE_SECONDS})
            return original(slot, action, *arguments, **options)
        output = io.StringIO()
        with patch.object(self.driver, "guest", side_effect=guest_call), contextlib.redirect_stdout(output):
            with self.assertRaisesRegex(RuntimeError, "isolated builder command failed"):
                self.run_driver()
        host = self.broker.slots["host-build"]["instance_id"]
        commands = [item["Parameters"]["commands"][0] for item in self.worker.commands if item["InstanceIds"] == [host]]
        self.assertEqual(sum("host/build.sh build" in text for text in commands), 1)
        self.assertEqual(sum("export-diagnostics" in text for text in commands), 2)   # prep, then build
        self.assertEqual(sum("export-steps" in text for text in commands), 2)
        rows = phase_rows(output.getvalue())
        self.assertIn({"factoryStepFailed": {"slot": "host-build", "step": "build"}}, rows)
        rows = [row for row in rows if next(iter(row.values())).get("kind") == "host"]
        self.assertEqual([next(iter(row)) for row in rows], ["phaseLog", "phaseSteps", "phaseDiagnostics", "phaseSteps"])
        self.assertEqual(rows[-2:], [
            {"phaseDiagnostics": {"kind": "host", "phase": "build", "sha256": "8" * 64, "version_id": "diagnostics-v1", "size": 123}},
            {"phaseSteps": {"kind": "host", "phase": "build", "sha256": "9" * 64, "version_id": "steps-v1", "size": 45}}])
        # Only the failed phase's log receipt is the row the factory's failure report reads.
        self.assertEqual([row["phaseDiagnostics"]["phase"] for row in rows if "phaseDiagnostics" in row], ["build"])
        self.assertNotIn("private-log-canary", output.getvalue())
        self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
        self.no_manifest()

    def test_a_failure_names_its_slot_and_step_once(self):
        for slot, command, step in (("host-build", "pip --isolated install", "install"),
                                    ("tile-build", "--with-new-pkgs upgrade", "security-update"),
                                    ("tile-build", "tile/build.sh prep", "prep"),
                                    ("host-build", "pipeline_guest.py export-renderer", "export-renderer"),
                                    ("host-build", "host/build.sh bake", "bake"),
                                    ("host-build", "pipeline_guest.py export-store", "export-store"),
                                    ("tile-build", "pipeline_guest.py seal", "seal"),
                                    ("host-verify", "pipeline_guest.py verify", "verify")):
            with self.subTest(slot=slot, step=step):
                self.setUp()
                self.worker.fail_command = (slot, command)
                output = io.StringIO()
                with contextlib.redirect_stdout(output), self.assertRaisesRegex(RuntimeError, "isolated builder command failed"):
                    self.run_driver()
                rows = phase_rows(output.getvalue())
                self.assertEqual([row for row in rows if "factoryStepFailed" in row],
                                 [{"factoryStepFailed": {"slot": slot, "step": step}}])

    def test_a_failure_stops_the_other_side_before_it_is_reported(self):
        # The report was printed first, and in that time the tile build launched its instance: 8 of 60
        # runs of test_artifact_versions_are_immutable_and_an_uncertain_copy_is_not_replayed.
        class Output(io.StringIO):
            def write(output, text):
                if "factoryStepFailed" in text:
                    stopped.append(self.driver.cancelled.is_set())
                return super().write(text)
        for slot, command in (("host-build", "host/build.sh prep"), ("tile-build", "tile/build.sh prep"),
                              ("host-verify", "pipeline_guest.py verify")):
            with self.subTest(slot=slot):
                self.setUp()
                stopped, output = [], Output()
                self.worker.fail_command = (slot, command)
                with contextlib.redirect_stdout(output), self.assertRaises(RuntimeError):
                    self.run_driver()
                rows = phase_rows(output.getvalue())
                self.assertEqual([row["factoryStepFailed"]["slot"] for row in rows if "factoryStepFailed" in row], [slot])
                self.assertEqual(stopped, [True], "the failure report is written after the stop")

    def test_the_side_that_is_reported_is_the_side_whose_error_is_raised(self):
        # Codex on #2749: the tile failed between the host's error and its report, and was reported.
        reporting, report = threading.Event(), self.driver.report_failure

        def host(renderer_ready=None):
            raise ValueError("host failed")

        def tile():
            reporting.wait(10)
            raise ValueError("tile failed")

        def slow_report(slot):
            if slot == "host-build":
                reporting.set()
                time.sleep(0.3)
            report(slot)
        output = io.StringIO()
        with patch.object(self.driver, "build_host", side_effect=host), patch.object(self.driver, "build_tile_prep", side_effect=tile), \
                patch.object(self.driver, "report_failure", side_effect=slow_report), \
                patch.object(self.driver, "remaining", side_effect=lambda cleanup=False: 30), contextlib.redirect_stdout(output):
            with self.assertRaisesRegex(ValueError, "host failed"):
                self.driver.build_pair()
        self.assertEqual([json.loads(line)["factoryStepFailed"]["slot"] for line in output.getvalue().splitlines()], ["host-build"])

    def test_a_build_scripts_last_word_names_the_line_that_failed(self):
        # The factory's report (ejc3/aws dispatch.py PHASE_FAILED) reads the exit status and the line. Each
        # script's own traps run here on each way a phase ends early.
        ways = {"a function": 'as_user "exit 3"', "a command": "false", "an exit": '[ -d /nonexistent ] || { echo gone; exit 4; }',
                "an assignment": 'X=$(as_user "exit 5"); echo "$X"', "a pipeline": "echo x | grep -q y | cat",
                "a loop's return": "again", "a missing program": 'bash /nonexistent.sh "$(as_user "echo hi")"',
                "an unset name": 'echo "$NOT_SET_ANYWHERE"', "a killed child": "bash -c 'kill -9 $$'"}
        for script in ("host", "renders", "tile"):
            lines = (HERE / script / "build.sh").read_text().splitlines()
            traps = "\n".join(line for line in lines if line.startswith("trap ") or line == "PHASE_LINE=0")
            self.assertEqual(traps.count("trap "), 2, traps)
            for way, command in ways.items():
                with self.subTest(script=script, way=way), tempfile.TemporaryDirectory() as state:
                    source = "\n".join(["#!/bin/bash", "set -euo pipefail", "PHASE=build", "S=" + state, "bg_stop() { true; }",
                        ". " + shlex.quote(str(HERE / "common/steps.sh")), "steps_start",
                        'as_user() { bash -c "$1"; }', "again() { while true; do break; done; [ 1 = 2 ] || { echo bad; return 1; }; }",
                        traps, "false || true", 'if as_user "exit 2"; then echo unexpected; fi', "case $PHASE in", "build)",
                        "  step store", '  as_user "true"', "  step compile", "  " + command, "  echo unreached ;;", "esac"]) + "\n"
                    path = Path(state) / "build.sh"
                    path.write_text(source)
                    ran = subprocess.run(["bash", str(path)], capture_output=True, text=True, timeout=30)
                    self.assertNotEqual(ran.returncode, 0)
                    self.assertNotIn("unreached", ran.stdout)
                    want = source.splitlines().index("  " + command) + 1
                    self.assertEqual(ran.stdout.splitlines()[-1], f"PHASE build FAILED (exit {ran.returncode}) at line {want}")
                    self.assertTrue((Path(state) / "build.failed").exists())
                    # The step open when the phase failed is written with its time so far, marked failed.
                    data = (Path(state) / "build.steps").read_bytes()
                    store, compile_, total = data.decode().splitlines()
                    self.assertRegex(store, r"^STEP store start=\d+ seconds=\d+$")
                    self.assertRegex(compile_, r"^STEP compile start=\d+ seconds=\d+ failed$")
                    self.assertRegex(total, rf"^PHASE build start=\d+ seconds=\d+ exit={ran.returncode}$")
                    self.assertEqual(guest.phase_steps("host", "build", data), data)

    def test_a_phase_s_steps_cover_it_with_no_gaps(self):
        # The real helper and each script's real traps, on a phase that succeeds.
        for script in ("host", "renders", "tile"):
            lines = (HERE / script / "build.sh").read_text().splitlines()
            traps = "\n".join(line for line in lines if line.startswith("trap ") or line == "PHASE_LINE=0")
            with self.subTest(script=script), tempfile.TemporaryDirectory() as state:
                (Path(state) / "build.steps").write_text("STEP stale start=1 seconds=1\n")
                source = "\n".join(["#!/bin/bash", "set -euo pipefail", "PHASE=build", "S=" + state, "bg_stop() { true; }",
                    ". " + shlex.quote(str(HERE / "common/steps.sh")), "steps_start", traps,
                    "step store", "true", "step compile", "true", "step warm", "echo done"]) + "\n"
                path = Path(state) / "build.sh"
                path.write_text(source)
                ran = subprocess.run(["bash", str(path)], capture_output=True, text=True, timeout=30)
                self.assertEqual((ran.returncode, ran.stdout), (0, "done\n"), ran.stderr)
                data = (Path(state) / "build.steps").read_bytes()
                self.assertEqual(guest.phase_steps("host", "build", data), data)
                *steps, total = [line.split() for line in data.decode().splitlines()]
                self.assertEqual([row[1] for row in steps], ["store", "compile", "warm"])
                number = lambda row, key: int(next(word for word in row if word.startswith(key + "="))[len(key) + 1:])
                at = number(total, "start")
                for row in steps:
                    self.assertEqual(len(row), 4, "a step of a successful phase is not marked failed")
                    self.assertEqual(number(row, "start"), at)
                    at += number(row, "seconds")
                self.assertEqual(at, number(total, "start") + number(total, "seconds"))
                self.assertEqual(total[-1], "exit=0")

    def test_every_build_phase_is_marked_by_its_named_steps(self):
        """Each case arm opens with a step, so the steps cover the phase, and the names each phase
        marks are exactly those pipeline_guest.py lets leave the builder for it."""
        for kind in ("host", "renders", "tile"):
            source = (HERE / kind / "build.sh").read_text()
            self.assertIn('. "$HERE/../common/steps.sh"\nsteps_start\n', source)
            self.assertIn("; steps_end $rc || true' EXIT", source)
            body = source.split('\ncase "$PHASE" in\n', 1)[1].split("\nesac\n", 1)[0]
            arms = re.findall(r"^([a-z]+)\)\n(.*?)^  ;;$", body, re.S | re.M)
            self.assertEqual({name for name, _ in arms} >= guest.PHASES[kind], True)
            marked = 0
            for name, text in arms:
                with self.subTest(kind=kind, phase=name):
                    code = [line for line in text.splitlines() if line.strip() and not line.lstrip().startswith("#")]
                    self.assertRegex(code[0], r"^  step [a-z][a-z0-9-]*$", "the arm's first command is not a step")
                    steps = re.findall(r"^  step ([a-z][a-z0-9-]*)$", text, re.M)
                    marked += len(steps)
                    self.assertEqual(len(steps), len(set(steps)), "a step name is used twice in one phase")
                    if name in guest.PHASES[kind]:
                        self.assertEqual(set(steps), guest.PHASE_STEPS[kind, name])
            self.assertEqual(marked, len(re.findall(r"^\s*step ", source, re.M)), "a step outside a phase's arm")
        self.assertEqual({key[0] for key in guest.PHASE_STEPS}, set(guest.PHASES))
        self.assertEqual(set(guest.PHASE_STEPS), {(kind, phase) for kind, phases in guest.PHASES.items() for phase in phases})

    def test_diagnostics_failure_preserves_the_original_phase_exception(self):
        error = getattr(pipeline, "BuilderCommandFailed", RuntimeError)("the isolated builder command failed")
        self.driver.builder_prefixes["host-build"] = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        output = io.StringIO()
        with patch.object(self.driver, "shell", side_effect=error), \
             patch.object(self.driver, "guest", side_effect=RuntimeError("private-error-canary")) as export, \
             contextlib.redirect_stdout(output):
            with self.assertRaises(RuntimeError) as caught:
                self.driver.phase("host-build", "host", "build")
            self.driver.print_failed_stages()    # run() prints a failed phase's receipts when it ends
        self.assertIs(caught.exception, error)
        self.assertNotIn("private-error-canary", output.getvalue())
        self.assertEqual(phase_rows(output.getvalue()),
            [{"phaseDiagnostics": {"kind": "host", "phase": "build", "archived": False}},
             {"phaseSteps": {"kind": "host", "phase": "build", "archived": False}}])
        self.assertEqual(export.call_count, 2)

    def test_a_successful_phase_archives_its_whole_log_and_step_times(self):
        prefix = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        self.driver.builder_prefixes["host-build"] = prefix
        self.driver.deadline = 9100
        receipts = {"export-diagnostics": {"sha256": "8" * 64, "size": 1024**3, "version_id": "log-v1"},
                    "export-steps": {"sha256": "9" * 64, "size": 45, "version_id": "steps-v1"}}
        output = io.StringIO()
        with patch.object(self.driver, "shell") as shell, contextlib.redirect_stdout(output), \
             patch.object(self.driver, "guest", side_effect=lambda slot, action, *arguments, limit: receipts[action]) as export:
            self.driver.phase("host-build", "host", "build")
        # The previous build's step file goes before the phase runs, so it cannot stand for this one.
        # The log is emptied first, so whatever fails, the archived log is this phase's, never the last one's.
        self.assertEqual(shell.call_args.args[1],
            "{ rm -f /var/lib/fleet-ami/build.steps\nbash " + f"{pipeline.REMOTE}/fleet/ami/host/build.sh build; }} "
            + "> /var/log/fleet-image-phase.log 2>&1")
        self.assertEqual([item.args for item in export.call_args_list],
            [("host-build", action, CONFIG["bucket"], prefix, CONFIG["asset_region"], "host", "build")
             for action in ("export-diagnostics", "export-steps")])
        # Not phaseDiagnostics: the factory's failure report takes the last such row as the failed phase.
        self.assertEqual(phase_rows(output.getvalue()),
            [{"phaseLog": {"kind": "host", "phase": "build", **receipts["export-diagnostics"]}},
             {"phaseSteps": {"kind": "host", "phase": "build", **receipts["export-steps"]}}])

    def test_an_archive_failure_never_fails_a_successful_phase(self):
        self.driver.builder_prefixes["host-build"] = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        self.driver.deadline = 9100
        for failure in (RuntimeError("private-error-canary"), {"sha256": "8" * 64, "size": 1024**3 + 1, "version_id": "v"}):
            attempted = []
            def export(slot, action, *arguments, limit):
                attempted.append(action)
                if isinstance(failure, Exception):
                    raise failure
                return failure
            output = io.StringIO()
            with self.subTest(failure=type(failure).__name__), patch.object(self.driver, "shell"), \
                 patch.object(self.driver, "guest", side_effect=export), contextlib.redirect_stdout(output):
                self.driver.phase("host-build", "host", "build")
            # Both archives were tried, and each failure was reported without failing the phase.
            self.assertEqual(attempted, ["export-diagnostics", "export-steps"])
            self.assertEqual(phase_rows(output.getvalue()),
                [{"phaseLog": {"kind": "host", "phase": "build", "archived": False}},
                 {"phaseSteps": {"kind": "host", "phase": "build", "archived": False}}])

    def hanging_archives(self):
        """A builder whose phase command succeeds and whose archive commands stay InProgress."""
        instance = "i-" + "a" * 17
        self.broker.slots["host-build"] = {"instance_id": instance, "state": "running", "boot": 1}
        self.driver.instances["host-build"] = instance
        self.driver.builder_prefixes["host-build"] = "builders/arn:aws:ec2:us-east-1:111111111111:instance/" + instance + "/"
        original = self.broker.invoke
        def invoke(**arguments):
            request = json.loads(arguments["Payload"])
            response = original(**arguments)
            if request["action"] == "command_status":
                sent = self.worker.commands[int(request["command_id"].rsplit("-", 1)[1]) - 1]
                if "export-" in sent["Parameters"]["commands"][0]:
                    value = json.loads(response["Payload"].read())
                    value["status"], value["response_code"] = "InProgress", None
                    response["Payload"] = io.BytesIO(json.dumps(value).encode())
            return response
        return patch.object(self.broker, "invoke", side_effect=invoke)

    def test_a_hung_archive_keeps_the_rest_of_the_build_s_time(self):
        self.driver.deadline = 9100
        output = io.StringIO()
        with self.hanging_archives(), contextlib.redirect_stdout(output):
            self.driver.phase("host-build", "host", "build")
        # Each archive gives up after its own limit, not the build's: the build keeps its time.
        self.assertLessEqual(self.now, 100 + 10 + 2 * pipeline.ARCHIVE_SECONDS + 20)
        self.assertGreater(self.driver.remaining(), 9100 - 100 - 10 - 2 * pipeline.ARCHIVE_SECONDS - 20)
        exports = [item for item in self.worker.commands if "export-" in item["Parameters"]["commands"][0]]
        self.assertEqual([item["Parameters"]["executionTimeout"] for item in exports],
                         [[str(pipeline.ARCHIVE_SECONDS)]] * 2)
        self.assertEqual(phase_rows(output.getvalue()),
            [{"phaseLog": {"kind": "host", "phase": "build", "archived": False}},
             {"phaseSteps": {"kind": "host", "phase": "build", "archived": False}}])

    def test_a_successful_phase_skips_its_archive_without_time_for_it(self):
        self.driver.deadline = self.now + pipeline.ARCHIVE_SECONDS  # the phase itself finishes at once here
        output = io.StringIO()
        with self.hanging_archives(), contextlib.redirect_stdout(output):
            self.driver.phase("host-build", "host", "build")
        self.assertFalse(any("export-" in item["Parameters"]["commands"][0] for item in self.worker.commands))
        self.assertEqual(phase_rows(output.getvalue()),
            [{"phaseLog": {"kind": "host", "phase": "build", "archived": False}},
             {"phaseSteps": {"kind": "host", "phase": "build", "archived": False}}])

    def test_an_uncertain_phase_archives_nothing(self):
        with patch.object(self.driver, "shell", side_effect=TimeoutError("unknown command delivery")), \
             patch.object(self.driver, "guest") as export:
            with self.assertRaises(TimeoutError):
                self.driver.phase("host-build", "host", "build")
            export.assert_not_called()

    def test_actual_ssm_cancellation_statuses_never_resubmit_or_archive_an_uncertain_phase(self):
        for statuses, succeeds in (([("Cancelling", -1), ("Success", 0)], True),
                                   ([("Cancelled", -1)], False)):
            with self.subTest(statuses=statuses):
                self.setUp()
                instance = "i-" + "a" * 17
                self.broker.slots["host-build"] = {"instance_id": instance, "state": "running", "boot": 1}
                self.driver.instances["host-build"] = instance
                self.driver.builder_prefixes["host-build"] = "builders/arn:aws:ec2:us-east-1:111111111111:instance/" + instance + "/"
                self.driver.deadline = 9100
                pending, polls = list(statuses), []
                original = self.broker.invoke
                def invoke(**arguments):
                    request = json.loads(arguments["Payload"])
                    response = original(**arguments)
                    if request["action"] == "command_status":
                        polls.append(request["command_id"])
                        value = json.loads(response["Payload"].read())
                        if pending:
                            value["status"], value["response_code"] = pending.pop(0)
                        response["Payload"] = io.BytesIO(json.dumps(value).encode())
                    return response
                output, error = io.StringIO(), None
                with patch.object(self.broker, "invoke", side_effect=invoke), contextlib.redirect_stdout(output):
                    try:
                        self.driver.phase("host-build", "host", "build")
                    except Exception as caught:
                        error = caught
                commands = [item["Parameters"]["commands"][0] for item in self.worker.commands]
                if succeeds:
                    self.assertIsNone(error)
                    self.assertEqual(self.now, 110)
                    # a definite end: the log and step times are archived after it
                    self.assertEqual(len(commands), 3)
                    self.assertIn("export-diagnostics", commands[1])
                    self.assertIn("export-steps", commands[2])
                else:
                    self.assertIsInstance(error, TimeoutError)
                    self.assertEqual(self.now, 100)
                    self.assertEqual(len(commands), 1)
                    self.assertEqual(output.getvalue(), "")
                self.assertIn("host/build.sh build", commands[0])
                self.assertEqual(polls.count(polls[0]), len(statuses))
                self.assertEqual(len(polls), len(statuses) + len(commands) - 1)
                self.assertFalse(any(call["action"] == "launch" for call in self.broker.calls))
                self.assertEqual(self.driver.deadline, 9100)

    def test_every_security_or_runtime_failure_prevents_pair_publication(self):
        for proof in ("guard", "frames", "launch_path", "tls_rotation", "sanitized", "phone_clone", "guest_rules", "windows_sandbox", "viewer_path"):
            with self.subTest(proof=proof):
                self.setUp()
                self.worker.bad_proof = proof
                with self.assertRaises(RuntimeError):
                    self.run_driver()
                self.no_manifest()
                self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))

    def test_the_host_viewer_path_runs_once_on_the_cold_boot(self):
        # Every mode over both families is the slowest proof (the Windows gold flow, every mode's
        # first launch): the host's cold boot runs it, its reboot and stop/start boots do not.
        result = self.run_driver()
        self.assertEqual({k: result["images"][k]["validation"]["viewer_path"] for k in ("host", "tile")},
                         {"host": True, "tile": False})
        self.assertEqual(sorted(self.worker.viewer_asks),
                         sorted([("host-verify", True), ("host-verify", False), ("host-verify", False),
                                 ("tile-verify", False), ("tile-verify", False), ("tile-verify", False)]))

    def test_renderer_mismatch_cannot_publish_a_mixed_pair(self):
        self.worker.bad_renderer = True
        with self.assertRaisesRegex(RuntimeError, "different images"):
            self.run_driver()
        self.no_manifest()

    def test_a_copy_whose_connection_failed_is_made_again_twice_at_most(self):
        # A renders build failed after 45 minutes when S3 closed one copy's connection (2026-12-31).
        closed = botocore_error("ConnectionClosedError", BotocoreHTTPClientError)
        # As in botocore, whose timeouts are requests' and so OSErrors.
        unanswered = botocore_error("ConnectTimeoutError", BotocoreConnectionError, OSError)
        late = botocore_error("ReadTimeoutError", BotocoreHTTPClientError, OSError)
        for error, failures, built in ((closed, 2, True), (unanswered, 2, True), (late, 2, True), (closed, 3, False)):
            with self.subTest(error=error.__name__, failures=failures):
                self.setUp()
                self.worker.closed_copies, self.worker.copy_error = failures, error
                waits = []
                self.driver.sleep = lambda seconds: (waits.append(seconds), self.advance(seconds))
                if built:
                    self.run_driver()
                    self.assertTrue(any(key.endswith("manifest.json") for key in self.worker.objects))
                else:
                    with self.assertRaisesRegex(Exception, "no answer to the copy"):
                        self.run_driver()
                    self.no_manifest()
                self.assertIn((5, 20), list(zip(waits, waits[1:])))

    def test_artifact_versions_are_immutable_and_another_failure_of_a_copy_is_not_replayed(self):
        for fault in ("unversioned", "different-source", "uncertain-copy", "bad-checksum"):
            with self.subTest(fault=fault):
                self.setUp()
                self.worker.artifact_fault = fault
                with self.assertRaises((RuntimeError, TimeoutError)):
                    self.run_driver()
                self.assertFalse(self.broker.candidates)
                self.no_manifest()
                # The tile builder may launch beside the host's before the host fails; no slot is relaunched.
                launches = [call["slot"] for call in self.broker.calls if call["action"] == "launch"]
                self.assertEqual(launches.count("host-build"), 1)
                self.assertEqual(len(launches), len(set(launches)))

    def test_cleanup_requires_all_known_instance_ids_and_actual_termination(self):
        for field in ("hide_cleanup_slot", "change_cleanup_owner"):
            with self.subTest(field=field):
                self.setUp()
                setattr(self.broker, field, True)
                with self.assertRaisesRegex(RuntimeError, "broker"):
                    self.run_driver()
                self.no_manifest()

    def test_existing_build_is_not_replayed_or_destroyed(self):
        self.broker.existing = True
        with self.assertRaisesRegex(RuntimeError, "replay"):
            self.run_driver()
        self.assertEqual([call["action"] for call in self.broker.calls], ["status"])
        self.no_manifest()

    def test_dispatch_fence_readiness_waits_without_credentials_uploads_or_launches(self):
        self.broker.ready_after = 2
        original = self.worker.client
        def client(*args, **kwargs):
            self.assertGreater(self.broker.status_reads, 2, "worker accessed before the active-build fence")
            return original(*args, **kwargs)
        self.worker.client = client
        self.run_driver()
        self.assertEqual([value["action"] for value in self.broker.calls[:3]], ["status"] * 3)
        self.assertEqual(self.broker.calls[3]["action"], "launch")

    def test_waiting_readiness_cannot_change_build_source_input_or_deadline(self):
        for change in ({"source_commit": "f" * 40}, {"input_sha256": "e" * 64},
                       {"deadline_unix": 9200}, {"build_id": "another-build"}):
            with self.subTest(change=change):
                self.setUp()
                self.broker.ready_after = 2
                self.broker.midwait_change = change
                with self.assertRaisesRegex(RuntimeError, "identity changed"):
                    self.run_driver()
                self.assertFalse(self.worker.regions)
                self.assertFalse(self.worker.objects)
                self.assertFalse(self.broker.slots)

    def test_unready_dispatch_stops_at_the_original_deadline_without_paid_work(self):
        self.broker.ready_after = 100
        self.broker.deadline = 102
        with self.assertRaisesRegex(RuntimeError, "deadline"):
            self.run_driver()
        self.assertEqual(self.now, 102)
        self.assertFalse(self.worker.regions)
        self.assertFalse(self.broker.slots)

    def test_source_and_deadline_are_broker_bound_before_any_launch(self):
        for name, value in (("source", "f" * 40), ("deadline", 100 + 360 * 60 + 1), ("deadline", 100), ("input_sha", "bad")):
            with self.subTest(name=name, value=value):
                self.setUp()
                setattr(self.broker, name, value)
                with self.assertRaises(RuntimeError):
                    self.run_driver()
                self.assertFalse(any(call["action"] == "launch" for call in self.broker.calls))
                self.assertFalse(self.worker.regions)
                self.assertFalse(self.worker.objects)
                self.no_manifest()

    def test_a_lease_past_the_fixed_bound_is_refused_before_any_launch(self):
        self.broker.deadline = self.now + 360 * 60 + 1
        with self.assertRaisesRegex(RuntimeError, "not bounded by the CodeBuild lease"):
            self.run_driver()
        self.assertFalse(any(call["action"] == "launch" for call in self.broker.calls))

    def test_total_lease_accepts_360_minutes_without_extending_individual_commands(self):
        # 240 minutes never reached a tile builder (2026-11-08): the host side alone took 3 h.
        for seconds in (150 * 60 + 1, 240 * 60 + 1, 360 * 60):
            with self.subTest(seconds=seconds):
                self.setUp()
                deadline = self.now + seconds
                self.broker.deadline = deadline
                self.broker.ready_after = 1
                try:
                    result = self.run_driver()
                except RuntimeError as error:
                    self.fail(f"valid {seconds}-second total lease was refused: {error}")
                self.assertEqual(result["deadline_unix"], deadline)
                self.assertEqual(self.driver.deadline, deadline)
                self.assertEqual(set(self.broker.slots), set(pipeline.SLOTS))
                self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
                timeouts = [int(command["Parameters"]["executionTimeout"][0]) for command in self.worker.commands]
                self.assertTrue(timeouts)
                self.assertEqual(max(timeouts), 9000)
                self.assertTrue(all(0 < timeout <= 9000 for timeout in timeouts))

    def test_unchanged_boot_identity_cannot_count_as_resume_validation(self):
        self.worker.stale_boots = True
        with self.assertRaisesRegex(RuntimeError, "deadline"):
            self.run_driver()
        # the two builders run side by side; no validator launches without a resumed boot
        launched = [call["slot"] for call in self.broker.calls if call["action"] == "launch"]
        self.assertLessEqual(set(launched), {"host-build", "tile-build"})
        self.no_manifest()

    def test_the_tile_build_runs_beside_the_host_build(self):
        # Three factory builds in a row (2026-11-08: fe5ccbfc, fb6baada, 853eb034) sealed the host
        # image about 3 h into the 4 h deadline and never launched a tile builder. The tile's
        # launch, prep and reboot need nothing from the host: the host's build phase is held
        # here until the tile's prep has been sent, which a tile build that waits for the host
        # never does. The tile's image phase still follows the host's renderer export.
        tile_prep = threading.Event()
        original = self.worker.send_command
        def send(**arguments):
            command = arguments["Parameters"]["commands"][0]
            if "tile/build.sh prep" in command:
                tile_prep.set()
            if "host/build.sh build" in command:
                self.assertTrue(tile_prep.wait(10), "the host's build phase began with no tile prep beside it")
            return original(**arguments)
        with patch.object(self.worker, "send_command", side_effect=send):
            self.run_driver()
        commands = [entry["Parameters"]["commands"][0] for entry in self.worker.commands]
        at = lambda text: next(index for index, command in enumerate(commands) if text in command)
        self.assertLess(at("tile/build.sh prep"), at("host/build.sh build"))
        self.assertLess(at("export-renderer"), at("tile/build.sh image"))

    def test_broker_never_accepts_caller_commands_profiles_or_launch_parameters(self):
        self.driver.call("status")
        with self.assertRaises(RuntimeError):
            self.driver.call("arbitrary-command", "host-build")
        with self.assertRaises(RuntimeError):
            self.driver.call("launch", "host-build-replacement")

    def test_every_broker_operation_is_bound_to_the_current_build_capability(self):
        self.driver.config = {**CONFIG, "capability": "wrong"}
        with self.assertRaisesRegex(RuntimeError, "broker request failed") as error:
            self.driver.call("status")
        self.assertNotIn("wrong", str(error.exception))
        self.assertNotIn(CONFIG["capability"], str(error.exception))
        self.assertFalse(self.broker.slots)
        self.broker.calls.clear()
        self.driver.config = {key: value for key, value in CONFIG.items() if key != "capability"}
        with self.assertRaises(KeyError):
            self.driver.call("status")
        self.assertFalse(self.broker.calls)

    def test_worker_receives_only_broker_issued_prefix_credentials_without_assume_role(self):
        prefix = "runs/" + hashlib.sha256(CONFIG["build_id"].encode()).hexdigest() + "/"
        requests, sessions = [], []
        def issue(action):
            requests.append(action)
            return {"asset_prefix": prefix, "credentials": {"AccessKeyId": "test", "SecretAccessKey": "test",
                "SessionToken": "test", "Expiration": 3700}}
        def session(**kwargs):
            sessions.append(kwargs)
            return SimpleNamespace(client=lambda name, **kwargs: name)
        with patch.dict(sys.modules, {"boto3": SimpleNamespace(Session=session),
            "botocore.config": SimpleNamespace(Config=lambda **kwargs: kwargs)}):
            worker = pipeline.Worker(issue, "us-east-1", CONFIG["build_id"], clock=lambda: 100)
            self.assertEqual(worker.client("ssm"), "ssm")
            worker.client("s3", "us-west-1")
            self.assertEqual(requests, ["credentials"])
            worker.invalidate()
            worker.client("ssm")
            self.assertEqual(requests, ["credentials", "credentials"])
        self.assertEqual(len(sessions), 2)

    def test_worker_s3_downloads_use_the_requested_regional_sigv4_endpoint(self):
        prefix = "runs/" + hashlib.sha256(CONFIG["build_id"].encode()).hexdigest() + "/"
        def issue(action):
            self.assertEqual(action, "credentials")
            return {"asset_prefix": prefix, "credentials": {"AccessKeyId": "test", "SecretAccessKey": "test",
                "SessionToken": "test", "Expiration": 3700}}
        def client(name, **kwargs):
            return name, kwargs
        with patch.dict(sys.modules, {"boto3": SimpleNamespace(Session=lambda **kwargs: SimpleNamespace(client=client)),
            "botocore.config": SimpleNamespace(Config=lambda **kwargs: kwargs)}):
            worker = pipeline.Worker(issue, "us-east-1", CONFIG["build_id"], clock=lambda: 100)
            for region in (None, "us-east-2"):
                with self.subTest(region=region):
                    name, options = worker.client("s3", region)
                    selected = region or "us-east-1"
                    self.assertEqual(name, "s3")
                    self.assertEqual(options, {"region_name": selected,
                        "endpoint_url": f"https://s3.{selected}.amazonaws.com", "config": {
                            "retries": {"total_max_attempts": 1}, "connect_timeout": 10, "read_timeout": 60,
                            "signature_version": "s3v4", "s3": {"addressing_style": "virtual"}}})
            for service in ("ssm", "secretsmanager"):
                with self.subTest(service=service):
                    self.assertEqual(worker.client(service, "us-east-2"), (service, {
                        "region_name": "us-east-2", "config": {"retries": {"total_max_attempts": 1},
                            "connect_timeout": 10, "read_timeout": 60}}))

    def test_dirty_checkout_fails_and_all_tracked_source_changes_are_fingerprinted(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def git(*args):
                return subprocess.check_output(["git", "-c", "user.name=Image test", "-c",
                    "user.email=image@example.invalid", *args], cwd=root, stderr=subprocess.DEVNULL).decode().strip()
            git("init", "-q")
            (root / "Cargo.toml").write_text("package = 'test'\n")
            (root / "README.md").write_text("first docs\n")
            git("add", ".")
            git("commit", "-qm", "first")
            first = git("rev-parse", "HEAD")
            original, original_archive = pipeline.input_digest(root, first)
            (root / "README.md").write_text("updated docs\n")
            with self.assertRaisesRegex(RuntimeError, "unchanged"):
                pipeline.input_digest(root, first)
            git("commit", "-qam", "docs")
            second = git("rev-parse", "HEAD")
            digest, archive = pipeline.input_digest(root, second)
            self.assertNotEqual(digest, original)
            self.assertNotEqual(archive, original_archive)
            (root / "Cargo.toml").write_text("package = 'changed'\n")
            git("commit", "-qam", "input")
            self.assertNotEqual(pipeline.input_digest(root, git("rev-parse", "HEAD"))[0], original)


class GuestTests(unittest.TestCase):
    def test_a_windows_image_too_old_to_publish_is_refused_before_it_boots(self):
        # The agent refuses sandboxes at 170 days from installation (or 7 days before the
        # evaluation expires) and warns at 150; build.sh installs again once an inherited image
        # is 30 days old. A host image may publish only an image at most 30 days old.
        import datetime as dt
        now = dt.datetime(2026, 11, 8, tzinfo=dt.timezone.utc)
        def manifest(age_days, runway_days=180):
            installed = now - dt.timedelta(days=age_days)
            return {"installed_at": installed.strftime("%Y-%m-%dT%H:%M:%SZ"),
                    "eval_expires": (installed + dt.timedelta(days=runway_days)).strftime("%Y-%m-%dT%H:%M:%S+00:00")}
        guest.windows_image_publishable(manifest(0), now)
        guest.windows_image_publishable(manifest(30), now)
        for bad, why in ((manifest(31), "31 days old"), (manifest(171), "171 days old"),
                         (manifest(2, runway_days=100), "expires too soon"), ({}, "no dates")):
            with self.assertRaises(RuntimeError, msg=why):
                guest.windows_image_publishable(bad, now)

    def test_actual_renderer_prestart_refreshes_stale_cdi_on_every_boot(self):
        unit = (HERE / 'tile/fcvm-fleet-renderer.service').read_text()
        commands = [line.split('=', 1)[1].lstrip('-') for line in unit.splitlines()
                    if line.startswith('ExecStartPre=') or line.startswith('ExecStart=')]
        with tempfile.TemporaryDirectory(prefix='renderer-cdi-') as directory:
            root = Path(directory)
            device, current, cdi, events = [root / name for name in ('uvm-tools', 'major', 'cdi.json', 'events')]
            device.touch()
            cdi.write_text(json.dumps({'major': 509}))
            vendor = root / 'vendor'
            vendor.write_text('#!' + sys.executable + ' -I\n' + r'''
import json, os, pathlib, sys
root = pathlib.Path(os.environ['FIXTURE_ROOT'])
args = sys.argv[1:]
major = int((root / 'major').read_text())
if args[0] == 'cdi':
    assert args == ['cdi', 'generate', '--device-name-strategy=index',
        '--disable-hook=apply-cuda-memory-limits', '--output=' + str(root / 'cdi.json')]
    assert (root / 'uvm-tools').exists()
    (root / 'cdi.json').write_text(json.dumps({'major': major}))
    with (root / 'events').open('a') as stream: stream.write('generate:' + str(major) + '\n')
elif 'run' in args:
    assert '--device' in args and args[args.index('--device') + 1] == 'nvidia.com/gpu=all'
    if json.loads((root / 'cdi.json').read_text())['major'] != major:
        sys.exit('stale CDI: baked UVM major differs from current device')
    with (root / 'events').open('a') as stream: stream.write('run:' + str(major) + '\n')
else:
    assert args == ['--cgroup-manager=cgroupfs', 'rm', '-f', 'renderer']
''')
            vendor.chmod(0o700)
            for major in (234, 235):
                current.write_text(str(major))
                for command in commands:
                    actual = command.replace('/dev/nvidia-uvm-tools', str(device)).replace(
                        '/etc/cdi/nvidia.yaml', str(cdi)).replace('/etc/fcvm-fleet/scene', str(root / 'scene')).replace(
                        '/run/fcvm-fleet-spot', str(root / 'spot'))
                    actual = actual.replace('/usr/bin/nvidia-ctk', str(vendor)).replace('/usr/bin/podman', str(vendor))
                    self.assertNotIn('/dev/nvidia', actual)
                    self.assertNotIn('/etc/', actual)
                    self.assertNotIn('/run/fcvm-fleet', actual)
                    result = subprocess.run(shlex.split(actual), env={'PATH': '/usr/bin:/bin', 'FIXTURE_ROOT': str(root)},
                        capture_output=True, text=True, timeout=5)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(json.loads(cdi.read_text())['major'], major)
            self.assertEqual(events.read_text().splitlines(), ['generate:234', 'run:234', 'generate:235', 'run:235'])

    def test_renderer_identity_normalizes_only_documented_sha256_formats(self):
        # Podman 4.9.3's image-inspect .Id is bare hex; .Digest is a different identity.
        digest = "a3" * 32
        for value in (digest, "sha256:" + digest):
            with self.subTest(value=value), patch.object(guest, "command", return_value=value) as inspect:
                try:
                    actual = guest.renderer()
                except RuntimeError as error:
                    self.fail("documented image ID rejected: " + str(error))
                self.assertEqual(actual, {"image_id": "sha256:" + digest})
                inspect.assert_called_once_with(["podman", "image", "inspect", "localhost/fcvm-renderer:fleet",
                                                 "--format", "{{.Id}}"])
        for value in ("", digest[:-1], digest + "a", digest.upper(), "g" * 64,
                      "sha256:sha256:" + digest, "sha512:" + digest, digest + "\n" + digest):
            with self.subTest(invalid=value), patch.object(guest, "command", return_value=value):
                with self.assertRaisesRegex(RuntimeError, "renderer image has no digest"):
                    guest.renderer()

    def test_renderer_export_binds_upload_receipt_to_canonical_image_identity(self):
        prefix = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        data, image = b"private renderer archive fixture", "c4" * 32
        calls = []
        class S3:
            def put_object(self, **arguments):
                calls.append("put")
                self.data = arguments["Body"].read()
                self.arguments = arguments
                return {"VersionId": "renderer-version-one"}

            def head_object(self, **arguments):
                calls.append("head")
                self.head_arguments = arguments
                digest = hashlib.sha256(self.data).hexdigest()
                return {"VersionId": "renderer-version-one", "Metadata": {"sha256": digest},
                        "ContentLength": len(self.data), "ServerSideEncryption": "AES256",
                        "ChecksumSHA256": pipeline.base64.b64encode(bytes.fromhex(digest)).decode()}

        def inspect(arguments):
            self.assertEqual(calls, ["put", "head"])
            calls.append("inspect")
            self.assertEqual(arguments[-1], "{{.Id}}")
            return image

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "renderer.oci.tar.zst"
            path.write_bytes(data)
            client = S3()
            with patch.object(guest, "Path", return_value=path), \
                 patch.object(guest, "bucket_client", return_value=client) as selected, \
                 patch.object(guest, "command", side_effect=inspect):
                try:
                    result = guest.export_renderer("example-images", prefix, "us-east-2")
                except RuntimeError as error:
                    self.fail("uploaded renderer identity rejected: " + str(error))
            selected.assert_called_once_with("example-images", prefix, "us-east-2")
            self.assertEqual(calls, ["put", "head", "inspect"])
            self.assertEqual(client.data, data)
            self.assertEqual(client.arguments["Key"], prefix + "renderer.oci.tar.zst")
            self.assertEqual(client.head_arguments, {"Bucket": "example-images", "Key": prefix + "renderer.oci.tar.zst",
                                                   "VersionId": "renderer-version-one", "ChecksumMode": "ENABLED"})
            self.assertEqual(result, {"sha256": hashlib.sha256(data).hexdigest(), "size": len(data),
                                      "version_id": "renderer-version-one", "image_id": "sha256:" + image})

    def ordering_commands(self, states, started=20):
        reads = []
        current = [0]
        def command(arguments, timeout=120):
            if "--property=ActiveState" in arguments:
                reads.append(arguments)
                state = states[min(len(reads) - 1, len(states) - 1)]
                current[0] = min(len(reads) - 1, len(states) - 1)
                return state + "\n" + state
            if arguments[:2] == ["systemctl", "is-active"]:
                return "active" if arguments[2] == guest.GUARD else states[current[0]]
            if "--property=ActiveEnterTimestampMonotonic" in arguments:
                return "10"
            if "--property=ExecMainStartTimestampMonotonic" in arguments:
                return str(started)
            raise AssertionError(arguments)
        return command, reads

    def test_boot_ordering_waits_for_restoring_consumers_before_proving_timestamps(self):
        for kind in ("host", "tile"):
            with self.subTest(kind=kind):
                command, reads = self.ordering_commands(["activating", "active"])
                with patch.object(guest, "command", side_effect=command), \
                     patch.object(guest.time, "sleep") as sleep:
                    try:
                        guest.ordering(kind)
                    except RuntimeError as error:
                        self.fail(str(error))
                self.assertEqual(len(reads), 2)
                sleep.assert_called_once()
                if kind == "host":
                    self.assertIn("fcvm-fleet-vfio.service", reads[0])
                    self.assertIn("fcvm-fleet-store.service", reads[0])

    def test_boot_readiness_rejects_failed_units_and_still_checks_guard_ordering(self):
        for states, started, message in ((["failed"], 20, "failed during boot"),
                                          (["active"], 5, "started before the guard")):
            with self.subTest(message=message):
                command, _ = self.ordering_commands(states, started)
                with patch.object(guest, "command", side_effect=command), \
                     patch.object(guest.time, "sleep") as sleep:
                    with self.assertRaisesRegex(RuntimeError, message):
                        guest.ordering("host")
                sleep.assert_not_called()

    def test_boot_readiness_stops_at_its_fixed_bound(self):
        command, reads = self.ordering_commands(["activating"])
        now = [0]
        def sleep(seconds):
            self.assertLessEqual(seconds, 1)
            now[0] += 900
        with patch.object(guest, "command", side_effect=command), \
             patch.object(guest.time, "monotonic", side_effect=lambda: now[0]), \
             patch.object(guest.time, "sleep", side_effect=sleep):
            with self.assertRaisesRegex(RuntimeError, "did not become active"):
                guest.ordering("host")
        self.assertEqual(now[0], 1800)
        self.assertEqual(len(reads), 2)

    def test_single_put_checks_the_server_checksum_even_when_metadata_claims_success(self):
        class S3:
            def __init__(self, corrupt):
                self.corrupt = corrupt

            def put_object(self, **arguments):
                data = arguments["Body"].read()
                self.sha = hashlib.sha256(data).hexdigest()
                self.size = len(data)
                self.checksum = pipeline.base64.b64encode(bytes.fromhex(self.sha)).decode()
                self.assertions = (arguments["ContentLength"] == self.size,
                    arguments["ChecksumAlgorithm"] == "SHA256", arguments["ChecksumSHA256"] == self.checksum,
                    arguments["ServerSideEncryption"] == "AES256")
                return {"VersionId": "immutable-v1"}

            def head_object(self, **arguments):
                assert arguments["VersionId"] == "immutable-v1" and arguments["ChecksumMode"] == "ENABLED"
                return {"VersionId": "immutable-v1", "Metadata": {"sha256": self.sha},
                    "ContentLength": self.size, "ServerSideEncryption": "AES256",
                    "ChecksumSHA256": "lying-server-checksum" if self.corrupt else self.checksum}

        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "part.tar.zst"
            path.write_bytes(b"original archive bytes")
            good = S3(False)
            self.assertEqual(guest.upload(good, "bucket", "key", path)["version_id"], "immutable-v1")
            self.assertTrue(all(good.assertions))
            with self.assertRaisesRegex(RuntimeError, "server checksum"):
                guest.upload(S3(True), "bucket", "key", path)
            original_head = good.head_object
            def wrong_encryption(**arguments):
                return {**original_head(**arguments), "ServerSideEncryption": "aws:kms"}
            with patch.object(good, "head_object", side_effect=wrong_encryption):
                with self.assertRaisesRegex(RuntimeError, "encryption"):
                    guest.upload(good, "bucket", "key", path)

    class S3:
        def put_object(self, **arguments):
            self.arguments = arguments
            self.data = arguments["Body"].read()
            self.digest = hashlib.sha256(self.data).hexdigest()
            self.checksum = pipeline.base64.b64encode(bytes.fromhex(self.digest)).decode()
            return {"VersionId": "private-diagnostics-v1"}
        def head_object(self, **arguments):
            self.head = arguments
            return {"VersionId": "private-diagnostics-v1", "Metadata": {"sha256": self.digest},
                "ContentLength": len(self.data), "ChecksumSHA256": self.checksum, "ServerSideEncryption": "AES256"}

    def export_log(self, data, limit=None):
        prefix = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "phase.log"
            path.write_bytes(data)
            original_fstat = guest.os.fstat
            def root_file(descriptor):
                value = original_fstat(descriptor)
                return SimpleNamespace(st_mode=value.st_mode, st_uid=0, st_size=value.st_size)
            client, output = self.S3(), io.StringIO()
            with patch.object(guest, "DIAGNOSTIC_LOG", path), patch.object(guest.os, "fstat", side_effect=root_file), \
                 patch.object(guest, "DIAGNOSTIC_LIMIT", limit or guest.DIAGNOSTIC_LIMIT), \
                 patch.object(guest, "bucket_client", return_value=client) as selected, contextlib.redirect_stdout(output):
                receipt = guest.export_diagnostics("example-images", prefix, "us-east-2", "host", "build")
            selected.assert_called_once_with("example-images", prefix, "us-east-2")
            self.assertEqual(client.arguments["Key"], prefix + "diagnostics/host-build.log")
            self.assertEqual(client.arguments["ServerSideEncryption"], "AES256")
            self.assertEqual(client.arguments["ChecksumSHA256"], client.checksum)
            self.assertEqual(client.head["VersionId"], "private-diagnostics-v1")
            self.assertEqual(receipt, {"sha256": client.digest, "size": len(client.data), "version_id": "private-diagnostics-v1"})
            self.assertEqual(output.getvalue(), "")
            self.assertFalse(Path(client.arguments["Body"].name).exists())
            return client.data

    def test_private_diagnostics_export_uploads_the_whole_phase_log(self):
        # Longer than the old 1 MiB tail, and than one 8 MiB read.
        data = b"first-private-line\n" + b"middle-private-canary\n" * 500000
        self.assertEqual(self.export_log(data), data)
        self.assertEqual(guest.DIAGNOSTIC_LOG, Path("/var/log/fleet-image-phase.log"))
        self.assertEqual(guest.DIAGNOSTIC_LIMIT, 1024**3)
        self.assertEqual(guest.DIAGNOSTIC_LIMIT, pipeline.LOG_LIMIT)

    def test_a_log_over_the_limit_keeps_its_end(self):
        data = b"older-private-log\n" + b"tail-private-canary\n" * 60000
        self.assertEqual(self.export_log(data, limit=1024 * 1024), data[-1024 * 1024:])

    STEPS = (b"STEP store start=1700000000 seconds=12\nSTEP compile start=1700000012 seconds=300 failed\n"
             b"PHASE build start=1700000000 seconds=312 exit=2\n")

    def export_steps(self, data, kind="host", phase="build"):
        prefix = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        with tempfile.TemporaryDirectory() as directory:
            (Path(directory) / (phase + ".steps")).write_bytes(data)
            original_fstat = guest.os.fstat
            def root_file(descriptor):
                value = original_fstat(descriptor)
                return SimpleNamespace(st_mode=value.st_mode, st_uid=0, st_size=value.st_size)
            client = self.S3()
            with patch.object(guest, "STEPS_DIR", Path(directory)), patch.object(guest.os, "fstat", side_effect=root_file), \
                 patch.object(guest, "bucket_client", return_value=client):
                receipt = guest.export_steps("example-images", prefix, "us-east-2", kind, phase)
            self.assertEqual(client.arguments["Key"], prefix + f"diagnostics/{kind}-{phase}.steps")
            self.assertEqual(receipt["size"], len(data))
            self.assertLessEqual(receipt["size"], pipeline.STEPS_LIMIT)
            return client.data

    def test_step_times_are_uploaded_as_written(self):
        self.assertEqual(guest.STEPS_DIR, Path("/var/lib/fleet-ami"))
        self.assertEqual(guest.STEPS_LIMIT, pipeline.STEPS_LIMIT)
        self.assertEqual(self.export_steps(self.STEPS), self.STEPS)
        done = b"STEP clean start=5 seconds=0\nPHASE bake start=5 seconds=0 exit=0\n"
        self.assertEqual(self.export_steps(done, "tile", "bake"), done)
        # A phase that failed before its first step has its total alone.
        self.assertEqual(self.export_steps(b"PHASE prep start=5 seconds=1 exit=1\n", "renders", "prep"),
                         b"PHASE prep start=5 seconds=1 exit=1\n")

    def test_step_times_outside_the_grammar_never_leave_the_builder(self):
        total = b"PHASE build start=1 seconds=2 exit=0\n"
        bad = {"an unknown step": b"STEP private-canary start=1 seconds=2\n" + total,
               "another phase's step": b"STEP pack start=1 seconds=2\n" + total,
               "log text after a line": b"STEP compile start=1 seconds=2 error: private-canary\n" + total,
               "log text as a line": b"error: private-canary\n" + total,
               "a word for a number": b"STEP compile start=1 seconds=two\n" + total,
               "a negative number": b"STEP compile start=1 seconds=-2\n" + total,
               "no total": b"STEP compile start=1 seconds=2\n",
               "another phase's total": b"STEP compile start=1 seconds=2\nPHASE bake start=1 seconds=2 exit=0\n",
               "a line after the total": total + b"STEP compile start=1 seconds=2\n",
               "an early failed step": b"STEP compile start=1 seconds=2 failed\nSTEP warm start=3 seconds=2\n" + total,
               "an unterminated line": total[:-1],
               "a carriage return": b"STEP compile start=1 seconds=2\r\n" + total,
               "non-ASCII": "STEP compile start=1 seconds=2\n".replace("2", "\u0662").encode() + total,
               "nothing": b"",
               "too much": b"STEP compile start=1 seconds=2\n" * 3000 + total}
        for name, data in bad.items():
            with self.subTest(name), patch.object(guest, "upload") as upload, self.assertRaises(RuntimeError):
                self.export_steps(data)
            upload.assert_not_called()
        for kind, phase in (("host", "../private"), ("tile", "build"), ("tile", "units"), ("unknown", "prep")):
            with self.subTest(kind=kind, phase=phase), patch.object(guest, "bucket_client") as client, \
                    self.assertRaises(RuntimeError):
                guest.export_steps("example-images", "builders/x/", "us-east-2", kind, phase)
            client.assert_not_called()

    def test_diagnostics_rejects_nonregular_symlink_and_untrusted_destinations(self):
        prefix = "builders/arn:aws:ec2:us-east-1:111111111111:instance/i-" + "a" * 17 + "/"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / "other.log"; target.write_text("must never be uploaded")
            link = root / "phase.log"; link.symlink_to(target)
            fifo = root / "fifo"; guest.os.mkfifo(fifo)
            for source in (link, fifo):
                with self.subTest(source=source.name), patch.object(guest, "DIAGNOSTIC_LOG", source), \
                     patch.object(guest, "bucket_client"), patch.object(guest, "upload") as upload:
                    with self.assertRaises((OSError, RuntimeError)):
                        guest.export_diagnostics("example-images", prefix, "us-east-2", "host", "build")
                    upload.assert_not_called()
        with patch.object(guest, "bucket_client") as client:
            for kind, phase in (("host", "../private"), ("tile", "build"), ("unknown", "prep")):
                with self.assertRaises(RuntimeError):
                    guest.export_diagnostics("example-images", prefix, "us-east-2", kind, phase)
            client.assert_not_called()
        with patch.dict(sys.modules, {"boto3": SimpleNamespace(client=lambda *args, **kwargs: self.fail("invalid destination reached SDK"))}):
            with self.assertRaises(RuntimeError):
                guest.export_diagnostics("example-images", "arbitrary/path/", "us-east-2", "host", "build")

    def test_store_requires_manifest_and_exact_seventeen_archives(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "parts").write_text("".join(f"part-{index:02d}\n" for index in range(16)))
            for name in [*(f"part-{index:02d}" for index in range(16)), "dirs"]:
                (root / (name + ".tar.zst")).write_bytes(b"archive")
            with patch.object(guest, "Path", return_value=root):
                self.assertEqual(len(guest.store_parts()[1]), 17)
                (root / "unknown.tar.zst").write_bytes(b"extra")
                with self.assertRaisesRegex(RuntimeError, "archive set"):
                    guest.store_parts()
                (root / "unknown.tar.zst").unlink()
                (root / "dirs.tar.zst").unlink()
                with self.assertRaisesRegex(RuntimeError, "archive set"):
                    guest.store_parts()

    def test_rotated_tls_identity_is_mandatory_before_any_video_proof(self):
        document = {"cert": "same", "key": "private", "scene_token": "same-token"}
        with patch.multiple(guest, sanitized=lambda: True, guard=lambda: True,
            ordering=lambda kind: None, launch_path_proof=lambda: True, guest_rules_proof=lambda: True,
            renderer=lambda: {"image_id": IMAGE}, secret=lambda arn, region: document, cert_hash=lambda cert: cert,
            host_proof=lambda *args: self.fail("unsafe identity reached the GPU proof")):
            with self.assertRaisesRegex(RuntimeError, "not distinct"):
                guest.verify("host", IMAGE, "a", "b", "region")

    def test_a_host_loads_the_agents_own_rules_before_any_gpu_proof_and_removes_them(self):
        script = "add table inet fcvm_fleet_guests\ndelete table inet fcvm_fleet_guests\ntable inet fcvm_fleet_guests {\n}"
        def proof(printed=script, refused=None):
            ran = []
            def run(argv, **kwargs):
                ran.append((argv, kwargs.get("input")))
                return subprocess.CompletedProcess(argv, 1 if refused in argv else 0)
            with patch.object(guest, "command", return_value=printed) as command, patch.object(guest.subprocess, "run", side_effect=run):
                self.assertIs(guest.guest_rules_proof(), True)
            # The text is the installed binary's, so it is the text its agent loads.
            self.assertEqual(command.call_args.args[0][:3], ["fcvm", "fleet", "guest-rules"])
            return ran
        self.assertEqual(proof(), [(["nft", "-f", "-"], script + "\n"),
                                   (["nft", "delete", "table", "inet", "fcvm_fleet_guests"], None)])
        for arguments, message in (({"refused": "-f"}, "nft_fib_inet"), ({"refused": "delete"}, "not removed"),
                                   ({"printed": "usage: fcvm"}, "prints no rules")):
            with self.subTest(arguments), self.assertRaisesRegex(RuntimeError, message):
                proof(**arguments)

        # Only a host runs routed VMs under an agent, and it is asked before the GPU proofs.
        for kind, asked in (("host", True), ("tile", False)):
            order = []
            def fail(*_):
                order.append("renderer")
                raise RuntimeError("stop here")
            with self.subTest(kind=kind), patch.multiple(guest, sanitized=lambda: True, guard=lambda: True,
                    ordering=lambda kind: None, launch_path_proof=lambda: True, renderer=fail,
                    guest_rules_proof=lambda: order.append("rules")), self.assertRaisesRegex(RuntimeError, "stop here"):
                guest.verify(kind, IMAGE, "a", "b", "region")
            self.assertEqual(order, ["rules", "renderer"] if asked else ["renderer"])

    def test_the_viewer_path_is_a_host_proof_and_reports_its_failing_checks(self):
        for proofs in (("viewer-path",), ("frames",)):
            with self.subTest(proofs=proofs), self.assertRaisesRegex(RuntimeError, "unknown validator proof"):
                guest.verify("tile" if proofs == ("viewer-path",) else "host", IMAGE, "a", "b", "region", *proofs)
        # A failing check reaches the record as the smoke's own fields, and a value that is not a
        # short plain string (a URL, here) is dropped rather than reported.
        lines = [{"mode": "windows", "tile": "win:1", "family": "v6", "ok": False, "step": "connect",
                  "error": "timed out"},
                 {"mode": "wall", "tile": "fcvm:1", "family": "v6", "ok": True},
                 {"mode": "minecraft", "tile": "mc:1", "family": "v4", "ok": False, "step": "connect",
                  "error": "wss://mc-1-abcdefgh-v4.example/view?admit=secret"}]
        ran = []
        class Done:
            def __init__(self, code): self.returncode = code
        def run(code, written):
            def go(argv, **kwargs):
                ran.append((argv, kwargs["env"].get("KEEP")))
                for family, items in written.items():
                    (Path(argv[2]) / f"smoke-{family}.jsonl").write_text("".join(json.dumps(i) + "\n" for i in items))
                return Done(code)
            return go
        real = tempfile.TemporaryDirectory
        for code, written, expected in (
                (1, {"v6": lines}, [{"mode": "windows", "tile": "win:1", "family": "v6", "step": "connect", "error": "timed out"},
                                    {"mode": "minecraft", "tile": "mc:1", "family": "v4", "step": "connect"}]),
                (0, {"v4": lines[1:2], "v6": lines[1:2]}, []),
                (2, {}, [{"step": "the viewer-path acceptance could not run"}])):
            with self.subTest(code=code), real() as directory, \
                    patch.object(guest.tempfile, "TemporaryDirectory", lambda dir=None: real(dir=directory)), \
                    patch.object(guest.subprocess, "run", run(code, written)):
                self.assertEqual(guest.viewer_proof(), expected)
        self.assertTrue(ran[0][0][1].endswith("fleet/tools/viewer-acceptance.sh"), ran)
        self.assertEqual({keep for _, keep in ran}, {"1"}, "the script keeps its results for the validator to read")
        one = [{"mode": "windows", "tile": "win:1", "family": "v6", "step": "connect", "error": "timed out"}]
        self.assertEqual(pipeline.viewer_summary(one), "windows win:1 v6 connect timed out")
        self.assertEqual(pipeline.viewer_summary(None), "no failing check reported")

    def test_frame_bound_accepts_real_binary_header_and_rejects_oversize(self):
        for wire, expected in ((b"\x82\x03abc", (2, b"abc")),
                               (b"\x82\x7f" + struct.pack("!Q", 1048577), None),
                               (b"\x82\x80", None), (b"\x02\x00", None)):
            with self.subTest(wire=wire):
                left, right = socket.socketpair()
                try:
                    left.sendall(wire)
                    if expected:
                        self.assertEqual(guest.ws_frame(right), expected)
                    else:
                        with self.assertRaises(RuntimeError):
                            guest.ws_frame(right)
                finally:
                    left.close()
                    right.close()


class LaunchPathTests(unittest.TestCase):
    # ejc3/aws#823: generation twelve's host booted, as the fleet launched it, without its user
    # data. On a first boot from the factory's image (g4dn.metal, 2026-11-14) ENA logged its
    # probe at 27.78 s and systemd started cloud-init-local at 25.96 s.
    DEVICE = "0000:00:05.0"

    def journal(self, probe, received=None):
        entries = [{"MESSAGE": "Linux version 6.18.60-fcvm", "_TRANSPORT": "kernel",
                    "_SOURCE_MONOTONIC_TIMESTAMP": "1000", "__MONOTONIC_TIMESTAMP": "4000000"}]
        nic = {"MESSAGE": "ena " + self.DEVICE + ": Elastic Network Adapter (ENA) found at mem fe800000, mac addr 0a:00:00:00:00:01",
               "_TRANSPORT": "kernel", "_SOURCE_MONOTONIC_TIMESTAMP": str(probe),
               "__MONOTONIC_TIMESTAMP": str(received if received is not None else probe)}
        rename = {"MESSAGE": "ena " + self.DEVICE + " ens5: renamed from eth0", "_TRANSPORT": "kernel",
                  "_SOURCE_MONOTONIC_TIMESTAMP": "40000000", "__MONOTONIC_TIMESTAMP": "40000000"}
        return entries + [nic, rename]

    def test_generation_twelves_boot_order_fails_even_when_it_won_the_race(self):
        self.assertFalse(guest.nic_bound_before_cloud_init(self.journal(27_784_460), "ena", self.DEVICE, 25_963_145))

    def test_a_nic_bound_before_cloud_init_passes(self):
        # ENA built in probes during the kernel's own boot, seconds before userspace; journald reads
        # the kernel's backlog later, so the kernel's own timestamp is the one compared
        self.assertTrue(guest.nic_bound_before_cloud_init(self.journal(2_904_118, received=11_000_000),
                                                          "ena", self.DEVICE, 10_412_771))

    def test_a_missing_probe_or_start_cannot_pass(self):
        with self.assertRaises(RuntimeError):
            guest.nic_bound_before_cloud_init(self.journal(2_000_000)[:1], "ena", self.DEVICE, 10_000_000)
        for start in (0, None):
            with self.subTest(start=start), self.assertRaises(RuntimeError):
                guest.nic_bound_before_cloud_init(self.journal(2_000_000), "ena", self.DEVICE, start)
        # another device's probe is not this NIC's
        with self.assertRaises(RuntimeError):
            guest.nic_bound_before_cloud_init(self.journal(2_000_000), "ena", "0000:00:06.0", 10_000_000)

    def test_the_start_comes_from_systemd_not_the_journal_line(self):
        # a generation-eleven first boot (2026-11-14) had no "Starting cloud-init-local" line in its
        # journal: the start time is systemd's own record of the unit
        source = Path(__file__).with_name("pipeline_guest.py").read_text()
        body = source.split("def launch_path_proof():", 1)[1].split("\ndef ", 1)[0]
        self.assertIn('"--property=InactiveExitTimestampMonotonic"', body)
        self.assertNotIn("Starting", body)

    def test_the_proof_runs_on_every_validator_boot(self):
        source = (Path(__file__).with_name("pipeline_guest.py")).read_text()
        body = source.split("def verify(kind, expected_image", 1)[1].split("\ndef ", 1)[0]
        self.assertLess(body.index("ordering(kind)"), body.index("launch_path_proof()"))
        self.assertIn('"launch_path": True', body)


RENDERS = HERE / "renders"


def renders_phases():
    source = (RENDERS / "build.sh").read_text()
    return source, dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))


def host_check():
    spec = importlib.util.spec_from_file_location("renders_host_check", RENDERS / "host-check.py")
    value = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(value)
    return value


def unit_settings(path):
    """KEY -> [values] of a unit file's settings, comments left out."""
    found = {}
    for line in Path(path).read_text().splitlines():
        if "=" in line and not line.lstrip().startswith(("#", "[")):
            key, value = line.split("=", 1)
            found.setdefault(key.strip(), []).append(value.strip())
    return found


class RendersTrackTests(unittest.TestCase):
    """The renders image is a track of its own: its own build, broker slots, lease and manifest.
    It shares nothing with the host/tile pair, so a failure of either cannot publish or hold the
    other."""

    def setUp(self):
        self.broker = Broker()
        self.broker.track = "renders"
        self.worker = Worker(self.broker)
        self.now = 100
        self.driver = pipeline.Pipeline(self.broker, self.worker, {**CONFIG, "track": "renders"},
            root=HERE.parents[1], clock=lambda: self.now, sleep=self.advance)

    def advance(self, seconds):
        self.now += seconds

    def run_driver(self):
        with patch.object(pipeline, "input_digest", return_value=("6" * 64, b"immutable archive")):
            return self.driver.run()

    def commands(self, slot):
        identifier = self.broker.slots[slot]["instance_id"]
        return [entry["Parameters"]["commands"][0] for entry in self.worker.commands if entry["InstanceIds"] == [identifier]]

    def test_every_stage_of_the_renders_track_is_timed_under_a_fixed_name(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = self.run_driver()
        rows = [row["factoryStage"] for row in map(json.loads, output.getvalue().splitlines()) if "factoryStage" in row]
        by_slot = {}
        for row in rows:
            self.assertIn(row["stage"], pipeline.STAGES)
            by_slot.setdefault(row["slot"], []).append(row["stage"])
        self.assertEqual(by_slot, {
            pipeline.FACTORY: ["await-ready", "source", "cleanup", "manifest"],
            "renders-build": ["launch", "install", "security-update", "reboot", "prep", "archive", "reboot", "build",
                              "archive", "bake", "archive", "renders-record", "export-store", "stage-store", "seal",
                              "stop", "create-image"],
            "renders-verify": ["launch", "install", "verify-renders", "reboot", "verify-renders", "stop-start",
                               "verify-renders"]})
        self.assertEqual(result["stages"], [[row["slot"], row["stage"], row["start"], row["seconds"]] for row in rows[:-1]])

    def factory_base(self, upgraded=None, **after):
        """The builder booted a released renders image whose kernel and line a reboot would boot
        again: renders-boot-state's answers before the upgrade (booted), after it, and after prep."""
        reusable = {"reusable": True, "reasons": []}
        self.worker.renders_boot = {"booted": [reusable],
                                    "next": [upgraded if upgraded is not None else reusable, {**reusable, **after}]}

    def build_stages(self):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = self.run_driver()
        rows = [json.loads(line) for line in output.getvalue().splitlines()]
        stages = [row["factoryStage"]["stage"] for row in rows
                  if "factoryStage" in row and row["factoryStage"]["slot"] == "renders-build"]
        boot = [row["rendersBoot"] for row in rows if "rendersBoot" in row]
        return result, stages, boot

    def test_a_factory_base_whose_next_boot_is_this_boot_does_not_reboot(self):
        self.factory_base()
        result, stages, boot = self.build_stages()
        self.assertEqual(stages, ["launch", "install", "security-update", "prep", "archive", "renders-store-reset",
                                  "build", "archive", "bake", "archive", "renders-record", "export-store",
                                  "stage-store", "seal", "stop", "create-image"])
        self.assertEqual(boot, [{"reuse": True, "security_reboot": False, "prep_reboot": False, "reasons": []}])
        self.assertEqual(self.broker.slots["renders-build"]["boot"], 1)
        commands = self.commands("renders-build")
        def position(text):
            return next(i for i, command in enumerate(commands) if text in command)
        # the boot is read before the upgrade touches the root; the upgrade still runs, and the next
        # boot is read after it, before prep; read again after prep, then the store reset, then build
        asked = [i for i, command in enumerate(commands) if "renders-boot-state next" in command]
        self.assertEqual(len(asked), 2)
        self.assertLess(position("renders-boot-state booted"), position("--with-new-pkgs upgrade"))
        self.assertLess(position("--with-new-pkgs upgrade"), asked[0])
        self.assertLess(asked[0], position("/renders/build.sh prep"))
        self.assertLess(position("/renders/build.sh prep"), asked[1])
        self.assertLess(asked[1], position("renders-store-reset"))
        self.assertLess(position("renders-store-reset"), position("/renders/build.sh build"))
        self.assertEqual(result["images"]["renders"]["build"], RENDERS_RECORD)
        # the validator still boots the candidate three times
        self.assertEqual(len(set(result["images"]["renders"]["validation"]["boot_ids"])), 3)

    def test_a_factory_base_whose_boot_set_prep_changed_reboots_once_after_prep(self):
        for after, reason in (({"boot_sha256": "c" * 64}, "boot-set-changed"),
                              ({"reusable": False, "reasons": ["grub-default"]}, "grub-default"),
                              ({"reusable": False, "reasons": ["a word of its own"]}, "unlisted"),
                              ({"boot_id": "00000000-0000-4000-8000-000000000009"}, "boot-changed")):
            with self.subTest(reason=reason):
                self.setUp()
                self.factory_base(**after)
                _, stages, boot = self.build_stages()
                self.assertEqual(stages[:7], ["launch", "install", "security-update", "prep", "archive", "reboot", "build"])
                self.assertEqual(stages.count("reboot"), 1)
                self.assertNotIn("renders-store-reset", stages)
                self.assertEqual(boot, [{"reuse": True, "security_reboot": False, "prep_reboot": True, "reasons": [reason]}])

    def test_a_store_that_cannot_be_reset_is_reset_by_the_reboot(self):
        self.factory_base()
        self.worker.fail_command = ("renders-build", "renders-store-reset")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = self.run_driver()
        rows = [json.loads(line) for line in output.getvalue().splitlines()]
        stages = [(row["factoryStage"]["stage"], row["factoryStage"]["ok"]) for row in rows
                  if "factoryStage" in row and row["factoryStage"]["slot"] == "renders-build"]
        self.assertEqual(stages[:7], [("launch", True), ("install", True), ("security-update", True), ("prep", True),
                                      ("archive", True), ("reboot", True), ("build", True)])
        # the failed reset is timed too, and printed as failed when the build ends
        self.assertEqual(stages[-1], ("renders-store-reset", False))
        self.assertEqual([row["rendersBoot"]["reasons"] for row in rows if "rendersBoot" in row], [["store-reset-failed"]])
        self.assertEqual(result["images"]["renders"]["build"], RENDERS_RECORD)

    def test_a_boot_query_that_fails_proves_nothing_and_both_reboots_run(self):
        for mode in ("booted", "next"):
            with self.subTest(mode=mode):
                self.setUp()
                self.factory_base()
                self.worker.fail_command = ("renders-build", "renders-boot-state " + mode)
                _, stages, boot = self.build_stages()
                self.assertEqual(stages.count("reboot"), 2)
                self.assertNotIn("renders-store-reset", stages)
                self.assertEqual(boot[0]["reasons"], ["query-failed"])

    def test_an_upgrade_that_changes_the_next_boot_takes_its_reboot(self):
        # apt can leave a one-shot entry or a new default; the boot after prep must not be the
        # first to take it, or the build phase starts on another kernel.
        for answer, reason in (({"reusable": False, "reasons": ["grubenv"]}, "grubenv"),
                               ({"reusable": True, "reasons": [], "boot_id": "00000000-0000-4000-8000-000000000009"},
                                "boot-changed")):
            with self.subTest(reason=reason):
                self.setUp()
                self.factory_base(upgraded=answer)
                _, stages, boot = self.build_stages()
                self.assertEqual(stages[:8], ["launch", "install", "security-update", "reboot", "prep", "archive",
                                              "reboot", "build"])
                self.assertEqual(boot, [{"reuse": False, "security_reboot": True, "prep_reboot": True,
                                         "reasons": [reason]}])
                commands = self.commands("renders-build")
                upgrade = next(i for i, text in enumerate(commands) if "--with-new-pkgs upgrade" in text)
                asked = next(i for i, text in enumerate(commands) if "renders-boot-state next" in text)
                self.assertLess(upgrade, asked)

    def test_an_incomplete_receipt_proves_nothing(self):
        cases = {
            "no boot id": ({"boot_id": None}, {"boot_id": None}),
            "a boot id that is not a uuid": ({"boot_id": "x"}, {"boot_id": "x"}),
            "no digest": ({"boot_sha256": None}, {"boot_sha256": None}),
            "a digest that is not one": ({"boot_sha256": "b"}, {"boot_sha256": "b"}),
            "no reasons": ({"reasons": None}, {}),
            "reusable without saying so": ({"reusable": "yes"}, {}),
            "not reusable with no reason": ({"reusable": False}, {}),
            "reusable with a reason": ({"reasons": ["grubenv"]}, {}),
        }
        for name, (booted, after) in cases.items():
            with self.subTest(case=name):
                self.setUp()
                self.factory_base()
                self.worker.renders_boot["booted"] = [{"reusable": True, "reasons": [], **booted}]
                self.worker.renders_boot["next"] = [{"reusable": True, "reasons": [], **after}]
                _, stages, boot = self.build_stages()
                self.assertEqual(stages.count("reboot"), 2)
                self.assertEqual(boot[0]["reasons"], ["unreadable"])
        for receipt in ({"store": "failed"}, {}, "not json", ""):
            with self.subTest(reset=receipt):
                self.setUp()
                self.factory_base()
                self.worker.renders_reset = receipt
                output = io.StringIO()
                with contextlib.redirect_stdout(output):
                    result = self.run_driver()
                rows = [json.loads(line) for line in output.getvalue().splitlines()]
                resets = [row["factoryStage"]["ok"] for row in rows
                          if "factoryStage" in row and row["factoryStage"]["stage"] == "renders-store-reset"]
                # a refused reset is recorded as a failed stage, as a failed command is
                self.assertEqual(resets, [False])
                manifest = [stage[1] for stage in result["stages"] if stage[0] == "renders-build"]
                self.assertIn("prep", manifest)
                self.assertNotIn("renders-store-reset", manifest)
                self.assertEqual([row["rendersBoot"]["reasons"] for row in rows if "rendersBoot" in row],
                                 [["store-reset-failed"]])
                stages = [row["factoryStage"]["stage"] for row in rows if "factoryStage" in row
                          and row["factoryStage"]["slot"] == "renders-build" and row["factoryStage"]["ok"]]
                self.assertEqual(stages.count("reboot"), 1)

    def test_a_receipt_that_is_not_json_takes_the_reboot(self):
        for raw in ("", "not json", "[1, 2]"):
            for mode in ("booted", "next"):
                with self.subTest(mode=mode, raw=raw):
                    self.setUp()
                    self.factory_base()
                    self.worker.renders_boot[mode] = [raw]
                    _, stages, boot = self.build_stages()
                    self.assertEqual(stages.count("reboot"), 2)
                    self.assertEqual(boot[0]["reasons"], ["query-failed"])

    def test_a_builder_from_canonicals_image_reboots_twice_as_before(self):
        _, stages, boot = self.build_stages()
        self.assertEqual(stages[:8], ["launch", "install", "security-update", "reboot", "prep", "archive", "reboot",
                                      "build"])
        self.assertEqual(boot, [{"reuse": False, "security_reboot": True, "prep_reboot": True,
                                 "reasons": ["not-fcvm-kernel"]}])
        self.assertFalse(any("renders-boot-state next" in text for text in self.commands("renders-build")))

    def test_the_reasons_the_executor_prints_are_the_guests_and_its_own(self):
        self.assertTrue(set(guest.BOOT_REASONS) <= pipeline.RENDERS_BOOT_REASONS)

    def test_the_renders_track_builds_validates_and_records_one_image(self):
        result = self.run_driver()
        self.assertEqual(set(self.broker.slots), {"renders-build", "renders-verify"})
        self.assertEqual(sum(call["action"] == "launch" for call in self.broker.calls), 2)
        self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))
        self.assertEqual(result["track"], "renders")
        self.assertEqual(set(result["images"]), {"renders"})
        image = result["images"]["renders"]
        self.assertEqual(image["image_id"], "ami-" + "c" * 17)
        self.assertEqual(image["architecture"], "arm64")
        self.assertEqual(image["build"], RENDERS_RECORD)
        self.assertEqual(len(set(image["validation"]["boot_ids"])), 3)
        self.assertTrue(image["validation"]["renders_agent"])
        # its store goes to a prefix of its own, which its bake names in store.env
        self.assertEqual(result["store"]["destination"]["prefix"], "factory/" + "3" * 64 + "/renders/store/")
        self.assertEqual(len(result["store"]["objects"]), 19)
        env = next(text for text in self.commands("renders-build") if "cat > /var/lib/fleet-ami/env" in text)
        self.assertIn("export STORE_S3_PREFIX=factory/" + "3" * 64 + "/renders/store/", env)
        self.assertIn("export FCVM_COMMIT=" + SOURCE, env)
        # no renderer and no certificate: the track writes no TLS canary and exports no renderer
        self.assertNotIn("FLEET_TLS_SECRET", env)
        self.assertEqual(self.worker.secret_writes, 0)
        self.assertNotIn("tls", result)
        self.assertFalse(any("export-renderer" in text for text in self.commands("renders-build")))
        phases = [text for text in self.commands("renders-build") if "/renders/build.sh" in text]
        self.assertEqual([re.search(r"build\.sh (\w+)", text).group(1) for text in phases], ["prep", "build", "bake"])
        upgrade = next(i for i, text in enumerate(self.commands("renders-build")) if "--with-new-pkgs upgrade" in text)
        prep = next(i for i, text in enumerate(self.commands("renders-build")) if "/renders/build.sh prep" in text)
        self.assertLess(upgrade, prep)

    def test_the_agent_check_and_the_units_own_words_run_on_the_cold_boot_only(self):
        result = self.run_driver()
        self.assertEqual(self.worker.renders_asks, [("renders-agent", "renders-unit", "starts-unit"), (), ()])
        self.assertTrue(result["images"]["renders"]["validation"]["renders_unit"])
        self.assertTrue(result["images"]["renders"]["validation"]["starts_unit"])

    def test_a_pass_without_its_count_is_no_pass(self):
        # A verdict is the guest's raw one, with the number of failures behind it: a result that
        # says pass but carries no count (an older or damaged guest) does not publish.
        for drop in ("renders_host_problem_count", "renders_agent_failure_count", "renders_unit_failure_count",
                     "starts_unit_failure_count"):
            with self.subTest(drop=drop):
                self.setUp()
                self.worker.renders_drop = (drop,)
                with self.assertRaises(RuntimeError):
                    self.run_driver()
                self.assertFalse(any(name.endswith("manifest.json") for name in self.worker.objects))

    def test_a_failed_renders_proof_publishes_nothing_and_says_why(self):
        for proof, words in (("guard", "security"), ("sanitized", "security"), ("launch_path", "launch-path"),
                             ("renders_host", "2 .*held:engines"), ("renders_agent", "2 .*kill:running"),
                             ("renders_unit", "unit.*2 .*kill:running"), ("starts_unit", "Starts unit.*2 .*kill:running")):
            with self.subTest(proof=proof):
                self.setUp()
                self.worker.bad_proof = proof
                with self.assertRaisesRegex(RuntimeError, words):
                    self.run_driver()
                self.assertFalse(any(name.endswith("manifest.json") for name in self.worker.objects))
                self.assertTrue(all(value["state"] == "terminated" for value in self.broker.slots.values()))

    def test_a_failed_renders_proof_is_not_reported_as_a_passed_stage(self):
        for proof in ("renders_host", "renders_agent", "guard"):
            with self.subTest(proof=proof):
                self.setUp()
                self.worker.bad_proof = proof
                output = io.StringIO()
                with contextlib.redirect_stdout(output), self.assertRaises(RuntimeError):
                    self.run_driver()
                rows = [row["factoryStage"] for row in map(json.loads, output.getvalue().splitlines()) if "factoryStage" in row]
                verifies = [row for row in rows if row["stage"] == "verify-renders"]
                self.assertTrue(verifies)
                self.assertFalse(any(row["ok"] for row in verifies))

    def test_the_validated_image_boots_the_kernel_its_build_installed(self):
        self.worker.renders_kernel = "7.3.3-fcvm-ba9876543210"
        with self.assertRaisesRegex(RuntimeError, "kernel"):
            self.run_driver()
        self.assertFalse(any(name.endswith("manifest.json") for name in self.worker.objects))

    def test_the_build_record_must_name_the_built_commit_and_the_reference_boot_line(self):
        for field, value in (("fcvm_commit", "f" * 40), ("kitesurf_commit", "main"), ("bundle_sha256", ""),
                             ("kernel_release", "7.3.3-generic"), ("boot_params", "kvm-arm.mode=nested"),
                             ("hugepages", 1)):
            with self.subTest(field=field):
                self.setUp()
                self.worker.renders_record[field] = value
                with self.assertRaises(RuntimeError):
                    self.run_driver()
                self.assertFalse(self.broker.candidates, "an image was sealed from a build with a wrong record")

    def test_a_renders_build_refuses_the_pairs_slots_and_the_pair_refuses_its(self):
        with self.assertRaisesRegex(RuntimeError, "slot"):
            self.driver.call("launch", "host-build")
        pair = pipeline.Pipeline(self.broker, self.worker, CONFIG, root=HERE.parents[1],
                                 clock=lambda: self.now, sleep=self.advance)
        for slot in pipeline.RENDERS_SLOTS:
            with self.subTest(slot=slot), self.assertRaisesRegex(RuntimeError, "slot"):
                pair.call("launch", slot)

    def test_the_pair_is_the_default_track_and_an_unknown_track_is_refused(self):
        self.assertEqual(pipeline.Pipeline(self.broker, self.worker, CONFIG).track, "pair")
        self.assertEqual(pipeline.TRACKS, {"pair": pipeline.SLOTS, "renders": pipeline.RENDERS_SLOTS})
        with self.assertRaisesRegex(RuntimeError, "track"):
            pipeline.Pipeline(self.broker, self.worker, {**CONFIG, "track": "everything"})
        # The pair's CodeBuild project sets nothing new: without FLEET_AMI_TRACK it builds the pair.
        env = {"FLEET_AMI_BROKER_ARN": "b", "FLEET_AMI_BUCKET": "k", "FLEET_AMI_REGION": "r",
               "FLEET_AMI_ASSET_REGION": "r", "FLEET_AMI_SECRET_REGION": "r",
               "FLEET_AMI_PUBLISHED_ASSET_BUCKET": "p", "FLEET_AMI_PUBLISHED_ASSET_REGION": "r",
               "CODEBUILD_BUILD_ID": "i", "CODEBUILD_RESOLVED_SOURCE_VERSION": "c",
               "FLEET_AMI_CAPABILITY": "x", "FLEET_AMI_TLS_BUILD_ARN": "a", "FLEET_AMI_TLS_TEST_ARN": "b"}
        self.assertEqual(pipeline.read_config(env)["track"], "pair")
        source = (HERE / "pipeline.py").read_text().split("\ndef main():", 1)[1]
        self.assertIn("read_config(os.environ)", source)


BOOT_R = "7.3.8-fcvm-0123456789ab"
BOOT_LINE = "root=PARTUUID=example ro kvm-arm.mode=nested  console=tty1 console=ttyS0 kvm-arm.mode=nested numa=off arm64.nv2"


def grub_cfg(release=BOOT_R, default=None, extra=""):
    """grub.cfg as Ubuntu 24.04 arm64's update-grub writes it with GRUB_FORCE_PARTUUID (the
    layout read off a running host, its UUIDs replaced): the next_entry one-shot, the literal
    default, entries holding the xen module line, an initrdless linux line with its initrd
    fallback, recovery entries and an Ubuntu kernel's entry."""
    default = default if default is not None else "Advanced options for Ubuntu>Ubuntu, with Linux " + release
    def entry(title, version, args):
        return (f"\tmenuentry '{title}' --class ubuntu --class gnu-linux --class gnu --class os "
                f"$menuentry_id_option 'gnulinux-{version}-advanced-00000000-0000-4000-8000-00000000000a' {{\n"
                "\t\trecordfail\n\t\tload_video\n\t\tgfxmode $linux_gfx_mode\n\t\tinsmod gzio\n"
                "\t\tif [ x$grub_platform = xxen ]; then insmod xzio; insmod lzopio; fi\n"
                "\t\tinsmod part_gpt\n\t\tinsmod ext2\n"
                "\t\tsearch --no-floppy --fs-uuid --set=root 00000000-0000-4000-8000-00000000000b\n"
                f"\t\techo\t'Loading Linux {version} ...'\n"
                '\t\tif [ "${initrdfail}" = 1 ]; then\n'
                "\t\t\techo\t'GRUB_FORCE_PARTUUID set, initrdless boot failed. Attempting with initrd.'\n"
                f"\t\t\tlinux\t/vmlinuz-{version} {args}\n"
                "\t\t\techo\t'Loading initial ramdisk ...'\n"
                f"\t\t\tinitrd\t/initrd.img-{version}\n"
                "\t\telse\n"
                "\t\t\techo\t'GRUB_FORCE_PARTUUID set, attempting initrdless boot.'\n"
                f"\t\t\tlinux\t/vmlinuz-{version} {args} panic=-1\n"
                "\t\tfi\n\t\tinitrdfail\n\t}\n")
    return ('if [ "${next_entry}" ] ; then\n   set default="${next_entry}"\n   set next_entry=\nelse\n'
            f'   set default="{default}"\nfi\n'
            "function initrdfail {\n    if [ -n \"${have_grubenv}\" ]; then save_env initrdfail; fi\n}\n"
            "menuentry 'Ubuntu' --class ubuntu {\n\tlinux\t/vmlinuz-6.8.0-1024-aws root=x ro\n}\n"
            "submenu 'Advanced options for Ubuntu' $menuentry_id_option 'gnulinux-advanced' {\n"
            + entry(f"Ubuntu, with Linux {release}", release, BOOT_LINE)
            + entry(f"Ubuntu, with Linux {release} (recovery mode)", release, "root=x ro recovery")
            + entry("Ubuntu, with Linux 6.8.0-1024-aws", "6.8.0-1024-aws", "root=x ro")
            + extra + "}\n")


class RendersBootStateTests(unittest.TestCase):
    """renders-boot-state: whether a reboot of a renders builder would boot this boot again, and the
    digest of the boot set that prep must leave unchanged for the reboot to be skipped."""

    def setUp(self):
        self.tmp = None
        self.fresh()

    def fresh(self):
        """A factory builder's root as the image made it; the previous one, if any, goes."""
        self.tearDown()
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.btime = int(time.time())
        files = {
            "boot/grub/grub.cfg": grub_cfg(),
            "boot/grub/grubenv": "# GRUB Environment Block\nsaved_entry=\ninitrdfail=\n" + "#" * 200,
            f"boot/vmlinuz-{BOOT_R}": "kernel", f"boot/config-{BOOT_R}": "CONFIG_KVM=y\n",
            f"lib/modules/{BOOT_R}/modules.dep": "kernel/ena.ko:\n",
            "etc/fcvm-fleet/renders-kernel": BOOT_R + "\n", "etc/fcvm-fleet/renders.conf": "RENDERS_HUGEPAGES=34000\n",
            "etc/systemd/system/fcvm-fleet-store.service": "[Service]\nExecStart=/usr/local/lib/fcvm-fleet/store.sh\n",
            "usr/local/lib/fcvm-fleet/store.sh": "#!/bin/bash\n", "etc/sysctl.d/99-fcvm.conf": "vm.unprivileged_userfaultfd=1\n",
            "var/lib/systemd/linger/ubuntu": "", "etc/group": "kvm:x:993:ubuntu\nubuntu:x:1000:\n",
        }
        for name, text in files.items():
            self.write(name, text)
        os.utime(self.root / "boot/grub/grub.cfg", (self.btime - 3600, self.btime - 3600))
        wants = self.root / "etc/systemd/system/multi-user.target.wants"
        wants.mkdir()
        (wants / "fcvm-fleet-store.service").symlink_to("/etc/systemd/system/fcvm-fleet-store.service")

    def tearDown(self):
        if self.tmp is None:
            return
        os.chmod(self.root, 0o755)
        for path in self.root.rglob("*"):
            if not path.is_symlink():
                os.chmod(path, 0o755)
        self.tmp.cleanup()
        self.tmp = None

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def state(self, mode="next", **facts):
        values = {"release": BOOT_R, "boot_id": "00000000-0000-4000-8000-000000000001",
                  "cmdline": f"BOOT_IMAGE=/vmlinuz-{BOOT_R} {BOOT_LINE} panic=-1\n", "btime": self.btime, "user": "ubuntu"}
        return guest.boot_state(self.root, mode, **{**values, **facts})

    def test_a_factory_boot_that_a_reboot_repeats_is_reusable_with_a_stable_digest(self):
        for mode in ("booted", "next"):
            with self.subTest(mode=mode):
                state = self.state(mode)
                self.assertEqual((state["reusable"], state["reasons"]), (True, []))
                self.assertRegex(state["boot_sha256"], r"^[0-9a-f]{64}$")
                self.assertEqual(state["boot_sha256"], self.state(mode)["boot_sha256"])
                self.assertEqual(state["boot_id"], "00000000-0000-4000-8000-000000000001")

    def test_each_way_a_reboot_could_boot_something_else_is_named(self):
        def ubuntu_kernel():
            return {"release": "6.8.0-1024-aws"}
        cases = {
            "recorded-kernel": lambda: self.write("etc/fcvm-fleet/renders-kernel", "7.3.8-fcvm-ba9876543210\n"),
            "two defaults": lambda: self.write("boot/grub/grub.cfg", grub_cfg() + 'set default="0"\n'),
            "no default": lambda: self.write("boot/grub/grub.cfg", grub_cfg().replace("set default=\"Adv", "set x=\"Adv")),
            "another kernel": lambda: self.write("boot/grub/grub.cfg", grub_cfg(
                default="Advanced options for Ubuntu>Ubuntu, with Linux 6.8.0-1024-aws")),
            "recovery": lambda: self.write("boot/grub/grub.cfg", grub_cfg(
                default=f"Advanced options for Ubuntu>Ubuntu, with Linux {BOOT_R} (recovery mode)")),
            "entry twice": lambda: self.write("boot/grub/grub.cfg", grub_cfg().replace(
                "submenu 'Advanced", "submenu 'Advanced options for Ubuntu' {\n\tmenuentry 'Ubuntu, with Linux "
                + BOOT_R + "' {\n\t\tlinux\t/vmlinuz-x\n\t}\n}\nsubmenu 'Advanced")),
            "set default=0 after": lambda: self.write("boot/grub/grub.cfg", grub_cfg() + "set default=0\n"),
            "default=0 after": lambda: self.write("boot/grub/grub.cfg", grub_cfg() + "default=0\n"),
            "saved_entry": lambda: self.write("boot/grub/grub.cfg", grub_cfg().replace(
                "   set default=\"Adv", "   set default=\"${saved_entry}\"\n   set x=\"Adv")),
            "next_entry": lambda: self.write("boot/grub/grubenv", "next_entry=Ubuntu\n"),
            "initrdfail": lambda: self.write("boot/grub/grubenv", "initrdfail=1\n"),
            "fallback": lambda: self.write("boot/grub/grubenv", "initrdless_boot_fallback_triggered=2\n"),
        }
        expected = {"recorded-kernel": ["recorded-kernel"], "next_entry": ["grubenv"], "initrdfail": ["grubenv"],
                    "fallback": ["grubenv"]}
        for name, change in cases.items():
            with self.subTest(case=name):
                self.fresh()
                change()
                os.utime(self.root / "boot/grub/grub.cfg", (self.btime - 3600, self.btime - 3600))
                state = self.state()
                self.assertFalse(state["reusable"])
                self.assertEqual(state["reasons"], expected.get(name, ["grub-default"]))
        with self.subTest(case="an Ubuntu kernel runs"):
            self.fresh()
            self.assertIn("not-fcvm-kernel", self.state(**ubuntu_kernel())["reasons"])
        with self.subTest(case="this boot's line is not the entry's"):
            self.fresh()
            line = f"BOOT_IMAGE=/vmlinuz-{BOOT_R} {BOOT_LINE} panic=-1 quiet\n"
            self.assertEqual(self.state(cmdline=line)["reasons"], ["grub-entry"])
            self.assertEqual(self.state(cmdline=line.replace("BOOT_IMAGE=/vmlinuz", "BOOT_IMAGE=/boot/vmlinuz"))["reasons"],
                             ["grub-entry"])
            self.assertEqual(self.state(cmdline=f"{BOOT_LINE} panic=-1\n")["reasons"], ["grub-entry"])
            # the initrd fallback's line: GRUB runs the initrdless branch while grubenv is clean
            self.assertEqual(self.state(cmdline=f"BOOT_IMAGE=/vmlinuz-{BOOT_R} {BOOT_LINE}\n")["reasons"],
                             ["grub-entry"])
        with self.subTest(case="a conditional the check does not model"):
            self.fresh()
            self.write("boot/grub/grub.cfg", grub_cfg().replace('if [ "${initrdfail}" = 1 ]; then',
                                                                'if [ "${feature_x}" = y ]; then'))
            os.utime(self.root / "boot/grub/grub.cfg", (self.btime - 3600, self.btime - 3600))
            self.assertEqual(self.state()["reasons"], ["grub-entry"])
        with self.subTest(case="a line update-grub does not write"):
            self.fresh()
            self.write("boot/grub/grub.cfg", grub_cfg().replace('\t\tif [ "${initrdfail}" = 1 ]; then',
                                                                '\t\tset initrdfail=1\n\t\tif [ "${initrdfail}" = 1 ]; then', 1))
            os.utime(self.root / "boot/grub/grub.cfg", (self.btime - 3600, self.btime - 3600))
            self.assertEqual(self.state()["reasons"], ["grub-entry"])
        with self.subTest(case="a boot-set directory that cannot be listed"):
            self.fresh()
            hidden = self.root / "etc/systemd/system/getty.target.wants"
            hidden.mkdir()
            (hidden / "getty@tty1.service").symlink_to("/usr/lib/systemd/system/getty@.service")
            os.chmod(hidden, 0)
            if os.access(hidden, os.R_OK):
                self.skipTest("root lists a directory of mode 0")
            self.assertEqual(self.state()["reasons"], ["unreadable"])
        with self.subTest(case="grub.cfg written this boot"):
            self.fresh()
            os.utime(self.root / "boot/grub/grub.cfg", (self.btime + 5, self.btime + 5))
            self.assertEqual(self.state("booted")["reasons"], ["grub-written"])
            # after prep's update-grub it is newer by design; its default entry is compared instead
            self.assertEqual(self.state("next")["reasons"], [])
        with self.subTest(case="unreadable"):
            self.fresh()
            os.chmod(self.root / "usr/local/lib/fcvm-fleet/store.sh", 0)
            if os.access(self.root / "usr/local/lib/fcvm-fleet/store.sh", os.R_OK):
                self.skipTest("root reads a file of mode 0")
            self.assertEqual(self.state()["reasons"], ["unreadable"])
        for state in (self.state(), self.state(release="6.8.0-1024-aws")):
            self.assertTrue(set(state["reasons"]) <= set(guest.BOOT_REASONS))

    def test_the_digest_moves_with_what_acts_at_boot_and_not_with_snapds_units(self):
        before = self.state()["boot_sha256"]
        moves = {
            "unit": lambda: self.write("etc/systemd/system/fcvm-fleet-store.service", "[Service]\nExecStart=/bin/true\n"),
            "enable": lambda: (self.root / "etc/systemd/system/multi-user.target.wants/irqbalance.service").symlink_to(
                "/usr/lib/systemd/system/irqbalance.service"),
            "drop-in": lambda: self.write("etc/systemd/system/cloud-init-local.service.d/10-fcvm-fleet-nic.conf", "[Unit]\n"),
            "renders.conf": lambda: self.write("etc/fcvm-fleet/renders.conf", "RENDERS_HUGEPAGES=1\n"),
            "kernel": lambda: self.write(f"boot/vmlinuz-{BOOT_R}", "rebuilt"),
            "initrd": lambda: self.write(f"boot/initrd.img-{BOOT_R}", "initrd"),
            "modules": lambda: self.write(f"lib/modules/{BOOT_R}/modules.dep", "kernel/other.ko:\n"),
            "boot script": lambda: self.write("usr/local/lib/fcvm-fleet/hugepages.sh", "#!/bin/bash\n"),
            "guard": lambda: self.write("usr/local/sbin/cve-2026-98432-mitigation", "guard"),
            "sysctl": lambda: self.write("etc/sysctl.d/99-fcvm.conf", "vm.unprivileged_userfaultfd=0\n"),
            "modprobe": lambda: self.write("etc/modprobe.d/ena.conf", "options ena async_probe=1\n"),
            "udev": lambda: self.write("etc/udev/rules.d/70-fcvm-fleet.rules", 'KERNEL=="userfaultfd"\n'),
            "limits": lambda: self.write("etc/security/limits.d/99-fcvm.conf", "* soft nofile 1\n"),
            "modules-load": lambda: self.write("etc/modules-load.d/fcvm-fleet-nic.conf", "ena\n"),
            "fuse": lambda: self.write("etc/fuse.conf", "user_allow_other\n"),
            "linger": lambda: (self.root / "var/lib/systemd/linger/ubuntu").unlink(),
            "groups": lambda: self.write("etc/group", "kvm:x:993:\nubuntu:x:1000:\n"),
            "mode": lambda: os.chmod(self.root / "usr/local/lib/fcvm-fleet/store.sh", 0o755),
            "entry": lambda: self.write("boot/grub/grub.cfg", grub_cfg().replace("numa=off", "numa=on", 1)),
        }
        for name, change in moves.items():
            with self.subTest(moves=name):
                self.fresh()
                change()
                self.assertNotEqual(self.state()["boot_sha256"], before)
        stays = {
            "snapd's units": lambda: (self.write("etc/systemd/system/snap-amazon-ssm-agent-11.mount", "[Mount]\n"),
                                      (self.root / "etc/systemd/system/multi-user.target.wants/snap-amazon-ssm-agent-11.mount")
                                      .symlink_to("/etc/systemd/system/snap-amazon-ssm-agent-11.mount"),
                                      self.write("etc/systemd/system/snap.amazon-ssm-agent.amazon-ssm-agent.service", "")),
            "another kernel's entry": lambda: self.write("boot/grub/grub.cfg", grub_cfg(
                extra="\tmenuentry 'Ubuntu, with Linux 6.8.0-1030-aws' {\n\t\tlinux\t/vmlinuz-6.8.0-1030-aws\n\t}\n")),
            "saved_entry": lambda: self.write("boot/grub/grubenv", "saved_entry=x\n"),
            "another kernel's files": lambda: self.write("boot/vmlinuz-6.8.0-1030-aws", "ubuntu"),
        }
        for name, change in stays.items():
            with self.subTest(stays=name):
                self.fresh()
                change()
                state = self.state()
                self.assertEqual((state["boot_sha256"], state["reasons"]), (before, []))

    def test_the_store_reset_is_the_boots_format_and_restore_and_stops_when_the_store_is_held(self):
        store = "36 25 0:61 / /mnt/fcvm-btrfs rw,noatime shared:300 - btrfs /dev/nvme1n1 rw\n"
        fresh = "40 25 0:62 / /mnt/fcvm-btrfs rw,noatime shared:310 - btrfs /dev/nvme1n1 rw\n"
        # a new filesystem given the old store's anonymous device number again (Linux hands out
        # the lowest free one)
        reused = "41 25 0:61 / /mnt/fcvm-btrfs rw,noatime shared:311 - btrfs /dev/nvme1n1 rw\n"
        rootfs = "25 1 259:1 / / rw,relatime shared:1 - ext4 /dev/root rw\n"
        proc = self.root / "proc"
        script = "/usr/local/lib/fcvm-fleet/store.sh"
        def namespaces(**tables):
            shutil.rmtree(proc, ignore_errors=True)
            for name, text in tables.items():
                (proc / name).mkdir(parents=True)
                (proc / name / "mountinfo").write_text(text)
        calls = []
        def fake(codes=None, after_umount=rootfs, others_after_umount=rootfs, after_script=rootfs + fresh):
            """umount and store.sh as the builder runs them: each rewrites the mount tables."""
            def call(args, **options):
                calls.append(args)
                code = (codes or {}).get(args[0], 0)
                if code == 0 and args[0] == "umount":
                    (proc / "self/mountinfo").write_text(after_umount)
                    (proc / "100/mountinfo").write_text(others_after_umount)
                if code == 0 and args[0] == script:
                    (proc / "self/mountinfo").write_text(after_script)
                return SimpleNamespace(returncode=code)
            return call
        def statvfs(path):
            # the filesystem id of what this namespace has mounted there: mkfs.btrfs picks a new one
            table = (proc / "self/mountinfo").read_text()
            return SimpleNamespace(f_fsid=111 if store in table else 222 if fresh in table or reused in table else 0)
        def reset(call):
            calls.clear()
            namespaces(self=rootfs + store, **{"100": rootfs + store, "200": rootfs})
            return guest.renders_store_reset(call, proc, statvfs)
        self.assertEqual(reset(fake()), {"store": "reset"})
        self.assertEqual(calls, [["umount", "/mnt/fcvm-btrfs"], [script]])
        self.assertEqual(reset(fake(after_script=rootfs + reused)), {"store": "reset"})
        refused = {
            "the unmount fails": (fake({"umount": 32}), ["umount"]),
            "store.sh fails": (fake({script: 1}), ["umount", script]),
            "another mount namespace still has the store": (fake(others_after_umount=rootfs + store), ["umount"]),
            "the store is mounted again before the format": (fake(after_umount=rootfs + fresh), ["umount"]),
            "store.sh found a store already mounted and kept it": (fake(after_script=rootfs + store), ["umount", script]),
            "store.sh left nothing mounted": (fake(after_script=rootfs), ["umount", script]),
        }
        for name, (call, ran) in refused.items():
            with self.subTest(case=name):
                with self.assertRaises(RuntimeError):
                    reset(call)
                self.assertEqual([args[0] for args in calls], ran)
        with self.subTest(case="the store is not mounted"):
            calls.clear()
            namespaces(self=rootfs)
            with self.assertRaises(RuntimeError):
                guest.renders_store_reset(fake(), proc, statvfs)
            self.assertEqual(calls, [])
        # the unit store.sh runs as at boot is this recipe's, and the reset runs it, not a copy
        self.assertIn("ExecStart=/usr/local/lib/fcvm-fleet/store.sh",
                      (HERE / "host/fcvm-fleet-store.service").read_text())
        # store.sh exits 0 on a store already mounted, which is why the reset checks for a new one
        # (StoreScriptTests runs it).

    def test_the_builder_runs_the_actions(self):
        self.assertIn('"renders-boot-state": renders_boot_state', (HERE / "pipeline_guest.py").read_text())
        self.assertIn('"renders-store-reset": renders_store_reset', (HERE / "pipeline_guest.py").read_text())
        # the GRUB default prep writes is the form the state requires
        self.assertIn('release=$(sed -n \'s/^GRUB_DEFAULT="Advanced options for Ubuntu>Ubuntu, with Linux \\(.*\\)"$/\\1/p\' '
                      "/etc/default/grub)", (RENDERS / "build.sh").read_text())
        self.assertEqual(guest.GRUB_DEFAULT_FORM, "Advanced options for Ubuntu>Ubuntu, with Linux {R}")


class StoreScriptTests(unittest.TestCase):
    """host/store.sh whole, on a directory in place of the NVMe: only the commands that need a
    device or root are fakes. `mounted` and the store's directory are the mount."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.store, self.archive, self.fakes = (self.root / n for n in ("store", "archive", "bin"))
        for d in (self.store, self.archive, self.fakes):
            d.mkdir()
        self.ready, self.partial = self.root / "ready", self.root / "run/store-partial"
        mounted = self.root / "mounted"
        for name, body in {
            "mountpoint": f'[ -e "{mounted}" ]',
            "mount": f'touch "{mounted}"',
            "umount": f'echo umount >> "{self.root}/log"; [ ! -e "{self.root}/busy" ] || exit 32; '
                      f'rm "{mounted}"; find "{self.store}" -mindepth 1 -delete',
            "mkfs.btrfs": f'echo "mkfs $*" >> "{self.root}/log"',
            "findmnt": "echo /dev/root1", "chown": ":",
            "lsblk": 'case "$*" in *PKNAME*) echo root;; *) echo "nvme1n1 Amazon EC2 NVMe Instance Storage";; esac',
            # the staging is on for a large /dev/shm; straight into the store here
            "df": "echo 0",
        }.items():
            (self.fakes / name).write_text(f"#!/bin/bash\n{body}\n")
            (self.fakes / name).chmod(0o755)
        source = (HERE / "host/store.sh").read_text()
        for old, new in {"\nM=/mnt/fcvm-btrfs\n": f"\nM={self.store}\n",
                         "\nARCHIVE=/var/lib/fcvm-fleet/store\n": f"\nARCHIVE={self.archive}\n",
                         "/etc/fcvm-fleet/store.env": str(self.root / "store.env")}.items():
            self.assertIn(old, source)
            source = source.replace(old, new)
        self.script = self.root / "store.sh"
        self.script.write_text(source)
        content = self.root / "content"
        for name in ("a", "b"):
            (content / name).mkdir(parents=True)
            (content / name / "file").write_text(name)
        (self.archive / "parts").write_text("part-00\npart-01\n")
        for part, args in {"dirs": ["--no-recursion", ".", "./a", "./b"], "part-00": ["./a/file"],
                           "part-01": ["./b/file"]}.items():
            subprocess.run(f"tar -c -C {shlex.quote(str(content))} {' '.join(args)} | zstd -q > "
                           f"{shlex.quote(str(self.archive / part))}.tar.zst", shell=True, check=True)

    def start(self):
        p = subprocess.Popen(["bash", str(self.script)], text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                             env={"PATH": f"{self.fakes}:{os.environ['PATH']}", "STORE_READY_FILE": str(self.ready),
                                  "STORE_PARTIAL_FILE": str(self.partial)})

        def end():  # a test that failed leaves no run behind
            if p.poll() is None:
                p.kill()
            p.wait()
            p.stdout.close()
        self.addCleanup(end)
        return p

    def run_store(self):
        p = self.start()
        out, _ = p.communicate(timeout=120)
        return p.returncode, out

    def log(self, word):
        path = self.root / "log"
        return [line for line in path.read_text().splitlines() if line.startswith(word)] if path.exists() else []

    def whole(self):
        return {str(f.relative_to(self.store)) for f in self.store.rglob("*") if f.is_file()} == {"a/file", "b/file"}

    def test_a_whole_store_is_kept_by_the_next_run(self):
        rc, out = self.run_store()
        self.assertEqual(rc, 0, out)
        self.assertTrue(self.whole() and self.ready.exists() and not self.partial.exists())
        before = self.ready.read_bytes()
        rc, out = self.run_store()
        self.assertEqual((rc, len(self.log("mkfs")), self.ready.read_bytes()), (0, 1, before), out)
        self.assertIn("already mounted", out)
        # no discard of the devices before the format (2.9 s of a g4dn.metal's boot)
        self.assertIn(" -K ", self.log("mkfs")[0])

    def test_a_failed_restore_is_never_taken_for_a_store(self):
        # Starting the agent starts the store unit again (Requires=). The second run found the
        # first one's mount, exited 0, and the agent would have started on a partial store.
        part = self.archive / "part-01.tar.zst"
        good = part.read_bytes()
        part.write_bytes(good[:len(good) // 2])
        self.ready.write_text("an earlier boot's")
        for run in ("first", "again"):
            with self.subTest(run=run):
                rc, out = self.run_store()
                self.assertNotEqual(rc, 0, out)
                self.assertFalse(self.ready.exists(), "a failed restore left a ready file")
        # A mount that cannot be undone is refused, not used.
        (self.root / "busy").touch()
        self.assertNotEqual(self.run_store()[0], 0)
        self.assertFalse(self.ready.exists())
        (self.root / "busy").unlink()
        # Once the parts can be read the next run restores the store whole.
        part.write_bytes(good)
        rc, out = self.run_store()
        self.assertEqual(rc, 0, out)
        self.assertTrue(self.whole() and self.ready.exists())

    def test_a_run_during_a_restore_waits_for_it(self):
        # The first restore holds at a part (a FIFO) until the test writes it.
        part = self.archive / "part-01.tar.zst"
        good = part.read_bytes()
        part.unlink()
        os.mkfifo(part)
        first = self.start()
        deadline = time.monotonic() + 120
        while True:  # a writer's open is refused (ENXIO) until the restore reads the part
            try:
                fd = os.open(part, os.O_WRONLY | os.O_NONBLOCK)
                break
            except OSError as e:
                self.assertEqual(e.errno, errno.ENXIO)
            self.assertIsNone(first.poll(), "the restore ended before it read the part")
            self.assertLess(time.monotonic(), deadline, "the restore never read the part")
            time.sleep(0.01)
        os.set_blocking(fd, True)
        with open(fd, "wb") as fifo:
            second = self.start()
            # The second run has opened the lock file and waits on it: the kernel lists the waiter.
            lock = Path(f"{self.partial}.lock")

            def waiting():
                return lock.exists() and any("->" in line and f":{lock.stat().st_ino} " in line
                                             for line in Path("/proc/locks").read_text().splitlines())
            while not waiting():
                self.assertIsNone(second.poll(), "the second run ended while the store was being restored")
                self.assertLess(time.monotonic(), deadline, "the second run never waited on the lock")
                time.sleep(0.01)
            self.assertFalse(self.ready.exists())
            fifo.write(good)
        out = first.communicate(timeout=120)[0]
        again = second.communicate(timeout=120)[0]
        self.assertEqual((first.returncode, second.returncode), (0, 0), out + again)
        self.assertIn("already mounted", again)
        self.assertTrue(self.whole())
        self.assertEqual(len(self.log("mkfs")), 1)

    def s3(self, resolves_at):
        """store.env names S3, whose name resolves at the RESOLVES_AT-th question."""
        (self.root / "store.env").write_text("STORE_S3_REGION=r\nSTORE_S3_BUCKET=b\nSTORE_S3_PREFIX=p/\n")
        for name, body in {
            "getent": f'echo "getent $*" >> "{self.root}/log"; '
                      f'[ "$(grep -c ^getent "{self.root}/log")" -ge {resolves_at} ]',
            "s3-cat": f'echo "fetch $3" >> "{self.root}/log"; '
                      f'[ "$(grep -c ^getent "{self.root}/log")" -ge {resolves_at} ] || exit 1; '
                      f'cat "{self.archive}/${{3#p/}}"',
        }.items():
            (self.fakes / name).write_text(f"#!/bin/bash\n{body}\n")
            (self.fakes / name).chmod(0o755)
        source = self.script.read_text()
        self.assertIn("/usr/local/lib/fcvm-fleet/s3-cat.py", source)
        self.script.write_text(source.replace("/usr/local/lib/fcvm-fleet/s3-cat.py", str(self.fakes / "s3-cat")))

    def test_the_restore_waits_until_s3_resolves(self):
        # The unit starts with networkd, before the uplink has its address: a fetch tried then
        # fails, and the fallback reads the image's copy from the cold root volume (#2344).
        self.s3(resolves_at=3)
        rc, out = self.run_store()
        self.assertEqual(rc, 0, out)
        log = (self.root / "log").read_text().splitlines()
        self.assertEqual([line for line in log if line.startswith("getent")],
                         ["getent ahostsv4 s3.r.amazonaws.com"] * 3)
        self.assertLess(log.index("mkfs " + self.log("mkfs")[0][5:]), log.index("fetch p/dirs.tar.zst"))
        self.assertLess(max(i for i, line in enumerate(log) if line.startswith("getent")),
                        log.index("fetch p/dirs.tar.zst"))
        self.assertIn(" from s3 ", out)
        self.assertTrue(self.whole())

    def test_a_network_that_never_comes_falls_back_to_the_images_copy(self):
        self.s3(resolves_at=10 ** 6)
        self.script.write_text(self.script.read_text().replace("${STORE_NETWORK_SECS:-120}", "0"))
        rc, out = self.run_store()
        self.assertEqual(rc, 0, out)
        self.assertIn("s3.r.amazonaws.com does not resolve", out)
        self.assertEqual(self.log("fetch"), ["fetch p/dirs.tar.zst"])  # tried all the same
        self.assertIn(" from ami ", out)
        self.assertTrue(self.whole())

    def test_the_store_starts_with_networkd_and_not_once_the_host_is_online(self):
        # wait-online also waits for the uplink's IPv6 duplicate address detection, 1 to 2 s that
        # the fetch over IPv4 does not need.
        unit = unit_settings(HERE / "host/fcvm-fleet-store.service")
        after, wants = (" ".join(unit[key]).split() for key in ("After", "Wants"))
        self.assertIn("systemd-networkd.service", after)
        self.assertIn("systemd-networkd.service", wants)
        # the resolver, which s3_resolves asks, and the guard, before any traffic
        self.assertIn("nss-lookup.target", after)
        self.assertIn("cve-2026-98432-mitigation.service", after)
        for late in ("systemd-networkd-wait-online.service", "network-online.target"):
            self.assertNotIn(late, after + wants)

    def test_the_hosts_dhcp_client_asks_without_a_random_delay(self):
        prep = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", (HERE / "host/build.sh").read_text(), re.S))["prep"]
        line = re.search(r"(?m)^  (grep -qx nodelay /etc/dhcpcd\.conf .*)$", prep)[1]
        with tempfile.TemporaryDirectory() as tmp:
            conf = Path(tmp, "dhcpcd.conf")
            conf.write_text("duid\n")
            for _ in range(2):  # a builder from a base image has the line already
                subprocess.run(["bash", "-euc", line.replace("/etc/dhcpcd.conf", shlex.quote(str(conf)))], check=True)
            self.assertEqual(conf.read_text(), "duid\nnodelay\n")

    def test_the_agent_starts_only_after_the_store_unit_succeeded(self):
        unit = (HERE / "host/fcvm-fleet-agent.service").read_text()
        for key in ("Requires", "After"):
            self.assertIn("fcvm-fleet-store.service", re.search(rf"(?m)^{key}=(.*)$", unit)[1].split())


def host_record(path):
    return dict(line.split(": ", 1) for line in Path(path).read_text().splitlines())


class RendersRecipeTests(unittest.TestCase):
    def test_the_boot_line_is_the_nested_arm64_profiles_and_the_references(self):
        import tomllib
        conf = host_check().read_conf((RENDERS / "renders.conf").read_text())
        profile = tomllib.loads((HERE.parents[1] / "rootfs-config.toml").read_text())["kernel_profiles"]["nested"]["arm64"]
        # The host kernel's own line, without numa=off: a Starts host has two NUMA nodes. Prep writes it to
        # GRUB after make install-host-kernel all the same, so renders.conf alone names it.
        self.assertEqual(conf["RENDERS_BOOT_PARAMS"].split(), ["kvm-arm.mode=nested", "arm64.nv2"])
        self.assertEqual(conf["RENDERS_BOOT_PARAMS"], profile["host_kernel"]["boot_args"])
        _, phases = renders_phases()
        prep = phases["prep"]
        write = prep.index('"$RENDERS_BOOT_PARAMS" > /etc/default/grub.d/99-fcvm.cfg')
        # The cloud image's line plus exactly these, as install-host-kernel writes its own.
        self.assertIn('\\nGRUB_CMDLINE_LINUX_DEFAULT="$GRUB_CMDLINE_LINUX_DEFAULT %s"\\n\' \\\n'
                      '    "$RENDERS_BOOT_PARAMS" > /etc/default/grub.d/99-fcvm.cfg', prep)
        self.assertLess(prep.index('make install-host-kernel"'), write)
        self.assertLess(write, prep.index("update-grub", write))
        self.assertLess(prep.index("update-grub", write), prep.index("renders-kernel"))
        self.assertEqual(conf["RENDERS_HUGEPAGES"], "34000")

    def test_prep_installs_fcvms_host_kernel_and_records_grubs_default(self):
        _, phases = renders_phases()
        prep = phases["prep"]
        self.assertIn('as_user "cd $SRC && make install-host-kernel"', prep)
        self.assertLess(prep.index("store_settled"), prep.index("make install-host-kernel"))
        self.assertLess(prep.index('as_user "cd $SRC && make setup-btrfs"'), prep.index("make install-host-kernel"))
        record = prep.index("/etc/fcvm-fleet/renders-kernel")
        self.assertLess(prep.index("make install-host-kernel"), record)
        self.assertIn("with Linux", prep[record - 300:record])

    def test_prep_loads_the_nic_driver_before_cloud_init_on_the_initrdless_boot(self):
        # ENA is a module of the arm64 host kernel (its config is the running Ubuntu kernel's, which
        # has it =m; kernel/host-arm64.conf does not pin it) and the image boots
        # Ubuntu's initrdless path, as the campaign host did. systemd-modules-load loads the driver,
        # which binds the present NIC inside the load, and cloud-init-local is ordered after it.
        _, phases = renders_phases()
        prep = phases["prep"]
        self.assertIn("echo ena > /etc/modules-load.d/fcvm-fleet-nic.conf", prep)
        self.assertIn("install -d /etc/systemd/system/cloud-init-local.service.d", prep)
        self.assertIn("printf '[Unit]\\nAfter=systemd-modules-load.service\\n' > "
                      "/etc/systemd/system/cloud-init-local.service.d/10-fcvm-fleet-nic.conf", prep)
        # the boot path stays Ubuntu's: no initramfs module list, no GRUB_FORCE_PARTUUID override
        self.assertNotIn("/etc/initramfs-tools/modules", prep)
        self.assertNotIn("GRUB_FORCE_PARTUUID", prep)
        self.assertNotIn("95-fcvm-fleet-initrd.cfg", prep)
        self.assertLess(prep.index("/etc/modules-load.d/fcvm-fleet-nic.conf"), prep.index("systemctl daemon-reload"))

    def test_the_build_runs_only_on_the_built_kernel_and_the_reference_boot_line(self):
        _, phases = renders_phases()
        build = phases["build"]
        boot = build.index('python3 "$HERE/host-check.py" boot')
        self.assertLess(boot, build.index('as_user "cd $SRC && make build"'))
        self.assertLess(boot, build.index("store_settled"))

    def test_kitesurf_is_built_at_its_pin_in_a_named_unit_beside_fcvms_build(self):
        source, phases = renders_phases()
        build = phases["build"]
        start = build.index("bg_start fleet-ami-kitesurf")
        self.assertLess(build.index("git checkout -q -f --detach $FCVM_COMMIT"), start)
        self.assertLess(start, build.index('as_user "cd $SRC && make build"'))
        unit = build[start:build.index("\n", build.index("\n", start) + 1)]
        self.assertIn("kitesurf-dist.sh", unit)
        # the flavor's own pin, renders.conf's, not the other benchmark arm's kitesurf_pins.sh
        self.assertIn('"$RENDERS_KITESURF_REV"', unit)
        wait = build.index('bg_wait fleet-ami-kitesurf "$L/kitesurf.log"')
        self.assertLess(wait, build.index('as_user "cd $SRC && make test-fleet-renders-agent'))
        code = "\n".join(line for line in source.splitlines() if not line.lstrip().startswith("#"))
        self.assertNotIn("kitesurf_pins.sh", code)
        self.assertIn('BG_UNITS="fleet-ami-kitesurf"', source)
        dist = (RENDERS / "kitesurf-dist.sh").read_text()
        # the repository's build script runs from a copy whose pins name the flavor's commit
        self.assertIn('bash "$TOOLS/kitesurf_build.sh"', dist)
        self.assertNotIn('bash "$SRC/bench/chromium/kitesurf_build.sh"', dist)
        self.assertIn('--rev "$REV"', dist)
        prepare = dist.index("wpt-engine.mjs prepare")
        bundle = dist.index("build //packages/engine:dist")
        self.assertLess(dist.index("kitesurf_build.sh"), prepare)
        self.assertLess(prepare, bundle)
        # Bazel's default mode, served from its own output directory (its assets are beside it)
        self.assertNotIn("-c opt", dist)
        self.assertNotIn("--compilation_mode", dist)
        self.assertIn('ln -s "$(readlink -f "$out")" "$DIST"', dist)
        self.assertIn("kitesurf_seal.py\" write", dist)

    def run_tools(self, rev):
        """kitesurf-dist.sh's tools(): copies of the build, pins and seal scripts with the pins'
        commit replaced, in a scratch directory."""
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "src/bench/chromium"
            src.mkdir(parents=True)
            for name in ("kitesurf_build.sh", "kitesurf_pins.sh", "kitesurf_seal.py"):
                (src / name).write_bytes((HERE.parents[1] / "bench/chromium" / name).read_bytes())
            program = ("KITESURF_DIST_LIB=1\n. " + shlex.quote(str(RENDERS / "kitesurf-dist.sh")) + "\n"
                       "tools " + shlex.quote(str(Path(tmp) / "src")) + " " + shlex.quote(rev) + " "
                       + shlex.quote(str(Path(tmp) / "tools")) + "\n")
            done = subprocess.run(["bash", "-c", program], capture_output=True, text=True, timeout=30,
                                  env={"PATH": "/usr/bin:/bin"})
            copies = {p.name: p.read_text() for p in (Path(tmp) / "tools").glob("*")} if done.returncode == 0 else {}
            original = (src / "kitesurf_pins.sh").read_text()
            return done, copies, original

    def test_kitesurf_is_built_from_copies_whose_pins_name_the_flavors_commit(self):
        rev = "0123456789abcdef0123456789abcdef01234567"
        done, copies, original = self.run_tools(rev)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(set(copies), {"kitesurf_build.sh", "kitesurf_pins.sh", "kitesurf_seal.py"})
        pins = copies["kitesurf_pins.sh"].splitlines()
        self.assertEqual([line for line in pins if line.startswith("KITESURF_REV=")], ["KITESURF_REV=" + rev])
        # everything else in the pins (node, pnpm, Bazelisk) is the repository's, and the
        # repository's own file is left as it was
        self.assertEqual([line for line in pins if not line.startswith("KITESURF_REV=")],
                         [line for line in original.splitlines() if not line.startswith("KITESURF_REV=")])
        self.assertEqual(original, (HERE.parents[1] / "bench/chromium/kitesurf_pins.sh").read_text())
        for bad in ("main", rev[:12], rev + "0"):
            with self.subTest(rev=bad):
                self.assertNotEqual(self.run_tools(bad)[0].returncode, 0)

    def test_the_flavor_runs_the_recorded_campaigns_configuration(self):
        # The page's reference figures and a live host come from one configuration: the image's
        # settings that the campaign's summary and host records carry are read from them here,
        # never typed. The levels, the viewport, the clones' vCPUs, memory and page size and the
        # engines' recycle threshold are the module's (its defaults, or the search's), not the
        # image's, and are not compared.
        summaries = sorted((HERE.parents[1] / "bench/chromium/results").glob("renders-*-summary.json"))
        self.assertEqual(len(summaries), 1, summaries)
        summary = json.loads(summaries[0].read_text())
        conf = host_check().read_conf((RENDERS / "renders.conf").read_text())
        self.assertEqual(conf["RENDERS_KITESURF_REV"], summary["kitesurf_commit"])
        # The Chromium too: the archive the image fetches is the one the campaign's clones drew with.
        sha, name = (summaries[0].parent / summary["campaign"] / "chromium-min.sha256").read_text().split()
        self.assertEqual((conf["RENDERS_CHROMIUM_SHA256"], conf["RENDERS_CHROMIUM_URL"].rsplit("/", 1)[1]), (sha, name))
        held = next(r for r in summary["regimes"] if r["label"] == "held")
        fcvm, engines = held["sides"]["fcvm"]["setup"], held["sides"]["kitesurf"]["setup"]
        self.assertEqual(conf["RENDERS_MAX_FCVM"], fcvm["max_in_flight"])
        self.assertEqual(conf["RENDERS_MAX_ENGINES"], engines["engines"])
        self.assertEqual(conf["RENDERS_HUGEPAGES"], fcvm["pool_pages"])
        arguments = dict(word.split("=", 1) for word in held["arguments"].split())
        self.assertEqual((arguments["MAX_FCVM"], arguments["MAX_ENGINES"]),
                         (conf["RENDERS_MAX_FCVM"], conf["RENDERS_MAX_ENGINES"]))
        launch = re.search(r"\nRENDERS_TYPE=(\S+)\n", (HERE / "build-ami.sh").read_text()).group(1)
        self.assertEqual(launch, summary["instance_type"])
        # every run booted one line, and the image boots it
        records = sorted((summaries[0].parent / summary["campaign"]).glob("*/host-record.txt"))
        self.assertTrue(records)
        runs = {record.parent.name: host_record(record) for record in records}
        lines = {fields["cmdline"] for fields in runs.values()}
        self.assertEqual(len(lines), 1, lines)
        self.assertEqual(conf["RENDERS_BOOT_PARAMS"], lines.pop())
        for run, fields in runs.items():
            with self.subTest(run=run):
                self.assertEqual(fields["kitesurf"], conf["RENDERS_KITESURF_REV"])
        # the host kernel's version; its hash is the patches' and config fragment's at the
        # commit the image builds
        import tomllib
        host_kernel = tomllib.loads((HERE.parents[1] / "rootfs-config.toml").read_text())[
            "kernel_profiles"]["nested"]["arm64"]["host_kernel"]
        self.assertEqual(summary["kernel"].split("-fcvm-")[0], host_kernel["kernel_version"])

    def test_the_renders_image_is_the_pinned_chromium_release_verified_before_use(self):
        conf = host_check().read_conf((RENDERS / "renders.conf").read_text())
        self.assertRegex(conf["RENDERS_CHROMIUM_URL"],
                         r"^https://github\.com/ejc3/fcvm/releases/download/[^/]+/chromium-min-[0-9.]+-arm64\.tar\.zst$")
        self.assertRegex(conf["RENDERS_CHROMIUM_SHA256"], r"^[0-9a-f]{64}$")
        self.assertEqual(conf["RENDERS_IMAGE"], "localhost/chromium-bench-min")
        _, phases = renders_phases()
        build = phases["build"]
        order = [build.index(word) for word in ('make bench-chromium-request-build', '$RENDERS_CHROMIUM_URL',
                 'sha256sum -c', 'tar --zstd -xf', 'bench/chromium-min/pages-image.sh $CHROMIUM $RENDERS_IMAGE')]
        self.assertEqual(order, sorted(order))
        check = next(line for line in phases["build"].splitlines() if "make test-fleet-renders-agent OUT=" in line)
        self.assertIn("IMAGE=$RENDERS_IMAGE", check)

    def test_the_build_writes_the_agents_environment_and_runs_the_agent_check(self):
        _, phases = renders_phases()
        build = phases["build"]
        env = build.index('python3 "$HERE/host-check.py" agent-env > /etc/fcvm-fleet/renders.env')
        record = build.index('python3 "$HERE/host-check.py" record')
        check = build.index('as_user "cd $SRC && make test-fleet-renders-agent')
        self.assertLess(build.index('bg_wait fleet-ami-kitesurf'), record)
        self.assertLess(record, env)
        self.assertLess(env, check)
        line = build[build.rindex("\n", 0, check):build.index("\n", check)]
        for word in ("CASES=running", "FCVM=/usr/local/bin/fcvm", "TAG=$RENDERS_SNAPSHOT_TAG",
                     "KITESURF=$RENDERS_KITESURF", "DIST=$RENDERS_DIST",
                     "MAX_FCVM=$RENDERS_CHECK_MAX_FCVM", "MAX_ENGINES=$RENDERS_CHECK_MAX_ENGINES"):
            self.assertIn(word, line)
        self.assertLess(check, build.index('python3 "$HERE/host-check.py" host'))
        # the build's run asserts its own cases and that none failed, rather than printing them;
        # it serves the frame socket (renders_bench.sh's default), so its cases are the check's
        # with the frame socket's (#2760)
        self.assertNotIn("FRAMES=", line)
        names = json.dumps(list(guest.AGENT_CHECK_RUNNING_CASES), separators=(",", ":"))
        assertion = "jq -e '[.rows[].case] == " + names + " and .failed == []' /mnt/fcvm-btrfs/renders/build-check.agent-check.json"
        self.assertIn(assertion, build)
        self.assertLess(check, build.index(assertion))
        self.assertNotIn("jq -c '{cases, failed}'", build)

    def test_the_bake_packs_the_store_without_kitesurfs_build_only_state_and_checks_the_host(self):
        _, phases = renders_phases()
        bake = phases["bake"]
        pack = bake.index('python3 "$HERE/../host/store-pack.py"')
        call = bake[pack:bake.index("\n", bake.index("--exclude=./windows/src" if "windows" in bake else "kitesurf/bazelisk", pack))]
        for excluded in ("./vm-disks", "./state", "./cache", "./cargo-target*", "./renders",
                         "./kitesurf/downloads", "./kitesurf/npm-cache", "./kitesurf/pnpm-store",
                         "./kitesurf/cache", "./kitesurf/bazelisk"):
            self.assertIn("--exclude='" + excluded + "'" if "*" in excluded else "--exclude=" + excluded, call)
        for kept in ("./snapshots", "./kitesurf/bazel-root", "./kitesurf/src", "./image-cache"):
            self.assertNotIn("--exclude=" + kept, call)
        self.assertLess(pack, bake.index('python3 "$HERE/host-check.py" host'))
        self.assertLess(bake.index('python3 "$HERE/host-check.py" host'), bake.index("\n  root_has_room"))
        self.assertIn('STORE_S3_PREFIX=%s', bake)

    def test_the_build_exports_its_own_images_into_an_empty_cache(self):
        # A build from a base image starts on that image's store, and nothing removed the exports
        # of earlier builds' container images, which every host restored at each boot (#2344).
        _, phases = renders_phases()
        build = phases["build"]
        clear = build.index("\n  rm -rf /mnt/fcvm-btrfs/image-cache/*\n")
        self.assertLess(build.index("store_settled"), clear)
        for later in ("bg_start ", "make setup-default", "make bench-chromium-request-build", "make test-fleet-renders-agent"):
            with self.subTest(later=later):
                self.assertLess(clear, build.index(later))

    def test_the_bake_keeps_only_the_root_disk_this_builds_setup_names(self):
        source, phases = renders_phases()
        # tee must not hide a setup that failed
        self.assertIn("\nset -euo pipefail\n", source)
        self.assertIn('as_user "cd $SRC && make setup-default" | tee "$S/setup-default.txt"', phases["build"])
        prune = phases["bake"].index('\n  prune_root_disks /mnt/fcvm-btrfs "$S/setup-default.txt"\n')
        self.assertLess(prune, phases["bake"].index('python3 "$HERE/../host/store-pack.py"'))
        # the words it reads are the ones fcvm setup prints
        self.assertIn("Rootfs ready: {}", (HERE.parents[1] / "src/commands/setup.rs").read_text())
        fn = re.search(r"^prune_root_disks\(\) \{\n.*?^\}\n", source, re.S | re.M)[0]
        with tempfile.TemporaryDirectory() as root:
            store, out = Path(root, "store"), Path(root, "setup.txt")
            names = ["kernels/vmlinux-old.bin", "rootfs/layer2-new.raw", "rootfs/layer2-now.raw", "rootfs/layer2-old.raw"]
            for name in names:
                (store / name).parent.mkdir(parents=True, exist_ok=True)
                (store / name).write_text(name)

            def prune(text):
                out.write_text(text)
                done = subprocess.run(["bash", "-c", "set -euo pipefail\n" + fn + 'prune_root_disks "$@"', "-",
                                       str(store), str(out)], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
                return done.returncode, sorted(str(f.relative_to(store)) for f in store.rglob("*") if f.is_file())
            for case, text in {"an empty output": "", "a setup that stopped before it": "  ✓ Kernel ready: /k\n",
                               "a disk that is not there": f"  ✓ Rootfs ready: {store}/rootfs/layer2-gone.raw\n",
                               "a disk of another store": "  ✓ Rootfs ready: /other/rootfs/layer2-now.raw\n"}.items():
                with self.subTest(case=case):
                    self.assertEqual(prune(text), (1, names))
            self.assertEqual(prune(f"noise\n  ✓ Rootfs ready: {store}/rootfs/layer2-now.raw\n  ✓ Initrd ready: /i\n"),
                             (0, ["kernels/vmlinux-old.bin", "rootfs/layer2-now.raw"]))

    def test_the_packed_store_holds_every_file_of_kitesurfs_sealed_tree(self):
        # The validator checks the restored tree against the seal the build wrote. An exclude's "*"
        # crosses "/", so "./*.lock" dropped Kitesurf's five tracked lock files and every renders
        # image from 2026-12-19 on failed that check.
        spec = importlib.util.spec_from_file_location("store_pack", HERE / "host/store-pack.py")
        packer = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(packer)
        source = (HERE / "renders/build.sh").read_text().replace("\\\n", " ")
        call = re.search(r'^  python3 "\$HERE/\S*store-pack\.py" .*$', source, re.M)[0]
        excludes = [word.partition("=")[2] for word in shlex.split(call) if word.startswith("--exclude=")]
        tree = {"./kitesurf/src/" + name for name in (
            "Cargo.lock", "MODULE.bazel.lock", "scripts/lint/rust-check/Cargo.lock", "package.json",
            "cache/x", "state/x", "renders/x", "node_modules/p/yarn.lock", "vm-disks/x")}
        with tempfile.TemporaryDirectory() as root:
            for name in tree | {"./kitesurf/cache/x"}:
                path = Path(root, name)
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b"x")
            _, groups = packer.walk(root, excludes)
        self.assertEqual({name for _, names in groups for name in names}, tree)

    def test_a_refused_seal_says_why(self):
        module, _ = pipeline.renders_conf(HERE.parents[1])
        said = "BLOCKED: tracked files in /mnt/fcvm-btrfs/kitesurf/src differ from " + "f" * 40 + "\n"
        problem = module.seal_problem(subprocess.CompletedProcess([], 1, "", said))
        self.assertIn("tracked files in /mnt/fcvm-btrfs/kitesurf/src differ", problem)
        # The record keeps it (pipeline_guest.plain): a problem with other text is dropped whole.
        self.assertEqual(guest.plain([problem]), [problem])
        odd = module.seal_problem(subprocess.CompletedProcess([], 1, "", "Traceback <x>\n" + "é//" * 200))
        self.assertEqual(guest.plain([odd]), [odd])
        self.assertIsNone(module.seal_problem(subprocess.CompletedProcess([], 0, "{}", "")))
        self.assertIn("no node", module.seal_problem(None))

    def test_the_recipe_reuses_the_gpu_hosts_store_unit_and_scripts(self):
        _, phases = renders_phases()
        for name in ("store.sh", "s3-cat.py", "store-pack.py", "fcvm-fleet-store.service"):
            self.assertFalse((RENDERS / name).exists(), name + " must be the host recipe's, not a copy")
        for phase in ("prep", "bake"):
            with self.subTest(phase=phase):
                self.assertIn('"$HERE/../host/store.sh" "$HERE/../host/s3-cat.py"', phases[phase])
                self.assertIn('"$HERE/../host/fcvm-fleet-store.service"', phases[phase])
        enable = [line for line in phases["prep"].splitlines() if line.strip().startswith("systemctl enable ")]
        self.assertEqual(len(enable), 1)
        for unit in ("fcvm-fleet-hugepages.service", "fcvm-fleet-store.service"):
            self.assertIn(unit, enable[0])
        # The agent is re-enabled on a line of its own (test_multi_user_target_does_not_wait_...).
        self.assertIn("\n  systemctl reenable fcvm-fleet-renders-agent.service\n", phases["prep"] + "\n")

    def test_the_agents_unit_is_the_benchs_unit(self):
        unit = unit_settings(RENDERS / "fcvm-fleet-renders-agent.service")
        bench = (HERE.parents[1] / "bench/chromium/renders_bench.sh").read_text()
        props = re.search(r"\nunit_props\(\) \{\n(.*?)\n\}\n", bench, re.S).group(1)
        for key, value in re.findall(r"-p ([A-Za-z]+)=([^ \"\\]+)", props):
            if key == "User":
                continue  # the caller there; the build user here
            with self.subTest(key=key):
                self.assertEqual(unit.get(key), [value])
        conf = host_check().read_conf((RENDERS / "renders.conf").read_text())
        self.assertEqual(unit["User"], [conf["RENDERS_USER"]])
        # the default KillMode: with mixed, systemd kills the module's reaper with the agent
        self.assertNotIn("KillMode", unit)
        self.assertIn("XDG_RUNTIME_DIR=/run/user/" + conf["RENDERS_UID"], " ".join(unit["Environment"]))
        self.assertIn("HOME=/home/" + conf["RENDERS_USER"], " ".join(unit["Environment"]))
        self.assertEqual(unit["EnvironmentFile"], ["/etc/fcvm-fleet/agent.env", "/etc/fcvm-fleet/renders.env",
                                                   "-/run/fcvm-fleet-renders/address.env"])
        self.assertEqual(unit["ExecStart"],
                         ["/usr/local/bin/fcvm fleet agent $FLEET_AGENT_ARGS $RENDERS_AGENT_ARGS $RENDERS_FRAME_ARGS"
                          " $RENDERS_ADDRESS_ARGS"])
        # the certificate's directory is the unit's own runtime directory, the user's alone
        self.assertEqual((unit["RuntimeDirectory"], unit["RuntimeDirectoryMode"]), (["fcvm-fleet-tls"], ["0700"]))
        self.assertIn("--tls-dir /run/" + unit["RuntimeDirectory"][0], conf["RENDERS_FRAME_ARGS"])
        # no capability: the image's sysctl lets the user bind 443
        self.assertNotIn("AmbientCapabilities", unit)
        self.assertIn("net.ipv4.ip_unprivileged_port_start=0", (RENDERS / "build.sh").read_text())
        self.assertEqual(unit["ConditionPathExists"], ["/etc/fcvm-fleet/agent.env"])
        self.assertEqual(unit["AssertPathExists"], ["/etc/fcvm-fleet/renders.conf"])
        for key in ("Requires", "After"):
            words = " ".join(unit[key]).split()
            for name in ("cve-2026-98432-mitigation.service", "fcvm-fleet-hugepages.service", "fcvm-fleet-store.service",
                         "fcvm-fleet-renders-address.service", "fcvm-fleet-renders-nic.service"):
                self.assertIn(name, words, key)
        self.assertEqual(unit["ExecStartPre"],
                         ["/usr/bin/python3 /usr/local/lib/fcvm-fleet/host-check.py user-data $FLEET_AGENT_ARGS"])
        self.assertIn("user@" + conf["RENDERS_UID"] + ".service", " ".join(unit["After"]).split())

    def test_the_address_unit_runs_as_root_before_the_agent_on_a_fleet_host_only(self):
        unit = unit_settings(RENDERS / "fcvm-fleet-renders-address.service")
        self.assertEqual(unit["Type"], ["oneshot"])
        self.assertEqual(unit["ExecStart"], ["/usr/local/lib/fcvm-fleet/renders-address.sh"])
        self.assertNotIn("User", unit)
        self.assertIn("fcvm-fleet-renders-agent.service", unit["Before"][0].split())
        self.assertEqual(unit["ConditionPathExists"], ["/etc/fcvm-fleet/agent.env"])
        _, phases = renders_phases()
        for phase in ("prep", "bake"):
            self.assertIn('"$HERE/renders-address.sh"', phases[phase])
            self.assertIn('"$HERE/fcvm-fleet-renders-address.service"', phases[phase])
        self.assertIn("fcvm-fleet-renders-address.service", phases["prep"][phases["prep"].index("systemctl enable "):])

    def test_the_nic_unit_runs_as_root_before_the_agent_on_every_boot(self):
        unit = unit_settings(RENDERS / "fcvm-fleet-renders-nic.service")
        self.assertEqual(unit["Type"], ["oneshot"])
        self.assertEqual(unit["ExecStart"], ["/usr/bin/python3 /usr/local/lib/fcvm-fleet/host-check.py nic-pin"])
        self.assertNotIn("User", unit)
        self.assertIn("fcvm-fleet-renders-agent.service", unit["Before"][0].split())
        self.assertEqual(unit["ConditionPathExists"], ["/etc/fcvm-fleet/renders.conf"])
        _, phases = renders_phases()
        for phase in ("prep", "bake"):
            self.assertIn('"$HERE/fcvm-fleet-renders-nic.service"', phases[phase])
        prep = phases["prep"]
        self.assertIn("fcvm-fleet-renders-nic.service", prep[prep.index("systemctl enable "):])
        self.assertIn("systemctl mask irqbalance.service", prep)

    def test_a_timer_puts_the_nic_back_on_the_harness_every_minute(self):
        timer = unit_settings(RENDERS / "fcvm-fleet-renders-nic-check.timer")
        self.assertEqual((timer["OnActiveSec"], timer["OnUnitActiveSec"]), (["1min"], ["1min"]))
        self.assertEqual(timer["WantedBy"], ["timers.target"])
        unit = unit_settings(RENDERS / "fcvm-fleet-renders-nic-check.service")
        self.assertEqual(unit["Type"], ["oneshot"])
        # not RemainAfterExit: a oneshot that stays active is not started again by its timer
        self.assertNotIn("RemainAfterExit", unit)
        self.assertNotIn("User", unit)
        self.assertEqual(unit["ExecStart"], ["/usr/bin/python3 /usr/local/lib/fcvm-fleet/host-check.py nic-recheck"])
        self.assertIn("fcvm-fleet-renders-nic.service", unit["After"][0].split())
        for settings in (timer, unit):
            self.assertEqual(settings["ConditionPathExists"], ["/etc/fcvm-fleet/renders.conf"])
        _, phases = renders_phases()
        for phase in ("prep", "bake"):
            for name in ("fcvm-fleet-renders-nic-check.service", "fcvm-fleet-renders-nic-check.timer"):
                self.assertIn(f'"$HERE/{name}"', phases[phase])
        prep = phases["prep"]
        self.assertIn("fcvm-fleet-renders-nic-check.timer", prep[prep.index("systemctl enable "):])
        self.assertIn("fcvm-fleet-renders-nic-check.timer", host_check().UNITS)

    def address_script(self, files, route="default via fe80::1 dev ens5 proto ra metric 1024\n"):
        with tempfile.TemporaryDirectory() as tmp:
            imds = Path(tmp, "imds")
            for name, text in files.items():
                Path(imds, name).parent.mkdir(parents=True, exist_ok=True)
                Path(imds, name).write_text(text)
            ip = Path(tmp, "ip")
            ip.write_text('#!/bin/sh\nif [ "$2" = route ]; then printf %s "$ROUTE"; else echo "$@" >> "$LOG"; fi\n')
            ip.chmod(0o755)
            env = {"PATH": "/usr/bin:/bin", "IMDS_DIR": str(imds), "IP": str(ip), "OUT": tmp + "/run/address.env",
                   "LOG": tmp + "/ip.log", "ROUTE": route}
            done = subprocess.run(["bash", str(RENDERS / "renders-address.sh")], env=env, capture_output=True,
                                  text=True, timeout=30)
            out = Path(env["OUT"]).read_text() if Path(env["OUT"]).exists() else None
            log = Path(env["LOG"]).read_text() if Path(env["LOG"]).exists() else ""
            return done, out, log

    def test_the_address_unit_puts_the_prefixs_first_address_on_the_host_and_writes_the_agents_words(self):
        mac = "0e:00:00:00:00:01"
        key = f"network/interfaces/macs/{mac}/ipv6-prefix"
        # a made-up global /80 and a private address
        files = {"mac": mac, key: "2600:1f00:aaaa:bbbb:cccc::/80\n", "local-ipv4": "10.20.30.40"}
        done, out, log = self.address_script(files)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(log, "-6 addr replace 2600:1f00:aaaa:bbbb:cccc::1/128 dev ens5 nodad\n")
        self.assertEqual(out, 'RENDERS_ADDRESS_ARGS="--publish-ip 10.20.30.40 --public-ipv4-from-imds'
                              ' --frames-ipv6 2600:1f00:aaaa:bbbb:cccc::1"\n')
        # a VPC's address may be in the shared address space (RFC 6598), which AWS allows for
        # a VPC's CIDR and Python does not count as private (#2160)
        done, out, log = self.address_script({**files, "local-ipv4": "100.64.1.2"})
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("--publish-ip 100.64.1.2 ", out)
        # anything else fails, writes nothing and adds no address
        hostile = [
            ({**files, "local-ipv4": "100.128.0.1"}, None),
            ({**files, key: ""}, None), ({**files, "local-ipv4": ""}, None), (files, ""),
            ({**files, "local-ipv4": "10.20.30.40\" --dial x"}, None),
            ({**files, "local-ipv4": "10.20.30.40\nRENDERS_ADDRESS_ARGS=x"}, None),
            ({**files, "local-ipv4": "10.20.30.40 x"}, None),
            ({**files, "local-ipv4": "52.1.2.3"}, None),
            ({**files, "local-ipv4": "127.0.0.1"}, None),
            ({**files, key: "10.0.0.0/8"}, None), ({**files, key: "::/0"}, None),
            ({**files, key: "fe80::/80"}, None), ({**files, key: "2001:db8:1:2:3::/80"}, None),
            ({**files, key: "2600:1f00:aaaa:bbbb::/64"}, None),
            ({**files, key: "2600:1f00:aaaa:bbbb:cccc::5/80"}, None),
            ({**files, key: "2600:1f00:aaaa:bbbb:cccc::/80\"x"}, None),
            ({**files, "mac": "0e:00:00:00:00:01/../x"}, None), ({**files, "mac": "0e:00 00:00:00:01"}, None),
            ({**files, "mac": "0e:00:00:00:00:0\""}, None),
            (files, "default via fe80::1 dev a/b proto ra\n"),
            (files, "default via fe80::1 dev a\"b proto ra\n"),
        ]
        for broken, route in hostile:
            with self.subTest(files=broken, route=route):
                done, out, log = self.address_script(broken, *(() if route is None else (route,)))
                self.assertNotEqual(done.returncode, 0)
                self.assertIsNone(out)
                self.assertEqual(log, "")

    def test_the_pool_is_reserved_early_in_boot_and_before_the_store(self):
        unit = unit_settings(RENDERS / "fcvm-fleet-hugepages.service")
        self.assertEqual(unit["DefaultDependencies"], ["no"])
        before = " ".join(unit["Before"]).split()
        self.assertIn("sysinit.target", before)
        self.assertIn("fcvm-fleet-store.service", before)
        self.assertNotIn("After", unit)
        self.assertEqual(unit["ExecStart"], ["/usr/local/lib/fcvm-fleet/hugepages.sh"])
        self.assertEqual(unit["WantedBy"], ["sysinit.target"])
        self.assertEqual(unit["Type"], ["oneshot"])
        self.assertEqual(unit["RemainAfterExit"], ["yes"])

    def run_pool(self, granted):
        """hugepages.sh against a stand-in for the kernel that grants at most `granted` pages."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "conf").write_text('RENDERS_HUGEPAGES=34000\n')
            (root / "nr").write_text("0\n")
            program = ("HUGEPAGES_LIB=1\n. " + shlex.quote(str(RENDERS / "hugepages.sh")) + "\n"
                       "pool_ask() { local n=$1; [ \"$n\" -le " + str(granted) + " ] || n=" + str(granted) + "; echo \"$n\" > \"$POOL\"; }\n"
                       "compact() { echo compacted >> " + shlex.quote(str(root / "compacted")) + "; }\n"
                       "main\n")
            result = subprocess.run(["bash", "-c", program], capture_output=True, text=True, timeout=30,
                env={"PATH": "/usr/bin:/bin", "RENDERS_CONF": str(root / "conf"), "POOL": str(root / "nr"),
                     "POOL_TRIES": "3"})
            compacted = (root / "compacted").read_text().count("compacted") if (root / "compacted").exists() else 0
            return result, compacted

    def test_the_pool_fails_its_unit_when_the_kernel_gives_fewer_pages(self):
        result, compacted = self.run_pool(34000)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(compacted, 0)
        result, compacted = self.run_pool(33999)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("33999 of 34000", result.stdout + result.stderr)
        self.assertEqual(compacted, 2, "it compacts memory and asks again before it gives up")

    def test_the_agent_can_bind_the_replays_ports_and_use_userfaultfd(self):
        # The module's replays listen on 80, 443 and 53 of loopback and its clones use
        # userfaultfd; the agent runs as the build user, as the recorded campaign's module did.
        _, phases = renders_phases()
        conf = re.search(r"cat > /etc/sysctl\.d/99-fcvm\.conf <<'X'\n(.*?)\nX\n", phases["prep"], re.S).group(1)
        keys = dict(line.split("=", 1) for line in conf.splitlines() if "=" in line and not line.startswith("#"))
        self.assertEqual(keys["net.ipv4.ip_unprivileged_port_start"], "0")
        self.assertEqual(keys["vm.unprivileged_userfaultfd"], "1")
        self.assertEqual(keys["kernel.unprivileged_userns_clone"], "1")
        self.assertEqual(keys["kernel.apparmor_restrict_unprivileged_userns"], "0")
        self.assertIn("sysctl -e -p /etc/sysctl.d/99-fcvm.conf", phases["prep"])
        self.assertIn('usermod -aG kvm "$U"', phases["prep"])


def conditions_hold(unit, present):
    """Whether systemd would start `unit` where only the files in `present` exist."""
    for value in unit.get("ConditionPathExists", []):
        absent = value.startswith("!")
        if (value.lstrip("!") in present) == absent:
            return False
    return True


class StartsRoleTests(unittest.TestCase):
    """The image's second role: a host that runs only the Starts demo, chosen by the environment
    file its user data writes (fleet/ami/README.md, "The Starts role")."""

    UNIT = RENDERS / "fcvm-fleet-starts-agent.service"
    ROLE_UNITS = {"renders-agent": "fcvm-fleet-renders-agent.service", "renders-address": "fcvm-fleet-renders-address.service",
                  "starts-agent": "fcvm-fleet-starts-agent.service"}

    def setUp(self):
        self.check = host_check()

    def conf(self):
        return self.check.read_conf((RENDERS / "renders.conf").read_text())

    def test_the_users_data_file_chooses_one_roles_units(self):
        units = {role: unit_settings(RENDERS / name) for role, name in self.ROLE_UNITS.items()}
        image = {"/etc/fcvm-fleet/renders.conf", "/etc/fcvm-fleet/renders.env", "/etc/fcvm-fleet/starts.env"}
        renders, starts = "/etc/fcvm-fleet/agent.env", "/etc/fcvm-fleet/starts-agent.env"
        for files, want in ((set(), set()), ({renders}, {"renders-agent", "renders-address"}), ({starts}, {"starts-agent"}),
                            ({renders, starts}, {"renders-agent", "renders-address"})):
            with self.subTest(files=sorted(files)):
                self.assertEqual({role for role, unit in units.items() if conditions_hold(unit, image | files)}, want)

    def test_the_unit_runs_the_agent_as_root_with_the_clone_cgroups_unit(self):
        unit = unit_settings(self.UNIT)
        self.assertNotIn("User", unit)
        for key, value in (("Delegate", "yes"), ("DelegateSubgroup", "agent"), ("LimitNOFILE", "1048576"),
                           ("LimitMEMLOCK", "infinity"), ("TasksMax", "infinity"), ("Restart", "on-failure")):
            with self.subTest(key=key):
                self.assertEqual(unit[key], [value])
        for key in ("Requires", "After"):
            words = " ".join(unit[key]).split()
            self.assertIn("cve-2026-98432-mitigation.service", words)
            self.assertIn("fcvm-fleet-store.service", words)
        self.assertEqual(unit["EnvironmentFile"], ["/etc/fcvm-fleet/starts-agent.env", "/etc/fcvm-fleet/starts.env"])
        self.assertEqual(unit["ExecStart"], ["/usr/local/bin/fcvm fleet agent $FLEET_AGENT_ARGS $STARTS_AGENT_ARGS"])
        self.assertEqual(unit["ExecStartPre"],
                         ["/usr/bin/python3 /usr/local/lib/fcvm-fleet/host-check.py starts-user-data $FLEET_AGENT_ARGS"])

    def test_the_environment_is_the_roles_words_with_the_rate_in_one_place(self):
        conf = self.conf()
        self.assertEqual(conf["STARTS_RATE"], "1300")
        text = self.check.starts_env(conf)
        lines = [line for line in text.splitlines() if line and not line.startswith("#")]
        self.assertEqual(len(lines), 1)
        words = re.fullmatch(r'STARTS_AGENT_ARGS="([^"]+)"', lines[0]).group(1).split()
        self.assertEqual(words, ["--starts-only", "--starts-image", "localhost/fcvm-starts:fleet", "--starts-rate", "1300",
                                 "--image", "unused", "--base-port", "1", "--host-from-imds", "--publish-ip", "0.0.0.0",
                                 "--tls-publish-base", "20200", "--public-ipv4-from-imds", "--ipv6-prefix-from-imds"])
        self.assertIn("--starts-rate 900 ", self.check.starts_env({**conf, "STARTS_RATE": "900"}))
        # one place: no other file of the recipe holds the number
        for path in RENDERS.iterdir():
            if path.is_file() and path.name != "renders.conf":
                self.assertNotRegex(path.read_text(), r"\b1300\b", path.name)
        for bad in ({"STARTS_RATE": "fast"}, {"STARTS_RATE": "0"}, {"STARTS_IMAGE": "a b"}):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self.check.starts_env({**conf, **bad})

    def test_no_option_is_in_both_the_images_words_and_the_user_datas(self):
        words = self.check.starts_env(self.conf()).rsplit('STARTS_AGENT_ARGS="', 1)[1].split('"')[0].split()
        ours = {word for word in words if word.startswith("--")}
        self.assertEqual(ours & set(self.check.USER_DATA_OPTIONS), set())
        shape = ["--dial", "wss://coord.example.test/agent", "--access-secret", "example/agent-token",
                 "--tls-secret", "example/tls", "--secret-region", "example-region",
                 "--spot-notice-url", "http://169.254.169.254", "--store-ready-file", "/var/lib/fcvm-fleet/store-ready"]
        self.assertEqual(self.check.user_data_problems(shape, self.check.STARTS_ROLE), [])
        problems = self.check.user_data_problems([*shape, "--starts-rate", "2000"], self.check.STARTS_ROLE)
        self.assertEqual(len(problems), 1)
        self.assertIn("--starts-rate in the user data's starts-agent.env is the image's to give (starts.env)", problems[0])

    def test_the_build_makes_the_image_in_roots_store_and_the_environment(self):
        _, phases = renders_phases()
        build, bake, prep = phases["build"], phases["bake"], phases["prep"]
        step = build[build.index("  step starts-image\n"):build.index("  step kitesurf\n")]
        self.assertIn('as_user "cd $SRC && make starts-image STARTS_IMAGE=$STARTS_IMAGE"', step)
        self.assertIn('as_user "podman save --format oci-archive $STARTS_IMAGE -o /mnt/fcvm-btrfs/starts.oci.tar"', step)
        self.assertIn("\n  podman load -q -i /mnt/fcvm-btrfs/starts.oci.tar\n", step)
        self.assertIn("\n  rm -f /mnt/fcvm-btrfs/starts.oci.tar\n", step)
        write = build.index('python3 "$HERE/host-check.py" starts-env > /etc/fcvm-fleet/starts.env')
        self.assertLess(write, build.index('python3 "$HERE/host-check.py" host'))
        self.assertLess(build.index('as_user "cd $SRC && make build"'), build.index("  step starts-image\n"))
        for phase in (prep, bake):
            self.assertIn('"$HERE/fcvm-fleet-starts-agent.service"', phase)
        self.assertIn("[ -s /etc/fcvm-fleet/starts.env ] ||", bake)
        self.assertIn("starts-image", guest.PHASE_STEPS[("renders", "build")])

    def test_no_base_snapshot_is_baked(self):
        # A host makes its own at boot: nothing checks that a snapshot restores on another CPU model.
        _, phases = renders_phases()
        self.assertIn("--exclude=./starts ", phases["bake"].replace("\\\n", " "))
        self.assertNotIn("starts-demo", phases["build"])

    def test_the_images_agent_is_part_of_the_guarded_set_and_no_enrollment_is_imaged(self):
        self.assertEqual(guest.GUARDED_UNITS["fcvm-fleet-starts-agent.service"], "renders")
        removed = []
        with patch.object(guest.Path, "unlink", lambda path, missing_ok=False: removed.append(str(path))), \
                patch.object(guest.Path, "exists", lambda path: False), patch.object(guest, "command", lambda *a, **k: ""):
            guest.clean_identity()
        self.assertIn("/etc/fcvm-fleet/starts-agent.env", removed)
        with patch.object(guest.Path, "exists", lambda path: str(path) == "/etc/fcvm-fleet/starts-agent.env"), \
                self.assertRaisesRegex(RuntimeError, "enrollment"):
            guest.sanitized()

    def test_an_image_without_the_starts_image_or_its_environment_fails_the_host_check(self):
        conf = self.conf()
        with tempfile.TemporaryDirectory() as tmp:
            env = Path(tmp, "starts.env")
            asked = []
            def podman(code):
                return lambda args, **kwargs: asked.append(args) or SimpleNamespace(returncode=code, stdout="", stderr="")
            def problems(code=0):
                with patch.object(self.check, "STARTS_ENV", env):
                    return self.check.starts_problems(conf, podman(code))
            env.write_text(self.check.starts_env(conf))
            self.assertEqual(problems(), [])
            # root's store: this check runs as root, and asks podman with no user
            self.assertEqual(asked, [["podman", "image", "exists", "localhost/fcvm-starts:fleet"]])
            self.assertEqual(problems(1), ["root's podman store has no Starts image"])
            env.write_text(self.check.starts_env({**conf, "STARTS_RATE": "300"}))
            self.assertEqual(problems(), ["starts.env is not what renders.conf gives"])
            env.unlink()
            self.assertEqual(problems(), ["starts.env is not what renders.conf gives"])
        self.assertIn("fcvm-fleet-starts-agent.service", self.check.UNITS)
        body = (RENDERS / "host-check.py").read_text().split("def check_host(conf):", 1)[1].split("\ndef ", 1)[0]
        self.assertIn("problems += starts_problems(conf)", body)


class RendersHostCheckTests(unittest.TestCase):
    PARAMS = "kvm-arm.mode=nested arm64.nv2"
    RELEASE = "7.3.3-fcvm-0123456789ab"
    LINE = "BOOT_IMAGE=/vmlinuz-7.3.3-fcvm-0123456789ab root=PARTUUID=00000000-01 ro console=tty1 console=ttyS0 " \
           "nvme_core.io_timeout=4294967295 kvm-arm.mode=nested arm64.nv2"

    BASE = "BOOT_IMAGE root ro console nvme_core.io_timeout panic"

    def setUp(self):
        self.check = host_check()

    def test_the_reference_boot_line_passes(self):
        self.assertEqual(self.check.boot_problems(self.RELEASE, self.RELEASE, self.LINE, self.PARAMS, self.BASE), [])

    def test_the_boot_line_holds_only_the_base_parameters_and_the_two(self):
        # an allowlist: anything outside the image's base parameters and RENDERS_BOOT_PARAMS fails,
        # named by its key alone (a value could be an id)
        for extra in ("kpti=0", "ssbd=force-off", "nospectre_v2", "idle=poll", "irqaffinity=0-3",
                      "kvm-arm.vgic_v4_enable=1", "arm64.nopauth", "init_on_alloc=0", "quiet"):
            with self.subTest(extra=extra):
                problems = self.check.boot_problems(self.RELEASE, self.RELEASE, self.LINE + " " + extra,
                                                    self.PARAMS, self.BASE)
                self.assertEqual(len(problems), 1, problems)
                self.assertIn(extra.split("=", 1)[0], problems[0])
                if "=" in extra:
                    self.assertNotIn(extra.split("=", 1)[1], problems[0])
        conf = self.conf()
        self.assertEqual(conf["RENDERS_BOOT_BASE_KEYS"].split(), self.BASE.split())

    def test_no_parameter_the_host_record_keeps_can_be_present_unrecorded(self):
        # bench/chromium/renders_host_record.py keeps these parameters in a run's record; on the
        # image's boot line each is one of RENDERS_BOOT_PARAMS or refused by the boot check
        spec = importlib.util.spec_from_file_location("renders_host_record",
                                                      HERE.parents[1] / "bench/chromium/renders_host_record.py")
        record = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(record)
        conf = self.conf()
        wanted = {token.split("=", 1)[0] for token in conf["RENDERS_BOOT_PARAMS"].split()}
        base = set(conf["RENDERS_BOOT_BASE_KEYS"].split())
        self.assertFalse(wanted & base)
        for key in record.KERNEL_PARAMETERS:
            with self.subTest(key=key):
                self.assertNotIn(key, base)
                if key not in wanted:
                    line = self.LINE + " " + key + "=1"
                    self.assertTrue(self.check.boot_problems(self.RELEASE, self.RELEASE, line,
                                                             conf["RENDERS_BOOT_PARAMS"], conf["RENDERS_BOOT_BASE_KEYS"]))

    def test_a_boot_line_that_differs_from_the_reference_fails(self):
        for line in (self.LINE + " numa=off", self.LINE + " numa=on", self.LINE.replace(" arm64.nv2", ""),
                     self.LINE.replace("kvm-arm.mode=nested", "kvm-arm.mode=nvhe"),
                     self.LINE + " hugepages=34000", self.LINE + " mitigations=off",
                     self.LINE + " transparent_hugepage=never"):
            with self.subTest(line=line[-40:]):
                self.assertTrue(self.check.boot_problems(self.RELEASE, self.RELEASE, line, self.PARAMS, self.BASE))

    BUILTIN = "kernel/drivers/net/ethernet/amazon/ena/ena.ko\n"
    AFTER = {"After": "systemd-remount-fs.service systemd-modules-load.service systemd-journald.socket"}

    LOADER = {"LoadState": "loaded", "ActiveState": "active", "Result": "success"}

    def test_the_nic_driver_is_loaded_before_cloud_init_looks_for_a_nic(self):
        check = self.check.nic_load_problems
        self.assertEqual(check("ena", "# a comment\nena\n", True, self.AFTER, self.LOADER, ""), [])
        cases = (
            ({"modules_load": None}, "/etc/modules-load.d/fcvm-fleet-nic.conf"),
            ({"modules_load": "enax\n"}, "ena"),
            ({"modules_load": "# ena\n"}, "ena"),
            ({"dropin": False}, "10-fcvm-fleet-nic.conf"),
            ({"after": {"After": "systemd-remount-fs.service"}}, "systemd-modules-load.service"),
            ({"after": {}}, "is not ordered after"),
            ({"after": None}, "is unknown"),
            # the loader masked, failed or not run: the files and the order are no load
            ({"loader": {**self.LOADER, "LoadState": "masked", "ActiveState": "inactive"}}, "LoadState=masked"),
            ({"loader": {**self.LOADER, "ActiveState": "failed", "Result": "exit-code"}}, "did not run with success"),
            ({"loader": {**self.LOADER, "Result": "exit-code"}}, "Result=exit-code"),
            ({"loader": {**self.LOADER, "ActiveState": "inactive"}}, "ActiveState=inactive"),
            ({"loader": {}}, "systemd-modules-load.service"),
            ({"loader": None}, "is unknown"),
        )
        texts = []
        for change, words in cases:
            with self.subTest(change=change):
                args = {"modules_load": "ena\n", "dropin": True, "after": self.AFTER, "loader": self.LOADER}
                args.update(change)
                problems = check("ena", args["modules_load"], args["dropin"], args["after"], args["loader"], "")
                self.assertTrue(problems, change)
                self.assertTrue(any(words in p for p in problems), problems)
                texts += problems
        # a driver built into the kernel binds during the kernel's own start
        self.assertEqual(check("ena", None, False, None, None, self.BUILTIN), [])
        # without a NIC driver to look for, nothing passes
        texts += check("", "ena\n", True, self.AFTER, self.LOADER, "")
        self.assertTrue(texts[-1])
        # every sentence reaches the validation record as itself, not as the fixed stand-in
        for text in texts:
            with self.subTest(text=text):
                self.assertTrue(guest.RENDERS_TEXT.fullmatch(text) and "//" not in text, text)

    def test_the_nic_driver_is_the_default_route_interfaces_or_none(self):
        route = ("Iface\tDestination\tGateway\tFlags\n"
                 "examplenic0\t00000000\t0102A8C0\t0003\n"
                 "examplenic1\t0000A8C0\t00000000\t0001\n")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "class/net/examplenic0").mkdir(parents=True)
            # an interface without a device/driver link has no driver
            self.assertEqual(self.check.nic_driver(route, root), "")
            (root / "bus/pci/drivers/examplenet").mkdir(parents=True)
            (root / "devices/example0").mkdir(parents=True)
            (root / "devices/example0/driver").symlink_to(root / "bus/pci/drivers/examplenet")
            (root / "class/net/examplenic0/device").symlink_to(root / "devices/example0")
            self.assertEqual(self.check.nic_driver(route, root), "examplenet")
            self.assertEqual(self.check.nic_driver(route.splitlines()[0] + "\n", root), "")
        problems = self.check.nic_load_problems("", "ena\n", True, self.AFTER, self.LOADER, "")
        self.assertTrue(problems and "no default route" in problems[0] and "no driver" in problems[0], problems)

    def test_a_systemctl_read_that_fails_is_none_never_text(self):
        calls = []
        def runner(code, out):
            def go(args):
                calls.append(args)
                return SimpleNamespace(returncode=code, stdout=out, stderr="")
            return go
        text = "LoadState=loaded\nActiveState=active\nResult=success\n"
        self.assertEqual(self.check.systemctl_show("systemd-modules-load.service", ("LoadState", "ActiveState", "Result"),
                                                   runner(0, text)), self.LOADER)
        self.assertEqual(calls[-1], ["systemctl", "show", "systemd-modules-load.service",
                                     "-p", "LoadState", "-p", "ActiveState", "-p", "Result"])
        for code in (1, 4):
            with self.subTest(code=code):
                self.assertIsNone(self.check.systemctl_show("systemd-modules-load.service", ("LoadState",),
                                                            runner(code, "LoadState=loaded\n")))

    def test_the_boot_check_holds_the_nic_order_and_not_grub(self):
        source = (RENDERS / "host-check.py").read_text()
        body = source.split("def check_boot(conf):", 1)[1].split("\ndef ", 1)[0]
        self.assertIn("nic_load_problems(", body)
        self.assertIn('systemctl_show("cloud-init-local.service", ("After",))', body)
        self.assertIn('systemctl_show("systemd-modules-load.service", ("LoadState", "ActiveState", "Result"))', body)
        self.assertNotIn('"systemctl"', body, "both reads go through systemctl_show")
        # each read reaches the check as read, None included: the check decides what a failed read means
        self.assertIn("NIC_DROPIN.is_file(), after, loader,", body)
        self.assertNotIn("grub", source.lower())
        self.assertNotIn("lsinitramfs", source)

    def test_a_kernel_that_is_not_the_built_one_fails(self):
        for release, expected in (("7.0.0-1009-aws", "7.0.0-1009-aws"), (self.RELEASE, "7.3.3-fcvm-ba9876543210"),
                                  (self.RELEASE, "")):
            with self.subTest(release=release, expected=expected):
                self.assertTrue(self.check.boot_problems(release, expected, self.LINE, self.PARAMS, self.BASE))

    def test_the_pool_is_exactly_the_reservation(self):
        self.assertEqual(self.check.pool_problems("34000\n", 34000), [])
        for text in ("33999\n", "68000\n", "", "lots"):
            with self.subTest(text=text):
                self.assertTrue(self.check.pool_problems(text, 34000))

    def test_kitesurfs_commit_is_renders_confs_and_a_full_commit(self):
        conf = self.conf()
        self.assertEqual(self.check.kitesurf_rev(conf), conf["RENDERS_KITESURF_REV"])
        for bad in ("", "main", "f964846e", "F" * 40):
            with self.subTest(rev=bad), self.assertRaises(ValueError):
                self.check.kitesurf_rev({**conf, "RENDERS_KITESURF_REV": bad})
        # the check reads the flavor's pin, never the other benchmark arm's pins file
        self.assertNotIn("kitesurf_pins.sh", (RENDERS / "host-check.py").read_text())

    def test_the_check_refuses_to_run_without_the_images_conf(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(self.check, "CONF", Path(tmp) / "renders.conf"):
            with self.assertRaises(SystemExit) as raised:
                self.check.main(["host-check.py", "boot"])
            self.assertIn("renders.conf", str(raised.exception))

    def test_the_conf_parser_takes_only_its_own_format(self):
        conf = self.check.read_conf('# a comment\n\nA=1\nB="two words"\n')
        self.assertEqual(conf, {"A": "1", "B": "two words"})
        for text in ("A = 1\n", "export A=1\n", "A=$(id)\n", 'A="unterminated\n', "A=1\nA=2\n", "a=1\n"):
            with self.subTest(text=text), self.assertRaises(ValueError):
                self.check.read_conf(text)

    def conf(self):
        return self.check.read_conf((RENDERS / "renders.conf").read_text())

    def test_the_agent_arguments_are_the_modules_options_from_the_conf(self):
        conf = self.conf()
        urls = "https://example.com/,https://example.org/"
        words = self.check.agent_args(conf, RENDERS_RECORD, urls)
        self.assertEqual(words[:5], ["--renders", "--image", "unused", "--base-port", "1"])
        self.assertIn("--host-from-imds", words)
        module = [w.split("=", 1)[1] for w in words if w.startswith("--renders-arg=")]
        expected = {
            "--cpus-fcvm": conf["RENDERS_CPUS_FCVM"], "--cpus-engines": conf["RENDERS_CPUS_ENGINES"],
            "--cpus-harness": conf["RENDERS_CPUS_HARNESS"], "--max-fcvm": conf["RENDERS_MAX_FCVM"],
            "--max-engines": conf["RENDERS_MAX_ENGINES"], "--snapshot-tag": conf["RENDERS_SNAPSHOT_TAG"],
            "--kitesurf": conf["RENDERS_KITESURF"], "--kitesurf-dist": conf["RENDERS_DIST"],
            "--bench": conf["RENDERS_SRC"] + "/bench/chromium", "--corpus": conf["RENDERS_SRC"] + "/bench/chromium/corpus-live",
            "--urls": urls, "--out": conf["RENDERS_OUT"], "--run-dir": conf["RENDERS_RUN_DIR"],
            "--status-file": conf["RENDERS_OUT"] + ".status.json", "--image": conf["RENDERS_IMAGE"]}
        given = dict(option.split("=", 1) for option in module if not option.startswith("--setup="))
        self.assertEqual(given, expected)
        self.assertEqual(sorted(option for option in module if option.startswith("--setup=")),
                         ["--setup=fcvm.commit=" + SOURCE, "--setup=kitesurf.commit=" + "9" * 40])
        self.assertEqual(expected["--cpus-fcvm"], "0-39")
        self.assertEqual(expected["--cpus-engines"], "40-79")
        self.assertEqual(expected["--cpus-harness"], "80-95")
        self.assertEqual((expected["--max-fcvm"], expected["--max-engines"]), ("40", "48"))
        # systemd splits $RENDERS_AGENT_ARGS at whitespace; the benchmark's own options are refused
        # by the agent, so none is given
        self.assertTrue(all(not re.search(r"\s", w) for w in words))
        for refused in ("--levels", "--seconds", "--overlay-text", "--overlay-transform"):
            self.assertFalse(any(w.startswith("--renders-arg=" + refused) for w in words))

    def test_the_agent_environment_holds_the_frame_sockets_fixed_options(self):
        text = self.check.agent_env(self.conf(), RENDERS_RECORD, "https://example.com/")
        lines = [line for line in text.splitlines() if line and not line.startswith("#")]
        self.assertEqual([line.split("=", 1)[0] for line in lines], ["RENDERS_AGENT_ARGS", "RENDERS_FRAME_ARGS"])
        self.assertEqual(lines[1], 'RENDERS_FRAME_ARGS="--tls-dir /run/fcvm-fleet-tls --tls-publish-base 20200"')
        self.assertTrue(lines[0].startswith('RENDERS_AGENT_ARGS="--renders ') and lines[0].endswith('"'))

    def test_no_frame_option_is_given_twice_across_the_units_environment(self):
        """The image owns RENDERS_AGENT_ARGS and RENDERS_FRAME_ARGS (renders.env) and
        RENDERS_ADDRESS_ARGS (the address unit's file); the user data owns what names the stack.
        The agent refuses an option given twice, so no option is in two of them."""
        conf = self.conf()
        agent = self.check.agent_args(conf, RENDERS_RECORD, "https://example.com/")
        frame = self.check.frame_args(conf).split()
        script = (RENDERS / "renders-address.sh").read_text()
        address = re.search(r'RENDERS_ADDRESS_ARGS="([^"]+)"', script).group(1).split()
        user_data = ["--dial", "--access-secret", "--tls-secret", "--secret-region", "--spot-notice-url",
                     "--store-ready-file"]
        def options(words):
            return {w.split("=", 1)[0] for w in words if w.startswith("--") and not w.startswith("--renders-arg=")}
        sets = {"agent": options(agent), "frame": options(frame), "address": options(address),
                "user data": set(user_data)}
        for a in sets:
            for b in sets:
                if a < b:
                    self.assertEqual(sets[a] & sets[b], set(), (a, b))
        self.assertEqual(options(frame), {"--tls-dir", "--tls-publish-base"})
        self.assertEqual(options(address), {"--publish-ip", "--public-ipv4-from-imds", "--frames-ipv6"})

    def test_the_user_data_gives_only_what_names_the_stack(self):
        shape = ["--dial", "wss://coord.example.test/agent", "--access-secret", "example/agent-token",
                 "--tls-secret", "example/tls", "--secret-region", "example-region",
                 "--spot-notice-url", "http://169.254.169.254", "--store-ready-file", "/var/lib/fcvm-fleet/store-ready"]
        self.assertEqual(self.check.user_data_problems(shape), [])
        self.assertEqual(self.check.user_data_problems(["--stdio"]), [], "a validation boot's connection")
        for gpu_host in (["--publish-ip", "0.0.0.0"], ["--ipv6-prefix-from-imds"], ["--tls-publish-base", "20200"],
                         ["--public-ipv4-from-imds"], ["--tls-dir=/x"]):
            with self.subTest(gpu_host=gpu_host):
                problems = self.check.user_data_problems(shape + gpu_host)
                self.assertEqual(len(problems), 1)
                self.assertIn(gpu_host[0].split("=")[0] + " in the user data's agent.env is the image's to give",
                              problems[0])

    def nic_tree(self, root, affinity="80-95", rps=None):
        proc, sys_ = Path(root, "proc"), Path(root, "sys")
        (proc / "net").mkdir(parents=True)
        (proc / "net/route").write_text("Iface\tDestination\tGateway\nens5\t00000000\t0102A8C0\n")
        dev = sys_ / "class/net/ens5"
        (dev / "device/msi_irqs").mkdir(parents=True)
        for n in (24, 25):
            (dev / "device/msi_irqs" / str(n)).write_text("msix\n")
            (proc / "irq" / str(n)).mkdir(parents=True)
            (proc / "irq" / str(n) / "smp_affinity_list").write_text(affinity + "\n")
        for q in ("rx-0/rps_cpus", "rx-1/rps_cpus", "tx-0/xps_cpus"):
            (dev / "queues" / q).parent.mkdir(parents=True, exist_ok=True)
            (dev / "queues" / q).write_text((rps or "00000000,00000000,00000000") + "\n")
        return proc, sys_

    def test_the_nic_is_pinned_to_the_harness_and_checked_by_queue(self):
        conf = self.conf()
        self.assertEqual(conf["RENDERS_CPUS_HARNESS"], "80-95")
        self.assertEqual(self.check.cpu_mask(set(range(80, 96))), "ffff0000,00000000,00000000")
        self.assertEqual(self.check.mask_cpus("ffff0000,00000000,00000000"), set(range(80, 96)))
        with tempfile.TemporaryDirectory() as root:
            proc, sys_ = self.nic_tree(root, affinity="0-95")
            before = self.check.nic_problems(conf, proc, sys_)
            self.assertIn("ens5 interrupt 24 is not on the harness's CPUs", before)
            self.assertIn("ens5 rx-0 rps_cpus is not the harness's CPUs", before)
            self.assertEqual(self.check.pin_nic(conf, proc, sys_), [])
            self.assertEqual(self.check.nic_problems(conf, proc, sys_), [])
            self.assertEqual((proc / "irq/25/smp_affinity_list").read_text(), "80-95\n")
            # one queue moved off the harness is named
            (sys_ / "class/net/ens5/queues/tx-0/xps_cpus").write_text("00000000,00000000,00000001\n")
            self.assertEqual(self.check.nic_problems(conf, proc, sys_), ["ens5 tx-0 xps_cpus is not the harness's CPUs"])

    def test_a_nic_moved_off_the_harness_after_boot_is_named_and_pinned_back(self):
        conf = self.conf()
        with tempfile.TemporaryDirectory() as root:
            proc, sys_ = self.nic_tree(root)
            self.assertEqual(self.check.pin_nic(conf, proc, sys_), [])
            self.assertEqual(self.check.recheck_nic(conf, proc, sys_), ([], []))
            # a device reset puts the driver's affinity back on every CPU
            (proc / "irq/24/smp_affinity_list").write_text("0-95\n")
            (sys_ / "class/net/ens5/queues/rx-1/rps_cpus").write_text("00000000,00000000,00000000\n")
            moved, failed = self.check.recheck_nic(conf, proc, sys_)
            self.assertEqual(moved, ["ens5 interrupt 24 is not on the harness's CPUs",
                                     "ens5 rx-1 rps_cpus is not the harness's CPUs"])
            self.assertEqual(failed, [])
            self.assertEqual(self.check.nic_problems(conf, proc, sys_), [])
            self.assertEqual((proc / "irq/24/smp_affinity_list").read_text(), "80-95\n")

    def test_the_page_list_is_the_campaigns(self):
        urls = self.check.campaign_urls(HERE.parents[1] / "bench/chromium/corpus_campaign.sh")
        bench = (HERE.parents[1] / "bench/chromium/renders_bench.sh").read_text()
        self.assertIn("corpus_campaign.sh", bench)
        self.assertTrue(urls.startswith("https://") and "," in urls and " " not in urls)

    def test_the_build_record_names_what_the_build_made(self):
        record = self.check.build_record(fcvm_commit=SOURCE, kitesurf_commit="9" * 40, index_js=b"bundle",
            release=self.RELEASE, conf=self.conf())
        self.assertEqual(record, {"fcvm_commit": SOURCE, "kitesurf_commit": "9" * 40,
            "bundle_sha256": hashlib.sha256(b"bundle").hexdigest(), "kernel_release": self.RELEASE,
            "boot_params": self.PARAMS, "hugepages": 34000})
        with self.assertRaises(ValueError):
            self.check.build_record(fcvm_commit="main", kitesurf_commit="9" * 40, index_js=b"x",
                                    release=self.RELEASE, conf=self.conf())


class RendersVerdictTests(unittest.TestCase):
    """A verdict comes from the raw result (exit status, raw problems or failed cases), never
    from the text the record keeps; the record holds one entry for each raw one."""

    PARAMS = "kvm-arm.mode=nested arm64.nv2"
    BASE = "BOOT_IMAGE root ro console nvme_core.io_timeout panic"
    RELEASE = "7.3.3-fcvm-0123456789ab"
    LINE = "BOOT_IMAGE=/vmlinuz root=LABEL=x ro console=ttyS0 kvm-arm.mode=nested arm64.nv2"

    def host_check_output(self, line):
        problems = host_check().boot_problems(self.RELEASE, self.RELEASE, line, self.PARAMS, self.BASE)
        self.assertTrue(problems)
        out = json.dumps({"ok": False, "problems": problems}) + "\n"
        return problems, SimpleNamespace(returncode=1, stdout=out, stderr="")

    def verify(self, **patches):
        base = dict(sanitized=lambda: True, guard=lambda: True, ordering=lambda kind: None,
                    launch_path_proof=lambda: True)
        with patch.multiple(guest, **{**base, **patches}):
            return guest.verify_renders()

    def test_a_wrong_boot_line_fails_the_boot_and_the_record_counts_its_problems(self):
        for line in (self.LINE + " numa=off", self.LINE + " mitigations=off"):
            with self.subTest(line=line[-30:]):
                problems, done = self.host_check_output(line)
                with patch.object(guest.subprocess, "run", return_value=done):
                    result = self.verify()
                self.assertIs(result["renders_host"], False)
                self.assertEqual(result["renders_host_problem_count"], len(problems))
                self.assertEqual(len(result["renders_host_problems"]), len(problems))
                self.assertTrue(any("numa" in p or "mitigations" in p for p in result["renders_host_problems"]))

    def test_a_check_that_says_ok_with_a_failing_status_or_problems_fails(self):
        for code, body in ((1, {"ok": True, "problems": []}), (0, {"ok": True, "problems": ["x=y"]}),
                           (0, {"ok": False, "problems": []}), (0, None)):
            with self.subTest(code=code, body=body):
                done = SimpleNamespace(returncode=code, stdout=json.dumps(body) + "\n" if body else "", stderr="")
                with patch.object(guest.subprocess, "run", return_value=done):
                    self.assertIs(self.verify()["renders_host"], False)

    def test_a_record_entry_the_sanitiser_drops_is_stood_for_not_lost(self):
        kept = guest.plain(["the boot line lacks numa=off", "https://example.invalid/x", "a" * 500])
        self.assertEqual(len(kept), 3)
        self.assertEqual(kept[0], "the boot line lacks numa=off")
        self.assertEqual(kept[1], guest.RENDERS_UNREADABLE)
        self.assertEqual(kept[2], guest.RENDERS_UNREADABLE)

    def agent_proof(self, code, record):
        """renders_agent_proof against a make that exits `code` and writes `record` (None: none)."""
        real = tempfile.TemporaryDirectory
        names = self.all_cases()
        with real() as directory:
            def run(argv, **kwargs):
                out = next(a.split("=", 1)[1] for a in argv if a.startswith("OUT="))
                if record is not None:
                    Path(out + ".agent-check.json").write_text(json.dumps(record))
                return SimpleNamespace(returncode=code)
            with patch.object(guest, "RENDERS_CONF", RENDERS / "renders.conf"), \
                 patch.object(guest, "agent_check_cases", lambda path: names), \
                 patch.object(guest.tempfile, "TemporaryDirectory", lambda dir=None: real(dir=directory)), \
                 patch.object(guest.os, "chown", lambda *args: None), \
                 patch.object(guest.subprocess, "run", side_effect=run):
                return guest.renders_agent_proof()

    def all_cases(self):
        return guest.agent_check_cases(HERE.parents[1] / "bench/chromium/renders_agent_check.py")

    def test_the_agent_check_passes_only_with_every_case_a_clean_exit_and_nothing_failed(self):
        names = self.all_cases()
        rows = [{"case": n, "ok": True} for n in names]
        self.assertEqual(self.agent_proof(0, {"rows": rows, "cases": len(rows), "failed": []}), (True, []))
        for code, record in ((1, {"rows": rows, "cases": len(rows), "failed": []}),
                             (0, {"rows": rows[:-1], "cases": len(rows) - 1, "failed": []}),
                             (0, None),
                             (0, {"rows": rows, "cases": len(rows), "failed": ["stop:serve#tail"]})):
            with self.subTest(code=code, record=None if record is None else record["failed"]):
                ok, failures = self.agent_proof(code, record)
                self.assertIs(ok, False)
                self.assertTrue(failures)
        # a failing case whose name the record cannot keep: still a failure, still one entry
        with patch.multiple(guest, sanitized=lambda: True, guard=lambda: True, ordering=lambda kind: None,
                            launch_path_proof=lambda: True, renders_host_proof=lambda: (True, []),
                            renders_agent_proof=lambda: (False, ["stop:serve#tail"]),
                            renders_unit_proof=lambda: (True, [])):
            result = guest.verify_renders("renders-agent", "renders-unit")
        self.assertIs(result["renders_agent"], False)
        self.assertEqual(result["renders_agent_failure_count"], 1)
        self.assertEqual(result["renders_agent_failures"], [guest.RENDERS_UNREADABLE])

    def ran_running_cases(self, frames):
        """The names of the cases the check's running case runs, read by running it with every
        case's body skipped: the frame socket's cases with --frames, as renders_bench.sh gives it."""
        spec = importlib.util.spec_from_file_location("rac_running", HERE.parents[1] / "bench/chromium/renders_agent_check.py")
        rac = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(rac)
        argv = ["--unit", "u", "--status", "s", "--teardown", "t", "--run-dir", "r", "--pages", "1", "--cases", "running"]
        argv += ["--frames", guest.AGENT_CHECK_FRAMES] if frames else []
        check = rac.Check(rac.parse([*argv, "--", "x"]))
        names = []
        with patch.object(rac.census_of, "census", return_value={}), \
                patch.object(check, "start", return_value=(SimpleNamespace(), {})), \
                patch.object(check, "stop_agent", lambda agent: None), \
                patch.object(check, "run_case", lambda name, body: names.append(name) or {"case": name, "ok": True}):
            check.running_cases()
        return names

    def test_every_case_is_the_checks_own_list(self):
        # read by running the check, not by a pattern over its source: `[a-z]+` missed
        # frames-serving, and the image expected one case fewer than the check ran (#2760)
        running = self.ran_running_cases(frames=True)
        names = self.all_cases()
        self.assertEqual(names[:len(running)], running)
        self.assertEqual(tuple(running), guest.AGENT_CHECK_RUNNING_CASES)
        self.assertEqual(tuple(self.ran_running_cases(frames=False)), guest.AGENT_RUNNING_CASES)
        # the frame socket's cases run because renders_bench.sh serves the frame socket by default
        self.assertIn("frames", running)
        self.assertIn('${FRAMES-' + guest.AGENT_CHECK_FRAMES + '}', (HERE.parents[1] / "bench/chromium/renders_bench.sh").read_text())
        self.assertIn("kill:running:TERM", names)
        self.assertIn("stop:engines-starting", names)
        # the defaults renders_bench.sh hands the check are the check's own
        bench = (HERE.parents[1] / "bench/chromium/renders_bench.sh").read_text()
        check = importlib.util.spec_from_file_location("rac", HERE.parents[1] / "bench/chromium/renders_agent_check.py")
        stages = re.search(r'agent-check\)\n\s+stages="\$\{1:-([^}]+)\}"', bench).group(1)
        hold = re.search(r'--hold-stages "\$\{HOLD_STAGES:-([^}]+)\}"', bench).group(1)
        self.assertEqual([n for n in names if n.startswith("kill:")],
                         [f"kill:{e.split(':')[0]}:{e.split(':')[1] if ':' in e else 'KILL'}" for e in stages.split(",")])
        self.assertEqual([n for n in names if n.startswith("stop:")], ["stop:" + h for h in hold.split(",")])


class RendersUnitProofTests(unittest.TestCase):
    """The cold boot starts the image's own unit words: the installed unit's [Service] settings
    and its ExecStart, with the image's renders.env and a validation agent.env that gives
    --stdio, under renders_agent_check.py's running case."""

    def test_the_command_is_the_units_own_words(self):
        unit = (RENDERS / "fcvm-fleet-renders-agent.service").read_text()
        argv = guest.unit_command(unit, "/tmp/validation-agent.env", "fcvm-fleet-renders-unit-check")
        self.assertEqual(argv[:6], ["systemd-run", "--unit", "fcvm-fleet-renders-unit-check", "--collect", "--quiet", "--pipe"])
        settings = unit_settings(RENDERS / "fcvm-fleet-renders-agent.service")
        props = [argv[i + 1] for i, a in enumerate(argv) if a == "-p"]
        for key, values in settings.items():
            if key in ("ExecStart", "Description", "Requires", "After", "Wants", "ConditionPathExists", "AssertPathExists", "WantedBy"):
                continue
            for value in values:
                if value == "/etc/fcvm-fleet/agent.env":
                    value = "/tmp/validation-agent.env"
                self.assertIn(key + "=" + value, props)
        self.assertNotIn("EnvironmentFile=/etc/fcvm-fleet/agent.env", props)
        # the transient unit never restarts the agent, whatever the installed unit says
        self.assertIn("Restart=on-failure", props)
        self.assertEqual(props[-1], "Restart=no")
        words = settings["ExecStart"][0].split()
        self.assertEqual(argv[-len(words):], words)

    def test_the_census_is_renders_bench_shs(self):
        # Both take the state and data directories from fcvm's own answer. The state directory
        # here is not under the data directory, so neither side can have joined one to the other.
        conf = host_check().read_conf((RENDERS / "renders.conf").read_text())
        paths = {"state_dir": "/run/example-runtime/state", "data_dir": "/mnt/example-data"}
        ours = guest.unit_census(conf, "fcvm-fleet-renders-unit-check", paths)
        self.assertEqual(ours[ours.index("--state-dir") + 1], "/run/example-runtime/state")
        self.assertEqual(ours[ours.index("--vm-dir") + 1], "/mnt/example-data/vm-disks")
        bench = (HERE.parents[1] / "bench/chromium/renders_bench.sh").read_text()
        fn = re.search(r"\ncensus_args\(\) \{.*?\n\}\n", bench, re.S).group(0)
        env = {"PATH": "/usr/bin:/bin", "UNIT": "fcvm-fleet-renders-unit-check",
               "STATUS": conf["RENDERS_OUT"] + ".status.json", "OUT": conf["RENDERS_OUT"],
               "RUN_DIR": conf["RENDERS_RUN_DIR"], "TAG": conf["RENDERS_SNAPSHOT_TAG"],
               "MAX_ENGINES": conf["RENDERS_MAX_ENGINES"],
               "FCVM_STATE_DIR": paths["state_dir"], "FCVM_DATA_ROOT": paths["data_dir"]}
        done = subprocess.run(["bash", "-c", fn + "census_args"], capture_output=True, env=env, timeout=10)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(ours, done.stdout.decode().split("\0")[:-1])

    def test_a_census_without_fcvms_directories_prints_nothing(self):
        # Without fcvm's answer (unset, empty or not absolute) the census is refused whole: a
        # census of an empty state directory would count no state and pass.
        bench = (HERE.parents[1] / "bench/chromium/renders_bench.sh").read_text()
        fn = re.search(r"\ncensus_args\(\) \{.*?\n\}\n", bench, re.S).group(0)
        base = {"PATH": "/usr/bin:/bin", "UNIT": "u", "STATUS": "/s", "OUT": "/o", "RUN_DIR": "/r", "TAG": "t",
                "MAX_ENGINES": "2", "FCVM_DATA_DIR": "/mnt/fcvm-btrfs"}
        good = {"FCVM_STATE_DIR": "/state", "FCVM_DATA_ROOT": "/data"}
        for missing in ({}, {"FCVM_STATE_DIR": "/state"}, {"FCVM_DATA_ROOT": "/data"},
                        {**good, "FCVM_STATE_DIR": ""}, {**good, "FCVM_DATA_ROOT": "data"}):
            with self.subTest(missing=missing):
                done = subprocess.run(["bash", "-c", fn + "census_args"], capture_output=True,
                                      env={**base, **missing}, timeout=10)
                self.assertEqual(done.returncode, 2, done.stderr)
                self.assertEqual(done.stdout, b"")
                self.assertIn(b"BLOCKED: census_args", done.stderr)
        # and each mode loads fcvm's answer before it takes the census, and refuses an empty one
        for mode in ("teardown-check", "agent-check"):
            body = bench.split(f"    {mode})\n", 1)[1].split(";;", 1)[0]
            self.assertLess(body.index("load_fcvm_paths || exit 2"), body.index("< <(census_args)"), mode)
            self.assertIn('[ "${#count[@]}" -gt 0 ] ||', body, mode)

    def unit_with(self, binary):
        return ("[Unit]\nDescription=x\n\n[Service]\nUser=ubuntu\n"
                "Environment=HOME=/home/example XDG_RUNTIME_DIR=/run/user/1000 RUST_LOG=info\n"
                "Environment=PATH=/usr/bin:/bin\n"
                f"ExecStart={binary} fleet agent $FLEET_AGENT_ARGS\n\n[Install]\nWantedBy=multi-user.target\n")

    def test_the_units_fcvm_names_the_directories_or_the_proof_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            fake, seen = Path(directory, "fcvm"), Path(directory, "seen")
            def answer(body):
                fake.write_text("#!/bin/bash\n" + body)
                fake.chmod(0o755)
                return guest.unit_fcvm_paths(self.unit_with(fake))
            # the unit's binary, asked `paths --json`, with the unit's Environment= and nothing else
            paths = answer(f'printf \'%s|%s|%s\\n\' "$*" "$HOME" "${{FCVM_DATA_DIR-unset}}" > {seen}\n'
                           'echo \'{"state_dir":"/run/example/state","data_dir":"/mnt/example","more":1}\'\n')
            self.assertEqual(paths, {"state_dir": "/run/example/state", "data_dir": "/mnt/example"})
            self.assertEqual(seen.read_text(), "paths --json|/home/example|unset\n")
            for body in ("exit 3\n", "echo not json\n", "echo '[1]'\n",
                         'echo \'{"state_dir":"/s"}\'\n', 'echo \'{"state_dir":"","data_dir":"/d"}\'\n',
                         'echo \'{"state_dir":"state","data_dir":"/d"}\'\n',
                         'echo \'{"state_dir":"/s","data_dir":7}\'\n'):
                with self.subTest(body=body):
                    with self.assertRaisesRegex(RuntimeError, "paths --json"):
                        answer(body)
        with self.assertRaisesRegex(RuntimeError, "no ExecStart"):
            guest.unit_fcvm_paths("[Service]\nUser=ubuntu\n")

    def test_the_proof_needs_the_unit_verified_and_every_running_case(self):
        names = ["hello", "renders", "overlay", "stop"]
        census = []
        paths_answer = '{"state_dir": "/run/example/state", "data_dir": "/mnt/example"}'
        def run(verify_code, record):
            real = tempfile.TemporaryDirectory
            with real() as directory:
                def go(argv, **kwargs):
                    if argv[0] == "systemd-analyze":
                        return SimpleNamespace(returncode=verify_code, stdout="", stderr="")
                    if argv[1:] == ["paths", "--json"]:
                        self.assertEqual(argv[0], "/usr/local/bin/fcvm")
                        return SimpleNamespace(returncode=0 if paths_answer else 1, stdout=paths_answer, stderr="")
                    census.append(argv)
                    out = argv[argv.index("--out") + 1]
                    if record is not None:
                        Path(out).write_text(json.dumps(record))
                    return SimpleNamespace(returncode=0 if record and not record["failed"] else 1)
                conf = RENDERS / "renders.conf"
                text = conf.read_text().replace("RENDERS_SRC=/home/ubuntu/fcvm", "RENDERS_SRC=" + str(HERE.parents[1]))
                local = Path(directory) / "renders.conf"
                local.write_text(text)
                with patch.object(guest, "RENDERS_CONF", local), \
                     patch.object(guest, "RENDERS_UNIT", RENDERS / "fcvm-fleet-renders-agent.service"), \
                     patch.object(guest.tempfile, "TemporaryDirectory", lambda dir=None: real(dir=directory)), \
                     patch.object(guest.subprocess, "run", side_effect=go):
                    return guest.renders_unit_proof()
        good = {"rows": [{"case": n, "ok": True} for n in names], "cases": 4, "failed": []}
        self.assertEqual(run(0, good), (True, []))
        # the check counted the directories the unit's fcvm named
        self.assertEqual(census[-1][census[-1].index("--state-dir") + 1], "/run/example/state")
        self.assertEqual(census[-1][census[-1].index("--data-dir") + 1], "/mnt/example")
        # a unit whose fcvm does not name them fails the proof before any check runs
        ran, paths_answer = len(census), ""
        ok, failures = run(0, good)
        self.assertIs(ok, False)
        self.assertEqual(failures, ["the agent unit's fcvm did not name its state and data directories"])
        self.assertEqual(len(census), ran)
        paths_answer = '{"state_dir": "/run/example/state", "data_dir": "/mnt/example"}'
        for verify_code, record in ((1, good), (0, None), (0, {**good, "rows": good["rows"][:2], "cases": 2}),
                                    (0, {**good, "failed": ["renders"]})):
            with self.subTest(verify=verify_code, record=None if record is None else record["cases"]):
                ok, failures = run(verify_code, record)
                self.assertIs(ok, False)
                self.assertTrue(failures)


class StartsUnitProofTests(unittest.TestCase):
    """The cold boot starts the Starts unit's own words with --stdio and reads what they say: a
    hello for a host that runs only the demo, a report that the board is served, and receipts."""

    HELLO = {"type": "hello", "host": "s1", "arch": "aarch64", "gpus": [], "capacity": 0, "starts_only": True,
             "boot": {"agent_started_at": 1}}
    STARTS = {"type": "starts", "stream_url": "ws://0.0.0.0:20310/starts/v1"}

    def test_the_command_is_the_units_own_words(self):
        path = RENDERS / "fcvm-fleet-starts-agent.service"
        argv = guest.unit_command(path.read_text(), "/tmp/validation.env", "fcvm-fleet-starts-unit-check",
                                  guest.STARTS_AGENT_ENV)
        props = [argv[i + 1] for i, a in enumerate(argv) if a == "-p"]
        self.assertEqual([p for p in props if p.startswith("EnvironmentFile=")],
                         ["EnvironmentFile=/tmp/validation.env", "EnvironmentFile=/etc/fcvm-fleet/starts.env"])
        for prop in ("Delegate=yes", "DelegateSubgroup=agent", "LimitNOFILE=1048576", "LimitMEMLOCK=infinity"):
            self.assertIn(prop, props)
        self.assertFalse([p for p in props if p.startswith("User=")])
        self.assertEqual(props[-1], "Restart=no")
        self.assertEqual(argv[-5:], ["/usr/local/bin/fcvm", "fleet", "agent", "$FLEET_AGENT_ARGS", "$STARTS_AGENT_ARGS"])

    def test_the_hello_is_a_starts_only_hosts(self):
        self.assertEqual(guest.starts_hello_problems(self.HELLO), [])
        for change in ({"type": "starts"}, {"starts_only": False}, {"starts_only": None}, {"gpus": [{"sbdf": "x"}]},
                       {"capacity": 1}, {"phones": [{"sbdf": "x"}]}, {"windows": 1}, {"minecraft": 2},
                       {"potato_players": 4}, {"renders": {"pages": []}}):
            with self.subTest(change=change):
                problems = guest.starts_hello_problems({**self.HELLO, **change})
                self.assertTrue(problems)
                self.assertEqual(guest.plain(problems), problems)

    def talk(self, said, receipts=lambda url: []):
        """starts_talk over an agent that says `said`; what the proof sent it."""
        sent, lines = [], iter([*said, None])
        failures = guest.starts_talk(lambda seconds: next(lines), sent.append, receipts)
        self.assertEqual(guest.plain(failures), failures)
        return failures, sent

    def test_the_proof_needs_the_hello_the_report_and_receipts(self):
        asked = []
        failures, sent = self.talk([self.HELLO, self.STARTS], lambda url: asked.append(url) or [])
        self.assertEqual((failures, asked), ([], ["ws://0.0.0.0:20310/starts/v1"]))
        # the board is published once it holds admission keys, which come with the scene
        self.assertEqual([m["type"] for m in sent], ["scene"])
        self.assertTrue(sent[0]["admit_keys"])
        for said, words in (([], "no hello"), ([{**self.HELLO, "starts_only": False}, self.STARTS], "only the Starts demo"),
                            ([self.HELLO], "no report"), ([self.HELLO, {"type": "starts_stopped"}, self.STARTS], "stopped"),
                            ([self.HELLO, {"type": "starts", "stream_url": 7}], "no address")):
            with self.subTest(words=words):
                failures, _ = self.talk(said)
                self.assertEqual(len(failures), 1, failures)
                self.assertIn(words, failures[0])
        failures, _ = self.talk([self.HELLO, self.STARTS], lambda url: ["no receipts"])
        self.assertEqual(failures, ["no receipts"])

    def serve(self, frames):
        """A plain WebSocket server on loopback that sends `frames` once it is asked to sync."""
        import base64
        listener = socket.create_server(("127.0.0.1", 0))
        def run():
            conn, _ = listener.accept()
            with conn, conn.makefile("rb") as head:
                key = ""
                while (line := head.readline().strip()):
                    if line.lower().startswith(b"sec-websocket-key:"):
                        key = line.split(b":", 1)[1].strip().decode()
                accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
                conn.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                              "Sec-WebSocket-Accept: " + accept + "\r\n\r\n").encode())
                for opcode, payload in frames:
                    size = bytes([len(payload)]) if len(payload) < 126 else b"\x7e" + struct.pack(">H", len(payload))
                    conn.sendall(bytes([0x80 | opcode]) + size + payload)
                head.read()
        thread = threading.Thread(target=run, daemon=True)
        thread.start()
        self.addCleanup(listener.close)
        return "ws://0.0.0.0:%d/starts/v1" % listener.getsockname()[1]

    def frames(self, flags, count):
        keyframe = b"FSTR" + bytes([1, 1, 0, 0]) + struct.pack("<QQHHHH", 1, 1000, 4, 3, 0, 0) + bytes(4 * 3 * 4)
        record = struct.pack("<HBBBBBBIIiIIIIII", 0, 10, 20, 30, 48, 0, flags, 1, 1, 0, 100, 50, 20, 10, 1, 1)
        tick = b"FSTR" + bytes([1, 0, 0, 0]) + struct.pack("<QQH", 2, 2000, count) + record * count
        sync = json.dumps({"type": "sync_reply", "id": 1}).encode()
        return [(2, keyframe), (1, sync), (2, tick)]

    def test_receipts_are_read_from_the_board_the_report_names(self):
        enough = guest.STARTS_RECEIPTS
        with patch.object(guest, "STARTS_BOARD_SECONDS", 2):
            self.assertEqual(guest.starts_receipts(self.serve(self.frames(1, enough))), [])
            for name, frames in (("failed starts", self.frames(1 | 16, enough)), ("unverified", self.frames(0, enough)),
                                 ("too few", self.frames(1, enough - 1)), ("not the stream", [(2, b"nothing of the kind")])):
                with self.subTest(name=name):
                    failures = guest.starts_receipts(self.serve(frames))
                    self.assertEqual(len(failures), 1)
                    self.assertEqual(guest.plain(failures), failures)
            self.assertTrue(guest.starts_receipts("ws://127.0.0.1:1/starts/v1"))

    def proof(self, *, verify=0, talk=(), code=0, left=0, script="cat >/dev/null"):
        """starts_unit_proof with `script` for the transient unit."""
        ran = []
        def run(argv, **kwargs):
            ran.append(argv)
            if argv[0] == "systemd-analyze":
                return SimpleNamespace(returncode=verify, stdout="", stderr="")
            return SimpleNamespace(returncode=0, stdout="", stderr="")
        real = tempfile.TemporaryDirectory
        with real() as directory, patch.object(guest, "STARTS_UNIT", RENDERS / "fcvm-fleet-starts-agent.service"), \
                patch.object(guest.tempfile, "TemporaryDirectory", lambda dir=None: real(dir=directory)), \
                patch.object(guest, "unit_command", lambda *a: ["bash", "-c", script + f"; exit {code}"]), \
                patch.object(guest, "starts_talk", lambda *a: list(talk)), patch.object(guest, "STARTS_STOP_SECONDS", 2), \
                patch.object(guest, "vms_running", lambda: left), \
                patch.object(guest.subprocess, "run", side_effect=run):
            return guest.starts_unit_proof(), ran

    def test_the_proof_ends_the_unit_and_counts_what_it_left(self):
        self.assertEqual(self.proof()[0], (True, []))
        for case in ({"verify": 1}, {"talk": ["no hello"]}, {"code": 3}, {"left": 2}, {"script": "exec sleep 60"}):
            with self.subTest(case=case):
                (ok, failures), ran = self.proof(**case)
                self.assertIs(ok, False)
                self.assertEqual(len(failures), 1, failures)
                self.assertEqual(guest.plain(failures), failures)
        self.assertIn(["systemctl", "stop", guest.STARTS_UNIT_CHECK], ran)

    def test_a_running_vm_is_counted_by_the_name_the_kernel_keeps(self):
        # A clone's Firecracker is the store's firecracker-<profile>-<sha>.bin, whose name the
        # kernel cuts to 15 characters: `pgrep -x firecracker` found none of 46 on a host.
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory, "firecracker-default-0123456789ab.bin")
            shutil.copy(shutil.which("sleep"), binary)
            before = guest.vms_running()
            vm = subprocess.Popen([str(binary), "600"])
            try:
                self.assertEqual(guest.vms_running(), before + 1)
                vm.kill()
                # dead and not yet waited for: no VM
                os.waitid(os.P_PID, vm.pid, os.WEXITED | os.WNOWAIT)
                self.assertEqual(guest.vms_running(), before)
            finally:
                vm.kill()
                vm.wait()


class RendersGuestTests(unittest.TestCase):
    def test_renders_verification_runs_the_agent_check_only_when_asked(self):
        asked = []
        with patch.multiple(guest, sanitized=lambda: True, guard=lambda: True, ordering=lambda kind: asked.append(kind),
                            launch_path_proof=lambda: True, renders_host_proof=lambda: (True, []),
                            renders_agent_proof=lambda: asked.append("agent") or (True, []),
                            renders_unit_proof=lambda: asked.append("unit") or (True, []),
                            starts_unit_proof=lambda: asked.append("starts") or (True, [])):
            cold = guest.verify_renders("renders-agent", "renders-unit", "starts-unit")
            warm = guest.verify_renders()
        self.assertEqual(asked, ["renders", "agent", "unit", "starts", "renders"])
        self.assertEqual(tuple(pipeline.RENDERS_COLD_PROOFS), guest.RENDERS_PROOFS)
        self.assertEqual((cold["starts_unit"], cold["starts_unit_failure_count"], warm["starts_unit"]), (True, 0, False))
        for result in (cold, warm):
            self.assertTrue(result["guard"] and result["sanitized"] and result["launch_path"] and result["renders_host"])
            self.assertEqual(result["kernel_release"], os.uname().release)
        self.assertTrue(cold["renders_agent"] and cold["renders_unit"])
        self.assertEqual((cold["renders_agent_failure_count"], cold["renders_unit_failure_count"]), (0, 0))
        self.assertFalse(warm["renders_agent"] or warm["renders_unit"])
        with self.assertRaisesRegex(RuntimeError, "unknown validator proof"):
            guest.verify_renders("viewer-path")

    def test_renders_failures_reach_the_record_as_short_plain_strings(self):
        with patch.multiple(guest, sanitized=lambda: True, guard=lambda: True, ordering=lambda kind: None,
                            launch_path_proof=lambda: True,
                            renders_host_proof=lambda: (False, ["the pool holds 0 of 34000 2 MiB pages", "x" * 500]),
                            renders_agent_proof=lambda: (False, ["kill:running", "https://example.invalid/?token=secret"]),
                            renders_unit_proof=lambda: (True, [])):
            result = guest.verify_renders("renders-agent", "renders-unit")
        self.assertFalse(result["renders_host"])
        self.assertEqual(result["renders_host_problems"], ["the pool holds 0 of 34000 2 MiB pages", guest.RENDERS_UNREADABLE])
        self.assertFalse(result["renders_agent"])
        self.assertEqual(result["renders_agent_failures"], ["kill:running", guest.RENDERS_UNREADABLE])

    def test_the_agent_check_runs_as_the_build_user_through_make(self):
        source = (HERE / "pipeline_guest.py").read_text()
        body = source.split("def renders_agent_proof():", 1)[1].split("\ndef ", 1)[0]
        self.assertIn('"runuser", "-u", conf["RENDERS_USER"]', body)
        self.assertIn('"make", "-C", conf["RENDERS_SRC"], "test-fleet-renders-agent"', body)
        self.assertIn('"FCVM=/usr/local/bin/fcvm"', body)
        self.assertNotIn("CASES=", body, "the validation runs every case")

    def test_renders_ordering_waits_for_the_pool_and_the_store(self):
        reads = []
        def command(args, timeout=120):
            if "--property=ActiveState" in args:
                reads.append(args)
                return "\n".join("active" for _ in args[2:-2])
            if "--property=ActiveEnterTimestampMonotonic" in args:
                return "10"
            if args[:2] == ["systemctl", "is-active"]:
                return "active"
            return "20"
        with patch.object(guest, "command", side_effect=command):
            guest.ordering("renders")
        self.assertIn("fcvm-fleet-hugepages.service", reads[0])
        self.assertIn("fcvm-fleet-store.service", reads[0])
        self.assertNotIn("fcvm-fleet-renders-agent.service", reads[0], "a validator runs no agent")

    def test_renders_diagnostics_and_seal(self):
        prefix = "builders/arn:aws:ec2:us-west-2:111111111111:instance/i-" + "a" * 17 + "/"
        for phase in ("prep", "build", "bake"):
            with self.subTest(phase=phase), patch.object(guest, "bucket_client") as client, \
                    patch.object(guest.os, "open", side_effect=OSError("no log in this test")):
                with self.assertRaises(OSError):
                    guest.export_diagnostics("example-images", prefix, "us-west-2", "renders", phase)
                client.assert_called_once()
        with patch.object(guest, "bucket_client") as client, self.assertRaises(RuntimeError):
            guest.export_diagnostics("example-images", prefix, "us-west-2", "renders", "image")
        client.assert_not_called()
        steps = []
        with patch.multiple(guest, clean_identity=lambda: steps.append("clean"), sanitized=lambda: steps.append("sanitized"),
                            guard=lambda: steps.append("guard"), store_parts=lambda: steps.append("store"),
                            command=lambda args, timeout=120: steps.append(args[0])), \
                patch.object(guest.Path, "write_text", lambda self, text: steps.append("machine-id")):
            guest.seal("renders")
        self.assertEqual(steps[:4], ["clean", "sanitized", "guard", "store"])

    def test_the_build_record_is_read_and_checked_on_the_builder(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "renders-build.json"
            path.write_text(json.dumps(RENDERS_RECORD))
            with patch.object(guest, "RENDERS_RECORD", path), patch.object(guest, "RENDERS_CONF", RENDERS / "renders.conf"):
                self.assertEqual(guest.renders_record(), RENDERS_RECORD)
                path.write_text(json.dumps({**RENDERS_RECORD, "extra": "field"}))
                with self.assertRaises(RuntimeError):
                    guest.renders_record()


class KernelPurgeTests(unittest.TestCase):
    """A build from a released image keeps earlier builds' kernels unless prep removes them:
    they filled /boot and every host build since 2026-12-05 failed in update-initramfs
    (ejc3/aws#1315)."""

    SCRIPT = HERE / "common/purge-old-kernels.sh"
    KEEP = "7.3.6-fcvm-aaaaaaaaaaaa"
    OLD_FCVM = ("7.3.6-fcvm-bbbbbbbbbbbb", "7.3.3-fcvm-cccccccccccc")
    UBUNTU = "7.0.0-1018-aws"

    def test_prep_purges_old_kernels_before_it_regenerates_the_initramfs(self):
        for recipe in ("host/build.sh", "tile/build.sh"):
            with self.subTest(recipe=recipe):
                prep = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", (HERE / recipe).read_text(), re.S))["prep"]
                call = prep.index('bash "$HERE/../common/purge-old-kernels.sh" --packages / "$(uname -r)"')
                self.assertLess(call, prep.index("update-initramfs -u"))

    def tree(self, top):
        root = top / "root"
        for version in (self.KEEP, *self.OLD_FCVM, self.UBUNTU):
            for name in ("vmlinuz", "initrd.img", "System.map", "config"):
                (root / "boot").mkdir(parents=True, exist_ok=True)
                (root / "boot" / f"{name}-{version}").write_text(version)
            (root / "lib/modules" / version / "kernel").mkdir(parents=True)
        (root / "boot" / f"initrd.img-{self.OLD_FCVM[0]}.bak").write_text("old")
        return root

    def stubs(self, top, autoremove, fcvm):
        bin_dir = top / "bin"
        bin_dir.mkdir()
        log = top / "apt.log"
        (bin_dir / "apt-get").write_text(
            "#!/bin/bash\n"
            f"if [[ \" $* \" == *\" -s \"* ]]; then cat {shlex.quote(str(autoremove))}; exit 0; fi\n"
            f"echo \"$*\" >> {shlex.quote(str(log))}\n")
        (bin_dir / "dpkg-query").write_text(f"#!/bin/bash\ncat {shlex.quote(str(fcvm))}\n")
        for stub in ("apt-get", "dpkg-query"):
            (bin_dir / stub).chmod(0o755)
        return bin_dir, log

    def run_purge(self, top, root, bin_dir):
        env = dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}")
        return subprocess.run(["bash", str(self.SCRIPT), "--packages", str(root), self.KEEP],
                              env=env, capture_output=True, text=True, timeout=60)

    def test_the_purge_leaves_only_the_running_kernel(self):
        with tempfile.TemporaryDirectory() as tmp:
            top = Path(tmp)
            root = self.tree(top)
            autoremove = top / "autoremove"
            autoremove.write_text(
                "Reading package lists...\n"
                "Purg linux-image-7.0.0-1014-aws [7.0.0-1014.14~24.04.1]\n"
                "Purg linux-modules-7.0.0-1014-aws [7.0.0-1014.14~24.04.1]\n"
                "Purg libunused1 [1.0]\n"
                "Purg linux-firmware [20240318.git3b128b60-0ubuntu2]\n")
            fcvm = top / "fcvm"
            fcvm.write_text(f"ii |linux-image-{self.KEEP}\nii |linux-image-{self.OLD_FCVM[0]}\n"
                            f"rc |linux-image-{self.OLD_FCVM[1]}\nun |linux-image-7.3.6-fcvm-dddddddddddd\n")
            bin_dir, log = self.stubs(top, autoremove, fcvm)
            result = self.run_purge(top, root, bin_dir)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            purged = log.read_text().split()
            self.assertEqual(purged[:4], ["-o", "DPkg::Lock::Timeout=600", "purge", "-y"], purged)
            self.assertEqual(sorted(purged[4:]), sorted([
                "linux-image-7.0.0-1014-aws", "linux-modules-7.0.0-1014-aws",
                f"linux-image-{self.OLD_FCVM[0]}", f"linux-image-{self.OLD_FCVM[1]}"]))
            boot = sorted(p.name for p in (root / "boot").iterdir())
            self.assertEqual(boot, sorted(f"{name}-{version}" for version in (self.KEEP, self.UBUNTU)
                                          for name in ("vmlinuz", "initrd.img", "System.map", "config")))
            modules = sorted(p.name for p in (root / "lib/modules").iterdir())
            self.assertEqual(modules, sorted([self.KEEP, self.UBUNTU]))
            self.assertTrue((root / "lib/modules" / self.KEEP / "kernel").is_dir())
            self.assertIn("space before", result.stdout)
            self.assertIn("space after", result.stdout)

            # A second run, with nothing left to remove, succeeds and changes nothing.
            autoremove.write_text("Reading package lists...\n")
            fcvm.write_text(f"ii |linux-image-{self.KEEP}\n")
            log.unlink()
            again = self.run_purge(top, root, bin_dir)
            self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
            self.assertIn("no kernel package to purge", again.stdout)
            self.assertFalse(log.exists())
            self.assertEqual(sorted(p.name for p in (root / "boot").iterdir()), boot)

    def test_the_purge_refuses_without_a_kernel_to_keep(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = self.tree(Path(tmp))
            result = subprocess.run(["bash", str(self.SCRIPT), str(root), ""], capture_output=True, text=True, timeout=60)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertEqual(len(list((root / "boot").iterdir())), 17)



class CargoCarryTests(unittest.TestCase):
    """Prep's cargo target crosses the reboot to the build phase (common/cargo-carry.sh). The store,
    and the target on it, is formatted at every boot, so the build phase compiled the commit prep had
    just compiled: 677 to 693 s on the GPU host and 450 to 455 s on the renders host (2026-12-19)."""

    SCRIPT = HERE / "common/cargo-carry.sh"
    KEY = "tree=" + "a" * 40 + " machine=x86_64 toolchain=" + "b" * 64

    def run_carry(self, *args, env=None):
        result = subprocess.run(["bash", str(self.SCRIPT), *map(str, args)], capture_output=True, text=True,
                                timeout=120, env={**os.environ, **(env or {})})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result.stdout

    def target(self, root):
        target = root / "cargo-target" / "fcvm-0123abcd"
        (target / "release" / "deps").mkdir(parents=True)
        (target / "release" / "fcvm").write_bytes(b"\x7fELF" + os.urandom(4096))
        # Incompressible and over zstd's 128 KiB block, so a cut archive still extracts its first files.
        for i in range(4):
            (target / "release" / "deps" / f"libdep{i}.rlib").write_bytes(os.urandom(256 * 1024))
        (target / "release" / "deps" / "fcvm-0123.d").write_text("fcvm: src/main.rs\n")
        (target / "release" / ".fingerprint").mkdir()
        (target / "release" / ".fingerprint" / "lib-fcvm").write_text("0123456789abcdef")
        os.symlink("deps/fcvm-0123.d", target / "release" / "dep-link")
        # Cargo compares mtimes to the nanosecond: a tar that keeps whole seconds can order an
        # output before its input.
        for i, path in enumerate(sorted(target.rglob("*"))):
            os.utime(path, ns=(1_797_000_000_123_456_789 + i, 1_797_000_000_123_456_789 + i), follow_symlinks=False)
        return target

    @staticmethod
    def snapshot(target):
        return {str(path.relative_to(target)): (path.lstat().st_mtime_ns, path.lstat().st_mode,
                os.readlink(path) if path.is_symlink() else path.read_bytes() if path.is_file() else None)
                for path in target.rglob("*")}

    @staticmethod
    def reboot(target):
        shutil.rmtree(target)
        target.mkdir()

    def test_a_carried_target_comes_back_whole_for_the_same_inputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); state = root / "state" / "cargo-carry"; state.parent.mkdir()
            target = self.target(root)
            before = self.snapshot(target)
            self.assertIn("saved", self.run_carry("save", state, target, self.KEY, env={"CARRY_ROOM_GIB": "0"}))
            self.assertEqual(sorted(p.name for p in state.parent.iterdir()), ["cargo-carry"])
            self.reboot(target)
            self.assertIn("restored", self.run_carry("restore", state, target, self.KEY))
            self.assertEqual(self.snapshot(target), before)
            self.assertFalse(state.exists(), "the carry is used once")

    def test_every_miss_leaves_the_target_to_cargo_and_drops_the_carry(self):
        def corrupt(state, target):
            data = bytearray((state / "target.tar.zst").read_bytes()); data[len(data) // 2] ^= 0xFF
            (state / "target.tar.zst").write_bytes(bytes(data))

        def truncated(state, target):
            # A digest that matches an archive cut short: the extraction fails part way.
            data = (state / "target.tar.zst").read_bytes()
            data = data[:len(data) // 2]
            (state / "target.tar.zst").write_bytes(data)
            key = (state / "key").read_text().splitlines()
            key[2] = "sha256 " + hashlib.sha256(data).hexdigest()
            (state / "key").write_text("\n".join(key) + "\n")

        def occupied(state, target):
            (target / "release").mkdir()
            (target / "release" / "fcvm").write_text("compiled since")

        cases = {
            "another tree": (lambda s, t: None, {"key": self.KEY.replace("a" * 40, "c" * 40)}, "other inputs"),
            "another toolchain": (lambda s, t: None, {"key": self.KEY.replace("b" * 64, "d" * 64)}, "other inputs"),
            "another target": (lambda s, t: None, {"target": "elsewhere"}, "other inputs"),
            "no key": (lambda s, t: None, {"key": ""}, "no key"),
            "a corrupt archive": (corrupt, {}, "digest"),
            "a truncated archive": (truncated, {}, "failed"),
            "a target cargo already wrote": (occupied, {}, "not empty"),
            "no carry": (lambda s, t: shutil.rmtree(s), {}, "nothing carried"),
        }
        for name, (damage, change, said) in cases.items():
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); state = root / "state" / "cargo-carry"; state.parent.mkdir()
                target = self.target(root)
                self.run_carry("save", state, target, self.KEY, env={"CARRY_ROOM_GIB": "0"})
                self.reboot(target)
                damage(state, target)
                after = self.snapshot(target)
                restore_target = target
                if change.get("target"):
                    restore_target = root / "cargo-target" / change["target"]; restore_target.mkdir()
                out = self.run_carry("restore", state, restore_target, change.get("key", self.KEY))
                self.assertIn(said, out)
                self.assertEqual(self.snapshot(target), after, "a miss restores nothing and keeps what cargo wrote")
                self.assertEqual(list(restore_target.iterdir()) if restore_target != target else [], [])
                self.assertEqual(list(state.parent.iterdir()), [], "a miss drops the carry")

    def shim(self, root, name, body):
        """A stand-in for a tool, first on PATH; `real` is the tool it replaces."""
        directory = root / "shims"; directory.mkdir(exist_ok=True)
        real = shutil.which(name)
        (directory / name).write_text(f"#!/bin/bash\nreal={real}\n{body}\n")
        (directory / name).chmod(0o755)
        return {"PATH": f"{directory}:{os.environ['PATH']}"}

    def carried(self, tmp):
        root = Path(tmp); state = root / "state" / "cargo-carry"; state.parent.mkdir()
        target = self.target(root)
        before = self.snapshot(target)
        self.run_carry("save", state, target, self.KEY, env={"CARRY_ROOM_GIB": "0"})
        self.reboot(target)
        return root, state, target, before

    def test_a_listing_of_the_target_that_fails_is_a_miss_not_an_empty_target(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, state, target, before = self.carried(tmp)
            env = self.shim(root, "find", 'case "$*" in *-print*) exit 1;; esac\nexec "$real" "$@"')
            out = self.run_carry("restore", state, target, self.KEY, env=env)
            self.assertNotIn("restored", out)
            self.assertEqual(list(target.iterdir()), [], "nothing was extracted over a target that could not be listed")
            self.assertFalse(state.exists())

    def test_a_restore_that_was_killed_part_way_is_redone_whole_on_the_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, state, target, before = self.carried(tmp)
            # extracts, then the whole script dies as a reboot or a kill would end it
            env = self.shim(root, "tar", '"$real" "$@"; kill -KILL $PPID')
            result = subprocess.run(["bash", str(self.SCRIPT), "restore", str(state), str(target), self.KEY],
                                    capture_output=True, text=True, timeout=120, env={**os.environ, **env})
            self.assertNotEqual(result.returncode, 0)
            self.assertTrue(state.exists(), "the carry stays until a restore finished")
            (target / "release" / "deps" / "libdep0.rlib").unlink()      # the tree the kill left is partial
            self.assertIn("restored", self.run_carry("restore", state, target, self.KEY))
            self.assertEqual(self.snapshot(target), before)

    def test_a_target_that_cannot_be_emptied_after_a_failed_extraction_fails_the_restore(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, state, target, before = self.carried(tmp)
            data = (state / "target.tar.zst").read_bytes()[:1000]
            (state / "target.tar.zst").write_bytes(data)
            key = (state / "key").read_text().splitlines()
            key[2] = "sha256 " + hashlib.sha256(data).hexdigest()
            (state / "key").write_text("\n".join(key) + "\n")
            env = self.shim(root, "find", 'case "$*" in *-delete*) exit 1;; esac\nexec "$real" "$@"')
            result = subprocess.run(["bash", str(self.SCRIPT), "restore", str(state), str(target), self.KEY],
                                    capture_output=True, text=True, timeout=120, env={**os.environ, **env})
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertNotIn("emptied it, compiling", result.stdout)

    def test_a_cleanup_that_stops_part_way_keeps_the_restore_mark_until_the_target_is_empty(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, state, target, before = self.carried(tmp)
            # extraction that fails after it has written everything
            self.shim(root, "tar", '"$real" "$@"; exit 1')
            # deletes what find was asked to delete except one entry, then fails
            env = self.shim(root, "find", 'case "$*" in *-delete*) args=("${@/-delete/-depth}")\n'
                'for entry in $("$real" "${args[@]}" -print); do case "$entry" in */fcvm|*/release) ;; *) rm -rf "$entry";; esac; done\n'
                'exit 1;; esac\nexec "$real" "$@"')
            result = subprocess.run(["bash", str(self.SCRIPT), "restore", str(state), str(target), self.KEY],
                                    capture_output=True, text=True, timeout=120, env={**os.environ, **env})
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertTrue((target / "release" / "fcvm").exists(), "the shim left a partial tree")
            self.assertIn("restored", self.run_carry("restore", state, target, self.KEY))
            self.assertEqual(self.snapshot(target), before, "the retry emptied the partial tree and restored it whole")

    def test_an_interrupted_restore_is_emptied_even_when_the_carry_is_gone_or_the_key_unreadable(self):
        for name, change in {"the carry is gone": lambda state: shutil.rmtree(state), "no key": None}.items():
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                root, state, target, before = self.carried(tmp)
                (target / "release").mkdir()
                (target / "release" / "fcvm").write_text("partial")
                (target / ".cargo-carry-restoring").write_text("")
                if change:
                    change(state)
                self.run_carry("restore", state, target, "" if change is None else self.KEY)
                self.assertEqual(list(target.iterdir()), [])

    def test_a_retry_waits_for_the_extraction_a_killed_restore_left_running(self):
        with tempfile.TemporaryDirectory() as tmp:
            root, state, target, before = self.carried(tmp)
            flag, log = root / "flag", root / "log"
            env = self.shim(root, "tar", f'''if [ -e {flag} ]; then echo second >> {log}; exec "$real" "$@"; fi
touch {flag}; sleep 2; "$real" "$@"; echo first-end >> {log}''')
            first = subprocess.Popen(["bash", str(self.SCRIPT), "restore", str(state), str(target), self.KEY],
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env={**os.environ, **env})
            deadline = time.monotonic() + 120      # hang guard: the shim creates the flag when its tar starts
            while not flag.exists():
                self.assertLess(time.monotonic(), deadline, "the extraction never started")
                time.sleep(0.01)
            first.kill(); first.wait()
            self.assertIn("restored", self.run_carry("restore", state, target, self.KEY, env=env))
            self.assertEqual(log.read_text().split(), ["first-end", "second"], "the retry started while the orphan still wrote")
            self.assertEqual(self.snapshot(target), before)

    def test_save_skips_a_target_the_root_has_no_room_for_and_a_bad_key(self):
        for name, key, env in (("no room", self.KEY, {"CARRY_ROOM_GIB": str(1 << 30)}),
                               ("no key", "", {"CARRY_ROOM_GIB": "0"}),
                               ("an odd key", "tree=HEAD", {"CARRY_ROOM_GIB": "0"})):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp); state = root / "state" / "cargo-carry"; state.parent.mkdir()
                target = self.target(root)
                self.assertIn("nothing saved", self.run_carry("save", state, target, key, env=env))
                self.assertEqual(list(state.parent.iterdir()), [])

    def test_the_key_names_the_tree_the_machine_and_the_toolchain(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp); repo = root / "repo"; bin_dir = root / "bin"; bin_dir.mkdir()
            git = lambda *a: subprocess.run(["git", "-C", str(repo), *a], check=True, capture_output=True)
            repo.mkdir(); git("init", "-q"); (repo / "a").write_text("1")
            git("add", "a"); git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "a")

            def key(rustc="rustc 1.92.0"):
                for tool, text in (("rustc", rustc), ("cargo", "cargo 1.92.0")):
                    (bin_dir / tool).write_text(f"#!/bin/sh\necho '{text}'\n"); (bin_dir / tool).chmod(0o755)
                result = subprocess.run(["bash", str(self.SCRIPT), "key"], cwd=repo, capture_output=True, text=True,
                                        env={**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}"}, timeout=30)
                self.assertEqual(result.returncode, 0, result.stderr)
                return result.stdout.strip()

            first = key()
            self.assertRegex(first, r"^tree=[0-9a-f]{40} machine=[a-z0-9_]+ toolchain=[0-9a-f]{64}$")
            self.assertEqual(key(), first)
            self.assertNotEqual(key("rustc 1.93.0"), first)
            (repo / "a").write_text("2"); git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qam", "b")
            self.assertNotEqual(key(), first)

    def test_prep_carries_its_compile_and_the_build_phase_restores_it_before_make_build(self):
        for kind in ("host", "renders"):
            with self.subTest(kind=kind):
                source = (HERE / kind / "build.sh").read_text()
                phases = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))
                prep, build, bake = phases["prep"], phases["build"], phases["bake"]
                helper = source[source.index("\ncarry() {"):source.index('\ncase "$PHASE" in')]
                self.assertLess(helper.index("make -s cargo-target-link"), helper.index("readlink -f target"))
                self.assertIn('"$S/cargo-carry"', helper)
                # prep: fcvm's compile is a step of its own, and the carry is saved once the phase's
                # last cargo build is done.
                compile_at = prep.index("  step compile\n")
                self.assertLess(prep.index('as_user "cd $SRC && make setup-btrfs"'), compile_at)
                self.assertLess(compile_at, prep.index('as_user "cd $SRC && make build"'))
                self.assertLess(prep.index('as_user "cd $SRC && make build"'), prep.index("make install-host-kernel"))
                self.assertEqual(re.findall(r"^  step ([a-z-]+)$", prep, re.M)[-1], "carry", "the carry is prep's last step")
                self.assertEqual(prep.splitlines()[-1].strip(), "carry save")
                self.assertLess(prep.index("make install-host-kernel"), prep.index("carry save"))
                # build: restored inside the compile step, after the store is the user's, before make build.
                step = build.split("  step compile\n", 1)[1].split("\n  step ", 1)[0]
                code = [line.strip() for line in step.splitlines() if not line.strip().startswith("#")]
                self.assertEqual(code[:2], ["carry restore", 'as_user "cd $SRC && make build"'])
                self.assertLess(build.index('as_user "cd $SRC && make setup-btrfs"'), build.index("carry restore"))
                self.assertEqual(re.findall(r"^ *carry \w+$", build, re.M), ["  carry restore"])
                # bake: nothing carried reaches the image.
                self.assertIn('rm -rf "$S/cargo-carry" "$S/cargo-carry.tmp"', bake.split("  step clean\n", 1)[1])

    def test_prep_and_build_issue_the_identical_make_build_in_a_reset_environment(self):
        # The carry key holds the tree, the machine and the toolchain, not RUSTFLAGS, CARGO_PROFILE_*,
        # FCVM_CI_PROFILE or FUSE_BACKEND_RS_OVERRIDE. That is exact while both phases run the same
        # `make build` through as_user, whose sudo resets the environment and passes only PATH.
        for kind in ("host", "renders"):
            with self.subTest(kind=kind):
                source = (HERE / kind / "build.sh").read_text()
                phases = dict(re.findall(r"\n(\w+)\)\n(.*?)\n  ;;", source, re.S))
                builds = {name: re.findall(r"^\s*[^#\n]*\bmake build\b.*$", phases[name], re.M) for name in ("prep", "build")}
                self.assertEqual(builds["prep"], ['  as_user "cd $SRC && make build"'])
                self.assertEqual(builds["build"], builds["prep"])
                helper = source[source.index("\nas_user() {"):source.index("\n}\n", source.index("\nas_user() {"))]
                self.assertIn("sudo -u", helper)
                self.assertNotRegex(helper, r"sudo[^\n]*(-E|--preserve-env)")
                # The whole sudo command, continuations joined: its flags and every variable it sets.
                command = shlex.split(re.search(r"\bsudo\b.*?\bbash -c", helper.replace("\\\n", " "), re.S).group(0))
                self.assertEqual(command[:5], ["sudo", "-u", "$U", "-H", "env"])
                self.assertEqual(command[-2:], ["bash", "-c"])
                self.assertEqual([word.split("=")[0] for word in command[5:-2]],
                                 ["PATH", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"])
                self.assertNotIn("RUSTFLAGS", helper)
                self.assertNotIn("--preserve-env", helper.replace("\\\n", " "))

    def test_the_carry_helper_hands_the_room_setting_to_the_script(self):
        # build-ami.sh env writes plain assignments, which the recipe's shell does not export.
        for kind in ("host", "renders"):
            with self.subTest(kind=kind):
                source = (HERE / kind / "build.sh").read_text()
                helper = source[source.index("\ncarry() {"):source.index('\ncase "$PHASE" in')]
                self.assertRegex(helper, r'CARRY_ROOM_GIB="\$\{CARRY_ROOM_GIB:-8\}" bash "\$HERE/../common/cargo-carry.sh"')


class HostBootPrefetchTests(unittest.TestCase):
    """The GPU host reads its boot's root volume pieces from init= (host/boot-init.c), issue #2344."""

    def recipe(self, phase):
        text = (HERE / "host/build.sh").read_text()
        return text.split("\n" + phase + ")\n", 1)[1].split("\n  ;;", 1)[0].splitlines()

    def boot_list(self):
        spec = importlib.util.spec_from_file_location("boot_list", HERE / "host/boot-list.py")
        value = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(value)
        return value

    def test_the_boot_line_names_boot_init_only_after_prep_built_it(self):
        prep = self.recipe("prep")
        def at(pattern):
            found = [i for i, line in enumerate(prep) if re.search(pattern, line)]
            self.assertTrue(found, pattern)
            return found[0]
        built = max(at(r"gcc .*-static .*-o /usr/local/lib/fcvm-fleet/boot-init .*boot-init\.c"),
                    at(r"gcc .*-static .*-o /usr/local/lib/fcvm-fleet/prefetch .*prefetch\.c"))
        named = at(r"init=/usr/local/lib/fcvm-fleet/boot-init\"' > /etc/default/grub\.d/")
        self.assertLess(built, named)
        self.assertLess(named, at(r"^  update-grub$"))
        # The reboot after prep records the boot's reads: it must not prefetch a base image's list.
        self.assertTrue(any("rm -f /etc/fcvm-fleet/boot-prefetch.list" in line for line in prep))

    def test_the_build_phase_records_the_boot_before_it_reads_anything_else(self):
        build = self.recipe("build")
        settled = next(i for i, line in enumerate(build) if line.strip().startswith("store_settled"))
        commands = [line.strip() for line in build[settled + 1:] if line.strip() and not line.strip().startswith("#")]
        self.assertIn('/resident.py" "$S/boot-pieces.list" / ', commands[0])
        self.assertEqual(commands[1], 'python3 "$HERE/boot-list.py" order "$S/boot-pieces.list"')
        self.assertTrue(any('warm-root.sh" "$G0" "$S/launch-files.list"' in line for line in build))
        bake = "\n".join(self.recipe("bake"))
        self.assertIn('boot-list.py" assemble "$S/boot-pieces.list" "$S/launch-files.list" /etc/fcvm-fleet/boot-prefetch.list', bake)
        self.assertNotIn("fcvm-fleet-prefetch.service", bake)
        source = (HERE / "host/boot-init.c").read_text()
        self.assertIn('#define LIST "/etc/fcvm-fleet/boot-prefetch.list"', source)

    def test_the_boot_list_puts_systemd_first_and_covers_the_store_and_the_launch(self):
        boot_list = self.boot_list()
        pieces = [("/usr/lib/python3/dist-packages/botocore/data/endpoints.json", 0, 4096),
                  ("/usr/bin/zstd", 0, 8192), ("/usr/lib/python3.12/os.py", 0, 4096),
                  ("/usr/lib/systemd/system/fcvm-fleet-store.service", 0, 4096),
                  ("/usr/lib/systemd/systemd", 0, 65536), ("/usr/bin/tar", 0, 4096),
                  ("/usr/bin/mkfs.btrfs", 0, 4096), ("/usr/local/lib/fcvm-fleet/s3-cat.py", 0, 4096)]
        ordered = [p[0] for p in boot_list.order(pieces)]
        self.assertEqual(ordered[:3], ["/usr/lib/systemd/systemd", "/usr/lib/systemd/system/fcvm-fleet-store.service",
                                       "/usr/lib/python3.12/os.py"])
        self.assertEqual(boot_list.missing_store_tools(pieces), [])
        self.assertEqual(boot_list.missing_store_tools(pieces[2:5]), ["s3-cat.py", "zstd", "tar", "mkfs.btrfs", "botocore"])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            launch = root / "fcvm"; launch.write_bytes(b"x" * 5000)
            (root / "pieces").write_text("".join(f"{n}\t{o}\t{l}\n" for n, o, l in pieces))
            (root / "launch").write_text(f"{launch}\n{root / 'gone'}\n")
            run = lambda env: subprocess.run([sys.executable, "-B", str(HERE / "host/boot-list.py"), "assemble",
                                              str(root / "pieces"), str(root / "launch"), str(root / "out")],
                                             capture_output=True, text=True, env=env)
            done = run({k: v for k, v in os.environ.items() if k != "BOOT_LIST_WITHOUT_STORE"})
            self.assertEqual(done.returncode, 0, done.stderr)
            lines = (root / "out").read_text().splitlines()
            self.assertEqual(len(lines), len(pieces) + 1)
            self.assertEqual(lines[-1], f"{launch}\t0\t5000")
            (root / "pieces").write_text("/usr/lib/systemd/systemd\t0\t4096\n")
            refused = run({k: v for k, v in os.environ.items() if k != "BOOT_LIST_WITHOUT_STORE"})
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("did not restore the store", refused.stderr)

    def test_the_first_image_override_reaches_the_assembler_from_the_build_env(self):
        # build-ami.sh env writes plain assignments to /var/lib/fleet-ami/env, which build.sh
        # sources without exporting: the bake's assembler must be handed the override itself.
        line = next(l.strip() for l in self.recipe("bake") if 'boot-list.py" assemble' in l)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "boot-pieces.list").write_text("/usr/lib/systemd/systemd\t0\t4096\n")
            (root / "launch-files.list").write_text(f"{HERE / 'host/boot-list.py'}\n")
            (root / "env").write_text("BOOT_LIST_WITHOUT_STORE='1'\n")
            script = (f'set -e; HERE={HERE / "host"}; S={root}; . "$S/env"\n'
                      + line.replace("/etc/fcvm-fleet/boot-prefetch.list", str(root / "out")) + "\n")
            done = subprocess.run(["bash", "-c", script], capture_output=True, text=True,
                                  env={k: v for k, v in os.environ.items() if k != "BOOT_LIST_WITHOUT_STORE"})
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertEqual(len((root / "out").read_text().splitlines()), 2)

    def test_boot_init_execs_init_with_the_kernels_arguments(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            init = root / "init"; seen = root / "seen"
            init.write_text(f"#!/bin/sh\necho \"$0 $*\" > {seen}\n"); init.chmod(0o755)
            built = subprocess.run(["gcc", "-O2", "-Wall", "-Wextra", "-Werror", "-static", f'-DINIT="{init}"',
                                    f'-DPREFETCH="{root}/none"', "-o", str(root / "boot-init"),
                                    str(HERE / "host/boot-init.c")], capture_output=True, text=True)
            self.assertEqual(built.returncode, 0, built.stderr)
            subprocess.run([str(root / "boot-init"), "splash", "single"], check=True, timeout=30)
            self.assertEqual(seen.read_text(), f"{init} splash single\n")


if __name__ == "__main__":
    unittest.main(verbosity=2)
