"""A task of several steps, with each provider: the real brain and the real
adapter against a local server, and the requests that server got."""

import asyncio
import base64
import json
import logging
from io import BytesIO

import pytest
from PIL import Image

import test_chatgpt_provider
from test_chatgpt_provider import provider_for
from test_cloud_providers import frame as bedrock_frame
from test_cloud_providers import text as bedrock_text
from test_connection_reuse import END, KEYS, STREAM, rest_read, serving, sse
from test_pieces import DOT, H, W, brain_for, frame, screen

from freefall.clock import SessionClock
from freefall.config import Config
from freefall.providers import chatgpt, cloud_auth, get_provider
from freefall.telemetry import Telemetry

codex = test_chatgpt_provider.codex  # the fixture that stands in for the Codex CLI

KEY = "Zq7-made-up-key-0123456789"
REPLIES = ["c 11 12\n", "w 1\n", "w 2\n", "w 3\n", "w 4\n", "done ok\n"]
RED, BLUE = screen((DOT, "red")), screen((DOT, "blue"))
# After the first picture: a change, none, none again, two changes of one place.
SCREENS = [RED, RED, RED, BLUE, RED]
PICTURES = [1, 1, 0, 0, 1, 1]

LOW = {"effort": "low"}
# spec -> what its requests say about thinking and the length of the reply (600 asked)
SPECS = {
    "openai:gpt-6-luna": {"reasoning": LOW, "max_output_tokens": 4696},
    "anthropic:claude-opus-5-6": {"output_config": LOW, "max_tokens": 4696},
    "gemini:gemini-3.8-flash": {
        "generationConfig": {"maxOutputTokens": 2648, "temperature": 0.2, "thinkingConfig": {"thinkingLevel": "low"}}
    },
    "openrouter:anthropic/claude-haiku-5.5": {"reasoning": {"enabled": False}, "max_tokens": 600},
    "vercel:openai/gpt-6-luna": {"reasoning": {**LOW, "exclude": True}, "max_tokens": 4696},
    "vercel:anthropic/claude-opus-5.6": {"reasoning": {**LOW, "exclude": True}, "max_tokens": 4696},
    "deepseek:deepseek-flash": {"thinking": {"type": "disabled"}, "max_tokens": 600},
    "openai-compatible:some-model": {"max_tokens": 600},
    "bedrock:global.anthropic.claude-opus-5-6": {"outputConfig": LOW, "inferenceConfig": {"maxTokens": 4696}},
    "vertex:claude-opus-5-6": {"output_config": LOW, "max_tokens": 4696},
    "vertex:gemini-3.8-flash": {
        "generationConfig": {"maxOutputTokens": 2648, "temperature": 0.2, "thinkingConfig": {"thinkingLevel": "low"}}
    },
}


def reply(spec, line):
    """One whole answer of this provider that says `line`."""
    vendor = spec.partition(":")[0]
    if vendor == "bedrock":
        end = [bedrock_frame("messageStop", {"stopReason": "end_turn"}), bedrock_frame("metadata", {"usage": {}})]
        return sse(bedrock_text(line), *end)
    if vendor == "openai":
        return sse(
            {"type": "response.output_text.delta", "delta": line}, {"type": "response.completed", "response": {}}
        )
    if "gemini" in spec:
        return sse({"candidates": [{"content": {"parts": [{"text": line}]}, "finishReason": "STOP"}]})
    if vendor in ("anthropic", "vertex"):
        delta = {"type": "content_block_delta", "delta": {"type": "text_delta", "text": line}}
        return sse(delta, {"type": "message_stop"})
    return sse({"choices": [{"delta": {"content": line}}]}, done="[DONE]")


def pictures_in(part):
    """Every picture in a request or a part of one, whatever the provider calls it."""
    if isinstance(part, dict):
        return [p for v in part.values() for p in pictures_in(v)]
    if isinstance(part, list):
        return [p for v in part for p in pictures_in(v)]
    data = part.rpartition("base64,")[2] if isinstance(part, str) else ""
    return [Image.open(BytesIO(base64.b64decode(data)))] if data.startswith("/9j/") else []


def unmarked(part):
    """Without the cache marks, which move along with the newest message."""
    if isinstance(part, dict):
        return {k: unmarked(v) for k, v in part.items() if k != "cache_control"}
    if isinstance(part, list):
        return [unmarked(v) for v in part if not (isinstance(v, dict) and "cachePoint" in v)]
    return part


def set_up(spec, url, monkeypatch, tmp_path, config=None):
    vendor = spec.partition(":")[0]
    name = vendor.upper().replace("-", "_")
    monkeypatch.setenv(f"FREEFALL_{name}_BASE_URL", url)
    monkeypatch.setenv(KEYS.get(vendor, f"{name}_API_KEY"), KEY)
    monkeypatch.setenv("AWS_REGION", "us-east-1")
    monkeypatch.setenv("GOOGLE_CLOUD_PROJECT", "my-project")
    cloud_auth.forget()
    # The whole conversation on every step, unless a test asks for less.
    config = config or Config(send_only_new=[])
    brain = brain_for(get_provider(spec, config), frame(screen()))
    brain.telemetry = Telemetry(tmp_path, SessionClock())
    brain.printed = []
    brain.print = brain.printed.append
    turn = brain._turn

    async def with_an_action(n):
        out = await turn(n)
        await rest_read()  # a dry run acts in no time, a real screen does not
        return out

    brain._turn = with_an_action
    return brain


@pytest.mark.parametrize("spec", SPECS)
def test_a_task_is_one_growing_conversation_on_one_connection(spec, monkeypatch, tmp_path, caplog):
    caplog.set_level(logging.DEBUG)

    async def go():
        async def answer(server, writer, n):
            writer.write(STREAM + reply(spec, REPLIES[n - 1]) + END)
            await writer.drain()
            if n <= len(SCREENS):
                brain.ring.push(frame(SCREENS[n - 1]))

        async with serving(answer) as server:
            brain = set_up(spec, server.url, monkeypatch, tmp_path)
            result = await brain.run("check the totals")
            return server, brain, result

    server, brain, result = asyncio.run(go())
    assert result.status == "done", (result, brain.printed)
    assert server.requests == [1] * len(REPLIES), "one connection for all steps"
    sent = [json.loads(b) for b in server.bodies]
    key = next(k for k in ("messages", "input", "contents") if k in sent[0])
    talks = [[m for m in unmarked(body[key]) if m["role"] != "system"] for body in sent]

    for n, (body, talk) in enumerate(zip(sent, talks), 1):
        assert [m["role"] for m in talk] == (["user", talk[1]["role"]] * n)[:-1] if n > 1 else ["user"]
        if n > 1:
            assert talk[1]["role"] in ("assistant", "model")
            assert talk[: len(talks[n - 2])] == talks[n - 2], "what was sent is never altered"
            assert json.dumps(REPLIES[n - 2])[1:-1] in json.dumps(talk[-2]), "then the model's own reply"
        assert {k: body.get(k) for k in SPECS[spec]} == SPECS[spec]
        newest = json.dumps(talk[-1])
        assert ("image 1 of this message is" in newest) is (n > 1 and PICTURES[n - 1] == 1)
        assert ("The screen has not changed since the last picture." in newest) is (PICTURES[n - 1] == 0)
    sizes = [[p.size for p in pictures_in(m)] for m in talks[-1] if m["role"] == "user"]
    assert [len(s) for s in sizes] == PICTURES
    assert sizes[0] == [(W, H)] and all(w * h < W * H / 4 for s in sizes[1:] for w, h in s)

    logs = caplog.text + "\n".join(brain.printed) + brain.telemetry.path.read_text(encoding="utf-8")
    assert "check the totals" in logs and KEY not in logs


@pytest.mark.parametrize("spec", SPECS)
def test_a_refusal_that_repeats_the_key_never_shows_it(spec, monkeypatch, tmp_path, caplog):
    caplog.set_level(logging.DEBUG)

    async def go():
        async def answer(server, writer, n):
            said = json.dumps({"error": {"message": f"The key {KEY} is not valid", "code": 401}}).encode()
            writer.write(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: %d\r\n\r\n%s" % (len(said), said))

        async with serving(answer) as server:
            brain = set_up(spec, server.url, monkeypatch, tmp_path)
            return brain, await brain.run("check the totals")

    brain, result = asyncio.run(go())
    assert result.status == "error" and "is not valid" in result.error
    logs = caplog.text + "\n".join(brain.printed) + brain.telemetry.path.read_text(encoding="utf-8")
    assert KEY not in logs + str(result)


@pytest.mark.parametrize("spec", SPECS)
def test_an_error_inside_the_reply_that_repeats_the_key_never_shows_it(spec, monkeypatch, tmp_path, caplog):
    caplog.set_level(logging.DEBUG)
    said = f"The key {KEY} is not valid"

    async def go():
        async def answer(server, writer, n):
            if spec.startswith("bedrock"):
                body = sse(bedrock_frame("validationException", {"message": said}, "exception"))
            else:
                body = sse({"type": "error", "error": {"type": "invalid", "message": said}})
            writer.write(STREAM + body + END)

        async with serving(answer) as server:
            brain = set_up(spec, server.url, monkeypatch, tmp_path)
            return brain, await brain.run("check the totals")

    brain, result = asyncio.run(go())
    assert result.status == "error"
    logs = caplog.text + "\n".join(brain.printed) + brain.telemetry.path.read_text(encoding="utf-8")
    assert KEY not in logs + str(result)


@pytest.mark.parametrize("spec", SPECS)
def test_a_server_that_refuses_a_second_picture_gets_full_ones_alone(spec, monkeypatch, tmp_path):
    answered = []

    async def go():
        async def answer(server, writer, n):
            body = json.loads(server.bodies[-1])
            if len(pictures_in(body)) > 1:
                said = b'{"error": {"message": "at most 1 image"}}'
                writer.write(b"HTTP/1.1 400 Bad Request\r\ncontent-length: %d\r\n\r\n%s" % (len(said), said))
                return
            answered.append(body)
            writer.write(STREAM + reply(spec, "done ok\n" if len(answered) == 3 else "w 1\n") + END)
            await writer.drain()
            brain.ring.push(frame([RED, BLUE][len(answered) % 2]))

        async with serving(answer) as server:
            brain = set_up(spec, server.url, monkeypatch, tmp_path)
            return await brain.run("check the totals")

    assert asyncio.run(go()).status == "done"
    assert [[p.size for p in pictures_in(body)] for body in answered] == [[(W, H)]] * 3
    for body in answered:
        assert {k: body.get(k) for k in SPECS[spec]} == SPECS[spec], "thinking was not what it refused"


def test_chatgpt_gets_a_full_picture_each_step_from_one_codex(codex, tmp_path):
    settings = codex.home / "stub-settings.json"
    lines = json.dumps([["w 1"], ["w 2"], ["done ok"]])
    settings.write_text(json.dumps({"CODEX_STUB_LOG": str(codex.log), "CODEX_STUB_LINES": lines}), encoding="utf-8")

    async def go():
        brain = brain_for(provider_for(codex), frame(screen()))
        try:
            return await brain.run("check the totals")
        finally:
            await chatgpt.close_all()

    result = asyncio.run(go())
    entries = codex.entries()
    assert result.status == "done", result
    assert sum("app-server" in e.get("argv", ()) and "mcp" not in e["argv"] for e in entries) == 1
    turns = [e["in"]["params"] for e in entries if e.get("in", {}).get("method") == "turn/start"]
    assert [[p.size for p in pictures_in(t)] for t in turns] == [[(W, H)]] * 3
    assert all(t["effort"] == "low" and "check the totals" in json.dumps(t) for t in turns)
