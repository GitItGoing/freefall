"""Frames that come as pixels (media kind 4), from a client on this computer.

A JPEG of the whole screen took the client longer to make, and the brain to
decode, than everything else between a click and the next request. Only what
changed comes here, as it is, and a JPEG is made here when somebody needs one.
"""

from __future__ import annotations

import struct
import weakref

from PIL import Image

from ..types import Frame
from .gate import encode_jpeg

# The frame the areas are laid over (its seq), then the width and height of the
# picture. An area is its x, y, width and height, and its RGB rows.
HEAD = struct.Struct(">IHH")
AREA = struct.Struct(">4H")


def lay_over(payload: memoryview, before: tuple[int, Image.Image] | None) -> Image.Image:
    """The new picture: the one `before` (its seq and pixels) with the areas
    of `payload` over it. The same object when nothing changed. A first area
    as large as the picture needs no picture before it."""
    base, *size = HEAD.unpack_from(payload)
    if not 0 < size[0] * size[1] <= 16000000:
        raise ValueError("frame too large or empty")
    areas, at = [], HEAD.size
    while at < len(payload):
        x, y, w, h = AREA.unpack_from(payload, at)
        at += AREA.size
        rows = payload[at : at + w * h * 3]
        if not w * h or x + w > size[0] or y + h > size[1] or len(rows) < w * h * 3:
            raise ValueError("invalid area in a frame of pixels")
        areas.append((Image.frombytes("RGB", (w, h), rows), (x, y)))
        at += len(rows)
    if areas and areas[0][0].size == tuple(size):
        picture = areas.pop(0)[0]
        # Sent whole after an error (base 0), often nothing is new in it.
        if not base and not areas and before is not None and picture == before[1]:
            picture = before[1]
    elif before is None or before[0] != base or before[1].size != tuple(size):
        raise ValueError("a frame of pixels that changes one the brain does not have")
    else:
        picture = before[1].copy() if areas else before[1]
    for area, place in areas:
        picture.paste(area, place)
    return picture


class PixelFrame(Frame):
    """A frame whose JPEG is made when somebody first asks for it. Until it is
    looked at it does not keep its picture (4 to 8 MB): the session keeps the
    newest ones."""

    def __init__(self, picture: Image.Image, *args, **kwargs):
        self._shown = weakref.ref(picture)
        self._jpeg: bytes | None = None
        super().__init__(b"", *picture.size, *args, **kwargs)

    def picture(self) -> Image.Image:
        if self.image is None:
            self.image = self._shown()
        if self.image is None:
            raise LookupError(f"the picture of frame {self.seq} is gone: nobody looked at it in time")
        return self.image

    def keep_picture(self) -> None:
        self.picture()

    @property
    def jpeg(self) -> bytes:
        if self._jpeg is None:
            self._jpeg = encode_jpeg(self.picture())
        return self._jpeg

    @jpeg.setter
    def jpeg(self, _: bytes) -> None:
        pass  # Frame's own __init__

    def same_picture(self, other: Frame) -> bool:
        return self is other or isinstance(other, PixelFrame) and self._shown() is other._shown() is not None
