"""Playwright whose browsers each run in a microVM of their own."""

from ._vm import prepare

__all__ = ["prepare"]
