#!/usr/bin/env python3
"""Tests for the Windows image build's inputs and helpers (no Windows, no QEMU needed).

    python3 -B fleet/windows/test_image.py
"""
import hashlib
import http.server
import os
import pathlib
import re
import socket
import subprocess
import sys
import tempfile
import threading
import unittest
import xml.etree.ElementTree as ET

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
import image_tool  # noqa: E402

NS = "{urn:schemas-microsoft-com:unattend}"


def read(*p):
    with open(os.path.join(*p), encoding="utf-8") as f:
        return f.read()


def stages():
    """fcvm-finish.ps1's stages by name."""
    finish = read(HERE, "fcvm-finish.ps1")
    return {name: body for name, body in re.findall(r"(?ms)^  '(\w+)' \{\n(.*?)^  \}\n", finish)}


class Render(unittest.TestCase):
    def test_template_renders_to_xml_with_the_index_and_an_escaped_password(self):
        out = image_tool.render(read(HERE, "autounattend.xml.in"), "4", "a<b&c", "s>x")
        root = ET.fromstring(out)
        values = [e.text for e in root.iter(NS + "Value")]
        self.assertIn("4", values)
        self.assertIn("a<b&c", values)
        self.assertIn("s>x", values)
        names = [e.text for e in root.iter(NS + "Name")]
        self.assertIn("sandbox", names)
        groups = [e.text for e in root.iter(NS + "Group")]
        self.assertEqual(groups, ["Users;Remote Desktop Users"], "sandbox must be in no administrative group")
        computer = [e.text for e in root.iter(NS + "ComputerName")]
        self.assertNotIn("sandbox", [c.lower() for c in computer], "a user name may not equal the computer name")
        self.assertNotIn("@", "".join(v for v in values if v))

    def test_a_placeholder_twice_or_missing_is_refused(self):
        t = read(HERE, "autounattend.xml.in")
        with self.assertRaisesRegex(ValueError, "@ADMIN_PASSWORD@ appears 2 times"):
            image_tool.render(t + "@ADMIN_PASSWORD@", "4", "x", "y")
        with self.assertRaisesRegex(ValueError, "@IMAGE_INDEX@ appears 0 times"):
            image_tool.render(t.replace("@IMAGE_INDEX@", "4"), "4", "x", "y")
        with self.assertRaisesRegex(ValueError, "not a number"):
            image_tool.render(t, "4; rm", "x", "y")
        with self.assertRaisesRegex(ValueError, "must differ"):
            image_tool.render(t, "4", "same", "same")


class SetupLog(unittest.TestCase):
    SAMPLE = (
        "Activating Windows(R), ServerDatacenterEval edition ...\r\n"
        "Product activated successfully.\r\n"
        "Windows(R), ServerDatacenterEval edition:\r\n"
        "    Timebased activation will expire 5/6/2027 5:45:50 PM\r\n"
    )

    def test_the_log_between_the_markers_is_kept_and_the_rest_dropped(self):
        com2 = ("boot noise\n" + image_tool.LOG_START + "\n﻿" + self.SAMPLE + "\n" + image_tool.LOG_END + "\ntrailing").encode()
        log = image_tool.setup_log(com2)
        self.assertIn("Product activated successfully.", log)
        self.assertNotIn("boot noise", log)
        self.assertNotIn("trailing", log)
        self.assertNotIn("\r", log)

    def test_no_markers_is_an_error(self):
        with self.assertRaisesRegex(ValueError, "no setup log"):
            image_tool.setup_log(b"only boot noise")

    def test_the_expiry_is_read_as_utc_on_a_24_hour_clock(self):
        self.assertEqual(image_tool.expiry(self.SAMPLE), "2027-05-06T17:45:50+00:00")
        self.assertEqual(image_tool.expiry("will expire 12/1/2027 12:05:00 AM"), "2027-12-01T00:05:00+00:00")
        self.assertEqual(image_tool.expiry("will expire 12/1/2027 12:05:00 PM"), "2027-12-01T12:05:00+00:00")
        with self.assertRaisesRegex(ValueError, "no evaluation expiry"):
            image_tool.expiry("License Status: Licensed")


class Activation(unittest.TestCase):
    """Windows binds the activation to the machine it is done on. Done in QEMU, it read Licensed
    there, "Initial grace period" in a sandbox, and expired 10 days later (#3211)."""

    @staticmethod
    def log(**states):
        return "".join(f"===FCVM-STAGE {stage}=== 2026-12-30T12:00:00\nLicense Status: {state}\n    Timebased activation will expire "
                       f"6/28/2027 {hour}:00:00 PM\n" for hour, (stage, state) in enumerate(states.items(), 1))

    def test_each_stage_is_judged_by_its_own_answer(self):
        image_tool.check_licensed(self.log(activate="Licensed", check="Licensed"), "check")
        with self.assertRaisesRegex(ValueError, "check: License Status is Initial grace period"):
            image_tool.check_licensed(self.log(activate="Licensed", check="Initial grace period"), "check")
        with self.assertRaisesRegex(ValueError, "no check stage"):
            image_tool.check_licensed(self.log(activate="Licensed"), "check")
        with self.assertRaisesRegex(ValueError, "missing"):
            image_tool.check_licensed("===FCVM-STAGE check===\n", "check")

    def test_the_expiry_is_the_last_boots(self):
        self.assertEqual(image_tool.expiry(self.log(activate="Licensed", check="Licensed")), "2027-06-28T14:00:00+00:00")

    def test_only_the_activate_stage_activates(self):
        found = stages()
        self.assertEqual(list(found), ["install", "activate", "check"])
        self.assertNotIn("/ato", read(HERE, "fcvm-setup.ps1") + found["install"] + found["check"])
        self.assertIn("Slmgr /ato", found["activate"])
        self.assertLess(found["activate"].index("Slmgr /ato"), found["activate"].index("-DefaultOutboundAction Block"))
        for stage in ("activate", "check"):
            self.assertIn("Slmgr /dli", found[stage])
        self.assertIn("Unregister-ScheduledTask -TaskName fcvm-finish", found["check"])

    def test_the_image_boots_as_a_sandbox_does_and_must_read_licensed_twice(self):
        script = read(HERE, "activate-image.sh")
        agent = read(ROOT, "src", "fleet", "agent", "windows.rs")
        for shell, rust in (("CPUS", "CPUS"), ("MEM_MIB", "MEM_MIB")):
            value = re.search(rf'const {rust}: &str = "(\d+)";', agent).group(1)
            self.assertRegex(script, rf"(?m)^{shell}={value}$")
        self.assertIn('"$FCVM" vm run ', script)
        self.assertIn("--guest windows", script)
        steps = [script.index(s) for s in ("\nboot activate\n", 'licensed "$SETUP_LOG" activate ||', "\nboot check\n", 'licensed "$SETUP_LOG" check ||')]
        self.assertEqual(steps, sorted(steps))
        build = read(HERE, "build-image.sh")
        self.assertLess(build.index('activate-image.sh" disk.raw'), build.index("manifest.json\"\n# Two builds"))

    def test_the_report_is_the_first_whole_log(self):
        with socket.create_server(("127.0.0.1", 0)) as listener:
            def send():
                for data in (b"", b"half " + image_tool.LOG_START.encode(), (image_tool.LOG_START + "whole" + image_tool.LOG_END).encode()):
                    with socket.create_connection(listener.getsockname()) as c:
                        c.sendall(data)
            sender = threading.Thread(target=send)
            sender.start()
            self.assertEqual(image_tool.setup_log(image_tool.collect(listener)), "whole")
            sender.join()


class ActivateScript(unittest.TestCase):
    """activate-image.sh with stand-ins for fcvm, pasta and the namespace: each VM exits 0.3 s after
    its start, and its report is written `late` seconds after the start, or never."""
    STUBS = {
        "fcvm": """if [ "$1" = ls ]; then cat "$T/state"; exit; fi
mkdir -p "$T/vm.$$"; echo "disk of $4" > "$T/vm.$$/rootfs.raw"
echo "[{\\"pid\\": $$, \\"holder_pid\\": 1, \\"config\\": {\\"vm_disk_dir\\": \\"$T/vm.$$\\"}}]" > "$T/state"
until [ -n "$(find "$T" -name '*.raw' -links 2)" ]; do sleep 0.05; done
sleep 0.3; rm -rf "$T/vm.$$" """,
        "pasta": "exec sleep 60",
        "nsenter": """while [ "$1" != -- ]; do shift; done; shift
[ "$1" != ip ] || exit 0
[ "$LATE" != never ] || exec sleep 60
sleep "$LATE"; for out; do :; done; stage=$(basename "$out" .report); [ $stage = check ] && state=$CHECK || state=Licensed
printf '===FCVM-SETUP-LOG===\\n===FCVM-STAGE %s===\\nLicense Status: %s\\n===FCVM-SETUP-END===\\n' "$stage" "$state" > "$out" """,
    }

    def run_script(self, late, check="Licensed"):
        with tempfile.TemporaryDirectory() as root:
            for name, body in self.STUBS.items():
                path = pathlib.Path(root, name)
                path.write_text("#!/bin/bash\n" + body + "\n")
                path.chmod(0o755)
            for name in ("disk.img", "fw", "state"):
                pathlib.Path(root, name).write_text("")
            ran = subprocess.run(["bash", os.path.join(HERE, "activate-image.sh"), f"{root}/disk.img", f"{root}/fw", f"{root}/setup.log"],
                                 env={**os.environ, "PATH": f"{root}:{os.environ['PATH']}", "FCVM": f"{root}/fcvm", "T": root,
                                      "LATE": late, "CHECK": check, "WINDOWS_REPORT_DEADLINE_SECS": "3"},
                                 capture_output=True, text=True, timeout=60)
            return ran, pathlib.Path(root, "disk.img").read_text()

    def test_a_report_written_after_the_vm_is_gone_is_waited_for(self):
        ran, disk = self.run_script("1.5")
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertRegex(disk, r"^disk of windows-image-check-")

    def test_a_guest_that_sends_no_report_fails_the_build(self):
        ran, _ = self.run_script("never")
        self.assertEqual(ran.returncode, 1)
        self.assertIn("activate: the guest powered off and sent no report", ran.stderr)

    def test_an_activation_that_does_not_last_fails_the_build(self):
        ran, _ = self.run_script("0", check="Initial grace period")
        self.assertEqual(ran.returncode, 1)
        self.assertIn("the activation did not last to the next boot", ran.stderr)


class Build(unittest.TestCase):
    def test_the_image_id_covers_every_file_the_image_is_built_from(self):
        listed = re.search(r'cd "\$HERE" && sha256sum ([^;]+);', read(HERE, "build-image.sh")).group(1).split()
        built = {f for f in os.listdir(HERE) if f.endswith((".in", ".ps1", ".cmd", ".sh")) or f == "image_tool.py"}
        self.assertEqual(set(listed), built - {"measure-restore.sh"})

    def test_setup_complete_never_reboots_the_machine_itself(self):
        setup = read(HERE, "fcvm-setup.ps1")
        self.assertNotRegex(setup, r"(?m)^\s*(shutdown|Restart-Computer)\b")
        self.assertIn("New-ScheduledTaskTrigger -Once -At (Get-Date).AddMinutes(2)", setup)

    def test_the_build_is_private_and_caches_inputs_by_checksum(self):
        s = read(HERE, "build-image.sh")
        self.assertRegex(s, r"\numask 077\n")
        self.assertNotIn("umask 022", s)
        self.assertIn('f=$SRC/$2-$3', s)
        self.assertIn('OUT_ROOT=$(realpath -m', s)


class Download(unittest.TestCase):
    """The build's fetch, run against a server that resets connections part of the way through."""
    DATA = bytes(range(256)) * 4096

    def fetch(self, resets, checksum=None):
        asked = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                start = int((self.headers.get("Range") or "bytes=0-")[6:].rstrip("-"))
                asked.append(start)
                body = Download.DATA[start:]
                self.send_response(206 if start else 200)
                self.send_header("Content-Length", str(len(body)))
                if start:
                    self.send_header("Content-Range", f"bytes {start}-{len(Download.DATA) - 1}/{len(Download.DATA)}")
                self.end_headers()
                if len(asked) > resets:
                    self.wfile.write(body)
                    return
                self.wfile.write(body[:100000])
                self.wfile.flush()
                self.connection.shutdown(socket.SHUT_WR)
                self.close_connection = True

            def log_message(self, *arguments):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        source = read(HERE, "build-image.sh")
        helpers = "".join(re.search(rf"(?m)^{name}\(\) \{{.*\n", source).group(0) for name in ("say", "die"))
        function = re.search(r"(?ms)^fetch\(\) \{.*?^\}\n", source).group(0)
        with tempfile.TemporaryDirectory() as root:
            script = "set -euo pipefail\nSRC=" + root + "\n" + helpers + function + 'F=$(fetch "$1" "$2" media.iso)\necho "$F"\n'
            ran = subprocess.run(["bash", "-c", script, "fetch", f"http://127.0.0.1:{server.server_port}/media.iso",
                                  checksum or hashlib.sha256(self.DATA).hexdigest()],
                                 env={**{k: v for k, v in os.environ.items() if "proxy" not in k.lower()}, "FETCH_RETRY_SECS": "0"},
                                 capture_output=True, text=True, timeout=60)
            path = ran.stdout.strip()
            data = pathlib.Path(path).read_bytes() if path else None
            return ran, data, asked, os.listdir(root)

    def test_a_reset_download_goes_on_where_it_stopped(self):
        ran, data, asked, _ = self.fetch(resets=2)
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual(data, self.DATA)
        self.assertEqual(asked, [0, 100000, 200000])

    def test_a_download_that_never_ends_is_not_called_a_checksum_mismatch(self):
        ran, data, asked, left = self.fetch(resets=99)
        self.assertEqual((ran.returncode, data, left), (1, None, []))
        self.assertIn("media.iso: the download failed (curl exit ", ran.stderr)
        self.assertNotIn("mismatch", ran.stderr)
        self.assertEqual(len(asked), 5)

    def test_another_file_is_still_refused(self):
        ran, data, _, left = self.fetch(resets=0, checksum="0" * 64)
        self.assertEqual((ran.returncode, data, left), (1, None, []))
        self.assertIn("media.iso: SHA-256 mismatch", ran.stderr)


class Quiet(unittest.TestCase):
    """A restored sandbox's clock jumps forward and Task Scheduler runs every overdue task: the
    .NET native image service took 1.1 cores of a 2-vCPU clone for minutes after each restore."""

    def test_the_build_drains_the_dotnet_queue_and_disables_maintenance(self):
        setup = read(HERE, "fcvm-setup.ps1")
        finish = stages()["install"]
        self.assertIn("executeQueuedItems /silent", finish)
        self.assertIn("foreach ($fw in 'Framework64', 'Framework')", finish)
        self.assertIn("MaintenanceDisabled 1", setup)
        for path in (".NET Framework", "Servicing", "Maintenance", "Defrag", "UpdateOrchestrator"):
            self.assertIn("'\\Microsoft\\Windows\\" + path + "\\'", setup, path)


class Pins(unittest.TestCase):
    def test_every_download_is_pinned_by_sha256(self):
        s = read(HERE, "build-image.sh")
        for name in ("ISO", "VIRTIO", "FW"):
            self.assertRegex(s, rf"\n{name}_URL='https://[^']+'\n")
            self.assertRegex(s, rf"\n{name}_SHA256=[0-9a-f]{{64}}\n")

    def test_no_key_or_password_is_in_the_repository(self):
        for f in os.listdir(HERE):
            if not f.endswith((".in", ".ps1", ".cmd", ".sh", ".xml")):
                continue
            s = read(HERE, f)
            self.assertNotRegex(s, r"<ProductKey>|<Key>[A-Z0-9]{5}-", f)
            for m in re.finditer(r"<Value>([^<]*)</Value>", s):
                self.assertRegex(m.group(1), r"^@[A-Z_]+@$", f"{f}: a literal value in the template")


class AgentAddresses(unittest.TestCase):
    """The guest agent hardcodes fcvm's rootless addressing (src/network/pasta.rs); a change
    there must change the agent, or every sandbox loses its network after a restore."""

    def rust_const(self, name):
        m = re.search(rf'const {name}: &str = "([^"]+)";', read(ROOT, "src", "network", "pasta.rs"))
        self.assertIsNotNone(m, name)
        return m.group(1)

    def test_the_agent_uses_fcvms_guest_gateway_and_namespace_addresses(self):
        agent = read(HERE, "fcvm-agent.ps1")
        self.assertIn(f"-IPAddress {self.rust_const('GUEST_IP')} -PrefixLength 24 -DefaultGateway {self.rust_const('GUEST_GATEWAY')}", agent)
        self.assertIn(f"ConnectAsync('{self.rust_const('NAMESPACE_IP')}'", agent)
        mac = self.rust_const("NAMESPACE_MAC").replace(":", "-")
        self.assertIn(f"-IPAddress {self.rust_const('NAMESPACE_IP')} -LinkLayerAddress {mac} -State Permanent", agent)

    def test_the_agent_acknowledges_every_answer_with_its_generation_and_time(self):
        agent = read(HERE, "fcvm-agent.ps1")
        self.assertIn("ConnectAsync('10.0.2.1', 4600)", agent)
        self.assertIn('"ack $gen $([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())`n"', agent)

    def test_the_agent_retries_the_network_until_the_neighbour_is_pinned(self):
        agent = read(HERE, "fcvm-agent.ps1")
        self.assertIn("do { Net; Start-Sleep -Seconds 1 } until (Get-NetNeighbor -IPAddress 10.0.2.1 | Where-Object State -eq 'Permanent')", agent)
        self.assertNotRegex(agent, r"(?m)^Net$", "a single Net at start gives up when the NIC is not up yet")

    def test_the_agent_parses_only_a_whole_line_with_a_plausible_time(self):
        agent = read(HERE, "fcvm-agent.ps1")
        self.assertIn("$r.ReadLine()", agent)
        m = re.search(r"-match '([^']+)'", agent)
        self.assertIsNotNone(m)
        line = re.compile(m.group(1))
        self.assertTrue(line.match("vm-1a2b 1794074699656"))
        # a partial read, a short time, trailing junk: none may set the clock
        for bad in ("vm-1a2b 1794", "vm-1a2b", "vm-1a2b 1794074699656 x", "a b 1794074699656", ""):
            self.assertFalse(line.match(bad), bad)

    def test_the_guest_firewall_lets_the_agent_reach_the_namespace(self):
        setup = stages()["activate"]
        self.assertIn("Get-NetFirewallRule -Direction Outbound -Action Allow -Enabled True | Disable-NetFirewallRule", setup)
        self.assertIn(f"-Direction Outbound -RemoteAddress {self.rust_const('NAMESPACE_IP')} -Action Allow", setup)
        self.assertIn("-DefaultOutboundAction Block", setup)


if __name__ == "__main__":
    unittest.main(verbosity=2)
