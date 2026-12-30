"""box.py against a machine that fails where told to. Each case is a way a real run was lost."""
import json, os, sys, tempfile, threading, unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
import box


class FakeBox:
    """Answers as a machine does. `fails` maps a step to how many times it fails first."""

    def __init__(self, job, fails=(), owner=None, down=True, lose=False):
        self.job, self.fails, self.other, self.goes_down, self.lose = job, dict(fails), owner, down, lose
        self.launches, self.downs, self.steps, self.boots = 0, [], [], 0

    def owner(self): return "bench-t"

    def launch(self):
        self.launches += 1
        return {"slot": 3, "type": "metal", "ip": "192.0.2.1", "instance": "i-0"}

    def push(self, source, target): pass

    def pull(self):
        if "run" in self.steps:
            (self.job.dir / "results/run.log").write_text("" if self.failing("result") else "RUN-DONE\n")
            (self.job.dir / "results/exit").write_text("0")
        return True

    def failing(self, step):
        self.fails[step] = self.fails.get(step, 0) - 1
        return self.fails[step] >= 0

    def down(self):
        self.downs.append(self.job.state["instance"])
        return self.goes_down

    def ssh(self, command, log=None, timeout=0):
        if "bench/owner" in command:
            return 0, self.other or f"{self.owner()} {self.job.state['launched']}"
        if "uname -r" in command:
            return 0, "7.3.8-fcvm-0" if self.boots else "7.0.0-stock"
        if "boot_id" in command:
            return 0, str(self.boots)
        if "reboot" in command:
            self.boots += 1
        for step, words in {"setup": "bash bench/setup.sh 2", "build": "setup.sh build", "kernel": "setup.sh kernel", "store": "setup.sh store",
                            "smoke": "job.sh smoke", "run": "job.sh run"}.items():
            if words in command:
                self.steps.append(step)
                # A step that fails can still exit 0, and one that is not finished prints nothing.
                return 0, "" if self.failing(step) else f"{step.upper()}-DONE"
        return 0, ""


class BoxTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name) / "t"
        self.dir.mkdir()
        (self.dir / "job.toml").write_text('flavor = "kvm-192"\n[revs]\nold = "HEAD"\nnew = "HEAD"\n')
        (self.dir / "job.sh").write_text("echo CHECK-DONE\n")
        self.job = box.Job(self.dir)
        archive = patch.object(box, "archive")
        self.archive, _ = archive.get_original()
        archive.start()
        self.addCleanup(archive.stop)

    def drive(self, machine, repair=False, now=None):
        class Replaced(BaseException):
            """What `resume` does to a driver: ends it where it stands."""

        def sleep(_):
            if repair and self.job.state.get("status") == "HELD":
                raise Replaced
        self.machine = machine
        while True:
            try:
                return box.Driver(self.job, machine, sleep, now or (lambda: 1000)).drive()
            except Replaced:
                pass

    def test_a_run_goes_through_every_step_and_the_machine_goes_down(self):
        self.assertEqual(self.drive(FakeBox(self.job)), "DONE")
        self.assertEqual(self.machine.steps, ["setup", "build", "build", "kernel", "store", "smoke", "run"])
        self.assertEqual(self.machine.downs, ["i-0"])

    def test_a_failed_step_is_repaired_on_the_same_machine(self):
        for step in ("setup", "build", "kernel", "store", "smoke", "result"):
            with self.subTest(step):
                self.setUp()
                self.assertEqual(self.drive(FakeBox(self.job, {step: 1}), repair=True), "DONE")
                self.assertEqual((self.machine.launches, self.machine.downs), (1, ["i-0"]))

    def test_a_failure_nobody_repairs_takes_the_machine_down(self):
        self.assertEqual(self.drive(FakeBox(self.job, {"store": 9})), "FAILED")
        self.assertEqual(self.machine.downs, ["i-0"])
        self.assertIn("HELD store", self.job.log("driver").read_text())
        self.assertNotIn("run", self.machine.steps)

    def test_a_commands_output_is_in_its_log_while_it_runs(self):
        log = self.dir / "logs/step.log"
        log.write_text("before\n")
        # The command reads the log it is writing: "one" must be there already.
        self.assertEqual(box.sh(["sh", "-c", f"echo one; grep -c one {log}; echo two >&2"], log), (0, "one\n1\ntwo\n"))
        self.assertEqual(log.read_text(), "before\none\n1\ntwo\n")

    def test_the_whole_tree_is_archived(self):
        self.archive("HEAD", self.dir / "tree.tar")
        names = box.sh(["tar", "-tf", str(self.dir / "tree.tar")])[1].splitlines()
        self.assertIn("Cargo.toml", names)
        self.assertIn("src/main.rs", names)

    def test_another_jobs_machine_is_left_alone(self):
        self.assertEqual(self.drive(FakeBox(self.job, owner="bench-other 1")), "FAILED")
        self.assertEqual((self.machine.steps, self.machine.downs), ([], []))

    def test_a_machine_that_stays_up_is_said_so(self):
        self.assertEqual(self.drive(FakeBox(self.job, down=False)), "BOX STILL UP")

    def test_a_job_over_its_time_ends(self):
        times = iter([0] * 6 + [10**6] * 100)
        self.assertEqual(self.drive(FakeBox(self.job), now=lambda: next(times)), "FAILED")
        self.assertEqual(self.machine.downs, ["i-0"])

    def test_a_run_over_its_time_is_ended_and_its_results_kept(self):
        machine, clock = FakeBox(self.job), [1000]
        pulls = []
        machine.pull = lambda: pulls.append(clock[0]) or True  # reachable, and never finished
        self.job.conf["max_minutes"] = 5
        def sleep(seconds):
            clock[0] += seconds
            self.assertLess(clock[0], 10**4, "the run was never ended")
        self.assertEqual(box.Driver(self.job, machine, sleep, lambda: clock[0]).drive(), "FAILED")
        self.assertEqual(machine.downs, ["i-0"])
        self.assertLessEqual(clock[0], 1000 + 6 * 60)
        self.assertIn("over the job's 5 minutes", self.job.state["why"])

    def test_a_repaired_job_reaches_the_machine_before_the_run_is_tried_again(self):
        machine, sent = FakeBox(self.job, {"result": 1}), []
        machine.push = lambda source, target: sent.append((Path(source).name, tuple(machine.steps)))
        self.assertEqual(self.drive(machine, repair=True), "DONE")
        self.assertIn(("job.sh", tuple(machine.steps[:-1])), sent)
        self.assertEqual(machine.steps[-2:], ["run", "run"])

    def test_a_restarted_driver_goes_on_with_the_same_machine(self):
        self.job.note(phase="store", slot=3, ip="192.0.2.1", instance="i-0", launched=1000)
        self.assertEqual(self.drive(FakeBox(self.job)), "DONE")
        self.assertEqual((self.machine.launches, self.machine.steps), (0, ["store", "smoke", "run"]))

    def test_wait_ends_when_the_driver_dies_without_a_word(self):
        self.job.note(status="RUNNING", driver=[os.getpid(), "0"])
        self.assertEqual(box.wait(self.job, every=0), "DRIVER GONE")

    def test_wait_ends_when_the_job_is_held(self):
        self.job.note(status="RUNNING", driver=[os.getpid(), box.started(os.getpid())])
        threading.Timer(0.1, lambda: self.job.note(status="HELD", why="x")).start()
        self.assertEqual(box.wait(self.job, every=0.01), "HELD")

    def test_nothing_is_launched_when_the_check_fails(self):
        (self.dir / "job.sh").write_text("echo no such option\n")
        with patch.object(box, "sh", wraps=box.sh) as ran:
            self.assertEqual(box.main(["box.py", "start", str(self.dir)]), 1)
        self.assertFalse([c for c in ran.call_args_list if c.args[0][0] in ("pbox", "systemctl")])

    def test_a_running_job_is_not_started_twice(self):
        self.job.note(status="RUNNING")
        self.assertEqual(box.main(["box.py", "start", str(self.dir)]), 1)
        self.assertEqual(self.job.state["status"], "RUNNING")


if __name__ == "__main__":
    unittest.main()
