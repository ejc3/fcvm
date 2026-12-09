#!/usr/bin/python3
"""Ship this host's boot journal and cloud-init output to CloudWatch Logs.

Run by fcvm-fleet-log-ship.service with FLEET_LOG_GROUP and FLEET_LOG_REGION from
/etc/fcvm-fleet/log.env, which the launch's user data writes first thing. Two streams per
host, named after the instance: `<instance-id>/journal` (every unit's journal since boot, the
agent's included) and `<instance-id>/cloud-init` (/var/log/cloud-init-output.log, where the
user data's own output goes). A host that never says hello to the coordinator leaves its
reason there, readable after the host is terminated.

What has been shipped is kept in /var/lib/fcvm-fleet/log-ship.json (the journal cursor and the
file offset), so a restart of the service sends nothing twice and skips nothing. Lines wait in
a bounded queue; when CloudWatch cannot be reached for long enough to fill it, the oldest lines
are dropped and the count is said in the stream once it can be reached again.
"""
import json
import os
import subprocess
import sys
import threading
import time
import urllib.request
from collections import deque

STATE = "/var/lib/fcvm-fleet/log-ship.json"
CLOUD_INIT = "/var/log/cloud-init-output.log"
# CloudWatch's limits: 1 MiB a batch counting 26 bytes an event, 10,000 events, 256 KiB an event.
BATCH_BYTES = 1_000_000
BATCH_EVENTS = 10_000
LINE_MAX = 16 * 1024
QUEUE_MAX = 50_000
FLUSH_SECS = 5.0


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
    """One log stream's queue of (milliseconds, text, position) and what has been shipped."""

    def __init__(self, name):
        self.name = name
        self.lines = deque()
        self.dropped = 0
        self.lock = threading.Lock()

    def put(self, ms, text, position):
        with self.lock:
            if len(self.lines) >= QUEUE_MAX:
                self.lines.popleft()
                self.dropped += 1
            self.lines.append((ms, text[:LINE_MAX], position))

    def take(self):
        """A batch CloudWatch accepts, in time order, and the position after its last line."""
        with self.lock:
            events, size, position = [], 0, None
            if self.dropped:
                note = f"[log-ship] {self.dropped} lines dropped while CloudWatch could not be reached"
                ms = self.lines[0][0] if self.lines else int(time.time() * 1000)
                events.append({"timestamp": ms, "message": note})
                size += len(note.encode()) + 26
            while self.lines and len(events) < BATCH_EVENTS:
                ms, text, pos = self.lines[0]
                n = len(text.encode()) + 26
                if events and size + n > BATCH_BYTES:
                    break
                if events and ms < events[-1]["timestamp"]:
                    ms = events[-1]["timestamp"]
                events.append({"timestamp": ms, "message": text or " "})
                size += n
                position = pos
                self.lines.popleft()
            return events, position

    def shipped(self, had_note):
        if had_note:
            with self.lock:
                self.dropped = 0


def journal_lines(stream, cursor):
    """Follow the journal since boot (or after `cursor`), one line per entry."""
    args = ["journalctl", "--boot", "--follow", "--output=json", "--no-pager"]
    if cursor:
        args.append(f"--after-cursor={cursor}")
    proc = subprocess.Popen(args, stdout=subprocess.PIPE, text=True, errors="replace")
    for raw in proc.stdout:
        try:
            e = json.loads(raw)
        except ValueError:
            continue
        msg = e.get("MESSAGE", "")
        if isinstance(msg, list):  # a message with bytes that are not UTF-8
            msg = bytes(msg).decode(errors="replace")
        who = e.get("_SYSTEMD_UNIT") or e.get("SYSLOG_IDENTIFIER") or e.get("_COMM", "")
        ms = int(e.get("__REALTIME_TIMESTAMP", time.time() * 1e6)) // 1000
        stream.put(ms, f"{who}: {msg}", e.get("__CURSOR"))
    raise RuntimeError(f"journalctl exited {proc.wait()}")


def file_lines(stream, path, offset):
    """Follow `path` from byte `offset`, waiting for it to appear."""
    while not os.path.exists(path):
        time.sleep(1)
    with open(path, "rb") as f:
        f.seek(offset)
        partial = b""
        while True:
            chunk = f.readline()
            if not chunk:
                time.sleep(0.5)
                continue
            partial += chunk
            if not partial.endswith(b"\n"):
                continue
            offset += len(partial)
            stream.put(int(time.time() * 1000), partial.rstrip(b"\n").decode(errors="replace"), offset)
            partial = b""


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
    os.replace(tmp, path)


def ship_once(client, group, stream, state, key, state_path):
    """Sends one batch of `stream`. True when something was sent."""
    events, position = stream.take()
    if not events:
        return False
    had_note = events[0]["message"].startswith("[log-ship] ")
    for attempt in range(6):
        try:
            client.put_log_events(logGroupName=group, logStreamName=stream.name, logEvents=events)
            break
        except client.exceptions.ResourceNotFoundException:
            ensure_stream(client, group, stream.name)
        except Exception as e:  # throttling, the network: try again, then keep the lines queued
            print(f"log-ship: {stream.name}: {e}", file=sys.stderr, flush=True)
            time.sleep(min(30, 2 ** attempt))
    else:
        with stream.lock:  # put the batch back in front, in order
            for ev in reversed(events[1:] if had_note else events):
                stream.lines.appendleft((ev["timestamp"], ev["message"], position))
        return False
    stream.shipped(had_note)
    if position is not None:
        state[key] = position
        save_state(state_path, state)
    return True


def ensure_stream(client, group, name):
    try:
        client.create_log_stream(logGroupName=group, logStreamName=name)
    except client.exceptions.ResourceAlreadyExistsException:
        pass


def main():
    group, region = os.environ["FLEET_LOG_GROUP"], os.environ["FLEET_LOG_REGION"]
    import boto3

    client = boto3.client("logs", region_name=region)
    iid = instance_id()
    state = load_state(STATE)
    journal, cloud_init = Stream(f"{iid}/journal"), Stream(f"{iid}/cloud-init")
    for s in (journal, cloud_init):
        ensure_stream(client, group, s.name)
    readers = [
        threading.Thread(target=journal_lines, args=(journal, state.get("journal")), daemon=True),
        threading.Thread(target=file_lines, args=(cloud_init, CLOUD_INIT, state.get("cloud-init", 0)), daemon=True),
    ]
    for t in readers:
        t.start()
    while all(t.is_alive() for t in readers):
        sent = False
        for s, key in ((journal, "journal"), (cloud_init, "cloud-init")):
            sent |= ship_once(client, group, s, state, key, STATE)
        if not sent:
            time.sleep(FLUSH_SECS)
    sys.exit("log-ship: a reader stopped")  # systemd restarts the service from the saved state


if __name__ == "__main__":
    main()
