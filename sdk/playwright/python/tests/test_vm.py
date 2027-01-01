"""Needs KVM, `fcvm` (or FCVM_BIN) after `fcvm setup`, and the network the first time."""

import asyncio
import http.server
import json
import os
import signal
import subprocess
import sys
import threading
import uuid

import pytest

from fcvm_playwright.async_api import async_playwright
from fcvm_playwright.sync_api import Error, expect, sync_playwright


class Hello(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("content-type", "text/html")
        self.end_headers()
        self.wfile.write(f"<h1>{self.path}</h1>".encode())

    def log_message(self, *_):
        pass


@pytest.fixture(scope="module")
def port():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hello)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server.server_port
    server.shutdown()


def vms():
    listed = subprocess.run([os.environ.get("FCVM_BIN", "fcvm"), "ls", "--json"], capture_output=True, check=True)
    return {vm["name"] for vm in json.loads(listed.stdout) if vm["name"].startswith("playwright-")}


def test_sync(port):
    with sync_playwright() as p:
        browser = p.chromium.launch(fcvm={"localhost": [port]}, args=[], slow_mo=1)
        page = browser.new_page()
        page.goto(f"http://localhost:{port}/sync")
        expect(page.get_by_role("heading")).to_have_text("/sync")
        assert page.screenshot()[1:4] == b"PNG"
        browser.close()
        assert not browser.is_connected()


def test_async(port):
    async def run():
        async with async_playwright() as p:
            async def one(path):
                browser = await p.chromium.launch(fcvm={"localhost": [port]})
                page = await browser.new_page()
                await page.goto(f"http://localhost:{port}/{path}")
                text = await page.inner_text("h1")
                await browser.close()
                return text

            return await asyncio.gather(one("a"), one("b"))

    assert asyncio.run(run()) == ["/a", "/b"]


def test_a_vm_ends_with_a_process_that_was_killed():
    before = vms()
    script = (
        "from fcvm_playwright.sync_api import sync_playwright\n"
        "p = sync_playwright().start(); b = p.chromium.launch()\n"
        "print('up', flush=True); input()\n"
    )
    user = subprocess.Popen([sys.executable, "-c", script], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    assert user.stdout.readline() == b"up\n"
    mine = vms() - before
    assert mine
    pids = [vm["pid"] for vm in json.loads(subprocess.run(
        [os.environ.get("FCVM_BIN", "fcvm"), "ls", "--json"], capture_output=True, check=True).stdout) if vm["name"] in mine]
    watch = subprocess.Popen(["tail", *[f"--pid={pid}" for pid in pids], "-f", "/dev/null"])
    os.kill(user.pid, signal.SIGKILL)
    user.wait()
    watch.wait(timeout=60)
    assert not mine & vms()


def test_what_a_vm_cannot_do_is_refused():
    with sync_playwright() as p:
        with pytest.raises(Error, match="no window"):
            p.chromium.launch(headless=False)
        with pytest.raises(Error, match="executablePath"):
            p.chromium.launch(executable_path="/bin/true")
        with pytest.raises(Error, match="not supported"):
            p.chromium.launch_persistent_context("/tmp/x")


def gone(names, timeout=30):
    """Waits for the processes of these VMs."""
    listed = subprocess.run([os.environ.get("FCVM_BIN", "fcvm"), "ls", "--json"], capture_output=True, check=True)
    pids = [vm["pid"] for vm in json.loads(listed.stdout) if vm["name"] in names]
    if pids:
        subprocess.run(["tail", *[f"--pid={pid}" for pid in pids], "-f", "/dev/null"], timeout=timeout, check=True)


def test_vms_end_with_playwright():
    before = vms()
    with sync_playwright() as p:
        left = p.chromium.launch()
        mine = vms() - before
        assert mine
    gone(mine)
    p = sync_playwright().start()
    left = p.chromium.launch()
    mine = vms() - before
    p.stop()
    gone(mine)

    async def run():
        async with async_playwright() as p:
            browser = await p.chromium.launch()
            return browser, vms() - before

    left, mine = asyncio.run(run())
    assert mine
    gone(mine)
    assert left is not None


def test_options_are_not_among_the_arguments():
    proxy = {"server": "http://127.0.0.1:9", "username": "example", "password": "example-password"}
    with sync_playwright() as p:
        browser = p.chromium.launch(proxy=proxy)
        for name in filter(str.isdigit, os.listdir("/proc")):
            try:
                with open(f"/proc/{name}/cmdline", "rb") as line:
                    assert b"example-password" not in line.read()
            except (FileNotFoundError, ProcessLookupError):
                pass
        browser.close()


def test_a_launch_that_is_cancelled_leaves_no_vm(tmp_path, monkeypatch):
    # Options no snapshot has, so that the launch is still making one when it is cancelled. The cache is this test's own:
    # its lock names the VM, and another suite on this machine may be making snapshots too.
    option = f"--example={uuid.uuid4()}"
    monkeypatch.setenv("XDG_CACHE_HOME", str(tmp_path))
    cache = tmp_path / "fcvm-playwright"

    async def run():
        async with async_playwright() as p:
            launch = asyncio.create_task(p.chromium.launch(args=[option]))
            async with asyncio.timeout(120):
                while True:
                    tags = {lock.name.removesuffix(".json.lock") for lock in cache.glob("*.json.lock")}
                    mine = {name for name in await asyncio.to_thread(vms) if name.split("-prepare-")[0] in tags}
                    if mine:
                        break
                    assert not launch.done(), launch
            launch.cancel()
            with pytest.raises(asyncio.CancelledError):
                await launch
            return mine

    (name,) = asyncio.run(run())
    gone({name}, timeout=120)
    made = cache / f"{name.split('-prepare-')[0]}.json"
    assert not made.exists(), "the VM ran on until its snapshot was made"
