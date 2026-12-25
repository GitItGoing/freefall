"""Run the brain's host-dependent parts as on one OS, whatever OS runs the tests.

A client only talks to a brain on its own machine (loopback), so a macOS
client's brain always reads key names like a Mac brain and a Windows client's
like a Windows brain. Two things in the brain follow the machine it runs on:
its own OS (platforms.local_platform, the default when a client names none)
and key names (act/keys.py reads "delete" as forward delete on Windows). Tests
of key names set both with `as_brain_host`, so a macOS shortcut test checks
the same thing on a Mac, Linux and Windows runner.
"""

from __future__ import annotations

import types

# What sys.platform says on each OS the brain runs on.
SYS_PLATFORM = {"macos": "darwin", "windows": "win32", "linux": "linux"}


def as_brain_host(monkeypatch, platform: str) -> None:
    """Make the brain read key names and its own OS as on `platform`."""
    import freefall.act.keys as keys
    import freefall.platforms as platforms

    name = SYS_PLATFORM[platform]
    own = "windows" if name == "win32" else "macos"  # as platforms.local_platform decides
    monkeypatch.setattr(keys, "sys", types.SimpleNamespace(platform=name))
    monkeypatch.setattr(platforms, "local_platform", lambda: own)
