"""Nemotron 3.5 Decision (`--decider nemotron`), ported from public #583.

The Freefall lead's conditions for the port:
- it answers in the same shape as the other deciders (Answer rows);
- bad, malformed or empty output fails closed: it raises MalformedDecision,
  and the speech check skips the utterance;
- no real provider call in tests (every request goes to a MockTransport);
- no key is sent, and no key, URL or reply body reaches a message or log.
"""

from __future__ import annotations

import asyncio
import json
import logging
from contextlib import contextmanager
from unittest.mock import patch

import httpx
import pytest

from freefall.audio.voice import VoicePipeline
from freefall.decide.base import Answer, MalformedDecision, Question
from freefall.decide.jev import JevDecider
from freefall.decide.nemotron import MODEL, NemotronDecider

SECRET = "sk-" + "nemotron" * 4  # built at runtime: not a real key, and no scanner hit
QUESTIONS = [
    Question("done", "predicate", "Open?"),
    Question("target", "choice", "Which?", ["a", "b"]),
    Question("progress", "score", "How far?", levels=3),
]
GOOD = {
    "answers": {
        "done": {"type": "noul", "noul": 0.9, "probabilities": {"yes": 0.9, "no": 0.1}},
        "target": {"type": "choice", "choice": "b", "probabilities": {"a": 0.2, "b": 0.8}},
        "progress": {"type": "score", "score": 0.4, "confidence": 0.7},
    }
}


@contextmanager
def server(reply, seen=None):
    """A Nemotron server that only exists in this process."""

    def handle(request: httpx.Request) -> httpx.Response:
        if seen is not None:
            seen.append(request)
        return reply(request) if callable(reply) else reply

    client = httpx.AsyncClient(transport=httpx.MockTransport(handle))
    with (
        patch("freefall.decide.jev.client", return_value=client),
        patch("freefall.decide.nemotron.client", return_value=client),
    ):
        yield


def ok(body) -> httpx.Response:
    return httpx.Response(200, json=body)


# ------------------------------------------------ same shape as the other deciders
def test_answers_have_the_same_shape_as_jev():
    with server(ok(GOOD)):
        nemo = asyncio.run(NemotronDecider().decide(QUESTIONS, text="hi"))
    with server(ok(GOOD)):
        jev = asyncio.run(JevDecider(api_key="test").decide(QUESTIONS, text="hi"))
    assert all(type(a) is Answer for a in nemo)

    def shape(rows):
        return [{k: v for k, v in vars(a).items() if k not in ("backend", "latency_ms")} for a in rows]

    assert shape(nemo) == shape(jev)
    assert {a.backend for a in nemo} == {f"nemotron:{MODEL}"}


# ------------------------------------------------ fail closed on bad output
MALFORMED = {
    "HTTP 500": httpx.Response(500, text="internal error"),
    "HTTP 400 JSON": httpx.Response(400, json={"error": "bad request"}),
    "empty body": httpx.Response(200, content=b""),
    "not JSON": httpx.Response(200, text="<html>gateway</html>"),
    "JSON list": ok([]),
    "JSON null": ok(None),
    "no answers": ok({}),
    "empty answers": ok({"answers": {}}),
    "answers as a list": ok({"answers": [{"name": "progress", "type": "score", "score": 0}]}),
    "row not an object": ok({"answers": {"progress": "low"}}),
    "no score": ok({"answers": {"progress": {"type": "score"}}}),
    "score out of range": ok({"answers": {"progress": {"type": "score", "score": 9}}}),
    "negative score": ok({"answers": {"progress": {"type": "score", "score": -1}}}),
    "score as text": ok({"answers": {"progress": {"type": "score", "score": "0"}}}),
    "score as boolean": ok({"answers": {"progress": {"type": "score", "score": False}}}),
    "NaN score": httpx.Response(200, content=b'{"answers": {"progress": {"type": "score", "score": NaN}}}'),
    "wrong type": ok({"answers": {"progress": {"type": "noul", "noul": 0.0}}}),
    "noul without a value": ok({"answers": {"progress": {"type": "noul"}}}),
    "another question": ok({"answers": {"other": {"type": "score", "score": 0}}}),
    "an extra answer": ok(
        {"answers": {"progress": {"type": "score", "score": 0}, "other": {"type": "score", "score": 0}}}
    ),
}


@pytest.mark.parametrize("reply", MALFORMED.values(), ids=MALFORMED.keys())
def test_bad_output_raises_malformed_decision(reply):
    with server(reply), pytest.raises(MalformedDecision):
        asyncio.run(NemotronDecider().decide([QUESTIONS[2]], text="hi"))


@pytest.mark.parametrize("reply", list(MALFORMED.values())[:8], ids=list(MALFORMED)[:8])
def test_speech_check_skips_the_utterance_on_bad_output(reply):
    loop = VoicePipeline(stt=None, decider=NemotronDecider())
    with server(reply):
        probability, _ = asyncio.run(loop._addressed("open safari"))
    assert probability is None


def test_an_unreachable_server_is_a_failed_decider_like_any_other():
    # The connection error comes through as it is: MalformedDecision is only
    # for a reply the server sent.
    def refuse(request):
        raise httpx.ConnectError("connection refused", request=request)

    with server(refuse), pytest.raises(httpx.ConnectError):
        asyncio.run(NemotronDecider().decide([QUESTIONS[0]], text="hi"))


# ------------------------------------------------ no key, nothing leaked
def test_no_key_is_sent_and_nothing_leaks(monkeypatch, caplog, capsys):
    for env in ("FREEFALL_NEMOTRON_API_KEY", "TYPESAFE_API_KEY", "OPENROUTER_API_KEY", "OPENAI_API_KEY"):
        monkeypatch.setenv(env, SECRET)
    seen: list[httpx.Request] = []
    caplog.set_level(logging.DEBUG)
    echo = httpx.Response(500, json={"error": {"message": f"bad key {SECRET}"}})
    with server(echo, seen), pytest.raises(MalformedDecision) as err:
        asyncio.run(NemotronDecider(base_url="http://127.0.0.1:18004/v1").decide([QUESTIONS[2]], text="hi"))
    request = seen[0]
    assert "authorization" not in request.headers and "x-api-key" not in request.headers
    assert SECRET not in request.content.decode()
    for text in (str(err.value), caplog.text, *capsys.readouterr()):
        assert SECRET not in text and "bad key" not in text
    # httpx's own request log names the (credential-free, checked) URL; our
    # message does not.
    assert "18004" not in str(err.value) and "127.0.0.1" not in str(err.value)
    assert json.loads(request.content)["state"] == {"text": "hi", "context": {}}
