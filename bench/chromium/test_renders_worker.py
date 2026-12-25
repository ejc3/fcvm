#!/usr/bin/env python3
"""renders_worker.py's line protocol, with stand-ins for the two render calls.

The worker imports reqbench and cdpdrive from the directory --bench names, so the
tests give it a directory holding small modules with the same entry points.
"""

import contextlib
import io
import json
import os
import sys
import tempfile
import textwrap
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import renders_worker  # noqa: E402

STAND_IN_REQBENCH = textwrap.dedent('''
    calls = []
    kept = []
    def become_child_subreaper():
        calls.append("subreaper")
    def fcvm_state_dir(fcvm):
        calls.append(("fcvm_state_dir", fcvm))
        if fcvm == "/bin/false":
            raise RuntimeError("`/bin/false paths --json` exited with status 1")
        return "/stand-in/state"
    class Interrupted(BaseException):
        pass
    class SurvivedTeardown(RuntimeError):
        pass
    def run_cdp_request(args, rep, fast):
        calls.append((args.url, rep, fast, args.viewport, args.spawn_prefix[-2]))
        if "explode" in args.url:
            raise RuntimeError("no clone")
        if "interrupt" in args.url:
            raise KeyboardInterrupt()
        kept.append(getattr(args, "keep_image", False))
        if "survive" in args.url:
            error = SurvivedTeardown("firecracker outlived the kill")
            error.record = {"teardown": {"survivors": ["firecracker"]}}
            raise error
        rec = {"ok": "fail" not in args.url, "blocking_ms": 12.5, "spawn_to_port_ms": 4.5,
               "log": None,
               "render": {"image_sha256": "abc", "image_bytes": 7, "viewport": args.viewport,
                          "width": 1280, "height": 720, "target_prewired": True,
                          "stages": {"resolve_ms": 0.0, "connect_wait_ms": 1.0, "tcp_ms": 0.25,
                                     "upgrade_ms": 0.75, "enable_ms": 1.5, "total_ms": 7.5}}}
        if getattr(args, "keep_image", False):
            rec["render"]["image"] = b"\\xff\\xd8 fcvm"
        if not rec["ok"]:
            rec["error"] = "render failed"
            rec["failure_stage"] = "navigate"
        args.on_answer(rec)
        rec["teardown"] = {"teardown_total_ms": 70.0,
                           "lifetime_cpu_ms_by_child": {"fcvm": 100.0, "firecracker": 900.0},
                           "reaped_children_cpu_ms_by_child": {"pasta": 5.0},
                           "per_child_cpu": {"firecracker": {"reclaim_cpu_ms": 20.0}}}
        return rec
''')

STAND_IN_CDPDRIVE = textwrap.dedent('''
    def parse_viewport(text):
        if text and "x" not in text:
            raise ValueError(f"--viewport wants WIDTHxHEIGHT, got {text!r}")
    kept = []
    def drive(ns):
        kept.append(getattr(ns, "keep_image", False))
        if "explode" in ns.url:
            raise OSError("refused")
        out = {"ok": True, "image_sha256": "def", "image_bytes": 9, "width": 1280, "height": 720,
               "viewport": ns.viewport, "stages": {"navigate_ms": 3.0}}
        if getattr(ns, "keep_image", False):
            out["image"] = b"\\xff\\xd8 kite"
        return out
''')


class Lines(io.StringIO):
    """The worker's output, noting at each line whether the shot file was there then."""

    def __init__(self, shot=None):
        super().__init__()
        self.shot = shot
        self.shot_there = []

    def write(self, text):
        if self.shot and text.strip():
            self.shot_there.append(os.path.exists(self.shot))
        return super().write(text)


def run(argv, jobs, stdout=None):
    stdin = io.StringIO("".join(json.dumps(j) + "\n" for j in jobs))
    stdout = stdout if stdout is not None else io.StringIO()
    status = renders_worker.main(argv, stdin=stdin, stdout=stdout)
    return status, [json.loads(line) for line in stdout.getvalue().splitlines()]


class WorkerProtocol(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        for name, text in (("reqbench.py", STAND_IN_REQBENCH), ("cdpdrive.py", STAND_IN_CDPDRIVE)):
            with open(os.path.join(self.dir.name, name), "w") as handle:
                handle.write(text)
        # The real modules, if another test file loaded them, come back afterwards as the
        # same objects.
        saved = {name: sys.modules.pop(name, None) for name in ("reqbench", "cdpdrive")}
        path = list(sys.path)

        def restore():
            sys.path[:] = path
            for name, module in saved.items():
                sys.modules.pop(name, None)
                if module is not None:
                    sys.modules[name] = module

        self.addCleanup(restore)

    def fcvm(self, jobs):
        return run(["--side", "fcvm", "--index", "3", "--bench", self.dir.name,
                    "--viewport", "1280x720", "--run-id", "r", "--out-dir", self.dir.name,
                    "--fcvm", "/bin/true", "--serve-pid", "42", "--data-root", self.dir.name,
                    "--cgroup-procs", "/sys/fs/cgroup/x/cgroup.procs"], jobs)

    def test_the_restore_ends_when_the_browser_answers_not_when_the_port_accepts(self):
        # The host's forwarder can accept for a clone whose browser does not run yet.
        # The port accepts at 30 ms, the driver starts at 32 and answers at 532.
        prewired = {"resolve_ms": 0.0, "connect_wait_ms": 90.0, "tcp_ms": 0.5, "upgrade_ms": 9.5}
        for pinned, stages, want in ((True, prewired, 132.0),
                                     (False, {"resolve_ms": 80.0, "tcp_ms": 0.5}, 112.0),
                                     # the target's answer took no measurable time
                                     (False, {**prewired, "resolve_ms": 0.0}, 32.0),
                                     # it never answered: there is no restore time to give
                                     (True, {"resolve_ms": 0.0}, None), (False, {}, None)):
            rec = {"spawn_to_port_ms": 30.0, "blocking_ms": 532.0,
                   "render": {"target_prewired": pinned, "stages": {**stages, "total_ms": 500.0}}}
            self.assertEqual(renders_worker.restore_ms(rec), want, (pinned, stages))
        self.assertIsNone(renders_worker.restore_ms({"render": {"target_prewired": True, "stages": prewired}}))
        self.assertIsNone(renders_worker.restore_ms({"spawn_to_port_ms": 30.0, "blocking_ms": 30.0}))

    def test_an_fcvm_job_is_answered_before_its_row(self):
        status, lines = self.fcvm([
            {"seq": 1, "page": 0, "url": "https://a.test/", "level": 4},
            {"seq": 2, "page": 1, "url": "https://fail.test/", "level": 5},
        ])
        self.assertEqual(status, 0)
        self.assertEqual(lines[0]["ready"], True)
        self.assertEqual([("answered" in row, row.get("seq")) for row in lines[1:]],
                         [(True, 1), (False, 1), (True, 2), (False, 2)])
        answered, row = lines[1], lines[2]
        self.assertEqual((answered["ok"], answered["ms"], answered["restore_ms"]),
                         (True, 12.5, 7.0))
        self.assertEqual((row["ok"], row["ms"], row["page"], row["level"]), (True, 12.5, 0, 4))
        self.assertEqual((row["sha256"], row["bytes"]), ("abc", 7))
        # the clone's processes, those it reaped, and the memory the kernel freed for it
        self.assertEqual(row["cpu_ms"], 1025.0)
        self.assertEqual(row["detail"]["viewport"], "1280x720")
        # the image's own size, so a run can show both sides drew one viewport
        self.assertEqual((row["detail"]["width"], row["detail"]["height"]), (1280, 720))
        self.assertEqual(row["detail"]["teardown_ms"], 70.0)
        failed = lines[4]
        self.assertEqual((failed["ok"], failed["error"], failed["stage"]),
                         (False, "render failed", "navigate"))
        self.assertEqual(lines[3]["ok"], False)
        import reqbench
        self.assertEqual(reqbench.calls[0], "subreaper")
        # the state directory is asked of the fcvm the clones run
        self.assertEqual(reqbench.calls[1], ("fcvm_state_dir", "/bin/true"))
        # the clone joins the side's cgroup through the guard, and the viewport reaches it
        self.assertEqual(reqbench.calls[2],
                         ("https://a.test/", 0, True, "1280x720", "/sys/fs/cgroup/x/cgroup.procs"))

    def test_a_request_that_raises_is_a_failed_row_and_the_worker_goes_on(self):
        status, lines = self.fcvm([
            {"seq": 1, "page": 0, "url": "https://explode.test/", "level": 1},
            {"seq": 2, "page": 1, "url": "https://a.test/", "level": 1},
        ])
        self.assertEqual(status, 0)
        rows = [row for row in lines[1:] if "answered" not in row]
        self.assertEqual([row["ok"] for row in rows], [False, True])
        self.assertIn("RuntimeError: no clone", rows[0]["error"])
        self.assertGreaterEqual(rows[0]["ms"], 0.0)
        self.assertNotIn(True, ["answered" in row and row["seq"] == 1 for row in lines])

    def test_an_interrupt_ends_the_worker_after_its_row(self):
        status, lines = self.fcvm([
            {"seq": 1, "page": 0, "url": "https://interrupt.test/", "level": 1},
            {"seq": 2, "page": 1, "url": "https://a.test/", "level": 1},
        ])
        self.assertEqual(status, 1)
        self.assertEqual([row.get("seq") for row in lines[1:]], [1])
        self.assertEqual(lines[1]["ok"], False)

    def test_a_clone_that_survives_teardown_ends_the_worker_and_is_reported(self):
        status, lines = self.fcvm([
            {"seq": 1, "page": 0, "url": "https://survive.test/", "level": 4},
            {"seq": 2, "page": 1, "url": "https://a.test/", "level": 4},
        ])
        self.assertEqual(status, 1)
        rows = [row for row in lines if row.get("seq")]
        # no second job is taken, and the module is told why the worker ended
        self.assertEqual([row["seq"] for row in rows], [1])
        self.assertEqual((rows[0]["ok"], rows[0]["survived"]), (False, True))
        self.assertIn("firecracker outlived the kill", rows[0]["error"])

    def test_a_clean_row_does_not_report_a_survivor(self):
        _status, lines = self.fcvm([{"seq": 1, "page": 0, "url": "https://a.test/", "level": 4}])
        self.assertEqual([row["survived"] for row in lines if row.get("seq") and "ok" in row
                          and "answered" not in row], [False])

    def test_a_kitesurf_job_is_one_row_against_the_engine_it_names(self):
        status, lines = run(["--side", "kitesurf", "--index", "0", "--bench", self.dir.name,
                             "--viewport", "1280x720"], [
            {"seq": 7, "page": 2, "url": "https://a.test/", "level": 30, "address": "127.0.0.1:28802"},
            {"seq": 8, "page": 3, "url": "https://explode.test/", "level": 30, "address": "127.0.0.1:28802"},
        ])
        self.assertEqual(status, 0)
        self.assertEqual(len(lines), 3)
        row = lines[1]
        self.assertEqual((row["seq"], row["ok"], row["sha256"], row["cpu_ms"]), (7, True, "def", None))
        self.assertEqual(row["detail"]["address"], "127.0.0.1:28802")
        self.assertEqual(row["detail"]["viewport"], "1280x720")
        self.assertEqual((row["detail"]["width"], row["detail"]["height"]), (1280, 720))
        self.assertGreaterEqual(row["ms"], 0.0)
        self.assertEqual((lines[2]["ok"], lines[2]["error"]), (False, "OSError: refused"))

    def test_a_malformed_viewport_ends_the_worker_before_it_is_ready(self):
        """The module learns at start, from a worker that exits, and no render is tried."""
        for side in (["--side", "kitesurf"],
                     ["--side", "fcvm", "--run-id", "r", "--out-dir", self.dir.name,
                      "--fcvm", "/bin/true", "--serve-pid", "42", "--data-root", self.dir.name,
                      "--cgroup-procs", "/sys/fs/cgroup/x/cgroup.procs"]):
            stdout, stderr = io.StringIO(), io.StringIO()
            with self.assertRaises(SystemExit) as ended, contextlib.redirect_stderr(stderr):
                renders_worker.main(side + ["--index", "0", "--bench", self.dir.name,
                                            "--viewport", "1280-720"],
                                    stdin=io.StringIO(""), stdout=stdout)
            self.assertEqual(stdout.getvalue(), "")
            # the viewport's refusal, not another argument's
            self.assertEqual(ended.exception.code, 2)
            self.assertIn("--viewport wants WIDTHxHEIGHT, got '1280-720'", stderr.getvalue())

    def test_an_fcvm_that_cannot_name_its_state_directory_ends_the_worker(self):
        """No render is tried, and the worker never says it is ready."""
        stdout = io.StringIO()
        with self.assertRaises(SystemExit):
            renders_worker.main(
                ["--side", "fcvm", "--index", "0", "--bench", self.dir.name,
                 "--run-id", "r", "--out-dir", self.dir.name, "--fcvm", "/bin/false",
                 "--serve-pid", "42", "--data-root", self.dir.name,
                 "--cgroup-procs", "/sys/fs/cgroup/x/cgroup.procs"],
                stdin=io.StringIO('{"seq": 1, "page": 0, "url": "https://a.test/"}\n'),
                stdout=stdout)
        self.assertEqual(stdout.getvalue(), "")

    def test_without_a_shot_file_no_image_is_kept_and_the_rows_are_as_before(self):
        _, lines = self.fcvm([{"seq": 1, "page": 0, "url": "https://a.test/", "level": 4}])
        _, kite = run(["--side", "kitesurf", "--index", "0", "--bench", self.dir.name],
                      [{"seq": 7, "page": 2, "url": "https://a.test/", "level": 3, "address": "x:1"}])
        import cdpdrive
        import reqbench
        self.assertEqual(reqbench.kept + cdpdrive.kept, [False, False])
        for row in lines + kite:
            self.assertNotIn("shot", row)
        self.assertEqual(sorted(lines[1]), ["answered", "error", "ms", "ok", "restore_ms", "seq"])

    def test_with_a_shot_file_the_image_is_written_before_the_line_that_answers(self):
        shot = os.path.join(self.dir.name, "fcvm-3.jpg")
        out = Lines(shot)
        status, lines = run(["--side", "fcvm", "--index", "3", "--bench", self.dir.name,
                             "--run-id", "r", "--out-dir", self.dir.name, "--fcvm", "/bin/true",
                             "--serve-pid", "42", "--data-root", self.dir.name,
                             "--cgroup-procs", "/sys/fs/cgroup/x/cgroup.procs", "--shot-file", shot],
                            [{"seq": 1, "page": 0, "url": "https://a.test/", "level": 4},
                             {"seq": 2, "page": 0, "url": "https://fail.test/", "level": 4}], out)
        self.assertEqual(status, 0)
        answered, row = lines[1], lines[2]
        self.assertEqual((answered["shot"], answered["sha256"], answered["bytes"]), (True, "abc", 7))
        # the file is there when the answer is written, and not before the render
        self.assertEqual(out.shot_there[:2], [False, True])
        with open(shot, "rb") as handle:
            self.assertEqual(handle.read(), b"\xff\xd8 fcvm")
        # the row after the teardown is the record's, without the image or the flag
        self.assertNotIn("shot", row)
        self.assertEqual(row["sha256"], "abc")
        # a failed render writes nothing and says nothing of a shot
        self.assertEqual([("shot" in r) for r in lines[3:]], [False, False])
        import reqbench
        self.assertEqual(reqbench.kept, [True, True])

        kite_shot = os.path.join(self.dir.name, "kitesurf-0.jpg")
        out = Lines(kite_shot)
        _, kite = run(["--side", "kitesurf", "--index", "0", "--bench", self.dir.name,
                       "--shot-file", kite_shot],
                      [{"seq": 7, "page": 2, "url": "https://a.test/", "level": 3, "address": "x:1"},
                       {"seq": 8, "page": 2, "url": "https://explode.test/", "level": 3, "address": "x:1"}], out)
        self.assertEqual((kite[1]["shot"], kite[1]["sha256"]), (True, "def"))
        self.assertEqual(out.shot_there[:2], [False, True])
        with open(kite_shot, "rb") as handle:
            self.assertEqual(handle.read(), b"\xff\xd8 kite")
        self.assertNotIn("shot", kite[2])
        for row in lines + kite:
            self.assertNotIn("image", row)
            self.assertNotIn("image", row.get("detail") or {})

    def test_the_fcvm_side_refuses_to_start_without_its_arguments(self):
        with self.assertRaises(SystemExit):
            run(["--side", "fcvm", "--index", "0", "--bench", self.dir.name], [])


if __name__ == "__main__":
    unittest.main()
