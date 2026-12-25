"""Exercise Windows command handling on every CI host without touching the desktop."""

from types import SimpleNamespace

import pytest

from freefall import platforms
from freefall.act import keys, windows
from freefall.act.events import HeldState, plan_events
from freefall.brain import prompt
from freefall.capture import backends
from freefall.commands import parse_line


@pytest.fixture(autouse=True)
def windows_platform(monkeypatch):
    # A brain running on Windows with a client that names no platform: key
    # names and the prompt fall back to the brain's own OS (platforms.py).
    for module in (keys, platforms, backends):
        monkeypatch.setattr(module, "sys", SimpleNamespace(platform="win32"))


def test_windows_delete_and_backspace_are_distinct():
    for key, vk in [("delete", 0x2E), ("backspace", 0x08)]:
        events = plan_events(parse_line(f"press {key}"), None, HeldState())
        assert [windows.VK_NAMES[e.key] for e in events] == [vk, vk]


def test_windows_prompt_preserves_coordinate_space_and_pointer():
    text = prompt.system_prompt("norm1000", pointer=True)
    assert "Windows" in text and "p ctrls" in text and "p win opens Start" in text
    assert "Spotlight" not in text and "cmd" not in text and "macOS" not in text
    assert prompt.GRID_NOTE in text and prompt.POINT_PROMPT in text


def test_a_windows_path_types_as_written():
    # From public #1537 (fiodorov9): a single backslash in type "C:\new\temp"
    # is a new line and a tab, so the path would press return halfway. The
    # form the prompt teaches has no escapes.
    assert "t TEXT" in prompt.system_prompt("norm1000")
    assert parse_line(r"t C:\new\temp").args["text"] == r"C:\new\temp"


def test_windows_capture_never_silently_ignores_exclusions():
    with pytest.raises(backends.CaptureError, match="exclude-app"):
        backends.make_backend("auto", ["secret"])


def test_cli_dry_run_on_secondary_monitor(monkeypatch, tmp_path, capsys):
    from contextlib import nullcontext

    import mss
    from freefall import cli
    from freefall.act import backend
    from freefall.capture import displays
    from freefall.types import DisplayGeometry

    display = DisplayGeometry(2, -1280, -80, 1280, 720, 1, False)
    regions = []

    def grab(region):
        regions.append(region)
        return SimpleNamespace(size=(1280, 720), bgra=bytes(1280 * 720 * 4))

    monkeypatch.setattr(cli, "sys", SimpleNamespace(platform="win32"))
    monkeypatch.setattr(displays, "list_displays", lambda: [display])
    monkeypatch.setattr(displays, "cursor_position", lambda: (-100, 100))
    monkeypatch.setattr(mss, "MSS", lambda: nullcontext(SimpleNamespace(grab=grab)))
    monkeypatch.setattr(backend, "live_backend", lambda: pytest.fail("unexpected live input"))
    monkeypatch.setattr(
        cli,
        "load_config",
        lambda *_: cli.Config(
            provider="fake:demo",
            decider="local",
            data_dir=str(tmp_path),
            runs_dir=str(tmp_path),
        ),
    )
    assert cli.main(["run", "--text", "demo", "--no-tap"]) == 0
    assert regions[0] == {"left": -1280, "top": -80, "width": 1280, "height": 720}
    output = capsys.readouterr().out
    assert "dry-run (nothing is injected)" in output
    assert "mouse_move(-639.5,280.5)" in output


def test_windows_cannot_disable_live_hooks(monkeypatch, capsys):
    from freefall import cli

    monkeypatch.setattr(cli, "sys", SimpleNamespace(platform="win32"))
    monkeypatch.setattr(cli, "_run_async", lambda *_: pytest.fail("unexpected live input"))
    assert cli.main(["run", "--live", "--yes-live", "--provider", "ollama:test", "--no-tap"]) == 2
    assert "requires the Esc" in capsys.readouterr().out
