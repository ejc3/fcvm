#!/usr/bin/env python3
"""Build one private host/tile pair, or one renders host image, through the fixed Fleet AMI broker.

The CodeBuild project supplies configuration. This program has no EC2 mutation
client, cannot choose a profile/network/type, and never promotes a template.

Each track is a build of its own (FLEET_AMI_TRACK, `pair` when unset): its own broker
journal, slots, lease and manifest. The pair is the GPU host and the EC2 tile, which must
render the same image. `renders` is pages mode's CPU host (fleet/ami/renders, arm64), which
shares no renderer, slot or manifest field with the pair, so a failure of either track
publishes nothing of the other and holds nothing of it.
"""
import concurrent.futures
import contextlib
import base64
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import ssl
import subprocess
import threading
import time
from types import SimpleNamespace


SLOTS = ("host-build", "tile-build", "host-verify", "tile-verify")
RENDERS_SLOTS = ("renders-build", "renders-verify")
TRACKS = {"pair": SLOTS, "renders": RENDERS_SLOTS}
# Proofs the renders validator runs on its cold boot only (pipeline_guest.py RENDERS_PROOFS): the
# agent check with every case, the agent unit's own words under its running case, and the Starts
# role's unit's own words. The frame server's viewer acceptance joins them here once it exists.
RENDERS_COLD_PROOFS = ("renders-agent", "renders-unit", "starts-unit")
ROOT = Path(__file__).resolve().parents[2]
REMOTE = "/opt/fcvm-image-source"
GUEST = REMOTE + "/fleet/ami/pipeline_guest.py"
GUEST_PYTHON = "/opt/fcvm-image-sdk/bin/python"
# The steps outside a build script's phases that a failure is named by, with the phases: the factory's
# report takes these words and no others (ejc3/aws fcvm-fleet-ami-pipeline/dispatch.py EXECUTOR_STEPS).
GUEST_STEPS = {"export-renderer": "export-renderer", "seal": "seal", "verify": "verify", "verify-renders": "verify"}
# The executor's own stages, timed and reported under these fixed names and no others: one
# `factoryStage` row in the build's log as each ends, and the list in the manifest. A slot's stages,
# then the build's own under FACTORY: the source upload, the TLS canaries, cleanup and the manifest.
FACTORY = "factory"
STAGES = frozenset({
    "launch", "install", "security-update", "reboot", "renders-store-reset", "stop-start", "prep", "build", "image",
    "trace", "bake", "archive", "export-renderer", "stage-renderer", "wait-renderer", "export-store", "stage-store",
    "tile-tls", "tile-ready", "renderer", "renders-record", "seal", "stop", "create-image", "verify", "verify-renders",
    "await-ready", "source", "tls", "cleanup", "manifest"})
# The guest actions timed as stages of their own; `boot` and the archive's exports are parts of others.
GUEST_STAGES = {"export-renderer", "export-store", "tile-tls", "tile-ready", "renderer", "renders-record", "seal",
                "verify", "verify-renders"}
# Why a renders builder reboots after all (the `rendersBoot` row): pipeline_guest.py BOOT_REASONS,
# then the executor's own. Any other word is printed as `unlisted`.
RENDERS_BOOT_REASONS = frozenset({"not-fcvm-kernel", "recorded-kernel", "grub-default", "grub-entry", "grubenv",
                                  "grub-written", "unreadable", "query-failed", "boot-changed", "boot-set-changed",
                                  "store-reset-failed"})
BOOT_ID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
SHA256 = re.compile(r"[0-9a-f]{64}")
# The publisher refuses a larger manifest (ejc3/aws fcvm-fleet-ami-pipeline/publish.py); the stages
# are left out of one they would push past it, and stay in the log rows.
MANIFEST_LIMIT = 32768
# The largest phase log and step times file the builder archives (pipeline_guest.py DIAGNOSTIC_LIMIT,
# STEPS_LIMIT).
LOG_LIMIT = 1024**3
STEPS_LIMIT = 64 * 1024
# How long archiving one phase's log or step times may take. A hung archive gives up after this, so it
# cannot spend the build's own time; a successful phase with less time than this left archives nothing.
ARCHIVE_SECONDS = 300


def viewer_summary(failures):
    """The validator's failing viewer checks as one line: each check's mode, tile, family, step
    and error, which the validator has already reduced to plain short strings."""
    if not isinstance(failures, list) or not failures:
        return "no failing check reported"
    keys = ("mode", "tile", "family", "step", "error")
    parts = []
    for item in failures[:40]:
        if isinstance(item, dict):
            parts.append(" ".join(str(item[k]) for k in keys if isinstance(item.get(k), str)))
    return "; ".join(parts)[:4000]


def require(value, message):
    if not value:
        raise RuntimeError(message)


def failures_summary(items):
    """A renders validator's failing checks as one line (they are short plain strings already)."""
    if not isinstance(items, list) or not items:
        return "no failing check reported"
    return "; ".join(str(item) for item in items[:40])[:4000]


def renders_conf(root):
    """The renders recipe's renders.conf, read by its own parser (renders/host-check.py)."""
    import importlib.util
    spec = importlib.util.spec_from_file_location("renders_host_check", Path(root) / "fleet/ami/renders/host-check.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module, module.read_conf((Path(root) / "fleet/ami/renders/renders.conf").read_text())


# The CodeBuild lease and the broker's deadline (ejc3/aws DEADLINE_SECONDS and
# fcvm_ami_build_minutes carry the same number). Measured 2026-11-08 and 09: the host builder
# launch to its CreateImage took 2 h 58 min to 3 h 14 min on three builds (the Windows image
# and the bridge are in it), and the host image then has to become available before the
# validators start; at 240 minutes no build ever launched a tile builder. 360 leaves the tile
# build (beside the host build), both images' three-boot validation and cleanup about 90
# minutes over the host side's longest measured run plus its image creation.
LEASE_MINUTES = 360

# botocore's classes for a request that did not complete: ConnectionError (its connection and
# endpoint errors), HTTPClientError (timeouts, a closed connection), IncompleteReadError (a body cut
# short under urllib3 1.x) and CredentialRetrievalError (a refresh of the role credentials
# that failed). Matched by name along the class chain so that botocore is not imported
# (the tests run without it); OSError covers the sockets. NoCredentialsError is configuration,
# not transport, and is not asked again.
TRANSPORT_ERROR_NAMES = frozenset({"ConnectionError", "HTTPClientError", "IncompleteReadError",
                                   "CredentialRetrievalError"})


def is_botocore_transport_error(error):
    return any(cls.__name__ in TRANSPORT_ERROR_NAMES and cls.__module__.startswith("botocore")
               for cls in type(error).__mro__)


def is_transport_error(error):
    return isinstance(error, OSError) or is_botocore_transport_error(error)


class StoreResetRefused(Exception):
    """A renders builder's store reset answered with anything but a reset; the reboot resets it."""


class BuilderCommandFailed(RuntimeError):
    """An assigned builder returned a terminal command failure."""


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


def input_digest(root, commit):
    """Hash the complete immutable tracked tree used by the image build."""
    actual = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=root, text=True).strip()
    require(re.fullmatch(r"[0-9a-f]{40}", commit) and actual == commit,
            "checkout does not match the broker's source revision")
    dirty = subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=normal"], cwd=root)
    require(not dirty, "image publication requires an unchanged checkout")
    records = subprocess.check_output(["git", "ls-tree", "-rz", commit, "--"], cwd=root)
    require(records, "image source inputs are absent")
    digest = hashlib.sha256(b"fcvm-fleet-ami-source-v1\0" + records).hexdigest()
    archive = subprocess.check_output(["git", "archive", "--format=tar", commit], cwd=root)
    return digest, archive


class Worker:
    """The broker issues prefix-scoped sessions; CodeBuild cannot assume a role."""
    def __init__(self, call, region, build_id, clock=time.time):
        self.call, self.region, self.clock = call, region, clock
        self.prefix = "runs/" + hashlib.sha256(build_id.encode()).hexdigest() + "/"
        self.lock = threading.Lock()
        self.expires = 0
        self.session = None

    def invalidate(self):
        with self.lock:
            self.expires = 0

    def client(self, name, region=None):
        import boto3
        from botocore.config import Config
        with self.lock:
            if self.clock() + 300 >= self.expires:
                result = self.call("credentials")
                require(result.get("asset_prefix") == self.prefix, "worker credentials name another build")
                creds = result["credentials"]
                self.expires = creds["Expiration"]
                require(self.clock() + 300 < self.expires <= self.clock() + 3600,
                        "worker credential lifetime is invalid")
                self.session = boto3.Session(aws_access_key_id=creds["AccessKeyId"],
                    aws_secret_access_key=creds["SecretAccessKey"],
                    aws_session_token=creds["SessionToken"], region_name=self.region)
            client_options, config_options = {}, {}
            if name == "s3":
                client_options["endpoint_url"] = f"https://s3.{region or self.region}.amazonaws.com"
                config_options = {"signature_version": "s3v4", "s3": {"addressing_style": "virtual"}}
            return self.session.client(name, region_name=region or self.region, config=Config(retries={"total_max_attempts": 1},
                connect_timeout=10, read_timeout=60, **config_options), **client_options)


class Pipeline:
    def __init__(self, broker, worker, config, root=ROOT, clock=time.time, sleep=time.sleep):
        self.broker, self.worker, self.config, self.root = broker, worker, config, Path(root)
        self.clock, self.sleep = clock, sleep
        # Durations are measured on a monotonic clock; a test's injected clock stands for both.
        self.monotonic = time.monotonic if clock is time.time else clock
        self.build_id = config["build_id"]
        self.track = config.get("track", "pair")
        require(self.track in TRACKS, "unknown image track")
        self.slots = TRACKS[self.track]
        self.prefix = "runs/" + hashlib.sha256(self.build_id.encode()).hexdigest() + "/"
        self.deadline = 0
        self.instances = {}
        self.archive = None
        self.input_sha = None
        self.source_tree_sha = None
        self.builder_prefixes = {}
        self.store = None
        self.tls = None
        # The fixed broker has reserved concurrency one. Serialize both parallel
        # validators through the complete invocation, including its response body.
        self.call_lock = threading.Lock()
        self.cancelled = threading.Event()
        self.steps = {}         # each slot's current step
        self.stages = []        # [slot, stage, start, seconds] of every stage that ended, in order
        self.failed_stages = []  # the same, of the stages a failure ended, reported once run() ends
        self.held_records = []   # a failed phase's archive receipts, printed after its stage rows
        self.stage_lock = threading.Lock()
        self.output_lock = threading.Lock()   # one writer for every JSON record the executor prints
        self.report_lock = threading.Lock()
        self.reported = False   # one failure is reported: the first, which the others follow from

    def emit(self, record):
        """Print one JSON record whole. Every record the executor writes goes through here, so
        records from the two parallel sides never interleave on a line."""
        with self.output_lock:
            print(json.dumps(record), flush=True)

    def report_failure(self, slot):
        """Name the step a slot failed at, in fixed words, for the factory's failure report. The log
        text stays private; the failing phase's own line is in its archived log. The other side is
        stopped before the line is printed, since it may be about to launch, and after this failure
        is known to be the first, since the stop makes it fail too."""
        with self.report_lock:
            first, self.reported = not self.reported, True
        self.cancelled.set()
        if first:
            self.emit({"factoryStepFailed": {"slot": slot, "step": self.steps.get(slot, "launch")}})

    @contextlib.contextmanager
    def timed(self, slot, stage, *, defer=False):
        """Time one stage of a slot, or of the build (FACTORY). Only the fixed names, the start (unix
        seconds) and whole seconds leave, as a `factoryStage` row. A stage that ends is reported at once;
        one a failure ended is reported when run() ends, so that nothing is printed between a failure
        and the cancellation of the other side (report_failure). `defer` holds a stage's row the same
        way, for a stage that runs between a failure and that cancellation. The block may set
        `.ok = False` on what it yields, for a stage that failed without raising: it is reported
        as failed, and is not one of the manifest's stages."""
        require(stage in STAGES and (slot == FACTORY or slot in self.slots), "unknown factory stage")
        start, began = self.clock(), self.monotonic()
        outcome = SimpleNamespace(ok=True)
        try:
            yield outcome
        except BaseException:
            row = [slot, stage, int(start), int(round(self.monotonic() - began))]
            with self.stage_lock:
                self.failed_stages.append(row + [False])
            raise
        row = [slot, stage, int(start), int(round(self.monotonic() - began))]
        with self.stage_lock:
            if outcome.ok:
                self.stages.append(row)
            if outcome.ok and not defer:
                self.print_stage(row, True)
            else:
                self.failed_stages.append(row + [outcome.ok])

    def print_stage(self, row, ok):
        self.emit({"factoryStage": {"slot": row[0], "stage": row[1], "start": row[2], "seconds": row[3], "ok": ok}})

    def print_failed_stages(self):
        with self.stage_lock:
            rows, self.failed_stages = self.failed_stages, []
            for row in rows:
                self.print_stage(row[:4], row[4])
            held, self.held_records = self.held_records, []
            for record in held:
                self.emit(record)

    def remaining(self, *, cleanup=False):
        require(cleanup or not self.cancelled.is_set(), "a parallel build or validation failed")
        seconds = int(self.deadline - self.clock())
        require(seconds > 0, "the image build reached its fixed deadline")
        return seconds

    @contextlib.contextmanager
    def call_turn(self, until):
        """The broker's one invocation at a time. A poll of a command waits for its turn no longer
        than the command's own deadline."""
        if until is None:
            with self.call_lock:
                yield
            return
        if not self.call_lock.acquire(timeout=max(0, until - self.clock())):
            raise TimeoutError("the builder command did not finish within its own limit")
        try:
            yield
        finally:
            self.call_lock.release()

    def call(self, action, slot=None, command_id=None, until=None):
        require(action in {"launch", "status", "reboot", "stop", "start", "seal", "cleanup", "credentials", "command_status"},
                "unsupported broker action")
        require(slot is None or slot in self.slots, "unsupported broker slot")
        request = {"action": action, "build_id": self.build_id, "capability": self.config["capability"]}
        if slot:
            request["slot"] = slot
        if command_id:
            require(action == "command_status" and slot and re.fullmatch(r"[0-9a-f-]{36}", command_id),
                    "invalid broker command receipt")
            request["command_id"] = command_id
        # The 60 s retry window starts at the first failure, not at the first send: a read
        # that times out after the client's 60 s read_timeout is still asked again. With an
        # attempt bounded by that read_timeout, a call holds call_lock for at most about 180 s
        # (the first attempt, the window, and an attempt started at its end).
        # The window also ends at the build deadline and at `until`, the deadline of the command a
        # poll belongs to, and is checked again after the backoff, before the next request. A
        # slot's own retries stop once the build is cancelled; the cleanup's reads (no slot) go on.
        retry_until = failure = None
        with self.call_turn(until):
            while True:
                require(action == "cleanup" or (action == "status" and not slot) or not self.cancelled.is_set(),
                        "a parallel build or validation failed")
                if until is not None and self.clock() >= until:
                    raise failure or TimeoutError("the builder command did not finish within its own limit")
                if failure is not None and self.clock() >= retry_until:
                    raise failure
                try:
                    reply = self.broker.invoke(FunctionName=self.config["broker_arn"],
                        InvocationType="RequestResponse", Payload=canonical(request))
                    require(not reply.get("FunctionError"), "image broker rejected the request")
                    body = reply["Payload"].read(131073)
                    require(len(body) <= 131072, "image broker response is too large")
                    # botocore checks the body against its Content-Length only on a read that
                    # returns nothing; this one raises IncompleteReadError for a body cut short.
                    require(not reply["Payload"].read(1), "image broker response is too large")
                    value = json.loads(body)
                    require(isinstance(value, dict) and not value.get("error") and value.get("status") != "refused",
                            "image broker request failed")
                    return value
                except Exception as error:
                    # botocore's connection errors carry response=None.
                    code = (getattr(error, "response", None) or {}).get("Error", {}).get("Code")
                    # Lambda rejected a throttled invocation before execution. A status read
                    # changes nothing, so a lost connection is asked again; any other action
                    # may have run, and network ambiguity never replays it. An answer (a
                    # FunctionError, a refusal, an AWS error code, a body that does not parse)
                    # is never asked again.
                    lost = (action in {"status", "command_status"} and code is None
                            and is_transport_error(error))
                    if retry_until is None:
                        retry_until = self.clock() + 60
                        for limit in (self.deadline, until):
                            if limit:
                                retry_until = min(retry_until, limit)
                    if (not (code == "TooManyRequestsException" or lost) or self.clock() >= retry_until
                            or (slot and self.cancelled.is_set())):
                        raise
                    failure = error
                    self.sleep(min(0.5, retry_until - self.clock()))

    def wait(self, predicate, *, cleanup=False, until=None):
        while True:
            self.remaining(cleanup=cleanup)
            value = predicate()
            if value:
                return value
            left = self.remaining(cleanup=cleanup)
            if until is not None:
                left = min(left, int(until - self.clock()))
                if left <= 0:
                    raise TimeoutError("the builder command did not finish within its own limit")
            self.sleep(min(10, left))

    def shell(self, slot, command, *, json_result=False, limit=None):
        """Submit once. An uncertain send never replays a phase or launches a replacement. With a limit, the
        command runs and is waited for at most that many seconds, not the rest of the build's time."""
        require(slot in self.instances, "the broker has not assigned this slot")
        seconds = min(9000, self.remaining(), limit or 9000)
        until = self.clock() + seconds if limit else None
        ssm = self.worker.client("ssm")
        result = ssm.send_command(InstanceIds=[self.instances[slot]],
            DocumentName=self.config["document"], TimeoutSeconds=min(600, seconds),
            Parameters={"commands": ["set -eu\numask 077\n" + command],
                        "executionTimeout": [str(seconds)]})
        command_id = result["Command"]["CommandId"]

        def complete():
            invocation = self.call("command_status", slot, command_id, until=until)
            if invocation["status"] in {"Pending", "InProgress", "Delayed", "Cancelling"}:
                return None
            if invocation.get("response_code") == -1:
                raise TimeoutError("the isolated builder command delivery is uncertain")
            if invocation["status"] != "Success" or invocation.get("response_code") != 0:
                raise BuilderCommandFailed("the isolated builder command failed")
            output = invocation.get("standard_output", "")
            require(len(output.encode()) <= 24000, "builder receipt is too large")
            return {"output": output}

        output = self.wait(complete, until=until)["output"]
        return json.loads(output) if json_result else None

    def guest(self, slot, action, *arguments, limit=None, check=None):
        """Run a guest action. `check` judges the result inside the action's timed stage, so a stage
        whose verdict is a failure is reported as one."""
        if action in GUEST_STEPS:
            self.steps[slot] = GUEST_STEPS[action]
        command = shlex.join([GUEST_PYTHON, GUEST, action, *arguments])
        if action not in GUEST_STAGES:
            return self.shell(slot, command, json_result=True, limit=limit)
        with self.timed(slot, action):
            result = self.shell(slot, command, json_result=True, limit=limit)
            if check:
                check(result)
            return result

    def install(self, slot):
        self.steps[slot] = "install"
        with self.timed(slot, "install"):
            self.install_source(slot)

    def install_source(self, slot):
        key = self.prefix + "source.tar"
        url = self.worker.client("s3", self.config["asset_region"]).generate_presigned_url("get_object",
            Params={"Bucket": self.config["bucket"], "Key": key}, ExpiresIn=min(3600, self.remaining()))
        digest = hashlib.sha256(self.archive).hexdigest()
        command = "\n".join([
            "test ! -L " + REMOTE,
            "t=$(mktemp /var/tmp/fleet-image-source.XXXXXX)",
            "trap 'rm -f \"$t\"' EXIT",
            "curl --fail --silent --show-error --proto '=https' --tlsv1.2 --max-time 300 " + shlex.quote(url) + ' -o "$t"',
            "printf '%s  %s\\n' " + shlex.quote(digest) + ' "$t" | sha256sum -c - >/dev/null',
            "if [ -e " + REMOTE + " ]; then",
            "  test -d " + REMOTE,
            '  test "$(stat -c %u ' + REMOTE + ')" = 0',
            "  rm -rf -- " + REMOTE,
            "fi",
            "install -d -m 0755 " + REMOTE,
            'tar -xf "$t" --no-same-owner -C ' + REMOTE,
        ])
        self.shell(slot, command)
        self.shell(slot, "\n".join([
            "cloud-init status --wait > /var/log/fleet-image-cloud-init.log 2>&1",
            "export DEBIAN_FRONTEND=noninteractive",
            "if ! python3 -c 'import ensurepip, venv' >/dev/null 2>&1; then",
            "  apt-get -o DPkg::Lock::Timeout=120 update > /var/log/fleet-image-sdk.log 2>&1",
            "  apt-get -o DPkg::Lock::Timeout=120 -y install python3-venv >> /var/log/fleet-image-sdk.log 2>&1",
            "fi",
            "test ! -L /opt/fcvm-image-sdk",
            "python3 -m venv /opt/fcvm-image-sdk >> /var/log/fleet-image-sdk.log 2>&1",
            GUEST_PYTHON + " -m pip --isolated install --no-input --only-binary=:all: --require-hashes -r "
                + REMOTE + "/fleet/ami/requirements-pipeline.txt >> /var/log/fleet-image-sdk.log 2>&1",
        ]))
        if not slot.endswith("-build"):
            return
        kind = slot.split("-")[0]
        # The renders host fetches no certificate at build: only the pair's builders get one.
        env = {"FCVM_COMMIT": self.config["source_commit"]} if kind == "renders" else {
            "FCVM_COMMIT": self.config["source_commit"],
            "FLEET_TLS_SECRET": self.config["tls_build_arn"],
            "FLEET_SECRET_REGION": self.config["secret_region"],
        }
        env.update({
            "STORE_S3_REGION": self.config["final_store_region"], "STORE_S3_BUCKET": self.config["final_store_bucket"],
            "STORE_S3_PREFIX": self.store_prefix(kind),
        })
        lines = "\n".join("export " + name + "=" + shlex.quote(value) for name, value in env.items()) + "\n"
        self.shell(slot, "install -d -m 0700 /var/lib/fleet-ami\ncat > /var/lib/fleet-ami/env <<'FLEET_BUILD_ENV'\n"
            + lines + "FLEET_BUILD_ENV\n")

    def launch(self, slot):
        self.steps[slot] = "launch"
        with self.timed(slot, "launch"):
            self.launch_instance(slot)
        self.install(slot)

    def launch_instance(self, slot):
        value = self.call("launch", slot)
        instance = value.get("instance_id", "")
        require(re.fullmatch(r"i-[0-9a-f]{17}", instance), "broker returned an invalid instance")
        require(value.get("slot") == slot and value.get("deadline_unix") == self.deadline,
                "broker returned a different slot or deadline")
        require(instance not in self.instances.values(), "broker reused an instance between slots")
        self.instances[slot] = instance
        prefix = value.get("asset_prefix", "")
        require(re.fullmatch(r"builders/arn:aws:ec2:[a-z0-9-]+:\d{12}:instance/" + instance + "/", prefix),
                "broker returned an invalid builder prefix")
        self.builder_prefixes[slot] = prefix
        self.worker.invalidate()
        self.wait(lambda: self.call("status", slot).get("state") == "running")
        self.wait(lambda: self.online(slot))

    def online(self, slot):
        values = self.worker.client("ssm").describe_instance_information(
            Filters=[{"Key": "InstanceIds", "Values": [self.instances[slot]]}])["InstanceInformationList"]
        return len(values) == 1 and values[0].get("PingStatus") == "Online"

    def phase(self, slot, kind, phase):
        self.steps[slot] = phase
        path = f"{REMOTE}/fleet/ami/{kind}/build.sh"
        # Raw logs stay private: the whole log, and the step times, go to the builder's private prefix
        # after every phase whose end is known. A builder from a base image keeps that image's step
        # file, which must not stand for this phase's should the phase end before writing its own.
        try:
            # One redirect over both: the log is emptied before anything runs, so a failed removal is this
            # phase's evidence too, and the previous phase's log can never be archived under this phase.
            with self.timed(slot, phase):
                self.shell(slot, "{ rm -f " + shlex.quote(f"/var/lib/fleet-ami/{phase}.steps") + "\n"
                           + "bash " + shlex.join([path, phase]) + "; } > /var/log/fleet-image-phase.log 2>&1")
        except BuilderCommandFailed:
            # The caller stops the other side after this; the timing row waits for that.
            with self.timed(slot, "archive", defer=True) as outcome:
                outcome.ok = self.archive_phase(slot, kind, phase, failed=True)
            raise
        with self.timed(slot, "archive") as outcome:
            outcome.ok = self.archive_phase(slot, kind, phase, failed=False)

    def archive_phase(self, slot, kind, phase, *, failed):
        """Archive the phase's log and step times; print only their receipts. Observability only: a
        failed archive is printed as such and never raised, so it neither fails a build nor replaces
        a failed phase's own error. A failed phase's log receipt is `phaseDiagnostics`, the line the
        factory's failure report reads (ejc3/aws dispatch.py); a successful one's is `phaseLog`.
        Returns whether both exports were archived."""
        archived = True
        for action, row, limit in (("export-diagnostics", "phaseDiagnostics" if failed else "phaseLog", LOG_LIMIT),
                                   ("export-steps", "phaseSteps", STEPS_LIMIT)):
            try:
                # A successful phase leaves the rest of the build its time: no archive without room for it.
                require(failed or self.remaining() > ARCHIVE_SECONDS, "no time left to archive the phase")
                receipt = self.guest(slot, action, self.config["bucket"], self.builder_prefixes[slot],
                                     self.config["asset_region"], kind, phase, limit=ARCHIVE_SECONDS)
                require(re.fullmatch(r"[0-9a-f]{64}", receipt.get("sha256", ""))
                        and type(receipt.get("size")) is int and 0 < receipt["size"] <= limit
                        and isinstance(receipt.get("version_id"), str) and 0 < len(receipt["version_id"]) <= 1024
                        and receipt["version_id"] != "null", "invalid private diagnostics receipt")
                record = {row: {"kind": kind, "phase": phase,
                    **{key: receipt[key] for key in ("sha256", "size", "version_id")}}}
            except Exception:
                archived = False
                record = {row: {"kind": kind, "phase": phase, "archived": False}}
            if failed:
                # Printed once run() ends, after the failure has stopped the other side.
                with self.stage_lock:
                    self.held_records.append(record)
            else:
                self.emit(record)
        return archived

    def security_update(self, slot, *, reboot=True):
        # Only disposable factory instances. Upgrade before the NVIDIA module is
        # built, then boot the installed kernel before either image recipe runs. A renders
        # builder that already runs the kernel and line a reboot would boot does not reboot
        # (renders_boot): the upgrade is on the root volume the image is made from either way.
        # The GPU host does not reboot here either: its prep builds nothing against the running
        # kernel, and its own reboot after prep boots fcvm's host kernel on the upgraded root
        # before the build phase, which builds the NVIDIA module and checks the kernel
        # (host/build.sh). On a g4dn.metal this reboot was 15.6 min of the critical path
        # (the image build of 45dfe573b).
        self.steps[slot] = "security-update"
        with self.timed(slot, "security-update"):
            self.upgrade(slot)
        if reboot:
            self.reboot(slot)

    def upgrade(self, slot):
        self.shell(slot, "\n".join([
            "export DEBIAN_FRONTEND=noninteractive",
            "systemctl stop apt-daily.timer apt-daily-upgrade.timer",
            "apt-get -o DPkg::Lock::Timeout=120 update > /var/log/fleet-image-security-update.log 2>&1",
            "apt-get -o DPkg::Lock::Timeout=120 -y --with-new-pkgs upgrade >> /var/log/fleet-image-security-update.log 2>&1",
        ]))

    def reboot(self, slot, *, stop_start=False):
        self.steps[slot] = "reboot"
        with self.timed(slot, "stop-start" if stop_start else "reboot"):
            return self.restart(slot, stop_start)

    def restart(self, slot, stop_start):
        old = self.guest(slot, "boot")["boot_id"]
        if stop_start:
            self.call("stop", slot)
            self.wait(lambda: self.call("status", slot).get("state") == "stopped")
            self.call("start", slot)
        else:
            self.call("reboot", slot)
        self.wait(lambda: self.call("status", slot).get("state") == "running")
        # SSM's cached Online value is insufficient: require a command from a new boot.
        def changed():
            if not self.online(slot):
                return None
            try:
                current = self.guest(slot, "boot")["boot_id"]
            except Exception:
                # This command is read-only. A cached SSM Online value can precede
                # the new agent connection; no mutating phase is replayed here.
                return None
            return current if current != old else None
        return self.wait(changed)

    def build_host(self, renderer_ready=None):
        slot = "host-build"
        self.launch(slot)
        self.security_update(slot, reboot=False)
        self.phase(slot, "host", "prep")
        self.reboot(slot)
        self.phase(slot, "host", "build")
        renderer = self.guest(slot, "export-renderer", self.config["bucket"], self.builder_prefixes[slot],
                              self.config["asset_region"])
        require(re.fullmatch(r"[0-9a-f]{64}", renderer.get("sha256", "")), "renderer export has no digest")
        require(re.fullmatch(r"sha256:[0-9a-f]{64}", renderer.get("image_id", "")), "renderer image has no identity")
        with self.timed(slot, "stage-renderer"):
            renderer["staged"] = self.stage(slot, "renderer.oci.tar.zst", renderer)
        if renderer_ready is not None:
            # The tile build's image phase needs only this export: it goes on beside the bake.
            renderer_ready.set_result(renderer)
        self.phase(slot, "host", "bake")
        self.export_store(slot, "host")
        self.guest(slot, "seal", "host")
        image = self.seal(slot)
        return renderer, image

    def store_prefix(self, kind):
        """Where the published store's parts are, which the image's store.env names."""
        return "factory/" + self.input_sha + ("/renders/store/" if kind == "renders" else "/store/")

    def export_store(self, slot, kind):
        self.steps[slot] = "export-store"
        exported = self.guest(slot, "export-store", self.config["bucket"], self.builder_prefixes[slot], self.config["asset_region"])
        expected = {f"part-{index:02d}.tar.zst" for index in range(16)} | {"dirs.tar.zst", "parts", "sha256.json"}
        require(set(exported.get("objects", {})) == expected, "factory store export is incomplete")
        with self.timed(slot, "stage-store"):
            objects = {name: self.stage(slot, "store/" + name, receipt) for name, receipt in exported["objects"].items()}
        self.store = {"bucket": self.config["bucket"], "region": self.config["asset_region"],
            "prefix": self.prefix + "store/", "objects": objects,
            "destination": {"bucket": self.config["final_store_bucket"], "region": self.config["final_store_region"],
                "prefix": self.store_prefix(kind)}}

    def build_renders(self):
        """Pages mode's host image (fleet/ami/renders/build.sh), on its own builder."""
        slot = "renders-build"
        self.launch(slot)
        # The boot as the base image made it, before the upgrade changes anything on the root.
        self.steps[slot] = "security-update"
        booted = self.boot_state(slot, "booted")
        self.security_update(slot, reboot=False)
        # The upgrade may change what a reboot boots (a one-shot entry, a new default): the boot
        # a reboot now makes must still be this one, or the upgrade's reboot runs as before.
        reasons = self.boot_reasons(booted) or self.same_boot(slot, booted)
        reuse = not reasons
        if not reuse:
            self.reboot(slot)
        self.phase(slot, "renders", "prep")
        # into fcvm's host kernel, with the reference's boot line and the 2 MiB pool reserved,
        # unless that is the boot this builder already runs
        if reuse:
            reasons = self.renders_boot(slot, booted)
        print(json.dumps({"rendersBoot": {"reuse": reuse, "security_reboot": not reuse,
                                          "prep_reboot": bool(reasons), "reasons": reasons}}), flush=True)
        if reasons:
            self.reboot(slot)
        self.phase(slot, "renders", "build")
        self.phase(slot, "renders", "bake")
        record = self.guest(slot, "renders-record")
        module, conf = renders_conf(self.root)
        require(isinstance(record, dict) and set(record) == set(module.RECORD_FIELDS)
                and record["fcvm_commit"] == self.config["source_commit"]
                and isinstance(record["kitesurf_commit"], str) and re.fullmatch(r"[0-9a-f]{40}", record["kitesurf_commit"])
                and isinstance(record["bundle_sha256"], str) and re.fullmatch(r"[0-9a-f]{64}", record["bundle_sha256"])
                and isinstance(record["kernel_release"], str) and module.RELEASE.fullmatch(record["kernel_release"])
                and record["boot_params"] == conf["RENDERS_BOOT_PARAMS"]
                and record["hugepages"] == int(conf["RENDERS_HUGEPAGES"]),
                "the renders build record does not name this build's commit, an fcvm kernel and the reference boot line")
        self.export_store(slot, "renders")
        self.guest(slot, "seal", "renders")
        return record, self.seal(slot)

    def boot_state(self, slot, mode):
        """pipeline_guest.py renders-boot-state on the builder, or None when the query failed or
        its receipt is not JSON: a failed query proves nothing, and nothing unproven skips a
        reboot. An uncertain delivery fails the build, as it does for every other command."""
        try:
            value = self.guest(slot, "renders-boot-state", mode, limit=ARCHIVE_SECONDS)
        except (BuilderCommandFailed, ValueError):
            return None
        return value if isinstance(value, dict) else None

    @staticmethod
    def boot_reasons(state):
        """Why a reboot is needed, in RENDERS_BOOT_REASONS's words; [] only for a whole receipt
        (a boot id, a digest, no reasons and reusable) that says a reboot repeats this boot."""
        if state is None:
            return ["query-failed"]
        reasons = state.get("reasons")
        whole = (isinstance(state.get("boot_id"), str) and BOOT_ID.fullmatch(state["boot_id"])
                 and isinstance(state.get("boot_sha256"), str) and SHA256.fullmatch(state["boot_sha256"])
                 and isinstance(reasons, list) and state.get("reusable") is (not reasons))
        if not whole:
            return ["unreadable"]
        return [reason if isinstance(reason, str) and reason in RENDERS_BOOT_REASONS else "unlisted"
                for reason in reasons[:8]]

    def same_boot(self, slot, booted):
        """[] when a reboot now would still boot this boot, on this boot; else the reasons."""
        now = self.boot_state(slot, "next")
        reasons = self.boot_reasons(now)
        if not reasons and now["boot_id"] != booted["boot_id"]:
            reasons = ["boot-changed"]
        return reasons

    def renders_boot(self, slot, booted):
        """Whether a renders builder that booted a factory renders image (booted is reusable) must
        reboot after prep: [] when a reboot would boot this boot again (the same boot, still
        reusable, the same boot set: default GRUB entry, kernel files and every file prep writes
        that acts at boot) and the store was reset as the reboot resets it; else the reasons."""
        self.steps[slot] = "reboot"
        now = self.boot_state(slot, "next")
        reasons = self.boot_reasons(now)
        if reasons:
            return reasons
        if now["boot_id"] != booted["boot_id"]:
            return ["boot-changed"]
        if now["boot_sha256"] != booted["boot_sha256"]:
            return ["boot-set-changed"]
        try:
            # timed here, with its receipt, so a refused reset is a failed stage like a failed command
            with self.timed(slot, "renders-store-reset"):
                if self.guest(slot, "renders-store-reset") != {"store": "reset"}:
                    raise StoreResetRefused("the store reset's receipt is not a reset")
        except (BuilderCommandFailed, ValueError, StoreResetRefused):
            # The reboot formats the store and restores it again.
            return ["store-reset-failed"]
        return []

    def verify_renders(self, record):
        """Three boots of the candidate (cold, reboot, stop/start), each the flavor's own check on
        the kernel its build installed; the agent check and both roles' units on the cold boot."""
        slot = "renders-verify"
        self.launch(slot)
        boots = []
        for transition in (None, "reboot", "resume"):
            if transition:
                self.reboot(slot, stop_start=transition == "resume")
            cold = transition is None
            def proof(result, cold=cold):
                require(result.get("guard") is True and result.get("sanitized") is True,
                        "candidate failed the boot or security proof")
                require(result.get("launch_path") is True,
                        "candidate failed the launch-path proof (NIC before cloud-init, EC2 datasource, user data ran)")
                require(result.get("kernel_release") == record["kernel_release"],
                        "candidate booted another kernel than the one its build installed")
                # Each verdict is the guest's own, with the number of failures behind it; a pass
                # without its count is not a pass.
                for key, label, what, asked in (("renders_host", "problem", "the renders host check", True),
                                                ("renders_agent", "failure", "the agent check", cold),
                                                ("renders_unit", "failure", "the agent unit's own words", cold),
                                                ("starts_unit", "failure", "the Starts unit's own words", cold)):
                    if not asked:
                        continue
                    count = result.get(key + "_" + label + "_count")
                    require(result.get(key) is True and count == 0,
                            f"candidate failed {what} ({count if type(count) is int else 'no count of'} {label}s): "
                            + failures_summary(result.get(key + "_" + label + "s")))
                require(re.fullmatch(r"[0-9a-f-]{36}", result.get("boot_id", "")), "candidate has no boot identity")
            result = self.guest(slot, "verify-renders", *(RENDERS_COLD_PROOFS if cold else ()), check=proof)
            boots.append(result["boot_id"])
        require(len(set(boots)) == 3, "cold boot, reboot and stop/start did not produce three boots")
        result["boot_ids"] = boots
        # The record is the last boot's result; the agent check and the units passed on the cold boot.
        result["renders_agent"] = result["renders_unit"] = result["starts_unit"] = True
        del result["boot_id"]
        return result

    def run_renders(self):
        try:
            record, image = self.build_renders()
        except BaseException:
            self.report_failure("renders-build")
            raise
        self.cleanup()
        try:
            validation = self.verify_renders(record)
        except BaseException:
            self.report_failure("renders-verify")
            self.cancelled.set()
            self.cleanup()
            raise
        status = self.call("status")
        require(status.get("candidates") == {"renders": image["image_id"]}, "broker candidate changed")
        guard = hashlib.sha256((self.root / "fleet/ami/common/cve-2026-98432-mitigation.py").read_bytes()).hexdigest()
        manifest = {"version": 1, "track": "renders", "build_id": self.build_id,
            "source_commit": self.config["source_commit"], "input_sha256": self.input_sha,
            "source_tree_sha256": self.source_tree_sha,
            "guard_sha256": guard, "deadline_unix": self.deadline, "store": self.store,
            "images": {"renders": {"image_id": image["image_id"], "architecture": "arm64",
                "build": record, "validation": validation}}}
        self.remaining()
        self.put_manifest(manifest)
        self.cleanup(wait=False)
        return manifest

    def put_manifest(self, manifest):
        """Write the build's manifest, with its stages when they fit under the publisher's bound. The
        manifest stage is the last one; its own time is in its log row only."""
        with self.timed(FACTORY, "manifest"):
            with self.stage_lock:
                stages = [list(row) for row in self.stages]
            body = canonical({**manifest, "stages": stages})
            if len(body) > MANIFEST_LIMIT:
                self.emit({"factoryStagesOmitted": {"bytes": len(body), "limit": MANIFEST_LIMIT}})
                body = canonical(manifest)
            else:
                manifest["stages"] = stages
            self.worker.client("s3", self.config["asset_region"]).put_object(Bucket=self.config["bucket"],
                Key=self.prefix + "manifest.json", Body=body, ContentType="application/json", IfNoneMatch="*")

    def build_pair(self):
        """The host and tile builds side by side. The tile's launch, prep and reboot need nothing
        from the host, and its image phase only the host's renderer export, so a tile build
        waited out the whole host build for nothing: with the host side at about 3 h of the
        factory's deadline, three builds in a row (2026-11-08) never launched a tile builder.
        Either side failing stops the other at its next broker call or wait."""
        renderer_ready = concurrent.futures.Future()
        first = []   # the first failure; the other side then fails on the cancellation it caused
        lock = threading.Lock()
        def failed(error, slot):
            with lock:
                if not first:
                    first.append(error)
                    # under the lock: the side whose error is raised is the side that is reported
                    self.report_failure(slot)
        def host():
            try:
                return self.build_host(renderer_ready)
            except BaseException as error:
                failed(error, "host-build")
                if not renderer_ready.done():
                    renderer_ready.set_exception(error)
                raise
        def tile():
            try:
                self.build_tile_prep()
                # bounded by the deadline: a host build that stalls past it cannot hold the tile
                with self.timed("tile-build", "wait-renderer"):
                    renderer = renderer_ready.result(timeout=self.remaining())
                return self.build_tile_finish(renderer)
            except BaseException as error:
                failed(error, "tile-build")
                raise
        # Daemon threads, not an executor: a side stalled in a call past the deadline must not
        # hold run() from its cleanup, at its end or at the interpreter's exit.
        built = {}
        for name, work in (("host", host), ("tile", tile)):
            future = concurrent.futures.Future()
            def runner(work=work, future=future):
                try:
                    future.set_result(work())
                except BaseException as error:
                    future.set_exception(error)
            threading.Thread(target=runner, name="fleet-ami-" + name, daemon=True).start()
            built[name] = future
        try:
            _, pending = concurrent.futures.wait(built.values(), timeout=self.remaining(cleanup=True))
        finally:
            if first:
                self.cancelled.set()
        if first:
            raise first[0]
        if pending:
            self.cancelled.set()
            raise RuntimeError("the image build reached its fixed deadline")
        renderer, host_image = built["host"].result()
        return renderer, host_image, built["tile"].result()

    def initialize_tls(self):
        """Two isolated per-build canaries, generated without a private-key file."""
        fingerprints = {}
        for variant, arn in (("build", self.config["tls_build_arn"]), ("test", self.config["tls_test_arn"])):
            pem = subprocess.check_output(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                "ec_paramgen_curve:P-256", "-nodes", "-days", "2", "-subj", "/CN=factory.invalid",
                "-keyout", "/dev/stdout", "-out", "/dev/stdout"], stderr=subprocess.DEVNULL, timeout=30).decode()
            certs = re.findall(r"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----", pem, re.S)
            keys = re.findall(r"-----BEGIN PRIVATE KEY-----.*?-----END PRIVATE KEY-----", pem, re.S)
            require(len(certs) == len(keys) == 1, "cannot create isolated pipeline TLS identity")
            document = {"cert": certs[0] + "\n", "key": keys[0] + "\n", "scene_token": secrets.token_urlsafe(32)}
            token = hashlib.sha256((self.build_id + "\0tls-" + variant).encode()).hexdigest()
            response = self.worker.client("secretsmanager", self.config["secret_region"]).put_secret_value(
                SecretId=arn, ClientRequestToken=token, SecretString=canonical(document).decode())
            require(response.get("VersionId") == token, "pipeline TLS write did not return its immutable version")
            fingerprints[variant + "_cert_sha256"] = hashlib.sha256(ssl.PEM_cert_to_DER_cert(document["cert"])).hexdigest()
        require(fingerprints["build_cert_sha256"] != fingerprints["test_cert_sha256"], "pipeline TLS canaries are identical")
        self.tls = fingerprints

    def stage(self, slot, name, receipt):
        require(re.fullmatch(r"[0-9a-f]{64}", receipt.get("sha256", "")), "artifact digest is missing")
        require(isinstance(receipt.get("version_id"), str) and receipt["version_id"] not in {"", "null"},
                "artifact does not have an immutable version")
        require(isinstance(receipt.get("size"), int) and 0 < receipt["size"] < 5 * 1024**3,
                "artifact has an invalid size")
        source = {"Bucket": self.config["bucket"], "Key": self.builder_prefixes[slot] + name,
                  "VersionId": receipt["version_id"]}
        for wait in (5, 20, None):
            s3 = self.worker.client("s3", self.config["asset_region"])
            try:
                result = s3.copy_object(
                    Bucket=self.config["bucket"], Key=self.prefix + name, CopySource=source,
                    MetadataDirective="COPY", ChecksumAlgorithm="SHA256")
                break
            except Exception as error:
                # The connection failed or closed. The source is one version and the answer names the
                # copy's, so a second copy is as good as the first. botocore's timeouts are OSErrors
                # too; an OSError that is not botocore's did not come from the request.
                if wait is None or not is_botocore_transport_error(error):
                    raise
                self.sleep(wait)
        require(result.get("CopySourceVersionId") == receipt["version_id"], "staging did not copy the pinned artifact version")
        checksum = base64.b64encode(bytes.fromhex(receipt["sha256"])).decode()
        require(result.get("CopyObjectResult", {}).get("ChecksumSHA256") == checksum,
                "staged artifact server checksum differs")
        version = result.get("VersionId")
        require(isinstance(version, str) and version not in {"", "null"}, "staged artifact has no immutable version")
        return {"sha256": receipt["sha256"], "size": receipt["size"], "version_id": version}

    def seal(self, slot):
        with self.timed(slot, "stop"):
            self.call("stop", slot)
            self.wait(lambda: self.call("status", slot).get("state") == "stopped")
        with self.timed(slot, "create-image"):
            image = self.call("seal", slot)
            require(re.fullmatch(r"ami-[0-9a-f]{17}", image.get("image_id", "")), "broker returned an invalid image")
            self.wait(lambda: self.call("status", slot).get("image_state") == "available")
        return image

    def build_tile(self, renderer):
        self.build_tile_prep()
        return self.build_tile_finish(renderer)

    def build_tile_prep(self):
        """The tile build's steps that need nothing from the host build, run beside it."""
        slot = "tile-build"
        self.launch(slot)
        self.security_update(slot)
        # A sanitized previous tile already runs its GPU services. The NVIDIA
        # installer cannot replace an in-use module; stop only this disposable
        # builder's consumers, without changing their enabled boot configuration.
        self.shell(slot, "for unit in fcvm-fleet-renderer.service fcvm-fleet-nginx.service nvidia-persistenced.service; do\n"
            "  if [ \"$(systemctl show \"$unit\" --property=LoadState --value 2>/dev/null)\" = loaded ]; then\n"
            "    systemctl stop \"$unit\"\n  fi\ndone")
        self.phase(slot, "tile", "prep")
        # The tracing boot must read on its own; trace replaces the old profile.
        self.shell(slot, "rm -f /etc/fcvm-fleet/prefetch.list")
        self.reboot(slot)

    def build_tile_finish(self, renderer):
        slot = "tile-build"
        url = self.worker.client("s3", self.config["asset_region"]).generate_presigned_url("get_object",
            Params={"Bucket": self.config["bucket"], "Key": self.prefix + "renderer.oci.tar.zst",
                    "VersionId": renderer["staged"]["version_id"]},
            ExpiresIn=min(3600, self.remaining()))
        self.shell(slot, "printf '%s\\n' " + shlex.quote("export RENDERER_URL=" + shlex.quote(url))
            + " >> /var/lib/fleet-ami/env")
        self.guest(slot, "tile-tls", self.config["tls_build_arn"], self.config["secret_region"])
        self.phase(slot, "tile", "image")
        self.guest(slot, "tile-ready")
        actual = self.guest(slot, "renderer")
        require(actual["image_id"] == renderer["image_id"], "host and tile render different images")
        self.phase(slot, "tile", "trace")
        self.phase(slot, "tile", "bake")
        self.guest(slot, "seal", "tile")
        return self.seal(slot)

    def cleanup(self, *, wait=True):
        if not wait:
            self.call("cleanup")
            return
        with self.timed(FACTORY, "cleanup"):
            self.cleanup_and_wait()

    def cleanup_and_wait(self):
        self.call("cleanup")
        def gone():
            values = self.call("status").get("slots", {})
            require(set(values) <= set(self.slots), "broker returned unknown slots")
            require(set(self.instances) <= set(values), "broker lost a paid slot during cleanup")
            require(all(values[slot].get("instance_id") == instance for slot, instance in self.instances.items()),
                    "broker slot ownership changed during cleanup")
            return all(value.get("state") == "terminated" for value in values.values())
        self.wait(gone, cleanup=True)

    def verify(self, kind, renderer):
        slot = kind + "-verify"
        self.launch(slot)
        if kind == "tile":
            self.guest(slot, "tile-tls", self.config["tls_test_arn"], self.config["secret_region"])
            self.guest(slot, "tile-ready")
        boots = []
        for transition in (None, "reboot", "resume"):
            if transition:
                self.reboot(slot, stop_start=transition == "resume")
            # The viewer path (every mode, both families) runs once, on the cold boot: it takes
            # the Windows gold flow and every mode's first launch, and the boots after it prove
            # the image restarts, which the other proofs already cover.
            viewer = kind == "host" and transition is None
            def proof(result, viewer=viewer):
                require(result.get("guard") is True and result.get("frames") is True
                        and result.get("sanitized") is True and result.get("tls_rotation") is True,
                        "candidate failed the boot, renderer or security proof")
                # every boot, cold, rebooted and resumed: the race it guards against is per boot
                require(result.get("launch_path") is True,
                        "candidate failed the launch-path proof (NIC before cloud-init, EC2 datasource, user data ran)")
                require(all(result.get(key) == value for key, value in self.tls.items()),
                        "the validation TLS identity changed during this build")
                require(kind != "host" or result.get("guest_rules") is True, "candidate refused the fleet guests' rules")
                require(kind != "host" or result.get("phone_clone") is True, "candidate phone clone failed")
                require(kind != "host" or result.get("windows_sandbox") is True, "candidate Windows sandbox failed")
                require(not viewer or result.get("viewer_path") is True,
                        "candidate viewer path failed: " + viewer_summary(result.get("viewer_failures")))
                require(re.fullmatch(r"[0-9a-f-]{36}", result.get("boot_id", "")), "candidate has no boot identity")
            result = self.guest(slot, "verify", kind, renderer["image_id"],
                self.config["tls_build_arn"], self.config["tls_test_arn"], self.config["secret_region"],
                *(["viewer-path"] if viewer else []), check=proof)
            boots.append(result["boot_id"])
        require(len(set(boots)) == 3, "cold boot, reboot and stop/start did not produce three boots")
        result["boot_ids"] = boots
        # The validation record (the manifest the publisher reads) is the last boot's result; the
        # viewer path was proved on the cold boot.
        result["viewer_path"] = kind == "host"
        del result["boot_id"]
        return result

    def await_ready(self):
        initial = self.call("status")
        self.deadline = initial["deadline_unix"]
        require(self.clock() < self.deadline <= self.clock() + LEASE_MINUTES * 60,
                "broker deadline is not bounded by the CodeBuild lease")
        require(initial.get("build_id") == self.build_id, "broker build identity differs")
        require(initial.get("source_commit") == self.config["source_commit"], "broker source revision differs")
        self.input_sha = initial.get("input_sha256", "")
        require(re.fullmatch(r"[0-9a-f]{64}", self.input_sha), "broker input fingerprint is missing")
        identity = {name: initial.get(name) for name in ("build_id", "source_commit", "input_sha256", "deadline_unix")}
        current = initial
        while True:
            require(all(current.get(name) == value for name, value in identity.items()),
                    "broker build identity changed while waiting for readiness")
            require(not current.get("slots"), "this executor cannot replay an existing build")
            require(type(current.get("ready")) is bool, "broker readiness is missing")
            if current["ready"]:
                return
            # StartBuild can run before the dispatcher reacquires the backend
            # lock and commits its active-build fence. Status is the only
            # operation permitted here; credentials, uploads and launches wait.
            self.sleep(min(1, self.remaining()))
            self.remaining()
            current = self.call("status")

    def run(self):
        try:
            return self.run_build()
        finally:
            self.print_failed_stages()

    def run_build(self):
        # Cleanup also runs for ordinary exceptions, SSM ambiguity and failed validation.
        started = False
        try:
            with self.timed(FACTORY, "await-ready"):
                self.await_ready()
            started = True
            with self.timed(FACTORY, "source"):
                self.source_tree_sha, self.archive = input_digest(self.root, self.config["source_commit"])
                self.worker.client("s3", self.config["asset_region"]).put_object(Bucket=self.config["bucket"], Key=self.prefix + "source.tar",
                    Body=self.archive, ContentType="application/x-tar", IfNoneMatch="*")
            if self.track == "renders":
                return self.run_renders()
            with self.timed(FACTORY, "tls"):
                self.initialize_tls()
            renderer, host, tile = self.build_pair()
            require(host.get("image_id") != tile.get("image_id"), "host and tile images are not distinct")
            self.cleanup()
            def validate(kind):
                try:
                    return self.verify(kind, renderer)
                except BaseException:
                    self.report_failure(kind + "-verify")
                    raise
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as executor:
                results = {executor.submit(validate, kind): kind for kind in ("host", "tile")}
                try:
                    validation = {results[future]: future.result() for future in concurrent.futures.as_completed(results)}
                except BaseException:
                    self.cancelled.set()
                    self.cleanup()
                    raise
            status = self.call("status")
            require(status.get("candidates") == {"host": host["image_id"], "tile": tile["image_id"]},
                    "broker candidate pair changed")
            guard = hashlib.sha256((self.root / "fleet/ami/common/cve-2026-98432-mitigation.py").read_bytes()).hexdigest()
            manifest = {"version": 1, "build_id": self.build_id,
                "source_commit": self.config["source_commit"], "input_sha256": self.input_sha,
                "source_tree_sha256": self.source_tree_sha,
                "guard_sha256": guard, "deadline_unix": self.deadline, "store": self.store, "tls": self.tls,
                "images": {kind: {"image_id": image["image_id"], "renderer_sha256": renderer["sha256"],
                    "renderer_image_id": renderer["image_id"], "validation": validation[kind]}
                    for kind, image in (("host", host), ("tile", tile))}}
            # Preserve completed validation before EC2's final shutdown transition.
            # The publisher independently requires every actual termination receipt.
            self.remaining()
            self.put_manifest(manifest)
            self.cleanup(wait=False)
            return manifest
        finally:
            if started:
                # This also handles the deadline: the broker and its independent reaper
                # enforce termination if CodeBuild or this process disappears.
                self.cleanup(wait=False)


# The pair's builders and validators read a TLS identity; a renders host image has none.
TLS_NAMES = {"tls_build_arn": "FLEET_AMI_TLS_BUILD_ARN", "tls_test_arn": "FLEET_AMI_TLS_TEST_ARN"}


def read_config(environ):
    """The pipeline's settings from the environment. The TLS identities are asked for only by
    the pair track."""
    track = environ.get("FLEET_AMI_TRACK", "pair")
    names = {"broker_arn": "FLEET_AMI_BROKER_ARN",
        "bucket": "FLEET_AMI_BUCKET", "region": "FLEET_AMI_REGION", "asset_region": "FLEET_AMI_ASSET_REGION",
        "secret_region": "FLEET_AMI_SECRET_REGION",
        "final_store_bucket": "FLEET_AMI_PUBLISHED_ASSET_BUCKET", "final_store_region": "FLEET_AMI_PUBLISHED_ASSET_REGION",
        "build_id": "CODEBUILD_BUILD_ID", "source_commit": "CODEBUILD_RESOLVED_SOURCE_VERSION"}
    if track != "renders":
        names.update(TLS_NAMES)
    names["capability"] = "FLEET_AMI_CAPABILITY"
    config = {key: environ[name] for key, name in names.items()}
    config["document"] = "fcvm-fleet-ami-build"
    config["track"] = track
    if track != "renders":
        require(config["tls_build_arn"] != config["tls_test_arn"], "build and validation TLS identities must differ")
    return config


def main():
    import boto3
    from botocore.config import Config
    config = read_config(os.environ)
    base = boto3.Session()
    broker = base.client("lambda", config=Config(retries={"total_max_attempts": 1}, connect_timeout=10, read_timeout=60))
    driver = Pipeline(broker, None, config)
    driver.worker = Worker(driver.call, config["region"], config["build_id"])
    driver.run()
    print(("Fleet renders host image" if config["track"] == "renders" else "Fleet image pair")
          + " built, independently boot-validated and cleaned up; awaiting controlled promotion.")


if __name__ == "__main__":
    main()
