"""Frames that come as pixels: only what changed since an earlier one, exact
to the pixel, and a JPEG only for whoever asks."""

import asyncio
import gc
import json
import random
from io import BytesIO
from unittest.mock import patch

import pytest
from PIL import Image, ImageDraw

from freefall.brain.conversation import Conversation
from freefall.capture.pixels import AREA, HEAD
from freefall.commands import parse_line
from freefall.config import Config
from freefall.point.dexter import DexterPointer
from freefall.privacy import FrameGuard
from freefall.providers.base import picture_tokens
from freefall.providers.fake import FakeProvider
from freefall.server import _same_computer
from freefall.server.dispatch import crop_png, stale
from freefall.server.session import HEADER, Session
from test_server import ack, client, send, until

W, H = 1280, 800


@pytest.fixture
def session():
    s = Session(Config(log_sessions=False))
    try:
        yield s
    finally:
        s.tasks.close()


def message(seq, base, size, *areas):
    """What a client sends: `areas` are (x, y, picture)."""
    body = b"".join(AREA.pack(x, y, *im.size) + im.tobytes() for x, y, im in areas)
    return HEADER.pack(4, seq / 4, seq) + HEAD.pack(base, *size) + body


def whole(seq, im):
    return message(seq, 0, im.size, (0, 0, im))


def screen(*marks, size=(W, H)):
    im = Image.effect_noise(size, 60).convert("RGB") if not marks else marks[0].copy()
    for box, colour in marks[1:]:
        ImageDraw.Draw(im).rectangle(box, fill=colour)
    return im


def area(im, box):
    return box[0], box[1], im.crop(box)


def test_the_picture_is_exact_after_many_changes(session):
    rnd, now = random.Random(5), screen()
    session.media(whole(1, now))
    for seq in range(2, 40):
        boxes = []
        for _ in range(rnd.randrange(4)):
            x, y = rnd.randrange(W - 1), rnd.randrange(H - 1)
            boxes.append((x, y, rnd.randrange(x + 1, min(W, x + 300) + 1), rnd.randrange(y + 1, min(H, y + 90) + 1)))
        for box in boxes:
            now.paste(tuple(rnd.randrange(256) for _ in range(3)), box)
        session.media(message(seq, seq - 1, now.size, *(area(now, box) for box in boxes)))
        frame = session.ring.newest()
        assert frame.changed == bool(boxes)
        assert (frame.width, frame.height, frame.seq) == (W, H, seq)
        assert frame.picture().tobytes() == now.tobytes()


def test_the_pieces_are_cut_from_the_pixels_and_nothing_is_encoded_before(session):
    first = screen()
    now = screen(first, ((600, 402, 601, 417), "black"))
    with (
        patch.object(Image, "open", wraps=Image.open) as decode,
        patch("freefall.capture.pixels.encode_jpeg", side_effect=AssertionError("nobody asked for a JPEG")),
    ):
        session.media(whole(1, first))
        talk = Conversation("prompt", session.ring.newest())
        session.media(message(2, 1, now.size, area(now, (600, 402, 602, 418))))
        (piece,) = talk.pieces("prompt", session.ring.newest(), picture_tokens)
        session.media(message(3, 2, now.size))
        assert not session.ring.newest().changed
        assert talk.pieces("prompt", session.ring.newest(), picture_tokens) == []
    assert not decode.called
    x0, y0, x1, y1 = piece.meta["piece"]
    assert x0 <= 600 and y0 <= 402 and x1 >= 602 and y1 >= 418
    # The picture of the frame before was not drawn on.
    assert session.ring.latest(3)[0].picture().tobytes() == first.tobytes()


def test_the_pointer_model_looks_at_the_pixels(session):
    im = screen()
    session.media(whole(1, im))
    with patch("freefall.capture.pixels.encode_jpeg", side_effect=AssertionError("nobody asked for a JPEG")):
        shown = DexterPointer("ws://127.0.0.1:1/ws")._source(session.ring.newest())
    assert shown.tobytes() == im.tobytes()


def test_the_whole_picture_as_a_jpeg_for_a_new_conversation(session):
    im = screen(Image.new("RGB", (W, H), "white"), ((100, 100, 400, 300), "blue"))
    session.media(whole(1, im))
    frame = session.ring.newest()
    with Image.open(BytesIO(frame.jpeg)) as shown:
        assert (shown.format, shown.size) == ("JPEG", (W, H))
        red, _, blue = shown.convert("RGB").getpixel((250, 200))
    assert red < 20 and blue > 235
    assert frame.jpeg is frame.jpeg, "made once"
    assert frame.b64() and frame.mime == "image/jpeg"


@pytest.mark.parametrize(
    "bad",
    [
        lambda im: message(3, 1, im.size, area(im, (0, 0, 9, 9))),  # not on the newest one
        lambda im: message(3, 2, (W - 1, H), (0, 0, Image.new("RGB", (9, 9)))),  # another size, and not whole
        lambda im: message(3, 2, im.size, (W - 4, 0, Image.new("RGB", (5, 5)))),  # over the edge
        lambda im: message(3, 2, im.size, (0, H - 4, Image.new("RGB", (5, 5)))),
        lambda im: message(3, 2, im.size, area(im, (0, 0, 9, 9)))[:-1],  # cut short
        lambda im: message(3, 2, im.size) + b"\0\0\0",
        lambda im: message(3, 2, im.size) + AREA.pack(5, 5, 0, 10),  # empty
        lambda im: message(3, 0, (0, 0)),
        lambda im: message(3, 0, (60000, 60000)),
        lambda im: HEADER.pack(4, 1.0, 3) + b"\0\0",
        lambda im: message(2, 2, im.size),  # a seq that was there
        lambda im: HEADER.pack(5, 1.0, 3) + im.tobytes(),
    ],
)
def test_a_frame_that_does_not_fit_changes_nothing_and_the_next_whole_one_counts(session, bad):
    im = screen()
    session.media(whole(1, im))
    session.media(message(2, 1, im.size))
    with pytest.raises((ValueError, OSError, Exception)) as err:
        session.media(bad(im))
    assert type(err.value).__name__ in ("ValueError", "error"), "the server answers these with bad_event"
    assert session.ring.seq == 2 and session.ring.newest().picture().tobytes() == im.tobytes()
    # What the client sends after the error: all of it.
    now = screen(im, ((5, 5, 50, 50), "red"))
    session.media(whole(4, now))
    assert session.ring.newest().changed and session.ring.newest().picture().tobytes() == now.tobytes()


def test_the_same_picture_sent_whole_again_is_not_a_change(session):
    """After any error, also one that has nothing to do with frames, the client
    sends the next picture whole. Nothing happened on the screen."""
    im = screen()
    session.media(whole(1, im))
    before = session.ring.newest()
    session.media(whole(2, im))
    assert not session.ring.newest().changed
    assert session.ring.newest().same_picture(before)
    now = screen(im, ((5, 5, 5, 5), "red"))
    session.media(whole(3, now))
    assert session.ring.newest().changed and session.ring.newest().picture().tobytes() == now.tobytes()


def test_the_screen_is_resized_in_the_middle(session):
    im = screen()
    session.media(whole(1, im))
    talk = Conversation("prompt", session.ring.newest())
    small = screen(size=(1024, 768))
    session.media(whole(2, small))
    frame = session.ring.newest()
    assert (frame.width, frame.height, frame.changed) == (1024, 768, True)
    assert talk.pieces("prompt", frame, picture_tokens) is None, "a new conversation"
    session.media(message(3, 2, small.size))
    assert not session.ring.newest().changed


def test_a_client_that_goes_on_with_jpegs(session):
    im = screen(Image.new("RGB", (W, H), "white"))
    session.media(whole(1, im))
    buf = BytesIO()
    im.save(buf, "JPEG")
    session.media(HEADER.pack(1, 0.5, 2) + buf.getvalue())
    session.media(HEADER.pack(1, 0.75, 3) + buf.getvalue())
    assert [f.changed for f in session.ring.latest(3)] == [True, True, False]
    assert session.ring.newest().jpeg == buf.getvalue()


def test_a_frame_the_guard_held_back_is_known_but_never_shown(session):
    im = screen(Image.new("RGB", (W, H), "black"), ((0, 0, 200, 200), "white"))
    session.media(whole(1, im))
    session.frame_guard = FrameGuard([])  # it has not learned this size yet
    now = screen(im, ((10, 10, 50, 50), "red"))
    session.media(message(2, 1, im.size, area(now, (10, 10, 51, 51))))
    assert session.frame_guard.held == 1 and session.ring.seq == 1
    session.frame_guard = None
    session.media(message(3, 2, im.size))
    # The same as the one held back, but not as the one the brain saw.
    assert session.ring.newest().changed and session.ring.newest().picture().tobytes() == now.tobytes()


def test_old_pictures_go_unless_somebody_looked_at_them(session):
    now = screen(Image.new("RGB", (W, H), "white"))
    session.media(whole(1, now))
    looked = session.ring.newest()
    looked.picture()
    unseen = None
    for seq in range(2, 14):
        now = screen(now, ((seq, seq, seq + 5, seq + 5), "red"))
        session.media(message(seq, seq - 1, now.size, area(now, (0, 0, 30, 30))))
        unseen = unseen or session.ring.newest()
    gc.collect()
    assert looked.picture().getpixel((3, 3)) == (255, 255, 255)
    with pytest.raises(LookupError, match="frame 2 is gone"):
        unseen.picture()
    assert len(session._pictures) == 8


def test_a_turn_with_many_pictures_has_them_all():
    s = Session(Config(log_sessions=False, frames_per_turn=12, ring_size=20))
    try:
        im = screen(Image.new("RGB", (W, H), "white"))
        s.media(whole(1, im))
        for seq in range(2, 21):
            im = screen(im, ((seq, seq, seq + 5, seq + 5), "red"))
            s.media(message(seq, seq - 1, im.size, area(im, (0, 0, 40, 40))))
        gc.collect()
        assert [f.picture().size for f in s.ring.latest(12)] == [(W, H)] * 12
    finally:
        s.tasks.close()


def test_the_same_place_on_another_monitor_is_another_place(session):
    """Two monitors of one size: the changes still fit, and a click planned on
    the first one does not run on the second."""
    im = screen(Image.new("RGB", (W, H), "white"))
    session.media(whole(1, im))
    planned = session.ring.newest()
    planned.meta["display"] = 1
    planned.keep_picture()
    other = screen(im, ((900, 0, 1000, 90), "red"))
    session.media(message(2, 1, im.size, area(other, (900, 0, 1001, 91))))
    click = parse_line("click 300 300", width=W, height=H)
    newest = session.ring.newest()
    newest.meta["display"] = 1
    assert not stale(click, planned, newest, planned.t + 5), "that place looks the same"
    newest.meta["display"] = 2
    assert stale(click, planned, newest, planned.t + 5)
    assert newest.picture().tobytes() == other.tobytes()


def test_a_click_is_stale_only_when_its_place_changed(session):
    im = screen(Image.new("RGB", (W, H), "white"))
    session.media(whole(1, im))
    planned = session.ring.newest()
    planned.picture()
    unseen = None
    # A cursor that blinks somewhere else, for longer than the pictures are kept.
    for seq in range(2, 14):
        im = screen(im, ((900, 700, 902, 715), ("black", "white")[seq % 2]))
        session.media(message(seq, seq - 1, im.size, area(im, (900, 700, 903, 716))))
        unseen = unseen or session.ring.newest()
    late = planned.t + 5
    click = parse_line("click 300 300", width=W, height=H)
    assert not stale(click, planned, session.ring.newest(), late)
    assert stale(click, unseen, session.ring.newest(), late), "its picture is gone: not taken for the same"
    im = screen(im, ((290, 290, 310, 310), "red"))
    session.media(message(14, 13, im.size, area(im, (290, 290, 311, 311))))
    assert stale(click, planned, session.ring.newest(), late)
    assert crop_png(session.ring.newest(), dict(x=280, y=280, w=50, h=50))["width"] == 50


@pytest.mark.parametrize("how", ["planned", "direct"])
def test_a_click_planned_long_ago_on_a_busy_screen_still_runs(monkeypatch, how):
    """A slow answer, or a wait before the click, while a spinner turns: more
    pictures come than are kept, and the click is compared with its own."""
    asked, spun = asyncio.Event(), asyncio.Event()

    class Planner(FakeProvider):
        async def stream(self, *a, **kw):
            asked.set()
            await spun.wait()
            yield 'click 300 300\ndone "ok"\n'

    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: Planner())

    async def run():
        async with client(capabilities=["frames.pixels"]) as (ws, s):
            im = screen(Image.new("RGB", (640, 400), "white"))
            await ws.send(whole(18, im))
            await s.ring.wait_for(lambda f: f.seq == 18, 5)
            if how == "planned":
                await send(ws, "input.text.append", text="test")
                await asked.wait()
            else:
                work = asyncio.create_task(s.call("act", lines=["wait 10", "click 300 300"]))
                slow = (await until(ws, "computer.commands"))["cmds"][0]
            for seq in range(19, 34):
                im = screen(im, ((600, 300, 615, 315), (seq * 7, 0, 0)))
                await ws.send(message(seq, seq - 1, im.size, area(im, (600, 300, 616, 316))))
            await s.ring.wait_for(lambda f: f.seq == 33, 5)
            await asyncio.sleep(1.6)  # long enough for the picture to be compared
            if how == "planned":
                spun.set()
            else:
                await ack(ws, slow)
            command = (await until(ws, "computer.commands"))["cmds"][0]
            assert (command["line"], command["seq"]) == ("click 300 300", 18)
            await ack(ws, command)
            if how == "direct":
                assert (await work)[1] == "click 300 300 (ok)"

    asyncio.run(run())


def test_the_brain_says_that_it_takes_pixels_only_to_a_client_that_can():
    async def created(capabilities, same_computer=True):
        said = []

        class Wire:
            async def send(self, text):
                said.append(json.loads(text))

        s = Session(Config(log_sessions=False), Wire())
        s.same_computer = same_computer
        try:
            await s.create(dict(modes=["dry-run"], mode="dry-run", capabilities=capabilities))
        finally:
            await s.close()
        return next(e["data"] for e in said if e["type"] == "session.created")

    assert asyncio.run(created(["frames.pixels"]))["pixels"] is True
    assert "pixels" not in asyncio.run(created([]))
    assert "pixels" not in asyncio.run(created(["frames.pixels"], same_computer=False)), "a network between"


@pytest.mark.parametrize(
    "address, same",
    [
        (("127.0.0.1", 5), True),
        (("::1", 5, 0, 0), True),
        ("", True),
        (("192.168.1.20", 5), False),
        (("fe80::1%en0", 5, 0, 4), False),
    ],
)
def test_who_is_on_the_same_computer(address, same):
    assert _same_computer(address) is same
