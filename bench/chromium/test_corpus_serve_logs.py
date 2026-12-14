#!/usr/bin/env python3
"""corpus_serve.py's replay logs: one JSON line per DNS query and per HTTP request.

The campaign reads $RESULTS/corpus-dns.log and $RESULTS/corpus-access.log after
a run to show which resolver the guest used and which hosts it fetched. Each
line has to carry the fields that reader keys on, and it has to be on disk
once the handler that answered has finished, so every test below reads the log
before it is closed: a line held in a stdio buffer would not be there. The
access line follows the response, so the HTTP tests wait for the handler
through the shipped shutdown sequence (stop_listeners, which joins it) rather
than read the moment the client has the body.

Watched red 2026-08-28 against corpus_serve.py at 4d172153; the failure text is
quoted on each test.

Run: python3 -m unittest test_corpus_serve_logs -v
"""

import errno
import http.client
import io
import json
import os
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import corpus_serve  # noqa: E402

QTYPE_A = 1
QTYPE_AAAA = 28


def dns_query(name: str, qtype: int, txid: int = 0x1234) -> bytes:
    """A standard recursion-desired query, one question, built by hand."""
    packet = struct.pack(">HHHHHH", txid, 0x0100, 1, 0, 0, 0)
    for label in name.split("."):
        packet += bytes([len(label)]) + label.encode()
    return packet + b"\x00" + struct.pack(">HH", qtype, 1)


def read_jsonl(path: str) -> list:
    with open(path) as handle:
        return [json.loads(line) for line in handle if line.strip()]


class DnsLog(unittest.TestCase):
    """--dns-log: {ts, peer, qname, qtype, answer} per query, flushed per line.

    Red: `AttributeError: module 'corpus_serve' has no attribute 'bind_dns'`.
    """

    def _responder(self, log_path=None, answer_ip="10.0.2.2"):
        sock = corpus_serve.bind_dns("127.0.0.1", 0)
        port = sock.getsockname()[1]
        log = corpus_serve.JsonlLog(log_path) if log_path else None
        thread = threading.Thread(
            target=corpus_serve.serve_dns, args=(sock, answer_ip, log), daemon=True,
        )
        thread.start()
        self._dns = (sock, thread)

        def stop():
            corpus_serve.stop_dns(sock, thread)
            if log is not None:
                log.close()
            self.assertFalse(thread.is_alive(), "serve_dns outlived its test")

        self.addCleanup(stop)
        return port

    def _rows(self, log_path: str) -> list:
        """The log once the responder has ended.

        The line follows the answer, so a client that already holds the reply
        can be ahead of the line, and a read at that moment sees a log that
        is short by it. The shipped stop_dns ends the responder and joins it;
        the log stays open, so a line that is there was flushed by the
        responder, not by close().
        """
        corpus_serve.stop_dns(*self._dns)
        return read_jsonl(log_path)

    def _ask(self, port: int, name: str, qtype: int):
        client = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.addCleanup(client.close)
        client.settimeout(5)
        client.bind(("127.0.0.1", 0))  # an unbound client reports 0.0.0.0 as its name
        client.sendto(dns_query(name, qtype), ("127.0.0.1", port))
        reply, _ = client.recvfrom(512)
        return reply, "%s:%d" % client.getsockname()

    def test_an_a_query_is_logged_with_the_answer_it_got(self):
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-dns.log")
            port = self._responder(log_path)
            reply, me = self._ask(port, "blog.cloudflare.com", QTYPE_A)
            self.assertEqual(socket.inet_ntoa(reply[-4:]), "10.0.2.2",
                             "the responder no longer answers A queries")
            rows = self._rows(log_path)
            self.assertEqual(len(rows), 1, rows)
            row = rows[0]
            self.assertEqual(sorted(row), ["answer", "peer", "qname", "qtype", "ts"])
            self.assertEqual(row["qname"], "blog.cloudflare.com")
            self.assertEqual(row["qtype"], QTYPE_A)
            self.assertEqual(row["answer"], "10.0.2.2")
            self.assertEqual(row["peer"], me)
            self.assertIsInstance(row["ts"], float)

    def test_a_query_is_logged_before_it_is_answered(self):
        """The responder answered first and logged second, so a client that
        read the log on receiving its answer raced the write: seen once in
        the full suite on a loaded box, `(row,) = read_jsonl(log_path)` got
        no rows. Writing the line first makes "answered" imply "on disk",
        which is also the invariant the docstring claims. A log whose write
        waits on a gate makes the order observable: no answer may arrive
        while the gate is closed.
        """
        gate = threading.Event()
        inner = []
        real_log = corpus_serve.JsonlLog

        class GatedLog:
            def __init__(self, path):
                inner.append(real_log(path))

            def write(self, row):
                gate.wait(10)
                inner[0].write(row)

            def close(self):
                inner[0].close()

        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-dns.log")
            corpus_serve.JsonlLog = GatedLog
            try:
                port = self._responder(log_path)
            finally:
                corpus_serve.JsonlLog = real_log
            self.addCleanup(gate.set)
            client = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            self.addCleanup(client.close)
            client.bind(("127.0.0.1", 0))
            client.sendto(dns_query("fonts.gstatic.com", QTYPE_AAAA), ("127.0.0.1", port))
            client.settimeout(0.5)
            with self.assertRaises(socket.timeout,
                                   msg="the answer arrived before its log line was written"):
                client.recvfrom(512)
            self.assertEqual(read_jsonl(log_path), [])
            gate.set()
            client.settimeout(5)
            reply, _ = client.recvfrom(512)
            self.assertEqual(reply[:2], b"\x12\x34")
            (row,) = read_jsonl(log_path)
            self.assertEqual(row["qname"], "fonts.gstatic.com")

    def test_an_aaaa_query_is_logged_with_an_empty_answer(self):
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-dns.log")
            port = self._responder(log_path)
            self._ask(port, "fonts.gstatic.com", QTYPE_AAAA)
            (row,) = self._rows(log_path)
            self.assertEqual(row["qname"], "fonts.gstatic.com")
            self.assertEqual(row["qtype"], QTYPE_AAAA)
            self.assertEqual(row["answer"], "")

    def test_every_query_is_its_own_line(self):
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-dns.log")
            port = self._responder(log_path)
            for name in ("a.test", "b.test", "c.test"):
                self._ask(port, name, QTYPE_A)
            self.assertEqual([r["qname"] for r in self._rows(log_path)],
                             ["a.test", "b.test", "c.test"])

    def test_without_a_log_the_responder_still_answers_and_writes_nothing(self):
        with tempfile.TemporaryDirectory() as d:
            port = self._responder(None)
            reply, _ = self._ask(port, "blog.cloudflare.com", QTYPE_A)
            self.assertEqual(socket.inet_ntoa(reply[-4:]), "10.0.2.2")
            self.assertEqual(os.listdir(d), [])

    def test_a_log_that_cannot_be_written_ends_the_responder(self):
        """A query answered but not logged is a hole in the evidence the
        campaign hashes. The broad handler swallowed the write error and the
        resolver kept answering, unlogged, for the rest of the run. It now
        closes its socket and ends: the guest stops resolving, the :53 owner
        sampler sees no owner, and the run is refused on both counts. The
        line is written before the answer is sent, so the query whose line
        could not be written is not answered either.

        Red: the second query was answered (thread alive, socket open).
        """
        class BrokenLog:
            def write(self, _row):
                raise OSError(28, "No space left on device")

            def close(self):
                pass

        sock = corpus_serve.bind_dns("127.0.0.1", 0)
        port = sock.getsockname()[1]
        seen = []
        saved_hook = threading.excepthook
        threading.excepthook = lambda args: seen.append(args.exc_value)
        self.addCleanup(setattr, threading, "excepthook", saved_hook)
        thread = threading.Thread(target=corpus_serve.serve_dns,
                                  args=(sock, "10.0.2.2", BrokenLog()), daemon=True)
        thread.start()
        with self.assertRaises(socket.timeout,
                               msg="a query whose log line could not be written was answered"):
            self._ask(port, "blog.cloudflare.com", QTYPE_A)
        thread.join(timeout=5)
        self.assertFalse(thread.is_alive(), "serve_dns kept serving after a failed log write")
        self.assertEqual(sock.fileno(), -1, "the responder left its socket open")
        self.assertTrue(seen and isinstance(seen[0], OSError), seen)
        # No probe of the freed port: once serve_dns has closed its socket,
        # any other socket can bind port 0 and take that number, and a reply
        # from it says nothing about the responder (issue #1212). The closed
        # descriptor and the dead thread above are the closure evidence.

    class ThreadRecordingSocket(socket.socket):
        """A UDP socket that records which threads called close()."""

        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            self.closers = []

        def close(self):
            self.closers.append(threading.current_thread())
            super().close()

    def _recording_responder(self):
        corpus_serve_sock = corpus_serve.bind_dns("127.0.0.1", 0)
        sock = self.ThreadRecordingSocket(fileno=corpus_serve_sock.detach())
        thread = threading.Thread(target=corpus_serve.serve_dns,
                                  args=(sock, "10.0.2.2", None), daemon=True)
        thread.start()
        return sock, thread

    def test_stop_dns_ends_the_responder_without_a_wake_datagram(self):
        """stop_dns ends serve_dns on its own, and the responder closes its socket.

        A socket closed from another thread frees its descriptor number while
        the responder may be about to enter recvfrom on it; a socket opened
        meanwhile can be given that number, and the responder then reads (or
        blocks on) the wrong socket. So only the responder thread may close
        the socket, and stopping it takes no datagram.
        """
        sock, thread = self._recording_responder()
        port = sock.getsockname()[1]
        reply, _ = self._ask(port, "blog.cloudflare.com", QTYPE_A)
        self.assertEqual(socket.inet_ntoa(reply[-4:]), "10.0.2.2")
        stopper = threading.Thread(target=corpus_serve.stop_dns, args=(sock, thread),
                                   daemon=True)
        stopper.start()
        stopper.join(timeout=120)
        self.assertFalse(stopper.is_alive(),
                         "stop_dns did not return within 120 s of asking the responder to stop")
        self.assertFalse(thread.is_alive(), "serve_dns kept running after stop_dns")
        self.assertEqual(sock.fileno(), -1, "the responder left its socket open")
        self.assertEqual(sock.closers, [thread],
                         "the socket was closed by a thread other than the responder")

    def test_a_shut_down_socket_ends_the_responder_thread(self):
        """An empty read after shutdown ends serve_dns instead of spinning it.

        shutdown() makes every later recvfrom return an empty read with no
        peer address at once. A loop that treated that as an ordinary error
        ran at 100% of one core until the socket was closed from outside.
        """
        sock, thread = self._recording_responder()
        try:
            sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass  # ENOTCONN on an unconnected UDP socket; the shutdown still took effect
        thread.join(timeout=120)
        self.assertFalse(thread.is_alive(),
                         "serve_dns kept running after its socket was shut down")
        self.assertEqual(sock.fileno(), -1, "the responder left its socket open")


class ReplayFixture:
    """A shipped ReplayServer over a one-file corpus, for the cases below.

    A mixin rather than a base TestCase: unittest re-runs the tests it finds
    on a subclass, so inheriting the fixture from AccessLog would run the log
    tests a second time under the reply-contract class's name.
    """

    BODY = b"hello from the corpus\n"

    def _corpus(self, d: str):
        site = os.path.join(d, "corpus", "example")
        os.makedirs(site, exist_ok=True)
        with open(os.path.join(site, "a.txt"), "wb") as handle:
            handle.write(self.BODY)
        with open(os.path.join(site, "index.json"), "w") as handle:
            json.dump({"resources": {
                "https://example.test/a.txt": {"file": "a.txt", "status": 200,
                                               "mime": "text/plain"},
            }, "redirects": {
                "https://example.test/old.txt": {"status": 301,
                                                 "location": "https://example.test/a.txt"},
            }}, handle)
        return os.path.join(d, "corpus")

    def _replay(self, d: str, log=None, peers=None, start=True, handler=None):
        """The shipped server class over a one-file corpus on an ephemeral port.

        Returns (server, thread). With start=False the thread is None and the
        caller runs serve_forever itself, as serve_http does. `handler` is the
        handler class to serve with (default corpus_serve.Handler).
        """
        from pathlib import Path

        exact, noquery, redirects = corpus_serve.load_indexes(Path(self._corpus(d)))

        # A subclass, so the handler's class-level tables and log stay private
        # to this test instead of mutating corpus_serve.Handler for the suite.
        class H(handler or corpus_serve.Handler):
            pass

        H.exact, H.noquery, H.redirects = exact, noquery, redirects
        H.misses = []
        H.access_log = log
        server = corpus_serve.ReplayServer(("127.0.0.1", 0), H, peers)
        self.addCleanup(server.server_close)
        thread = None
        if start:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(server.shutdown)
        return server, thread

    def _server(self, d: str, log_path=None):
        log = corpus_serve.JsonlLog(log_path) if log_path else None
        if log is not None:
            self.addCleanup(log.close)
        return self._replay(d, log)[0]


class Ipv6Replay(ReplayFixture, unittest.TestCase):
    """A routed guest reaches the replay over IPv6 only.

    Its namespace routes no IPv4 off the host, so the campaign hands the
    server an IPv6 replay address: DNS must answer AAAA with it and leave A
    empty, and every listener must bind it.

    Red before the fix: bind_dns("::1", 0) raised `socket.gaierror` from an
    AF_INET socket, ReplayServer(("::1", 0)) raised the same from its
    AF_INET listener, and serve_dns answered no AAAA query at all.
    """

    def _responder(self, answer_ip):
        sock = corpus_serve.bind_dns("::1", 0)
        port = sock.getsockname()[1]
        log = corpus_serve.JsonlLog(os.path.join(self._dir, "corpus-dns.log"))
        thread = threading.Thread(target=corpus_serve.serve_dns,
                                  args=(sock, answer_ip, log), daemon=True)
        thread.start()
        self.addCleanup(log.close)
        self.addCleanup(corpus_serve.stop_dns, sock, thread)
        return port

    def _ask(self, port, name, qtype):
        client = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
        self.addCleanup(client.close)
        client.settimeout(5)
        client.sendto(dns_query(name, qtype), ("::1", port))
        reply, _ = client.recvfrom(512)
        return reply

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self._dir = tmp.name

    def test_an_ipv6_answer_is_given_to_aaaa_and_a_is_left_empty(self):
        port = self._responder("fd53::2")
        reply = self._ask(port, "blog.cloudflare.com", QTYPE_AAAA)
        self.assertEqual(struct.unpack(">H", reply[6:8])[0], 1, "AAAA got no answer")
        self.assertEqual(socket.inet_ntop(socket.AF_INET6, reply[-16:]), "fd53::2")
        # The record: name pointer, type, class, ttl, rdlength, then rdata.
        self.assertEqual(struct.unpack(">H", reply[-26:-24])[0], QTYPE_AAAA,
                         "the answer record is not of type AAAA")
        reply = self._ask(port, "blog.cloudflare.com", QTYPE_A)
        self.assertEqual(struct.unpack(">H", reply[6:8])[0], 0,
                         "an IPv6 replay must leave A empty, or the guest tries IPv4 first")
        rows = read_jsonl(os.path.join(self._dir, "corpus-dns.log"))
        self.assertEqual([(r["qtype"], r["answer"]) for r in rows],
                         [(QTYPE_AAAA, "fd53::2"), (QTYPE_A, "")])

    def test_an_ipv4_answer_still_leaves_aaaa_empty(self):
        port = self._responder("192.168.53.2")
        reply = self._ask(port, "example.com", QTYPE_A)
        self.assertEqual(socket.inet_ntoa(reply[-4:]), "192.168.53.2")
        reply = self._ask(port, "example.com", QTYPE_AAAA)
        self.assertEqual(struct.unpack(">H", reply[6:8])[0], 0)

    def test_a_listener_bound_to_an_ipv6_address_serves_the_corpus(self):
        exact, noquery, redirects = corpus_serve.load_indexes(
            __import__("pathlib").Path(self._corpus(self._dir)))

        class H(corpus_serve.Handler):
            pass

        H.exact, H.noquery, H.redirects = exact, noquery, redirects
        H.misses = []
        H.access_log = None
        server = corpus_serve.ReplayServer(("::1", 0), H)
        self.addCleanup(server.server_close)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        conn = http.client.HTTPConnection("::1", server.server_port, timeout=5)
        self.addCleanup(conn.close)
        conn.request("GET", "/a.txt", headers={"Host": "example.test"})
        response = conn.getresponse()
        self.assertEqual((response.status, response.read()), (200, self.BODY))


class AccessLog(ReplayFixture, unittest.TestCase):
    """--access-log: {ts, peer, method, host, path, status, bytes, duration_ms}.

    Red: `AttributeError: module 'corpus_serve' has no attribute 'JsonlLog'`.
    """

    def _rows(self, server, log_path: str) -> list:
        """The log once every handler `server` dequeued has finished.

        The access line is written after the response, so a client that
        already holds the whole body can be ahead of the line, and a read at
        that moment sees a log that is short by it. The shipped shutdown
        sequence waits for the handlers; the log stays open, so a line that
        is there was flushed by the handler, not by close().
        """
        corpus_serve.stop_listeners([server])
        return read_jsonl(log_path)

    def _get(self, port: int, path: str, host: str = "example.test"):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        self.addCleanup(conn.close)
        conn.request("GET", path, headers={"Host": host})
        me = "%s:%d" % conn.sock.getsockname()  # gone once the HTTP/1.0 body is read
        response = conn.getresponse()
        return response.status, response.read(), me

    def test_a_hit_is_logged_with_host_path_status_and_body_bytes(self):
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-access.log")
            server = self._server(d, log_path)
            status, body, me = self._get(server.server_port, "/a.txt")
            self.assertEqual((status, body), (200, self.BODY))
            (row,) = self._rows(server, log_path)
            self.assertEqual(sorted(row), ["bytes", "duration_ms", "host", "matched",
                                           "method", "path", "peer", "status", "ts"])
            self.assertEqual(row["matched"], "exact")
            self.assertEqual(row["method"], "GET")
            self.assertEqual(row["host"], "example.test")
            self.assertEqual(row["path"], "/a.txt")
            self.assertEqual(row["status"], 200)
            self.assertEqual(row["bytes"], len(self.BODY))
            self.assertEqual(row["peer"], me)
            self.assertIsInstance(row["ts"], float)
            self.assertGreaterEqual(row["duration_ms"], 0.0)

    def test_an_uncaptured_query_is_logged_as_a_path_fallback_and_counted(self):
        """/a.txt is captured with no query; /a.txt?v=9 is answered with the
        same body through the fallback and the line says so."""
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-access.log")
            server = self._server(d, log_path)
            before = corpus_serve.Handler.fallback_answers
            self.assertEqual(self._get(server.server_port, "/a.txt")[:2], (200, self.BODY))
            self.assertEqual(self._get(server.server_port, "/a.txt?v=9")[:2], (200, self.BODY))
            self.assertEqual(self._get(server.server_port, "/absent.js")[0], 404)
            rows = {r["path"]: r for r in self._rows(server, log_path)}
            exact, fallback, miss = rows["/a.txt"], rows["/a.txt?v=9"], rows["/absent.js"]
            self.assertEqual(exact["matched"], "exact")
            self.assertEqual(fallback["matched"], "path")
            self.assertEqual(miss["matched"], "none")
            self.assertEqual(corpus_serve.Handler.fallback_answers - before, 1)

    def test_a_miss_is_logged_as_a_404_with_zero_bytes(self):
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-access.log")
            server = self._server(d, log_path)
            status, _, _ = self._get(server.server_port, "/absent.js?v=1", host="cdn.test")
            self.assertEqual(status, 404)
            (row,) = self._rows(server, log_path)
            self.assertEqual(row["host"], "cdn.test")
            self.assertEqual(row["path"], "/absent.js?v=1")
            self.assertEqual(row["status"], 404)
            self.assertEqual(row["bytes"], 0)

    def test_the_host_header_port_is_kept_out_of_the_lookup_but_in_the_log(self):
        """The lookup strips :port (the guest sends Host: example.test:443 to
        the TLS listener); the log records the header as sent."""
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-access.log")
            server = self._server(d, log_path)
            status, body, _ = self._get(server.server_port, "/a.txt", host="example.test:443")
            self.assertEqual((status, body), (200, self.BODY))
            (row,) = self._rows(server, log_path)
            self.assertEqual(row["host"], "example.test:443")

    def test_without_a_log_serving_is_unchanged_and_nothing_is_written(self):
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            status, body, _ = self._get(server.server_port, "/a.txt")
            self.assertEqual((status, body), (200, self.BODY))
            corpus_serve.stop_listeners([server])
            self.assertEqual(sorted(os.listdir(d)), ["corpus"])


    def test_a_post_body_is_read_so_the_close_is_not_a_reset(self):
        """#1137: the replay answered an uncaptured POST with its 404 without
        reading the body, then closed the connection (HTTP/1.0) with the body
        still in the socket's receive queue, which the kernel turns into a
        RST. Chromium reported the beacon as net::ERR_CONNECTION_RESET with
        no remote address, and the corpus diag refused the golden for it
        (no_remote_ip), 2026-10-22. A body bigger than the handler's 8 KiB
        read buffer is what leaves bytes in the kernel queue.

        Red: ConnectionResetError on the read after the 404."""
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            body = b"x" * (256 * 1024)
            sock = socket.create_connection(("127.0.0.1", server.server_port), timeout=5)
            self.addCleanup(sock.close)
            sock.sendall(b"POST /beacon HTTP/1.1\r\nHost: telemetry.test\r\n"
                         + f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
            received = b""
            while True:
                chunk = sock.recv(65536)
                if not chunk:
                    break
                received += chunk
            self.assertTrue(received.startswith(b"HTTP/1.0 404"), received[:80])
            # The FIN can reach the client ahead of the RST, so the reset shows
            # as the socket's pending error once it has arrived.
            time.sleep(0.2)
            self.assertEqual(sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR), 0,
                             "the server reset the connection after its 404")

    def test_a_chunked_post_body_is_read_too(self):
        """The same reset for a body sent with Transfer-Encoding: chunked."""
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            chunk = b"y" * 65536
            payload = b"".join(b"%x\r\n" % len(chunk) + chunk + b"\r\n" for _ in range(4)) + b"0\r\n\r\n"
            sock = socket.create_connection(("127.0.0.1", server.server_port), timeout=5)
            self.addCleanup(sock.close)
            sock.sendall(b"POST /beacon HTTP/1.1\r\nHost: telemetry.test\r\n"
                         b"Transfer-Encoding: chunked\r\n\r\n" + payload)
            received = b""
            while True:
                part = sock.recv(65536)
                if not part:
                    break
                received += part
            self.assertTrue(received.startswith(b"HTTP/1.0 404"), received[:80])
            time.sleep(0.2)
            self.assertEqual(sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR), 0,
                             "the server reset the connection after its 404")

    def _answer_within(self, port, request, seconds, handler_attrs=None):
        sock = socket.create_connection(("127.0.0.1", port), timeout=seconds)
        self.addCleanup(sock.close)
        sock.sendall(request)
        try:
            return sock.recv(65536)
        except socket.timeout:
            return None

    def test_a_negative_chunk_size_does_not_read_to_eof(self):
        """A chunk size of -3 parses as hex; read(-3 + 2) is read(-1), which
        waits for the client to close, so a client that holds the connection
        open never gets its answer (review of #1138)."""
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            answer = self._answer_within(
                server.server_port,
                b"POST /beacon HTTP/1.1\r\nHost: telemetry.test\r\n"
                b"Transfer-Encoding: chunked\r\n\r\n-3\r\nabc", 3.0)
            self.assertIsNotNone(answer, "no answer while the client held the connection")
            self.assertTrue(answer.startswith(b"HTTP/1.0 404"), answer[:80])

    def test_an_unfinished_body_does_not_hold_the_answer(self):
        """A client that sends part of its body and stops must still get the
        answer once the drain gives up, and shutdown must not wait on it."""
        with tempfile.TemporaryDirectory() as d:
            from pathlib import Path

            exact, noquery, redirects = corpus_serve.load_indexes(Path(self._corpus(d)))

            class H(corpus_serve.Handler):
                DRAIN_TIMEOUT_S = 0.3

            H.exact, H.noquery, H.redirects = exact, noquery, redirects
            H.misses = []
            H.access_log = None
            server = corpus_serve.ReplayServer(("127.0.0.1", 0), H, None)
            self.addCleanup(server.server_close)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.addCleanup(server.shutdown)
            answer = self._answer_within(
                server.server_port,
                b"POST /beacon HTTP/1.1\r\nHost: telemetry.test\r\n"
                b"Content-Length: 100\r\n\r\n0123456789", 3.0)
            self.assertIsNotNone(answer, "no answer while the body stayed unfinished")
            self.assertTrue(answer.startswith(b"HTTP/1.0 404"), answer[:80])

    def test_a_trickled_body_is_cut_off_at_one_deadline(self):
        """A client that sends one byte at a time must not keep the drain going
        by resetting a per-read timeout: the drain has one deadline for the
        whole body (review of #1138)."""
        with tempfile.TemporaryDirectory() as d:
            from pathlib import Path

            exact, noquery, redirects = corpus_serve.load_indexes(Path(self._corpus(d)))

            class H(corpus_serve.Handler):
                DRAIN_TIMEOUT_S = 0.3

            H.exact, H.noquery, H.redirects = exact, noquery, redirects
            H.misses = []
            H.access_log = None
            server = corpus_serve.ReplayServer(("127.0.0.1", 0), H, None)
            self.addCleanup(server.server_close)
            threading.Thread(target=server.serve_forever, daemon=True).start()
            self.addCleanup(server.shutdown)
            sock = socket.create_connection(("127.0.0.1", server.server_port), timeout=0.05)
            self.addCleanup(sock.close)
            sock.sendall(b"POST /beacon HTTP/1.1\r\nHost: telemetry.test\r\n"
                         b"Content-Length: 100\r\n\r\n")
            answer = None
            deadline = time.monotonic() + 3.0
            while answer is None and time.monotonic() < deadline:
                try:
                    sock.sendall(b"x")
                except OSError:
                    break
                try:
                    answer = sock.recv(65536) or None
                except socket.timeout:
                    time.sleep(0.05)
            self.assertIsNotNone(answer, "the trickled body held the answer past 3 s")
            self.assertTrue(answer.startswith(b"HTTP/1.0 404"), answer[:80])

    class BreaksAfter:
        """A JsonlLog that writes its first `n` rows and fails every one
        after, as a disk that fills part way through a run would."""

        def __init__(self, path: str, n: int):
            self.inner = corpus_serve.JsonlLog(path)
            self.n = n
            self.calls = 0
            self._lock = threading.Lock()

        def write(self, row: dict) -> None:
            with self._lock:
                self.calls += 1
                if self.calls > self.n:
                    raise OSError(errno.ENOSPC, "No space left on device")
            self.inner.write(row)

        def close(self) -> None:
            self.inner.close()

    @staticmethod
    def _quiet(server):
        # The handler re-raises after fail_closed, so the server's
        # handle_error prints the traceback: wanted in corpus_serve.log,
        # noise here.
        server.handle_error = lambda _request, _address: None

    def test_a_log_that_cannot_be_written_stops_the_server(self):
        """A request answered but not logged is a hole in the evidence the
        campaign hashes, the same as an unlogged DNS query. The write raised
        inside one ThreadingHTTPServer handler thread, that thread died, and
        the server kept answering, unlogged, for the rest of the run: the
        URL brackets passed and write_dns_evidence hashed a truncated log.

        The line is written after the response, so the request whose line
        fails is still answered; what must not happen is a third one.

        Red: `serve_forever kept running after a failed access-log write`.
        """
        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-access.log")
            log = self.BreaksAfter(log_path, 1)
            self.addCleanup(log.close)
            server, thread = self._replay(d, log)
            self._quiet(server)
            port = server.server_port
            self.assertEqual(self._get(port, "/a.txt")[0], 200)
            self.assertEqual(self._get(port, "/a.txt")[0], 200,
                             "the line is written after the response, so the "
                             "request whose line fails is still answered")
            thread.join(timeout=5)
            self.assertFalse(thread.is_alive(),
                             "serve_forever kept running after a failed access-log write")
            self.assertIsInstance(server.log_failure, OSError)
            self.assertEqual(server.log_failure.errno, errno.ENOSPC)
            self.assertEqual(server.failed_log, "access")
            self.assertEqual(len(self._rows(server, log_path)), 1,
                             "the line that failed to write is in the log")
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
            self.addCleanup(conn.close)
            with self.assertRaises(OSError,
                                   msg="a third request was answered after the failed write"):
                conn.request("GET", "/a.txt", headers={"Host": "example.test"})
                conn.getresponse()

    def test_a_failed_write_on_one_listener_ends_both_and_serve_http_returns_1(self):
        """The guest fetches through HTTP and HTTPS alike, so a log missing
        one listener's lines is as short as one missing both. main() blocks
        in serve_http: a failure on the HTTP listener, served from a helper
        thread, must also end the HTTPS serve_forever the main thread sits
        in, and serve_http must return 1 with the reason on `err`.

        Both listeners are plain HTTP here; TLS is not what is under test.

        Red: `AttributeError: module 'corpus_serve' has no attribute
        'serve_http'`.
        """
        with tempfile.TemporaryDirectory() as d:
            log = self.BreaksAfter(os.path.join(d, "corpus-access.log"), 1)
            self.addCleanup(log.close)
            peers = []
            plain, _ = self._replay(d, log, peers, start=False)
            tls, _ = self._replay(d, log, peers, start=False)
            self._quiet(plain)
            self._quiet(tls)
            err = io.StringIO()
            returned = []
            loop = threading.Thread(
                target=lambda: returned.append(corpus_serve.serve_http(plain, tls, err)),
                daemon=True)
            loop.start()
            # A loop still running after the assertions below is a failed
            # test; stop it so it does not spin on closed sockets afterwards.
            self.addCleanup(lambda: (plain.shutdown(), tls.shutdown())
                            if loop.is_alive() else None)
            self.assertEqual(self._get(tls.server_port, "/a.txt")[0], 200)
            self.assertEqual(self._get(plain.server_port, "/a.txt")[0], 200)
            loop.join(timeout=5)
            self.assertFalse(loop.is_alive(), "serve_http kept serving after a "
                                              "failed access-log write on the HTTP listener")
            self.assertEqual(returned, [1])
            self.assertIsInstance(plain.log_failure, OSError)
            self.assertIs(tls.log_failure, plain.log_failure,
                          "the failure was not recorded on the other listener")
            self.assertIn("FAILED", err.getvalue())
            self.assertIn("No space left on device", err.getvalue())

    def test_a_dns_log_line_that_cannot_be_written_stops_the_http_listeners(self):
        """A DNS line that could not be written closed the responder's socket
        and raised in its own thread, and nothing else: the HTTP listeners
        kept answering. In the after-run bracket the :53 owner sampler has
        already stopped, the clone resolves what it still holds and fetches
        through the listeners that are still up, the bracket passes, and the
        truncated DNS log is hashed as clean. The failure must reach the
        server-wide state the access log's failure uses, so every listener
        stops and main() exits 1 with the reason.

        The line precedes the answer, so the query whose line fails is never
        answered; the responder exits without replying, and no HTTP request
        can follow it.

        Red: the responder thread died on `TypeError: serve_dns() got an
        unexpected keyword argument 'server'` before answering, so the first
        query timed out (`TimeoutError: timed out`); with the argument
        accepted and unused: `True is not false : the HTTP listener kept
        serving after a failed DNS-log write`.
        """
        with tempfile.TemporaryDirectory() as d:
            access_log = corpus_serve.JsonlLog(os.path.join(d, "corpus-access.log"))
            self.addCleanup(access_log.close)
            server, thread = self._replay(d, access_log)
            dns_log_path = os.path.join(d, "corpus-dns.log")
            dns_log = self.BreaksAfter(dns_log_path, 1)
            self.addCleanup(dns_log.close)
            sock = corpus_serve.bind_dns("127.0.0.1", 0)
            port = sock.getsockname()[1]
            seen = []
            saved_hook = threading.excepthook
            threading.excepthook = lambda args: seen.append(args.exc_value)
            self.addCleanup(setattr, threading, "excepthook", saved_hook)
            responder = threading.Thread(target=corpus_serve.serve_dns,
                                         args=(sock, "10.0.2.2", dns_log),
                                         kwargs={"server": server}, daemon=True)
            responder.start()
            client = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            self.addCleanup(client.close)
            client.settimeout(5)
            client.sendto(dns_query("first.test", QTYPE_A), ("127.0.0.1", port))
            reply, _ = client.recvfrom(512)
            self.assertEqual(socket.inet_ntoa(reply[-4:]), "10.0.2.2", "first.test was not answered")
            client.sendto(dns_query("second.test", QTYPE_A), ("127.0.0.1", port))
            responder.join(timeout=5)
            self.assertFalse(responder.is_alive(), "serve_dns kept serving after a failed log write")
            # The responder has exited, so a reply it had sent over loopback
            # would already be in this socket's buffer.
            client.setblocking(False)
            with self.assertRaises(BlockingIOError, msg="second.test was answered although its line was not written"):
                client.recvfrom(512)
            thread.join(timeout=5)
            self.assertFalse(thread.is_alive(),
                             "the HTTP listener kept serving after a failed DNS-log write")
            self.assertIsInstance(server.log_failure, OSError)
            self.assertEqual(server.log_failure.errno, errno.ENOSPC)
            self.assertEqual(server.failed_log, "dns")
            self.assertEqual([r["qname"] for r in read_jsonl(dns_log_path)], ["first.test"])
            self.assertTrue(seen and isinstance(seen[0], OSError),
                            f"the failure no longer reaches corpus_serve.log through the thread: {seen}")
            conn = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=1)
            self.addCleanup(conn.close)
            with self.assertRaises(OSError, msg="a request was answered after the failed DNS-log write"):
                conn.request("GET", "/a.txt", headers={"Host": "example.test"})
                conn.getresponse()

    def test_a_signal_stop_waits_for_the_handlers_in_flight_before_closing_the_log(self):
        """The access line follows the response, so a client can hold the
        whole body while the line is still unwritten. The campaign sends
        SIGTERM the moment the after-run verify returns and hashes the log
        once the process is gone, so a process that exited on the signal
        without waiting for that handler left a truncated log that was
        hashed as clean. The stop must end accepting, wait for every handler
        already dequeued, then close the logs, and serve_http returns 0.

        The handler holds its thread after answering until the test releases
        it, so the stop lands with the response read and the line to come,
        and a stop that returns before the release did not wait.

        Red: `AttributeError: module 'corpus_serve' has no attribute
        'install_signal_handlers'`; with a handler that ended the loops and
        closed the log without the wait: `False is not true : serve_http
        returned while a handler was still running`.
        """
        release = threading.Event()
        self.addCleanup(release.set)

        class Held(corpus_serve.Handler):
            def do_GET(self):
                self._serve()
                release.wait(timeout=10)

        with tempfile.TemporaryDirectory() as d:
            log_path = os.path.join(d, "corpus-access.log")
            log = corpus_serve.JsonlLog(log_path)
            peers = []
            plain, _ = self._replay(d, log, peers, start=False, handler=Held)
            tls, _ = self._replay(d, log, peers, start=False, handler=Held)
            returned = []
            loop = threading.Thread(
                target=lambda: returned.append(corpus_serve.serve_http(plain, tls, logs=[log])),
                daemon=True)
            loop.start()
            self.addCleanup(lambda: (plain.shutdown(), tls.shutdown())
                            if loop.is_alive() else None)
            # The real handler, installed and then put back: unittest runs
            # this on the main thread, where signal.signal is allowed.
            saved = {sig: signal.getsignal(sig) for sig in (signal.SIGTERM, signal.SIGINT)}
            for sig, previous in saved.items():
                self.addCleanup(signal.signal, sig, previous)
            on_signal = corpus_serve.install_signal_handlers(tls)
            for sig in saved:
                self.assertIs(signal.getsignal(sig), on_signal, f"{sig!r} is not handled")
            status, body, _ = self._get(plain.server_port, "/a.txt")
            self.assertEqual((status, body), (200, self.BODY))
            on_signal(signal.SIGTERM, None)
            # serve_forever polls its shutdown flag every 0.5 s, so ending
            # both loops takes up to 1 s; a stop that waits then blocks on
            # the held handler and cannot return before the release.
            loop.join(timeout=2)
            self.assertTrue(loop.is_alive(), "serve_http returned while a handler was still running")
            release.set()
            loop.join(timeout=5)
            self.assertFalse(loop.is_alive(), "serve_http did not return once the handler had finished")
            self.assertEqual(returned, [0])
            rows = read_jsonl(log_path)
            self.assertEqual(len(rows), 1,
                             "the access line of the request in flight at the stop is not in the log")
            self.assertEqual((rows[0]["status"], rows[0]["bytes"]), (200, len(self.BODY)))
            with self.assertRaises(ValueError, msg="the log is still open after the stop"):
                log.write({"late": True})
            conn = http.client.HTTPConnection("127.0.0.1", plain.server_port, timeout=1)
            self.addCleanup(conn.close)
            with self.assertRaises(OSError, msg="a request was answered after the stop"):
                conn.request("GET", "/a.txt", headers={"Host": "example.test"})
                conn.getresponse()

    def test_sigterm_to_the_process_leaves_the_last_access_line_on_disk(self):
        """main() end to end, the way stop_corpus_serve ends it: a real
        SIGTERM to the process while the handler of an already answered
        request is still running. The process must exit 0 with that
        request's line in the log.

        The wrapper makes the shipped handler hold its thread after
        answering until a flag file appears, and announces the HTTP port
        serve_http was given, which main() does not print when asked for
        port 0.

        Red: `0 != 1 : the access line of the request in flight at SIGTERM
        is not in the log (exit -15 before the handler finished)`, the
        signal's default action; with a handler that ended the loops and
        closed the log without the wait, the same with exit 0.
        """
        with tempfile.TemporaryDirectory() as d:
            root = self._corpus(d)
            log_path = os.path.join(d, "corpus-access.log")
            flag = os.path.join(d, "release")
            wrapper = textwrap.dedent(f"""
                import os, sys, time
                sys.path.insert(0, {HERE!r})
                import corpus_serve

                def held(self):
                    corpus_serve.Handler._serve(self)
                    deadline = time.monotonic() + 10
                    while not os.path.exists({flag!r}) and time.monotonic() < deadline:
                        time.sleep(0.01)

                corpus_serve.Handler.do_GET = held
                serve_http = corpus_serve.serve_http

                def announce(plain, tls, *args, **kwargs):
                    print("PORT", plain.server_port, flush=True)
                    return serve_http(plain, tls, *args, **kwargs)

                corpus_serve.serve_http = announce
                sys.exit(corpus_serve.main())
            """)
            proc = subprocess.Popen(
                [sys.executable, "-c", wrapper, "--root", root, "--port", "0",
                 "--tls-port", "0", "--dns-addr", "127.0.0.1", "--dns-port", "0",
                 "--access-log", log_path, "--dns-log", os.path.join(d, "corpus-dns.log")],
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            watchdog = threading.Timer(30, proc.kill)
            watchdog.start()
            self.addCleanup(watchdog.cancel)
            self.addCleanup(proc.stdout.close)
            self.addCleanup(proc.kill)
            port = None
            head = []
            for line in proc.stdout:
                head.append(line)
                found = re.match(r"PORT (\d+)$", line.strip())
                if found:
                    port = int(found.group(1))
                    break
            self.assertIsNotNone(port, "corpus_serve did not start:\n" + "".join(head))
            status, body, _ = self._get(port, "/a.txt")
            self.assertEqual((status, body), (200, self.BODY))
            proc.send_signal(signal.SIGTERM)
            # serve_forever polls its shutdown flag every 0.5 s, so ending
            # both loops takes up to 1 s; a process that waits then blocks
            # on the held handler and cannot exit before the flag appears.
            try:
                proc.wait(timeout=2)
            except subprocess.TimeoutExpired:
                pass
            early_exit = proc.returncode
            open(flag, "w").close()
            rest = proc.stdout.read()
            proc.wait(timeout=10)
            output = "".join(head) + rest
            rows = read_jsonl(log_path)
            self.assertEqual(len(rows), 1, "the access line of the request in flight at SIGTERM "
                             f"is not in the log (exit {early_exit} before the handler finished):\n{output}")
            self.assertEqual((rows[0]["status"], rows[0]["bytes"]), (200, len(self.BODY)))
            self.assertIsNone(early_exit,
                              f"corpus_serve exited {early_exit} while a handler was still running")
            self.assertEqual(proc.returncode, 0,
                             f"corpus_serve exited {proc.returncode} on SIGTERM:\n{output}")


class ReplyContract(ReplayFixture, unittest.TestCase):
    """Every reply this server makes has to be one the browser will deliver.

    A cross-origin fetch is a CORS request, and a reply without
    Access-Control-Allow-Origin is blocked before the renderer sees it:
    Chromium reports net::ERR_FAILED, emits no Network.responseReceived, and
    the trace row carries no remote address. reqbench's diag then counts the
    request as one it cannot attribute (no_remote_ip), which is what it
    should do, because at that point nothing in the record says whether the
    replay answered it or it left the box.

    That is not hypothetical. In the 42-render diag of 2026-08-29, 32 traced
    rows carried no remote address; corpus-access.log holds a line for every
    one of them (27 GET answered 404, 2 POST answered 404, 3 HEAD answered
    501) and every one was cross-origin. The replay had answered all 32 and
    the trace could not say so. That diag's results were not kept, so those
    counts are the provenance of this change rather than a record anything may
    be quoted from; the tests below are what hold the behaviour.

    Watched red against corpus_serve.py at 336ac438; the failure is quoted on
    each test.
    """

    def _request(self, port, method, path, host="cdn.test", origin=None):
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        self.addCleanup(conn.close)
        headers = {"Host": host}
        if origin is not None:
            headers["Origin"] = origin
        conn.request(method, path, headers=headers)
        response = conn.getresponse()
        return response, response.read()

    def test_a_miss_carries_the_cors_headers_a_hit_carries(self):
        """Red: `None != 'https://page.test' : the 404 for a url the corpus
        does not hold carries no Access-Control-Allow-Origin, so a
        cross-origin fetch of it is blocked and its trace row names no
        remote address`.
        """
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, body = self._request(server.server_port, "GET",
                                           "/absent.json", origin="https://page.test")
            self.assertEqual((response.status, body), (404, b""))
            self.assertEqual(response.headers.get("Access-Control-Allow-Origin"),
                             "https://page.test",
                             "the 404 for a url the corpus does not hold carries no "
                             "Access-Control-Allow-Origin, so a cross-origin fetch of "
                             "it is blocked and its trace row names no remote address")
            self.assertEqual(response.headers.get("Access-Control-Allow-Credentials"),
                             "true")
            self.assertEqual(response.headers.get("Vary"), "Origin")

    def test_a_miss_without_an_origin_allows_any(self):
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, _ = self._request(server.server_port, "GET", "/absent.json")
            self.assertEqual(response.status, 404)
            self.assertEqual(response.headers.get("Access-Control-Allow-Origin"), "*")
            self.assertIsNone(response.headers.get("Access-Control-Allow-Credentials"))

    def test_a_replayed_redirect_carries_them(self):
        """The captured redirect map answers before the corpus is consulted,
        so its reply is a third one that has to survive a CORS check.

        Red: `None != 'https://page.test' : a replayed redirect carries no
        Access-Control-Allow-Origin`.
        """
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, _ = self._request(server.server_port, "GET", "/old.txt",
                                        host="example.test", origin="https://page.test")
            self.assertEqual(response.status, 301)
            self.assertEqual(response.headers.get("Location"),
                             "https://example.test/a.txt")
            self.assertEqual(response.headers.get("Access-Control-Allow-Origin"),
                             "https://page.test",
                             "a replayed redirect carries no Access-Control-Allow-Origin")

    def test_a_method_with_no_handler_still_carries_them(self):
        """The base class answers 501 for a method this server does not
        implement. That reply is as cross-origin as any other.

        Red: `None != 'https://page.test' : the 501 for an unhandled method
        carries no Access-Control-Allow-Origin`.
        """
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, _ = self._request(server.server_port, "PUT", "/a.txt",
                                        host="example.test", origin="https://page.test")
            self.assertEqual(response.status, 501)
            self.assertEqual(response.headers.get("Access-Control-Allow-Origin"),
                             "https://page.test",
                             "the 501 for an unhandled method carries no "
                             "Access-Control-Allow-Origin")

    def test_head_is_answered_from_the_corpus(self):
        """A HEAD of a recorded url gets that url's status and length and no
        body, not the base class's 501 for an unimplemented method.
        www.rtp.pt/rtp-sensor is in the corpus and was answered 501 three
        times in the 2026-08-29 diag.

        Red: `501 != 200 : HEAD of a recorded url is answered on the method
        rather than from the corpus`.
        """
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, body = self._request(server.server_port, "HEAD", "/a.txt",
                                           host="example.test")
            self.assertEqual(response.status, 200,
                             "HEAD of a recorded url is answered on the method "
                             "rather than from the corpus")
            self.assertEqual(body, b"", "HEAD replied with a body")
            self.assertEqual(response.headers.get("Content-Length"),
                             str(len(self.BODY)))
            self.assertEqual(response.headers.get("Content-Type"),
                             "text/plain; charset=utf-8")

    def test_head_of_a_url_the_corpus_does_not_hold_is_a_404(self):
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, body = self._request(server.server_port, "HEAD", "/absent.json",
                                           origin="https://page.test")
            self.assertEqual(response.status, 404)
            self.assertEqual(body, b"")
            self.assertEqual(response.headers.get("Access-Control-Allow-Origin"),
                             "https://page.test")

    def test_every_reply_names_one_allowed_origin(self):
        """Two Access-Control-Allow-Origin headers are worse than none: the
        browser rejects a reply that names more than one value. The preflight
        and the hit both used to send the header themselves, so a second
        sender has to leave exactly one behind.

        Red with the explicit send left in do_OPTIONS beside the shared one:
        `['*', '*'] has length 2, expected 1`.
        """
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            for method, path, host in (("OPTIONS", "/a.txt", "example.test"),
                                       ("GET", "/a.txt", "example.test"),
                                       ("GET", "/old.txt", "example.test"),
                                       ("GET", "/absent.json", "cdn.test"),
                                       ("HEAD", "/a.txt", "example.test")):
                response, _ = self._request(server.server_port, method, path,
                                            host=host, origin="https://page.test")
                names = response.headers.get_all("Access-Control-Allow-Origin") or []
                self.assertEqual(len(names), 1,
                                 f"{method} {path} sent {names}")

    def test_the_preflight_still_lists_the_methods_it_allows(self):
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, _ = self._request(server.server_port, "OPTIONS", "/absent.json",
                                        origin="https://page.test")
            self.assertEqual(response.status, 204)
            self.assertEqual(response.headers.get("Access-Control-Allow-Origin"),
                             "https://page.test")
            self.assertEqual(response.headers.get("Access-Control-Allow-Credentials"),
                             "true")
            self.assertIn("HEAD", response.headers.get("Access-Control-Allow-Methods"))

    def test_a_miss_is_still_a_miss(self):
        """The headers are the fix; the status is not. A url the corpus does
        not hold has to keep saying so, or a stub would be indistinguishable
        from a recording.
        """
        with tempfile.TemporaryDirectory() as d:
            server = self._server(d, None)
            response, body = self._request(server.server_port, "GET", "/absent.json",
                                           origin="https://page.test")
            self.assertEqual((response.status, body), (404, b""))
            self.assertEqual(server.RequestHandlerClass.misses,
                             ["cdn.test/absent.json"])


class Flags(unittest.TestCase):
    """Both logs are optional command-line flags that default to off.

    Red: `AttributeError: module 'corpus_serve' has no attribute 'build_parser'`.
    """

    def test_both_flags_parse_and_default_to_none(self):
        parser = corpus_serve.build_parser()
        off = parser.parse_args([])
        self.assertIsNone(off.dns_log)
        self.assertIsNone(off.access_log)
        on = parser.parse_args(["--dns-log", "/r/corpus-dns.log",
                                "--access-log", "/r/corpus-access.log"])
        self.assertEqual(on.dns_log, "/r/corpus-dns.log")
        self.assertEqual(on.access_log, "/r/corpus-access.log")


if __name__ == "__main__":
    unittest.main()
