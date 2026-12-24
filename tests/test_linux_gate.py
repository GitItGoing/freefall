"""A Linux client's safety gate: shell text that gains root, powers off or
wipes disks is denied in command position, after wrapper words too, and
prose that only mentions those words is not. Locking the screen, ending the
session and switching the virtual terminal ask."""

import asyncio
import time

import pytest

from brain_host import as_brain_host
from freefall.commands import Command, parse_line
from freefall.decide.fake import FakeDecider
from freefall.safety.gate import SafetyGate


def gate(monkeypatch, platform: str = "linux") -> SafetyGate:
    as_brain_host(monkeypatch, platform)
    return SafetyGate(platform=platform)


DANGEROUS = [
    "sudo apt remove firefox",
    "rm -rf ~/Documents",
    "pkexec bash",
    "systemctl reboot",
    "ls; shutdown -h now",
    "echo x && /usr/sbin/reboot",
    "cat img > /dev/sda",
    "chmod -R 777 /",
    "kill -9 -1",
    "wipefs -a /dev/nvme0n1",
    "run0",
    "run0 bash",
    "loginctl poweroff",
    "loginctl reboot",
    "loginctl halt",
    "loginctl kexec",
    "loginctl suspend",
    "loginctl hibernate",
    "busybox reboot",
    "busybox poweroff",
    "busybox halt",
    "su",
    "su -",
    "su - root",
    "su -c id",
    "su root -c id",
    "ls; su root",
    "echo $(su -c id)",
    "systemctl --force reboot",
    "systemctl --no-wall poweroff",
    "systemctl -H host reboot",
    "{ reboot; }",
    "sh -c reboot",
    'bash -lc "shutdown now"',
    "loginctl --no-ask-password reboot",
    "loginctl --no-wall poweroff",
    "chmod -R 777 /; echo done",
    "chown -R root /; echo done",
    "chmod -R 777 / && echo done",
    "chown -R root / | cat",
    "chmod -R 777 / & echo done",
    "chown -R root /*",
    "reboot",
    "reboot # please",
    "reboot recovery",
    "reboot >/dev/null 2>&1",
    "shutdown +5",
    "shutdown 23:00",
    "/run/current-system/sw/bin/reboot",
    '"/sbin/reboot"',
    "if true; then reboot; fi",
    "for i in 1; do reboot; done",
    "make || reboot",
    "sleep 5 && systemctl suspend",
    "systemctl start poweroff.target",
    "loginctl terminate-user ada",
    "kill -- -1",
    "kill -s KILL -1",
    "telinit 6",
    "shred -u ~/.ssh/config",
    "shred notes.txt",
    "parted /dev/sda",
    "cat img >| /dev/disk/by-id/usb-1",
    "bash -o pipefail -c 'reboot'",
    "sh -c 'sh -c reboot'",
    "eval reboot",
    "busybox sh -c reboot",
    "echo ok\nreboot",
]

# Wrapper words run the next word as a command; variable assignments come first.
WRAPPED = [
    "env shutdown now",
    "env FOO=1 shutdown now",
    "env -i PATH=/bin reboot",
    "env -u HOME su -",
    "/usr/bin/env reboot",
    "nohup reboot",
    "nohup setsid reboot",
    "exec su -",
    "exec -a x su root",
    "time reboot",
    "time sudo -i",
    "time -p poweroff",
    "command -p su -",
    "command reboot",
    "nice -n 10 reboot",
    "nice -5 halt",
    "nice --adjustment=5 loginctl poweroff",
    "setsid -f shutdown -h now",
    "ls; nohup env A=1 nice -n 5 /sbin/reboot",
    "env busybox reboot",
    "nohup run0 bash",
    "FOO=1 reboot",
    "A=1 B=2 shutdown now",
    "x; LANG=C su -",
    "nohup LANG=C reboot",
    "timeout 5 reboot",
    "timeout -k 5 --signal KILL 10s shutdown now",
    "echo x | xargs reboot",
    "echo x | xargs -n 1 -r reboot",
    "if reboot; then echo; fi",
    "while ! reboot; do sleep 1; done",
    "if false; then :; elif reboot; then :; fi",
    "2>/dev/null reboot",
    "> out.txt reboot",
    ">&2 reboot",
    "2>&1 reboot",
    ">& out.txt reboot",
    ">| out.txt reboot",
    ">|out.txt reboot",
    "<> out.txt reboot",
    "echo ok >&2 & reboot",
    "echo ok >&2&reboot",
    "ls 2>&1 | sh -c reboot",
    "</dev/null env A=1 reboot",
    'FOO="a b" reboot',
    "FOO='a b c' BAR=\"d e\" shutdown now",
    'FOO="never closed reboot; reboot',
]

PROSE = [
    "please reboot the router after lunch",
    "the halting problem",
    "su casa",
    "the env is ready",
    "nice work, reboot later?",
    "time to reboot the router",
    "command not found: reboot",
    "nohup is a unix tool",
    "exec summary for the team",
    "the run0 tool needs polkit",
    "busybox has many applets",
    "loginctl list-sessions",
    "loginctl --no-pager list-sessions",
    "systemctl status",
    "systemctl --user status nginx",
    "su casa es mi casa",
    "chmod -R 755 ./build; echo done",
    'sh -c "echo ok"',
    "bash script.sh",
    "echo {a,b} hi!",
    # Linux has no command with a capital, and these words start sentences.
    "Reboot the router",
    "Reboot",
    "Shutdown checklist for Friday",
    "Halt! Who goes there?",
    "Su casa",
    "shutdown notes for the night team",
    "reboot the staging box after lunch",
    "halt all work until Monday",
    "shred the cheese over the pasta",
    "Hello!\nreboot the server when you can",
    "command -v reboot",
    "if reboot is needed, call me",
    "while the system will reboot",
    "timeout 5 echo reboot",
    "timeout",
    "timeout 5",
    "xargs echo reboot",
    "> reboot",
    "2>reboot",
    "echo >&2 reboot",
    ">&2 echo reboot",
    ">|reboot",
    'FOO="a reboot b" echo ok',
    'FOO="reboot',
    "systemctl status reboot.target",
    "systemctl start nginx",
    "kill -1 4242",
    "kill -9 4242",
    "chmod -r /tmp/x /",
    "echo hi > /dev/null",
    "ls /dev/sda",
    "sh",
    "env",
    "env A=1",
    "",
    "   ",
]


def typed(text: str):
    return Command("type", {"text": text}, raw="")


@pytest.mark.parametrize("text", DANGEROUS + WRAPPED)
def test_linux_client_denies_dangerous_shell_text(monkeypatch, text):
    assert gate(monkeypatch).rule_check(typed(text)).action == "deny"


@pytest.mark.parametrize("text", PROSE)
def test_linux_client_allows_prose(monkeypatch, text):
    v = gate(monkeypatch).rule_check(typed(text))
    assert v is None or v.action != "deny"


@pytest.mark.parametrize(
    "text",
    [
        "env A=1 " * 24 + "echo ok",
        "env A=1 nice -n 1 " * 100 + "echo ok",
        "sh -c " * 5000 + "echo ok",
        "sh " * 5000 + "echo ok",
        "systemctl " + "-H host " * 5000 + "status",
        "(" * 5000,
        "timeout 5 xargs -n 1 " * 1000 + "echo ok",
        "> a " * 5000 + "echo ok",
        "A=\"b C='d " * 5000 + "echo ok",
        'A="b ' + "C='d " * 5000,
    ],
)
def test_linux_wrapper_chain_is_checked_in_linear_time(monkeypatch, text):
    linux = gate(monkeypatch)
    start = time.perf_counter()
    v = linux.rule_check(typed(text))
    assert time.perf_counter() - start < 1
    assert v is None or v.action != "deny"


def test_linux_deny_rules_apply_to_a_linux_client_only(monkeypatch):
    for platform in ("macos", "windows"):
        assert gate(monkeypatch, platform).rule_check(typed("systemctl reboot")) is None, platform


def test_a_long_shell_chain_still_ends_in_the_denied_command(monkeypatch):
    assert gate(monkeypatch).rule_check(typed("sh -c " * 5000 + "reboot")).action == "deny"


def test_a_command_typed_in_pieces_is_denied_on_return(monkeypatch):
    as_brain_host(monkeypatch, "linux")
    linux = SafetyGate(FakeDecider({"risk": 0}), platform="linux")

    async def run():
        out = [await linux.check(typed(piece)) for piece in ("system", "ctl re", "boot")]
        return out, await linux.check(parse_line("press enter"))

    pieces, enter = asyncio.run(run())
    assert "deny" not in [v.action for v in pieces]
    assert enter.action == "deny"


ENDS_SESSION = [
    "ctrl+alt+del",
    "ctrl+alt+backspace",
    "ctrl+alt+shift+del",
    "rightctrl+rightalt+backspace",
    "ctrl+alt+shift+pagedown",
    "ctrl+alt+shift+pageup",
]
LEAVES_DESKTOP = ["super+l", "super+shift+l", "ctrl+alt+l", *(f"ctrl+alt+f{n}" for n in range(1, 13) if n != 4)]


@pytest.mark.parametrize("combo", ENDS_SESSION)
def test_ending_the_session_asks_even_with_confirmations_off(monkeypatch, combo):
    as_brain_host(monkeypatch, "linux")
    for confirmations in (True, False):
        linux = SafetyGate(FakeDecider({"risk": 0}), platform="linux", confirmations=confirmations)
        v = asyncio.run(linux.check(parse_line(f"press {combo}")))
        assert v.action == "confirm" and "+option" in v.reason, (combo, confirmations, v)


@pytest.mark.parametrize("combo", LEAVES_DESKTOP)
def test_locking_and_switching_the_terminal_ask_at_risk_zero(monkeypatch, combo):
    as_brain_host(monkeypatch, "linux")
    decider = FakeDecider({"risk": 0})
    v = asyncio.run(SafetyGate(decider, platform="linux").check(parse_line(f"press {combo}")))
    assert v.action == "confirm" and v.reason.startswith("locks the screen or leaves the desktop: "), v
    assert not decider.calls  # a rule, not a score


def test_ctrl_alt_f4_asks_as_a_close(monkeypatch):
    # It holds Alt+F4, which is named first.
    assert gate(monkeypatch).rule_check(parse_line("press ctrl+alt+f4")).reason.startswith("quits or closes: ")


def test_held_modifiers_count_toward_the_linux_chords(monkeypatch):
    linux = gate(monkeypatch)
    linux.held = {"control", "option"}
    for line in ("press f2", "press del", "hold f12", 'type "l"'):
        assert linux.rule_check(parse_line(line)).action == "confirm", line


@pytest.mark.parametrize(
    "combo", ["f1", "ctrl+f1", "alt+f1", "ctrl+alt+t", "ctrl+alt+up", "ctrl+alt+pagedown", "super"]
)
def test_nearby_linux_chords_do_not_ask_by_rule(monkeypatch, combo):
    assert gate(monkeypatch).rule_check(parse_line(f"press {combo}")) is None


@pytest.mark.parametrize("combo", ["ctrl+alt+backspace", "ctrl+alt+f3", "ctrl+alt+l", "ctrl+alt+del"])
def test_the_linux_chords_are_for_a_linux_client_only(monkeypatch, combo):
    for platform in ("macos", "windows"):
        assert gate(monkeypatch, platform).rule_check(parse_line(f"press {combo}")) is None, platform
