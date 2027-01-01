"""One model connection for a whole task.

Every step used to open a new connection: the adapters stop reading at the
reply's last event, and httpx closes a connection whose body was not read to
the end. A real local socket server here, because a mock transport has no
connections to count.
"""

import asyncio
import json
import time
from contextlib import asynccontextmanager

import httpx
import pytest

from test_cloud_providers import frame, text

from freefall.config import Config
from freefall.decide.base import Question
from freefall.decide.jev import JevDecider
from freefall.providers import _http, get_provider
from freefall.providers.base import Message

CHAT = [{"choices": [{"delta": {"content": "ok"}}]}]
ANTHROPIC = [
    {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "ok"}},
    {"type": "message_stop"},
]
GEMINI = [{"candidates": [{"content": {"parts": [{"text": "ok"}]}, "finishReason": "STOP"}]}]
RESPONSES = [
    {"type": "response.output_text.delta", "delta": "ok"},
    {"type": "response.completed", "response": {"usage": {}}},
]
BEDROCK = [text("ok"), frame("messageStop", {"stopReason": "end_turn"}), frame("metadata", {"usage": {}})]
END = b"0\r\n\r\n"  # the end of a chunked body
# vendor -> (spec, the events of one reply, a last line that is not JSON)
VENDORS = {
    "openai": ("openai:gpt-test", RESPONSES, ""),
    "anthropic": ("anthropic:claude-test", ANTHROPIC, ""),
    "gemini": ("gemini:gemini-test", GEMINI, ""),
    "openrouter": ("openrouter:x/y", CHAT, "[DONE]"),
    "vercel": ("vercel:x/y", CHAT, "[DONE]"),
    "deepseek": ("deepseek:deepseek-flash", CHAT, "[DONE]"),
    "openai-compatible": ("openai-compatible:m", CHAT, "[DONE]"),
    "bedrock": ("bedrock:global.anthropic.claude-test", BEDROCK, ""),
    "vertex-claude": ("vertex:claude-test", ANTHROPIC, ""),
    "vertex-gemini": ("vertex:gemini-test", GEMINI, ""),
}
KEYS = {"vercel": "AI_GATEWAY_API_KEY", "bedrock": "AWS_BEARER_TOKEN_BEDROCK", "vertex": "GOOGLE_OAUTH_ACCESS_TOKEN"}
# Gemini ends a reply by ending the body, so it has no unread rest.
WITH_LAST_EVENT = [v for v in VENDORS if "gemini" not in v]


def sse(*events, done=""):
    """The events as pieces of a chunked body; bytes (Bedrock's) as they are."""
    lines = [e if isinstance(e, bytes) else f"data: {json.dumps(e)}\n\n".encode() for e in events]
    lines += [f"data: {done}\n\n".encode()] if done else []
    return b"".join(b"%x\r\n%s\r\n" % (len(d), d) for d in lines)


class Server:
    """Counts connections. `answer(server, writer, n)` writes the reply to
    request number `n` and returns False to close the connection."""

    def __init__(self, answer):
        self.answer = answer
        self.cut = 0  # the request to hang up on with its body half sent
        self.opened = 0
        self.requests: list[int] = []  # the connection each request came on
        self.bodies: list[bytes] = []
        self.spares: list[tuple[int, bytes]] = []  # connection and head of each HEAD request
        self.gone = asyncio.Event()  # a client closed a connection

    async def handle(self, reader, writer):
        self.opened += 1
        me = self.opened
        try:
            while head := await reader.readuntil(b"\r\n\r\n"):
                if head.startswith(b"HEAD"):
                    self.spares.append((me, head))
                    writer.write(b"HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\n\r\n")
                    continue
                size = next(int(h.split(b":")[1]) for h in head.split(b"\r\n") if h.lower().startswith(b"content-len"))
                self.requests.append(me)
                if len(self.requests) == self.cut:
                    break
                self.bodies.append(await reader.readexactly(size))
                if await self.answer(self, writer, len(self.requests)) is False:
                    break
        except (asyncio.IncompleteReadError, ConnectionError):
            self.gone.set()
        finally:
            writer.close()


STREAM = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"


def replies(vendor, end=END):
    _, events, done = VENDORS[vendor]

    async def answer(server, writer, n):
        writer.write(STREAM + sse(*events, done=done) + end)
        await writer.drain()

    return answer


@asynccontextmanager
async def serving(answer):
    server = Server(answer)
    listener = await asyncio.start_server(server.handle, "127.0.0.1", 0)
    server.url = "http://127.0.0.1:%d" % listener.sockets[0].getsockname()[1]
    try:
        yield server
    finally:
        listener.close()
        await _http.aclose_all()


def planner(vendor, url, monkeypatch):
    spec = VENDORS[vendor][0]
    vendor = spec.partition(":")[0]
    name = vendor.upper().replace("-", "_")
    monkeypatch.setenv(f"FREEFALL_{name}_BASE_URL", url)
    monkeypatch.setenv(KEYS.get(vendor, f"{name}_API_KEY"), "k" * 12)
    monkeypatch.setenv("AWS_REGION", "us-east-1")
    monkeypatch.setenv("GOOGLE_CLOUD_PROJECT", "my-project")
    # These servers speak plain HTTP; test_send_only_new.py has the WebSocket.
    return get_provider(spec, Config(send_only_new=[]))


async def step(provider):
    """One turn; how long the brain waited for it, in seconds."""
    t0 = time.monotonic()
    assert "".join([c async for c in provider.stream([Message("user", "hi")])]) == "ok"
    return time.monotonic() - t0


async def rest_read():
    """An action takes far longer than reading the rest of a reply does."""
    async with asyncio.timeout(5):
        while _http._rest:
            await asyncio.sleep(0.001)


@pytest.mark.parametrize("vendor", VENDORS)
def test_steps_share_one_connection(vendor, monkeypatch):
    async def go():
        async with serving(replies(vendor)) as server:
            for _ in range(4):
                # A new adapter each time: the connection is not the adapter's.
                await step(planner(vendor, server.url, monkeypatch))
                await rest_read()
            assert server.requests == [1, 1, 1, 1]

    asyncio.run(go())


def test_a_reply_that_ends_a_little_late_still_keeps_its_connection(monkeypatch):
    async def go():
        async def answer(server, writer, n):
            await replies("anthropic", end=b"")(server, writer, n)
            await handed_over.wait()
            handed_over.clear()
            writer.write(END)

        handed_over = asyncio.Event()
        async with serving(answer) as server:
            provider = planner("anthropic", server.url, monkeypatch)
            for _ in range(2):
                await step(provider)  # returns though the end has not come
                handed_over.set()
                await rest_read()
            assert server.requests == [1, 1]

    asyncio.run(go())


@pytest.mark.parametrize("vendor", WITH_LAST_EVENT)
@pytest.mark.parametrize("chatty", [False, True], ids=["silent", "chatty"])
def test_a_stream_that_never_ends_holds_up_no_step(vendor, chatty, monkeypatch):
    monkeypatch.setattr(_http, "REST_S", 0.5)

    async def go():
        async def answer(server, writer, n):
            await replies(vendor, end=b"")(server, writer, n)
            while chatty:  # bytes keep coming: the limit is for all of them
                writer.write(b"d\r\n: keepalive\n\n\r\n")
                await writer.drain()
                await asyncio.sleep(0.01)

        async with serving(answer) as server:
            provider = planner(vendor, server.url, monkeypatch)
            # The second step starts while the first body is still open.
            assert await step(provider) < 0.4 and await step(provider) < 0.4
            assert server.requests == [1, 2]
            await rest_read()
            async with asyncio.timeout(2):
                await server.gone.wait()
            await step(provider)
            assert server.requests == [1, 2, 3]  # an unfinished one is never used again

    asyncio.run(go())


@pytest.mark.parametrize("vendor", VENDORS)
@pytest.mark.parametrize("how", ["closed", "cancelled"])
def test_a_cancelled_turn_closes_its_connection_at_once(vendor, how, monkeypatch):
    async def go():
        async def answer(server, writer, n):
            if n > 1:
                return await replies(vendor)(server, writer, n)
            writer.write(STREAM + sse(VENDORS[vendor][1][0]))
            await writer.drain()

        async with serving(answer) as server:
            provider = planner(vendor, server.url, monkeypatch)
            stream = provider.stream([Message("user", "hi")])
            assert await anext(stream) == "ok"
            t0 = time.monotonic()
            if how == "closed":
                await stream.aclose()
            else:
                waiting = asyncio.ensure_future(anext(stream))
                await asyncio.sleep(0.05)
                waiting.cancel()
                await asyncio.gather(waiting, return_exceptions=True)
            async with asyncio.timeout(2):
                await server.gone.wait()
            assert time.monotonic() - t0 < 0.5 and not _http._rest
            await step(provider)
            assert server.requests == [1, 2]

    asyncio.run(go())


REFUSED = b'{"error": {"message": "Unsupported value", "param": "reasoning.effort"}}'


@pytest.mark.parametrize("spec", ["openai:gpt-6-luna", "vercel:openai/gpt-6-luna"])
def test_a_refused_thinking_setting_keeps_the_connection(spec, monkeypatch):
    vendor = spec.partition(":")[0]
    monkeypatch.setitem(VENDORS, vendor, (spec, *VENDORS[vendor][1:]))

    async def go():
        async def answer(server, writer, n):
            if n > 1:
                return await replies(vendor)(server, writer, n)
            writer.write(b"HTTP/1.1 400 Bad Request\r\ncontent-length: %d\r\n\r\n%s" % (len(REFUSED), REFUSED))

        async with serving(answer) as server:
            provider = planner(vendor, server.url, monkeypatch)
            for _ in range(2):
                await step(provider)
                await rest_read()
            assert server.requests == [1, 1, 1]  # refused, asked again, next turn

    asyncio.run(go())


@pytest.mark.parametrize("spec", ["openai:gpt-6-luna", "vercel:openai/gpt-6-luna"])
def test_a_connection_closed_in_the_middle_of_a_refusal_is_an_error(spec, monkeypatch):
    vendor = spec.partition(":")[0]
    monkeypatch.setitem(VENDORS, vendor, (spec, *VENDORS[vendor][1:]))

    async def go():
        async def answer(server, writer, n):
            writer.write(b"HTTP/1.1 400 Bad Request\r\ncontent-length: %d\r\n\r\n%s" % (len(REFUSED) + 9, REFUSED))
            return False

        async with serving(answer) as server:
            async with asyncio.timeout(5):
                with pytest.raises((httpx.ReadError, httpx.RemoteProtocolError)):
                    await step(planner(vendor, server.url, monkeypatch))
            assert server.requests == [1]

    asyncio.run(go())


def test_a_connection_the_server_closed_while_idle_is_not_used(monkeypatch):
    async def go():
        async def answer(server, writer, n):
            await replies("anthropic")(server, writer, n)
            return False

        async with serving(answer) as server:
            provider = planner("anthropic", server.url, monkeypatch)
            for _ in range(3):
                await step(provider)
                await rest_read()
                await asyncio.sleep(0.05)  # the close arrives
            assert server.requests == [1, 2, 3]

    asyncio.run(go())


@pytest.mark.parametrize("vendor", ["openai", "openai-compatible"])
def test_a_close_that_crosses_the_next_request_is_sent_again_at_once(vendor, monkeypatch):
    async def go():
        async def answer(server, writer, n):
            if n == 2:
                return False  # closed as the request arrived: no reply
            await replies(vendor)(server, writer, n)

        async with serving(answer) as server:
            provider = planner(vendor, server.url, monkeypatch)
            await step(provider)
            await rest_read()
            assert await step(provider) < 0.5  # not the brain's 1 s wait
            assert server.requests == [1, 1, 2]

    asyncio.run(go())


def test_a_close_while_a_screenshot_is_being_sent_is_sent_again(monkeypatch):
    async def go():
        async with serving(replies("anthropic")) as server:
            server.cut = 2
            provider = planner("anthropic", server.url, monkeypatch)
            await step(provider)
            await rest_read()
            big = provider.stream([Message("user", "x" * 8_000_000)])
            assert [c async for c in big] == ["ok"]
            assert server.requests == [1, 1, 2]

    asyncio.run(go())


HEAD = b"HTTP/1.1 200 OK\r\ncontent-length: 20\r\n"


@pytest.mark.parametrize(
    "sent",
    [HEAD, HEAD + b"\r\n{", b"HTTP/1.1 103 Early Hints\r\n\r\n", b"not http\r\n\r\n"],
    ids=["half the headers", "half the body", "only an interim reply", "not http"],
)
def test_a_request_is_not_sent_twice_once_the_answer_began(sent):
    """The model may have done (and billed) the work already."""

    async def go():
        async def answer(server, writer, n):
            writer.write(HEAD + b"\r\n" + b"{}".ljust(20) if n == 1 else sent)
            return n == 1

        async with serving(answer) as server:
            assert await _http.post_json(server.url, headers={}, payload={}) == {}
            with pytest.raises((httpx.ReadError, httpx.RemoteProtocolError)):
                await _http.post_json(server.url, headers={}, payload={})
            assert server.requests == [1, 1]

    asyncio.run(go())


@pytest.mark.parametrize("sent", [b"", STREAM + sse(CHAT[0])], ids=["no reply", "half a reply"])
def test_any_other_lost_connection_is_the_brains_to_retry(sent, monkeypatch):
    """A new connection that fails, or a reply cut part way, is not sent again
    here: a line of it may already have run."""

    async def go():
        async def answer(server, writer, n):
            if n == 1 and sent:
                return await replies("openai-compatible")(server, writer, n)
            writer.write(sent)
            return False

        async with serving(answer) as server:
            provider = planner("openai-compatible", server.url, monkeypatch)
            if sent:
                await step(provider)
                await rest_read()
            with pytest.raises((httpx.ReadError, httpx.RemoteProtocolError)):
                await step(provider)
            assert server.requests == ([1, 1] if sent else [1])

    asyncio.run(go())


def test_a_connection_outlasts_a_slow_step(monkeypatch):
    """httpx's own limit is 5 s, shorter than many steps."""
    now = [0.0]
    real = time.monotonic

    class Clock:
        monotonic = staticmethod(lambda: real() + now[0])

    monkeypatch.setattr("httpcore._async.http11.time", Clock)

    async def go():
        async with serving(replies("anthropic")) as server:
            provider = planner("anthropic", server.url, monkeypatch)
            for wait in (45, 65, 0):
                await step(provider)
                await rest_read()
                now[0] += wait
            assert server.requests == [1, 1, 2]

    asyncio.run(go())


def test_jev_questions_share_one_connection():
    async def go():
        async def answer(server, writer, n):
            if n == 2:
                return False
            body = b'{"answers": {"done": {"type": "noul", "noul": 0.9}}}'
            writer.write(b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\n\r\n%s" % (len(body), body))

        async with serving(answer) as server:
            jev = JevDecider(api_key="test", base_url=server.url)
            for _ in range(3):
                (reply,) = await jev.decide([Question("done", "predicate", "Open?")], text="hi")
                assert reply.probability == 0.9
            assert server.requests == [1, 1, 2, 2]  # the lost one was asked again

    asyncio.run(go())


def test_closing_the_clients_ends_a_rest_still_being_read(monkeypatch):
    async def go():
        async with serving(replies("anthropic", end=b"")) as server:
            await step(planner("anthropic", server.url, monkeypatch))
            assert _http._rest
            t0 = time.monotonic()
            await _http.aclose_all()
            assert not _http._rest and time.monotonic() - t0 < 0.5
            async with asyncio.timeout(2):
                await server.gone.wait()

    asyncio.run(go())
