"""Tests for the fleet/tools operator scripts: the /live client (fleetlive.py), aggrun.py's
stream helpers (aggstream.py) and the run scripts' wait for the coordinator (lib.sh).
No GPU, coordinator or image library: fake servers on loopback ports the kernel picks.

    make -C fleet/tools test
"""
import asyncio
import contextlib
import importlib.util
import io
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
from pathlib import Path

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "renderer", "tools"))
sys.path.insert(0, HERE)

import aggstream  # noqa: E402
import fleetlive  # noqa: E402
import pathrun  # noqa: E402


def server(handle):
    """A loopback server that runs `handle(conn)` for one connection; returns its port."""
    ls = socket.socket()
    ls.bind(("127.0.0.1", 0))
    ls.listen(1)

    def run():
        conn, _ = ls.accept()
        try:
            handle(conn)
        finally:
            conn.close()
            ls.close()

    threading.Thread(target=run, daemon=True).start()
    return ls.getsockname()[1]


def read_request(conn):
    head = b""
    while b"\r\n\r\n" not in head:
        c = conn.recv(1)
        if not c:
            break
        head += c
    return head


def free_port():
    """A port nothing listens on: bound by the kernel's choice, then released."""
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


def in_thread(fn, timeout):
    """Run fn in a thread; returns (finished, its exception or None)."""
    out = {}

    def run():
        try:
            fn()
            out["error"] = None
        except BaseException as e:  # noqa: BLE001 - SystemExit included
            out["error"] = e

    t = threading.Thread(target=run, daemon=True)
    t.start()
    t.join(timeout)
    return not t.is_alive(), out.get("error")


class FleetLive(unittest.TestCase):
    def test_a_handshake_the_coordinator_closes_raises(self):
        # The coordinator reads the upgrade request and closes before answering it all.
        def handle(conn):
            read_request(conn)
            conn.sendall(b"HTTP/1.1 101 Switching")

        fleetlive.connect_to(f"ws://127.0.0.1:{server(handle)}/live")
        done, err = in_thread(fleetlive.Live, 5)
        self.assertTrue(done, "Live() still waits for the rest of a handshake on a closed socket")
        self.assertIsInstance(err, ConnectionError)

    def test_an_intent_whose_connection_closes_raises(self):
        # The coordinator accepts the WebSocket, reads the intent and goes away.
        def handle(conn):
            read_request(conn)
            conn.sendall(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                         b"Connection: Upgrade\r\n\r\n")
            conn.recv(4096)

        fleetlive.connect_to(f"ws://127.0.0.1:{server(handle)}/live")
        live = fleetlive.Live()
        self.addCleanup(live.close)
        done, err = in_thread(lambda: live.intent("relaunch", {"tile": "slot-1"}), 5)
        self.assertTrue(done, "intent() still waits for a receipt on a closed connection")
        self.assertIsInstance(err, ConnectionError)


class AggStream(unittest.TestCase):
    def test_no_listening_process_exits_with_the_reason(self):
        port = free_port()
        with self.assertRaises(SystemExit) as e:
            aggstream.require_listening_pid(port)
        self.assertIn(str(port), str(e.exception.code))

    def test_a_listening_process_of_this_user_is_found(self):
        ls = socket.socket()
        ls.bind(("127.0.0.1", 0))
        ls.listen(1)
        try:
            self.assertEqual(aggstream.require_listening_pid(ls.getsockname()[1]), os.getpid())
        finally:
            ls.close()

    def recorder(self, frames, alive):
        stop = threading.Event()
        t = threading.Thread(target=stop.wait, daemon=True)
        if alive:
            t.start()
            self.addCleanup(stop.set)
        return types.SimpleNamespace(frames=frames, t=t)

    def test_waiting_for_a_frame_ends_when_the_stream_ends(self):
        rec = self.recorder([], alive=False)
        done, err = in_thread(lambda: aggstream.wait_for_t(rec, 10.0, 60), 5)
        self.assertTrue(done, "the wait goes on after the recorder's stream ended")
        self.assertIsInstance(err, SystemExit)
        self.assertIn("ended", str(err.code))

    def test_waiting_for_a_frame_ends_at_its_deadline(self):
        rec = self.recorder([({"t": 1.0}, b"")], alive=True)
        t0 = time.time()
        done, err = in_thread(lambda: aggstream.wait_for_t(rec, 10.0, 0.5), 5)
        self.assertTrue(done, "the wait has no deadline")
        self.assertIsInstance(err, SystemExit)
        self.assertGreaterEqual(time.time() - t0, 0.5)

    def test_waiting_for_a_frame_returns_once_it_arrives(self):
        rec = self.recorder([({"t": 9.0}, b""), ({"t": 10.0}, b"")], alive=True)
        aggstream.wait_for_t(rec, 10.0, 5)


def wait_listening(port, secs, pid=""):
    return subprocess.run(
        ["bash", "-c", f'. "{HERE}/lib.sh"; wait_listening 127.0.0.1 {port} {secs} {pid}'],
        capture_output=True, text=True, timeout=30)


class RunScripts(unittest.TestCase):
    def test_wait_listening_returns_once_the_port_listens(self):
        port = free_port()
        ls = socket.socket()

        def bind_later():
            time.sleep(1.0)
            ls.bind(("127.0.0.1", port))
            ls.listen(8)

        threading.Thread(target=bind_later, daemon=True).start()
        try:
            r = wait_listening(port, 10)
            self.assertEqual(r.returncode, 0, r.stderr)
        finally:
            ls.close()

    def test_wait_listening_fails_after_its_time(self):
        r = wait_listening(free_port(), 1)
        self.assertEqual(r.returncode, 1)
        self.assertIn("nothing listens", r.stderr)

    def test_wait_listening_fails_when_the_server_exits(self):
        p = subprocess.Popen(["true"])
        p.wait()
        t0 = time.time()
        r = wait_listening(free_port(), 30, p.pid)
        self.assertEqual(r.returncode, 1)
        self.assertIn("exited", r.stderr)
        self.assertLess(time.time() - t0, 10)

    def test_aggrun_reads_every_stream_at_the_aggregators_height(self):
        def text(name):
            with open(os.path.join(HERE, name)) as f:
                return f.read()
        self.assertNotRegex(text("aggrun.py"), r"Recorder\([^#\n]*1080|round\(1080")
        self.assertEqual(text("aggrun.sh").count("${AGG_HEIGHT:-1080}"), 2)

    def test_the_run_scripts_wait_for_the_coordinator_instead_of_sleeping(self):
        for name in ("gpurun.sh", "aggrun.sh"):
            with open(os.path.join(HERE, name)) as f:
                text = f.read()
            lines = [line.strip() for line in text.splitlines()]
            self.assertNotIn("sleep 2", lines, f"{name} sleeps a fixed time for the coordinator")
            self.assertIn('. "$SRC/fleet/tools/lib.sh"', lines, name)
            self.assertIn("if ! wait_listening 127.0.0.1 20000 120 $CP; then", lines, name)


FAKE_AWS = r"""#!/bin/bash
# A stand-in for the AWS CLI: answers what `gpubox.sh up` asks, from FAKE_* variables, and
# logs every call to $FAKE_LOG. The box it launches is listed from then on, at FAKE_MY_TIME.
echo "$*" | tr '\n' ' ' >> "$FAKE_LOG"; echo >> "$FAKE_LOG"
args=" $* "
case "$args" in
  *" sts get-caller-identity "*) echo 123456789012 ;;
  # An image id names one image in one region: with FAKE_IMAGE_REGION set, only there.
  *" ec2 describe-images "*"--image-ids "*)
    region=$(sed -n 's/.*--region \([^ ]*\).*/\1/p' <<<"$args")
    if [ -n "${FAKE_IMAGE_REGION:-}" ] && [ "$region" != "$FAKE_IMAGE_REGION" ]; then
      echo "An error occurred (InvalidAMIID.NotFound) when calling the DescribeImages operation" >&2; exit 254
    fi
    echo "${FAKE_IMAGE_STATE:-available}" ;;
  *" ec2 describe-images "*) case "$args" in *tag:FleetImageValidated,Values=true*) echo ami-fake ;; *) echo ami-unvalidated ;; esac ;;
  *" ec2 describe-security-groups "*) echo sg-fake ;;
  *" ec2 describe-subnets "*) [ -z "${FAKE_SLOW_SUBNETS:-}" ] || sleep 3; echo subnet-fake ;;
  *" service-quotas get-service-quota "*L-3819A6DF*) echo "$FAKE_SPOT_QUOTA" ;;
  *" service-quotas get-service-quota "*L-DB2E81BA*) echo "$FAKE_OD_QUOTA" ;;
  # One gpubox, i-fakebox, lives in FAKE_BOX_REGION: found by id or by its Purpose tag only there.
  *" ec2 describe-instances "*"--instance-ids "*|*" ec2 describe-instances "*"tag:Purpose"*)
    region=$(sed -n 's/.*--region \([^ ]*\).*/\1/p' <<<"$args")
    if [ "$region" != "${FAKE_BOX_REGION:-us-east-1}" ]; then
      case "$args" in *"--instance-ids "*) echo "An error occurred (InvalidInstanceID.NotFound)" >&2; exit 254 ;; esac
    else
      case "$args" in *"--instance-ids "*) echo fcvm-fleet-gpubox ;; *) printf 'i-fakebox\trunning\tsome one\t2026-11-07T12:00:00Z\tspot\t2026-11-07T08:00:00+00:00\n' ;; esac
    fi ;;
  *" ec2 describe-instance-type-offerings "*) printf '%s\n' ${FAKE_OFFER_AZS:-us-west-2a us-west-2c} ;;
  *" ec2 describe-instances "*)
    [ -z "${FAKE_USAGE_FAIL:-}" ] || { echo "An error occurred (RequestLimitExceeded)" >&2; exit 254; }
    # Rows are "<time> <id> <purpose> <type> <cores> <threads>"; the reply has the columns
    # the query names, and VT rows only when the query asks for VT.
    rows=$(case "$args" in *"InstanceLifecycle==\`spot\`"*) m=spot; printf '%b' "$FAKE_SPOT_IN_USE" ;; *) m=on-demand; printf '%b' "$FAKE_OD_IN_USE" ;; esac
      if [ -s "$FAKE_LOG.launched" ]; then
        # Another box launched at the same time, listed only now.
        case $m in spot) printf '%b' "${FAKE_SPOT_IN_USE_AFTER:-}" ;; *) printf '%b' "${FAKE_OD_IN_USE_AFTER:-}" ;; esac
        [ "$(cat "$FAKE_LOG.launched")" != "$m" ] || printf '%s\ti-fakebox\tfcvm-fleet-gpubox\tg4dn.metal\t48\t2\n' "$FAKE_MY_TIME"
      fi)
    vt=0; case "$args" in *"\`vt\`"*) vt=1 ;; esac
    cpu=0; case "$args" in *CpuOptions.CoreCount*) cpu=1 ;; esac
    awk -v vt=$vt -v cpu=$cpu 'BEGIN {OFS = "\t"} NF {if (!vt && $4 ~ /^vt/) next; if (cpu) print $1, $2, $3, $5, $6; else print $1, $2, $3, $4}' <<<"$rows" ;;
  *" ec2 run-instances "*)
    [ -z "${FAKE_RUN_FAIL:-}" ] || { echo launched > "$FAKE_LOG.launched"; echo "An error occurred (InternalError)" >&2; exit 254; }
    case "$args" in *MarketType=spot*) echo spot ;; *) echo on-demand ;; esac > "$FAKE_LOG.launched"
    prev=""; for a in "$@"; do [ "$prev" != --user-data ] || printf '%s' "$a" > "$FAKE_LOG.userdata"; prev=$a; done
    echo i-fakebox ;;
  *" ec2 terminate-instances "*) [ -z "${FAKE_TERMINATE_FAIL:-}" ] || exit 254 ;;
  *" ec2 describe-instance-types "*)
    for t in g4dn.metal:96 g4dn.xlarge:4 g5.16xlarge:64 vt1.24xlarge:96; do
      case "$args" in *" ${t%:*} "*)
        case "$args" in *"InstanceTypes[].["*) printf '%s\t%s\n' "${t%:*}" "${t#*:}" ;; *) echo "${t#*:}" ;; esac ;; esac
    done ;;
  *" ssm get-parameter "*"/fcvm-fleet/ami-release-copies"*)
    [ -n "${FAKE_RELEASE_RECORD:-}" ] || { echo "An error occurred (ParameterNotFound)" >&2; exit 254; }
    echo "$FAKE_RELEASE_RECORD" ;;
  *" ssm get-parameter "*"/fcvm-fleet/ami-release "*)
    echo "${FAKE_RELEASE:-{\"host_amis\": {\"us-east-1\": {\"x86_64\": \"ami-00000000000000ea1\"}}}}" ;;
  *" ssm get-parameter "*) echo ami-ubuntu ;;
  *" ec2 wait "*) : ;;
  # With FAKE_SSM, a builder's reboot: the boot id changes once reboot-instances has run.
  # FAKE_SSM_STUCK leaves every command after the reboot Pending; FAKE_SYSTEM_STATUS is the
  # system status check's result. Without it SSM commands are unexpected, as before.
  *" ec2 reboot-instances "*) touch "$FAKE_LOG.rebooted" ;;
  *" ec2 describe-instance-status "*) [ -z "${FAKE_STATUS_SLOW:-}" ] || sleep "$FAKE_STATUS_SLOW"; echo "${FAKE_SYSTEM_STATUS:-ok}" ;;
  *" ssm send-command "*) [ -n "${FAKE_SSM:-}" ] || { echo "fake aws: unexpected $*" >&2; exit 1; }; if [ -e "$FAKE_LOG.rebooted" ]; then echo cmd-after; else echo cmd-before; fi ;;
  # An empty command id is refused, as the CLI's parameter validation does.
  *" ssm get-command-invocation "*"--command-id  --"*) echo "Parameter validation failed: Invalid length for parameter CommandId" >&2; exit 252 ;;
  *" ssm get-command-invocation "*"--query Status "*)
    [ -z "${FAKE_SSM_SLOW:-}" ] || sleep "$FAKE_SSM_SLOW"
    case "$args" in *cmd-after*) [ -z "${FAKE_SSM_STUCK:-}" ] || { echo Pending; exit 0; } ;; esac; echo Success ;;
  *" ssm get-command-invocation "*) [ -z "${FAKE_SSM_SLOW:-}" ] || sleep "$FAKE_SSM_SLOW"; case "$args" in *cmd-after*) echo 22222222-2222-2222-2222-222222222222 ;; *) echo 11111111-1111-1111-1111-111111111111 ;; esac ;;
  *" ssm describe-instance-information "*) echo Online ;;
  # S3 in $FAKE_S3: a key is a file, its ETag beside it; put-object --if-none-match * creates
  # it only if absent, delete-object --if-match deletes it only at that ETag.
  *" s3api put-object "*)
    key=$(sed -n 's/.*--key \([^ ]*\).*/\1/p' <<<"$*"); body=$(sed -n 's/.*--body \([^ ]*\).*/\1/p' <<<"$*")
    mkdir -p "$FAKE_S3/$(dirname "$key")"
    ( set -o noclobber; cat "$body" > "$FAKE_S3/$key" ) 2>/dev/null || { echo "An error occurred (PreconditionFailed)" >&2; exit 254; }
    etag="\"$RANDOM$RANDOM\""; echo "$etag" > "$FAKE_S3/$key.etag"; echo "$etag" ;;
  *" s3api get-object "*)
    key=$(sed -n 's/.*--key \([^ ]*\).*/\1/p' <<<"$*"); out=$(sed -n "s|.*--key [^ ]* \([^ ]*\).*|\1|p" <<<"$*")
    [ -z "${FAKE_S3_READ_FAIL:-}" ] || { echo "An error occurred (AccessDenied)" >&2; exit 254; }
    if [ "$key" = "gpubox/admission.lock" ] && [ -n "${FAKE_RELEASE_BEFORE_READ:-}" ]; then
      rm -f "$FAKE_S3/$key" "$FAKE_S3/$key.etag"
    fi
    [ -e "$FAKE_S3/$key" ] || { echo "An error occurred (${FAKE_MISSING_KEY_CODE:-NoSuchKey})" >&2; exit 254; }
    cp "$FAKE_S3/$key" "$out"; cat "$FAKE_S3/$key.etag" 2>/dev/null || echo '"none"' ;;
  *" s3api head-object "*)
    key=$(sed -n 's/.*--key \([^ ]*\).*/\1/p' <<<"$*")
    [ -z "${FAKE_LOCK_STOLEN:-}" ] || { echo '"another"'; exit 0; }
    [ -e "$FAKE_S3/$key" ] || { echo "An error occurred (404)" >&2; exit 254; }
    cat "$FAKE_S3/$key.etag" ;;
  *" s3api delete-object "*)
    key=$(sed -n 's/.*--key \([^ ]*\).*/\1/p' <<<"$*"); want=$(sed -n 's/.*--if-match \([^ ]*\).*/\1/p' <<<"$*")
    [ "$(cat "$FAKE_S3/$key.etag" 2>/dev/null)" = "$want" ] || { echo "An error occurred (PreconditionFailed)" >&2; exit 254; }
    rm -f "$FAKE_S3/$key" "$FAKE_S3/$key.etag" ;;
  *" s3 cp "*"- s3://"*) [ -z "${FAKE_LEDGER_WRITE_FAIL:-}" ] || exit 1; key=$(sed -n 's|.*- s3://[^/]*/\([^ ]*\).*|\1|p' <<<"$args"); mkdir -p "$FAKE_S3/$(dirname "$key")"; cat > "$FAKE_S3/$key" ;;
  *" s3 cp --only-show-errors "*|*" s3 rm --only-show-errors "*) : ;;
  *" s3 presign "*) echo https://assets.example/object ;;
  *) echo "fake aws: unexpected $*" >&2; exit 1 ;;
esac
"""


# The publisher's record of the live release's images in each region (SSM /fcvm-fleet/ami-release-copies).
RELEASE_RECORD = '{"images": {"us-east-1": {"host": "ami-00000000000000ea1"}, "us-west-2": {"host": "ami-00000000000000eb2"}}}'


def boxes(n, purpose="fcvm-fleet-gpubox", at="2026-11-05T23:00:00+00:00", type="g4dn.metal", cpu="48\\t2"):
    """The fake's rows for n instances: launch time, id, purpose, type, cores, threads."""
    return "".join(f"{at}\\ti-{type}-{k}\\t{purpose}\\t{type}\\t{cpu}\\n" for k in range(n))


class GpuboxWallReserve(unittest.TestCase):
    """`gpubox.sh up` leaves the wall's GPU host room in the account's G quotas (#1257)."""

    def up(self, spot_quota=192, spot_in_use="", od_quota=384, od_in_use="", s3=None, cmd=None, **extra):
        import tempfile
        d = tempfile.mkdtemp()
        s3 = s3 or os.path.join(d, "s3")
        with open(os.path.join(d, "aws"), "w") as f:
            f.write(FAKE_AWS)
        os.chmod(os.path.join(d, "aws"), 0o755)
        log = os.path.join(d, "calls")
        env = dict(os.environ, PATH=f"{d}:{os.environ['PATH']}", FAKE_LOG=log, GPUBOX_USE_ENV="1",
                   FAKE_S3=s3, FAKE_SPOT_QUOTA=str(spot_quota), FAKE_OD_QUOTA=str(od_quota),
                   FAKE_SPOT_IN_USE=spot_in_use, FAKE_OD_IN_USE=od_in_use,
                   FAKE_MY_TIME="2026-11-06T00:00:00+00:00", **{"GPUBOX_REGION": "us-east-1", "REGION": "us-east-1", "GPUBOX_AZS": "a", "AZS": "a",
                      "FAKE_RELEASE_RECORD": RELEASE_RECORD, **extra})
        env = {k: v for k, v in env.items() if v is not None}
        cmd = cmd or ["bash", os.path.join(HERE, "gpubox.sh"), "up", "--no-wait"]
        r = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
        with open(log) as f:
            calls = f.read().splitlines()
        r.log, r.calls = log, calls
        self.calls = calls
        def named(word):
            return [c for c in calls if f" {word} " in f" {c} "]
        return r, named("run-instances"), named("terminate-instances")

    def test_a_full_quota_launches_nothing(self):
        # 2026-11-05: gpuboxes held the 384 on-demand vCPUs and the spot quota had no room
        # for a box and the wall's host: the wall's host waited 13 minutes.
        r, launches, _ = self.up(spot_in_use=boxes(1), od_in_use=boxes(3))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [], r.stderr)
        self.assertIn("wall", r.stderr)

    def test_spot_goes_first_when_it_leaves_the_wall_room(self):
        r, launches, ends = self.up(od_in_use=boxes(3))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(launches), 1, launches)
        self.assertIn("MarketType=spot", launches[0])
        self.assertEqual(ends, [])

    def test_on_demand_only_with_room_for_the_wall_host_and_its_tiles(self):
        # 96 for the box, 96 for the wall's host and 32 for its on-demand tiles.
        r, launches, _ = self.up(spot_in_use=boxes(1), od_in_use=boxes(1))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(launches), 1, launches)
        self.assertNotIn("MarketType=spot", launches[0])
        r, launches, _ = self.up(spot_in_use=boxes(1), od_in_use=boxes(2))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [])

    def test_unreadable_usage_launches_nothing(self):
        r, launches, _ = self.up(FAKE_USAGE_FAIL="1")
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [], r.stderr)
        self.assertIn("could not be read", r.stderr)
        self.assertNotIn("unexpected", r.stderr)

    def test_two_ups_at_once_admit_one_box_into_the_room(self):
        # Spot has room for one box and the wall's host, on demand for none, and neither
        # listing ever shows the other's box (describe-instances is eventually consistent).
        import tempfile
        from concurrent.futures import ThreadPoolExecutor
        s3 = tempfile.mkdtemp()
        with ThreadPoolExecutor(2) as ex:
            runs = list(ex.map(lambda _: self.up(od_in_use=boxes(3), s3=s3), range(2)))
        self.assertEqual(sorted(r.returncode == 0 for r, _, _ in runs), [False, True], [r.stderr for r, _, _ in runs])
        self.assertEqual(sum(len(launches) for _, launches, _ in runs), 1)
        self.assertFalse(os.path.exists(os.path.join(s3, "gpubox", "admission.lock")), "the lock was left behind")

    def test_a_lock_broken_before_the_launch_launches_nothing(self):
        r, launches, _ = self.up(od_in_use=boxes(3), FAKE_LOCK_STOLEN="1")
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [], r.stderr)
        self.assertIn("the admission lock was broken", r.stderr)

    def test_a_lock_held_past_half_its_stale_age_launches_nothing(self):
        # A holder whose quota and subnet calls took long could otherwise pass the fence just
        # before another up breaks its lock as stale.
        r, launches, _ = self.up(od_in_use=boxes(3), FAKE_SLOW_SUBNETS="1", GPUBOX_ADMIT_STALE_S="4")
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [], r.stderr)

    def test_first_admission_initializes_the_ledger_without_bucket_listing(self):
        r, launches, _ = self.up(FAKE_MISSING_KEY_CODE="AccessDenied")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(len(launches), 1)
        self.assertTrue(any(" put-object " in call and "--key gpubox/admitted " in call
                            and "--if-none-match *" in call for call in self.calls))

    def test_contender_can_acquire_a_lock_released_before_read_without_bucket_listing(self):
        import tempfile
        with tempfile.TemporaryDirectory() as s3:
            folder = os.path.join(s3, "gpubox")
            os.makedirs(folder)
            with open(os.path.join(folder, "admission.lock"), "w") as lock:
                lock.write("123 previous-holder")
            r, launches, _ = self.up(s3=s3, FAKE_MISSING_KEY_CODE="AccessDenied", FAKE_RELEASE_BEFORE_READ="1")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(len(launches), 1)

    def test_an_unreadable_lock_or_ledger_launches_nothing(self):
        import tempfile
        # An unreadable existing ledger must keep both its contents and its reservation.
        for target in ("admission.lock", "admitted", None):
            with self.subTest(target=target), tempfile.TemporaryDirectory() as s3:
                os.makedirs(os.path.join(s3, "gpubox"))
                if target:
                    path = os.path.join(s3, "gpubox", target)
                    saved = f"{int(time.time())} " + ("someone" if target == "admission.lock" else "i-busy spot 96")
                    with open(path, "w") as f:
                        f.write(saved)
                r, launches, _ = self.up(od_in_use=boxes(3), s3=s3, FAKE_S3_READ_FAIL="1", GPUBOX_ADMIT_WAIT_S="4")
                self.assertNotEqual(r.returncode, 0, r.stderr)
                self.assertEqual(launches, [], r.stderr)
                if target:
                    with open(path) as f:
                        self.assertEqual(f.read(), saved)

    def test_every_admitted_launch_carries_the_admission_tag(self):
        # ejc3/aws denies the fleet's Terraform role a G RunInstances without it, so a launcher
        # that skips the reserve (an old checkout's gpubox.sh, 2026-11-07) is refused by EC2.
        r, launches, _ = self.up(od_in_use=boxes(3))
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        self.assertIn("{Key=fcvm-admission,Value=wall-reserve}", launches[0])

    def ami_launch(self, kind, **kw):
        return self.up(cmd=["bash", os.path.join(HERE, "..", "ami", "build-ami.sh"), "launch", kind], **kw)

    def test_an_ami_builder_goes_through_the_wall_reserve(self):
        # A host builder (96 vCPU) on demand at 192 of 384 in use would leave the wall 96 of
        # its 128: refused. A tile builder (4) fits, tagged, and its ledger entry says 4.
        import tempfile
        r, launches, _ = self.ami_launch("host", od_in_use=boxes(2))
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [], r.stderr)
        self.assertIn("g4dn.metal builder", r.stderr)
        s3 = tempfile.mkdtemp()
        r, launches, _ = self.ami_launch("tile", od_in_use=boxes(2), s3=s3)
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        self.assertIn("{Key=fcvm-admission,Value=wall-reserve}", launches[0])
        with open(os.path.join(s3, "gpubox", "admitted")) as f:
            self.assertEqual(f.read().split()[2:], ["on-demand", "4"])

    def test_a_launch_refuses_an_image_from_another_region(self):
        # 2026-11-07: a host bake from a us-east-1 image ran with build-ami.sh's us-west-2 default
        # and RunInstances said only "The image id '[ami-...]' does not exist". Every launcher
        # checks the image in its region first, names the region, and takes no admission lock.
        ami = "ami-" + "e" * 17
        cases = {
            "build-ami": dict(cmd=["bash", os.path.join(HERE, "..", "ami", "build-ami.sh"), "launch", "host"],
                              BASE_AMI=ami, REGION="us-west-2"),
            "measure-boot": dict(cmd=["bash", os.path.join(HERE, "..", "ami", "measure-boot.sh"), "host", ami],
                                 REGION="us-west-2"),
            "gpubox": dict(GPUBOX_AMI=ami, GPUBOX_REGION="us-west-2"),
        }
        for name, kw in cases.items():
            with self.subTest(launcher=name):
                r, launches, _ = self.up(FAKE_IMAGE_REGION="us-east-1", **kw)
                self.assertNotEqual(r.returncode, 0, r.stderr)
                self.assertEqual(launches, [], r.stderr)
                self.assertIn(f"{ami} is not an available image in us-west-2", r.stderr)
                self.assertFalse([c for c in r.calls if " s3api put-object " in f" {c} "], r.calls)
                # The same image in its own region launches.
                kw = {**kw, **{k: "us-east-1" for k in ("REGION", "GPUBOX_REGION") if k in kw}}
                r, launches, _ = self.up(FAKE_IMAGE_REGION="us-east-1", **kw)
                self.assertEqual(len(launches), 1, r.stderr)
                self.assertIn(f"--image-id {ami} ", launches[0])

    def test_a_builder_reboot_ends_on_a_new_boot_or_its_deadline(self):
        # 2026-11-07: every SSM command stayed Pending during a host builder's reboot and the
        # step never returned. A g4dn.metal's reboot also reads "impaired" for minutes while
        # its firmware runs; that is no reason to give up on it (bake from 7ecbe19b).
        cmd = ["bash", os.path.join(HERE, "..", "ami", "build-ami.sh"), "reboot", "i-builder"]
        fast = {"REBOOT_SETTLE": "0", "REBOOT_WAIT": "5", "FAKE_SSM": "1"}
        r, _, _ = self.up(cmd=cmd, **fast)
        self.assertEqual((r.returncode, r.stdout.strip()), (0, "rebooted"), r.stderr)
        r, _, _ = self.up(cmd=cmd, FAKE_SYSTEM_STATUS="impaired", **fast)
        self.assertEqual((r.returncode, r.stdout.strip()), (0, "rebooted"), r.stderr)
        self.assertIn("system status: impaired", r.stderr)
        start = time.time()
        r, _, _ = self.up(cmd=cmd, FAKE_SSM_STUCK="1", FAKE_SYSTEM_STATUS="impaired", **fast)
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertIn("no new boot on i-builder within 5 s of the reboot (system status: impaired)", r.stderr)
        r, _, _ = self.up(cmd=cmd, FAKE_SSM_STUCK="1", **fast)
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertIn("no new boot on i-builder within 5 s", r.stderr)
        self.assertLess(time.time() - start, 120)
        # A probe whose answer arrives after its budget does not count: a 3 s wait with
        # 2 s API calls gets the new boot id only after 4 s.
        r, _, _ = self.up(cmd=cmd, **{**fast, "REBOOT_WAIT": "3", "FAKE_SSM_SLOW": "2"})
        self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("no new boot on i-builder within 3 s", r.stderr)
        # Nothing in the loop outlives the wait: not a stalled status read, not the pause
        # between probes.
        start = time.time()
        r, _, _ = self.up(cmd=cmd, FAKE_SSM_STUCK="1", FAKE_STATUS_SLOW="20", **fast)
        self.assertIn("no new boot on i-builder within 5 s", r.stderr)
        self.assertLess(time.time() - start, 12)
        # A stalled status read takes at most 30 s of a longer wait, and the probe after it
        # still finds the new boot.
        r, _, _ = self.up(cmd=cmd, FAKE_STATUS_SLOW="40", **{**fast, "REBOOT_WAIT": "36"})
        self.assertEqual((r.returncode, r.stdout.strip()), (0, "rebooted"), r.stderr)

    def test_a_boot_measurement_goes_through_the_wall_reserve(self):
        # measure-boot.sh host launches a g4dn.metal on demand: at 192 of 384 it would leave
        # the wall 96 of its 128.
        r, launches, _ = self.up(od_in_use=boxes(2),
                                 cmd=["bash", os.path.join(HERE, "..", "ami", "measure-boot.sh"), "host", "ami-x"])
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertEqual(launches, [], r.stderr)
        self.assertIn("g4dn.metal to measure", r.stderr)

    def test_every_fleet_launcher_goes_through_g_admission(self):
        # Every script under fleet/ that calls run-instances sources g-admission.sh, checks
        # room_for and tags the launch: a launcher that does not is the 2026-11-07 outage.
        import glob, re
        fleet = os.path.join(HERE, "..")
        launchers = [f for f in glob.glob(os.path.join(fleet, "**", "*.sh"), recursive=True)
                     if re.search(r"^[^#]*\bec2 run-instances\b", open(f).read(), re.M)]
        self.assertEqual(sorted(os.path.basename(f) for f in launchers),
                         ["build-ami.sh", "gpubox.sh", "measure-boot.sh"])
        for f in launchers:
            src = open(f).read()
            with self.subTest(f=os.path.basename(f)):
                self.assertTrue(re.search(r'(?m)^\s*\. ".*/g-admission\.sh"$', src), "does not source g-admission.sh")
                self.assertIn("room_for ", src)
                self.assertIn("admit_held", src)
                self.assertIn("ledger_add ", src)
                self.assertIn("admit_abandon", src)
                self.assertIn("$ADMISSION_TAG]", src)

    def test_usage_counts_each_type_s_default_vcpus(self):
        # The quota charges a type's default vCPUs whatever the CPU options: one g4dn.metal and
        # two g5.16xlarge at 16 CPUs each hold 96 + 64 + 64 = 224, and 96 more + 128 is 448.
        # Counted from CpuOptions they were 128, and a box was admitted.
        r, launches, _ = self.up(spot_in_use=boxes(1),
                                 od_in_use=boxes(1) + boxes(2, type="g5.16xlarge", cpu="8\\t2"))
        self.assertEqual(launches, [], r.stderr)

    def test_vt_instances_count_against_the_g_quota(self):
        # VT shares the G quotas: two vt1.24xlarge hold 192 of 384 on demand.
        r, launches, _ = self.up(spot_in_use=boxes(1), od_in_use=boxes(2, type="vt1.24xlarge"))
        self.assertEqual(launches, [], r.stderr)

    def test_an_ami_builder_resolves_its_ami_before_taking_the_lock(self):
        # Every call that can stall runs before the lock: none between admit_held and the launch.
        r, launches, _ = self.ami_launch("tile")
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        at = lambda word: next(i for i, c in enumerate(self.calls) if word in c)
        self.assertLess(at("ssm get-parameter"), at("s3api put-object"))
        self.assertEqual(at("s3api head-object") + 1, at("ec2 run-instances"), self.calls)

    def test_a_launch_in_no_ledger_keeps_the_lock(self):
        # A launch that may exist and is in no ledger leaves the lock to go stale, so the next
        # launcher waits until describe-instances lists it; one that was terminated releases it.
        import tempfile
        cases = [("gpubox", dict(FAKE_RUN_FAIL="1"), True),
                 ("gpubox", dict(FAKE_LEDGER_WRITE_FAIL="1", FAKE_TERMINATE_FAIL="1"), True),
                 ("gpubox", dict(FAKE_LEDGER_WRITE_FAIL="1"), False),
                 ("builder", dict(FAKE_RUN_FAIL="1"), True),
                 ("builder", dict(FAKE_LEDGER_WRITE_FAIL="1", FAKE_TERMINATE_FAIL="1"), True)]
        for who, knobs, kept in cases:
            with self.subTest(who=who, knobs=knobs):
                s3 = tempfile.mkdtemp()
                if who == "gpubox":
                    r, _, _ = self.up(od_in_use=boxes(1), s3=s3, **knobs)
                else:
                    r, _, _ = self.ami_launch("tile", s3=s3, **knobs)
                self.assertNotEqual(r.returncode, 0, r.stderr)
                self.assertEqual(os.path.exists(os.path.join(s3, "gpubox", "admission.lock")), kept, r.stderr)

    def test_a_ledger_entry_counts_its_own_vcpus(self):
        # An admission a moment ago, not listed yet. 96 listed + 4 + this box's 96 + the wall's
        # 128 = 324 of 384: admitted. The same entry at 96 makes it 416: refused.
        import tempfile
        for vcpus, admitted in ((4, 1), (96, 0)):
            s3 = tempfile.mkdtemp()
            os.makedirs(os.path.join(s3, "gpubox"))
            with open(os.path.join(s3, "gpubox", "admitted"), "w") as f:
                f.write(f"{int(time.time())} i-other on-demand {vcpus}\n")
            r, launches, _ = self.up(spot_in_use=boxes(1), od_in_use=boxes(1), s3=s3)
            self.assertEqual(len(launches), admitted, (vcpus, r.stderr))
            for c in launches:
                self.assertNotIn("MarketType=spot", c)

    def gpubox(self, *args, **kw):
        return self.up(cmd=["bash", os.path.join(HERE, "gpubox.sh"), *args], **kw)

    def test_the_first_boot_gives_the_host_its_prefixs_first_address(self):
        # #2201: EC2 gave the box a delegated prefix and no address, so the host had no global
        # IPv6 address and two VM tests that need one failed only on a gpubox.
        import tempfile
        r, launches, _ = self.up(GPUBOX_REGION="us-west-2")
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        with open(r.log + ".userdata") as f:
            userdata = f.read()
        marker = "# gpubox host address"
        self.assertIn(marker, userdata)
        self.assertLess(userdata.index("gpubox-lease.timer"), userdata.index(marker),
                        "the lease is set up before anything that can fail")
        d = tempfile.mkdtemp()
        calls = os.path.join(d, "ip.calls")
        stubs = {
            # IMDS gives the prefix written out in full, as EC2 does.
            "curl": """case "$*" in
  *api/token*) echo token ;;
  *meta-data/mac) echo 0a:00:00:00:00:01 ;;
  *macs/0a:00:00:00:00:01/ipv6-prefix) echo 2001:db8:1:2:3:0:0:0/80 ;;
  *) exit 22 ;;
esac""",
            "ip": f"""echo "$*" >> {calls}
case "$*" in
  "-6 route show default") echo "default via fe80::1 dev ens5 proto ra metric 100 expires 1799sec pref medium" ;;
esac""",
        }
        for name, body in stubs.items():
            with open(os.path.join(d, name), "w") as f:
                f.write("#!/bin/bash\n" + body + "\n")
            os.chmod(os.path.join(d, name), 0o755)
        part = "#!/bin/bash\n" + userdata[userdata.index(marker):]
        out = subprocess.run(["bash", "-c", part], env=dict(os.environ, PATH=f"{d}:{os.environ['PATH']}"),
                             capture_output=True, text=True, timeout=60)
        self.assertEqual(out.returncode, 0, out.stderr)
        with open(calls) as f:
            self.assertIn("-6 addr replace 2001:db8:1:2:3::1/128 dev ens5 nodad", f.read().splitlines(), out.stderr)

    def test_a_box_in_us_west_2_never_consults_the_staging_reserve(self):
        # Both markets full by the staging region's reserve; us-west-2 has no wall to leave room for.
        r, launches, _ = self.up(spot_in_use=boxes(2), od_in_use=boxes(4), GPUBOX_REGION="us-west-2")
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        self.assertEqual(r.stdout.split(), ["i-fakebox", "us-west-2"])
        self.assertIn("{Key=fcvm-admission,Value=outside-staging}", launches[0])
        for call in r.calls:
            self.assertNotIn("service-quotas", call)
            self.assertNotIn("gpubox/admission.lock", call)
            self.assertNotIn("gpubox/admitted", call)

    def test_the_region_is_used_in_every_aws_call(self):
        for region in ("us-west-2", "us-east-1"):
            with self.subTest(region=region):
                r, launches, _ = self.up(od_in_use=boxes(3), GPUBOX_REGION=region)
                self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
                # STS is global, the asset bucket's S3 has its own region (us-east-2), and the release
                # record is one parameter in us-east-1.
                regional = [c for c in r.calls if not c.startswith("sts ") and " s3 " not in f" {c} " and " s3api " not in f" {c} "
                            and not c.startswith("--region us-east-1 ssm get-parameter --name /fcvm-fleet/ami-release")]
                self.assertTrue(any(" run-instances " in c for c in regional))
                for call in regional:
                    self.assertTrue(call.startswith(f"--region {region} "), call)
                self.assertTrue(any(f"Values=fcvm-fleet-{region}a" in c for c in r.calls), r.calls)

    def test_agents_default_to_us_west_2_and_its_g4dn_metal_zones(self):
        r, launches, _ = self.up(GPUBOX_REGION=None, GPUBOX_AZS=None, FAKE_OFFER_AZS="us-west-2a us-west-2c")
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        self.assertTrue(launches[0].startswith("--region us-west-2 "), launches[0])
        subnets = [c for c in r.calls if " describe-subnets " in c]
        self.assertEqual(len(subnets), 1, "spot in the first zone with g4dn.metal")
        self.assertIn("Values=fcvm-fleet-us-west-2a", subnets[0])

    def test_down_finds_a_box_in_either_region_and_nowhere_else(self):
        for home in ("us-west-2", "us-east-1"):
            with self.subTest(home=home):
                r, _, ends = self.gpubox("down", "i-fakebox", FAKE_BOX_REGION=home, GPUBOX_REGION=None)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual(len(ends), 1, r.calls)
                self.assertTrue(ends[0].startswith(f"--region {home} "), ends)
                r, _, ends = self.gpubox("down", "i-fakebox", home, FAKE_BOX_REGION=home, GPUBOX_REGION=None)
                self.assertEqual((r.returncode, len(ends)), (0, 1), r.stderr)
                other = "us-east-1" if home == "us-west-2" else "us-west-2"
                r, _, ends = self.gpubox("down", "i-fakebox", other, FAKE_BOX_REGION=home, GPUBOX_REGION=None)
                self.assertNotEqual(r.returncode, 0)
                self.assertEqual(ends, [])
        r, _, ends = self.gpubox("down", "i-fakebox", FAKE_BOX_REGION="us-east-2", GPUBOX_REGION=None)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(ends, [])

    def test_a_box_that_takes_no_command_yet_fails_the_call(self):
        # 2026-12-21: `copy` to a box that SSM did not reach yet never returned. send-command was
        # refused, and the status of a command with no id was read as Pending every 2 s for good.
        for args in (["copy", "/dev/null", "i-fakebox:/tmp/x"], ["run", "i-fakebox", "true"]):
            with self.subTest(args=args):
                r, _, _ = self.gpubox(*args)
                self.assertNotEqual(r.returncode, 0, r.stderr)
                self.assertIn("i-fakebox took no command", r.stderr)
                self.assertEqual([c for c in r.calls if " get-command-invocation " in c], [])
                removed = [c for c in r.calls if " s3 rm " in c]
                self.assertEqual(len(removed), 1 if args[0] == "copy" else 0, "the asset bucket keeps the upload")

    def test_list_shows_both_regions(self):
        for home in ("us-west-2", "us-east-1"):
            r, _, _ = self.gpubox("list", FAKE_BOX_REGION=home, GPUBOX_REGION=None)
            self.assertEqual(r.returncode, 0, r.stderr)
            rows = [line.split("\t") for line in r.stdout.splitlines()]
            self.assertEqual(rows, [["i-fakebox", home, "running", "some one", "2026-11-07T12:00:00Z", "spot",
                                     "2026-11-07T08:00:00+00:00"]], r.stdout)

    def test_launch_errors_go_to_a_file_mktemp_made(self):
        # A PID-named file in /tmp can be pre-created or a symlink planted there by another user.
        src = open(os.path.join(HERE, "gpubox.sh")).read()
        self.assertNotRegex(src, r"/tmp/[A-Za-z0-9._-]*\$\$")
        r, launches, _ = self.up(od_in_use=boxes(3))
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)

    def test_nightly_dogfood_pins_gpuboxes_to_us_west_2_and_downs_them_there(self):
        # A session that inherits GPUBOX_REGION=us-east-1 would take the staging quota.
        run = open(os.path.join(HERE, "..", "..", ".claude", "skills", "nightly-dogfood", "run.sh")).read()
        pin = run.find("export GPUBOX_REGION=us-west-2")
        self.assertGreater(pin, 0, "run.sh does not pin the gpubox region")
        self.assertLess(pin, run.index('-p "/nightly-dogfood"'), "the pin comes after the session starts")
        self.assertIn('bash fleet/tools/gpubox.sh down "$a" ${b:+"$b"}', run)

    def test_nightly_dogfood_downs_pboxes_under_the_owner_the_session_tagged_them_with(self):
        # pbox tags a box with the host plus the Claude session id unless PBOX_OWNER is set, and refuses
        # `down` from any other owner. run.sh's cleanup runs outside the session, so without one owner for
        # both it was refused on every box the session left (2026-11-28: slots 3 and 4).
        run = open(os.path.join(HERE, "..", "..", ".claude", "skills", "nightly-dogfood", "run.sh")).read()
        session = run.index('-p "/nightly-dogfood"')
        owner = run.find("export PBOX_OWNER=")
        self.assertGreater(owner, 0, "run.sh does not give the session and the cleanup one pbox owner")
        self.assertLess(owner, session, "the owner is set after the session starts")
        self.assertNotIn("unset PBOX_OWNER", run[session:])
        # The token names the night (the Pacific date directory) as well as the start time, which repeats nightly.
        line = run[owner:run.index("\n", owner)]
        self.assertIn('dirname "$out"', line, "the owner token is the same every night")

    def test_nightly_dogfood_session_waits_for_its_background_agents(self):
        # claude -p stops background agents 10 minutes after the last turn; the 2026-11-28 session ended its
        # turn with five agents running and they were stopped with their work uncommitted. The 6 h timeout
        # still bounds the session.
        run = open(os.path.join(HERE, "..", "..", ".claude", "skills", "nightly-dogfood", "run.sh")).read()
        wait = run.find("export CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS=0")
        self.assertGreater(wait, 0, "run.sh lets claude -p stop the session's background agents")
        self.assertLess(wait, run.index('-p "/nightly-dogfood"'))
        self.assertIn("timeout -k 5m 6h", run)

    def test_ami_launchers_in_us_west_2_never_consult_the_staging_reserve(self):
        # The image factory's and the boot measurements' G instances run in us-west-2 by default.
        for cmd, word in ((["bash", os.path.join(HERE, "..", "ami", "build-ami.sh"), "launch", "host"], "build"),
                          (["bash", os.path.join(HERE, "..", "ami", "measure-boot.sh"), "host", "ami-x"], "measure")):
            with self.subTest(launcher=word):
                r, launches, _ = self.up(od_in_use=boxes(4), spot_in_use=boxes(2), cmd=cmd, REGION=None, AZS=None,
                                         FAKE_OFFER_AZS="us-west-2a", FAKE_USAGE_FAIL="1")
                self.assertEqual(len(launches), 1, r.stderr)
                self.assertTrue(launches[0].startswith("--region us-west-2 "), launches[0])
                self.assertIn("{Key=fcvm-admission,Value=outside-staging}", launches[0])
                for call in r.calls:
                    self.assertNotIn("service-quotas", call)
                    self.assertNotIn("gpubox/admission.lock", call)
                    self.assertNotIn("gpubox/admitted", call)

    def test_up_launches_the_live_releases_image_in_its_region(self):
        record = json.dumps({"images": {"us-east-1": {"host": "ami-" + "1" * 17}, "us-west-2": {"host": "ami-" + "2" * 17}}})
        for region, want in (("us-west-2", "ami-" + "2" * 17), ("us-east-1", "ami-" + "1" * 17)):
            with self.subTest(region=region):
                r, launches, _ = self.up(od_in_use=boxes(3), GPUBOX_REGION=region, FAKE_RELEASE_RECORD=record)
                self.assertEqual(len(launches), 1, r.stderr)
                self.assertIn(f"--image-id {want} ", launches[0])
        # No record: the release itself, which names us-east-1 only. Never the newest image by name
        # or tag, which can be a candidate or a validated image whose publication failed.
        r, launches, _ = self.up(od_in_use=boxes(3), GPUBOX_REGION="us-east-1", FAKE_RELEASE_RECORD=None)
        self.assertEqual(len(launches), 1, r.stderr)
        self.assertIn("--image-id ami-00000000000000ea1 ", launches[0])
        for extra in ({"FAKE_RELEASE_RECORD": None}, {"FAKE_RELEASE_RECORD": record, "FAKE_IMAGE_STATE": "pending"}):
            with self.subTest(extra=sorted(extra)):
                r, launches, _ = self.up(od_in_use=boxes(3), GPUBOX_REGION="us-west-2", **extra)
                self.assertNotEqual(r.returncode, 0)
                self.assertEqual(launches, [], r.stderr)
                self.assertIn("names no available host image", r.stderr)
                self.assertFalse(any(" describe-images " in c and "--image-ids" not in c for c in r.calls), r.calls)

    def test_a_staging_drill_falls_back_to_its_ordinary_predecessor(self):
        safe, broken = "ami-" + "1" * 17, "ami-" + "2" * 17
        identities = [
            {"build_id": "reviewed-release-gate-drill:example"},
            {"build_id": "reviewed-no-agent-drill:example"},
            {"source_sha": "7457a0ff977a3471f4e8a2502b8248417576f737"},
            {"source_sha": "c3831f6c43313e36db9ef461df87d6620755c6b4"},
            {"source_sha": "415ea4bdcfee38f17f6222a2f2f1f1905ebeceff"},
            {"source_sha": "df10f45d90593abdb70b564f1fb44042ce2144fc"},
        ]
        for identity in identities:
            with self.subTest(identity=identity):
                previous = {"generation": 17, "host_amis": {"us-east-1": {"x86_64": safe}}}
                release = dict(identity, generation=18, host_amis={"us-east-1": {"x86_64": broken}}, previous=previous)
                r, launches, _ = self.up(FAKE_RELEASE_RECORD=None, FAKE_RELEASE=json.dumps(release))
                self.assertEqual(len(launches), 1, r.stderr)
                self.assertIn(f"--image-id {safe} ", launches[0])
                self.assertFalse(any(broken in call for call in r.calls), "never even consider the drill image")

    def test_a_drill_copy_record_does_not_offer_an_image_to_gpubox(self):
        safe, broken = "ami-" + "1" * 17, "ami-" + "2" * 17
        for identity in ({"build_id": "reviewed-release-gate-drill:example"},
                         {"source_sha": "c3831f6c43313e36db9ef461df87d6620755c6b4"},
                         {"source_sha": "415ea4bdcfee38f17f6222a2f2f1f1905ebeceff"},
                         {"source_sha": "df10f45d90593abdb70b564f1fb44042ce2144fc"}):
            with self.subTest(identity=identity):
                record = dict(identity, images={"us-west-2": {"host": broken}})
                release = {"host_amis": {"us-west-2": {"x86_64": safe}}}
                r, launches, _ = self.up(GPUBOX_REGION="us-west-2", FAKE_RELEASE_RECORD=json.dumps(record),
                                        FAKE_RELEASE=json.dumps(release))
                self.assertEqual(len(launches), 1, r.stderr)
                self.assertIn(f"--image-id {safe} ", launches[0])
                self.assertFalse(any(broken in call for call in r.calls))

    def test_normal_copy_remains_usable_during_a_staging_drill(self):
        safe, broken = "ami-" + "1" * 17, "ami-" + "2" * 17
        release = {"build_id": "reviewed-no-agent-drill:example", "generation": 18,
                   "host_amis": {"us-west-2": {"x86_64": broken}}}
        record = {"build_id": "factory:example", "images": {"us-west-2": {"host": safe}}}
        r, launches, _ = self.up(GPUBOX_REGION="us-west-2", FAKE_RELEASE_RECORD=json.dumps(record),
                                FAKE_RELEASE=json.dumps(release))
        self.assertEqual(len(launches), 1, r.stderr)
        self.assertIn(f"--image-id {safe} ", launches[0])

    def test_a_drill_with_no_older_ordinary_predecessor_cannot_launch(self):
        broken = "ami-" + "2" * 17
        previous = {"generation": 17, "build_id": "reviewed-release-gate-drill:example",
                    "host_amis": {"us-east-1": {"x86_64": broken}},
                    "previous": {"generation": 16, "host_amis": {"us-east-1": {"x86_64": "ami-" + "1" * 17}}}}
        for invalid in (None, previous, dict(previous, build_id="factory:example", generation=18)):
            with self.subTest(previous=invalid):
                release = {"build_id": "reviewed-no-agent-drill:example", "generation": 18,
                           "host_amis": {"us-east-1": {"x86_64": broken}}, "previous": invalid}
                r, launches, _ = self.up(FAKE_RELEASE_RECORD=None, FAKE_RELEASE=json.dumps(release))
                self.assertNotEqual(r.returncode, 0)
                self.assertEqual(launches, [], r.stderr)
                self.assertIn("names no available host image", r.stderr)
        release = {"build_id": "reviewed-no-agent-drill:example", "generation": "18",
                   "host_amis": {"us-east-1": {"x86_64": broken}},
                   "previous": {"generation": 17, "host_amis": {"us-east-1": {"x86_64": broken}}}}
        r, launches, _ = self.up(FAKE_RELEASE_RECORD=None, FAKE_RELEASE=json.dumps(release))
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(launches, [], r.stderr)

    def test_the_ledger_holds_four_field_lines_only(self):
        # A recent line of another shape (an admission whose vCPUs are unknown) refuses the launch;
        # an expired line is dropped whatever its shape, and the rewritten ledger is four-field.
        import tempfile
        now = int(time.time())
        for line, admitted in ((f"{now} i-other on-demand", 0), (f"{now} i-other on-demnad 96", 0),
                               (f"{now - 7200} i-other on-demand", 1)):
            with self.subTest(line=line):
                s3 = tempfile.mkdtemp()
                os.makedirs(os.path.join(s3, "gpubox"))
                with open(os.path.join(s3, "gpubox", "admitted"), "w") as f:
                    f.write(line + "\n")
                r, launches, _ = self.up(s3=s3)
                self.assertEqual(len(launches), admitted, r.stderr)
                with open(os.path.join(s3, "gpubox", "admitted")) as f:
                    rows = [l.split() for l in f.read().splitlines() if l.strip()]
                if admitted:
                    self.assertEqual([len(row) for row in rows], [4], rows)
                else:
                    self.assertIn("is not \"<time> <id> <spot|on-demand> <vCPUs>\"", r.stderr)

    def test_a_held_lock_is_broken_once_stale(self):
        import tempfile
        s3 = tempfile.mkdtemp()
        os.makedirs(os.path.join(s3, "gpubox"))
        with open(os.path.join(s3, "gpubox", "admission.lock"), "w") as f:
            f.write(f"{int(time.time()) - 400} gone\n")
        with open(os.path.join(s3, "gpubox", "admission.lock.etag"), "w") as f:
            f.write('"stale"\n')
        r, launches, _ = self.up(od_in_use=boxes(3), s3=s3)
        self.assertEqual((r.returncode, len(launches)), (0, 1), r.stderr)
        self.assertIn("breaking an admission lock", r.stderr)


if __name__ == "__main__":
    unittest.main()


FAKE_WAIT_AWS = r"""#!/bin/bash
# A stand-in for the AWS CLI for `gpubox.sh wait`: one running gpubox whose units are active.
# Every SSM command is saved in order as $FAKE_LOG.cmd.N; the Rust toolchain install (the command
# that mentions rustup) exits with FAKE_INSTALL_STATUS.
args=" $* "
case "$args" in
  *" sts get-caller-identity "*) echo 123456789012 ;;
  *" ec2 describe-instances "*"--instance-ids "*"Purpose"*) echo fcvm-fleet-gpubox ;;
  *" ec2 describe-instances "*) echo running ;;
  *" ssm describe-instance-information "*) echo Online ;;
  *" ssm send-command "*)
    n=$(( $(cat "$FAKE_LOG.n" 2>/dev/null || echo 0) + 1 )); echo $n > "$FAKE_LOG.n"
    sed -n 's/.*--parameters \(.*\) --timeout-seconds.*/\1/p' <<<"$*" | jq -r '.commands[0]' > "$FAKE_LOG.cmd.$n"
    echo $n ;;
  *" ssm get-command-invocation "*)
    id=$(sed -n 's/.*--command-id \([0-9]*\).*/\1/p' <<<"$args"); cmd=$(cat "$FAKE_LOG.cmd.$id")
    code=0; out=""
    case "$cmd" in
      *is-active*) out="active active" ;;
      *"wc -l"*) out=8 ;;
      *rustup*) code=${FAKE_INSTALL_STATUS:-0}; out="installing" ;;
    esac
    case "$args" in
      *"--query Status"*) [ "$code" = 0 ] && echo Success || echo Failed ;;
      *"--query ResponseCode"*) echo $code ;;
      *) jq -nc --arg o "$out" '{StandardOutputContent:$o, StandardErrorContent:""}' ;;
    esac ;;
  *) echo "fake aws: unexpected $*" >&2; exit 1 ;;
esac
"""


class GpuboxToolchain(unittest.TestCase):
    """A gpubox is ready only once the pinned Rust toolchain is installed (#1934): the host image has none."""

    def wait(self, **extra):
        import tempfile
        d = tempfile.mkdtemp()
        with open(os.path.join(d, "aws"), "w") as f:
            f.write(FAKE_WAIT_AWS)
        os.chmod(os.path.join(d, "aws"), 0o755)
        log = os.path.join(d, "calls")
        env = dict(os.environ, PATH=f"{d}:{os.environ['PATH']}", FAKE_LOG=log, GPUBOX_USE_ENV="1",
                   GPUBOX_REGIONS="us-west-2", **extra)
        r = subprocess.run(["bash", os.path.join(HERE, "gpubox.sh"), "wait", "i-0123456789abcdef0"],
                           env=env, capture_output=True, text=True, timeout=60)
        cmds = []
        k = 1
        while os.path.exists(f"{log}.cmd.{k}"):
            with open(f"{log}.cmd.{k}") as f:
                cmds.append(f.read())
            k += 1
        return r, cmds

    def test_wait_installs_the_pinned_toolchain_after_the_units_are_active(self):
        r, cmds = self.wait()
        self.assertEqual(r.returncode, 0, r.stderr)
        install = [i for i, c in enumerate(cmds) if "rustup" in c]
        self.assertEqual(len(install), 1, cmds)
        self.assertTrue(any("is-active" in c for c in cmds[:install[0]]), cmds)
        c = cmds[install[0]]
        self.assertIn("--default-toolchain none", c)
        self.assertIn("cd /home/ubuntu/fcvm", c)
        self.assertIn("rustup toolchain install", c)
        self.assertIn("test -x /home/ubuntu/.cargo/bin/cargo", c)
        self.assertRegex(r.stderr, r"ready after \d+ s: 8 GPUs on vfio-pci, store restored, Rust toolchain in \d+ s")

    def test_a_failed_toolchain_install_fails_wait(self):
        r, cmds = self.wait(FAKE_INSTALL_STATUS="7")
        self.assertNotEqual(r.returncode, 0, r.stderr)
        self.assertIn("installing the Rust toolchain failed", r.stderr)
        self.assertNotIn("ready after", r.stderr)


    def test_the_pinned_toolchain_is_installed_even_when_the_cargo_proxy_exists(self):
        # rustup creates ~/.cargo/bin/cargo before it downloads the pinned toolchain, so a retry
        # after a failed download finds the proxy and must still run the toolchain install.
        import re
        import tempfile
        src = open(os.path.join(HERE, "gpubox.sh")).read()
        script = re.search(r"^TOOLCHAIN_INSTALL='(.*?)'$", src, re.S | re.M).group(1)
        for have_cargo in (True, False):
            with self.subTest(have_cargo=have_cargo):
                log = os.path.join(tempfile.mkdtemp(), "sudo")
                prelude = ('sudo() { shift 3; if [ "$1" = test ]; then return %d; fi; echo "$*" >> "$LOG"; }\n'
                           % (0 if have_cargo else 1))
                r = subprocess.run(["bash", "-c", prelude + script], env=dict(os.environ, LOG=log),
                                   capture_output=True, text=True, timeout=30)
                self.assertEqual(r.returncode, 0, r.stderr)
                ran = open(log).read() if os.path.exists(log) else ""
                self.assertIn("rustup toolchain install", ran)
                self.assertEqual("sh.rustup.rs" in ran, not have_cargo, ran)


class PathrunLighting(unittest.TestCase):
    def test_a_late_pass_posts_the_latest_time_of_day_not_the_next(self):
        # The director's time of day moves every second while the camera flies; pathrun
        # polls every 2 s, so a pass must catch up to the value due now, not the one after
        # the last it posted, or the lighting falls behind the camera for the whole run.
        tods = [(0.0, 0.71), (11.0, 0.7106), (12.0, 0.7112), (13.0, 0.7118), (30.0, 0.735)]
        v, i = pathrun.due(tods, 1, 13.5)
        self.assertEqual((v, i), (0.7118, 4))
        self.assertEqual(pathrun.due(tods, i, 14.0), (None, 4))


def broadcast_late():
    spec = importlib.util.spec_from_file_location("broadcast_late", os.path.join(HERE, "broadcast-late.py"))
    tool = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(tool)
    return tool


class BroadcastLate(unittest.TestCase):
    def test_every_tile_can_be_told_to_stop(self):
        delays, _ = broadcast_late().parse_case("all=70,all=stop@3", 3)
        self.assertEqual(delays, [(70.0, 0.0, 3.0)] * 3)

    def test_a_kept_tile_is_cut_again_for_other_settings(self):
        tool, cuts = broadcast_late(), []

        def ffmpeg(argv, **_):
            cuts.append(argv)
            with open(argv[-1], "wb") as f:
                f.write(b"\0\0\0\1\x09\x10frame")

        tool.subprocess = types.SimpleNamespace(run=ffmpeg)
        with tempfile.TemporaryDirectory() as d:
            reel = os.path.join(d, "reel")
            with open(reel, "wb") as f:
                f.write(b"reel")
            a = types.SimpleNamespace(reel=reel, rows=1, cols=2, tile_kbps=3000)
            for kbps, total in [(3000, 2), (3000, 2), (1000, 4)]:
                a.tile_kbps = kbps
                tool.cut_tiles(a, Path(d))
                self.assertEqual(len(cuts), total)
            with open(reel, "ab") as f:
                f.write(b" recorded again")
            tool.cut_tiles(a, Path(d))
            self.assertEqual(len(cuts), 6)

    def test_percentiles_are_named_as_the_worst_window_and_null_without_frames(self):
        tool = broadcast_late()
        names = ("tile_lateness_ms", "decode_ms", "wait_ms", "encode_ms", "out_lateness_ms")

        def window(p50):
            return {name: {"p50": p50, "p95": p50, "max": p50} for name in names}

        self.assertEqual(tool.worst_window([window(3.0), window(9.0), window(None)])["decode_ms"]["p50"], 9)
        self.assertIsNone(tool.worst_window([window(None)])["decode_ms"]["p50"])

    def test_fewer_than_two_frames_is_reported_as_no_output(self):
        tool = broadcast_late()
        viewer = object.__new__(tool.Viewer)
        for got in ([], [(5, 100.0)]):
            viewer.got = got
            self.assertEqual(viewer.summary(0.0),
                             {"frames": len(got), "skipped": None, "repeated": None, "longest_ms": None})

    def test_a_failed_layout_post_is_counted(self):
        tool = broadcast_late()
        port = server(lambda c: (c.recv(1 << 16), c.sendall(b"HTTP/1.1 500 No\r\nContent-Length: 0\r\n\r\n")))
        tally = {"posted": 0, "failed": 0}
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            asyncio.run(tool.post_retile(port, {"generation": 1}, tally))
        self.assertEqual(tally, {"posted": 1, "failed": 1})
        self.assertIn("posting the layout failed", err.getvalue())

    def test_it_runs_the_aggregator_with_the_broadcasts_arguments(self):
        tool = broadcast_late()
        with open(os.path.join(HERE, "..", "..", "src", "fleet", "coord", "broadcast.rs")) as f:
            source = f.read()
        late = re.search(r'^const LATE_MS: &str = "(\d+)";$', source, re.M).group(1)
        body = re.search(r"^pub const DEFAULT_ARGS_FULL_HD: &\[&str\] = &\[\n(.*?)^\];$", source, re.M | re.S).group(1)
        items = [line.strip().rstrip(",") for line in body.splitlines()]
        self.assertEqual(tool.BROADCAST_ARGS, [late if i == "LATE_MS" else json.loads(i) for i in items])
