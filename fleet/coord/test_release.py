#!/usr/bin/env python3
"""Offline checks for publishing and the live IPv4/name-regression probe."""
import subprocess
import textwrap
import importlib.util
import contextlib
import fnmatch
import io
import copy
import errno
import ipaddress
import json
import types
import re
import select
import os
import socket
import ssl
import struct
import base64
import hashlib
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parent


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, HERE / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


smoke, publish = load("smoke", "stage-smoke.py"), load("publish", "publish.py")
prod = load("prod_release", "prod_release.py")


def _secure_explained(url, body, headers=None):
    from email.message import Message
    reply = Message()
    reply["Set-Cookie"] = "fleet_explained_wall=1; Path=/; Max-Age=31536000; SameSite=Lax; Secure"
    return 204, reply, b""


# The tests that run `main` patch `get` and reach no network; its /explained check gets a good answer too.
ORIGINAL_POST = smoke.post
smoke.post = _secure_explained


def ssl_context_raising(error):
    """A TLS context whose handshake raises `error`."""
    class Context:
        def wrap_socket(self, raw, server_hostname=None):
            raise error
    return Context()


class ProbeTests(unittest.TestCase):
    def tile(self):
        return dict(id="fcvm:1", half="fcvm", slot="slot-1", generation=1, phase="running",
                    frame_url="wss://old.fcvm.dev/frames", frame_url_v4="wss://old-v4.fcvm.dev:20200/frames")

    def test_an_unreachable_endpoint_says_whether_tcp_or_tls_failed(self):
        # Run 45032617135: a relaunched EC2 tile's IPv4 frame socket failed after about 20 s with
        # "no reachable public endpoint in this family", which said nothing of whether TCP was
        # refused, TCP timed out or TLS failed. The probe opener (`opener`) re-raises its last
        # error; the relaunch checks' `public` must too.
        host = "x-v4.tiles.fcvm.dev"
        found = [(socket.AF_INET, socket.SOCK_STREAM, 6, "", ("1.0.0.1", 443))]
        with patch.object(smoke.socket, "getaddrinfo", return_value=found):
            for error in (TimeoutError("timed out"), ConnectionRefusedError(errno.ECONNREFUSED, "refused")):
                with self.subTest(error=type(error).__name__), \
                        patch.object(smoke.socket, "create_connection", side_effect=error), \
                        self.assertRaises(type(error)) as caught:
                    smoke.public(host, 443, "v4")
                self.assertIn(smoke.fixed(caught.exception)[1], ("timed out", "ECONNREFUSED"))
            # TCP answered and the TLS handshake did not finish.
            near, far = socket.socketpair()
            self.addCleanup(far.close)
            context = ssl_context_raising(socket.timeout("_ssl.c: The handshake operation timed out"))
            with patch.object(smoke.socket, "create_connection", return_value=near), \
                    patch.object(smoke.ssl, "create_default_context", return_value=context), \
                    self.assertRaises(RuntimeError) as caught:
                smoke.public(host, 443, "v4")
            self.assertEqual(smoke.describe(caught.exception), "the TLS handshake did not finish in time")
            self.assertEqual(near.fileno(), -1, "the TCP socket is closed")

    def test_a_tls_failure_is_named_by_its_reason_and_never_by_an_errno(self):
        # An SSLError's errno is the ssl module's own code: 1, any protocol failure, read as EPERM.
        near, far = socket.socketpair()
        self.addCleanup(far.close)
        far.sendall(b"not a TLS record")
        with near, self.assertRaises(ssl.SSLError) as caught:
            ssl.create_default_context().wrap_socket(near, server_hostname="x.example")
        self.assertEqual(caught.exception.errno, 1)
        self.assertEqual(smoke.fixed(caught.exception), ("SSLError", "TLS " + caught.exception.reason))
        self.assertIsNone(smoke.describe(caught.exception))
        # Some carry no reason, or text that could name an endpoint.
        named = ssl.SSLError(1, "x.example")
        named.reason = "x.example"
        for error in (ssl.SSLZeroReturnError(6, "closed"), ssl.SSLEOFError(8, "EOF"), named):
            with self.subTest(error=repr(error)):
                self.assertEqual(smoke.fixed(error), (type(error).__name__, "TLS failure"))

    def test_an_upgrade_that_never_answers_is_not_a_tcp_timeout(self):
        # Run 49657349178 (#2606): a relaunched EC2 tile's IPv4 frame socket failed with
        # "timed out" 20 s after its names were published, which is what a TCP connect timeout
        # prints. A server that took the connection and never answered the upgrade printed the
        # same text, so the line could not say which.
        near, far = socket.socketpair()
        self.addCleanup(far.close)
        self.addCleanup(near.close)
        near.settimeout(0.2)  # As create_connection leaves it, shorter.
        with self.assertRaises(TimeoutError) as caught:
            smoke.Socket("wss://x-v4.tiles.fcvm.dev/frames", opener=lambda host, port: near)
        self.assertEqual(smoke.fixed(caught.exception),
                         ("TimeoutError", "the WebSocket upgrade got no answer in time"))
        self.assertIn(b"Upgrade: websocket", far.recv(4096), "the request was sent")

    def test_a_running_tile_without_ipv4_never_passes(self):
        tile = self.tile()
        tile["frame_url_v4"] = None
        self.assertIsNone(smoke.ready({"tiles": [tile]}, "fcvm"))

    def test_a_tile_must_have_both_new_names_and_a_new_generation(self):
        old = self.tile()
        for changed in ({"generation": 2}, {"generation": 2, "frame_url": "wss://new.fcvm.dev/frames"},
                        {"frame_url": "wss://new.fcvm.dev/frames", "frame_url_v4": "wss://new-v4.fcvm.dev/frames"}):
            with self.subTest(changed=changed), self.assertRaises(AssertionError):
                smoke.fresh(old, {**old, **changed})
        smoke.fresh(old, {**old, "generation": 2, "frame_url": "wss://new.fcvm.dev/frames",
                          "frame_url_v4": "wss://new-v4.fcvm.dev/frames"})

    def test_an_ec2_relaunch_waits_out_the_cooldown_from_the_tiles_last_launch(self):
        # The coordinator refuses an EC2 relaunch within EC2_RELAUNCH_COOLDOWN_MS of the
        # tile's last launch (`last_relaunch.clicked_at`, which a wake also sets).
        cooldown = smoke.ec2_relaunch_cooldown_seconds()
        self.assertEqual(cooldown, 90)
        tile = {**self.tile(), "half": "ec2", "last_relaunch": {"clicked_at": 1_000_000}}
        self.assertAlmostEqual(smoke.relaunch_wait(tile, 1_000_000 + 30_000, cooldown),
                               60 + smoke.CLOCK_SKEW_SECONDS)
        self.assertEqual(smoke.relaunch_wait(tile, 1_000_000 + 200_000, cooldown), 0)
        # fcvm tiles have no launch cooldown.
        self.assertEqual(smoke.relaunch_wait({**tile, "half": "fcvm"}, 1_000_000, cooldown), 0)
        # An EC2 tile with no launch on record waits the whole cooldown.
        self.assertEqual(smoke.relaunch_wait({**tile, "last_relaunch": None}, 1_000_000, cooldown),
                         cooldown + smoke.CLOCK_SKEW_SECONDS)

    def test_a_relaunch_refusal_names_its_reason_in_fixed_text(self):
        self.assertEqual(smoke.refusal_category("ec2-3 launched 5 s ago; it can be relaunched in 85 s"),
                         "the tile's launch cooldown")
        self.assertEqual(smoke.refusal_category("one relaunch per 30 s per client"),
                         "the per-viewer relaunch interval")
        self.assertEqual(smoke.refusal_category("wss://secret.example/x?token=abc"), "an unlisted reason")
        self.assertEqual(smoke.refusal_category(None), "an unlisted reason")
        # The failure line carries the categorized message, and nothing else it was not given.
        for why in {w for _, w in smoke.REFUSALS} | {"an unlisted reason"}:
            message = f"staging refused the relaunch: {why}"
            self.assertEqual(smoke.describe(AssertionError(message)), message)
        self.assertIsNone(smoke.describe(AssertionError("staging refused the relaunch: wss://x.example/?t=1")))
        # The relaunch step raises with the template the allowlist is built from.
        import ast
        tree = ast.parse((HERE / "stage-smoke.py").read_text())
        templates = [ast.unparse(n.exc.args[0]) for n in ast.walk(tree)
                     if isinstance(n, ast.Raise) and isinstance(n.exc, ast.Call) and n.exc.args
                     and isinstance(n.exc.args[0], ast.JoinedStr) and "refused the relaunch" in ast.unparse(n.exc.args[0])]
        self.assertEqual(templates, ["f'staging refused the relaunch: {why}'"])

    def test_a_fleet_with_no_ec2_places_relaunches_only_an_fcvm_tile(self):
        fcvm = {**self.tile(), "half": "fcvm"}
        none = {"layout": {"ec2": None}, "fleet": {"ec2_n": 0, "lambda_n": 0}, "tiles": [fcvm]}
        self.assertEqual(smoke.relaunch_halves(none), ("fcvm",))
        # Any sign of an AWS half keeps its relaunch, so places that are not running still fail.
        dark = {"id": "ec2:1", "half": "ec2", "phase": "launching"}
        for listed in ({**none, "tiles": [fcvm, dark]},
                       {**none, "layout": {"ec2": {"x": 0.5, "y": 0, "w": 0.5, "h": 1}}},
                       {**none, "fleet": {"ec2_n": 7, "lambda_n": 0}}):
            with self.subTest(listed=listed):
                self.assertEqual(smoke.relaunch_halves(listed), ("fcvm", "ec2"))
                self.assertIsNone(smoke.ready(listed, "ec2"))

    def test_waits_for_the_same_slot_at_a_later_generation(self):
        old = self.tile()
        other = {**old, "slot": "slot-2", "generation": 2}
        self.assertIsNone(smoke.ready({"tiles": [old, other]}, "fcvm", slot="slot-1", after=1))

    def test_renderer_urls_cannot_send_credentials_or_dial_arbitrary_hosts(self):
        for url in ("ws://x.fcvm.dev/frames", "wss://elsewhere.example/frames", "wss://user@x.fcvm.dev/frames",
                    "wss://x.fcvm.dev:22/frames", "wss://x.fcvm.dev/other", "wss://x.fcvm.dev/frames?token=x"):
            with self.subTest(url=url), self.assertRaises(ValueError):
                smoke.frame_host(url)

    def test_ipv4_probe_rejects_loopback_and_private_addresses(self):
        for address in ("127.0.0.1", "10.0.0.1", "169.254.169.254"):
            with patch.object(socket, "getaddrinfo", return_value=[(None, None, None, None, (address, 443))]) as resolve:
                with patch.object(socket, "create_connection") as connect, self.assertRaises(RuntimeError):
                    smoke.ipv4("tile.example", 443)
                connect.assert_not_called()
                self.assertEqual(resolve.call_args.args[2], socket.AF_INET)

    def test_tcp_or_websocket_connection_without_frames_does_not_pass(self):
        class Empty:
            def __init__(self, *args): self.closed = False
            def message(self, deadline): raise TimeoutError("no frames")
            def close(self): self.closed = True
        with patch.object(smoke, "Socket", Empty), self.assertRaises(TimeoutError):
            smoke.prove_frame(self.tile())

    def test_a_renderer_receives_no_access_credentials(self):
        calls = []
        class Renderer:
            def __init__(self, *args, **kwargs): calls.append((args, kwargs))
            def message(self, deadline): return 2, b"synthetic frame"
            def close(self): pass
        with patch.object(smoke, "Socket", Renderer):
            smoke.prove_frame(self.tile())
        self.assertEqual(calls, [((self.tile()["frame_url_v4"] + "?h=180",), {})])

    def test_with_admission_the_token_is_the_first_message_never_the_url(self):
        calls, sent = [], []
        class Renderer:
            def __init__(self, *args, **kwargs): calls.append((args, kwargs))
            def send(self, payload, opcode=1): sent.append(payload)
            def message(self, deadline): return 2, b"synthetic frame"
            def close(self): pass
        with patch.object(smoke, "Socket", Renderer):
            smoke.prove_frame(self.tile(), "v1.9.v-1.mac")
        self.assertEqual(calls, [((self.tile()["frame_url_v4"] + "?h=180",), {})])
        self.assertEqual(sent, [{"admit": "v1.9.v-1.mac"}])

    def test_a_socket_without_a_token_must_be_closed_without_frames(self):
        class Streams:
            def __init__(self, *args): pass
            def message(self, deadline): return 2, b"frame"
            def close(self): pass
        class Closes:
            def __init__(self, *args): pass
            def message(self, deadline): raise smoke.WebSocketClosed("WebSocket closed")
            def close(self): pass
        class Malformed(Closes):
            def message(self, deadline): raise RuntimeError("masked server frame")
        class Open:
            def __init__(self, *args): pass
            def message(self, deadline): raise TimeoutError("WebSocket response timeout")
            def close(self): pass
        with patch.object(smoke, "Socket", Streams), self.assertRaises(AssertionError):
            smoke.prove_refused(self.tile())
        with patch.object(smoke, "Socket", Open), self.assertRaises(AssertionError):
            smoke.prove_refused(self.tile())
        with patch.object(smoke, "Socket", Closes):
            smoke.prove_refused(self.tile())
        with patch.object(smoke, "Socket", Malformed), self.assertRaises(RuntimeError):
            smoke.prove_refused(self.tile())

    def test_renderer_handshake_requests_a_valid_frame_height(self):
        class Transport:
            closed = False
            request = b""
            pending = b""
            def sendall(self, request):
                self.request = request
                lines = request.decode().split("\r\n")
                headers = dict(line.split(": ", 1) for line in lines[1:] if ": " in line)
                if lines[0] != "GET /frames?h=180 HTTP/1.1":
                    self.pending = b"HTTP/1.1 400 Bad Request\r\n\r\n"
                    return
                accept = base64.b64encode(hashlib.sha1((headers["Sec-WebSocket-Key"] +
                    "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
                self.pending = (b"HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: " +
                                accept + b"\r\n\r\n\x82\x01x")
            def recv(self, count):
                result, self.pending = self.pending[:count], self.pending[count:]
                return result
            def settimeout(self, timeout): pass
            def close(self): self.closed = True
        transport, error = Transport(), None
        with patch.object(smoke, "ipv4", return_value=transport):
            try:
                smoke.prove_frame(self.tile())
            except RuntimeError as caught:
                error = caught
        self.assertEqual(transport.request.split(b"\r\n", 1)[0], b"GET /frames?h=180 HTTP/1.1")
        self.assertIsNone(error)
        self.assertTrue(transport.closed)

    def test_http_checks_identify_the_probe_and_preserve_access_headers(self):
        requests = []
        class Reply:
            headers = {}
            def __init__(self, status): self.status = status
            def __enter__(self): return self
            def __exit__(self, *args): pass
            def read(self, count): return b""
        class Gateway:
            def open(self, request, timeout):
                requests.append(request)
                if request.get_header("User-agent") != "fcvm-stage-smoke/1":
                    return Reply(403)
                return Reply(200 if request.get_header("Cf-access-client-secret") else 302)
        headers = {"CF-Access-Client-Id": "synthetic-id", "CF-Access-Client-Secret": "synthetic-secret"}
        with patch.object(smoke.urllib.request, "build_opener", return_value=Gateway()):
            public, _, _ = smoke.get("https://stage.example.test/")
            authenticated, _, _ = smoke.get("https://stage.example.test/", headers)
        self.assertEqual((public, authenticated), (302, 200))
        self.assertIsNone(requests[0].get_header("Cf-access-client-secret"))
        self.assertEqual(requests[1].get_header("Cf-access-client-id"), "synthetic-id")
        self.assertEqual(requests[1].get_header("Cf-access-client-secret"), "synthetic-secret")

    def test_a_fast_fcvm_restore_does_not_trip_the_shared_relaunch_limit(self):
        self.run_smoke(admission=None)

    def test_with_admission_frames_are_probed_with_the_token_and_refused_without(self):
        frames, refused = self.run_smoke(admission={"type": "admission", "capacity": 500,
                                                    "direct": {"value": "v1.9.v-1.mac", "expires_at": 9}})
        self.assertEqual([a for _, a in frames], ["v1.9.v-1.mac"] * 4)
        self.assertEqual(len(refused), 2)

    def run_smoke(self, admission):
        clock = [100.0]
        sent, seats, frames, refused = [], [], [], []
        def tile(half, generation):
            label = half + ("-old" if generation == 1 else "-new")
            return {"id": half + ":1", "slot": half + "-1", "half": half, "phase": "running",
                    "generation": generation, "frame_url": f"wss://{label}.fcvm.dev/frames",
                    "frame_url_v4": f"wss://{label}-v4.fcvm.dev/frames"}
        class Viewer:
            def __init__(self, *args):
                self.state = {"tiles": [tile("fcvm", 1), tile("ec2", 1)]}
                self.queue = [{"type": "snapshot", "state": copy.deepcopy(self.state)}]
                self.queue.insert(0, admission or {"type": "admission", "capacity": None})
                self.last = None
            def send(self, message):
                if message.get("type") == "seat":
                    seats.append(len(sent))
                    return
                sent.append(clock[0])
                allowed = self.last is None or clock[0] - self.last >= 2.0
                self.queue.append({"type": "receipt", "id": message["id"],
                                   "outcome": "committed" if allowed else "refused"})
                if allowed:
                    self.last = clock[0]
                    half = message["args"]["tile"].split(":")[0]
                    self.state["tiles"] = [tile(t["half"], 2 if t["half"] == half else t["generation"])
                                           for t in self.state["tiles"]]
                    self.queue.append({"type": "snapshot", "state": copy.deepcopy(self.state)})
            def message(self, deadline):
                message = self.queue.pop(0)
                clock[0] += 0.4 if message["type"] == "snapshot" else 0.1
                return 1, json.dumps(message).encode()
            def close(self): pass
        def get(url, headers=None):
            if not headers:
                return 302, {"Location": "https://login.cloudflareaccess.com/login"}, b""
            return (403 if url.endswith("/agent") else 200), {}, b""
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Viewer), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_frame", lambda t, a=None: frames.append((t, a))), \
                patch.object(smoke, "prove_refused", lambda t: refused.append(t)), \
                patch.object(smoke, "prove_resolves", return_value=(0.05, 1)), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), \
                patch.object(smoke.time, "sleep", lambda delay: clock.__setitem__(0, clock[0] + delay)):
            smoke.main()
        self.assertEqual(len(sent), 2)
        self.assertGreaterEqual(sent[1] - sent[0], 2.0)
        self.assertEqual(seats, [0], "the seat message is the first on /live")
        if admission is None:
            self.assertEqual([a for _, a in frames], [None] * 4)
            self.assertEqual(refused, [])
        return frames, refused


class FailureTests(unittest.TestCase):
    """A failed smoke prints the step it was on and fixed error text (issue 1437: a run
    printed only `RuntimeError`, which every WebSocket failure of either socket raises)."""

    def failed(self, raise_in_message):
        class Viewer:
            def __init__(self, *args): pass
            def send(self, message): pass
            def message(self, deadline): raise_in_message()
            def close(self): pass
        def get(url, headers=None):
            if not headers:
                return 302, {"Location": "https://login.cloudflareaccess.com/login"}, b""
            return (403 if url.endswith("/agent") else 200), {}, b""
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Viewer), patch.object(smoke, "get", get), \
                contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            smoke.run(["--relaunch"])
        return json.loads(out.getvalue().strip().splitlines()[-1])

    def test_a_closed_live_socket_names_its_step_and_message(self):
        def closed():
            raise RuntimeError("WebSocket closed")
        r = self.failed(closed)
        self.assertEqual(r, {"status": "failed", "step": "/live: wait for an fcvm tile to run",
                             "errorType": "RuntimeError", "error": "WebSocket closed"})

    def test_an_os_error_prints_its_errno_name_and_foreign_text_prints_nothing(self):
        def reset():
            raise ConnectionResetError(errno.ECONNRESET, "Connection reset by peer from 192.0.2.7")
        self.assertEqual(self.failed(reset)["error"], "ECONNRESET")
        def foreign():
            raise RuntimeError("wss://secret-host.example/frames?token=abc")
        r = self.failed(foreign)
        self.assertIsNone(r["error"])
        self.assertEqual(r["errorType"], "RuntimeError")

    def test_every_raise_in_the_smoke_carries_a_literal_message(self):
        import ast
        tree = ast.parse((HERE / "stage-smoke.py").read_text())
        for node in ast.walk(tree):
            if (isinstance(node, ast.Raise) and isinstance(node.exc, ast.Call)
                    and getattr(node.exc.func, "id", None) != "SystemExit"):
                args = node.exc.args
                # An f-string may interpolate only these names: a probe's role, path, status code
                # and reason, never a URL or a header value.
                def literal(arg):
                    if isinstance(arg, ast.JoinedStr):
                        return all(isinstance(v, ast.Constant) or
                                   (isinstance(v.value, ast.Name) and v.value.id in {"role", "path", "code", "why"})
                                   for v in arg.values)
                    return isinstance(arg, ast.Constant) and isinstance(arg.value, str)
                self.assertTrue(len(args) == 1 and literal(args[0]),
                                f"line {node.lineno}: a raise whose message is not a string literal")


class ReconnectTests(unittest.TestCase):
    def run_probe(self, at, *, failures=1, wire="eof", advance=0, open_cost=0):
        clock, connections, intents, frames, seats, deadlines = [100.0], [], [], [], [], []
        closed, attempts, applied = [0], [], set()
        def tile(half, generation=1):
            name = f"{half}-{generation}"
            return {"id": half + ":1", "half": half, "slot": half + "-1", "generation": generation,
                    "phase": "running", "frame_url": f"wss://{name}.fcvm.dev/frames",
                    "frame_url_v4": f"wss://{name}-v4.fcvm.dev/frames"}
        state = {"tiles": [tile("fcvm"), tile("ec2")]}
        if at == "cold":
            state["tiles"][0]["phase"] = "starting"
        real_socket = smoke.Socket
        class Transport:
            def __init__(self):
                self.pending = {"eof": b"", "close": b"\x88\x02\x03\xe8",
                                "protocol": b"\x82\x81"}[wire]
            def recv(self, count):
                result, self.pending = self.pending[:count], self.pending[count:]
                return result
            def settimeout(self, timeout): pass
        def fail_connection(deadline):
            connection = real_socket.__new__(real_socket)
            connection.s = Transport()
            return connection.message(deadline)
        class Viewer:
            def __init__(self, *args):
                self.number, self.closed = len(connections), False
                connections.append(self)
                if self.number:
                    clock[0] += open_cost
                admission = {"type": "admission", "seat": "synthetic-seat", "locked": False,
                             "capacity": 500, "direct": {"value": f"token-{self.number}"}}
                snapshot = {"type": "snapshot", "state": copy.deepcopy(state)}
                # After a reconnect the snapshot deliberately precedes the fresh token.
                self.queue = [admission, snapshot] if self.number == 0 else [snapshot, admission]
                if at == "cold" and closed[0] < failures:
                    self.queue.append(None)
            def send(self, message):
                if message["type"] == "seat":
                    self.first = message
                    seats.append(message["ticket"])
                    return
                if not hasattr(self, "first"):
                    raise AssertionError("an intent preceded the seat message")
                attempts.append(message["id"])
                if at == "send_eof" and self.number == 0:
                    # The connection died while the probe was not reading: the intent never
                    # leaves (run 44764745380).
                    raise ssl.SSLEOFError(8, "EOF occurred in violation of protocol")
                intents.append(message)
                if message["id"] in applied and at == "receipt_always":
                    self.queue.append(None)
                    return
                if message["id"] in applied:
                    # A repeated id gets its first receipt and changes nothing.
                    self.queue.append({"type": "receipt", "id": message["id"], "outcome": "committed"})
                    self.queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
                    return
                applied.add(message["id"])
                half = message["args"]["tile"].split(":")[0]
                state["tiles"] = [tile(t["half"], 2 if t["half"] == half else t["generation"])
                                  for t in state["tiles"]]
                if (at == "receipt" and self.number == 0) or at == "receipt_always":
                    self.queue.append(None)
                    return
                self.queue.append({"type": "receipt", "id": message["id"], "outcome": "committed"})
                self.queue.append(None if at == "ec2_fresh" and half == "ec2"
                                  else {"type": "snapshot", "state": copy.deepcopy(state)})
            def message(self, deadline):
                deadlines.append(deadline)
                clock[0] += 0.1
                message = self.queue.pop(0)
                if message is None:
                    closed[0] += 1
                    clock[0] += advance
                    if closed[0] >= failures:
                        state["tiles"][0]["phase"] = "running"
                    return fail_connection(deadline)
                return 1, json.dumps(message).encode()
            def close(self): self.closed = True
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        def prove(tile, admit=None):
            if at == "renderer":
                fail_connection(clock[0] + 40)
            frames.append((tile["half"], tile["generation"], admit))
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        output, error = io.StringIO(), None
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Viewer), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_frame", prove), patch.object(smoke, "prove_refused"), \
                patch.object(smoke, "prove_resolves", return_value=(0.05, 1)), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), \
                patch.object(smoke.time, "sleep", lambda delay: clock.__setitem__(0, clock[0] + delay)), \
                contextlib.redirect_stdout(output):
            try:
                smoke.main()
            except Exception as caught:
                error = caught
        return dict(error=error, connections=connections, intents=intents, frames=frames,
                    seats=seats, deadlines=deadlines, attempts=attempts,
                    # Without the commit attribution lines (SmokeCommitTests covers them).
                    output="".join(line for line in output.getvalue().splitlines(keepends=True)
                                   if '"tested_commit"' not in line and "not this run's" not in line))

    def test_cold_readiness_eof_reuses_the_seat_and_waits_for_a_new_token(self):
        result = self.run_probe("cold")
        self.assertIsNone(result["error"])
        self.assertEqual(result["seats"], [None, "synthetic-seat"])
        self.assertEqual([token for _, _, token in result["frames"]], ["token-1"] * 4)
        self.assertEqual([i["args"]["tile"] for i in result["intents"]], ["fcvm:1", "ec2:1"])
        self.assertTrue(all(c.closed for c in result["connections"]))

    def test_ec2_postreceipt_close_resumes_freshness_wait_without_replaying_intents(self):
        result = self.run_probe("ec2_fresh", wire="close")
        self.assertIsNone(result["error"])
        self.assertEqual(result["seats"], [None, "synthetic-seat"])
        self.assertEqual(result["frames"], [("fcvm", 1, "token-0"), ("fcvm", 2, "token-0"),
                                            ("ec2", 1, "token-0"), ("ec2", 2, "token-1")])
        self.assertEqual([i["args"]["tile"] for i in result["intents"]], ["fcvm:1", "ec2:1"])
        self.assertEqual(len({i["id"] for i in result["intents"]}), 2)
        self.assertTrue(all(c.closed for c in result["connections"]))

    def test_readiness_closures_exhaust_three_total_reconnects(self):
        result = self.run_probe("cold", failures=4)
        self.assertIsInstance(result["error"], RuntimeError)
        self.assertEqual(len(result["connections"]), 4)
        self.assertEqual(result["intents"], [])
        self.assertEqual([json.loads(line) for line in result["output"].splitlines()],
                         [{"reconnect": 1}, {"reconnect": 2}, {"reconnect": 3}])
        self.assertTrue(all(c.closed for c in result["connections"]))

    def test_reconnects_keep_the_original_deadline(self):
        result = self.run_probe("cold", failures=4, advance=300)
        self.assertIsInstance(result["error"], TimeoutError)
        self.assertEqual(len(result["connections"]), 3)
        self.assertEqual(set(result["deadlines"]), {820.0})

    def test_malformed_coordinator_frames_are_not_retried(self):
        result = self.run_probe("cold", wire="protocol")
        self.assertIsInstance(result["error"], RuntimeError)
        self.assertEqual(str(result["error"]), "masked server frame")
        self.assertEqual(len(result["connections"]), 1)

    def test_a_close_before_the_receipt_reconnects_and_sends_the_same_intent_id(self):
        # fleet/PROTOCOL.md: a page sends an intent again after it reconnects, and the coordinator
        # answers an id it has seen with that id's first receipt and changes nothing.
        result = self.run_probe("receipt")
        self.assertIsNone(result["error"])
        self.assertEqual(len(result["connections"]), 2)
        self.assertEqual(result["seats"], [None, "synthetic-seat"])
        fcvm = [i["id"] for i in result["intents"] if i["args"]["tile"] == "fcvm:1"]
        self.assertEqual(len(fcvm), 2)
        self.assertEqual(len(set(fcvm)), 1, "the replay reuses the intent's id")
        self.assertEqual(json.loads(result["output"].splitlines()[0]), {"reconnect": 1})
        self.assertTrue(all(c.closed for c in result["connections"]))

    def test_an_intent_sent_on_a_dead_connection_is_sent_again_on_a_new_one(self):
        # Run 44764745380: the probe sent the EC2 relaunch onto a /live connection that had
        # closed while it was not reading, and stopped with SSLEOFError.
        result = self.run_probe("send_eof")
        self.assertIsNone(result["error"])
        self.assertEqual(len(result["connections"]), 2)
        self.assertEqual(result["attempts"][0], result["attempts"][1], "the same intent id, sent again")
        self.assertEqual([i["args"]["tile"] for i in result["intents"]], ["fcvm:1", "ec2:1"])
        self.assertEqual(json.loads(result["output"].splitlines()[0]), {"reconnect": 1})

    def test_no_intent_is_sent_once_its_wait_has_run_out(self):
        # Greptile on #2003: opening the replacement connection can use the rest of the wait,
        # and the intent must not go out after it.
        result = self.run_probe("receipt", open_cost=1000)
        self.assertIsInstance(result["error"], TimeoutError)
        self.assertEqual(len(result["connections"]), 2)
        self.assertEqual(len(result["attempts"]), 1, "the intent was sent after its wait ran out")

    def test_intent_replays_share_the_three_reconnects(self):
        result = self.run_probe("receipt_always")
        self.assertIsInstance(result["error"], smoke.WebSocketClosed)
        self.assertEqual(len(result["connections"]), 4)
        self.assertEqual(len(set(result["attempts"])), 1)

    def test_a_renderer_close_is_not_a_coordinator_reconnect(self):
        result = self.run_probe("renderer")
        self.assertIsInstance(result["error"], RuntimeError)
        self.assertEqual(len(result["connections"]), 1)
        self.assertEqual(result["intents"], [])


class FakeViewerServer:
    """A tile on loopback as a viewer meets it: TCP, then TLS with a throwaway CA, the
    WebSocket upgrade, the client's first message, then what `behave` sends."""

    def __init__(self, test, family, behave, tls=True, refuse=None):
        import ssl as _ssl
        import threading
        self.behave, self.first, self.refuse = behave, [], refuse
        af, host = (socket.AF_INET, "127.0.0.1") if family == "v4" else (socket.AF_INET6, "::1")
        self.listener = socket.socket(af, socket.SOCK_STREAM)
        self.listener.bind((host, 0))
        self.listener.listen(8)
        self.port, self.host = self.listener.getsockname()[1], host
        test.addCleanup(self.listener.close)
        self.context = None
        if tls:
            self.context = _ssl.SSLContext(_ssl.PROTOCOL_TLS_SERVER)
            self.context.load_cert_chain(CERTS["cert"], CERTS["key"])
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                raw, _ = self.listener.accept()
            except OSError:
                return
            import threading
            threading.Thread(target=self.one, args=(raw,), daemon=True).start()

    def one(self, raw):
        try:
            if self.context is None:  # accepts TCP and never answers the TLS handshake
                raw.recv(4096)
                time.sleep(60)
                return
            s = self.context.wrap_socket(raw, server_side=True)
            head = b""
            while b"\r\n\r\n" not in head:
                head += s.recv(1)
            if self.refuse is not None:
                s.sendall(f"HTTP/1.1 {self.refuse} Refused\r\nContent-Length: 0\r\n\r\n".encode())
                s.close()
                return
            key = [l.split(b":", 1)[1].strip() for l in head.split(b"\r\n") if l.lower().startswith(b"sec-websocket-key")][0]
            accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            s.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                      b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
            self.first.append(read_client_message(s))
            self.behave(s, self)
            time.sleep(5)
        except OSError:
            pass


def read_client_message(s):
    s.recv(1)
    b = s.recv(1)[0]
    n = b & 127
    if n == 126:
        n = struct.unpack(">H", s.recv(2))[0]
    mask = s.recv(4)
    data = b""
    while len(data) < n:
        data += s.recv(n - len(data))
    return json.loads(bytes(c ^ mask[i % 4] for i, c in enumerate(data)))


def send_server(s, payload, opcode=1):
    if isinstance(payload, dict):
        payload = json.dumps(payload).encode()
    n = len(payload)
    size = bytes([n]) if n < 126 else (b"\x7e" + struct.pack(">H", n) if n < 65536 else b"\x7f" + struct.pack(">Q", n))
    s.sendall(bytes([0x80 | opcode]) + size + payload)


CERTS = {}


def make_certs(directory):
    """A throwaway CA and a leaf for *.tiles.fcvm.dev, as the host-image acceptance makes."""
    import subprocess
    d = Path(directory)
    run = lambda *a: subprocess.run(a, check=True, capture_output=True)
    # A CA without keyUsage is refused under VERIFY_X509_STRICT ("CA cert does not include key
    # usage extension"), which Python 3.13 and later set in create_default_context(), so on
    # GitHub's ubuntu-latest (Python 3.14) every TLS probe here failed at "connect".
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
        "-keyout", str(d / "ca.key"), "-out", str(d / "ca.pem"), "-days", "1", "-subj", "/CN=viewer-path test CA",
        "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    run("openssl", "req", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
        "-keyout", str(d / "leaf.key"), "-out", str(d / "leaf.csr"), "-subj", "/CN=tiles.fcvm.dev")
    (d / "ext").write_text("subjectAltName=DNS:*.tiles.fcvm.dev\nbasicConstraints=CA:FALSE\n")
    run("openssl", "x509", "-req", "-in", str(d / "leaf.csr"), "-CA", str(d / "ca.pem"), "-CAkey", str(d / "ca.key"),
        "-CAcreateserial", "-out", str(d / "leaf.pem"), "-days", "1", "-extfile", str(d / "ext"))
    # A second CA that signed nothing here: a viewer trusting only it must refuse the tile. The
    # leaf itself is no such case: create_default_context() sets VERIFY_X509_PARTIAL_CHAIN on
    # Python 3.13 and later, which trusts a leaf named in the CA file directly.
    run("openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
        "-keyout", str(d / "other-ca.key"), "-out", str(d / "other-ca.pem"), "-days", "1", "-subj", "/CN=another CA",
        "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign,cRLSign")
    CERTS.update(ca=str(d / "ca.pem"), cert=str(d / "leaf.pem"), key=str(d / "leaf.key"),
                 other_ca=str(d / "other-ca.pem"))


def h264(source):
    """Access units of a 64x48 H.264 stream of an ffmpeg lavfi source, split at their delimiters."""
    import subprocess
    out = subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", source + (":" if "=" in source else "=") + "size=64x48:rate=30", "-frames:v", "6",
                          "-c:v", "libx264", "-bf", "0", "-g", "30", "-bsf:v", "h264_metadata=aud=insert",
                          "-f", "h264", "pipe:1"], check=True, capture_output=True).stdout
    aud = b"\x00\x00\x00\x01\x09"
    return [aud + u for u in out.split(aud) if u]


def fcvf(unit, keyframe, n):
    return b"FCVF\x01" + bytes([1 if keyframe else 0]) + struct.pack("<HHdI", 64, 48, n / 30, n) + unit


def stream_of(source):
    units = h264(source)
    def behave(s, server):
        send_server(s, {"codec": "avc1.64000A", "width": 64, "height": 48})
        for i, u in enumerate(units):
            send_server(s, fcvf(u, i == 0, i), opcode=2)
    return behave


class ViewerPathTests(unittest.TestCase):
    """The viewer path against tiles on loopback: what each broken state of 2026-11 looked like
    to a viewer must fail, and a tile that streams a picture must pass."""

    @classmethod
    def setUpClass(cls):
        import tempfile
        cls.dir = tempfile.TemporaryDirectory()
        make_certs(cls.dir.name)

    @classmethod
    def tearDownClass(cls):
        cls.dir.cleanup()

    def test_the_test_ca_passes_strict_verification(self):
        # What create_default_context() does on Python 3.13 and later, whichever Python runs this.
        import ssl
        import threading
        server_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server_ctx.load_cert_chain(CERTS["cert"], CERTS["key"])
        client_ctx = ssl.create_default_context(cafile=CERTS["ca"])
        client_ctx.verify_flags |= ssl.VERIFY_X509_STRICT
        a, b = socket.socketpair()
        def serve():
            with contextlib.suppress(ssl.SSLError, OSError):
                server_ctx.wrap_socket(b, server_side=True).close()
        t = threading.Thread(target=serve)
        t.start()
        try:
            client_ctx.wrap_socket(a, server_hostname="win-1-abcdefgh-v4.tiles.fcvm.dev").close()
        finally:
            a.close()
            t.join(10)
            b.close()

    def tile(self, mode, server=None, family="v4", **extra):
        port = server.port if server else 20208
        host = "win-1-abcdefgh" + ("-v4" if family == "v4" else "") + ".tiles.fcvm.dev"
        path = "/view" if mode == "minecraft" else "/frames"
        url = f"wss://{host}:{port}{path}" if port != 443 else f"wss://{host}{path}"
        key = "frame_url_v4" if family == "v4" else "frame_url"
        return {"id": "t:1", "slot": "mc-1" if mode == "minecraft" else "win-1", "phase": "running",
                key: url, **extra}

    def probe(self, mode, tile, family="v4", server=None, admit="v1.9.v-1.mac", ports=None, half="fcvm", **kw):
        addr = ipaddress.ip_address(server.host) if server else ipaddress.ip_address("192.0.2.9")
        declared = ports if ports is not None else {server.port} if server else None
        patches = [patch.object(smoke, "lookup", lambda host, fam, r: [addr]),
                   patch.dict(os.environ, {"SMOKE_CA_FILE": CERTS["ca"]})]
        if declared is not None:
            patches.append(patch.object(smoke, "declared_ports", lambda m, f, h="fcvm": declared))
        with contextlib.ExitStack() as stack:
            for p in patches:
                stack.enter_context(p)
            stack.enter_context(patch.object(smoke, "PROBE_SECONDS", 3))
            return smoke.probe_tile(mode, half, tile, family, admit, "v-1", ["192.0.2.53"], **kw)

    def test_a_streaming_tile_decodes_to_a_picture_over_each_family(self):
        for family in ("v4", "v6"):
            with self.subTest(family=family):
                server = FakeViewerServer(self, family, stream_of("testsrc"))
                p = self.probe("windows", self.tile("windows", server, family), family, server)
                self.assertTrue(p.ok, p.line())
                self.assertGreaterEqual(p.detail["lumaSpread"], smoke.FLAT_SPREAD)
                self.assertEqual(server.first, [{"admit": "v1.9.v-1.mac"}], "the token is the first message")

    def test_a_tile_is_asked_for_the_quality_its_page_asks_for(self):
        asked = []
        class Refused:
            def __init__(self, url, **kwargs):
                asked.append(url.split("?", 1)[1])
                raise OSError("the test ends here")
        with patch.object(smoke, "Socket", Refused):
            for mode in ("wall", "phones", "windows"):
                self.probe(mode, self.tile(mode), ports={20208})
        self.assertEqual(asked, ["h=180&q=mid", "h=180", "h=180"])
        asked.clear()
        with patch.object(smoke, "Socket", Refused):
            self.probe("wall", self.tile("wall"), ports={20208}, std=True)
        self.assertEqual(asked, ["h=180"], "std is the renderer's default: no q")

    def test_a_400_from_one_wall_tile_counts_against_its_image(self):
        for status in (400, 401, 403, 503):
            server = FakeViewerServer(self, "v4", None, refuse=status)
            for mode, half, extra, counts in (("wall", "fcvm", {"host": "h-1"}, status == 400),
                                              ("wall", "ec2", {"half": "ec2", "vm": "us-east-1/i-" + "0" * 17}, status == 400),
                                              ("wall", "fcvm", {}, False),
                                              ("windows", "fcvm", {"host": "h-1"}, False),
                                              ("aggregate", "fcvm", {"host": "h-1"}, False)):
                with self.subTest(status=status, mode=mode, half=half, extra=extra):
                    p = self.probe(mode, self.tile(mode, server, **extra), server=server, half=half,
                                   std=mode == "wall")
                    self.assertEqual(p.attributed()["verdict"], "image_failure" if counts else "inconclusive", p.line())
                    self.assertEqual((p.step, p.line()["error"], p.line()["seen"]),
                                     ("connect", f"WebSocket upgrade refused with status {status}", {"status": status}))

    def test_a_400_to_the_pages_own_quality_counts_against_nothing(self):
        server = FakeViewerServer(self, "v4", None, refuse=400)
        p = self.probe("wall", self.tile("wall", server, host="h-1"), server=server)
        self.assertEqual((p.attributed()["verdict"], p.line()["seen"]), ("inconclusive", {"status": 400}), p.line())

    def test_a_wrong_accept_is_not_reported_as_status_101(self):
        server = FakeViewerServer(self, "v4", None, refuse=101)
        line = self.probe("windows", self.tile("windows", server), server=server).line()
        self.assertEqual((line["error"], line.get("seen")), ("WebSocket upgrade refused", None))

    def test_a_tile_with_no_url_in_the_family_fails(self):
        # Minecraft before #1833: view sockets on IPv6 names only.
        tile = {"id": "mc:1", "slot": "mc-1", "phase": "running",
                "frame_url": "wss://mc-1-abcdefgh.tiles.fcvm.dev/view", "frame_url_v4": None}
        p = self.probe("minecraft", tile, "v4")
        self.assertFalse(p.ok)
        self.assertEqual((p.step, p.error[1]), ("published URL",
                         "the coordinator publishes no URL for this tile in this family"))

    def test_a_port_outside_the_declaration_fails_before_any_connection(self):
        with patch.object(smoke, "Socket", side_effect=AssertionError("connected")):
            for mode, port in (("windows", 20205), ("wall", 20208), ("minecraft", 20216), ("phones", 20300),
                               ("windows", 20212), ("wall", 20215)):
                with self.subTest(mode=mode, port=port):
                    tile = {"id": "x:1", "slot": "x-1", "phase": "running",
                            "frame_url_v4": f"wss://x-1-abcdefgh-v4.tiles.fcvm.dev:{port}" + ("/view" if mode == "minecraft" else "/frames")}
                    p = smoke.probe_tile(mode, "fcvm", tile, "v4", None, "v-1", [])
                    self.assertEqual((p.ok, p.error[1]), (False, "a port outside fleet/published-ports.json for its mode and family"))
            tile = {"id": "x:1", "frame_url": "wss://x-1-abcdefgh.tiles.fcvm.dev:20208/frames"}
            self.assertFalse(smoke.probe_tile("windows", "fcvm", tile, "v6", None, "v-1", []).ok, "IPv6 is on 443 only")

    def test_the_declared_ports_are_the_agents(self):
        ports = json.loads((HERE.parent / "published-ports.json").read_text())
        base = ports["gpu_host_ipv4"]["base"]
        self.assertEqual(smoke.declared_ports("windows", "v4"), {443} | set(range(base + 8, base + 12)))
        # Every mode's IPv4 path is on 443 through the host's front.
        for mode in ("wall", "phones", "windows", "minecraft", "aggregate"):
            self.assertIn(443, smoke.declared_ports(mode, "v4"), mode)
        self.assertEqual(smoke.declared_ports("phones", "v4"), smoke.declared_ports("wall", "v4"))
        self.assertEqual(smoke.declared_ports("wall", "v4", "ec2"), {443})
        self.assertEqual(smoke.declared_ports("minecraft", "v6"), {443})
        # A Minecraft server's IPv4 listener is local to its host (#2119): viewers reach it on
        # the front, and on the ports an agent from before the move listens on (retired).
        self.assertEqual(smoke.declared_ports("minecraft", "v4"), {443} | set(range(base + 12, base + 16)))

    def test_a_minecraft_url_on_a_listener_port_fails_before_any_connection(self):
        ports = json.loads((HERE.parent / "published-ports.json").read_text())
        host = ports["gpu_host_ipv4"]
        mc = {r["mode"]: r for r in host["ranges"]}["minecraft"]
        local = host["base"] + mc["offset"]
        with patch.object(smoke, "Socket", side_effect=AssertionError("connected")):
            # The first and the last of Minecraft's host-local range, and the aggregator's port.
            for port in (local, local + mc["count"] - 1, 20216):
                with self.subTest(port=port):
                    tile = {"id": "mc:1", "slot": "mc-1", "phase": "running",
                            "frame_url_v4": f"wss://mc-1-abcdefgh-v4.tiles.fcvm.dev:{port}/view"}
                    p = smoke.probe_tile("minecraft", "fcvm", tile, "v4", None, "v-1", [])
                    self.assertEqual((p.ok, p.error[1]), (False, "a port outside fleet/published-ports.json for its mode and family"))

    def test_a_socket_whose_tls_handshake_never_answers_fails(self):
        # Windows over IPv6: the TCP connection opened and the TLS handshake never answered.
        server = FakeViewerServer(self, "v6", None, tls=False)
        with patch.object(smoke, "CONNECT_SECONDS", 1):
            p = self.probe("windows", self.tile("windows", server, "v6"), "v6", server)
        self.assertFalse(p.ok)
        self.assertEqual(p.step, "connect")
        self.assertEqual(p.error[1], "timed out")
        self.assertEqual(p.attributed()["verdict"], "inconclusive")

    def test_an_open_socket_that_sends_no_frame_fails(self):
        server = FakeViewerServer(self, "v4", lambda s, srv: None)
        p = self.probe("windows", self.tile("windows", server), "v4", server)
        self.assertFalse(p.ok)
        self.assertEqual(p.step, "stream header")
        self.assertEqual(p.attributed()["verdict"], "inconclusive")

    def test_an_application_error_without_an_identified_stream_is_inconclusive(self):
        for message in ("Unauthorized", "Too Many Requests", "Service Unavailable"):
            with self.subTest(message=message):
                def deny(connection, server, denied=message):
                    send_server(connection, {"error": denied})

                server = FakeViewerServer(self, "v4", deny)
                p = self.probe("wall", self.tile("wall", server), "v4", server)
                self.assertFalse(p.ok)
                self.assertEqual((p.step, p.error),
                                 ("stream header", ("AssertionError", "the stream's header names no H.264 codec")))
                self.assertEqual(p.attributed()["verdict"], "inconclusive")

    def test_a_flat_picture_is_a_blank_tile_but_does_not_blame_the_image(self):
        server = FakeViewerServer(self, "v4", stream_of("color=c=black"))
        p = self.probe("wall", self.tile("wall", server), "v4", server)
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "every picture the tile sent is flat: a blank tile")
        self.assertEqual(p.seen, {"flatPictures": 1, "lumaSpreadMax": 0, "lumaMean": [0]})
        self.assertEqual(p.attributed()["verdict"], "inconclusive")

    def test_a_tile_that_streams_only_flat_pictures_is_a_blank_tile(self):
        # A renderer that keeps streaming one colour, a keyframe every 0.3 s, until the probe's
        # time is up: every picture is read and none is a picture of anything.
        units = h264("color=c=0x404040")
        def blank(s, server):
            send_server(s, {"codec": "avc1.64000A", "width": 64, "height": 48})
            n = 0
            with contextlib.suppress(OSError):
                for _ in range(20):
                    for i, u in enumerate(units):
                        send_server(s, fcvf(u, i == 0, n), opcode=2)
                        n += 1
                    time.sleep(0.3)
        server = FakeViewerServer(self, "v4", blank)
        p = self.probe("wall", self.tile("wall", server), "v4", server)
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "every picture the tile sent is flat: a blank tile")
        self.assertGreater(p.seen["flatPictures"], 3, p.seen)
        self.assertEqual(p.seen["lumaSpreadMax"], 0)

    def test_a_flat_stretch_of_the_scene_passes_once_a_later_picture_is_not_flat(self):
        # #1953: the staging smoke failed tiles whose first picture was the scene itself in one
        # tone (inside the cloud layer, the ground at night, open sky in a corner). The next
        # keyframe, at most 2 s later, is read before the tile is called blank.
        flat, scene = h264("color=c=0x404040"), h264("testsrc")
        def behave(s, server):
            send_server(s, {"codec": "avc1.64000A", "width": 64, "height": 48})
            for n, (i, u) in enumerate([(i, u) for i, u in enumerate(flat)] + [(i, u) for i, u in enumerate(scene)]):
                send_server(s, fcvf(u, i == 0, n), opcode=2)
        server = FakeViewerServer(self, "v4", behave)
        p = self.probe("wall", self.tile("wall", server), "v4", server)
        self.assertTrue(p.ok, p.line())
        self.assertEqual(p.detail["flatPictures"], 1)
        self.assertGreaterEqual(p.detail["lumaSpread"], smoke.FLAT_SPREAD)

    def test_protocol_invalid_data_blames_only_the_identified_direct_stream(self):
        def malformed(s, server):
            send_server(s, {"codec": "avc1.64000A", "width": 64, "height": 48})
            send_server(s, b"not a valid frame", opcode=2)

        host = {"host": "i-0example0host00a"}
        instance = {"half": "ec2", "vm": "us-east-1/i-1234567890abcdef0"}
        for mode, half, attribution, verdict in (
            ("wall", "fcvm", host, "image_failure"),
            ("wall", "ec2", instance, "image_failure"),
            ("wall", "fcvm", {}, "inconclusive"),
            ("wall", "fcvm", instance, "inconclusive"),
            ("aggregate", "fcvm", host, "inconclusive"),
        ):
            with self.subTest(mode=mode, half=half, attribution=attribution):
                server = FakeViewerServer(self, "v4", malformed)
                p = self.probe(mode, self.tile(mode, server, **attribution), "v4", server, half=half)
                self.assertFalse(p.ok)
                self.assertEqual(p.error[1], "a frame message without FCVF framing")
                self.assertEqual(p.attributed()["verdict"], verdict)

    def test_a_certificate_the_viewer_does_not_trust_fails(self):
        server = FakeViewerServer(self, "v4", stream_of("testsrc"))
        tile = self.tile("windows", server)
        with patch.dict(os.environ, {"SMOKE_CA_FILE": CERTS["other_ca"]}):
            addr = ipaddress.ip_address(server.host)
            with patch.object(smoke, "lookup", lambda h, f, r: [addr]), \
                    patch.object(smoke, "declared_ports", lambda m, f, h="fcvm": {server.port}):
                p = smoke.probe_tile("windows", "fcvm", tile, "v4", None, "v-1", [])
        self.assertFalse(p.ok)
        self.assertEqual(p.step, "connect")

    def minecraft(self, messages):
        def behave(s, server):
            for m in messages:
                send_server(s, m)
            while True:
                m = read_client_message(s)
                if m.get("type") == "drive":
                    server.first.append(m)
                    send_server(s, {"type": "drive_ack", "seq": m["seq"], "ok": m["seq"] >= 2})
        return behave

    def test_a_minecraft_tile_must_send_its_hello_then_a_map(self):
        good = [{"type": "hello", "tile": "mc-1", "generation": 1, "bots": 2},
                {"type": "map", "seq": 1, "region": {"x0": 0, "z0": 0, "w": 2, "h": 2},
                 "cells": base64.b64encode(bytes([3, 64] * 4)).decode()}]
        server = FakeViewerServer(self, "v4", self.minecraft(good))
        p = self.probe("minecraft", self.tile("minecraft", server), "v4", server, takeover=True)
        self.assertTrue(p.ok, p.line())
        self.assertEqual(p.detail["mapColumns"], 4)
        self.assertIn("driveAckMs", p.detail, "the take-over waited for an acknowledged drive")
        unread = {**good[1], "cells": base64.b64encode(bytes(8)).decode()}
        malformed = {**good[1], "cells": base64.b64encode(bytes([3])).decode()}
        for messages, step, verdict in (
            ([{**good[0], "tile": "mc-2"}], "view hello", "inconclusive"),
            (good[:1], "view map", "inconclusive"),
            ([good[0], unread], "view map", "inconclusive"),
            ([good[0], malformed], "view map", "image_failure"),
        ):
            with self.subTest(step=step):
                server = FakeViewerServer(self, "v4", self.minecraft(messages))
                tile = self.tile("minecraft", server, host="i-0example0host00a")
                p = self.probe("minecraft", tile, "v4", server)
                self.assertEqual((p.ok, p.step), (False, step))
                self.assertEqual(p.attributed()["verdict"], verdict)

    def test_without_admission_a_view_socket_names_the_viewer(self):
        good = [{"type": "hello", "tile": "mc-1"}, {"type": "map", "region": {"w": 1, "h": 1},
                "cells": base64.b64encode(bytes([3, 64])).decode()}]
        server = FakeViewerServer(self, "v4", self.minecraft(good))
        self.assertTrue(self.probe("minecraft", self.tile("minecraft", server), "v4", server, admit=None).ok)
        self.assertEqual(server.first[0], {"viewer": "v-1"})

    def test_a_probe_line_carries_no_url_host_or_token(self):
        server = FakeViewerServer(self, "v4", lambda s, srv: None)
        tile = self.tile("windows", server)
        p = self.probe("windows", tile, "v4", server)
        text = json.dumps(p.line())
        for secret in ("tiles.fcvm.dev", "127.0.0.1", "v1.9.v-1.mac", str(server.port)):
            self.assertNotIn(secret, text)

    def test_every_tile_the_state_names_is_expected_and_a_missing_mode_fails(self):
        state = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "running"},
                           {"id": "fcvm:2", "half": "fcvm", "phase": "waiting_capacity"},
                           {"id": "fcvm:3", "half": "fcvm", "phase": "borrowed", "borrowed": {"viewer": "v-9"}}],
                 "windows": {"tiles": [{"id": "win:1", "phase": "running"}]},
                 # A lent server keeps its URLs: everyone watches it, so it is checked.
                 "minecraft": {"tiles": [{"id": "mc:1", "phase": "borrowed", "borrowed": {"viewer": "v-9"},
                                          "frame_url": "wss://mc-1-abcdefgh.tiles.fcvm.dev/view"}]},
                 "aggregates": [{"id": "agg:h", "half": "fcvm", "frame_url": None, "frame_url_v4": None}]}
        jobs, failed = smoke.sweep_jobs(state, ("wall", "windows", "minecraft", "phones"), "v4", None, "v-1", [])
        self.assertEqual([j[2]["id"] for j in jobs], ["fcvm:1", "win:1", "mc:1"])
        self.assertEqual([(f.mode, f.tile, f.error[1]) for f in failed],
                         [("wall", "fcvm:2", "the tile is not running"),
                          ("phones", None, "the coordinator reports no tiles of this mode")])
        self.assertFalse(smoke.settled(state, ("wall",)))
        self.assertTrue(smoke.settled({**state, "tiles": state["tiles"][:1]}, ("wall", "windows", "minecraft")))
        self.assertFalse(smoke.settled(state, ("potato",)))

    def test_a_stopped_tile_line_says_its_phase_and_failure_kind_but_no_message(self):
        state = {"tiles": [{"id": "fcvm:2", "half": "fcvm", "phase": "failed",
                            "error": "host gpu-host-7 at 10.1.2.3 refused",
                            "failure": {"kind": "start_failed", "message": "on gpu-host-7", "retry_at": 5}}]}
        _, failed = smoke.sweep_jobs(state, ("wall",), "v4", None, "v-1", [])
        line = failed[0].line()
        self.assertEqual(line["seen"], {"phase": "failed", "failure": "start_failed", "error": True})
        text = json.dumps(line)
        for secret in ("gpu-host-7", "10.1.2.3"):
            self.assertNotIn(secret, text)
        # A word that is not a fixed word is dropped, not printed.
        odd = smoke.tile_not_running({"phase": "Failed on host-1", "failure": {"kind": None}})
        self.assertEqual(odd, {"phase": None, "failure": None, "error": False})

    def test_the_viewer_must_have_its_family_and_with_single_family_only_it(self):
        with patch.object(smoke, "reaches", lambda f: f == "v4"):
            smoke.prove_viewer("v4", single=True)
            with self.assertRaises(RuntimeError):
                smoke.prove_viewer("v6", single=False)
        with patch.object(smoke, "reaches", lambda f: True), self.assertRaises(AssertionError):
            smoke.prove_viewer("v4", single=True)
        with patch.object(smoke, "reaches", lambda f: True):
            smoke.prove_viewer("v6", single=False)

    def test_no_decoder_blocks(self):
        with patch.object(smoke.shutil, "which", return_value=None), self.assertRaises(RuntimeError):
            smoke.decode([b"\x00"], 1, 1)

    def test_a_failed_tile_fails_the_run_with_its_step(self):
        out = io.StringIO()
        with patch.object(smoke, "main", return_value=2), contextlib.redirect_stdout(out), \
                self.assertRaises(SystemExit):
            smoke.run(["--modes", "windows"])
        self.assertEqual(json.loads(out.getvalue().splitlines()[-1]),
                         {"status": "failed", "step": "viewer path", "errorType": "AssertionError",
                          "error": "a tile failed the viewer path"})


def jpeg(source, size="640x360"):
    """One JPEG picture of an ffmpeg lavfi source, as a renders host serves a page's screenshot."""
    return subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", source + (":" if "=" in source else "=") + "size=" + size,
                           "-frames:v", "1", "-f", "image2pipe", "-c:v", "mjpeg", "pipe:1"],
                          check=True, capture_output=True).stdout


class FakeRendersHost:
    """A renders host's frame socket on loopback as a viewer meets it (fleet/PROTOCOL.md, "The frame
    socket"): TLS with a throwaway CA, the WebSocket upgrade, the viewer's `want`, the hello and the
    tiles' renders; and the images, over HTTPS on the same name and port. `images` maps (side, page)
    to the JPEG, or the ordered list of JPEGs, the tile's renders name; a tile without one sends no
    render. An image whose sha256 is in `not_found` answers 404. After a render whose image is in
    `hold`, nothing more is sent until that image has been requested. `hello_at=False` leaves `at`
    out of the hello. A socket needs ADMISSION as its first message, and an image the unused grant of
    an open socket; `holes` names the checks this host does not make. Once a socket was refused the
    open ones are sent renders all the time, for the grants the probe then asks with.

    Nothing here depends on how long anything takes. Its grants end by `clock`, which only the test
    moves (`outlast_grant`). It refuses a socket that sends nothing once `silent` says that nothing
    will come. After each write of renders an `idle` message says that no more follow, or none until
    the held image has been asked for, so a probe that `socket_class` made waits for no deadline."""

    ADMISSION = "v1.9.v-1.mac"

    def __init__(self, test, family, pages, images, render_at=None, not_found=(), hold=(), hello_at=True, holes=(),
                 grants=True):
        import ssl as _ssl
        # The images asked for, and those asked for once the probe checks refusals.
        self.pages, self.first, self.gets, self.later = pages, [], [], []
        self.images = {k: v if isinstance(v, list) else [v] for k, v in images.items()}
        self.render_at, self.hello_at = render_at, hello_at
        sha = lambda body: hashlib.sha256(body).hexdigest()
        self.not_found, self.hold = {sha(b) for b in not_found}, {sha(b) for b in hold}
        self.by_sha = {sha(body): body for bodies in self.images.values() for body in bodies}
        self.requested, self.changed = set(), threading.Condition()
        self.clock, self.silent = 0.0, threading.Event()
        # Of each grant given and unused: its socket, side, page and sha256, and when it ends.
        self.holes, self.grants, self.given, self.open = holes, grants, {}, None
        self.checking = threading.Event()
        af, host = (socket.AF_INET, "127.0.0.1") if family == "v4" else (socket.AF_INET6, "::1")
        self.listener = socket.socket(af, socket.SOCK_STREAM)
        self.listener.bind((host, 0))
        self.listener.listen(16)
        self.port, self.host = self.listener.getsockname()[1], host
        test.addCleanup(self.listener.close)
        self.context = _ssl.SSLContext(_ssl.PROTOCOL_TLS_SERVER)
        self.context.load_cert_chain(CERTS["cert"], CERTS["key"])
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            try:
                raw, _ = self.listener.accept()
            except OSError:
                return
            threading.Thread(target=self.one, args=(raw,), daemon=True).start()

    def one(self, raw):
        try:
            with self.context.wrap_socket(raw, server_side=True) as s:
                self.answer(s)
        except OSError:
            pass

    def answer(self, s):
        head = b""
        while b"\r\n\r\n" not in head:
            head += s.recv(1)
        if b"upgrade: websocket" not in head.lower():
            path = head.split(b" ")[1].decode()
            auth = re.search(rb"\r\nauthorization: Bearer ([^\r]+)\r\n", head, re.I)
            grant = auth[1].decode() if auth else None
            given = self.given.get(grant) if path == "/shot" else None
            if given and "used" not in self.holes:
                del self.given[grant]
            if given and not (given[0] is self.open or "ended" in self.holes) or given and (
                    self.clock > given[4] and "expired" not in self.holes):
                given = None
            sha = given[3] if given else None
            if given:
                (self.later if self.checking.is_set() else self.gets).append(f"/shot/{given[1]}/{given[2]}/{sha}.jpg")
            elif grant is None and "none" in self.holes or grant == self.ADMISSION and "admission" in self.holes:
                sha = next(iter(self.by_sha))
            body = self.by_sha[sha] if sha and sha not in self.not_found else b""
            status = b"200 OK" if body else b"404 Not Found" if sha else b"401 Unauthorized"
            if sha:
                with self.changed:
                    self.requested.add(sha)
                    self.changed.notify_all()
            s.sendall(b"HTTP/1.1 " + status + b"\r\nContent-Type: image/jpeg\r\nContent-Length: "
                      + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
            return
        key = [l.split(b":", 1)[1].strip() for l in head.split(b"\r\n") if l.lower().startswith(b"sec-websocket-key")][0]
        accept = base64.b64encode(hashlib.sha1(key + b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
        s.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                  b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        while not (s.pending() or select.select([s], [], [], 0.05)[0] or self.silent.is_set()):
            pass
        try:
            first = None if self.silent.is_set() else read_client_message(s)
        except IndexError:
            first = None
        if first != {"admit": self.ADMISSION} and "socket" not in self.holes:
            with self.changed:
                self.checking.set()
                self.changed.notify_all()
            s.sendall(b"\x88\x02" + struct.pack(">H", 1008))
            return
        self.first.append(first)
        # One socket a viewer: this one ends the other, whose own thread closes it, as two threads must
        # not write one TLS socket.
        me = s
        with self.changed:
            self.open = me
            self.changed.notify_all()
        def granted(side, page, sha):
            if not self.grants:
                return {}
            grant = "v1.%d.image.%d.%s" % (time.time() + smoke.GRANT_SECONDS, len(self.given), os.urandom(32).hex())
            self.given[grant] = (me, side, page, sha, self.clock + smoke.GRANT_SECONDS)
            return {"grant": grant}
        now = int(time.time() * 1000)
        hello = {"type": "hello", "v": 1, "at": now, "sides": ["fcvm", "kitesurf"],
                 "pages": [{"id": p, "url": f"https://{p}/"} for p in self.pages],
                 "shot": "/shot"}
        if not self.hello_at:
            del hello["at"]
        send_server(s, hello)
        # The renders go out in one write, so a viewer reading one finds the rest already there,
        # until a held image: then nothing more until the viewer has asked for it.
        batch = types.SimpleNamespace(data=[])
        batch.sendall = batch.data.append
        for seq, ((side, page), bodies) in enumerate(self.images.items()):
            for n, body in enumerate(bodies):
                sha = hashlib.sha256(body).hexdigest()
                send_server(batch, {"type": "render", "side": side, "page": page, "seq": seq * 100 + n,
                                    "at": self.render_at if self.render_at is not None else int(time.time() * 1000),
                                    "ms": 288.8, "ok": True, "sha256": sha, "bytes": len(body), "level": 1, "skipped": 0,
                                    **granted(side, page, sha)})
                if sha in self.hold:
                    send_server(batch, {"type": "idle", "until": sha})
                    s.sendall(b"".join(batch.data))
                    batch.data.clear()
                    with self.changed:
                        self.changed.wait_for(lambda: sha in self.requested or self.open is not me, timeout=120)
        send_server(batch, {"type": "idle", "until": None})
        s.sendall(b"".join(batch.data))
        with self.changed:
            self.changed.wait_for(lambda: self.checking.is_set() or self.open is not me, timeout=120)
        while self.checking.is_set() and self.open is me:
            (side, page), bodies = next(iter(self.images.items()))
            sha = hashlib.sha256(bodies[-1]).hexdigest()
            send_server(s, {"type": "render", "side": side, "page": page, "ok": True, "sha256": sha,
                            "at": int(time.time() * 1000), **granted(side, page, sha)})
            time.sleep(0.02)
        if self.open is not me:
            s.sendall(b"\x88\x02" + struct.pack(">H", 1008))
            s.shutdown(socket.SHUT_RDWR)

    def outlast_grant(self, connection):
        """Ends every grant given so far, and reads on to a render whose grant came after that."""
        self.clock += smoke.GRANT_SECONDS + smoke.GRANT_PAST_SECONDS
        while True:
            opcode, payload = connection.message(time.monotonic() + 120)
            given = self.given.get(json.loads(payload).get("grant")) if opcode == 1 else None
            if given and given[4] > self.clock:
                return

    def refused_socket(self, real):
        """The probe's own check, telling the host when its socket will send nothing."""
        def check(connect, first, probe):
            if first is not None:
                return real(connect, first, probe)
            self.silent.set()
            try:
                real(connect, first, probe)
            finally:
                self.silent.clear()
        return check

    def socket_class(host, real):
        """`real`, whose reads end at once, as at their deadline, while the host has said that nothing
        more comes, and otherwise wait for what does."""
        class Told(real):
            idle = ()

            def message(self, deadline):
                if self.idle:
                    until = self.idle[0]
                    if until not in host.requested if until else not host.checking.is_set():
                        raise TimeoutError("the host sends nothing more")
                    self.idle = ()
                opcode, payload = super().message(max(deadline, time.monotonic() + 120))
                if opcode == 1 and payload.startswith(b'{"type": "idle"'):
                    self.idle = (json.loads(payload)["until"],)
                return opcode, payload
        return Told


class PagesProbeTests(unittest.TestCase):
    """Pages mode (`?mode=pages`): from a viewer's side, every page the renders host lists, on
    each side the page draws, is a decoded picture of a page's size that is not flat, over the
    family checked."""

    PAGES = ("example.com", "example.org")

    @classmethod
    def setUpClass(cls):
        cls.dir = tempfile.TemporaryDirectory()
        make_certs(cls.dir.name)
        cls.picture, cls.blank, cls.small = jpeg("testsrc"), jpeg("color=c=white"), jpeg("testsrc", "64x48")
        # Another page's picture: an image a tile showed before its latest.
        cls.earlier = jpeg("testsrc2")

    @classmethod
    def tearDownClass(cls):
        cls.dir.cleanup()

    def every_tile(self, body=None):
        return {(side, page): body or self.picture for side in ("fcvm", "kitesurf") for page in self.PAGES}

    def state(self, server=None, family="v4", pages=PAGES):
        port = f":{server.port}" if server else ""
        renders = {"host": "i-0example0renders", "pages": [{"id": p, "url": f"https://{p}/"} for p in pages],
                   "report": {"serving": True}, "report_at": 1}
        if family == "v4":
            renders["frame_url_v4"] = f"wss://renders-h1-abcd1234-v4.tiles.fcvm.dev{port}/frames"
        else:
            renders["frame_url"] = f"wss://renders-h1-abcd1234.tiles.fcvm.dev{port}/frames"
        return {"renders": renders}

    def probe(self, server, family="v4", state=None):
        state = state or self.state(server, family)
        [(half, tile)] = smoke.tiles_of(state, "pages")
        addr = ipaddress.ip_address(server.host)
        with patch.object(smoke, "lookup", lambda host, fam, r: [addr]), \
                patch.dict(os.environ, {"SMOKE_CA_FILE": CERTS["ca"]}), \
                patch.object(smoke, "declared_ports", lambda m, f, h="fcvm": {server.port}), \
                contextlib.ExitStack() as stack:
            if isinstance(server, FakeRendersHost):
                stack.enter_context(patch.object(smoke, "Socket", server.socket_class(smoke.Socket)))
                stack.enter_context(patch.object(smoke, "refused_socket", server.refused_socket(smoke.refused_socket)))
                stack.enter_context(patch.object(smoke, "outlast_grant", server.outlast_grant))
            return smoke.probe_tile("pages", half, tile, family, "v1.9.v-1.mac", "v-1", ["192.0.2.53"])

    def test_pages_is_a_mode_the_smoke_can_be_asked_for(self):
        self.assertIn("pages", smoke.MODES)
        self.assertEqual(smoke.arguments(["--modes", "wall,pages"])["modes"], ("wall", "pages"))

    def test_a_host_that_serves_every_page_passes_over_each_family(self):
        for family in ("v4", "v6"):
            with self.subTest(family=family):
                server = FakeRendersHost(self, family, self.PAGES, self.every_tile())
                p = self.probe(server, family)
                self.assertTrue(p.ok, p.line())
                self.assertEqual((p.detail["pages"], p.detail["tiles"]), (2, 4))
                self.assertEqual((p.detail["width"], p.detail["height"]), (640, 360))
                self.assertGreaterEqual(p.detail["lumaSpreadMin"], smoke.FLAT_SPREAD)
                self.assertEqual((p.detail["admissionChecks"], p.detail["expiryChecked"]), ("passed", True))
                # The admission first, on the probe's socket and on the one that took its place.
                self.assertEqual(server.first, [{"admit": server.ADMISSION}] * 2)
                self.assertEqual(sorted(server.gets), sorted(
                    f"/shot/{side}/{page}/{hashlib.sha256(self.picture).hexdigest()}.jpg"
                    for side in ("fcvm", "kitesurf") for page in self.PAGES))

    def test_one_thread_of_the_fake_host_writes_each_socket(self):
        # Two threads that write one TLS socket corrupt its stream or the process: the newer socket's
        # thread closed the older one while that one's sent renders (CI, 2026-12-24).
        writers, closed = {}, []
        class Watched(ssl.SSLSocket):
            def sendall(self, *args):
                writers.setdefault(self, set()).add(threading.get_ident())
                return super().sendall(*args)
            def shutdown(self, how):
                writers.setdefault(self, set()).add(threading.get_ident())
                closed.append(how)
                return super().shutdown(how)
        host = FakeRendersHost(self, "v4", self.PAGES, self.every_tile())
        host.context.sslsocket_class = Watched
        p = self.probe(host)
        self.assertTrue(p.ok, p.line())
        self.assertTrue(closed, "no socket was closed by a newer one")
        self.assertEqual({len(threads) for threads in writers.values()}, {1})

    def test_a_host_that_gives_anything_without_an_admission_or_a_grant_fails(self):
        for hole, words in (("socket", "without a valid admission was served"), ("none", "without its grant"),
                            ("admission", "without its grant"), ("used", "without its grant"),
                            ("ended", "without its grant"), ("expired", "without its grant")):
            with self.subTest(hole=hole):
                p = self.probe(FakeRendersHost(self, "v4", self.PAGES, self.every_tile(), holes=(hole,)))
                self.assertFalse(p.ok, p.line())
                self.assertIn(words, p.error[1] or "", p.line())
        # A host that gives no grants fails: the checks cannot run on it.
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, self.every_tile(), grants=False))
        self.assertEqual((p.ok, p.error[1]), (False, "a render carries no grant for its image"))

    def test_a_probe_slower_than_a_grants_life_still_passes_on_a_host_that_serves(self):
        # A full run on a busy machine failed eight of these tests with "the renders host did not serve
        # an image its socket named", page 1 of kitesurf: the fake host ended its grants one second of
        # wall clock after it gave them, all at once, and the last of the four tiles was asked for later
        # than that. Here an hour passes at the first picture.
        real, now, decode = time.time, [0], smoke.decode_picture
        def slow(body):
            now[0] = 3600
            return decode(body)
        server = FakeRendersHost(self, "v4", self.PAGES, self.every_tile())
        with patch.object(time, "time", lambda: real() + now[0]), patch.object(smoke, "decode_picture", slow):
            p = self.probe(server)
        self.assertTrue(p.ok, p.line())
        self.assertEqual(p.detail["tiles"], 4)

    def test_the_expiry_check_holds_a_grant_past_its_life(self):
        # What the fake's clock stands in for: the socket is read, and kept, until the grant has ended.
        now, reads = [100.0], []
        class Connection:
            def message(self, deadline):
                reads.append(deadline)
                now[0] += 7
                if len(reads) % 2:
                    raise TimeoutError()
        with patch.object(smoke.time, "monotonic", lambda: now[0]):
            smoke.outlast_grant(Connection())
        self.assertGreaterEqual(now[0], 100 + smoke.GRANT_SECONDS + smoke.GRANT_PAST_SECONDS)
        self.assertEqual(set(reads), {100 + smoke.GRANT_SECONDS + smoke.GRANT_PAST_SECONDS})

    def test_no_renders_host_fails_the_mode(self):
        for state in ({}, {"renders": {"host": "i-0example0renders", "pages": []}}):
            with self.subTest(state=state):
                self.assertIsNone(smoke.tiles_of(state, "pages"))
                jobs, failed = smoke.sweep_jobs(state, ("pages",), "v4", None, "v-1", [])
                self.assertEqual(jobs, [])
                self.assertEqual([(f.mode, f.error[1]) for f in failed],
                                 [("pages", "the coordinator reports no tiles of this mode")])

    def test_a_renders_host_is_running_only_once_it_has_reported(self):
        # Codex on #2815: the coordinator publishes the frame names on hello, before the host's
        # frame socket listens; the first report is what says it serves (fleet/PROTOCOL.md,
        # report_at "absent before the first"). A legacy report without `serving` counts.
        named = self.state()
        named["renders"].pop("report"); named["renders"].pop("report_at")
        self.assertFalse(smoke.settled(named, ("pages",)))
        jobs, failed = smoke.sweep_jobs(named, ("pages",), "v4", None, "v-1", [])
        self.assertEqual((jobs, [(f.mode, f.error[1]) for f in failed]), ([], [("pages", "the tile is not running")]))
        for report in ({"serving": True}, {}):
            ready = self.state()
            ready["renders"]["report"] = report
            with self.subTest(report=report):
                self.assertTrue(smoke.settled(ready, ("pages",)))
                self.assertEqual([j[0] for j in smoke.sweep_jobs(ready, ("pages",), "v4", None, "v-1", [])[0]], ["pages"])

    def test_a_report_from_before_the_hosts_latest_hello_is_not_serving(self):
        # Codex on #2815: a new connection replacing a held one keeps the old report
        # (fleet/core/src/renders.rs agent_hello), so a restarted host read as serving at once.
        stale = self.state()
        stale["renders"]["report_at"] = 2000
        stale["fleet"] = {"agents": {"since": 1, "hosts": [{"name": "i-0example0renders", "first_at": 1000, "last_at": 3000}]}}
        self.assertFalse(smoke.settled(stale, ("pages",)))
        # A report in the hello's own millisecond may be the old connection's (Codex on #2815):
        # the host reports on a schedule, so the next one decides.
        stale["renders"]["report_at"] = 3000
        self.assertFalse(smoke.settled(stale, ("pages",)))
        stale["renders"]["report_at"] = 3001
        self.assertTrue(smoke.settled(stale, ("pages",)))

    def test_a_renders_host_that_stopped_reporting_is_not_called_relaunched(self):
        # Codex on #2815: an agent reconnecting without restarting its renders read as a relaunch.
        before = self.state()
        seen = smoke.Replacements([("pages", smoke.tiles_of(before, "pages")[0][1])])
        after = self.state()
        after["renders"].pop("report_at")
        seen.see(after)
        self.assertEqual(seen.found("pages", "renders"), "after the probe the renders host had not reported since its latest hello")

    def test_an_empty_page_list_fails(self):
        server = FakeRendersHost(self, "v4", (), {})
        p = self.probe(server, state=self.state(server, pages=()))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "the renders host lists no pages")

    def test_a_host_whose_pages_are_not_the_coordinators_fails(self):
        server = FakeRendersHost(self, "v4", self.PAGES, self.every_tile())
        p = self.probe(server, state=self.state(server, pages=self.PAGES + ("example.net",)))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "the renders host's pages are not the coordinator's")

    def test_a_blank_picture_fails(self):
        images = self.every_tile()
        images[("kitesurf", "example.org")] = self.blank
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, images))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "every picture a page's tile sent is flat: a blank tile")
        self.assertEqual((p.seen["page"], p.seen["side"], p.seen["flatPictures"]), (1, "kitesurf", 1))

    def test_an_image_that_fails_its_checks_names_its_page_and_side(self):
        images = self.every_tile()
        images[("kitesurf", "example.org")] = b"not a picture"
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, images))
        self.assertFalse(p.ok)
        self.assertEqual((p.seen["page"], p.seen["side"]), (1, "kitesurf"), p.line())

    def test_a_socket_failure_after_a_404_names_no_tile(self):
        # A 404, a flat picture or a good one is not a failure of that tile: a later, unrelated
        # failure must not name it.
        for answer in ((404, b""), (200, self.blank), (200, self.picture)):
            with self.subTest(status=answer[0], flat=answer[1] == self.blank):
                self.assert_a_later_failure_names_no_tile(answer)

    def assert_a_later_failure_names_no_tile(self, answer):
        now = time.time() * 1000
        messages = [{"type": "hello", "at": now, "pages": [{"id": p} for p in self.PAGES],
                     "shot": "/shot"},
                    {"type": "render", "ok": True, "side": "kitesurf", "page": self.PAGES[1],
                     "at": now, "sha256": hashlib.sha256(answer[1]).hexdigest(), "grant": "g"}]

        class Connection:
            def send(self, message):
                pass

            def message(self, deadline):
                if not messages:
                    raise TimeoutError()
                m = messages.pop(0)
                return 1, m if isinstance(m, bytes) else json.dumps(m).encode()

        def fetch(path, headers):
            messages.append(b"not json")
            return answer

        p = smoke.Probe("pages", "renders", "v4")
        with self.assertRaisesRegex(AssertionError, "not JSON"):
            smoke.prove_pages(Connection(), time.monotonic() + 4, p, fetch,
                              [{"id": page} for page in self.PAGES])
        self.assertIsNone(p.seen)

    def test_a_picture_smaller_than_a_page_fails(self):
        images = self.every_tile()
        images[("fcvm", "example.com")] = self.small
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, images))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "a page's picture is smaller than a rendered page")
        self.assertEqual((p.seen["page"], p.seen["side"], p.seen["width"], p.seen["height"]), (0, "fcvm", 64, 48))

    def test_a_missing_side_fails(self):
        images = {k: v for k, v in self.every_tile().items() if k[0] == "fcvm"}
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, images))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "the renders host sent no picture of a side the page draws")
        self.assertEqual(p.seen["side"], "kitesurf")

    def test_a_missing_page_fails(self):
        images = self.every_tile()
        del images[("fcvm", "example.org")]
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, images))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "a page's tile sent no picture in time")
        self.assertEqual(p.seen["missing"], [{"page": 1, "side": "fcvm"}])

    def test_a_render_kept_from_before_the_connection_is_not_news(self):
        # The host sends a new connection the latest render of each tile, whatever its age: one
        # made long before the hello says nothing of whether the host renders now.
        server = FakeRendersHost(self, "v4", self.PAGES, self.every_tile(), render_at=1)
        p = self.probe(server)
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "a page's tile sent no picture in time")
        self.assertEqual(p.seen["keptRenders"], 4)
        self.assertEqual(server.gets, [])

    def test_one_family_failing_fails_that_family(self):
        # The host serves over IPv6, and nothing listens where its IPv4 name leads.
        v6 = FakeRendersHost(self, "v6", self.PAGES, self.every_tile())
        self.assertTrue(self.probe(v6, "v6").ok)
        closed = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        closed.bind(("127.0.0.1", 0))
        port = closed.getsockname()[1]
        closed.close()
        dead = types.SimpleNamespace(host="127.0.0.1", port=port)
        p = self.probe(dead, "v4")
        self.assertFalse(p.ok)
        self.assertEqual((p.step, p.error[1]), ("connect", "ECONNREFUSED"))
        # A host that publishes no IPv4 name fails the IPv4 viewer before any connection.
        [(half, tile)] = smoke.tiles_of(self.state(v6, "v6"), "pages")
        p = smoke.probe_tile("pages", half, tile, "v4", None, "v-1", [])
        self.assertEqual((p.ok, p.error[1]), (False, "the coordinator publishes no URL for this tile in this family"))

    def shot(self, side, page, body):
        return f"/shot/{side}/{page}/{hashlib.sha256(body).hexdigest()}.jpg"

    def test_a_tiles_latest_render_is_fetched_not_a_stale_one(self):
        # Stand-in review of #2785, finding 1: the host queues a render per tile every 500 ms and
        # keeps four images a tile, so a probe that fetches renders in arrival order can ask only
        # for images already gone. The page fetches a tile's current image; so must the probe.
        images = self.every_tile()
        images[("fcvm", "example.com")] = [self.earlier, self.picture]
        server = FakeRendersHost(self, "v4", self.PAGES, images, not_found=[self.earlier])
        p = self.probe(server)
        self.assertTrue(p.ok, p.line())
        self.assertEqual([g for g in server.gets if g.startswith("/shot/fcvm/example.com/")],
                         [self.shot("fcvm", "example.com", self.picture)])

    def test_a_host_that_answers_404_for_every_image_says_so(self):
        # Stand-in review of #2785, finding 1: an all-404 host is not "no picture in time".
        server = FakeRendersHost(self, "v4", self.PAGES, self.every_tile(), not_found=[self.picture])
        p = self.probe(server)
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "the renders host answered 404 for every image its socket named")
        self.assertEqual(p.seen["notFound"], 4)

    def test_a_404_is_followed_by_the_tiles_next_render(self):
        # Stand-in review of #2785, finding 4: the tile moved on while its image was fetched.
        images = self.every_tile()
        images[("kitesurf", "example.org")] = [self.earlier, self.picture]
        server = FakeRendersHost(self, "v4", self.PAGES, images, not_found=[self.earlier], hold=[self.earlier])
        p = self.probe(server)
        self.assertTrue(p.ok, p.line())
        self.assertEqual(p.detail["notFound"], 1)
        self.assertEqual([g for g in server.gets if g.startswith("/shot/kitesurf/example.org/")],
                         [self.shot("kitesurf", "example.org", b) for b in (self.earlier, self.picture)])

    def test_a_flat_picture_is_followed_by_the_tiles_next_render(self):
        # Stand-in review of #2785, finding 4: a page drawn blank for a moment, then drawn.
        images = self.every_tile()
        images[("fcvm", "example.org")] = [self.blank, self.picture]
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, images, hold=[self.blank]))
        self.assertTrue(p.ok, p.line())
        self.assertEqual(p.detail["flatPictures"], 1)

    def test_a_hello_without_its_time_fails(self):
        # Stand-in review of #2785, finding 2: without `at` no render can be told from a kept one.
        p = self.probe(FakeRendersHost(self, "v4", self.PAGES, self.every_tile(), hello_at=False))
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "the frame socket's hello carries no time")

    def test_a_renders_host_the_coordinator_lists_no_pages_for_fails(self):
        # Stand-in review of #2785, finding 3: /live carries `pages` whenever it carries a host.
        server = FakeRendersHost(self, "v4", self.PAGES, self.every_tile())
        state = self.state(server)
        del state["renders"]["pages"]
        p = self.probe(server, state=state)
        self.assertFalse(p.ok)
        self.assertEqual(p.error[1], "the coordinator lists no pages for the renders host")

    def test_the_pages_constants_are_the_pages(self):
        source = (HERE.parent / "web" / "core" / "pages-frames.ts").read_text()
        self.assertIn('export const SIDES = ["fcvm", "kitesurf"] as const;', source)
        self.assertEqual(smoke.PAGES_SIDES, ("fcvm", "kitesurf"))
        self.assertIn(f"export const KEPT_BEFORE_HELLO_MS = {smoke.KEPT_BEFORE_HELLO_MS};", source)
        ports = json.loads((HERE.parent / "published-ports.json").read_text())
        self.assertEqual(smoke.declared_ports("pages", "v4"), {ports["gpu_host_ipv4"]["sni_port"]})
        self.assertEqual(smoke.declared_ports("pages", "v6"), {ports["ipv6_port"]})


class ViewerPathFlowTests(unittest.TestCase):
    """main() with modes: it waits for every mode to settle, probes every tile, borrows a
    Minecraft server and gives it back, and needs a potato catch it saw."""

    def test_one_wall_tile_is_also_asked_for_std_alone_after_the_others(self):
        failed, _, probed, lines = self.run_flow()
        swept = [p[0] for p in probed if not p[3]]  # without the take-over, which comes last
        self.assertEqual((failed, swept.count("wall std"), swept[-1]), (0, 1, "wall std"), lines)

    def wall_verdicts(self, refuses):
        failed, _, _, lines = self.run_flow(refuses=refuses)
        summary = next(l for l in lines if "attribution" in l)
        return failed, [e["verdict"] for e in summary["attribution"] if e["mode"] == "wall"]

    def test_an_image_that_does_not_know_q_is_not_blamed(self):
        # Every wall tile refuses q=mid and serves the plain request: an image cut before q.
        self.assertEqual(self.wall_verdicts(("mid",)), (1, ["inconclusive", "pass"]))

    def test_a_wall_tile_that_refuses_the_plain_request_too_counts_against_its_image(self):
        self.assertEqual(self.wall_verdicts(("mid", "std")), (2, ["image_failure", "image_failure"]))

    def test_every_tile_that_refuses_the_pages_request_is_asked_for_the_plain_one(self):
        # A wall of a broken image: one tile left inconclusive would leave the release gate
        # without a verdict (#3016).
        def second(state):
            state["tiles"].append(dict(state["tiles"][0], id="t:9", slot="s-9", host="h-9"))
        # The plain requests go out together: in turn, a wall of stalled ones outlasts the token
        # they carry and the run. Neither is answered here before both are asked.
        both = threading.Barrier(2, timeout=60)
        class Refuses:
            def __contains__(self, quality):
                if quality == "std":
                    both.wait()
                return True
        _, _, _, lines = self.run_flow(refuses=Refuses(), shape=second)
        entries = next(l for l in lines if "attribution" in l)["attribution"]
        self.assertEqual([(e["tile"], e["verdict"]) for e in entries if e["mode"] == "wall"],
                         [(t, "image_failure") for t in ("t:1", "t:9", "t:1", "t:9")])

    def test_the_release_gate_rolls_back_a_wall_that_refuses_both_requests(self):
        # #3016: the smoke's own summary, read by the gate that decides on it.
        gate = load("release_gate", "../ami/release_gate.py")
        host = "i-0example0host00a"
        def on_the_release(state):
            for tile in [t for m in (state, *(state[m] for m in ("phones", "windows", "minecraft"))) for t in m["tiles"]]:
                tile["host"] = host
            for service in ("potato", "starts"):
                state[service]["host"] = host
        digest = gate.attribution_digest(host)
        held = {"generation": 2, "build_id": "b-2", "verified": False, "rollback": False,
                "placement": {"current": True, "settled": True, "digest": "d" * 64, "changed_kinds": ["host"],
                              "release_hosts": [digest], "release_tiles": []}}
        def verdict(refuses):
            _, _, _, lines = self.run_flow(refuses=refuses, shape=on_the_release, modes=gate.MODES)
            v6 = next(l for l in lines if "attribution" in l)
            with patch.object(gate, "placement_problem", lambda status: None), \
                    patch.object(gate, "redact", lambda status: status), \
                    patch.object(gate, "receipt", lambda status: status["build_id"]), \
                    patch.object(gate, "invoke", lambda payload, run: held):
                return gate.decide(held, json.dumps(dict(v6, family="v4")), json.dumps(v6), None)
        payload, problem = verdict(("mid", "std"))
        self.assertIsNone(problem)
        self.assertEqual((payload["action"], payload["evidence"]["hosts"]), ("rollback", [digest]))
        payload, problem = verdict(("mid",))
        self.assertEqual((payload, problem), (None, "no verdict: v4 has an inconclusive probe"))

    def test_the_std_probe_takes_the_tile_as_it_is_after_the_sweep(self):
        new = "wss://y.tiles.fcvm.dev/frames"
        def relaunch(state, queue):
            state["tiles"][0]["frame_url"] = new
            queue.append({"type": "admission", "capacity": 500, "direct": {"value": "tok-new"}})
            queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
        std = []
        failed, _, _, lines = self.run_flow(during_sweep=relaunch, std_seen=std, tick=0.1)
        self.assertEqual((failed, std), (0, [(new, "tok-new")]), lines)

    def test_the_std_probe_is_made_when_the_sweeps_tile_has_stopped(self):
        def stop(state, queue):
            state["tiles"][0]["phase"] = "restoring"
            queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
        _, _, probed, lines = self.run_flow(during_sweep=stop, tick=0.1)
        self.assertEqual([i for m, i, _, _ in probed if m == "wall std"], ["t:1"], lines)

    def test_the_std_probe_takes_a_running_tile_over_a_stopped_one(self):
        def stop(state, queue):
            state["tiles"][0]["phase"] = "restoring"
            state["tiles"].append(dict(state["tiles"][0], id="t:9", slot="s-9", phase="running"))
            queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
        _, _, probed, lines = self.run_flow(during_sweep=stop, tick=0.1)
        self.assertEqual([i for m, i, _, _ in probed if m == "wall std"], ["t:9"], lines)

    def test_the_std_probe_prefers_a_tile_one_host_serves(self):
        std = []
        def second(state):
            state["tiles"].append(dict(state["tiles"][0], id="t:9", slot="s-9", host="h-9"))
        failed, _, probed, lines = self.run_flow(shape=second, std_seen=std)
        self.assertEqual([i for m, i, _, _ in probed if m == "wall std"], ["t:9"], lines)

    def run_flow(self, refuses=None, during_sweep=None, std_seen=None, shape=None, tick=1, claim="committed", catch=True, drop_claim=False, claims=None, claimed_at=None,
                 refused=None, refuse_probes=None, refusal=None, modes=smoke.MODES):
        """`claims`: the receipts the claims get in turn, as (outcome, reason); after them every
        claim gets `claim`. `claimed_at` collects the clock at each claim sent. `refused`: the
        wall tile's probe is refused, and the snapshots it names are sent next (before the
        claim's receipt), each the wall tile's fields as the coordinator then reports them.
        `refuse_probes`: which of the wall's probes are refused, by their place; the rest pass.
        `refusal`: the step and error of a refused one, for a refused connection's."""
        clock, sent, probed, opened = [100.0], [], [], []
        claims = list(claims or [])
        tile = lambda i, **k: {"id": f"t:{i}", "slot": f"s-{i}", "half": "fcvm", "phase": "running",
                               "frame_url": "wss://x.tiles.fcvm.dev/frames", "frame_url_v4": None, **k}
        state = {"tiles": [tile(1, vm="us-east-1/i-0example0tile00a")], "phones": {"tiles": [tile(2)]}, "windows": {"tiles": [tile(3, phase="restoring")]},
                 "minecraft": {"tiles": [tile(4)]}, "potato": {"capacity": 4, "round": {"seq": 7}},
                 "starts": {"host": "i-0example0host00a", "url": "wss://starts-h1-abcd1234.fcvm.dev/starts/v1",
                            "v4_url": "wss://starts-h1-abcd1234-v4.fcvm.dev/starts/v1"},
                 "renders": {"host": "i-0example0renders", "pages": [{"id": "example.com", "url": "https://example.com/"}],
                             "report": {}, "report_at": 1,
                             "frame_url": "wss://renders-h1-abcd1234.tiles.fcvm.dev/frames"}}
        if refuses is not None:
            state["tiles"][0]["host"] = "h-1"
        if shape is not None:
            shape(state)
        real = smoke.probe_tile
        class Live:
            def __init__(self, url="", *a, **k):
                if "?h=180" in url:  # a wall tile's frame socket, which `refuses` names
                    if ("mid" if "q=mid" in url else "std") in refuses:
                        raise smoke.UpgradeRefused("WebSocket upgrade refused", status=400)
                opened.append(self)
                # Each connection is its own viewer with its own direct token.
                self.viewer = "v-1" if len(opened) == 1 else f"v-{len(opened)}"
                token = "tok" if len(opened) == 1 else f"tok-{len(opened)}"
                self.queue = [{"type": "hello", "viewer": self.viewer},
                              {"type": "admission", "capacity": 500, "direct": {"value": token}},
                              {"type": "snapshot", "state": copy.deepcopy(state)}]
            def send(self, m):
                if m.get("type") != "intent":
                    return
                if drop_claim and m["name"] == "claim_minecraft" and len(opened) == 1:
                    # The connection closed while the probe was not reading: the claim never
                    # leaves, and the probe claims again on a new connection.
                    raise ssl.SSLEOFError(8, "EOF occurred in violation of protocol")
                sent.append(m["name"])
                outcome, reason = "committed", None
                if m["name"] == "claim_minecraft":
                    outcome, reason = claims.pop(0) if claims else (claim, None)
                    if claimed_at is not None:
                        claimed_at.append(clock[0])
                receipt = {"type": "receipt", "id": m["id"], "outcome": outcome}
                if reason is not None:
                    receipt["reason"] = reason
                self.queue.append(receipt)
                if m["name"] == "claim_minecraft" and outcome == "committed":
                    state["minecraft"]["tiles"][0]["borrowed"] = {"viewer": self.viewer}
                    self.queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
            def message(self, deadline):
                clock[0] += tick
                if not self.queue:
                    if catch:
                        state["potato"]["round"]["seq"] += 1
                    state["windows"]["tiles"][0]["phase"] = "running"
                    return 1, json.dumps({"type": "snapshot", "state": copy.deepcopy(state)}).encode()
                return 1, json.dumps(self.queue.pop(0)).encode()
            def close(self): pass
        def probe(mode, half, t, family, admit, viewer, resolvers, takeover=None, std=False):
            probed.append(("wall std" if std else mode, t["id"], admit, bool(takeover)))
            p = smoke.Probe(mode, t["id"], family, smoke.tile_attribution(t))
            p.quality = "std" if std else None
            if std and std_seen is not None:
                std_seen.append((t["frame_url"], admit))
            if during_sweep is not None and mode == "wall" and not std:
                during_sweep(state, opened[-1].queue)
            walls = sum(m.startswith("wall") for m, *_ in probed)
            if refused is not None and mode == "wall" and (refuse_probes is None or walls in refuse_probes):
                p.step, p.error = refusal or ("connect", ("ConnectionRefusedError", "ECONNREFUSED"))
                for fields in refused if walls == min(refuse_probes or (1,)) else ():
                    state["tiles"][0].update(fields)
                    opened[-1].queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
                return p
            if refuses is not None and mode == "wall" and ("std" if std else "mid") in refuses:
                return real(mode, half, t, family, admit, viewer, resolvers, std=std)
            p.ok = True
            return p
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_viewer", lambda f, s: None), patch.object(smoke, "probe_tile", probe), \
                patch.object(smoke, "endpoint", lambda *a: ("x.tiles.fcvm.dev", 443)), \
                patch.object(smoke, "opener", lambda *a: None), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            failed = smoke.main(family="v6", modes=modes, relaunch=False, takeover=True)
        return failed, sent, probed, [json.loads(l) for l in out.getvalue().splitlines()]

    def test_a_refused_tile_the_coordinator_replaced_after_the_probe_says_so(self):
        # 50297428727 (2026-12-18): the IPv6 viewer's probe of `ec2:3` was refused, verdict
        # inconclusive with no cause. 2 to 8 s later the coordinator found the tile's instance
        # gone and launched the tile again; its log never said why and the smoke never looked.
        # The failed snapshot arrives while the take-over's claim waits for its receipt.
        gone = "instance i-0example0tile00a is stopping"
        failed, _, _, lines = self.run_flow(refused=[
            {"phase": "failed", "error": gone, "failure": {"kind": "relaunch_failed", "message": gone}},
            {"phase": "launching", "error": None, "failure": None, "vm": None},
            {"phase": "running", "vm": "us-east-1/i-0example0tile00b"}])
        self.assertEqual(failed, 1, lines)
        line = next(l for l in lines if l.get("tile") == "t:1")
        self.assertEqual(line["cause"], "after the probe the coordinator found its instance stopping "
                                        "and launched the tile again")
        self.assertNotIn("i-0", json.dumps(lines))
        # The verdict the release gate reads is unchanged.
        summary = next(l for l in lines if "attribution" in l)
        self.assertEqual([a["verdict"] for a in summary["attribution"] if a["tile"] == "t:1"], ["inconclusive"])

    GONE = "instance i-0example0tile00a is stopping"
    INTERRUPTED = [{"phase": "failed", "error": GONE, "failure": {"kind": "relaunch_failed", "message": GONE}},
                   {"phase": "launching", "error": None, "failure": None, "vm": None}]
    REPLACED = [{"phase": "running", "vm": "us-east-1/i-0example0tile00b"}]

    def wall_after(self, *refused, **options):
        """How many probes failed, what the wall was asked for in turn, its verdicts and the tiles
        the summary names as retried."""
        failed, _, probed, lines = self.run_flow(refused=[f for part in refused for f in part], **options)
        summary = next(l for l in lines if "attribution" in l)
        return (failed, [m for m, *_ in probed if m.startswith("wall")],
                [a["verdict"] for a in summary["attribution"] if a["mode"] == "wall"], summary.get("retried"))

    def test_a_tile_whose_instance_was_interrupted_is_probed_again_on_its_replacement(self):
        # #3189: two of 40 probes on 2026-12-29 fell between a spot stop and the replacement. The
        # sweep left no wall tile to ask for the plain request, so the replacement is asked too.
        self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED, refuse_probes=(1,)),
                         (0, ["wall", "wall", "wall std"], ["pass", "pass"], ["t:1"]))

    def test_a_plain_request_that_met_the_interruption_is_made_again(self):
        self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED, refuse_probes=(2,)),
                         (0, ["wall", "wall std", "wall std"], ["pass", "pass"], ["t:1"]))

    def test_a_replacement_that_does_not_answer_either_fails(self):
        self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED),
                         (1, ["wall", "wall"], ["inconclusive"], ["t:1"]))

    def test_a_replacement_that_refuses_the_plain_request_fails(self):
        self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED, refuse_probes=(1, 3)),
                         (1, ["wall", "wall", "wall std"], ["pass", "inconclusive"], ["t:1"]))

    def test_a_replacement_that_refuses_both_requests_counts_against_its_image(self):
        # As a tile of the sweep does: the plain request's 400 decides, the page's alone does not.
        for refuse_probes in ((1,), (1, 3)):
            with self.subTest(refuse_probes=refuse_probes):
                failed, asked, verdicts, retried = self.wall_after(
                    self.INTERRUPTED, self.REPLACED, refuse_probes=refuse_probes, refuses={"mid", "std"})
                self.assertEqual((failed, asked, retried), (2, ["wall", "wall", "wall std"], ["t:1"]))
                self.assertEqual(set(verdicts), {"image_failure"} if refuse_probes == (1,) else {"inconclusive"})

    def test_a_connection_closed_before_the_upgrade_was_answered_is_a_lost_one(self):
        for answer, name in ((b"", "WebSocketClosed"), (b"HTTP/1.1 101 Switch", "WebSocketClosed"),
                             (b"x" * 16400, "RuntimeError"), (b"HTTP/1.1 200 OK\r\n\r\n", None)):
            with self.subTest(answer=answer[:20]):
                here, there = socket.socketpair()
                there.sendall(answer)
                there.shutdown(socket.SHUT_WR)
                with self.assertRaises(RuntimeError) as caught:
                    smoke.Socket("wss://x.example.test/frames", opener=lambda *a: here)
                here.close(), there.close()
                got = type(caught.exception).__name__
                self.assertEqual(got == "WebSocketClosed", name == "WebSocketClosed", caught.exception)
                p = smoke.Probe("wall", "t:1", "v4")
                p.step, p.error = "connect", (got, str(caught.exception))
                self.assertEqual(smoke.met_no_instance(p), name == "WebSocketClosed")

    def test_an_interrupted_tile_with_no_replacement_fails_unretried(self):
        self.assertEqual(self.wall_after(self.INTERRUPTED, refuse_probes=(1,)), (1, ["wall"], ["inconclusive"], None))

    def test_a_tile_replaced_for_any_other_reason_is_not_probed_again(self):
        silent = "the renderer on i-0example0tile00a did not answer 3 checks in a row: timed out"
        for why in ([{"phase": "failed", "error": silent, "failure": {"kind": "relaunch_failed", "message": silent}}],
                    [{"generation": 9}], [{}]):
            with self.subTest(why=why):
                self.assertEqual(self.wall_after(why, self.REPLACED, refuse_probes=(1,)), (1, ["wall"], ["inconclusive"], None))

    def test_an_interrupted_tiles_other_faults_stand(self):
        # A tile with no URL in the family, or whose stream is wrong, was not failed by the stop.
        for refusal in (("published URL", ("AssertionError", "the coordinator publishes no URL for this tile in this family")),
                        ("frames", ("AssertionError", "every picture the tile sent is flat"))):
            with self.subTest(refusal=refusal):
                self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED, refuse_probes=(1,), refusal=refusal),
                                 (1, ["wall"], ["inconclusive"], None))

    def test_a_probe_that_failed_on_the_replacement_is_not_excused_by_the_first_instance(self):
        # The page's request passed on the first instance, which then stopped; the plain one
        # failed on the replacement, which nothing interrupted.
        def moved(state, queue):
            for fields in self.INTERRUPTED + self.REPLACED:
                state["tiles"][0].update(fields)
                queue.append({"type": "snapshot", "state": copy.deepcopy(state)})
        self.assertEqual(self.wall_after(during_sweep=moved, refuse_probes=(2,), tick=0.1),
                         (1, ["wall", "wall std"], ["pass", "inconclusive"], None))

    def test_only_the_instance_the_coordinator_names_excuses_a_probe(self):
        # The first replacement was missed between two snapshots, and it is the one that stopped.
        other = "instance i-0example0tile00c is stopping"
        named = [{"phase": "failed", "error": other, "failure": {"kind": "relaunch_failed", "message": other}}]
        self.assertEqual(self.wall_after(named, self.REPLACED, refuse_probes=(1,)), (1, ["wall"], ["inconclusive"], None))

    def test_a_silent_stream_or_a_fault_of_the_smoke_is_not_the_interruption(self):
        # A stream with no keyframe times out after its header; EMFILE is this machine's own.
        for refusal in (("first keyframe", ("TimeoutError", "timed out")), ("connect", ("OSError", "EMFILE")),
                        ("decode", ("OSError", "EMFILE"))):
            with self.subTest(refusal=refusal):
                self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED, refuse_probes=(1,), refusal=refusal),
                                 (1, ["wall"], ["inconclusive"], None))

    def test_an_interrupted_tile_that_was_unreachable_or_closed_its_stream_is_probed_again(self):
        for refusal in (("connect", ("TimeoutError", "timed out")), ("connect", ("OSError", "EHOSTUNREACH")),
                        ("first keyframe", ("ConnectionResetError", "ECONNRESET"))):
            with self.subTest(refusal=refusal):
                self.assertEqual(self.wall_after(self.INTERRUPTED, self.REPLACED, refuse_probes=(1,), refusal=refusal),
                                 (0, ["wall", "wall", "wall std"], ["pass", "pass"], ["t:1"]))

    def test_a_take_over_claimed_on_a_new_connection_is_that_connections(self):
        # Greptile on #2003: a claim sent again on a new connection belongs to that connection's
        # viewer, so the take-over must look for that viewer and stream with that token.
        failed, sent, probed, lines = self.run_flow(drop_claim=True)
        self.assertEqual(failed, 0, lines)
        self.assertEqual(sent, ["claim_minecraft", "release_minecraft"])
        self.assertEqual([(m, i, a) for m, i, a, t in probed if t], [("minecraft", "t:4", "tok-2")])

    def test_every_mode_is_probed_after_it_settles_and_the_borrow_is_returned(self):
        failed, sent, probed, lines = self.run_flow()
        self.assertEqual(failed, 0, lines)
        self.assertEqual(sorted(i for _, i, _, t in probed if not t), ["renders", "starts", "t:1", "t:1", "t:2", "t:3", "t:4"])
        self.assertEqual([(m, i, a) for m, i, a, t in probed if t], [("minecraft", "t:4", "tok")])
        self.assertEqual(sent, ["claim_minecraft", "release_minecraft"])
        self.assertTrue(any(l.get("mode") == "potato" and l.get("ok") for l in lines))

    def test_a_refused_take_over_and_no_catch_fail(self):
        failed, sent, _, lines = self.run_flow(claim="refused", catch=False)
        self.assertEqual(failed, 2)
        self.assertEqual(sent, ["claim_minecraft"], "nothing was lent, so nothing is given back")
        errors = {l.get("error") for l in lines if l.get("ok") is False}
        self.assertEqual(errors, {"the coordinator refused the take-over: an unlisted reason",
                                  "no verified catch while the smoke watched"})

    def test_a_take_over_refused_for_the_borrow_cooldown_waits_it_out_and_claims_again(self):
        # 45149219637 (2026-11-23): the IPv6 viewer claimed 49 s after the previous run's IPv6
        # viewer, from another runner in the same /64, gave its server back. The coordinator's
        # per-client cooldown refused it, and the smoke failed on its own previous run.
        claimed_at = []
        failed, sent, probed, lines = self.run_flow(
            claims=[("refused", "your last server was returned 49 s ago; borrow again in 11 s")],
            claimed_at=claimed_at)
        self.assertEqual(failed, 0, lines)
        self.assertEqual(sent, ["claim_minecraft", "claim_minecraft", "release_minecraft"])
        # What the receipt said was left, plus the clock skew; and the passing line says so.
        self.assertGreaterEqual(claimed_at[1] - claimed_at[0], 11 + smoke.CLOCK_SKEW_SECONDS)
        self.assertLess(claimed_at[1] - claimed_at[0], smoke.minecraft_claim_cooldown_seconds())
        self.assertEqual([(m, i) for m, i, a, t in probed if t], [("minecraft", "t:4")])
        self.assertEqual([l.get("claimWaitedS") for l in lines if l.get("tile") == "t:4 take-over"],
                         [11 + smoke.CLOCK_SKEW_SECONDS])

    def test_a_cooldown_refusal_that_names_no_time_waits_the_whole_cooldown(self):
        claimed_at = []
        failed, sent, _, lines = self.run_flow(
            claims=[("refused", "your last server was returned recently; borrow again in a while")],
            claimed_at=claimed_at)
        self.assertEqual(failed, 0, lines)
        self.assertEqual(sent, ["claim_minecraft", "claim_minecraft", "release_minecraft"])
        self.assertGreaterEqual(claimed_at[1] - claimed_at[0],
                                smoke.minecraft_claim_cooldown_seconds() + smoke.CLOCK_SKEW_SECONDS)

    def test_a_refused_take_over_says_why_and_claims_once_for_anything_but_the_cooldown(self):
        failed, sent, _, lines = self.run_flow(
            claims=[("refused", "1 of 1 servers are already lent; the next comes back in 40 s")])
        self.assertEqual(failed, 1, lines)
        self.assertEqual(sent, ["claim_minecraft"])
        self.assertIn("the coordinator refused the take-over: every server that may be lent is lent",
                      {l.get("error") for l in lines if l.get("ok") is False})

    def test_a_take_over_still_refused_after_the_cooldown_fails_with_the_second_reason(self):
        failed, sent, _, lines = self.run_flow(
            claims=[("refused", "your last server was returned 49 s ago; borrow again in 11 s"),
                    ("refused", "no server can be lent now: none is running and free")])
        self.assertEqual(failed, 1, lines)
        self.assertEqual(sent, ["claim_minecraft", "claim_minecraft"])
        self.assertIn("the coordinator refused the take-over: no server is running and free",
                      {l.get("error") for l in lines if l.get("ok") is False})

    def test_every_claim_refusal_category_is_still_a_core_refusal(self):
        # Each matched text is still what claim_minecraft, the asleep gate of the claims or
        # spend::SPENT says; a text the core stopped using would fall to "an unlisted reason".
        source = (Path(smoke.__file__).resolve().parent.parent / "core/src/apply.rs").read_text()
        body = source.split("fn claim_minecraft(", 1)[1].split("\n}\n", 1)[0]
        gate = source.split("| Intent::ClaimMinecraft { .. }\n            if state.fleet.power.state == \"asleep\" =>", 1)[1][:200]
        spend = (Path(smoke.__file__).resolve().parent.parent / "core/src/spend.rs").read_text()
        where = {"GPUs are asleep": gate, "budget is spent": spend}
        for text, _ in smoke.CLAIM_REFUSALS:
            self.assertIn(text, where.get(text, body), f"{text!r} is no longer a refusal of a claim")


class FleetCauseTests(unittest.TestCase):
    """A tile that is not running, or a mode with no tiles, carries the fleet-level cause its
    snapshot names. On 2026-11-23 (45259946877) every fcvm tile failed "the tile is not
    running" for 11 minutes while EC2 refused the staging GPU host for the account's G vCPU
    quota, and on 2026-11-21 (44943869756) every prod mode reported no tiles while the spend
    ceiling held the fleet asleep; both causes were in the snapshot and only the coordinator's
    log said so."""

    def lines(self, state):
        _, failed = smoke.sweep_jobs(state, ("wall", "phones"), "v4", None, "v-1", [])
        return [p.line() for p in failed]

    def test_a_quota_refused_host_launch_is_the_cause_of_tiles_not_running(self):
        state = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "restoring"}],
                 "fleet": {"power": {"state": "waking"}},
                 "failures": [{"kind": "coordinator_degraded", "component": "scale", "since": 1,
                               "reason": "us-east-1 on-demand: VcpuLimitExceeded: You have requested more vCPU capacity"}]}
        lines = self.lines(state)
        self.assertEqual({(l["tile"], l["error"]) for l in lines},
                         {("fcvm:1", "the tile is not running"), (None, "the coordinator reports no tiles of this mode")})
        self.assertEqual({l.get("cause") for l in lines}, {"EC2 refused a GPU host launch for the account's quota"})

    def test_the_spend_ceiling_is_the_cause_of_no_tiles(self):
        lines = self.lines({"fleet": {"power": {"state": "asleep", "reason": "budget"}}})
        self.assertEqual(len(lines), 2)
        self.assertEqual({l.get("cause") for l in lines}, {"the day's spend ceiling holds the fleet asleep"})

    def test_another_scale_failure_and_none_are_told_apart(self):
        other = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "restoring"}],
                 "failures": [{"kind": "coordinator_degraded", "component": "scale",
                               "reason": "us-east-1: listing hosts: timed out VcpuLimitExceeded"},
                              {"kind": "coordinator_degraded", "component": "text_check", "reason": "VcpuLimitExceeded"}]}
        self.assertEqual({l.get("cause") for l in self.lines(other)}, {"the coordinator's GPU host scaling is degraded"})
        plain = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "restoring"}]}
        self.assertTrue(all("cause" not in l for l in self.lines(plain)))

    def test_the_gpu_hosts_are_no_cause_for_an_ec2_tile_and_the_budget_is(self):
        quota = {"kind": "coordinator_degraded", "component": "scale",
                 "reason": "us-east-1 on-demand: VcpuLimitExceeded: You have requested more vCPU capacity"}
        tiles = [{"id": "ec2:1", "half": "ec2", "phase": "starting"}, {"id": "phone:1", "phase": "restoring"}]
        state = {"tiles": tiles[:1], "phones": {"tiles": tiles[1:]}, "failures": [quota]}
        causes = {l["tile"]: l.get("cause") for l in self.lines(state)}
        self.assertEqual(causes, {"ec2:1": None, "phone:1": "EC2 refused a GPU host launch for the account's quota"})
        state["fleet"] = {"power": {"state": "asleep", "reason": "budget"}}
        self.assertEqual({l.get("cause") for l in self.lines(state)}, {"the day's spend ceiling holds the fleet asleep"})

    def test_a_pages_run_reads_the_renders_hosts_scaling_and_the_gpu_modes_the_gpu_hosts(self):
        # #2819: the renders host launches under `scale-renders` (src/fleet/coord/hosts.rs), so
        # its quota refusal is the cause of Pages not running, and the GPU hosts' is not.
        renders = {"kind": "coordinator_degraded", "component": "scale-renders",
                   "reason": "us-east-1 on-demand: VcpuLimitExceeded: You have requested more vCPU capacity"}
        gpu = dict(renders, component="scale")
        def causes(modes, failure):
            state = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "restoring"}],
                     "renders": {"frame_url": "wss://r.tiles.fcvm.dev/frames", "host": "r-1"},
                     "failures": [failure]}
            _, failed = smoke.sweep_jobs(state, modes, "v4", None, "v-1", [])
            return {p.line()["tile"]: p.line().get("cause") for p in failed}
        self.assertEqual(causes(("pages",), renders), {"renders": "EC2 refused a renders host launch for the account's quota"})
        self.assertEqual(causes(("pages",), gpu), {"renders": None})
        self.assertEqual(causes(("pages",), dict(renders, reason="us-east-1: listing hosts: timed out")),
                         {"renders": "the coordinator's renders host scaling is degraded"})
        self.assertEqual(causes(("wall",), gpu)["fcvm:1"], "EC2 refused a GPU host launch for the account's quota")
        self.assertIsNone(causes(("wall",), renders)["fcvm:1"])
        mixed = causes(("wall", "pages"), renders)
        self.assertEqual((mixed["fcvm:1"], mixed["renders"]), (None, "EC2 refused a renders host launch for the account's quota"))

    def test_the_quota_codes_are_the_coordinators(self):
        self.assertEqual(smoke.quota_codes(), ("VcpuLimitExceeded", "MaxSpotInstanceCountExceeded"))

    def test_the_scaling_components_are_the_coordinators(self):
        source = (Path(smoke.__file__).resolve().parent.parent.parent / "src/fleet/coord/hosts.rs").read_text()
        arms = dict(re.findall(r'HostClass::(\w+) => "(scale[a-z-]*)"', source))
        self.assertEqual(arms, {"Gpu": smoke.GPU_SCALING[0], "Renders": smoke.scaling("pages")[0],
                                "Starts": "scale-starts"})
        # The smoke probes Starts on a GPU host, so its cause is the GPU hosts' scaling.
        self.assertEqual(smoke.scaling("starts"), smoke.GPU_SCALING)

    def test_the_job_summaries_show_the_cause(self):
        root = Path(smoke.__file__).resolve().parent.parent.parent
        for workflow in ("fleet-viewer-smoke.yml", "fleet-prod-smoke.yml"):
            text = (root / ".github/workflows" / workflow).read_text()
            rows = [l for l in text.splitlines() if "jq -r 'select(.ok == false" in l]
            self.assertEqual(len(rows), 2, workflow)
            for row in rows:
                self.assertIn('\\(.cause // "-")', row, workflow)


class QuotaHoldTests(unittest.TestCase):
    """While the coordinator reports that EC2 refused a GPU host for the account's G vCPU quota,
    the viewer path waits for the hold to clear before it probes. A terminated g4dn.metal counts
    against the quota while it shuts down, so a wake within about 21 minutes of the hosts' sleep
    is refused. On 2026-12-15 the prod promote smoke (49516600905) failed and rolled back a
    release because prod's host was refused from 10:21:05 to 10:34:16 while its settle wait
    ended at 10:32:17, and the staging deploy smoke (49480242514) failed Windows and Minecraft
    because staging's host was refused from 07:00:54 to 07:08:45 and the tiles ran at 07:11:26,
    after its wait ended at 07:10:51."""

    QUOTA = {"kind": "coordinator_degraded", "component": "scale", "since": 1,
             "reason": "us-east-1 on-demand: VcpuLimitExceeded: You have requested more vCPU capacity"}
    OTHER = {"kind": "coordinator_degraded", "component": "scale", "since": 1,
             "reason": "us-east-1 on-demand: InternalError: try again"}

    RENDERS_QUOTA = dict(QUOTA, component="scale-renders")

    def run_main(self, refused_until, running_at, failure=None, silent_after=None, mode="wall"):
        """main() over one wall tile: the snapshot carries `failure` (the quota refusal by
        default) until `refused_until` seconds after the start and the tile runs from
        `running_at` (None: never). From `silent_after` seconds /live sends nothing more.
        Returns the result, the seconds the run took, and its lines."""
        failure = failure or self.QUOTA
        clock = [100.0]
        start = clock[0]
        def state():
            t = clock[0] - start
            running = running_at is not None and t >= running_at
            if mode == "pages":
                renders = {"frame_url": "wss://r.tiles.fcvm.dev/frames", "frame_url_v4": None, "host": "r-1"}
                if running:
                    renders.update(report={"serving": True}, report_at=1)
                s = {"renders": renders, "fleet": {"power": {"state": "waking"}}}
            else:
                s = {"tiles": [{"id": "fcvm:1", "slot": "s-1", "half": "fcvm",
                                "phase": "running" if running else "waiting_capacity",
                                "frame_url": "wss://x.tiles.fcvm.dev/frames", "frame_url_v4": None}],
                     "fleet": {"power": {"state": "waking"}}}
            if t < refused_until:
                s["failures"] = [failure]
            return s
        class Live:
            def __init__(self, *a, **k):
                self.queue = [{"type": "hello", "viewer": "v-1"},
                              {"type": "admission", "capacity": 500, "direct": {"value": "tok"}}]
            def send(self, m): pass
            def message(self, deadline):
                clock[0] += 10
                if clock[0] >= deadline or (silent_after is not None and clock[0] - start > silent_after):
                    clock[0] = max(clock[0], deadline)
                    raise TimeoutError("WebSocket response timeout")
                if self.queue:
                    return 1, json.dumps(self.queue.pop(0)).encode()
                return 1, json.dumps({"type": "snapshot", "state": state()}).encode()
            def close(self): pass
        def probe(mode, half, t, family, admit, viewer, resolvers, takeover=None, std=False):
            p = smoke.Probe(mode, t["id"], family)
            p.ok = True
            return p
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_viewer", lambda f, s: None), patch.object(smoke, "probe_tile", probe), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            failed = smoke.main(family="v6", modes=(mode,), relaunch=False, settle_seconds=600)
        return failed, clock[0] - start, [json.loads(l) for l in out.getvalue().splitlines()]

    def test_tiles_that_run_after_a_quota_hold_longer_than_the_settle_wait_pass(self):
        # The longest hold measured from a coordinator's log: refused 21 minutes, tiles running
        # 2.5 minutes after the host was accepted.
        failed, _, lines = self.run_main(refused_until=1260, running_at=1410)
        self.assertEqual(failed, 0, lines)
        hold = [l for l in lines if l.get("quotaHold")]
        self.assertEqual(len(hold), 1, lines)
        self.assertEqual(hold[0]["family"], "v6")
        self.assertGreaterEqual(hold[0]["refusedSeconds"], 1200)

    def test_a_quota_hold_that_never_clears_fails_at_its_bound_with_its_cause(self):
        failed, took, lines = self.run_main(refused_until=10**6, running_at=None)
        self.assertEqual(failed, 1, lines)
        tile = next(l for l in lines if l.get("tile") == "fcvm:1")
        self.assertEqual(tile["cause"], "EC2 refused a GPU host launch for the account's quota")
        self.assertGreaterEqual(took, 600 + smoke.QUOTA_HOLD_SECONDS)
        self.assertLess(took, 600 + smoke.QUOTA_HOLD_SECONDS + 120)

    def test_a_quota_snapshot_read_again_does_not_extend_the_wait(self):
        # /live sends its last snapshot at 30 s and nothing after. Each settle wait returns that
        # same snapshot at its end; reading it again is no new refusal, so the wait ends 600 s
        # after the last one /live sent and not at the bound.
        failed, took, lines = self.run_main(refused_until=10**6, running_at=None, silent_after=30)
        self.assertEqual(failed, 1, lines)
        self.assertLess(took, 600 + 60, lines)
        hold = [l for l in lines if l.get("quotaHold")]
        self.assertEqual(len(hold), 1, lines)
        self.assertLessEqual(hold[0]["refusedSeconds"], 30)

    def test_a_pages_run_waits_out_a_renders_host_quota_hold_and_not_a_gpu_one(self):
        # #2819: a Pages-only run (fleet-pages-smoke.yml) probes the renders host, which launches
        # under `scale-renders`. Its refusals hold the wait; the GPU hosts' (`scale`) do not.
        failed, _, lines = self.run_main(refused_until=1260, running_at=1410, failure=self.RENDERS_QUOTA, mode="pages")
        self.assertEqual(failed, 0, lines)
        self.assertEqual(len([l for l in lines if l.get("quotaHold")]), 1, lines)
        failed, took, lines = self.run_main(refused_until=10**6, running_at=None, failure=self.QUOTA, mode="pages")
        self.assertEqual(failed, 1, lines)
        self.assertLess(took, 600 + 120, lines)
        self.assertFalse(any(l.get("quotaHold") for l in lines), lines)
        self.assertNotIn("cause", next(l for l in lines if l.get("tile") == "renders"))

    def test_a_renders_host_quota_hold_does_not_extend_a_gpu_modes_run(self):
        failed, took, lines = self.run_main(refused_until=10**6, running_at=None, failure=self.RENDERS_QUOTA)
        self.assertEqual(failed, 1, lines)
        self.assertLess(took, 600 + 120, lines)
        self.assertFalse(any(l.get("quotaHold") for l in lines), lines)

    def test_another_scale_failure_does_not_extend_the_wait(self):
        failed, took, lines = self.run_main(refused_until=10**6, running_at=900, failure=self.OTHER)
        self.assertEqual(failed, 1, lines)
        self.assertLess(took, 600 + 120)
        self.assertFalse(any(l.get("quotaHold") for l in lines))

    def test_the_smoke_jobs_outlast_the_longest_wait(self):
        # The run's own deadline with modes (main), held seat excluded.
        need = (720 + 900 + smoke.QUOTA_HOLD_SECONDS) / 60
        root = HERE.parent.parent / ".github/workflows"
        for workflow in ("fleet-viewer-smoke.yml", "fleet-prod-smoke.yml"):
            text = (root / workflow).read_text()
            for job in ("ipv4", "ipv6"):
                body = re.split(r"(?m)^  (?=[\w-]+:\n)", text.split(f"\n  {job}:\n", 1)[1])[0]
                minutes = re.search(r"(?m)^    timeout-minutes: (.*)$", body)[1]
                plain = re.fullmatch(r"[0-9]+", minutes)
                unheld = int(minutes) if plain else int(re.search(r"\|\| ([0-9]+) \}\}$", minutes)[1])
                self.assertGreaterEqual(unheld, need + 5, f"{workflow} {job}: {minutes}")


class PotatoEvidenceTests(unittest.TestCase):
    """A potato check that sees no catch names what the game did while the smoke watched: the
    rounds, the drops with their reason and stage, the player phases and how many snapshots
    arrived. The staging run of 2026-11-13 (43456580894) printed only "no verified catch" in
    both families, and the coordinator's log is not readable where the smoke runs, so nothing
    said whether a round was running, dropping or absent."""

    def test_a_failed_watch_carries_the_rounds_drops_and_player_phases_it_saw(self):
        drop = {"round": 41, "size": 64, "reason": "not_listening", "player": 3, "seq": 0,
                "stage": "waking", "stage_ms": 812.5, "at": 1_000_060_000,
                "detail": "player 3 was waking when player 2 threw (to [2001:db8::1003]:7070)"}
        players = [{"player": 0, "phase": "awake"}, {"player": 1, "phase": "asleep"},
                   {"player": 2, "phase": "asleep"}]
        snapshots = [
            {"capacity": 96, "round": {"id": 41, "size": 64, "seq": 0, "started_at": 1_000_000_000,
                                       "last_catch_at": 1_000_050_000}, "players": players},
            {"capacity": 96, "round": None, "next_round_at": 1_000_065_000, "last_drop": drop,
             "players": players},
            {"capacity": 96, "round": {"id": 42, "size": 96, "seq": None, "started_at": 1_000_065_000},
             "last_drop": drop, "players": players + [{"player": 3, "phase": "booting"}]},
        ]
        clock, current = [0.0], [{"potato": snapshots[0]}]

        def until(predicate, by=None):
            for potato in snapshots + [snapshots[-1]] * 3:
                clock[0] += 40
                current[0] = {"potato": potato}
                if predicate(current[0]) or (by is not None and clock[0] > by):
                    return current[0]
            raise AssertionError("the watch did not end")

        out = io.StringIO()
        with patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            failed = smoke.viewer_path("v4", ("potato",), False, [], until, None,
                                       lambda: (current[0], {}, "v-1"))
        self.assertEqual(failed, 1)
        line = next(json.loads(l) for l in out.getvalue().splitlines() if '"potato"' in l)
        self.assertEqual(line["error"], "no verified catch while the smoke watched")
        seen = line["seen"]
        self.assertEqual(seen["rounds"], [{"id": 41, "size": 64, "seq": 0}, {"id": 42, "size": 96, "seq": None}])
        self.assertEqual(seen["drops"], [{"round": 41, "size": 64, "reason": "not_listening", "player": 3,
                                          "seq": 0, "stage": "waking", "stageMs": 812.5}])
        self.assertEqual(seen["capacity"], 96)
        self.assertEqual(seen["phases"], {"asleep": 2, "awake": 1, "booting": 1})
        self.assertGreaterEqual(seen["snapshots"], 3)
        self.assertGreaterEqual(seen["watchedSeconds"], 90)
        self.assertNotIn("2001:db8", json.dumps(line), "a drop's free text can name an address")


class SilentLiveTests(unittest.TestCase):
    """A /live that goes silent after readiness ends a bounded wait at its own limit."""

    def test_a_silent_live_ends_the_potato_watch_in_its_own_failure_line(self):
        clock = [100.0]
        state = {"potato": {"capacity": 4, "round": {"seq": 7}}}
        class Live:
            def __init__(self, *a, **k):
                self.queue = [{"type": "hello", "viewer": "v-1"},
                              {"type": "admission", "capacity": 500, "direct": {"value": "tok"}},
                              {"type": "snapshot", "state": copy.deepcopy(state)}]
            def send(self, m): pass
            def message(self, deadline):
                if self.queue:
                    clock[0] += 1
                    return 1, json.dumps(self.queue.pop(0)).encode()
                # Silent: like Socket.exact, nothing arrives until the caller's deadline.
                clock[0] = max(clock[0], deadline)
                raise TimeoutError("WebSocket response timeout")
            def close(self): pass
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        out, start = io.StringIO(), clock[0]
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_viewer", lambda f, s: None), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            failed = smoke.main(family="v6", modes=("potato",), relaunch=False)
        self.assertEqual(failed, 1)
        lines = [json.loads(l) for l in out.getvalue().splitlines()]
        potato = next(l for l in lines if l.get("mode") == "potato")
        self.assertEqual(potato["error"], "no verified catch while the smoke watched")
        self.assertLess(clock[0] - start, 200, "the watch ran to the run's global deadline")


class PartialFrameTests(unittest.TestCase):
    def test_a_deadline_inside_a_frame_leaves_the_next_read_at_a_frame_header(self):
        chunks = [b"\x81\x02{", None, b"}"]
        class Transport:
            def recv(self, count):
                if not chunks:
                    return b""
                if chunks[0] is None:
                    chunks.pop(0)
                    raise smoke.socket.timeout()
                chunk, chunks[0] = chunks[0][:count], chunks[0][count:]
                if not chunks[0]:
                    chunks.pop(0)
                return chunk
            def settimeout(self, timeout): pass
        clock = [0.0]
        connection = smoke.Socket.__new__(smoke.Socket)
        connection.s = Transport()
        def tick(): clock[0] += 1; return clock[0]
        with patch.object(smoke.time, "monotonic", tick):
            with self.assertRaises(TimeoutError):
                connection.message(4.0)
            self.assertEqual(connection.message(100.0), (1, b"{}"))


class ASleepingFleetIsLeftAsleepTests(unittest.TestCase):
    """--unless-asleep: the release check's joins read GET /power last before /live (#2902)."""

    class Joined(Exception):
        pass

    def run_main(self, answer, upgraded=True, **options):
        """What main printed and returned, or Joined when it went on to /live (with `upgraded`)."""
        asked = []
        def get(url, headers=None):
            asked.append(url)
            if not headers:
                return 302, {"Location": "https://team.cloudflareaccess.com/login"}, b""
            if url.endswith("/agent"):
                return 403, {}, b""
            return answer if url.endswith("/power") else (200, {}, b"{}")
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        with patch.dict(os.environ, env), patch.object(smoke, "get", get), patch.object(smoke, "post", _secure_explained), \
                patch.object(smoke, "prove_viewer"), \
                (patch.object(smoke, "upgraded", side_effect=self.Joined) if upgraded else contextlib.nullcontext()), \
                contextlib.redirect_stdout(io.StringIO()) as out:
            code = smoke.main(relaunch=False, **options)
        self.assertEqual(asked[-1], "https://api.example.test/power")
        return code, out.getvalue().splitlines()[-1]

    def test_a_sleeping_fleet_is_not_joined(self):
        for options in ({"agents": True}, {"modes": ("wall",)}):
            self.assertEqual(self.run_main((200, {}, b'{"power": "asleep"}'), unless_asleep=True, **options),
                             (0, '{"asleep": true}'))
            # Without the option it joins, as a deploy's smoke does.
            with self.assertRaises(self.Joined):
                self.run_main((200, {}, b'{"power": "asleep"}'), **options)

    def test_a_fleet_that_is_up_is_joined(self):
        for answer in ((200, {}, b'{"power": "awake"}'), (200, {}, b'{"power": "waking"}')):
            with self.assertRaises(self.Joined):
                self.run_main(answer, agents=True, unless_asleep=True)

    def test_a_join_refused_for_a_sleeping_fleet_says_asleep(self):
        urls = []
        class Refused:
            def __init__(self, url, headers=None, opener=None):
                urls.append(url)
            def send(self, value):
                pass
            def message(self, deadline):
                closed = smoke.WebSocketClosed("WebSocket closed")
                closed.code = 4000
                raise closed
            def close(self):
                pass
        with patch.object(smoke, "Socket", Refused):
            self.assertEqual(self.run_main((200, {}, b'{"power": "awake"}'), upgraded=False, agents=True,
                                           unless_asleep=True), (0, '{"asleep": true}'))
        # The join asked not to wake, and was not tried again.
        self.assertEqual(urls, ["wss://api.example.test/live?unless_asleep=1"])

    def test_a_refused_reconnect_fails_and_asks_not_to_wake(self):
        urls = []
        class Sleeps:
            def __init__(self, url, headers=None, opener=None):
                urls.append(url)
                # The first connection is admitted and drops; the next is refused.
                self.messages = [{"type": "admission"}] if len(urls) == 1 else []
            def send(self, value):
                pass
            def message(self, deadline):
                if self.messages:
                    return 1, json.dumps(self.messages.pop()).encode()
                closed = smoke.WebSocketClosed("WebSocket closed")
                closed.code = None if len(urls) == 1 else 4000
                raise closed
            def close(self):
                pass
        with patch.object(smoke, "Socket", Sleeps), \
                self.assertRaisesRegex(AssertionError, "fell asleep during the check"):
            self.run_main((200, {}, b'{"power": "awake"}'), upgraded=False, agents=True, unless_asleep=True)
        self.assertEqual(urls, ["wss://api.example.test/live?unless_asleep=1"] * 2)

    def test_a_pages_run_whose_connection_is_gone_still_reports_the_frame_names(self):
        class Fake:
            def __init__(self, url, headers=None, opener=None):
                pass
            def send(self, value):
                pass
            def close(self):
                pass
        def gone(*args, **kwargs):
            raise smoke.WebSocketClosed("WebSocket closed")
        with patch.object(smoke, "Socket", Fake), patch.object(smoke, "viewer_path", gone), \
                patch.object(smoke.RendersNames, "report", return_value=0) as report, \
                self.assertRaises(smoke.WebSocketClosed):
            self.run_main((200, {}, b'{"power": "awake"}'), upgraded=False, modes=("pages",), unless_asleep=True)
        report.assert_called_once()

    def test_an_answer_that_says_nothing_fails_and_joins_nothing(self):
        for answer in ((200, {}, b'{"power": null}'), (200, {}, b"ok"), (200, {}, b"[]"), (502, {}, b""), (404, {}, b"")):
            with self.assertRaisesRegex(AssertionError, "did not say whether the fleet sleeps") as failed:
                self.run_main(answer, agents=True, unless_asleep=True)
            # The log prints it, not null.
            self.assertEqual(smoke.describe(failed.exception), str(failed.exception))

    def test_the_option_goes_with_a_check_that_joins(self):
        self.assertTrue(smoke.arguments(["--agents", "--unless-asleep"])["unless_asleep"])
        self.assertFalse(smoke.arguments(["--modes", "wall"])["unless_asleep"])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            smoke.arguments(["--relaunch", "--unless-asleep"])


class ExplainedCheckRunsOnStagingOnlyTests(unittest.TestCase):
    """main posts to /explained on staging and never on prod, whose page is public: the Access id
    and secret go only to the staging origin."""

    class Stop(Exception):
        pass

    def run_main(self, target, env, agents=False):
        posts = []
        def get(url, headers=None):
            if url.endswith("/agent"):
                raise self.Stop()  # the step after the cookie check: far enough
            if not headers:
                return 302, {"Location": "https://team.cloudflareaccess.com/login"}, b""
            return 200, {}, b""
        def post(url, body, headers=None):
            posts.append((url, body, dict(headers or {})))
            return _secure_explained(url, body, headers)
        with patch.dict(os.environ, env), patch.object(smoke, "get", get), patch.object(smoke, "post", post), \
                contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(self.Stop):
                smoke.main(family="v4", modes=(), relaunch=False, target=target, agents=agents)
        return posts

    def test_staging_posts_the_wall_dismissal_once(self):
        posts = self.run_main("stage", {"STAGING_API_URL": "https://api.example.test",
                                        "STAGING_ORIGIN": "https://stage.example.test",
                                        "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"})
        self.assertEqual([(url, body) for url, body, _ in posts], [("https://stage.example.test/explained", b"wall")])
        self.assertEqual(posts[0][2]["CF-Access-Client-Id"], "synthetic-id")

    def test_the_release_gates_agents_read_posts_nothing(self):
        posts = self.run_main("stage", {"STAGING_API_URL": "https://api.example.test",
                                        "STAGING_ORIGIN": "https://stage.example.test",
                                        "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"},
                              agents=True)
        self.assertEqual(posts, [])

    def test_prod_posts_nothing(self):
        posts = self.run_main("prod", {"PROD_API_URL": "https://api.prod.example.test",
                                       "PROD_ORIGIN": "https://site.example.test",
                                       "PROD_PUBLIC_URL": "https://fleet-api.example.test",
                                       "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"})
        self.assertEqual(posts, [])


class AccessCheckMessageTests(unittest.TestCase):
    ENV = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
           "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}

    def failure(self, get):
        with patch.dict(os.environ, self.ENV), patch.object(smoke, "get", get), contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaises(AssertionError) as caught:
                smoke.main(family="v4", modes=(), relaunch=False)
        return str(caught.exception)

    def test_an_unauthenticated_failure_names_the_endpoint_and_code(self):
        message = self.failure(lambda url, headers=None: (200, {}, b""))
        self.assertIn("api /healthz", message)
        self.assertIn("200", message)
        self.assertIn("no Location", message)
        self.assertNotIn("example.test", message)

    def test_a_redirect_to_another_host_is_named_without_echoing_it(self):
        message = self.failure(lambda url, headers=None: (302, {"Location": "https://elsewhere.test/x"}, b""))
        self.assertIn("api /healthz", message)
        self.assertIn("302", message)
        self.assertIn("not an Access host", message)
        self.assertNotIn("elsewhere", message)

    def test_an_authenticated_failure_names_the_endpoint_and_code(self):
        def get(url, headers=None):
            if headers:
                return (503 if url.endswith("/") and "stage" in url else 200), {}, b""
            return 302, {"Location": "https://team.cloudflareaccess.com/login"}, b""
        message = self.failure(get)
        self.assertIn("origin /", message)
        self.assertIn("503", message)
        self.assertNotIn("example.test", message)

    def test_the_log_names_the_role_and_code_and_nothing_with_a_host_in_it(self):
        for said in ("staging did not require Access: api /healthz answered 429 (no Location)",
                     "staging did not require Access: origin / answered 302 (Location is not an Access host)",
                     "authenticated staging request failed: origin / answered 503"):
            self.assertEqual(smoke.fixed(AssertionError(said)), ("AssertionError", said))
        for leaked in ("authenticated staging request failed: api.example.test /healthz answered 429",
                       "authenticated staging request failed: api /healthz answered 429 at api.example.test",
                       "staging did not require Access: api /healthz answered 302 (https://api.example.test/x)"):
            self.assertIsNone(smoke.describe(AssertionError(leaked)), leaked)


class ThrottledTests(unittest.TestCase):
    """A 429 from a hop in front of the coordinator is asked again, a bounded number of times
    (run 51815790106: one on GET /healthz rolled a promotion back). No test waits."""
    ENV = AccessCheckMessageTests.ENV

    def answers(self, *answers, then=None):
        """urllib's opener, giving `answers` as (status, headers) in turn and then `then`."""
        import urllib.error
        import urllib.request
        asked, queue = [], list(answers)
        class Response:
            def __init__(self, status, headers): self.status, self.headers = status, headers
            def __enter__(self): return self
            def __exit__(self, *a): return False
            def read(self, limit): return b""
        class Opener:
            def open(self, request, timeout):
                asked.append(request.get_method())
                status, headers = queue.pop(0) if queue else then
                if status >= 300:
                    raise urllib.error.HTTPError(request.full_url, status, "x", headers, None)
                return Response(status, headers)
        return asked, patch.object(urllib.request, "build_opener", lambda *a: Opener())

    @contextlib.contextmanager
    def quiet(self):
        waits, out = [], io.StringIO()
        with patch.object(smoke.time, "sleep", waits.append), contextlib.redirect_stdout(out):
            yield waits, out

    def test_one_429_is_waited_out_and_said(self):
        for method, call in (("GET", lambda: smoke.get("https://api.example.test/healthz")),
                             ("POST", lambda: smoke.post("https://stage.example.test/explained", b"wall"))):
            asked, opener = self.answers((429, {}), then=(200, {}))
            # The module's own post: the file's tests replace smoke.post with a fake.
            with self.subTest(method), opener, self.quiet() as (waits, out), patch.object(smoke, "STEP", "Access check"):
                status = (call if method == "GET" else
                          lambda: ORIGINAL_POST("https://stage.example.test/explained", b"wall"))()[0]
                self.assertEqual((status, asked, waits), (200, [method] * 2, [2]))
                self.assertEqual([json.loads(l) for l in out.getvalue().splitlines()],
                                 [{"step": "Access check", "status": 429, "retryInSeconds": 2}])

    def test_retry_after_is_followed_up_to_its_cap(self):
        for header, wait in (("7", 7), ("10", 10), ("3600", 10), ("0", 0), ("1.5", 2), ("Fri, 25 Dec 2026 17:00:00 GMT", 2)):
            _, opener = self.answers((429, {"Retry-After": header}), then=(200, {}))
            with self.subTest(header), opener, self.quiet() as (waits, _):
                smoke.get("https://api.example.test/healthz")
                self.assertEqual(waits, [wait])

    def test_a_lasting_429_fails_the_check_with_its_code(self):
        asked, opener = self.answers(then=(429, {}))
        def unauthenticated_passes(url, headers=None, real=smoke.get):
            if not headers:
                return 302, {"Location": "https://team.cloudflareaccess.com/login"}, b""
            return real(url, headers)
        with patch.dict(os.environ, self.ENV), opener, self.quiet() as (waits, out), \
                patch.object(smoke, "get", unauthenticated_passes):
            with self.assertRaises(SystemExit):
                smoke.run(["--relaunch"])
        lines = [json.loads(l) for l in out.getvalue().splitlines()]
        self.assertEqual((len(asked), waits, len(lines)), (4, [2, 2, 2], 4), lines)
        self.assertEqual(lines[-1], {"status": "failed", "step": "Access check", "errorType": "AssertionError",
                                     "error": "authenticated staging request failed: api /healthz answered 429"})

    def test_no_other_status_is_asked_again(self):
        for status in (403, 500, 502, 503):
            asked, opener = self.answers(then=(status, {}))
            with self.subTest(status), opener, self.quiet() as (waits, out):
                self.assertEqual(smoke.get("https://api.example.test/healthz")[0], status)
                self.assertEqual((len(asked), waits, out.getvalue()), (1, [], ""))

    def test_a_wait_that_would_pass_its_bound_is_not_taken(self):
        asked = []
        def ask():
            asked.append(1)
            return 429, {"Retry-After": "5"}, b""
        with patch.object(smoke.time, "monotonic", lambda: 100.0), self.quiet() as (waits, _):
            self.assertEqual(smoke.past_429(ask, 104.0)[0], 429)
            self.assertEqual((len(asked), waits), (1, []))
            smoke.past_429(ask, 106.0)
            self.assertEqual((len(asked), waits), (5, [5, 5, 5]))

    def test_a_429_to_the_live_upgrade_is_asked_again(self):
        opened = []
        def connect(host, port, family):
            near, far = socket.socketpair()
            self.addCleanup(near.close)
            self.addCleanup(far.close)
            opened.append(far)
            status, extra = (429, "Retry-After: 5\r\n") if len(opened) == 1 else (403, "")
            far.sendall(f"HTTP/1.1 {status} x\r\n{extra}\r\n".encode())
            return near
        env = {"PROD_PUBLIC_URL": "https://public.example.test", "PROD_ORIGIN": "https://page.example.test"}
        with patch.dict(os.environ, env), patch.object(smoke, "public", connect), self.quiet() as (waits, _):
            with self.assertRaises(RuntimeError) as caught:
                smoke.unverified_probe("v4")
        self.assertEqual((len(opened), waits, str(caught.exception)),
                         (2, [5], "WebSocket upgrade refused with status 403"))


class ExplainedCookieTests(unittest.TestCase):
    ORIGIN = "https://stage.example.test"

    def answer(self, *cookies, code=204):
        from email.message import Message
        headers = Message()
        for cookie in cookies:
            headers["Set-Cookie"] = cookie
        return lambda url, body, headers_=None: (code, headers, b"")

    def failure(self, post):
        with patch.object(smoke, "post", post):
            with self.assertRaises(AssertionError) as caught:
                smoke.prove_explained_cookie(self.ORIGIN, {})
        return str(caught.exception)

    def test_a_cookie_with_secure_passes(self):
        cookie = "fleet_explained_wall=1; Path=/; Max-Age=31536000; SameSite=Lax; Secure"
        with patch.object(smoke, "post", self.answer(cookie)):
            smoke.prove_explained_cookie(self.ORIGIN, {})

    def test_a_cookie_without_secure_fails(self):
        message = self.failure(self.answer("fleet_explained_wall=1; Path=/; Max-Age=31536000; SameSite=Lax"))
        self.assertIn("no Secure", message)

    def test_a_secure_looking_value_is_not_the_attribute(self):
        message = self.failure(self.answer("fleet_explained_wall=1; Path=/Secure; Max-Age=31536000; SameSite=Lax"))
        self.assertIn("no Secure", message)

    def test_a_value_other_than_1_or_a_cookie_that_does_not_last_fails(self):
        self.assertIn("does not say 1", self.failure(self.answer("fleet_explained_wall=0; Path=/; Max-Age=31536000; Secure")))
        for cookie in ("fleet_explained_wall=1; Path=/; Max-Age=0; Secure",
                       "fleet_explained_wall=1; Path=/; Secure",
                       "fleet_explained_wall=1; Path=/; Max-Age=31536000; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Secure"):
            with self.subTest(cookie=cookie):
                self.assertIn("does not last", self.failure(self.answer(cookie)))

    def test_the_status_failure_is_printed(self):
        for code in (400, 503):
            with self.subTest(code=code):
                with patch.object(smoke, "post", self.answer(code=code)):
                    with self.assertRaises(AssertionError) as caught:
                        smoke.prove_explained_cookie(self.ORIGIN, {})
                self.assertEqual(smoke.describe(caught.exception), f"POST /explained answered {code}, not 204")
        self.assertIsNone(smoke.describe(AssertionError("POST /explained answered 503, not 204 https://x.example")))

    def test_no_cookie_or_another_status_fails(self):
        self.assertIn("no fleet_explained_wall cookie", self.failure(self.answer()))
        self.assertIn("answered 400", self.failure(self.answer(code=400)))


class SilentReleaseTests(unittest.TestCase):
    def test_a_silent_live_after_a_claim_still_prints_the_claim_failure_probe(self):
        clock, sent = [100.0], []
        tile = {"id": "t:4", "slot": "s-4", "half": "fcvm", "phase": "running",
                "frame_url": "wss://x.tiles.fcvm.dev/frames", "frame_url_v4": None}
        state = {"minecraft": {"tiles": [tile]}}
        class Live:
            def __init__(self, *a, **k):
                self.queue = [{"type": "hello", "viewer": "v-1"},
                              {"type": "admission", "capacity": 500, "direct": {"value": "tok"}},
                              {"type": "snapshot", "state": copy.deepcopy(state)}]
            def send(self, m):
                if m.get("type") == "intent":
                    sent.append(m["name"])
                    if m["name"] == "claim_minecraft":
                        self.queue.append({"type": "receipt", "id": m["id"], "outcome": "committed"})
            def message(self, deadline):
                if self.queue:
                    clock[0] += 1
                    return 1, json.dumps(self.queue.pop(0)).encode()
                clock[0] = max(clock[0], deadline)
                raise TimeoutError("WebSocket response timeout")
            def close(self): pass
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        def probe(mode, half, t, family, admit, viewer, resolvers, takeover=None, std=False):
            p = smoke.Probe(mode, t["id"], family)
            p.ok = True
            return p
        out, start = io.StringIO(), clock[0]
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_viewer", lambda f, s: None), patch.object(smoke, "probe_tile", probe), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            failed = smoke.main(family="v6", modes=("minecraft",), relaunch=False, takeover=True)
        self.assertGreaterEqual(failed, 1)
        self.assertEqual(sent, ["claim_minecraft", "release_minecraft"])
        errors = {l.get("error") for l in map(json.loads, out.getvalue().splitlines()) if l.get("ok") is False}
        self.assertIn("the borrowed server never showed as this viewer's", errors)
        self.assertLess(clock[0] - start, 200, "the release ran to the run's global deadline")


class AttributionTests(unittest.TestCase):
    """The release gate (fleet/ami/release_gate.py) decides only on probes whose tiles the
    coordinator said ran on the release's hosts and tile instances, so each family's summary
    records, per probe, digests of the host and tile instance ids /live reported for the tile.
    The ids themselves never reach a printed line: this repository's logs are public."""

    STATE = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "running", "host": "i-0example0host00a"},
                       {"id": "fcvm:2", "half": "fcvm", "phase": "failed", "host": "i-0example0host00a"},
                       {"id": "ec2:1", "half": "ec2", "phase": "running", "vm": "us-east-1/i-1234567890abcdef0"}],
             "windows": {"tiles": [{"id": "win:1", "phase": "running", "host": "i-0example0host00b"}]},
             "aggregates": [{"id": "agg:ec2", "half": "ec2", "host": None, "tiles": ["ec2:1"],
                             "frame_url": "wss://agg-ec2-abcdefgh.tiles.fcvm.dev/frames"}]}

    def test_an_ec2_tile_is_attributed_to_its_bare_instance_id(self):
        # The coordinator reports an EC2 tile's `vm` as region/instance (src/fleet/coord/ec2_aws.rs),
        # and the release gate lists bare instance ids: on 2026-11-15 every EC2 tile probe of a
        # staging gate run fell outside the release's tiles because of the region prefix.
        tile = {"id": "ec2:1", "half": "ec2", "phase": "running", "vm": "us-east-1/i-0123456789abcdef0"}
        self.assertEqual(smoke.tile_attribution(tile), ([], ["i-0123456789abcdef0"]))
        jobs, _ = smoke.sweep_jobs({"tiles": [tile], "aggregates": [
            {"id": "agg:ec2", "half": "ec2", "host": None, "tiles": ["ec2:1"],
             "frame_url": "wss://agg-ec2-abcdefgh.tiles.fcvm.dev/frames"}]}, ("wall",), "v4", None, "v-1", [])
        self.assertEqual([smoke.tile_attribution(j[2]) for j in jobs],
                         [([], ["i-0123456789abcdef0"]), ([], ["i-0123456789abcdef0"])])
        # Anything else is not an instance the gate could list: no attribution, so no verdict.
        for vm in ("i-0123456789abcdef0", "us-east-1/fake-1", "us-east-1/i-0123", "fleet-slot-1", ""):
            self.assertEqual(smoke.tile_attribution(dict(tile, vm=vm)), ([], []), vm)
        # The format is the coordinator's: every Launched instance it builds is region/id.
        source = (HERE.parent.parent / "src/fleet/coord/ec2_aws.rs").read_text()
        built = re.findall(r"instance: (format!\([^)]*\))", source)
        self.assertTrue(built, "ec2_aws.rs builds no Launched instance")
        self.assertTrue(all(f.startswith('format!("{region}/') for f in built), built)

    def test_a_pages_only_sweep_probes_the_renders_host_and_nothing_else(self):
        # Codex on #2815: fleet-pages-smoke.yml runs --modes pages, and the sweep also probed the
        # serving aggregates and Starts, so a Starts outage failed the Pages smoke.
        state = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "running", "host": "i-0example0host00a",
                            "frame_url": "wss://fcvm-1-abcdefgh.tiles.fcvm.dev/frames"}],
                 "aggregates": [{"id": "agg:fcvm", "half": "fcvm", "host": "i-0example0host00a", "tiles": ["fcvm:1"],
                                 "frame_url": "wss://agg-fcvm-abcdefgh.tiles.fcvm.dev/frames"}],
                 "starts": {"host": "i-0example0host00a", "url": "wss://starts-h1-abcd1234.fcvm.dev/starts/v1",
                            "v4_url": "wss://starts-h1-abcd1234-v4.fcvm.dev/starts/v1"}}
        jobs, failed = smoke.sweep_jobs(state, ("pages",), "v4", None, "v-1", [])
        self.assertEqual({j[0] for j in jobs} | {f.mode for f in failed}, {"pages"})
        # The viewer smoke keeps both: the aggregate always, Starts when it is not asked for by name.
        jobs, _ = smoke.sweep_jobs(state, ("wall",), "v4", None, "v-1", [])
        self.assertEqual({j[0] for j in jobs}, {"wall", "aggregate", "starts"})

    def test_the_agents_line_is_the_coordinators_registration_record_by_digest(self):
        # The release gate's no-agent verdict reads the coordinator's record of every host whose
        # agent registered since its start or resume (/live fleet.agents, fleet-core
        # Registrations), from a fleet-core vector's real view.
        view = json.loads((HERE.parent / "core/tests/vectors/04_retile_join_leave.json").read_text())["final_view"]
        record = view["fleet"]["agents"]
        names = [h["name"] for h in record["hosts"]]
        self.assertTrue(names)
        line = smoke.agents_line(view, 1_794_780_000_000)
        self.assertEqual(line, {"since": record["since"], "registered": sorted(smoke.attribution_digest(n) for n in names),
                                "observed_at": 1_794_780_000_000})
        for name in names:
            self.assertNotIn(name, json.dumps(line))
        # A host whose agent has gone is still in the record: it registered.
        self.assertTrue(set(names) >= {h["name"] for h in view["fleet"]["hosts"]})
        # A snapshot without the record, or with a malformed one, gives no line.
        for state in ({}, {"fleet": {"hosts": []}}, {"fleet": {"agents": {"since": "x", "hosts": []}}},
                      {"fleet": {"agents": {"since": 1}}}):
            self.assertIsNone(smoke.agents_line(state, 5))
        self.assertTrue(smoke.arguments(["--agents"])["agents"])

    def test_the_digest_is_the_release_gates(self):
        gate = load("release_gate", "../ami/release_gate.py")
        for instance in ("i-0example0host00a", ""):
            self.assertEqual(smoke.attribution_digest(instance), gate.attribution_digest(instance))
        self.assertEqual(smoke.attribution_digest("i-0example0host00a"),
                         hashlib.sha256(b"fcvm-release-gate\0i-0example0host00a").hexdigest())

    def test_each_probe_carries_the_host_or_tile_instance_live_reported(self):
        jobs, failed = smoke.sweep_jobs(self.STATE, ("wall", "windows"), "v4", None, "v-1", [])
        by_tile = {j[2]["id"]: smoke.tile_attribution(j[2]) for j in jobs}
        self.assertEqual(by_tile["fcvm:1"], (["i-0example0host00a"], []))
        self.assertEqual(by_tile["ec2:1"], ([], ["i-1234567890abcdef0"]))
        self.assertEqual(by_tile["win:1"], (["i-0example0host00b"], []))
        # The EC2 half's aggregate has no host of its own: it relays its tiles' frames.
        self.assertEqual(by_tile["agg:ec2"], ([], ["i-1234567890abcdef0"]))
        # A tile the coordinator reports not running is still attributed to where it runs.
        self.assertEqual([(f.tile, f.hosts, f.instances) for f in failed], [("fcvm:2", ["i-0example0host00a"], [])])
        # A tile /live names no host for has no attribution, and the gate then decides nothing.
        self.assertEqual(smoke.tile_attribution({"id": "fcvm:9", "half": "fcvm"}), ([], []))

    def test_every_running_tile_of_a_real_view_is_attributed(self):
        # The browser views fleet-core's replayed vectors produce (tests/vectors/*.json
        # final_view, rewritten from the Rust code by FLEET_VECTORS_BLESS=1): what /live really
        # serializes, not a fixture written to match the smoke.
        vectors = sorted((HERE.parent / "core" / "tests" / "vectors").glob("*.json"))
        seen = set()
        for path in vectors:
            view = json.loads(path.read_text()).get("final_view") or {}
            modes = tuple(m for m in ("wall", "phones", "windows", "minecraft") if smoke.tiles_of(view, m))
            jobs, _ = smoke.sweep_jobs(view, modes, "v4", None, "v-1", [])
            for job in jobs:
                mode, tile = job[0], job[2]
                with self.subTest(vector=path.name, tile=tile.get("id")):
                    if tile.get("half") == "ec2":
                        # The vectors' EC2 instances are fleet-core's own names, not the driver's
                        # region/instance (test_an_ec2_tile_is_attributed_to_its_bare_instance_id
                        # pins that format): only the field is checked here.
                        self.assertTrue(isinstance(tile.get("vm"), str) and tile["vm"], "an EC2 tile names no vm")
                    elif tile.get("half") == "lambda":
                        # A Lambda tile runs in a Lambda environment (`vm`) on an instance the
                        # fleet cannot see, not on a host image the release gate judges: it names
                        # an environment and is attributed to nothing.
                        self.assertTrue(isinstance(tile.get("vm"), str) and tile["vm"], "a Lambda tile names no vm")
                        self.assertEqual(smoke.tile_attribution(tile), ([], []))
                    else:
                        hosts, instances = smoke.tile_attribution(tile)
                        self.assertTrue(hosts or instances, "a running tile /live names no host or instance for")
                    seen.add((mode, tile.get("half")))
            # No vector serves an aggregate's URLs, so the sweep skips them; their attribution
            # is the view's own fields all the same.
            for aggregate in view.get("aggregates") or []:
                with self.subTest(vector=path.name, tile=aggregate.get("id")):
                    self.assertTrue(aggregate.get("host"), "a GPU host's aggregate names no host")
                    self.assertEqual(smoke.tile_attribution(aggregate), ([aggregate["host"]], []))
                    seen.add(("aggregate", aggregate.get("half")))
        # Every kind of probe the smoke attributes from a tile appears in some vector. The potato
        # game's host is pinned by 33_potato.json's /view/potato/host checks: its final view is
        # after the host has gone.
        for kind in (("wall", "fcvm"), ("wall", "ec2"), ("wall", "lambda"), ("phones", "fcvm"),
                     ("windows", "fcvm"), ("minecraft", "fcvm"), ("aggregate", "fcvm"), ("starts", "fcvm")):
            self.assertIn(kind, seen)

    def test_the_ci_smokes_require_every_mode(self):
        # A mode left out is probed only when the coordinator happens to list it, so its absence
        # passes: Starts was dark on prod for two days behind green smokes (#2704).
        root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
        # Staging probes every mode: the viewer smoke all but Pages, the Pages smoke Pages, since the
        # release gate reads the viewer smoke and cannot attribute a Pages probe to a GPU release
        # (Codex on #2815). Prod's smoke probes Pages in a step of its own, which waits for prod's
        # renders host to exist (ProdClassSmokeTests).
        def modes(path):
            with open(os.path.join(root, path)) as f:
                found = re.findall(r"^\s+MODES: (\S+)$", f.read(), re.M)
            self.assertEqual(len(found), 1, path)
            return found[0].split(",")
        viewer = modes(".github/workflows/fleet-viewer-smoke.yml")
        pages = modes(".github/workflows/fleet-pages-smoke.yml")
        self.assertEqual(pages, ["pages"])
        self.assertNotIn("pages", viewer)
        self.assertEqual(sorted(viewer + pages), sorted(smoke.MODES))
        self.assertEqual(sorted(modes(".github/workflows/fleet-prod-smoke.yml")),
                         sorted(m for m in smoke.MODES if m != "pages"))

    def test_the_pages_smoke_runs_both_families_and_feeds_no_release(self):
        root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
        with open(os.path.join(root, ".github/workflows/fleet-pages-smoke.yml")) as f:
            text = f.read()
        on = text.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("schedule:", on)
        self.assertIn("workflow_dispatch:", on)
        self.assertIn("--family v6 --modes", text)
        self.assertIn("--family v4 --single-family --modes", text)
        self.assertEqual(text.count("group: fleet-viewer-smoke"), 2)
        # every job runs the pinned ffmpeg install before its probe: prove_pages decodes each
        # screenshot. Codex on #2815: a comment naming the script passed the first form of this.
        jobs = text.split("\n  ipv")[1:]
        self.assertEqual(len(jobs), 2)
        for job in jobs:
            before = job.split("stage-smoke.py", 1)[0]
            self.assertRegex(before, r"(?m)^\s+run: \S*fleet/coord/install-ffmpeg\.sh ", job[:20])
        # It decides no host and tile release: its one caller promotes the renders image.
        callers = []
        for path in os.listdir(os.path.join(root, ".github/workflows")):
            with open(os.path.join(root, ".github/workflows", path)) as f:
                if "uses: ./.github/workflows/fleet-pages-smoke.yml" in f.read():
                    callers.append(path)
        self.assertEqual(callers, ["fleet-prod-renders-promote.yml"])

    def test_starts_mode_is_discovered_and_probed_over_both_families(self):
        self.assertIn("starts", smoke.MODES)
        state = {
            "starts": {
                "host": "i-0example0host00a",
                "url": "wss://starts-h1-abcd1234.fcvm.dev/starts/v1",
                "v4_url": "wss://starts-h1-abcd1234-v4.fcvm.dev/starts/v1",
            }
        }
        tiles = smoke.tiles_of(state, "starts")
        self.assertIsNotNone(tiles)
        self.assertEqual(len(tiles), 1)
        half, tile = tiles[0]
        self.assertEqual(half, "fcvm")
        self.assertEqual(smoke.tile_attribution(tile), (["i-0example0host00a"], []))
        # Both v6 and v4 URLs pass endpoint() validation against fleet/published-ports.json.
        smoke.endpoint(tile["frame_url"], "starts", "v6", "fcvm")
        smoke.endpoint(tile["frame_url_v4"], "starts", "v4", "fcvm")
        # sweep_jobs automatically includes Starts when present even if modes omits it.
        for family in ("v6", "v4"):
            jobs, failed = smoke.sweep_jobs(state, ("wall",), family, None, "v-1", [])
            self.assertTrue(any(j[0] == "starts" for j in jobs), (family, jobs))
            self.assertEqual([f.mode for f in failed], ["wall"])
        # With a host of Starts' own listed first, the probe is still the GPU host's: only that
        # host is part of the image release the smoke's attribution decides.
        gpu = {"kind": "gpu", **state["starts"]}
        own = {"kind": "starts", "host": "i-0example0starts0", "url": "wss://starts-h9-abcd9999.fcvm.dev/starts/v1",
               "v4_url": "wss://starts-h9-abcd9999-v4.fcvm.dev/starts/v1"}
        both = {"starts": {**{k: own[k] for k in ("host", "url", "v4_url")}, "hosts": [own, gpu]}}
        for family in ("v6", "v4"):
            jobs, failed = smoke.sweep_jobs(both, ("starts",), family, None, "v-1", [])
            self.assertEqual([(j[0], smoke.tile_attribution(j[2])) for j in jobs],
                             [("starts", (["i-0example0host00a"], []))])
            self.assertEqual(failed, [])
            self.assertEqual((jobs[0][2]["frame_url"], jobs[0][2]["frame_url_v4"]), (gpu["url"], gpu["v4_url"]))
        # The Starts host alone is not the board the smoke checks.
        self.assertIsNone(smoke.tiles_of({"starts": {**both["starts"], "hosts": [own]}}, "starts"))
        # Explicitly requesting starts when absent fails the sweep.
        jobs, failed = smoke.sweep_jobs({}, ("starts",), "v4", None, "v-1", [])
        self.assertEqual(jobs, [])
        self.assertEqual([f.mode for f in failed], ["starts"])
        # prove_starts validates FSTR keyframe + sync_reply + verified tick record, and rejects bad magic.
        keyframe = (
            b"FSTR"
            + bytes([1, 1, 0, 0])
            + struct.pack("<QQHHHH", 1, 1000, 40, 25, 0, 0)
            + bytes(40 * 25 * 4)
        )
        rec = struct.pack("<HBBBBBBIIiIIIIII", 0, 10, 20, 30, 48, 0, 1, 1, 1, 0, 100, 50, 20, 10, 1, 1)
        tick = b"FSTR" + bytes([1, 0, 0, 0]) + struct.pack("<QQH", 2, 2000, 1) + rec
        sent = []
        class FakeConn:
            def __init__(self, msgs):
                self._msgs = list(msgs)
            def send(self, msg):
                sent.append(msg)
            def message(self, _deadline):
                return self._msgs.pop(0)
        detail = smoke.prove_starts(
            FakeConn([
                (2, keyframe),
                (1, json.dumps({"type": "sync_reply", "id": 1, "t_client_ms": 0, "t_coord_ms": 2000}).encode()),
                (2, tick),
            ]),
            time.monotonic() + 5,
            smoke.Probe("starts", "starts", "v4"),
        )
        self.assertTrue(detail["verifiedRecords"] >= 1)
        self.assertTrue(any(m.get("type") == "sync" for m in sent))
        with self.assertRaises(smoke.InvalidViewerPayload):
            smoke.prove_starts(
                FakeConn([(2, b"BAD!" + bytes(32))]),
                time.monotonic() + 5,
                smoke.Probe("starts", "starts", "v4"),
            )
        # When admission is active, probe_tile must send {"admit": token} before prove_starts.
        admit_sent = []
        class AdmitSocket:
            def __init__(self, url, opener=None):
                self._msgs = [
                    (2, keyframe),
                    (1, json.dumps({"type": "sync_reply", "id": 1, "t_client_ms": 0, "t_coord_ms": 2000}).encode()),
                    (2, tick),
                    (1, json.dumps({"type": "sync_reply", "id": 2, "t_client_ms": 0, "t_coord_ms": 2000}).encode()),
                ]
            def send(self, msg):
                admit_sent.append(msg)
            def message(self, _deadline):
                return self._msgs.pop(0)
            def close(self):
                pass
        with patch.object(smoke, "Socket", AdmitSocket):
            p = smoke.probe_tile("starts", "fcvm", tile, "v4", "direct-tok-1", "v-1", [])
        self.assertTrue(p.ok, p.error)
        self.assertTrue(
            admit_sent and admit_sent[0] == {"admit": "direct-tok-1"},
            f"expected first starts message to be admit token, got {admit_sent!r}",
        )

    def audit_host(self, *holes, grants=True):
        """A Starts host's sockets and receipts in memory, as src/fleet/starts.rs answers them, with
        `holes` in its checks: (connect, fetch, admission)."""
        admission = "v1.%d.v-1.%s" % (time.time() + 600, "m" * 43)
        rec = struct.pack("<HBBBBBBIIiIIIIII", 0, 10, 20, 30, 48, 0, 1, 1, 1, 0, 100, 50, 20, 10, 1, 1)
        tick = b"FSTR" + bytes([1, 0, 0, 0]) + struct.pack("<QQH", 2, 7_000_000, 1) + rec
        given, clock = {}, [0.0]

        class Conn:
            def __init__(self, admitted=False):
                self.admitted, self.out, self.open, self.n = admitted, [], True, 0

            def send(self, m, opcode=1):
                if opcode == 8:
                    self.open = "closed socket" in holes
                elif not self.admitted:
                    self.admitted = "admission" in holes or m == {"admit": admission}
                    if not self.admitted:
                        self.out.append(None)
                elif m["type"] == "sync":
                    self.out.append((1, json.dumps({"type": "sync_reply", "id": m["id"], **({"audit": True} if grants else {})}).encode()))
                elif m["type"] == "audit":
                    self.n += 1
                    grant = "v1.%d.starts-audit.%d.%d.%s" % (time.time() + 60, id(self), self.n, ("%x" % id(self))[-8:] + "s" * 35)
                    given[grant] = [self, m["sec"], clock[0] + 60]
                    self.out.append((1, json.dumps({"type": "audit", "sec": m["sec"], "grant": grant}).encode()))

            def message(self, deadline):
                if self.out and self.out[0] is None or not self.admitted:
                    if "admission" in holes:
                        return 2, tick
                    closed = smoke.WebSocketClosed("WebSocket closed")
                    closed.code = 1000 if "close code" in holes else 1008
                    raise closed
                if self.out:
                    return self.out.pop(0)
                clock[0] += 5
                return 2, tick

            def gone(self, _deadline):
                return True

            def close(self):
                self.open = False

        def fetch(path, headers):
            self.assertEqual(path, "/starts/audit")
            bearer = headers.get("Authorization", "").removeprefix("Bearer ")
            ok = 200, b'{"tile":0,"mac_tag":1}\n'
            found = given.get(bearer)
            if found and found[0].open and (clock[0] < found[2] or "expired" in holes):
                if "used" not in holes:
                    del given[bearer]
                return ok
            if found and not found[0].open and "closed socket" in holes:
                return ok
            open_to = ("nothing" in holes and not bearer or "own admission" in holes and bearer == admission
                       or "forged" in holes and bearer.startswith("v1.") and bearer != admission)
            return ok if open_to else (503, b"") if "status" in holes else (401, b"")

        return Conn, fetch, admission, clock

    def prove(self, *holes, grants=True, always=True, expiry=True, admit=True):
        connect, fetch, admission, clock = self.audit_host(*holes, grants=grants)
        probe = smoke.Probe("starts", "starts", "v4")
        with patch.object(smoke.time, "monotonic", lambda: clock[0]):
            return smoke.prove_audit(connect(admitted=True), probe, connect, fetch, admission if admit else None,
                                     always=always, expiry=expiry)

    def test_a_starts_hosts_receipts_are_refused_without_a_grant_of_an_open_socket(self):
        self.assertEqual(self.prove(), {"admissionChecks": "passed", "receipts": 1, "expiryChecked": True})
        for hole, words in (("admission", "was served"), ("close code", "not refused with 1008"),
                            ("nothing", "without its grant"), ("forged", "without its grant"), ("own admission", "without its grant"),
                            ("used", "without its grant"), ("closed socket", "without its grant"),
                            ("expired", "without its grant"), ("status", "without its grant")):
            with self.subTest(hole=hole), self.assertRaisesRegex(AssertionError, words):
                self.prove(hole)
        # A check that cannot run fails: no admission to forge from.
        with self.assertRaisesRegex(AssertionError, "no admission to check"):
            self.prove(admit=False)

    def test_a_host_from_before_grants_is_said_so_and_fails_where_it_must_have_them(self):
        self.assertEqual(self.prove(grants=False, always=False), {"admissionChecks": "not run: the host gives no grants"})
        with self.assertRaisesRegex(AssertionError, "gives no grants"):
            self.prove(grants=False)

    def test_the_summary_line_holds_digests_and_no_line_holds_an_id(self):
        clock, current = [0.0], [{"potato": {"capacity": 96, "host": "i-0example0host00b",
                                             "round": {"id": 1, "size": 2, "seq": 0}}}]

        def until(predicate, by=None):
            # Each wait sees one more catch: the settle wait first, then the catch watch.
            clock[0] += 1
            current[0]["potato"]["round"]["seq"] += 1
            predicate(current[0])
            return current[0]

        out = io.StringIO()
        with patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            smoke.viewer_path("v4", ("potato",), False, [], until, None, lambda: (current[0], {}, "v-1"))
        self.assertNotIn("i-0example0host00b", out.getvalue())
        records = [json.loads(line) for line in out.getvalue().splitlines() if line.strip()]
        summaries = [record for record in records if isinstance(record, dict) and "probes" in record]
        self.assertEqual(len(summaries), 1)
        summary = summaries[0]
        self.assertEqual(summary["probes"], len(summary["attribution"]))
        self.assertEqual(summary["attribution"], [{"mode": "potato", "tile": None, "ok": True,
                                                   "verdict": "pass", "hosts": [smoke.attribution_digest("i-0example0host00b")],
                                                   "instances": []}])


class HostLocalTests(unittest.TestCase):
    """The image factory's validator has a builder security group that admits no inbound port and
    lets out only 80, 443 and 53 over IPv4, so a host-image acceptance that went out through the
    host's public address, or that required a route to a public control address, refused every
    image. Under SMOKE_HOST_LOCAL it reaches the host's public IPv4 address on its private one
    and does not ask the host to prove it is a viewer."""

    LOCAL = {"SMOKE_LIVE_URL": "ws://127.0.0.1:1/live", "SMOKE_HOST_LOCAL": "1.0.0.1=10.0.4.9"}

    def test_the_public_address_is_reached_on_the_private_one(self):
        with patch.dict(os.environ, self.LOCAL), \
                patch.object(smoke, "resolve", return_value=([ipaddress.ip_address("1.0.0.1")], 1)):
            self.assertEqual(smoke.lookup("x-v4.tiles.fleet.test", "v4", ["127.0.0.1:2"]),
                             [ipaddress.ip_address("10.0.4.9")])
        with patch.object(smoke, "resolve", return_value=([ipaddress.ip_address("1.0.0.1")], 1)):
            self.assertEqual(smoke.lookup("x-v4.tiles.fcvm.dev", "v4", ["1.1.1.1"]),
                             [ipaddress.ip_address("1.0.0.1")], "staging is untouched")

    def test_it_is_refused_outside_an_acceptance_and_for_a_bad_mapping(self):
        for env in ({"SMOKE_HOST_LOCAL": "1.0.0.1=10.0.4.9"},
                    {**self.LOCAL, "SMOKE_HOST_LOCAL": "10.0.4.9=1.0.0.1"},
                    {**self.LOCAL, "SMOKE_HOST_LOCAL": "2001:db8::1=10.0.4.9"}):
            with self.subTest(env=env), patch.dict(os.environ, env), self.assertRaises(ValueError):
                smoke.host_local()

    def test_the_host_is_not_asked_to_prove_it_is_a_viewer(self):
        # Without the change this is the control connection to a public address, which the
        # builder group's egress refuses over IPv6 and the smoke then blocks on.
        class Stop(Exception):
            pass
        def live_target(target):
            raise Stop()
        with patch.dict(os.environ, self.LOCAL), \
                patch.object(smoke, "prove_viewer", side_effect=AssertionError("asked the host")), \
                patch.object(smoke, "live_target", live_target), contextlib.redirect_stdout(io.StringIO()), \
                self.assertRaises(Stop):
            smoke.main(family="v6", modes=("wall",), relaunch=False)


class SmokeHoldTests(unittest.TestCase):
    """A drill (the prod Spot reclaim) needs a viewer holding a seat, or the fleet sleeps under it.
    --hold-seconds keeps the smoke's seat after the viewer path and then checks every tile again."""

    def run_main(self, **kw):
        clock, opened, paths = [100.0], [], []
        class Live:
            def __init__(self, *a, **k):
                opened.append(self)
                self.queue = [{"type": "hello", "viewer": "v-1"}, {"type": "admission", "capacity": 5},
                              {"type": "snapshot", "state": {"tiles": []}}]
            def send(self, m): pass
            def message(self, deadline):
                clock[0] += 5
                if clock[0] >= deadline:
                    raise TimeoutError()
                return 1, json.dumps(self.queue.pop(0) if self.queue else {"type": "snapshot", "state": {"tiles": []}}).encode()
            def close(self): pass
        def viewer_path(family, modes, takeover, resolvers, until, commit, now, settle_seconds, watchers):
            until(lambda s: True)
            paths.append(clock[0])
            return 0
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_viewer", lambda f, s: None), patch.object(smoke, "viewer_path", viewer_path), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
            failed = smoke.main(family="v4", modes=("wall",), relaunch=False, **kw)
        return failed, paths, len(opened), out.getvalue()

    def test_a_held_seat_runs_the_viewer_path_again_after_the_hold_on_one_connection(self):
        failed, paths, connections, out = self.run_main(hold_seconds=1800)
        self.assertEqual(failed, 0)
        self.assertEqual(len(paths), 2)
        self.assertGreaterEqual(paths[1] - paths[0], 1800)
        self.assertEqual(connections, 1)
        self.assertIn('"held": 1800', out)

    def test_without_a_hold_the_viewer_path_runs_once(self):
        self.assertEqual(len(self.run_main()[1]), 1)

    def test_the_hold_argument_is_bounded_and_needs_modes(self):
        self.assertEqual(smoke.arguments(["--modes", "wall"])["hold_seconds"], 0)
        self.assertEqual(smoke.arguments(["--modes", "wall", "--hold-seconds", "1800"])["hold_seconds"], 1800)
        for argv in (["--modes", "wall", "--hold-seconds", "1801"], ["--modes", "wall", "--hold-seconds", "-1"],
                     ["--broadcast", "--hold-seconds", "60"],
                     # A mode list that normalizes to nothing would run unheld.
                     ["--modes", ",", "--broadcast", "--hold-seconds", "60"]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                smoke.arguments(argv)

    # Pages' own run (main's deadline with modes) and the Starts host's, in minutes.
    CLASSES = (720 + 900 + smoke.QUOTA_HOLD_SECONDS + 720 + smoke.SETTLE_SECONDS + smoke.STARTS_RATE_HANG_SECONDS + 300) / 60

    def test_only_a_dispatch_holds_and_its_job_gets_the_time(self):
        wf = (HERE.parent.parent / ".github/workflows/fleet-prod-smoke.yml").read_text()
        self.assertIn('HOLD_MINUTES: ${{ inputs.hold_minutes || \'0\' }}', wf)
        # 10#: "010" is ten minutes, not octal eight, and "08" is not an arithmetic error.
        self.assertIn('--hold-seconds "$((10#$HOLD_MINUTES * 60))"', wf)
        for given, seconds in (("010", "600"), ("08", "480"), ("0", "0")):
            got = subprocess.run(["bash", "-c", 'echo "$((10#$HOLD_MINUTES * 60))"'], env={"HOLD_MINUTES": given},
                                 capture_output=True, text=True, check=True).stdout.strip()
            self.assertEqual(got, seconds, given)
        self.assertIn("timeout-minutes: ${{ (inputs.hold_minutes || '0') != '0' && 240 || 145 }}", wf)
        # The run's deadline with a held seat and a soak: two viewer paths, each with its quota
        # hold, and the soak's settle wait. Then the two steps for prod's CPU host classes.
        held = (720 + 2 * (900 + smoke.QUOTA_HOLD_SECONDS) + smoke.HOLD_SECONDS + smoke.SETTLE_SECONDS + 900) / 60
        self.assertGreaterEqual(240, held + self.CLASSES + 5)
        self.assertGreaterEqual(145, (720 + 900 + smoke.QUOTA_HOLD_SECONDS) / 60 + self.CLASSES + 5)
        self.assertNotIn("${{ inputs.hold_minutes }}\n", wf.split("run: |", 1)[1].split("\n\n", 1)[0])


def status_rows(servers, tps=200, phase=3, age=100):
    """`servers` status rows as an agent sends them (fleet/core/src/minecraft.rs, `status_row`)."""
    return b"".join(struct.pack("<BBBBHH", phase, tps, 3, 0, age, 900) for _ in range(servers))


class SoakTests(unittest.TestCase):
    """The soak judges every server of every host from the status rows, not the 16 the state
    lists, and says which limit a run broke."""

    HOSTS = ("aaaaaaaaaaaa", "bbbbbbbbbbbb")

    def message(self, key, rows, busy=20.0, used=100 * 1024):
        return {"type": "minecraft_status", "host": key, "t": 1, "rows": base64.b64encode(rows).decode(),
                "cpus": 96, "busy": busy, "mem_total_mib": 377 * 1024, "mem_used_mib": used}

    def state(self, servers=64, fps=30.0):
        first = 1
        hosts = []
        for key in self.HOSTS:
            numbers = list(range(first, first + servers))
            first += servers
            hosts.append({"key": key, "servers": numbers,
                          "frames": {"prefix": "wss://mc-", "suffix": ".tiles.fcvm.dev/view", "names": [f"{n}-abcdefgh" for n in numbers]},
                          "frames_v4": {"prefix": "wss://mc-", "suffix": "-v4.tiles.fcvm.dev/view", "names": [f"{n}-abcdefgh" for n in numbers]}})
        return {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "running", "fps": fps},
                          {"id": "ec2:1", "half": "ec2", "phase": "running", "fps": 3.0}],
                "minecraft": {"tiles": [{"id": f"mc:{n}", "slot": f"mc-{n}", "phase": "running"} for n in range(1, 17)],
                              "field": {"servers": servers * 2, "hosts": hosts}}}

    def soak(self, seconds=600, change=None, state=None, **limits):
        """A run of `seconds`: each host a report a second; `change(t, key)` gives that second's
        message in place of a healthy one, or False for none."""
        soak = smoke.Soak(64, **limits)
        soak.start(1000.0)
        for t in range(seconds):
            soak.see(state or self.state(), 1000.0 + t)
            for key in self.HOSTS:
                m = change(t, key) if change else None
                if m is not False:
                    soak.status(m or self.message(key, status_rows(64)), 1000.0 + t)
        return soak, soak.report(1000.0 + seconds)

    def test_a_healthy_run_passes_with_every_server_counted(self):
        soak, line = self.soak()
        self.assertTrue(line["ok"], line)
        self.assertTrue(soak.all_well())
        self.assertEqual((line["servers"], [h["servers"] for h in line["hosts"]]), (128, [64, 64]))
        self.assertEqual(line["hosts"][0]["readings"], 64 * 600)
        self.assertEqual((line["hosts"][0]["lowestTps"], line["wall"]["fpsMedian"], line["hosts"][0]["memoryMaxGiB"]), (20.0, 30.0, 100.0))
        for key in self.HOSTS:
            self.assertNotIn(key, json.dumps(line))

    def test_one_server_past_the_listed_ones_that_stays_slow_down_or_silent_fails(self):
        # Server 40 of the second host: `tiles` does not list it.
        for bad in (status_rows(1, tps=194), status_rows(1, tps=255), status_rows(1, phase=1), status_rows(1, phase=4)):
            def change(t, key):
                if key == self.HOSTS[1] and t >= 300:
                    return self.message(key, status_rows(39) + bad + status_rows(24))
            with self.subTest(bad=bad):
                soak, line = self.soak(change=change)
                self.assertFalse(line["ok"])
                self.assertFalse(soak.all_well())
                self.assertIn("for too long", line["error"])
                self.assertTrue(line["hosts"][0]["longestNotWellS"] < 120 <= line["hosts"][1]["longestNotWellS"])

    def test_a_scheduled_reset_is_counted_and_is_no_failure(self):
        # The coordinator resets each server 30 minutes after its launch: ten seconds down here.
        def change(t, key):
            if 300 <= t < 310:
                return self.message(key, status_rows(64, phase=1, tps=255, age=65535))
            if t >= 310:
                return self.message(key, status_rows(64, age=t - 310))
        _, line = self.soak(change=change)
        self.assertTrue(line["ok"], line)
        self.assertEqual((line["hosts"][0]["restarts"], line["hosts"][0]["fewestRunning"]), (64, 0))
        self.assertEqual(line["hosts"][0]["longestNotWellS"], 10)

    def test_scattered_low_readings_fail_by_their_share(self):
        def every(n):
            return lambda t, key: self.message(key, status_rows(64, tps=180)) if t % n == 0 else None
        self.assertTrue(self.soak(change=every(200))[1]["ok"])
        self.assertEqual(self.soak(change=every(20))[1]["error"], "too many tick readings low or unanswered")

    def test_each_limit_names_itself(self):
        full = lambda **kw: lambda t, key: self.message(key, status_rows(64), **kw)
        no_reading = self.message(self.HOSTS[0], status_rows(64))
        for k in ("busy", "mem_used_mib"):
            no_reading.pop(k)
        for change, state, want in (
                (full(busy=71.0), None, "a host's CPUs were busier than the limit"),
                (full(used=302 * 1024), None, "a host used more memory than the limit"),
                (None, self.state(fps=24.0), "the wall's frame rate fell below the limit"),
                (None, dict(self.state(), tiles=[]), "no wall tile reported a frame rate"),
                (lambda t, key: self.message(key, status_rows(4)), None, "a host does not run the expected number of servers"),
                (lambda t, key: False, None, "a host sent no status rows for too long"),
                (lambda t, key: False if key == self.HOSTS[0] and t > 400 else None, None, "a host sent no status rows for too long"),
                (lambda t, key: dict(no_reading, host=key), None, "a host reported no CPU reading; a host reported no memory reading")):
            with self.subTest(want=want):
                line = self.soak(change=change, state=state)[1]
                self.assertFalse(line["ok"])
                self.assertIn(want, line["error"])

    def test_what_goes_missing_from_the_state_counts_against_the_run(self):
        # Twelve wall tiles: one tile's outage is under 5 percent of the readings, so the frame
        # rate's percentile alone would not show it.
        wall = lambda **last: [{"id": f"fcvm:{n}", "half": "fcvm", "phase": "running", "fps": 30.0} for n in range(1, 12)] + (
            [{"id": "fcvm:12", "half": "fcvm", "phase": "running", "fps": 30.0, **last}] if last.get("phase") != "gone" else [])
        def run(at):
            soak = smoke.Soak(64)
            soak.start(1000.0)
            for t in range(600):
                state = at(t)
                if state is not None:
                    soak.see(dict(self.state(), tiles=state), 1000.0 + t)
                for key in self.HOSTS:
                    soak.status(self.message(key, status_rows(64)), 1000.0 + t)
            return soak.report(1600.0)
        for last in ({"phase": "failed", "fps": 0}, {"phase": "gone"}, {"fps": None}, {"fps": 0}):
            with self.subTest(last=last):
                line = run(lambda t: wall(**(last if 100 <= t < 400 else {})))
                self.assertEqual(line.get("error"), "a wall tile was down for too long")
                self.assertGreaterEqual(line["wall"]["longestDownS"], 299)
        self.assertEqual(run(lambda t: wall() if t < 400 else None).get("error"), "the coordinator sent no state for too long")
        # A relaunch, and a tile lent to a viewer that reports no rate, are no outage.
        self.assertTrue(run(lambda t: wall(**({"phase": "restoring", "fps": None} if 100 <= t < 110 else {})))["ok"])
        self.assertTrue(run(lambda t: wall(phase="borrowed", fps=None))["ok"])

    def test_a_fleet_that_lists_every_server_and_no_host_is_judged_too(self):
        tiles = {"tiles": [{"id": "fcvm:1", "half": "fcvm", "phase": "running", "fps": 30.0}],
                 "minecraft": {"tiles": [{"slot": f"mc-{n}"} for n in range(1, 9)]}}
        soak = smoke.Soak(4)
        soak.see(tiles, 1.0)
        self.assertFalse(soak.all_well())
        self.assertIn("no host sent a status row", soak.report(2.0)["error"])
        soak.status(self.message(self.HOSTS[0], status_rows(4)), 2.0)
        self.assertFalse(soak.all_well(), "the second host has not reported")
        soak.see(tiles, 2.0)
        self.assertEqual(soak.report(3.0)["error"], "the hosts' rows do not cover every server the coordinator names")
        soak.status(self.message(self.HOSTS[1], status_rows(4)), 2.0)
        self.assertTrue(soak.all_well())
        self.assertTrue(soak.report(3.0)["ok"])

    def test_the_servers_the_state_does_not_list_are_swept_over_the_family(self):
        state = self.state()
        state["minecraft"]["field"]["hosts"][1]["frames_v4"]["names"][0] = None
        tiles = smoke.unlisted_servers(state)
        self.assertEqual([t["id"] for t in tiles], [f"mc-{n}" for n in range(17, 129)])
        self.assertEqual((tiles[0]["frame_url"], tiles[0]["frame_url_v4"]),
                         ("wss://mc-17-abcdefgh.tiles.fcvm.dev/view", "wss://mc-17-abcdefgh-v4.tiles.fcvm.dev/view"))
        self.assertIsNone(tiles[48]["frame_url_v4"])
        for heals in (True, False):
            asked, waits = [], []
            def probe(mode, half, t, family, admit, viewer, resolvers, takeover=None):
                p = smoke.Probe(mode, t["id"], family)
                p.ok = t["id"] != "mc-90" or (heals and "mc-90" in asked)
                p.error = ("AssertionError", "timed out")
                asked.append(t["id"])
                return p
            out = io.StringIO()
            with patch.object(smoke, "probe_tile", probe), contextlib.redirect_stdout(out):
                failed = smoke.sweep_unlisted("v4", [], lambda p, by: waits.append(by), lambda: (state, {}, "v-1"))
            self.assertEqual((failed, len(asked), asked.count("mc-90")), (0 if heals else 1, 113, 2))
            self.assertEqual(json.loads(out.getvalue().splitlines()[-1]), {"unlistedServers": 112, "family": "v4", "failed": failed})

    def test_a_failed_server_a_viewer_borrows_before_the_retry_is_probed_again(self):
        # mc-90 fails the sweep; before the retry a viewer borrows it, so the state lists it.
        for heals in (True, False):
            state, asked = self.state(), []
            def probe(mode, half, t, family, admit, viewer, resolvers, takeover=None):
                p = smoke.Probe(mode, t["id"], family)
                p.ok = t["id"] != "mc-90" or (heals and "mc-90" in asked)
                p.error = ("AssertionError", "timed out")
                asked.append(t["id"])
                return p
            def wait(predicate, by):
                if "mc-90" in asked:
                    state["minecraft"]["tiles"].append({"id": "mc:90", "slot": "mc-90", "phase": "borrowed"})
            with self.subTest(heals=heals), patch.object(smoke, "probe_tile", probe), \
                    contextlib.redirect_stdout(io.StringIO()):
                failed = smoke.sweep_unlisted("v4", [], wait, lambda: (state, {}, "v-1"))
                self.assertEqual((failed, asked.count("mc-90")), (0 if heals else 1, 2))

    def test_a_server_gone_from_the_field_before_the_retry_keeps_its_failure(self):
        state, asked = self.state(), []
        def probe(mode, half, t, family, admit, viewer, resolvers, takeover=None):
            p = smoke.Probe(mode, t["id"], family)
            p.ok = t["id"] != "mc-90"
            p.error = ("AssertionError", "timed out")
            asked.append(t["id"])
            return p
        def wait(predicate, by):
            if "mc-90" in asked:
                state["minecraft"]["field"]["hosts"][1]["servers"] = [n for n in range(65, 129) if n != 90]
        with patch.object(smoke, "probe_tile", probe), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(smoke.sweep_unlisted("v4", [], wait, lambda: (state, {}, "v-1")), 1)

    def test_an_outage_that_ends_after_a_silence_still_counts_its_whole_length(self):
        # Down from t=100; the last bad row and state arrive at t=219, nothing until t=230,
        # when the server and the wall tile are back: a 130 s outage behind an 11 s silence.
        def change(t, key):
            if 100 <= t < 220:
                return self.message(key, status_rows(64, tps=150))
            if 220 <= t < 230:
                return False
        soak = smoke.Soak(64)
        soak.start(1000.0)
        down = self.state(fps=0.0)
        for t in range(600):
            if not 220 <= t < 230:
                soak.see(down if 100 <= t < 220 else self.state(), 1000.0 + t)
            for key in self.HOSTS:
                m = change(t, key)
                if m is not False:
                    soak.status(m or self.message(key, status_rows(64)), 1000.0 + t)
        line = soak.report(1600.0)
        self.assertFalse(line["ok"], line)
        self.assertIn("a server was down, unanswered or under its tick rate for too long", line["error"])
        self.assertIn("a wall tile was down for too long", line["error"])
        self.assertEqual((line["hosts"][0]["longestNotWellS"], line["wall"]["longestDownS"]), (130, 130))

    def test_main_soaks_through_the_hold_and_asks_again_after_a_reconnect(self):
        clock, opened = [100.0], []
        case = self
        for tps, want in ((200, 0), (150, 1)):
            clock[0], opened[:] = 100.0, []
            class Live:
                def __init__(self, *a, **k):
                    opened.append(self)
                    self.sent, self.n = [], 0
                    self.queue = [{"type": "hello", "viewer": "v-1"}, {"type": "admission", "capacity": 5}]
                def send(self, m): self.sent.append(m)
                def message(self, deadline):
                    clock[0] += 0.5
                    if clock[0] >= deadline:
                        raise TimeoutError()
                    if len(opened) == 1 and clock[0] > 500:
                        raise smoke.WebSocketClosed("WebSocket closed")
                    if self.queue:
                        return 1, json.dumps(self.queue.pop(0)).encode()
                    self.n += 1
                    if self.n % 3 == 0:
                        return 1, json.dumps({"type": "snapshot", "state": case.state()}).encode()
                    slow = tps if clock[0] > 400 else 200
                    return 1, json.dumps(case.message(case.HOSTS[self.n % 3 - 1], status_rows(64, tps=slow))).encode()
                def close(self): pass
            env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
                   "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
            def get(url, headers=None):
                return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                    302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
            out = io.StringIO()
            with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                    patch.object(smoke, "prove_viewer", lambda f, s: None), patch.object(smoke, "viewer_path", lambda *a, **k: 0), \
                    patch.object(smoke, "sweep_unlisted", lambda *a: 0), \
                    patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(out):
                args = smoke.arguments(["--modes", "wall,minecraft", "--hold-seconds", "900", "--soak-servers", "64"])
                failed = smoke.main(**args)
            lines = [json.loads(l) for l in out.getvalue().splitlines()]
            soak = [l for l in lines if l.get("tile") == "soak"]
            with self.subTest(tps=tps):
                self.assertEqual((failed, len(soak), soak[0]["ok"], soak[0]["seconds"]), (want, 1, not want, 900))
                self.assertIn({"allServersWell": True, "waitedS": 2}, lines)
                self.assertEqual(len(opened), 2)
                for live in opened:
                    self.assertEqual(live.sent[1], {"type": "visibility", "visible": True, "minecraft": True})

    def test_the_soak_needs_a_hold_and_both_modes_and_its_workflows_pass_it(self):
        self.assertIsNone(smoke.arguments(["--modes", "wall,minecraft", "--hold-seconds", "60"])["soak"])
        for argv in (["--modes", "wall,minecraft", "--soak-servers", "64"], ["--modes", "wall", "--hold-seconds", "60", "--soak-servers", "64"],
                     ["--modes", "wall,minecraft", "--hold-seconds", "60", "--soak-servers", "-1"]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                smoke.arguments(argv)
        for name in ("fleet-viewer-smoke.yml", "fleet-prod-smoke.yml"):
            wf = (HERE.parent.parent / ".github/workflows" / name).read_text()
            with self.subTest(name=name):
                self.assertIn('--hold-seconds "$((10#$HOLD_MINUTES * 60))" --soak-servers "$((10#$SOAK_SERVERS))"', wf)
                self.assertIn("HOLD_MINUTES: ${{ inputs.hold_minutes || '0' }}", wf)
                self.assertIn("SOAK_SERVERS: ${{ inputs.soak_servers || '0' }}", wf)
                minutes = "240 || 145" if name == "fleet-prod-smoke.yml" else "155 || 60"
                self.assertIn("timeout-minutes: ${{ (inputs.hold_minutes || '0') != '0' && %s }}" % minutes, wf)


class SmokeWorkflowTests(unittest.TestCase):
    """The deploys call fleet-viewer-smoke.yml. Its jobs read the Access token from the
    fleet-stage-deploy environment's secrets, which a called workflow gets only when its caller
    passes them: without `secrets: inherit` the first run on main sent an empty token and failed
    its Access check (2026-11-13)."""

    def test_every_caller_of_the_smoke_passes_its_secrets(self):
        import re
        callers = []
        for path in sorted((HERE.parent.parent / ".github" / "workflows").glob("*.yml")):
            text = path.read_text()
            for job in re.split(r"(?m)^  (?=[\w-]+:\n)", text.split("\njobs:\n", 1)[-1]):
                if "uses: ./.github/workflows/fleet-viewer-smoke.yml" not in job:
                    continue
                callers.append(path.name)
                self.assertRegex(job, r"(?m)^    secrets: inherit$", f"{path.name}: the smoke gets no secrets")
        self.assertEqual(callers, ["fleet-coordinator-deploy.yml", "fleet-release-check.yml", "fleet-web-deploy.yml"],
                         "the coordinator and web deploys and the image release check call the smoke")


class ResolveTests(unittest.TestCase):
    """The public-resolver check against a resolver on loopback that answers as it is told."""

    def resolver(self, answer):
        import threading
        server = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        server.bind(("127.0.0.1", 0))
        self.addCleanup(server.close)
        def serve():
            try:
                query, peer = server.recvfrom(4096)
            except OSError:
                return
            for reply in answer(query):
                server.sendto(reply, peer)
        threading.Thread(target=serve, daemon=True).start()
        return server.getsockname()[1]

    @staticmethod
    def reply(query, rcode=0, tc=False, records=()):
        """The reply to query: its question, then (type, rdata) answers owned by a pointer to it."""
        question = query[12:len(query) - 11]
        flags = 0x8180 | rcode | (0x0200 if tc else 0)
        out = query[:2] + struct.pack(">HHHHH", flags, 1, len(records), 0, 0) + question
        for kind, rdata in records:
            out += b"\xc0\x0c" + struct.pack(">HHIH", kind, 1, 60, len(rdata)) + rdata
        return out

    def ask(self, answer, qtype=28):
        port = self.resolver(answer)
        with patch.object(smoke, "DNS_PORT", port):
            return smoke.resolve("127.0.0.1", "slot-1-abcdefgh.tiles.fcvm.dev", qtype, 0.5)[0]

    def test_an_answer_is_read(self):
        v6 = socket.inet_pton(socket.AF_INET6, "2001:db8::1")
        got = self.ask(lambda q: [self.reply(q, records=[(5, b"\x00"), (28, v6)])])
        self.assertEqual([str(a) for a in got], ["2001:db8::1"])

    def test_a_reply_to_another_query_is_ignored(self):
        v4 = socket.inet_aton("192.0.2.1")
        # Query ids are random and can be any value, so the other id is made from this one. Id 0
        # is the one a fixed foreign id of 0 failed on, once in 65,536 runs.
        with patch.object(smoke.os, "urandom", bytes):
            got = self.ask(lambda q: [bytes([q[0] ^ 1]) + self.reply(q)[1:], self.reply(q, records=[(1, v4)])], qtype=1)
        self.assertEqual([str(a) for a in got], ["192.0.2.1"])

    def test_nxdomain_servfail_and_truncation_fail(self):
        for answer in (lambda q: [self.reply(q, rcode=3)], lambda q: [self.reply(q, rcode=2)],
                       lambda q: [self.reply(q, tc=True)]):
            with self.subTest(), self.assertRaises(AssertionError):
                self.ask(answer)

    def test_no_answer_in_time_fails(self):
        with self.assertRaises(TimeoutError):
            self.ask(lambda q: [])

    def test_a_cut_reply_or_a_bad_label_raises(self):
        _, q = smoke.dns_query("x.fcvm.dev", 1)
        cut = self.reply(q, records=[(1, b"\x01\x02\x03\x04")])[:-2]
        with self.assertRaises(ValueError):
            smoke.addresses(cut, q[:2], q, 1)
        bad = self.reply(q)[:6] + b"\x00\x01" + self.reply(q)[8:] + b"\x40" + b"a" * 64
        with self.assertRaises(ValueError):
            smoke.addresses(bad, q[:2], q, 1)

    def test_a_fresh_name_must_answer_everywhere_within_the_bound(self):
        tile = {"frame_url": "wss://slot-1-abcdefgh.tiles.fcvm.dev/frames",
                "frame_url_v4": "wss://slot-1-abcdefgh-v4.tiles.fcvm.dev:20200/frames"}
        asked = []
        def resolve(resolver, name, qtype, timeout):
            asked.append((resolver, name, qtype))
            return ([], 1) if resolver == "9.9.9.9" and qtype == 1 else (["x"], 1)
        with patch.object(smoke, "resolve", resolve), self.assertRaises(AssertionError):
            smoke.prove_resolves(tile)
        self.assertEqual(len(asked), 6)
        clock = [0.0]
        def slow(resolver, name, qtype, timeout):
            clock[0] += 2.5
            return ["x"], 1
        with patch.object(smoke, "resolve", slow), patch.object(smoke.time, "monotonic", lambda: clock[0]), \
                self.assertRaises(AssertionError):
            smoke.prove_resolves(tile)
        with patch.object(smoke, "resolve", lambda *a: (["x"], 1)):
            slowest, sends = smoke.prove_resolves(tile)
            self.assertLess(slowest, 2.0)
            self.assertEqual(sends, 1)


class PublishTests(unittest.TestCase):
    def test_malformed_commit_or_repository_never_runs_a_command(self):
        env = {"GITHUB_SHA": "main", "COORDINATOR_REPO": "registry.example/image", "COORDINATOR_RELEASE": "fcvm-coordinator-release"}
        with patch.dict(os.environ, env), patch.object(publish, "command") as command:
            with self.assertRaises(ValueError): publish.main()
            command.assert_not_called()
        env["GITHUB_SHA"] = "a" * 40
        with patch.dict(os.environ, env), patch.object(publish, "command") as command:
            with self.assertRaises(ValueError): publish.main()
            command.assert_not_called()


class WorkerDeployMessageTests(unittest.TestCase):
    def test_every_wrangler_message_is_one_word(self):
        # fleet/web is an OpenNext project: `wrangler deploy` hands its arguments to `opennextjs-cloudflare deploy`,
        # which splits them on whitespace, so `--message "fcvm <sha>"` made the commit the entry point and failed prod's
        # first Worker release (ejc3/fcvm run 44872476086). Every message is one word.
        import re
        workflows = HERE.parent.parent / ".github" / "workflows"
        found = 0
        for path in sorted(workflows.glob("*.yml")):
            for line in path.read_text().splitlines():
                if "wrangler" not in line:
                    continue
                for value in re.findall(r'--message[ =]("[^"]*"|\S+)', line):
                    found += 1
                    self.assertNotRegex(value.strip('"'), r"\s", f"{path.name}: {line.strip()}")
        self.assertGreater(found, 0, "no wrangler --message found: the check is not looking where the workflows are")


class ReleaseInvocationTests(unittest.TestCase):
    """The Lambda invocation: what a failed release prints, and a call that ends without a result."""

    DIGEST = "sha256:" + "c" * 64

    def run_publish(self, results):
        """Run main() with each `aws lambda invoke` taking the next entry: a result dict, or an exit status."""
        results, sleeps = list(results), []
        def command(args, body=None, env=None, allow_missing=False):
            if args[1] == "ecr":
                return json.dumps({"imageDetails": [{"imageDigest": self.DIGEST}]})
            outcome = results.pop(0)
            if isinstance(outcome, int):
                raise publish.CommandFailed(args[0], outcome)
            Path(args[-1]).write_text(json.dumps(outcome))
            return json.dumps({"StatusCode": 200})
        env = {"GITHUB_SHA": "a" * 40, "COORDINATOR_REPO": "111122223333.dkr.ecr.us-east-2.amazonaws.com/fcvm-fleet/coordinator",
               "COORDINATOR_RELEASE": "fcvm-coordinator-release"}
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(publish, "command", command), \
                patch.object(publish.time, "sleep", sleeps.append), contextlib.redirect_stdout(out):
            try:
                publish.main()
                error = None
            except Exception as caught:
                error = caught
        self.assertEqual(results, [], "not every scripted invocation ran")
        return out.getvalue(), error, sleeps

    def test_a_failed_release_prints_its_step_and_code_and_nothing_else(self):
        printed, error, _ = self.run_publish([{
            "status": "failed", "errorType": "ClientError", "step": "unlock",
            "code": "ConditionalCheckFailedException", "message": "secret detail", "taskDefinition": "secret"}])
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual([json.loads(line) for line in printed.splitlines()],
                         [{"release": {"step": "unlock", "code": "ConditionalCheckFailedException"}}])

    def test_a_field_that_is_not_a_plain_token_is_not_printed(self):
        printed, error, _ = self.run_publish([{"status": "failed", "step": "rollout", "code": "has spaces: secret"}])
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual([json.loads(line) for line in printed.splitlines()], [{"release": {"step": "rollout"}}])

    def test_an_invocation_that_ends_without_a_result_is_retried_until_the_release_reports(self):
        printed, error, sleeps = self.run_publish(
            [255, 254, {"status": "busy"}, {"status": "unchanged", "digest": self.DIGEST}])
        self.assertIsNone(error)
        self.assertEqual(sleeps, [60, 60, 60])
        self.assertEqual(json.loads(printed.splitlines()[-1])["status"], "unchanged")

    def test_a_call_the_cli_rejects_before_invoking_is_not_retried(self):
        # 252: the command's syntax was refused; 253: the configuration was. Nothing was invoked.
        for status in (252, 253):
            printed, error, sleeps = self.run_publish([status])
            self.assertIsInstance(error, publish.CommandFailed)
            self.assertEqual(error.returncode, status)
            self.assertEqual(sleeps, [])
            self.assertEqual(printed, "")

    def test_a_failed_aws_call_carries_its_error_code_and_nothing_else_of_stderr(self):
        with tempfile.TemporaryDirectory() as d:
            aws = Path(d) / "aws"
            aws.write_text("#!/bin/sh\necho 'An error occurred (AccessDeniedException) when calling the Invoke operation: "
                           "User: arn:aws:sts::111122223333:assumed-role/secret is not authorized' >&2\nexit 254\n")
            aws.chmod(0o755)
            with patch.dict(os.environ, {"PATH": d + os.pathsep + os.environ["PATH"]}):
                with self.assertRaises(publish.CommandFailed) as caught:
                    publish.command(["aws", "lambda", "invoke"])
        self.assertEqual((caught.exception.returncode, caught.exception.code), (254, "AccessDeniedException"))
        self.assertNotIn("111122223333", str(caught.exception))

    def test_the_retry_line_names_the_aws_error_code(self):
        results = [publish.CommandFailed("aws", 254, "ResourceConflictException"), {"status": "unchanged", "digest": self.DIGEST}]
        sleeps, out = [], io.StringIO()
        def command(args, body=None, env=None, allow_missing=False):
            if args[1] == "ecr":
                return json.dumps({"imageDetails": [{"imageDigest": self.DIGEST}]})
            outcome = results.pop(0)
            if isinstance(outcome, Exception):
                raise outcome
            Path(args[-1]).write_text(json.dumps(outcome))
            return json.dumps({"StatusCode": 200})
        env = {"GITHUB_SHA": "a" * 40, "COORDINATOR_REPO": "111122223333.dkr.ecr.us-east-2.amazonaws.com/fcvm-fleet/coordinator",
               "COORDINATOR_RELEASE": "fcvm-coordinator-release"}
        with patch.dict(os.environ, env), patch.object(publish, "command", command), \
                patch.object(publish.time, "sleep", sleeps.append), contextlib.redirect_stdout(out):
            publish.main()
        self.assertIn("(aws exit 254, ResourceConflictException); retrying in 60 seconds", out.getvalue())

    def test_invocations_that_never_return_a_result_still_fail(self):
        printed, error, sleeps = self.run_publish([255] * 11)
        self.assertIsInstance(error, publish.CommandFailed)
        self.assertEqual(len(sleeps), 10)


class FailureLineTests(unittest.TestCase):
    """Issue 2540: nine staging deploys ended with {"status": "failed", "errorType": "RuntimeError"} and nothing else.
    The final line repeats the message of this script's own failures and the release function's errorType, and
    never an arbitrary exception's message."""

    def final_line(self, exception=None, *, payload=None, env=None):
        out = io.StringIO()
        env = env or {"GITHUB_SHA": "a" * 40, "COORDINATOR_REPO": "111122223333.dkr.ecr.us-east-2.amazonaws.com/fcvm-fleet/coordinator",
                      "COORDINATOR_RELEASE": "fcvm-coordinator-release"}
        def command(args, body=None, env=None, allow_missing=False):
            if args[1] == "ecr":
                return json.dumps({"imageDetails": [{"imageDigest": "sha256:" + "c" * 64}]})
            Path(args[-1]).write_text(json.dumps(payload))
            return json.dumps({"StatusCode": 200, "FunctionError": "Unhandled"})
        with patch.dict(os.environ, env), contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            if exception is not None:
                with patch.object(publish, "main", side_effect=exception):
                    publish.run([])
            else:
                with patch.object(publish, "command", command):
                    publish.run([])
        return json.loads(out.getvalue().splitlines()[-1])

    def test_a_function_error_prints_the_functions_error_type(self):
        line = self.final_line(payload={"errorType": "Sandbox.Timedout", "errorMessage": "secret", "stackTrace": ["x"]})
        self.assertEqual(line, {"status": "failed", "errorType": "Failure", "error": "release function failed: Sandbox.Timedout"})

    def test_a_function_error_type_that_is_not_a_token_is_not_printed(self):
        line = self.final_line(payload={"errorType": "has spaces: secret"})
        self.assertEqual(line["error"], "release function failed")

    def test_a_release_that_stays_busy_says_so(self):
        lane = ReleaseInvocationTests()
        lane.DIGEST = ReleaseInvocationTests.DIGEST
        printed, error, _ = ReleaseInvocationTests.run_publish(lane, [{"status": "busy"}] * 11)
        self.assertEqual(str(error), "staging release did not complete (status busy)")

    def test_a_staging_that_runs_a_descendant_names_the_commit(self):
        line = self.final_line(publish.Failure("staging runs a descendant of " + "a" * 40 + ": this release was not made"))
        self.assertEqual(line["error"], "staging runs a descendant of " + "a" * 40 + ": this release was not made")

    def test_a_newer_lane_build_refusal_prints_its_message(self):
        refusal = publish.lane_release().Refusal("no lane build pairs with " + "a" * 40 + ": keep-built holds a newer lane build")
        self.assertEqual(self.final_line(refusal)["error"], str(refusal))

    def test_other_exceptions_print_their_type_only(self):
        # The lane module's git failure carries git's stderr; a subprocess error carries its output.
        for error in (RuntimeError("git merge-base failed (128): fatal: /home/secret"), ValueError("secret")):
            self.assertEqual(self.final_line(error), {"status": "failed", "errorType": type(error).__name__})


class LaneReleaseTests(unittest.TestCase):
    """The staging release with the Lambda lane: off (FLEET_LAMBDA_LANE unset or off) it is exactly the release
    without a lane; on, it asks the release function which lane image the coordinator runs, selects the lane build
    that pairs with this commit for staging (fleet/lambda/release.py), and releases with that digest. A release
    that fails puts the selection back unless the function reports the new lane image running."""

    DIGEST = "sha256:" + "c" * 64
    RUNNING = "sha256:" + "1" * 64
    SELECTED = "sha256:" + "2" * 64
    BEFORE = {"current": RUNNING, "previous": "sha256:" + "0" * 64, "next": RUNNING}
    OLDER, NEWER = "9" * 40, "e" * 40  # an ancestor and a descendant of the run's commit, "a" * 40

    def run_publish(self, results, lane=None, real_select=None):
        results, events = list(results), []
        def command(args, body=None, env=None, allow_missing=False):
            if args[1] == "ecr":
                return json.dumps({"imageDetails": [{"imageDigest": self.DIGEST}]})
            events.append(("invoke", json.loads(body)))
            outcome = results.pop(0)
            if isinstance(outcome, Exception):
                raise outcome
            Path(args[-1]).write_text(json.dumps(outcome))
            return json.dumps({"StatusCode": 200})
        def select_lane(stack, running, paired):
            events.append(("select", stack, running, paired))
            return self.SELECTED, dict(self.BEFORE)
        def restore_lane(stack, before):
            events.append(("restore", stack, before))
        def is_ancestor(older, newer):
            # Strict: publish.py never asks about a commit and itself (its `c != commit` guard).
            assert older != newer, "asked whether a commit is its own ancestor"
            events.append(("ancestry", older, newer))
            return (older, newer) in {("9" * 40, "a" * 40), ("a" * 40, "e" * 40), ("9" * 40, "e" * 40)}
        github_output = tempfile.NamedTemporaryFile("r", delete=False)
        self.addCleanup(os.unlink, github_output.name)
        env = {"GITHUB_SHA": "a" * 40, "COORDINATOR_REPO": "111122223333.dkr.ecr.us-east-2.amazonaws.com/fcvm-fleet/coordinator",
               "COORDINATOR_RELEASE": "fcvm-coordinator-release", "GITHUB_OUTPUT": github_output.name}
        if lane is not None:
            env["FLEET_LAMBDA_LANE"] = lane
        env.setdefault("PAIRED_LANE_DIGEST", os.environ.get("PAIRED_LANE_DIGEST", self.SELECTED))
        env.setdefault("LAMBDA_TILE_REPO", "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile")
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(publish, "command", command), \
                patch.object(publish, "select_lane", select_lane if real_select is None else publish.select_lane), \
                patch.object(publish, "restore_lane", restore_lane), \
                patch.object(publish, "commit_is_ancestor", is_ancestor), \
                patch.object(publish.time, "sleep", lambda s: None), contextlib.redirect_stdout(out):
            if lane is None:
                os.environ.pop("FLEET_LAMBDA_LANE", None)
            try:
                publish.main()
                error = None
            except Exception as caught:
                error = caught
        self.printed = [json.loads(line) for line in out.getvalue().splitlines() if line.startswith("{")]
        self.github_output = Path(github_output.name).read_text()
        return events, error

    def release_payload(self):
        return {"commit": "a" * 40, "digest": self.DIGEST, "lambda_digest": self.SELECTED}

    def test_with_the_lane_off_the_release_is_exactly_todays(self):
        for lane in (None, "", "off"):
            with self.subTest(lane=lane):
                events, error = self.run_publish([{"status": "deployed", "digest": self.DIGEST}], lane)
                self.assertIsNone(error)
                self.assertEqual(events, [("invoke", {"commit": "a" * 40, "digest": self.DIGEST})])

    def test_with_the_lane_on_the_release_carries_the_selected_build_in_order(self):
        events, error = self.run_publish([
            {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]},
            {"status": "deployed", "digest": self.DIGEST, "lambda_digest": self.SELECTED}], "on")
        self.assertIsNone(error)
        self.assertEqual(events, [("invoke", {"action": "lane"}), ("ancestry", "a" * 40, self.OLDER),
                                  ("select", "stage", self.RUNNING, self.SELECTED), ("invoke", self.release_payload())])

    def test_a_release_of_an_ancestor_of_what_staging_runs_fails_the_release_step(self):
        # Invariant 1 again, under the release step: the order step decides the skip, so a descendant found here
        # means staging moved between the two steps. Nothing is selected or released, and the step fails rather
        # than conclude success for a release it did not make (prod's release discovery reads that conclusion).
        events, error = self.run_publish([{"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.NEWER]}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertIn("staging runs a descendant", str(error))
        self.assertEqual(events, [("invoke", {"action": "lane"}), ("ancestry", "a" * 40, self.NEWER)])

    def test_staging_running_this_very_commit_is_released_normally(self):
        events, error = self.run_publish([{"status": "ok", "lambda_digest": self.RUNNING, "commits": ["a" * 40]},
                                          {"status": "unchanged", "digest": self.DIGEST, "lambda_digest": self.SELECTED}], "on")
        self.assertIsNone(error)
        self.assertEqual(events, [("invoke", {"action": "lane"}), ("select", "stage", self.RUNNING, self.SELECTED),
                                  ("invoke", self.release_payload())])

    def run_order(self, results, lane="on", stranded=None, refused=False, real=False):
        results, sent = list(results), []
        def invoke(function, payload):
            sent.append(payload)
            return results.pop(0)
        def is_ancestor(older, newer):
            assert older != newer
            return (older, newer) in {("a" * 40, "e" * 40)}
        def pair_lane(commit):
            if refused:
                raise publish.lane_release().Refusal("no lane build pairs with this commit")
            return self.SELECTED
        github_output = tempfile.NamedTemporaryFile("r", delete=False)
        self.addCleanup(os.unlink, github_output.name)
        env = {"GITHUB_SHA": "a" * 40, "COORDINATOR_RELEASE": "fcvm-coordinator-release",
               "GITHUB_OUTPUT": github_output.name}
        if lane is not None:
            env["FLEET_LAMBDA_LANE"] = lane
        out = io.StringIO()
        with patch.dict(os.environ, env), patch.object(publish, "invoke", invoke), \
                patch.object(publish, "commit_is_ancestor", is_ancestor), \
                patch.object(publish, "stranded_behind", publish.stranded_behind if real else (lambda commit: stranded)), \
                patch.object(publish, "pair_lane", pair_lane, create=True) if not real else contextlib.nullcontext(), \
                patch.object(publish, "command", side_effect=AssertionError("the order step pushes nothing")), \
                contextlib.redirect_stdout(out), self.assertRaises(SystemExit) as exit:
            if lane is None:
                os.environ.pop("FLEET_LAMBDA_LANE", None)
            publish.run(["--order"])
            raise SystemExit(0)
        self.order_printed = out.getvalue()
        return exit.exception.code, sent, Path(github_output.name).read_text()

    def test_the_order_step_skips_the_release_of_an_ancestor_before_any_release_call(self):
        # The workflow's release step runs only when this says release, so a skipped run's release step
        # concludes "skipped" and prod's release discovery (prod_release.released) never takes it.
        code, sent, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": [self.NEWER]}])
        self.assertEqual((code, sent, out), (0, [{"action": "lane"}], "skip=true\n"))
        code, sent, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": [self.OLDER]}])
        self.assertEqual((code, out), (0, f"skip=false\nlane_digest={self.SELECTED}\n"))
        code, sent, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": ["a" * 40]}])
        self.assertEqual((code, out), (0, f"skip=false\nlane_digest={self.SELECTED}\n"))
        # Lane off: nothing is asked, nothing skipped.
        for lane in (None, "off"):
            code, sent, out = self.run_order([], lane=lane)
            self.assertEqual((code, sent, out), (0, [], "skip=false\n"))
        # An answer that cannot order fails the step: the release does not run.
        code, sent, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": []}])
        self.assertEqual((code, out), (1, ""))

    def test_the_order_step_skips_a_commit_behind_a_newer_lane_build(self):
        # Issue 2540: runs 49107451690 and 49113164513 reached the release step, whose paired_build refused
        # because keep-built held a descendant's lane build, and ended red. That commit can never pair, and the
        # descendant's own run releases staging past it, so the order step skips it (a skipped release step is
        # not read as a release by prod_release.released; a release step that exited 0 would be).
        newer = "f" * 40
        code, sent, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": [self.OLDER]}],
                                         stranded=newer, refused=True)
        self.assertEqual((code, out), (0, "skip=true\n"))
        # A refusal with no newer lane build to release past it fails the step.
        code, sent, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": [self.OLDER]}], refused=True)
        self.assertEqual((code, out), (1, ""))

    NEWER_LANE = "f" * 40

    def pairing_lane(self, state):
        """A lane module whose keep-built is `state["keep"]`: "pairs" (this commit's build) or "newer" (a descendant's)."""
        real = publish.lane_release()
        def paired_build(ecr, commit):
            if state["keep"] == "newer":
                raise real.Refusal(f"no lane build pairs with {commit}: keep-built holds a newer lane build")
            return self.SELECTED
        return types.SimpleNamespace(paired_build=paired_build, Refusal=real.Refusal,
                                     newer_lane_build=lambda ecr, commit: self.NEWER_LANE if state["keep"] == "newer" else None,
                                     snapshot=lambda ecr, stack: dict(self.BEFORE), select=lambda *a: {})

    def test_a_lane_build_recorded_between_the_order_and_the_release_does_not_fail_the_run(self):
        # Issue 2565: the order step found a pairing and said release; keep-built then moved to a descendant's
        # lane build. The release step paired again and refused, so the run was red though that descendant's
        # lane run releases staging past this commit. The order step now selects the pairing; the release uses it.
        state = {"keep": "pairs"}
        lane = self.pairing_lane(state)
        with patch.object(publish, "lane_repository", lambda stack: (lane, None)):
            code, _, out = self.run_order([{"status": "ok", "lambda_digest": None, "commits": [self.OLDER]}], real=True)
            self.assertEqual((code, out), (0, f"skip=false\nlane_digest={self.SELECTED}\n"))
            state["keep"] = "newer"
            with patch.dict(os.environ, {"PAIRED_LANE_DIGEST": out.splitlines()[1].split("=", 1)[1]}):
                events, error = self.run_publish([
                    {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]},
                    {"status": "deployed", "digest": self.DIGEST, "lambda_digest": self.SELECTED}], "on", real_select=True)
        self.assertIsNone(error)
        self.assertEqual(events[-1], ("invoke", self.release_payload()))

    def test_a_newer_lane_build_found_by_the_order_step_skips_only_when_its_run_releases(self):
        lane = self.pairing_lane({"keep": "newer"})
        results = lambda: [{"status": "ok", "lambda_digest": None, "commits": [self.OLDER]}]
        with patch.object(publish, "lane_repository", lambda stack: (lane, None)):
            with patch.object(publish, "lane_run_will_release", lambda c: c == self.NEWER_LANE):
                code, _, out = self.run_order(results(), real=True)
                self.assertEqual((code, out), (0, "skip=true\n"))
            # The descendant's lane run failed: nothing will release past this commit, so the run stays red.
            with patch.object(publish, "lane_run_will_release", lambda c: False):
                code, _, out = self.run_order(results(), real=True)
                self.assertEqual((code, out), (1, ""))

    def test_a_newer_lane_build_whose_run_failed_is_not_a_reason_to_skip(self):
        # The record can move keep-built and then fail its read-back: the lane run fails and starts no deploy.
        newer = "f" * 40
        lane = types.SimpleNamespace(newer_lane_build=lambda ecr, commit: newer)
        def stranded(runs):
            with patch.object(publish, "lane_repository", lambda stack: (lane, None)), \
                    patch.object(publish, "lane_run_will_release", lambda c: runs.get(c, False)):
                return publish.stranded_behind("a" * 40)
        self.assertEqual(stranded({newer: True}), newer)
        self.assertIsNone(stranded({newer: False}))

    def test_a_lane_run_releases_only_when_it_has_succeeded(self):
        def answer(runs):
            response = io.BytesIO(json.dumps({"workflow_runs": runs}).encode())
            response.__enter__ = lambda self: self
            response.__exit__ = lambda *a: None
            with patch.dict(os.environ, {"GITHUB_REPOSITORY": "o/r", "GITHUB_TOKEN": "t"}), \
                    patch("urllib.request.urlopen", lambda *a, **k: response):
                return publish.lane_run_will_release("f" * 40)
        good = {"status": "completed", "conclusion": "success", "head_branch": "main", "event": "push",
                "head_repository": {"full_name": "o/r"}}
        self.assertTrue(answer([good]))
        self.assertTrue(answer([dict(good, event="workflow_dispatch")]))
        # A run the deploy workflow's trigger ignores starts no release.
        for other in ({"head_branch": "topic"}, {"event": "pull_request"}, {"head_repository": {"full_name": "x/r"}}):
            self.assertFalse(answer([dict(good, **other)]), other)
        self.assertFalse(answer([dict(good, status="in_progress", conclusion=None)]))  # it can still fail after recording
        self.assertFalse(answer([dict(good, conclusion="failure")]))
        self.assertFalse(answer([]))
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "o/r"}, clear=False):
            os.environ.pop("GITHUB_TOKEN", None)
            self.assertFalse(publish.lane_run_will_release("f" * 40))

    def test_the_order_step_names_the_newer_lane_build(self):
        newer = "f" * 40
        results = [{"status": "ok", "lambda_digest": None, "commits": [self.OLDER]}]
        self.run_order(results, stranded=newer, refused=True)
        line = json.loads(self.order_printed.splitlines()[0])
        self.assertEqual(line, {"order": "skip", "commit": "a" * 40, "reason": "behind-a-newer-lane-build",
                                "newer_lane_build": newer})

    def test_a_lane_answer_with_no_running_commit_releases_nothing(self):
        # A running image with no commit tag cannot be ordered: the gate fails closed.
        events, error = self.run_publish([{"status": "ok", "lambda_digest": self.RUNNING, "commits": []}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(events, [("invoke", {"action": "lane"})])

    def git(self, codes):
        calls, codes = [], iter(codes)
        def run(args, **kwargs):
            calls.append(args[:4])
            return types.SimpleNamespace(returncode=next(codes), stdout="", stderr="")
        return calls, patch.object(publish.subprocess, "run", side_effect=run)

    def test_a_failed_fetch_is_not_called_a_missing_commit(self):
        calls, p = self.git([128, 128])  # not in the checkout's main, the fetch fails
        with p, self.assertRaises(RuntimeError) as raised:
            publish.commit_is_ancestor("a" * 40, "e" * 40)
        self.assertIn("could not fetch main", str(raised.exception))
        self.assertNotIn("does not contain", str(raised.exception))

    def test_a_running_commit_newer_than_the_checkout_is_fetched_before_ordering(self):
        calls, p = self.git([128, 0, 0, 0])  # not here, fetch, on main now, an ancestor
        with p:
            self.assertTrue(publish.commit_is_ancestor("a" * 40, "e" * 40))
        self.assertEqual(calls, [["git", "merge-base", "--is-ancestor", "e" * 40], ["git", "fetch", "--quiet", "origin"],
                                 ["git", "merge-base", "--is-ancestor", "e" * 40], ["git", "merge-base", "--is-ancestor", "a" * 40]])
        calls, p = self.git([0, 0])  # on the checkout's main: no fetch
        with p:
            self.assertTrue(publish.commit_is_ancestor("a" * 40, "e" * 40))
        self.assertEqual(len(calls), 2)

    def test_a_running_commit_from_another_branch_stops_the_release(self):
        # In the checkout (fetch-depth 0 brings every branch) but not on main, even after a fetch: refused,
        # never ordered as "not an ancestor".
        calls, p = self.git([1, 0, 1])
        with p, self.assertRaisesRegex(RuntimeError, "main does not contain"):
            publish.commit_is_ancestor("a" * 40, "e" * 40)
        self.assertEqual(calls[-1], ["git", "merge-base", "--is-ancestor", "e" * 40])

    def test_a_lane_answer_without_the_running_commits_releases_nothing(self):
        events, error = self.run_publish([{"status": "ok", "lambda_digest": self.RUNNING}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(events, [("invoke", {"action": "lane"})])

    def test_a_first_lane_release_selects_with_nothing_running(self):
        events, error = self.run_publish([
            {"status": "ok", "lambda_digest": None, "commits": [self.OLDER]},
            {"status": "deployed", "digest": self.DIGEST, "lambda_digest": self.SELECTED}], "on")
        self.assertIsNone(error)
        self.assertEqual(events[2], ("select", "stage", None, self.SELECTED))

    def test_a_lane_query_that_fails_releases_nothing(self):
        events, error = self.run_publish([{"status": "failed", "errorType": "ValueError", "step": "input"}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(events, [("invoke", {"action": "lane"})])

    def test_a_failed_release_puts_the_selection_back(self):
        events, error = self.run_publish([
            {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]},
            {"status": "failed", "errorType": "Refused", "step": "rollout", "code": "rollout-failed"},
            {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(events[-2:], [("invoke", {"action": "lane"}), ("restore", "stage", self.BEFORE)])

    def test_a_release_that_applied_despite_its_error_keeps_the_selection(self):
        # The call ended without a result each time, but the function had released: it runs the new lane image.
        events, error = self.run_publish(
            [{"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]}] + [publish.CommandFailed("aws", 255)] * 11
            + [{"status": "ok", "lambda_digest": self.SELECTED, "commits": ["a" * 40]}], "on")
        self.assertIsInstance(error, publish.CommandFailed)
        self.assertEqual(events[-1], ("invoke", {"action": "lane"}))
        self.assertNotIn("restore", [e[0] for e in events])

    def test_a_release_reporting_another_lane_image_puts_the_selection_back(self):
        events, error = self.run_publish([
            {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]},
            {"status": "deployed", "digest": self.DIGEST, "lambda_digest": self.RUNNING},
            {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(events[-1], ("restore", "stage", self.BEFORE))

    def test_when_nothing_says_what_runs_the_selection_is_left_and_the_release_error_raised(self):
        events, error = self.run_publish([
            {"status": "ok", "lambda_digest": self.RUNNING, "commits": [self.OLDER]},
            {"status": "failed", "step": "rollout"},
            {"status": "failed", "step": "lane"}], "on")
        self.assertIsInstance(error, RuntimeError)
        self.assertIn("release did not complete", str(error))
        self.assertNotIn("restore", [e[0] for e in events])

    def test_an_unknown_lane_setting_is_refused_before_anything_runs(self):
        events, error = self.run_publish([], "yes")
        self.assertIsInstance(error, ValueError)
        self.assertEqual(events, [])

    def test_the_lane_pairing_asks_for_the_build_that_pairs_with_this_commit_and_the_selection_takes_it(self):
        calls = []
        lane = publish.lane_release()
        with patch.dict(os.environ, {"LAMBDA_TILE_REPO": "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile"}), \
                patch.object(lane, "paired_build", lambda ecr, commit: calls.append(("paired", ecr.registry, commit)) or self.SELECTED), \
                patch.object(lane, "snapshot", lambda ecr, stack: calls.append(("snapshot", stack)) or dict(self.BEFORE)), \
                patch.object(lane, "select", lambda ecr, stack, new, running: calls.append((stack, new, running)) or {}):
            self.assertEqual(publish.pair_lane("a" * 40), self.SELECTED)
            self.assertEqual(publish.select_lane("stage", self.RUNNING, self.SELECTED), (self.SELECTED, self.BEFORE))
        self.assertEqual(calls, [("paired", "111122223333", "a" * 40), ("snapshot", "stage"),
                                 ("stage", self.SELECTED, self.RUNNING)])
        with patch.dict(os.environ, {"LAMBDA_TILE_REPO": "registry.example/other"}):
            with self.assertRaises(ValueError):
                publish.select_lane("stage", self.RUNNING, self.SELECTED)

    def test_a_lane_repository_error_keeps_its_aws_code(self):
        lane = publish.lane_release()
        out = io.StringIO()
        with patch.object(publish, "main", side_effect=lane.CommandFailed("AccessDeniedException")), \
                contextlib.redirect_stdout(out), self.assertRaises(SystemExit):
            publish.run([])
        self.assertEqual(json.loads(out.getvalue()), {"status": "failed", "errorType": "CommandFailed",
                                                      "code": "AccessDeniedException"})

    def test_the_staging_deploy_passes_the_lane_setting_and_follows_the_lane_build(self):
        workflow = (HERE.parent.parent / ".github/workflows/fleet-coordinator-deploy.yml").read_text()
        step = workflow.split("- name: Publish and release the staging coordinator", 1)[1].split("\n\n", 1)[0]
        self.assertIn("FLEET_LAMBDA_LANE: ${{ vars.FLEET_LAMBDA_LANE }}", step)
        self.assertIn("LAMBDA_TILE_REPO: ${{ secrets.LAMBDA_TILE_REPO }}", step)
        # publish.py runs fleet/lambda/release.py and reads the lane workflow's paths in the credentialed job.
        paths = re.findall(r"^      - '([^']+)'", workflow.split("\n  push:\n", 1)[1].split("\n  workflow_", 1)[0], re.M)
        for path in ("fleet/lambda/release.py", ".github/workflows/fleet-lambda-image.yml"):
            self.assertIn(path, paths)
        # A finished lane publish on main starts a staging release (invariant 1 orders it in publish.py).
        triggers = workflow.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertEqual(re.findall(r"^  (\w+):", triggers, re.M), ["push", "workflow_run", "workflow_dispatch"])
        trigger = triggers.split("\n  workflow_run:\n", 1)[1].split("\n  workflow_dispatch:", 1)[0]
        self.assertIn('workflows: ["Fleet Lambda lane image"]', trigger)
        self.assertIn("types: [completed]", trigger)
        self.assertIn("branches: [main]", trigger)
        for job in ("build", "deploy"):
            condition = workflow.split(f"\n  {job}:\n", 1)[1].split("\n    runs-on:", 1)[0]
            condition = " ".join(condition.split("if: >-", 1)[1].split())
            self.assertEqual(condition,
                             "github.repository == 'ejc3/fcvm' && github.ref == 'refs/heads/main' && "
                             "(github.event_name != 'workflow_run' || (vars.FLEET_LAMBDA_LANE == 'on' && "
                             "github.event.workflow_run.conclusion == 'success' && "
                             "contains(fromJSON('[\"push\",\"workflow_dispatch\"]'), github.event.workflow_run.event) && "
                             "github.event.workflow_run.head_branch == 'main' && "
                             "github.event.workflow_run.head_repository.full_name == github.repository))", job)
        # Invariant 2: a lane-started run never shares the push deploys' group.
        group = workflow.split("\nconcurrency:\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("group: ${{ github.event_name == 'workflow_run' && format('fleet-coordinator-stage-lane-{0}', "
                      "github.event.workflow_run.id) || 'fleet-coordinator-stage' }}", group)
        # Invariant 3: every release runs in the deploy job, one at a time in the smokes' queued group.
        deploy = workflow.split("\n  deploy:\n", 1)[1].split("\n  smoke:\n", 1)[0]
        self.assertIn("    concurrency:\n      group: fleet-viewer-smoke\n      cancel-in-progress: false\n", deploy)
        self.assertIn("      queue: max\n", deploy)
        self.assertIn("fetch-depth: 0", deploy)
        self.assertIn("run: python3 -B fleet/coord/publish.py", deploy)
        # The order step decides before any release call; the release step runs only when it says release,
        # so a skipped run's release step concludes "skipped" (prod_release.released ignores it).
        order = deploy.split("      - name: Order the release (an ancestor of what staging runs is skipped)\n", 1)[1]
        self.assertIn("        id: order\n", order.split("\n      - name:", 1)[0])
        self.assertIn("run: python3 -B fleet/coord/publish.py --order", order.split("\n      - name:", 1)[0])
        release = deploy.split("      - name: Publish and release the staging coordinator\n", 1)[1].split("\n      - name:", 1)[0]
        self.assertIn("        if: steps.order.outputs.skip == 'false'\n", release)
        self.assertLess(deploy.index("Order the release"), deploy.index("Publish and release the staging coordinator"))
        self.assertNotIn("outputs.status", workflow)
        self.assertNotIn("id: release", workflow)
        # A successful deploy is always smoked, and the smoke knows it follows this run's release.
        smoke_job = workflow.split("\n  smoke:\n", 1)[1]
        self.assertIn("    if: github.repository == 'ejc3/fcvm' && github.ref == 'refs/heads/main'\n", smoke_job)
        # The smoke follows this run's release only when the order step did not skip it.
        self.assertIn("    outputs:\n      skip: ${{ steps.order.outputs.skip }}\n", deploy)
        self.assertIn("      released: ${{ needs.deploy.outputs.skip == 'false' }}\n", smoke_job)
        # The served image reports its commit before it is published (invariant 4's other half).
        self.assertIn('http://127.0.0.1:24120/version)" = "{\\"commit\\":\\"$GITHUB_SHA\\"}"', workflow)
        # One place for the switch, which the job conditions and the step env read: the repository variable.
        protocol = (HERE.parent.parent / "fleet/PROTOCOL.md").read_text()
        self.assertEqual(len(protocol.split("- With the repository variable `FLEET_LAMBDA_LANE` set to `on`", 1)), 2)
        self.assertNotRegex(protocol, r"FLEET_LAMBDA_LANE[^\n]*\n?[^\n]*in `fleet-stage-deploy`")


class SmokeCommitTests(unittest.TestCase):
    """Invariant 4: a smoke says which commit it tested. The coordinator reports its build's commit at
    /version; the smoke compares it with its run's commit (GITHUB_SHA)."""

    RUN = "a" * 40

    def attribute(self, answer):
        with patch.object(smoke, "get", lambda url, headers=None: answer):
            return smoke.commit_attribution("https://api.example", {"h": "v"}, self.RUN)

    def test_the_run_commit_is_the_one_tested(self):
        self.assertEqual(self.attribute((200, {}, json.dumps({"commit": self.RUN}).encode())),
                         {"tested_commit": self.RUN, "run_commit": self.RUN, "same": True})

    def test_another_commit_is_named(self):
        other = "e" * 40
        self.assertEqual(self.attribute((200, {}, json.dumps({"commit": other}).encode())),
                         {"tested_commit": other, "run_commit": self.RUN, "same": False})

    def test_a_coordinator_that_cannot_say_is_reported_as_unknown(self):
        for answer in ((404, {}, b""), (200, {}, b"not json"), (200, {}, b'{"commit": null}'),
                       (200, {}, b'{"commit": "https://example.invalid"}')):
            with self.subTest(answer=answer):
                self.assertEqual(self.attribute(answer), {"tested_commit": None, "run_commit": self.RUN, "same": False})

    def test_a_version_request_that_fails_in_transport_is_an_unknown_commit(self):
        import http.client, socket, urllib.error
        for error in (TimeoutError("timed out"), socket.timeout("timed out"), ConnectionResetError(),
                      urllib.error.URLError("unreachable"), http.client.RemoteDisconnected("closed")):
            with self.subTest(error=type(error).__name__):
                def get(url, headers=None):
                    raise error
                with patch.object(smoke, "get", get):
                    self.assertEqual(smoke.commit_attribution("https://api.example", {}, self.RUN),
                                     {"tested_commit": None, "run_commit": self.RUN, "same": False})

    def test_the_agents_mode_prints_the_agents_record_and_nothing_else(self):
        source = (HERE / "stage-smoke.py").read_text()
        body = source.split("\ndef main(", 1)[1]
        check = body.index('raise AssertionError("the agents-only endpoint did not refuse the CI token")')
        attribution = body.index("commit_attribution(api, headers")
        guard = body.rindex("if not agents:", check, attribution)
        self.assertLess(check, guard)
        self.assertLess(guard, attribution)

    def test_the_notice_is_for_a_smoke_that_follows_its_own_release(self):
        other = {"tested_commit": "e" * 40, "run_commit": self.RUN, "same": False}
        self.assertEqual(smoke.commit_lines(other, released=True),
                         [other, {"notice": "this smoke tests the commit in tested_commit, not the one its run released"}])
        # A web deploy, the release gate, the schedule or a dispatch released no coordinator: no notice.
        self.assertEqual(smoke.commit_lines(other, released=False), [other])
        same = {"tested_commit": self.RUN, "run_commit": self.RUN, "same": True}
        self.assertEqual(smoke.commit_lines(same, released=True), [same])
        workflow = (HERE.parent.parent / ".github/workflows/fleet-viewer-smoke.yml").read_text()
        self.assertIn("      released:\n        type: boolean\n        default: false\n", workflow)
        self.assertEqual(workflow.count("SMOKE_RELEASED: ${{ inputs.released }}"), 2)

    def test_the_smoke_prints_it_after_the_access_check(self):
        source = (HERE / "stage-smoke.py").read_text()
        body = source.split("\ndef main(", 1)[1]
        self.assertLess(body.index('step("agents-only endpoint check")'), body.index("commit_attribution(api, headers"))
        self.assertLess(body.index("commit_attribution(api, headers"), body.index('step("/live connect")'))


class ResolveRetransmitTests(unittest.TestCase):
    """resolve() retransmits one query within its deadline, as a stub resolver does."""

    def serve(self, drop):
        """A UDP DNS stub on loopback that ignores the first `drop` datagrams (all of them when
        None) and answers the rest with 192.0.2.7; returns (address, received list)."""
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind(("127.0.0.1", 0))
        sock.settimeout(0.2)
        received, stop = [], threading.Event()

        def loop():
            while not stop.is_set():
                try:
                    query, peer = sock.recvfrom(4096)
                except socket.timeout:
                    continue
                received.append(query)
                if drop is None or len(received) <= drop:
                    continue
                question = query[12:len(query) - 11]
                reply = query[:2] + b"\x81\x80\x00\x01\x00\x01\x00\x00\x00\x00" + question
                kind = struct.unpack(">H", question[-4:-2])[0]
                rdata = bytes([192, 0, 2, 7]) if kind == 1 else socket.inet_pton(socket.AF_INET6, "2001:db8::7")
                reply += b"\xc0\x0c" + struct.pack(">HHIH", kind, 1, 60, len(rdata)) + rdata
                sock.sendto(reply, peer)

        thread = threading.Thread(target=loop)
        thread.start()

        def close():
            stop.set()
            thread.join()
            sock.close()

        self.addCleanup(close)
        return "127.0.0.1:%d" % sock.getsockname()[1], received

    def test_a_lost_first_datagram_is_retransmitted_and_answered(self):
        resolver, received = self.serve(drop=1)
        found, sends = smoke.resolve(resolver, "tile.example", 1, 2.0)
        self.assertEqual([str(a) for a in found], ["192.0.2.7"])
        self.assertEqual(sends, 2)
        self.assertEqual(len(set(received)), 1, "a retransmit repeats the same query and id")

    def test_a_resolver_that_never_answers_fails_inside_the_deadline_and_says_which(self):
        resolver, received = self.serve(drop=None)
        start = time.monotonic()
        with self.assertRaises(TimeoutError) as caught:
            smoke.resolve(resolver, "tile.example", 28, 1.2)
        self.assertLess(time.monotonic() - start, 1.2 + 0.5)
        message = str(caught.exception)
        for part in (resolver, "AAAA", "%d datagrams" % len(received)):
            self.assertIn(part, message)
        self.assertNotIn("tile.example", message)

    def test_the_failure_names_the_tile_key_and_the_success_reports_sends(self):
        resolver, _ = self.serve(drop=None)
        tile = dict(frame_url="wss://a.fcvm.dev/frames", frame_url_v4="wss://b.fcvm.dev:20200/frames")
        out = io.StringIO()
        with patch.object(smoke, "PUBLIC_RESOLVERS", (resolver,)), patch.object(smoke, "RESOLVE_WITHIN", 0.6), \
                patch.object(smoke, "attribute_lookup", lambda host, qtype: None), contextlib.redirect_stdout(out):
            with self.assertRaises(TimeoutError):
                smoke.prove_resolves(tile)
        self.assertEqual(json.loads(out.getvalue())["record"], "frame_url")
        resolver, _ = self.serve(drop=1)
        with patch.object(smoke, "PUBLIC_RESOLVERS", (resolver,)):
            slowest, sends = smoke.prove_resolves(tile)
        self.assertEqual(sends, 2)

    def test_the_failure_line_names_the_resolver_record_and_datagrams(self):
        # 2026-11-19: the scheduled smoke printed {"errorType": "TimeoutError", "error": null}.
        resolver, received = self.serve(drop=None)
        tile = dict(frame_url="wss://a.fcvm.dev/frames", frame_url_v4="wss://b.fcvm.dev:20200/frames")
        out = io.StringIO()
        with patch.object(smoke, "PUBLIC_RESOLVERS", (resolver,)), patch.object(smoke, "RESOLVE_WITHIN", 0.6), \
                patch.object(smoke, "attribute_lookup", lambda host, qtype: [12]), \
                contextlib.redirect_stdout(out), self.assertRaises(TimeoutError) as caught:
            smoke.prove_resolves(tile)
        self.assertIsNotNone(smoke.describe(caught.exception), "the failure line would print no error text")
        lines = [json.loads(line) for line in out.getvalue().splitlines()]
        self.assertEqual(lines, [{"resolve": "no answer", "record": "frame_url", "type": "AAAA",
                                  "resolver": resolver, "sends": len(received), "within_s": 0.6,
                                  "nameserversMs": [12]}])
        self.assertNotIn("fcvm.dev", out.getvalue() + str(caught.exception))


class ResolveFlowTests(unittest.TestCase):
    """A viewer path that stops passing one UDP flow (ejc3/fcvm#2377): each retransmit goes
    from a socket of its own, so the lookup does not die with the flow."""

    def test_a_silent_flow_does_not_fail_the_lookup(self):
        # A resolver on loopback that never answers the first source port it hears from and
        # answers any other: what the GitHub-hosted runners showed, a flow whose datagrams
        # were all lost while a new flow to the same resolver was answered.
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind(("127.0.0.1", 0))
        sock.settimeout(0.2)
        ports, stop = [], threading.Event()

        def loop():
            while not stop.is_set():
                try:
                    query, peer = sock.recvfrom(4096)
                except socket.timeout:
                    continue
                ports.append(peer[1])
                if peer[1] == ports[0]:
                    continue
                question = query[12:len(query) - 11]
                reply = query[:2] + b"\x81\x80\x00\x01\x00\x01\x00\x00\x00\x00" + question
                reply += b"\xc0\x0c" + struct.pack(">HHIH", 1, 1, 60, 4) + bytes([192, 0, 2, 9])
                sock.sendto(reply, peer)

        thread = threading.Thread(target=loop)
        thread.start()
        self.addCleanup(lambda: (stop.set(), thread.join(), sock.close()))
        found, sends = smoke.resolve("127.0.0.1:%d" % sock.getsockname()[1], "tile.example", 1, 2.0)
        self.assertEqual([str(a) for a in found], ["192.0.2.9"])
        self.assertGreaterEqual(sends, 2)
        self.assertEqual(len(set(ports)), len(ports), "each send leaves from a port of its own")

    def test_a_descriptor_past_1023_still_waits(self):
        # select() refuses a descriptor numbered 1024 or more; the probes run one lookup per
        # tile in threads that each also hold a TLS socket.
        import resource
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        want = 1100 if hard == resource.RLIM_INFINITY else min(hard, 1100)
        self.assertGreaterEqual(want, 1100, "this test needs 1100 descriptors")
        if soft < want:
            resource.setrlimit(resource.RLIMIT_NOFILE, (want, hard))
            self.addCleanup(resource.setrlimit, resource.RLIMIT_NOFILE, (soft, hard))
        held = []
        self.addCleanup(lambda: [os.close(fd) for fd in held])
        while not held or held[-1] < 1030:
            held.append(os.open(os.devnull, os.O_RDONLY))
        resolver, _ = ResolveRetransmitTests.serve(self, drop=0)
        found, _ = smoke.resolve(resolver, "tile.example", 1, 2.0)
        self.assertEqual([str(a) for a in found], ["192.0.2.7"])

    def test_a_send_that_fails_raises_its_error_at_once(self):
        real = socket.socket

        class Unreachable(real):
            def send(self, data):
                raise OSError(errno.ENETUNREACH, "Network is unreachable")

        start = time.monotonic()
        with patch.object(smoke.socket, "socket", Unreachable), self.assertRaises(OSError) as caught:
            smoke.resolve("127.0.0.1:53", "tile.example", 1, 2.0)
        self.assertEqual(caught.exception.errno, errno.ENETUNREACH)
        self.assertLess(time.monotonic() - start, 1.0)


class NameserverAttributionTests(unittest.TestCase):
    """A public resolver's timeout says how fast the zone's own nameservers answer the viewer."""

    def serve(self, answer):
        sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        sock.bind(("127.0.0.1", 0))
        sock.settimeout(0.2)
        stop = threading.Event()

        def loop():
            while not stop.is_set():
                try:
                    query, peer = sock.recvfrom(4096)
                except socket.timeout:
                    continue
                reply = answer(query)
                if reply is not None:
                    sock.sendto(reply, peer)

        thread = threading.Thread(target=loop)
        thread.start()
        self.addCleanup(lambda: (stop.set(), thread.join(), sock.close()))
        return sock.getsockname()[1]

    @staticmethod
    def reply(query, records):
        question = query[12:len(query) - 11]
        out = query[:2] + struct.pack(">HHHHH", 0x8580, 1, len(records), 0, 0) + question
        for kind, rdata in records:
            out += b"\xc0\x0c" + struct.pack(">HHIH", kind, 1, 60, len(rdata)) + rdata
        return out

    def test_the_timeout_line_carries_the_nameservers_answers_and_no_name(self):
        # One loopback server plays the public resolver (silent for the tile, answering the
        # zone's NS and the nameserver's A) and the zone's nameserver (answering the tile).
        def answer(query):
            name, i = smoke.read_name(query, 12)
            kind = struct.unpack(">H", query[i:i + 2])[0]
            if name == "tiles.example.test" and kind == 2:
                # Slower than the patched RESOLVE_WITHIN: the attribution has a bound of its own.
                time.sleep(0.7)
                target = b"\x03ns1\xc0\x0c"
                return self.reply(query, [(2, target)])
            if name == "ns1.tiles.example.test" and kind == 1:
                return self.reply(query, [(1, bytes([127, 0, 0, 1]))])
            if name.startswith("slot-1") and query[2] & 0x01 == 0:
                rdata = bytes([192, 0, 2, 3]) if kind == 1 else socket.inet_pton(socket.AF_INET6, "2001:db8::3")
                return self.reply(query, [(kind, rdata)])
            return None
        port = self.serve(answer)
        tile = {"frame_url": "wss://slot-1-abcdefgh.tiles.example.test/frames",
                "frame_url_v4": "wss://slot-1-abcdefgh-v4.tiles.example.test/frames"}
        out = io.StringIO()
        with patch.object(smoke, "DNS_PORT", port), patch.object(smoke, "PUBLIC_RESOLVERS", ("127.0.0.1",)), \
                patch.object(smoke, "RESOLVE_WITHIN", 0.6), patch.object(smoke, "frame_host",
                                                                         lambda url: url[6:].split("/")[0]), \
                contextlib.redirect_stdout(out), self.assertRaises(TimeoutError):
            smoke.prove_resolves(tile)
        line = json.loads(out.getvalue())
        self.assertEqual(line["resolver"], "127.0.0.1")
        self.assertEqual(len(line["nameserversMs"]), 1)
        self.assertIsInstance(line["nameserversMs"][0], int)
        self.assertNotIn("example.test", out.getvalue())

    def test_a_short_reply_to_the_ns_query_leaves_the_timeout_line(self):
        # A reply of 6 bytes with the query's id: struct.unpack on it used to escape the
        # attribution and replace the fixed-text timeout with an exception of its own.
        port = self.serve(lambda query: query[:6] if query[-15:-13] == b"\x00\x02" else None)
        tile = {"frame_url": "wss://slot-1-abcdefgh.tiles.example.test/frames",
                "frame_url_v4": "wss://slot-1-abcdefgh-v4.tiles.example.test/frames"}
        out = io.StringIO()
        with patch.object(smoke, "DNS_PORT", port), patch.object(smoke, "PUBLIC_RESOLVERS", ("127.0.0.1",)), \
                patch.object(smoke, "RESOLVE_WITHIN", 0.6), patch.object(smoke, "frame_host",
                                                                         lambda url: url[6:].split("/")[0]), \
                contextlib.redirect_stdout(out), self.assertRaises(TimeoutError) as caught:
            smoke.prove_resolves(tile)
        self.assertIsNotNone(smoke.describe(caught.exception))
        self.assertIsNone(json.loads(out.getvalue())["nameserversMs"])

    def test_a_compressed_name_is_read_and_a_pointer_loop_is_refused(self):
        m = b"\x00" * 12 + b"\x05tiles\x07example\x00" + b"\x03ns1\xc0\x0c"
        self.assertEqual(smoke.read_name(m, 27), ("ns1.tiles.example", 33))
        with self.assertRaises(ValueError):
            smoke.read_name(b"\x00" * 12 + b"\xc0\x0c", 12)


class RendersNamesTests(unittest.TestCase):
    """#2193 from the viewer's side: a renders host whose report says `serving: false` has no
    published frame names (stage-smoke.py RendersNames). The states are built as
    fleet/core/src/view.rs makes them; the zone and its nameserver are one loopback server."""

    OLD, NEW = "renders-h1-aaaa2222", "renders-h1-bbbb3333"

    def state(self, label=None, serving=True):
        report = {} if serving is None else {"serving": serving}
        view = {"host": "i-0example0renders", "pages": [{"id": "example.com"}], "report": report, "report_at": 1700}
        if label:
            view.update(frame_url=f"wss://{label}.{smoke.ZONE}/frames",
                        frame_url_v4=f"wss://{label}-v4.{smoke.ZONE}/frames")
        return {"renders": view}

    def judge(self, states, records=(), hello=None, rcode=3, within=0.0):
        """The verdict line and the failures of a run that read `states`. `records` are the labels
        the zone still answers; every other name gets `rcode`."""
        def answer(query):
            name, i = smoke.read_name(query, 12)
            kind = struct.unpack(">H", query[i:i + 2])[0]
            reply = NameserverAttributionTests.reply
            if kind == 2:
                return reply(query, [(2, b"\x03ns1\xc0\x0c")])
            if name.startswith("ns1."):
                return reply(query, [(1, bytes([127, 0, 0, 1]))])
            label = name.split(".")[0]
            if label.removesuffix("-v4") in records:
                return reply(query, [(kind, bytes(4 if kind == 1 else 16))])
            out = bytearray(reply(query, []))
            out[3] |= rcode
            return bytes(out)
        port = NameserverAttributionTests.serve(self, answer)
        sockets = []
        class Frames:
            def __init__(self, url, opener=None):
                sockets.append(url)
            def send(self, message): pass
            def message(self, deadline): return 1, json.dumps(hello).encode()
            def close(self): pass
        names, out = smoke.RendersNames(), io.StringIO()
        for s in states:
            names.see(s)
        with patch.object(smoke, "DNS_PORT", port), patch.object(smoke, "PUBLIC_RESOLVERS", ("127.0.0.1",)), \
                patch.object(smoke, "WITHDRAWN_WITHIN", within), patch.object(smoke, "CONNECT_SECONDS", 0), \
                patch.object(smoke, "REPORTED_WITHIN", 0), patch.object(smoke, "Socket", Frames), \
                contextlib.redirect_stdout(out):
            failed = names.report(names.prove(lambda: states[-1], "v4", "v1.9.v-1.mac", []), "v4")
        self.assertNotIn(smoke.ZONE, out.getvalue())
        self.assertNotIn("i-0example", out.getvalue())
        return failed, json.loads(out.getvalue()), sockets

    def test_a_host_not_serving_that_still_has_frame_names_fails(self):
        for field in ("frame_url", "frame_url_v4"):
            bad = self.state(self.OLD, serving=False)
            del bad["renders"][field]
            left = "frame_url_v4" if field == "frame_url" else "frame_url"
            # Broken in one snapshot of the run, and right in the next: still a failure.
            for states in ([bad], [self.state(self.OLD), bad, self.state(serving=False)]):
                with self.subTest(left=left, states=len(states)):
                    failed, line, _ = self.judge(states)
                    self.assertEqual((failed, line["ok"], line["result"]), (1, False, "failed"))
                    self.assertEqual(line["error"], "the coordinator publishes frame names of a renders host that is not serving")
                    self.assertEqual(line["seen"], {"reportAt": 1700, "fields": [left]})

    def test_a_run_that_never_sees_a_host_not_serving_is_not_observed_and_no_pass(self):
        for states in ([{}], [self.state(self.OLD)], [self.state(self.OLD, serving=None)]):
            with self.subTest(states=states):
                failed, line, _ = self.judge(states)
                self.assertEqual((failed, line["result"], line["notServingSnapshots"]), (0, "not observed", 0))
                self.assertNotIn("ok", line)

    def test_withdrawn_names_must_leave_the_zone(self):
        states = [self.state(self.OLD), self.state(serving=False)]
        failed, line, _ = self.judge(states)
        self.assertEqual((failed, line["withdrawnNames"], line["servedAgain"]), (0, "passed", "not observed"))
        failed, line, _ = self.judge(states, records=(self.OLD,))
        self.assertEqual((failed, line["error"]), (1, "a withdrawn frame name still resolves at the zone's own nameserver"))
        # SERVFAIL says nothing of the name: no pass.
        failed, line, _ = self.judge(states, rcode=2)
        self.assertEqual((failed, line["error"]),
                         (1, "a nameserver of the zone did not say whether a withdrawn frame name is gone"))
        # The run began with the host not serving: there were no names to follow.
        failed, line, _ = self.judge([self.state(serving=False)])
        self.assertEqual((failed, line["withdrawnNames"]), (0, "not observed"))

    def test_a_host_that_serves_again_has_new_names_and_a_socket_that_says_hello(self):
        states = [self.state(self.OLD), self.state(serving=False), self.state(self.NEW)]
        failed, line, sockets = self.judge(states, records=(self.NEW,), hello={"type": "hello"})
        self.assertEqual((failed, line["withdrawnNames"], line["servedAgain"]), (0, "passed", "passed"))
        self.assertEqual(sockets, [states[-1]["renders"]["frame_url_v4"]])
        for records, hello, error in (
                ((), {"type": "hello"}, "a new frame name does not resolve at the zone's own nameserver"),
                ((self.NEW,), {"type": "render"}, "the frame socket's first message is not its hello")):
            failed, line, _ = self.judge(states, records=records, hello=hello)
            self.assertEqual((failed, line["error"]), (1, error))
        failed, line, _ = self.judge([self.state(self.OLD), self.state(serving=False), self.state(self.OLD)])
        self.assertEqual((failed, line["error"]), (1, "a renders host that serves again reuses a withdrawn frame name"))

    def test_a_host_that_stops_again_while_it_is_checked_is_not_a_failure(self):
        names = smoke.RendersNames()
        for s in (self.state(self.OLD), self.state(serving=False), self.state(self.NEW)):
            names.see(s)
        states = [self.state(self.NEW), self.state(serving=False)]
        def failed(*a):
            raise AssertionError("a new frame name does not resolve at the zone's own nameserver")
        probe = smoke.Probe("pages", "renders", "v4")
        with patch.object(names, "_served_again", failed):
            self.assertFalse(names.prove_served_again(probe, lambda: states.pop(0), "v4", None, []))

    def test_a_break_while_the_names_are_checked_or_after_the_verdict_fails(self):
        bad = self.state(self.OLD, serving=False)
        error = "the coordinator publishes frame names of a renders host that is not serving"
        def run(during, after):
            names, out = smoke.RendersNames(), io.StringIO()
            names.see(self.state(serving=False))
            with patch.object(names, "prove_withdrawn", lambda probe: during and names.see(bad)):
                probe = names.prove(lambda: {}, "v4", None, [])
            if after:
                names.see(bad)
            with contextlib.redirect_stdout(out):
                failed = names.report(probe, "v4")
            return probe.ok, failed, json.loads(out.getvalue())
        self.assertEqual(run(False, False)[:2], (True, 0))
        ok, failed, line = run(True, False)
        self.assertEqual((ok, failed, line.get("error")), (False, 1, error))
        ok, failed, line = run(False, True)
        self.assertEqual((ok, failed, line["result"], line.get("error")), (True, 1, "failed", error))

    def test_a_host_gone_or_renamed_while_it_is_checked_is_not_a_failure(self):
        """Neither says `serving: false`: a reclaimed host leaves the snapshot, and a frame
        process that restarts between two snapshots only gets a new label."""
        checked = self.state(self.NEW)
        other = self.state(self.NEW)
        other["renders"]["host"] = "i-0example1renders"
        def judge(*later):
            states = [checked, *later]
            names = smoke.RendersNames()
            names.see(self.state(serving=False))
            def failed(*a):
                raise AssertionError("a new frame name does not resolve at the zone's own nameserver")
            with patch.object(names, "_served_again", failed), patch.object(smoke, "REPORTED_WITHIN", 0):
                return names.prove_served_again(smoke.Probe("pages", "x", "v4"),
                                                lambda: states.pop(0) if len(states) > 1 else states[0], "v4", None, [])
        gone = {"renders": None, "fleet": {}}
        for later in (gone, other, self.state("renders-h1-cccc4444")):
            with self.subTest(later=later):
                self.assertFalse(judge(later))
        # The same host under the same names, and /live connecting again, excuse nothing.
        for later in (checked, {}):
            with self.subTest(later=later), self.assertRaises(AssertionError):
                judge(later)

    def test_a_stop_that_is_over_does_not_excuse_the_names_that_were_checked(self):
        """The host stopped and served again while the snapshot was read: the names checked are
        the ones it still has."""
        names = smoke.RendersNames()
        for s in (self.state(serving=False), self.state(self.OLD)):
            names.see(s)
        def read():
            names.see(self.state(serving=False))
            names.see(self.state(self.NEW))
            return self.state(self.NEW)
        def failed(*a):
            raise AssertionError("a new frame name does not resolve at the zone's own nameserver")
        with patch.object(names, "_served_again", failed), patch.object(smoke, "REPORTED_WITHIN", 0), \
                self.assertRaises(AssertionError):
            names.prove_served_again(smoke.Probe("pages", "x", "v4"), read, "v4", None, [])

    def test_a_host_that_stops_after_the_check_is_said_to_be_so(self):
        names, out = smoke.RendersNames(), io.StringIO()
        names.see(self.state(self.OLD))
        verdict = names.prove(lambda: self.state(self.OLD), "v4", None, [])
        names.see(self.state(serving=False))
        with contextlib.redirect_stdout(out):
            self.assertEqual(names.report(verdict, "v4"), 0)
        line = json.loads(out.getvalue())
        self.assertEqual((line["result"], line["notServingSnapshots"]), ("not observed before the check", 1))
        self.assertNotIn("ok", line)

    def test_a_withdrawn_name_may_resolve_until_its_record_is_over(self):
        asked = []
        def answered(server, host, qtype):
            asked.append(host)
            return len(asked) == 1
        names = smoke.RendersNames()
        for s in (self.state(self.OLD), self.state(serving=False)):
            names.see(s)
        with patch.object(smoke, "zone_nameservers", lambda host: ["ns"]), patch.object(smoke, "name_answered", answered), \
                patch.object(smoke.time, "sleep", lambda s: None), patch.object(smoke, "WITHDRAWN_WITHIN", 120):
            names.prove_withdrawn(smoke.Probe("pages", "x", "v4"))
        self.assertEqual(asked, [asked[0], asked[0], asked[2]])
        self.assertNotEqual(asked[0], asked[2])

    def follow(self, during_dns=lambda names: None, during_socket=lambda names: None, bound=240):
        """The verdict of a run that saw OLD withdrawn, whose host withdraws more while a name is
        asked for or while its socket is checked, and the labels the nameserver was asked."""
        names, asked, clock = smoke.RendersNames(), [], [1000.0]
        self.clock = clock
        for s in (self.state(self.OLD), self.state(serving=False)):
            names.see(s)
        def answered(server, host, qtype):
            asked.append(host.split(".")[0].removesuffix("-v4"))
            clock[0] += 10
            if len(asked) > 100:
                self.fail("the check has no bound")
            during_dns(names)
            return False
        def served(*a):
            during_socket(names)
            return True
        with patch.object(smoke, "zone_nameservers", lambda host: ["ns"]), patch.object(smoke, "name_answered", answered), \
                patch.object(smoke.time, "monotonic", lambda: clock[0]), patch.object(smoke.time, "sleep", lambda s: None), \
                patch.object(smoke, "WITHDRAWALS_WITHIN", bound, create=True), patch.object(names, "prove_served_again", served):
            return names.prove(lambda: {}, "v4", None, []), asked

    def test_names_withdrawn_while_the_check_runs_are_checked_before_a_pass(self):
        def again(names):
            if len(names.withdrawn) == 1:
                names.see(self.state(self.NEW))
                names.see(self.state(serving=False))
        for during in ("during_dns", "during_socket"):
            with self.subTest(during=during):
                probe, asked = self.follow(**{during: again})
                self.assertEqual((probe.ok, probe.detail["withdrawnNames"]), (True, "passed"))
                self.assertEqual(asked, [self.OLD, self.OLD, self.NEW, self.NEW])

    def test_a_slow_socket_check_leaves_time_for_the_name_withdrawn_during_it(self):
        def slow(names):
            self.clock[0] += 300
            names.see(self.state(self.NEW))
            names.see(self.state(serving=False))
        probe, asked = self.follow(during_socket=slow)
        self.assertEqual((probe.ok, probe.error), (True, None))
        self.assertEqual(asked, [self.OLD, self.OLD, self.NEW, self.NEW])

    def test_a_name_withdrawn_after_the_verdict_is_counted_as_unchecked(self):
        for later, unchecked in ((False, 0), (True, 1)):
            names, out = smoke.RendersNames(), io.StringIO()
            names.see(self.state(serving=False))
            verdict = names.prove(lambda: {}, "v4", None, [])
            if later:
                names.see(self.state(self.OLD))
                names.see(self.state(serving=False))
            with contextlib.redirect_stdout(out):
                self.assertEqual(names.report(verdict, "v4"), 0)
            line = json.loads(out.getvalue())
            self.assertEqual((line["result"], line["withdrawalsUnchecked"]), ("passed", unchecked))

    def test_a_host_that_goes_on_withdrawing_names_ends_the_check_without_a_pass(self):
        def flap(names):
            names.see(self.state(f"renders-h1-n{len(names.withdrawn)}"))
            names.see(self.state(serving=False))
        probe, asked = self.follow(during_dns=flap)
        self.assertFalse(probe.ok)
        self.assertEqual(probe.line()["error"], "the renders host kept withdrawing frame names: not all of them were checked")
        self.assertEqual(probe.seen["checked"], len(asked) // 2)
        self.assertGreater(probe.seen["unchecked"], 0)

    def test_only_a_pages_run_reads_it_and_reads_every_snapshot(self):
        bad = self.state(self.OLD, serving=False)
        def watched(modes):
            queue = [{"type": "hello", "viewer": "v-1"}, {"type": "admission", "capacity": 5},
                     {"type": "snapshot", "state": bad}, {"type": "snapshot", "state": self.state(self.OLD)}]
            class Live:
                def __init__(self, *a, **k): pass
                def send(self, m): pass
                def message(self, deadline):
                    if not queue:
                        raise TimeoutError()
                    return 1, json.dumps(queue.pop(0)).encode()
                def close(self): pass
            def path(family, modes, takeover, resolvers, until, *a):
                until(lambda s: not queue)
                return 0
            out = io.StringIO()
            with patch.object(smoke, "live_target", lambda t: (None, "ws://127.0.0.1:1/live", {})), \
                    patch.object(smoke, "Socket", Live), patch.object(smoke, "prove_viewer", lambda *a: None), \
                    patch.object(smoke, "viewer_path", path), contextlib.redirect_stdout(out):
                failed = smoke.main(family="v4", modes=modes, relaunch=False)
            lines = [json.loads(line) for line in out.getvalue().splitlines()]
            return failed, [line["tile"] for line in lines if line.get("check") == "frame names while not serving"]
        self.assertEqual(watched(("pages",)), (1, ["renders frame names"]))
        self.assertEqual(watched(("wall",)), (0, []))

    def test_a_break_after_the_viewer_path_is_in_the_verdict(self):
        """`main` goes on reading /live after the verdict's own checks (here the broadcast's), and
        prints the verdict when one of the later steps raises too."""
        def raises(*a):
            raise RuntimeError("a later step")
        for broadcast, raised in ((lambda *a: None, False), (raises, True)):
            with self.subTest(raised=raised):
                failed, line = self.main_with_a_late_break(broadcast)
                self.assertEqual((failed, line["check"], line["result"]),
                                 ("a later step" if raised else 1, "frame names while not serving", "failed"))

    def main_with_a_late_break(self, broadcast):
        """What `main` returned or raised, and the last line it printed."""
        queue = [{"type": "hello", "viewer": "v-1"}, {"type": "admission", "capacity": 5},
                 {"type": "snapshot", "state": self.state(serving=False)}]
        class Live:
            def __init__(self, *a, **k): pass
            def send(self, m):
                if m.get("type") == "playback":
                    queue.extend(late)
            def message(self, deadline):
                if not queue:
                    raise TimeoutError()
                return 1, json.dumps(queue.pop(0)).encode()
            def close(self): pass
        late = [{"type": "snapshot", "state": self.state(self.OLD, serving=False)},
                {"type": "admission", "capacity": 5, "broadcast": {"value": "https://video.example.test/x"}}]
        def path(family, modes, takeover, resolvers, until, *a):
            until(lambda s: not queue)
            return 0
        out = io.StringIO()
        with patch.object(smoke, "live_target", lambda t: (None, "ws://127.0.0.1:1/live", {})), \
                patch.object(smoke, "Socket", Live), patch.object(smoke, "prove_viewer", lambda *a: None), \
                patch.object(smoke, "viewer_path", path), patch.object(smoke, "prove_broadcast", broadcast), \
                contextlib.redirect_stdout(out):
            try:
                failed = smoke.main(family="v4", modes=("pages",), relaunch=False, broadcast=True)
            except RuntimeError as error:
                failed = str(error)
        line = json.loads(out.getvalue().splitlines()[-1])
        return failed, line


class SettleBoundTests(unittest.TestCase):
    """How long the viewer path waits for every mode's tiles to run. Generation 21 (2026-11-18)
    never registered an agent, so its tiles never came and each family waited the whole 600 s;
    the release gate passes a shorter bound."""

    def wait_bound(self, **kw):
        clock, bounds = [1000.0], []

        def until(predicate, by=None):
            bounds.append(by)
            return {}
        with patch.object(smoke.time, "monotonic", lambda: clock[0]), contextlib.redirect_stdout(io.StringIO()):
            smoke.viewer_path("v4", ("wall",), False, [], until, None, lambda: ({}, {}, "v-1"), **kw)
        return bounds[0] - clock[0]

    def test_the_wait_for_tiles_is_bounded_by_the_settle_seconds(self):
        self.assertEqual(self.wait_bound(), 600)
        self.assertEqual(self.wait_bound(settle_seconds=300), 300)

    def test_the_settle_seconds_argument_reaches_the_viewer_path(self):
        self.assertEqual(smoke.arguments(["--modes", "wall"])["settle_seconds"], 600)
        self.assertEqual(smoke.arguments(["--modes", "wall", "--settle-seconds", "300"])["settle_seconds"], 300)
        for bad in ("0", "-5", "601", "soon"):
            with self.subTest(bad=bad), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                smoke.arguments(["--modes", "wall", "--settle-seconds", bad])
        seen = {}
        with patch.object(smoke, "main", lambda **kw: seen.update(kw) or 0):
            smoke.run(["--modes", "wall", "--settle-seconds", "300"])
        self.assertEqual(seen["settle_seconds"], 300)


class WorkflowTests(unittest.TestCase):
    def test_changes_to_the_actual_cli_files_trigger_a_release(self):
        workflow = (HERE.parent.parent / ".github/workflows/fleet-coordinator-deploy.yml").read_text()
        import re
        patterns = re.findall(r"^      - '([^']+)'", workflow, re.M)
        for path in ("src/cli/mod.rs", "src/cli/args.rs"):
            self.assertTrue(any(fnmatch.fnmatchcase(path, pattern) for pattern in patterns), path)

    def test_the_coordinator_release_and_the_smokes_never_overlap(self):
        # A web deploy's IPv6 smoke read /live while a coordinator deploy replaced the one
        # coordinator task, and got "WebSocket upgrade refused".
        # The job that replaces the task takes the group every smoke job holds.
        import re
        workflows = HERE.parent.parent / ".github/workflows"
        viewer = (workflows / "fleet-viewer-smoke.yml").read_text()
        # queue: max on every job in the group: with GitHub's default of one pending job, a
        # smoke that queues behind a pending release cancels the release.
        block = (r"(?m)^    concurrency:\n      group: (.+)\n      cancel-in-progress: false\n"
                 r"(?:      #.*\n)*      queue: max$")
        groups = re.findall(block, viewer)
        # The release check's calling job holds the group for both viewers (fleet/ami/test_release_gate.py).
        held = "${{ inputs.group_held && format('fleet-viewer-smoke-{0}', github.run_id) || 'fleet-viewer-smoke' }}"
        self.assertEqual(groups, [held] * 2, "the IPv4 and IPv6 smoke jobs share one queued group")
        deploy = (workflows / "fleet-coordinator-deploy.yml").read_text()
        job = deploy.split("\n  deploy:\n", 1)[1].split("\n  smoke:\n", 1)[0]
        self.assertIn("python3 -B fleet/coord/publish.py", job, "this is the job that replaces the task")
        self.assertEqual(re.findall(block, job), ["fleet-viewer-smoke"])


def ts(seconds):
    """A GitHub timestamp `seconds` after a fixed instant."""
    import datetime
    base = datetime.datetime(2026, 11, 19, tzinfo=datetime.timezone.utc)
    return (base + datetime.timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%SZ")


T0 = ts(0)


def at(seconds):
    return prod.when(ts(seconds))


class FakeGitHub:
    """Workflow runs and their jobs, as the REST API lists them."""

    def __init__(self):
        self.runs = {wf: [] for wf in prod.WORKFLOWS.values()}
        self.jobs = {}
        self.next = 100

    def run(self, workflow, sha, jobs, updated=10_000, status="completed"):
        self.next += 1
        self.runs[workflow].insert(0, {"id": self.next, "head_sha": sha, "head_branch": "main", "event": "push",
            "status": status, "updated_at": ts(updated), "head_repository": {"full_name": "ejc3/fcvm"}})
        self.jobs[self.next] = jobs
        return self.next

    def api(self, path):
        if path.startswith("actions/workflows/"):
            return {"workflow_runs": self.runs[path.split("/")[2]]}
        return {"jobs": self.jobs[int(path.split("/")[2])]}


def release_job(name, step, start, end, conclusion="success", status="completed"):
    return {"name": name, "status": status, "conclusion": conclusion if status == "completed" else None,
            "steps": [{"name": step, "conclusion": conclusion if status == "completed" else None, "completed_at": ts(end)}],
            "started_at": ts(start), "completed_at": ts(end)}


def viewers(start, end, prefix="smoke / ", conclusion="success"):
    return [{"name": prefix + "IPv4-only viewer", "conclusion": conclusion, "started_at": ts(start), "completed_at": ts(start + 200)},
            {"name": prefix + "IPv6 viewer", "conclusion": conclusion, "started_at": ts(start + 210), "completed_at": ts(end)}]


class ProdDecideTests(unittest.TestCase):
    """The staging set prod takes: what staging runs, and a smoke that ran against exactly that."""

    C, W, D = "c" * 40, "e" * 40, "sha256:" + "d" * 64
    RECEIPT = {"generation": 12, "build_id": "factory:new"}

    def setUp(self):
        self.gh = FakeGitHub()
        coordinator = self.gh.run("fleet-coordinator-deploy.yml", self.C,
            [release_job("deploy", "Publish and release the staging coordinator", 900, 1000)] + viewers(1100, 1500))
        self.coordinator_run = coordinator
        self.gh.run("fleet-web-deploy.yml", self.W, [release_job("Deploy fcvm-fleet-stage", "Deploy", 1010, 1050)])
        self.candidate = {"status": "ok", "stage": {"digest": self.D, "commits": [self.C]},
                          "prod": {"digest": "sha256:" + "a" * 64, "commits": ["a" * 40]}, "release": None}
        self.status = {"status": "ok", "stage": self.RECEIPT, "verified": self.RECEIPT, "stage_verified": True,
                       "verified_at": int(at(500)), "prod": {"generation": 11, "build_id": "factory:old"},
                       "asleep": True, "reason": None}
        env = patch.dict(os.environ, {"GITHUB_REPOSITORY": "ejc3/fcvm", "GH_TOKEN": "t",
                                      "COORDINATOR_RELEASE": "fcvm-coordinator-release-prod",
                                      "IMAGE_RELEASE": "fcvm-fleet-ami-prod-release"})
        env.start()
        self.addCleanup(env.stop)
        self.calls = []
        # A second candidate read (decide re-reads it after its checks with the prod lane on) answers
        # self.second when set, so a test can tell the two reads apart.
        self.second = None
        def invoke(function, payload):
            self.calls.append(payload)
            if function == "fcvm-coordinator-release-prod":
                reads = sum(1 for c in self.calls if c == {"action": "candidate"})
                return copy.deepcopy(self.second if reads > 1 and self.second is not None else self.candidate)
            return copy.deepcopy(self.status)
        patches = [patch.object(prod, "api", self.gh.api), patch.object(prod.publish, "invoke", invoke)]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)

    def test_a_smoke_after_both_releases_and_the_verification_promotes_the_set(self):
        target, prior, changes, _ = prod.decide()
        self.assertEqual(target, {"coordinator": {"commit": self.C, "digest": self.D}, "web_commit": self.W,
                                  "generation": 12, "build_id": "factory:new", "smoke_run": self.coordinator_run})
        self.assertEqual(changes, {"image": True, "coordinator": True, "web": True})
        self.assertEqual(prior["coordinator"], {"commit": "a" * 40, "digest": "sha256:" + "a" * 64})
        self.assertEqual((prior["generation"], prior["worker_version"]), (11, None))

    def skips(self, why):
        with self.assertRaisesRegex(prod.Skip, why):
            prod.decide()

    def test_a_smoke_that_started_before_the_web_release_finished_does_not_count(self):
        self.gh.run("fleet-web-deploy.yml", "f" * 40, [release_job("Deploy fcvm-fleet-stage", "Deploy", 1050, 1200)])
        self.skips("no staging smoke")

    def test_a_smoke_whose_first_viewer_started_before_the_web_release_finished_does_not_count(self):
        # The IPv6 viewer runs first (fleet-viewer-smoke.yml): the smoke starts when it does, and
        # ends when the IPv4 viewer does.
        self.gh.jobs[self.coordinator_run][1:] = [
            {"name": "smoke / IPv6 viewer", "conclusion": "success", "started_at": ts(1100), "completed_at": ts(1300)},
            {"name": "smoke / IPv4-only viewer", "conclusion": "success", "started_at": ts(1310), "completed_at": ts(1500)}]
        self.assertEqual(prod.decide()[0]["smoke_run"], self.coordinator_run)
        self.gh.run("fleet-web-deploy.yml", "f" * 40, [release_job("Deploy fcvm-fleet-stage", "Deploy", 1050, 1200)])
        self.skips("no staging smoke")

    def test_a_smoke_before_the_generation_was_verified_does_not_count_unless_it_is_the_verifying_one(self):
        self.status["verified_at"] = int(at(1600))
        self.skips("no staging smoke")
        jobs = viewers(1300, 1550, prefix="Release check / Staging smoke / ") + [
            {"name": "Release check / Verify or roll back", "conclusion": "success", "started_at": ts(1560), "completed_at": ts(1620)}]
        gate = self.gh.run("fleet-release-gate.yml", "0" * 40, jobs)
        self.assertEqual(prod.decide()[0]["smoke_run"], gate)

    def test_a_failed_viewer_is_no_smoke(self):
        self.gh.jobs[self.coordinator_run][-1]["conclusion"] = "failure"
        self.skips("no staging smoke")

    def test_the_release_that_finished_last_is_staging_even_from_an_older_run(self):
        # An older run rerun after a newer one deployed: its deploy finished last, so staging serves it.
        older = self.gh.runs["fleet-web-deploy.yml"][-1]
        self.gh.run("fleet-web-deploy.yml", "f" * 40, [release_job("Deploy fcvm-fleet-stage", "Deploy", 1020, 1040)])
        self.assertEqual(prod.released("web")[0], self.W)
        self.gh.jobs[older["id"]] = [release_job("Deploy fcvm-fleet-stage", "Deploy", 1600, 1700, status="in_progress")]
        with self.assertRaisesRegex(prod.Skip, "in progress"):
            prod.released("web")

    def test_staging_running_an_unverified_generation_promotes_nothing(self):
        self.status["stage_verified"] = False
        self.skips("not verified")

    def test_a_release_in_progress_promotes_nothing(self):
        self.gh.run("fleet-coordinator-deploy.yml", "1" * 40,
            [release_job("deploy", "Publish and release the staging coordinator", 2000, 2100, status="in_progress")])
        self.skips("in progress")

    def test_a_release_skipped_for_an_ancestor_is_not_what_staging_runs(self):
        # The descendant deploys, then an ancestor's run finishes later: its order step skipped the release, so
        # its release step concludes "skipped" and staging still runs the descendant.
        job = release_job("deploy", "Publish and release the staging coordinator", 2000, 2100)
        job["steps"] = [{"name": "Order the release (an ancestor of what staging runs is skipped)", "conclusion": "success",
                         "completed_at": ts(2050)},
                        {"name": "Publish and release the staging coordinator", "conclusion": "skipped", "completed_at": ts(2050)}]
        self.gh.run("fleet-coordinator-deploy.yml", "1" * 40, [job])
        self.assertEqual(prod.released("coordinator")[0], self.C)
        self.assertEqual(prod.decide()[0]["coordinator"]["commit"], self.C)

    def test_a_failed_newer_release_falls_back_and_staging_pointer_must_agree(self):
        self.gh.run("fleet-coordinator-deploy.yml", "1" * 40,
            [release_job("deploy", "Publish and release the staging coordinator", 2000, 2100, conclusion="failure")])
        self.assertEqual(prod.decide()[0]["coordinator"]["commit"], self.C)
        self.candidate["stage"]["commits"] = ["1" * 40]
        self.skips("not its last successful staging release")

    STAGED, RUNNING = "sha256:" + "2" * 64, "sha256:" + "1" * 64

    def lane_on(self, selection=None, stage_runs=None, prod_runs=None):
        """The prod lane on. What each stack runs comes from the candidate (its running task's lane image);
        staging's selection (keep-stage-current) is only checked against it."""
        lane = publish.lane_release()
        selected = lane.Image(selection or self.STAGED, "{}", lane.MEDIA_TYPES[0])
        ecr = types.SimpleNamespace(tagged=lambda tag: selected if tag == "keep-stage-current" else None)
        for p in (patch.dict(os.environ, {"FLEET_LAMBDA_LANE_PROD": "on"}),
                  patch.object(prod.publish, "staging_lane", lambda: (lane, ecr))):
            p.start()
            self.addCleanup(p.stop)
        self.candidate["stage"]["lambda_digest"] = self.STAGED if stage_runs is None else stage_runs
        self.candidate["prod"]["lambda_digest"] = self.RUNNING if prod_runs is None else prod_runs or None

    def record(self, **extra):
        return {"coordinator": {"commit": self.C, "digest": self.D}, "web_commit": self.W,
                "worker_version": "0" * 8 + "-0000-0000-0000-" + "0" * 12, **self.RECEIPT, "smoke_run": 1,
                **extra, "previous": None}

    def test_with_the_prod_lane_on_the_set_carries_the_lane_image_staging_runs(self):
        self.lane_on()
        target, prior, changes, prior_lane = prod.decide()
        self.assertEqual(target["lambda_digest"], self.STAGED)
        self.assertNotIn("lambda_digest", prior)
        self.assertEqual(prior_lane, self.RUNNING)
        self.assertEqual(changes, {"image": True, "coordinator": True, "web": True, "lane": True})

    def test_a_record_without_a_lane_image_is_passed_back_unchanged(self):
        # The record's compare-and-swap takes prior as the record it replaces: it must be the stored entry, byte
        # for byte. (Prod runs no lane image, which is what an entry without lambda_digest names.)
        self.lane_on(prod_runs="")
        self.candidate["prod"].update({"digest": self.D, "commits": [self.C]})
        self.status["prod"] = dict(self.RECEIPT)
        self.candidate["release"] = self.record()
        target, prior, changes, prior_lane = prod.decide()
        self.assertEqual(prior, prod.entry(self.candidate["release"]))
        self.assertEqual(prior_lane, "")

    def test_before_prods_first_lane_image_nothing_says_null(self):
        self.lane_on(prod_runs="")
        target, prior, changes, prior_lane = prod.decide()
        self.assertEqual(target["lambda_digest"], self.STAGED)
        self.assertNotIn(None, (target.get("lambda_digest"), prior_lane))
        self.assertEqual(prior_lane, "")
        self.assertNotIn("lambda_digest", prior)

    def test_a_lane_selection_staging_does_not_run_is_not_promoted(self):
        # The tags stay moved after a cancelled deploy, a hand selection or an unknown running image: the set is
        # what staging runs, and a selection that differs from it is no set a smoke covered.
        self.lane_on(selection="sha256:" + "9" * 64)
        self.skips("not the lane image it runs")
        self.setUp()
        self.lane_on(stage_runs="")
        self.skips("staging runs no lane image")

    def test_prod_running_another_lane_image_than_its_record_names_is_outside_a_promotion(self):
        self.lane_on()
        self.candidate["prod"].update({"digest": self.D, "commits": [self.C]})
        self.status["prod"] = dict(self.RECEIPT)
        self.candidate["release"] = self.record(lambda_digest="sha256:" + "8" * 64)
        self.skips("its record names another lane image")

    def test_a_new_lane_image_alone_is_a_promotion(self):
        self.lane_on()
        self.candidate["prod"].update({"digest": self.D, "commits": [self.C]})
        self.status["prod"] = dict(self.RECEIPT)
        self.candidate["release"] = self.record(lambda_digest=self.RUNNING)
        target, prior, changes, prior_lane = prod.decide()
        self.assertEqual(changes, {"image": False, "coordinator": False, "web": False, "lane": True})
        self.assertEqual(prior, prod.entry(self.candidate["release"]))
        self.setUp()
        self.lane_on(prod_runs=self.STAGED)
        self.candidate["prod"].update({"digest": self.D, "commits": [self.C]})
        self.status["prod"] = dict(self.RECEIPT)
        self.candidate["release"] = self.record(lambda_digest=self.STAGED)
        self.skips("already runs")

    def test_the_lane_image_comes_from_the_read_after_the_checks(self):
        self.lane_on(selection="sha256:" + "6" * 64, stage_runs="sha256:" + "7" * 64)
        self.second = copy.deepcopy(self.candidate)
        self.second["stage"]["lambda_digest"] = "sha256:" + "6" * 64
        target, prior, changes, prior_lane = prod.decide()
        self.assertEqual(target["lambda_digest"], "sha256:" + "6" * 64)
        self.assertEqual(self.calls.count({"action": "candidate"}), 2)

    def test_staging_changing_between_the_two_reads_promotes_nothing(self):
        self.lane_on()
        self.second = copy.deepcopy(self.candidate)
        self.second["stage"]["digest"] = "sha256:" + "f" * 64
        self.skips("changed while the promotion was deciding")

    def test_a_lane_image_the_function_could_not_read_promotes_nothing(self):
        for stack in ("stage", "prod"):
            with self.subTest(stack=stack):
                self.setUp()
                self.lane_on()
                self.candidate[stack]["lane_error"] = "pointer-mismatch"
                self.skips("could not read the lane image " + stack + " runs")

    def test_a_record_without_a_lane_image_means_none(self):
        # With the lane on, an entry without lambda_digest names no lane image. Prod running one is a change no
        # promotion recorded (a lane-only promotion whose rollback also failed), not "already runs the set".
        self.lane_on(prod_runs=self.STAGED)
        self.candidate["prod"].update({"digest": self.D, "commits": [self.C]})
        self.status["prod"] = dict(self.RECEIPT)
        self.candidate["release"] = self.record()
        self.skips("its record names another lane image")

    def test_with_the_prod_lane_off_one_candidate_read_and_no_prior_lane(self):
        target, prior, changes, prior_lane = prod.decide()
        self.assertEqual(self.calls.count({"action": "candidate"}), 1)
        self.assertIsNone(prior_lane)
        out = tempfile.NamedTemporaryFile("r", delete=False)
        self.addCleanup(os.unlink, out.name)
        with patch.dict(os.environ, {"GITHUB_OUTPUT": out.name}), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(prod.main(["decide"]), 0)
        self.assertNotIn("prior_lane", Path(out.name).read_text())

    def test_with_the_prod_lane_off_the_set_is_todays(self):
        target, prior, changes, prior_lane = prod.decide()
        self.assertNotIn("lambda_digest", target)
        self.assertNotIn("lambda_digest", prior)
        self.assertEqual(set(changes), {"image", "coordinator", "web"})
        self.assertIsNone(prior_lane)

    def test_prod_already_running_the_set_promotes_nothing(self):
        self.candidate["prod"] = {"digest": self.D, "commits": [self.C]}
        self.status["prod"] = dict(self.RECEIPT)
        self.candidate["release"] = {"coordinator": {"commit": self.C, "digest": self.D}, "web_commit": self.W,
            "worker_version": "0" * 8 + "-0000-0000-0000-" + "0" * 12, **self.RECEIPT, "smoke_run": 1, "previous": None}
        self.skips("already runs")

    def test_a_record_that_does_not_describe_prod_stops_the_promotion(self):
        self.candidate["release"] = {"coordinator": {"commit": self.C, "digest": self.D}, "web_commit": self.W,
            "worker_version": None, "generation": 11, "build_id": "factory:old", "smoke_run": 1, "previous": None}
        self.skips("outside a promotion")

    def test_runs_from_another_repository_or_branch_are_ignored(self):
        for run in self.gh.runs["fleet-coordinator-deploy.yml"]:
            run["head_repository"] = {"full_name": "someone/fork"}
        self.skips("no staging coordinator release")


class ProdStepTests(unittest.TestCase):
    """hold, the image steps and the exit codes: a held step changes nothing and exits 3."""

    def setUp(self):
        env = patch.dict(os.environ, {"COORDINATOR_RELEASE": "fcvm-coordinator-release-prod",
                                      "IMAGE_RELEASE": "fcvm-fleet-ami-prod-release"})
        env.start()
        self.addCleanup(env.stop)
        # prod-status answers prod's current receipt; image_promote reads it before its first call.
        self.answers, self.calls = {"prod-status": {"prod": {"generation": 11, "build_id": "factory:old"}}}, []
        def invoke(function, payload):
            self.calls.append(payload.get("action", "release"))
            answer = self.answers[payload.get("action")]
            return answer.pop(0) if isinstance(answer, list) else answer
        p = patch.object(prod.publish, "invoke", invoke)
        p.start()
        self.addCleanup(p.stop)

    def test_an_image_change_waits_for_prod_to_sleep_and_a_coordinator_change_for_no_viewer(self):
        self.answers["prod-status"] = [{"asleep": False, "reason": "awake"}, {"asleep": True}]
        clock, sleeps = iter([0, 60, 120]), []
        self.assertTrue(prod.hold(True, deadline=1000, clock=lambda: next(clock), sleep=sleeps.append))
        self.assertEqual((self.calls, sleeps), (["prod-status", "prod-status"], [60]))
        self.calls.clear()
        self.answers["quiet"] = [{"status": "held", "reason": "viewers"}] * 3
        clock = iter([0, 500, 1000, 1500])
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertFalse(prod.hold(False, deadline=1000, clock=lambda: next(clock), sleep=lambda _: None))
        self.assertEqual(set(self.calls), {"quiet"})

    def test_a_held_promotion_exits_3_and_a_refused_one_fails(self):
        receipt = '{"generation": 12, "build_id": "factory:new"}'
        for answer, code in (({"status": "held", "reason": "awake"}, prod.HELD),
                             ({"status": "refused", "reason": "x"}, 1),
                             ({"status": "promoted", "generation": 12, "build_id": "factory:new"}, 0)):
            with self.subTest(answer=answer["status"]):
                self.answers["promote-prod"] = answer
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(prod.main(["image-promote", receipt]), code)

    def test_a_promotion_waits_while_terraforms_lock_is_held(self):
        # The image release function shares Terraform's backend lock. With ejc3/aws#1014 applied it answers "busy"
        # while someone else holds it (an apply, a plan, another release); until then a held lock is still a function
        # error, which is what failed run 45149811634. Busy means nothing ran: ask again, at most 11 times.
        receipt = {"generation": 24, "build_id": "factory:new"}
        self.answers["promote-prod"] = [{"status": "busy"}] * 10 + [{"status": "promoted", **receipt}]
        sleeps = []
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(prod.image_promote(receipt, sleep=sleeps.append), "promoted")
        self.assertEqual(sleeps, [60] * 10)
        self.assertEqual(self.calls.count("promote-prod"), 11)
        self.assertEqual(self.calls.count("prod-status"), 1)

    def test_a_promotion_still_locked_after_eleven_answers_is_held_not_failed(self):
        # Held (exit 3): the release job ends with a notice and no rollback runs for a set that never moved. Held only
        # when prod-status, which takes no lock, still names the receipt prod ran before the call.
        receipt = '{"generation": 24, "build_id": "factory:new"}'
        old = {"generation": 11, "build_id": "factory:old"}
        self.answers["prod-status"] = [{"prod": old}, {"prod": old}]
        self.answers["promote-prod"] = [{"status": "busy"}] * 11 + [{"status": "promoted", "generation": 24, "build_id": "factory:new"}]
        with contextlib.redirect_stdout(io.StringIO()), patch.object(prod.time, "sleep", lambda _: None):
            self.assertEqual(prod.main(["image-promote", receipt]), prod.HELD)
        self.assertEqual(self.calls.count("promote-prod"), 11)
        workflow = (HERE.parent.parent / ".github/workflows/fleet-prod-promote.yml").read_text()
        notice = [line for line in workflow.splitlines() if 'if [ "$rc" = 3 ]' in line and "image" in line]
        self.assertEqual(len(notice), 1)
        self.assertIn("Terraform's lock", notice[0])

    def test_a_lock_held_after_the_promotion_completed_is_that_promotion(self):
        # publish.invoke retries a call that ended without a result while the function went on: the first
        # promote-prod completed and every retry answers busy. prod-status names the receipt: the release continues.
        receipt = {"generation": 24, "build_id": "factory:new"}
        self.answers["prod-status"] = [{"prod": {"generation": 11, "build_id": "factory:old"}}, {"prod": dict(receipt)}]
        self.answers["promote-prod"] = [{"status": "busy"}] * 11
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(prod.image_promote(receipt, sleep=lambda _: None), "unchanged")
            self.answers["prod-status"] = [{"prod": {"generation": 11, "build_id": "factory:old"}}, {"prod": dict(receipt)}]
            self.answers["promote-prod"] = [{"status": "busy"}] * 11
            with patch.object(prod.time, "sleep", lambda _: None):
                self.assertEqual(prod.main(["image-promote", json.dumps(receipt)]), 0)

    def test_a_lock_held_with_prod_on_a_third_release_is_a_failure(self):
        receipt = '{"generation": 24, "build_id": "factory:new"}'
        self.answers["prod-status"] = [{"prod": {"generation": 11, "build_id": "factory:old"}},
                                       {"prod": {"generation": 9, "build_id": "factory:other"}}]
        self.answers["promote-prod"] = [{"status": "busy"}] * 11
        with contextlib.redirect_stdout(io.StringIO()), patch.object(prod.time, "sleep", lambda _: None):
            self.assertEqual(prod.main(["image-promote", receipt]), 1)

    def test_a_lock_held_with_prods_images_unreadable_is_a_failure(self):
        # prod-status refused both times names no receipt at all: two unreadable answers are not "nothing moved".
        receipt = '{"generation": 24, "build_id": "factory:new"}'
        self.answers["prod-status"] = [{"status": "refused", "reason": "x"}] * 2
        self.answers["promote-prod"] = [{"status": "busy"}] * 11
        with contextlib.redirect_stdout(io.StringIO()), patch.object(prod.time, "sleep", lambda _: None):
            self.assertEqual(prod.main(["image-promote", receipt]), 1)

    def test_a_lock_held_with_prod_already_on_the_receipt_is_that_promotion(self):
        # A rerun after an earlier attempt completed, with the lock held: prod-status names the receipt before and
        # after, which is the completed promotion and not a held one.
        receipt = {"generation": 24, "build_id": "factory:new"}
        self.answers["prod-status"] = [{"prod": dict(receipt)}, {"prod": dict(receipt)}]
        self.answers["promote-prod"] = [{"status": "busy"}] * 11
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(prod.image_promote(receipt, sleep=lambda _: None), "unchanged")

    def test_an_image_rollback_waits_while_terraforms_lock_is_held(self):
        new, old = {"generation": 12, "build_id": "n"}, {"generation": 11, "build_id": "o"}
        self.answers["prod-status"] = {"prod": new}
        self.answers["rollback-prod"] = [{"status": "busy"}, {"status": "rolled_back", **old}]
        sleeps = []
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(prod.image_rollback(new, old, deadline=time.time() + 1000, sleep=sleeps.append), "rolled_back")
        self.assertEqual(sleeps, [60])

    def test_an_image_rollback_keeps_asking_through_a_long_lock_until_its_deadline(self):
        # A Terraform apply that holds the lock for 30 minutes: the rollback keeps asking every 60 s and then runs.
        new, old = {"generation": 12, "build_id": "n"}, {"generation": 11, "build_id": "o"}
        self.answers["prod-status"] = {"prod": new}
        self.answers["rollback-prod"] = [{"status": "busy"}] * 30 + [{"status": "rolled_back", **old}]
        sleeps = []
        clock = lambda: sum(sleeps)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(prod.image_rollback(new, old, deadline=3600, clock=clock, sleep=sleeps.append), "rolled_back")
        self.assertEqual(sleeps, [60] * 30)

    def test_an_image_rollback_that_cannot_run_fails_by_its_deadline(self):
        # A rollback that could not run fails (never held), and the busy wait ends at the rollback's own deadline, not
        # at the job's timeout or the role's session.
        new, old = {"generation": 12, "build_id": "n"}, {"generation": 11, "build_id": "o"}
        self.answers["prod-status"] = {"prod": new}
        self.answers["rollback-prod"] = [{"status": "busy"}] * 200
        sleeps = []
        clock = lambda: sum(sleeps)
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaisesRegex(RuntimeError, "deadline") as raised:
            prod.image_rollback(new, old, deadline=1800, clock=clock, sleep=sleeps.append)
        self.assertNotIsInstance(raised.exception, prod.publish.Held)
        self.assertEqual(sum(sleeps), 1800)

    def test_the_rollback_job_says_which_return_failed(self):
        # "prod was returned to its previous set" only when every step that ran succeeded.
        workflow = (HERE.parent.parent / ".github/workflows/fleet-prod-promote.yml").read_text()
        rollback = workflow.split("\n  rollback:\n", 1)[1]
        step = rollback[rollback.index("      - name: The promotion failed\n"):]
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])
        for outcomes, says in (({"WORKER": "success", "COORDINATOR": "skipped", "IMAGES": "success"}, "was returned to its previous set"),
                               ({"WORKER": "skipped", "COORDINATOR": "success", "IMAGES": "failure"}, "Host and tile images"),
                               # A job cancelled before a return step started reports that step skipped too.
                               ({"WORKER": "skipped", "COORDINATOR": "skipped", "IMAGES": "skipped", "CANCELLED": "true"},
                                "was cancelled")):
            with self.subTest(**outcomes):
                out = subprocess.run(["bash", "-c", script],
                                     env={"PATH": os.environ["PATH"], "CANCELLED": "false", **outcomes},
                                     capture_output=True, text=True)
                self.assertEqual(out.returncode, 1)
                self.assertIn(says, out.stdout)
                if outcomes["IMAGES"] == "failure" or outcomes.get("CANCELLED") == "true":
                    self.assertNotIn("was returned to its previous set", out.stdout)
        for name, id_ in (("Worker", "worker"), ("Coordinator", "coordinator"), ("Host and tile images", "images")):
            self.assertRegex(rollback, r"      - name: " + re.escape(name) + r"\n        id: " + id_ + r"\n")
        self.assertIn("IMAGES: ${{ steps.images.outcome }}", step)
        self.assertIn("CANCELLED: ${{ job.status == 'cancelled' }}", step)
        # Status functions such as cancelled() are valid only in `if:`; in a step's env they make the whole file invalid.
        self.assertNotRegex(workflow, r"(?m)^\s+[A-Z_]+: \$\{\{[^}]*\b(cancelled|always|success|failure)\(\)")

    def test_an_image_rollback_returns_only_to_the_previous_release(self):
        new, old = {"generation": 12, "build_id": "n"}, {"generation": 11, "build_id": "o"}
        self.answers["prod-status"] = {"prod": old}
        self.assertEqual(prod.image_rollback(new, old), "unchanged")
        self.assertNotIn("rollback-prod", self.calls)
        self.answers["prod-status"] = {"prod": {"generation": 9, "build_id": "x"}}
        with self.assertRaisesRegex(RuntimeError, "neither"):
            prod.image_rollback(new, old)
        self.answers["prod-status"] = {"prod": new}
        self.answers["rollback-prod"] = [{"status": "held"}, {"status": "rolled_back", **old}]
        sleeps = []
        self.assertEqual(prod.image_rollback(new, old, deadline=time.time() + 1000, sleep=sleeps.append), "rolled_back")
        self.assertEqual(sleeps, [60])

    def test_the_record_drops_a_previous_without_a_commit(self):
        self.answers["record"] = {"status": "recorded"}
        target = {"coordinator": {"commit": "c" * 40, "digest": "sha256:" + "d" * 64}, "web_commit": "e" * 40,
                  "generation": 12, "build_id": "n", "smoke_run": 5}
        sent = []
        with patch.object(prod.publish, "invoke", lambda f, payload: sent.append(payload) or {"status": "recorded"}):
            prod.record(target, "", {"coordinator": {"commit": None, "digest": "sha256:" + "a" * 64}})
        self.assertEqual(sent[0]["release"], {**target, "worker_version": None, "previous": None})


class ProdEnabledTests(unittest.TestCase):
    def test_off_while_the_prod_stack_is_off_with_a_message(self):
        for value, expected in (("", False), ("false", False), ("true", True)):
            out = io.StringIO()
            with patch.dict(os.environ, {"ENABLED": value}), contextlib.redirect_stdout(out):
                self.assertEqual(prod.enabled(), expected)
            self.assertEqual("the prod stack is off" in out.getvalue(), not expected)


class PublishProdTests(unittest.TestCase):
    """publish.py --stack prod: no push, the prod function only, held is exit 3, force for rollback."""

    DIGEST = "sha256:" + "c" * 64

    def run_prod(self, results, extra=(), function="fcvm-coordinator-release-prod"):
        sent = []
        def invoke(name, payload):
            sent.append((name, payload))
            return results.pop(0)
        with patch.dict(os.environ, {"COORDINATOR_RELEASE": function}), patch.object(publish, "invoke", invoke), \
                patch.object(publish, "command", side_effect=AssertionError("prod pushes nothing")), \
                patch.object(publish.time, "sleep", lambda _: None), contextlib.redirect_stdout(io.StringIO()), \
                self.assertRaises(SystemExit) as exit:
            publish.run(["--stack", "prod", "--commit", "a" * 40, "--digest", self.DIGEST, *extra])
            raise SystemExit(0)
        return exit.exception.code, sent

    def test_held_exits_3_and_busy_is_asked_again(self):
        code, sent = self.run_prod([{"status": "busy"}, {"status": "held", "reason": "viewers"}])
        self.assertEqual(code, publish.HELD)
        self.assertEqual(sent, [("fcvm-coordinator-release-prod", {"commit": "a" * 40, "digest": self.DIGEST})] * 2)

    def test_force_is_sent_only_when_asked(self):
        code, sent = self.run_prod([{"status": "deployed", "digest": self.DIGEST}], extra=["--force"])
        self.assertEqual(code, 0)
        self.assertEqual(sent[0][1]["force"], True)

    def test_the_staging_function_is_refused_for_prod(self):
        code, sent = self.run_prod([], function="fcvm-coordinator-release")
        self.assertEqual((code, sent), (1, []))

    def test_staging_takes_no_commit_or_force(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            publish.arguments(["--force"])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            publish.arguments(["--stack", "prod", "--commit", "a" * 40])


class ProdLaneTests(unittest.TestCase):
    """publish.py --stack prod --lambda-digest D: the lane image of the set prod takes (a promotion) or returns to
    (a rollback) is selected for prod and released with the coordinator. Without it the release is today's."""

    DIGEST = "sha256:" + "c" * 64
    RUNNING, STAGED, EARLIER = "sha256:" + "1" * 64, "sha256:" + "2" * 64, "sha256:" + "0" * 64
    BEFORE = {"current": RUNNING, "previous": EARLIER, "next": RUNNING}

    def run_prod(self, results, extra=(), repository=None):
        results, events = list(results), []
        def invoke(name, payload):
            events.append(("invoke", payload))
            outcome = results.pop(0)
            if isinstance(outcome, Exception):
                raise outcome
            return outcome
        def select_prod_lane(running, digest):
            events.append(("select", running, digest))
            return digest, dict(self.BEFORE)
        def restore_lane(stack, before):
            events.append(("restore", stack, before))
        env = {"COORDINATOR_RELEASE": "fcvm-coordinator-release-prod", "LAMBDA_TILE_REPO": repository or "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile-prod"}
        with patch.dict(os.environ, env), patch.object(publish, "invoke", invoke), \
                patch.object(publish, "select_prod_lane", select_prod_lane), patch.object(publish, "restore_lane", restore_lane), \
                patch.object(publish, "command", side_effect=AssertionError("prod pushes nothing")), \
                patch.object(publish.time, "sleep", lambda _: None), contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as exit:
            publish.run(["--stack", "prod", "--commit", "a" * 40, "--digest", self.DIGEST, *extra])
            raise SystemExit(0)
        return exit.exception.code, events

    def lane(self, digest):
        return {"status": "ok", "lambda_digest": digest, "commits": ["9" * 40]}

    def test_without_a_lane_digest_the_release_is_todays(self):
        code, events = self.run_prod([{"status": "deployed", "digest": self.DIGEST}])
        self.assertEqual((code, events), (0, [("invoke", {"commit": "a" * 40, "digest": self.DIGEST})]))

    def test_a_promotion_carries_the_sets_lane_image(self):
        code, events = self.run_prod([self.lane(self.RUNNING),
                                      {"status": "deployed", "digest": self.DIGEST, "lambda_digest": self.STAGED}],
                                     extra=["--lambda-digest", self.STAGED])
        self.assertEqual(code, 0)
        self.assertEqual(events, [("invoke", {"action": "lane"}), ("select", self.RUNNING, self.STAGED),
                                  ("invoke", {"commit": "a" * 40, "digest": self.DIGEST, "lambda_digest": self.STAGED})])

    def test_a_rollback_carries_the_lane_image_its_record_names(self):
        code, events = self.run_prod([self.lane(self.STAGED),
                                      {"status": "deployed", "digest": self.DIGEST, "lambda_digest": self.EARLIER}],
                                     extra=["--force", "--lambda-digest", self.EARLIER])
        self.assertEqual(code, 0)
        self.assertEqual(events[1], ("select", self.STAGED, self.EARLIER))
        self.assertEqual(events[2][1], {"commit": "a" * 40, "digest": self.DIGEST, "force": True, "lambda_digest": self.EARLIER})

    def test_a_held_or_failed_prod_release_puts_the_selection_back(self):
        for result, code in (({"status": "held", "reason": "viewers"}, publish.HELD),
                             ({"status": "failed", "step": "rollout"}, 1)):
            with self.subTest(status=result["status"]):
                got, events = self.run_prod([self.lane(self.RUNNING), result, self.lane(self.RUNNING)],
                                            extra=["--lambda-digest", self.STAGED])
                self.assertEqual(got, code)
                self.assertEqual(events[-1], ("restore", "prod", self.BEFORE))

    def test_a_rollback_to_a_set_without_a_lane_image_removes_it(self):
        # The set returned to ran no lane image: the function removes FLEET_LAMBDA_IMAGE; no tag moves.
        code, events = self.run_prod([{"status": "deployed", "digest": self.DIGEST, "lambda_digest": None}],
                                     extra=["--force", "--lambda-digest", "none"])
        self.assertEqual(code, 0)
        self.assertEqual(events, [("invoke", {"commit": "a" * 40, "digest": self.DIGEST, "force": True, "lambda_digest": None})])

    def test_a_none_release_must_report_the_lane_image_removed(self):
        code, events = self.run_prod([{"status": "deployed", "digest": self.DIGEST}], extra=["--force", "--lambda-digest", "none"])
        self.assertEqual(code, 1)

    def test_a_malformed_lane_digest_is_refused_before_anything(self):
        code, events = self.run_prod([], extra=["--force", "--lambda-digest", "latest"])
        self.assertEqual((code, events), (1, []))
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            publish.arguments(["--lambda-digest", self.STAGED])  # staging takes none

    def test_a_production_release_naming_the_staging_repository_is_refused(self):
        # Before any call: a prod release that moves or names a lane image uses prod's repository only.
        for lane in (self.STAGED, "none"):
            for repository in ("111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile", "registry.example/other"):
                with self.subTest(lane=lane, repository=repository):
                    code, events = self.run_prod([], extra=["--force", "--lambda-digest", lane], repository=repository)
                    self.assertEqual((code, events), (1, []))

    def test_each_stack_takes_only_its_own_lane_repository(self):
        for stack, url, other in (("stage", "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile", "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile-prod"), ("prod", "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile-prod", "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile")):
            with self.subTest(stack=stack):
                with patch.dict(os.environ, {"LAMBDA_TILE_REPO": url}):
                    _, ecr = publish.lane_repository(stack)
                self.assertEqual((ecr.repository, ecr.registry), (publish.lane_release().REPOSITORIES[stack], "111122223333"))
                for wrong in (other, ""):
                    with patch.dict(os.environ, {"LAMBDA_TILE_REPO": wrong}), self.assertRaisesRegex(ValueError, stack):
                        publish.lane_repository(stack)

    def test_prod_reads_stagings_selection_from_stagings_repository_on_its_own_credentials(self):
        with patch.dict(os.environ, {"LAMBDA_TILE_REPO": "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile-prod"}):
            _, source = publish.staging_lane()
        self.assertEqual((source.repository, source.registry), ("fcvm-fleet/lambda-tile", "111122223333"))
        with patch.dict(os.environ, {"LAMBDA_TILE_REPO": "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile"}), self.assertRaises(ValueError):
            publish.staging_lane()

    def test_staging_code_paths_never_name_the_production_repository(self):
        import inspect
        for function in (publish.main, publish.order, publish.select_lane):
            source = inspect.getsource(function)
            with self.subTest(function=function.__name__):
                self.assertNotIn('"prod"', source)
                self.assertNotIn("lambda-tile-prod", source)
                self.assertNotIn("staging_lane", source)
        self.assertIn('lane_repository("stage")', inspect.getsource(publish.select_lane))
        workflows = HERE.parent.parent / ".github/workflows"
        for name in ("fleet-lambda-image.yml", "fleet-coordinator-deploy.yml"):
            text = (workflows / name).read_text()
            with self.subTest(workflow=name):
                self.assertNotIn("lambda-tile-prod", text)
                self.assertNotIn("fleet-prod-deploy", text)
                self.assertNotIn("release.py copy", text)

    def test_the_prod_selection_takes_the_named_digest(self):
        calls = []
        lane = publish.lane_release()
        with patch.dict(os.environ, {"LAMBDA_TILE_REPO": "111122223333.dkr.ecr.us-east-1.amazonaws.com/fcvm-fleet/lambda-tile-prod"}), \
                patch.object(lane, "snapshot", lambda ecr, stack: calls.append(("snapshot", ecr.repository, stack)) or dict(self.BEFORE)), \
                patch.object(lane, "select", lambda ecr, stack, new, running: calls.append((stack, new, running)) or {}):
            self.assertEqual(publish.select_prod_lane(self.STAGED, self.EARLIER), (self.EARLIER, self.BEFORE))
        self.assertEqual(calls, [("snapshot", "fcvm-fleet/lambda-tile-prod", "prod"), ("prod", self.EARLIER, self.STAGED)])


class ProdLaneWorkflowTests(unittest.TestCase):
    """The prod workflows carry the set's lane image: decide reads staging's selection with the prod lane on, a
    promotion releases the target's, and both rollbacks return to the one the earlier set names."""

    WORKFLOWS = HERE.parent.parent / ".github/workflows"
    FLAG = '${lane:+--lambda-digest "$lane"}'

    def step(self, text, name, after=0):
        start = text.index(f"      - name: {name}\n", after)
        return text[start:text.find("\n      - ", start + 10)], start

    def test_a_promotion_decides_and_releases_the_lane_image(self):
        promote = (self.WORKFLOWS / "fleet-prod-promote.yml").read_text()
        candidate = promote.split("\n  candidate:\n", 1)[1].split("\n  hold:\n", 1)[0]
        self.assertIn("      lane: ${{ steps.decide.outputs.lane }}\n", candidate)
        self.assertIn("          sparse-checkout: |\n            fleet/coord\n            fleet/lambda\n", candidate)
        self.assertIn("FLEET_LAMBDA_LANE_PROD: ${{ vars.FLEET_LAMBDA_LANE_PROD }}", candidate)
        self.assertIn("LAMBDA_TILE_REPO: ${{ secrets.LAMBDA_TILE_REPO }}", candidate)
        release = promote.split("\n  release:\n", 1)[1].split("\n  smoke:\n", 1)[0]
        coordinator, _ = self.step(release, "Coordinator")
        self.assertIn("(needs.candidate.outputs.coordinator == 'true' || needs.candidate.outputs.lane == 'true')", coordinator)
        self.assertIn("lane=$(jq -r '.lambda_digest // empty' <<<\"$TARGET\")", coordinator)
        self.assertIn(self.FLAG, coordinator)
        self.assertIn("      prior_lane: ${{ steps.decide.outputs.prior_lane }}\n", candidate)
        rollback = promote.split("\n  rollback:\n", 1)[1]
        coordinator, _ = self.step(rollback, "Coordinator")
        self.assertIn("needs.candidate.outputs.lane == 'true'", coordinator)
        # Leaving a set with a lane image: return to the one prod ran before (from its task), or to none.
        self.assertIn("PRIOR_LANE: ${{ needs.candidate.outputs.prior_lane }}", coordinator)
        self.assertIn('if [ -n "$(jq -r \'.lambda_digest // empty\' <<<"$TARGET")" ]; then lane="${PRIOR_LANE:-none}"; fi', coordinator)
        self.assertIn(self.FLAG, coordinator)

    def test_a_promotion_copies_the_tested_lane_image_before_anything_prod_runs_moves(self):
        # Its own step, right after the credentials and before the host and tile images move: a failed copy changes
        # nothing prod runs. The Coordinator step then releases the same digest; neither rollback copies.
        promote = (self.WORKFLOWS / "fleet-prod-promote.yml").read_text()
        release = promote.split("\n  release:\n", 1)[1].split("\n  smoke:\n", 1)[0]
        names = re.findall(r"^      - (?:name: (.+)|uses: ([^@ ]+))", release, re.M)
        order = [n or u for n, u in names]
        self.assertLess(order.index("aws-actions/configure-aws-credentials"), order.index("Copy the lane image into prod's repository"))
        self.assertLess(order.index("Copy the lane image into prod's repository"), order.index("Host and tile images"))
        step, _ = self.step(release, "Copy the lane image into prod's repository")
        self.assertIn("LAMBDA_TILE_REPO: ${{ secrets.LAMBDA_TILE_REPO }}", step)
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])
        lane = "sha256:" + "2" * 64
        def run(target, skopeo=True):
            bin_ = tempfile.mkdtemp()
            self.addCleanup(lambda: __import__("shutil").rmtree(bin_))
            # The script sees jq and, when asked for, a skopeo: nothing else on PATH.
            os.symlink(__import__("shutil").which("jq"), Path(bin_, "jq"))
            if skopeo:
                Path(bin_, "skopeo").write_text("#!/bin/sh\n")
                os.chmod(Path(bin_, "skopeo"), 0o755)
            stub = 'python3() { echo "python3 $*"; }\nsudo() { echo "sudo $*"; }\n'
            # The job's checkout is at fcvm/, where the install goes through the apt script.
            Path(bin_, "work/fcvm/scripts").mkdir(parents=True)
            Path(bin_, "work/fcvm/scripts/ci-apt-get.sh").write_text('#!/bin/sh\necho "ci-apt-get $*"\n')
            os.chmod(Path(bin_, "work/fcvm/scripts/ci-apt-get.sh"), 0o755)
            return subprocess.run(["/bin/bash", "-c", stub + script], capture_output=True, text=True,
                                  cwd=Path(bin_, "work"),
                                  env={"PATH": bin_, "TARGET": json.dumps(target)})
        with_lane = {"coordinator": {"commit": "a" * 40, "digest": "sha256:" + "a" * 64}, "lambda_digest": lane}
        out = run(with_lane)
        self.assertEqual((out.returncode, out.stdout.splitlines()), (0, [f"python3 -B fcvm/fleet/lambda/release.py copy --digest {lane}"]))
        out = run({"coordinator": with_lane["coordinator"]})
        self.assertEqual((out.returncode, out.stdout), (0, ""))
        # Without skopeo on the runner it is installed, and a runner that still lacks it fails before the copy.
        out = run(with_lane, skopeo=False)
        self.assertIn("ci-apt-get install -y skopeo", out.stdout)
        self.assertNotIn("release.py copy", out.stdout)
        self.assertNotEqual(out.returncode, 0)
        coordinator, _ = self.step(release, "Coordinator")
        self.assertNotIn("release.py copy", coordinator)
        self.assertIn(self.FLAG, coordinator)
        rollbacks = promote.split("\n  rollback:\n", 1)[1] + (self.WORKFLOWS / "fleet-prod-rollback.yml").read_text()
        self.assertNotIn("release.py copy", rollbacks)

    def run_coordinator_step(self, lane):
        """The manual rollback's Coordinator step, run by bash with python3 replaced by a stub that prints its
        arguments one per line."""
        rollback = (self.WORKFLOWS / "fleet-prod-rollback.yml").read_text()
        coordinator, _ = self.step(rollback, "Coordinator")
        script = textwrap.dedent(coordinator.split("        run: |\n", 1)[1])
        previous = json.dumps({"coordinator": {"commit": "a" * 40, "digest": "sha256:" + "a" * 64}})
        env = {"PATH": os.environ["PATH"], "PREVIOUS": previous, "LANE": lane}
        return subprocess.run(["bash", "-c", 'python3() { printf "%s\\n" "$@"; }\n' + script], env=env,
                              capture_output=True, text=True, check=True).stdout.splitlines()

    def test_a_manual_rollback_passes_the_lane_the_current_step_chose(self):
        today = ["-B", "fleet/coord/publish.py", "--stack", "prod", "--force", "--await-handover",
                 "--commit", "a" * 40, "--digest", "sha256:" + "a" * 64]
        self.assertEqual(self.run_coordinator_step(""), today)
        self.assertEqual(self.run_coordinator_step("none"), today + ["--lambda-digest", "none"])
        lane = "sha256:" + "2" * 64
        self.assertEqual(self.run_coordinator_step(lane), today + ["--lambda-digest", lane])
        rollback = (self.WORKFLOWS / "fleet-prod-rollback.yml").read_text()
        coordinator, _ = self.step(rollback, "Coordinator")
        self.assertIn("LANE: ${{ steps.current.outputs.lane }}", coordinator)
        self.assertIn("LAMBDA_TILE_REPO: ${{ secrets.LAMBDA_TILE_REPO }}", coordinator)
        for step in ("Worker", "Coordinator", "Host and tile images"):
            body, _ = self.step(rollback, step)
            self.assertIn("steps.current.outcome == 'success'", body)


class ManualRollbackLaneTests(unittest.TestCase):
    """prod_release.py current, the manual rollback's first step, chooses its lane flag from both recorded
    entries and refuses when prod runs another lane image than its record names."""

    S, R = "sha256:" + "5" * 64, "sha256:" + "2" * 64

    C1, C0 = "sha256:" + "a" * 64, "sha256:" + "c" * 64

    def entry(self, generation, lane=None, coordinator=None):
        return {"coordinator": {"commit": "a" * 40, "digest": coordinator or self.C1}, "web_commit": None,
                "worker_version": None, "generation": generation, "build_id": "b", "smoke_run": None,
                **({"lambda_digest": lane} if lane else {})}

    def current(self, release, runs=None, lane_error=None, switch=None, coordinator=None):
        """Run `current` against a candidate answer whose prod runs `runs` (None: the function names nothing, as
        before ejc3/aws#1002; "": no lane image). Returns the exit code, the outputs and what was printed."""
        out = tempfile.NamedTemporaryFile("r", delete=False)
        self.addCleanup(os.unlink, out.name)
        prod_side = {"digest": coordinator or self.C1, "commits": ["a" * 40]}
        if runs is not None:
            prod_side["lambda_digest"] = runs or None
        if lane_error:
            prod_side.update({"lambda_digest": None, "lane_error": lane_error})
        answer = {"status": "ok", "stage": {"digest": "sha256:" + "b" * 64, "commits": []}, "prod": prod_side,
                  "release": release}
        env = {"COORDINATOR_RELEASE": "fcvm-coordinator-release-prod", "GITHUB_OUTPUT": out.name}
        printed = io.StringIO()
        with patch.dict(os.environ, env), patch.object(prod.publish, "invoke", lambda f, p: copy.deepcopy(answer)), \
                contextlib.redirect_stdout(printed):
            os.environ.pop("FLEET_LAMBDA_LANE_PROD", None)
            if switch:
                os.environ["FLEET_LAMBDA_LANE_PROD"] = switch
            code = prod.main(["current"])
        outputs = dict(line.split("=", 1) for line in Path(out.name).read_text().splitlines())
        return code, outputs, printed.getvalue()

    def test_with_no_lane_image_anywhere_it_is_todays(self):
        release = {**self.entry(1), "previous": self.entry(0)}
        for runs in (None, ""):
            for switch in (None, "on"):
                with self.subTest(runs=runs, switch=switch):
                    code, outputs, _ = self.current(release, runs, switch=switch)
                    self.assertEqual(code, 0)
                    self.assertEqual(json.loads(outputs["previous"]), self.entry(0))
                    self.assertEqual(json.loads(outputs["current"]), self.entry(1))
                    self.assertEqual(outputs["lane"], "")

    def test_the_lane_flag_is_chosen_from_both_entries(self):
        # PREVIOUS names a lane image: pass it. Else CURRENT names one: none. Else no flag.
        cases = [(self.S, self.R, self.R), (self.S, None, "none"), (None, self.S, self.S), (self.S, self.S, self.S)]
        for left, back, flag in cases:
            with self.subTest(left=left, back=back):
                release = {**self.entry(1, left), "previous": self.entry(0, back)}
                code, outputs, _ = self.current(release, left or "")
                self.assertEqual(code, 0)
                self.assertEqual(outputs["lane"], flag)

    def test_a_rollback_of_a_rollback_returns_to_the_set_it_left(self):
        # The record job writes the restored set with the rolled-back one as its previous (record(PREVIOUS, ...,
        # CURRENT)); rolling back again must return to the lane image the first rollback left.
        for back in (self.R, None):
            with self.subTest(back=back):
                release = {**self.entry(1, self.S), "previous": self.entry(0, back)}
                code, outputs, _ = self.current(release, self.S)
                self.assertEqual((code, outputs["lane"]), (0, back or "none"))
                written = {}
                def record(function, payload):
                    written.update(payload["release"])
                    return {"status": "recorded"}
                with patch.object(prod.publish, "invoke", record), contextlib.redirect_stdout(io.StringIO()), \
                        patch.dict(os.environ, {"COORDINATOR_RELEASE": "fcvm-coordinator-release-prod"}):
                    prod.record(json.loads(outputs["previous"]), None, json.loads(outputs["current"]))
                code, outputs, _ = self.current(written, back or "")
                self.assertEqual((code, outputs["lane"]), (0, self.S))
                self.assertEqual(json.loads(outputs["previous"]), self.entry(1, self.S))

    def test_prod_running_another_lane_image_than_its_record_names_refuses(self):
        # What prod runs, not only the record: a rollback whose record step failed, or a switch turned off while
        # prod ran a lane image, leaves the record describing something else.
        cases = [(self.S, self.R), (self.S, "")]
        for recorded, runs in cases:
            with self.subTest(recorded=recorded, runs=runs):
                release = {**self.entry(1, recorded), "previous": self.entry(0, coordinator=self.C0)}
                code, outputs, printed = self.current(release, runs)
                self.assertEqual(code, 1)
                self.assertNotIn("previous", outputs)
                self.assertIn("prod runs another lane image than its release record names", printed)

    def test_with_no_lane_image_recorded_the_lane_read_is_not_consulted(self):
        # Main's emergency path: a flagless release leaves FLEET_LAMBDA_IMAGE alone, so a lane read that failed (a
        # deployment not COMPLETED, a pointer mismatch, an ECS error) or a lane image nobody recorded stops nothing.
        release = {**self.entry(1), "previous": self.entry(0)}
        for kwargs in ({"lane_error": "not-idle"}, {"lane_error": "unreadable"}, {"runs": self.S}):
            with self.subTest(**kwargs):
                code, outputs, _ = self.current(release, **kwargs)
                self.assertEqual((code, outputs["lane"]), (0, ""))

    def test_a_resumed_rollback_of_a_lane_only_set_is_accepted(self):
        # Both entries name one coordinator image (a promotion that changed only the lane image), so the
        # coordinator digest cannot tell the sets apart: prod running E0's lane image is the resumed state.
        for back in (self.R, None):
            with self.subTest(back=back):
                release = {**self.entry(1, self.S), "previous": self.entry(0, back)}
                code, outputs, _ = self.current(release, back or "")
                self.assertEqual((code, outputs["lane"]), (0, back or "none"))

    def test_a_lane_image_prod_cannot_read_refuses_when_an_entry_names_one(self):
        for left, back in ((self.S, None), (None, self.S), (self.S, self.R)):
            with self.subTest(left=left, back=back):
                release = {**self.entry(1, left), "previous": self.entry(0, back)}
                code, outputs, printed = self.current(release, lane_error="not-idle")
                self.assertEqual(code, 1)
                self.assertNotIn("previous", outputs)
                self.assertIn("could not read the lane image prod runs (not-idle)", printed)

    def test_a_rollback_whose_later_step_failed_is_resumed(self):
        # The Coordinator step applied the previous set, then a later step failed, so the record job did not run:
        # prod runs E0's coordinator and lane image while the record still says E1. A rerun must go on.
        for back in (self.R, None):
            with self.subTest(back=back):
                release = {**self.entry(1, self.S), "previous": self.entry(0, back, coordinator=self.C0)}
                code, outputs, _ = self.current(release, back or "", coordinator=self.C0)
                self.assertEqual((code, outputs["lane"]), (0, back or "none"))
        # Only E0's coordinator with E0's lane image is that state.
        release = {**self.entry(1, self.S), "previous": self.entry(0, self.R, coordinator=self.C0)}
        for runs, coordinator in ((self.R, self.C1), ("", self.C0)):
            with self.subTest(runs=runs, coordinator=coordinator):
                code, _, printed = self.current(release, runs, coordinator=coordinator)
                self.assertEqual(code, 1)
                self.assertIn("prod runs another lane image than its release record names", printed)


class FakeLive:
    """A coordinator /live socket that answers from a script."""

    def __init__(self, hello, admission, power, receipt, wakes=False):
        self.out = [{"type": "hello", **hello}, {"type": "admission", **admission},
                    {"type": "snapshot", "state": {"fleet": {"power": {"state": power}}}}]
        self.receipt, self.wakes, self.sent = receipt, wakes, []

    def __call__(self, url, headers=None, opener=None):
        self.url, self.headers = url, headers
        return self

    def send(self, payload, opcode=1):
        self.sent.append(payload)
        if payload.get("type") == "intent":
            self.out.append({"type": "receipt", "id": payload["id"], **self.receipt})
            if self.wakes:
                self.out.append({"type": "snapshot", "state": {"fleet": {"power": {"state": "waking"}}}})

    def message(self, deadline):
        if not self.out:
            raise TimeoutError("no message")
        return 1, json.dumps(self.out.pop(0)).encode()

    def close(self):
        pass


class UnverifiedProbeTests(unittest.TestCase):
    ENV = {"PROD_PUBLIC_URL": "https://fleet-api.example", "PROD_ORIGIN": "https://site.example"}
    VERIFY = {"verify": True, "seat": None, "direct": None, "locked": True}
    REFUSED = {"outcome": "refused", "reason": "verify first", "version": 0}

    def probe(self, live):
        with patch.dict(os.environ, self.ENV), patch.object(smoke, "Socket", live), contextlib.redirect_stdout(io.StringIO()) as out:
            smoke.unverified_probe("v4", watch_seconds=0.2)
        return out.getvalue()

    def test_an_unverified_visitor_is_asked_to_verify_refused_and_wakes_nothing(self):
        live = FakeLive({"turnstile": "site-key"}, self.VERIFY, "asleep", self.REFUSED)
        line = json.loads(self.probe(live).splitlines()[-1])
        self.assertEqual(line, {"unverified": True, "family": "v4", "seated": False, "wakeRefused": True, "power": "asleep"})
        self.assertEqual(live.url, "wss://fleet-api.example/live")
        self.assertEqual(live.headers, {"Origin": "https://site.example"})
        self.assertNotIn("CF-Access-Client-Id", json.dumps(live.headers))

    def test_each_way_an_unverified_visitor_gets_in_fails(self):
        cases = {"no turnstile asked": FakeLive({"turnstile": None}, self.VERIFY, "asleep", self.REFUSED),
                 "seated": FakeLive({"turnstile": "k"}, {**self.VERIFY, "seat": "ticket"}, "asleep", self.REFUSED),
                 "direct token": FakeLive({"turnstile": "k"}, {**self.VERIFY, "direct": {"value": "v"}}, "asleep", self.REFUSED),
                 "wake taken": FakeLive({"turnstile": "k"}, self.VERIFY, "asleep", {"outcome": "committed", "version": 9}),
                 "fleet woke": FakeLive({"turnstile": "k"}, self.VERIFY, "asleep", self.REFUSED, wakes=True)}
        for name, live in cases.items():
            with self.subTest(case=name), self.assertRaises(AssertionError):
                self.probe(live)


class BroadcastProbeTests(unittest.TestCase):
    def test_the_playlist_a_stream_and_a_segment_load_over_the_family(self):
        bodies = {"https://play.example/m.m3u8?token=t": (200, b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv/720.m3u8?x=1\n"),
                  "https://play.example/v/720.m3u8?x=1": (200, b"#EXTM3U\n#EXTINF:2,\ns1.ts\n#EXTINF:2,\ns2.ts\n"),
                  "https://play.example/v/s2.ts": (200, b"\x47" * 188)}
        seen = []
        def get(url, family):
            seen.append((url, family))
            return bodies[url]
        with patch.object(smoke, "https_get", get):
            smoke.prove_broadcast("https://play.example/m.m3u8?token=t", "v6")
        self.assertEqual([u for u, _ in seen], list(bodies))
        self.assertEqual({f for _, f in seen}, {"v6"})
        self.assertEqual(sum(u.endswith("token=t") for u, _ in seen), 1, "the single-use token is fetched once")

    def test_a_playlist_with_no_segment_or_a_failed_segment_fails(self):
        for bodies in ({"p": (200, b"#EXTM3U\n#EXT-X-STREAM-INF:B=1\nv.m3u8\n"), "v.m3u8": (200, b"#EXTM3U\n")},
                       {"p": (200, b"#EXTM3U\n#EXTINF:2,\ns.ts\n"), "s.ts": (403, b"<html>forbidden</html>")},
                       {"p": (200, b"<html>")}):
            with self.subTest(bodies=list(bodies)), \
                    patch.object(smoke, "https_get", lambda url, family: bodies[url.rsplit("/", 1)[-1]]), \
                    self.assertRaises(AssertionError):
                smoke.prove_broadcast("https://play.example/p", "v4")


class ProdWorkflowTests(unittest.TestCase):
    """The prod workflows: triggers, what may run where, and the security rules (CLAUDE.md)."""

    WORKFLOWS = HERE.parent.parent / ".github" / "workflows"

    def text(self, name):
        return (self.WORKFLOWS / name).read_text()

    def jobs(self, name):
        body = self.text(name).split("\njobs:\n", 1)[1]
        return dict((m.group(1), m.group(2)) for m in re.finditer(r"(?ms)^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)", body))

    @staticmethod
    def run_blocks(body):
        """Every `run:` value of a job: the line, or a block scalar's indented lines."""
        lines, blocks = body.split("\n"), []
        for i, line in enumerate(lines):
            m = re.match(r"( +)(- )?run: ?(.*)$", line)
            # A step's run (job outputs and `defaults: run:` sit at six spaces).
            if not m or (len(m.group(1)) < 8 and not m.group(2)):
                continue
            m = re.match(r"( +(?:- )?)run: ?(.*)$", line)
            if m.group(2).strip() not in ("|", ">", "|-", ">-"):
                blocks.append(m.group(2))
                continue
            indent, block = len(m.group(1)), []
            for follow in lines[i + 1:]:
                if follow.strip() and len(follow) - len(follow.lstrip()) <= indent:
                    break
                block.append(follow)
            blocks.append("\n".join(block))
        return blocks

    def test_promotion_follows_both_staging_deploys_by_name_and_the_gates_verdict(self):
        promote = self.text("fleet-prod-promote.yml")
        names = re.search(r"workflows: \[(.*)\]", promote).group(1)
        triggers = [n.strip().strip('"') for n in names.split(",")]
        actual = [re.search(r"(?m)^name: (.+)$", self.text(f)).group(1)
                  for f in ("fleet-coordinator-deploy.yml", "fleet-web-deploy.yml")]
        self.assertEqual(triggers, actual)
        self.assertIn("  workflow_dispatch:", promote)
        # The gate is scheduled, so it dispatches the promotion when it verifies, and only while prod exists.
        gate = self.jobs("fleet-release-gate.yml")["promote"]
        self.assertIn("needs.check.outputs.verdict == 'verified'", gate)
        self.assertIn("vars.FLEET_PROD_ENABLED == 'true'", gate)
        self.assertIn("gh workflow run fleet-prod-promote.yml --ref main", gate)

    def test_a_workflow_run_is_taken_only_from_this_repositorys_main(self):
        gate = self.jobs("fleet-prod-promote.yml")["enabled"]
        for clause in ("github.event.workflow_run.head_repository.full_name == github.repository",
                       "github.event.workflow_run.head_branch == 'main'",
                       "github.event.workflow_run.conclusion == 'success'",
                       "github.event.workflow_run.event != 'pull_request'"):
            self.assertIn(clause, gate)
        self.assertIn("vars.FLEET_PROD_ENABLED", gate)
        self.assertNotIn("environment:", gate, "the off check runs without the prod environment")

    def test_no_event_value_reaches_a_shell_and_every_credential_is_in_the_prod_environment(self):
        for name in ("fleet-prod-promote.yml", "fleet-prod-rollback.yml", "fleet-prod-smoke.yml", "fleet-prod-renders-promote.yml"):
            for job, body in self.jobs(name).items():
                with self.subTest(workflow=name, job=job):
                    for run in self.run_blocks(body):
                        self.assertNotIn("${{ github.event", run)
                        self.assertNotRegex(run, r"\$\{\{ *(needs|steps|inputs|vars|secrets)\.")
                    if "secrets." in body:
                        self.assertIn("environment: fleet-prod-deploy", body)
                    self.assertNotIn("fleet-stage-deploy", body)
                    self.assertNotIn("cloudflare-deploy", body)

    def test_the_run_block_reader_sees_single_lines_and_blocks(self):
        body = "    steps:\n      - run: one ${{ x }}\n      - name: n\n        run: |\n          two\n          three\n        env:\n          A: b\n"
        self.assertEqual(self.run_blocks(body), ["one ${{ x }}", "          two\n          three"])
        self.assertGreater(sum(len(self.run_blocks(b)) for b in self.jobs("fleet-prod-promote.yml").values()), 8)

    def test_the_prod_role_never_pushes_and_the_staging_release_is_never_called(self):
        for name in ("fleet-prod-promote.yml", "fleet-prod-rollback.yml"):
            text = self.text(name)
            self.assertNotIn("docker push", text)
            self.assertNotRegex(text, r"publish\.py(?! --stack prod)")
            self.assertNotIn("RELEASE_GATE", text)

    def test_the_rollback_job_runs_on_a_failed_release_smoke_or_record_and_force_is_only_in_rollbacks(self):
        jobs = self.jobs("fleet-prod-promote.yml")
        self.assertIn("needs.release.result == 'failure'", jobs["rollback"])
        self.assertIn("needs.smoke.result != 'success'", jobs["rollback"])
        # A record that was not written would leave prod on a set its record does not describe.
        self.assertIn("needs.record.result != 'success'", jobs["rollback"])
        self.assertIn("needs: [candidate, release, smoke, record]", jobs["rollback"])
        self.assertIn("--force", jobs["rollback"])
        for job, body in jobs.items():
            if job != "rollback":
                self.assertNotIn("--force", body, job)
        self.assertIn("needs.smoke.result == 'success'", jobs["record"])

    def test_a_viewer_who_arrives_after_the_images_moved_delays_the_coordinator_and_does_not_undo_the_release(self):
        # 2026-12-27: a viewer came between the image step and the coordinator step. The coordinator answered held,
        # the step failed, and the rollback waited hours for prod to sleep and gave up, with prod on parts of both sets.
        body = self.jobs("fleet-prod-promote.yml")["release"]
        step = body.split("      - name: Coordinator\n", 1)[1].split("\n      - ", 1)[0]
        script = textwrap.dedent(step.split("        run: |\n", 1)[1])
        target = json.dumps({"coordinator": {"commit": "a" * 40, "digest": "sha256:" + "b" * 64}})
        for answers, code, calls, waits in (("3 3 0", 0, 3, 2), ("0", 0, 1, 0), ("3 1", 1, 2, 1), ("1", 1, 1, 0), ("3", 3, 1, 0)):
            with self.subTest(answers), tempfile.TemporaryDirectory() as tmp:
                tmp = Path(tmp)
                (tmp / "answers").write_text(answers.replace(" ", "\n") + "\n")
                (tmp / "python3").write_text('#!/bin/bash\necho call >> "$T/calls"\nrc=$(head -1 "$T/answers")\n'
                                             'sed -i 1d "$T/answers"\nexit "$rc"\n')
                (tmp / "sleep").write_text('#!/bin/bash\necho "$1" >> "$T/waits"\n')
                for name in ("python3", "sleep"):
                    (tmp / name).chmod(0o755)
                env = {"PATH": f"{tmp}:{os.environ['PATH']}", "T": str(tmp), "TARGET": target,
                       "WAIT_SECONDS": "0" if answers == "3" else "600"}
                done = subprocess.run(["bash", "--noprofile", "--norc", "-e", "-o", "pipefail", "-c", script],
                                      env=env, capture_output=True, text=True, timeout=60)
                count = lambda name: len((tmp / name).read_text().split()) if (tmp / name).exists() else 0
                self.assertEqual((done.returncode, count("calls"), count("waits")), (code, calls, waits), done.stderr)
        # The wait fits in the job and in its AWS session, with the job's 90 minutes of work beside it.
        wait = int(re.search(r'WAIT_SECONDS: "?(\d+)', step)[1])
        self.assertLessEqual(wait + 90 * 60, 60 * int(re.search(r"(?m)^    timeout-minutes: (\d+)$", body)[1]))
        self.assertLessEqual(wait + 90 * 60, int(re.search(r"role-duration-seconds: (\d+)", body)[1]))

    def test_every_component_rollback_is_attempted_whatever_failed_before_it(self):
        steps = {"fleet-prod-promote.yml": self.jobs("fleet-prod-promote.yml")["rollback"],
                 "fleet-prod-rollback.yml": self.jobs("fleet-prod-rollback.yml")["rollback"]}
        for name, body in steps.items():
            for step in ("Worker", "Coordinator", "Host and tile images"):
                with self.subTest(workflow=name, step=step):
                    block = body.split(f"      - name: {step}\n", 1)[1].split("\n      - ", 1)[0]
                    self.assertRegex(block, r"(?m)^        if: \$\{\{ !cancelled\(\)", "a failed rollback step skips this one")
        final = steps["fleet-prod-promote.yml"].split("      - name: The promotion failed\n", 1)[1]
        self.assertIn("if: ${{ always() }}", final)

    def test_no_runner_wait_falls_between_the_two_viewers(self):
        # The fleet sleeps 10 minutes after its last viewer leaves and terminates its GPU hosts;
        # a g4dn.metal counts against the account's G quota for about 15 minutes more while it
        # shuts down. With the IPv4 viewer first, the IPv6 job asked for a self-hosted runner
        # only when the IPv4 viewer had left, and waited 10.9 to 18.2 minutes for one in the five
        # IPv6 failures of 2026-11-21 to 11-28 (staging and prod). The fleet slept in between,
        # the IPv6 viewer woke it again inside its old host's shutdown, and EC2 refused the new
        # host (VcpuLimitExceeded) until after the smoke's 600 s wait: every fcvm tile was not
        # running. So the viewer on the self-hosted runner runs first, and the viewer on the
        # GitHub-hosted runner, which starts in seconds, follows it.
        for name in ("fleet-viewer-smoke.yml", "fleet-prod-smoke.yml"):
            with self.subTest(workflow=name):
                jobs = self.jobs(name)
                self.assertIn("runs-on: [self-hosted, Linux, ARM64]", jobs["ipv6"])
                self.assertIn("runs-on: ubuntu-24.04", jobs["ipv4"])
                self.assertNotRegex(jobs["ipv6"], r"(?m)^    needs:")
                self.assertRegex(jobs["ipv4"], r"(?m)^    needs: ipv6$")
                # The second viewer runs whatever the first found, as the IPv6 viewer did.
                self.assertIn("!cancelled()", jobs["ipv4"])

    def test_the_prod_smoke_is_both_families_with_the_unverified_probe_and_its_callers_pass_secrets(self):
        jobs = self.jobs("fleet-prod-smoke.yml")
        for job, family in (("ipv4", "v4"), ("ipv6", "v6")):
            self.assertIn(f"--target prod --unverified --family {family}", jobs[job])
            self.assertIn(f"--target prod --family {family}", jobs[job])
            self.assertIn("--broadcast", jobs[job])
            self.assertIn("vars.FLEET_PROD_ENABLED", jobs["ipv4"])
        self.assertIn("--single-family", jobs["ipv4"])
        for name in ("fleet-prod-promote.yml", "fleet-prod-rollback.yml"):
            callers = [b for b in self.jobs(name).values() if "fleet-prod-smoke.yml" in b]
            self.assertTrue(callers, name)
            for body in callers:
                self.assertRegex(body, r"(?m)^    secrets: inherit$")

    def test_the_test_files_the_coordinator_build_compiles_trigger_its_deploy(self):
        makefile = (HERE.parent.parent / "Makefile").read_text()
        target = makefile.split("\ntest-fleet-coordinator: cargo-target-link", 1)[1].split("\n\n", 1)[0]
        tests = re.findall(r"--test (\w+)", target)
        self.assertTrue(tests)
        patterns = re.findall(r"^      - '([^']+)'", self.text("fleet-coordinator-deploy.yml"), re.M)
        for test in tests:
            self.assertTrue(any(fnmatch.fnmatchcase(f"tests/{test}.rs", p) for p in patterns), test)

    def test_a_change_to_the_smoke_or_an_action_it_uses_runs_the_deploys_that_run_it(self):
        used = set(re.findall(r"uses: \./(?:fcvm/)?(\.github/actions/\S+)", self.text("fleet-viewer-smoke.yml")))
        self.assertTrue(used)
        for name in ("fleet-coordinator-deploy.yml", "fleet-web-deploy.yml"):
            patterns = re.findall(r"^      - '([^']+)'", self.text(name), re.M)
            for path in (".github/workflows/fleet-viewer-smoke.yml", *(f"{action}/action.yml" for action in sorted(used))):
                with self.subTest(workflow=name, path=path):
                    self.assertTrue(any(fnmatch.fnmatchcase(path, p) for p in patterns))


class ProdClassSmokeTests(unittest.TestCase):
    """fleet-prod-smoke.yml checks Pages and Starts on prod's own hosts, once prod has them and not before."""

    PAGES, STARTS = "vars.PROD_PAGES_HOST", "vars.PROD_STARTS_HOST"
    jobs, text, WORKFLOWS, run_blocks = ProdWorkflowTests.jobs, ProdWorkflowTests.text, ProdWorkflowTests.WORKFLOWS, staticmethod(ProdWorkflowTests.run_blocks)

    def steps(self, job):
        """Each named step of a prod smoke job, as (its condition, its command)."""
        found = {}
        for step in self.jobs("fleet-prod-smoke.yml")[job].split("\n      - ")[1:]:
            name = re.match(r"name: (.+)", step)
            if name:
                condition = re.search(r"(?m)^        if: (.+)$", step)
                command = re.search(r"stage-smoke\.py ([^|\n\\]+)", step)
                found[name[1]] = (condition and condition[1], command and command[1].strip())
        return found

    def test_each_family_checks_each_host_only_once_prod_has_its_class(self):
        for job, family, label in (("ipv4", "v4 --single-family", "IPv4"), ("ipv6", "v6", "IPv6")):
            steps = self.steps(job)
            self.assertEqual(steps[f"Pages on its own host over {label}"],
                             (f"{self.PAGES} == 'true' && !contains(inputs.unproven, 'renders')", f"--target prod --family {family} --modes pages"))
            self.assertEqual(steps[f"Starts on its own host over {label}"],
                             (f"{self.STARTS} == 'true' && !contains(inputs.unproven, 'starts')", f"--target prod --family {family} --starts-host --require-starts-class --gpu-board-on-shortage"))
            # The modes the GPU hosts serve do not wait for either variable, and a run of the classes alone leaves them out.
            self.assertEqual(steps[f"Every mode and the broadcast over {label}"][0], "inputs.scope != 'classes'")
            self.assertEqual(steps[f"The page at fcvm.dev over {label}"][0], "vars.PROD_SITE_LIVE == 'true' && inputs.scope != 'classes'")
            # A run asked for the classes alone cannot pass without having checked one.
            self.assertEqual(steps["A run of the classes alone checked one"][0],
                             "${{ inputs.scope == 'classes' && %s != 'true' && %s != 'true' }}" % (self.PAGES, self.STARTS))
        script = [b for b in self.run_blocks(self.jobs("fleet-prod-smoke.yml")["ipv4"]) if "checked nothing" in b]
        self.assertEqual(len(script), 1)
        self.assertNotEqual(subprocess.run(["bash", "-c", textwrap.dedent(script[0])], capture_output=True).returncode, 0)

    def test_the_arguments_of_both_steps_are_ones_the_smoke_takes(self):
        for job in ("ipv4", "ipv6"):
            own = [command for name, (_, command) in self.steps(job).items() if "own host" in name]
            self.assertEqual(len(own), 2)
            for command in own:
                args = smoke.arguments(command.split())
                self.assertEqual((args["target"], args["single"]), ("prod", job == "ipv4"))

    def test_the_failing_checks_of_every_step_reach_the_summary(self):
        # The class steps append to the file the summary reads; without -a the last would hide the others.
        for job in ("ipv4", "ipv6"):
            body = self.jobs("fleet-prod-smoke.yml")[job]
            writes = re.findall(r"\| tee (-a )?\"\$RUNNER_TEMP/(\w+)\.jsonl\"", body)
            self.assertEqual(writes, [("", "smoke"), ("-a ", "smoke"), ("", "starts")])
            self.assertIn('cat "$RUNNER_TEMP/starts.jsonl" >> "$RUNNER_TEMP/smoke.jsonl"', body)

    def test_the_run_says_whether_the_starts_host_was_checked(self):
        passed = {"family": "v4", "startsOwnHost": "passed"}
        absent = {"family": "v4", "startsOwnHost": "not run", "ec2Refused": ["SpotMaxPriceTooLow"], "gpuBoard": "passed",
                  "reason": "EC2 had none, so the host was not checked"}
        for job in ("ipv4", "ipv6"):
            body = self.jobs("fleet-prod-smoke.yml")[job]
            self.assertIn("starts_host: ${{ steps.starts.outputs.host }}", body)
            [script] = [b for b in self.run_blocks(body) if "startsOwnHost" in b]
            for lines, host, summary in (([{"ok": True}, passed], "passed", ""), ([{"ok": True}, absent], "not run", "NOT checked"),
                                         ([{"ok": False}], "", ""), (None, None, "")):
                with self.subTest(job=job, lines=lines), tempfile.TemporaryDirectory() as tmp:
                    if lines is not None:
                        Path(tmp, "starts.jsonl").write_text("".join(json.dumps(l) + "\n" for l in lines))
                    Path(tmp, "smoke.jsonl").write_text("{}\n")
                    out = subprocess.run(["bash", "-e", "-c", textwrap.dedent(script)], capture_output=True, text=True, env={
                        "PATH": os.environ["PATH"], "RUNNER_TEMP": tmp, "GITHUB_OUTPUT": tmp + "/out", "GITHUB_STEP_SUMMARY": tmp + "/summary"})
                    self.assertEqual(out.returncode, 0, out.stderr)
                    read = lambda name: Path(tmp, name).read_text() if Path(tmp, name).exists() else ""
                    self.assertEqual(read("out"), "" if host is None else f"host={host}\n")
                    self.assertEqual(summary in read("summary"), True)
                    self.assertEqual(bool(read("summary")), bool(summary))
                    self.assertEqual(len(read("smoke.jsonl").splitlines()), 1 + len(lines or []))
                    if summary:
                        self.assertIn("SpotMaxPriceTooLow", read("summary"))
                        self.assertIn("was NOT checked", out.stdout)
        text = self.text("fleet-prod-smoke.yml")
        for family, job in (("v4", "ipv4"), ("v6", "ipv6")):
            for kind in ("pages", "starts"):
                self.assertIn(f"      {kind}_{family}:\n        value: ${{{{ jobs.{job}.outputs.{kind}_host }}}}\n", text)

    def test_a_promotion_of_the_pair_runs_every_check_but_a_class_not_yet_proven(self):
        for name in ("fleet-prod-promote.yml", "fleet-prod-rollback.yml"):
            self.assertNotIn("scope:", self.jobs(name)["smoke"])
        promote = self.jobs("fleet-prod-promote.yml")
        self.assertIn("    with:\n      unproven: ${{ needs.candidate.outputs.unproven }}\n", promote["smoke"])
        self.assertIn("needs: [candidate, release]\n", promote["smoke"])
        self.assertIn("      unproven: ${{ steps.decide.outputs.unproven }}\n", promote["candidate"])
        for name in ("PROD_PAGES_HOST", "PROD_STARTS_HOST"):
            self.assertIn("%s: ${{ vars.%s }}" % (name, name), promote["candidate"])
        for name in ("fleet-prod-renders-promote.yml", "fleet-prod-rollback.yml"):
            self.assertNotIn("unproven", self.jobs(name)["smoke"])
        for job in ("ipv4", "ipv6"):
            self.assertIn("      pages_host: ${{ steps.pages.outcome }}\n", self.jobs("fleet-prod-smoke.yml")[job])
            self.assertRegex(self.jobs("fleet-prod-smoke.yml")[job], r"- name: Pages on its own host over IPv.\n        id: pages\n")
        on = self.text("fleet-prod-smoke.yml").split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertEqual(on.count("default: all"), 2)


class ProdRendersDecideTests(unittest.TestCase):
    """prod_release.py renders-*: which renders release goes to prod, and when nothing does."""

    OLD, NEW, NONE = {"generation": 5, "build_id": "r:5"}, {"generation": 6, "build_id": "r:6"}, {"generation": 0, "build_id": ""}

    def setUp(self):
        env = patch.dict(os.environ, {"IMAGE_RELEASE": "fcvm-fleet-ami-prod-release", "PROD_PAGES_HOST": "true", "PROD_STARTS_HOST": "true"})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("GITHUB_OUTPUT", None)
        self.status = {"status": "ok", "stage": self.NEW, "stage_on_release": True, "prod": self.OLD, "previous": self.NONE,
                       "smoked": ["renders", "starts"], "asleep": True, "reason": None}
        self.calls = []
        def invoke(function, payload):
            self.calls.append((function, payload["action"]))
            return self.status if payload["action"] == "renders-status" else self.answer
        p = patch.object(prod.publish, "invoke", invoke)
        p.start()
        self.addCleanup(p.stop)

    def run_main(self, *argv):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = prod.main(list(argv))
        return code, out.getvalue()

    def decide(self, request="new"):
        code, out = self.run_main("renders-decide", request)
        self.assertEqual(code, 0, out)
        return dict(line.split("=", 1) for line in out.splitlines() if re.match(r"[a-z]+=", line)), out

    def test_a_new_release_that_every_staging_host_runs_is_promoted(self):
        values, _ = self.decide()
        self.assertEqual((values["action"], json.loads(values["receipt"]), json.loads(values["prior"]), values["classes"]),
                         ("promote", self.NEW, self.OLD, "true"))
        self.assertEqual(self.calls, [("fcvm-fleet-ami-prod-release", "renders-status")])
        # The first promotion: no class in prod yet, so prod's smoke would have nothing to check.
        os.environ.update(PROD_PAGES_HOST="false", PROD_STARTS_HOST="false")
        self.status["prod"], self.status["previous"] = self.NONE, {"generation": None, "build_id": None}
        self.assertEqual({k: self.decide()[0][k] for k in ("action", "classes")}, {"action": "promote", "classes": "false"})
        # Either class is enough.
        os.environ["PROD_STARTS_HOST"] = "true"
        self.assertEqual(self.decide()[0]["classes"], "true")

    def test_nothing_is_promoted_without_a_reason_to_or_a_way_to_prove_it(self):
        for name, change, why in (
                ("an old staging host", {"stage_on_release": False}, "earlier image"), ("an unreadable answer", {"stage_on_release": None}, "earlier image"),
                ("already there", {"prod": self.NEW, "previous": self.OLD}, "already runs"), ("no staging release", {"stage": self.NONE}, "no renders release"),
                ("returned from it", {"previous": self.NEW}, "was returned from")):
            with self.subTest(name):
                with patch.dict(self.status, change):
                    values, out = self.decide()
                    self.assertEqual(values, {"action": "none"})
                    self.assertIn(why, out)
        with patch.dict(self.status, {"previous": self.NEW}):
            self.assertEqual(self.decide("again")[0]["action"], "promote")
        with patch.dict(self.status, {"stage_on_release": False}):
            self.assertEqual(self.decide("again")[0]["action"], "none")

    def test_before_prod_has_the_track_nothing_is_asked_and_afterwards_a_refusal_fails(self):
        for value in (None, ""):
            with self.subTest(value=value):
                os.environ.pop("PROD_PAGES_HOST", None) if value is None else os.environ.update(PROD_PAGES_HOST=value)
                self.assertEqual(self.decide()[0], {"action": "none"})
        self.assertEqual(self.calls, [])
        os.environ["PROD_PAGES_HOST"] = "false"
        self.status = {"status": "refused", "reason": "x"}
        self.assertEqual(self.run_main("renders-decide", "new")[0], 1)
        for argv in (("renders-decide",), ("renders-decide", "x"), ("renders-decide", ""), ("renders-decide", "check")):
            self.assertEqual(self.run_main(*argv)[0], 1)

    def test_a_check_smokes_what_prod_runs_whatever_staging_runs(self):
        values, _ = self.decide("check")
        self.assertEqual((values["action"], json.loads(values["receipt"]), values["classes"]), ("check", self.OLD, "true"))
        os.environ["PROD_STARTS_HOST"] = "false"
        self.assertEqual(self.decide("check")[0]["classes"], "true")
        os.environ["PROD_PAGES_HOST"] = "false"
        self.assertEqual(self.run_main("renders-decide", "check")[0], 1)
        os.environ["PROD_PAGES_HOST"], self.status["prod"] = "true", self.NONE
        self.assertEqual(self.run_main("renders-decide", "check")[0], 1)

    def test_a_release_prods_smoke_has_not_passed_on_is_checked_before_anything_else(self):
        # Classes just created, a run cancelled in its smoke, or no Starts host to check: the next run does not end green
        # on "prod already runs staging's release", nor promote another first.
        for smoked, pages, starts, action in ((["renders", "starts"], "true", "true", "promote"), ([], "true", "true", "check"),
                                              (["renders"], "true", "true", "check"), (["renders"], "true", "false", "promote"),
                                              ([], "false", "true", "check"), (["starts"], "false", "true", "promote"),
                                              ([], "false", "false", "promote")):
            with self.subTest(smoked=smoked, pages=pages, starts=starts):
                os.environ.update(PROD_PAGES_HOST=pages, PROD_STARTS_HOST=starts)
                with patch.dict(self.status, smoked=smoked):
                    values, _ = self.decide()
                    self.assertEqual(values["action"], action)
                    if action == "check":
                        self.assertEqual((json.loads(values["receipt"]), values["classes"]), (self.OLD, "true"))
                        for change in ({"stage": self.OLD}, {"previous": self.NEW}, {"stage_on_release": False}):
                            with patch.dict(self.status, change):
                                self.assertEqual(self.decide()[0]["action"], "check")
                        # By hand, a new release can still go past one that fails its check.
                        self.assertEqual(self.decide("again")[0]["action"], "promote")
        # Nothing promoted yet: there is no release to check.
        with patch.dict(self.status, prod=self.NONE, smoked=[]):
            os.environ.update(PROD_PAGES_HOST="true")
            self.assertEqual(self.decide()[0]["action"], "promote")

    def test_a_scheduled_renders_run_waits_an_hour_for_prod_to_sleep_and_one_by_hand_the_whole_hold(self):
        self.status["asleep"] = False
        for event, minutes in (("schedule", 60), ("workflow_dispatch", 350)):
            clock = [0.0]
            def sleep(seconds): clock[0] += seconds
            with self.subTest(event=event), patch.dict(os.environ, GITHUB_EVENT_NAME=event):
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertFalse(prod.renders_hold(clock=lambda: clock[0], sleep=sleep))
            self.assertEqual(clock[0], minutes * 60)

    def test_only_what_both_families_checked_is_recorded_and_the_rest_fails_the_run(self):
        sent = []
        self.answer = {"status": "recorded"}
        def record(*results):
            sent.clear()
            with patch.object(prod.publish, "invoke", lambda f, payload: sent.append(payload) or self.answer):
                return self.run_main("renders-record", json.dumps(self.OLD), *results)
        ok = ("success", "success")
        for results, classes, code in (((*ok, "passed", "passed"), ["renders", "starts"], 0), ((*ok, "not run", "passed"), ["renders"], 1),
                                       ((*ok, "passed", "not run"), ["renders"], 1), ((*ok, "", ""), ["renders"], 1),
                                       (("success", "skipped", "passed", "passed"), ["starts"], 1), (("", "", "", ""), None, 1)):
            with self.subTest(results=results):
                got, out = record(*results)
                self.assertEqual(got, code, out)
                self.assertEqual(sent, [] if classes is None else [{"action": "record-renders", "receipt": self.OLD, "classes": classes}])
                self.assertEqual("release 5 is NOT verified on prod" in out, code == 1)
        os.environ["PROD_STARTS_HOST"] = "false"
        self.assertEqual(record(*ok, "", "")[0], 0)
        self.answer = {"status": "refused", "reason": "x"}
        self.assertEqual(record(*ok, "", "")[0], 1)

    def test_a_pair_promotion_leaves_the_first_check_of_a_class_to_the_renders_promotion(self):
        for smoked, left in ((["renders", "starts"], []), (["renders"], ["starts"]), ([], ["renders", "starts"])):
            with self.subTest(smoked=smoked), patch.dict(self.status, smoked=smoked), contextlib.redirect_stdout(io.StringIO()) as out:
                # Whether the class exists now does not matter: it may by the time the smoke runs.
                for on in ("true", "false"):
                    os.environ.update(PROD_PAGES_HOST=on, PROD_STARTS_HOST=on)
                    self.assertEqual(prod.unproven(), left)
        # A renders track that is not there, or cannot say, never stops the pair, and never counts as proof.
        def fails(function, payload): raise RuntimeError("private text")
        for invoke in (lambda *a: {"status": "refused", "reason": "x"}, lambda *a: {"status": "ok"}, lambda *a: None, fails):
            with self.subTest(invoke=invoke), patch.object(prod.publish, "invoke", invoke), \
                    contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(prod.unproven(), ["renders", "starts"])
                self.assertIn("::warning::", out.getvalue())
                self.assertNotIn("private text", out.getvalue())
        self.calls.clear()
        del os.environ["PROD_PAGES_HOST"]
        self.assertEqual((prod.unproven(), self.calls), (["renders", "starts"], []))
        with patch.object(prod, "decide", lambda: ({}, {}, {"image": True, "coordinator": True, "web": True}, None)):
            self.assertIn("unproven=renders,starts\n", self.run_main("decide")[1])

    def test_going_back_names_the_release_before_and_refuses_without_one(self):
        self.assertEqual(self.run_main("renders-decide", "back")[0], 1)
        self.status.update(prod=self.NEW, previous=self.OLD)
        values, _ = self.decide("back")
        self.assertEqual((values["action"], json.loads(values["receipt"]), json.loads(values["prior"])), ("return", self.NEW, self.OLD))

    def test_a_second_back_does_not_go_forward_to_the_release_prod_was_returned_from(self):
        # What the first `back` leaves: the release it left is the one before.
        self.status.update(prod=self.OLD, previous=self.NEW)
        code, out = self.run_main("renders-decide", "back")
        self.assertEqual(code, 1, out)
        self.assertNotIn("action=return", out)
        self.assertIn("already returned", out)

    def test_the_renders_steps_ask_for_the_renders_actions_only(self):
        self.answer = {"status": "promoted", **self.NEW}
        self.assertEqual(self.run_main("renders-promote", json.dumps(self.NEW))[0], 0)
        self.answer = {"status": "held", "reason": "staging-runs-another-image"}
        self.assertEqual(self.run_main("renders-promote", json.dumps(self.NEW))[0], prod.HELD)
        with patch.object(prod, "HOLD_SECONDS", 0):  # one question, no wait
            self.assertIn("free=true", self.run_main("renders-hold")[1])
        self.status["prod"], self.answer = self.NEW, {"status": "rolled_back", **self.OLD}
        self.assertEqual(self.run_main("renders-rollback", json.dumps(self.NEW), json.dumps(self.OLD))[0], 0)
        self.assertEqual({action for _, action in self.calls}, {"renders-status", "promote-renders", "rollback-renders"})


class ProdTurnTests(unittest.TestCase):
    """prod_release.py enabled: whether a promotion that got its turn in the group goes on, or ends for a waiting run."""

    PAIR, RENDERS, ROLLBACK = "fleet-prod-promote.yml", "fleet-prod-renders-promote.yml", "fleet-prod-rollback.yml"
    BACK = "Fleet prod renders promote (back)"

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.summary = Path(folder.name) / "summary"
        env = patch.dict(os.environ, {"ENABLED": "true", "GITHUB_REPOSITORY": "ejc3/fcvm", "GH_TOKEN": "t", "GITHUB_RUN_NUMBER": "40",
                                      "GITHUB_EVENT_NAME": "schedule", "GITHUB_ACTOR": "someone", "GITHUB_STEP_SUMMARY": str(self.summary)})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("GITHUB_OUTPUT", None)

    def ask(self, workflow, listed, fails=()):
        """The first job's answer, with these runs listed as (workflow, number, status, title)."""
        self.asked = []
        self.summary.write_text("")
        def api(path):
            name = path.split("/")[2]
            self.asked.append(name)
            if name in fails:
                raise OSError("private text")
            return {"workflow_runs": [{"id": n, "run_number": n, "status": status, "display_title": title, "event": "schedule",
                                       "head_branch": "main", "head_sha": "a" * 40, "head_repository": {"full_name": "ejc3/fcvm"}}
                                      for w, n, status, title in listed if w == name]}
        out = io.StringIO()
        with patch.object(prod, "api", api), contextlib.redirect_stdout(out):
            self.assertEqual(prod.main(["enabled", workflow]), 0, out.getvalue())
        self.assertNotIn("private text", out.getvalue())
        return re.search(r"^run=(.*)$", out.getvalue(), re.M)[1], out.getvalue()

    def test_an_automatic_run_ends_for_a_waiting_rollback_or_a_newer_run_of_its_own(self):
        mine = [(self.PAIR, 40, "in_progress", "x"), (self.RENDERS, 40, "in_progress", "x")]
        for workflow in (self.PAIR, self.RENDERS):
            other = self.RENDERS if workflow == self.PAIR else self.PAIR
            for listed, run in (([], "true"),
                                ([(self.ROLLBACK, 3, "pending", "x")], "false"), ([(self.ROLLBACK, 3, "queued", "x")], "false"),
                                # The run that just let go of the group may still read in progress.
                                ([(self.ROLLBACK, 3, "in_progress", "x"), (self.ROLLBACK, 2, "completed", "x")], "true"),
                                ([(self.RENDERS, 39, "pending", self.BACK)], "false"), ([(self.RENDERS, 38, "completed", self.BACK)], "true"),
                                ([(workflow, 41, "pending", "x")], "false"), ([(workflow, 39, "pending", "x")], "true"),
                                ([(workflow, 41, "completed", "x")], "true"), ([(other, 99, "pending", "x")], "true")):
                with self.subTest(workflow=workflow, listed=listed):
                    got, out = self.ask(workflow, mine + listed)
                    self.assertEqual(got, run)
                    self.assertEqual("superseded" in self.summary.read_text().lower(), run == "false")
                    # Asked once, never polled.
                    self.assertEqual(len(self.asked), len(set(self.asked)))

    def test_only_a_run_someone_dispatched_is_never_dropped(self):
        waiting = [(self.ROLLBACK, 3, "pending", "x"), (self.PAIR, 41, "pending", "x")]
        for event, actor, run in (("workflow_dispatch", "someone", "true"), ("workflow_run", "someone", "false"), ("schedule", "someone", "false"),
                                  # The image release gate's dispatch (fleet-release-gate.yml, promote).
                                  ("workflow_dispatch", "github-actions[bot]", "false")):
            with self.subTest(event=event, actor=actor), patch.dict(os.environ, GITHUB_EVENT_NAME=event, GITHUB_ACTOR=actor):
                self.assertEqual(self.ask(self.PAIR, waiting)[0], run)
                self.assertEqual(bool(self.asked), run == "false")

    def test_a_question_that_gets_no_answer_does_not_stop_the_promotion(self):
        got, out = self.ask(self.PAIR, [], fails=(self.ROLLBACK, self.RENDERS, self.PAIR))
        self.assertEqual(got, "true")
        self.assertIn("::warning::", out)
        # A stack that is off asks nothing.
        with patch.dict(os.environ, ENABLED="false"):
            self.assertEqual((self.ask(self.PAIR, [(self.ROLLBACK, 3, "pending", "x")])[0], self.asked), ("false", []))

    def test_both_workflows_ask_in_their_first_job_and_start_nothing_when_superseded(self):
        for name in (self.PAIR, self.RENDERS):
            jobs = ProdWorkflowTests.jobs(self, name)
            first = jobs["enabled"]
            self.assertIn(f"run: python3 -B fleet/coord/prod_release.py enabled {name}\n", first)
            self.assertIn("          GH_TOKEN: ${{ github.token }}\n", first)
            self.assertIn("    permissions:\n      contents: read\n      actions: read\n    outputs:\n", first)
            self.assertNotIn("environment:", first)
            second = jobs["candidate" if name == self.PAIR else "decide"]
            self.assertIn("    needs: enabled\n    if: needs.enabled.outputs.run == 'true'\n", second)
            for job, body in jobs.items():
                if job not in ("enabled", "candidate", "decide"):
                    self.assertRegex(body, r"(?m)^    needs: (\[)?(candidate|decide)\b|^    needs: hold$", job)
        # A `back` shows in the run's name, which is all the list of runs says about a request.
        self.assertIn("\nrun-name: Fleet prod renders promote (${{ inputs.request || 'new' }})\n", self.text(self.RENDERS))
        self.assertEqual(prod.RENDERS_BACK, self.BACK)

    text, WORKFLOWS = ProdWorkflowTests.text, ProdWorkflowTests.WORKFLOWS


class ProdRendersWorkflowTests(unittest.TestCase):
    """fleet-prod-renders-promote.yml: no renders image reaches prod before both of staging's smokes passed on it."""

    NAME = "fleet-prod-renders-promote.yml"
    jobs, text, WORKFLOWS = ProdWorkflowTests.jobs, ProdWorkflowTests.text, ProdWorkflowTests.WORKFLOWS

    def setUp(self):
        self.job = self.jobs(self.NAME)

    def test_the_release_needs_both_smokes_and_a_sleeping_prod(self):
        self.assertIn("uses: ./.github/workflows/fleet-pages-smoke.yml", self.job["stage-pages"])
        self.assertIn("uses: ./.github/workflows/fleet-starts-smoke.yml", self.job["stage-starts"])
        self.assertIn("      require_class: true\n", self.job["stage-starts"])
        # The Starts smoke waits for Pages' (its jobs share a group), and both for the decision they prove.
        self.assertIn("needs: decide\n", self.job["stage-pages"])
        self.assertIn("needs: [decide, stage-pages]", self.job["stage-starts"])
        self.assertIn("if: needs.decide.outputs.action == 'promote' && needs.stage-pages.result == 'success' && needs.stage-starts.result == 'success'",
                      self.job["hold"])
        self.assertIn("if: needs.hold.outputs.free == 'true'", self.job["release"])
        promotes = [j for j, body in self.job.items() if "renders-promote \"" in body]
        self.assertEqual(promotes, ["release"])
        for job in ("stage-pages", "stage-starts", "smoke"):
            self.assertRegex(self.job[job], r"(?m)^    secrets: inherit$")

    def test_prods_smoke_checks_the_classes_alone_and_only_once_there_is_one(self):
        self.assertIn("uses: ./.github/workflows/fleet-prod-smoke.yml\n    with:\n      scope: classes\n", self.job["smoke"])
        self.assertIn("needs.decide.outputs.classes == 'true'", self.job["smoke"])

    def returns(self, job="return", **results):
        """Whether the job runs, from its own condition with these results."""
        condition = re.search(r"if: (?:>-\n\s+)?\$\{\{ (.*?) \}\}\n", self.job[job], re.S)[1]
        values = {"needs.decide.outputs.action": "promote", "needs.decide.outputs.classes": "true", "needs.release.result": "success",
                  "needs.release.outputs.held": "", "needs.smoke.result": "success"}
        values.update({"needs." + k.replace("__", "."): v for k, v in results.items()})
        expression = condition.replace("always()", "True").replace("!cancelled()", "True").replace("&&", " and ").replace("||", " or ")
        for name in sorted(values, key=len, reverse=True):
            expression = expression.replace(name, repr(values[name]))
        self.assertNotIn("needs.", expression)
        return eval(re.sub(r"\s+", " ", expression))

    def test_prod_returns_after_a_failed_release_or_smoke_and_not_after_a_held_one(self):
        self.assertFalse(self.returns())
        self.assertTrue(self.returns(release__result="failure", smoke__result="skipped"))
        self.assertTrue(self.returns(smoke__result="failure"))
        self.assertTrue(self.returns(smoke__result="cancelled"))
        self.assertFalse(self.returns(release__outputs__held="true", smoke__result="skipped"))
        # Prod slept for no part of the hold, or staging's smokes failed: nothing was released.
        self.assertFalse(self.returns(release__result="skipped", smoke__result="skipped"))
        # The first promotion: no class in prod, no smoke.
        self.assertFalse(self.returns(decide__outputs__classes="false", smoke__result="skipped"))
        self.assertFalse(self.returns(decide__outputs__action="none", release__result="skipped", smoke__result="skipped"))
        self.assertTrue(self.returns(decide__outputs__action="return", release__result="skipped", smoke__result="skipped"))

    def test_what_prods_smoke_checked_is_recorded_and_never_returns_prod(self):
        record = self.job["record"]
        self.assertTrue(self.returns("record"))
        self.assertFalse(self.returns("record", smoke__result="failure"))
        self.assertFalse(self.returns("record", smoke__result="skipped"))
        for name in ("pages_v4", "pages_v6", "starts_v4", "starts_v6"):
            self.assertIn("%s: ${{ needs.smoke.outputs.%s }}" % (name.upper(), name), record)
        [command] = ProdWorkflowTests.run_blocks(record)
        self.assertEqual(command, 'python3 -B fleet/coord/prod_release.py renders-record "$RECEIPT" "$PAGES_V4" "$PAGES_V6" "$STARTS_V4" "$STARTS_V6"')
        # The run fails there, and prod keeps the image: the return reads the smoke, never this job.
        self.assertIn("needs: [decide, release, smoke]\n", self.job["return"])
        self.assertFalse(self.returns())

    def test_a_check_runs_the_smoke_alone(self):
        check = {"decide__outputs__action": "check", "release__result": "skipped"}
        self.assertTrue(self.returns("smoke", **check))
        self.assertFalse(self.returns("return", **check, smoke__result="failure"))
        for results in ({"release__result": "failure"}, {"release__result": "skipped"}, {"release__outputs__held": "true"},
                        {"decide__outputs__classes": "false"}):
            self.assertFalse(self.returns("smoke", **results), results)
        self.assertTrue(self.returns("smoke"))
        for job in ("stage-pages", "stage-starts", "hold"):
            self.assertIn("needs.decide.outputs.action == 'promote'", self.job[job])

    def test_the_two_promotions_and_the_rollback_run_one_at_a_time_and_none_is_dropped(self):
        # The whole run holds the group, so neither promotion releases between the other's release and its smoke's
        # verdict. Every member needs queue: max: with GitHub's default, one that starts to wait cancels the one waiting.
        members = [p.name for p in self.WORKFLOWS.glob("*.yml") if "group: fleet-prod-release\n" in p.read_text()]
        self.assertEqual(sorted(members), ["fleet-prod-promote.yml", "fleet-prod-renders-promote.yml", "fleet-prod-rollback.yml"])
        for name in members:
            top, jobs = self.text(name).split("\njobs:\n", 1)
            self.assertIn("\nconcurrency:\n  group: fleet-prod-release\n  cancel-in-progress: false\n  queue: max\n", top, name)
            # No job waits for the group its own run holds, nor for another run of a member.
            self.assertNotIn("group: fleet-prod-release\n", jobs, name)
        for name in ("fleet-prod-smoke.yml", "fleet-pages-smoke.yml", "fleet-starts-smoke.yml"):
            self.assertNotIn("fleet-prod-release", self.text(name), name)

    def test_it_is_never_run_for_a_pull_request_and_never_changes_prod_during_a_smoke(self):
        top = self.text(self.NAME).split("\njobs:\n", 1)[0]
        self.assertNotIn("pull_request", top)
        for job in ("release", "return"):
            self.assertIn("group: fleet-prod-viewer-smoke\n      cancel-in-progress: false\n      queue: max", self.job[job])
        self.assertNotIn("concurrency:", self.job["hold"], "a hold of hours would block every prod smoke")
        self.assertIn("vars.FLEET_PROD_ENABLED", self.job["enabled"])
        self.assertIn("github.ref == 'refs/heads/main'", self.job["enabled"])

    def test_no_other_workflow_moves_prods_renders_image(self):
        for path in self.WORKFLOWS.glob("*.yml"):
            if path.name != self.NAME:
                self.assertNotRegex(path.read_text(), r"renders-(promote|rollback) \"", path.name)


class NoBroadcastAnswerTest(unittest.TestCase):
    """A playback request that brings no broadcast URL names what /live answered (#1988: a prod
    promotion failed on "no broadcast to play" with nothing to say why)."""

    def test_each_answer_is_told_apart(self):
        self.assertEqual(smoke.no_broadcast_answer(None, ["a fresh playback token at most every 2 s"]), "error")
        self.assertEqual(smoke.no_broadcast_answer({"type": "admission", "broadcast": None}, ["x"]), "error")
        self.assertEqual(smoke.no_broadcast_answer(None, []), "silent")
        self.assertEqual(smoke.no_broadcast_answer({"type": "admission", "broadcast": None}, []), "no token")
        self.assertEqual(smoke.no_broadcast_answer({"type": "admission"}, []), "no token")
        self.assertEqual(smoke.no_broadcast_answer({"type": "admission", "broadcast": {"value": ""}}, []), "empty")

    def test_each_answer_has_its_own_printed_message_and_errors_are_recorded(self):
        source = (HERE / "stage-smoke.py").read_text()
        step = source.split('step("broadcast: a fresh playback token")', 1)[1].split("prove_broadcast(", 1)[0]
        self.assertIn("why = no_broadcast_answer(answered, errors[errors_before:])", step)
        messages = [m for m in smoke.own_messages() if m.startswith("no broadcast to play: ")]
        self.assertEqual(len(messages), 4)
        for m in messages:
            self.assertIn(f'raise AssertionError("{m}")', step)
            self.assertEqual(smoke.describe(AssertionError(m)), m)
        take = source.split("        def take(message):", 1)[1].split("        def reopen(", 1)[0]
        self.assertIn('elif message.get("type") == "error":\n                errors.append(message.get("reason"))', take)


class StartsHostTests(unittest.TestCase):
    """fleet-starts-smoke.yml: staging's own Starts host, seen as a viewer that says it shows Starts
    mode (`starts: true`), over each family, with the rate the host exists for counted from the tick
    records themselves."""

    FIRST = 1_800_000_000
    WARM, WINDOW = 3, 5

    @staticmethod
    def keyframe():
        return b"FSTR" + bytes([1, 1, 0, 0]) + struct.pack("<QQHHHH", 1, 1000, 40, 25, 0, 0) + bytes(40 * 25 * 4)

    @staticmethod
    def record(flags=1, ready_us=10_000):
        # Started 100 ms before the frame, ready after ready_us, pinged and ponged 5 ms each.
        return struct.pack("<HBBBBBBIIiIIIIII", 0, 10, 20, 30, 48, 0, flags, 1, 1, -100_000, ready_us, 5000, 5000, 0, 1, 1)

    def tick(self, sec, records):
        return b"FSTR" + bytes([1, 0, 0, 0]) + struct.pack("<QQH", 2, sec * 1_000_000 + 500_000, len(records)) + b"".join(records)

    @staticmethod
    def summary(sec, verified, failed=0):
        return (b"FSTR" + bytes([1, 2, 0, 0]) + struct.pack("<QQ", 3, 0)
                + struct.pack("<QIIIIIiiQHH", sec, verified, failed, 1, 1, 1, 0, 0, 0, 1, 0))

    def stream(self, per_second, seconds=None, summaries=None, flags=None, ready=None):
        """A keyframe, the sync reply, then `seconds` seconds of ticks each followed by its summary.
        `summaries[i]` replaces the verified count of second i's summary; `flags[i]` the flags of its
        first record; `ready[i]` the ready time of every record in second i."""
        seconds = seconds if seconds is not None else self.WARM + self.WINDOW
        out = [(2, self.keyframe()), (1, json.dumps({"type": "sync_reply", "id": 1, "t_client_ms": 0, "t_coord_ms": 1}).encode())]
        for i in range(seconds):
            sec = self.FIRST + i
            records = [self.record(ready_us=(ready or {}).get(i, 10_000)) for _ in range(per_second)]
            if flags and i in flags:
                records[0] = self.record(flags=flags[i])
            out.append((2, self.tick(sec, records)))
            counted = sum(1 for r in records if r[7] & 1 and not r[7] & 16)
            out.append((2, self.summary(sec, (summaries or {}).get(i, counted))))
        return out

    def prove(self, frames, **kw):
        class Conn:
            def __init__(self):
                self.frames, self.sent = list(frames), []
            def send(self, message):
                self.sent.append(message)
            def message(self, deadline):
                if not self.frames:
                    raise TimeoutError()
                return self.frames.pop(0)
        probe = smoke.Probe("starts", "starts-host", "v4")
        conn = Conn()
        kw.setdefault("warm", self.WARM)
        kw.setdefault("seconds", self.WINDOW)
        try:
            return smoke.prove_starts_rate(conn, time.monotonic() + 60, probe, **kw), probe, None
        except Exception as error:
            return None, probe, error

    def test_a_stream_at_the_rate_passes_and_reports_what_it_counted(self):
        detail, probe, error = self.prove(self.stream(1100))
        self.assertIsNone(error)
        self.assertEqual(detail["meanPerS"], 1100)
        self.assertEqual(detail["lowestPerS"], 1100)
        self.assertEqual(detail["secondsMeasured"], self.WINDOW)
        self.assertEqual((detail["readyP50Ms"], detail["readyP90Ms"]), (10.0, 10.0))

    def test_the_rate_probe_selects_ping_on_a_host_that_starts_in_show(self):
        # The host's default board is Show, where only the tiles a scene changes start VMs: the
        # rate is Ping's, so the probe asks for Ping itself. A host already in Ping ignores it.
        show, ping = self.stream(20), self.stream(1100)

        class Host:
            def __init__(self):
                self.frames, self.sent = list(show), []
            def send(self, message):
                self.sent.append(message)
                if message == {"type": "mode", "mode": "ping"}:
                    self.frames = list(ping)
            def message(self, deadline):
                if not self.frames:
                    raise TimeoutError()
                return self.frames.pop(0)

        host = Host()
        detail = smoke.prove_starts_rate(host, time.monotonic() + 60, smoke.Probe("starts", "starts-host", "v4"),
                                         warm=self.WARM, seconds=self.WINDOW)
        self.assertEqual(detail["meanPerS"], 1100)
        self.assertIn({"type": "mode", "mode": "ping"}, host.sent)

    def test_the_rate_probe_puts_the_board_back_as_it_found_it(self):
        # The board is shared: a probe that left it in Ping would leave every viewer there.
        show = b"FSTR" + bytes([1, 1, 2, 0]) + struct.pack("<QQHHHH", 1, 1000, 40, 25, 0, 1) + bytes(40 * 25 * 4)
        back = [{"type": "mode", "mode": "show"}, {"type": "scene", "scene_id": 1}]
        for per_second, passes in ((1100, True), (20, False)):
            frames = self.stream(per_second)
            frames[0] = (2, show)

            class Host:
                def __init__(self):
                    self.frames, self.sent = list(frames), []
                def send(self, message):
                    self.sent.append(message)
                def message(self, deadline):
                    if not self.frames:
                        raise TimeoutError()
                    return self.frames.pop(0)

            host = Host()
            prove = lambda: smoke.prove_starts_rate(host, time.monotonic() + 60,
                                                    smoke.Probe("starts", "starts-host", "v4"),
                                                    warm=self.WARM, seconds=self.WINDOW)
            if passes:
                prove()
            else:
                self.assertRaises(AssertionError, prove)
            self.assertEqual(host.sent[-2:], back, "passes: %s" % passes)

    class Board:
        """A Starts host whose board another viewer changes: `theirs[i]` is the mode byte they choose
        as second i of the stream begins. Ping starts 1,100 VMs a second, any other mode 300."""

        def __init__(self, case, theirs, takes_ping=True, seconds=200):
            self.case, self.theirs, self.takes_ping, self.seconds = case, dict(theirs), takes_ping, seconds
            self.mode, self.second, self.sent = 2, 0, []
            self.frames = [case.keyframe()]

        def send(self, message):
            self.sent.append(message)
            if message.get("type") == "mode" and (self.takes_ping or message["mode"] != "ping"):
                self.mode = smoke.STARTS_MODES.index(message["mode"])
            if message.get("type") == "sync":
                self.frames.append(json.dumps({"type": "sync_reply", "id": 1}).encode())

        def message(self, deadline):
            if not self.frames:
                if self.second == self.seconds:
                    raise TimeoutError()
                self.mode = self.theirs.pop(self.second, self.mode)
                sec, n = self.case.FIRST + self.second, 1100 if self.mode == 0 else 300
                self.frames = [self.case.tick(sec, [self.case.record()] * n), self.case.summary(sec, n)]
                self.second += 1
            frame = self.frames.pop(0)
            if frame[:4] != b"FSTR":
                return 1, frame
            return 2, frame[:6] + bytes([self.mode]) + frame[7:]

    def measure(self, board):
        probe = smoke.Probe("starts", "starts-host", "v4")
        try:
            return smoke.prove_starts_rate(board, time.monotonic() + 60, probe, warm=self.WARM, seconds=self.WINDOW), probe, None
        except Exception as error:
            return None, probe, error

    def at(self, second, mode, frame):
        """`frame` as the host stamps it: sent `second` seconds into the stream, in `mode`."""
        return (2, frame[:6] + bytes([smoke.STARTS_MODES.index(mode)]) + frame[7:16]
                + struct.pack("<Q", int((self.FIRST + second) * 1_000_000)) + frame[24:])

    def test_a_second_out_of_ping_is_not_counted_when_its_summary_comes_late(self):
        # The host sends the summaries a slow teardown held back together, in the mode of that
        # moment. Second 3 was in Show at 1,050; every Ping second is under the rate.
        out = self.WARM
        frames = [self.at(0, "ping", self.keyframe()), self.stream(1)[1]]
        for i in range(out + 3 + self.WARM + self.WINDOW):
            mode, n = ("show", 1050) if i == out else ("ping", 999)
            if i in (out, out + 1):
                frames.append(self.at(i + 0.01, mode, self.keyframe()))
            frames.append(self.at(i + 0.5, mode, self.tick(0, [self.record()] * n)))
            for sec in range(i) if i == out + 1 else [i - 1] if i > out + 1 else []:
                frames.append(self.at(i + 0.9, mode, self.summary(self.FIRST + sec, 1050 if sec == out else 999)))
        _, probe, error = self.prove(frames)
        self.assertEqual(smoke.describe(error), "the starts host's verified receipts averaged under the required rate")
        self.assertEqual((probe.seen["meanPerS"], probe.seen["lowestPerS"]), (999, 999))
        # The second Ping came back in was in Show for a part of it.
        self.assertEqual(probe.seen["modes"][:2], [["ping", out], ["show", 2]])

    def test_the_last_board_a_viewer_chose_before_ping_is_back_is_the_one_put_back(self):
        frames = [self.at(0, "show", self.keyframe()), self.at(1, "ping", self.keyframe()),
                  self.at(2, "show", self.keyframe()), self.at(2.1, "remember", self.keyframe())]
        host = self.Board(self, {}, seconds=0)
        host.message = lambda deadline: frames.pop(0) if frames else (_ for _ in ()).throw(TimeoutError())
        self.assertIsInstance(self.measure(host)[2], TimeoutError)
        self.assertEqual([m["mode"] for m in host.sent if m["type"] == "mode"], ["ping", "ping", "remember"])

    def test_a_board_a_page_took_out_of_ping_is_measured_again_in_ping(self):
        # #3186: a page that moved to the new host just after the probe put its board back in Show,
        # and the probe read the scene's 300 a second as the host's rate.
        for at in (1, self.WARM + 2):
            with self.subTest(second=at):
                board = self.Board(self, {at: 2})
                detail, _, error = self.measure(board)
                self.assertIsNone(error)
                self.assertEqual((detail["meanPerS"], detail["lowestPerS"]), (1100, 1100))
                self.assertEqual([m["mode"] for m in board.sent if m["type"] == "mode"], ["ping", "ping", "show"])

    def test_a_board_taken_out_of_ping_again_fails_with_the_modes_and_is_left_alone(self):
        board = self.Board(self, {1: 2, self.WARM + 3: 1})
        _, probe, error = self.measure(board)
        self.assertEqual(smoke.describe(error), "another viewer took the starts board out of Ping again, so its rate was not read")
        # A second is Show's if any part of it was: the first, and the one Ping came back in.
        self.assertEqual(probe.seen, {"modes": [["show", 3], ["ping", self.WARM], ["remember", 1]]})
        self.assertEqual([m["mode"] for m in board.sent if m["type"] == "mode"], ["ping", "ping"])

    def test_a_board_that_never_shows_ping_fails_as_that_and_not_as_a_slow_host(self):
        _, probe, error = self.measure(self.Board(self, {}, takes_ping=False))
        self.assertEqual(smoke.describe(error), "the starts board was not in Ping for the whole measured window")
        self.assertEqual(probe.seen["modes"], [["show", self.WARM + self.WINDOW]])

    def test_a_slow_host_in_ping_fails_with_the_mode_it_was_read_in(self):
        _, probe, error = self.prove(self.stream(300))
        self.assertEqual(smoke.describe(error), "the starts host's verified receipts averaged under the required rate")
        self.assertEqual(probe.seen["modes"], [["ping", self.WARM + self.WINDOW]])

    def test_ready_times_come_from_the_window_only(self):
        # A slow second in the warm-up does not show; two slow seconds of five in the window set p90.
        detail, _, error = self.prove(self.stream(1100, ready={1: 90_000}))
        self.assertIsNone(error)
        self.assertEqual((detail["readyP50Ms"], detail["readyP90Ms"]), (10.0, 10.0))
        detail, _, error = self.prove(self.stream(1100, ready={self.WARM: 40_000, self.WARM + 1: 40_000}))
        self.assertIsNone(error)
        self.assertEqual((detail["readyP50Ms"], detail["readyP90Ms"]), (10.0, 40.0))

    def test_the_rate_is_counted_from_the_receipts_over_the_window_seconds(self):
        # 1,000 in four window seconds and 1,500 in one: mean 1,100, lowest 1,000.
        per = [1000, 1000, 1000, 1000, 1000, 1000, 1000, 1500]
        out = self.stream(1000)[:2]
        for i, n in enumerate(per):
            sec = self.FIRST + i
            out.append((2, self.tick(sec, [self.record() for _ in range(n)])))
            out.append((2, self.summary(sec, n)))
        detail, _, error = self.prove(out)
        self.assertIsNone(error)
        self.assertEqual((detail["meanPerS"], detail["lowestPerS"]), (1100, 1000))

    def test_900_a_second_fails_with_the_rate_in_the_output(self):
        detail, probe, error = self.prove(self.stream(900))
        self.assertIsInstance(error, AssertionError)
        self.assertEqual(smoke.describe(error), "the starts host's verified receipts averaged under the required rate")
        self.assertEqual((probe.seen["meanPerS"], probe.seen["lowestPerS"]), (900, 900))

    def test_summaries_that_disagree_with_the_receipts_fail_even_at_the_rate(self):
        # The server says 1,100 every second; second 5 carries 1,000 receipts: a rate the host
        # claims and the stream does not hold.
        detail, probe, error = self.prove(self.stream(1000, summaries={i: 1100 for i in range(self.WARM + self.WINDOW)}), least=900)
        self.assertEqual(smoke.describe(error), "the starts stream's second summaries disagree with its receipts")

    def test_one_unverified_start_in_the_window_fails(self):
        for flags in (0, 1 | 16):
            with self.subTest(flags=flags):
                detail, probe, error = self.prove(self.stream(1100, flags={self.WARM + 1: flags}))
                self.assertEqual(smoke.describe(error), "a start in the measured window was not verified")

    def test_a_summary_that_reports_a_failure_fails(self):
        frames = self.stream(1100)
        frames[2 + 2 * (self.WARM + 2) + 1] = (2, self.summary(self.FIRST + self.WARM + 2, 1100, failed=1))
        detail, probe, error = self.prove(frames)
        self.assertEqual(smoke.describe(error), "a start in the measured window was not verified")

    def test_an_unverified_start_in_the_warm_up_does_not_fail(self):
        detail, probe, error = self.prove(self.stream(1100, flags={0: 0}, summaries={0: 1099}))
        self.assertIsNone(error)

    def test_a_skipped_second_in_the_window_fails(self):
        frames = self.stream(1100, seconds=self.WARM + self.WINDOW + 1)
        del frames[2 + 2 * (self.WARM + 1): 2 + 2 * (self.WARM + 2)]
        detail, probe, error = self.prove(frames)
        self.assertEqual(smoke.describe(error), "the starts stream skipped a second in the measured window")

    def test_a_stream_that_ends_before_the_window_closes_fails(self):
        detail, probe, error = self.prove(self.stream(1100, seconds=self.WARM + self.WINDOW - 1))
        self.assertIsInstance(error, TimeoutError)
        self.assertEqual(smoke.describe(error) or smoke.fixed(error)[1], "timed out")

    def test_the_defaults_are_30_seconds_of_warm_up_30_of_window_and_1000_a_second(self):
        import inspect
        params = inspect.signature(smoke.prove_starts_rate).parameters
        self.assertEqual((params["warm"].default, params["seconds"].default, params["least"].default), (30, 30, 1000))

    def test_the_probe_requires_95_percent_of_the_rate_the_host_aims_at(self):
        for rate, least in ((1300, 1235), (1050, 1000), (150, 1000), (None, 1000), ("1300", 1000), (True, 1000)):
            with self.subTest(rate=rate):
                self.assertEqual(smoke.starts_least(rate), least)
        asked = []
        def prove(*args, **kw):
            asked.append(kw.get("least"))
            raise AssertionError("measured")
        for rate in (1300, None):
            tile = {"id": "starts-host", "frame_url": self.entry()["url"], "frame_url_v4": self.entry()["v4_url"], "rate": rate}
            with patch.object(smoke, "Socket", lambda *a, **k: unittest.mock.MagicMock()), patch.object(smoke, "opener", lambda *a: None), \
                    patch.object(smoke, "prove_starts_rate", prove):
                smoke.probe_tile("starts", "fcvm", tile, "v6", None, "v-1", [], rate=True)
        self.assertEqual(asked, [1235, 1000])

    # ---- finding the host, and what the viewer leaves behind ----

    def entry(self, **kw):
        base = {"kind": "starts", "host": "i-0example0starts0", "url": "wss://starts-h9-abcd9999.fcvm.dev/starts/v1",
                "v4_url": "wss://starts-h9-abcd9999-v4.fcvm.dev/starts/v1"}
        return {k: v for k, v in {**base, **kw}.items() if v is not None}

    def gpu(self):
        return {"kind": "gpu", "host": "i-0example0host00a", "url": "wss://starts-h1-abcd1234.fcvm.dev/starts/v1",
                "v4_url": "wss://starts-h1-abcd1234-v4.fcvm.dev/starts/v1"}

    def test_the_host_needs_the_starts_kind_and_both_names(self):
        for hosts, found in (([self.gpu()], False), ([self.entry(), self.gpu()], True), ([self.entry(v4_url=None), self.gpu()], False),
                             ([self.entry(url=None), self.gpu()], False), ([self.entry(kind="gpu")], False)):
            with self.subTest(hosts=hosts):
                self.assertEqual(smoke.starts_host_entry({"starts": {"hosts": hosts}}) is not None, found)
        self.assertIsNone(smoke.starts_host_entry({}))
        self.assertIsNone(smoke.starts_host_entry({"starts": {"url": "wss://x", "v4_url": "wss://y"}}))

    def path(self, state, probe=None, family="v4", settle=100, **options):
        """`probe` is what every probe returns, or the function that makes it of the tile."""
        clock, sent = [0.0], []
        def until(predicate, by=None):
            clock[0] += 10
            if clock[0] > settle * 3:
                raise TimeoutError("staging did not reach the required state")
            if not predicate(state):
                clock[0] = max(clock[0], by or 0)
            return state
        probes = []
        def probe_tile(*args, **kw):
            probes.append((args, kw))
            return probe(args[2]) if callable(probe) else probe
        out = io.StringIO()
        with patch.object(smoke.time, "monotonic", lambda: clock[0]), patch.object(smoke, "probe_tile", probe_tile), \
                contextlib.redirect_stdout(out):
            failed = smoke.starts_host_path(family, [], until, lambda: (state, {"direct": {"value": "tok"}}, "v-1"), settle, **options)
        lines = [json.loads(line) for line in out.getvalue().splitlines() if line.strip()]
        return failed, lines, probes

    def passing(self):
        probe = smoke.Probe("starts", "starts-host", "v4")
        probe.ok, probe.detail = True, {"meanPerS": 1100}
        return probe

    def test_a_host_with_both_names_is_probed_for_the_rate_over_the_family(self):
        state = {"starts": {"hosts": [self.entry(rate=1300), self.gpu()]}}
        failed, lines, probes = self.path(state, self.passing(), family="v6")
        self.assertEqual(failed, 0)
        (args, kw), = probes
        self.assertEqual((args[0], args[1]), ("starts", "fcvm"))
        self.assertEqual(args[3], "v6")
        self.assertTrue(kw["rate"])
        self.assertEqual(args[2]["frame_url"], self.entry()["url"])
        self.assertEqual(args[2]["frame_url_v4"], self.entry()["v4_url"])
        self.assertEqual(args[2]["rate"], 1300)
        self.assertEqual(lines[0]["meanPerS"], 1100)
        self.assertEqual(lines[-2]["failed"], 0)
        self.assertEqual(lines[-1], {"family": "v6", "startsOwnHost": "passed"})

    def test_a_missing_family_fails_and_probes_nothing(self):
        for missing in ("v4_url", "url"):
            with self.subTest(missing=missing):
                failed, lines, probes = self.path({"starts": {"hosts": [self.entry(**{missing: None}), self.gpu()]}})
                self.assertEqual(failed, 1)
                self.assertEqual(probes, [])
                self.assertEqual(lines[0]["error"], "the coordinator lists no Starts host with both names")

    def test_no_starts_host_in_time_fails(self):
        failed, lines, probes = self.path({"starts": {"hosts": [self.gpu()]}})
        self.assertEqual((failed, probes), (1, []))
        self.assertNotIn("cause", lines[0])

    def test_a_degraded_starts_scaling_is_named_as_the_cause(self):
        state = {"starts": {"hosts": [self.gpu()]},
                 "failures": [{"kind": "coordinator_degraded", "component": "scale-starts", "reason": "x"}]}
        failed, lines, _ = self.path(state)
        self.assertEqual(failed, 1)
        self.assertEqual(lines[0]["cause"], "the coordinator's Starts host scaling is degraded")
        # The GPU hosts' own degradation is no cause here.
        state["failures"][0]["component"] = "scale"
        self.assertNotIn("cause", self.path(state)[1][0])

    def test_a_failed_rate_check_fails_the_run(self):
        probe = smoke.Probe("starts", "starts-host", "v4")
        probe.step, probe.error, probe.seen = "starts rate", ("AssertionError", "x"), {"meanPerS": 900}
        failed, lines, _ = self.path({"starts": {"hosts": [self.entry()]}}, probe)
        self.assertEqual(failed, 1)
        self.assertEqual(lines[0]["seen"], {"meanPerS": 900})

    def test_a_host_let_go_as_the_viewer_came_is_checked_through_its_replacement(self):
        def run(error, replaced, second_ok=True, step="starts rate", still_listed=False):
            state = {"starts": {"hosts": [self.entry(), self.gpu()]}}
            def probe(tile):
                if tile["host"] != self.entry()["host"]:
                    if second_ok:
                        return self.passing()
                elif replaced:
                    state["starts"]["hosts"][:1] = [self.entry(host="i-0example0starts1")] + [self.entry()] * still_listed
                lost = smoke.Probe("starts", "starts-host", "v4")
                lost.step, lost.error = step, (error, "x")
                return lost
            failed, lines, probes = self.path(state, probe)
            return failed, len(probes), lines[-1].get("startsOwnHost")
        self.assertEqual(run("WebSocketClosed", replaced=True), (0, 2, "passed"))
        self.assertEqual(run("WebSocketClosed", replaced=True, second_ok=False), (1, 2, None))
        # The same host is still the one, or it failed at what it serves: no second try.
        self.assertEqual(run("WebSocketClosed", replaced=False), (1, 1, None))
        self.assertEqual(run("WebSocketClosed", replaced=True, still_listed=True), (1, 1, None))
        self.assertEqual(run("WebSocketClosed", replaced=True, step="starts keyframe"), (1, 1, None))
        self.assertEqual(run("AssertionError", replaced=True), (1, 1, None))

    def test_a_coordinator_with_no_starts_class_skips_and_says_so(self):
        failed, lines, probes = self.path({"fleet": {"starts_class": False}, "starts": {"hosts": [self.gpu()]}})
        self.assertEqual((failed, probes), (0, []))
        self.assertEqual([l for l in lines if l.get("skipped")],
                         [{"family": "v4", "skipped": True,
                           "reason": "the coordinator has no Starts host class (fleet.starts_class is false)"}])
        self.assertNotIn("failed", lines[-1])

    def test_a_required_starts_class_that_is_absent_fails_instead(self):
        with self.assertRaisesRegex(AssertionError, "no Starts host class, which this run requires"):
            self.path({"fleet": {"starts_class": False}, "starts": {"hosts": [self.gpu()]}}, required=True)
        failed, lines, probes = self.path({"fleet": {"starts_class": True}, "starts": {"hosts": [self.entry()]}}, self.passing(), required=True)
        self.assertEqual((failed, len(probes)), (0, 1))

    SHORT = {"since": 1, "codes": ["InsufficientInstanceCapacity"]}

    def short(self, hosts=None, fleet=None, failures=()):
        """What the viewer is told while EC2 has no Starts host to give."""
        return {"fleet": {"starts_class": True, "starts_shortage": self.SHORT, **(fleet or {})},
                "starts": {"hosts": [self.gpu()] if hosts is None else hosts}, "failures": list(failures)}

    def board(self, ok=True):
        probe = smoke.Probe("starts", "starts", "v6")
        if ok:
            probe.ok, probe.detail = True, {"verifiedRecords": 3, "admissionChecks": "passed"}
        else:
            probe.step, probe.error = "starts", ("TimeoutError", "the starts stream sent no verified VM receipt in time")
        return probe

    def prod(self, state, probe=None, **options):
        return self.path(state, probe, **{"family": "v6", "required": True, "gpu_board_on_shortage": True, **options})

    def test_a_shortage_with_a_serving_gpu_board_passes_and_says_the_host_was_not_checked(self):
        failed, lines, probes = self.prod(self.short(), self.board())
        self.assertEqual(failed, 0)
        # The GPU host's board, to this viewer over its family: verified starts, not the own host's rate.
        (args, kw), = probes
        self.assertEqual((args[0], args[1], args[2]["host"], args[3], kw), ("starts", "fcvm", self.gpu()["host"], "v6", {}))
        self.assertEqual(lines[-1], {"family": "v6", "startsOwnHost": "not run", "ec2Refused": ["InsufficientInstanceCapacity"],
                                     "gpuBoard": "passed", "reason": lines[-1]["reason"]})
        self.assertIn("the host was not checked", lines[-1]["reason"])
        # No line can be read as a pass of the host itself.
        self.assertNotIn("starts-host", json.dumps(lines))
        self.assertFalse([l for l in lines if l.get("startsOwnHost") == "passed"])

    def test_a_shortage_with_a_gpu_board_that_does_not_serve_fails(self):
        failed, lines, probes = self.prod(self.short(), self.board(ok=False))
        self.assertEqual((failed, len(probes), lines[0]["ok"]), (1, 1, False))
        self.assertEqual((lines[-1]["startsOwnHost"], lines[-1]["gpuBoard"]), ("not run", "failed"))
        # And with no GPU host's board at all.
        failed, lines, probes = self.prod(self.short(hosts=[]))
        self.assertEqual((failed, probes), (1, []))
        self.assertEqual(lines[0]["error"], "EC2 has no Starts host to give, and no GPU host serves the mode")

    def test_an_absent_host_without_the_coordinators_word_for_a_shortage_fails(self):
        # Nothing said, or something that is not such a report.
        for name, said in (("nothing", None), ("no codes", {"since": 1, "codes": []}), ("not a list", {"codes": "InsufficientInstanceCapacity"}),
                           ("true", True), ("another code", {"codes": ["Unsupported"]}),
                           ("a quota", {"codes": ["MaxSpotInstanceCountExceeded"]}),
                           ("a quota beside a shortage", {"codes": ["InsufficientInstanceCapacity", "VcpuLimitExceeded"]})):
            with self.subTest(name):
                failed, lines, probes = self.prod(self.short(fleet={"starts_shortage": said}))
                self.assertEqual((failed, probes), (1, []))
                self.assertEqual(lines[0]["error"], "the coordinator lists no Starts host with both names")
                self.assertNotIn("startsOwnHost", json.dumps(lines))

    def test_a_quota_refusal_a_permission_error_or_a_spent_budget_fails_whatever_else_is_said(self):
        def failure(reason):
            return {"kind": "coordinator_degraded", "component": "scale-starts", "reason": reason}
        for state, cause in ((self.short(failures=[failure("us-east-1 spot: MaxSpotInstanceCountExceeded: x")]), "EC2 refused a Starts host launch for the account's quota"),
                             (self.short(failures=[failure("us-east-1 spot: UnauthorizedOperation: x")]), "the coordinator's Starts host scaling is degraded"),
                             (self.short(fleet={"power": {"reason": "budget"}}), "the day's spend ceiling holds the fleet asleep")):
            with self.subTest(cause):
                failed, lines, probes = self.prod(state)
                self.assertEqual((failed, probes, lines[0]["cause"]), (1, [], cause))

    def test_a_starts_host_that_is_there_is_never_excused(self):
        # Listed without its names, a shortage said or not: it is up and does not serve.
        failed, lines, probes = self.prod(self.short(hosts=[self.entry(v4_url=None), self.gpu()]))
        self.assertEqual((failed, probes), (1, []))
        # Listed with them: the host itself is checked, and a bad or slow one fails.
        slow = smoke.Probe("starts", "starts-host", "v6")
        slow.step, slow.error = "starts rate", ("AssertionError", "x")
        failed, lines, probes = self.prod(self.short(hosts=[self.entry(), self.gpu()]), slow)
        self.assertEqual((failed, probes[0][1]), (1, {"rate": True}))
        self.assertNotIn("startsOwnHost", json.dumps(lines))
        failed, lines, probes = self.prod(self.short(hosts=[self.entry(), self.gpu()]), self.passing())
        self.assertEqual((failed, lines[-1]), (0, {"family": "v6", "startsOwnHost": "passed"}))

    def test_staging_stays_strict_in_a_shortage(self):
        failed, lines, probes = self.prod(self.short(), gpu_board_on_shortage=False)
        self.assertEqual((failed, probes), (1, []))
        self.assertFalse(smoke.arguments(["--starts-host"])["gpu_board_on_shortage"])
        for name in ("fleet-starts-smoke.yml", "fleet-viewer-smoke.yml", "fleet-pages-smoke.yml"):
            self.assertNotIn("--gpu-board-on-shortage", (HERE.parent.parent / ".github/workflows" / name).read_text())
        for argv in (["--starts-host", "--gpu-board-on-shortage"], ["--modes", "wall", "--target", "prod", "--gpu-board-on-shortage"]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                smoke.arguments(argv)
        self.assertTrue(smoke.arguments(["--target", "prod", "--starts-host", "--require-starts-class", "--gpu-board-on-shortage"])["gpu_board_on_shortage"])

    def test_the_shortage_codes_are_the_coordinators_and_no_quotas(self):
        codes = smoke.coordinator_codes("SHORTAGE_CODES")
        self.assertIn("InsufficientInstanceCapacity", codes)
        self.assertFalse(set(codes) & set(smoke.quota_codes()))

    def test_only_a_definite_false_skips(self):
        # Missing, null, any other value, a state with no readable fleet part: all fail as no host.
        for fleet in ({}, {"starts_class": None}, {"starts_class": 0}, {"starts_class": "false"},
                      {"starts_class": []}, {"starts_class": {}}, {"starts_class": True}):
            with self.subTest(fleet=fleet):
                failed, lines, probes = self.path({"fleet": fleet, "starts": {"hosts": [self.gpu()]}})
                self.assertEqual(failed, 1)
                self.assertFalse([l for l in lines if l.get("skipped")])
        for state in ({}, {"fleet": None}, {"fleet": "x"}, {"fleet": []}):
            with self.subTest(state=state):
                # Unreadable: the run fails, by the failed probe or by the exception run() prints.
                try:
                    failed, lines, probes = self.path(state)
                except (AttributeError, TypeError):
                    continue
                self.assertEqual(failed, 1)
                self.assertFalse([l for l in lines if l.get("skipped")])

    def test_a_starts_class_that_is_true_probes_the_host(self):
        failed, lines, probes = self.path({"fleet": {"starts_class": True}, "starts": {"hosts": [self.entry()]}}, self.passing())
        self.assertEqual((failed, len(probes)), (0, 1))

    def test_the_arguments_take_the_starts_host_alone(self):
        args = smoke.arguments(["--family", "v6", "--starts-host"])
        self.assertTrue(args["starts_host"])
        self.assertEqual(args["modes"], ())
        self.assertFalse(args["require_starts_class"])
        self.assertTrue(smoke.arguments(["--starts-host", "--require-starts-class"])["require_starts_class"])
        # Prod's smoke asks only once prod has the class, so there an absent class may not pass.
        prod_args = smoke.arguments(["--starts-host", "--target", "prod", "--require-starts-class"])
        self.assertEqual((prod_args["target"], prod_args["require_starts_class"]), ("prod", True))
        for argv in (["--starts-host", "--modes", "wall"], ["--starts-host", "--relaunch"], ["--starts-host", "--target", "prod"],
                     ["--modes", "wall", "--require-starts-class"], ["--require-starts-class"],
                     ["--starts-host", "--hold-seconds", "60"], ["--starts-host", "--broadcast"], ["--starts-host", "--agents"]):
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                smoke.arguments(argv)

    def run_main(self, path, **options):
        sent, closed = [], []
        class Live:
            def __init__(self, *a, **k):
                self.queue = [{"type": "hello", "viewer": "v-1"}, {"type": "admission", "capacity": 5},
                              {"type": "snapshot", "state": {}}]
            def send(self, m): sent.append(m)
            def message(self, deadline):
                if not self.queue:
                    raise TimeoutError()
                return 1, json.dumps(self.queue.pop(0)).encode()
            def close(self): closed.append(True)
        env = {"STAGING_API_URL": "https://api.example.test", "STAGING_ORIGIN": "https://stage.example.test",
               "CF_ACCESS_CLIENT_ID": "synthetic-id", "CF_ACCESS_CLIENT_SECRET": "synthetic-secret"}
        def get(url, headers=None):
            return ((403 if url.endswith("/agent") else 200), {}, b"") if headers else (
                302, {"Location": "https://login.cloudflareaccess.com/login"}, b"")
        error = None
        with patch.dict(os.environ, env), patch.object(smoke, "Socket", Live), patch.object(smoke, "get", get), \
                patch.object(smoke, "prove_viewer", lambda f, s: None), patch.object(smoke, "starts_host_path", path), \
                contextlib.redirect_stdout(io.StringIO()):
            try:
                result = smoke.main(family="v4", starts_host=True, relaunch=False, **options)
            except Exception as e:
                result, error = None, e
        return result, error, sent, closed

    def visibility(self, sent):
        return [m for m in sent if m.get("type") == "visibility"]

    def test_the_viewer_says_it_shows_starts_and_withdraws_when_the_run_ends(self):
        result, error, sent, closed = self.run_main(lambda *a, **k: 0)
        self.assertEqual((result, error), (0, None))
        self.assertEqual(self.visibility(sent), [{"type": "visibility", "visible": True, "starts": True},
                                                 {"type": "visibility", "visible": True, "starts": False}])
        self.assertEqual(closed, [True])
        self.assertEqual(sent[0]["type"], "seat")

    def test_the_run_passes_on_whether_the_class_is_required(self):
        for required in (False, True):
            given = []
            self.run_main(lambda *a: given.append(a[-2:]) or 0, require_starts_class=required, gpu_board_on_shortage=not required)
            self.assertEqual(given, [(required, not required)])

    def test_the_viewer_withdraws_when_the_run_fails_too(self):
        def broken(*a, **k):
            raise AssertionError("boom")
        result, error, sent, closed = self.run_main(broken)
        self.assertIsInstance(error, AssertionError)
        self.assertEqual(self.visibility(sent)[-1], {"type": "visibility", "visible": True, "starts": False})
        self.assertEqual(closed, [True])


class StartsSmokeWorkflowTests(unittest.TestCase):
    """.github/workflows/fleet-starts-smoke.yml runs the Starts host check over each family, in the
    Pages smoke's group and environment, on staging only."""

    @classmethod
    def setUpClass(cls):
        cls.root = HERE.parent.parent
        cls.text = (cls.root / ".github/workflows/fleet-starts-smoke.yml").read_text()
        cls.pages = (cls.root / ".github/workflows/fleet-pages-smoke.yml").read_text()

    def test_it_runs_daily_on_dispatch_and_for_the_renders_promotion_alone(self):
        on = self.text.split("\non:\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("schedule:", on)
        self.assertIn("workflow_dispatch:", on)
        callers = [p.name for p in (self.root / ".github/workflows").glob("*.yml") if "uses: ./.github/workflows/fleet-starts-smoke.yml" in p.read_text()]
        self.assertEqual(callers, ["fleet-prod-renders-promote.yml"])
        # That caller needs the host proven: both viewers then fail on a coordinator without the class.
        self.assertEqual(self.text.count("REQUIRE: ${{ inputs.require_class || '' }}"), 2)
        self.assertEqual(self.text.count("--starts-host ${REQUIRE:+--require-starts-class} "), 2)

    def test_it_runs_the_ipv6_viewer_then_an_ipv4_only_runner(self):
        self.assertIn("--family v6 --starts-host", self.text)
        self.assertIn("--family v4 --single-family --starts-host", self.text)
        jobs = self.text.split("\njobs:\n", 1)[1]
        self.assertRegex(jobs, r"(?m)^  ipv4:\n(?:.*\n)*?    needs: ipv6$")
        self.assertIn("runs-on: ubuntu-24.04", jobs.split("\n  ipv4:\n", 1)[1])

    def test_it_shares_the_pages_smokes_group_and_environment_and_runs_on_main_only(self):
        self.assertEqual(self.text.count("group: fleet-viewer-smoke"), 2)
        self.assertEqual(self.text.count("environment: fleet-stage-deploy"), 2)
        self.assertEqual(self.text.count("github.repository == 'ejc3/fcvm' && github.ref == 'refs/heads/main'"), 2)
        for line in ("cancel-in-progress: false", "queue: max"):
            self.assertEqual(self.text.count(line), self.pages.count(line), line)

    def test_it_checks_staging_only_and_needs_no_ffmpeg(self):
        self.assertNotIn("--target", self.text)
        self.assertNotIn("PROD_", self.text)
        self.assertNotIn("ffmpeg", self.text)
        self.assertEqual(self.text.count("STAGING_API_URL: ${{ vars.STAGING_API_URL }}"), 2)


class HandoverTests(unittest.TestCase):
    """A release with a standby coordinator is reported done before the new coordinator takes the lease, so the
    release command waits until /version names the released commit (publish.py --await-handover, #3342)."""

    OLD, NEW = "e" * 40, "a" * 40
    ENV = {"STAGING_API_URL": "https://api.example", "STAGING_ORIGIN": "https://page.example",
           "CF_ACCESS_CLIENT_ID": "id", "CF_ACCESS_CLIENT_SECRET": "secret", "GITHUB_SHA": NEW}

    def coordinator(self, answers, events):
        """A fake GET for the smoke's: each answer is a commit or an exception, and the last one repeats."""
        def get(url, headers=None):
            events.append((url, headers.get("CF-Access-Client-Id")))
            answer = answers.pop(0) if len(answers) > 1 else answers[0]
            if isinstance(answer, Exception):
                raise answer
            return 200, {}, json.dumps({"commit": answer}).encode()
        return patch.object(publish.smoke(), "get", get)

    def wait(self, answers):
        events, now = [], [0]
        def sleep(seconds):
            now[0] += seconds
        with patch.dict(os.environ, self.ENV), self.coordinator(answers, events), \
                contextlib.redirect_stdout(io.StringIO()):
            publish.await_handover(self.NEW, publish.coordinator_answer("stage", self.NEW),
                                   clock=lambda: now[0], sleep=sleep)
        return events, now[0]

    def test_the_wait_returns_only_when_the_released_commit_answers(self):
        events, waited = self.wait([self.OLD, ConnectionResetError(), self.OLD, self.NEW])
        self.assertEqual(events, [("https://api.example/version", "id")] * 4)
        self.assertEqual(waited, 6)
        # The command releases first and asks after.
        order = []
        with patch.dict(os.environ, self.ENV), self.coordinator([self.NEW], order), \
                patch.object(publish, "main", lambda: order.append("release")), \
                contextlib.redirect_stdout(io.StringIO()):
            publish.run(["--await-handover"])
        self.assertEqual(order, ["release", ("https://api.example/version", "id")])

    def test_a_handover_that_never_comes_fails_and_names_both_commits(self):
        # The last answer is a failed request: the message still names the commit that answered.
        with self.assertRaises(publish.Failure) as raised:
            self.wait([self.OLD] * 90 + [ConnectionResetError()])
        self.assertIn(self.NEW, str(raised.exception))
        self.assertIn(self.OLD, str(raised.exception))
        self.assertIn("180 seconds", str(raised.exception))

    def test_each_workflow_waits_for_the_handover_after_its_release_and_before_its_smoke(self):
        workflows = HERE.parent.parent / ".github/workflows"
        for name, job, step, prefix in (
                ("fleet-coordinator-deploy.yml", "deploy", "Publish and release the staging coordinator", "STAGING"),
                ("fleet-prod-promote.yml", "release", "Coordinator", "PROD"),
                ("fleet-prod-rollback.yml", "rollback", "Coordinator", "PROD")):
            with self.subTest(workflow=name):
                text = (workflows / name).read_text()
                released = text.split(f"\n  {job}:\n", 1)[1].split("\n  smoke:\n", 1)
                self.assertEqual(len(released), 2, "the smoke job follows the releasing job")
                self.assertRegex(released[1], rf"(?m)^    needs: (?:{job}|\[[^]]*\b{job}\b[^]]*\])$")
                # In the release's own step: prod_release.released() takes that step's conclusion for what staging runs.
                body = released[0].split(f"- name: {step}\n", 1)[1].split("\n      - ", 1)[0]
                commands = body.replace("\\\n", " ")
                calls = [line for line in commands.splitlines()
                         if "python3 -B" in line and "fleet/coord/publish.py" in line and "--order" not in line]
                self.assertEqual(len(calls), 1)
                self.assertIn("--await-handover", calls[0])
                for setting in (f"{prefix}_API_URL: ${{{{ vars.{prefix}_API_URL }}}}",
                                f"{prefix}_ORIGIN: ${{{{ vars.{prefix}_ORIGIN }}}}",
                                "CF_ACCESS_CLIENT_ID: ${{ secrets.CF_ACCESS_CLIENT_ID }}",
                                "CF_ACCESS_CLIENT_SECRET: ${{ secrets.CF_ACCESS_CLIENT_SECRET }}"):
                    self.assertIn(setting, body)


if __name__ == "__main__":
    unittest.main(buffer=True)
