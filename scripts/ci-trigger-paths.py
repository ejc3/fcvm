#!/usr/bin/env python3
"""A path-gated CI job runs for a change to any file its tests read.

The `changes` job (scripts/ci-pr-scope.sh) decides from a pull request's changed files
which of the jobs gated on its `bench`, `fleet`, `web` and `docs` outputs run. A test that reads a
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
    ci-trigger-paths.py check --job JOB --output bench|fleet|web|docs
"""
import argparse
import importlib.util
import os
import pwd
from pathlib import Path
import re
import select
import shutil
import subprocess
import sys
import tempfile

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


# How long strace may keep waiting for traced processes after the wrapper is gone without a
# status. An event wait with one generous guard, not a poll.
STRACE_EXIT_GUARD = 60


def attempt(command):
    """One traced run of `command`: its exit status, the tracked files it read, and whether
    strace died on an error of its own with the command running (so no status exists)."""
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
        # under a wrapper that writes strace's pid, its own pid and then the command's exit
        # status to a FIFO; on the status, strace is stopped. Under --seccomp-bpf a process
        # still running then does not run again, so a traced step must not leave a process
        # that a later step uses.
        #
        # The command's status is the step's status. strace can die first on an error of its
        # own (PTRACE_LISTEN failing with EIO on a group-stopped tracee that is being killed
        # ended a step whose tests had passed), so the wrapper's status is waited for while
        # the wrapper lives and strace's exit code is used only when no status ever arrives.
        fifo = Path(tmp) / 'status'
        os.mkfifo(fifo)
        # Held open for reading and writing from before the command starts: the wrapper's
        # writes land in this one pipe and a read never sees end of file between them.
        fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
        wrapper = ['sh', '-c', 'echo "$PPID" > "$0"; echo "$$" > "$0"; ("$@"); rc=$?; echo "$rc" > "$0"; exit "$rc"', str(fifo)]
        tracer = subprocess.Popen([*strace, '--', *wrapper, *command])
        tracer_fd = os.pidfd_open(tracer.pid)
        wrapper_fd = None
        pending = b''
        lines = []

        def drain():
            nonlocal pending
            while True:
                try:
                    data = os.read(fd, 4096)
                except BlockingIOError:
                    break
                pending += data
            *whole, pending = pending.split(b'\n')
            lines.extend(x.decode().strip() for x in whole)

        # Every wait is on an event: the pipe, the tracer's exit or the wrapper's exit.
        tracer_done = False
        while True:
            drain()
            if wrapper_fd is None and len(lines) >= 2 and lines[1].isdigit():
                try:
                    wrapper_fd = os.pidfd_open(int(lines[1]))
                except ProcessLookupError:
                    # Gone already: whatever it reported is in the pipe.
                    drain()
                    break
            if len(lines) >= 3 or (tracer_done and wrapper_fd is None):
                break
            watched = [fd] + ([] if tracer_done else [tracer_fd]) + ([] if wrapper_fd is None else [wrapper_fd])
            ready = select.select(watched, [], [])[0]
            if wrapper_fd is not None and wrapper_fd in ready:
                drain()
                break
            tracer_done = tracer_done or tracer_fd in ready
        status = {'strace': lines[0] if lines else '', 'rc': lines[2] if len(lines) > 2 else ''}
        stopped = False
        if tracer.poll() is None and status['rc'].isdigit():
            # The command is done: end strace and what it still holds. Without a status strace
            # is left to exit by itself, so that its own exit code is the one read.
            pid = status['strace']
            if pid.isdigit():
                kill = ['kill', '-TERM', pid]
                subprocess.run(['sudo', '-n', *kill] if as_root else kill, capture_output=True)
                stopped = True
        waited_out = False
        if tracer.poll() is None and not status['rc'].isdigit():
            # The wrapper is gone and reported no status, and strace -f waits for every
            # process it still traces, which can be one that never exits. Wait for strace's
            # exit for a bounded time, then kill it; EXITKILL takes its tracees with it.
            if not select.select([tracer_fd], [], [], STRACE_EXIT_GUARD)[0]:
                waited_out = True
                # The wrapper's first line is strace's pid, which is always there when the
                # wrapper was watched; without it, end the tracer itself (under sudo, its child).
                pid = status['strace'] if status['strace'].isdigit() else ''
                print(f'ci-trigger-paths: WARNING: the command reported no status and strace (pid {pid or tracer.pid}) '
                      f'was still waiting for its traced processes after {STRACE_EXIT_GUARD} s; '
                      f'killing it and them, and failing the step', file=sys.stderr)
                kill = ['kill', '-KILL', pid] if pid else ['pkill', '-KILL', '-P', str(tracer.pid)]
                subprocess.run(['sudo', '-n', *kill] if as_root else kill, capture_output=True)
                if not as_root and not pid:
                    tracer.kill()
                if not select.select([tracer_fd], [], [], STRACE_EXIT_GUARD)[0]:
                    sys.exit(f'record: strace (pid {pid or tracer.pid}) is still running {STRACE_EXIT_GUARD} s after SIGKILL')
        tracer.wait()
        for opened_fd in (fd, tracer_fd, wrapper_fd):
            if opened_fd is not None and opened_fd >= 0:
                os.close(opened_fd)
        code = exit_code(status['rc'], tracer.returncode)
        # strace's own failure (PTRACE_LISTEN returning EIO on a group-stopped tracee that is
        # being killed, #2380) exits 1 after the wrapper started, and takes the command with
        # it: strace sets PTRACE_O_EXITKILL, and under --seccomp-bpf what survives could not
        # open the status FIFO anyway. A command killed by something else ends strace with
        # 128 plus the signal, so exit 1 with no status is strace's own.
        tracer_died = len(lines) >= 2 and not status['rc'].isdigit() and tracer.returncode == 1
        # strace exits with the command's status, so a nonzero exit equal to it is no tracer error.
        if tracer.returncode and not stopped and not waited_out and not tracer_died and str(tracer.returncode) != status['rc']:
            kept = (f"the step keeps the command's own status ({code})" if status['rc'].isdigit()
                    else f'no status was reported, so the step fails with {code}')
            print(f'ci-trigger-paths: WARNING: strace exited {tracer.returncode} before the command ended; '
                  f'{kept}, and its recorded reads may be incomplete', file=sys.stderr)
        if not trace.exists():
            sys.exit(f'record: strace wrote no trace for {command}')
        return code, opened(trace, tracked()), tracer_died


ATTEMPTS = 3


def record(job, command):
    """Runs `command` under strace and records the tracked files it read; returns the
    command's own exit status.

    A strace that dies on an error of its own ends the command with it, so the step has no
    status of its own to return. The command is then run again, up to ATTEMPTS runs, as a
    rerun of the job would do. A step the recorder runs must therefore be safe to run
    again, which a CI rerun already requires. A tracer that cannot trace at all (strace
    missing, no pid reported, no trace file) fails at once, as does a tracer that keeps
    dying: the recorder does not report a read set it did not see.
    """
    if not command:
        sys.exit('record: no command given')
    if shutil.which('strace') is None:
        sys.exit('record: strace is not installed, so this job cannot show what its tests read')
    found = set()
    for run in range(1, ATTEMPTS + 1):
        code, reads, tracer_died = attempt(command)
        found |= reads
        if not tracer_died:
            break
        print(f'ci-trigger-paths: strace died before the command reported a status '
              f'(run {run} of {ATTEMPTS})', file=sys.stderr)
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
    c.add_argument('--output', required=True, choices=('bench', 'fleet', 'web', 'docs'))
    args = parser.parse_args()
    if args.cmd == 'record':
        command = args.command[1:] if args.command[:1] == ['--'] else args.command
        return record(args.job, command)
    return check(args.job, args.output)


if __name__ == '__main__':
    sys.exit(main())
