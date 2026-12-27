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
                   each tile's image (`GET /shot` with the render's grant) is a JPEG of --viewport; a larger `want`
                   lowers the rate of `render` messages; and one connection more than the
                   per-source limit is refused with 503 and its JSON reason
  frames-bound     with --frames and the frames case's listener: past every cap of the frame
                   socket at once from loopback (connections of every kind from 40 sources,
                   WebSockets that never read, images never read, an oversized frame), held
                   past every deadline: the frames cgroup's memory.peak under its memory.max,
                   no OOM kill, the same frame process, a viewer connected before the flood
                   still sent renders and able to fetch images, and the module's rate after
                   the flood at least --bound-rate-ratio (0.97) of the rate before (its
                   report.json; the row records the measured ratio). A quarter of the flood
                   reads one image fast and then pipelines 200 requests it never reads
  frames-bound-front  with --frames-bound and --front (renders_bench.sh FRONT=1): the IPv4
                   path, through the agent's IPv4 front on --front with the frame socket's
                   launch name --front-name and its certificate --front-ca. From 40 loopback
                   sources, 72 connections each (past the front's 64 a source and the frame
                   socket's 2048 in all), every one reads one image as fast as it comes, then
                   pipelines 200 requests and reads nothing. Held past the write deadline: the
                   agent's own cgroup's memory.peak under its memory.max and no OOM kill, the
                   front's connections (its sockets on --front and to --front-place) back to
                   their count before the flood while the flood's sockets are still open, the
                   frames cgroup within its limit with the same process, a viewer connected
                   through the front before the flood still sent renders and able to fetch
                   images, and the module's rate as in frames-bound. Both frames-bound rows
                   record the agent's cgroup's memory.peak
  frames-serving   with --frames: the frame process killed while rendering. A report saying
                   `serving: false` (and naming no frame_url) arrives within SERVING_DOWN_S, and
                   one saying `serving: true` within SERVING_UP_S after it, from a new frame
                   process. The coordinator publishes none of the host's frame names while the
                   reports say false (#2193)
  stop             `run: false` while rendering: nothing is left (the census, with the
                   module's cgroups), the agent is up and keeps reporting after a further order (no field of a report
                   names the order it answers), and
                   `run: true` renders again
  stop:STAGE       `run: false` while the module is held at STAGE (--hold-stages): nothing is
                   left and the agent is up
  kill:STAGE:SIG   the agent killed by SIG while the module is at STAGE (--stages; held there
                   except at `running`): nothing is left, the unit's cgroup included
  agent            (CASES=...,agent, with --front) the agent killed with SIGKILL while
                   rendering, with an empty cgroup made in its unit beside the module's, as a
                   stop that did not finish leaves one; the next start must reach its hello with
                   its own cgroup's memory.max at the agent's limit. The row records whether the
                   unit's cgroup was still there at the restart

The agent's other options get harmless values in renders_bench.sh (`--host`, `--image`,
`--base-port`, and `--sysfs-root` at a missing directory so that it finds no GPU). Run it on
a host that is otherwise idle, as the teardown check.
"""

import argparse
import base64
import hashlib
import hmac
import http.client
import itertools
import resource
import json
import os
import queue
import signal
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import renders_teardown_check as census_of  # noqa: E402

MODULE_CGROUPS = ("renders-fcvm", "renders-engines", "renders-harness")
OVERLAY = {"text": "agent check", "transform": "tilt", "chromium_only": True, "seq": 1}
OVERLAY_STYLE = "transform:perspective(900px) rotateY(20deg)"


def order(run, overlay=None):
    """The coordinator's `renders` message, as one line of the agent protocol."""
    body = {"run": run}
    if overlay:
        body["overlay"] = overlay
    return json.dumps({"type": "renders", "order": body})


class Admission:
    """The coordinator's part in admission (fleet/PROTOCOL.md, "admission"): a key made for this
    check, which the scene gives the agent, and the first messages it signs for viewers."""

    def __init__(self, key=None):
        self.key = key or os.urandom(32)
        self.viewers = itertools.count()

    @classmethod
    def from_file(cls, path):
        with open(path) as handle:
            return cls(bytes.fromhex(json.load(handle)[0]))

    def scene(self):
        """The coordinator's `scene` message with the key, as one line of the agent protocol."""
        return json.dumps({"type": "scene", "epoch_unix_ms": int(time.time() * 1000), "image_aspect": 1.0,
                           "camera": [], "time_of_day": 0.5, "words": [], "lights": [],
                           "admit_keys": [self.key.hex()]})

    def first(self, viewer=None):
        """The first message of `viewer`'s socket; of a viewer of its own if none is named (a
        viewer has one socket: its next one closes the last)."""
        signed = f"v1.{int(time.time()) + 600}.{viewer or f'check-{next(self.viewers)}'}"
        mac = hmac.new(self.key, signed.encode(), hashlib.sha256).digest()
        return {"admit": f"{signed}.{base64.urlsafe_b64encode(mac).decode().rstrip('=')}"}


def is_report(msg):
    return msg.get("type") == "renders"


def rendered(report, sides):
    """Whether `report` shows renders done on every side named."""
    got = report.get("sides", {})
    return all(got.get(side, {}).get("done", 0) > 0 for side in sides)


def report_summary(report):
    """What a renders report says of each side's renders, for a failure's message."""
    if not report:
        return "no renders report"
    sides = report.get("sides") or {}
    parts = [f"{side} done {got.get('done')} failed {got.get('failed')}" for side, got in sorted(sides.items())]
    if report.get("withheld"):
        parts.append(f"withheld: {report['withheld']}")
    return "last report: " + (", ".join(parts) or "no sides")


def tail(path, lines):
    """The last `lines` lines of `path`, or a line saying why there are none."""
    try:
        with open(path, "rb") as handle:
            handle.seek(0, os.SEEK_END)
            size = handle.tell()
            handle.seek(max(0, size - 256 * 1024))
            text = handle.read().decode(errors="replace")
    except OSError as error:
        return [f"({path}: {error.strerror})"]
    return text.splitlines()[-lines:]


def failed_renders(records, most=8):
    """The last `most` failed rows of the module's renders.jsonl, one line each."""
    rows = []
    for line in tail(records, 2000):
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict) and row.get("ok") is False:
            log = (row.get("detail") or {}).get("log") if isinstance(row.get("detail"), dict) else None
            rows.append(f"{row.get('side')} {row.get('page')} stage={row.get('stage')} "
                        f"error={row.get('error')!r}" + (f" log={log}" if log else ""))
    return rows[-most:]


def diagnostics(opts, lines=40):
    """What the agent and the module left that says why a case failed: the agent's log, the
    module's failed renders and its workers' and processes' logs, each cut to its tail. Printed
    when a case fails, so a host's build log carries the cause (#2760)."""
    out_dir = os.path.dirname(opts.teardown)
    logs = os.path.join(out_dir, "logs")
    text = []
    if opts.log:
        text += [f"== the agent's log ({opts.log}), last {lines} lines", *tail(opts.log, lines)]
    records = os.path.join(out_dir, "renders.jsonl")
    text += [f"== the module's last failed renders ({records})", *(failed_renders(records) or ["(none)"])]
    try:
        names = sorted(os.listdir(logs))
    except OSError as error:
        names = []
        text.append(f"== ({logs}: {error.strerror})")
    workers = [n for n in names if n.startswith("worker-") and n.endswith(".log")]
    # one worker of each side is enough to show a fault every render shares
    shown = [next((n for n in workers if n.startswith(f"worker-{side}-")), None) for side in ("fcvm", "kitesurf")]
    for name in [*(n for n in shown if n), *(n for n in ("serve.log", "frames.log") if n in names)]:
        text += [f"== {os.path.join(logs, name)}, last 15 lines", *tail(os.path.join(logs, name), 15)]
    return "\n".join(text)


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


class Closed(ConnectionError):
    """A close from the frame socket, with its code (None when it gave none)."""

    def __init__(self, code):
        super().__init__(f"the frame socket sent a close ({code})")
        self.code = code


class Front:
    """The IPv4 front at `addr`, and the frame socket's launch name and certificate behind it:
    connections over TLS with that name. With no `ca`, plain connections to `addr` (the tests'
    stand-in)."""

    def __init__(self, addr, name="", ca=""):
        self.addr, self.name = addr, name
        self.context = ssl.create_default_context(cafile=ca) if ca else None

    def connect(self, source=None, timeout=10.0, receive=None):
        s = connect(self.addr, source, timeout, receive)
        return self.context.wrap_socket(s, server_hostname=self.name) if self.context else s

    @property
    def host(self):
        return self.name if self.context else self.addr


class Ws:
    """A WebSocket client of the frame socket, enough for the check: text frames in, masked
    text frames out, no extensions. Through `front` (a Front) when given. `first` is what it sends
    first (Admission.first); `receive` its receive buffer, when set."""

    def __init__(self, addr, first=None, timeout=10.0, source=None, front=None, receive=None):
        if front is not None:
            self.sock = front.connect(source, timeout, receive)
            addr = front.host
        else:
            self.sock = connect(addr, source, timeout, receive)
        key = base64.b64encode(os.urandom(16)).decode()
        self.sock.sendall((f"GET /frames HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n"
                           f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                           "Sec-WebSocket-Version: 13\r\n\r\n").encode())
        self.buf, self.fragments = b"", b""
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
        if first is not None:
            self.send(first)

    def _need(self, n):
        """Read until the buffer holds `n` bytes. Takes nothing from it."""
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("the frame socket closed")
            self.buf += chunk

    def _frame(self):
        """The next frame as (fin, opcode, payload), taken from the buffer only once the whole
        of it has arrived: a timeout part way through a frame leaves the buffer as it was."""
        self._need(2)
        b0, n, at = self.buf[0], self.buf[1] & 0x7F, 2
        if n == 126:
            self._need(4)
            (n,), at = struct.unpack(">H", self.buf[2:4]), 4
        elif n == 127:
            self._need(10)
            (n,), at = struct.unpack(">Q", self.buf[2:10]), 10
        self._need(at + n)
        payload, self.buf = self.buf[at:at + n], self.buf[at + n:]
        return bool(b0 & 0x80), b0 & 0x0F, payload

    def recv(self, timeout):
        """The next text message as JSON, or None when none arrives within `timeout`. A message
        cut by the timeout is kept: its whole frames, and the buffer holding the rest."""
        self.sock.settimeout(timeout)
        try:
            while True:
                fin, op, payload = self._frame()
                if op == 8:
                    raise Closed(struct.unpack(">H", payload[:2])[0] if len(payload) >= 2 else None)
                if op == 9:
                    self._send(0xA, payload)
                    continue
                if op in (1, 0):
                    self.fragments += payload
                    if fin:
                        data, self.fragments = self.fragments, b""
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


def connect(addr, source=None, timeout=10.0, receive=None):
    """A TCP connection to `addr`, from the address `source` and with a receive buffer of `receive`
    bytes when given."""
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        if receive:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, receive)
        if source:
            s.bind((source, 0))
        s.settimeout(timeout)
        s.connect(split_addr(addr))
    except OSError:
        s.close()
        raise
    return s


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


def bearer(grant):
    """The headers that present `grant`; none for None."""
    return {"Authorization": f"Bearer {grant}"} if grant else {}


def fetch(addr, path, grant=None, timeout=10.0):
    """GET `path` from the frame socket's host with `grant`: status, content type, body."""
    host, port = split_addr(addr)
    conn = http.client.HTTPConnection(host, port, timeout=timeout)
    try:
        conn.request("GET", path, headers=bearer(grant))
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
    if not str(hello.get("shot")).startswith("/"):
        problems.append(f"no image path: {hello.get('shot')!r}")
    return problems


def next_grant(ws, seconds=10.0):
    """The grant of the next image `ws` is sent a render of within `seconds`, or None."""
    until = time.monotonic() + seconds
    while (left := until - time.monotonic()) > 0:
        msg = ws.recv(left)
        if msg and msg.get("type") == "render" and msg.get("ok") and msg.get("grant"):
            return msg["grant"]
    return None


def admission_problems(addr, admission, shot, wait=10.0):
    """What the frame socket and its images give without a viewer's own admission and grant: each
    entry names one thing given that must not be. fleet/coord/stage-smoke.py checks the same on a
    host from outside; this is the image's own check."""
    problems = []
    good = admission.first()["admit"]
    signed, mac = good.rsplit(".", 1)
    version, expiry, viewer = signed.split(".", 2)
    sockets = (("no message", None), ("a message without an admission", {"type": "want", "per_tile_ms": 500}),
               ("another key's admission", Admission().first()),
               ("an admission for another viewer", {"admit": f"{version}.{expiry}.someone-else.{mac}"}),
               ("an expired admission", {"admit": f"{version}.{int(time.time()) - 60}.{viewer}.{mac}"}))
    for what, first in sockets:
        ws = Ws(addr, first)
        try:
            msg = ws.recv(wait)
            problems.append(f"a socket with {what} was " + ("served" if msg else "left open"))
        except Closed as closed:
            if closed.code != 1008:
                problems.append(f"a socket with {what} was closed with {closed.code}, not 1008")
        except ConnectionError as error:
            problems.append(f"a socket with {what}: {error}, not a close with 1008")
        finally:
            ws.close()

    def image(grant):
        return fetch(addr, shot, grant)[0]

    def opened(ws):
        """A grant of `ws`'s that opened its image (a 404 is one whose tile moved on)."""
        for _ in range(8):
            grant = next_grant(ws, wait)
            if grant is None or image(grant) == 200:
                return grant
        return None

    first, other = Ws(addr, admission.first("same")), Ws(addr, admission.first())
    try:
        used = opened(first)
        theirs, mine = next_grant(other, wait), next_grant(first, wait)
        if None in (used, theirs, mine):
            return problems + ["no grant arrived, or none opened an image: the refusals cannot be checked"]
        mixed = mine.rsplit(".", 1)[0] + "." + theirs.rsplit(".", 1)[1]
        for what, grant in (("no grant", None), ("an admission", good), ("a used grant", used),
                            ("a forged grant", used.rsplit(".", 1)[0] + "." + "A" * 43),
                            ("one socket's grant with another's mac", mixed)):
            if (status := image(grant)) != 401:
                problems.append(f"an image with {what} answered {status}, not 401")
        left = next_grant(first, wait)
        if left is None:
            problems.append("no grant arrived to hold past its socket's end: that refusal cannot be checked")
        newer = Ws(addr, admission.first("same"))
        try:
            until = time.monotonic() + wait
            while time.monotonic() < until:
                first.recv(1.0)
            problems.append("a viewer's older socket was left open beside its newer one")
        except Closed as closed:
            if closed.code != 1008:
                problems.append(f"a viewer's older socket was closed with {closed.code}, not 1008")
        finally:
            newer.close()
        if left is not None and (status := image(left)) != 401:
            problems.append(f"an image with a closed socket's grant answered {status}, not 401")
    finally:
        first.close()
        other.close()
    return problems


def render_rate(ws, seconds):
    """`render` messages a second on `ws` over `seconds`."""
    until = time.monotonic() + seconds
    count = 0
    while (left := until - time.monotonic()) > 0:
        msg = ws.recv(left)
        if msg and msg.get("type") == "render":
            count += 1
    return count / seconds


# The `want` the frames case sends: one render a tile a minute at most, so the rate after it is
# under half the rate before at any rate a module that renders reaches. A want of 5 s capped the
# rate at 28 tiles / 5 s = 5.6 a second, which a host rendering 3.2 a second never reached, and
# its rate then did not halve (#2760).
WANT_PER_TILE_MS = 60_000


def frames_case(addr, admission, pages, sides, viewport, timeout, window_s=5.0):
    """The frame socket on the host, as a viewer sees it (the `frames` case)."""
    problems = []
    ws = Ws(addr, admission.first())
    try:
        hello = ws.recv(30)
        problems += frame_hello_problems(hello, pages)
        if problems:
            return {"ok": False, "problems": problems}
        want_size = tuple(int(x) for x in viewport.split("x"))
        tiles = {(s, p["id"]) for s in sides for p in hello["pages"]}
        shown, tried, failed = {}, {}, {}
        until = time.monotonic() + timeout
        while set(shown) != tiles and time.monotonic() < until:
            msg = ws.recv(max(0.1, until - time.monotonic()))
            if not msg or msg.get("type") != "render":
                continue
            if not msg.get("ok"):
                failed.setdefault(msg.get("side"), msg.get("error"))
                continue
            tile = (msg["side"], msg["page"])
            if tile not in tiles or tile in shown:
                continue
            status, ctype, body = fetch(addr, hello["shot"], msg.get("grant"))
            tried[tile] = tried.get(tile, 0) + 1
            if status == 200 and ctype == "image/jpeg":
                if hashlib.sha256(body).hexdigest() != msg["sha256"]:
                    problems.append(f"{tile}: the image's sha256 is not its render's")
                shown[tile] = jpeg_size(body)
            elif status != 404:
                # a 404 is a busy tile that moved on four images since; its next render is tried
                problems.append(f"{tile}: GET answered {status} {ctype}")
        missing = sorted(tiles - set(shown))
        if missing:
            problems.append(f"no image for {len(missing)} tiles, first {missing[0]}")
            problems += [f"a failed render on {side}: {error!r}" for side, error in sorted(failed.items(), key=str)]
        wrong = sorted(f"{t}: {size}" for t, size in shown.items() if size != want_size)
        if wrong:
            problems.append(f"images not of {viewport}: {wrong[:3]}")
        before = render_rate(ws, window_s)
        ws.send({"type": "want", "per_tile_ms": WANT_PER_TILE_MS})
        ws.recv(1.0)
        after = render_rate(ws, window_s)
        if not (before > 0 and after < before / 2):
            problems.append(f"want did not lower the rate: {before:.1f}/s, then {after:.1f}/s")
        problems += admission_problems(addr, admission, hello["shot"])
        extra, refusal = [], None
        try:
            while len(extra) < 64:
                extra.append(Ws(addr, admission.first()))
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


# A report reaches the agent every second or so: the frame process's death is in one within
# this. Its supervisor starts it again a second after a death, and its start binds and loads a
# certificate: it serves again within the second bound.
SERVING_DOWN_S = 10.0
SERVING_UP_S = 30.0


def serving_problems(killed, down, up):
    """The frames-serving case's verdict. `killed` the frame process ids killed; `down` and `up`
    (report, seconds after the kill, the frame process ids then) for the first report saying
    `serving: false` and the first after it saying `serving: true`, or None when none came."""
    problems = []
    if not killed:
        problems.append("no frame process to kill in the frames cgroup")
    if down is None:
        problems.append(f"no report said serving: false within {SERVING_DOWN_S} s of the kill")
    else:
        report, s, _ = down
        if s > SERVING_DOWN_S:
            problems.append(f"serving: false came {s:.1f} s after the kill, past {SERVING_DOWN_S} s")
        if report.get("frame_url"):
            problems.append(f"a report saying serving: false names {report['frame_url']}")
    if up is None:
        problems.append(f"no report said serving: true within {SERVING_UP_S} s after serving: false")
    else:
        _, s, pids = up
        if s > SERVING_UP_S:
            problems.append(f"serving: true came {s:.1f} s after serving: false, past {SERVING_UP_S} s")
        if not pids or set(pids) & set(killed):
            problems.append(f"serving again with frame processes {pids}, the killed ones {killed}")
    return problems


def frames_serving_case(agent, frames_cgroup):
    """The frames-serving case: kill the frame process and read the agent's reports."""
    killed = read_procs(frames_cgroup)
    agent.drain()
    for pid in killed:
        try:
            os.kill(int(pid), signal.SIGKILL)
        except OSError:
            pass
    t0 = time.monotonic()
    down = up = None
    try:
        r = agent.next(lambda m: is_report(m) and m.get("serving") is False, SERVING_DOWN_S,
                       "a report saying serving: false")
        down = (r, time.monotonic() - t0, read_procs(frames_cgroup))
        t1 = time.monotonic()
        r = agent.next(lambda m: is_report(m) and m.get("serving") is True, SERVING_UP_S,
                       "a report saying serving: true")
        up = (r, time.monotonic() - t1, read_procs(frames_cgroup))
    except TimeoutError:
        pass
    problems = serving_problems(killed, down, up)
    return {"ok": not problems, "problems": problems,
            "down_s": round(down[1], 1) if down else None, "up_s": round(up[1], 1) if up else None}


def raise_descriptors():
    """This process's open-file limit raised to its hard limit, for the flood."""
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft < hard:
        resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    return resource.getrlimit(resource.RLIMIT_NOFILE)[0]


def cgroup_value(dir, name, key=None):
    """A cgroup file's number, or a key's number in a flat-keyed file; None when absent."""
    try:
        with open(os.path.join(dir, name)) as handle:
            text = handle.read().strip()
    except OSError:
        return None
    if key is None:
        return None if text == "max" else int(text)
    for line in text.splitlines():
        k, _, v = line.partition(" ")
        if k == key:
            return int(v)
    return None


def read_procs(cgroup):
    """The process ids in a cgroup."""
    try:
        with open(os.path.join(cgroup, "cgroup.procs")) as handle:
            return handle.read().split()
    except OSError:
        return []


def last_sample(samples):
    """The module's last samples.jsonl line, or {}."""
    try:
        with open(samples) as handle:
            lines = [line for line in handle if line.strip()]
        return json.loads(lines[-1]) if lines else {}
    except (OSError, ValueError):
        return {}


def report_rate(report):
    """renders a second over both sides in the module's report.json, or None."""
    try:
        with open(report) as handle:
            doc = json.load(handle)
        return sum(side.get("renders_per_s", 0.0) for side in doc.get("sides", {}).values()), doc.get("at")
    except (OSError, ValueError):
        return None, None


def read_response(s):
    """One HTTP response from `s`, read whole as fast as it comes (its body by Content-Length):
    its status and body."""
    head = b""
    while b"\r\n\r\n" not in head:
        chunk = s.recv(65536)
        if not chunk:
            raise ConnectionError("closed before a response")
        head += chunk
    head, body = head.split(b"\r\n\r\n", 1)
    length = 0
    for line in head.decode(errors="replace").split("\r\n")[1:]:
        name, _, value = line.partition(":")
        if name.strip().lower() == "content-length":
            length = int(value)
    while len(body) < length:
        chunk = s.recv(65536)
        if not chunk:
            break
        body += chunk
    return int(head.split(b" ", 2)[1]), body[:length]


class Latest:
    """A viewer's renders, read on a thread of its own: how many arrived, and the grant of the
    latest image not yet asked for."""

    def __init__(self, viewer, grant):
        self.viewer, self.renders = viewer, 0
        self.grant, self.given = grant, threading.Condition()
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        while not self.stopped.is_set():
            try:
                msg = self.viewer.recv(0.5)
            except (OSError, ValueError):
                return
            if msg and msg.get("type") == "render":
                self.renders += 1
                if msg.get("ok"):
                    with self.given:
                        self.grant = msg.get("grant")
                        self.given.notify_all()

    def __call__(self):
        """That grant, waited for up to 5 s; it opens its image once, so it is given once."""
        with self.given:
            self.given.wait_for(lambda: self.grant, 5)
            grant, self.grant = self.grant, None
        return grant

    def close(self):
        self.stopped.set()
        self.thread.join(5)


def image_request(host, shot, grant):
    lines = "".join(f"{k}: {v}\r\n" for k, v in bearer(grant).items())
    return f"GET {shot} HTTP/1.1\r\nHost: {host}\r\n{lines}\r\n".encode()


def get_image(s, host, shot, latest, tries=3):
    """GET the latest image on `s`, asking for the latest again after a 404 (the tile moved on
    between the two reads); its status."""
    status = 0
    for _ in range(tries):
        s.sendall(image_request(host, shot, latest()))
        status, _ = read_response(s)
        if status != 404:
            break
    return status


def per_source(sources, body):
    """`body(source)` for every source at once, one thread each: (sockets, refused) summed."""
    results = [([], 0)] * len(sources)

    def run(i, source):
        results[i] = body(source)

    threads = [threading.Thread(target=run, args=(i, s), daemon=True) for i, s in enumerate(sources)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return [s for held, _ in results for s in held], sum(refused for _, refused in results)


# The frame socket's sockets one source may hold, and those all may (frames.rs MAX_PER_SOURCE and
# MAX_CONNECTIONS): the floods take what the check's own viewer leaves of the second.
SOCKETS_PER_SOURCE = 8
SOCKETS = 256
# A connection's send and receive buffers as the kernel doubles them (wire.rs SEND_BUFFER): answers
# of more than this, unread, hold it until the write deadline.
STALLS = 2 * 128 * 1024 + 128 * 1024


class Granted:
    """A source's admitted sockets, read only for the grants its image requests need: each opens one
    image once, so requests that stall a connection need as many as they ask for images."""

    def __init__(self, sockets):
        self.sockets, self.pool = sockets, []

    def take(self):
        """The newest grant held and its image's bytes; reads the sockets, 5 s at most, when none
        is held."""
        until = time.monotonic() + 5
        while not self.pool:
            if not self.sockets or time.monotonic() > until:
                raise ConnectionError("no grant")
            for ws in self.sockets:
                try:
                    # Everything that has arrived, and a moment's wait when nothing has.
                    while msg := ws.recv(0.01):
                        if msg.get("type") == "render" and msg.get("ok") and msg.get("grant"):
                            self.pool.append((msg["grant"], msg.get("bytes") or 0))
                except (OSError, ValueError):
                    self.sockets = [w for w in self.sockets if w is not ws]
                    break
        return self.pool.pop()

    def __call__(self):
        return self.take()[0]

    def stall(self, s, host, shot):
        """Pipeline requests for images of more bytes than a connection's buffers hold on `s`."""
        asked, requests = 0, b""
        while asked <= STALLS:
            grant, size = self.take()
            asked += max(size, 4096)
            requests += image_request(host, shot, grant)
        s.sendall(requests)


def open_sockets(addr, admission, source, n, front=None):
    """Up to `n` admitted sockets from `source`, each a viewer's of its own with a 4 KiB receive
    buffer; and how many were refused."""
    held, refused = [], 0
    for _ in range(n):
        try:
            held.append(Ws(addr, admission.first(), timeout=5, source=source, front=front, receive=4096))
        except (OSError, ValueError, IndexError, Refused):
            refused += 1
    return held, refused


def flood(addr, admission, shot, sources, per_source_n):
    """Open `per_source_n` connections from each of `sources` (loopback addresses, one thread
    each) to the frame socket and keep them: first as many admitted WebSockets as a source may
    hold, read for their grants and then left unread, and of the rest a third of each kind: image
    requests whose response is never read, connections that send nothing, and connections that
    read one image as fast as it comes (so their send buffer has grown, were it not fixed) and
    then pipeline requests for more images than their buffers hold and read none of the answers.
    Each source's first connection after those is a WebSocket that declares a 1 MiB frame and
    sends none of it. Returns the sockets, and how many were refused or closed at once."""
    host, port = split_addr(addr)
    upgrade = (f"GET /frames HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
               "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").encode()
    oversized = bytes([0x81, 0x80 | 127]) + (1 << 20).to_bytes(8, "big") + b"\x01\x02\x03\x04"
    # One fewer than its share: the oversized one asks for a place too.
    sockets_n = min(SOCKETS_PER_SOURCE, (SOCKETS - 1) // len(sources), per_source_n // 3) - 1

    def one_source(source):
        sockets, refused = open_sockets(addr, admission, source, sockets_n)
        granted, held = Granted(sockets), [ws.sock for ws in sockets]
        for i in range(per_source_n - sockets_n):
            try:
                s = connect(addr, source, 5, 4096)
                kind = i % 3
                if i == 0:
                    s.sendall(upgrade)
                    time.sleep(0.05)
                    s.sendall(oversized)
                elif kind == 1:
                    s.sendall(image_request(addr, shot, granted()))
                elif kind == 2:
                    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 1 << 22)
                    if get_image(s, addr, shot, granted) != 200:
                        raise ConnectionError("no image")
                    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                    granted.stall(s, addr, shot)
                held.append(s)
            except (OSError, ValueError, IndexError):
                refused += 1
        return held, refused

    return per_source(sources, one_source)


def front_flood(front, admission, shot, sources, per_source_n):
    """From each of `sources` (one thread each), `per_source_n` connections through `front`: as
    many admitted WebSockets as a source may hold, for the grants of the rest, and connections
    each reading an image as fast as it comes and then pipelining requests for more images than
    its buffers hold, whose answers it never reads (its receive buffer then cut to 4 KiB). Returns
    those that never read, the admitted sockets, and how many were refused."""
    sockets_n = min(SOCKETS_PER_SOURCE, (SOCKETS - 1) // len(sources), per_source_n // 3)
    every = []

    def one_source(source):
        sockets, refused = open_sockets(None, admission, source, sockets_n, front)
        every.extend(sockets)
        granted, held = Granted(sockets), []
        for _ in range(per_source_n - sockets_n):
            try:
                s = front.connect(source, timeout=5)
                if get_image(s, front.host, shot, granted) != 200:
                    s.close()
                    raise ConnectionError("no image")
                s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                granted.stall(s, front.host, shot)
                held.append(s)
            except (OSError, ValueError, IndexError):
                refused += 1
        return held, refused

    held, refused = per_source(sources, one_source)
    return held, every, refused


class Most:
    """The most of `count()` seen, sampled every 0.1 s on a thread of its own until closed."""

    def __init__(self, count):
        self.count, self.most = count, count()
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        while not self.stopped.wait(0.1):
            self.most = max(self.most, self.count())

    def close(self):
        self.stopped.set()
        self.thread.join(5)
        return max(self.most, self.count())


# The least ratio of the module's rate after the flood to the rate before that passes: the
# recorded campaign's held runs differ by under 0.3 percent run to run (23.56 and 23.58, 31.67 and
# 31.76 renders a second); a fall ten times that is the flood's doing.
BOUND_RATE_RATIO = 0.97

# The frame socket's caps (src/fleet/renders/wire.rs) and write deadline, and the IPv4 front's
# cap on relays to it (src/fleet/agent/sni.rs): what the floods are meant to fill.
FRAMES_MAX_OPEN = 2048
WRITE_DEADLINE_S = 20.0
FRONT_MAX_RENDERS_RELAYED = 2048
# Both arms' earlier viewer holds two connections through the flood: its WebSocket and its
# keep-alive image connection.
VIEWER_CONNECTIONS = 2
# The direct flood: every connection the socket can hold, but the one per source that sends an
# oversized WebSocket frame, which the socket closes as soon as it reads the frame's header.
DIRECT_FLOOR = FRAMES_MAX_OPEN - VIEWER_CONNECTIONS - 40
# The flood through the front: every relay the front may hold to the frame socket. None of its
# connections is closed on purpose.
FRONT_FLOOR = FRONT_MAX_RENDERS_RELAYED - VIEWER_CONNECTIONS
# The agent's own cgroup's memory.max on a renders host that serves viewers
# (AGENT_MEMORY_MAX, src/fleet/agent/renders.rs).
AGENT_MEMORY_MAX = 3072 << 20


def flood_problems(held, refused, floor, before, most, built_s, deadline_s=WRITE_DEADLINE_S):
    """What is wrong with a flood: fewer connections held than its floor, the server's open
    connections not risen by the floor while it was held, or a flood built so slowly that its
    first connections reached the write deadline before its last were made."""
    problems = []
    if held < floor:
        problems.append(f"the flood held {held} connections, under its floor of {floor} ({refused} refused)")
    if most - before < floor:
        problems.append(f"the open connections rose from {before} to at most {most} during the flood, "
                        f"by less than its floor of {floor}")
    if built_s >= deadline_s:
        problems.append(f"the flood took {built_s} s to build, past the {deadline_s:g} s write deadline")
    return problems


def frames_bound_case(addr, admission, frames_cgroup, out_dir, hold_s=25.0, sources=40, per_source_n=72, settle_s=6.0,
                      rate_ratio=BOUND_RATE_RATIO, floor=DIRECT_FLOOR):
    """Every cap of the frame socket at once, held past every deadline (the frames-bound case)."""
    problems = []
    fds = raise_descriptors()
    if fds < sources * per_source_n + 256:
        return {"ok": False, "problems": [f"this process may open {fds} files, the flood needs more"]}
    limit = cgroup_value(frames_cgroup, "memory.max")
    pids = read_procs(frames_cgroup)
    restarts = last_sample(os.path.join(out_dir, "samples.jsonl")).get("frames_restarts")
    rate_before, _ = report_rate(os.path.join(out_dir, "report.json"))
    if limit is None:
        problems.append("the frames cgroup has no memory.max")
    viewer = Ws(addr, admission.first(), source="127.0.0.250")
    hello = viewer.recv(30)
    grant = next_grant(viewer, 60)
    if grant is None:
        viewer.close()
        return {"ok": False, "problems": problems + ["no render with an image before the flood"]}
    shot = hello["shot"]
    latest = Latest(viewer, grant)
    host, port = split_addr(addr)
    keep = http.client.HTTPConnection(host, port, timeout=10, source_address=("127.0.0.251", 0))
    keep.request("GET", shot, headers=bearer(latest()))
    keep.getresponse().read()
    # the socket's side of every connection to it, open
    count = lambda: tcp_count(local=(host, port), states=LIVE_TCP_STATES)
    before = count()
    most = Most(count)
    flood_started = time.monotonic()
    held, refused = flood(addr, admission, shot, [f"127.0.1.{n}" for n in range(1, sources + 1)], per_source_n)
    built_s = round(time.monotonic() - flood_started, 1)
    fetched, failed_fetches, peak_sampled = 0, 0, 0
    renders_at_start = latest.renders
    started = time.monotonic()
    next_fetch = started
    while (left := hold_s - (time.monotonic() - started)) > 0:
        time.sleep(min(left, 0.5))
        peak_sampled = max(peak_sampled, cgroup_value(frames_cgroup, "memory.current") or 0)
        if time.monotonic() >= next_fetch:
            next_fetch = time.monotonic() + 3
            try:
                keep.request("GET", shot, headers=bearer(latest()))
                resp = keep.getresponse()
                body = resp.read()
                fetched += int(resp.status == 200 and jpeg_size(body) is not None)
                failed_fetches += int(resp.status not in (200, 404))
            except (OSError, http.client.HTTPException):
                failed_fetches += 1
                keep.close()
    renders = latest.renders - renders_at_start
    most_open = most.close()
    latest.close()
    for s in held:
        s.close()
    keep.close()
    viewer.close()
    peak = cgroup_value(frames_cgroup, "memory.peak") or peak_sampled
    oom = cgroup_value(frames_cgroup, "memory.events", "oom_kill")
    agent_peak = cgroup_value(agent_cgroup_of(frames_cgroup), "memory.peak")
    pids_after = read_procs(frames_cgroup)
    # a report written after the flood, over the window that held it
    time.sleep(settle_s)
    rate_after, _ = report_rate(os.path.join(out_dir, "report.json"))
    restarts_after = last_sample(os.path.join(out_dir, "samples.jsonl")).get("frames_restarts")
    problems += flood_problems(len(held), refused, floor, before, most_open, built_s)
    problems += bound_problems(limit=limit, peak=peak, oom=oom, pids=(pids, pids_after),
                               restarts=(restarts, restarts_after), renders=renders, fetched=fetched,
                               rates=(rate_before, rate_after), ratio=rate_ratio)
    ratio = round(rate_after / rate_before, 4) if rate_before and rate_after is not None else None
    return {"ok": not problems, "problems": problems, "held": len(held), "refused": refused, "floor": floor,
            "open": [before, most_open], "built_s": built_s,
            "memory_peak": peak, "memory_max": limit, "renders": renders, "fetched": fetched,
            "failed_fetches": failed_fetches, "rate": [rate_before, rate_after], "rate_ratio": ratio,
            "rate_ratio_pass": rate_ratio, "agent_memory_peak": agent_peak}


def agent_cgroup_of(frames_cgroup):
    """The agent's own cgroup (the unit's DelegateSubgroup, `agent`) beside the module's."""
    return os.path.join(os.path.dirname(os.path.dirname(frames_cgroup)), "agent")


# /proc/net/tcp states that hold a socket open: established, SYN received, FIN-WAIT-1 (data still
# queued), close-wait, last-ack, closing. TIME-WAIT and FIN-WAIT-2 hold no buffer.
LIVE_TCP_STATES = {"01", "03", "04", "08", "09", "0B"}


def tcp_addr(hex_addr):
    """`0100007F:01BB` in /proc/net/tcp as ("127.0.0.1", 443)."""
    ip, port = hex_addr.split(":")
    return socket.inet_ntoa(struct.pack("<I", int(ip, 16))), int(port, 16)


def tcp_count(local=None, remote=None, states=LIVE_TCP_STATES, table="/proc/net/tcp"):
    """IPv4 TCP sockets in `states` whose local address is `local` or whose peer is `remote`
    (each (ADDR, PORT); either may be None)."""
    count = 0
    with open(table) as handle:
        next(handle)
        for line in handle:
            fields = line.split()
            if fields[3] not in states:
                continue
            if (local and tcp_addr(fields[1]) == local) or (remote and tcp_addr(fields[2]) == remote):
                count += 1
    return count


def front_sockets(front, place, table="/proc/net/tcp"):
    """The front's open sockets: those on `front` (its viewers') and those to `place` (its side
    of each relay to the frame socket), both "ADDR:PORT"."""
    return tcp_count(local=split_addr(front), remote=split_addr(place), table=table)


def frames_bound_front_case(front, place, admission, frames_cgroup, out_dir, hold_s=25.0, sources=40, per_source_n=72,
                            settle_s=6.0, drain_s=35.0, rate_ratio=BOUND_RATE_RATIO, floor=FRONT_FLOOR):
    """The frames-bound case through the IPv4 front (frames-bound-front)."""
    problems = []
    fds = raise_descriptors()
    if fds < sources * per_source_n + 256:
        return {"ok": False, "problems": [f"this process may open {fds} files, the flood needs more"]}
    agent_cg = agent_cgroup_of(frames_cgroup)
    agent_limit = cgroup_value(agent_cg, "memory.max")
    limit = cgroup_value(frames_cgroup, "memory.max")
    pids = read_procs(frames_cgroup)
    restarts = last_sample(os.path.join(out_dir, "samples.jsonl")).get("frames_restarts")
    rate_before, _ = report_rate(os.path.join(out_dir, "report.json"))
    if agent_limit is None:
        problems.append("the agent's own cgroup has no memory.max")
    viewer = Ws(None, admission.first(), source="127.0.0.250", front=front)
    hello = viewer.recv(30)
    grant = next_grant(viewer, 60)
    if grant is None:
        viewer.close()
        return {"ok": False, "problems": problems + ["no render with an image before the flood"]}
    shot = hello["shot"]
    latest = Latest(viewer, grant)
    keep = front.connect("127.0.0.251")
    get_image(keep, front.host, shot, latest)
    before = front_sockets(front.addr, place)
    # the front's side of every viewer's connection, open
    viewers = lambda: tcp_count(local=split_addr(front.addr))
    viewers_before = viewers()
    most = Most(viewers)
    flood_started = time.monotonic()
    stalled, sockets, refused = front_flood(front, admission, shot, [f"127.0.2.{n}" for n in range(1, sources + 1)],
                                            per_source_n)
    held = stalled + [ws.sock for ws in sockets]
    built_s = round(time.monotonic() - flood_started, 1)
    fetched, failed_fetches = 0, 0
    renders_at_start = latest.renders
    started = time.monotonic()
    next_fetch = started
    while (left := hold_s - (time.monotonic() - started)) > 0:
        time.sleep(min(left, 0.5))
        if time.monotonic() >= next_fetch:
            next_fetch = time.monotonic() + 3
            try:
                status = get_image(keep, front.host, shot, latest, tries=1)
                fetched += int(status == 200)
                failed_fetches += int(status not in (200, 404))
            except (OSError, ValueError, IndexError):
                failed_fetches += 1
                keep.close()
                keep = front.connect("127.0.0.251")
    renders = latest.renders - renders_at_start
    most_open = most.close()
    # The relays the flood stalled end at the write deadline, though their sockets stay open here;
    # its admitted sockets stall nothing, and end with these.
    for ws in sockets:
        ws.close()
    until = time.monotonic() + drain_s
    while (after := front_sockets(front.addr, place)) > before and time.monotonic() < until:
        time.sleep(1)
    drained_s = round(time.monotonic() - started, 1)
    agent_peak = cgroup_value(agent_cg, "memory.peak")
    agent_oom = cgroup_value(agent_cg, "memory.events", "oom_kill")
    peak = cgroup_value(frames_cgroup, "memory.peak")
    oom = cgroup_value(frames_cgroup, "memory.events", "oom_kill")
    latest.close()
    for s in held:
        s.close()
    keep.close()
    viewer.close()
    pids_after = read_procs(frames_cgroup)
    time.sleep(settle_s)
    rate_after, _ = report_rate(os.path.join(out_dir, "report.json"))
    restarts_after = last_sample(os.path.join(out_dir, "samples.jsonl")).get("frames_restarts")
    problems += flood_problems(len(held), refused, floor, viewers_before, most_open, built_s)
    problems += front_problems(agent_limit, agent_peak, agent_oom, (before, after))
    problems += bound_problems(limit=limit, peak=peak, oom=oom, pids=(pids, pids_after),
                               restarts=(restarts, restarts_after), renders=renders, fetched=fetched,
                               rates=(rate_before, rate_after), ratio=rate_ratio)
    ratio = round(rate_after / rate_before, 4) if rate_before and rate_after is not None else None
    return {"ok": not problems, "problems": problems, "held": len(held), "refused": refused, "floor": floor,
            "open": [viewers_before, most_open], "built_s": built_s,
            "agent_memory_peak": agent_peak, "agent_memory_max": agent_limit,
            "front_sockets": [before, after], "drained_s": drained_s, "tcp_rmem": tcp_rmem(),
            "memory_peak": peak, "memory_max": limit, "renders": renders, "fetched": fetched,
            "failed_fetches": failed_fetches, "rate": [rate_before, rate_after], "rate_ratio": ratio,
            "rate_ratio_pass": rate_ratio}


def tcp_rmem():
    """net.ipv4.tcp_rmem, whose middle value the agent's memory limit counts on."""
    try:
        with open("/proc/sys/net/ipv4/tcp_rmem") as handle:
            return [int(v) for v in handle.read().split()]
    except OSError:
        return None


def front_problems(limit, peak, oom, sockets):
    """What the front arm's measurements of the agent and its front say is wrong."""
    problems = []
    if limit is None or peak is None or peak >= limit:
        problems.append(f"the agent's memory peak {peak} reached its memory.max {limit}")
    if oom is None or oom:
        problems.append(f"{oom} OOM kills in the agent's cgroup")
    before, after = sockets
    if after > before:
        problems.append(f"the front holds {after} sockets after the write deadline, {before} before the flood")
    return problems


def restart_problems(limit):
    """What is wrong with the agent's own cgroup after the `agent` case's restart."""
    if limit != AGENT_MEMORY_MAX:
        return [f"the restarted agent's cgroup has memory.max {limit}, not {AGENT_MEMORY_MAX}"]
    return []


def bound_problems(limit, peak, oom, pids, restarts, renders, fetched, rates, ratio=BOUND_RATE_RATIO):
    """What the frames-bound case's measurements say is wrong."""
    problems = []
    if limit is not None and (peak is None or peak >= limit):
        problems.append(f"memory peak {peak} reached memory.max {limit}")
    if oom:
        problems.append(f"{oom} OOM kills in the frames cgroup")
    if pids[0] != pids[1] or not pids[1]:
        problems.append(f"the frame process changed: {pids[0]} then {pids[1]}")
    if restarts[0] != restarts[1]:
        problems.append(f"frames_restarts went from {restarts[0]} to {restarts[1]}")
    if renders == 0:
        problems.append("the viewer connected before the flood was sent no render during it")
    if fetched == 0:
        problems.append("the viewer fetched no image during the flood")
    before, after = rates
    if before is None or after is None or after < ratio * before:
        problems.append(f"the module's rate fell during the flood: {before} then {after} renders/s "
                        f"(at least {ratio} of it passes)")
    return problems


def view(argv):
    """`renders_agent_check.py viewer ADDR --seconds N [--want MS]`: one viewer as the page is,
    for a measured window. It fetches a tile's image when its sha256 changes, prints a line of
    counts every 10 s and the totals at the end."""
    p = argparse.ArgumentParser(prog="renders_agent_check.py viewer")
    p.add_argument("addr", metavar="ADDR:PORT")
    p.add_argument("--seconds", type=float, required=True)
    p.add_argument("--want", type=int, default=0, help="per_tile_ms to ask for (default: the host's)")
    p.add_argument("--admit-file", required=True, metavar="FILE",
                   help="the module's --frames-admit-file (renders_bench.sh: $OUT.admit.json)")
    opts = p.parse_args(argv)
    ws = Ws(opts.addr, Admission.from_file(opts.admit_file).first())
    hello = ws.recv(30) or {}
    if opts.want:
        ws.send({"type": "want", "per_tile_ms": opts.want})
    counts = {"renders": 0, "skipped": 0, "stats": 0, "images": 0, "image_failures": 0}
    shown = {}
    started = time.monotonic()
    printed = started
    try:
        while (left := opts.seconds - (time.monotonic() - started)) > 0:
            msg = ws.recv(min(left, 1.0))
            if msg and msg.get("type") == "stats":
                counts["stats"] += 1
            elif msg and msg.get("type") == "render":
                counts["renders"] += 1
                counts["skipped"] += msg.get("skipped", 0)
                tile = (msg["side"], msg["page"])
                if msg.get("ok") and shown.get(tile) != msg.get("sha256"):
                    status, _, body = fetch(opts.addr, hello["shot"], msg.get("grant"))
                    good = status == 200 and hashlib.sha256(body).hexdigest() == msg["sha256"]
                    counts["images" if good else "image_failures"] += 1
                    if good:
                        shown[tile] = msg["sha256"]
            if time.monotonic() - printed >= 10:
                printed = time.monotonic()
                print(json.dumps({"s": round(printed - started, 1), **counts}), flush=True)
    finally:
        ws.close()
    print(json.dumps({"s": round(time.monotonic() - started, 1), "done": True, **counts}), flush=True)
    return 0


class Agent:
    """One agent process, its messages read on a thread of their own."""

    def __init__(self, command, log):
        self.proc = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=log, text=True, bufsize=1)
        self.lines = queue.Queue()
        # The newest renders report read, for a wait that times out to say what the module
        # last reported (report_summary).
        self.last_report = None
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line:
                try:
                    msg = json.loads(line)
                    if isinstance(msg, dict) and is_report(msg):
                        self.last_report = msg
                    self.lines.put(msg)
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
                raise TimeoutError(f"{what}: nothing within {timeout} s; {report_summary(self.last_report)}")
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
        self.stop_problems = []
        self.admission = Admission()

    def fresh(self):
        for path in (self.opts.status, self.opts.teardown):
            if os.path.exists(path):
                os.unlink(path)

    def start(self, hold=None):
        self.fresh()
        extra = [f"--renders-arg=--hold-at={hold}"] if hold else []
        agent = Agent(self.opts.command + extra, self.log)
        try:
            hello = agent.next(lambda m: True, 120, "the hello")
        except BaseException:
            # No hello: the agent is still up, and every later case would fail on its name.
            self.stop_agent(agent)
            raise
        # The coordinator's scene follows a hello, and brings the admission keys.
        agent.send(self.admission.scene())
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
        group = census_of.out(["systemctl", "show", "-p", "ControlGroup", "--value", self.opts.unit]).strip()
        if not group:
            raise RuntimeError(f"{self.opts.unit} has no ControlGroup: its cgroups cannot be checked")
        return group

    def left(self, before, reaped, cgroups):
        time.sleep(0.5)
        after = census_of.census(self.opts)
        return {k: v for k, v in census_of.leftovers(self.opts, before, after, reaped, cgroups).items() if v}

    def stop_agent(self, agent):
        """End the agent; a module held outside its start's race is ended by stopping the unit.
        It runs in `finally` blocks, so it raises nothing: a failure is kept and fails the case
        that was running (`run_case`), and the agent's process is killed so no later case meets it."""
        try:
            if not agent.close(120):
                subprocess.run(["sudo", "systemctl", "stop", self.opts.unit], check=False)
                agent.proc.wait(timeout=180)
            census_of.wait_for(
                "the unit's end",
                lambda: census_of.unit_state(self.opts.unit) not in ("active", "deactivating", "activating"),
                180,
            )
        except Exception as error:
            self.stop_problems.append(f"stopping the agent: {type(error).__name__}: {error}")
            try:
                agent.proc.kill()
            except OSError:
                pass

    def run_case(self, name, body):
        started = time.monotonic()
        self.stop_problems = []
        try:
            row = body()
        except Exception as error:  # a case that cannot finish is a failed case
            row = {"ok": False, "error": f"{type(error).__name__}: {error}"}
        if self.stop_problems:
            row = {**row, "ok": False, "problems": [*row.get("problems", []), *self.stop_problems]}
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
                    self.opts.frames, self.admission, self.opts.pages, self.sides, self.opts.viewport, self.opts.timeout_s,
                    self.opts.frames_window_s)))
                rows.append(self.run_case("frames-serving", lambda: frames_serving_case(
                    agent, f"/sys/fs/cgroup{self.unit_cgroup()}/renders-harness/frames")))
                if self.opts.frames_bound:
                    frames_cgroup = f"/sys/fs/cgroup{self.unit_cgroup()}/renders-harness/frames"
                    rows.append(self.run_case("frames-bound", lambda: frames_bound_case(
                        self.opts.frames, self.admission, frames_cgroup, os.path.dirname(self.opts.teardown),
                        rate_ratio=self.opts.bound_rate_ratio)))
                    if self.opts.front:
                        front = Front(self.opts.front, self.opts.front_name, self.opts.front_ca)
                        rows.append(self.run_case("frames-bound-front", lambda: frames_bound_front_case(
                            front, self.opts.front_place, self.admission, frames_cgroup,
                            os.path.dirname(self.opts.teardown),
                            rate_ratio=self.opts.bound_rate_ratio)))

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
                agent.next(is_report, 30, "a report after a further order (the agent keeps reporting)")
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
            self.stop_problems = []
            self.stop_agent(agent)
        if self.stop_problems:
            # no case is left to carry them
            row = {"case": "stop-agent", "ok": False, "problems": self.stop_problems}
            print(json.dumps(row), flush=True)
            rows.append(row)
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

    def agent_restart(self):
        """The `agent` case."""
        agent, _ = self.start()
        try:
            agent.send(order(True))
            reached = self.stage("running")
            unit_cg = f"/sys/fs/cgroup{self.unit_cgroup()}"
            # the unit is delegated to this user, so it may make a cgroup in it
            os.makedirs(os.path.join(unit_cg, "renders-leftover"), exist_ok=True)
            os.kill(reached["pid"], signal.SIGKILL)
            agent.proc.wait(timeout=180)
            census_of.wait_for(
                "the unit's end",
                lambda: census_of.unit_state(self.opts.unit) not in ("active", "deactivating", "activating"),
                180,
            )
            kept = os.path.isdir(unit_cg)
        finally:
            if agent.alive():
                self.stop_agent(agent)
        try:
            agent, _ = self.start()
        except Exception as error:  # the start that must succeed
            return {"ok": False, "problems": [f"the next start failed: {error}"], "unit_cgroup_kept": kept}
        try:
            limit = cgroup_value(f"/sys/fs/cgroup{self.unit_cgroup()}/agent", "memory.max")
            problems = restart_problems(limit)
            return {"ok": not problems, "problems": problems, "unit_cgroup_kept": kept, "memory_max": limit}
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
            left = self.left(before, reaped, [unit_cg])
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
    p.add_argument("--stages", default="start,cgroups,replays,netpool-starting,netpool,serve-starting,serve,engines-starting,"
                                       "engines,workers,running,running:TERM")
    p.add_argument("--port", action="append", default=[], metavar="ADDR:PORT")
    p.add_argument("--frames", default="", metavar="ADDR:PORT",
                   help="the module's plain frame socket listener: run the frames case")
    p.add_argument("--frames-window-s", type=float, default=5.0,
                   help="seconds over which the frames case counts render messages, before and after want")
    p.add_argument("--viewport", default="1280x720")
    p.add_argument("--bound-rate-ratio", type=float, default=BOUND_RATE_RATIO,
                   help="the frames-bound case's least ratio of the rate after the flood to the rate before")
    p.add_argument("--frames-bound", action="store_true",
                   help="with --frames: run the frames-bound case (a minute of flood from loopback)")
    p.add_argument("--front", default="", metavar="ADDR:PORT",
                   help="with --frames-bound: the agent's IPv4 front; run the frames-bound-front case")
    p.add_argument("--front-place", default="", metavar="ADDR:PORT",
                   help="the frame socket's listener behind the front (the module's proxied listener)")
    p.add_argument("--front-name", default="", help="the frame socket's launch name, for the front")
    p.add_argument("--front-ca", default="", help="the certificate the front's place presents")
    p.add_argument("--state-dir", default="")
    p.add_argument("--vm-dir", default="")
    p.add_argument("--runtime-vm-dir", default="", help="the runtime directory's vm/: each VM's runtime directory")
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
    if opts.front and not (opts.front_place and opts.front_name and opts.front_ca and opts.frames_bound):
        p.error("--front needs --front-place, --front-name, --front-ca and --frames-bound")
    unknown = set(opts.cases.split(",")) - {"running", "held", "kill", "agent"}
    if unknown:
        p.error(f"no case {', '.join(sorted(unknown))}")
    return opts


def main(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv[:1] == ["viewer"]:
        return view(argv[1:])
    opts = parse(argv)
    check = Check(opts)
    cases = opts.cases.split(",")
    rows = []
    if "running" in cases:
        rows += check.running_cases()
    if "held" in cases:
        for stage in filter(None, opts.hold_stages.split(",")):
            rows.append(check.run_case(f"stop:{stage}", lambda s=stage: check.held_stop(s)))
    if "agent" in cases:
        if not opts.front:
            rows.append({"case": "agent", "ok": False, "problems": ["the agent case needs --front"]})
        else:
            rows.append(check.run_case("agent", check.agent_restart))
    if "kill" in cases:
        for entry in filter(None, opts.stages.split(",")):
            stage, _, signame = entry.partition(":")
            signame = signame or "KILL"
            rows.append(check.run_case(f"kill:{stage}:{signame}", lambda s=stage, g=signame: check.kill(s, g)))
    failed = [r["case"] for r in rows if not r.get("ok")] or (["no case ran"] if not rows else [])
    verdict = {"cases": len(rows), "failed": failed}
    print(json.dumps(verdict), flush=True)
    if failed:
        print(diagnostics(opts), file=sys.stderr, flush=True)
    if opts.out:
        with open(opts.out, "w") as handle:
            json.dump({"rows": rows, **verdict}, handle, indent=1)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
