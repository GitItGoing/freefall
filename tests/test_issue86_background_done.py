"""Issue #86: Background mode never plans global shortcuts. (The prompt side,
open "Name" for the macOS app client, is in test_background_recovery.)"""

import asyncio

from freefall.brain.loop import global_shortcut
from freefall.commands import parse_line

from brain_host import as_brain_host
from test_brain import make


def keys_down(backend):
    return [e.key for e in backend.posted if e.kind == "key_down"]


def press(keys):
    return parse_line(f"press {keys}", width=100, height=100)


def test_global_shortcuts_are_recognised_per_platform():
    for keys in ("cmd+space", "cmd+tab", "cmd+shift+tab", "option+cmd+space"):
        assert global_shortcut(press(keys), "macos"), keys
    for keys in ("cmd+l", "space", "ctrl+space"):  # ctrl+space: an editor's completion
        assert not global_shortcut(press(keys), "macos"), keys
    for keys in ("win", "win+s", "win+r", "alt+tab", "alt+shift+tab", "ctrl+esc"):
        assert global_shortcut(press(keys), "windows"), keys
    for keys in ("ctrl+l", "alt+f4", "ctrl+space"):
        assert not global_shortcut(press(keys), "windows"), keys
    for keys in ("super", "super+space", "alt+tab", "alt+f2"):
        assert global_shortcut(press(keys), "linux"), keys
    assert not global_shortcut(press("ctrl+t"), "linux")
    assert not global_shortcut(parse_line('type "cmd+space"', width=100, height=100), "macos")


def test_background_refusal_on_windows_does_not_suggest_open(monkeypatch):
    as_brain_host(monkeypatch, "windows")
    scripts = ['press alt+tab\ndone "switched"\n', 'click 10 10\ndone "ok"\n']
    brain, provider, backend, _ = make(
        scripts,
        background=True,
        platform="windows",
        app_client=True,
        app_response_timeout_s=0.05,
    )
    brain.cfg.dry_run = False
    asyncio.run(brain.run("switch to Notepad"))
    ctx2 = provider.calls[1]["messages"][-1].content
    refusal = next(line for line in ctx2.splitlines() if "refused: in Background mode" in line)
    assert "open" not in refusal.split("refused:")[1]


def test_background_refuses_spotlight_and_skips_the_rest_of_the_turn(monkeypatch):
    as_brain_host(monkeypatch, "macos")
    scripts = [
        'press cmd+space\ntype "Google Chrome"\npress return\ndone "Opened Google Chrome."\n',
        'open "Google Chrome"\ndone "Opened Google Chrome."\n',
    ]
    brain, provider, backend, _ = make(
        scripts,
        background=True,
        platform="macos",
        app_client=True,
        app_response_timeout_s=0.05,
    )
    brain.cfg.dry_run = False
    brain.frontmost_app = lambda: "Google Chrome"
    result = asyncio.run(brain.run("Can you open up Google Chrome?"))
    # Nothing from the Spotlight turn reached the app, and its done was not taken.
    assert backend.posted == []
    assert result.status == "done" and result.turns == 2
    ctx2 = provider.calls[1]["messages"][-1].content
    assert "refused: in Background mode" in ctx2 and 'open "App Name"' in ctx2
    assert "(skipped: an earlier line was refused)" in ctx2


def test_spotlight_still_runs_outside_background_mode():
    brain, provider, backend, _ = make(['press cmd+space\ndone "ok"\n'])
    asyncio.run(brain.run("t"))
    assert "space" in keys_down(backend)


def test_done_after_open_is_taken_whatever_app_is_in_front():
    brain, provider, _, _ = make('open "Google Chrome"\ndone "Opened Google Chrome."\n')
    brain.frontmost_app = lambda: "Safari"
    result = asyncio.run(brain.run("open Google Chrome"))
    assert result.status == "done" and len(provider.calls) == 1


def test_session_brain_knows_background_mode_and_the_reported_front_app():
    from freefall.config import Config
    from freefall.server.session import Session

    s = Session(Config(provider="fake:demo", decider="fake"))
    try:
        s.mode = "background"
        b = s.brain()
        assert b.cfg.background and b.frontmost_app() is None
        s.state["frontmost_app"] = "Google Chrome"
        assert b.frontmost_app() == "Google Chrome"
        s.mode = "drive"
        assert not s.brain().cfg.background
    finally:
        s.tasks.close()
