"""The OpenAI Responses API over one WebSocket that stays open between steps
(config send_only_new). While it is open OpenAI holds the conversation in
memory, so a step sends only what is new. With store=false nothing is written
to disk there, and it is gone when the socket closes.
https://developers.openai.com/api/docs/guides/websocket-mode
"""

from __future__ import annotations

import asyncio
import json
import logging
import ssl
from collections import Counter
from contextlib import asynccontextmanager
from typing import Any, AsyncIterator, Callable

import certifi
import httpx
from websockets.asyncio.client import ClientConnection, connect
from websockets.exceptions import ConnectionClosed
from websockets.protocol import State

from ..config import ws_proxy
from . import _http
from .base import Apart, Kept, Message, ProviderError

log = logging.getLogger(__name__)
# At DEBUG websockets logs the request headers, and one is the key.
quiet = logging.getLogger(__name__ + ".websockets")
quiet.setLevel(logging.INFO)

# A socket that has seen no task may wait this long: OpenAI ends each at 60 minutes.
FRESH_S = 50 * 60
# This socket cannot go on with the conversation: open another and send it all.
LOST = frozenset({"previous_response_not_found", "websocket_connection_limit_reached"})


# (address, key) -> the open socket of the step before, what OpenAI has on it,
# and the timer that closes it. Not in the adapter: each task makes a new one.
_idle: dict[tuple[str, str], tuple[ClientConnection, Kept | None, asyncio.TimerHandle]] = {}
# (address, key) -> a socket being opened before the first step (Socket.warm).
_opening: dict[tuple[str, str], asyncio.Task[ClientConnection]] = {}
# (address, key) -> how many steps are being asked now.
_asking: Counter[tuple[str, str]] = Counter()


class NoSocket(Exception):
    """The WebSocket did not open. The text says why."""


class Refused(Exception):
    """The request was refused before any of the reply came."""

    def __init__(self, status: int, body: bytes, retry_after: str | None = None):
        self.status, self.body, self.retry_after = status, body, retry_after


def _drop(ws: ClientConnection) -> None:
    """Close now. A polite goodbye would wait for the server's."""
    _http.sockets.discard(ws)
    ws.transport.abort()


class Socket:
    def __init__(self, base_url: str, inputs: Callable[[list[Message]], list]):
        self.url = base_url.replace("http", "ws", 1) + "/responses"
        self.host = httpx.URL(base_url).host
        self.timeout = _http.timeout_for(base_url).read
        self.write_timeout = _http.timeout_for(base_url).write
        self.inputs = inputs

    def _take(self, key: str) -> tuple[ClientConnection | None, Kept | None]:
        """The socket of the step before, if it is still open. A second run at
        the same time finds none and opens its own."""
        idle = _idle.pop((self.url, key), None)
        if idle is None or idle[0].loop is not asyncio.get_running_loop():
            return None, None
        ws, kept, timer = idle
        timer.cancel()
        if ws.state is not State.OPEN:
            _drop(ws)
            return None, None
        return ws, kept

    def _put_back(self, key: str, ws: ClientConnection, kept: Kept | None, for_s: float | None = None) -> None:
        name = self.url, key
        if name in _idle and _idle[name][0].loop is ws.loop:
            _drop(ws)
            return

        def expire() -> None:
            if name in _idle and _idle[name][0] is ws:
                del _idle[name]
            _drop(ws)

        _idle[name] = ws, kept, ws.loop.call_later(for_s or _http.LIMITS.keepalive_expiry, expire)

    async def _connect(self, key: str) -> ClientConnection:
        try:
            ws = await connect(
                self.url,
                ssl=ssl.create_default_context(cafile=certifi.where()) if self.url.startswith("wss:") else None,
                additional_headers={"Authorization": f"Bearer {key}"},
                user_agent_header=_http.USER_AGENT,
                proxy=ws_proxy(self.url),
                logger=quiet,
            )
        except Exception as exc:
            raise NoSocket(f"{type(exc).__name__}: {exc}") from exc
        _http.sockets.add(ws)
        return ws

    async def warm(self, key: str, slept: bool = False) -> None:
        """Have a socket open for the next task, so its first step does not
        wait 0.2 to 1.7 s for one. Only the key goes out. Nothing to do while a
        step runs, or while the last task's socket may still go on. Raises
        NoSocket; the first step then tries again itself. `slept`: the computer did, so the one
        that waits may be dead without showing it."""
        name, loop = (self.url, key), asyncio.get_running_loop()
        if _asking[name] or (name in _opening and _opening[name].get_loop() is loop):
            return
        if slept and (ws := self._take(key)[0]):
            _drop(ws)
        if name in _idle and _idle[name][0].loop is loop and _idle[name][0].state is State.OPEN:
            return
        task = _opening[name] = asyncio.create_task(self._connect(key))
        try:
            await asyncio.shield(task)
        except asyncio.CancelledError:
            if _opening.get(name) is task and not task.cancel() and not task.cancelled() and not task.exception():
                _drop(task.result())
            raise
        finally:
            ours = _opening.get(name) is task  # else a step took it
            if ours:
                del _opening[name]
        if ours:
            self._take(key)  # a closed one's timer must not end this one
            self._put_back(key, task.result(), None, FRESH_S)

    async def _open(self, key: str) -> ClientConnection:
        task = _opening.pop((self.url, key), None)
        if task and task.get_loop() is asyncio.get_running_loop():
            return await task
        return await self._connect(key)

    async def _send(self, ws: ClientConnection, create: dict[str, Any]) -> None:
        # websockets has no limit of its own here, and its pings wait behind this.
        try:
            async with asyncio.timeout(self.write_timeout):
                await ws.send(json.dumps(create))
        except TimeoutError:
            raise ProviderError(
                f"{self.host} did not take the whole request in {self.write_timeout:.0f} s", status=504
            ) from None

    async def _event(self, ws: ClientConnection) -> dict[str, Any]:
        try:
            async with asyncio.timeout(self.timeout):
                event = json.loads(await ws.recv())
        except TimeoutError:
            raise ProviderError(f"{self.host} sent nothing for {self.timeout:.0f} s", status=504) from None
        except json.JSONDecodeError:
            raise ProviderError(f"{self.host} sent a reply that is not valid JSON") from None
        return event if isinstance(event, dict) else {}

    @asynccontextmanager
    async def ask(self, key: str, body: dict[str, Any], messages: list[Message]) -> AsyncIterator[AsyncIterator[dict]]:
        """Send `messages`, or only those OpenAI does not have, and give the
        reply's events. Left before the last one, the socket closes at once."""
        ws, kept = self._take(key)
        whole = False
        _asking[self.url, key] += 1
        try:
            while True:
                reused = ws is not None
                if ws is None:
                    ws = await self._open(key)
                new = kept.rest(messages) if kept else None
                create = {"type": "response.create", **body, "input": self.inputs(new or messages)}
                if new:
                    create["previous_response_id"] = kept.id
                try:
                    await self._send(ws, create)
                    first = await self._event(ws)
                    why = str((first.get("error") or {}).get("code")) if first.get("type") == "error" else ""
                except ConnectionClosed as exc:
                    if not reused:
                        raise ProviderError(f"{self.host} closed the connection", status=502) from exc
                    why = "the connection was closed"
                if not why or not reused or why not in {*LOST, "the connection was closed"}:
                    break
                log.warning("openai: %s; sending the whole conversation again", why)
                _drop(ws)
                ws = kept = None
            if first.get("type") == "error" and isinstance(first.get("status"), int):
                raise Refused(first["status"], json.dumps(first).encode())

            async def events() -> AsyncIterator[dict]:
                nonlocal whole, kept
                event, reply, parts = first, "", Apart()
                while True:
                    if event.get("type") == "response.output_text.delta":
                        parts.delta(event)
                        reply += event["delta"]
                    elif event.get("type") == "response.completed":
                        whole = True
                        name = event["response"].get("id")
                        kept = Kept(name, [*messages, Message("assistant", reply)]) if name else None
                    yield event
                    try:
                        event = await self._event(ws)
                    except ConnectionClosed as exc:
                        raise ProviderError(f"{self.host} closed the connection", status=502) from exc

            yield events()
        finally:
            _asking[self.url, key] -= 1
            if ws and whole:
                self._put_back(key, ws, kept)
            elif ws:
                _drop(ws)
