"""One full screenshot, then only what changed, in a conversation that only
grows (brain/conversation.py).

Offline: scripted planner, real JPEG screens drawn with Pillow, dry-run
backend. The adapters' own payload builders make the requests compared here.
"""

import asyncio
from contextlib import nullcontext
import json
from io import BytesIO

import pytest
from PIL import Image, ImageChops, ImageDraw

import test_providers
from test_providers import cfg_with, collect, sse

from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain import Brain, BrainConfig
from freefall.brain.conversation import (
    CELL,
    Conversation,
    MAX_PICTURES,
    NOISE,
    NO_PICTURE,
    _islands,
    changed_boxes,
    describe,
    text_tokens,
)
from freefall.brain.prompt import NO_ELEMENTS
from freefall.capture.gate import encode_jpeg
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.commands import parse_line
from freefall.config import ConfigError, load_config
from freefall.elements import ElementStore
from freefall.providers import anthropic, gemini, get_provider, openai_responses
from freefall.providers.base import Apart, ProviderError, picture_tokens
from freefall.providers.fake import FakeProvider
from freefall.safety.killswitch import KillSwitch
from freefall.server.dispatch import stale
from freefall.types import DisplayGeometry, Frame

mock = test_providers.mock  # the fixture that answers HTTP requests in memory

W, H = 1280, 800
FULL = picture_tokens(W, H)


def screen(*marks, size=(W, H), shift=0):
    """A dashboard-like picture; `marks` are (box, colour) drawn over it."""
    im = Image.new("RGB", size, "#ffffff")
    d = ImageDraw.Draw(im)
    for i in range(0, size[1], 40):
        d.rectangle((40, i - shift, 40 + (i * 7) % 600, i - shift + 14), fill="#305090")
        d.text((700, i - shift), f"row {i} total {i * 37}", fill="#202020")
    for box, colour in marks:
        d.rectangle(box, fill=colour)
    return im


def frame(im, t=0.0, **kw):
    buf = BytesIO()
    im.save(buf, "JPEG", quality=70)
    return Frame(buf.getvalue(), *im.size, t, **kw)


def pixels(f):
    return Image.open(BytesIO(f.jpeg)).convert("RGB")


def worst(a, b):
    """The largest difference in any colour channel."""
    return max(hi for _, hi in ImageChops.difference(a, b).getextrema())


class Planner(FakeProvider):
    """Scripted replies. After each one the next of `screens` is on screen."""

    max_pictures = 400

    def __init__(self, replies, screens=()):
        super().__init__(script=replies)
        self.screens = list(screens)
        self.requests = []  # (messages, images) as the adapter gets them
        self.ring = self.after = None

    async def stream(self, messages, *, images=(), **kw):
        self.requests.append((list(messages), list(images)))
        async for piece in super().stream(messages, images=images, **kw):
            yield piece
        if self.screens:
            self.ring.push(self.screens.pop(0))
        if self.after:
            self.after(len(self.requests))


def brain_for(provider, first, **cfg):
    clock, ks, ring = SessionClock(), KillSwitch(), FrameRing()
    ring.push(first)
    provider.ring = ring
    return Brain(
        provider=provider,
        decider=None,
        ring=ring,
        executor=Executor(DryRunBackend(), clock, ks),
        clock=clock,
        killswitch=ks,
        config=BrainConfig(**{"max_turns": 30, **cfg}),
        printer=lambda msg: None,
    )


def talk(replies, screens, **cfg):
    """Run the replies, one per screen; returns the requests and the brain."""
    provider = Planner([*replies, "done ok\n"], [s if isinstance(s, Frame) else frame(s) for s in screens[1:]])
    first = screens[0] if isinstance(screens[0], Frame) else frame(screens[0])
    brain = brain_for(provider, first, **cfg)
    asyncio.run(brain.run("check the totals"))
    return provider.requests, brain


def is_new(request):
    """A conversation of its own: the instructions and one message with a full picture."""
    messages, images = request
    return (
        len(messages) == 2 and (images[0].width, images[0].height) >= (W // 2, H // 2) and "piece" not in images[0].meta
    )


def is_full(request):
    """The whole screen, after everything before it."""
    messages, images = request
    return len(messages) > 2 and len(images) == 1 and "whole" in images[0].meta


DOT = (500, 300, 520, 316)


# ------------------------------------------------------------------ the box


def boxes(a, b):
    return changed_boxes(pixels(frame(a)), pixels(frame(b)), picture_tokens)


def inside(small, big):
    return big[0] <= small[0] and big[1] <= small[1] and big[2] >= small[2] and big[3] >= small[3]


@pytest.mark.parametrize("mark", [DOT, (320, 320, 639, 559)])  # small, and as wide and high as whole cells
def test_the_box_holds_the_change_with_room_around_it(mark):
    # Without JPEG, whose colours spill into the next block.
    (box,) = changed_boxes(screen(), screen((mark, "red")), picture_tokens)
    assert inside((mark[0] - 16, mark[1] - 16, mark[2] + 17, mark[3] + 17), box)
    assert all(v % 16 == 0 for v in box)
    assert picture_tokens(box[2] - box[0], box[3] - box[1]) < FULL / 4


@pytest.mark.parametrize("size", [(1280, 800), (1279, 803), (1280, 831), (150, 90)])
@pytest.mark.parametrize("corner", ["top left", "top right", "bottom left", "bottom right"])
def test_a_change_in_a_corner_stays_whole_and_on_the_screen(size, corner):
    w, h = size
    x = 0 if "left" in corner else w - 3
    y = 0 if "top" in corner else h - 3
    (box,) = boxes(screen(size=size), screen(((x, y, x + 2, y + 2), "red"), size=size))
    assert inside((x, y, x + 3, y + 3), box) and inside(box, (0, 0, w, h))


def test_a_blinking_cursor_is_one_small_piece():
    # Often the only proof that a click put the focus in a field.
    (box,) = boxes(screen(), screen(((600, 402, 600, 416), "black")))
    assert inside((600, 402, 601, 417), box)
    assert picture_tokens(box[2] - box[0], box[3] - box[1]) < FULL / 15


def test_two_far_apart_changes_are_two_pieces():
    a, b = (60, 60, 90, 80), (1100, 700, 1150, 720)
    one, two = boxes(screen(), screen((a, "red"), (b, "red")))
    assert inside(a, one) and inside(b, two)


def test_there_are_at_most_three_pieces_and_none_leaves_a_change_out():
    marks = [(x, y, x + 20, y + 12) for x, y in [(30, 30), (1200, 40), (40, 740), (1190, 750), (620, 380)]]
    found = boxes(screen(), screen(*((m, "red") for m in marks)))
    assert len(found) <= 3
    assert all(any(inside(m, box) for box in found) for m in marks)


def test_changes_side_by_side_are_one_piece():
    assert len(boxes(screen(), screen((DOT, "red"), ((540, 300, 560, 316), "red")))) == 1


def test_changes_all_over_do_not_take_long_to_join():
    marks = [((x, y, x + 4, y + 4), "red") for x in range(8, W, 64) for y in range(8, H, 64)]
    assert boxes(screen(), screen(*marks)) == [(0, 0, W, H)]


@pytest.mark.parametrize(
    "cells, groups",
    [
        ("#.#.#/#.#.#/#####", [(0, 0, 5, 3)]),  # they meet in the last row
        ("#####/#.#.#/#.#.#", [(0, 0, 5, 3)]),
        ("#.../.#../..#.", [(0, 0, 3, 3)]),  # corner to corner
        ("#..#/#..#", [(0, 0, 1, 2), (3, 0, 4, 2)]),
        ("##/../##", [(0, 0, 2, 1), (0, 2, 2, 3)]),
        ("..../....", []),
    ],
)
def test_cells_that_touch_are_one_group(cells, groups):
    rows = cells.split("/")
    # A cell with one changed pixel is only a little lit.
    lit = Image.frombytes("L", (len(rows[0]), len(rows)), bytes(c == "#" for row in rows for c in row))
    found = sorted(_islands(lit, (20, 30), (4000, 4000)))
    assert len(found) == len(groups)
    for (left, top, right, bottom), box in zip(groups, found):
        assert inside(((30 + left) * CELL, (20 + top) * CELL, (30 + right) * CELL, (20 + bottom) * CELL), box)


def test_noise_is_not_a_change_and_a_faint_hover_is():
    plain = Image.new("RGB", (W, H), "#ffffff")
    assert changed_boxes(plain, Image.new("RGB", (W, H), (255 - NOISE,) * 3), picture_tokens) == []
    hover = plain.copy()
    ImageDraw.Draw(hover).rectangle((300, 300, 600, 330), fill="#f5f5f5")
    assert len(changed_boxes(plain, hover, picture_tokens)) == 1


# --------------------------------------------------------- what the model gets


def test_after_the_first_picture_only_the_piece_that_changed_goes_out():
    now = frame(screen((DOT, "red")))
    requests, _ = talk(["c 510 308\n"], [screen(), now])
    (_, first), (messages, images) = requests
    assert len(first) == 1 and first[0].width == W
    assert [m.role for m in messages] == ["system", "user", "assistant", "user"]
    assert messages[2].content == "c 510 308\n"
    (piece,) = images
    x0, y0, x1, y1 = piece.meta["piece"]
    # Full scale, cut from the same place of the screen.
    assert (piece.width, piece.height) == (x1 - x0, y1 - y0) == pixels(piece).size
    assert worst(pixels(piece).resize((20, 20)), pixels(now).crop((x0, y0, x1, y1)).resize((20, 20))) < 12
    told = messages[-1].content
    assert f"image 1 of this message is {x0} {y0} {x1 - x0} {y1 - y0}" in told
    assert "The rest of the screen is unchanged" in told and "never inside a piece" in told
    # What was said once is not said again; what ran is.
    assert "Task:" not in told and "Screenshot:" not in told and "Mode:" not in told
    assert "Confirmed commands:\nc 510 308 (ok" in told and "Turn 2 of 30." in told


def test_a_piece_is_never_shrunk():
    wide = (100, 300, 900, 420)
    requests, _ = talk(["c 1 1\n"], [screen(), screen((wide, "red"))])
    (piece,) = requests[1][1]
    x0, y0, x1, y1 = piece.meta["piece"]
    assert inside(wide, (x0, y0, x1, y1))
    assert pixels(piece).size == (piece.width, piece.height) == (x1 - x0, y1 - y0)


def test_a_piece_is_packed_tighter_with_the_same_pixels():
    (piece,) = Conversation("", frame(screen())).pieces(frame(screen((DOT, "red"))), picture_tokens)
    now = pixels(frame(screen((DOT, "red")))).crop(piece.meta["piece"])
    plain = encode_jpeg(now, 90)
    assert len(piece.jpeg) < len(plain)
    with Image.open(BytesIO(plain)) as im:
        assert ImageChops.difference(im.convert("RGB"), pixels(piece)).getbbox() is None


def test_what_ran_is_told_once():
    requests, _ = talk(["c 1 1\n", "c 2 2\n"], [*SMALL, screen()])
    told = requests[2][0][-1].content
    assert "c 2 2 (ok" in told and "c 1 1" not in told


def test_a_grid_model_reads_the_area_on_its_own_grid():
    piece = Frame(b"", 320, 208, 0, meta={"piece": (640, 400, 960, 608)})
    told = describe([piece], Frame(b"", W, H, 0), grid=True)
    assert "0-1000 grid" in told and "image 1 of this message is 500 500 250 260." in told


def test_nothing_changed_sends_no_picture():
    same = frame(screen())
    requests, _ = talk(["c 10 10\n"], [same, Frame(same.jpeg, W, H, 1.0)])
    messages, images = requests[1]
    assert images == [] and len(messages) == 4
    assert "The screen has not changed since the last picture." in messages[-1].content


def test_another_page_goes_on_with_a_full_picture():
    requests, _ = talk(["s 600 400 0 300\n"], [screen(), screen(shift=17)])
    assert is_full(requests[1])
    messages = requests[1][0]
    assert [m.role for m in messages] == ["system", "user", "assistant", "user"]
    assert messages[1].images and messages[2].content == "s 600 400 0 300\n"
    assert "the whole of it is attached" in messages[-1].content and "s 600 400 0 300 (ok" in messages[-1].content
    assert "Task: " not in messages[-1].content, "said once"


def test_small_changes_that_were_ignored_add_up():
    """Compared with what the model has, not with the frame before."""
    greys = [Image.new("RGB", (W, H), "white") for _ in range(4)]
    for i, im in enumerate(greys):
        ImageDraw.Draw(im).rectangle((400, 400, 480, 430), fill=(255 - 5 * i,) * 3)
    requests, _ = talk(["c 1 1\n"] * 3, greys)
    assert [len(images) for _, images in requests] == [1, 0, 1, 0]


def test_the_model_has_the_same_picture_as_the_frame_its_clicks_are_checked_against():
    screens = [frame(im) for im in (screen(), screen((DOT, "red")), screen((DOT, "blue"), ((60, 60, 90, 80), "red")))]
    requests, _ = talk(["c 510 308\n"] * 2, screens)
    has = pixels(requests[0][1][0])
    for (_, images), now in zip(requests[1:], screens[1:]):
        for piece in images:
            has.paste(pixels(piece), piece.meta["piece"])
        # The pieces are encoded once more, so edges of text may differ a little.
        assert ImageChops.difference(has, pixels(now)).convert("L").point(lambda v: v > 40 and 255).getbbox() is None
    # A change under the target after that is still caught, one elsewhere is not.
    line = parse_line("click 510 308")
    later = frame(screen((DOT, "green"), ((60, 60, 90, 80), "red")))
    assert stale(line, screens[2], later, 5.0)
    assert not stale(line, screens[2], frame(screen((DOT, "blue"))), 5.0)


def test_a_hidden_area_never_shows_in_a_piece():
    secret, hidden = "#ff00ff", (600, 200, 900, 400)
    real = [screen((hidden, secret), ((560, 280, 590 + i, 300), "green")) for i in range(1, 9, 3)]
    sent = []
    for im in real:  # what the client does before it sends a frame
        ImageDraw.Draw(im).rectangle(hidden, fill="black")
        sent.append(im)
    requests, _ = talk(["c 570 290\n"] * 2, sent)
    pieces = [p for _, images in requests[1:] for p in images]
    assert len(pieces) == 2
    for p in pieces:
        x0, y0, x1, y1 = p.meta["piece"]
        assert x1 > hidden[0] + 32 and y0 < hidden[3], "the piece must reach into the hidden area"
        over = pixels(p).crop((hidden[0] + 8 - x0, max(hidden[1] + 8, y0) - y0, x1 - x0, min(hidden[3] - 8, y1) - y0))
        assert max(hi for _, hi in over.getextrema()) < 24


def test_a_zoom_is_numbered_after_the_pieces_of_its_message():
    requests, _ = talk(["i 480 290 64 40\n"], [screen(), screen((DOT, "red"))])
    messages, images = requests[1]
    assert len(images) == 2
    assert "Image 2 of this message shows inspect (480, 290, 544, 330)" in messages[-1].content
    assert messages[-1].content.count("Use image") == 0


def test_a_missing_element_list_does_not_start_again_and_is_said():
    """A busy app: for one picture no list came, or an empty one."""
    save = dict(n=1, role="button", title="Save", x=4, y=10, w=20, h=16)
    lists = [[save], [], [save], [save]]
    provider = Planner(["m 5 5\n", "m 6 6\n", "m 7 7\n", "done ok\n"], [frame(screen()) for _ in range(3)])
    brain = brain_for(provider, frame(screen()))
    brain.elements = ElementStore()

    def table(n):
        if n < len(lists):
            seq = brain.ring.seq
            brain.elements.receive(dict(table=f"t{n}", frame_seq=seq, frame=[W, H], elements=lists[n]))

    provider.after = table
    table(0)
    asyncio.run(brain.run("save it"))
    assert [is_new(r) for r in provider.requests] == [True, False, False, False]
    told = [messages[-1].content for messages, _ in provider.requests]
    assert ['#1 button "Save"' in t for t in told] == [True, False, True, False]
    assert [NO_ELEMENTS in t for t in told] == [False, True, False, False]


def test_without_element_lists_nothing_is_said_about_them():
    requests, _ = talk(["m 5 5\n", "m 6 6\n"], [screen()] * 3)
    assert not any("lements" in m.content for messages, _ in requests for m in messages)


def test_a_line_that_is_gone_is_said_to_be_gone():
    requests, _ = talk(["h shift\n", "u shift\n", "w 1\n"], [screen()] * 4)
    told = [messages[-1].content for messages, _ in requests]
    assert "Held down: shift" in told[1]
    assert "Held down: none" in told[2]
    assert "Held down" not in told[0] and "Held down" not in told[3]


def test_a_private_hint_stays_out_of_the_log_in_every_message():
    provider = Planner(["c 1 1\n", "done ok\n"], [frame(screen())])
    brain = brain_for(provider, frame(screen()))
    brain.hints = brain.private_hints = ["the user likes tea"]
    logged = []
    brain._log = lambda kind, **kw: logged.append((kind, kw))
    asyncio.run(brain.run("check"))
    assert "likes tea" in provider.requests[0][0][-1].content
    assert "likes tea" not in str(logged)


# --------------------------------------------------- when it starts again


SMALL = [screen(), screen((DOT, "red"))]


def test_another_window_size_goes_on_with_a_full_picture():
    requests, _ = talk(["c 1 1\n"], [screen(), screen(size=(1024, 768))])
    assert is_full(requests[1]) and requests[1][1][0].width == 1024
    assert "Screenshot: 1024x768" in requests[1][0][-1].content


@pytest.mark.parametrize("key", ["display", "region"])
def test_another_display_or_region_is_shown_whole(key):
    a, b = ({"display": 1}, {"display": 2}) if key == "display" else ({key: [0, 0, 9, 9]}, {key: [5, 0, 9, 9]})
    requests, _ = talk(["c 1 1\n"], [frame(SMALL[0], meta=a), frame(SMALL[1], meta=b)])
    assert is_full(requests[1])
    # Not known yet (the metadata comes after the picture) is not another one.
    requests, _ = talk(["c 1 1\n"], [frame(SMALL[0], meta=a), frame(SMALL[1])])
    assert not is_full(requests[1])


class Notes:
    """The user's notes, for Mail only (app_notes.AppNotes)."""

    def for_app(self, name):
        return ("Mail", ["Sign as Sam"]) if name == "Mail" else None


def _in_apps(apps, notes=None):
    """One small change a turn, with another entry of `apps` in front (or shared) on each."""
    provider = Planner(
        ["c 1 1\n"] * (len(apps) - 1) + ["done ok\n"], [frame(SMALL[i % 2]) for i in range(1, len(apps))]
    )
    brain = brain_for(provider, frame(SMALL[0]))
    brain.app_notes = notes
    brain.notes_app = lambda: apps[min(len(provider.requests), len(apps) - 1)]
    asyncio.run(brain.run("check"))
    return provider.requests


@pytest.mark.parametrize("after", ["Notes", None])
def test_the_notes_for_an_app_never_go_out_again_for_another_one(after):
    first, second = _in_apps(["Mail", after], Notes())
    assert "Sign as Sam" in first[0][-1].content
    assert is_new(second) and not any("Sign as Sam" in m.content for m in second[0])


def test_the_notes_for_an_app_are_told_once_while_it_stays():
    requests = _in_apps(["Mail"] * 3, Notes())
    assert [is_new(r) for r in requests] == [True, False, False]
    assert sum(m.content.count("Sign as Sam") for m in requests[-1][0]) == 1


def test_another_app_starts_again_and_an_unknown_one_does_not():
    assert [is_new(r) for r in _in_apps(["Mail", None, "Mail", "Notes"])] == [True, False, False, True]
    assert [is_new(r) for r in _in_apps([None, "Mail", "Notes"])] == [True, False, True]


def test_another_captured_display_is_shown_whole():
    shown = [frame(im, display=DisplayGeometry(i, 0, 0, W, H, 1)) for i, im in enumerate(SMALL)]
    requests, _ = talk(["c 1 1\n"], shown)
    assert is_full(requests[1])


@pytest.mark.parametrize("reason", ["user key_down", "command rejected"])
def test_a_takeover_or_a_rejected_line_forgets_nothing(reason):
    provider = Planner(["c 1 1\n", "done ok\n"], [frame(SMALL[1])])
    brain = brain_for(provider, frame(SMALL[0]))
    provider.after = lambda n: n == 1 and brain.interrupt(reason)
    asyncio.run(brain.run("check"))
    # The script's last chunk is out before the interrupt, so the reply is whole.
    messages, _ = provider.requests[1]
    assert len(messages) == 4 and "Task: check" in messages[1].content


@pytest.mark.parametrize("reply", ["c 1 1\nc 640 3", "c 1 1\n", "I will look at the page first."])
def test_after_a_bad_reply_it_goes_on_from_before_it(reply):
    provider = Planner(["c 7 7\n", reply, "done ok\n"], [frame(SMALL[1]), frame(SMALL[0])])
    if "c 1 1" in reply:
        provider.after = lambda n: setattr(provider.timing, "truncated", n == 2)
    asyncio.run(brain_for(provider, frame(SMALL[0])).run("check"))
    messages, images = provider.requests[2]
    assert [m.content for m in messages if m.role == "assistant"] == ["c 7 7\n"]
    assert ("c 1 1 (ok" in messages[-1].content) == ("c 1 1" in reply), "what ran of it is told"
    assert images == [], "the screen is as it was when the model last had it"


def _fails_once(exc, on=2):
    class Failing(Planner):
        async def stream(self, messages, *, images=(), **kw):
            if len(self.requests) + 1 == on:
                self.requests.append((list(messages), list(images)))
                raise exc
            async for piece in super().stream(messages, images=images, **kw):
                yield piece

    provider = Failing(
        ["c 1 1\n", "c 2 2\n", "c 3 3\n", "done ok\n"], [frame(SMALL[1]), frame(SMALL[0]), frame(SMALL[1])]
    )
    brain = brain_for(provider, frame(SMALL[0]))

    async def no_wait(s):
        pass

    brain._blip_sleep = no_wait
    return provider, asyncio.run(brain.run("check"))


def test_a_failed_call_is_made_again_with_everything_before_it():
    provider, result = _fails_once(ProviderError("HTTP 503 from host: busy", status=503))
    assert result.status == "done"
    assert [len(r[0]) for r in provider.requests] == [2, 4, 4, 6, 8]


def test_a_server_that_takes_one_picture_gets_full_pictures_from_then_on():
    provider, result = _fails_once(ProviderError("HTTP 400 from host: At most 1 image(s)", status=400))
    assert result.status == "done" and result.turns == 4
    assert [is_new(r) for r in provider.requests] == [True, False, True, True, True]
    # The turn planned again still knows what ran.
    assert "c 1 1 (ok" in provider.requests[2][0][-1].content


def test_a_refused_first_request_is_not_tried_again():
    provider, result = _fails_once(ProviderError("HTTP 400 from host: bad model", status=400), on=1)
    assert result.status == "error" and len(provider.requests) == 1


PAGES = [screen(shift=17 * (i % 2)) for i in range(2)]


def size_of(request):
    messages, images = request
    pictures = [f for m in messages for f in m.images] + images
    return sum(picture_tokens(f.width, f.height) for f in pictures) + sum(text_tokens(m.content) for m in messages)


def browse(steps, tokens, note="", **cfg):
    """A new page on every third step, small changes between. Each step has its own line."""
    shown = [PAGES[i // 3 % 2] if i % 3 == 0 else screen((DOT, "red"), shift=17 * (i // 3 % 2)) for i in range(steps)]
    replies = [f"c {i + 1} 5{note}\n" for i in range(steps - 1)]
    return talk(replies, shown, context_tokens=tokens, max_turns=steps + 5, **cfg)


@pytest.mark.parametrize("tokens", [16_000, 32_000, 64_000])
def test_the_history_stays_under_its_limit_and_loses_pictures_only(tokens):
    steps = 200 if tokens == 64_000 else 100
    requests, _ = browse(steps, tokens)
    sizes = [size_of(r) for r in requests]
    assert tokens / 2 < max(sizes) <= tokens
    # What was done stays to the end, with the task, once each.
    told = "\n".join(m.content for m in requests[-1][0])
    for i in range(steps - 1):
        assert f"c {i + 1} 5 (ok" in told, i
    assert told.count(NO_PICTURE) > 10
    for messages, images in requests:
        asked = [m.images for m in messages if m.role == "user" and m.images] + ([images] if images else [])
        assert "whole" in asked[0][0].meta or len(messages) == 2, "a piece without its full picture"
        assert "check the totals" in "\n".join(m.content for m in messages)
        for m in messages[1:-1]:
            assert (NO_PICTURE in m.content) != ("is attached" in m.content or "Screenshot: " in m.content) or (
                m.role == "assistant" or "has not changed" in m.content
            )
    # Seldom: every time the vendor has to read it all again.
    shorter = sum(len(b[0]) and size_of(b) < size_of(a) for a, b in zip(requests, requests[1:]))
    assert 1 <= shorter <= steps * FULL / (tokens / 4) + 1


def test_a_trim_is_logged():
    _, brain = browse(4, 64_000)
    assert brain.cfg.context_tokens == 64_000
    provider = Planner(["w 1\n"] * 20 + ["done ok\n"], [frame(PAGES[i % 2]) for i in range(1, 21)])
    brain = brain_for(provider, frame(PAGES[0]), context_tokens=16_000)
    seen = []
    brain._log = lambda kind, **kw: seen.append((kind, kw))
    asyncio.run(brain.run("check"))
    trims = [kw for kind, kw in seen if kind == "history_trimmed"]
    assert trims and all(t["tokens"][1] < t["tokens"][0] and t["steps"][0] == t["steps"][1] for t in trims)


def test_when_the_text_alone_is_too_long_the_oldest_goes_and_notes_and_task_are_said_again():
    long = [f"n fact {i} " + "x" * 2000 + "\n" for i in range(3)]
    replies = long + [f"t {'z' * 2400} {i}\n" for i in range(40)]
    requests, _ = talk(replies, [screen()] * 44, context_tokens=16_000, max_turns=60)
    assert max(map(size_of, requests)) <= 16_000
    whole = "\n".join(m.content for m in requests[-1][0])
    assert "Task: check the totals" in whole and all(f"fact {i} " in whole for i in range(3))
    assert "zz 1 " not in whole.replace("\n", " ") or len(requests[-1][0]) < 2 * 43


def test_a_vendor_that_takes_few_pictures_gets_no_more(monkeypatch):
    monkeypatch.setattr(Planner, "max_pictures", MAX_PICTURES)
    requests, _ = browse(150, 400_000)
    for messages, images in requests:
        assert sum(len(m.images) for m in messages) + len(images) <= MAX_PICTURES


def test_a_task_that_goes_on_in_another_brain_knows_what_was_done():
    requests, first = talk(["c 1 1\n", "c 2 2\n"], [PAGES[0], PAGES[1], PAGES[0]])
    provider = Planner(["done ok\n"])
    after = brain_for(provider, frame(PAGES[1]))
    after.go_on(first)
    asyncio.run(after.run("check the totals\nAdded later: and the tax"))
    messages, images = provider.requests[0]
    assert len(messages) > len(requests[-1][0]) and "c 2 2\n" in [m.content for m in messages]
    assert "Added later: and the tax" in messages[-1].content and "whole" in images[0].meta
    # Nothing was asked before it was taken over.
    provider = Planner(["done ok\n"])
    after = brain_for(provider, frame(PAGES[1]))
    after.go_on(brain_for(Planner([]), frame(PAGES[0])))
    asyncio.run(after.run("check"))
    assert is_new(provider.requests[0])


@pytest.mark.parametrize(
    "value, ok", [("16000", True), ("200000", True), ("15999", False), ("0", False), ("-1", False)]
)
def test_the_limit_can_be_set(monkeypatch, tmp_path, value, ok):
    monkeypatch.setenv("FREEFALL_CONTEXT_TOKENS", value)
    with nullcontext() if ok else pytest.raises(ConfigError, match="context_tokens must be at least"):
        assert load_config().context_tokens == int(value)


def test_a_reply_in_two_messages_is_two_lines():
    def joined(*parts):
        apart, out = Apart(), ""
        for index, text in parts:
            event = {"output_index": index, "content_index": 0, "delta": text}
            apart.delta(event)
            out += event["delta"]
        return out

    assert joined((0, "w "), (0, "3000"), (1, "w 3000")) == "w 3000\nw 3000"
    assert joined((0, "w 3000\n"), (1, "w 3000")) == "w 3000\nw 3000"
    assert joined((0, "w 3000"), (1, ""), (1, "c 1 1")) == "w 3000\nc 1 1"
    assert joined((0, "t a"), (0, "b")) == "t ab"


def test_a_second_run_starts_its_own_conversation():
    provider = Planner(["done ok\n"])
    brain = brain_for(provider, frame(SMALL[0]))
    asyncio.run(brain.run("one"))
    brain._done_summary = None
    asyncio.run(brain.run("two"))
    assert [is_new(r) for r in provider.requests] == [True, True]


# ------------------------------------------------------------------ setting


def test_full_pictures_on_every_step_by_setting(monkeypatch, tmp_path):
    requests, _ = talk(["c 1 1\n"], SMALL, pictures="full")
    assert all(is_new(r) for r in requests)
    assert not any(m.cache for messages, _ in requests for m in messages)
    monkeypatch.chdir(tmp_path)
    conf = tmp_path / "c.toml"
    conf.write_text("")
    assert load_config(conf).pictures == "pieces"
    conf.write_text('pictures = "full"\n')
    assert load_config(conf).pictures == "full"
    monkeypatch.setenv("FREEFALL_PICTURES", " Pieces ")
    assert load_config(conf).pictures == "pieces"
    for bad in ("", "crops", "1"):
        monkeypatch.setenv("FREEFALL_PICTURES", bad)
        with pytest.raises(ConfigError, match="pictures must be pieces or full"):
            load_config(conf)


def test_a_model_that_takes_one_picture_gets_full_ones(monkeypatch):
    cfg = load_config(overrides={"provider": "fake"})
    monkeypatch.setenv("FREEFALL_OPENAI_COMPATIBLE_BASE_URL", "http://127.0.0.1:9/v1")
    keeps = {
        "openrouter:anthropic/claude-haiku-5.5": True,
        "openrouter:meta-llama/llama-3.2-11b-vision-instruct": False,
        "openai-compatible:some-model": True,
        "ollama:llama3.2-vision": False,
        "ollama:qwen3-vl:8b": False,  # drops the oldest picture when its context is full
        "deepseek:deepseek-flash": True,
        "vercel:openai/gpt-6-luna": True,
        "anthropic:claude-opus-5-6": True,
        "openai:gpt-6-luna": True,
        "gemini:gemini-3.8-flash": True,
        "bedrock:global.anthropic.claude-opus-5-6": True,
        "vertex:claude-opus-5-6": True,
        "vertex:gemini-3.8-flash": True,
        "gemini-computer-use:gemini-3.5-flash-lite": False,
        "openai-realtime:gpt-realtime-2.1": False,
        "chatgpt:": False,
    }
    assert {spec: bool(getattr(get_provider(spec, cfg), "supports_history", False)) for spec in keeps} == keeps


# ---------------------------------------------------------------- the adapters


def conversation():
    """Requests with a piece, no picture, two pieces and a zoom."""
    far = screen((DOT, "blue"), ((60, 60, 90, 80), "red"))
    requests, _ = talk(["c 1 1\n", "c 2 2\n", "i 480 290 64 40\n", "w 1\n"], [*SMALL, SMALL[1], far, far])
    assert [len(images) for _, images in requests] == [1, 1, 0, 3, 0]
    return requests


def payloads(spec, requests, monkeypatch):
    for name in ("ANTHROPIC", "OPENROUTER", "AI_GATEWAY", "GEMINI", "DEEPSEEK", "OPENAI"):
        monkeypatch.setenv(f"{name}_API_KEY", "k")
    p = get_provider(spec, load_config(overrides={"provider": "fake"}))
    out = []
    for messages, images in requests:
        if spec.startswith("anthropic"):
            out.append(anthropic.build_payload(p.model, messages, images, 600))
        elif spec.startswith("gemini"):
            out.append(gemini.build_payload(messages, images, 600, p.thinking, p.levels))
        elif spec.startswith("openai:"):
            out.append({"input": openai_responses.inputs(messages, images)})
        elif spec.startswith("vercel"):
            out.append(p.request(messages, images, (), 600))
        else:
            out.append(p.payload(messages, images, 600))
    return out


def unmarked(value):
    """Without Claude's cache marks, which are not part of what is cached."""
    if isinstance(value, dict):
        return {k: unmarked(v) for k, v in value.items() if k != "cache_control"}
    return [unmarked(v) for v in value] if isinstance(value, list) else value


SPECS = [
    "anthropic:claude-opus-5-6",
    "openai:gpt-6-luna",
    "openai-compatible:some-model",
    "gemini:gemini-3.8-flash",
    "gemini:gemini-2.5-flash",
    "openrouter:anthropic/claude-haiku-5.5",
    "openrouter:openai/gpt-6-luna",
    "vercel:anthropic/claude-haiku-5.5",
    "deepseek:deepseek-flash",
]


@pytest.mark.parametrize("spec", SPECS)
def test_each_request_starts_byte_for_byte_like_the_one_before(spec, monkeypatch):
    sent = [unmarked(p) for p in payloads(spec, conversation(), monkeypatch)]
    key = next(k for k in ("messages", "input", "contents") if k in sent[0])
    for before, after in zip(sent, sent[1:]):
        a, b = json.dumps(before.pop(key)).encode(), json.dumps(after[key]).encode()
        assert len(b) > len(a) and b.startswith(a[:-1] + b", ")
        assert json.dumps(before) == json.dumps({k: v for k, v in after.items() if k != key})


def test_claude_gets_a_mark_on_the_instructions_and_on_the_newest_message(monkeypatch):
    for p in payloads("anthropic:claude-opus-5-6", conversation(), monkeypatch):
        assert json.dumps(p).count("cache_control") == 2
        assert p["system"][-1]["cache_control"] == {"type": "ephemeral"}
        newest = p["messages"][-1]["content"]
        assert newest[-1]["type"] == "text" and newest[-1]["cache_control"] == {"type": "ephemeral"}


def test_routers_are_asked_to_cache_only_in_a_conversation(monkeypatch):
    claude, other = "openrouter:anthropic/claude-haiku-5.5", "openrouter:openai/gpt-6-luna"
    auto = {"gateway": {"caching": "auto"}}
    alone, _ = talk(["c 1 1\n"], SMALL, pictures="full")
    assert all(p["cache_control"] == {"type": "ephemeral"} for p in payloads(claude, conversation(), monkeypatch))
    assert all(p["providerOptions"] == auto for p in payloads("vercel:x/y", conversation(), monkeypatch))
    for spec, requests in ((other, conversation()), (claude, alone), ("vercel:x/y", alone), (SPECS[0], alone)):
        sent = json.dumps(payloads(spec, requests, monkeypatch))
        assert "cache_control" not in sent and "providerOptions" not in sent


def test_gemini_3_counts_a_small_piece_at_a_low_level(monkeypatch):
    first, second, *_ = payloads("gemini:gemini-3.8-flash", conversation(), monkeypatch)
    assert "media_resolution" not in json.dumps(first)
    assert second["contents"][-1]["parts"][0]["media_resolution"] == {"level": "MEDIA_RESOLUTION_LOW"}
    assert "media_resolution" not in json.dumps(payloads("gemini:gemini-2.5-flash", conversation(), monkeypatch))
    cfg = load_config(overrides={"provider": "fake"})
    direct = get_provider("gemini:gemini-3.8-flash", cfg).picture_tokens
    assert [direct(208, 208), direct(640, 400), direct(1280, 400), direct(W, H)] == [280, 280, 560, 1120]
    # Through a router there is no level to ask for: a piece costs a full
    # picture, so the full picture is what goes out.
    routed = get_provider("openrouter:google/gemini-3.8-flash", cfg).picture_tokens
    assert routed(208, 208) == routed(W, H) == 1120


CHAT = {"choices": [{"delta": {"content": "w 1\n"}}]}


@pytest.mark.parametrize(
    "spec, key, events, total, cached",
    [
        (
            "anthropic:claude-haiku-5-5",
            "ANTHROPIC_API_KEY",
            [
                {
                    "type": "message_start",
                    "message": {
                        "usage": {"input_tokens": 5, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 95}
                    },
                },
                {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "w 1\n"}},
                {"type": "message_stop"},
            ],
            1000,
            900,
        ),
        (
            "gemini:gemini-3.8-flash",
            "GEMINI_API_KEY",
            [
                {
                    "candidates": [{"content": {"parts": [{"text": "w 1\n"}]}}],
                    "usageMetadata": {"promptTokenCount": 1000, "cachedContentTokenCount": 900},
                }
            ],
            1000,
            900,
        ),
        (
            "openrouter:openai/gpt-6-luna",
            "OPENROUTER_API_KEY",
            [CHAT, {"usage": {"prompt_tokens": 1000, "prompt_tokens_details": {"cached_tokens": 900}}}],
            1000,
            900,
        ),
        (
            "vercel:openai/gpt-6-luna",
            "AI_GATEWAY_API_KEY",
            [CHAT, {"usage": {"prompt_tokens": 1000, "prompt_tokens_details": {"cached_tokens": 900}}}],
            1000,
            900,
        ),
        (
            "deepseek:deepseek-flash",
            "DEEPSEEK_API_KEY",
            [CHAT, {"usage": {"prompt_tokens": 1000, "prompt_cache_hit_tokens": 900}}],
            1000,
            900,
        ),
        ("openrouter:some/model", "OPENROUTER_API_KEY", [CHAT, {"usage": {"prompt_tokens": 7}}], 7, None),
    ],
)
def test_cached_tokens_are_read_from_the_reply(mock, monkeypatch, spec, key, events, total, cached):
    mock(lambda r: sse(events))
    p = get_provider(spec, cfg_with(monkeypatch, **{key: "k"}))
    collect(p)
    assert (p.timing.input_tokens, p.timing.cached_tokens) == (total, cached)


def test_cached_tokens_are_logged_with_the_timings():
    provider = Planner(["done ok\n"])
    provider.after = lambda n: setattr(provider.timing, "cached_tokens", 900)
    brain = brain_for(provider, frame(SMALL[0]))
    logged = {}
    brain._log = lambda kind, **kw: logged.__setitem__(kind, kw)
    asyncio.run(brain.run("check"))
    assert logged["turn_done"]["cached_tokens"] == 900 and "ttft_ms" in logged["turn_done"]
