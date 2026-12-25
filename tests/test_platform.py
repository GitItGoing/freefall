"""`platform` in session.create: the planner and instant commands
use ctrl shortcuts for Windows and Linux clients, cmd for macOS."""

import asyncio
import json
from types import SimpleNamespace

import pytest

from brain_host import as_brain_host
from ws_test_server import socket_dir, ws_connection

from freefall import instant, platforms
from freefall.brain.prompt import GUIDE_PROMPT, system_prompt
from freefall.config import Config
from freefall.server import Hub
from test_server import frame, send, until


@pytest.mark.parametrize("platform", ["windows", "linux"])
def test_pc_prompts_use_ctrl_shortcuts(platform):
    p = system_prompt(platform=platform)
    assert f"the user's {platform.capitalize()} computer" in p
    assert "cmd" not in p and "macOS" not in p
    assert "p ctrls" in p and "Shortcuts use ctrl." in p
    assert "pu(QUESTION)" in p
    guide = system_prompt(platform=platform, guide=True)
    assert "their Mac" not in guide and "computer" in guide


def test_macos_prompt_and_the_fallback_to_the_brains_own_os(monkeypatch):
    mac = system_prompt(platform="macos")
    assert "the user's macOS computer" in mac and "p cmds" in mac and "ctrl" not in mac
    assert system_prompt(guide=True, platform="macos") == GUIDE_PROMPT
    with pytest.raises(ValueError):
        system_prompt(platform="amiga")
    # No platform named (older clients): the brain's own OS, as before.
    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="darwin"))
    assert system_prompt() == mac
    monkeypatch.setattr(platforms, "sys", SimpleNamespace(platform="win32"))
    assert system_prompt() == system_prompt(platform="windows")
    # The norm1000 rewrite still applies on top.
    assert "0-1000 grid" in system_prompt("norm1000", platform="windows")


def test_instant_zoom_uses_ctrl_off_macos():
    assert instant.match("zoom in", platform="macos").keys == ("cmd", "=")
    assert instant.match("zoom in", platform="windows").keys == ("control", "=")
    assert instant.match("zoom out", platform="linux").keys == ("control", "-")
    assert instant.match("next tab", platform="windows").keys == ("control", "tab")


def test_a_windows_session_plans_ctrl_end_to_end(monkeypatch):
    as_brain_host(monkeypatch, "windows")

    async def run():
        hub = Hub(Config(provider="fake", decider="fake", stt="fake:search"))
        with socket_dir() as tmp:
            async with ws_connection(hub.websocket, tmp + "/ws") as ws:
                await send(ws, "session.create", mode="dry-run", modes=["dry-run"], platform="windows")
                await until(ws, "session.created", brain="freefall/0.2")
                await ws.send(frame())
                await send(ws, "media.frame.meta", seq=17, display=1)
                s = next(iter(hub.sessions))
                await s.ring.wait_first()
                await send(ws, "input.text.append", text="zoom in")
                async with asyncio.timeout(5):
                    while True:
                        event = json.loads(await ws.recv())
                        if event["type"] == "computer.commands":
                            return [c["line"] for c in event["data"]["cmds"]]

    lines = asyncio.run(run())
    assert lines == ["press control+="], lines
