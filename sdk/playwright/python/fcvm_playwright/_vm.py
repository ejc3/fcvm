"""One VM per `launch`. The work is done by the JavaScript package, on Playwright's own Node."""

import json
import pathlib
import subprocess

import playwright
from playwright._impl._driver import compute_driver_executable
from playwright._repo_version import version

# Python's names for what Playwright calls these on the wire.
_WIRE = {
    "ignore_default_args": "ignoreDefaultArgs",
    "chromium_sandbox": "chromiumSandbox",
    "firefox_user_prefs": "firefoxUserPrefs",
    "slow_mo": "slowMo",
    "executable_path": "executablePath",
    "downloads_path": "downloadsPath",
    "traces_dir": "tracesDir",
    "artifacts_dir": "artifactsDir",
}
_HERE = pathlib.Path(__file__).parent


def _hold_js():
    packed = _HERE / "js" / "hold.js"
    return packed if packed.exists() else _HERE.parents[1] / "js" / "hold.js"


class Vm:
    """A process that holds one VM. The VM ends with it, and it ends when our end of its stdin does."""

    def __init__(self, browser, options, prepare=False):
        given = {_WIRE.get(name, name): value for name, value in options.items() if value is not None}
        ask = {"version": version, "browser": browser, "options": given, "prepare": prepare}
        node = compute_driver_executable()[0]
        self._process = subprocess.Popen(
            [node, str(_hold_js())], stdin=subprocess.PIPE, stdout=subprocess.PIPE
        )
        # Not an argument, which every user of this host can read.
        self._process.stdin.write(json.dumps(ask).encode() + b"\n")
        self._process.stdin.flush()

    def wait(self):
        """Waits for the browser. A VM that is ended meanwhile raises here."""
        try:
            said = self._process.stdout.readline()
        except BaseException:
            self.end()
            raise
        answer = json.loads(said) if said else {"error": "the process that starts the VM ended"}
        if "error" in answer:
            self.stop()
            raise playwright._impl._errors.Error(answer["error"])
        self.endpoint = answer.get("endpoint")
        connect = answer.get("connect", {})
        self.connect = {"timeout": connect.get("timeout"), "slow_mo": connect.get("slowMo")}

    def end(self):
        """Ends the VM and does not wait for that."""
        if not self._process.stdin.closed:
            self._process.stdin.close()

    def stop(self):
        self.end()
        self._process.wait()
        self._process.stdout.close()


def prepare(browser="chromium", **options):
    """Make the snapshot that `launch` with the same options restores, also if there is one."""
    vm = Vm(browser, options, prepare=True)
    vm.wait()
    vm.stop()


def refuse(name):
    raise playwright._impl._errors.Error(
        f"fcvm_playwright: `{name}` is not supported. Use `launch`, or `{name}` from `playwright`."
    )
