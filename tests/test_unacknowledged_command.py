"""A command the app never acknowledges is unknown, not failed.

The line went out and no `computer.command.results` came back: the click may
have happened. Reporting "failed" invites the planner to repeat an action that
already ran, so the status says it may have run and the run stops for the user.
"""

import asyncio
import json
from contextlib import asynccontextmanager
from unittest.mock import AsyncMock

import pytest

from test_server import client, send

from freefall.config import Config
from freefall.providers.fake import FakeProvider
from freefall.server.session import Session
from freefall.types import Frame


@asynccontextmanager
async def session():
    s = Session(Config(provider="fake", decider="fake"), ws=object())
    s.emit = AsyncMock()
    s.modes = {"dry-run", "background", "drive"}
    s.mode = "drive"
    s.consent = True
    s.ring.push(Frame(b"\xff\xd8jpeg", 64, 40, s.clock.now()))
    try:
        yield s
    finally:
        await s.close()


async def next_error(ws):
    """until() stops at a sent command; here one goes out first."""
    async with asyncio.timeout(5):
        while (event := json.loads(await ws.recv()))["type"] != "error":
            pass
    return event["data"]


@pytest.mark.parametrize(
    ("reply", "status"),
    [
        (None, "sent, no acknowledgement: it may have run"),
        ({"ok": False, "error": "refused by the app"}, "error: refused by the app"),
        ("junk", "error: refused by the app"),
    ],
)
def test_a_click_reports_what_the_app_said(reply, status):
    async def run():
        async with session() as s:

            async def request(*args, **kwargs):
                return reply

            s.request = request
            return await s.call("act", lines=["click 10 10"])

    out = asyncio.run(run())
    assert out == [f"click 10 10 ({status})"]


def test_an_unacknowledged_click_stops_the_run_and_says_it_may_have_run():
    async def run():
        async with session() as s:

            async def request(*args, **kwargs):
                return None

            s.request = request
            out = await s.call("act", lines=["click 10 10", "click 20 20"])
            return out, s

    out, s = asyncio.run(run())
    assert out[0] == "click 10 10 (sent, no acknowledgement: it may have run)"
    assert not any("failed" in line for line in out)
    # The second line never goes out: an action that may have happened ends
    # the run instead of stacking another one on top of it.
    assert len(out) == 1


def test_a_task_that_ends_on_an_unanswered_line_says_it_may_have_run(monkeypatch):
    """The user, and the next request's model, read this: not "failed"."""
    planner = FakeProvider(script=["click 10 10\nclick 20 20\n", 'done "ok"\n'])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)
    monkeypatch.setenv("OPENAI_API_KEY", "made-up")
    sent = []

    async def run():
        async with client("drive", capture="screen", platform="linux", drive_consent=True) as (ws, s):
            s.memory = "made-up note"
            s.cfg.provider = "openai:not-scripted"
            real = s.request

            async def request(key, kind, timeout, **data):
                sent.append(data["cmds"][0]["line"])
                return await real(key, kind, 0.05, **data)  # nobody answers it

            monkeypatch.setattr(s, "request", request)
            await send(ws, "input.text.append", text="Do the job.")
            error = await next_error(ws)
            async with asyncio.timeout(5):
                while not s.history:  # kept once the task has ended
                    await asyncio.sleep(0.01)
            return error["message"], s.history

    message, history = asyncio.run(run())
    assert sent == ["click 10 10"]
    assert "may have run" in message and "failed" not in message
    assert "may have run" in history[0][1] and "failed" not in history[0][1]


def test_an_unanswered_instant_command_says_it_may_have_run():
    async def run():
        async with client("drive", capture="screen", platform="linux", drive_consent=True) as (ws, s):
            real = s.request

            async def request(key, kind, timeout, **data):
                return await real(key, kind, 0.05, **data)  # nobody answers it

            s.request = request
            await send(ws, "input.text.append", text="scroll down")
            return await next_error(ws)

    error = asyncio.run(run())
    assert error["code"] == "instant"
    assert "may have run" in error["message"]
    assert "did not run" not in error["message"] and "sent_without" not in error["message"]
