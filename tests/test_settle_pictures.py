"""How long the brain waits after an action, for a client that sends pictures
quickly after every line (capability `frames.settle`).

The pictures come as the Linux and Windows clients send them (Pace in
clients/core/src/runner.rs): 30 ms after the action and then every 40 ms,
unchanged ones too. No TCP, model or OS input. The upper bounds are generous:
these tests run beside other work.
"""

import asyncio
import math
import time

import pytest
from PIL import Image

from freefall.act.executor import ExecResult
from freefall.capture.gate import encode_jpeg
from freefall.capture.pixels import PixelFrame
from freefall.capture.ring import FrameRing, age
from freefall.commands import parse_line
from freefall.brain.loop import STILL_CHANGING, answer_limit
from freefall.elements import ElementStore, ElementTable
from freefall.types import Frame
from test_brain import DISPLAY, make
from test_server import client

TIMEOUT = 1.5
FIRST, SECOND = (encode_jpeg(Image.new("RGB", (1280, 831), c)) for c in ("red", "blue"))
ASIDE = 1000.0  # the client's clock is ahead of the brain's
SLACK = 0.12  # a busy computer
# How far off a measured time can be, one step of the clock at each end: nothing
# on Linux and macOS, 31 ms by the clock of Windows.
TICKS = 2 * time.get_clock_info("monotonic").resolution
NOTHING = "No visible screen change"
OLDER = "No new screenshot came after your last line"


def run(
    turn,
    look,
    *,
    late=0.0,
    every=0.04,
    fail=None,
    reply_s=0.0,
    meta_s=0.0,
    wait_s=0.0,
    settles=True,
    first=b"old",
    pictures="full",
    busy=lambda ms: None,
):
    """Seconds from the last action of `turn` to the next request, and what
    that request showed and said. `look(ms)`: the screen that long after the
    first action, None when no picture could be taken. `late`: how long each
    picture is on its way, `meta_s`: how long after it its metadata comes
    (None: never). `fail`: this verb is refused. `reply_s`: how long the model
    goes on after its last line. `wait_s`: how long a `wait` line takes.
    `busy(ms)`: what the client says of the picture taken then."""
    brain, provider, _, _ = make(
        [turn, 'done "ok"\n'], dry_run=False, app_response_timeout_s=TIMEOUT, frames_settle=settles, pictures=pictures
    )
    brain.stops_on_failed_line = False  # as the server's brain
    brain.ring = FrameRing(32)  # as the server's
    seen: dict = {}
    jobs = []

    def push(shot, captured):
        changed = brain.ring.newest().jpeg != shot
        f = Frame(shot, 1280, 831, brain.clock.now(), display=DISPLAY, changed=changed, meta={"taken": captured})
        brain.ring.push(f)
        if meta_s is not None:
            asyncio.get_running_loop().call_later(meta_s, tell, f, captured)

    def tell(f, captured):
        f.meta.update(captured=captured + ASIDE, meta_received=True)
        f.meta["busy"] = f.changed and busy((captured - seen["first"]) * 1000)  # as the client says it
        brain.ring.notify()

    async def take():
        at = 0.03
        while at < 5.5:
            await asyncio.sleep(max(0, seen["first"] + at - brain.clock.now()))
            shot, captured = look(round((brain.clock.now() - seen["first"]) * 1000)), brain.clock.now()
            if shot is not None:
                asyncio.get_running_loop().call_later(late, push, shot, captured)
            at += every

    async def execute(cmd, frame):
        if cmd.verb == "wait":
            await asyncio.sleep(wait_s)
        now = brain.clock.now()
        if cmd.verb != "done":
            seen["last"] = now
        if "first" not in seen:
            seen["first"] = now
            jobs.append(asyncio.create_task(take()))
        error = "refused" if cmd.verb == fail else None
        return ExecResult(cmd, posted_t=now, posted_client_t=now + ASIDE, error=error)

    stream = provider.stream

    async def model(*a, **kw):
        if "last" in seen:
            seen.setdefault("asked", brain.clock.now())
            seen.setdefault("shown", brain.ring.newest())
        async for chunk in stream(*a, **kw):
            yield chunk
        if "asked" not in seen:
            await asyncio.sleep(reply_s)

    brain.executor.execute, provider.stream = execute, model

    async def go():
        brain.ring.push(Frame(first, 1280, 831, brain.clock.now(), display=DISPLAY))
        result = await brain.run("test")
        for j in jobs:
            j.cancel()
        assert result.status == "done", result

    asyncio.run(go())
    told = str(provider.calls[1]["messages"][-1].content)
    if settles and OLDER not in told:
        assert seen["shown"].meta["taken"] > seen["last"], "taken after the last action"
    return seen["asked"] - seen["last"], seen["shown"].jpeg, told


def always(shot):
    return lambda ms: shot


def from_ms(when, shot):
    return lambda ms: shot if ms >= when else b"old"


CLICKS = ["click 10 10\n", "double 10 10\n", "drag 10 10 90 90\n", 'open "Notes"\n', "press return\n", 'type "a\\n"\n']
KEYS = ["scroll 10 10 0 100\n", "press tab\n", 'type "abc"\n', "hold shift\n"]
LOOKS = ["move 10 10\n", "wait 1\n", "hold shift\nmove 10 10\nrelease shift\nwait 1\n"]


@pytest.mark.parametrize("line", LOOKS)
@pytest.mark.parametrize("look", [always(b"old"), lambda ms: b"%d" % ms])
def test_after_a_move_or_a_wait_one_picture_will_do(line, look):
    took, _, told = run(line, look)
    assert 0.03 - TICKS < took < 0.1 + SLACK, took
    assert NOTHING not in told


@pytest.mark.parametrize("line", KEYS)
def test_a_key_that_changes_nothing_waits_shortly(line):
    took, _, told = run(line, always(b"old"))
    assert 0.07 - TICKS <= took < 0.15 + SLACK, took
    assert NOTHING not in told


@pytest.mark.parametrize("line", CLICKS)
def test_a_click_that_changes_nothing_waits_longer_and_the_model_hears_how_long(line):
    took, _, told = run(line, always(b"old"))
    assert 0.35 - TICKS <= took < 0.42 + SLACK, took
    if line.startswith(("type", "drag")):
        assert NOTHING not in told
    else:
        watched = float(told.split(NOTHING)[1].split(" in ")[1].split(" s;")[0])
        assert 0.35 - TICKS <= watched <= took + 0.01, told


@pytest.mark.parametrize(
    "line, least", [('type "abc"\n', 0.07), ("scroll 10 10 0 100\n", 0.07), ("click 10 10\n", 0.35)]
)
def test_a_screen_that_has_not_changed_yet_is_said_with_the_time(line, least):
    # The app draws 0.8 s later: "not changed" alone reads as if the line did nothing.
    late = dict(look=lambda ms: SECOND if ms >= 800 else FIRST, first=FIRST, pictures="pieces")
    _, shown, told = run(line, **late)
    assert shown == FIRST
    after = float(told.split("has not changed since the last picture, ")[1].split(" s after your last line.")[0])
    assert least <= after < least + 0.05 + SLACK, told
    # After a `wait` the model knows how long it was.
    _, _, told = run(line + "wait 1\n", **late)
    assert "has not changed since the last picture." in told


def test_every_line_has_a_limit_that_fits_it():
    def limit(line):
        return answer_limit(parse_line(line, width=1280, height=831))

    assert {limit(line.strip()) for line in CLICKS} == {0.35}
    assert {limit(line.strip()) for line in KEYS} == {0.07}
    assert {limit(line) for line in ("move 1 1", "release shift", "release mouse", "wait 1", 'say "x"')} == {None}


@pytest.mark.parametrize("line", ["click 10 10\n", "press tab\n", 'type "abc"\n'])
def test_a_changed_screen_goes_out_with_the_first_picture_like_the_one_before(line):
    took, shown, told = run(line, always(b"new"))
    assert shown == b"new" and NOTHING not in told
    assert 0.06 - TICKS < took < 0.1 + SLACK, took


def test_a_click_that_shows_a_little_later_is_not_missed():
    took, shown, told = run("click 10 10\n", from_ms(250, b"new"))
    assert shown == b"new" and NOTHING not in told
    assert 0.28 - TICKS < took < 0.36 + SLACK, took


def test_a_change_after_the_wait_is_not_denied():
    # The page came after 0.8 s: the model heard only what was true by then.
    took, shown, told = run("click 10 10\n", from_ms(800, b"new"))
    assert shown == b"old" and took < 0.42 + SLACK
    assert " s; it may still be loading" in told


def test_a_screen_that_keeps_changing_is_taken_as_it_is():
    for line in ("click 10 10\n", "press tab\n"):
        took, shown, _ = run(line, lambda ms: b"%d" % ms)
        assert 0.13 - TICKS <= took < 0.19 + SLACK, (line, took)
        assert int(shown) >= 130, "not the first one"


def test_the_model_hears_that_the_screen_was_still_changing():
    # A page that scrolls smoothly for 0.3 s: a click where a button is now would miss it.
    took, shown, told = run("scroll 10 10 0 300\n", lambda ms: b"%d" % min(ms, 300))
    assert int(shown) < 300 and took < 0.19 + SLACK and STILL_CHANGING in told
    # One that jumps there, or does not move, stands still.
    for look in (always(b"new"), always(b"old")):
        assert STILL_CHANGING not in run("scroll 10 10 0 300\n", look)[2]
    # After a `wait` one picture is not enough to tell.
    assert STILL_CHANGING not in run("wait 1\n", lambda ms: b"%d" % ms)[2]


def test_long_text_gets_time_until_its_last_letters_are_drawn():
    def drawn(ms):
        return b"%d" % min(ms // 20, 25)  # done after 0.5 s

    for line in ('type "%s"\n' % ("a" * 200), 'type "%s"\npress tab\n' % ("a" * 200)):
        took, shown, _ = run(line, drawn)
        assert shown == b"25" and 0.6 - TICKS < took < 0.7 + SLACK, (took, shown)
    # A busy app pauses while it draws: two equal pictures are not the end yet.
    took, shown, _ = run('type "%s"\\n' % ("a" * 200), lambda ms: b"%d" % min(ms // 80, 5))
    assert shown == b"5" and 0.5 - TICKS <= took < 0.6 + SLACK, (took, shown)
    # Short text does not wait for that.
    took, _, _ = run('type "%s"\\n' % ("a" * 20), always(b"new"))
    assert took < 0.1 + SLACK, took
    # Not for ever, and a `wait` ends it.
    took, _, _ = run('type "%s"\n' % ("a" * 200), lambda ms: b"%d" % ms)
    assert 1.1 <= took < 1.2 + SLACK, took
    took, _, _ = run('type "%s"\nwait 1\n' % ("a" * 200), lambda ms: b"%d" % ms)
    assert took < 0.1 + SLACK, took


def test_text_that_shows_late_is_waited_for_only_while_no_processor_is_free():
    line = 'type "%s"\n' % ("a" * 300)

    def drawn(ms):  # done after 2 s, with a pause of 0.1 s before the end
        return b"%d" % min(43 if 1720 <= ms < 1820 else ms // 40, 50)

    took, shown, _ = run(line, drawn, busy=lambda ms: True)
    assert shown == b"50" and 2.1 < took < 2.25 + SLACK, (took, shown)
    # On any other computer the wait is what it was.
    for no in (lambda ms: None, lambda ms: False, lambda ms: "yes", lambda ms: ms < 1000):
        took, shown, _ = run(line, drawn, busy=no)
        assert shown != b"50" and took < TIMEOUT + SLACK, (took, shown)
    # A short text on a busy computer: as soon as the screen stands still.
    took, shown, _ = run('type "%s"\n' % ("a" * 100), lambda ms: b"%d" % min(ms // 40, 20), busy=lambda ms: True)
    assert shown == b"20" and 0.8 - TICKS < took < 0.95 + SLACK, (took, shown)
    # A video and a busy computer: not for ever.
    took, _, told = run(line, lambda ms: b"%d" % ms, busy=lambda ms: True)
    assert 3 * TIMEOUT - 0.1 - TICKS < took < 3 * TIMEOUT + SLACK and STILL_CHANGING in told, took
    # Not for a click, and not when nothing changes.
    took, _, _ = run("click 10 10\n", lambda ms: b"%d" % ms, busy=lambda ms: True)
    assert took < 0.19 + SLACK, took
    took, _, _ = run(line, always(b"old"), busy=lambda ms: True)
    assert took < 0.15 + SLACK, took


def test_a_long_wait_remembers_the_change_after_its_picture_left_the_ring():
    """Text that is drawn with pauses: once the ring forgot the first pictures, an
    unchanged one of the pause looked like a screen that never changed."""

    async def go():
        ring = FrameRing(8)
        waiting = asyncio.create_task(ring.wait_settled((0.0, 0.0), (0.0, 0.0), 0.07, 0.5, 300))
        await asyncio.sleep(0)
        for i in range(1, 25):  # every third one is new: 120 ms are no standstill of 150 ms
            ring.push(Frame(b"", 1, 1, i / 25, changed=i % 3 == 1, meta={"captured": i / 25}))
            await asyncio.sleep(0)
        assert not waiting.done(), waiting
        for i in range(25, 32):  # the end: the screen stands still from 1 s on
            ring.push(Frame(b"", 1, 1, i / 25, changed=i == 25, meta={"captured": i / 25}))
            await asyncio.sleep(0)
        return await waiting

    assert asyncio.run(go()).t == 29 / 25


def test_the_picture_before_a_line_is_not_its_answer():
    """The client sends one before the first line of a reply, `busy` when the text
    of the reply before is still being drawn. It may come after the line ran."""

    async def go(changed_at):
        ring, posted = FrameRing(32), (0.0, 0.0)
        waits = [
            asyncio.create_task(w)
            for w in (ring.wait_settled(posted, posted, 0.07, 0.3, 5), ring.wait_answer(posted, posted, 0.3))
        ]
        await asyncio.sleep(0)
        ring.push(Frame(b"", 1, 1, 0.01, changed=True, meta={"captured": -0.01, "busy": True}))
        for i in range(1, 8):
            t = 0.04 * i
            ring.push(Frame(b"", 1, 1, t, changed=i == changed_at, meta={"captured": t}))
            await asyncio.sleep(0)
        return [round(f.t / 0.04) for f in await asyncio.gather(*waits)]

    # Nothing changed: after 0.07 s, and 0.1 s for a request sent early.
    assert asyncio.run(go(None)) == [2, 3]
    # A change of its own: the next picture that equals it.
    assert asyncio.run(go(1)) == [2, 1]


def test_a_line_after_a_click_does_not_end_the_wait_for_the_click():
    for after in ("press tab\n", "move 20 20\n", "release shift\n"):
        took, shown, _ = run("click 10 10\n" + after, from_ms(200, b"page"))
        assert shown == b"page" and 0.25 - TICKS < took < 0.32 + SLACK, (after, took)
    # The model waited itself: no more on top, and what it hears is true.
    took, _, told = run("click 10 10\nwait 200\n", always(b"old"), wait_s=0.2)
    assert took < 0.1 + SLACK, took
    assert f"{NOTHING} after click 10 10 in 0.2" in told
    _, _, told = run("click 10 10\nwait 200\n", from_ms(100, b"page"), wait_s=0.2)
    assert NOTHING not in told


def test_a_refused_line_is_not_waited_for_as_if_it_ran():
    took, _, told = run("click 10 10\n", always(b"old"), fail="click")
    assert took < 0.1 + SLACK and NOTHING not in told


def test_time_the_model_spends_after_its_last_line_counts():
    took, _, told = run("click 10 10\n", always(b"old"), reply_s=0.6)
    assert took < 0.6 + SLACK and NOTHING in told
    took, shown, _ = run("click 10 10\n", always(b"page"), reply_s=0.6)
    assert shown == b"page" and took < 0.6 + SLACK, took


def test_late_pictures_are_judged_by_when_they_were_taken():
    # Each is 0.3 s on its way: run() checks that none from before the last
    # line is taken for one after it.
    took, _, _ = run("move 10 10\n", always(b"old"), late=0.3)
    assert 0.32 - TICKS < took < 0.4 + SLACK, took
    took, shown, _ = run("click 10 10\n", from_ms(90, b"new"), late=0.3)
    assert shown == b"new" and 0.43 - TICKS < took < 0.5 + SLACK, took
    # Metadata after the picture: only then is it known when it was taken.
    took, _, _ = run("move 10 10\n", always(b"old"), meta_s=0.05)
    assert 0.07 - TICKS < took < 0.15 + SLACK, took


def test_a_change_from_before_the_click_is_not_its_answer():
    # The client sends what changed while the model was thinking (a clock) just
    # before the click. The pictures after it look the same: nothing happened.
    ring = FrameRing(32)

    def push(shot, captured):
        changed = ring.newest() is None or ring.newest().jpeg != shot
        ring.push(Frame(shot, 1, 1, captured, changed=changed, meta={"captured": captured}))

    async def settled(shots):
        for shot, captured in shots:
            push(shot, captured)
        posted = (10.0, 10.0)
        return await ring.wait_settled(posted, posted, 0.35, 0)

    before = [(b"12:00", 9.0), (b"12:01", 9.99)]
    assert asyncio.run(settled([*before, (b"12:01", 10.03), (b"12:01", 10.07)])) is None
    assert asyncio.run(settled([(b"12:01", 10.36)])).t == 10.36


def test_pictures_that_take_long_are_waited_for():
    took, _, told = run("click 10 10\n", always(b"old"), every=0.34, late=0.3)
    assert 0.67 - TICKS < took < 0.72 + SLACK and NOTHING in told, (took, told)
    took, shown, _ = run("press tab\n", always(b"new"), every=0.34, late=0.3)
    assert shown == b"new" and took < 0.72 + SLACK, took


@pytest.mark.parametrize("line", ["click 10 10\n", "press tab\n", "move 10 10\n"])
@pytest.mark.parametrize("meta_s", [0.0, None])
def test_without_a_new_picture_nothing_is_said_about_the_screen(line, meta_s):
    # None can be taken, or the client never says when it took them.
    took, _, told = run(line, always(None if meta_s == 0.0 else b"new"), meta_s=meta_s)
    assert TIMEOUT - 0.05 - TICKS < took < TIMEOUT + SLACK, took
    assert OLDER in told and NOTHING not in told


def test_a_few_missing_pictures_cost_only_their_time():
    took, _, told = run("click 10 10\n", lambda ms: None if ms < 500 else b"old")
    assert 0.5 - TICKS < took < 0.6 + SLACK and NOTHING in told, (took, told)
    # One came, too early to tell, and then no more: nothing is claimed.
    took, _, told = run("click 10 10\n", lambda ms: b"old" if ms < 90 else None)
    assert TIMEOUT - 0.05 - TICKS < took < TIMEOUT + SLACK, took
    assert NOTHING not in told and OLDER not in told
    # The change came and then no picture any more: the wait still ends.
    took, shown, _ = run("click 10 10\n", lambda ms: b"new" if ms < 60 else None)
    assert shown == b"new" and took < TIMEOUT + SLACK, took


def test_age_uses_the_clients_clock_when_it_has_one():
    f = Frame(b"", 1, 1, 5.0, meta={"captured": 1.5})
    assert age(f, (4.0, 1.0)) == 0.5
    assert age(f, (4.0, None)) == 1.0
    assert age(Frame(b"", 1, 1, 5.0), (4.0, 1.0)) == -math.inf


def test_a_turn_without_actions_does_not_wait_for_an_older_action():
    brain, provider, _, _ = make(
        ["click 10 10\n", 'note "x"\n', 'done "ok"\n'],
        dry_run=False,
        app_response_timeout_s=0.5,
        frames_settle=True,
    )
    start = time.monotonic()
    assert asyncio.run(brain.run("test")).status == "done"
    assert 0.45 - TICKS < time.monotonic() - start < 0.95, "the click's wait, once"


def test_only_the_capability_turns_it_on():
    async def go(capabilities):
        async with client("background", platform="linux", capabilities=capabilities) as (_, s):
            return s.brain().cfg.frames_settle

    assert asyncio.run(go(["ax.query", "frames.settle"])) is True
    assert asyncio.run(go(["ax.query"])) is False


def test_a_client_that_leaves_out_unchanged_pictures_is_judged_as_before():
    # The Mac app: the first change is taken at once, and no key ends early.
    took, _, _ = run("click 10 10\n", from_ms(90, b"new"), settles=False)
    assert took < 0.1 + SLACK, took
    took, _, told = run("press tab\n", always(None), settles=False)
    assert TIMEOUT - 0.05 - TICKS < took < TIMEOUT + SLACK, took
    assert OLDER not in told


def turn_with_table(sent, *, settles=True, ready=None):
    """The picture and the message of one request in --private. Frame 1 is the
    newest when the turn begins. `sent`: what comes 10 ms later, frames as
    (seq, colour), None for the same picture as before, and the table of a
    frame as its seq. Frames come as pixels, as from a client on this computer."""
    brain, provider, _, _ = make(['done "ok"\n'], frames_settle=settles, pictures="full")
    brain.ring, brain.elements, brain.frame_ready = FrameRing(32), ElementStore(), ready
    kept = []

    def frame(seq, colour):
        if colour is not None:
            kept.append(Image.new("RGB", (100, 80), colour))
        del kept[:-8]  # as the session keeps them (Session._pictures)
        f = PixelFrame(kept[-1], brain.clock.now(), display=DISPLAY, changed=colour is not None)
        brain.ring.push(f, seq=seq)

    def table(seq):
        button = dict(n=1, role="button", title=f"of {seq}", x=4, y=10, w=20, h=16)
        brain.elements.receive(dict(table=f"t{seq}", frame_seq=seq, frame=[100, 80], elements=[button]))

    def rest():
        for what in sent:
            table(what) if isinstance(what, int) else frame(*what)

    shown = []
    stream = provider.stream

    async def model(messages, *, images=(), **kw):
        shown.append(images[-1].picture().getpixel((0, 0)))
        async for chunk in stream(messages, images=images, **kw):
            yield chunk

    provider.stream = model

    async def go():
        table(0)
        frame(1, RED)
        asyncio.get_running_loop().call_later(0.01, rest)
        assert (await brain.run("test")).status == "done"

    asyncio.run(go())
    return shown[0], str(provider.calls[0]["messages"][-1].content)


RED, GREEN, BLUE = (255, 0, 0), (0, 255, 0), (0, 0, 255)


def test_the_model_gets_the_elements_of_the_picture_it_gets():
    shown, told = turn_with_table([1])
    assert shown == RED and "of 1" in told
    # The client was still reading, and read the elements of a newer picture.
    shown, told = turn_with_table([(2, GREEN), (3, BLUE), 3])
    assert shown == BLUE and "of 3" in told
    # One that came after that table is not waited for.
    shown, told = turn_with_table([(2, GREEN), 2, (3, BLUE)])
    assert shown == GREEN and "of 2" in told
    # More pictures than the session keeps: the one of the table is still there.
    shown, told = turn_with_table([(s, (s, 0, 0)) for s in range(2, 20)] + [19])
    assert shown == (19, 0, 0) and "of 19" in told


def test_a_table_that_is_late_is_left_out_when_the_screen_changed():
    shown, told = turn_with_table([])
    assert shown == RED and "of 0" not in told and "Elements" not in told
    # Other clients send none for some pictures: judged as before.
    _, told = turn_with_table([], settles=False)
    assert "of 0" in told


def test_a_table_from_before_the_oldest_kept_picture_is_left_out():
    # The app took so long that the picture that changed is not in the ring any more.
    brain, *_ = make('done "ok"\n', frames_settle=True)
    brain.ring = FrameRing(32)
    for seq in range(1, 60):
        brain.ring.push(Frame(b"new", 100, 80, 0.0, changed=seq == 2), seq=seq)
    for seq, left_out in ((1, True), (20, True), (27, False), (59, False)):
        frame, table = brain._frame_of_table(brain.ring.newest(), ElementTable("t", seq, 100, 80, {}))
        assert frame.seq == 59
        assert (table is None) == left_out, seq


def test_a_picture_the_app_holds_back_is_not_shown_for_its_table():
    shown, told = turn_with_table([(2, GREEN), 2], ready=lambda f: f.seq < 2)
    assert shown == RED and "of 2" not in told


def test_a_table_whose_picture_is_gone_is_left_out():
    # Many changed pictures at once: the session kept only the newest ones.
    shown, told = turn_with_table([(s, (s, 0, 0)) for s in range(2, 20)] + [2])
    assert shown == RED and "of 2" not in told
    # Nor is it in the ring any more.
    shown, told = turn_with_table([(s, (s, 0, 0)) for s in range(2, 60)] + [2])
    assert shown == RED and "of 2" not in told
