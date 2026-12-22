#!/usr/bin/env python3
"""Proofs run only on the broker-owned image builders/validators (the pair's four, the renders
track's two).

Secrets stay in RAM or private runtime files. Standard output is a small proof;
commands and secret-bearing exception text are never returned to CodeBuild.
"""
import base64
import contextlib
import datetime
import hashlib
import hmac
import importlib.util
import io
import ipaddress
import json
import os
from pathlib import Path
import queue
import re
import secrets
import signal
import socket
import ssl
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request


AMI = Path(__file__).resolve().parent
TLS = Path("/run/fcvm-fleet/tls")
GUARD = "cve-2026-98432-mitigation.service"
DIAGNOSTIC_LOG = Path("/var/log/fleet-image-phase.log")
# A phase's log is archived whole up to this size; a longer one loses its start.
DIAGNOSTIC_LIMIT = 1024**3
# The build phases of each kind, for the private diagnostics archive.
PHASES = {"host": {"prep", "build", "bake"}, "tile": {"prep", "image", "trace", "bake"},
          "renders": {"prep", "build", "bake"}}
# Each phase's step times, as fleet/ami/common/steps.sh writes them.
STEPS_DIR = Path("/var/lib/fleet-ami")
STEPS_LIMIT = 64 * 1024
# The steps each phase marks (`step <name>` in its build.sh): its step file may name these and no
# others, so only words the public tree fixes, and numbers, leave the builder.
PHASE_STEPS = {
    ("host", "prep"): {"packages", "settings", "units", "checkout", "compile", "host-kernel", "carry"},
    ("host", "build"): {"store", "checkout", "compile", "setup-gpu", "renderer-image", "warm", "warm-root",
                        "potato-image", "starts-image", "minecraft-image", "phone-profile", "phone-emulator",
                        "phone-system", "phone-apps", "phone-image", "phone-warm", "cloud-hypervisor",
                        "windows-image", "windows-bridge", "renderer-export"},
    ("host", "bake"): {"units", "prune", "pack", "clean"},
    ("tile", "prep"): {"packages", "driver", "cdi", "units"},
    ("tile", "image"): {"load", "first-frame"},
    ("tile", "trace"): {"trace"},
    ("tile", "bake"): {"clean"},
    ("renders", "prep"): {"packages", "settings", "units", "checkout", "compile", "host-kernel", "carry"},
    ("renders", "build"): {"store", "checkout", "compile", "setup-default", "bench-image", "kitesurf",
                           "starts-image", "agent-env", "agent-check"},
    ("renders", "bake"): {"units", "prune", "pack", "clean"},
}
STEP_LINE = re.compile(r"STEP ([a-z][a-z0-9-]{0,31}) start=(\d{1,12}) seconds=(\d{1,9})( failed)?")
STEP_TOTAL = re.compile(r"PHASE ([a-z]{1,16}) start=(\d{1,12}) seconds=(\d{1,9}) exit=(\d{1,3})")
# The units each kind's image starts for the fleet, with the recipe file each must be byte for
# byte (build-ami.sh's guard proof). The renders host shares the GPU host's store unit.
GUARDED_UNITS = {"fcvm-fleet-agent.service": "host", "fcvm-fleet-store.service": "host",
                 "fcvm-fleet-renderer.service": "tile", "fcvm-fleet-nginx.service": "tile",
                 "fcvm-fleet-renders-agent.service": "renders", "fcvm-fleet-starts-agent.service": "renders"}
RENDERS_RECORD = Path("/etc/fcvm-fleet/renders-build.json")
RENDERS_CONF = Path("/etc/fcvm-fleet/renders.conf")


def need(value, message):
    if not value:
        raise RuntimeError(message)


def command(args, timeout=120):
    return subprocess.check_output(args, text=True, stderr=subprocess.DEVNULL, timeout=timeout).strip()


def boot():
    return {"boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip(), "kernel_release": os.uname().release}


def guard():
    """Use the publisher's reviewed proof, rather than a weaker second checker."""
    source = (AMI / "build-ami.sh").read_text()
    proof = source.split("# BEGIN IMAGE GUARD PROOF\n", 1)[1].split("# END IMAGE GUARD PROOF", 1)[0]
    implementation = AMI / "common/cve-2026-98432-mitigation.py"
    argv = ["-", hashlib.sha256(implementation.read_bytes()).hexdigest()]
    argv.extend(name + "=" + hashlib.sha256((AMI / kind / name).read_bytes()).hexdigest()
                for name, kind in GUARDED_UNITS.items())
    previous = sys.argv
    try:
        sys.argv = argv
        with contextlib.redirect_stdout(io.StringIO()):
            exec(compile(proof, "reviewed-image-publication-proof", "exec"), {"__name__": "__main__"})
    finally:
        sys.argv = previous
    return True


def private_file(path, data):
    path = Path(path)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    need(not path.parent.is_symlink() and path.parent.stat().st_uid == 0, "unsafe runtime directory")
    fd, temporary = tempfile.mkstemp(prefix=".pipeline-", dir=path.parent)
    try:
        os.fchmod(fd, 0o600)
        with os.fdopen(fd, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def secret(arn, region):
    import boto3
    value = json.loads(boto3.client("secretsmanager", region_name=region)
        .get_secret_value(SecretId=arn)["SecretString"])
    need(set(value) == {"cert", "key", "scene_token"}
         and all(isinstance(item, str) and item for item in value.values()), "invalid pipeline TLS secret")
    return value


def cert_hash(cert):
    # The first PEM block is the leaf; the secret may also contain a chain.
    match = re.search(r"-----BEGIN CERTIFICATE-----.*?-----END CERTIFICATE-----", cert, re.S)
    need(match, "pipeline TLS certificate has no leaf")
    return hashlib.sha256(ssl.PEM_cert_to_DER_cert(match.group())).hexdigest()


def renderer():
    value = command(["podman", "image", "inspect", "localhost/fcvm-renderer:fleet", "--format", "{{.Id}}"]).removeprefix("sha256:")
    need(re.fullmatch(r"[0-9a-f]{64}", value), "renderer image has no digest")
    return {"image_id": "sha256:" + value}


def bucket_client(bucket, prefix, region):
    import boto3
    need(re.fullmatch(r"[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]", bucket), "invalid pipeline bucket")
    need(re.fullmatch(r"builders/arn:aws:ec2:[a-z0-9-]+:\d{12}:instance/i-[0-9a-f]{17}/", prefix),
         "invalid broker-owned builder prefix")
    return boto3.client("s3", region_name=region)


def upload(client, bucket, key, path):
    size = path.stat().st_size
    need(0 < size < 5 * 1024**3, "single-PUT artifact is empty or oversized")
    with path.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    checksum = base64.b64encode(bytes.fromhex(digest)).decode()
    # Single PUT preserves the full-object SHA256. Multipart SHA256 is composite
    # and cannot be compared with the digest of the original file.
    with path.open("rb") as stream:
        response = client.put_object(Bucket=bucket, Key=key, Body=stream, ContentLength=size,
            Metadata={"sha256": digest}, ServerSideEncryption="AES256", ChecksumAlgorithm="SHA256", ChecksumSHA256=checksum)
    version = response.get("VersionId")
    need(isinstance(version, str) and version not in {"", "null"}, "artifact bucket versioning is not active")
    metadata = client.head_object(Bucket=bucket, Key=key, VersionId=version, ChecksumMode="ENABLED")
    need(metadata.get("Metadata", {}).get("sha256") == digest, "uploaded artifact digest changed")
    need(metadata.get("ChecksumSHA256") == checksum and metadata.get("ContentLength") == size
         and metadata.get("VersionId") == version and metadata.get("ServerSideEncryption") == "AES256",
         "uploaded artifact server checksum, encryption or version differs")
    return {"sha256": digest, "size": metadata["ContentLength"], "version_id": version}


def root_file(path):
    """A descriptor of a regular file root owns at PATH, not followed through a link."""
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        metadata = os.fstat(descriptor)
        need(stat.S_ISREG(metadata.st_mode) and metadata.st_uid == 0, "unsafe phase diagnostics file")
    except BaseException:
        os.close(descriptor)
        raise
    return descriptor, metadata


def export_diagnostics(bucket, prefix, region, kind, phase):
    """The phase's whole log, or its last DIAGNOSTIC_LIMIT bytes when it is longer."""
    need(phase in PHASES.get(kind, ()), "invalid diagnostics phase")
    client = bucket_client(bucket, prefix, region)
    descriptor, metadata = root_file(DIAGNOSTIC_LOG)
    try:
        with tempfile.NamedTemporaryFile(prefix="fleet-phase-diagnostics-", dir="/var/tmp") as archive:
            start = max(0, metadata.st_size - DIAGNOSTIC_LIMIT)
            left = metadata.st_size - start
            os.lseek(descriptor, start, os.SEEK_SET)
            while left > 0:
                chunk = os.read(descriptor, min(left, 8 * 1024 * 1024))
                if not chunk:
                    break
                archive.write(chunk)
                left -= len(chunk)
            archive.flush()
            return upload(client, bucket, prefix + f"diagnostics/{kind}-{phase}.log", Path(archive.name))
    finally:
        os.close(descriptor)


def phase_steps(kind, phase, data):
    """DATA if it is a step file of KIND's PHASE in common/steps.sh's grammar: one STEP line for
    each step the phase reached, named from PHASE_STEPS, the last of them alone marked failed, and
    the PHASE line last. Anything else is refused, so no other text can leave the builder."""
    names = PHASE_STEPS.get((kind, phase))
    need(names is not None, "invalid step times phase")
    need(0 < len(data) <= STEPS_LIMIT and data.endswith(b"\n"), "step times file is empty, oversized or unterminated")
    try:
        lines = data.decode("ascii").split("\n")[:-1]
    except UnicodeDecodeError:
        lines = []
    need(lines, "step times file is not ASCII")
    *steps, total = lines
    match = STEP_TOTAL.fullmatch(total)
    need(match and match[1] == phase, "step times file does not end with its phase's total")
    for index, line in enumerate(steps):
        match = STEP_LINE.fullmatch(line)
        need(match and match[1] in names, "step times file has a line outside its grammar or names")
        need(not match[4] or index == len(steps) - 1, "only a phase's last step can be its failed one")
    return data


def export_steps(bucket, prefix, region, kind, phase):
    """The phase's step times (common/steps.sh), checked by phase_steps before they are uploaded."""
    need(phase in PHASES.get(kind, ()), "invalid step times phase")
    client = bucket_client(bucket, prefix, region)
    descriptor, metadata = root_file(STEPS_DIR / (phase + ".steps"))
    try:
        need(metadata.st_size <= STEPS_LIMIT, "step times file is oversized")
        data = phase_steps(kind, phase, os.read(descriptor, STEPS_LIMIT + 1))
    finally:
        os.close(descriptor)
    with tempfile.NamedTemporaryFile(prefix="fleet-phase-steps-", dir="/var/tmp") as archive:
        archive.write(data)
        archive.flush()
        return upload(client, bucket, prefix + f"diagnostics/{kind}-{phase}.steps", Path(archive.name))


def export_renderer(bucket, prefix, region):
    client = bucket_client(bucket, prefix, region)
    path = Path("/mnt/fcvm-btrfs/renderer.oci.tar.zst")
    need(path.is_file() and not path.is_symlink(), "renderer export is absent")
    return {**upload(client, bucket, prefix + "renderer.oci.tar.zst", path), **renderer()}


def store_parts():
    root = Path("/var/lib/fcvm-fleet/store")
    parts = (root / "parts").read_text().splitlines()
    need(parts == [f"part-{index:02d}" for index in range(16)], "store is not the complete sixteen-part image")
    names = {name + ".tar.zst" for name in [*parts, "dirs"]}
    need({path.name for path in root.glob("*.tar.zst")} == names, "store archive set differs from its manifest")
    for name in names:
        path = root / name
        need(path.is_file() and not path.is_symlink() and 0 < path.stat().st_size < 5 * 1024**3,
             "store archive is missing, unsafe or oversized")
    return root, names


def export_store(bucket, prefix, region):
    client = bucket_client(bucket, prefix, region)
    root, names = store_parts()
    receipts = {}
    for name in sorted(names):
        path = root / name
        receipts[name] = upload(client, bucket, prefix + "store/" + name, path)
    manifest = {name: value["sha256"] for name, value in receipts.items()}
    private_file(root / "sha256.json", json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode())
    for name in ("parts", "sha256.json"):
        receipts[name] = upload(client, bucket, prefix + "store/" + name, root / name)
    return {"objects": receipts}


def tile_tls(arn, region):
    # Only the certificate fetcher receives the pipeline identity. Public service
    # fragments remain byte-for-byte those verified by the image publisher.
    need(re.fullmatch(r"arn:aws:secretsmanager:[a-z0-9-]+:\d{12}:secret:[A-Za-z0-9/_+=.@-]+", arn), "invalid pipeline TLS ARN")
    need(re.fullmatch(r"[a-z]+-[a-z]+-\d", region), "invalid pipeline secret region")
    path = Path("/etc/systemd/system/fcvm-fleet-tls.service.d/20-pipeline-tls.conf")
    private_file(path, ("[Service]\nEnvironment=FLEET_TLS_SECRET=" + arn
        + "\nEnvironment=FLEET_SECRET_REGION=" + region + "\n").encode())
    command(["systemctl", "daemon-reload"])
    command(["systemctl", "restart", "fcvm-fleet-tls.service"], timeout=180)
    return {"configured": True}


def tile_ready():
    command(["systemctl", "start", "fcvm-fleet-renderer.service", "fcvm-fleet-nginx.service"])
    wait(lambda: (request(8080, "/health")[1] or {}).get("ready") is True)
    # The trace phase requires this measured first-frame record, not an HTTP 200.
    command(["/usr/local/lib/fcvm-fleet/first-frame.sh"], timeout=610)
    return {"ready": True}


def clean_identity():
    # These are pipeline-owned paths on fresh factory instances, never user homes.
    for name in ("/etc/fcvm-fleet/agent.env", "/etc/fcvm-fleet/starts-agent.env", "/var/lib/fleet-ami/env",
                 "/etc/systemd/system/fcvm-fleet-tls.service.d/20-pipeline-tls.conf"):
        Path(name).unlink(missing_ok=True)
    for root in (Path("/etc/fcvm-fleet/tls"), Path("/etc/fcvm-fleet/scene"), TLS):
        if root.exists():
            need(root.is_dir() and not root.is_symlink(), "unsafe factory TLS directory")
            for path in root.iterdir():
                need(path.is_file() and not path.is_symlink(), "unexpected factory TLS entry")
                path.unlink()
    command(["systemctl", "daemon-reload"])


def sanitized():
    forbidden = ["/etc/fcvm-fleet/agent.env", "/etc/fcvm-fleet/starts-agent.env", "/var/lib/fleet-ami/env",
        "/root/.aws/credentials", "/root/.git-credentials", "/home/ubuntu/.aws/credentials",
        "/home/ubuntu/.git-credentials", "/root/.codex/auth.json", "/home/ubuntu/.codex/auth.json"]
    need(not any(Path(name).exists() for name in forbidden), "factory image contains enrollment or personal credentials")
    return True


def seal(kind):
    need(kind in {"host", "tile", "renders"}, "invalid factory kind")
    clean_identity()
    sanitized()
    guard()
    if kind in ("host", "renders"):
        store_parts()
    command(["cloud-init", "clean", "--logs", "--seed"])
    Path("/etc/machine-id").write_text("")
    command(["sync"])
    return {"guard": True, "sanitized": True}


def request(port, path, body=None, token=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}",
        data=None if body is None else json.dumps(body).encode(), headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            data = response.read(1048577)
            need(len(data) <= 1048576, "renderer health is oversized")
            return response.status, json.loads(data)
    except urllib.error.HTTPError as error:
        return error.code, None


def wait(predicate, seconds=300):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            if predicate():
                return
        except (OSError, urllib.error.URLError, ValueError, RuntimeError):
            pass
        time.sleep(1)
    raise RuntimeError("isolated renderer did not become ready")


def exact(sock, count):
    need(count <= 1048576, "renderer frame exceeds the proof bound")
    result = bytearray()
    while len(result) < count:
        value = sock.recv(count - len(result))
        need(value, "renderer stream closed")
        result.extend(value)
    return bytes(result)


def ws_frame(sock):
    a, b = exact(sock, 2)
    need(a & 0x80 and not b & 0x80, "unexpected renderer websocket framing")
    length = b & 127
    if length == 126:
        length = struct.unpack("!H", exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", exact(sock, 8))[0]
    return a & 15, exact(sock, length)


def stream(port, token, *, denied=False):
    with socket.create_connection(("127.0.0.1", port), timeout=10) as sock:
        key = base64.b64encode(os.urandom(16)).decode()
        sock.sendall((f"GET /frames?h=64&q=lo HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        head = bytearray()
        while not head.endswith(b"\r\n\r\n"):
            need(len(head) < 8192, "renderer websocket headers are oversized")
            head.extend(exact(sock, 1))
        need(bytes(head).startswith(b"HTTP/1.1 101 "), "renderer rejected websocket upgrade")
        payload = json.dumps({"admit": token}).encode()
        need(len(payload) < 126, "admission fixture is oversized")
        mask = os.urandom(4)
        sock.sendall(bytes([0x81, 0x80 | len(payload)]) + mask
            + bytes(value ^ mask[index % 4] for index, value in enumerate(payload)))
        for _ in range(10):
            opcode, value = ws_frame(sock)
            if denied:
                need(opcode != 2, "an unauthorized client received video")
                if opcode == 8:
                    need(value[:2] == struct.pack("!H", 1008), "unauthorized stream did not fail closed")
                    return
            elif opcode == 2:
                need(len(value) > 22 and value[:5] == b"FCVF\x01", "renderer sent invalid video framing")
                return
            else:
                need(opcode != 8, "authorized renderer stream closed")
        raise RuntimeError("renderer did not prove stream admission")


def scene_proof(port, new, old):
    key = secrets.token_bytes(32)
    scene = {"epoch_unix_ms": int(time.time() * 1000) - 1000,
        "rect": {"x": 0, "y": 0, "w": 1, "h": 1}, "image_aspect": 1,
        "camera": [{"t": 0, "pos": [0, 3, 8], "look": [0, 1, 0], "fov_deg": 60}],
        "time_of_day": 0.5, "words": [], "lights": [], "admit_keys": [key.hex()]}
    need(request(port, "/scene", scene)[0] == 401, "unauthenticated scenes are accepted")
    need(request(port, "/scene", scene, old["scene_token"])[0] == 401, "the build secret token authorizes the validator")
    need(request(port, "/scene", scene, new["scene_token"])[0] == 200, "the new scene token was not loaded")
    stream(port, "invalid", denied=True)
    signed = "v1." + str(int(time.time()) + 60) + ".factory-validator"
    token = signed + "." + base64.urlsafe_b64encode(hmac.digest(key, signed.encode(), "sha256")).rstrip(b"=").decode()
    stream(port, token)


def tls_proof(port, document):
    with socket.create_connection(("127.0.0.1", port), timeout=5) as raw:
        # Exact leaf pinning to the isolated test certificate replaces public CA trust.
        with ssl._create_unverified_context().wrap_socket(raw, server_hostname="factory.invalid") as sock:
            need(hashlib.sha256(sock.getpeercert(binary_form=True)).hexdigest() == cert_hash(document["cert"]),
                 "the restored service is still serving the build certificate")


def ordering(kind):
    names = ("fcvm-fleet-store.service",) if kind in ("host", "renders") else (
        "fcvm-fleet-renderer.service", "fcvm-fleet-nginx.service")
    ready = (("fcvm-fleet-vfio.service", *names) if kind == "host"
             else ("fcvm-fleet-hugepages.service", *names) if kind == "renders" else names)
    deadline = time.monotonic() + 1800
    while True:
        remaining = deadline - time.monotonic()
        need(remaining > 0, "required image services did not become active")
        states = command(["systemctl", "show", *ready, "--property=ActiveState", "--value"],
                         timeout=min(10, remaining)).split()
        need(len(states) == len(ready), "required image service states are missing")
        need("failed" not in states, "required image service failed during boot")
        if all(state == "active" for state in states):
            break
        remaining = deadline - time.monotonic()
        need(remaining > 0, "required image services did not become active")
        time.sleep(min(1, remaining))
    at = int(command(["systemctl", "show", GUARD, "--property=ActiveEnterTimestampMonotonic", "--value"]))
    need(at > 0 and command(["systemctl", "is-active", GUARD]) == "active", "guard did not start at boot")
    for name in names:
        need(command(["systemctl", "is-active", name]) == "active", "required image service is not active")
        started = int(command(["systemctl", "show", name, "--property=ExecMainStartTimestampMonotonic", "--value"]))
        need(started >= at, "a fleet service started before the guard")


def guest_rules_proof():
    """The running kernel and nft take the rules the installed fcvm's agent loads before its first
    VM on a host with a potato ring, the longest set; an agent that cannot load them runs no VM.
    The text is the binary's own. No agent runs on a validator yet, so the table is only this
    proof's, and it is removed again."""
    script = command(["fcvm", "fleet", "guest-rules", "--ipv6-prefix", "2001:db8::/80"]) + "\n"
    table = re.match(r"add table (inet) ([a-z_]+)\n", script)
    need(table, "the installed fcvm prints no rules for the fleet's guests")
    def nft(*arguments, **kwargs):
        return subprocess.run(["nft", *arguments], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              timeout=60, **kwargs).returncode == 0
    need(nft("-f", "-", input=script, text=True),
         "the running kernel or nft refused the rules for the fleet's guests (nft_fib_inet, nftables)")
    need(nft("delete", "table", *table.groups()), "the rules for the fleet's guests were not removed")
    return True


def host_proof(new, old):
    need(not Path("/etc/fcvm-fleet/agent.env").exists(), "validator enrolled in the live fleet")
    paths = sorted(Path("/sys/bus/pci/drivers/vfio-pci").glob("????:??:??.?"))
    need(len(paths) >= 2, "host has no two passable GPUs")
    token = urllib.request.Request("http://169.254.169.254/latest/api/token", method="PUT",
        headers={"X-aws-ec2-metadata-token-ttl-seconds": "60"})
    with urllib.request.urlopen(token, timeout=5) as response:
        imds = response.read(4096).decode()
    def metadata(path):
        req = urllib.request.Request("http://169.254.169.254/latest/meta-data/" + path,
            headers={"X-aws-ec2-metadata-token": imds})
        with urllib.request.urlopen(req, timeout=5) as response:
            return response.read(4096).decode().strip()
    mac = metadata("mac")
    prefix = metadata("network/interfaces/macs/" + mac + "/ipv6-prefix").splitlines()[0]
    address = str(ipaddress.ip_network(prefix, strict=False).network_address + 3)
    private_file(TLS / "tls.json", json.dumps(new).encode())
    argv = ["fcvm", "snapshot", "run", "--snapshot", "phone-warm", "--name", "factory-phone-proof",
        "--gpu", paths[1].name, "--publish", "127.0.0.1:20095:8080", "--publish", "127.0.0.1:20094:443",
        "--ipv6-prefix", prefix, "--ipv6-address", address, "--map", str(TLS) + ":/run/fleet-tls:ro"]
    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        try:
            wait(lambda: (request(20095, "/health")[1] or {}).get("phone", {}).get("verified") is True, seconds=600)
            wait(lambda: tls_proof(20094, new) is None, seconds=30)
            scene_proof(20095, new, old)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    # The broker terminates this validator; never proceed to promotion.
                    raise RuntimeError("phone validator did not stop") from None
    # A separate GPU VM uses the pre-start renderer snapshot and proves real frames too.
    private_file(TLS / "tls.json", json.dumps(new).encode())
    address = str(ipaddress.ip_network(prefix, strict=False).network_address + 2)
    argv = ["fcvm", "podman", "run", "--name", "factory-renderer-proof", "--kernel-profile", "gpu",
        "--gpu", paths[0].name, "--publish", "127.0.0.1:20099:8080", "--publish", "127.0.0.1:20098:443",
        "--network", "routed", "--ipv6-prefix", prefix, "--ipv6-address", address,
        "--map", str(TLS) + ":/run/fleet-tls:ro", "--env", "TLS_CERT_FILE=/run/fleet-tls/tls.json",
        "--env", "TLS_PORT=443", "localhost/fcvm-renderer:fleet"]
    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        try:
            wait(lambda: (request(20099, "/health")[1] or {}).get("ready") is True, seconds=600)
            tls_proof(20098, new)
            scene_proof(20099, new, old)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                process.wait(timeout=60)


# A published host image's Windows installation is at most this old. build.sh installs again
# once an inherited one passes it, and the agent warns at 150 days and refuses at 170 (or 7 days
# before the evaluation expires), so a host image published today has 120 days of sandboxes.
WINDOWS_PUBLISH_MAX_AGE_DAYS = 30
WINDOWS_REFUSE_AGE_DAYS = 170
WINDOWS_REFUSE_BEFORE_EXPIRY_DAYS = 7


def windows_image_publishable(manifest, now):
    """Refuse an installation too old to publish: older than WINDOWS_PUBLISH_MAX_AGE_DAYS, or one
    whose sandboxes the agent would refuse within the rest of that window."""
    def when(key):
        text = manifest.get(key)
        need(isinstance(text, str) and text, f"the Windows image's manifest has no {key}")
        try:
            t = datetime.datetime.fromisoformat(text.replace("Z", "+00:00"))
        except ValueError:
            raise RuntimeError(f"the Windows image's {key} is not a date: {text!r}") from None
        need(t.tzinfo is not None, f"the Windows image's {key} has no time zone: {text!r}")
        return t
    installed, expires = when("installed_at"), when("eval_expires")
    day = datetime.timedelta(days=1)
    need(now - installed <= WINDOWS_PUBLISH_MAX_AGE_DAYS * day,
         f"the Windows image was installed {installed:%Y-%m-%d}, more than {WINDOWS_PUBLISH_MAX_AGE_DAYS} days ago")
    refused_at = min(installed + WINDOWS_REFUSE_AGE_DAYS * day, expires - WINDOWS_REFUSE_BEFORE_EXPIRY_DAYS * day)
    runway = (WINDOWS_REFUSE_AGE_DAYS - WINDOWS_PUBLISH_MAX_AGE_DAYS) * day
    need(refused_at - now >= runway,
         f"the agent would refuse this Windows image from {refused_at:%Y-%m-%d} (evaluation expires {expires:%Y-%m-%d})")


def windows_proof():
    """A Windows sandbox from the image this build installed boots to a healthy desktop: Remote
    Desktop answers and the guest agent acknowledged its clock (docs/fleet/windows-sandboxes.md)."""
    found = re.search(r"--windows-image (/\S+)", Path("/etc/fcvm-fleet/windows.env").read_text())
    need(found is not None, "windows.env names no Windows image")
    image = Path(found.group(1))
    windows_image_publishable(json.loads((image / "manifest.json").read_text()),
                              datetime.datetime.now(datetime.timezone.utc))
    argv = ["fcvm", "vm", "run", "--name", "factory-windows-proof", "--firmware", str(image / "CLOUDHV.fd"),
        "--disk", str(image / "disk.raw"), "--guest", "windows"]

    def healthy():
        out = subprocess.run(["fcvm", "ls", "--json"], capture_output=True, timeout=30, check=True).stdout
        return any(vm.get("name") == "factory-windows-proof" and vm.get("health_status") == "healthy"
                   for vm in json.loads(out))
    with tempfile.TemporaryFile() as log:
        process = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        try:
            wait(healthy, seconds=600)
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGTERM)
                try:
                    process.wait(timeout=60)
                except subprocess.TimeoutExpired:
                    raise RuntimeError("Windows validator did not stop") from None


# A failing viewer check as the validator reports it: stage-smoke.py's own fields, which carry
# tile ids, mode and family names and its fixed error text, never a URL, host name or token. Any
# value that is not a short plain string is dropped, and at most this many are reported.
VIEWER_FIELDS = ("mode", "tile", "family", "step", "error")
VIEWER_TEXT = re.compile(r"[A-Za-z0-9 :./,()'-]{1,120}")
VIEWER_FAILURES_MAX = 40


def viewer_failures(out):
    """The failing checks in the smoke's result lines under `out`, sanitized; None when no line
    could be read (the check could not run)."""
    found, read = [], False
    for family in ("v4", "v6"):
        path = Path(out) / f"smoke-{family}.jsonl"
        if not path.is_file():
            continue
        for line in path.read_text(errors="replace").splitlines()[:500]:
            try:
                item = json.loads(line)
            except ValueError:
                continue
            if not isinstance(item, dict):
                continue
            read = True
            if item.get("ok") is False or item.get("status") == "failed":
                found.append({k: item[k] for k in VIEWER_FIELDS
                              if isinstance(item.get(k), str) and VIEWER_TEXT.fullmatch(item[k])})
    return found[:VIEWER_FAILURES_MAX] if read else None


def viewer_proof():
    """Every mode of the image, published as the fleet publishes it, answers a viewer over IPv4
    and over IPv6: fleet/tools/viewer-acceptance.sh runs this host's agent under a coordinator on
    loopback with a throwaway CA of its own, and the viewer-path smoke checks every tile through
    the coordinator's names (docs/fleet/ARCHITECTURE.md, "When a mode counts as working").
    Returns the failing checks, empty when it passed."""
    script = AMI.parent / "tools" / "viewer-acceptance.sh"
    need(script.is_file(), "the viewer-path acceptance is missing from the image source")
    with tempfile.TemporaryDirectory(dir="/mnt/fcvm-btrfs") as out:
        # The coordinator's and agent's logs stay on the validator: they name the host's addresses
        # and its launch names. The smoke's result lines do not, and are what the record keeps.
        done = subprocess.run(["bash", str(script), out], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL, env={**os.environ, "FCVM": "/usr/local/bin/fcvm", "KEEP": "1"}, timeout=3600)
        failures = viewer_failures(out)
    if done.returncode == 0:
        need(failures == [], "the viewer-path acceptance passed with failing checks")
        return []
    if not failures:
        return [{"step": "the viewer-path acceptance could not run" if failures is None
                 else "the viewer-path acceptance failed without a failing check"}]
    return failures


CLOUD_INIT_STAGES = ("init-local", "init", "modules-config", "modules-final")


def nic_bound_before_cloud_init(entries, driver, device, cloud_init_local_us):
    """True when the primary NIC's driver logged its probe (`<driver> <device>: ...`) before
    systemd started cloud-init-local (`cloud_init_local_us`, its InactiveExitTimestampMonotonic,
    both on the boot's monotonic clock). The probe comes from this boot's kernel messages in the
    journal (journalctl -o json objects), at the kernel's own timestamp
    (_SOURCE_MONOTONIC_TIMESTAMP; __MONOTONIC_TIMESTAMP, when journald read the message, only
    without it). On generation twelve ENA was a module the kernel loaded after cloud-init-local
    had started (27.8 s against 26.0 s), and on a boot where cloud-init-local looked for a NIC
    first it found none, used DataSourceNone and never ran the user data (ejc3/aws#823). The
    order is checked, not the outcome, so a boot that happened to win the race still fails.
    The start comes from systemd, not from the journal's "Starting" line, which one generation
    eleven boot did not have."""
    need(isinstance(cloud_init_local_us, int) and cloud_init_local_us > 0, "cloud-init-local did not start this boot")
    prefix = driver + " " + device + ":"
    for entry in entries:
        message = entry.get("MESSAGE")
        if entry.get("_TRANSPORT") != "kernel" or not isinstance(message, str) or not message.startswith(prefix):
            continue
        try:
            at = int(entry.get("_SOURCE_MONOTONIC_TIMESTAMP") or entry.get("__MONOTONIC_TIMESTAMP", ""))
        except ValueError:
            continue
        return at < cloud_init_local_us
    raise RuntimeError("the primary NIC's driver logged no probe this boot")


def primary_nic():
    """The driver and PCI device of the interface the default route uses."""
    for line in Path("/proc/net/route").read_text().splitlines()[1:]:
        fields = line.split()
        if len(fields) > 2 and fields[1] == "00000000":
            device = Path("/sys/class/net", fields[0], "device").resolve()
            return Path(device, "driver").resolve().name, device.name
    raise RuntimeError("this boot has no default route")


def imds_user_data():
    token = urllib.request.Request("http://169.254.169.254/latest/api/token", method="PUT",
        headers={"X-aws-ec2-metadata-token-ttl-seconds": "60"})
    with urllib.request.urlopen(token, timeout=5) as response:
        imds = response.read(4096).decode()
    req = urllib.request.Request("http://169.254.169.254/latest/user-data", headers={"X-aws-ec2-metadata-token": imds})
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            return response.read(16 * 1024 * 1024 + 1)
    except urllib.error.HTTPError as error:
        need(error.code == 404, "IMDS refused the user data")
        return b""


def launch_path_proof():
    """This boot took the path a fleet host's boot takes, the one its launch template's user
    data depends on: the NIC's driver was bound before cloud-init-local looked for a NIC,
    cloud-init used EC2's metadata (not DataSourceNone) without an error in any stage, and the
    user data it ran is this instance's. Generation twelve passed every other proof and then,
    launched by the fleet, booted without its user data and ran no agent (ejc3/aws#823)."""
    driver, device = primary_nic()
    entries = []
    for line in command(["journalctl", "-b", "-k", "-o", "json", "--no-pager",
                         "--output-fields=MESSAGE,_TRANSPORT,_SOURCE_MONOTONIC_TIMESTAMP,__MONOTONIC_TIMESTAMP"],
                        timeout=120).splitlines():
        try:
            entries.append(json.loads(line))
        except ValueError:
            continue
    started = command(["systemctl", "show", "cloud-init-local.service", "--property=InactiveExitTimestampMonotonic", "--value"])
    need(started.isdigit(), "cloud-init-local has no start time this boot")
    need(nic_bound_before_cloud_init(entries, driver, device, int(started)),
         f"the NIC driver {driver} bound after cloud-init-local started: a host can boot without its user data")
    command(["cloud-init", "status", "--wait"], timeout=600)
    status = json.loads(Path("/run/cloud-init/status.json").read_text())["v1"]
    source = status.get("datasource") or ""
    need(isinstance(source, str) and source.startswith("DataSourceEc2"), f"cloud-init used {source or 'no datasource'}, not EC2's metadata")
    for stage in CLOUD_INIT_STAGES:
        errors = (status.get(stage) or {}).get("errors")
        need(errors == [], f"cloud-init {stage} reported errors or did not run")
    ran = Path("/var/lib/cloud/instance/user-data.txt").read_bytes()
    need(hashlib.sha256(ran).digest() == hashlib.sha256(imds_user_data()).digest(),
         "the user data cloud-init ran is not this instance's")
    return True


def verify(kind, expected_image, build_arn, test_arn, region, *proofs):
    need(kind in {"host", "tile"}, "invalid validator kind")
    need(set(proofs) <= {"viewer-path"} and ("viewer-path" not in proofs or kind == "host"), "unknown validator proof")
    sanitized()
    guard()
    ordering(kind)
    launch_path_proof()
    if kind == "host":
        guest_rules_proof()
    need(renderer()["image_id"] == expected_image, "validated renderer differs from the paired build")
    old, new = secret(build_arn, region), secret(test_arn, region)
    need(cert_hash(old["cert"]) != cert_hash(new["cert"]) and old["scene_token"] != new["scene_token"],
         "build and validation certificates/tokens are not distinct")
    viewer = None
    if kind == "host":
        store_parts()
        host_proof(new, old)
        windows_proof()
        viewer = viewer_proof() if "viewer-path" in proofs else None
    else:
        wait(lambda: (request(8080, "/health")[1] or {}).get("ready") is True)
        tls_proof(443, new)
        scene_proof(8080, new, old)
    return {**boot(), "guard": True, "frames": True, "launch_path": True, "phone_clone": kind == "host",
            "guest_rules": kind == "host", "windows_sandbox": kind == "host",
            "viewer_path": viewer == [], **({"viewer_failures": viewer} if viewer else {}),
            "tls_rotation": True, "sanitized": True,
            "build_cert_sha256": cert_hash(old["cert"]), "test_cert_sha256": cert_hash(new["cert"])}


# A renders validator's failures as the record keeps them: host-check.py's fixed sentences and the
# agent check's case names, never a URL or a token. An entry that is not such a string is kept as
# RENDERS_UNREADABLE, so the record has one entry for each failure. A verdict is never read from
# this text: each proof decides from its raw result (an exit status, a raw problem or case list).
RENDERS_TEXT = re.compile(r"[A-Za-z0-9 :./,()'_+=-]{1,160}")
RENDERS_UNREADABLE = "a failure whose text the record does not keep"
RENDERS_FAILURES_MAX = 40
RENDERS_UNIT = Path("/etc/systemd/system/fcvm-fleet-renders-agent.service")
# The transient unit the cold boot starts the image's agent unit's words in.
RENDERS_UNIT_CHECK = "fcvm-fleet-renders-unit-check"
# The Starts role's unit, the file its user data writes, and the transient unit the cold boot
# starts its words in.
STARTS_UNIT = Path("/etc/systemd/system/fcvm-fleet-starts-agent.service")
STARTS_AGENT_ENV = "/etc/fcvm-fleet/starts-agent.env"
STARTS_UNIT_CHECK = "fcvm-fleet-starts-unit-check"
# Guards against a hang, none a measure of the demo: its first report follows a base VM's boot and
# snapshot in each of its stores.
STARTS_REPORT_SECONDS = 900
STARTS_BOARD_SECONDS = 300
STARTS_STOP_SECONDS = 180
# The receipts the proof waits for: one for each admission slot of the demo's four stores.
STARTS_RECEIPTS = 128
# renders_agent_check.py's running case (Check.running_cases), in its order: without the frame
# socket (the unit proof, which runs the check itself), and with it (make
# test-fleet-renders-agent, whose renders_bench.sh serves it on a loopback port by default).
AGENT_RUNNING_CASES = ("hello", "renders", "overlay", "stop")
AGENT_CHECK_RUNNING_CASES = ("hello", "renders", "overlay", "frames", "frames-serving", "stop")
# The frame socket's loopback listener in the agent check (renders_bench.sh's FRAMES default).
AGENT_CHECK_FRAMES = "127.0.0.1:28790"


def plain(items):
    return [item if isinstance(item, str) and RENDERS_TEXT.fullmatch(item) and "//" not in item
            else RENDERS_UNREADABLE for item in items][:RENDERS_FAILURES_MAX]


def renders_conf():
    """host-check.py, and the image's renders.conf as host-check.py reads it."""
    spec = importlib.util.spec_from_file_location("renders_host_check", AMI / "renders/host-check.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module, module.read_conf(RENDERS_CONF.read_text())


def renders_record():
    """What the renders build made (host-check.py record), for the factory's manifest."""
    record = json.loads(RENDERS_RECORD.read_text())
    module, conf = renders_conf()
    need(isinstance(record, dict) and set(record) == set(module.RECORD_FIELDS), "the renders build record is malformed")
    need(all(re.fullmatch(r"[0-9a-f]{40}", record[k]) for k in ("fcvm_commit", "kitesurf_commit"))
         and re.fullmatch(r"[0-9a-f]{64}", record["bundle_sha256"])
         and module.RELEASE.fullmatch(record["kernel_release"])
         and record["boot_params"] == conf["RENDERS_BOOT_PARAMS"]
         and record["hugepages"] == int(conf["RENDERS_HUGEPAGES"]), "the renders build record is malformed")
    return record


def renders_host_proof():
    """(passed, problems): host-check.py host on this boot. It passed only when it exited 0 and
    its result says ok with no problem; any other result is a failure, with a problem named."""
    done = subprocess.run(["python3", str(AMI / "renders/host-check.py"), "host"], stdin=subprocess.DEVNULL,
                          capture_output=True, text=True, timeout=3600)
    try:
        result = json.loads(done.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        result = None
    problems = result.get("problems") if isinstance(result, dict) else None
    passed = done.returncode == 0 and isinstance(result, dict) and result.get("ok") is True and problems == []
    if passed:
        return True, []
    if not isinstance(problems, list) or not problems:
        problems = ["the renders host check exited " + str(done.returncode) + " without a problem it could name"]
    return False, problems


def agent_check_cases(check_py):
    """Every case name `make test-fleet-renders-agent` runs with its defaults (CASES unset): the
    running case's, a stop at each hold stage, a kill at each stage. The stage lists are the
    check's own defaults, read from its parser (renders_bench.sh hands it the same)."""
    spec = importlib.util.spec_from_file_location("renders_agent_check", check_py)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    opts = module.parse(["--unit", "u", "--status", "s", "--teardown", "t", "--run-dir", "r", "--pages", "1", "--", "x"])
    kills = []
    for entry in filter(None, opts.stages.split(",")):
        stage, _, signame = entry.partition(":")
        kills.append(f"kill:{stage}:{signame or 'KILL'}")
    return [*AGENT_CHECK_RUNNING_CASES, *("stop:" + s for s in filter(None, opts.hold_stages.split(","))), *kills]


def check_verdict(code, path, expected):
    """(passed, failures) of an agent check that exited `code` and wrote its record at `path`:
    passed only with a clean exit, a record whose cases are exactly `expected`, and nothing
    failed. A missing or unreadable record is a failure."""
    try:
        record = json.loads(Path(path).read_text())
    except (OSError, ValueError):
        record = None
    rows = record.get("rows") if isinstance(record, dict) else None
    failed = record.get("failed") if isinstance(record, dict) else None
    if not isinstance(rows, list) or not isinstance(failed, list):
        return False, ["the agent check wrote no readable record (exit " + str(code) + ")"]
    names = [row.get("case") if isinstance(row, dict) else None for row in rows]
    failures = [case if isinstance(case, str) else repr(case) for case in failed]
    failures += ["the agent check did not run " + name for name in expected if name not in names]
    failures += ["the agent check ran a case it does not define" for name in names if name not in expected]
    if code != 0 and not failures:
        failures.append("the agent check exited " + str(code))
    passed = code == 0 and failed == [] and names == list(expected)
    if not passed and not failures:
        failures.append("the agent check's cases are not its own list in order")
    return passed, failures


def renders_agent_proof():
    """(passed, failures): pages mode on this image under its agent, with the coordinator played by
    the host check (make test-fleet-renders-agent: hello, renders on both sides, an overlay, stops
    while rendering and while held, SIGKILL at every stage, each with nothing left). Run as the
    build user, the agent's user, from the image's own checkout, every case."""
    _, conf = renders_conf()
    user, uid = conf["RENDERS_USER"], conf["RENDERS_UID"]
    expected = agent_check_cases(Path(conf["RENDERS_SRC"], "bench/chromium/renders_agent_check.py"))
    with tempfile.TemporaryDirectory(dir="/mnt/fcvm-btrfs") as out:
        os.chown(out, int(uid), int(uid))
        check = out + "/check"
        # The check's own log names the run's paths and processes; it stays on the validator.
        done = subprocess.run(["runuser", "-u", conf["RENDERS_USER"], "--", "env", "HOME=/home/" + user,
                               "XDG_RUNTIME_DIR=/run/user/" + uid, "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
                               "make", "-C", conf["RENDERS_SRC"], "test-fleet-renders-agent", "OUT=" + check,
                               "FCVM=/usr/local/bin/fcvm", "TAG=" + conf["RENDERS_SNAPSHOT_TAG"],
                               "KITESURF=" + conf["RENDERS_KITESURF"], "DIST=" + conf["RENDERS_DIST"],
                               "MAX_FCVM=" + conf["RENDERS_CHECK_MAX_FCVM"], "MAX_ENGINES=" + conf["RENDERS_CHECK_MAX_ENGINES"]],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5400)
        return check_verdict(done.returncode, check + ".agent-check.json", expected)


def unit_command(unit_text, agent_env, name, installed_env="/etc/fcvm-fleet/agent.env"):
    """The installed agent unit as a transient unit `name` on the caller's pipes: every setting of
    its [Service] section as a property, `installed_env` (the user data's file) replaced by
    `agent_env`, and its ExecStart's words, which systemd-run expands from the environment files as
    the unit's ExecStart is."""
    service = unit_text.split("[Service]\n", 1)[1].split("\n[", 1)[0]
    props, command = [], None
    for line in service.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        key, value = (part.strip() for part in line.split("=", 1))
        if key == "ExecStart":
            command = value.split()
            continue
        if key == "EnvironmentFile" and value == installed_env:
            value = agent_env
        props += ["-p", key + "=" + value]
    need(command, "the agent unit has no ExecStart")
    # Last, so it replaces the unit's Restart=: an agent that crashes at its start and comes up
    # on a restart must fail the proof, not pass it.
    props += ["-p", "Restart=no"]
    return ["systemd-run", "--unit", name, "--collect", "--quiet", "--pipe", *props, *command]


def unit_fcvm_paths(unit_text):
    """fcvm's state and data directories as the agent unit's fcvm resolves them: the unit's
    ExecStart binary asked `paths --json` with the unit's own Environment= settings and nothing
    else, as bench/chromium/renders_bench.sh asks its unit's fcvm (load_fcvm_paths). Neither
    directory is built from the other here. A call that fails, or an answer without an absolute
    state_dir and data_dir, is an error: a census of an empty path counts nothing."""
    service = unit_text.split("[Service]\n", 1)[1].split("\n[", 1)[0]
    env, binary = {}, None
    for line in service.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        key, value = (part.strip() for part in line.split("=", 1))
        if key == "Environment":
            env.update(word.split("=", 1) for word in value.split() if "=" in word)
        elif key == "ExecStart":
            binary = value.split()[0]
    need(binary, "the agent unit has no ExecStart")
    done = subprocess.run([binary, "paths", "--json"], stdin=subprocess.DEVNULL, capture_output=True,
                          text=True, env=env, timeout=120)
    need(done.returncode == 0, f"'{binary} paths --json' failed with status {done.returncode}")
    try:
        answer = json.loads(done.stdout)
    except ValueError:
        answer = None
    need(isinstance(answer, dict), f"'{binary} paths --json' printed no JSON object")
    paths = {key: answer.get(key) for key in ("state_dir", "data_dir")}
    for key, value in paths.items():
        need(isinstance(value, str) and value.startswith("/"), f"'{binary} paths --json' printed no {key}")
    return paths


def unit_census(conf, name, paths):
    """renders_bench.sh census_args for the module the image's renders.env runs, under unit `name`,
    over the directories `paths` holds (unit_fcvm_paths)."""
    out, data = conf["RENDERS_OUT"], paths["data_dir"]
    args = ["--unit", name, "--status", out + ".status.json", "--teardown", out + "/teardown.json",
            "--run-dir", conf["RENDERS_RUN_DIR"], "--state-dir", paths["state_dir"], "--vm-dir", data + "/vm-disks",
            "--runtime-vm-dir", os.path.dirname(paths["state_dir"]) + "/vm",
            "--data-dir", data, "--snapshot-tag", conf["RENDERS_SNAPSHOT_TAG"]]
    for address in ("127.0.0.1", "127.0.0.3"):
        for port in (80, 443):
            args += ["--port", f"{address}:{port}"]
    args += ["--port", "127.0.0.1:53", "--port", AGENT_CHECK_FRAMES]
    args += [arg for n in range(int(conf["RENDERS_MAX_ENGINES"])) for arg in ("--port", f"127.0.0.1:{28800 + n}")]
    return args


def renders_unit_proof():
    """(passed, failures): the image's own agent unit, as the fleet starts it. systemd-analyze
    verify accepts the installed unit, and renders_agent_check.py's running case (hello, renders
    on both sides, an overlay, a stop with nothing left) passes on the unit's own words: its
    [Service] settings and ExecStart, with the image's renders.env (the module at its maxima, its
    CPU sets, the --setup commits, --host-from-imds) and a validation agent.env whose only
    argument is --stdio, the connection the check plays the coordinator on."""
    module, conf = renders_conf()
    failures = []
    verify = subprocess.run(["systemd-analyze", "verify", str(RENDERS_UNIT)], stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=120)
    if verify.returncode != 0:
        failures.append("systemd-analyze verify refused the agent's unit")
    src = Path(conf["RENDERS_SRC"], "bench/chromium")
    urls = module.campaign_urls(src / "corpus_campaign.sh")
    try:
        paths = unit_fcvm_paths(RENDERS_UNIT.read_text())
    except (RuntimeError, OSError, subprocess.SubprocessError):
        return False, failures + ["the agent unit's fcvm did not name its state and data directories"]
    with tempfile.TemporaryDirectory(dir="/mnt/fcvm-btrfs") as tmp:
        env = Path(tmp, "agent.env")
        env.write_text('FLEET_AGENT_ARGS="--stdio"\n')
        env.chmod(0o644)
        Path(tmp).chmod(0o755)
        out = tmp + "/unit-check.json"
        command = unit_command(RENDERS_UNIT.read_text(), str(env), RENDERS_UNIT_CHECK)
        done = subprocess.run(["python3", str(src / "renders_agent_check.py"),
                               *unit_census(conf, RENDERS_UNIT_CHECK, paths),
                               "--pages", str(len(urls.split(","))), "--engines", "--cases", "running",
                               "--log", tmp + "/unit-check.log", "--out", out, "--", *command],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=3600)
        passed, more = check_verdict(done.returncode, out, AGENT_RUNNING_CASES)
    failures += more
    return passed and verify.returncode == 0, failures


def starts_hello_problems(hello):
    """Why this hello is not one of a host that runs only the Starts demo."""
    if hello.get("type") != "hello":
        return ["the Starts agent's first message is no hello"]
    problems = []
    if hello.get("starts_only") is not True:
        problems.append("the hello does not say the host runs only the Starts demo")
    offered = [key for key in ("gpus", "capacity", "phones", "windows", "minecraft", "potato_players", "renders")
               if hello.get(key)]
    if offered:
        problems.append("the Starts-only hello offers " + ", ".join(offered))
    return problems


def stage_smoke():
    spec = importlib.util.spec_from_file_location("stage_smoke", AMI.parent / "coord/stage-smoke.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def starts_receipts(url):
    """The failures of a viewer of the board at `url`, the agent's own listener on this host: the
    viewer smoke's check of a Starts stream (stage-smoke.py prove_starts), for STARTS_RECEIPTS
    verified receipts. The demo launches VMs only while a viewer is connected."""
    smoke = stage_smoke()
    address = urllib.parse.urlsplit(url)
    probe = smoke.Probe("starts", "starts", "v4")
    try:
        # The smoke's client takes wss URLs; this listener is plain, so its opener adds no TLS.
        connection = smoke.Socket(f"wss://127.0.0.1:{address.port}{address.path}",
                                  opener=lambda host, port: socket.create_connection((host, port), timeout=20))
        with connection.s:
            smoke.prove_starts(connection, time.monotonic() + STARTS_BOARD_SECONDS, probe, least=STARTS_RECEIPTS)
    except Exception as error:
        return [f"the Starts board failed at its {probe.step}: {smoke.describe(error) or 'an unexpected error'}"]
    return []


def starts_talk(receive, send, receipts=starts_receipts):
    """The coordinator's side of the Starts agent's connection. `receive(seconds)` gives its next
    message, or None when the connection ended or nothing came. The agent reports the board once
    the demo serves it with the coordinator's admission keys, which come with the scene."""
    hello = receive(STARTS_REPORT_SECONDS)
    if hello is None:
        return ["the Starts agent sent no hello"]
    problems = starts_hello_problems(hello)
    if problems:
        return problems
    send({"type": "scene", "epoch_unix_ms": 0, "image_aspect": 1.0, "camera": [], "time_of_day": 0.0, "words": [],
          "lights": [], "admit_keys": [secrets.token_hex(32)]})
    while (message := receive(STARTS_REPORT_SECONDS)) is not None:
        if message.get("type") == "starts_stopped":
            return ["the Starts demo stopped before it was seen serving"]
        if message.get("type") == "starts":
            url = message.get("stream_url")
            if not isinstance(url, str) or not re.fullmatch(r"ws://[^/]+:\d+/starts/v1", url):
                return ["the Starts report names no address"]
            return receipts(url)
    return ["the Starts agent sent no report that the demo is served"]


def vms_running(proc=Path("/proc")):
    """The Firecracker processes on this host that have not ended, by the name the kernel keeps of
    their binary (the store's firecracker-<profile>-<sha>.bin, cut to 15 characters)."""
    count = 0
    for stat_file in proc.glob("[0-9]*/stat"):
        try:
            name, _, rest = stat_file.read_text().partition("(")[2].rpartition(")")
        except (FileNotFoundError, ProcessLookupError):
            continue
        count += name.startswith("firecracker") and rest.split()[0] not in ("Z", "X")
    return count


def starts_unit_proof():
    """(passed, failures): the image's own Starts unit, as a Starts host starts it.
    systemd-analyze verify accepts the installed unit, and its own words ([Service] settings,
    ExecStart, the image's starts.env, and a validation starts-agent.env whose only argument is
    --stdio) say the hello of a host that runs only the demo, report the board served, and give
    verified receipts of VMs started here, from base snapshots made here; then the agent ends with
    its connection and leaves no VM."""
    verify = subprocess.run(["systemd-analyze", "verify", str(STARTS_UNIT)], stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=120)
    failures = [] if verify.returncode == 0 else ["systemd-analyze verify refused the Starts unit"]
    with tempfile.TemporaryDirectory(dir="/mnt/fcvm-btrfs") as tmp:
        env = Path(tmp, "starts-agent.env")
        env.write_text('FLEET_AGENT_ARGS="--stdio"\n')
        command = unit_command(STARTS_UNIT.read_text(), str(env), STARTS_UNIT_CHECK, STARTS_AGENT_ENV)
        # The agent's log names the host's addresses: it is never returned.
        with open(Path(tmp, "agent.log"), "wb") as log:
            agent = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log)
            messages = queue.Queue()

            def read():
                with agent.stdout:
                    for line in agent.stdout:
                        with contextlib.suppress(ValueError):
                            message = json.loads(line)
                            if isinstance(message, dict):
                                messages.put(message)
                messages.put(None)

            threading.Thread(target=read, daemon=True).start()

            def receive(seconds):
                with contextlib.suppress(queue.Empty):
                    return messages.get(timeout=seconds)

            def send(message):
                with contextlib.suppress(BrokenPipeError):
                    agent.stdin.write(json.dumps(message).encode() + b"\n")
                    agent.stdin.flush()

            try:
                failures += starts_talk(receive, send)
                with contextlib.suppress(BrokenPipeError):
                    agent.stdin.close()
                try:
                    code = agent.wait(timeout=STARTS_STOP_SECONDS)
                    if code != 0:
                        failures.append(f"the Starts agent exited {code} when its connection ended")
                except subprocess.TimeoutExpired:
                    failures.append("the Starts agent did not end with its connection")
            finally:
                if agent.poll() is None:
                    subprocess.run(["systemctl", "stop", STARTS_UNIT_CHECK], stdin=subprocess.DEVNULL,
                                   capture_output=True, timeout=STARTS_STOP_SECONDS)
                    agent.kill()
                    agent.wait()
        # The clones are in cgroups of their own, outside the unit's: each ends with its parent.
        deadline = time.monotonic() + STARTS_STOP_SECONDS
        while (left := vms_running()) and time.monotonic() < deadline:
            time.sleep(0.5)
        if left:
            failures.append(f"the Starts agent left {left} VMs running")
    return not failures, failures


# Proofs a renders validator runs only when asked (the cold boot). The frame server's viewer
# acceptance is added here, and in pipeline.py RENDERS_COLD_PROOFS, once it exists.
RENDERS_PROOFS = ("renders-agent", "renders-unit", "starts-unit")


def verify_renders(*proofs):
    """A renders image's validation boot: the security proofs every image carries, its units up in
    order, the fleet's launch path, the flavor's own check (host-check.py: the -fcvm kernel the
    build installed with the reference's boot line, the pool, /dev/kvm, the units, the pieces),
    and, when asked, the agent check and each role's agent unit's own words. Each verdict is its proof's
    own; the record holds one entry for each failure and their count."""
    need(set(proofs) <= set(RENDERS_PROOFS), "unknown validator proof")
    sanitized()
    guard()
    ordering("renders")
    launch_path_proof()
    result = {**boot(), "guard": True, "sanitized": True, "launch_path": True}
    for name, key, proof, label in (("renders-host", "renders_host", renders_host_proof, "problem"),
                                    ("renders-agent", "renders_agent", renders_agent_proof, "failure"),
                                    ("renders-unit", "renders_unit", renders_unit_proof, "failure"),
                                    ("starts-unit", "starts_unit", starts_unit_proof, "failure")):
        if name != "renders-host" and name not in proofs:
            result[key] = False
            continue
        passed, raw = proof()
        result[key] = passed is True
        result[f"{key}_{label}_count"] = len(raw)
        if raw:
            result[f"{key}_{label}s"] = plain(raw)
    return result


# A renders builder launched from a released renders image (the broker's choice, ejc3/aws
# dispatch.py renders_base_image) already runs fcvm's host kernel with the reference's boot line.
# pipeline.py build_renders skips the security update's reboot and prep's reboot when a reboot
# would boot exactly this boot again: renders-boot-state says whether it would, and
# renders-store-reset does to the store what the reboot did. Why each check, and why the GPU host
# keeps its reboots: fleet/ami/README.md, "The renders track".
#
# The files prep writes that act at boot. A directory stands for every entry beneath it.
RENDERS_BOOT_PATHS = ("etc/systemd/system", "etc/fcvm-fleet", "usr/local/lib/fcvm-fleet",
    "usr/local/sbin/cve-2026-98432-mitigation", "etc/sysctl.d", "etc/modules-load.d", "etc/modprobe.d",
    "etc/udev/rules.d", "etc/security/limits.d", "etc/fuse.conf", "var/lib/systemd/linger")
# The kernel's own files, for the running release R.
RENDERS_KERNEL_FILES = ("boot/vmlinuz-{R}", "boot/initrd.img-{R}", "boot/config-{R}", "boot/System.map-{R}",
                        "lib/modules/{R}/modules.dep", "lib/modules/{R}/modules.builtin")
# GRUB state that makes a boot other than the default's: a one-shot entry, and the initrdless
# boot's fallback (grub.cfg's initrdfail function, /etc/grub.d/01_track_initrdless_boot_fallback).
GRUBENV_ONE_SHOT = ("next_entry", "initrdfail", "initrdless_boot_fallback_triggered")
# What prep writes as GRUB_DEFAULT (renders/build.sh), for the running release.
GRUB_DEFAULT_FORM = "Advanced options for Ubuntu>Ubuntu, with Linux {R}"
# Why a boot is not one a reboot repeats: renders_boot_state's words, pipeline.py's
# RENDERS_BOOT_REASONS.
BOOT_REASONS = ("not-fcvm-kernel", "recorded-kernel", "grub-default", "grub-entry", "grubenv", "grub-written",
                "unreadable")


def grub_default_entry(text):
    """(default, entry text) of grub.cfg: its one assignment of default other than GRUB's
    one-shot `${next_entry}` (which grubenv_one_shot covers), a double-quoted literal path of
    titles, and the one menuentry that path names, through its submenu. None when there is not
    exactly one of each, or any other assignment of default (`set default=0`, `${saved_entry}`)."""
    assigned = re.findall(r'^\s*(?:set\s+)?default=(.*?)\s*$', text, re.M)
    literal = [re.fullmatch(r'"([^"$]*)"', value) for value in assigned if value != '"${next_entry}"']
    if len(literal) != 1 or literal[0] is None:
        return None
    default = literal[0].group(1)
    titles = default.split(">")
    if not all(titles):
        return None
    stack, found, lines = [], [], text.splitlines()
    for index, line in enumerate(lines):
        stripped = line.strip()
        menu = re.match(r"(menuentry|submenu)\s+'([^']*)'.*\{$", stripped)
        if menu:
            stack.append((menu.group(2), index, menu.group(1)))
        elif stripped.endswith("{"):
            stack.append((None, index, "block"))
        elif stripped == "}" and stack:
            title, start, kind = stack.pop()
            path = [item[0] for item in stack if item[2] != "block"] + [title]
            if kind == "menuentry" and path == titles:
                found.append("\n".join(lines[start:index + 1]))
    return (default, found[0]) if len(found) == 1 and not stack else None


# The lines of a menuentry that Ubuntu 24.04's update-grub writes (/etc/grub.d/10_linux, with
# GRUB_FORCE_PARTUUID), apart from its `linux` and `initrd` lines and the initrdfail conditional.
# An entry with any other line is not one this check reads, and a reboot is taken. A wrong
# answer here is not what keeps a bad image out: the build phase's host-check.py boot and the
# three validation boots check the kernel and line the image runs.
GRUB_ENTRY_LINES = re.compile(r"recordfail|load_video|gfxmode \$linux_gfx_mode|insmod [a-z0-9_]+"
                              r"|if \[ x\$grub_platform = xxen \]; then insmod xzio; insmod lzopio; fi"
                              r"|search (--[a-z-]+(=[a-z]+)? )*[0-9A-Fa-f-]+|echo\s+'[^'$]*'|initrdfail")


def boots_this_line(entry, cmdline):
    """Whether the `linux` line GRUB runs for this entry is this boot's command line: the kernel
    GRUB loaded (BOOT_IMAGE) and every argument, in order. With no grubenv state (boot_state
    checks it), Ubuntu's `if [ "${initrdfail}" = 1 ]; then <fallback> else <initrdless> fi` runs
    its else branch. Only the lines update-grub writes are read (GRUB_ENTRY_LINES); any other line
    matches nothing."""
    words = cmdline.split()
    if not words or not words[0].startswith("BOOT_IMAGE="):
        return False
    booted = [words[0].split("=", 1)[1], *words[1:]]
    lines = [line.strip() for line in entry.splitlines()]
    if len(lines) < 2 or not lines[0].startswith("menuentry ") or lines[-1] != "}":
        return False
    branch, runs = None, []
    for stripped in lines[1:-1]:
        if stripped == 'if [ "${initrdfail}" = 1 ]; then' and branch is None:
            branch = "then"
        elif stripped == "else" and branch == "then":
            branch = "else"
        elif stripped == "fi" and branch == "else":
            branch = None
        elif stripped.split()[:1] in (["linux"], ["initrd"]):
            if stripped.split()[0] == "linux" and branch != "then":
                runs.append(stripped.split()[1:])
        elif not GRUB_ENTRY_LINES.fullmatch(stripped):
            return False
    return branch is None and runs == [booted]


def grubenv_one_shot(text):
    """The names in GRUBENV_ONE_SHOT that grubenv sets to anything."""
    values = dict(line.split("=", 1) for line in text.splitlines() if "=" in line and not line.startswith("#"))
    return [name for name in GRUBENV_ONE_SHOT if values.get(name)]


def tree_digest(root, relative, digest):
    """Feed one path of the boot set into digest: every entry, sorted, as its type, mode, link
    target or content. snapd's own units (snap-<name>-<rev>.mount, snap.<name>.<app>.service) are
    left out: snapd writes them when it refreshes a snap, which says nothing about this boot."""
    top = root / relative
    entries = [top]
    if top.is_dir() and not top.is_symlink():
        def fail(error):
            raise error
        for base, dirs, files in os.walk(top, onerror=fail):
            dirs[:] = sorted(name for name in dirs if not name.startswith(("snap-", "snap.")))
            entries += [Path(base, name) for name in dirs]
            entries += [Path(base, name) for name in sorted(files) if not name.startswith(("snap-", "snap."))]
    for path in sorted(entries):
        name = str(path.relative_to(root)).encode()
        if path.is_symlink():
            value = b"L " + os.readlink(path).encode()
        elif path.is_file():
            value = b"F %o " % stat.S_IMODE(path.stat().st_mode) + hashlib.sha256(path.read_bytes()).hexdigest().encode()
        elif path.is_dir():
            value = b"D %o" % stat.S_IMODE(path.stat().st_mode)
        else:
            value = b"-"
        digest.update(name + b"\0" + value + b"\0")


def user_groups(text, user):
    return sorted(line.split(":")[0] for line in text.splitlines()
                  if line.count(":") >= 3 and user in line.split(":")[3].split(","))


def boot_state(root, mode, *, release, boot_id, cmdline, btime, user):
    """Whether a reboot of this builder now would boot this boot again, and a digest of the boot
    set (the default GRUB entry and everything prep writes that acts at boot) to compare across
    prep. `booted` is asked before anything changed the root (the boot as the image made it), and
    adds that grub.cfg was written before this boot started, so its entry is the one GRUB read."""
    need(mode in ("booted", "next"), "unknown boot state mode")
    reasons = []
    digest = hashlib.sha256(b"fcvm-renders-boot-set-v1\0")

    def read(relative):
        path = root / relative
        return path.read_text() if path.is_file() else None

    try:
        module = renders_host_check()
        if not module.RELEASE.fullmatch(release):
            reasons.append("not-fcvm-kernel")
        if (read("etc/fcvm-fleet/renders-kernel") or "").strip() != release:
            reasons.append("recorded-kernel")
        grub = read("boot/grub/grub.cfg") or ""
        entry = grub_default_entry(grub)
        if entry is None or entry[0] != GRUB_DEFAULT_FORM.format(R=release):
            reasons.append("grub-default")
        elif not boots_this_line(entry[1], cmdline):
            reasons.append("grub-entry")
        if grubenv_one_shot(read("boot/grub/grubenv") or ""):
            reasons.append("grubenv")
        if mode == "booted" and (root / "boot/grub/grub.cfg").exists() \
                and (root / "boot/grub/grub.cfg").stat().st_mtime >= btime:
            reasons.append("grub-written")
        digest.update(canonical_json(entry))
        for relative in (*(item.format(R=release) for item in RENDERS_KERNEL_FILES), *RENDERS_BOOT_PATHS):
            tree_digest(root, relative, digest)
        digest.update(canonical_json(user_groups(read("etc/group") or "", user)))
    except Exception:
        reasons.append("unreadable")
    return {"boot_id": boot_id, "reusable": not reasons, "reasons": reasons, "boot_sha256": digest.hexdigest()}


def canonical_json(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode() + b"\0"


def renders_host_check():
    spec = importlib.util.spec_from_file_location("renders_host_check", AMI / "renders/host-check.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def renders_boot_state(mode):
    """boot_state for this builder. Read-only."""
    btime = next(int(line.split()[1]) for line in Path("/proc/stat").read_text().splitlines()
                 if line.startswith("btime "))
    return boot_state(Path("/"), mode, release=os.uname().release, boot_id=boot()["boot_id"],
                      cmdline=Path("/proc/cmdline").read_text(), btime=btime, user="ubuntu")


STORE = Path("/mnt/fcvm-btrfs")
STORE_SCRIPT = Path("/usr/local/lib/fcvm-fleet/store.sh")


def mounts_of(text, path):
    """The st_dev (major:minor) of each mount at path in one mountinfo."""
    return [line.split()[2] for line in text.splitlines() if len(line.split()) > 4 and line.split()[4] == path]


def store_fsid(proc, statvfs):
    """The store's filesystem id (statfs f_fsid; btrfs derives it from the fsid mkfs.btrfs picks),
    read only once mountinfo shows one local btrfs mount there: a statfs never reaches a mount
    that could block. A device number is no identity: Linux gives a new filesystem the lowest
    free anonymous number, often the one the old store had."""
    lines = [line.split() for line in (proc / "self/mountinfo").read_text().splitlines()]
    here = [fields for fields in lines if len(fields) > 4 and fields[4] == str(STORE)]
    need(len(here) == 1 and "-" in here[0] and here[0][here[0].index("-") + 1:][:1] == ["btrfs"],
         "the store is not one btrfs mount")
    return statvfs(str(STORE)).f_fsid


def superblock_held(device, proc=Path("/proc")):
    """Whether any process's mount namespace still has the superblock device (a rootless podman
    namespace copied the store's mount, say): an unmount here leaves it alive there, and a format
    under it would be written over by it."""
    for entry in proc.iterdir():
        if not entry.name.isdigit():
            continue
        try:
            text = (entry / "mountinfo").read_text()
        except (FileNotFoundError, ProcessLookupError):
            continue
        if any(line.split()[2] == device for line in text.splitlines() if len(line.split()) > 2):
            return True
    return False


def renders_store_reset(run=subprocess.run, proc=Path("/proc"), statvfs=os.statvfs):
    """What the reboot after prep does to the store: the instance-store NVMe formatted and the
    store restored by store.sh from where store.env says, as fcvm-fleet-store.service does at boot.
    Nothing is formatted while anything holds the old store: the unmount fails while a file on it
    is open, and the format is refused while the store is still mounted here or any mount
    namespace still has it. The store after is a new filesystem (store.sh exits 0 on a store
    already mounted). pipeline.py reboots instead of any failure."""
    def mounted():
        return mounts_of((proc / "self/mountinfo").read_text(), str(STORE))

    def step(args, seconds):
        done = run(args, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                   timeout=seconds)
        need(done.returncode == 0, "the store could not be reset")

    devices = mounted()
    need(len(devices) == 1, "the store is not one mount")
    before = store_fsid(proc, statvfs)
    step(["umount", str(STORE)], 120)
    need(not mounted() and not superblock_held(devices[0], proc), "the old store is still mounted")
    step([str(STORE_SCRIPT)], 1800)
    need(store_fsid(proc, statvfs) != before, "the store was not restored on a new filesystem")
    return {"store": "reset"}


def main():
    actions = {"boot": boot, "renderer": renderer, "export-renderer": export_renderer,
        "export-store": export_store, "export-diagnostics": export_diagnostics,
        "export-steps": export_steps, "tile-tls": tile_tls, "tile-ready": tile_ready,
        "seal": seal, "verify": verify, "verify-renders": verify_renders, "renders-record": renders_record,
        "renders-boot-state": renders_boot_state, "renders-store-reset": renders_store_reset}
    try:
        need(len(sys.argv) >= 2 and sys.argv[1] in actions, "unknown image operation")
        result = actions[sys.argv[1]](*sys.argv[2:])
        print(json.dumps(result, sort_keys=True))
    except BaseException:
        # Exception payloads from AWS/subprocesses can contain headers or secret values.
        print("isolated image operation failed", file=sys.stderr)
        raise SystemExit(1) from None


if __name__ == "__main__":
    main()
