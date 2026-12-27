"""`playwright.async_api`, with each launched browser in a microVM of its own."""

import asyncio

from playwright import async_api as _api
from playwright.async_api import *  # noqa: F401,F403

from ._vm import Vm, refuse


def _in_vm(browser_type):
    async def launch(**options):
        vm = await asyncio.to_thread(Vm, browser_type.name, options)
        try:
            browser = await browser_type.connect(vm.endpoint, **vm.connect)
        except BaseException:
            await asyncio.to_thread(vm.stop)
            raise
        close = browser.close

        async def close_both(**given):
            try:
                await close(**given)
            finally:
                await asyncio.to_thread(vm.stop)

        browser.close = close_both
        return browser

    async def persistent(*_, **__):
        refuse("launch_persistent_context")

    browser_type.launch = launch
    browser_type.launch_persistent_context = persistent


def use_vms(playwright):
    """Make `playwright.chromium.launch()` and its siblings start VMs. Returns `playwright`."""
    for browser_type in (playwright.chromium, playwright.firefox, playwright.webkit):
        _in_vm(browser_type)
    return playwright


class _Manager:
    def __init__(self):
        self._manager = _api.async_playwright()

    async def __aenter__(self):
        return use_vms(await self._manager.__aenter__())

    async def __aexit__(self, *error):
        return await self._manager.__aexit__(*error)

    start = __aenter__


def async_playwright():
    return _Manager()
