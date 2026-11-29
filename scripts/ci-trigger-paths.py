#!/usr/bin/env python3
"""A path-gated CI job runs for a change to any file its tests read.

The `changes` job (scripts/ci-pr-scope.sh) decides from a pull request's changed files
which of the jobs gated on its `bench`, `fleet` and `web` outputs run. A test that reads a
file the script does not route to its job passes on every pull request that does run the
job, and a pull request changing only that file merges with the job skipped and leaves the
default branch failing in it: a pull request that moved the host kernel in rootfs-config.toml
ran without fleet-renderer and left the default branch failing there.

Each of those jobs runs its test commands through `record`, which runs the command under
strace and keeps every tracked file the command or any program it starts opened. Its last
step is `check`, which asks scripts/ci-pr-scope.sh, through the fake `gh` of
scripts/test-ci-stack-scope.py, whether a pull request that changed only that file sets the
job's output, and fails naming each file that does not. A push runs every job, so a new read
is caught on the pull request that adds it, or on the next push to the default branch.

What it covers: files opened (open, openat, openat2) by the traced commands and their
children. A test that only stats a path or lists a directory is not seen. Steps that are
actions (`uses:`) are not traced.

    ci-trigger-paths.py record --job JOB -- COMMAND...
    ci-trigger-paths.py check --job JOB --output bench|fleet|web
"""
import argparse
import importlib.util
import os
import pwd
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parent.parent
OPENED = re.compile(r'= \d+<(/[^>]*)>')


def reads_file(job):
    base = os.environ.get('CI_TRIGGER_READS') or os.environ.get('RUNNER_TEMP') or tempfile.gettempdir()
    return Path(base) / f'ci-trigger-reads-{job}.txt'


def tracked():
    out = subprocess.run(['git', '-C', str(ROOT), 'ls-files', '-z'], check=True, capture_output=True).stdout
    return {p.decode() for p in out.split(b'\0') if p}


PYC = re.compile(r'^(?P<dir>(?:.*/)?)__pycache__/(?P<name>[^/.]+)\.[^/]+\.pyc$')


def opened(trace, files):
    """The tracked repository paths that the strace log `trace` shows opened.

    Python imports a module from its cached bytecode when one is current, so an open of
    `d/__pycache__/m.cpython-312.pyc` is a read of `d/m.py`."""
    root = str(ROOT.resolve()) + os.sep
    found = set()
    for line in trace.read_text(errors='replace').splitlines():
        for path in OPENED.findall(line):
            if not path.startswith(root):
                continue
            rel = path[len(root):]
            cached = PYC.match(rel)
            if cached:
                rel = f"{cached['dir']}{cached['name']}.py"
            if rel in files:
                found.add(rel)
    return found


def exit_code(reported, tracer_code):
    """The step's exit status: what the wrapper reported, else strace's own, and never 0
    for a command whose status is unknown."""
    if reported.isdigit():
        return int(reported)
    if tracer_code is None or tracer_code == 0:
        return 1
    return tracer_code if tracer_code > 0 else 128 - tracer_code


def record(job, command):
    if not command:
        sys.exit('record: no command given')
    if shutil.which('strace') is None:
        sys.exit('record: strace is not installed, so this job cannot show what its tests read')
    with tempfile.TemporaryDirectory(prefix='ci-trigger-') as tmp:
        trace = Path(tmp) / 'trace'
        # --seccomp-bpf stops the tracee only on the traced calls. Plain ptrace stops it on
        # every call, which took fleet-minecraft's release build past its 30-minute limit
        # (3.6 minutes untraced) and the bench suite past an hour (9.7 minutes). One bench
        # module: 16.1 s untraced, 22.7 s plain, 18.0 s with the filter, the same files read.
        # -I1: with -o FILE and a command strace blocks SIGTERM, which is how it is stopped.
        strace = ['strace', '-f', '--seccomp-bpf', '-I1', '-qq', '-y', '-e', 'trace=open,openat,openat2',
                  '-e', 'status=successful', '-o', str(trace)]
        # A traced setuid program (sudo, which several of these tests run) does not gain
        # its privileges under ptrace. strace run as root with -u runs the command as this
        # user and lets setuid programs work, so use that when sudo needs no password.
        as_root = os.geteuid() != 0 and subprocess.run(['sudo', '-n', 'true'], capture_output=True).returncode == 0
        if as_root:
            user = pwd.getpwuid(os.geteuid()).pw_name
            # sudo may refuse to keep the environment (GitHub's runners do), so hand it over
            # as env arguments.
            environment = [f'{k}={v}' for k, v in os.environ.items() if '=' not in k]
            strace = ['sudo', '-n', 'env', *environment, *strace, '-u', user]
        # strace -f returns when the last traced process exits, and a test can leave one
        # running: rootless podman's pause process (catatonit) kept fleet-minecraft's step
        # waiting until the job's timeout after every test had passed. The command runs
        # under a wrapper that writes strace's pid and then the command's exit status to a
        # FIFO; on the status, strace is stopped. Under --seccomp-bpf a process still
        # running then does not run again, so a traced step must not leave a process that a
        # later step uses.
        fifo = Path(tmp) / 'status'
        os.mkfifo(fifo)
        # Held open for reading and writing from before the command starts: the wrapper's
        # two writes land in this one pipe and a read never sees end of file between them.
        # Opening it once per line let a read pair with a writer and return nothing, and
        # `record -- false` then exited 0 (20 of 150 runs).
        reader = os.fdopen(os.open(fifo, os.O_RDWR), 'r')
        wrapper = ['sh', '-c', 'echo "$PPID" > "$0"; "$@"; rc=$?; echo "$rc" > "$0"; exit "$rc"', str(fifo)]
        tracer = subprocess.Popen([*strace, '--', *wrapper, *command])
        status = {}

        def listen():
            status['strace'] = reader.readline().strip()
            status['rc'] = reader.readline().strip()
            done.set()

        def reap():
            tracer.wait()
            done.set()

        done = threading.Event()
        listener = threading.Thread(target=listen, daemon=True)
        listener.start()
        threading.Thread(target=reap, daemon=True).start()
        done.wait()
        if tracer.poll() is None and status.get('rc', '').isdigit():
            pid = status.get('strace', '')
            kill = ['kill', '-TERM', pid]
            subprocess.run(['sudo', '-n', *kill] if as_root else kill, capture_output=True)
        tracer.wait()
        # strace can exit before the listener has stored a status the wrapper wrote. Two
        # empty lines after whatever is in the pipe let the listener finish in every case.
        os.write(reader.fileno(), b'\n\n')
        listener.join()
        code = exit_code(status.get('rc', ''), tracer.returncode)
        if not trace.exists():
            sys.exit(f'record: strace wrote no trace for {command}')
        found = opened(trace, tracked())
    out = reads_file(job)
    previous = set(out.read_text().split('\n')) - {''} if out.exists() else set()
    out.write_text('\n'.join(sorted(previous | found)) + '\n')
    print(f'ci-trigger-paths: {len(found)} tracked files read by {" ".join(command)}', file=sys.stderr)
    return code


def scope_of(paths, output):
    """For each path, the `output` flag of a pull request that changed only that path."""
    spec = importlib.util.spec_from_file_location('ci_stack_scope', ROOT / 'scripts/test-ci-stack-scope.py')
    harness = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(harness)
    scope = harness.PrScope('flags')
    result = {}
    for path in paths:
        outputs, _, _ = scope.scope({f'repos/{harness.REPO}/pulls/12/files': harness.files(path)})
        result[path] = outputs.get(output)
    return result


def check(job, output):
    path = reads_file(job)
    if not path.exists():
        sys.exit(f'check: {path} does not exist: no step of {job} ran its tests through `record`')
    reads = set(path.read_text().split('\n')) - {''}
    if not reads:
        sys.exit(f'check: {path} lists no tracked file: the traced steps read nothing from the repository')
    flags = scope_of(sorted(reads), output)
    missed = sorted(p for p, flag in flags.items() if flag != 'true')
    for p in missed:
        print(f'not routed: a pull request changing only {p} gets {output}={flags[p]}, '
              f'so {job} would not run for it', file=sys.stderr)
    if missed:
        print(f'{len(missed)} of {len(reads)} files {job} read do not run it when they change. '
              f'Route them in scripts/ci-pr-scope.sh.', file=sys.stderr)
        return 1
    print(f'ci-trigger-paths: all {len(reads)} tracked files {job} read run it when they change')
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    sub = parser.add_subparsers(dest='cmd', required=True)
    r = sub.add_parser('record')
    r.add_argument('--job', required=True)
    r.add_argument('command', nargs=argparse.REMAINDER)
    c = sub.add_parser('check')
    c.add_argument('--job', required=True)
    c.add_argument('--output', required=True, choices=('bench', 'fleet', 'web'))
    args = parser.parse_args()
    if args.cmd == 'record':
        command = args.command[1:] if args.command[:1] == ['--'] else args.command
        return record(args.job, command)
    return check(args.job, args.output)


if __name__ == '__main__':
    sys.exit(main())
