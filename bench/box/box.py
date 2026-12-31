#!/usr/bin/env python3
"""Run a benchmark on a machine of its own: launch, set up, smoke test, measure, copy back, shut down. See README.md."""
import fcntl, hashlib, json, os, re, shlex, subprocess, sys, tempfile, time, tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
PHASES = ["launch", "setup", "build", "kernel", "store", "smoke", "run"]
ENDED = ("DONE", "HELD", "FAILED", "NOT STARTED", "BOX STILL UP")
STORE = "/mnt/fcvm-btrfs"


class Failed(Exception):
    """A step did not do its work. The message says which and why."""


class NotOurs(Failed):
    """The machine belongs to another job, so nothing more may touch it."""


def sh(argv, log=None, timeout=None):
    """Run a command, its output going to `log` as it comes. Returns (status, output)."""
    with open(log, "a+b") if log else tempfile.TemporaryFile() as out:
        begin = out.seek(0, os.SEEK_END)
        try:
            code, late = subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT, timeout=timeout).returncode, ""
        except subprocess.TimeoutExpired:
            code, late = 124, f"\ngave up after {timeout} s"
        out.seek(begin)
        return code, out.read().decode(errors="replace") + late


def archive(rev, tree):
    """Write a commit's whole tree to a tar file. From a subdirectory git would archive that directory only."""
    code, text = sh(["git", "-C", str(HERE.parent.parent), "archive", "--format=tar", "-o", str(tree), rev], timeout=120)
    if code:
        raise Failed(f"cannot archive {rev}: {tail(text)}")


def tail(text, lines=3):
    return " | ".join(line.strip() for line in text.strip().splitlines()[-lines:])[-600:]


def started(pid):
    """When a process started, in clock ticks, or None. With the pid it names one process, whatever reuses the pid."""
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
    except (OSError, IndexError):
        return None


class Job:
    """A job's directory: job.toml, job.sh and files/ go in; state.json, logs/ and results/ come out."""

    def __init__(self, where):
        self.dir = Path(where).resolve()
        self.name = self.dir.name
        # Two directories can have one name. This names the job's driver and its machine.
        self.key = re.sub(r"[^A-Za-z0-9-]", "-", self.name) + "-" + hashlib.sha256(str(self.dir).encode()).hexdigest()[:8]
        self.conf = {"args": [], "lease_hours": 4, "max_minutes": 180, "smoke_minutes": 20, "hold_minutes": 20, "kernel": "fcvm"}
        self.conf |= tomllib.loads((self.dir / "job.toml").read_text())
        for sub in ("logs", "results"):
            (self.dir / sub).mkdir(exist_ok=True)

    @property
    def state(self):
        try:
            return json.loads((self.dir / "state.json").read_text())
        except FileNotFoundError:
            return {}

    def note(self, **change):
        """Record a change of state, whole or not at all: a restart goes on from here."""
        with open(self.dir / "logs/driver.log", "a") as log:
            fcntl.flock(log, fcntl.LOCK_EX)  # `resume` writes while the driver it replaces may
            state = self.state | change | {"at": time.strftime("%F %T")}
            new = self.dir / "state.json.new"
            new.write_text(json.dumps(state, indent=1))
            new.rename(self.dir / "state.json")
            log.write(f"{state['at']} {state.get('status')} {state.get('phase', '')} {change.get('why', '')}\n")

    def log(self, name):
        return self.dir / "logs" / f"{name}.log"


class Box:
    """The machine, reached through pbox and ssh. Every call names the instance this job launched."""

    def __init__(self, job):
        self.job = job

    def _ssh(self):
        key = os.environ.get("BENCH_BOX_KEY", str(Path.home() / ".ssh/dev_hop"))
        return ["ssh", "-i", key, "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "ServerAliveInterval=15", "-o", "LogLevel=ERROR",
                "-o", "StrictHostKeyChecking=accept-new", "-o", f"UserKnownHostsFile={self.job.dir}/known_hosts"]

    def ssh(self, command, log=None, timeout=120):
        return sh([*self._ssh(), f"ubuntu@{self.job.state['ip']}", command], log, timeout)

    def push(self, source, target):
        code, text = sh(["rsync", "-a", "--checksum", "-e", shlex.join(self._ssh()), str(source), f"ubuntu@{self.job.state['ip']}:{target}"], timeout=900)
        if code:
            raise Failed(f"copying {source} to the machine: {tail(text)}")

    def pull(self):
        # 24 is rsync's "a file vanished before it could be copied": a running job removes its own logs, and the rest was copied.
        return sh(["rsync", "-a", "-e", shlex.join(self._ssh()), f"ubuntu@{self.job.state['ip']}:bench/results/", f"{self.job.dir}/results/"], timeout=600)[0] in (0, 24)

    def launched(self, slot, text):
        if got := re.search(rf"^(?:launched|running) box={slot} .*?type=(\S+) ip=(\S+) id=(\S+)", text, re.M):
            return {"slot": slot, "type": got[1], "ip": None if got[2] == "none" else got[2], "instance": got[3]}

    def find(self, slot):
        """This job's machine in a slot, or None. pbox refuses a machine with another owner."""
        if re.search(r"state: *down", sh(["pbox", "status", str(slot)], timeout=60)[1]):
            return None
        return self.launched(slot, sh(["pbox", "up", str(slot), self.job.conf["flavor"], "--owner", self.owner()], self.job.log("launch"), 900)[1])

    def launch(self):
        conf, trying = self.job.conf, self.job.state.get("trying")
        if trying and (found := self.find(trying)):  # an earlier driver ended before pbox answered it
            return found
        for slot in conf.get("slots", range(8, 0, -1)):
            if not re.search(r"state: *down", sh(["pbox", "status", str(slot)], timeout=60)[1]):
                continue
            self.job.note(trying=slot)
            _, text = sh(["pbox", "up", str(slot), conf["flavor"], *conf["args"], "--lease", f"{conf['lease_hours']}h", "--owner", self.owner()],
                         self.job.log("launch"), 2400)
            if found := self.launched(slot, text):
                return found
            if got := re.search(r"Launched .* as (i-[0-9a-f]+)", text):
                return {"slot": slot, "instance": got[1], "ip": None}
        raise Failed("no free slot or no capacity; see logs/launch.log")

    def owner(self):
        return f"bench-{self.job.key}"

    def down(self):
        state = self.job.state
        for _ in range(3):
            text = sh(["pbox", "down", str(state["slot"]), "--owner", self.owner(), "--instance", state["instance"]], self.job.log("down"), 300)[1]
            if "Down" in text:
                return True
            time.sleep(20)
        return False


class Driver:
    def __init__(self, job, box, sleep=time.sleep, now=time.time):
        self.job, self.box, self.sleep, self.now = job, box, sleep, now

    # The steps, in order. Each can be run again after a failure or a restart.

    def launch(self):
        if not self.job.state.get("instance"):
            self.job.note(**self.box.launch(), launched=self.now())
        if not self.job.state.get("ip"):
            found = self.box.find(self.job.state["slot"]) or {}
            if found.get("instance") == self.job.state["instance"]:
                self.job.note(ip=found["ip"])
        if not self.job.state.get("ip"):
            raise Failed("the machine launched but pbox never reached it; see logs/launch.log")
        for _ in range(90):
            if self.box.ssh("true", timeout=20)[0] == 0:
                break
            self.sleep(10)
        # Two jobs can be handed one machine. The first to leave its mark owns it.
        mark = f"{self.box.owner()} {self.job.state['launched']}"
        code, text = self.box.ssh(f"mkdir -p bench/results; (set -C; echo {shlex.quote(mark)} > bench/owner) 2>/dev/null; cat bench/owner")
        if code:
            raise Failed(f"cannot reach the machine: {tail(text)}")
        if text.strip() != mark:
            raise NotOurs(f"the machine is {text.strip()!r}'s")

    def step(self, name, command, timeout, want):
        """Run a command on the machine. It worked if its output has the line `want`: silence is a failure."""
        self.box.push(HERE / "setup.sh", "bench/")  # each time, so that a repair reaches the machine
        code, text = self.box.ssh(command, self.job.log(name), max(1, min(timeout, self.left())))
        self.in_time()
        if want not in text.splitlines():
            raise Failed(f"{name} (exit {code}): {tail(text)}")

    def setup(self):
        self.step("setup", "timeout 600 cloud-init status --wait > /dev/null 2>&1; bash bench/setup.sh 2>&1", 1800, "SETUP-DONE")

    def build(self):
        for arm, rev in self.job.conf["revs"].items():
            tree = self.job.dir / f"{arm}.tar"
            archive(rev, tree)
            self.box.push(tree, "bench/")
            self.step("build", f"bash bench/setup.sh build {shlex.quote(arm)} 2>&1", 1800, "BUILD-DONE")

    def kernel(self):
        own = self.job.conf["kernel"] == "job"  # `job.sh kernel` installs one whose release ends in -bench
        if not own and self.job.conf["kernel"] != "fcvm":
            return
        mark = "-bench" if own else "-fcvm-"
        if mark not in self.box.ssh("uname -r")[1]:
            if own:
                self.inputs()
                self.step("kernel", "cd bench && bash job.sh kernel 2>&1", 3000, "KERNEL-DONE")
            else:
                arm = list(self.job.conf["revs"])[-1]
                self.step("kernel", f"bash bench/setup.sh kernel {shlex.quote(arm)} 2>&1", 3000, "KERNEL-DONE")
            before = self.box.ssh("cat /proc/sys/kernel/random/boot_id")[1].strip()
            self.box.ssh("sudo systemctl reboot")
            for _ in range(90):
                self.sleep(10)
                code, text = self.box.ssh("cat /proc/sys/kernel/random/boot_id", timeout=20)
                if code == 0 and text.strip() != before:
                    break
        text = self.box.ssh("uname -r")[1]
        if mark not in text:
            raise Failed(f"the machine runs {text.strip() or 'nothing we can reach'}, not the {'job' if own else 'fcvm'}'s kernel")

    def store(self):
        self.step("store", "timeout 600 cloud-init status --wait > /dev/null 2>&1; bash bench/setup.sh store 2>&1", 900, "STORE-DONE")
        # The trees' build output is on the store, and a store in memory does not outlive the kernel's reboot.
        if any(self.box.ssh(f"test -x bench/src/{shlex.quote(arm)}/target/release/fcvm")[0] for arm in self.job.conf["revs"]):
            self.build()

    def inputs(self):
        self.box.push(f"{self.job.dir}/job.sh", "bench/")
        if (self.job.dir / "files").is_dir():
            self.box.push(f"{self.job.dir}/files", "bench/")

    def smoke(self):
        self.inputs()
        self.step("smoke", "cd bench && bash job.sh smoke 2>&1", self.job.conf["smoke_minutes"] * 60, "SMOKE-DONE")

    def going(self):
        """Whether a run has a worker, or has ended and left its exit status. A worker holds the lock while it lives,
        and writes its status before it lets go: look at the lock first."""
        code, text = self.box.ssh("{ flock -n bench/run.lock true; [ $? = 1 ]; } || [ -e bench/results/exit ] && echo GOING; true")
        if code:
            raise Failed(f"cannot tell whether the run is going: {tail(text)}")
        return "GOING" in text

    def begin(self):
        """Start a worker, unless one lives. It outlives this connection and this host, and what the job leaves behind
        does not hold its lock."""
        code, text = self.box.ssh("cd bench && exec 9> run.lock && if flock -n 9 && [ ! -e results/exit ]; then "
                                  "[ ! -e results/run.log ] || mv results/run.log results/run-$(date +%s).log; nohup setsid bash -c "
                                  "'bash job.sh run > results/run.log 2>&1 9>&-; echo $? > results/exit' > /dev/null 2>&1 < /dev/null & fi")
        if code:
            raise Failed(f"cannot start the run: {tail(text)}")

    def run(self):
        if not self.going():  # a restart leaves a running job's files alone
            (self.job.dir / "results/exit").unlink(missing_ok=True)  # an earlier run's would end this one
            self.inputs()
            self.begin()
        lost, ended = 0, False
        while not ended:  # only a whole copy says so: the exit status can arrive without its log
            self.sleep(60)
            self.in_time()
            lost = 0 if self.box.pull() else lost + 1
            ended = not lost and (self.job.dir / "results/exit").exists()
            if lost >= 10:
                raise Failed("no contact with the machine for 10 minutes")
            if not lost and not ended and not self.going():
                raise Failed("the run's worker is gone and left no exit status; did the machine restart?")
        text = (self.job.dir / "results/run.log").read_text()
        if "RUN-DONE" not in text.splitlines():
            self.box.ssh("rm -f bench/results/exit")
            (self.job.dir / "results/exit").unlink()
            raise Failed(f"run: {tail(text)}")

    # What drives them.

    def drive(self):
        if self.job.state.get("status") in ("DONE", "FAILED", "BOX STILL UP"):
            return self.job.state["status"]  # started again before its unit was disabled
        self.job.note(status="RUNNING", driver=[os.getpid(), started(os.getpid())], why="")
        phases = PHASES[PHASES.index(self.job.state.get("phase", "launch")):]
        why, state = "", self.job.state
        try:
            while phases:
                self.job.note(status="RUNNING", phase=phases[0], why="")
                self.in_time()
                try:
                    getattr(self, phases[0])()
                    phases.pop(0)
                except NotOurs as error:
                    self.job.note(status="FAILED", instance=None, why=str(error))
                    return "FAILED"
                except Failed as error:
                    if not self.job.state.get("instance"):
                        self.job.note(status="FAILED", why=str(error))
                        return "FAILED"
                    self.hold(str(error))
                    raise
        except Exception as error:
            why = str(error) or repr(error)
        state = self.job.state
        since = self.now()
        for _ in range(5):  # the machine is the only place they are, but it is not kept long past its time
            saved = not state.get("ip") or self.box.pull()
            if saved or self.now() - since > 600:
                break
            self.sleep(30)
        if not saved:
            why = f"the last copy of the results failed. {why}"
        if not self.box.down():
            end, why = "BOX STILL UP", f"{state['instance']} could not be shut down. {why}"
        else:
            end, why = ("FAILED" if why else "DONE"), why
        self.job.note(status=end, why=why)
        return end

    def left(self):
        return self.job.state.get("launched", self.now()) + self.job.conf["max_minutes"] * 60 - self.now()

    def in_time(self):
        if self.left() < 0:
            raise TimeoutError(f"over the job's {self.job.conf['max_minutes']} minutes")

    def hold(self, why):
        """Keep the machine for a repair. `resume` replaces this driver with one that tries the step again."""
        self.job.note(status="HELD", why=why)
        for _ in range(self.job.conf["hold_minutes"] * 6):
            if self.left() < 0:
                return
            self.sleep(10)


def preflight(job):
    """What can fail here must not fail there."""
    for need in ("flavor", "revs"):
        if need not in job.conf:
            raise Failed(f"job.toml has no {need}")
    if job.conf["kernel"] == "fcvm" and not job.conf["revs"]:
        raise Failed("fcvm's kernel is built from a commit, and [revs] in job.toml is empty")
    if re.search(r"""[\s"'%$\\]""", str(job.dir)):  # it goes into a systemd unit and into ssh's options
        raise Failed(f"the path {str(job.dir)!r} has a space, a quote, %, $ or a backslash")
    if "Linger=yes" not in sh(["loginctl", "show-user", str(os.getuid()), "-p", "Linger"])[1]:
        raise Failed("the driver would end with your login session; run `loginctl enable-linger` first")
    code, text = sh(["bash", "-n", str(job.dir / "job.sh")])
    if code:
        raise Failed(f"job.sh: {tail(text)}")
    for arm, rev in job.conf["revs"].items():
        if sh(["git", "-C", str(HERE), "rev-parse", "--verify", "-q", f"{rev}^{{commit}}"])[0]:
            raise Failed(f"no commit {rev} here for {arm}")
    code, text = sh(["bash", str(job.dir / "job.sh"), "check"], job.log("check"), 600)
    if "CHECK-DONE" not in text.splitlines():
        raise Failed(f"job.sh check: {tail(text)}")


def wait(job, every=5):
    """Return when there is something to do: the job ended, it is held for a repair, or its driver is gone."""
    while True:
        state = job.state
        if state.get("status", "NOT STARTED") in ENDED:
            return state.get("status", "NOT STARTED")
        pid, when = state.get("driver") or (None, None)
        if pid and started(pid) != when:
            time.sleep(every)  # a driver that has just ended has written its last word by now
            if job.state.get("status") in ENDED:
                return job.state["status"]
            if job.state.get("driver") == [pid, when]:
                return "DRIVER GONE"
        time.sleep(every)


def unit(job):
    return f"bench-box-{job.key}.service"


def start(job):
    with open(job.dir / "logs/start.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)  # a second start waits, and then sees the first one's state
        start_locked(job)


def start_locked(job):
    """Drive the job from a systemd user unit, which outlives this session and a reboot of this host."""
    if job.state.get("status") in ("STARTING", "RUNNING", "HELD", "BOX STILL UP"):
        raise Failed(f"this job is {job.state['status']} already")
    preflight(job)
    if job.state:  # an earlier run: keep it, and start clean
        old = job.dir / f"earlier-{time.strftime('%Y%m%d-%H%M%S')}"
        old.mkdir()
        for name in ("state.json", "results", "known_hosts"):
            if (job.dir / name).exists():
                (job.dir / name).rename(old / name)
        (job.dir / "results").mkdir()
    where = Path.home() / ".config/systemd/user" / unit(job)
    where.parent.mkdir(parents=True, exist_ok=True)
    env = "\n".join(f'Environment="{name}={os.environ[name]}"' for name in ("PATH", "BENCH_BOX_KEY") if name in os.environ)
    where.write_text(f"[Unit]\nDescription=fcvm benchmark {job.name}\n[Service]\nWorkingDirectory={job.dir}\n{env}\n"
                     f"ExecStart={sys.executable} {HERE / 'box.py'} drive {job.dir}\nRestart=on-failure\nRestartSec=30\n"
                     "[Install]\nWantedBy=default.target\n")
    job.note(status="STARTING", driver=None, why="")
    # An earlier driver has written its last word but may not have ended, and starting its unit would do nothing.
    for command in (["daemon-reload"], ["stop", unit(job)], ["enable", "--now", unit(job)]):
        code, text = sh(["systemctl", "--user", *command])
        if code:
            job.note(status="FAILED", why=f"systemctl {command[0]}: {tail(text)}")
            raise Failed(job.state["why"])


def main(argv):
    if len(argv) != 3 or argv[1] not in ("start", "wait", "status", "resume", "drive", "check"):
        print("usage: box.py start|wait|status|resume|check JOB_DIR", file=sys.stderr)
        return 2
    verb, job = argv[1], Job(argv[2])
    try:
        if verb == "drive":
            end = Driver(job, Box(job)).drive()
            sh(["systemctl", "--user", "disable", unit(job)])
            return 0 if end else 1
        if verb == "check":
            preflight(job)
        if verb == "start":
            start(job)
        if verb == "resume":
            if job.state.get("status") not in ("HELD", "RUNNING", "STARTING"):
                raise Failed(f"nothing to resume: this job is {job.state.get('status', 'not started')}")
            before = job.state
            job.note(status="STARTING", driver=None, why="")
            code, text = sh(["systemctl", "--user", "restart", unit(job)])
            if code:
                job.note(**before)
                raise Failed(f"systemctl restart: {tail(text)}")
    except Failed as error:
        print(f"{verb}: {error}", file=sys.stderr)
        return 1
    end = wait(job) if verb == "wait" else job.state.get("status", "NOT STARTED")
    print(end, job.state.get("phase", ""), job.state.get("why", ""))
    return 0 if end in ("DONE", "RUNNING", "STARTING") or verb in ("check", "resume") else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
