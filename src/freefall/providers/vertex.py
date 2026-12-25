"""Claude and Gemini on Google Cloud (Vertex AI, now Agent Platform), in the
user's own project.

Spec `vertex:<model ID>`, e.g. `vertex:claude-opus-5-6` or
`vertex:gemini-3.8-flash`. Requests and replies are the ones anthropic.py and
gemini.py already speak; the address and the sign-in differ (cloud_auth.py).
GOOGLE_CLOUD_LOCATION picks where it runs: `global` (the default), `us`, `eu`
or one region. Google serves Claude models newer than Sonnet 4.6 on the first
three only.
"""

from __future__ import annotations

import re
from typing import AsyncIterator, Sequence

from . import anthropic, cloud_auth
from ._http import sse_json
from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec
from .gemini import GeminiProvider

ANTHROPIC_VERSION = "vertex-2023-10-16"
_MODEL = re.compile(r"(?:claude|gemini)-[a-z0-9.@-]+")


def publisher_url(base_url: str, publisher: str) -> str:
    location, project = cloud_auth.google_location(), cloud_auth.google_project()
    if not base_url:
        host = {
            "global": "aiplatform.googleapis.com",
            "us": "aiplatform.us.rep.googleapis.com",
            "eu": "aiplatform.eu.rep.googleapis.com",
        }.get(location, f"{location}-aiplatform.googleapis.com")
        base_url = f"https://{host}/v1"
    return f"{base_url}/projects/{project}/locations/{location}/publishers/{publisher}"


async def auth_headers(token: str | None) -> dict[str, str]:
    token = token or await cloud_auth.google_token()
    return {"authorization": f"Bearer {token}", "content-type": "application/json"}


def _advise(exc: ProviderError, key_env: str) -> None:
    if exc.status in (401, 403):
        cloud_auth.forget()
        exc.advice = cloud_auth.google_advice(key_env)


class VertexGeminiProvider(GeminiProvider):
    def __init__(self, model: str, token: str | None, base_url: str = "", key_env: str | None = None):
        super().__init__(model, token, base_url)
        self._key_env = key_env or ""  # the variable the token came from
        self.name = f"vertex:{self.model}"
        self._root = base_url

    async def headers(self) -> dict[str, str]:
        return await auth_headers(self._key)

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        self.base_url = publisher_url(self._root, "google")
        try:
            async for text in super().stream(messages, images=images, tools=tools, max_tokens=max_tokens):
                yield text
        except ProviderError as exc:
            _advise(exc, self._key_env)
            raise


class VertexClaudeProvider:
    supports_images = True
    supports_history = True
    supports_audio_in = False

    def __init__(self, model: str, token: str | None, base_url: str = "", key_env: str | None = None):
        self.model = model
        self.name = f"vertex:{model}"
        self._key = token
        self._key_env = key_env or ""  # the variable the token came from
        self.base_url = base_url
        self.timing = StreamTiming()

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        self.timing = StreamTiming()
        url = publisher_url(self.base_url, "anthropic")
        payload = anthropic.build_payload(self.model, messages, images, max_tokens)
        del payload["model"]  # the address names it
        payload["anthropic_version"] = ANTHROPIC_VERSION
        try:
            events = sse_json(
                f"{url}/models/{self.model}:streamRawPredict",
                headers=await auth_headers(self._key),
                payload=payload,
                timing=self.timing,
                base_url=url,
                model_spec=self.name,
                last_event="message_stop",
            )
            async for text in anthropic.read_events(events, self.timing):
                yield text
        except ProviderError as exc:
            _advise(exc, self._key_env)
            raise


def create(model: str, config) -> VertexClaudeProvider | VertexGeminiProvider:
    name = model.removeprefix("anthropic/").removeprefix("google/")
    if not _MODEL.fullmatch(name):
        raise ProviderError(f"vertex:{model} is not a Claude or Gemini model, e.g. vertex:claude-opus-5-6")
    kind = VertexClaudeProvider if name.startswith("claude-") else VertexGeminiProvider
    return kind(name, config.api_key("vertex"), config.base_url("vertex"), config.api_key_source("vertex"))
