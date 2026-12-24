"""What a Linux client in Drive reports about the keyboard, and what the gate
makes of it: Return in a terminal runs a command, so it asks, and a modifier
the client let go of no longer counts as held."""

import asyncio
import json

import pytest

from freefall.commands import parse_line
from freefall.decide.fake import FakeDecider
from freefall.server.dispatch import WireGate, _still_held

from brain_host import as_brain_host
from test_background_recovery import planner
from test_server import client, send


async def drive(monkeypatch, turns, held, focus, fails=()):
    """The lines the client ran, the questions (each answered no) and what the
    session thinks is held at the end; the client reports failure for `fails`."""
    monkeypatch.setenv("FREEFALL_FAKE_ANSWERS", json.dumps({"risk": 0, "step_done": 1.0}))
    planner(monkeypatch, turns, [])
    as_brain_host(monkeypatch, "linux")
    ran, asked = [], []
    async with client("drive", platform="linux", drive_consent=True) as (ws, s):
        s.cfg.provider = "openrouter:test/planner"  # the scripted model runs in dry-run only
        await send(ws, "client.state", held=held, ax_focus=focus)
        await asyncio.sleep(0.05)
        gate = WireGate(s, FakeDecider({"risk": 0}))
        combo = gate.rule_check(parse_line("press w"), frozenset())
        assert (combo is not None and combo.action == "confirm") == bool(held)
        await send(ws, "input.text.append", text="Type a w.")
        async with asyncio.timeout(5):
            while True:
                event = json.loads(await ws.recv())
                kind, data = event["type"], event["data"]
                if kind == "computer.commands":
                    for c in data["cmds"]:
                        r = dict(cmd_id=c["cmd_id"], at=1, ok=c["line"] not in fails)
                        if r["ok"]:
                            ran.append(c["line"])
                        else:
                            r["error"] = "bad_command: could not let go"
                        await send(ws, "computer.command.results", results=[r])
                elif kind == "confirm.request":
                    asked.append(data["summary"])
                    await send(ws, "confirm.reply", confirm_id=data["confirm_id"], approved=False)
                elif kind == "task.updated" and data.get("state") in ("done", "failed", "stopped", "cancelled"):
                    return ran, asked, s.state["held"]


def test_return_in_a_terminal_asks(monkeypatch):
    # The client names a terminal as the field it is, never as "terminal",
    # which the gate does not know and would let pass.
    focus = dict(role="field", title="Terminal")
    ran, asked, _ = asyncio.run(drive(monkeypatch, [["press return", 'done "ran it"']], [], focus))
    assert len(asked) == 1 and asked[0].startswith("press return"), asked
    assert "press return" not in ran


@pytest.mark.parametrize(
    "reported, released, left",
    [
        (["ctrl", "shift"], "control", ["shift"]),
        (["ctrl", "mouse_left"], "mouse", ["ctrl"]),
        (["ctrl", "alt", "mouse_right"], "all", []),
        (["ctrl"], "shift", ["ctrl"]),
        (["rightctrl"], "control", ["rightctrl"]),
        ([], "control", []),
        (None, "control", []),
        ("ctrl", "all", "ctrl"),
        (["ctrl", 5], "control", ["ctrl", 5]),
    ],
)
def test_only_what_was_let_go_is_forgotten(reported, released, left):
    assert _still_held(reported, released) == left


def test_a_plain_key_after_a_release_is_not_a_shortcut(monkeypatch):
    """The client reports what it holds only every second or so. `release
    control` and, in the next turn, `press w` are not Ctrl+W."""
    turns = [["release control"], ["press w", 'done "ok"']]
    focus = dict(role="field", title="Name")
    ran, asked, held = asyncio.run(drive(monkeypatch, turns, ["ctrl"], focus))
    assert (ran[:2], asked, held) == (["release control", "press w"], [], [])


def test_a_release_that_failed_still_counts_as_held(monkeypatch):
    turns = [["release control"], ["press w", 'done "ok"']]
    focus = dict(role="field", title="Name")
    ran, _, held = asyncio.run(drive(monkeypatch, turns, ["ctrl"], focus, fails=["release control"]))
    assert held == ["ctrl"] and "press w" not in ran
