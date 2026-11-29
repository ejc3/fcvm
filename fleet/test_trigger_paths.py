#!/usr/bin/env python3
"""The fleet-renderer job runs for a change to any file its Python tests read.

The job is gated on the `fleet` output of scripts/ci-pr-scope.sh. Its tests read far more
than fleet/: they hash the sources the images are built from, read the kernel tables in
rootfs-config.toml, the recorded renders campaign under bench/chromium/results and the
workflows. A pull request that changed rootfs-config.toml alone ran every other job and
not this one, merged, and left the default branch failing here
(test_the_flavor_runs_the_recorded_campaigns_configuration: the host kernel table had moved
to a version the recorded campaign did not run).

This test finds the job's `python3 -B fleet/...py` steps in ci.yml, runs each test file
under an audit hook that records the files it opens and the directories it lists, and
asks scripts/ci-pr-scope.sh, for every tracked file outside fleet/ among them, whether a
pull request that changed only that file gets fleet=true.

What it covers is what those Python processes open themselves. A file read only by a
program a test starts is not seen. A traced test that fails still ran its other cases; the
job's own step for that test is what fails the job.
"""
import importlib.util
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
CI = ROOT / '.github/workflows/ci.yml'

TRACER = r'''
import os, runpy, sys
root, test, out = os.path.realpath(sys.argv[1]), sys.argv[2], sys.argv[3]
seen = set()
def hook(event, args):
    if event not in ("open", "os.listdir", "os.scandir") or not args:
        return
    path = args[0]
    if isinstance(path, bytes):
        path = os.fsdecode(path)
    if path is None or isinstance(path, int):
        return
    try:
        path = os.path.realpath(os.fspath(path))
    except (TypeError, ValueError, OSError):
        return
    if path.startswith(root + os.sep):
        seen.add(path[len(root) + 1:])
sys.addaudithook(hook)
sys.argv = [test]
code = 0
try:
    runpy.run_path(test, run_name="__main__")
except SystemExit as exit:
    code = exit.code
finally:
    with open(out, "w") as f:
        f.write("\n".join(sorted(seen)) + "\n")
sys.exit(code if isinstance(code, int) else (1 if code else 0))
'''


def scope_harness():
    spec = importlib.util.spec_from_file_location('ci_stack_scope', ROOT / 'scripts/test-ci-stack-scope.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def job_tests():
    """The test files the fleet-renderer job runs with `python3 -B`, from ci.yml."""
    text = CI.read_text()
    start = text.index('\n  fleet-renderer:\n')
    end = re.search(r'\n  [a-z][a-z0-9-]*:\n', text[start + 1:])
    job = text[start:start + 1 + end.start()] if end else text[start:]
    me = Path(__file__).resolve().relative_to(ROOT).as_posix()
    return [t for t in re.findall(r'python3 -B (fleet/\S+\.py)', job) if t != me]


def reads(test, tmp):
    """The repository-relative paths `test` opened or listed, run from the repository root."""
    out = Path(tmp) / (test.replace('/', '_') + '.reads')
    subprocess.run([sys.executable, '-B', '-c', TRACER, str(ROOT), test, str(out)],
                   cwd=ROOT, capture_output=True, text=True, timeout=1200)
    return set(out.read_text().split('\n')) - {''} if out.exists() else None


class FleetRendererTriggerPaths(unittest.TestCase):
    def test_every_file_the_jobs_tests_read_runs_the_job(self):
        tests = job_tests()
        self.assertGreaterEqual(len(tests), 6, tests)
        me = Path(__file__).resolve().relative_to(ROOT).as_posix()
        self.assertIn(f'python3 -B {me}', CI.read_text(), 'the job does not run this test')
        self.maxDiff = None
        tracked = set(subprocess.run(['git', '-C', str(ROOT), 'ls-files'], check=True,
                                     capture_output=True, text=True).stdout.split('\n'))
        read_by = {}
        with tempfile.TemporaryDirectory(prefix='fleet-reads-') as tmp:
            for test in tests:
                seen = reads(test, tmp)
                self.assertIsNotNone(seen, f'{test} left no record of what it read')
                self.assertIn(test, seen, f'{test}: the record does not hold the test file itself')
                for path in seen & tracked:
                    if not path.startswith('fleet/'):
                        read_by.setdefault(path, test)
        self.assertTrue(read_by, 'no test read a tracked file outside fleet/')
        harness = scope_harness()
        scope = harness.PrScope('flags')
        missed = []
        for path in sorted(read_by):
            outputs, _, _ = scope.scope({f'repos/{harness.REPO}/pulls/12/files': harness.files(path)})
            if outputs.get('fleet') != 'true':
                missed.append(f'{path} (read by {read_by[path]})')
        self.assertEqual(missed, [], f'{len(missed)} of {len(read_by)} files the fleet-renderer '
                         "job's tests read do not run the job when they change")


if __name__ == '__main__':
    unittest.main(verbosity=2)
