"""Amazon Bedrock `ConverseStream` over httpx: models in the user's own AWS account.

Spec `bedrock:<model ID>`, e.g. `bedrock:global.anthropic.claude-opus-5-6`: a
model ID, an inference profile ID or an ARN, as Bedrock writes them. Converse
takes the same request for every company's models (Claude, GPT, Nova, Qwen).
The reply is Amazon's binary event stream, not SSE.

Sign-in and region: cloud_auth.py.
"""

from __future__ import annotations

import json
import re
import struct
import zlib
from typing import Any, AsyncIterator, Sequence
from urllib.parse import quote

from ..commands import NORM1000, model_space
from ..redact import redact_provider_text
from . import _http, cloud_auth
from .anthropic import THINKING_HEADROOM, always_may_think
from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec, on_newest

CACHE = {"cachePoint": {"type": "default"}}
# The Claude models that take a cache mark here, 4.5 and later. Bedrock refuses
# it for GPT; Nova caches text by itself.
TAKES_CACHE = re.compile(r"claude-[a-z]+-(?:4-[5-9]|[5-9]|\d\d)\b")

# A frame of text is a few hundred bytes; Amazon's own limit is 16 MB.
MAX_FRAME = 16 * 1024 * 1024
_PRELUDE = struct.Struct(">III")
# Header value types with a fixed size: true, false, byte, short, int, long, timestamp, UUID.
_FIXED = {0: 0, 1: 0, 2: 1, 3: 2, 4: 4, 5: 8, 8: 8, 9: 16}

# An error inside the stream -> the HTTP status it stands for, so the loop
# plans the turn again after the ones that pass (base.BLIP_STATUS).
STREAM_ERRORS = {
    "throttlingException": 429,
    "internalServerException": 500,
    "modelStreamErrorException": 502,
    "serviceUnavailableException": 503,
    "validationException": 400,
}
# Codes of a `:message-type` "error" frame, which Amazon does not list.
SERVER_ERROR = re.compile(r"internal|unavailable|timeout|throttl", re.I)
# The start of a region -> the end of Amazon's address there.
SUFFIXES = {"cn": "amazonaws.com.cn", "eusc": "amazonaws.eu"}
REFUSED = {
    "content_filtered": "the model declined this request",
    "guardrail_intervened": "a guardrail in your AWS account stopped this request",
    "malformed_model_output": "the model's reply could not be read",
}


def _headers(data: bytes) -> dict[str, str]:
    """The text headers of a frame (`:event-type` and friends); others are skipped."""
    out: dict[str, str] = {}
    i = 0
    while i < len(data):
        end = i + 1 + data[i]
        name, kind = data[i + 1 : end].decode("utf-8"), data[end]
        i = end + 1
        if kind in (6, 7):
            size = int.from_bytes(data[i : i + 2], "big")
            i += 2
        else:
            size = _FIXED[kind]
        if i + size > len(data):
            raise ValueError("header past the end")
        if kind == 7:
            out[name] = data[i : i + size].decode("utf-8")
        i += size
    return out


async def event_stream(chunks: AsyncIterator[bytes]) -> AsyncIterator[tuple[dict[str, str], bytes]]:
    """(headers, payload) of each `application/vnd.amazon.eventstream` frame:
    total length, header length and their CRC, the headers, the payload, and a
    CRC of everything before it. A chunk may hold any part of any frame."""
    buf = bytearray()
    async for chunk in chunks:
        buf += chunk
        while len(buf) >= _PRELUDE.size:
            total, header_len, crc = _PRELUDE.unpack_from(buf)
            if zlib.crc32(buf[:8]) != crc or not header_len + 16 <= total <= MAX_FRAME:
                raise ProviderError("Bedrock sent a damaged stream")
            if len(buf) < total:
                break
            frame = bytes(buf[:total])
            del buf[:total]
            if zlib.crc32(frame[:-4]) != int.from_bytes(frame[-4:], "big"):
                raise ProviderError("Bedrock sent a damaged stream")
            try:
                headers = _headers(frame[12 : 12 + header_len])
            except (IndexError, KeyError, ValueError) as exc:
                raise ProviderError("Bedrock sent a damaged stream") from exc
            yield headers, frame[12 + header_len : -4]
    if buf:
        raise ProviderError("Bedrock's stream ended in the middle of a message", status=502)


def build_payload(model: str, messages: list[Message], images: Sequence[Frame], max_tokens: int) -> dict[str, Any]:
    system: list[dict[str, Any]] = []
    convo: list[dict[str, Any]] = []
    marks = TAKES_CACHE.search(model)
    for m in on_newest(messages, images):
        content: list[dict[str, Any]] = [
            {"image": {"format": f.mime.rpartition("/")[2].replace("jpg", "jpeg"), "source": {"bytes": f.b64()}}}
            for f in m.images
        ]
        # Converse refuses a blank text block and two turns in a row from one side.
        if m.content.strip():
            content.append({"text": m.content})
        if not content:
            continue
        if m.cache and marks:
            content.append(CACHE)
        if m.role == "system":
            system += content
        elif convo and convo[-1]["role"] == m.role:
            convo[-1]["content"] += content
        else:
            convo.append({"role": m.role, "content": content})
    # Room to think for every model: which ones do is not in the reply, and
    # only tokens used are billed.
    payload: dict[str, Any] = {
        "messages": convo,
        "inferenceConfig": {"maxTokens": max_tokens + THINKING_HEADROOM},
    }
    if system:
        payload["system"] = system
    if always_may_think(model):
        payload["outputConfig"] = {"effort": "low"}
    return payload


def _space(model: str) -> str:
    """How the model writes X and Y. The ID, or the end of an ARN, leads with
    where it runs and who made it: `us.amazon.nova-2-lite-v1:0`,
    `qwen.qwen3-vl-235b-a22b`. An application-inference-profile ARN names no
    model: the user sets `coordinate_space` (README)."""
    name = model.lower().rsplit("/", 1)[-1]
    name = re.sub(r"^(?:(?:global|us|us-gov|eu|apac|jp|au|ca)\.)?[a-z0-9-]+\.(?=[a-z])", "", name)
    # Amazon's Nova guide: positions are on a 0-1000 grid.
    return NORM1000 if name.startswith("nova") else model_space(name)


class BedrockProvider:
    supports_images = True
    supports_history = True
    supports_audio_in = False

    def __init__(self, model: str, api_key: str | None, base_url: str = "", key_env: str | None = None):
        self.model = model
        self.name = f"bedrock:{model}"
        self._key = api_key
        self._key_env = key_env or ""  # the variable it came from
        self.base_url = base_url  # "" = the region's own address
        self.coordinate_space = _space(model)
        self.timing = StreamTiming()

    async def _signed(self, url: str, region: str, body: bytes) -> dict[str, str]:
        headers = {"content-type": "application/json"}
        if self._key:
            return {**headers, "authorization": f"Bearer {self._key}"}
        creds = await cloud_auth.aws_credentials()
        return cloud_auth.sign_v4("POST", url, headers, body, creds, region, "bedrock")

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        self.timing = StreamTiming()
        region = await cloud_auth.aws_region()
        suffix = SUFFIXES.get(region.partition("-")[0], "amazonaws.com")
        base = self.base_url or f"https://bedrock-runtime.{region}.{suffix}"
        url = f"{base}/model/{quote(self.model, safe='')}/converse-stream"
        # Signed and sent as the same bytes.
        body = json.dumps(build_payload(self.model, messages, images, max_tokens)).encode()
        headers = await self._signed(url, region, body)
        stopped = False
        async with _http.open_stream(url, headers=headers, payload=body, base_url=base) as (resp, chunks, finished):
            self.timing.mark_headers()
            try:
                await _http.raise_for_error(resp, self.name)
            except ProviderError as exc:
                if exc.status in (401, 403):
                    cloud_auth.forget()
                    exc.advice = cloud_auth.aws_advice(self._key_env)
                raise
            async for head, raw in event_stream(chunks):
                kind = head.get(":event-type") or head.get(":exception-type") or head.get(":error-code") or "unknown"
                try:
                    event = json.loads(raw) if raw else {}
                except ValueError:
                    event = None
                if head.get(":message-type") != "event":
                    why = (event.get("message") if isinstance(event, dict) else None) or head.get(":error-message")
                    detail = redact_provider_text(str(why or ""))[:200]
                    status = STREAM_ERRORS.get(kind)
                    if status is None and head.get(":message-type") == "error" and SERVER_ERROR.search(kind):
                        status = 500
                    raise ProviderError(f"Bedrock error: {kind}" + (f": {detail}" if detail else ""), status=status)
                if not isinstance(event, dict):
                    raise ProviderError(f"Bedrock sent an invalid {kind} event")
                if kind == "contentBlockDelta":
                    delta = event.get("delta")
                    text = delta.get("text", "") if isinstance(delta, dict) else None
                    if not isinstance(text, str):
                        raise ProviderError("Bedrock sent an invalid content block delta")
                    if text:  # none in a reasoning delta
                        self.timing.mark_token()
                        yield text
                elif kind == "messageStop":
                    stopped = True
                    why = event.get("stopReason")
                    if why in REFUSED:
                        raise ProviderError(f"Bedrock error: {REFUSED[why]} ({why})")
                    self.timing.truncated = why in ("max_tokens", "model_context_window_exceeded")
                elif kind == "metadata":  # the last event, after messageStop
                    usage = event.get("usage") or {}
                    self.timing.cached_tokens = usage.get("cacheReadInputTokens")
                    # inputTokens leaves out what was read from or written to the cache.
                    counts = [usage.get(k) for k in ("inputTokens", "cacheReadInputTokens", "cacheWriteInputTokens")]
                    self.timing.input_tokens = None if counts[0] is None else sum(n or 0 for n in counts)
                    self.timing.output_tokens = usage.get("outputTokens")
                    if stopped:
                        finished()
                        break
        if not stopped:
            raise ProviderError("Bedrock stream ended before messageStop", status=502)
        self.timing.mark_done()


def create(model: str, config) -> BedrockProvider:
    return BedrockProvider(
        model, config.api_key("bedrock"), config.base_url("bedrock"), config.api_key_source("bedrock")
    )
