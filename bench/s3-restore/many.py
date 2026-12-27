#!/usr/bin/env python3
"""Fetch a packed snapshot once, then start many VMs on the one copy of its memory.

many.py --fcvm PATH --from FILE --tag TAG [--vms N] [--at-once C] [-- RUN ARGS]

One line of JSON: hold_ms from the start of the fetch until all of the memory is here; then for
the N VMs, started C at a time and all kept running, the time from each one's `fcvm snapshot run`
until its first article, and how many a second got there. shared_mib is what the host's memory
use grew by per VM.
"""

import argparse
import contextlib
import json
import multiprocessing
import os
import pathlib
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from measure import ARTICLES, free_ports, get, until  # noqa: E402

ENVIRONMENT = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}


def used_mib():
    fields = dict(line.split(":") for line in open("/proc/meminfo"))
    return (int(fields["MemTotal"].split()[0]) - int(fields["MemAvailable"].split()[0])) / 1024


def start(job):
    at, port, command, logs = job
    title = ARTICLES[at % len(ARTICLES)]
    log = open(f"{logs}/many-{at}.log", "w")
    command = [*command, "--name", f"many-{os.getppid()}-{at}", "--publish", f"127.0.0.1:{port}:8080"]
    begin = time.monotonic()
    vm = subprocess.Popen(command, stdout=log, stderr=log, stdin=subprocess.DEVNULL, env=ENVIRONMENT)
    url = f"http://127.0.0.1:{port}/wiki/{title.replace(' ', '_')}"
    try:
        page = until(begin + 60, lambda: get(url, 60))
        ok = title.encode() in page
    except OSError:
        ok = False
    return vm.pid, ok, begin, time.monotonic()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fcvm", required=True)
    parser.add_argument("--from", dest="source", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--connections", type=int, default=64)
    parser.add_argument("--vms", type=int, default=16)
    parser.add_argument("--at-once", type=int, default=4)
    parser.add_argument("--logs", default="/tmp")
    parser.add_argument("run", nargs="*")
    args = parser.parse_args()
    begin = time.monotonic()
    fetch = ["--from", args.source, "--fetch-connections", str(args.connections)]
    hold = subprocess.Popen(
        [args.fcvm, "snapshot", "hold", *fetch],
        stdout=subprocess.PIPE, stderr=open(f"{args.logs}/hold.log", "w"), text=True, env=ENVIRONMENT,
    )
    pids = []
    try:
        base = json.loads(hold.stdout.readline())["memory_base"]
        held = time.monotonic()
        # The rest of the disks, so that the starts are measured without the fetch.
        until_disks(f"{args.logs}/hold.log")
        before = used_mib()
        command = [args.fcvm, "snapshot", "run", "--snapshot", args.tag, "--memory-base", base, *args.run]
        jobs = [(at, port, command, args.logs) for at, port in enumerate(free_ports(args.vms))]
        with multiprocessing.Pool(args.at_once) as pool:
            done = pool.map(start, jobs, chunksize=1)
        after = used_mib()
        pids = [pid for pid, *_ in done]
        took = sorted((end - start) * 1000 for _, ok, start, end in done if ok)
        first, last = min(d[2] for d in done), max(d[3] for d in done)
        print(json.dumps({
            "hold_ms": round((held - begin) * 1000), "vms": args.vms, "at_once": args.at_once,
            "failed": args.vms - len(took),
            "median_ms": round(took[len(took) // 2], 1) if took else None,
            "p95_ms": round(took[int(len(took) * 0.95)], 1) if took else None, "per_second": round(len(took) / (last - first), 1),
            "shared_mib": round((after - before) / args.vms, 1),
        }))
    finally:
        for pid in pids:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, 15)
        # They are the pool's children, so watch for them to be gone rather than wait().
        while any(pathlib.Path(f"/proc/{pid}").exists() for pid in pids):
            time.sleep(0.1)
        hold.terminate()
        hold.wait()


def until_disks(log):
    deadline = time.monotonic() + 60
    while "fetched snapshot" not in pathlib.Path(log).read_text():
        if time.monotonic() > deadline:
            sys.exit("the disks did not arrive in 60 s")
        time.sleep(0.02)


if __name__ == "__main__":
    ENVIRONMENT["RUST_LOG"] = "fcvm=info"
    main()
