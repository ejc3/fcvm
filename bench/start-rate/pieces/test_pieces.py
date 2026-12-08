"""Tests of the matrix and table tooling: python3 -m unittest discover -s bench/start-rate/pieces"""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import table  # noqa: E402


def summary(failed=0, torn_failed=0, perf_errors=None, rate=100.0):
    return {
        "timed": {"failed": failed, "ops_per_s": rate},
        "teardown": {"failed": torn_failed},
        "perf_errors": perf_errors or [],
        "cold": False,
        "uffd": False,
    }


def fake_bin(root, **scripts):
    """A directory of stub commands (name -> shell body) to put first on PATH."""
    bin_dir = pathlib.Path(root) / "bin"
    bin_dir.mkdir()
    for name, body in scripts.items():
        path = bin_dir / name
        path.write_text("#!/bin/bash\n" + body)
        path.chmod(0o755)
    return bin_dir


class ScriptTest(unittest.TestCase):
    def run_script(self, script, args, bin_dir, **env):
        e = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}", "QUIET_TRIES": "1", **env}
        return subprocess.run(["bash", str(HERE / script), *map(str, args)], env=e,
                              capture_output=True, text=True, timeout=120)

    def test_attribution_marks_a_cell_done_only_after_the_tracer_succeeded(self):
        with tempfile.TemporaryDirectory() as root:
            calls = pathlib.Path(root) / "makes"
            bin_dir = fake_bin(
                root,
                sudo='exec "$@"',
                # Stands for a bpftrace that cannot attach (FAKE_BT=fail) or one that traces
                # until it is interrupted.
                bpftrace='[ "$FAKE_BT" = fail ] && { echo "cannot attach" >&2; exit 1; }\n'
                         'exec python3 -c "import signal, sys, time\n'
                         'signal.signal(signal.SIGINT, lambda *a: (print(1), sys.exit(0)))\n'
                         'time.sleep(60)"',
                make='for a in "$@"; do case $a in OUT=*) mkdir -p "${a#OUT=}"; '
                     'echo {} > "${a#OUT=}/summary.json";; esac; done\n'
                     f'echo run >> {calls}',
            )
            out = pathlib.Path(root) / "out"
            absent = str(pathlib.Path(root) / "no-btf")
            first = self.run_script("attribution.sh", [out, "noop"], bin_dir, C="1", N="1", ALIVE="0",
                                    FAKE_BT="fail", FCVM_BTF_PATH=absent)
            self.assertNotEqual(first.returncode, 0, first.stdout)
            self.assertFalse(list(out.glob("*.done")), "a failed tracer must not complete the cell")
            second = self.run_script("attribution.sh", [out, "noop"], bin_dir, C="1", N="1", ALIVE="0", FCVM_BTF_PATH=absent)
            self.assertEqual(second.returncode, 0, second.stdout + second.stderr)
            self.assertEqual(len(list(out.glob("*.done"))), 1)
            runs = calls.read_text().count("run") if calls.exists() else 0
            third = self.run_script("attribution.sh", [out, "noop"], bin_dir, C="1", N="1", ALIVE="0", FCVM_BTF_PATH=absent)
            self.assertEqual(third.returncode, 0)
            self.assertEqual(calls.read_text().count("run") if calls.exists() else 0, runs,
                             "a done cell is skipped")
            # The marker names the tracer; a cell traced without BTF is traced again with it.
            kprobe = "kernel-kprobe.bt"
            self.assertEqual(next(out.glob("*.done")).read_text().strip(), kprobe)
            btf = pathlib.Path(root) / "vmlinux"
            btf.write_text("")
            fourth = self.run_script("attribution.sh", [out, "noop"], bin_dir, C="1", N="1", ALIVE="0",
                                     FCVM_BTF_PATH=str(btf))
            self.assertEqual(fourth.returncode, 0, fourth.stdout + fourth.stderr)
            self.assertEqual(calls.read_text().count("run"), runs + 1, "a cell of the other tracer is run again")
            self.assertEqual(next(out.glob("*.done")).read_text().strip(), "kernel.bt")

    def test_tap_bt_answers_the_control_channel_and_stops_on_sigint(self):
        import signal
        with tempfile.TemporaryDirectory() as root:
            bin_dir = fake_bin(
                root,
                sudo='shift; exec "$@"',  # sudo -n
                bpftrace='exec python3 -c "import signal, sys, time\n'
                         'out = sys.argv[2]\n'
                         'def stop(*a):\n open(out, \'a\').write(\'maps\'); sys.exit(0)\n'
                         'signal.signal(signal.SIGINT, stop)\n'
                         'open(out, \'w\').write(\'tap-bt: probes attached\\n\')\n'
                         'time.sleep(60)" x "$2"',
            )
            ctl, ack = pathlib.Path(root) / "ctl", pathlib.Path(root) / "ack"
            os.mkfifo(ctl)
            os.mkfifo(ack)
            fd_c = os.open(ctl, os.O_RDWR)
            fd_a = os.open(ack, os.O_RDWR)
            env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}"}
            proc = subprocess.Popen(
                ["bash", str(HERE / "tap-bt.sh"), "stat", "-D", "-1", "--control", f"fifo:{ctl},{ack}",
                 "-o", str(pathlib.Path(root) / "t.csv")], env=env,
                preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))  # as the driver starts it
            try:
                for word in (b"enable\n", b"disable\n"):
                    os.write(fd_c, word)
                    import select
                    self.assertTrue(select.select([fd_a], [], [], 60)[0], "no acknowledgement")
                    self.assertEqual(os.read(fd_a, 16), b"ack\n")
                proc.send_signal(signal.SIGINT)
                self.assertEqual(proc.wait(timeout=60), 0)
                self.assertEqual((pathlib.Path(root) / "t.bt").read_text(), "tap-bt: probes attached\nmaps")
            finally:
                if proc.poll() is None:
                    proc.kill()

    def test_tap_bt_acknowledges_enable_only_once_the_probes_are_attached(self):
        import select
        import signal
        with tempfile.TemporaryDirectory() as root:
            # bpftrace opens its output file at once and attaches its probes (the BEGIN
            # marker) a second and a half later.
            bin_dir = fake_bin(
                root,
                sudo='shift; exec "$@"',
                bpftrace='exec python3 -c "import signal, sys, time\n'
                         'out = sys.argv[2]\n'
                         'f = open(out, \'w\')\n'
                         'signal.signal(signal.SIGINT, lambda *a: sys.exit(0))\n'
                         'time.sleep(1.5)\n'
                         'f.write(\'tap-bt: probes attached\\n\'); f.flush()\n'
                         'time.sleep(60)" x "$2"',
            )
            out = pathlib.Path(root) / "t.bt"
            ctl, ack = pathlib.Path(root) / "ctl", pathlib.Path(root) / "ack"
            os.mkfifo(ctl)
            os.mkfifo(ack)
            fd_c = os.open(ctl, os.O_RDWR)
            fd_a = os.open(ack, os.O_RDWR)
            env = {**os.environ, "PATH": f"{bin_dir}:{os.environ['PATH']}"}
            proc = subprocess.Popen(
                ["bash", str(HERE / "tap-bt.sh"), "stat", "-D", "-1", "--control", f"fifo:{ctl},{ack}",
                 "-o", str(pathlib.Path(root) / "t.csv")], env=env,
                preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
            try:
                os.write(fd_c, b"enable\n")
                self.assertTrue(select.select([fd_a], [], [], 60)[0], "no acknowledgement")
                self.assertEqual(os.read(fd_a, 16), b"ack\n")
                self.assertIn("probes attached", out.read_text(),
                              "enable was acknowledged before bpftrace had attached its probes")
            finally:
                proc.send_signal(signal.SIGINT)
                try:
                    proc.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    proc.kill()

    def test_the_attached_marker_is_written_with_a_flushing_bpftrace_call(self):
        # bpftrace 0.20.2 buffers printf output written with -o until exit; print() flushes.
        # Measured: with printf the file held only "Attaching 2 probes..." while it ran.
        text = (HERE / "tap.bt").read_text()
        self.assertIn('print("tap-bt: probes attached")', text)
        self.assertNotIn('printf("tap-bt', text)

    def test_perftop_publishes_both_reports_or_neither(self):
        with tempfile.TemporaryDirectory() as root:
            bin_dir = fake_bin(
                root,
                sudo='exec "$@"',
                perf='case "$*" in *comm,sym*) echo "10.00% fcvm [k] work";; '
                     '*) [ -n "$FAKE_COMM_FAILS" ] && exit 1; echo "10.00% fcvm";; esac',
            )
            cell = pathlib.Path(root) / "cells" / "a"
            cell.mkdir(parents=True)
            (cell / "perf.data").write_text("x")
            # A report longer than the limit must not fail on a closed pipe.
            many = "".join(f"echo '1.00% fcvm [k] {'long' * 200}{i}'; " for i in range(300))
            (bin_dir / "perf").write_text((bin_dir / "perf").read_text().replace(
                'echo "10.00% fcvm [k] work"', many + 'echo "10.00% fcvm [k] work"'))
            failed = self.run_script("perftop.sh", [cell.parent], bin_dir, FAKE_COMM_FAILS="1")
            self.assertNotEqual(failed.returncode, 0)
            self.assertFalse((cell / "perf-top.txt").exists(), "a half-published cell would be skipped for ever")
            self.assertFalse((cell / "perf-comm.txt").exists())
            ok = self.run_script("perftop.sh", [cell.parent], bin_dir)
            self.assertEqual(ok.returncode, 0, ok.stderr)
            self.assertEqual(len((cell / "perf-top.txt").read_text().splitlines()), 25)
            self.assertTrue((cell / "perf-comm.txt").read_text().strip())


class TableTest(unittest.TestCase):
    def test_a_cell_with_a_failure_does_not_reach_the_table(self):
        self.assertFalse(table.failed(summary()))
        self.assertTrue(table.failed(summary(failed=1)))
        self.assertTrue(table.failed(summary(torn_failed=2)))
        self.assertTrue(table.failed(summary(perf_errors=["perf exited"])))
        with tempfile.TemporaryDirectory() as root:
            for name, s in [("disk-c1-n100-a0", summary()), ("disk-c32-n400-a0", summary(failed=3))]:
                (pathlib.Path(root) / name).mkdir()
                (pathlib.Path(root) / name / "summary.json").write_text(json.dumps(s))
            cells = table.load([root])
            self.assertEqual(sorted(cells["disk"]), [(1, 0)])

    def test_the_best_rate_is_the_one_with_1000_held(self):
        cells = {(32, 0): (summary(rate=340.0), []), (128, 1000): (summary(rate=70.0), []),
                 (32, 1000): (summary(rate=134.0), [])}
        self.assertEqual(table.best_rate(cells), 134.0)
        self.assertEqual(table.best_rate({(1, 0): (summary(rate=5.0), [])}), 5.0)


    def test_two_cells_at_one_concurrency_and_held_count_are_refused(self):
        with tempfile.TemporaryDirectory() as root:
            for name in ["disk-c128-n100-a1000", "disk-c128-n1000-a1000"]:
                (pathlib.Path(root) / name).mkdir()
                (pathlib.Path(root) / name / "summary.json").write_text(json.dumps(summary()))
            with self.assertRaises(SystemExit) as raised:
                table.load([root])
            self.assertIn("two cells of disk", str(raised.exception))


    def test_a_run_without_cgroup_cpu_is_tabled_on_host_cpu(self):
        with tempfile.TemporaryDirectory() as root:
            s = summary(rate=50.0)
            s["timed"].update({"host_cpu_s_per_op_net": 0.5, "cgroup_cpu_s_per_op_net": None,
                               "latency_ms": {"p50": 1, "p99": 2},
                               "per_op": {"ctxt": 1, "ipi_total": 1}})
            s["steady_per_instance_per_s"] = {"host_busy_cpu_s": 0.0}
            (pathlib.Path(root) / "disk-c128-n1000-a1000").mkdir()
            (pathlib.Path(root) / "disk-c128-n1000-a1000" / "summary.json").write_text(json.dumps(s))
            r = subprocess.run([sys.executable, str(HERE / "table.py"), root], capture_output=True, text=True)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("| disk | 50 |", r.stdout)


class ScriptsTest(unittest.TestCase):
    def test_every_script_measures_the_binary_it_was_given(self):
        # The Makefile's START_PIECES replaces the environment's: a script must pass it to make.
        for script in ["matrix.sh", "attribution.sh"]:
            text = (HERE / script).read_text()
            self.assertIn('START_PIECES="${START_PIECES:-$PWD/target/release/start-pieces}"', text,
                          script)


class MatrixTest(unittest.TestCase):
    def sh(self, script):
        return subprocess.run(["bash", "-c", f"source {HERE / 'matrix.sh'}; {script}"],
                              capture_output=True, text=True)

    def test_a_host_that_stays_busy_fails_the_wait(self):
        # LOAD_MAX=0: no host is ever below zero busy CPUs.
        r = self.sh("LOAD_MAX=0 QUIET_TRIES=1 quiet cellX")
        self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("not quiet before cellX", r.stdout)

    def test_only_a_clean_cell_counts_as_done(self):
        with tempfile.TemporaryDirectory() as root:
            for name, s in [("ok", summary()), ("bad", summary(failed=1)),
                            ("perf", summary(perf_errors=["x"]))]:
                (pathlib.Path(root) / name).mkdir()
                (pathlib.Path(root) / name / "summary.json").write_text(json.dumps(s))
                (pathlib.Path(root) / name / "args").write_text("")
            done = {n: self.sh(f"cell_done {root}/{n}").returncode == 0
                    for n in ["ok", "bad", "perf", "missing"]}
            self.assertEqual(done, {"ok": True, "bad": False, "perf": False, "missing": False})

    def test_a_failed_process_inspection_is_not_a_quiet_host(self):
        with tempfile.TemporaryDirectory() as bin_dir:
            for tool, body in [("ps", "exit 1"), ("pgrep", "exit 1")]:
                path = pathlib.Path(bin_dir) / tool
                path.write_text(f"#!/bin/sh\n{body}\n")
                path.chmod(0o755)
            r = self.sh(f"PATH={bin_dir}:$PATH LOAD_MAX=100000 QUIET_TRIES=1 quiet cellX")
            self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertIn("ps failed", r.stdout)

    def test_without_jq_the_matrix_stops_before_touching_a_cell(self):
        with tempfile.TemporaryDirectory() as root:
            bin_dir = pathlib.Path(root) / "bin"
            bin_dir.mkdir()
            for d in ["/usr/bin", "/bin"]:
                for name in os.listdir(d):
                    if name != "jq" and not os.path.lexists(bin_dir / name):
                        (bin_dir / name).symlink_to(os.path.join(d, name))
            cell = pathlib.Path(root) / "out" / "noop-c1-n1-a0"
            cell.mkdir(parents=True)
            (cell / "summary.json").write_text(json.dumps(summary()))
            r = subprocess.run(["/bin/bash", str(HERE / "matrix.sh"), str(pathlib.Path(root) / "out"), "noop"],
                               env={"PATH": str(bin_dir), "RUNGS": "1:1", "ALIVES": "0",
                                    "LOAD_MAX": "0", "QUIET_TRIES": "1"},
                               capture_output=True, text=True)
            self.assertEqual(r.returncode, 2, r.stdout + r.stderr)
            self.assertIn("needs jq", r.stderr)
            self.assertTrue((cell / "summary.json").exists())

    def test_the_netns_probe_counts_only_new_namespace_requests(self):
        self.assertIn("kprobe:copy_net_ns /arg0 & 0x40000000/", (HERE / "kernel.bt").read_text())

    def test_rtnl_mutex_is_traced_as_a_mutex(self):
        # rtnl_lock() is inlined into its callers inside rtnetlink.c, so a probe on that symbol
        # misses every RTM_NEWLINK, RTM_SETLINK and RTM_DELLINK hold.
        bt = (HERE / "kernel.bt").read_text()
        for bt in (bt, (HERE / "tap.bt").read_text()):
            self.assertIn('kfunc:vmlinux:mutex_unlock /(uint64)args.lock == kaddr("rtnl_mutex")', bt)
            # Every program on a mutex_lock entry or return names the lock: a return program
            # that went by the thread alone would take another mutex's return for this one.
            for line in bt.splitlines():
                if line.startswith(("kretfunc:vmlinux:mutex_lock", "kfunc:vmlinux:mutex_lock")):
                    block = bt[bt.index(line):bt.index("{", bt.index(line))]
                    self.assertIn('(uint64)args.lock == kaddr("rtnl_mutex")', block, line)
            self.assertNotIn("probe:rtnl_lock", bt)
            self.assertNotIn("probe:rtnl_unlock", bt)

    def test_the_acquisition_is_not_traced_with_a_return_probe(self):
        # The kernel keeps 2 x CPUs return-probe instances per probe and drops the rest
        # silently: with 512 helpers asleep in rtnl_lock on 192 CPUs a quarter of the holds
        # went unsummed. fentry and fexit have no such limit.
        for name in ("kernel.bt", "tap.bt"):
            bt = (HERE / name).read_text()
            self.assertIn("kretfunc:vmlinux:mutex_lock /", bt, name)
            self.assertNotIn("kretprobe:mutex_lock", bt, name)
            self.assertNotIn("kretprobe:rtnl_lock", bt, name)

    def tracer(self, btf):
        r = subprocess.run(["bash", str(HERE / "tracer.sh")], env={"PATH": os.environ["PATH"], "FCVM_BTF_PATH": str(btf)},
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout.strip(), r.stderr

    def test_the_tracer_without_btf_is_the_kprobe_variant(self):
        # A kernel without /sys/kernel/btf/vmlinux cannot attach kernel.bt's fentry probes.
        with tempfile.TemporaryDirectory() as root:
            chosen, log = self.tracer(pathlib.Path(root) / "absent")
            self.assertEqual(chosen, str(HERE / "kernel-kprobe.bt"))
            self.assertIn("kernel-kprobe.bt", log)
            present = pathlib.Path(root) / "vmlinux"
            present.write_text("")
            chosen, log = self.tracer(present)
            self.assertEqual(chosen, str(HERE / "kernel.bt"))
            self.assertIn("kernel.bt", log)

    def test_the_scripts_that_trace_pick_the_tracer_through_tracer_sh(self):
        for name in ("attribution.sh", "netpool.sh"):
            script = (HERE / name).read_text()
            self.assertIn('tracer.sh', script, name)
            for line in script.splitlines():
                if "sudo bpftrace" in line and not line.lstrip().startswith("#"):
                    self.assertNotIn("kernel.bt", line, name)
                    self.assertIn("tracer_bt", line, name)

    def test_the_kprobe_tracer_defines_every_map_rtnl_py_reads(self):
        # rtnl.py reads a map that is absent as zero, so a kprobe variant that lacked one would
        # report zeros for it.
        import re
        names = set(re.findall(r'(?:maps|scalar)\(text, "(\w+)"\)', (HERE / "rtnl.py").read_text()))
        self.assertIn("rtnl_hold_us_total", names)
        bt = "\n".join(l for l in (HERE / "kernel-kprobe.bt").read_text().splitlines() if not l.lstrip().startswith("//"))
        for name in sorted(names):
            self.assertRegex(bt, rf"(?m)(?:^|[{{;])\s*@{name}(?:\[[^;]*?\])?\s*=(?!=)", f"kernel-kprobe.bt does not assign @{name}")
        self.assertIn("@rtnl_oncpu", bt)

    def test_the_kprobe_tracer_drops_a_request_whose_return_was_dropped(self):
        # A kretprobe cannot read the lock, so a thread's next return from any mutex_lock would be
        # counted as taking rtnl_mutex after a dropped return, and requests and acquisitions would
        # balance again. A lock entry on another mutex must discard the pending request.
        bt = (HERE / "kernel-kprobe.bt").read_text()
        def body(head):
            start = bt.index(head)
            return bt[bt.index("{", start):bt.index("\n}\n", start)]
        self.assertRegex(body("kprobe:mutex_lock, kprobe:mutex_lock_killable"), r"else if \(@rtnl_req\[tid\]\) \{\s*delete\(@rtnl_req\[tid\]\)")
        self.assertRegex(body("kprobe:mutex_lock, kprobe:mutex_lock_killable"),
                         r'kaddr\("rtnl_mutex"\)\) \{\s*if \(@rtnl_req\[tid\]\) \{ @rtnl_returns_dropped = count\(\); \}')
        self.assertRegex(body("kprobe:mutex_trylock {"), r"else if \(@rtnl_try\[tid\]\) \{\s*delete\(@rtnl_try\[tid\]\)")

    def test_the_tracer_outlives_the_namespace_cleanup(self):
        # The kernel destroys a cell's namespaces after the driver has exited. A tracer stopped
        # at the driver's exit misses most of that hold.
        script = (HERE / "attribution.sh").read_text()
        self.assertLess(script.index('quiet "the end of'), script.index('sudo kill -INT "$bt"'))


    def test_a_cell_from_another_mode_is_not_done(self):
        with tempfile.TemporaryDirectory() as root:
            (pathlib.Path(root) / "c").mkdir()
            (pathlib.Path(root) / "c" / "summary.json").write_text(json.dumps(summary()))
            # A cell that does not say what it ran with is not done, whatever is asked.
            self.assertNotEqual(self.sh(f"cell_done {root}/c").returncode, 0)
            (pathlib.Path(root) / "c" / "args").write_text("")
            self.assertEqual(self.sh(f"cell_done {root}/c").returncode, 0)
            self.assertNotEqual(self.sh(f"COLD=1 cell_done {root}/c").returncode, 0)
            self.assertNotEqual(self.sh(f"UFFD_SOCKET=/u cell_done {root}/c").returncode, 0)

    def test_a_cell_run_with_other_piece_arguments_is_not_done(self):
        with tempfile.TemporaryDirectory() as root:
            cell = pathlib.Path(root) / "c"
            cell.mkdir()
            (cell / "summary.json").write_text(json.dumps(summary()))
            warm = "--tap-warm-cycles 1 --tap-hold-ms 20"
            # A cell from before the arguments were kept ran with unknown ones.
            self.assertNotEqual(self.sh(f"ARGS='{warm}' cell_done {cell}").returncode, 0)
            self.assertNotEqual(self.sh(f"cell_done {cell}").returncode, 0)
            (cell / "args").write_text(warm)
            self.assertEqual(self.sh(f"ARGS='{warm}' cell_done {cell}").returncode, 0)
            self.assertNotEqual(self.sh(f"ARGS='{warm} --tap-no-pasta' cell_done {cell}").returncode, 0)
            self.assertNotEqual(self.sh(f"ARGS='--tap-warm-cycles 0 --tap-hold-ms 20' cell_done {cell}").returncode, 0)
            self.assertNotEqual(self.sh(f"cell_done {cell}").returncode, 0)

    def test_a_traced_netpool_cell_is_done_by_the_plain_cells_test(self):
        # A summary alone does not make a cell done (it may hold failures, or be from other
        # arguments). The traced cell is decided by the test its `cell` function uses, or
        # the tracer would run over a cell that `cell` then skips, or be skipped for a cell
        # that failed.
        script = (HERE / "netpool.sh").read_text()
        self.assertNotIn('-f "$traced/summary.json"', script)
        done = 'ARGS="--netpool-socket $socket --steady-secs 5" cell_done'
        self.assertEqual(script.count(done), 2)
        self.assertIn(done + ' "$traced"', script)


class RtnlSummaryTest(unittest.TestCase):
    DUMP = """
@rtnl_hold_us_total: 40000
@rtnl_requests: 139
@rtnl_acquired: 138
@rtnl_interrupted: 1

@rtnl_hold_us_by_work[cleanup_net+0]: 30000
@rtnl_holds_by_work[cleanup_net+0]: 3
@rtnl_hold_us_by_work[linkwatch_event+0]: 1000
@rtnl_holds_by_work[linkwatch_event+0]: 5
@rtnl_hold_us_by_comm[pasta-4707649d2]: 4000
@rtnl_hold_us_by_comm[fcvm-netns]: 5000
@rtnl_holds[pasta-4707649d2]: 20
@rtnl_holds[fcvm-netns]: 110
@rtnl_hold_us_by_site[fcvm-netns, 
    mutex_unlock+0
    rtnl_newlink+1036
]: 5000
@rtnl_oncpu[
    wireless_nlevent_flush+40
    wext_netdev_notifier_call+12
    notifier_call_chain+120
]: 3998
@rtnl_oncpu[
    _raw_read_lock+20
    do_one_broadcast+80
    netlink_broadcast_filtered+300
]: 1999
@rtnl_oncpu[
    __dev_open+100
    netif_change_flags+60
]: 5997
@rcu_barrier_us_under_rtnl: 26000
@rcu_barriers_under_rtnl: 10
@rtnl_wait_us_total: 2000000
@rcu_exp[kworker/u769:3]: 40
@rcu_exp[kworker/1:2]: 10
@rcu_exp[fcvm-netns]: 20
"""

    def test_holds_are_per_op_and_split_by_holder(self):
        import rtnl
        s = rtnl.summarize(self.DUMP, 10)
        self.assertEqual(s["hold_ms_per_op"], 4.0)
        self.assertEqual(s["rcu_barrier_ms_per_op"], 2.6)
        self.assertEqual(s["hold_ms_per_op_without_rcu_barrier"], 1.4)
        self.assertEqual(s["rcu_barriers_per_op"], 1.0)
        self.assertEqual(s["wait_ms_per_op"], 200.0)
        self.assertEqual(s["by_holder"]["worker cleanup_net"], {"hold_ms_per_op": 3.0, "holds_per_op": 0.3})
        self.assertEqual(s["by_holder"]["pasta"], {"hold_ms_per_op": 0.4, "holds_per_op": 2.0})
        self.assertEqual(s["by_holder"]["fcvm-netns"], {"hold_ms_per_op": 0.5, "holds_per_op": 11.0})
        self.assertEqual(s["expedited_grace_periods_per_op"], {"worker": 5.0, "fcvm-netns": 2.0})
        self.assertEqual(s["on_cpu_ms_per_op"], {"all": 600.0, "wireless_nlevent_flush": 200.0,
                                                 "do_one_broadcast": 100.0, "rcu_barrier": 0.0})

    def test_a_dump_that_lost_acquisitions_is_refused(self):
        import rtnl
        short = self.DUMP.replace("@rtnl_acquired: 138", "@rtnl_acquired: 100")
        with self.assertRaises(SystemExit) as refused:
            rtnl.summarize(short, 10)
        self.assertIn("dropped", str(refused.exception))
        with self.assertRaises(SystemExit):
            rtnl.summarize(self.DUMP.replace("@rtnl_requests: 139\n", ""), 10)
        # The kernel skips a few fentry and fexit runs; a share under 0.5% is not a lost dump.
        big = self.DUMP.replace("@rtnl_requests: 139", "@rtnl_requests: 94849").replace(
            "@rtnl_acquired: 138", "@rtnl_acquired: 94835")
        rtnl.summarize(big, 10)
        with self.assertRaises(SystemExit):
            rtnl.summarize(big.replace("@rtnl_acquired: 94835", "@rtnl_acquired: 94000"), 10)

    def test_a_dump_from_a_tracer_that_did_not_run_is_refused(self):
        import rtnl
        with self.assertRaises(SystemExit):
            rtnl.summarize("Attaching 30 probes...\n", 10)


if __name__ == "__main__":
    unittest.main()
