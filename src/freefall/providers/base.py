"""Provider contract shared by every model adapter.

A provider streams plain text. The brain parses complete command lines out of
that text while the model is still writing, so adapters must yield text
deltas as soon as they arrive and never buffer the whole reply.

Adapter conventions (all providers, including the OpenAI ones):

- Module exposes `create(model: str, config) -> Provider`. `config` is an
  `freefall.config.Config`; use `config.api_key(vendor)` and
  `config.base_url(vendor)` instead of reading env vars directly.
- Set `self.timing` (a `StreamTiming`) at the start of every `stream()` call so
  the brain can split transport time from inference time. Optional: the brain
  falls back to first-token time if it is missing.
- `supports_history = True`: earlier messages go out as they were, each with
  its own `Message.images`, so the request starts byte for byte like the one
  before it and the vendor's prompt cache covers that part. Build every
  message from `on_newest(messages, images)` in one way, old or new. Without
  it the brain sends one message with a full picture on every step.
- Use httpx directly. No vendor SDKs.
- Never log or raise with the API key in the message.
- An adapter that can see the same text twice (a retried turn, a reconnect
  that resends, a tool call delivered again) yields `Delta`s: text with its
  position in the reply and the attempt it belongs to. The brain then runs
  each line once (`brain/stream_guard.py`). Plain `str` deltas are taken as
  they come.
"""

from __future__ import annotations

import math
import re
import time
from contextvars import ContextVar
from dataclasses import dataclass, field, replace
from typing import AsyncIterator, Protocol, Sequence, runtime_checkable

from ..types import Frame, Message, ToolSpec

__all__ = [
    "Frame",
    "Message",
    "ToolSpec",
    "Provider",
    "StreamTiming",
    "ProviderError",
    "Delta",
]


class Delta(str):
    """A text delta that says where it belongs: `offset` is its position in
    the reply's text for this `attempt`. A provider that starts the reply over
    (a retried turn, a reconnect that resends) counts `attempt` up and starts
    again at offset 0. The text is the str itself."""

    offset: int
    attempt: int

    def __new__(cls, text: str, offset: int, attempt: int = 0) -> Delta:
        d = super().__new__(cls, text)
        d.offset = offset
        d.attempt = attempt
        return d


class ProviderError(RuntimeError):
    """Raised for HTTP or protocol errors. The message is scrubbed of
    configured keys and token shapes (`freefall.redact`) as a backstop;
    adapters should still never put a key in it."""

    def __init__(
        self,
        *args: object,
        status: int | None = None,
        retry_after: float | None = None,
        advice: str | None = None,
        code: str = "",
    ) -> None:
        from ..redact import redact

        super().__init__(*(redact(a) if isinstance(a, str) else a for a in args))
        # The HTTP status of the reply that failed, and its Retry-After in
        # seconds, when there was one (blip_delay and next_step read them).
        self.status = status
        self.retry_after = retry_after
        # The vendor's own name for it (Anthropic: "thread_not_found").
        self.code = code
        # What the user can do, when the usual words (next_step) do not fit.
        self.advice = advice


# A model blip: the server was busy or failed, or the connection did. Planning
# the same turn once more usually works (fix for "a single network error ends
# the task"). Anything else (a refused key, a bad request, a missing model) is
# not retried.
BLIP_STATUS = frozenset({429, 500, 502, 503, 504, 529})  # 529: Anthropic is overloaded
BLIP_WAIT_S = 1.0
BLIP_MAX_WAIT_S = 5.0
_HTTP_STATUS = re.compile(r"\bHTTP (\d{3})\b")


def parse_retry_after(value: str | None) -> float | None:
    """Retry-After in seconds (the delta form; an HTTP date is ignored)."""
    try:
        s = float((value or "").strip())
    except ValueError:
        return None
    return s if s >= 0 and math.isfinite(s) else None


def _chain(exc: BaseException):
    seen: set[int] = set()
    e: BaseException | None = exc
    while e is not None and id(e) not in seen:
        seen.add(id(e))
        yield e
        e = e.__cause__ or e.__context__


def _status(e: BaseException) -> int | None:
    status = getattr(e, "status", None) if isinstance(e, ProviderError) else None
    if status is None and isinstance(e, ProviderError):
        m = _HTTP_STATUS.search(str(e))  # adapters that raise "HTTP 503 from host: ..."
        status = int(m.group(1)) if m else None
    if status is None and (resp := _error_response(e)) is not None:
        status = resp.status_code
    return status


def refused_request(exc: BaseException) -> bool:
    """The server would not take the request as it was (too many pictures, too
    long), so a smaller one may work."""
    return any(_status(e) in (400, 413, 422) for e in _chain(exc))


def _error_response(e: BaseException):
    """The reply behind an httpx raise_for_status() (some deciders use it)."""
    import httpx  # here for the same reason as in _network

    return e.response if isinstance(e, httpx.HTTPStatusError) else None


def _network(e: BaseException) -> bool:
    # Timeouts (connect, read, write, pool), a refused or failed connection,
    # and a stream the server dropped part way. Imported here: the parity
    # fixture generators import the brain with the standard library only.
    import httpx

    return isinstance(e, (httpx.TimeoutException, httpx.ConnectError, httpx.ReadError, httpx.RemoteProtocolError))


def blip_delay(exc: BaseException) -> float | None:
    """Seconds to wait before planning the turn once more, or None when the
    failure is not a blip. Retry-After is honoured up to BLIP_MAX_WAIT_S."""
    for e in _chain(exc):
        if _status(e) in BLIP_STATUS:
            wait = getattr(e, "retry_after", None)
            if wait is None and (resp := _error_response(e)) is not None:
                wait = parse_retry_after(resp.headers.get("retry-after"))
            return min(BLIP_MAX_WAIT_S, wait) if wait is not None else BLIP_WAIT_S
        if _network(e):
            return BLIP_WAIT_S
    return None


def next_step(exc: BaseException) -> str | None:
    """What the user can do about a failed model call, in one sentence."""
    for e in _chain(exc):
        if advice := getattr(e, "advice", None):
            return advice
        status = _status(e)
        if status in (401, 403):
            return "Re-enter the key in Settings > Models (or check the key variable for the command line)."
        if status == 429:
            return "Wait a minute or pick another model."
        if status in BLIP_STATUS:
            return "Try again in a minute or pick another model."
        if _network(e):
            return "Check your connection or proxy, then try again."
    return None


def unreadable_reply(exc: BaseException) -> bool:
    """The model server ended the stream because it could not parse the
    model's own reply (public #1060): Ollama runs its Qwen tool-call parser
    over every reply, even with no tools sent, and a line that looks like
    `<tool_call>` XML ends the stream with an error event such as "XML syntax
    error on line 3: unexpected EOF" ("qwen tool call parsing failed" in its
    log). The request itself was fine, so planning the turn once more can
    work. Any other provider error is not this."""
    if not isinstance(exc, ProviderError):
        return False
    text = str(exc).lower()
    return "xml syntax error" in text or "tool call parsing failed" in text


def on_newest(messages: Sequence[Message], images: Sequence[Frame]) -> list[Message]:
    """`messages` with `images` on the newest user message."""
    out = list(messages)
    if images:
        if not out or out[-1].role != "user":
            out.append(Message("user", ""))
        out[-1] = replace(out[-1], images=(*out[-1].images, *images))
    return out


@dataclass
class Kept:
    """What the vendor still has of a conversation (config send_only_new)."""

    id: str  # of its last reply
    messages: list[Message]  # up to and with that reply
    resent: bool = False  # it had lost the conversation just before

    def rest(self, messages: list[Message]) -> list[Message] | None:
        """The messages it does not have, None if it has anything else."""

        def said(m: Message) -> tuple:
            return m.role, m.content, m.images  # the cache mark moves along

        n = len(self.messages)
        if len(messages) > n and all(said(a) == said(b) for a, b in zip(self.messages, messages)):
            return messages[n:]
        return None


class Apart:
    """A reply can come as several messages (OpenAI: what it does now, then the
    answer). Each starts a line of its own: `w 3000` twice is not `w 3000w 3000`."""

    def __init__(self):
        self.part, self.end = None, "\n"

    def delta(self, event: dict) -> None:
        """Changes the text of a `response.output_text.delta` event."""
        part = event.get("output_index"), event.get("content_index")
        text = event.get("delta") or ""
        if text and part != self.part:
            if self.part is not None and self.end != "\n":
                event["delta"] = text = "\n" + text
            self.part = part
        self.end = text[-1:] or self.end


def picture_tokens(width: int, height: int) -> int:
    """About what a picture costs: one token per 28x28 patch (Claude; OpenAI's
    patches are 32x32). An adapter whose vendor counts differently has its own
    `picture_tokens`."""
    return math.ceil(width / 28) * math.ceil(height / 28)


# Set in the task of a request that may be dropped (Brain._ask_early): closing it
# closes its connection, so providers/_http.py gets another one ready.
spare_connection: ContextVar[bool] = ContextVar("spare_connection", default=False)


@dataclass
class StreamTiming:
    """Wall-clock marks (time.monotonic seconds) for one streamed request."""

    request_start: float = field(default_factory=time.monotonic)
    headers_at: float | None = None  # response headers received (transport done)
    first_token_at: float | None = None  # first non-empty text delta
    done_at: float | None = None
    input_tokens: int | None = None  # all of them, cached ones too
    cached_tokens: int | None = None  # of those, read from the vendor's prompt cache
    output_tokens: int | None = None
    reply_id: str | None = None  # the vendor's name for this reply
    # The reply stopped at the output token limit (max_tokens): its last
    # line may be cut in the middle, so the loop does not run it.
    truncated: bool = False

    def mark_headers(self) -> None:
        if self.headers_at is None:
            self.headers_at = time.monotonic()

    def mark_token(self) -> None:
        if self.first_token_at is None:
            self.first_token_at = time.monotonic()

    def mark_done(self) -> None:
        self.done_at = time.monotonic()


@runtime_checkable
class Provider(Protocol):
    name: str  # "openai:gpt-6.1-terra"
    supports_images: bool
    supports_audio_in: bool

    def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        """Yield text deltas. Implemented as `async def ... yield`."""
        ...
