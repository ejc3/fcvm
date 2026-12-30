#!/usr/bin/env python3
"""A tree-wide guard: no harness under bench/ or fleet/ builds fcvm's state directory from a data root.

The benchmark harnesses read VM state files. Three times a change to where or how fcvm keeps
that state broke them, because each joined `state` to a data root of its own. They now ask the
binary they run (`fcvm paths --json`, src/commands/paths.rs) and read inside the directory it
names. This scans every tracked text file under bench/ and fleet/ for a line that joins `state`
to a directory.

It runs in the actionlint job, which runs on every pull request that runs CI (the step
"Tree-wide guards"). As a Rust test in the VM jobs it did not run for a change to bench/ alone,
and #3188 broke it on main. Run it locally with
`cd bench/chromium && python3 -m unittest -v tree_guard_state`.
"""
import os
import re
import subprocess
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))

JOIN = re.compile("|".join(f"(?:{p})" for p in (
    # os.path.join(data_root, "state")
    r"""join\([^()]*,\s*["']state["']\s*\)""",
    # data_dir.join("state")
    r"""\.join\(\s*"state"\s*\)""",
    # Path(data_root) / "state"
    r"""/\s*["']state["']""",
    # data + "/state"
    r"""\+\s*["']/state["']""",
    # $DATA_ROOT/state, ${DATA_ROOT}/state, "$data/state", {data_root}/state,
    # $(dirname "$x")/state, /mnt/fcvm-btrfs/state
    r"""(?:\$\{?[A-Za-z_][A-Za-z0-9_]*\}?|\{[A-Za-z_][A-Za-z0-9_.]*\}|fcvm-btrfs|\))["']?/state(?:[/"'\s):}\]]|$)""",
)))

# Lines that may keep a join: (file, exact stripped text). An entry whose line is gone fails.
ALLOWED = {
    # A private store in the piece's own work directory, opened through fcvm's StateManager; it is
    # not fcvm's data root and the layout inside is the library's.
    ("bench/start-rate/pieces/src/pieces.rs", 'let dir = args.work_dir.join("state");'),
}

# Recorded artifacts (captured pages, copies of harnesses as they ran), which are never run, and
# vendored third-party code.
SKIPPED = ("bench/chromium/results/", "bench/chromium/corpus-live/", "bench/chromium/report/evidence/",
           "fleet/web/public/")

# Harness files the scan must reach, so a listing that finds nothing cannot pass.
MUST_SCAN = {
    "bench/chromium/reqbench.py", "bench/chromium/reqbench.sh", "bench/chromium/reqscale.py",
    "bench/chromium/corpus_mem.py", "bench/chromium/bench.sh", "bench/chromium/faultbench.py",
    "bench/restore-matrix.py",
}


def is_fixture(name):
    """A fixture that stands in for fcvm lays out its store itself and never reads a real one. This
    file holds the patterns' examples."""
    base = os.path.basename(name)
    return base.startswith("test_") or base in ("state_fixture.py", os.path.basename(__file__))


def scan():
    """([(file, line number, stripped text)] of every join, the set of files read)."""
    listed = subprocess.run(["git", "-C", ROOT, "ls-files", "-z", "--", "bench", "fleet"],
                            check=True, capture_output=True).stdout.decode().split("\0")
    found, read = [], set()
    for name in listed:
        path = os.path.join(ROOT, name)
        if not name or name.startswith(SKIPPED) or is_fixture(name) or os.path.islink(path) or not os.path.isfile(path):
            continue
        try:
            with open(path, encoding="utf-8") as f:
                text = f.read()
        except UnicodeDecodeError:
            continue  # an image or an archive is not code
        found += [(name, n, line.strip()) for n, line in enumerate(text.split("\n"), 1) if JOIN.search(line)]
        read.add(name)
    return found, read


class NoHarnessJoinsStateToADataRoot(unittest.TestCase):
    def test_no_harness_joins_state_to_a_data_root(self):
        found, read = scan()
        self.assertEqual(MUST_SCAN - read, set(), f"the scan read {len(read)} files and not these")
        unexpected = [f"{name}:{n}: {text}" for name, n, text in found if (name, text) not in ALLOWED]
        self.assertEqual(unexpected, [], "these lines build fcvm's state directory from a data root; ask the "
                         "binary instead (`fcvm paths --json`, reqbench.fcvm_paths in Python, jq on its output in shell)")
        self.assertEqual(ALLOWED - {(name, text) for name, _, text in found}, set(), "stale allow-list entries")

    def test_the_patterns_match_joins_and_nothing_else(self):
        for joined in (
            'args.state_dir = os.path.join(args.data_root, "state")',
            "state_dir=os.path.join(opts.data_root, 'state'), out_dir=log_dir,",
            'self.state_dir = self.data_root / "state"',
            'let dir = data_dir.join("state");',
            "STATE_DIR=/mnt/fcvm-btrfs/state",
            'STATE_DIR = Path("/mnt/fcvm-btrfs/state")',
            '--state-dir "$data/state" --vm-dir "$data/vm-disks"',
            'ls "$DATA_ROOT/state/vms"',
            "rm -rf ${DATA_ROOT}/state",
            'path = f"{data_root}/state"',
            'STATE_DIR="$(dirname "$x")/state"',
            'args = ["--state-dir", data + "/state", "--vm-dir", data + "/vm-disks"]',
        ):
            self.assertRegex(joined, JOIN)
        for other in (
            '--state-file "$R/state.json"',
            "fleet coord --state-file $OUT/state.json",
            'self.assertEqual(stat.state, "R")',
            'if state.get("pid") == pid:',
            "args.state_dir = fcvm_state_dir(args.fcvm)",
            """STATE_DIR=$(jq -er '.state_dir' <<<"$paths")""",
            "--exclude=./vm-disks --exclude=./statefile",
            'args = ["--state-dir", paths["state_dir"], "--vm-dir", data + "/vm-disks"]',
            'url = base + "/state/summary"',
        ):
            self.assertNotRegex(other, JOIN)


if __name__ == "__main__":
    unittest.main()
