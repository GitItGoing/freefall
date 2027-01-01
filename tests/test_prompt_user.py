"""`pu(question)`: the one question Freefall puts to the user, asked by the
model itself. Yes runs the lines after it; anything else skips them, and the
task goes on. No model calls, no OS input.
"""

import asyncio
import json

import pytest

from freefall.brain.loop import ANSWER_GRACE_S, NO, NO_ANSWER, NOBODY, RETURN_KEYCODES, YES
from freefall.commands import Command, Rejected, parse_line

from test_brain import make
from test_server import ack, client, send, until


@pytest.mark.parametrize(
    "line, question",
    [
        ("pu(Delete the 3 old reports?)", "Delete the 3 old reports?"),
        ("pu (Delete it?)", "Delete it?"),
        ('pu("Delete it?")', "Delete it?"),
        ("pu(Delete it?", "Delete it?"),
        ("- pu(Delete it?)", "Delete it?"),
        ("`pu(Delete it?)`", "Delete it?"),
        ("PU(Delete it?)", "Delete it?"),
        ("pu(Send it (to all) now?)", "Send it (to all) now?"),
        ("pu(Send it (to all) now?", "Send it (to all) now?"),
        ('pu(Type "yes" and "no"?)', 'Type "yes" and "no"?'),
        ("pu(Rapport löschen? 削除?)", "Rapport löschen? 削除?"),
        ("pu(Clear it?\x1b[2J)", "Clear it? [2J"),  # no terminal codes in a question
    ],
)
def test_the_question_is_what_stands_between_the_brackets(line, question):
    cmd = parse_line(line)
    assert isinstance(cmd, Command) and cmd.verb == "pu"
    assert cmd.args["text"] == question


@pytest.mark.parametrize("line", ["pu()", "pu(   )", 'pu("")', "pu", "pu("])
def test_an_empty_question_is_an_error_the_model_hears_about(line):
    got = parse_line(line)
    assert isinstance(got, Rejected) and "pu needs a question" in got.reason


def run(script, *answers, **cfg):
    """One run whose questions get `answers` in order."""
    brain, provider, backend, _ = make(script, **{"dry_run": False, "app_response_timeout_s": 0.01, **cfg})
    asked, left = [], list(answers)

    async def ask(question):
        asked.append(question)
        answer = left.pop(0)
        return await answer(brain) if callable(answer) else answer

    brain.ask_user = ask
    result = asyncio.run(brain.run("tidy up"))
    typed = "".join(e.text or "" for e in backend.posted if getattr(e, "text", None))
    told = "\n".join(str(m.content) for m in provider.calls[1]["messages"]) if len(provider.calls) > 1 else ""
    return result, asked, typed, told


def test_yes_runs_the_lines_after_it_in_the_same_reply():
    result, asked, typed, _ = run('type "a"\npu(Go on?)\ntype "b"\ndone "x"\n', YES)
    assert (asked, typed, result.status) == (["Go on?"], "ab", "done")


@pytest.mark.parametrize("answer, said", [(NO, "said no"), (NO_ANSWER, "nobody answered"), (NOBODY, "nobody could")])
def test_anything_but_yes_skips_the_rest_and_the_task_goes_on(answer, said):
    result, asked, typed, told = run(['type "a"\npu(Go on?)\ntype "b"\ndone "x"\n', 'type "c"\ndone "y"\n'], answer)
    assert asked == ["Go on?"] and typed == "ac"
    assert result.status == "done" and result.summary == "y"
    assert "pu(Go on?)" in told and said in told


def test_two_questions_in_one_reply():
    _, asked, typed, _ = run(['pu(One?)\ntype "a"\npu(Two?)\ntype "b"\n', 'done "x"\n'], YES, NO)
    assert asked == ["One?", "Two?"] and typed == "a"


def test_a_question_that_fails_counts_as_nobody_asked():
    async def broken(brain):
        raise RuntimeError("no display")

    result, _, typed, told = run(['pu(Go on?)\ntype "b"\n', 'done "x"\n'], broken)
    assert typed == "" and result.status == "done" and "nobody could be asked" in told


def test_a_stop_while_it_waits_ends_the_run():
    async def stopped(brain):
        brain.killswitch.trigger("Esc twice")
        return YES

    result, _, typed, _ = run('pu(Go on?)\ntype "b"\ndone "x"\n', stopped)
    assert typed == "" and result.status == "stopped"


def test_the_keys_that_answer_are_not_a_takeover():
    async def typed_yes(brain):
        for key in (16, 0, min(RETURN_KEYCODES)):
            brain.interrupt("user key_down", key)
        brain.interrupt("user mouse_move")
        return YES

    result, _, typed, _ = run('pu(Go on?)\ntype "b"\ndone "x"\n', typed_yes)
    assert typed == "b" and result.status == "done"


def test_only_a_late_return_still_belongs_to_the_answer():
    brain, *_ = make("")
    brain._asked_t, brain._answered_t = 10.0, 20.0
    brain.interrupt("user key_down", min(RETURN_KEYCODES), at=20.0 + ANSWER_GRACE_S / 2)
    assert brain.takeovers == 0
    brain.interrupt("user key_down", 0, at=20.0 + ANSWER_GRACE_S / 2)
    assert brain.takeovers == 1


def test_waiting_does_not_use_up_the_time_limit():
    async def slow(brain):
        await asyncio.sleep(0.4)
        return YES

    result, _, typed, _ = run('pu(Go on?)\ntype "b"\ndone "x"\n', slow, max_seconds=0.3)
    assert typed == "b" and result.status == "done"


def test_the_apps_time_limit_waits_too_and_direct_lines_ask_after_a_task(monkeypatch):
    from freefall.providers.fake import FakeProvider

    planner = FakeProvider(script=['pu(Go on?)\nclick 10 10\ndone "x"\n'])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)

    async def go():
        async with client() as (ws, s):
            s.cfg.max_seconds = 0.5
            await send(ws, "input.text.append", text="Tidy up.")
            d = await until(ws, "confirm.request")
            await asyncio.sleep(0.7)
            await send(ws, "confirm.reply", confirm_id=d["confirm_id"], approved=True)
            for line in ("click 10 10", 'done "x"'):
                c = (await until(ws, "computer.commands"))["cmds"][0]
                assert c["line"] == line
                await ack(ws, c)
            await until(ws, "task.updated", state="done")
            await s.job
            # The finished task's time limit is out of the way of a later question.
            work = asyncio.create_task(s.call("act", lines=["pu(And this?)", "click 20 20"]))
            d = await until(ws, "confirm.request")
            assert d["summary"] == "And this?"
            await send(ws, "confirm.reply", confirm_id=d["confirm_id"], approved=False)
            assert (await asyncio.wait_for(work, 3)) == ["pu(And this?) (the user said no)"]

    asyncio.run(go())


@pytest.mark.parametrize("approved", [True, False])
def test_the_client_shows_the_question_word_for_word(monkeypatch, approved):
    from freefall.providers.fake import FakeProvider

    planner = FakeProvider(script=['pu(Delete "old" (3)?)\nclick 10 10\ndone "x"\n', 'done "y"\n'])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)

    async def go():
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="Tidy up.")
            d = await until(ws, "confirm.request")
            assert d["summary"] == 'Delete "old" (3)?' and d["countdown_s"] == 3600, "time to fetch a code"
            await send(ws, "confirm.reply", confirm_id=d["confirm_id"], approved=approved)
            return d

    asyncio.run(go())


DRAG = "h shift\nm 5 6\nh mouse {}\nm 50 60\n"
DOWN = ["hold shift", "move 5 6", "hold mouse {}", "move 50 60"]
UP = ["release shift", "move 5 6", "release mouse{}"]


def lines_around(monkeypatch, first, answer):
    """The lines a client gets before the question and after its answer,
    and what the model reads next. `answer` replies to the question."""
    from freefall.providers.fake import FakeProvider

    planner = FakeProvider(script=[first, 'done "x"\n'])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)
    before, after = [], []

    async def go():
        async with client() as (ws, s), asyncio.timeout(10):
            await send(ws, "input.text.append", text="Tidy up.")
            now = before
            while True:
                event = json.loads(await ws.recv())
                data = event["data"]
                if event["type"] == "confirm.request":
                    now = after
                    await answer(ws, data["confirm_id"])
                elif event["type"] == "computer.commands":
                    now.append(data["cmds"][0]["line"])
                    await ack(ws, data["cmds"][0])
                elif event["type"] == "task.updated" and data["state"] in ("done", "stopped"):
                    return data["state"]

    state = asyncio.run(go())
    told = str(planner.calls[1]["messages"][-1].content) if len(planner.calls) > 1 else ""
    return before, after, state, told


def reply(approved):
    return lambda ws, key: send(ws, "confirm.reply", confirm_id=key, approved=approved)


@pytest.mark.parametrize("button, up", [("left", ""), ("right", " right")])
def test_what_is_held_goes_up_before_the_question_and_down_again_after_a_yes(monkeypatch, button, up):
    # Held, it would turn the user's click or `y` into something else.
    drag, down = DRAG.format(button), [line.format(button) for line in DOWN]
    let_go = [line.format(up) for line in UP]
    script = drag + f"pu(Drop it?)\nu mouse {button}\nu shift\n"
    before, after, state, _ = lines_around(monkeypatch, script, reply(True))
    assert before == down + let_go
    assert after == [*down, f"release mouse {button}", "release shift", 'done "x"'] and state == "done"
    before, after, state, told = lines_around(monkeypatch, script, reply(False))
    assert before == down + let_go and after == ['done "x"'] and state == "done"
    assert "said no" in told and "still held" not in told


def test_a_button_that_went_down_at_an_unknown_place_is_not_dropped_and_the_model_hears_it(monkeypatch):
    script = "h mouse\nm 50 60\npu(Drop it?)\nu mouse\n"
    before, after, _, told = lines_around(monkeypatch, script, reply(False))
    assert before == ["hold mouse", "move 50 60"] and after == ['done "x"']
    assert "The mouse button is still held down." in told


def test_esc_twice_while_the_question_is_open_ends_the_task(monkeypatch):
    def esc(ws, _):
        return send(ws, "computer.input.nack", scope="escape", cmd_ids=[])

    before, after, state, _ = lines_around(monkeypatch, "h shift\npu(Go on?)\nc 5 6\n", esc)
    assert before == ["hold shift", "release shift"] and after == [] and state == "stopped"


def test_a_model_that_goes_silent_after_a_no_does_not_hold_up_the_task(monkeypatch):
    from freefall.providers.fake import FakeProvider

    class Silent(FakeProvider):
        async def stream(self, *args, **kwargs):
            self.calls.append(args)
            if len(self.calls) == 1:
                yield "pu(Go on?)\n"
                await asyncio.sleep(100)
            yield 'done "x"\n'

    planner = Silent(script=[""])
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)

    async def go():
        async with client() as (ws, _):
            await send(ws, "input.text.append", text="Tidy up.")
            d = await until(ws, "confirm.request")
            await send(ws, "confirm.reply", confirm_id=d["confirm_id"], approved=False)
            c = (await until(ws, "computer.commands"))["cmds"][0]
            assert c["line"] == 'done "x"'

    asyncio.run(go())


def test_a_question_that_fails_is_in_the_brains_log_with_its_traceback(monkeypatch, capsys):
    from freefall.server.session import Session

    async def broken(self, question):
        raise RuntimeError("no display")

    monkeypatch.setattr(Session, "ask", broken)
    before, after, state, told = lines_around(monkeypatch, "pu(Go on?)\nc 5 6\n", None)
    assert before == ['done "x"'] and state == "done" and "nobody could be asked" in told
    err = capsys.readouterr().err
    assert "asking failed: Traceback" in err and "in broken" in err and "RuntimeError: no display" in err
