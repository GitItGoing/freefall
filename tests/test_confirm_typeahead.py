"""Issue #328: a terminal confirmation never reads keys that were waiting
before it opened. A `y` and Return typed into the terminal earlier (the agent
typing while the terminal was in front, or the user typing ahead) must not
approve the next prompt. Keys typed after the prompt opens still answer it,

Pseudo-terminals stand in for the user's terminal; no real app is touched."""

from __future__ import annotations

import io
import os
import select
import sys
import threading
import time
import types
from unittest.mock import AsyncMock

import pytest

from freefall import cli
from freefall.safety import terminal

posix_only = pytest.mark.skipif(sys.platform == "win32", reason="pseudo-terminals are POSIX")


@pytest.fixture
def tty(monkeypatch):
    """stdin and stdout on the slave side of a pty; yields the master fd,
    the keyboard side the test types on. Returns a function the test calls
    to switch stdin and stdout over: pytest's own capture sets sys.stdout
    again when the test body starts, so a fixture cannot do it."""
    master, slave = os.openpty()
    stdin = os.fdopen(slave, "r")
    stdout = os.fdopen(os.dup(slave), "w")

    def attach() -> int:
        monkeypatch.setattr(sys, "stdin", stdin)
        monkeypatch.setattr(sys, "stdout", stdout)
        return master

    yield attach
    monkeypatch.undo()
    stdin.close()
    stdout.close()
    os.close(master)


def answer_when_prompted(master: int, marker: bytes, reply: bytes) -> threading.Thread:
    """Type `reply` on the terminal once `marker` (the prompt) is on screen,
    so it lands after the prompt opened."""

    def run() -> None:
        seen = b""
        deadline = time.monotonic() + 10
        try:
            while marker not in seen and time.monotonic() < deadline:
                ready, _, _ = select.select([master], [], [], 0.1)
                if ready:
                    seen += os.read(master, 1024)
            if marker in seen:
                os.write(master, reply)
        except (OSError, ValueError):
            return  # the test ended and closed the terminal

    t = threading.Thread(target=run, daemon=True)
    t.start()
    return t


class FakeConsole:
    def __init__(self, keys: str | None):
        self.keys = list(keys) if keys is not None else None
        self.read = 0

    def kbhit(self) -> bool:
        return self.keys is None or bool(self.keys)  # None: keys never stop

    def getwch(self) -> str:
        self.read += 1
        return "y" if self.keys is None else self.keys.pop(0)


class FakeTty(io.StringIO):
    def isatty(self) -> bool:
        return True


def test_windows_console_drains_waiting_keys(monkeypatch):
    console = FakeConsole("y\r")
    monkeypatch.setattr(sys, "platform", "win32")
    monkeypatch.setitem(sys.modules, "msvcrt", types.SimpleNamespace(kbhit=console.kbhit, getwch=console.getwch))
    terminal.discard_typeahead(FakeTty())
    assert console.keys == [] and console.read == 2


@posix_only
def test_the_live_prompt_ignores_live_typed_before_it(tty, monkeypatch):
    start = AsyncMock(return_value=0)
    monkeypatch.setattr(cli, "_run_async", start)
    master = tty()
    os.write(master, b"live\n")
    reader = answer_when_prompted(master, b"to continue: ", b"\n")
    assert cli.main(["run", "--provider", "ollama:test", "--live", "--text", "hi"]) == 2
    reader.join(5)
    start.assert_not_awaited()


@posix_only
def test_the_live_prompt_still_takes_live_typed_after_it(tty, monkeypatch):
    start = AsyncMock(return_value=0)
    monkeypatch.setattr(cli, "_run_async", start)
    reader = answer_when_prompted(tty(), b"to continue: ", b"live\n")
    assert cli.main(["run", "--provider", "ollama:test", "--live", "--text", "hi"]) == 0
    reader.join(5)
    start.assert_awaited_once()
