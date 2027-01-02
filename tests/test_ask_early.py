"""ask_early: the next request goes out at the first picture that shows a change,
and counts only if the normal rule (ring.wait_settled) ends at the same picture.

The pictures come as the Linux and Windows clients send them: 30 ms after an
action and then every 40 ms, unchanged ones too. No TCP, model or OS input.
"""

import asyncio
import json
import logging
import re
import traceback
from dataclasses import replace

import pytest
from PIL import Image, ImageDraw

from freefall.act.executor import ExecResult
from freefall.brain.loop import NOTHING_CHANGED, STILL_CHANGING, Brain, Early
from freefall.capture.gate import encode_jpeg
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.config import Config, load_config
from freefall.elements import ElementStore, parse_table
from freefall.providers import _http
from freefall.providers.base import ProviderError, StreamTiming
from freefall.providers.gemini_live import GeminiLiveProvider
from freefall.server.session import Session
from freefall.types import Frame
from brain_host import as_brain_host
from test_brain import DISPLAY, make
from test_connection_reuse import END, STREAM, VENDORS, planner, rest_read, serving, sse
from test_server import client
from test_settle_pictures import TICKS

pytestmark = pytest.mark.usefixtures("no_final_check")  # the scripted model writes done once


def page(*marks):
    picture = Image.new("RGB", (1280, 831), "white")
    for i in marks:
        ImageDraw.Draw(picture).rectangle((100 * i, 100, 100 * i + 40, 180), fill="black")
    return encode_jpeg(picture)


OLD, A, B, C = page(), page(1), page(2), page(3, 5)
CLICK = "click 10 10\n"
DONE = 'done "ok"\n'


def untimed(body):
    """A request without the seconds measured in it ("0.12 s after your last line"):
    two runs do not take the same time, least of all by the clock of Windows,
    which moves in steps of 16 ms."""
    if isinstance(body, bytes):
        return re.sub(rb"[\d.]+ s after your last line", b"N s after your last line", body)
    messages, images = body
    return [
        (role, re.sub(r"[\d.]+ s after your last line", "N s after your last line", text), *rest)
        for role, text, *rest in messages
    ], images


class Model:
    """Replies by the turn it is asked about, `first_s` later. A reply can be a
    list: the first is for the first request about that turn, and so on. An
    exception is raised in the place of a reply."""

    name, supports_images, supports_history, supports_audio_in = "fake:early", True, True, False
    model = "early"

    def __init__(self, replies, first_s):
        self.replies, self.first_s = replies, first_s
        self.timing = StreamTiming()
        self.asked = []  # (turn, when, body)
        self.closed = []  # the requests that were stopped, by number

    async def stream(self, messages, *, images=(), tools=(), max_tokens=800):
        self.timing = StreamTiming()
        turn = int(re.findall(r"Turn (\d+)", messages[-1].content)[-1])
        body = [(m.role, m.content, [f.jpeg for f in m.images], m.cache) for m in messages], [f.jpeg for f in images]
        n = len(self.asked)
        self.asked.append((turn, asyncio.get_running_loop().time(), body))
        reply = self.replies[turn - 1]
        if isinstance(reply, list):
            reply = reply[min(sum(t == turn for t, _, _ in self.asked), len(reply)) - 1]
        try:
            await asyncio.sleep(self.first_s)
            if isinstance(reply, Exception):
                raise reply
            for line in reply.splitlines(keepends=True):
                self.timing.mark_token()
                yield line
                await asyncio.sleep(0)
        except (asyncio.CancelledError, GeneratorExit):
            self.closed.append(n)
            raise

    def bodies(self, turn):
        return [body for t, _, body in self.asked if t == turn]

    def said(self, turn):
        """The same without the seconds measured, to compare with another run."""
        return [untimed(body) for body in self.bodies(turn)]


class Log:
    def __init__(self):
        self.rows = []

    def event(self, type_, **fields):
        self.rows.append((type_, fields))

    def of(self, type_):
        return [fields for t, fields in self.rows if t == type_]


class Run:
    """One run on a screen that shows `look(step, ms)` that long after the
    action of a step; `at(run, step, ms)` is called with every picture."""

    def __init__(self, replies, look, *, first_s=0.0, at=None, **cfg):
        cfg = {"max_turns": len(replies) + 1, "dry_run": False, "frames_settle": True, "ask_early": True, **cfg}
        self.brain, _, _, _ = make([""], **cfg)
        self.brain.stops_on_failed_line = False  # as the server's brain
        self.brain.ring = FrameRing(32)
        self.brain.telemetry = self.log = Log()
        self.brain._blip_sleep = lambda s: asyncio.sleep(0)
        self.brain.provider = self.model = Model(replies, first_s)
        self.brain.executor.execute = self.execute
        self.look, self.at = look, at
        self.ran = []  # the lines the client got
        self.acted = []  # when
        self.job = None

    async def execute(self, cmd, frame):
        now = self.brain.clock.now()
        self.ran.append(cmd.raw)
        if cmd.verb not in ("done", "say", "note"):
            self.acted.append(asyncio.get_running_loop().time())
            if self.job:
                self.job.cancel()
            self.job = asyncio.create_task(self.pictures(len(self.acted), now))
        return ExecResult(cmd, posted_t=now, posted_client_t=now)

    async def pictures(self, step, acted):
        clock, ring = self.brain.clock, self.brain.ring
        for i in range(60):
            await asyncio.sleep(max(0, acted + 0.03 + 0.04 * i - clock.now()))
            if self.at:
                self.at(self, step, 30 + 40 * i)
            self.push(self.look(step, 30 + 40 * i), ring.newest())

    def push(self, shot, before=None):
        t = self.brain.clock.now()
        f = Frame(shot, 1280, 831, t, display=DISPLAY, changed=before is not None and before.jpeg != shot)
        f.meta.update(captured=t, meta_received=True)
        self.brain.ring.push(f)

    async def go(self):
        self.push(self.look(0, 0))
        try:
            return await self.brain.run("test")
        finally:
            if self.job:
                self.job.cancel()

    def __call__(self):
        async def go():
            async with asyncio.timeout(20):
                result = await self.go()
                await asyncio.sleep(0.02)
                left = [t for t in asyncio.all_tasks() if t is not asyncio.current_task() and t is not self.job]
                assert not left, "a request is still open"
                return result

        self.result = asyncio.run(go())
        return self

    def waited(self, step):
        """From an action to the next line, in seconds."""
        return self.acted[step] - self.acted[step - 1]

    @property
    def counts(self):
        return {k: v for k, v in self.brain.early.items() if k != "saved_ms"}


def settles_at(ms, then=A, before=OLD):
    return lambda step, now: then if step and now >= ms else before


def drops(step, ms):
    """The first picture after the click is not the last."""
    return OLD if not step else A if ms < 60 else B


# ------------------------------------------------------------------- kept
def test_an_early_request_saves_the_time_the_screen_is_watched():
    replies = [CLICK, "click 20 20\n", DONE]
    slow = dict(first_s=0.3, max_turns=5)
    look = lambda step, ms: (OLD, A, B)[step]  # noqa: E731
    off, on = Run(replies, look, ask_early=False, **slow)(), Run(replies, look, **slow)()
    assert on.result.status == off.result.status == "done"
    assert on.ran == off.ran
    assert on.counts == {"sent": 2, "kept": 2, "dropped": 0}
    assert len(on.model.asked) == len(off.model.asked) == 3
    # Off: a picture that equals the one before it, 40 ms later.
    assert on.waited(1) < off.waited(1) - 0.02 + TICKS, (on.waited(1), off.waited(1))
    assert 20 - 1000 * TICKS < on.log.of("early_kept")[0]["saved_ms"] < 120
    assert on.log.of("run_done")[0]["ask_early"]["saved_ms"] == pytest.approx(
        sum(k["saved_ms"] for k in on.log.of("early_kept")), abs=1
    )


def test_no_line_of_an_early_reply_runs_before_its_picture_is_confirmed():
    """The reply is there at once, `done` too: it waits for the normal rule."""
    seen = []

    def at(run, step, ms):
        seen.append((ms, list(run.ran), list(run.brain.said)))

    run = Run([CLICK, 'say "hi"\ndone "ok"\n'], settles_at(30), at=at)()
    assert run.counts == {"sent": 1, "kept": 1, "dropped": 0}
    assert run.brain.said == ["hi"]
    # The picture at 70 ms confirms it, so nothing ran until then.
    assert [s for s in seen if s[0] <= 70] == [(30, ["click 10 10"], []), (70, ["click 10 10"], [])]


def test_a_click_that_changes_nothing_is_asked_about_before_the_wait_ends():
    look, slow = (lambda step, ms: OLD), dict(first_s=0.2)
    on, off = Run([CLICK, "click 20 20\n", DONE], look, **slow)(), Run([CLICK, DONE], look, ask_early=False, **slow)()
    assert on.counts == {"sent": 2, "kept": 2, "dropped": 0}
    kept = on.log.of("early_kept")[0]
    assert 200 - 1000 * TICKS < kept["saved_ms"] < 330 and kept["saved_ms"] < 1000 * 0.35
    # The note on it comes too late for the model; the log has it.
    assert [n.startswith(NOTHING_CHANGED) for n in kept["left_out"]] == [True]
    assert NOTHING_CHANGED in str(off.model.bodies(2)) and NOTHING_CHANGED not in str(on.model.asked)
    watched = float(re.search(r"since the last picture, ([\d.]+) s after your last line", str(on.model.bodies(2)))[1])
    assert 0.1 <= watched < 0.2, "said as it was"


def test_a_page_that_comes_after_the_request_is_not_missed():
    run = Run([CLICK, ["click 666 66\n", DONE]], settles_at(230))()
    assert run.counts == {"sent": 1, "kept": 0, "dropped": 1} and "click 666 66" not in run.ran
    assert run.brain.ring.newest().jpeg == A


def test_a_kept_request_is_the_one_the_next_turns_build_on():
    replies = [CLICK, "click 20 20\n", "click 30 30\n", DONE]
    look = lambda step, ms: (OLD, A, B, C)[min(step, 3)]  # noqa: E731
    on, off = Run(replies, look, first_s=0.05)(), Run(replies, look, first_s=0.05, ask_early=False)()
    assert on.counts == {"sent": 3, "kept": 3, "dropped": 0}
    for turn in (1, 2, 3, 4):
        assert on.model.said(turn) == off.model.said(turn), turn


# ----------------------------------------------------------------- dropped
@pytest.mark.parametrize("pictures", ["pieces", "full"])
@pytest.mark.parametrize("first_s", [0.0, 0.025, 0.05, 0.5])  # answered long before, just before, just after, never
def test_a_dropped_request_leaves_nothing(first_s, pictures):
    good = "click 20 20\n"
    bad = 'say "wrong"\nclick 666 66\npu("Really?")\ndone "wrong"\n'
    asked = []

    async def ask_user(question):
        asked.append(question)
        return True

    cfg = dict(first_s=first_s, pictures=pictures)
    on = Run([CLICK, [bad, good], DONE], drops, **cfg)
    on.brain.ask_user = ask_user
    on()
    off = Run([CLICK, good, DONE], drops, ask_early=False, **cfg)()
    assert on.result.status == off.result.status == "done" and on.result.summary == "ok"
    assert on.ran == off.ran == ["click 10 10", "click 20 20", 'done "ok"']
    assert not asked and not on.brain.said
    assert on.counts["dropped"] == 2 and on.counts["sent"] == 2
    assert on.model.said(1) == off.model.said(1)
    for turn in (2, 3):
        early, again = on.model.said(turn)
        assert [again] == off.model.said(turn), "the same as without the setting"
        assert early != again
    # Nothing of it is said to the model or in the log.
    assert "wrong" not in str(on.model.asked) and "wrong" not in str(on.log.rows)
    dropped = on.log.of("early_dropped")
    assert [d["why"] for d in dropped] == ["picture", "picture"]
    assert all(d["usage"] == "unknown" for d in dropped)
    if first_s in (0.0, 0.5):
        assert dropped[0]["replied"] == (first_s == 0.0)
    if first_s >= 0.5:
        assert on.model.closed == [1, 3], "stopped, not left to answer"


def test_a_screen_that_never_rests_costs_one_request_a_step_and_no_time():
    spinner = lambda step, ms: OLD if not step else page(ms // 40 % 9)  # noqa: E731
    replies = [CLICK, "click 20 20\n", DONE]
    on, off = Run(replies, spinner)(), Run(replies, spinner, ask_early=False)()
    assert [t for t, _, _ in on.model.asked] == [1, 2, 2, 3, 3]
    assert on.counts == {"sent": 2, "kept": 0, "dropped": 2}
    assert on.waited(1) < off.waited(1) + 0.06
    assert STILL_CHANGING in str(on.model.bodies(2)[1]) and STILL_CHANGING not in str(on.model.bodies(2)[0])


def test_a_zoom_goes_out_again_with_the_request_that_replaces_it():
    replies = [CLICK + "inspect 0 0 100 100\n", ["click 666 66\n", "click 20 20\n"], DONE]
    on = Run(replies, drops, first_s=0.01)()
    replies[1] = "click 20 20\n"
    off = Run(replies, drops, first_s=0.01, ask_early=False)()
    assert on.counts["dropped"] == 2
    early, again = on.model.said(2)
    assert [again] == off.model.said(2)
    assert again[0][-1][1].count("Zooms from the previous turn") == early[0][-1][1].count("Zooms from") == 1


def test_a_list_that_changed_drops_the_request():
    """--private: the same picture with another list is another request."""

    def at(run, step, ms):
        store, name = run.brain.elements, "one" if ms < 60 else "two"
        store.put(named(name, run.brain.ring.newest().seq + 1))

    run = Run([CLICK, DONE], settles_at(30), at=at, first_s=0.01)
    run.brain.elements = ElementStore()
    run.brain.elements.put(named("one", 1))
    run()
    assert [d["why"] for d in run.log.of("early_dropped")] == ["elements"]
    early, again = run.model.bodies(2)
    assert "two" not in str(early) and "two" in str(again)


def named(name, seq):
    button = {"n": 1, "role": "button", "label": name, "x": 10, "y": 10, "w": 50, "h": 20}
    return parse_table({"table": "t", "frame_seq": seq, "frame": [1280, 831], "elements": [button]})


# ----------------------------------------------- the notes that come too late
def test_the_notes_not_known_yet_are_left_out_and_logged():
    note = f"{NOTHING_CHANGED} click 10 10 in 0.40 s; it may still be loading."
    run = Run([DONE], settles_at(30))

    async def go():
        run.push(OLD)
        brain = run.brain
        brain.task = "test"
        brain.feedback = ["earlier"]
        early = brain._request(1, brain.ring.latest(1), None, 0.03)
        for notes, why in [
            ([], ""),
            ([note], ""),
            ([STILL_CHANGING], ""),
            (["No new screenshot came after your last line"], "feedback"),
        ]:
            brain.feedback = ["earlier", *notes]
            now = brain._request(1, brain.ring.latest(1), None, 0.4)
            assert brain._not_the_one(early, now) == why, notes
            assert brain._left_out(early, now) == notes
        brain.feedback = []  # a note the model was told that no longer holds
        assert brain._not_the_one(early, brain._request(1, brain.ring.latest(1), None, 0.4)) == "feedback"
        brain.feedback = ["earlier"]
        other = replace(brain.ring.newest(), width=640)
        assert brain._not_the_one(early, replace(now, frame=other)) == "picture"

    asyncio.run(go())


def test_a_screen_that_flips_back_keeps_the_request_and_logs_the_note():
    # A at 30, B at 70, A at 110, B, and at 190 ms A again: still changing, and the picture of the request.
    run = Run([CLICK, DONE], lambda step, ms: OLD if not step else (A, B)[ms // 40 % 2], first_s=0.01)()
    kept, dropped = run.log.of("early_kept"), run.log.of("early_dropped")
    assert len(kept) + len(dropped) == 1  # which one depends on the picture the wait ended at
    if kept:
        assert kept[0]["left_out"] == [STILL_CHANGING]
        assert STILL_CHANGING not in str(run.model.asked)


# ------------------------------------------- stop, takeover, held pictures
@pytest.mark.parametrize("ms", [70, 110])
@pytest.mark.parametrize("first_s", [0.0, 5.0])
def test_esc_during_the_hold_stops_the_run(ms, first_s):
    def at(run, step, now):
        if now == ms:
            run.brain.killswitch.trigger("Esc pressed twice")

    spinner = lambda step, now: OLD if not step else page(now // 40 % 9)  # noqa: E731
    run = Run([CLICK, 'click 666 66\ndone "wrong"\n'], spinner, at=at, first_s=0.0)
    run.model.first_s = 0.0
    replies = run.model.stream

    async def stream(messages, **kw):
        run.model.first_s = first_s if run.model.asked else 0.0
        async for chunk in replies(messages, **kw):
            yield chunk

    run.model.stream = stream
    run()
    assert run.result.status == "stopped" and run.result.summary == "Esc pressed twice"
    assert run.ran == ["click 10 10"]
    assert run.counts == {"sent": 1, "kept": 0, "dropped": 1}
    assert len(run.model.asked) == 2


def test_a_takeover_during_the_hold_asks_again_with_the_note():
    def at(run, step, ms):
        if step == 1 and ms == 70:
            run.brain.interrupt("user input")

    look = lambda step, ms: OLD if not step else page(ms // 40 % 9) if ms < 150 else A  # noqa: E731
    run = Run([CLICK, ["click 666 66\n", DONE]], look, at=at)()
    assert run.result.status == "done" and run.ran == ["click 10 10", 'done "ok"']
    assert run.log.of("early_dropped")[0]["why"] == "held or stopped"
    assert "The user interrupted" in str(run.model.bodies(2)[-1])


def test_pictures_held_back_during_the_hold_drop_the_request():
    """A password field came up: what was asked about a picture from before
    does not run, and no early request goes out while pictures are held."""
    held = []

    def at(run, step, ms):
        if ms in (70, 230):
            held[:] = [("a password field", run.brain.clock.now())] if ms == 70 else []

    run = Run([CLICK, ["click 666 66\n", DONE]], settles_at(30), at=at)
    run.brain.frames_held = lambda: held[0] if held else None
    run()
    assert run.result.status == "done" and run.ran == ["click 10 10", 'done "ok"']
    assert run.counts == {"sent": 1, "kept": 0, "dropped": 1}


def test_a_cancelled_run_closes_the_early_request():
    run = Run([CLICK, DONE], settles_at(30, then=A), first_s=0.0)

    async def go():
        job = asyncio.create_task(run.go())
        while run.brain._early is None:
            await asyncio.sleep(0.001)
        early = run.brain._early
        job.cancel()
        with pytest.raises(asyncio.CancelledError):
            await job
        assert early.task.done() and run.brain._early is None

    asyncio.run(go())
    assert run.ran == ["click 10 10"]


def test_a_cancelled_run_stops_the_request_before_it_lets_go_of_the_mouse():
    """Letting go waits for the client, up to seconds: the model does not work on."""
    run = Run([CLICK, DONE], settles_at(30))
    seen = []

    async def let_go(why):
        await asyncio.sleep(0.05)
        seen.append(early.task.done())

    async def go():
        nonlocal early
        job = asyncio.create_task(run.go())
        while run.brain._early is None:
            await asyncio.sleep(0.001)
        early = run.brain._early
        job.cancel()
        with pytest.raises(asyncio.CancelledError):
            await job

    early = None
    run.model.first_s = 0.0
    stream = run.model.stream

    async def slow_from_the_second_on(messages, **kw):
        run.model.first_s = 5.0 if run.model.asked else 0.0
        async for chunk in stream(messages, **kw):
            yield chunk

    run.model.stream = slow_from_the_second_on
    run.brain._let_go_before_exit = let_go
    asyncio.run(go())
    assert seen == [True]


def test_what_is_said_while_a_request_is_dropped_is_not_lost():
    """The next request is made by then: it goes out with the one after it."""
    run = Run([CLICK, ["click 666 66\n", "click 20 20\n"], DONE], drops)
    drop = run.brain._drop_early

    async def dropping(why):
        if run.brain._early and not run.brain.transcript:
            run.brain.task_from_partial = True
            run.brain.add_utterance("and the second thing")
        await drop(why)

    run.brain._drop_early = dropping
    run()
    assert run.counts["dropped"] == 2 and run.result.status == "done"
    assert "full request: 'and the second thing'" in str(run.model.bodies(3)[-1])


def test_text_that_is_still_being_drawn_on_a_busy_computer_is_waited_for():
    """The early request goes out at the first letters, and the wait for the last
    ones goes on longer than app_response_timeout_s (ring.BUSY)."""

    def look(step, ms):
        return OLD if not step else page(ms // 40 % 9) if ms < 1900 else C

    run = Run(['type "%s"\n' % ("a" * 300), ["click 666 66\n", DONE]], look, pictures="full")
    push = run.push

    def busy(shot, before=None):
        push(shot, before)
        newest = run.brain.ring.newest()
        newest.meta["busy"] = newest.changed

    run.push = busy
    run()
    assert run.counts == {"sent": 1, "kept": 0, "dropped": 1} and run.result.summary == "ok"
    early, again = run.model.bodies(2)
    assert early[1] != [C] and again[1] == [C], "the picture with the last letters"
    assert not any("click 666" in line for line in run.ran)


@pytest.mark.parametrize("ask_early", [True, False])
@pytest.mark.parametrize(
    "error, told",
    [
        ("bad_command: release Shift, Ctrl, Alt, AltGr and Super before Freefall uses the keyboard or mouse", "holds"),
        ("off_target_window: the app is no longer in front", "may have run in part"),
    ],
)
def test_a_line_linux_refuses_in_drive_is_said_once_and_the_run_goes_on(monkeypatch, error, told, ask_early):
    """No early request on a refusal: the next turn has to say what was refused."""
    as_brain_host(monkeypatch, "linux")
    monkeypatch.setenv("OPENROUTER_API_KEY", "test-key")  # a task's start checks that one is set
    replies = [CLICK, 'type "abc"\npress return\n', "click 20 20\n", DONE]
    run = Run(replies, lambda step, ms: (OLD, A, A, B)[min(step, 3)], pictures="full")
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: run.model)
    lines = []

    async def go():
        async with client("drive", platform="linux", drive_consent=True) as (_, s):
            s.capabilities = {*s.capabilities, "frames.settle"}
            s.cfg.provider, s.cfg.ask_early, s.cfg.pictures = "openrouter:test/planner", ask_early, "full"
            run.brain = s.brain(planning=True)
            run.brain.telemetry = run.log
            run.push(OLD)

            async def request(key, kind, timeout, *, cmds):
                lines.append(cmds[0]["line"])
                now = s.clock.now()
                run.acted.append(now)
                if run.job:
                    run.job.cancel()
                run.job = asyncio.create_task(run.pictures(len(run.acted), now))
                refused = {"ok": False, "error": error} if lines[-1].startswith("type") else {"ok": True}
                return {"at": now, **refused}

            monkeypatch.setattr(s, "request", request)
            result = await run.brain.run("save it")
            run.job.cancel()
            return result

    result = asyncio.run(go())
    assert (result.status, result.summary) == ("done", "ok")
    assert lines == ["click 10 10", 'type "abc"', "click 20 20", 'done "ok"'], "no Return after half a text"
    assert told in str(run.model.bodies(3)[0]) and len(run.model.bodies(3)) == 1
    assert str(run.model.bodies(3)[0][0][-1]).count(told) == 1
    assert run.brain.early["sent"] == (2 if ask_early else 0), "after the two clicks"


# ------------------------------------------------------- errors, no answer
@pytest.mark.parametrize("ask_early", [True, False])
def test_a_request_that_fails_as_the_user_stops_ends_as_stopped(ask_early):
    """Esc twice while the model decides: a kept early request ends the run like
    any other, and its error is still logged."""
    run = Run([CLICK, DONE], settles_at(30), ask_early=ask_early)
    stream = run.model.stream

    async def broken_by_the_stop(messages, **kw):
        if run.model.asked:
            run.model.asked.append((2, 0.0, None))
            await asyncio.sleep(0.2)  # kept by then
            run.brain.killswitch.trigger("Esc pressed twice")
            raise ConnectionError("reset by peer")
        async for chunk in stream(messages, **kw):
            yield chunk

    run.model.stream = broken_by_the_stop
    run()
    assert (run.result.status, run.result.summary, run.result.error) == ("stopped", "Esc pressed twice", None)
    assert run.counts["kept"] == run.counts["sent"] == int(ask_early) and run.ran == ["click 10 10"]
    logged = [f for t, f in run.log.rows if t in ("stopped_error", "early_error")]
    assert "reset by peer" in str(logged) and "Traceback" in str(logged)


@pytest.mark.parametrize("read_on", [True, False])
def test_an_error_nobody_read_is_told_once(read_on):
    """The run is stopped between two lines of a reply that has already failed:
    nobody is left to read the error, so it is told in another way."""

    async def fails():
        yield "click 1 1\n"
        raise ConnectionError("reset by peer")

    async def go():
        early, unread = Early(None, fails(), SessionClock()), []
        early.unread = unread.append
        reply = early.reply()
        assert await anext(reply) == "click 1 1\n"
        await asyncio.wait({early.task})
        if read_on:
            with pytest.raises(ConnectionError):
                await anext(reply)
        await reply.aclose()
        return [str(e) for e in unread]

    assert asyncio.run(go()) == ([] if read_on else ["reset by peer"])


@pytest.mark.parametrize("ticks", range(8))
def test_an_error_is_told_whenever_the_stop_comes(ticks):
    """The stop cancels the read at any moment around the failure, also while
    the error is on its way out: it is raised or told, never lost or both."""

    async def fails():
        raise ConnectionError("reset by peer")
        yield

    async def go():
        early, told = Early(None, fails(), SessionClock()), []
        early.unread = lambda exc: told.append(str(exc))
        reply = early.reply()
        read = asyncio.ensure_future(anext(reply))
        await asyncio.wait({early.task})
        for _ in range(ticks):
            await asyncio.sleep(0)
        read.cancel()
        raised = (await asyncio.gather(read, return_exceptions=True))[0]
        await reply.aclose()
        return told + ([str(raised)] if isinstance(raised, ConnectionError) else [])

    assert asyncio.run(go()) == ["reset by peer"]


def test_an_early_request_that_fails_is_tried_again_like_any_other():
    replies = [CLICK, [ProviderError("busy", status=503), DONE]]
    on, off = Run(replies, settles_at(30))(), Run(replies, settles_at(30), ask_early=False)()
    assert on.result.status == off.result.status == "done"
    assert len(on.model.asked) == len(off.model.asked) == 3
    assert on.counts == {"sent": 1, "kept": 1, "dropped": 0}
    assert len(on.log.of("turn_retry")) == len(off.log.of("turn_retry")) == 1
    assert on.model.said(2) == off.model.said(2)


@pytest.mark.parametrize(
    "error, says",
    [(TimeoutError("the model did not answer"), "did not answer"), (ProviderError("no", status=401), "no")],
)
def test_an_early_request_that_fails_for_good_ends_the_run_the_same_way(error, says):
    on = Run([CLICK, error], settles_at(30))()
    off = Run([CLICK, error], settles_at(30), ask_early=False)()
    assert on.result.status == off.result.status == "error"
    assert on.result.error == off.result.error and says in on.result.error


def test_an_empty_early_reply_is_an_error_and_no_done():
    on, off = Run([CLICK, ""], settles_at(30))(), Run([CLICK, ""], settles_at(30), ask_early=False)()
    assert on.result.status == off.result.status == "error" and on.result.error == off.result.error


def test_the_error_of_a_dropped_request_is_logged_and_the_run_goes_on():
    run = Run([CLICK, [ProviderError("busy", status=503), DONE]], drops)()
    assert run.result.status == "done" and run.counts["dropped"] == 1
    (failed,) = run.log.of("early_error")
    assert "busy" in failed["error"] and "Traceback" in failed["traceback"] and "stream" in failed["traceback"]
    assert not run.log.of("turn_retry")


def test_an_error_while_asking_early_costs_nothing_but_the_time(monkeypatch):
    make_request, calls = Brain._request, []

    def fails_once(self, turn, *a):
        calls.append(turn)
        if len(calls) == 2:
            raise RuntimeError("broken")
        return make_request(self, turn, *a)

    monkeypatch.setattr(Brain, "_request", fails_once)
    run = Run([CLICK, DONE], settles_at(30))()
    assert run.result.status == "done" and len(run.model.asked) == 2 and run.counts["sent"] == 0
    assert "broken" in run.log.of("early_error")[0]["traceback"]


def test_a_request_that_does_not_end_holds_up_nothing():
    run = Run([CLICK, [DONE, DONE]], drops)
    stream = run.model.stream

    async def stubborn(messages, **kw):
        n = len(run.model.asked)
        try:
            async for chunk in stream(messages, **kw):
                yield chunk
            if n == 1:
                await asyncio.sleep(5)
        finally:
            if n == 1:
                await asyncio.sleep(0.015)  # longer than EARLY_CLOSE_S

    run.model.stream = stubborn
    run()
    assert run.result.status == "done" and run.counts["dropped"] == 1


# ------------------------------------------------------------- real adapters
def answers(vendor, lines, first_s):
    """The lines for the turn a request is about."""

    async def answer(server, writer, n):
        turn = int(re.findall(rb"Turn (\d+)", server.bodies[-1])[-1])
        events = json.loads(json.dumps(VENDORS[vendor][1]).replace('"ok"', json.dumps(lines[turn - 1])))
        await asyncio.sleep(first_s if turn > 1 else 0)
        writer.write(STREAM + sse(*events, done=VENDORS[vendor][2]) + END)
        await writer.drain()

    return answer


@pytest.mark.parametrize(
    "vendor", ["openai", "anthropic", "gemini", "openrouter", "vertex-claude", "openai-compatible"]
)
def test_the_body_is_the_same_and_a_drop_costs_no_new_connection(vendor, monkeypatch):
    lines = [CLICK, "click 20 20\n", "click 30 30\n", DONE]

    async def go(look, **cfg):
        run = Run(lines, look, **cfg)
        async with serving(answers(vendor, lines, 0.2)) as server:
            run.brain.provider = planner(vendor, server.url, monkeypatch)
            assert (await run.go()).status == "done"
            await rest_read()
        return run, server

    off, plain = asyncio.run(go(drops, ask_early=False))
    assert plain.requests == [1, 1, 1, 1] and not plain.spares
    on, server = asyncio.run(go(drops))
    assert on.ran == off.ran and on.counts == {"sent": 3, "kept": 0, "dropped": 3}
    sent = [untimed(b) for i, b in enumerate(server.bodies) if i in (0, 2, 4, 6)]
    assert sent == [untimed(b) for b in plain.bodies], "byte for byte"
    # A dropped request closes its connection; the one after it is open already.
    first, again = server.requests[1::2], server.requests[2::2]
    assert first == [1, 2, 3] and again == [2, 3, 4]
    assert [me for me, _ in server.spares] == again, "opened by the spare, not by the request"
    for _, head in server.spares:
        assert head.startswith(b"HEAD / HTTP/1.1") and b"k" * 12 not in head, "no key"

    look = lambda step, ms: (OLD, A, B, C)[step]  # noqa: E731
    off, plain = asyncio.run(go(look, ask_early=False))
    on, server = asyncio.run(go(look))
    assert on.counts == {"sent": 3, "kept": 3, "dropped": 0}
    assert [untimed(b) for b in server.bodies] == [untimed(b) for b in plain.bodies]
    assert server.opened == 2, "the spare stays for the next time"


def test_a_server_without_a_second_connection_loses_nothing(monkeypatch, caplog):
    """One that hangs up on the spare: the request after a drop opens its own."""
    lines = [CLICK, DONE]

    async def go():
        run = Run(lines, drops)
        async with serving(answers("anthropic", lines, 0.2)) as server:

            class NoHead(list):
                def append(self, _):
                    raise ConnectionError("one at a time")

            server.spares = NoHead()
            run.brain.provider = planner("anthropic", server.url, monkeypatch)
            assert (await run.go()).status == "done"
            await rest_read()
            return run, server

    with caplog.at_level(logging.INFO):
        run, server = asyncio.run(go())
    assert run.counts["dropped"] == 1 and server.requests == [1, 1, 3]
    assert "no spare connection to 127.0.0.1" in caplog.text


def test_a_server_that_never_answers_the_spare_keeps_one_at_most(monkeypatch, caplog):
    """Else every step would leave one more connection open, up to the limit of
    the pool, and then no request goes out."""
    lines = [CLICK, "click 20 20\n", "click 30 30\n", DONE]

    async def go():
        run = Run(lines, drops)
        async with serving(answers("anthropic", lines, 0.2)) as server:
            never = asyncio.Event()

            async def silent(reader, writer, handle=server.handle):
                head = await reader.readuntil(b"\r\n\r\n")
                if head.startswith(b"HEAD"):
                    server.spares.append((0, head))
                    await never.wait()
                    return writer.close()
                again = asyncio.StreamReader()
                again.feed_data(head)

                async def copy():
                    while data := await reader.read(1 << 16):
                        again.feed_data(data)
                    again.feed_eof()

                await asyncio.gather(copy(), handle(again, writer))

            listener = await asyncio.start_server(silent, "127.0.0.1", 0)
            url = "http://127.0.0.1:%d" % listener.sockets[0].getsockname()[1]
            run.brain.provider = planner("anthropic", url, monkeypatch)
            assert (await run.go()).status == "done"
            during = len(server.spares)
            await asyncio.sleep(0.3)
            assert not _http._rest, "given up"
            never.set()
            listener.close()
            return run, during

    monkeypatch.setattr(_http, "SPARE_S", 1.0)
    with caplog.at_level(logging.INFO):
        run, spares = asyncio.run(go())
    assert run.counts["dropped"] == 3 and spares == 1
    assert "no spare connection to 127.0.0.1 (ReadTimeout" in caplog.text


def test_an_unexpected_error_of_the_spare_is_logged_with_its_traceback(caplog):
    async def go():
        c = _http._Client()
        await c.aclose()
        await _http._open_spare(c, "http://127.0.0.1:9/v1")

    with caplog.at_level(logging.INFO):
        asyncio.run(go())
    assert "has been closed" in caplog.text and "Traceback" in caplog.text


# -------------------------------------------------------------- where it is off
@pytest.mark.parametrize(
    "off", [{"ask_early": False}, {"frames_settle": False}, {"frames_per_turn": 2}], ids=lambda c: next(iter(c))
)
def test_nothing_changes_where_it_is_off(off):
    """frames_settle: a Mac client, or an older one."""
    run = Run([CLICK, DONE], settles_at(30), **off)()
    assert run.result.status == "done" and len(run.model.asked) == 2
    assert not [t for t, _ in run.log.rows if t.startswith("early")] and "ask_early" not in run.log.of("run_done")[0]


def test_a_model_that_goes_on_from_the_last_reply_is_asked_once():
    """Gemini Live keeps the conversation in its session: the next request would
    go on from a reply that was dropped."""
    assert GeminiLiveProvider(api_key="k").persist_resumption
    for keeps, sent in [(True, 0), (False, 1)]:
        run = Run([CLICK, DONE], drops)
        run.model.persist_resumption = keeps
        assert run().result.status == "done" and run.counts["sent"] == sent
        assert ("ask_early" in run.log.of("run_done")[0]) == (sent > 0)


@pytest.mark.parametrize("line", ["move 10 10\n", "wait 1\n"])
def test_a_line_that_waits_for_nothing_asks_once(line):
    run = Run([line, DONE], settles_at(30))()
    assert run.result.status == "done" and run.counts["sent"] == 0 and len(run.model.asked) == 2


def test_the_last_turn_asks_nothing_more():
    run = Run([CLICK, CLICK], settles_at(30), max_turns=2)()
    assert run.result.status == "max_turns" and len(run.model.asked) == 2


def test_the_setting(monkeypatch, tmp_path, capsys):
    monkeypatch.chdir(tmp_path)
    assert not Config().ask_early
    monkeypatch.setenv("FREEFALL_ASK_EARLY", "1")
    assert load_config().ask_early
    monkeypatch.delenv("FREEFALL_ASK_EARLY")
    (tmp_path / "freefall.toml").write_text("ask_early = true\n")
    assert not load_config().ask_early, "a cloned repo must not spend the user's money"

    def brains(provider, **cfg):
        session = Session(Config(provider=provider, ask_early=True, **cfg))
        return [session.brain(planning=True).cfg.ask_early for _ in range(2)]

    told = "ask_early does nothing while send_only_new has openai"
    assert brains("fake:demo") == brains("anthropic:claude-opus-5-6") == [True, True], "only the vendor in use counts"
    assert brains("openai:gpt-6-luna", send_only_new=[]) == [True, True]
    assert told not in capsys.readouterr().err
    assert brains("openai:gpt-6-luna") == [False, False]
    assert capsys.readouterr().err.count(told) == 1


@pytest.mark.parametrize("fails", [False, True])
def test_the_brains_log_has_the_counts_of_each_run(fails, monkeypatch, capsys):
    async def run(self, task):
        self.early.update(sent=5, kept=3, dropped=2, saved_ms=123.4)
        if fails:
            raise RuntimeError("broken")

    monkeypatch.setattr(Brain, "run", run)
    said = "asked early: 5 requests, 3 kept, 2 dropped (a vendor can bill those too), 123 ms saved"
    for on in (True, False):
        brain = Session(Config(provider="fake:demo", ask_early=on)).brain(planning=True)
        try:
            asyncio.run(brain.run("test"))
        except RuntimeError:
            assert fails
        assert (said in capsys.readouterr().err) == on


def test_a_log_of_an_error_from_elsewhere_has_its_traceback():
    try:
        raise ValueError("there")
    except ValueError as exc:
        error = exc
    run = Run([DONE], settles_at(30))
    run.brain._failed("a task failed", "x_error", error)
    assert run.log.of("x_error")[0]["traceback"] == "".join(traceback.format_exception(error))
