#!/usr/bin/env python3
"""Tests for scripts/vmm-artifacts.py: the manifests it reads and the config it writes."""
import contextlib
import hashlib
import importlib.util
import io
import json
import pathlib
import subprocess
import tempfile
import tomllib
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parent.parent
spec = importlib.util.spec_from_file_location("vmm_artifacts", ROOT / "scripts" / "vmm-artifacts.py")
vmm = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vmm)


def entry(name, sha256, commit="c" * 40, arch="x86_64", libc="libc-2.39"):
    return {"name": name, "commit": commit, "arch": arch, "libc": libc, "sha256": sha256}


class Record(unittest.TestCase):
    config = (ROOT / "rootfs-config.toml").read_text()
    # The checked-in config with its entries removed: the tests hold whether or not
    # rootfs-config.toml records any builds yet.
    bare = vmm.record(config, {})

    def test_the_checked_in_entries_are_written_as_the_recorder_writes_them(self):
        recorded = {f["name"]: f for f in tomllib.loads(self.config)["vmm_artifacts"].get("files", [])}
        self.assertEqual(vmm.record(self.config, recorded), self.config)
        self.assertNotIn("[[vmm_artifacts.files]]", self.bare)
        self.assertEqual(vmm.record(self.bare, {}), self.bare)

    def test_entries_parse_back_and_rewriting_them_changes_nothing(self):
        entries = {"b.bin": entry("b.bin", "a" * 64), "a.bin": entry("a.bin", "b" * 64, arch="aarch64")}
        once = vmm.record(self.bare, entries)
        self.assertEqual(vmm.record(once, entries), once)
        parsed = tomllib.loads(once)["vmm_artifacts"]
        self.assertEqual(parsed["repo"], "ejc3/fcvm")
        self.assertEqual(parsed["files"], [entries["a.bin"], entries["b.bin"]])
        # everything outside the table is as it was
        self.assertEqual(vmm.record(once, {}), self.bare)
        self.assertEqual({k: v for k, v in tomllib.loads(once).items() if k != "vmm_artifacts"},
                         {k: v for k, v in tomllib.loads(self.config).items() if k != "vmm_artifacts"})


class Manifests(unittest.TestCase):
    def write(self, root, name, content, sha256=None):
        root.mkdir(parents=True, exist_ok=True)
        (root / name).write_bytes(content)
        sha256 = sha256 or hashlib.sha256(content).hexdigest()
        (root / "manifest.json").write_text(json.dumps([entry(name, sha256)]))
        return sha256

    def test_reads_every_leg_and_refuses_a_file_that_is_not_its_digest(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = pathlib.Path(tmp)
            self.write(tmp / "leg-a", "firecracker-default-0123456789ab.bin", b"a")
            self.write(tmp / "leg-b", "cloud-hypervisor-0123456789ab.bin", b"b")
            self.assertEqual(sorted(vmm.manifests(tmp)), ["cloud-hypervisor-0123456789ab.bin", "firecracker-default-0123456789ab.bin"])
            self.write(tmp / "leg-c", "firecracker-nested-0123456789ab.bin", b"c", sha256="0" * 64)
            with self.assertRaises(SystemExit) as refused:
                vmm.manifests(tmp)
            self.assertIn("firecracker-nested-0123456789ab.bin", str(refused.exception))

    def test_refuses_an_empty_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SystemExit):
                vmm.manifests(tmp)


class Publish(unittest.TestCase):
    """`publish` against a release that already holds the name, with gh replaced by a fake."""

    name = "container-runtime-0123456789ab-aarch64.tar.xz"
    tag = "vmm-" + name

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = pathlib.Path(tmp.name)
        self.builds = self.tmp / "builds"
        leg = self.builds / "leg"
        leg.mkdir(parents=True)
        (leg / self.name).write_bytes(b"rebuilt")
        self.rebuilt = entry(self.name, hashlib.sha256(b"rebuilt").hexdigest())
        (leg / "manifest.json").write_text(json.dumps([self.rebuilt]))
        self.published = entry(self.name, hashlib.sha256(b"published").hexdigest())

    def publish(self, recorded):
        config = self.tmp / "rootfs-config.toml"
        config.write_text(vmm.record(Record.bare, {e["name"]: e for e in recorded}))
        calls, downloads = [], []

        def gh(*args, check=True):
            calls.append(args[:3])
            out = ""
            if args[:2] == ("release", "view"):
                out = json.dumps({"assets": [{"name": self.name}]})
            elif args[:2] == ("release", "download"):
                downloads.append(pathlib.Path(args[args.index("-D") + 1]))
                (downloads[-1] / self.name).write_bytes(b"published")
            return subprocess.CompletedProcess(args, 0, out, "")

        # captured: a "::warning::" line in the test's own log would annotate the CI run
        with mock.patch.object(vmm, "gh", gh), contextlib.redirect_stdout(io.StringIO()) as log:
            vmm.main(["vmm-artifacts.py", "publish", str(self.builds), str(config)])
        self.assertEqual(calls, [("release", "view", self.tag), ("release", "download", self.tag)])
        self.assertIn(f"::warning::{self.tag}: ", log.getvalue())
        # a directory of this call's own: a shared one could hand it another run's bytes
        self.assertEqual([d for d in downloads if d.exists()], [])
        vmm.main(["vmm-artifacts.py", "record", str(self.builds), str(config)])
        return tomllib.loads(config.read_text())["vmm_artifacts"]["files"]

    def test_a_rebuild_with_other_bytes_leaves_the_build_the_config_pins(self):
        self.assertEqual(self.publish([self.published]), [self.published])

    def test_a_rebuild_with_other_bytes_is_refused_unless_the_config_pins_the_published_build(self):
        for recorded in ([], [self.rebuilt], [entry(self.name, "0" * 64)]):
            with self.subTest(recorded=recorded), self.assertRaises(SystemExit) as refused:
                self.publish(recorded)
            self.assertIn(self.published["sha256"], str(refused.exception))
            self.assertIn(self.rebuilt["sha256"], str(refused.exception))


if __name__ == "__main__":
    unittest.main()
