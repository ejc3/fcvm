"""`playwright.sync_api`, with each launched browser in a microVM of its own."""

from playwright import sync_api as _api
from playwright.sync_api import *  # noqa: F401,F403

from ._vm import Vm, refuse


def _in_vm(browser_type):
    def launch(**options):
        vm = Vm(browser_type.name, options)
        try:
            browser = browser_type.connect(vm.endpoint, **vm.connect)
        except BaseException:
            vm.stop()
            raise
        close = browser.close

        def close_both(**given):
            try:
                close(**given)
            finally:
                vm.stop()

        browser.close = close_both
        return browser

    browser_type.launch = launch
    browser_type.launch_persistent_context = lambda *_, **__: refuse("launch_persistent_context")


def use_vms(playwright):
    """Make `playwright.chromium.launch()` and its siblings start VMs. Returns `playwright`."""
    for browser_type in (playwright.chromium, playwright.firefox, playwright.webkit):
        _in_vm(browser_type)
    return playwright


class _Manager:
    def __init__(self):
        self._manager = _api.sync_playwright()

    def __enter__(self):
        return use_vms(self._manager.__enter__())

    def __exit__(self, *error):
        return self._manager.__exit__(*error)

    start = __enter__


def sync_playwright():
    return _Manager()
