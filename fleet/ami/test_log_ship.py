#!/usr/bin/env python3
"""log-ship.py against a fake CloudWatch Logs client and a fake journalctl."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time
import unittest

AMI = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("log_ship", AMI / "host/log-ship.py")
ls = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ls)
ls.sleep = lambda s: time.sleep(min(s, 0.01))  # the shipper's waits, shortened
real_wait = ls.wait
ls.wait = lambda s: time.sleep(min(s, 0.01))


class ClientError(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.response = {"Error": {"Code": code}}


class FakeLogs:
    def __init__(self, fail=(), group=True):
        self.streams = {}
        self.fail = list(fail)
        self.calls = 0
        self.rejected = 0

    def create_log_stream(self, logGroupName, logStreamName):
        if logStreamName in self.streams:
            raise ClientError("ResourceAlreadyExistsException")
        self.streams[logStreamName] = []

    def put_log_events(self, logGroupName, logStreamName, logEvents):
        self.calls += 1
        if self.fail:
            raise ClientError(self.fail.pop(0))
        if logStreamName not in self.streams:
            raise ClientError("ResourceNotFoundException")
        ts = [e["timestamp"] for e in logEvents]
        # CloudWatch refuses a batch out of time order, over 24 hours, 10,000 events or 1 MiB.
        if (ts != sorted(ts) or ts[-1] - ts[0] > 24 * 3600 * 1000 or len(logEvents) > 10_000
                or sum(len(e["message"].encode()) + 26 for e in logEvents) > 1_048_576):
            raise ClientError("InvalidParameterException")
        # Events over 2 hours ahead or 14 days old are dropped, and the call still succeeds.
        now = int(time.time() * 1000)
        kept = [e for e in logEvents
                if now - 14 * 24 * 3600 * 1000 <= e["timestamp"] <= now + 2 * 3600 * 1000]
        self.rejected += len(logEvents) - len(kept)
        self.streams[logStreamName].extend(e["message"] for e in kept)
        return {"rejectedLogEventsInfo": {"tooNewLogEventStartIndex": 0}} if len(kept) < len(logEvents) else {}


def wait_for(pred, what):
    deadline = time.monotonic() + 120
    while not pred():
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        time.sleep(0.01)


class ShipTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.state_path = os.path.join(self.dir.name, "state.json")

    def tearDown(self):
        self.dir.cleanup()

    def ship(self, client, stream, state, key="journal"):
        return ls.ship_once(client, "g", stream, state, key, self.state_path)

    def drain(self, client, stream, state, key="journal"):
        while self.ship(client, stream, state, key):
            pass

    def test_lines_arrive_in_order_and_the_position_is_saved(self):
        client, state, s = FakeLogs(), {}, ls.Stream("i-x/journal")
        for i in range(25_000):
            s.put(1000 + i, f"line {i}", f"c{i}")
        self.drain(client, s, state)
        self.assertEqual(client.streams["i-x/journal"], [f"line {i}" for i in range(25_000)])
        with open(self.state_path) as f:
            self.assertEqual(json.load(f), {"journal": "c24999"})

    def test_a_missing_stream_is_created(self):
        client, s = FakeLogs(), ls.Stream("i-x/cloud-init")
        s.put(1, "hello", 5)
        self.assertTrue(self.ship(client, s, {}, "cloud-init"))
        self.assertEqual(client.streams["i-x/cloud-init"], ["hello"])

    def test_an_out_of_order_timestamp_is_clamped_not_refused(self):
        client, s = FakeLogs(), ls.Stream("x")
        client.create_log_stream(logGroupName="g", logStreamName="x")
        for ms, text in ((50, "a"), (40, "b"), (60, "c")):
            s.put(ms, text, text)
        self.drain(client, s, {})
        self.assertEqual(client.streams["x"], ["a", "b", "c"])

    def test_a_batch_never_spans_more_than_a_day(self):
        client, s = FakeLogs(), ls.Stream("x")
        client.create_log_stream(logGroupName="g", logStreamName="x")
        day = 24 * 3600 * 1000
        base = int(time.time() * 1000) - 2 * day
        for i, ms in enumerate((base, base + 1, base + day, base + day + 1)):
            s.put(ms, f"l{i}", i)
        self.drain(client, s, {})
        self.assertEqual(client.streams["x"], ["l0", "l1", "l2", "l3"])
        self.assertEqual(client.calls, 2)

    def test_a_refused_send_keeps_the_batch_until_it_is_accepted(self):
        client = FakeLogs(fail=["ThrottlingException", "AccessDeniedException", "ServiceUnavailableException"])
        state, s = {}, ls.Stream("x")
        client.create_log_stream(logGroupName="g", logStreamName="x")
        for i in range(3):
            s.put(i, f"l{i}", i)
        self.drain(client, s, state)
        self.assertEqual(client.streams["x"], ["l0", "l1", "l2"])
        self.assertEqual(state, {"journal": 2})

    def test_an_invalid_batch_is_skipped_and_the_next_one_is_sent(self):
        client, state, s = FakeLogs(fail=["InvalidParameterException"]), {}, ls.Stream("x")
        client.create_log_stream(logGroupName="g", logStreamName="x")
        s.put(0, "bad", "c0")
        self.assertTrue(self.ship(client, s, state))
        s.put(1, "good", "c1")
        self.drain(client, s, state)
        self.assertEqual(client.streams["x"], ["good"])
        self.assertEqual(state, {"journal": "c1"})

    def test_a_full_queue_makes_the_reader_wait_and_loses_nothing(self):
        client, s = FakeLogs(), ls.Stream("x", max_bytes=100 * 40)
        client.create_log_stream(logGroupName="g", logStreamName="x")
        reader = threading.Thread(target=lambda: [s.put(i, f"line {i:05d}", i) for i in range(1000)])
        reader.start()
        wait_for(lambda: len(s.lines) >= 100, "the queue to fill")
        self.assertTrue(reader.is_alive(), "the reader should wait on a full queue")
        while reader.is_alive() or s.lines:
            self.ship(client, s, {})
        self.assertEqual(client.streams["x"], [f"line {i:05d}" for i in range(1000)])

    def test_a_wrong_host_clock_loses_no_events(self):
        client, s = FakeLogs(), ls.Stream("x")
        client.create_log_stream(logGroupName="g", logStreamName="x")
        now = int(time.time() * 1000)
        for i, ms in enumerate((now - 30 * 24 * 3600 * 1000, now, now + 3 * 3600 * 1000)):
            s.put(ms, f"l{i}", i)
        self.drain(client, s, {})
        self.assertEqual(client.rejected, 0)
        self.assertEqual(client.streams["x"], ["l0", "l1", "l2"])

    def test_stopping_cuts_a_retry_wait_short_and_keeps_the_batch(self):
        class Down(FakeLogs):
            def put_log_events(self, **kw):
                self.calls += 1
                raise ClientError("ServiceUnavailableException")
        client, s = Down(), ls.Stream("x")
        s.put(1, "kept", 1)
        waiting = threading.Event()

        def wait_watched(seconds):
            waiting.set()
            real_wait(seconds)

        ls.wait, ls.RETRY_FIRST = wait_watched, 60.0
        result = []
        try:
            t = threading.Thread(target=lambda: result.append(
                ls.ship_once(client, "g", s, {}, "journal", os.path.join(self.dir.name, "st"))))
            t.start()
            wait_for(waiting.is_set, "the retry wait")
            ls.stopping.set()
            t.join(10)
            self.assertFalse(t.is_alive(), "a retry wait must end when the service stops")
        finally:
            ls.stopping.clear()
            ls.wait, ls.RETRY_FIRST = (lambda x: time.sleep(min(x, 0.01))), 1.0
        self.assertEqual(result, [False])
        self.assertEqual([t for _, t, _ in s.lines], ["kept"])

    def test_a_batch_given_back_keeps_each_lines_own_position(self):
        s = ls.Stream("x")
        for i in range(3):
            s.put(i, f"l{i}", f"c{i}")
        s.give_back(s.take())
        self.assertEqual([p for _, _, p in s.lines], ["c0", "c1", "c2"])

    def test_a_long_line_is_cut(self):
        client, s = FakeLogs(), ls.Stream("x")
        client.create_log_stream(logGroupName="g", logStreamName="x")
        s.put(1, "x" * 300_000, 1)
        self.drain(client, s, {})
        self.assertEqual(len(client.streams["x"][0]), ls.LINE_MAX)


class JournalTests(unittest.TestCase):
    def test_the_first_start_reads_the_whole_boot_with_long_fields(self):
        args = ls.journal_args(None)
        self.assertIn("--no-tail", args, "--follow alone starts at the last 10 entries")
        self.assertIn("--all", args, "fields over 4096 bytes come out as null without --all")
        self.assertIn("--boot", args)
        self.assertFalse(any(a.startswith("--after-cursor") for a in args))
        self.assertIn("--after-cursor=abc", ls.journal_args("abc"))

    def test_a_journal_entry_becomes_one_line(self):
        raw = json.dumps({"MESSAGE": "hello", "_SYSTEMD_UNIT": "fcvm-fleet-agent.service",
                          "__REALTIME_TIMESTAMP": "1700000000123456", "__CURSOR": "s=1"})
        self.assertEqual(ls.journal_line(raw), (1700000000123, "fcvm-fleet-agent.service: hello", "s=1"))
        null = json.dumps({"MESSAGE": None, "SYSLOG_IDENTIFIER": "kernel",
                           "__REALTIME_TIMESTAMP": "1000", "__CURSOR": "s=2"})
        self.assertEqual(ls.journal_line(null)[1], "kernel: ")
        raw_bytes = json.dumps({"MESSAGE": [104, 105, 255], "_COMM": "x", "__REALTIME_TIMESTAMP": "1000"})
        self.assertEqual(ls.journal_line(raw_bytes)[1], "x: hi�")
        self.assertIsNone(ls.journal_line("not json"))

    def test_the_arguments_read_a_real_journal_from_its_first_entry(self):
        if subprocess.run(["journalctl", "--version"], capture_output=True).returncode != 0:
            self.skipTest("no journalctl here")
        args = [a for a in ls.journal_args(None) if a != "--follow"] + ["--user", "--lines=all"]
        first = subprocess.run(args[:1] + ["--boot", "--output=json", "--no-pager", "--user", "-n", "+1"],
                               capture_output=True, text=True).stdout.splitlines()[:1]
        if not first:
            self.skipTest("no journal entries readable here")
        got = subprocess.run(args, capture_output=True, text=True, timeout=120).stdout.splitlines()
        self.assertEqual(json.loads(got[0])["__CURSOR"], json.loads(first[0])["__CURSOR"])


class FileTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.path = os.path.join(self.dir.name, "cloud-init-output.log")
        self.stop = threading.Event()

    def tearDown(self):
        self.stop.set()
        self.dir.cleanup()

    def follow(self, saved):
        s = ls.Stream("x")
        threading.Thread(target=ls.file_lines, args=(s, self.path, saved, self.stop), daemon=True).start()
        return s

    def texts(self, s):
        return [t for _, t, _ in s.lines]

    def test_a_followed_file_resumes_at_its_saved_offset(self):
        with open(self.path, "w") as f:
            f.write("one\ntwo\n")
        s = self.follow({})
        wait_for(lambda: len(s.lines) >= 2, "two lines")
        self.assertEqual(self.texts(s), ["one", "two"])
        saved = s.lines[0][2]
        self.assertEqual(saved["offset"], 4)
        s2 = self.follow(saved)
        wait_for(lambda: len(s2.lines) >= 1, "the line after the offset")
        self.assertEqual(self.texts(s2), ["two"])

    def test_a_rotated_file_is_read_from_its_start(self):
        with open(self.path, "w") as f:
            f.write("old one\nold two\n")
        s = self.follow({})
        wait_for(lambda: len(s.lines) >= 2, "the old file")
        os.rename(self.path, self.path + ".1")
        with open(self.path, "w") as f:
            f.write("new\n")
        wait_for(lambda: len(s.lines) >= 3, "the new file")
        self.assertEqual(self.texts(s), ["old one", "old two", "new"])
        # A restart with the old file's position reads the new file from its start.
        s2 = self.follow(s.lines[1][2])
        wait_for(lambda: len(s2.lines) >= 1, "the new file after a restart")
        self.assertEqual(self.texts(s2), ["new"])


    def test_a_line_without_an_end_is_cut_and_nothing_is_lost(self):
        body = b"y" * (2 * ls.LINE_MAX + 100) + b"\nnext\n"
        with open(self.path, "wb") as f:
            f.write(body)
        s = self.follow({})
        wait_for(lambda: s.lines and s.lines[-1][1] == "next", "the line after the long one")
        texts = self.texts(s)
        self.assertTrue(all(len(t.encode()) <= ls.LINE_MAX for t in texts))
        self.assertEqual("".join(texts[:-1]), "y" * (2 * ls.LINE_MAX + 100))
        self.assertEqual(s.lines[-1][2]["offset"], len(body))

    def test_a_cut_never_splits_a_character(self):
        body = b"a" * (ls.LINE_MAX - 1) + "é".encode() + b"tail\nnext\n"
        with open(self.path, "wb") as f:
            f.write(body)
        s = self.follow({})
        wait_for(lambda: s.lines and s.lines[-1][1] == "next", "the line after the cut one")
        texts = self.texts(s)
        self.assertNotIn("\ufffd", "".join(texts))
        self.assertEqual("".join(texts[:-1]), "a" * (ls.LINE_MAX - 1) + "étail")
        self.assertEqual(s.lines[0][2]["offset"], ls.LINE_MAX - 1)
        self.assertEqual(s.lines[-1][2]["offset"], len(body))

    def test_a_tail_rotated_while_the_service_was_down_is_shipped_first(self):
        with open(self.path, "w") as f:
            f.write("one\ntwo\nthree\n")
        saved = {"inode": os.stat(self.path).st_ino, "offset": 4}  # "one" was accepted
        os.rename(self.path, self.path + ".1")
        with open(self.path, "w") as f:
            f.write("new\n")
        s = self.follow(saved)
        wait_for(lambda: len(s.lines) >= 3, "the old tail and the new file")
        self.assertEqual(self.texts(s), ["two", "three", "new"])


class RecipeTests(unittest.TestCase):
    def test_both_build_phases_install_and_enable_the_shipper(self):
        build = (AMI / "host/build.sh").read_text()
        prep = build.split("\nprep)\n", 1)[1].split("\nbuild)\n", 1)[0]
        bake = build.split("\nbake)\n", 1)[1]
        for name, phase in (("prep", prep), ("bake", bake)):
            with self.subTest(phase=name):
                self.assertIn('"$HERE/log-ship.py"', phase)
                self.assertIn('"$HERE/fcvm-fleet-log-ship.service"', phase)
                self.assertRegex(phase, r"systemctl enable [^\n]*fcvm-fleet-log-ship\.service")
        self.assertIn("rm -f /var/lib/fcvm-fleet/log-ship.json", bake, "an image must not carry a position")

    def test_the_unit_runs_only_where_a_launch_named_the_log_group(self):
        unit = (AMI / "host/fcvm-fleet-log-ship.service").read_text()
        self.assertIn("ConditionPathExists=/etc/fcvm-fleet/log.env", unit)
        self.assertIn("EnvironmentFile=/etc/fcvm-fleet/log.env", unit)
        self.assertIn("ExecStart=/usr/bin/python3 /usr/local/lib/fcvm-fleet/log-ship.py", unit)


if __name__ == "__main__":
    unittest.main()
