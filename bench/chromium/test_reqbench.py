#!/usr/bin/env python3
"""Regression tests for the request-bench harness. VM-free, deterministic, ~2 s.

    python3 -m unittest discover -s bench/chromium -p 'test_*.py' -v

Every test here was watched FAIL against the code as it stood before the matching
fix; the failure each one produced is quoted in its docstring. A test never seen
red is not evidence, so the ones that could not be made to fail (they need a real
microVM) are not in this file — they are in tests/test_signal_cleanup.rs.

There is no pytest in this repo, so this is stdlib `unittest` only.
"""

import argparse
import ctypes
import fcntl
import hashlib
import inspect
import io
import json
import math
import os
import random
import re
import signal
import statistics
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import types
import unittest
import urllib.request
from urllib.parse import urlsplit
from contextlib import contextmanager, redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
REPO_ROOT = os.path.dirname(os.path.dirname(HERE))

import campaign_summary  # noqa: E402
import records  # noqa: E402
import reqanalyze  # noqa: E402
import reqbench  # noqa: E402
import state_fixture  # noqa: E402
from unittest import mock as _subreaper_mock  # noqa: E402

# main() makes the harness the subreaper of its descendants' orphans. The test
# runner must not adopt every orphan of every test, so this module's tests run
# main() without it; test_run_facts.Subreaper checks the real call in a child.
_NO_SUBREAPER = _subreaper_mock.patch.object(reqbench, "become_child_subreaper",
                                             lambda: False)


def setUpModule():
    _NO_SUBREAPER.start()


def tearDownModule():
    _NO_SUBREAPER.stop()


def self_cpu_ms() -> float:
    s = reqbench.proc_stat_fields(os.getpid())
    return (s[1] + s[2]) * 1000.0 / reqbench.CLK_TCK


def spawn_pdeathsig_parent(child_argv):
    """A parent whose child dies with it — fcvm's shape, without a VM.

    `PR_SET_PDEATHSIG` is 1. The child inherits nothing else special, so killing
    the parent exercises exactly the kernel-enforced reap the fast arm relies on.
    """
    code = (
        "import ctypes,signal,subprocess,sys;"
        "libc=ctypes.CDLL('libc.so.6');"
        "p=subprocess.Popen(sys.argv[1:],preexec_fn=lambda: libc.prctl(1, signal.SIGKILL));"
        "p.wait()"
    )
    return subprocess.Popen([sys.executable, "-c", code, *child_argv])


def spawn_mixed_parent(linger_bin, fast_bin):
    """Fork order [linger (no pdeathsig), fast (pdeathsig)].

    The linger child outlives the parent's SIGKILL; the fast one dies with it in
    under a millisecond. That is the fcvm shape the ordering defect needs — a
    child that is ALIVE at kill time and gone almost immediately after — which a
    child that simply exits early does not reproduce.
    """
    code = (
        "import ctypes,signal,subprocess,sys,time;"
        "libc=ctypes.CDLL('libc.so.6');"
        "subprocess.Popen([sys.argv[1],'300']);"
        "subprocess.Popen([sys.argv[2],'300'],"
        " preexec_fn=lambda: libc.prctl(1, signal.SIGKILL));"
        "time.sleep(3600)"
    )
    return subprocess.Popen([sys.executable, "-c", code, linger_bin, fast_bin])


def _execed_children(pid, want, parent_comm):
    """One sample: (children, comms, has `pid` got `want` exec'd children?).

    `comm` is the exec witness: `fork()` copies the parent's, `execve()`
    replaces it, so a child whose comm still matches its parent's has not
    exec'd yet.

    A witness has to be readable at both ends. `proc_comm` swallows its OSError
    and returns `""`, so an unreadable `/proc/<pid>/comm` is silence, not
    evidence, at the child end and at the parent end alike. And the question is
    how MANY children have exec'd, not whether all of them have: a parent with
    an unrelated child still has the one the caller asked to wait for.
    """
    kids = reqbench.children_of(pid)
    comms = [reqbench.proc_comm(k) for k in kids]
    witnesses = sum(1 for c in comms if c and parent_comm and c != parent_comm)
    return kids, comms, witnesses >= want


def wait_for_execed_children(pid, want, timeout):
    """Wait until `pid` has `want` children that have finished exec'ing.

    Waiting for the fork alone is not enough. `fork()` copies the parent's
    `comm`, and `execve` is what replaces it, so between the two a child of a
    python parent reads back as "python3". A loop that stops at
    `len(children_of(pid)) >= want` therefore races the exec, and any assertion
    on the names is a coin flip weighted by how loaded the box is. On this
    64-core host the exec effectively always won; on a shared GitHub-hosted
    runner it did not, and the precondition failed as

        AssertionError: Lists differ: ['lingersleep', 'python3'] != ['lingersleep', 'fastexit']

    Returns (pids, comms) whatever happens — the caller still asserts, so a
    child that never execs fails the test rather than hanging it.
    """
    parent_comm = reqbench.proc_comm(pid)
    deadline = time.monotonic() + timeout
    while True:
        kids, comms, settled = _execed_children(pid, want, parent_comm)
        if settled or time.monotonic() >= deadline:
            return kids, comms
        time.sleep(0.005)


def spawn_slow_exec_parent(child_bin, preexec_delay_s):
    """A parent whose child sits in `preexec_fn` for a known interval.

    `preexec_fn` runs in the child AFTER fork and BEFORE exec, which makes the
    otherwise sub-millisecond pre-exec window wide enough to observe on purpose.
    That is what lets the race above be reproduced deterministically instead of
    waited for.
    """
    code = (
        "import subprocess,sys,time;"
        "subprocess.Popen([sys.argv[1],'300'],"
        " preexec_fn=lambda: time.sleep(float(sys.argv[2])));"
        "time.sleep(3600)"
    )
    return subprocess.Popen(
        [sys.executable, "-c", code, child_bin, str(preexec_delay_s)]
    )


def spawn_pdeathsig_parent_ignoring_sigterm(child_argv):
    """A parent that IGNORES SIGTERM but whose child dies with it.

    `teardown_normal` sends SIGTERM first, so this shape forces the timed_out
    path — and the child still dies sub-millisecond once the SIGKILL lands. That
    combination is what separates "the teardown timed out" from "the teardown
    leaked": exactly the distinction the all_gone verdict has to get right.
    """
    code = (
        "import ctypes,signal,subprocess,sys,time;"
        "signal.signal(signal.SIGTERM, signal.SIG_IGN);"
        "libc=ctypes.CDLL('libc.so.6');"
        "subprocess.Popen(sys.argv[1:],preexec_fn=lambda: libc.prctl(1, signal.SIGKILL));"
        "time.sleep(3600)"
    )
    return subprocess.Popen([sys.executable, "-c", code, *child_argv])


def wait_for_child(pid, timeout=5.0):
    """Block until `pid` has a child that has finished exec'ing.

    Waiting for the fork alone is not enough, and here the consequence is worse
    than a misread name. `spawn_pdeathsig_parent` arms PR_SET_PDEATHSIG from
    `preexec_fn`, which runs in the child after `fork` and before `execve`,
    while `/proc/<pid>/task/<tid>/children` lists the child from the fork
    onward. A caller that stops at "a child exists" can therefore kill the
    parent while the child is still pre-`prctl`, and PR_SET_PDEATHSIG armed
    after the parent has already exited never fires at all: the child is
    reparented and outlives the teardown for good. The fixture then proves
    nothing about the code under test, because the teardown aborts on the
    survivor instead of reaching the branch the test came for.

    Measured on one contended core, 30 reps of
    TeardownNormalLeakVerdict.test_on_disk_leftovers_are_reaped_but_still_abort_the_run:
    3 aborted with `left {pid: 'sleep'} alive after 2.0s`, `fcvm_exit_ms` 1.1
    and `all_gone` false after the full budget. That is not scheduling latency,
    it is a child that was never armed.

    `execve` runs strictly after `preexec_fn`, so a child whose comm no longer
    matches its parent's has already armed. Returns the child list.
    """
    parent_comm = reqbench.proc_comm(pid)
    deadline = time.monotonic() + timeout
    while True:
        kids, comms, settled = _execed_children(pid, 1, parent_comm)
        if settled:
            return kids
        if time.monotonic() >= deadline:
            raise AssertionError(
                f"pid {pid} never forked a child that finished exec within "
                f"{timeout}s (children={kids} comms={comms} "
                f"parent_comm={parent_comm!r})"
            )
        time.sleep(0.005)


def process_running(pid):
    """True while pid runs; False once it is absent, a zombie, or released.

    One read of /proc/<pid>/stat: reading it again to inspect the state can find
    the process reaped in between and get None (ProcStateReadOnce).
    """
    state = reqbench.proc_stat_fields(pid)
    return state is not None and state[0] not in ("Z", "X", "x")


def kill_tree(p):
    """SIGKILL a parent and anything still under it. Tests must not leak either."""
    for pid in reqbench.children_of(p.pid):
        try:
            os.kill(pid, 9)
        except (ProcessLookupError, PermissionError):
            pass
    try:
        os.kill(p.pid, 9)
    except ProcessLookupError:
        pass
    try:
        p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


PR_SET_CHILD_SUBREAPER = 36
PR_GET_CHILD_SUBREAPER = 37


@contextmanager
def child_subreaper():
    """Adopt orphaned grandchildren for the duration, so this process reaps them.

    Whether a killed orphan's `/proc/<pid>` entry disappears is a property of
    whoever inherits it, not of the kill. Under a PID 1 that reaps (systemd on a
    normal host) it vanishes; under a PID 1 that does not (a container, or
    `unshare --pid --fork`) the corpse stays in state `Z` forever and a test
    that waits for the entry to go away waits out its whole deadline and then
    fails, while the process it was asking about has in fact been dead the whole
    time. Becoming the subreaper makes the orphan OURS, so the test can reap it
    itself and read how it died instead of inferring death from an absence.
    """
    libc = ctypes.CDLL("libc.so.6", use_errno=True)
    previous = ctypes.c_int(0)
    restore = libc.prctl(PR_GET_CHILD_SUBREAPER, ctypes.byref(previous),
                         0, 0, 0) == 0
    if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")
    try:
        yield
    finally:
        libc.prctl(PR_SET_CHILD_SUBREAPER,
                   previous.value if restore else 0, 0, 0, 0)


def reap_orphan(pid, note, timeout=5.0):
    """Reap an adopted orphan and return its raw wait status.

    Returns None when the pid is not ours to wait for, which is the case on a
    host whose PID 1 got there first; the caller then has to settle for the
    weaker evidence. Raises `note` if it is ours and still running at the
    deadline, because that is the defect the caller is testing for.
    """
    deadline = time.monotonic() + timeout
    while True:
        try:
            reaped, status = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            return None
        if reaped == pid:
            return status
        if time.monotonic() >= deadline:
            raise AssertionError(
                f"{note}: pid {pid} is still running {timeout:.0f}s later, "
                f"state {reqbench.proc_stat_fields(pid)}"
            )
        time.sleep(0.01)


@contextmanager
def pending_harness_signal(signum):
    """Leave the harness in the state a real INT/TERM leaves it in, then clear.

    `record_harness_interrupt` is the harness's own handler, so this is the same
    module state a delivered signal produces; `signum=0` arms nothing and only
    guarantees the flag is cleared afterwards for whoever injects it later. The
    flag is global, so an uncleared one would make every later test in the
    process behave as though the run were shutting down.
    """
    reqbench._pending_harness_signal = 0
    if signum:
        reqbench.record_harness_interrupt(signum, None)
    try:
        yield
    finally:
        reqbench._pending_harness_signal = 0


def assert_sigkilled(test, pid, status, note):
    """Assert `pid` was KILLED, from its exit status where we have one.

    The status is the direct evidence and says which signal did it. Only when
    the orphan was never ours does this fall back to the procfs entry being
    gone, which is a claim about the reaper as much as about the kill.
    """
    if status is None:
        test.assertIsNone(reqbench.proc_stat_fields(pid), note)
        return
    test.assertTrue(
        os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGKILL,
        f"{note}: it ended on its own with wait status {status:#x}",
    )


def write_graceful_clone_stub(path, state_path, data_dir, name, term_path):
    """Write a VM-free fcvm shape that performs exact cleanup on SIGTERM."""
    quoted_state = shlex.quote(state_path)
    quoted_data = shlex.quote(data_dir)
    quoted_term = shlex.quote(term_path)
    vm_id = os.path.basename(state_path)[:-5]
    # The runtime directory beside the state directory (<runtime>/state/vms/<b>/<id>.json).
    runtime = state_fixture.vm_runtime_dir_of(state_path)
    quoted_runtime = shlex.quote(runtime)
    # The state's JSON around the pid and its start time, encoded here and handed to
    # printf quoted, so a path holding a quote, a dollar sign or a backslash stays JSON.
    head = shlex.quote(f'{{"vm_id":{json.dumps(vm_id)},"name":{json.dumps(name)},"pid":')
    tail = shlex.quote(
        f',"lifecycle_ready":true,"config":{{"vm_runtime_dir":{json.dumps(runtime)},'
        '"network":{"loopback_ip":"127.0.0.1"}}}'
    )
    script = f"""#!/bin/bash
python3 -c 'import ctypes,signal,time; ctypes.CDLL("libc.so.6").prctl(1, signal.SIGKILL); time.sleep(300)' &
child=$!
cleanup() {{
    kill -TERM "$child" 2>/dev/null
    wait "$child" 2>/dev/null
    rm -f {quoted_state} {quoted_state}.lock
    rmdir {quoted_data} {quoted_runtime}
    printf 'SIGTERM\\n' > {quoted_term}
    exit 0
}}
trap cleanup TERM INT
{state_fixture.SH_PUBLISH_STATE}mkdir -p {quoted_data} {quoted_runtime} "$(dirname {quoted_state})"
read -r proc_stat < /proc/$$/stat
proc_stat=${{proc_stat##*) }}
read -ra proc_fields <<< "$proc_stat"
start=${{proc_fields[19]}}
printf '%s%s,"pid_start_time":%s%s\n' {head} "$$" "$start" {tail} | fixture_publish_state {quoted_state}
wait "$child"
"""
    with open(path, "w") as output:
        output.write(script)
    os.chmod(path, 0o755)


class StubStatePublication(unittest.TestCase):
    """A stub's state must not be readable before the stub's state lock exists.

    RED BEFORE THE FIX: the stubs wrote the state and then made the lock. A harness
    that reads the state may SIGKILL the stub at once, and reap_disk refuses to
    remove anything without the lock (#2895).
    """

    def test_the_lock_exists_when_the_state_appears(self):
        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm.json")
            seen = os.path.join(d, "seen")
            # The rename is what makes the state readable: look at that instant.
            script = state_fixture.SH_PUBLISH_STATE + (
                'mv() { [ -e "$2.lock" ] && [ ! -e "$2" ] && : > "$SEEN"; command mv "$@"; }\n'
                "printf '%s\\n' '{\"pid\": 1}' | fixture_publish_state \"$STATE\"\n"
            )
            subprocess.run(
                ["bash", "-c", script], check=True,
                env=dict(os.environ, STATE=state, SEEN=seen),
            )
            self.assertTrue(os.path.exists(seen), "the state appeared before its lock")
            with open(state) as f:
                self.assertEqual(json.load(f), {"pid": 1})

    def test_every_stub_publishes_through_the_shared_function(self):
        here = os.path.dirname(os.path.abspath(__file__))
        # A shell line that makes a lock by hand. A snapshot generation lock is
        # not a state lock.
        own_lock = re.compile(":" + r" >\s*\S*\.lock")
        found = []
        for entry in sorted(os.listdir(here)):
            if entry.startswith("test_") and entry.endswith(".py"):
                with open(os.path.join(here, entry)) as f:
                    found += [
                        f"{entry}:{number}" for number, line in enumerate(f, 1)
                        if own_lock.search(line) and "/snapshots/" not in line
                    ]
        self.assertEqual(found, [], "use state_fixture.SH_PUBLISH_STATE")


class CloneSpawnSignalMask(unittest.TestCase):
    """Every clone must be able to receive the graceful teardown signal.

    RED BEFORE THE FIX: all three request arms blocked SIGINT and SIGTERM before
    Popen.  The mask survives exec, so normal teardown always spent its whole
    timeout and killed fcvm without letting fcvm remove state or disk artifacts.
    """

    def test_shared_spawn_unblocks_child_and_restores_calling_thread_mask(self):
        with tempfile.TemporaryDirectory() as d:
            log = os.path.join(d, "mask.log")
            code = (
                "import json,signal,time;"
                "print(json.dumps(sorted(int(s) for s in "
                "signal.pthread_sigmask(signal.SIG_BLOCK,set()))),flush=True);"
                "time.sleep(300)"
            )
            old_mask = signal.pthread_sigmask(
                signal.SIG_BLOCK, reqbench.TERMINATION_SIGNALS
            )
            proc = None
            try:
                proc = reqbench.spawn_clone_process(
                    [sys.executable, "-c", code], log, dict(os.environ)
                )
                current = signal.pthread_sigmask(signal.SIG_BLOCK, set())
                self.assertTrue(reqbench.TERMINATION_SIGNALS.issubset(current))
                deadline = time.monotonic() + 2
                blocked = None
                while time.monotonic() < deadline:
                    try:
                        with open(log) as source:
                            line = source.readline()
                        if line:
                            blocked = set(json.loads(line))
                            break
                    except FileNotFoundError:
                        pass
                    time.sleep(0.005)
                self.assertIsNotNone(blocked, "spawned child never reported its mask")
                self.assertTrue(
                    blocked.isdisjoint(int(item) for item in reqbench.TERMINATION_SIGNALS),
                    blocked,
                )
                proc.terminate()
                self.assertEqual(proc.wait(timeout=2), -signal.SIGTERM)
            finally:
                signal.pthread_sigmask(signal.SIG_SETMASK, old_mask)
                if proc is not None and proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=2)

    def test_all_request_arms_use_the_shared_spawn_boundary(self):
        for request in (
            reqbench.run_cdp_request,
            reqbench.run_noop_request,
            reqbench.run_exec_request,
        ):
            with self.subTest(request=request.__name__):
                self.assertIn("spawn_clone_process", request.__code__.co_names)
                self.assertNotIn("Popen", request.__code__.co_names)

    def test_normal_request_receives_sigterm_and_cleans_exact_artifacts(self):
        import socket

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            vm_id = "vm-22222222222222222222222222222222"
            state_path = reqbench.vm_state_path(state_dir, vm_id)
            data_dir = reqbench.vm_disk_dir(d, vm_id)
            term_path = os.path.join(d, "term-received")
            stub = os.path.join(d, "fcvm-stub")
            write_graceful_clone_stub(
                stub,
                state_path,
                data_dir,
                "rb-test-run-0-noop",
                term_path,
            )

            listener = socket.socket()
            listener.bind(("127.0.0.1", 0))
            listener.listen(8)
            args = argparse.Namespace(
                fcvm=stub,
                out_dir=d,
                snapshot_tag="",
                serve_pid=1,
                rust_log="off",
                timeout=5.0,
                teardown_timeout=2.0,
                cdp_port=listener.getsockname()[1],
                state_dir=state_dir,
                data_root=d,
                run_id="test-run",
            )
            saved_pending = reqbench._pending_harness_signal
            reqbench._pending_harness_signal = 0
            try:
                record = reqbench.run_noop_request(args, 0)
            finally:
                reqbench._pending_harness_signal = saved_pending
                listener.close()

            self.assertTrue(record["ok"], record)
            self.assertNotIn("timed_out", record["teardown"])
            self.assertTrue(record["teardown"]["all_gone"])
            self.assertTrue(record["teardown"]["disk_cleanup_verified"])
            self.assertTrue(os.path.exists(term_path))
            self.assertFalse(os.path.lexists(state_path))
            self.assertFalse(os.path.lexists(state_path + ".lock"))
            self.assertFalse(os.path.lexists(data_dir))


class TeardownFastReapGuard(unittest.TestCase):
    """teardown_fast must NOT delete the tracking record of a VM it failed to kill.

    RED BEFORE THE FIX: `all_gone` was computed and stored, then the state file was
    removed and the data dir rmtree'd unconditionally, so a parent whose child has
    no pdeathsig produced
        all_gone: False, disk_reaped: [state.json, data/], state exists: False
    with the survivor still in /proc afterwards.
    """

    def test_failed_parent_pin_never_signals_the_numeric_pid(self):
        """A failed pidfd pin leaves no process identity safe to signal."""
        with tempfile.TemporaryDirectory() as d:
            vm_id = "vm-11111111111111111111111111111111"
            state = os.path.join(d, f"{vm_id}.json")
            data = reqbench.vm_disk_dir(d, vm_id)
            with open(state, "w") as f:
                json.dump({"vm_id": vm_id}, f)
            os.makedirs(data)

            real_pidfd_open = reqbench.pidfd_open
            real_kill = reqbench.os.kill
            signalled = []

            def record_kill(pid, sig):
                signalled.append((pid, sig))
                raise AssertionError("an unpinned numeric PID was signalled")

            reqbench.pidfd_open = lambda _pid: None
            reqbench.os.kill = record_kill
            try:
                with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                    reqbench.teardown_fast(424242, d, state, data, 0.01)
            finally:
                reqbench.pidfd_open = real_pidfd_open
                reqbench.os.kill = real_kill

            self.assertEqual(signalled, [])
            self.assertIs(cm.exception.teardown["all_gone"], False)
            self.assertTrue(os.path.exists(state))
            self.assertTrue(os.path.isdir(data))

    def test_survivor_blocks_the_reap_and_raises(self):
        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm-11111111111111111111111111111111.json")
            # Shaped exactly as production builds it — `<data_root>/vm-disks/<bucket>/<vm_id>`
            # — because `reap_disk` now refuses anything that is not strictly below
            # a `vm-disks` root (see ReapDiskPathGuard).
            data = reqbench.vm_disk_dir(d, "vm-11111111111111111111111111111111")
            with open(state, "w") as f:
                json.dump({"vm_id": "vm-11111111111111111111111111111111", "pid": 1}, f)
            os.makedirs(os.path.join(data, "disks"))

            # A parent whose child does NOT inherit a pdeathsig: killing the parent
            # leaves the child running. This is the shape of an unarmed hop.
            p = subprocess.Popen(["bash", "-c", "sleep 300 & wait"])
            try:
                # Give bash a moment to actually fork the child, then confirm.
                deadline = time.monotonic() + 5
                while not reqbench.children_of(p.pid) and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertTrue(reqbench.children_of(p.pid), "bash never forked its child")

                with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                    reqbench.teardown_fast(p.pid, d, state, data, 0.3)

                self.assertIn("NOT reaped", str(cm.exception))
                self.assertTrue(
                    os.path.exists(state),
                    "state file of a VM that survived the kill must NOT be reaped",
                )
                self.assertTrue(
                    os.path.isdir(data),
                    "data dir of a VM that survived the kill must NOT be rmtree'd",
                )
            finally:
                for pid in reqbench.children_of(p.pid):
                    try:
                        os.kill(pid, 9)
                    except ProcessLookupError:
                        pass
                try:
                    os.kill(p.pid, 9)
                except ProcessLookupError:
                    pass
                p.wait(timeout=5)

    def test_clean_teardown_still_reaps_both_artifacts(self):
        """The guard must not disarm the reap on the normal path."""
        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm-11111111111111111111111111111111.json")
            data = reqbench.vm_disk_dir(d, "vm-11111111111111111111111111111111")
            with open(state, "w") as f:
                json.dump({"vm_id": "vm-11111111111111111111111111111111"}, f)
            with open(state + ".lock", "w") as f:
                f.write("")
            with open(state + ".lock", "w") as f:
                f.write("")
            os.makedirs(data)
            p = spawn_pdeathsig_parent(["sleep", "300"])
            wait_for_child(p.pid)
            out = reqbench.teardown_fast(p.pid, d, state, data, 5.0)
            p.wait(timeout=5)
            self.assertTrue(out["all_gone"])
            self.assertEqual(set(out["reaped_children_cpu_ms_by_child"]),
                             set(out["lifetime_cpu_ms_by_child"]))
            self.assertFalse(os.path.exists(state))
            self.assertFalse(os.path.exists(state + ".lock"), "the .json.lock must go too")
            self.assertFalse(os.path.isdir(data))


    def test_a_reaped_helpers_cpu_is_recorded(self):
        """RED BEFORE THE FIX: utime+stime at the kill missed a child that had
        already run and been reaped, the shape of fcvm's cp/nsenter/ip setup
        helpers. Here the pinned child burns CPU in a helper, reaps it, and
        execs sleep; cutime survives the exec."""
        burn = ("import time\nt = time.process_time()\n"
                "while time.process_time() - t < 0.3: pass\n")
        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm-11111111111111111111111111111111.json")
            data = reqbench.vm_disk_dir(d, "vm-11111111111111111111111111111111")
            with open(state, "w") as f:
                json.dump({"vm_id": "vm-11111111111111111111111111111111"}, f)
            with open(state + ".lock", "w") as f:
                f.write("")
            os.makedirs(data)
            p = spawn_pdeathsig_parent(
                ["bash", "-c", f"{sys.executable} -c '{burn}'; exec sleep 300"])
            wait_for_child(p.pid)
            deadline = time.monotonic() + 10
            child = None
            while time.monotonic() < deadline:
                kids = open(f"/proc/{p.pid}/task/{p.pid}/children").read().split()
                child = int(kids[0]) if kids else None
                if child and reqbench.proc_comm(child) == "sleep":
                    break
                time.sleep(0.02)
            self.assertEqual(reqbench.proc_comm(child), "sleep")
            out = reqbench.teardown_fast(p.pid, d, state, data, 5.0)
            p.wait(timeout=5)
        self.assertGreaterEqual(out["reaped_children_cpu_ms_by_child"]["sleep"], 250.0)
        self.assertLess(out["lifetime_cpu_ms_by_child"]["sleep"], 250.0)

    def test_failed_rmtree_aborts_the_run(self):
        """A reap that could not remove the data dir must STOP the schedule.

        RED BEFORE THE FIX: `reap_disk` recorded the EPERM in `out["disk_errors"]`
        and `teardown_fast` returned normally, so main() wrote `ok: true` and ran
        the next rep against a box carrying an un-reapable multi-GB reflink of the
        golden rootfs. Observed:
            teardown_fast returned NORMALLY:
              disk_errors=['/tmp/.../data: [Errno 1] EPERM']
              disk_reaped=['/tmp/.../vm-test.json']  data dir still on disk=True
        `git grep disk_errors` found no reader anywhere in the harness.
        """
        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm-11111111111111111111111111111111.json")
            data = reqbench.vm_disk_dir(d, "vm-11111111111111111111111111111111")
            with open(state, "w") as f:
                json.dump({"vm_id": "vm-11111111111111111111111111111111"}, f)
            with open(state + ".lock", "w") as f:
                f.write("")
            os.makedirs(data)
            real = shutil.rmtree

            def boom(*_a, **_k):
                raise PermissionError(1, "Operation not permitted")

            p = spawn_pdeathsig_parent(["sleep", "300"])
            wait_for_child(p.pid)
            shutil.rmtree = boom
            try:
                with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                    reqbench.teardown_fast(p.pid, d, state, data, 5.0)
            finally:
                shutil.rmtree = real
                p.wait(timeout=5)
            self.assertIn("could not reap", str(cm.exception))
            self.assertTrue(os.path.isdir(data), "the un-reaped dir is still there")
            self.assertTrue(os.path.exists(state), "failed disk reap must retain its state")
            self.assertTrue(os.path.exists(state + ".lock"), "failed disk reap must retain its lock")
            self.assertTrue(cm.exception.teardown.get("disk_errors"))
            self.assertIn(data, cm.exception.teardown.get("disk_reap_failed", []))


class ReapDiskPathGuard(unittest.TestCase):
    """`reap_disk` must refuse a data_dir that is not strictly below vm-disks.

    RED BEFORE THE FIX: every call site computes
    `vm_disk_dir(data_root, state.get("vm_id", ""))`, and an empty
    vm_id makes that `<data_root>/vm-disks/<bucket>/` — a directory `os.path.isdir` accepts,
    which `shutil.rmtree` then empties. That is EVERY VM's disks on the box. Commit
    e1286e3f called this arithmetic catastrophic and guarded only the Rust fixture
    (`an_empty_vm_id_resolves_to_the_shared_disk_root_and_must_be_rejected`); the
    Python harness that does the identical computation, runs under sudo, and
    rmtree's the result was left unguarded.
    """

    def test_an_empty_vm_id_does_not_wipe_the_shared_disk_root(self):
        with tempfile.TemporaryDirectory() as root:
            disks = os.path.join(root, "vm-disks")
            vm_a = "vm-44444444444444444444444444444444"
            vm_b = "vm-55555555555555555555555555555555"
            os.makedirs(reqbench.vm_disk_dir(root, vm_a))
            os.makedirs(reqbench.vm_disk_dir(root, vm_b))
            # A VM that shares the empty id's bucket.
            bucket = os.path.join(disks, reqbench.vm_disks_bucket(""))
            sibling = os.path.join(bucket, "vm-77777777777777777777777777777777")
            os.makedirs(sibling)
            for target in (reqbench.vm_disk_dir(root, ""), os.path.join(disks, "")):
                out: dict = {}
                reaped = reqbench.reap_disk(out, root, "", target)
                self.assertTrue(os.path.isdir(reqbench.vm_disk_dir(root, vm_a)),
                                "another VM's disks were deleted")
                self.assertTrue(os.path.isdir(reqbench.vm_disk_dir(root, vm_b)),
                                "another VM's disks were deleted")
                self.assertTrue(os.path.isdir(sibling), "a bucket was emptied")
                self.assertEqual(reaped, [])
                self.assertTrue(any("vm-disks" in e for e in out.get("disk_errors", [])),
                                f"the refusal must be recorded: {out}")

    def test_a_flat_or_wrong_bucket_path_is_refused(self):
        """Only `vm-disks/<the id's own bucket>/<vm_id>` is a VM's directory: the layout
        before buckets (`vm-disks/<vm_id>`) and another VM's bucket are refused."""
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-88888888888888888888888888888888"
            state = os.path.join(root, f"{vm_id}.json")
            own = reqbench.vm_disk_dir(root, vm_id)
            wrong = os.path.join(
                root, "vm-disks",
                "%02x" % ((int(reqbench.vm_disks_bucket(vm_id), 16) + 1) % 256), vm_id)
            flat = os.path.join(root, "vm-disks", vm_id)
            for bad in (flat, wrong):
                os.makedirs(bad)
                self.assertEqual(reqbench.safe_vm_data_dir(root, state, bad), "", bad)
            os.makedirs(own)
            self.assertEqual(reqbench.safe_vm_data_dir(root, state, own), os.path.realpath(own))

    def test_a_lock_already_removed_by_someone_else_is_not_an_error(self):
        """Under concurrent clones another fcvm's stale-state cleanup can delete
        this clone's lock between reap_disk's lexists and its remove.

        RED BEFORE THE FIX: the ENOENT was recorded as a disk error, the fast
        teardown raised SurvivedTeardown with left=[], and the scale harness
        refused a 2,015-request run over that one request (2026-10-22, s12).
        """
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-66666666666666666666666666666666"
            state = os.path.join(root, f"{vm_id}.json")
            with open(state, "w") as f:
                json.dump({"vm_id": vm_id}, f)
            lock = f"{state}.lock"
            real_lexists = os.path.lexists
            # The lock is there when checked and gone by the remove.
            from unittest import mock
            with mock.patch.object(reqbench.os.path, "lexists",
                                   lambda p: True if p == lock else real_lexists(p)):
                out: dict = {}
                reaped = reqbench.reap_disk(out, root, state, "")
            self.assertNotIn("disk_errors", out)
            self.assertEqual(reaped, [state])
            self.assertFalse(os.path.lexists(state))

    def test_a_tree_another_launch_is_removing_is_still_reaped(self):
        """Every fcvm launch reclaims the runtime directory of a SIGKILLed fcvm
        whose owner lock nobody holds (src/reclaim.rs), so under concurrent
        clones the next launch can remove entries of this clone's directory
        while the fast teardown's rmtree walks it.

        RED BEFORE THE FIX: rmtree's ENOENT on an entry the reclaim had removed
        was recorded as a disk error, the reap returned before the state file,
        and SurvivedTeardown failed the request. One scale run at 8 vCPUs
        failed 183 of 7,560 requests that way, at every rate.
        """
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-77777777777777777777777777777777"
            state = os.path.join(root, f"{vm_id}.json")
            with open(state, "w") as f:
                json.dump({"vm_id": vm_id}, f)
            with open(f"{state}.lock", "w"):
                pass
            vm_dir = reqbench.vm_disk_dir(root, vm_id)
            os.makedirs(os.path.join(vm_dir, "disks"))
            for name in ("disks/rootfs.raw", "container-ready", "vsock.sock"):
                with open(os.path.join(vm_dir, name), "w"):
                    pass
            real_unlink = os.unlink

            def raced_unlink(path, *, dir_fd=None):
                # The reclaim removes the entry first; the walk's own unlink
                # then finds it gone.
                real_unlink(path, dir_fd=dir_fd)
                real_unlink(path, dir_fd=dir_fd)

            out: dict = {}
            with mock.patch.object(os, "unlink", raced_unlink):
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertNotIn("disk_errors", out)
            self.assertEqual(reaped, [vm_dir, state, f"{state}.lock"])
            for p in (vm_dir, state, f"{state}.lock"):
                self.assertFalse(os.path.lexists(p), p)

    def _owned_clone(self, root, vm_id):
        state = os.path.join(root, f"{vm_id}.json")
        with open(state, "w") as f:
            json.dump({"vm_id": vm_id, "pid": 4242, "pid_start_time": 99}, f)
        with open(f"{state}.lock", "w"):
            pass
        vm_dir = reqbench.vm_disk_dir(root, vm_id)
        os.makedirs(os.path.join(vm_dir, "disks"))
        return state, vm_dir

    def test_a_state_another_launch_is_retiring_is_still_reaped(self):
        """Every fcvm launch runs cleanup_stale_state (src/state/manager.rs),
        which takes a dead owner's state lock without waiting and deletes its
        state, temp and lock while holding it. The fast teardown's identity
        check met that lock held.

        RED BEFORE THE FIX: the non-blocking flock failed with EAGAIN, the reap
        recorded "refusing to remove without exact state identity: [Errno 11]
        Resource temporarily unavailable" and SurvivedTeardown failed the
        request (scale runs at 2 and 8 vCPUs, one request each)."""
        import fcntl
        import threading
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            state, vm_dir = self._owned_clone(root, vm_id)
            held = os.open(f"{state}.lock", os.O_RDWR)
            fcntl.flock(held, fcntl.LOCK_EX)

            def retire():
                time.sleep(0.2)
                os.remove(state)
                os.remove(f"{state}.lock")
                fcntl.flock(held, fcntl.LOCK_UN)
                os.close(held)

            t = threading.Thread(target=retire)
            t.start()
            out: dict = {}
            try:
                reaped = reqbench.reap_disk(out, root, state, vm_dir, (4242, 99))
            finally:
                t.join()
            self.assertNotIn("disk_errors", out)
            self.assertEqual(reaped, [vm_dir])
            for p in (vm_dir, state, f"{state}.lock"):
                self.assertFalse(os.path.lexists(p), p)

    def test_a_state_already_retired_is_still_reaped(self):
        """The same cleanup can finish before the reap opens the lock."""
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            state, vm_dir = self._owned_clone(root, vm_id)
            os.remove(state)
            os.remove(f"{state}.lock")
            out: dict = {}
            reaped = reqbench.reap_disk(out, root, state, vm_dir, (4242, 99))
            self.assertNotIn("disk_errors", out)
            self.assertEqual(reaped, [vm_dir])
            self.assertFalse(os.path.lexists(vm_dir))

    def test_a_lock_held_past_the_wait_is_still_refused(self):
        """A holder that does not let go is not a retirement."""
        import fcntl
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-cccccccccccccccccccccccccccccccc"
            state, vm_dir = self._owned_clone(root, vm_id)
            held = os.open(f"{state}.lock", os.O_RDWR)
            fcntl.flock(held, fcntl.LOCK_EX)
            try:
                out: dict = {}
                with mock.patch.object(reqbench, "STATE_LOCK_WAIT_S", 0.1):
                    reaped = reqbench.reap_disk(out, root, state, vm_dir, (4242, 99))
            finally:
                os.close(held)
            self.assertEqual(reaped, [])
            self.assertIn("exact state identity", " ".join(out["disk_errors"]))
            self.assertTrue(os.path.isdir(vm_dir))
            self.assertTrue(os.path.exists(state))

    def test_a_lock_another_launch_recreated_is_not_left_behind(self):
        """cleanup_stale_state opens, creating if needed, the lock of every state
        file in a listing it took earlier, and removes it while holding it once it
        finds the state gone. After a complete reap that lock can exist again for
        a moment.

        RED BEFORE THE FIX: the absence check saw it and SurvivedTeardown failed
        the request with left=['.../vm-<id>.json.lock'] errors=[] (one request
        of a scale probe at 2 vCPUs)."""
        import fcntl
        import threading
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-dddddddddddddddddddddddddddddddd"
            state = os.path.join(root, f"{vm_id}.json")
            lock = f"{state}.lock"
            vm_dir = reqbench.vm_disk_dir(root, vm_id)
            # An fcvm stand-in whose one child dies with it (pdeathsig), so the
            # kill is complete and the reap runs.
            ready = os.path.join(root, "child-ready")
            p = subprocess.Popen(["bash", "-c",
                                  "python3 -c 'import ctypes,signal,time; "
                                  "ctypes.CDLL(\"libc.so.6\").prctl(1, signal.SIGKILL); "
                                  f"open(\"{ready}\", \"w\").close(); "
                                  "time.sleep(600)' & wait"])
            deadline = time.monotonic() + 10
            while not os.path.exists(ready) and time.monotonic() < deadline:
                time.sleep(0.01)
            # The scanner's lock: created once the reap has removed the clone's
            # own state and lock, held, and removed before it lets go.
            from unittest import mock
            real_reap = reqbench.reap_disk
            threads = []

            def reap_then_scan(*a, **k):
                reaped = real_reap(*a, **k)
                held = os.open(lock, os.O_RDWR | os.O_CREAT, 0o600)
                fcntl.flock(held, fcntl.LOCK_EX)

                def scanner():
                    time.sleep(0.3)
                    os.remove(lock)
                    fcntl.flock(held, fcntl.LOCK_UN)
                    os.close(held)

                threads.append(threading.Thread(target=scanner))
                threads[-1].start()
                return reaped

            try:
                with mock.patch.object(reqbench, "reap_disk", reap_then_scan):
                    out = reqbench.teardown_fast(p.pid, root, state, vm_dir, 5.0,
                                                 verify_disk_cleanup=True)
            finally:
                for t in threads:
                    t.join()
                p.kill()
                p.wait()
            self.assertTrue(out["disk_cleanup_verified"], out)
            self.assertFalse(os.path.lexists(lock))

    def test_a_lock_beside_no_state_is_removed_once_free(self):
        """A lock left beside an absent state and directory, with nobody holding
        it, is removed by the absence check, as cleanup_stale_state would."""
        with tempfile.TemporaryDirectory() as root:
            state = os.path.join(root, "vm-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee.json")
            with open(f"{state}.lock", "w"):
                pass
            self.assertEqual(reqbench.left_on_disk(state, ""), [])
            self.assertFalse(os.path.lexists(f"{state}.lock"))

    def test_a_state_that_is_not_an_object_is_refused_and_unlocked(self):
        """RED BEFORE THE FIX: valid JSON that is not an object raised
        AttributeError out of reap_disk with the state lock still held, past the
        refusal record."""
        import fcntl
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-efefefefefefefefefefefefefefefef"
            state, vm_dir = self._owned_clone(root, vm_id)
            with open(state, "w") as f:
                json.dump([4242, 99], f)
            out: dict = {}
            reaped = reqbench.reap_disk(out, root, state, vm_dir, (4242, 99))
            self.assertEqual(reaped, [])
            self.assertIn("exact state identity", " ".join(out["disk_errors"]))
            self.assertTrue(os.path.isdir(vm_dir))
            probe = os.open(f"{state}.lock", os.O_RDWR)
            try:
                fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                os.close(probe)

    @staticmethod
    def _waiting_signal(event):
        """A patch for fcntl.flock that sets event the first time the calling
        thread tries a non-blocking exclusive lock: the reap is then waiting."""
        import fcntl
        import threading
        real = fcntl.flock
        caller = threading.get_ident()

        def flock(fd, op):
            if threading.get_ident() == caller and op == fcntl.LOCK_EX | fcntl.LOCK_NB:
                try:
                    return real(fd, op)
                except BlockingIOError:
                    event.set()
                    raise
            return real(fd, op)
        return flock

    def test_a_lock_replaced_by_a_second_scanner_is_waited_for_too(self):
        """Scanner A holds the lock, unlinks it and lets go; scanner B, from an
        earlier listing, has meanwhile created and holds a new one. The settle
        must wait on B's lock as well."""
        import fcntl
        import threading
        with tempfile.TemporaryDirectory() as root:
            state = os.path.join(root, "vm-abababababababababababababababab.json")
            lock = f"{state}.lock"
            a = os.open(lock, os.O_RDWR | os.O_CREAT, 0o600)
            fcntl.flock(a, fcntl.LOCK_EX)
            b_ready = threading.Event()
            waiting = threading.Event()

            def scanners():
                # Replace the lock only once the settle is waiting on A.
                self.assertTrue(waiting.wait(10))
                os.remove(lock)
                b = os.open(lock, os.O_RDWR | os.O_CREAT, 0o600)
                fcntl.flock(b, fcntl.LOCK_EX)
                b_ready.set()
                fcntl.flock(a, fcntl.LOCK_UN)
                os.close(a)
                time.sleep(0.3)
                os.remove(lock)
                fcntl.flock(b, fcntl.LOCK_UN)
                os.close(b)

            from unittest import mock
            t = threading.Thread(target=scanners)
            t.start()
            try:
                with mock.patch.object(reqbench.fcntl, "flock", self._waiting_signal(waiting)):
                    left = reqbench.left_on_disk(state, "")
            finally:
                waiting.set()
                t.join()
            self.assertTrue(b_ready.is_set())
            self.assertEqual(left, [])

    def test_the_normal_teardown_counts_the_wait_for_a_scanner_lock(self):
        """teardown_total_ms was set before the absence check, so a wait there
        for another launch's lock fell outside the published total."""
        import fcntl
        import threading
        with tempfile.TemporaryDirectory() as d:
            vm_id = "vm-cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd"
            state = os.path.join(d, "state", f"{vm_id}.json")
            os.makedirs(os.path.dirname(state))
            lock = f"{state}.lock"
            held = os.open(lock, os.O_RDWR | os.O_CREAT, 0o600)
            fcntl.flock(held, fcntl.LOCK_EX)
            waiting = threading.Event()

            def scanner():
                # Hold the lock for 0.5 s after the check starts waiting on it.
                waiting.wait(10)
                time.sleep(0.5)
                os.remove(lock)
                fcntl.flock(held, fcntl.LOCK_UN)
                os.close(held)

            from unittest import mock
            p = spawn_pdeathsig_parent(["sleep", "300"])
            wait_for_child(p.pid)
            t = threading.Thread(target=scanner)
            t.start()
            try:
                with mock.patch.object(reqbench.fcntl, "flock", self._waiting_signal(waiting)):
                    out = reqbench.teardown_normal(
                        p, p.pid, 5.0, d, state, reqbench.vm_disk_dir(d, vm_id),
                        verify_disk_cleanup=True)
            finally:
                waiting.set()
                t.join()
                kill_tree(p)
            self.assertTrue(out["disk_cleanup_verified"], out)
            # The wait begins after reap_wall_ms is taken, so it is the part of
            # the total beyond the process reap.
            self.assertGreaterEqual(out["teardown_total_ms"] - out["reap_wall_ms"], 500.0, out)

    def test_a_lock_beside_a_state_is_never_removed(self):
        with tempfile.TemporaryDirectory() as root:
            state = os.path.join(root, "vm-ffffffffffffffffffffffffffffffff.json")
            for p in (state, f"{state}.lock"):
                with open(p, "w"):
                    pass
            self.assertEqual(reqbench.left_on_disk(state, ""), [state, f"{state}.lock"])

    def test_a_real_removal_error_is_still_recorded(self):
        """Only a missing entry is someone else's removal; EACCES stays an error."""
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-99999999999999999999999999999999"
            state = os.path.join(root, f"{vm_id}.json")
            with open(state, "w") as f:
                json.dump({"vm_id": vm_id}, f)
            vm_dir = reqbench.vm_disk_dir(root, vm_id)
            os.makedirs(vm_dir)
            with open(os.path.join(vm_dir, "f"), "w"):
                pass

            def denied(path, *, dir_fd=None):
                raise PermissionError(13, "Permission denied", path)

            out: dict = {}
            with mock.patch.object(os, "unlink", denied):
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertEqual(reaped, [])
            self.assertIn("disk_errors", out)
            self.assertTrue(os.path.lexists(state))

    def test_a_real_per_vm_dir_is_still_reaped(self):
        """The guard must not disarm the ordinary reap."""
        with tempfile.TemporaryDirectory() as root:
            vm_id = "vm-44444444444444444444444444444444"
            state = os.path.join(root, f"{vm_id}.json")
            with open(state, "w") as f:
                json.dump({"vm_id": vm_id}, f)
            dd = os.path.join(reqbench.vm_disk_dir(root, vm_id), "disks")
            os.makedirs(dd)
            out: dict = {}
            reaped = reqbench.reap_disk(
                out, root, state, reqbench.vm_disk_dir(root, vm_id)
            )
            self.assertEqual(
                reaped,
                [reqbench.vm_disk_dir(root, vm_id), state],
            )
            self.assertFalse(os.path.isdir(reqbench.vm_disk_dir(root, vm_id)))
            self.assertNotIn("disk_errors", out)


class ReapExcludesReclaim(unittest.TestCase):
    """#1525: another clone's launch can remove a SIGKILLed clone's tree (fcvm's
    reclaim of an abandoned owner) while the fast teardown's disk reap is inside
    it. On btrfs that concurrent removal made rmtree refuse with "Cannot call
    rmtree on a symbolic link": a `disks` subvolume deleted between rmtree's stat
    and its fstat reports st_dev 0 to the fstat. The reap takes the runtime
    directory's flock, which fcvm stopped taking in cbd6e95e5, and takes a tree
    that disappears under its walk as removed (_remove_tree)."""

    VM_ID = "vm-19299daf02974ac5bdca3da898b8526c"

    def _clone(self, root):
        state = os.path.join(root, "state", f"{self.VM_ID}.json")
        os.makedirs(os.path.dirname(state))
        with open(state, "w") as f:
            json.dump({"vm_id": self.VM_ID}, f)
        vm_dir = reqbench.vm_disk_dir(root, self.VM_ID)
        os.makedirs(os.path.join(vm_dir, "disks"))
        for name in ("disks/rootfs.raw", "firecracker.sock", "pasta.pid"):
            with open(os.path.join(vm_dir, name), "w") as f:
                f.write("x")
        return state, vm_dir

    def test_a_reclaim_cannot_remove_the_tree_under_the_reap(self):
        """RED BEFORE 7d07376b8: the reap's rmtree ran without the directory
        lock, so a remover that tries the exclusive lock and removes the tree
        when it is free removed it under the walk, and on btrfs the walk
        refused with the error the scale run recorded."""
        from unittest import mock
        real_rmtree = shutil.rmtree
        reclaims = []

        def rmtree_beside_a_reclaim(path, *args, **kwargs):
            fd = os.open(path, os.O_RDONLY)
            try:
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    reclaims.append("in use")
                else:
                    # What the kernel does to the walk when a reclaim deletes a
                    # btrfs subvolume under it.
                    reclaims.append("removed")
                    real_rmtree(path)
                    raise OSError("Cannot call rmtree on a symbolic link")
            finally:
                os.close(fd)
            return real_rmtree(path, *args, **kwargs)

        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            out: dict = {}
            with mock.patch.object(shutil, "rmtree", rmtree_beside_a_reclaim):
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertEqual(reclaims, ["in use"], "a reclaim got the lock during the reap's removal")
            self.assertNotIn("disk_errors", out)
            self.assertEqual(reaped, [vm_dir, state])
            self.assertEqual(reqbench.left_on_disk(state, vm_dir), [])

    def test_a_reclaim_that_takes_no_lock_removes_the_tree_under_the_reap(self):
        """RED BEFORE THE FIX: fcvm's reclaim (reclaim::undo_runtime_dir) has
        removed a runtime directory without taking any lock since cbd6e95e5, so
        the reap's flock keeps nothing out, and a pages-mode campaign stopped
        on "vm-disks/<bucket>/vm-<id>: Cannot call rmtree on a symbolic
        link". The hook stands in for that reclaim between the reap's check and
        its walk: it removes the tree, and the walk then reports what btrfs
        makes rmtree report (a `disks` subvolume deleted under it reads st_dev
        0). The tree is gone, so the reap is clean."""
        from unittest import mock
        real_rmtree = shutil.rmtree
        walks = []

        def walk_beside_a_lockless_reclaim(path, *args, **kwargs):
            walks.append(path)
            if len(walks) == 1:
                real_rmtree(path)
                raise OSError("Cannot call rmtree on a symbolic link")
            return real_rmtree(path, *args, **kwargs)

        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            out: dict = {}
            with mock.patch.object(shutil, "rmtree", walk_beside_a_lockless_reclaim):
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertNotIn("disk_errors", out)
            self.assertEqual(walks, [vm_dir])
            self.assertEqual(reaped, [vm_dir, state])
            self.assertEqual(reqbench.left_on_disk(state, vm_dir), [])

    def test_a_reclaim_that_removed_part_of_the_tree_leaves_the_rest_to_the_reap(self):
        """RED BEFORE THE FIX: the reclaim had deleted only the `disks`
        subvolume when the walk refused. The reap walks the tree again and
        removes what is left."""
        from unittest import mock
        real_rmtree = shutil.rmtree
        walks = []

        def walk_beside_a_partial_reclaim(path, *args, **kwargs):
            walks.append(path)
            if len(walks) == 1:
                real_rmtree(os.path.join(path, "disks"))
                raise OSError("Cannot call rmtree on a symbolic link")
            return real_rmtree(path, *args, **kwargs)

        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            out: dict = {}
            with mock.patch.object(shutil, "rmtree", walk_beside_a_partial_reclaim):
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertNotIn("disk_errors", out)
            self.assertEqual(walks, [vm_dir, vm_dir])
            self.assertEqual(reaped, [vm_dir, state])
            self.assertEqual(reqbench.left_on_disk(state, vm_dir), [])

    def test_an_error_that_stays_is_still_recorded(self):
        """A walk that fails while nothing else removes the tree fails every
        time: the reap gives up after REMOVE_TREE_ATTEMPTS walks, records the
        error and keeps the state, the only pointer to the clone's disk."""
        from unittest import mock
        walks = []

        def denied(path, *args, **kwargs):
            walks.append(path)
            raise PermissionError(13, "Permission denied", path)

        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            out: dict = {}
            with mock.patch.object(shutil, "rmtree", denied):
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertEqual(len(walks), reqbench.REMOVE_TREE_ATTEMPTS)
            self.assertEqual(reaped, [])
            self.assertIn("Permission denied", " ".join(out["disk_errors"]))
            self.assertTrue(os.path.isdir(vm_dir))
            self.assertTrue(os.path.lexists(state))

    def test_a_reclaim_holding_the_lock_is_waited_for(self):
        """A reclaim that holds the lock when the reap arrives removes the tree;
        the reap waits for it and finds nothing left, which is a clean reap."""
        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            ready = os.path.join(root, "ready")
            os.mkfifo(ready)
            holder = subprocess.Popen(
                [sys.executable, "-c",
                 "import fcntl, os, shutil, sys, time\n"
                 "fd = os.open(sys.argv[1], os.O_RDONLY)\n"
                 "fcntl.flock(fd, fcntl.LOCK_EX)\n"
                 "open(sys.argv[2], 'w').close()\n"
                 "time.sleep(0.3)\n"
                 "shutil.rmtree(sys.argv[1])\n", vm_dir, ready])
            try:
                with open(ready):
                    pass
                out: dict = {}
                reaped = reqbench.reap_disk(out, root, state, vm_dir)
            finally:
                holder.wait(timeout=30)
            self.assertEqual(holder.returncode, 0)
            self.assertNotIn("disk_errors", out)
            self.assertGreaterEqual(out["disk_lock_wait_ms"], 200.0, out)
            self.assertEqual(reaped, [state])
            self.assertEqual(reqbench.left_on_disk(state, vm_dir), [])

    def test_a_directory_removed_during_the_safety_check_is_still_safe(self):
        """RED BEFORE THE FIX: safe_vm_data_dir asked lexists, then isdir.
        A reclaim that removed the directory between the two made it read as
        an entry that is not a directory, so the reap refused and left the
        clone's state behind (campaign d3389c81 s4: "refusing to remove ... not
        an exact child of .../vm-disks"). The check now takes one lstat, and a
        directory already gone has nothing unsafe about it."""
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            shutil.rmtree(vm_dir)
            real_lexists = os.path.lexists
            # The interleaving: the directory existed for the first look and
            # was gone for the second.
            with mock.patch.object(os.path, "lexists",
                                   side_effect=lambda p: True if p == vm_dir else real_lexists(p)):
                safe = reqbench.safe_vm_data_dir(root, state, vm_dir)
            self.assertEqual(safe, os.path.realpath(vm_dir))
            out: dict = {}
            reaped = reqbench.reap_disk(out, root, state, vm_dir)
            self.assertNotIn("disk_errors", out)
            self.assertEqual(reaped, [state])
            self.assertEqual(reqbench.left_on_disk(state, vm_dir), [])

    def test_an_unreadable_directory_is_refused_and_the_state_lock_released(self):
        """Review of #1816: an lstat error other than "gone" escaped reap_disk
        with the state lock still held. It is now a refusal like any unsafe
        target: recorded, the state kept, the lock released."""
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            # The exact owner, so the reap takes the state lock first.
            with open(state, "w") as f:
                json.dump({"vm_id": self.VM_ID, "pid": 4242, "pid_start_time": 99}, f)
            open(f"{state}.lock", "w").close()
            real_lstat = os.lstat

            def denied(path, *args, **kwargs):
                if os.fspath(path) == vm_dir:
                    raise PermissionError(13, "Permission denied", path)
                return real_lstat(path, *args, **kwargs)

            out: dict = {}
            with mock.patch.object(os, "lstat", denied):
                reaped = reqbench.reap_disk(out, root, state, vm_dir, (4242, 99))
            self.assertEqual(reaped, [])
            self.assertIn("refusing to remove", " ".join(out["disk_errors"]))
            self.assertTrue(os.path.lexists(state))
            lock = f"{state}.lock"
            fd = os.open(lock, os.O_RDWR | os.O_CREAT)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                os.close(fd)

    def test_a_lock_held_past_the_wait_keeps_the_state(self):
        """A holder that does not let go is not a reclaim: the reap records the
        error and keeps the state, the only pointer to the clone's disk."""
        from unittest import mock
        with tempfile.TemporaryDirectory() as root:
            state, vm_dir = self._clone(root)
            fd = os.open(vm_dir, os.O_RDONLY)
            fcntl.flock(fd, fcntl.LOCK_EX)
            try:
                out: dict = {}
                with mock.patch.object(reqbench, "STATE_LOCK_WAIT_S", 0.2):
                    reaped = reqbench.reap_disk(out, root, state, vm_dir)
            finally:
                os.close(fd)
            self.assertEqual(reaped, [])
            self.assertIn("still held", " ".join(out["disk_errors"]))
            self.assertTrue(os.path.isdir(vm_dir))
            self.assertTrue(os.path.lexists(state))


class TeardownNormalLeakVerdict(unittest.TestCase):
    """`teardown_normal` computes `all_gone` and must ACT on it — correctly.

    Two failures in opposite directions, both live on the branch:
      * a real survivor is recorded and then ignored, so `cdp`/`noop` keep running
        the schedule next to a live Firecracker;
      * on the timed_out path the verdict is decided with a ZERO observation
        budget (`max(0.0, t0 + timeout_s - now)` is always 0 by then, and
        `wait_pidfds` returns False without polling at all), so a perfectly clean
        teardown is reported as a leak.
    """

    def test_a_survivor_stops_the_schedule(self):
        """RED BEFORE THE FIX: returned {'timed_out': True, 'all_gone': False} and
        the caller ran the next rep with the survivor still in /proc."""
        p = subprocess.Popen(["bash", "-c", "trap '' TERM; sleep 300 & wait"])
        kids = wait_for_child(p.pid)
        try:
            with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                reqbench.teardown_normal(p, p.pid, 0.4)
            self.assertTrue(cm.exception.teardown.get("survivors"))
            # ...and the survivor was SIGKILLed rather than left on the box.
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                if not any(process_running(k) for k in kids):
                    break
                time.sleep(0.01)
            self.assertEqual(
                [k for k in kids if process_running(k)],
                [],
                "the survivor must be killed before we abort",
            )
        finally:
            kill_tree(p)

    def test_a_clean_timed_out_teardown_is_not_reported_as_a_leak(self):
        """RED BEFORE THE FIX: all_gone=False although the pdeathsig child died
        sub-millisecond — `wait_pidfds` was handed a 0.0 budget and returns False
        without ever polling. Gating on that boolean would abort healthy runs."""
        p = spawn_pdeathsig_parent_ignoring_sigterm(["sleep", "300"])
        try:
            wait_for_child(p.pid)
            out = reqbench.teardown_normal(p, p.pid, 0.4)
        finally:
            kill_tree(p)
        self.assertIs(out.get("timed_out"), True, "SIGTERM was ignored; this must time out")
        self.assertTrue(out["all_gone"],
                        f"pdeathsig child died with its parent, but all_gone={out['all_gone']}")

    def test_capture_inside_an_except_handler_keeps_the_pidfds_open(self):
        """RED BEFORE THE FIX: `freeze_and_capture_children` decided "failed"
        from `sys.exc_info()`, which is non-empty whenever the caller itself runs
        inside an `except` block (the exec arm calls `teardown_normal` from its
        request-error handler). A successful capture then closed the pidfds it
        returned and sent SIGCONT, so the later `close_pidfds` raised EBADF."""
        p = spawn_pdeathsig_parent_ignoring_sigterm(["sleep", "300"])
        try:
            wait_for_child(p.pid)
            try:
                raise TimeoutError("state file never appeared")
            except TimeoutError:
                kids, fds = reqbench.freeze_and_capture_children(p.pid)
            try:
                self.assertTrue(kids)
                for fd in fds:
                    os.fstat(fd)
                reqbench.close_pidfds(fds)
            finally:
                os.kill(p.pid, signal.SIGKILL)
        finally:
            kill_tree(p)

    def test_teardown_normal_from_an_except_handler_closes_each_pidfd_once(self):
        p = spawn_pdeathsig_parent_ignoring_sigterm(["sleep", "300"])
        try:
            wait_for_child(p.pid)
            try:
                raise TimeoutError("state file never appeared")
            except TimeoutError:
                out = reqbench.teardown_normal(p, p.pid, 0.4)
        finally:
            kill_tree(p)
        self.assertTrue(out["all_gone"])

    def test_on_disk_leftovers_are_reaped_but_still_abort_the_run(self):
        """A clean process tree does not excuse leaked clone state.

        This models a noop clone killed after the first null-PID state save but
        before fcvm's post-resume owner save. RED BEFORE THE FIX: normal teardown
        returned ``all_gone: true`` and left both paths forever; the sweeper
        refuses null-PID states.
        """
        with tempfile.TemporaryDirectory() as d:
            vm_id = "vm-11111111111111111111111111111111"
            state = os.path.join(d, "state", f"{vm_id}.json")
            data = reqbench.vm_disk_dir(d, vm_id)
            os.makedirs(os.path.dirname(state))
            os.makedirs(data)
            with open(state, "w") as f:
                json.dump({"vm_id": vm_id, "pid": None}, f)
            with open(state + ".lock", "w") as f:
                f.write("")
            p = spawn_pdeathsig_parent(["sleep", "300"])
            wait_for_child(p.pid)
            with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                reqbench.teardown_normal(
                    p,
                    p.pid,
                    2.0,
                    d,
                    state,
                    data,
                    verify_disk_cleanup=True,
                )
            # Name the abort before reading anything off it. `teardown_normal`
            # raises this same type for a process survivor and for a failed
            # child attribution, and neither reaches the disk stage, so neither
            # carries `disk_cleanup_verified`. A bare subscript turns "the
            # fixture lost a race" into `KeyError: 'disk_cleanup_verified'` and
            # buries the message that says what actually went wrong.
            teardown = cm.exception.teardown
            self.assertIn("left on-disk state", str(cm.exception), teardown)
            self.assertIn(
                "disk_cleanup_verified",
                teardown,
                f"the disk abort must report its verdict: {teardown}",
            )
            self.assertFalse(teardown["disk_cleanup_verified"])
            self.assertFalse(os.path.exists(state))
            self.assertFalse(os.path.exists(state + ".lock"))
            self.assertFalse(os.path.exists(data))


class TeardownReapsBothVmDirectories(unittest.TestCase):
    """A VM has two directories: its disk directory on the store and its runtime directory
    (sockets, pid files, markers), which its state records as config.vm_runtime_dir. RED
    BEFORE THE FIX (#2258, PRRT_kwDOQSXJos69HShL): the teardowns reaped and checked only the
    disk directory, so a SIGKILLed clone's runtime directory survived a request recorded
    disk_cleanup_verified: true."""

    VM = "vm-1111111111111111aaaaaaaaaaaaaaaa"

    def layout(self, d):
        runtime = os.path.join(d, "run", "boot-0123456789abcdef")
        state = os.path.join(runtime, "state", "vms", "a", f"{self.VM}.json")
        os.makedirs(os.path.dirname(state))
        vm_runtime = os.path.join(runtime, "vm", reqbench.bucket_of(self.VM), self.VM[3:15])
        os.makedirs(vm_runtime)
        with open(os.path.join(vm_runtime, "pasta.pid"), "w") as f:
            f.write("1\n")
        data = reqbench.vm_disk_dir(d, self.VM)
        os.makedirs(data)
        record = {"vm_id": self.VM, "pid": None, "config": {"vm_runtime_dir": vm_runtime}}
        with open(state, "w") as f:
            json.dump(record, f)
        return state, data, vm_runtime, record

    def test_a_surviving_runtime_directory_is_left_on_disk(self):
        with tempfile.TemporaryDirectory() as d:
            state, data, vm_runtime, record = self.layout(d)
            self.assertEqual(reqbench.clone_dirs(d, record), (data, vm_runtime))
            os.remove(state)
            os.rmdir(data)
            self.assertEqual(reqbench.left_on_disk(state, data, vm_runtime), [vm_runtime])

    def test_the_reap_removes_the_runtime_directory_with_the_disk_directory(self):
        with tempfile.TemporaryDirectory() as d:
            state, data, vm_runtime, _ = self.layout(d)
            out: dict = {}
            reqbench.reap_disk(out, d, state, data, runtime_dir=vm_runtime)
            self.assertEqual(out.get("disk_errors"), None, out)
            self.assertEqual(reqbench.left_on_disk(state, data, vm_runtime), [])

    def test_a_runtime_directory_that_is_not_the_clones_own_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            state, data, vm_runtime, _ = self.layout(d)
            for wrong in (os.path.dirname(vm_runtime), os.path.join(d, "elsewhere")):
                with self.subTest(wrong=wrong):
                    out: dict = {}
                    reqbench.reap_disk(out, d, state, data, runtime_dir=wrong)
                    self.assertTrue(out.get("disk_errors"), out)
                    self.assertTrue(os.path.exists(state), "the state is the only pointer left")
                    self.assertTrue(os.path.isdir(vm_runtime))
                    os.makedirs(data, exist_ok=True)

    def test_a_teardown_without_the_runtime_directory_cannot_verify(self):
        p = spawn_pdeathsig_parent(["sleep", "300"])
        try:
            wait_for_child(p.pid)
            with tempfile.TemporaryDirectory() as d:
                state, data, _, _ = self.layout(d)
                with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                    reqbench.teardown_normal(p, p.pid, 2.0, d, state, data,
                                             verify_disk_cleanup=True, runtime_dir="")
                self.assertIn("runtime=''", str(cm.exception))
        finally:
            kill_tree(p)


class TeardownAttributionFailure(unittest.TestCase):
    def _artifacts(self, root):
        vm_id = "vm-11111111111111111111111111111111"
        state = os.path.join(root, f"{vm_id}.json")
        data = reqbench.vm_disk_dir(root, vm_id)
        with open(state, "w") as f:
            json.dump({"vm_id": vm_id}, f)
        os.makedirs(data)
        return state, data

    def _invoke(self, mode, proc, root, state, data):
        if mode == "fast":
            return reqbench.teardown_fast(proc.pid, root, state, data, 1.0)
        return reqbench.teardown_normal(
            proc, proc.pid, 1.0, root, state, data
        )

    def test_capture_error_kills_exact_owner_and_retains_disk(self):
        real_capture = reqbench.freeze_and_capture_children
        try:
            for mode in ("fast", "normal"):
                with self.subTest(mode=mode), tempfile.TemporaryDirectory() as d:
                    state, data = self._artifacts(d)
                    proc = spawn_pdeathsig_parent(["sleep", "300"])
                    wait_for_child(proc.pid)

                    def fail_capture(_pid):
                        raise RuntimeError("injected procfs attribution failure")

                    reqbench.freeze_and_capture_children = fail_capture
                    try:
                        with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                            self._invoke(mode, proc, d, state, data)
                        proc.wait(timeout=5)
                    finally:
                        kill_tree(proc)
                    self.assertIs(
                        cm.exception.teardown["child_attribution_established"], False
                    )
                    self.assertTrue(os.path.exists(state))
                    self.assertTrue(os.path.isdir(data))
        finally:
            reqbench.freeze_and_capture_children = real_capture

    def test_empty_child_set_is_never_a_vacuous_success(self):
        for mode in ("fast", "normal"):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as d:
                state, data = self._artifacts(d)
                proc = subprocess.Popen(["sleep", "300"])
                try:
                    with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                        self._invoke(mode, proc, d, state, data)
                    proc.wait(timeout=5)
                finally:
                    kill_tree(proc)
                self.assertIn("no completely pinned child set", str(cm.exception))
                self.assertIs(
                    cm.exception.teardown["child_attribution_established"], False
                )
                self.assertTrue(os.path.exists(state))
                self.assertTrue(os.path.isdir(data))


class CdpFailureIsLabelledOnTheRecord(unittest.TestCase):
    """A cdpdrive `ok: false` that does not RAISE must still label the record.

    RED BEFORE THE FIX: `run_cdp_request` set `rec["ok"] = bool(result["ok"])` and
    nothing else, so the error/stage/failure_class stayed buried under
    `rec["render"]`. `reqanalyze`'s only failure breakdown reads the TOP level
    (`r.get("error", f"rc={r.get('rc')}")`), so a WsClosed transport drop printed
    as `FAILURE x1: rc=None` — the exact separation REVIEW.md's availability gate
    depends on, erased.
    """

    def test_a_non_raising_failure_is_stamped_at_the_top_level(self):
        import cdpdrive

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            fast_state = reqbench.vm_state_path(state_dir, "vm-22222222222222222222222222222222")
            os.makedirs(os.path.dirname(fast_state))
            fast_runtime = state_fixture.vm_runtime_dir_of(fast_state)
            os.makedirs(fast_runtime)
            stub = os.path.join(d, "fcvm-stub")
            child_ready = os.path.join(d, "child-ready")
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/bash\n"
                    f"python3 -c 'import ctypes,signal,time; ctypes.CDLL(\"libc.so.6\").prctl(1, signal.SIGKILL); open(\"{child_ready}\", \"w\").close(); time.sleep(600)' &\n"
                    f"while [ ! -e {child_ready} ]; do sleep 0.01; done\n"
                    "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
                    "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
                    f"{state_fixture.SH_PUBLISH_STATE}fixture_publish_state {fast_state} <<EOF\n"
                    '{"vm_id": "vm-22222222222222222222222222222222", "name": "rb-test-run-0-fast", "pid": $$, '
                    '"pid_start_time": $start, "lifecycle_ready": true, "config": {"vm_runtime_dir": "'
                    + fast_runtime + '", "network": {"loopback_ip": "127.0.0.1"}}}\n'
                    "EOF\n"
                    "wait\n"
                )
            os.chmod(stub, 0o755)
            # A listener so wait_port succeeds without a VM.
            import socket
            srv = socket.socket()
            srv.bind(("127.0.0.1", 0))
            srv.listen(8)
            port = srv.getsockname()[1]

            real_drive = cdpdrive.drive
            cdpdrive.drive = lambda _a: {
                "ok": False, "error": "WsClosed: connection closed mid-frame",
                "failure_class": "transport", "stage": "navigate", "stages": {},
            }
            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off",
                timeout=10.0, teardown_timeout=5.0, cdp_port=port,
                state_dir=state_dir, data_root=d, ws_url="", run_id="test-run",
            )
            try:
                rec = reqbench.run_cdp_request(args, 0, fast=True)
            finally:
                cdpdrive.drive = real_drive
                srv.close()
            self.assertIs(rec["ok"], False)
            self.assertIn("WsClosed", rec.get("error", ""))
            self.assertEqual(rec.get("failure_class"), "transport")
            self.assertEqual(rec.get("failure_stage"), "navigate")
            # The request does not read the memory server. Its window is kept
            # by main()'s loop (ServeWindows), which ends it only once the
            # server has acknowledged the clone.
            for key in ("serve_cpu_before", "serve_cpu_after"):
                self.assertNotIn(key, rec)

    def test_cdp_response_waits_for_lifecycle_ready_before_fast_teardown(self):
        """A serving port is not yet permission to tear down clone setup."""
        import cdpdrive
        import socket

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            vm_id = "vm-22222222222222222222222222222222"
            data_dir = reqbench.vm_disk_dir(d, vm_id)
            state_path = reqbench.vm_state_path(state_dir, vm_id)
            os.makedirs(os.path.dirname(state_path))
            os.makedirs(data_dir)
            runtime_dir = state_fixture.vm_runtime_dir_of(state_path)
            os.makedirs(runtime_dir)
            child_ready = os.path.join(d, "child-ready")
            owner_wait_entered = os.path.join(d, "owner-wait-entered")
            owner_wait_release = os.path.join(d, "owner-wait-release")
            stub = os.path.join(d, "fcvm-stub")

            server = socket.socket()
            server.bind(("127.0.0.1", 0))
            server.listen(8)
            port = server.getsockname()[1]
            name = "rb-test-run-0-fast"
            initial = json.dumps({
                "vm_id": vm_id,
                "name": name,
                "pid": "PID",
                "pid_start_time": "START",
                "lifecycle_ready": False,
                "config": {"vm_runtime_dir": runtime_dir, "network": {"loopback_ip": "127.0.0.1"}},
            })
            ready = json.dumps({
                "vm_id": vm_id,
                "name": name,
                "pid": "PID",
                "pid_start_time": "START",
                "lifecycle_ready": True,
                "config": {"vm_runtime_dir": runtime_dir, "network": {"loopback_ip": "127.0.0.1"}},
            })
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/bash\n"
                    f"python3 -c 'import ctypes,signal,time; ctypes.CDLL(\"libc.so.6\").prctl(1, signal.SIGKILL); open(\"{child_ready}\", \"w\").close(); time.sleep(600)' &\n"
                    f"while [ ! -e {child_ready} ]; do sleep 0.01; done\n"
                    "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
                    "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
                    f"{state_fixture.SH_PUBLISH_STATE}"
                    f"printf '%s\\n' '{initial}' | sed -e \"s/\\\"PID\\\"/$$/\" -e \"s/\\\"START\\\"/$start/\" | fixture_publish_state {state_path}\n"
                    f"( while [ ! -e {owner_wait_entered} ] && [ ! -e {owner_wait_release} ]; do sleep 0.01; done; "
                    f"if [ -e {owner_wait_entered} ]; then sleep 0.25; "
                    f"printf '%s\\n' '{ready}' | sed -e \"s/\\\"PID\\\"/$$/\" -e \"s/\\\"START\\\"/$start/\" > {state_path}.tmp; "
                    f"mv {state_path}.tmp {state_path}; fi ) &\n"
                    "wait\n"
                )
            os.chmod(stub, 0o755)

            real_drive = cdpdrive.drive
            real_wait_state_owned = reqbench.wait_state_owned
            cdpdrive.drive = lambda _args: {"ok": True, "stages": {}}
            owner_wait_calls = []

            def mark_owner_wait(*call_args, **call_kwargs):
                owner_wait_calls.append(True)
                open(owner_wait_entered, "w").close()
                return real_wait_state_owned(*call_args, **call_kwargs)

            reqbench.wait_state_owned = mark_owner_wait
            answers = []

            def told(record):
                answers.append((dict(record), list(owner_wait_calls)))
                # A callback that fails is the caller's fault, not the request's.
                raise RuntimeError("the caller's callback failed")

            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off",
                timeout=5.0, teardown_timeout=5.0, cdp_port=port,
                state_dir=state_dir, data_root=d, ws_url="", run_id="test-run",
                on_answer=told,
            )
            try:
                rec = reqbench.run_cdp_request(args, 0, fast=True)
            finally:
                open(owner_wait_release, "w").close()
                cdpdrive.drive = real_drive
                reqbench.wait_state_owned = real_wait_state_owned
                server.close()

            self.assertTrue(rec["ok"])
            # A caller that starts its next request while this clone is torn
            # down is told once, when the answer is in hand: the request's time
            # is set, and neither the owner wait nor the teardown has begun.
            self.assertEqual(len(answers), 1)
            answered, owner_waits_before = answers[0]
            self.assertTrue(answered["ok"])
            self.assertEqual(answered["blocking_ms"], rec["blocking_ms"])
            self.assertNotIn("teardown", answered)
            self.assertEqual(owner_waits_before, [])
            # The callback raised: the request is still the answered one, with its owner
            # wait and teardown done, and the record says what the callback did.
            self.assertIn("the caller's callback failed", rec["on_answer_error"])
            self.assertNotIn("error", rec)
            # reqscale's request function (_make_request_fn) times each corpus
            # scale request from these three monotonic stamps, and refuses a
            # successful record without artifact_ns; run_cdp_request set none
            # of them, so every request of a corpus scale run was refused
            # (2026-10-22: "successful request record is missing artifact_ns").
            self.assertLess(rec["started_monotonic_ns"], rec["artifact_monotonic_ns"])
            self.assertLessEqual(rec["artifact_monotonic_ns"], rec["finished_monotonic_ns"])
            self.assertAlmostEqual(
                (rec["artifact_monotonic_ns"] - rec["started_monotonic_ns"]) / 1e6,
                rec["blocking_ms"], delta=1.0)
            self.assertEqual(owner_wait_calls, [True])
            self.assertTrue(os.path.exists(owner_wait_entered))
            self.assertGreaterEqual(rec["state_owner_wait_ms"], 150.0, rec)
            self.assertTrue(rec["teardown"]["all_gone"])
            self.assertFalse(os.path.lexists(state_path))
            self.assertFalse(os.path.lexists(data_dir))

    def test_scale_request_hooks_place_the_clone_and_sample_its_faults(self):
        """reqscale passes spawn_prefix (its cgroup guard) and a per-request
        firecracker_fault_probe; run_cdp_request must use both.

        RED BEFORE THE FIX: it ignored both. Every clone of a scale run ran in
        the driver's cgroup (2026-10-22: the FILE cgroup's cpu.stat stayed at 0
        while the driver's held 739 s), and no request carried
        firecracker_process_faults_ready_to_artifact, which reqscale_analyze
        requires of every row, so no scale run could be analyzed.
        """
        import cdpdrive
        import socket

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            vm_id = "vm-33333333333333333333333333333333"
            state_path = reqbench.vm_state_path(state_dir, vm_id)
            os.makedirs(os.path.dirname(state_path))
            os.makedirs(reqbench.vm_disk_dir(d, vm_id))
            runtime_dir = state_fixture.vm_runtime_dir_of(state_path)
            os.makedirs(runtime_dir)
            child_ready = os.path.join(d, "child-ready")
            guard_ran = os.path.join(d, "guard-ran")
            stub = os.path.join(d, "fcvm-stub")
            guard = os.path.join(d, "guard")

            server = socket.socket()
            server.bind(("127.0.0.1", 0))
            server.listen(8)
            port = server.getsockname()[1]
            name = "rb-test-run-0-fast"
            ready = json.dumps({
                "vm_id": vm_id,
                "name": name,
                "pid": "PID",
                "pid_start_time": "START",
                "lifecycle_ready": True,
                "config": {"vm_runtime_dir": runtime_dir, "network": {"loopback_ip": "127.0.0.1"}},
            })
            with open(guard, "w") as f:
                f.write(f"#!/bin/bash\necho $$ > {guard_ran}\nexec \"$@\"\n")
            os.chmod(guard, 0o755)
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/bash\n"
                    f"python3 -c 'import ctypes,signal,time; ctypes.CDLL(\"libc.so.6\").prctl(1, signal.SIGKILL); open(\"{child_ready}\", \"w\").close(); time.sleep(600)' &\n"
                    f"while [ ! -e {child_ready} ]; do sleep 0.01; done\n"
                    "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
                    "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
                    f"{state_fixture.SH_PUBLISH_STATE}"
                    f"printf '%s\\n' '{ready}' | sed -e \"s/\\\"PID\\\"/$$/\" -e \"s/\\\"START\\\"/$start/\" | fixture_publish_state {state_path}\n"
                    "wait\n"
                )
            os.chmod(stub, 0o755)

            calls = []

            class Probe:
                def begin(self, pid):
                    calls.append(("begin", pid))

                def finish(self):
                    calls.append(("finish",))
                    return {"pid": 7, "minor_faults": 3, "major_faults": 0}

            def drive(_args):
                calls.append(("drive",))
                return {"ok": True, "stages": {}}

            real_drive = cdpdrive.drive
            cdpdrive.drive = drive
            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off",
                timeout=5.0, teardown_timeout=5.0, cdp_port=port,
                state_dir=state_dir, data_root=d, ws_url="", run_id="test-run",
                spawn_prefix=[guard], firecracker_fault_probe=Probe(),
            )
            try:
                rec = reqbench.run_cdp_request(args, 0, fast=True)
            finally:
                cdpdrive.drive = real_drive
                server.close()

            self.assertTrue(rec["ok"], rec)
            # The guard execs fcvm, so it ran as the very process whose pid
            # the state file names and the probe pins.
            self.assertTrue(os.path.exists(guard_ran), "spawn_prefix was not run")
            with open(guard_ran) as f:
                guard_pid = int(f.read())
            self.assertEqual(rec["state_owner_pid"], guard_pid)
            self.assertEqual(calls, [("begin", guard_pid), ("drive",), ("finish",)])
            self.assertEqual(
                rec["firecracker_process_faults_ready_to_artifact"],
                {"pid": 7, "minor_faults": 3, "major_faults": 0})


class ScaleClonesStayInTheirBackendCgroup(unittest.TestCase):
    """`--no-swap` moved Firecracker into /fcvm.slice/fcvm-<pid>.scope, out of
    the backend cgroup reqscale's guard placed the clone in. fcvm now refuses it
    without a cgroup of the VM's own, which a guarded clone and an unprivileged
    one do not get.

    RED BEFORE THE FIX: every clone a scale run started passed `--no-swap`. In
    one run at 8 vCPUs all 7,560 clones logged the move, and reqscale's
    membership check failed 3 requests ("firecracker-def pid ... is outside run
    cgroup ...: /fcvm.slice/fcvm-<pid>.scope") whose sample came after it.
    """

    def argv(self, euid=0, **extra):
        from unittest import mock
        seen = []

        def spawn(cmd, log, env):
            seen.append(list(cmd))
            raise RuntimeError("stop after the spawn")

        with tempfile.TemporaryDirectory() as d:
            args = argparse.Namespace(
                fcvm="/bin/false", out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off", timeout=1.0,
                teardown_timeout=1.0, cdp_port=1, state_dir=d, data_root=d, ws_url="",
                run_id="t", **extra)
            with mock.patch.object(reqbench, "spawn_clone_process", spawn), \
                    mock.patch.object(reqbench.os, "geteuid", return_value=euid):
                try:
                    reqbench.run_cdp_request(args, 0, fast=True)
                except RuntimeError:
                    pass
        self.assertEqual(len(seen), 1, seen)
        return seen[0]

    def test_a_guarded_scale_clone_does_not_ask_to_leave_its_cgroup(self):
        argv = self.argv(spawn_prefix=["/guard", "--"])
        self.assertEqual(argv[:3], ["/guard", "--", "/bin/false"])
        self.assertNotIn("--no-swap", argv)

    def test_a_serial_clone_keeps_no_swap(self):
        argv = self.argv()
        self.assertEqual(argv[0], "/bin/false")
        self.assertIn("--no-swap", argv)

    def test_an_unprivileged_serial_clone_does_not_ask_for_no_swap(self):
        argv = self.argv(euid=1000)
        self.assertEqual(argv[0], "/bin/false")
        self.assertNotIn("--no-swap", argv)


class ExecArmTimeoutDoesNotReapALiveClone(unittest.TestCase):
    """The exec arm's timeout path must not delete a live microVM's only record.

    RED BEFORE THE FIX: `run_exec_request` SIGKILLed fcvm, waited only on fcvm
    ITSELF, then unconditionally `reap_disk`'d the state file AND rmtree'd
    `vm-disks/<vm_id>`. `children_of()` was never called — and it cannot be called
    after the kill, because `/proc/<fcvm>/task/*/children` is gone by then, so the
    survivors are unrecoverable. Observed:
        timed_out=True
        reaped=['.../state/vm-red.json', '.../vm-disks/vm-red']
        orphan child still alive=True   rootfs still on disk=False
    i.e. the rootfs was deleted underneath a running child. This is the same rule
    `teardown_fast` enforces at its `if not all_gone:` guard, bypassed.
    """

    def test_a_surviving_child_blocks_the_reap_and_raises(self):
        from unittest import mock

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            exec_state = reqbench.vm_state_path(state_dir, "vm-22222222222222222222222222222222")
            os.makedirs(os.path.dirname(exec_state))
            disks = reqbench.vm_disk_dir(d, "vm-22222222222222222222222222222222")
            os.makedirs(disks)
            marker = os.path.join(disks, "rootfs.raw")
            with open(marker, "w") as f:
                f.write("golden reflink")
            # Publishing state through an external `cat` adds a transient direct
            # child. Hold that child across the initial capture, then let it exit
            # before the timeout capture so the fixture regression is deterministic.
            slow_cat = os.path.join(d, "cat")
            with open(slow_cat, "w") as f:
                f.write("#!/bin/bash\n/bin/cat \"$@\"\nsleep 0.2\n")
            os.chmod(slow_cat, 0o755)
            stub = os.path.join(d, "fcvm-stub")
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/bash\n"
                    "sleep 300 &\n"     # UNARMED child: survives parent SIGKILL
                    f"{state_fixture.SH_PUBLISH_STATE}"
                    "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
                    "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
                    "printf '{\"vm_id\": \"vm-22222222222222222222222222222222\", "
                    "\"name\": \"rb-test-run-0-exec\", \"pid\": %s, "
                    "\"pid_start_time\": %s, \"lifecycle_ready\": true}\\n' "
                    f'"$$" "$start" | fixture_publish_state {exec_state}\n'
                    "wait\n"
                )
            os.chmod(stub, 0o755)
            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off",
                timeout=0.6, teardown_timeout=0.4,
                state_dir=state_dir, data_root=d, run_id="test-run",
            )
            with mock.patch.dict(
                os.environ,
                {"PATH": d + os.pathsep + os.environ["PATH"]},
            ):
                try:
                    returned = reqbench.run_exec_request(args, 0)
                except reqbench.SurvivedTeardown as error:
                    cm = error
                else:
                    self.fail(f"live-child exec teardown returned instead of aborting: {returned}")
            rec = cm.record
            try:
                self.assertTrue(rec.get("survivors"), f"no survivor list in {rec}")
                self.assertIs(rec.get("disk_reap_skipped"), True)
                self.assertTrue(os.path.exists(marker),
                                "rootfs of a live child must NOT be reaped")
                self.assertTrue(os.path.exists(exec_state),
                                "the state file is the only record that child is ours")
            finally:
                for pid in rec.get("survivors", {}):
                    try:
                        os.kill(int(pid), 9)
                    except (ProcessLookupError, PermissionError, ValueError):
                        pass


class TeardownFastCpuAccounting(unittest.TestCase):
    """The CPU-accounting windows must not be dominated by the harness's own spin.

    RED BEFORE THE FIX: the control window was `while time.monotonic()-t0 < 0.05:
    pass`, so `control_busy_cores` came back at 3.0-3.4 on this box against ~2.0
    for the same ambient load measured over a sleep — one full core of the
    harness's own `pass` loop, then multiplied by the whole reclaim window.
    """

    def setUp(self):
        # machine_counter_tracks_this_process memoizes into a module global,
        # because whether /proc/stat encloses this process is a property of the
        # host and re-measuring it burns a core for ~320 ms per call. That is
        # right in production and wrong across tests: the frozen-counter test
        # mocks the counter, caches False, and every later test then reads that
        # cached answer instead of asking. Observed as
        #   test_the_probe_reports_this_host_tracks_its_own_processes
        #   AssertionError: False is not true
        # on a host that tracks perfectly well. Reset per test so each one
        # measures what it claims to.
        reqbench._MACHINE_COUNTER_TRACKS = None

    def test_control_window_does_not_measure_our_own_spin(self):
        from unittest import mock

        p = spawn_pdeathsig_parent(["sleep", "300"])
        wait_for_child(p.pid)
        before = self_cpu_ms()
        calls = []
        real_machine = reqbench.machine_cpu_ms
        real_self = reqbench.self_cpu_ms

        def machine_counter():
            calls.append("machine")
            return real_machine()

        def self_counter():
            calls.append("self")
            return real_self()

        with (
            mock.patch.object(reqbench, "machine_cpu_ms", side_effect=machine_counter),
            mock.patch.object(reqbench, "self_cpu_ms", side_effect=self_counter),
        ):
            out = reqbench.teardown_fast(p.pid, "", "", "", 5.0)
        spent = self_cpu_ms() - before
        p.wait(timeout=5)
        self.assertEqual(
            calls,
            ["machine", "self", "self", "machine"] * 2,
            "each host-wide counter window must strictly enclose its harness window",
        )
        # 50 ms of control window: a spin would put >=45 ms of user time in it.
        # The harness counter advances in 10 ms jiffies here, so compare to the
        # measured wall window rather than demanding a sub-tick absolute 5 ms.
        self.assertLess(
            out["control_harness_cpu_ms"],
            0.5 * out["control_wall_ms"],
            f"control window burned {out['control_harness_cpu_ms']:.1f} ms of OUR cpu "
            f"(total call {spent:.1f} ms) — it is spinning, so control_busy_cores "
            f"({out['control_busy_cores']:.2f}) is ambient + the harness",
        )
        self.assertGreaterEqual(out["control_busy_cores"], 0.0)
        self.assertLessEqual(
            out["control_busy_cores_lo"], out["control_busy_cores"]
        )
        self.assertLessEqual(
            out["control_busy_cores"], out["control_busy_cores_hi"]
        )
        self.assertEqual(
            out["machine_cpu_source"],
            "/proc/stat:busy(user,nice,system,irq,softirq,steal)",
        )
        self.assertEqual(out["harness_cpu_source"], "/proc/self/stat:utime+stime")

    def test_cpu_residual_clamps_only_within_declared_resolution(self):
        uncertainty = reqbench.CPU_RESIDUAL_UNCERTAINTY_MS
        within = reqbench.bounded_cpu_residual(0.0, uncertainty / 2)
        self.assertLess(within["raw_ms"], 0.0)
        self.assertEqual(within["point_ms"], 0.0)
        self.assertEqual(within["lo_ms"], 0.0)
        self.assertGreater(within["hi_ms"], 0.0)
        self.assertIs(within["clamped"], True)

        normal = reqbench.bounded_cpu_residual(30.0, 10.0)
        self.assertEqual(normal["raw_ms"], 20.0)
        self.assertEqual(normal["point_ms"], 20.0)
        self.assertLessEqual(normal["lo_ms"], normal["point_ms"])
        self.assertLessEqual(normal["point_ms"], normal["hi_ms"])
        self.assertIs(normal["clamped"], False)

    def test_cpu_residual_rejects_an_impossible_negative_delta(self):
        """A machine counter that MOVED, but by less than the harness it encloses.

        The machine figure must be non-zero. A zero is a different condition
        entirely (the counter does not track this process at all) and is
        asserted separately below; using zero here made this test pass for a
        reason it did not intend.

        `tracks` states the environment: a host whose /proc/stat DOES enclose
        its processes. On such a host a shortfall this large is a real
        accounting bug and must still be raised as one.
        """
        with self.assertRaisesRegex(RuntimeError, "smaller than enclosed"):
            reqbench.bounded_cpu_residual(
                10.0, reqbench.CPU_RESIDUAL_UNCERTAINTY_MS + 100.0,
                tracks=lambda: True,
            )

    def test_a_dead_machine_counter_is_named_not_reported_as_a_violation(self):
        """machine=0 while the harness burned CPU means the counter is unusable.

        Observed on GitHub-hosted runners: machine=0.000000ms against
        harness=150.000000ms. That is not the measurement disagreeing with
        itself, it is /proc/stat not tracking this process, and reporting it as
        an enclosure violation sent a reader hunting an accounting bug that did
        not exist while the bench suite passed on every real bench host.
        """
        with self.assertRaises(reqbench.MachineCpuCounterUnusable) as caught:
            reqbench.bounded_cpu_residual(
                0.0, reqbench.CPU_RESIDUAL_UNCERTAINTY_MS + 10.0,
                tracks=lambda: False,
            )
        self.assertIn("does not track this process", str(caught.exception))

        # And it must NOT fire when the harness used nothing worth enclosing:
        # a genuinely idle window legitimately reads zero on both counters.
        quiet = reqbench.bounded_cpu_residual(0.0, 0.0)
        self.assertEqual(quiet["raw_ms"], 0.0)

    def test_one_tick_of_movement_is_not_tracking_either(self):
        """RED BEFORE THE FIX: the guard asked `machine_ms == 0.0`.

        That classified the GitHub-hosted runner correctly the first time
        (machine=0.000000ms harness=150.000000ms) and wrongly the next, when the
        same host reported

            machine=10.000000ms harness=160.000000ms raw=-150.000000ms

        One 10 ms jiffy is the counter's resolution, not evidence that it
        tracks us, so the `== 0.0` test let the identical environment through as
        an enclosure violation and failed the bench suite again.

        The classifier is now the probe, not the magnitude of the shortfall, so
        the SAME numbers land on either side depending only on what the host can
        actually do.
        """
        observed = (10.0, 160.0)  # verbatim from the failing CI job
        with self.assertRaises(reqbench.MachineCpuCounterUnusable):
            reqbench.bounded_cpu_residual(*observed, tracks=lambda: False)
        with self.assertRaisesRegex(RuntimeError, "smaller than enclosed"):
            reqbench.bounded_cpu_residual(*observed, tracks=lambda: True)

    def test_a_cpu_measurement_failure_does_not_abort_the_teardown(self):
        """RED BEFORE THE FIX: teardown reported "NOT reaped" for a reaped VM.

        bounded_cpu_residual runs AFTER the kill, the wait and t_gone, so by the
        time it can fail the process set is already terminal. Letting it
        propagate made teardown_fast raise SurvivedTeardown with

            state  and data  NOT reaped: host CPU delta is smaller than
            enclosed harness CPU delta: machine=30.000000ms harness=160.000000ms

        which is a statement about the MEASUREMENT dressed up as a statement
        about the PROCESSES. On GitHub-hosted runners it failed the bench suite
        for a teardown that had worked, and it set disk_reap_skipped on a VM
        whose disk was safe to reap.

        Fail-closed belongs on PUBLICATION: the figure is withheld and the error
        recorded, so a reader gets a KeyError rather than a plausible number.
        """
        from unittest import mock

        with child_subreaper():
            p = spawn_pdeathsig_parent(["sleep", "300"])
            kids = []
            statuses = {}
            try:
                wait_for_child(p.pid)
                kids = reqbench.children_of(p.pid)
                self.assertEqual(len(kids), 1, "parent never forked its child")

                boom = RuntimeError(
                    "host CPU delta is smaller than enclosed harness CPU delta")
                with mock.patch.object(
                        reqbench, "bounded_cpu_residual", side_effect=boom):
                    out = reqbench.teardown_fast(p.pid, "", "", "", 5.0)
                self.assertEqual(
                    p.wait(timeout=5), -signal.SIGKILL,
                    "fast teardown did not SIGKILL its direct owner",
                )
                for pid in kids:
                    note = f"fast teardown left pdeathsig child {pid} running"
                    statuses[pid] = reap_orphan(pid, note)
            finally:
                if p.poll() is None:
                    kill_tree(p)
                for pid in kids:
                    if pid in statuses:
                        continue
                    fields = reqbench.proc_stat_fields(pid)
                    if fields is not None and fields[0] not in ("Z", "X", "x"):
                        try:
                            os.kill(pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                    statuses[pid] = reap_orphan(
                        pid, f"cleanup could not reap pdeathsig child {pid}")

        self.assertTrue(out["all_gone"], "the process set must still be reaped")
        self.assertNotIn("disk_reap_skipped", out,
                         "a measurement failure must not skip the disk reap")
        self.assertIn("per_child_cpu", out,
                      "per-child CPU is measured before the residual and must survive it")
        self.assertIn("RuntimeError", out["cpu_residual_error"] or "",
                      "the measurement error must be recorded, not swallowed")
        for absent in ("machine_cpu_ms_net", "control_busy_cores",
                       "cpu_residual_uncertainty_ms"):
            self.assertNotIn(absent, out,
                             f"{absent} must be ABSENT, not zeroed, when unmeasurable")
        for pid in kids:
            assert_sigkilled(
                self, pid, statuses[pid],
                f"child {pid} survived a teardown that reported success",
            )

    def test_the_probe_reports_this_host_tracks_its_own_processes(self):
        """The probe must say yes HERE, or it would excuse every real violation.

        A probe that answered "not tracking" on a normal Linux host would turn
        the enclosure check into a no-op everywhere — the fail-open shape this
        repo keeps finding. This is a bench host; /proc/stat encloses it.
        """
        self.assertTrue(
            reqbench.machine_counter_tracks_this_process(),
            "/proc/stat did not reflect a deliberate CPU burn by this process; "
            "if that is true of this host the enclosure check cannot work here",
        )

    def test_the_probe_reports_a_frozen_counter_as_untracked(self):
        """And it must say no when the machine counter does not move."""
        from unittest import mock

        with mock.patch.object(reqbench, "machine_cpu_ms", return_value=100.0):
            self.assertFalse(
                reqbench.machine_counter_tracks_this_process(),
                "a machine counter frozen across a deliberate burn is not tracking",
            )

    def test_ambient_load_alone_does_not_look_like_tracking(self):
        """The case a single burn window cannot distinguish.

        A counter that EXCLUDES this process but advances steadily because the
        box is busy satisfies `machine_delta >= spent - tolerance` on its own.
        The probe then declares the host healthy, and bounded_cpu_residual
        raises RuntimeError -- "your accounting is wrong" -- where it should
        raise MachineCpuCounterUnusable -- "this host cannot be measured". The
        operator is sent to debug the wrong thing, and nothing in the record
        says so.

        Here the stub counter grows purely with WALL time at 4 cores' worth of
        ambient load and never reflects our burn. Paired windows cancel it: the
        idle and burn windows are the same length, so ambient contributes
        equally to both and the difference is ~0.

        RED WITHOUT THE PAIRED DESIGN: the single-window version compared
        4 x window against our ~1 x window of burn and answered True.
        """
        from unittest import mock

        start = time.monotonic()

        def ambient_only():
            # 4 cores of unrelated work, entirely independent of what we burn.
            return (time.monotonic() - start) * 1000.0 * 4

        with mock.patch.object(reqbench, "machine_cpu_ms", side_effect=ambient_only):
            self.assertFalse(
                reqbench.machine_counter_tracks_this_process(),
                "a counter that only reflects ambient load was read as tracking "
                "this process; on a busy host that turns the enclosure check "
                "into a no-op",
            )

    def test_choppy_ambient_does_not_condemn_the_host(self):
        """Fluctuating load must read as "cannot tell", not as "not tracking".

        Pairing cancels STEADY ambient but amplifies FLUCTUATING ambient: a
        load that starts or stops between the idle and burn windows lands in
        the difference at full weight. Observed live -- two test suites running
        concurrently made the probe condemn this host (median excess dragged
        below tolerance), failing the positive-control test above once per
        ~six runs.

        The stub alternates ambient between 0 and 8 cores per WINDOW, the
        worst case: every idle window quiet, every burn window loud, then the
        reverse -- excesses scatter far beyond tolerance. A probe that trusts
        its median here condemns the host; one that notices the pairs disagree
        must fail toward "tracks" (keeping the strict violation path live) and
        must NOT memoize, because choppiness describes the moment, not the
        host.

        RED WITHOUT THE FIX: the median-only version returns False.
        """
        from unittest import mock

        # Four calls bracket each pair: idle start, idle end, burn start, burn
        # end. The deltas between consecutive calls are therefore
        # [idle-window, gap, burn-window, gap] per pair. Ambient of 8 cores
        # lands in pair 0's IDLE window (excess strongly negative), pair 1's
        # BURN window (strongly positive), nowhere in pair 2 (zero), and so on
        # -- the pairs DISAGREE, which is what distinguishes chop from a
        # counter that genuinely excludes this process (whose excesses agree
        # near zero; that case is the frozen/ambient tests above and must
        # still be condemned). The first stub of this test alternated ambient
        # IDENTICALLY in every pair, so all five excesses were equal, the
        # spread was zero, and the probe rightly condemned it -- a stub of
        # consistent chop is a stub of a broken counter.
        w = 8.0 * 320.0  # 8 cores for one ~320 ms window, in ms of CPU
        deltas = iter([0.0,  # first read
                       w, 0.0, 0.0, 0.0,    # pair 0: loud idle  -> excess -w
                       0.0, 0.0, w, 0.0,    # pair 1: loud burn  -> excess +w
                       0.0, 0.0, 0.0, 0.0,  # pair 2: quiet      -> excess 0
                       w, 0.0, 0.0, 0.0,    # pair 3: loud idle  -> excess -w
                       0.0, 0.0, w, 0.0])   # pair 4: loud burn  -> excess +w
        state = {"clock": 0.0}

        def choppy():
            state["clock"] += next(deltas, 0.0)
            return state["clock"]

        with mock.patch.object(reqbench, "machine_cpu_ms", side_effect=choppy):
            self.assertTrue(
                reqbench.machine_counter_tracks_this_process(),
                "a choppy ambient made the probe condemn the host; 'the pairs "
                "disagree' must read as 'cannot tell', not as 'not tracking'",
            )
        self.assertIsNone(
            reqbench._MACHINE_COUNTER_TRACKS,
            "a cannot-tell verdict was memoized; the next campaign inherits a "
            "guess about a moment, not a fact about the host",
        )

    def test_reclaim_sampler_does_not_burn_a_core(self):
        """The RECLAIM window must not spin either — the control window is only half.

        RED BEFORE THE FIX: `sample_all_until_gone` was a `while live and ...` loop
        with no sleep, no yield and no backoff, INSIDE the window whose CPU it
        reports. Measured on this box against a child that outlives its parent by
        ~0.5 s:
            reap_wall_ms=541.3  harness_cpu_ms=540.0   (100% of a core)
            machine_cpu_ms=630.0  machine_cpu_ms_excess=-17.9
        A NEGATIVE reclaim excess is physically impossible and is direct evidence
        the subtraction is broken: the subtrahend is a ~540 ms quantity quantized
        to one jiffy, and the signal it is meant to expose is "< 20 ms".
        """
        p = subprocess.Popen(["bash", "-c", "sleep 0.6 & wait"])
        wait_for_child(p.pid)
        out = reqbench.teardown_fast(p.pid, "", "", "", 5.0)
        p.wait(timeout=5)
        self.assertGreater(out["reap_wall_ms"], 300, "the child must outlive the kill")
        self.assertIn("sample_period_s", out, "the residual bias must be quantifiable")
        self.assertLess(
            out["harness_cpu_ms"],
            0.2 * out["reap_wall_ms"],
            f"the reclaim sampler burned {out['harness_cpu_ms']:.1f} ms cpu over "
            f"{out['reap_wall_ms']:.1f} ms wall "
            f"({100 * out['harness_cpu_ms'] / out['reap_wall_ms']:.0f}% of a core) "
            f"INSIDE the window whose CPU it reports",
        )

    def test_reclaim_cpu_is_reported_as_an_interval_not_a_bare_zero(self):
        """A sub-tick reclaim is `0.0 +/- one tick`, never a hard 0.0.

        RED BEFORE THE FIX: per_child_cpu carried only
        {'cpu_before_ms': 0.0, 'cpu_final_ms': 0.0, 'reclaim_cpu_ms': 0.0,
         'complete': False} — zero CPU quoted with zero uncertainty on data whose
        resolution is 1000/CLK_TCK ms (10 ms here). AGENTS.md defect 6.
        """
        p = spawn_pdeathsig_parent(["sleep", "300"])
        try:
            deadline = time.monotonic() + 10
            while not reqbench.children_of(p.pid) and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(reqbench.children_of(p.pid), "child never appeared")
            out = reqbench.teardown_fast(p.pid, "", "", "", 10.0)
        finally:
            kill_tree(p)
        self.assertTrue(out["all_gone"], "the pdeathsig child should have died with its parent")
        self.assertEqual(out["tick_ms"], 1000.0 / reqbench.CLK_TCK)
        self.assertTrue(out["per_child_cpu"], "no children were tracked")
        for name, c in out["per_child_cpu"].items():
            self.assertIn("below_resolution", c, f"{name} has no resolution flag")
            self.assertIn("reclaim_cpu_ms_hi", c, f"{name} has no upper bound")
            if c["reclaim_cpu_ms"] == 0.0:
                self.assertTrue(c["below_resolution"])
                self.assertEqual(c["reclaim_cpu_ms_hi"], 2 * out["tick_ms"])

    def test_the_child_wait_settles_on_exec_not_on_fork(self):
        """The pre-exec window is real, and waiting for the fork does not close it.

        RED BEFORE THE FIX: `test_every_tracked_child_gets_a_cpu_sample` waited
        for `len(children_of(pid)) >= 2` and then read `proc_comm`. Between fork
        and execve a child still carries its parent's comm, so that read can
        return "python3" for a child that will become "lingersleep". It did, on
        a GitHub-hosted runner, on 2026-08-16.

        This makes the window deterministic with a 0.5 s `preexec_fn` instead of
        hoping to catch a sub-millisecond one, and asserts both halves: the
        fork-only wait observes the parent's comm, and the exec-aware wait does
        not.
        """
        with tempfile.TemporaryDirectory() as d:
            child = os.path.join(d, "slowexec")
            shutil.copy("/bin/sleep", child)
            p = spawn_slow_exec_parent(child, 0.5)
            try:
                # The fork-only wait: exactly what the old precondition did.
                deadline = time.monotonic() + 10
                while (
                    len(reqbench.children_of(p.pid)) < 1
                    and time.monotonic() < deadline
                ):
                    time.sleep(0.005)
                kids = reqbench.children_of(p.pid)
                self.assertEqual(len(kids), 1, "parent never forked its child")
                self.assertEqual(
                    reqbench.proc_comm(kids[0]),
                    reqbench.proc_comm(p.pid),
                    "the pre-exec window did not reproduce, so this test proves "
                    "nothing about the wait — the child already carried its own "
                    "comm the moment the fork became visible",
                )
                # The exec-aware wait, on the same live process.
                kids, comms = wait_for_execed_children(p.pid, 1, 10)
                self.assertEqual(
                    comms, ["slowexec"],
                    "wait_for_execed_children returned before execve replaced comm",
                )
            finally:
                p.kill()
                p.wait(timeout=5)
                for k in kids:
                    try:
                        os.kill(k, signal.SIGKILL)
                    except (ProcessLookupError, PermissionError):
                        pass

    def test_every_tracked_child_gets_a_cpu_sample(self):
        """A fast child must not be skipped because a slow one was sampled first.

        RED BEFORE THE FIX: `{name: sample_until_gone(pid, deadline) for ...}` ran
        SEQUENTIALLY, so a later child was not looked at until every earlier one
        had gone. `/proc/<pid>/task/<tid>/children` is in FORK order (verified),
        so putting the long-lived child first and a short-lived one second makes
        the defect deterministic: by the time the second child's turn came it had
        been reaped, `proc_stat_fields` returned None on the very first read, and
        its `reclaim_cpu_ms` was recorded as null. Observed:
            AssertionError: ['fastexit'] != []
            these tracked children were never sampled at all: ['fastexit']
        """
        with tempfile.TemporaryDirectory() as d:
            # Distinct comms, so the two children cannot collide in `tracked`.
            linger = os.path.join(d, "lingersleep")
            fast = os.path.join(d, "fastexit")
            shutil.copy("/bin/sleep", linger)
            shutil.copy("/bin/sleep", fast)
            p = spawn_mixed_parent(linger, fast)
            try:
                kids, comms = wait_for_execed_children(p.pid, 2, 10)
                self.assertEqual(len(kids), 2, "parent never forked both children")
                # Precondition: the child that dies FIRST must be SECOND in fork
                # order, or this test is not exercising the ordering defect at all.
                self.assertEqual(
                    comms, ["lingersleep", "fastexit"],
                    "fork order is not [linger, fast]; the ordering defect is not exercised",
                )
                # `lingersleep` has no pdeathsig, so it survives and teardown_fast
                # (correctly) refuses to reap and raises. The partial record it
                # carries is what this test inspects.
                with self.assertRaises(reqbench.SurvivedTeardown) as cm:
                    reqbench.teardown_fast(p.pid, "", "", "", 1.0)
                out = cm.exception.teardown
                # Name the failure. teardown_fast raises SurvivedTeardown from
                # three points BEFORE it samples CPU (attribution unprovable,
                # owner set unpinnable, measure_fast_reap failed), and on those
                # paths the record has no per_child_cpu at all. Reading it blind
                # turned a diagnosable environment failure into a bare KeyError
                # in CI, which said nothing about which path fired.
                # This used to branch on a MachineCpuCounterUnusable cause and
                # return early. That branch can no longer fire: the residual
                # errors are now caught inside measure_fast_reap and converted
                # to cpu_residual_error, so neither MachineCpuCounterUnusable
                # nor a plain enclosure RuntimeError escapes as a cause, and
                # per_child_cpu is produced on every host. A branch that cannot
                # execute is the shape AGENTS.md names, so it is gone rather
                # than left looking like it covers something.
                self.assertIn(
                    "per_child_cpu",
                    out,
                    "teardown failed BEFORE the CPU sampling this test inspects. "
                    f"reason={cm.exception.args[0] if cm.exception.args else '?'} "
                    f"attribution={out.get('child_attribution_established')} "
                    f"measurement_error={out.get('measurement_error')} "
                    f"keys={sorted(out)}",
                )
                missing = [n for n, c in out["per_child_cpu"].items()
                           if c["cpu_final_ms"] is None]
                self.assertEqual(
                    missing,
                    [],
                    f"these tracked children were never sampled at all: {missing} "
                    f"(all: {out['per_child_cpu']})",
                )
            finally:
                kill_tree(p)


class ExecWitnessCounting(unittest.TestCase):
    """`_execed_children` counts exec witnesses; it does not poll every child.

    RED BEFORE THE FIX, all three, against `settled = len(kids) >= want and
    all(c is not None and c != parent_comm for c in comms)`:

        AssertionError: False is not true : one exec'd child satisfies want=1
        AssertionError: True is not false : an unreadable comm is not an exec witness
        AssertionError: True is not false : an unreadable parent comm proves nothing
    """

    @contextmanager
    def _procfs(self, kids, comms):
        """Stub `children_of`/`proc_comm`. `comms` maps pid -> comm."""
        real_children, real_comm = reqbench.children_of, reqbench.proc_comm
        reqbench.children_of = lambda pid: list(kids)
        reqbench.proc_comm = lambda pid: comms[pid]
        try:
            yield
        finally:
            reqbench.children_of, reqbench.proc_comm = real_children, real_comm

    def test_an_unrelated_child_does_not_hide_a_ready_one(self):
        """`all(...)` made every child a precondition for any one of them.

        A parent that has forked two children, one of which has exec'd, has
        the one child `wait_for_execed_children(pid, 1, timeout)` asked for.
        Requiring the other to have exec'd too makes that call time out and
        the caller assert on a name it never waited for.
        """
        with self._procfs([10, 11], {10: "fastexit", 11: "python3"}):
            kids, comms, settled = _execed_children(1, 1, "python3")
        self.assertEqual(kids, [10, 11])
        self.assertEqual(comms, ["fastexit", "python3"])
        self.assertTrue(settled, "one exec'd child satisfies want=1")

    def test_two_wanted_is_still_two(self):
        """Counting witnesses must not settle below `want`."""
        with self._procfs([10, 11], {10: "fastexit", 11: "python3"}):
            _, _, settled = _execed_children(1, 2, "python3")
        self.assertFalse(settled, "only one child has exec'd")
        with self._procfs([10, 11], {10: "fastexit", 11: "lingersleep"}):
            _, _, settled = _execed_children(1, 2, "python3")
        self.assertTrue(settled, "both children have exec'd")

    def test_an_unreadable_comm_is_not_an_exec_witness(self):
        """`proc_comm` swallows the OSError and returns `""`.

        `"" != parent_comm` is true, so an unreadable `/proc/<pid>/comm` used
        to report an `execve` that was never observed — the caller then read
        the name it was waiting for from a child that may still be pre-exec.
        """
        with self._procfs([10], {10: ""}):
            _, _, settled = _execed_children(1, 1, "python3")
        self.assertFalse(settled, "an unreadable comm is not an exec witness")

    def test_an_unreadable_parent_comm_proves_nothing(self):
        """With no parent comm there is nothing for a child's to differ from."""
        with self._procfs([10], {10: "python3"}):
            _, _, settled = _execed_children(1, 1, "")
        self.assertFalse(settled, "an unreadable parent comm proves nothing")


class FindStateIsEventDriven(unittest.TestCase):
    """find_state must not burn a core while the measured clone is restoring.

    RED BEFORE THE FIX: `while time.monotonic() < deadline:` with an os.listdir +
    json.load of every file and no sleep. Measured 400 ms of harness CPU for a
    400 ms wait with 8 unrelated state files present — 100% of one core, at the
    exact instant a 2-vCPU clone is restoring on the same box.
    """

    def test_waiting_for_the_state_file_costs_no_cpu(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = state_fixture.make_store(os.path.join(tmp, "state"))
            for i in range(8):  # unrelated files, as on a real box
                state_fixture.write_vm_state(
                    d, f"vm-other{i}", {"vm_id": f"o{i}", "pid": 900000 + i})

            target = reqbench.vm_state_path(d, "vm-mine")
            os.makedirs(os.path.dirname(target), exist_ok=True)

            def writer():
                time.sleep(0.4)
                tmp = target + ".tmp"
                with open(tmp, "w") as f:
                    json.dump({
                        "vm_id": "vm-mine",
                        "pid": 123456,
                        "pid_start_time": 789,
                        "name": "mine",
                    }, f)
                os.rename(tmp, target)

            watch = reqbench.StateWatch(d)  # registered BEFORE the writer starts
            th = threading.Thread(target=writer)
            th.start()
            t0 = time.monotonic()
            c0 = self_cpu_ms()
            path, st = reqbench.find_state(
                d,
                123456,
                time.monotonic() + 10,
                watch,
                fcvm_start_time=789,
            )
            wall_ms = (time.monotonic() - t0) * 1000
            cpu_ms = self_cpu_ms() - c0
            th.join()
            watch.close()

            self.assertIsNotNone(st, "did not find the state file")
            self.assertEqual(path, target)
            self.assertGreater(wall_ms, 300, "the file landed at +400 ms; sanity check")
            self.assertLess(
                cpu_ms,
                0.1 * wall_ms,
                f"burned {cpu_ms:.0f} ms cpu over {wall_ms:.0f} ms wall "
                f"({100 * cpu_ms / wall_ms:.0f}% of a core) — this is a spin, not a wait",
            )

    def test_state_is_findable_by_name_when_pid_is_null(self):
        """fcvm writes the state file with `pid: null` until POST-RESUME.

        RED BEFORE THE FIX: `scan_state`/`find_state` matched only on pid, so the
        entire window between the first save and the post-resume pid write was
        invisible — and a file left behind with a null pid is never removed by
        fcvm's own sweeper either (`cleanup_stale_state` bails on a null pid).
        """
        with tempfile.TemporaryDirectory() as tmp:
            d = state_fixture.make_store(os.path.join(tmp, "state"))
            p = state_fixture.write_vm_state(
                d, "vm-x", {"vm_id": "vm-x", "pid": None, "name": "rb-1-0-fast"})
            path, st = reqbench.scan_state(d, 4242, "rb-1-0-fast")
            self.assertEqual(path, p)
            self.assertEqual(st["vm_id"], "vm-x")
            # ...and a pid-only scan still finds nothing, which is the bug's shape.
            self.assertEqual(reqbench.scan_state(d, 4242)[0], None)

    def test_pre_spawn_null_state_is_never_adopted_or_reaped(self):
        """A refused clone cannot inherit debris with the same requested name."""
        with tempfile.TemporaryDirectory() as tmp:
            d = state_fixture.make_store(os.path.join(tmp, "state"))
            vm_id = "vm-66666666666666666666666666666666"
            data_dir = reqbench.vm_disk_dir(tmp, vm_id)
            name = "rb-reused-run-0-noop"
            os.makedirs(data_dir)
            state_path = state_fixture.write_vm_state(
                d, vm_id, {"vm_id": vm_id, "pid": None, "name": name})

            before_spawn = reqbench.state_path_baseline(d)
            path, state = reqbench.scan_state(
                d,
                4242,
                name,
                123456,
                before_spawn,
            )
            self.assertIsNone(path)
            self.assertIsNone(state)

            out = {}
            self.assertEqual(
                reqbench.reap_disk(
                    out,
                    d,
                    state_path,
                    data_dir,
                    (4242, 123456),
                ),
                [],
            )
            self.assertTrue(os.path.exists(state_path))
            self.assertTrue(os.path.isdir(data_dir))
            self.assertIn("exact state identity", " ".join(out["disk_errors"]))

            # A genuinely new null-PID path published after the baseline remains
            # discoverable for diagnostics; the old path never becomes eligible.
            new_vm_id = "vm-77777777777777777777777777777777"
            new_path = state_fixture.write_vm_state(
                d, new_vm_id, {"vm_id": new_vm_id, "pid": None, "name": name})
            self.assertEqual(
                reqbench.scan_state(
                    d, 4242, name, 123456, before_spawn
                )[0],
                new_path,
            )

    def test_refused_clone_retains_pre_spawn_same_name_state(self):
        """The recovery path must not feed stale paths into teardown."""
        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            vm_id = "vm-99999999999999999999999999999999"
            name = "rb-reused-run-0-noop"
            state_path = reqbench.vm_state_path(state_dir, vm_id)
            data_dir = reqbench.vm_disk_dir(d, vm_id)
            os.makedirs(os.path.dirname(state_path))
            os.makedirs(data_dir)
            with open(state_path, "w") as f:
                json.dump({"vm_id": vm_id, "pid": None, "name": name}, f)
            with open(state_path + ".lock", "w") as f:
                f.write("")
            stub = os.path.join(d, "refused-fcvm")
            with open(stub, "w") as f:
                f.write("#!/bin/bash\nexit 42\n")
            os.chmod(stub, 0o755)
            args = argparse.Namespace(
                fcvm=stub,
                out_dir=d,
                snapshot_tag="",
                serve_pid=1,
                rust_log="off",
                timeout=2.0,
                teardown_timeout=0.1,
                cdp_port=9222,
                state_dir=state_dir,
                data_root=d,
                run_id="reused-run",
            )

            with self.assertRaises(reqbench.SurvivedTeardown) as raised:
                reqbench.run_noop_request(args, 0)
            record = raised.exception.record
            self.assertFalse(record["ok"])
            self.assertIsNot(
                record["teardown"].get("disk_cleanup_verified"), True
            )
            self.assertNotIn("recovered_state_by_name", record)
            self.assertTrue(os.path.exists(state_path))
            self.assertTrue(os.path.isdir(data_dir))

    def test_reused_pid_with_wrong_start_time_never_owns_or_reaps_state(self):
        """The same numeric PID is not the process identity."""
        with tempfile.TemporaryDirectory() as tmp:
            d = state_fixture.make_store(os.path.join(tmp, "state"))
            p = subprocess.Popen(["sleep", "300"])
            try:
                start_time = reqbench.proc_stat_fields(p.pid)[3]
                vm_id = "vm-88888888888888888888888888888888"
                name = "rb-reused-pid-0-fast"
                data_dir = reqbench.vm_disk_dir(tmp, vm_id)
                os.makedirs(data_dir)
                state_path = state_fixture.write_vm_state(d, vm_id, {
                    "vm_id": vm_id,
                    "name": name,
                    "pid": p.pid,
                    "pid_start_time": start_time + 1,
                    "lifecycle_ready": True,
                })

                self.assertIsNone(
                    reqbench.scan_state(
                        d,
                        p.pid,
                        name,
                        start_time,
                        frozenset(),
                        allow_unowned=False,
                    )[0]
                )
                watch = reqbench.StateWatch(d)
                try:
                    with self.assertRaisesRegex(TimeoutError, "never recorded"):
                        reqbench.wait_state_owned(
                            state_path,
                            p.pid,
                            time.monotonic(),
                            watch,
                            p,
                            start_time,
                            name,
                        )
                finally:
                    watch.close()

                out = {}
                self.assertEqual(
                    reqbench.reap_disk(
                        out, d, state_path, data_dir, (p.pid, start_time)
                    ),
                    [],
                )
                self.assertTrue(os.path.exists(state_path))
                self.assertTrue(os.path.isdir(data_dir))
                self.assertIn("expected exact owner", " ".join(out["disk_errors"]))
            finally:
                p.kill()
                p.wait(timeout=5)

    def test_waits_for_post_resume_owner_without_polling_or_early_teardown(self):
        """Port readiness can precede the state file's owner-PID update."""
        with tempfile.TemporaryDirectory() as d:
            store = state_fixture.make_store(os.path.join(d, "state"))
            p = subprocess.Popen(["sleep", "300"])
            start_time = reqbench.proc_stat_fields(p.pid)[3]
            state_path = state_fixture.write_vm_state(
                store, "vm-x", {"vm_id": "vm-x", "pid": None, "name": "rb-x"})
            watch = reqbench.StateWatch(store)

            def claim_state():
                time.sleep(0.2)
                tmp = state_path + ".tmp"
                with open(tmp, "w") as f:
                    json.dump({
                        "vm_id": "vm-x", "pid": p.pid, "name": "rb-x",
                        "pid_start_time": start_time,
                        "lifecycle_ready": True,
                    }, f)
                os.rename(tmp, state_path)

            th = threading.Thread(target=claim_state)
            th.start()
            t0 = time.monotonic()
            try:
                state = reqbench.wait_state_owned(
                    state_path,
                    p.pid,
                    time.monotonic() + 5,
                    watch,
                    p,
                    start_time,
                    "rb-x",
                )
            finally:
                watch.close()
                th.join()
                p.kill()
                p.wait(timeout=5)
            self.assertEqual(state["pid"], p.pid)
            self.assertGreater(time.monotonic() - t0, 0.15)

    def test_process_exit_interrupts_owner_wait_immediately(self):
        with tempfile.TemporaryDirectory() as d:
            state_path = os.path.join(d, "vm-x.json")
            with open(state_path, "w") as f:
                json.dump({"vm_id": "vm-x", "pid": None, "name": "rb-x"}, f)
            watch = reqbench.DirWatch(d)
            p = subprocess.Popen(["true"])
            start_time = reqbench.proc_stat_fields(p.pid)[3]
            p.wait(timeout=5)
            t0 = time.monotonic()
            try:
                with self.assertRaisesRegex(RuntimeError, "before claiming state"):
                    reqbench.wait_state_owned(
                        state_path,
                        p.pid,
                        time.monotonic() + 30,
                        watch,
                        p,
                        start_time,
                        "rb-x",
                    )
            finally:
                watch.close()
            self.assertLess(time.monotonic() - t0, 0.5)


class WaitPortAttributesEarlyCloneExit(unittest.TestCase):
    def test_exited_clone_fails_immediately_with_log_tail(self):
        with tempfile.TemporaryDirectory() as d:
            log = os.path.join(d, "clone.log")
            with open(log, "wb") as f:
                p = subprocess.Popen(
                    [sys.executable, "-c", "print('clone admission refused')"],
                    stdout=f,
                    stderr=f,
                )
                p.wait(timeout=5)
            t0 = time.monotonic()
            with self.assertRaises(RuntimeError) as cm:
                reqbench.wait_port(
                    "127.0.0.1:9", time.monotonic() + 30, p, log
                )
            self.assertLess(time.monotonic() - t0, 0.5)
            self.assertIn("exited with status 0", str(cm.exception))
            self.assertIn("clone admission refused", str(cm.exception))

    def test_listener_that_opens_after_deadline_is_not_accepted(self):
        import socket

        with tempfile.TemporaryDirectory() as d:
            log = os.path.join(d, "clone.log")
            with open(log, "w") as f:
                f.write("clone still starting\n")
            proc = subprocess.Popen(["sleep", "5"])
            server = socket.socket()
            server.bind(("127.0.0.1", 0))
            endpoint = f"127.0.0.1:{server.getsockname()[1]}"

            def listen_late():
                time.sleep(0.15)
                server.listen(1)

            thread = threading.Thread(target=listen_late)
            thread.start()
            started = time.monotonic()
            try:
                with self.assertRaises(TimeoutError):
                    reqbench.wait_port(
                        endpoint, time.monotonic() + 0.05, proc, log
                    )
            finally:
                thread.join()
                server.close()
                proc.kill()
                proc.wait(timeout=5)
            self.assertLess(time.monotonic() - started, 0.4)


class WsUrlPrewiring(unittest.TestCase):
    """A prewired --ws-url must be re-hosted onto THIS clone's endpoint.

    RED BEFORE THE FIX: reqbench passed `ws_url=args.ws_url` verbatim into the
    per-clone Namespace, so a single URL named one fixed 127.x.y.z:port for the
    whole run while every clone had its own address.
    """

    def test_netloc_is_rebuilt_from_this_clones_endpoint(self):
        got = reqbench.clone_ws_url(
            "ws://127.0.0.99:9223/devtools/page/DEADBEEF", "127.0.0.19:9223"
        )
        self.assertEqual(got, "ws://127.0.0.19:9223/devtools/page/DEADBEEF")

    def test_path_carrying_the_target_id_is_preserved(self):
        got = reqbench.clone_ws_url("ws://x:1/devtools/page/ABC123", "127.0.0.5:9223")
        self.assertTrue(got.endswith("/devtools/page/ABC123"))


class ExecArmTimeout(unittest.TestCase):
    """A slow exec rep must be recorded as a failure, not abort the whole run.

    RED BEFORE THE FIX: `rc = proc.wait(timeout=...)` was bare, so
    subprocess.TimeoutExpired propagated out of run_exec_request AND out of main,
    orphaning the spawned fcvm (no pdeathsig from Python, harness is not a
    subreaper) with its whole VM tree into the next run.
    """

    def test_timeout_is_recorded_and_the_child_is_killed(self):
        with tempfile.TemporaryDirectory() as d:
            sd = state_fixture.make_store(os.path.join(d, "state"))
            stub = os.path.join(d, "fcvm-stub")
            child_ready = os.path.join(d, "exec-child-ready")
            state = reqbench.vm_state_path(sd, "vm-33333333333333333333333333333333")
            os.makedirs(os.path.dirname(state))
            data = reqbench.vm_disk_dir(d, "vm-33333333333333333333333333333333")
            os.makedirs(data)
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/bash\n"
                    f"python3 -c 'import ctypes,signal,time; ctypes.CDLL(\"libc.so.6\").prctl(1, signal.SIGKILL); open(\"{child_ready}\", \"w\").close(); time.sleep(600)' &\n"
                    f"while [ ! -e {child_ready} ]; do sleep 0.01; done\n"
                    "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
                    "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
                    f"{state_fixture.SH_PUBLISH_STATE}fixture_publish_state {state} <<EOF\n"
                    '{"vm_id": "vm-33333333333333333333333333333333", "name": "rb-test-run-0-exec", "pid": $$, "pid_start_time": $start, "lifecycle_ready": true}\n'
                    "EOF\n"
                    "wait\n"
                )
            os.chmod(stub, 0o755)
            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off",
                # Hang guards only: the timeout itself is driven below, once the
                # stub is established, so host speed does not decide the outcome.
                timeout=120.0, teardown_timeout=60.0,
                state_dir=sd, data_root=d, run_id="test-run",
            )
            before = set(reqbench.children_of(os.getpid()))
            real_wait = reqbench.wait_pidfds
            waits = []

            def expire_the_first_wait(fds, timeout_s, interruptible=False):
                # The first wait is the one on the stub's exit, which never
                # comes: give it a budget that has run out.
                waits.append(timeout_s)
                if len(waits) == 1:
                    return real_wait(fds, 0.0, interruptible)
                return real_wait(fds, timeout_s, interruptible)

            reqbench.wait_pidfds = expire_the_first_wait
            try:
                rec = reqbench.run_exec_request(args, 0)  # must NOT raise
            finally:
                reqbench.wait_pidfds = real_wait
            self.assertIs(rec["ok"], False)
            self.assertIs(rec["timed_out"], True)
            leaked = [
                pid for pid in reqbench.children_of(os.getpid())
                if pid not in before and process_running(pid)
            ]
            self.assertEqual(leaked, [], f"stub survived the timeout: {leaked}")

    def _args_for_stub_with_cont_trap(self, trap_body, extra_setup=""):
        """Exec-arm args for a stub whose SIGCONT trap changes its child set.

        The harness sends SIGCONT only after it has pinned the stub's direct
        children, so whatever the trap does happens strictly between the two
        reads of that set. `trap_body` runs in the stub on that SIGCONT.
        """
        d = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, d, ignore_errors=True)
        stub = os.path.join(d, "fcvm-stub")
        child_ready = os.path.join(d, "exec-child-ready")
        sd = state_fixture.make_store(os.path.join(d, "state"))
        state = reqbench.vm_state_path(sd, "vm-44444444444444444444444444444444")
        os.makedirs(os.path.dirname(state))
        os.makedirs(reqbench.vm_disk_dir(d, "vm-44444444444444444444444444444444"))
        fifo = os.path.join(d, "release")
        os.mkfifo(fifo)
        with open(stub, "w") as f:
            f.write(
                "#!/bin/bash\n"
                f"{extra_setup.format(fifo=fifo)}"
                f"python3 -c 'import ctypes,signal,time; ctypes.CDLL(\"libc.so.6\").prctl(1, signal.SIGKILL); open(\"{child_ready}\", \"w\").close(); time.sleep(600)' &\n"
                "main_child=$!\n"
                f"while [ ! -e {child_ready} ]; do sleep 0.01; done\n"
                f"trap '{trap_body.format(fifo=fifo)}' CONT\n"
                "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
                "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
                f"{state_fixture.SH_PUBLISH_STATE}fixture_publish_state {state} <<EOF\n"
                '{"vm_id": "vm-44444444444444444444444444444444", "name": "rb-test-run-0-exec", "pid": $$, "pid_start_time": $start, "lifecycle_ready": true}\n'
                "EOF\n"
                "while kill -0 $main_child 2>/dev/null; do wait $main_child; done\n"
            )
        os.chmod(stub, 0o755)
        return argparse.Namespace(
            fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
            snapshot_tag="", serve_pid=1, rust_log="off",
            timeout=1.5, teardown_timeout=1.0,
            state_dir=sd, data_root=d, run_id="test-run",
        )

    def test_a_child_that_exits_between_the_two_reads_is_not_a_changed_set(self):
        """A pinned child leaving the set after SIGCONT is not an unpinned child.

        RED BEFORE THE FIX: `timeout_kids != kids` treated any difference as a
        failure. The set is the stub's own direct children (/proc/<pid>/children),
        so an unrelated process cannot enter it; what differed in the issue-1251
        flake was the stub's own transient child (the `cat` that publishes the
        state), captured while the frozen stub had not yet reaped it and gone by
        the second read. The transient child here blocks until the stub gets
        SIGCONT, so it is always in the first read and never in the second:
            SurvivedTeardown: exec clone child set changed after ownership
            publication: [T, P] -> [P]
        """
        args = self._args_for_stub_with_cont_trap(
            "echo go > {fifo}",
            extra_setup='bash -c "read -r _ < {fifo}" &\n',
        )
        rec = reqbench.run_exec_request(args, 0)  # must NOT raise
        self.assertIs(rec["ok"], False)
        self.assertIs(rec["timed_out"], True)
        self.assertIs(rec["teardown"]["child_attribution_established"], True)
        self.assertIs(rec["teardown"]["all_gone"], True)

    def test_a_child_that_appears_between_the_two_reads_is_still_refused(self):
        """A child forked after the barrier is unpinned and must fail closed."""
        args = self._args_for_stub_with_cont_trap("sleep 300 &")
        with self.assertRaises(reqbench.SurvivedTeardown) as cm:
            reqbench.run_exec_request(args, 0)
        self.assertIn("child set changed", str(cm.exception))
        teardown = cm.exception.teardown
        added = [
            pid for pid in teardown["timeout_children"]
            if pid not in teardown["initial_children"]
        ]
        self.assertEqual(len(added), 1, teardown)
        self.assertFalse(process_running(added[0]), "the unpinned child was not killed")

    def test_an_exited_unreaped_child_is_the_same_child_but_a_recycled_pid_is_not(self):
        child = subprocess.Popen(["true"])
        self.addCleanup(child.wait)
        deadline = time.monotonic() + 5
        while process_running(child.pid):
            self.assertLess(time.monotonic(), deadline, "child did not exit")
            time.sleep(0.01)
        starts = reqbench.child_start_times([child.pid])
        self.assertIsNotNone(starts[child.pid], "a zombie's start time is readable")
        # Exited and still listed by its frozen parent: the child pinned earlier.
        self.assertEqual(reqbench.unpinned_children(starts, [child.pid]), [])
        # Same number, different start time: a new process holds the pid.
        recycled = {child.pid: starts[child.pid] + 1}
        self.assertEqual(reqbench.unpinned_children(recycled, [child.pid]), [child.pid])
        # Not in the first capture at all.
        self.assertEqual(reqbench.unpinned_children({}, [child.pid]), [child.pid])


class _JsonListServer:
    """A stdlib HTTP server that speaks just enough `/json/list` to drive cdpdrive.

    `targets(elapsed_s)` decides what the list contains, so a test can make the
    page target appear LATE (readiness) or never (exhaustion). Every inbound Host
    header is recorded, which is how the `--host-header` claim gets checked
    instead of argued about.
    """

    def __init__(self, targets):
        import http.server

        self.hosts = []
        self.hits = 0
        outer = self

        class H(http.server.BaseHTTPRequestHandler):
            def do_GET(self):  # noqa: N802 - stdlib naming
                outer.hosts.append(self.headers.get("Host"))
                outer.hits += 1
                body = json.dumps(targets(time.monotonic() - outer.t0)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_a):
                pass

        self.t0 = time.monotonic()
        self.srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.endpoint = "127.0.0.1:%d" % self.srv.server_address[1]
        self.th = threading.Thread(target=self.srv.serve_forever, daemon=True)
        self.th.start()

    def __enter__(self):
        return self

    def __exit__(self, *_a):
        self.srv.shutdown()
        self.srv.server_close()
        self.th.join(timeout=5)


PAGE_TARGET = {"type": "page", "id": "ABC123", "url": "http://x/",
               "webSocketDebuggerUrl": "ws://127.0.0.1:1/devtools/page/ABC123"}


class CdpDriveHostHeader(unittest.TestCase):
    """The docstring has promised `--host-header` since the file was written.

    RED BEFORE THE FIX: argparse did not have it, so the invocation the docstring
    documents exited 2:
        $ python3 cdpdrive.py 127.0.0.1:9222 http://x/ --host-header example.com
        cdpdrive.py: error: unrecognized arguments: --host-header example.com
    This is a REPEAT of the defect the previous round fixed for `--print-target`
    in this same docstring, and did not audit the rest of the paragraph for.
    """

    def test_the_flag_is_accepted_and_actually_sets_the_header(self):
        with _JsonListServer(lambda _t: [PAGE_TARGET]) as s:
            r = subprocess.run(
                [sys.executable, os.path.join(HERE, "cdpdrive.py"), s.endpoint,
                 "http://x/", "--print-target", "--host-header", "evil.example"],
                capture_output=True, text=True, timeout=30,
            )
            self.assertNotEqual(r.returncode, 2, f"argparse rejected the flag: {r.stderr}")
            self.assertEqual(r.stdout.strip(), "ABC123")
            self.assertIn("evil.example", s.hosts)

    def test_without_the_flag_urllib_sends_the_ip_literal(self):
        with _JsonListServer(lambda _t: [PAGE_TARGET]) as s:
            r = subprocess.run(
                [sys.executable, os.path.join(HERE, "cdpdrive.py"), s.endpoint,
                 "http://x/", "--print-target"],
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(s.hosts, [s.endpoint])

    def test_reqbench_namespace_satisfies_cdpdrive(self):
        """Pin the producer/consumer coupling a new flag can silently break.

        `run_cdp_request` hand-builds an explicit, CLOSED field list. A `drive()`
        that reads `args.host_header` directly raises AttributeError — which is
        NOT in drive()'s except tuple, so it escapes drive(), is swallowed by
        run_cdp_request's `except Exception`, and every cdp/cdp-fast rep fails.
        This is the regression test the `--print-target` round should have left.
        """
        import cdpdrive

        ns = argparse.Namespace(
            cdp_host="127.0.0.1:1", url="http://x/", format="jpeg", quality=80,
            timeout=0.35, idle_wait_ms=0.0, out_prefix="", ws_url="",
            connect_retries=2, nav_timing=True, print_target=False,
            render_module=os.path.join(HERE, "render.py"),
        )
        out = cdpdrive.drive(ns)  # must NOT raise AttributeError
        self.assertIs(out["ok"], False)
        self.assertEqual(out["stage"], "resolve", f"never reached resolve: {out}")


    def test_a_malformed_viewport_is_refused_before_a_clone_is_started(self):
        """The caller's error costs no clone: the request raises before fcvm is spawned."""
        import reqbench

        with tempfile.TemporaryDirectory() as d:
            started = os.path.join(d, "started")
            stub = os.path.join(d, "fcvm")
            with open(stub, "w") as f:
                f.write(f"#!/bin/sh\n: > {started}\nsleep 30\n")
            os.chmod(stub, 0o755)
            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off", timeout=2.0,
                teardown_timeout=2.0, cdp_port=1, state_dir=d, data_root=d, ws_url="",
                run_id="bad-viewport", viewport="1280X720",
            )
            with self.assertRaises(ValueError):
                reqbench.run_cdp_request(args, 0, fast=True)
            self.assertFalse(os.path.exists(started), "a clone was started")

    def test_a_viewport_with_the_webkit_engine_is_refused_before_a_clone_is_started(self):
        """wddrive sets no viewport, so a size asked of it is an error, not a dropped one."""
        import reqbench

        with tempfile.TemporaryDirectory() as d:
            started = os.path.join(d, "started")
            stub = os.path.join(d, "fcvm")
            with open(stub, "w") as f:
                f.write(f"#!/bin/sh\n: > {started}\nsleep 30\n")
            os.chmod(stub, 0o755)
            args = argparse.Namespace(
                fcvm=stub, out_dir=d, url="http://x/", format="png", quality=80,
                snapshot_tag="", serve_pid=1, rust_log="off", timeout=2.0,
                teardown_timeout=2.0, cdp_port=1, state_dir=d, data_root=d, ws_url="",
                run_id="webkit-viewport", viewport="1280x720", engine="webkit",
            )
            with self.assertRaisesRegex(ValueError, "webkit"):
                reqbench.run_cdp_request(args, 0, fast=True)
            self.assertFalse(os.path.exists(started), "a clone was started")

    def test_a_falsy_viewport_that_is_not_a_string_means_none(self):
        import cdpdrive

        for value in (None, "", 0, False):
            self.assertIsNone(cdpdrive.parse_viewport(value), repr(value))
        for value in (1, True, 0.5, [], ("1", "2")):
            with self.assertRaises(ValueError, msg=repr(value)):
                cdpdrive.parse_viewport(value)

    def test_a_clones_driver_gets_the_callers_viewport_and_none_by_default(self):
        """reqbench's arms set no viewport, so their wire sequence is unchanged;
        a caller that sets one (two engines compared at one size) has it reach
        cdpdrive."""
        import cdpdrive
        import reqbench

        seen = []

        def record(ns):
            seen.append(ns.viewport)
            return {"ok": True}

        base = dict(url="http://x/", format="jpeg", quality=80, ws_url="")
        with _subreaper_mock.patch.object(cdpdrive, "drive", record):
            for extra in ({}, {"viewport": "1280x720"}):
                reqbench._drive_clone(argparse.Namespace(**base, **extra), 0, "screenshot",
                                      "127.0.0.1:1", time.monotonic() + 5, 1, {})
        self.assertEqual(seen, ["", "1280x720"])


class CdpDriveResolveThrottling(unittest.TestCase):
    """Target resolution must be bounded by the DEADLINE, not by burning retries.

    RED BEFORE THE FIX: the loop had no sleep anywhere in it — the `timeout` on
    line 104 is urlopen's SOCKET timeout, not an inter-attempt delay. Measured on
    this box against a closed port with retries=200 and a 30 s deadline:
        attempts=200  elapsed=40.7 ms  rate=4919 req/s
        retry budget consumed in 0.041s of a 30.0s deadline -> 0.14% of the window
    A clone whose DevTools endpoint needs 100 ms more to present a page target is
    recorded as a hard CDP failure — and `reqanalyze` sets `pub = n_bad == 0`, so
    one spurious exhaustion censors the whole arm.
    """

    def test_it_sleeps_between_attempts_and_spends_the_deadline(self):
        import cdpdrive

        attempts = [0]
        real = urllib.request.urlopen

        def counting(*_a, **_k):
            attempts[0] += 1
            raise ConnectionRefusedError(111, "Connection refused")

        urllib.request.urlopen = counting
        t0 = time.monotonic()
        try:
            with self.assertRaises(ConnectionError):
                cdpdrive.resolve_target("127.0.0.1:1", time.monotonic() + 1.0, 200)
        finally:
            urllib.request.urlopen = real
        elapsed = time.monotonic() - t0
        self.assertLessEqual(attempts[0], 25,
                             f"{attempts[0]} attempts in {elapsed:.3f}s — still a burst")
        self.assertGreaterEqual(elapsed, 0.9,
                                f"gave up after {elapsed:.3f}s of a 1.0s deadline")

    def test_a_late_page_target_is_resolved_not_failed(self):
        import cdpdrive

        with _JsonListServer(lambda t: [PAGE_TARGET] if t > 0.3 else []) as s:
            got = cdpdrive.resolve_target(s.endpoint, time.monotonic() + 5.0, 200)
        self.assertEqual(got["id"], "ABC123")

    def test_readiness_exhaustion_is_not_classified_as_transport(self):
        """`resolve_target` raised bare ConnectionError regardless of cause, and
        ConnectionError subclasses OSError, so `no page target among 3` — pure
        readiness — was counted as a TRANSPORT drop. That is the very count
        REVIEW.md's WsClosed diagnosis rests on."""
        import cdpdrive

        with _JsonListServer(lambda _t: []) as s:
            ns = argparse.Namespace(
                cdp_host=s.endpoint, url="http://x/", format="jpeg", quality=80,
                timeout=0.6, idle_wait_ms=0.0, out_prefix="", ws_url="",
                connect_retries=200, nav_timing=False, print_target=False,
                host_header="", render_module=os.path.join(HERE, "render.py"),
            )
            out = cdpdrive.drive(ns)
        self.assertIs(out["ok"], False)
        self.assertNotEqual(out["failure_class"], "transport",
                            "a clone that is merely not ready yet is not a transport drop")
        self.assertEqual(out["failure_class"], "readiness")
        self.assertGreater(out.get("resolve_attempts", 0), 1,
                           "the attempt count must be recorded so a retried "
                           "resolve_ms is separable from a first-try one")


class CdpDriveNavigationFailurePhases(unittest.TestCase):
    """A transport close must identify which navigation wait observed it.

    `Page.navigate` has two independent waits: the command response and the later
    `Page.loadEventFired` event. Both used to report only `stage=navigate`, making
    the preserved 108-second failures incapable of distinguishing a renderer that
    never answered the command from one that answered and then lost its lifecycle
    event or transport.
    """

    @staticmethod
    def _args():
        return argparse.Namespace(
            cdp_host="127.0.0.1:1", url="http://x/", format="jpeg", quality=80,
            timeout=1.0, idle_wait_ms=0.0, out_prefix="", ws_url="ws://unused",
            connect_retries=1, nav_timing=False, print_target=False,
            host_header="", render_module=os.path.join(HERE, "render.py"),
        )

    @staticmethod
    def _drive(fail_at):
        import cdpdrive

        class FakeWsClosed(Exception):
            pass

        class FakeWs:
            tcp_ms = 0.1
            upgrade_ms = 0.2

            def close(self):
                pass

        class FakeCdp:
            def __init__(self, _ws):
                pass

            def cmd(self, method, _params=None, deadline=0):
                del deadline
                if method == "Page.navigate":
                    if fail_at == "command":
                        raise ConnectionResetError(104, "Connection reset by peer")
                    return {"loaderId": "loader-1"}
                return {}

            def wait_event(self, _pred, _deadline):
                raise FakeWsClosed("connection closed mid-frame")

        fake_render = types.SimpleNamespace(Cdp=FakeCdp, WsClosed=FakeWsClosed)
        real_load = cdpdrive.load_render
        real_ws = cdpdrive.TimedWs
        cdpdrive.load_render = lambda _path: fake_render
        cdpdrive.TimedWs = lambda _render, _url, _deadline: FakeWs()
        try:
            return cdpdrive.drive(CdpDriveNavigationFailurePhases._args())
        finally:
            cdpdrive.load_render = real_load
            cdpdrive.TimedWs = real_ws

    def test_reset_waiting_for_page_navigate_response_is_identified(self):
        out = self._drive("command")
        self.assertFalse(out["ok"])
        self.assertEqual(out["stage"], "navigate-command-response")
        self.assertEqual(out["failure_operation"], "Page.navigate response")
        self.assertEqual(out["transport_signal"], "tcp-rst")

    def test_peer_eof_waiting_for_load_event_is_identified(self):
        out = self._drive("lifecycle")
        self.assertFalse(out["ok"])
        self.assertEqual(out["stage"], "navigate-load-event")
        self.assertEqual(out["failure_operation"], "Page.loadEventFired wait")
        self.assertEqual(out["transport_signal"], "tcp-eof")


class SnapshotGenerationIdentity(unittest.TestCase):
    """A reusable tag is never the identity of benchmark evidence."""

    SNAPSHOT = "reused-tag"
    VM_ID = "vm-11111111111111111111111111111111"
    IMAGE_CACHE_KEY = "a" * 64

    @classmethod
    def _write_generation(cls, data_root, generation_id):
        snapshot_dir = os.path.join(data_root, "snapshots", cls.SNAPSHOT)
        os.makedirs(snapshot_dir, exist_ok=True)
        config = {
            "generation_id": generation_id,
            "created_at": "2026-08-09T00:00:00Z",
            "vm_id": cls.VM_ID,
            "metadata": {
                "image": "localhost/chromium-bench-req",
                "image_disk_path": (
                    f"/image-cache/{cls.IMAGE_CACHE_KEY}.storage-v2.img"
                ),
                "vcpu": 2,
                "memory_mib": 1024,
                "network_mode": "rootless",
                "port_mappings": [{
                    "host_ip": None,
                    "host_port": 9222,
                    "guest_port": 9222,
                    "proto": "tcp",
                }],
            },
        }
        config_json = (
            json.dumps(config, sort_keys=True, separators=(",", ":")) + "\n"
        ).encode()
        config_sha256 = hashlib.sha256(config_json).hexdigest()
        config_path = os.path.join(snapshot_dir, "config.json")
        with open(config_path, "wb") as target:
            target.write(config_json)
        provenance = {
            "snapshot_generation_id": generation_id,
            "snapshot_config_sha256": config_sha256,
            "snapshot_created_at": config["created_at"],
            "snapshot_vm_id": config["vm_id"],
            "image": config["metadata"]["image"],
            "image_id": "sha256:" + "b" * 64,
            "image_digest": "sha256:" + cls.IMAGE_CACHE_KEY,
            "image_cache_key": cls.IMAGE_CACHE_KEY,
            "creator_fcvm_sha256": "c" * 64,
            "creator_runtime_bundle_sha256": "d" * 64,
            "source_revision": "e" * 40,
            "guest_dns": None,
            "guest_env": [],
        }
        with open(
            os.path.join(snapshot_dir, "reqbench-provenance.json"), "w"
        ) as target:
            json.dump(provenance, target)
        return config_path, config_sha256

    def test_exact_generation_and_config_digest_load(self):
        with tempfile.TemporaryDirectory() as data_root:
            generation_id = "11111111-1111-4111-8111-111111111111"
            _path, config_sha256 = self._write_generation(
                data_root, generation_id,
            )
            generation = reqbench.snapshot_generation(data_root, self.SNAPSHOT)
            self.assertEqual(generation["generation_id"], generation_id)
            self.assertEqual(generation["config_sha256"], config_sha256)

    def test_recreated_tag_rejects_the_previous_generation_provenance(self):
        with tempfile.TemporaryDirectory() as data_root:
            config_path, _digest = self._write_generation(
                data_root, "11111111-1111-4111-8111-111111111111",
            )
            with open(config_path) as source:
                replacement = json.load(source)
            replacement["generation_id"] = (
                "22222222-2222-4222-8222-222222222222"
            )
            with open(config_path, "w") as target:
                json.dump(replacement, target, sort_keys=True)
                target.write("\n")
            with self.assertRaisesRegex(RuntimeError, "snapshot_generation_id"):
                reqbench.snapshot_generation(data_root, self.SNAPSHOT)

    def test_in_place_config_change_rejects_the_previous_digest(self):
        with tempfile.TemporaryDirectory() as data_root:
            config_path, _digest = self._write_generation(
                data_root, "11111111-1111-4111-8111-111111111111",
            )
            with open(config_path, "ab") as target:
                target.write(b" ")
            with self.assertRaisesRegex(RuntimeError, "snapshot_config_sha256"):
                reqbench.snapshot_generation(data_root, self.SNAPSHOT)

    def test_main_holds_the_generation_lease_through_the_full_schedule(self):
        """An exclusive tag replacement waits until reqbench.main returns."""
        with tempfile.TemporaryDirectory() as data_root:
            self._write_generation(
                data_root, "11111111-1111-4111-8111-111111111111",
            )
            runtime_bundle = os.path.join(data_root, "runtime")
            os.makedirs(runtime_bundle)
            manifest_path = os.path.join(runtime_bundle, "MANIFEST.sha256")
            with open(manifest_path, "w") as target:
                target.write("sealed runtime fixture\n")
            fcvm = os.path.join(runtime_bundle, "fcvm")
            state_fixture.write_fake_fcvm(fcvm, os.path.join(data_root, "state"), data_root)

            lock_path = os.path.join(
                data_root, "snapshots", f"{self.SNAPSHOT}.lock",
            )
            begin_contender = threading.Event()
            first_attempt_finished = threading.Event()
            retry_after_main_return = threading.Event()
            retry_finished = threading.Event()
            main_returned = threading.Event()
            first_attempt = []
            retry_attempt = []
            contender_errors = []

            def try_exclusive(contender_lock):
                try:
                    fcntl.flock(
                        contender_lock,
                        fcntl.LOCK_EX | fcntl.LOCK_NB,
                    )
                except BlockingIOError:
                    return "blocked"
                fcntl.flock(contender_lock, fcntl.LOCK_UN)
                return "acquired"

            def contend_for_generation():
                try:
                    if not begin_contender.wait(timeout=5):
                        raise AssertionError("request never released contender")
                    with open(lock_path, "a+") as contender_lock:
                        first_attempt.append(try_exclusive(contender_lock))
                        first_attempt_finished.set()
                        if not retry_after_main_return.wait(timeout=5):
                            raise AssertionError(
                                "caller never released post-main retry",
                            )
                        retry_attempt.append(try_exclusive(contender_lock))
                except BaseException as error:  # keep thread failures observable
                    contender_errors.append(repr(error))
                finally:
                    first_attempt_finished.set()
                    retry_finished.set()

            contender = threading.Thread(
                target=contend_for_generation,
                name="snapshot-generation-exclusive-contender",
            )
            contender.start()

            request_observations = []

            def record(arm, rep):
                return {
                    "arm": arm,
                    "rep": rep,
                    "ok": True,
                    "blocking_ms": 1.0,
                    "wall_ms": 1.0,
                    "teardown": {},
                }

            def run_exec(_args, rep):
                begin_contender.set()
                completed = first_attempt_finished.wait(timeout=5)
                request_observations.append({
                    "attempt_completed": completed,
                    "result": first_attempt[0] if first_attempt else None,
                })
                return record("exec", rep)

            def run_noop(_args, rep):
                return record("noop", rep)

            # `probe` is recorded, not ignored: this is the only test that
            # drives the real `main`, so it is the only place the failure
            # probe's arrival at a CDP arm can be observed end to end rather
            # than asserted about the source.
            cdp_probes = []

            def run_cdp(_args, rep, fast, probe=None):
                cdp_probes.append(probe)
                return record("cdp-fast" if fast else "cdp", rep)

            saved = {
                "HERE": reqbench.HERE,
                "run_exec_request": reqbench.run_exec_request,
                "run_noop_request": reqbench.run_noop_request,
                "run_cdp_request": reqbench.run_cdp_request,
                "sha256_file": reqbench.sha256_file,
                "harness_sha256": reqbench.harness_sha256,
                "command_text": reqbench.command_text,
                "pending_signal": reqbench._pending_harness_signal,
                "argv": sys.argv,
                "sigint": signal.getsignal(signal.SIGINT),
                "sigterm": signal.getsignal(signal.SIGTERM),
            }
            env_updates = {
                "REQBENCH_RUNTIME_BUNDLE": runtime_bundle,
                "REQBENCH_SOURCE_REVISION": "e" * 40,
                "REQBENCH_GUARD_LOADAVG1": "0.1",
                "REQBENCH_GUARD_VM_PROCESSES": "0",
                "REQBENCH_QUIET_LOADAVG1_LIMIT": "2.0",
                "REQBENCH_QUIET_GUARD": "1",
                "ALLOW_BUSY": "0",
            }
            saved_env = {key: os.environ.get(key) for key in env_updates}
            out_dir = os.path.join(data_root, "results")
            rc = None
            retry_completed = False

            exact_hashes = {
                os.path.realpath(fcvm): "c" * 64,
                os.path.realpath(manifest_path): "d" * 64,
            }

            def fixture_sha256(path):
                return exact_hashes[os.path.realpath(path)]

            try:
                os.environ.update(env_updates)
                reqbench.HERE = runtime_bundle
                reqbench.run_exec_request = run_exec
                reqbench.run_noop_request = run_noop
                reqbench.run_cdp_request = run_cdp
                reqbench.sha256_file = fixture_sha256
                reqbench.harness_sha256 = lambda: "f" * 64
                reqbench.command_text = lambda _argv: "fcvm fixture"
                reqbench._pending_harness_signal = 0
                sys.argv = [
                    "reqbench.py",
                    "--snapshot-tag", self.SNAPSHOT,
                    "--snapshot-name", self.SNAPSHOT,
                    "--url", "http://fixture/medium.html",
                    # The recorded shuffle puts exec last for this seed, so the
                    # rejected exclusive attempt occurs at the end of the real
                    # schedule rather than only at its first request.
                    "--arms", "cdp-fast,noop,exec",
                    "--reps", "1",
                    "--warmup", "0",
                    "--image", "localhost/chromium-bench-req",
                    "--image-id", "sha256:" + "b" * 64,
                    "--network-mode", "rootless",
                    "--cpu", "2",
                    "--memory-mib", "1024",
                    "--fcvm", fcvm,
                    "--data-root", data_root,
                    "--out-dir", out_dir,
                    "--run-id", "1" * 32,
                ]
                rc = reqbench.main()
                main_returned.set()
                retry_after_main_return.set()
                retry_completed = retry_finished.wait(timeout=5)
            finally:
                begin_contender.set()
                retry_after_main_return.set()
                contender.join(timeout=5)
                reqbench.HERE = saved["HERE"]
                reqbench.run_exec_request = saved["run_exec_request"]
                reqbench.run_noop_request = saved["run_noop_request"]
                reqbench.run_cdp_request = saved["run_cdp_request"]
                reqbench.sha256_file = saved["sha256_file"]
                reqbench.harness_sha256 = saved["harness_sha256"]
                reqbench.command_text = saved["command_text"]
                reqbench._pending_harness_signal = saved["pending_signal"]
                sys.argv = saved["argv"]
                signal.signal(signal.SIGINT, saved["sigint"])
                signal.signal(signal.SIGTERM, saved["sigterm"])
                for key, value in saved_env.items():
                    if value is None:
                        os.environ.pop(key, None)
                    else:
                        os.environ[key] = value

            self.assertEqual(rc, 0)
            self.assertTrue(cdp_probes, "the cdp-fast arm never ran")
            self.assertTrue(
                all(isinstance(p, reqbench.FailureProbe) for p in cdp_probes),
                f"main must hand every CDP arm a real failure probe: {cdp_probes}",
            )
            self.assertEqual(contender_errors, [])
            self.assertEqual(request_observations, [{
                "attempt_completed": True,
                "result": "blocked",
            }])
            self.assertEqual(first_attempt, ["blocked"])
            self.assertTrue(main_returned.is_set())
            self.assertTrue(retry_completed)
            self.assertEqual(retry_attempt, ["acquired"])
            self.assertFalse(contender.is_alive())
            with open(os.path.join(out_dir, "reqbench.jsonl")) as source:
                records = [json.loads(line) for line in source]
            self.assertEqual(records[0]["kind"], "meta")
            self.assertEqual(
                {record["arm"] for record in records[1:]},
                {"exec", "cdp-fast", "noop"},
            )


class AnalyzerAvailability(unittest.TestCase):
    """Failed requests must be counted per arm, and must not hide a leak.

    RED BEFORE THE FIX (both observed by running the shipped analyzer on a
    synthetic jsonl of 30 exec-ok + 27 cdp-ok + 3 cdp-failed-with-all_gone-false):
      * it printed `all_gone: 27/27 confirmed` with no warning, because the
        teardown section read the ok-FILTERED list, so `all_gone: False` on a
        FAILED record was never examined;
      * `arms.cdp` had no `attempted`/`failed`/`failure_rate` keys at all — only
        one global scalar `n_failed` over every arm.
    """

    def _synthetic(self, path):
        self._write_clean_backend(path, "file", 6, 384.0)
        with open(path) as source:
            rows = [json.loads(line) for line in source]
        failed = 0
        for row in rows:
            if row.get("arm") != "cdp" or row.get("warmup") or failed == 3:
                continue
            row.update({
                "ok": False,
                "error": "WsClosed: connection closed mid-frame",
                "failure_class": "transport",
                "failure_stage": "navigate",
                "blocking_ms": 5250.0,
                "wall_ms": 5300.0,
                "render": {
                    "ok": False,
                    "error": "WsClosed: connection closed mid-frame",
                    "failure_class": "transport",
                    "stage": "navigate",
                },
            })
            row["teardown"].update({
                "all_gone": False,
                "disk_cleanup_verified": False,
                "survivors": {"firecracker": 1234},
            })
            failed += 1
        with open(path, "w") as target:
            for row in rows:
                target.write(json.dumps(row) + "\n")

    @staticmethod
    def _write_clean_backend(
        path,
        backend,
        measured,
        blocking_ms,
        noop_values=None,
        **cell_overrides,
    ):
        if noop_values is None:
            noop_values = (50.0,) * measured
        if len(noop_values) != measured:
            raise ValueError("noop_values must contain one value per measured repetition")
        arms = ["exec", "cdp", "cdp-fast", "noop"]
        warmup = 2
        seed = 1
        run_id = hashlib.sha256(os.path.basename(path).encode()).hexdigest()[:32]
        meta = {
            "kind": "meta", "run_id": run_id, "seed": seed, "backend": backend,
            "uffd_mode": "file" if backend == "file" else "copy",
            "arms": arms, "reps": measured, "warmup": warmup,
            "url": "http://127.0.0.1:8000/medium.html", "format": "jpeg", "quality": 80,
            "image": "localhost/chromium-bench-req",
            "image_id": "sha256:" + "d" * 64, "snapshot": f"snapshot-{backend}",
            "snapshot_generation_id": (
                "11111111-1111-4111-8111-111111111111"
                if backend == "file"
                else "22222222-2222-4222-8222-222222222222"
            ),
            "snapshot_config_sha256": ("6" if backend == "file" else "7") * 64,
            "snapshot_created_at": "2026-08-09T00:00:00Z",
            "snapshot_vm_id": "vm-" + ("e" if backend == "file" else "f") * 32,
            "fcvm_sha256": "a" * 64, "harness_sha256": "c" * 64,
            "runtime_bundle_sha256": "8" * 64,
            "source_revision": "b" * 40,
            "cdp_port": 9222, "network_mode": "rootless", "cpu": 2,
            "port_mappings": [{
                "host_ip": None, "host_port": 9222, "guest_port": 9222,
                "proto": "tcp",
            }],
            "memory_mib": 1024,
            "rust_log": "fcvm=debug", "ws_url_prewired": False,
            "allow_busy": False, "quiet_guard_passed": True,
            "quiet_guard_loadavg1": 0.1, "quiet_vm_processes": 0,
            "quiet_loadavg1_limit": 2.0,
            "host_boot_sha256": "1" * 64,
            "host_kernel_release": "6.18.0-fixture", "host_machine": "aarch64",
            "loadavg": ["0.1", "0.1", "0.1"], "started": 1.0,
        }
        meta.update(cell_overrides)
        schedule = []
        rng = random.Random(seed)
        for rep in range(warmup + measured):
            order = list(arms)
            rng.shuffle(order)
            schedule.extend((rep, arm, rep < warmup) for arm in order)
        with open(path, "w") as f:
            f.write(json.dumps(meta) + "\n")
            for rep, arm, is_warmup in schedule:
                value = (
                    50.0 if is_warmup and arm == "noop"
                    else noop_values[rep - warmup] if arm == "noop"
                    else blocking_ms
                )
                mode = "fast" if arm == "cdp-fast" else arm if arm == "exec" else "normal"
                record = {
                    "arm": arm,
                    "rep": rep,
                    "warmup": is_warmup,
                    "run_id": run_id,
                    "record_id": f"{run_id}:{arm}:{rep}:{int(is_warmup)}",
                    "ok": True,
                    "blocking_ms": value,
                    "wall_ms": value + 1,
                    "loadavg1": 0.1,
                    "teardown": {
                        "mode": mode,
                        "all_gone": True,
                        "disk_cleanup_verified": True,
                        "child_attribution_established": True,
                        "teardown_total_ms": 1.0,
                    },
                }
                if arm.startswith("cdp"):
                    record["state_to_port_ms"] = 0.1
                    record["spawn_to_port_ms"] = 1.0
                    record["endpoint"] = "127.0.0.2:9222"
                    record["render"] = {
                        "ok": True,
                        "url": meta["url"],
                        "format": meta["format"],
                        "cdp_host": "127.0.0.2:9222",
                        "idle_timeout": 0,
                        "target_prewired": False,
                        "stages": {
                            "resolve_ms": 0.1, "tcp_ms": 0.08,
                            "upgrade_ms": 0.1, "enable_ms": 0.1,
                            "connect_total_ms": 0.4, "navigate_ms": 1.0,
                            "navigate_command_ms": 0.2,
                            "navigate_load_event_ms": 0.8,
                            "idle_ms": 0.0, "screenshot_ms": 1.0,
                            "decode_ms": 0.1, "nav_timing_ms": 0.1,
                            "total_ms": value,
                        },
                        "image_bytes": 1024,
                        "image_sha256": "9" * 64,
                        "width": 800,
                        "height": 600,
                        "quality": 80,
                        "nav": {
                            "dns_ms": 0.0, "connect_ms": 0.0,
                            "tls_ms": 0.0, "ttfb_ms": 0.1,
                            "resp_ms": 0.1, "load_ms": 1.0,
                        },
                    }
                if arm == "cdp-fast":
                    machine_resolution = 10.0
                    harness_resolution = 10.0
                    uncertainty = (
                        6 * machine_resolution + 2 * harness_resolution
                    )
                    machine_raw = 10.0 - 1.0
                    machine_net = max(0.0, machine_raw)
                    machine_lo = max(0.0, machine_raw - uncertainty)
                    machine_hi = max(0.0, machine_raw + uncertainty)
                    control_raw = 5.0 - 1.0
                    control_net = max(0.0, control_raw)
                    control_lo = max(0.0, control_raw - uncertainty)
                    control_hi = max(0.0, control_raw + uncertainty)
                    control_wall = 50.0
                    control_rate = control_net / control_wall
                    control_rate_lo = control_lo / control_wall
                    control_rate_hi = control_hi / control_wall
                    machine_window = 10.0
                    record["teardown"].update({
                        "accounting_version": "post-terminal-ambient-v2",
                        "reap_wall_ms": 1.0,
                        "machine_cpu_ms": 10.0,
                        "harness_cpu_ms": 1.0,
                        "machine_cpu_window_ms": machine_window,
                        "machine_cpu_ms_raw": machine_raw,
                        "machine_cpu_ms_net": machine_net,
                        "machine_cpu_ms_net_lo": machine_lo,
                        "machine_cpu_ms_net_hi": machine_hi,
                        "machine_cpu_ms_subtraction_clamped": False,
                        "machine_cpu_ms_excess": (
                            machine_net - control_rate * machine_window
                        ),
                        "machine_cpu_ms_excess_lo": (
                            machine_lo - control_rate_hi * machine_window
                        ),
                        "machine_cpu_ms_excess_hi": (
                            machine_hi - control_rate_lo * machine_window
                        ),
                        "control_machine_cpu_ms": 5.0,
                        "control_harness_cpu_ms": 1.0,
                        "control_wall_ms": control_wall,
                        "control_target_ms": 50.0,
                        "control_cpu_ms_raw": control_raw,
                        "control_cpu_ms_net": control_net,
                        "control_cpu_ms_net_lo": control_lo,
                        "control_cpu_ms_net_hi": control_hi,
                        "control_cpu_ms_subtraction_clamped": False,
                        "control_busy_cores": control_rate,
                        "control_busy_cores_lo": control_rate_lo,
                        "control_busy_cores_hi": control_rate_hi,
                        "cpu_residual_uncertainty_ms": uncertainty,
                        "machine_cpu_source": (
                            "/proc/stat:busy(user,nice,system,irq,softirq,steal)"
                        ),
                        "machine_cpu_resolution_ms": machine_resolution,
                        "harness_cpu_source": "/proc/self/stat:utime+stime",
                        "harness_cpu_resolution_ms": harness_resolution,
                        "sample_period_s": 0.0002,
                        "tick_ms": 10.0,
                        "per_child_cpu": {
                            "fcvm": {"reclaim_cpu_ms": 0.0, "complete": True}
                        },
                    })
                elif arm == "exec":
                    record.update({
                        "rc": 0,
                        "timed_out": False,
                        "render_total_ms": max(0.0, value - 1.0),
                    })
                elif arm == "noop":
                    record["spawn_to_port_ms"] = value
                f.write(json.dumps(record) + "\n")

    @staticmethod
    def _fast_median_ci(xs, *_args, **_kwargs):
        values = sorted(float(x) for x in xs if x is not None)
        if not values:
            return None, None, None, 0
        return reqanalyze.statistics.median(values), values[0], values[-1], len(values)

    @staticmethod
    def _fast_shift(a, b, *_args, **_kwargs):
        if not a or not b:
            return None, None, None
        delta = reqanalyze.statistics.median(b) - reqanalyze.statistics.median(a)
        return delta, delta, delta

    def _run_gate_fixture(self, argv):
        # The production bootstrap remains covered elsewhere. These tests target
        # input partitioning and gate truth, so avoid tens of millions of random
        # resamples over deliberately constant 200-record fixtures.
        from unittest import mock
        with (
            mock.patch.object(reqanalyze, "median_ci", self._fast_median_ci),
            mock.patch.object(reqanalyze, "hodges_lehmann_shift", self._fast_shift),
        ):
            return reqanalyze.main_with(argv)

    @staticmethod
    def _metadata_errors(path_or_paths):
        paths = (
            [path_or_paths]
            if isinstance(path_or_paths, (str, os.PathLike))
            else list(path_or_paths)
        )
        return [
            error
            for dataset in reqanalyze.load(paths)
            for error in dataset["metadata_errors"]
        ]

    @staticmethod
    def _mutate_record(path, arm, mutation, *, warmup=False):
        with open(path) as source:
            rows = [json.loads(line) for line in source]
        record = next(
            row for row in rows
            if row.get("arm") == arm and row.get("warmup") is warmup
        )
        mutation(record)
        with open(path, "w") as target:
            for row in rows:
                target.write(json.dumps(row) + "\n")
        return record

    def test_strict_json_rejects_duplicate_keys_constants_and_non_objects(self):
        cases = {
            "duplicate-key": ('{"kind":"meta","kind":"meta"}\n', "duplicate JSON key"),
            "nan": ("NaN\n", "non-standard JSON numeric constant NaN"),
            "infinity": ("Infinity\n", "non-standard JSON numeric constant Infinity"),
            "negative-infinity": (
                "-Infinity\n", "non-standard JSON numeric constant -Infinity"
            ),
            "array": ("[]\n", "JSONL value must be an object"),
            "null": ("null\n", "JSONL value must be an object"),
            "string": ('"not an object"\n', "JSONL value must be an object"),
        }
        with tempfile.TemporaryDirectory() as d:
            for name, (contents, expected) in cases.items():
                with self.subTest(name=name):
                    src = os.path.join(d, f"{name}.jsonl")
                    with open(src, "w") as target:
                        target.write(contents)
                    errors = self._metadata_errors(src)
                    self.assertTrue(
                        any(expected in error for error in errors),
                        errors,
                    )

    def test_empty_jsonl_is_an_explicit_gate_error(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "empty.jsonl")
            with open(src, "w") as target:
                target.write("\n  \n")
            errors = self._metadata_errors(src)
            self.assertEqual(len(errors), 1, errors)
            self.assertIn("empty JSONL has no metadata or records", errors[0])

    def test_duplicate_and_symlink_inputs_cannot_double_the_sample(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            alias = os.path.join(d, "alias.jsonl")
            self._write_clean_backend(src, "file", 6, 384.0)
            os.symlink(src, alias)
            for paths in ([src, src], [src, alias]):
                with self.subTest(paths=paths):
                    datasets = reqanalyze.load(paths)
                    errors = [
                        error
                        for dataset in datasets
                        for error in dataset["metadata_errors"]
                    ]
                    self.assertTrue(
                        any("duplicate input" in error for error in errors),
                        errors,
                    )
                    valid_records = sum(
                        len(dataset["records"])
                        for dataset in datasets
                        if not dataset["metadata_errors"]
                    )
                    self.assertEqual(valid_records, 32)

    def test_analysis_output_cannot_alias_an_input(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            self._write_clean_backend(src, "file", 6, 384.0)
            before = reqbench.sha256_file(src)
            stdout = io.StringIO()
            with redirect_stdout(stdout):
                rc = self._run_gate_fixture(["--json-out", src, src])
            self.assertEqual(rc, 5)
            self.assertEqual(reqbench.sha256_file(src), before)
            self.assertIn("aliases protected artifact", stdout.getvalue())

    def test_analysis_output_cannot_alias_the_analyzer_source(self):
        from unittest import mock

        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            analyzer_copy = os.path.join(d, "reqanalyze-copy.py")
            self._write_clean_backend(src, "file", 6, 384.0)
            shutil.copyfile(reqanalyze.__file__, analyzer_copy)
            before = reqbench.sha256_file(analyzer_copy)
            stdout = io.StringIO()
            with (
                mock.patch.object(reqanalyze, "__file__", analyzer_copy),
                mock.patch.dict(
                    os.environ,
                    {reqanalyze.ANALYZER_SOURCE_PATH_ENV: analyzer_copy},
                ),
                redirect_stdout(stdout),
            ):
                rc = self._run_gate_fixture(
                    ["--json-out", analyzer_copy, src]
                )
            self.assertEqual(rc, 5)
            self.assertEqual(reqbench.sha256_file(analyzer_copy), before)
            self.assertIn("aliases protected artifact", stdout.getvalue())

    def test_inherited_sealed_fd_must_be_the_executing_analyzer(self):
        import fcntl
        import hashlib

        decoy = b"print('this is not reqanalyze')\n"
        fd = os.memfd_create("reqanalyze-decoy", flags=os.MFD_ALLOW_SEALING)
        try:
            os.write(fd, decoy)
            fcntl.fcntl(
                fd,
                fcntl.F_ADD_SEALS,
                fcntl.F_SEAL_SEAL
                | fcntl.F_SEAL_SHRINK
                | fcntl.F_SEAL_GROW
                | fcntl.F_SEAL_WRITE,
            )
            env = dict(os.environ)
            env[reqanalyze.SEALED_ANALYZER_FD_ENV] = str(fd)
            env["REQANALYZE_EXPECTED_SHA256"] = hashlib.sha256(decoy).hexdigest()
            result = subprocess.run(
                [sys.executable, reqanalyze.__file__],
                env=env,
                pass_fds=(fd,),
                capture_output=True,
                text=True,
                timeout=30,
            )
        finally:
            os.close(fd)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            "sealed analyzer descriptor does not identify the executing source",
            result.stderr,
        )

    def test_failed_warmup_still_gates_availability_and_teardown(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "analysis.json")
            self._write_clean_backend(src, "file", 6, 384.0)

            def fail_warmup(record):
                record.update({
                    "ok": False,
                    "error": "warmup transport failure",
                    "failure_class": "transport",
                    "render": {
                        "ok": False,
                        "error": "warmup transport failure",
                        "failure_class": "transport",
                        "stage": "navigate",
                    },
                })
                record["teardown"].update({
                    "all_gone": False,
                    "disk_cleanup_verified": False,
                    "survivors": {"firecracker": 1234},
                })

            failed = self._mutate_record(
                src, "cdp", fail_warmup, warmup=True
            )
            self.assertIs(failed["warmup"], True)
            with redirect_stdout(io.StringIO()):
                rc = self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as result_file:
                result = json.load(result_file)
            cdp = result["arms"]["cdp"]
            self.assertEqual(cdp["attempted"], 8)
            self.assertEqual(cdp["failed"], 1)
            self.assertEqual(cdp["all_gone_confirmed"], [7, 8])
            self.assertEqual(cdp["disk_cleanup_confirmed"], [7, 8])
            self.assertIs(result["gate"]["availability"]["passed"], False)
            self.assertIs(result["gate"]["teardown"]["passed"], False)
            self.assertEqual(rc, 5)

    def test_wide_drift_ci_crossing_zero_fails_equivalence(self):
        from unittest import mock

        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "analysis.json")
            self._write_clean_backend(src, "file", 6, 384.0)
            with (
                mock.patch.object(reqanalyze, "median_ci", self._fast_median_ci),
                mock.patch.object(
                    reqanalyze,
                    "hodges_lehmann_shift",
                    return_value=(0.0, -25.0, 25.0),
                ),
                redirect_stdout(io.StringIO()),
            ):
                rc = reqanalyze.main_with(["--json-out", dst, src])
            with open(dst) as result_file:
                result = json.load(result_file)
            drift = result["gate"]["baseline_drift"]
            self.assertEqual(drift["ci"], [-25.0, 25.0])
            self.assertIs(drift["significant"], False)
            self.assertIs(drift["passed"], False)
            self.assertIn("baseline drift", " ".join(result["gate"]["reasons"]))
            self.assertEqual(rc, 5)

    def test_arm_cross_field_contradictions_are_rejected(self):
        cases = (
            (
                "wall-before-response", "noop",
                lambda record: record.__setitem__(
                    "wall_ms", record["blocking_ms"] - 1
                ),
                "wall_ms < blocking_ms",
            ),
            (
                "exec-timeout", "exec",
                lambda record: record.__setitem__("timed_out", True),
                "successful exec did not exit cleanly",
            ),
            (
                "cdp-host", "cdp",
                lambda record: record["render"].__setitem__(
                    "cdp_host", "127.0.0.3:9222"
                ),
                "CDP render cdp_host",
            ),
            (
                "teardown-mode", "cdp-fast",
                lambda record: record["teardown"].__setitem__("mode", "normal"),
                "expected 'fast'",
            ),
        )
        with tempfile.TemporaryDirectory() as d:
            for name, arm, mutation, expected in cases:
                with self.subTest(name=name):
                    src = os.path.join(d, f"{name}.jsonl")
                    self._write_clean_backend(src, "file", 6, 384.0)
                    self.assertEqual(self._metadata_errors(src), [])
                    self._mutate_record(src, arm, mutation)
                    errors = self._metadata_errors(src)
                    self.assertTrue(
                        any(expected in error for error in errors),
                        errors,
                    )

    def test_invalid_optional_teardown_numerics_are_rejected(self):
        cases = (
            (
                "boolean-signal", "cdp",
                lambda record: record["teardown"].__setitem__("signal_ms", True),
                "invalid signal_ms=True",
            ),
            (
                "string-excess", "cdp-fast",
                lambda record: record["teardown"].__setitem__(
                    "machine_cpu_ms_excess", "1.0"
                ),
                "invalid machine_cpu_ms_excess='1.0'",
            ),
            (
                "negative-child-cpu", "cdp-fast",
                lambda record: record["teardown"]["per_child_cpu"]["fcvm"].__setitem__(
                    "cpu_before_ms", -1.0
                ),
                "invalid cpu_before_ms=-1.0",
            ),
            (
                "negative-control-rate", "cdp-fast",
                lambda record: record["teardown"].__setitem__(
                    "control_busy_cores", -0.1
                ),
                "invalid control_busy_cores=-0.1",
            ),
            (
                "missing-control-raw", "cdp-fast",
                lambda record: record["teardown"].pop("control_cpu_ms_raw"),
                "no finite control_cpu_ms_raw",
            ),
            (
                "contradictory-control-net", "cdp-fast",
                lambda record: record["teardown"].__setitem__(
                    "control_cpu_ms_net", 5.0
                ),
                "control_cpu_ms_net=5.0 does not match derived",
            ),
            (
                "contradictory-control-bound", "cdp-fast",
                lambda record: record["teardown"].__setitem__(
                    "control_busy_cores_hi", 0.01
                ),
                "control_busy_cores_hi=0.01 does not match derived",
            ),
            (
                "contradictory-clamp", "cdp-fast",
                lambda record: record["teardown"].__setitem__(
                    "machine_cpu_ms_subtraction_clamped", True
                ),
                "clamp classification contradicts",
            ),
            (
                "stale-accounting-version", "cdp-fast",
                lambda record: record["teardown"].__setitem__(
                    "accounting_version", "post-terminal-ambient-v1"
                ),
                "stale accounting semantics",
            ),
        )
        with tempfile.TemporaryDirectory() as d:
            for name, arm, mutation, expected in cases:
                with self.subTest(name=name):
                    src = os.path.join(d, f"{name}.jsonl")
                    self._write_clean_backend(src, "file", 6, 384.0)
                    self._mutate_record(src, arm, mutation)
                    errors = self._metadata_errors(src)
                    self.assertTrue(
                        any(expected in error for error in errors),
                        errors,
                    )

    def test_in_resolution_negative_control_is_transparent_and_valid(self):
        def clamp_control(record):
            teardown = record["teardown"]
            uncertainty = teardown["cpu_residual_uncertainty_ms"]
            teardown["control_machine_cpu_ms"] = 0.0
            teardown["control_harness_cpu_ms"] = 10.0
            teardown["control_cpu_ms_raw"] = -10.0
            teardown["control_cpu_ms_net"] = 0.0
            teardown["control_cpu_ms_net_lo"] = 0.0
            teardown["control_cpu_ms_net_hi"] = uncertainty - 10.0
            teardown["control_cpu_ms_subtraction_clamped"] = True
            teardown["control_busy_cores"] = 0.0
            teardown["control_busy_cores_lo"] = 0.0
            teardown["control_busy_cores_hi"] = (
                (uncertainty - 10.0) / teardown["control_wall_ms"]
            )
            machine_window = teardown["machine_cpu_window_ms"]
            teardown["machine_cpu_ms_excess"] = teardown["machine_cpu_ms_net"]
            teardown["machine_cpu_ms_excess_lo"] = (
                teardown["machine_cpu_ms_net_lo"]
                - teardown["control_busy_cores_hi"] * machine_window
            )
            teardown["machine_cpu_ms_excess_hi"] = (
                teardown["machine_cpu_ms_net_hi"]
            )

        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "clamped-control.jsonl")
            self._write_clean_backend(src, "file", 6, 384.0)
            self._mutate_record(src, "cdp-fast", clamp_control)
            self.assertEqual(self._metadata_errors(src), [])

    def test_accounting_resolution_and_window_are_bound_to_raw_evidence(self):
        def recompute(teardown):
            uncertainty = 6 * teardown["machine_cpu_resolution_ms"] + 2 * (
                teardown["harness_cpu_resolution_ms"]
            )
            teardown["cpu_residual_uncertainty_ms"] = uncertainty
            for prefix, machine_field, harness_field in (
                ("machine_cpu_ms", "machine_cpu_ms", "harness_cpu_ms"),
                (
                    "control_cpu_ms",
                    "control_machine_cpu_ms",
                    "control_harness_cpu_ms",
                ),
            ):
                raw = teardown[machine_field] - teardown[harness_field]
                teardown[f"{prefix}_raw"] = raw
                teardown[f"{prefix}_net"] = max(0.0, raw)
                teardown[f"{prefix}_net_lo"] = max(0.0, raw - uncertainty)
                teardown[f"{prefix}_net_hi"] = max(0.0, raw + uncertainty)
                teardown[f"{prefix}_subtraction_clamped"] = raw < 0.0
            control_wall = teardown["control_wall_ms"]
            teardown["control_busy_cores"] = (
                teardown["control_cpu_ms_net"] / control_wall
            )
            teardown["control_busy_cores_lo"] = (
                teardown["control_cpu_ms_net_lo"] / control_wall
            )
            teardown["control_busy_cores_hi"] = (
                teardown["control_cpu_ms_net_hi"] / control_wall
            )
            machine_window = teardown["machine_cpu_window_ms"]
            teardown["machine_cpu_ms_excess"] = (
                teardown["machine_cpu_ms_net"]
                - teardown["control_busy_cores"] * machine_window
            )
            teardown["machine_cpu_ms_excess_lo"] = (
                teardown["machine_cpu_ms_net_lo"]
                - teardown["control_busy_cores_hi"] * machine_window
            )
            teardown["machine_cpu_ms_excess_hi"] = (
                teardown["machine_cpu_ms_net_hi"]
                - teardown["control_busy_cores_lo"] * machine_window
            )

        def forge_narrow_resolution(record):
            teardown = record["teardown"]
            teardown["machine_cpu_resolution_ms"] = 0.001
            teardown["harness_cpu_resolution_ms"] = 0.001
            recompute(teardown)

        def forge_short_machine_window(record):
            teardown = record["teardown"]
            teardown["machine_cpu_window_ms"] = teardown["reap_wall_ms"] / 2
            recompute(teardown)

        def forge_short_control_window(record):
            teardown = record["teardown"]
            teardown["control_wall_ms"] = teardown["control_target_ms"] / 2
            recompute(teardown)

        cases = (
            (
                "forged-resolution",
                forge_narrow_resolution,
                "machine_cpu_resolution_ms=0.001 does not match derived 10.0",
            ),
            (
                "short-machine-window",
                forge_short_machine_window,
                "machine CPU window does not enclose reap_wall_ms",
            ),
            (
                "short-control-window",
                forge_short_control_window,
                "control window ended before its declared target",
            ),
        )
        with tempfile.TemporaryDirectory() as d:
            for name, mutation, expected in cases:
                with self.subTest(name=name):
                    src = os.path.join(d, f"{name}.jsonl")
                    self._write_clean_backend(src, "file", 6, 384.0)
                    self._mutate_record(src, "cdp-fast", mutation)
                    errors = self._metadata_errors(src)
                    self.assertTrue(
                        any(expected in error for error in errors), errors
                    )

    def test_busy_host_evidence_and_allow_busy_override_gate_publication(self):
        cases = (
            ("start-load", {"loadavg": ["2.1", "0.1", "0.1"]}, "host loadavg1"),
            ("guard-load", {"quiet_guard_loadavg1": 2.1}, "guard-time loadavg1"),
            ("allow-busy", {"allow_busy": True}, "used ALLOW_BUSY"),
            (
                "bad-limit-type",
                {"quiet_loadavg1_limit": "2.0"},
                "no valid quiet_loadavg1_limit",
            ),
        )
        with tempfile.TemporaryDirectory() as d:
            for name, overrides, expected in cases:
                with self.subTest(name=name):
                    src = os.path.join(d, f"{name}.jsonl")
                    self._write_clean_backend(
                        src, "file", 6, 384.0, **overrides
                    )
                    errors = self._metadata_errors(src)
                    self.assertTrue(
                        any(expected in error for error in errors),
                        errors,
                    )

    def test_boot_identity_must_be_a_hash_in_reqanalyze(self):
        """reqanalyze reads only host_boot_sha256: a raw boot id in that field,
        or the retired field name alone, is not a boot identity."""
        raw = "12345678-9abc-4def-8123-456789abcdef"
        cases = (
            ("raw-in-hash-field", {"host_boot_sha256": raw}),
            ("short-hash", {"host_boot_sha256": "1" * 63}),
            ("empty", {"host_boot_sha256": ""}),
        )
        with tempfile.TemporaryDirectory() as d:
            for name, overrides in cases:
                with self.subTest(name=name):
                    src = os.path.join(d, f"{name}.jsonl")
                    self._write_clean_backend(src, "file", 6, 384.0, **overrides)
                    errors = self._metadata_errors(src)
                    self.assertTrue(
                        any("host_boot_sha256" in error for error in errors),
                        errors,
                    )
            retired = os.path.join(d, "retired.jsonl")
            self._write_clean_backend(
                retired, "file", 6, 384.0,
                **{"host_boot_" + "id": raw, "host_boot_sha256": None},
            )
            errors = self._metadata_errors(retired)
            self.assertTrue(
                any("no valid host_boot_sha256" in error for error in errors),
                errors,
            )

    def test_port_host_ip_must_be_canonical(self):
        with tempfile.TemporaryDirectory() as d:
            canonical = os.path.join(d, "canonical.jsonl")
            noncanonical = os.path.join(d, "noncanonical.jsonl")
            self._write_clean_backend(
                canonical,
                "file",
                6,
                384.0,
                port_mappings=[{
                    "host_ip": "127.0.0.1",
                    "host_port": 9222,
                    "guest_port": 9222,
                    "proto": "tcp",
                }],
            )
            self.assertEqual(self._metadata_errors(canonical), [])
            cell = reqanalyze.load([canonical])[0]["cell"]
            self.assertEqual(cell["port_mappings"][0]["host_ip"], "127.0.0.1")

            self._write_clean_backend(
                noncanonical,
                "file",
                6,
                384.0,
                port_mappings=[{
                    "host_ip": "2001:0db8::1",
                    "host_port": 9222,
                    "guest_port": 9222,
                    "proto": "tcp",
                }],
            )
            errors = self._metadata_errors(noncanonical)
            self.assertTrue(
                any("no valid port_mappings" in error for error in errors),
                errors,
            )

    def test_failed_records_are_counted_per_arm_and_gate_publication(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._synthetic(src)
            buf = io.StringIO()
            with redirect_stdout(buf):
                reqanalyze.main_with(["--json-out", dst, src])
            with open(dst) as result_file:
                out = json.load(result_file)
            self.assertEqual(out["arms"]["cdp"]["attempted"], 8)
            self.assertEqual(out["arms"]["cdp"]["failed"], 3)
            self.assertEqual(out["arms"]["exec"]["failed"], 0)
            self.assertIn("failure_rate_ci", out["arms"]["cdp"])
            self.assertIs(out["arms"]["cdp"]["publishable"], False)
            self.assertIs(out["arms"]["exec"]["publishable"], True)
            self.assertIn("DO NOT PUBLISH", buf.getvalue())

    def test_a_leak_on_a_FAILED_request_is_still_reported(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._synthetic(src)
            buf = io.StringIO()
            with redirect_stdout(buf):
                reqanalyze.main_with(["--json-out", dst, src])
            with open(dst) as result_file:
                out = json.load(result_file)
            self.assertEqual(
                out["arms"]["cdp"]["all_gone_confirmed"], [5, 8],
                "the 3 failed reps' teardowns must be examined, not filtered out",
            )
            self.assertIn("NOT CONFIRMED GONE", buf.getvalue())

    def test_the_stage_header_does_not_claim_forward_localhost(self):
        """AGENTS.md: `--forward-localhost` is GUEST->HOST and cannot carry this path.

        RED BEFORE THE FIX: the CDP stage table printed under
            CDP ARMS: per-request stage decomposition (host -> clone over forward-localhost)
        The harness never passes `--forward-localhost` — reqbench.sh publishes
        port 9222 and fc-agent DNATs it from guest eth0 to guest loopback.
        a55d25d4 claimed to have fixed the direction
        "in the right direction" everywhere; `git show` proves it never touched
        this line, which was then the only place in bench/chromium still asserting
        the wrong one.
        """
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            self._synthetic(src)
            buf = io.StringIO()
            with redirect_stdout(buf):
                reqanalyze.main_with([src, "--no-gate"])
            text = buf.getvalue()
            self.assertNotIn("forward-localhost", text)
            self.assertIn("publish", text)
            self.assertIn("guest loopback", text)

    def test_a_null_all_gone_is_not_counted_as_confirmed(self):
        """`ag.count(False)` treats null and absent as CONFIRMED GONE.

        RED BEFORE THE FIX, reproduced by running the branch analyzer on 27
        `all_gone: true` + 2 `all_gone: null` + 1 with the key absent:
            all_gone: 27/30 confirmed
        No warning, no per-rep dump, and `--json-out` said `[27, 30]` — the
        numerator and denominator disagreeing by three while the report reads
        clean. a55d25d4 EDITED these exact lines and reinforced the False-only
        test rather than fixing it.
        """
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(src, "file", 6, 384.0)
            with open(src) as source:
                rows = [json.loads(line) for line in source]
            targets = [
                row for row in rows
                if row.get("arm") == "cdp" and row.get("warmup") is False
            ][:3]
            targets[0]["teardown"]["all_gone"] = None
            targets[1]["teardown"]["all_gone"] = None
            targets[2]["teardown"].pop("all_gone")
            with open(src, "w") as target:
                for row in rows:
                    target.write(json.dumps(row) + "\n")
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = self._run_gate_fixture(["--json-out", dst, src, "--no-gate"])
            text = buf.getvalue()
            self.assertIn("** 3 NOT CONFIRMED GONE **", text)
            for row in targets:
                rep = row["rep"]
                self.assertIn(f"rep {rep}", text, f"rep {rep} must appear in the dump")
            with open(dst) as f:
                out = json.load(f)
            self.assertEqual(out["arms"]["cdp"]["all_gone_confirmed"], [5, 8])
            self.assertEqual(out["arms"]["cdp"]["all_gone_no_evidence"], 3)
            self.assertEqual(rc, 0, "--no-gate was passed")

    def test_a_transport_drop_is_named_in_the_failure_breakdown(self):
        """A record whose diagnostic is only NESTED must still be named.

        RED BEFORE THE FIX, run against the shipped analyzer on the shape
        `run_cdp_request` actually emitted (error under `render`):
            FAILURE x3: rc=None
        The WsClosed message, the stage and the failure_class never reached the
        operator, and the existing test passed only because its fixture put
        `error` at the TOP level — a shape the producer did not write.
        """
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._synthetic(src)
            buf = io.StringIO()
            with redirect_stdout(buf):
                self._run_gate_fixture(["--json-out", dst, src, "--no-gate"])
            text = buf.getvalue()
            self.assertIn("WsClosed", text)
            self.assertNotIn("rc=None", text)
            with open(dst) as f:
                out = json.load(f)
            self.assertEqual(out["arms"]["cdp"]["failure_classes"], {"transport": 3})

    def test_failure_class_is_consumed_not_just_written(self):
        """RED BEFORE THE FIX: `git grep failure_class` over the whole branch
        returned exactly ONE hit — the line in cdpdrive.py that writes it. The
        comment above it said downstream could gate on it instead of
        substring-matching the message; nothing downstream read it."""
        with open(os.path.join(HERE, "reqanalyze.py")) as f:
            self.assertIn("failure_class", f.read(),
                          "the analyzer must CONSUME the classification, not just "
                          "let cdpdrive write it into the void")

    def test_an_unpublishable_arm_makes_the_analyzer_exit_nonzero(self):
        """RED BEFORE THE FIX: measured EXIT CODE 0 at 10% cdp censoring with
        ** DO NOT PUBLISH THIS ARM'S LATENCY ** on stdout. A harness that exits 0
        on a run it has itself marked DO NOT PUBLISH will have those numbers
        quoted by someone who only checked the exit code."""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            self._write_clean_backend(src, "file", 200, 384.0)
            with open(src) as source:
                rows = [json.loads(line) for line in source]
            for row in rows:
                if row.get("arm") == "cdp" and row.get("warmup") is False:
                    row["ok"] = False
                    row["error"] = "WsClosed: connection closed mid-frame"
                    row["failure_class"] = "transport"
                    row["render"] = {
                        "ok": False,
                        "error": row["error"],
                        "failure_class": "transport",
                        "stage": "navigate",
                    }
                    break
            with open(src, "w") as target:
                for row in rows:
                    target.write(json.dumps(row) + "\n")
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = self._run_gate_fixture([src])
            self.assertIn("DO NOT PUBLISH", buf.getvalue())
            self.assertNotEqual(rc, 0, "the run must gate, not merely narrate")

    def test_199_measured_cdp_attempts_fail_the_backend_gate(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(src, "file", 199, 384.0)
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as f:
                out = json.load(f)
            sample = out["gate"]["cdp_sample_size"]
            self.assertEqual(sample["measured_non_warmup_attempts_per_arm"]["cdp"], 199)
            self.assertIs(sample["passed"], False)
            self.assertIs(out["publishable"], False)
            self.assertIn("199/200", " ".join(out["gate"]["reasons"]))
            self.assertEqual(rc, 5, buf.getvalue())

    def test_200_measured_cdp_attempts_pass_the_backend_gate(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(src, "file", 200, 384.0)
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as f:
                out = json.load(f)
            self.assertEqual(
                out["gate"]["cdp_sample_size"]
                ["measured_non_warmup_attempts_per_arm"]["cdp"],
                200,
            )
            self.assertIs(out["publishable"], True, out["gate"])
            self.assertIs(out["gate"]["passed"], True)
            self.assertEqual(rc, 0, buf.getvalue())

    def test_two_backend_inputs_are_analyzed_without_pooling(self):
        with tempfile.TemporaryDirectory() as d:
            file_src = os.path.join(d, "file.jsonl")
            uffd_src = os.path.join(d, "uffd.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(file_src, "file", 200, 100.0)
            self._write_clean_backend(uffd_src, "uffd", 200, 900.0)
            with redirect_stdout(io.StringIO()):
                rc = self._run_gate_fixture(
                    ["--json-out", dst, file_src, uffd_src]
                )
            with open(dst) as f:
                out = json.load(f)
            self.assertEqual(set(out["backends"]), {"file", "uffd"})
            self.assertEqual(out["backends"]["file"]["sources"], [file_src])
            self.assertEqual(out["backends"]["uffd"]["sources"], [uffd_src])
            for backend in ("file", "uffd"):
                count = out["backends"][backend]["gate"]["cdp_sample_size"][
                    "measured_non_warmup_attempts_per_arm"
                ]["cdp"]
                self.assertEqual(count, 200, f"{backend} was pooled with the other backend")
            self.assertEqual(out["backends"]["file"]["arms"]["cdp"]
                             ["blocking_ms"]["median"], 100.0)
            self.assertEqual(out["backends"]["uffd"]["arms"]["cdp"]
                             ["blocking_ms"]["median"], 900.0)
            self.assertIs(out["publishable"], True)
            self.assertEqual(rc, 0)

    def test_detected_drift_fails_even_when_no_gate_overrides_exit_status(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(
                src, "uffd", 200, 384.0,
                noop_values=(10.0,) * 100 + (100.0,) * 100,
            )
            with redirect_stdout(io.StringIO()):
                gated_rc = self._run_gate_fixture(["--json-out", dst, src])
            self.assertEqual(gated_rc, 5)

            with redirect_stdout(io.StringIO()):
                override_rc = self._run_gate_fixture(
                    ["--json-out", dst, "--no-gate", src]
                )
            with open(dst) as f:
                out = json.load(f)
            self.assertIs(out["gate"]["baseline_drift"]["significant"], True)
            self.assertIs(out["gate"]["baseline_drift"]["passed"], False)
            self.assertIn("baseline drift", " ".join(out["gate"]["reasons"]))
            self.assertIs(out["publishable"], False)
            self.assertIs(out["gate"]["passed"], False)
            self.assertIs(out["gate"]["exit_code_overridden"], True)
            self.assertEqual(override_rc, 0)

    def test_missing_noop_control_fails_publication(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(src, "file", 200, 384.0)
            with open(src) as f:
                rows = [json.loads(line) for line in f]
            with open(src, "w") as f:
                for row in rows:
                    if row.get("arm") != "noop":
                        f.write(json.dumps(row) + "\n")
            with redirect_stdout(io.StringIO()):
                rc = self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as f:
                out = json.load(f)
            self.assertIs(out["gate"]["baseline_drift"]["evaluated"], False)
            self.assertIs(out["gate"]["baseline_drift"]["passed"], False)
            self.assertIn("0/6", " ".join(out["gate"]["reasons"]))
            self.assertIs(out["publishable"], False)
            self.assertEqual(rc, 5)

    def test_recreated_tag_with_same_legacy_identity_never_pools(self):
        """The exact generation and config digest, not tag/time/VM, define a cell."""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            first = os.path.join(d, "first.jsonl")
            second = os.path.join(d, "second.jsonl")
            self._write_clean_backend(
                first, "file", 100, 100.0,
                snapshot="same-reused-tag",
                snapshot_created_at="2026-08-09T00:00:00Z",
                snapshot_vm_id="vm-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                snapshot_generation_id="aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                snapshot_config_sha256="1" * 64,
            )
            self._write_clean_backend(
                second, "file", 100, 900.0,
                snapshot="same-reused-tag",
                snapshot_created_at="2026-08-09T00:00:00Z",
                snapshot_vm_id="vm-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                snapshot_generation_id="bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                snapshot_config_sha256="2" * 64,
            )
            with open(src, "wb") as out, open(first, "rb") as a, open(second, "rb") as b:
                out.write(a.read())
                out.write(b.read())
            dst = os.path.join(d, "r.json")
            with redirect_stdout(io.StringIO()):
                rc = self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as f:
                result = json.load(f)
            self.assertEqual(len(result["backends"]), 2)
            counts = sorted(
                cell["gate"]["cdp_sample_size"]
                ["measured_non_warmup_attempts_per_arm"]["cdp"]
                for cell in result["backends"].values()
            )
            self.assertEqual(counts, [100, 100])
            self.assertTrue(all(key.startswith("file:") for key in result["backends"]))
            self.assertIs(result["publishable"], False)
            self.assertEqual(rc, 5)

    def test_same_backend_files_with_different_quality_never_pool(self):
        with tempfile.TemporaryDirectory() as d:
            a = os.path.join(d, "a.jsonl")
            b = os.path.join(d, "b.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(a, "uffd", 100, 100.0, quality=75)
            self._write_clean_backend(b, "uffd", 100, 900.0, quality=90)
            with redirect_stdout(io.StringIO()):
                rc = self._run_gate_fixture(["--json-out", dst, a, b])
            with open(dst) as f:
                result = json.load(f)
            self.assertEqual(len(result["backends"]), 2)
            self.assertEqual(
                {cell["cell"]["quality"] for cell in result["backends"].values()},
                {75, 90},
            )
            self.assertIs(result["publishable"], False)
            self.assertEqual(rc, 5)

    def test_metric_provenance_names_record_and_governing_meta_lines(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(src, "file", 200, 384.0)
            with redirect_stdout(io.StringIO()):
                rc = self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as f:
                result = json.load(f)
            refs = result["arms"]["cdp"]["blocking_ms"]["provenance"]
            self.assertEqual(refs[0]["path"], src)
            self.assertEqual(refs[0]["meta_line"], 1)
            with open(src) as source:
                expected_lines = [
                    line_no
                    for line_no, line in enumerate(source, 1)
                    if line_no > 1
                    and (record := json.loads(line)).get("arm") == "cdp"
                    and record.get("warmup") is False
                ]
            self.assertEqual(
                refs[0]["record_lines"],
                reqanalyze._line_ranges(expected_lines),
            )
            self.assertEqual(refs[0]["n"], 200)
            self.assertEqual(refs[0]["sha256"], reqbench.sha256_file(src))
            self.assertEqual(rc, 0)

    def test_record_before_metadata_is_rejected_with_its_line(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            with open(src, "w") as f:
                f.write(json.dumps({"arm": "cdp", "rep": 0, "ok": True}) + "\n")
            datasets = reqanalyze.load([src])
            self.assertEqual(len(datasets), 1)
            self.assertIn(f"{src}:1", datasets[0]["metadata_errors"][0])
            self.assertEqual(datasets[0]["records"][0]["_source"]["meta_line"], None)

    def test_per_child_cpu_is_reported_by_name_not_pooled(self):
        """Pooling across children medians a straggler away.

        RED BEFORE THE FIX: reqanalyze appended every child's value to one list and
        discarded the name, so {firecracker 110 ms, holder 0 ms, pasta 0 ms}
        published a median of 0 — the opposite of the finding.
        """
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._write_clean_backend(src, "file", 6, 372.0)
            with open(src) as source:
                rows = [json.loads(line) for line in source]
            for record in rows:
                if record.get("arm") != "cdp-fast":
                    continue
                record["teardown"]["tick_ms"] = 10.0
                record["teardown"]["per_child_cpu"] = {
                    "fcvm": {
                        "reclaim_cpu_ms": 0.0, "complete": True,
                        "below_resolution": True, "reclaim_cpu_ms_hi": 20.0,
                    },
                    "firecracker": {
                        "reclaim_cpu_ms": 110.0, "complete": True,
                        "below_resolution": False, "reclaim_cpu_ms_hi": 130.0,
                    },
                    "sleep": {
                        "reclaim_cpu_ms": 0.0, "complete": True,
                        "below_resolution": True, "reclaim_cpu_ms_hi": 20.0,
                    },
                    "pasta": {
                        "reclaim_cpu_ms": 0.0, "complete": True,
                        "below_resolution": True, "reclaim_cpu_ms_hi": 20.0,
                    },
                }
            with open(src, "w") as target:
                for row in rows:
                    target.write(json.dumps(row) + "\n")
            buf = io.StringIO()
            with redirect_stdout(buf):
                self._run_gate_fixture(["--json-out", dst, src])
            with open(dst) as result_file:
                out = json.load(result_file)
            per_child = out["arms"]["cdp-fast"]["reclaim_cpu_ms_by_child"]
            self.assertIn("firecracker", per_child)
            self.assertIn("pasta", per_child)
            self.assertEqual(per_child["firecracker"]["median"], 110.0)
            text = buf.getvalue()
            self.assertIn("firecracker", text)
            self.assertNotIn(
                "0.00 [0.00, 0.00] ms", text,
                "a sub-tick child must print as a bound, never as an exact zero",
            )
            self.assertIn("below /proc tick resolution", text)

    def _cpu_fixture(self, d, mutate=None, server=None):
        """server: "windows" stamps tiled, acknowledged memory-server windows
        on every request (30 ms for cdp-fast, 10 ms for the others),
        "varying" does the same with cdp-fast windows of 10, 30, 50 ms and so
        on, "file" marks every request file-backed, and None leaves no
        samples."""
        src = os.path.join(d, "r.jsonl")
        dst = os.path.join(d, "r.json")
        self._write_clean_backend(src, "uffd", 6, 372.0)
        with open(src) as source:
            rows = [json.loads(line) for line in source]
        requests = [row for row in rows if row.get("kind") != "meta"]
        if server in ("windows", "varying"):
            ms = 1000.0
            fast_seen = 0
            for index, row in enumerate(requests):
                before = {"applicable": True, "ms": ms, "starttime": 7}
                if row["arm"] != "cdp-fast":
                    ms += 10.0
                elif server == "windows":
                    ms += 30.0
                else:
                    ms += 10.0 + 20.0 * fast_seen
                    fast_seen += 1
                row["serve_cpu_before"] = before
                row["serve_cpu_after"] = {"applicable": True, "ms": ms, "starttime": 7}
                row["serve_ack"] = {"acknowledged": True, "vm_id": f"vm-{index}",
                                    "worker": "merged", "wait_ms": 1.0}
        elif server == "file":
            for row in requests:
                row["serve_cpu_before"] = {"applicable": False}
                row["serve_cpu_after"] = {"applicable": False}
        fast = [row for row in rows if row.get("arm") == "cdp-fast"]
        measured = [row for row in fast if row.get("warmup") is False]
        self.assertGreater(len(measured), 2)
        for record in fast:
            record["teardown"]["lifetime_cpu_ms_by_child"] = {
                "fcvm": 40.0, "firecracker": 600.0, "pasta": 30.0}
            record["teardown"]["reaped_children_cpu_ms_by_child"] = {
                "fcvm": 5.0, "firecracker": 0.0, "pasta": 0.0}
            record["teardown"]["per_child_cpu"] = {
                "firecracker": {"reclaim_cpu_ms": 110.0, "complete": True},
                "pasta": {"reclaim_cpu_ms": 0.0, "complete": True},
            }
            record["teardown"]["tick_ms"] = 10.0
        if mutate:
            mutate(measured)
        with open(src, "w") as target:
            for row in rows:
                target.write(json.dumps(row) + "\n")
        printout = io.StringIO()
        with redirect_stdout(printout):
            self._run_gate_fixture(["--json-out", dst, src])
        self.cpu_printout = printout.getvalue()
        with open(dst) as result_file:
            return json.load(result_file)["arms"]["cdp-fast"]["request_cpu_ms"], measured

    def test_request_cpu_counts_reaped_helpers(self):
        """RED BEFORE THE FIX: no reduction read the per-child CPU, and fcvm's
        reaped setup helpers (cutime/cstime) were read nowhere. RED ON
        defe392e: the memory server was attributed only in a single-arm run,
        and a publishable schedule always has noop beside its CDP arm, so no
        publishable UFFD run published the server figure or the total. With acknowledged
        windows, the server's figure is the mean of the arm's windows."""
        with tempfile.TemporaryDirectory() as d:
            block, measured = self._cpu_fixture(d, server="windows")
        self.assertTrue(block["complete"])
        self.assertEqual(block["clone_mean_ms"]["mean"], 670.0 + 5.0 + 110.0)
        self.assertEqual(block["clone_mean_ms"]["n"], len(measured))
        self.assertEqual(block["clone_parts_mean_ms"]["reaped_children"], 5.0)
        self.assertEqual(block["records_with_lower_bound_reaping"], 0)
        self.assertNotIn("clone_at_least_mean_ms", block)
        server = block["memory_server"]
        self.assertTrue(server.get("available"),
                        f"four arms on one server withheld its figure: {server}")
        self.assertEqual((server["mean_ms"], server["n"]), (30.0, len(measured)))
        self.assertTrue(1 <= server["blocks"] <= len(measured))
        bound = 40.0 * server["blocks"] / len(measured)
        self.assertEqual(server["quantization_ms"], {"lo": -bound, "hi": bound})
        self.assertEqual(block["total_mean_ms"]["mean"], 670.0 + 5.0 + 110.0 + 30.0)
        self.assertEqual(block["total_quantization_ms"], {"lo": -bound, "hi": 120.0 + bound})

    def test_the_totals_carry_the_memory_servers_sampling_error(self):
        """RED ON 318a25e1: both totals added the memory server's point
        estimate to the clone's figures. The server's windows vary from
        request to request, so it has a sampling error of its own: the
        at-least total's lower end left it out, and the complete total had
        no interval. Each request's clone total is now paired with its own
        server window and the sums are bootstrapped."""
        def windows_of(measured):
            return [r["serve_cpu_after"]["ms"] - r["serve_cpu_before"]["ms"] for r in measured]
        with self.subTest("complete"), tempfile.TemporaryDirectory() as d:
            block, measured = self._cpu_fixture(d, server="varying")
            windows = windows_of(measured)
            self.assertGreater(len(set(windows)), 1, windows)
            total = block["total_mean_ms"]
            self.assertIsInstance(total, dict, f"the complete total carries no interval: {total!r}")
            self.assertEqual((total["mean"], total["lo"], total["hi"], total["n"]),
                             reqanalyze.mean_ci([670.0 + 5.0 + 110.0 + w for w in windows]))

        def reaper_won(measured):
            child = measured[1]["teardown"]["per_child_cpu"]["firecracker"]
            child["reclaim_cpu_ms"] = 0.0
            child["complete"] = False
        with self.subTest("at least"), tempfile.TemporaryDirectory() as d:
            block, measured = self._cpu_fixture(d, reaper_won, server="varying")
            clone = [670.0 + 5.0 + (0.0 if i == 1 else 110.0) for i in range(len(measured))]
            m, lo, _hi, n = reqanalyze.mean_ci(
                [c + w for c, w in zip(clone, windows_of(measured))])
            q_lo = block["memory_server"]["quantization_ms"]["lo"]
            t = block["total_at_least_mean_ms"]
            self.assertEqual((t["at_least"], t["ci_lo"], t["n"]), (m + q_lo, lo + q_lo, n),
                             "the at-least total's lower end left out the server's sampling error")

    def test_a_lower_bound_reaping_publishes_only_at_least_figures(self):
        """RED BEFORE THE FIX: a measured request whose child exited before
        its terminal sample carries a reclaim that is only a lower bound,
        possibly by all of it, and it was averaged into a mean marked
        complete. Withholding every figure instead would publish nothing for
        a real run, where most requests carry one. The complete figures stay
        withheld and the means are published labelled as lower bounds."""
        def reaper_won(complete):
            def mutate(measured):
                # Its last reading was the one taken at the kill.
                child = measured[1]["teardown"]["per_child_cpu"]["firecracker"]
                child["reclaim_cpu_ms"] = 0.0
                child["complete"] = complete
            return mutate
        with tempfile.TemporaryDirectory() as d:
            as_complete, _ = self._cpu_fixture(d, reaper_won(True))
        with tempfile.TemporaryDirectory() as d:
            block, measured = self._cpu_fixture(d, reaper_won(False))
        printout = self.cpu_printout
        self.assertFalse(block["complete"],
                         "a lower-bound reaping was averaged into a complete mean")
        self.assertEqual(block["missing_records"], 0)
        self.assertEqual(block["records_with_lower_bound_reaping"], 1)
        self.assertIn("1 measured requests with a lower-bound reaping",
                      block["withheld_because"])
        for figure in ("clone_mean_ms", "clone_median_ms", "clone_parts_mean_ms",
                       "by_child_at_kill_mean_ms", "total_mean_ms", "total_quantization_ms"):
            self.assertNotIn(figure, block)
        self.assertIn("clone_at_least_mean_ms", block,
                      "a lower-bound reaping withheld the at-least figures too")
        at_least = block["clone_at_least_mean_ms"]
        self.assertEqual(sorted(at_least),
                         ["at_least", "ci_lo", "n", "provenance", "quantization_ms"])
        self.assertLessEqual(at_least["at_least"], as_complete["clone_mean_ms"]["mean"],
                             "the at-least mean left out the lower-bound reading")
        self.assertLessEqual(at_least["ci_lo"], as_complete["clone_mean_ms"]["lo"])
        self.assertEqual(at_least["n"], len(measured))
        self.assertEqual(at_least["quantization_ms"],
                         as_complete["clone_mean_ms"]["quantization_ms"])
        self.assertRegex(printout, r"clone AT LEAST .* LOWER BOUND")
        self.assertNotIn("clone mean ", printout)
        # No request carries a memory-server sample, so there is no total.
        self.assertFalse(block["memory_server"]["available"])
        self.assertNotIn("total_at_least_mean_ms", block)
        with tempfile.TemporaryDirectory() as d:
            block, _ = self._cpu_fixture(d, reaper_won(False), server="file")
        self.assertEqual(block["total_at_least_mean_ms"]["at_least"],
                         block["clone_at_least_mean_ms"]["at_least"])
        self.assertEqual(block["total_at_least_mean_ms"]["quantization_ms"],
                         {"lo": 0.0, "hi": 120.0})
        self.assertRegex(self.cpu_printout, r"total AT LEAST .* LOWER BOUND")

    def test_one_incomplete_request_withholds_every_cpu_figure(self):
        """RED BEFORE THE FIX: a request without a reading was dropped and
        the rest published under a smaller n. A missing reading bounds
        nothing, so no at-least figure is published either."""
        def drop(measured):
            del measured[0]["teardown"]["reaped_children_cpu_ms_by_child"]

        def drop_and_reaper_won(measured):
            drop(measured)
            measured[1]["teardown"]["per_child_cpu"]["firecracker"]["complete"] = False
        for mutate in (drop, drop_and_reaper_won):
            with self.subTest(mutate.__name__), tempfile.TemporaryDirectory() as d:
                block, _ = self._cpu_fixture(d, mutate)
                self.assertFalse(block["complete"])
                self.assertEqual(block["missing_records"], 1)
                for figure in ("clone_mean_ms", "clone_at_least_mean_ms", "memory_server",
                               "total_mean_ms", "total_at_least_mean_ms"):
                    self.assertNotIn(figure, block)

    def test_request_cpu_carries_the_proc_tick_quantization(self):
        """RED BEFORE THE FIX: every part of the clone figure is a sum of
        /proc counters truncated to the tick, and only a bootstrap CI was
        published, so a mean read in 10 ms steps claimed precision below
        them. Each of the three children's final utime+stime and its reaped
        cutime+cstime are two truncated counters, so each record reads up to
        6 x 2 x 10 ms low. A file-backed run has no memory server, so the
        total carries the clone's bound alone."""
        with tempfile.TemporaryDirectory() as d:
            block, _ = self._cpu_fixture(d)
        self.assertEqual(block["clone_mean_ms"]["quantization_ms"],
                         {"lo": 0.0, "hi": 120.0, "tick_ms": 10.0})
        self.assertNotIn("total_quantization_ms", block)
        with tempfile.TemporaryDirectory() as d:
            block, _ = self._cpu_fixture(d, server="file")
        self.assertEqual(block["memory_server"]["quantization_ms"], {"lo": 0.0, "hi": 0.0})
        self.assertEqual(block["total_quantization_ms"], {"lo": 0.0, "hi": 120.0})

    def test_a_request_without_its_tick_withholds_every_cpu_figure(self):
        """Without the tick the readings' quantization cannot be stated."""
        def drop(measured):
            del measured[0]["teardown"]["tick_ms"]
        with tempfile.TemporaryDirectory() as d:
            block, _ = self._cpu_fixture(d, drop)
        self.assertFalse(block["complete"])
        self.assertNotIn("clone_mean_ms", block)

    def test_a_malformed_cpu_value_counts_as_an_incomplete_reading(self):
        """RED BEFORE THE FIX: the CPU maps were summed unchecked, so a
        string raised TypeError out of the analyzer, and a negative or
        boolean value published a lowered mean marked complete. A value that
        is not a finite non-negative number is no reading, and one request
        holding one withholds every figure."""
        def set_value(key, child, value):
            def mutate(measured):
                measured[0]["teardown"][key][child] = value
            return mutate

        def set_reclaim(measured):
            measured[0]["teardown"]["per_child_cpu"]["pasta"]["reclaim_cpu_ms"] = -50.0
        for label, mutate in (
                ("string at the kill", set_value("lifetime_cpu_ms_by_child", "firecracker", "600")),
                ("negative reaped", set_value("reaped_children_cpu_ms_by_child", "fcvm", -500.0)),
                ("boolean at the kill", set_value("lifetime_cpu_ms_by_child", "fcvm", True)),
                ("negative reclaim", set_reclaim),
        ):
            with self.subTest(label), tempfile.TemporaryDirectory() as d:
                block, _ = self._cpu_fixture(d, mutate)
                self.assertFalse(block["complete"], "a malformed value was averaged in")
                self.assertEqual(block["missing_records"], 1)
                for figure in ("clone_mean_ms", "clone_at_least_mean_ms", "total_mean_ms"):
                    self.assertNotIn(figure, block)



class ServeCpuSample(unittest.TestCase):
    """The memory server's cumulative CPU, its own and its reaped children's."""

    def test_a_live_server_reads_all_four_counters(self):
        ticks = reqbench.proc_cpu_ticks(os.getpid())
        got = reqbench.serve_cpu_sample(os.getpid())
        self.assertEqual(got["starttime"], ticks[4])
        self.assertGreaterEqual(got["ms"], sum(ticks[:4]) * 1000.0 / reqbench.CLK_TCK)

    def test_a_server_that_is_gone_is_an_error_not_zero(self):
        p = subprocess.Popen(["true"])
        p.wait()
        got = reqbench.serve_cpu_sample(p.pid)
        self.assertNotIn("ms", got)
        self.assertIn("not readable", got["error"])

    def test_a_file_backed_restore_has_no_server(self):
        self.assertEqual(reqbench.serve_cpu_sample(0), {"applicable": False})


class MemoryServerAverage(unittest.TestCase):
    """The memory server's CPU per request, from per-request windows."""

    @staticmethod
    def schedule(windows, warmup=1, starttime=7, start_ms=100.0):
        """Records in schedule order, one per (arm, window_ms), carrying
        tiled, acknowledged memory-server windows; the first `warmup` are
        warmups."""
        recs, ms = [], start_ms
        for index, (arm, window) in enumerate(windows):
            before = {"applicable": True, "ms": ms, "starttime": starttime}
            ms += window
            recs.append({"arm": arm, "rep": index, "warmup": index < warmup,
                         "serve_cpu_before": before,
                         "serve_cpu_after": {"applicable": True, "ms": ms,
                                             "starttime": starttime},
                         "serve_ack": {"acknowledged": True, "vm_id": f"vm-{index}",
                                       "worker": "merged", "wait_ms": 1.0}})
        return recs

    @staticmethod
    def measured(recs, arm="cdp-fast"):
        return [r for r in recs if r["arm"] == arm and not r["warmup"]]

    def single_arm(self, windows):
        """A warmup, then one measured cdp-fast request per window."""
        return self.schedule([("cdp-fast", 5.0)] + [("cdp-fast", w) for w in windows])

    def test_a_decreasing_server_counter_is_a_failed_reading(self):
        """RED BEFORE THE FIX (defe392e): the samples were checked one by
        one but not for order, so a reading below the one before it, with
        the same starttime, gave negative growth that was reported as the
        server's CPU and subtracted from the total. The counter only rises,
        so a decrease is a failed reading."""
        recs = self.single_arm([10.0, -10.0, 30.0])
        got = reqanalyze.memory_server_average(recs, self.measured(recs), 10.0)
        self.assertFalse(got["available"], f"a decreasing counter was attributed: {got}")
        self.assertEqual(got["reason"], "a memory-server sample decreased")

    def test_interleaved_arms_with_acknowledged_windows_are_attributed(self):
        """Every publishable schedule has noop beside its CDP arm, and the
        figure used to be withheld from any UFFD run with a second arm
        (test_request_cpu_counts_reaped_helpers drives that end to end).
        Each acknowledged window holds its own request's server work to
        within one tick, so the arm's figure is the mean of its windows. The truncation bound
        counts one pair of end samples per run of the arm's consecutive
        windows: here three runs over four requests."""
        recs = self.schedule([
            ("noop", 7.0), ("cdp-fast", 41.0),
            ("cdp-fast", 30.0), ("noop", 10.0), ("cdp-fast", 34.0),
            ("cdp-fast", 26.0), ("noop", 12.0), ("noop", 9.0), ("cdp-fast", 38.0),
        ], warmup=2)
        got = reqanalyze.memory_server_average(recs, self.measured(recs), 10.0)
        self.assertTrue(got["available"], got)
        self.assertEqual(got["mean_ms"], (30.0 + 34.0 + 26.0 + 38.0) / 4)
        self.assertEqual((got["n"], got["blocks"]), (4, 3))
        self.assertEqual(got["quantization_ms"], {"lo": -30.0, "hi": 30.0})
        self.assertLessEqual(got["lo"], got["mean_ms"])
        self.assertGreaterEqual(got["hi"], got["mean_ms"])
        single = self.single_arm([10.0, 20.0, 30.0])
        got = reqanalyze.memory_server_average(single, self.measured(single), 10.0)
        self.assertEqual((got["mean_ms"], got["blocks"]), (20.0, 1))
        self.assertEqual(got["quantization_ms"], {"lo": -40.0 / 3, "hi": 40.0 / 3})

    def test_a_window_the_record_cannot_prove_exclusive_is_not_attributed(self):
        """A window holds its request's server work, to within one tick,
        when every window was acknowledged, the windows tile the run, and
        the first window, which also holds the server's start-up work, is a
        warmup's."""
        def unacknowledged_warmup(recs):
            recs[0]["serve_ack"] = {
                "acknowledged": False,
                "reason": "timed out after 30 s waiting for vm-0 to disconnect",
                "wait_ms": 30000.0}

        def no_acknowledgement(recs):
            del recs[3]["serve_ack"]

        def a_gap_between_windows(recs):
            recs[2]["serve_cpu_before"] = dict(
                recs[2]["serve_cpu_before"], ms=recs[2]["serve_cpu_before"]["ms"] + 5.0)

        def a_measured_first_window(recs):
            recs[0]["warmup"] = False
        for mutate, reason in (
                (unacknowledged_warmup,
                 "request cdp-fast:0 was not acknowledged by the memory server: "
                 "timed out after 30 s waiting for vm-0 to disconnect"),
                (no_acknowledgement,
                 "request cdp-fast:3 was not acknowledged by the memory server: "
                 "no acknowledgement recorded"),
                (a_gap_between_windows, "the memory-server windows do not tile the schedule"),
                (a_measured_first_window,
                 "the first request's window holds the memory server's start-up work"),
        ):
            with self.subTest(mutate.__name__):
                recs = self.single_arm([10.0, 20.0, 30.0])
                mutate(recs)
                got = reqanalyze.memory_server_average(recs, self.measured(recs), 10.0)
                self.assertFalse(got["available"], got)
                self.assertEqual(got["reason"], reason)

    def test_a_restarted_server_is_not_attributed(self):
        recs = self.single_arm([10.0, 20.0])
        recs[2]["serve_cpu_after"]["starttime"] = 8
        got = reqanalyze.memory_server_average(recs, self.measured(recs), 10.0)
        self.assertFalse(got["available"])
        self.assertIn("restarted", got["reason"])

    def test_a_missing_sample_is_not_attributed(self):
        recs = self.single_arm([10.0, 20.0])
        recs[1]["serve_cpu_before"] = {"applicable": True, "error": "memory server not readable"}
        got = reqanalyze.memory_server_average(recs, self.measured(recs), 10.0)
        self.assertFalse(got["available"])

    def test_a_file_backed_run_has_no_server_cost(self):
        recs = [{"arm": arm, "rep": 0, "warmup": False,
                 "serve_cpu_before": {"applicable": False},
                 "serve_cpu_after": {"applicable": False}} for arm in ("noop", "cdp-fast")]
        got = reqanalyze.memory_server_average(recs, recs[1:], 10.0)
        self.assertEqual((got["available"], got["mean_ms"]), (True, 0.0))

    def test_a_malformed_server_sample_is_not_attributed(self):
        """RED BEFORE THE FIX: a sample without a starttime raised KeyError,
        a string ms raised TypeError, and a negative or boolean ms entered
        the growth and lowered the mean. A sample whose ms is not a finite
        non-negative number, or whose starttime is not an integer, failed."""
        for label, sample in (
                ("no ms or starttime", {"applicable": True}),
                ("string ms", {"applicable": True, "ms": "130", "starttime": 7}),
                ("negative ms", {"applicable": True, "ms": -5.0, "starttime": 7}),
                ("boolean ms", {"applicable": True, "ms": True, "starttime": 7}),
                ("float starttime", {"applicable": True, "ms": 130.0, "starttime": 7.0}),
        ):
            with self.subTest(label):
                recs = self.single_arm([5.0, 5.0, 10.0])
                recs[-1]["serve_cpu_after"] = sample
                got = reqanalyze.memory_server_average(recs, self.measured(recs), 10.0)
                self.assertFalse(got["available"], got)
                self.assertEqual(got["reason"], "a memory-server sample failed")


class ServeAckVerdict(unittest.TestCase):
    """reqbench.serve_ack_verdict over one request's serve log lines."""

    MESSAGES = {
        "connect": ("INFO", "new VM connection"),
        "handler": ("INFO", "page fault handler started"),
        "disconnect": ("INFO", "VM disconnected"),
        "merged": ("INFO", "merged this clone's faults into the snapshot's working set"),
        "failed": ("WARN", "could not persist the working set; restore remains demand-page safe"),
        "unavailable": ("WARN", "working-set persistence worker is unavailable; "
                                "restore remains demand-page safe"),
    }
    QUIET = frozenset({"fcvm", "tokio-runtime-w", "fcvm-ws-write"})

    def lines(self, *steps, vm_id="vm-3"):
        """Serve log lines in fcvm's format, one per step, all for vm_id."""
        out = []
        for step in steps:
            level, message = self.MESSAGES[step]
            out.append(f"2026-10-08T00:00:00.000000Z  {level} uffd: {message} "
                       f"vm_id={vm_id} peer_pid=4242")
        return out

    def test_the_window_stays_open_until_every_step_is_seen(self):
        acked = {"acknowledged": True, "vm_id": "vm-3", "worker": "merged"}
        whole = self.lines("connect", "handler", "disconnect", "merged")
        cases = (
            ("the clone has not disconnected", self.lines("connect", "handler"), True,
             self.QUIET, "vm-3 to disconnect"),
            ("the worker has not logged", self.lines("connect", "handler", "disconnect"), True,
             self.QUIET, "fcvm-ws-write to publish vm-3's working set"),
            ("the admission warm-up is running", whole, True, self.QUIET | {"fcvm-ws-warm"},
             "the memory server's fcvm-ws-warm thread to exit"),
            ("the hole map is being built", whole, True, self.QUIET | {"fcvm-holes"},
             "the memory server's fcvm-holes thread to exit"),
            ("the working set is being split into first-touch tiers", whole, True,
             self.QUIET | {"fcvm-ws-order"}, "the memory server's fcvm-ws-order thread to exit"),
            ("everything is done", whole, True, self.QUIET, acked),
            ("another clone's publication", self.lines("connect", "handler", "disconnect")
             + self.lines("merged", vm_id="vm-30"), True, self.QUIET,
             "fcvm-ws-write to publish vm-3's working set"),
            ("prefetch off schedules no publication",
             self.lines("connect", "handler", "disconnect"), False, self.QUIET,
             dict(acked, worker=None)),
            ("a failed handshake starts no handler, so schedules no publication",
             self.lines("connect", "disconnect"), True, self.QUIET, dict(acked, worker=None)),
            ("a failed publication was declined",
             self.lines("connect", "handler", "disconnect", "failed"), True, self.QUIET,
             dict(acked, worker="failed")),
            ("an unavailable worker declined it",
             self.lines("connect", "handler", "disconnect", "unavailable"), True, self.QUIET,
             dict(acked, worker="unavailable")),
            ("no clone connected", [], True, self.QUIET,
             {"acknowledged": False,
              "reason": "0 clones connected to the memory server during this request"}),
            ("two clones connected", whole + self.lines("connect", vm_id="vm-4"), True,
             self.QUIET,
             {"acknowledged": False,
              "reason": "2 clones connected to the memory server during this request"}),
            ("the server's threads cannot be read", whole, True, None,
             {"acknowledged": False, "reason": "the memory server's threads are not readable"}),
        )
        for label, lines, prefetch, tasks, want in cases:
            with self.subTest(label):
                self.assertEqual(reqbench.serve_ack_verdict(lines, prefetch, tasks), want)


class ServeAcknowledgement(unittest.TestCase):
    """Each request's memory-server window ends once the server has
    acknowledged the work its clone left it (reqbench.ServeWindows).

    These drive the real main() over a UFFD noop,cdp-fast schedule. The
    fixture server does 20 ms of CPU while a clone runs and 30 ms more for
    it after the clone's teardown returns, when its working-set worker
    finishes four polls later; the clone's admission warm-up thread runs
    for its first two polls.
    """

    SNAPSHOT = SnapshotGenerationIdentity.SNAPSHOT
    SEED = 7

    class FakeServer:
        def __init__(self, log_path, prefetch=True, publish=True, on_poll=None):
            self.log_path = log_path
            self.ms = 100.0
            self.served = 0
            self.pending = []
            self.warm_polls = 0
            self.publish = publish
            self.on_poll = on_poll
            with open(log_path, "w") as log:
                log.write(f"Serving snapshot: {ServeAcknowledgement.SNAPSHOT}\n"
                          f"  Serve PID: {os.getpid()}\n")
                log.write(json.dumps({
                    "status": "serving", "snapshot": ServeAcknowledgement.SNAPSHOT,
                    "serve_pid": os.getpid(), "socket": "/tmp/uffd-fixture.sock",
                    "uffd_mode": "copy", "prefetch": prefetch,
                    "working_set_pages": 16, "working_set_bytes": 65536}) + "\n")
            self.emit("UFFD server listening, waiting for VM connections...")

        def emit(self, message, vm_id=None):
            fields = f" vm_id={vm_id} peer_pid=4242" if vm_id else ""
            with open(self.log_path, "a") as log:
                log.write(f"2026-10-08T00:00:00.000000Z  INFO uffd: {message}{fields}\n")

        def serve_clone(self):
            """What one request's clone does to the server, up to its teardown."""
            vm_id = f"vm-{self.served}"
            self.served += 1
            self.warm_polls = 2
            self.emit("new VM connection", vm_id)
            self.emit("page fault handler started", vm_id)
            self.ms += 20.0
            self.emit("VM disconnected", vm_id)
            self.emit("VM exited active_vms=0")
            if self.publish:
                self.pending.append([4, vm_id])

        def task_names(self, _pid):
            """One poll: the detached work advances, then the threads are listed."""
            if self.on_poll is not None:
                self.on_poll(self)
            for job in list(self.pending):
                job[0] -= 1
                if job[0] == 0:
                    self.ms += 30.0
                    self.emit("merged this clone's faults into the snapshot's working set",
                              job[1])
                    self.pending.remove(job)
            names = {"fcvm", "tokio-runtime-w", "fcvm-ws-write"}
            if self.warm_polls:
                self.warm_polls -= 1
                names.add("fcvm-ws-warm")
            return names

        def sample(self, _pid):
            return {"applicable": True, "ms": self.ms, "starttime": 7}

    def expected_schedule(self):
        rng = random.Random(self.SEED)
        schedule = []
        for rep in range(3):
            order = ["noop", "cdp-fast"]
            rng.shuffle(order)
            schedule.extend((arm, rep) for arm in order)
        return schedule

    def _drive_main(self, data_root, server=None, on_request=None, extra_patches=None):
        """main() over noop,cdp-fast, one warmup and two measured reps,
        against `server`, or file-backed when it is None. Returns (main's
        return code, or the HarnessInterrupted it raised; the request rows)."""
        SnapshotGenerationIdentity._write_generation(
            data_root, "33333333-3333-4333-8333-333333333333",
        )
        # serve_uffd_mode needs a live process with a serve state record;
        # this test process stands in for the server.
        state_dir = state_fixture.make_store(os.path.join(data_root, "state"))
        state_fixture.write_vm_state(state_dir, "vm-serve", {
            "pid": os.getpid(),
            "pid_start_time": reqbench.proc_stat_fields(os.getpid())[3],
            "config": {"process_type": "serve", "snapshot_name": self.SNAPSHOT,
                       "uffd_mode": "copy"}})
        runtime_bundle = os.path.join(data_root, "runtime")
        os.makedirs(runtime_bundle)
        manifest_path = os.path.join(runtime_bundle, "MANIFEST.sha256")
        with open(manifest_path, "w") as target:
            target.write("sealed runtime fixture\n")
        fcvm = os.path.join(runtime_bundle, "fcvm")
        state_fixture.write_fake_fcvm(fcvm, os.path.join(data_root, "state"), data_root)
        exact_hashes = {
            os.path.realpath(fcvm): "c" * 64,
            os.path.realpath(manifest_path): "d" * 64,
        }
        calls = []

        def request(arm, rep):
            if server is not None:
                server.serve_clone()
            calls.append((arm, rep))
            if on_request is not None:
                on_request(len(calls))
            return {"arm": arm, "rep": rep, "ok": True,
                    "blocking_ms": 1.0, "wall_ms": 1.0, "teardown": {}}

        patched = {
            "HERE": runtime_bundle,
            "run_noop_request": lambda _args, rep: request("noop", rep),
            "run_cdp_request": lambda _args, rep, fast, probe=None: request(
                "cdp-fast" if fast else "cdp", rep),
            "sha256_file": lambda path: exact_hashes[os.path.realpath(path)],
            "harness_sha256": lambda: "f" * 64,
            "command_text": lambda _argv: "fcvm fixture",
            "_pending_harness_signal": 0,
            "SERVE_ACK_POLL_S": 0.0,
        }
        if server is not None:
            patched.update(serve_cpu_sample=server.sample, serve_task_names=server.task_names)
        patched.update(extra_patches or {})
        saved = {name: getattr(reqbench, name) for name in patched if hasattr(reqbench, name)}
        saved_argv = sys.argv
        saved_signals = {s: signal.getsignal(s) for s in (signal.SIGINT, signal.SIGTERM)}
        env_updates = {
            "REQBENCH_RUNTIME_BUNDLE": runtime_bundle,
            "REQBENCH_SOURCE_REVISION": "e" * 40,
            "REQBENCH_GUARD_LOADAVG1": "0.1",
            "REQBENCH_GUARD_VM_PROCESSES": "0",
            "REQBENCH_QUIET_LOADAVG1_LIMIT": "2.0",
            "REQBENCH_QUIET_GUARD": "1",
            "ALLOW_BUSY": "0",
        }
        saved_env = {key: os.environ.get(key) for key in env_updates}
        out_dir = os.path.join(data_root, "results")
        backend = (["--serve-pid", str(os.getpid()), "--serve-log", server.log_path]
                   if server is not None else ["--snapshot-tag", self.SNAPSHOT])
        try:
            os.environ.update(env_updates)
            for name, value in patched.items():
                setattr(reqbench, name, value)
            sys.argv = ["reqbench.py"] + backend + [
                "--snapshot-name", self.SNAPSHOT,
                "--url", "http://fixture/medium.html",
                "--arms", "noop,cdp-fast",
                "--reps", "2",
                "--warmup", "1",
                "--seed", str(self.SEED),
                "--image", "localhost/chromium-bench-req",
                "--image-id", "sha256:" + "b" * 64,
                "--network-mode", "rootless",
                "--cpu", "2",
                "--memory-mib", "1024",
                "--fcvm", fcvm,
                "--data-root", data_root,
                "--out-dir", out_dir,
                "--run-id", "3" * 32,
            ]
            try:
                with redirect_stdout(io.StringIO()):
                    outcome = reqbench.main()
            except reqbench.HarnessInterrupted as interrupted:
                outcome = interrupted
        finally:
            for name in patched:
                if name in saved:
                    setattr(reqbench, name, saved[name])
                else:
                    delattr(reqbench, name)
            sys.argv = saved_argv
            for signum, handler in saved_signals.items():
                signal.signal(signum, handler)
            for key, value in saved_env.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
        with open(os.path.join(out_dir, "reqbench.jsonl")) as source:
            rows = [json.loads(line) for line in source]
        self.assertEqual([row.get("kind") for row in rows[:1]], ["meta"])
        self.assertEqual([(row["arm"], row["rep"]) for row in rows[1:]], calls)
        return outcome, rows[1:]

    def test_each_window_ends_after_the_work_its_clone_left_the_server(self):
        """RED BEFORE THE FIX (defe392e): a request's window ended at its
        teardown, and the server work its clone left (working-set
        publication on the detached fcvm-ws-write thread) fell into the next
        request's window, or for the last request into a final sample that
        only waited for the counter to stop rising for 200 ms. Each window
        now ends after the server's acknowledgement, holds the 20 ms the
        server did during the request and the 30 ms after it, and ends at
        the sample that starts the next."""
        with tempfile.TemporaryDirectory() as d:
            server = self.FakeServer(os.path.join(d, "serve.log"))
            outcome, rows = self._drive_main(d, server)
        self.assertEqual(outcome, 0)
        self.assertEqual([(row["arm"], row["rep"]) for row in rows], self.expected_schedule())
        self.assertEqual(rows[0]["serve_cpu_before"]["ms"], 100.0)
        for index, row in enumerate(rows):
            with self.subTest(request=index):
                ack = row.get("serve_ack")
                self.assertIsInstance(ack, dict, f"request {index} has no acknowledgement: {row}")
                self.assertIs(ack["acknowledged"], True, ack)
                self.assertEqual(
                    row["serve_cpu_after"]["ms"] - row["serve_cpu_before"]["ms"], 50.0,
                    "the window left out the work the server did for this clone "
                    "after its teardown")
                self.assertEqual((ack["vm_id"], ack["worker"]), (f"vm-{index}", "merged"))
        for earlier, later in zip(rows, rows[1:]):
            self.assertEqual(earlier["serve_cpu_after"], later["serve_cpu_before"],
                             "the windows do not tile the run")
        measured = [row for row in rows if row["arm"] == "cdp-fast" and not row["warmup"]]
        got = reqanalyze.memory_server_average(rows, measured, 10.0)
        self.assertEqual((got["available"], got["mean_ms"]), (True, 50.0), got)

    def test_a_missing_acknowledgement_fails_closed_without_stalling_the_run(self):
        """A clone whose publication is never logged ends its window at the
        timeout with the reason. Every later request records that an earlier
        one was not acknowledged without waiting again, and the analyzer
        names the first."""
        with tempfile.TemporaryDirectory() as d:
            server = self.FakeServer(os.path.join(d, "serve.log"), publish=False)
            outcome, rows = self._drive_main(
                d, server, extra_patches={"SERVE_ACK_TIMEOUT_S": 0.05})
        self.assertEqual(outcome, 0)
        first = rows[0]["serve_ack"]
        self.assertIs(first["acknowledged"], False)
        self.assertEqual(first["reason"], "timed out after 0.05 s waiting for fcvm-ws-write "
                                          "to publish vm-0's working set")
        self.assertGreaterEqual(first["wait_ms"], 50.0)
        for row in rows[1:]:
            ack = row["serve_ack"]
            self.assertIs(ack["acknowledged"], False)
            self.assertEqual(ack["reason"],
                             f"an earlier request was not acknowledged: {first['reason']}")
            self.assertLess(ack["wait_ms"], 50.0, "a later request waited for its own timeout")
        measured = [row for row in rows if row["arm"] == "cdp-fast" and not row["warmup"]]
        got = reqanalyze.memory_server_average(rows, measured, 10.0)
        self.assertFalse(got["available"])
        self.assertEqual(got["reason"],
                         f"request {rows[0]['arm']}:0 was not acknowledged by the memory "
                         f"server: {first['reason']}")

    def test_a_signal_during_the_last_wait_propagates_after_the_record(self):
        """RED BEFORE THE FIX (defe392e): a pending INT or TERM was checked
        only at the top of the loop, so one that arrived during the last
        request's server wait, or after that request's own check, ended the
        loop and main() returned 0, and the run counted as complete. The
        last record is written and HarnessInterrupted then propagates."""
        def signal_on_the_last_request(count):
            if count == len(self.expected_schedule()):
                reqbench._pending_harness_signal = signal.SIGTERM

        def signal_while_the_last_request_waits(server):
            if server.served == len(self.expected_schedule()):
                reqbench._pending_harness_signal = signal.SIGTERM
        with self.subTest("file-backed: a signal after the last request's own check"), \
                tempfile.TemporaryDirectory() as d:
            outcome, rows = self._drive_main(d, on_request=signal_on_the_last_request)
            self.assertIsInstance(outcome, reqbench.HarnessInterrupted,
                                  f"a cancelled run returned {outcome!r}")
            self.assertEqual([(row["arm"], row["rep"]) for row in rows], self.expected_schedule())
        with self.subTest("UFFD: a signal during the last acknowledgement wait"), \
                tempfile.TemporaryDirectory() as d:
            server = self.FakeServer(os.path.join(d, "serve.log"),
                                     on_poll=signal_while_the_last_request_waits)
            outcome, rows = self._drive_main(d, server)
            self.assertIsInstance(outcome, reqbench.HarnessInterrupted,
                                  f"a cancelled run returned {outcome!r}")
            self.assertEqual([(row["arm"], row["rep"]) for row in rows], self.expected_schedule())
            self.assertEqual(rows[-1]["serve_ack"]["reason"], "interrupted")
            self.assertIs(rows[-2]["serve_ack"]["acknowledged"], True)

    def test_a_serve_log_that_cannot_acknowledge_is_refused_or_disabled(self):
        def write(path, *lines):
            with open(path, "w") as log:
                log.write("".join(line + "\n" for line in lines))

        def ready(pid, prefetch=True):
            return json.dumps({"status": "serving", "serve_pid": pid, "prefetch": prefetch})
        with tempfile.TemporaryDirectory() as d:
            log = os.path.join(d, "serve.log")
            with self.subTest("another serve's log"):
                write(log, ready(os.getpid() + 1))
                with self.assertRaisesRegex(RuntimeError, "names serve PID"):
                    reqbench.ServeWindows(os.getpid(), log)
            with self.subTest("no ready record"):
                write(log, "Serving snapshot: x")
                saved = reqbench.SERVE_READY_TIMEOUT_S
                reqbench.SERVE_READY_TIMEOUT_S = 0.05
                try:
                    with self.assertRaisesRegex(RuntimeError, "no serve ready record"):
                        reqbench.ServeWindows(os.getpid(), log)
                finally:
                    reqbench.SERVE_READY_TIMEOUT_S = saved
            with self.subTest("prefetch on, but the server publishes nothing"):
                write(log,
                      "2026-10-08T00:00:00.000000Z  WARN uffd: working-set persistence is "
                      "unavailable; loaded hints remain usable snapshot=x",
                      ready(os.getpid()))
                windows = reqbench.ServeWindows(os.getpid(), log)
                try:
                    ack = windows.close()
                finally:
                    windows.log.close()
                self.assertIs(ack["acknowledged"], False)
                self.assertIn("working-set persistence is unavailable", ack["reason"])
                self.assertLess(ack["wait_ms"], 1000.0, "a disabled window waited")


class ServeAcknowledgementSourcePin(unittest.TestCase):
    """The acknowledgement reads fcvm's log text, which carries no field
    contract, so a rename in fcvm must fail here before a run withholds the
    server figure.

    Each message reqbench.py matches must be the literal message of an info,
    warn or error event on the uffd target (debug and trace are not logged
    at the serve's uffd=info), with a Display-formatted vm_id where the
    parser reads one. The server's named threads must be exactly the
    detached ones the acknowledgement waits for plus fcvm-ws-write, every
    thread it spawns outside tests must be named, and reqbench.sh must run
    the serve at uffd=info.
    """

    REPO = os.path.dirname(os.path.dirname(HERE))
    LEVELS = ("trace", "debug", "info", "warn", "error")

    def source(self, rel):
        """A src file up to its test module."""
        with open(os.path.join(self.REPO, rel)) as source:
            text = source.read()
        found = re.search(r"#\[cfg\(test\)\]\s*mod tests\s*\{", text)
        return text[:found.start()] if found else text

    @classmethod
    def events(cls, text):
        """(level, body) of every tracing event macro call in text."""
        events = []
        for found in re.finditer(r"\b(" + "|".join(cls.LEVELS) + r")!\(", text):
            depth, index, in_string = 0, found.end() - 1, False
            while True:
                char = text[index]
                if in_string:
                    if char == "\\":
                        index += 1
                    elif char == '"':
                        in_string = False
                elif char == '"':
                    in_string = True
                elif char == "(":
                    depth += 1
                elif char == ")":
                    depth -= 1
                    if depth == 0:
                        break
                index += 1
            events.append((found.group(1), text[found.end():index]))
        return events

    def test_serve_acknowledgement_reads_messages_the_fcvm_source_prints(self):
        events = [event for rel in ("src/uffd/server.rs", "src/uffd/working_set.rs",
                                    "src/uffd/warmup.rs")
                  for event in self.events(self.source(rel))]
        read = ([("new VM connection", True), ("VM disconnected", True),
                 ("page fault handler started", True)]
                + [(message, True) for _outcome, message in reqbench.SERVE_WORKER_OUTCOMES]
                + [(message, False) for message in reqbench.SERVE_PERSISTENCE_DISABLED])
        for message, carries_vm_id in read:
            with self.subTest(message):
                matching = [(level, body) for level, body in events if f'"{message}' in body]
                self.assertTrue(matching, f"no fcvm event logs {message!r}")
                for level, body in matching:
                    self.assertIn(level, ("info", "warn", "error"),
                                  f"{message!r} is logged at {level}, below the serve's uffd=info")
                    self.assertIn('target: "uffd"', body, message)
                    if carries_vm_id:
                        self.assertRegex(body, r"\bvm_id = %", message)

    def test_the_server_threads_are_the_ones_the_acknowledgement_knows(self):
        uffd = os.path.join(self.REPO, "src", "uffd")
        text = "".join(self.source(os.path.join("src", "uffd", name))
                       for name in sorted(os.listdir(uffd)) if name.endswith(".rs"))
        builders = len(re.findall(r"thread::Builder::new\(\)", text))
        names = re.findall(r'thread::Builder::new\(\)\s*\.name\(\s*"([^"]+)"', text)
        # The replay workers and the fault workers are the numbered families. Both are joined
        # before their clone's task returns (ReplayWorkers when replay ends, FaultWorkers when
        # the clone's state is dropped), so they are per-clone work, not detached threads.
        numbered = re.findall(
            r'thread::Builder::new\(\)\s*\.name\(\s*format!\("(fcvm-replay-|fcvm-fault-)\{index\}"\)', text)
        self.assertEqual(sorted(numbered), ["fcvm-fault-", "fcvm-replay-"],
                         "the replay and fault workers are named fcvm-replay-<index>, fcvm-fault-<index>")
        server = self.source("src/uffd/server.rs")
        most = int(re.search(r"pub const MAX: usize = (\d+);", server).group(1))
        self.assertLessEqual(len(f"fcvm-replay-{most - 1}"), 15, "/proc comm truncates the last replay worker")
        most = int(re.search(r"const MAX_FAULT_WORKERS: usize = (\d+);", server).group(1))
        self.assertLessEqual(len(f"fcvm-fault-{most - 1}"), 15, "/proc comm truncates the last fault worker")
        self.assertEqual(len(names) + len(numbered), builders,
                         "a server thread is spawned without a literal name")
        self.assertNotRegex(text, r"thread::spawn\(",
                            "an unnamed server thread would carry its parent's name")
        # `snapshot run --memory-from` starts these for its one VM and joins them before the
        # server's task returns. A `snapshot serve` starts none.
        arriving = {"fcvm-mem-fault", "fcvm-mem-copy"}
        # `snapshot run --memory-base` starts these for its one VM, and a `snapshot serve` starts none.
        # fcvm-zeros and fcvm-give are joined before the server's task returns, and fcvm-list by the
        # task that puts its pages of zeros in.
        on_a_base = {"fcvm-list", "fcvm-give", "fcvm-zeros"}
        # fcvm-hand-over is joined when its clone's state is dropped, as the fault workers are.
        # fcvm-stalls lives as long as the serve and does no clone's work: it reads what the
        # other threads are in.
        self.assertEqual(set(names),
                         reqbench.SERVE_DETACHED_THREADS
                         | {"fcvm-ws-write", "fcvm-hand-over", "fcvm-stalls"} | arriving
                         | on_a_base)
        for name in names:
            self.assertLessEqual(len(name), 15, f"/proc comm truncates {name!r}")
        ready = self.source("src/commands/snapshot.rs").split("fn serve_ready_record(", 1)[1]
        ready = ready.split("\n}\n", 1)[0]
        for field in ('"status": "serving"', '"serve_pid": serve_pid', '"prefetch": prefetch'):
            self.assertIn(field, ready)
        with open(os.path.join(HERE, "reqbench.sh")) as source:
            shell = source.read()
        self.assertIn('SERVE_RUST_LOG="warn,uffd=info"', shell)
        self.assertIn('$SUDO env RUST_LOG="$SERVE_RUST_LOG" "$FCVM" snapshot serve', shell)


class ProcStateReadOnce(unittest.TestCase):
    """A decision about a process reads its /proc state once.

    `reqbench.proc_stat_fields(pid)` returns None once the pid is gone, so an
    expression that reads it twice, `f(pid) is None or f(pid)[0] in (...)`, can
    see a live process on the first read and None on the second when the process
    is reaped in between. On main 4494a9c4 (CI run 34800602976)
    TeardownProbeGuards.test_a_survivor_blocks_the_reap_and_is_killed raised
    `TypeError: 'NoneType' object is not subscriptable` from exactly that shape.

    RED BEFORE THE FIX: with the three call sites restored, the scan listed
    `test_reqbench.py:<line> proc_stat_fields` three times != [], for
    ExecArmTimeout's leak list and TeardownProbeGuards' wait loop and survivor list.
    """

    READERS = frozenset({"proc_stat_fields", "proc_state", "read_process_stat", "proc_comm"})

    @classmethod
    def repeated_reads(cls, source, filename):
        """`<file>:<line> <reader>` for each expression that reads one process twice."""
        import ast
        import collections

        def read_target(call):
            func = call.func
            name = getattr(func, "attr", None) or getattr(func, "id", None)
            if name not in cls.READERS:
                return None
            if call.args:
                return name, ast.dump(call.args[0])
            for keyword in call.keywords:
                if keyword.arg == "pid":
                    return name, ast.dump(keyword.value)
            return None

        found = set()
        for node in ast.walk(ast.parse(source, filename=filename)):
            if not isinstance(node, (ast.BoolOp, ast.IfExp, ast.Compare,
                                     ast.ListComp, ast.GeneratorExp,
                                     ast.SetComp, ast.DictComp)):
                continue
            reads = collections.defaultdict(list)
            for call in ast.walk(node):
                if isinstance(call, ast.Call):
                    target = read_target(call)
                    if target is not None:
                        reads[target].append(call.lineno)
            for (name, _pid), lines in reads.items():
                if len(lines) > 1:
                    found.add(f"{os.path.basename(filename)}:{min(lines)} {name}")
        return sorted(found)

    def test_no_expression_reads_one_process_twice(self):
        import glob

        found = []
        for path in sorted(glob.glob(os.path.join(HERE, "*.py"))):
            with open(path) as handle:
                found += self.repeated_reads(handle.read(), path)
        self.assertEqual(
            found, [],
            "read the process state once and decide from that one value",
        )

    def test_a_pid_passed_by_keyword_is_the_same_process(self):
        """Greptile on #933: a reader called with `pid=` escaped the scan.

        RED BEFORE THE FIX: `[] != ['snippet.py:2 proc_stat_fields']`, because
        the scan keyed each read on its first positional argument only.
        """
        source = (
            "alive = [k for k in kids\n"
            "         if reqbench.proc_stat_fields(pid=k) is not None\n"
            "         and reqbench.proc_stat_fields(k)[0] not in ('Z', 'X', 'x')]\n"
        )
        self.assertEqual(
            self.repeated_reads(source, "snippet.py"),
            ["snippet.py:2 proc_stat_fields"],
            "a pid passed by keyword reads the same process as a positional one",
        )


class TeardownProbeGuards(unittest.TestCase):
    """The probe imported `reap_disk` but not the RULE that governs it.

    `reqbench.py`'s `teardown_fast` refuses to reap the state file and data dir of
    a VM whose Firecracker is still running, SIGKILLs the survivors and aborts.
    The probe computed the identical per-child evidence (`poll_gone` returns None
    for a child still alive at 30 s), printed it as TIMEOUT, discarded it, and
    reaped anyway — then returned 0.
    """

    def test_a_survivor_blocks_the_reap_and_is_killed(self):
        """RED BEFORE THE FIX: the `finally` inspected only fcvm (`if proc.poll()
        is None:` — already -9 by then, so the branch never ran) and called
        `reap_disk` unconditionally at the end. Both artifacts were deleted, the
        survivor stayed in /proc, and main() returned 0."""
        import teardown_probe

        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm-11111111111111111111111111111111.json")
            data = reqbench.vm_disk_dir(d, "vm-11111111111111111111111111111111")
            with open(state, "w") as f:
                json.dump({"vm_id": "vm-11111111111111111111111111111111"}, f)
            os.makedirs(data)
            p = subprocess.Popen(["bash", "-c", "sleep 300 & wait"])
            kids = wait_for_child(p.pid)
            try:
                named = {f"{reqbench.proc_comm(k)}:{k}": k for k in kids}
                row = {"rep": 0, "gone_ms": {n: None for n in named}}
                leaked = teardown_probe.reap_rep(row, named, state, data, None)
                self.assertTrue(leaked)
                self.assertTrue(os.path.exists(state),
                                "the state file is the only record this VM is ours")
                self.assertTrue(os.path.isdir(data),
                                "the data dir holds a reflink of the golden rootfs")
                self.assertTrue(row["disk_reap_skipped"])
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    if not any(process_running(k) for k in kids):
                        break
                    time.sleep(0.01)
                alive = [k for k in kids if process_running(k)]
                self.assertEqual(alive, [], "a survivor must be SIGKILLed, not left")
            finally:
                kill_tree(p)

    def test_a_failed_directory_reap_reports_the_rep(self):
        """RED BEFORE THE FIX (PRRT_kwDOQSXJos69JijN): reap_rep printed each of
        reap_disk's `disk_errors` and returned False, so a VM whose disk or runtime
        directory could not be removed left the probe exiting 0."""
        import teardown_probe

        def failing_reap(row, *_a, **_k):
            row.setdefault("disk_errors", []).append("runtime dir: Permission denied")
            return []

        row = {"rep": 0, "gone_ms": {"firecracker:1": 12.0}}
        with _subreaper_mock.patch.object(teardown_probe, "reap_disk", failing_reap):
            leaked = teardown_probe.reap_rep(row, {"firecracker:1": 1}, "s", "/d/vm-disks/b/vm", "/r")
        self.assertTrue(leaked)

    def test_a_clean_rep_is_still_reaped(self):
        import teardown_probe

        with tempfile.TemporaryDirectory() as d:
            state = os.path.join(d, "vm-11111111111111111111111111111111.json")
            data = reqbench.vm_disk_dir(d, "vm-11111111111111111111111111111111")
            with open(state, "w") as f:
                json.dump({"vm_id": "vm-11111111111111111111111111111111"}, f)
            os.makedirs(data)
            row = {"rep": 0, "gone_ms": {"firecracker:1": 12.0}}
            leaked = teardown_probe.reap_rep(row, {"firecracker:1": 1}, state, data, None)
            self.assertFalse(leaked)
            self.assertFalse(os.path.exists(state))
            self.assertFalse(os.path.isdir(data))

    def test_summarize_reports_the_censoring_rate_not_only_the_survivors(self):
        """RED BEFORE THE FIX: `n=` was `len(vs2)` — the observed exits only — and
        the timeout count and the denominator were never printed. Worse, there was
        no `else`, so a child that TIMED OUT in EVERY rep printed NOTHING AT ALL:
        the straggler the probe exists to find is the one that vanished from its
        own summary."""
        import teardown_probe

        rows = [
            {"rep": 0, "gone_ms": {"firecracker:1": 12.0, "pasta:2": None}},
            {"rep": 1, "gone_ms": {"firecracker:3": 14.0, "pasta:4": None}},
            {"rep": 2, "gone_ms": {}, "error": "no state file within 120.0s"},
        ]
        buf = io.StringIO()
        with redirect_stdout(buf):
            censored = teardown_probe.summarize(rows)
        text = buf.getvalue()
        self.assertIn("n=2/2", text)                 # firecracker: both observed
        self.assertIn("censored=2", text)            # pasta: both timed out
        self.assertIn("pasta", text, "an all-timeout child must still get a row")
        self.assertIn("NO EXIT OBSERVED", text)
        self.assertIn("reps attempted=3", text)
        self.assertIn("errored=1", text)
        self.assertNotEqual(censored, 0, "a TIMEOUT is a leak, not a missing sample")

    def test_an_exception_mid_rep_does_not_lose_every_other_row(self):
        """RED BEFORE THE FIX: `wait_port` raising TimeoutError (or
        `clone_cdp_endpoint` raising RuntimeError) left main() through a bare
        try/finally, so `json.dump(rows, f)` never ran and reps 0..i-1 were lost.
        reqbench.py's main() deliberately does the opposite."""
        import teardown_probe

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            os.makedirs(reqbench.vm_disk_dir(d, "vm-22222222222222222222222222222222"))
            stub = os.path.join(d, "fcvm-stub")
            with open(stub, "w") as f:
                f.write(
                    "#!/bin/bash\n"
                    + f'if [ "$1" = paths ]; then printf \'{{"state_dir": "%s", "data_dir": "%s"}}\\n\' '
                    + f'{state_dir} {d}; exit 0; fi\n'
                    + state_fixture.SH_STATE_PATH +
                    f'cat > "$(fixture_state_path {state_dir} vm-$$)" <<EOF\n'
                    '{"vm_id": "vm-22222222222222222222222222222222", "pid": $$, '
                    '"config": {"network": {"loopback_ip": "127.0.0.1"}}}\n'
                    "EOF\n"
                    "exec sleep 600\n"
                )
            os.chmod(stub, 0o755)
            out_json = os.path.join(d, "probe.json")
            real = teardown_probe.wait_port

            def boom(*_a, **_k):
                raise TimeoutError("CDP port never answered")

            teardown_probe.wait_port = boom
            argv = sys.argv
            sys.argv = ["teardown_probe.py", "--serve-pid", "1", "--n", "2",
                        "--fcvm", stub, "--data-root", d, "--out", out_json,
                        "--state-timeout", "5"]
            try:
                buf = io.StringIO()
                with redirect_stdout(buf):
                    teardown_probe.main()
            finally:
                teardown_probe.wait_port = real
                sys.argv = argv
            self.assertTrue(os.path.exists(out_json), "no artifact was written at all")
            with open(out_json) as f:
                rows = json.load(f)
            self.assertEqual(len(rows), 2, f"reps were lost: {rows}")
            self.assertTrue(all("error" in r for r in rows), rows)


class BackendIsExplicit(unittest.TestCase):
    """A run must name exactly one memory backend.

    RED BEFORE THE FIX: with neither flag, `clone_backend_args` returned
    `["--pid", "0"]` and the meta record still said `"backend": "uffd"`; with
    both, the tag silently won while the metadata was decided by the same
    expression. Two different backends with different per-request costs, mixed
    without saying so — AGENTS.md defect 1.
    """

    def _main(self, extra):
        argv = sys.argv
        sys.argv = ["reqbench.py", "--url", "http://x/", "--out-dir", "/tmp"] + extra
        try:
            with self.assertRaises(SystemExit) as cm:
                with redirect_stdout(io.StringIO()):
                    reqbench.main()
            return cm.exception.code
        finally:
            sys.argv = argv

    def test_neither_backend_is_rejected(self):
        self.assertEqual(self._main([]), 2)

    def test_both_backends_are_rejected(self):
        self.assertEqual(self._main(["--serve-pid", "7", "--snapshot-tag", "t"]), 2)


class ReqbenchShell(unittest.TestCase):
    """`reqbench.sh` drives the run; three defects live in it.

    Driven with stubs on PATH so no VM, no sudo and no podman are involved.
    """

    SH = os.path.join(HERE, "reqbench.sh")
    RUN_ID = "0" * 32

    def _env(self, d, **extra):
        binx = os.path.join(d, "bin")
        os.makedirs(binx, exist_ok=True)
        fcvm = os.path.join(d, "fcvm")
        fc_agent = os.path.join(d, "fc-agent")
        self._write(fcvm, "#!/bin/bash\nexit 0\n")
        self._write(fc_agent, "#!/bin/bash\nexit 0\n")
        env = dict(os.environ)
        env.update(
            PATH=binx + os.pathsep + env["PATH"],
            RESULTS=os.path.join(d, "results"),
            FCVM_FAKE_STATE_DIR=os.path.join(d, "state"),
            ALLOW_BUSY="1",
            RUNID=self.RUN_ID,
            FCVM=fcvm,
            FC_AGENT=fc_agent,
        )
        env.update(extra)
        state_fixture.make_store(env["FCVM_FAKE_STATE_DIR"])
        return env, binx

    def _write(self, path, body):
        # A fake fcvm answers `fcvm paths --json` with the store _env made beside it
        # (<dir>/state), as the harness asks the binary for its state directory before
        # anything else. The answer is written into the stub, so a sudo stand-in that
        # resets the environment does not lose it.
        shebang = "#!/bin/bash\n"
        if (os.path.basename(path) == "fcvm" and body.startswith(shebang)
                and "= paths ]" not in body):
            state = os.path.join(os.path.dirname(path), "state")
            body = shebang + state_fixture.sh_fcvm_paths(state) + body[len(shebang):]
        with open(path, "w") as f:
            f.write(body)
        os.chmod(path, 0o755)

    def _read_if_exists(self, path, default=""):
        if not os.path.exists(path):
            return default
        with open(path) as f:
            return f.read()

    def _write_fake_fcvm(self, d):
        fcvm = os.path.join(d, "fcvm")
        self._write(fcvm, "#!/bin/bash\nexit 0\n")
        self._write(os.path.join(d, "fc-agent"), "#!/bin/bash\nexit 0\n")
        return fcvm

    def test_concurrent_identical_runtime_install_is_atomic(self):
        """Two stagers publish one verified bundle and leave no temp tree.

        The cp shim is a barrier at the last copied input. Both invocations have
        therefore completed their private staging directories before either can
        acquire the install lock; this exercises the existing-bundle side of the
        race deterministically rather than relying on scheduler timing.
        """
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d)
            barrier = os.path.join(d, "copy-barrier")
            os.makedirs(barrier)
            self._write(os.path.join(binx, "cp"), r'''#!/bin/bash
destination="${!#}"
case "$destination" in
  */.stage.*/fcvm)
    touch "$COPY_BARRIER/$$"
    deadline=$((SECONDS + 10))
    while [ "$(find "$COPY_BARRIER" -maxdepth 1 -type f | wc -l)" -lt 2 ]; do
      [ "$SECONDS" -lt "$deadline" ] || exit 90
      sleep 0.01
    done
    ;;
esac
exec /usr/bin/cp "$@"
''')
            env.update(FCVM=self._write_fake_fcvm(d), COPY_BARRIER=barrier)
            first_env = dict(env, TAG="stage-race-a")
            second_env = dict(env, TAG="stage-race-b")
            first = subprocess.Popen(
                [self.SH, "not-a-command"], env=first_env,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            second = subprocess.Popen(
                [self.SH, "not-a-command"], env=second_env,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            )
            try:
                first_out, first_err = first.communicate(timeout=30)
                second_out, second_err = second.communicate(timeout=30)
            finally:
                for process in (first, second):
                    if process.poll() is None:
                        process.kill()
                        process.wait(timeout=5)

            self.assertEqual(first.returncode, 2, first_out + first_err)
            self.assertEqual(second.returncode, 2, second_out + second_err)
            runtime = os.path.join(env["RESULTS"], "runtime")
            stage_dirs = [
                os.path.join(root, name)
                for root, dirs, _files in os.walk(runtime)
                for name in dirs
                if name.startswith(".stage.")
            ]
            self.assertEqual(stage_dirs, [], f"staging directories leaked: {stage_dirs}")
            bundles = [
                entry.path for entry in os.scandir(runtime)
                if entry.is_dir(follow_symlinks=False)
            ]
            self.assertEqual(len(bundles), 1, f"runtime entries: {os.listdir(runtime)}")
            verified = subprocess.run(
                ["sha256sum", "--check", "--status", "MANIFEST.sha256"],
                cwd=bundles[0], capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(verified.returncode, 0, verified.stderr)
            with open(os.path.join(bundles[0], "MANIFEST.sha256")) as f:
                manifest_names = [line.split()[-1] for line in f]
            self.assertIn("fc-agent", manifest_names)
            self.assertTrue(os.access(os.path.join(bundles[0], "fc-agent"), os.X_OK))

    def test_generated_run_id_survives_staged_reexec(self):
        """The outer shell generates the ID once and explicitly passes it in."""
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d)
            env.pop("RUNID")
            capture = os.path.join(d, "staged-env.txt")
            self._write(os.path.join(binx, "bash"), f'''#!/bin/bash
printf '%s\n%s\n' "$RUNID" "$REQBENCH_RUNTIME_BUNDLE" > {capture}
exec /bin/bash "$@"
''')
            env["FCVM"] = self._write_fake_fcvm(d)
            result = subprocess.run(
                [self.SH, "not-a-command"], env=env,
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(result.returncode, 2, result.stderr)
            run_id, bundle = self._read_if_exists(capture).splitlines()
            self.assertEqual(len(run_id), 32, run_id)
            self.assertTrue(all(c in "0123456789abcdef" for c in run_id), run_id)
            self.assertTrue(os.path.samefile(bundle, os.path.join(
                env["RESULTS"], "runtime", os.path.basename(bundle),
            )))

    def test_golden_delegates_the_cold_build_to_prepare(self):
        """golden's cold-boot guarantee now lives inside `podman prepare`.

        The previous flow exported FCVM_NO_SNAPSHOT=1 around a hand-rolled
        `podman run`, and a sudo env_reset once silently dropped the assignment,
        turning "cold boot" into a restore from a stale cached snapshot. prepare
        forces the cold build internally (src/commands/podman/mod.rs sets
        no_snapshot before any cache lookup), so the knob must be GONE from the
        invocation: its reappearance would mean someone reintroduced the
        env-sensitive dance this rework deleted. Run under an env_reset sudo to
        hold the original failure conditions in place.
        """
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, REQBENCH_STAGED="1")
            seen = os.path.join(d, "seen.txt")
            # Record the knob at the sudo boundary, BEFORE env -i wipes it: the
            # fake fcvm's own recording can only ever read <unset> behind the
            # reset, so it would keep this test green even if the harness
            # regressed to `FCVM_NO_SNAPSHOT=1 $SUDO ...`.
            self._write(os.path.join(binx, "sudo"),
                        f'#!/bin/bash\n'
                        f'echo "sudo-saw FCVM_NO_SNAPSHOT=${{FCVM_NO_SNAPSHOT:-<unset>}}" >> {seen}\n'
                        f'exec env -i PATH="$PATH" HOME="$HOME" "$@"\n')
            self._write(os.path.join(binx, "podman"), '''#!/bin/bash
# The golden records the browser build: `podman run ... --version`.
if [ "$1" = run ]; then echo "Chromium 151.0.0.0 fixture"; exit 0; fi
if [ "$1 $2" = "image inspect" ]; then
    echo '[{"Digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]'
    exit 0
fi
exit 1
''')
            fcvm = os.path.join(d, "fcvm")
            self._write(fcvm, f"""#!/bin/bash
if [ "$1 $2" = "podman prepare" ]; then
    echo "argv=$* FCVM_NO_SNAPSHOT=${{FCVM_NO_SNAPSHOT:-<unset>}}" >> {seen}
    exit 1  # stop before the provenance step; the invocation is the evidence
fi
exit 1
""")
            subprocess.run([self.SH, "golden"], env=dict(env, SUDO="sudo", FCVM=fcvm),
                           capture_output=True, text=True, timeout=120)
            got = self._read_if_exists(seen, "<no invocation>")
            self.assertNotEqual(
                got, "<no invocation>",
                "golden never invoked `fcvm podman prepare`, so this test observed nothing")
            self.assertIn("--tag cb-req-golden", got)
            self.assertIn("--force", got)
            self.assertIn("FCVM_NO_SNAPSHOT=<unset>", got,
                          f"the retired cold-boot env knob is back: {got}")
            self.assertIn("sudo-saw FCVM_NO_SNAPSHOT=<unset>", got,
                          f"the harness handed the retired knob to sudo: {got}")

    def test_golden_fails_when_prepare_fails(self):
        """A failed prepare is attributed immediately, not after a poll timeout."""
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, REQBENCH_STAGED="1")
            fcvm = os.path.join(d, "fcvm")
            self._write(fcvm, "#!/bin/bash\nexit 42\n")
            self._write(os.path.join(binx, "podman"), '''#!/bin/bash
# The golden records the browser build: `podman run ... --version`.
if [ "$1" = run ]; then echo "Chromium 151.0.0.0 fixture"; exit 0; fi
if [ "$1 $2" = "image inspect" ]; then
    echo '[{"Digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]'
    exit 0
fi
exit 1
''')
            result = subprocess.run(
                [self.SH, "golden"], env=dict(env, FCVM=fcvm),
                capture_output=True, text=True, timeout=10,
            )
            self.assertNotEqual(result.returncode, 0, result.stderr)
            self.assertIn("golden: PREPARE FAILED", result.stderr)

    def _built_id_path(self, data_root, image="localhost/chromium-bench-req"):
        # Same encoding as built_image_id_file: a hash of the full image name,
        # because character substitution collides (localhost/a_b:c and
        # localhost/a:b_c share one substituted name).
        key = hashlib.sha256(image.encode()).hexdigest()[:32]
        return os.path.join(
            data_root, "reqbench-locks", f"built-image-{key}.id",
        )

    def _golden_image_identity_fixture(self, d, snapshot_cache_key,
                                       built_image_id=None, env_extra=None):
        env, binx = self._env(d, DATA_ROOT=d)
        # The developer's shell must not decide what the golden bakes.
        env.pop("GUEST_ENV", None)
        env.pop("GUEST_THP", None)
        env.update(env_extra or {})
        if built_image_id is not None:
            os.makedirs(os.path.join(d, "reqbench-locks"), exist_ok=True)
            with open(self._built_id_path(d), "w") as f:
                f.write(built_image_id + "\n")
        argv = os.path.join(d, "fcvm-argv.log")
        digest = "a" * 64
        image_id = "b" * 64
        fcvm = os.path.join(d, "fcvm")
        # The prepare stub installs what the real one installs: the snapshot
        # generation directory with its config.json, under the tag's lock.
        self._write(fcvm, f'''#!/bin/bash
echo "$*" >> {argv}
case "$1 $2" in
  "podman prepare")
      mkdir -p "$DATA_ROOT/snapshots/$TAG"
      : > "$DATA_ROOT/snapshots/$TAG.lock"
      # Record --guest-thp the way fcvm's snapshot metadata does.
      thp=""; prev=""
      for arg in "$@"; do [ "$prev" = --guest-thp ] && thp="$arg"; prev="$arg"; done
      thp_field=""; [ -n "$thp" ] && thp_field=",\\"guest_thp\\":\\"$thp\\""
      cat > "$DATA_ROOT/snapshots/$TAG/config.json" <<EOF
{{"generation_id":"12345678-1234-4234-8234-123456789abc","created_at":"2026-08-09T00:00:00Z","vm_id":"vm-11111111111111111111111111111111","metadata":{{"image":"localhost/chromium-bench-req","image_disk_path":"/image-cache/{snapshot_cache_key}.storage-v2.img"$thp_field}}}}
EOF
      # Real prepare reports the generation it installed on stdout; the harness
      # binds its provenance record to exactly that generation.
      digest=$(sha256sum "$DATA_ROOT/snapshots/$TAG/config.json" | cut -d" " -f1)
      printf '{{"status":"prepared","generation_id":"%s","config_digest":"%s"}}\n' \
          "${{GENERATION_OVERRIDE:-12345678-1234-4234-8234-123456789abc}}" "$digest"
      ;;
esac
''')
        self._write(os.path.join(d, "fc-agent"), "#!/bin/bash\nexit 0\n")
        self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
# The golden records the browser build: `podman run ... --version`.
if [ "$1" = run ]; then echo "Chromium 151.0.0.0 fixture"; exit 0; fi
if [ "$1 $2" = "image inspect" ]; then
    echo '[{{"Digest":"sha256:{digest}","Id":"{image_id}"}}]'
    exit 0
fi
exit 1
''')
        result = subprocess.run(
            [self.SH, "golden"], env=dict(env, FCVM=fcvm),
            capture_output=True, text=True, timeout=60,
        )
        return result, self._read_if_exists(argv), digest, image_id

    def test_golden_launches_local_tag_and_commits_exact_content_identity(self):
        """fcvm needs the local tag to attach its content-addressed image disk."""
        with tempfile.TemporaryDirectory() as d:
            result, argv, digest, image_id = self._golden_image_identity_fixture(
                d, "a" * 64,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            prepare_line = next(
                line for line in argv.splitlines() if line.startswith("podman prepare ")
            )
            self.assertTrue(
                prepare_line.endswith(" localhost/chromium-bench-req"), prepare_line,
            )
            self.assertIn("--tag cb-req-golden", prepare_line)
            self.assertIn("--force", prepare_line)
            self.assertNotIn(image_id, prepare_line)
            with open(os.path.join(
                d, "snapshots", "cb-req-golden", "reqbench-provenance.json",
            )) as source:
                provenance = json.load(source)
            self.assertEqual(provenance["image"], "localhost/chromium-bench-req")
            self.assertEqual(provenance["image_id"], "sha256:" + image_id)
            self.assertEqual(provenance["image_digest"], "sha256:" + digest)
            self.assertEqual(provenance["image_cache_key"], digest)
            # The browser build the image's own `chromium --version` printed,
            # and the Firecracker pin at the staged source revision.
            self.assertEqual(provenance["browser_version"], "Chromium 151.0.0.0 fixture")
            pin = tomllib.loads(subprocess.run(
                ["git", "-C", REPO_ROOT, "show", "HEAD:rootfs-config.toml"],
                capture_output=True, text=True, check=True).stdout)["firecracker"]
            self.assertEqual(
                {k: provenance["firecracker"][k] for k in ("repo", "branch")},
                {"repo": pin["repo"], "branch": pin["branch"]})
            self.assertEqual(
                provenance["snapshot_generation_id"],
                "12345678-1234-4234-8234-123456789abc",
            )
            config_path = os.path.join(
                d, "snapshots", "cb-req-golden", "config.json",
            )
            with open(config_path, "rb") as source:
                self.assertEqual(
                    provenance["snapshot_config_sha256"],
                    hashlib.sha256(source.read()).hexdigest(),
                )

    def test_golden_rejects_a_generation_installed_by_someone_else(self):
        """Provenance must name the generation prepare reported, not the tag's.

        Any other fcvm command can replace the tag between prepare exiting and
        the provenance write. A replacement carrying the same image passes every
        content check, so without this binding the record would stamp another
        process's snapshot with this run's creator hashes and source revision.
        """
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, DATA_ROOT=d)
            fcvm = os.path.join(d, "fcvm")
            digest = "a" * 64
            image_id = "b" * 64
            self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
# The golden records the browser build: `podman run ... --version`.
if [ "$1" = run ]; then echo "Chromium 151.0.0.0 fixture"; exit 0; fi
if [ "$1 $2" = "image inspect" ]; then
    echo '[{{"Digest":"sha256:{digest}","Id":"{image_id}"}}]'
    exit 0
fi
exit 1
''')
            self._write(fcvm, '''#!/bin/bash
case "$1 $2" in
  "podman prepare")
      mkdir -p "$DATA_ROOT/snapshots/$TAG"
      : > "$DATA_ROOT/snapshots/$TAG.lock"
      cat > "$DATA_ROOT/snapshots/$TAG/config.json" <<'EOF'
{"generation_id":"12345678-1234-4234-8234-123456789abc","created_at":"2026-08-09T00:00:00Z","vm_id":"vm-11111111111111111111111111111111","metadata":{"image":"localhost/chromium-bench-req","image_disk_path":"/image-cache/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.storage-v2.img"}}
EOF
      digest=$(sha256sum "$DATA_ROOT/snapshots/$TAG/config.json" | cut -d" " -f1)
      # prepare installed one generation; the tag now holds a different one.
      printf '{"status":"prepared","generation_id":"%s","config_digest":"%s"}\n' \
          "99999999-9999-4999-8999-999999999999" "$digest"
      ;;
esac
''')
            self._write(os.path.join(d, "fc-agent"), "#!/bin/bash\nexit 0\n")
            result = subprocess.run(
                [self.SH, "golden"], env=dict(env, FCVM=fcvm),
                capture_output=True, text=True, timeout=60,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("is not the one prepare installed", result.stderr)

    def test_a_non_debug_log_level_is_refused_before_anything_runs(self):
        """Measuring at info drops the records every phase reads, silently.

        The lookalike values are the reviewer-caught false accepts: a substring
        test lets `notfcvm=debug` (a different target) and `fcvm=debugging` (an
        invalid level tracing ignores) through a gate whose whole job is
        refusing configurations that produce no fcvm debug records.
        """
        for bad in ("fcvm=info", "notfcvm=debug", "fcvm=debugging"):
            with self.subTest(fcvm_log=bad), tempfile.TemporaryDirectory() as d:
                env, _ = self._env(d, FCVM_LOG=bad)
                marker = os.path.join(d, "fcvm-was-invoked")
                fcvm = os.path.join(d, "fcvm")
                self._write(fcvm, f"#!/bin/bash\ntouch {marker}\n")
                result = subprocess.run(
                    [self.SH, "golden"], env=dict(env, FCVM=fcvm),
                    capture_output=True, text=True, timeout=30,
                )
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("must select fcvm=debug", result.stderr)
                self.assertFalse(
                    os.path.exists(marker),
                    "the harness ran fcvm before refusing the log level",
                )

    def test_log_directives_that_enable_fcvm_debug_are_accepted(self):
        """The exact-directive gate must not refuse values that DO work."""
        for good in ("fcvm=debug", "fcvm=trace", "warn,fcvm=debug", "fcvm=debug,hyper=warn",
                     "warn, fcvm=debug"):
            with self.subTest(fcvm_log=good), tempfile.TemporaryDirectory() as d:
                env, binx = self._env(d, FCVM_LOG=good, REQBENCH_STAGED="1")
                self._write(os.path.join(binx, "podman"), """#!/bin/bash
# The golden records the browser build: `podman run ... --version`.
if [ "$1" = run ]; then echo "Chromium 151.0.0.0 fixture"; exit 0; fi
if [ "$1 $2" = "image inspect" ]; then
    echo '[{"Digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Id":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]'
    exit 0
fi
exit 1
""")
                marker = os.path.join(d, "fcvm-was-invoked")
                fcvm = os.path.join(d, "fcvm")
                # An invoked fcvm is the proof the gate was passed; exiting
                # non-zero right after keeps the run short.
                self._write(fcvm, f"#!/bin/bash\ntouch {marker}\nexit 42\n")
                result = subprocess.run(
                    [self.SH, "golden"], env=dict(env, FCVM=fcvm),
                    capture_output=True, text=True, timeout=30,
                )
                self.assertNotIn("must select fcvm=debug", result.stderr)
                self.assertTrue(
                    os.path.exists(marker),
                    f"the gate refused a working directive: {result.stderr}",
                )

    def test_golden_rejects_a_tag_repointed_before_fcvm_resolved_it(self):
        """The snapshot disk key must match the harness's atomic image inspect."""
        with tempfile.TemporaryDirectory() as d:
            result, _argv, digest, _image_id = self._golden_image_identity_fixture(
                d, "c" * 64,
            )
            self.assertNotEqual(result.returncode, 0, result.stderr)
            self.assertIn("the image tag changed during golden creation", result.stderr)
            self.assertIn(digest, result.stderr)

    def test_build_records_the_image_id_it_published(self):
        """golden can only bind to the build's image if the build says which one.

        `make bench-chromium-request-golden` runs build and golden as separate
        reqbench.sh processes with the TAG lock released between them; a tag
        swap in that window makes golden snapshot the replacement while every
        check inside cmd_golden still passes, because those checks only prove
        cmd_golden's own observation is self-consistent.
        """
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, DATA_ROOT=d, REQBENCH_STAGED="1")
            image_id = "b" * 64
            # No `image inspect` branch: the ID must come from the build's
            # own --iidfile, so a regression back to inspecting the mutable
            # tag after the build fails here instead of passing silently.
            self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
case "$1" in
  build)
      prev=""
      for a in "$@"; do
          [ "$prev" = --iidfile ] && printf 'sha256:{image_id}' > "$a"
          prev="$a"
      done
      exit 0
      ;;
  inspect) echo '{{"Test":["CMD-SHELL","/opt/bench/health_state.sh"]}}'; exit 0 ;;
esac
exit 1
''')
            result = subprocess.run(
                [self.SH, "build"], env=env,
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            recorded = self._read_if_exists(self._built_id_path(d), "<missing>")
            self.assertEqual(recorded.strip(), "sha256:" + image_id)

    def test_golden_refuses_an_image_that_is_not_the_one_build_produced(self):
        """A build record that names a different image ID must stop the golden.

        cmd_golden's in-process checks close the inspect-to-prepare and
        prepare-to-provenance windows, but nothing binds golden's inspect to
        the image cmd_build published in its separate process.
        """
        with tempfile.TemporaryDirectory() as d:
            recorded = "sha256:" + "e" * 64
            result, argv, _digest, image_id = self._golden_image_identity_fixture(
                d, "a" * 64, built_image_id=recorded,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn(recorded, result.stderr)
            self.assertIn("sha256:" + image_id, result.stderr)
            self.assertNotIn(
                "podman prepare", argv,
                "golden snapshotted an image the build did not produce",
            )

    def test_golden_records_a_matching_build_id_in_provenance(self):
        """A matching record must pass and land in reqbench-provenance.json."""
        with tempfile.TemporaryDirectory() as d:
            recorded = "sha256:" + "b" * 64
            result, _argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64, built_image_id=recorded,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            with open(os.path.join(
                d, "snapshots", "cb-req-golden", "reqbench-provenance.json",
            )) as source:
                provenance = json.load(source)
            self.assertEqual(provenance["built_image_id"], recorded)

    def _golden_provenance(self, d):
        with open(os.path.join(
            d, "snapshots", "cb-req-golden", "reqbench-provenance.json",
        )) as source:
            return json.load(source)

    def test_golden_runs_the_pool_without_transparent_huge_pages(self):
        """The golden asks prepare for `--guest-thp never` unless GUEST_THP says
        otherwise, and records the mode its snapshot carries; an empty GUEST_THP
        passes no flag and records none."""
        with tempfile.TemporaryDirectory() as d:
            result, argv, _digest, _image_id = self._golden_image_identity_fixture(d, "a" * 64)
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            self.assertIn(" --guest-thp never ", argv)
            self.assertEqual(self._golden_provenance(d)["guest_thp"], "never")
        with tempfile.TemporaryDirectory() as d:
            result, argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64, env_extra={"GUEST_THP": ""},
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            self.assertNotIn("--guest-thp", argv)
            self.assertIsNone(self._golden_provenance(d)["guest_thp"])
        with tempfile.TemporaryDirectory() as d:
            result, _argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64, env_extra={"GUEST_THP": "sometimes"},
            )
            self.assertNotEqual(result.returncode, 0)

    def test_golden_forwards_guest_env_to_prepare_and_records_it(self):
        """GUEST_ENV=A=1,B=2 is one `--env` per entry on prepare, and the
        record names them as guest_env so the A/B's two goldens are told
        apart by their provenance rather than by their tag alone.

        Watched red 2026-08-28 at 13cb9543: `AssertionError: ' --env A=1
        --env B=2 ' not found in 'podman prepare --tag cb-req-golden --force
        --name cb-req-g-... localhost/chromium-bench-req'`.
        """
        with tempfile.TemporaryDirectory() as d:
            result, argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64, env_extra={"GUEST_ENV": "A=1,B=2"},
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            prepare_line = next(
                line for line in argv.splitlines() if line.startswith("podman prepare ")
            )
            self.assertIn(" --env A=1 --env B=2 ", prepare_line)
            self.assertEqual(self._golden_provenance(d)["guest_env"], ["A=1", "B=2"])

    def test_golden_without_guest_env_passes_no_env_and_records_an_empty_list(self):
        """Watched red 2026-08-28 at 13cb9543: `KeyError: 'guest_env'`; a
        golden made without the knob carried no field a reader could compare
        against the A/B arm's."""
        with tempfile.TemporaryDirectory() as d:
            result, argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            prepare_line = next(
                line for line in argv.splitlines() if line.startswith("podman prepare ")
            )
            self.assertNotIn("--env", prepare_line)
            self.assertEqual(self._golden_provenance(d)["guest_env"], [])

    def test_golden_refuses_a_guest_env_entry_that_is_not_key_value(self):
        """An entry without `KEY=` would reach fcvm as `--env notakv` and be
        baked into the snapshot as whatever fcvm makes of it; the golden
        refuses before prepare runs, naming the entry.

        Watched red 2026-08-28 at 13cb9543: `AssertionError: 0 == 0 : golden
        accepted GUEST_ENV=A=1,notakv`.
        """
        with tempfile.TemporaryDirectory() as d:
            result, argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64, env_extra={"GUEST_ENV": "A=1,notakv"},
            )
            self.assertNotEqual(result.returncode, 0,
                                "golden accepted GUEST_ENV=A=1,notakv")
            self.assertNotIn("podman prepare", argv,
                             "prepare ran before the entry was checked")
            self.assertIn("notakv", result.stderr, "the refusal does not name the entry")
            self.assertFalse(os.path.exists(os.path.join(
                d, "snapshots", "cb-req-golden", "reqbench-provenance.json",
            )), "a refused golden still wrote provenance")

    def test_golden_consumes_the_build_record(self):
        """The record is one build-to-golden handshake, not a standing fact.

        Left in place, a later golden with no build of its own would inherit
        it: either attesting a stale built_image_id in provenance or rejecting
        a legitimately retagged pre-existing image.
        """
        with tempfile.TemporaryDirectory() as d:
            recorded = "sha256:" + "b" * 64
            result, _argv, _digest, _image_id = self._golden_image_identity_fixture(
                d, "a" * 64, built_image_id=recorded,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            self.assertFalse(
                os.path.exists(self._built_id_path(d)),
                "the build record must be consumed by the golden that read it",
            )

    def test_build_record_paths_do_not_collide_across_image_names(self):
        """Substitution encodings collide (localhost/a_b:c vs localhost/a:b_c);
        the record key must be injective, and the shell and the test helper
        must agree on it byte for byte.
        """
        colliders = ("localhost/a_b:c", "localhost/a:b_c")
        with tempfile.TemporaryDirectory() as d:
            paths = [self._built_id_path(d, image) for image in colliders]
            self.assertNotEqual(
                paths[0], paths[1],
                "two distinct image names share one build-record file",
            )
            for image in colliders:
                shell = subprocess.run(
                    ["bash", "-c",
                     'export REQBENCH_STAGED=1 IMAGE="$1" DATA_ROOT="$2"; '
                     'source "$3" >/dev/null 2>&1; built_image_id_file',
                     "-", image, d, os.path.join(HERE, "reqbench.sh")],
                    capture_output=True, text=True,
                )
                self.assertEqual(
                    shell.stdout.strip(), self._built_id_path(d, image),
                    f"shell and test helper disagree on the record path for {image}",
                )

    def test_build_refuses_a_render_py_that_diverged_from_the_sealed_bundle(self):
        """The exec arm runs the image's render.py, the cdp arm the bundle's.

        cmd_build COPYs render.py from the live repository while the bundle
        sealed its own copy at process start, and the staging guard only
        compares git HEAD, which cannot see an uncommitted edit. Diverged
        bytes must be refused before the image build runs.
        """
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, DATA_ROOT=d)
            srcrepo = os.path.join(d, "srcrepo")
            bench_dir = os.path.join(srcrepo, "bench", "chromium")
            os.makedirs(bench_dir)
            for name in ("cdpdrive.py", "wddrive.py"):
                shutil.copyfile(
                    os.path.join(HERE, name), os.path.join(bench_dir, name),
                )
            with open(os.path.join(HERE, "render.py")) as f:
                render = f.read()
            with open(os.path.join(bench_dir, "render.py"), "w") as f:
                f.write(render + "\n# uncommitted edit made after staging\n")
            subprocess.run(
                ["git", "init", "-q", srcrepo],
                check=True, capture_output=True, text=True,
            )
            subprocess.run(
                ["git", "-C", srcrepo, "add", "-A"],
                check=True, capture_output=True, text=True,
            )
            subprocess.run(
                ["git", "-C", srcrepo, "-c", "user.name=t",
                 "-c", "user.email=t@example.com", "commit", "-qm", "seed"],
                check=True, capture_output=True, text=True,
            )
            built_marker = os.path.join(d, "podman-build-ran")
            self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
[ "$1" = build ] && touch {built_marker}
exit 0
''')
            result = subprocess.run(
                [self.SH, "build"], env=dict(env, REQBENCH_SOURCE_REPO=srcrepo),
                capture_output=True, text=True, timeout=120,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("render.py", result.stderr)
            self.assertFalse(
                os.path.exists(built_marker),
                "the image build ran against diverged render bytes",
            )

    def test_build_records_the_id_of_the_image_it_built_not_the_tags(self):
        """RED BEFORE THE FIX: cmd_build inspected $IMAGE only after podman
        build returned, so a retag in that window recorded the replacement's
        ID and the build-to-golden handshake then blessed the replacement.
        --iidfile captures the built image's ID as part of the build
        operation itself. The stub plays the retag: the build writes BUILT to
        its --iidfile while any later inspect of the tag answers SWAPPED."""
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, DATA_ROOT=d, REQBENCH_STAGED="1")
            built = "a" * 64
            swapped = "f" * 64
            self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
case "$1" in
  build)
      prev=""
      for a in "$@"; do
          [ "$prev" = --iidfile ] && printf 'sha256:{built}' > "$a"
          prev="$a"
      done
      exit 0
      ;;
  inspect) echo '{{"Test":["CMD-SHELL","/opt/bench/health_state.sh"]}}'; exit 0 ;;
  image)
      [ "$2" = inspect ] || exit 1
      echo {swapped}
      exit 0
      ;;
esac
exit 1
''')
            result = subprocess.run(
                [self.SH, "build"], env=env,
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            recorded = self._read_if_exists(
                self._built_id_path(d), "<missing>").strip()
            self.assertEqual(
                recorded, "sha256:" + built,
                "the handshake recorded an ID read from the mutable tag "
                "after the build returned",
            )

    def test_build_bakes_the_sealed_bytes_when_the_repo_mutates_mid_build(self):
        """RED BEFORE THE FIX: the cmp pre-check read the repository, then
        podman read the SAME mutable repository as its build context, so an
        edit landing between the check and podman's COPY still baked diverged
        bytes while the cdp arm ran the sealed copy. The build must read from
        an immutable staged context whose sealed sources come from the
        runtime bundle. The stub plays the mid-build editor: it appends to
        the repository's render.py first, then records the render bytes the
        build context actually holds."""
        with tempfile.TemporaryDirectory() as d:
            env, binx = self._env(d, DATA_ROOT=d)
            srcrepo = os.path.join(d, "srcrepo")
            bench_dir = os.path.join(srcrepo, "bench", "chromium")
            os.makedirs(os.path.join(bench_dir, "pages"))
            with open(os.path.join(bench_dir, "pages", "medium.html"), "w") as f:
                f.write("<html></html>\n")
            for name in ("render.py", "cdpdrive.py", "wddrive.py"):
                shutil.copyfile(
                    os.path.join(HERE, name), os.path.join(bench_dir, name),
                )
            with open(os.path.join(
                    srcrepo, "Containerfile.chromium-bench"), "w") as f:
                f.write("FROM scratch\nCOPY bench/chromium/render.py /opt/\n")
            subprocess.run(
                ["git", "init", "-q", srcrepo],
                check=True, capture_output=True, text=True,
            )
            subprocess.run(
                ["git", "-C", srcrepo, "add", "-A"],
                check=True, capture_output=True, text=True,
            )
            subprocess.run(
                ["git", "-C", srcrepo, "-c", "user.name=t",
                 "-c", "user.email=t@example.com", "commit", "-qm", "seed"],
                check=True, capture_output=True, text=True,
            )
            baked = os.path.join(d, "baked-render.py")
            self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
if [ "$1" = build ]; then
    # The mid-build edit: it lands after every pre-check has passed, exactly
    # when the real podman would be reading COPY sources from the context.
    echo "# edit landed while podman was reading the context" \
        >> {srcrepo}/bench/chromium/render.py
    prev=""; ctx=""; iid=""
    for a in "$@"; do
        [ "$prev" = --iidfile ] && iid="$a"
        prev="$a"; ctx="$a"
    done
    [ -z "$iid" ] || printf 'sha256:%s' "$(printf 'c%.0s' {{1..64}})" > "$iid"
    cp "$ctx/bench/chromium/render.py" {baked}
    exit 0
fi
[ "$1" = inspect ] && {{ echo '{{"Test":["CMD-SHELL","/opt/bench/health_state.sh"]}}'; exit 0; }}
[ "$1 $2" = "image inspect" ] && {{ echo {"b" * 64}; exit 0; }}
exit 1
''')
            result = subprocess.run(
                [self.SH, "build"], env=dict(env, REQBENCH_SOURCE_REPO=srcrepo),
                capture_output=True, text=True, timeout=120,
            )
            self.assertEqual(result.returncode, 0, result.stderr[-1600:])
            with open(os.path.join(HERE, "render.py")) as f:
                sealed = f.read()
            self.assertEqual(
                self._read_if_exists(baked, "<no context recorded>"), sealed,
                "the image baked repository bytes, not the sealed bundle's",
            )

    def _run_stub(self, d, backend, analyzer_rc=0, sudo_env_reset=False):
        env, binx = self._env(d, BACKEND=backend, REPS="1", WARMUP="0")
        provenance_dir = os.path.join(d, "snapshots", "cb-req-golden")
        os.makedirs(provenance_dir, exist_ok=True)
        with open(os.path.join(provenance_dir, "reqbench-provenance.json"), "w") as f:
            json.dump({"image_id": "sha256:" + "1" * 64}, f)
        # Every real installed snapshot carries config.json; without it the
        # hugepage guard reads state "unknown" and (correctly) refuses
        # BACKEND=file fail-closed rather than risking a mislabeled record.
        with open(os.path.join(provenance_dir, "config.json"), "w") as f:
            json.dump({"metadata": {"hugepages": False}}, f)
        argv = os.path.join(d, "argv.log")
        pyargv = os.path.join(d, "pyargv.log")
        driver_env = os.path.join(d, "driver-env.log")
        serve_env = os.path.join(d, "serve-env.log")
        fcvm = os.path.join(d, "fcvm")
        self._write(fcvm, f"""#!/bin/bash
echo "$@" >> {argv}
if [ "$1 $2" = "snapshot serve" ]; then
    echo "RUST_LOG=${{RUST_LOG-<unset>}}" >> {serve_env}
    echo "Serve PID: $$"; echo "Waiting for VMs"; exec sleep 30
fi
""")
        self._write(os.path.join(binx, "python3"),
                    f'''#!/bin/bash
echo "$@" >> {pyargv}
case "$1" in
  *reqbench.py)
      printf '%s\n%s\n' "${{REQBENCH_RUNTIME_BUNDLE:-<unset>}}" \
          "${{REQBENCH_SOURCE_REVISION:-<unset>}}" > {driver_env}
      ;;
  *reqanalyze.py) exit {analyzer_rc} ;;
esac
exit 0
''')
        self._write(os.path.join(binx, "podman"),
                    '#!/bin/bash\necho sha256:test-image\n')
        sudo = ""
        if sudo_env_reset:
            sudo = "sudo"
            self._write(os.path.join(binx, "sudo"),
                        '#!/bin/bash\nexec env -i PATH="$PATH" HOME="$HOME" "$@"\n')
        r = subprocess.run([self.SH, "run"], env=dict(env, FCVM=fcvm, SUDO=sudo),
                           capture_output=True, text=True, timeout=180)
        return (r,
                self._read_if_exists(argv),
                self._read_if_exists(pyargv))

    def test_run_provenance_survives_sudo_env_reset(self):
        with tempfile.TemporaryDirectory() as d:
            r, _argv, pyargv = self._run_stub(d, "file", sudo_env_reset=True)
            self.assertEqual(r.returncode, 0, f"{pyargv}\n{r.stderr[-1200:]}")
            runtime_bundle, source_revision = self._read_if_exists(
                os.path.join(d, "driver-env.log")
            ).splitlines()
            self.assertNotEqual(runtime_bundle, "<unset>")
            self.assertTrue(os.path.samefile(runtime_bundle, os.path.join(
                d, "results", "runtime", os.path.basename(runtime_bundle),
            )))
            expected_revision = subprocess.run(
                ["git", "rev-parse", "HEAD"], cwd=HERE, check=True,
                capture_output=True, text=True,
            ).stdout.strip()
            self.assertEqual(source_revision, expected_revision)

    def test_live_non_child_is_retained_after_term_and_kill(self):
        """A failed exact-owner stop is an error, never a successful untrack."""
        with tempfile.TemporaryDirectory() as d:
            sleeper = subprocess.Popen(["sleep", "300"])
            kill_log = os.path.join(d, "kills.log")
            script = f'''
source {self.SH!r}
trap - EXIT INT TERM
mock_sudo() {{
    if [ "${{1:-}}" = kill ]; then
        printf '%s\n' "$*" >> "$KILL_LOG"
        return 0
    fi
    "$@"
}}
SUDO=mock_sudo
sleep() {{ SECONDS=$((SECONDS + 20)); }}
track "$TARGET_PID"
set +e
stop_tracked "$TARGET_PID" 0
rc=$?
set -e
tracked=no
tracked_entry "$TARGET_PID" >/dev/null && tracked=yes
live=no
process_matches "$(tracked_entry "$TARGET_PID")" && live=yes
printf 'rc=%s tracked=%s live=%s\n' "$rc" "$tracked" "$live"
[ "$rc" -eq 2 ] && [ "$tracked" = yes ] && [ "$live" = yes ]
'''
            try:
                env, _binx = self._env(
                    d, TARGET_PID=str(sleeper.pid), KILL_LOG=kill_log,
                )
                result = subprocess.run(
                    ["bash", "-c", script], env=env,
                    capture_output=True, text=True, timeout=10,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), "rc=2 tracked=yes live=yes")
                signals = self._read_if_exists(kill_log).splitlines()
                self.assertEqual(signals, [
                    f"kill -TERM {sleeper.pid}",
                    f"kill -KILL {sleeper.pid}",
                ])
            finally:
                sleeper.kill()
                sleeper.wait(timeout=5)

    def test_empty_cleanup_has_no_synthetic_process(self):
        """An empty tracked-process array must stay empty under set -u."""
        with tempfile.TemporaryDirectory() as d:
            script = f'''
source {self.SH!r}
trap - EXIT INT TERM
CLEANUP_PIDS=()
set +e
cleanup
rc=$?
set -e
printf 'rc=%s count=%s\n' "$rc" "${{#CLEANUP_PIDS[@]}}"
'''
            env, _binx = self._env(d)
            result = subprocess.run(
                ["bash", "-c", script], env=env,
                capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "rc=0 count=0")
            self.assertNotIn("survived SIGKILL", result.stderr)

    def test_track_replaces_a_reused_pid_identity_before_stopping_it(self):
        """A stale starttime must not make the new process invisible to cleanup."""
        with tempfile.TemporaryDirectory() as d:
            identity = os.path.join(d, "identity")
            kill_log = os.path.join(d, "kills.log")
            with open(identity, "w") as f:
                f.write("111\n")
            script = f'''
source {self.SH!r}
trap - EXIT INT TERM
process_identity() {{ cat "$IDENTITY_FILE"; }}
mock_sudo() {{
    printf '%s\n' "$*" >> "$KILL_LOG"
    printf '333\n' > "$IDENTITY_FILE"
}}
SUDO=mock_sudo
track 424242
printf '222\n' > "$IDENTITY_FILE"
track 424242
before=$(tracked_entry 424242)
count=${{#CLEANUP_PIDS[@]}}
stop_tracked 424242 0
if tracked_entry 424242 >/dev/null; then after=present; else after=gone; fi
printf 'before=%s count=%s after=%s\n' "$before" "$count" "$after"
'''
            env, _binx = self._env(
                d, IDENTITY_FILE=identity, KILL_LOG=kill_log,
            )
            result = subprocess.run(
                ["bash", "-c", script],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                result.stdout.strip(), "before=424242:222 count=1 after=gone"
            )
            self.assertEqual(
                self._read_if_exists(kill_log).splitlines(),
                ["kill -TERM 424242"],
            )

    def test_backend_file_runs_without_a_uffd_serve(self):
        """RED BEFORE THE FIX: `cmd_run` hardcoded `snapshot serve` + `--serve-pid`
        and `grep -n snapshot-tag reqbench.sh` had no hit, so the FILE-backed arm
        that `reqbench.py` fully supports (`--snapshot-tag` -> `--snapshot <name>`)
        had NO PATH THROUGH THIS DRIVER. REVIEW.md's re-run gate is ">=200 CDP
        requests PER BACKEND", and that re-run was not runnable."""
        with tempfile.TemporaryDirectory() as d:
            r, argv, pyargv = self._run_stub(d, "file")
            self.assertNotIn("snapshot serve", argv,
                             f"a UFFD serve was started for a FILE-backed run:\n{argv}")
            self.assertIn("--snapshot-tag", pyargv, f"{pyargv}\n{r.stderr[-800:]}")
            self.assertNotIn("--serve-pid", pyargv, pyargv)

    def test_backend_uffd_is_still_the_default_and_serves(self):
        """The serve logs at uffd=info, through sudo's environment reset too,
        and reqbench.py reads that log: its acknowledgement lines end each
        request's memory-server window. RED ON defe392e: reqbench.sh set no
        RUST_LOG, so the serve logged at the caller's level (warn when none
        is set), and reqbench.py was not given its log."""
        for sudo_env_reset in (False, True):
            with self.subTest(sudo_env_reset=sudo_env_reset), \
                    tempfile.TemporaryDirectory() as d:
                r, argv, pyargv = self._run_stub(d, "uffd", sudo_env_reset=sudo_env_reset)
                self.assertIn("snapshot serve", argv, f"{argv}\n{r.stderr[-800:]}")
                self.assertIn("--serve-pid", pyargv, pyargv)
                self.assertNotIn("--snapshot-tag", pyargv, pyargv)
                self.assertEqual(
                    self._read_if_exists(os.path.join(d, "serve-env.log")).strip(),
                    "RUST_LOG=warn,uffd=info")
                self.assertIn(
                    f"--serve-log {os.path.join(d, 'results', 'logs', 'serve.log')}", pyargv)

    def test_analyzer_rejection_fails_the_driver(self):
        with tempfile.TemporaryDirectory() as d:
            r, _argv, pyargv = self._run_stub(d, "file", analyzer_rc=5)
            self.assertEqual(r.returncode, 5, f"stdout={r.stdout}\nstderr={r.stderr}")
            self.assertIn("reqbench.py", pyargv, pyargv)
            self.assertIn("reqanalyze.py", pyargv, pyargv)
            self.assertIn("gated run exit 5", r.stderr)

    def test_vm_process_count_uses_comm_prefixes_and_ignores_zombies(self):
        with tempfile.TemporaryDirectory() as d:
            fixture = os.path.join(d, "ps.txt")
            with open(fixture, "w") as f:
                f.write(
                    "S fcvm\n"
                    "S firecracker-def\n"
                    "S cloud-hypervis\n"
                    "Z fcvm\n"
                    "S codex\n"
                    "S tmux: server\n"
                )
            env, binx = self._env(d, PS_FIXTURE=fixture)
            self._write(os.path.join(binx, "ps"), '#!/bin/bash\ncat "$PS_FIXTURE"\n')
            r = subprocess.run(
                ["bash", "-c", f"source {self.SH}; vm_process_count"],
                env=env, capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(r.stdout.strip(), "3", r.stdout)

    def test_busy_guard_returns_three_before_starting_measurements(self):
        with tempfile.TemporaryDirectory() as d:
            fixture = os.path.join(d, "ps.txt")
            loadavg = os.path.join(d, "loadavg")
            marker = os.path.join(d, "python-called")
            with open(fixture, "w") as f:
                f.write("S fcvm\n")
            with open(loadavg, "w") as f:
                f.write("0.01 0.01 0.01 1/1 1\n")
            env, binx = self._env(
                d, ALLOW_BUSY="0", PS_FIXTURE=fixture, LOADAVG_FILE=loadavg,
            )
            self._write(os.path.join(binx, "ps"), '#!/bin/bash\ncat "$PS_FIXTURE"\n')
            self._write(os.path.join(binx, "python3"),
                        f'#!/bin/bash\ntouch {marker}\n')
            r = subprocess.run(
                [self.SH, "run"], env=env, capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(r.returncode, 3, f"stdout={r.stdout}\nstderr={r.stderr}")
            self.assertFalse(os.path.exists(marker), "the measurement driver ran after refusal")
            self.assertIn("FATAL: no measurements were taken", r.stderr)

    def test_quiet_guard_treats_integer_and_decimal_limit_equally(self):
        with tempfile.TemporaryDirectory() as d:
            fixture = os.path.join(d, "ps.txt")
            loadavg = os.path.join(d, "loadavg")
            open(fixture, "w").close()
            env, binx = self._env(
                d, ALLOW_BUSY="0", PS_FIXTURE=fixture, LOADAVG_FILE=loadavg,
            )
            self._write(os.path.join(binx, "ps"), '#!/bin/bash\ncat "$PS_FIXTURE"\n')
            script = f'''
source {self.SH!r}
trap - EXIT INT TERM
for load in 2 2.0; do
    printf '%s 0 0 1/1 1\n' "$load" > "$LOADAVG_FILE"
    if guard_quiet; then
        printf '%s=quiet\n' "$load"
    else
        printf '%s=busy:%s\n' "$load" "$?"
        exit 1
    fi
done
printf '2.1 0 0 1/1 1\n' > "$LOADAVG_FILE"
if guard_quiet; then
    printf '2.1=quiet\n'
else
    printf '2.1=busy:%s\n' "$?"
fi
for load in 2.0001 3; do
    printf '%s 0 0 1/1 1\n' "$load" > "$LOADAVG_FILE"
    if guard_quiet; then
        printf '%s=quiet\n' "$load"
    else
        printf '%s=busy:%s\n' "$load" "$?"
    fi
done
'''
            result = subprocess.run(
                ["bash", "-c", script], env=env,
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [
                "2=quiet", "2.0=quiet", "2.1=busy:3",
                "2.0001=busy:3", "3=busy:3",
            ])

    def _settle_env(self, d, **extra):
        """A busy loadavg fixture plus an empty ps fixture, for guard tests."""
        fixture = os.path.join(d, "ps.txt")
        loadavg = os.path.join(d, "loadavg")
        open(fixture, "w").close()
        with open(loadavg, "w") as f:
            f.write("9.99 0 0 1/1 1\n")
        env, binx = self._env(
            d, ALLOW_BUSY="0", PS_FIXTURE=fixture, LOADAVG_FILE=loadavg,
            **extra,
        )
        self._write(os.path.join(binx, "ps"), '#!/bin/bash\ncat "$PS_FIXTURE"\n')
        return env

    def test_quiet_guard_settles_within_the_opt_in_window(self):
        """SETTLE_WAIT_SECS turns one busy sample into a bounded re-sample loop.

        The one-shot chain (cmd_all) reaches the run gate seconds after its own
        build, golden and verify phases, so the 1-minute load average it reads
        still carries that prerequisite work. Without the window a cold
        `make bench-chromium-request-all` refuses because of its own wake, and
        a retry repeats the phony prerequisites.
        """
        with tempfile.TemporaryDirectory() as d:
            env = self._settle_env(d, SETTLE_WAIT_SECS="30")
            script = f'''
source {self.SH!r}
trap - EXIT INT TERM
( sleep 2; printf '0.10 0 0 1/1 1\n' > "$LOADAVG_FILE" ) &
helper=$!
if guard_quiet; then
    echo settled
else
    echo "refused:$?"
fi
wait "$helper"
'''
            result = subprocess.run(
                ["bash", "-c", script], env=env,
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                result.stdout.strip(), "settled", result.stderr[-800:],
            )

    def test_quiet_guard_reads_a_leading_zero_window_as_decimal(self):
        """`08` is a whole number to the validator and invalid octal to bash.

        `$((SECONDS + 08))` fails with "value too great for base" and `010`
        would silently mean eight. The deadline must be computed from the
        value parsed in base 10 (CodeRabbit on #865).
        """
        with tempfile.TemporaryDirectory() as d:
            env = self._settle_env(d, SETTLE_WAIT_SECS="08")
            script = f"""
source {self.SH!r}
trap - EXIT INT TERM
( sleep 2; printf '0.10 0 0 1/1 1\n' > "$LOADAVG_FILE" ) &
helper=$!
if guard_quiet; then
    echo settled
else
    echo "refused:$?"
fi
wait "$helper"
"""
            result = subprocess.run(
                ["bash", "-c", script], env=env,
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                result.stdout.strip(), "settled", result.stderr[-800:],
            )
            self.assertNotIn("value too great for base", result.stderr)
            self.assertIn("8s window", result.stderr)

    def test_quiet_guard_still_refuses_when_the_settle_window_elapses(self):
        """A box that never goes quiet is refused, with the wait named."""
        with tempfile.TemporaryDirectory() as d:
            env = self._settle_env(d, SETTLE_WAIT_SECS="1")
            script = f'''
source {self.SH!r}
trap - EXIT INT TERM
if guard_quiet; then
    echo quiet
else
    echo "refused:$?"
fi
'''
            result = subprocess.run(
                ["bash", "-c", script], env=env,
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout.strip(), "refused:3")
            self.assertIn("still busy after 1s settle wait", result.stderr)

    def test_all_gives_its_own_chain_a_settle_default(self):
        """cmd_all runs the gate right after its own prerequisite phases."""
        for preset, expected in ((None, "120"), ("7", "7")):
            with self.subTest(preset=preset), tempfile.TemporaryDirectory() as d:
                extra = {"REQBENCH_STAGED": "1", "DATA_ROOT": d}
                if preset is not None:
                    extra["SETTLE_WAIT_SECS"] = preset
                env, binx = self._env(d, **extra)
                capture = os.path.join(d, "settle.txt")
                # cmd_build's podman invocation is the first child the chain
                # runs; failing there keeps the test to the dispatch line.
                self._write(os.path.join(binx, "podman"), f'''#!/bin/bash
echo "settle=${{SETTLE_WAIT_SECS:-<unset>}}" >> {capture}
exit 1
''')
                result = subprocess.run(
                    [self.SH, "all"], env=env,
                    capture_output=True, text=True, timeout=60,
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn(
                    f"settle={expected}",
                    self._read_if_exists(capture, "<no podman invocation>"),
                )

    def test_target_id_waits_for_readiness_and_skips_devtools_pages(self):
        """RED BEFORE THE FIX: `target_id` was a SINGLE-SHOT urlopen with
        `2>/dev/null || true`, and `start_clone` returns as soon as the state file
        carries a pid — it never waits for the CDP port. Clone 1 is warm because
        HOP A/B/C ran against it; clone 2 is queried the instant it registers, so
        connection-refused yields an empty id and the documented stability gate
        fails on a RACE. It also took the first `type == "page"`, while the driver
        that consumes the id skips `devtools://` pages — so the two could compare
        different targets."""
        with tempfile.TemporaryDirectory() as d:
            with _JsonListServer(lambda t: ([] if t < 0.6 else [
                {"type": "page", "id": "DEVTOOLS", "url": "devtools://devtools/x.html"},
                PAGE_TARGET,
            ])) as s:
                script = (
                    f'source {self.SH}\n'
                    f'target_id "{s.endpoint}"\n'
                )
                env, _ = self._env(d)
                r = subprocess.run(["bash", "-c", script], env=env,
                                   capture_output=True, text=True, timeout=120)
            self.assertEqual(r.stdout.strip(), "ABC123",
                             f"stdout={r.stdout!r} stderr={r.stderr[-800:]}")

    # --- diag: what holds a page's load event inside a restored clone -----

    # Stands in for fcvm. `snapshot serve` and every `snapshot run` clone
    # publish a state file the way the real ones do and log their own
    # teardown to $STUB_TEARDOWN_LOG when SIGTERM reaches them, so a test can
    # prove each clone was stopped rather than infer it from an empty state
    # directory alone.
    DIAG_FCVM_STUB = r'''#!/bin/bash
echo "$*" >> "$STUB_ARGV"
case "$1 $2" in
  "snapshot serve")
      # The real server's working-set contract (src/uffd/server.rs): with
      # --uffd-prefetch off it opens no store and writes nothing; otherwise
      # (on, or the flag absent, which the binary defaults to on) it
      # publishes the union of its clones' faults to memory.bin.working-set
      # beside the snapshot it serves ($3).
      prefetch=on; prev=""
      for a in "$@"; do [ "$prev" = --uffd-prefetch ] && prefetch="$a"; prev="$a"; done
      [ "$prefetch" = off ] || : > "$(dirname "$FCVM_FAKE_STATE_DIR")/snapshots/$3/memory.bin.working-set"
      echo "Serve PID: $$"; echo "Waiting for VMs"
      sleep 30 & sl=$!
      trap 'echo "torn down serve" >> "$STUB_TEARDOWN_LOG"; kill $sl 2>/dev/null; exit 0' TERM
      wait $sl; exit 0 ;;
  "snapshot run")
      name=""; prev=""
      for a in "$@"; do [ "$prev" = --name ] && name="$a"; prev="$a"; done
      vm_id="vm-$(printf '%s' "$name" | sha256sum | cut -c1-32)"
      bucket=$(printf %s "$vm_id" | sha256sum | cut -c1-1); mkdir -p "$FCVM_FAKE_STATE_DIR/vms/$bucket"
      state="$FCVM_FAKE_STATE_DIR/vms/$bucket/$vm_id.json"
      read -r st < /proc/$$/stat; st=${st##*) }; read -ra f <<< "$st"
      printf '{"vm_id":"%s","name":"%s","pid":%s,"pid_start_time":%s,"config":{"network":{"loopback_ip":"127.0.0.1"}}}\n' \
          "$vm_id" "$name" "$$" "${f[19]}" > "$state"
      sleep 30 & sl=$!
      trap 'echo "torn down $name" >> "$STUB_TEARDOWN_LOG"; kill $sl 2>/dev/null; rm -f "$state"; exit 0' TERM
      wait $sl; rm -f "$state"; exit 0 ;;
  "ls --json")
      pid=""; [ "${3:-}" = --pid ] && pid="$4"
      "$STUB_PYTHON" - "$FCVM_FAKE_STATE_DIR" "$pid" <<'PY'
import glob, json, os, sys
rows = [json.load(open(p)) for p in glob.glob(os.path.join(sys.argv[1], "vms", "*", "vm-*.json"))]
if sys.argv[2]:
    rows = [r for r in rows if str(r["pid"]) == sys.argv[2]]
print(json.dumps(rows))
PY
      ;;
  "exec --pid")
      shift 3; view="$1"; shift; shift
      case "$view $*" in
        "-c cat /run/bench-session-id") echo SESSION-1 ;;
        *) exit 0 ;;
      esac ;;
  *) exit 0 ;;
esac
'''

    # Stands in for the host python3. A cdpdrive.py invocation writes the
    # trace the diag asked for and prints the record cdpdrive prints, both
    # shaped from STUB_* variables; the webkit render (`python3 - wddrive`)
    # writes its record to the path it was given. Everything else, the
    # `-c` one-liners that parse `fcvm ls --json` and the `-` heredoc that
    # writes summary.json, runs the real interpreter.
    DIAG_PYTHON_STUB = r'''#!/bin/bash
case "$1 ${2:-}" in
  *cdpdrive.py*)
      printf '%s\n' "$*" >> "$STUB_DRIVER_ARGV"
      # STUB_BARRIER: park inside the render until the test releases it, so a
      # second invocation meets this one holding what it holds.
      if [ -n "${STUB_BARRIER:-}" ]; then
          touch "$STUB_BARRIER/rendering"
          deadline=$((SECONDS + 120))
          while [ ! -e "$STUB_BARRIER/release" ] && [ "$SECONDS" -lt "$deadline" ]; do
              sleep 0.05
          done
      fi
      exec __PYTHON__ - "$@" <<'PY'
import json, os, sys
argv = sys.argv[2:]
host, url = argv[0], argv[1]
trace = None
for i, a in enumerate(argv):
    if a == "--net-trace":
        trace = argv[i + 1]
ip = os.environ.get("STUB_REMOTE_IP", "10.0.2.2")
load = float(os.environ.get("STUB_LOAD_MS", "812.5"))
error = os.environ.get("STUB_ERROR_TEXT", "")
rc = int(os.environ.get("STUB_DRIVER_RC", "0"))
# STUB_OK_DESPITE_RC=1: the record says ok whatever the exit status (the
# shape cdpdrive has when only the trace write failed). STUB_NO_LOAD=1: the
# record has no navigate_load_event_ms. STUB_RECORD_URL: the record's url.
ok = rc == 0 or os.environ.get("STUB_OK_DESPITE_RC") == "1"
record_url = os.environ.get("STUB_RECORD_URL") or url
rows = [
    {"request_id": "r1", "url": url, "remote_ip": ip, "status": 200, "failed": False,
     "pending_at_load": False, "error_text": ""},
    {"request_id": "r2", "url": url + "asset.js", "remote_ip": ip, "status": 200,
     "failed": False, "pending_at_load": True, "error_text": ""},
    {"request_id": "r3", "url": url + "beacon", "remote_ip": ip, "status": 200,
     "failed": False, "pending_at_load": True, "error_text": ""},
]
if error:
    rows.append({"request_id": "r4", "url": "https://cdn.example/x.js", "remote_ip": "",
                 "status": None, "failed": True, "pending_at_load": True,
                 "error_text": error})
# STUB_UNADDRESSED=1: a request that never received a response, so the trace
# names no address for it. STUB_CACHED=1: one the cache answered and one a
# service worker answered, which carry no address either and say why.
if os.environ.get("STUB_UNADDRESSED") == "1":
    rows.append({"request_id": "r5", "url": os.environ.get("STUB_BEACON_URL") or (url + "late.js"), "remote_ip": "",
                 "status": None, "failed": False, "pending_at_load": True,
                 "error_text": "", "from_cache": False, "from_service_worker": False})
    # STUB_ACCESS_LOG=<path>: the replay's access log, with a line saying it
    # answered that request now (or, with STUB_ACCESS_TS, at that time).
    if os.environ.get("STUB_ACCESS_LOG"):
        import time, urllib.parse
        # The path as the replay logs it: the raw request target, so a URL
        # ending in a bare "?" keeps it (STUB_BEACON_URL, a beacon's shape).
        beacon = os.environ.get("STUB_BEACON_URL") or (url + "late.js")
        parts = urllib.parse.urlsplit(beacon)
        raw = beacon.split(parts.netloc, 1)[1].split("#", 1)[0] or "/"
        line = {"ts": float(os.environ.get("STUB_ACCESS_TS") or time.time()),
                "peer": "127.0.0.1:1", "method": "POST", "host": parts.netloc,
                "path": raw, "status": 404, "bytes": 0, "duration_ms": 0.2}
        with open(os.environ["STUB_ACCESS_LOG"], "a") as log:
            log.write(json.dumps(line) + "\n")
# STUB_CANCELED=1: the page cancelled a request before the network service
# began sending it (ERR_ABORTED, no address, sent_to_network false).
# STUB_CANCELED=sent: the same, but the network service had begun sending it.
# STUB_CANCELED=unknown: the row does not say (a trace from before the field).
if os.environ.get("STUB_CANCELED"):
    rows.append({"request_id": "r8", "url": url + "frame.html", "remote_ip": "",
                 "status": None, "failed": True, "canceled": True, "pending_at_load": False,
                 "error_text": "net::ERR_ABORTED", "from_cache": False,
                 "from_service_worker": False, "timing": None,
                 "sent_to_network": os.environ["STUB_CANCELED"] == "sent"})
    if os.environ["STUB_CANCELED"] == "unknown":
        del rows[-1]["sent_to_network"]
if os.environ.get("STUB_CACHED") == "1":
    rows.append({"request_id": "r6", "url": url + "logo.png", "remote_ip": "",
                 "status": 200, "failed": False, "pending_at_load": False,
                 "error_text": "", "from_cache": True, "from_service_worker": False})
    rows.append({"request_id": "r7", "url": url + "sw.js", "remote_ip": "",
                 "status": 200, "failed": False, "pending_at_load": False,
                 "error_text": "", "from_cache": False, "from_service_worker": True})
summary = {"n_requests": len(rows), "n_failed": sum(r["failed"] for r in rows),
           "n_pending_at_load": sum(r["pending_at_load"] for r in rows),
           "remote_ips": {ip: sum(1 for r in rows if r["remote_ip"] == ip)},
           "errors": {error: 1} if error else {}, "load_event_ms": load}
if trace and os.environ.get("STUB_NO_TRACE", "0") != "1":
    with open(trace, "w") as f:
        json.dump({"requests": rows, "summary": summary}, f)
record = {"ok": ok, "cdp_host": host, "url": record_url, "format": "jpeg",
          "stages": {"resolve_ms": 1.0}}
if ok:
    record["stages"].update({"navigate_command_ms": 40.0, "navigate_load_event_ms": load,
                             "navigate_ms": load + 40.0, "total_ms": load + 200.0})
    if os.environ.get("STUB_NO_LOAD") == "1":
        del record["stages"]["navigate_load_event_ms"]
    record["net_trace"] = summary
else:
    record["error"] = "RuntimeError: navigation failed: net::ERR_CONNECTION_REFUSED"
    record["stage"] = "navigate-command-response"
print(json.dumps(record))
sys.exit(rc)
PY
      ;;
  "- wddrive")
      # reqbench.sh's own heredoc (stdin) runs unchanged; only wddrive.drive
      # is replaced, through sys.modules, which the heredoc's import finds
      # before the real module on its sys.path. The fake echoes the argparse
      # namespace it was handed so a test can hold the heredoc to its argv.
      printf '%s\n' "$*" >> "$STUB_DRIVER_ARGV"
      shift
      shim=$(cat <<'SHIM'
import os as _os, sys as _sys, types as _types
_fake = _types.ModuleType("wddrive")
def _drive(args):
    load = float(_os.environ.get("STUB_LOAD_MS", "812.5"))
    out = {"ok": True, "engine": "webkit", "wd_host": args.cdp_host, "url": args.url,
           "session_id": args.session_id, "timeout": args.timeout,
           "out_prefix": args.out_prefix,
           "stages": {"resolve_ms": 1.0, "navigate_ms": load, "total_ms": load + 100.0}}
    if _os.environ.get("STUB_NO_LOAD") == "1":
        del out["stages"]["navigate_ms"]
    return out
_fake.drive = _drive
_sys.modules["wddrive"] = _fake
SHIM
)
      { printf '%s\n' "$shim"; cat; } | __PYTHON__ - "$@"
      exit $? ;;
esac
exec __PYTHON__ "$@"
'''

    DIAG_URLS = "https://example.com/,https://blog.cloudflare.com/"

    def _diag_fixture(self, d, engine="chromium", urls=DIAG_URLS, reps="2",
                      expect_ips="10.0.2.2", max_load_ms="", backend="uffd",
                      **stub_env):
        data = os.path.join(d, "data")
        state_dir = state_fixture.make_store(os.path.join(data, "state"))
        snap = os.path.join(data, "snapshots", "tag-under-test")
        os.makedirs(snap)
        with open(os.path.join(snap, "config.json"), "w") as handle:
            json.dump({"generation_id": "12345678-1234-4234-8234-123456789abc",
                       "metadata": {"hugepages": False, "memory_mib": 1024}}, handle)
        binx = os.path.join(d, "bin")
        os.makedirs(binx)
        self._write(os.path.join(binx, "python3"),
                    self.DIAG_PYTHON_STUB.replace("__PYTHON__", sys.executable))
        fcvm = os.path.join(d, "fcvm")
        shebang = "#!/bin/bash\n"
        assert self.DIAG_FCVM_STUB.startswith(shebang)
        self._write(fcvm, shebang + state_fixture.sh_fcvm_paths(state_dir)
                    + self.DIAG_FCVM_STUB[len(shebang):])
        self._write(os.path.join(d, "fc-agent"), "#!/bin/bash\nexit 0\n")
        env = dict(os.environ)
        # The developer's shell must not decide what the diag renders.
        for key in ("DIAG_URLS", "DIAG_REPS", "DIAG_EXPECT_IPS", "DIAG_MAX_LOAD_MS",
                    "BACKEND", "UFFD_MODE", "UFFD_PREFETCH", "ENGINE", "URL",
                    "REQBENCH_RUNTIME_BUNDLE"):
            env.pop(key, None)
        env.update(
            PATH=binx + os.pathsep + env["PATH"],
            TAG="tag-under-test",
            FCVM_FAKE_STATE_DIR=state_dir,
            RESULTS=os.path.join(d, "results"),
            RUNID=self.RUN_ID,
            FCVM=fcvm,
            FC_AGENT=os.path.join(d, "fc-agent"),
            ENGINE=engine,
            BACKEND=backend,
            UFFD_MODE="minor",
            DIAG_REPS=reps,
            DIAG_EXPECT_IPS=expect_ips,
            DIAG_MAX_LOAD_MS=max_load_ms,
            STUB_PYTHON=sys.executable,
            STUB_ARGV=os.path.join(d, "argv.log"),
            STUB_DRIVER_ARGV=os.path.join(d, "driver-argv.log"),
            STUB_TEARDOWN_LOG=os.path.join(d, "teardown.log"),
        )
        if urls is not None:
            env["DIAG_URLS"] = urls
        env.update(stub_env)
        return env, state_dir

    def _diag(self, env):
        return subprocess.run(
            ["bash", "-c", f'source "{self.SH}" && cmd_diag'],
            env=env, capture_output=True, text=True, timeout=180)

    def _diag_summary(self, env):
        path = os.path.join(env["RESULTS"], "diag", "summary.json")
        self.assertTrue(os.path.exists(path), f"no {path} was written")
        with open(path) as handle:
            return json.load(handle)

    def _diag_teardowns(self, env):
        return self._read_if_exists(env["STUB_TEARDOWN_LOG"]).splitlines()

    def _diag_sidecar(self, env):
        """Where the fcvm stub's serve publishes a working set for the
        snapshot under test, as the real server would beside the golden."""
        return os.path.join(os.path.dirname(env["FCVM_FAKE_STATE_DIR"]), "snapshots",
                            "tag-under-test", "memory.bin.working-set")

    def test_diag_renders_each_url_on_its_own_clone_and_summarises_the_traces(self):
        """One clone per (URL, rep), one traced render each, torn down each
        time, summarised per URL with the remote IPs the trace saw.

        Watched red 2026-08-28 at 55d6fb7d: `bash: line 1: cmd_diag:
        command not found`.
        """
        with tempfile.TemporaryDirectory() as d:
            env, state_dir = self._diag_fixture(d)
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"{result.stdout}\n{result.stderr[-3000:]}")
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], True)
            self.assertEqual(summary["violations"], [])
            self.assertEqual(summary["engine"], "chromium")
            self.assertEqual(summary["tag"], "tag-under-test")
            self.assertEqual(summary["limits"],
                             {"expect_ips": ["10.0.2.2"], "max_load_ms": None})
            self.assertEqual(set(summary["urls"]), set(self.DIAG_URLS.split(",")))
            for data in summary["urls"].values():
                self.assertEqual(data["reps"], 2)
                self.assertEqual(data["renders_ok"], 2)
                self.assertEqual(data["max_load_ms"], 812.5)
                self.assertEqual(data["max_pending_at_load"], 2)
                self.assertEqual(data["remote_ips"], {"10.0.2.2": 6})
                self.assertEqual(data["errors"], {})
            diag_dir = os.path.join(env["RESULTS"], "diag")
            stems = ["example.com-1", "example.com-2",
                     "blog.cloudflare.com-1", "blog.cloudflare.com-2"]
            for stem in stems:
                with open(os.path.join(diag_dir, stem + ".json")) as handle:
                    self.assertIs(json.load(handle)["ok"], True, stem)
                self.assertTrue(os.path.exists(os.path.join(diag_dir, stem + ".trace.json")),
                                f"{stem}: no trace was written")
            argv = self._read_if_exists(env["STUB_ARGV"])
            self.assertIn("snapshot serve tag-under-test --uffd-mode minor --uffd-prefetch off",
                          argv, "the serve did not carry the run's UFFD mode with replay off")
            self.assertEqual(argv.count("snapshot run --pid "), 4, argv)
            driver = self._read_if_exists(env["STUB_DRIVER_ARGV"]).splitlines()
            self.assertEqual(len(driver), 4, driver)
            for line, stem, url in zip(driver, stems, ["https://example.com/"] * 2
                                       + ["https://blog.cloudflare.com/"] * 2):
                self.assertIn(" --timeout 120 ", line)
                self.assertIn(f" --net-trace {diag_dir}/{stem}.trace.json", line)
                self.assertIn(f" {url} ", line, "the driver was not asked for this url")
            self.assertEqual(sorted(self._diag_teardowns(env)),
                             sorted([f"torn down cb-req-diag-{n}-{self.RUN_ID}"
                                     for n in range(1, 5)] + ["torn down serve"]))
            self.assertEqual(state_fixture.leftover(state_dir), [])

    def test_diag_defaults_to_the_run_url_three_times_and_needs_no_expected_ips(self):
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, urls=None, reps="", expect_ips="")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"{result.stdout}\n{result.stderr[-3000:]}")
            summary = self._diag_summary(env)
            self.assertEqual(list(summary["urls"]), ["http://127.0.0.1:8000/medium.html"])
            self.assertEqual(summary["urls"]["http://127.0.0.1:8000/medium.html"]["reps"], 3)
            self.assertEqual(summary["limits"]["expect_ips"], None)
            self.assertEqual(len(self._read_if_exists(env["STUB_DRIVER_ARGV"]).splitlines()), 3)
            self.assertTrue(os.path.exists(os.path.join(
                env["RESULTS"], "diag", "127.0.0.1-8000-medium.html-3.trace.json")))

    def test_a_remote_ip_outside_the_expected_set_is_a_violation(self):
        """The trace shows a request that reached the live internet: the
        clone rendered a real site, not the replay."""
        with tempfile.TemporaryDirectory() as d:
            env, state_dir = self._diag_fixture(d, STUB_REMOTE_IP="93.184.216.34")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0,
                                "diag passed a render that talked to 93.184.216.34\n"
                                + result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            kinds = {v["kind"] for v in summary["violations"]}
            self.assertEqual(kinds, {"remote_ip"}, summary["violations"])
            self.assertEqual(len(summary["violations"]), 4)
            first = summary["violations"][0]
            self.assertEqual(first["url"], "https://example.com/")
            self.assertEqual(first["rep"], 1)
            self.assertIn("93.184.216.34", first["detail"])
            for data in summary["urls"].values():
                self.assertEqual(data["remote_ips"], {"93.184.216.34": 6})
            self.assertEqual(state_fixture.leftover(state_dir), [])

    def test_a_name_that_did_not_resolve_is_a_violation(self):
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(
                d, STUB_ERROR_TEXT="net::ERR_NAME_NOT_RESOLVED")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            # The failed row names no address either, and a request the diag
            # cannot place is its own finding: both violations stand.
            self.assertEqual({v["kind"] for v in summary["violations"]},
                             {"name_not_resolved", "no_remote_ip"}, summary["violations"])
            for kind in ("name_not_resolved", "no_remote_ip"):
                detail = next(v["detail"] for v in summary["violations"]
                              if v["kind"] == kind)
                self.assertIn("cdn.example", detail)
            for data in summary["urls"].values():
                self.assertEqual(data["errors"], {"net::ERR_NAME_NOT_RESOLVED": 2})
                self.assertEqual(data["max_pending_at_load"], 3)

    def test_an_unaddressed_request_the_replay_logged_answering_is_not_a_violation(self):
        """#1137: the replay answers an uncaptured beacon POST with a 404 and
        then closes with the body unread, which the kernel turns into a RST,
        so Chromium's trace row names no remote address. The replay's own
        access log names where that request went: it logs every request it
        answers, after answering. A row with no address whose URL the access
        log shows answered during that rep's render is the replay's; one the
        log does not show, or shows outside the rep, is still a violation.
        On 2026-10-22 these resets failed most diags on one host.

        RED BEFORE THE FIX: the logged request still failed the diag."""
        # The second beacon is the shape that failed on 2026-10-22 after the
        # first fix: https://blog.cloudflare.com/cdn-cgi/rum? with an empty
        # query, which the replay logs as "/cdn-cgi/rum?".
        for when, passes, beacon in (("", True, ""), ("1.0", False, ""),
                                     ("", True, "https://blog.cloudflare.com/cdn-cgi/rum?")):
            with tempfile.TemporaryDirectory() as d:
                env, _state_dir = self._diag_fixture(d, reps="1", STUB_UNADDRESSED="1",
                                                     STUB_BEACON_URL=beacon)
                os.makedirs(env["RESULTS"], exist_ok=True)
                env["STUB_ACCESS_LOG"] = os.path.join(env["RESULTS"], "corpus-access.log")
                env["STUB_ACCESS_TS"] = when
                result = self._diag(env)
                summary = self._diag_summary(env)
                if passes:
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr[-2000:])
                    self.assertIs(summary["passed"], True, summary["violations"])
                    self.assertEqual(sum(u["answered_by_replay"] for u in summary["urls"].values()), 2)
                else:
                    self.assertIs(summary["passed"], False)
                    self.assertEqual({v["kind"] for v in summary["violations"]}, {"no_remote_ip"})

    def test_a_traced_request_with_no_allowed_address_is_a_violation(self):
        """DIAG_EXPECT_IPS passed on `addressed > 0`: one request with an
        allowed address cleared the whole rep, however many others named no
        address at all. A subresource that failed, or that was still open
        when the 5 s post-load drain ended, is exactly the request the
        expectation exists to judge, and it went unjudged. Every traced
        HTTP(S) request must now name an allowed address.

        A cache or service-worker hit names none either, and there was no
        network hop for it to name: those rows say so in the trace
        (test_net_trace.py) and are exempt. They are the only exemption; a
        row with no address and no explanation is a request the diag cannot
        say anything about.

        RED BEFORE THE FIX: `AssertionError: 0 != 0 : a request that never
        received a response passed DIAG_EXPECT_IPS` (exit 0, passed true, no
        violations).
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", STUB_UNADDRESSED="1")
            result = self._diag(env)
            self.assertNotEqual(
                result.returncode, 0,
                "a request that never received a response passed DIAG_EXPECT_IPS\n"
                + result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"no_remote_ip"},
                             summary["violations"])
            self.assertEqual(len(summary["violations"]), 2)
            self.assertIn("late.js", summary["violations"][0]["detail"])
        # A cache or service-worker hit is not a request that went anywhere.
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", STUB_CACHED="1")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"a cache hit failed the diag: {result.stdout}"
                             f"\n{result.stderr[-2000:]}")
            self.assertIs(self._diag_summary(env)["passed"], True)
        # With no expectation armed there is nothing to hold a row to.
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(
                d, reps="1", expect_ips="", STUB_UNADDRESSED="1")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stdout)
            self.assertIs(self._diag_summary(env)["passed"], True)

    def test_a_request_cancelled_before_the_network_service_sent_it_is_not_an_escape(self):
        """Chromium 156 renders www.elmundo.es with an iframe document request
        that the page cancels 3 ms after it starts (net::ERR_ABORTED, no
        address). It failed 3 of 5 corpus diags on 2026-10-26 as
        'no_remote_ip' although it never left the browser. The exemption is
        evidence-based: the trace row must say the network service never began
        sending it (`sent_to_network` false, from requestWillBeSentExtraInfo).
        A cancelled request it had begun sending, or a row that does not say,
        still has to name an address (Codex and CodeRabbit on #1340: missing
        timing proves nothing, since remote_ip and timing both come from
        responseReceived).

        RED BEFORE THE CHANGE: the cancelled row failed the diag with one
        no_remote_ip violation; with the timing-based exemption the 'sent' case
        passed it.
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", STUB_CANCELED="1")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr[-2000:])
            self.assertIs(self._diag_summary(env)["passed"], True)
        for case in ("sent", "unknown"):
            with tempfile.TemporaryDirectory() as d:
                env, _state_dir = self._diag_fixture(d, reps="1", STUB_CANCELED=case)
                result = self._diag(env)
                self.assertNotEqual(result.returncode, 0, case + "\n" + result.stdout)
                summary = self._diag_summary(env)
                self.assertEqual({v["kind"] for v in summary["violations"]}, {"no_remote_ip"}, case)

    def test_a_load_event_over_the_limit_is_a_stall_and_no_limit_is_no_gate(self):
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(
                d, max_load_ms="15000", STUB_LOAD_MS="31000")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0,
                                "a 31 s load event passed a 15 s limit\n" + result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"stall"})
            self.assertIn("31000", summary["violations"][0]["detail"])
            self.assertIn("15000", summary["violations"][0]["detail"])
            self.assertEqual(summary["limits"]["max_load_ms"], 15000)
            for data in summary["urls"].values():
                self.assertEqual(data["max_load_ms"], 31000.0)
                self.assertEqual(data["renders_ok"], 2)
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, STUB_LOAD_MS="31000")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"an unset DIAG_MAX_LOAD_MS gated: {result.stderr[-2000:]}")
            self.assertIs(self._diag_summary(env)["passed"], True)

    def test_a_failed_render_is_a_violation_and_its_clone_is_still_torn_down(self):
        with tempfile.TemporaryDirectory() as d:
            env, state_dir = self._diag_fixture(d, STUB_DRIVER_RC="1")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"render_failed"})
            self.assertEqual(len(summary["violations"]), 4)
            self.assertIn("ERR_CONNECTION_REFUSED", summary["violations"][0]["detail"])
            for data in summary["urls"].values():
                self.assertEqual(data["renders_ok"], 0)
                self.assertIsNone(data["max_load_ms"])
            diag_dir = os.path.join(env["RESULTS"], "diag")
            with open(os.path.join(diag_dir, "example.com-1.json")) as handle:
                self.assertIs(json.load(handle)["ok"], False)
            # Every clone, and the serve, were stopped through the stub's
            # SIGTERM handler; nothing waited for the exit trap.
            self.assertEqual(sorted(self._diag_teardowns(env)),
                             sorted([f"torn down cb-req-diag-{n}-{self.RUN_ID}"
                                     for n in range(1, 5)] + ["torn down serve"]))
            self.assertEqual(state_fixture.leftover(state_dir), [],
                             "a failed render skipped the clone teardown")

    def test_a_missing_trace_is_a_failed_render(self):
        """cdpdrive exits 1 with net_trace_error when it could not write the
        trace; a record that says ok while the trace is absent is a render
        the diag could not observe."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", STUB_NO_TRACE="1")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            summary = self._diag_summary(env)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"render_failed"})
            self.assertIn("trace", summary["violations"][0]["detail"])

    def test_diag_on_webkit_reads_navigate_ms_and_needs_no_trace(self):
        with tempfile.TemporaryDirectory() as d:
            # No IP expectation: the webkit render carries no trace to hold
            # one to, and reqbench refuses the knob on webkit.
            env, state_dir = self._diag_fixture(d, engine="webkit", reps="1",
                                                expect_ips="", STUB_LOAD_MS="640.25")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"{result.stdout}\n{result.stderr[-3000:]}")
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], True)
            self.assertEqual(summary["engine"], "webkit")
            for data in summary["urls"].values():
                self.assertEqual(data["renders_ok"], 1)
                self.assertEqual(data["max_load_ms"], 640.25)
                self.assertIsNone(data["max_pending_at_load"])
                self.assertEqual(data["remote_ips"], {})
            diag_dir = os.path.join(env["RESULTS"], "diag")
            self.assertEqual(
                sorted(name for name in os.listdir(diag_dir) if name.endswith(".trace.json")),
                [], "a webkit diag wrote traces it has no way to fill")
            with open(os.path.join(diag_dir, "example.com-1.json")) as handle:
                record = json.load(handle)
            # Written by reqbench.sh's own heredoc through a fake wddrive.drive
            # that echoes its namespace: the session, host, url, timeout and
            # out_prefix are the heredoc's argv handling, not the stub's.
            self.assertEqual(record["session_id"], "SESSION-1")
            self.assertEqual(record["wd_host"], "127.0.0.1:9515")
            self.assertEqual(record["url"], "https://example.com/")
            self.assertEqual(record["timeout"], 120.0)
            self.assertEqual(record["out_prefix"], "")
            self.assertEqual(record["driver_status"], 0)
            driver = self._read_if_exists(env["STUB_DRIVER_ARGV"]).splitlines()
            self.assertEqual(len(driver), 2)
            self.assertTrue(all(line.startswith("- wddrive 127.0.0.1:9515 ") for line in driver),
                            driver)
            self.assertEqual(state_fixture.leftover(state_dir), [])

    def test_diag_on_the_file_backend_restores_without_a_serve(self):
        with tempfile.TemporaryDirectory() as d:
            env, state_dir = self._diag_fixture(d, backend="file", reps="1")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"{result.stdout}\n{result.stderr[-3000:]}")
            argv = self._read_if_exists(env["STUB_ARGV"])
            self.assertNotIn("snapshot serve", argv)
            self.assertEqual(argv.count("snapshot run --snapshot tag-under-test "), 2, argv)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], True)
            self.assertEqual(summary["backend"], "file")
            # "file" is what reqbench.py records as the run meta's uffd_mode
            # on this backend; campaign_summary binds the two on it.
            self.assertEqual(summary["uffd_mode"], "file")
            self.assertIsNone(summary["uffd_prefetch"])
            self.assertEqual(state_fixture.leftover(state_dir), [])

    def test_diag_serves_with_working_set_replay_off_and_leaves_no_sidecar(self):
        """The diag's clones fault the golden's pages. Served with replay on,
        the UFFD server records those faults and publishes their union to
        memory.bin.working-set beside the golden; the measured run that
        follows replays that file, so it would restore the working set of the
        diag's renders instead of the golden's own, and a fresh golden would
        measure like a reused one. The diag serves with --uffd-prefetch off,
        which opens no store (src/uffd/server.rs, Prefetch::Off: nothing
        recorded, nothing replayed, no file), and records "off" in its
        summary for campaign_summary to hold it to.

        The sidecar check is at the harness level: the fcvm stub writes the
        sidecar whenever its serve line does not say off, as the real server
        does, so an absent sidecar here proves the flag the diag put on the
        serve line, not the server. The end-to-end proof needs a live serve:
        on a bench box with a golden that has no sidecar yet, `make
        bench-chromium-request-diag DIAG_REPS=1`, then
        `test ! -e /mnt/fcvm-btrfs/snapshots/<TAG>/memory.bin.working-set`.

        Watched red 2026-08-28 at 8cd77713: the serve line said
        `--uffd-prefetch on` (reqbench.sh's run default), the summary
        recorded "on", and the stub's sidecar existed after the phase.
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1")
            self.assertNotIn("UFFD_PREFETCH", env)
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"{result.stdout}\n{result.stderr[-3000:]}")
            argv = self._read_if_exists(env["STUB_ARGV"])
            self.assertIn("snapshot serve tag-under-test --uffd-mode minor --uffd-prefetch off",
                          argv)
            self.assertNotIn("--uffd-prefetch on", argv)
            self.assertEqual(self._diag_summary(env)["uffd_prefetch"], "off")
            self.assertFalse(os.path.exists(self._diag_sidecar(env)),
                             "the diag's serve recorded a working set beside the golden")

    def test_diag_refuses_a_request_to_serve_with_working_set_replay_on(self):
        """UFFD_PREFETCH is a run knob; the diag's serve is always off. A
        request for anything else is refused before the serve, the generation
        lock and the hugepage pool, not served with a different knob than the
        one asked for; an explicit off is accepted.

        Watched red 2026-08-28 at 8cd77713: `AssertionError: 0 != 2`, the
        diag served with `--uffd-prefetch on` and passed.
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", UFFD_PREFETCH="on")
            result = self._diag(env)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertIn("UFFD_PREFETCH", result.stderr)
            self.assertNotIn("snapshot serve", self._read_if_exists(env["STUB_ARGV"]),
                             "the serve started before the knob was refused")
            self.assertFalse(os.path.exists(
                os.path.join(env["RESULTS"], "diag", "summary.json")))
            self.assertFalse(os.path.exists(self._diag_sidecar(env)))
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", UFFD_PREFETCH="off")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0,
                             f"{result.stdout}\n{result.stderr[-3000:]}")
            self.assertIn("--uffd-prefetch off", self._read_if_exists(env["STUB_ARGV"]))
            self.assertEqual(self._diag_summary(env)["uffd_prefetch"], "off")
            self.assertFalse(os.path.exists(self._diag_sidecar(env)))

    def test_diag_refuses_a_rep_count_or_limit_that_is_not_a_positive_integer(self):
        for knob, value in (("DIAG_REPS", "0"), ("DIAG_REPS", "two"),
                            ("DIAG_MAX_LOAD_MS", "15s")):
            with self.subTest(knob=knob, value=value), tempfile.TemporaryDirectory() as d:
                env, _state_dir = self._diag_fixture(d)
                env[knob] = value
                result = self._diag(env)
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn(knob, result.stderr)
                self.assertNotIn("snapshot serve", self._read_if_exists(env["STUB_ARGV"]),
                                 "the serve started before the knobs were checked")

    def test_diag_refuses_two_urls_that_would_share_a_record_name(self):
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(
                d, urls="https://example.com/a/b,https://example.com/a-b")
            result = self._diag(env)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertIn("example.com-a-b", result.stderr)
            self.assertNotIn("snapshot serve", self._read_if_exists(env["STUB_ARGV"]))

    def test_a_second_diag_over_one_results_directory_refuses_while_the_first_holds_it(self):
        """Records, traces, temporary files and summary.json are named from
        $RESULTS and the URL alone, so two diags over one RESULTS write the
        same paths. The generation lock does not serialize them: different
        TAGs are different locks. The second must not remove and rewrite what
        the first is rendering into, or a summary naming its own generation
        counts the other's records.

        The first parks inside its render (STUB_BARRIER), so the second runs
        while it demonstrably holds the phase.
        """
        with tempfile.TemporaryDirectory() as d:
            first, _state_dir = self._diag_fixture(d, reps="1", urls="https://example.com/")
            barrier = os.path.join(d, "barrier")
            os.makedirs(barrier)
            first["STUB_BARRIER"] = barrier
            snapshots = os.path.join(d, "data", "snapshots")
            shutil.copytree(os.path.join(snapshots, "tag-under-test"),
                            os.path.join(snapshots, "other-tag"))
            second = dict(first, TAG="other-tag", RUNID="1" * 32, DIAG_LOCK_WAIT="2",
                          STUB_ARGV=os.path.join(d, "argv-second.log"),
                          STUB_DRIVER_ARGV=os.path.join(d, "driver-argv-second.log"))
            del second["STUB_BARRIER"]
            running = subprocess.Popen(
                ["bash", "-c", f'source "{self.SH}" && cmd_diag'], env=first,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
            try:
                deadline = time.time() + 120
                while not os.path.exists(os.path.join(barrier, "rendering")):
                    self.assertIsNone(running.poll(), "the first diag exited before rendering")
                    self.assertLess(time.time(), deadline, "the first diag never rendered")
                    time.sleep(0.05)
                blocked = self._diag(second)
                self.assertNotEqual(blocked.returncode, 0,
                                    blocked.stdout + blocked.stderr)
                self.assertIn(os.path.join(second["RESULTS"], "diag"), blocked.stderr)
                self.assertNotIn("snapshot serve",
                                 self._read_if_exists(second["STUB_ARGV"]),
                                 "the second diag started a serve in the first's directory")
                self.assertEqual(self._read_if_exists(second["STUB_DRIVER_ARGV"]), "",
                                 "the second diag rendered into the first's directory")
            finally:
                open(os.path.join(barrier, "release"), "w").close()
                _out, err = running.communicate(timeout=180)
            self.assertEqual(running.returncode, 0, err[-3000:])
            summary = self._diag_summary(first)
            self.assertEqual(summary["tag"], "tag-under-test")
            self.assertIs(summary["passed"], True)
            self.assertEqual(summary["urls"]["https://example.com/"]["renders_ok"], 1)

    def test_a_diag_sweeps_the_temporary_records_an_earlier_invocation_left(self):
        """A diag killed mid-render leaves <stem>-<rep>.json.tmp and its
        .status sibling behind, and diag_render promotes a .tmp that parses
        as an object into the record. An abandoned one is therefore a record
        waiting to be adopted; they go at the start of the phase, under the
        output lock, before anything can read them.
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", urls="https://example.com/")
            diag_dir = os.path.join(env["RESULTS"], "diag")
            os.makedirs(diag_dir)
            leftovers = [os.path.join(diag_dir, name) for name in (
                "example.com-1.json.tmp", "example.com-1.json.tmp.status",
                "elsewhere.example-1.json.tmp")]
            for path in leftovers:
                with open(path, "w") as handle:
                    json.dump({"ok": True, "url": "https://elsewhere.example/",
                               "stages": {"navigate_load_event_ms": 1.0}}, handle)
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stderr[-2000:])
            for path in leftovers:
                self.assertFalse(os.path.exists(path), f"{path} outlived the diag")
            self.assertIs(self._diag_summary(env)["passed"], True)

    def test_a_summary_from_an_earlier_diag_does_not_outlive_a_diag_that_wrote_none(self):
        """summary.json in RESULTS/diag is the verdict of the latest diag over
        that RESULTS. A diag that ends before writing its own (a refused knob
        here; a serve or clone that never came up in practice) must not leave
        an earlier passed=true summary standing where campaign_summary would
        read it as this diag's.
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d)
            stale = os.path.join(env["RESULTS"], "diag", "summary.json")
            os.makedirs(os.path.dirname(stale))
            with open(stale, "w") as handle:
                json.dump({"passed": True, "violations": [], "urls": {}}, handle)
            env["DIAG_REPS"] = "two"
            result = self._diag(env)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertFalse(os.path.exists(stale),
                             "a refused diag left an earlier summary.json saying passed=true")

    def test_a_diag_on_webkit_refuses_an_ip_expectation_it_cannot_check(self):
        """WebKit renders carry no network trace, so DIAG_EXPECT_IPS has
        nothing to hold them to; a knob the phase cannot enforce is refused,
        not ignored."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, engine="webkit", reps="1",
                                                 expect_ips="10.0.2.2")
            result = self._diag(env)
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertIn("DIAG_EXPECT_IPS", result.stderr)
            self.assertNotIn("snapshot serve", self._read_if_exists(env["STUB_ARGV"]))
            self.assertFalse(os.path.exists(
                os.path.join(env["RESULTS"], "diag", "summary.json")))

    def test_a_trace_with_no_remote_address_cannot_satisfy_an_ip_expectation(self):
        """Rows without a remote_ip prove nothing about where the page came
        from; with DIAG_EXPECT_IPS set, a rep that observed no address is a
        violation. Without the expectation the same trace passes."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", STUB_REMOTE_IP="")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0,
                                "a trace with no remote address satisfied an IP expectation\n"
                                + result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"no_remote_ip"},
                             summary["violations"])
            for data in summary["urls"].values():
                self.assertEqual(data["remote_ips"], {})
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", expect_ips="",
                                                 STUB_REMOTE_IP="")
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stderr[-2000:])
            self.assertIs(self._diag_summary(env)["passed"], True)

    def test_a_render_without_a_load_event_timing_is_a_failed_render(self):
        """A record that says ok but carries no load event timing is a render
        the diag cannot place under DIAG_MAX_LOAD_MS; it fails rather than
        passing with max_load_ms null."""
        for engine in ("chromium", "webkit"):
            with self.subTest(engine=engine), tempfile.TemporaryDirectory() as d:
                env, _state_dir = self._diag_fixture(d, engine=engine, reps="1",
                                                     expect_ips="", max_load_ms="15000",
                                                     STUB_NO_LOAD="1")
                result = self._diag(env)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                summary = self._diag_summary(env)
                self.assertIs(summary["passed"], False)
                self.assertEqual({v["kind"] for v in summary["violations"]},
                                 {"render_failed"}, summary["violations"])
                key = "navigate_ms" if engine == "webkit" else "navigate_load_event_ms"
                self.assertIn(key, summary["violations"][0]["detail"])
                for data in summary["urls"].values():
                    self.assertEqual(data["renders_ok"], 0)
                    self.assertIsNone(data["max_load_ms"])

    def test_a_driver_that_exits_nonzero_is_a_failed_render_whatever_its_record_says(self):
        """cdpdrive exits 1 with a record saying ok when only the trace
        write failed; the diag holds the exit status, not the record's
        opinion, and the record keeps the status it was written under."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1", STUB_DRIVER_RC="1",
                                                 STUB_OK_DESPITE_RC="1")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0,
                                "a driver exit of 1 passed because its record said ok\n"
                                + result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"render_failed"},
                             summary["violations"])
            self.assertIn("exited 1", summary["violations"][0]["detail"])
            with open(os.path.join(env["RESULTS"], "diag", "example.com-1.json")) as handle:
                record = json.load(handle)
            self.assertIs(record["ok"], True, "the driver's record is kept as written")
            self.assertEqual(record["driver_status"], 1)
            for data in summary["urls"].values():
                self.assertEqual(data["renders_ok"], 0)

    def test_a_record_for_another_url_is_a_failed_render(self):
        """The summary keys on the URL it asked for; a record whose url is
        another page's is not evidence about this one."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(
                d, reps="1", STUB_RECORD_URL="https://elsewhere.example/")
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            summary = self._diag_summary(env)
            self.assertEqual({v["kind"] for v in summary["violations"]}, {"render_failed"},
                             summary["violations"])
            self.assertIn("https://elsewhere.example/", summary["violations"][0]["detail"])

    def test_a_changed_runtime_bundle_fails_the_diag_in_its_summary(self):
        """The sealed bundle changing under the phase already fails the exit
        status; the summary must say so too, or a consumer reading only
        summary.json indexes a diag the phase itself refused."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1")
            bundle = os.path.join(d, "bundle")
            os.makedirs(bundle)
            with open(os.path.join(bundle, "fcvm"), "w") as handle:
                handle.write("changed after sealing\n")
            with open(os.path.join(bundle, "MANIFEST.sha256"), "w") as handle:
                handle.write("0" * 64 + "  fcvm\n")
            env["REQBENCH_RUNTIME_BUNDLE"] = bundle
            result = self._diag(env)
            self.assertNotEqual(result.returncode, 0, result.stdout)
            summary = self._diag_summary(env)
            self.assertIs(summary["passed"], False)
            self.assertIs(summary["runtime_bundle_intact"], False)
            self.assertEqual(summary["violations"], [],
                             "the renders themselves were fine; the bundle was not")

    def test_the_summary_names_the_snapshot_generation_it_diagnosed(self):
        """campaign_summary binds a diag to the cell it sits beside through
        the snapshot generation; the summary must carry the identity the
        run's provenance carries."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1")
            config = os.path.join(d, "data", "snapshots", "tag-under-test", "config.json")
            with open(config, "rb") as handle:
                config_sha256 = hashlib.sha256(handle.read()).hexdigest()
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stderr[-2000:])
            summary = self._diag_summary(env)
            self.assertEqual(summary["snapshot_generation_id"],
                             "12345678-1234-4234-8234-123456789abc")
            self.assertEqual(summary["snapshot_config_sha256"], config_sha256)
            self.assertIs(summary["runtime_bundle_intact"], True)

    def test_the_summary_names_the_sealed_runtime_it_ran_from(self):
        """A diag is evidence about a run only when it executed that run's
        sealed code. campaign_summary binds the two on the bundle hash the
        run records (reqbench.py's meta runtime_bundle_sha256, the sha256 of
        the staged bundle's MANIFEST.sha256), so the summary has to carry the
        same value under the same name. runtime_bundle_intact says only that
        the bundle did not change under the phase, not which bundle it was.
        """
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1")
            bundle = os.path.join(d, "bundle")
            os.makedirs(bundle)
            sealed = os.path.join(bundle, "reqbench.sh")
            with open(sealed, "w") as handle:
                handle.write("# the sealed copy this phase ran from\n")
            with open(sealed, "rb") as handle:
                sealed_sha256 = hashlib.sha256(handle.read()).hexdigest()
            manifest = os.path.join(bundle, "MANIFEST.sha256")
            with open(manifest, "w") as handle:
                handle.write(f"{sealed_sha256}  reqbench.sh\n")
            with open(manifest, "rb") as handle:
                bundle_sha256 = hashlib.sha256(handle.read()).hexdigest()
            env["REQBENCH_RUNTIME_BUNDLE"] = bundle
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stderr[-2000:])
            summary = self._diag_summary(env)
            self.assertIs(summary["runtime_bundle_intact"], True)
            self.assertEqual(summary["runtime_bundle_sha256"], bundle_sha256)

    def test_a_diag_that_ran_outside_a_staged_bundle_names_no_runtime(self):
        """No staged bundle, no bundle identity: the summary records null
        rather than a hash it does not have, and campaign_summary refuses a
        diag that names none instead of reading it as the run's."""
        with tempfile.TemporaryDirectory() as d:
            env, _state_dir = self._diag_fixture(d, reps="1")
            self.assertNotIn("REQBENCH_RUNTIME_BUNDLE", env)
            result = self._diag(env)
            self.assertEqual(result.returncode, 0, result.stderr[-2000:])
            summary = self._diag_summary(env)
            self.assertIn("runtime_bundle_sha256", summary)
            self.assertIsNone(summary["runtime_bundle_sha256"])


class HostCdpQuietGate(unittest.TestCase):
    """hostcdp.sh shares reqbench's SETTLE_WAIT_SECS quiet-gate knob.

    The Makefile runs the host baseline right after `build`, so its tighter
    1.0 gate is even easier for the chain to trip on its own wake.
    """

    SH = os.path.join(HERE, "hostcdp.sh")

    @staticmethod
    def producer_contract_env(directory):
        runtime = os.path.join(directory, "runtime")
        os.makedirs(runtime)
        payload = os.path.join(runtime, "payload")
        with open(payload, "w") as handle:
            handle.write("sealed\n")
        payload_digest = hashlib.sha256(b"sealed\n").hexdigest()
        manifest = os.path.join(runtime, "REQBENCH_MANIFEST.sha256")
        with open(manifest, "w") as handle:
            handle.write(f"{payload_digest}  payload\n")
        with open(manifest, "rb") as handle:
            runtime_identity = hashlib.sha256(handle.read()).hexdigest()
        return {
            "COMPARISON_LABEL": "quiet-gate",
            "CPU_BUDGET": "unlimited",
            "CONTAINER_OWNER_TOKEN": "1" * 32,
            "REQBENCH_RUNTIME_MANIFEST": manifest,
            "REQBENCH_RUNTIME_BUNDLE_SHA256": runtime_identity,
        }

    def test_the_gate_reads_a_leading_zero_window_as_decimal(self):
        # Same octal trap as reqbench's guard_quiet (CodeRabbit on #865):
        # "08" must be an eight-second window, not a bash arithmetic error.
        with tempfile.TemporaryDirectory() as d:
            binx = os.path.join(d, "bin")
            os.makedirs(binx)
            loadavg = os.path.join(d, "loadavg")
            with open(loadavg, "w") as f:
                f.write("9.99 0 0 1/1 1\n")
            stubs = {
                "pgrep": "#!/bin/bash\necho 0\nexit 1\n",
                "podman": ("#!/bin/bash\n"
                           "if [ \"${1:-}\" = image ]; then "
                           f"echo sha256:{'a' * 64}; exit 0; fi\n"
                           "if [ \"${1:-}\" = container ] "
                           "&& [ \"${2:-}\" = exists ]; then exit 1; fi\n"
                           "exit 7\n"),
            }
            for name, body in stubs.items():
                path = os.path.join(binx, name)
                with open(path, "w") as f:
                    f.write(body)
                os.chmod(path, 0o755)
            env = dict(os.environ)
            env.update(
                PATH=binx + os.pathsep + env["PATH"],
                LOADAVG_FILE=loadavg,
                SETTLE_WAIT_SECS="08",
                ALLOW_BUSY="0",
                RESULTS=os.path.join(d, "results"),
            )
            env.pop("CPUS", None)
            env.pop("CORPUS_EXTRA_RUNTIME_MANIFEST", None)
            env.pop("CORPUS_EXTRA_RUNTIME_BUNDLE_SHA256", None)
            env.pop("SOURCE_REVISION", None)
            env.update(self.producer_contract_env(d))
            helper = subprocess.Popen(
                ["bash", "-c",
                 f'sleep 2; printf "0.10 0 0 1/1 1\\n" > {loadavg}'],
            )
            try:
                result = subprocess.run(
                    ["bash", self.SH], env=env,
                    capture_output=True, text=True, timeout=60,
                )
            finally:
                helper.wait(timeout=10)
            self.assertNotIn("value too great for base", result.stderr)
            self.assertIn("8s window", result.stderr)
            self.assertNotIn("REFUSING", result.stderr)
            self.assertNotEqual(result.returncode, 3, result.stderr)

    def test_the_gate_settles_with_the_same_knob(self):
        with tempfile.TemporaryDirectory() as d:
            binx = os.path.join(d, "bin")
            os.makedirs(binx)
            loadavg = os.path.join(d, "loadavg")
            with open(loadavg, "w") as f:
                f.write("9.99 0 0 1/1 1\n")
            stubs = {
                # No firecrackers; the load fixture is the only busy signal.
                "pgrep": "#!/bin/bash\necho 0\nexit 1\n",
                # Failing the container start right after the gate keeps the
                # test to the gate itself; exit 7 is distinguishable from the
                # gate's refusal exit 3.
                "podman": ("#!/bin/bash\n"
                           "if [ \"${1:-}\" = image ]; then "
                           f"echo sha256:{'a' * 64}; exit 0; fi\n"
                           "if [ \"${1:-}\" = container ] "
                           "&& [ \"${2:-}\" = exists ]; then exit 1; fi\n"
                           "exit 7\n"),
            }
            for name, body in stubs.items():
                path = os.path.join(binx, name)
                with open(path, "w") as f:
                    f.write(body)
                os.chmod(path, 0o755)
            env = dict(os.environ)
            env.update(
                PATH=binx + os.pathsep + env["PATH"],
                LOADAVG_FILE=loadavg,
                SETTLE_WAIT_SECS="30",
                ALLOW_BUSY="0",
                RESULTS=os.path.join(d, "results"),
            )
            env.pop("CPUS", None)
            env.pop("CORPUS_EXTRA_RUNTIME_MANIFEST", None)
            env.pop("CORPUS_EXTRA_RUNTIME_BUNDLE_SHA256", None)
            env.pop("SOURCE_REVISION", None)
            env.update(self.producer_contract_env(d))
            helper = subprocess.Popen(
                ["bash", "-c",
                 f'sleep 2; printf "0.10 0 0 1/1 1\\n" > {loadavg}'],
            )
            try:
                result = subprocess.run(
                    ["bash", self.SH], env=env,
                    capture_output=True, text=True, timeout=60,
                )
            finally:
                helper.wait(timeout=10)
            self.assertIn("settling", result.stderr)
            self.assertIn("9.99", result.stderr)
            self.assertNotIn("REFUSING", result.stderr)
            self.assertNotEqual(result.returncode, 3, result.stderr)

    def test_an_unreadable_loadavg_file_fails_closed(self):
        """RED BEFORE THE FIX: with LOADAVG_FILE missing or empty, `cut`
        fails inside the `until quiet_sample` condition where set -e is
        suppressed, `la` comes back empty, awk reads the empty string as 0,
        and the gate passes without ever evaluating host load. A mistyped
        override then starts the container (stub exit 7 here) instead of
        refusing. The script must exit 2 before reaching podman."""
        for fixture in ("missing", "empty"):
            with self.subTest(fixture=fixture), \
                    tempfile.TemporaryDirectory() as d:
                binx = os.path.join(d, "bin")
                os.makedirs(binx)
                loadavg = os.path.join(d, "loadavg")
                if fixture == "empty":
                    open(loadavg, "w").close()
                stubs = {
                    "pgrep": "#!/bin/bash\necho 0\nexit 1\n",
                    # Reaching podman means the gate passed; exit 7 is
                    # distinguishable from the validation refusal exit 2.
                    "podman": "#!/bin/bash\nexit 7\n",
                }
                for name, body in stubs.items():
                    path = os.path.join(binx, name)
                    with open(path, "w") as f:
                        f.write(body)
                    os.chmod(path, 0o755)
                env = dict(os.environ)
                env.update(
                    PATH=binx + os.pathsep + env["PATH"],
                    LOADAVG_FILE=loadavg,
                    ALLOW_BUSY="0",
                    RESULTS=os.path.join(d, "results"),
                )
                env.pop("CPUS", None)
                env.pop("CORPUS_EXTRA_RUNTIME_MANIFEST", None)
                env.pop("CORPUS_EXTRA_RUNTIME_BUNDLE_SHA256", None)
                env.pop("SOURCE_REVISION", None)
                env.update(self.producer_contract_env(d))
                result = subprocess.run(
                    ["bash", self.SH], env=env,
                    capture_output=True, text=True, timeout=60,
                )
                self.assertEqual(
                    result.returncode, 2,
                    f"gate did not fail closed: rc={result.returncode} "
                    f"stderr={result.stderr[-800:]}")
                self.assertIn(loadavg, result.stderr)


class SustainedRateUncertainty(unittest.TestCase):
    """The throughput HEADLINE must carry uncertainty, like everything else here.

    RED BEFORE THE FIX: `analyse_throughput`'s sustained block emitted
    `achieved_rps` as a bare `len(done)/dur` quotient — no `rate_ci` key existed
    anywhere in corrected.json — and the only `boot_ci` call in that block was
    spent on latency, while the BURST path immediately above it does bootstrap its
    rate (it can: bursts are replicated 5x). `analyze.py` also had no binomial
    function at all (`grep`: zero hits), so "462/462 completed" was quoted bare
    sixteen lines after the paragraph that forbids exactly that.
    """

    def test_sustained_reports_a_rate_interval_and_a_binomial_bound(self):
        import analyze

        with tempfile.TemporaryDirectory() as d:
            os.makedirs(os.path.join(d, "samples"))
            t0 = 1000.0
            dur = 60.0
            with open(os.path.join(d, "samples", "bursts.jsonl"), "w") as f:
                f.write(json.dumps({"phase": "sustained-meta", "cell": "file-4k",
                                    "rate": 8, "launched": 100, "skipped": 0,
                                    "t0": t0, "t1": t0 + dur}) + "\n")
            recs = [{"phase": "sust-r8", "arm": "file-4k", "ok": True,
                     "total_ms": 600.0, "t0_ts": t0 + i * (dur / 99)}
                    for i in range(98)]
            out: dict = {}
            analyze.analyse_throughput(d, recs, out)
            v = out["sustained"]["file-4k/target=8rps"]
            self.assertIsNotNone(v["rate_ci"], "the rate must carry an interval")
            self.assertEqual(len(v["rate_ci"]), 2)
            self.assertIn("sub-window", v["rate_ci_basis"])
            lo, hi = v["incomplete_rate_ci"]
            self.assertGreater(hi, 0.0, "2/100 incomplete is not a 0% failure rate")
            exp = reqanalyze.clopper_pearson(2, 100)
            self.assertAlmostEqual(lo, exp[0], places=9)
            self.assertAlmostEqual(hi, exp[1], places=9)


class DocLint(unittest.TestCase):
    """The docs ARE the deliverable, so their numbers get the same gate as the code.

    AGENTS.md's own Deliverables rule 3: "Every figure traceable to a raw record —
    cite the json file (and the cell)." Nothing enforced that, which is how two
    rounds of review walked past a CP bound the repo's own function contradicts
    and a refuted percentage still published as a finding.
    """

    def _read(self, name):
        with open(os.path.join(HERE, name)) as f:
            return f.read()

    def _corrected(self):
        with open(os.path.join(HERE, "results", "20260808-corrected", "corrected.json")) as f:
            return json.load(f)

    def test_every_binomial_bound_matches_reqanalyze_clopper_pearson(self):
        """RED BEFORE THE FIX: REVIEW.md L32 said "At 0/200 the CP upper bound is
        1.5%". `reqanalyze.clopper_pearson(0, 200)` gives [0.000%, 1.828%]; 1.5% is
        the ONE-sided bound (1 - 0.05**(1/200) = 1.487%) while L48 declares the
        convention as "Clopper-Pearson, 95%, two-sided". Six of the file's seven
        bounds reproduce exactly — which is itself the proof the convention is
        two-sided. reqanalyze.py's own docstring carried a second one: "0/426 is
        [0, 0.70%]" against 0.862% computed by the function 80 lines below it.
        """
        import re

        bad = []
        for name in ("REVIEW.md", "reqanalyze.py"):
            flat = re.sub(r"\s+", " ", self._read(name))
            claims = [
                (int(m.group(1)), int(m.group(2)), m.group(3), m.group(4), m.group(0))
                for m in re.finditer(
                    r"(\d+)/(\d+)\b[^\[\]]{0,80}?\[\s*([\d.]+)\s*%?\s*,\s*([\d.]+)\s*%\s*\]",
                    flat)
            ]
            claims += [
                (int(m.group(1)), int(m.group(2)), None, m.group(3), m.group(0))
                for m in re.finditer(
                    r"(\d+)/(\d+)\s+the CP upper bound is\s+([\d.]+)\s*%", flat)
            ]
            self.assertTrue(claims, f"{name}: the lint matched nothing — it is vacuous")
            for k, n, q_lo, q_hi, raw in claims:
                lo, hi = reqanalyze.clopper_pearson(k, n)
                for quoted, computed in ((q_lo, 100 * lo), (q_hi, 100 * hi)):
                    if quoted is None:
                        continue
                    dec = len(quoted.split(".")[1]) if "." in quoted else 0
                    tol = 0.5 * 10 ** -dec + 1e-9
                    if abs(float(quoted) - computed) > tol:
                        bad.append(f"{name}: {raw!r} -> {k}/{n} is "
                                   f"[{100 * lo:.3f}%, {100 * hi:.3f}%], "
                                   f"quoted {quoted}%")
        self.assertEqual(bad, [], "\n".join(bad))

    def test_agents_md_jpeg_figures_match_the_record_run(self):
        """RED BEFORE THE FIX: AGENTS.md L95 published "JPEG q80 measured −40%
        screenshot, −21% whole request in-VM" while REVIEW.md marks exactly that
        claim **REFUTED AS STATED** and corrected.json says screenshot_ms pct
        −28.81 and artifact_ms pct −8.34. Both numbers on that line are
        contradicted by the record run, and the AGENTS.md REFUTED list — whose own
        preamble says it "now points at [REVIEW.md] rather than contradicting it"
        — omitted the claim entirely.
        """
        import re

        text = self._read("AGENTS.md")
        m = re.search(r"JPEG q80 measured\s+(.+?)\n-", text, re.S)
        self.assertIsNotNone(m, "the JPEG bullet moved; update this lint")
        # Only the CLAIM, not the marked history. A refuted number quoted behind
        # "used to read" IS the refutation and must stay; an unmarked one is the
        # defect. That distinction is the whole point of the AGENTS.md/REVIEW.md
        # reconciliation.
        seg = m.group(1).split("used to read")[0]
        self.assertIn("corrected.json", m.group(1), "the figures must cite their record")
        pcts = {round(float(x), 1) for x in re.findall(r"[-−]([\d.]+)%", seg)}
        sf = self._corrected()["screenshot_format"]
        want = {round(abs(sf["screenshot_ms"]["pct"]), 1),
                round(abs(sf["artifact_ms"]["pct"]), 1)}
        self.assertFalse(pcts & {40.0, 21.0},
                         f"refuted figures still published: {pcts & {40.0, 21.0}}")
        self.assertTrue(want <= pcts,
                        f"AGENTS.md says {sorted(pcts)}, corrected.json says {sorted(want)}")
        self.assertIn("REFUTED AS STATED", text,
                      "the REFUTED list must carry this claim, per its own preamble")

    def test_every_path_cited_in_a_doc_table_is_committed(self):
        """RED BEFORE THE FIX: the CDP-handshake table cited
        `scratchpad/cb/*.jsonl`, `scratchpad/cb/vmlogs/clone-*.log` and
        `results/20260808-corrected/requests/*.log`. `git ls-tree` shows zero
        `scratchpad` entries — the directory is not in the tree at all — and
        `results/` is gitignored except for the nine committed files, which do not
        include a `requests/` directory. AGENTS.md Deliverables rule 3 requires
        every figure to be traceable to a raw record.
        """
        import fnmatch
        import re

        root = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=HERE,
                              capture_output=True, text=True, check=True).stdout.strip()
        tracked = subprocess.run(["git", "ls-files"], cwd=root, capture_output=True,
                                 text=True, check=True).stdout.split()
        # A raw record kept in ejc3/fcvm-bench-records is listed by its manifest.
        tracked += records.listed()
        here_rel = os.path.relpath(HERE, root)
        bad = []
        for name in ("AGENTS.md", "REVIEW.md"):
            for line in self._read(name).splitlines():
                if not line.lstrip().startswith("|"):
                    continue
                for cited in re.findall(r"`([^`]*/[^`]*)`", line):
                    cited = cited.strip()
                    if not re.search(r"\.\w+$", cited):
                        continue
                    # Cites are written relative to the repo root OR to this
                    # directory; both are legitimate, neither is "uncommitted".
                    pats = (cited, f"{here_rel}/{cited}")
                    if not any(fnmatch.fnmatch(t, p) for t in tracked for p in pats):
                        bad.append(f"{name}: table cites {cited!r}, not in git ls-files")
        self.assertEqual(bad, [], "\n".join(bad))

    def test_the_readme_healthcheck_verification_actually_fails(self):
        """RED BEFORE THE FIX: the README's verification step was
        `podman inspect ... --format '{{json .HealthCheck}}'` followed by the prose
        "This must print the Test array, not `null`" — exit 0 whichever it printed.
        "Must" is an instruction to a human, inside a block designed to be pasted.
        `reqbench.sh` already has the hard gate for its own path, but bench.sh —
        the harness `make bench-chromium` runs — has no podman build, no
        `--format docker` and no healthcheck check at all, so on that route this
        non-failing line is the ENTIRE verification that the golden snapshot will
        freeze a WARM browser rather than a cold one.
        """
        import re

        for name in ("README.md", "AGENTS.md"):
            text = self._read(name)
            cmds = [c for c in re.split(r"\n(?!\s)", text.replace("\\\n", " "))
                    if "HealthCheck" in c and "podman" in c]
            self.assertTrue(cmds, f"{name}: no healthcheck verification found")
            with tempfile.TemporaryDirectory() as d:
                binx = os.path.join(d, "bin")
                os.makedirs(binx)
                with open(os.path.join(binx, "podman"), "w") as f:
                    f.write("#!/bin/bash\necho null\n")   # the OCI-drop outcome
                os.chmod(os.path.join(binx, "podman"), 0o755)
                env = dict(os.environ, PATH=binx + os.pathsep + os.environ["PATH"])
                for c in cmds:
                    snippet = "\n".join(
                        ln for ln in c.splitlines()
                        if ln.strip() and not ln.lstrip().startswith(("#", "`", ">"))
                    )
                    if not snippet.strip():
                        continue
                    r = subprocess.run(["bash", "-c", snippet], env=env,
                                       capture_output=True, text=True, timeout=60)
                    self.assertNotEqual(
                        r.returncode, 0,
                        f"{name}: the verification exits 0 on a MISSING healthcheck "
                        f"(fcvm treats a missing healthcheck as a PASS, so the golden "
                        f"snapshot would fire on a cold browser).\n{snippet}")

    # Corpus provenance. The report is hand-authored, so nothing between a
    # results directory and a figure in the text checks that the directory
    # can still be quoted. These two lints do: every corpus record a doc
    # cites is DNS-verified or cited as withdrawn, and every corpus figure
    # in a ladder or mix table is a value from a verified record.

    CORPUS_DOCS = (
        "README.md", "AGENTS.md", "REVIEW.md",
        "report/README.md", "report/shared-nothing-renders.html",
    )
    RESULTS_CITE = re.compile(r"results/([A-Za-z0-9][A-Za-z0-9_.*\-]*)(…?)")

    def _results(self):
        return os.path.join(HERE, "results")

    def _committed_results(self):
        """Basenames of the committed results entries, and the committed
        files under each, from git ls-files (a directory on disk but not
        in git is not a record) and the manifests of the raw records kept
        in ejc3/fcvm-bench-records."""
        out = subprocess.run(["git", "ls-files", "--", "results"], cwd=HERE,
                             capture_output=True, text=True, check=True).stdout
        moved = [os.path.relpath(os.path.join(records.REPO, p), HERE)
                 for p in records.listed("bench/chromium/results/")]
        files = {}
        for path in out.split() + moved:
            parts = path.split("/")
            if len(parts) < 2:
                continue
            files.setdefault(parts[1], set()).add("/".join(parts[2:]))
        self.assertTrue(files, "git ls-files found nothing under results/")
        return files

    def _doc_units(self, name):
        """The citing units of a doc: HTML is one paragraph or row per line;
        Markdown paragraphs span lines, so they are split on blank lines."""
        text = self._read(name)
        if name.endswith(".html"):
            # A record path carries <wbr> line-break hints between its parts;
            # without removing them no citation of that form is read at all.
            return text.replace("<wbr>", "").splitlines()
        return re.split(r"\n\s*\n", text)

    def _cell_urls(self, run):
        path = os.path.join(self._results(), run, "analysis.json")
        if not records.exists(path):
            return None
        cell = records.read_json(path).get("cell") or {}
        return [u.strip() for u in str(cell.get("url") or "").split(",") if u.strip()]

    def _needs_resolver(self, run):
        urls = self._cell_urls(run)
        return bool(urls) and any(
            reqanalyze.url_needs_resolver(u) is not False for u in urls)

    def _is_withdrawn(self, run):
        return os.path.lexists(
            os.path.join(self._results(), run, campaign_summary.WITHDRAWN_MARKER))

    def _verified_cell(self, run):
        """load_cell's cell for a committed run, or the RunError text.

        A run whose replay logs are kept in ejc3/fcvm-bench-records
        (external-logs.json) is fully verified when FCVM_BENCH_RECORDS names a
        checkout. Without one (CI), campaign_summary refuses it as NOT
        VERIFIED, and the lint reads every other record of it with
        replay_logs=False: the figures it checks are in analysis.json, and the
        logs' sha256 stays the index's to check where the logs are."""
        run_dir = os.path.join(self._results(), run)
        try:
            cell, _sources = campaign_summary.load_cell(run_dir)
        except campaign_summary.RunError as error:
            if not (
                "NOT VERIFIED" in str(error)
                and not os.environ.get(campaign_summary.RECORDS_ENV)
                and os.path.isfile(os.path.join(run_dir, campaign_summary.EXTERNAL_LOGS))
            ):
                return None, str(error)
            try:
                cell, _sources = campaign_summary.load_cell(run_dir, replay_logs=False)
            except campaign_summary.RunError as second:
                return None, str(second)
        return cell, None

    def _resolve_cite(self, token, ellipsis, names):
        if "*" in token:
            import fnmatch
            return sorted(n for n in names if fnmatch.fnmatch(n, token))
        if token in names:
            return [token]
        if ellipsis or not re.search(r"\.\w+$", token):
            return sorted(n for n in names if n.startswith(token))
        return []

    def test_every_corpus_record_cited_by_the_report_is_dns_verified_or_withdrawn(self):
        """RED BEFORE THE FIX: report/README.md, REVIEW.md and the HTML cited
        results/reqbench-20260816-*-corpus, results/cpuprobe-20260816 and
        results/campaign-20260816-summary.json as the record behind the
        695.7 ms headline and the 2/4/8 vCPU ladder. Every one of those
        runs measured the 14-hostname corpus with guest_dns null and no
        dns-evidence.json: pasta redirected the guest's port 53 to the
        host's own resolver (fixed in fcvm 90733b854e, which none of their
        source_revisions contain), so the corpus resolved on the live
        internet. campaign-20260816-summary.json is hand-written (no
        generated_from) and says publishable: true for all of them.

        Observed on that tree (origin/main docs, results and
        campaign_summary.py, no WITHDRAWN markers, these tests):
        AssertionError: Lists differ: ['report/README.md: cites corpus
        record results/reqbench-20260816-080703-corpus, which
        campaign_summary refuses: .../analysis.json cell has no engine;
        re-run reqanalyze', ...] != []  (35 findings: 15 in report/README.md,
        20 in the HTML). With the markers in place and the docs unmodified
        the same test reports 'cites withdrawn results/... without saying
        so' and 'cites results/campaign-20260816-summary.json, which
        campaign_summary did not generate' instead.

        The rule: a corpus record (a cell whose URL needs a resolver) a
        doc cites must load through campaign_summary.load_cell with
        dns_verdict clean, or carry a WITHDRAWN marker and be cited on a
        line that says so; the same holds for every committed corpus
        record whether or not a doc cites it; a cited campaign index must
        be campaign_summary output whose cells are all clean and whose
        generated_from hashes match the committed bytes; and a cpuprobe
        curated record whose source_run is withdrawn is withdrawn too.
        """
        self.maxDiff = None
        files = self._committed_results()
        names = set(files)
        bad = []
        seen = {"withdrawn": 0, "verified": 0, "cited": {}}

        for name in self.CORPUS_DOCS:
            for unit in self._doc_units(name):
                bad.extend(self._citation_findings(name, unit, files, seen))

        for run in sorted(names):
            bad.extend(self._check_committed_run(run, seen))

        self.assertEqual(bad, [], "\n".join(bad))
        for name in ("report/README.md", "report/shared-nothing-renders.html"):
            self.assertTrue(seen["cited"].get(name),
                            f"{name}: the lint matched no results/ citation; it is vacuous")
        self.assertTrue(seen["withdrawn"], "no withdrawn corpus record was examined")
        self.assertTrue(seen["verified"], "no DNS-verified corpus record was examined")

    def _citation_findings(self, name, unit, files, seen):
        """Findings for every results/ citation in one doc unit. A token
        that resolves to no committed record is itself a finding: it names
        a record nobody can open, and skipping it left the doc green on
        the strength of its other citations."""
        names = set(files)
        bad = []
        for token, ellipsis in self.RESULTS_CITE.findall(unit):
            if token.startswith("campaign-") and token.endswith(".json"):
                bad.extend(self._check_cited_index(name, token, unit, files))
                continue
            runs = self._resolve_cite(token.rstrip("/"), ellipsis, names)
            if not runs:
                bad.append(f"{name}: cites results/{token}{ellipsis}, which resolves "
                           f"to no committed record: {unit.strip()[:160]!r}")
                continue
            for run in runs:
                seen["cited"][name] = seen["cited"].get(name, 0) + 1
                bad.extend(self._check_cited_run(name, run, unit, seen))
        return bad

    def test_a_citation_that_resolves_to_no_committed_record_is_a_finding(self):
        """RED BEFORE THE FIX: a results/ token that matched no committed
        entry produced no finding (_resolve_cite returned [] and the loop
        over it ran zero times; _check_cited_index returned [] for a
        missing file), so a misspelled or deleted citation left the doc
        green on the strength of its other citations, and the vacuity
        guard, which only counts citations that resolved, never noticed.
        Observed on that tree: AssertionError: 0 != 1 : 'see
        results/reqbench-20260899-000000-corpus/analysis.json' produced
        no finding (and the same for a glob, a prefix with an ellipsis
        and a campaign index).

        The rule: a citation that resolves to no committed record is a
        finding, whether it is a run id, a prefix, a glob or a campaign
        index; a citation of a committed record is unchanged.
        """
        files = self._committed_results()
        seen = {"withdrawn": 0, "verified": 0, "cited": {}}
        for unit in ("see results/reqbench-20260899-000000-corpus/analysis.json",
                     "the results/reqbench-20260899-* runs",
                     "results/reqbench-20260899… (three runs)",
                     "indexed in results/campaign-20260899-summary.json"):
            with self.subTest(unit=unit):
                bad = self._citation_findings("report/README.md", unit, files, seen)
                self.assertEqual(len(bad), 1, f"{unit!r} produced {bad or 'no finding'}")
                self.assertIn("no committed record", bad[0])
        control = "results/reqbench-20260830-171007-corpus/analysis.json (verified)"
        self.assertEqual(self._citation_findings("report/README.md", control, files, seen), [])
        self.assertEqual(seen["verified"], 1, "the control citation was not checked")

    def _check_cited_run(self, name, run, unit, seen):
        if self._is_withdrawn(run):
            seen["withdrawn"] += 1
            if "withdrawn" not in unit.lower():
                return [f"{name}: cites withdrawn results/{run} without saying so: "
                        f"{unit.strip()[:160]!r}"]
            return []
        if not self._needs_resolver(run):
            return []
        cell, error = self._verified_cell(run)
        if cell is None:
            return [f"{name}: cites corpus record results/{run}, which campaign_summary "
                    f"refuses: {error}"]
        if cell["dns_verdict"] != "clean":
            return [f"{name}: cites corpus record results/{run} with dns_verdict "
                    f"{cell['dns_verdict']!r}, not clean"]
        seen["verified"] += 1
        return []

    def _check_committed_run(self, run, seen):
        results = self._results()
        names = set(os.listdir(os.path.join(results, run))) if os.path.isdir(os.path.join(results, run)) else set()
        names |= {os.path.basename(p) for p in records.listed(f"bench/chromium/results/{run}/")}
        curated = sorted(p for p in names if re.fullmatch(r"cpuprobe-.*-curated\.json", p))
        if curated:
            for entry in curated:
                record = records.read_json(os.path.join(results, run, entry))
                source = os.path.basename(str(record.get("source_run") or ""))
                if source in os.listdir(results) and self._is_withdrawn(source) \
                        and not self._is_withdrawn(run):
                    return [f"results/{run}/{entry}: source_run results/{source} is "
                            f"withdrawn but results/{run} carries no WITHDRAWN marker"]
            return []
        if not self._needs_resolver(run):
            return []
        if self._is_withdrawn(run):
            seen["withdrawn"] += 1
            return []
        cell, error = self._verified_cell(run)
        if cell is None:
            return [f"results/{run}: corpus record that is neither withdrawn nor "
                    f"loadable: {error}"]
        if cell["dns_verdict"] != "clean":
            return [f"results/{run}: corpus record with dns_verdict "
                    f"{cell['dns_verdict']!r} and no WITHDRAWN marker"]
        seen["verified"] += 1
        return []

    def _check_cited_index(self, name, token, unit, files):
        path = os.path.join(self._results(), token)
        if not os.path.isfile(path):
            return [f"{name}: cites results/{token}, which resolves to no committed "
                    f"record: {unit.strip()[:160]!r}"]
        with open(path) as f:
            index = json.load(f)
        generated = index.get("generated_from") if isinstance(index, dict) else None
        cells = index.get("cells") if isinstance(index, dict) else None
        if not isinstance(generated, list) or not isinstance(cells, list):
            if "withdrawn" in unit.lower():
                return []
            return [f"{name}: cites results/{token}, which campaign_summary did not "
                    f"generate (no generated_from/cells), as a record: "
                    f"{unit.strip()[:160]!r}"]
        bad = []
        for cell in cells:
            run = os.path.basename(str(cell.get("run_dir") or ""))
            if run not in files or self._is_withdrawn(run):
                bad.append(f"{name}: results/{token} cell names results/{run}, "
                           "which is missing or withdrawn")
            if cell.get("dns_verdict") != "clean":
                bad.append(f"{name}: results/{token} cell for results/{run} has "
                           f"dns_verdict {cell.get('dns_verdict')!r}")
        for entry in generated:
            parts = str(entry.get("path") or "").split("/")
            anchors = [i for i, part in enumerate(parts) if part in files]
            run = parts[anchors[-1]] if anchors else ""
            rel = "/".join(parts[anchors[-1] + 1:]) if anchors else ""
            committed = os.path.join(self._results(), run, rel)
            path = str(entry.get("path") or "")
            if re.match(r"[\w.-]+/[\w.-]+@[0-9a-f]{40}:", path):
                # A log kept in the records repository: the run's pointer must
                # name this commit, path and sha256 (campaign_summary read it there).
                pointer_path = os.path.join(self._results(), run, campaign_summary.EXTERNAL_LOGS)
                pointed = None
                if os.path.isfile(pointer_path):
                    with open(pointer_path) as f:
                        pointer = json.load(f)
                    for entry_name, ext in pointer.get("files", {}).items():
                        if path == f"{pointer.get('repository')}@{ext.get('commit')}:{ext.get('path')}":
                            pointed = ext
                if pointed is None or pointed.get("sha256") != entry.get("sha256"):
                    bad.append(f"{name}: results/{token} generated_from names {path}, "
                               f"which results/{run}/{campaign_summary.EXTERNAL_LOGS} does not point at "
                               "with that sha256")
                continue
            if run not in files or rel not in files[run]:
                bad.append(f"{name}: results/{token} generated_from names "
                           f"results/{run}/{rel}, not committed")
                continue
            digest = hashlib.sha256(records.read_bytes(committed)).hexdigest()
            if digest != entry.get("sha256"):
                bad.append(f"{name}: results/{token} generated_from sha256 for "
                           f"results/{run}/{rel} does not match the committed file")
        return bad

    # Tables that name a vCPU ladder or a cdp headline column carry corpus
    # figures; every number in them must come from a verified record.

    def _verified_runs(self):
        """Every committed reqbench run that campaign_summary accepts with
        dns_verdict clean."""
        runs = []
        for run in sorted(self._committed_results()):
            if not run.startswith("reqbench-") or self._is_withdrawn(run):
                continue
            cell, _error = self._verified_cell(run)
            if cell is None or cell["dns_verdict"] != "clean":
                continue
            runs.append(run)
        return runs

    def _verified_values(self):
        """Every median/lo/hi in every committed analysis.json that
        campaign_summary accepts with dns_verdict clean."""
        values = set()
        runs = self._verified_runs()
        for run in runs:
            values |= self._record_values(run)
        return values, runs

    def _record_values(self, run):
        """Every median, mean, lo and hi under arms and per_url of a committed
        run's analysis.json. The means are the CPU figures (request_cpu_ms),
        which the analyzer publishes as a mean with its interval."""
        values = set()
        analysis = records.read_json(os.path.join(self._results(), run, "analysis.json"))

        def walk(node):
            if isinstance(node, dict):
                for key in ("median", "mean", "lo", "hi"):
                    v = node.get(key)
                    if isinstance(v, (int, float)) and not isinstance(v, bool):
                        values.add(float(v))
                for v in node.values():
                    walk(v)
            elif isinstance(node, list):
                for v in node:
                    walk(v)
        walk(analysis.get("arms"))
        walk(analysis.get("per_url"))
        return values | self._ack_values(run)

    def _ack_values(self, run):
        """The per-arm medians of fc-agent's restore phases and of the ACK time
        over a run's measured requests, from restore-ack.jsonl (restore_ack.py,
        which reads them out of the clone logs) joined to reqbench.jsonl by
        record_id. A run without the file contributes nothing."""
        path = os.path.join(self._results(), run, "restore-ack.jsonl")
        if not records.exists(path):
            return set()
        acks = [json.loads(line) for line in records.read_text(path).splitlines() if line.strip()][1:]
        by_id = {a["record_id"]: a["restore_ack"] for a in acks}
        rows = [json.loads(line) for line in records.read_text(
            os.path.join(self._results(), run, "reqbench.jsonl")).splitlines() if line.strip()][1:]
        samples = {}
        for r in rows:
            if r.get("warmup") is not False or not r.get("ok"):
                continue
            ack = by_id.get(r.get("record_id")) or {}
            phases = ack.get("guest_phases") if isinstance(ack.get("guest_phases"), dict) else {}
            for key, v in list(phases.items()) + [("ack_ms", ack.get("ack_ms"))]:
                if isinstance(v, (int, float)) and not isinstance(v, bool):
                    samples.setdefault((r.get("arm"), key), []).append(float(v))
        return {statistics.median(v) for v in samples.values()}

    def _blocking_values(self, run):
        """(headline, everything) for one committed run: blocking_ms
        medians, lo and hi of its render arms (cdp, cdp-fast, exec; not
        noop, whose ~41 ms is the same in every run by design). `headline`
        is the cdp arm's triple; `everything` adds the other render arms.

        Per-run only. No committed withdrawn record carries per_url (the
        reqanalyze that wrote results/reqbench-20260816-*-corpus and
        -20260814-042319-uffd had no per-URL summary, and the raw records
        live outside the tree), so the withdrawn per-URL medians the docs
        quote (www.elmundo.es 30,912 and 31,046 ms, from those raw
        records) are not in any set this lint can build and are not
        guarded by it. A per_url branch here would read nothing on every
        commit."""
        headline = set()
        everything = set()
        path = os.path.join(self._results(), run, "analysis.json")
        if not records.exists(path):
            return headline, everything
        analysis = records.read_json(path)
        for arm, group in (analysis.get("arms") or {}).items():
            if arm == "noop":
                continue
            blocking = group.get("blocking_ms") if isinstance(group, dict) else None
            if not isinstance(blocking, dict):
                continue
            for key in ("median", "lo", "hi"):
                v = blocking.get(key)
                if isinstance(v, (int, float)) and not isinstance(v, bool):
                    everything.add(float(v))
                    if arm == "cdp":
                        headline.add(float(v))
        return headline, everything

    def _withdrawn_values(self):
        """(headline, everything, runs) over every committed reqbench run
        whose directory carries a WITHDRAWN marker."""
        headline = set()
        everything = set()
        runs = []
        for run in sorted(self._committed_results()):
            if not run.startswith("reqbench-") or not self._is_withdrawn(run):
                continue
            if not records.exists(os.path.join(self._results(), run, "analysis.json")):
                continue
            runs.append(run)
            h, e = self._blocking_values(run)
            headline |= h
            everything |= e
        return headline, everything, runs

    SENTENCE = re.compile(r"(?<=[.!?])\s+")

    def _doc_sentences(self, name):
        """Sentences of a doc's units: each HTML line or Markdown paragraph
        split at sentence-ending punctuation followed by whitespace,
        whatever follows (a split only before a capital, backtick, bracket
        or tag left "695.7 ms at 4 vCPU. 2026-08-16 is the withdrawn
        series." as one sentence, and the word in the second half excused
        the figure in the first). A table (a Markdown block of | rows, an
        HTML <tr> line) stays whole: its header is what says withdrawn."""
        for unit in self._doc_units(name):
            if unit.lstrip().startswith(("|", "<tr")):
                yield unit
            else:
                yield from self.SENTENCE.split(unit)

    NUMBER = re.compile(r"(?<![\w.=-])(\d[\d,]*(?:\.\d+)?)(?![\w-])")
    RANGE = re.compile(
        r"(?<![\w.=-])(\d[\d,]*(?:\.\d+)?)\s*[–—-]\s*(\d[\d,]*(?:\.\d+)?)\s*(ms|s)\b")
    UNIT = re.compile(r"(?<![\w.=-])(\d[\d,]*(?:\.\d+)?)\s*(ms|s)\b")

    def _figures_in(self, cell_text, with_unit_flag=False):
        """(raw, value, unit_ms_multiplier, printed decimals) for every
        figure in a table cell, IN PRINTED ORDER.

        Ranges and unit-bearing numbers are matched first so the bare
        number pattern cannot claim their digits, and each consumed
        match is scrubbed to spaces of its own length, which keeps every
        offset comparable across the three passes. The results are then
        sorted by offset, because a caller asking for the figure nearest
        a phrase means the nearest printed one, not the one an earlier
        pattern happened to match first. with_unit_flag appends whether
        the figure carried a unit (ms/s)."""
        import html as html_mod

        text = html_mod.unescape(re.sub(r"<[^>]+>", " ", cell_text))
        text = text.replace(" ", " ")
        found = []

        def take(start, raw, unit, unit_bearing=True):
            value = float(raw.replace(",", ""))
            decimals = len(raw.split(".")[1]) if "." in raw else 0
            entry = (raw, value, 1000.0 if unit == "s" else 1.0, decimals)
            found.append(
                (start, entry + (unit_bearing,) if with_unit_flag else entry))

        def scrub(match):
            return " " * len(match.group(0))

        for m in self.RANGE.finditer(text):
            take(m.start(1), m.group(1), m.group(3))
            take(m.start(2), m.group(2), m.group(3))
        text = self.RANGE.sub(scrub, text)
        for m in self.UNIT.finditer(text):
            take(m.start(1), m.group(1), m.group(2))
        text = self.UNIT.sub(scrub, text)
        for m in self.NUMBER.finditer(text):
            raw = m.group(1)
            if "." in raw or float(raw.replace(",", "")) >= 100:
                take(m.start(1), raw, "ms", unit_bearing=False)
        return [entry for _start, entry in sorted(found, key=lambda f: f[0])]

    def _figure_tables(self, name):
        """(header, [cells...]) for every table in a doc whose header names
        a ladder or headline column, plus the verdict card's numbers."""
        text = self._read(name)
        tables = []
        if name.endswith(".html"):
            for body in re.findall(r"<table\b[^>]*>(.*?)</table>", text, re.S):
                rows = [re.findall(r"<t[hd][^>]*>(.*?)</t[hd]>", r, re.S)
                        for r in re.findall(r"<tr>(.*?)</tr>", body, re.S)]
                if rows:
                    tables.append((" | ".join(rows[0]), rows[1:]))
            # The card's own closing tag is the first `</div>` alone on its
            # line; each tile's closes on the tile's line.
            card = re.search(r'<div class="verdict">(.*?)\n</div>', text, re.S)
            if card:
                nums = re.findall(r'<span class="num">(.*?)</span>', card.group(1))
                tables.append(("verdict card", [["verdict"] + nums]))
        else:
            block = []
            for line in text.splitlines() + [""]:
                if line.strip().startswith("|"):
                    block.append(line)
                    continue
                if block:
                    from test_report_kitesurf import table_rows
                    rows = table_rows("\n".join(block))
                    if rows:
                        tables.append((" | ".join(rows[0]), rows[1:]))
                    block = []
        return [(h, rows) for h, rows in tables if self._is_figure_table(h, rows)]

    def _is_figure_table(self, header, rows):
        """A corpus table names a vCPU ladder or a cdp median in its header,
        or a cdp p50 column over rows keyed by vCPU count. The fixture
        ladder ("direct CDP p50" over run ids) is optimisation evidence
        under this document's own publication rule and is not one."""
        head = header.lower()
        if (head == "verdict card" or "vcpu" in head or "cdp median" in head
                or "screenshot median" in head):
            return True
        return "cdp p50" in head and any("vcpu" in row[0].lower() for row in rows if row)

    def test_the_verdict_card_check_reads_every_tile(self):
        """RED BEFORE THE FIX: _figure_tables cut the verdict card at the first
        `</div>` followed by a newline, which is the end of the FIRST tile, so
        only that tile's figure was checked and the CPU, prefetch and failure
        tiles were never compared with a record (found by a review of the
        2026-10-22 page: one of five tiles read)."""
        page = self._read("report/shared-nothing-renders.html")
        region = page[page.index('<div class="verdict">'):page.index('<nav class="toc"')]
        tiles = re.findall(r'<span class="num">(.*?)</span>', region)
        self.assertGreater(len(tiles), 1, "the verdict card has one tile; the check is vacuous")
        cards = [rows for header, rows in self._figure_tables("report/shared-nothing-renders.html")
                 if header == "verdict card"]
        self.assertEqual(len(cards), 1)
        self.assertEqual(cards[0][0][1:], tiles)

    def test_every_corpus_figure_in_the_ladder_is_a_verified_headline(self):
        """RED BEFORE THE FIX: report/README.md's ladder quoted 982.9, 695.7
        and 647.2 ms and the HTML's verdict card 695.7 ms, all medians of
        withdrawn runs (see the lint above). A grep for one literal would
        pass on 696 or 0.696 s and say nothing about the replacement, so
        the allowed set is built from the records at test time: every
        median, lo and hi in every committed analysis.json that
        campaign_summary.load_cell accepts with dns_verdict clean. Each
        figure in a vCPU or cdp-headline table must equal one of them at
        its printed precision (a value in seconds is compared times 1000).

        Observed on that tree: AssertionError: Lists differ:
        ["report/README.md: table 'guest vCPUs | cdp p50 | CI |
        Page.enable' quotes '776.3', which is no median, lo or hi of a
        verified record (reqbench-20260830-171007-corpus)", ...] != []
        (61 findings: 11 in report/README.md, 50 in the HTML).
        """
        import html as html_mod

        self.maxDiff = None
        values, runs = self._verified_values()
        self.assertTrue(values, "no DNS-verified record to draw figures from")
        bad = []
        checked = {}
        for name in ("report/README.md", "report/shared-nothing-renders.html"):
            tables = self._figure_tables(name)
            self.assertTrue(tables, f"{name}: no ladder or headline table; the lint is vacuous")
            for header, rows in tables:
                for row in rows:
                    # The verified figures this row quotes, in ms.
                    quoted = [value * scale for cell in row[1:]
                              for _, value, scale, decimals in self._figures_in(cell)
                              if any(abs(round(v / scale, decimals) - value) < 1e-9
                                     for v in values)]
                    for cell in row[1:]:
                        plain = html_mod.unescape(re.sub(r"<[^>]+>", " ", cell))
                        figures = self._figures_in(cell)
                        for raw, value, scale, decimals in figures:
                            checked[name] = checked.get(name, 0) + 1
                            # A speedup ("1.86\u00d7") is a Cloudflare published wall
                            # time over a verified median the same row quotes.
                            if f"{raw}\u00d7" in plain and any(
                                    abs(round(p / q, decimals) - value) < 1e-9
                                    for p in self.CLOUDFLARE_WALL_MS for q in quoted if q):
                                continue
                            if not any(abs(round(v / scale, decimals) - value) < 1e-9
                                       for v in values):
                                bad.append(f"{name}: table {header[:40]!r} quotes "
                                           f"{raw!r}, which is no median, lo or hi of "
                                           f"a verified record ({', '.join(runs)})")
            self.assertTrue(checked.get(name), f"{name}: no figure was checked")
        self.assertEqual(bad, [], "\n".join(bad))

    def test_a_hand_written_campaign_index_says_it_is_withdrawn(self):
        """results/campaign-20260816-summary.json is hand-written (no
        generated_from, no cells) and every cell in it still says
        publishable: true over a withdrawn median. The marker convention
        cannot apply to a file, and the citation lint only guards the docs
        that name it. A reader who opens the file sees a valid-looking
        index.

        RED BEFORE THE FIX: AssertionError: 'withdrawn' not found in
        ['_note', '2vcpu-copy', ...] : results/campaign-20260816-summary.json
        is hand-written (no generated_from) and carries no top-level
        "withdrawn" key

        The rule: a campaign-*-summary.json under results/ that
        campaign_summary did not generate carries a top-level "withdrawn"
        string naming the reason and the ledger.
        """
        files = self._committed_results()
        indexes = sorted(n for n in files if re.fullmatch(r"campaign-.*-summary\.json", n))
        self.assertTrue(indexes, "no campaign index is committed; the lint is vacuous")
        hand_written = 0
        for name in indexes:
            with open(os.path.join(self._results(), name)) as f:
                index = json.load(f)
            self.assertIsInstance(index, dict, name)
            if isinstance(index.get("generated_from"), list) and isinstance(index.get("cells"), list):
                continue
            hand_written += 1
            self.assertIn("withdrawn", index,
                          f"results/{name} is hand-written (no generated_from) and carries "
                          f"no top-level \"withdrawn\" key")
            self.assertIsInstance(index["withdrawn"], str, name)
            self.assertIn("REVIEW.md", index["withdrawn"], f"results/{name}: withdrawn key names no ledger")
        self.assertTrue(hand_written, "no hand-written campaign index was examined")

    def test_no_doc_quotes_a_withdrawn_corpus_figure_as_current(self):
        """The figure lint above walks tables whose header names a vCPU
        ladder or a cdp median. A withdrawn figure restored anywhere else
        passed it: report/README.md's headline sentence rewritten to
        "695.7 ms [560.9, 747.1]" and the HTML's Kitesurf row rewritten to
        "695.7 ms ... 4 vCPU" both kept DocLint green (that table's header
        is "dimension | kitesurf | their chromium | fcvm | basis").

        RED BEFORE THE FIX, with those two mutations applied:
        report/README.md: quotes '695.7', a withdrawn corpus figure (...),
        in a unit that does not say withdrawn: 'That leaves the corpus mix
        as the publishable headline: 695.7 ms [560.9, 747.1],'
        report/README.md: quotes '560.9', ...
        report/README.md: quotes '747.1', ...
        report/shared-nothing-renders.html: quotes '695.7', ... '<tr><td>Wall
        · screenshot op</td>...'

        The rule: a doc unit (an HTML line, a Markdown paragraph) that
        does not contain the word "withdrawn" may not quote a withdrawn
        blocking_ms figure at its printed precision. A figure printed with
        a decimal is checked, in every corpus doc, against every withdrawn
        render-arm blocking_ms median, lo and hi (cdp, cdp-fast, exec), per
        run. A figure printed as an integer with a unit (ms or s) is
        checked in the two report docs only, in ms only, against the
        withdrawn cdp-arm triples: at integer precision the withdrawn
        values collide with unrelated figures elsewhere (730 ms from the
        2026-08-07 campaign in README.md, the 631 -> 706 ms drift probe in
        AGENTS.md), an integer without a unit is a count as often as a
        latency, and an integer in seconds ("1 s") names half the set at
        once. A value that is also a median, lo or hi anywhere in a
        DNS-verified record (its arms or its per_url) is not withdrawn.
        Per-URL medians of the withdrawn runs are not guarded: see
        _blocking_values.
        """
        self.maxDiff = None
        headline, everything, withdrawn_runs = self._withdrawn_values()
        self.assertTrue(headline, "no withdrawn record to draw figures from")
        verified = set()
        for run in self._verified_runs():
            verified |= self._record_values(run)
        self.assertTrue(verified, "no DNS-verified record to exclude figures from")

        def quoted(values, value, scale, decimals):
            # At integer precision a doc may have truncated as well as
            # rounded: "695 ms" and "696 ms" both quote 695.65.
            return any(
                abs(round(v / scale, decimals) - value) < 1e-9
                or (decimals == 0 and math.floor(v / scale) == value)
                for v in values)

        bad = []
        checked = {}
        for name in self.CORPUS_DOCS:
            for unit in self._doc_sentences(name):
                if "withdrawn" in unit.lower():
                    continue
                for raw, value, scale, decimals, unit_bearing in self._figures_in(
                        unit, with_unit_flag=True):
                    if decimals:
                        pool = everything
                    elif unit_bearing and scale == 1.0 and name.startswith("report/"):
                        # An integer in seconds identifies nothing: "0 s"
                        # and "1 s" between them cover every corpus value.
                        pool = headline
                    else:
                        continue
                    checked[name] = checked.get(name, 0) + 1
                    if quoted(pool, value, scale, decimals) \
                            and not quoted(verified, value, scale, decimals):
                        bad.append(f"{name}: quotes {raw!r}, a withdrawn corpus figure "
                                   f"({', '.join(withdrawn_runs)}), in a unit that does "
                                   f"not say withdrawn: {unit.strip()[:120]!r}")
        for name in ("report/README.md", "report/shared-nothing-renders.html"):
            self.assertTrue(checked.get(name), f"{name}: no figure was checked")
        self.assertEqual(bad, [], "\n".join(bad))

    PERCENT = re.compile(r"(\d+(?:\.\d+)?)%\s+(above|below)\b")

    def test_figures_come_back_in_the_order_they_are_printed(self):
        """RED BEFORE THE FIX: _figures_in matched ranges, then
        unit-bearing numbers, then bare ones, and returned them in that
        matching order rather than in printed order.

        test_a_percentage_between_two_corpus_figures_is_the_arithmetic
        reads the nearest figure before the phrase as before[-1] and the
        nearest after it as after[0], so a sentence that prints a bare
        decimal before a unit-bearing one handed it the FURTHER figure
        and it validated the wrong pair: a true statement reported as
        wrong arithmetic, or a wrong one passed.
        """
        figures = self._figures_in("the 483.2 total against the 527.9 ms blocking")
        self.assertEqual([raw for raw, _value, _scale, _decimals in figures],
                         ["483.2", "527.9"])

    def test_a_percentage_between_two_corpus_figures_is_the_arithmetic(self):
        """RED BEFORE THE FIX: report/README.md, REVIEW.md and the HTML said
        "the withdrawn 982.9 is 27.5% above the verified 712.6".
        (982.9 - 712.6) / 712.6 is 37.9%; 27.5% is (982.9 - 712.6) / 982.9,
        the other direction (712.6 is 27.5% below 982.9). Observed on that
        tree: AssertionError: Lists differ: ["report/README.md: '27.5%
        above' with subject 982.9 and reference 712.6 computes to 37.9%:
        ...", ...] != [] (3 findings).

        The rule: in a sentence that says "N% above" or "N% below", the
        nearest figure before the phrase is the subject and the nearest
        figure after it is the reference, and when both are corpus
        blocking_ms figures (a median, lo or hi of a withdrawn or a
        DNS-verified record) N must equal (subject - reference) / reference
        for "above" and (reference - subject) / reference for "below", at
        N's printed precision.

        The two pools are drawn differently because the records differ.
        A verified record carries per_url, so its pool is every median,
        lo and hi under arms AND per_url (_record_values): 216 values
        here, against the 3 render-arm blocking_ms figures a per-run-only
        pool would give, and a percentage stated between two per-URL
        figures passed unchecked while the pool was that narrow. No
        withdrawn record carries per_url, so the withdrawn pool stays the
        per-run render-arm triples _blocking_values can actually build.
        """
        self.maxDiff = None
        _headline, withdrawn, _runs = self._withdrawn_values()
        verified = set()
        for run in self._verified_runs():
            verified |= self._record_values(run)
        corpus = withdrawn | verified
        self.assertTrue(withdrawn and verified, "no corpus record to draw figures from")

        def is_corpus(value, decimals):
            return decimals > 0 and any(
                abs(round(v, decimals) - value) < 1e-9 for v in corpus)

        bad = []
        checked = 0
        for name in self.CORPUS_DOCS:
            for sentence in self._doc_sentences(name):
                for m in self.PERCENT.finditer(sentence):
                    before = self._figures_in(sentence[:m.start()])
                    after = self._figures_in(sentence[m.end():])
                    if not before or not after:
                        continue
                    _raw_s, subject, _scale_s, dec_s = before[-1]
                    _raw_r, reference, _scale_r, dec_r = after[0]
                    if not (is_corpus(subject, dec_s) and is_corpus(reference, dec_r)):
                        continue
                    checked += 1
                    printed = float(m.group(1))
                    decimals = len(m.group(1).split(".")[1]) if "." in m.group(1) else 0
                    if m.group(2) == "above":
                        actual = (subject - reference) / reference * 100
                    else:
                        actual = (reference - subject) / reference * 100
                    if abs(round(actual, decimals) - printed) > 1e-9:
                        bad.append(f"{name}: {m.group(0)!r} with subject {subject} and "
                                   f"reference {reference} computes to "
                                   f"{actual:.{max(decimals, 1)}f}%: "
                                   f"{sentence.strip()[:120]!r}")
        self.assertTrue(checked, "no percentage between corpus figures was checked")
        self.assertEqual(bad, [], "\n".join(bad))

    # ---- Four review findings on #903 ----
    #
    # The comparison against Cloudflare's published table is the report's
    # headline, so what our operation IS, and what an interval can be used
    # for, get the same gate as a figure. Each lint below was written against
    # the tree that carried the defect and observed failing on it.

    REPORT_DOCS = ("report/README.md", "report/shared-nothing-renders.html")

    # Cloudflare's two wall-time rows, blog.cloudflare.com/kitesurf, pinned
    # cell for cell by test_report_kitesurf.PUBLISHED.
    KITESURF_WALL = ("1,148", "1148", "637")

    # Cloudflare's published wall times in ms, screenshot and HTML, for Kitesurf
    # and its warm Chromium (blog.cloudflare.com/kitesurf).
    CLOUDFLARE_WALL_MS = (1148, 820, 637, 472)

    INTERVAL = re.compile(r"\[\s*\d[\d,]*(?:\.\d+)?\s*(?:,|-|–|—)\s*\d[\d,]*(?:\.\d+)?\s*\]")
    ENDPOINT_VERDICT = re.compile(
        r"(?i)whole interval below|interval included|interval containing|"
        r"interval contains|straddles")

    def _plain(self, text):
        """A doc unit as prose: tags dropped, entities and nbsp resolved, runs
        of whitespace collapsed. Markdown wraps at 79 columns, so a phrase this
        file looks for ("inside the other's interval") is routinely split by a
        newline; without the collapse the README half of every lint below is
        silently vacuous."""
        import html as html_mod
        flat = html_mod.unescape(re.sub(r"<[^>]+>", " ", text)).replace(" ", " ")
        return re.sub(r"\s+", " ", flat)

    def _ok_cdp_renders(self):
        """(run, render) for every ok cdp record of every DNS-verified run."""
        out = []
        for run in self._verified_runs():
            path = os.path.join(self._results(), run, "reqbench.jsonl")
            if not records.exists(path):
                continue
            for line in records.read_text(path).splitlines():
                line = line.strip()
                if not line:
                    continue
                record = json.loads(line)
                if record.get("arm") == "cdp" and record.get("ok"):
                    out.append((run, record.get("render", {})))
        return out

    def test_the_measured_operation_is_the_screenshot_operation_the_records_hold(self):
        """RED BEFORE THE FIX: the report defined one request as "render one
        page (screenshot + DOM text)" (shared-nothing-renders.html:170) and
        told the reader "our single render captures screenshot AND DOM text in
        one op; no separate HTML op exists to measure" (:278), with the two
        HTML-extraction rows' fcvm cells reading "included in the same single
        op as the screenshot" and "same single-op value".

        No cdp render holds a DOM extraction. Across the DNS-verified corpus
        runs every ok cdp render carries image_sha256 and stages.screenshot_ms,
        and none carries html_bytes, html_sha256 or stages.extract_ms. At the
        time cdpdrive.py's html branch was reachable only through an `op`
        attribute no caller set; the html-fast arm now runs it as an arm of its
        own, whose records are not cdp renders.

        Cloudflare publishes "Wall time: screenshot" and "Wall time: HTML
        extraction" as separate rows. So the row label was right and the prose
        was wrong: the cdp arm measures their screenshot operation, and the
        HTML-extraction operation is a separate arm. A claim that we do both in
        one op turns a like-for-like row into a combined operation set against
        a single-operation number.

        Observed on that tree: AssertionError: Lists differ:
        ["report/shared-nothing-renders.html: credits the measured render with
        a DOM/HTML extraction no record holds ('screenshot + DOM text'): ...",
        ...] != [] (4 findings).
        """
        self.maxDiff = None
        renders = self._ok_cdp_renders()
        self.assertTrue(renders, "no DNS-verified cdp render record; the lint is vacuous")
        for run, render in renders:
            stages = render.get("stages", {})
            self.assertIn("screenshot_ms", stages, run)
            self.assertIn("image_sha256", render, run)
            for absent in ("html_bytes", "html_sha256"):
                self.assertNotIn(absent, render, f"{run}: a record holds {absent}")
            self.assertNotIn("extract_ms", stages, f"{run}: a record holds extract_ms")

        combined = (
            r"screenshot\s*(?:\+|AND|and)\s*DOM",
            r"single[- ]op\b",
            r"\bin one op\b",
            r"no separate HTML op",
            r"same single op\b",
        )
        bad = []
        for name in self.REPORT_DOCS:
            text = self._plain(self._read(name))
            for pattern in combined:
                for m in re.finditer(pattern, text):
                    bad.append(f"{name}: credits the measured render with a DOM/HTML "
                               f"extraction no record holds ({m.group(0)!r})")
        self.assertEqual(bad, [], "\n".join(bad))

        # Since 2026-10-22 the html-fast arm runs Cloudflare's other operation
        # (outerHTML in place of the screenshot, with the CPU-reading teardown),
        # so the comparator's HTML-extraction rows carry its figures. Each figure
        # in the fcvm cell of the wall row must be an html-fast blocking_ms
        # median, and each in the CPU row an html-fast request_cpu_ms total
        # mean, of a DNS-verified run, at the printed precision. RED on the
        # page before that campaign, whose three rows read "not measured".
        page = self._read("report/shared-nothing-renders.html")
        start = page.index("Cloudflare&#8217;s published table, with fcvm&#8217;s figures")
        table = page[start:page.index("</table>", start)]
        rows = {}
        for tr in re.findall(r"<tr>(.*?)</tr>", table, re.S):
            cells = dict(re.findall(r'<td data-label="([^"]+)">(.*?)</td>', tr, re.S))
            metric = self._plain(cells.get("Metric", "")).strip()
            if "HTML extraction" in metric:
                rows[metric] = cells.get("fcvm", "")
        self.assertEqual(sorted(rows), ["CPU, HTML extraction", "Memory, HTML extraction",
                                        "Wall, HTML extraction"],
                         "the comparator lost its HTML-extraction rows")
        wall, cpu = set(), set()
        for run in self._verified_runs():
            arm = records.read_json(os.path.join(self._results(), run, "analysis.json"))["arms"].get("html-fast")
            if not arm:
                continue
            wall.add(arm["blocking_ms"]["median"])
            total = (arm.get("request_cpu_ms") or {}).get("total_mean_ms") or {}
            if isinstance(total.get("mean"), (int, float)):
                cpu.add(total["mean"])
        self.assertTrue(wall and cpu, "no verified run carries the html-fast arm")
        for metric, pool in (("Wall, HTML extraction", wall), ("CPU, HTML extraction", cpu)):
            cell = rows[metric]
            self.assertNotIn("not measured", self._plain(cell), metric)
            figures = [(raw, value, decimals) for raw, value, _scale, decimals
                       in self._figures_in(cell) if value >= 100]
            self.assertTrue(figures, f"{metric}: the fcvm cell quotes no figure")
            for raw, value, decimals in figures:
                self.assertTrue(any(abs(round(v, decimals) - value) < 1e-9 for v in pool),
                                f"{metric}: {raw} is no html-fast figure of a verified run")
        self.assertNotIn("not measured", self._plain(rows["Memory, HTML extraction"]))

    def test_no_comparison_with_a_published_median_quotes_a_within_run_interval(self):
        """RED BEFORE THE FIX: three sentences derived a verdict against
        Cloudflare from our interval endpoints. shared-nothing-renders.html:287
        read "faster than their warm pool as well (549.4 ms [467.9-632.4]
        against 637, whole interval below it; 712.6 [610.5-808.5] at 2 vCPU,
        which straddles it)"; :292 "below their 637 ms warm-pool column at
        4 vCPU (549.4 ms [467.9-632.4]); at 2 vCPU it is above 637 with the
        interval containing it"; :372 "below their 637 ms warm-pool column,
        interval included". :192 quoted "712.6 ms mix median [610.5-808.5] ...
        against their published 1,148 ms isolated render and 637 ms Chromium
        warm pool".

        The report states its own intervals are within-run: 202 requests of one
        run, no run-to-run variance. Kitesurf's 637 ms is a median of five runs.
        An interval that does not carry run-to-run variance cannot establish
        that a median is below another run's median, so no endpoint may be put
        against a published value. The comparison that survives is two medians
        measured under different conditions, and it has to be stated as that.

        The rule: in the two report docs, a sentence quoting one of
        Cloudflare's published wall-time values may quote neither a bracketed
        interval nor an endpoint verdict.

        Observed on that tree: AssertionError: Lists differ:
        ["report/shared-nothing-renders.html: quotes Cloudflare's 637 beside a
        within-run interval ...", ...] != [] (4 findings).
        """
        self.maxDiff = None
        bad = []
        checked = 0
        for name in self.REPORT_DOCS:
            for sentence in self._doc_sentences(name):
                text = self._plain(sentence)
                if not any(v in text for v in self.KITESURF_WALL):
                    continue
                checked += 1
                interval = self.INTERVAL.search(text)
                verdict = self.ENDPOINT_VERDICT.search(text)
                if interval or verdict:
                    bad.append(
                        f"{name}: quotes Cloudflare's published wall time beside a "
                        f"within-run interval ({(interval or verdict).group(0)!r}), "
                        f"which carries no run-to-run variance: {text.strip()[:160]!r}")
        self.assertTrue(checked, "no sentence quoting a published wall time was checked")
        self.assertEqual(bad, [], "\n".join(bad))

    def test_no_run_to_run_agreement_rests_on_interval_containment(self):
        """RED BEFORE THE FIX: report/README.md said "The two verified 2 vCPU
        cells agree: this ladder's 770.3 [596.2, 807.8] and the 2026-08-30
        run's 712.6 [610.5, 808.5], each median inside the other's interval,
        measured on different goldens, fcvm binaries and host boots" and closed
        "That agreement is the cross-check that the two runs measure the same
        thing." shared-nothing-renders.html:165 carried the same sentence.

        Both documents state two paragraphs earlier that the intervals are
        within-run. Two within-run intervals overlapping says nothing about
        whether two runs, on different goldens, binaries and host boots, measure
        the same thing; the two medians differ by 57.7 ms and no interval here
        prices that.

        The rule: no unit of the report docs may claim agreement, or call a
        comparison a cross-check, in the same breath as interval containment.
        A doc that still cites the 2026-09-02 ladder must state both figures,
        so the pair is stated rather than dropped.

        Observed on that tree: AssertionError: Lists differ:
        ["report/README.md: claims run-to-run agreement ('agree') from interval
        containment ("each median inside the other's interval") ...", ...] != []
        (2 findings).
        """
        self.maxDiff = None
        agreement = re.compile(r"(?i)\bagree(?:s|d|ment)?\b|\bcross-check\b|"
                               r"measure the same thing")
        containment = re.compile(
            r"(?i)inside the other['’]s interval|within the other['’]s interval|"
            r"interval contain(?:s|ing)?|intervals? overlap")
        bad = []
        for name in self.REPORT_DOCS:
            raw = self._read(name)
            text = self._plain(raw)
            # A doc that still cites the 2026-09-02 ladder must still state both cells.
            if "reqbench-20260902-" in raw:
                for figure in ("770.3", "712.6"):
                    self.assertIn(figure, text,
                                  f"{name}: no longer names the {figure} ms 2 vCPU cell")
            for unit in self._doc_units(name):
                plain = self._plain(unit)
                claim = agreement.search(plain)
                rests_on = containment.search(plain)
                if claim and rests_on:
                    bad.append(f"{name}: claims run-to-run agreement ({claim.group(0)!r}) "
                               f"from interval containment ({rests_on.group(0)!r}): "
                               f"{plain.strip()[:160]!r}")
        self.assertEqual(bad, [], "\n".join(bad))

    def test_report_does_not_attribute_causes_to_unretained_operator_logs(self):
        """Operator/session logs were not retained, so they cannot support
        the report's causal counts or explain rejected measurement windows.
        """
        html = self._plain(self._read("report/shared-nothing-renders.html"))
        self.assertEqual(
            re.findall(r"(?i)\b(?:operator|session) logs\b[^.]*\battribut\w*\b[^.]*", html),
            [],
            "The report attributes causes to unretained operator/session logs",
        )

    def test_the_zero_failure_claim_is_scoped_to_cells_that_passed_the_gate(self):
        """RED BEFORE THE FIX: shared-nothing-renders.html:372 said "Zero
        failures in every gated run" and :360 "every gated run passed 202/200",
        while :357 records a bridged attempt the zero-failure gate refused at
        one failure in 205. A run the gate refused is a gated run, so the claim
        contradicts the provenance paragraph fifteen lines above it. What is
        true is the scoped statement: every published cell passed.

        Observed on that tree: AssertionError: Lists differ:
        ["report/shared-nothing-renders.html: 'Zero failures in every gated
        run' is contradicted by the refusal this document records", ...] != []
        (2 findings).

        The page of campaign 40657613 records no refused serial attempt (every
        run passed), so the lint no longer requires one; a zero-failure claim
        must still name published cells, and at least one must be checked.
        """
        self.maxDiff = None
        claim = re.compile(r"(?i)\b(?:zero failures? in every|every gated run passed)\b[^,.;]*")
        bad = []
        checked = 0
        for name in self.REPORT_DOCS:
            for m in claim.finditer(self._plain(self._read(name))):
                checked += 1
                if "published cell" not in m.group(0).lower():
                    bad.append(f"{name}: {m.group(0)!r} is contradicted by the refusal "
                               f"this document records; scope it to published cells")
        self.assertTrue(checked, "no zero-failure claim was checked")
        self.assertEqual(bad, [], "\n".join(bad))


def probe_stub_source(clone_pid_file, exec_log, sleep_pid_file, exec_mode="canned"):
    """An fcvm stub that is BOTH a clone and an exec client.

    The clone half is the usual shape (a pdeathsig child, a state file, wait).
    The exec half is what makes the failure probe testable without a microVM: it
    answers `fcvm exec --pid N --vm -- sh -c <script>` with a canned framed
    reply, and records whether the clone was still ALIVE when the exec arrived.
    That liveness flag is the ordering proof: teardown's first act kills the
    clone, so an exec that finds it alive provably ran before teardown.

    `exec_mode="hang"` sleeps instead, with the sleep's pid recorded, so a test
    can check that the bound killed the process GROUP and not just the stub.
    """
    if exec_mode == "hang":
        exec_body = f"""
    sleep 120 &
    printf '%s\\n' "$!" > {shlex.quote(sleep_pid_file)}
    wait
    exit 0
"""
    else:
        exec_body = """
    for section in guest_date ip_neigh listening_sockets; do
        printf '===fcvm-probe-section %s\\n' "$section"
        printf 'stub output for %s\\n' "$section"
        printf '===fcvm-probe-rc %s 0\\n' "$section"
    done
    exit 0
"""
    return f"""#!/bin/bash
if [ "$1" = "exec" ]; then
    clone_pid=$(cat {shlex.quote(clone_pid_file)} 2>/dev/null || echo 0)
    if kill -0 "$clone_pid" 2>/dev/null; then alive=yes; else alive=no; fi
    printf 'exec clone_alive=%s\\n' "$alive" >> {shlex.quote(exec_log)}
{exec_body}
fi
python3 -c 'import ctypes,signal,time; ctypes.CDLL("libc.so.6").prctl(1, signal.SIGKILL); time.sleep(600)' &
printf '%s\\n' "$$" > {shlex.quote(clone_pid_file)}
"""


class ProbeBatchFraming(unittest.TestCase):
    """The framing has to survive a real shell and a cut-off batch.

    A batch is one `fcvm exec`, so every section's status rides back inside one
    stdout stream. Two things must hold: a section that failed reports ITS exit
    status rather than the batch's, and a batch the timeout cut in half reports
    the unterminated section as unknown rather than as success.
    """

    SECTIONS = (
        ("healthy", "echo hello"),
        ("failing", "exit 7"),
        ("absent", "fcvm-probe-no-such-binary-xyzzy"),
        ("piped", "printf 'a\\nb\\nc\\n' | tail -2"),
    )

    def test_each_section_carries_its_own_status_through_a_real_shell(self):
        script = reqbench.probe_batch_script(self.SECTIONS)
        result = subprocess.run(["sh", "-c", script], capture_output=True,
                                text=True, timeout=30)
        parsed = reqbench.parse_probe_batch(result.stdout)
        self.assertEqual(sorted(parsed), ["absent", "failing", "healthy", "piped"])
        self.assertEqual(parsed["healthy"]["rc"], 0)
        self.assertEqual(parsed["healthy"]["output"], "hello")
        self.assertEqual(parsed["failing"]["rc"], 7)
        self.assertEqual(parsed["absent"]["rc"], 127)
        self.assertIn("not found", parsed["absent"]["output"])
        self.assertEqual(parsed["piped"]["rc"], 0)
        self.assertEqual(parsed["piped"]["output"], "b\nc")

    def test_a_truncated_batch_reports_unknown_status_not_success(self):
        script = reqbench.probe_batch_script(self.SECTIONS)
        result = subprocess.run(["sh", "-c", script], capture_output=True,
                                text=True, timeout=30)
        cut = result.stdout.split(f"{reqbench.PROBE_RC_MARK} piped")[0]
        parsed = reqbench.parse_probe_batch(cut)
        self.assertEqual(parsed["healthy"]["rc"], 0)
        self.assertIsNone(
            parsed["piped"]["rc"],
            "a section whose status line never arrived must not read as rc 0",
        )
        self.assertEqual(parsed["piped"]["output"], "b\nc")


class ProbeLogMarkers(unittest.TestCase):
    """The dump quotes the clone's own restore narration instead of citing it."""

    def test_matching_lines_are_kept_head_and_tail_with_the_gap_named(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "clone.log")
            with open(path, "w") as f:
                f.write("boring line\n")
                for i in range(500):
                    f.write(f"[fc-agent] restore line {i}\n")
                    f.write(f"unrelated chatter {i}\n")
                f.write("guest MAC resolved ping_replied=false\n")
            out = reqbench.probe_log_markers(path, max_lines=10)
        self.assertEqual(out["matched"], 501)
        self.assertTrue(out["truncated"])
        self.assertIn("[fc-agent] restore line 0", out["lines"])
        self.assertIn("guest MAC resolved ping_replied=false", out["lines"])
        self.assertTrue(any("lines omitted" in line for line in out["lines"]))
        self.assertNotIn("boring line", out["lines"])

    def test_a_missing_log_is_recorded_rather_than_raised(self):
        out = reqbench.probe_log_markers("/nonexistent/clone.log")
        self.assertIn("error", out)
        self.assertEqual(out["matched"], 0)


class FailureProbeCapture(unittest.TestCase):
    """Guest-side and host-side evidence for a CDP failure, before teardown.

    RED BEFORE THE FIX (`test_a_failed_cdp_request_leaves_a_dump...`): the CDP
    arms tore the clone down the instant the request resolved, so the only record
    of a failure was its one-line `error` string. The 808-clone run's three
    failures had a live, interrogable guest, since vsock exec kept working the
    whole time, and every one of them was deleted before anything asked it a
    question.
    """

    def _args(self, d, stub, port, state_dir):
        return argparse.Namespace(
            fcvm=stub, out_dir=d, url="http://x/", format="jpeg", quality=80,
            snapshot_tag="", serve_pid=1, rust_log="off",
            timeout=10.0, teardown_timeout=5.0, cdp_port=port,
            state_dir=state_dir, data_root=d, ws_url="", run_id="0" * 32,
        )

    def _stub_clone(self, d, state_dir, name, port, exec_mode="canned"):
        """Write the stub plus the state file it will publish. Returns paths."""
        vm_id = "vm-22222222222222222222222222222222"
        clone_pid_file = os.path.join(d, "clone.pid")
        exec_log = os.path.join(d, "exec.log")
        sleep_pid_file = os.path.join(d, "sleep.pid")
        stub = os.path.join(d, "fcvm-stub")
        state_path = reqbench.vm_state_path(state_dir, vm_id)
        os.makedirs(os.path.dirname(state_path), exist_ok=True)
        body = probe_stub_source(clone_pid_file, exec_log, sleep_pid_file, exec_mode)
        state = json.dumps({
            "vm_id": vm_id, "name": name, "pid": "PID", "pid_start_time": "START",
            "lifecycle_ready": True,
            "config": {"network": {"loopback_ip": "127.0.0.1"}},
        })
        body += state_fixture.SH_PUBLISH_STATE + (
            "read -r proc_stat < /proc/$$/stat; proc_stat=${proc_stat##*) }; "
            "read -ra proc_fields <<< \"$proc_stat\"; start=${proc_fields[19]}\n"
            f"printf '%s\\n' {shlex.quote(state)} "
            f"| sed -e \"s/\\\"PID\\\"/$$/\" -e \"s/\\\"START\\\"/$start/\" | fixture_publish_state {state_path}\n"
            "wait\n"
        )
        with open(stub, "w") as f:
            f.write(body)
        os.chmod(stub, 0o755)
        return stub, state_path, exec_log, sleep_pid_file

    def _drive(self, args, probe, fast=True):
        """Run one CDP rep and return its record however the rep ended.

        `teardown_fast` needs `/proc/<pid>/task/<tid>/children`, which a kernel
        built without `CONFIG_PROC_CHILDREN` does not have; there it raises
        `SurvivedTeardown` carrying the same record. The probe runs BEFORE
        teardown either way, which is the property under test, so both endings
        are accepted and neither is silently treated as a pass.
        """
        try:
            return reqbench.run_cdp_request(args, 0, fast=fast, probe=probe)
        except reqbench.SurvivedTeardown as error:
            return error.record

    def test_a_failed_cdp_request_leaves_a_dump_taken_while_the_clone_was_alive(self):
        import cdpdrive
        import socket

        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            server = socket.socket()
            server.bind(("127.0.0.1", 0))
            server.listen(8)
            port = server.getsockname()[1]
            name = f"rb-{'0' * 32}-0-fast"
            stub, state_path, exec_log, _ = self._stub_clone(d, state_dir, name, port)
            real_drive = cdpdrive.drive
            cdpdrive.drive = lambda _a: {
                "ok": False, "error": "TimeoutError: timed out",
                "failure_class": "transport", "stage": "connect", "stages": {},
            }
            probe = reqbench.FailureProbe(
                fcvm=stub, data_root=d, out_dir=d, run_id="0" * 32, cdp_port=port,
                command_timeout_s=10.0, budget_s=30.0,
            )
            clone_pid_file = os.path.join(d, "clone.pid")
            try:
                rec = self._drive(self._args(d, stub, port, state_dir), probe)
            finally:
                cdpdrive.drive = real_drive
                server.close()
                # The stub clone outlives a teardown that refused to prove its
                # child set. Tests must not leak either (AGENTS.md).
                try:
                    with open(clone_pid_file) as f:
                        os.kill(int(f.read().strip()), signal.SIGKILL)
                except (OSError, ValueError, ProcessLookupError):
                    pass

            self.assertIs(rec["ok"], False)
            self.assertIn("probe", rec, f"no probe stamp on a failed record: {rec}")
            self.assertEqual(rec["probe"]["role"], "failure")
            dump_path = rec["probe"]["path"]
            self.assertTrue(os.path.exists(dump_path), dump_path)
            with open(dump_path) as f:
                dump = json.load(f)

            # The dump names its own request, so the artifact stands alone.
            self.assertEqual(dump["name"], name)
            self.assertEqual(dump["run_id"], "0" * 32)
            self.assertEqual(dump["failure_stage"], "connect")
            self.assertIn("TimeoutError", dump["request_error"])

            # Guest side, over the vsock exec path that keeps working.
            self.assertEqual(
                sorted(dump["guest"]["passive"]["sections"]),
                ["guest_date", "ip_neigh", "listening_sockets"],
            )
            self.assertIn("--vm", dump["guest"]["passive"]["argv"])
            self.assertIn("active_mutating", dump["guest"])
            self.assertIs(dump["guest"]["active_mutating"]["mutates_guest_state"], True)

            # Host side for the same clone.
            self.assertEqual(dump["host"]["clone_state"]["vm_id"],
                             "vm-22222222222222222222222222222222")
            self.assertIs(dump["host"]["cdp_connect_now"]["connected"], True)
            self.assertIn("log_markers", dump["host"])
            self.assertIn("pasta", dump["host"])

            # Ordering: the clone was still alive when the probe reached it, and
            # teardown's first act is to kill it.
            with open(exec_log) as f:
                execs = f.read().split()
            self.assertTrue(execs, "the probe never ran an exec against the clone")
            self.assertNotIn(
                "clone_alive=no", execs,
                "the probe must run BEFORE teardown, while the guest still exists",
            )

    def test_a_success_after_the_control_writes_no_dump(self):
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222,
            )
            probe.control_captured = True
            rec = {"arm": "cdp", "rep": 3, "ok": True}
            probe.observe(rec, name="rb-x-3-fast", fcvm_pid=os.getpid(),
                          state_path="", log_path="", endpoint="")
            self.assertNotIn("probe", rec)
            self.assertEqual(
                [n for n in os.listdir(d) if n.endswith(".probe.json")], [],
                "a healthy request past the control must write nothing",
            )

    def test_the_healthy_control_is_taken_once_and_only_from_a_healthy_clone(self):
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222, budget_s=5.0,
            )
            probe.begin_request(True)
            first = {"arm": "cdp", "rep": 0, "ok": True}
            probe.observe(first, name="rb-x-0-fast", fcvm_pid=os.getpid(),
                          state_path="", log_path="", endpoint="")
            second = {"arm": "cdp", "rep": 1, "ok": True}
            probe.observe(second, name="rb-x-1-fast", fcvm_pid=os.getpid(),
                          state_path="", log_path="", endpoint="")
            self.assertEqual(first["probe"]["role"], "control")
            self.assertNotIn("probe", second)
            self.assertNotIn(
                "probe_perturbed_timings", first,
                "a warmup rep is discarded at analysis, so it is not a perturbation",
            )
            dumps = [n for n in os.listdir(d) if n.endswith(".probe.json")]
            self.assertEqual(dumps, ["rb-x-0-fast.probe.json"],
                             "the second healthy rep must write nothing")

            # A later failure has to be able to find the control it is read
            # against; the control itself has nothing earlier to point at.
            self.assertEqual(first["probe"]["control_path"], "")
            failed = {"arm": "cdp", "rep": 2, "ok": False}
            probe.observe(failed, name="rb-x-2-fast", fcvm_pid=os.getpid(),
                          state_path="", log_path="", endpoint="")
            self.assertEqual(failed["probe"]["control_path"],
                             first["probe"]["path"])

    def _healthy(self, probe, rep):
        rec = {"arm": "cdp", "rep": rep, "ok": True}
        probe.observe(rec, name=f"rb-x-{rep}-fast", fcvm_pid=os.getpid(),
                      state_path="", log_path="", endpoint="")
        return rec

    def test_a_control_that_fails_to_write_retries_on_the_next_healthy_clone(self):
        """RED BEFORE THE FIX: `control_captured` was set in a block that also
        ran on the exception path, so one failed write retired the control for
        the whole run and every later failure dump had nothing to be read
        against:

            AssertionError: True is not false : a dump that was never written
            is not the control
        """
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222, budget_s=5.0,
            )
            probe.begin_request(True)
            real_write = probe.write
            written = []

            def fail_the_first_write(name, dump):
                written.append(name)
                if len(written) == 1:
                    raise OSError(28, "No space left on device")
                return real_write(name, dump)

            probe.write = fail_the_first_write
            first = self._healthy(probe, 0)
            self.assertIn("No space left on device", first["probe"]["probe_error"])
            self.assertEqual(first["probe"]["path"], "")
            self.assertFalse(probe.control_captured,
                             "a dump that was never written is not the control")

            second = self._healthy(probe, 1)
            self.assertEqual(second["probe"]["role"], "control")
            self.assertTrue(second["probe"]["path"].endswith(
                "rb-x-1-fast.probe.json"))
            self.assertTrue(probe.control_captured)

            # The point of retrying: a later failure has something to read the
            # dump against.
            failed = {"arm": "cdp", "rep": 2, "ok": False}
            probe.observe(failed, name="rb-x-2-fast", fcvm_pid=os.getpid(),
                          state_path="", log_path="", endpoint="")
            self.assertEqual(failed["probe"]["control_path"],
                             second["probe"]["path"])

            # And the retry does not become a second control.
            third = self._healthy(probe, 3)
            self.assertNotIn("probe", third)

    def test_a_control_that_never_writes_stops_taxing_healthy_reps(self):
        """Retrying forever is the other way to get this wrong: each attempt
        costs up to the full budget and perturbs the measured rep it lands on,
        so a systematically broken probe would tax every healthy request in the
        run."""
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222, budget_s=5.0,
            )
            probe.begin_request(True)

            def never_writes(name, dump):
                raise OSError(28, "No space left on device")

            probe.write = never_writes
            attempted = [rep for rep in range(probe.CONTROL_ATTEMPTS + 2)
                         if "probe" in self._healthy(probe, rep)]
            self.assertEqual(attempted, list(range(probe.CONTROL_ATTEMPTS)),
                             "the control retry is not bounded")
            self.assertEqual(probe.control_attempts, probe.CONTROL_ATTEMPTS)
            self.assertFalse(probe.control_captured)

    def test_a_control_taken_from_a_measured_rep_is_stamped_as_perturbing(self):
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222, budget_s=5.0,
            )
            probe.begin_request(False)
            rec = {"arm": "cdp", "rep": 4, "ok": True}
            with io.StringIO() as buf:
                stderr, sys.stderr = sys.stderr, buf
                try:
                    probe.observe(rec, name="rb-x-4-fast", fcvm_pid=os.getpid(),
                                  state_path="", log_path="", endpoint="")
                finally:
                    sys.stderr = stderr
                warning = buf.getvalue()
            self.assertIs(rec["probe_perturbed_timings"], True)
            self.assertIn("probe_perturbed_timings", warning)

    def test_a_probe_that_raises_is_recorded_and_the_request_survives(self):
        """RED BEFORE THE FIX: `observe` called `capture` bare, so anything the
        probe got wrong took down a request that had ALREADY produced its answer
        and, through `main`'s `fatal` path, the rest of the schedule."""
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222,
            )

            def explode(**_kwargs):
                raise RuntimeError("probe blew up")

            probe.capture = explode
            rec = {"arm": "cdp", "rep": 2, "ok": False, "error": "original failure"}
            probe.observe(rec, name="rb-x-2-fast", fcvm_pid=os.getpid(),
                          state_path="", log_path="", endpoint="")
            self.assertIn("probe blew up", rec["probe"]["probe_error"])
            self.assertEqual(rec["error"], "original failure",
                             "the probe must not overwrite the real failure")

    def test_a_hung_guest_exec_is_cut_off_at_the_bound_with_its_group(self):
        """A wedged guest must cost the bound, not the request's whole budget.

        `fcvm exec`'s own connect ladder spans ~54 s, and the exec holds a
        command running inside the guest, so killing only the direct child would
        leave the real work behind. The bound therefore kills the process GROUP,
        and this asserts the grandchild was KILLED rather than asserting its
        procfs entry went away. Those are different claims, and the second one
        is about the reaper rather than about the kill. This test adopts the
        orphan and reads its exit status, so it says what it means.
        """
        with tempfile.TemporaryDirectory() as d, child_subreaper():
            state_dir = os.path.join(d, "state")
            os.makedirs(state_dir)
            stub, state_path, _, sleep_pid_file = self._stub_clone(
                d, state_dir, "rb-x-0-fast", 9222, exec_mode="hang"
            )
            probe = reqbench.FailureProbe(
                fcvm=stub, data_root=d, out_dir=d, run_id="0" * 32, cdp_port=9222,
                command_timeout_s=120.0, budget_s=300.0,
            )
            real_popen = subprocess.Popen
            test = self

            class ExpiresOnceTheGuestWorkRuns(real_popen):
                bound_seen = False

                def communicate(self, input=None, timeout=None):
                    if timeout == 120.0 and not self.bound_seen:
                        # The stub records its guest-side sleep's pid once that is
                        # running. Only then does the bound run out, whatever the
                        # host's speed.
                        type(self).bound_seen = True
                        guard = time.monotonic() + 120.0
                        while True:
                            try:
                                with open(sleep_pid_file) as handle:
                                    if handle.read().endswith("\n"):
                                        break
                            except OSError:
                                pass
                            if time.monotonic() > guard:
                                test.fail(f"the stub never recorded {sleep_pid_file}")
                            time.sleep(0.01)
                        timeout = 0.0
                    return super().communicate(input, timeout)

            subprocess.Popen = ExpiresOnceTheGuestWorkRuns
            try:
                result = probe.exec_batch(os.getpid(), (("noop", "true"),), 120.0)
            finally:
                subprocess.Popen = real_popen
            self.assertIs(result["timed_out"], True)
            self.assertEqual(result["sections"], {},
                             "a cut-off batch has no completed sections")
            with open(sleep_pid_file) as f:
                grandchild = int(f.read().strip())
            note = ("the timeout killed the exec wrapper but left its "
                    "guest-side work")
            assert_sigkilled(self, grandchild, reap_orphan(grandchild, note), note)

    def test_a_zombie_group_member_is_not_counted_as_a_survivor(self):
        """The kill's verification has to tell a corpse from a survivor.

        `killpg(pgid, 0)` cannot: an unreaped zombie keeps the whole group
        present, so on a host whose PID 1 does not reap it would report the
        group alive forever. `live_group_members` reads each member's state, and
        this checks it against a group holding one of each.
        """
        code = (
            "import subprocess,sys,time;"
            "corpse=subprocess.Popen(['true']);"          # never waited on
            "live=subprocess.Popen(['sleep','300']);"
            "open(sys.argv[1],'w').write(f'{corpse.pid} {live.pid}');"
            "time.sleep(300)"
        )
        with tempfile.TemporaryDirectory() as d:
            pid_file = os.path.join(d, "members.pid")
            leader = subprocess.Popen([sys.executable, "-c", code, pid_file],
                                      start_new_session=True)
            try:
                deadline = time.monotonic() + 10
                corpse = live = None
                while time.monotonic() < deadline:
                    try:
                        with open(pid_file) as handle:
                            corpse, live = (int(x) for x in
                                            handle.read().split())
                    except (OSError, ValueError):
                        time.sleep(0.02)
                        continue
                    state = reqbench.proc_stat_fields(corpse)
                    if state and state[0] == "Z":
                        break
                    time.sleep(0.02)
                self.assertIsNotNone(corpse, "the group never came up")
                # Without this the assertion below passes for the wrong reason.
                self.assertEqual(reqbench.proc_stat_fields(corpse)[0], "Z",
                                 "the corpse was reaped, so it proves nothing")
                members = reqbench.live_group_members(leader.pid)
                self.assertIn(leader.pid, members)
                self.assertIn(live, members)
                self.assertNotIn(corpse, members,
                                 "a zombie is dead, so it is not a survivor")
            finally:
                outcome = reqbench.kill_process_group(leader.pid)
                leader.wait(timeout=5)
            self.assertEqual(outcome["survivors"], [],
                             "the group outlived its own kill")

    def test_the_bound_kills_the_group_when_the_leader_is_already_gone(self):
        """RED BEFORE THE FIX: the group was named by asking the leader for it.

        `os.getpgid(proc.pid)` raises ESRCH once the leader is gone, and the
        `proc.kill()` fallback then re-signals that same dead leader while the
        work it spawned keeps running:

            AssertionError: the group kill missed the descendant the vanished
            leader left behind: pid 4193142 is still running 5s later, state
            ('S', 0, 0, 254146417)

        The window is real and this reproduces it rather than racing for it. The
        wrapper exits immediately, its child keeps the stdout pipe open, so
        `communicate()` still blocks for the whole timeout. A SIGCHLD reaper
        makes the leader's pid VANISH inside that window instead of lingering as
        a zombie, which is what turns `getpgid` into ESRCH; any harness that
        reaps its own children supplies one.
        """
        with tempfile.TemporaryDirectory() as d, child_subreaper():
            survivor_pid_file = os.path.join(d, "survivor.pid")
            wrapper = os.path.join(d, "vanishing-leader")
            with open(wrapper, "w") as f:
                f.write(
                    "#!/bin/sh\n"
                    "sleep 300 &\n"
                    f"echo $! > {shlex.quote(survivor_pid_file)}\n"
                    "exit 0\n"
                )
            os.chmod(wrapper, 0o755)
            statuses = {}

            def reap_any_child(_signum, _frame):
                while True:
                    try:
                        pid, status = os.waitpid(-1, os.WNOHANG)
                    except ChildProcessError:
                        return
                    if pid == 0:
                        return
                    statuses[pid] = status

            previous = signal.signal(signal.SIGCHLD, reap_any_child)
            try:
                record = reqbench.run_probe_command([wrapper], 1.0)
            finally:
                signal.signal(signal.SIGCHLD, previous)

            self.assertIs(record["timed_out"], True)
            self.assertTrue(
                statuses,
                "the leader was never reaped, so the ESRCH window never opened",
            )
            with open(survivor_pid_file) as f:
                survivor = int(f.read().strip())
            note = ("the group kill missed the descendant the vanished leader "
                    "left behind")
            status = statuses.get(survivor)
            if status is None:
                status = reap_orphan(survivor, note)
            assert_sigkilled(self, survivor, status, note)
            self.assertEqual(record["group_kill"]["survivors"], [],
                             "the kill was not verified against the group")

    def test_a_pending_termination_signal_skips_the_probe_entirely(self):
        """A probe that delays a shutdown can leak the clone it came to explain.

        RED BEFORE THE FIX: the handler only RECORDS INT/TERM, so a signal that
        landed after the request's last interrupt poll left the probe free to
        spend its whole budget before teardown started, which is where a job
        runner escalates to SIGKILL:

            AssertionError: 2.017 not less than 0.5 : the probe ran with a
            termination signal pending

        The signal is injected through the harness's own handler, so this is the
        state a real INT/TERM leaves behind, not a stand-in for it.
        """
        with tempfile.TemporaryDirectory() as d:
            state_dir = os.path.join(d, "state")
            os.makedirs(state_dir)
            stub, _, _, _ = self._stub_clone(d, state_dir, "rb-x-0-fast", 9222,
                                             exec_mode="hang")
            probe = reqbench.FailureProbe(
                fcvm=stub, data_root=d, out_dir=d, run_id="0" * 32, cdp_port=9222,
                command_timeout_s=1.0, budget_s=60.0,
            )
            rec = {"arm": "cdp", "rep": 0, "ok": False, "error": "TimeoutError"}
            with pending_harness_signal(signal.SIGTERM):
                started = time.monotonic()
                probe.observe(rec, name="rb-x-0-fast", fcvm_pid=os.getpid(),
                              state_path="", log_path="", endpoint="")
                elapsed = time.monotonic() - started
            self.assertLess(elapsed, 0.5,
                            "the probe ran with a termination signal pending")
            self.assertEqual(rec["probe"]["skipped"],
                             f"termination signal {int(signal.SIGTERM)} pending")
            self.assertEqual(rec["probe"]["path"], "")
            self.assertEqual(
                [n for n in os.listdir(d) if n.endswith(".probe.json")], [],
                "a skipped probe must not leave a half-written dump",
            )

    def test_a_signal_arriving_mid_capture_stops_the_remaining_steps(self):
        """RED BEFORE THE FIX: nothing inside `capture` looked at the pending
        signal, so a capture already under way kept going step by step:

            AssertionError: 'active_mutating' unexpectedly found in
            dict_keys(['passive', 'active_mutating'])
             : the steps after the signal must not run

        The signal is injected from inside the first probe command, which is
        where a capture spends nearly all of its time and therefore where a real
        one is most likely to land.
        """
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222, command_timeout_s=1.0,
                budget_s=60.0,
            )
            real_run = reqbench.run_probe_command
            fired = []

            def signal_during_the_first_command(*args, **kwargs):
                if not fired:
                    fired.append(True)
                    reqbench.record_harness_interrupt(signal.SIGINT, None)
                return real_run(*args, **kwargs)

            reqbench.run_probe_command = signal_during_the_first_command
            try:
                with pending_harness_signal(0):
                    dump = probe.capture(
                        role="failure", rec={"arm": "cdp", "rep": 0, "ok": False},
                        name="rb-x-0-fast", fcvm_pid=os.getpid(), state_path="",
                        log_path="", endpoint="127.0.0.1:9",
                    )
            finally:
                reqbench.run_probe_command = real_run
            self.assertTrue(fired, "no probe command ran, so nothing was injected")
            self.assertIn("passive", dump["guest"],
                          "the step that was already running must be kept")
            self.assertNotIn("active_mutating", dump["guest"],
                             "the steps after the signal must not run")
            self.assertEqual(dump["interrupted_by_signal"], int(signal.SIGINT))
            self.assertTrue(
                [e for e in dump["errors"] if "termination signal" in e],
                f"the skipped steps must name the signal: {dump['errors']}",
            )

    def test_the_capture_stops_at_its_budget_and_says_so(self):
        with tempfile.TemporaryDirectory() as d:
            probe = reqbench.FailureProbe(
                fcvm="/nonexistent/fcvm", data_root=d, out_dir=d,
                run_id="0" * 32, cdp_port=9222,
                command_timeout_s=5.0, budget_s=0.0,
            )
            dump = probe.capture(
                role="failure", rec={"arm": "cdp", "rep": 0, "ok": False},
                name="rb-x-0-fast", fcvm_pid=os.getpid(), state_path="",
                log_path="", endpoint="",
            )
            self.assertIs(dump["budget_exhausted"], True)
            self.assertNotIn("passive", dump["guest"])
            self.assertNotIn("active_mutating", dump["guest"])
            self.assertTrue(
                [e for e in dump["errors"] if "budget" in e],
                f"the skipped steps must be named: {dump['errors']}",
            )
            # Even a fully skipped capture is a usable artifact.
            self.assertIn("fcvm_process", dump["host"])
            self.assertIn("log_markers", dump["host"])

    def test_a_step_given_a_shortened_timeout_says_so_on_its_own_record(self):
        """`timed_out` from a nearly-spent budget is not a wedged guest.

        Without this label the two are the same boolean, and telling them apart
        is the entire job of the dump.
        """
        with tempfile.TemporaryDirectory() as d:
            state_dir = os.path.join(d, "state")
            os.makedirs(state_dir)
            stub, _, _, _ = self._stub_clone(d, state_dir, "rb-x-0-fast", 9222)
            probe = reqbench.FailureProbe(
                fcvm=stub, data_root=d, out_dir=d, run_id="0" * 32, cdp_port=9222,
                command_timeout_s=30.0, budget_s=5.0,
            )
            dump = probe.capture(
                role="failure", rec={"arm": "cdp", "rep": 0, "ok": False},
                name="rb-x-0-fast", fcvm_pid=os.getpid(), state_path="",
                log_path="", endpoint="",
            )
            passive = dump["guest"]["passive"]
            self.assertIs(passive["budget_limited"], True)
            self.assertLess(passive["timeout_s"], 30.0)
            self.assertIs(passive["timed_out"], False)
            self.assertEqual(sorted(passive["sections"]),
                             ["guest_date", "ip_neigh", "listening_sockets"])


class FailureProbeWiring(unittest.TestCase):
    """The probe has to REACH the CDP arms; a gap here is invisible until the
    next unexplained failure has already been torn down."""

    def _recorders(self):
        calls = []

        def cdp(args, rep, fast, probe=None):
            calls.append(("cdp-fast" if fast else "cdp", probe))
            return {"arm": "cdp", "rep": rep}

        def other(name):
            def run(args, rep):
                calls.append((name, None))
                return {"arm": name, "rep": rep}
            return run

        return calls, cdp, other

    def test_both_cdp_arms_get_the_probe_and_the_warmup_flag(self):
        calls, cdp, other = self._recorders()
        seen = []

        class Recorder(reqbench.FailureProbe):
            def __init__(self):
                super().__init__(fcvm="", data_root="", out_dir="",
                                 run_id="", cdp_port=0)

            def begin_request(self, is_warmup):
                seen.append(is_warmup)
                super().begin_request(is_warmup)

        probe = Recorder()
        saved = (reqbench.run_cdp_request, reqbench.run_exec_request,
                 reqbench.run_noop_request)
        reqbench.run_cdp_request = cdp
        reqbench.run_exec_request = other("exec")
        reqbench.run_noop_request = other("noop")
        try:
            for arm, warm in (("cdp", True), ("cdp-fast", False),
                              ("exec", False), ("noop", True)):
                reqbench.dispatch_request(argparse.Namespace(), 0, arm, warm, probe)
        finally:
            (reqbench.run_cdp_request, reqbench.run_exec_request,
             reqbench.run_noop_request) = saved
        self.assertEqual([name for name, _ in calls],
                         ["cdp", "cdp-fast", "exec", "noop"])
        self.assertIs(calls[0][1], probe)
        self.assertIs(calls[1][1], probe)
        self.assertEqual(seen, [True, False, False, True],
                         "every arm must set the warmup flag, not just the CDP ones")

    def test_the_dispatcher_is_the_only_request_call_site_in_the_schedule(self):
        """`main` must not reach an arm around the dispatcher.

        That `main` hands a REAL probe to a CDP arm is proved behaviourally, by
        `SnapshotGenerationIdentity.test_main_holds_the_generation_lease_through_the_full_schedule`,
        which drives the actual `main` and asserts on the object the arm
        received. What that cannot see is a second call site added later that
        bypasses the dispatcher, since it would simply not be exercised by that
        run's schedule, so this reads the loop body.
        """
        with open(os.path.join(HERE, "reqbench.py")) as f:
            body = f.read().split("for rep, arm, is_warmup in schedule:", 1)
        self.assertEqual(len(body), 2, "the schedule loop moved; update this lint")
        for arm_call in ("run_cdp_request(", "run_exec_request(", "run_noop_request("):
            self.assertNotIn(
                arm_call, body[1],
                f"the schedule loop calls {arm_call} directly instead of "
                "dispatch_request, so the probe is not carried",
            )


class HostBootDigest(unittest.TestCase):
    """Records name the host's boot only as a hash, never as the raw boot id.

    Published records keep the instance type and never a host name, IP or boot
    id (issue #1152). compare.py and reqanalyze.py need equality of the boot,
    not its value. Watched FAIL before the change: `reqbench.host_boot_sha256`
    did not exist and the meta line carried the raw boot id.
    """

    RAW = "12345678-9abc-4def-8123-456789abcdef"
    # Spelled in two pieces so this file does not contain the forbidden key.
    FORBIDDEN_KEY = "host_boot_" + "id"

    def test_digest_is_sha256_of_domain_tag_and_boot_id(self):
        expected = hashlib.sha256(b"fcvm-bench-boot\0" + self.RAW.encode()).hexdigest()
        self.assertEqual(reqbench.host_boot_sha256(self.RAW), expected)
        self.assertNotEqual(
            reqbench.host_boot_sha256(self.RAW),
            hashlib.sha256(self.RAW.encode()).hexdigest(),
            "the digest must carry the domain tag",
        )
        self.assertNotEqual(
            reqbench.host_boot_sha256(self.RAW),
            reqbench.host_boot_sha256(self.RAW[:-1] + "0"),
        )

    def test_run_meta_host_fields_carry_the_hash_and_no_raw_boot_id(self):
        real_read = reqbench.read_trimmed

        def fake_read(path):
            if path == "/proc/sys/kernel/random/boot_id":
                return self.RAW
            return real_read(path)

        reqbench.read_trimmed = fake_read
        try:
            fields = reqbench.host_identity()
        finally:
            reqbench.read_trimmed = real_read
        self.assertEqual(
            set(fields),
            {"host_boot_sha256", "host_kernel_release", "host_machine"},
        )
        self.assertEqual(
            fields["host_boot_sha256"], reqbench.host_boot_sha256(self.RAW)
        )
        self.assertNotIn(self.RAW, json.dumps(fields))

    def test_no_tracked_file_under_bench_names_the_raw_boot_id_field(self):
        """Fails closed: if git cannot list the tree, the test errors."""
        root = os.path.dirname(os.path.dirname(HERE))
        listing = subprocess.run(
            ["git", "-C", root, "ls-files", "-z", "--", "bench"],
            check=True, capture_output=True,
        ).stdout.decode().split("\0")
        paths = [path for path in listing if path]
        self.assertGreater(len(paths), 100, "git ls-files returned too little")
        offenders = []
        for path in paths:
            full = os.path.join(root, path)
            if not os.path.isfile(full):
                continue
            with open(full, "rb") as handle:
                if self.FORBIDDEN_KEY.encode() in handle.read():
                    offenders.append(path)
        self.assertEqual(
            offenders, [],
            f"{len(offenders)} tracked files under bench/ still name "
            f"{self.FORBIDDEN_KEY}; record host_boot_sha256 instead",
        )


class CloneEndpointWait(unittest.TestCase):
    """fcvm saves a clone's state, with its owner PID, before it configures the
    network; the address lands about 15 ms later (measured on a restored clone:
    loopback_ip, host_ip and guest_ip null at 297 ms, loopback_ip at 312 ms).
    find_state returns on the first save, so asking for the endpoint at once
    failed every request with "no usable host-side IP" (2026-10-26, WebKit
    corpus run, all four arms).

    Red against the previous harness: `AttributeError: module 'reqbench' has no
    attribute 'wait_clone_endpoint'` (the callers called clone_cdp_endpoint on
    the first state and raised RuntimeError).
    """

    EARLY = {"vm_id": "vm-x", "config": {"network": {
        "loopback_ip": None, "host_ip": None, "guest_ip": None}}}

    def _write(self, path, state):
        tmp = path + ".tmp"
        with open(tmp, "w") as f:
            json.dump(state, f)
        os.replace(tmp, path)

    def test_a_state_saved_before_the_network_is_reread_until_it_has_an_address(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "vm-x.json")
            self._write(path, self.EARLY)
            watch = reqbench.DirWatch(d)
            self.addCleanup(os.close, watch.fd)
            later = {"vm_id": "vm-x", "config": {"network": {"loopback_ip": "127.0.0.7"}}}
            timer = threading.Timer(0.15, self._write, (path, later))
            timer.start()
            self.addCleanup(timer.cancel)
            t0 = time.monotonic()
            state, endpoint = reqbench.wait_clone_endpoint(
                path, self.EARLY, 9222, time.monotonic() + 5, watch, None)
            self.assertEqual(endpoint, "127.0.0.7:9222")
            self.assertEqual(state["config"]["network"]["loopback_ip"], "127.0.0.7")
            self.assertLess(time.monotonic() - t0, 2.0)

    def test_a_state_that_already_has_an_address_is_returned_without_waiting(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "vm-x.json")
            state = {"config": {"network": {"loopback_ip": "127.0.0.9"}}}
            self._write(path, state)
            watch = reqbench.DirWatch(d)
            self.addCleanup(os.close, watch.fd)
            self.assertEqual(
                reqbench.wait_clone_endpoint(path, state, 80, time.monotonic() + 5, watch, None),
                (state, "127.0.0.9:80"))

    def test_a_state_that_never_gets_an_address_times_out(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "vm-x.json")
            self._write(path, self.EARLY)
            watch = reqbench.DirWatch(d)
            self.addCleanup(os.close, watch.fd)
            with self.assertRaisesRegex(TimeoutError, "never named a host-side address"):
                reqbench.wait_clone_endpoint(
                    path, self.EARLY, 9222, time.monotonic() + 0.3, watch, None)

    def test_a_clone_that_exits_first_ends_the_wait_at_once(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "vm-x.json")
            self._write(path, self.EARLY)
            watch = reqbench.DirWatch(d)
            self.addCleanup(os.close, watch.fd)
            proc = subprocess.Popen(["true"])
            proc.wait()
            t0 = time.monotonic()
            with self.assertRaisesRegex(RuntimeError, "exited with status 0 before publishing"):
                reqbench.wait_clone_endpoint(
                    path, self.EARLY, 9222, time.monotonic() + 30, watch, proc)
            self.assertLess(time.monotonic() - t0, 2.0)



class FcvmPaths(unittest.TestCase):
    """The harness takes fcvm's state directory from `fcvm paths --json`, once per run."""

    def setUp(self):
        reqbench._FCVM_PATHS.clear()
        self.addCleanup(reqbench._FCVM_PATHS.clear)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name

    def fake(self, body):
        path = os.path.join(self.dir, "fcvm")
        with open(path, "w") as handle:
            handle.write("#!/bin/bash\n" + body)
        os.chmod(path, 0o755)
        return path

    def test_the_answer_is_fcvm_s(self):
        fcvm = state_fixture.write_fake_fcvm(
            os.path.join(self.dir, "fcvm"), "/run/example/state", "/data/example")
        self.assertEqual(reqbench.fcvm_paths(fcvm),
                         {"state_dir": "/run/example/state", "data_dir": "/data/example"})
        self.assertEqual(reqbench.fcvm_state_dir(fcvm), "/run/example/state")

    def test_the_binary_gets_the_clones_environment(self):
        fcvm = self.fake('printf \'{"state_dir": "%s/state", "data_dir": "%s"}\\n\' '
                         '"$FCVM_DATA_DIR" "$FCVM_DATA_DIR"\n')
        env = dict(os.environ, FCVM_DATA_DIR="/data/one")
        self.assertEqual(reqbench.fcvm_state_dir(fcvm, env), "/data/one/state")
        # Another data directory is another answer, not the cached one.
        env["FCVM_DATA_DIR"] = "/data/two"
        self.assertEqual(reqbench.fcvm_state_dir(fcvm, env), "/data/two/state")

    def test_the_answer_is_asked_once_per_run(self):
        calls = []

        def run(argv, **kwargs):
            calls.append(argv)
            return subprocess.CompletedProcess(
                argv, 0, '{"state_dir": "/s", "data_dir": "/d", "later": 1}\n', "")

        self.assertEqual(reqbench.fcvm_state_dir("/x/fcvm", {}, run), "/s")
        self.assertEqual(reqbench.fcvm_state_dir("/x/fcvm", {}, run), "/s")
        self.assertEqual(calls, [["/x/fcvm", "paths", "--json"]])

    def test_a_failed_call_names_the_command_and_its_stderr(self):
        fcvm = self.fake("echo 'Failed to load config' >&2\nexit 1\n")
        with self.assertRaises(RuntimeError) as raised:
            reqbench.fcvm_state_dir(fcvm)
        text = str(raised.exception)
        self.assertIn(f"{fcvm} paths --json", text)
        self.assertIn("status 1", text)
        self.assertIn("Failed to load config", text)
        # A failure is not cached: the next call asks again.
        self.assertEqual(reqbench._FCVM_PATHS, {})

    def test_a_binary_that_cannot_run_is_named(self):
        missing = os.path.join(self.dir, "no-such-fcvm")
        with self.assertRaisesRegex(RuntimeError, "no-such-fcvm paths --json` could not run"):
            reqbench.fcvm_state_dir(missing)

    def test_an_answer_without_a_field_is_refused(self):
        for printed, field in (('{"data_dir": "/d"}', "state_dir"),
                               ('{"state_dir": "/s"}', "data_dir"),
                               ('{"state_dir": "relative", "data_dir": "/d"}', "state_dir"),
                               ('{"state_dir": 3, "data_dir": "/d"}', "state_dir")):
            with self.subTest(printed=printed):
                reqbench._FCVM_PATHS.clear()
                fcvm = self.fake(f"echo '{printed}'\n")
                with self.assertRaisesRegex(RuntimeError, f"printed no absolute {field}"):
                    reqbench.fcvm_state_dir(fcvm)

    def test_an_answer_that_is_not_an_object_is_refused(self):
        for printed in ("not json", "[1, 2]"):
            with self.subTest(printed=printed):
                fcvm = self.fake(f"echo '{printed}'\n")
                with self.assertRaises(RuntimeError):
                    reqbench.fcvm_state_dir(fcvm)

    def test_main_takes_the_state_directory_from_fcvm(self):
        """No harness builds the state directory from its data root (main used to)."""
        source = inspect.getsource(reqbench.main_with_resources)
        self.assertIn("fcvm_state_dir(args.fcvm)", source)
        self.assertNotIn('"--state-dir"', source)


class StateLayoutReaders(unittest.TestCase):
    """The harness reads fcvm state layout STATE_LAYOUT (vms/<bucket>/, pids/<bucket>/)."""

    VM = "vm-0123456789abcdef0123456789abcdef"

    def store(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return state_fixture.make_store(os.path.join(tmp.name, "state"))

    def test_the_harness_reads_the_layout_fcvm_writes(self):
        # fcvm marked its stores 4 on 2026-12-13 and the harness kept refusing anything but 3,
        # so every fcvm render of pages mode failed at its first state read (#2760).
        import re
        with open(os.path.join(HERE, "..", "..", "src", "state", "manager.rs")) as handle:
            marked = re.findall(r'^const LAYOUT: &str = "([^"]+)";$', handle.read(), re.M)
        self.assertEqual(marked, [reqbench.STATE_LAYOUT])
        with open(os.path.join(HERE, "reqbench.sh")) as handle:
            self.assertIn(f'2>/dev/null)" != {reqbench.STATE_LAYOUT} ]', handle.read())

    def test_bucket_examples_from_the_contract(self):
        self.assertEqual(reqbench.bucket_of(self.VM), "ae")
        self.assertEqual(reqbench.bucket_of("vm-1"), "2d")
        self.assertEqual(reqbench.bucket_of(str(4242)), "03")
        self.assertEqual(reqbench.bucket_of("web"), "4b")

    def test_paths_follow_the_contract(self):
        self.assertEqual(reqbench.vm_state_path("/s", self.VM), f"/s/vms/ae/{self.VM}.json")
        self.assertEqual(reqbench.pid_bucket_dir("/s", 4242), "/s/pids/03")

    def test_store_without_layout_file_and_flat_states_is_refused(self):
        d = self.store()
        os.remove(os.path.join(d, "layout"))
        open(os.path.join(d, f"{self.VM}.json"), "w").close()
        with self.assertRaisesRegex(RuntimeError, "layout 1.*need an fcvm that writes it"):
            reqbench.require_state_layout(d)
        for call in (
            lambda: reqbench.state_path_baseline(d),
            lambda: reqbench.scan_state(d, 1, "n"),
            lambda: reqbench.find_state(d, 1, time.monotonic() + 1),
            lambda: reqbench.serve_uffd_mode(d, os.getpid(), "snap"),
        ):
            with self.assertRaises(RuntimeError):
                call()

    def test_other_layout_number_is_refused_and_empty_or_absent_store_is_not(self):
        d = self.store()
        with open(os.path.join(d, "layout"), "w") as f:
            f.write("2\n")
        with self.assertRaisesRegex(RuntimeError, "layout '2'") as refusal:
            reqbench.require_state_layout(d)
        # A matching binary does not change the marker: the refusal says what converts it.
        self.assertIn("stop it with the fcvm that started it", str(refusal.exception))
        self.assertIn("converts the store", str(refusal.exception))
        os.remove(os.path.join(d, "layout"))
        reqbench.require_state_layout(d)
        reqbench.require_state_layout(os.path.join(d, "absent"))

    def test_listing_skips_temp_files_and_names_lock_only_vms(self):
        d = self.store()
        done = state_fixture.write_vm_state(d, self.VM, {"vm_id": self.VM, "pid": 7})
        starting = reqbench.vm_state_path(d, "vm-1")
        os.makedirs(os.path.dirname(starting))
        open(starting + ".lock", "w").close()
        open(starting + ".tmp", "w").close()
        os.makedirs(os.path.join(d, "vms", "not-a-bucket"))
        self.assertEqual(sorted(reqbench.list_state_paths(d)), sorted([done, starting]))
        self.assertIsNone(reqbench.read_state_file(starting))

    def test_missing_vms_directory_and_buckets_list_nothing(self):
        d = self.store()
        self.assertEqual(reqbench.list_state_paths(d), [])
        self.assertEqual(reqbench.pid_state_paths(d, 4242), [])
        self.assertEqual(reqbench.state_path_baseline(d), frozenset())
        self.assertEqual(reqbench.scan_state(d, 4242, "n"), (None, None))

    def test_scan_finds_a_state_with_or_without_its_pid_entry(self):
        d = self.store()
        me = os.getpid()
        start = reqbench.proc_stat_fields(me)[3]
        state = {"vm_id": self.VM, "name": "n", "pid": me, "pid_start_time": start}
        path = state_fixture.write_vm_state(d, self.VM, state, pid_entry=False)
        self.assertEqual(reqbench.scan_state(d, me, fcvm_start_time=start), (path, state))
        state_fixture.write_vm_state(d, self.VM, state)
        self.assertEqual(reqbench.pid_state_paths(d, me), [path])
        self.assertEqual(reqbench.scan_state(d, me, "n", start), (path, state))
        self.assertEqual(reqbench.scan_state(d, me, "n", start + 1), (None, None))

    def test_stale_pid_entries_are_not_a_match(self):
        d = self.store()
        pid = 4242
        entry_dir = reqbench.pid_bucket_dir(d, pid)
        os.makedirs(entry_dir)
        open(os.path.join(entry_dir, f"{pid}.vm-gone"), "w").close()
        self.assertEqual(reqbench.scan_state(d, pid, fcvm_start_time=1), (None, None))
        other = {"vm_id": "vm-other", "pid": 99, "pid_start_time": 1}
        state_fixture.write_vm_state(d, "vm-other", other)
        open(os.path.join(entry_dir, f"{pid}.vm-other"), "w").close()
        self.assertEqual(reqbench.scan_state(d, pid, fcvm_start_time=1), (None, None))

    def test_state_that_vanishes_between_listing_and_read_is_skipped(self):
        d = self.store()
        path = state_fixture.write_vm_state(d, self.VM, {"vm_id": self.VM, "pid": 5})
        real = reqbench.read_state_file

        def vanish(p):
            os.remove(p)
            return real(p)

        with _subreaper_mock.patch.object(reqbench, "read_state_file", vanish):
            self.assertEqual(reqbench.scan_state(d, 5, "n"), (None, None))
        self.assertFalse(os.path.exists(path))

    def test_baseline_excludes_states_present_before_the_spawn(self):
        d = self.store()
        old = state_fixture.write_vm_state(
            d, self.VM, {"vm_id": self.VM, "name": "n", "pid": None}, pid_entry=False)
        base = reqbench.state_path_baseline(d)
        self.assertEqual(base, frozenset([old]))
        self.assertEqual(reqbench.scan_state(d, 0, "n", excluded_paths=base), (None, None))
        self.assertEqual(reqbench.scan_state(d, 0, "n")[0], old)

    def test_find_state_with_a_watch_started_before_any_bucket_exists(self):
        d = self.store()
        watch = reqbench.StateWatch(d)
        self.addCleanup(watch.close)
        me = os.getpid()
        start = reqbench.proc_stat_fields(me)[3]
        state = {"vm_id": self.VM, "name": "n", "pid": me, "pid_start_time": start}
        writer = threading.Timer(0.3, state_fixture.write_vm_state, (d, self.VM, state))
        writer.start()
        self.addCleanup(writer.join)
        began = time.monotonic()
        path, found = reqbench.find_state(
            d, me, time.monotonic() + 10, watch, "n", fcvm_start_time=start)
        self.assertEqual(found, state)
        self.assertEqual(path, reqbench.vm_state_path(d, self.VM))
        self.assertLess(time.monotonic() - began, 5)

    def test_watch_sees_a_rename_into_a_bucket_made_after_the_watch(self):
        d = self.store()
        watch = reqbench.StateWatch(d)
        self.addCleanup(watch.close)
        watch.drain()
        os.makedirs(os.path.join(d, "vms", reqbench.bucket_of(self.VM)))
        watch.drain()  # adds the new bucket's watch
        state_fixture.write_vm_state(d, self.VM, {"vm_id": self.VM, "pid": None}, lock=False)
        self.assertTrue(watch.wait(2.0))

    def test_exchange_publish_events_on_the_temp_name_do_not_hide_the_state(self):
        d = self.store()
        me = os.getpid()
        start = reqbench.proc_stat_fields(me)[3]
        watch = reqbench.StateWatch(d)
        self.addCleanup(watch.close)
        state = {"vm_id": self.VM, "name": "n", "pid": me, "pid_start_time": start}
        path = state_fixture.write_vm_state(d, self.VM, state)
        # A replace publishes by exchange: the old state is left in .json.tmp, then unlinked.
        with open(path + ".tmp", "w") as f:
            json.dump(state, f)
        os.rename(path + ".tmp", path + ".x")
        os.rename(path + ".x", path)
        open(path + ".tmp", "w").close()
        os.unlink(path + ".tmp")
        watch.drain()
        self.assertEqual(reqbench.list_state_paths(d), [path])
        self.assertEqual(reqbench.scan_state(d, me, fcvm_start_time=start), (path, state))

    def test_serve_mode_ignores_a_stale_entry_and_finds_the_serve(self):
        d = self.store()
        me = os.getpid()
        entry_dir = reqbench.pid_bucket_dir(d, me)
        os.makedirs(entry_dir)
        open(os.path.join(entry_dir, f"{me}.vm-gone"), "w").close()
        state_fixture.write_vm_state(d, "vm-serve", {
            "vm_id": "vm-serve", "pid": me,
            "pid_start_time": reqbench.proc_stat_fields(me)[3],
            "config": {"process_type": "serve", "snapshot_name": "snap", "uffd_mode": "minor"}})
        self.assertEqual(reqbench.serve_uffd_mode(d, me, "snap"), "minor")

class AssertVmArtifactsAbsent(unittest.TestCase):
    """reqbench.sh's leak check must look where layout STATE_LAYOUT keeps a VM's files."""

    VM = "vm-0123456789abcdef0123456789abcdef"

    def run_check(self, state_dir, data_root):
        script = open(os.path.join(HERE, "reqbench.sh")).read()
        start = script.index("assert_vm_artifacts_absent() {")
        body = script[start:script.index("\n}\n", start) + 3]
        return subprocess.run(
            ["bash", "-c", f"log() {{ echo \"$*\" >&2; }}\n{body}\n"
             f"assert_vm_artifacts_absent {self.VM}"],
            env=dict(os.environ, STATE_DIR=state_dir, DATA_ROOT=data_root),
            capture_output=True, text=True)

    def test_each_leftover_is_reported_and_a_clean_store_passes(self):
        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            self.assertEqual(self.run_check(state_dir, d).returncode, 0)
            path = reqbench.vm_state_path(state_dir, self.VM)
            os.makedirs(os.path.dirname(path))
            for suffix in ("", ".lock", ".tmp"):
                with self.subTest(suffix=suffix):
                    open(path + suffix, "w").close()
                    result = self.run_check(state_dir, d)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn(path + suffix, result.stderr)
                    os.remove(path + suffix)
            os.makedirs(reqbench.vm_disk_dir(d, self.VM))
            self.assertEqual(self.run_check(state_dir, d).returncode, 1)

    def test_a_store_of_another_layout_is_not_reported_clean(self):
        with tempfile.TemporaryDirectory() as d:
            state_dir = state_fixture.make_store(os.path.join(d, "state"))
            for marker in ("2\n", None):
                with self.subTest(marker=marker):
                    layout = os.path.join(state_dir, "layout")
                    if marker is None:
                        os.remove(layout)
                    else:
                        with open(layout, "w") as f:
                            f.write(marker)
                    result = self.run_check(state_dir, d)
                    self.assertEqual(result.returncode, 1, result.stderr)
                    self.assertIn("layout", result.stderr)



class ClonePastaPidLookup(unittest.TestCase):
    """The forensic dump names a clone's own pasta by the pid file in the runtime
    directory its state records, the file ``src/network/pasta.rs`` writes."""

    def test_the_lookup_finds_the_pid_file_the_clone_s_state_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            runtime = os.path.join(tmp, "vm", "0123456789abcdef")
            os.makedirs(runtime)
            with open(os.path.join(runtime, "pasta.pid"), "w") as handle:
                handle.write("4242\n")
            state = {"vm_id": "vm-" + "0123456789abcdef" * 2,
                     "config": {"vm_runtime_dir": runtime}}
            pasta = reqbench.clone_pasta_pid(state)
            self.assertEqual(pasta.get("pid"), 4242, pasta)
            self.assertEqual(pasta["pid_file"], os.path.join(runtime, "pasta.pid"))

    def test_a_state_without_the_record_says_so(self):
        pasta = reqbench.clone_pasta_pid({"vm_id": "vm-" + "0" * 32, "config": {}})
        self.assertNotIn("pid", pasta)
        self.assertIn("vm_runtime_dir", pasta["error"])

if __name__ == "__main__":
    unittest.main(verbosity=2)


class NoConfusableIdentifiers(unittest.TestCase):
    """No bench source may contain a Cyrillic homoglyph.

    `reqstages.py` had a variable whose name was Latin `g` followed by CYRILLIC SMALL
    LETTER O (U+043E) rather than Latin `o`. It runs, and it is indistinguishable on
    screen from `go`, so anyone who types the name they can plainly see gets a NameError
    on a variable that is right there. The same trap exists for U+0441/c, U+0435/e,
    U+0430/a, U+0440/p, U+0445/x.

    This file states those characters by CODEPOINT, never literally: an earlier version
    spelled them out and the guard flagged its own docstring, which is funny once and
    useless afterwards.

    A reviewer caught the first one. This catches the next.
    """

    def test_no_cyrillic_homoglyphs_in_bench_sources(self):
        import pathlib

        here = pathlib.Path(__file__).parent
        offenders = []
        for path in sorted(here.glob("*.py")) + sorted(here.glob("*.sh")):
            text = path.read_text(encoding="utf-8", errors="replace")
            for lineno, line in enumerate(text.split("\n"), 1):
                bad = [ch for ch in line if 0x0400 <= ord(ch) <= 0x04FF]
                if bad:
                    offenders.append(
                        f"{path.name}:{lineno} contains {[hex(ord(c)) for c in bad]} "
                        f"in: {line.strip()[:70]}"
                    )
        self.assertEqual(
            offenders,
            [],
            "Cyrillic characters found in bench sources. If one sits inside an identifier "
            "it is a homoglyph trap: the name reads as ASCII and is not.\n"
            + "\n".join(offenders),
        )


class TimedWsUpgradeDiagnostics(unittest.TestCase):
    """A WebSocket-upgrade failure must still report the socket it failed on.

    `ws = TimedWs(...)` binds `ws` only when the constructor RETURNS, so a
    failure during the HTTP upgrade left the name unbound and cdpdrive's
    handler emitted a transport failure with no `socket_local`, `socket_peer`
    or `socket_so_error` — the three fields that say WHICH connection died.
    Red before the fix: `AssertionError: socket diagnostics missing: []`.
    """

    def _serve_once(self, respond: bytes):
        import socket as _socket
        import threading as _threading

        listener = _socket.socket(_socket.AF_INET, _socket.SOCK_STREAM)
        listener.setsockopt(_socket.SOL_SOCKET, _socket.SO_REUSEADDR, 1)
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        port = listener.getsockname()[1]

        def run():
            conn, _ = listener.accept()
            try:
                conn.recv(4096)
                conn.sendall(respond)
            except OSError:
                pass
            finally:
                conn.close()
                listener.close()

        thread = _threading.Thread(target=run, daemon=True)
        thread.start()
        return port, thread

    def test_upgrade_rejection_carries_socket_diagnostics(self):
        import importlib.util
        import pathlib
        import socket as _socket

        here = pathlib.Path(__file__).parent
        spec = importlib.util.spec_from_file_location("cdpdrive", here / "cdpdrive.py")
        cdpdrive = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cdpdrive)
        render = importlib.import_module("render") if False else None
        spec_r = importlib.util.spec_from_file_location("render", here / "render.py")
        render = importlib.util.module_from_spec(spec_r)
        spec_r.loader.exec_module(render)

        # A server that completes TCP and then REJECTS the upgrade: the failure
        # lands after self.sock exists, which is the case that lost diagnostics.
        port, thread = self._serve_once(b"HTTP/1.1 403 Forbidden\r\n\r\n")
        with self.assertRaises(ConnectionError) as caught:
            cdpdrive.TimedWs(render, f"ws://127.0.0.1:{port}/devtools/page/x", time.monotonic() + 5)
        thread.join(timeout=5)

        diagnostics = getattr(caught.exception, "fcvm_socket_diagnostics", {})
        self.assertEqual(
            sorted(diagnostics),
            ["socket_local", "socket_peer", "socket_so_error"],
            f"socket diagnostics missing: {sorted(diagnostics)}. An upgrade failure "
            "must still say which connection died; the values have to be read while "
            "the socket is open, since a closed one raises EBADF and drive() "
            "swallows that.",
        )
        self.assertEqual(diagnostics["socket_local"][0], "127.0.0.1")
        self.assertEqual(diagnostics["socket_peer"][1], port)
        self.assertIsInstance(diagnostics["socket_so_error"], int)


class HarnessIdentity(unittest.TestCase):
    """harness_sha256 must cover every staged script that defines a sample.

    The staged runtime bundle (reqbench.sh's `for source in ...` list) is what
    actually runs; a script in the bundle but not in the hash means two runs
    with different driver code can carry the same harness identity. That was
    real: wddrive.py defined every webkit sample while harness_sha256 omitted
    it.
    """

    def test_harness_hash_covers_every_staged_request_script(self):
        sh = open(os.path.join(HERE, "reqbench.sh")).read()
        m = re.search(r"runtime_sources=\(([^)]+)\)", sh)
        self.assertIsNotNone(m, "staged source list not found in reqbench.sh")
        staged = set(m.group(1).split())
        # reqanalyze.py is staged (the analysis step runs from the bundle) but
        # defines no request sample; the scale run executes from the same bundle.
        import reqscale
        self.assertEqual(
            staged,
            set(reqbench.HARNESS_SOURCES) | {"reqanalyze.py"} | set(reqscale.HARNESS_SOURCES))


# `make` invoked as a command in a repository script, ignoring comment lines:
# a flag or a target may follow it, or the command may end there (a bare
# `make` runs the default target, which reaches cargo-target-link the same
# way). Prose about make in comments does not count. Used by MakefileBenchGraph to refuse a leased
# recipe whose script would reach cargo-target-link through a sub-make.
MAKE_CALL = re.compile(
    r"(?:^|[\s;&|(`])(make(?:\s+(?:-[A-Za-z]|[A-Za-z_][\w./-]*))?)(?=\s|$|[;&|)`])", re.M
)


def script_runs_make(text):
    """The matched `make ...` invocation in `text`, or None."""
    code = "\n".join(src_line for src_line in text.splitlines()
                     if not src_line.lstrip().startswith("#"))
    m = MAKE_CALL.search(code)
    return m.group(1) if m else None


class MakefileBenchGraph(unittest.TestCase):
    """The Chromium bench make targets must encode their real dependencies.

    Watched red 2026-08-13 against the PHASE?=run single-target Makefile:
    every assertion failed with "bench-chromium-request-golden not found in
    make database" (and the PHASE target still present). That day's golden had
    failed at RUNTIME instead — "Custom firecracker not found ... Run: fcvm
    setup --kernel-profile default" — because the only make entry point
    depended on `build` alone and nothing expressed the asset dependency.
    """

    REPO = os.path.dirname(os.path.dirname(HERE))

    @classmethod
    def setUpClass(cls):
        out = subprocess.run(
            ["make", "-C", cls.REPO, "-pq", "help"],
            capture_output=True, text=True, timeout=120)
        # -q exits 0/1 for up-to-date/rebuild-needed; 2 means make itself
        # FAILED to parse — and it still prints a partial database, so
        # trusting stdout alone lets a broken Makefile pass every structural
        # assertion below (codex P2, 2026-08-14).
        cls.make_rc = out.returncode
        cls.make_stderr = out.stderr[-2000:]
        cls.rules = {}
        cls.recipes = {}
        cls.phony = set()
        # Target-specific SHELL assignments, printed as
        # "<target>: SHELL := <path>" (`private` is not echoed). The rule
        # parser below skips every line carrying "=", so they are read here.
        cls.target_shell = {}
        cur = None
        for line in out.stdout.splitlines():
            if line.startswith("\t") and cur:
                cls.recipes.setdefault(cur, []).append(line)
                continue
            if line.startswith(".PHONY:"):
                cls.phony.update(line.partition(":")[2].split())
                continue
            shell = re.match(r"^([^\s:#]+):\s+SHELL\s*:?=\s*(.+?)\s*$", line)
            if shell:
                cls.target_shell[shell.group(1)] = shell.group(2)
                continue
            if line.startswith("#"):
                # -p interleaves "# recipe to execute (from ...)" comments
                # between a rule and its recipe: keep cur so the recipe
                # lines that follow still attach to their target.
                continue
            # Rule lines sit at column 0 as "target: prereqs". Skip recipes,
            # special targets, and target-specific variable lines
            # ("bench-quick: BENCH_ARGS := ..."), which contain "=".
            if not line or line[0] in "\t." or "=" in line or ":" not in line:
                cur = None
                continue
            tgt, _, prereqs = line.partition(":")
            cur = tgt.strip()
            cls.rules.setdefault(cur, set()).update(prereqs.split())

    def prereqs(self, target):
        self.assertIn(target, self.rules,
                      f"{target} not found in make database")
        return self.rules[target]

    def closure(self, target):
        seen, stack = set(), [target]
        while stack:
            for p in self.rules.get(stack.pop(), ()):
                if p not in seen:
                    seen.add(p)
                    stack.append(p)
        return seen

    def test_make_database_is_from_a_parsable_makefile(self):
        self.assertIn(self.make_rc, (0, 1),
                      f"make -pq exited {self.make_rc} (fatal parse error) — "
                      f"the database below it is partial and every other "
                      f"assertion in this class is vacuous. stderr: "
                      f"{self.make_stderr}")

    def test_make_call_detector_classifies_known_cases(self):
        """The detector behind the leased-recipe rule must see every way a
        script hands control to make, and none of the ways it merely talks
        about it. RED BEFORE THE FIX: a bare `make` ending a line (`cd sub &&
        make`, or `make` alone) was missed, because the pattern demanded
        whitespace and an argument after the word.
        """
        runs = {
            'make -C "$REPO" bench-chromium-request-golden': "make -C",
            "cd bench && make": "make",
            "make\n": "make",
            "  make; echo done": "make",
            "(make)": "make",
            "make build 2>&1 | tee log": "make build",
        }
        for text, expect in runs.items():
            self.assertEqual(script_runs_make(text), expect, text)
        for text in (
            "# so make - not the operator - walks the graph",
            "echo makes the host resolve",
            "cmake --build .",
            "gmake all",
        ):
            self.assertIsNone(script_runs_make(text), text)

    def test_leased_recipes_never_run_a_script_that_runs_make(self):
        """A recipe under TARGET_LEASE_SHELL holds the target generation's
        shared lease for each of its lines, and every child inherits it.
        cargo-target-link.sh, the prerequisite of every build-shaped target,
        takes that generation exclusively before it publishes, so a leased
        recipe whose script runs `make` reaches the link script through the
        sub-make and waits on its own ancestor forever.

        Observed 2026-09-02 on a parallel box: `make bench-chromium-corpus`
        -> corpus_campaign.sh -> `make -C $REPO bench-chromium-request-golden`
        -> cargo-target-link.sh, `flock -x` parked in locks_lock_inode_wait
        with the box at load 0.00, until killed.

        RED BEFORE THE FIX: bench-chromium-corpus ran under the lease shell and
        its recipe stages bench/chromium/corpus_campaign.sh, which runs
        `make -C` once per phase.
        """
        wrapper = "scripts/cargo-target-run.sh"
        leased = sorted(t for t, sh in self.target_shell.items() if sh.endswith(wrapper))
        self.assertTrue(leased, "no target names the lease wrapper as its SHELL; "
                        "the target-specific SHELL parser found nothing")
        # Repository scripts a recipe line names, whatever it does with them
        # (the corpus recipe copies its orchestrator before running the copy).
        script_ref = re.compile(r"(?:bench/chromium|scripts)/[A-Za-z0-9_.-]+\.(?:sh|py)")
        offenders = []
        for target in leased:
            for line in self.recipes.get(target, []):
                for rel in sorted(set(script_ref.findall(line))):
                    path = os.path.join(self.REPO, rel)
                    if not os.path.isfile(path):
                        continue
                    with open(path, encoding="utf-8") as f:
                        call = script_runs_make(f.read())
                    if call:
                        offenders.append(f"{target}: {rel} runs `{call}`")
        self.assertEqual(
            offenders, [],
            "a recipe that runs under the target lease must not run a script that "
            "invokes make: the sub-make's cargo-target-link prerequisite waits on the "
            "lease this recipe already holds, forever. Lease the recipe's own target/ "
            "reads one command at a time (`$(TARGET_LEASE_SHELL) <cmd>`) instead: "
            + "; ".join(offenders))

    def test_golden_depends_on_binary_and_assets(self):
        p = self.prereqs("bench-chromium-request-golden")
        self.assertIn("bench-chromium-request-build", p)
        self.assertIn("setup-default", p)

    def test_image_build_depends_on_fcvm_build(self):
        self.assertIn("build", self.prereqs("bench-chromium-request-build"))

    def test_measured_phases_never_rebuild(self):
        # verify/run stage the CURRENT binary into the runtime bundle, and the
        # run refuses a golden whose provenance records a different bundle
        # hash. A `build` prerequisite here could swap the binary between
        # golden and run: the seal would fail closed, but the chain would be
        # self-breaking. The binary under test comes from the golden-time
        # build, so these targets must not rebuild anything — TRANSITIVELY:
        # a direct-only check passes `run: bench-chromium-request-build`,
        # which rebuilds through its own deps (codex P2, 2026-08-14).
        for t in ("bench-chromium-request-run", "bench-chromium-request-verify",
                  "bench-chromium-request-diag", "bench-webkit-request-diag"):
            c = self.closure(t)
            for forbidden in ("build", "setup-default", "cargo-target-link"):
                self.assertNotIn(forbidden, c,
                                 f"{t} transitively reaches {forbidden}")

    def test_bench_targets_are_phony(self):
        # A stray file named like a target silently suppresses its recipe;
        # make then reports "up to date" and nothing runs.
        for t in ("bench-chromium-request-build", "bench-chromium-request-golden",
               "bench-chromium-request-verify", "bench-chromium-request-run",
               "bench-chromium-request-all", "bench-chromium-hostcdp",
               "bench-chromium-fault", "bench-chromium-request-diag",
               "bench-webkit-request-diag"):
            self.assertIn(t, self.phony, f"{t} missing from .PHONY")

    def test_webkit_run_forwards_the_measurement_knobs(self):
        # Without the forwarding, `make bench-webkit-request-run REPS=202`
        # silently ran reqbench.sh's default rep count and wrote to a
        # RUNID-derived directory while analyze-chromium-request read the
        # empty $(RESULTS).
        recipe = "\n".join(self.recipes.get("bench-webkit-request-run", []))
        for knob in ("BACKEND", "REPS", "WARMUP", "RESULTS"):
            self.assertIn(f'{knob}="$({knob})"', recipe,
                          f"bench-webkit-request-run does not forward {knob}")

    def test_webkit_build_routes_through_the_healthcheck_assert(self):
        # A raw `podman build` here skips cmd_build's HEALTHCHECK assertion,
        # so an image that lost its healthcheck (OCI format drop) snapshots a
        # cold browser and the golden gate cannot notice.
        recipe = "\n".join(self.recipes.get("bench-webkit-request-build", []))
        self.assertIn("reqbench.sh build", recipe)
        self.assertNotIn("podman build", recipe)

    def test_fault_target_provisions_its_hugepage_pool(self):
        # faultbench selects uffd-huge-minor whenever the huge golden exists,
        # and bench.sh restores the pool (commonly to zero) after creating
        # that golden — so without provisioning here the new entry point
        # fails immediately after the workflow that creates its own
        # prerequisite (codex P1, 2026-08-14).
        recipe = "\n".join(self.recipes.get("bench-chromium-fault", []))
        # Three reads of the knob: current-value cat, the grow write, and
        # the POST-WRITE reread. Linux accepts the write even when
        # fragmentation delivers fewer pages, so a recipe that never
        # rereads reports a pool it does not have (codex round 2).
        self.assertGreaterEqual(recipe.count("nr_hugepages"), 3,
                                "fault recipe must reread the pool "
                                "after growing it")
        self.assertIn("ERROR", recipe,
                      "short delivery must fail the target")
        # Growth is gated on the huge golden existing: a file-4k-only
        # run must not reserve gigabytes it will never touch.
        self.assertIn("cb-golden-huge", recipe,
                      "pool growth must be gated on the huge golden")
        # And the grow must hold the cross-harness pool lock (codex P1,
        # PR #815): the pool is host-global and reqbench/faultbench/bench.sh
        # all write it.
        self.assertIn("scripts/hugepage-pool-lock.sh", recipe,
                      "fault recipe must take the shared pool lock through the helper")
        # The helper (PR #868) opens the lock READ-ONLY, never with O_CREAT,
        # and creates it atomically when absent (sudo when the data root is
        # root-owned: fresh boxes, CodeRabbit round 2 on PR #815). A recipe
        # that touches, chowns, or chmods the lock itself is the bug coming
        # back: a root-created file is refused by fs.protected_regular on the
        # next unprivileged O_CREAT open, and a chown races between users.
        self.assertNotRegex(recipe, r"(touch|chown|chmod)[^\n]*hugepage-pool\.lock",
                            "fault recipe must not create, chown, or chmod the lock")

    def test_run_help_documents_tag(self):
        # Following the documented huge flow without TAG= on the run line
        # measures the DEFAULT 4K tag while the huge golden sits unused
        # (codex P2, 2026-08-14).
        help_lines = [ln for ln in self.recipes.get("help", [])
                      if "bench-chromium-request-run" in ln]
        self.assertTrue(help_lines, "run target missing from help")
        self.assertIn("TAG=", help_lines[0])

    def test_diag_targets_are_sealed_phases_that_forward_their_knobs(self):
        """The diag runs on the golden the run uses, under the same seal:
        no build dependency, its knobs forwarded the way run forwards
        BACKEND and RESULTS (a Makefile default is not exported to the
        recipe on its own), a help line naming TAG= and DIAG_URLS=.

        Watched red 2026-08-28 at 55d6fb7d: `bench-chromium-request-diag
        not found in make database`.
        """
        for t in ("bench-chromium-request-diag", "bench-webkit-request-diag"):
            self.assertEqual(self.prereqs(t), set(), f"{t} has prerequisites")
            c = self.closure(t)
            for forbidden in ("build", "setup-default", "cargo-target-link"):
                self.assertNotIn(forbidden, c, f"{t} transitively reaches {forbidden}")
            self.assertIn(t, self.phony, f"{t} missing from .PHONY")
            recipe = "\n".join(self.recipes.get(t, []))
            self.assertIn("reqbench.sh diag", recipe)
            for knob in ("BACKEND", "DIAG_URLS", "DIAG_REPS", "DIAG_EXPECT_IPS",
                         "DIAG_MAX_LOAD_MS", "RESULTS"):
                self.assertIn(f'{knob}="$({knob})"', recipe,
                              f"{t} does not forward {knob}")
            help_lines = [ln for ln in self.recipes.get("help", []) if t in ln]
            self.assertTrue(help_lines, f"{t} missing from help")
            for knob in ("TAG=", "DIAG_URLS=", "DIAG_EXPECT_IPS=", "DIAG_MAX_LOAD_MS="):
                self.assertIn(knob, help_lines[0], f"{t} help line lacks {knob}")
        webkit = "\n".join(self.recipes.get("bench-webkit-request-diag", []))
        self.assertIn("ENGINE=webkit", webkit)
        self.assertIn("cb-req-webkit", webkit, "the webkit diag does not default to the webkit tag")

    def test_the_webkit_diag_recipe_reaches_reqbench_under_a_tag_holding_shell_syntax(self):
        """`make bench-webkit-request-diag 'TAG=x #'` expanded TAG unquoted:
        bash saw `TAG=x # ... bash bench/chromium/reqbench.sh diag`, an
        assignment followed by a comment, and the target exited 0 having run
        nothing. reqbench.sh is what refuses a bad TAG; it has to be reached.
        A bash stub on PATH stands in for the recipe's `bash`; make's own
        SHELL is /bin/bash by absolute path and is not intercepted.
        """
        with tempfile.TemporaryDirectory() as d:
            binx = os.path.join(d, "bin")
            os.makedirs(binx)
            log = os.path.join(d, "bash-argv")
            stub = os.path.join(binx, "bash")
            with open(stub, "w") as handle:
                handle.write('#!/bin/sh\nprintf \'%s\\n\' "TAG=$TAG" "ENGINE=$ENGINE" "$@" '
                             '> "$STUB_BASH_LOG"\n')
            os.chmod(stub, 0o755)
            env = dict(os.environ)
            for key in ("TAG", "ENGINE", "RESULTS", "BACKEND", "DIAG_URLS", "DIAG_REPS",
                        "DIAG_EXPECT_IPS", "DIAG_MAX_LOAD_MS"):
                env.pop(key, None)
            env.update(PATH=binx + os.pathsep + env["PATH"], STUB_BASH_LOG=log)
            out = subprocess.run(
                ["make", "-C", self.REPO, "bench-webkit-request-diag", "TAG=x #",
                 f"RESULTS={d}/results"],
                env=env, capture_output=True, text=True, timeout=120)
            self.assertTrue(os.path.exists(log),
                            f"reqbench.sh was never reached (make rc={out.returncode}):\n"
                            f"{out.stdout}\n{out.stderr}")
            with open(log) as handle:
                lines = handle.read().splitlines()
            self.assertEqual(lines[0], "TAG=x #", lines)
            self.assertEqual(lines[1], "ENGINE=webkit", lines)
            self.assertEqual(lines[-2:], ["bench/chromium/reqbench.sh", "diag"], lines)

    def test_full_chain_and_companion_benches(self):
        p = self.prereqs("bench-chromium-request-all")
        self.assertIn("build", p)
        self.assertIn("setup-default", p)
        self.assertIn("bench-chromium-request-build",
                      self.prereqs("bench-chromium-hostcdp"))
        fp = self.prereqs("bench-chromium-fault")
        self.assertIn("build", fp)
        self.assertIn("setup-default", fp)

    def test_hostcdp_entrypoint_supplies_standalone_comparison_semantics(self):
        """The Make entry point must satisfy hostcdp.sh's explicit producer
        contract while preserving command-line overrides.

        A bare `bash hostcdp.sh` reaches the producer with no comparison label
        or CPU-budget meaning and is refused before it can measure anything.
        """
        recipe = "\n".join(self.recipes.get("bench-chromium-hostcdp", []))
        self.assertIn("${COMPARISON_LABEL-standalone}", recipe)
        self.assertIn("${CPU_BUDGET-unlimited}", recipe)
        self.assertIn("bash bench/chromium/hostcdp.sh", recipe)

    def test_phase_indirection_is_gone(self):
        # NO LEGACY: the PHASE?=run single target could not express
        # inter-phase dependencies and is exactly how a golden ran on a box
        # with no firecracker asset. Its survival (including as a stray
        # .PHONY entry) means the clean break did not happen.
        self.assertNotIn("bench-chromium-request", self.rules)
        self.assertNotIn("bench-chromium-request", self.phony)


class HugepageGuards(unittest.TestCase):
    """reqbench.sh must fail closed around hugepage goldens.

    Watched red 2026-08-14 before the fix: `ensure_hugepage_pool` and
    `hugepage_snapshot_state` did not exist (bash: command not found), and
    `cmd_run BACKEND=file` against a hugepage-snapshot fixture sailed past
    the missing check into guard_quiet. Codex P1s: (a) a hugepage golden
    restored with BACKEND=file silently starts a UFFD server while the
    record says backend=file — the analyzer then gates MISLABELED data;
    (b) the pool grow was golden-only and fixed at 2048 pages, ignoring
    MEM and later phases (a 2050 MiB guest needs 4100 pages; a rebooted
    box re-runs verify/run with an empty pool).
    """

    SH = os.path.join(HERE, "reqbench.sh")

    def _bash(self, snippet, env_extra=None, hugepages="true"):
        d = tempfile.mkdtemp(prefix="hugeguard-")

        def _cleanup(path=d):
            shutil.rmtree(path)
            assert not os.path.exists(path), f"cleanup left {path}"

        self.addCleanup(_cleanup)
        snapdir = os.path.join(d, "data", "snapshots", "tag-under-test")
        os.makedirs(snapdir)
        with open(os.path.join(snapdir, "config.json"), "w") as f:
            f.write('{"metadata": {"hugepages": %s, "memory_mib": 4096}}'
                    % hugepages)
        pool = os.path.join(d, "nr_hugepages")
        with open(pool, "w") as f:
            f.write("100\n")
        binx = os.path.join(d, "bin")
        os.makedirs(binx)
        with open(os.path.join(binx, "sudo"), "w") as f:
            f.write('#!/bin/bash\nexec "$@"\n')
        os.chmod(os.path.join(binx, "sudo"), 0o755)
        env = dict(os.environ)
        env.update(
            PATH=binx + os.pathsep + env["PATH"],
            TAG="tag-under-test",
            DATA_ROOT=os.path.join(d, "data"),
            # The phases ask fcvm for its state directory first.
            FCVM=state_fixture.write_fake_fcvm(
                os.path.join(d, "fcvm"), os.path.join(d, "data", "state")),
            HUGEPAGE_POOL_FILE=pool,
            MEM="1024",
            RESULTS=os.path.join(d, "results"),
        )
        env.update(env_extra or {})
        r = subprocess.run(
            ["bash", "-c", f'source "{self.SH}" && {snippet}'],
            capture_output=True, text=True, env=env, timeout=60)
        return r, pool

    def test_pool_grows_to_mem_derived_need(self):
        r, pool = self._bash("ensure_hugepage_pool")
        self.assertEqual(r.returncode, 0, r.stderr)
        # 1024 MiB / 2 MiB per page = 512 per VM; x4 for backing + prepare
        # VM + two teardown-overlapping clones.
        self.assertEqual(open(pool).read().strip(), "2048")

    def test_pool_need_scales_with_mem(self):
        r, pool = self._bash("ensure_hugepage_pool", {"MEM": "2050"})
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(open(pool).read().strip(), "4100")

    def test_pool_grow_failure_is_fatal(self):
        # sudo "succeeds" but the write never lands (the kernel could not
        # deliver contiguous pages): the phase must stop, not measure a
        # hugepage cell on a starved pool.
        r, _ = self._bash('sudo() { :; }; ensure_hugepage_pool')
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("pool only", r.stdout + r.stderr,
                      "must fail via the reread check, not incidentally")

    def test_snapshot_state_reads_metadata(self):
        for js, want in (("true", "huge"), ("false", "normal")):
            r, _ = self._bash("hugepage_snapshot_state", hugepages=js)
            self.assertEqual(r.stdout.strip(), want, r.stderr)
        r, _ = self._bash('TAG=missing-tag hugepage_snapshot_state')
        self.assertEqual(r.stdout.strip(), "unknown")

    def test_cmd_run_refuses_file_backend_on_hugepage_snapshot(self):
        r, _ = self._bash("BACKEND=file cmd_run")
        self.assertEqual(r.returncode, 2, f"stdout={r.stdout} stderr={r.stderr}")
        self.assertIn("BACKEND=uffd", r.stdout + r.stderr)

    def test_cmd_diag_rejects_its_knobs_before_touching_the_pool(self):
        """A refused DIAG_REPS must not first reserve gigabytes of hugepages
        (the fixture snapshot is huge and would size the pool to 8192)."""
        for knobs in ({"DIAG_REPS": "0"}, {"DIAG_MAX_LOAD_MS": "15s"},
                      {"BACKEND": "typo"}):
            with self.subTest(knobs=knobs):
                r, pool = self._bash("cmd_diag", knobs)
                self.assertEqual(r.returncode, 2, f"stdout={r.stdout} stderr={r.stderr}")
                self.assertEqual(open(pool).read().strip(), "100",
                                 "the pool was grown before the knobs were checked")

    def test_cmd_diag_fails_closed_on_unknown_state(self):
        r, pool = self._bash("TAG=missing-tag cmd_diag", {"BACKEND": "uffd"})
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("hugepage state", r.stdout + r.stderr)
        self.assertEqual(open(pool).read().strip(), "100")


class HugepageGuardsRound2(unittest.TestCase):
    """Second codex round on the hugepage guards.

    Watched red 2026-08-14 before the fix: `snapshot_memory_mib` did not
    exist; `ensure_hugepage_pool` accepted odd MEM (2051 -> grew the pool,
    exit 0) and sized from ambient MEM rather than the snapshot's recorded
    memory_mib; `cmd_verify` treated unknown hugepage state as non-huge and
    sailed on toward serve (fail-open when jq or the config is missing).
    """

    SH = HugepageGuards.SH
    _bash = HugepageGuards._bash

    def test_pool_sizes_from_snapshot_memory(self):
        # The fixture snapshot records memory_mib=4096: verify/run must size
        # from THAT, not from the caller's ambient MEM (default 1024) — an
        # 8 GiB golden verified after a reboot would otherwise provision a
        # quarter of what the first clone needs.
        r, pool = self._bash(
            'ensure_hugepage_pool "$(snapshot_memory_mib)"')
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(open(pool).read().strip(), "8192")

    def test_pool_rejects_odd_mem(self):
        r, pool = self._bash( "ensure_hugepage_pool",
                                   {"MEM": "2051"})
        self.assertNotEqual(r.returncode, 0,
                            "odd MEM must fail before touching the pool "
                            "(fcvm rejects it AFTER we would have reserved "
                            "gigabytes)")
        self.assertEqual(open(pool).read().strip(), "100",
                         "pool must be untouched on rejection")

    def test_verify_fails_closed_on_unknown_state(self):
        # jq missing / config unreadable => unknown. Proceeding as if
        # non-huge is exactly the fail-open shape this repo bans.
        r, _ = self._bash( "TAG=missing-tag cmd_verify")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("hugepage state", r.stdout + r.stderr)


class SnapshotLockHeldAcrossRun(unittest.TestCase):
    """Codex P1 (PR #815): the backend classification must happen under the
    snapshot generation lock and the lock must stay held through the driver
    handoff — otherwise another fcvm command can replace $TAG between the
    hugepage_snapshot_state read and the run, and a same-shaped hugepage
    generation slips past the BACKEND=file refusal (mislabeled data).

    Watched red 2026-08-14: the exclusive-flock probe inside the stub driver
    SUCCEEDED (no lock held during the run) and the pool-lease probe likewise.
    """

    SH = HugepageGuards.SH
    _bash = HugepageGuards._bash

    def test_fcvm_data_dir_is_aligned_with_data_root(self):
        # fcvm resolves its snapshot paths (and therefore the generation
        # lock file) from FCVM_DATA_DIR; reqbench derives DATA_ROOT
        # independently. Without exporting the alignment, the two processes
        # can lock DIFFERENT files and the generation lock is theater
        # (CodeRabbit round 2, PR #815).
        r, _ = self._bash('echo "FCVM_DATA_DIR=[$FCVM_DATA_DIR]"')
        self.assertIn("FCVM_DATA_DIR=[", r.stdout)
        self.assertNotIn("FCVM_DATA_DIR=[]", r.stdout,
                         "reqbench.sh must export FCVM_DATA_DIR=$DATA_ROOT")

    def test_generation_lock_held_shared_through_driver(self):
        # The stub driver tries to take the generation lock EXCLUSIVE; if
        # cmd_run holds it SHARED across the handoff, that must fail.
        r, _ = self._bash(
            'mkdir -p "$RESULTS/logs"; '
            'probe() { flock -x -n "$DATA_ROOT/snapshots/$TAG.lock" true '
            '  && echo LOCK-FREE || echo LOCK-HELD; }; '
            'export -f probe; '
            'REQBENCH_DRIVER_HOOK="probe" cmd_run',
            {"BACKEND": "uffd", "UFFD_MODE": "minor"})
        self.assertIn("LOCK-HELD", r.stdout + r.stderr)

    def test_pool_lease_held_shared_through_phase(self):
        r, _ = self._bash(
            'mkdir -p "$RESULTS/logs"; '
            'probe() { flock -x -n "$DATA_ROOT/hugepage-pool.lock" true '
            '  && echo POOL-FREE || echo POOL-HELD; }; '
            'export -f probe; '
            'REQBENCH_DRIVER_HOOK="probe" cmd_run',
            {"BACKEND": "uffd", "UFFD_MODE": "minor"})
        self.assertIn("POOL-HELD", r.stdout + r.stderr)

    def test_pool_lock_refuses_a_planted_symlink(self):
        # A symlink at the lock path, planted by another writer of the sticky
        # data root, would be followed by the read-only open; its owner can
        # repoint it under a holder so a later caller locks a different inode
        # and writes the pool concurrently (codex + CodeRabbit on #868). Fail
        # closed, pool untouched.
        r, pool = self._bash(
            'touch "$DATA_ROOT/elsewhere"; '
            'ln -s "$DATA_ROOT/elsewhere" "$DATA_ROOT/hugepage-pool.lock"; '
            'HUGEPAGE_POOL_LOCK_WAIT=1 ensure_hugepage_pool')
        self.assertNotEqual(r.returncode, 0,
                            "a symlinked lock path must be refused")
        self.assertEqual(open(pool).read().strip(), "100",
                         "pool must be untouched behind a refused lock")
        self.assertIn("symlink", r.stdout + r.stderr)

    def test_pool_grow_respects_exclusive_holder(self):
        # While another process holds the pool lock exclusive, a grow must
        # not proceed concurrently: bounded wait, then fail closed.
        r, pool = self._bash(
            # The holder is an OLD reqbench.sh phase: it created the lock file
            # and opened it read-write (codex on #868: a lock whose identity
            # changes under an in-flight phase is not a lock).
            'touch "$DATA_ROOT/hugepage-pool.lock"; '
            'exec 9<>"$DATA_ROOT/hugepage-pool.lock"; flock -x 9; '
            'HUGEPAGE_POOL_LOCK_WAIT=1 ensure_hugepage_pool')
        self.assertNotEqual(r.returncode, 0,
                            "grow must not race a concurrent pool owner")
        self.assertEqual(open(pool).read().strip(), "100",
                         "pool must be untouched while another owner holds it")


class ExecArmIsOptional(unittest.TestCase):
    """The retired exec arm must not be REQUIRED for publication.

    Red/green evidence is recorded per test (the first driver version was
    vacuous — it exited at backend selection before the arm check; codex
    caught it on #816 and the rewrite below drives the real main). The measured
    justification for making exec optional, from run
    reqbench-20260814-022254-uffd: 95% of noop reps that FOLLOW an exec rep
    land in a +17 ms slow mode (59/62), vs 15% after cdp-fast — the in-guest
    Python driver faults a large, run-varying page set that pollutes the
    shared prefetch working set and destabilizes the noop drift canary. No
    published claim rests on exec (it was retired for its ~230 ms in-guest
    driver startup), so requiring it only forces the arm that corrupts the
    baseline into every publication run. Keeping it ALLOWED preserves the
    continuity arm for anyone who asks for it.
    """

    def test_driver_accepts_publication_arms_without_exec(self):
        """Drive the real main() to completion with --arms noop,cdp-fast.

        The earlier version of this test exited at the backend-selection
        check (no --serve-pid/--snapshot-tag) and never reached the arm
        validation it claimed to cover, so restoring the old exec
        requirement left it green (found by codex review on #816). This
        version reaches the full schedule. Watched red 2026-08-14 with the
        exec-requirement hunk reverse-applied: SystemExit(2) from p.error
        "publication runs require exec, noop, and at least one CDP arm" —
        the exact check under test — then green again with it restored.
        """
        with tempfile.TemporaryDirectory() as data_root:
            SnapshotGenerationIdentity._write_generation(
                data_root, "22222222-2222-4222-8222-222222222222",
            )
            snapshot = SnapshotGenerationIdentity.SNAPSHOT
            runtime_bundle = os.path.join(data_root, "runtime")
            os.makedirs(runtime_bundle)
            manifest_path = os.path.join(runtime_bundle, "MANIFEST.sha256")
            with open(manifest_path, "w") as target:
                target.write("sealed runtime fixture\n")
            fcvm = os.path.join(runtime_bundle, "fcvm")
            state_fixture.write_fake_fcvm(fcvm, os.path.join(data_root, "state"), data_root)

            def record(arm, rep):
                return {
                    "arm": arm,
                    "rep": rep,
                    "ok": True,
                    "blocking_ms": 1.0,
                    "wall_ms": 1.0,
                    "teardown": {},
                }

            def run_exec(_args, rep):
                raise AssertionError(
                    "exec arm ran despite --arms noop,cdp-fast",
                )

            def run_noop(_args, rep):
                return record("noop", rep)

            def run_cdp(_args, rep, fast, probe=None):
                return record("cdp-fast" if fast else "cdp", rep)

            saved = {
                "HERE": reqbench.HERE,
                "run_exec_request": reqbench.run_exec_request,
                "run_noop_request": reqbench.run_noop_request,
                "run_cdp_request": reqbench.run_cdp_request,
                "sha256_file": reqbench.sha256_file,
                "harness_sha256": reqbench.harness_sha256,
                "command_text": reqbench.command_text,
                "pending_signal": reqbench._pending_harness_signal,
                "argv": sys.argv,
                "sigint": signal.getsignal(signal.SIGINT),
                "sigterm": signal.getsignal(signal.SIGTERM),
            }
            env_updates = {
                "REQBENCH_RUNTIME_BUNDLE": runtime_bundle,
                "REQBENCH_SOURCE_REVISION": "e" * 40,
                "REQBENCH_GUARD_LOADAVG1": "0.1",
                "REQBENCH_GUARD_VM_PROCESSES": "0",
                "REQBENCH_QUIET_LOADAVG1_LIMIT": "2.0",
                "REQBENCH_QUIET_GUARD": "1",
                "ALLOW_BUSY": "0",
            }
            saved_env = {key: os.environ.get(key) for key in env_updates}
            out_dir = os.path.join(data_root, "results")
            exact_hashes = {
                os.path.realpath(fcvm): "c" * 64,
                os.path.realpath(manifest_path): "d" * 64,
            }
            rc = None
            try:
                os.environ.update(env_updates)
                reqbench.HERE = runtime_bundle
                reqbench.run_exec_request = run_exec
                reqbench.run_noop_request = run_noop
                reqbench.run_cdp_request = run_cdp
                reqbench.sha256_file = (
                    lambda path: exact_hashes[os.path.realpath(path)]
                )
                reqbench.harness_sha256 = lambda: "f" * 64
                reqbench.command_text = lambda _argv: "fcvm fixture"
                reqbench._pending_harness_signal = 0
                sys.argv = [
                    "reqbench.py",
                    "--snapshot-tag", snapshot,
                    "--snapshot-name", snapshot,
                    "--url", "http://fixture/medium.html",
                    "--arms", "noop,cdp-fast",
                    "--reps", "1",
                    "--warmup", "0",
                    "--image", "localhost/chromium-bench-req",
                    "--image-id", "sha256:" + "b" * 64,
                    "--network-mode", "rootless",
                    "--cpu", "2",
                    "--memory-mib", "1024",
                    "--fcvm", fcvm,
                    "--data-root", data_root,
                    "--out-dir", out_dir,
                    "--run-id", "2" * 32,
                ]
                rc = reqbench.main()
            finally:
                reqbench.HERE = saved["HERE"]
                reqbench.run_exec_request = saved["run_exec_request"]
                reqbench.run_noop_request = saved["run_noop_request"]
                reqbench.run_cdp_request = saved["run_cdp_request"]
                reqbench.sha256_file = saved["sha256_file"]
                reqbench.harness_sha256 = saved["harness_sha256"]
                reqbench.command_text = saved["command_text"]
                reqbench._pending_harness_signal = saved["pending_signal"]
                sys.argv = saved["argv"]
                signal.signal(signal.SIGINT, saved["sigint"])
                signal.signal(signal.SIGTERM, saved["sigterm"])
                for key, value in saved_env.items():
                    if value is None:
                        os.environ.pop(key, None)
                    else:
                        os.environ[key] = value

            self.assertEqual(rc, 0)
            with open(os.path.join(out_dir, "reqbench.jsonl")) as source:
                records = [json.loads(line) for line in source]
            self.assertEqual(records[0]["kind"], "meta")
            self.assertEqual(
                {row["arm"] for row in records[1:]},
                {"cdp-fast", "noop"},
            )

    def test_analyzer_accepts_schedule_without_exec(self):
        """Drive the analyzer's REAL arm rule, not its source text.

        The previous version probed a helper that did not exist and always
        fell back to scanning reqanalyze.py for one exact string — a rewritten
        exec requirement with different wording would have passed (CodeRabbit
        finding on #816). _validate_arms is the rule _validate_schedule now
        calls; an exec-less publication schedule must produce no errors, and
        the negative control proves this test exercises the rule at all.
        """
        import reqanalyze

        errors = []
        reqanalyze._validate_arms(["noop", "cdp"], "run", errors)
        self.assertEqual(
            errors, [],
            "an exec-less noop+cdp schedule must validate cleanly",
        )

        # Negative control: the rule still rejects a schedule missing its
        # REQUIRED arms — proving the helper under test is the live rule,
        # not a stub.
        control = []
        reqanalyze._validate_arms(["cdp"], "run", control)
        self.assertTrue(
            control, "a noop-less schedule must be rejected by the same rule"
        )

    def test_the_analyzer_accepts_an_html_publication_schedule(self):
        """Both sides of the harness must agree on what a CDP arm is.

        The producer's publication_arms_ok learned that html is CDP-class,
        but this validator still spelled the rule as {"cdp","cdp-fast"} —
        so `--arms noop,html` would run its full 200+ reps and then be
        rejected here as an invalid schedule, paying for a campaign that
        could never publish (codex finding on #836).
        """
        import reqanalyze

        errors = []
        reqanalyze._validate_arms(["noop", "html"], "run", errors)
        self.assertEqual(
            errors, [],
            "noop+html is a publication schedule: html pays the CDP handshake",
        )

        # The producer and the analyzer must not drift apart again.
        import reqbench

        self.assertTrue(reqbench.publication_arms_ok(["noop", "html"]))
        for arm in sorted(reqbench.CDP_CLASS_ARMS):
            with self.subTest(arm=arm):
                side = []
                reqanalyze._validate_arms(["noop", arm], "run", side)
                self.assertEqual(
                    side, [],
                    f"producer calls {arm} CDP-class; the analyzer must agree",
                )


class CorpusMixUrls(unittest.TestCase):
    """Multi-URL runs for the corpus arm (Cloudflare 14-URL mix).

    Watched red 2026-08-14: --url with a comma list was passed through as one
    junk URL (no cycling, no per-record url, no warmup floor), and the
    analyzer's schedule validation rejected any record whose render.url
    differed from the single meta.url.
    """

    def _parse(self, extra):
        argv = sys.argv
        sys.argv = ["reqbench.py", "--out-dir", "/tmp"] + extra
        import io as _io
        from contextlib import redirect_stderr
        err = _io.StringIO()
        try:
            with self.assertRaises(SystemExit) as cm:
                with redirect_stderr(err), redirect_stdout(io.StringIO()):
                    reqbench.main()
            return cm.exception.code, err.getvalue()
        finally:
            sys.argv = argv

    def test_urls_helper_cycles_deterministically(self):
        urls = reqbench.parse_urls("http://a/,http://b/,http://c/")
        self.assertEqual(urls, ["http://a/", "http://b/", "http://c/"])
        self.assertEqual([reqbench.url_for_rep(urls, r) for r in range(5)],
                         ["http://a/", "http://b/", "http://c/",
                          "http://a/", "http://b/"])

    def test_mix_requires_warmup_of_two_cycles(self):
        # A mix trains the prefetch working set during its first cycle; the
        # baseline is not stationary until every URL has run. Fail closed
        # when warmup cannot cover two full cycles.
        rc, err = self._parse(["--url", "http://a/,http://b/,http://c/",
                               "--arms", "noop,cdp", "--warmup", "2",
                               "--serve-pid", "7"])
        self.assertEqual(rc, 2)
        self.assertIn("warmup", err.lower())

    def test_analyzer_accepts_declared_url_set(self):
        import reqanalyze
        src = open(os.path.join(HERE, "reqanalyze.py")).read()
        body = src.split("def _validate_schedule")[1]
        self.assertIn('meta.get("urls")', body,
                      "schedule validation must accept a declared URL set, "
                      "not only a single meta.url")


class PortProbeResolution(unittest.TestCase):
    """wait_port must measure readiness on a fine grid.

    Watched red 2026-08-14: with the 1ms x1.5 backoff capped at 20 ms, probe
    attempts land ~17-20 ms apart past the ramp, so a port that opens at
    45 ms was reported as ~57 ms — readiness figures sat on the probe grid
    rather than on true readiness, and a small real teardown-adjacency
    effect near an attempt boundary read as a clean bimodal restore floor
    until the fine-grid gated run (reqbench-20260814-035757) showed
    readiness is unimodal.
    """

    def test_readiness_is_resolved_within_3ms(self):
        """Run wait_port on a fake clock, so the grid is measured, not the host.

        The port refuses until the fake clock reads 45 ms; every sleep wait_port
        asks for advances that clock by exactly the request, and each connect
        attempt costs 0.1 ms.
        """
        from unittest import mock

        ready_at_s = 0.045
        now = [1000.0]

        def monotonic():
            return now[0]

        def sleep(seconds):
            now[0] += seconds

        def connect(address, timeout=None):
            now[0] += 0.0001
            if now[0] - 1000.0 < ready_at_s:
                raise ConnectionRefusedError("not yet")
            return mock.Mock()

        fake_time = types.SimpleNamespace(monotonic=monotonic, sleep=sleep)
        with mock.patch.object(reqbench, "time", fake_time), \
                mock.patch("socket.create_connection", connect):
            measured = reqbench.wait_port("127.0.0.1:1", monotonic() + 10.0)
        self.assertGreaterEqual(measured, ready_at_s * 1000 - 1)
        self.assertLessEqual(
            measured, ready_at_s * 1000 + 3.5,
            f"wait_port reported {measured:.1f} ms for a port ready at "
            f"{ready_at_s * 1000:.0f} ms: the probe grid is too coarse")


class GuestDnsKnob(unittest.TestCase):
    """GUEST_DNS must reach the golden's podman prepare as --dns.

    Watched red 2026-08-14: the knob did not exist and the prepare argv
    carried no --dns.
    """

    SH = HugepageGuards.SH

    def test_guest_dns_reaches_prepare_argv(self):
        src = open(self.SH).read()
        self.assertIn('GUEST_DNS="${GUEST_DNS:-}"', src)
        self.assertIn('--dns "$GUEST_DNS"', src)


class PublicationArmSets(unittest.TestCase):
    """html is a CDP-class arm on BOTH sides of the harness.

    The analyzer classified html as CDP-class (is_cdp_class) while the
    producer still spelled the requirement inline as {"cdp","cdp-fast"}, so a
    legitimate `--arms noop,html` publication run was refused with "requires
    at least one CDP arm". Found by running exactly that during the corpus
    campaign, 2026-08-15.
    """

    def test_noop_plus_html_is_a_publication_set(self):
        self.assertTrue(reqbench.publication_arms_ok(["noop", "html"]))

    def test_the_other_cdp_class_arms_still_qualify(self):
        self.assertTrue(reqbench.publication_arms_ok(["noop", "cdp"]))
        self.assertTrue(reqbench.publication_arms_ok(["noop", "cdp-fast"]))
        self.assertTrue(
            reqbench.publication_arms_ok(["noop", "cdp", "cdp-fast", "html"])
        )

    def test_a_rendering_arm_is_required(self):
        """noop alone measures no render, so it cannot back a published cell."""
        self.assertFalse(reqbench.publication_arms_ok(["noop"]))
        self.assertFalse(reqbench.publication_arms_ok(["noop", "exec"]))

    def test_the_drift_canary_is_required(self):
        """Without noop there is no baseline to judge drift against."""
        self.assertFalse(reqbench.publication_arms_ok(["cdp"]))
        self.assertFalse(reqbench.publication_arms_ok(["html", "cdp-fast"]))


class CorpusServeAnswerIp(unittest.TestCase):
    """--answer-ip must fail at startup, not by silently dropping A queries.

    inet_aton runs inside the DNS responder's broad exception handler, so a
    malformed address left every server running while every A query vanished
    without a trace.
    """

    def test_malformed_answer_ip_exits_before_serving(self):
        proc = subprocess.run(
            [
                sys.executable,
                os.path.join(os.path.dirname(os.path.abspath(__file__)), "corpus_serve.py"),
                "--answer-ip",
                "not-an-ip",
            ],
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertEqual(proc.returncode, 2, proc.stderr)
        self.assertIn("answer-ip", proc.stderr)
        self.assertNotIn(
            "wildcard DNS", proc.stdout,
            "the DNS responder must never start under an unusable answer address",
        )


class HtmlArmAndPrewire(unittest.TestCase):
    """The html op and target-prewiring, validated through the FULL analyzer.

    Both features change what a valid record looks like, so the tests build a
    complete clean dataset, transform it, and hold the analyzer to zero
    metadata errors — then break one field and demand the specific error, so
    the validation under test is proven live rather than skipped.
    """

    @staticmethod
    def _load_errors(path):
        return [
            error
            for dataset in reqanalyze.load([path])
            for error in dataset["metadata_errors"]
        ]

    @staticmethod
    def _rows(path):
        with open(path) as source:
            return [json.loads(line) for line in source]

    @staticmethod
    def _write(path, rows):
        with open(path, "w") as target:
            target.write("\n".join(json.dumps(row) for row in rows) + "\n")

    def _dataset_with_html_arm(self, path, reps=6):
        """Clean dataset whose exec arm is rewritten as an html arm."""
        AnalyzerAvailability._write_clean_backend(path, "file", reps, 384.0)
        rows = self._rows(path)
        cdp_by_key = {
            (row["rep"], row["warmup"]): row
            for row in rows
            if row.get("arm") == "cdp"
        }
        for row in rows:
            if row.get("kind") == "meta":
                row["arms"] = ["html" if a == "exec" else a for a in row["arms"]]
                continue
            if row.get("arm") != "exec":
                continue
            template = cdp_by_key[(row["rep"], row["warmup"])]
            row["arm"] = "html"
            row["record_id"] = row["record_id"].replace(":exec:", ":html:")
            row["teardown"] = dict(template["teardown"])
            row["endpoint"] = template["endpoint"]
            render = json.loads(json.dumps(template["render"]))
            stages = render["stages"]
            for gone in ("screenshot_ms", "decode_ms"):
                stages.pop(gone, None)
            stages["extract_ms"] = 1.0
            for gone in ("image_bytes", "image_sha256", "width", "height"):
                render.pop(gone, None)
            render["html_bytes"] = 2048
            render["html_sha256"] = "a" * 64
            row["render"] = render
            # The html record carries every per-record metric a cdp record
            # does; identity fields stay the (renamed) exec record's own.
            identity = {"arm", "rep", "warmup", "record_id", "name", "run_id",
                        "render", "teardown", "endpoint"}
            for metric, value in template.items():
                if metric not in identity and metric not in row:
                    row[metric] = value
        self._write(path, rows)

    def test_short_html_arm_fails_the_sample_size_gate(self):
        """A mixed run must not publish while its html arm is short.

        expected_cdp_arms matched only names starting with "cdp", so a run
        whose cdp arms reached 200 passed publication with the html arm at
        any count — an html latency published from a sample the gate never
        examined.
        """
        from unittest import mock

        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._dataset_with_html_arm(src, reps=200)
            rows = self._rows(src)
            victim = next(
                r for r in rows
                if r.get("arm") == "html" and r.get("warmup") is False
            )
            rows.remove(victim)
            self._write(src, rows)
            buf = io.StringIO()
            with (
                mock.patch.object(
                    reqanalyze, "median_ci", AnalyzerAvailability._fast_median_ci
                ),
                mock.patch.object(
                    reqanalyze,
                    "hodges_lehmann_shift",
                    AnalyzerAvailability._fast_shift,
                ),
                redirect_stdout(buf),
            ):
                rc = reqanalyze.main_with(["--json-out", dst, src])
            with open(dst) as f:
                out = json.load(f)
            sample = out["gate"]["cdp_sample_size"]
            self.assertEqual(
                sample["measured_non_warmup_attempts_per_arm"].get("html"), 199
            )
            self.assertIs(sample["passed"], False)
            self.assertIs(out["publishable"], False)
            self.assertEqual(rc, 5, buf.getvalue())

    def test_html_arm_gets_stage_decomposition(self):
        """analysis.json must carry the html arm's per-stage metrics.

        The stage loop keyed on startswith("cdp") dropped every connection
        and extraction stage for html even though the arm pays the same
        per-request CDP handshake; only aggregate blocking and wall time
        survived into analysis.json.
        """
        from unittest import mock

        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._dataset_with_html_arm(src)
            buf = io.StringIO()
            with (
                mock.patch.object(
                    reqanalyze, "median_ci", AnalyzerAvailability._fast_median_ci
                ),
                mock.patch.object(
                    reqanalyze,
                    "hodges_lehmann_shift",
                    AnalyzerAvailability._fast_shift,
                ),
                redirect_stdout(buf),
            ):
                reqanalyze.main_with(["--json-out", dst, src, "--no-gate"])
            with open(dst) as f:
                out = json.load(f)
            html_arm = out["arms"]["html"]
            for metric in ("connect_total_ms", "navigate_ms", "extract_ms", "total_ms"):
                self.assertIn(metric, html_arm, f"html arm must publish {metric}")
            self.assertNotIn(
                "screenshot_ms", html_arm,
                "html renders no screenshot; a summary here means the arm was "
                "pooled with the wrong stage list",
            )

    def test_a_viewport_stage_is_printed_and_published_when_records_carry_it(self):
        """--viewport puts viewport_ms into render.stages (and so into total_ms); the
        stage list printed and written to analysis.json must name it."""
        from unittest import mock

        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self._dataset_with_html_arm(src)
            rows = self._rows(src)
            for row in rows:
                render = row.get("render")
                if isinstance(render, dict) and isinstance(render.get("stages"), dict):
                    render["stages"]["viewport_ms"] = 3.5
            self._write(src, rows)
            buf = io.StringIO()
            with (
                mock.patch.object(
                    reqanalyze, "median_ci", AnalyzerAvailability._fast_median_ci
                ),
                mock.patch.object(
                    reqanalyze, "hodges_lehmann_shift", AnalyzerAvailability._fast_shift,
                ),
                redirect_stdout(buf),
            ):
                reqanalyze.main_with(["--json-out", dst, src, "--no-gate"])
            with open(dst) as f:
                out = json.load(f)
            self.assertIn("viewport_ms", out["arms"]["html"])
            self.assertIn("viewport_ms", buf.getvalue())

    def test_html_arm_dataset_validates_cleanly(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "html.jsonl")
            self._dataset_with_html_arm(path)
            self.assertEqual(self._load_errors(path), [])

    def test_html_record_without_payload_is_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "html.jsonl")
            self._dataset_with_html_arm(path)
            rows = self._rows(path)
            victim = next(
                r for r in rows
                if r.get("arm") == "html" and r.get("warmup") is False
            )
            del victim["render"]["html_bytes"]
            self._write(path, rows)
            errors = self._load_errors(path)
            self.assertTrue(
                any("html_bytes" in e for e in errors),
                f"dropping html_bytes must be caught, got: {errors[:3]}",
            )

    def _dataset_with_prewire(self, path):
        """Clean dataset in prewire mode: discovery on one warmup, pinned after."""
        AnalyzerAvailability._write_clean_backend(path, "file", 6, 384.0)
        rows = self._rows(path)
        first_warmup_seen = False
        for row in rows:
            if row.get("kind") == "meta":
                row["ws_url_prewired"] = True
                continue
            render = row.get("render")
            if not isinstance(render, dict):
                continue
            if row.get("warmup") and not first_warmup_seen:
                first_warmup_seen = True
                render["target_prewired"] = False  # the discovery rep
            else:
                render["target_prewired"] = True
                render["stages"]["resolve_ms"] = 0.0
        self._write(path, rows)

    def test_prewire_discovery_warmup_is_tolerated(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "prewire.jsonl")
            self._dataset_with_prewire(path)
            self.assertEqual(self._load_errors(path), [])

    def test_prewire_mismatch_on_measured_rep_is_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "prewire.jsonl")
            self._dataset_with_prewire(path)
            rows = self._rows(path)
            victim = next(
                r for r in rows
                if isinstance(r.get("render"), dict) and r.get("warmup") is False
            )
            victim["render"]["target_prewired"] = False
            self._write(path, rows)
            errors = self._load_errors(path)
            self.assertTrue(
                any("prewire" in e for e in errors),
                f"an unprewired MEASURED rep must be caught, got: {errors[:3]}",
            )


class PerRequestPrivateDirty(unittest.TestCase):
    """The delta a request costs, sampled where it can still be sampled.

    A clone starts as a view of the shared snapshot, so Private_Dirty is what it
    PRIVATISED: pages written, not read. It is read alive, immediately before
    the kill, because smaps_rollup dies with the address space and cannot be
    recovered from a zombie the way CPU can.

    Reported on the same record as the latency, so a memory/latency frontier is
    one measurement rather than a join across two harnesses on two goldens.
    """

    def test_a_live_process_reports_private_dirty(self) -> None:
        got = reqbench.proc_private_dirty_kb(os.getpid())
        self.assertIsNotNone(
            got.get("private_dirty_kb"),
            f"could not sample this process: {got.get('unavailable')}",
        )
        self.assertGreater(got["private_dirty_kb"], 0, got)

    def test_an_unreadable_process_reports_a_reason_not_a_zero(self) -> None:
        """A zero with no uncertainty is a claim. An unreadable file does not
        support one, and reporting 0 KiB would silently understate every clone
        whose sample failed."""
        got = reqbench.proc_private_dirty_kb(999_999_999)
        self.assertIsNone(got.get("private_dirty_kb"), got)
        self.assertTrue(got.get("unavailable"), "no reason given for the missing sample")

    def test_a_partial_sample_totals_none_not_a_smaller_number(self) -> None:
        """Calls the production rule, not a copy of it.

        The previous version of this test inlined the expression and asserted on
        its own arithmetic, so deleting every out[...] assignment in reqbench
        left the suite green. It proved that Python sums the way Python sums.

        The case that matters: firecracker exits between the pin and the read.
        The survivors total a few MiB against its few hundred, and a number is
        what a reader takes at face value.
        """
        self.assertIsNone(
            reqbench.private_dirty_total_kb(
                {"firecracker": {"private_dirty_kb": None, "unavailable": "exited"},
                 "pasta": {"private_dirty_kb": 2048}}
            ),
            "a partial sum was published as an ordinary number",
        )
        self.assertIsNone(reqbench.private_dirty_total_kb({}), "an empty set has no total")
        self.assertEqual(
            reqbench.private_dirty_total_kb(
                {"firecracker": {"private_dirty_kb": 300_000}, "pasta": {"private_dirty_kb": 2048}}
            ),
            302_048,
            "a complete sample must still total",
        )


class SnapshotGenerationDns(unittest.TestCase):
    """snapshot_generation returns the golden's recorded guest resolver.

    The corpus arm bakes GUEST_DNS into the golden (`fcvm podman prepare
    --dns`), which fcvm records as metadata.network_config.dns_server in the
    snapshot's config.json. The run meta has to carry that value so the
    analyzer can refuse a corpus run whose hostnames were resolved by nothing
    the record names.

    RED BEFORE THE FIX: KeyError: 'dns_server' for the override case,
    `'dns_server' not found in {'generation_id': ...}` for the null and
    absent cases, and `RuntimeError not raised` for the rejected resolver.
    """

    SNAPSHOT = SnapshotGenerationIdentity.SNAPSHOT
    GENERATION_ID = "11111111-1111-4111-8111-111111111111"

    @classmethod
    def write_generation(cls, data_root, network_config, guest_dns=None,
                         drop_guest_dns=False, guest_env=(), drop_guest_env=False):
        """The identity fixture plus a network_config block (None omits it).

        guest_dns is what the golden's provenance records as the requested
        resolver (reqbench.sh GUEST_DNS, null when none was requested);
        drop_guest_dns removes the key, the shape of a pre-feature golden.
        guest_env is the baked container environment (reqbench.sh
        GUEST_ENV), a list of KEY=VALUE entries; drop_guest_env removes it.
        """
        config_path, _digest = SnapshotGenerationIdentity._write_generation(
            data_root, cls.GENERATION_ID,
        )
        provenance_path = os.path.join(
            data_root, "snapshots", cls.SNAPSHOT, "reqbench-provenance.json",
        )
        with open(provenance_path) as source:
            provenance = json.load(source)
        if network_config is not None:
            with open(config_path) as source:
                config = json.load(source)
            config["metadata"]["network_config"] = network_config
            config_json = (
                json.dumps(config, sort_keys=True, separators=(",", ":")) + "\n"
            ).encode()
            with open(config_path, "wb") as target:
                target.write(config_json)
            provenance["snapshot_config_sha256"] = hashlib.sha256(config_json).hexdigest()
        provenance["guest_dns"] = guest_dns
        if drop_guest_dns:
            del provenance["guest_dns"]
        provenance["guest_env"] = list(guest_env)
        if drop_guest_env:
            del provenance["guest_env"]
        with open(provenance_path, "w") as target:
            json.dump(provenance, target)

    def test_a_dns_override_is_returned_as_dns_server(self):
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(
                data_root, {"dns_server": "10.0.2.2"}, guest_dns="10.0.2.2",
            )
            generation = reqbench.snapshot_generation(data_root, self.SNAPSHOT)
            self.assertEqual(generation["dns_server"], "10.0.2.2")
            self.assertEqual(generation["guest_dns"], "10.0.2.2")

    def test_a_host_filled_resolver_without_an_override_is_not_a_guest_dns(self):
        """Bridged goldens carry the host's first resolver in dns_server
        when no --dns was given (src/commands/podman/mod.rs,
        with_dns_server(host_dns.first())). That resolver was recorded as
        guest_dns, so a run that resolved its hostnames on the live
        internet satisfied the analyzer's "names its resolver" gate.

        RED BEFORE THE FIX: KeyError: 'guest_dns'.
        """
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(
                data_root, {"dns_server": "192.168.94.1"}, guest_dns=None,
            )
            generation = reqbench.snapshot_generation(data_root, self.SNAPSHOT)
            self.assertEqual(generation["dns_server"], "192.168.94.1")
            self.assertIsNone(generation["guest_dns"])

    def test_the_baked_environment_is_returned_as_guest_env(self):
        """GUEST_ENV=BENCH_RESOLVE_ALL_TO=<ip> makes a golden that resolves
        through Chromium's rule with guest_dns null; the run meta needs the
        entries to tell that arm from a fixture run."""
        rule = ["BENCH_RESOLVE_ALL_TO=10.0.2.2"]
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(data_root, {"dns_server": None}, guest_env=rule)
            generation = reqbench.snapshot_generation(data_root, self.SNAPSHOT)
            self.assertEqual(generation["guest_env"], rule)
            self.assertIsNone(generation["guest_dns"])

    def test_a_provenance_without_guest_env_is_refused(self):
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(data_root, {"dns_server": None}, drop_guest_env=True)
            with self.assertRaisesRegex(RuntimeError, "guest_env"):
                reqbench.snapshot_generation(data_root, self.SNAPSHOT)

    def test_a_guest_env_entry_that_is_not_key_value_is_refused(self):
        for bad in (["notakv"], ["=1"], "BENCH_RESOLVE_ALL_TO=10.0.2.2", [1]):
            with self.subTest(guest_env=bad), tempfile.TemporaryDirectory() as data_root:
                self.write_generation(data_root, {"dns_server": None})
                provenance_path = os.path.join(
                    data_root, "snapshots", self.SNAPSHOT, "reqbench-provenance.json")
                with open(provenance_path) as source:
                    provenance = json.load(source)
                provenance["guest_env"] = bad
                with open(provenance_path, "w") as target:
                    json.dump(provenance, target)
                with self.assertRaisesRegex(RuntimeError, "guest_env"):
                    reqbench.snapshot_generation(data_root, self.SNAPSHOT)

    def test_a_provenance_without_guest_dns_is_refused(self):
        """A golden made before the field existed cannot say whether its
        resolver was requested; it is re-recorded, not guessed at.

        RED BEFORE THE FIX: RuntimeError not raised.
        """
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(
                data_root, {"dns_server": "10.0.2.2"}, drop_guest_dns=True,
            )
            with self.assertRaisesRegex(RuntimeError, "guest_dns"):
                reqbench.snapshot_generation(data_root, self.SNAPSHOT)

    def test_an_override_the_snapshot_did_not_bake_is_refused(self):
        """RED BEFORE THE FIX: RuntimeError not raised."""
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(
                data_root, {"dns_server": "10.0.2.3"}, guest_dns="10.0.2.2",
            )
            with self.assertRaisesRegex(RuntimeError, "10.0.2.2"):
                reqbench.snapshot_generation(data_root, self.SNAPSHOT)

    def test_no_override_is_returned_as_none(self):
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(
                data_root, {"dns_server": None, "tap_device": "tap0"},
            )
            generation = reqbench.snapshot_generation(data_root, self.SNAPSHOT)
            self.assertIn("dns_server", generation)
            self.assertIsNone(generation["dns_server"])

    def test_an_absent_network_config_is_none(self):
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(data_root, None)
            generation = reqbench.snapshot_generation(data_root, self.SNAPSHOT)
            self.assertIn("dns_server", generation)
            self.assertIsNone(generation["dns_server"])

    def test_a_resolver_that_is_not_an_ip_literal_is_rejected(self):
        with tempfile.TemporaryDirectory() as data_root:
            self.write_generation(data_root, {"dns_server": "resolver.local"})
            with self.assertRaisesRegex(RuntimeError, "dns_server"):
                reqbench.snapshot_generation(data_root, self.SNAPSHOT)


class RunMetaGuestDns(unittest.TestCase):
    """reqbench.main stamps the golden's resolver and the engine into the meta.

    Drives the real `main` against stubbed arms, the same way
    SnapshotGenerationIdentity does, so the field is observed in the record
    the analyzer reads rather than asserted about the source.

    RED BEFORE THE FIX: KeyError: 'guest_dns' for the override case and
    `'guest_dns' not found in {'kind': 'meta', ...}` for the null case.
    """

    SNAPSHOT = SnapshotGenerationIdentity.SNAPSHOT

    def _drive_main(self, data_root, network_config, guest_dns=None, guest_env=()):
        SnapshotGenerationDns.write_generation(
            data_root, network_config, guest_dns=guest_dns, guest_env=guest_env,
        )
        runtime_bundle = os.path.join(data_root, "runtime")
        os.makedirs(runtime_bundle)
        manifest_path = os.path.join(runtime_bundle, "MANIFEST.sha256")
        with open(manifest_path, "w") as target:
            target.write("sealed runtime fixture\n")
        fcvm = os.path.join(runtime_bundle, "fcvm")
        state_fixture.write_fake_fcvm(fcvm, os.path.join(data_root, "state"), data_root)
        exact_hashes = {
            os.path.realpath(fcvm): "c" * 64,
            os.path.realpath(manifest_path): "d" * 64,
        }

        def record(arm, rep):
            return {
                "arm": arm, "rep": rep, "ok": True,
                "blocking_ms": 1.0, "wall_ms": 1.0, "teardown": {},
            }

        saved = {
            "HERE": reqbench.HERE,
            "run_noop_request": reqbench.run_noop_request,
            "run_cdp_request": reqbench.run_cdp_request,
            "sha256_file": reqbench.sha256_file,
            "harness_sha256": reqbench.harness_sha256,
            "command_text": reqbench.command_text,
            "pending_signal": reqbench._pending_harness_signal,
            "argv": sys.argv,
            "sigint": signal.getsignal(signal.SIGINT),
            "sigterm": signal.getsignal(signal.SIGTERM),
        }
        env_updates = {
            "REQBENCH_RUNTIME_BUNDLE": runtime_bundle,
            "REQBENCH_SOURCE_REVISION": "e" * 40,
            "REQBENCH_GUARD_LOADAVG1": "0.1",
            "REQBENCH_GUARD_VM_PROCESSES": "0",
            "REQBENCH_QUIET_LOADAVG1_LIMIT": "2.0",
            "REQBENCH_QUIET_GUARD": "1",
            "ALLOW_BUSY": "0",
        }
        saved_env = {key: os.environ.get(key) for key in env_updates}
        out_dir = os.path.join(data_root, "results")
        try:
            os.environ.update(env_updates)
            reqbench.HERE = runtime_bundle
            reqbench.run_noop_request = lambda _args, rep: record("noop", rep)
            reqbench.run_cdp_request = (
                lambda _args, rep, fast, probe=None:
                record("cdp-fast" if fast else "cdp", rep)
            )
            reqbench.sha256_file = (
                lambda path: exact_hashes[os.path.realpath(path)]
            )
            reqbench.harness_sha256 = lambda: "f" * 64
            reqbench.command_text = lambda _argv: "fcvm fixture"
            reqbench._pending_harness_signal = 0
            sys.argv = [
                "reqbench.py",
                "--snapshot-tag", self.SNAPSHOT,
                "--snapshot-name", self.SNAPSHOT,
                "--url", "http://127.0.0.1:8000/medium.html",
                "--arms", "noop,cdp",
                "--reps", "1",
                "--warmup", "0",
                "--image", "localhost/chromium-bench-req",
                "--image-id", "sha256:" + "b" * 64,
                "--network-mode", "rootless",
                "--cpu", "2",
                "--memory-mib", "1024",
                "--fcvm", fcvm,
                "--data-root", data_root,
                "--out-dir", out_dir,
                "--run-id", "2" * 32,
            ]
            with redirect_stdout(io.StringIO()):
                rc = reqbench.main()
        finally:
            reqbench.HERE = saved["HERE"]
            reqbench.run_noop_request = saved["run_noop_request"]
            reqbench.run_cdp_request = saved["run_cdp_request"]
            reqbench.sha256_file = saved["sha256_file"]
            reqbench.harness_sha256 = saved["harness_sha256"]
            reqbench.command_text = saved["command_text"]
            reqbench._pending_harness_signal = saved["pending_signal"]
            sys.argv = saved["argv"]
            signal.signal(signal.SIGINT, saved["sigint"])
            signal.signal(signal.SIGTERM, saved["sigterm"])
            for key, value in saved_env.items():
                if value is None:
                    os.environ.pop(key, None)
                else:
                    os.environ[key] = value
        self.assertEqual(rc, 0)
        with open(os.path.join(out_dir, "reqbench.jsonl")) as source:
            meta = json.loads(source.readline())
        self.assertEqual(meta["kind"], "meta")
        return meta

    def test_the_resolver_override_is_recorded(self):
        with tempfile.TemporaryDirectory() as data_root:
            meta = self._drive_main(
                data_root, {"dns_server": "10.0.2.2"}, guest_dns="10.0.2.2",
            )
        self.assertEqual(meta["guest_dns"], "10.0.2.2")
        self.assertEqual(meta["engine"], "chromium")

    def test_no_override_is_recorded_as_null(self):
        with tempfile.TemporaryDirectory() as data_root:
            meta = self._drive_main(data_root, {"dns_server": None})
        self.assertIn("guest_dns", meta)
        self.assertIsNone(meta["guest_dns"])

    def test_the_baked_environment_is_recorded(self):
        rule = ["BENCH_RESOLVE_ALL_TO=10.0.2.2"]
        with tempfile.TemporaryDirectory() as data_root:
            meta = self._drive_main(data_root, {"dns_server": None}, guest_env=rule)
        self.assertEqual(meta["guest_env"], rule)
        self.assertIsNone(meta["guest_dns"])
        with tempfile.TemporaryDirectory() as data_root:
            meta = self._drive_main(data_root, {"dns_server": None})
        self.assertEqual(meta["guest_env"], [])

    def test_a_host_filled_resolver_is_recorded_as_null(self):
        """The meta's guest_dns is the resolver the golden REQUESTED, from
        its provenance; the effective dns_server a bridged guest inherits
        from the host is not a controlled resolver.

        RED BEFORE THE FIX: AssertionError: '192.168.94.1' is not None.
        """
        with tempfile.TemporaryDirectory() as data_root:
            meta = self._drive_main(data_root, {"dns_server": "192.168.94.1"})
        self.assertIsNone(meta["guest_dns"])


def _run_analyzer_fast(argv):
    """main_with under the fast median/shift stubs, stdout captured.

    Same substitution AnalyzerAvailability._run_gate_fixture makes: these
    tests target gate truth and output shape, not the bootstrap.
    """
    from unittest import mock
    with (
        mock.patch.object(
            reqanalyze, "median_ci", AnalyzerAvailability._fast_median_ci,
        ),
        mock.patch.object(
            reqanalyze, "hodges_lehmann_shift", AnalyzerAvailability._fast_shift,
        ),
        redirect_stdout(io.StringIO()),
    ):
        return reqanalyze.main_with(argv)


def _rewrite_records(path, mutate):
    """Apply `mutate(row)` to every non-meta row of a jsonl fixture in place."""
    with open(path) as source:
        rows = [json.loads(line) for line in source]
    for row in rows:
        if row.get("kind") != "meta":
            mutate(row)
    with open(path, "w") as target:
        for row in rows:
            target.write(json.dumps(row) + "\n")


class AnalyzerResolverGate(unittest.TestCase):
    """A run whose URLs need a resolver must name the resolver in its meta.

    The corpus arm answers every corpus hostname from a replay server the
    guest reaches through GUEST_DNS. A run that declares hostnames but records
    no guest_dns resolved them somewhere the record does not say, so its
    numbers cannot be defended and the analyzer refuses them. Fixture runs
    address the page server by IP literal (or localhost) and need no
    resolver, so they publish without one.

    RED BEFORE THE FIX: the corpus-without-guest_dns, bad-guest_dns and
    bad-engine metas all published (`AssertionError: True is not False`),
    and the cell carried no guest_dns (KeyError: 'guest_dns').
    """

    CORPUS = ["https://example.com/", "https://developer.mozilla.org/en-US/"]

    @staticmethod
    def write_multi_url(path, urls, **overrides):
        """A clean 200-rep backend whose records cycle through `urls`."""
        AnalyzerAvailability._write_clean_backend(
            path, "file", 200, 384.0,
            url=",".join(urls), urls=list(urls), **overrides,
        )

        def cycle(row):
            url = urls[row["rep"] % len(urls)]
            row["url"] = url
            if isinstance(row.get("render"), dict):
                row["render"]["url"] = url

        _rewrite_records(path, cycle)

    def _analyze(self, d, write):
        src = os.path.join(d, "r.jsonl")
        dst = os.path.join(d, "r.json")
        write(src)
        rc = _run_analyzer_fast(["--json-out", dst, src])
        with open(dst) as source:
            return rc, json.load(source)

    def test_corpus_hostnames_without_guest_dns_are_not_publishable(self):
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(src, self.CORPUS),
            )
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(
            any("guest_dns" in error for error in errors),
            f"the refusal must name the missing resolver: {errors}",
        )
        self.assertTrue(
            any("guest_dns" in error and "example.com" in error for error in errors),
            f"the refusal must name a hostname that needed it: {errors}",
        )

    def test_the_cell_carries_the_baked_environment(self):
        """guest_env is a cell field: a resolver-rule run and a plain run are
        different populations, and campaign_summary keys the diag
        requirement on it. Absent in the meta means none was baked (the
        meta writer of this revision always records it); an entry that is
        not KEY=VALUE is not publishable."""
        rule = ["BENCH_RESOLVE_ALL_TO=10.0.2.2"]
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_dns="10.0.2.2", guest_env=rule),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(out["cell"]["guest_env"], rule)
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(src, self.CORPUS, guest_dns="10.0.2.2"),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(out["cell"]["guest_env"], [])
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_dns="10.0.2.2", guest_env=["notakv"]),
            )
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(any("guest_env" in error for error in errors), errors)

    def test_a_baked_resolver_rule_is_the_recorded_resolver(self):
        """GUEST_ENV=BENCH_RESOLVE_ALL_TO=<ip> is a recorded resolver.

        That golden answers every hostname inside Chromium's own resolver
        (`--host-resolver-rules=MAP * <ip>`), so nothing is asked of
        resolv.conf and guest_dns is null. The record still names what
        resolved the corpus, so the gate publishes it.
        """
        rule = ["BENCH_RESOLVE_ALL_TO=10.0.2.2"]
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_env=rule),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)
        self.assertIsNone(out["cell"]["guest_dns"])
        self.assertEqual(out["cell"]["guest_env"], rule)

    def test_a_baked_environment_that_is_not_a_resolver_rule_is_refused(self):
        """Only BENCH_RESOLVE_ALL_TO answers hostnames. A golden that baked
        some other variable and no guest_dns resolved its corpus somewhere
        the record does not say."""
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_env=["CB_SITE_ISOLATION=off"]),
            )
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(
            any("guest_dns" in error and "example.com" in error for error in errors),
            f"the refusal must name the missing resolver and a hostname: {errors}",
        )

    def test_a_resolver_rule_whose_value_is_not_an_address_is_refused(self):
        """entry.sh refuses a BENCH_RESOLVE_ALL_TO that is not one IP
        literal, so a record carrying one is a record that cannot be read.
        It is refused whether or not a guest_dns is also recorded."""
        for extra in ({}, {"guest_dns": "10.0.2.2"}):
            with self.subTest(extra=extra):
                with tempfile.TemporaryDirectory() as d:
                    rc, out = self._analyze(
                        d, lambda src: self.write_multi_url(
                            src, self.CORPUS,
                            guest_env=["BENCH_RESOLVE_ALL_TO=notanip"], **extra),
                    )
                self.assertIs(out["publishable"], False)
                self.assertEqual(rc, 5)
                errors = out["gate"]["backend_metadata"]["errors"]
                self.assertTrue(
                    any("BENCH_RESOLVE_ALL_TO" in error for error in errors),
                    f"the refusal must name the unreadable rule: {errors}",
                )

    @staticmethod
    def write_webkit_multi_url(path, urls, **overrides):
        """The multi-URL fixture as a WebKit run: WebDriver classic renders,
        whose navigate call returns at the load event."""
        AnalyzerResolverGate.write_multi_url(path, urls, engine="webkit", **overrides)

        def reshape(row):
            render = row.get("render")
            if not isinstance(render, dict):
                return
            row["render"] = {
                "ok": True, "url": render["url"], "format": render["format"],
                "engine": "webkit", "wd_host": row["endpoint"],
                "session_prewired": True,
                "stages": {
                    "resolve_ms": 0.1, "connect_total_ms": 0.4,
                    "navigate_ms": 180.0, "screenshot_ms": 1.0,
                    "total_ms": render["stages"]["total_ms"],
                },
                "image_bytes": 1024, "image_sha256": "9" * 64,
            }

        _rewrite_records(path, reshape)

    def test_a_resolver_rule_is_credited_only_to_the_engine_that_reads_it(self):
        """`--host-resolver-rules` is a Chromium flag. entry.sh builds it from
        BENCH_RESOLVE_ALL_TO; entry-webkit.sh never reads the variable, so a
        WebKit golden carrying it resolved its hostnames through whatever the
        guest's resolv.conf pointed at. Crediting the rule for every engine
        made such a run publishable with guest_dns null, and its diag carries
        no network trace to contradict it (reqbench refuses an IP
        expectation on WebKit). The rule counts as the recorded resolver only
        on Chromium, and a run that records it under another engine is
        refused: its arm label does not describe what resolved the corpus.

        RED BEFORE THE FIX: `AssertionError: True is not False` on the
        rule-only WebKit run (rc 0, cell guest_dns null), which is the
        publishable run this finding is about.
        """
        rule = ["BENCH_RESOLVE_ALL_TO=10.0.2.2"]
        # Control: the same WebKit fixture with a resolver it does read is
        # publishable, so the refusals below are the rule and nothing else.
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_webkit_multi_url(
                    src, self.CORPUS, guest_dns="10.0.2.2"),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(out["cell"]["engine"], "webkit")
        for extra in ({}, {"guest_dns": "10.0.2.2"}):
            with self.subTest(extra=extra):
                with tempfile.TemporaryDirectory() as d:
                    rc, out = self._analyze(
                        d, lambda src: self.write_webkit_multi_url(
                            src, self.CORPUS, guest_env=rule, **extra),
                    )
                self.assertIs(out["publishable"], False)
                self.assertEqual(rc, 5)
                errors = out["gate"]["backend_metadata"]["errors"]
                self.assertTrue(
                    any("BENCH_RESOLVE_ALL_TO" in error and "webkit" in error
                        for error in errors),
                    f"the refusal must name the rule and the engine: {errors}",
                )
        # The same rule on the engine that reads it still publishes.
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_env=rule),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])

    def test_a_url_whose_authority_the_browser_reads_differently_is_refused(self):
        """`http://evil.example\\@127.0.0.1/` is host 127.0.0.1 to urlsplit,
        an IP literal that needs no resolver. Chromium follows the URL
        Standard, which maps a backslash to a slash in a special scheme, so
        the authority ends at `evil.example` and that is the name it
        resolves. Reading the URL one way while the browser reads it another
        turns the resolver gate off: the run publishes with guest_dns null
        while the corpus was answered by ambient DNS. Userinfo moves the host
        the same way, so a measured http(s) URL must carry a plain
        host[:port] authority or it is not a URL this analyzer can judge.

        RED BEFORE THE FIX: `AssertionError: True is not False` on the
        backslash URL with no resolver recorded (rc 0).
        """
        # Control: an IP-literal fixture URL needs no resolver and publishes.
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d, lambda src: self.write_multi_url(
                    src, ["http://127.0.0.1:8000/a.html"]),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        unreadable = (
            "http://evil.example\\@127.0.0.1/",
            "https://evil.example\\@127.0.0.1/",
            "http://user@127.0.0.1/",
        )
        for url in unreadable:
            # Refused with a resolver too: the analyzer cannot say which host
            # was answered, so naming one proves nothing.
            for extra in ({}, {"guest_dns": "10.0.2.2"}):
                with self.subTest(url=url, extra=extra):
                    with tempfile.TemporaryDirectory() as d:
                        rc, out = self._analyze(
                            d, lambda src: self.write_multi_url(
                                src, [url], **extra),
                        )
                    self.assertIs(out["publishable"], False)
                    self.assertEqual(rc, 5)
                    errors = out["gate"]["backend_metadata"]["errors"]
                    self.assertTrue(
                        any("evil.example" in error or "user@" in error
                            for error in errors),
                        f"the refusal must quote the URL it could not read: {errors}",
                    )

    def test_corpus_hostnames_with_guest_dns_are_publishable(self):
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d,
                lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_dns="10.0.2.2",
                ),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)
        self.assertEqual(out["cell"]["guest_dns"], "10.0.2.2")
        self.assertEqual(out["cell"]["engine"], "chromium")

    def test_a_fixture_url_without_guest_dns_is_publishable(self):
        """Positive control for the gate: an IP-literal host needs no resolver.

        Cannot go red against the unfixed analyzer on its own (it published
        everything). It was watched red against a deliberate over-strict
        gate that demanded guest_dns for every URL, which is the mistake it
        guards against.
        """
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d,
                lambda src: AnalyzerAvailability._write_clean_backend(
                    src, "file", 200, 384.0,
                ),
            )
        self.assertEqual(
            out["cell"]["url"], "http://127.0.0.1:8000/medium.html",
        )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)
        self.assertIn("guest_dns", out["cell"])
        self.assertIsNone(out["cell"]["guest_dns"])
        self.assertEqual(out["cell"]["engine"], "chromium")

    def test_localhost_without_guest_dns_is_publishable(self):
        """Positive control, like the fixture-URL case above: red only against
        the over-strict gate."""
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d,
                lambda src: AnalyzerAvailability._write_clean_backend(
                    src, "file", 200, 384.0,
                    url="http://localhost:8000/medium.html",
                ),
            )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)

    def test_a_guest_dns_that_is_not_an_ip_literal_is_a_metadata_error(self):
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d,
                lambda src: self.write_multi_url(
                    src, self.CORPUS, guest_dns="resolver.local",
                ),
            )
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(any("guest_dns" in error for error in errors), errors)

    def test_an_unsupported_engine_is_a_metadata_error(self):
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d,
                lambda src: AnalyzerAvailability._write_clean_backend(
                    src, "file", 200, 384.0, engine="gecko",
                ),
            )
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        # The CELL must reject it. The render-engine mismatch check already
        # mentions "engine", so a looser assertion passed on the unfixed tree.
        self.assertIsNone(out["cell"])
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(any("no valid engine" in error for error in errors), errors)

    def test_a_url_set_that_contradicts_url_is_a_metadata_error(self):
        with tempfile.TemporaryDirectory() as d:
            rc, out = self._analyze(
                d,
                lambda src: AnalyzerAvailability._write_clean_backend(
                    src, "file", 200, 384.0,
                    urls=["http://127.0.0.1:8000/other.html"],
                ),
            )
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(any("urls" in error for error in errors), errors)

    def test_runs_with_different_guest_dns_never_pool(self):
        with tempfile.TemporaryDirectory() as d:
            a = os.path.join(d, "a.jsonl")
            b = os.path.join(d, "b.jsonl")
            dst = os.path.join(d, "r.json")
            self.write_multi_url(a, self.CORPUS, guest_dns="10.0.2.2")
            self.write_multi_url(b, self.CORPUS, guest_dns="10.0.2.3")
            rc = _run_analyzer_fast(["--json-out", dst, a, b])
            with open(dst) as source:
                result = json.load(source)
        # Two complete cells, analyzed side by side, never as one sample: each
        # is publishable on its own (200 measured attempts), so the exit is 0.
        self.assertEqual(len(result["backends"]), 2)
        self.assertEqual(
            {cell["cell"]["guest_dns"] for cell in result["backends"].values()},
            {"10.0.2.2", "10.0.2.3"},
        )
        self.assertEqual(
            len({cell["cell_id"] for cell in result["backends"].values()}), 2,
        )
        self.assertTrue(
            all(cell["publishable"] for cell in result["backends"].values()),
            result["gate"]["reasons"],
        )
        self.assertEqual(rc, 0)


class AnalyzerPerUrl(unittest.TestCase):
    """A multi-URL run reports every URL on its own.

    A corpus median hides the one page that stalled; the corpus campaign
    needs the per-page medians, load-event times and the count of distinct
    screenshots (an error page renders to the same bytes every time).

    RED BEFORE THE FIX: KeyError: 'per_url'.
    """

    URLS = ["http://127.0.0.1:8000/a.html", "http://127.0.0.1:8000/b.html"]
    BLOCKING = {URLS[0]: 300.0, URLS[1]: 500.0}
    LOAD_EVENT = {URLS[0]: 120.0, URLS[1]: 240.0}

    @classmethod
    def write(cls, path):
        AnalyzerResolverGate.write_multi_url(path, cls.URLS)

        def shape(row):
            url = row["url"]
            if row["arm"] == "noop":
                return
            row["blocking_ms"] = cls.BLOCKING[url]
            row["wall_ms"] = cls.BLOCKING[url] + 1.0
            render = row.get("render")
            if not isinstance(render, dict):
                return
            render["stages"]["navigate_load_event_ms"] = cls.LOAD_EVENT[url]
            render["stages"]["total_ms"] = cls.BLOCKING[url]
            if url == cls.URLS[0]:
                render["image_sha256"] = "a" * 64
            else:
                # Two distinct renders of the second page.
                render["image_sha256"] = ("b" if row["rep"] % 4 == 1 else "c") * 64

        _rewrite_records(path, shape)

    def test_per_url_medians_are_split_by_url(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self.write(src)
            rc = _run_analyzer_fast(["--json-out", dst, src])
            with open(dst) as source:
                out = json.load(source)
        self.assertEqual(rc, 0, out["gate"]["reasons"])
        self.assertEqual(list(out["per_url"]), self.URLS)
        for url in self.URLS:
            for arm in ("cdp", "cdp-fast"):
                cell = out["per_url"][url][arm]
                self.assertEqual(cell["n"], 100, (url, arm))
                self.assertEqual(cell["blocking_ms"]["median"], self.BLOCKING[url])
                self.assertEqual(cell["blocking_ms"]["n"], 100)
                self.assertIn("lo", cell["blocking_ms"])
                self.assertIn("hi", cell["blocking_ms"])
                self.assertEqual(
                    cell["navigate_load_event_ms"]["median"], self.LOAD_EVENT[url],
                )
                self.assertEqual(cell["total_ms"]["median"], self.BLOCKING[url])
            noop = out["per_url"][url]["noop"]
            self.assertEqual(noop["n"], 100)
            self.assertEqual(noop["blocking_ms"]["median"], 50.0)
            self.assertEqual(noop["navigate_load_event_ms"]["n"], 0)
            self.assertEqual(noop["distinct_image_sha256"], 0)
        self.assertEqual(out["per_url"][self.URLS[0]]["cdp"]["distinct_image_sha256"], 1)
        self.assertEqual(out["per_url"][self.URLS[1]]["cdp"]["distinct_image_sha256"], 2)
        # The pooled figures the existing consumers read are unchanged.
        self.assertEqual(out["arms"]["cdp"]["blocking_ms"]["median"], 400.0)
        self.assertEqual(out["arms"]["cdp"]["blocking_ms"]["n"], 200)
        for url in self.URLS:
            for arm in ("cdp", "cdp-fast", "noop"):
                self.assertEqual(
                    out["per_url"][url][arm]["load_stage"], "navigate_load_event_ms",
                )

    NAVIGATE = {URLS[0]: 180.0, URLS[1]: 360.0}

    @classmethod
    def write_webkit(cls, path):
        """The multi-URL fixture reshaped into a webkit run. WebDriver
        classic exposes no load-event stage; its navigate call returns at
        the load event, so the load-completing duration is navigate_ms."""
        AnalyzerResolverGate.write_multi_url(path, cls.URLS, engine="webkit")

        def reshape(row):
            render = row.get("render")
            if not isinstance(render, dict):
                return
            row["render"] = {
                "ok": True, "url": render["url"], "format": render["format"],
                "engine": "webkit", "wd_host": row["endpoint"],
                "session_prewired": True,
                "stages": {
                    "resolve_ms": 0.1, "connect_total_ms": 0.4,
                    "navigate_ms": cls.NAVIGATE[row["url"]], "screenshot_ms": 1.0,
                    "total_ms": render["stages"]["total_ms"],
                },
                "image_bytes": 1024, "image_sha256": "9" * 64,
            }

        _rewrite_records(path, reshape)

    def test_a_webkit_run_reports_its_navigate_round_trip_per_url(self):
        """per_url read navigate_load_event_ms for every engine, so a webkit
        URL reported n=0 and a null median while its records carried the
        load-completing duration as navigate_ms, the stage the stall gate
        already selects by engine. The block now reads that stage and names
        it in load_stage.

        RED BEFORE THE FIX: KeyError: 'load_stage'; on the same fixture the
        block's navigate_load_event_ms summary read
        {"median": null, "lo": null, "hi": null, "n": 0} for every webkit URL.
        """
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self.write_webkit(src)
            rc = _run_analyzer_fast(["--json-out", dst, src])
            with open(dst) as source:
                out = json.load(source)
        self.assertEqual(rc, 0, out["gate"]["reasons"])
        self.assertEqual(list(out["per_url"]), self.URLS)
        for url in self.URLS:
            for arm in ("cdp", "cdp-fast"):
                cell = out["per_url"][url][arm]
                self.assertEqual(cell["load_stage"], "navigate_ms", (url, arm))
                self.assertNotIn("navigate_load_event_ms", cell)
                self.assertEqual(cell["n"], 100, (url, arm))
                self.assertEqual(cell["navigate_ms"]["n"], 100, (url, arm))
                self.assertEqual(cell["navigate_ms"]["median"], self.NAVIGATE[url])
            noop = out["per_url"][url]["noop"]
            self.assertEqual(noop["load_stage"], "navigate_ms")
            self.assertEqual(noop["navigate_ms"]["n"], 0)

    def test_a_single_url_run_reports_its_one_url(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            AnalyzerAvailability._write_clean_backend(src, "file", 200, 384.0)
            rc = _run_analyzer_fast(["--json-out", dst, src])
            with open(dst) as source:
                out = json.load(source)
        self.assertEqual(rc, 0, out["gate"]["reasons"])
        self.assertEqual(list(out["per_url"]), ["http://127.0.0.1:8000/medium.html"])
        self.assertEqual(
            out["per_url"]["http://127.0.0.1:8000/medium.html"]["cdp"]["n"], 200,
        )

    def test_a_record_url_that_contradicts_its_render_is_a_schedule_error(self):
        """per_url buckets by the record's own url stamp. The schedule check
        validated only render.url, so a record could sit in one URL's
        bucket while its render proves it rendered another, and the run
        stayed publishable."""
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            dst = os.path.join(d, "r.json")
            self.write(src)

            def cross(record):
                self.assertEqual(record["url"], self.URLS[0])
                record["url"] = self.URLS[1]  # render.url stays URLS[0]

            AnalyzerAvailability._mutate_record(src, "cdp", cross)
            rc = _run_analyzer_fast(["--json-out", dst, src])
            with open(dst) as source:
                out = json.load(source)
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)
        errors = out["gate"]["backend_metadata"]["errors"]
        self.assertTrue(
            any("url" in error and self.URLS[1] in error for error in errors),
            errors,
        )


class AnalyzerStallGate(unittest.TestCase):
    """A load event that takes tens of seconds is a stall, not a slow page.

    A resolver that never answers turns a navigation into a ~30 s wait that
    a pooled median absorbs. With --stall-max-ms the analyzer lists every
    such record and refuses to publish the run.

    RED BEFORE THE FIX: `error: unrecognized arguments: --stall-max-ms 15000`
    (argparse SystemExit 2) for every test that passes the flag, and
    KeyError: 'stall_gate' for the inert case.
    """

    URL = "http://127.0.0.1:8000/medium.html"

    @staticmethod
    def _write(path, load_event_ms, *, warmup=False, drop_stage=False):
        AnalyzerAvailability._write_clean_backend(path, "file", 200, 384.0)

        def mutate(record):
            stages = record["render"]["stages"]
            if drop_stage:
                del stages["navigate_load_event_ms"]
            else:
                stages["navigate_load_event_ms"] = load_event_ms

        AnalyzerAvailability._mutate_record(path, "cdp", mutate, warmup=warmup)

    def _analyze(self, d, extra_argv):
        src = os.path.join(d, "r.jsonl")
        dst = os.path.join(d, "r.json")
        rc = _run_analyzer_fast(extra_argv + ["--json-out", dst, src])
        with open(dst) as source:
            return rc, json.load(source)

    def test_a_31s_load_event_fails_the_gate_and_publication(self):
        with tempfile.TemporaryDirectory() as d:
            self._write(os.path.join(d, "r.jsonl"), 31000.0)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        gate = out["stall_gate"]
        self.assertEqual(gate["max_ms"], 15000)
        self.assertIs(gate["passed"], False)
        self.assertEqual(len(gate["violations"]), 1, gate)
        violation = gate["violations"][0]
        self.assertEqual(violation["url"], self.URL)
        self.assertEqual(violation["arm"], "cdp")
        self.assertEqual(violation["navigate_load_event_ms"], 31000.0)
        self.assertIs(out["publishable"], False)
        self.assertIn("stall_gate", " ".join(out["gate"]["reasons"]))
        self.assertIs(out["gate"]["stall_gate"]["passed"], False)
        self.assertEqual(rc, 5)

    def test_a_load_event_within_the_limit_passes(self):
        with tempfile.TemporaryDirectory() as d:
            self._write(os.path.join(d, "r.jsonl"), 14999.0)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        self.assertIs(out["stall_gate"]["passed"], True)
        self.assertEqual(out["stall_gate"]["violations"], [])
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)

    def test_without_a_limit_the_gate_is_inert(self):
        with tempfile.TemporaryDirectory() as d:
            self._write(os.path.join(d, "r.jsonl"), 31000.0)
            rc, out = self._analyze(d, [])
        self.assertEqual(
            out["stall_gate"],
            {"max_ms": None, "passed": True, "evaluated": 0, "violations": []},
        )
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)

    def test_a_warmup_stall_is_still_a_violation(self):
        with tempfile.TemporaryDirectory() as d:
            self._write(os.path.join(d, "r.jsonl"), 31000.0, warmup=True)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        self.assertIs(out["stall_gate"]["passed"], False)
        self.assertIs(out["stall_gate"]["violations"][0]["warmup"], True)
        self.assertEqual(rc, 5)

    def test_a_successful_render_without_the_stage_cannot_pass(self):
        """A record that never timed its load event has not shown it did not stall."""
        with tempfile.TemporaryDirectory() as d:
            self._write(os.path.join(d, "r.jsonl"), None, drop_stage=True)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        self.assertIs(out["stall_gate"]["passed"], False)
        self.assertIsNone(out["stall_gate"]["violations"][0]["navigate_load_event_ms"])
        self.assertEqual(rc, 5)

    def test_a_non_positive_limit_is_refused(self):
        with tempfile.TemporaryDirectory() as d:
            src = os.path.join(d, "r.jsonl")
            AnalyzerAvailability._write_clean_backend(src, "file", 200, 384.0)
            from contextlib import redirect_stderr
            stderr = io.StringIO()
            with self.assertRaises(SystemExit) as raised:
                with redirect_stdout(io.StringIO()), redirect_stderr(stderr):
                    reqanalyze.main_with(["--stall-max-ms", "0", src])
            self.assertEqual(raised.exception.code, 2)
            # An unknown flag also exits 2, which let this pass before the
            # flag existed; the refusal has to be the range check.
            self.assertIn("positive", stderr.getvalue())

    def test_a_negative_load_event_is_a_violation(self):
        """A stage that ran backwards was not timed; it cannot prove the
        render did not stall, and the gate treated it as within the limit."""
        with tempfile.TemporaryDirectory() as d:
            self._write(os.path.join(d, "r.jsonl"), -1.0)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        gate = out["stall_gate"]
        self.assertIs(gate["passed"], False, gate)
        self.assertEqual(len(gate["violations"]), 1, gate)
        self.assertEqual(gate["violations"][0]["navigate_load_event_ms"], -1.0)
        self.assertIs(out["publishable"], False)
        self.assertEqual(rc, 5)

    @staticmethod
    def _webkit(path, navigate_ms):
        """The chromium fixture reshaped into a webkit run.

        WebDriver classic exposes no load-event stage; its navigate call
        returns at the load event, so a stall lands in navigate_ms.
        """
        AnalyzerAvailability._write_clean_backend(
            path, "file", 200, 384.0, engine="webkit",
        )

        def reshape(row):
            render = row.get("render")
            if not isinstance(render, dict):
                return
            row["render"] = {
                "ok": True, "url": render["url"], "format": render["format"],
                "engine": "webkit", "wd_host": row["endpoint"],
                "session_prewired": True,
                "stages": {
                    "resolve_ms": 0.1, "connect_total_ms": 0.4,
                    "navigate_ms": navigate_ms, "screenshot_ms": 1.0,
                    "total_ms": render["stages"]["total_ms"],
                },
                "image_bytes": 1024, "image_sha256": "9" * 64,
            }

        _rewrite_records(path, reshape)

    def test_a_webkit_run_is_gated_on_its_navigate_round_trip(self):
        """An armed gate that skipped every webkit record reported
        passed=true having evaluated nothing, so a webkit stall of any
        length published."""
        with tempfile.TemporaryDirectory() as d:
            self._webkit(os.path.join(d, "r.jsonl"), 1.0)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        self.assertIs(out["publishable"], True, out["gate"]["reasons"])
        self.assertEqual(rc, 0)
        self.assertIs(out["stall_gate"]["passed"], True)
        self.assertEqual(out["stall_gate"]["evaluated"], 404)
        with tempfile.TemporaryDirectory() as d:
            self._webkit(os.path.join(d, "r.jsonl"), 31000.0)
            rc, out = self._analyze(d, ["--stall-max-ms", "15000"])
        self.assertIs(out["stall_gate"]["passed"], False, out["stall_gate"])
        self.assertEqual(rc, 5)
        violation = out["stall_gate"]["violations"][0]
        self.assertEqual(violation["stage"], "navigate_ms")
        self.assertEqual(violation["navigate_ms"], 31000.0)


class PublicationGateInvocation(unittest.TestCase):
    """`reqbench.sh run` arms the analyzer's stall gate from STALL_MAX_MS.

    reqanalyze grew --stall-max-ms and campaign_summary refuses an analysis
    whose gate was never armed, but nothing passed the flag: every run the
    campaign produced was un-indexable by construction. The analyzer call
    is a function so it can be driven here with a python3 stub on PATH, the
    way HugepageGuards drives the pool helpers.

    RED BEFORE THE FIX: bash: line 1: apply_publication_gates: command not
    found (the call was inline in cmd_run), and `make -n` printed the
    analyze recipe without --stall-max-ms.
    """

    SH = os.path.join(HERE, "reqbench.sh")
    REPO = os.path.dirname(os.path.dirname(HERE))

    def _gate(self, env_extra):
        d = tempfile.mkdtemp(prefix="pubgate-")
        self.addCleanup(shutil.rmtree, d)
        binx = os.path.join(d, "bin")
        os.makedirs(binx)
        argv_log = os.path.join(d, "python3-argv")
        for name, body in (
            ("sudo", '#!/bin/bash\nexec "$@"\n'),
            ("python3", f'#!/bin/bash\nprintf "%s\\n" "$@" > "{argv_log}"\nexit 0\n'),
        ):
            with open(os.path.join(binx, name), "w") as handle:
                handle.write(body)
            os.chmod(os.path.join(binx, name), 0o755)
        results = os.path.join(d, "results")
        os.makedirs(results)
        env = dict(os.environ)
        env.pop("STALL_MAX_MS", None)
        env.update(
            PATH=binx + os.pathsep + env["PATH"],
            TAG="tag-under-test",
            DATA_ROOT=d,
            RESULTS=results,
        )
        env.update(env_extra)
        result = subprocess.run(
            ["bash", "-c", f'source "{self.SH}" && apply_publication_gates'],
            capture_output=True, text=True, env=env, timeout=60)
        argv = []
        if os.path.exists(argv_log):
            with open(argv_log) as handle:
                argv = handle.read().splitlines()
        return result, argv, results

    def test_stall_max_ms_reaches_the_analyzer(self):
        result, argv, results = self._gate({"STALL_MAX_MS": "15000"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(argv and argv[0].endswith("reqanalyze.py"), argv)
        self.assertIn("--stall-max-ms", argv)
        self.assertEqual(argv[argv.index("--stall-max-ms") + 1], "15000")
        self.assertEqual(argv[argv.index("--json-out") + 1],
                         os.path.join(results, "analysis.json"))
        self.assertEqual(argv[-1], os.path.join(results, "reqbench.jsonl"))

    def test_an_unset_knob_leaves_the_gate_unarmed(self):
        """The fixture runs (medium.html) keep their existing behaviour."""
        result, argv, _results = self._gate({})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(argv and argv[0].endswith("reqanalyze.py"), argv)
        self.assertNotIn("--stall-max-ms", argv)

    def test_the_make_analyze_target_passes_the_knob(self):
        """`make analyze-chromium-request` calls reqanalyze directly and has
        to arm the gate the same way."""
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "reqbench.jsonl"), "w") as handle:
                handle.write("{}\n")
            armed = subprocess.run(
                ["make", "-n", "-C", self.REPO, "analyze-chromium-request",
                 f"RESULTS={d}", "STALL_MAX_MS=15000"],
                capture_output=True, text=True, timeout=120)
            self.assertEqual(armed.returncode, 0, armed.stderr[-2000:])
            self.assertIn("reqanalyze.py", armed.stdout)
            self.assertIn("--stall-max-ms 15000", armed.stdout)
            unarmed = subprocess.run(
                ["make", "-n", "-C", self.REPO, "analyze-chromium-request",
                 f"RESULTS={d}"],
                capture_output=True, text=True, timeout=120)
            self.assertEqual(unarmed.returncode, 0, unarmed.stderr[-2000:])
            self.assertIn("reqanalyze.py", unarmed.stdout)
            self.assertNotIn("--stall-max-ms", unarmed.stdout)


class CampaignSummaryFromAnalyzerOutput(unittest.TestCase):
    """campaign_summary.py reads what reqanalyze.py actually writes.

    test_campaign_summary.py drives the index from hand-written analysis.json
    fixtures, so a field the analyzer spells differently, or a gate the
    analyzer leaves unarmed, would pass both modules' own tests and fail only
    on a real campaign. This runs the analyzer on a corpus-shaped run (two
    hostnames, guest_dns set) and hands its analysis.json, plus a
    dns-evidence.json in corpus_campaign.sh's shape, to the index.

    RED BEFORE THE FIX: without --stall-max-ms the analyzer writes stall_gate
    {max_ms: null, passed: true, evaluated: 0} and the index accepted it:
    AssertionError: 0 == 0 : wrote .../campaign-x-summary.json: 1 cell(s).
    The armed case is the positive control.
    """

    CORPUS = ["https://example.com/", "https://developer.mozilla.org/en-US/"]

    @classmethod
    def _evidence(cls, run_dir, verdict):
        """dns-evidence.json plus every file it names, as the campaign leaves
        them. corpus_campaign.sh hands HOP D the same URL list it measures on
        (VERIFY_DNS_URLS="$URLS") and the hostnames it derives from it, so
        every bracket covers the whole corpus, and it reads the run_id out of
        the analysis.json the measured run's publication gate wrote, which is
        what binds the bundle to this run."""
        with open(os.path.join(run_dir, "analysis.json")) as handle:
            run_id = json.load(handle)["run_id"]
        hosts = {urlsplit(url).netloc: {"answer": "10.0.2.2", "ok": True}
                 for url in cls.CORPUS}
        urls = {url: {"status": 200, "ok": True, "proxy_env_ignored": []}
                for url in cls.CORPUS}
        verify_files = []
        verify_hashes = {}
        for stage in ("pre", "before-run", "after-run"):
            path = os.path.join(run_dir, f"verify-dns-{stage}.json")
            with open(path, "w") as handle:
                json.dump({
                    "dns_server": "10.0.2.2", "resolv_conf_vm": "nameserver 10.0.2.2\n",
                    "resolv_conf_container": "nameserver 10.0.2.2\n",
                    "hosts": hosts,
                    "urls": urls,
                    "proxies_disabled": True,
                    "timestamp": "2026-08-28T00:00:00Z", "passed": True,
                }, handle)
            verify_files.append(path)
            with open(path, "rb") as handle:
                verify_hashes[f"verify-dns-{stage}.json"] = hashlib.sha256(
                    handle.read()).hexdigest()
        hashes = {}
        # The replay server's own logs and the campaign's per-bracket record of
        # what it served. campaign_summary requires all three beside the
        # evidence, each hashing to what the verdict recorded.
        # replay-queries.log is read back against corpus-dns.log rather than
        # only hashed, so the two agree the way a campaign leaves them: one
        # record per bracket, in order, over its own window, and in that
        # window one A answer per host the bracket names.
        dns, records, row = [], [], 0
        for stage in ("pre", "before-run", "after-run"):
            for host in hosts:
                dns.append(json.dumps({"ts": 1.0 + row, "peer": "10.0.2.100",
                                       "qname": host, "qtype": 1,
                                       "answer": "10.0.2.2"}))
            records.append(f"{stage} since_row={row} queries={len(hosts)} "
                           f"hosts_seen={len(hosts)}/{len(hosts)} missing=none")
            row += len(hosts)
        bodies = {
            "corpus-dns.log": "".join(line + "\n" for line in dns),
            "corpus-access.log": '{"ts": 1.0}\n',
            "replay-queries.log": "".join(line + "\n" for line in records),
        }
        for name, body in bodies.items():
            path = os.path.join(run_dir, name)
            with open(path, "w") as handle:
                handle.write(body)
            with open(path, "rb") as handle:
                hashes[name] = hashlib.sha256(handle.read()).hexdigest()
        with open(os.path.join(run_dir, "dns-owner.log"), "w") as handle:
            handle.write("2026-08-28T00:00:00Z owner_pid=4242 dnsmasq=inactive\n" * 12)
        return {
            "run_id": run_id,
            "serve_pid": 4242,
            "dnsmasq_was_active_before": True,
            "dnsmasq_active_after_restore": False,
            "dnsmasq_state_after_restore": "inactive",
            "sampler_alive_at_stop": True,
            "samples": 12,
            "sample_interval_s": 10,
            "owner_log": os.path.join(run_dir, "dns-owner.log"),
            "first_mismatch": None,
            "verify_files": verify_files,
            "verify_file_sha256": verify_hashes,
            "corpus_dns_log_sha256": hashes["corpus-dns.log"],
            "corpus_access_log_sha256": hashes["corpus-access.log"],
            "replay_queries_log_sha256": hashes["replay-queries.log"],
            "corpus_serve_exit_status": 0,
            "reason": None,
            "verdict": verdict,
        }

    def _run_dir(self, d, analyzer_argv):
        run_dir = os.path.join(d, "reqbench-20260828-000000-corpus")
        os.makedirs(run_dir)
        src = os.path.join(run_dir, "reqbench.jsonl")
        AnalyzerResolverGate.write_multi_url(src, self.CORPUS, guest_dns="10.0.2.2")
        analysis = os.path.join(run_dir, "analysis.json")
        rc = _run_analyzer_fast(analyzer_argv + ["--json-out", analysis, src])
        self.assertEqual(rc, 0)
        with open(os.path.join(run_dir, "dns-evidence.json"), "w") as handle:
            json.dump(self._evidence(run_dir, "clean"), handle)
        # The diag summary reqbench.sh diag leaves beside a corpus run; the
        # index refuses a resolver run without one, and binds the one it
        # finds to the analyzer's cell (snapshot generation and config, tag,
        # engine, backend, UFFD mode, sealed runtime bundle), so the identity
        # comes from the analysis the analyzer just wrote, spelled the way it
        # spells it.
        with open(analysis) as handle:
            cell = json.load(handle)["cell"]
        os.makedirs(os.path.join(run_dir, "diag"))
        with open(os.path.join(run_dir, "diag", "summary.json"), "w") as handle:
            json.dump({
                "engine": cell["engine"], "tag": cell["snapshot"],
                "backend": cell["backend"], "uffd_mode": cell["uffd_mode"],
                "uffd_prefetch": None,
                "snapshot_generation_id": cell["snapshot_generation_id"],
                "snapshot_config_sha256": cell["snapshot_config_sha256"],
                "runtime_bundle_intact": True,
                "runtime_bundle_sha256": cell["runtime_bundle_sha256"],
                "reps": 3,
                "urls": {url: {"reps": 3, "renders_ok": 3, "max_load_ms": 812.5,
                               "max_pending_at_load": 2, "remote_ips": {"10.0.2.2": 9},
                               "errors": {}} for url in self.CORPUS},
                "violations": [], "teardown_failures": 0, "passed": True,
                "limits": {"expect_ips": ["10.0.2.2"], "max_load_ms": 15000},
            }, handle)
        return run_dir

    @staticmethod
    def _summarize(out, run_dirs):
        stdout, stderr = io.StringIO(), io.StringIO()
        with redirect_stdout(stdout), redirect_stderr(stderr):
            rc = campaign_summary.main_with(["--out", out] + list(run_dirs))
        return rc, stdout.getvalue() + stderr.getvalue()

    def test_an_analysis_without_a_stall_limit_is_not_indexed(self):
        with tempfile.TemporaryDirectory() as d:
            run_dir = self._run_dir(d, [])
            with open(os.path.join(run_dir, "analysis.json")) as source:
                gate = json.load(source)["stall_gate"]
            self.assertIsNone(gate["max_ms"])
            self.assertEqual(gate["evaluated"], 0)
            out = os.path.join(d, "campaign-x-summary.json")
            rc, text = self._summarize(out, [run_dir])
            self.assertNotEqual(rc, 0, text)
            self.assertFalse(os.path.exists(out))
            self.assertIn("--stall-max-ms", text)

    def test_a_gated_analysis_with_clean_evidence_is_indexed(self):
        with tempfile.TemporaryDirectory() as d:
            run_dir = self._run_dir(d, ["--stall-max-ms", "15000"])
            out = os.path.join(d, "campaign-x-summary.json")
            rc, text = self._summarize(out, [run_dir])
            self.assertEqual(rc, 0, text)
            with open(out) as source:
                index = json.load(source)
        self.assertEqual(len(index["cells"]), 1)
        cell = index["cells"][0]
        self.assertEqual(cell["engine"], "chromium")
        self.assertEqual(cell["cpu"], 2)
        self.assertEqual(cell["memory_mib"], 1024)
        self.assertEqual(cell["guest_dns"], "10.0.2.2")
        self.assertEqual(cell["backend"], "file")
        self.assertEqual(cell["uffd_mode"], "file")
        self.assertIs(cell["stall_gate_passed"], True)
        self.assertEqual(cell["dns_verdict"], "clean")
        self.assertEqual(cell["headline"]["cdp"]["blocking_ms"], 384.0)
        self.assertEqual(cell["headline"]["cdp"]["n"], 200)
        self.assertIsNone(cell["load_evidence"]["continuous_owner_log"])
        self.assertEqual(cell["load_evidence"]["measured_requests"]["samples"], 800)
        self.assertEqual(
            cell["load_evidence"]["measured_requests"]["per_arm"]["cdp"]["samples"],
            200,
        )
        self.assertEqual(cell["diag"], {
            "diag_passed": True, "violations_count": 0,
            "max_load_ms": {url: 812.5 for url in self.CORPUS},
            "errors": {url: {} for url in self.CORPUS},
        })
        self.assertEqual(
            {os.path.basename(entry["path"]) for entry in index["generated_from"]},
            {
                "analysis.json", "dns-evidence.json", "verify-dns-pre.json",
                "verify-dns-before-run.json", "verify-dns-after-run.json",
                "dns-owner.log", "corpus-dns.log", "corpus-access.log",
                "replay-queries.log", "summary.json", "reqbench.jsonl",
            },
        )
