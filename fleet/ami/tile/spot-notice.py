#!/usr/bin/python3
"""Wait for this instance's EC2 spot interruption notice and leave it in a file the renderer reads
(SPOT_NOTICE_FILE), whose /health then says `spot_interruption`: the coordinator reads /health once a
second and starts the tile's replacement while this instance still serves (fleet/PROTOCOL.md).

The tile's counterpart of the host agent's src/fleet/agent/spot.rs. It runs on the instance, not
in the renderer's container, and listens on nothing. The file is on a tmpfs, so an instance stopped
by an interruption and started again from the pool begins without it."""
import os, sys, time, urllib.request

BASE = os.environ.get("SPOT_METADATA_URL", "http://169.254.169.254").rstrip("/")
FILE = os.environ.get("SPOT_NOTICE_FILE", "/run/fcvm-fleet-spot/notice")
EVERY = float(os.environ.get("SPOT_POLL_SECONDS", "5"))
# The metadata service is on the link: no proxy from the environment.
OPEN = urllib.request.build_opener(urllib.request.ProxyHandler({})).open


def notice():
    """The notice (IMDSv2), None while there is none (404) or the service does not answer."""
    try:
        with OPEN(urllib.request.Request(BASE + "/latest/api/token", method="PUT",
                                         headers={"X-aws-ec2-metadata-token-ttl-seconds": "300"}), timeout=2) as r:
            token = r.read(4096).decode()
        with OPEN(urllib.request.Request(BASE + "/latest/meta-data/spot/instance-action",
                                         headers={"X-aws-ec2-metadata-token": token}), timeout=2) as r:
            return r.read(4096).decode().strip() or None
    except (OSError, ValueError):
        return None


while (found := notice()) is None:
    time.sleep(EVERY)
with open(FILE + ".tmp", "w") as f:
    f.write(found + "\n")
os.replace(FILE + ".tmp", FILE)
print("spot interruption notice:", found, file=sys.stderr)
