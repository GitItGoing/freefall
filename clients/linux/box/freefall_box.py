#!/usr/bin/python3
"""The Freefall box: the small window you type a task into.

It stays on top of the desktop. Write what to do and press Enter: the box goes
away while Freefall works, so it is in no picture the model gets and under no
click, and comes back with the result. It also comes back when the model asks
something, and when you touch the mouse or keyboard while it works, to add to
the task or stop it.

It runs on the system's own Python with GTK 3 (AppRun checks both) and needs
nothing else. `Flow` is what happens, with no window in it; `Programs` starts
the brain and the client; the window shows what `Flow` says.
"""

from __future__ import annotations

import json
import logging
import logging.handlers
import math
import os
import re
import secrets
import signal
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable

APP_ID = "ai.freefall.app"
BRAIN = "ws://127.0.0.1:8765/v1/session"
MAX_CHARS = 4000  # as the brain's MAX_ADD_CHARS
ESC_TWICE_S = 1.0
log = logging.getLogger("freefall_box")

# The start of a key, the variable the brain reads it from, the company, and the
# model to use unless the user's settings name one. Any other model: name it in
# ~/.config/freefall/config.toml, with its key in the environment.
VENDORS = (
    ("sk-ant-", "ANTHROPIC_API_KEY", "Anthropic", "anthropic:claude-opus-5-6"),
    ("sk-", "OPENAI_API_KEY", "OpenAI", "openai:gpt-6.2-sol"),
)
KEY_NAMES = {v[1] for v in VENDORS}


def vendor_of(key: str):
    """The row of VENDORS a pasted key belongs to, None when it is none of theirs."""
    key = key.strip()
    if key.startswith("sk-or-"):
        return None  # OpenRouter's look like OpenAI's
    if len(key) < 20 or len(key) > 500 or any(c.isspace() for c in key) or not key.isascii():
        return None
    return next((v for v in VENDORS if key.startswith(v[0])), None)


@dataclass
class View:
    """What the window shows. `shown` False: no window at all."""

    shown: bool = True
    hint: str = "Control computer"  # in the empty text field
    note: str = ""  # the line under it
    error: bool = False
    buttons: tuple[str, ...] = ()
    typing: bool = True  # the field takes text
    secret: bool = False  # the field shows dots


@dataclass
class Flow:
    """What the box does. `do` is called with what the programs must do: a tuple
    of a name and its values. `show` is called with every new View; `away` is
    called with something to do once the window is really gone."""

    do: Callable[..., None]
    show: Callable[[View], None]
    away: Callable[[Callable[[], None]], None]
    how_to_stop: str = "Esc twice stops it."
    clock: Callable[[], float] = time.monotonic
    state: str = "starting"
    recipients: list[str] | None = None
    view: View = field(default_factory=View)
    _question: int = 0
    _ended: dict | None = None
    _result: str = ""  # how the last task ended
    _failed: bool = False
    _over_at: float = -math.inf
    _told: str = ""  # who gets the screen, as the user saw it when pressing Enter

    def _view(self, **kw) -> None:
        self.view = View(**kw)
        self.show(self.view)

    # ------------------------------------------------------------ the brain
    def start(self, have_key: bool) -> None:
        if have_key:
            self.state = "starting"
            self._view(note="Starting…", typing=False)
            self.do("brain")
        else:
            self.need_key()

    def need_key(self, why: str = "") -> None:
        self.state = "key"
        note = "Paste your OpenAI or Anthropic API key, then press Enter."
        if self.recipients is not None:
            note += " Esc goes back."
        self._view(hint="API key", note=f"{why} {note}".strip(), secret=True, error=bool(why))

    def brain_failed(self, why: str) -> None:
        self.state = "broken"
        self._view(note=why, error=True, typing=False, buttons=("Try again",))

    def checked(self, recipients: list[str], missing_key: str | None) -> None:
        """The brain answered, and said who gets the screen."""
        if missing_key:
            company = next((v[2] for v in VENDORS if v[1] == missing_key), None)
            if company:
                self.need_key(f"Your model needs a key from {company}.")
            else:
                self.brain_failed(
                    f"The model in your settings needs {missing_key}. Set it for your whole desktop session, "
                    "or name another model in ~/.config/freefall/config.toml."
                )
            return
        self.recipients = recipients
        self.ready()

    # ------------------------------------------------------------ the user
    def whom(self) -> str:
        return ", ".join(self.recipients or []) or "the model on this computer"

    def terms(self) -> str:
        return (
            f"Enter starts it. It uses your mouse and keyboard without asking first, and sends your screen "
            f"to {self.whom()}. {self.how_to_stop}"
        )

    def ready(self, note: str = "", error: bool = False) -> None:
        self.state, self._result, self._failed = "ready", note, error
        self._view(note=note, error=error)

    def typed(self, text: str) -> None:
        """The text in the field changed. What Enter agrees to stands under it
        from the first letter on, in the place of the last result."""
        if self.state != "ready":
            return
        note, error, vendor = self._result, self._failed, vendor_of(text)
        if vendor:
            note, error = f"Enter makes this your {vendor[2]} key.", False
        elif text.strip():
            note, error = self.terms(), False
        if (note, error) != (self.view.note, self.view.error):
            self._view(note=note, error=error, secret=bool(vendor))

    def entered(self, text: str) -> bool:
        """Enter in the field. True: taken, so the field is emptied."""
        text = text.strip()
        vendor = vendor_of(text)
        # A key is never a task: it would go to the model.
        if self.state == "key" or (self.state == "ready" and vendor):
            if vendor is None:
                if text:
                    self.need_key("That does not look like an OpenAI or Anthropic key.")
                return False
            self.state = "starting"
            self._view(note="Starting…", typing=False)
            self.do("key", vendor[1], text)
            return True
        if len(text) > MAX_CHARS:
            self.view.note, self.view.error = f"That is too long: {len(text)} characters, and {MAX_CHARS} fit.", True
            self.show(self.view)
            return False
        if self.state == "ready" and text:
            self.state, self._ended, self._told = "working", None, self.whom()
            self._hide(lambda: self.do("run", text))
            return True
        if self.state == "paused":
            self.state = "working"
            self._hide(lambda: self.do("send", {"add": text or "Go on with the task."}))
            return True
        return False

    def pressed(self, button: str) -> None:
        if button == "Stop":
            self.do("send", {"stop": True})
        elif button in ("Yes", "No") and self.state == "question":
            self.state, number = "working", self._question
            self._hide(lambda: self.do("send", {"button": button.lower(), "id": number}))
        elif button == "Try again":
            self.start(True)
        elif button == "Change API key" and self.state in ("ready", "broken"):
            self.need_key()

    def _hide(self, then: Callable[[], None]) -> None:
        self._view(shown=False)
        self.away(then)

    def opened(self) -> None:
        """The user opens the box: from the menu, or with the shortcut."""
        if self.state == "working":
            # It may not come up over a running task: the model would see it, and
            # type into it. "paused" brings it up once the task has let go.
            self.do("send", {"pause": True})
        else:
            self.view.shown = True
            self.show(self.view)

    def closed(self) -> None:
        """Esc in the box: put it away. A question stays: the task waits for it."""
        if self.clock() - self._over_at < ESC_TWICE_S:
            return  # the second press of "Esc twice": the first one ended the task
        if self.state == "key" and self.recipients is not None:
            self.ready()
        elif self.state in ("ready", "key", "broken"):
            self.view.shown = False
            self.show(self.view)
        elif self.state == "paused":
            self.do("send", {"stop": True})

    # ------------------------------------------------------------ the client
    def event(self, e: dict) -> None:
        kind = e.get("event")
        if kind == "connected" and self.state == "working":
            self.recipients = e["recipients"]
        elif kind == "ask":
            # Enter was the yes to what stood under the field. Another company
            # there than in the brain's answer is a new question.
            if self.whom() == self._told:
                self.do("send", {"answer": "yes"})
            else:
                self.do("send", {"answer": "no"})
                self._ended = {"changed": True}
        elif kind == "paused":
            self.state = "paused"
            self._view(
                hint="Add something, or press Enter to go on",
                note="Paused, because you used the mouse or keyboard.",
                buttons=("Stop",),
            )
        elif kind == "question":
            self.state, self._question = "question", e["id"]
            self._view(note=e["text"], typing=False, buttons=("Yes", "No"))
        elif kind == "question_over" and self.state == "question" and e["id"] == self._question:
            self.state = "working"
            self._view(shown=False)
        elif kind == "ended":
            self._ended = e
        elif kind == "exit":
            self._over(e.get("error"))

    def _over(self, error: str | None) -> None:
        if self.state not in ("working", "paused", "question"):
            return  # the brain went away first, and that is what the box shows
        self._over_at = self.clock()
        ended = self._ended or {}
        words = ended.get("result") or "\n".join(ended.get("said") or [])
        if ended.get("changed"):
            self.ready("Your model changed, so nothing was sent. Press Enter again if that is right.")
        elif ended.get("stopped"):
            self.ready("Stopped.")
        elif error:
            why = ended.get("brain_error") or ""
            if "HTTP 401" in why and self.whom() in [v[2] for v in VENDORS]:
                self.need_key(f"{self.whom()} did not accept the key.")
            else:
                self.ready(words or why or error, error=True)
        else:
            # A line the brain ran without a model reports the line itself.
            self.ready("Done." if words.startswith("instant:") else words or "Done.")

    def client_died(self, code: int) -> None:
        """The client ended and never said why."""
        if self.state in ("working", "paused", "question"):
            self.ready(f"Freefall stopped unexpectedly (code {code}). {LOG_HELP}", error=True)


DATA = Path(os.environ.get("HOME") or "/nonexistent") / ".freefall"
LOG_HELP = "The reason is in ~/.freefall/box.log."


def keep_log() -> None:
    try:
        DATA.mkdir(mode=0o700, parents=True, exist_ok=True)
        old = os.umask(0o077)
        try:
            to = logging.handlers.RotatingFileHandler(
                DATA / "box.log", maxBytes=1_000_000, backupCount=1, encoding="utf-8"
            )
        finally:
            os.umask(old)
    except OSError as exc:
        print(f"note: no log file: {exc}", file=sys.stderr)
        to = logging.StreamHandler()
    to.setFormatter(logging.Formatter("%(asctime)s %(levelname)s [%(name)s] %(message)s"))
    logging.basicConfig(level=logging.INFO, handlers=[to])
    sys.excepthook = lambda *exc: log.critical("uncaught error", exc_info=exc)
    threading.excepthook = lambda a: log.critical(
        "uncaught error in a thread", exc_info=(a.exc_type, a.exc_value, a.exc_traceback)
    )


class Programs:
    """The brain, kept running between tasks, and one client per task. `later`
    runs a function on the window's thread."""

    def __init__(self, app_run: str, client: str, later: Callable[..., None], env: dict[str, str]):
        self.app_run, self.client_path, self.later = app_run, client, later
        self.env = {k: v for k, v in env.items() if not k.startswith("FREEFALL_OWNER_")}
        self.brain: subprocess.Popen | None = None
        self.client: subprocess.Popen | None = None
        self.shortcut: subprocess.Popen | None = None
        self.flow: Flow | None = None

    def have_key(self) -> bool:
        return any(self.env.get(v[1]) for v in VENDORS)

    def names_a_model(self) -> bool:
        """The user's own settings do: their model is used, and may need no key."""
        if self.env.get("FREEFALL_PROVIDER"):
            return True
        config = Path(self.env.get("HOME") or "/nonexistent") / ".config" / "freefall" / "config.toml"
        try:
            # Not tomllib: this runs on the system's Python, and Ubuntu 22.04's has none.
            top = re.split(r"(?m)^\s*\[", config.read_text(encoding="utf-8-sig"))[0]
            return re.search(r"""(?m)^\s*["']?provider["']?\s*=""", top) is not None
        except FileNotFoundError:
            return False
        except (OSError, ValueError):
            log.warning("can not read %s", config, exc_info=True)
            return True  # the brain says what is wrong with it

    def set_key(self, name: str, value: str) -> None:
        for v in VENDORS:  # the model follows the key that was pasted last
            self.env.pop(v[1], None)
        self.env[name] = value

    def _lines(self, pipe, each: Callable[[str], None]) -> threading.Thread:
        def read():
            for raw in pipe:
                each(raw.decode("utf-8", "replace").rstrip("\n"))

        t = threading.Thread(target=read, daemon=True)
        t.start()
        return t

    # ------------------------------------------------------------ the brain
    def start_brain(self) -> None:
        self.stop_brain()
        token = secrets.token_hex(32)
        self.env.update(FREEFALL_OWNER_TOKEN=token, FREEFALL_OWNER_BRAIN=BRAIN)
        model = None if self.names_a_model() else next((v[3] for v in VENDORS if self.env.get(v[1])), None)
        argv = [self.app_run, "brain", "--only-named-hosted"] + (["--app-provider", model] if model else [])
        # Its input stays open for as long as the box lives: it ends with it.
        brain = subprocess.Popen(
            argv,
            env={**self.env, "FREEFALL_EXIT_WITH_APP": "1"},
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        self.brain = brain
        last = []

        def line(text: str) -> None:
            log.info("brain: %s", text)
            if text.startswith("error:"):
                last.append(text[len("error:") :].strip())
            if text.startswith("brain listening"):
                self.later(self.check, brain)

        reader = self._lines(brain.stdout, line)

        def watch() -> None:
            code = brain.wait()
            reader.join(5)
            log.info("the brain ended with %s", code)
            self.later(self._brain_ended, brain, last[-1] if last else f"The brain stopped (code {code}). {LOG_HELP}")

        threading.Thread(target=watch, daemon=True).start()

    def _brain_ended(self, brain, why: str) -> None:
        if brain is not self.brain:
            return  # replaced, or stopped with the box
        self.brain = None
        if "in use" in why:
            why = "Another Freefall is already running, or another program uses port 8765. Close it, then try again."
        self.stop_client()
        self.flow.brain_failed(why)

    def stop_brain(self) -> None:
        brain, self.brain = self.brain, None
        end(brain)

    def check(self, brain) -> None:
        """Ask the brain who gets the screen, and whether its model has a key."""
        if brain is not self.brain:
            return
        answer: dict = {}

        def each(e: dict) -> None:
            if e.get("event") == "connected":
                answer.update(e)
            elif e.get("event") == "exit":
                if "recipients" in answer:
                    self.flow.checked(answer["recipients"], answer["missing_key"])
                else:
                    self.flow.brain_failed(e.get("error") or f"The brain does not answer. {LOG_HELP}")

        self._run([], each)

    # ------------------------------------------------------------ the client
    def _run(self, args: list[str], each: Callable[[dict], None], died=lambda code: None) -> subprocess.Popen:
        client = subprocess.Popen(
            [self.client_path, "--panel", *args],
            env={k: v for k, v in self.env.items() if k not in KEY_NAMES},  # only the brain needs them
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

        def line(text: str) -> None:
            try:
                e = json.loads(text)
            except ValueError:
                log.warning("client: not a message: %s", text)
                return
            log.info("client: %s", e.get("text") if e.get("event") == "line" else text)
            self.later(each, e)

        readers = [
            self._lines(client.stdout, line),
            self._lines(client.stderr, lambda t: log.warning("client: %s", t)),
        ]

        def watch() -> None:
            code = client.wait()
            for r in readers:
                r.join(5)
            self.later(died, code)

        threading.Thread(target=watch, daemon=True).start()
        return client

    def run(self, text: str) -> None:
        def died(code: int) -> None:
            if self.client is client:
                self.client = None
                self.flow.client_died(code)

        client = self._run(["--mode", "drive", "--text", text], self.flow.event, died)
        self.client = client

    def send(self, message: dict) -> None:
        if self.client is None:
            return
        try:
            self.client.stdin.write(json.dumps(message).encode() + b"\n")
            self.client.stdin.flush()
        except (OSError, ValueError):
            log.warning("the client did not get %s", sorted(message), exc_info=True)

    def stop_client(self) -> None:
        client, self.client = self.client, None
        if client is not None:
            client.stdin.close()  # which stops its task and lets go of held keys

    def watch_shortcut(self) -> None:
        def each(e: dict) -> None:
            if e.get("event") == "shortcut":
                self.flow.opened()

        self.shortcut = self._run(["shortcut"], each)

    def stop(self) -> None:
        client = self.client
        self.stop_client()
        if client is not None:
            try:
                client.wait(5)
            except subprocess.TimeoutExpired:
                log.error("the client did not stop in 5 s")
                end(client)
        end(self.shortcut)
        self.stop_brain()

    def do(self, what: str, *values) -> None:
        try:
            if what == "brain":
                self.start_brain()
            elif what == "key":
                self.set_key(*values)
                if not save_key(*values):
                    log.info("no password store on this desktop: the key is kept until the box is closed")
                self.start_brain()
            elif what == "run":
                self.run(*values)
            elif what == "send":
                self.send(*values)
        except OSError as exc:
            log.exception("could not do %s", what)
            self.flow.brain_failed(f"Freefall could not start: {exc.strerror or exc}. {LOG_HELP}")


def end(program: subprocess.Popen | None) -> None:
    if program is None or program.poll() is not None:
        return
    program.terminate()
    try:
        program.wait(3)
    except subprocess.TimeoutExpired:
        log.warning("%s did not end when asked", program.args[0])
        program.kill()
        program.wait()


# ------------------------------------------------- the desktop's password store
SERVICE = "org.freedesktop.secrets"
ROOT = "/org/freedesktop/secrets"
ABOUT = {"application": APP_ID}


class Store:
    """The Secret Service (GNOME Keyring, KWallet, KeePassXC) over D-Bus."""

    def __init__(self):
        from gi.repository import Gio, GLib

        self.Gio, self.GLib = Gio, GLib
        self.bus = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.session = self._call(ROOT, "Service", "OpenSession", "(sv)", ("plain", GLib.Variant("s", "")))[1]

    def _call(self, path, interface, method, kind=None, values=None):
        reply = self.bus.call_sync(
            SERVICE,
            path,
            f"org.freedesktop.Secret.{interface}",
            method,
            self.GLib.Variant(kind, values) if kind else None,
            None,
            self.Gio.DBusCallFlags.NONE,
            10_000,
            None,
        )
        return reply.unpack()

    def _prompt(self, path: str) -> bool:
        """Let the desktop ask for the store's password. False: it was refused."""
        if path == "/":
            return True
        loop, answer = self.GLib.MainLoop(), []

        def completed(*args):
            answer.append(not args[5].unpack()[0])
            loop.quit()

        sub = self.bus.signal_subscribe(
            SERVICE,
            "org.freedesktop.Secret.Prompt",
            "Completed",
            path,
            None,
            self.Gio.DBusSignalFlags.NONE,
            completed,
        )
        timer = self.GLib.timeout_add_seconds(120, loop.quit)
        try:
            self._call(path, "Prompt", "Prompt", "(s)", ("",))
            loop.run()
        finally:
            self.bus.signal_unsubscribe(sub)
            if answer:
                self.GLib.source_remove(timer)
        return bool(answer and answer[0])

    def _unlock(self, paths: list[str]) -> bool:
        return self._prompt(self._call(ROOT, "Service", "Unlock", "(ao)", (paths,))[1])

    def save(self, name: str, value: str) -> bool:
        collection = f"{ROOT}/aliases/default"
        if self._call(ROOT, "Service", "ReadAlias", "(s)", ("default",))[0] == "/" or not self._unlock([collection]):
            return False
        V = self.GLib.Variant
        props = {
            "org.freedesktop.Secret.Item.Label": V("s", "Freefall API key"),
            "org.freedesktop.Secret.Item.Attributes": V("a{ss}", {**ABOUT}),
        }
        # One item: a new key takes the old one's place. Its variable goes with it.
        secret = (self.session, b"", f"{name}={value}".encode(), "text/plain")
        _, prompt = self._call(collection, "Collection", "CreateItem", "(a{sv}(oayays)b)", (props, secret, True))
        return self._prompt(prompt)

    def load(self) -> tuple[str, str] | None:
        unlocked, locked = self._call(ROOT, "Service", "SearchItems", "(a{ss})", (ABOUT,))
        if not unlocked and locked and self._unlock(locked[:1]):
            unlocked = locked
        if not unlocked:
            return None
        secret = self._call(unlocked[0], "Item", "GetSecret", "(o)", (self.session,))[0]
        name, _, value = bytes(secret[2]).decode().partition("=")
        return (name, value) if value and name in {v[1] for v in VENDORS} else None


def save_key(name: str, value: str) -> bool:
    try:
        return Store().save(name, value)
    except Exception:  # GLib's own error type; the message names no secret
        log.warning("the password store did not take the key", exc_info=True)
        return False


def load_key() -> tuple[str, str] | None:
    try:
        return Store().load()
    except Exception:
        log.info("no key from a password store", exc_info=True)
        return None


# ------------------------------------------------------------------- the window
CSS = b"""
window.freefall { background: transparent; }
.card { background: #26282c; border: 1px solid #4b4e54; border-radius: 24px; margin: 14px;
        box-shadow: 0 4px 12px rgba(0,0,0,.45); padding: 3px 8px; }
.card entry { background: transparent; border: none; box-shadow: none; outline: none; color: #f3f3f4;
              caret-color: #f3f3f4; font-size: 15px; font-weight: 600; min-height: 38px;
              padding: 0 40px 0 12px; }
.card .hint { color: #b4b7bd; font-size: 15px; font-weight: 600; margin-left: 15px; }
.card .note { color: #a8abb2; font-size: 12px; margin: 0 14px 10px 14px; }
.card .note.error { color: #ff9a8f; }
.card .note.question { color: #f3f3f4; font-size: 14px; }
.card button { background: #3a3d43; color: #f3f3f4; border: none; box-shadow: none; text-shadow: none;
               border-radius: 14px; padding: 4px 16px; margin: 0 0 8px 8px; font-size: 12px; font-weight: 600; }
.card button.more { background: transparent; color: #b4b7bd; margin: 0 2px 0 0; padding: 2px 10px; font-size: 16px; }
.card button:hover, .card button:focus { background: #50545c; }
"""
WIDTH = 440
GONE_MS = 120  # a desktop may fade a window out


def window(programs_of: Callable[..., Programs], on_wayland: bool) -> int:
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("Gdk", "3.0")
    from gi.repository import Gdk, GLib, Gtk, Pango

    def later(f, *args):
        def once():
            f(*args)
            return False

        GLib.idle_add(once)

    class Box(Gtk.ApplicationWindow):
        def __init__(self, app, entered, typed, pressed, closed):
            super().__init__(application=app, title="Freefall", decorated=False, resizable=False)
            self.set_keep_above(True)
            self.set_skip_taskbar_hint(True)
            self.set_skip_pager_hint(True)
            self.stick()
            self.set_type_hint(Gdk.WindowTypeHint.UTILITY)
            visual = self.get_screen().get_rgba_visual()
            if visual is not None:
                self.set_visual(visual)
            self.set_app_paintable(True)
            self.get_style_context().add_class("freefall")
            style = Gtk.CssProvider()
            style.load_from_data(CSS)
            Gtk.StyleContext.add_provider_for_screen(self.get_screen(), style, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
            card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
            card.get_style_context().add_class("card")
            card.set_size_request(WIDTH, -1)
            self.field = Gtk.Entry()
            # GTK 3 takes its own hint away as soon as the field has the keyboard.
            self.hint = Gtk.Label(xalign=0, halign=Gtk.Align.START)
            self.hint.get_style_context().add_class("hint")
            line = Gtk.Overlay()
            line.add(self.field)
            line.add_overlay(self.hint)
            line.set_overlay_pass_through(self.hint, True)
            self.menu = Gtk.Menu()
            for name in ("Change API key", "Quit Freefall"):
                item = Gtk.MenuItem(label=name)
                item.connect("activate", lambda _i, name=name: app.quit() if name[0] == "Q" else self.press(name))
                self.menu.append(item)
            self.menu.show_all()
            more = Gtk.Button(label="⋯", halign=Gtk.Align.END, valign=Gtk.Align.CENTER, can_focus=False)
            more.get_style_context().add_class("more")
            more.get_accessible().set_name("Menu")
            south, north = Gdk.Gravity.SOUTH_EAST, Gdk.Gravity.NORTH_EAST
            more.connect("clicked", lambda b: self.menu.popup_at_widget(b, south, north, None))
            line.add_overlay(more)
            self.line = line
            self.note = Gtk.Label(xalign=0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR, selectable=True)
            self.note.set_can_focus(False)
            self.note.set_max_width_chars(1)
            self.note.set_valign(Gtk.Align.START)
            self.note.get_style_context().add_class("note")
            # EXTERNAL: the wheel scrolls a long answer, and no bar takes up room.
            self.scroll = Gtk.ScrolledWindow(
                hscrollbar_policy=Gtk.PolicyType.NEVER, vscrollbar_policy=Gtk.PolicyType.EXTERNAL
            )
            self.scroll.add(self.note)
            self.buttons = Gtk.Box(halign=Gtk.Align.END)
            for w in (line, self.scroll, self.buttons):
                card.pack_start(w, False, False, 0)
            self.add(card)
            card.show_all()
            self.placed = False
            self.press = pressed
            self.field.connect("changed", lambda f: (self.hint.set_visible(not f.get_text()), typed(f.get_text())))
            self.field.connect("activate", lambda f: entered(f.get_text()) and f.set_text(""))
            self.connect("key-press-event", lambda w, e: e.keyval == Gdk.KEY_Escape and (closed() or True))
            self.connect("button-press-event", self.drag)
            self.connect("delete-event", lambda *a: closed() or True)

        def drag(self, _w, e):
            if e.button == 1:
                self.begin_move_drag(e.button, int(e.x_root), int(e.y_root), e.time)

        def show_view(self, v: View) -> None:
            if not v.shown:
                self.hide()
                return
            self.hint.set_text(v.hint)
            self.field.get_accessible().set_name(v.hint)
            self.field.set_visibility(not v.secret)
            self.line.set_visible(v.typing)
            self.note.set_text(v.note)
            self.scroll.set_visible(bool(v.note))
            look = self.note.get_style_context()
            for name, on in (("error", v.error), ("question", not v.typing and not v.error and bool(v.buttons))):
                (look.add_class if on else look.remove_class)(name)
            self.scroll.set_margin_top(0 if v.typing else 12)
            tall = self.note.get_preferred_height_for_width(WIDTH - 48)[1]
            self.scroll.set_size_request(-1, min(tall, 260))
            for b in self.buttons.get_children():
                b.destroy()
            for name in v.buttons:
                b = Gtk.Button(label=name)
                b.connect("clicked", lambda _b, name=name: self.press(name))
                self.buttons.pack_start(b, False, False, 0)
            self.buttons.show_all()
            self.buttons.set_visible(bool(v.buttons))
            self.show()
            if not self.placed:
                self.placed = True
                display = self.get_display()
                seat = display.get_default_seat()
                _, x, y = seat.get_pointer().get_position()
                area = display.get_monitor_at_point(x, y).get_workarea()
                self.move(area.x + (area.width - self.get_size()[0]) // 2, area.y + 4)
            self.present_with_time(Gtk.get_current_event_time())
            if v.typing:
                self.field.grab_focus_without_selecting()

    class App(Gtk.Application):
        def __init__(self):
            super().__init__(application_id=APP_ID)
            self.box = None

        def do_activate(self):  # also when Freefall is opened a second time
            if self.box is not None:
                self.flow.opened()
                return
            self.programs = programs_of(later)
            self.flow = self.programs.flow = Flow(
                do=self.programs.do,
                show=lambda v: self.box.show_view(v),
                how_to_stop="To stop it, open Freefall again." if on_wayland else "Esc twice stops it.",
                away=lambda then: GLib.timeout_add(GONE_MS, lambda: then() and False),
            )
            self.box = Box(self, self.flow.entered, self.flow.typed, self.flow.pressed, self.flow.closed)
            if not self.programs.have_key() and (key := load_key()):
                self.programs.set_key(*key)
            self.flow.start(self.programs.have_key() or self.programs.names_a_model())
            self.programs.watch_shortcut()

        def do_shutdown(self):
            if self.box is not None:
                self.programs.stop()
            Gtk.Application.do_shutdown(self)

    GLib.set_prgname(APP_ID)
    app = App()
    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, s, lambda: app.quit() or True)
    return app.run(None)


def menu_entry(program: str) -> str:
    """Freefall in the desktop's menu (the Desktop Entry spec's quoting)."""
    if not program.startswith("/"):
        raise ValueError("only the AppImage can do this: run it as Freefall.AppImage menu")
    if any(c in program for c in "=%") or not program.isprintable():
        raise ValueError(f"a menu entry cannot hold the path {program!r}")
    quoted = "".join("\\" + c if c in '"`$\\' else c for c in program).replace("\\", "\\\\")
    return (
        "[Desktop Entry]\nType=Application\nName=Freefall\nComment=Type a task and Freefall does it on this computer\n"
        f'Exec="{quoted}" box\nTerminal=false\nCategories=Utility;\nStartupNotify=false\n{MENU_MARK}\n'
    )


MENU_MARK = "X-Freefall-Installed-By=install.sh"  # the installer and this replace each other's entry, no one else's


def add_to_menu(env) -> int:
    data = env.get("XDG_DATA_HOME") or ""
    home = Path(data if data.startswith("/") else Path(env.get("HOME") or "/") / ".local" / "share")
    path = home / "applications" / f"{APP_ID}.desktop"
    try:
        if path.is_symlink() or (path.exists() and MENU_MARK not in path.read_text(encoding="utf-8").splitlines()):
            raise ValueError(f"{path} is not Freefall's own, so it stays as it is")
        text = menu_entry(env.get("APPIMAGE") or "")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    except (OSError, ValueError) as exc:
        log.exception("no menu entry")
        print(f"error: Freefall is not in your apps menu: {exc}", file=sys.stderr)
        return 1
    print(f"Freefall is in your apps menu now ({path}).")
    return 0


def main(argv: list[str]) -> int:
    keep_log()
    env = dict(os.environ)
    if argv == ["--menu"]:
        return add_to_menu(env)
    app_run, client = argv
    if env.get("DISPLAY"):
        # On Wayland through Xwayland: there a window may stay on top and choose
        # its place. Only for this window, not for what it starts.
        os.environ["GDK_BACKEND"] = "x11"
    on_wayland = bool(env.get("WAYLAND_DISPLAY")) or env.get("XDG_SESSION_TYPE") == "wayland"
    return window(lambda later: Programs(app_run, client, later, env), on_wayland)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
