"""How much an OpenAI model thinks, on its own API and through Vercel.

The newest models think at `medium` unless told otherwise, and thinking counts
against the output limit: a 600-token turn could end with no command. No real
provider call: a MockTransport answers.
"""

from __future__ import annotations

import asyncio
import json
from unittest.mock import patch

import httpx
import pytest

from freefall.config import Config
from freefall.providers import get_provider
from freefall.providers.base import Message, ProviderError
from freefall.providers.openai_responses import THINKING_HEADROOM

KEY = "sk-test-0123456789abcdef"
ROOM = 600 + THINKING_HEADROOM
# How OpenAI words it: a value the model does not take (only `param` names the
# setting), and a model that has no such setting.
BAD_VALUE = {
    "message": "Unsupported value: 'low' is not supported with the 'm' model. Supported values are: 'medium'.",
    "param": "reasoning.effort",
    "code": "unsupported_value",
}
NO_SETTING = {
    "message": "Unsupported parameter: 'reasoning.effort' is not supported with this model.",
    "param": None,
    "code": "unsupported_parameter",
}
SPECS = ["openai:gpt-6-luna", "vercel:openai/gpt-6-luna"]


def error(status, err):
    return httpx.Response(status, json={"error": err})


def reply(spec, text="click 1 2", *late):
    if spec.startswith("openai"):
        events = [{"type": "response.output_text.delta", "delta": text}]
        events += late or [{"type": "response.completed", "response": {"usage": {}}}]
    else:
        events = [{"choices": [{"delta": {"content": text}}]}, *late]
    body = "".join(f"data: {json.dumps(e)}\n\n" for e in events) + "data: [DONE]\n\n"
    return httpx.Response(200, text=body, headers={"content-type": "text/event-stream"})


@pytest.fixture(autouse=True)
def keys(monkeypatch):
    for name in ("OPENAI_API_KEY", "AI_GATEWAY_API_KEY"):
        monkeypatch.setenv(name, KEY)


def turn(provider, *replies):
    """One turn: its text and the bodies sent. Every reply must be used."""
    seen: list[dict] = []
    left = list(replies)

    def handle(request: httpx.Request) -> httpx.Response:
        seen.append(json.loads(request.content))
        return left.pop(0)

    client = httpx.AsyncClient(transport=httpx.MockTransport(handle))

    async def go():
        return "".join([t async for t in provider.stream([Message("user", "go")], max_tokens=600)])

    with patch("freefall.providers._http.client", return_value=client):
        try:
            return asyncio.run(go()), seen
        finally:
            assert not left


def sent(spec, **config):
    """(effort, output limit) of a first turn."""
    _, (body,) = turn(get_provider(spec, Config(**config)), reply(spec))
    return (body.get("reasoning") or {}).get("effort"), body.get("max_output_tokens") or body["max_tokens"]


@pytest.mark.parametrize(
    ("model", "effort", "limit"),
    [
        ("gpt-6.3-astra", "low", ROOM),
        ("gpt-6.2-sol", "low", ROOM),
        ("gpt-6.1-terra", "low", ROOM),
        ("gpt-6-luna", "low", ROOM),
        ("gpt-5.5", "low", ROOM),
        ("gpt-5", "low", ROOM),
        ("gpt-5-mini-2025-08-07", "low", ROOM),
        ("gpt-5.3-codex", "low", ROOM),
        ("o4-mini", "low", ROOM),
        ("a-model-of-next-year", "low", ROOM),
        # These do not think unless asked: "low" would make them slower.
        ("gpt-5.4-mini", None, ROOM),
        ("gpt-5.1", None, ROOM),
        # These refuse "low" and always think.
        ("gpt-5.5-pro", None, ROOM),
        ("gpt-5-pro", None, ROOM),
        # These never think, and some allow only 4096 output tokens.
        ("gpt-4.1", None, 600),
        ("gpt-4o-mini", None, 600),
        ("gpt-4-turbo", None, 600),
    ],
)
def test_openai_models_think_little_and_have_room_to_answer(model, effort, limit):
    assert sent(f"openai:{model}") == (effort, limit)
    assert sent(f"vercel:openai/{model}") == (effort, limit)


@pytest.mark.parametrize(
    ("model", "effort"),
    [
        ("anthropic/claude-opus-5", "low"),
        ("anthropic/claude-sonnet-5.1", "low"),
        ("google/gemini-3.8-flash", "low"),
        ("google/gemini-4-argon", "low"),
        # "low" would turn thinking on, or up, for these.
        ("anthropic/claude-sonnet-4.5", None),
        ("anthropic/claude-3-haiku", None),
        ("anthropic/claude-instant-20240101", None),
        ("google/gemini-3.1-flash-lite", None),
        ("google/gemma-4-31b", None),
        ("xai/grok-vision", None),
        ("gpt-6-luna", None),
        ("a/", None),
    ],
)
def test_other_labs_on_vercel_only_where_the_model_thinks_anyway(model, effort):
    assert sent(f"vercel:{model}") == (effort, ROOM if effort else 600)


@pytest.mark.parametrize("model", ["gpt-6-luna", "gpt-5.4", "gpt-5.5-pro"])
@pytest.mark.parametrize("effort", ["none", " high "])
def test_the_configured_effort_wins(model, effort):
    assert sent(f"openai:{model}", reasoning_effort=effort) == (effort.strip(), ROOM)


def test_a_blank_configured_effort_is_no_choice():
    assert sent("openai:gpt-6-luna", reasoning_effort="  ") == ("low", ROOM)


@pytest.mark.parametrize("spec", SPECS)
@pytest.mark.parametrize("err", [BAD_VALUE, NO_SETTING, {"message": "Reasoning is not supported."}, "no reasoning"])
def test_a_model_that_refuses_the_setting_is_asked_once_without_it(spec, err, caplog):
    p = get_provider(spec, Config())
    text, (first, second) = turn(p, error(400, err), reply(spec))
    assert text == "click 1 2" and first.pop("reasoning")["effort"] == "low"
    assert second == first  # the same turn, with the same room
    assert KEY not in caplog.text and "refused" in caplog.text and "gpt-6-luna" in caplog.text
    _, (third,) = turn(p, reply(spec))  # remembered
    assert third == second


def test_a_refused_configured_effort_falls_back_to_low_not_medium():
    p = get_provider("openai:gpt-6.3-astra", Config(reasoning_effort="none"))
    text, bodies = turn(p, error(400, BAD_VALUE), reply("openai"))
    assert text == "click 1 2" and [b["reasoning"]["effort"] for b in bodies] == ["none", "low"]
    _, (third,) = turn(p, reply("openai"))  # remembered
    assert third["reasoning"] == {"effort": "low"}


def test_a_model_that_refuses_every_effort_still_works_and_never_loops():
    p = get_provider("openai:chat-latest", Config(reasoning_effort="lots"))
    text, bodies = turn(p, *[error(400, NO_SETTING)] * 2, reply("openai"))
    assert text == "click 1 2"
    assert [b.get("reasoning") for b in bodies] == [{"effort": "lots"}, {"effort": "low"}, None]
    p = get_provider("openai:chat-latest", Config(reasoning_effort="lots"))
    with pytest.raises(ProviderError, match="HTTP 400"):
        turn(p, *[error(400, NO_SETTING)] * 3)


@pytest.mark.parametrize("model", ["gpt-5.4", "gpt-5.5-pro", "gpt-4.1"])
def test_a_refused_configured_effort_leaves_the_models_own_default(model):
    p = get_provider(f"openai:{model}", Config(reasoning_effort="minimal"))
    _, bodies = turn(p, error(400, BAD_VALUE), reply("openai"))
    assert [b.get("reasoning") for b in bodies] == [{"effort": "minimal"}, None]


@pytest.mark.parametrize("spec", SPECS)
def test_a_second_refusal_is_raised_not_looped(spec):
    with pytest.raises(ProviderError, match="HTTP 400"):
        turn(get_provider(spec, Config()), error(400, BAD_VALUE), error(400, BAD_VALUE))


@pytest.mark.parametrize("spec", SPECS)
@pytest.mark.parametrize("status", [401, 429, 500])
def test_any_other_status_is_not_asked_again(spec, status):
    with pytest.raises(ProviderError, match=f"HTTP {status}"):
        turn(get_provider(spec, Config()), error(status, BAD_VALUE))


@pytest.mark.parametrize("body", [b"", b"null", b"<html>no</html>", b'{"error": {"message": "image too large"}}'])
def test_a_bad_request_about_something_else_is_raised(body):
    p = get_provider("openai:gpt-6-luna", Config())
    with pytest.raises(ProviderError, match="HTTP 400"):
        turn(p, httpx.Response(400, content=body))
    _, (body,) = turn(p, reply("openai"))
    assert body["reasoning"]["effort"] == "low"


@pytest.mark.parametrize("spec", SPECS)
def test_a_retry_that_did_not_help_is_forgotten(spec):
    # Too long a request, in words that name the setting by chance.
    err = {"message": "The input and its reasoning tokens are too large."}
    p = get_provider(spec, Config())
    with pytest.raises(ProviderError, match="too large"):
        turn(p, *[error(400, err)] * 2)
    _, (body,) = turn(p, reply(spec))
    assert body["reasoning"]["effort"] == "low"


def test_two_turns_refused_at_once_both_fall_back_to_low():
    p = get_provider("openai:gpt-6.3-astra", Config(reasoning_effort="none"))
    seen = []

    async def handle(request: httpx.Request) -> httpx.Response:
        seen.append(json.loads(request.content)["reasoning"]["effort"])
        refused = seen[-1] == "none"
        await asyncio.sleep(0.02)  # so that both are under way
        return error(400, BAD_VALUE) if refused else reply("openai")

    async def one():
        return "".join([t async for t in p.stream([Message("user", "go")], max_tokens=600)])

    async def both():
        return await asyncio.gather(one(), one())

    client = httpx.AsyncClient(transport=httpx.MockTransport(handle))
    with patch("freefall.providers._http.client", return_value=client):
        assert asyncio.run(both()) == ["click 1 2"] * 2
    assert seen == ["none", "none", "low", "low"]
    _, (body,) = turn(p, reply("openai"))
    assert body["reasoning"]["effort"] == "low"


@pytest.mark.parametrize("spec", SPECS)
def test_a_refusal_after_text_is_not_asked_again(spec):
    # A line of the reply may have run: the turn is never sent twice.
    late = {"type": "error", "error": BAD_VALUE}
    with pytest.raises(ProviderError, match="Unsupported value"):
        turn(get_provider(spec, Config()), reply(spec, "click 1", late))


def test_a_turn_that_thought_until_the_limit_says_so():
    cut = {"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}}}
    with pytest.raises(ProviderError, match="response.incomplete.*max_output_tokens"):
        turn(get_provider("openai:gpt-6-luna", Config()), reply("openai", "", cut))
