#!/usr/bin/env python3
"""log-ship.py against a fake CloudWatch Logs client: batches, ordering, resume, drops."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
import time
import unittest

AMI = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("log_ship", AMI / "host/log-ship.py")
ls = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ls)


class NotFound(Exception):
    pass


class Exists(Exception):
    pass


class FakeLogs:
    class exceptions:
        ResourceNotFoundException = NotFound
        ResourceAlreadyExistsException = Exists

    def __init__(self, fail=0):
        self.streams = {}
        self.fail = fail

    def create_log_stream(self, logGroupName, logStreamName):
        if logStreamName in self.streams:
            raise Exists()
        self.streams[logStreamName] = []

    def put_log_events(self, logGroupName, logStreamName, logEvents):
        if self.fail:
            self.fail -= 1
            raise OSError("unreachable")
        if logStreamName not in self.streams:
            raise NotFound()
        ts = [e["timestamp"] for e in logEvents]
        assert ts == sorted(ts), "a batch must be in time order"
        assert len(logEvents) <= ls.BATCH_EVENTS
        assert sum(len(e["message"].encode()) + 26 for e in logEvents) <= 1_048_576
        self.streams[logStreamName].extend(e["message"] for e in logEvents)


class ShipTests(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.state_path = os.path.join(self.dir.name, "state.json")
        ls.time.sleep = lambda s: None  # no waiting in retries

    def tearDown(self):
        ls.time.sleep = time.sleep
        self.dir.cleanup()

    def drain(self, client, stream, state, key):
        while ship_once(client, stream, state, key, self.state_path):
            pass

    def test_lines_arrive_in_order_and_the_position_is_saved(self):
        client, state, s = FakeLogs(), {}, ls.Stream("i-x/journal")
        for i in range(25_000):
            s.put(1000 + i, f"line {i}", f"c{i}")
        self.drain(client, s, state, "journal")
        self.assertEqual(client.streams["i-x/journal"], [f"line {i}" for i in range(25_000)])
        self.assertEqual(json.load(open(self.state_path)), {"journal": "c24999"})

    def test_a_missing_stream_is_created(self):
        client, s = FakeLogs(), ls.Stream("i-x/cloud-init")
        s.put(1, "hello", 5)
        self.assertTrue(ship_once(client, s, {}, "cloud-init", self.state_path))
        self.assertEqual(client.streams["i-x/cloud-init"], ["hello"])

    def test_an_out_of_order_timestamp_is_clamped_not_refused(self):
        client, s = FakeLogs(), ls.Stream("i-x/journal")
        client.create_log_stream(logGroupName="g", logStreamName=s.name)
        for ms, text in ((50, "a"), (40, "b"), (60, "c")):
            s.put(ms, text, text)
        self.drain(client, s, {}, "journal")
        self.assertEqual(client.streams[s.name], ["a", "b", "c"])

    def test_a_batch_that_cannot_be_sent_stays_queued_in_order(self):
        client, state, s = FakeLogs(fail=6), {}, ls.Stream("i-x/journal")
        client.create_log_stream(logGroupName="g", logStreamName=s.name)
        for i in range(3):
            s.put(i, f"l{i}", i)
        self.assertFalse(ship_once(client, s, state, "journal", self.state_path))
        self.assertEqual(state, {})
        self.drain(client, s, state, "journal")
        self.assertEqual(client.streams[s.name], ["l0", "l1", "l2"])
        self.assertEqual(state, {"journal": 2})

    def test_a_full_queue_drops_the_oldest_and_says_how_many(self):
        client, s = FakeLogs(), ls.Stream("i-x/journal")
        client.create_log_stream(logGroupName="g", logStreamName=s.name)
        for i in range(ls.QUEUE_MAX + 3):
            s.put(i, f"l{i}", i)
        self.drain(client, s, {}, "journal")
        got = client.streams[s.name]
        self.assertEqual(got[0], "[log-ship] 3 lines dropped while CloudWatch could not be reached")
        self.assertEqual(got[1], "l3")
        self.assertEqual(len(got), ls.QUEUE_MAX + 1)
        self.assertEqual(s.dropped, 0)

    def test_a_long_line_is_cut(self):
        client, s = FakeLogs(), ls.Stream("i-x/journal")
        client.create_log_stream(logGroupName="g", logStreamName=s.name)
        s.put(1, "x" * 300_000, 1)
        self.drain(client, s, {}, "journal")
        self.assertEqual(len(client.streams[s.name][0]), ls.LINE_MAX)

    def test_a_followed_file_resumes_at_its_saved_offset(self):
        path = os.path.join(self.dir.name, "cloud-init-output.log")
        with open(path, "w") as f:
            f.write("one\ntwo\n")
        s = ls.Stream("i-x/cloud-init")
        threading.Thread(target=ls.file_lines, args=(s, path, 0), daemon=True).start()
        deadline = time.monotonic() + 120
        while len(s.lines) < 2:
            self.assertLess(time.monotonic(), deadline, "the follower read nothing")
            time.sleep(0.01)
        self.assertEqual([t for _, t, _ in s.lines], ["one", "two"])
        offset = s.lines[0][2]
        self.assertEqual(offset, 4)
        s2 = ls.Stream("i-x/cloud-init")
        threading.Thread(target=ls.file_lines, args=(s2, path, offset), daemon=True).start()
        while len(s2.lines) < 1:
            self.assertLess(time.monotonic(), deadline, "the second follower read nothing")
            time.sleep(0.01)
        self.assertEqual([t for _, t, _ in s2.lines], ["two"])


def ship_once(client, stream, state, key, state_path):
    return ls.ship_once(client, "g", stream, state, key, state_path)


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

    def test_the_unit_runs_only_where_a_launch_named_the_log_group(self):
        unit = (AMI / "host/fcvm-fleet-log-ship.service").read_text()
        self.assertIn("ConditionPathExists=/etc/fcvm-fleet/log.env", unit)
        self.assertIn("EnvironmentFile=/etc/fcvm-fleet/log.env", unit)
        self.assertIn("ExecStart=/usr/bin/python3 /usr/local/lib/fcvm-fleet/log-ship.py", unit)


if __name__ == "__main__":
    unittest.main()
