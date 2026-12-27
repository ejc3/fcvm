#!/usr/bin/env python3
"""Start a VM of a packed snapshot from its URLs, and time what it answers.

measure.py --fcvm PATH --from FILE --facts FACTS [--connections N] [--runs R] [-- RUN ARGS]

The clock starts before `fcvm snapshot run --from`. Per run, one line of JSON:

  article_ms   the encyclopedia in the VM answered with an article
  render_ms    the VM's Chromium drew the article (a screenshot came back)
  whole_ms     the VM read all of its text and the SHA-256 of each shard is the source's
  fetch        what fcvm says about the fetch
"""

import argparse
import http.client
import json
import os
import pathlib
import re
import socket
import subprocess
import sys
import time
import urllib.parse

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1] / "chromium"))
import cdpdrive  # noqa: E402

ARTICLES = ["Ada Lovelace", "Alan Turing", "Apollo 11", "Amsterdam", "Albert Einstein"]


def get(url, timeout):
    """The body. urllib would read every CA certificate first, 10 ms of CPU for each request."""
    parts = urllib.parse.urlsplit(url)
    connection = http.client.HTTPConnection(parts.hostname, parts.port, timeout=timeout)
    try:
        connection.request("GET", parts._replace(scheme="", netloc="").geturl())
        answer = connection.getresponse()
        if answer.status != 200:
            raise OSError(f"HTTP {answer.status}")
        return answer.read()
    except http.client.HTTPException as error:
        raise OSError(f"no answer: {error!r}") from error
    finally:
        connection.close()


def until(deadline, ask):
    while True:
        try:
            return ask()
        except OSError:
            if time.monotonic() > deadline:
                raise
            time.sleep(0.002)


def free_ports(count):
    listeners = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    ports = [listener.getsockname()[1] for listener in listeners]
    for listener in listeners:
        listener.close()
    return ports


def one(args, at, facts):
    name = f"from-s3-{os.getpid()}-{at}"
    title = ARTICLES[at % len(ARTICLES)]
    path = "/wiki/" + title.replace(" ", "_")
    log = open(f"{args.logs}/{name}.log", "w+")
    environment = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    environment["RUST_LOG"] = "fcvm=info"
    command = [args.fcvm, "snapshot", "run", "--from", args.source, "--name", name]
    wiki, cdp = free_ports(2)
    command += ["--publish", f"127.0.0.1:{wiki}:8080,127.0.0.1:{cdp}:9222"]
    command += ["--fetch-connections", str(args.connections), *args.run]
    start = time.monotonic()
    deadline = start + 120
    vm = subprocess.Popen(command, stdout=log, stderr=log, env=environment)
    times = {}

    def since():
        return round((time.monotonic() - start) * 1000, 1)

    try:
        page = until(deadline, lambda: get(f"http://127.0.0.1:{wiki}{path}", 60))
        assert title.encode() in page, page[:200]
        times["article_ms"] = since()
        if not args.no_render:
            shot = render(cdp, f"http://127.0.0.1:8080{path}")
            times["render_ms"] = since()
            pathlib.Path(f"{args.logs}/{name}.jpg").write_bytes(shot)
        sums = json.loads(get(f"http://127.0.0.1:{wiki}/sha256", 110))["sha256"]
        times["whole_ms"] = since()
        assert sums == facts["sha256"], sums
        word = json.loads(get(f"http://127.0.0.1:{wiki}/count?word=firecracker", 60))
        assert word["articles"] == facts["words"]["firecracker"], word
        while "fetched snapshot" not in pathlib.Path(log.name).read_text():
            assert vm.poll() is None and time.monotonic() < deadline, "the fetch did not end"
            time.sleep(0.02)
    finally:
        vm.terminate()
        vm.wait()
    log.seek(0)
    text = re.sub(r"\x1b\[[0-9;]*m", "", log.read())
    line = next((line for line in text.splitlines() if "fetched snapshot" in line), "")
    fetch = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)\b", line)}
    return {"title": title, "connections": args.connections, **times, "fetch": fetch}


def render(port, url):
    run = [sys.executable, cdpdrive.__file__, f"127.0.0.1:{port}", url, "--format", "jpeg"]
    out = f"/dev/shm/{os.getpid()}-{port}"
    environment = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
    done = subprocess.run([*run, "--out-prefix", out], capture_output=True, text=True, env=environment)
    assert done.returncode == 0, done.stdout + done.stderr
    out = pathlib.Path(f"{out}.jpeg")
    shot = out.read_bytes()
    out.unlink()
    return shot


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fcvm", required=True)
    parser.add_argument("--from", dest="source", required=True)
    parser.add_argument("--facts", required=True)
    parser.add_argument("--connections", type=int, default=64)
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("--logs", default="/tmp")
    parser.add_argument("--no-render", action="store_true")
    parser.add_argument("run", nargs="*")
    args = parser.parse_args()
    facts = json.loads(pathlib.Path(args.facts).read_text())
    for at in range(args.runs):
        print(json.dumps(one(args, at, facts)), flush=True)


if __name__ == "__main__":
    main()
