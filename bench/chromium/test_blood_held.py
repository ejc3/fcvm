"""bench/blood-browser's held memory, against an fcvm that only writes down what it was asked."""

import json
import os
import pathlib
import re
import subprocess
import tempfile
import unittest

BENCH = pathlib.Path(__file__).resolve().parents[1] / "blood-browser"
RUN = (BENCH / "run.sh").read_text()
FCVM = """#!/bin/sh
echo "$*" >> "$CALLS"
case "$*" in
  paths*) echo "{\\"data_dir\\":\\"$DATA\\"}";;
  "snapshot hold"*) [ -z "$MADE" ] || echo made > "$DATA/snapshots/$3/memory.bin.prefault"; echo '{"memory_base":"/proc/1/fd/3"}'; exec sleep 60;;
  "netpool stats"*) echo '{"grants":0,"misses":0,"ready":1}';;
esac
"""


def function(name):
    return re.search(rf"^{name}\(\) \{{.*?^\}}", RUN, re.M | re.S).group(0)


class Held(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = pathlib.Path(tmp.name)
        self.fcvm = self.dir / "fcvm"
        self.fcvm.write_text(FCVM)
        self.fcvm.chmod(0o755)
        self.calls = self.dir / "calls"
        self.calls.touch()
        self.env = {k: v for k, v in os.environ.items() if k != "SNAPSHOTS"}
        self.env.update(CALLS=str(self.calls), DATA=str(self.dir / "data"), FCVM=str(self.fcvm), WORK=str(self.dir))

    def held(self, **env):
        old = self.dir / "data/snapshots/bb-shell-8-4k-tun/memory.bin.prefault"
        old.parent.mkdir(parents=True)
        old.touch()
        (self.dir / "log").mkdir()
        script = f'set -euo pipefail; serves=()\n{function("hold")}\nhold shell 8 4k tun; echo "$base"; kill "$pid"'
        ran = subprocess.run(["bash", "-c", script], env={**self.env, **env}, capture_output=True, text=True, timeout=60)
        self.assertEqual(ran.stdout.strip(), "/proc/1/fd/3", ran.stderr)
        return old

    def test_the_old_list_is_removed_from_the_store_fcvm_uses(self):
        self.assertFalse(self.held().exists())

    def test_a_list_that_the_hold_makes_is_removed_before_the_recording(self):
        self.assertFalse(self.held(MADE="1").exists())

    def test_what_the_last_server_said_is_removed_before_the_next_starts(self):
        for name, said in (("hold", '"$l.out"'), ("serve", '"$l"')):
            before = function(name).split("setsid", 1)[0]
            self.assertRegex(before, rf"rm -f [^\n;]*{re.escape(said)}", name)

    def test_a_list_that_names_no_page_starts_no_vm(self):
        arm = {"name": "held", "kind": "vm", "engine": "shell", "stack": "tun", "base": "/proc/1/fd/3", "tag": "t"}
        for name, code in (("tests/lab/score.mjs", "export const visual = 0;"), ("bench/browsers.mjs", "export const flags = [], pngOK = 0;")):
            path = self.dir / "repo" / name
            path.parent.mkdir(parents=True)
            path.write_text(code)
        arms = self.dir / "arms.json"
        arms.write_text(json.dumps({"arms": [arm], "fcvm": str(self.fcvm), "blood": "", "repo": str(self.dir / "repo"), "shell": "",
                                    "ca": "/dev/null", "sites": ["https://example.com/"], "first_port": 1, "lab_port": 1}))
        ran = subprocess.run(["node", str(BENCH / "bench.mjs"), "--suite", "sites", "--arms", str(arms), "--out",
                              str(self.dir)], env={**self.env, "LIST": "nosuch"}, capture_output=True, text=True, timeout=60)
        self.assertIn("no page has a name in LIST=nosuch", ran.stderr)
        self.assertNotIn("snapshot run", self.calls.read_text())


if __name__ == "__main__":
    unittest.main()
