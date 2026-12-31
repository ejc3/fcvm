"""box.py against a machine that fails where told to. Each case is a way a real run was lost."""
import json, os, select, signal, sys, tempfile, threading, unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).parent))
import box


class FakeBox:
    """Answers as a machine does. `fails` maps a step to how many times it fails first."""

    def __init__(self, job, fails=(), owner=None, down=True, lose=False):
        self.job, self.fails, self.other, self.goes_down, self.lose = job, dict(fails), owner, down, lose
        self.launches, self.downs, self.steps, self.boots, self.going, self.release = 0, [], [], 0, False, "7.3.8-fcvm-0"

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
        if "echo GOING" in command:
            return 0, "GOING" if self.going else ""
        if "rm -f bench/results" in command:
            self.going = False
        if "uname -r" in command:
            return 0, self.release if self.boots else "7.0.0-stock"
        if "boot_id" in command:
            return 0, str(self.boots)
        if "reboot" in command:
            self.boots += 1
        for step, words in {"setup": "bash bench/setup.sh 2", "build": "setup.sh build", "kernel": "setup.sh kernel", "own": "job.sh kernel", "store": "setup.sh store",
                            "smoke": "job.sh smoke", "run": "job.sh run"}.items():
            if words in command:
                self.steps.append(step)
                self.going = step == "run"
                # A step that fails can still exit 0, and one that is not finished prints nothing.
                return 0, "" if self.failing(step) else f"{'KERNEL' if step == 'own' else step.upper()}-DONE"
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

    def test_a_job_can_bring_its_own_kernel(self):
        self.job.conf.update(kernel="job", revs={})
        for release, end, steps in (("7.5.0-bench", "DONE", ["store", "smoke", "run"]), ("7.0.0-stock", "FAILED", [])):
            with self.subTest(release):
                machine = FakeBox(self.job)
                machine.release = release
                self.assertEqual(self.drive(machine), end)
                self.assertEqual(machine.steps, ["setup", "own", *steps])
                self.setUp()
                self.job.conf.update(kernel="job", revs={})

    def test_a_failed_step_is_repaired_on_the_same_machine(self):
        for step in ("setup", "build", "kernel", "store", "smoke", "result"):
            with self.subTest(step):
                self.setUp()
                self.assertEqual(self.drive(FakeBox(self.job, {step: 1}), repair=True), "DONE")
                self.assertEqual((self.machine.launches, self.machine.downs), (1, ["i-0"]))

    def test_a_job_can_give_its_smoke_test_more_time(self):
        machine, given = FakeBox(self.job), {}
        real = machine.ssh
        def ssh(command, log=None, timeout=0):
            given[command] = timeout
            return real(command, log, timeout)
        machine.ssh = ssh
        self.job.conf["smoke_minutes"] = 45
        self.assertEqual(self.drive(machine), "DONE")
        self.assertEqual([t for c, t in given.items() if "job.sh smoke" in c], [45 * 60])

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

    def test_a_machine_from_an_interrupted_launch_is_found_again(self):
        """pbox answers from a table; the first driver ends while `pbox up` is still working."""
        calls = []
        def pbox(argv, log=None, timeout=None):
            calls.append(argv)
            if argv[1] == "status":
                return 0, "state:  down" if "up" not in [c[1] for c in calls] else "state:  RUNNING at 192.0.2.1"
            if len([c for c in calls if c[1] == "up"]) == 1:
                raise KeyboardInterrupt
            return 0, "running box=8 region=r az=z type=metal ip=192.0.2.1 id=i-7 work=persistent"
        self.job.conf["args"] = ["--local-nvme"]
        with patch.object(box, "sh", pbox):
            with self.assertRaises(KeyboardInterrupt):
                box.Box(self.job).launch()
            found = box.Box(self.job).launch()
        self.assertEqual((found["slot"], found["instance"], found["ip"]), (8, "i-7", "192.0.2.1"))
        self.assertNotIn("--local-nvme", calls[-1])  # pbox refuses that flag on a machine that is already up

    def test_a_machine_without_an_address_gets_one_on_resume(self):
        machine, asked = FakeBox(self.job), []
        machine.launch = lambda: {"slot": 3, "type": "metal", "ip": None, "instance": "i-0"}
        def find(slot):
            asked.append(slot)
            return {"ip": "192.0.2.1", "instance": "i-0"} if len(asked) > 1 else None
        machine.find = find
        self.assertEqual(self.drive(machine, repair=True), "DONE")

    def test_a_copy_cut_short_is_not_read(self):
        machine, whole = FakeBox(self.job), []
        def pull():
            if "run" not in machine.steps:
                return True
            (self.job.dir / "results/exit").write_text("0")
            whole.append(1)
            if len(whole) < 3:
                return False  # the exit status came, the log did not
            (self.job.dir / "results/run.log").write_text("RUN-DONE\n")
            return True
        machine.pull = pull
        self.assertEqual(self.drive(machine), "DONE")

    def test_a_file_removed_while_it_was_copied_is_not_a_lost_machine(self):
        # A running measurement deletes its own logs, and rsync exits 24 for a file that vanished.
        machine = box.Box(self.job)
        self.job.note(ip="192.0.2.1")
        for code, copied in ((0, True), (24, True), (23, False), (255, False)):
            with patch.object(box, "sh", return_value=(code, "")):
                self.assertIs(machine.pull(), copied, code)

    def test_results_that_cannot_be_copied_are_not_done(self):
        machine = FakeBox(self.job)
        real, after = machine.pull, []
        def pull():
            if self.job.state["phase"] == "run" and (self.job.dir / "results/exit").exists():
                after.append(1)
                return False
            return real()
        machine.pull = pull
        self.assertEqual(self.drive(machine), "FAILED")
        self.assertGreater(len(after), 3)
        self.assertIn("copy", self.job.state["why"])

    def test_no_answer_about_a_run_is_not_no_run(self):
        machine, asked, sent = FakeBox(self.job), [], []
        real = machine.ssh
        def ssh(command, log=None, timeout=0):
            if "echo GOING" in command and not asked:
                asked.append(1)
                return 255, ""
            return real(command, log, timeout)
        machine.ssh = ssh
        machine.push = lambda source, target: sent.append((Path(source).name, self.job.state["status"], self.job.state["phase"]))
        self.assertEqual(self.drive(machine), "FAILED")  # held, and nobody repaired it
        self.assertNotIn(("job.sh", "RUNNING", "run"), sent)

    def test_a_run_that_did_not_start_is_held(self):
        machine = FakeBox(self.job)
        real = machine.ssh
        machine.ssh = lambda command, log=None, timeout=0: (255, "") if "job.sh run" in command else real(command, log, timeout)
        machine.pull = lambda: True
        self.assertEqual(self.drive(machine, now=iter(range(1000, 10**7, 5)).__next__), "FAILED")
        self.assertIn("HELD run", self.job.log("driver").read_text())

    def test_trees_lost_with_a_store_in_memory_are_built_again(self):
        machine = FakeBox(self.job)
        real = machine.ssh
        def ssh(command, log=None, timeout=0):
            if "test -x" in command:
                return (0 if machine.steps[-1] == "build" else 1), ""
            return real(command, log, timeout)
        machine.ssh = ssh
        self.assertEqual(self.drive(machine), "DONE")
        self.assertEqual(machine.steps, ["setup", "build", "build", "kernel", "store", "build", "build", "smoke", "run"])

    def test_jobs_of_one_name_have_drivers_and_machines_of_their_own(self):
        other = Path(self.dir.parent) / "x" / "t"
        other.mkdir(parents=True)
        (other / "job.toml").write_text('flavor = "kvm-192"\n[revs]\n')
        other = box.Job(other)
        self.assertNotEqual(box.unit(self.job), box.unit(other))
        self.assertNotEqual(box.Box(self.job).owner(), box.Box(other).owner())

    def test_two_writers_of_the_state_lose_nothing(self):
        jobs = [box.Job(self.dir) for _ in range(8)]
        threads = [threading.Thread(target=lambda n=n: [jobs[n].note(**{f"k{n}_{i}": 1}) for i in range(20)]) for n in range(8)]
        for thread in threads: thread.start()
        for thread in threads: thread.join()
        self.assertEqual(len([k for k in self.job.state if k.startswith("k")]), 160)

    def test_of_two_starts_at_once_one_is_refused(self):
        both, results = threading.Barrier(2), []
        def check(_):
            try:
                both.wait(1)  # the second start is here too, unless it was kept out
            except threading.BrokenBarrierError:
                pass
        def go():
            try:
                box.start(box.Job(self.dir))
                results.append("started")
            except box.Failed as error:
                results.append(str(error))
        with patch.object(box, "sh", lambda *a, **k: (0, "Linger=yes")), patch.object(box, "preflight", check), patch.dict(os.environ, HOME=str(self.dir)):
            threads = [threading.Thread(target=go) for _ in range(2)]
            for thread in threads: thread.start()
            for thread in threads: thread.join()
        self.assertEqual(sorted(results), ["started", "this job is STARTING already"])
        self.assertEqual(list(self.dir.glob("earlier-*")), [])

    def test_the_driver_gets_the_key_that_start_was_given(self):
        with patch.dict(os.environ, BENCH_BOX_KEY="/keys/example"):
            self.start({"enable": (1, "no")})
        self.assertIn('"BENCH_BOX_KEY=/keys/example"', next(self.dir.glob(".config/systemd/user/*.service")).read_text())

    def start(self, answers):
        """Start the job where systemctl and loginctl answer as told. Returns why it was refused."""
        def answer(argv, log=None, timeout=None):
            for word, said in answers.items():
                if word in argv:
                    return said
            return 0, "Linger=yes\nCHECK-DONE"
        with patch.object(box, "sh", answer), patch.dict(os.environ, HOME=str(self.dir)):
            with self.assertRaises(box.Failed) as refused:
                box.start(self.job)
        return str(refused.exception)

    def test_a_driver_that_would_end_with_the_session_is_not_started(self):
        self.assertIn("enable-linger", self.start({"loginctl": (0, "Linger=no")}))
        self.assertEqual(self.job.state, {})

    def test_a_driver_systemd_would_not_start_leaves_a_job_that_can_be_started(self):
        self.assertIn("systemctl", self.start({"enable": (1, "no")}))
        self.assertEqual(self.job.state["status"], "FAILED")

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
        real, ran = box.sh, []
        def sh(argv, *rest):
            ran.append(argv)
            return (0, "Linger=yes") if argv[0] == "loginctl" else real(argv, *rest)
        with patch.object(box, "sh", sh):
            self.assertEqual(box.main(["box.py", "start", str(self.dir)]), 1)
        self.assertEqual(ran[-1], ["bash", str(self.dir / "job.sh"), "check"])

    def test_a_running_job_is_not_started_twice(self):
        self.job.note(status="RUNNING")
        self.assertEqual(box.main(["box.py", "start", str(self.dir)]), 1)
        self.assertEqual(self.job.state["status"], "RUNNING")

    def test_the_check_refuses_what_would_fail_later(self):
        toml = (self.dir / "job.toml").read_text()
        for why, linger, text, name in (("enable-linger", "no", toml, "t"), ("revs", "yes", 'flavor = "kvm-192"\n[revs]\n', "t"),
                                        ("path", "yes", toml, "a job")):
            with self.subTest(why):
                where = self.dir / name
                where.mkdir(exist_ok=True)
                (where / "job.toml").write_text(text)
                (where / "job.sh").write_text("echo CHECK-DONE\n")
                real = box.sh
                with patch.object(box, "sh", lambda argv, *rest: (0, f"Linger={linger}") if argv[0] == "loginctl" else real(argv, *rest)):
                    with self.assertRaisesRegex(box.Failed, why):
                        box.preflight(box.Job(where))

    def test_an_old_exit_status_does_not_end_a_new_run(self):
        machine, pulls = FakeBox(self.job), []
        (self.dir / "results/exit").write_text("1")  # the last driver died before it removed this
        real = machine.pull
        machine.pull = lambda: pulls.append(1) or (len(pulls) < 3 or real())
        self.assertEqual(self.drive(machine), "DONE")
        self.assertNotIn("HELD", self.job.log("driver").read_text())

    def test_a_run_whose_worker_is_gone_is_held_at_once(self):
        machine, clock = FakeBox(self.job), [1000]
        def pull():
            machine.going = False  # the machine restarted: no worker, and no exit status either
            return True
        machine.pull = pull
        def sleep(seconds):
            clock[0] += seconds
        box.Driver(self.job, machine, sleep, lambda: clock[0]).drive()
        self.assertIn("HELD run", self.job.log("driver").read_text())
        self.assertLess(clock[0], 1000 + (self.job.conf["hold_minutes"] + 5) * 60)

    def shell(self, job):
        """A driver whose real commands run in a shell here instead of on the machine, and the home they run in."""
        def hung(*_):
            raise AssertionError("the worker never came to its gate")
        self.addCleanup(signal.signal, signal.SIGALRM, signal.signal(signal.SIGALRM, hung))
        self.addCleanup(signal.alarm, 0)
        signal.alarm(120)
        home = self.dir / "home"
        (home / "bench/results").mkdir(parents=True)
        os.mkfifo(home / "bench/gate")
        (home / "bench/job.sh").write_text(job)
        machine = FakeBox(self.job)
        machine.ssh = lambda command, log=None, timeout=0: box.sh(["bash", "-c", f"cd '{home}'; {command}"], None, 20)
        return box.Driver(self.job, machine), home

    def test_a_run_that_ends_while_it_is_asked_about_is_not_lost(self):
        driver, home = self.shell("echo again > again; read < gate\n")
        (home / "flock").write_text(f"#!/bin/sh\necho 0 > {home}/bench/results/exit\nPATH=/usr/bin:/bin exec flock \"$@\"\n")
        (home / "flock").chmod(0o755)  # the worker ends just before each look at its lock
        with patch.dict(os.environ, PATH=f"{home}:{os.environ['PATH']}"):
            self.assertTrue(driver.going())
            (home / "bench/results/exit").unlink()
            driver.begin()
        self.assertEqual(box.sh(["flock", "-n", str(home / "bench/run.lock"), "true"])[0], 0, "a second run was started")

    def test_an_interrupted_runs_log_is_kept(self):
        driver, home = self.shell("read < gate; echo second\n")
        (home / "bench/results/run.log").write_text("first\n")
        driver.begin()
        with open(home / "bench/gate", "w"):
            logs = [log.read_text() for log in (home / "bench/results").glob("run*.log")]
        box.sh(["flock", str(home / "bench/run.lock"), "true"], None, 120)  # the worker has ended
        self.assertIn("first\n", logs)

    def test_one_worker_runs_until_it_dies(self):
        driver, home = self.shell("echo $$ >> pids; read < gate\n")
        self.assertFalse(driver.going())
        driver.begin()
        with open(home / "bench/gate", "w"):  # opens when the worker reads it
            self.assertTrue(driver.going())
            driver.begin()  # starts nothing beside a worker that lives
            group = os.getpgid(int((home / "bench/pids").read_text()))
            gone = os.pidfd_open(group)
            self.addCleanup(os.close, gone)
            os.killpg(group, signal.SIGKILL)
            self.assertTrue(select.select([gone], [], [], 120)[0], "the worker did not die")
            self.assertFalse(driver.going())
        self.assertEqual(len((home / "bench/pids").read_text().split()), 1)
        (home / "bench/results/exit").write_text("0")
        self.assertTrue(driver.going())  # ended, and its status is there to be read

    def test_a_driver_started_again_leaves_the_last_word(self):
        for end in ("DONE", "FAILED", "BOX STILL UP"):
            with self.subTest(end):
                self.job.note(status=end, phase="launch", why="x")
                self.assertEqual(self.drive(FakeBox(self.job)), end)
                self.assertEqual((self.machine.launches, self.job.state["status"], self.job.state["why"]), (0, end, "x"))

    def test_wait_ends_for_a_job_that_was_not_started(self):
        with patch.object(box.time, "sleep", side_effect=AssertionError("it waits")):
            self.assertEqual(box.wait(self.job), "NOT STARTED")

    def test_a_start_waits_for_the_last_driver_to_end(self):
        ran = []
        def sh(argv, log=None, timeout=None):
            ran.append(argv[2:])
            return 0, "Linger=yes\nCHECK-DONE"
        with patch.object(box, "sh", sh), patch.dict(os.environ, HOME=str(self.dir)):
            box.start(self.job)
        self.assertEqual(ran[-3:], [["daemon-reload"], ["stop", box.unit(self.job)], ["enable", "--now", box.unit(self.job)]])


if __name__ == "__main__":
    unittest.main()
