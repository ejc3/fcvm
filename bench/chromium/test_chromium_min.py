"""bench/chromium-min's scripts and bench/browser-memory's probe, against stubs: no browser and no VM."""

import ctypes
import importlib.util
import json
import mmap
import os
import pathlib
import array
import base64
import contextlib
import io
import platform
import runpy
import resource
import signal
import shutil
import subprocess
import sys
import tempfile
import time
import types
import unittest
import zlib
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
  image) if [ "$2" = inspect ]; then echo "${BASE_ID:-base-one}"; else [ -n "${IMAGES:-}" ]; fi;;
  build) while [ $# -gt 0 ]; do [ "$1" != -t ] || tag="$2"; dir="$1"; shift; done
    : > "$CALLS/started-$BASHPID"
    for i in $(seq 2400); do set -- "$CALLS"/started-*; [ $# -ge 2 ] && break; sleep .05; done
    cat "$dir/shell/chrome-headless-shell" > "$CALLS/built-${tag##*/}";;
esac
"""


def no_core():
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))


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

    def test_another_base_image_gives_another_tag(self):
        self.variant()
        one, two = (self.run_min("image", "x", BASE_ID=base) for base in ("base-one", "base-two"))
        self.assertEqual((one.code, two.code), (0, 0), one.err + two.err)
        self.assertNotEqual(one.out, two.out)

    def test_a_holder_that_never_answers_is_ended(self):
        self.stub("fcvm", '#!/bin/sh\necho "$3 $$" >> "$CALLS/hold"; exec sleep 600\n')
        r = self.run_min("hold", "t", HOLD_TRIES="20")
        self.assertIn("is not held", r.err)
        pids = [line.split()[1] for line in self.lines("hold")]
        self.assertEqual((len(pids), [alive(pid) for pid in pids]), (1, [False]))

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


def stubs(root, **named):
    """A directory of stub commands, one for each name."""
    d = root / "bin"
    d.mkdir(exist_ok=True)
    for name, text in named.items():
        (d / name).write_text("#!/bin/bash\n" + text + "\n")
        (d / name).chmod(0o755)
    return d


class CleanUp(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = pathlib.Path(tmp.name)

    def run_bash(self, *argv, cwd=None, **env):
        return subprocess.run(["bash", *argv], cwd=cwd, capture_output=True, text=True, timeout=GUARD,
                              env={**os.environ, "CALLS": str(self.dir), "WORK": str(self.dir), **env,
                                   "PATH": f"{self.dir}/bin:{os.environ['PATH']}"})

    def test_fault_around_is_restored_when_a_container_cannot_be_removed(self):
        (self.dir / "node/bin").mkdir(parents=True)
        stubs(self.dir, sudo='case "$1" in cat) echo 65536;; tee) cat >> "$CALLS/written";; *) exit 0;; esac',
              podman='case "$*" in *"--entrypoint tar"*) tar -cf - -T /dev/null;; "run -d"*) echo cid;; logs*) echo "CHROMIUM_BENCH_READY x";; inspect*) echo 1;; rm*) exit 1;; esac',
              curl="exit 0", node="exit 0", sleep="exit 0")
        r = self.run_bash(str(MIN / "touched.sh"), "image", str(self.dir / "out"))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.dir / "written").read_text().split(), ["4096", "65536"], r.stderr[-400:])

    def test_fault_around_that_cannot_be_restored_fails_the_run(self):
        (self.dir / "node/bin").mkdir(parents=True)
        stubs(self.dir, sudo='case "$1" in cat) echo 65536;; tee) read -r v; echo "$v" >> "$CALLS/written"; [ "$v" = 4096 ];; *) exit 0;; esac',
              podman='case "$*" in *"--entrypoint tar"*) tar -cf - -T /dev/null;; "run -d"*) echo cid;; logs*) echo "CHROMIUM_BENCH_READY x";; inspect*) echo 1;; esac',
              curl="exit 0", node="exit 0", sleep="exit 0")
        r = self.run_bash(str(MIN / "touched.sh"), "image", str(self.dir / "out"))
        self.assertEqual((self.dir / "written").read_text().split(), ["4096", "65536"], r.stderr[-400:])
        self.assertNotEqual(r.returncode, 0, r.stderr)

    def test_a_read_error_in_the_preload_stops_the_browser(self):
        shell = self.dir / "shell"
        (shell / "unreadable").mkdir(parents=True)  # opens, and every read of it fails
        (shell / "chrome-headless-shell").write_text('#!/bin/sh\necho started\n')
        (shell / "chrome-headless-shell").chmod(0o755)
        (shell / "touched.list").write_text(f"{shell}/unreadable\t0\t1\n")
        r = self.run_bash(str(MIN / "chromium.sh"), CM_PRELOAD="touched", CM_SHELL=str(shell))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("started", r.stdout)
        self.assertIn(f"{shell}/unreadable: ", r.stderr)

    def test_a_listed_file_the_image_does_not_have_is_passed_over_outside_the_browsers_directory(self):
        # The list is recorded once and shipped with the browser; a later build of the base image may
        # name its libraries and fonts otherwise.
        shell = self.dir / "shell"
        shell.mkdir()
        (shell / "chrome-headless-shell").write_text('#!/bin/sh\necho started\n')
        (shell / "chrome-headless-shell").chmod(0o755)
        (shell / "present").write_bytes(b"x" * 8192)
        gone = self.dir / "gone-library"
        (shell / "touched.list").write_text(f"{gone}\t0\t1\n{gone}\t4\t1\n{shell}/present\t0\t2\n")
        r = self.run_bash(str(MIN / "chromium.sh"), CM_PRELOAD="touched", CM_SHELL=str(shell))
        self.assertEqual((r.returncode, r.stdout), (0, "started\n"), r.stderr)
        self.assertEqual(r.stderr.count(f"not preloaded: {gone}"), 1, r.stderr)
        # the browser's own files are the list's own: one missing is a broken image
        (shell / "touched.list").write_text(f"{shell}/gone\t0\t1\n")
        r = self.run_bash(str(MIN / "chromium.sh"), CM_PRELOAD="touched", CM_SHELL=str(shell))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("started", r.stdout)

    def test_the_pages_image_takes_the_whole_directory_and_refuses_one_without_its_list(self):
        shell = self.dir / "shell"
        shell.mkdir()
        (shell / "chrome-headless-shell").write_text("browser")
        (shell / "LICENSE").write_text("licence")
        stubs(self.dir, podman='case "$1" in build) while [ $# -gt 1 ]; do shift; done; ( cd "$1" && find . -type f | sort ) > "$CALLS/context";; image) echo health_state.sh;; esac')
        r = self.run_bash(str(MIN / "pages-image.sh"), str(shell))
        self.assertEqual(r.returncode, 2, r.stderr)
        self.assertIn("no touched.list", r.stderr)
        self.assertFalse((self.dir / "context").exists())
        (shell / "touched.list").write_text("")
        r = self.run_bash(str(MIN / "pages-image.sh"), str(shell))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.dir / "context").read_text().split(), ["./Containerfile.pages", "./chromium.sh",
                         "./shell/LICENSE", "./shell/chrome-headless-shell", "./shell/touched.list"])

    def fetch(self, script, **commands):
        stubs(self.dir, sha256sum="cat > /dev/null", **commands)
        store = self.dir / "store"
        for f, text in {"cr/src/tools/clang/scripts/x": "", "tmp/x": ""}.items():
            (store / f).parent.mkdir(parents=True, exist_ok=True)
            (store / f).write_text(text)
        return store, self.run_bash(str(MIN / "build" / script), str(store))

    def test_a_cmake_that_was_half_unpacked_is_not_taken_for_a_whole_one(self):
        # tar writes the program and then fails, as when the disk fills.
        store, r = self.fetch("fetch-llvm.sh", curl="exit 0",
                              tar='while [ "$1" != -C ]; do shift; done; mkdir -p "$2/bin"; touch "$2/bin/cmake"; chmod +x "$2/bin/cmake"; echo "$2" >> "$CALLS/partial"; exit 2')
        self.assertEqual(len((self.dir / "partial").read_text().splitlines()), 1, r.stderr[-400:])
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertFalse((store / "cmake/bin/cmake").exists(), r.stderr[-400:])

    def test_a_half_copied_emulator_is_not_taken_for_a_whole_one(self):
        store, r = self.fetch("fetch-qemu.sh", curl="exit 0", **{"dpkg-deb": "exit 0"},
                              cp='echo half > "${@: -1}"; chmod +x "${@: -1}"; echo "${@: -1}" >> "$CALLS/partial"; exit 1')
        self.assertEqual(len((self.dir / "partial").read_text().splitlines()), 1, r.stderr[-400:])
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertFalse((store / "qemu/qemu-x86_64").exists(), r.stderr[-400:])

    def test_a_download_that_fails_part_way_leaves_no_file_under_its_name(self):
        build = self.dir / "build"
        build.mkdir()
        shutil.copy(MIN / "build/fetch.sh", build)
        for name in ("llvm", "qemu"):
            (build / f"fetch-{name}.sh").write_text("")
        store = self.dir / "store"
        for f, text in {"cr/src/chrome/build/linux.pgo.txt": "p", "cr/src/third_party/node/update_node_binaries": 'NODE_VERSION="v1"\n',
                        "home/vpython/x": ""}.items():
            (store / f).parent.mkdir(parents=True, exist_ok=True)
            (store / f).write_text(text)
        (store / "tmp").mkdir()
        # Every download writes a part of the file and fails, for the address named in $FAIL.
        stubs(self.dir, git="", gclient="", python3="", tar="", sha256sum="cat > /dev/null",
              curl='o=""; u=""; while [ $# -gt 0 ]; do case "$1" in -o) o="$2"; shift;; http*) u="$1";; esac; shift; done\n'
                   'case "$u" in *SHASUMS*) echo "0  node-v1-linux-arm64.tar.xz"; exit;; esac\n'
                   'case "$u" in *"$FAIL"*) echo half > "$o"; exit 18;; *) echo whole > "$o";; esac')
        for fail, path in (("pgo_profiles", "cr/src/chrome/build/pgo_profiles/p"), ("nodejs.org", "tmp/node-v1-linux-arm64.tar.xz")):
            with self.subTest(path=path):
                (store / path).unlink(missing_ok=True)
                r = self.run_bash("fetch.sh", str(store), cwd=build, FETCH_CLEAN="1", FAIL=fail)
                self.assertNotEqual(r.returncode, 0, r.stderr)
                self.assertFalse((store / path).exists(), "the part that arrived is under the file's name")
                r = self.run_bash("fetch.sh", str(store), cwd=build, FETCH_CLEAN="1", FAIL="no-such-address")
                self.assertEqual((r.returncode, (store / path).read_text()), (0, "whole\n"), r.stderr[-400:])


class WarmUp(unittest.TestCase):
    """touched.sh and functions.sh draw only once the image's entry script says its warm-up ended."""

    def test_the_copy_of_the_browser_out_of_the_image_is_not_logged(self):
        # podman logs a container's stdout, so a tar stream put hundreds of MiB into journald, whose rate limit then
        # dropped the entry script's CHROMIUM_BENCH_READY line.
        source = (MIN / "touched.sh").read_text()
        copies = [line for line in source.splitlines() if "--entrypoint tar" in line]
        self.assertEqual(len(copies), 1)
        self.assertIn("--log-driver=none", copies[0])

    def run_script(self, script, logs, **env):
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            (d / "node/bin").mkdir(parents=True)
            (d / "table").touch()
            # DevTools answers at once; `logs` says when the warm-up ends; the first drawing notes what it found and ends the run.
            stubs(d, sudo='case "$1" in cat) echo 65536;; *) cat > /dev/null;; esac', curl="exit 0", sleep="exit 0", gcc="exit 0",
                  node='[ -e "$CALLS/warm" ] && echo warm >> "$CALLS/drawn" || echo early >> "$CALLS/drawn"; exit 1',
                  podman='case "$*" in *"--entrypoint tar"*) tar -cf - -T /dev/null;; "run -d"*) echo cid;; inspect*) echo 1;;\n'
                         f'logs*) echo "chromium-bench: warming renderer"; {logs};; esac')
            args = ["image", str(d / "out")] if script == "touched.sh" else ["image", str(d / "table"), str(d / "out"), "1"]
            r = subprocess.run(["bash", str(MIN / script), *args], capture_output=True, text=True, timeout=GUARD,
                               env={**os.environ, "CALLS": str(d), "WORK": str(d), "PATH": f"{d}/bin:{os.environ['PATH']}", **env})
            drawn = d / "drawn"
            return r, drawn.read_text().split() if drawn.exists() else []

    def test_nothing_is_drawn_before_the_warm_up_ends(self):
        third = ('echo >> "$CALLS/asked"; if [ "$(wc -l < "$CALLS/asked")" -ge 3 ]; then touch "$CALLS/warm"; '
                 'echo "CHROMIUM_BENCH_READY cdp=x"; fi')
        for script in ("touched.sh", "functions.sh"):
            with self.subTest(script=script):
                r, drawn = self.run_script(script, third)
                self.assertEqual(drawn, ["warm"], r.stderr[-400:])

    def test_an_image_that_never_says_so_fails_the_run(self):
        for script in ("touched.sh", "functions.sh"):
            with self.subTest(script=script):
                r, drawn = self.run_script(script, "true", WARM_TRIES="5")
                self.assertEqual((r.returncode != 0, drawn), (True, []), r.stderr[-400:])
                self.assertIn("BLOCKED", r.stderr)
                self.assertIn("CHROMIUM_BENCH_READY", r.stderr)


class Smaps(unittest.TestCase):
    def test_the_browsers_own_file_under_tmp_is_not_shared_memory(self):
        with tempfile.TemporaryDirectory() as d:
            for name, text in {"cgroup.procs": "", "memory.stat": "", "memory.current": "0", "memory.peak": "0"}.items():
                pathlib.Path(d, name).write_text(text)
            with mock.patch.object(sys, "argv", ["smaps.py", d]), contextlib.redirect_stdout(io.StringIO()):
                kind = runpy.run_path(str(MIN / "smaps.py"))["kind"]
        binary = "/tmp/build/chrome-headless-shell"
        self.assertEqual(kind(binary, "r-xp", binary), "browser text")
        self.assertEqual(kind("/tmp/.org.chromium.Chromium.x (deleted)", "rw-s", binary), "shared memory")
        self.assertEqual(kind("/tmp/other", "rw-s", binary), "shared memory")


class Guest(unittest.TestCase):
    def test_resident_pages_of_a_mapping_without_permissions_are_listed(self):
        """guest.py on files that stand in for /proc: one process, whose ---p mapping has a resident page."""
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)

            def pagemap(page, pfn):
                return b"\0" * (page * 8) + array.array("Q", [1 << 63 | pfn]).tobytes()

            files = {"proc/iomem": "00000000-00000fff : System RAM\n", "proc/kpageflags": "\0" * 8, "proc/meminfo": "",
                     "proc/self/maps": "00005000-00006000 r--s 00000000 00:01 3 /dev/shm/browser-memory-mark\n",
                     "proc/self/pagemap": pagemap(5, 77), "proc/7/cmdline": "browser\0", "proc/7/comm": "browser\n",
                     "proc/7/pagemap": pagemap(1, 42)}
            line = "00001000-00002000 ---p 00000000 00:00 0\n"
            files["proc/7/maps"], files["proc/7/smaps"] = line, line + "Size: 4 kB\nRss: 4 kB\n"
            for name, text in files.items():
                (d / name).parent.mkdir(parents=True, exist_ok=True)
                (d / name).write_bytes(text if isinstance(text, bytes) else text.encode())

            def redirected(path, *args, **kwargs):
                return open(d / str(path).lstrip("/").replace("dev/shm/", ""), *args, **kwargs)

            out = io.StringIO()
            with mock.patch("os.listdir", return_value=["7"]), mock.patch("os.getpid", return_value=8), mock.patch("os.sysconf", return_value=4096), \
                    contextlib.redirect_stdout(out):
                runpy.run_path(str(BENCH / "browser-memory/guest.py"), init_globals={"open": redirected}, run_name="__main__")
        head = json.loads(zlib.decompress(base64.b64decode(out.getvalue())).split(b"\n", 1)[0])
        self.assertEqual(head["procs"][0]["maps"], [["---p", "", 4096, [[42, 1]]]])


@unittest.skipUnless(platform.machine() == "aarch64", "fnrec.c puts arm64 breakpoints in a running program")
class Recorder(unittest.TestCase):
    def test_a_function_that_starts_with_its_own_brk_dies_of_it(self):
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            (d / "p.c").write_text(r'''
#include <stdio.h>
#include <string.h>
__asm__(".text\n.balign 4096\n.globl plain\nplain: ret\n.globl trapping\ntrapping: brk #0\nret\n");
void plain(void), trapping(void);
int main(int c, char **v) {
  if (c > 1 && !strcmp(v[1], "table")) { unsigned long a[2] = {(unsigned long)plain, (unsigned long)trapping}; fwrite(a, 8, 2, stdout); return 0; }
  plain(); puts("ran"); fflush(stdout); trapping(); return 0;
}
''')
            for cmd in (["gcc", "-O1", "-no-pie", "-o", "p", "p.c"],
                        ["gcc", "-O2", "-shared", "-fPIC", "-Wno-unused-result", "-o", "fnrec.so", str(MIN / "build/fnrec.c"), "-ldl"]):
                subprocess.run(cmd, cwd=d, check=True, timeout=GUARD)
            (d / "table").write_bytes(subprocess.run([d / "p", "table"], capture_output=True, check=True, timeout=GUARD).stdout)
            r = subprocess.run([d / "p"], capture_output=True, text=True, timeout=GUARD, preexec_fn=no_core,
                               env={**os.environ, "LD_PRELOAD": str(d / "fnrec.so"), "FNREC": str(d / "table"),
                                    "FNREC_HITS": str(d / "hits"), "FNREC_NAME": "p"})
            self.assertEqual((r.returncode, r.stdout, (d / "hits").read_bytes()), (-signal.SIGTRAP, "ran\n", b"\1\1"), r.stderr)


class GuestBounds(unittest.TestCase):
    def test_memory_given_back_at_the_end_of_the_mapping_is_inside_the_guest(self):
        """The file's mapping is at 0x10000 and 16 pages long; its last 4 pages were given back and are anonymous."""
        maps = ("00010000-0001c000 rw-p 00000000 00:01 7 /memfd:memory-base (deleted)\n"
                "0001c000-00020000 rw-p 00000000 00:00 0\n"
                "00030000-00031000 r-xp 00000000 08:01 9 /usr/bin/firecracker\n")
        script = f"import {{ guestBounds }} from '{MIN}/maps.mjs'; console.log(JSON.stringify(guestBounds(process.argv[1], 65536)))"
        r = subprocess.run(["node", "--input-type=module", "-e", script, maps], capture_output=True, text=True, timeout=GUARD)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(json.loads(r.stdout), [{"a": 0x10000, "z": 0x1c000}, {"a": 0x1c000, "z": 0x20000}])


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
            own, present, _ = probe.own_pages(os.getpid(), f.name)
            self.assertEqual(sorted(off // page for off in own), [1, 4, 7])
            self.assertGreaterEqual(present, 4)
            self.assertEqual(probe.page_at(os.getpid(), f.name, 4 * page), b"w" * page)


    def probe(self):
        spec = importlib.util.spec_from_file_location("probe", BENCH / "browser-memory/probe.py")
        probe = importlib.util.module_from_spec(spec)
        with mock.patch("os.uname", return_value=types.SimpleNamespace(machine="aarch64")):
            spec.loader.exec_module(probe)
        return probe

    def test_present_and_swapped_pages_are_counted_apart(self):
        probe = self.probe()
        with tempfile.TemporaryDirectory() as d:
            d = pathlib.Path(d)
            # a page still the file's, an anonymous one, one in swap, and none
            (d / "pagemap").write_bytes(array.array("Q", [1 << 63 | 1 << 61, 1 << 63, 1 << 62, 0]).tobytes())
            (d / "mem").write_bytes(b"w" * probe.PAGE * 4)
            (d / "image").write_bytes(b"s" * probe.PAGE * 4)
            probe.open = lambda path, *a: open(d / os.path.basename(path), *a)
            probe.regions_of = lambda fc, image: [(0, probe.PAGE * 4, 0)]
            own, present, swapped = (*probe.own_pages(1, "/x/image"), None)[:3]
        self.assertEqual((sorted(own), present, swapped), ([probe.PAGE, probe.PAGE * 2], 2, 1))

    def test_a_page_without_flags_is_not_called_free(self):
        probe = self.probe()
        self.assertEqual(probe.kernel_name(probe.KPF["BUDDY"]), "free again")
        self.assertNotEqual(probe.kernel_name(0), "free again")


class Tracer(unittest.TestCase):
    def test_the_tracer_is_stopped_when_the_clone_cannot_be_started(self):
        spec = importlib.util.spec_from_file_location("probe", BENCH / "browser-memory/probe.py")
        probe = importlib.util.module_from_spec(spec)
        with mock.patch("os.uname", return_value=types.SimpleNamespace(machine="aarch64")):
            spec.loader.exec_module(probe)
        writers = mock.Mock()
        writers.tracer.poll.return_value = None
        with tempfile.TemporaryDirectory() as d, mock.patch.object(probe, "Writers", return_value=writers), \
                mock.patch.object(sys, "argv", ["probe.py", "--fcvm", f"{d}/no-fcvm", "--tag", "t", "--out", d, "--writers"]):
            with self.assertRaises(FileNotFoundError):
                probe.main()
        writers.stop.assert_called_once_with()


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
