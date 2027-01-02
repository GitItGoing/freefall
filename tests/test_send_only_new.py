"""send_only_new: the vendor holds the conversation, a step sends only what is
new. The real brain and adapters against a local vendor (fake_vendor.py) that
keeps, loses and refuses as the documentation says."""

import asyncio
import json
import logging
import os
import sys
import time
from types import SimpleNamespace

import pytest
from fake_vendor import Vendor
from test_pieces import DOT, frame, screen
from test_real_steps import BLUE, KEY, RED, set_up, unmarked

from freefall import config as config_module
from freefall import server
from freefall.config import Config, ConfigError, load_config
from freefall.providers import _http, _openai_socket
from freefall.providers.base import Frame, Kept, Message, ProviderError

SPECS = {"openai": "openai:gpt-6-luna", "anthropic": "anthropic:claude-opus-5-6"}
LINES = ["c 11 12\n", "w 1\n", "w 2\n", "w 3\n", "w 4\n", "done ok\n"]
both = pytest.mark.parametrize("vendor", SPECS)


def run(vendor, monkeypatch, tmp_path, lines=LINES, on=True, screens=(RED, BLUE), brain_ready=None, **server):
    """One task. Returns the vendor's side, the brain and the result."""

    async def go():
        there = await Vendor(lines, **server).serve()
        cfg = Config(send_only_new=[vendor] if on else [])
        brain = set_up(SPECS[vendor], there.url, monkeypatch, tmp_path, cfg)
        there.after = lambda n: brain.ring.push(frame(screens[(n - 1) % len(screens)]))
        if brain_ready:
            brain_ready(there, brain)
        try:
            async with asyncio.timeout(30):
                result = await brain.run("check the totals")
            await asyncio.sleep(0.05)
            left = there.open
        finally:
            await _http.aclose_all()
            there.listener.close()
        await asyncio.sleep(0.05)
        assert there.open == 0, "aclose_all closes what was kept"
        return there, brain, result, left

    return asyncio.run(go())


def sent(there):
    """What the model read at each step, without the moving cache marks."""
    return [json.dumps(unmarked(a["whole"]), sort_keys=True) for a in there.asked if a.get("whole")]


def ran(brain):
    return [p for p in brain.printed if p.startswith("cmd ")]


def is_new(asked):
    return "previous_response_id" in asked["body"] or asked["body"].get("thread", {}).get("type") == "continue"


@pytest.fixture
def plain(monkeypatch, tmp_path):
    """The same run with the setting off."""

    def go(vendor, **kw):
        there, brain, result, _ = run(vendor, monkeypatch, tmp_path / "plain", on=False, **kw)
        assert result.status == "done"
        assert there.opened == 1 and not any(is_new(a) or "thread" in a["body"] for a in there.asked)
        assert all(a["how"] == "http" for a in there.asked)
        return there, brain

    (tmp_path / "plain").mkdir()
    return go


@both
def test_the_model_reads_the_same_and_far_less_goes_out(vendor, plain, monkeypatch, tmp_path):
    there, brain, result, _ = run(vendor, monkeypatch, tmp_path)
    old, old_brain = plain(vendor)
    assert result.status == "done", brain.printed
    assert sent(there) == sent(old) and ran(brain) == ran(old_brain)
    assert [is_new(a) for a in there.asked] == [False] + [True] * 5
    assert there.opened == 1, "one connection for all steps"
    picture = there.asked[0]["bytes"]
    assert all(a["bytes"] < picture / 4 for a in there.asked[1:])
    assert all(a["bytes"] > picture * 0.9 for a in old.asked)


@both
@pytest.mark.parametrize("trouble", ["lose", "close"])
def test_a_lost_conversation_is_sent_again_once_and_nothing_runs_twice(
    vendor, trouble, plain, monkeypatch, tmp_path, caplog
):
    caplog.set_level(logging.INFO)
    there, brain, result, _ = run(vendor, monkeypatch, tmp_path, trouble={2: trouble})
    old, old_brain = plain(vendor)
    assert result.status == "done", brain.printed
    assert ran(brain) == ran(old_brain)
    assert sent(there) == sent(old), "what the model read, each step once"
    assert len(there.asked) == len(LINES) + 1
    # Anthropic's thread outlives a dropped connection: the same request goes again.
    again = trouble == "close" and vendor == "anthropic"
    assert [is_new(a) for a in there.asked] == [False, True, True, again, True, True, True]
    assert "again" in caplog.text


@both
def test_a_reply_cut_off_after_a_line_runs_that_line_once(vendor, monkeypatch, tmp_path):
    there, brain, result, _ = run(vendor, monkeypatch, tmp_path, trouble={1: "half"})
    assert result.status == "error" and [c.split("  ")[1] for c in ran(brain)][-1] == "wait 1"
    assert len(ran(brain)) == 2 and len(there.asked) == 2


@both
def test_all_of_it_goes_out_again_only_when_old_pictures_were_let_go_of(vendor, plain, monkeypatch, tmp_path):
    lines = [f"w {n}\n" for n in range(1, 31)] + ["done ok\n"]

    def small(there, brain):
        brain.cfg.context_tokens, brain.cfg.max_turns = 8_000, 50
        log = brain._log

        def watched(kind, **kw):
            if kind == "history_trimmed":
                trimmed.append(len(there.asked))
            log(kind, **kw)

        brain._log = watched

    trimmed = []
    there, brain, result, _ = run(vendor, monkeypatch, tmp_path, lines=lines, brain_ready=small)
    assert result.status == "done"
    assert [n for n, a in enumerate(there.asked) if not is_new(a)] == [0, *trimmed]
    assert 1 <= len(trimmed) <= 6 and there.opened == 1
    assert sent(there) == sent(plain(vendor, lines=lines, brain_ready=small)[0])


@both
def test_a_takeover_in_the_middle_of_a_reply_ends_it_at_once(vendor, monkeypatch, tmp_path):
    stopped = []

    def ready(there, brain):
        async def stop():
            while len(there.asked) < 3 or "said" not in there.asked[-1]:
                await asyncio.sleep(0.005)
            await asyncio.sleep(0.05)
            stopped.append(time.monotonic())
            brain.killswitch.trigger("the user moved the mouse")

        brain.stopper = asyncio.create_task(stop())
        brain.vendor = there

    there, brain, result, left = run(
        vendor, monkeypatch, tmp_path, trouble={2: "hang"}, brain_ready=ready, screens=(RED,)
    )
    assert result.status != "done" and there.gone.is_set()
    assert left == 0, "the vendor was hung up on, not left to finish"


@both
def test_two_runs_with_one_provider_do_not_mix(vendor, monkeypatch, tmp_path):
    async def go():
        there = await Vendor(["w 1\n"], think=lambda: 0.02).serve()
        p = set_up(SPECS[vendor], there.url, monkeypatch, tmp_path, Config(send_only_new=[vendor])).provider

        async def talk(name):
            said = [Message("system", "rules"), Message("user", f"{name} 0", cache=True)]
            for n in range(1, 4):
                reply = "".join([t async for t in p.stream(said)])
                said = [*said, Message("assistant", reply), Message("user", f"{name} {n}", cache=True)]

        await asyncio.gather(talk("one"), talk("two"))
        await _http.aclose_all()
        there.listener.close()
        return sent(there)

    read = asyncio.run(go())
    assert len(read) == 6 and not any("one" in r and "two" in r for r in read)
    for name in ("one", "two"):
        assert sorted(sum(f"{name} {n}" in r for n in range(4)) for r in read if name in r) == [1, 2, 3]


@both
def test_a_run_that_ends_during_another_ones_reply_does_not_leave_it_its_own(vendor, monkeypatch, tmp_path):
    async def go():
        waits = iter([0.3, 0])
        there = await Vendor(["w 1\n"], think=lambda: next(waits, 0)).serve()
        p = set_up(SPECS[vendor], there.url, monkeypatch, tmp_path, Config(send_only_new=[vendor])).provider

        async def ask(*said):
            return "".join([t async for t in p.stream([Message("user", s, cache=True) for s in said])])

        slow = asyncio.create_task(ask("one 0"))
        while not there.asked:
            await asyncio.sleep(0.005)
        assert await ask("two 0") == "w 1\n" and not slow.done()
        reply = await slow
        said = [Message("user", "one 0"), Message("assistant", reply), Message("user", "one 1", cache=True)]
        assert [t async for t in p.stream(said)] == ["w 1\n"]
        await _http.aclose_all()
        there.listener.close()
        return sent(there)

    read = asyncio.run(go())
    assert "one 1" in read[-1] and "one 0" in read[-1] and "two" not in read[-1]


def test_a_provider_used_in_two_event_loops(monkeypatch, tmp_path):
    for vendor in SPECS:
        made = {}

        async def go(vendor=vendor, made=made):
            there = await Vendor(["w 1\n"]).serve()
            p = made.setdefault(
                "p", set_up(SPECS[vendor], there.url, monkeypatch, tmp_path, Config(send_only_new=[vendor])).provider
            )
            if p.__dict__.get("socket"):
                p.socket.url = there.url.replace("http", "ws") + "/responses"
            p.base_url = there.url
            said = [Message("user", "a", cache=True)]
            assert [t async for t in p.stream(said)] == ["w 1\n"]
            there.listener.close()

        asyncio.run(go())
        asyncio.run(go())


def test_the_next_task_uses_the_open_socket_and_starts_in_full(monkeypatch, tmp_path):
    async def go():
        there = await Vendor(["done ok\n"]).serve()
        for name in ("one", "two"):
            (tmp_path / name).mkdir()
            brain = set_up(SPECS["openai"], there.url, monkeypatch, tmp_path / name, Config(send_only_new=["openai"]))
            assert (await brain.run(f"task {name}")).status == "done"
        await _http.aclose_all()
        there.listener.close()
        return there

    there = asyncio.run(go())
    assert there.opened == 1 and not any(is_new(a) for a in there.asked)
    assert "task one" not in json.dumps(there.asked[1]["whole"])


def warmed(monkeypatch, tmp_path, work, lines=("done ok\n",), url=None, **server):
    """`work(there, provider, brain)` with a vendor and a planner that can be warmed."""

    async def go():
        there = await Vendor(list(lines), **server).serve()
        brain = set_up(SPECS["openai"], url or there.url, monkeypatch, tmp_path, Config(send_only_new=["openai"]))
        try:
            async with asyncio.timeout(20):
                await work(there, brain.provider, brain)
        finally:
            await _http.aclose_all()
            there.listener.close()
        await asyncio.sleep(0.05)
        assert there.open == 0 and not _openai_socket._opening

    asyncio.run(go())


def slow_to_open(monkeypatch, seconds):
    connect = _openai_socket.Socket._connect

    async def slow(self, key):
        await asyncio.sleep(seconds)
        return await connect(self, key)

    monkeypatch.setattr(_openai_socket.Socket, "_connect", slow)


def test_a_task_uses_the_connection_opened_before_it(monkeypatch, tmp_path):
    async def work(there, provider, brain):
        await provider.warm()
        await provider.warm()  # still the one
        assert there.opened == 1 and not there.asked
        assert (await brain.run("check")).status == "done"
        assert there.opened == 1 and there.asked[0]["how"] == "socket"

    warmed(monkeypatch, tmp_path, work)


def test_a_task_that_comes_while_it_opens_waits_for_that_one(monkeypatch, tmp_path):
    slow_to_open(monkeypatch, 0.3)

    async def work(there, provider, brain):
        warming = [asyncio.create_task(provider.warm()) for _ in range(2)]
        await asyncio.sleep(0.1)
        assert (await brain.run("check")).status == "done"
        await asyncio.gather(*warming)
        assert there.opened == 1

    warmed(monkeypatch, tmp_path, work)


@pytest.mark.parametrize("taken", [False, True])
def test_a_brain_that_stops_while_it_opens(taken, monkeypatch, tmp_path):
    """Nobody waits for it: it is given up. A task does: that one keeps it."""
    slow_to_open(monkeypatch, 0.2)

    async def work(there, provider, brain):
        warming = asyncio.create_task(provider.warm())
        await asyncio.sleep(0.05)
        task = asyncio.create_task(brain.run("check")) if taken else None
        await asyncio.sleep(0.05)
        warming.cancel()
        with pytest.raises(asyncio.CancelledError):
            await warming
        if task:
            assert (await task).status == "done"
        await asyncio.sleep(0.3)
        assert there.opened == taken

    warmed(monkeypatch, tmp_path, work)


def test_a_connection_that_closed_before_the_task_is_opened_again(monkeypatch, tmp_path):
    async def work(there, provider, brain):
        await provider.warm()
        [ws] = [ws for (url, _), (ws, *_) in _openai_socket._idle.items() if url == provider.socket.url]
        ws.transport.abort()
        assert (await brain.run("check")).status == "done"
        assert there.opened == 2 and len(there.asked) == 1

    warmed(monkeypatch, tmp_path, work)


def test_it_outlasts_a_pause_but_a_conversation_does_not(monkeypatch, tmp_path):
    monkeypatch.setattr(_http, "LIMITS", _http.httpx.Limits(keepalive_expiry=0.5))

    async def work(there, provider, brain):
        await provider.warm()
        await asyncio.sleep(0.9)
        assert there.open == 1 and not there.asked
        assert (await brain.run("check")).status == "done"
        await provider.warm()  # may still go on: left alone
        assert there.opened == 1
        await asyncio.sleep(0.9)
        assert there.open == 0, "nothing of the screen stays in the vendor's memory"
        await provider.warm()
        assert there.open == 1 and there.opened == 2

    warmed(monkeypatch, tmp_path, work)


def test_it_is_renewed_before_openai_ends_it(monkeypatch, tmp_path):
    monkeypatch.setattr(_openai_socket, "FRESH_S", 0.1)

    async def work(there, provider, brain):
        await provider.warm()
        await asyncio.sleep(0.2)
        assert there.open == 0
        await provider.warm()
        await asyncio.sleep(0.05)
        assert there.open == 1 and there.opened == 2

    warmed(monkeypatch, tmp_path, work)


def test_a_dead_ones_timer_does_not_end_the_next(monkeypatch, tmp_path):
    monkeypatch.setattr(_openai_socket, "FRESH_S", 0.9)

    async def work(there, provider, brain):
        await provider.warm()
        [ws] = [ws for (url, _), (ws, *_) in _openai_socket._idle.items() if url == provider.socket.url]
        ws.transport.abort()
        await asyncio.sleep(0.6)
        await provider.warm()
        await asyncio.sleep(0.6)
        assert there.open == 1 and there.opened == 2

    warmed(monkeypatch, tmp_path, work)


def test_no_second_one_opens_during_a_task(monkeypatch, tmp_path):
    """It would take the place of the one the conversation goes on with."""

    async def work(there, provider, brain):
        async def warm_all_the_time():
            while True:
                await provider.warm()
                await asyncio.sleep(0.002)

        keeper = asyncio.create_task(warm_all_the_time())
        await asyncio.sleep(0.05)
        assert (await brain.run("check")).status == "done"
        keeper.cancel()
        assert there.opened == 1 and [is_new(a) for a in there.asked] == [False, *[True] * (len(LINES) - 1)]

    warmed(monkeypatch, tmp_path, work, LINES, think=lambda: 0.03)


def test_an_opening_that_fails_leaves_the_task_as_before(monkeypatch, tmp_path):
    async def work(there, provider, brain):
        with pytest.raises(_openai_socket.NoSocket):
            await provider.warm()
        assert (await brain.run("check")).status == "done"
        assert there.asked[0]["how"] == "http"

    warmed(monkeypatch, tmp_path, work, upgrades=False)


def test_nothing_opens_without_a_key_or_with_it_off(monkeypatch, tmp_path):
    async def work(there, provider, brain):
        off = set_up(SPECS["openai"], there.url, monkeypatch, tmp_path, Config(send_only_new=[])).provider
        await off.warm()
        provider.api_key = None
        monkeypatch.delenv("OPENAI_API_KEY", raising=False)
        await provider.warm()
        assert there.opened == 0

    warmed(monkeypatch, tmp_path, work)


def test_the_brain_keeps_one_open_while_it_runs(monkeypatch, tmp_path):
    """Before any session: the client still asks its user."""
    monkeypatch.setenv("OPENAI_API_KEY", KEY)
    stay = server._stay_connected
    monkeypatch.setattr(server, "_stay_connected", lambda cfg: stay(cfg, every=0.05))

    async def go():
        there = await Vendor([]).serve()
        cfg = Config(provider=SPECS["openai"], send_only_new=["openai"], base_urls={"openai": there.url})
        up = asyncio.Event()
        brain = asyncio.create_task(server.serve("127.0.0.1", 0, cfg, on_listening=up.set))
        async with asyncio.timeout(10):
            await up.wait()
            await asyncio.sleep(0.4)
            assert there.opened == there.open == 1
            [ws] = [ws for (url, _), (ws, *_) in _openai_socket._idle.items() if there.url[4:] in url]
            ws.transport.abort()  # the computer slept
            await asyncio.sleep(0.4)
            assert there.opened == 2 and there.open == 1 and not brain.done()
        brain.cancel()
        await asyncio.gather(brain, return_exceptions=True)
        await _http.aclose_all()
        there.listener.close()

    asyncio.run(go())


def test_after_sleep_the_old_one_is_not_trusted(monkeypatch, tmp_path):
    clock = iter([0, 5, 5, 3605, 3605, 3610, 3610, 3615])  # the computer slept for an hour in the second pause
    monkeypatch.setattr(server, "time", SimpleNamespace(time=lambda: next(clock)))
    said = []

    async def work(there, provider, brain):
        class Watched:
            async def warm(self, slept):
                said.append(slept)
                await provider.warm(slept)
                await asyncio.sleep(0.02)
                assert there.open == 1

        monkeypatch.setattr(server, "get_provider", lambda *a: Watched())
        keeper = asyncio.create_task(server._stay_connected(Config(), every=0.01))
        while len(said) < 4:
            await asyncio.sleep(0.01)
        keeper.cancel()
        assert said == [False, False, True, False] and there.opened == 2

    warmed(monkeypatch, tmp_path, work)


def test_offline_it_tries_less_often_and_says_so_once(monkeypatch, capsys):
    tries, waits = [], []

    class Offline:
        async def warm(self, slept):
            tries.append(slept)
            if len(tries) != 5:  # online for a moment
                raise _openai_socket.NoSocket("no network " + KEY)

    async def sleep(seconds):
        waits.append(seconds)
        if len(waits) == 7:
            raise asyncio.CancelledError

    monkeypatch.setattr(server, "get_provider", lambda *a: Offline())
    monkeypatch.setattr(server, "asyncio", SimpleNamespace(sleep=sleep))
    with pytest.raises(asyncio.CancelledError):
        asyncio.run(server._stay_connected(Config(), every=5, longest=30))
    assert waits == [10, 20, 30, 30, 5, 10, 20]
    out = "".join(capsys.readouterr())
    assert out.count("no connection to OpenAI ahead of the next task: NoSocket") == 2 and KEY not in out


def test_no_websocket_there_means_http_from_then_on(plain, monkeypatch, tmp_path, caplog):
    there, brain, result, _ = run("openai", monkeypatch, tmp_path, upgrades=False)
    assert result.status == "done" and there.refused_upgrades == 1
    assert sent(there) == sent(plain("openai")[0]) and not any(is_new(a) for a in there.asked)
    assert "no WebSocket" in caplog.text and "426" in caplog.text


@both
@pytest.mark.parametrize("gone", ["kept", "expired", "refused", "down"])
def test_a_run_goes_on_from_where_it_was_after_a_long_wait_for_the_user(vendor, gone, monkeypatch, tmp_path):
    """While the user fetches a code the vendor may drop the conversation
    ("expired"), then not take it again whole ("refused"), or be away ("down")."""
    if gone != "kept":
        monkeypatch.setattr(_http, "LIMITS", _http.httpx.Limits(keepalive_expiry=0.05))
    no = {"refused": (400, {"message": "too long"}), "down": (503, {"message": "away"})}.get(gone)

    def ready(there, brain):
        async def answer(question):
            await asyncio.sleep(0.3)
            if gone == "expired":
                there.trouble[2] = "lose"
            return "yes"

        brain.ask_user = answer
        brain._blip_sleep = lambda s: asyncio.sleep(0)

    lines = ["w 1\n", "pu(Type the code, then yes)\nw 2\n", "w 3\n", "w 4\n", "done ok\n"]
    if no:
        lines.insert(2, "never said\n")
    there, brain, result, _ = run(
        vendor, monkeypatch, tmp_path, lines=lines, trouble={2: no} if no else {}, brain_ready=ready
    )
    assert result.status == "done", brain.printed
    assert [c.split("  ")[1] for c in ran(brain)] == [
        "wait 1",
        "pu(Type the code, then yes)",
        "wait 2",
        "wait 3",
        "wait 4",
        "done ok",
    ]
    after = [a for a in there.asked if a.get("whole")][-3]  # the step that said "w 3"
    read = json.dumps(after["whole"])
    assert "check the totals" in read and "the user said yes" in read
    # Kept or sent again: with every reply before it. OpenAI refusing that too
    # gets this screen alone, with the task; Anthropic's thread is made anew.
    assert read.count('"role": "assistant"') == (0 if (gone, vendor) == ("refused", "openai") else 2)


def test_the_socket_closes_when_no_step_comes(monkeypatch, tmp_path):
    monkeypatch.setattr(_http, "LIMITS", _http.httpx.Limits(keepalive_expiry=0.05))

    async def go():
        there = await Vendor(["w 1\n"]).serve()
        p = set_up(SPECS["openai"], there.url, monkeypatch, tmp_path, Config(send_only_new=["openai"])).provider
        said = [Message("user", "a", cache=True)]
        reply = "".join([t async for t in p.stream(said)])
        assert there.open == 1
        await asyncio.sleep(0.2)
        assert there.open == 0, "nothing of the screen stays in the vendor's memory"
        said = [*said, Message("assistant", reply), Message("user", "b", cache=True)]
        assert [t async for t in p.stream(said)] == ["w 1\n"]
        assert not is_new(there.asked[1])
        await _http.aclose_all()
        there.listener.close()

    asyncio.run(go())


def test_a_silent_socket_is_an_error_not_a_hang(monkeypatch, tmp_path):
    async def go():
        there = await Vendor(["w 1\n"], trouble={0: "hang"}).serve()
        p = set_up(SPECS["openai"], there.url, monkeypatch, tmp_path, Config(send_only_new=["openai"])).provider
        p.socket.timeout = 0.1
        with pytest.raises(ProviderError, match="sent nothing for") as e:
            async for _ in p.stream([Message("user", "a", cache=True)]):
                pass
        assert e.value.status == 504, "one that the brain tries again"
        async with asyncio.timeout(2):
            await there.gone.wait()
        there.listener.close()

    asyncio.run(go())


def test_a_socket_that_stops_taking_the_request_is_an_error_not_a_hang(monkeypatch, tmp_path):
    class Deaf(Vendor):
        async def reply(self, *a):
            self.asked.append(None)
            return False

        async def handle(self, reader, writer):
            real = writer.write

            def write(data):  # says yes to the WebSocket and reads nothing after that
                real(data)
                writer.transport.pause_reading()

            writer.write = write
            await super().handle(reader, writer)

    async def go():
        there = await Deaf(["w 1\n"]).serve()
        p = set_up(SPECS["openai"], there.url, monkeypatch, tmp_path, Config(send_only_new=["openai"])).provider
        p.socket.write_timeout, p.socket.timeout = 0.3, 1.0
        large = Frame(os.urandom(12_000_000), 1280, 800, 0.0)  # more than the system's buffers take
        # Windows takes one write of any size at once, so there only the silence after it can end the wait.
        says = "did not take the whole request" + ("|sent nothing for" if sys.platform == "win32" else "")
        with pytest.raises(ProviderError, match=says) as e:
            async with asyncio.timeout(20):
                async for _ in p.stream([Message("user", "a", (large,), cache=True)]):
                    pass
        assert e.value.status == 504, "one that the brain tries again"
        loop = asyncio.get_running_loop()
        assert not there.asked and not [ws for ws in _http.sockets if ws.loop is loop], "closed, not kept"
        there.listener.close()

    asyncio.run(go())


REFUSALS = {
    "wrong key": ((401, {"code": "invalid_api_key", "message": f"Incorrect API key: {KEY}"}), "HTTP 401"),
    "too busy": ((429, {"code": "rate_limit_exceeded", "message": f"Slow down {KEY}"}), "HTTP 429"),
    "no such model": ((404, {"code": "model_not_found", "message": f"no model for {KEY}"}), "HTTP 404"),
}


@both
@pytest.mark.parametrize("what", REFUSALS)
def test_a_refusal_is_told_as_before_and_never_shows_the_key(vendor, what, monkeypatch, tmp_path, caplog):
    caplog.set_level(logging.DEBUG)
    trouble, said = REFUSALS[what]
    monkeypatch.setattr("freefall.providers.base.BLIP_WAIT_S", 0.01)
    there, brain, result, _ = run(vendor, monkeypatch, tmp_path, trouble={n: trouble for n in range(9)})
    assert result.status == "error" and said in result.error
    logs = caplog.text + "\n".join(brain.printed) + brain.telemetry.path.read_text(encoding="utf-8")
    assert KEY not in logs + str(result)


def test_a_refused_effort_is_asked_without_it_over_the_socket(monkeypatch, tmp_path):
    no = (400, {"code": "unsupported_value", "message": "not supported", "param": "reasoning.effort"})
    there, _, result, _ = run("openai", monkeypatch, tmp_path, trouble={0: no})
    assert result.status == "done"
    assert ["reasoning" in a["body"] for a in there.asked] == [True] + [False] * 6
    assert [is_new(a) for a in there.asked] == [False, False] + [True] * 5


@pytest.mark.parametrize("status", [400, 404])
def test_no_threads_there_means_whole_conversations_from_then_on(status, plain, monkeypatch, tmp_path, caplog):
    details = {"error_code": "thread_unsupported_request"}
    no = (status, {"type": "invalid_request_error", "message": "no threads", "details": details})
    there, _, result, _ = run("anthropic", monkeypatch, tmp_path, trouble={0: no})
    assert result.status == "done"
    assert ["thread" in a["body"] for a in there.asked] == [True] + [False] * 6
    assert sent(there)[-6:] == sent(plain("anthropic")[0]) and "no message threads" in caplog.text


def test_a_conversation_lost_twice_in_a_row_goes_on_without_threads(monkeypatch, tmp_path):
    there, _, result, _ = run("anthropic", monkeypatch, tmp_path, trouble={1: "lose", 3: "lose"})
    assert result.status == "done"
    kinds = [(a["body"].get("thread") or {}).get("type") for a in there.asked]
    assert kinds == ["create", "continue", "create", "continue", None, None, None, None]


def test_one_question_without_a_conversation_is_not_kept(monkeypatch, tmp_path):
    async def go(vendor):
        there = await Vendor(["ok\n"]).serve()
        p = set_up(SPECS[vendor], there.url, monkeypatch, tmp_path, Config(send_only_new=[vendor])).provider
        assert [t async for t in p.stream([Message("user", "hi")])] == ["ok\n"]
        await _http.aclose_all()
        there.listener.close()
        return there.asked[0]

    for vendor in SPECS:
        asked = asyncio.run(go(vendor))
        assert asked["how"] == "http" and "thread" not in asked["body"]


def test_only_the_same_conversation_goes_on():
    a, b, c = frame(screen()), frame(screen((DOT, "red"))), Message("user", "c")
    kept = Kept("id", [Message("system", "s"), Message("user", "u", (a,), cache=True), Message("assistant", "r")])
    same = [Message("system", "s"), Message("user", "u", (a,)), Message("assistant", "r")]
    assert kept.rest([*same, c]) == [c]
    assert kept.rest(same) is None and kept.rest([]) is None
    for n, other in [(0, Message("system", "t")), (1, Message("user", "u", (b,))), (2, Message("assistant", "r2"))]:
        assert kept.rest([*same[:n], other, *same[n + 1 :], c]) is None


def test_it_is_on_for_openai_and_the_user_decides(monkeypatch, tmp_path):
    assert Config().send_only_new == ["openai"]
    mine = tmp_path / "config.toml"
    monkeypatch.setattr(config_module, "CONFIG_PATHS", [mine])
    for raw, want in [("openai, anthropic", ["openai", "anthropic"]), ("anthropic", ["anthropic"]), (",", [])]:
        monkeypatch.setenv("FREEFALL_SEND_ONLY_NEW", raw)
        assert load_config().send_only_new == want
    monkeypatch.delenv("FREEFALL_SEND_ONLY_NEW")
    mine.write_text("send_only_new = []\n", encoding="utf-8")
    assert load_config().send_only_new == [], "off in the user's own file"
    monkeypatch.setenv("FREEFALL_SEND_ONLY_NEW", "opnai")
    with pytest.raises(ConfigError, match="opnai"):
        load_config()


def test_a_cloned_repo_cannot_change_it(tmp_path, monkeypatch, capsys):
    monkeypatch.delenv("FREEFALL_SEND_ONLY_NEW", raising=False)
    (tmp_path / "freefall.toml").write_text('send_only_new = ["openai", "anthropic"]\n', encoding="utf-8")
    monkeypatch.chdir(tmp_path)
    monkeypatch.setattr(config_module, "CONFIG_PATHS", [config_module.CWD_CONFIG])
    assert load_config().send_only_new == ["openai"]
    assert "send_only_new" in capsys.readouterr().err
