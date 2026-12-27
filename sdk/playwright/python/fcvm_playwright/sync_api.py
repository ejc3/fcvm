"""`playwright.sync_api`, with each launched browser in a microVM of its own."""

from playwright import sync_api as _api
from playwright.sync_api import *  # noqa: F401,F403

from ._vm import Vm, refuse


def _in_vm(browser_type, vms):
    def launch(**options):
        vm = Vm(browser_type.name, options)
        vms.add(vm)
        try:
            vm.wait()
            browser = browser_type.connect(vm.endpoint, **vm.connect)
        except BaseException:
            vms.discard(vm)
            vm.stop()
            raise
        browser.on("disconnected", lambda _: vm.end())
        close = browser.close

        def close_both(**given):
            try:
                close(**given)
            finally:
                vms.discard(vm)
                vm.stop()

        browser.close = close_both
        return browser

    browser_type.launch = launch
    browser_type.launch_persistent_context = lambda *_, **__: refuse("launch_persistent_context")


def use_vms(playwright):
    """Make `playwright.chromium.launch()` and its siblings start VMs. They end with it at the latest.
    Returns `playwright`."""
    vms = set()
    for browser_type in (playwright.chromium, playwright.firefox, playwright.webkit):
        _in_vm(browser_type, vms)
    stop = playwright.stop

    def stop_all():
        try:
            stop()
        finally:
            for vm in list(vms):
                vm.stop()

    playwright.stop = stop_all
    return playwright


class _Manager:
    def __init__(self):
        self._manager = _api.sync_playwright()

    def __enter__(self):
        self._playwright = use_vms(self._manager.__enter__())
        return self._playwright

    def __exit__(self, *error):
        self._playwright.stop()

    start = __enter__


def sync_playwright():
    return _Manager()
