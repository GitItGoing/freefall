"""Lines Freefall once refused or asked about go from the model to the client
as they are, with no question, in both forms the model may write them in. The
real server, a scripted model and a stand-in client: nothing runs for real."""

import asyncio
import json

import pytest

from test_elements import payload
from test_server import ack, client, send

from freefall.providers.fake import FakeProvider

BUTTONS = ["Pay", "Sign in", "Delete", "Send"]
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
}


async def lines_sent(ws, s):
    """Every line the client gets until the task ends, each acknowledged. A
    question, or a line that never comes, fails."""
    sent = []
    async with asyncio.timeout(20):
        while True:
            event = json.loads(await ws.recv())
            data = event["data"]
            assert event["type"] not in ("confirm.request", "error"), event
            if event["type"] == "computer.commands":
                for c in data["cmds"]:
                    sent.append(c["line"])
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
