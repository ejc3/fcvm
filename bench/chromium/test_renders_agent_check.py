#!/usr/bin/env python3
"""renders_agent_check.py without a host: its messages against the ones the Rust side
serialises and parses (renders_agent_protocol.jsonl, pinned by the agent's
`the_host_checks_recorded_messages_are_this_builds`), its reading of an agent's output
against a stand-in agent process, its arguments, and renders_bench.sh's agent command line.
"""

import base64
import contextlib
import hashlib
import hmac
import inspect
import io
import json
import os
import socket
import struct
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import renders_agent_check as check  # noqa: E402

with open(os.path.join(HERE, "renders_agent_protocol.jsonl")) as handle:
    RECORDED = [json.loads(line) for line in handle if line.strip()]
HELLO, REPORT, ORDERS = RECORDED[0], RECORDED[1], RECORDED[2:]

STAND_IN = textwrap.dedent('''
    import json, sys
    hello, report, early = sys.argv[1], sys.argv[2], sys.argv[3] == "early"
    print(hello, flush=True)
    if early:
        print(report, flush=True)
    for line in sys.stdin:
        msg = json.loads(line)
        if msg.get("type") == "renders":
            print(report, flush=True)
''')


class Messages(unittest.TestCase):
    def test_the_orders_are_the_ones_the_agent_parses(self):
        self.assertEqual(json.loads(check.order(True)), ORDERS[0])
        self.assertEqual(json.loads(check.order(True, check.OVERLAY)), ORDERS[1])
        self.assertEqual(json.loads(check.order(False)), ORDERS[2])

    def test_the_agents_hello_is_read_as_it_is_sent(self):
        self.assertEqual(check.hello_problems(HELLO, 2), [])
        self.assertIn("1 pages, not 2", " ".join(check.hello_problems(
            {**HELLO, "renders": {**HELLO["renders"], "pages": HELLO["renders"]["pages"][:1]}}, 2)))
        self.assertEqual(check.hello_problems({**HELLO, "renders": None}, 2), ["the hello carries no renders"])
        no_kernel = {**HELLO, "renders": {**HELLO["renders"], "build": {"viewport": "1280x720"}}}
        self.assertIn("kernel", " ".join(check.hello_problems(no_kernel, 2)))
        self.assertTrue(check.hello_problems(REPORT, 2))

    def test_a_report_with_renders_on_each_side(self):
        self.assertTrue(check.is_report(REPORT))
        self.assertFalse(check.is_report(HELLO))
        self.assertTrue(check.rendered(REPORT, ["fcvm", "kitesurf"]))
        none = json.loads(json.dumps(REPORT))
        none["sides"]["kitesurf"]["done"] = 0
        self.assertFalse(check.rendered(none, ["fcvm", "kitesurf"]))
        self.assertTrue(check.rendered(none, ["fcvm"]))
        self.assertFalse(check.rendered({"type": "renders", "at": 1}, ["fcvm"]))

    def test_the_injected_files(self):
        band = '<div id="fcvm-overlay">agent check</div>'
        style = "<style>html{transform:perspective(900px) rotateY(20deg);transform-origin:50% 0}</style>"
        self.assertEqual(check.inject_problems(style + band, band), [])
        self.assertEqual(check.inject_problems(band, band), ["the fcvm side's file holds no transform"])
        self.assertEqual(check.inject_problems(style + band, style + band),
                         ["the kitesurf side's file holds the Chromium-only transform"])
        self.assertEqual(len(check.inject_problems("", "")), 3)


class Census(unittest.TestCase):
    """What the census reads of the reaper's report (teardown.json)."""

    def test_a_socket_the_reaper_left_is_counted(self):
        import argparse
        opts = argparse.Namespace(port=[], data_dir="", snapshot_tag="", run_dir="/nonexistent/run")
        empty = {"processes": {}, "namespaces": set(), "states": set(), "vms": set(),
                 "runtime_vms": set(), "pages": 0}
        clean = {"cgroups_left": [], "resources_left": 0, "sockets_left": 0, "run_dir_left": False}
        left = check.census_of.leftovers(opts, empty, empty, clean, [])
        self.assertEqual(left["reaper"], [])
        left = check.census_of.leftovers(opts, empty, empty, {**clean, "sockets_left": 2}, [])
        self.assertEqual(left["reaper"], ["sockets_left=2"])


def tiny_jpeg(width, height):
    """A JPEG's start and frame header: enough for jpeg_size."""
    return (b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00"
            + b"\xff\xc0\x00\x11\x08" + struct.pack(">HH", height, width) + b"\x03" + b"\x00" * 9
            + b"\xff\xd9")


class StandInFrames:
    """The frame socket as fleet/PROTOCOL.md "The frame socket" describes it, small: the
    admission it needs first, a hello, renders of every tile held to each connection's want with a
    grant each, the images for those, one socket a viewer, and 8 connections at most (the source
    being loopback for all of them). `holes` names the checks it does not make."""

    def __init__(self, pages, size=(1280, 720), per_source=8, missing_first=(), wrong_hash=False, hold_s=None,
                 no_images=False, fail_with=None, render_s=0.0, holes=(), renders=None):
        import socketserver
        self.admission, self.holes = check.Admission(), holes
        # with renders, a socket is sent that many and no more
        self.renders = renders
        # of each grant unused, its socket and image; of each viewer, its socket
        self.grants, self.viewers = {}, {}
        self.pages = pages
        # with hold_s, an image connection answers every request it is sent (keep-alive) and is
        # reset after hold_s seconds, as the frame socket's write deadline resets a stalled one
        self.hold_s = hold_s
        # with no_images, every image is gone by the time it is asked for (a 404)
        self.no_images = no_images
        # with fail_with, every render fails with that error and carries no image
        self.fail_with = fail_with
        # with render_s, each tile renders once in that many seconds at most, whatever a
        # connection wants: a module slower than the want
        self.render_s = render_s
        self.size = size
        self.per_source = per_source
        self.missing_first = set(missing_first)
        self.wrong_hash = wrong_hash
        self.bodies = {}
        self.open = 0
        self.lock = threading.Lock()
        self.seq = 0
        stand_in = self

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                stand_in.serve(self.request)

        self.server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.addr = f"127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def stop(self):
        self.server.shutdown()
        self.server.server_close()

    def serve(self, sock):
        head = b""
        while b"\r\n\r\n" not in head:
            chunk = sock.recv(4096)
            if not chunk:
                return
            head += chunk
        line = head.split(b"\r\n")[0].decode()
        path = line.split()[1]
        if path == "/shot" and self.hold_s is not None:
            self.hold_images(sock, head)
            return
        if path == "/shot":
            tile, sha = self.redeem(head)
            if sha is None:
                sock.sendall(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            if tile in self.missing_first:
                self.missing_first.discard(tile)
                sock.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            body = self.bodies.get(sha)
            if body is None:
                sock.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                return
            if self.wrong_hash:
                body += b"!"
            sock.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: "
                         + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
            return
        key = [l.split(b":", 1)[1].strip() for l in head.split(b"\r\n") if l.lower().startswith(b"sec-websocket-key")][0]
        with self.lock:
            if self.open >= self.per_source:
                body = json.dumps({"error": "too many connections from this address"}).encode()
                sock.sendall(b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\n"
                             b"Content-Length: " + str(len(body)).encode() + b"\r\n\r\n" + body)
                return
            self.open += 1
        try:
            accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            sock.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                         b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
            self.run(sock)
        except OSError:
            pass
        finally:
            with self.lock:
                self.open -= 1

    def redeem(self, head):
        """The tile and sha256 the request's grant opens, or (None, None)."""
        auth = [l.split(b" ", 2)[2].decode() for l in head.split(b"\r\n") if l.startswith(b"Authorization: Bearer ")]
        grant = auth[0] if auth else None
        with self.lock:
            given = self.grants.get(grant)
            if given is None:
                anyway = next(iter(self.bodies)) if "grant" in self.holes else None
                return None, anyway
            if "used" not in self.holes:
                del self.grants[grant]
        return given[1:]

    def admitted(self, sock):
        """The viewer a socket's first message names with a good admission, or None."""
        sock.settimeout(0.3)
        try:
            data = sock.recv(4096)
        except socket.timeout:
            return None
        try:
            n, at = data[1] & 0x7F, 2
            if n == 126:
                n, at = struct.unpack(">H", data[2:4])[0], 4
            mask, payload = data[at:at + 4], data[at + 4:at + 4 + n]
            signed, mac = json.loads(bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))["admit"].rsplit(".", 1)
            _, expiry, viewer = signed.split(".", 2)
        except (ValueError, KeyError, IndexError):
            return None
        good = base64.urlsafe_b64encode(hmac.new(self.admission.key, signed.encode(), hashlib.sha256).digest())
        return viewer if mac == good.decode().rstrip("=") and int(expiry) > time.time() else None

    def close(self, sock):
        sock.sendall(b"\x88\x02" + struct.pack(">H", 1008))

    def hold_images(self, sock, data):
        def reset():
            try:
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        timer = threading.Timer(self.hold_s, reset)
        timer.start()
        try:
            while True:
                while b"\r\n\r\n" not in data:
                    chunk = sock.recv(4096)
                    if not chunk:
                        return
                    data += chunk
                head, data = data.split(b"\r\n\r\n", 1)
                _, sha = self.redeem(head)
                if sha is None:
                    sock.sendall(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                    continue
                body = self.bodies.get(sha)
                if body is None:
                    sock.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                    continue
                sock.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: "
                             + str(len(body)).encode() + b"\r\n\r\n" + body)
        except OSError:
            pass
        finally:
            timer.cancel()

    def send(self, sock, obj):
        data = json.dumps(obj).encode()
        n = len(data)
        head = bytes([0x81]) + (bytes([n]) if n < 126 else bytes([126]) + struct.pack(">H", n))
        sock.sendall(head + data)

    def run(self, sock):
        viewer = self.admitted(sock)
        if viewer is None and "socket" not in self.holes:
            self.close(sock)
            return
        with self.lock:
            older, self.viewers[viewer] = self.viewers.get(viewer), sock
        if older is not None and "older" not in self.holes:
            self.end_grants(older)
            with contextlib.suppress(OSError):
                self.close(older)
                older.shutdown(socket.SHUT_RDWR)
        try:
            self.serve_viewer(sock)
        finally:
            self.end_grants(sock)

    def end_grants(self, sock):
        if "ended" not in self.holes:
            with self.lock:
                self.grants = {g: v for g, v in self.grants.items() if v[0] is not sock}

    def serve_viewer(self, sock):
        self.send(sock, {"type": "hello", "v": 1, "pages": self.pages, "sides": ["fcvm", "kitesurf"],
                         "shot": "/shot"})
        per_tile = 0.5
        last, sent = {}, 0
        sock.settimeout(0.01)
        tiles = [(s, p["id"]) for s in ("fcvm", "kitesurf") for p in self.pages]
        if self.render_s:
            # the tiles' renders spread over render_s, as a module's are
            start = time.monotonic()
            last = {t: start - self.render_s + i * self.render_s / len(tiles) for i, t in enumerate(tiles)}
        while True:
            try:
                data = sock.recv(4096)
                if not data:
                    return
                if data[0] & 0x0F == 8:
                    return
                n = data[1] & 0x7F
                mask, payload = data[2:6], data[6:6 + n]
                msg = json.loads(bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))
                if msg.get("type") == "want":
                    per_tile = max(0.1, msg["per_tile_ms"] / 1000)
            except socket.timeout:
                pass
            except ValueError:
                return  # a frame this small server does not take: the flood's oversized one
            now = time.monotonic()
            for side, page in tiles:
                if self.renders is not None and sent >= self.renders:
                    break
                if now - last.get((side, page), 0) >= max(per_tile, self.render_s):
                    sent += 1
                    last[(side, page)] = now
                    with self.lock:
                        self.seq += 1
                        seq = self.seq
                        body = tiny_jpeg(*self.size) + str(seq).encode()
                        sha = hashlib.sha256(body).hexdigest()
                        if not self.no_images:
                            self.bodies[sha] = body
                    if self.fail_with:
                        self.send(sock, {"type": "render", "side": side, "page": page, "seq": seq, "at": 1,
                                         "ms": 300.0, "ok": False, "error": self.fail_with,
                                         "level": 1, "skipped": 0})
                        continue
                    grant = f"v1.{int(time.time()) + 60}.image.{seq}.{os.urandom(32).hex()}"
                    with self.lock:
                        self.grants[grant] = (sock, (side, page), sha)
                    self.send(sock, {"type": "render", "side": side, "page": page, "seq": seq, "at": 1,
                                     "ms": 300.0, "ok": True, "sha256": sha,
                                     # with hold_s one image unread is said to stall its connection
                                     "bytes": check.STALLS + 1 if self.hold_s is not None else len(body),
                                     "level": 1, "skipped": 0, "grant": grant})


class FramesCase(unittest.TestCase):
    PAGES = [{"id": "example.com", "url": "https://example.com/"},
             {"id": "news.example.org-front", "url": "https://news.example.org/front"}]

    def stand_in(self, **kw):
        frames = StandInFrames(self.PAGES, **kw)
        self.addCleanup(frames.stop)
        return frames

    def run_case(self, frames, viewport="1280x720"):
        return check.frames_case(frames.addr, frames.admission, 2, ["fcvm", "kitesurf"], viewport, 20, window_s=1.0)

    def test_a_frame_socket_as_documented_passes(self):
        # a busy tile's first image already gone is tried again at its next render
        row = self.run_case(self.stand_in(missing_first=[("fcvm", "example.com")]))
        self.assertEqual(row["problems"], [])
        self.assertTrue(row["ok"])
        self.assertEqual((row["tiles"], row["held"]), (4, 8))
        self.assertLess(row["rate"][1], row["rate"][0] / 2)

    def test_a_module_slower_than_the_want_still_has_its_rate_lowered(self):
        # 4 tiles rendering once in 4 s each, 1 a second: above the 5 s want's cap of 0.8 a
        # second by a fifth only, so that want did not halve the rate (#2760)
        frames = self.stand_in(render_s=4.0)
        row = check.frames_case(frames.addr, frames.admission, 2, ["fcvm", "kitesurf"], "1280x720", 20, window_s=8.0)
        self.assertEqual(row["problems"], [])
        self.assertGreater(row["rate"][0], 0)

    def test_images_of_another_size_are_caught(self):
        row = self.run_case(self.stand_in(size=(800, 600)))
        self.assertFalse(row["ok"])
        self.assertIn("images not of 1280x720", " ".join(row["problems"]))

    def test_a_socket_without_the_per_source_limit_is_caught(self):
        row = self.run_case(self.stand_in(per_source=1000))
        self.assertFalse(row["ok"])
        self.assertIn("no 503", " ".join(row["problems"]))

    def test_a_socket_that_refuses_too_soon_is_caught(self):
        row = self.run_case(self.stand_in(per_source=4))
        self.assertIn("refused after 4 connections, not 8", " ".join(row["problems"]))

    def test_an_image_whose_hash_is_not_its_renders_is_caught(self):
        row = self.run_case(self.stand_in(wrong_hash=True))
        self.assertIn("sha256 is not its render's", " ".join(row["problems"]))

    def test_a_socket_that_gives_anything_without_an_admission_or_a_grant_is_caught(self):
        for hole, words in (("socket", "a socket with an expired admission was served"),
                            ("grant", "an image with no grant answered 200"),
                            ("used", "an image with a used grant answered 200"),
                            ("older", "a viewer's older socket was left open"),
                            ("ended", "a closed socket's grant answered 200")):
            with self.subTest(hole=hole):
                frames = self.stand_in(holes=(hole,))
                found = " ".join(check.admission_problems(frames.addr, frames.admission, "/shot", wait=1.0))
                self.assertIn(words, found)
        frames = self.stand_in()
        self.assertEqual(check.admission_problems(frames.addr, frames.admission, "/shot", wait=1.0), [])

    def test_a_check_that_was_given_no_grant_to_check_with_fails(self):
        # the first socket needs three: the used one, the mixed one and the one it holds as it closes
        none = "no grant arrived, or none opened an image: the refusals cannot be checked"
        last = "no grant arrived to hold past its socket's end: that refusal cannot be checked"
        for renders, problem in ((0, none), (1, none), (2, last)):
            with self.subTest(renders=renders):
                frames = self.stand_in(renders=renders)
                self.assertEqual(check.admission_problems(frames.addr, frames.admission, "/shot", wait=1.0), [problem])
        frames = self.stand_in(renders=3)
        self.assertEqual(check.admission_problems(frames.addr, frames.admission, "/shot", wait=1.0), [])

    def test_an_admission_is_signed_as_the_coordinator_signs_it(self):
        # src/fleet/coord/admission.rs direct_token
        admission = check.Admission(bytes([7]) * 32)
        signed, mac = admission.first("v-1")["admit"].rsplit(".", 1)
        self.assertRegex(signed, r"^v1\.\d+\.v-1$")
        self.assertEqual(base64.urlsafe_b64decode(mac + "="), hmac.new(bytes([7]) * 32, signed.encode(), "sha256").digest())
        self.assertEqual(json.loads(admission.scene())["admit_keys"], ["07" * 32])
        # its own viewer each time, and no key of the check's in what a viewer sends
        self.assertNotEqual(admission.first()["admit"].split(".")[2], admission.first()["admit"].split(".")[2])

    def test_the_viewer_command_counts_what_it_was_sent(self):
        frames = self.stand_in()
        out = io.StringIO()
        with tempfile.NamedTemporaryFile("w") as keys, contextlib.redirect_stdout(out):
            json.dump([frames.admission.key.hex()], keys)
            keys.flush()
            self.assertEqual(check.main(["viewer", frames.addr, "--seconds", "1.5", "--want", "200",
                                         "--admit-file", keys.name]), 0)
        last = json.loads(out.getvalue().splitlines()[-1])
        self.assertTrue(last["done"])
        self.assertGreater(last["renders"], 0)
        self.assertGreater(last["stats"] + last["renders"], 0)
        self.assertGreater(last["images"], 0)
        self.assertEqual(last["image_failures"], 0)

    def test_the_flood_is_held_and_judged(self):
        frames = self.stand_in(per_source=1000, hold_s=10.0)
        with tempfile.TemporaryDirectory() as tmp:
            cg = os.path.join(tmp, "frames")
            os.makedirs(cg)
            for name, text in (("memory.max", "536870912"), ("memory.current", "1000"),
                               ("memory.peak", "2000"), ("memory.events", "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0"),
                               ("cgroup.procs", "4242\n")):
                with open(os.path.join(cg, name), "w") as handle:
                    handle.write(text)
            with open(os.path.join(tmp, "samples.jsonl"), "w") as handle:
                handle.write(json.dumps({"frames_restarts": 0}) + "\n")
            with open(os.path.join(tmp, "report.json"), "w") as handle:
                json.dump({"at": 1, "sides": {"fcvm": {"renders_per_s": 40.0}, "kitesurf": {"renders_per_s": 30.0}}}, handle)
            row = check.frames_bound_case(frames.addr, frames.admission, cg, tmp, hold_s=4.0, sources=2, per_source_n=6, settle_s=0,
                                          floor=8)
        self.assertEqual(row["problems"], [])
        self.assertTrue(row["ok"])
        self.assertEqual(row["held"], 12)
        self.assertEqual((row["rate_ratio"], row["rate_ratio_pass"]), (1.0, check.BOUND_RATE_RATIO))
        self.assertGreater(row["renders"], 0)
        self.assertGreater(row["fetched"], 0)

    def test_the_floods_verdict_names_each_failure(self):
        good = dict(limit=100, peak=50, oom=0, pids=(["1"], ["1"]), restarts=(0, 0), renders=3, fetched=1,
                    rates=(10.0, 9.8))
        self.assertEqual(check.bound_problems(**good), [])
        for change, words in ((dict(peak=100), "reached memory.max"), (dict(oom=1), "OOM"),
                              (dict(pids=(["1"], ["2"])), "frame process changed"),
                              (dict(restarts=(0, 1)), "frames_restarts"), (dict(renders=0), "no render"),
                              (dict(fetched=0), "no image"), (dict(rates=(10.0, 9.6)), "rate fell")):
            self.assertIn(words, " ".join(check.bound_problems(**{**good, **change})), change)

    def cgroups(self, tmp, agent_max="3221225472", agent_peak="400000000", agent_oom="0"):
        """The frames cgroup and the agent's own beside the module's, as files."""
        frames = os.path.join(tmp, "unit", "renders-harness", "frames")
        agent = os.path.join(tmp, "unit", "agent")
        os.makedirs(frames)
        os.makedirs(agent)
        files = {frames: (("memory.max", "1342177280"), ("memory.current", "1000"), ("memory.peak", "2000"),
                          ("memory.events", "oom 0\noom_kill 0"), ("cgroup.procs", "4242\n")),
                 agent: (("memory.max", agent_max), ("memory.peak", agent_peak),
                         ("memory.events", f"oom 0\noom_kill {agent_oom}"))}
        for dir, pairs in files.items():
            for name, text in pairs:
                with open(os.path.join(dir, name), "w") as handle:
                    handle.write(text)
        with open(os.path.join(tmp, "samples.jsonl"), "w") as handle:
            handle.write(json.dumps({"frames_restarts": 0}) + "\n")
        with open(os.path.join(tmp, "report.json"), "w") as handle:
            json.dump({"at": 1, "sides": {"fcvm": {"renders_per_s": 40.0}, "kitesurf": {"renders_per_s": 30.0}}}, handle)
        return frames

    def test_the_front_arm_runs_its_flood_through_the_front_and_reads_the_agents_cgroup(self):
        # the stand-in in the front's place, plainly: the arm's connections all go to `front`; it
        # holds each image connection 6 s, then resets it, as the deadline would
        frames = self.stand_in(per_source=1000, hold_s=6.0)
        front = check.Front(frames.addr)
        with tempfile.TemporaryDirectory() as tmp:
            cg = self.cgroups(tmp)
            row = check.frames_bound_front_case(front, "127.0.0.1:9", frames.admission, cg, tmp, hold_s=3.0, sources=2,
                                                per_source_n=6, settle_s=0, drain_s=10.0, floor=12)
        self.assertEqual(row["problems"], [])
        self.assertEqual((row["held"], row["refused"]), (12, 0))
        self.assertGreaterEqual(row["open"][1] - row["open"][0], 12)
        self.assertLess(row["built_s"], check.WRITE_DEADLINE_S)
        self.assertEqual((row["agent_memory_peak"], row["agent_memory_max"]), (400000000, 3221225472))
        self.assertGreater(row["renders"], 0)
        self.assertGreater(row["fetched"], 0)
        # the direct arm records the agent's peak too
        with tempfile.TemporaryDirectory() as tmp:
            cg = self.cgroups(tmp)
            row = check.frames_bound_case(frames.addr, frames.admission, cg, tmp, hold_s=2.0, sources=1, per_source_n=4, settle_s=0,
                                          floor=1)
        self.assertEqual(row["agent_memory_peak"], 400000000)

    def test_an_empty_flood_fails_either_arm(self):
        frames = self.stand_in(per_source=1000, hold_s=6.0, no_images=True)
        with tempfile.TemporaryDirectory() as tmp:
            cg = self.cgroups(tmp)
            row = check.frames_bound_front_case(check.Front(frames.addr), "127.0.0.1:9", frames.admission, cg, tmp, hold_s=1.0,
                                                sources=2, per_source_n=6, settle_s=0, drain_s=1.0, floor=12)
        self.assertFalse(row["ok"])
        # its sockets, two a source
        self.assertEqual(row["held"], 4)
        self.assertIn("held 4 connections, under its floor of 12 (8 refused)", " ".join(row["problems"]))
        # the direct arm on a socket that holds nothing open
        frames = self.stand_in(per_source=1000)
        with tempfile.TemporaryDirectory() as tmp:
            cg = self.cgroups(tmp)
            row = check.frames_bound_case(frames.addr, frames.admission, cg, tmp, hold_s=1.0, sources=2, per_source_n=6, settle_s=0,
                                          floor=12)
        self.assertFalse(row["ok"])
        self.assertIn("by less than its floor of 12", " ".join(row["problems"]))

    def test_a_flood_that_did_not_fill_its_caps_fails(self):
        good = dict(held=2046, refused=834, floor=2046, before=2, most=2048, built_s=4.0)
        self.assertEqual(check.flood_problems(**good), [])
        for change, words in ((dict(held=0, refused=2880, most=2), "held 0 connections, under its floor of 2046 (2880 refused)"),
                              (dict(held=1500, refused=1380), "held 1500 connections, under its floor"),
                              (dict(most=2), "rose from 2 to at most 2"),
                              (dict(most=1000), "by less than its floor of 2046"),
                              (dict(built_s=20.0), "took 20.0 s to build, past the 20 s write deadline")):
            self.assertIn(words, " ".join(check.flood_problems(**{**good, **change})), change)

    def test_the_floors_are_the_caps_they_fill(self):
        root = os.path.join(HERE, "..", "..")
        def const(path, name):
            with open(os.path.join(root, path)) as handle:
                text = handle.read()
            return text[text.index(f"pub const {name}"):].split("=", 1)[1].split(";", 1)[0].strip()
        self.assertEqual(int(const("src/fleet/renders/wire.rs", "MAX_OPEN:")), check.FRAMES_MAX_OPEN)
        self.assertEqual(int(const("src/fleet/renders/frames.rs", "MAX_PER_SOURCE:")), check.SOCKETS_PER_SOURCE)
        self.assertEqual(int(const("src/fleet/renders/frames.rs", "MAX_CONNECTIONS:")), check.SOCKETS)
        self.assertEqual(const("src/fleet/renders/wire.rs", "SEND_BUFFER:"), "128 * 1024")
        self.assertEqual(const("src/fleet/agent/sni.rs", "MAX_RENDERS_RELAYED:"),
                         "crate::fleet::renders::wire::MAX_OPEN")
        self.assertEqual(check.FRONT_MAX_RENDERS_RELAYED, check.FRAMES_MAX_OPEN)
        self.assertEqual(const("src/fleet/renders/wire.rs", "WRITE_DEADLINE:"), "Duration::from_secs(20)")
        self.assertEqual((check.DIRECT_FLOOR, check.FRONT_FLOOR), (2006, 2046))
        self.assertEqual(const("src/fleet/agent/renders.rs", "AGENT_MEMORY_MAX:"), "3072 << 20")
        self.assertEqual(check.AGENT_MEMORY_MAX, 3072 << 20)
        # the default floods can reach them: 40 sources of 64 past each floor
        self.assertGreaterEqual(40 * 64, check.FRONT_FLOOR)

    def test_an_image_gone_between_two_reads_is_asked_for_again_with_the_latest_grant(self):
        # the tile has moved on from a's image by the time it is asked for
        client, server = socket.socketpair()
        grants, asked = ["a", "b"], []

        def serve():
            data = b""
            for answer in (b"404 Not Found\r\nContent-Length: 0\r\n\r\n", b"200 OK\r\nContent-Length: 2\r\n\r\nok"):
                while b"\r\n\r\n" not in data:
                    data += server.recv(4096)
                head, data = data.split(b"\r\n\r\n", 1)
                asked.append(head.decode())
                server.sendall(b"HTTP/1.1 " + answer)

        t = threading.Thread(target=serve, daemon=True)
        t.start()
        self.assertEqual(check.get_image(client, "x", "/shot", lambda: grants.pop(0)), 200)
        t.join(5)
        self.assertEqual(asked, [f"GET /shot HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {g}" for g in "ab"])
        client.close()
        server.close()

    def test_the_restarted_agent_must_have_its_limit(self):
        self.assertEqual(check.restart_problems(3072 << 20), [])
        self.assertIn("memory.max None", " ".join(check.restart_problems(None)))
        self.assertIn("memory.max 1342177280", " ".join(check.restart_problems(1342177280)))

    def test_the_front_arms_verdict_names_each_failure(self):
        self.assertEqual(check.front_problems(100, 50, 0, (3, 3)), [])
        for args, words in (((100, 100, 0, (3, 3)), "reached its memory.max"),
                            ((None, 50, 0, (3, 3)), "reached its memory.max"),
                            ((100, 50, 1, (3, 3)), "OOM"),
                            ((100, 50, None, (3, 3)), "OOM"),
                            ((100, 50, 0, (3, 4)), "4 sockets after the write deadline")):
            self.assertIn(words, " ".join(check.front_problems(*args)), args)

    def test_the_fronts_sockets_are_counted_from_the_tcp_table(self):
        # 10.0.0.5:443 is the front, 10.0.0.5:20217 the frame socket behind it
        table = (
            "  sl  local_address rem_address   st tx_queue rx_queue\n"
            "   0: 0500000A:01BB 00000000:0000 0A 00000000:00000000\n"  # its listener
            "   1: 0500000A:01BB 0101007F:9C40 01 00000000:00000000\n"  # a viewer's
            "   2: 0500000A:01BB 0201007F:9C41 04 00040000:00000000\n"  # reset not yet, data queued
            "   3: 0500000A:01BB 0301007F:9C42 06 00000000:00000000\n"  # time-wait
            "   4: 0500000A:01BB 0401007F:9C43 05 00000000:00000000\n"  # fin-wait-2
            "   5: 0500000A:A1B2 0500000A:4EF9 01 00000000:00000000\n"  # its side of a relay
            "   6: 0500000A:4EF9 0500000A:A1B2 01 00000000:00000000\n"  # the frame socket's side
            "   7: 0100007F:6F5E 0101007F:9C44 01 00000000:00000000\n"  # someone else's
        )
        with tempfile.NamedTemporaryFile("w", suffix=".tcp") as handle:
            handle.write(table)
            handle.flush()
            self.assertEqual(check.front_sockets("10.0.0.5:443", "10.0.0.5:20217", handle.name), 3)
        self.assertEqual(check.tcp_addr("0500000A:01BB"), ("10.0.0.5", 443))

    def test_the_hello_is_read_as_documented(self):
        hello = {"type": "hello", "v": 1, "pages": self.PAGES, "sides": ["fcvm", "kitesurf"],
                 "shot": "/shot"}
        self.assertEqual(check.frame_hello_problems(hello, 2), [])
        self.assertIn("2 pages in the hello, not 1", " ".join(check.frame_hello_problems(hello, 1)))
        self.assertTrue(check.frame_hello_problems(None, 2))
        self.assertEqual(check.jpeg_size(tiny_jpeg(1280, 720)), (1280, 720))
        self.assertIsNone(check.jpeg_size(b"not a jpeg"))


class FramesServing(unittest.TestCase):
    """The frames-serving case's verdict (#2193): the reports say the frame socket is down once
    its process is killed, name no URL then, and say it serves again from a new process."""

    def test_a_report_down_then_up_from_a_new_process_passes(self):
        down = ({"type": "renders", "serving": False}, 2.0, [])
        up = ({"type": "renders", "serving": True, "frame_url": "ws://192.0.2.1:1/frames"}, 3.0, ["12"])
        self.assertEqual(check.serving_problems(["11"], down, up), [])

    def test_an_agent_that_never_says_down_fails(self):
        problems = check.serving_problems(["11"], None, None)
        self.assertTrue(any("serving: false" in p for p in problems), problems)

    def test_each_failure_is_named(self):
        down = ({"serving": False, "frame_url": "ws://192.0.2.1:1/frames"}, check.SERVING_DOWN_S + 1, [])
        up = ({"serving": True}, check.SERVING_UP_S + 1, ["11"])
        problems = check.serving_problems(["11"], down, up)
        self.assertEqual(len(problems), 4, problems)
        self.assertEqual(len(check.serving_problems([], None, None)), 3)

    def test_the_case_kills_the_frame_process_and_reads_the_reports(self):
        """Against a stand-in agent whose reports go false then true, and a cgroup directory
        holding a process this test started."""
        with tempfile.TemporaryDirectory() as cg:
            victim = subprocess.Popen(["sleep", "60"])
            self.addCleanup(victim.kill)
            with open(os.path.join(cg, "cgroup.procs"), "w") as handle:
                handle.write(f"{victim.pid}\n")
            script = textwrap.dedent(f'''
                import json, os, time
                print(json.dumps({{"type": "renders", "serving": True}}), flush=True)
                time.sleep(0.5)
                print(json.dumps({{"type": "renders", "serving": False}}), flush=True)
                with open(os.path.join({cg!r}, "cgroup.procs"), "w") as handle:
                    handle.write("99999999\\n")
                time.sleep(0.5)
                print(json.dumps({{"type": "renders", "serving": True}}), flush=True)
                time.sleep(5)
            ''')
            agent = check.Agent([sys.executable, "-c", script], subprocess.DEVNULL)
            self.addCleanup(agent.proc.kill)
            time.sleep(0.2)
            row = check.frames_serving_case(agent, cg)
            self.assertTrue(row["ok"], row)
            self.assertEqual(victim.wait(timeout=5), -9)


class WsClient(unittest.TestCase):
    """The host check's WebSocket client against frames written to a socket by hand."""

    @staticmethod
    def frame(op, payload, fin=True):
        n = len(payload)
        head = bytes([(0x80 if fin else 0) | op])
        if n < 126:
            head += bytes([n])
        elif n < 1 << 16:
            head += bytes([126]) + struct.pack(">H", n)
        else:
            head += bytes([127]) + struct.pack(">Q", n)
        return head + payload

    def client(self):
        ours, theirs = socket.socketpair()
        self.addCleanup(ours.close)
        self.addCleanup(theirs.close)
        ws = check.Ws.__new__(check.Ws)
        ws.sock, ws.buf, ws.fragments = ours, b"", b""
        return ws, theirs

    def test_a_timeout_in_the_middle_of_a_frame_keeps_the_frames_place(self):
        """A frame cut by a timeout after its header, or after a first fragment, is read whole
        by the next call: the client must not take its payload for a header (#2160)."""
        ws, peer = self.client()
        body = json.dumps({"type": "stats", "at": 1, "pad": "x" * 300}).encode()
        whole = self.frame(1, body)
        peer.sendall(whole[:6])
        self.assertIsNone(ws.recv(0.05))
        peer.sendall(whole[6:])
        self.assertEqual(ws.recv(1.0)["at"], 1)
        first, rest = body[:100], body[100:]
        cont = self.frame(0, rest)
        peer.sendall(self.frame(1, first, fin=False) + cont[:4])
        self.assertIsNone(ws.recv(0.05))
        peer.sendall(cont[4:])
        self.assertEqual(ws.recv(1.0)["at"], 1)


class StandInAgent(unittest.TestCase):
    def agent(self, early=False):
        command = [sys.executable, "-c", STAND_IN, json.dumps(HELLO), json.dumps(REPORT),
                   "early" if early else "late"]
        agent = check.Agent(command, subprocess.DEVNULL)
        self.addCleanup(lambda: agent.close(5) or agent.proc.kill())
        return agent

    def test_no_report_before_the_first_order_and_one_after(self):
        agent = self.agent()
        self.assertEqual(agent.next(lambda m: True, 10, "the hello"), HELLO)
        self.assertIsNone(agent.quiet(check.is_report, 0.3))
        agent.send(check.order(True))
        self.assertEqual(agent.next(check.is_report, 10, "a report"), REPORT)
        self.assertTrue(agent.alive())
        self.assertTrue(agent.close(10))
        self.assertFalse(agent.alive())

    def test_an_early_report_is_caught(self):
        agent = self.agent(early=True)
        agent.next(lambda m: True, 10, "the hello")
        self.assertEqual(agent.quiet(check.is_report, 5), REPORT)

    def test_drained_messages_are_not_seen_by_a_later_wait(self):
        agent = self.agent(early=True)
        agent.next(lambda m: True, 10, "the hello")
        agent.next(check.is_report, 10, "the early report")
        agent.send(check.order(True))
        agent.next(check.is_report, 10, "a report")
        agent.drain()
        with self.assertRaises(TimeoutError):
            agent.next(check.is_report, 0.3, "nothing")

    def test_an_agent_that_exits_ends_a_wait(self):
        agent = check.Agent([sys.executable, "-c", "print('{\"type\": \"hello\"}')"], subprocess.DEVNULL)
        self.addCleanup(agent.close, 5)
        agent.next(lambda m: True, 10, "the hello")
        with self.assertRaises(RuntimeError):
            agent.next(check.is_report, 10, "a report")


class FailureDiagnostics(unittest.TestCase):
    """A failed case leaves the cause in the check's own output (#2760): a renders wait that
    times out names the module's last report, and the run prints the agent's log and the
    module's failed renders and logs."""

    def test_a_wait_that_times_out_names_the_last_report(self):
        command = [sys.executable, "-c", STAND_IN, json.dumps(HELLO), json.dumps(REPORT), "late"]
        agent = check.Agent(command, subprocess.DEVNULL)
        self.addCleanup(lambda: agent.close(5) or agent.proc.kill())
        agent.next(lambda m: True, 10, "the hello")
        agent.send(check.order(True))
        with self.assertRaises(TimeoutError) as raised:
            agent.next(lambda m: False, 1.0, "renders on every side")
        self.assertIn("last report: fcvm done 1 failed 0, kitesurf done 1 failed 0", str(raised.exception))

    def test_a_wait_with_no_report_says_so(self):
        self.assertEqual(check.report_summary(None), "no renders report")
        self.assertIn("withheld: no snapshot", check.report_summary({"type": "renders", "withheld": "no snapshot"}))

    def test_a_failed_run_prints_the_agents_log_and_the_modules_failures(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = os.path.join(tmp, "check")
            os.makedirs(os.path.join(out, "logs"))
            agent_log = os.path.join(tmp, "check.agent-check.log")
            with open(agent_log, "w") as handle:
                handle.write("".join(f"agent line {i}\n" for i in range(100)))
            with open(os.path.join(out, "renders.jsonl"), "w") as handle:
                handle.write(json.dumps({"side": "fcvm", "page": "example.com", "ok": True}) + "\n")
                handle.write(json.dumps({"side": "kitesurf", "page": "example.com", "ok": False,
                                         "stage": "navigate", "error": "the cause", "detail": {}}) + "\n")
            with open(os.path.join(out, "logs", "worker-fcvm-0.log"), "w") as handle:
                handle.write("a worker's traceback\n")
            opts = check.parse(["--unit", "u", "--status", "s", "--teardown", os.path.join(out, "teardown.json"),
                                "--run-dir", "r", "--pages", "1", "--log", agent_log, "--", "true"])
            text = check.diagnostics(opts)
        self.assertIn("agent line 99", text)
        self.assertNotIn("agent line 59\n", text)
        self.assertIn("kitesurf example.com stage=navigate error='the cause'", text)
        self.assertNotIn("fcvm example.com stage", text)
        self.assertIn("a worker's traceback", text)

    def test_main_prints_the_diagnostics_when_a_case_fails(self):
        opts = check.parse(["--unit", "u", "--status", "s", "--teardown", "/nonexistent/teardown.json",
                            "--run-dir", "r", "--pages", "1", "--cases", "running", "--", "true"])
        failing = [{"case": "renders", "ok": False}]
        err = io.StringIO()
        with mock.patch.object(check, "parse", return_value=opts), \
                mock.patch.object(check.Check, "running_cases", return_value=failing), \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
            self.assertEqual(check.main([]), 1)
        self.assertIn("the module's last failed renders", err.getvalue())

    def test_the_running_case_gives_every_frames_case_what_it_takes(self):
        opts = check.parse(["--unit", "u", "--status", "s", "--teardown", "t", "--run-dir", "r", "--pages", "1",
                            "--frames", "127.0.0.1:1", "--frames-bound", "--front", "127.0.0.1:2", "--front-place",
                            "127.0.0.1:3", "--front-name", "n", "--front-ca", "ca", "--", "true"])
        case, taken = check.Check(opts), {}
        def stand_in(name):
            real = getattr(check, name)
            def called(*args, **kwargs):
                taken[name] = inspect.signature(real).bind(*args, **kwargs).arguments
                return {"ok": True}
            return mock.patch.object(check, name, called)
        names = ("frames_case", "frames_serving_case", "frames_bound_case", "frames_bound_front_case")
        # the other cases fail: nothing answers
        agent = mock.Mock(next=mock.Mock(side_effect=TimeoutError), quiet=mock.Mock(return_value=None))
        with contextlib.ExitStack() as held, contextlib.redirect_stdout(io.StringIO()):
            for name in names:
                held.enter_context(stand_in(name))
            held.enter_context(mock.patch.object(check.census_of, "census", return_value={}))
            held.enter_context(mock.patch.object(check, "Front", lambda *a: a))
            for name, value in (("start", (agent, {})), ("unit_cgroup", "/u"), ("swept", {}), ("left", {})):
                held.enter_context(mock.patch.object(case, name, return_value=value))
            held.enter_context(mock.patch.object(case, "stop_agent"))
            rows = {r["case"]: r for r in case.running_cases()}
        for row in ("frames", "frames-serving", "frames-bound", "frames-bound-front"):
            self.assertTrue(rows[row]["ok"], rows[row])
        for name in names:
            if name != "frames_serving_case":
                self.assertIs(taken[name]["admission"], case.admission)

    def test_the_frames_case_names_a_failed_renders_error(self):
        frames = StandInFrames(FramesCase.PAGES, fail_with="Boom: the page")
        self.addCleanup(frames.stop)
        row = check.frames_case(frames.addr, frames.admission, 2, ["fcvm", "kitesurf"], "1280x720", 2, window_s=0.5)
        self.assertFalse(row["ok"])
        self.assertIn("a failed render on fcvm: 'Boom: the page'", row["problems"])


class Arguments(unittest.TestCase):
    BASE = ["--unit", "u", "--status", "s", "--teardown", "t", "--run-dir", "r", "--pages", "14"]

    def test_the_command_follows_the_double_dash(self):
        opts = check.parse(self.BASE + ["--", "sudo", "systemd-run", "--pipe", "fcvm"])
        self.assertEqual(opts.command, ["sudo", "systemd-run", "--pipe", "fcvm"])
        self.assertEqual(opts.cases, "running,held,kill")
        self.assertIn("running:TERM", opts.stages)
        self.assertFalse(opts.engines)

    def test_no_command_or_an_unknown_case_is_an_error(self):
        with open(os.devnull, "w") as null:
            stderr, sys.stderr = sys.stderr, null
            try:
                with self.assertRaises(SystemExit):
                    check.parse(self.BASE)
                with self.assertRaises(SystemExit):
                    check.parse(self.BASE + ["--cases", "running,golden", "--", "x"])
            finally:
                sys.stderr = stderr


class Cleanup(unittest.TestCase):
    """What the check does when an agent cannot be started or stopped."""

    def check(self):
        opts = check.parse(Arguments.BASE + ["--", sys.executable, "-c", "import time; time.sleep(60)"])
        return check.Check(opts)

    def test_a_hello_that_never_arrives_stops_the_agent(self):
        c = self.check()
        stopped = []
        c.stop_agent = lambda agent: stopped.append(agent)
        with mock.patch.object(check.Agent, "next", side_effect=TimeoutError("the hello: nothing")):
            with self.assertRaises(TimeoutError):
                c.start()
        self.assertEqual(len(stopped), 1)
        stopped[0].proc.kill()
        stopped[0].proc.wait()

    def test_a_stop_that_fails_fails_its_case_and_raises_nothing(self):
        c = self.check()
        agent = check.Agent([sys.executable, "-c", "pass"], subprocess.DEVNULL)
        self.addCleanup(agent.proc.kill)
        with mock.patch.object(check.Agent, "close", return_value=False), \
                mock.patch.object(check.subprocess, "run"), \
                mock.patch.object(check.census_of, "wait_for", side_effect=TimeoutError("the unit's end")):
            row = None

            def body():
                try:
                    return {"ok": True}
                finally:
                    c.stop_agent(agent)
            with contextlib.redirect_stdout(io.StringIO()):
                row = c.run_case("x", body)
        self.assertFalse(row["ok"])
        self.assertIn("stopping the agent", " ".join(row["problems"]))

    def test_a_stop_after_the_last_case_is_a_row_of_its_own(self):
        c = self.check()
        c.stop_agent = lambda agent: c.stop_problems.append("stopping the agent: late")
        with mock.patch.object(check.census_of, "census", return_value={}), \
                mock.patch.object(c, "start", return_value=(mock.Mock(), {})), \
                contextlib.redirect_stdout(io.StringIO()):
            rows = c.running_cases()
        self.assertEqual(rows[-1]["case"], "stop-agent")
        self.assertFalse(rows[-1]["ok"])

    def test_a_unit_with_no_control_group_is_an_error(self):
        c = self.check()
        with mock.patch.object(check.census_of, "out", return_value="\n"):
            with self.assertRaisesRegex(RuntimeError, "no ControlGroup"):
                c.unit_cgroup()
        with mock.patch.object(check.census_of, "out", return_value="/system.slice/u.service\n"):
            self.assertEqual(c.unit_cgroup(), "/system.slice/u.service")

    def test_a_run_with_no_case_fails(self):
        argv = Arguments.BASE + ["--cases", "held", "--hold-stages", "", "--", "x"]
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(check.main(argv), 1)


class Launcher(unittest.TestCase):
    """renders_bench.sh's agent command line: the module's options, each behind
    `--renders-arg=`, beside the agent's own harmless ones."""

    def functions(self):
        with open(os.path.join(HERE, "renders_bench.sh")) as handle:
            text = handle.read()
        picked = []
        for name in ("module_opts", "agent_args", "front_files"):
            start = text.index(f"\n{name}() {{")
            picked.append(text[start:text.index("\n}\n", start) + 3])
        return "".join(picked)

    def test_the_agent_gets_the_modules_options(self):
        result = subprocess.run(["bash", "-n", os.path.join(HERE, "renders_bench.sh")])
        self.assertEqual(result.returncode, 0)
        with tempfile.TemporaryDirectory() as tmp:
            env = {**os.environ, "OUT": f"{tmp}/out", "RUN_DIR": f"{tmp}/run", "STATUS": f"{tmp}/s.json",
                   "HERE": HERE, "CORPUS": f"{tmp}/corpus", "URLS": "https://a.test/,https://b.test/",
                   "TAG": "t", "MAX_ENGINES": "36", "LEVELS": "16,36", "SECONDS_RUN": "60"}
            script = self.functions() + "\nagent_args\n"
            out = subprocess.run(["bash", "-c", script], env=env, capture_output=True, check=True).stdout
        args = out.decode().split("\0")[:-1]
        self.assertEqual(args[:3], ["fleet", "agent", "--stdio"])
        self.assertIn("--renders", args)
        renders = [a[len("--renders-arg="):] for a in args if a.startswith("--renders-arg=")]
        self.assertEqual(renders[:2], ["--out", f"{tmp}/out"])
        self.assertIn("https://a.test/,https://b.test/", renders)
        self.assertIn("--max-engines", renders)
        # the benchmark's own options are not the agent's
        self.assertNotIn("--levels", renders)
        self.assertNotIn("--seconds", renders)
        own = [a for a in args if not a.startswith("--renders-arg=")]
        for flag in ("--host", "--image", "--base-port", "--sysfs-root"):
            self.assertIn(flag, own)
        # the frame socket on a plain loopback listener, for the frames case
        self.assertIn("--frames-listen=127.0.0.1:28790", renders)
        self.assertNotIn("--tls-file", own)

    def test_the_front_is_put_in_the_path_as_on_the_renders_image(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = {**os.environ, "OUT": f"{tmp}/out", "RUN_DIR": f"{tmp}/run", "STATUS": f"{tmp}/s.json",
                   "HERE": HERE, "CORPUS": f"{tmp}/corpus", "URLS": "https://a.test/", "TAG": "t",
                   "FRONT": "1", "FRONT_IP": "10.20.30.40"}
            with open(os.path.join(HERE, "renders_bench.sh")) as handle:
                text = handle.read()
            consts = "".join(line + "\n" for line in text.splitlines() if line.startswith("FRONT_"))
            script = consts + self.functions() + "\nagent_args\n"
            out = subprocess.run(["bash", "-c", script], env=env, capture_output=True, check=True).stdout
        args = out.decode().split("\0")[:-1]
        own = [a for a in args if not a.startswith("--renders-arg=")]
        after = lambda flag: own[own.index(flag) + 1]
        self.assertEqual(after("--tls-file"), f"{tmp}/out.front/tls.json")
        self.assertEqual(after("--publish-ip"), "10.20.30.40")
        self.assertIn("--public-ipv4-from-imds", own)
        # the ports and the name are the declared ones and the agent's
        with open(os.path.join(HERE, "..", "..", "fleet", "published-ports.json")) as handle:
            ports = json.load(handle)["gpu_host_ipv4"]
        offset = [r["offset"] for r in ports["ranges"] if r["mode"] == "renders"][0]
        consts = dict(line.split("=", 1) for line in consts.splitlines())
        self.assertEqual(int(consts["FRONT_PORT"]), ports["sni_port"])
        self.assertEqual(int(after("--tls-publish-base")), ports["base"])
        self.assertEqual(int(consts["FRONT_PLACE_PORT"]), ports["base"] + offset)
        self.assertEqual(after("--host"), "renders-agent-check")
        self.assertTrue(consts["FRONT_NAME"].startswith("renders-renders-agent-check-"))
        self.assertTrue(consts["FRONT_NAME"].endswith("-v4.agent-check.test"))


if __name__ == "__main__":
    unittest.main()
