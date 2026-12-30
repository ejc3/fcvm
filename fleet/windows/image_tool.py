#!/usr/bin/env python3
"""Helpers for build-image.sh, kept here so they are tested (test_image.py).

  image_tool.py render TEMPLATE OUT IMAGE_INDEX ADMIN_PASSWORD_FILE SANDBOX_PASSWORD_FILE
      write autounattend.xml from its template: each placeholder must appear exactly once,
      and the passwords are XML-escaped
  image_tool.py setuplog COM2_LOG OUT
      cut the guest's setup log out of what a finish stage wrote to COM2 or to collect
  image_tool.py collect ADDRESS PORT OUT
      take one connection after another until one brings a whole setup log, and write it to OUT
  image_tool.py licensed SETUP_LOG STAGE
      fail unless Windows read "Licensed" at the end of that finish stage
  image_tool.py expiry SETUP_LOG
      print the evaluation's expiry (slmgr /xpr) as an ISO 8601 UTC time
"""
import datetime
import re
import socket
import sys
from xml.sax.saxutils import escape

PLACEHOLDERS = ("@IMAGE_INDEX@", "@ADMIN_PASSWORD@", "@SANDBOX_PASSWORD@")
LOG_START = "===FCVM-SETUP-LOG==="
LOG_END = "===FCVM-SETUP-END==="


def render(template: str, image_index: str, admin_password: str, sandbox_password: str) -> str:
    for key in PLACEHOLDERS:
        n = template.count(key)
        if n != 1:
            raise ValueError(f"{key} appears {n} times in the template; it must appear once")
    if not image_index.isdigit():
        raise ValueError(f"image index {image_index!r} is not a number")
    if admin_password == sandbox_password:
        raise ValueError("the administrator and sandbox passwords must differ")
    return (template.replace("@IMAGE_INDEX@", image_index)
            .replace("@ADMIN_PASSWORD@", escape(admin_password))
            .replace("@SANDBOX_PASSWORD@", escape(sandbox_password)))


def setup_log(com2: bytes) -> str:
    raw = com2.decode("utf-8", "replace")
    if LOG_START not in raw or LOG_END not in raw:
        raise ValueError("the guest wrote no setup log to COM2")
    body = raw.split(LOG_START, 1)[1].split(LOG_END, 1)[0]
    return body.replace("\r", "").replace("\0", "").lstrip("﻿")


def collect(listener: socket.socket) -> bytes:
    while True:
        connection, _ = listener.accept()
        with connection:
            connection.settimeout(30)
            data = b""
            try:
                while chunk := connection.recv(65536):
                    data += chunk
            except OSError:
                continue
        if LOG_END.encode() in data:
            return data


def check_licensed(setup_log_text: str, stage: str) -> None:
    """The last `slmgr /dli` of finish stage `stage`: an earlier stage's answer, on another
    machine or before a restart, says nothing about this one."""
    parts = re.split(r"===FCVM-STAGE (\w+)===", setup_log_text)
    logs = [text for name, text in zip(parts[1::2], parts[2::2]) if name == stage]
    if not logs:
        raise ValueError(f"the setup log has no {stage} stage")
    states = re.findall(r"(?m)^License Status: (.*?)\s*$", logs[-1])
    if not states or states[-1] != "Licensed":
        raise ValueError(f"{stage}: License Status is {states[-1] if states else 'missing'}, not Licensed")


def expiry(setup_log_text: str) -> str:
    """The image's time zone is UTC (autounattend.xml), so slmgr's local time is UTC."""
    found = re.findall(r"will expire (\d+)/(\d+)/(\d+) (\d+):(\d+):(\d+) (AM|PM)", setup_log_text)
    if not found:
        raise ValueError("no evaluation expiry in the setup log")
    mo, d, y, h, mi, s, ap = found[-1]  # the last boot's
    hour = int(h) % 12 + (12 if ap == "PM" else 0)
    t = datetime.datetime(int(y), int(mo), int(d), hour, int(mi), int(s), tzinfo=datetime.timezone.utc)
    return t.isoformat()


def main(argv):
    if len(argv) == 6 and argv[0] == "render":
        out = render(open(argv[1]).read(), argv[3], open(argv[4]).read(), open(argv[5]).read())
        with open(argv[2], "w") as f:
            f.write(out)
    elif len(argv) == 3 and argv[0] == "setuplog":
        with open(argv[2], "w") as f:
            f.write(setup_log(open(argv[1], "rb").read()))
    elif len(argv) == 4 and argv[0] == "collect":
        with socket.create_server((argv[1], int(argv[2]))) as listener:
            data = collect(listener)
        with open(argv[3], "wb") as f:
            f.write(data)
    elif len(argv) == 3 and argv[0] == "licensed":
        check_licensed(open(argv[1], encoding="utf-8", errors="replace").read(), argv[2])
    elif len(argv) == 2 and argv[0] == "expiry":
        print(expiry(open(argv[1], encoding="utf-8", errors="replace").read()))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except ValueError as e:
        sys.exit(f"image_tool: {e}")
