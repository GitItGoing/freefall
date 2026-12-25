"""Read an answer from the terminal without the keys typed before it.

Keys that reached the terminal before a prompt opened (the agent typing
while the terminal was in front, or the user typing ahead) wait in the
terminal's input buffer. Read as they are, a waiting `y` and Return would
answer the next question without the user ever seeing it. Every
terminal prompt reads through `ask_line` or `ask_yes_no`, which discard them
first.
"""

from __future__ import annotations

import os
import sys
import time
from collections.abc import Callable

# A held key repeats; never spin forever draining the Windows console.
_MAX_DRAIN = 65536
_POLL_S = 0.1
YES_NO = {"y": True, "yes": True, "n": False, "no": False}


def discard_typeahead(stream=None) -> None:
    """Discard the keys waiting in the terminal input buffer of `stream`
    (stdin by default). Does nothing when it is not a terminal: piped input
    is read as before. Raises when the flush fails, so the caller can refuse
    instead of reading keys that may have been typed before the prompt."""
    stream = sys.stdin if stream is None else stream
    if stream is None or not stream.isatty():
        return
    if sys.platform == "win32":
        import msvcrt

        for _ in range(_MAX_DRAIN):
            if not msvcrt.kbhit():
                return
            msvcrt.getwch()
        raise OSError("console input kept arriving while discarding it")
    import termios

    termios.tcflush(stream.fileno(), termios.TCIFLUSH)


def ask_line(prompt: str) -> str:
    """`input(prompt)` that never reads keys typed before the prompt opened.
    A failed flush raises, never returns an answer."""
    discard_typeahead()
    return input(prompt)


def _read_line(until: float, stopping: Callable[[], bool]) -> str | None:
    """One line typed on the terminal, or None at time `until` (monotonic) or
    when `stopping()`. Polls, so no thread is left waiting in input()."""
    if sys.platform == "win32":
        import msvcrt

        typed = ""
        while time.monotonic() < until and not stopping():
            if not msvcrt.kbhit():
                time.sleep(_POLL_S)
                continue
            ch = msvcrt.getwche()
            if ch in "\r\n":
                return typed
            typed = typed[:-1] if ch == "\b" else typed + ch
        return None
    import select

    fd = sys.stdin.fileno()
    while time.monotonic() < until and not stopping():
        if select.select([fd], [], [], _POLL_S)[0]:
            typed = os.read(fd, 4096)
            if not typed:
                raise EOFError("the terminal is closed")
            return typed.decode("utf-8", "replace")
    return None


def ask_yes_no(question: str, timeout_s: float, stopping: Callable[[], bool]) -> bool | None:
    """Show `question` word for word and read Yes or No. None: no answer in
    time, or `stopping()`. Raises when the terminal cannot be read."""
    out = sys.stderr if sys.stderr is not None and sys.stderr.isatty() else sys.stdout
    out = getattr(out, "_inner", out)  # typed_text.ScrubbedStream would change the question
    until = time.monotonic() + timeout_s
    discard_typeahead()
    out.write(f"\n{question}\n")
    while True:
        out.write("Yes or No [y/n]: ")
        out.flush()
        line = _read_line(until, stopping)
        if line is None:
            out.write("\n")
            return None
        if (answer := YES_NO.get(line.strip().lower())) is not None:
            return answer
