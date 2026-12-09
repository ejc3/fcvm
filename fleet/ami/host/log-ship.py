#!/usr/bin/python3
"""Ship this host's boot journal and cloud-init output to CloudWatch Logs.

Run by fcvm-fleet-log-ship.service with FLEET_LOG_GROUP and FLEET_LOG_REGION from
/etc/fcvm-fleet/log.env, which the launch's user data writes first thing. Two streams per
host, named after the instance: `<instance-id>/journal` (every unit's journal since boot, the
agent's included) and `<instance-id>/cloud-init` (/var/log/cloud-init-output.log, where the
user data's own output goes). A host that never says hello to the coordinator leaves its
reason there, readable after the host is terminated.

Delivery is at least once. The journal cursor and the file's inode and offset are saved
(fsynced) in /var/lib/fcvm-fleet/log-ship.json after each batch CloudWatch accepts, so a
restart resumes after the last accepted line; a batch sent just before a crash is sent again.
Both sources are on disk, so a reader waits while its stream's queue is full instead of
dropping lines. A batch CloudWatch refuses as invalid is logged and skipped. File lines carry
the time they were read, not the time they were written.
"""
import json
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.request
from collections import deque

STATE = "/var/lib/fcvm-fleet/log-ship.json"
CLOUD_INIT = "/var/log/cloud-init-output.log"
# CloudWatch's limits: 1 MiB a batch counting 26 bytes an event, 10,000 events, 256 KiB an
# event, and no more than 24 hours between a batch's first and last event.
BATCH_BYTES = 1_000_000
BATCH_EVENTS = 10_000
BATCH_SPAN_MS = 24 * 3600 * 1000 - 60_000
LINE_MAX = 16 * 1024
QUEUE_BYTES = 32 << 20
FLUSH_SECS = 5.0
BACKOFF_MAX = 300.0

sleep = time.sleep  # tests replace it
stopping = threading.Event()
RETRY_FIRST = 1.0
# CloudWatch accepts events from 14 days old (or the group's retention) to 2 hours ahead, and
# returns the others as rejected with a success. A host clock that is wrong would lose them.
OLDEST_MS = 14 * 24 * 3600 * 1000 - 3600 * 1000
NEWEST_MS = 3600 * 1000


def wait(seconds):
    """Waits for a retry, returning early when the service is told to stop."""
    stopping.wait(seconds)


def instance_id():
    imds = "http://169.254.169.254/latest"
    no_proxy = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    req = urllib.request.Request(f"{imds}/api/token", method="PUT",
                                 headers={"X-aws-ec2-metadata-token-ttl-seconds": "60"})
    token = no_proxy.open(req, timeout=5).read().decode()
    req = urllib.request.Request(f"{imds}/meta-data/instance-id",
                                 headers={"X-aws-ec2-metadata-token": token})
    return no_proxy.open(req, timeout=5).read().decode()


class Stream:
    """One log stream's queue of (milliseconds, text, position), bounded by bytes."""

    def __init__(self, name, max_bytes=QUEUE_BYTES):
        self.name = name
        self.lines = deque()
        self.bytes = 0
        self.max_bytes = max_bytes
        self.cond = threading.Condition()

    def put(self, ms, text, position):
        """Queues a line, waiting while the queue is full: the source keeps it meanwhile."""
        text = text[:LINE_MAX]
        n = len(text.encode()) + 26
        with self.cond:
            while self.lines and self.bytes + n > self.max_bytes:
                self.cond.wait()
            self.lines.append((ms, text, position))
            self.bytes += n

    def take(self):
        """The oldest lines CloudWatch accepts as one batch, removed from the queue."""
        with self.cond:
            batch, size = [], 0
            while self.lines and len(batch) < BATCH_EVENTS:
                ms, text, pos = self.lines[0]
                n = len(text.encode()) + 26
                if batch and (size + n > BATCH_BYTES or ms - batch[0][0] > BATCH_SPAN_MS):
                    break
                if batch and ms < batch[-1][0]:
                    ms = batch[-1][0]
                batch.append((ms, text, pos))
                size += n
                self.lines.popleft()
                self.bytes -= len(text.encode()) + 26
            self.cond.notify_all()
            return batch

    def give_back(self, batch):
        """Puts a batch that was not sent back in front, as it was."""
        with self.cond:
            for line in reversed(batch):
                self.lines.appendleft(line)
                self.bytes += len(line[1].encode()) + 26


def journal_args(cursor):
    # --no-tail: with --follow and no cursor journalctl would start at the last 10 entries.
    # --all: fields over 4096 bytes would otherwise come out as null.
    args = ["journalctl", "--boot", "--follow", "--no-tail", "--all", "--output=json", "--no-pager"]
    if cursor:
        args.append(f"--after-cursor={cursor}")
    return args


def journal_line(raw):
    """(milliseconds, text, cursor) of one journal JSON line, or None."""
    try:
        e = json.loads(raw)
    except ValueError:
        return None
    msg = e.get("MESSAGE")
    if isinstance(msg, list):  # a message with bytes that are not UTF-8
        msg = bytes(msg).decode(errors="replace")
    who = e.get("_SYSTEMD_UNIT") or e.get("SYSLOG_IDENTIFIER") or e.get("_COMM") or ""
    ms = int(e.get("__REALTIME_TIMESTAMP") or time.time() * 1e6) // 1000
    return ms, f"{who}: {msg or ''}", e.get("__CURSOR")


def journal_lines(stream, cursor):
    """Follow the journal since boot (or after `cursor`), one line per entry."""
    proc = subprocess.Popen(journal_args(cursor), stdout=subprocess.PIPE, text=True, errors="replace")
    for raw in proc.stdout:
        line = journal_line(raw)
        if line:
            stream.put(*line)
    raise RuntimeError(f"journalctl exited {proc.wait()}")


def utf8_boundary(b):
    """The length of `b` without a UTF-8 character its end cuts short."""
    for back in range(1, min(4, len(b)) + 1):
        c = b[-back]
        if c & 0xC0 != 0x80:  # ASCII or the first byte of a character
            need = 1 if c < 0x80 else 2 if c >> 5 == 6 else 3 if c >> 4 == 14 else 4 if c >> 3 == 30 else 1
            return len(b) - back if need > back else len(b)
    return len(b)


def read_lines(f, stream, inode, offset, at_end, stop):
    """Reads `f` from `offset` until `at_end()` says it is done, one line per newline, cutting
    a line at LINE_MAX bytes so a line that never ends cannot grow without bound. Returns the
    offset after the last line read."""
    partial, last = b"", False
    while not stop.is_set():
        chunk = f.readline(LINE_MAX - len(partial))
        if chunk:
            partial += chunk
            if not partial.endswith(b"\n") and len(partial) < LINE_MAX:
                continue
        elif not last:
            if at_end():
                last = True  # read once more: lines written before the file was replaced
            else:
                sleep(0.5)
            continue
        if partial:
            cut = len(partial)
            if not partial.endswith(b"\n") and chunk:
                cut = utf8_boundary(partial) or cut  # a cut piece ends on a whole character
            piece, partial = partial[:cut], partial[cut:]
            offset += len(piece)
            text = piece.rstrip(b"\n").decode(errors="replace")
            stream.put(int(time.time() * 1000), text, {"inode": inode, "offset": offset})
        if last and not chunk:
            break
    return offset


def file_lines(stream, path, saved, stop=stopping):
    """Follow `path` from `saved` ({"inode", "offset"}). A file replaced by rotation is read to
    its end first: the open one when it is rotated while followed, and `path`.1 (logrotate's
    name with delaycompress) when it was rotated while the service was down. A new file is
    read from its start."""
    inode, offset = saved.get("inode"), saved.get("offset", 0)
    if inode is not None:
        try:
            current = os.stat(path).st_ino
        except FileNotFoundError:
            current = None
        if current != inode:
            try:
                with open(f"{path}.1", "rb") as old:
                    if os.fstat(old.fileno()).st_ino == inode:
                        old.seek(offset)
                        read_lines(old, stream, inode, offset, lambda: True, stop)
            except FileNotFoundError:
                pass
            inode, offset = None, 0
    while not stop.is_set():
        try:
            f = open(path, "rb")
        except FileNotFoundError:
            sleep(1)
            continue
        with f:
            st = os.fstat(f.fileno())
            if st.st_ino != inode or offset > st.st_size:
                inode, offset = st.st_ino, 0
            f.seek(offset)

            def rotated(inode=inode):
                try:
                    return os.stat(path).st_ino != inode
                except FileNotFoundError:
                    return False

            offset = read_lines(f, stream, inode, offset, rotated, stop)


def load_state(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def save_state(path, state):
    tmp = f"{path}.tmp"
    with open(tmp, "w") as f:
        json.dump(state, f)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def error_code(e):
    return getattr(e, "response", {}).get("Error", {}).get("Code", type(e).__name__)


def ship_once(client, group, stream, state, key, state_path):
    """Sends one batch of `stream`. True when one was sent or skipped as invalid."""
    batch = stream.take()
    if not batch:
        return False
    now = int(time.time() * 1000)
    # Clamping keeps the batch in time order: it only raises the earliest and lowers the latest.
    events = [{"timestamp": min(max(ms, now - OLDEST_MS), now + NEWEST_MS), "message": text or " "}
              for ms, text, _ in batch]
    delay = RETRY_FIRST
    while True:
        try:
            r = client.put_log_events(logGroupName=group, logStreamName=stream.name, logEvents=events)
            rejected = r.get("rejectedLogEventsInfo") if isinstance(r, dict) else None
            if rejected:
                print(f"log-ship: {stream.name}: CloudWatch skipped events {rejected}", file=sys.stderr, flush=True)
            break
        except Exception as e:
            code = error_code(e)
            if code == "ResourceNotFoundException":
                ensure_stream(client, group, stream.name)
                continue
            if code == "InvalidParameterException":
                print(f"log-ship: {stream.name}: a batch of {len(events)} was refused and is skipped: {e}",
                      file=sys.stderr, flush=True)
                break
            # Throttling, the network, a role or group not there yet: keep the batch and wait.
            print(f"log-ship: {stream.name}: {code}: {e}", file=sys.stderr, flush=True)
            if stopping.is_set():
                stream.give_back(batch)
                return False
            wait(delay)
            delay = min(BACKOFF_MAX, delay * 2)
    if batch[-1][2] is not None:
        state[key] = batch[-1][2]
        save_state(state_path, state)
    return True


def ensure_stream(client, group, name):
    delay = RETRY_FIRST
    while True:
        try:
            client.create_log_stream(logGroupName=group, logStreamName=name)
            return
        except Exception as e:
            code = error_code(e)
            if code == "ResourceAlreadyExistsException":
                return
            print(f"log-ship: creating {name}: {code}: {e}", file=sys.stderr, flush=True)
            if stopping.is_set():
                return  # the send fails and keeps its batch
            wait(delay)
            delay = min(BACKOFF_MAX, delay * 2)


def main():
    group, region = os.environ["FLEET_LOG_GROUP"], os.environ["FLEET_LOG_REGION"]
    import boto3
    from botocore.config import Config

    # Bounded calls, so the drain at SIGTERM fits in the unit's stop timeout.
    client = boto3.client("logs", region_name=region, config=Config(
        connect_timeout=5, read_timeout=10, retries={"max_attempts": 2}))
    iid = instance_id()
    state = load_state(STATE)
    journal, cloud_init = Stream(f"{iid}/journal"), Stream(f"{iid}/cloud-init")
    streams = ((journal, "journal"), (cloud_init, "cloud-init"))
    for s, _ in streams:
        ensure_stream(client, group, s.name)
    signal.signal(signal.SIGTERM, lambda *_: stopping.set())
    readers = [
        threading.Thread(target=journal_lines, args=(journal, state.get("journal")), daemon=True),
        threading.Thread(target=file_lines, args=(cloud_init, CLOUD_INIT, state.get("cloud-init") or {}), daemon=True),
    ]
    for t in readers:
        t.start()
    while not stopping.is_set() and all(t.is_alive() for t in readers):
        sent = False
        for s, key in streams:
            sent |= ship_once(client, group, s, state, key, STATE)
        if not sent:
            stopping.wait(FLUSH_SECS)
    # Stopping (the host is being terminated): send what is queued, for at most 10 s.
    end = time.monotonic() + 10
    for s, key in streams:
        while time.monotonic() < end and ship_once(client, group, s, state, key, STATE):
            pass
    if not stopping.is_set():
        sys.exit("log-ship: a reader stopped")  # systemd restarts the service from the saved state


if __name__ == "__main__":
    main()
