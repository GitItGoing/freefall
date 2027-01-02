"""The planner loop.

Per turn: take the newest frame, build context, stream the model, parse each
complete line and push it onto a dispatch queue while the model keeps
writing. A single dispatcher task runs them in order. `pu(question)` puts a
yes/no question to the user and the lines after it wait for the answer. After
the stream ends, wait for the screen to react, then start the next turn with the
newest frame, held modifiers and confirmed commands.
"""

from __future__ import annotations

import asyncio
import math
import re
import sys
import time
import traceback
from contextlib import nullcontext
from dataclasses import dataclass, field, replace
from typing import AsyncIterator, Awaitable, Callable, Iterable, Protocol, TextIO

from ..console import pad, truncate
from ..act.events import HeldState, OSEvent
from ..act.executor import ExecResult, type_refusal
from ..act.focus import FrontApp, bring_to_front
from ..act.mapping import Mapping
from ..capture.ring import PostedAt, age
from ..clock import ActionTiming, SessionClock
from .. import draw
from ..commands import (
    GUIDE_VERBS,
    MAX_LABEL_CHARS,
    MUTATING,
    NORM1000,
    POINTER,
    Command,
    LineParser,
    Rejected,
    coordinate_space,
    element_name,
    parse_line,
    quote,
)
from ..decide import base as dq
from ..decide.base import Decider
from ..providers.base import (
    Message,
    Provider,
    ProviderError,
    blip_delay,
    next_step,
    picture_tokens,
    refused_request,
    spare_connection,
    unreadable_reply,
)
from ..elements import ElementTable
from ..redact import error_text
from ..safety.acting import acting
from ..safety.killswitch import KillSwitch
from ..tasks import TaskStore
from ..telemetry import Telemetry
from ..typed_text import scrub as scrub_typed
from ..types import Frame
from ..platforms import resolve_platform
from .conversation import (
    MAX_PICTURES,
    MAX_PIECES,
    OF_THE_PICTURE,
    Conversation,
    as_sent,
    describe,
    describe_whole,
    same_view,
    text_tokens,
)
from .prompt import context_parts, system_prompt
from .stream_guard import StreamGuard

DEICTIC = re.compile(r"\b(this|that|these|those|here|there|it)\b", re.I)
# How long a run or batch that ends on an error, a cancel or a closed
# connection waits for the move back and release that let go of the mouse.
LET_GO_TIMEOUT_S = 3.0
# How long after a takeover the run waits for the user to stop typing before
# the next turn plans on a screen they are changing.
TAKEOVER_IDLE_S = 1.5
# How often a turn waiting for the model looks at the kill switch.
KILL_POLL_S = 0.1
# The longest one question to the decision model may take.
DECIDE_TIMEOUT_S = 8.0
# What the model is told after the client rejected one of its own lines: the
# line did not run, and it was not the user who stopped it.
REJECTED_FEEDBACK = "Your last line was rejected and did not run; re-check the screen before acting."
# While a question of the model (`pu`) is open, the user's mouse and keyboard
# are the answer, not a takeover. The Return (or keypad Enter) that closed it
# in the terminal can reach the monitor's callback a little late: for
# ANSWER_GRACE_S after the question closed only those keys are still the
# answer; anything else is a takeover.
ANSWER_GRACE_S = 0.1
RETURN_KEYCODES = frozenset({0x0D}) if sys.platform == "win32" else frozenset({36, 76})
# The sink saw a stop after its last await before posting the line: the
# line was never sent (server/dispatch.py WireSink.execute).
STOPPED_BEFORE_SEND = "stopped_before_send"
# The line went to the app and no answer came back. It may have run: "failed"
# would invite the model to repeat a click that already happened.
NO_ACKNOWLEDGEMENT = "sent_without_acknowledgement"
# What a question of the model (`pu`) can come back with. Only YES runs the
# lines after it.
YES, NO, NO_ANSWER, NOBODY = "yes", "no", "no answer", "nobody"
# The user may have to fetch a code first, and the run loses nothing meanwhile:
# what the vendor no longer has of the conversation is sent again.
ANSWER_TIMEOUT_S = 60 * 60
ANSWERS = {
    YES: "the user said yes",
    NO: "the user said no",
    NO_ANSWER: f"nobody answered within {ANSWER_TIMEOUT_S // 60} minutes, so it counts as no",
    NOBODY: "nobody could be asked, so it counts as no",
}
# Told after an app opened in Background mode (the client said `open: app`).
BACKGROUND_OPENED = (
    "{line} ran. In Background mode the app opens but stays behind the window in front, so the screenshot "
    "may still show another app in front: that is expected. Keys and typing now go to it. Do not open it "
    "again to bring it forward; carry on with the task, or write done if opening it was the task."
)
STILL_CHANGING = "The screen was still changing when this screenshot was taken."
NOTHING_CHANGED = "No visible screen change after"
# The first time the model wants to end a task (BrainConfig.check_done): one
# more look by the same model, with a new screenshot and the whole task.
CHECK_DONE = (
    "You wrote done: {text}. The user has not been told yet. First prove it. For each part of the task write one line "
    "n PART: what you saw on the screen that shows it. Write n PART: MISSING when you did not see it, only read it "
    "where you had to look, saw it for something else than what you name in the result, or could not confirm it.\n"
    "The task: {task}\n"
    "When the task asks for several, or does not say how many, one is not enough while more can be found: that is "
    "MISSING too: look at ones you have not looked at yet, not again at those you have. With something MISSING do not "
    "write done: go on with the task in this reply, on another page, photo, search or site. With nothing MISSING end "
    "with done and the full result."
)
CHECK_MISSING = (
    "You wrote done next to MISSING, so the task goes on. Get what is missing somewhere you have not looked yet. Only "
    "when no way is left, reply with only say: what you found, and what is missing."
)
CHECK_AGAIN = (
    "\nA part was MISSING at an earlier check. If it still is, what you did since did not help, and going back to the "
    "same place will not. Write n TRIED: each one you looked at and what was wrong with it. Then leave it and open one "
    "you have not opened yet: another entry of the list, another site, or another search. When you tried several and "
    "none has the full proof, the closest thing you saw yourself counts for those that fit best: write n PART: what you "
    "saw, and what it does not show. Put that in the result too, next to each one."
)
CHECK_SAY = (
    "You wrote only a message: {text}. The user has not been told yet, and it would end the task: {task}\n"
    "If there is anything you can still do yourself, do it now. If you need an answer that is not yes or no, or "
    "nothing you can do is left, reply with only say and the question or what blocks you."
)


def with_added(task: str, text: str) -> str:
    """The task with what the user added while it runs."""
    return f"{task}\nAdded later: {text}"


# How long a dropped early request may take to close before the next one goes out.
EARLY_CLOSE_S = 0.01


# The newest ones of a task the model can read: what it noted is all it keeps
# of earlier conversations.
MAX_NOTES = 1000


def answer_limit(cmd: Command) -> float | None:
    """How long the screen may show no answer to a line, in seconds, before the
    model looks anyway (a client with `frames.settle`). None: the line changes
    nothing itself, so one picture after it will do. With a picture every 40 ms
    that makes about 0.4 s for a click and 0.12 s for a key."""
    if cmd.verb not in MUTATING:
        return None
    submits = "return" in cmd.args.get("keys", []) or "\n" in cmd.args.get("text", "")
    return 0.35 if submits or cmd.verb in ("click", "double", "drag", "open", "el_press") else 0.07


@dataclass
class BrainConfig:
    max_turns: int = 6  # 0: no limit
    max_seconds: float = 120.0
    max_tokens: int = 600
    frames_per_turn: int = 1
    # "pieces": a full screenshot, then only what changed (conversation.py).
    # "full": a full screenshot on every step.
    pictures: str = "pieces"
    context_tokens: int = 64_000  # the conversation stays under this (conversation.py)
    app_response_timeout_s: float = 1.5
    dry_run: bool = True
    show_events: bool = True
    # How the planner writes X Y: "auto" (the provider's convention), "pixels"
    # or "norm1000" (a 0-1000 grid, converted to the frame's pixels).
    coordinate_space: str = "auto"
    # The user's spoken language (ISO 639-1, "" = not set): a hint in the
    # planner prompt. Command words stay English whatever it is.
    language: str = ""
    # Guide mode: the teaching prompt, and every line outside GUIDE_VERBS is
    # refused here before the client sees it. A turn that
    # does not ask to inspect ends the run: the user acts next.
    guide: bool = False
    # The client's OS from session.create: macos, windows or linux. The
    # planner prompt names ctrl shortcuts instead of cmd off macOS.
    platform: str | None = None  # None: the brain's own OS (platforms.py)
    # The client draws every shape, the answer card and ink (capability
    # `draw`). Off: only point and the four v1 ink lines go out; other draw
    # lines are refused here with feedback.
    draw: bool = True
    # The model sees its own drawings in the screenshots (the client lets
    # the drawing layer into capture). The prompt says which marks are its own.
    draw_visible: bool = False
    # The Freefall app client runs the lines: it can `open "Name"` (prompt.py).
    app_client: bool = False
    # The client sends frames quickly after every line that ran, unchanged ones
    # too (capability `frames.settle`): _settle_soon.
    frames_settle: bool = False
    # With frames_settle: send the next request at the first picture that shows
    # a change (or none for a while) and go on watching; the reply counts only
    # if that picture stays the one to ask about (_ask_early). A dropped
    # request can still be billed.
    ask_early: bool = False
    # Ask the model to check the whole task before its done, or a reply with
    # only a message, ends the run (_check_first). Not in Dry-run or Guide.
    check_done: bool = False
    # Background mode: input goes to one app's pid, so global shortcuts
    # (Spotlight, Start, the app switcher) never reach the system. They are
    # refused here with feedback, and the rest of that turn is skipped: its
    # typing would land in the target app instead.
    background: bool = False
    # The longest a run waits while the client holds screen frames (it
    # cannot hide a password field, or Accessibility is off) before it stops
    # and names the cause.
    frames_held_max_s: float = 30.0
    # Drive in Private mode (one shared app): keys go to that app's pid, so
    # system shortcuts and screenshot chords would do nothing or, posted to
    # the system, reach another app or copy the whole screen. Refused here
    # like Background's, with the rest of that turn.
    private_drive: bool = False


# macOS chords loginwindow handles even when posted to one app's process
# (verified: control+cmd+q sent to a single pid locks the screen): lock,
# log out, Force Quit, sleep, restart and shut down. They work in Background,
# so only Private Drive, which stays inside one app, does not send them.
SESSION_COMBOS_MACOS = [
    {"control", "cmd", "q"},
    {"cmd", "shift", "q"},
    {"cmd", "option", "shift", "q"},
    {"cmd", "option", "escape"},
    {"cmd", "option", "shift", "escape"},
]

# Also handled by the system on macOS: the Dock, VoiceOver and the keyboard
# focus keys (menu bar, Dock, status menus).
SYSTEM_COMBOS_MACOS = [
    {"cmd", "option", "d"},
    {"cmd", "f5"},
    {"cmd", "option", "f5"},
    {"control", "f2"},
    {"control", "f3"},
    {"control", "f8"},
]

# Shortcuts the system handles, not the app in front, per platform. Key names
# are the parsed ones: win and super are `cmd`, alt is `option`, ctrl is
# `control`. control+space is left out on purpose: in an editor it is the
# app's own completion shortcut. An entry matches any chord that contains it
# (ctrl+shift+esc, alt+shift+esc), except the entries in EXACT_COMBOS.
GLOBAL_COMBOS = {
    "macos": [
        {"cmd", "space"},
        {"cmd", "option", "space"},
        {"cmd", "tab"},
        {"cmd", "shift", "tab"},
        *SYSTEM_COMBOS_MACOS,
    ],
    "windows": [
        {"cmd"},
        {"cmd", "s"},
        {"cmd", "r"},
        {"cmd", "tab"},
        {"control", "escape"},
        {"option", "tab"},
        {"option", "shift", "tab"},
        # Search, Explorer, desktop, minimize, the power menu, Settings, lock,
        # clipboard history, the taskbar apps, and cycling windows.
        *({"cmd", k} for k in ("q", "e", "d", "m", "x", "i", "l", "v", *"123456789")),
        {"option", "escape"},
    ],
    "linux": [
        {"cmd"},
        {"cmd", "space"},
        {"cmd", "tab"},
        {"cmd", "l"},
        {"cmd", "d"},
        {"option", "tab"},
        {"option", "shift", "tab"},
        {"option", "escape"},
        {"option", "f2"},
    ],
}

# GLOBAL_COMBOS entries that match only the chord itself: bare win or super
# (win+up is the app's), and cmd+space on macOS (cmd+shift+space is often the
# app's own).
EXACT_COMBOS = {
    "macos": [{"cmd", "space"}, {"cmd", "option", "space"}],
    "windows": [{"cmd"}],
    "linux": [{"cmd"}],
}


# More chords Private Drive does not send, because they reach past the shared
# app: session chords, and screenshots of the whole screen. Matched like
# GLOBAL_COMBOS, so cmd+control+shift+3 (copy to the clipboard) is cmd+shift+3 too.
PRIVATE_COMBOS = {
    "macos": [*SESSION_COMBOS_MACOS, *({"cmd", "shift", k} for k in ("3", "4", "5"))],
    "windows": [{"cmd", "shift", "s"}, {"cmd", "g"}, {"cmd", "option", "r"}],
    "linux": [],
}


def unside(key: str) -> str:
    """rightcmd -> cmd (a right-hand modifier counts as the modifier)."""
    return key.removeprefix("right") if key.startswith("right") and key != "right" else key


def _typed_key(ch: str) -> str:
    """The key a typed character goes down as, for chords under held keys."""
    keys = {"\n": "return", "\r": "return", " ": "space", "\t": "tab", "\x1b": "escape"}
    return keys.get(ch, ch.lower())


def chord_keys(keys: Iterable[str]) -> set[str]:
    """The keys of a chord as compared: right-hand modifiers as left, fn and
    globe dropped (only control, cmd, option, shift and the main key count)."""
    return {unside(k) for k in keys} - {"fn", "globe"}


def shortcut_chords(cmd: Command, held: Iterable[str] = ()) -> list[set[str]]:
    """The chords `cmd` puts down with the keys already held (by earlier
    `hold` lines, or reported down by the client): hold cmd, hold shift, then press 3 is cmd+shift+3. Text typed
    while cmd, control or option is held is one chord per character."""
    down = {unside(k) for k in held} - {"mouse"}
    if cmd.verb == "press":
        return [chord_keys([*cmd.args["keys"], *down])]
    if cmd.verb == "hold" and cmd.args.get("key") != "mouse":
        return [chord_keys([str(cmd.args["key"]), *down])]
    if cmd.verb in ("type", "el_type") and down & {"cmd", "control", "option"}:
        return [chord_keys([*down, _typed_key(ch)]) for ch in cmd.args["text"]]
    return []


def _matches(keys: set[str], combos: list[set[str]], exact: list[set[str]] = ()) -> bool:
    return any(keys == c if c in exact else c <= keys for c in combos)


def private_drive_shortcut(cmd: Command, platform: str | None = None, held: Iterable[str] = ()) -> bool:
    """True for a line Private Drive refuses: a system-wide shortcut, or a
    screenshot chord, sent in one `press` or built with held keys."""
    if global_shortcut(cmd, platform, held):
        return True
    combos = PRIVATE_COMBOS[resolve_platform(platform)]
    return any(_matches(keys, combos) for keys in shortcut_chords(cmd, held))


def global_shortcut(cmd: Command, platform: str | None = None, held: Iterable[str] = ()) -> bool:
    """True for a line that puts down a system-wide shortcut on this platform,
    such as cmd+space on macOS or win or alt+tab on Windows, alone or with
    keys held by earlier lines."""
    os_name = resolve_platform(platform)
    combos, exact = GLOBAL_COMBOS[os_name], EXACT_COMBOS[os_name]
    return any(_matches(keys, combos, exact) for keys in shortcut_chords(cmd, held))


@dataclass
class RunResult:
    status: str  # done | asked | max_turns | timeout | stopped | error
    summary: str = ""
    turns: int = 0
    commands: int = 0
    timings: list[ActionTiming] = field(default_factory=list)
    error: str | None = None
    # status "error": the provider's name ("openai:gpt-6-luna") when the model
    # call itself failed (bad key, rate limit, network, a reply that could not
    # be read); "" for any other failure.
    failed_model: str = ""
    said: str = ""  # the say lines of the reply that ended the run; without a result, what it had so far


class Printer:
    def __init__(self, clock: SessionClock, out: TextIO | None = None):
        self.clock = clock
        self.out = out or sys.stdout

    # The app keeps this output as brain.log: typed values print as their
    # length and kind only (typed_text.scrub).
    def __call__(self, msg: str) -> None:
        self.out.write(f"[{self.clock.now():7.3f}] {scrub_typed(msg)}\n")
        self.out.flush()

    def raw(self, msg: str) -> None:
        self.out.write(scrub_typed(msg) + "\n")
        self.out.flush()


def _mono_to_session(clock: SessionClock, mono: float | None) -> float | None:
    return None if mono is None else clock.from_mono(mono)


@dataclass
class Request:
    """What one turn asks the model (Brain._request), made without a change to
    the brain: Brain._send makes the changes, once this is what goes out."""

    turn: int
    frame: Frame
    table: ElementTable | None
    goes_on: bool  # earlier messages go before it
    talk: Conversation | None  # a copy that knows this request's pictures and parts
    pieces: list[Frame] | None  # what changed; None: a full picture
    shown: list[Frame]  # the screen
    images: list[Frame]  # and the zooms after it
    feedback: list[str]
    parts: dict[str, str]  # what the newest message says, by name
    messages: list[Message]
    logged: str  # what the run log may have of it
    t: float  # when it was made


class Early:
    """A request that went out before its picture was known to be the one to
    ask about (cfg.ask_early). Its reply waits here, unread, until Brain._turn
    keeps the request; Brain._drop_early forgets both."""

    def __init__(self, request: Request, stream: AsyncIterator[str], clock: SessionClock):
        self.request = request
        self.first_t: float | None = None  # when the reply began
        self.error: Exception | None = None  # what ended it, or came up as it was closed
        self.unread: Callable[[Exception], None] = lambda exc: None  # told an error that nobody read from reply()
        self._clock = clock
        self._reply: asyncio.Queue[str | None] = asyncio.Queue()
        self.task = asyncio.create_task(self._read(stream))

    async def _read(self, stream: AsyncIterator[str]) -> None:
        spare_connection.set(True)  # in this task: a request that is dropped takes its connection with it
        try:
            async for chunk in stream:
                if self.first_t is None and chunk.strip():
                    self.first_t = self._clock.now()
                self._reply.put_nowait(chunk)
        except Exception as exc:
            self.error = exc
        finally:
            self._reply.put_nowait(None)

    async def reply(self) -> AsyncIterator[str]:
        """What the provider's stream would have given, its error too."""
        raised = False
        try:
            while (chunk := await self._reply.get()) is not None:
                yield chunk
            await self.close()  # before the error is raised: a stop that came in this wait would replace it
            if self.error is not None:
                raised = True
                raise self.error
        finally:
            try:
                if not raised:
                    await self.close()
            finally:
                if self.error is not None and not raised:
                    self.unread(self.error)  # the user stopped the run just as it failed

    async def close(self) -> None:
        """Stop the request. A provider ends one at once; one that does not is
        left to end by itself, the next request does not wait for it."""
        self.task.cancel()
        await asyncio.wait({self.task}, timeout=EARLY_CLOSE_S)


class FrameSource(Protocol):
    def latest(self, n: int = 1) -> list[Frame]: ...
    def newest(self) -> Frame | None: ...
    def find(self, seq: int) -> Frame | None: ...
    async def wait_first(self, timeout: float = 5) -> Frame | None: ...
    async def wait_change_after(self, t: float, timeout: float, client_t: float | None = None) -> Frame | None: ...
    async def wait_settled(
        self, last: PostedAt, awaited: PostedAt | None, limit: float, timeout: float, typed: int = 0
    ) -> Frame | None: ...
    async def wait_for(self, predicate, timeout: float, poll: float | None = None) -> Frame | None: ...


class CommandSink(Protocol):
    held: HeldState
    killswitch: KillSwitch

    async def execute(self, cmd: Command, frame: Frame | None) -> ExecResult: ...
    def release_all(self) -> list[OSEvent]: ...


class Brain:
    # A mutating line, or a line a `point` returns, that fails stops the run
    # (public #296): the lines after it were planned on it having run, and a
    # failed `open` would leave queued typing aimed at the previous app. The
    # server's brain stops or recovers on each line in its own _dispatch.
    stops_on_failed_line = True

    def __init__(
        self,
        *,
        provider: Provider,
        decider: Decider | None,
        ring: FrameSource,
        executor: CommandSink,
        clock: SessionClock,
        telemetry: Telemetry | None = None,
        tasks: TaskStore | None = None,
        killswitch: KillSwitch | None = None,
        config: BrainConfig | None = None,
        printer: Printer | Callable[[str], None] | None = None,
        cursor: Callable[[], tuple[float, float]] | None = None,
        ax_chain: Callable[[float, float], list] | None = None,
        user_idle: Callable[[], float] | None = None,
        pointer=None,
        elements=None,
        app_notes=None,
        ask_user: Callable[[str], Awaitable[str]] | None = None,
        front_app: FrontApp | None = None,
        frames_held: Callable[[], tuple[str, float] | None] | None = None,
        frame_ready: Callable[[Frame], bool] | None = None,
    ):
        self.provider = provider
        # (reason, brain time the hold was reported) while the client holds
        # screen frames, else None (server/session.py). No turn plans on a
        # frame that arrived before the hold.
        self.frames_held = frames_held
        self.frame_ready = frame_ready
        # Puts a question of the model (`pu`) to the user and returns YES, NO,
        # NO_ANSWER or NOBODY. None: nobody can be asked.
        self.ask_user = ask_user
        self._declined: str | None = None  # why a question got no yes: the rest of this reply is skipped
        self._asked_frame: Frame | None = None  # the frame the last question's reply was planned on
        self.waited = 0.0  # seconds spent waiting for answers: not part of the run's time
        # Reads and activates the frontmost app (act/focus.py); the CLI sets
        # it in live mode, so that the app that was in front gets the
        # keyboard back from the terminal after an answer.
        self.front_app = front_app
        # The user's per-app notes (app_notes.AppNotes); None = none sent.
        self.app_notes = app_notes
        # Pointer lane for `point "..."` lines; None = not available here.
        self.pointer = pointer
        # Accessibility element tables from the client (elements.ElementStore);
        # None = no tables here, coordinates only.
        self.elements = elements
        self.table = None  # the table shown to the model this turn
        # Keys, and "mouse", that hold lines keep down now.
        self.held: set[str] = set()
        self._pointer_at: tuple[int, int] | None = None  # where the last line left the pointer
        self._held_at: tuple[int, int] | None = None  # where the held mouse button went down
        self._held_button = "left"
        self._releasing = False  # letting go of a held mouse button as a run ends: the stop checks let it through
        self._moving_back = False  # the let-go move back is out and has not finished
        self.decider = decider
        self.ring = ring
        self.space = coordinate_space(provider, (config or BrainConfig()).coordinate_space)
        self.executor = executor
        self.clock = clock
        self.telemetry = telemetry
        self.tasks = tasks or TaskStore()
        self.note_task_id: int | None = None  # the CLI shares its database with other processes
        self.killswitch = killswitch or executor.killswitch
        self.cfg = config or BrainConfig()
        self.print = printer or Printer(clock)
        self.cursor = cursor
        self.ax_chain = ax_chain
        self.user_idle = user_idle
        self.confirmed: list[str] = []
        self.feedback: list[str] = []
        self.transcript: list[str] = []
        self.hints: list[str] = []
        # Hints that go to the model but stay out of run logs (the user's memory).
        self.private_hints: list[str] = []
        self.timings: list[ActionTiming] = []
        self.extra_images: list[Frame] = []
        self._inspect_source: Frame | None = None
        self._retry_zoom: tuple[Frame, list[Frame]] | None = None
        # What the model has been sent so far. None: the next turn starts a
        # new conversation with a full picture.
        self._talk: Conversation | None = None
        self._carried: Conversation | None = None  # for the next run (go_on)
        self._followed = False  # the last request had earlier messages in it
        self._one_picture = False  # the server refused such a request: full pictures for the rest of the run
        self.interrupted = asyncio.Event()
        self._reading: asyncio.Timeout | None = None  # the wait for the model's next chunk
        # Why each pending interrupt was raised, in order: a user takeover and a
        # line the client rejected (server/dispatch.py) are recovered differently.
        self._interrupt_reasons: list[str] = []
        # A question is open, and when the last one opened and closed
        # (time.monotonic): see ANSWER_GRACE_S and _answers_prompt.
        self._answering = False
        self._asked_t = float("inf")
        self._answered_t = float("-inf")
        # User takeovers that were not ignored: the CLI stops a type line
        # when this changes while it types (Executor.user_event_count).
        self.takeovers = 0
        self.task_from_partial = False
        self._done_summary: str | None = None
        self._last_dispatch_t: float | None = None
        self._last_dispatch_client_t: float | None = None  # the client's own clock (ack `at`)
        # frames_settle: when the last line ran; the line the screen should
        # answer and its answer_limit; the characters typed since the last look,
        # by lines less than a second apart (as the client counts).
        self._last_line: PostedAt | None = None
        self._awaited: tuple[PostedAt, float] | None = None
        self._typed = 0
        self._watched: float | None = None  # how long after that line the last look was, in seconds
        self._last_posted_client_t: float | None = None  # same, for _last_mutating_cmd only
        self._last_mutating_cmd: Command | None = None
        self._changes_at_mutation: int | None = None  # the ring's change count before that command
        self._seq_at_mutation: int | None = None  # the ring's newest frame seq before that command
        self._watchers: list[asyncio.Task] = []  # app-response clocks, outlive their turn
        self._early: Early | None = None  # the next turn's request, when it is out already
        self.early = {"sent": 0, "kept": 0, "dropped": 0, "saved_ms": 0.0}  # cfg.ask_early, for the run log
        self._model_failed = False  # the last turn ended because the model call failed
        self._turn_commands = 0  # command lines of the current turn handed to the dispatcher
        self._blip_sleep = asyncio.sleep  # the wait before asking a model again after a blip; tests replace it
        self.last_point = None  # PointResult of the last `point` line
        self._inspected = False  # guide: this turn asked to inspect, so another turn follows
        self._showed = False  # guide: this turn had a line that was not refused
        self._refused_turn = False  # background: a global shortcut was refused, skip the rest of the turn
        # The client refused a line it may have half done (server/dispatch.py covered): its own
        # feedback says so, and REJECTED_FEEDBACK ("did not run") would say the opposite.
        self._refused_may_have_run = False
        self.said: list[str] = []  # say lines, in order (guide answers, follow-up context)
        self._said_before = self._ran_before = 0  # how many say and confirmed lines are from earlier turns
        self._turn_notes: list[str] = []
        self._checked: set[str] = set()  # ways to end the run ("done", "say") already sent back for a check
        self._was_missing = False  # a check found a part MISSING
        self.task = ""  # until run() starts
        self._asked_task = ""  # the task as it stood in the request the model answers
        self._over = False  # the run ends: nothing can be added to the task any more
        self._claimed = ""  # what the model wrote when its check went out, until it answers
        self.found = ""  # the newest result it wrote, for a run that ends without a result
        # Verbs this turn ran (refused and denied lines included): a turn of
        # only say (and note/task) lines is a question to the user.
        self._turn_verbs: set[str] = set()
        # The action lines that ran this turn and in the turn before: the
        # model is told when they are the same.
        self._turn_actions: list[str] = []
        self._prev_actions: list[str] = []

    # ------------------------------------------------------------------ utils
    def _log(self, type_: str, **fields) -> None:
        if self.telemetry:
            self.telemetry.event(type_, **fields)

    def _failed(self, what: str, event: str, exc: BaseException) -> None:
        """An error the run goes on after: printed, and logged with its traceback."""
        self.print(f"{what}: {error_text(exc, limit=300)}")
        self._log(event, error=error_text(exc, limit=500), traceback="".join(traceback.format_exception(exc)))

    def _answers_prompt(self, keycode: int | None, at: float) -> bool:
        """Was the user's input at `at` (time.monotonic, on the monitor's
        thread) part of the answer to a question? The loop may handle the
        callback long after the input (it is busy posting a typed chunk), so
        the window is judged by when it happened, never by when the loop got
        to it."""
        if at < self._asked_t:
            # Before the last question opened, even when the loop handles it
            # only while that question is open: a takeover.
            return False
        if self._answering:
            return True
        # Input while the question was open, or a Return or keypad Enter that
        # came up to ANSWER_GRACE_S after it closed (also one that reads the
        # same time as the close on a 15.6 ms Windows clock). Anything else
        # at or after the close is a takeover.
        return at < self._answered_t or (keycode in RETURN_KEYCODES and at - self._answered_t < ANSWER_GRACE_S)

    def interrupt(self, reason: str = "user input", keycode: int | None = None, at: float | None = None) -> None:
        """Called from the input monitor (on the loop) when the user takes
        over. `at`: time.monotonic of the input (None: now)."""
        if reason.startswith("user"):
            if self._answers_prompt(keycode, time.monotonic() if at is None else at):
                # The user is answering a question: not a takeover. The kill
                # switch (Esc twice) still stops the run.
                self._log("interrupt_ignored", reason=reason)
                return
            self.takeovers += 1
        if not self.interrupted.is_set():
            self._interrupt_reasons = []  # a fresh interrupt: only its own reasons count
        self._interrupt_reasons.append(reason)
        del self._interrupt_reasons[:-8]  # only the reasons still pending are read
        self.interrupted.set()
        self._log("interrupt", reason=reason)

    def add_utterance(self, text: str) -> None:
        """Final transcript. If the task started from a partial, upgrade it."""
        self.transcript.append(text)
        if self.task_from_partial and getattr(self, "task", None):
            self.task_from_partial = False
            if text.strip() != self.task.strip():
                self.feedback.append(f"The user finished speaking; full request: {text!r}")
                self.task = text

    def add(self, text: str) -> bool:
        """The user adds to the running task. The reply on its way still runs,
        but it can not end the task (_run). False: the run is ending."""
        if self._over or self.killswitch.stopped:
            return False
        if not self.task:
            return True  # run() gets the whole of it
        self.task = with_added(self.task, text)
        self.feedback.append(
            f"The user just added to the task: {text}. It counts from now on, also where it changes an earlier part."
        )
        self._log("task_added", text=text)
        return True

    def _cursor_px(self, frame: Frame) -> tuple[int, int] | None:
        if not self.cursor or frame.display is None:
            return None
        try:
            gx, gy = self.cursor()
        except Exception:
            return None
        return Mapping.for_frame(frame).to_shot(gx, gy)

    async def _decide(self, questions, *, text: str, images=()) -> list | None:
        if self.decider is None:
            return None
        t0 = time.perf_counter()
        try:
            # asyncio.timeout, not wait_for: on Python 3.11 wait_for drops a
            # cancel that lands as the answer arrives (tests/test_no_wait_for.py).
            async with asyncio.timeout(DECIDE_TIMEOUT_S):
                answers = await self.decider.decide(questions, text=text, images=list(images))
        except Exception as exc:
            self.print(f"decide {','.join(q.name for q in questions)} failed: {type(exc).__name__}: {str(exc)[:120]}")
            self._log("decision_error", questions=[q.name for q in questions], error=str(exc)[:300])
            return None
        ms = (time.perf_counter() - t0) * 1000
        self._log(
            "decision",
            backend=getattr(self.decider, "name", ""),
            ms=round(ms, 1),
            answers=[{k: v for k, v in a.__dict__.items() if v is not None} for a in answers],
        )
        return answers

    # --------------------------------------------------------------- grounding
    async def ground_target(self, utterance: str, frame: Frame) -> None:
        """Resolve 'this/that' to an AX element near the cursor via `target`."""
        if not DEICTIC.search(utterance) or not self.ax_chain or not self.cursor or frame.display is None:
            return
        try:
            gx, gy = self.cursor()
            chain = self.ax_chain(gx, gy)
        except Exception:
            return
        labels, seen = [], set()
        for el in chain:
            lbl = el.label()
            if lbl not in seen:
                seen.add(lbl)
                labels.append((lbl, el))
        if len(labels) < 2:
            if labels:
                self.hints.append(f"Element under the cursor: {labels[0][0]}")
            return
        answers = await self._decide(
            [dq.target([l for l, _ in labels])], text=f"User said: {utterance}", images=[frame]
        )
        if not answers or answers[0].choice is None:
            return
        el = dict(labels)[answers[0].choice]
        m = Mapping.for_frame(frame)
        center = m.to_shot(el.x + el.w / 2, el.y + el.h / 2) if el.w else None
        if center and self.space == NORM1000:
            center = (round(center[0] * 1000 / frame.width), round(center[1] * 1000 / frame.height))
        where = f" at {center[0]} {center[1]}" if center else ""
        self.hints.append(f"User most likely means: {answers[0].choice}{where}")
        self.print(f"target -> {answers[0].choice}{where}")

    # ---------------------------------------------------------------- dispatch
    def refuses(self, cmd: Command) -> bool:
        """Guide mode never acts: True for every line it does not allow.
        Background and Private Drive: True for system shortcuts (in Private
        Drive, screenshot chords too), alone or built with held keys, and the
        rest of their turn, but never for the move back and release that let
        go of held input. After a refusal skips the rest of a turn, a release
        line still runs, so a `hold shift` before the refused line is not
        left down."""
        if self._refused_turn and not self.cfg.guide and self._lets_go(cmd):
            return False
        held = self.held_keys()
        if (
            self.cfg.background
            and not self._releasing
            and (self._refused_turn or global_shortcut(cmd, self.cfg.platform, held=held))
        ):
            return True
        if (
            self.cfg.private_drive
            and not self._releasing
            and (self._refused_turn or private_drive_shortcut(cmd, self.cfg.platform, held=held))
        ):
            return True
        if not self.cfg.guide and not self._releasing and (self._refused_turn or self._type_too_long(cmd)):
            return True  # a type line too long for this backend, and the rest of its turn
        return self.cfg.guide and cmd.verb not in GUIDE_VERBS

    def held_keys(self) -> set[str]:
        """The keyboard keys down now, named without their side."""
        return {unside(k) for k in self.held} - {"mouse"}

    def _lets_go(self, cmd: Command) -> bool:
        """A release that lets go of something: any key, or the mouse while it is held."""
        if cmd.verb != "release":
            return False
        return cmd.args.get("key") != "mouse" or self._held_at is not None or "mouse" in self.held

    def _type_too_long(self, cmd: Command) -> str | None:
        """The refusal for a `type` line longer than the backend types in one
        line (Windows: `max_type_chars`, public #1260), else None. Refused here,
        not by the executor, so the run goes on and the model splits the text."""
        limit = getattr(getattr(self.executor, "backend", None), "max_type_chars", None)
        if cmd.verb != "type" or limit is None:
            return None
        return type_refusal(len(cmd.args.get("text", "")), limit)

    def _refuse(self, cmd: Command, timing: ActionTiming) -> None:
        timing.dispatched_t = self.clock.now()
        timing.extra["refused"] = True
        if not self.cfg.guide:
            # Background: never a `done` from a turn whose plan could not run.
            if self._refused_turn:
                self.confirmed.append(f"{cmd.as_written} (skipped: an earlier line was refused)")
            else:
                self._refused_turn = True
                if (why := self._type_too_long(cmd)) is not None:
                    n = len(cmd.args.get("text", ""))
                    self.confirmed.append(f"type ({n} characters) (refused: too long for one type line)")
                    self.feedback.append(f"{why} The rest of that turn was skipped.")
                    self.print(f"  REFUSED type of {n} characters: too long for one type line")
                    self._log("type_too_long", chars=n)
                    self._finish_timing(timing)
                    return
                if self.cfg.private_drive:
                    self.confirmed.append(f"{cmd.as_written} (refused: private mode)")
                    if resolve_platform(self.cfg.platform) == "macos":
                        why = (
                            "in Private mode keys go only to the shared app, so system shortcuts (app search, "
                            "the app switcher) and screenshots do nothing"
                        )
                    else:
                        why = "in Private mode system shortcuts and screenshots are not sent"
                    self.feedback.append(
                        f"{cmd.as_written} refused: {why}. Work inside the shared app. "
                        "The rest of that turn was skipped."
                    )
                    self.print(f"  REFUSED {cmd.raw}: private mode")
                    self._log("private_refused", line=cmd.raw)
                    self._finish_timing(timing)
                    return
                self.confirmed.append(f"{cmd.as_written} (refused: background mode)")
                can_open = self.cfg.app_client and resolve_platform(self.cfg.platform) == "macos"
                how = (
                    'To launch or switch to an app write open "App Name".'
                    if can_open
                    else "Work inside the app you are given, or click inside one of its windows."
                )
                self.feedback.append(
                    f"{cmd.as_written} refused: in Background mode keys reach only the app in front, so system "
                    f"shortcuts (app search, the app switcher) do nothing. {how} The rest of that turn was skipped."
                )
                self.print(f"  REFUSED {cmd.raw}: background mode")
                self._log("background_refused", line=cmd.raw)
            self._finish_timing(timing)
            return
        self.confirmed.append(f"{cmd.as_written} (refused: guide mode never acts)")
        self.feedback.append(
            f"{cmd.as_written} refused: Guide mode never acts. Show it with point, circle or arrow "
            "and let the user do it."
        )
        self.print(f"  REFUSED {cmd.raw}: guide mode")
        self._log("guide_refused", line=cmd.raw)
        self._finish_timing(timing)

    def refuses_draw(self, cmd: Command, timing: ActionTiming) -> bool:
        """True: this client cannot draw that line. Refused here, with feedback
        for the model; the run goes on (a drawing is not an action)."""
        if self.cfg.draw or cmd.verb not in draw.ALL_DRAW_VERBS or draw.is_legacy(cmd):
            return False
        why = (
            "this client cannot draw that; use say, point, or plain circle, arrow and highlight "
            "lines without labels, ids or options"
        )
        timing.dispatched_t = self.clock.now()
        timing.extra["not_drawn"] = True
        self.confirmed.append(f"{cmd.as_written} (not drawn: {why})")
        self.feedback.append(f"{cmd.as_written} not drawn: {why}")
        self.print(f"  NOT DRAWN {cmd.raw}: {why}")
        self._log("draw_refused", line=cmd.raw, reason=why)
        self._finish_timing(timing)
        return True

    def draw_event(self, kind: str, ids: list[str] | None = None, by: str = "user") -> None:
        """The client reported something about the drawings (`draw.event`)."""
        line = draw.feedback_line(kind, ids, by)
        # The same news twice tells the model nothing new (a drawing that
        # settled twice, a repeated pause): keep the first copy.
        if line not in self.feedback:
            self.feedback.append(line)

    def _hit(self, x: int, y: int) -> tuple[int, dict] | None:
        """The smallest element of this turn's table under a point and its
        number, or None."""
        table = self.table
        if table is None:
            return None
        hits = [
            (el["w"] * el["h"], n, el)
            for n, el in table.elements.items()
            if el["x"] <= x < el["x"] + el["w"] and el["y"] <= y < el["y"] + el["h"]
        ]
        return min(hits, key=lambda h: (h[0], h[1]))[1:] if hits else None

    def _can_open(self) -> bool:
        """The prompt offers `open`. The Linux client has it in Drive only
        (its Background acts on elements), and in Private drive it opens only
        the shared app, which is already open."""
        no_open = self.cfg.background or self.cfg.private_drive
        return self.cfg.app_client and not (no_open and resolve_platform(self.cfg.platform) == "linux")

    async def _let_go_before_exit(self, why: str) -> None:
        """A run is ending (done, max turns, timeout, an
        interrupt, an error or a cancel) with the mouse button still down.
        Letting go where the pointer is would fire the control under it: move
        back to where the button went down and let go there first, even after
        a stop. Best effort: if the move does not run, the button stays down."""
        if self._held_at is None:
            return
        at, self._held_at = self._held_at, None
        frame = self.ring.newest()
        if frame is None:
            return
        back = parse_line(f"move {at[0]} {at[1]}", width=frame.width, height=frame.height)
        release = parse_line("release mouse" if self._held_button == "left" else f"release mouse {self._held_button}")
        if not isinstance(back, Command) or not isinstance(release, Command):
            return
        self._releasing = True
        try:
            for c in (back, release):
                now = self.clock.now()
                t = ActionTiming(0, 0, f"{c.raw}  [{why}]", frame.t, now, now, now, now)
                self._moving_back = c is back  # stays set if the move stalls and is cancelled
                await self._dispatch(c, t, frame)
                self._moving_back = False
                if not (self.timings and self.timings[-1] is t and not t.extra.get("error")):
                    # Not let go here, where the drag got to: releasing held
                    # input (the executor, or the client's own stop) takes the
                    # button back to where it went down first.
                    self.print(f"  {c.raw} did not run: held input is let go where the button went down")
                    return
        finally:
            self._releasing = False

    async def _let_go_bounded(self, why: str) -> None:
        """`_let_go_before_exit` within LET_GO_TIMEOUT_S, for a run or a
        batch that is ending on an error, a cancel or a closed connection.
        When the move back stalls (a slow client), the release still goes
        out after it: the client runs lines in order, so it lets go where the
        move left the pointer, not over the control the drag ended on."""
        try:
            async with asyncio.timeout(LET_GO_TIMEOUT_S):
                await self._let_go_before_exit(why)
        except BaseException as exc:  # best effort; held input is released after this either way
            self._failed("letting go of the mouse failed", "let_go_error", exc)
        if self._moving_back:
            self._moving_back = False
            try:
                async with asyncio.timeout(1):
                    await self._release_after_stalled_move()
            except BaseException as exc:
                self._failed("letting go of the mouse failed", "let_go_error", exc)

    async def _release_after_stalled_move(self) -> None:
        """Send `release mouse` without waiting for it to run. Commands run
        in this process here, so a move back cannot stall: nothing to do."""

    async def _release_held_keys(self, timing: ActionTiming, frame: Frame, why: str) -> None:
        """Release keyboard keys the agent holds after the rest of a turn is
        skipped, so a split `hold cmd` + refused `press space` never leaves a
        modifier stuck down on the next turn. A held mouse button is left alone
        here (letting go blindly could click whatever is under the pointer)."""
        self._releasing = True
        try:
            for key in sorted(self.held - {"mouse"}):
                rel = parse_line(f"release {key}")
                if not isinstance(rel, Command):
                    continue
                now = self.clock.now()
                t = ActionTiming(timing.turn, timing.index, f"{rel.raw}  [{why}]", timing.frame_t, now, now, now, now)
                await self._dispatch(rel, t, frame)
        finally:
            self._releasing = False

    def _snap(self, cmd: Command) -> Command:
        """`point X Y` on an element of this turn's table becomes `point #N`:
        the client then flies to the element's exact frame (re-read when it
        runs) instead of the model's pixel guess. The smallest element under
        the point wins; with none, the pixel point stays."""
        hit = self._hit(cmd.args["x"], cmd.args["y"]) if cmd.verb == "point_at" else None
        if hit is None:
            return cmd
        n, el = hit
        label = cmd.args.get("label") or element_name(el)[:MAX_LABEL_CHARS]
        line = f"point #{n}" + (f" {quote(cmd.args['label'])}" if cmd.args.get("label") else "")
        return Command(
            "el_point",
            {"el": n, "element": el, "table": self.table.table, "label": label},
            line,
            cmd.index,
            source=cmd.as_written,
        )

    async def _hold_again(self, keys: list[str], mouse, timing: ActionTiming, frame: Frame) -> None:
        """After a yes: put down again what was let go for the question."""
        lines = [f"hold {key}" for key in keys]
        if mouse is not None:
            (x, y), button, (to_x, to_y) = mouse
            lines += [f"move {x} {y}", f"hold mouse {button}", f"move {to_x} {to_y}"]
        for line in lines:
            cmd = parse_line(line, width=frame.width, height=frame.height)
            if isinstance(cmd, Command):
                now = self.clock.now()
                t = ActionTiming(timing.turn, timing.index, f"{line}  [after the answer]", frame.t, now, now, now, now)
                await self._dispatch(cmd, t, frame)

    def _stopping(self) -> bool:
        """The kill switch or an interrupt is set, outside the move back and
        release that let go of a held mouse button (those run after a stop)."""
        return (self.killswitch.stopped or self.interrupted.is_set()) and not self._releasing

    def _skip(self, cmd: Command, timing: ActionTiming, why: str) -> None:
        """This line is not sent. Not a failure, so an interrupt stays an
        interrupt and does not become a stop."""
        timing.dispatched_t = self.clock.now()
        timing.extra["skipped"] = why
        self.confirmed.append(f"{cmd.as_written} (skipped: {why})")
        self.print(f"  SKIPPED {cmd.raw}: {why}")
        self._log("skipped", line=cmd.raw, reason=why)
        self._finish_timing(timing)

    async def _prompt_user(self, cmd: Command, timing: ActionTiming, frame: Frame) -> None:
        """`pu(question)`: the user sees the question with Yes and No, and the
        lines after it wait. Yes: they run. Anything else: the rest of this
        reply is skipped, and the next turn is told why. The wait is not part
        of the run's time. A stop ends it.

        The user answers with the same mouse and keyboard, so held keys and a
        held button are let go first, and held again after a yes."""
        question = cmd.args["text"]
        keys = sorted(self.held - {"mouse"})
        mouse = None if self._held_at is None else (self._held_at, self._held_button, self._pointer_at)
        await self._release_held_keys(timing, frame, "to ask")
        await self._let_go_before_exit("to ask")
        if self._stopping():
            self._skip(cmd, timing, "interrupted")
            return
        self.print(f"asking: {question}")
        asked = self.clock.now()
        front = None
        answer = NOBODY
        self._asked_t, self._answering, self._asked_frame = time.monotonic(), True, frame
        try:
            if self.ask_user is not None:
                if self.front_app is not None:
                    front = await asyncio.to_thread(self.front_app.front_pid)
                answer = await self.ask_user(question)
        except Exception as exc:
            # A question never fails the task: it counts as nobody asked.
            self._failed("asking failed", "ask_error", exc)
        finally:
            self._answering, self._answered_t = False, time.monotonic()
            self.waited += self.clock.now() - asked
        timing.dispatched_t = self.clock.now()
        timing.extra["answer"] = answer
        if self.killswitch.stopped:
            self._skip(cmd, timing, "stopped")
            return
        said = ANSWERS[answer]
        self.print(f"  {said}")
        self._log("asked_user", question=question, answer=answer)
        self.confirmed.append(f"{cmd.raw} ({said})")
        self._finish_timing(timing)
        if front is not None and await asyncio.to_thread(bring_to_front, self.front_app, front) is None:
            self._log("refocus", result="failed")
            self.feedback.append(
                "The app that was in front before the question did not come back to the front. "
                "Check which app is in front before you type."
            )
        if answer == YES:
            await self._hold_again(keys, mouse, timing, frame)
            return
        self._declined = said
        self.feedback.append(f"pu({question}): {said}. The lines after it did not run.")
        if "mouse" in self.held:
            # Where it went down is not known, so it was not let go.
            self.feedback.append("The mouse button is still held down.")

    def _track(self, cmd: Command) -> None:
        """Remember what a line that ran holds down and where it left the pointer."""
        a = cmd.args
        if cmd.verb == "hold":
            self.held.add(a["key"])
            if a["key"] == "mouse":
                self._held_at, self._held_button = self._pointer_at, a["button"]
        elif cmd.verb == "release":
            if a["key"] == "all":
                self.held.clear()
            else:
                self.held.discard(a["key"])
            if a["key"] in ("mouse", "all"):
                self._held_at = None
        elif cmd.verb == "drag":
            self._pointer_at = (a["x2"], a["y2"])
        elif cmd.verb in POINTER and cmd.verb != "inspect":
            self._pointer_at = (a["x"], a["y"])

    async def _dispatch(self, cmd: Command, timing: ActionTiming, frame: Frame) -> None:
        """Run one line."""
        if self._stopping():
            self.confirmed.append(f"{cmd.as_written} (skipped: interrupted)")
            return
        if self._declined is not None and not self._releasing:
            self._skip(cmd, timing, self._declined)
            return
        self._turn_verbs.add(cmd.verb)
        if self.refuses(cmd):
            first_refusal = not self._refused_turn and not self.cfg.guide
            self._refuse(cmd, timing)
            if first_refusal:
                await self._release_held_keys(timing, frame, "refused shortcut")
            return
        if self.refuses_draw(cmd, timing):
            return
        self._showed = True
        if cmd.verb == "inspect":
            self._inspected = True
        cmd = self._snap(cmd)
        if cmd.verb == "point":
            await self._point(cmd, timing, frame)
            return
        if cmd.verb == "pu":
            await self._prompt_user(cmd, timing, frame)
            return
        # A note belongs to the task at dispatch, even if the active task
        # changes while we wait for the client to accept the command. A CLI
        # run keeps its notes on its own task (note_task_id).
        note_task_id: int | None = None
        if cmd.verb == "note":
            if self.note_task_id is not None:
                note_task_id = self.note_task_id
            else:
                active = self.tasks.active()
                note_task_id = active.id if active else None
        if cmd.verb == "task":
            self._task_cmd(cmd)
        elif cmd.verb == "say":
            self.print(f'say: "{cmd.args["text"]}"')
            self.said.append(cmd.args["text"])
        elif cmd.verb in ("answer", "el_answer"):
            self.print(f"answer: {len(cmd.args['text'])} chars")
            self.said.append(cmd.args["text"])
        elif cmd.verb == "inspect":
            self._inspect(cmd, frame)
        elif cmd.verb == "done":
            self._done_summary = cmd.args["text"] or "done"
            self.found = cmd.args["text"] or self.found

        changes0 = getattr(self.ring, "changes", None)  # counted, not timed: see _settle
        seq0 = getattr(self.ring, "seq", None)
        res = await self.executor.execute(cmd, frame)
        if res.error == STOPPED_BEFORE_SEND:
            self._skip(cmd, timing, "interrupted")  # the sink saw the stop before it posted
            return
        timing.dispatched_t = res.posted_t if res.posted_t is not None else self.clock.now()
        if res.error is None:
            self._track(cmd)
        if self.cfg.frames_settle and cmd.verb in MUTATING | {"move", "release", "wait"}:
            self._await_answer(cmd, (timing.dispatched_t, res.posted_client_t), res.error is None)
        if cmd.verb in MUTATING:
            # The settle wait is for the last line sent, failed or not; the
            # no-change check is for the last line that succeeded (#263): its
            # post time, seq and change count always describe that one line.
            self._last_dispatch_t = timing.dispatched_t
            self._last_dispatch_client_t = res.posted_client_t
            if res.error is None:
                self._last_mutating_cmd, self._changes_at_mutation = cmd, changes0
                self._seq_at_mutation = seq0
                self._last_posted_client_t = res.posted_client_t
                self._turn_actions.append(cmd.as_written)
        unknown = res.error == NO_ACKNOWLEDGEMENT
        status = "ok" if res.error is None else f"error: {res.error}"
        if unknown:
            status = "sent, no acknowledgement: it may have run"
        if self.cfg.dry_run and res.events:
            status = "ok, simulated"
        self.confirmed.append(f"{cmd.as_written} ({status})")
        self._report(res.events, timing)
        if cmd.verb == "note" and res.error is None:
            self.tasks.note_for(note_task_id, cmd.args["text"])
            self._turn_notes.append(cmd.args["text"])
        if cmd.verb == "open" and res.error is None and self.cfg.background and res.opened_kind == "app":
            # Background never brings an app forward, so the next screenshot
            # still shows the old app in front. Without this a model opened the
            # app again and again ("switch to safari" repeated for 23 s,
            # public benchmark).
            self.feedback.append(BACKGROUND_OPENED.format(line=cmd.as_written))
        if res.error:
            timing.extra["error"] = res.error
            self.feedback.append(
                f"{cmd.as_written} was sent but the app did not answer, so it may have run. "
                "Check the screen before you repeat it."
                if unknown
                else f"{cmd.as_written} failed: {res.error}"
            )
            if self.stops_on_failed_line and (cmd.verb in MUTATING or cmd.verb == "release"):
                why = "was sent, no acknowledgement (it may have run)" if unknown else f"failed: {res.error}"
                self.killswitch.trigger(f"the {cmd.verb} line {why}")  # "type ..." is starred out in the logs
        self._finish_timing(timing)

    async def _point(self, cmd: Command, timing: ActionTiming, frame: Frame) -> None:
        """Hand one instruction to the pointer lane; run each line it returns."""
        if self.pointer is None:
            timing.dispatched_t = self.clock.now()
            timing.extra["error"] = "no_pointer"
            self.confirmed.append(f"{cmd.raw} (error: no pointer lane)")
            self.feedback.append(
                "point is unavailable here: it needs FREEFALL_POINTER and a client with a target app. "
                "Use click/move/scroll lines instead."
            )
            self._finish_timing(timing)
            return
        sub_index = 0

        async def dispatch(line: str) -> bool:
            nonlocal sub_index
            if self.killswitch.stopped or self.interrupted.is_set():
                return False
            f = self.ring.newest() or frame
            sub = parse_line(line, width=f.width, height=f.height)
            if not isinstance(sub, Command) or sub.verb == "point":
                return False
            sub_index += 1
            now = self.clock.now()
            t = ActionTiming(timing.turn, timing.index, f"{line}  [point {sub_index}]", f.t, now, now, now, now)
            self.print(f"  point -> {line}")
            try:
                await self._dispatch(sub, t, f)
            except Exception:
                # The pointer lane may swallow it (Dexter's sender does): a
                # line that raised is a failed line, so the run stops.
                if self.stops_on_failed_line:
                    self.killswitch.trigger(f"{line} inside {cmd.raw} failed with an error")
                raise
            last = self.timings[-1] if self.timings else None
            ok = last is t and not any(t.extra.get(k) for k in ("refused", "skipped", "error"))
            if not ok and self.stops_on_failed_line:
                self.killswitch.trigger(f"{line} inside {cmd.raw} failed")
            return ok

        instruction = cmd.args["text"]
        self.print(f"point: {instruction!r} -> {self.pointer.name}")
        result = await self.pointer.point(
            instruction,
            frames=self.ring,
            dispatch=dispatch,
            should_stop=lambda: self.killswitch.stopped or self.interrupted.is_set(),
            stop_after_press=self.cfg.dry_run,
        )
        timing.dispatched_t = self.clock.now()
        summary = result.summary()
        self.print(f"  {summary}")
        self.confirmed.append(f"{cmd.raw} ({summary})")
        if result.status not in ("done", "pressed"):
            self.feedback.append(f"{cmd.raw} ended: {result.status} {result.detail}".strip())
        if result.status in ("error", "stopped"):
            timing.extra["error"] = f"point_{result.status}"
        self._log(
            "point",
            instruction=instruction,
            status=result.status,
            detail=result.detail,
            steps=result.steps,
            step_ms=[round(v, 1) for v in result.step_ms],
            inference_ms=[round(v, 1) for v in result.inference_ms],
            setup_ms=round(result.setup_ms, 1),
            first_press_ms=result.first_press_ms,
            lines=result.lines,
        )
        self.last_point = result
        self._finish_timing(timing)

    def _report(self, events: list[OSEvent], timing: ActionTiming) -> None:
        evs = " ".join(e.describe() for e in events if e.kind != "sleep")
        if self.cfg.show_events and evs:
            prefix = "would post" if self.cfg.dry_run else "posted"
            self.print(f"  {prefix}: {evs}")
        self.print(f"  {timing.format()}")

    def _finish_timing(self, timing: ActionTiming) -> None:
        self.timings.append(timing)

    def _task_cmd(self, cmd: Command) -> None:
        op = cmd.args["op"]
        if op == "add":
            t = self.tasks.add(cmd.args["text"])
            if self.note_task_id is not None and t.status == "active":
                self.note_task_id = t.id
            self.feedback.append(f"task #{t.id} added ({t.status})")
        elif op == "activate":
            ok = self.tasks.activate(cmd.args["id"])
            if self.note_task_id is not None and ok:
                self.note_task_id = ok.id
            self.feedback.append(f"task #{cmd.args['id']} {'activated' if ok else 'not found'}")
        elif op == "done":
            ok = self.tasks.done(cmd.args["id"])
            self.feedback.append(f"task #{cmd.args['id']} {'done' if ok else 'not found'}")

    def _inspect(self, cmd: Command, frame: Frame) -> None:
        """Crop the region from the newest frame for the next turn, plus AX info."""
        from io import BytesIO

        a = cmd.args
        left, top = max(0, a["x"]), max(0, a["y"])
        right, bottom = min(frame.width, a["x"] + a["w"]), min(frame.height, a["y"] + a["h"])
        if right <= left or bottom <= top:
            self.feedback.append("inspect failed: region outside the screenshot")
            return
        box = (left, top, right, bottom)
        try:
            crop = frame.picture().crop(box)
            scale = min(4.0, 640 / max(crop.width, crop.height, 1))
            if scale > 1:
                crop = crop.resize((int(crop.width * scale), int(crop.height * scale)))
            buf = BytesIO()
            crop.convert("RGB").save(buf, "JPEG", quality=80)
            self._inspect_source = frame
            self.extra_images.append(
                Frame(jpeg=buf.getvalue(), width=crop.width, height=crop.height, t=frame.t, label=f"inspect {box}")
            )
        except Exception as exc:
            self.feedback.append(f"inspect failed: {exc}")
            return
        if self.ax_chain and frame.display is not None:
            # The right and bottom edges are exclusive. Mapping uses pixel centers.
            gx, gy = Mapping.for_frame(frame).to_global((left + right - 1) / 2, (top + bottom - 1) / 2)
            try:
                chain = self.ax_chain(gx, gy)
            except Exception:
                chain = []
            if chain:
                self.feedback.append(f"AX at inspect {box} center: " + " < ".join(e.label() for e in chain[:3]))

    # -------------------------------------------------------------- app watch
    async def _watch_app_response(self, timing: ActionTiming) -> None:
        if timing.dispatched_t is None:
            return
        f = await self.ring.wait_change_after(timing.dispatched_t, self.cfg.app_response_timeout_s)
        if f is not None:
            timing.app_response_t = f.t
            timing.extra["app_frame_seq"] = f.seq

    # ------------------------------------------------------------------- turn
    async def _next_chunk(self, stream: AsyncIterator[str]) -> str | None:
        """The reply's next chunk, None at its end, "" when the run stops first
        (`_stop_watch`): the read is cancelled, which closes the request."""
        read = asyncio.timeout(None)
        try:
            async with read:
                self._reading = read
                return await anext(stream)
        except StopAsyncIteration:
            return None
        except Exception:
            if not read.expired():
                raise
            return ""
        finally:
            self._reading = None

    async def _stop_watch(self) -> None:
        """Ends the turn's wait for the model when the run stops, or when a
        question got a no and the rest of the reply will not run. A model can
        be silent for seconds (reading the screenshot, a slow local server);
        closing the request makes a local server stop generating, so the next
        turn does not queue behind a reply nobody reads."""
        while not (self.interrupted.is_set() or self.killswitch.stopped or self._declined is not None):
            # The kill switch is set from other threads, with no event to wait on.
            try:
                async with asyncio.timeout(KILL_POLL_S):
                    await self.interrupted.wait()
            except TimeoutError:
                pass
        if self._reading is not None:
            self._reading.reschedule(0)

    async def _wait_frames(self) -> str | None:
        """While the client holds screen frames, no turn starts: the newest
        frame is from before the hold and may be stale. Once frames flow
        again, wait for one newer than the hold. Returns the reason when the
        run gives up (frames_held_max_s, or a stop)."""
        held = self.frames_held() if self.frames_held else None
        if held is None:
            frame = self.ring.newest()
            if self.frame_ready is None or frame is None or self.frame_ready(frame):
                return None
        reason, since = held or ("waiting for a fresh frame after capture resumed", self.clock.now())
        self.print(f"waiting: the app is holding screen frames ({reason})")
        self._log("frames_held", reason=reason)
        deadline = self.clock.now() + self.cfg.frames_held_max_s
        while self.frames_held and (held := self.frames_held()) is not None:
            reason, since = held
            if self.clock.now() >= deadline or self.killswitch.stopped:
                return reason
            await asyncio.sleep(0.1)
        # A clear just before the deadline still gets a fair wait. A session
        # knows which generation a frame belongs to, even across clock ties
        # or a restarted capture sequence; other callers keep the time check.
        fresh = await self.ring.wait_for(
            lambda f: (
                self.killswitch.stopped
                or (
                    not (self.frames_held and self.frames_held())
                    and (self.frame_ready(f) if self.frame_ready else f.t > since)
                )
            ),
            max(2.0, deadline - self.clock.now()),
            poll=0.1,
        )
        return None if fresh is not None and not self.killswitch.stopped else reason

    def go_on(self, before: Brain) -> None:
        """The next run goes on with the task of `before`: the model still
        knows what it saw and did."""
        self.confirmed, self._carried = list(before.confirmed), before._talk

    def _keeps_talk(self) -> bool:
        return (
            self.cfg.pictures == "pieces"
            and self.cfg.frames_per_turn == 1
            and not self._one_picture
            and getattr(self.provider, "supports_history", False)
        )

    def _pieces(self, talk: Conversation, frame: Frame) -> list[Frame] | None:
        """What changed since the model last saw the screen, None for all of it."""
        try:
            return talk.pieces(frame, self._cost)
        except Exception as exc:
            # A picture that cannot be compared is sent whole.
            self._failed("comparing pictures failed", "pieces_error", exc)
            return None

    def _cost(self, width: int, height: int) -> int:
        return getattr(self.provider, "picture_tokens", picture_tokens)(width, height)

    def _trim(self, talk: Conversation, frame: Frame, texts: list[str]) -> bool:
        """Keep the conversation under its limit, with room for the whole
        screen and `texts`. True: it let go of something."""
        new = self._cost(frame.width, frame.height) + sum(map(text_tokens, texts)) + self.cfg.max_tokens
        new += sum(self._cost(f.width, f.height) for f in self.extra_images)
        most = getattr(self.provider, "max_pictures", MAX_PICTURES) - MAX_PIECES - len(self.extra_images)
        if talk.tokens(self._cost) + new <= self.cfg.context_tokens and talk.pictures() <= most:
            return False
        before = talk.tokens(self._cost), len(talk.messages) // 2, talk.pictures()
        talk.trim(self.cfg.context_tokens // 2 - new, most // 2, self._cost)
        after = talk.tokens(self._cost), len(talk.messages) // 2, talk.pictures()
        self._log("history_trimmed", **{k: [a, b] for k, a, b in zip(("tokens", "steps", "pictures"), before, after)})
        return True

    async def _with_table(self, frame: Frame) -> tuple[Frame, ElementTable | None]:
        """The element table read for this frame (the client sends it just
        after the frame), and the frame that goes with it; none when the client
        sends no tables or its newest one is for another frame size."""
        frame.keep_picture()
        table = await self.elements.wait_for(frame.seq, frame.width, frame.height) if self.elements else None
        return self._frame_of_table(frame, table)

    def _frame_of_table(self, frame: Frame, table: ElementTable | None) -> tuple[Frame, ElementTable | None]:
        """The frame for this turn. With a picture every 40 ms the screen may
        look different when its table comes, and the model must not see the
        elements of another picture: it gets the newer frame the table was
        read for. A table that is late, or whose frame cannot be shown, is
        left out."""
        seq = frame.seq if table is None else table.frame_seq
        if seq == frame.seq:
            return frame, table
        if seq > frame.seq:
            newer = self.ring.find(seq)
            if newer is not None and (self.frame_ready is None or self.frame_ready(newer)):
                try:
                    newer.keep_picture()
                    return newer, table
                except LookupError:
                    pass  # gone: logged below
        else:
            kept = self.ring.latest(1 << 16)
            # One that is gone from the ring may have changed too.
            unknown = kept[0].seq > seq + 1
            if not self.cfg.frames_settle or not (unknown or any(f.changed and seq < f.seq <= frame.seq for f in kept)):
                return frame, table
        self._log("table_left_out", table_seq=seq, frame_seq=frame.seq)
        return frame, None

    def _request(self, turn: int, frames: list[Frame], table: ElementTable | None, watched: float | None) -> Request:
        """The request of one turn that shows `frames`. Changes nothing."""
        frame = frames[-1]
        # A list that is missing once (a busy app) does not change the
        # instructions, which would start a new conversation.
        elements = bool(table) or self._talk is not None and self._talk.elements
        prompt = system_prompt(
            self.space,
            pointer=self.pointer is not None and not self.cfg.guide,
            elements=elements,
            guide=self.cfg.guide,
            platform=self.cfg.platform,
            language=self.cfg.language,
            app_client=self._can_open(),
            draw=self.cfg.draw,
            draw_visible=self.cfg.draw_visible,
        )
        talk = self._talk.copy() if self._talk and self._keeps_talk() else None
        app = self.notes_app()
        app_notes = self.app_notes.for_app(app) if self.app_notes else None
        if talk and (prompt != talk.prompt or talk.moved(app, app_notes)):
            talk = None
        a = self.tasks.get(self.note_task_id) if self.note_task_id is not None else self.tasks.active()
        notes = self.tasks.notes(a.id, limit=MAX_NOTES) if a and a.status != "done" else []  # None: every task's
        listed = table.lines(self.space) if table else None
        pieces = None
        if talk:
            texts = [self.task, *notes, *(listed or []), *self.feedback, *self.hints, self.tasks.summary()]
            if not self._trim(talk, frame, texts):
                pieces = self._pieces(talk, frame)
        goes_on = talk is not None and bool(talk.messages)
        if talk is None and self._keeps_talk():
            talk = Conversation(prompt, frame)
        elif talk and pieces is None:
            talk.show(frame)
        if talk:
            talk.app, talk.app_notes, talk.elements = app or talk.app, app_notes, elements
        shown = pieces if pieces is not None else [as_sent(f) for f in frames] if talk else list(frames)
        now = self.clock.now()
        feedback = list(self.feedback)
        if self.extra_images:
            # The number of screenshots is only known on this turn.
            here = " of this message" if goes_on else ""
            zooms = ". ".join(
                f"Image {i}{here} shows {crop.label}" for i, crop in enumerate(self.extra_images, len(shown) + 1)
            )
            use = f"Use image {len(frames)}{here} for screen coordinates. " if pieces is None else ""
            feedback.append(f"{use}Zooms from the previous turn use pixel bounds (left, top, right, bottom). {zooms}.")
        grid = self.space == NORM1000
        changed = describe(pieces, frame, grid, watched) if pieces is not None else describe_whole(grid)
        parts = dict(
            task=self.task,
            frame=frame,
            turn=turn,
            max_turns=self.cfg.max_turns,
            held=self.executor.held.describe(),
            front_app=self.frontmost_app(),
            confirmed=self.confirmed[talk.ran :] if talk else self.confirmed,
            feedback=feedback,
            tasks_summary=self.tasks.summary(),
            notes=[] if talk and talk.has_notes(a and a.id) else notes,
            transcript=self.transcript,
            cursor_px=self._cursor_px(frame),
            hints=self.hints,
            dry_run=self.cfg.dry_run,
            space=self.space,
            elements=listed,
            elements_truncated=bool(table and table.truncated),
            guide=self.cfg.guide,
            app_notes=app_notes,
            changed=changed if goes_on else None,
        )
        context_now = context_parts(**parts)
        new = talk.news(context_now) if talk else list(context_now)
        # Private hints (the user's memory) and per-app notes reach the model but never the run log.
        public = context_parts(
            **{**parts, "hints": [h for h in self.hints if h not in self.private_hints], "app_notes": None}
        )
        context = "\n".join(context_now[name] for name in new)
        images = shown + self.extra_images
        if talk:
            talk.ran = len(self.confirmed)
        return Request(
            turn=turn,
            frame=frame,
            table=table,
            talk=talk,
            pieces=pieces,
            shown=shown,
            images=images,
            feedback=feedback,
            parts={name: context_now[name] for name in new},
            goes_on=goes_on,
            messages=[
                Message("system", prompt, cache=talk is not None),
                *(talk.messages if talk else []),
                Message("user", context, cache=talk is not None),
            ],
            logged="\n".join(public[name] for name in new if name in public),
            t=now,
        )

    def _send(self, request: Request, obs_t: float) -> None:
        """`request` is the one the model answers: what it says is said."""
        frame, pieces = request.frame, request.pieces
        self.table = request.table
        # self._talk stays the one before this request until the reply is whole:
        # after a turn that fails or is cut short the next one goes on from there.
        self._asked_task = self.task
        self._followed = request.goes_on
        self.feedback = []
        self.extra_images = []
        # feedback clock: this request includes the frames that showed earlier effects
        for t in self.timings:
            if (
                t.app_response_t is not None
                and t.feedback_t is None
                and t.extra.get("app_frame_seq", 1 << 30) <= frame.seq
            ):
                t.feedback_t = request.t
        self.print(
            f"turn {request.turn}: frame #{frame.seq} age {1000 * (request.t - obs_t):.0f} ms, "
            f"{frame.width}x{frame.height}, {'' if pieces is None else f'{len(pieces)} changed piece(s), '}"
            f"{sum(len(f.jpeg) for f in request.shown) // 1024} KB -> {self.provider.name}"
        )
        self._log(
            "turn",
            turn=request.turn,
            frame_seq=frame.seq,
            frame_t=frame.t,
            request_t=request.t,
            context=request.logged,
            pieces=None if pieces is None else [p.meta["piece"] for p in pieces],
            steps_before=len(request.messages) // 2 - 1,
            elements=len(request.table) if request.table else 0,
        )

    def _ask(self, request: Request) -> AsyncIterator[str]:
        return self.provider.stream(request.messages, images=request.images, max_tokens=self.cfg.max_tokens)

    # ------------------------------------------------------- a request sent early
    async def _ask_early(self, turn: int, last: PostedAt, awaited: PostedAt) -> None:
        """While _settle_soon watches the screen: send the request of the next
        turn at the first picture that may be the last one (ring.wait_answer).
        _turn keeps it when it would have sent the same."""
        try:
            frame = await self.ring.wait_answer(last, awaited, self.cfg.app_response_timeout_s)
            if frame is None or not self._may_show(frame):
                return
            frame, table = await self._with_table(frame)
            if not self._may_show(frame) or self.elements and self.elements.received and table is None:
                return
            watched = age(frame, (last[0], self._last_posted_client_t))
            request = self._request(turn, [frame], table, watched)
            self._early = Early(request, self._ask(request), self.clock)
            self.early["sent"] += 1
            self._log("early_sent", turn=turn, frame_seq=frame.seq, request_t=request.t)
        except Exception as exc:
            self._failed("asking early failed", "early_error", exc)

    def _may_show(self, frame: Frame) -> bool:
        held = self.frames_held is not None and self.frames_held() is not None
        return not (held or self._stopping()) and (self.frame_ready is None or self.frame_ready(frame))

    def _not_the_one(self, early: Request, now: Request) -> str:
        """Why `early` is not what goes out `now`, "" when it is. Two things may
        differ, they are not known early: how long the screen was watched, and
        the notes on what it did in that time (_left_out)."""
        if not self._may_show(early.frame):
            return "held"
        a, b = early.frame, now.frame
        if not same_view(a, b) or [i.meta.get("piece") for i in early.images] != [
            i.meta.get("piece") for i in now.images
        ]:
            return "picture"
        if not all(a.same_picture(b) or a.jpeg == b.jpeg for a, b in zip(early.images, now.images, strict=True)):
            return "picture"
        if early.messages[:-1] != now.messages[:-1]:
            return "conversation"
        for name in {**early.parts, **now.parts}:
            if name not in ("changed", "feedback") and early.parts.get(name) != now.parts.get(name):
                return name
        left_out = self._left_out(early, now)
        known = [note for note in now.feedback if note not in left_out]
        if known != early.feedback or not all(n == STILL_CHANGING or n.startswith(NOTHING_CHANGED) for n in left_out):
            return "feedback"
        return ""

    @staticmethod
    def _left_out(early: Request, now: Request) -> list[str]:
        return [note for note in now.feedback if note not in early.feedback]

    def _keep_early(self, early: Early, now: Request) -> Request:
        """The early request is the one. Its lines run on the newest picture and
        table, which show the same."""
        saved = 1000 * (min(early.first_t or now.t, now.t) - early.request.t)
        self.early["kept"] += 1
        self.early["saved_ms"] += saved
        left_out = self._left_out(early.request, now)
        self._log("early_kept", turn=now.turn, saved_ms=round(saved, 1), left_out=left_out)
        early.unread = lambda exc: self._failed("failed as it was stopped", "stopped_error", exc)
        return replace(early.request, frame=now.frame, table=now.table)

    async def _drop_early(self, why: str) -> None:
        """Forget the early request. Nothing of its reply was read."""
        early, self._early = self._early, None
        if early is None:
            return
        self.early["dropped"] += 1
        self._log(
            "early_dropped",
            turn=early.request.turn,
            why=why,
            after_ms=round(1000 * (self.clock.now() - early.request.t), 1),
            replied=early.first_t is not None,
            usage="unknown",  # the vendor may bill it all the same
        )

        def ended(_: asyncio.Task) -> None:
            if early.error is not None:
                self._failed("a dropped request failed", "early_error", early.error)

        early.task.add_done_callback(ended)
        await early.close()

    async def _settle_and_ask(self, turn: int) -> None:
        """_settle, with the request of turn `turn` sent as early as possible."""
        if self._last_line is None or self._awaited is None:
            return await self._settle()  # it takes the first picture: nothing to win
        ask = asyncio.create_task(self._ask_early(turn, self._last_line, self._awaited[0]))
        try:
            await self._settle()
        finally:
            ask.cancel()
            await asyncio.gather(ask, return_exceptions=True)

    async def _turn(self, turn: int) -> tuple[int, bool]:
        """Run one planner turn. Returns (#commands, stopped_early)."""
        frames = self.ring.latest(self.cfg.frames_per_turn)
        for f in frames:
            f.keep_picture()
        frames[-1], table = await self._with_table(frames[-1])
        # Regenerate zoom labels only if the retry still sees the same frame.
        retry, self._retry_zoom = self._retry_zoom, None
        if retry is not None and frames[-1] is retry[0]:
            self.extra_images = retry[1]
        request = self._request(turn, frames, table, self._watched)
        early, why = self._early, ""
        if early and (why := self._not_the_one(early.request, request)):
            early = None  # forgotten below: nothing may wait before _send
        elif early:
            self._early = None
        frame = request.frame if early is None else early.request.frame
        obs_t = max(frame.t, frame.meta.get("verified_t", frame.t))
        if early:
            request = self._keep_early(early, request)
        frame, talk = request.frame, request.talk
        self._send(request, obs_t)
        await self._drop_early(why)

        parser = LineParser(width=frame.width, height=frame.height, space=self.space, elements=table if table else None)
        queue: asyncio.Queue = asyncio.Queue()
        n_cmds = 0
        watchers: list[asyncio.Task] = []

        async def dispatcher() -> None:
            while True:
                item = await queue.get()
                if item is None:
                    return
                cmd, timing = item
                await self._dispatch(cmd, timing, frame)
                if self.killswitch.stopped or timing.extra.get("skipped"):
                    continue  # the lines left in the queue are skipped too
                if not self.cfg.dry_run and cmd.verb in MUTATING:
                    w = asyncio.create_task(self._watch_app_response(timing))
                    watchers.append(w)
                    self._watchers.append(w)

        disp_task = asyncio.create_task(dispatcher())
        stream = early.reply() if early else self._ask(request)
        stop_task = asyncio.create_task(self._stop_watch())
        line_start: float | None = None
        stopped = False
        text_parts: list[str] = []

        done_queued = False
        cut = ""
        # A rejected line stops the rest of its reply: the lines after it were
        # written on the assumption that it ran (`type #7 "..."` refused, then
        # `press return` submits what the field already held). They are
        # skipped like lines after `done`; the turn goes on.
        rejected = False
        skipped: list[str] = []

        def handle(parsed: list, now: float, ls: float | None) -> None:
            nonlocal n_cmds, done_queued, rejected
            pt = getattr(self.provider, "timing", None)
            headers_t = _mono_to_session(self.clock, getattr(pt, "headers_at", None))
            for p in parsed:
                if done_queued:
                    # `done` ends the turn: lines the model wrote after it never run.
                    self.print(f"ignored after done: {p.raw}")
                    self._log("after_done", turn=turn, raw=p.raw)
                    continue
                if rejected:
                    self.print(f"skipped after a rejected line: {p.raw}")
                    self._log("after_rejected", turn=turn, raw=p.raw)
                    skipped.append(getattr(p, "as_written", p.raw))
                    continue
                if isinstance(p, Rejected):
                    self.print(f"rejected: {p.raw!r} ({p.reason})")
                    self.feedback.append(f"rejected {p.raw!r}: {p.reason}")
                    self._log("rejected", raw=p.raw, reason=p.reason)
                    rejected = True
                    continue
                n_cmds += 1
                self._turn_commands = n_cmds  # a line went to the dispatcher: this turn is never planned again
                t = ActionTiming(
                    turn=turn,
                    index=n_cmds,
                    command=p.raw,
                    frame_t=obs_t,
                    request_t=request.t,
                    headers_t=headers_t,
                    line_start_t=ls if ls is not None else now,
                    line_done_t=now,
                )
                self.print(f"cmd {turn}.{n_cmds}  {p.raw}")
                queue.put_nowait((p, t))
                if p.verb == "done":
                    done_queued = True

        guard = StreamGuard()
        try:
            while (raw_chunk := await self._next_chunk(stream)) is not None:
                now = self.clock.now()
                if self.killswitch.stopped or self.interrupted.is_set() or self._declined is not None:
                    stopped = True
                    break
                # Each part of the reply once, in order: a repeated or
                # reordered chunk, or a retried reply, never runs a line twice.
                chunk = guard.feed(raw_chunk)
                if guard.diverged is not None:
                    self.print(f"reply not trusted: {guard.diverged}; stopping this turn")
                    self._log("stream_diverged", turn=turn, why=guard.diverged)
                    self.feedback.append(
                        "Your reply started over with different lines after some had already run. "
                        "Look at the new screenshot and plan from there."
                    )
                    stopped = True
                    break
                if not chunk:
                    continue
                text_parts.append(chunk)
                if line_start is None and chunk.strip():
                    line_start = now
                if "\n" in chunk:
                    parsed = parser.feed(chunk)
                    handle(parsed, now, line_start)
                    line_start = now if parser.buffer.strip() else None
                else:
                    parser.feed(chunk)
            else:
                if guard.missing:
                    # A gap that was never filled: the lines after it never run.
                    self.print(f"reply incomplete: {guard.missing} chunk(s) arrived after a gap that never filled")
                    self._log("stream_gap", turn=turn, waiting=guard.missing)
                    self.feedback.append("Part of your reply was lost in transit; the lines after it did not run.")
                elif not guard.text.strip() and not self._stopping() and self._declined is None:
                    # A stream of role or usage events can end normally. Sending
                    # the screen again with command feedback would waste a turn.
                    raise ProviderError("the planner returned no text")
                elif getattr(getattr(self.provider, "timing", None), "truncated", False) and parser.buffer.strip():
                    # The reply stopped at the token limit in the middle of a
                    # line: `click 640 300` cut to `click 640 3` is a valid
                    # command the model never meant. The finished lines ran.
                    cut = parser.buffer.strip()
                    parser.buffer = ""
                    self.print(f"reply cut at the token limit: {cut[:80]!r} did not run")
                    self._log("reply_cut", turn=turn, raw=cut)
                    self.feedback.append(
                        f"Your reply was cut off at the token limit, so its last line {cut[:80]!r} did not run. "
                        "Resend that command, and keep replies shorter."
                    )
                else:
                    handle(parser.flush(), self.clock.now(), line_start)
            queue.put_nowait(None)
            await disp_task
        except (asyncio.CancelledError, Exception) as exc:
            if isinstance(exc, Exception):
                # The dispatcher re-raises its own failures here too; only the
                # stream's are the model's.
                failed = disp_task.done() and not disp_task.cancelled() and disp_task.exception() is exc
                self._model_failed = not failed
                detail = error_text(exc, limit=500)
                self.print(f"provider error: {detail[:300]}")
                self._log("provider_error", error=detail)
            children = [disp_task, *watchers]
            for child in children:
                child.cancel()
            await asyncio.gather(*children, return_exceptions=True)
            stopped = True  # close the model stream below
            raise
        finally:
            stop_task.cancel()
            aclose = getattr(stream, "aclose", None)
            if stopped and aclose:
                try:
                    await aclose()
                except Exception:
                    pass
        pt = getattr(self.provider, "timing", None)
        ttft = None
        if pt is not None and pt.first_token_at is not None:
            ttft = (pt.first_token_at - pt.request_start) * 1000
        self._log(
            "turn_done",
            turn=turn,
            commands=n_cmds,
            text="".join(text_parts),
            prose=parser.prose[-5:],
            ttft_ms=ttft,
            input_tokens=getattr(pt, "input_tokens", None),
            cached_tokens=getattr(pt, "cached_tokens", None),
            output_tokens=getattr(pt, "output_tokens", None),
            repeated_chunks=guard.repeats,
            reordered_chunks=guard.reordered,
            restarts=guard.restarts,
        )
        if skipped:
            shown = "; ".join(repr(raw[:80]) for raw in skipped[:5]) + ("; ..." if len(skipped) > 5 else "")
            self.feedback.append(
                f"The {len(skipped)} line(s) after the rejected line did not run: {shown}. "
                "Look at the new screenshot and plan from there."
            )
        if n_cmds == 0 and not cut and not skipped and not stopped:
            self.feedback.append("Your last reply had no valid command lines. Reply with commands only.")
            if parser.prose:
                self.print(f"model prose (ignored): {parser.prose[-1][:160]!r}")
        if talk and n_cmds and not (stopped or cut or guard.missing or getattr(pt, "truncated", False)):
            asked = Message("user", request.messages[-1].content, tuple(request.images))
            kept = "\n".join(text for name, text in request.parts.items() if name not in OF_THE_PICTURE)
            talk.add(asked, "".join(text_parts), kept)
            self._talk = talk
        # App-response watchers keep running into the next turn: they only
        # fill in clocks, and the loop waits for the screen to react itself.
        # The dispatcher may have stopped after the provider's last chunk.
        return n_cmds, stopped or self.killswitch.stopped

    def _asked(self) -> bool:
        """This turn said something and did nothing else: no action, no wait,
        no pointing or inspecting, no done."""
        return "say" in self._turn_verbs and self._turn_verbs <= {"say", "note", "task"}

    def _check_first(self, kind: str, text: str) -> bool:
        """The model wants to end the run with `kind`. True: it has to check the
        whole task first, and goes on with that. Once for each kind, and again
        when it did something after that, unless it only repeats itself. A done
        next to a part the model itself calls MISSING never counts."""
        if not self.cfg.check_done or self.cfg.dry_run or self.cfg.guide:
            return False
        if self._turn_actions and self._turn_actions != self._prev_actions:
            self._checked.clear()
        missing = kind == "done" and "done" in self._checked and any("MISSING" in n for n in self._turn_notes)
        if kind in self._checked and not missing:
            return False
        self._checked.add(kind)
        self._claimed = text
        self._not_ended(kind, text)
        check = CHECK_MISSING if missing else CHECK_DONE if kind == "done" else CHECK_SAY
        self.feedback.append(check.format(text=text, task=self.task) + CHECK_AGAIN * self._was_missing)
        self._log("check_done", kind=kind, text=text, missing=missing)
        return True

    def _not_ended(self, kind: str, text: str) -> None:
        """The line that would have ended the task did not: it is not among the
        lines that ran, and its text is only the newest result."""
        self.found, self._done_summary = text, None
        this_turn = self.confirmed[self._ran_before :]
        self.confirmed[self._ran_before :] = [c for c in this_turn if not c.startswith(kind + " ")]

    async def _settle(self) -> None:
        """Wait (bounded) until the screen shows a reaction to our last action.
        When a click or a Return since the last settle changed nothing on
        screen (public #624), the model is told.

        A client's frame can reach the brain before the action's
        acknowledgement; when the client says when it posted the input and
        when each frame was captured, that frame counts (ring.shows_after)."""
        if self.cfg.frames_settle:
            await self._settle_soon()
        elif not self.cfg.dry_run and self._last_dispatch_t is not None:
            changed = await self.ring.wait_change_after(
                self._last_dispatch_t, self.cfg.app_response_timeout_s, client_t=self._last_dispatch_client_t
            )
            if changed is None:
                self._say_nothing_changed()
            self._last_mutating_cmd = None

    def _say_nothing_changed(self, watched: str = "") -> None:
        """Tell the model that its last click or Return changed nothing."""
        cmd = self._last_mutating_cmd
        if cmd is None or self._moved_since_mutation(self._last_posted_client_t):
            return
        if cmd.verb == "press" and "return" in cmd.args.get("keys", []):
            self.feedback.append(
                f"{NOTHING_CHANGED} {cmd.as_written}{watched}. "
                "In web browsers or background mode, Return may not submit the form: "
                "try clicking the Search or Submit button or focusing the field first."
            )
        elif cmd.verb in ("click", "double", "el_press"):
            self.feedback.append(
                f"{NOTHING_CHANGED} {cmd.as_written}{watched}. Verify the target position or try a different control."
            )
        elif cmd.verb == "open" and watched and not self.cfg.background:  # that has BACKGROUND_OPENED
            self.feedback.append(
                f"{NOTHING_CHANGED} {cmd.as_written}{watched}. Do not open it again yet: wait and look."
            )

    def _await_answer(self, cmd: Command, posted: PostedAt, ran: bool) -> None:
        """Note what _settle_soon waits for. Of several lines the one whose
        wait ends last counts: a key after a click does not cut the click's
        short. A `wait` ends them all, the model chose the time itself."""
        if self._last_line is None or posted[0] - self._last_line[0] >= 1:
            self._typed = 0
        self._last_line = posted
        limit = answer_limit(cmd)
        if cmd.verb == "wait":
            self._awaited, self._typed = None, 0
        elif ran and limit is not None:
            self._typed += len(cmd.args.get("text", ""))
            if self._awaited is None or posted[0] + limit >= self._awaited[0][0] + self._awaited[1]:
                self._awaited = (posted, limit)

    async def _settle_soon(self) -> None:
        """_settle for a client that sends frames quickly after every line
        (ring.wait_settled). The model gets a picture taken after its last line
        and soon; one that must see more can `wait` or look again."""
        self._watched = None
        if self.cfg.dry_run or self._last_line is None:
            return
        last, (awaited, limit) = self._last_line, self._awaited or (None, 0.0)
        frame = await self.ring.wait_settled(last, awaited, limit, self.cfg.app_response_timeout_s, self._typed)
        newest = self.ring.newest()
        if frame is not None:
            watched = age(frame, (last[0], self._last_posted_client_t))
            self._say_nothing_changed(f" in {watched:.2f} s; it may still be loading")
            self._watched = watched if awaited else None
        elif newest is None or age(newest, last) <= 0:
            self._log("no_new_frame", waited_s=self.cfg.app_response_timeout_s)
            self.print("no new screenshot since the last line")
            self.feedback.append(
                "No new screenshot came after your last line: this one is older and does not show what it did."
            )
        shown = frame or newest
        if awaited and shown is not None and shown.changed and age(shown, last) > 0:
            # A page that scrolls smoothly or loads: what the model points at may move on.
            self.feedback.append(STILL_CHANGING)
        self._last_mutating_cmd = self._last_line = self._awaited = None
        self._typed = 0

    async def screen_moved(self) -> bool | None:
        """After the last action line that ran: True when a changed frame
        shows it (or one was counted since), False when newer frames came and
        none changed, None when no newer frame came at all (cannot tell).
        Waits at most app_response_timeout_s. Used where nothing else checks
        the screen afterwards: an instant scroll (public benchmark, "scroll
        down" reported done while the page stayed still)."""
        if self._last_dispatch_t is None or self._seq_at_mutation is None:
            return None
        changed = await self.ring.wait_change_after(
            self._last_dispatch_t, self.cfg.app_response_timeout_s, client_t=self._last_dispatch_client_t
        )
        if changed is not None or self._moved_since_mutation(self._last_posted_client_t):
            return True
        newest = self.ring.newest()
        return False if newest is not None and newest.seq > self._seq_at_mutation else None

    def _moved_since_mutation(self, client_t: float | None) -> bool:
        """The ring counted a changed frame since the last click or Return.
        Counted, not timed: a coarse clock (Windows) can stamp the frame that
        shows the change with the input's own time, and a client's frame can
        arrive before the input's acknowledgement.

        With the client's post time (the same client clock as each frame's
        `captured`, as in ring.shows_after), a changed frame captured before
        the input does not count, even when it arrived after the input was
        sent; one captured at the input's own time does."""
        c0 = self._changes_at_mutation
        changes = getattr(self.ring, "changes", 0)
        if c0 is None or changes <= c0:
            return False
        if client_t is None or self._seq_at_mutation is None:
            return True
        new = [f for f in self.ring.latest(1 << 16) if f.changed and f.seq > self._seq_at_mutation]
        if len(new) < changes - c0:
            return True  # some fell out of the ring: their capture time is unknown
        for f in new:
            cap = f.meta.get("captured")
            if not isinstance(cap, (int, float)) or isinstance(cap, bool) or cap >= client_t:
                return True
        return False

    def frontmost_app(self) -> str | None:
        """The frontmost app's name, when the client reports it (None: unknown)."""
        return None

    def notes_app(self) -> str | None:
        """The app whose notes this turn may see (None: no notes)."""
        return self.frontmost_app()

    def _interrupted_reasons(self) -> list[str]:
        """Why the pending interrupt was raised. A flag set without a reason
        (the flag's only meaning before reasons existed) is a takeover."""
        return self._interrupt_reasons or ["user input"]

    async def _after_interrupt(self, start: float) -> tuple[str, str, str | None] | None:
        """Recover from the interrupts raised since the last turn.

        Every interrupt lets go of held input, as before. A user takeover also
        waits for the user to be idle again (never past the run's deadline) and
        tells the model to re-check the screen. A line the client rejected is
        not a takeover: no keyboard is in the way, so the next turn plans again
        at once, and the model is told that its own line was rejected (a stale
        target queues no hint of its own), never that the user interrupted.

        Returns the result to end the run with, or None to go on."""
        await self._let_go_before_exit("interrupted")
        released = self.executor.release_all()
        if released:
            self.print(f"released held input: {' '.join(e.describe() for e in released)}")
        # Read only after letting go of a held button: a key pressed while it
        # went back and let go is a takeover too, and is cleared below.
        reasons = self._interrupted_reasons()
        took_over = any(r.startswith("user") for r in reasons)
        rejected = "command rejected" in reasons
        deadline = start + self.cfg.max_seconds + self.waited
        if took_over and self.user_idle is not None and self.user_idle() < TAKEOVER_IDLE_S:
            self.print(f"interrupted: waiting for the user to be idle for {TAKEOVER_IDLE_S:g} s")
            while self.user_idle() < TAKEOVER_IDLE_S and not self.killswitch.stopped:
                if self.clock.now() >= deadline:
                    # They are still using the machine, and a run may not outlive
                    # its time budget waiting for them to put the keyboard down.
                    self.interrupted.clear()
                    self._interrupt_reasons.clear()
                    return (
                        "stopped",
                        "the user took over",
                        "the run's time limit passed while waiting for the user to be idle",
                    )
                await asyncio.sleep(0.1)
        self.interrupted.clear()
        self._interrupt_reasons.clear()
        if rejected and REJECTED_FEEDBACK not in self.feedback and not self._refused_may_have_run:
            self.feedback.append(REJECTED_FEEDBACK)
        self._refused_may_have_run = False
        if took_over:
            self.feedback.append("The user interrupted; re-check the screen before acting.")
        return None

    # -------------------------------------------------------------------- run
    async def run(self, task: str) -> RunResult:
        """Run a task. Held keys and buttons are released however it ends,
        including a cancel (user stop, session closed) or an unexpected error.
        A run that acts holds the acting lock (safety/acting.py) throughout."""
        with self.acting():
            try:
                return await self._run(task)
            except BaseException:
                for w in self._watchers:
                    w.cancel()
                self._watchers = []
                if self._early:
                    self._early.task.cancel()  # letting go can take seconds
                await self._let_go_bounded("run ended with an error or a cancel")
                released = self.executor.release_all()
                if released:
                    self.print(f"released held input: {' '.join(e.describe() for e in released)}")
                await self._drop_early("the run ended")
                raise

    def acting(self):
        """The acting lock when this brain posts real input (not Dry-run or
        Guide); AgentActing when another run holds it."""
        return acting() if not self.cfg.dry_run and not self.cfg.guide else nullcontext()

    async def _run(self, task: str) -> RunResult:
        self.task = task
        start = self.clock.now()
        self.waited = 0.0
        if self.tasks.active() is None:
            if self.note_task_id is None:
                self.tasks.add(task, activate=True)
            else:
                # Another CLI job may have taken and released the active slot.
                self.tasks.activate(self.note_task_id)
        first = await self.ring.wait_first(timeout=5.0)
        if first is None:
            return RunResult(
                "error",
                error="no frames captured (Screen Recording permission? The Mac app also holds frames while Accessibility is off or a focused password field cannot be hidden)",
            )
        utterance = self.transcript[-1] if self.transcript else task
        await self.ground_target(utterance, self.ring.newest() or first)
        result = RunResult("max_turns")
        turn = 0
        ask_early = self.cfg.ask_early and self.cfg.frames_settle and self.cfg.frames_per_turn == 1
        if getattr(self.provider, "persist_resumption", False):
            ask_early = False  # Gemini Live goes on from a dropped reply: its session has it
        self._retry_zoom = None
        self._talk, self._carried = self._carried, None
        reread = False  # this turn was already planned again after an unreadable reply (#1060)
        blip_retried = False  # this turn was already planned again after a model blip
        max_turns = self.cfg.max_turns or math.inf
        while turn < max_turns:
            if self._early and not self._may_show(self._early.request.frame):
                await self._drop_early("held or stopped")
            if self.killswitch.stopped:
                result.status = "stopped"
                result.summary = self.killswitch.reason or "stopped"
                break
            if self.clock.now() - start - self.waited > self.cfg.max_seconds:
                result.status = "timeout"
                break
            if self.interrupted.is_set():
                ended = await self._after_interrupt(start)
                if ended is not None:
                    result.status, result.summary, result.error = ended
                    break
                # Again from the top: Esc twice while the user was busy ends
                # the run before another screen goes to the model.
                continue
            if (why := await self._wait_frames()) is not None:
                result.status, result.error = "error", f"the app stopped sending the screen: {why}"
                self.print(f"stopped: {result.error}")
                break
            turn += 1
            self._inspected = self._showed = self._refused_turn = False
            self._declined = None
            self._turn_verbs = set()
            self._said_before, self._ran_before, self._turn_notes = len(self.said), len(self.confirmed), []
            self._prev_actions, self._turn_actions = self._turn_actions, []
            self._model_failed = False
            self._turn_commands = 0
            # _turn hands these to the model and clears them; a turn planned
            # again after a model blip gets them back.
            feedback_before, images_before = list(self.feedback), list(self.extra_images)
            # _turn consumes inspect crops before the provider can fail.
            source, self._inspect_source = self._inspect_source, None
            zooms = self.extra_images
            try:
                n, _ = await self._turn(turn)
            except Exception as exc:
                unreadable = self._model_failed and unreadable_reply(exc)
                if unreadable and not reread and self._turn_commands == 0 and not self.killswitch.stopped:
                    # Public #1060: the model server could not read the
                    # reply (Ollama's Qwen tool-call parser) and nothing of
                    # this turn ran, so planning it once more is safe. Once
                    # per turn; a second failure ends the run below.
                    reread = True
                    if source is not None and zooms:
                        self._retry_zoom = (source, zooms)
                    self.print(f"model reply unreadable ({error_text(exc, limit=200)}); planning this turn once more")
                    self._log("turn_retry", turn=turn, error=error_text(exc, limit=500))
                    self.feedback.append(
                        "Your last reply could not be read by the model server. Answer in plain command "
                        "lines only, one per line, with no XML or tool-call markup."
                    )
                    turn -= 1  # the same turn again
                    continue
                nothing_ran = self._turn_commands == 0 and not self.killswitch.stopped
                if self._model_failed and self._followed and nothing_ran and refused_request(exc):
                    # A server that takes one picture refuses the earlier
                    # ones. The same turn again, with a full picture alone.
                    self._one_picture = True
                    self.print(f"request refused ({error_text(exc, limit=200)}); full pictures from here on")
                    self._log("turn_retry", turn=turn, error=error_text(exc, limit=500))
                    self.feedback = feedback_before + [f for f in self.feedback if f not in feedback_before]
                    self.extra_images = images_before + self.extra_images
                    turn -= 1  # the same turn again
                    continue
                wait = blip_delay(exc) if self._model_failed else None
                if wait is not None and not blip_retried and self._turn_commands == 0 and not self.killswitch.stopped:
                    # A model blip (busy, a 5xx, a timeout, a dropped stream)
                    # before any line of this turn went to the dispatcher:
                    # nothing ran, so planning the turn once more is safe.
                    # Once per turn; a second failure ends the run below.
                    blip_retried = True
                    self.print(
                        f"model call failed ({error_text(exc, limit=200)}); trying this turn once more in {wait:g} s"
                    )
                    self._log("turn_retry", turn=turn, error=error_text(exc, limit=500), wait_s=wait)
                    await self._blip_sleep(wait)
                    if self.killswitch.stopped:
                        result.status, result.summary = "stopped", self.killswitch.reason or "stopped"
                        break
                    # The failed call took the previous turn's feedback and
                    # extra pictures with it: the same turn gets them again.
                    self.feedback = feedback_before + [f for f in self.feedback if f not in feedback_before]
                    self.extra_images = images_before + self.extra_images
                    turn -= 1  # the same turn again
                    continue
                if self.killswitch.stopped:
                    # The run ends as stopped below: this is the only word of it.
                    self._failed("failed as it was stopped", "stopped_error", exc)
                result.status, result.error = "error", error_text(exc)
                if self._model_failed and (step := next_step(exc)):
                    tried = " after one retry" if blip_retried else ""
                    result.error = f"{step} (the model call failed{tried}: {error_text(exc, limit=200)})"
                if unreadable and reread:
                    result.error = (
                        "the model server could not read the model's reply twice in a row, so the task "
                        f"stopped ({error_text(exc, limit=200)}). Try again, or pick another model."
                    )
                if self._model_failed:
                    result.failed_model = str(getattr(self.provider, "name", "") or "the model")[:80]
                if self._claimed:
                    result.error = f"{result.error}. This was the last check of the task; before it the model wrote: {self._claimed}"
                break
            reread = blip_retried = False
            self._claimed = ""
            result.commands += n
            if self.killswitch.stopped:  # also when a line stopped it after the stream ended
                result.status, result.summary = "stopped", self.killswitch.reason or "stopped"
                break
            if self.cfg.guide and self._showed and (self._done_summary is not None or not self._inspected):
                # Answered (or nothing more to look at): the user acts next.
                # A turn whose lines were all refused gets another turn, with
                # the refusals as feedback.
                result.status = "done"
                result.summary = self._done_summary or " ".join(self.said[-2:]) or "answered"
                break
            ends, said = "", " ".join(self.said[self._said_before :])
            self._was_missing |= any("MISSING" in n for n in self._turn_notes)
            if self._done_summary is not None:
                ends, text = "done", self._done_summary
            elif self._asked():
                ends, text = "say", said
            if ends and self.task != self._asked_task:
                # The user added to the task after the model was asked.
                self._not_ended(ends, text)
                ends = ""
            if not ends:
                self._checked.clear()
            elif turn >= max_turns or not self._check_first(ends, text):
                # A message alone: the model needs the user. Another turn would
                # only ask again on the same screen; the user answers with a
                # new request.
                result.status, result.summary = ("done" if ends == "done" else "asked"), text
                result.said = said
                if ends == "say":
                    self._log("asked", turn=turn, said=text)
                break
            if self._turn_actions and self._turn_actions == self._prev_actions:
                self.feedback.append("This turn ran the same action lines as the turn before.")
            # Let the screen react before the next observation.
            if ask_early and turn < max_turns:
                await self._settle_and_ask(turn + 1)
            else:
                await self._settle()
        self._over = True
        await self._drop_early("the run ended")
        if result.status not in ("done", "asked"):
            result.said = self.found
        if self.killswitch.stopped and result.status in ("max_turns", "error"):
            # Esc twice while a frame, the model or the last turn's screen was
            # waited for. What that broke was printed and logged.
            result.status, result.summary = "stopped", self.killswitch.reason or "stopped"
            result.error, result.failed_model = None, ""
        if self.interrupted.is_set():
            # The loop ended with an interrupt still pending: no turn was left to
            # plan again. A takeover ends the run as the user stopping it; saying
            # it ran out of turns would hide what happened (and exit 0 in the CLI).
            if result.status == "max_turns" and any(r.startswith("user") for r in self._interrupted_reasons()):
                result.status, result.summary = "stopped", "the user took over"
                self._log("takeover", turns=turn)
            self.interrupted.clear()
            self._interrupt_reasons.clear()
        result.turns = turn
        # Clocks still waiting for a screen change are not worth waiting for.
        for w in self._watchers:
            w.cancel()
        await asyncio.gather(*self._watchers, return_exceptions=True)
        self._watchers = []
        await self._let_go_before_exit(f"run ended: {result.status}")
        released = self.executor.release_all()
        if released:
            self.print(f"released held input: {' '.join(e.describe() for e in released)}")
        result.timings = self.timings
        for t in self.timings:
            self._log("timing", **t.to_dict())
        self._log(
            "run_done",
            status=result.status,
            summary=result.summary,
            turns=turn,
            commands=result.commands,
            error=result.error,
            **({"ask_early": self.early} if ask_early else {}),
        )
        return result


def timing_table(timings: list[ActionTiming]) -> str:
    cols = ["observation", "transport", "inference", "line", "dispatch", "app_response", "feedback", "total"]
    short = ["obs", "net", "inf", "line", "disp", "app", "fb", "total"]
    head = pad("#", 5, ">") + "  " + pad("command", 34) + "".join(pad(s, 7, ">") for s in short)
    rows = [head, "-" * len(head)]
    for t in timings:
        c = t.clocks()
        cells = "".join(pad("-" if c[k] is None else f"{c[k]:.0f}", 7, ">") for k in cols)
        # By columns, not characters: a CJK command is twice as wide as it is
        # long, and cutting it by length pushes every number out of its column.
        cmd = pad(truncate(t.command, 34), 34)
        rows.append(pad(f"{t.turn}.{t.index}", 5) + "  " + cmd + cells)
    return "\n".join(rows)
