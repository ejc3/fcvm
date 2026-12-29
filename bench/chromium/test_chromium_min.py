"""bench/chromium-min's scripts and bench/browser-memory's probe, against stubs: no browser and no VM."""

import ctypes
import importlib.util
import json
import mmap
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time
import types
import unittest
from unittest import mock

BENCH = pathlib.Path(__file__).resolve().parents[1]
MIN = BENCH / "chromium-min"
GUARD = 120  # seconds; only a hang reaches it

FCVM = """#!/bin/sh
case "$*" in
  "podman prepare"*) echo "$*" >> "$CALLS/prepare";;
  "snapshot hold"*) echo "$3 $$" >> "$CALLS/hold"
    while [ -n "${GATE:-}" ] && [ ! -e "$GATE" ]; do sleep .05; done
    echo "{\\"memory_base\\":\\"/base/$$\\"}"; exec sleep 600;;
  "paths"*) echo "{\\"data_dir\\":\\"$CALLS\\"}";;
esac
"""
# A build ends only when both have staged their browser, so that each reads what the other may have replaced.
PODMAN = """#!/bin/bash
case "$1" in
  image) [ -n "${IMAGES:-}" ];;
  build) while [ $# -gt 0 ]; do [ "$1" != -t ] || tag="$2"; dir="$1"; shift; done
    : > "$CALLS/started-$BASHPID"
    for i in $(seq 2400); do set -- "$CALLS"/started-*; [ $# -ge 2 ] && break; sleep .05; done
    cat "$dir/shell/chrome-headless-shell" > "$CALLS/built-${tag##*/}";;
esac
"""


def until(what, true):
    end = time.monotonic() + GUARD
    while not true():
        if time.monotonic() > end:
            raise AssertionError("never happened: " + what)
        time.sleep(0.02)


def alive(pid):
    try:
        return pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


class Scripts(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = pathlib.Path(tmp.name)
        self.calls, self.work, self.bin = (self.dir / d for d in ("calls", "work", "work/node/bin"))
        for d in (self.calls, self.bin, self.work / "log"):
            d.mkdir(parents=True)
        self.stub("fcvm", FCVM)
        self.stub("podman", PODMAN)
        self.stub("sync", "#!/bin/sh\n")
        self.stub("sudo", "#!/bin/sh\nexit 7\n")  # the first thing after the arms are ready: a run ends there
        self.stub("flock", '#!/bin/sh\necho "$*" >> "$CALLS/flock"\nexec "$REAL_FLOCK" "$@"\n')
        self.env = {**os.environ, "WORK": str(self.work), "FCVM": str(self.bin / "fcvm"), "CALLS": str(self.calls),
                    "REAL_FLOCK": shutil.which("flock"), "IMAGES": "1"}
        for name in ("MEM", "CPUS", "GATE"):
            self.env.pop(name, None)
        self.addCleanup(self.end_holds)

    def stub(self, name, text):
        (self.bin / name).write_text(text)
        (self.bin / name).chmod(0o755)

    def browser(self, name):
        d = self.dir / name
        d.mkdir(exist_ok=True)
        (d / "chrome-headless-shell").write_text(name)
        (d / "chrome-headless-shell").chmod(0o755)
        return d

    def end_holds(self):
        for line in self.lines("hold"):
            if alive(line.split()[1]):
                os.kill(int(line.split()[1]), 9)

    def lines(self, name):
        f = self.calls / name
        return f.read_text().splitlines() if f.exists() else []

    def start(self, *args, **env):
        return subprocess.Popen(["bash", str(MIN / "min.sh"), *args], env={**self.env, **env}, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def run_min(self, *args, **env):
        p = self.start(*args, **env)
        out, err = p.communicate(timeout=GUARD)
        return types.SimpleNamespace(code=p.returncode, out=out, err=err)

    def arms(self, n, arm):
        """The arms a run would measure: `measure` writes them before it touches the machine."""
        out = self.dir / f"out{n}"
        r = self.run_min("clones", str(out), arm)
        self.assertTrue((out / "arms.json").exists(), r.err)
        return json.loads((out / "arms.json").read_text())["arms"]

    def variant(self, *args):
        r = self.run_min("variant", "x", f"shell={self.browser('a')}", "snaps=1", *args)
        self.assertEqual(r.code, 0, r.err)

    def test_a_changed_variant_gets_a_new_snapshot_and_a_new_hold(self):
        self.variant("cpus=8")
        first = self.arms(1, "vm:x")
        self.variant("cpus=8")
        self.assertEqual(self.arms(2, "vm:x"), first)
        self.assertEqual(len(self.lines("prepare")), 1, "the same variant is not prepared twice")
        self.variant("cpus=4")
        second = self.arms(3, "vm:x")
        self.assertEqual(len(self.lines("prepare")), 2)
        self.assertIn("--cpu 4 ", self.lines("prepare")[1])
        self.assertNotEqual(second[0]["snaps"][0]["base"], first[0]["snaps"][0]["base"])
        old, new = (line.split()[1] for line in self.lines("hold"))
        self.assertFalse(alive(old), "the old snapshot's memory is still held")
        self.assertTrue(alive(new))
        # the same path with another browser in it
        (self.dir / "a/chrome-headless-shell").write_text("rebuilt")
        self.arms(4, "vm:x")
        self.assertEqual(len(self.lines("prepare")), 3)

    def test_drop_is_refused_for_a_vm_arm(self):
        self.variant("drop=--mute-audio")
        self.assertEqual(self.arms(1, "host:x")[0]["drop"], ["--mute-audio"])
        r = self.run_min("clones", str(self.dir / "vm"), "vm:x")
        self.assertEqual(r.code, 2, r.err)
        self.assertIn("BLOCKED", r.err)
        self.assertEqual(self.lines("prepare"), [])

    def test_a_snapshot_whose_memory_is_not_held_stops_the_run(self):
        self.variant()
        self.stub("fcvm", FCVM.replace('echo "$3 $$" >> "$CALLS/hold"', "exit 1"))
        r = self.run_min("clones", str(self.dir / "out"), "vm:x")
        self.assertIn("is not held", r.err)
        self.assertFalse((self.dir / "out/arms.json").exists())

    def test_two_image_builds_at_once_each_get_their_own_browser(self):
        for name in ("a", "b"):
            self.assertEqual(self.run_min("variant", name, f"shell={self.browser(name)}").code, 0)
        runs = [self.start("image", name, IMAGES="") for name in ("a", "b")]
        for name, p in zip(("a", "b"), runs):
            out, err = p.communicate(timeout=GUARD)
            self.assertEqual(p.returncode, 0, err)
            self.assertEqual((self.calls / f"built-{out.strip().split('/')[-1]}").read_text(), name)
        self.assertEqual(list(self.work.glob("img-cm*")), [])

    def test_two_runs_at_once_share_one_hold(self):
        gate = self.dir / "gate"
        one = self.start("hold", "t", GATE=str(gate))
        until("the first hold", lambda: self.lines("hold"))
        two = self.start("hold", "t", GATE=str(gate))
        until("the second run at the lock", lambda: len(self.lines("flock")) == 2 or len(self.lines("hold")) == 2)
        gate.touch()
        got = [p.communicate(timeout=GUARD)[0] for p in (one, two)]
        self.assertEqual(len(self.lines("hold")), 1)
        self.assertEqual(got[0], got[1])

    def test_fetch_finds_its_helpers_from_a_relative_path(self):
        build = self.dir / "min/build"
        build.mkdir(parents=True)
        shutil.copy(MIN / "build/fetch.sh", build)
        for name in ("llvm", "qemu"):
            (build / f"fetch-{name}.sh").write_text(f'echo "{name} $1" >> "$CALLS/helpers"\n')
        store = self.dir / "store"
        for f, text in {"cr/src/chrome/build/linux.pgo.txt": "p", "cr/src/chrome/build/pgo_profiles/p": "p", "home/vpython/x": "",
                        "cr/src/third_party/node/update_node_binaries": 'NODE_VERSION="v1"\n', "tmp/node-v1-linux-arm64.tar.xz": "n"}.items():
            (store / f).parent.mkdir(parents=True, exist_ok=True)
            (store / f).write_text(text)
        for name in ("git", "gclient", "python3", "tar"):
            self.stub(name, "#!/bin/sh\n")
        self.stub("sha256sum", "#!/bin/sh\ncat > /dev/null\n")
        self.stub("curl", "#!/bin/sh\necho '0  node-v1-linux-arm64.tar.xz'\n")
        for given in (str(store), "../store"):
            with self.subTest(given=given):
                (self.calls / "helpers").unlink(missing_ok=True)
                r = subprocess.run(["bash", "build/fetch.sh", given], cwd=build.parent, capture_output=True, text=True, timeout=GUARD,
                                   env={**self.env, "FETCH_CLEAN": "1", "PATH": f"{self.bin}:{os.environ['PATH']}"})
                self.assertEqual((r.returncode, self.lines("helpers")), (0, [f"llvm {store}", f"qemu {store}"]), r.stderr[-400:])


class Tables(unittest.TestCase):
    def table(self, mode, rows, *args):
        with tempfile.TemporaryDirectory() as d:
            pathlib.Path(d, "rows.jsonl").write_text("".join(json.dumps(r) + "\n" for r in [*rows, {"end": 1}]))
            r = subprocess.run([sys.executable, str(MIN / "table.py"), mode, d, *args], capture_output=True, text=True, timeout=GUARD)
        self.assertEqual(r.returncode, 0, r.stderr)
        return [line.split() for line in r.stdout.splitlines()]

    def test_a_page_that_failed_every_time_is_marked(self):
        rows = [{"arms": [{"name": "old"}, {"name": "new"}]}]
        for arm in ("old", "new"):
            rows += [{"arm": arm, "page": "good", "ok": True, "ms": 100, "cpu": 50}, {"arm": arm, "page": "good", "ok": False},
                     {"arm": arm, "page": "bad", "ok": arm == "old", **({"ms": 70, "cpu": 40} if arm == "old" else {})}]
        got = self.table("pages", rows, "new", "--base", "old")
        self.assertEqual(next(r for r in got if r[0] == "good")[-2:], ["1", "1"])
        self.assertEqual(next(r for r in got if r[0] == "bad"), "bad 70.0 - no samples 40.0 - no samples 0 1".split())

    def test_a_failed_render_is_counted_and_left_out_of_the_medians(self):
        def row(ok, mib):
            m = {"Pss": mib * 1024, "Private_Dirty": mib * 1024, "Pss_Dirty": 0, "Shared_Dirty": 0, "procs": [1]}
            return {"alone": "x", "page": "p", "ok": ok, "idle": m, "drawn": m, "closed": m, "anon_top": 0}

        got = self.table("alone", [row(True, 100), row(False, 10), row(False, 10)])
        line = next(r for r in got if r[:2] == ["p", "x"])
        self.assertEqual(line[2:5], ["1", "2", "100.0"])
        self.assertEqual(sum(r[0] == "FAILED" for r in got), 2)


class Probe(unittest.TestCase):
    def test_memory_given_back_and_used_again_is_the_clones_own(self):
        """This process stands in for the VMM: a private mapping of the image with anonymous memory over a part of it."""
        spec = importlib.util.spec_from_file_location("probe", BENCH / "browser-memory/probe.py")
        probe = importlib.util.module_from_spec(spec)
        with mock.patch("os.uname", return_value=types.SimpleNamespace(machine="aarch64")):
            spec.loader.exec_module(probe)
        page = probe.PAGE
        if mmap.PAGESIZE != page:
            self.fail(f"the probe reads {page}-byte pages, this machine has {mmap.PAGESIZE}")
        libc = ctypes.CDLL(None, use_errno=True)
        libc.mmap.restype, libc.mmap.argtypes = ctypes.c_void_p, [ctypes.c_void_p, ctypes.c_size_t, *[ctypes.c_int] * 3, ctypes.c_long]
        libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        with tempfile.NamedTemporaryFile() as f:
            f.write(b"s" * page * 8)
            f.flush()
            rw, fixed = mmap.PROT_READ | mmap.PROT_WRITE, 0x10
            at = libc.mmap(None, page * 8, rw, mmap.MAP_PRIVATE, f.fileno(), 0)
            self.addCleanup(libc.munmap, at, page * 8)
            for i, n in ((3, 2), (7, 1)):  # inside, and the last page
                self.assertEqual(libc.mmap(at + i * page, n * page, rw, mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS | fixed, -1, 0), at + i * page)
            for i in (1, 4, 7):
                ctypes.memset(at + i * page, ord("w"), page)
            ctypes.string_at(at, page)
            own, present = probe.own_pages(os.getpid(), f.name)
            self.assertEqual(sorted(off // page for off in own), [1, 4, 7])
            self.assertGreaterEqual(present, 4)
            self.assertEqual(probe.page_at(os.getpid(), f.name, 4 * page), b"w" * page)


class Features(unittest.TestCase):
    def ends(self, stub, says, **env):
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            for f in ("2x2-green.mp4", "2x2-green.webm"):
                (d / f).touch()
            (d / "browser").write_text('#!/bin/sh\necho $$ > "$SEEN/pid"; for a; do case "$a" in --user-data-dir=*) echo "${a#*=}" > "$SEEN/profile";; esac; done\n' + stub)
            (d / "browser").chmod(0o755)
            p = subprocess.Popen(["node", str(MIN / "features.mjs"), str(d), f"x={d}/browser"], env={**os.environ, "SEEN": str(d), **env}, text=True,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            try:
                _, err = p.communicate(timeout=GUARD)
            finally:
                p.kill()
                pid, profile = (pathlib.Path(d, f).read_text().strip() for f in ("pid", "profile"))
                left = (alive(pid), os.path.exists(profile))
                if left[0]:
                    os.kill(int(pid), 9)
                shutil.rmtree(profile, ignore_errors=True)
            self.assertNotEqual(p.returncode, 0)
            self.assertIn(says, err)
            self.assertEqual(left, (False, False), "the browser or its profile was left behind")

    def test_a_browser_that_says_nothing_ends_at_the_deadline(self):
        self.ends("exec sleep 600\n", "gave no answers", DEADLINE="1")

    def test_a_browser_that_cannot_be_reached_is_cleaned_up(self):
        self.ends("echo 'DevTools listening on ws://127.0.0.1:1/devtools' >&2; exec sleep 600\n", "fetch failed")


if __name__ == "__main__":
    unittest.main()
