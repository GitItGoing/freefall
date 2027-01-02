"""Per-run bridge from the streaming planner to an acknowledging client."""

import base64
import math
import os
import re
import traceback
from io import BytesIO

from .. import draw
from ..act.quartz import DryRunBackend
from ..act.events import sync_held
from ..act.executor import Executor, ExecResult
from ..brain.loop import NO_ACKNOWLEDGEMENT, STOPPED_BEFORE_SEND, Brain, unside
from ..clock import ActionTiming
from ..commands import COORD_VERBS, ELEMENT_REF_VERBS, GUIDE_VERBS, MUTATING, Command, parse_line
from ..platforms import resolve_platform
from ..providers.cloud_auth import SETUP
from ..redact import redact
from ..act.keys import normalize_key
from ..tasks.routines import Recording


def target(cmd, frame):
    if cmd.verb in ELEMENT_REF_VERBS:
        el = cmd.args["element"]
        return dict(x=el["x"] + el["w"] // 2, y=el["y"] + el["h"] // 2, display=frame.meta.get("display", 0))
    if cmd.verb not in COORD_VERBS:
        return None
    a = cmd.args
    return dict(
        x=a.get("x", a.get("x1")),
        y=a.get("y", a.get("y1")),
        display=frame.meta.get("display", 0),
    )


CLIPBOARD_NOTICE = "I copied a picture to your clipboard. It replaced what you had copied before."

# Windows Drive types one character per SendInput call with a 15 ms pause
# (keys.rs TYPE_GAP_MS, public #939, #1129): 1,000 characters take about 15 s,
# inside the 30 s the brain waits for a command. A longer line is refused here
# before it gets a command id, and the model is told to split it.
WINDOWS_DRIVE_TYPE_CHARS = 1_000


def type_too_long(cmd: Command, mode: str, platform: str | None) -> str | None:
    """The refusal for a Windows Drive `type` line over
    WINDOWS_DRIVE_TYPE_CHARS characters, else None."""
    if cmd.verb != "type" or mode != "drive" or resolve_platform(platform) != "windows":
        return None
    n = len(cmd.args.get("text", ""))
    if n <= WINDOWS_DRIVE_TYPE_CHARS:
        return None
    return (
        f"type of {n} characters refused: Windows Drive types at most {WINDOWS_DRIVE_TYPE_CHARS} "
        f"characters in one type line. Nothing was typed. Split the text into type lines of at most "
        f"{WINDOWS_DRIVE_TYPE_CHARS} characters each."
    )


def crop_png(frame, a):
    """`copy X Y W H`: that region of `frame` as a base64 PNG with its size,
    clipped to the frame, or None when nothing of it is inside."""
    try:
        img = frame.picture()
        box = (max(0, a["x"]), max(0, a["y"]), min(img.width, a["x"] + a["w"]), min(img.height, a["y"] + a["h"]))
        if box[2] - box[0] < 2 or box[3] - box[1] < 2:
            return None
        crop = img.crop(box)
        buf = BytesIO()
        crop.save(buf, "PNG")
    except Exception:
        return None
    return dict(png=base64.b64encode(buf.getvalue()).decode("ascii"), width=crop.width, height=crop.height)


# Coordinate lines that post no input and read the turn's own frame (the
# brain crops inspect's zoom from it before the client runs the line): a
# screen that changed since cannot make them act on the wrong thing.
READS_ITS_FRAME = frozenset({"inspect"})


def stale(cmd, frame, latest, now):
    if cmd.verb in ELEMENT_REF_VERBS:
        return False  # the client re-reads the element itself before acting
    if cmd.verb in READS_ITS_FRAME:
        return False  # posts no input; its zoom comes from the turn's own frame (public #938)
    point = target(cmd, frame)
    if not point or latest is frame or now - frame.t <= 1.5:
        return False
    if (frame.width, frame.height, frame.meta.get("display")) != (
        latest.width,
        latest.height,
        latest.meta.get("display"),
    ):
        return True
    if frame.same_picture(latest):
        return False
    x, y = point["x"], point["y"]
    u, v = cmd.args.get("x2", x), cmd.args.get("y2", y)
    box = (min(x, u) - 8, min(y, v) - 8, max(x, u) + 9, max(y, v) + 9)

    try:
        return frame.picture().crop(box).tobytes() != latest.picture().crop(box).tobytes()
    except LookupError:
        return True  # what was there cannot be seen any more


def _reported_name(name: str) -> str:
    """A client's held-key name as the brain names it: mouse_left -> mouse,
    ctrl -> control, alt -> option, win -> cmd, rightctrl -> control. A name
    normalize_key does not know stays as sent, lowercased."""
    k = name.strip().lower()
    if k.startswith("mouse"):
        return "mouse"
    return unside(normalize_key(k) or k)


class DryRunOnly(ValueError):
    """A scripted (fake:) planner asked to act outside dry-run."""

    MESSAGE = (
        "The Demo model is scripted and runs in dry-run only. "
        "Switch to Dry-run, or pick a real model for Background or Drive."
    )

    def __init__(self, message: str = MESSAGE):
        super().__init__(message)


# How the apps name each keyed vendor (Settings > Models).
VENDOR_NAMES = {
    "openrouter": "OpenRouter",
    "openai": "OpenAI",
    "anthropic": "Anthropic",
    "gemini": "Gemini",
    "deepseek": "DeepSeek",
    "vercel": "Vercel AI Gateway",
    "bedrock": "Amazon Bedrock",
    "vertex": "Google Vertex AI",
    "typesafe": "Typesafe",
}


class MissingKey(ValueError):
    """The chosen model needs an API key that is not set (code `missing_key`).

    The message leads with "No key for <provider>." so it survives the Mac
    overlay's 40 characters."""

    def __init__(self, vendor: str, env: str, platform: str | None = None):
        """`platform`: the client's, from session.create (the Mac app sends none)."""
        self.vendor, self.env = vendor, env
        name = VENDOR_NAMES.get(vendor, vendor)
        if vendor in SETUP:
            super().__init__(f"No sign-in for {name}. {SETUP[vendor]}, then start Freefall again.")
        elif os.environ.get("FREEFALL_APP_KEYS") is not None:
            # Freefall.app started this brain (cli.APP_KEYS_ENV) and strips
            # inherited keys from it: a variable would never reach it.
            super().__init__(f"No key for {name}. Paste it in Settings > Models.")
        elif platform == "windows":
            # The Windows client has no settings screen. The brain keeps the
            # user's environment, and setx keeps the key for every later start.
            super().__init__(f"No key for {name}. Run setx {env} <your key> in a terminal, then start Freefall again.")
        elif platform == "linux":
            super().__init__(f"No key for {name}. Run export {env}=<your key>, then start Freefall from that terminal.")
        else:
            super().__init__(f"No key for {name}. Add it in Settings > Models, or export {env}=<your key>.")


SCRIPTED_VENDORS = {"fake"}


def scripted(spec: str | None) -> bool:
    """True for providers that replay a fixed script instead of looking at the screen."""
    return (spec or "").partition(":")[0].strip().lower() in SCRIPTED_VENDORS


def _reported_held(session):
    """The key and mouse button names the client last reported down."""
    names = session.state.get("held")
    return names if isinstance(names, list) and all(isinstance(k, str) for k in names) else []


def _still_held(reported, released):
    """What the client last reported down, without what it just said it let go
    of. Its next report can come after the next line, and until then a `press w`
    would be read as the ctrl+w it no longer is."""
    if released == "all":
        return []
    if released == "mouse":
        return [k for k in reported if not k.strip().lower().startswith("mouse")]
    return [k for k in reported if normalize_key(k.strip().lower()) != released]


class WireSink(Executor):
    def __init__(self, session, scripted=False):
        super().__init__(DryRunBackend(), session.clock)
        self.s = session
        # Set when a scripted planner drives this sink: its lines never leave dry-run.
        self.scripted = scripted
        self.clipboard_said = False
        # The brain's stop check (SessionBrain sets it): asked again after the
        # last await before a line is posted.
        self.stopping = lambda: False
        self.releasing = lambda: False
        # The frame of the reply whose question was answered last.
        self.asked_on = lambda: None

    async def execute(self, cmd, frame):
        s = self.s
        if self.scripted and not s.scripted_ok(s.mode):
            return ExecResult(cmd, error="dry_run_only")
        if s.mode == "guide" and cmd.verb not in GUIDE_VERBS:
            # The brain refuses these first; this holds even if a caller skips it.
            return ExecResult(cmd, error="guide_mode: Guide never acts")
        if cmd.verb == "say":
            # In a task the user hears only the one that ends it (Session.plan).
            # Guide answers with say, and so does the scripted demo.
            s.unsaid = s.planning is not None and s.mode != "guide" and not self.scripted
            if not s.unsaid:
                await s.emit("say", text=cmd.args["text"])
        if cmd.verb == "task":
            await s.publish_tasks()
        if s.local:
            s.sent_cmd_id = s.cmd_id  # runs here, in the brain: not withdrawn
            res = await super().execute(cmd, frame)
            if cmd.verb == "scroll" and res.error is None:
                s.last_scroll = (s.clock.now(), cmd.args["dx"], cmd.args["dy"])
            return res
        s.validate_mode(s.mode)
        if stale(cmd, frame, s.ring.newest(), s.clock.now()):
            # Just after a question its window may still cover the place, or the
            # app's window may still be getting the keyboard back.
            shows = self.asked_on() is frame and await s.ring.wait_for(
                lambda f: f is s.ring.newest() and not stale(cmd, frame, f, s.clock.now()), ANSWER_SETTLE_S
            )
            if not shows:
                return ExecResult(cmd, error="stale_target")
        if cmd.verb == "inspect":
            await s.emit("ink.draw", shape="rect", params=cmd.args, color="#4285ff", ttl_ms=1200)
        item = dict(
            cmd_id=s.cmd_id,
            line=cmd.raw,
            seq=frame.seq,
            frame_seq=frame.seq,
            mode=s.mode,
        )
        if point := target(cmd, frame):
            item["target"] = point
        if cmd.verb == "copy":
            # The picture is cut from the frame the model looked at, so it is
            # exactly what it asked for and nothing the client did not send.
            image = crop_png(frame, cmd.args)
            if image is None:
                return ExecResult(cmd, error="bad_command: nothing to copy in that region")
            item["image"] = image
        if cmd.verb in ELEMENT_REF_VERBS:
            if cmd.args.get("table") is None:
                return ExecResult(cmd, error="no element table")
            # The client resolves #N in this table and re-reads the element.
            item["element"] = dict(table=cmd.args["table"], n=cmd.args["el"])
        decided = s.clock.now()
        await s.label("Working")
        if self.stopping():
            # A stop or interrupt landed while the label went out: post nothing.
            return ExecResult(cmd, error=STOPPED_BEFORE_SEND)
        if cmd.verb != "release" and not self.releasing() and s.frame_hold(frame) is not None:
            # A hold can arrive during a question or the label. Even
            # after recovery this line still belongs to its pre-hold frame.
            return ExecResult(cmd, error=s.held_message())
        s.sent_cmd_id = s.cmd_id
        reply = await s.request(s.cmd_id, "computer.commands", 30, cmds=[item])
        if reply is None:
            return ExecResult(cmd, error=NO_ACKNOWLEDGEMENT)
        if not isinstance(reply, dict) or reply.get("ok") is not True:
            error = reply.get("error") if isinstance(reply, dict) else None
            return ExecResult(cmd, error=error or "refused by the app")
        if cmd.verb == "release":
            s.state["held"] = _still_held(_reported_held(s), cmd.args.get("key"))
        if cmd.verb in MUTATING:
            acked = s.clock.now()
            s.acted.append((acked, cmd.verb, cmd.raw))
            s.action_times.append(
                dict(
                    line=cmd.raw,
                    frame_t=frame.t,
                    decided_t=decided,
                    posted_t=client_to_session(reply.get("at"), s.ring.newest()),
                    acked_t=acked,
                )
            )
        if cmd.verb == "copy" and s.mode != "dry-run" and not self.clipboard_said:
            # The picture replaced whatever the user had copied: say so, once per task.
            self.clipboard_said = True
            await s.emit("say", text=CLIPBOARD_NOTICE)
        if cmd.verb == "scroll":  # "again" / "a little more" repeat it (instant.py)
            s.last_scroll = (s.clock.now(), cmd.args["dx"], cmd.args["dy"])
        at = reply.get("at")
        client_t = (
            float(at) if isinstance(at, (int, float)) and not isinstance(at, bool) and math.isfinite(at) else None
        )
        result = ExecResult(cmd, posted_t=s.clock.now(), posted_client_t=client_t)
        observed = reply.get("observed")
        if cmd.verb == "open" and isinstance(observed, dict) and observed.get("open") in OPEN_KINDS:
            result.opened_kind = observed["open"]
        return result


# Client refusals the planner can work around. Nothing was posted for any of
# them, so another turn is safe. A failed post or anything unknown still
# stops the task, and so does every refusal in Drive mode, where the real
# pointer and keyboard are in play, but for LINUX_DRIVE_REFUSALS.
# What a client's `observed.open` may say an `open` opened (docs/PROTOCOL.md).
OPEN_KINDS = frozenset({"app", "folder", "url", "draft"})

RECOVERY_HINTS = {
    "no_target_app": 'no app is receiving input yet. Write open "App name" for the app you need, or click '
    "inside one of its windows first; system-wide shortcuts such as Spotlight do not work here.",
    "open_not_found": "no app or folder has that name on this computer. Use the exact app name, or do the job "
    "in an app that is already open.",
    "off_target_app": "this session is limited to one app, so another app or a folder cannot be opened. Do the "
    "task inside the shared app, or tell the user with say what you need them to share.",
    "element_disabled": "that element is disabled right now. Look at the screenshot for what must happen first.",
    "off_target_element": "that element is not in the app you are working in. Use the elements listed this turn.",
    "background_focus": "focusing that element would bring its app to the front, which Background mode never "
    "does. Click it by its position, or type into it with type #N; for a password field, click it, then type "
    '(type "text", not type #N); if it really needs focus, say so with say and ask the user to switch to Drive '
    "mode.",
    # Windows, Background mode: refused before anything was sent to the app.
    "element_no_press": "that control has no press action, so nothing was pressed. Click it by its position, use "
    "another listed element that leads to the same place, or say so with say.",
    "element_read_only": "that field cannot be written to, so nothing was typed. Look for another way to change it, "
    "or say so with say.",
    "background_drag": "the mouse button cannot be held down in Background mode on Windows, so nothing was drawn, "
    "selected or moved. Use the listed elements, menus or single keys instead, or say so with say.",
}
# The Windows client says these as bad_command, before it sends anything.
WINDOWS_REFUSALS = {
    "bad_command: element has no press action": "element_no_press",
    "bad_command: the field is read-only": "element_read_only",
    "bad_command: could not read the current field value": "element_read_only",
    "bad_command: no point for the click": "background_drag",
}
MAX_RECOVERIES = 2  # refusals in a row before the task stops
# After a Yes: how long a line may wait for the place it acts on to look again
# as the model saw it, before it counts as changed.
ANSWER_SETTLE_S = 1.0


def recoverable(error, mode):
    """The planner hint for a client refusal it may recover from, else None."""
    if not isinstance(error, str) or mode not in ("background", "dry-run"):
        return None
    code = next((code for text, code in WINDOWS_REFUSALS.items() if error.startswith(text)), error.split(":")[0])
    return RECOVERY_HINTS.get(code.strip())


# What the Linux client says when an app hangs, which may be for a second only.
HANGS = ("at-spi: the app does not answer", "bad_command: the app in front does not respond")


def hangs(error, cmd):
    """The feedback for a line in an app that did not answer in time, else None."""
    if not isinstance(error, str) or not error.startswith(HANGS):
        return None
    return (
        f"{cmd.as_written} may have run or not, or in part: the app does not answer. "
        "Wait with w MS and look at the screen before you try again."
    )


# What the Linux client refuses in Drive mode, and what the model can do about
# it. Nothing of the line ran, except where `ran_in_part` says so. Anything else
# (the X server is gone, a key that could not be let go) stops the task.
LINUX_NO_ACTION = "that element cannot be used that way. Click it by its position, or type with the keyboard."
LINUX_NO_KEY = "this keyboard cannot type that. Use other keys or characters."
LINUX_DRIVE_REFUSALS = {
    "bad_command: release Shift": "the user holds Shift, Ctrl, Alt, AltGr or Super, which would change what your "
    "keys and clicks do. Wait with w MS and look at the screen before you try again.",
    "off_target_window": "the app of this session is not in front there, and nothing may reach another app. Click a "
    "part of its window that can be seen, use a listed element (press #N, type #N), or ask the user with say to "
    "bring the window back.",
    "bad_command: could not open it": "it did not open. Reach it another way, or tell the user with say.",
    "bad_command: the element has no": LINUX_NO_ACTION,
    "bad_command: the action was refused": LINUX_NO_ACTION,
    "bad_command: focus was refused": LINUX_NO_ACTION,
    "bad_command: the field refused the text": LINUX_NO_ACTION,
    "bad_command: the element takes no text": LINUX_NO_ACTION,
    "bad_command: no free keycode": LINUX_NO_KEY,
    "bad_command: nothing was typed": LINUX_NO_KEY,  # Wayland, before the first letter
    "bad_command: control character in text": LINUX_NO_KEY,  # the same
    "bad_command: this keyboard has no such modifier": LINUX_NO_KEY,
    **{code: RECOVERY_HINTS[code] for code in ("open_not_found", "off_target_app", "element_disabled")},
}


def ran_in_part(error):
    """Whether the Linux client says this only in the middle of a text or a drag."""
    return error.startswith(("off_target_window:", "bad_command: no free keycode"))


def refused_in_drive(error, cmd, session):
    """The feedback for a line the Linux client refused in Drive mode, else None."""
    if not isinstance(error, str) or session.mode != "drive" or session.platform != "linux":
        return None
    hint = next((h for text, h in LINUX_DRIVE_REFUSALS.items() if re.match(re.escape(text) + r"\b", error)), None)
    if hint is None:
        return None
    if ran_in_part(error):
        return f"{cmd.as_written} may have run in part, so look at the screen before you try again: {hint}"
    return f"{cmd.as_written} did not run: {hint}"


# What a client answers when the user broke the line off or stopped the task.
USER_STOPS = {
    "interrupted:": "the user took over",
    "bad_command: interrupted by the user": "the user took over",
    "bad_command: stopped by the user": "the user stopped it",
}


def user_stop(error):
    """The words for a line that the user's own input or a stop ended, else None."""
    return next((why for text, why in USER_STOPS.items() if str(error).startswith(text)), None)


def stop_reason(cmd, error):
    """Why the task ends on this line, in one short line for the user. It does
    not begin with the verb: "type ..." is taken for typed text in the logs."""
    return user_stop(error) or f"the {cmd.verb} line failed: {' '.join(redact(str(error)).split())}"[:200]


def in_parts(cmd):
    """The Windows app sends these as several messages and looks for another
    window over the point before each, so a refused one may be half done. A
    text with a Return or Tab in it may be sent the same way."""
    return (
        cmd.verb in ("click", "double", "drag")
        or (cmd.verb == "scroll" and cmd.args["dx"] and cmd.args["dy"])
        or (cmd.verb == "type" and any(c in cmd.args["text"] for c in "\n\r\t"))
    )


def covered(error, cmd, session):
    """The feedback for a Background line the Windows app refused because
    another window is in front there, else None. Not for a drag, which may have
    let go in the wrong place. The Mac app says "off_target_window: ..." for other causes."""
    if error != "off_target_window" or session.mode != "background" or session.platform != "windows":
        return None
    if cmd.verb == "drag":
        return None
    instead = (
        "Use a listed element (press #N, type #N) where there is one: that works behind other windows. "
        "If there is none, ask the user with say to bring the window back."
    )
    if in_parts(cmd):
        return (
            f"{cmd.as_written} was refused: another window is over that place. It may have been partly done, so look at "
            f"the new screenshot before you try again. {instead}"
        )
    return (
        f"{cmd.as_written} did not run: another window is in front there, or the app's window is minimized. {instead}"
    )


def held_back(error, session, frame):
    """A line that did not run because the client holds its pictures: the brain
    kept it, or the client refused it while the window was out of view."""
    return isinstance(error, str) and (
        error.startswith("held:")
        or (error in ("stale_target", "off_target_window") and session.frame_hold(frame) is not None)
    )


def client_to_session(at, frame):
    """A client-clock time on the session clock, offset by the newest frame
    (its client timestamp vs when it reached the brain; on loopback the
    upload time, a few ms, is the error). None without both."""
    client_ts = frame.meta.get("client_ts") if frame is not None else None
    if not isinstance(at, (int, float)) or not isinstance(client_ts, (int, float)):
        return None
    return at + (frame.t - client_ts)


class SessionBrain(Brain):
    recording: Recording | None = None
    _recoveries = 0
    stops_on_failed_line = False  # _dispatch below stops or recovers on each line

    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.held = self.executor.s.held  # the session's: a later run sees what is still down
        if isinstance(self.executor, WireSink):
            self.executor.asked_on = lambda: self._asked_frame
            self.executor.stopping = self._stopping
            self.executor.releasing = lambda: self._releasing

    def _failed(self, what, event, exc):
        """Also in brain.log: this brain prints nothing."""
        from .session import log

        super()._failed(what, event, exc)
        log(f"{what}: {redact(''.join(traceback.format_exception(exc)))}")

    def held_keys(self):
        """Also the keys the client says are down (client.state `held`): after
        a reconnect either side can miss one."""
        return super().held_keys() | {_reported_name(k) for k in _reported_held(self.executor.s)} - {"mouse"}

    def frontmost_app(self):
        """The client's last report (client.state); None in Private mode when
        another app is in front, or before the first report."""
        name = self.executor.s.state.get("frontmost_app")
        return name if isinstance(name, str) else None

    def notes_app(self):
        """The target app when the session has one (input goes only there),
        else the app the client reports in front."""
        return self.executor.s.target_app or self.frontmost_app()

    async def _dispatch(self, cmd, timing, frame):
        declined = self._declined is not None and not self._releasing
        if cmd.verb in ("point", "pu") or declined or self.refuses(cmd):
            # Not sent to the client as a line: the pointer lane returns lines,
            # and each one comes back through this method (cmd id, client ack);
            # a question goes out as confirm.request. Guide mode refuses acting
            # lines before they get a command id.
            return await Brain._dispatch(self, cmd, timing, frame)
        s = self.executor.s
        if self._stopping():
            return
        if self.refuses_draw(cmd, timing):
            return  # not drawable on this client: no command id, the run goes on
        if self.refuses_long_type(cmd, timing):
            return  # too long for Windows Drive: no command id, the model splits it next turn
        if not s.local:
            sync_held(self.executor.held, _reported_held(s))
        s.serial += 1
        s.cmd_id = f"c_{s.serial:012d}"
        await super()._dispatch(cmd, timing, frame)
        timing.extra["cmd_id"] = s.cmd_id
        await self.report(timing)
        if timing.extra.get("skipped"):
            # A stop landed before it was sent: the stop or interrupt already
            # in force decides what happens next.
            return
        error = timing.extra.get("error")
        if error and (cmd.verb in draw.ALL_DRAW_VERBS or cmd.verb in READS_ITS_FRAME):
            # A drawing the client could not show (drawing paused), or an
            # inspect the client failed: the model gets the feedback line,
            # nothing was acted on, the run goes on. Interrupting here dropped
            # the turn's `done` (public #938).
            return
        if error:
            self._done_summary = None
            self._refused_turn = True
            self.interrupt("command rejected")
            if user_stop(error):
                self.killswitch.trigger(stop_reason(cmd, error))
            elif held_back(error, s, frame):
                pass  # the next turn waits for the pictures, at most frames_held_max_s
            elif error == "stale_target":
                if not await s.ring.wait_for(lambda f: f.seq > frame.seq, 5):
                    self.killswitch.trigger("no fresh frame")
            elif (why := covered(error, cmd, s)) and self._recoveries < MAX_RECOVERIES:
                self._recoveries += 1
                self.feedback.append(why)
                self._refused_may_have_run = in_parts(cmd)
                seen = s.ring.newest()
                if in_parts(cmd) and not await s.ring.wait_for(lambda f: f.seq > seen.seq, 5):
                    self.killswitch.trigger("no fresh frame")
            elif (why := hangs(error, cmd)) and self._recoveries < MAX_RECOVERIES:
                self._recoveries += 1
                self.feedback.append(why)
                self._refused_may_have_run = True
            elif (why := refused_in_drive(error, cmd, s)) and self._recoveries < MAX_RECOVERIES:
                self._recoveries += 1
                self.feedback.append(why)
                self._refused_may_have_run = ran_in_part(error)
            elif (hint := recoverable(error, s.mode)) and self._recoveries < MAX_RECOVERIES:
                # The client refused the line and posted nothing: tell the
                # planner why and let it try another way on the next turn.
                self._recoveries += 1
                self.feedback.append(f"{cmd.as_written} did not run ({error.split(':')[0]}): {hint}")
            elif error == NO_ACKNOWLEDGEMENT:
                self.killswitch.trigger("the app did not answer, so the last line may have run")
            else:
                self.killswitch.trigger(stop_reason(cmd, error))
        elif cmd.verb == "note":
            await s.publish_tasks()
        elif cmd.verb in MUTATING:
            self._recoveries = 0
            if self.recording is not None:
                hit = None
                if cmd.verb in COORD_VERBS:
                    x, y = ("x1", "y1") if cmd.verb == "drag" else ("x", "y")
                    hit = self._hit(cmd.args[x], cmd.args[y])
                self.recording.acknowledge(cmd, hit[1] if hit else None)

    def refuses_long_type(self, cmd, timing) -> bool:
        """A Windows Drive `type` line over WINDOWS_DRIVE_TYPE_CHARS is refused
        before it gets a command id. The rest of the turn is skipped (a Return
        after it must not submit half a text) and the model is told to split
        the line; refused too often in a row, the task stops, as for a client
        refusal."""
        s = self.executor.s
        why = type_too_long(cmd, s.mode, s.platform)
        if why is None:
            return False
        timing.dispatched_t = self.clock.now()
        timing.extra["refused"] = True
        self.confirmed.append(f"type ({len(cmd.args['text'])} characters) (refused: too long for Windows Drive)")
        self.print(f"  REFUSED type of {len(cmd.args['text'])} characters: over {WINDOWS_DRIVE_TYPE_CHARS}")
        self._log("type_too_long", chars=len(cmd.args["text"]))
        self._finish_timing(timing)
        self._done_summary = None
        self._refused_turn = True
        self.interrupt("command rejected")
        if self._recoveries < MAX_RECOVERIES:
            self._recoveries += 1
            self.feedback.append(why)
        else:
            self.killswitch.trigger("the model kept writing texts too long for one type line")
        return True

    async def report(self, timing):
        cmd_id = timing.extra.get("cmd_id")
        if cmd_id is None:
            # Refused in the brain before it got a command id (a system
            # shortcut in Background mode, guide mode): the client never ran
            # it, so there is nothing to time.
            # Outside dry-run such a line still gets an app-response watcher,
            # and report_updates used to crash the task here (public #1226).
            return
        c = timing.clocks()
        await self.executor.s.emit(
            "clock.report",
            cmd_id=cmd_id,
            obs=c["observation"],
            net=c["transport"],
            inf=c["inference"],
            line=c["line"],
            disp=c["dispatch"],
            app=c["app_response"],
            fb=c["feedback"],
        )

    async def report_updates(self):
        """Re-send clocks that gained app response or feedback since."""
        for t in self.timings:
            if t.app_response_t is not None and t.extra.get("reported") != (
                t.app_response_t,
                t.feedback_t,
            ):
                await self.report(t)
                t.extra["reported"] = (t.app_response_t, t.feedback_t)

    async def _turn(self, turn):
        result = await super()._turn(turn)
        await self.report_updates()
        return result

    async def run(self, task):
        try:
            result = await super().run(task)
        finally:
            if self.cfg.ask_early:
                from .session import log

                log(
                    "asked early: {sent} requests, {kept} kept, {dropped} dropped (a vendor can bill those too), "
                    "{saved_ms:.0f} ms saved".format(**self.early)
                )
        await self.report_updates()
        return result

    async def raw(self, lines):
        frame = self.ring.newest()
        if not frame or not lines:
            raise ValueError("need a frame and at least one command")
        frame.keep_picture()
        # The table read for this frame, as a planner turn waits for it
        # (BrainLoop._turn): the client sends it just after the frame.
        table = await self.elements.wait_for(frame.seq, frame.width, frame.height) if self.elements else None
        commands = [parse_line(line, width=frame.width, height=frame.height, elements=table) for line in lines]
        if any(not isinstance(c, Command) or "\n" in line or "\r" in line for c, line in zip(commands, lines)):
            raise ValueError("invalid command batch")
        self.task = "Direct commands"
        self.table = table
        self._declined = None
        with self.acting():
            try:
                for i, cmd in enumerate(commands, 1):
                    t = self.clock.now()
                    await self._dispatch(cmd, ActionTiming(1, i, cmd.raw, frame.t, t, t, t, t), frame)
                    last = self.timings[-1].extra
                    if self.interrupted.is_set() or self._declined is not None or last.get("refused"):
                        break
            finally:
                # MCP act, Live act and Insert end here, and the caller then goes
                # back to Listening: never leave the mouse button down.
                await self._let_go_bounded("direct commands ended")
        return self.confirmed

    async def _release_after_stalled_move(self):
        """The move back stalled: send `release mouse` without waiting for
        its acknowledgement. The client runs lines in order, so the button
        goes up after the move, where it went down."""
        s = self.executor.s
        frame = self.ring.newest()
        if s.local or frame is None:
            return
        s.serial += 1
        s.cmd_id = f"c_{s.serial:012d}"
        item = dict(cmd_id=s.cmd_id, line="release mouse", seq=frame.seq, frame_seq=frame.seq, mode=s.mode)
        await s.emit("computer.commands", cmds=[item])
