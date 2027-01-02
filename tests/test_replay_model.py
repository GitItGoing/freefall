"""scripts/replay_model.py: a recorded run plays back byte for byte, in time,
and says so when anything is not as it was recorded."""

from __future__ import annotations

import asyncio
import gzip
import importlib.util
import io
import json
import os
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import httpx
import pytest
from PIL import Image, ImageDraw

from test_cloud_providers import frame as aws_frame
from test_cloud_providers import text as aws_text
from test_pieces import conversation

from freefall.providers import _http
from freefall.providers.anthropic import AnthropicProvider
from freefall.providers.base import ProviderError
from freefall.providers.bedrock import BedrockProvider
from freefall.providers.gemini import GeminiProvider
from freefall.providers.openai_compatible import OpenAICompatibleProvider
from freefall.providers.openai_responses import OpenAIResponses
from freefall.providers.vertex import VertexClaudeProvider, VertexGeminiProvider
from freefall.types import Frame, Message

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "replay_model.py"
pytestmark = pytest.mark.skipif(not SCRIPT.exists(), reason="needs scripts/replay_model.py")
KEY = "-".join(["not-a-key"] * 5)  # stands in for one


@pytest.fixture(scope="module")
def tool():
    spec = importlib.util.spec_from_file_location("replay_model", SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


@pytest.fixture(autouse=True)
def log_elsewhere(tool, tmp_path, monkeypatch):
    monkeypatch.setattr(tool, "LOG", tmp_path / "log" / "replay_model.log")


def sse(*events) -> bytes:
    return b"".join(b"data: " + (e if isinstance(e, bytes) else json.dumps(e).encode()) + b"\n\n" for e in events)


def chat(text: str) -> list:
    return [(0, sse({"choices": [{"delta": {"content": text}}]})), (0, sse(b"[DONE]"))]


class Vendor(ThreadingHTTPServer):
    """The model's real address: answers in turn with (status, headers, [(wait, bytes)], whole)."""

    daemon_threads = True

    def __init__(self, answers):
        self.answers, self.requests = list(answers), []
        super().__init__(("127.0.0.1", 0), VendorHandler)


class VendorHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True

    def log_message(self, *a):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        self.server.requests.append((self.path, dict(self.headers), body))
        status, headers, pieces, whole = self.server.answers.pop(0)
        self.send_response(status)
        for k, v in ({"Content-Type": "text/event-stream", "Set-Cookie": f"session={KEY}"} | headers).items():
            self.send_header(k, v)
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        try:
            for wait, data in pieces:
                time.sleep(wait)
                self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
            if whole:
                self.wfile.write(b"0\r\n\r\n")
        except ConnectionError:
            pass
        self.close_connection = not whole

    do_GET = do_POST


def ok(pieces) -> tuple:
    return 200, {}, pieces, True


@pytest.fixture
def run(tool, tmp_path):
    """Start servers in this process; `run(server)` gives the address."""
    started = []

    def start(server):
        thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.01}, daemon=True)
        thread.start()
        started.append(server)
        return f"http://127.0.0.1:{server.server_port}"

    yield start
    for server in started:
        server.shutdown()
        server.server_close()


def recorder(tool, run, path, answers, vendor="openai-compatible"):
    model = Vendor(answers)
    rec = tool.Recorder(0, run(model), vendor, path)
    return model, rec, run(rec)


def replayer(tool, run, path, fast=True, go_on=False):
    rep = tool.Replayer(0, tool.load(path)[2], fast, go_on)
    return rep, run(rep)


def post(url, body=None, path="/chat/completions", **kw):
    return httpx.post(url + path, json={"model": "m"} if body is None else body, trust_env=False, timeout=20, **kw)


def settled(server, n=1):
    """Wait until the server has ended n steps (it ends one just after its last byte)."""
    end = time.monotonic() + 10
    while time.monotonic() < end:
        if sum("end" in s for s in list(server.steps)) >= n and not getattr(server, "open", []):
            return
        time.sleep(0.01)
    raise AssertionError("the steps did not end")


def screen(box=(100, 100, 600, 500), size=(1280, 800)) -> bytes:
    im = Image.new("RGB", size, "#204060")
    ImageDraw.Draw(im).rectangle(box, fill="white")
    out = io.BytesIO()
    im.save(out, "JPEG")
    return out.getvalue()


def frame(data: bytes) -> Frame:
    with Image.open(io.BytesIO(data)) as im:
        return Frame(data, *im.size, 0.0)


def with_picture(*pictures, before=()) -> dict:
    part = lambda f: {"type": "image_url", "image_url": {"url": frame(f).data_url()}}  # noqa: E731
    return {
        "model": "m",
        "messages": [{"role": "user", "content": [part(p) for p in before]}, {"role": "assistant", "content": "ok"}]
        + [{"role": "user", "content": [*(part(p) for p in pictures), {"type": "text", "text": "go"}]}],
    }


async def ask(provider, images=()) -> str:
    try:
        return "".join([t async for t in provider.stream([Message("user", "go")], images=images)])
    finally:
        await _http.aclose_all()


GEMINI = [{"candidates": [{"content": {"parts": [{"text": t}]}}]} for t in ("click 1 2\n", 'type "żół"\n')]
CLAUDE = [
    {"type": "content_block_delta", "delta": {"type": "text_delta", "text": t}} for t in ("click 1 2\n", 'type "żół"\n')
]
CLAUDE.append({"type": "message_stop"})
RESPONSES = [{"type": "response.output_text.delta", "delta": t} for t in ("click 1 2\n", 'type "żół"\n')]
RESPONSES.append({"type": "response.completed", "response": {}})
CHAT = [{"choices": [{"delta": {"content": t}}]} for t in ("click 1 2\n", 'type "żół"\n')] + [b"[DONE]"]
BEDROCK = [aws_text(t) for t in ("click 1 2\n", 'type "żół"\n')]
BEDROCK += [aws_frame("messageStop", {"stopReason": "end_turn"}), aws_frame("metadata", {"usage": {}})]
PROVIDERS = pytest.mark.parametrize(
    "make, events",
    [
        (lambda url: OpenAICompatibleProvider("m", KEY, url), CHAT),
        (lambda url: OpenAIResponses("m", api_key=KEY, base_url=url), RESPONSES),
        (lambda url: AnthropicProvider("m", KEY, url), CLAUDE),
        (lambda url: GeminiProvider("gemini-3.5-flash", KEY, url), GEMINI),
        (lambda url: BedrockProvider("global.anthropic.claude-opus-5-6", KEY, url), BEDROCK),
        (lambda url: VertexClaudeProvider("claude-opus-5-6", KEY, url), CLAUDE),
        (lambda url: VertexGeminiProvider("gemini-3.5-flash", KEY, url), GEMINI),
    ],
    ids=["chat", "responses", "anthropic", "gemini", "bedrock", "vertex-claude", "vertex-gemini"],
)


def body(events) -> list:
    return [(0, e if events is BEDROCK else sse(e)) for e in events]


@pytest.fixture(autouse=True)
def cloud_account(monkeypatch):
    monkeypatch.setenv("AWS_REGION", "us-east-1")
    monkeypatch.setenv("GOOGLE_CLOUD_PROJECT", "my-project")
    monkeypatch.delenv("GOOGLE_CLOUD_LOCATION", raising=False)


@PROVIDERS
def test_every_provider_plays_back_the_same_text_and_no_key_is_saved(tool, run, tmp_path, capsys, make, events):
    path = tmp_path / "r.jsonl"
    model, rec, url = recorder(tool, run, path, [ok(body(events))])
    images = [frame(screen())]
    assert asyncio.run(ask(make(url), images)) == 'click 1 2\ntype "żół"\n'
    settled(rec)
    sent = {k.lower(): v for k, v in model.requests[0][1].items()}
    assert KEY in " ".join(sent.values()), "the key has to reach the model"
    assert sent["accept-encoding"] == "identity" and sent["host"].endswith(str(model.server_port))
    saved = path.read_text(encoding="utf-8")
    assert KEY not in saved and "authorization" not in saved.lower() and "cookie" not in saved.lower()
    assert "thumb" in saved, "each provider's picture has to be found"

    rep, url = replayer(tool, run, path)
    assert asyncio.run(ask(make(url), images)) == 'click 1 2\ntype "żół"\n'
    settled(rep)
    assert rep.compared == 1 and not rep.differs and not rep.problems


def test_a_key_in_the_address_or_repeated_by_the_server_is_not_saved(tool, run, tmp_path, caplog):
    path = tmp_path / "r.jsonl"
    half = len(KEY) // 2
    echo = [(0, b"your key " + KEY[:half].encode()), (0.05, KEY[half:].encode() + b" is wrong")]
    model, rec, url = recorder(tool, run, path, [(401, {}, echo, True)])
    r = post(url, path=f"/x:stream?alt=sse&key={KEY}")
    assert r.status_code == 401 and KEY in r.text and KEY in model.requests[0][0]
    settled(rec)
    assert KEY not in path.read_text() + caplog.text
    step = tool.load(path)[2][0]
    assert b"".join(p for _, p in step["pieces"]) == b"your key " + b"*" * len(KEY) + b" is wrong"
    assert step["path"] == "/x:stream"


def test_a_key_with_slashes_repeated_in_json_is_not_saved(tool, run, tmp_path):
    path, key = tmp_path / "r.jsonl", "not/a/key/" * 3
    echo = json.dumps({"error": f"bad key {key} or {key}"})
    pieces = [(0, echo.replace("/", "\\/").encode()), (0, echo.encode())]
    _, rec, url = recorder(tool, run, path, [(401, {}, pieces, True)])
    assert httpx.post(url, json={"model": "m"}, headers={"x-api-key": key}).status_code == 401
    settled(rec)
    assert b"not" not in b"".join(p for _, p in tool.load(path)[2][0]["pieces"])


def test_a_packed_answer_is_refused_since_a_key_in_it_cannot_be_found(tool, run, tmp_path, caplog):
    path = tmp_path / "r.jsonl"
    packed = gzip.compress(f"bad key {KEY}".encode())
    _, rec, url = recorder(tool, run, path, [(401, {"Content-Encoding": "gzip"}, [(0, packed)], True)])
    r = httpx.post(url, json={"model": "m"}, headers={"x-api-key": KEY})
    assert r.status_code == 502 and "packed (gzip)" in r.json()["error"]["message"]
    settled(rec)
    assert rec.problems == 1 and "packed (gzip)" in caplog.text
    assert packed not in b"".join(p for _, p in tool.load(path)[2][0]["pieces"])


@pytest.mark.skipif(os.name == "nt", reason="Windows uses ACLs")
def test_only_the_owner_can_read_a_recording(tool, run, tmp_path):
    recorder(tool, run, tmp_path / "r.jsonl", [])
    assert (tmp_path / "r.jsonl").stat().st_mode & 0o777 == 0o600


def test_an_existing_file_is_never_overwritten(tool, tmp_path, caplog):
    path = tmp_path / "r.jsonl"
    path.write_text("a paid run")
    assert tool.main(["record", "openai", str(path), "--port", "0"]) == 2
    assert path.read_text() == "a paid run" and "exists" in caplog.text
    assert tool.main(["replay", str(path), "--port", "0", "--save", str(path)]) == 2
    assert path.read_text() == "a paid run"


def test_pieces_come_straight_through_and_replay_keeps_their_time(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    _, rec, url = recorder(tool, run, path, [ok([(0.3, b"data: a\n\n"), (0.4, b"data: b\n\n")])])

    def times(url):
        t0, out = time.monotonic(), []
        with httpx.stream("POST", url + "/chat/completions", json={"model": "m"}, trust_env=False) as r:
            out.append(time.monotonic() - t0)
            for piece in r.iter_raw():
                out.append(time.monotonic() - t0)
                assert piece in (b"data: a\n\n", b"data: b\n\n"), "pieces must not be joined or held back"
        return out

    first = times(url)
    assert len(first) == 3 and first[1] < 0.6
    settled(rec)
    again = times(replayer(tool, run, path, fast=False)[1])
    assert again == pytest.approx(first, abs=0.15)
    assert times(replayer(tool, run, path)[1])[-1] < 0.25


def test_more_steps_than_recorded_are_refused_in_words_and_not_tried_again(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    _, rec, url = recorder(tool, run, path, [ok(chat("a"))])
    post(url)
    settled(rec)
    rep, url = replayer(tool, run, path)
    provider = OpenAICompatibleProvider("m", None, url)
    assert asyncio.run(ask(provider)) == "a"
    with pytest.raises(ProviderError, match="no recorded answer is left for m at /chat/completions.*1 steps") as err:
        asyncio.run(ask(provider))
    from freefall.providers.base import blip_delay

    assert blip_delay(err.value) is None
    assert rep.extra == 1 and rep.problems == 1


def test_another_model_than_recorded_is_named(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    _, rec, url = recorder(tool, run, path, [ok(chat("a"))])
    post(url)
    settled(rec)
    r = post(replayer(tool, run, path)[1], {"model": "other"})
    assert r.status_code == 409 and "other at /chat/completions" in r.json()["error"]["message"]


def test_a_recorded_error_status_comes_back_with_its_wait(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    busy = (429, {"Retry-After": "2", "Content-Type": "application/json"}, [(0, b'{"error":{"message":"busy"}}')], True)
    _, rec, url = recorder(tool, run, path, [busy, ok(chat("a"))])
    for where in (url, None):
        where = where or replayer(tool, run, path)[1]
        provider = OpenAICompatibleProvider("m", None, where)
        with pytest.raises(ProviderError, match="busy") as err:
            asyncio.run(ask(provider))
        assert err.value.status == 429 and err.value.retry_after == 2
        assert asyncio.run(ask(provider)) == "a"
        settled(rec, 2)


def test_an_answer_that_broke_off_breaks_off_again(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    _, rec, url = recorder(tool, run, path, [(200, {}, chat("a")[:1], False)])
    with pytest.raises(httpx.RemoteProtocolError):
        post(url)
    settled(rec)
    assert rec.problems == 1
    assert tool.load(path)[2][0]["how"] == tool.CUT
    with pytest.raises(httpx.RemoteProtocolError):
        post(replayer(tool, run, path)[1])


def test_a_model_that_cannot_be_reached_is_an_error_in_words(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    with socket.socket() as s:  # a port nobody listens on
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    rec = tool.Recorder(0, f"http://127.0.0.1:{port}", "openai", path)
    r = post(run(rec))
    assert r.status_code == 502 and "ConnectError" in r.json()["error"]["message"]
    settled(rec)
    assert rec.problems == 1 and tool.load(path)[2][0]["status"] == 502


def leave(url, after: bytes = b"", send: bytes | None = None) -> None:
    """A client that hangs up: once it has read `after`, or in the middle of its own request."""
    port = int(url.rpartition(":")[2])
    body = b'{"model": "m"}'
    head = b"POST /chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n\r\n" % len(body)
    with socket.create_connection(("127.0.0.1", port), timeout=10) as s:
        s.sendall(head + body if send is None else head + send)
        got = b""
        while after not in got:
            got += s.recv(4096)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))


def test_a_client_that_leaves_in_the_middle_of_an_answer(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    slow = ok([(0, b"data: a\n\n")] + [(0.05, b"data: b\n\n")] * 20)
    _, rec, url = recorder(tool, run, path, [slow, ok(chat("next"))])
    leave(url, after=b"data: a")
    settled(rec)
    assert "next" in post(url).text, "the next step still works"
    settled(rec, 2)
    assert not rec.problems, "Freefall may stop reading"
    steps = tool.load(path)[2]
    assert steps[0]["how"] == tool.LEFT and 1 <= len(steps[0]["pieces"]) < 21

    # Played back: what there is, then a clean end. It notices a client that leaves while it waits.
    steps[0]["pieces"].append((30.0, b"late"))
    rep = tool.Replayer(0, steps, False, False)
    url = run(rep)
    t0 = time.monotonic()
    leave(url, after=b"data: a")
    settled(rep)
    assert time.monotonic() - t0 < 5
    assert "next" in post(url).text and not rep.problems


def test_a_step_ends_when_freefall_leaves_and_not_at_the_models_next_piece(tool, run, tmp_path):
    """Else the next request seems to come before the end, and no own time is left."""
    path = tmp_path / "r.jsonl"
    slow = ok([(0, b"data: click 1 2\n\n"), (1.5, b"late"), (0, b"late")])
    _, rec, url = recorder(tool, run, path, [slow, slow, slow])
    for _ in range(3):
        leave(url, after=b"click")
        time.sleep(0.3)
    settled(rec, 3)
    steps = tool.load(path)[2]
    assert [s["how"] for s in steps] == [tool.LEFT] * 3 and not rec.problems
    for m in (tool.measure(rec.steps), tool.measure(steps)):
        assert len(m["own_ms"]) == 2 and all(200 < ms < 800 for ms in m["own_ms"])


def test_a_client_that_leaves_while_sending_uses_up_no_step(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    model, rec, url = recorder(tool, run, path, [ok(chat("a"))])
    leave(url, send=b'{"mod')
    assert "a" in post(url).text
    settled(rec)
    rep, url = replayer(tool, run, path)
    leave(url, send=b'{"mod')
    assert "a" in post(url).text and len(model.requests) == 1


@pytest.mark.parametrize(
    "raw, says",
    [
        (b"POST /x HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n", b" 400 "),
        (b"POST /x HTTP/1.1\r\nHost: x\r\nContent-Length: -5\r\n\r\n", b" 400 "),
        (b"POST /x HTTP/1.1\r\nHost: x\r\nContent-Length: many\r\n\r\n", b" 400 "),
        (b"POST http://elsewhere/x HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n", b" 400 "),
        (b"DELETE /x HTTP/1.1\r\nHost: x\r\n\r\n", b" 501 "),
    ],
)
def test_a_request_that_makes_no_sense_reaches_no_model(tool, run, tmp_path, raw, says):
    model, rec, url = recorder(tool, run, tmp_path / "r.jsonl", [])
    with socket.create_connection(("127.0.0.1", rec.server_port), timeout=10) as s:
        s.sendall(raw)
        assert says in s.recv(4096)
    assert not model.requests and not rec.steps


def test_two_requests_at_once_each_get_their_own_answer(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    # The checker (another model) is asked while the planner still answers, and ends first.
    _, rec, url = recorder(tool, run, path, [ok([(0.5, chat("planner")[0][1])]), ok(chat("checker"))])
    got = {}
    ask_one = lambda url, m: got.__setitem__(m, post(url, {"model": m}).text)  # noqa: E731

    def both(url, order):
        got.clear()
        threads = [threading.Thread(target=ask_one, args=(url, m)) for m in order]
        for t in threads:
            t.start()
            time.sleep(0.15)
        for t in threads:
            t.join(20)
        return "planner" in got["big"] and "checker" in got["small"]

    assert both(url, ["big", "small"])
    settled(rec, 2)
    assert [s["step"] for s in map(json.loads, path.read_text().splitlines()[1:])] == [2, 1]
    assert both(replayer(tool, run, path)[1], ["big", "small"])
    assert both(replayer(tool, run, path)[1], ["small", "big"])
    m = tool.measure(rec.steps)
    assert m["own_ms"] == [] and m["model_s"] == m["total_s"]


def test_early_requests_are_named_once_since_a_recording_cannot_tell_them_from_steps(tool, run, tmp_path, caplog):
    """ask_early: a step is asked once or twice, as the screen has it, so answers would go to the wrong step."""
    path = tmp_path / "r.jsonl"
    _, rec, url = recorder(tool, run, path, [ok(chat("a"))])
    with httpx.Client(trust_env=False) as c:
        for _ in range(2):  # what providers/_http.py _open_spare sends beside each early request
            r = c.head(url + "/")
            assert r.status_code == 200 and "close" not in r.headers.get("connection", "")
        assert "a" in c.post(url + "/chat/completions", json={"model": "m"}).text
    settled(rec)
    assert rec.problems == 1 and caplog.text.count("FREEFALL_ASK_EARLY=0") == 1
    assert len(tool.load(path)[2]) == 1, "it is no step"
    rep, url = replayer(tool, run, path)
    caplog.clear()
    httpx.head(url + "/", trust_env=False)
    assert rep.problems == 1 and "FREEFALL_ASK_EARLY=0" in caplog.text
    r = post(url)
    assert r.status_code == 409 and "FREEFALL_ASK_EARLY=0" in r.text, "it stops before a line goes to the wrong step"


def test_the_list_of_models_is_played_back_and_is_no_step(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    models = (200, {"Content-Type": "application/json"}, [(0, b'{"data":[]}')], True)
    _, rec, url = recorder(tool, run, path, [models, ok(chat("a"))])
    assert httpx.get(url + "/models", trust_env=False).json() == {"data": []}
    post(url)
    settled(rec)
    rep, url = replayer(tool, run, path)
    for _ in range(2):
        assert httpx.get(url + "/models", trust_env=False).json() == {"data": []}
    assert httpx.get(url + "/other", trust_env=False).status_code == 404
    post(url)
    settled(rep)
    assert len(rep.steps) == 1 and not rep.problems


@PROVIDERS
def test_a_conversation_in_pieces_plays_back_whole(tool, run, tmp_path, make, events):
    """A full picture, a piece, no picture, two pieces and a zoom, no picture:
    only the full one is compared, and every step gets its answer."""
    talk = conversation()

    async def go(url) -> list[str]:
        provider = make(url)
        try:
            return ["".join([t async for t in provider.stream(m, images=images)]) for m, images in talk]
        finally:
            await _http.aclose_all()

    path = tmp_path / "r.jsonl"
    _, rec, url = recorder(tool, run, path, [ok(body(events)) for _ in talk])
    first = asyncio.run(go(url))
    settled(rec, len(talk))
    assert ["thumb" in s for s in tool.load(path)[2]] == [True, False, False, False, False]
    rep, url = replayer(tool, run, path)
    assert asyncio.run(go(url)) == first == ['click 1 2\ntype "żół"\n'] * len(talk)
    settled(rep, len(talk))
    assert rep.compared == 1 and not rep.differs and not rep.problems


async def two_steps(provider) -> None:
    """A conversation with a full picture, then a piece of it."""
    piece = Image.new("RGB", (208, 208), "red")
    data = io.BytesIO()
    piece.save(data, "JPEG")
    talk = [Message("user", "go", (frame(screen()),), cache=True)]
    try:
        reply = "".join([t async for t in provider.stream(talk)])
        talk += [Message("assistant", reply), Message("user", "and", (frame(data.getvalue()),), cache=True)]
        assert "".join([t async for t in provider.stream(talk)]) == reply == 'click 1 2\ntype "żół"\n'
    finally:
        await _http.aclose_all()


def test_a_message_thread_is_recorded_and_plays_back(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    answers = [ok(body([{"type": "message_start", "message": {"id": name}}, *CLAUDE])) for name in ("m1", "m2")]
    model, rec, url = recorder(tool, run, path, answers, "anthropic")
    asyncio.run(two_steps(AnthropicProvider("m", KEY, url, only_new=True)))
    settled(rec, 2)
    threads = [json.loads(sent)["thread"] for _, _, sent in model.requests]
    assert threads == [{"type": "create"}, {"type": "continue", "previous_message_id": "m1"}]
    rep, url = replayer(tool, run, path)
    asyncio.run(two_steps(AnthropicProvider("m", KEY, url, only_new=True)))
    settled(rep, 2)
    assert rep.compared == 1 and not rep.differs and not rep.problems, "a piece is not taken for the screen"


def test_a_websocket_is_refused_and_the_run_goes_on_over_http(tool, run, tmp_path, caplog):
    path = tmp_path / "r.jsonl"
    model, rec, url = recorder(tool, run, path, [ok(body(RESPONSES))] * 2, "openai")
    asyncio.run(two_steps(OpenAIResponses("m", api_key=KEY, base_url=url, only_new=True)))
    settled(rec, 2)
    assert "no WebSocket" in caplog.text and len(model.requests) == 2 and not rec.problems
    rep, url = replayer(tool, run, path)
    asyncio.run(two_steps(OpenAIResponses("m", api_key=KEY, base_url=url, only_new=True)))
    settled(rep, 2)
    assert rep.compared == 1 and not rep.differs and not rep.problems


def record_screens(tool, run, path, *bodies):
    _, rec, url = recorder(tool, run, path, [ok(chat("a")) for _ in bodies])
    for body in bodies:
        post(url, body)
    settled(rec, len(bodies))


def test_a_different_screen_stops_the_replay_before_the_answer(tool, run, tmp_path, caplog):
    path = tmp_path / "r.jsonl"
    same, moved = with_picture(screen()), with_picture(screen((500, 200, 1000, 600)))
    record_screens(tool, run, path, same, same, same)
    rep, url = replayer(tool, run, path)
    assert post(url, same).status_code == 200
    r = post(url, moved)
    assert r.status_code == 409 and "step 2 the screen differs" in r.json()["error"]["message"]
    assert post(url, same).status_code == 409, "it stays stopped"
    assert rep.differs == [2] and rep.problems == 1 and "step 2" in caplog.text

    rep, url = replayer(tool, run, path, go_on=True)
    assert [post(url, b).status_code for b in (same, moved, same)] == [200, 200, 200]
    assert rep.differs == [2] and rep.compared == 3 and rep.problems == 1


def test_a_menu_that_is_not_open_counts_only_with_the_recorded_timing(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    record_screens(tool, run, path, with_picture(screen()))
    menu = Image.open(io.BytesIO(screen()))
    ImageDraw.Draw(menu).rectangle((110, 110, 180, 190), fill="#204060")
    out = io.BytesIO()
    menu.save(out, "JPEG")
    for fast, status in ((False, 409), (True, 200)):
        rep, url = replayer(tool, run, path, fast=fast)
        assert post(url, with_picture(out.getvalue())).status_code == status
        assert tool.DIFFERS < rep.furthest < tool.DIFFERS_FAST


def test_a_screen_of_another_size_differs(tool, run, tmp_path):
    path = tmp_path / "r.jsonl"
    record_screens(tool, run, path, with_picture(screen()))
    r = post(replayer(tool, run, path)[1], with_picture(screen((200, 200, 1200, 1000), (2560, 1600))))
    assert r.status_code == 409 and "in size: (1280, 800), now (2560, 1600)" in r.json()["error"]["message"]

    # Also in the middle of a run.
    path = tmp_path / "two.jsonl"
    record_screens(tool, run, path, *[with_picture(screen())] * 2)
    rep, url = replayer(tool, run, path)
    assert post(url, with_picture(screen())).status_code == 200
    r = post(url, with_picture(screen(size=(1920, 1080))))
    assert r.status_code == 409 and "now (1920, 1080)" in r.json()["error"]["message"]


def test_pieces_old_pictures_and_no_picture_are_not_compared(tool, run, tmp_path, caplog):
    path = tmp_path / "r.jsonl"
    full, piece, other = screen(), screen((0, 0, 50, 50), (208, 208)), screen((0, 0, 208, 208), (208, 208))
    steps = [with_picture(full), with_picture(piece, before=[full]), with_picture(before=[full]), {"model": "m"}]
    record_screens(tool, run, path, *steps, with_picture(full))
    rep, url = replayer(tool, run, path)
    steps[1] = with_picture(other, before=[full])
    bad = with_picture(full)
    bad["messages"][-1]["content"][0]["image_url"]["url"] = "data:image/jpeg;base64,/9j/AAAA"
    for body in (*steps, bad):
        assert post(url, body).status_code == 200
    assert rep.compared == 1 and not rep.differs
    assert "cannot be read, not compared" in caplog.text


def test_a_new_conversation_at_another_size_is_compared(tool, run, tmp_path):
    """The window grew in the middle of the run: the full picture that comes
    then is not taken for a piece."""
    path = tmp_path / "r.jsonl"

    def first(picture) -> dict:
        body = with_picture(picture)
        return body | {"messages": [{"role": "system", "content": "rules"}, body["messages"][-1]]}

    big, moved = (screen((x, 200, x + 500, 1000), (1600, 1200)) for x in (200, 900))
    piece = with_picture(screen((0, 0, 50, 50), (208, 208)), before=[big])
    record_screens(tool, run, path, first(screen()), first(big), piece)
    rep, url = replayer(tool, run, path)
    assert [post(url, b).status_code for b in (first(screen()), first(big), piece)] == [200, 200, 200]
    assert rep.compared == 2 and not rep.differs
    rep, url = replayer(tool, run, path)
    assert [post(url, b).status_code for b in (first(screen()), first(moved))] == [200, 409]


HEAD = '{"freefall_recording": 1, "vendor": "openai"}\n'
STEP = {"step": 1, "method": "POST", "path": "/x", "model": "m", "status": 200, "headers": {}, "head": 0.1}
STEP |= {"pieces": [[0.2, "YQ=="]], "how": "whole"}


@pytest.mark.parametrize(
    "text, says",
    [
        ("", "is empty"),
        ("\n\n", "is empty"),
        ("hello", "is not a recording"),
        ('{"freefall_recording": 2, "vendor": "openai"}\n', "is not a recording"),
        ("[]\n", "is not a recording"),
        (HEAD, "has no steps"),
        (HEAD + json.dumps(STEP)[:-9], "is damaged at line 2"),
        (HEAD + json.dumps(STEP | {"step": 2}), "steps are missing"),
        (HEAD + (json.dumps(STEP) + "\n") * 2, "there twice"),
        *(
            (HEAD + json.dumps(STEP | bad), "is damaged at line 2")
            for bad in (
                {"pieces": [[0.2, "not base64!"]]},
                {"pieces": [[0.3, "YQ=="], [0.2, "YQ=="]]},
                {"pieces": [[float("nan"), "YQ=="]]},
                {"pieces": [[1e12, "YQ=="]]},
                {"head": -1},
                {"head": "soon"},
                {"status": 99},
                {"status": "200"},
                {"headers": {"content-type": "a\r\nx: y"}},
                {"headers": {"set-cookie": "a"}},
                {"how": "?"},
                {"path": None},
                {"thumb": "YQ==", "size": [1, 1]},
            )
        ),
    ],
)
def test_a_damaged_or_empty_recording_is_named_before_the_run(tool, tmp_path, caplog, text, says):
    path = tmp_path / "r.jsonl"
    path.write_text(text)
    assert tool.main(["replay", str(path), "--port", "0"]) == 2
    assert says in caplog.text


def test_what_cannot_start_says_why(tool, tmp_path, caplog):
    good = tmp_path / "good.jsonl"
    good.write_text(HEAD + json.dumps(STEP))
    (tmp_path / "old.json").write_text('{"total_s": "long"}')
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        s.listen()
        port = str(s.getsockname()[1])
        assert tool.main(["replay", str(good), "--port", port]) == 2
        assert f"cannot start on port {port}" in caplog.text
        new = tmp_path / "new.jsonl"
        assert tool.main(["record", "openai", str(new), "--port", port]) == 2
        assert not new.exists()
    for args, says in (
        (["replay", str(good), "--port", "70000"], "70000"),
        (["replay", str(tmp_path / "none"), "--port", "0"], "cannot read"),
        (["replay", str(good), "--compare", str(tmp_path / "old.json")], "is not a report"),
        (["replay", str(good), "--compare", str(tmp_path / "none")], "is not a report"),
        (["replay", str(good), "--save", str(tmp_path / "no" / "x")], "there is no folder"),
        (["record", "openai", str(new), "--to", "http://example.com"], "cleartext"),
        (["record", "openai", str(new), "--to", f"https://user:{KEY}@example.com"], "must not contain credentials"),
        (["record", "openai", str(new), "--to", "http://localhost:18090/v1"], "own address"),
        (["record", "bedrock", str(new)], "bedrock needs --to"),
        (["record", "vertex", str(new)], "vertex needs --to"),
    ):
        caplog.clear()
        assert tool.main(args) == 2
        assert says in caplog.text and KEY not in caplog.text


def test_freefalls_own_time_is_what_lies_between_the_answers(tool):
    steps = [(0.0, 1.0), (1.1, 2.0), (2.5, 3.0), (2.6, 2.7), (3.4, 4.0)]
    m = tool.measure([{"start": a, "end": b} for a, b in steps])
    # 2.6 was sent while 2.5 was still being answered: it says nothing about Freefall.
    assert m["own_ms"] == [100.0, 500.0, 400.0] and m["total_s"] == 4.0
    assert m["model_s"] == pytest.approx(3.0) and m["own_median_ms"] == pytest.approx(400)
    assert m["own_p90_ms"] == pytest.approx(500)
    none = tool.measure([])
    assert none["total_s"] is None and none["model_s"] is None and none["own_median_ms"] is None
    assert tool.measure([{"start": 1.0, "end": 2.0}])["own_median_ms"] is None


def test_it_starts_without_looking_up_this_computers_name(tool, monkeypatch):
    """Python's HTTPServer does, and that took half a minute on GitHub's Macs."""

    def slow(*_):
        raise AssertionError("looked up the name")

    monkeypatch.setattr(socket, "getfqdn", slow)
    with tool.Model(0) as server:
        assert server.server_port == server.server_address[1] > 0


def start(*args):
    env = dict(os.environ, PYTHONPATH=str(ROOT / "src"), PYTHONUNBUFFERED="1")
    p = subprocess.Popen(
        [sys.executable, str(SCRIPT), *map(str, args)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
    )
    line = p.stdout.readline()
    assert line.startswith("FREEFALL_"), p.communicate(timeout=20)
    return p, *line.strip().split("=", 1)


@pytest.mark.skipif(os.name == "nt", reason="Windows cannot send SIGTERM or Ctrl+C to one process")
def test_the_whole_tool_from_record_to_a_compared_report(tool, run, tmp_path):
    path, old = tmp_path / "r.jsonl", tmp_path / "old.json"
    vendor = Vendor([ok(chat("a")), ok([(0.3, chat("b")[0][1])]), ok([(0, b"data: c\n\n"), (60, b"late")])])
    p, env, url = start("record", "openai-compatible", path, "--to", run(vendor), "--port", 0)
    assert env == "FREEFALL_OPENAI_COMPATIBLE_BASE_URL"
    post(url), post(url)
    p.send_signal(signal.SIGINT)
    out, err = p.communicate(timeout=20)
    assert p.returncode == 0 and "record: 2 steps" in out and "Traceback" not in err

    p, _, url = start("replay", path, "--port", 0, "--save", old)
    post(url), post(url)
    p.send_signal(signal.SIGTERM)
    out, err = p.communicate(timeout=20)
    assert p.returncode == 0 and "2 steps of 2 recorded" in out and out.endswith("ok\n"), out + err
    assert "0 of 0 recorded screens compared: nothing to say" in out

    p, _, url = start("replay", path, "--port", 0, "--fast", "--compare", old)
    post(url)
    p.send_signal(signal.SIGTERM)
    out, err = p.communicate(timeout=20)
    assert p.returncode == 1 and "1 steps of 2 recorded" in out and "NOT as recorded" in out
    assert "not the same timing" in out and "not the same number of steps" in out and "(earlier " in out

    # Stopped while an answer is still coming: kept as far as it came, and said.
    cut = tmp_path / "cut.jsonl"
    p, _, url = start("record", "openai-compatible", cut, "--to", f"http://127.0.0.1:{vendor.server_port}", "--port", 0)
    with httpx.stream("POST", url + "/chat/completions", json={"model": "m"}, trust_env=False) as r:
        still_there = r.iter_raw()  # dropped, it would close the connection
        next(still_there)
        p.send_signal(signal.SIGTERM)
        out, err = p.communicate(timeout=20)
    assert p.returncode == 1 and "step 1 was still being answered" in err
    assert tool.load(cut)[2][0]["how"] == tool.CUT
