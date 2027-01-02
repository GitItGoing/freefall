"""The Freefall box (clients/linux/box): what it does with what the user types and
with what the client tells it, without a window. The client and the brain are small
scripts here; the window itself needs a Linux desktop."""

import ast
import importlib.util
import json
import os
import shlex
import subprocess
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
APP_RUN = ROOT / "clients/linux/packaging/AppRun"
posix = pytest.mark.skipif(sys.platform == "win32", reason="the box is for Linux")

spec = importlib.util.spec_from_file_location("freefall_box", ROOT / "clients/linux/box/freefall_box.py")
box = importlib.util.module_from_spec(spec)
sys.modules["freefall_box"] = box  # dataclasses look their module up
spec.loader.exec_module(box)

OPENAI_KEY = "sk-" + "a" * 30
CLAUDE_KEY = "sk-ant-" + "b" * 30


class Desk:
    """A Flow, what it asked for in order, and a window that goes away when told."""

    def __init__(self, recipients=("OpenAI",), key=True):
        self.did, self.now, self.going = [], 100.0, None
        self.flow = box.Flow(
            do=lambda *a: self.did.append(a),
            show=lambda v: self.did.append("shown" if v.shown else "hidden"),
            away=lambda then: setattr(self, "going", then),
            clock=lambda: self.now,
        )
        self.flow.start(key)
        if key:
            self.flow.checked(list(recipients), None)
        self.did.clear()

    def gone(self):
        """The window is off the screen."""
        then, self.going = self.going, None
        then()

    def work(self, text="find a flat"):
        assert self.flow.entered(text)
        self.gone()
        self.did.clear()

    def event(self, kind, **more):
        self.flow.event({"event": kind, **more})

    @property
    def view(self):
        return self.flow.view

    def sent(self):
        return [a[1] for a in self.did if a[0] == "send"]


# --------------------------------------------------------------- starting a task
def test_the_box_is_off_the_screen_before_the_task_starts():
    d = Desk()
    assert d.flow.entered("  find a flat  ")
    assert d.did == ["hidden"] and not d.view.shown, "nothing runs while the box may still be seen"
    d.gone()
    assert d.did == ["hidden", ("run", "find a flat")]


@pytest.mark.parametrize("text", ["", "   ", "\n"])
def test_enter_on_nothing_starts_nothing(text):
    d = Desk()
    assert not d.flow.entered(text) and d.did == [] and d.flow.state == "ready"


def test_a_task_that_is_too_long_stays_in_the_field_and_says_so():
    d = Desk()
    assert not d.flow.entered("x" * (box.MAX_CHARS + 1))
    assert d.view.error and "4001" in d.view.note and d.flow.state == "ready"
    assert d.flow.entered("x" * box.MAX_CHARS)


def test_the_limit_is_the_brains():
    from freefall.server.session import MAX_ADD_CHARS

    assert box.MAX_CHARS == MAX_ADD_CHARS


def test_what_enter_agrees_to_is_shown_from_the_first_letter():
    d = Desk(["OpenAI", "Google"])
    assert d.view.note == ""
    d.flow.typed("f")
    for words in ("mouse and keyboard without asking", "your screen to OpenAI, Google", "Esc twice stops it"):
        assert words in d.view.note
    d.flow.typed("")
    assert d.view.note == ""


def test_enter_is_the_yes_to_both_questions_of_the_client():
    d = Desk()
    d.work()
    d.event("ask", what="drive", text="...")
    d.event("connected", recipients=["OpenAI"], missing_key=None)
    d.event("ask", what="share", text="...")
    assert d.sent() == [{"answer": "yes"}] * 2 and not d.view.shown


def test_another_company_than_the_one_shown_gets_a_no_and_is_shown_next():
    d = Desk(["OpenAI"])
    d.work()
    d.event("ask", what="drive", text="...")
    d.event("connected", recipients=["Google"], missing_key=None)
    d.event("ask", what="share", text="...")
    assert d.sent() == [{"answer": "yes"}, {"answer": "no"}]
    d.event("exit", error="no screen sent: you did not accept")
    assert d.view.shown and "nothing was sent" in d.view.note
    d.flow.typed("find")
    assert "Google" in d.view.note


# ------------------------------------------------------------- while it works
def test_a_pause_brings_the_box_and_what_is_typed_goes_on_with_the_task():
    d = Desk()
    d.work()
    d.event("paused")
    assert d.view.shown and d.view.buttons == ("Stop",)
    assert d.flow.entered("only with a washer")
    assert d.sent() == [], "not before the box is off the screen"
    d.gone()
    assert d.sent() == [{"add": "only with a washer"}] and d.flow.state == "working"


def test_enter_alone_goes_on_after_a_pause():
    d = Desk()
    d.work()
    d.event("paused")
    assert d.flow.entered("")
    d.gone()
    assert d.sent() == [{"add": "Go on with the task."}]


def test_opening_the_box_pauses_first_and_never_covers_a_running_task():
    d = Desk()
    d.work()
    d.flow.opened()
    assert d.did == [("send", {"pause": True})] and not d.view.shown


@pytest.mark.parametrize("button", ["Yes", "No"])
def test_the_models_question_and_its_answer(button):
    d = Desk()
    d.work()
    d.event("question", id=3, text="Did you sign in?")
    assert d.view.shown and d.view.note == "Did you sign in?" and d.view.buttons == ("Yes", "No") and not d.view.typing
    d.flow.closed()
    assert d.view.shown, "Esc does not answer it"
    d.flow.pressed(button)
    assert d.sent() == []
    d.gone()
    assert d.sent() == [{"button": button.lower(), "id": 3}]


def test_only_the_open_question_can_be_over():
    d = Desk()
    d.work()
    d.event("question", id=1, text="one?")
    d.event("question", id=2, text="two?")
    d.event("question_over", id=1)
    assert d.view.shown and d.view.note == "two?"
    d.event("question_over", id=2)
    assert not d.view.shown and d.flow.state == "working"


# --------------------------------------------------------------------- the end
@pytest.mark.parametrize(
    "ended, error, note, is_error",
    [
        ({"said": [], "result": "Three flats.", "stopped": False}, None, "Three flats.", False),
        ({"said": ["a", "b"], "result": None, "stopped": False}, None, "a\nb", False),
        ({"said": [], "result": None, "stopped": False}, None, "Done.", False),
        ({"said": [], "result": "instant: scroll 1 2 0 3 (ok)", "stopped": False}, None, "Done.", False),
        ({"said": [], "result": None, "stopped": True}, "task stopped", "Stopped.", False),
        ({"said": [], "result": None, "stopped": False}, "timed out", "timed out", True),
        (
            {"said": [], "result": None, "stopped": False, "brain_error": "HTTP 429 from x"},
            "task stopped",
            "HTTP 429 from x",
            True,
        ),
        ({"said": [], "result": "Fine.", "stopped": False, "brain_error": "got over it"}, None, "Fine.", False),
        (None, "no graphical session", "no graphical session", True),
    ],
)
def test_how_a_task_ended_is_shown_and_the_next_one_can_start(ended, error, note, is_error):
    d = Desk()
    d.work()
    if ended:
        d.event("ended", **ended)
    d.event("exit", error=error)
    assert (d.view.shown, d.view.note, d.view.error) == (True, note, is_error)
    d.work("the next one")
    assert d.flow.state == "working"
    d.event("exit", error=None)
    assert d.view.note == "Done.", "nothing of the first task is left"


def test_a_client_that_dies_without_a_word_is_an_error_not_a_wait():
    d = Desk()
    d.work()
    d.flow.client_died(-11)
    assert d.view.shown and d.view.error and "-11" in d.view.note and "box.log" in d.view.note
    d.flow.ready("fine")
    d.flow.client_died(0)
    assert d.view.note == "fine", "after a proper end it says nothing more"


def test_the_second_press_of_esc_twice_does_not_hide_the_result():
    d = Desk()
    d.work()
    d.event("exit", error="task stopped")
    d.now += 0.2
    d.flow.closed()
    assert d.view.shown
    d.now += 2
    d.flow.closed()
    assert not d.view.shown
    d.flow.opened()
    assert d.view.shown


# --------------------------------------------------------------------- the key
@pytest.mark.parametrize(
    "key, company",
    [
        (OPENAI_KEY, "OpenAI"),
        (CLAUDE_KEY, "Anthropic"),
        (f"  {CLAUDE_KEY}\n", "Anthropic"),
        ("sk-or-" + "c" * 30, None),
        ("sk-short", None),
        ("", None),
        ("hello there, this is no key", None),
        ("sk-" + "a" * 600, None),
        ("sk-" + "é" * 30, None),
        (OPENAI_KEY + " " + OPENAI_KEY, None),
    ],
)
def test_which_company_a_key_is_from(key, company):
    found = box.vendor_of(key)
    assert (found and found[2]) == company


def test_without_a_key_the_box_asks_for_one_and_never_shows_it():
    d = Desk(key=False)
    assert d.view.secret and "API key" in d.view.note
    assert not d.flow.entered("find a flat")
    assert d.did[-1] == "shown" and d.view.error and d.view.secret
    assert d.flow.entered(CLAUDE_KEY)
    assert d.did[-1] == ("key", "ANTHROPIC_API_KEY", CLAUDE_KEY)
    assert CLAUDE_KEY not in str(d.view)


def test_a_model_without_its_key_asks_for_the_right_one():
    d = Desk()
    d.flow.start(True)
    d.flow.checked(["Anthropic"], "ANTHROPIC_API_KEY")
    assert d.flow.state == "key" and d.view.secret and "a key from Anthropic" in d.view.note
    # A company the box can not take a key for: no loop of asking for another one.
    d.flow.start(True)
    d.flow.checked(["Google"], "GEMINI_API_KEY")
    assert d.flow.state == "broken" and "GEMINI_API_KEY" in d.view.note


def test_a_key_the_company_refuses_is_asked_for_again():
    d = Desk()
    d.work()
    error = "Re-enter the key in Settings > Models. (the model call failed: HTTP 401 from api.openai.com: no)"
    d.event("ended", said=[], result=None, stopped=False, brain_error=error)
    d.event("exit", error="task stopped")
    assert d.flow.state == "key" and d.view.error and "OpenAI did not accept the key" in d.view.note
    assert d.flow.entered(OPENAI_KEY) and d.did[-1] == ("key", "OPENAI_API_KEY", OPENAI_KEY)


def test_a_server_of_ones_own_that_refuses_the_key_is_not_asked_for_an_openai_key():
    d = Desk()
    d.flow.checked(["the server in the config"], None)
    d.work()
    d.event("ended", said=[], result=None, stopped=False, brain_error="HTTP 401 from localhost: no")
    d.event("exit", error="task stopped")
    assert d.flow.state == "ready" and d.view.error and "HTTP 401 from localhost" in d.view.note


def test_a_key_pasted_as_a_task_is_a_key():
    d = Desk()
    d.flow.typed(OPENAI_KEY)
    assert d.view.secret and "OpenAI key" in d.view.note
    assert d.flow.entered(OPENAI_KEY)
    assert d.did[-1][0] == "key" and not any(a[0] == "run" for a in d.did)


def test_the_menu_changes_the_key_and_esc_goes_back():
    d = Desk()
    d.flow.pressed("Change API key")
    assert d.view.secret and not d.view.error
    d.flow.closed()
    assert d.flow.state == "ready" and d.view.shown and not d.view.secret
    d.work()
    d.flow.pressed("Change API key")
    assert d.flow.state == "working", "not in a task"


# ---------------------------------------------------------------- the programs
def script(path: Path, body: str) -> str:
    path.write_text("#!/bin/sh\n" + body)
    path.chmod(0o755)
    return str(path)


class Running:
    """Programs with scripts for the brain and the client, and its own queue for
    what the window's thread would do."""

    def __init__(self, tmp_path, brain, client, **env):
        self.queue = []
        self.programs = box.Programs(
            script(tmp_path / "AppRun", brain),
            script(tmp_path / "client", client),
            lambda f, *a: self.queue.append((f, a)),
            {"PATH": os.environ["PATH"], "HOME": str(tmp_path), **env},
        )
        self.views = []
        self.flow = self.programs.flow = box.Flow(do=self.programs.do, show=self.views.append, away=lambda then: then())

    def until(self, state):
        end = time.monotonic() + 20
        while self.flow.state != state:
            assert time.monotonic() < end, (self.flow.state, self.flow.view)
            while self.queue:
                f, a = self.queue.pop(0)
                f(*a)
            time.sleep(0.01)


BRAIN = (
    'echo "$@" >> "$HOME/brain.args"; echo "brain listening on x"; cat >/dev/null; echo ended >> "$HOME/brain.end"\n'
)
CONNECTED = '{"event":"connected","recipients":["OpenAI"],"missing_key":null}'
CLIENT = f"""echo "$@" >> "$HOME/client.args"
[ "$*" = --panel ] && {{ echo '{CONNECTED}'; echo '{{"event":"exit","error":null}}'; exit 0; }}
echo '{{"event":"ask","what":"drive","text":"?"}}'; read -r a; printf '%s\\n' "$a" >> "$HOME/heard"
echo '{{"event":"working"}}'; echo '{{"event":"paused"}}'
while read -r a; do printf '%s\\n' "$a" >> "$HOME/heard"; done
echo gone >> "$HOME/heard"; echo '{{"event":"exit","error":"task stopped"}}'
"""


@posix
def test_one_brain_serves_task_after_task_and_everything_ends_with_the_box(tmp_path):
    client = CLIENT.replace(
        "while read",
        'read -r b; printf "%s\\n" "$b" >> "$HOME/heard"; echo \'{"event":"exit","error":null}\'; exit; while read',
    )
    r = Running(tmp_path, BRAIN, client, OPENAI_API_KEY=OPENAI_KEY)
    r.flow.start(r.programs.have_key())
    r.until("ready")
    for n in "12":
        assert r.flow.entered(f"task {n}; $(touch {tmp_path}/pwned)")
        r.until("paused")
        assert r.flow.entered('more "words"\nand a line')
        r.until("ready")
    brain = r.programs.brain
    r.programs.stop()
    assert brain.poll() is not None and not (tmp_path / "pwned").exists()
    assert (tmp_path / "brain.args").read_text().split("\n")[:-1] == [
        "brain --only-named-hosted --app-provider openai:gpt-6.2-sol"
    ], "started once"
    heard = [json.loads(h) for h in (tmp_path / "heard").read_text().splitlines()]
    assert heard == [{"answer": "yes"}, {"add": 'more "words"\nand a line'}] * 2
    assert "--mode drive --text task 1" in (tmp_path / "client.args").read_text()
    for name in ("brain.args", "client.args"):
        assert OPENAI_KEY not in (tmp_path / name).read_text(), "other programs can read arguments"


@posix
def test_closing_the_box_in_a_task_ends_the_client(tmp_path):
    r = Running(tmp_path, BRAIN, CLIENT, OPENAI_API_KEY=OPENAI_KEY)
    r.flow.start(True)
    r.until("ready")
    r.flow.entered("task")
    r.until("paused")
    client = r.programs.client
    r.programs.stop()
    assert client.poll() == 0 and (tmp_path / "heard").read_text().endswith("gone\n"), "its input closed, so it let go"


@posix
@pytest.mark.parametrize(
    "brain, words",
    [
        ('echo "error: port 8765 is in use by another program (another brain)"; exit 2\n', "Another Freefall"),
        ("exit 7\n", "code 7"),
    ],
)
def test_a_brain_that_does_not_start_is_said_and_can_be_tried_again(tmp_path, brain, words):
    r = Running(tmp_path, brain, CLIENT, OPENAI_API_KEY=OPENAI_KEY)
    r.flow.start(True)
    r.until("broken")
    assert words in r.flow.view.note and r.flow.view.buttons == ("Try again",)
    script(tmp_path / "AppRun", BRAIN)
    r.flow.pressed("Try again")
    r.until("ready")
    r.programs.stop()


@posix
def test_a_program_that_is_missing_is_said(tmp_path):
    r = Running(tmp_path, BRAIN, CLIENT, OPENAI_API_KEY=OPENAI_KEY)
    (tmp_path / "AppRun").unlink()
    r.flow.start(True)
    assert r.flow.state == "broken" and "could not start" in r.flow.view.note


@posix
def test_a_brain_that_dies_in_a_task_ends_the_task(tmp_path):
    r = Running(tmp_path, BRAIN, CLIENT, OPENAI_API_KEY=OPENAI_KEY)
    r.flow.start(True)
    r.until("ready")
    r.flow.entered("task")
    r.until("paused")
    r.programs.brain.kill()
    r.until("broken")
    assert r.programs.client is None
    time.sleep(0.3)  # the client's own end comes after it
    while r.queue:
        f, a = r.queue.pop(0)
        f(*a)
    assert r.flow.state == "broken" and r.flow.view.buttons == ("Try again",)
    r.programs.stop()


@posix
def test_a_pasted_key_replaces_the_other_one_and_picks_its_model(tmp_path, monkeypatch):
    saved = []
    monkeypatch.setattr(box, "save_key", lambda *a: saved.append(a) or True)
    r = Running(tmp_path, BRAIN, CLIENT, OPENAI_API_KEY=OPENAI_KEY)
    r.programs.do("key", "ANTHROPIC_API_KEY", CLAUDE_KEY)
    r.until("ready")
    r.programs.stop()
    assert saved == [("ANTHROPIC_API_KEY", CLAUDE_KEY)] and "OPENAI_API_KEY" not in r.programs.env
    assert "anthropic:claude-opus-5-6" in (tmp_path / "brain.args").read_text()


@posix
def test_settings_that_name_a_model_need_no_key(tmp_path):
    def names(**env):
        return Running(tmp_path, BRAIN, CLIENT, **env).programs.names_a_model()

    assert not names() and names(FREEFALL_PROVIDER="ollama:x")
    config = tmp_path / ".config/freefall/config.toml"
    config.parent.mkdir(parents=True)
    for text, named in (
        (b'provider = "ollama:x"\n', True),
        (b'\xef\xbb\xbfprovider="ollama:x"', True),
        (b'max_turns = 3\n  "provider"  = "ollama:x"\n', True),
        (b"max_turns = 3\n", False),
        (b'# provider = "ollama:x"\n', False),
        (b'provider_note = "x"\n', False),
        (b'[other]\nprovider = "ollama:x"\n', False),
        (b"", False),
        (b"\xff\xfe", True),  # not readable: the brain says what is wrong with it
    ):
        config.write_bytes(text)
        assert names() is named, text


@posix
def test_the_users_model_wins_over_the_one_that_goes_with_the_key(tmp_path):
    r = Running(tmp_path, BRAIN, CLIENT, OPENAI_API_KEY=OPENAI_KEY, FREEFALL_PROVIDER="openai:other")
    r.flow.start(True)
    r.until("ready")
    r.programs.stop()
    assert (tmp_path / "brain.args").read_text() == "brain --only-named-hosted\n"


@posix
def test_another_companys_key_replaces_the_brain_and_its_model(tmp_path, monkeypatch):
    monkeypatch.setattr(box, "save_key", lambda *_: False)  # not into the password store of who runs this
    r = Running(tmp_path, BRAIN, CLIENT, ANTHROPIC_API_KEY=CLAUDE_KEY)
    r.flow.start(True)
    r.until("ready")
    old = r.programs.brain
    r.flow.pressed("Change API key")
    assert r.flow.entered(OPENAI_KEY)
    r.until("ready")
    new = r.programs.brain
    assert old.poll() is not None and new.poll() is None and new is not old
    time.sleep(0.3)  # the old brain's end is told after the new one's start
    while r.queue:
        f, a = r.queue.pop(0)
        f(*a)
    assert r.flow.state == "ready" and r.programs.brain is new
    assert "ANTHROPIC_API_KEY" not in r.programs.env
    r.programs.stop()
    assert [line.split()[-1] for line in (tmp_path / "brain.args").read_text().splitlines()] == [
        "anthropic:claude-opus-5-6",
        "openai:gpt-6.2-sol",
    ]


def test_it_runs_on_the_python_of_ubuntu_22_04():
    """3.10: the box runs on the system's Python, and an import it lacks would
    end it before there is a window or a log to say so."""
    source = (ROOT / "clients/linux/box/freefall_box.py").read_text()
    tree = ast.parse(source, feature_version=(3, 10))
    names = {a.name for n in ast.walk(tree) if isinstance(n, ast.Import) for a in n.names}
    names |= {n.module for n in ast.walk(tree) if isinstance(n, ast.ImportFrom)}
    assert not names & {"tomllib", "wsgiref.types", "asyncio.taskgroups"}


@posix
def test_only_the_brain_gets_the_key(tmp_path):
    tell = 'echo "$0 [$OPENAI_API_KEY]" >> "$HOME/who"\n'
    r = Running(tmp_path, tell + BRAIN, tell + CLIENT, OPENAI_API_KEY=OPENAI_KEY)
    r.flow.start(True)
    r.until("ready")
    r.programs.stop()
    who = dict(line.rsplit("/", 1)[1].split(" ") for line in (tmp_path / "who").read_text().splitlines())
    assert who == {"AppRun": f"[{OPENAI_KEY}]", "client": "[]"}


# ---------------------------------------------------------- the menu and AppRun
@posix
@pytest.mark.parametrize("name", ["Freefall.AppImage", "with space", 'q"uote', "do$llar`x`", "back\\slash"])
def test_the_menu_entry_opens_the_box(tmp_path, name):
    from test_install_script import exec_program, read_entry

    env = {"HOME": str(tmp_path), "APPIMAGE": str(tmp_path / name)}
    assert box.add_to_menu(env) == 0
    entry = read_entry(tmp_path / ".local/share/applications/ai.freefall.app.desktop")
    program, _, arg = entry["Exec"].rpartition(" ")
    assert exec_program(program) == str(tmp_path / name) and arg == "box"
    assert entry["Terminal"] == "false" and "NoDisplay" not in entry
    assert box.add_to_menu(env) == 0, "its own entry is replaced"


@posix
@pytest.mark.parametrize("bad", ["", "relative", "/a=b", "/a%b", "/a\nExec=evil"])
def test_a_path_a_menu_entry_cannot_hold_writes_none(tmp_path, bad, capsys):
    assert box.add_to_menu({"HOME": str(tmp_path), "APPIMAGE": bad}) == 1
    (tmp_path / ".local/share/applications").mkdir(parents=True, exist_ok=True)
    mine = tmp_path / ".local/share/applications/ai.freefall.app.desktop"
    assert not mine.exists()
    mine.write_text("[Desktop Entry]\nName=Mine\n")
    assert box.add_to_menu({"HOME": str(tmp_path), "APPIMAGE": "/ok"}) == 1
    assert "Mine" in mine.read_text() and "error:" in capsys.readouterr().err


@posix
@pytest.mark.parametrize("args", [["box"], []])
def test_apprun_opens_the_box_from_the_menu_and_on_a_double_click(tmp_path, args):
    """No terminal on either end and a desktop: with no arguments too."""
    (tmp_path / "AppRun").write_text(APP_RUN.read_text())
    (tmp_path / "AppRun").chmod(0o755)
    python = script(tmp_path / "py", 'echo "$@" >> "$0.args"; env > "$0.env"\n')
    env = {
        "PATH": os.environ["PATH"],
        "DISPLAY": ":99",
        "FREEFALL_SYSTEM_PYTHON": python,
        "FREEFALL_OWNER_TOKEN": "x" * 64,
    }
    r = subprocess.run([tmp_path / "AppRun", *args], env=env, capture_output=True, stdin=subprocess.DEVNULL, timeout=20)
    assert r.returncode == 0, r.stderr
    real = tmp_path.resolve()
    started = shlex.split((tmp_path / "py.args").read_text().splitlines()[-1])
    assert started == [
        "-I",
        f"{real}/usr/share/freefall/freefall_box.py",
        f"{real}/AppRun",
        f"{real}/usr/bin/freefall-linux",
    ]
    assert "FREEFALL_OWNER_TOKEN" not in (tmp_path / "py.env").read_text()


@posix
def test_without_gtk_apprun_says_what_to_install(tmp_path):
    (tmp_path / "AppRun").write_text(APP_RUN.read_text())
    (tmp_path / "AppRun").chmod(0o755)
    env = {"PATH": os.environ["PATH"], "FREEFALL_SYSTEM_PYTHON": script(tmp_path / "py", "exit 1\n")}
    r = subprocess.run([tmp_path / "AppRun", "box"], env=env, capture_output=True, text=True, timeout=20)
    assert r.returncode == 1 and "apt install python3-gi gir1.2-gtk-3.0" in r.stderr


@posix
@pytest.mark.parametrize("missing", ["pipewire", "gtk"])
def test_from_the_menu_the_desktop_and_the_log_say_what_is_missing(tmp_path, missing):
    (tmp_path / "AppRun").write_text(APP_RUN.read_text())
    (tmp_path / "AppRun").chmod(0o755)
    if missing == "pipewire":
        (tmp_path / "usr/share/freefall").mkdir(parents=True)
        (tmp_path / "usr/share/freefall/needs-libpipewire").touch()
        (tmp_path / "python/bin").mkdir(parents=True)
        script(tmp_path / "python/bin/python3", "exit 1\n")
    (tmp_path / "bin").mkdir()
    script(tmp_path / "bin/notify-send", 'echo "$@" > "$HOME/said"\n')
    env = {
        "PATH": f"{tmp_path}/bin:{os.environ['PATH']}",
        "HOME": str(tmp_path),
        "FREEFALL_SYSTEM_PYTHON": script(tmp_path / "py", "exit 1\n"),
    }
    r = subprocess.run([tmp_path / "AppRun", "box"], env=env, capture_output=True, timeout=20)
    assert r.returncode == 1
    for told in (tmp_path / "said", tmp_path / ".freefall/box.log"):
        assert {"pipewire": "PipeWire", "gtk": "GTK 3"}[missing] in told.read_text()
