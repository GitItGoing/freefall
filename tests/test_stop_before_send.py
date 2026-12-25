"""Stop is honoured right before every send (#127).

The server's sink updates a label before it posts a line. A stop that lands
in that wait sends nothing, and the line is recorded as skipped, not failed.
No model calls, no OS input.
"""

import asyncio

import pytest

from freefall.brain.loop import ActionTiming
from freefall.commands import parse_line

from test_brain import make


def dispatch(brain, line):
    cmd = parse_line(line)
    frame = brain.ring.newest()
    t = ActionTiming(1, 1, cmd.raw, frame.t, frame.t, frame.t, frame.t, frame.t)
    asyncio.run(brain._dispatch(cmd, t, frame))
    return t


def stop_on(brain, how):
    if how == "stop":
        brain.killswitch.trigger("Stop")
    else:
        brain.interrupted.set()


def test_only_user_input_counts_as_a_takeover():
    brain, *_ = make("")
    brain.interrupt("screen changed")
    assert brain.interrupted.is_set() and brain.takeovers == 0
    brain.interrupt("user mouse_move")
    assert brain.takeovers == 1


# ------------------------------------------------ the server sink's last await
class LabelSession:
    """The parts of server.session.Session that WireSink.execute uses. The
    label update is the sink's last await before it posts the line."""

    def __init__(self, brain_ref, on_label=None):
        self.brain_ref = brain_ref
        self.on_label = on_label
        self.mode, self.local, self.cmd_id = "background", False, "c_000000000001"
        self.posted: list[dict] = []
        self.acted: list = []
        self.action_times: list = []

    def validate_mode(self, mode):
        pass

    def frame_hold(self, frame=None):
        return None

    async def label(self, value):
        if self.on_label is not None:
            self.on_label(self.brain_ref["brain"])

    async def request(self, key, kind, timeout, **data):
        self.posted.append(data)
        return {"ok": True}


@pytest.mark.parametrize("how", [None, "stop", "interrupt"])
def test_a_stop_while_the_label_goes_out_posts_nothing(how):
    from freefall.server.dispatch import WireSink

    holder = {}
    brain, *_ = make("")
    holder["brain"] = brain
    s = LabelSession(holder, (lambda b: stop_on(b, how)) if how else None)
    s.clock, s.ring = brain.clock, brain.ring
    sink = WireSink(s)
    sink.stopping = brain._stopping
    brain.executor = sink
    t = dispatch(brain, "click 10 10")
    if how is None:
        assert [c["line"] for p in s.posted for c in p["cmds"]] == ["click 10 10"]
        assert "skipped" not in t.extra
    else:
        assert s.posted == [] and t.extra["skipped"] == "interrupted" and "error" not in t.extra
        assert brain._turn_actions == []


def test_the_session_brain_gives_its_sink_the_stop_check():
    from freefall.config import Config
    from freefall.server.session import Session

    b = Session(Config(provider="fake", decider="fake")).brain()
    assert b.executor.stopping == b._stopping
