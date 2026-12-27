"""`playwright.async_api`, with each launched browser in a microVM of its own."""

import asyncio

from playwright import async_api as _api
from playwright.async_api import *  # noqa: F401,F403

from ._vm import Vm, refuse


def _in_vm(browser_type, vms):
    async def launch(**options):
        vm = Vm(browser_type.name, options)
        vms.add(vm)
        try:
            await asyncio.to_thread(vm.wait)
            browser = await browser_type.connect(vm.endpoint, **vm.connect)
        except BaseException:
            # A cancelled launch leaves its thread in `wait`, which this ends.
            vm.end()
            vms.discard(vm)
            await asyncio.to_thread(vm.stop)
            raise
        browser.on("disconnected", lambda _: vm.end())
        close = browser.close

        async def close_both(**given):
            try:
                await close(**given)
            finally:
                vms.discard(vm)
                await asyncio.to_thread(vm.stop)

        browser.close = close_both
        return browser

    async def persistent(*_, **__):
        refuse("launch_persistent_context")

    browser_type.launch = launch
    browser_type.launch_persistent_context = persistent


def use_vms(playwright):
    """Make `playwright.chromium.launch()` and its siblings start VMs. They end with it at the latest.
    Returns `playwright`."""
    vms = set()
    for browser_type in (playwright.chromium, playwright.firefox, playwright.webkit):
        _in_vm(browser_type, vms)
    stop = playwright.stop

    async def stop_all():
        try:
            await stop()
        finally:
            for vm in list(vms):
                await asyncio.to_thread(vm.stop)

    playwright.stop = stop_all
    return playwright


class _Manager:
    def __init__(self):
        self._manager = _api.async_playwright()

    async def __aenter__(self):
        self._playwright = use_vms(await self._manager.__aenter__())
        return self._playwright

    async def __aexit__(self, *error):
        await self._playwright.stop()

    start = __aenter__


def async_playwright():
    return _Manager()
