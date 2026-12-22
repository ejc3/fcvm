"""`aws lambda invoke` for the workflows' clients (request.py, release_gate.py).

A call the CLI could not complete is made again after a longer wait than the CLI's own retries
take, which are seconds apart. Callers use it only for actions that are safe to repeat. The logs
are public, so a failure names the exit status and AWS's error code and nothing else: the CLI's
message, and the command itself, can name resources.
"""
import itertools
import json
import os
import re
import subprocess
import sys
import tempfile
import time

# Seconds between attempts: five attempts, 110 s of waiting. A caller with several calls to make can
# pass one list of its own to all of them, which each wait shortens.
WAITS = (5, 15, 30, 60)
ERROR_CODE = re.compile(r"An error occurred \(([A-Za-z0-9]+)\)")
# The gate's largest answer, a status that names 64 instances (ejc3/aws publish.py fleet_placement
# refuses more), is under 2 KB; a rollback answers with counts.
RESPONSE_LIMIT = 65536


def lambda_call(who, name, function, payload, options=(), run=subprocess.run, waits=None, **kwargs):
    """The function's answer. `who` and `name` are what a failure prints for the caller and the
    function; a caller whose function name is not public passes a description."""
    waits = list(WAITS) if waits is None else waits
    with tempfile.TemporaryDirectory() as tmp:
        out = os.path.join(tmp, "response.json")
        command = ["aws", "lambda", "invoke", "--function-name", function, "--cli-binary-format", "raw-in-base64-out",
                   *options, "--payload", json.dumps(payload, separators=(",", ":")), out]
        for attempt in itertools.count(1):
            try:
                result = run(command, capture_output=True, text=True, **kwargs)
            except subprocess.TimeoutExpired as error:
                # Not made again: the caller's limit is already far past a normal answer.
                raise SystemExit(f"{who}: invoking {name} gave no answer in {error.timeout} s") from None
            if result.returncode == 0:
                break
            code = ERROR_CODE.search(result.stderr or "")
            why = f"invoking {name} failed (exit {result.returncode}, {code.group(1) if code else 'no error code'})"
            if not waits:
                raise SystemExit(f"{who}: {why}; attempt {attempt}, no retries left")
            wait = waits.pop(0)
            print(f"{who}: {why}; attempt {attempt}, trying again in {wait} s", file=sys.stderr, flush=True)
            time.sleep(wait)
        meta = json.loads(result.stdout or "{}")
        if meta.get("FunctionError"):
            raise SystemExit(f"{who}: {name} raised {meta['FunctionError']}")
        if os.path.getsize(out) > RESPONSE_LIMIT:
            raise SystemExit(f"{who}: the answer of {name} is over {RESPONSE_LIMIT} bytes")
        with open(out) as handle:
            return json.load(handle)
