#!/usr/bin/env python3
"""The viewer-path smoke: what a viewer's browser gets from every tile of every mode.

Proves Access, fresh launch names that resolve at once, and, for each mode (the wall's
renderers, phones, Windows sandboxes, Minecraft servers, the potato game, Starts, the renders
host's pages), that every tile the coordinator reports running answers a viewer over the address
family checked: through public DNS and the published port to a decoded, non-flat frame (or a
Minecraft map, a verified potato catch, a verified Starts receipt, or every page's screenshot on
each side), with one take-over round trip where staging allows it. The tiles, their URLs and their
ports come from the coordinator's own state; each port must be one fleet/published-ports.json
declares for its mode and family. A tile that does not answer, or a family it has no URL for,
fails the check, and a check that cannot run (no ffmpeg, a viewer that does not have the family)
blocks.

    stage-smoke.py [--target stage|prod] [--family v4|v6] [--single-family] [--modes wall,phones,...]
                   [--relaunch] [--takeover] [--broadcast] [--hold-seconds N [--soak-servers N]]
    stage-smoke.py --target prod --unverified [--family v4|v6] [--single-family]

`--target prod` points the same checks at the production fleet: /live through its Access hostname
(PROD_API_URL, the owner and prod CI only) with the page's origin (PROD_ORIGIN). `--broadcast` then
plays the broadcast over the family (a playlist and a segment). `--unverified` is a visitor who has
not passed Turnstile, on the public /live (PROD_PUBLIC_URL): it must be asked to verify, get no
seat and no direct token, and its wake must be refused without waking the fleet.

`--soak-servers N` makes the held seat a soak of Minecraft mode: every server of every host, not
only the ones the state lists as tiles, from the hosts' status rows (`Soak`).

Failure output carries no URL, host name or token: tile ids, the mode, the family and fixed text
(and, for potato, the numbers and fixed words PotatoWatch keeps).
"""
import ast
import base64
import contextlib
import errno
import functools
import hashlib
import http.client
import ipaddress
import itertools
import json
import os
import re
import selectors
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path


# The step the smoke is on, printed when it fails: fixed text naming the socket and the half.
STEP = "start"


def step(name):
    global STEP
    STEP = name


def own_messages():
    """The literal messages of this file's own raise statements: the only error text a
    failure prints, so the log never carries a URL, a host name or a token."""
    tree = ast.parse(Path(__file__).read_text())
    return {node.exc.args[0].value for node in ast.walk(tree)
            if isinstance(node, ast.Raise) and isinstance(node.exc, ast.Call) and node.exc.args
            and isinstance(node.exc.args[0], ast.Constant) and isinstance(node.exc.args[0].value, str)}


def describe(error):
    """Fixed text for an exception: one of this file's own messages, or an OS error's errno
    name; None for anything else (its text could name an endpoint). An SSLError's errno is the
    ssl module's own code, not the system's: `fixed` names its reason."""
    message = str(error)
    if isinstance(error, UpgradeRefused):
        return message
    if message in own_messages() or message in refused_relaunch_messages() or EXPLAINED_STATUS.fullmatch(message) \
            or ACCESS_STATUS.fullmatch(message):
        return message
    if isinstance(error, OSError) and not isinstance(error, ssl.SSLError) and error.errno in errno.errorcode:
        return errno.errorcode[error.errno]
    return None


# The two address families a viewer can have: the socket family, the DNS record type, and the
# state field holding a tile's URL in that family.
FAMILIES = {"v4": (socket.AF_INET, 1, "frame_url_v4"), "v6": (socket.AF_INET6, 28, "frame_url")}


def ipv4(host, port):
    """Use the same address family as an IPv4-only viewer; reject private endpoints."""
    return public(host, port, "v4")


def public(host, port, family):
    """A TLS socket to host over one family only, through the system resolver; private
    endpoints are refused. For the coordinator's own names, which are not launch names. When
    no address answers it raises what the last one did, as `opener` does, so the failure says
    whether TCP was refused, TCP timed out or the TLS handshake failed."""
    addresses = socket.getaddrinfo(host, port, FAMILIES[family][0], socket.SOCK_STREAM)
    last, handshake_timed_out = None, False
    for _, _, _, _, address in addresses:
        if not ipaddress.ip_address(address[0]).is_global:
            continue
        try:
            raw = socket.create_connection(address[:2], timeout=20)
        except OSError as error:
            last, handshake_timed_out = error, False
            continue
        try:
            return ssl.create_default_context().wrap_socket(raw, server_hostname=host)
        except OSError as error:
            raw.close()
            # A handshake timeout is a TimeoutError like a connect timeout: say which.
            last, handshake_timed_out = error, isinstance(error, (TimeoutError, socket.timeout))
    if handshake_timed_out:
        raise RuntimeError("the TLS handshake did not finish in time") from last
    if last is not None:
        raise last
    raise RuntimeError("no reachable public endpoint in this family")


def no_broadcast_answer(answered, errors):
    """What /live said to a playback request that brought no broadcast URL: "error" (it
    answered with an error, whose text is the coordinator's and is not printed), "silent" (no
    admission came back), "no token" (an admission without a broadcast token) or "empty" (a
    token without a value)."""
    if errors:
        return "error"
    if answered is None:
        return "silent"
    if not answered.get("broadcast"):
        return "no token"
    return "empty"


class WebSocketClosed(RuntimeError):
    """The peer closed the connection, distinct from a malformed WebSocket message. `code` is the
    close frame's, None without one."""
    code = None


# The close code of a /live join refused because the fleet sleeps (src/fleet/coord/live.rs).
ASLEEP_CLOSE = 4000


# A /live connection that is gone: closed by its peer, or dropped under TLS (an SSLEOFError
# from a send onto a connection that closed while the probe was not reading, run 44764745380)
# or TCP. A malformed message is not one of these and is never retried.
LOST = (WebSocketClosed, ConnectionError, ssl.SSLEOFError)


class UpgradeRefused(RuntimeError):
    """The server answered the WebSocket upgrade with something else. `status` is its HTTP
    status, None when the status line names none. The text holds nothing else of the request or
    the answer."""

    def __init__(self, text, status, retry_after=None):
        super().__init__(text + (f" with status {status}" if status else ""))
        self.status, self.retry_after = status, retry_after


class InvalidViewerPayload(AssertionError):
    """Invalid data sent after the expected application identified its stream or tile.

    A transient blank frame or map, or a transport, admission, decoder or setup
    failure, cannot make this claim.
    """


class Socket:
    def __init__(self, url, headers=None, opener=None):
        """A WebSocket over TLS. `opener(host, port)` gives the TLS socket: by default an
        IPv4 one through the system resolver."""
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme != "wss" or parsed.username or parsed.password or parsed.fragment:
            raise ValueError("a secure WebSocket URL is required")
        self.s = (opener or ipv4)(parsed.hostname, parsed.port or 443)
        key = base64.b64encode(os.urandom(16)).decode()
        authority = parsed.netloc
        extra = ""
        for name, value in (headers or {}).items():
            if any(c in name + value for c in "\r\n"):
                raise ValueError("invalid header")
            extra += name + ": " + value + "\r\n"
        target = (parsed.path or "/") + ("?" + parsed.query if parsed.query else "")
        self.s.sendall((f"GET {target} HTTP/1.1\r\nHost: {authority}\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n{extra}\r\n").encode())
        head = b""
        while not head.endswith(b"\r\n\r\n"):
            # The socket's timeout is the connect's: a timeout here is a server that took the
            # connection and did not answer, which must not read as a TCP connect timeout.
            try:
                chunk = self.s.recv(1)
            except TimeoutError:
                raise TimeoutError("the WebSocket upgrade got no answer in time") from None
            if not chunk:
                raise WebSocketClosed("the connection closed before the WebSocket upgrade was answered")
            if len(head) > 16384:
                raise RuntimeError("invalid WebSocket upgrade")
            head += chunk
        lines = head.decode().split("\r\n")
        accepted = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        response = {k.lower(): v.strip() for k, v in (line.split(":", 1) for line in lines[1:] if ":" in line)}
        if " 101 " not in lines[0] or response.get("sec-websocket-accept") != accepted:
            status = re.match(r"HTTP/\d\.\d (\d{3})(?: |$)", lines[0])
            code = int(status.group(1)) if status else None
            # A 101 is here for its Sec-WebSocket-Accept: the status refused nothing.
            raise UpgradeRefused("WebSocket upgrade refused", status=None if code == 101 else code,
                                 retry_after=response.get("retry-after"))

    # Bytes read but not yet consumed, and the bytes the current message() call consumed: a
    # deadline that expires mid-frame puts those back, so the next read starts at a frame header.
    rx = b""
    taken = ()

    def exact(self, count, deadline):
        buf, self.rx = self.rx, b""
        while len(buf) < count:
            if time.monotonic() >= deadline:
                self.rx = buf
                raise TimeoutError("WebSocket response timeout")
            self.s.settimeout(min(20, max(0.1, deadline - time.monotonic())))
            try:
                part = self.s.recv(count - len(buf))
            except socket.timeout:
                continue
            if not part:
                self.rx = buf
                raise WebSocketClosed("WebSocket closed")
            buf += part
        self.rx, out = buf[count:], buf[:count]
        self.taken = (*self.taken, out)
        return out

    def send(self, payload, opcode=1):
        if isinstance(payload, dict):
            payload = json.dumps(payload).encode()
        mask = os.urandom(4)
        n = len(payload)
        size = bytes([0x80 | n]) if n < 126 else b"\xfe" + struct.pack(">H", n)
        self.s.sendall(bytes([0x80 | opcode]) + size + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(payload)))

    def message(self, deadline):
        self.taken = ()
        try:
            return self._message(deadline)
        except TimeoutError:
            self.rx, self.taken = b"".join(self.taken) + self.rx, ()
            raise

    def _message(self, deadline):
        data, first_opcode = b"", None
        while True:
            a, b = self.exact(2, deadline)
            opcode, n = a & 15, b & 127
            if b & 128:
                raise RuntimeError("masked server frame")
            if n == 126:
                n = struct.unpack(">H", self.exact(2, deadline))[0]
            elif n == 127:
                n = struct.unpack(">Q", self.exact(8, deadline))[0]
            if n + len(data) > 8 * 1024 * 1024:
                raise RuntimeError("oversized WebSocket message")
            payload = self.exact(n, deadline)
            if opcode == 8:
                closed = WebSocketClosed("WebSocket closed")
                closed.code = struct.unpack(">H", payload[:2])[0] if n >= 2 else None
                raise closed
            if opcode == 9:
                self.send(payload, 10)
                continue
            if opcode == 10:
                continue
            if opcode in (1, 2):
                if first_opcode is not None:
                    raise RuntimeError("interleaved WebSocket messages")
                first_opcode = opcode
            elif opcode != 0 or first_opcode is None:
                raise RuntimeError("invalid WebSocket continuation")
            data += payload
            if a & 128:
                return first_opcode, data

    def gone(self, deadline):
        """Read to the connection's end, which the peer makes; False when `deadline` came first."""
        while time.monotonic() < deadline:
            self.s.settimeout(max(0.1, deadline - time.monotonic()))
            try:
                if not self.s.recv(65536):
                    return True
            except TimeoutError:
                return False
            except OSError:
                return True
        return False

    def close(self):
        self.s.close()


# The zone every launch name is under, and the resolvers that are asked for it: staging's,
# or a host-image acceptance's own coordinator (fleet/tools/viewer-acceptance.sh).
ZONE = os.environ.get("SMOKE_ZONE", "fcvm.dev")


def published_ports():
    """fleet/published-ports.json: the one declaration of every port a viewer connects to."""
    return json.loads((Path(__file__).resolve().parent.parent / "published-ports.json").read_text())


# The range of fleet/published-ports.json each mode's GPU-host IPv4 port is in, and the path of
# its viewer socket.
RANGE_OF = {"wall": "slot", "phones": "slot", "windows": "windows", "minecraft": "minecraft",
            "aggregate": "aggregate", "starts": "starts", "pages": "renders"}
PATH_OF = {"minecraft": "/view", "starts": "/starts/v1"}


def declared_ports(mode, family, half="fcvm"):
    """The ports a viewer may be sent to for a tile of `mode` over `family`."""
    ports = published_ports()
    if family == "v6":
        return {ports["ipv6_port"]}
    if half == "ec2":
        return {ports["ec2_tile_ipv4_port"]}
    host = ports["gpu_host_ipv4"]
    # The front's port, routed by server name, and while hosts on images from before the front
    # remain (fleet/PROTOCOL.md, "The IPv4 front"), the place's own port when its mode's range
    # is published, or in a retired range of its mode (an agent from before the range moved).
    # A range that is not published (Minecraft's) is the front's backends only.
    def span(x):
        first = host["base"] + x["offset"]
        return set(range(first, first + x["count"]))
    r = {x["mode"]: x for x in host["ranges"]}[RANGE_OF[mode]]
    ports = {host["sni_port"]} | (span(r) if r["published"] else set())
    for x in host["retired"]:
        if x["mode"] == RANGE_OF[mode]:
            ports |= span(x)
    return ports


def checked(url, path, ports):
    """The host and port of a viewer URL, refused unless it is a secure WebSocket on a launch
    name of the zone, at `path`, on one of `ports`."""
    parsed = urllib.parse.urlsplit(url)
    if (parsed.scheme != "wss" or not parsed.hostname or not parsed.hostname.endswith("." + ZONE)
            or parsed.username or parsed.password or parsed.path != path or parsed.query or parsed.fragment):
        raise ValueError("unexpected frame endpoint")
    if (parsed.port or 443) not in ports:
        raise ValueError("a port outside fleet/published-ports.json for its mode and family")
    return parsed.hostname, parsed.port or 443


def endpoint(url, mode, family, half="fcvm"):
    """A published viewer URL of a tile of `mode` over `family`: on its mode's path and on a port
    the declaration gives its mode and family."""
    return checked(url, PATH_OF.get(mode, "/frames"), declared_ports(mode, family, half))


def frame_host(url):
    """A wall tile's frame endpoint, in either family and either half: its host name."""
    ports = declared_ports("wall", "v4") | declared_ports("wall", "v4", "ec2") | declared_ports("wall", "v6")
    return checked(url, "/frames", ports)[0]


def prove_frame(tile, admit=None):
    """A DNS record alone is insufficient: require a binary renderer packet over IPv4/TLS.
    With admission on, the direct token goes as the first message (never in the URL)."""
    url = tile["frame_url_v4"]
    frame_host(url)
    connection = Socket(url + "?h=180")  # No Access credentials are ever sent to a renderer.
    try:
        if admit is not None:
            connection.send({"admit": admit})
        deadline = time.monotonic() + 40
        while time.monotonic() < deadline:
            opcode, payload = connection.message(deadline)
            if opcode == 2 and payload:
                return
        raise TimeoutError("renderer sent no binary frames")
    finally:
        connection.close()


def prove_refused(tile):
    """With admission on, a socket that sends no direct token gets no frame: the renderer
    closes it (1008) once its 5 s wait for the token ends."""
    url = tile["frame_url_v4"]
    frame_host(url)
    connection = Socket(url + "?h=180")
    try:
        deadline = time.monotonic() + 15
        while True:
            try:
                opcode, payload = connection.message(deadline)
            except WebSocketClosed:
                return
            except TimeoutError:
                raise AssertionError("a socket without a direct token was left open")
            if opcode == 2:
                raise AssertionError("a renderer streamed to a socket without a direct token")
    finally:
        connection.close()


def ready(state, half, *, slot=None, after=None):
    for tile in state.get("tiles", []):
        if (tile.get("half") == half and tile.get("phase") == "running"
                and tile.get("frame_url") and tile.get("frame_url_v4")
                and (slot is None or tile.get("slot") == slot)
                and (after is None or (tile.get("generation") or 0) > after)):
            return tile
    return None


def relaunch_halves(state):
    """The wall halves a smoke relaunches a tile in, from the coordinator's own state: fcvm's,
    and the AWS half whenever the state gives it anything (a rectangle, a tile, or EC2 or Lambda
    places), running or not. None of those is a fleet started with `--ec2-tiles 0`."""
    fleet = state.get("fleet") or {}
    aws = bool((state.get("layout") or {}).get("ec2") or fleet.get("ec2_n") or fleet.get("lambda_n")
               or any(t.get("half") in ("ec2", "lambda") for t in state.get("tiles") or []))
    return ("fcvm", "ec2") if aws else ("fcvm",)


def fresh(old, new):
    if new.get("generation", 0) <= old.get("generation", 0):
        raise AssertionError("relaunch did not advance the generation")
    for key in ("frame_url", "frame_url_v4"):
        if frame_host(old[key]) == frame_host(new[key]):
            raise AssertionError("a launch reused its predecessor's DNS name")


# A fresh launch name must answer at each of these on its first query, within RESOLVE_WITHIN
# seconds including the resolver's walk of the delegation: the coordinator serves the names
# itself and publishes one only once it answers.
PUBLIC_RESOLVERS = ("1.1.1.1", "8.8.8.8", "9.9.9.9")
RESOLVE_WITHIN = 2.0
# How long each query of a failure's attribution (attribute_lookup) may take; its own bound, so
# a shorter RESOLVE_WITHIN does not shorten it.
ATTRIBUTE_WITHIN = 2.0
DNS_PORT = 53


def dns_query(name, qtype, recursive=True):
    """A query for name (RD set unless `recursive` is false, EDNS0 with a 1232-byte payload);
    returns (id, packet)."""
    ident = os.urandom(2)
    packet = ident + (b"\x01" if recursive else b"\x00") + b"\x00\x00\x01\x00\x00\x00\x00\x00\x01"
    for label in name.rstrip(".").split("."):
        if not 0 < len(label) < 64:
            raise ValueError("invalid DNS name")
        packet += bytes([len(label)]) + label.encode("ascii")
    packet += b"\x00" + struct.pack(">HH", qtype, 1)
    packet += b"\x00" + struct.pack(">HHIH", 41, 1232, 0, 0)
    return ident, packet


def skip_name(m, i):
    for _ in range(128):
        if i >= len(m):
            raise ValueError("short DNS reply")
        n = m[i]
        if n & 0xC0 == 0xC0:
            return i + 2
        if n == 0:
            return i + 1
        if n > 63:
            raise ValueError("invalid DNS name")
        i += 1 + n
    raise ValueError("invalid DNS name")


def addresses(reply, ident, query, qtype):
    """The qtype addresses of a resolver's reply to query; a failed, truncated or foreign reply raises."""
    if len(reply) < 12 or reply[:2] != ident:
        raise ValueError("not the reply to this query")
    flags, qd, an = struct.unpack(">HHH", reply[2:8])
    if not flags & 0x8000 or flags & 0x0200 or flags & 0xF:
        raise AssertionError("the resolver did not answer the name")
    question = query[12:len(query) - 11]
    if qd != 1 or reply[12:12 + len(question)].lower() != question.lower():
        raise ValueError("the reply is for another question")
    i, found = 12 + len(question), []
    for _ in range(an):
        i = skip_name(reply, i)
        if i + 10 > len(reply):
            raise ValueError("short DNS reply")
        kind, _, _, n = struct.unpack(">HHIH", reply[i:i + 10])
        rdata = reply[i + 10:i + 10 + n]
        if len(rdata) != n:
            raise ValueError("short DNS reply")
        if kind == qtype and n in (4, 16):
            found.append(ipaddress.ip_address(rdata))
        i += 10 + n
    return found


def resolver_address(resolver):
    """A resolver as `ip`, `ip:port` or `[ip6]:port`: (family, ip, port)."""
    port, ip = DNS_PORT, resolver
    if resolver.startswith("["):
        ip, _, rest = resolver[1:].partition("]")
        port = int(rest.lstrip(":")) if rest else DNS_PORT
    elif resolver.count(":") == 1:
        ip, port = resolver.split(":")[0], int(resolver.split(":")[1])
    family = socket.AF_INET6 if ":" in ip else socket.AF_INET
    return family, ip, port


RETRANSMIT_EVERY = 0.5


class ResolveTimeout(TimeoutError):
    """A resolver that did not answer in time; `sends` is how many datagrams it was sent."""


def exchange(resolver, query, timeout):
    """Send a DNS query to a resolver and return (its reply, datagrams sent). The identical
    query (same id) is resent every RETRANSMIT_EVERY seconds until a reply or the timeout, as
    a stub resolver does, because UDP does not promise delivery. Each send goes from a socket
    of its own, so from a source port of its own, and a reply on any of them is taken: a stub
    that picks a random port per attempt (systemd-resolved, Chromium's resolver) does the same.
    On GitHub-hosted runners a UDP flow can go silent as a whole, every retransmit and reply of
    it lost, while a new flow to the same server is answered at once (ejc3/fcvm#2377:
    Cloudflare, Google, Quad9 and the subzone's own nameservers alike), so retransmitting from
    one socket only repeats the loss. A send that fails raises its error at once; a timeout
    raises ResolveTimeout, whose `sends` is the datagram count."""
    ident = query[:2]
    start = time.monotonic()
    deadline = start + timeout
    family, ip, port = resolver_address(resolver)
    socks = []
    with selectors.DefaultSelector() as waiting:
        try:
            while True:
                now = time.monotonic()
                if now >= deadline:
                    lost = ResolveTimeout(
                        f"resolver {resolver} did not answer a query within {timeout:g}s after {len(socks)} datagrams")
                    lost.sends = len(socks)
                    raise lost
                if now >= start + len(socks) * RETRANSMIT_EVERY:
                    s = socket.socket(family, socket.SOCK_DGRAM)
                    socks.append(s)
                    s.setblocking(False)
                    s.connect((ip, port))
                    s.send(query)
                    waiting.register(s, selectors.EVENT_READ)
                wait = max(min(deadline, start + len(socks) * RETRANSMIT_EVERY) - time.monotonic(), 0.001)
                for key, _ in waiting.select(wait):
                    try:
                        reply = key.fileobj.recv(4096)
                    except OSError:
                        # An ICMP refusal for this flow; the next send tries another.
                        waiting.unregister(key.fileobj)
                        continue
                    if reply[:2] == ident:
                        return reply, len(socks)
        finally:
            for s in socks:
                s.close()


def resolve(resolver, name, qtype, timeout, recursive=True):
    """One lookup at a resolver (`exchange`): (addresses, datagrams sent). An empty or
    NXDOMAIN answer still ends the lookup."""
    ident, query = dns_query(name, qtype, recursive)
    try:
        reply, sends = exchange(resolver, query, timeout)
    except ResolveTimeout as lost:
        named = ResolveTimeout(str(lost).replace(" a query ", f" a {'AAAA' if qtype == 28 else 'A'} query ", 1))
        named.sends = lost.sends
        raise named from None
    return addresses(reply, ident, query, qtype), sends


def read_name(m, i):
    """A name in a DNS message from offset i, following compression pointers (at most 16):
    the name and the offset after it where it is written."""
    labels, end, hops = [], None, 0
    while True:
        if i >= len(m):
            raise ValueError("short DNS reply")
        n = m[i]
        if n & 0xC0 == 0xC0:
            if i + 1 >= len(m) or hops == 16:
                raise ValueError("invalid DNS name")
            end = i + 2 if end is None else end
            i, hops = ((n & 0x3F) << 8) | m[i + 1], hops + 1
            continue
        if n > 63:
            raise ValueError("invalid DNS name")
        if n == 0:
            return ".".join(labels), (i + 1 if end is None else end)
        labels.append(m[i + 1:i + 1 + n].decode("ascii", "replace"))
        i += 1 + n


def ns_names(reply):
    """The NS targets in the answer section of a reply to an NS query."""
    if len(reply) < 12 or not reply[2] & 0x80 or reply[2] & 0x02 or reply[3] & 0x0F:
        raise ValueError("not an answer to the NS query")
    qd, an = struct.unpack(">HH", reply[4:8])
    i = 12
    for _ in range(qd):
        i = skip_name(reply, i) + 4
    names = []
    for _ in range(an):
        i = skip_name(reply, i)
        if i + 10 > len(reply):
            raise ValueError("short DNS reply")
        kind, _, _, n = struct.unpack(">HHIH", reply[i:i + 10])
        if kind == 2:
            names.append(read_name(reply, i + 10)[0])
        i += 10 + n
    return names


def zone_nameservers(host):
    """The IPv4 addresses of the nameservers of the zone that holds a launch name (its parent),
    read through the public resolvers; None when none says."""
    zone = host.split(".", 1)[-1]
    for resolver in PUBLIC_RESOLVERS:
        try:
            _, query = dns_query(zone, 2)
            reply, _ = exchange(resolver, query, ATTRIBUTE_WITHIN)
            servers = []
            for name in ns_names(reply):
                found, _ = resolve(resolver, name, 1, ATTRIBUTE_WITHIN)
                servers += [str(a) for a in found]
            if servers:
                return sorted(set(servers))
        except (OSError, ValueError, AssertionError, struct.error):
            continue
    return None


def attribute_lookup(host, qtype):
    """How fast each of the zone's own nameservers, asked directly over IPv4 from this viewer,
    answers a fresh name with an address: ms (retransmits included, every RETRANSMIT_EVERY),
    or None when it does not within ATTRIBUTE_WITHIN. None for the whole list when the
    nameservers cannot be found or the attribution itself fails: it only explains a failure
    already decided, so it never replaces it. Never the nameservers' addresses or the name."""
    try:
        servers = zone_nameservers(host)
        if servers is None:
            return None
        found = []
        for server in servers:
            start = time.monotonic()
            try:
                got, _ = resolve(server, host, qtype, ATTRIBUTE_WITHIN, recursive=False)
                found.append(round((time.monotonic() - start) * 1000) if got else None)
            except (OSError, ValueError, AssertionError, struct.error):
                found.append(None)
        return found
    except Exception:
        return None


def prove_resolves(tile):
    """Both of a fresh launch's names answer at every public resolver on the first lookup;
    returns the slowest answer in s and the most datagrams any lookup needed."""
    slowest, sends_max = 0.0, 0
    for key, qtype in (("frame_url", 28), ("frame_url_v4", 1)):
        host = frame_host(tile[key])
        for resolver in PUBLIC_RESOLVERS:
            start = time.monotonic()
            try:
                found, sends = resolve(resolver, host, qtype, RESOLVE_WITHIN)
            except ResolveTimeout as error:
                # Which resolver, record and datagram count, and how fast the zone's own
                # nameservers answer this viewer; never the tile's host name.
                print(json.dumps({"resolve": "no answer", "record": key, "type": "AAAA" if qtype == 28 else "A",
                                  "resolver": resolver, "sends": error.sends, "within_s": RESOLVE_WITHIN,
                                  "nameserversMs": attribute_lookup(host, qtype)}), flush=True)
                raise TimeoutError("a public resolver did not answer a fresh launch name in time") from None
            took = time.monotonic() - start
            if not found or took > RESOLVE_WITHIN:
                raise AssertionError("a fresh launch name did not resolve on its first query")
            slowest, sends_max = max(slowest, took), max(sends_max, sends)
    return slowest, sends_max


# ---- The viewer path: every mode, every tile, one address family ---------------------------

# The modes a viewer can open, and where the coordinator's state lists their tiles.
MODES = ("wall", "phones", "windows", "minecraft", "potato", "starts", "pages")
# A picture whose luma spread (brightest less darkest, of 255) is below this is flat. A tile is
# blank when every picture it sends within PROBE_SECONDS is flat. One flat picture is not enough:
# the wall's scene fills tiles with one tone for seconds at a time. Measured on staging
# 2026-11-19: inside the cloud layer during a dive every tile but the one carrying the clock is
# uniform (13 of 14 failed one smoke), the night between dusk and dawn draws the ground black
# (spread 0, mean 0), and open sky in a corner reads 3 to 12. The longest such stretch seen on
# one tile, sampled every 2 s for 11 minutes, was 10.3 s.
FLAT_SPREAD = 16
# How long one tile may take to give its first payload, and to accept TCP and finish TLS.
PROBE_SECONDS = 40
# How long the viewer path waits for every mode's tiles to run before it probes what it has. A
# tile still not running then fails its probe as "the tile is not running".
SETTLE_SECONDS = 600
# How much longer than the settle wait the viewer path waits while the coordinator reports that
# EC2 refused a launch of a host serving the run's modes for the account's quota (`fleet_cause`:
# the GPU hosts, or the renders host for Pages). Of the GPU hosts' G vCPU quota: staging and prod
# share the on-demand quota in us-east-1 (384 vCPU, ejc3/aws#1036), and a terminated g4dn.metal
# keeps counting against it while it shuts down, so a wake within about 21 minutes of a sleep is
# refused its host. From the coordinators' logs, 2026-11-22 to 2026-12-15: refusals lasted 8 to
# 22.5 minutes after a wake and cleared 20 to 21 minutes after the hosts holding the quota were
# terminated; the tiles then ran within 2.5 minutes. While refusals are reported the wait runs
# to `settle_seconds` after the last one, and no further than this past its own end. The tiles
# still have to run and send pixels: the hold moves when the probes start, not what they need.
QUOTA_HOLD_SECONDS = 1500
HOLD_SECONDS = 1800
CONNECT_SECONDS = 10
# Control endpoints that say whether this viewer has a family at all: Cloudflare's resolver,
# on 443, in each family.
CONTROL = {"v4": ("1.1.1.1", 443), "v6": ("2606:4700:4700::1111", 443)}


def reaches(family, timeout=10):
    """Whether this viewer opens a TCP connection over `family` to a public control endpoint."""
    try:
        with socket.socket(FAMILIES[family][0], socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(CONTROL[family])
        return True
    except OSError:
        return False


def prove_viewer(family, single):
    """A check of one family needs a viewer that has it; with `single`, one that has no other,
    so a pass is a pass for viewers that have only this family."""
    if not reaches(family):
        raise RuntimeError("this viewer has no route in the family it checks")
    other = "v6" if family == "v4" else "v4"
    if single and reaches(other):
        raise AssertionError("this viewer is not single-family: it reaches the other family too")


def tiles_of(state, mode):
    """The tiles the coordinator reports for `mode`, as (half, tile); None when it reports no
    such mode at all."""
    if mode == "wall":
        return [(t.get("half"), t) for t in state.get("tiles") or []] or None
    if mode == "aggregate":
        return [(a.get("half"), a) for a in state.get("aggregates") or []]
    if mode == "starts":
        view = state.get("starts")
        # The GPU host's board, wherever the coordinator lists it: a host of Starts' own
        # (`kind` "starts") is no host of the image release a smoke decides
        # (fleet/ami/release_gate.py). A coordinator from before the list, which a prod rollback
        # can put back, names only GPU hosts.
        if isinstance(view, dict) and "hosts" in view:
            view = next((h for h in view["hosts"] or [] if isinstance(h, dict) and h.get("kind") == "gpu"), None)
        if not isinstance(view, dict) or not (view.get("url") or view.get("v4_url")):
            return None
        return [("fcvm", {
            "id": "starts",
            "half": "fcvm",
            "phase": "running",
            "host": view.get("host"),
            "frame_url": view.get("url"),
            "frame_url_v4": view.get("v4_url"),
        })]
    if mode == "pages":
        # One renders host serves every page's tiles on one frame socket (fleet/PROTOCOL.md,
        # "Pages mode"); the host is the probe's one tile.
        view = state.get("renders")
        if not isinstance(view, dict) or not (view.get("frame_url") or view.get("frame_url_v4")):
            return None
        # The coordinator publishes the frame names on hello, before the frame socket listens; the
        # host serves once it has reported (`report_at`) after its latest hello, unless that report
        # says `serving: false`. A hello replacing a held connection keeps the old report, and one
        # in the same millisecond cannot be told from a new one; the host reports on a schedule.
        report, at = view.get("report"), view.get("report_at")
        hello = max((h.get("last_at") for h in ((state.get("fleet") or {}).get("agents") or {}).get("hosts") or []
                     if isinstance(h, dict) and h.get("name") == view.get("host") and type(h.get("last_at")) is int),
                    default=None)
        reported = (type(at) is int and (hello is None or at > hello)
                    and isinstance(report, dict) and report.get("serving") is not False)
        return [("fcvm", {
            "id": "renders",
            "half": "fcvm",
            "phase": "running" if reported else "starting",
            "host": view.get("host"),
            "pages": view.get("pages"),
            "frame_url": view.get("frame_url"),
            "frame_url_v4": view.get("frame_url_v4"),
        })]
    view = state.get(mode)
    if not isinstance(view, dict) or not view.get("tiles"):
        return None
    return [("fcvm", t) for t in view["tiles"]]


def mine(tile, viewer):
    return bool(tile.get("borrowed")) and (tile["borrowed"] or {}).get("viewer") == viewer


def private(tile, viewer):
    """Lent to another viewer with its stream withdrawn from everyone else (a wall tile, a phone,
    a sandbox): not this viewer's to check. A lent Minecraft server keeps its URLs, since everyone
    watches it, so it is checked like any other."""
    return (bool(tile.get("borrowed")) and not mine(tile, viewer)
            and not tile.get("frame_url") and not tile.get("frame_url_v4"))


def settled(state, modes, viewer=None):
    """Every tile of every mode is running (a tile lent to another viewer is left out: its stream
    is its viewer's), and the potato game has players."""
    for mode in modes:
        if mode == "potato":
            potato = state.get("potato")
            if not isinstance(potato, dict) or not potato.get("capacity"):
                return False
            continue
        tiles = tiles_of(state, mode)
        if not tiles:
            return False
        for _, t in tiles:
            if t.get("phase") not in ("running", "borrowed") and not private(t, viewer):
                return False
    return True


def attribution_digest(instance):
    """How a probe names the instance that served it in the summary line: a digest, because the
    ids are not printed in this public repository's logs. fleet/ami/release_gate.py computes the
    same one over the release gate's instance ids (test_release.py pins the two together)."""
    return hashlib.sha256(b"fcvm-release-gate\0" + instance.encode()).hexdigest()


def ec2_instance(vm):
    """The EC2 instance id in an EC2 tile's `vm`, which the coordinator reports as
    `<region>/<instance id>` (src/fleet/coord/ec2_aws.rs); None for anything else."""
    m = re.fullmatch(r"[a-z]{2}(?:-[a-z]+)+-[0-9]+/(i-[0-9a-f]{17})", vm or "")
    return m.group(1) if m else None


def agents_line(state, observed_at):
    """What the release gate's no-agent verdict reads (fleet/ami/release_gate.py): the
    coordinator's record of every host whose agent registered (/live fleet.agents, named by EC2
    instance id) since `since`, its start or resume, by digest, and when it was read. No host id
    is printed. None when the snapshot carries no record."""
    agents = (state.get("fleet") or {}).get("agents")
    if not isinstance(agents, dict) or type(agents.get("since")) is not int or not isinstance(agents.get("hosts"), list):
        return None
    names = [h["name"] for h in agents["hosts"] if isinstance(h, dict) and isinstance(h.get("name"), str) and h["name"]]
    return {"since": agents["since"], "registered": sorted(attribution_digest(n) for n in names),
            "observed_at": observed_at}


def tile_attribution(tile):
    """The (host instance ids, tile instance ids) /live reports serving a tile: a GPU host's tile,
    phone, sandbox, server or aggregate names its host; an EC2 tile names the instance it runs on
    (`vm`); the EC2 half's aggregate relays its tiles' frames (`sweep_jobs` lists their instances
    under `_instances`). Empty when /live names none, as for a Lambda tile, whose `vm` is a Lambda
    environment on an instance the fleet cannot see."""
    if tile.get("_instances") is not None:
        return [], list(tile["_instances"])
    if tile.get("half") == "ec2":
        instance = ec2_instance(tile.get("vm"))
        return [], [instance] if instance else []
    return [tile["host"]] if tile.get("host") else [], []


class Probe:
    """One viewer-path check's outcome: the mode, the tile id, the family, what was proved or the
    step that failed and its fixed text. Printed as one JSON line; no URL, host or token."""

    def __init__(self, mode, tile, family, attribution=([], [])):
        self.mode, self.tile, self.family = mode, tile, family
        self.step, self.ok, self.error, self.detail = "start", False, None, {}
        self.image_failure = False
        # What a failed check saw that attributes it (numbers and fixed words only).
        self.seen = None
        # The host and tile instance ids /live reported serving it; only digests are printed,
        # and only in the summary line (`attributed`).
        self.hosts, self.instances = list(attribution[0]), list(attribution[1])
        # Why the fleet runs no such tile, when its snapshot says (`fleet_cause`), fixed text.
        self.cause = None
        # "std" for the one wall stream asked for without the page's large-screen quality.
        self.quality = None

    def attributed(self):
        verdict = "pass" if self.ok else "image_failure" if self.image_failure else "inconclusive"
        return {"mode": self.mode, "tile": self.tile, "ok": self.ok, "verdict": verdict,
                "hosts": [attribution_digest(h) for h in self.hosts],
                "instances": [attribution_digest(i) for i in self.instances]}

    def line(self):
        out = {"mode": self.mode, "tile": self.tile, "family": self.family, "ok": self.ok}
        if self.quality is not None:
            out["q"] = self.quality
        if self.ok:
            out.update(self.detail)
        else:
            out.update(step=self.step, errorType=self.error[0], error=self.error[1])
            if self.seen is not None:
                out["seen"] = self.seen
            if self.cause is not None:
                out["cause"] = self.cause
        return out


def fixed(error):
    """Fixed text for a probe's exception (describe(), plus timeouts and TLS's own reason code)."""
    text = describe(error)
    if text is None and isinstance(error, (TimeoutError, socket.timeout)):
        text = "timed out"
    if text is None and isinstance(error, ssl.SSLError):
        reason = str(getattr(error, "reason", None) or "")
        text = "TLS " + (reason if re.fullmatch(r"[A-Z0-9_]{1,64}", reason) else "failure")
    return type(error).__name__, text


def host_local():
    """A host-image acceptance checks the host from the host itself (fleet/tools/
    viewer-acceptance.sh): SMOKE_HOST_LOCAL=<public IPv4>=<private IPv4> names the host's public
    IPv4 address, which a launch name resolves to, and the private address it is reached on
    without leaving the host. Traffic to the public address leaves the instance and crosses its
    security group, which is the staging smoke's and ejc3/aws's test of the range to check; the
    image's own check is of the bridges and servers behind the published ports. Only with a
    loopback coordinator (SMOKE_LIVE_URL). None otherwise."""
    value = os.environ.get("SMOKE_HOST_LOCAL")
    if not value:
        return None
    if not os.environ.get("SMOKE_LIVE_URL"):
        raise ValueError("SMOKE_HOST_LOCAL is for a host-image acceptance's loopback coordinator only")
    public, _, private = value.partition("=")
    public, private = ipaddress.ip_address(public), ipaddress.ip_address(private)
    if public.version != 4 or private.version != 4 or not public.is_global or private.is_global:
        raise ValueError("SMOKE_HOST_LOCAL must map a public IPv4 address to a private one")
    return public, private


def lookup(host, family, resolvers):
    """The global addresses of a launch name in `family`, from the first resolver that answers
    with any: a viewer's browser gets them through public DNS too. Under SMOKE_HOST_LOCAL the
    host's public IPv4 address is reached on its private one."""
    qtype = FAMILIES[family][1]
    local = host_local()
    for resolver in resolvers:
        try:
            found, _ = resolve(resolver, host, qtype, 5)
        except (OSError, ValueError, AssertionError):
            continue
        found = [a for a in found if a.is_global]
        if found:
            return [local[1] if local and a == local[0] else a for a in found]
    raise AssertionError("the launch name has no global address in this family")


def tls_context():
    """The trust a viewer has: the system's, or a host-image acceptance's throwaway CA."""
    ca = os.environ.get("SMOKE_CA_FILE")
    return ssl.create_default_context(cafile=ca) if ca else ssl.create_default_context()


def opener(family, resolvers):
    """A Socket opener that goes through public DNS to an address of `family` only."""
    def open_tls(host, port):
        last = None
        for address in lookup(host, family, resolvers):
            try:
                raw = socket.create_connection((str(address), port), timeout=CONNECT_SECONDS)
            except OSError as error:
                last = error
                continue
            try:
                raw.settimeout(CONNECT_SECONDS)
                return tls_context().wrap_socket(raw, server_hostname=host)
            except OSError as error:
                raw.close()
                last = error
        raise last or RuntimeError("no reachable public endpoint in this family")
    return open_tls


def decode(units, width, height):
    """The first picture of `units` (Annex-B access units from a keyframe) as 8-bit luma,
    through ffmpeg; the decoded bytes."""
    ffmpeg = shutil.which("ffmpeg")
    if ffmpeg is None:
        raise RuntimeError("ffmpeg is not installed: frames cannot be decoded")
    out = subprocess.run([ffmpeg, "-v", "error", "-f", "h264", "-i", "pipe:0", "-frames:v", "1",
                          "-f", "rawvideo", "-pix_fmt", "gray", "pipe:1"],
                         input=b"".join(units), capture_output=True, timeout=30)
    if out.returncode != 0 or len(out.stdout) < width * height:
        raise AssertionError("the tile's frames did not decode to a picture")
    return out.stdout[:width * height]


def prove_stream(connection, deadline, probe):
    """A frame stream: its header, then FCVF frames that decode to a picture that is not flat.
    A flat picture is followed by the next keyframe's (a renderer sends one at least every 2 s)
    until one is not flat or the probe's time is up. Returns the size and luma spread of the
    first picture that is not flat, and how many flat ones came before it."""
    header, units, size, flat = None, [], None, []
    probe.step = "stream header"

    def judge():
        """The picture of `units`: the probe's detail when it is not flat, else None."""
        picture = decode(units, *size)
        spread = max(picture) - min(picture)
        if spread >= FLAT_SPREAD:
            detail = {"width": size[0], "height": size[1], "lumaSpread": spread}
            if flat:
                detail["flatPictures"] = len(flat)
            return detail
        flat.append((spread, round(sum(picture) / len(picture))))
        return None

    while time.monotonic() < deadline:
        try:
            opcode, payload = connection.message(deadline)
        except TimeoutError:
            if not flat:
                raise
            break
        if opcode == 1 and header is None:
            try:
                header = json.loads(payload)
            except ValueError:
                raise AssertionError("the stream's header is not JSON")
            if not isinstance(header, dict) or not re.fullmatch(r"avc1\.[0-9A-Fa-f]{6}", str(header.get("codec"))):
                raise AssertionError("the stream's header names no H.264 codec")
            probe.step = "first keyframe"
            continue
        if opcode != 2:
            continue
        if header is None:
            raise AssertionError("a frame arrived before the stream's header")
        if len(payload) < 26 or payload[:5] != b"FCVF\x01":
            raise InvalidViewerPayload("a frame message without FCVF framing")
        keyframe, (width, height) = payload[5] & 1, struct.unpack("<HH", payload[6:10])
        if not units and not keyframe:
            continue
        if not width or not height:
            raise InvalidViewerPayload("a frame of zero size")
        size = size or (width, height)
        units.append(payload[22:])
        probe.step = "decode"
        if len(units) >= 4:
            detail = judge()
            if detail:
                return detail
            units, size = [], None
            probe.step = "a picture that is not flat"
    if units:
        detail = judge()
        if detail:
            return detail
    if not flat:
        raise TimeoutError("the tile sent no keyframe in time")
    probe.seen = {"flatPictures": len(flat), "lumaSpreadMax": max(s for s, _ in flat),
                  "lumaMean": [m for _, m in flat][:10]}
    raise AssertionError("every picture the tile sent is flat: a blank tile")


def prove_view(connection, slot, deadline, probe):
    """A Minecraft view socket: its hello for this server, then the map it draws."""
    probe.step = "view hello"
    hello = None
    while time.monotonic() < deadline:
        opcode, payload = connection.message(deadline)
        if opcode != 1:
            continue
        try:
            message = json.loads(payload)
        except ValueError:
            raise AssertionError("a view message is not JSON")
        kind = message.get("type") if isinstance(message, dict) else None
        if hello is None:
            if kind != "hello" or message.get("tile") != slot:
                raise AssertionError("the view socket's first message is not this server's hello")
            hello = message
            probe.step = "view map"
            continue
        if kind != "map":
            continue
        region = message.get("region")
        if not isinstance(region, dict):
            raise InvalidViewerPayload("the view's map region is not a grid")
        w, h = region.get("w"), region.get("h")
        if not (type(w) is int and type(h) is int and w > 0 and h > 0 and w * h <= 1 << 20):
            raise InvalidViewerPayload("the view's map region is not a grid")
        try:
            cells = base64.b64decode(message.get("cells") or "", validate=True)
        except (TypeError, ValueError):
            raise InvalidViewerPayload("the view's map cells are not base64")
        if len(cells) != w * h * 2:
            raise InvalidViewerPayload("the view's map cells do not fill its region")
        # A column the tile has not read is material 0 at height 0: a map of only those is a
        # blank tile.
        if not any(cells):
            raise AssertionError("the view's map holds no column the server has read: a blank tile")
        return {"mapColumns": w * h, "bots": hello.get("bots")}
    raise TimeoutError("the server sent no map in time")


def drive_round_trip(connection, deadline, probe):
    """A take-over's round trip: a drive message (no keys held) that the server acknowledges
    as its driver's. Until the borrow reaches the server it answers not ok; retried."""
    probe.step = "drive acknowledged"
    seq = 0
    while time.monotonic() < deadline:
        seq += 1
        connection.send({"type": "drive", "seq": seq, "keys": [], "yaw": 0})
        start = time.monotonic()
        while time.monotonic() < min(deadline, start + 2):
            try:
                opcode, payload = connection.message(min(deadline, start + 2))
            except TimeoutError:
                break
            if opcode != 1:
                continue
            message = json.loads(payload)
            if message.get("type") == "drive_ack" and message.get("seq") == seq:
                if message.get("ok") is True:
                    return {"driveAckMs": round((time.monotonic() - start) * 1000)}
                break
        time.sleep(0.5)
    raise TimeoutError("the server never acknowledged the driver")


def prove_starts(connection, deadline, probe, least=1):
    """A Starts split-flap socket (/starts/v1): its FSTR v1 keyframe, a sync round trip, and at
    `least` that many verified microVM receipts in its tick frames."""
    probe.step = "starts keyframe"
    saw_keyframe = False
    saw_sync = False
    verified = 0
    while time.monotonic() < deadline:
        opcode, payload = connection.message(deadline)
        if opcode == 1:
            try:
                message = json.loads(payload)
            except ValueError:
                raise InvalidViewerPayload("a starts text message is not JSON")
            if isinstance(message, dict) and message.get("type") == "sync_reply" and message.get("id") == 1:
                saw_sync = True
                if saw_keyframe and verified >= least:
                    return {"verifiedRecords": verified}
            continue
        if opcode != 2:
            continue
        if len(payload) < 24 or payload[:4] != b"FSTR" or payload[4] != 1:
            raise InvalidViewerPayload("the starts stream sent an invalid FSTR frame")
        frame_type = payload[5]
        if frame_type == 1:  # FRAME_KEYFRAME
            if len(payload) < 32:
                raise InvalidViewerPayload("the starts stream sent a truncated keyframe")
            cols, rows, lcount, _scene = struct.unpack_from("<HHHH", payload, 24)
            expected = 32 + cols * rows * 4 + lcount * 32
            if cols == 0 or rows == 0 or len(payload) != expected:
                raise InvalidViewerPayload("the starts stream keyframe does not match its board size")
            if not saw_keyframe:
                saw_keyframe = True
                connection.send({"type": "sync", "id": 1, "t_client_ms": 0})
                probe.step = "starts verified tick"
        elif frame_type == 0:  # FRAME_TICK
            if len(payload) < 26:
                raise InvalidViewerPayload("the starts stream sent a truncated tick")
            count = struct.unpack_from("<H", payload, 24)[0]
            if len(payload) != 26 + count * 44:
                raise InvalidViewerPayload("the starts stream tick record length is invalid")
            for i in range(count):
                flags = payload[26 + i * 44 + 7]
                if (flags & 1) and not (flags & 16):
                    verified += 1
            if saw_keyframe and saw_sync and verified >= least:
                return {"verifiedRecords": verified}
    if not saw_keyframe:
        raise TimeoutError("the starts stream sent no keyframe in time")
    if not saw_sync:
        raise TimeoutError("the starts stream did not answer sync in time")
    raise TimeoutError("the starts stream sent no verified VM receipt in time")


# How long a host's grant lasts unused (GRANT_SECS in src/fleet/socket_content.rs), and how long the
# expiry check holds one past it.
GRANT_SECONDS = 60
GRANT_PAST_SECONDS = 3
# The most any answer of the checks below is waited for: a hang guard.
ADMISSION_CHECK_SECONDS = 60


def forge(token, viewer=None, expired=False):
    """`token` (v1.<expiry>.<viewer>.<mac>) with a mac of random bytes, or its own mac over another
    viewer or an expiry that has passed: never one a host made."""
    version, expiry, rest = token.split(".", 2)
    name, mac = rest.rsplit(".", 1)
    if viewer is None and not expired:
        mac = base64.urlsafe_b64encode(os.urandom(32)).decode().rstrip("=")
    return ".".join((version, str(int(time.time()) - 60) if expired else expiry, viewer or name, mac))


def refused_socket(connect, first, probe):
    """A viewer's socket whose first message is `first` (None: it sends none) gets nothing and is
    closed with 1008. Anything else fails: a frame, a text, another close, or no close in time."""
    connection = connect()
    try:
        if first is not None:
            connection.send(first)
        try:
            connection.message(time.monotonic() + ADMISSION_CHECK_SECONDS)
        except WebSocketClosed as closed:
            if closed.code != 1008:
                probe.seen = {"closeCode": closed.code}
                raise AssertionError("a socket without a valid admission was not refused with 1008")
            return
        except TimeoutError:
            raise AssertionError("a socket without a valid admission was left open") from None
        raise AssertionError("a socket without a valid admission was served")
    finally:
        connection.close()


def refused_content(fetch, path, bearer, probe):
    """A fetch with `bearer` (None: no Authorization header) is answered 401 with no body."""
    status, body = fetch(path, {} if bearer is None else {"Authorization": "Bearer " + bearer})
    if status != 401 or body:
        probe.seen = {"status": status, "bytes": len(body)}
        raise AssertionError("content of an admitted socket was not refused to a fetch without its grant")


def starts_answer(connection, message, wanted, deadline):
    """The Starts host's text answer to `message`: the first of type `wanted`."""
    connection.send(message)
    while True:
        opcode, payload = connection.message(deadline)
        if opcode == 1:
            answer = json.loads(payload)
            if isinstance(answer, dict) and answer.get("type") == wanted:
                return answer


def verified_second(connection, deadline):
    """The second of a verified receipt in the stream, as the host buckets them: its pong's."""
    while True:
        opcode, payload = connection.message(deadline)
        if opcode != 2 or payload[:4] != b"FSTR" or payload[5] != 0:
            continue
        base_us = struct.unpack_from("<Q", payload, 16)[0]
        for i in range(struct.unpack_from("<H", payload, 24)[0]):
            at = 26 + i * 44
            start_du, ready_us, ping_us, pong_us = struct.unpack_from("<iIII", payload, at + 16)
            if (payload[at + 7] & 1) and not (payload[at + 7] & 16):
                return max(0, base_us + start_du + ready_us + ping_us + pong_us) // 1_000_000


def outlast_grant(connection):
    """Read an open socket until a grant it gave before this has ended."""
    until = time.monotonic() + GRANT_SECONDS + GRANT_PAST_SECONDS
    while time.monotonic() < until:
        with contextlib.suppress(TimeoutError):
            connection.message(until)


def refused_admissions(connect, admit, probe):
    """The host's socket opens to nobody without a valid admission: none at all, another first
    message, a forged one, and one whose viewer or expiry was changed are each refused."""
    if admit is None:
        raise AssertionError("the coordinator gave no admission to check refusals with")
    probe.step = "a socket without a valid admission"
    for first in (None, {"type": "sync", "id": 1, "t_client_ms": 0}, {"admit": forge(admit)},
                  {"admit": forge(admit, viewer="v-0")}, {"admit": forge(admit, expired=True)}):
        refused_socket(connect, first, probe)


def prove_grants(connection, probe, connect, fetch, path, admit, grant, one_a_viewer, expiry):
    """What `path` gives belongs to the socket a grant came over (fleet/PROTOCOL.md, "Content of an
    admitted socket"): `grant(connection)` is a new one, which opens its content once, and nothing
    else does: no grant, a forged one, the admission itself, a used one, one of another socket's,
    one whose socket has ended and, with `expiry`, one held past its minute. With `one_a_viewer` a
    second socket of the smoke's one viewer closes the first, as the host's protocol says. Returns
    the content first given and the socket that is still open."""
    def opened(of, bearer=None):
        # A 404 is a grant taken for content that has gone since (an image its tile moved on from).
        by = time.monotonic() + ADMISSION_CHECK_SECONDS
        while True:
            bearer = bearer or grant(of)
            status, body = fetch(path, {"Authorization": "Bearer " + bearer})
            if status == 200:
                return bearer, body
            if status != 404 or time.monotonic() > by:
                probe.seen = {"status": status}
                raise AssertionError("the host did not give an admitted socket's content for its grant")
            bearer = None
    probe.step = "content with its grant"
    mine, body = opened(connection)
    probe.step = "content without its grant"
    for bearer in (None, forge(mine), forge(mine, viewer="x.1.1"), admit, mine):
        refused_content(fetch, path, bearer, probe)
    probe.step = "content with another socket's grant"
    held = grant(connection)
    other = connect()
    other.send({"admit": admit})
    theirs = grant(other)
    refused_content(fetch, path, held.rsplit(".", 1)[0] + "." + theirs.rsplit(".", 1)[1], probe)
    if one_a_viewer:
        ended, left = connection, other
        try:
            by = time.monotonic() + ADMISSION_CHECK_SECONDS
            while True:
                ended.message(by)
        except WebSocketClosed as closed:
            if closed.code != 1008:
                probe.seen = {"closeCode": closed.code}
                raise AssertionError("a viewer's older socket was not closed with 1008") from None
        except TimeoutError:
            raise AssertionError("a viewer's older socket was left open") from None
        last = held
        opened(other, theirs)
    else:
        ended, left = other, connection
        last = grant(other)
        # Refused above, not spent: each still opens its own.
        opened(other, theirs)
        opened(connection, held)
        ended.send(struct.pack(">H", 1000), 8)
    if not ended.gone(time.monotonic() + ADMISSION_CHECK_SECONDS):
        raise AssertionError("the host left a closed socket open")
    ended.close()
    refused_content(fetch, path, last, probe)
    if expiry:
        probe.step = "content with an expired grant"
        late = grant(left)
        outlast_grant(left)
        refused_content(fetch, path, late, probe)
        # The socket is open still: it was the grant that ended.
        opened(left)
    return body, left


def prove_audit(connection, probe, connect, fetch, admit, always=False, expiry=False):
    """A Starts host's receipts (`GET /starts/audit`) belong to an admitted socket, and its stream
    opens to nobody else. `connect()` opens a socket to the host, `fetch(path, headers)` gives a
    status and a body.

    A host that does not say it gives grants (`audit` in its sync reply) has an image from before
    them: that fails with `always`, and otherwise nothing is checked and the output says so."""
    deadline = lambda: time.monotonic() + ADMISSION_CHECK_SECONDS
    probe.step = "the host gives grants"
    if starts_answer(connection, {"type": "sync", "id": 2, "t_client_ms": 0}, "sync_reply", deadline()).get("audit") is not True:
        if always:
            raise AssertionError("the Starts host gives no grants for its receipts")
        return {"admissionChecks": "not run: the host gives no grants"}
    refused_admissions(connect, admit, probe)
    probe.step = "a second's receipts"
    second = verified_second(connection, deadline())

    def grant(of):
        given = starts_answer(of, {"type": "audit", "sec": second}, "audit", deadline()).get("grant")
        if not isinstance(given, str) or not given:
            raise AssertionError("the Starts host gave an admitted socket no grant")
        return given

    body, _ = prove_grants(connection, probe, connect, fetch, "/starts/audit", admit, grant, False, expiry)
    probe.step = "a second's receipts"
    try:
        receipts = [json.loads(line) for line in body.splitlines()]
    except ValueError:
        raise AssertionError("a second's receipts are not NDJSON") from None
    if not receipts or not all(isinstance(r, dict) and "mac_tag" in r for r in receipts):
        raise AssertionError("a second's receipts hold no receipt")
    return {"admissionChecks": "passed", "receipts": len(receipts), **({"expiryChecked": True} if expiry else {})}


# The rate the Starts host exists for (fleet/starts: 1,000 verified starts a second), measured over
# the stream's own seconds: the first STARTS_WARM_SECONDS summaries are warm-up, the next
# STARTS_WINDOW_SECONDS are counted.
STARTS_WARM_SECONDS = 30
STARTS_WINDOW_SECONDS = 30
STARTS_LEAST_PER_SECOND = 1000


def starts_least(rate):
    """The mean the probe requires of a Starts host that says it aims at `rate` a second (its entry's
    `rate`): 95% of it, and never less than STARTS_LEAST_PER_SECOND."""
    aimed = rate if isinstance(rate, int) and not isinstance(rate, bool) else 0
    return max(STARTS_LEAST_PER_SECOND, aimed * 95 // 100)


# The most a rate probe waits for its stream beyond the seconds it measures: a hang guard.
STARTS_RATE_HANG_SECONDS = STARTS_WARM_SECONDS + STARTS_WINDOW_SECONDS + 120


# The modes by their byte in a frame's header (StartsMode in fleet/starts/src/stream.rs).
STARTS_MODES = ("ping", "remember", "show")


def prove_starts_rate(connection, deadline, probe, warm=STARTS_WARM_SECONDS, seconds=STARTS_WINDOW_SECONDS,
                      least=STARTS_LEAST_PER_SECOND):
    """A Starts socket's rate. The board starts in Show, where only changed tiles start VMs, so the
    probe selects Ping, the mode the rate is for, and puts back the mode and scene it found while
    the board is still in that Ping: a mode a viewer chose meanwhile stays theirs. Then: its keyframe and a sync round trip, then `seconds` consecutive second
    summaries after `warm` of them. The receipts are counted from the tick records themselves, each in
    the second its pong came back (as the server buckets them), and the summaries must say what was
    counted. The mean must reach `least` a second and every start in the window must be verified.
    The whole window must be in Ping. A viewer who takes the board out of it has the count start over,
    once: the probe asks for Ping again, and puts back what they chose. `probe.seen` has the mode of
    every second read, as runs, so a board in another mode is not taken for a slow host (#3186).
    Time is the stream's seconds, so a slow runner reads the same stream the same way."""
    board = {}
    try:
        return _measure_starts_rate(connection, deadline, probe, warm, seconds, least, board)
    finally:
        # Until a frame shows Ping the host may not have applied it yet, and it is still ours.
        if "found" in board and (board["latest"] == "ping" or not board["pinged"]):
            mode, scene = board["found"]
            # A socket that has gone cannot be told, and its own failure is the one to report.
            with contextlib.suppress(OSError):
                connection.send({"type": "mode", "mode": mode})
                connection.send({"type": "scene", "scene_id": scene})


def board_mode(changes, second):
    """What the board was in during one of the stream's seconds: a mode other than Ping if it was in
    one for any part of it. `changes` is (second, mode) for each frame that showed a new mode, by the
    time the host stamped on the frame. A summary comes after its second, several at once when the
    host held them back, so the order they arrive in does not say which second was in which mode."""
    found = "ping"
    for i, (since, mode) in enumerate(changes):
        if mode != "ping" and (i == 0 or since <= second) and (i + 1 == len(changes) or second <= changes[i + 1][0]):
            found = mode
    return found


def mode_runs(changes, seconds):
    """The mode of each of `seconds` as [mode, seconds] runs, in order."""
    return [[mode, len(list(run))] for mode, run in itertools.groupby(board_mode(changes, sec) for sec in seconds)]


def _measure_starts_rate(connection, deadline, probe, warm, seconds, least, board):
    """`prove_starts_rate`'s reading of the socket; `board` takes the mode and scene it found, the
    latest frame's mode, and whether any frame since showed the Ping it asked for."""
    probe.step = "starts keyframe"
    saw_keyframe = saw_sync = False
    counted, unverified, ready = {}, {}, {}
    # `heard` is every second summarised; after a viewer took the board, `summaries` holds none before `first`.
    summaries, heard, changes, retaken, first = [], [], [], False, 0
    while time.monotonic() < deadline:
        opcode, payload = connection.message(deadline)
        if opcode == 1:
            try:
                message = json.loads(payload)
            except ValueError:
                raise InvalidViewerPayload("a starts text message is not JSON")
            if isinstance(message, dict) and message.get("type") == "sync_reply" and message.get("id") == 1:
                saw_sync = True
            continue
        if opcode != 2:
            continue
        if len(payload) < 24 or payload[:4] != b"FSTR" or payload[4] != 1:
            raise InvalidViewerPayload("the starts stream sent an invalid FSTR frame")
        frame_type = payload[5]
        if payload[6] >= len(STARTS_MODES):
            raise InvalidViewerPayload("the starts stream sent a frame that names no mode")
        mode, now = STARTS_MODES[payload[6]], struct.unpack_from("<Q", payload, 16)[0] // 1_000_000
        changed = frame_type != 2 and (not changes or changes[-1][1] != mode)
        if changed:
            changes.append((now, mode))
        if "found" in board:
            board["latest"] = mode
            if mode != "ping":
                if board["pinged"]:
                    if retaken:
                        probe.seen = {"modes": mode_runs(changes, heard + [now])}
                        raise AssertionError("another viewer took the starts board out of Ping again, so its rate was not read")
                    retaken, first, board["pinged"] = True, now, False
                    summaries.clear()
                    connection.send({"type": "mode", "mode": "ping"})
                # Until Ping is back, what a viewer chose last is what is put back.
                board["found"] = (mode, board["found"][1])
            else:
                board["pinged"] = True
                if changed and retaken:
                    first = now + 1
                    summaries.clear()
        if frame_type == 1:  # FRAME_KEYFRAME
            if len(payload) < 32:
                raise InvalidViewerPayload("the starts stream sent a truncated keyframe")
            cols, rows, lcount, scene = struct.unpack_from("<HHHH", payload, 24)
            if cols == 0 or rows == 0 or len(payload) != 32 + cols * rows * 4 + lcount * 32:
                raise InvalidViewerPayload("the starts stream keyframe does not match its board size")
            if not saw_keyframe:
                board.update(found=(mode, scene), latest=mode, pinged=False)
                saw_keyframe = True
                connection.send({"type": "mode", "mode": "ping"})
                connection.send({"type": "sync", "id": 1, "t_client_ms": 0})
                probe.step = "starts rate"
            else:
                board["found"] = (board["found"][0], scene)
        elif frame_type == 0:  # FRAME_TICK
            if len(payload) < 26:
                raise InvalidViewerPayload("the starts stream sent a truncated tick")
            count = struct.unpack_from("<H", payload, 24)[0]
            if len(payload) != 26 + count * 44:
                raise InvalidViewerPayload("the starts stream tick record length is invalid")
            base_us = struct.unpack_from("<Q", payload, 16)[0]
            for i in range(count):
                at = 26 + i * 44
                flags = payload[at + 7]
                start_du, ready_us, ping_us, pong_us = struct.unpack_from("<iIII", payload, at + 16)
                second = max(0, base_us + start_du + ready_us + ping_us + pong_us) // 1_000_000
                if (flags & 1) and not (flags & 16):
                    counted[second] = counted.get(second, 0) + 1
                    ready.setdefault(second, []).append(ready_us)
                else:
                    unverified[second] = unverified.get(second, 0) + 1
        elif frame_type == 2:  # FRAME_SECOND_SUMMARY
            if len(payload) != 72:
                raise InvalidViewerPayload("the starts stream sent an invalid second summary")
            second, verified, failed = struct.unpack_from("<QII", payload, 24)
            heard.append(second)
            if second < first:
                continue
            summaries.append((second, verified, failed))
            if len(summaries) < warm + seconds:
                continue
            if not (saw_keyframe and saw_sync):
                raise TimeoutError("the starts stream did not answer sync in time")
            window = summaries[warm:]
            per_second = [counted.get(sec, 0) for sec, _, _ in window]
            mean = sum(per_second) / seconds
            probe.seen = {"meanPerS": round(mean, 1), "lowestPerS": min(per_second), "secondsMeasured": seconds,
                          "modes": mode_runs(changes, heard)}
            if any(board_mode(changes, sec) != "ping" for sec, _, _ in window):
                raise AssertionError("the starts board was not in Ping for the whole measured window")
            if any(sec != window[0][0] + i for i, (sec, _, _) in enumerate(window)):
                raise AssertionError("the starts stream skipped a second in the measured window")
            if any(failed or unverified.get(sec) for sec, _, failed in window):
                raise AssertionError("a start in the measured window was not verified")
            if any(verified != counted.get(sec, 0) for sec, verified, _ in window):
                raise AssertionError("the starts stream's second summaries disagree with its receipts")
            if mean < least:
                raise AssertionError("the starts host's verified receipts averaged under the required rate")
            values = sorted(v for sec, _, _ in window for v in ready.get(sec, []))
            return {"meanPerS": round(mean, 1), "lowestPerS": min(per_second), "secondsMeasured": seconds,
                    "readyP50Ms": round(percentile(values, 0.5) / 1000, 1),
                    "readyP90Ms": round(percentile(values, 0.9) / 1000, 1), "summariesAgree": True}
    if not saw_keyframe:
        raise TimeoutError("the starts stream sent no keyframe in time")
    raise TimeoutError("the starts stream ended before its measured window did")


# The two halves Pages mode draws, each a tile per page (SIDES in fleet/web/core/pages-frames.ts).
PAGES_SIDES = ("fcvm", "kitesurf")
# A render made more than this before the frame socket's hello is one the host kept, not news
# (KEPT_BEFORE_HELLO_MS in fleet/web/core/pages-frames.ts): it does not show the host renders now.
KEPT_BEFORE_HELLO_MS = 5000
# The least size of a page's screenshot: the renderer's is 1280x720 (fleet/PROTOCOL.md, "The frame
# socket"), and anything under half that each way is not a rendered page.
PAGE_MIN_SIZE = (640, 360)
# How long one renders host has to show every tile: one socket, and an image fetch per tile.
PAGES_PROBE_SECONDS = 120
# The most of one image the probe reads; the recorded campaign's were 17 to 160 KB.
SHOT_LIMIT = 8 << 20
# How long the probe reads the frame socket before each image fetch, so the fetch is of each
# tile's latest render: the host queues one every 500 ms a tile while a fetch runs
# (src/fleet/renders/frames.rs) and keeps four images a tile (shots.rs KEPT_PER_TILE).
PAGES_DRAIN_SECONDS = 0.1


def decode_picture(body):
    """A JPEG's first picture as 8-bit luma, through ffmpeg: (width, height, bytes)."""
    ffmpeg = shutil.which("ffmpeg")
    if ffmpeg is None:
        raise RuntimeError("ffmpeg is not installed: frames cannot be decoded")
    out = subprocess.run([ffmpeg, "-v", "error", "-i", "pipe:0", "-frames:v", "1", "-f", "image2pipe",
                          "-c:v", "pgm", "-pix_fmt", "gray", "pipe:1"], input=body, capture_output=True, timeout=30)
    head = re.match(rb"P5\s+(\d+)\s+(\d+)\s+255\s", out.stdout)
    if out.returncode != 0 or head is None:
        raise AssertionError("a page's image did not decode to a picture")
    width, height = int(head[1]), int(head[2])
    picture = out.stdout[head.end():head.end() + width * height]
    if not width or not height or len(picture) < width * height:
        raise AssertionError("a page's image did not decode to a picture")
    return width, height, picture


def content_fetcher(open_tls, host, port):
    """GET what belongs to a socket as the page does: over HTTPS from the socket's own name and
    port (`open_tls`, in the probe's family); its status and body."""
    def fetch(path, headers=None):
        connection = http.client.HTTPSConnection(host, port, timeout=CONNECT_SECONDS)
        connection.sock = open_tls(host, port)
        try:
            connection.request("GET", path, headers={"User-Agent": "fcvm-stage-smoke/1", **(headers or {})})
            response = connection.getresponse()
            return response.status, response.read(SHOT_LIMIT)
        finally:
            connection.close()
    return fetch


def prove_pages(connection, deadline, probe, fetch, listed):
    """A renders host's frame socket (fleet/PROTOCOL.md, "The frame socket"): its hello, and for
    every page it lists on each side the page draws, a render made since the connection whose
    image (`fetch(path, headers)` with the render's grant) is the one the render names and decodes to a picture of a page's size
    that is not flat. Like the page, it fetches a tile's latest render: before each fetch it reads
    every message already sent. A flat picture, or a 404 (the tile has moved on), is followed by
    the tile's next render. `listed`, the coordinator's pages, must be the host's. Failures name
    the page by its place in the host's list."""
    probe.step = "frames hello"
    connection.send({"type": "want", "per_tile_ms": 500})
    hello = None
    while hello is None:
        opcode, payload = connection.message(deadline)
        if opcode != 1:
            continue
        try:
            hello = json.loads(payload)
        except ValueError:
            raise AssertionError("the frame socket's first message is not its hello")
        if not isinstance(hello, dict) or hello.get("type") != "hello":
            raise AssertionError("the frame socket's first message is not its hello")
    pages = hello.get("pages")
    ids = [p.get("id") for p in pages] if isinstance(pages, list) and all(isinstance(p, dict) for p in pages) else None
    if ids is None or not all(isinstance(i, str) and i for i in ids) or len(set(ids)) != len(ids):
        raise AssertionError("the renders host's page list is not a list of pages")
    if not ids:
        raise AssertionError("the renders host lists no pages")
    if not isinstance(listed, list):
        raise AssertionError("the coordinator lists no pages for the renders host")
    if [p.get("id") if isinstance(p, dict) else None for p in listed] != ids:
        raise AssertionError("the renders host's pages are not the coordinator's")
    shot, at = hello.get("shot"), hello.get("at")
    if not isinstance(shot, str) or not shot.startswith("/"):
        raise AssertionError("the frame socket's hello names no image path")
    if type(at) not in (int, float):
        raise AssertionError("the frame socket's hello carries no time")
    index = {page: i for i, page in enumerate(ids)}
    want = [(side, page) for side in PAGES_SIDES for page in ids]
    # By tile not yet shown: its latest render made since the connection, by sha256 and grant.
    pending, shown, flat, rendered = {}, {}, {}, set()
    kept = not_found = served = 0

    def read(by):
        nonlocal kept
        opcode, payload = connection.message(by)
        if opcode != 1:
            return
        try:
            m = json.loads(payload)
        except ValueError:
            raise AssertionError("a frame socket message is not JSON")
        if not isinstance(m, dict) or m.get("type") != "render" or m.get("ok") is not True:
            return
        key = (m.get("side"), m.get("page"))
        if key[1] not in index or key[0] not in PAGES_SIDES or key in shown:
            return
        rendered.add(key[0])
        made = m.get("at")
        if type(made) not in (int, float) or made < at - KEPT_BEFORE_HELLO_MS:
            kept += 1
            return
        sha = m.get("sha256")
        if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{64}", sha):
            probe.seen = {"page": index[key[1]], "side": key[0]}
            raise AssertionError("a render names no image")
        if not isinstance(m.get("grant"), str) or not m["grant"]:
            probe.seen = {"page": index[key[1]], "side": key[0]}
            raise AssertionError("a render carries no grant for its image")
        pending[key] = sha, m["grant"]

    probe.step = "a picture of every page on each side"
    while len(shown) < len(want) and time.monotonic() < deadline:
        if not pending:
            try:
                read(deadline)
            except TimeoutError:
                break
        drain_by = min(deadline, time.monotonic() + PAGES_DRAIN_SECONDS)
        while True:
            try:
                read(drain_by)
            except TimeoutError:
                break
        if not pending:
            continue
        key = next(iter(pending))
        sha, grant = pending.pop(key)
        # A fetch, hash or decode failure below names this tile; a 404, a flat picture or a pass
        # clears it, so a later failure of something else does not name it.
        probe.seen = {"page": index[key[1]], "side": key[0]}
        status, body = fetch(shot, {"Authorization": "Bearer " + grant})
        if status == 404:
            not_found += 1
            probe.seen = None
            continue  # the tile has moved on four images since: its next render is fetched instead
        if status != 200:
            raise AssertionError("the renders host did not serve an image its socket named")
        served += 1
        if hashlib.sha256(body).hexdigest() != sha:
            raise AssertionError("an image is not the one its render names")
        width, height, picture = decode_picture(body)
        if width < PAGE_MIN_SIZE[0] or height < PAGE_MIN_SIZE[1]:
            probe.seen = {"page": index[key[1]], "side": key[0], "width": width, "height": height}
            raise AssertionError("a page's picture is smaller than a rendered page")
        spread = max(picture) - min(picture)
        if spread < FLAT_SPREAD:
            flat.setdefault(key, []).append(spread)
            probe.seen = None
            continue
        shown[key] = (width, height, spread)
        probe.seen = None
    if len(shown) == len(want):
        detail = {"pages": len(ids), "tiles": len(want), "width": min(w for w, _, _ in shown.values()),
                  "height": min(h for _, h, _ in shown.values()),
                  "lumaSpreadMin": min(s for _, _, s in shown.values())}
        if flat:
            detail["flatPictures"] = sum(len(v) for v in flat.values())
        if not_found:
            detail["notFound"] = not_found
        return detail
    for side in PAGES_SIDES:
        if side not in rendered:
            probe.seen = {"side": side, "shown": len(shown), "tiles": len(want)}
            raise AssertionError("the renders host sent no picture of a side the page draws")
    blank = [k for k in want if k not in shown and k in flat]
    if blank:
        side, page = blank[0]
        probe.seen = {"page": index[page], "side": side, "flatPictures": len(flat[blank[0]]),
                      "lumaSpreadMax": max(flat[blank[0]]), "blankTiles": len(blank)}
        raise AssertionError("every picture a page's tile sent is flat: a blank tile")
    if not_found and not served:
        probe.seen = {"notFound": not_found, "shown": len(shown), "tiles": len(want)}
        raise AssertionError("the renders host answered 404 for every image its socket named")
    missing = [k for k in want if k not in shown]
    probe.seen = {"missing": [{"page": index[p], "side": s} for s, p in missing[:10]],
                  "shown": len(shown), "tiles": len(want), "keptRenders": kept, "notFound": not_found}
    raise TimeoutError("a page's tile sent no picture in time")


def prove_pages_grants(connection, probe, connect, fetch, admit):
    """A renders host's images belong to an admitted socket (prove_grants), and its frame socket
    opens to nobody else. Always checked: no renders host is from before it."""
    refused_admissions(connect, admit, probe)

    def grant(of):
        by = time.monotonic() + ADMISSION_CHECK_SECONDS
        while True:
            opcode, payload = of.message(by)
            m = json.loads(payload) if opcode == 1 else None
            if isinstance(m, dict) and m.get("type") == "render" and isinstance(m.get("grant"), str):
                return m["grant"]

    prove_grants(connection, probe, connect, fetch, "/shot", admit, grant, True, True)
    return {"admissionChecks": "passed", "expiryChecked": True}


# How long the subzone may go on answering a name the coordinator withdrew: a record's TTL
# (RECORD_TTL in src/fleet/coord/authority.rs), after which no resolver may hold it either.
WITHDRAWN_WITHIN = 60
# How long one check of withdrawn names may take, those withdrawn while it runs included: a host
# that stops, serves and stops again without end would hold the smoke otherwise. `prove` makes two
# checks, before and after that of a host that serves again, whose time is in neither. Read between
# two withdrawals, so the one being checked is finished first.
WITHDRAWALS_WITHIN = 240
# How long the coordinator may take to say that a host which served again has stopped once more:
# the module reports a change at its next one-second tick, and otherwise every five seconds.
REPORTED_WITHIN = 10


def name_answered(server, host, qtype):
    """Whether a zone's own nameserver still answers a name with an address: False only for the
    two answers that say it has none (NXDOMAIN, or no record of the type). A server failure or a
    refusal says nothing of the name and raises."""
    ident, query = dns_query(host, qtype, recursive=False)
    reply, _ = exchange(server, query, ATTRIBUTE_WITHIN)
    if len(reply) >= 12 and reply[:2] == ident and reply[2] & 0x80 and reply[3] & 0x0F == 3:
        return False
    return bool(addresses(reply, ident, query, qtype))


class RendersNames:
    """Issue #2193, from the viewer's side: while a renders host's last report says
    `serving: false`, the coordinator publishes neither of its frame names, and the names it had
    stop resolving; once it serves again it is named under a new label whose socket answers.
    `see` reads every snapshot of the run. The smoke stops no process, so a run that never meets
    a host that is not serving says "not observed", which is not a pass."""

    def __init__(self):
        self.states = self.not_serving = 0
        # The first snapshot that broke the rule: when its report was received, and the fields.
        self.broken = None
        # By host: the names it was last published under; those withdrawn, and when that was seen.
        self._named, self._down = {}, set()
        self.withdrawn = []
        # How many of `withdrawn` were checked, oldest first.
        self._checked = 0

    def see(self, state):
        view = state.get("renders")
        if not isinstance(view, dict):
            return False
        self.states += 1
        host, report = view.get("host"), view.get("report")
        names = {k: view[k] for k in ("frame_url", "frame_url_v4") if view.get(k)}
        if not isinstance(report, dict) or report.get("serving") is not False:
            if names:
                self._named[host] = names
            return False
        self.not_serving += 1
        self._down.add(host)
        if names:
            at = view.get("report_at")
            self.broken = self.broken or {"reportAt": at if type(at) is int else None, "fields": sorted(names)}
        elif host in self._named:
            self.withdrawn.append((time.monotonic(), self._named.pop(host)))
        return False

    @staticmethod
    def _host(key, url):
        """The host name of a frame name, checked as the page's own socket is."""
        return endpoint(url, "pages", "v6" if key == "frame_url" else "v4")[0]

    def prove_withdrawn(self, probe):
        """Every withdrawn name is gone from each of the zone's own nameservers within
        WITHDRAWN_WITHIN of the snapshot that withdrew it. `see` may add more meanwhile: returns
        when none is left unchecked, and raises when some still are after WITHDRAWALS_WITHIN."""
        probe.step = "the withdrawn frame names at the zone's nameservers"
        check_by = time.monotonic() + WITHDRAWALS_WITHIN
        while self._checked < len(self.withdrawn):
            if time.monotonic() >= check_by:
                probe.seen = {"checked": self._checked, "unchecked": len(self.withdrawn) - self._checked}
                raise RuntimeError("the renders host kept withdrawing frame names: not all of them were checked")
            since, names = self.withdrawn[self._checked]
            for key, url in names.items():
                host, qtype = self._host(key, url), 28 if key == "frame_url" else 1
                servers = zone_nameservers(host)
                if servers is None:
                    raise RuntimeError("the zone's nameservers could not be found")
                for server in servers:
                    asked = time.monotonic()
                    while True:
                        try:
                            answered = name_answered(server, host, qtype)
                        except (OSError, ValueError, AssertionError, struct.error):
                            answered = None
                        now = time.monotonic()
                        if answered is False:
                            break
                        if answered and now >= since + WITHDRAWN_WITHIN:
                            probe.seen = {"field": key, "seconds": round(now - since)}
                            raise AssertionError("a withdrawn frame name still resolves at the zone's own nameserver")
                        if answered is None and now >= max(since + WITHDRAWN_WITHIN, asked + CONNECT_SECONDS):
                            raise RuntimeError("a nameserver of the zone did not say whether a withdrawn frame name is gone")
                        time.sleep(1)
            self._checked += 1

    @staticmethod
    def _running(state):
        """The renders host's tile in `state` while it runs, else None."""
        tiles = tiles_of(state, "pages")
        return tiles[0][1] if tiles and tiles[0][1]["phase"] == "running" else None

    def prove_served_again(self, probe, state, family, admit, resolvers):
        """The host this run saw not serving, serving again: new names, which resolve at the
        zone's nameservers, and a socket that says hello. False when `state()`, the latest
        snapshot, shows no such host, or when a check failed and the host has since stopped
        serving once more, gone, or been given other names: what was checked is over."""
        tile = self._running(state())
        if tile is None or tile["host"] not in self._down:
            return False
        published = ("host", "frame_url", "frame_url_v4")
        try:
            self._served_again(probe, tile, family, admit, resolvers)
        except Exception:
            by = time.monotonic() + REPORTED_WITHIN
            while True:
                latest = state()
                now = self._running(latest)
                # A host that stopped has no names, and new ones once it serves again. An empty
                # state is /live connecting again: it says nothing of the host.
                if latest and (
                        now is None or any(now.get(k) != tile.get(k) for k in published)):
                    return False
                if time.monotonic() >= by:
                    raise
                time.sleep(0.2)
        return True

    def _served_again(self, probe, tile, family, admit, resolvers):
        probe.step = "the new frame names at the zone's nameservers"
        old = {self._host(key, u) for _, names in self.withdrawn for key, u in names.items()}
        for key, qtype in (("frame_url", 28), ("frame_url_v4", 1)):
            if not tile.get(key):
                continue
            host = self._host(key, tile[key])
            if host in old:
                raise AssertionError("a renders host that serves again reuses a withdrawn frame name")
            servers = zone_nameservers(host)
            if servers is None:
                raise RuntimeError("the zone's nameservers could not be found")
            if not all(name_answered(server, host, qtype) for server in servers):
                raise AssertionError("a new frame name does not resolve at the zone's own nameserver")
        probe.step = "the frame socket of a host that serves again"
        url = tile.get(FAMILIES[family][2])
        if not url:
            raise AssertionError("the coordinator publishes no URL for this tile in this family")
        endpoint(url, "pages", family)
        connection = Socket(url, opener=opener(family, resolvers))
        try:
            if admit is not None:
                connection.send({"admit": admit})
            deadline = time.monotonic() + PROBE_SECONDS
            opcode = None
            while opcode != 1:
                opcode, payload = connection.message(deadline)
            try:
                hello = json.loads(payload)
            except ValueError:
                hello = None
            if not isinstance(hello, dict) or hello.get("type") != "hello":
                raise AssertionError("the frame socket's first message is not its hello")
        finally:
            connection.close()

    def _check_unbroken(self, probe):
        if self.broken:
            probe.step = "/live: the frame names of a renders host that is not serving"
            probe.seen = self.broken
            raise AssertionError("the coordinator publishes frame names of a renders host that is not serving")

    def _probe(self, family):
        # A tile of its own: `renders` is what the viewer path's Pages probes are named.
        return Probe("pages", "renders frame names", family)

    def prove(self, state, family, admit, resolvers):
        """The run's verdict, as a Probe, from `state()`, the latest snapshot; None when no snapshot had a host that was not serving."""
        if not self.not_serving:
            return None
        probe = self._probe(family)
        try:
            self._check_unbroken(probe)
            self.prove_withdrawn(probe)
            again = self.prove_served_again(probe, state, family, admit, resolvers)
            # The names withdrawn during the socket check.
            self.prove_withdrawn(probe)
            probe.detail = {"withdrawnNames": "passed" if self._checked else "not observed",
                            "servedAgain": "passed" if again else "not observed"}
            # /live was read all the while.
            self._check_unbroken(probe)
            probe.ok = True
        except Exception as error:
            probe.error = fixed(error)
        return probe

    def report(self, probe, family):
        """Print the verdict, `prove`'s with what `see` has read since; how many failed (0 or 1).
        The line is outside the counts of the viewer path's summary line, which is printed before."""
        if self.broken and (probe is None or probe.ok):
            probe = self._probe(family)
            try:
                self._check_unbroken(probe)
            except AssertionError as error:
                probe.error = fixed(error)
        blank = self._probe(family)
        line = {"mode": blank.mode, "tile": blank.tile, "family": family} if probe is None else probe.line()
        line["check"] = "frame names while not serving"
        # A host may stop after `prove` found none that had: its names were not followed.
        unseen = "not observed before the check" if self.not_serving else "not observed"
        line["result"] = unseen if probe is None else "passed" if probe.ok else "failed"
        line.update(snapshots=self.states, notServingSnapshots=self.not_serving,
                    # Withdrawn after `prove` last looked: the result says nothing of these.
                    withdrawalsUnchecked=len(self.withdrawn) - self._checked)
        print(json.dumps(line), flush=True)
        return int(probe is not None and not probe.ok)


def probe_tile(mode, half, tile, family, admit, viewer, resolvers, takeover=None, rate=False, std=False):
    """Prove one tile over one family; the Probe. `takeover` drives a Minecraft server this
    viewer has borrowed; `rate` makes a Starts probe measure the host's rate; `std` asks a
    wall tile for std instead of mid."""
    probe = Probe(mode, tile.get("id"), family, tile_attribution(tile))
    probe.quality = "std" if std else None
    try:
        probe.step = "published URL"
        url = tile.get(FAMILIES[family][2])
        if not url:
            raise AssertionError("the coordinator publishes no URL for this tile in this family")
        host, port = endpoint(url, mode, family, half)
        probe.step = "connect"
        socket_url = url if mode in ("minecraft", "starts", "pages") else url + "?h=180"
        if mode == "wall" and not std:
            socket_url += "&q=mid"  # What the page asks for on a large screen. The other modes' stay std.
        open_tls = opener(family, resolvers)
        connection = Socket(socket_url, opener=open_tls)
        try:
            deadline = time.monotonic() + PROBE_SECONDS
            if admit is not None:
                connection.send({"admit": admit})
            elif mode == "minecraft":
                connection.send({"viewer": viewer})
            if mode == "pages":
                probe.detail = prove_pages(connection, time.monotonic() + PAGES_PROBE_SECONDS, probe,
                                           content_fetcher(open_tls, host, port), tile.get("pages"))
                probe.detail.update(prove_pages_grants(connection, probe, lambda: Socket(socket_url, opener=open_tls),
                                                       content_fetcher(open_tls, host, port), admit))
            elif mode == "starts":
                probe.detail = (prove_starts_rate(connection, time.monotonic() + STARTS_RATE_HANG_SECONDS, probe,
                                                  least=starts_least(tile.get("rate"))) if rate
                                else prove_starts(connection, deadline, probe))
                probe.detail.update(prove_audit(connection, probe, lambda: Socket(socket_url, opener=open_tls),
                                                content_fetcher(open_tls, host, port), admit, always=rate, expiry=rate))
            elif mode == "minecraft":
                probe.detail = prove_view(connection, tile.get("slot"), deadline, probe)
                if takeover:
                    probe.detail.update(drive_round_trip(connection, deadline + 20, probe))
            else:
                probe.detail = prove_stream(connection, deadline, probe)
        finally:
            connection.close()
        probe.ok = True
    except Exception as error:
        # An aggregate may relay another service. Only direct probes with one attributable
        # source can blame a host or tile image for invalid data.
        gpu_host = half == "fcvm" and len(probe.hosts) == 1 and not probe.instances
        ec2_tile = half == "ec2" and mode == "wall" and len(probe.instances) == 1 and not probe.hosts
        # A 400 is the renderer refusing the stream's options. To the plain request (std: no q),
        # from a wall tile published directly, that is its image. A 400 to q=mid is not: the
        # image may be older than the option, as would the one a rollback restores.
        bad_options = isinstance(error, UpgradeRefused) and error.status == 400 and std
        if isinstance(error, UpgradeRefused) and error.status:
            probe.seen = {"status": error.status}
        invalid = isinstance(error, InvalidViewerPayload) or (mode == "wall" and bad_options)
        probe.image_failure = invalid and mode != "aggregate" and (gpu_host or ec2_tile)
        probe.error = fixed(error)
    return probe


def probe_all(jobs, **options):
    """Run every (args) of probe_tile at once, each with `options`; the Probes, in order."""
    out = [None] * len(jobs)
    def run(i):
        out[i] = probe_tile(*jobs[i], **options)
    threads = [threading.Thread(target=run, args=(i,), name=f"probe-{i}") for i in range(len(jobs))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return out


# What a snapshot says keeps the fleet from running tiles, as fixed text: the spend ceiling's
# rest (`fleet.power.reason`), or the `scale` component degraded for a refused GPU host launch
# (`failures`, fleet/PROTOCOL.md). Seven of the eight staging and prod smoke failures of
# 2026-11-21 to 11-24 were one of these, and each line said only "the tile is not running" or
# "the coordinator reports no tiles of this mode"; the cause was in the coordinator's log.
@functools.lru_cache(maxsize=None)
def coordinator_codes(name):
    # The coordinator's own list (src/fleet/coord/hosts.rs), from the same commit.
    source = (Path(__file__).resolve().parent.parent.parent / "src/fleet/coord/hosts.rs").read_text()
    value = re.search(r"pub const " + name + r": &\[&str\] = &\[([^\]]*)\];", source)
    if value is None:
        raise ValueError("coordinator EC2 codes unavailable")
    return tuple(re.findall(r'"([A-Za-z]+)"', value[1]))


def quota_codes():
    return coordinator_codes("QUOTA_CODES")


def starts_shortage(state):
    """EC2's codes, when the coordinator says that the one reason there is no Starts host is that EC2
    refused it for want of capacity or for its price (`fleet.starts_shortage`); None otherwise: no
    such report, a host of the class listed in any condition, or another reason beside it (a failure of
    the class's scaling, the day's budget)."""
    fleet = state.get("fleet") if isinstance(state.get("fleet"), dict) else {}
    short = fleet.get("starts_shortage")
    codes = short.get("codes") if isinstance(short, dict) else None
    if not isinstance(codes, list) or not codes or not all(c in coordinator_codes("SHORTAGE_CODES") for c in codes):
        return None
    view = state.get("starts") if isinstance(state.get("starts"), dict) else {}
    if any(not isinstance(h, dict) or h.get("kind") != "gpu" for h in view.get("hosts") or []):
        return None
    return None if fleet_cause(state, mode="starts-host") else codes


# The coordinator component that scales the hosts serving a mode, and the hosts' name
# (src/fleet/coord/hosts.rs HostClass::component and noun): Pages runs on the renders host, every
# other mode on the GPU hosts (#2819). Starts too: the smoke probes a GPU host's board, so the
# Starts host's component (`scale-starts`) is no cause here.
SCALING = {"pages": ("scale-renders", "renders host"), "starts-host": ("scale-starts", "Starts host")}
GPU_SCALING = ("scale", "GPU host")


def scaling(mode):
    return SCALING.get(mode, GPU_SCALING)


def quota_cause(mode=None):
    return f"EC2 refused a {scaling(mode)[1]} launch for the account's quota"


def fleet_cause(state, half=None, mode=None):
    """The cause for a tile of `half` and `mode` (None: a whole mode, and a GPU mode). The
    scaling of the hosts that serve `mode` is a cause, and no host scaling is one for an EC2
    tile."""
    power = ((state.get("fleet") or {}).get("power") or {})
    if power.get("reason") == "budget":
        return "the day's spend ceiling holds the fleet asleep"
    if half == "ec2":
        return None
    component, noun = scaling(mode)
    for failure in state.get("failures") or []:
        if not isinstance(failure, dict) or failure.get("kind") != "coordinator_degraded" \
                or failure.get("component") != component:
            continue
        # Each refusal in the reason starts "<region> <market>: <code>: ..." (hosts.rs).
        codes = {part.split(":", 1)[0].strip() for part in str(failure.get("reason") or "").split(": ")[1:]}
        if codes & set(quota_codes()):
            return quota_cause(mode)
        return f"the coordinator's {noun} scaling is degraded"
    return None


def tile_not_running(tile):
    """What /live says of a tile that is not running, in fixed words only: its phase and its
    failure's kind (`TileFailure.kind`). The failure's message and the tile's error can name a
    host, so they are not printed."""
    failure = tile.get("failure") if isinstance(tile.get("failure"), dict) else {}
    word = lambda v: v if isinstance(v, str) and re.fullmatch(r"[a-z_-]{1,40}", v) else None
    return {"phase": word(tile.get("phase")), "failure": word(failure.get("kind")),
            "error": tile.get("error") is not None}


def sweep_jobs(state, modes, family, admit, viewer, resolvers):
    """A probe per tile of every mode (and per serving aggregate or Starts service), and a Probe
    failed already for each tile the coordinator has no running stream of and each mode it reports
    nothing of."""
    jobs, failed = [], []
    # A Pages-only run (fleet-pages-smoke.yml) checks the renders host and nothing else: the GPU
    # host's aggregates and Starts belong to the viewer smoke.
    if tuple(modes) == ("pages",):
        extra = ()
    else:
        extra = ("aggregate",) + (("starts",) if "starts" not in modes and tiles_of(state, "starts") else ())
    for mode in tuple(modes) + extra:
        if mode == "potato":
            continue
        tiles = tiles_of(state, mode)
        if tiles is None:
            p = Probe(mode, None, family)
            p.step, p.error = "coordinator state", ("AssertionError", "the coordinator reports no tiles of this mode")
            p.cause = fleet_cause(state, mode=mode)
            failed.append(p)
            continue
        for half, t in tiles:
            if mode == "aggregate" and not (t.get("frame_url") or t.get("frame_url_v4")):
                continue  # an aggregator that serves no browser: aggregation is off
            if mode == "aggregate" and t.get("half") == "ec2":
                inside = set(t.get("tiles") or [])
                t = dict(t, _instances=[ec2_instance(w.get("vm")) for w in state.get("tiles") or []
                                        if w.get("half") == "ec2" and w.get("id") in inside
                                        and ec2_instance(w.get("vm"))])
            if private(t, viewer):
                continue
            if t.get("phase", "running") not in ("running", "borrowed"):
                p = Probe(mode, t.get("id"), family, tile_attribution(t))
                p.step, p.error = "coordinator state", ("AssertionError", "the tile is not running")
                p.cause = fleet_cause(state, t.get("half"), mode)
                p.seen = tile_not_running(t)
                failed.append(p)
                continue
            jobs.append((mode, half, t, family, admit, viewer, resolvers))
    return jobs, failed


def potato_probe(family, caught, seen=None, host=None):
    """The potato game has no viewer socket: the page draws /live. A verified catch while the
    smoke watched (the round's latest catch moved) is its first real payload. Without one, the
    line carries what the watch saw (PotatoWatch)."""
    p = Probe("potato", None, family, ([host] if host else [], []))
    if caught:
        p.ok, p.detail = True, {"verifiedCatch": True}
    else:
        p.step, p.error = "verified catch", ("AssertionError", "no verified catch while the smoke watched")
        p.seen = seen
    return p


class PotatoWatch:
    """What /live said of the potato game while the smoke waited for a catch: each round seen
    (id, size, latest seq), each drop (round, reason, stage), the players' phases at the end and
    how many snapshots arrived. It tells a round that never caught from one that kept dropping,
    from no round at all, from a /live that sent nothing. A drop's `detail` and a failure's error
    are free text that can name an address, so only numbers and fixed words are kept."""

    KEEP = 10

    def __init__(self, started):
        self.started, self.last, self.snapshots = started, None, 0
        self.rounds, self.drops, self.potato = [], [], {}

    @staticmethod
    def word(value):
        return value if isinstance(value, str) and re.fullmatch(r"[a-z][a-z0-9_]{0,31}", value) else None

    @staticmethod
    def number(value):
        return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None

    def see(self, state):
        if state is self.last:
            return
        self.last, self.snapshots = state, self.snapshots + 1
        potato = state.get("potato")
        self.potato = potato if isinstance(potato, dict) else {}
        r = self.potato.get("round")
        if isinstance(r, dict):
            entry = {k: self.number(r.get(k)) for k in ("id", "size", "seq")}
            if self.rounds and self.rounds[-1]["id"] == entry["id"]:
                self.rounds[-1] = entry
            else:
                self.rounds.append(entry)
        d = self.potato.get("last_drop")
        if isinstance(d, dict):
            entry = {"round": self.number(d.get("round")), "size": self.number(d.get("size")),
                     "reason": self.word(d.get("reason")), "player": self.number(d.get("player")),
                     "seq": self.number(d.get("seq")), "stage": self.word(d.get("stage")),
                     "stageMs": self.number(d.get("stage_ms"))}
            if entry not in self.drops:
                self.drops.append(entry)

    def evidence(self, now):
        phases = {}
        for player in self.potato.get("players") or []:
            phase = self.word(player.get("phase")) if isinstance(player, dict) else None
            phases[phase or "other"] = phases.get(phase or "other", 0) + 1
        return {"watchedSeconds": round(now - self.started, 1), "snapshots": self.snapshots,
                "capacity": self.number(self.potato.get("capacity")),
                "rounds": self.rounds[-self.KEEP:], "drops": self.drops[-self.KEEP:],
                "phases": dict(sorted(phases.items()))}


def percentile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * share))]


class Soak:
    """Minecraft mode over a held seat: every server of every host, from the status rows /live
    sends about once a second (fleet/PROTOCOL.md, "Many servers: the field and the status rows"),
    beside the wall's frame rates from the snapshots. `status` and `see` take the messages,
    `report` gives the verdict: a line of numbers and fixed text. Hosts are numbered in the order
    they reported; no name or key is printed.

    A server is well in a row that has it running at `min_tps` or more. The coordinator resets
    each server 30 minutes after its launch, so a server that is briefly not running is no
    failure; one that is not well for DOWN_WITHIN seconds on end is, and so is a host that sends
    no rows, a wall tile that is down or gone, or a /live that sends no state for that long,
    whatever the reason."""

    DOWN_WITHIN = 120
    # Of a host's readings of running servers, the share that may be low or unanswered.
    LOW_SHARE = 0.01
    # A wall tile's frame rate is read from the snapshots at most this often.
    FPS_EVERY = 5
    RUNNING, NONE = 3, 255

    def __init__(self, servers, min_tps=19.5, max_busy=70.0, max_memory_percent=80.0, min_fps=29.0):
        self.servers, self.min_tps, self.max_busy = servers, min_tps, max_busy
        self.max_memory_percent, self.min_fps = max_memory_percent, min_fps
        self.start(0.0)

    def start(self, now):
        """Begin measuring: what came before (servers still starting) is dropped."""
        self.started, self.hosts, self.listed, self.fps, self.fps_at = now, {}, {}, [], None
        # Wall tiles seen, those down now (since when), and the longest outage and silence.
        self.wall, self.down, self.longest_down = set(), {}, 0.0
        self.seen_at, self.unseen = now, 0.0

    def host(self, key):
        return self.hosts.setdefault(key, {
            "last": self.started, "gap": 0.0, "rows": None, "since": {}, "longest": 0.0, "fewest": None,
            "restarts": 0, "age": {}, "readings": 0, "low": 0, "unanswered": 0, "lowest": None, "busy": [], "memory": [],
            "cpus": None, "total": None})

    def status(self, message, now):
        """A `minecraft_status` message."""
        key = message.get("host")
        try:
            rows = base64.b64decode(message.get("rows") or "", validate=True)
        except (TypeError, ValueError):
            return
        if not isinstance(key, str) or not rows or len(rows) % 8:
            return
        h = self.host(key)
        h["gap"], h["last"] = max(h["gap"], now - h["last"]), now
        # Phase, ticks per second times ten, seconds since the launch's first chunk.
        h["rows"] = rows = [(rows[i], rows[i + 1], rows[i + 4] | rows[i + 5] << 8) for i in range(0, len(rows), 8)]
        running = 0
        for i, (phase, tps, age) in enumerate(rows):
            if age != 65535:
                # A restore can finish between two rows; the launch's age then starts again.
                h["restarts"] += age < h["age"].get(i, 0)
                h["age"][i] = age
            well = phase == self.RUNNING
            if well:
                running += 1
                h["readings"] += 1
                if tps == self.NONE:
                    h["unanswered"] += 1
                    well = False
                else:
                    h["lowest"] = tps / 10 if h["lowest"] is None else min(h["lowest"], tps / 10)
                    if tps < self.min_tps * 10:
                        h["low"] += 1
                        well = False
            if well:
                # A recovered outage still counts: its last bad row can be seconds before now.
                if i in h["since"]:
                    h["longest"] = max(h["longest"], now - h["since"].pop(i))
            else:
                h["longest"] = max(h["longest"], now - h["since"].setdefault(i, now))
        h["fewest"] = running if h["fewest"] is None else min(h["fewest"], running)
        number = lambda v: v if isinstance(v, (int, float)) and not isinstance(v, bool) else None
        if number(message.get("busy")) is not None:
            h["busy"].append(message["busy"])
        if number(message.get("mem_used_mib")) is not None and number(message.get("mem_total_mib")):
            h["memory"].append(message["mem_used_mib"])
            h["total"] = message["mem_total_mib"]
        h["cpus"] = number(message.get("cpus"))

    def see(self, state, now):
        """A snapshot: the servers the coordinator names, and the wall's frame rates."""
        minecraft = state.get("minecraft") or {}
        field = minecraft.get("field")
        if isinstance(field, dict):
            self.listed = {h["key"]: len(h["servers"]) for h in field.get("hosts") or []}
            for key in self.listed:
                self.host(key)  # a host that never sends a row is one that stays silent
        else:
            self.listed = {None: len(minecraft.get("tiles") or [])}
        self.unseen, self.seen_at = max(self.unseen, now - self.seen_at), now
        rates = {}
        for t in state.get("tiles") or []:
            if t.get("half") == "fcvm":
                rate = t.get("fps") if isinstance(t.get("fps"), (int, float)) else None
                # None: lent, with no rate given; left out. A tile that is not up counts as 0.
                rates[t["id"]] = rate if t.get("phase") == "borrowed" else (rate or 0) if t.get("phase") == "running" else 0
        self.wall |= set(rates)
        for tile in self.wall:
            if rates.get(tile, 0) == 0:
                self.longest_down = max(self.longest_down, now - self.down.setdefault(tile, now))
            elif tile in self.down:
                self.longest_down = max(self.longest_down, now - self.down.pop(tile))
        if self.fps_at is None or now - self.fps_at >= self.FPS_EVERY:
            self.fps_at = now
            self.fps += [rate for rate in (rates.get(tile, 0) for tile in self.wall) if rate is not None]

    def all_well(self):
        """Every server the coordinator names runs, `servers` on each host, each at its tick rate."""
        reported = {k: len(h["rows"] or []) for k, h in self.hosts.items()}
        if not reported or sum(reported.values()) != sum(self.listed.values()):
            return False
        return all(n == self.servers for n in reported.values()) and not any(h["since"] for h in self.hosts.values())

    def report(self, now):
        failed, hosts = [], []
        def need(ok, text):
            if not ok and text not in failed:
                failed.append(text)
        need(self.hosts, "no host sent a status row")
        # With 16 servers or fewer the state names no host, so a silent one shows only in the total.
        need(sum(len(h["rows"] or []) for h in self.hosts.values()) == sum(self.listed.values()),
             "the hosts' rows do not cover every server the coordinator names")
        named = {k: n for k, n in self.listed.items() if k is not None}
        for n, (key, h) in enumerate(self.hosts.items(), 1):
            gap = max(h["gap"], now - h["last"])
            longest = max([h["longest"]] + [now - since for since in h["since"].values()])
            count, line = len(h["rows"] or []), {"host": n}
            readings, low = h["readings"], h["low"] + h["unanswered"]
            line.update(servers=count, fewestRunning=h["fewest"], restarts=h["restarts"], longestNotWellS=round(longest),
                        longestSilenceS=round(gap), readings=readings, lowReadings=h["low"],
                        unansweredReadings=h["unanswered"], lowestTps=h["lowest"])
            need(count == self.servers and named.get(key, count) == count, "a host does not run the expected number of servers")
            need(gap <= self.DOWN_WITHIN, "a host sent no status rows for too long")
            need(longest <= self.DOWN_WITHIN, "a server was down, unanswered or under its tick rate for too long")
            need(readings and low <= readings * self.LOW_SHARE, "too many tick readings low or unanswered")
            need(h["busy"], "a host reported no CPU reading")
            need(h["memory"], "a host reported no memory reading")
            if h["busy"]:
                line.update(cpus=h["cpus"], busyMedian=round(percentile(h["busy"], .5), 1),
                            busyP95=round(percentile(h["busy"], .95), 1), busyMax=round(max(h["busy"]), 1))
                need(percentile(h["busy"], .95) <= self.max_busy, "a host's CPUs were busier than the limit")
            if h["memory"]:
                gib = lambda mib: round(mib / 1024, 1)
                line.update(memoryGiB=gib(h["total"]), memoryFirstGiB=gib(h["memory"][0]),
                            memoryLastGiB=gib(h["memory"][-1]), memoryMaxGiB=gib(max(h["memory"])))
                need(max(h["memory"]) * 100 <= h["total"] * self.max_memory_percent, "a host used more memory than the limit")
            hosts.append(line)
        wall = {}
        need(max(self.unseen, now - self.seen_at) <= self.DOWN_WITHIN, "the coordinator sent no state for too long")
        longest_down = max([self.longest_down] + [now - since for since in self.down.values()])
        need(longest_down <= self.DOWN_WITHIN, "a wall tile was down for too long")
        need(self.fps, "no wall tile reported a frame rate")
        if self.fps:
            wall = {"tiles": len(self.wall), "longestDownS": round(longest_down), "readings": len(self.fps),
                    "fpsMedian": round(percentile(self.fps, .5), 1),
                    "fpsP5": round(percentile(self.fps, .05), 1), "fpsMin": round(min(self.fps), 1)}
            need(percentile(self.fps, .05) >= self.min_fps, "the wall's frame rate fell below the limit")
        out = {"mode": "minecraft", "tile": "soak", "ok": not failed, "seconds": round(now - self.started),
               "servers": sum(len(h["rows"] or []) for h in self.hosts.values()), "hosts": hosts, "wall": wall}
        if failed:
            out.update(step="soak", error="; ".join(failed))
        return out


def unlisted_servers(state, listed_too=False):
    """The servers `minecraft.field` names and `minecraft.tiles` does not list, as tiles
    (`probe_tile`): with more than 16 the coordinator lists the first 16 and the lent ones.
    With `listed_too`, every server the field names."""
    minecraft = state.get("minecraft") or {}
    listed = set() if listed_too else {t.get("slot") for t in minecraft.get("tiles") or []}
    tiles = []
    for host in (minecraft.get("field") or {}).get("hosts") or []:
        for i, n in enumerate(host["servers"]):
            slot = f"mc-{n}"
            if slot in listed:
                continue
            tile = {"id": slot, "slot": slot}
            for key, frames in (("frame_url", host.get("frames")), ("frame_url_v4", host.get("frames_v4"))):
                name = frames["names"][i] if frames else None
                tile[key] = None if name is None else frames["prefix"] + name + frames["suffix"]
            tiles.append(tile)
    return tiles


# How many of the unlisted servers' view sockets are opened at once, and how long after a sweep a
# server that did not answer is asked once more: a scheduled reset takes a server's name with it.
SWEEP_AT_ONCE = 16
SWEEP_AGAIN = 30


def sweep_unlisted(family, resolvers, until, now):
    """Open the view socket of every server the state does not list as a tile, over `family`;
    prints a line per failure and one for the sweep, and returns how many failed."""
    failed, asked, only = [], 0, None
    for attempt in range(2):
        state, admission, viewer = now()
        token = (admission.get("direct") or {}).get("value")
        if only is None:
            tiles = unlisted_servers(state)
        else:
            # A server that failed stays a target if a viewer borrowed it meanwhile and the state
            # now lists it; one the field no longer names keeps its failure.
            tiles = [t for t in unlisted_servers(state, listed_too=True) if t["id"] in only]
        asked = asked or len(tiles)
        named = {t["id"] for t in tiles}
        failed = [p for p in failed if p.tile not in named] if only is not None else []
        for i in range(0, len(tiles), SWEEP_AT_ONCE):
            batch = tiles[i:i + SWEEP_AT_ONCE]
            failed += [p for p in probe_all([("minecraft", "fcvm", t, family, token, viewer, resolvers) for t in batch])
                       if not p.ok]
            # The sockets are read outside /live: take what came meanwhile.
            until(lambda s: False, by=time.monotonic() + 1)
        if not failed or attempt:
            break
        only = {p.tile for p in failed}
        until(lambda s: False, by=time.monotonic() + SWEEP_AGAIN)
    for p in failed:
        print(json.dumps(p.line()), flush=True)
    print(json.dumps({"unlistedServers": asked, "family": family, "failed": len(failed)}), flush=True)
    return len(failed)


def relaunch_interval_seconds():
    # The image and this probe come from the same commit. Read its server default
    # instead of copying a rate limit that could drift when the core changes.
    source = (Path(__file__).resolve().parent.parent / "core/src/state.rs").read_text()
    defaults = source.split("impl Default for Config", 1)[1]
    value = re.search(r"relaunch_interval_ms:\s*([0-9_]+)", defaults)
    if value is None:
        raise ValueError("coordinator relaunch interval unavailable")
    return int(value[1].replace("_", "")) / 1000


def minecraft_claim_cooldown_seconds():
    # As above: how long a client waits after giving a Minecraft server back to borrow again.
    source = (Path(__file__).resolve().parent.parent / "core/src/state.rs").read_text()
    defaults = source.split("impl Default for Config", 1)[1]
    value = re.search(r"minecraft_claim_cooldown_secs:\s*([0-9_]+)", defaults)
    if value is None:
        raise ValueError("coordinator Minecraft borrow cooldown unavailable")
    return int(value[1].replace("_", ""))


def ec2_relaunch_cooldown_seconds():
    # As above: the coordinator's own constant, from the same commit as the image.
    source = (Path(__file__).resolve().parent.parent / "core/src/apply.rs").read_text()
    value = re.search(r"pub const EC2_RELAUNCH_COOLDOWN_MS: u64 = ([0-9_]+);", source)
    if value is None:
        raise ValueError("coordinator EC2 relaunch cooldown unavailable")
    return int(value[1].replace("_", "")) / 1000


# The coordinator's clock and the runner's are both NTP-synced; this covers what is left.
CLOCK_SKEW_SECONDS = 2


def relaunch_wait(tile, now_ms, cooldown):
    """Seconds until the coordinator accepts a relaunch of this tile: an EC2 tile is refused
    for `cooldown` after its last launch (a wake sets that too), an fcvm tile never."""
    if tile.get("half") != "ec2":
        return 0
    launched = (tile.get("last_relaunch") or {}).get("clicked_at")
    if launched is None:
        return cooldown + CLOCK_SKEW_SECONDS
    return max(0, (launched - now_ms) / 1000 + cooldown + CLOCK_SKEW_SECONDS)


# A relaunch refusal's reason, as fixed text: the coordinator's own words name tiles and
# counts, and a failure's message reaches the public job summary (`failed`).
REFUSALS = (
    ("can be relaunched in", "the tile's launch cooldown"),
    ("per client", "the per-viewer relaunch interval"),
    ("EC2 launches", "the EC2 launch budget"),
    ("than viewers may launch", "the EC2 launch budget"),
    ("viewer's own GPU", "a viewer holds the tile"),
    ("draining host", "its host is draining"),
    ("budget is spent", "the day's GPU budget is spent"),
    ("no GPU behind", "the tile is gone"),
)


UNLISTED_REFUSAL = "an unlisted reason"


def refusal_category(reason):
    return next((why for text, why in REFUSALS if text in (reason or "")), UNLISTED_REFUSAL)


def refused_relaunch_messages():
    """Every message a refused relaunch can raise (the relaunch step's `raise`, same
    template): fixed text `describe` may print."""
    return {f"staging refused the relaunch: {why}" for why in {w for _, w in REFUSALS} | {UNLISTED_REFUSAL}}


# A Minecraft borrow refusal's reason, as fixed text (fleet/core/src/apply.rs claim_minecraft).
# The per-client cooldown counts by client key, an IPv6 viewer's /64, so the smoke's previous run
# from another runner in the same subnet holds it: on 2026-11-23 (45149219637) the IPv6 viewer
# claimed 49 s after the previous run's IPv6 viewer gave its server back, and was refused.
CLAIM_COOLDOWN = "this client's borrow cooldown"
CLAIM_REFUSALS = (
    ("borrow again in", CLAIM_COOLDOWN),
    ("one server per client", "this client holds a server already"),
    ("servers are already lent", "every server that may be lent is lent"),
    ("none is running and free", "no server is running and free"),
    ("GPUs are asleep", "the GPUs are asleep"),
    ("budget is spent", "the day's GPU budget is spent"),
)


def claim_refusal(reason):
    return next((why for text, why in CLAIM_REFUSALS if text in (reason or "")), UNLISTED_REFUSAL)


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


# A 429 is a hop's request to ask later: the further tries, the wait when it names none, and
# the longest wait it may name.
THROTTLED_TRIES, THROTTLED_WAIT, THROTTLED_WAIT_CAP = 3, 2, 10


def past_429(ask, by=None):
    """`ask()`, a (status, headers, body), asked again while it is a 429, at most
    THROTTLED_TRIES further times, and never after `by` (a monotonic time); one line says
    each. Every other answer is returned at once."""
    for _ in range(THROTTLED_TRIES):
        answer = ask()
        if answer[0] != 429:
            return answer
        after = str(answer[1].get("Retry-After") or "").strip()
        wait = min(int(after), THROTTLED_WAIT_CAP) if re.fullmatch(r"[0-9]{1,9}", after) else THROTTLED_WAIT
        if by is not None and time.monotonic() + wait >= by:
            return answer
        print(json.dumps({"step": STEP, "status": 429, "retryInSeconds": wait}), flush=True)
        time.sleep(wait)
    return ask()


def upgraded(connect, by=None):
    """`connect()`, a /live Socket, past a 429 to its upgrade: a refused upgrade opened
    nothing, so asking again repeats nothing."""
    def ask():
        try:
            return 101, {}, connect()
        except UpgradeRefused as refused:
            if refused.status != 429:
                raise
            return 429, {"Retry-After": refused.retry_after}, refused
    status, _, answer = past_429(ask, by)
    if status == 429:
        raise answer
    return answer


def get(url, headers=None):
    """A GET that follows no redirect: (status, headers, body), a 429 waited out."""
    return past_429(lambda: get_once(url, headers))


def get_once(url, headers):
    opener = urllib.request.build_opener(NoRedirect)
    request_headers = {"User-Agent": "fcvm-stage-smoke/1", **(headers or {})}
    try:
        with opener.open(urllib.request.Request(url, headers=request_headers), timeout=30) as response:
            return response.status, response.headers, response.read(65536)
    except urllib.error.HTTPError as error:
        return error.code, error.headers, b""


def post(url, body, headers=None):
    """A POST that follows no redirect: (status, headers, body) like `get`. Its one use,
    /explained, sets a cookie and keeps nothing, so a 429 is waited out as `get`'s is."""
    return past_429(lambda: post_once(url, body, headers))


def post_once(url, body, headers):
    opener = urllib.request.build_opener(NoRedirect)
    request_headers = {"User-Agent": "fcvm-stage-smoke/1", "Content-Type": "text/plain", **(headers or {})}
    request = urllib.request.Request(url, data=body, headers=request_headers, method="POST")
    try:
        with opener.open(request, timeout=30) as response:
            return response.status, response.headers, response.read(65536)
    except urllib.error.HTTPError as error:
        return error.code, error.headers, b""


# prove_explained_cookie's one interpolated message: a status code and nothing else, so `describe` may print it.
EXPLAINED_STATUS = re.compile(r"POST /explained answered [1-5][0-9]{2}, not 204")


# The Access check's two messages: a role, its path, a status code and fixed words.
ACCESS_STATUS = re.compile(
    r"(?:staging did not require Access: (?:api /healthz|origin /) answered [1-5][0-9]{2}"
    r" \((?:no Location|Location is not an Access host)\)"
    r"|authenticated staging request failed: (?:api /healthz|origin /) answered [1-5][0-9]{2})")


def prove_explained_cookie(origin, headers):
    """POST /explained answers with the mode's dismissal cookie, and the cookie carries Secure.
    The route (fleet/web/app/explained/route.ts) leaves Secure off only when x-forwarded-proto
    says http, so a hop that rewrites that header to http would send a cookie a browser keeps
    on plain HTTP; the page on staging is https, so the cookie must say Secure."""
    code, response_headers, _ = post(origin + "/explained", b"wall", headers)
    if code != 204:
        raise AssertionError(f"POST /explained answered {code}, not 204")
    values = response_headers.get_all("Set-Cookie") or []
    cookies = [v for v in values if v.startswith("fleet_explained_wall=")]
    if not cookies:
        raise AssertionError("POST /explained set no fleet_explained_wall cookie")
    for cookie in cookies:
        value, *attributes = (part.strip() for part in cookie.split(";"))
        # The app counts a mode dismissed only when its cookie says 1 (fleet/web/core/explainer.ts DISMISSED).
        if value != "fleet_explained_wall=1":
            raise AssertionError("the dismissal cookie POST /explained sets does not say 1")
        names = {a.split("=", 1)[0].strip().lower(): a.split("=", 1)[1].strip() if "=" in a else "" for a in attributes}
        # A Max-Age of zero or less, or any Expires, deletes or dates the cookie instead of keeping it.
        if "expires" in names or not names.get("max-age", "").isdigit() or int(names["max-age"]) <= 0:
            raise AssertionError("the dismissal cookie POST /explained sets does not last")
        if "secure" not in names:
            raise AssertionError("the dismissal cookie POST /explained sets has no Secure attribute")


def commit_attribution(api, headers, run):
    """Which commit this smoke tests: the coordinator's GET /version (its image's commit), beside the run's
    commit. A coordinator that cannot say is reported as unknown; a smoke never assumes it tested its run."""
    try:
        code, _, body = get(api + "/version", headers)
    except (OSError, http.client.HTTPException):
        # Informational: a request that fails in transport (a timeout, a reset) leaves the commit unknown and
        # the smoke goes on. OSError covers urllib's URLError, timeouts and connection errors.
        code, body = None, b""
    tested = None
    if code == 200:
        try:
            value = json.loads(body).get("commit")
        except (ValueError, AttributeError):
            value = None
        if isinstance(value, str) and re.fullmatch(r"[0-9a-f]{40}", value):
            tested = value
    return {"tested_commit": tested, "run_commit": run, "same": tested is not None and tested == run}


def commit_lines(tested, released):
    """The attribution line, and, for a smoke that follows its own run's coordinator release (SMOKE_RELEASED, set
    by the deploy workflow), a notice when it tests another commit: another run's release replaced this run's,
    or the coordinator cannot say. A smoke that released nothing (web deploy, release gate, schedule, dispatch)
    prints the attribution alone."""
    lines = [tested]
    if released and tested["run_commit"] and not tested["same"]:
        lines.append({"notice": "this smoke tests the commit in tested_commit, not the one its run released"})
    return lines


def live_target(target="stage"):
    """Where /live is and how to reach it: staging (or prod) through Access, or a host-image
    acceptance's own coordinator on loopback (SMOKE_LIVE_URL, plain ws://, no Access)."""
    local = os.environ.get("SMOKE_LIVE_URL")
    if local:
        if target != "stage":
            raise ValueError("SMOKE_LIVE_URL is a host-image acceptance's coordinator, never prod")
        parsed = urllib.parse.urlsplit(local)
        if parsed.scheme != "ws" or not ipaddress.ip_address(parsed.hostname).is_loopback:
            raise ValueError("SMOKE_LIVE_URL must be a ws:// URL on loopback")
        return None, local, {}
    names = ("PROD_API_URL", "PROD_ORIGIN") if target == "prod" else ("STAGING_API_URL", "STAGING_ORIGIN")
    api, origin = (os.environ[n].rstrip("/") for n in names)
    headers = {"CF-Access-Client-Id": os.environ["CF_ACCESS_CLIENT_ID"],
               "CF-Access-Client-Secret": os.environ["CF_ACCESS_CLIENT_SECRET"], "Origin": origin}
    return (api, origin), api.replace("https://", "wss://", 1) + "/live", headers


def fleet_asleep(api, headers):
    """Whether the fleet sleeps, from the coordinator's GET /power, which is no viewer and wakes nothing.
    Without an answer it raises: the caller then joins nothing."""
    code, _, body = get(api + "/power", headers)
    try:
        power = json.loads(body).get("power") if code == 200 else None
    except (ValueError, AttributeError):
        power = None
    if power not in ("asleep", "waking", "awake"):
        raise AssertionError("the coordinator's /power did not say whether the fleet sleeps")
    return power == "asleep"


def plain(host, port):
    """A plain TCP socket to a loopback coordinator (host-image acceptance only)."""
    if not ipaddress.ip_address(host).is_loopback:
        raise ValueError("a plain socket is for a loopback coordinator only")
    return socket.create_connection((host, port), timeout=20)


def main(family="v4", single=False, modes=(), relaunch=True, takeover=False, agents=False,
         settle_seconds=SETTLE_SECONDS, target="stage", unverified=False, broadcast=False, hold_seconds=0,
         soak=None, starts_host=False, require_starts_class=False,
         gpu_board_on_shortage=False, unless_asleep=False):
    """The smoke. With no `modes` it is the deploy probe alone (Access, the relaunch and fresh
    names); `modes` adds the viewer path over `family` for every tile of each mode. `soak` (a
    Soak) measures every Minecraft server while the seat is held. `starts_host` is the viewer of
    Starts mode alone: it says so (`starts: true`), which makes the coordinator launch the Starts
    host, and checks that host's stream and rate over `family`; it withdraws on every exit.
    `unless_asleep`: a sleeping fleet is left asleep. It says so and checks nothing."""
    if unverified:
        step(f"viewer: this runner as a {family} viewer")
        prove_viewer(family, single)
        unverified_probe(family)
        return 0
    viewing = bool(modes) or starts_host
    if viewing and host_local() is None:
        step(f"viewer: this runner as a {family} viewer")
        prove_viewer(family, single)
    elif viewing:
        # The viewer is the host itself: whether it has a route out in either family says
        # nothing about the tiles it serves.
        print(json.dumps({"viewer": "host-local", "family": family}), flush=True)
    stage, live_url, headers = live_target(target)
    resolvers = [r for r in os.environ.get("SMOKE_RESOLVERS", "").split(",") if r] or list(PUBLIC_RESOLVERS)
    if stage is not None:
        api, origin = stage
        step("Access check")
        # Prod's page is public (and not served before go-live): only its coordinator host is behind Access.
        checks = (("api", api + "/healthz", "/healthz"),) if target == "prod" else (
            ("api", api + "/healthz", "/healthz"), ("origin", origin + "/", "/"))
        for role, url, path in checks:
            code, response_headers, _ = get(url)
            location = urllib.parse.urlsplit(response_headers.get("Location", ""))
            if code != 302 or location.scheme != "https" or not (location.hostname or "").endswith(".cloudflareaccess.com"):
                why = "no Location" if not response_headers.get("Location") else "Location is not an Access host"
                raise AssertionError(f"staging did not require Access: {role} {path} answered {code} ({why})")
            code, _, _ = get(url, headers)
            if code != 200:
                raise AssertionError(f"authenticated staging request failed: {role} {path} answered {code}")
        # --agents is the release gate's read of the agents record: nothing else may fail it.
        if target != "prod" and not agents:
            step("explained cookie check")
            prove_explained_cookie(origin, headers)
        step("agents-only endpoint check")
        # Prod's /agent is on its public hostname (the Access hostname answers 404 there).
        agents_url = (os.environ["PROD_PUBLIC_URL"].rstrip("/") if target == "prod" else api) + "/agent"
        code, _, _ = get(agents_url, headers)
        if code not in (401, 403, 302):
            raise AssertionError("the agents-only endpoint did not refuse the CI token")
        # --agents prints the agents record and nothing else (the release gate reads it).
        if not agents:
            step("coordinator commit")
            run_commit = os.environ.get("GITHUB_SHA") if re.fullmatch(r"[0-9a-f]{40}", os.environ.get("GITHUB_SHA", "")) else None
            tested = commit_attribution(api, headers, run_commit)
            for line in commit_lines(tested, released=os.environ.get("SMOKE_RELEASED") == "true"):
                print(json.dumps(line), flush=True)
    # An unless_asleep run's connections, reconnects too, ask the coordinator to refuse their
    # join while the fleet sleeps (an older one ignores it).
    admitted = False
    def refused_asleep(lost):
        """Raise when the lost connection was refused for a sleeping fleet: that is an answer, and
        no reconnect follows. Once a connection was admitted the check is unfinished, and fails."""
        if getattr(lost, "code", None) != ASLEEP_CLOSE:
            return
        if admitted:
            raise AssertionError("the fleet fell asleep during the check")
        raise lost
    def live():
        url = live_url + "?unless_asleep=1" if unless_asleep else live_url
        if stage is None:
            parsed = urllib.parse.urlsplit(live_url)
            return Socket("wss" + live_url[2:], headers, opener=lambda h, p: plain(parsed.hostname, parsed.port or 80))
        if viewing:
            return Socket(url, headers, opener=lambda h, p: public(h, p, family))
        return Socket(url, headers)
    if unless_asleep and stage is not None:
        # The last thing before the join, which is what would wake the fleet.
        step("power state")
        if fleet_asleep(stage[0], headers):
            print(json.dumps({"asleep": True}), flush=True)
            return 0
    step("/live connect")
    connection = upgraded(live)
    failures = 0
    names = verdict = None
    showing_starts = False
    def join(ticket):
        """A connection's first message, a page's seat ticket; a soak then asks for the
        Minecraft status rows, as the page does in that mode; Starts' viewer says it shows Starts."""
        nonlocal showing_starts
        connection.send({"type": "seat", "ticket": ticket})
        if soak is not None:
            connection.send({"type": "visibility", "visible": True, "minecraft": True})
        if starts_host:
            showing_starts = True
            connection.send({"type": "visibility", "visible": True, "starts": True})
    try:
        join(None)
        # Each viewer path may wait out a quota hold (QUOTA_HOLD_SECONDS) besides its settle wait.
        path = 900 + QUOTA_HOLD_SECONDS
        deadline = time.monotonic() + 720 + (path if modes else 0) + (hold_seconds + path if hold_seconds else 0) \
            + (settle_seconds + 900 if soak is not None else 0) \
            + (2 * (settle_seconds + STARTS_RATE_HANG_SECONDS) + 300 if starts_host else 0)
        interval, next_relaunch = relaunch_interval_seconds(), 0.0
        cooldown = ec2_relaunch_cooldown_seconds()
        state, admission = {}, {}
        seat, reconnects, viewer = None, 0, None
        # Each `error` /live sent this connection, oldest first: what a refused request was told.
        errors = []
        # Called with every snapshot /live sends, whichever wait reads it (`viewer_path` adds
        # its `Replacements` while it runs).
        watchers = []
        def take(message):
            nonlocal state, admission, seat, viewer, admitted
            if message.get("type") == "snapshot":
                state = message["state"]
                for watcher in watchers:
                    watcher(state)
                if soak is not None:
                    soak.see(state, time.monotonic())
            elif message.get("type") == "minecraft_status" and soak is not None:
                soak.status(message, time.monotonic())
            elif message.get("type") == "admission":
                admission = message
                seat = message.get("seat")
                admitted = True
            elif message.get("type") == "hello":
                viewer = message.get("viewer")
            elif message.get("type") == "error":
                errors.append(message.get("reason"))
        def reopen(limit):
            """Replace a /live connection that closed or dropped with a new one that sends the
            seat ticket first, at most three times in the run and only before `limit`; False
            when neither is left."""
            nonlocal connection, state, admission, reconnects
            if reconnects >= 3 or time.monotonic() >= limit:
                return False
            connection.close()
            state, admission = {}, {}
            reconnects += 1
            connection = upgraded(live, limit)
            join(seat)
            print(json.dumps({"reconnect": reconnects}), flush=True)
            return True
        def until(predicate, by=None):
            """Read /live until `predicate(state)`. With `by` (a monotonic time), the wait is
            bounded: at `by` it returns the state as it is, so the caller states its own
            failure, even when /live has gone silent. Without it the run's deadline applies."""
            nonlocal connection, state, admission, reconnects
            limit = deadline if by is None else min(deadline, by)
            while time.monotonic() < limit:
                if admission and predicate(state):
                    return state
                try:
                    opcode, payload = connection.message(limit)
                except TimeoutError:
                    if limit < deadline:
                        break
                    raise
                except LOST as lost:
                    refused_asleep(lost)
                    if not reopen(limit):
                        raise
                    continue
                if opcode != 1:
                    continue
                take(json.loads(payload))
            if by is not None and limit < deadline:
                return state
            raise TimeoutError("staging did not reach the required state")
        def direct():
            """The direct token, when the coordinator gates direct streams (else None)."""
            if admission.get("capacity") is None:
                return None
            token = (admission.get("direct") or {}).get("value")
            if not token:
                raise AssertionError("the smoke connection was given no direct token")
            return token
        refusal = {}
        def commit(name, args, by=None):
            """Send an intent and wait for its receipt; whether it committed. With `by`, a
            receipt that has not come by then counts as not committed. A refusal's reason is
            left in `refusal["reason"]`. A connection that closes or drops before the receipt is
            replaced (`reopen`) and the intent sent again with the same id: the coordinator
            answers an id it has seen with that id's first receipt and changes nothing
            (fleet/PROTOCOL.md, "receipt")."""
            refusal.clear()
            intent = {"type": "intent", "id": str(uuid.uuid4()), "name": name, "args": args}
            limit = deadline if by is None else min(deadline, by)
            sent = False
            # A refused intent must fail explicitly, rather than wait for an unrelated change.
            while True:
                try:
                    if not sent:
                        # Opening a replacement connection can use up the wait: no intent goes
                        # out after it.
                        if time.monotonic() >= limit:
                            if limit < deadline:
                                return False
                            raise TimeoutError("staging did not reach the required state")
                        connection.send(intent)
                        sent = True
                    opcode, payload = connection.message(limit)
                except TimeoutError:
                    if limit < deadline:
                        return False
                    raise
                except LOST as lost:
                    refused_asleep(lost)
                    if not reopen(limit):
                        raise
                    sent = False
                    continue
                if opcode != 1:
                    continue
                message = json.loads(payload)
                take(message)
                if message.get("type") == "receipt" and message.get("id") == intent["id"]:
                    refusal["reason"] = message.get("reason")
                    return message.get("outcome") == "committed"
        # The take-over reads why a claim was refused (`claim_refusal`).
        commit.refusal = refusal
        if agents:
            step("/live: registered agents")
            until(lambda s: agents_line(s, 0) is not None)
            print(json.dumps(agents_line(state, int(time.time() * 1000))), flush=True)
            return 0
        names = RendersNames() if "pages" in modes else None
        if names is not None:
            watchers.append(names.see)
        if modes:
            failures = viewer_path(family, modes, takeover, resolvers, until, commit,
                                   lambda: (state, admission, viewer), settle_seconds, watchers)
            if hold_seconds:
                # A drill (a Spot reclaim, a host replacement) runs while this viewer keeps its seat,
                # which keeps the fleet awake; then every tile must reach this viewer again.
                if soak is not None:
                    step("/live: wait for every Minecraft server to run")
                    waited = time.monotonic()
                    until(lambda s: soak.all_well(), by=waited + settle_seconds)
                    print(json.dumps({"allServersWell": soak.all_well(), "waitedS": round(time.monotonic() - waited)}), flush=True)
                    step("view sockets of the servers past the listed ones")
                    failures += sweep_unlisted(family, resolvers, until, lambda: (state, admission, viewer))
                    soak.start(time.monotonic())
                step(f"/live: hold the seat for {hold_seconds} s")
                until(lambda s: False, by=time.monotonic() + hold_seconds)
                if soak is not None:
                    line = soak.report(time.monotonic())
                    print(json.dumps(line), flush=True)
                    failures += not line["ok"]
                print(json.dumps({"held": hold_seconds, "reconnects": reconnects}), flush=True)
                failures += viewer_path(family, modes, takeover, resolvers, until, commit,
                                        lambda: (state, admission, viewer), settle_seconds, watchers)
        if names is not None:
            step("the frame names of a renders host that is not serving")
            token = (admission.get("direct") or {}).get("value")
            verdict = while_seated(until, lambda: names.prove(lambda: state, family, token, resolvers))
        if starts_host:
            failures += starts_host_path(family, resolvers, until, lambda: (state, admission, viewer), settle_seconds,
                                         require_starts_class, gpu_board_on_shortage)
        if broadcast:
            step("broadcast: a fresh playback token")
            before, errors_before = admission, len(errors)
            connection.send({"type": "playback"})
            until(lambda s: admission is not before and (admission.get("broadcast") or {}).get("value"),
                  by=time.monotonic() + 30)
            answered = admission if admission is not before else None
            url = ((answered or {}).get("broadcast") or {}).get("value")
            if not url:
                # One literal message per answer: only literal messages reach the log.
                why = no_broadcast_answer(answered, errors[errors_before:])
                if why == "error":
                    raise AssertionError("no broadcast to play: /live answered the playback request with an error")
                if why == "silent":
                    raise AssertionError("no broadcast to play: /live sent no admission within 30 s of the playback request")
                if why == "no token":
                    raise AssertionError("no broadcast to play: the coordinator's admission carried no broadcast token")
                raise AssertionError("no broadcast to play: the coordinator's broadcast token had no value")
            prove_broadcast(url, family)
            print(json.dumps({"broadcast": True, "family": family}), flush=True)
        for half in ("fcvm", "ec2") if relaunch else ():
            # Asked after fcvm's relaunch, of the state that wait left: before the first wait
            # there may be no state at all, which would read as a fleet without the half.
            if half not in relaunch_halves(state):
                break
            step(f"/live: wait for an {half} tile to run")
            until(lambda s: ready(s, half))
            old = dict(ready(state, half))
            if direct() is not None:
                step(f"renderer socket: {half} tile refuses a socket without a token")
                prove_refused(old)
            step(f"renderer socket: {half} tile frames")
            prove_frame(old, direct())
            delay = max(next_relaunch - time.monotonic(),
                        relaunch_wait(ready(state, half, slot=old["slot"]) or old,
                                      time.time() * 1000, cooldown))
            if delay > 0:
                time.sleep(delay)
            step(f"/live: {half} relaunch receipt")
            if not commit("relaunch", {"tile": old["id"]}):
                why = refusal_category(refusal.get("reason"))
                raise AssertionError(f"staging refused the relaunch: {why}")
            # Start the interval at the receipt, after the server accepted
            # the intent, so varying network latency cannot shorten it.
            next_relaunch = time.monotonic() + interval
            step(f"/live: wait for the relaunched {half} tile to run")
            until(lambda s: ready(s, half, slot=old["slot"], after=old["generation"]))
            new = ready(state, half, slot=old["slot"], after=old["generation"])
            step(f"/live: relaunched {half} tile has fresh names")
            fresh(old, new)
            # Before anything else looks the names up: each resolver's first query.
            step(f"public resolvers: relaunched {half} tile names")
            slowest, sends = prove_resolves(new)
            step(f"renderer socket: relaunched {half} tile frames")
            prove_frame(new, direct())
            print(json.dumps({"half": half, "freshLaunchNames": True, "freshNamesResolved": True,
                              "resolveMsMax": round(slowest * 1000), "resolveSendsMax": sends, "ipv4RendererFrames": True,
                              "directAdmission": direct() is not None}), flush=True)
        # Last: every wait above reads /live too.
        if names is not None:
            failures += names.report(verdict, family)
    except Exception as error:
        if isinstance(error, WebSocketClosed) and error.code == ASLEEP_CLOSE:
            # The fleet fell asleep after the /power read above.
            print(json.dumps({"asleep": True}), flush=True)
            return 0
        if names is not None:
            names.report(verdict, family)
        raise
    finally:
        # The seat is given back whatever happened: a viewer left showing Starts keeps the Starts
        # host up for its linger, and a failed run's viewer is the one that must not.
        if showing_starts:
            try:
                connection.send({"type": "visibility", "visible": True, "starts": False})
            except Exception:
                pass
        connection.close()
    return failures


def https_get(url, family, limit=8 << 20):
    """GET over one family only (public endpoints); status and up to `limit` bytes of body."""
    parsed = urllib.parse.urlsplit(url)
    if parsed.scheme != "https" or parsed.username or parsed.password or not parsed.hostname:
        raise ValueError("a public https URL is required")
    connection = http.client.HTTPSConnection(parsed.hostname, parsed.port or 443, timeout=20)
    connection.sock = public(parsed.hostname, parsed.port or 443, family)
    try:
        connection.request("GET", (parsed.path or "/") + ("?" + parsed.query if parsed.query else ""),
                            headers={"User-Agent": "fcvm-stage-smoke/1"})
        response = connection.getresponse()
        return response.status, response.read(limit)
    finally:
        connection.close()


def playlist_entries(body):
    if not body.startswith(b"#EXTM3U"):
        raise AssertionError("the broadcast answered something other than a playlist")
    return [line for line in body.decode("utf-8", "replace").splitlines() if line and not line.startswith("#")]


def prove_broadcast(url, family):
    """Play the broadcast as a viewer's player starts: its playlist, a stream's playlist, and one
    media segment, all over `family`. The token in `url` is single-use: it is fetched once."""
    step(f"broadcast: playlist over {family}")
    code, body = https_get(url, family)
    if code != 200:
        raise AssertionError("the broadcast playlist did not load")
    entries = playlist_entries(body)
    if not entries:
        raise AssertionError("the broadcast playlist names no stream")
    media = url
    if b"#EXT-X-STREAM-INF" in body:
        media = urllib.parse.urljoin(url, entries[0])
        step(f"broadcast: stream playlist over {family}")
        code, body = https_get(media, family)
        if code != 200:
            raise AssertionError("the broadcast stream playlist did not load")
        entries = playlist_entries(body)
        if not entries:
            raise AssertionError("the broadcast stream has no segment yet")
    step(f"broadcast: a segment over {family}")
    code, body = https_get(urllib.parse.urljoin(media, entries[-1]), family)
    if code != 200 or not body:
        raise AssertionError("a broadcast segment did not load")


def unverified_probe(family, watch_seconds=20):
    """A visitor who has not passed Turnstile, on prod's public /live: asked to verify, no seat or
    direct token, its wake refused unrecorded, and the fleet does not wake for it."""
    public_url = os.environ["PROD_PUBLIC_URL"].rstrip("/")
    if not public_url.startswith("https://"):
        raise ValueError("PROD_PUBLIC_URL must be an https URL")
    step("unverified: public /live")
    connection = upgraded(lambda: Socket(public_url.replace("https://", "wss://", 1) + "/live",
                                         {"Origin": os.environ["PROD_ORIGIN"].rstrip("/")},
                                         opener=lambda h, p: public(h, p, family)))
    try:
        connection.send({"type": "seat", "ticket": None})
        deadline = time.monotonic() + 30
        hello, admission, state = None, None, None
        def read(limit):
            nonlocal hello, admission, state
            opcode, payload = connection.message(limit)
            if opcode != 1:
                return None
            message = json.loads(payload)
            kind = message.get("type")
            if kind == "hello":
                hello = message
            elif kind == "admission":
                admission = message
            elif kind == "snapshot":
                state = message.get("state") or {}
            return message
        step("unverified: hello, admission and a snapshot")
        while hello is None or admission is None or state is None:
            read(deadline)
        if not isinstance(hello.get("turnstile"), str) or not hello["turnstile"]:
            raise AssertionError("the public /live asked an unverified visitor for no Turnstile check")
        if admission.get("verify") is not True or admission.get("seat") or admission.get("direct"):
            raise AssertionError("an unverified visitor was seated or given a direct token")
        power = ((state.get("fleet") or {}).get("power") or {}).get("state")
        step("unverified: a wake intent")
        intent = str(uuid.uuid4())
        connection.send({"type": "intent", "id": intent, "name": "wake", "args": {}})
        while True:
            message = read(deadline)
            if message and message.get("type") == "receipt" and message.get("id") == intent:
                break
        if message.get("outcome") != "refused" or message.get("version") != 0 \
                or "verify" not in str(message.get("reason", "")):
            raise AssertionError("the coordinator took a wake from an unverified visitor")
        step("unverified: the fleet stays asleep")
        watch = time.monotonic() + watch_seconds
        while power == "asleep" and time.monotonic() < watch:
            try:
                read(watch)
            except TimeoutError:
                break
            now = ((state.get("fleet") or {}).get("power") or {}).get("state")
            if now != "asleep":
                raise AssertionError("the fleet woke for an unverified visitor")
            if admission.get("seat") or admission.get("direct") or admission.get("verify") is not True:
                raise AssertionError("an unverified visitor was seated or given a direct token")
    finally:
        connection.close()
    print(json.dumps({"unverified": True, "family": family, "seated": False, "wakeRefused": True,
                      "power": power if power in ("asleep", "waking", "awake") else None}), flush=True)


def refused_the_pages_request(probes):
    """The wall probes whose tile answered the page's request with 400."""
    return [p for p in probes if p.mode == "wall" and p.quality != "std" and p.seen == {"status": 400}]


def plain_answer_decides(refused_mid, plain):
    """A tile's 400 to the page's request counts against its image when the plain request, to the
    same instance, does."""
    for p in refused_mid:
        same = (p.tile, p.hosts, p.instances) == (plain.tile, plain.hosts, plain.instances)
        p.image_failure = p.image_failure or (same and plain.image_failure)


def viewer_path(family, modes, takeover, resolvers, until, commit, now, settle_seconds=SETTLE_SECONDS,
                watchers=None):
    """Every tile of every mode over `family`, as a viewer's browser reaches it; prints a line per
    tile and returns how many failed. `until`, `commit` and `now` are main's /live helpers;
    `watchers`, main's list of what is called with every snapshot /live sends."""
    step("/live: wait for every mode's tiles to run")
    started = time.monotonic()
    settle_by = started + settle_seconds
    bound = settle_by + QUOTA_HOLD_SECONDS
    # When a snapshot first and last said EC2 refused, for the quota, a host of a class that
    # serves one of `modes` (the GPU hosts, or for Pages the renders host). Each wait returns the
    # snapshot it holds at its end, so a refusal counts once per snapshot /live sent.
    refused = {}
    seen = [None]
    def ready(s):
        if s is not seen[0]:
            seen[0] = s
            if any(fleet_cause(s, mode=m) == quota_cause(m) for m in modes):
                refused.setdefault("first", time.monotonic())
                refused["last"] = time.monotonic()
        return settled(s, modes, now()[2])
    while True:
        until(ready, by=settle_by)
        if settled(now()[0], modes, now()[2]) or not refused:
            break
        later = min(refused["last"] + settle_seconds, bound)
        if later <= settle_by:
            break
        settle_by = later
    if refused:
        print(json.dumps({"family": family, "quotaHold": True,
                          "refusedSeconds": round(refused["last"] - refused["first"]),
                          "waitedSeconds": round(time.monotonic() - started)}), flush=True)
    state, admission, viewer = now()
    token = (admission.get("direct") or {}).get("value")
    catches = ((state.get("potato") or {}).get("round") or {}).get("seq")
    step("viewer path")
    jobs, probes = sweep_jobs(state, modes, family, token, viewer, resolvers)
    # What the coordinator does with each probed tile from here on, whichever wait reads it.
    replacements = Replacements([(job[0], job[2]) for job in jobs])
    if watchers is not None:
        watchers.append(replacements.see)
    swept = probe_all(jobs)
    vm_of = {p: job[2].get("vm") for p, job in zip(swept, jobs)}
    # A wall tile is also asked for std, which the page takes where the link carries it. The
    # renderer keeps one stream a viewer, so these are opened after the rest, at once: each is another tile's renderer. It is the
    # plain request, the one whose 400 counts against an image, so every tile that refused the
    # page's request with 400 is asked too, and its answer decides for that tile.
    refused_mid = refused_the_pages_request(swept)
    chosen = {p.tile for p in refused_mid} or {p.tile for p in swept if p.mode == "wall" and p.ok}
    if chosen:
        # The tiles' sockets were read outside /live: take what came meanwhile, and the tile as
        # it is now.
        until(lambda s: False, by=time.monotonic() + 1)
        later, granted, viewer_now = now()
        again = sweep_jobs(later, modes, family, (granted.get("direct") or {}).get("value"), viewer_now, resolvers)[0]
        walls = [job for job in again if job[0] == "wall"]
        # Never skipped: with the chosen tiles gone it is another one, and with no wall tile
        # running now, a chosen one as the sweep had it.
        still = [job for job in walls if job[2].get("id") in chosen]
        walls = still or walls or [job for job in jobs if job[0] == "wall" and job[2].get("id") in chosen]
        if not (refused_mid and still):  # Preferably one that a single host or instance serves: a failure names it.
            walls = [min(walls, key=lambda job: len(sum(tile_attribution(job[2]), [])) != 1)]
        for plain, job in zip(probe_all(walls, std=True), walls):
            swept.append(plain)
            vm_of[plain] = job[2].get("vm")
            plain_answer_decides(refused_mid, plain)
    probes = swept + probes
    if takeover and "minecraft" in modes:
        probes.append(minecraft_takeover(family, token, viewer, resolvers, until, commit, now))
    if "potato" in modes:
        step("/live: a verified potato catch")
        watch = PotatoWatch(time.monotonic())
        watch_by = watch.started + 90
        def caught(s):
            watch.see(s)
            seq = ((s.get("potato") or {}).get("round") or {}).get("seq")
            return seq is not None and seq != catches
        until(caught, by=watch_by)
        potato = now()[0].get("potato") or {}
        seq = (potato.get("round") or {}).get("seq")
        probes.append(potato_probe(family, seq is not None and seq != catches,
                                   watch.evidence(time.monotonic()), host=potato.get("host")))
    retried = []
    failed_tiles = [p for p in probes if not p.ok and p.cause is None and replacements.probed(p.mode, p.tile)]
    if failed_tiles:
        # A tile can stop serving between the snapshot the sweep read and its probe; the
        # coordinator notices at its next liveness check of the tile. Read /live until it has
        # said something of each failed tile, or for as long as it may take to notice.
        step("/live: what the coordinator did with each tile whose probe failed")
        keys = [(p.mode, p.tile) for p in failed_tiles]
        until(lambda s: replacements.see(s) or all(replacements.found(*k) for k in keys),
              by=time.monotonic() + REPLACED_WITHIN)
        for p in failed_tiles:
            p.cause = replacements.found(p.mode, p.tile)
    # A wall tile whose instance the coordinator found gone is asked once more, on its replacement:
    # only a connection to that very instance that was refused, lost or silent, never another fault.
    lost = [p for p in failed_tiles if p.mode == "wall" and met_no_instance(p)
            and replacements.instance_gone(p.mode, p.tile, vm_of.get(p))]
    if lost:
        step("/live: wait for the replacement of each wall tile whose instance went away")
        waited = {p.tile for p in lost}
        until(lambda s: waited <= replacements.replaced(s, "wall"), by=time.monotonic() + REPLACEMENT_RUNS_WITHIN)
        later, granted, viewer_now = now()
        running = waited & replacements.replaced(later, "wall")
        again = [job for job in sweep_jobs(later, ("wall",), family, (granted.get("direct") or {}).get("value"), viewer_now, resolvers)[0]
                 if job[0] == "wall" and job[2].get("id") in running]
        step("viewer path")
        plain_asked = set()
        # The plain request after the page's: a renderer keeps one stream a viewer.
        for std in (False, True):
            firsts = {p.tile: p for p in lost if (p.quality == "std") == std}
            for second in probe_all([job for job in again if job[2].get("id") in firsts], **({"std": True} if std else {})):
                first = firsts[second.tile]
                print(json.dumps({**first.line(), "ok": None, "retried": True}), flush=True)
                probes[probes.index(first)] = second
                retried.append(second.tile)
                if std:
                    plain_asked.add(second.tile)
        # As in the sweep: a replacement that refused the page's request is asked for the plain one,
        # whose answer decides for it.
        refused_mid = [p for p in refused_the_pages_request(probes) if p.tile in retried]
        plain_jobs = [job for job in again if job[2].get("id") in {p.tile for p in refused_mid} - plain_asked]
        # With every wall tile lost in the sweep, none was asked for the plain request.
        if not plain_jobs and not any(p.mode == "wall" and p.quality == "std" for p in probes):
            served = {p.tile for p in probes if p.mode == "wall" and p.ok}
            plain_jobs = [job for job in again if job[2].get("id") in served][:1]
        probes += probe_all(plain_jobs, std=True)
        for plain in probes:
            if plain.mode == "wall" and plain.quality == "std":
                plain_answer_decides(refused_mid, plain)
    if watchers is not None:
        watchers.remove(replacements.see)
    for p in probes:
        print(json.dumps(p.line()), flush=True)
    failed = sum(not p.ok for p in probes)
    # The smoke still fails for any failed probe. The release gate separately needs a
    # positive application failure before it can roll back the image serving the probe.
    print(json.dumps({"family": family, "modes": list(modes), "probes": len(probes), "failed": failed,
                      **({"retried": sorted(set(retried))} if retried else {}),
                      "attribution": [p.attributed() for p in probes]}), flush=True)
    return failed


def starts_host_entry(state):
    """The Starts host of its own (`kind` "starts") in the coordinator's ordered list that
    publishes both names, as the page prefers it; None when there is none."""
    view = state.get("starts")
    for h in (view.get("hosts") if isinstance(view, dict) else None) or []:
        if isinstance(h, dict) and h.get("kind") == "starts" and h.get("host") and h.get("url") and h.get("v4_url"):
            return h
    return None


# How long the first snapshot, with the fleet's part, is waited for.
STARTS_CLASS_SECONDS = 30


# How long /live is read between looks at a running probe, so the viewer's connection is served.
STARTS_KEEP_SECONDS = 5


def while_seated(until, probe):
    """What `probe()` returns, with the viewer's seat held meanwhile: /live is read, and its replies
    handled, while the stream is measured."""
    result = []
    worker = threading.Thread(target=lambda: result.append(probe()), name="starts-probe")
    worker.start()
    while worker.is_alive():
        until(lambda s: not worker.is_alive(), by=time.monotonic() + STARTS_KEEP_SECONDS)
    worker.join()
    return result[0]


def starts_lists(state, host):
    """Whether the coordinator's list for Starts names `host`."""
    hosts = (state.get("starts") or {}).get("hosts") or []
    return any(isinstance(h, dict) and h.get("host") == host for h in hosts)


# The errors, by a probe's `errorType`, of a stream whose other end went away.
LOST_NAMES = ("WebSocketClosed", "ConnectionResetError", "BrokenPipeError", "SSLEOFError")


def met_no_instance(probe):
    """Whether `probe` failed as a connection to an instance that has stopped does: refused,
    unreachable or silent before the stream opened, or closed from the other end at any time. A
    stream that opened and then brought no picture, or a fault of this machine, is neither."""
    name, text = probe.error
    return name in LOST_NAMES or (probe.step == "connect" and (
        name in ("ConnectionRefusedError", "TimeoutError") or text in ("EHOSTUNREACH", "ENETUNREACH")))


def starts_host_probe(entry, family, resolvers, until, admission, viewer):
    """The probe of one Starts host's stream and rate, with the viewer's seat held meanwhile."""
    tile = {"id": "starts-host", "half": "fcvm", "phase": "running", "host": entry["host"],
            "frame_url": entry["url"], "frame_url_v4": entry["v4_url"], "rate": entry.get("rate")}
    step("viewer path")
    token = (admission.get("direct") or {}).get("value")
    return while_seated(until, lambda: probe_tile("starts", "fcvm", tile, family, token, viewer, resolvers, rate=True))


def starts_host_path(family, resolvers, until, now, settle_seconds=SETTLE_SECONDS, required=False,
                     gpu_board_on_shortage=False):
    """The Starts host as a viewer that shows Starts mode gets it: wait up to `settle_seconds` for a
    host of its own that publishes both names, then prove its stream and rate over `family` while
    /live is still read. Prints the probe and a summary line; returns how many failed (0 or 1).
    `required`: the caller knows that the class exists, or needs it proven, so its absence fails.
    `gpu_board_on_shortage`: where the coordinator itself says that EC2 has no such host to give
    (`starts_shortage`), the viewer must get verified starts from the GPU host's board instead. The
    last line says which of the two was checked, as `startsOwnHost`: "passed" or "not run"."""
    step("/live: the coordinator's Starts class")
    # Staging may have no Starts class yet (fleet.starts_class, from --starts-template). Only a
    # definite false skips: a missing, null or other value, or an unreadable state, goes on to fail.
    state = until(lambda s: isinstance(s, dict) and s.get("fleet") is not None, by=time.monotonic() + STARTS_CLASS_SECONDS)
    fleet = state.get("fleet") if isinstance(state, dict) else None
    if isinstance(fleet, dict) and fleet.get("starts_class") is False:
        if required:
            raise AssertionError("the coordinator has no Starts host class, which this run requires")
        print(json.dumps({"family": family, "skipped": True,
                          "reason": "the coordinator has no Starts host class (fleet.starts_class is false)"}), flush=True)
        return 0
    step("/live: wait for the Starts host to publish both names")
    until(lambda s: starts_host_entry(s) is not None, by=time.monotonic() + settle_seconds)
    state, admission, viewer = now()
    entry = starts_host_entry(state)
    short = starts_shortage(state) if entry is None and gpu_board_on_shortage else None
    if short:
        board = tiles_of(state, "starts")
        step("viewer path")
        token = (admission.get("direct") or {}).get("value")
        if board is None:
            probe = Probe("starts", None, family)
            probe.step, probe.error = "coordinator state", ("AssertionError", "EC2 has no Starts host to give, and no GPU host serves the mode")
        else:
            probe = while_seated(until, lambda: probe_tile("starts", board[0][0], board[0][1], family, token, viewer, resolvers))
        print(json.dumps(probe.line()), flush=True)
        failed = int(not probe.ok)
        print(json.dumps({"family": family, "modes": ["starts"], "probes": 1, "failed": failed,
                          "attribution": [probe.attributed()]}), flush=True)
        print(json.dumps({"family": family, "startsOwnHost": "not run", "ec2Refused": short,
                          "gpuBoard": "failed" if failed else "passed",
                          "reason": "EC2 had no Starts host to give, by the coordinator's own record, so the host was not "
                                    "checked; the GPU host's board was"}), flush=True)
        return failed
    if entry is None:
        probe = Probe("starts", "starts-host", family)
        probe.step, probe.error = "coordinator state", ("AssertionError", "the coordinator lists no Starts host with both names")
        probe.cause = fleet_cause(state, mode="starts-host")
    else:
        probe = starts_host_probe(entry, family, resolvers, until, admission, viewer)
        if not probe.ok and probe.error[0] in LOST_NAMES and probe.step == "starts rate":
            # The coordinator lets the host go STARTS_LINGER_MS (fleet/core/src/apply.rs) after its
            # last viewer, and lists it until its agent is gone: this viewer can come just then. It
            # launches another host for the viewer, and that one must pass, once the first is listed no
            # more. A host that closes before its keyframe (it refuses the viewer, say) has failed.
            step("/live: wait for the host that replaces the one that closed the stream")
            other = lambda s: starts_host_entry(s) is not None and not starts_lists(s, entry["host"])
            until(other, by=time.monotonic() + settle_seconds)
            state, admission, viewer = now()
            if other(state):
                print(json.dumps({**probe.line(), "ok": None, "replaced": True}), flush=True)
                probe = starts_host_probe(starts_host_entry(state), family, resolvers, until, admission, viewer)
    print(json.dumps(probe.line()), flush=True)
    failed = int(not probe.ok)
    print(json.dumps({"family": family, "modes": ["starts-host"], "probes": 1, "failed": failed,
                      "attribution": [probe.attributed()]}), flush=True)
    if not failed:
        print(json.dumps({"family": family, "startsOwnHost": "passed"}), flush=True)
    return failed


# How long the smoke reads /live after a failed probe for what the coordinator did with the
# tile: the coordinator checks a running EC2 tile every 15 s and replaces one whose renderer left
# 3 checks in a row unanswered (LIVENESS_EVERY, RENDERER_SILENT_LIMIT in src/fleet/coord/ec2.rs),
# and one more check.
REPLACED_WITHIN = 60

# How long the smoke then waits, once for all of them, until the replacement of every wall tile
# whose instance went away runs. On 2026-12-29 two took 28 and 36 s (#3189); a launch can also
# wait for EC2 to have capacity, and past this the tile's first failure stands.
REPLACEMENT_RUNS_WITHIN = 180

# What the coordinator says of an EC2 tile it found gone (src/fleet/coord/ec2_aws.rs `alive`,
# ec2.rs), as the fixed words the smoke prints.
INSTANCE_GONE = re.compile(r"(\S+) is (shutting-down|terminated|stopping|stopped)\b")


class Replacements:
    """What the coordinator reported of each probed tile after the sweep read its state: the
    first snapshot in which the tile is no longer running on the instance and generation it
    was probed on, as fixed text (`found`). The coordinator's own message can name a host, so
    only the words matched from it are kept."""

    def __init__(self, probed):
        # (mode, tile id) -> (vm, generation) the sweep probed.
        self._before = {(mode, t.get("id")): (t.get("vm"), t.get("generation")) for mode, t in probed}
        self._found = {}
        self._gone = {}

    def probed(self, mode, tile):
        return (mode, tile) in self._before

    def found(self, mode, tile):
        return self._found.get((mode, tile))

    def instance_gone(self, mode, tile, vm):
        """Whether the coordinator said by name that `vm` (region/instance id), the tile's
        instance when it was probed, is gone, as a spot interruption leaves it: not a renderer
        that failed or fell silent, a tile that only moved, nor another instance of the tile."""
        return bool(vm) and self._gone.get((mode, tile)) == vm.rpartition("/")[2]

    def replaced(self, state, mode):
        """The ids of the probed tiles of `mode` that run in `state` on another instance."""
        return {t.get("id") for _, t in tiles_of(state, mode) or []
                if (mode, t.get("id")) in self._before and t.get("phase") == "running" and t.get("vm")
                and t["vm"] != self._before[(mode, t.get("id"))][0]}

    def see(self, state):
        """Note what `state` says of every probed tile not yet accounted for; False, so it can
        stand first in a wait's predicate."""
        for mode in {m for m, _ in self._before}:
            for _, t in tiles_of(state, mode) or []:
                key = (mode, t.get("id"))
                if key not in self._before or key in self._found:
                    continue
                vm, generation = self._before[key]
                if t.get("generation") != generation:
                    self._found[key] = "after the probe the tile was relaunched"
                    continue
                failure = t.get("failure") if isinstance(t.get("failure"), dict) else {}
                message = str(failure.get("message") or t.get("error") or "")
                if t.get("phase") == "failed" or failure:
                    gone = INSTANCE_GONE.search(message)
                    if gone:
                        why = f"found its instance {gone[2]}"
                        self._gone[key] = gone[1]
                    elif "renderer failed" in message:
                        why = "found its renderer failed"
                    elif "did not answer" in message:
                        why = "found its renderer silent"
                    else:
                        why = "reported it failed"
                    self._found[key] = f"after the probe the coordinator {why} and launched the tile again"
                elif mode == "pages" and t.get("phase") == "starting":
                    # The host is the tile: an agent dialing again keeps its renders running.
                    self._found[key] = "after the probe the renders host had not reported since its latest hello"
                elif t.get("phase", "running") not in ("running", "borrowed"):
                    self._found[key] = "after the probe the coordinator launched the tile again"
                elif t.get("vm") != vm:
                    self._found[key] = "after the probe the coordinator moved the tile to another instance"
        return False


def minecraft_takeover(family, token, viewer, resolvers, until, commit, now):
    """Borrow a server, drive it once through its view socket, give it back."""
    p = Probe("minecraft", None, family)
    p.step = "take over"
    def current():
        """This probe's viewer and direct token now. A /live connection that was replaced is a
        new viewer with its own token, and a claim sent again on it is that viewer's."""
        _, admission, viewer_now = now()
        return viewer_now or viewer, ((admission or {}).get("direct") or {}).get("value") or token
    claimed = commit("claim_minecraft", {})
    reason = None if claimed else getattr(commit, "refusal", {}).get("reason")
    why = None if claimed else claim_refusal(reason)
    waited = None
    if why == CLAIM_COOLDOWN:
        # Read /live while the cooldown runs out (what the receipt says is left, at most the
        # core's cooldown), then claim once more.
        cooldown = minecraft_claim_cooldown_seconds()
        left = re.search(r"borrow again in ([0-9]+) s", reason or "")
        waited = min(int(left[1]) if left else cooldown, cooldown) + CLOCK_SKEW_SECONDS
        until(lambda s: False, by=time.monotonic() + waited)
        claimed = commit("claim_minecraft", {})
        why = None if claimed else claim_refusal(getattr(commit, "refusal", {}).get("reason"))
    if not claimed:
        p.error = ("AssertionError", f"the coordinator refused the take-over: {why}")
        return p
    try:
        held_by = time.monotonic() + 30
        def held(s):
            return any(mine(t, current()[0]) for _, t in tiles_of(s, "minecraft") or [])
        until(held, by=held_by)
        holder, admit = current()
        tile = next((t for _, t in tiles_of(now()[0], "minecraft") or [] if mine(t, holder)), None)
        if tile is None:
            p.error = ("AssertionError", "the borrowed server never showed as this viewer's")
            return p
        p = probe_tile("minecraft", "fcvm", tile, family, admit, holder, resolvers, takeover=True)
        p.tile = (p.tile or "") + " take-over"
        if waited is not None:
            p.detail["claimWaitedS"] = waited
        return p
    finally:
        # Bounded, so a silent /live cannot replace the probe being returned with a TimeoutError.
        if not commit("release_minecraft", {}, by=time.monotonic() + 30):
            p.ok = False
            p.error = p.error or ("AssertionError", "the borrowed server was not confirmed given back")



def arguments(argv):
    import argparse
    parser = argparse.ArgumentParser(description="The viewer-path smoke (module docstring).")
    parser.add_argument("--family", choices=sorted(FAMILIES), default="v4")
    parser.add_argument("--single-family", action="store_true",
                        help="require a viewer that has no other family (an IPv4-only runner)")
    parser.add_argument("--modes", default="", help="comma separated, of " + ",".join(MODES))
    parser.add_argument("--relaunch", action="store_true", help="relaunch a tile per wall half")
    parser.add_argument("--takeover", action="store_true", help="borrow and drive a Minecraft server")
    parser.add_argument("--agents", action="store_true",
                        help="print the coordinator's record of registered agents (digests), and nothing else")
    parser.add_argument("--unless-asleep", action="store_true",
                        help="with --modes or --agents: leave a sleeping fleet asleep, say {\"asleep\": true} and check nothing")
    parser.add_argument("--target", choices=("stage", "prod"), default="stage",
                        help="the fleet: staging, or prod through its Access hostname")
    parser.add_argument("--unverified", action="store_true",
                        help="prod only: a visitor without Turnstile on the public /live, and nothing else")
    parser.add_argument("--broadcast", action="store_true", help="play the broadcast over the family")
    parser.add_argument("--starts-host", action="store_true",
                        help="Starts' own host: a viewer that shows Starts mode, the host's names and its rate")
    parser.add_argument("--require-starts-class", action="store_true",
                        help="with --starts-host: fail, not skip, when the coordinator has no Starts host class")
    parser.add_argument("--gpu-board-on-shortage", action="store_true",
                        help="prod only, with --starts-host: while the coordinator says that EC2 has no Starts host to give, "
                             "require the GPU host's board instead, and say that the host was not checked")
    parser.add_argument("--settle-seconds", type=int, default=SETTLE_SECONDS,
                        help=f"how long to wait for every mode's tiles to run (1 to {SETTLE_SECONDS})")
    parser.add_argument("--hold-seconds", type=int, default=0,
                        help=f"after the viewer path, keep the seat this long (0 to {HOLD_SECONDS}), then run it again")
    parser.add_argument("--soak-servers", type=int, default=0,
                        help="with --hold-seconds: Minecraft servers each host must run through the hold (0: no soak)")
    parser.add_argument("--soak-min-tps", type=float, default=19.5, help="the lowest tick rate of a server that is well")
    parser.add_argument("--soak-max-busy", type=float, default=70.0, help="a host's busy CPUs, 95th percentile")
    parser.add_argument("--soak-max-memory-percent", type=float, default=80.0, help="the most memory a host may use")
    parser.add_argument("--soak-min-fps", type=float, default=29.0, help="the fcvm wall tiles' frame rate, 5th percentile")
    args = parser.parse_args(argv)
    if not 0 <= args.hold_seconds <= HOLD_SECONDS:
        parser.error(f"--hold-seconds is 0 to {HOLD_SECONDS}")
    if not 0 < args.settle_seconds <= SETTLE_SECONDS:
        parser.error(f"--settle-seconds is 1 to {SETTLE_SECONDS}")
    modes = tuple(m for m in args.modes.split(",") if m)
    if any(m not in MODES for m in modes):
        parser.error("unknown mode")
    if args.hold_seconds and not modes:
        parser.error("--hold-seconds needs --modes: it holds a viewer and checks it again")
    if args.soak_servers < 0 or args.soak_servers and (not args.hold_seconds or "minecraft" not in modes or "wall" not in modes):
        parser.error("--soak-servers needs --hold-seconds and --modes with wall and minecraft")
    if args.starts_host and (modes or args.relaunch or args.takeover or args.agents or args.unverified
                             or args.broadcast or args.hold_seconds):
        parser.error("--starts-host is the Starts host's check, alone")
    # Prod's smoke asks only where Terraform says that prod has the class, so there an absent class is a failure.
    if args.require_starts_class and not args.starts_host or args.starts_host and args.target == "prod" and not args.require_starts_class:
        parser.error("--require-starts-class goes with --starts-host, and --target prod --starts-host needs it")
    if args.gpu_board_on_shortage and not (args.starts_host and args.target == "prod"):
        parser.error("--gpu-board-on-shortage is for prod's Starts host check")
    if args.agents and (modes or args.relaunch or args.takeover):
        parser.error("--agents reads the coordinator's agents and nothing else")
    if args.unless_asleep and not (modes or args.agents):
        parser.error("--unless-asleep goes with --modes or --agents")
    if args.unverified and (args.target != "prod" or modes or args.relaunch or args.takeover
                            or args.agents or args.broadcast):
        parser.error("--unverified is prod's unverified-visitor probe, alone")
    if not modes and not args.relaunch and not args.agents and not args.unverified and not args.broadcast \
            and not args.starts_host:
        parser.error("nothing to check: give --modes, --relaunch, --agents, --broadcast, --starts-host or --unverified")
    return dict(family=args.family, single=args.single_family, modes=modes,
                relaunch=args.relaunch, takeover=args.takeover, agents=args.agents,
                settle_seconds=args.settle_seconds, target=args.target, unverified=args.unverified,
                broadcast=args.broadcast, hold_seconds=args.hold_seconds, starts_host=args.starts_host,
                require_starts_class=args.require_starts_class, gpu_board_on_shortage=args.gpu_board_on_shortage,
                unless_asleep=args.unless_asleep,
                soak=Soak(args.soak_servers, args.soak_min_tps, args.soak_max_busy, args.soak_max_memory_percent,
                          args.soak_min_fps) if args.soak_servers else None)


def run(argv=None):
    try:
        failed = main(**arguments(sys.argv[1:] if argv is None else argv))
        if failed:
            step("viewer path")
            raise AssertionError("a tile failed the viewer path")
    except Exception as error:
        # fixed(): describe(), plus "timed out" for a timeout and TLS's reason code.
        print(json.dumps({"status": "failed", "step": STEP, "errorType": type(error).__name__,
                          "error": fixed(error)[1]}))
        raise SystemExit(1)


if __name__ == "__main__":
    run()
