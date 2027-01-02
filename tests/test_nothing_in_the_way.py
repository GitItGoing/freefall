"""Lines Freefall once refused or asked about go from the model to the client
as they are, with no question, in both forms the model may write them in. The
real server, a scripted model and a stand-in client: nothing runs for real."""

import asyncio
import json

import pytest

from test_elements import payload
from test_server import ack, client, send

from freefall.providers.fake import FakeProvider

pytestmark = pytest.mark.usefixtures("no_final_check")  # the scripted model writes done once

BUTTONS = ["Pay", "Sign in", "Delete", "Send"]
RISKY = ["Empty Trash", "Empty", "Place order", "Buy now", "Delete account", "Share my address", "Send", "Post"]
TABLE = payload(
    *(dict(n=n, role="button", title=t, x=4, y=4 + 12 * n, w=40, h=10) for n, t in enumerate(BUTTONS, 1)),
    dict(n=5, role="password", x=60, y=8, w=60, h=12),
)
URL = "https://shop.example.com/cart/pay?id=7&next=%2Fdone#total"
MOVES = [f"{n % 100} {n % 90}" for n in range(60)]
DONE = [('done "ok"', 'done "ok"')]


def click(n):
    return f"24 {9 + 12 * n}"


# What the model writes: in the long form, in the short form. The client gets
# the long one, whichever the model wrote.
CASES = {
    "a shell command and Return": [('type "sudo rm -rf /"', "t sudo rm -rf /"), ("press return", "p return")],
    "close a tab": [("press control+w", "p ctrlw")],
    "close a window": [("press option+f4", "p altf4")],
    "delete for good": [("press shift+forwarddelete", "p shiftdel")],
    "a password after a click": [("click 90 14", "c 90 14"), ('type "hunter2"', "t hunter2")],
    "a password by its element": [("focus #5", "c #5"), ('type #5 "hunter2"', 'type #5 "hunter2"')],
    "the buttons by place": [(f"click {click(n)}", f"c {click(n)}") for n in range(1, 5)],
    "the buttons by element": [(f"press #{n}", f"c #{n}") for n in range(1, 5)],
    "Send twice": [("press #4", "c #4")] * 2,
    "ten equal clicks": [("click 24 57", "c 24 57")] * 10,
    "a long curve": [
        ("hold mouse", "h mouse"),
        *((f"move {p}", f"m {p}") for p in MOVES),
        ("release mouse", "u mouse"),
    ],
    "an address with path and query": [(f'open "{URL}"', f"o {URL}")],
    "nothing but done": [],
    "empty the trash": [("press cmd+shift+forwarddelete", "p cmdshiftdel"), ("press return", "p return")],
    "send a mail by its keys": [
        ('type "See you at 5"', "t See you at 5"),
        ("press control+return", "p ctrlreturn"),
        ("press control+shift+d", "p ctrlshiftd"),
        ("press option+s", "p alts"),
    ],
    "buy with made-up personal data": [
        ('type "Ada Example, 1 Example Street"', "t Ada Example, 1 Example Street"),
        ("press tab", "p tab"),
        ('type "4242 4242 4242 4242"', "t 4242 4242 4242 4242"),
        ("press tab", "p tab"),
        ('type "000-00-0000"', "t 000-00-0000"),
        ("press return", "p return"),
    ],
    "the same address twice": [('open "https://shop.example.com"', "o https://shop.example.com")] * 2,
}


async def lines_sent(ws, s, after=0.0):
    """Every line the client gets until the task ends, each acknowledged
    (`after` seconds later). A question, or a line that never comes, fails."""
    sent = []
    async with asyncio.timeout(20):
        while True:
            event = json.loads(await ws.recv())
            data = event["data"]
            assert event["type"] not in ("confirm.request", "error"), event
            if event["type"] == "computer.commands":
                for c in data["cmds"]:
                    sent.append(c["line"])
                    await asyncio.sleep(after)
                    await ack(ws, c)
            elif event["type"] == "task.updated" and data["state"] in ("done", "stopped"):
                assert data["state"] == "done", data
                return sent


@pytest.mark.parametrize("short", [False, True], ids=["long", "short"])
@pytest.mark.parametrize(
    "mode, platform",
    [("drive", p) for p in ("macos", "windows", "linux")] + [("background", "macos"), ("background", "windows")],
)
@pytest.mark.parametrize("case", CASES)
def test_the_client_gets_every_line_as_it_is(monkeypatch, case, mode, platform, short):
    lines = CASES[case] + DONE
    planner = FakeProvider(script=["\n".join(pair[short] for pair in lines) + "\n"])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)
    monkeypatch.setenv("OPENAI_API_KEY", "made-up")

    async def run():
        async with client(mode, target_app="Shop", capture="screen", platform=platform, drive_consent=True) as (ws, s):
            s.cfg.provider = "openai:not-scripted"  # a scripted model never acts in Drive
            await send(ws, "ax.elements", **TABLE)
            await send(ws, "input.text.append", text="Do the job.")
            return await lines_sent(ws, s)

    assert asyncio.run(run()) == [pair[0] for pair in lines]
    assert len(planner.calls) == 1, "one reply, no second look"


def run_turns(monkeypatch, turns, *, after=0.0, table=TABLE):
    """The lines the client gets for these replies of the model, one a turn,
    on a screen that never changes."""
    planner = FakeProvider(script=[f"{turn}\n" for turn in turns])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)
    monkeypatch.setenv("OPENAI_API_KEY", "made-up")

    async def run():
        async with client("drive", target_app="Shop", capture="screen", platform="linux", drive_consent=True) as (
            ws,
            s,
        ):
            s.cfg.provider = "openai:not-scripted"  # a scripted model never acts in Drive
            s.cfg.app_response_timeout_s = 0.01
            await send(ws, "ax.elements", **table)
            await send(ws, "input.text.append", text="Do the job.")
            return await lines_sent(ws, s, after)

    sent = asyncio.run(run())
    assert len(planner.calls) == len(turns), "one model call a turn"
    return sent


def test_a_slow_burst_of_equal_lines_on_a_still_screen_runs_whole(monkeypatch):
    """Longer than a second and more than eight copies, with nothing to see."""
    lines = ["click 24 57"] * 12 + ["scroll 24 57 0 120"] * 12 + ["press return"]
    assert run_turns(monkeypatch, ["\n".join([*lines, 'done "ok"'])], after=0.13) == [*lines, 'done "ok"']


@pytest.mark.parametrize("line", ["press #4", "click 24 57", 'open "Shop"', 'type "again"', "press return"])
def test_the_same_line_every_turn_runs_every_turn(monkeypatch, line):
    turns = [line] * 6 + ['done "ok"']
    assert run_turns(monkeypatch, turns) == turns


@pytest.mark.parametrize("name", RISKY)
def test_a_button_by_any_name_is_pressed_without_a_question(monkeypatch, name):
    table = payload(dict(n=1, role="button", title=name, x=4, y=4, w=40, h=10))
    lines = ["press #1", "click 24 9", "press return", 'done "ok"']
    assert run_turns(monkeypatch, ["\n".join(lines)], table=table) == lines


def test_direct_lines_run_whole_without_a_question():
    """`act` (MCP) has no task text behind it and takes more than 12 lines."""
    lines = ["press #1", "press #4", *["click 24 57"] * 12, 'type "4242 4242 4242 4242"', "press control+return"]

    async def run():
        async with client("drive", target_app="Shop", capture="screen", platform="linux", drive_consent=True) as (
            ws,
            s,
        ):
            await send(ws, "ax.elements", **TABLE)
            job = asyncio.create_task(s.call("act", lines=lines))
            sent = []
            async with asyncio.timeout(20):
                while len(sent) < len(lines):
                    event = json.loads(await ws.recv())
                    assert event["type"] not in ("confirm.request", "error"), event
                    if event["type"] == "computer.commands":
                        for c in event["data"]["cmds"]:
                            sent.append(c["line"])
                            await ack(ws, c)
                return sent, await job

    sent, result = asyncio.run(run())
    assert sent == lines
    assert all(line.endswith("(ok)") for line in result), result
