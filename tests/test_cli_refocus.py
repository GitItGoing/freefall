"""Bringing the app that was in front back after a question in the terminal
(issue #236): how the front app is read, activated and read back."""

import subprocess

import pytest

from freefall.act import focus
from freefall.act.focus import MacFrontApp, bring_to_front, make_front_app

from brain_host import as_brain_host

TARGET, TERMINAL, OTHER = 100, 200, 300
BUNDLES = {TARGET: "com.example.A", TERMINAL: "com.example.terminal", OTHER: "com.example.dialog"}


@pytest.fixture(autouse=True)
def macos_brain(monkeypatch):
    as_brain_host(monkeypatch, "macos")


class FakeFront:
    """The frontmost app. `obeys`: activating an app puts it in front.
    `opens`: the `open -b` fallback puts it in front."""

    def __init__(self, front=TARGET, obeys=True, accepts=True, opens=False, bundles=None):
        self.front = front
        self.obeys = obeys
        self.accepts = accepts
        self.opens = opens
        self.bundles = dict(BUNDLES if bundles is None else bundles)
        self.reads = 0
        self.activated: list[int] = []
        self.opened: list[int] = []

    def front_pid(self):
        self.reads += 1
        return self.front

    def activate(self, pid):
        self.activated.append(pid)
        if self.obeys:
            self.front = pid
        return self.accepts

    def open_app(self, pid):
        self.opened.append(pid)
        if self.opens:
            self.front = pid
        return self.opens

    def bundle_id(self, pid):
        return self.bundles.get(pid)

    def app_name(self, pid):
        return None if self.bundles.get(pid) is None else f"App {pid}"


def no_wait(monkeypatch):
    monkeypatch.setattr(focus, "REFOCUS_POLL_S", 0.0)
    monkeypatch.setattr(focus.time, "sleep", lambda s: None)


# ------------------------------------------------ act/focus.py
def test_bring_to_front_does_nothing_when_the_target_is_in_front():
    front = FakeFront(front=TARGET)
    assert bring_to_front(front, TARGET, sleep=lambda s: None)
    assert front.activated == []


def test_bring_to_front_waits_for_the_target_to_be_read_back():
    class Slow(FakeFront):
        def activate(self, pid):
            self.activated.append(pid)
            self.pending = 3
            return True

        def front_pid(self):
            if self.activated and self.pending == 0:
                self.front = TARGET
            elif self.activated:
                self.pending -= 1
            return self.front

    front = Slow(front=TERMINAL)
    assert bring_to_front(front, TARGET, timeout_s=1.0, poll_s=0.05, sleep=lambda s: None)


def test_bring_to_front_gives_up_after_the_timeout():
    sleeps = []
    front = FakeFront(front=TERMINAL, obeys=False)
    assert not bring_to_front(front, TARGET, timeout_s=0.2, poll_s=0.05, sleep=sleeps.append)
    assert len(sleeps) == 4 and front.front == TERMINAL


def test_mac_front_pid_reads_lsappinfo(monkeypatch):
    calls = []

    def run(args, **kw):
        calls.append(args)
        out = "ASN:0x0-0x1d1d1d:\n" if args[1] == "front" else '"pid"=4242\n'
        return subprocess.CompletedProcess(args, 0, stdout=out, stderr="")

    monkeypatch.setattr(focus.subprocess, "run", run)
    assert MacFrontApp().front_pid() == 4242
    assert calls == [[focus.LSAPPINFO, "front"], [focus.LSAPPINFO, "info", "-only", "pid", "ASN:0x0-0x1d1d1d:"]]


@pytest.mark.parametrize("out", ["", "garbage"])
def test_mac_front_pid_is_none_when_unreadable(monkeypatch, out):
    monkeypatch.setattr(
        focus.subprocess, "run", lambda args, **kw: subprocess.CompletedProcess(args, 0, stdout=out, stderr="")
    )
    assert MacFrontApp().front_pid() is None


def test_mac_front_pid_is_none_when_lsappinfo_fails(monkeypatch):
    def run(args, **kw):
        raise FileNotFoundError(args[0])

    monkeypatch.setattr(focus.subprocess, "run", run)
    assert MacFrontApp().front_pid() is None


def test_only_macos_has_a_front_app_reader(monkeypatch):
    monkeypatch.setattr(focus.sys, "platform", "win32")
    assert make_front_app() is None
    monkeypatch.setattr(focus.sys, "platform", "darwin")
    assert isinstance(make_front_app(), MacFrontApp)


# ------------------------------------------------ activation fallback
def test_bring_to_front_says_activation_brought_it():
    front = FakeFront(front=TERMINAL)
    assert bring_to_front(front, TARGET, sleep=lambda s: None) == "activate"
    assert front.opened == []


@pytest.mark.parametrize(("obeys", "accepts"), [(False, True), (True, False), (False, False)])
def test_bring_to_front_falls_back_to_open_by_bundle_id(obeys, accepts):
    front = FakeFront(front=TERMINAL, obeys=obeys, accepts=accepts, opens=True)
    assert bring_to_front(front, TARGET, timeout_s=0.1, poll_s=0.05, sleep=lambda s: None) == "open"
    assert front.activated == [TARGET] and front.opened == [TARGET]


def test_bring_to_front_fails_closed_when_the_fallback_does_not_bring_it_either():
    class OpensWrongInstance(FakeFront):
        def open_app(self, pid):
            self.opened.append(pid)
            self.front = OTHER  # another app with the same bundle id came forward
            return True

    front = OpensWrongInstance(front=TERMINAL, obeys=False)
    assert bring_to_front(front, TARGET, timeout_s=0.1, poll_s=0.05, sleep=lambda s: None) is None


def fake_mac(monkeypatch, bundle_out, open_rc=0):
    calls = []

    def run(args, **kw):
        calls.append(args)
        if args[0] == focus.OPEN:
            return subprocess.CompletedProcess(args, open_rc, stdout="", stderr="")
        return subprocess.CompletedProcess(args, 0, stdout=bundle_out, stderr="")

    monkeypatch.setattr(focus.subprocess, "run", run)
    return calls


def test_mac_open_app_opens_the_bundle_id_with_a_fixed_argv(monkeypatch):
    calls = fake_mac(monkeypatch, '"CFBundleIdentifier"="com.example.FixtureApp"\n')
    assert MacFrontApp().open_app(4242)
    assert calls == [
        [focus.LSAPPINFO, "info", "-only", "bundleid", "#4242"],
        ["/usr/bin/open", "-b", "com.example.FixtureApp"],
    ]


@pytest.mark.parametrize(
    "out",
    ["", '"CFBundleIdentifier"=[ NULL ] \n', '"CFBundleIdentifier"="-a Terminal"\n', '"CFBundleIdentifier"="a b"\n'],
)
def test_mac_open_app_opens_nothing_without_a_plain_bundle_id(monkeypatch, out):
    calls = fake_mac(monkeypatch, out)
    assert not MacFrontApp().open_app(4242)
    assert all(c[0] != focus.OPEN for c in calls)


def test_mac_open_app_reports_a_failed_open(monkeypatch):
    fake_mac(monkeypatch, '"CFBundleIdentifier"="com.example.FixtureApp"\n', open_rc=1)
    assert not MacFrontApp().open_app(4242)


def test_mac_open_app_survives_open_failing_to_run(monkeypatch):
    def run(args, **kw):
        if args[0] == focus.OPEN:
            raise subprocess.TimeoutExpired(args, 5)
        return subprocess.CompletedProcess(args, 0, stdout='"CFBundleIdentifier"="com.example.X"\n', stderr="")

    monkeypatch.setattr(focus.subprocess, "run", run)
    assert not MacFrontApp().open_app(4242)
