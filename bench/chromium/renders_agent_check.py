#!/usr/bin/env python3
"""Pages mode under the fleet agent, checked on a host: the coordinator's side of the
connection played by this script, and what the module leaves counted as
renders_teardown_check.py counts it.

    renders_agent_check.py --unit NAME --status FILE --teardown FILE --run-dir DIR \\
        --pages N [--engines] [--hold-stages a,b] [--stages a,b,running:TERM] \\
        [--port ADDR:PORT ...] [--snapshot-tag TAG] -- COMMAND...

COMMAND starts `fcvm fleet agent --stdio ... --renders --renders-arg=...` as the systemd
unit NAME with its standard input and output on this process's pipes (`systemd-run --pipe`),
and passes the arguments appended to it on to the agent. The module writes its stage to FILE
and the reaper its report to the teardown FILE. Each case prints one line, and all of them go
to --out; the exit status is 1 when any fails.

  hello            the hello carries `renders` with the pages and the build, and no `renders`
                   report arrives before the first order
  renders          after `run: true`, a report with renders done on each side and no
                   `overlay_seq`
  overlay          after an overlay order (a text and a Chromium-only transform), a report
                   names the order's `seq`, the fcvm side's injected file holds the text and the
                   transform's style, the kitesurf side's the text and not the style
  frames           with --frames ADDR:PORT (the module's plain frame socket listener,
                   `--renders-arg=--frames-listen=...`): a WebSocket there gets the hello with
                   the module's pages, then a `render` with `ok` for every tile of each side;
                   each tile's image (`GET /shot/...`) is a JPEG of --viewport; a larger `want`
                   lowers the rate of `render` messages; and one connection more than the
                   per-source limit is refused with 503 and its JSON reason
  stop             `run: false` while rendering: nothing is left (the census, with the
                   module's cgroups), the agent is up and answers a further order, and
                   `run: true` renders again
  stop:STAGE       `run: false` while the module is held at STAGE (--hold-stages): nothing is
                   left and the agent is up
  kill:STAGE:SIG   the agent killed by SIG while the module is at STAGE (--stages; held there
                   except at `running`): nothing is left, the unit's cgroup included

The agent's other options get harmless values in renders_bench.sh (`--host`, `--image`,
`--base-port`, and `--sysfs-root` at a missing directory so that it finds no GPU). Run it on
a host that is otherwise idle, as the teardown check.
"""

import argparse
import base64
import http.client
import json
import os
import queue
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import renders_teardown_check as census_of  # noqa: E402

MODULE_CGROUPS = ("renders-fcvm", "renders-engines", "renders-harness")
OVERLAY = {"text": "agent check", "transform": "invert", "chromium_only": True, "seq": 1}
OVERLAY_STYLE = "filter:invert(1)"


def order(run, overlay=None):
    """The coordinator's `renders` message, as one line of the agent protocol."""
    body = {"run": run}
    if overlay:
        body["overlay"] = overlay
    return json.dumps({"type": "renders", "order": body})


def is_report(msg):
    return msg.get("type") == "renders"


def rendered(report, sides):
    """Whether `report` shows renders done on every side named."""
    got = report.get("sides", {})
    return all(got.get(side, {}).get("done", 0) > 0 for side in sides)


def hello_problems(hello, pages):
    """What is wrong with the agent's hello for a module of `pages` pages."""
    if hello.get("type") != "hello":
        return [f"the first message is {hello.get('type')!r}, not the hello"]
    renders = hello.get("renders")
    if not renders:
        return ["the hello carries no renders"]
    problems = []
    if len(renders.get("pages", [])) != pages:
        problems.append(f"{len(renders.get('pages', []))} pages, not {pages}")
    if not all(p.get("id") and p.get("url") for p in renders.get("pages", [])):
        problems.append("a page without an id or a url")
    if not renders.get("cpus"):
        problems.append("no cpus")
    missing = [k for k in ("kernel", "viewport", "vcpus", "page_size") if k not in renders.get("build", {})]
    if missing:
        problems.append(f"the build names no {', '.join(missing)}")
    return problems


def inject_problems(fcvm, kitesurf, overlay=OVERLAY, style=OVERLAY_STYLE):
    """What is wrong with the two sides' injected bytes for a Chromium-only overlay."""
    problems = []
    for side, text in (("fcvm", fcvm), ("kitesurf", kitesurf)):
        if overlay["text"] not in text:
            problems.append(f"the {side} side's file holds no text")
    if style not in fcvm:
        problems.append("the fcvm side's file holds no transform")
    if style in kitesurf:
        problems.append("the kitesurf side's file holds the Chromium-only transform")
    return problems


class Refused(Exception):
    """A WebSocket upgrade answered with something other than 101."""

    def __init__(self, status, body):
        super().__init__(f"{status}: {body[:200]!r}")
        self.status, self.body = status, body


class Ws:
    """A WebSocket client of the frame socket, enough for the check: text frames in, masked
    text frames out, no extensions."""

    def __init__(self, addr, path="/frames", timeout=10.0):
        host, port = split_addr(addr)
        self.sock = socket.create_connection((host, port), timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall((f"GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n"
                           f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                           "Sec-WebSocket-Version: 13\r\n\r\n").encode())
        self.buf = b""
        while b"\r\n\r\n" not in self.buf:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("closed during the upgrade")
            self.buf += chunk
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        lines = head.decode(errors="replace").split("\r\n")
        status = int(lines[0].split()[1])
        if status != 101:
            length = 0
            for line in lines[1:]:
                name, _, value = line.partition(":")
                if name.strip().lower() == "content-length":
                    length = int(value)
            while len(self.buf) < length:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self.buf += chunk
            self.sock.close()
            raise Refused(status, self.buf[:length].decode(errors="replace"))

    def _read(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("the frame socket closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv(self, timeout):
        """The next text message as JSON, or None when none arrives within `timeout`."""
        self.sock.settimeout(timeout)
        try:
            data = b""
            while True:
                b0, b1 = self._read(2)
                n = b1 & 0x7F
                if n == 126:
                    (n,) = struct.unpack(">H", self._read(2))
                elif n == 127:
                    (n,) = struct.unpack(">Q", self._read(8))
                payload = self._read(n)
                op = b0 & 0x0F
                if op == 8:
                    raise ConnectionError("the frame socket sent a close")
                if op == 9:
                    self._send(0xA, payload)
                    continue
                if op in (1, 0):
                    data += payload
                    if b0 & 0x80:
                        return json.loads(data)
        except socket.timeout:
            return None

    def _send(self, op, payload):
        mask = os.urandom(4)
        n = len(payload)
        head = bytes([0x80 | op])
        if n < 126:
            head += bytes([0x80 | n])
        elif n < 1 << 16:
            head += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            head += bytes([0x80 | 127]) + struct.pack(">Q", n)
        self.sock.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def send(self, obj):
        self._send(1, json.dumps(obj).encode())

    def close(self):
        try:
            self._send(8, b"")
        except OSError:
            pass
        self.sock.close()


def split_addr(addr):
    host, _, port = addr.rpartition(":")
    return host.strip("[]"), int(port)


def jpeg_size(data):
    """(width, height) of a JPEG from its first frame header, or None."""
    if not data.startswith(b"\xff\xd8"):
        return None
    i = 2
    while i + 9 < len(data):
        if data[i] != 0xFF:
            i += 1
            continue
        marker = data[i + 1]
        if marker in (0xD8, 0x01) or 0xD0 <= marker <= 0xD7:
            i += 2
            continue
        (seglen,) = struct.unpack(">H", data[i + 2:i + 4])
        if 0xC0 <= marker <= 0xCF and marker not in (0xC4, 0xC8, 0xCC):
            h, w = struct.unpack(">HH", data[i + 5:i + 9])
            return w, h
        i += 2 + seglen
    return None


def fetch(addr, path, timeout=10.0):
    """GET `path` from the frame socket's host: status, content type, body."""
    host, port = split_addr(addr)
    conn = http.client.HTTPConnection(host, port, timeout=timeout)
    try:
        conn.request("GET", path)
        resp = conn.getresponse()
        return resp.status, resp.getheader("Content-Type", ""), resp.read()
    finally:
        conn.close()


def frame_hello_problems(hello, pages):
    """What is wrong with the frame socket's hello for a module of `pages` pages."""
    if not hello or hello.get("type") != "hello":
        return [f"the first message is {hello!r}, not the hello"]
    problems = []
    if hello.get("v") != 1:
        problems.append(f"version {hello.get('v')!r}")
    if len(hello.get("pages") or []) != pages:
        problems.append(f"{len(hello.get('pages') or [])} pages in the hello, not {pages}")
    if hello.get("sides") != ["fcvm", "kitesurf"]:
        problems.append(f"sides {hello.get('sides')!r}")
    if "{sha256}" not in str(hello.get("shot")):
        problems.append(f"no image path template: {hello.get('shot')!r}")
    return problems


def shot_path(hello, render):
    return (hello["shot"].replace("{side}", render["side"]).replace("{page}", render["page"])
            .replace("{sha256}", render["sha256"]))


def render_rate(ws, seconds):
    """`render` messages a second on `ws` over `seconds`."""
    until = time.monotonic() + seconds
    count = 0
    while (left := until - time.monotonic()) > 0:
        msg = ws.recv(left)
        if msg and msg.get("type") == "render":
            count += 1
    return count / seconds


def frames_case(addr, pages, sides, viewport, timeout, window_s=5.0):
    """The frame socket on the host, as a viewer sees it (the `frames` case)."""
    problems = []
    ws = Ws(addr)
    try:
        hello = ws.recv(30)
        problems += frame_hello_problems(hello, pages)
        if problems:
            return {"ok": False, "problems": problems}
        want_size = tuple(int(x) for x in viewport.split("x"))
        tiles = {(s, p["id"]) for s in sides for p in hello["pages"]}
        shown, tried = {}, {}
        until = time.monotonic() + timeout
        while set(shown) != tiles and time.monotonic() < until:
            msg = ws.recv(max(0.1, until - time.monotonic()))
            if not msg or msg.get("type") != "render" or not msg.get("ok"):
                continue
            tile = (msg["side"], msg["page"])
            if tile not in tiles or tile in shown:
                continue
            status, ctype, body = fetch(addr, shot_path(hello, msg))
            tried[tile] = tried.get(tile, 0) + 1
            if status == 200 and ctype == "image/jpeg":
                shown[tile] = jpeg_size(body)
            elif status != 404:
                # a 404 is a busy tile that moved on four images since; its next render is tried
                problems.append(f"{tile}: GET answered {status} {ctype}")
        missing = sorted(tiles - set(shown))
        if missing:
            problems.append(f"no image for {len(missing)} tiles, first {missing[0]}")
        wrong = sorted(f"{t}: {size}" for t, size in shown.items() if size != want_size)
        if wrong:
            problems.append(f"images not of {viewport}: {wrong[:3]}")
        before = render_rate(ws, window_s)
        ws.send({"type": "want", "per_tile_ms": 5000})
        ws.recv(1.0)
        after = render_rate(ws, window_s)
        if not (before > 0 and after < before / 2):
            problems.append(f"want did not lower the rate: {before:.1f}/s, then {after:.1f}/s")
        extra, refusal = [], None
        try:
            while len(extra) < 64:
                extra.append(Ws(addr))
        except Refused as error:
            refusal = error
        finally:
            for w in extra:
                w.close()
        held = len(extra) + 1
        if refusal is None or refusal.status != 503:
            problems.append(f"{held} connections from one source and no 503")
        else:
            try:
                reason = json.loads(refusal.body).get("error", "")
            except ValueError:
                reason = ""
            if "address" not in reason:
                problems.append(f"the refusal's body names no per-source limit: {refusal.body!r}")
            if held != 8:
                problems.append(f"refused after {held} connections, not 8")
        return {"ok": not problems, "problems": problems, "tiles": len(shown),
                "rate": [round(before, 1), round(after, 1)], "held": held}
    finally:
        ws.close()


class Agent:
    """One agent process, its messages read on a thread of their own."""

    def __init__(self, command, log):
        self.proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=log, text=True, bufsize=1)
        self.lines = queue.Queue()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line:
                try:
                    self.lines.put(json.loads(line))
                except ValueError:
                    self.lines.put({"type": "unparsed", "line": line})
        self.lines.put(None)

    def send(self, line):
        self.proc.stdin.write(line + "\n")
        self.proc.stdin.flush()

    def next(self, want, timeout, what):
        """The next message `want` accepts, within `timeout` seconds."""
        until = time.monotonic() + timeout
        while True:
            left = until - time.monotonic()
            if left <= 0:
                raise TimeoutError(f"{what}: nothing within {timeout} s")
            try:
                msg = self.lines.get(timeout=left)
            except queue.Empty:
                continue
            if msg is None:
                raise RuntimeError(f"{what}: the agent's output closed")
            if want(msg):
                return msg

    def quiet(self, reject, seconds):
        """The first message `reject` accepts within `seconds`, or None."""
        until = time.monotonic() + seconds
        while (left := until - time.monotonic()) > 0:
            try:
                msg = self.lines.get(timeout=left)
            except queue.Empty:
                return None
            if msg is None:
                return None
            if reject(msg):
                return msg
        return None

    def drain(self):
        """Drop the messages read so far, so that a wait sees only what comes after."""
        while True:
            try:
                if self.lines.get_nowait() is None:
                    self.lines.put(None)
                    return
            except queue.Empty:
                return

    def alive(self):
        return self.proc.poll() is None

    def close(self, timeout):
        """End the connection (the agent's input), and wait for the agent to exit."""
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return False
        self.reader.join(timeout=5)
        self.proc.stdout.close()
        return True


class Check:
    def __init__(self, opts):
        self.opts = opts
        self.sides = ["fcvm"] + (["kitesurf"] if opts.engines else [])
        self.log = open(opts.log, "a") if opts.log else subprocess.DEVNULL

    def fresh(self):
        for path in (self.opts.status, self.opts.teardown):
            if os.path.exists(path):
                os.unlink(path)

    def start(self, hold=None):
        self.fresh()
        extra = [f"--renders-arg=--hold-at={hold}"] if hold else []
        agent = Agent(self.opts.command + extra, self.log)
        hello = agent.next(lambda m: True, 120, "the hello")
        return agent, hello

    def stage(self, stage):
        def at():
            now = census_of.stage_now(self.opts.status)
            if now.get("stage") == stage:
                return now
            if now.get("stage", "").startswith("stopped"):
                raise RuntimeError(f"the module ended at {now.get('stage')!r} before {stage!r}")
            return None
        return census_of.wait_for(f"stage {stage}", at, self.opts.timeout_s)

    def swept(self):
        """Wait for the reaper's report and the stage after it; returns the report."""
        census_of.wait_for("the reaper's report", lambda: os.path.exists(self.opts.teardown), 180)
        census_of.wait_for(
            "the stopped stage",
            lambda: census_of.stage_now(self.opts.status).get("stage", "").startswith("stopped"),
            60,
        )
        with open(self.opts.teardown) as handle:
            return json.load(handle)

    def unit_cgroup(self):
        return census_of.out(["systemctl", "show", "-p", "ControlGroup", "--value", self.opts.unit]).strip()

    def left(self, before, reaped, cgroups):
        time.sleep(0.5)
        after = census_of.census(self.opts)
        return {k: v for k, v in census_of.leftovers(self.opts, before, after, reaped, cgroups).items() if v}

    def stop_agent(self, agent):
        """End the agent; a module held outside its start's race is ended by stopping the unit."""
        if not agent.close(120):
            subprocess.run(["sudo", "systemctl", "stop", self.opts.unit], check=False)
            agent.proc.wait(timeout=180)
        census_of.wait_for(
            "the unit's end",
            lambda: census_of.unit_state(self.opts.unit) not in ("active", "deactivating", "activating"),
            180,
        )

    def run_case(self, name, body):
        started = time.monotonic()
        try:
            row = body()
        except Exception as error:  # a case that cannot finish is a failed case
            row = {"ok": False, "error": f"{type(error).__name__}: {error}"}
        row = {"case": name, **row, "s": round(time.monotonic() - started, 1)}
        print(json.dumps(row), flush=True)
        return row

    def running_cases(self):
        """hello, renders, overlay and stop, on one agent."""
        rows = []
        before = census_of.census(self.opts)
        agent, hello = self.start()
        try:
            def first():
                problems = hello_problems(hello, self.opts.pages)
                early = agent.quiet(is_report, self.opts.quiet_s)
                if early is not None:
                    problems.append("a renders report before any order")
                return {"ok": not problems, "problems": problems, "build": hello.get("renders", {}).get("build")}
            rows.append(self.run_case("hello", first))

            def renders():
                agent.send(order(True))
                report = agent.next(lambda m: is_report(m) and rendered(m, self.sides),
                                    self.opts.timeout_s, "renders on every side")
                problems = ["overlay_seq set"] if "overlay_seq" in report else []
                done = {s: report["sides"][s]["done"] for s in self.sides}
                return {"ok": not problems, "problems": problems, "done": done}
            rows.append(self.run_case("renders", renders))

            def overlay():
                agent.send(order(True, OVERLAY))
                agent.next(lambda m: is_report(m) and m.get("overlay_seq") == OVERLAY["seq"],
                           60, "a report naming the overlay")
                files = [os.path.join(self.opts.run_dir, f"inject-{side}.html") for side in ("fcvm", "kitesurf")]
                fcvm, kitesurf = (open(f).read() for f in files)
                problems = inject_problems(fcvm, kitesurf)
                return {"ok": not problems, "problems": problems}
            rows.append(self.run_case("overlay", overlay))

            if self.opts.frames:
                rows.append(self.run_case("frames", lambda: frames_case(
                    self.opts.frames, self.opts.pages, self.sides, self.opts.viewport, self.opts.timeout_s,
                    self.opts.frames_window_s)))

            def stop():
                pid = census_of.stage_now(self.opts.status).get("pid")
                unit_cg = self.unit_cgroup()
                if os.path.exists(self.opts.teardown):
                    os.unlink(self.opts.teardown)
                agent.send(order(False, OVERLAY))
                reaped = self.swept()
                left = self.left(before, reaped, [f"{unit_cg}/{c}" for c in MODULE_CGROUPS])
                problems = []
                if not agent.alive() or census_of.unit_state(self.opts.unit) != "active":
                    problems.append("the agent ended")
                try:
                    os.kill(pid, 0)
                except (OSError, TypeError):
                    problems.append(f"the agent's process {pid} is gone")
                agent.drain()
                sent = time.monotonic()
                agent.send(order(False))
                agent.next(is_report, 30, "a report after a further order")
                answered_s = round(time.monotonic() - sent, 1)
                self.fresh()
                agent.drain()
                agent.send(order(True))
                agent.next(lambda m: is_report(m) and rendered(m, self.sides),
                           self.opts.timeout_s, "renders after run again")
                agent.send(order(False))
                again = self.swept()
                if again.get("cgroups_left") or again.get("run_dir_left"):
                    problems.append(f"the second module's sweep: {again}")
                return {"ok": not problems and not left, "problems": problems, "left": left,
                        "answered_s": answered_s}
            rows.append(self.run_case("stop", stop))
        finally:
            self.stop_agent(agent)
        return rows

    def held_stop(self, stage):
        before = census_of.census(self.opts)
        agent, _hello = self.start(hold=stage)
        try:
            agent.send(order(True))
            self.stage(stage)
            unit_cg = self.unit_cgroup()
            agent.send(order(False))
            reaped = self.swept()
            left = self.left(before, reaped, [f"{unit_cg}/{c}" for c in MODULE_CGROUPS])
            up = agent.alive() and census_of.unit_state(self.opts.unit) == "active"
            return {"ok": up and not left, "agent_up": up, "left": left}
        finally:
            self.stop_agent(agent)

    def kill(self, stage, signame):
        before = census_of.census(self.opts)
        agent, _hello = self.start(hold=None if stage in census_of.UNHELD else stage)
        try:
            agent.send(order(True))
            reached = self.stage(stage)
            unit_cg = self.unit_cgroup()
            if stage in census_of.UNHELD and self.opts.after_s:
                time.sleep(self.opts.after_s)
            os.kill(reached["pid"], getattr(signal, f"SIG{signame}"))
            agent.proc.wait(timeout=180)
            census_of.wait_for(
                "the unit's end",
                lambda: census_of.unit_state(self.opts.unit) not in ("active", "deactivating", "activating"),
                180,
            )
            census_of.wait_for("the reaper's report", lambda: os.path.exists(self.opts.teardown), 180)
            with open(self.opts.teardown) as handle:
                reaped = json.load(handle)
            left = self.left(before, reaped, [unit_cg] if unit_cg else [])
            return {"ok": not left, "left": left}
        finally:
            if agent.alive():
                self.stop_agent(agent)


def parse(argv=None):
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--unit", required=True)
    p.add_argument("--status", required=True)
    p.add_argument("--teardown", required=True)
    p.add_argument("--run-dir", required=True)
    p.add_argument("--pages", type=int, required=True, help="pages the module renders")
    p.add_argument("--engines", action="store_true", help="the module runs the kitesurf side")
    p.add_argument("--cases", default="running,held,kill", help="comma separated: running, held, kill")
    p.add_argument("--hold-stages", default="replays,serve,engines-starting")
    p.add_argument("--stages", default="start,cgroups,replays,serve-starting,serve,engines-starting,"
                                       "engines,workers,running,running:TERM")
    p.add_argument("--port", action="append", default=[], metavar="ADDR:PORT")
    p.add_argument("--frames", default="", metavar="ADDR:PORT",
                   help="the module's plain frame socket listener: run the frames case")
    p.add_argument("--frames-window-s", type=float, default=5.0,
                   help="seconds over which the frames case counts render messages, before and after want")
    p.add_argument("--viewport", default="1280x720")
    p.add_argument("--state-dir", default="")
    p.add_argument("--vm-dir", default="")
    p.add_argument("--data-dir", default="")
    p.add_argument("--snapshot-tag", default="")
    p.add_argument("--after-s", type=float, default=20.0, help="seconds of rendering before a kill at 'running'")
    p.add_argument("--quiet-s", type=float, default=8.0, help="seconds without a report before the first order")
    p.add_argument("--timeout-s", type=float, default=1800.0)
    p.add_argument("--log", default="", help="the agent's standard error")
    p.add_argument("--out", default="")
    p.add_argument("command", nargs=argparse.REMAINDER)
    opts = p.parse_args(argv)
    opts.command = opts.command[1:] if opts.command[:1] == ["--"] else opts.command
    if not opts.command:
        p.error("no command to start the agent")
    unknown = set(opts.cases.split(",")) - {"running", "held", "kill"}
    if unknown:
        p.error(f"no case {', '.join(sorted(unknown))}")
    return opts


def main(argv=None):
    opts = parse(argv)
    check = Check(opts)
    cases = opts.cases.split(",")
    rows = []
    if "running" in cases:
        rows += check.running_cases()
    if "held" in cases:
        for stage in filter(None, opts.hold_stages.split(",")):
            rows.append(check.run_case(f"stop:{stage}", lambda s=stage: check.held_stop(s)))
    if "kill" in cases:
        for entry in filter(None, opts.stages.split(",")):
            stage, _, signame = entry.partition(":")
            signame = signame or "KILL"
            rows.append(check.run_case(f"kill:{stage}:{signame}", lambda s=stage, g=signame: check.kill(s, g)))
    failed = [r["case"] for r in rows if not r.get("ok")]
    verdict = {"cases": len(rows), "failed": failed}
    print(json.dumps(verdict), flush=True)
    if opts.out:
        with open(opts.out, "w") as handle:
            json.dump({"rows": rows, **verdict}, handle, indent=1)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
