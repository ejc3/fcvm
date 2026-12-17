#!/usr/bin/env python3
"""Host-aware replay server for the deep-captured corpus.

Serves the ORIGINAL urls: the replay Chromium runs with
--host-resolver-rules="MAP * 127.0.0.1", so every host resolves here; this
server picks the response by (Host header, path?query) from the capture
indexes and replays status + mime + body byte-identically (--inject-file adds
its bytes to each page's main document and to nothing else). HTTP on --port and
HTTPS on --tls-port with a self-signed cert (the bench Chromium bakes in
--ignore-certificate-errors).

Resolution order for a request URL u:
  1. exact match on the full url (scheme-insensitive)
  2. match ignoring the query string (analytics beacons carry per-view ids)
  3. 404, counted in /––misses (read by the checker for the report)

GET, HEAD and POST all resolve that way; OPTIONS is answered as a preflight.
Every reply carries the CORS headers, the 404 included, because a reply the
browser blocks is a reply the network trace cannot attribute to this server
(see Handler.end_headers).

Two optional logs, one JSON object per line, flushed per line so a log left
behind by a killed process is complete up to its last answered request:
  --dns-log PATH     {ts, peer, qname, qtype, answer} per DNS query; answer is
                     the address for A queries and "" for everything else
  --access-log PATH  {ts, peer, method, host, path, status, bytes, duration_ms,
                     matched} per HTTP and HTTPS request; host is the Host
                     header as sent; matched is "exact" (host, path and query
                     captured), "path" (query not captured, answered with the
                     first body registered for the path) or "none" (redirect,
                     404, anything else). Logs from before the field have no
                     matched key. The count of "path" answers is printed at exit.

A third, optional log is not evidence the campaign hashes; it measures the
listeners themselves:
  --listen-log PATH  one line a second per listener that did anything, and one
                     "kernel" line a second: connections accepted and the
                     time the accept thread spent in accept() (for the TLS
                     listener with --tls-handshake-in-accept that is the
                     whole handshake, because it then runs there), handler thread
                     start delay, requests answered and their handler time,
                     and the host's TcpExt ListenOverflows / ListenDrops
                     deltas with the listeners' accept-queue depth

Either log is evidence the campaign hashes once this process has exited, so
the log has to be complete when it exits. SIGTERM and SIGINT run the shutdown
sequence (stop_listeners): every listener stops accepting, the DNS responder
ends, every handler already dequeued finishes and writes its line, the logs
are closed, and main() returns 0. A connection that is open but has sent no
request (a client that died without closing it, as a bridged or routed clone
does when its namespace goes, takes no FIN with it) has its reads ended at
shutdown (ReplayServer.end_reads) and otherwise closes after IDLE_TIMEOUT_S, so
it holds neither the shutdown nor a handler thread for the rest of a run.
A line that cannot be written, in either
log, stops the server through the same sequence (ReplayServer.fail_closed):
the DNS responder closes its socket as well, both HTTP listeners end, and
main() returns 1 with the reason.
"""

import argparse
import fcntl
import hashlib
import http.server
import json
import os
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load_indexes(root: Path):
    exact, noquery, redirects = {}, {}, {}
    for idx in sorted(root.glob("*/index.json")):
        data = json.loads(idx.read_text())
        site = idx.parent
        for url, meta in data.get("resources", {}).items():
            u = urllib.parse.urlparse(url)
            key = (u.netloc, u.path, u.query)
            entry = (site / meta["file"], meta.get("status", 200), meta.get("mime", ""))
            exact.setdefault(key, entry)
            noquery.setdefault((u.netloc, u.path), entry)
        for url, r in data.get("redirects", {}).items():
            u = urllib.parse.urlparse(url)
            redirects.setdefault((u.netloc, u.path, u.query), r)
            redirects.setdefault((u.netloc, u.path), r)
    return exact, noquery, redirects


def main_documents(root: Path):
    """Each capture's main document, by key, with its body's file: its page's
    own URL, after the captured redirects that lead from it (en.wikipedia.org/
    answers with a redirect to /wiki/Main_Page, which is the document)."""
    keys = {}
    for idx in sorted(root.glob("*/index.json")):
        data = json.loads(idx.read_text())
        url, seen = data.get("url"), set()
        redirects = data.get("redirects", {})
        while url in redirects and url not in seen:
            seen.add(url)
            url = urllib.parse.urljoin(url, redirects[url].get("location", ""))
        if url in data.get("resources", {}):
            u = urllib.parse.urlparse(url)
            keys[(u.netloc, u.path, u.query)] = idx.parent / data["resources"][url]["file"]
    return keys


def inject(document: bytes, extra: bytes) -> bytes:
    """`extra` before the document's last </body>, or at its end without one."""
    at = document.lower().rfind(b"</body>")
    return document + extra if at < 0 else document[:at] + extra + document[at:]


class JsonlLog:
    """Append-only JSON-lines file; every line is flushed as it is written.

    The campaign reads both replay logs while this process is still serving, so
    a line may not sit in a stdio buffer. One lock serialises the HTTP handler
    threads; the DNS responder is a single thread.
    """

    def __init__(self, path: str):
        self.path = path
        self._lock = threading.Lock()
        self._fh = open(path, "a", encoding="utf-8")

    def write(self, row: dict) -> None:
        line = json.dumps(row, separators=(",", ":")) + "\n"
        with self._lock:
            self._fh.write(line)
            self._fh.flush()

    def close(self) -> None:
        with self._lock:
            self._fh.close()


class ListenStats:
    """Counters of one listener, drained once a second into --listen-log.

    The access log's duration_ms starts when a handler thread parses the
    request line. Everything before that is outside it: the kernel accept
    queue, the accept thread (which for the TLS listener also runs the
    handshake), and the handler thread's start. These counters cover that part.
    """

    def __init__(self, name: str):
        self.name = name
        self._lock = threading.Lock()
        self.active = 0
        self._reset()

    def _reset(self):
        self.accepts = self.accept_errors = 0
        self.accept_ms_sum = self.accept_ms_max = 0.0
        self.handshakes = self.handshake_errors = 0
        self.handshake_ms_sum = self.handshake_ms_max = 0.0
        self.thread_starts = 0
        self.thread_start_ms_sum = self.thread_start_ms_max = 0.0
        self.requests = 0
        self.request_ms_sum = self.request_ms_max = 0.0
        self.active_peak = self.active

    def accepted(self, ms: float, ok: bool = True):
        with self._lock:
            if ok:
                self.accepts += 1
            else:
                self.accept_errors += 1
            self.accept_ms_sum += ms
            self.accept_ms_max = max(self.accept_ms_max, ms)

    def handshake(self, ms: float, ok: bool = True):
        with self._lock:
            if ok:
                self.handshakes += 1
            else:
                self.handshake_errors += 1
            self.handshake_ms_sum += ms
            self.handshake_ms_max = max(self.handshake_ms_max, ms)

    def thread_started(self, ms: float):
        with self._lock:
            self.active += 1
            self.active_peak = max(self.active_peak, self.active)
            self.thread_starts += 1
            self.thread_start_ms_sum += ms
            self.thread_start_ms_max = max(self.thread_start_ms_max, ms)

    def thread_finished(self):
        with self._lock:
            self.active -= 1

    def request(self, ms: float):
        with self._lock:
            self.requests += 1
            self.request_ms_sum += ms
            self.request_ms_max = max(self.request_ms_max, ms)

    def drain(self, interval_s: float):
        """The row for the interval just ended, or None when nothing happened."""
        with self._lock:
            busy = self.accepts + self.accept_errors + self.handshakes + self.handshake_errors \
                + self.thread_starts + self.requests
            row = None
            if busy:
                row = {
                    "listener": self.name,
                    "interval_s": round(interval_s, 4),
                    "accepts": self.accepts,
                    "accept_errors": self.accept_errors,
                    "accept_ms_sum": round(self.accept_ms_sum, 3),
                    "accept_ms_max": round(self.accept_ms_max, 3),
                    # accept time of the connections that finished in this interval,
                    # over the interval. A single accept() that spans several
                    # intervals (a stalled TLS client) is charged to the one it ends
                    # in, so a row can read above 1.0; totals over a longer window
                    # (accept_ms_sum) are not biased by it.
                    "accept_busy": round(self.accept_ms_sum / (interval_s * 1000.0), 4),
                    "handshakes": self.handshakes,
                    "handshake_errors": self.handshake_errors,
                    "handshake_ms_sum": round(self.handshake_ms_sum, 3),
                    "handshake_ms_max": round(self.handshake_ms_max, 3),
                    "thread_starts": self.thread_starts,
                    "thread_start_ms_sum": round(self.thread_start_ms_sum, 3),
                    "thread_start_ms_max": round(self.thread_start_ms_max, 3),
                    "requests": self.requests,
                    "request_ms_sum": round(self.request_ms_sum, 3),
                    "request_ms_max": round(self.request_ms_max, 3),
                    "active_peak": self.active_peak,
                }
            self._reset()
            return row


def read_listen_counters(path: str = "/proc/net/netstat"):
    """(ListenOverflows, ListenDrops) from the host's TcpExt counters, or None.

    Both are host-wide and cumulative. ListenOverflows counts connections the
    kernel dropped because a listener's accept queue was full, ListenDrops
    every SYN a listener dropped for that or another reason.
    """
    try:
        with open(path) as handle:
            lines = handle.read().splitlines()
    except OSError:
        return None
    for head, vals in zip(lines, lines[1:]):
        if head.startswith("TcpExt:") and vals.startswith("TcpExt:"):
            table = dict(zip(head.split()[1:], vals.split()[1:]))
            try:
                return int(table["ListenOverflows"]), int(table["ListenDrops"])
            except (KeyError, ValueError):
                return None
    return None


def accept_queues(ports, ss: str = "ss"):
    """{port: [Recv-Q, Send-Q]} of the listening sockets on `ports`.

    For a listener Recv-Q is the number of connections the kernel has
    completed and the server has not yet accepted, and Send-Q the queue's
    limit. None when ss cannot be run.
    """
    try:
        out = subprocess.run([ss, "-H", "-ltn"], capture_output=True, text=True,
                             timeout=2, check=True).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    queues = {}
    for line in out.splitlines():
        fields = line.split()
        if len(fields) < 4:
            continue
        try:
            port = int(fields[3].rsplit(":", 1)[1])
        except (IndexError, ValueError):
            continue
        if port in ports:
            try:
                queues[port] = [int(fields[1]), int(fields[2])]
            except ValueError:
                pass
    return queues


class ListenSampler(threading.Thread):
    """Writes one row a second per busy listener, and one kernel row, to `log`."""

    def __init__(self, servers, log: "JsonlLog", interval: float = 1.0):
        super().__init__(name="listen-sampler", daemon=True)
        self.servers = list(servers)
        self.log = log
        self.interval = interval
        self._stop_event = threading.Event()
        self._counters = read_listen_counters()
        self._last = time.monotonic()

    def run(self):
        while not self._stop_event.wait(self.interval):
            self.sample()

    def sample(self):
        now = time.monotonic()
        elapsed, self._last = now - self._last, now
        ts = time.time()
        for server in self.servers:
            row = server.stats.drain(elapsed)
            if row is not None:
                row["ts"] = ts
                self.log.write(row)
        counters = read_listen_counters()
        kernel = {"ts": ts, "listener": "kernel", "interval_s": round(elapsed, 4)}
        if counters is not None and self._counters is not None:
            kernel["listen_overflows"] = counters[0] - self._counters[0]
            kernel["listen_drops"] = counters[1] - self._counters[1]
        self._counters = counters
        kernel["accept_queue"] = accept_queues({s.server_port for s in self.servers})
        self.log.write(kernel)

    def stop(self):
        """End the thread and write the last partial interval."""
        self._stop_event.set()
        self.join()
        self.sample()


# How long a connection may wait for its request (and each read within one)
# before its handler closes it. A clone whose network goes away with it
# leaves the host side of its connections open with no FIN: a bridged or
# routed clone's namespace and veth are deleted, while a rootless clone's
# pasta closes its sockets as it exits. Every corpus page loads within the
# stall gate's 15 s, so a live clone never waits this long between bytes.
IDLE_TIMEOUT_S = 30.0


class Handler(http.server.BaseHTTPRequestHandler):
    # Applied to the connection by StreamRequestHandler.setup.
    timeout = IDLE_TIMEOUT_S
    exact = {}
    noquery = {}
    redirects = {}
    misses = []
    lock = threading.Lock()
    # Answers served through the path-only fallback (the request's query
    # string was not captured); reported at exit.
    fallback_answers = 0
    # How the current request was matched: "exact" (host, path and query),
    # "path" (the fallback) or "none" (redirect, miss, anything else).
    _matched = "none"
    # --access-log: a JsonlLog, or None for no log. Set once by main().
    access_log = None
    _log_status = None
    _log_bytes = 0
    # Set per request in handle_one_request; end_headers sends the CORS
    # headers once, on whichever reply the request gets.
    _cors_sent = False
    # --connection-close: say "Connection: close" on every reply. The replay
    # speaks HTTP/1.0 and closes each connection after one reply, which a 1.0
    # reply already means; workerd's HTTP client (the Kitesurf arm) reuses the
    # connection anyway, finds it closed, and fails the request with "Network
    # connection lost". Off by default, so the other arms' replies are as before.
    close_header = False
    # --http11: answer HTTP/1.1 and keep the connection open between requests
    # (protocol_version is set by main()). Every reply carries Content-Length,
    # so a client can find where it ends. A request body that was not read to
    # its end leaves bytes the next request would be parsed from, so that
    # connection closes after its reply. An idle connection closes after
    # IDLE_TIMEOUT_S, as a silent one always has.
    keep_alive = False
    # --inject-file: bytes put into each page's main document (main_docs) and
    # into nothing else, before its </body>. The file is read whole for each
    # such request, so a writer that replaces it by rename is served old or
    # new, never half; while it is absent or empty the documents go out as
    # captured. A reply that carries the bytes says so with their sha256
    # (X-Replay-Injected), so a client can record what its page was given.
    inject_file = None
    main_docs = frozenset()

    def _injection(self, body_file):
        # By the body the reply was resolved to, not by the request: the
        # document asked for with a query nobody captured is still the document,
        # and a subresource at the document's own path is not.
        if self.inject_file is None or body_file not in self.main_docs:
            return b""
        try:
            return Path(self.inject_file).read_bytes()
        except OSError:
            return b""

    def handle_one_request(self):
        # One access line per parsed request, written after the response has
        # been flushed so `bytes` and `duration_ms` cover the whole exchange.
        # A keep-alive close or an empty request line sends no response and
        # gets no line; a 400 for an unparsable one is logged with what the
        # parser managed to read.
        ts = time.time()
        t0 = time.monotonic()
        self._log_status = None
        self._log_bytes = 0
        self._cors_sent = False
        self._matched = "none"
        try:
            super().handle_one_request()
        finally:
            stats = getattr(self.server, "stats", None)
            if stats is not None and self._log_status is not None:
                stats.request((time.monotonic() - t0) * 1000)
            if self.access_log is not None and self._log_status is not None:
                headers = getattr(self, "headers", None)
                try:
                    self.access_log.write({
                        "ts": ts,
                        "peer": f"{self.client_address[0]}:{self.client_address[1]}",
                        "method": getattr(self, "command", None) or "",
                        "host": (headers.get("Host") or "") if headers is not None else "",
                        "path": getattr(self, "path", None) or "",
                        "status": self._log_status,
                        "bytes": self._log_bytes,
                        "duration_ms": (time.monotonic() - t0) * 1000,
                        "matched": self._matched,
                    })
                except Exception as exc:  # noqa: BLE001 - whatever it was, the line is not on disk
                    # An answered, unlogged request is a hole in the evidence
                    # the campaign hashes, as an unlogged DNS query is. Left to
                    # ThreadingHTTPServer this would end one handler thread and
                    # the server would keep answering, unlogged, for the rest
                    # of the run. Stop every listener instead; the re-raise
                    # puts the traceback in corpus_serve.log via handle_error.
                    self.server.fail_closed(exc, "access")
                    raise

    def send_response(self, code, message=None):
        self._log_status = int(code)
        super().send_response(code, message)

    def send_header(self, keyword, value):
        if keyword.lower() == "content-length":
            try:
                self._log_bytes = int(value)
            except (TypeError, ValueError):
                pass
        super().send_header(keyword, value)

    def end_headers(self):
        """Add the CORS headers to whatever reply is being sent, then close
        the header block.

        Every reply goes through here: a replayed body, a replayed redirect,
        the 404 for a url the corpus does not hold, and the base class's
        error replies. They all need the headers, for one reason.

        Cross-origin subresources (fonts, module scripts, manifests) are CORS
        requests; the real CDNs send ACAO and dropping it turned every such
        fetch into net::ERR_FAILED on replay (Guardian, 2026-08-13). Echo the
        Origin rather than "*": credentialed fetches (CMP/geo APIs) reject
        the wildcard, and those gate consent overlays the pixel check sees.

        A miss needs them as much as a hit does. Without them the browser
        blocks the 404 before the renderer sees it, reports net::ERR_FAILED,
        and receives no response, so the trace records no remote address and
        cannot say the request was answered here rather than off the box.
        Measured 2026-08-29 over a 42-render diag whose results were not
        kept: 32 traced rows carried no remote address, every one of them
        cross-origin and every one answered by this server (27 GET 404, 2
        POST 404, 3 HEAD 501). Those counts are why this code is shaped the
        way it is; they are not a sealed record and nothing may be quoted
        from them. What holds the behaviour is test_corpus_serve_logs.py.
        The status is unchanged, so a url the corpus does not hold still
        says so, in the status, in the access log and in /––misses.
        """
        if not self._cors_sent:
            self._cors_sent = True
            # A request line the parser rejected has no headers to read.
            headers = getattr(self, "headers", None)
            origin = headers.get("Origin") if headers is not None else None
            self.send_header("Access-Control-Allow-Origin", origin or "*")
            if origin:
                self.send_header("Access-Control-Allow-Credentials", "true")
                self.send_header("Vary", "Origin")
            if self.close_header:
                self.send_header("Connection", "close")
        super().end_headers()

    # A request body larger than this is not read through; the connection
    # closes with the rest unread, as before. Beacons are a few KiB.
    MAX_DRAIN = 64 * 1024 * 1024
    # How long the drain waits for a body that has stopped arriving. A client
    # that sends part of its body and stops still gets its answer after this.
    DRAIN_TIMEOUT_S = 5.0

    def _drain_body(self):
        """Read and discard the request body, so the close after the answer is
        a FIN. Left unread, the body sits in the socket's receive queue when the
        HTTP/1.0 connection closes, the kernel sends a RST, and Chromium reports
        the request as net::ERR_CONNECTION_RESET (#1137). A body that stops
        arriving, or a malformed one, ends the drain and the answer goes out."""
        headers = getattr(self, "headers", None)
        if headers is None:
            return
        previous = self.connection.gettimeout()
        self._drain_deadline = time.monotonic() + self.DRAIN_TIMEOUT_S
        whole = False
        try:
            whole = self._read_body(headers)
        except (OSError, ValueError):
            pass
        finally:
            self.connection.settimeout(previous)
        if self.keep_alive and not whole:
            self.close_connection = True

    def _take(self, n):
        """Up to n bytes of the body: what the handler's buffer already holds,
        or one read from the socket with its timeout set to what is left of
        the drain's one deadline, so bytes trickled in one at a time cannot
        extend it. b"" at the end of the stream."""
        left = self._drain_deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("request body drain deadline passed")
        self.connection.settimeout(left)
        return self.rfile.read1(n)

    def _read_body(self, headers):
        """Read the request body and discard it. True when it was read to its
        end, which is what lets a kept-alive connection take another request."""
        if "chunked" in (headers.get("Transfer-Encoding") or "").lower():
            pending = b""

            def line():
                nonlocal pending
                while b"\n" not in pending and len(pending) < 1024:
                    data = self._take(4096)
                    if not data:
                        break
                    pending += data
                head, sep, pending = pending.partition(b"\n")
                return head + sep

            def skip(count):
                nonlocal pending
                used = min(count, len(pending))
                pending, count = pending[used:], count - used
                while count > 0:
                    data = self._take(min(count, 1 << 16))
                    if not data:
                        return
                    count -= len(data)

            left = self.MAX_DRAIN
            while left > 0:
                try:
                    size = int(line().split(b";")[0].strip() or b"0", 16)
                except ValueError:
                    return False
                if size == 0:
                    while line() not in (b"\r\n", b"\n", b""):
                        pass
                    return True
                if size < 0 or size > left:
                    return False
                skip(size + 2)
                left -= size
            return False
        try:
            length = int(headers.get("Content-Length") or 0)
        except ValueError:
            return False
        if length <= 0:
            return True
        if length > self.MAX_DRAIN:
            return False
        while length > 0:
            chunk = self._take(min(length, 1 << 16))
            if not chunk:
                return False
            length -= len(chunk)
        return True

    def _serve(self, body=True):
        self._drain_body()
        host = (self.headers.get("Host") or "").split(":")[0]
        u = urllib.parse.urlparse(self.path)
        entry = self.exact.get((host, u.path, u.query))
        if entry is not None:
            self._matched = "exact"
        else:
            entry = self.noquery.get((host, u.path))
            if entry is not None:
                # The captured query string differs from the requested one:
                # answered with the first body registered for the path.
                self._matched = "path"
        if self.path == "/––misses":
            payload = json.dumps(self.misses).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            if body:
                self.wfile.write(payload)
            return
        if entry is None:
            r = self.redirects.get((host, u.path, u.query)) or \
                self.redirects.get((host, u.path))
            if r:
                self.send_response(r.get("status", 302))
                self.send_header("Location", r.get("location", "/"))
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            with self.lock:
                self.misses.append(f"{host}{self.path}"[:200])
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        path, status, mime = entry
        data = path.read_bytes()
        if self._matched == "path":
            with Handler.lock:
                Handler.fallback_answers += 1
        extra = self._injection(path)
        if extra:
            data = inject(data, extra)
        # Replay the RECORDED status: coercing errors to 200 changed browser
        # behavior for captured 404/400 responses. Body-bearing 3xx entries
        # (no Location header captured) degrade to 200 so the browser does
        # not follow a redirect to nowhere; real redirect hops are replayed
        # from the captured redirect map above.
        status = status or 200
        if 300 <= status < 400:
            status = 200
        self.send_response(status)
        if mime:
            # CDP's mimeType drops the charset parameter, and captured TEXT
            # bodies are re-encoded utf-8 (getResponseBody returns decoded
            # text). Without an explicit charset Chromium assumes cp1252 and
            # every accented site renders mojibake (elmundo, 2026-08-13).
            if ("charset" not in mime
                    and (mime.startswith("text/")
                         or mime in ("application/javascript",
                                     "application/json",
                                     "image/svg+xml"))):
                mime += "; charset=utf-8"
            self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        if extra:
            self.send_header("X-Replay-Injected", hashlib.sha256(extra).hexdigest())
        self.end_headers()
        if body:
            self.wfile.write(data)

    def do_OPTIONS(self):
        # CORS preflight for credentialed fetches (CMP/geo chains): without
        # this the base handler answers 501 and the chain dies before any
        # ACAO header is ever consulted.
        self.send_response(204)
        self.send_header("Access-Control-Allow-Methods", "GET, HEAD, POST, OPTIONS")
        self.send_header(
            "Access-Control-Allow-Headers",
            self.headers.get("Access-Control-Request-Headers") or "*",
        )
        self.end_headers()

    def do_HEAD(self):
        # The same lookup as GET, headers only. Left to the base class every
        # HEAD is a 501, which for a recorded url is not the status the
        # origin gave (www.rtp.pt/rtp-sensor, in the corpus, answered 501 on
        # 2026-08-29) and for any url is an answer keyed on the method rather
        # than on what the corpus holds.
        self._serve(body=False)

    do_GET = _serve
    do_POST = _serve  # beacons POST; replay their captured (or 404) response

    def log_message(self, *a):  # quiet
        pass


# Serialises fail_closed across handler threads: the first failure is the one
# recorded, and the listeners are shut down once.
_FAIL_CLOSED = threading.Lock()


class ReplayServer(http.server.ThreadingHTTPServer):
    """One replay listener; `peers` is the list of listeners sharing the log.

    A handler whose access line could not be written calls fail_closed(): the
    error is recorded as log_failure on every peer, with the log's name as
    failed_log, and every peer is asked to stop, so serve_http() runs the
    shutdown sequence and exits 1 with the reason instead of serving on with
    a truncated log. Both listeners stop because the guest fetches through
    both, and a log with only one side's lines is as short as one with
    neither. Nothing clears the failure.
    """

    # A handler thread outlives shutdown(): a request dequeued before the
    # serve loop returned is still being answered and logged. As
    # ThreadingHTTPServer ships them the handler threads are daemon threads,
    # which server_close() does not join and the interpreter kills at exit,
    # so an exit right after shutdown() dropped the last access line while
    # the client already held the response. Non-daemon threads are the ones
    # server_close() joins (block_on_close), which is what lets
    # stop_listeners close the log only once every line is on disk.
    daemon_threads = False
    block_on_close = True

    # How long a handler thread waits for a client's hello; the handshake runs
    # there by default. With --tls-handshake-in-accept it runs in the accept
    # thread with no limit, so one client that never finishes it (a clone
    # whose namespace was deleted mid-handshake) stops every later accept.
    HANDSHAKE_TIMEOUT_S = 10.0
    # The listen() backlog unless the caller sets one: socketserver's 5 drops
    # connections at the corpus's open-loop rates (#1159), and a dropped SYN
    # is retried after 1 s. The kernel caps it at net.core.somaxconn.
    DEFAULT_BACKLOG = 1024

    # --reuse-port: SO_REUSEPORT on the listener, set here and not through
    # socketserver's allow_reuse_port, which Python has only from 3.11.
    reuse_port = False

    def server_bind(self):
        if self.reuse_port:
            self.socket.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
        super().server_bind()

    def __init__(self, address, handler, peers=None, name="http", backlog=None,
                 handshake_in_handler=False):
        # socketserver listens with request_queue_size, 5 unless a caller says
        # otherwise; it is read by server_activate, inside the base __init__.
        # The family follows the address: a routed guest reaches the replay
        # over IPv6 only (address_family is read by the base __init__ too).
        self.address_family = family_of(address[0])
        self.request_queue_size = backlog if backlog is not None else self.DEFAULT_BACKLOG
        self.name = name
        # The connections handler threads hold, for end_reads.
        self._open = set()
        self._open_lock = threading.Lock()
        self.stats = ListenStats(name)
        self.handshake_in_handler = handshake_in_handler
        self._submitted = {}
        super().__init__(address, handler)
        self.log_failure = None
        self.failed_log = None
        self.peers = peers if peers is not None else []
        self.peers.append(self)

    def get_request(self):
        # accept() on the TLS listener runs the handshake in the thread that
        # runs serve_forever, so no other connection is accepted meanwhile.
        t0 = time.monotonic()
        try:
            conn = super().get_request()
        except OSError:
            self.stats.accepted((time.monotonic() - t0) * 1000, ok=False)
            raise
        self.stats.accepted((time.monotonic() - t0) * 1000)
        return conn

    def process_request(self, request, client_address):
        self._submitted[id(request)] = time.monotonic()
        # Registered here, in the accept loop, before the handler thread
        # starts: shutdown() returns only once this loop has, so every
        # connection end_reads must see is in _open by then, including one
        # whose thread has not run yet.
        with self._open_lock:
            self._open.add(request)
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        submitted = self._submitted.pop(id(request), None)
        if submitted is not None:
            self.stats.thread_started((time.monotonic() - submitted) * 1000)
        else:
            self.stats.thread_started(0.0)
        try:
            if self.handshake_in_handler:
                h0 = time.monotonic()
                try:
                    request.settimeout(self.HANDSHAKE_TIMEOUT_S)
                    request.do_handshake()
                    request.settimeout(None)
                except OSError:
                    self.stats.handshake((time.monotonic() - h0) * 1000, ok=False)
                    self.shutdown_request(request)
                    return
                self.stats.handshake((time.monotonic() - h0) * 1000)
            super().process_request_thread(request, client_address)
        finally:
            with self._open_lock:
                self._open.discard(request)
            self.stats.thread_finished()

    def end_reads(self) -> None:
        """End the reads of every connection a handler holds.

        A handler waiting for a request, or for a TLS hello, then sees end of
        file and returns; one already answering keeps its write side and
        finishes its response and its log line. Called once the listeners have
        stopped accepting, so the handlers server_close joins are bounded by
        the responses in flight, not by clients that will never send. The
        shutdown goes through a duplicate descriptor: SSLSocket.shutdown
        drops the TLS state of a connection still being written.
        """
        with self._open_lock:
            requests = list(self._open)
        for request in requests:
            try:
                fd = request.fileno()
                if fd < 0:
                    continue
                dup = socket.socket(fileno=os.dup(fd))
            except OSError:
                continue
            try:
                dup.shutdown(socket.SHUT_RD)
            except OSError:
                pass
            finally:
                dup.close()

    def fail_closed(self, exc: BaseException, log_name: str) -> None:
        with _FAIL_CLOSED:
            if any(peer.log_failure is not None for peer in self.peers):
                return
            for peer in self.peers:
                peer.log_failure = exc
                peer.failed_log = log_name
        self.request_stop()

    def request_stop(self) -> None:
        """Ask every peer to stop accepting; returns at once.

        shutdown() blocks until the serve loop has returned, so it cannot run
        on that loop's own thread: a handler thread here, or the main thread
        inside serve_forever, which is where a signal handler runs. A helper
        thread stops the peers in list order; main() blocks in the last
        one's serve_forever, and serve_http continues from there.
        """
        threading.Thread(target=self._stop_peers, name="stop", daemon=True).start()

    def _stop_peers(self) -> None:
        for peer in self.peers:
            peer.shutdown()


def stop_listeners(peers, logs=()) -> None:
    """The shutdown sequence, in this order: no listener accepts another
    connection, every handler already dequeued runs to its end, then the
    logs are closed.

    The access line is written after the response, so a client can hold the
    whole body while the line is still to come. The campaign sends SIGTERM
    as soon as its after-run verify returns and hashes both logs once this
    process is gone; without the wait, the last handler's line was lost and
    a truncated log was hashed as clean. Every handler answers one HTTP/1.0
    request and exits, so the wait is bounded by the slowest response in
    flight; a handler that never answered owes no line, and the campaign's
    stop_corpus_serve escalates to SIGKILL after 5 s.
    """
    for peer in peers:
        peer.shutdown()
    for peer in peers:
        peer.end_reads()
    for peer in peers:
        peer.server_close()  # joins the handler threads (block_on_close)
    for log in logs:
        log.close()


def stop_dns(sock: socket.socket, thread: threading.Thread) -> None:
    """End serve_dns and wait for it: no query is answered after this
    returns, and every answered one has its line written before the DNS log
    is closed.

    The responder thread owns the socket: this function never closes it. A
    close() from another thread frees the descriptor number while the
    responder may be between reading that number and entering recvfrom, and
    a socket opened in that window is given the number, so the responder
    then reads (or blocks on) a different socket. shutdown(SHUT_RDWR) wakes a
    blocked recvfrom with an empty read, which serve_dns takes as the signal
    to close the socket itself and return. On an unconnected UDP socket the
    call raises ENOTCONN and wakes the reader all the same; a socket
    serve_dns already closed on a failed write raises EBADF. Both are
    tolerated.
    """
    try:
        sock.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass
    thread.join()


def install_signal_handlers(server: ReplayServer):
    """SIGTERM and SIGINT stop the replay with its logs complete.

    The handler runs on the main thread, inside serve_forever, so it only
    asks the peers to stop; serve_http runs the shutdown sequence once the
    loops have returned. Returns the handler.
    """
    def on_signal(signum, _frame):
        print(f"stopping on {signal.Signals(signum).name}", flush=True)
        server.request_stop()

    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, on_signal)
    return on_signal


def serve_http(plain: ReplayServer, tls: ReplayServer, err=None, logs=(), dns=None,
               sampler: "ListenSampler | None" = None) -> int:
    """Serve both listeners until a signal or a failed log write stops them.

    serve_forever() returns only through ReplayServer.request_stop (the
    signal handler, or fail_closed; nothing else calls shutdown). The shutdown
    sequence then runs: the DNS responder `dns` (its socket and thread) is
    ended and joined, and stop_listeners waits for the handlers in flight
    and closes `logs`. Returns 0 after a signal. After a failed log write the
    reason goes to `err` (stderr by default) and the status is 1; the process
    exits with it, the guest's fetches and lookups start failing, and the
    campaign records the run as unclean on the after-run bracket and the :53
    owner samples.
    """
    threading.Thread(target=plain.serve_forever, daemon=True).start()
    tls.serve_forever()
    if dns is not None:
        stop_dns(*dns)
    stop_listeners((tls, plain), logs)
    if sampler is not None:
        sampler.stop()
        sampler.log.close()
    print(f"answers served through the path-only fallback: {Handler.fallback_answers}",
          file=err or sys.stdout, flush=True)
    failure = tls.log_failure or plain.log_failure
    if failure is None:
        return 0
    print(f"FAILED: the {tls.failed_log} log could not be written, replay stopped: {failure!r}",
          file=err or sys.stderr, flush=True)
    return 1


def selfsigned(tmpdir: Path):
    crt, key = tmpdir / "replay.crt", tmpdir / "replay.key"
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
         "-keyout", str(key), "-out", str(crt), "-days", "2",
         "-subj", "/CN=corpus-replay",
         "-addext", "subjectAltName=DNS:*,DNS:localhost,IP:127.0.0.1"],
        check=True, capture_output=True)
    return crt, key


def replay_hosts(exact, noquery, redirects) -> list:
    """Every host name the capture can answer, from the three index tables."""
    hosts = set()
    for table in (exact, noquery, redirects):
        for key in table:
            name = urllib.parse.urlsplit("//" + key[0]).hostname
            if name:
                hosts.add(name)
    return sorted(hosts)


def ca_signed(tmpdir: Path, hosts, ca_out: Path):
    """A leaf for every captured host name, signed by a CA made for this run.

    For a client that verifies certificates and has no switch to stop it
    (workerd, which the Kitesurf arm runs, trusts NODE_EXTRA_CA_CERTS through
    miniflare). The default self-signed certificate's `DNS:*` matches no name
    under RFC 6125, so such a client refuses every connection. Only the CA's
    certificate is written to ca_out; both private keys die with tmpdir, as the
    default key pair does. The leaf keeps `DNS:*` too, so a client that
    ignores errors sees the same names it did before.
    """
    ca_key, ca_crt = tmpdir / "ca.key", tmpdir / "ca.crt"
    key, csr, crt = tmpdir / "replay.key", tmpdir / "replay.csr", tmpdir / "replay.crt"
    ext = tmpdir / "leaf.ext"
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
         "-keyout", str(ca_key), "-out", str(ca_crt), "-days", "2",
         "-subj", "/CN=corpus-replay CA",
         "-addext", "basicConstraints=critical,CA:TRUE",
         "-addext", "keyUsage=critical,keyCertSign,cRLSign"],
        check=True, capture_output=True)
    subprocess.run(
        ["openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
         "-keyout", str(key), "-out", str(csr), "-subj", "/CN=corpus-replay"],
        check=True, capture_output=True)
    names = ",".join(f"DNS:{h}" for h in hosts)
    ext.write_text(
        "basicConstraints=critical,CA:FALSE\n"
        "keyUsage=critical,digitalSignature,keyEncipherment\n"
        "extendedKeyUsage=serverAuth\n"
        f"subjectAltName={names}{',' if names else ''}DNS:*,DNS:localhost,IP:127.0.0.1\n")
    subprocess.run(
        ["openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca_crt),
         "-CAkey", str(ca_key), "-set_serial", str(int.from_bytes(os.urandom(8), "big")),
         "-days", "2", "-extfile", str(ext), "-out", str(crt)],
        check=True, capture_output=True)
    tmp_out = ca_out.with_name(ca_out.name + ".tmp")
    tmp_out.write_bytes(ca_crt.read_bytes())
    os.replace(tmp_out, ca_out)
    return crt, key


def shared_certificate(cert_dir: Path, hosts):
    """The CA and leaf every replay process started with this --tls-cert-dir
    serves: made by the first, under a lock, and read by the rest.

    Several processes behind one address (--reuse-port) are one server to a
    client, so they must present one leaf under one CA; each making its own, as
    ca_signed does for a single process, gave a verifying client a different
    chain per connection. The leaf's key stays in the directory for as long as
    the processes may start, so the directory is the caller's to make private
    and to remove. Returns (leaf, key, CA certificate).

    A directory is for one run of one corpus. The leaf names the hosts it was
    made for and lasts two days, and a process that loaded one for other hosts,
    or an old one, would serve a certificate its clients refuse while it said
    it was replaying. So a directory whose leaf was made for other hosts, or
    more than a day ago, is refused at start.
    """
    cert_dir.mkdir(parents=True, exist_ok=True)
    crt, key, ca = cert_dir / "replay.crt", cert_dir / "replay.key", cert_dir / "ca.pem"
    made_for = cert_dir / "hosts.json"
    wanted = sorted(set(hosts))
    with open(cert_dir / ".lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not (crt.exists() and key.exists() and ca.exists() and made_for.exists()):
            with tempfile.TemporaryDirectory(prefix="mk-", dir=cert_dir) as tmp:
                made_crt, made_key = ca_signed(Path(tmp), hosts, Path(tmp) / "ca.pem")
                (Path(tmp) / "hosts.json").write_text(json.dumps(wanted))
                # The list last: a directory without it is made again, whole.
                made_for.unlink(missing_ok=True)
                os.replace(Path(tmp) / "ca.pem", ca)
                os.replace(made_key, key)
                os.replace(made_crt, crt)
                os.replace(Path(tmp) / "hosts.json", made_for)
        else:
            if json.loads(made_for.read_text()) != wanted:
                raise SystemExit(f"--tls-cert-dir {cert_dir} holds a certificate made for other hosts "
                                 "than this corpus's; give each run a new directory")
            if time.time() - crt.stat().st_mtime > 86400:
                raise SystemExit(f"--tls-cert-dir {cert_dir} holds a certificate made more than a day "
                                 "ago (it lasts two); give each run a new directory")
    return crt, key, ca


def family_of(addr: str) -> int:
    """AF_INET6 for an IPv6 address literal, AF_INET otherwise."""
    return socket.AF_INET6 if ":" in addr else socket.AF_INET


def bind_dns(addr: str, port: int) -> socket.socket:
    """Bind the responder's UDP socket; port 0 takes an ephemeral port.

    Bound by the caller rather than inside the serving loop so a bind failure
    (dnsmasq still holding :53) is a startup error, not a dead thread behind
    HTTP servers that keep answering.
    """
    sock = socket.socket(family_of(addr), socket.SOCK_DGRAM)
    sock.bind((addr, port))
    return sock


def answer_record(answer_ip: str) -> tuple[int, int, bytes]:
    """(qtype, rdlength, rdata) of the one record type answer_ip answers.

    An IPv4 answer_ip answers A queries and leaves AAAA empty, so a client
    falls back to IPv4; an IPv6 one answers AAAA and leaves A empty, so a
    routed guest, which has no IPv4 path off its namespace, connects over
    IPv6. Every other query type is answered empty either way.
    """
    try:
        return 1, 4, socket.inet_pton(socket.AF_INET, answer_ip)
    except OSError:
        return 28, 16, socket.inet_pton(socket.AF_INET6, answer_ip)


def serve_dns(sock: socket.socket, answer_ip: str = "127.0.0.1",
              log: JsonlLog | None = None, server: "ReplayServer | None" = None):
    """Answer every A query on `sock` with answer_ip (AAAA answered empty, forcing v4).

    An IPv6 answer_ip swaps the two: AAAA queries get it and A queries are
    answered empty (answer_record).

    Browser-agnostic host mapping for the replay arm: the replay container
    mounts a resolv.conf pointing here, so ANY engine (Chromium today, WebKit
    later) resolves every corpus host to this box with no engine flags — a
    space-containing --host-resolver-rules value cannot survive the container
    env word-split, which is how the flag approach died (2026-08-13).

    With `log`, one line per answered query: {ts, peer, qname, qtype, answer},
    written and flushed before the answer is sent, so an answered query is on
    disk by the time anyone can act on the answer.
    Returns when the socket is shut down (stop_dns) or closed under it, and
    closes the socket itself on the way out; every other error on a query
    is dropped so one malformed packet cannot stop the replay. A log line that
    cannot be written is the one exception: an answered, unlogged query is a
    hole in the evidence the campaign hashes, so the responder closes its
    socket, reports the failure to `server` (any one of the HTTP listeners;
    fail_closed stops them all and main() exits 1 with the reason) and
    raises, which puts the traceback in corpus_serve.log. The guest then
    stops resolving and fetching. Closing only the socket was not enough: in
    the after-run bracket the :53 owner sampler has already stopped, so a
    clone that still held its answers fetched through the listeners that
    were still up, the bracket passed, and the truncated log was hashed as
    clean.
    """
    answer_qtype, rdlength, rdata = answer_record(answer_ip)
    try:
        _serve_dns_loop(sock, answer_qtype, rdlength, rdata, answer_ip, log, server)
    finally:
        sock.close()


def _serve_dns_loop(sock, answer_qtype, rdlength, rdata, answer_ip, log, server):
    while True:
        try:
            data, peer = sock.recvfrom(512)
        except OSError:
            if sock.fileno() < 0:
                return
            continue
        if peer is None:
            # An empty read with no sender: shutdown() was called on the
            # socket (stop_dns). Every later recvfrom returns the same at
            # once, so continuing would spin; the responder ends and closes.
            return
        try:
            if len(data) < 12:
                continue
            txid = data[:2]
            flags = b"\x81\x80"
            qd = data[12:]
            labels = []
            i = 0
            while i < len(qd) and qd[i] != 0:
                labels.append(qd[i + 1:i + 1 + qd[i]].decode("ascii", "replace"))
                i += qd[i] + 1
            qend = i + 1 + 4  # name + qtype/qclass
            question = qd[:qend]
            qtype = struct.unpack(">H", qd[i + 1:i + 3])[0]
            if qtype == answer_qtype:  # A, or AAAA for an IPv6 answer_ip
                answer = (b"\xc0\x0c" + struct.pack(">HHIH", qtype, 1, 5, rdlength)
                          + rdata)
                resp = txid + flags + struct.pack(">HHHH", 1, 1, 0, 0) + question + answer
                answered = answer_ip
            else:  # empty NOERROR (AAAA -> fall back to A, or A -> AAAA)
                resp = txid + flags + struct.pack(">HHHH", 1, 0, 0, 0) + question
                answered = ""
        except Exception:  # noqa: BLE001 - a malformed query must not kill the server
            continue
        # The line goes to disk before the answer goes out, so an answered
        # query is always logged: a reader that acts on the answer (the
        # campaign's evidence, a test) never finds the line still unwritten.
        if log is not None:
            try:
                log.write({
                    "ts": time.time(),
                    "peer": f"{peer[0]}:{peer[1]}",
                    "qname": ".".join(labels),
                    "qtype": qtype,
                    "answer": answered,
                })
            except OSError as exc:
                sock.close()
                if server is not None:
                    server.fail_closed(exc, "dns")
                raise
        try:
            sock.sendto(resp, peer)
        except OSError:
            continue


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", default=str(HERE / "corpus-live"))
    ap.add_argument("--port", type=int, default=80)
    ap.add_argument("--tls-port", type=int, default=443)
    ap.add_argument("--dns-addr", default="127.0.0.2")
    ap.add_argument("--dns-port", type=int, default=53)
    # Where the HTTP and HTTPS listeners bind. The host's loopback for a
    # rootless guest, which pasta maps the gateway onto; for a bridged or
    # routed guest, the replay address itself, which the campaign assigns to
    # a host device the guest's traffic is routed to.
    ap.add_argument("--http-addr", default="127.0.0.1")
    # The address DNS answers point at. Host-side replay: 127.0.0.1. In-guest
    # replay: 10.0.2.2, the pasta gateway, which maps guest connections onto
    # the host's loopback where this server listens; or, for a bridged or
    # routed guest, the replay address (IPv6 for routed, answered as AAAA).
    ap.add_argument("--answer-ip", default="127.0.0.1")
    ap.add_argument("--dns-log", default=None, metavar="PATH",
                    help="append one JSON line per DNS query: "
                         "ts, peer, qname, qtype, answer")
    ap.add_argument("--access-log", default=None, metavar="PATH",
                    help="append one JSON line per HTTP/HTTPS request: "
                         "ts, peer, method, host, path, status, bytes, duration_ms")
    ap.add_argument("--listen-log", default=None, metavar="PATH",
                    help="append one JSON line a second per busy listener and one "
                         "kernel line (accept-queue overflows and drops): see the "
                         "module docstring")
    ap.add_argument("--backlog", type=int, default=None, metavar="N",
                    help="listen() backlog of both listeners (default "
                         f"{ReplayServer.DEFAULT_BACKLOG}). The kernel caps it at "
                         "net.core.somaxconn")
    ap.add_argument("--connection-close", action="store_true",
                    help="send Connection: close on every reply (Handler.close_header)")
    ap.add_argument("--http11", action="store_true",
                    help="answer HTTP/1.1 and keep connections open between requests "
                         "(Handler.keep_alive); default: HTTP/1.0, one reply per connection")
    ap.add_argument("--reuse-port", action="store_true",
                    help="bind the HTTP and TLS listeners with SO_REUSEPORT, so several "
                         "replay processes share one address and the kernel spreads "
                         "connections over them; give them one --tls-cert-dir. The DNS "
                         "socket is one per address: give --dns-port 0 to all but one "
                         "process. /--misses answers for the process that took the "
                         "connection")
    ap.add_argument("--tls-cert-dir", default=None, metavar="DIR",
                    help="serve the CA-signed leaf kept in DIR, making it (with DIR/ca.pem, "
                         "the CA to trust) if DIR has none (see shared_certificate)")
    ap.add_argument("--inject-file", default=None, metavar="PATH",
                    help="put PATH's bytes into each page's main document before its "
                         "</body>, read anew for every such request (Handler.inject_file)")
    ap.add_argument("--tls-ca-out", default=None, metavar="PATH",
                    help="serve a leaf naming every captured host, signed by a CA made "
                         "for this run, and write that CA's certificate to PATH "
                         "(see ca_signed); default: one self-signed certificate")
    ap.add_argument("--tls-handshake-in-accept", action="store_true",
                    help="run the TLS handshake in the accept thread, with no time "
                         "limit, instead of in the connection's handler thread")
    return ap


def main():
    ap = build_parser()
    args = ap.parse_args()
    # Validate up front: inet_aton runs inside the responder's broad exception
    # handler, so a malformed address would silently drop every A query while
    # the servers keep running — the failure has to happen before any thread
    # starts.
    try:
        answer_record(args.answer_ip)
    except OSError:
        ap.error(f"--answer-ip is not a valid IPv4 or IPv6 address: {args.answer_ip!r}")

    Handler.exact, Handler.noquery, Handler.redirects = load_indexes(Path(args.root))
    if args.inject_file:
        Handler.inject_file = args.inject_file
        # The body each document's key is answered with: where two captures hold one
        # URL the first one's body is served (load_indexes), and that is the document.
        Handler.main_docs = frozenset(
            Handler.exact[key][0] for key in main_documents(Path(args.root))
            if key in Handler.exact)
    if args.tls_cert_dir and args.tls_ca_out:
        ap.error("--tls-cert-dir keeps its CA at DIR/ca.pem; --tls-ca-out is for one process")
    if args.reuse_port:
        ReplayServer.reuse_port = True
    Handler.access_log = JsonlLog(args.access_log) if args.access_log else None
    Handler.close_header = args.connection_close
    if args.http11:
        if args.connection_close:
            ap.error("--http11 keeps connections open; --connection-close closes each one")
        Handler.keep_alive = True
        Handler.protocol_version = "HTTP/1.1"
        # A reply is two writes, headers then body. On a kept connection Nagle's
        # algorithm holds the body until the client acknowledges the headers, and
        # the client delays that ACK: 41 ms per request on Linux loopback.
        Handler.disable_nagle_algorithm = True
    print(f"loaded {len(Handler.exact)} urls", flush=True)

    dns_log = JsonlLog(args.dns_log) if args.dns_log else None
    dns_sock = bind_dns(args.dns_addr, args.dns_port)

    # Both listeners exist before either serves: a failure on one must find
    # the other in `peers`, and neither answers a request before that.
    peers = []
    if args.backlog is not None and args.backlog < 1:
        ap.error(f"--backlog must be at least 1: {args.backlog}")
    plain = ReplayServer((args.http_addr, args.port), Handler, peers, name="http",
                         backlog=args.backlog)
    tls = ReplayServer((args.http_addr, args.tls_port), Handler, peers, name="tls",
                       backlog=args.backlog,
                       handshake_in_handler=not args.tls_handshake_in_accept)
    # The key pair lives only until it is loaded: a fixed path under /tmp was
    # shared by every server on the box, whatever user each ran as.
    with tempfile.TemporaryDirectory(prefix="corpus-replay-cert-") as tmp:
        if args.tls_cert_dir:
            crt, key, _ = shared_certificate(
                Path(args.tls_cert_dir),
                replay_hosts(Handler.exact, Handler.noquery, Handler.redirects))
        elif args.tls_ca_out:
            crt, key = ca_signed(Path(tmp), replay_hosts(Handler.exact, Handler.noquery,
                                                         Handler.redirects),
                                 Path(args.tls_ca_out))
        else:
            crt, key = selfsigned(Path(tmp))
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(str(crt), str(key))
    tls.socket = ctx.wrap_socket(tls.socket, server_side=True,
                                 do_handshake_on_connect=args.tls_handshake_in_accept)

    dns_thread = threading.Thread(target=serve_dns,
                                  args=(dns_sock, args.answer_ip, dns_log, plain), daemon=True)
    dns_thread.start()
    print(f"wildcard DNS on {args.dns_addr}:{args.dns_port} -> {args.answer_ip}", flush=True)
    install_signal_handlers(plain)
    sampler = None
    if args.listen_log:
        listen_log = JsonlLog(args.listen_log)
        listen_log.write({
            "ts": time.time(), "listener": "start",
            "tls_handshake": "accept" if args.tls_handshake_in_accept else "handler",
            "backlog": plain.request_queue_size,
            "tls_port": tls.server_port, "http_port": plain.server_port,
        })
        sampler = ListenSampler((plain, tls), listen_log)
        sampler.start()
    # The ports the listeners have: --port 0 and --tls-port 0 take free ones.
    print(f"replaying on http://127.0.0.1:{plain.server_port} and "
          f"https://127.0.0.1:{tls.server_port}", flush=True)
    return serve_http(plain, tls, sampler=sampler,
                      logs=[log for log in (Handler.access_log, dns_log) if log is not None],
                      dns=(dns_sock, dns_thread))


if __name__ == "__main__":
    sys.exit(main())
