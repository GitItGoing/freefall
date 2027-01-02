"""One conversation with the planner model that only grows.

[instructions][full screenshot + task][reply][what changed + what ran][reply]...

Nothing already sent is ever altered, so the vendor's prompt cache covers
everything before the newest message. After the first screenshot the model
gets only the pieces of the screen that differ from the picture it has, and a
full one when most of it is new. Near its limit the conversation lets go of its
oldest pictures in one go, and of its oldest text only when that alone is long.
"""

from __future__ import annotations

import copy
import re
from typing import TYPE_CHECKING, Callable, Iterator, Sequence

from ..types import Frame, Message
from .prompt import FRONT_UNKNOWN, NO_ELEMENTS, NOT_HELD

if TYPE_CHECKING:  # Pillow is imported where it is used: the brain loads without it
    from PIL import Image

Box = tuple[int, int, int, int]  # left, top, right, bottom
Cost = Callable[[int, int], int]

# A colour channel this close to the picture before is noise (0..255). A faint
# hover (white to #f5f5f5) is 10.
NOISE = 8
# Boxes start and end on JPEG blocks, so encoding a piece again blurs little.
CELL = 16
# A smaller picture is hard to read on its own (Claude: under 200 pixels).
MIN_SIDE = 208
MAX_PIECES = 3
# More separate changes than this count as one.
MAX_ISLANDS = 20
PIECE_QUALITY = 90
# Pictures in one request, unless the adapter has its own `max_pictures`. Over
# 20 Claude limits the size of each.
MAX_PICTURES = 20
# What is true of one step's picture only: not kept once that picture is gone.
OF_THE_PICTURE = frozenset({"screenshot", "changed", "cursor", "elements", "held", "turn"})
NO_PICTURE = "(The picture of this step is no longer kept.)"
# Said every time, also in the same words: true of one step only.
ALWAYS = frozenset({"changed", "confirmed", "feedback"})


def changed_boxes(before: Image.Image, now: Image.Image, cost: Cost) -> list[Box]:
    """The at most MAX_PIECES boxes around the pixels that differ, padded and
    joined where one picture costs no more than two."""
    from PIL import ImageChops, ImageFilter

    differs = ImageChops.difference(before, now)
    if (around := differs.getbbox()) is None:
        return []
    # Only there, from cell to cell with one more around it: most changes are small.
    left, top = (max(0, v // CELL - 1) * CELL for v in around[:2])
    right, bottom = (min(size, (v // CELL + 2) * CELL) for v, size in zip(around[2:], now.size))
    r, g, b = differs.crop((left, top, right, bottom)).split()
    most = ImageChops.lighter(ImageChops.lighter(r, g), b)
    # One pixel is enough to light its cell; the filter adds a cell around it.
    cells = most.point([255 if v > NOISE else 0 for v in range(256)]).reduce(CELL).filter(ImageFilter.MaxFilter(3))
    boxes = list(_islands(cells, (top // CELL, left // CELL), now.size))
    if len(boxes) > MAX_ISLANDS:
        return [_around(boxes)]
    while len(boxes) > 1:
        pairs = [(a, b) for i, a in enumerate(boxes) for b in boxes[i + 1 :]]
        extra, a, b = min((_cost(_around([a, b]), cost) - _cost(a, cost) - _cost(b, cost), a, b) for a, b in pairs)
        if extra > 0 and len(boxes) <= MAX_PIECES:
            break
        boxes.remove(a)
        boxes.remove(b)
        boxes.append(_around([a, b]))
    return sorted(boxes, key=lambda box: (box[1], box[0]))


def _islands(cells: Image.Image, first: tuple[int, int], size: tuple[int, int]) -> Iterator[Box]:
    """The box around each group of lit cells that touch. `first`: the row and
    column of the first cell on the screen."""
    w, rows = cells.width, cells.tobytes()
    groups: dict[int, Box] = {}
    above: list[tuple[int, int, int]] = []  # the runs of lit cells in the row above: from, to, group
    for y in range(cells.height):
        runs = []
        for run in re.finditer(rb"[^\0]+", rows[y * w : (y + 1) * w]):
            lo, hi = run.span()
            group, box = len(groups), (lo, y, hi, y + 1)
            touched = {g for a, b, g in above if a <= hi and lo <= b}
            groups[group] = _around([box, *(groups[g] for g in touched)])
            above, runs = ([(a, b, group if g in touched else g) for a, b, g in part] for part in (above, runs))
            runs.append((lo, hi, group))
            for g in touched:
                groups[g] = ()
        above = runs
    for box in filter(None, groups.values()):
        left, right = _side(first[1] + box[0], first[1] + box[2], size[0])
        top, bottom = _side(first[0] + box[1], first[0] + box[3], size[1])
        yield left, top, right, bottom


def _side(first: int, last: int, size: int) -> tuple[int, int]:
    """Cells to pixels, at least MIN_SIDE long and inside the screen."""
    lo, hi = first * CELL, min(last * CELL, size)
    if (short := MIN_SIDE - (hi - lo)) > 0:
        lo = max(0, min(lo - short // 2, size - MIN_SIDE)) // CELL * CELL
        hi = min(size, max(hi, lo + MIN_SIDE))
    return lo, hi


def _around(boxes: Sequence[Box]) -> Box:
    lefts, tops, rights, bottoms = zip(*boxes)
    return min(lefts), min(tops), max(rights), max(bottoms)


def _cost(box: Box, cost: Cost) -> int:
    return cost(box[2] - box[0], box[3] - box[1])


def same_view(a: Frame, b: Frame) -> bool:
    """Both frames show the same part of the same display at the same size. A
    client's `display` and `region` can come after the picture: unknown is
    not different."""

    def differs(key: str) -> bool:
        x, y = a.meta.get(key), b.meta.get(key)
        return x is not None and y is not None and x != y

    shown = [(f.width, f.height, f.display and f.display.display_id) for f in (a, b)]
    return shown[0] == shown[1] and not differs("display") and not differs("region")


def describe(pieces: Sequence[Frame], frame: Frame, grid: bool, watched: float | None = None) -> str:
    """Where the pieces are on the whole screen, in the model's coordinates.
    `watched`: how long after its last line this frame was taken, in seconds:
    an app can be slower than that."""
    if not pieces:
        soon = "" if watched is None else f", {watched:.2f} s after your last line"
        return f"The screen has not changed since the last picture{soon}."
    w, h = (frame.width / 1000, frame.height / 1000) if grid else (1, 1)
    where = []
    for i, piece in enumerate(pieces, 1):
        x0, y0, x1, y1 = piece.meta["piece"]
        x, y, right, bottom = round(x0 / w), round(y0 / h), round(x1 / w), round(y1 / h)
        where.append(f"image {i} of this message is {x} {y} {right - x} {bottom - y}")
    return (
        f"Only what changed is attached, at full size. As X Y W H on the {'0-1000 grid of the ' if grid else ''}"
        "whole screen: "
        + "; ".join(where)
        + ". The rest of the screen is unchanged. X Y always count on the whole screen, never inside a piece."
    )


def text_tokens(text: str) -> int:
    """More than it is, also for addresses and prices: a token is 3 to 4 letters."""
    return len(text) // 3 + 4


def as_sent(frame: Frame) -> Frame:
    """`frame` without its decoded pixels (6 MB): a conversation has many."""
    meta = {**frame.meta, "whole": True}
    return Frame(frame.jpeg, frame.width, frame.height, frame.t, frame.seq, frame.display, label=frame.label, meta=meta)


def describe_whole(grid: bool) -> str:
    return (
        "Most of the screen is new, so the whole of it is attached. It takes the place of every picture before: "
        f"X Y count on this one{', on its 0-1000 grid' if grid else ''}."
    )


class Conversation:
    def __init__(self, prompt: str, frame: Frame):
        self.prompt = prompt
        self.elements = False  # its instructions have the element commands
        self.app: str | None = None  # the app it is about, once known
        self.app_notes: tuple[str, list[str]] | None = None  # the user's notes for that app
        self.messages: list[Message] = []  # after the instructions: asked, reply, asked, ...
        self._texts: list[str] = []  # of each asked message, what stays without its picture
        self.notes_of: int | None = None  # the task whose notes it has
        self.ran = 0  # how many of the brain's confirmed lines the model was told
        self._frame = frame  # the newest frame it was told about
        # The picture it has: the full one with the pieces laid over it.
        self._seen = frame.image
        self._said = {"front": FRONT_UNKNOWN, "held": NOT_HELD, "elements": NO_ELEMENTS}

    def copy(self) -> Conversation:
        """One that can go on without a change to this one."""
        other = copy.copy(self)
        other.messages, other._said, other._texts = list(self.messages), dict(self._said), list(self._texts)
        return other

    def tokens(self, cost: Cost) -> int:
        """About what it costs to read, without the next message."""
        pictures = sum(cost(f.width, f.height) for m in self.messages for f in m.images)
        return text_tokens(self.prompt) + sum(text_tokens(m.content) for m in self.messages) + pictures

    def pictures(self) -> int:
        return sum(len(m.images) for m in self.messages)

    def trim(self, tokens: int, pictures: int, cost: Cost) -> None:
        """Let go of the oldest until it is at most this big. The next message
        has to show the whole screen, and says again what it is all about.
        Done seldom and by much: the vendor reads everything after it anew."""
        asked, replies = self.messages[::2], self.messages[1::2]
        text = [text_tokens(t) + text_tokens(r.content) + 20 for t, r in zip(self._texts, replies)]
        first, left = len(asked), tokens - text_tokens(self.prompt)
        room = left
        while first and sum(text[first - 1 :]) <= room:
            first -= 1
        left -= sum(text[first:])
        # A piece says nothing without the full picture it was cut for: whole
        # runs of them stay, from the newest on.
        keep, run = len(asked), 0
        for i in range(len(asked) - 1, first - 1, -1):
            run += sum(cost(f.width, f.height) for f in asked[i].images) + text_tokens(asked[i].content)
            if run > left or sum(len(m.images) for m in asked[i:]) > pictures:
                break
            if any("whole" in f.meta for f in asked[i].images):
                keep = i
        out = []
        for i in range(first, len(asked)):
            old = Message("user", "\n".join(filter(None, [self._texts[i], NO_PICTURE])), cache=asked[i].cache)
            out += [asked[i] if i >= keep else old, replies[i]]
        self.messages, self._texts = out, self._texts[first:]
        self.notes_of, self.ran = None, self.ran if out else 0
        self._said = {"front": FRONT_UNKNOWN, "held": NOT_HELD, "elements": NO_ELEMENTS}

    def show(self, frame: Frame) -> None:
        """The model gets all of `frame`."""
        self._seen, self._frame = frame.image, frame

    def pieces(self, frame: Frame, cost: Cost) -> list[Frame] | None:
        """What changed on the screen since the model last saw it, cut from
        `frame`. None: too much, or another view, so show all of it."""
        if not same_view(self._frame, frame):
            return None
        if frame.same_picture(self._frame):
            return []
        seen, now = self._seen or self._frame.picture(), frame.picture()
        if not seen.size == now.size == (frame.width, frame.height):
            return None
        boxes = changed_boxes(seen, now, cost)
        if 2 * sum(_cost(box, cost) for box in boxes) > cost(frame.width, frame.height):
            return None
        from ..capture.gate import encode_jpeg

        out = []
        seen = seen.copy()  # the frame may still be looked at
        for box in boxes:
            piece = now.crop(box)
            seen.paste(piece, box)
            # A tenth smaller, the same pixels, for a third of a millisecond.
            jpeg = encode_jpeg(piece, PIECE_QUALITY, optimize=True)
            out.append(Frame(jpeg, *piece.size, frame.t, frame.seq, label=f"piece {box}", meta={"piece": box}))
        self._seen, self._frame = seen, frame
        return out

    def moved(self, app: str | None, app_notes: tuple[str, list[str]] | None) -> bool:
        """Another app is shared or in front. Its history has the notes for the
        app before, which must not go out for any other app, known or not."""
        return app_notes != self.app_notes or None not in (app, self.app) and app != self.app

    def has_notes(self, task: int | None) -> bool:
        """They were sent at the start, or when this became the task; one added
        since then is in the model's own reply."""
        known, self.notes_of = self.notes_of, task
        return bool(self.messages) and task == known

    def news(self, parts: dict[str, str]) -> list[str]:
        """The names of the parts of the context the model has not read yet."""
        new = [name for name, text in parts.items() if name in ALWAYS or self._said.get(name) != text]
        self._said.update(parts)
        return new

    def add(self, asked: Message, reply: str, text: str = "") -> None:
        """`text`: what of the message stays when its picture goes."""
        self.messages += [asked, Message("assistant", reply)]
        self._texts.append(text)
