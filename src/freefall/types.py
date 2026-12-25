"""Shared value types used across providers, deciders, capture and the brain.

Kept dependency-free so every module (and every provider adapter) can import it.
"""

from __future__ import annotations

import base64
from dataclasses import dataclass, field
from io import BytesIO
from typing import TYPE_CHECKING, Any, Literal

if TYPE_CHECKING:  # Pillow is imported where it is used
    from PIL import Image


@dataclass
class Message:
    """One chat message: plain text, and the pictures it was sent with. The
    newest message's pictures travel in `stream(images=...)`."""

    role: Literal["system", "user", "assistant"]
    content: str
    images: tuple[Frame, ...] = field(default=(), repr=False)
    # The next request starts with everything up to here, so an adapter whose
    # vendor needs marks for its prompt cache puts one on it.
    cache: bool = False


@dataclass
class DisplayGeometry:
    """Where a captured display sits in global screen space.

    The main display starts at (0, 0) and Y grows downward. Geometry is in
    Quartz points on macOS and physical pixels on Windows (scale 1).
    """

    display_id: int
    x: float
    y: float
    width_pt: float
    height_pt: float
    scale: float = 2.0  # backing pixels per point (Retina = 2)
    is_main: bool = True


@dataclass
class Frame:
    """One captured, downscaled, JPEG-encoded screen frame."""

    jpeg: bytes
    width: int  # screenshot pixel space the model sees (<= 1280 long edge)
    height: int
    t: float  # session clock seconds at capture
    seq: int = 0
    display: DisplayGeometry | None = None
    changed: bool = True  # passed the change gate
    diff: float = 0.0  # change score vs previous kept frame (0..255)
    label: str = ""  # e.g. "screen 1 of 2 (cursor here)"
    meta: dict[str, Any] = field(default_factory=dict)
    image: Image.Image | None = field(default=None, repr=False, compare=False)  # decoded, while it is at hand

    def picture(self) -> Image.Image:
        """The pixels, decoded only when they are not at hand. Others look at
        the same picture: copy it before drawing on it."""
        if self.image is not None:
            return self.image
        from PIL import Image

        with Image.open(BytesIO(self.jpeg)) as im:
            return im.convert("RGB")

    def keep_picture(self) -> None:
        """For a frame that commands are planned on: they may be compared with
        it many frames later. A JPEG is there anyway."""

    def same_picture(self, other: Frame) -> bool:
        """Both show the same for certain. False: compare the pixels."""
        return self.jpeg == other.jpeg

    @property
    def mime(self) -> str:
        return "image/jpeg"

    def b64(self) -> str:
        return base64.b64encode(self.jpeg).decode("ascii")

    def data_url(self) -> str:
        return f"data:image/jpeg;base64,{self.b64()}"


@dataclass
class ToolSpec:
    """Optional function/tool description. The MVP drives models with the
    line-command grammar, so most adapters ignore tools."""

    name: str
    description: str
    parameters: dict[str, Any] = field(default_factory=dict)
