"""Unit tests for potatobench.py's bookkeeping: python3 -m unittest fleet/potato/bench/test_potatobench.py"""
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import potatobench as pb  # noqa: E402

ZERO = "00" * 32


class Bookkeeping(unittest.TestCase):
    def test_every_cycle_has_its_own_round(self):
        # a player visited twice must not see the same (round, seq) and take it for a repeat
        balls = [pb.cycle_ball(i, "[a]:1", "[s]:2") for i in range(8)]
        self.assertEqual(len({(b["round"], b["seq"]) for b in balls}), 8)

    def test_a_catchs_hold_comes_from_its_seq(self):
        # 1000 ms shrinking a tenth a lap in a ring of 2: seq 2 opens lap 1
        self.assertEqual([pb.hold_at(1000, 100, 2, 2, s) for s in range(5)], [1000, 1000, 900, 900, 810])
        self.assertEqual(pb.hold_at(10, 500, 4, 2, 10), 4, "never below the floor")
        self.assertEqual(pb.hold_at(400, 100, 2, 2, 400), 2, "and the floor is reached")
        self.assertEqual(pb.hold_at(400, 100, 2, 2, 6), 291.6, "in microseconds, not whole ms")

    def test_a_catch_must_carry_the_stepped_chain(self):
        good = {"round": 1, "seq": 0, "colour": 4, "counter": 1, "chain": pb.chain_step(ZERO, 1, 0, 4)}
        self.assertTrue(pb.catch_ok(3, 0, ZERO, good))
        self.assertFalse(pb.catch_ok(3, 0, ZERO, dict(good, chain="11" * 32)), "the right colour and counter, a wrong chain")
        self.assertFalse(pb.catch_ok(3, 0, ZERO, dict(good, colour=5)))

    def test_the_hosts_cpu_time_is_the_sum_of_its_cpus_run_times(self):
        text = ("version 17\ntimestamp 4298790027\ncpu0 0 0 0 0 0 0 42000000 9 1\n"
                "domain0 MC ffffffff 0 0 0 0 0 0 77\ncpu1 0 0 0 0 0 0 1500000 5 2\n")
        self.assertEqual(pb.host_cpu_ms(text), 43.5)

    def test_an_answer_is_decoded(self):
        self.assertTrue(pb.reply_ok(b'{"type":"ok"}\n'))
        self.assertFalse(pb.reply_ok(b'{"type":"refused","reason":"ok"}'))
        self.assertFalse(pb.reply_ok(b"ok"))


    def test_a_round_that_ends_without_a_drop_keeps_its_record(self):
        # a ring of 2 at 1000 ms: catches 0 to 2 close lap 0, catches 0 to 3 close lap 1 (900 ms)
        def summary(seqs, after=(), failed=(), **done):
            def c(s):
                return {"type": "caught", "round": 1, "size": 2, "seq": s, "proof_ok": s not in failed}
            rows = [c(s) for s in seqs]
            rows.append({"type": "size_done", "size": 2, "start_hold_ms": 1000, **done})
            rows += [c(s) for s in after]
            with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False) as f:
                f.write("".join(json.dumps(r) + "\n" for r in rows))
            try:
                out = subprocess.run([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "ladder_summary.py"), f.name],
                                     check=True, capture_output=True, text=True).stdout
            finally:
                os.unlink(f.name)
            return json.loads(out)["record_hold_ms"]
        self.assertEqual(summary([0, 1, 2], reason="timeout"), 1000)
        self.assertEqual(summary([0, 1, 2, 3], reason="timeout"), 900)
        self.assertIsNone(summary([0], reason="timeout"), "no lap completed")
        self.assertEqual(summary([0, 1, 2, 3], reason="dropped", lap=2), 900, "a drop names its lap")
        self.assertEqual(summary([0, 1, 2], after=[3], reason="timeout"), 1000, "a catch after the round ended")
        self.assertEqual(summary([0, 1, 3, 2], failed=[2], reason="colour"), 1000, "seq 3 is past a failed catch")
        self.assertEqual(summary([0, 1, 3], reason="timeout"), 1000, "seq 3 is past a missing catch")

    def test_an_arm_without_a_player_is_refused(self):
        arms = pb.parse_arms(["trial=FCVM_BIN=/example/fcvm"])
        pb.require_a_player_per_arm(2, arms)
        with self.assertRaisesRegex(SystemExit, "trial"):
            pb.require_a_player_per_arm(1, arms)

    def test_a_burst_compares_only_trials_whose_sleeps_are_its_own(self):
        # each trial sleeps the VMs the trial before woke: with two arms, trials 0 and 1 are
        # arm 0, 2 and 3 arm 1; trial 2 sleeps arm 0's VMs, so only 1 and 3 are compared
        self.assertEqual([pb.burst_arm(i, 2) for i in range(5)],
                         [(0, False), (0, True), (1, False), (1, True), (0, False)])

class Hello(unittest.TestCase):
    def test_a_player_whose_fcvm_exits_fails_at_once_with_its_status(self):
        # a player whose fcvm exits before it says hello (a refused preflight) must not be
        # waited for until the hello's timeout, which is 600 s for a boot
        import asyncio
        import time

        async def run(out):
            os.makedirs(os.path.join(out, "logs"))
            p = pb.Player(0, "2001:db8::/80", out)
            with open(p.logpath("run"), "w") as f:
                f.write("2026-01-01T00:00:00.000000Z ERROR fcvm: Error: routed mode preflight check failed\n")
            p.proc = await asyncio.create_subprocess_exec("sh", "-c", "exit 3")
            t = time.monotonic()
            with self.assertRaises(RuntimeError) as e:
                await p.hello(5)
            self.assertLess(time.monotonic() - t, 4)
            self.assertIn("status 3", str(e.exception))
            self.assertIn("preflight check failed", str(e.exception))

        with tempfile.TemporaryDirectory() as out:
            asyncio.run(run(out))

    def test_a_wake_whose_fcvm_exits_leaves_no_probe_running(self):
        import asyncio

        async def run(out):
            os.makedirs(os.path.join(out, "logs"))
            p = pb.Player(0, "2001:db8::/80", out)
            with self.assertRaises(RuntimeError):
                await p.wake(env=dict(os.environ, FCVM_BIN="false"))
            return [t for t in asyncio.all_tasks() if t is not asyncio.current_task() and not t.done()]

        with tempfile.TemporaryDirectory() as out:
            self.assertEqual(asyncio.run(run(out)), [])

    def test_a_hello_that_arrives_is_returned(self):
        import asyncio

        async def run(out):
            p = pb.Player(0, "2001:db8::/80", out)
            p.proc = await asyncio.create_subprocess_exec("sleep", "30")
            p.hellos.put_nowait((1.0, {"colour": 2}))
            try:
                self.assertEqual(await p.hello(5), (1.0, {"colour": 2}))
            finally:
                p.proc.kill()
                await p.proc.wait()

        with tempfile.TemporaryDirectory() as out:
            asyncio.run(run(out))


class LadderWakeFailure(unittest.TestCase):
    """A round whose first wakes fail ends at once, says why, and sends no ball to wait for."""

    def game(self):
        from types import SimpleNamespace
        a = SimpleNamespace(hold=100, shrink=100, min_hold=10, flight=100, round_secs=5, margin=150,
                            first_wake_ms=1500)
        return pb.Game(SimpleNamespace(players=[]), a, open(os.devnull, "w"))

    def test_a_failed_first_wake_puts_its_error_in_the_round_result(self):
        import asyncio
        from types import SimpleNamespace

        async def refuse(**_):
            raise RuntimeError("potato-0: fcvm exited with status 1 before it said hello")

        p = SimpleNamespace(k=0, phase="asleep", colour=0, counter=0, chain=ZERO, wake=refuse,
                            addr="2001:db8::1000", ball_addr=lambda: "[2001:db8::1000]:7070")
        res = asyncio.run(self.game().play([p], 1))
        self.assertEqual(res["reason"], "wake_failed")
        self.assertIn("status 1", res["error"])

    def test_a_round_that_sent_no_ball_does_not_wait_for_it_to_land(self):
        import asyncio
        import time

        async def run():
            g = self.game()
            g.round = {"id": 1, "n": 4, "hold": 100, "tasks": set(), "landed": asyncio.Event(), "ball_sent": False}
            t = time.monotonic()
            await asyncio.wait_for(g.quiesce([]), 5)
            return time.monotonic() - t

        self.assertLess(asyncio.run(run()), 2)


class LadderExit(unittest.TestCase):
    def test_a_ladder_whose_round_failed_to_wake_exits_with_the_error(self):
        # the round's players are put back to sleep (quiesce) and the command then fails with the
        # wake's error, instead of going on to the next size and exiting 0
        import asyncio
        from types import SimpleNamespace
        from unittest import mock

        calls = []

        class FakeHost:
            def __init__(self, out, n, prefix):
                async def nothing():
                    return None
                self.players = [SimpleNamespace(k=k, boot=nothing, sleep=nothing) for k in range(n)]

            async def start(self):
                calls.append("start")

        class FakeGame:
            def __init__(self, host, a, rec):
                pass

            async def watch(self, p):
                return None

            async def play(self, ring, rnd):
                calls.append(f"play {len(ring)}")
                return {"reason": "wake_failed", "player": 0, "error": "potato-0: fcvm exited with status 1"}

            async def quiesce(self, ring):
                calls.append("quiesce")

        with tempfile.TemporaryDirectory() as out:
            a = SimpleNamespace(out=out, sizes=[2, 4], parallel=8, budget=0, hold=100, min_hold=10, start_floor=0)
            with mock.patch.object(pb, "Host", FakeHost), mock.patch.object(pb, "Game", FakeGame), \
                    mock.patch.object(pb, "host_prefix", lambda: "2001:db8::/80"):
                with self.assertRaises(SystemExit) as e:
                    asyncio.run(pb.cmd_ladder(a))
        self.assertIn("status 1", str(e.exception.code))
        self.assertEqual(calls, ["start", "play 2", "quiesce"])


def kill_quietly(pid):
    try:
        os.kill(pid, 9)
    except ProcessLookupError:
        pass


BOUND_POLLS = 1200  # 60 s hang guard at 50 ms


class FailedStart(unittest.TestCase):
    """Every player's fcvm exits at once (a refused routed preflight): the bench must say so and exit."""

    BOUND = 60  # a hang guard, not a timing assumption: the fixed bench exits in well under a second

    def run_burst(self, forwarding):
        with tempfile.TemporaryDirectory() as d:
            fake = os.path.join(d, "fcvm")
            started = os.path.join(d, "started")
            with open(fake, "w") as f:
                f.write(f"#!/bin/sh\n: > {started}\n"
                        "echo '2026-12-09T00:00:00.000000Z ERROR fcvm: routed mode preflight check failed' >&2\n"
                        "exit 1\n")
            os.chmod(fake, 0o755)
            fwd = os.path.join(d, "forwarding")
            with open(fwd, "w") as f:
                f.write(forwarding)
            env = dict(os.environ, FCVM=fake, POTATO_PREFIX="fd99::/80", POTATO_REPORT_PORT="0",
                       POTATO_SINK_PORT="0", POTATO_IPV6_FORWARDING_PATH=fwd)
            try:
                p = subprocess.run([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                                                 "potatobench.py"),
                                    "burst", "--concurrency", "64", "--trials", "2", os.path.join(d, "out")],
                                   env=env, capture_output=True, text=True, timeout=self.BOUND)
            except subprocess.TimeoutExpired:
                self.fail(f"burst still running {self.BOUND} s after every player's fcvm exited")
            return p, os.path.exists(started)

    def test_burst_exits_with_the_first_players_error_when_every_fcvm_fails(self):
        # The old hang needs boots mid-spawn when the first one fails: many players, and twice.
        for attempt in range(2):
            p, _ = self.run_burst("1\n")
            self.assertNotEqual(p.returncode, 0, f"attempt {attempt}")
            self.assertIn("fcvm exited with status 1 before it said hello", p.stderr)
            self.assertIn("routed mode preflight check failed", p.stderr)

    def test_burst_refuses_before_any_player_starts_when_ipv6_forwarding_is_off(self):
        p, started = self.run_burst("0\n")
        self.assertNotEqual(p.returncode, 0)
        self.assertIn("sysctl -w net.ipv6.conf.all.forwarding=1", p.stderr)
        self.assertIn("forwarding", p.stderr)
        self.assertFalse(started, "a player's fcvm was started")

    def test_a_failure_stops_the_players_that_are_still_running(self):
        with tempfile.TemporaryDirectory() as d:
            fake = os.path.join(d, "fcvm")
            with open(fake, "w") as f:
                f.write(f"#!/bin/sh\n"
                        f"if [ \"$(echo $@ | grep -c 'POTATO_PLAYER=0 ')\" = 1 ]; then\n"
                        f"  n=0; while [ $(ls {d}/pid.* 2>/dev/null | wc -l) -lt 3 ] && [ $n -lt 300 ]; do n=$((n+1)); sleep 0.05; done\n"
                        "  echo '2026-12-09T00:00:00.000000Z ERROR fcvm: boom' >&2; exit 1\n"
                        "fi\n"
                        f"echo $$ > {d}/pid.$$\nexec sleep 300\n")
            os.chmod(fake, 0o755)
            fwd = os.path.join(d, "forwarding")
            with open(fwd, "w") as f:
                f.write("1\n")
            env = dict(os.environ, FCVM=fake, POTATO_PREFIX="fd99::/80", POTATO_REPORT_PORT="0",
                       POTATO_SINK_PORT="0", POTATO_IPV6_FORWARDING_PATH=fwd)
            p = subprocess.run([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)),
                                                             "potatobench.py"),
                                "burst", "--concurrency", "2", "--trials", "2", os.path.join(d, "out")],
                               env=env, capture_output=True, text=True, timeout=self.BOUND)
            pids = [int(n.split(".")[1]) for n in os.listdir(d) if n.startswith("pid.")]

            for pid in pids:
                self.addCleanup(kill_quietly, pid)
            self.assertNotEqual(p.returncode, 0)
            self.assertGreaterEqual(len(pids), 3)
            alive = []
            for pid in pids:
                # SIGTERM was sent; wait for the exit itself (a hang guard, not a timing assumption)
                for _ in range(BOUND_POLLS):
                    try:
                        os.kill(pid, 0)
                    except ProcessLookupError:
                        break
                    time.sleep(0.05)
                else:
                    alive.append(pid)
            self.assertEqual(alive, [], "player processes still running after the bench exited")

    def test_a_successful_run_exits_even_when_a_leftover_task_ignores_its_cancel(self):
        code = ("import asyncio, sys; sys.argv = ['x', 'burst', sys.argv[1]]; import potatobench as pb\n"
                "async def stubborn():\n"
                "    while True:\n"
                "        try:\n            await asyncio.sleep(3600)\n"
                "        except asyncio.CancelledError:\n            pass\n"
                "async def broken_teardown():\n"
                "    try:\n        await asyncio.sleep(3600)\n"
                "    finally:\n        raise RuntimeError('teardown failed')\n"
                "class P:\n    pass\n"
                "async def ok(a):\n"
                "    asyncio.create_task(stubborn()); asyncio.create_task(broken_teardown())\n"
                "    p = P(); p.proc = await asyncio.create_subprocess_exec('sh', '-c', 'echo $$ > ' + a.out + '.pid; exec sleep 300', start_new_session=True, stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)\n"
                "    pb.STARTED.append(p)\n"
                "    import os\n"
                "    while not (os.path.exists(a.out + '.pid') and open(a.out + '.pid').read().strip()):\n"
                "        await asyncio.sleep(0.01)\n"
                "pb.require_ipv6_forwarding = lambda: None\n"
                "pb.cmd_burst = ok\n"
                "pb.main()\n")
        with tempfile.TemporaryDirectory() as d:
            p = subprocess.run([sys.executable, "-c", code, os.path.join(d, "out")], cwd=os.path.dirname(
                os.path.abspath(__file__)), env=dict(os.environ, POTATO_EXIT_GRACE="0.5"),
                capture_output=True, text=True, timeout=self.BOUND)
            pid = int(open(os.path.join(d, "out.pid")).read())
            self.addCleanup(kill_quietly, pid)
            self.assertEqual((p.returncode, p.stderr), (0, ""))
            for _ in range(BOUND_POLLS):
                try:
                    if open(f"/proc/{pid}/stat").read().split(")")[-1].split()[0] == "Z":
                        break
                except FileNotFoundError:
                    break
                time.sleep(0.05)
            else:
                self.fail("the player's process outlived the bench")

    def test_a_successful_run_leaves_stderr_empty_and_a_failure_prints_its_traceback(self):
        code = ("import asyncio, sys; out = sys.argv[1]; sys.argv = ['x', 'burst', out]; import potatobench as pb\n"
                "async def broken_teardown():\n"
                "    try:\n        await asyncio.sleep(3600)\n"
                "    finally:\n        raise RuntimeError('teardown failed')\n"
                "async def ok(a):\n    asyncio.create_task(asyncio.Event().wait())\n"
                "    if out.endswith('broken'):\n        asyncio.create_task(broken_teardown()); await asyncio.sleep(0)\n"
                "async def bad(a):\n    raise KeyError('missing')\n"
                "pb.require_ipv6_forwarding = lambda: None\n"
                "pb.cmd_burst = bad if out.endswith('bad') else ok\n"
                "pb.main()\n")
        here = os.path.dirname(os.path.abspath(__file__))
        with tempfile.TemporaryDirectory() as d:
            ok = subprocess.run([sys.executable, "-c", code, os.path.join(d, "ok")], cwd=here,
                                capture_output=True, text=True, timeout=self.BOUND)
            broken = subprocess.run([sys.executable, "-c", code, os.path.join(d, "broken")], cwd=here,
                                    capture_output=True, text=True, timeout=self.BOUND)
            bad = subprocess.run([sys.executable, "-c", code, os.path.join(d, "bad")], cwd=here,
                                 capture_output=True, text=True, timeout=self.BOUND)
        self.assertEqual((ok.returncode, ok.stderr), (0, ""))
        self.assertEqual((broken.returncode, broken.stderr), (0, ""), "a cancelled leftover's teardown error")
        self.assertEqual(bad.returncode, 1)
        self.assertIn("Traceback", bad.stderr)
        self.assertIn("KeyError", bad.stderr)


if __name__ == "__main__":
    unittest.main()
