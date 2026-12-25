"""Vercel AI Gateway: one key (AI_GATEWAY_API_KEY), models from many labs.

Spec `vercel:<provider/model>`, e.g. `vercel:google/gemini-3.1-flash-lite`.
The gateway speaks OpenAI Chat Completions at https://ai-gateway.vercel.sh/v1,
so frames travel as `image_url` parts. There is no default model yet: the
spec must name one (`freefall models --provider vercel --vision --tools` lists the
models that take images and call tools).

Freefall drives models with command lines (the brain grammar). When the brain passes
tools, they are sent as OpenAI function tools, and a streamed tool call comes
back as one command line (`click 120 340`), so it goes through the same parser
as text.
"""

from __future__ import annotations

import json
import logging
from typing import Any, AsyncIterator, Sequence

from ..commands import quote
from ..redact import redact_provider_text
from ._http import sse_json
from .anthropic import always_may_think
from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec
from .gemini import default_thinking
from .openai_compatible import OpenAICompatibleProvider, cached_tokens
from .openai_responses import THINKING_HEADROOM
from .openai_responses import default_effort as openai_effort

log = logging.getLogger(__name__)

BASE_URL = "https://ai-gateway.vercel.sh/v1"
KEY_ENV = "AI_GATEWAY_API_KEY"
# Tool arguments that already hold a whole command line.
_LINE_ARGS = ("line", "command")


def default_effort(model: str) -> str | None:
    """The least useful thinking, as each lab's own adapter picks it. Only for
    models that think anyway: on the others `low` would turn thinking on.
    None: nothing sent and no room added."""
    lab, _, name = model.partition("/")
    if lab == "openai":
        return openai_effort(name)
    if lab == "google" and default_thinking(name) == {"thinkingLevel": "low"}:
        return "low"
    if lab == "anthropic" and always_may_think(name):
        return "low"
    return None


def _arg(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, float) and value.is_integer():
        return str(int(value))
    if isinstance(value, (int, float)):
        return str(value)
    return quote(str(value))


def tool_call_line(name: str, arguments: str, tools: Sequence[ToolSpec] = ()) -> str:
    """One command line for a function call: the verb, then its arguments in
    the order the tool declares them (numbers bare, text quoted)."""
    name = name.strip()
    try:
        args = json.loads(arguments) if arguments.strip() else {}
    except json.JSONDecodeError:
        args = {}
    if not isinstance(args, dict):
        args = {}
    for key in _LINE_ARGS:
        if isinstance(args.get(key), str) and len(args) == 1:
            return args[key].strip()
    spec = next((t for t in tools if t.name == name), None)
    order = list((spec.parameters.get("properties") or {}) if spec else ())
    order += [k for k in args if k not in order]
    parts = [name] + [_arg(args[k]) for k in order if k in args and args[k] is not None]
    return " ".join(parts)


class VercelProvider(OpenAICompatibleProvider):
    vendor = "vercel"

    def __init__(self, model: str, api_key: str | None, base_url: str):
        super().__init__(model, api_key, base_url)
        self.effort = default_effort(model)  # "" once the model refused it

    def headers(self) -> dict[str, str]:
        if not self._key:
            raise ProviderError(f"no Vercel AI Gateway key (set {KEY_ENV})")
        return super().headers()

    def request(
        self, messages: list[Message], images: Sequence[Frame], tools: Sequence[ToolSpec], max_tokens: int
    ) -> dict:
        p = self.payload(messages, images, max_tokens + (0 if self.effort is None else THINKING_HEADROOM))
        if self.effort:
            p["reasoning"] = {"effort": self.effort, "exclude": True}
        if messages and messages[-1].cache:
            # The gateway puts the marks where the model's vendor needs them.
            p["providerOptions"] = {"gateway": {"caching": "auto"}}
        if tools:
            p["tools"] = [
                {
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters or {"type": "object", "properties": {}},
                    },
                }
                for t in tools
            ]
            p["tool_choice"] = "auto"
        return p

    async def _events(self, payload: dict) -> AsyncIterator[dict[str, Any]]:
        """The reply's events; asked once more without `reasoning` after an
        HTTP 400, which comes before any of them. The gateway does not say how
        it words a refused effort, so any 400 counts (as in gemini.py)."""
        refused = False
        while True:
            try:
                async for ev in sse_json(
                    f"{self.base_url}/chat/completions",
                    headers=self.headers(),
                    payload=payload,
                    timing=self.timing,
                    base_url=self.base_url,
                    model_spec=self.name,
                ):
                    if refused and "error" not in ev:
                        self.effort = ""  # that was it: later turns ask without it
                    yield ev
                return
            except ProviderError as exc:
                if exc.status != 400 or payload.pop("reasoning", None) is None:
                    raise
                log.warning("vercel: %s refused a request with reasoning effort; asking once without it", self.model)
                refused = True
                self.timing = StreamTiming()

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        if not self.base_url:
            raise ProviderError("no base URL for vercel")
        self.timing = StreamTiming()
        calls: dict[int, dict[str, str]] = {}  # index -> {"name", "arguments"}
        async for ev in self._events(self.request(messages, images, tools, max_tokens)):
            if "error" in ev:
                err = ev["error"]
                msg = err.get("message", "") if isinstance(err, dict) else str(err)
                raise ProviderError(f"vercel error: {redact_provider_text(msg)[:200]}")
            for choice in ev.get("choices") or []:
                delta = choice.get("delta") or {}
                text = delta.get("content")
                if text:
                    self.timing.mark_token()
                    yield text
                for tc in delta.get("tool_calls") or []:
                    slot = calls.setdefault(int(tc.get("index", len(calls))), {"name": "", "arguments": ""})
                    fn = tc.get("function") or {}
                    slot["name"] += fn.get("name") or ""
                    slot["arguments"] += fn.get("arguments") or ""
                if choice.get("finish_reason") == "length":
                    self.timing.truncated = True
            usage = ev.get("usage")
            if usage:
                self.timing.input_tokens = usage.get("prompt_tokens")
                self.timing.output_tokens = usage.get("completion_tokens")
                self.timing.cached_tokens = cached_tokens(usage)
        for _, call in sorted(calls.items()):
            if call["name"]:
                self.timing.mark_token()
                yield "\n" + tool_call_line(call["name"], call["arguments"], tools) + "\n"
        self.timing.mark_done()


def create(model: str, config) -> VercelProvider:
    return VercelProvider(model, config.api_key("vercel"), config.base_url("vercel") or BASE_URL)
