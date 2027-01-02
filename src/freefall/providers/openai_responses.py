"""Stream text commands from the OpenAI Responses SSE endpoint."""

import base64
import json
import logging
import os
import re
from contextlib import asynccontextmanager
from dataclasses import asdict

import httpx

from ._http import _safe_error_text, open_stream
from ._openai_socket import NoSocket, Refused, Socket
from .base import Apart, Frame, Message, ProviderError, StreamTiming, on_newest, parse_retry_after

log = logging.getLogger(__name__)

# Thinking counts against max_output_tokens, so without room for it a
# 600-token turn can spend everything thinking and return no command (as in
# openrouter.py). Billed only when used.
THINKING_HEADROOM = 4096


def default_effort(model: str) -> str | None:
    """The least useful thinking for a control loop: `low`, which OpenAI
    advises for tool use and planning. "" leaves the model's own default:
    GPT-5.1 to 5.4 do not think unless asked, and the pro models refuse `low`.
    None: GPT-4 and older never think."""
    if re.search(r"gpt-[34]", model):
        return None
    if re.search(r"gpt-5\.[1-4](?!\d|.*codex)|-pro\b", model):
        return ""
    return "low"


def image_part(frame: Frame):
    data = base64.b64encode(frame.jpeg).decode("ascii")
    return {"type": "input_image", "image_url": "data:image/jpeg;base64," + data}


def inputs(messages, images):
    items = []
    for m in on_newest(messages, images):
        content = m.content
        if m.images:
            text = [{"type": "input_text", "text": content}] if content else []
            content = text + [image_part(f) for f in m.images]
        items.append({"role": m.role, "content": content})
    return items


class OpenAIResponses:
    supports_images = True
    supports_history = True
    max_pictures = 400  # OpenAI takes 500 in one request
    supports_audio_in = False

    def __init__(
        self,
        model="gpt-6-luna",
        *,
        api_key=None,
        base_url="https://api.openai.com/v1",
        reasoning_effort="",
        only_new=False,
    ):
        self.model = model
        self.name = f"openai:{model}"
        self.api_key = api_key
        self.base_url = base_url.rstrip("/")
        default = default_effort(model)
        # What to send, and what instead once the model refused it: config
        # reasoning_effort, our own choice (a refused "none" must not end in
        # the model's medium), nothing.
        self.efforts = list(dict.fromkeys([reasoning_effort.strip() or default or "", default or "", ""]))
        self.headroom = 0 if default is None else THINKING_HEADROOM
        self.socket = Socket(self.base_url, lambda messages: inputs(messages, ())) if only_new else None

    async def warm(self, slept: bool = False) -> None:
        """Have a connection open for the next task (send_only_new)."""
        key = self.api_key or os.environ.get("OPENAI_API_KEY")
        if self.socket and key:
            await self.socket.warm(key, slept)

    @asynccontextmanager
    async def _ask(self, key, body, messages):
        """The events of the reply, None for a [DONE]. Refused: there is none."""
        if self.socket and any(m.cache for m in messages):  # a conversation that goes on
            try:
                async with self.socket.ask(key, body, messages) as events:
                    yield events
                    return
            except NoSocket as exc:
                self.socket = None
                log.warning("openai: no WebSocket, every step sends the whole conversation: %s", exc)
        async with open_stream(
            f"{self.base_url}/responses",
            headers={"Authorization": f"Bearer {key}"},
            payload={**body, "input": inputs(messages, ()), "stream": True},
            base_url=self.base_url,
        ) as (response, lines, finished):
            if not response.is_success:
                raise Refused(response.status_code, await response.aread(), response.headers.get("retry-after"))
            yield self._events(response, lines, finished)

    async def _events(self, response, lines, finished):
        saw_event, parts = False, Apart()
        async for line in lines:
            if not line.startswith("data:"):
                continue
            data = line[5:].strip()
            if data == "[DONE]":
                finished()
                yield None
                return
            try:
                event = json.loads(data)
            except json.JSONDecodeError:
                raise ProviderError(f"{response.url.host} sent a reply that is not valid JSON") from None
            saw_event = True
            if isinstance(event, dict):
                if event.get("type") == "response.output_text.delta":
                    parts.delta(event)
                if event.get("type") == "response.completed":
                    finished()  # before the yield: the caller may not come back
                yield event
        if not saw_event:
            kind = response.headers.get("content-type", "").split(";")[0] or "no content type"
            raise ProviderError(f"{response.url.host} sent no stream events (reply type {kind})")

    async def stream(self, messages: list[Message], *, images=(), tools=(), max_tokens=800):
        self.timing = StreamTiming()
        messages = on_newest(messages, images)
        body = {
            "model": self.model,
            "store": False,
            "max_output_tokens": max_tokens + self.headroom,
        }
        if tools:
            body["tools"] = [{"type": "function", **asdict(t)} for t in tools]
        key = self.api_key or os.environ.get("OPENAI_API_KEY")
        if not key:
            raise ProviderError("no OpenAI API key (set OPENAI_API_KEY)")
        host = httpx.URL(self.base_url).host
        efforts = self.efforts
        for n, effort in enumerate(efforts):
            body.pop("reasoning", None)
            if effort:
                body["reasoning"] = {"effort": effort}
            try:
                async with self._ask(key, body, messages) as events:
                    self.timing.mark_headers()
                    self.efforts = efforts[n:]  # only now: the refusal can have been about something else
                    async for event in events:
                        kind = event.get("type") if event else None
                        if kind == "response.output_text.delta":
                            self.timing.mark_token()
                            yield event["delta"]
                        elif event is None or kind == "response.completed":
                            self.timing.mark_done()
                            usage = (event or {"response": {}})["response"].get("usage") or {}
                            self.timing.input_tokens = usage.get("input_tokens")
                            self.timing.output_tokens = usage.get("output_tokens")
                            self.timing.cached_tokens = (usage.get("input_tokens_details") or {}).get("cached_tokens")
                            return
                        elif kind in (
                            "error",
                            "response.failed",
                            "response.incomplete",
                            "response.refusal.done",
                        ):
                            raise ProviderError(f"OpenAI Responses: {kind}" + _event_reason(event))
                    raise ProviderError("Responses stream ended prematurely")
            except Refused as exc:
                # Often only the error's `param` names the setting, so look
                # in the whole body.
                if exc.status == 400 and b"reasoning" in exc.body.lower() and effort:
                    log.warning(
                        "openai: %s refused reasoning effort %r; asking with %s",
                        self.model,
                        effort,
                        efforts[n + 1] or "its own default",
                    )
                    self.timing = StreamTiming()
                    continue
                # The body says why (invalid_api_key, model_not_found,
                # rate_limit_exceeded); keys are scrubbed from it.
                reason = _safe_error_text(exc.body, limit=200)
                raise ProviderError(
                    f"HTTP {exc.status} from {host}" + (f": {reason}" if reason else ""),
                    status=exc.status,
                    retry_after=parse_retry_after(exc.retry_after),
                ) from None


def _event_reason(event: dict) -> str:
    """ ": <code>: <message>" of an error event, scrubbed, or ""."""
    err = event.get("error")
    if not isinstance(err, dict):
        response = event.get("response")
        err = response.get("error") or response.get("incomplete_details") if isinstance(response, dict) else None
    if not isinstance(err, dict):
        return ""
    text = _safe_error_text(json.dumps({"error": err}).encode(), limit=200)
    return f": {text}" if text else ""


def create(model, config):
    return OpenAIResponses(
        model,
        api_key=config.api_key("openai"),
        base_url=config.base_url("openai") or "https://api.openai.com/v1",
        reasoning_effort=config.reasoning_effort,
        only_new="openai" in config.send_only_new,
    )
