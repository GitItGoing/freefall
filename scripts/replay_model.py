"""Record one real run's model answers, then play them back without the model.

    .venv/bin/python scripts/replay_model.py record openai .scratch/run.jsonl
    .venv/bin/python scripts/replay_model.py replay .scratch/run.jsonl
    .venv/bin/python scripts/replay_model.py replay .scratch/run.jsonl --fast --save .scratch/new.json --compare .scratch/old.json

Start it, start Freefall with the FREEFALL_..._BASE_URL it prints, give the
task, and press Ctrl+C here when the run is over: the report comes then.

`record` passes every request on to the model's real address and every piece of
the answer back as it comes. `replay` answers step N with the recorded bytes at
the recorded moments, so the time from start to end is true. --fast leaves out
the model's thinking time. Freefall itself can wait longer per step then, so
compare --fast only with --fast. The answers are raw bytes, so any provider
that speaks HTTP works.

Start a replay from the same screen as the recording. The picture in each
request is compared with a small grey copy of the recorded one, and the replay
stops at the first step where the screen clearly differs. A small difference,
such as one line of text, is not noticed (with --fast not even an open menu or
another page of much the same look): look at the result in the app too.

While recording, the screen still goes to the model's real address, also when
Freefall says that all stays on this computer because it only sees 127.0.0.1.

With send_only_new, Anthropic's message threads are recorded and played back
like the rest. OpenAI's WebSocket is not: this tool refuses it, Freefall says so
and sends whole conversations over HTTP, so the upload is not what it would be.

Leave ask_early off, for the recording and for the replay: it asks some steps
twice, and which ones depends on the screen. The tool says so when it is on, and
a replay stops.

A recording is PRIVATE: it holds everything the model typed and small pictures
of the screen. Never commit it (.scratch/ is ignored by git). It never holds
request headers, keys or cookies, and only you can read the file.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import logging
import math
import os
import re
import select
import signal
import socket
import socketserver
import statistics
import sys
import threading
import time
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

import httpx
from PIL import Image

from freefall.capture.gate import THUMB, diff_score, thumbnail
from freefall.config import DEFAULT_BASE_URLS, _is_loopback, check_base_url
from freefall.providers._http import timeout_for
from freefall.providers.cloud_auth import SETUP
from freefall.redact import redact

FORMAT = 1
LOG = Path(__file__).resolve().parents[1] / ".scratch" / "replay_model.log"
log = logging.getLogger("replay_model")
# What Freefall reads of an answer's headers (Retry-After: how long it waits).
KEPT = ("content-type", "retry-after")
# About one connection, not the request. Accept-Encoding: the answer is saved as plain text.
HOP = {"host", "connection", "keep-alive", "content-length", "transfer-encoding", "te", "trailer", "upgrade"}
HOP |= {"accept-encoding", "proxy-authorization", "proxy-connection", "expect"}
SECRET = ("authorization", "x-api-key", "x-goog-api-key", "api-key", "cookie")
# The screen clearly differs above this (diff_score, 0 to 255). Measured with a
# small editor on a 1280x800 desktop: the same run again up to 0.01, a line of
# text 0.2, an open menu 1.0, the window 15 pixels off 7. Without thinking time
# some pictures are taken before the app has drawn (up to 1.4), so --fast
# notices only bigger differences.
DIFFERS, DIFFERS_FAST = 0.5, 2.0
DAY = 86400.0
# How an answer ended.
WHOLE, LEFT, CUT = "whole", "Freefall left", "cut off"
EARLY = (
    "ask_early is on: Freefall drops some requests and sends the step again, so an answer can go to the wrong step. "
    "Start Freefall with FREEFALL_ASK_EARLY=0"
)


class BadFile(Exception):
    """A recording or report that cannot be used. The text says why."""


def picture(body: dict, full: tuple[int, int] | None) -> tuple[tuple[int, int], Image.Image] | None:
    """Size and grey thumbnail of the whole screen in the newest message. None:
    no picture, or only pieces of the screen (smaller than the `full` one)."""
    turns = next((body[k] for k in ("messages", "input", "contents") if body.get(k)), None)
    goes_on = "previous_response_id" in body or (body.get("thread") or {}).get("type") == "continue"
    if (
        isinstance(turns, list)
        and not goes_on
        and not any(isinstance(t, dict) and t.get("role") in ("assistant", "model") for t in turns)
    ):
        full = None  # a new conversation starts with the whole screen, of any size
    found = None
    for text in _strings(turns[-1]) if isinstance(turns, list) else ():
        data = text.rpartition("base64,")[2]
        if not data.startswith(("/9j/", "iVBOR")):  # JPEG, PNG
            continue
        try:
            with Image.open(io.BytesIO(base64.b64decode(data))) as im:
                if full is None or (im.width >= full[0] and im.height >= full[1]):
                    full, found = im.size, (im.size, thumbnail(im))
        except (ValueError, OSError) as exc:
            log.warning("a picture in a request cannot be read, not compared: %s", exc)
    return found


def _strings(value: object):
    if isinstance(value, str):
        yield value
    elif isinstance(value, (dict, list)):
        for item in value.values() if isinstance(value, dict) else value:
            yield from _strings(item)


def parsed(body: bytes) -> dict:
    try:
        data = json.loads(body)
    except ValueError:  # speech is sent as a form
        return {}
    return data if isinstance(data, dict) else {}


def secrets_of(h: BaseHTTPRequestHandler) -> list[str]:
    """Every key, cookie or query value of a request that is long enough to be one."""
    values = [h.headers.get(name) or "" for name in SECRET] + [h.path.partition("?")[2]]
    return [part for v in values for part in re.split(r"[\s;,&=]+", v) if len(part) >= 8]


def hide(pieces: list, secrets: list[str]) -> list:
    """The pieces with any key the server repeated starred out, same length."""
    pieces = list(pieces)  # one more can still come
    data = b"".join(p for _, p in pieces)
    for s in secrets + [s.replace("/", "\\/") for s in secrets]:  # some servers write \/ in JSON
        data = data.replace(s.encode("latin-1"), b"*" * len(s))
    out, at = [], 0
    for t, p in pieces:
        out.append((t, data[at : at + len(p)]))
        at += len(p)
    return out


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    disable_nagle_algorithm = True  # a piece is never held back

    def log_message(self, format, *args):  # noqa: A002
        pass  # the request line can hold a key

    def log_error(self, format, *args):  # noqa: A002
        self.server.problem("a request could not be read: " + redact(format % args))

    def do_POST(self):
        if self.headers.get("Upgrade"):
            self.close_connection = True
            self.refuse(501, "no WebSockets here")
            return
        length = self.headers.get("Content-Length") or ("0" if self.command == "GET" else "")
        if not length.isdecimal() or not self.path.startswith("/"):
            self.close_connection = True
            self.refuse(400, "a request needs a path and a Content-Length")
            return
        self.connection.settimeout(60)  # a client that stops in the middle: log_error says so
        body = self.rfile.read(int(length))
        self.connection.settimeout(None)
        if len(body) < int(length):
            self.close_connection = True
            self.server.problem("the client left in the middle of sending a request")
            return
        self.got = time.monotonic()
        try:
            self.server.answer(self, body)
        except ConnectionError:  # normal: Freefall stops reading at the end of the text
            self.close_connection = True

    do_GET = do_POST

    def do_HEAD(self):
        """Freefall gets a spare connection ready: ask_early is on (providers/_http.py)."""
        self.server.early()
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def begin(self, status: int, headers: dict[str, str]) -> None:
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

    def piece(self, data: bytes) -> None:
        """One piece of the answer; the empty one ends it."""
        self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))

    def watch(self, step: dict) -> None:
        """The step ends when Freefall leaves, not at the model's next piece."""
        try:
            while "end" not in step:
                self.wait(time.monotonic() + 0.05)
        except (OSError, ValueError):  # ValueError: the connection is closed on our side already
            if step["how"] == CUT:
                step["how"] = LEFT
            step.setdefault("end", time.monotonic() - self.server.t0)

    def wait(self, until: float) -> None:
        """Sleep until then, or raise as soon as the client has left."""
        while (left := until - time.monotonic()) > 0:
            if not select.select([self.connection], [], [], left)[0]:
                return
            if not self.connection.recv(1, socket.MSG_PEEK):
                raise ConnectionResetError
            time.sleep(min(left, 0.05))

    def refuse(self, status: int, why: str) -> bytes:
        data = json.dumps({"error": {"message": why}}).encode()
        self.begin(status, {"content-type": "application/json"})
        self.piece(data)
        self.piece(b"")
        return data


class Model(ThreadingHTTPServer):
    """What record and replay share: the port, the steps seen and the problems."""

    daemon_threads = True
    allow_reuse_address = os.name != "nt"  # on Windows it would share a port in use

    def __init__(self, port: int):
        super().__init__(("127.0.0.1", port), Handler)
        self.lock = threading.Lock()
        self.t0 = time.monotonic()
        self.steps: list[dict] = []  # start and end in seconds since t0
        self.full: tuple[int, int] | None = None  # the size of the first picture
        self.problems = 0
        self.open: list[dict] = []  # steps still being answered
        self.told_early = False

    def server_bind(self):
        """Without HTTPServer's look-up of this computer's name, which nothing
        here needs and which can take half a minute."""
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

    def problem(self, text: str) -> None:
        self.problems += 1
        log.error(text)

    def early(self) -> None:
        with self.lock:
            told, self.told_early = self.told_early, True
        if not told:
            self.problem(EARLY)

    def last_answer(self) -> None:
        """The last answer ends as the run does: give it a second."""
        until = time.monotonic() + 1
        while self.open and time.monotonic() < until:
            time.sleep(0.01)

    def handle_error(self, request, client_address):
        if not isinstance(sys.exception(), ConnectionError):  # a client that hangs up is normal
            self.problem(redact(traceback.format_exc()))

    def seen(self, body: dict) -> tuple[tuple[int, int], Image.Image] | None:
        with self.lock:
            shot = picture(body, self.full)
            if shot:
                self.full = shot[0]
        return shot


class Recorder(Model):
    def __init__(self, port: int, to: str, vendor: str, path: Path):
        super().__init__(port)
        try:
            self.file = os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w", encoding="utf-8")
        except OSError:
            self.server_close()
            raise
        self.to = to
        self.http = httpx.Client(timeout=timeout_for(to), trust_env=not _is_loopback(urlsplit(to).hostname))
        self.write({"freefall_recording": FORMAT, "vendor": vendor})

    def write(self, line: dict) -> None:
        self.file.write(json.dumps(line) + "\n")
        self.file.flush()

    def answer(self, h: Handler, body: bytes) -> None:
        data = parsed(body)
        secrets = secrets_of(h)
        step = {"method": h.command, "path": h.path.partition("?")[0], "start": h.got - self.t0, "pieces": []}
        step |= {"model": str(data.get("model", "")), "secrets": secrets, "how": CUT}
        step |= {"status": 502, "headers": {"content-type": "application/json"}, "head": 0.0}
        with self.lock:
            if h.command == "POST":
                self.steps.append(step)
            step["step"] = len(self.steps) if h.command == "POST" else 0
            self.open.append(step)

        def took() -> float:
            return time.monotonic() - h.got

        headers = [(k, v) for k, v in h.headers.items() if k.lower() not in HOP] + [("accept-encoding", "identity")]
        began = False
        threading.Thread(target=h.watch, args=(step,), daemon=True).start()
        try:
            with self.http.stream(h.command, self.to + h.path, headers=headers, content=body) as r:
                step["head"], step["status"] = took(), r.status_code
                step["headers"] = {k: r.headers[k] for k in KEPT if k in r.headers}
                if (packed := r.headers.get("content-encoding", "identity")) != "identity":
                    # A key repeated in it could not be found.
                    raise httpx.DecodingError(f"it is packed ({packed}), though asked not to be")
                began = True
                h.begin(r.status_code, step["headers"])
                for data_piece in r.iter_raw():
                    step["pieces"].append((took(), data_piece))
                    h.piece(data_piece)
            step["how"] = WHOLE
            h.piece(b"")
        except httpx.HTTPError as exc:
            why = f"{type(exc).__name__}: {redact(str(exc), secrets)}"
            self.problem(f"step {step['step']}: no whole answer from the model's address: {why}")
            if began:
                h.close_connection = True  # no last piece: Freefall sees the answer break off, as without us
            else:
                step["head"], step["how"] = took(), WHOLE
                step["status"] = 504 if isinstance(exc, httpx.TimeoutException) else 502
                step["pieces"].append((took(), h.refuse(step["status"], f"the model's address gave no answer: {why}")))
        except ConnectionError:
            if step["how"] != WHOLE:
                step["how"] = LEFT
            raise
        finally:
            step.setdefault("end", time.monotonic() - self.t0)
            self.keep(step, self.seen(data))

    def keep(self, step: dict, shot=None) -> None:
        """Save a step once, with what there is of its answer."""
        with self.lock:
            if step not in self.open:
                return
            self.open.remove(step)
            line = {k: v for k, v in step.items() if k != "secrets"}
            line["pieces"] = [[t, base64.b64encode(p).decode()] for t, p in hide(step["pieces"], step["secrets"])]
            if shot:
                line |= {"size": shot[0], "thumb": base64.b64encode(shot[1].tobytes()).decode()}
            self.write(line)

    def finish(self) -> None:
        self.last_answer()
        for step in list(self.open):
            if "end" not in step:
                step["end"] = time.monotonic() - self.t0
                self.problem(f"step {step['step']} was still being answered: saved as far as it came")
            self.keep(step)
        self.file.close()


class Replayer(Model):
    def __init__(self, port: int, steps: list[dict], fast: bool, go_on: bool):
        super().__init__(port)
        self.recorded, self.fast, self.go_on = steps, fast, go_on
        self.limit = DIFFERS_FAST if fast else DIFFERS
        self.compared = 0
        self.furthest = 0.0
        self.differs: list[int] = []
        self.extra = 0
        self.stopped = ""

    def early(self) -> None:
        super().early()
        self.stopped = self.stopped or f"replay: {EARLY}; stopped"

    def take(self, method: str, path: str, model: str) -> dict | None:
        """The next recorded answer to this kind of request: the planner and
        another job can ask at the same time, in another order than before."""
        with self.lock:
            same = [s for s in self.recorded if (s["method"], s["path"], s["model"]) == (method, path, model)]
            if method == "GET":  # the list of models: not a step
                return same[-1] if same else None
            step = next((s for s in same if not s.get("used")), None)
            if step:
                step["used"] = True
            return step

    def answer(self, h: Handler, body: bytes) -> None:
        data = parsed(body)
        path, model = h.path.partition("?")[0], str(data.get("model", ""))
        if self.stopped:
            h.refuse(409, self.stopped)
            return
        step = self.take(h.command, path, model)
        if h.command == "GET":
            if step is None:
                h.refuse(404, f"the recording has no answer for GET {path}")
                return
        elif step is None:
            self.extra += 1
            kind = f"{model} at {path}" if model else path
            n = sum(s["method"] == "POST" for s in self.recorded)
            why = f"replay: no recorded answer is left for {kind} (the recording has {n} steps)"
            self.problem(why)
            h.refuse(409, why)
            return
        else:
            self.compare(step, self.seen(data))
            if self.stopped:
                h.refuse(409, self.stopped)
                return
        played = {"step": step["step"], "start": h.got - self.t0}
        with self.lock:
            self.open.append(played)
            if step["step"]:
                self.steps.append(played)
        pace = 0 if self.fast else 1
        try:
            h.wait(h.got + pace * step["head"])
            h.begin(step["status"], step["headers"])
            for t, piece in step["pieces"]:
                h.wait(h.got + pace * t)
                h.piece(piece)
            if step["how"] == CUT:
                h.close_connection = True
            else:
                h.piece(b"")
        finally:
            played["end"] = time.monotonic() - self.t0
            self.open.remove(played)

    def compare(self, step: dict, shot) -> None:
        if not (shot and step.get("thumb")):
            return
        size, thumb = shot
        score = diff_score(step["thumb"], thumb)
        self.compared += 1
        self.furthest = max(self.furthest, score)
        if size == step["size"] and score < self.limit:
            return
        self.differs.append(step["step"])
        why = (
            f"by {score:.1f} (limit {self.limit:g})" if size == step["size"] else f"in size: {step['size']}, now {size}"
        )
        why = f"replay: at step {step['step']} the screen differs from the recorded one {why}"
        if not self.go_on:
            self.stopped = why + "; stopped"
        self.problem(why if self.go_on else self.stopped)

    def finish(self) -> None:
        self.last_answer()
        for step in list(self.open):
            step.setdefault("end", time.monotonic() - self.t0)
            self.problem(f"step {step['step']} was still being answered")


def load(path: Path) -> tuple[str, str, list[dict]]:
    """The vendor, a short name for the content and the steps of a recording."""
    try:
        raw = path.read_bytes()
    except OSError as exc:
        raise BadFile(f"cannot read {path}: {exc.strerror}") from None
    if not raw.strip():
        raise BadFile(f"{path} is empty")
    steps = []
    vendor = ""
    for n, text in enumerate(raw.splitlines(), 1):
        try:
            line = json.loads(text)
            if n == 1:
                if line["freefall_recording"] != FORMAT:
                    raise ValueError("another format")
                vendor = str(line["vendor"])
                continue
            steps.append(_step(line))
        except (ValueError, KeyError, TypeError, AttributeError) as exc:
            what = "is not a recording" if n == 1 else f"is damaged at line {n}"
            raise BadFile(f"{path} {what} ({type(exc).__name__}: {str(exc)[:80]})") from None
    steps.sort(key=lambda s: s["step"])
    numbers = [s["step"] for s in steps if s["method"] == "POST"]
    if not numbers:
        raise BadFile(f"{path} has no steps")
    if numbers != list(range(1, len(numbers) + 1)):
        raise BadFile(f"{path} is damaged: steps are missing or there twice")
    return vendor, hashlib.sha256(raw).hexdigest()[:12], steps


def _step(line: dict) -> dict:
    line["pieces"] = [(t, base64.b64decode(p, validate=True)) for t, p in line["pieces"]]
    times = [line["head"], *(t for t, _ in line["pieces"])]
    if times != sorted(times) or not all(math.isfinite(t) and 0 <= t < DAY for t in times):
        raise ValueError("times out of order")
    if type(line["step"]) is not int or type(line["status"]) is not int or not 200 <= line["status"] <= 599:
        raise ValueError("a bad number")
    if line["how"] not in (WHOLE, LEFT, CUT) or not all(isinstance(line[k], str) for k in ("method", "path", "model")):
        raise ValueError("a bad field")
    if not set(line["headers"]) <= set(KEPT) or not all(v.isprintable() for v in line["headers"].values()):
        raise ValueError("a bad header")
    if "thumb" in line:
        line["size"] = tuple(line["size"])
        line["thumb"] = Image.frombytes("L", THUMB, base64.b64decode(line["thumb"], validate=True))
    return line


def measure(steps: list[dict]) -> dict:
    """Total time, and Freefall's own: from the end of an answer to the next
    request. One sent while another is still being answered is no step of its own."""
    steps = sorted(steps, key=lambda s: s["start"])
    own, end = [], 0.0
    for i, s in enumerate(steps):
        if i and s["start"] > end:
            own.append(s["start"] - end)
        end = max(end, s["end"])
    total = end - steps[0]["start"] if steps else None
    return {
        "steps": len(steps),
        "total_s": total,
        "model_s": total - sum(own) if steps else None,
        "own_median_ms": statistics.median(own) * 1000 if own else None,
        "own_p90_ms": sorted(own)[min(len(own) - 1, int(len(own) * 0.9))] * 1000 if own else None,
        "own_ms": [round(1000 * v, 1) for v in own],
    }


ROWS = (("total time", "total_s", "s"), ("model's share", "model_s", "s"))
ROWS += (("Freefall's own per step, median", "own_median_ms", "ms"),)
ROWS += (("Freefall's own per step, slowest 1 in 10 from", "own_p90_ms", "ms"),)


def show(r: dict, old: dict | None) -> str:
    out = [f"{r['mode']}: {r['steps']} steps" + (f" of {r['recorded']} recorded" if "recorded" in r else "")]
    if "compared" in r:
        first = f"the screen first differs at step {r['differs_at']}" if r["differs_at"] else "none clearly differs"
        first += f" (furthest {r['furthest']:.1f}, limit {r['limit']:g})"
        out.append(
            f"{r['compared']} of {r['pictures']} recorded screens compared: {first if r['compared'] else 'nothing to say'}"
        )
    if old:
        for key, what in (("mode", "timing"), ("recording", "recording"), ("steps", "number of steps")):
            if old.get(key) != r.get(key):
                out.append(f"not the same {what} as the earlier report, so the difference says little")
    for name, key, unit in ROWS:
        now = r[key]
        text = "not measured" if now is None else f"{now:.{2 if unit == 's' else 0}f} {unit}"
        if old and now is not None and old[key] is not None:
            digits = 2 if unit == "s" else 0
            text += f" (earlier {old[key]:.{digits}f} {unit}, {now - old[key]:+.{digits}f})"
        out.append(f"{name}: {text}")
    return "\n".join(out)


def load_report(path: Path) -> dict:
    try:
        old = json.loads(path.read_bytes())
        for _, key, _ in ROWS:
            if old[key] is not None and not math.isfinite(old[key]):
                raise ValueError(key)
    except (OSError, ValueError, KeyError, TypeError) as exc:
        raise BadFile(f"{path} is not a report of this tool ({type(exc).__name__})") from None
    return old


def parse(argv: list[str] | None) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="do", required=True)
    private = "PRIVATE, never commit it: it holds what the model typed"
    rec = sub.add_parser("record", help="pass requests on to the model and save its answers", description=private)
    rec.add_argument(
        "vendor", choices=sorted([*DEFAULT_BASE_URLS, *SETUP]), help="the part of the provider before the colon"
    )
    rec.add_argument("file", type=Path, help=f"the new recording ({private})")
    rec.add_argument("--to", help="the model's address, when it is not the vendor's usual one")
    rep = sub.add_parser("replay", help="answer with a recording instead of the model", description=private)
    rep.add_argument("file", type=Path, help="the recording")
    rep.add_argument("--fast", action="store_true", help="no thinking time: only Freefall's own time is left")
    rep.add_argument("--go-on", action="store_true", help="go on when the screen differs from the recorded one")
    for s in (rec, rep):
        s.add_argument("--port", type=int, default=18090, help="on this computer only (18090)")
        s.add_argument("--save", type=Path, help="save the report here (times only, nothing private)")
        s.add_argument("--compare", type=Path, metavar="OLD", help="show the difference to a saved report")
    return p.parse_args(argv)


def serve(args: argparse.Namespace) -> Model:
    if args.do == "record":
        args.vendor_name, args.id = args.vendor, None
        to = (args.to or DEFAULT_BASE_URLS.get(args.vendor, "")).rstrip("/")
        if not to:  # your own cloud account: its address depends on the region
            raise BadFile(f"{args.vendor} needs --to, its address in your region")
        check_base_url(args.vendor, to)
        if _is_loopback(urlsplit(to).hostname) and urlsplit(to).port == args.port:
            raise BadFile("--to is this tool's own address")
        return Recorder(args.port, to, args.vendor, args.file)
    args.vendor_name, args.id, steps = load(args.file)
    return Replayer(args.port, steps, args.fast, args.go_on)


def main(argv: list[str] | None = None) -> int:
    """0: the run went as recorded. 1: it did not, or something failed. 2: could not start."""
    args = parse(argv)
    LOG.parent.mkdir(exist_ok=True)
    logging.basicConfig(
        level=logging.WARNING,
        format="%(asctime)s %(filename)s: %(message)s",
        handlers=[logging.StreamHandler(), logging.FileHandler(LOG, encoding="utf-8")],
    )
    try:
        old = load_report(args.compare) if args.compare else None
        if args.save and args.save.exists():
            raise BadFile(f"{args.save} is there already")
        if args.save and not args.save.parent.is_dir():
            raise BadFile(f"there is no folder {args.save.parent}")
        server = serve(args)
    except (BadFile, ValueError, OSError, OverflowError) as exc:
        log.error("cannot start on port %s: %s", args.port, redact(str(exc)))
        return 2

    def stop(*_):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    env = f"FREEFALL_{re.sub('[^A-Z]', '_', args.vendor_name.upper())}_BASE_URL"
    try:
        print(f"{env}=http://127.0.0.1:{server.server_port}\nCtrl+C ends it and shows the report", flush=True)
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    server.server_close()
    server.finish()
    r = {"mode": args.do, **measure(server.steps)}
    ok = not server.problems and bool(server.steps)
    if isinstance(server, Replayer):
        r["mode"] = "replay, no thinking time" if args.fast else "replay, recorded timing"
        r["recorded"] = sum(s["method"] == "POST" for s in server.recorded)
        r |= {"recording": args.id, "compared": server.compared, "furthest": server.furthest, "extra": server.extra}
        r["pictures"] = sum("thumb" in s for s in server.recorded)
        r["limit"] = server.limit
        r["differs_at"] = min(server.differs) if server.differs else None
        ok = ok and r["steps"] == r["recorded"]
    print(show(r, old))
    if args.save:
        args.save.write_text(json.dumps(r) + "\n", encoding="utf-8")
    print("ok" if ok else "NOT as recorded" if args.do == "replay" else "NOT whole, see the messages above")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
