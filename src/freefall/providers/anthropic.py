"""Anthropic Messages API (streaming SSE) over httpx."""

from __future__ import annotations

import logging
import re
from typing import Any, AsyncIterator, Sequence

from ._http import sse_json
from .base import Frame, Kept, Message, ProviderError, StreamTiming, ToolSpec, on_newest

log = logging.getLogger(__name__)

API_VERSION = "2023-06-01"
CACHE = {"cache_control": {"type": "ephemeral"}}

# Thinking counts against max_tokens, so without room for it a 600-token turn
# can spend everything thinking and return no command (as in openrouter.py).
# Billed only when used.
THINKING_HEADROOM = 4096

# An error inside the stream -> the HTTP status it stands for, so the loop
# plans the turn again after the ones that pass (base.BLIP_STATUS).
STREAM_ERRORS = {"rate_limit_error": 429, "api_error": 500, "timeout_error": 504, "overloaded_error": 529}

# Message threads (config send_only_new): Anthropic holds the conversation in
# memory, at most 1 hour after its last use, and a step sends only what is new.
# https://platform.claude.com/docs/en/build-with-claude/message-threads
THREADS_BETA = "message-threads-2026-08-12"
# It does not have the conversation as we do: send it all, once.
THREAD_LOST = frozenset({"thread_not_found", "thread_already_continued", "thread_continue_in_flight"})


def always_may_think(model: str) -> bool:
    """Claude 5 and later think unless told not to, and the newest cannot be
    told. Older models neither think by default nor all accept an effort."""
    m = re.search(r"claude-(?:[a-z]+-)?(\d+)", model)
    return m is not None and 5 <= int(m.group(1)) < 1000  # not the date in "claude-instant-20240101"


def build_payload(model: str, messages: list[Message], images: Sequence[Frame], max_tokens: int) -> dict:
    system = "\n\n".join(m.content for m in messages if m.role == "system")
    convo: list[dict] = []
    for m in on_newest(messages, images):
        if m.role == "system":
            continue
        # Images before the text, as Anthropic recommends.
        content: list[dict] = [
            {"type": "image", "source": {"type": "base64", "media_type": f.mime, "data": f.b64()}} for f in m.images
        ]
        if m.content or not content:
            content.append({"type": "text", "text": m.content})
        if m.cache:
            content[-1].update(CACHE)
        convo.append({"role": m.role, "content": content})
    payload = {"model": model, "max_tokens": max_tokens, "messages": convo, "stream": True}
    if system:
        marked = any(m.cache for m in messages if m.role == "system")
        payload["system"] = [{"type": "text", "text": system, **CACHE}] if marked else system
    if always_may_think(model):
        # Lowest latency for a control loop, as for the other vendors.
        payload["max_tokens"] = max_tokens + THINKING_HEADROOM
        payload["output_config"] = {"effort": "low"}
    return payload


async def read_events(events: AsyncIterator[dict[str, Any]], timing: StreamTiming) -> AsyncIterator[str]:
    """The text of a Messages API stream; usage and marks go to `timing`."""
    async for ev in events:
        kind = ev.get("type")
        if kind == "content_block_delta":
            delta = ev.get("delta")
            if not isinstance(delta, dict):
                raise ProviderError("Anthropic sent an invalid content block delta")
            if delta.get("type") != "text_delta":
                continue
            text = delta.get("text")
            if not isinstance(text, str):
                raise ProviderError("Anthropic sent an invalid content block delta")
            if text:
                timing.mark_token()
                yield text
        elif kind == "message_start":
            timing.reply_id = ev.get("message", {}).get("id")
            usage = ev.get("message", {}).get("usage", {})
            timing.cached_tokens = usage.get("cache_read_input_tokens")
            # input_tokens leaves out what was read from or written to the cache.
            counts = [usage.get(k) for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")]
            timing.input_tokens = None if counts[0] is None else sum(n or 0 for n in counts)
        elif kind == "message_delta":
            timing.output_tokens = ev.get("usage", {}).get("output_tokens")
            stop = (ev.get("delta") or {}).get("stop_reason")
            if stop == "max_tokens":
                timing.truncated = True
            elif stop == "refusal":
                raise ProviderError("Anthropic error: the model declined this request (refusal)")
        elif kind == "error":
            error = ev.get("error")
            why = str(error.get("type", "unknown")) if isinstance(error, dict) else "unknown"
            raise ProviderError(f"Anthropic error: {why}", status=STREAM_ERRORS.get(why))
        elif kind == "message_stop":
            timing.mark_done()
            return
    raise ProviderError("Anthropic stream ended before message_stop", status=502)


class AnthropicProvider:
    supports_images = True
    supports_history = True
    supports_audio_in = False

    def __init__(self, model: str, api_key: str | None, base_url: str, only_new: bool = False):
        self.model = model
        self.name = f"anthropic:{model}"
        self._key = api_key
        self.base_url = base_url
        self.timing = StreamTiming()
        self.threads = only_new
        self._kept: Kept | None = None

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        if not self._key:
            raise ProviderError("no Anthropic API key (set ANTHROPIC_API_KEY)")
        # Not self.timing below: another run can replace it during the reply.
        timing = self.timing = StreamTiming()
        messages = on_newest(messages, images)
        kept, self._kept = self._kept, None  # kept again only after a whole reply
        tries: list[tuple[list[Message], dict | None]] = [(messages, None)]
        if self.threads and any(m.cache for m in messages):  # a conversation that goes on
            tries.insert(0, (messages, {"type": "create"}))
            if kept and (new := kept.rest(messages)):
                tries.insert(0, (new, {"type": "continue", "previous_message_id": kept.id}))
        reply, resent = "", False
        for part, thread in tries:
            if thread and not self.threads:
                continue
            try:
                async for text in self._ask(part, thread, max_tokens, timing):
                    reply += text
                    yield text
            except ProviderError as exc:
                if not thread or reply or exc.status not in (400, 404):
                    raise
                if part is not messages and exc.code in THREAD_LOST and not kept.resent:
                    resent = True
                    log.warning("anthropic: %s; sending the whole conversation again", exc.code)
                else:
                    self.threads = False
                    log.warning("anthropic: no message threads, every step sends the whole conversation: %s", exc)
                timing.headers_at = None
                continue
            if thread and timing.reply_id:
                self._kept = Kept(timing.reply_id, [*messages, Message("assistant", reply)], resent)
            return

    async def _ask(
        self, messages: list[Message], thread: dict | None, max_tokens: int, timing: StreamTiming
    ) -> AsyncIterator[str]:
        headers = {"x-api-key": self._key, "anthropic-version": API_VERSION, "content-type": "application/json"}
        payload = build_payload(self.model, messages, (), max_tokens)
        if thread:
            headers["anthropic-beta"] = THREADS_BETA
            payload["thread"] = thread
        events = sse_json(
            f"{self.base_url}/messages",
            headers=headers,
            payload=payload,
            timing=timing,
            base_url=self.base_url,
            model_spec=self.name,
            last_event="message_stop",
        )
        async for text in read_events(events, timing):
            yield text


def create(model: str, config) -> AnthropicProvider:
    only_new = "anthropic" in config.send_only_new
    return AnthropicProvider(model, config.api_key("anthropic"), config.base_url("anthropic"), only_new)
