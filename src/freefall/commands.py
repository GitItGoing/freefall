"""Line-command grammar, incremental parser and validation.

One command per line; a line is executed as soon as its newline arrives. The
planner is taught the short form (lowercase only):

    c X Y    c X Y r    c X Y m    c X Y 2    c #N      (click: right, middle,
                         double; press or focus element N)
    t TEXT              (types all of TEXT up to the end of the line, exactly
                         as written: no quotes, no escapes)
    p return    p ctrls    p ctrlshiftt    p ctrl+s     (press)
    m X Y    d X Y X Y    s X Y DX DY                   (move, drag, scroll)
    h KEY    u KEY    h mouse    u mouse                (hold, release)
    o NAME    w MS    i X Y W H    n TEXT               (open, wait, inspect,
                         note; say TEXT and done TEXT need no quotes either)

Each short line is turned into its long line below, which is what goes to the
client; `Command.source` keeps the short one. The long form works too:

    move X Y            click X Y [left|right|middle] [xN]     double X Y
    drag X1 Y1 X2 Y2    scroll X Y DX DY                        type "text"
    press KEY[+KEY]     hold KEY | release KEY                  wait MS
    hold mouse [left|right|middle] | release mouse
    inspect X Y W H     say "short spoken reply"                done "summary"
    task add "..." | task activate ID | task done ID | note "..."
    pu(question)        (prompt user: a yes/no question the user answers before
                         the lines after it run; never sent as a line)
    point "Click the Apply button"   (hand one mouse step to the pointer lane)
    open "Safari" | open "Downloads" | open "https://..."
                        (open or bring forward an app, or open a folder, a path
                         or a link of any scheme; the client resolves it)
    copy X Y W H        (copy that part of the screenshot to the clipboard as
                         an image; the brain crops the frame, the client only
                         puts the picture on the clipboard)
    press #N | click #N  type #N "text"  focus #N   (act on element N of the
                                                     accessibility table)
    point X Y ["label"] | point #N ["label"]        (Guide: show, never act)
    circle X Y R    arrow X1 Y1 X2 Y2    highlight X Y W H    clear
    box, ellipse, line, stroke, step, label, card, text, pen, marker, erase,
    answer                                          (drawings and the answer
                                                     card on the overlay, see
                                                     draw.py; an `ink ` prefix
                                                     is accepted)

Coordinates are screenshot pixels. Element lines are valid only when the
parser has the element table the model was shown (`elements=`); the id must
be in it. They carry no coordinates: the client acts on the element itself. The parser is lenient with what models
actually write: bullets, numbering, backticks, code fences, commas between
numbers, `click(10, 20)` and smart quotes are accepted. Prose lines that do
not start with a verb are ignored (kept in `LineParser.prose`). A reasoning
model's inline thinking (`<think>` to `</think>`) is skipped whole: the lines
written inside it never run.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field
from typing import Any, Union

from . import draw
from .act.keys import ALIASES, MODIFIERS, normalize_key, parse_combo
from .typed_text import remember as remember_typed

# Every drawing verb (draw.py); the `ink ` prefix takes any of them.
INK_VERBS = draw.DRAW_VERBS
VERBS = {
    "move",
    "click",
    "double",
    "drag",
    "scroll",
    "type",
    "press",
    "hold",
    "release",
    "wait",
    "inspect",
    "say",
    "done",
    "task",
    "note",
    "point",
    "focus",
    "open",
    "ink",
    "copy",
    "pu",
} | INK_VERBS
VERB_ALIASES = {
    "doubleclick": "double",
    "double_click": "double",
    "dblclick": "double",
    "rightclick": "click",
    "right_click": "click",
    "mouse_move": "move",
    "hover": "move",
    "key": "press",
    "hotkey": "press",
    "keypress": "press",
    "sleep": "wait",
    "finish": "done",
    "write": "type",
} | draw.DRAW_ALIASES
# Commands that change the outside world (used by timing).
# Element commands (internal verbs; the wire line is `press #N`, `type #N "..."`,
# `focus #N`). They act on an accessibility element by its id in the table.
ELEMENT_VERBS = {"el_press", "el_type", "el_focus"}
MUTATING = {"click", "double", "drag", "type", "press", "hold", "scroll", "open", "copy"} | ELEMENT_VERBS
POINTER = {"move", "click", "double", "drag", "scroll", "inspect"}
# Rectangles of the screenshot: X Y W H.
RECT_VERBS = {"inspect", "highlight", "copy"}
# Guide mode shows, it never acts: `point X Y` (point_at), `point #N`
# (el_point), drawings and the answer card only draw on the client's overlay.
SHOW_VERBS = {"point_at", "el_point"} | draw.ALL_DRAW_VERBS
# Element-id lines the client resolves in its table (acting or not).
ELEMENT_REF_VERBS = ELEMENT_VERBS | {"el_point"} | draw.ELEMENT_DRAW_VERBS
# Lines with screenshot coordinates (grid conversion, stale checks).
COORD_VERBS = POINTER | {"point_at", "circle", "arrow", "highlight", "copy"}
# Everything Guide mode lets through. Anything else (including `open`) is
# refused in code (brain and client), so a verb added later is refused until
# it is listed here.
GUIDE_VERBS = {"say", "done", "note", "task", "wait", "inspect"} | SHOW_VERBS
STRING_VERBS = {"type", "say", "done", "note", "point", "open"}
MAX_WAIT_MS = 10_000
MIN_COPY_PX = 8  # copy X Y W H: smaller than this is a slip, not a picture
MAX_TYPE_CHARS = 2_000
MAX_POINT_CHARS = 200
MAX_OPEN_CHARS = 8_192
MAX_LABEL_CHARS = 120
MAX_ELEMENT_ID = 100_000
_ELEMENT = re.compile(r"#(\d{1,6})\b(.*)$", re.S)


def quote(text: str) -> str:
    """Double-quoted, with the escapes `_unquote` (and the Swift parser) read."""
    s = text.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n").replace("\t", "\\t")
    return f'"{s}"'


NAME_KEYS = ("title", "label", "placeholder", "help", "id")


def element_name(el: dict) -> str:
    """The element's visible name: title, label, placeholder, help (tooltip),
    then id."""
    for k in NAME_KEYS:
        v = el.get(k)
        if isinstance(v, str) and v.strip():
            return v.strip()
    return ""


def element_role(el: dict) -> str:
    """AXButton -> button, AXTextField -> textfield."""
    r = str(el.get("role") or "")
    return (r[2:] if r.startswith("AX") else r).lower() or "element"


def element_dialog(el: dict) -> str:
    """The title and text of the dialog, sheet or alert the element
    sits in (`Delete "Report 12"? This cannot be undone.`), or ""."""
    d = el.get("dialog")
    return d.strip() if isinstance(d, str) else ""


def command_element(cmd: "Command") -> dict | None:
    return cmd.args.get("element") if cmd.verb in ELEMENT_REF_VERBS else None


@dataclass
class Command:
    verb: str
    args: dict[str, Any]
    raw: str
    index: int = 0
    # The line as the model wrote it, when `raw` was rewritten (coordinates
    # converted from the model's grid). Shown back to that model.
    source: str | None = None

    def summary(self) -> str:
        return self.raw

    @property
    def as_written(self) -> str:
        return self.source or self.raw


@dataclass
class Rejected:
    raw: str
    reason: str
    index: int = 0


Parsed = Union[Command, Rejected]

# Short names of verbs with plain arguments; t, o and n take text (_text_line).
SHORT_VERBS = {
    "c": "click",
    "p": "press",
    "m": "move",
    "d": "drag",
    "s": "scroll",
    "h": "hold",
    "u": "release",
    "w": "wait",
    "i": "inspect",
}
_SHORT_NEEDS = {
    "m": (2, "m needs X Y"),
    "d": (4, "d needs X Y X Y"),
    "s": (4, "s needs X Y DX DY"),
    "w": (1, "w needs MS"),
    "i": (4, "i needs X Y W H"),
}
_CLICK_OPTIONS = {"l": "left", "r": "right", "m": "middle", "1": "x1", "2": "x2", "3": "x3"}
_SHORT_TEXT = re.compile(r"([ton])(?:[ \t](.*))?$", re.S)
# Verbs whose options may arrive in the brackets of a grammar: `click 5 6 [left]`.
_BRACKET_VERBS = POINTER | {"press", "hold", "release", "wait", "copy"}
_BRACKETS = re.compile(r"\[([^\[\]]+)\]")
# Text elements: `c #N` puts the cursor there. Pressing one can run the
# field's own action (Linux), which may submit it.
_TEXT_ROLES = {
    "textfield",
    "textarea",
    "searchfield",
    "securetextfield",
    "field",
    "document",
    "terminal",
    "password",
    "password text",
}
_MODIFIER_NAMES = sorted(MODIFIERS | {k for k, v in ALIASES.items() if v in MODIFIERS}, key=len, reverse=True)

_PREFIX = re.compile(r"^\s*(?:[-*•>]+\s*|\d+[.)]\s+|`+)?")
_NUM = r"-?\d+(?:\.\d+)?"
_SMART = str.maketrans({"“": '"', "”": '"', "„": '"', "‘": "'", "’": "'"})
# In plain double quotes already: the curly ones inside are part of the text.
_PLAIN_QUOTES = re.compile(r"""[^"'“”„‘’]*".*"[`\s]*$""", re.S)


def _unquote(text: str) -> str:
    s = text.strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in "\"'":
        s = s[1:-1]
        out, i = [], 0
        while i < len(s):
            ch = s[i]
            if ch == "\\" and i + 1 < len(s):
                nxt = s[i + 1]
                out.append({"n": "\n", "t": "\t", '"': '"', "'": "'", "\\": "\\"}.get(nxt, "\\" + nxt))
                i += 2
                continue
            out.append(ch)
            i += 1
        return "".join(out)
    return s


def _unterminated_quote(text: str) -> bool:
    """True when `text` opens a quote that never closes (a cut-off line)."""
    s = text.strip()
    if not s or s[0] not in "\"'":
        return False
    i = 1
    while i < len(s):
        if s[i] == "\\":
            i += 2
            continue
        if s[i] == s[0]:
            return False
        i += 1
    return True


_WINDOWS_PATH = re.compile(r"[A-Za-z]:\\|~\\|\\\\")


def _path(rest: str) -> str | None:
    """A Windows path after `open`, whose backslashes are not escapes
    (`"C:\\new"` has no line break in it), or None for any other text."""
    s = rest.strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in "\"'":
        s = s[1:-1]
    if not _WINDOWS_PATH.match(s):
        return None
    if s.startswith("\\\\") and not s.startswith("\\\\\\\\"):
        return s  # \\\\server\\share, written without escapes
    return s.replace("\\\\", "\\")


# pu(question), also behind a bullet or a number, in backticks or with a
# space before the bracket.
_PU = re.compile(r"pu\s*\((.*)$", re.I | re.S)


def _question(line: str, index: int) -> Parsed | None:
    """`pu(question)`: everything between the first "(" and the last ")",
    word for word. A missing last ")" is accepted. None: another line."""
    raw = _PREFIX.sub("", line.strip(), count=1).rstrip("`").strip()
    m = _PU.match(raw)
    if not m:
        return None
    text = m.group(1).rstrip("; \t")
    end = text.rfind(")")
    # Text after the last ")" belongs to the question only when that ")"
    # closes a bracket inside it: `pu(Send it (to all) now?`.
    if end >= 0 and (end == len(text) - 1 or text.count(")") > text.count("(")):
        text = text[:end]
    text = "".join(c if c.isprintable() else " " for c in text).strip()
    close = {'"': '"', "'": "'", "“": "”", "‘": "’"}.get(text[:1])
    if close and len(text) >= 2 and text.find(close, 1) == len(text) - 1:
        text = text[1:-1].strip()
    if not text:
        return Rejected(raw=raw, reason="pu needs a question: pu(question)", index=index)
    canonical = f"pu({text})"
    return Command("pu", {"text": text}, canonical, index, source=raw if raw != canonical else None)


def _clean(line: str) -> str:
    s = (line if _PLAIN_QUOTES.match(line) else line.translate(_SMART)).strip()
    s = _PREFIX.sub("", s, count=1)
    s = s.rstrip("`").strip()
    # click(10, 20) / click 10,20 -> click 10 20
    s = re.sub(r"^([A-Za-z_]+)\((.*)\)\s*;?$", r"\1 \2", s)
    return s


def _text_line(line: str, index: int) -> Parsed | None:
    """`t TEXT`, `o NAME`, `n TEXT`: the text is taken as written. None: another line."""
    body = _PREFIX.sub("", line, count=1).removesuffix("\r")
    if line.lstrip().startswith("`"):
        body = body.rstrip("`")
    m = _SHORT_TEXT.match(body)
    if not m:
        return None
    name, text = m.group(1), m.group(2) or ""
    if name == "t":
        if not text:
            return Rejected(raw=body, reason="t needs text: t TEXT", index=index)
        remember_typed(text)  # written down only as its length (typed_text.py)
        if len(text) > MAX_TYPE_CHARS:
            reason = f"text longer than {MAX_TYPE_CHARS} characters; split it over several t lines"
            return Rejected(raw=f"t ({len(text)} characters)", reason=reason, index=index)
        return Command("type", {"text": text}, f"type {quote(text)}", index, source=body)
    text = text.strip()
    if not text:
        return None
    if name == "n":
        return Command("note", {"text": text}, f"note {quote(text)}", index, source=body)
    if len(text) > 2 and text[0] == text[-1] and text[0] in "\"'":
        text = _path(text) or _unquote(text)  # quoted out of habit: no name is
    if not (len(text) <= MAX_OPEN_CHARS and text.isprintable()):
        reason = f"o needs an app, folder, path or link (1-{MAX_OPEN_CHARS} printable chars)"
        return Rejected(raw=body, reason=reason, index=index)
    return Command("open", {"text": text}, f"open {quote(text)}", index, source=body)


def _glued(keys: str) -> list[str] | None:
    """`ctrlshiftt` -> ctrl, shift, t: a key of that name first (`delete`,
    `end`), then modifier names off the front while a key is left."""
    if normalize_key(keys):
        return [keys]
    for name in _MODIFIER_NAMES:
        if keys.startswith(name) and (rest := _glued(keys[len(name) :])):
            return [name, *rest]
    return None


def _combo(rest: str) -> str | None:
    """The keys of `p KEYS` (`ctrls`, `ctrl+s`, `ctrl + s`, `ctrl s`) as
    KEY+KEY, by the names every client knows (Windows has no `del`)."""
    text = rest.lower()
    joined = "".join(text.split())
    keys = parse_combo(joined) or (_glued(joined) if len(joined) == len(text) else None)
    if keys is None:
        parts = [_glued(p) for p in re.split(r"[\s+]+", text)]
        keys = [k for part in parts for k in part] if all(parts) else []
        if not keys or any(normalize_key(k) not in MODIFIERS for k in keys[:-1]):
            return None
    # A backtick at the end of a line is read as the end of `code`.
    return "+".join(normalize_key(k) for k in keys).replace("`", "backtick")


def _long_line(line: str, elements) -> str | Rejected | None:
    """The long line that a short line, or a line with its options still in
    brackets, stands for. None: neither (prose, or a long line as it is)."""
    s = _clean(line)
    m = re.match(r"([A-Za-z_]+)\s+(.+)$", s)
    if not m:
        return None
    word, rest = m.groups()
    verb = SHORT_VERBS.get(word)
    if (verb or VERB_ALIASES.get(word.lower(), word.lower())) not in _BRACKET_VERBS:
        return None
    # `[left|right|middle]` and `[xN]` were copied, not chosen: the default.
    plain = _BRACKETS.sub(lambda b: "" if "|" in b[1] or b[1].lower() == "xn" else b[1], rest)
    if verb is None:
        return f"{word} {plain}" if plain != rest else None
    rest = plain.strip()
    tokens = [t for t in re.split(r"[\s,]+", rest) if t]
    if not tokens:
        return None

    def bad(reason: str) -> Rejected:
        return Rejected(raw=s, reason=reason)

    if word == "p":
        if line.rstrip().endswith("`") and not line.lstrip().startswith("`"):
            rest += "backtick"  # the key, which _clean took for the end of `code`
        if keys := _combo(rest):
            return f"press {keys}"
        # Several words that start with no key are prose.
        return bad(f"unknown key in {rest!r}") if len(tokens) == 1 or _glued(tokens[0].lower()) else None
    if word in "hu":
        if len(tokens) == 1 or (tokens[0].lower() == "mouse" and len(tokens) == 2):
            return " ".join([verb, normalize_key(tokens[0]) or tokens[0], *tokens[1:]])
        return bad(f"{word} takes one key") if normalize_key(tokens[0]) else None
    if word == "c" and (el := _ELEMENT.match(rest)):
        found = elements.get(int(el.group(1))) if elements is not None else None
        text_field = isinstance(found, dict) and element_role(found) in _TEXT_ROLES
        return f"{'focus' if text_field else 'press'} {rest}"
    if not re.match(_NUM, tokens[0]):
        return None
    if word == "c":
        options = [_CLICK_OPTIONS.get(t.lower(), t) for t in tokens[2:]]
        if options == ["x2"]:
            return f"double {tokens[0]} {tokens[1]}"
        return " ".join(["click", *tokens[:2], *options])
    count, needs = _SHORT_NEEDS[word]
    return f"{verb} {rest}" if len(tokens) == count else bad(needs)


def _nums(tokens: list[str], n: int) -> list[int] | None:
    if len(tokens) < n:
        return None
    out = []
    for t in tokens[:n]:
        if not re.fullmatch(_NUM, t):
            return None
        value = float(t)
        if not -(2**31) <= value <= 2**31 - 1:
            return None
        out.append(round(value))
    return out


def _label(tail: str) -> str | None:
    """An optional quoted label after a point: "" when absent, None when the
    tail is not one short quoted string."""
    tail = tail.strip()
    if tail.startswith(":"):
        tail = tail[1:].strip()
    if not tail:
        return ""
    if not (len(tail) >= 2 and tail[0] in "\"'" and tail[-1] == tail[0]):
        return None
    text = " ".join(_unquote(tail).split())
    if len(text) > MAX_LABEL_CHARS or not text.isprintable():
        return None
    return text


def _element_line(verb: str, verb_raw: str, verb_word: str, rest: str, raw: str, index: int, elements) -> Parsed | None:
    """`press #N`, `click #N`, `type #N "text"`, `focus #N`, `point #N "label"`."""

    def bad(reason: str) -> Rejected:
        return Rejected(raw=raw, reason=reason, index=index)

    m = _ELEMENT.match(rest)
    if not m:
        return None if verb_word[0].isupper() else bad(f"{verb} needs #N (an element id from the table)")
    n, tail = int(m.group(1)), m.group(2).strip()
    if not 1 <= n <= MAX_ELEMENT_ID:
        return bad(f"no element #{n} in the table")
    text = None
    label = None
    if verb == "point":
        label = _label(tail)
        if label is None:
            return bad('point #N takes an optional quoted label: point #N "label"')
        kind = "el_point"
    elif verb in {"press", "click"}:
        if verb_raw in {"rightclick", "right_click"} or tail:
            return bad("press #N takes no options; use coordinates for right or multiple clicks")
        kind = "el_press"
    elif verb == "focus":
        if tail:
            return bad("focus #N takes no options")
        kind = "el_focus"
    else:
        if tail.startswith(":"):
            tail = tail[1:].strip()
        if not (len(tail) >= 2 and tail[0] in "\"'" and tail[-1] == tail[0]):
            return bad('type #N needs quoted text: type #N "text"')
        text = _unquote(tail)
        if not text:
            return bad("type needs text")
        if len(text) > MAX_TYPE_CHARS:
            return bad(f"type text longer than {MAX_TYPE_CHARS} chars")
        kind = "el_type"
    if elements is None:
        return bad("no element table this turn; use coordinates")
    el = elements.get(n)
    if not isinstance(el, dict):
        return bad(f"no element #{n} in the table")
    if kind not in {"el_focus", "el_point"} and el.get("enabled") is False:
        return bad(f"element #{n} is disabled")
    args: dict[str, Any] = {"el": n, "element": el, "table": getattr(elements, "table", None)}
    if kind == "el_point":
        args["label"] = label or element_name(el)[:MAX_LABEL_CHARS]
        line = f"point #{n}" + (f" {quote(label)}" if label else "")
    elif text is None:
        line = f"{'focus' if kind == 'el_focus' else 'press'} #{n}"
    else:
        args["text"] = text
        # Written down only as its length (typed_text.py).
        remember_typed(text, "password" if "secure" in element_role(el) else "text")
        line = f"type #{n} {quote(text)}"
    return Command(kind, args, line, index, source=raw if raw != line else None)


def parse_line(
    line: str, *, width: int | None = None, height: int | None = None, index: int = 0, elements=None
) -> Parsed | None:
    """Parse one line. Returns None for blank lines and prose.

    `elements`: the element table the model was shown this turn (anything
    with `.get(n) -> dict`, optionally `.table` for its id). Without it,
    element lines are rejected so the model falls back to coordinates.
    """
    if (question := _question(line, index)) is not None:
        return question
    if (text_line := _text_line(line, index)) is not None:
        return text_line
    if (long := _long_line(line, elements)) is not None:
        p = long
        if isinstance(long, str):
            p = parse_line(long, width=width, height=height, index=index, elements=elements)
        written = _clean(line)
        if isinstance(p, Rejected):
            return Rejected(raw=written, reason=p.reason, index=index)
        if isinstance(p, Command) and p.raw != written:
            p.source = written
        return p
    s = _clean(line)
    if not s or s.startswith("#") or s.startswith("//"):
        return None
    m = re.match(r"([A-Za-z_]+)\b(.*)$", s)
    if not m:
        return None
    verb = m.group(1).lower()
    rest = m.group(2).strip()
    verb_raw = verb
    verb = VERB_ALIASES.get(verb, verb)
    if verb not in VERBS:
        return None
    if verb == "pu":
        # Not a question the parser can read: `pu Really?`, `pu: "Really?"`.
        return Rejected(raw=s, reason="pu needs a question: pu(question)", index=index)
    # A capitalised prose sentence like "Move the mouse to..." has no numbers;
    # treat verb lines that clearly aren't commands as prose, not errors.
    raw = s

    def bad(reason: str) -> Rejected:
        return Rejected(raw=raw, reason=reason, index=index)

    def in_bounds(x: int, y: int) -> bool:
        if width is None or height is None:
            return x >= 0 and y >= 0
        return 0 <= x < width and 0 <= y < height

    verb_word = m.group(1)
    if verb == "ink":
        sub = re.match(r"([A-Za-z_]+)\b(.*)$", rest)
        sub_verb = draw.DRAW_ALIASES.get(sub.group(1).lower(), sub.group(1).lower()) if sub else ""
        if sub_verb not in INK_VERBS:
            return None if verb_word[0].isupper() else bad("ink needs a shape: box, circle, arrow, line, pen, clear...")
        verb, rest = sub_verb, sub.group(2).strip()

    if verb == "focus" or (verb in {"press", "click", "type", "point"} and rest.startswith("#")):
        return _element_line(verb, verb_raw, m.group(1), rest, raw, index, elements)

    if verb == "point" and re.match(_NUM, rest):
        # Guide mode: show a place (the pointer overlay flies there with a label).
        pm = re.match(rf"({_NUM})[\s,]+({_NUM})(.*)$", rest, re.S)
        xy = _nums([pm.group(1), pm.group(2)], 2) if pm else None
        if xy is None:
            return bad('point needs X Y: point X Y "label"')
        if not in_bounds(*xy):
            return bad(f"point {xy[0]},{xy[1]} outside screenshot")
        label = _label(pm.group(3))
        if label is None:
            return bad('point X Y takes an optional quoted label: point X Y "label"')
        return Command("point_at", {"x": xy[0], "y": xy[1], "label": label}, raw, index)

    if verb in INK_VERBS:
        return draw.parse(verb, verb_word, rest, raw, index, in_bounds, (width, height), elements, Command)

    if verb in STRING_VERBS:
        quoted = len(rest) >= 2 and rest[0] in "\"'" and rest[-1] == rest[0]
        if not quoted and m.group(1)[0].isupper():
            return None  # "Type the query into..." is prose, not a command
        if rest.startswith(":"):
            rest = rest[1:].strip()
        if _unterminated_quote(rest):
            return bad("unterminated quoted string")
        text = _unquote(rest)
        if verb in {"type"} and not text:
            return bad("type needs text")
        if verb == "type" and len(text) > MAX_TYPE_CHARS:
            return bad(f"type text longer than {MAX_TYPE_CHARS} chars")
        if verb == "point" and not (text.strip() and len(text) <= MAX_POINT_CHARS and text.isprintable()):
            return bad(f"point needs one short instruction (1-{MAX_POINT_CHARS} printable chars)")
        if verb == "open":
            path = _path(rest)
            if path is not None and path != text:
                text, raw = path, f"open {quote(path)}"
            if not (text.strip() and len(text) <= MAX_OPEN_CHARS and text.isprintable()):
                return bad(f"open needs an app, folder, path or link (1-{MAX_OPEN_CHARS} printable chars)")
        if verb == "type":
            remember_typed(text)  # written down only as its length (typed_text.py)
        return Command(verb, {"text": text}, raw, index)

    tokens = [t for t in re.split(r"[\s,]+", rest) if t]

    if verb in {"move", "double"}:
        xy = _nums(tokens, 2)
        if xy is None:
            return bad(f"{verb} needs X Y") if tokens and re.match(_NUM, tokens[0]) else None
        if not in_bounds(*xy):
            return bad(f"point {xy[0]},{xy[1]} outside screenshot")
        return Command(verb, {"x": xy[0], "y": xy[1]}, raw, index)

    if verb == "click":
        xy = _nums(tokens, 2)
        if xy is None:
            return bad("click needs X Y") if tokens and re.match(_NUM, tokens[0]) else None
        if not in_bounds(*xy):
            return bad(f"point {xy[0]},{xy[1]} outside screenshot")
        button = "right" if verb_raw in {"rightclick", "right_click"} else "left"
        count = 1
        for t in tokens[2:]:
            tl = t.lower()
            if tl in {"left", "right", "middle"}:
                button = tl
            elif re.fullmatch(r"x[1-3]", tl):
                count = int(tl[1:])
            else:
                return bad(f"unknown click option {t!r}")
        if not 1 <= count <= 3:
            return bad("click count must be 1-3")
        return Command("click", {"x": xy[0], "y": xy[1], "button": button, "count": count}, raw, index)

    if verb == "drag":
        v = _nums(tokens, 4)
        if v is None:
            return bad("drag needs X1 Y1 X2 Y2")
        if not (in_bounds(v[0], v[1]) and in_bounds(v[2], v[3])):
            return bad("drag point outside screenshot")
        return Command("drag", {"x1": v[0], "y1": v[1], "x2": v[2], "y2": v[3]}, raw, index)

    if verb == "scroll":
        v = _nums(tokens, 4)
        if v is None:
            return bad("scroll needs X Y DX DY")
        if not in_bounds(v[0], v[1]):
            return bad("scroll point outside screenshot")
        return Command("scroll", {"x": v[0], "y": v[1], "dx": v[2], "dy": v[3]}, raw, index)

    if verb == "inspect":
        v = _nums(tokens, 4)
        if v is None:
            return bad("inspect needs X Y W H")
        if v[2] <= 0 or v[3] <= 0:
            return bad("inspect needs positive W H")
        return Command("inspect", {"x": v[0], "y": v[1], "w": v[2], "h": v[3]}, raw, index)

    if verb == "copy":
        v = _nums(tokens, 4)
        if v is None:
            return bad("copy needs X Y W H")
        if v[2] < MIN_COPY_PX or v[3] < MIN_COPY_PX:
            return bad(f"copy needs W and H of at least {MIN_COPY_PX}")
        if not in_bounds(v[0], v[1]):
            return bad("copy region starts outside screenshot")
        return Command("copy", {"x": v[0], "y": v[1], "w": v[2], "h": v[3]}, raw, index)

    if verb == "press":
        if not tokens:
            return bad("press needs KEY[+KEY]")
        combo = parse_combo(rest.replace(" ", "")) if "+" in rest else parse_combo(tokens[0])
        if combo is None:
            return bad(f"unknown key in {rest!r}")
        return Command("press", {"keys": combo}, raw, index)

    if verb in {"hold", "release"}:
        if not tokens:
            return bad(f"{verb} needs KEY")
        if tokens[0].lower() == "mouse":
            # hold mouse [left|right|middle] / release mouse: press or release a
            # button at the current pointer (pair with move for drags).
            button = tokens[1].lower() if len(tokens) > 1 else "left"
            if button not in {"left", "right", "middle"}:
                return bad(f"unknown mouse button {tokens[1]!r}")
            return Command(verb, {"key": "mouse", "button": button, "modifier": False}, raw, index)
        key = normalize_key(tokens[0])
        if key is None:
            if verb == "release" and tokens[0].lower() == "all":
                return Command("release", {"key": "all"}, raw, index)
            return bad(f"unknown key {tokens[0]!r}")
        return Command(verb, {"key": key, "modifier": key in MODIFIERS}, raw, index)

    if verb == "wait":
        v = _nums(tokens, 1)
        if v is None:
            return bad("wait needs MS")
        if not 0 <= v[0] <= MAX_WAIT_MS:
            return bad(f"wait must be 0-{MAX_WAIT_MS} ms")
        return Command("wait", {"ms": v[0]}, raw, index)

    if verb == "task":
        sub, _, tail = rest.partition(" ")
        sub = sub.lower()
        if sub == "add":
            if _unterminated_quote(tail):
                return bad("unterminated quoted string")
            text = _unquote(tail)
            if not text:
                return bad("task add needs text")
            return Command("task", {"op": "add", "text": text}, raw, index)
        if sub in {"activate", "done"}:
            tid = tail.strip().strip('"')
            if not re.fullmatch(r"[0-9]{1,18}", tid):
                return bad(f"task {sub} needs a numeric ID")
            return Command("task", {"op": sub, "id": int(tid)}, raw, index)
        return bad("task needs add|activate|done")

    return None


# --------------------------------------------------------------- coordinates
# How a model writes X and Y. "pixels": screenshot pixels (the grammar's
# native space). "norm1000": a 0-1000 grid over the screenshot, x then y,
# used by Gemini and Qwen3-VL. Lines in "norm1000" are
# validated on the grid, then converted to the frame's pixels (the whole
# display or the app crop, whichever the frame is) and rewritten, so the
# logs and the client only ever see pixels.
PIXELS, NORM1000 = "pixels", "norm1000"
COORDINATE_SPACES = (PIXELS, NORM1000)
GRID = 1000


def grid_to_px(value: int, size: int) -> int:
    """0-1000 grid -> [0, size - 1] pixels (same rule as Gemini computer use)."""
    v = max(0, min(GRID - 1, value))
    return max(0, min(size - 1, int(v / GRID * size)))


def grid_len_to_px(value: int, size: int) -> int:
    """A width or height on the grid -> pixels, at least 1."""
    return max(1, round(max(0, min(GRID, value)) / GRID * size))


def format_command(cmd: Command) -> str:
    """Canonical line for a pointer command (used after a coordinate change)."""
    if cmd.verb in draw.ALL_DRAW_VERBS:
        return draw.format_line(cmd)
    a = cmd.args
    if cmd.verb in {"move", "double"}:
        return f"{cmd.verb} {a['x']} {a['y']}"
    if cmd.verb == "click":
        tail = f" {a['button']}" + (f" x{a['count']}" if a["count"] > 1 else "")
        return f"click {a['x']} {a['y']}{tail}"
    if cmd.verb == "drag":
        return f"drag {a['x1']} {a['y1']} {a['x2']} {a['y2']}"
    if cmd.verb == "scroll":
        return f"scroll {a['x']} {a['y']} {a['dx']} {a['dy']}"
    if cmd.verb in RECT_VERBS:
        return f"{cmd.verb} {a['x']} {a['y']} {a['w']} {a['h']}"
    if cmd.verb == "point_at":
        return f"point {a['x']} {a['y']}" + (f" {quote(a['label'])}" if a.get("label") else "")
    if cmd.verb == "circle":
        return f"circle {a['x']} {a['y']} {a['r']}"
    if cmd.verb == "arrow":
        return f"arrow {a['x1']} {a['y1']} {a['x2']} {a['y2']}"
    return cmd.raw


def grid_to_frame(cmd: Command, width: int, height: int) -> Parsed:
    """Convert a command written on the 0-1000 grid to frame pixels.

    Points, inspect and highlight sizes are scaled; a circle's radius is
    scaled by the mean of the frame's width and height (the grid stretches
    the two axes differently). Scroll amounts (DX DY) stay as they are, since
    the grammar defines them as an amount to scroll, not a place.
    """
    if cmd.verb in draw.ALL_DRAW_VERBS:
        return draw.to_frame(cmd, width, height)
    if cmd.verb not in COORD_VERBS:
        return cmd
    a = dict(cmd.args)
    for kx, ky in (("x", "y"), ("x1", "y1"), ("x2", "y2")):
        if kx in a:
            a[kx], a[ky] = grid_to_px(a[kx], width), grid_to_px(a[ky], height)
    if cmd.verb in RECT_VERBS:
        a["w"], a["h"] = grid_len_to_px(a["w"], width), grid_len_to_px(a["h"], height)
    if cmd.verb == "circle":
        a["r"] = grid_len_to_px(a["r"], round((width + height) / 2))
    out = Command(cmd.verb, a, cmd.raw, cmd.index, source=cmd.as_written)
    out.raw = format_command(out)
    return out


# A reasoning model's thinking, when the reply text carries it between
# THINK_OPEN and THINK_CLOSE instead of a separate reasoning field: a model
# that writes both tags itself (Qwen3 in thinking mode) on a server that does
# not split the thinking out (vLLM started without a reasoning parser, LM
# Studio when reasoning is not separated), or a host that returns the whole
# output. There the model talks to itself: it drafts lines for later turns,
# writes lines it then decides against, and writes done before anything is
# done. None of that is its reply.
# Not covered: a chat template that puts THINK_OPEN in the prompt (DeepSeek
# R1, QwQ-32B). Such a reply starts inside the thinking and carries only
# THINK_CLOSE; its lines have run by the time that tag arrives, so it is read
# as before.
THINK_OPEN, THINK_CLOSE = "<think>", "</think>"
THINK_UNCLOSED = (
    "the reply ended inside this thinking block, so nothing after it ran. Keep the thinking short, "
    f"close it with {THINK_CLOSE}, then write the command lines"
)


@dataclass
class LineParser:
    """Feed streamed text; get complete, validated commands back immediately.

    `width`/`height` are the frame's pixel size. With `space="norm1000"` the
    model's numbers are read on a 0-1000 grid and converted to that size.
    """

    width: int | None = None
    height: int | None = None
    buffer: str = ""
    count: int = 0
    in_fence: bool = False
    thinking: bool = field(default=False, init=False)  # inside a thinking block (THINK_OPEN): not the reply
    prose: list[str] = field(default_factory=list)
    space: str = PIXELS
    elements: Any = None  # the element table shown to the model this turn

    def __post_init__(self) -> None:
        if self.space not in COORDINATE_SPACES:
            raise ValueError(f"unknown coordinate space {self.space!r}; use one of {COORDINATE_SPACES}")
        if self.space == NORM1000 and not (self.width and self.height and self.width > 0 and self.height > 0):
            # Without the frame size, grid points cannot be converted and
            # would reach the client as if they were pixels.
            raise ValueError(f"{NORM1000} needs the frame width and height, got {self.width}x{self.height}")

    def feed(self, chunk: str) -> list[Parsed]:
        self.buffer += chunk
        out: list[Parsed] = []
        while "\n" in self.buffer:
            line, self.buffer = self.buffer.split("\n", 1)
            out.extend(self._line(line))
        return out

    def flush(self) -> list[Parsed]:
        line, self.buffer = self.buffer, ""
        out = self._line(line) if line.strip() else []
        if self.thinking:
            # The reply ended inside its thinking (cut off at the output
            # limit, or never closed). Nothing of the block ran; the model is
            # told why, like for any other line it cannot use.
            self.thinking = False
            out.append(Rejected(raw=THINK_OPEN, reason=THINK_UNCLOSED, index=self.count))
            self.count += 1
        return out

    def _line(self, line: str) -> list[Parsed]:
        while self.thinking or line.lstrip().startswith(THINK_OPEN):
            # Thinking is skipped whole: not run, not rejected, not prose.
            # Text after the closing tag on the same line is read as a line.
            end = line.find(THINK_CLOSE)
            self.thinking = end < 0
            if self.thinking:
                return []
            line = line[end + len(THINK_CLOSE) :]
        stripped = line.strip()
        if stripped.startswith("```"):
            self.in_fence = not self.in_fence
            rest = stripped.lstrip("`").strip()
            # ```text  -> language tag, ignore; ```click 1 2``` -> command
            if not rest or re.fullmatch(r"[A-Za-z0-9_-]+", rest) and rest.lower() not in VERBS:
                return []
            line = "`" + rest  # still in backticks: `t` does not type the last ones
        if self.space == NORM1000:
            # Validate on the grid (0..1000 inclusive), then convert.
            p = parse_line(line, width=GRID + 1, height=GRID + 1, index=self.count, elements=self.elements)
            if isinstance(p, Command):
                p = grid_to_frame(p, self.width, self.height)
        else:
            p = parse_line(line, width=self.width, height=self.height, index=self.count, elements=self.elements)
        if p is None:
            if stripped:
                self.prose.append(stripped)
            return []
        self.count += 1
        return [p]


def parse_all(
    text: str, *, width: int | None = None, height: int | None = None, space: str = PIXELS, elements=None
) -> list[Parsed]:
    p = LineParser(width=width, height=height, space=space, elements=elements)
    return p.feed(text) + p.flush()


def coordinate_space(provider, override: str | None = None) -> str:
    """The space a planner writes coordinates in: `override` (config) when it
    names a space, else the provider's own `coordinate_space`, else pixels."""
    if override and override != "auto":
        if override not in COORDINATE_SPACES:
            raise ValueError(f"unknown coordinate space {override!r}; use auto or one of {COORDINATE_SPACES}")
        return override
    space = getattr(provider, "coordinate_space", PIXELS)
    return space if space in COORDINATE_SPACES else PIXELS


def model_space(model: str) -> str:
    """Convention by model id, for adapters that serve many vendors' models."""
    model = model.lower()
    # Qwen3-VL, Qwen3.5 and Holo3 (H Company's Qwen3.5 fine-tune, e.g.
    # holo-3.1) point on a 0-1000 grid. Qwen2.5-VL uses pixels.
    name = model.rsplit("/", 1)[-1]
    if re.match(r"(?:qwen3-vl|qwen3\.5|holo-?3(?:\.\d+)?)(?:$|[:-])", name):
        return NORM1000
    return NORM1000 if "gemini" in model else PIXELS
