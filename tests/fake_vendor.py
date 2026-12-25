"""OpenAI's Responses API (HTTP and WebSocket) and Anthropic's Messages API
with message threads, on one local port, as their documentation says they
behave: what a vendor holds between steps, when it loses it, and its errors.

    python tests/fake_vendor.py PORT LOG LINES.json [LOW HIGH]    # for timing runs, one JSON line per request
"""

import asyncio
import itertools
import json
import logging
import random
import sys
import time

from websockets.extensions.permessage_deflate import ServerPerMessageDeflateFactory
from websockets.frames import Opcode
from websockets.server import ServerProtocol

quiet = logging.getLogger("fake_vendor")
quiet.setLevel(logging.WARNING)

BETA = "message-threads-2026-08-12"
SSE = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"


class Vendor:
    """Answers request n with `lines[n]`. `trouble[n]` is what goes wrong with
    it: "lose" (the conversation is gone), "close" (before the reply), "half"
    (hangs up after the lines), "hang" (silent after them), or (status, error)."""

    def __init__(self, lines, trouble=None, upgrades=True, think=lambda: 0):
        self.lines, self.trouble, self.upgrades, self.think = lines, trouble or {}, upgrades, think
        self.asked = []  # one dict per request
        self.opened = 0
        self.answered = 0
        self.refused_upgrades = 0
        self.gone = asyncio.Event()  # a client left in the middle of a reply
        self.ids = itertools.count(1)
        self.threads = {}  # Anthropic: reply id -> the request it answered, with the reply; None once continued
        self.open = 0
        self.after = lambda n: None  # called when n replies are out

    async def serve(self, port=0):
        self.listener = await asyncio.start_server(self.handle, "0.0.0.0" if port else "127.0.0.1", port, limit=1 << 26)
        self.url = "http://127.0.0.1:%d" % self.listener.sockets[0].getsockname()[1]
        return self

    async def handle(self, reader, writer):
        self.opened += 1
        self.open += 1
        try:
            while head := await reader.readuntil(b"\r\n\r\n"):
                fields = dict(h.lower().split(b": ", 1) for h in head.split(b"\r\n")[1:] if h)
                if fields.get(b"upgrade") == b"websocket":
                    if not self.upgrades:
                        self.refused_upgrades += 1
                        writer.write(b"HTTP/1.1 426 Upgrade Required\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        return
                    return await self.socket(head, reader, writer)
                began = time.time()
                raw = await reader.readexactly(int(fields[b"content-length"]))
                body = json.loads(raw)
                note = {"how": "http", "bytes": len(raw), "start": began, "got": time.time(), "body": body}
                whole = self.anthropic if head.startswith(b"POST /messages") else self.openai
                if not await self.reply(note, whole, body, fields, {}, _Http(reader, writer)):
                    return
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            self.open -= 1
            writer.close()

    async def socket(self, head, reader, writer):
        ws = ServerProtocol(extensions=[ServerPerMessageDeflateFactory()], logger=quiet)
        out = _Socket(ws, reader, writer)
        ws.receive_data(head)
        ws.send_response(ws.accept(ws.events_received()[0]))
        out.flush()
        has = {}  # this connection's memory: the id of the newest reply -> the input up to it
        size, began = 0, None
        while data := await reader.read(1 << 16):
            began = began or time.time()
            size += len(data)
            ws.receive_data(data)
            frames = ws.events_received()
            for frame in frames:
                if frame.opcode is Opcode.TEXT:
                    body = json.loads(frame.data)
                    note = {"how": "socket", "bytes": size, "start": began, "got": time.time(), "body": body}
                    assert body.pop("type") == "response.create" and "stream" not in body
                    if not await self.reply(note, self.openai, body, {}, has, out):
                        return
            if frames:
                size, began = 0, None
            out.flush()

    async def reply(self, note, whole, body, fields, has, out):
        """False: the connection is closed now."""
        n = len(self.asked)
        self.asked.append(note)
        trouble = self.trouble.get(n)
        if trouble == "lose":
            has.clear()
            self.threads.clear()
        if trouble == "close":
            return False
        note["whole"], error = whole(body, fields, has)
        if isinstance(trouble, tuple):
            error = trouble
        if error:
            out.error(*error)
            return True
        await asyncio.sleep(self.think())
        text = self.lines[min(self.answered, len(self.lines) - 1)]
        self.answered += 1
        name = f"id_{next(self.ids)}"
        if "input" in body:
            start, end = {"type": "response.created", "response": {"id": name}}, "response.completed"
            delta = {"type": "response.output_text.delta", "delta": text}
        else:
            start, end = {"type": "message_start", "message": {"id": name, "usage": {}}}, "message_stop"
            delta = {"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}}
        note["said"] = time.time()
        out.event(start)
        out.event(delta)
        await out.drain()
        if trouble == "half":
            return False
        if trouble == "hang":
            await out.left()
            self.gone.set()
            return False
        if "input" in body:
            has.clear()  # only the latest reply is sure to be there
            has[name] = [*note["whole"]["input"], {"role": "assistant", "content": text}]
        elif "thread" in body:
            said = {"role": "assistant", "content": [{"type": "text", "text": text}]}
            self.threads[name] = {**note["whole"], "messages": [*note["whole"]["messages"], said]}
        out.event({"type": end, "response": {"id": name, "usage": {}}}, last=True)
        await out.drain()
        self.after(self.answered)
        return True

    def openai(self, body, fields, has):
        """The request with everything the model reads, or the error."""
        assert body["store"] is False
        before = body.get("previous_response_id")
        body = {k: v for k, v in body.items() if k not in ("previous_response_id", "stream")}
        if before is None:
            return body, None
        if before not in has:
            why = f"Previous response with id '{before}' not found."
            return None, (400, {"code": "previous_response_not_found", "message": why, "param": "previous_response_id"})
        return {**body, "input": has[before] + body["input"]}, None

    def anthropic(self, body, fields, has):
        thread = body.get("thread")
        plain = {k: v for k, v in body.items() if k != "thread"}
        if not thread:
            return plain, None

        def no(status, code):
            return None, (status, {"type": "invalid_request_error", "message": code, "details": {"error_code": code}})

        if fields.get(b"anthropic-beta") != BETA.encode():
            return None, (400, {"type": "invalid_request_error", "message": "thread: Extra inputs are not permitted"})
        if thread["type"] == "create":
            return plain, None
        if "system" in body:
            return None, (400, {"type": "invalid_request_error", "message": "system is not allowed on a continue"})
        before = thread["previous_message_id"]
        if before not in self.threads:
            return no(404, "thread_not_found")
        kept = self.threads[before]
        if kept is None:
            return no(400, "thread_already_continued")
        if any(kept.get(k) != body.get(k) for k in ("model", "output_config", "thinking", "cache_control")):
            return no(400, "thread_fingerprint_mismatch")
        self.threads[before] = None
        return {**kept, **plain, "messages": kept["messages"] + body["messages"]}, None


class _Http:
    def __init__(self, reader, writer):
        self.reader, self.writer, self.began = reader, writer, False

    def event(self, data, last=False):
        if not self.began:
            self.began = True
            self.writer.write(SSE)
        data = f"data: {json.dumps(data)}\n\n".encode()
        self.writer.write(b"%x\r\n%s\r\n" % (len(data), data) + (b"0\r\n\r\n" if last else b""))

    def error(self, status, error):
        data = json.dumps({"type": "error", "error": error}).encode()
        head = "HTTP/1.1 %d Error\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n"
        self.writer.write((head % (status, len(data))).encode() + data)

    async def drain(self):
        await self.writer.drain()

    async def left(self):
        try:
            while await self.reader.read(1 << 16):
                pass
        except ConnectionError:
            pass


class _Socket(_Http):
    def __init__(self, ws, reader, writer):
        super().__init__(reader, writer)
        self.ws = ws

    def flush(self):
        for data in self.ws.data_to_send():
            self.writer.write(data)

    def event(self, data, last=False):
        self.ws.send_text(json.dumps(data).encode())
        self.flush()

    def error(self, status, error):
        self.event({"type": "error", "status": status, "error": error})


async def main(port, log, lines, low="0.05", high="0.1"):
    with open(lines, encoding="utf-8") as f, open(log, "w", buffering=1, encoding="utf-8") as out:
        vendor = Vendor(json.load(f), think=lambda: random.uniform(float(low), float(high)))
        vendor.after = lambda n: out.write(
            json.dumps({k: v for k, v in vendor.asked[-1].items() if k not in ("body", "whole")}) + "\n"
        )
        await vendor.serve(int(port))
        await asyncio.Event().wait()


if __name__ == "__main__":
    asyncio.run(main(*sys.argv[1:]))
