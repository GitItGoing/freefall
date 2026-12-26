"""Small shared HTTP helpers for adapters (httpx only, no vendor SDKs)."""

from __future__ import annotations

import asyncio
import json
import logging
import weakref
from contextlib import asynccontextmanager
from typing import Any, AsyncIterator, Callable

import httpcore
import httpx

from ..config import _is_loopback
from ..redact import redact_provider_text
from .base import ProviderError, StreamTiming, parse_retry_after, spare_connection

log = logging.getLogger(__name__)

DEFAULT_TIMEOUT = httpx.Timeout(connect=10.0, read=60.0, write=30.0, pool=10.0)
# A model server on this computer (Ollama, LM Studio, vLLM...) may need well
# over a minute before its first token on a modest GPU or the CPU, most of it
# reading a large screenshot (public #1225). Nothing is billed and nothing
# leaves the machine, so it gets longer; the task's own time limit
# (max_seconds) still ends a run that takes too long.
LOCAL_TIMEOUT = httpx.Timeout(connect=10.0, read=300.0, write=30.0, pool=10.0)


def timeout_for(url: str) -> httpx.Timeout:
    """LOCAL_TIMEOUT for a loopback server, DEFAULT_TIMEOUT for anything else."""
    try:
        host = httpx.URL(url).host
    except Exception:
        return DEFAULT_TIMEOUT
    return LOCAL_TIMEOUT if host and _is_loopback(host) else DEFAULT_TIMEOUT


USER_AGENT = "freefall/0.1"
# How long an idle connection is kept for the next step. httpx's own 5 s is
# shorter than many steps; 60 s is a common idle limit of load balancers.
LIMITS = httpx.Limits(max_connections=100, max_keepalive_connections=20, keepalive_expiry=55.0)
# After a reply's last event: how long the rest of the body may take to end
# before its connection is given up (_read_rest).
REST_S = 1.0
# How long a server may take to answer the HEAD request of a spare connection. One
# that never does must not hold one more connection after every step.
SPARE_S = 5.0


class _Dropped(httpcore.ReadError):
    """A kept connection closed before the first byte of its next reply."""


def _watch(stream: Any) -> None:
    """Have a connection that answered once say _Dropped, not just any read
    error. httpcore words a reply cut within its headers as no reply at all."""
    read, write = stream.read, stream.write
    unanswered = False

    async def watched_write(buffer: bytes, timeout: float | None = None) -> None:
        nonlocal unanswered
        unanswered = True
        await write(buffer, timeout)

    async def watched_read(max_bytes: int, timeout: float | None = None) -> bytes:
        nonlocal unanswered
        try:
            data = await read(max_bytes, timeout)
        except httpcore.ReadError as exc:
            if unanswered:
                raise _Dropped(str(exc)) from exc
            raise
        if unanswered and not data:
            raise _Dropped("closed by the server")
        unanswered = False
        return data

    stream.read, stream.write = watched_read, watched_write


class _Client(httpx.AsyncClient):
    """Sends a request again, at once, when a kept connection turns out to be
    closed: the server can drop an idle one just as the next request goes out.
    Never after the first byte of an answer. The same failure on a new
    connection, and every timeout, is the caller's."""

    spare: asyncio.Task | None = None  # opens a second connection (_open_spare)

    async def send(self, request: httpx.Request, **kwargs: Any) -> httpx.Response:
        while True:
            try:
                resp = await super().send(request, **kwargs)
            except httpx.ReadError as exc:
                if not isinstance(exc.__cause__, _Dropped):
                    raise
                # Ends: each try uses up one kept connection, then a new one.
                log.info("%s closed a kept connection (%r); sending again", request.url.host, exc)
                continue
            stream = resp.extensions.get("network_stream")
            if stream is not None and "read" not in vars(stream):
                _watch(stream)
            return resp


# base URL -> (event loop, pooled client). An httpx.AsyncClient belongs to
# the loop that first used it (its pool holds loop-owned sockets and locks),
# so a client from a finished loop must never be handed to the next one: the
# CLI runs several asyncio.run() blocks in one process.
_clients: dict[str, tuple[asyncio.AbstractEventLoop, _Client]] = {}


def _origin(url: str) -> str:
    """Keep local and remote pools separate without caching paths or query strings."""
    target = httpx.URL(url)
    return f"{target.scheme}://{target.netloc.decode('ascii')}"


def client(base_url: str = "") -> _Client:
    """One pooled client per base URL and event loop so connections are reused."""
    loop = asyncio.get_running_loop()
    entry = _clients.get(base_url)
    if entry is None or entry[0] is not loop or entry[1].is_closed:
        # Match doctor: a local model should not require NO_PROXY to be reachable.
        c = _Client(
            timeout=timeout_for(base_url),
            limits=LIMITS,
            headers={"user-agent": USER_AGENT},
            trust_env=not _is_loopback(httpx.URL(base_url).host),
        )
        _clients[base_url] = (loop, c)
    else:
        c = entry[1]
    return c


# Open WebSockets kept between steps (_openai_socket.py).
sockets: weakref.WeakSet[Any] = weakref.WeakSet()


async def aclose_all() -> None:
    """Close this loop's pooled clients and sockets. Clients from another loop
    cannot be closed safely from here; they are dropped and reclaimed by the GC."""
    loop = asyncio.get_running_loop()
    for ws in [ws for ws in sockets if ws.loop is loop]:
        sockets.discard(ws)
        ws.transport.abort()
    rest = [t for t in _rest if t.get_loop() is loop]
    for task in rest:
        task.cancel()
    await asyncio.gather(*rest, return_exceptions=True)
    for key in [k for k, (owner, _) in _clients.items() if owner is loop]:
        await _clients.pop(key)[1].aclose()


def _safe_error_text(body: bytes, limit: int = 400) -> str:
    """Error message only, with credentials scrubbed. Drops account ids and
    other echoed fields; keeps the error code when the body has one."""
    text = body.decode("utf-8", "replace")
    try:
        data = json.loads(text)
        err = data.get("error", data) if isinstance(data, dict) else data
        if isinstance(err, list) and err and isinstance(err[0], dict):
            err = err[0].get("error", err[0])
        if isinstance(err, dict):
            text = str(err.get("message") or err.get("type") or err.get("status") or err)
            code = err.get("code") or err.get("status")
            if isinstance(code, (str, int)) and str(code) not in text:
                # After the message, not before: "invalid_api_key: Incorrect..."
                # reads to redact() as "api_key: <value>" and loses a word.
                text = f"{text} ({code})"
        else:
            text = str(err)
    except (ValueError, AttributeError):
        pass
    # Scrub before cutting, so a key is never left half-visible at the limit.
    return redact_provider_text(text)[:limit]


def _error_code(body: bytes) -> str:
    """Anthropic's `error.details.error_code`, or ""."""
    try:
        return str(json.loads(body)["error"]["details"]["error_code"])
    except (ValueError, KeyError, TypeError):
        return ""


# Tasks reading the end of a finished reply or opening a spare connection; held
# so none is collected early.
_rest: set[asyncio.Task] = set()


async def _read_rest(resp: httpx.Response, lines: AsyncIterator[Any]) -> None:
    try:
        async with asyncio.timeout(REST_S):
            async for _ in lines:
                pass
    except Exception as exc:
        # The reply itself is complete: only its connection is lost.
        log.info("%s did not end its reply (%r); closing the connection", resp.url.host, exc)
    finally:
        await resp.aclose()


def json_body(headers: dict[str, str], payload: dict[str, Any]) -> dict[str, Any]:
    """`headers` and `content` of a request. httpx's own `json=` keeps every
    character that is not ASCII, and Python then takes four times as long over
    the pictures: 3 ms and not 0.8 for 300 KB."""
    head = httpx.Headers(headers)
    head.setdefault("content-type", "application/json")
    return {"headers": head, "content": json.dumps(payload, separators=(",", ":"), allow_nan=False).encode()}


async def _lines(resp: httpx.Response) -> AsyncIterator[str]:
    """The lines of a stream. httpx's `aiter_lines` also ends one at characters
    like U+2028, which JSON may hold as they are: that part of the reply was lost."""
    rest = b""
    async for data in resp.aiter_bytes():
        *lines, rest = (rest + data).split(b"\n")
        for line in lines:
            yield line.decode("utf-8", "replace").removesuffix("\r")
    if rest:
        yield rest.decode("utf-8", "replace")


async def _open_spare(c: httpx.AsyncClient, url: str) -> None:
    """Have a second open connection to this server, beside the one in use: the
    question goes out on the one kept from before, or opens one."""
    try:
        await c.head(f"{_origin(url)}/", timeout=SPARE_S)
    except Exception as exc:
        # The next request opens one itself.
        known = isinstance(exc, httpx.HTTPError)
        log.info("no spare connection to %s (%r)", httpx.URL(url).host, exc, exc_info=not known)


@asynccontextmanager
async def open_stream(
    url: str, *, headers: dict[str, str], payload: dict[str, Any] | bytes, base_url: str = ""
) -> AsyncIterator[tuple[httpx.Response, AsyncIterator[Any], Callable[[], None]]]:
    """POST `payload` and give the response, its lines, and `finished`. Bytes
    (signed: Bedrock) go out as they are, and the reply comes as bytes. Call
    `finished()` at the reply's last event and read no more lines: the few
    bytes left are read in the background, so the caller does not wait and the
    connection is kept for the next step (httpx closes one with unread bytes).
    Left without it (a cancelled turn, an error), the connection closes now."""
    c = client(base_url or _origin(url))
    raw = isinstance(payload, bytes)
    request = {"headers": headers, "content": payload} if raw else json_body(headers, payload)
    if spare_connection.get() and (c.spare is None or c.spare.done()):
        # Starts once the request below has its connection.
        c.spare = task = asyncio.create_task(_open_spare(c, url))
        _rest.add(task)
        task.add_done_callback(_rest.discard)
    resp = await c.send(c.build_request("POST", url, **request), stream=True)
    # One iterator for both readers: dropping it would close the connection.
    lines = resp.aiter_bytes() if raw else _lines(resp)
    handed_over = False

    def finished() -> None:
        nonlocal handed_over
        handed_over = True
        task = asyncio.create_task(_read_rest(resp, lines))
        _rest.add(task)
        task.add_done_callback(_rest.discard)

    try:
        yield resp, lines, finished
    finally:
        if not handed_over:
            await resp.aclose()


async def _sse_data(
    resp: httpx.Response, lines: AsyncIterator[str], finished: Callable[[], None]
) -> AsyncIterator[str | None]:
    """Mark event boundaries with None, including a missing final blank line."""
    saw_data = False
    async for line in lines:
        if not line:
            yield None
        elif line.startswith("data:"):
            data = line[5:].strip()
            if not data:
                continue
            saw_data = True
            if data == "[DONE]":
                finished()
                break
            yield data
    if not saw_data:
        kind = resp.headers.get("content-type", "").split(";")[0] or "no content type"
        raise ProviderError(f"{resp.url.host} sent no stream events (reply type {kind})")
    yield None


def model_not_found_hint(model_spec: str) -> str:
    """After a 404: which model Freefall asked for, and where that name is
    set (public #1276: a config model that was not the one used)."""
    vendor = model_spec.partition(":")[0]
    return (
        f' Freefall asked this server for the model "{model_spec}", from the `provider` setting.'
        " Pick a model the server has: in the app, Settings > Models; in ~/.config/freefall/config.toml,"
        f' provider = "{vendor}:<model name>".'
    )


async def raise_for_error(resp: httpx.Response, model_spec: str = "") -> None:
    """ProviderError for a reply of 400 or more, else nothing."""
    if resp.status_code < 400:
        return
    body = await resp.aread()
    text = f"HTTP {resp.status_code} from {resp.url.host}: {_safe_error_text(body)}"
    if resp.status_code == 404 and model_spec:
        text += model_not_found_hint(model_spec)
    raise ProviderError(
        text,
        status=resp.status_code,
        retry_after=parse_retry_after(resp.headers.get("retry-after")),
        code=_error_code(body),
    )


async def sse_json(
    url: str,
    *,
    headers: dict[str, str],
    payload: dict[str, Any],
    timing: StreamTiming | None = None,
    base_url: str = "",
    model_spec: str = "",
    last_event: str = "",
) -> AsyncIterator[dict[str, Any]]:
    """POST `payload` and yield each SSE `data:` JSON object as it arrives.
    `model_spec` ("ollama:qwen2.5vl:7b") is named when the server answers 404.
    `last_event` is the `type` of the event that ends a reply, for an API that
    sends no [DONE]."""
    async with open_stream(url, headers=headers, payload=payload, base_url=base_url) as (resp, lines, finished):
        if timing:
            timing.mark_headers()
        await raise_for_error(resp, model_spec)
        pending: list[str] = []
        async for data in _sse_data(resp, lines, finished):
            if data is None:
                if not pending:
                    continue
                raw = "\n".join(pending)
                pending.clear()
            elif pending:
                pending.append(data)
                continue
            else:
                # Some compatible servers omit separators between complete objects.
                raw = data
            try:
                event = json.loads(raw)
            except json.JSONDecodeError as exc:
                # Only an incomplete first line can continue after a newline.
                if data is not None and exc.pos == len(raw):
                    pending.append(data)
                continue
            if isinstance(event, dict):
                last = bool(last_event) and event.get("type") == last_event
                if last:
                    finished()  # before the yield: the caller may not come back
                yield event
                if last:
                    return


async def post_json(
    url: str, *, headers: dict[str, str], payload: dict[str, Any], base_url: str = "", timeout: float | None = None
) -> dict[str, Any]:
    c = client(base_url or _origin(url))
    resp = await c.post(url, **json_body(headers, payload), timeout=timeout or timeout_for(url))
    if resp.status_code >= 400:
        raise ProviderError(
            f"HTTP {resp.status_code} from {httpx.URL(url).host}: {_safe_error_text(resp.content)}",
            status=resp.status_code,
            retry_after=parse_retry_after(resp.headers.get("retry-after")),
        )
    return resp.json()
