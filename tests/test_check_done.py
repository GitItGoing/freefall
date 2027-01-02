"""Before a task ends because the model wants it to, the same model checks the
whole task once more (check_done). And what it writes to the user on the way is
not sent: only a question, what blocks it, and the result. No model calls."""

import asyncio
import json

import pytest

from freefall.config import Config, load_config
from freefall.providers.base import ProviderError
from freefall.providers.fake import FakeProvider

from test_brain import make
from test_elements import client as guide_client
from test_server import ack, client, send

TASK = "find 10 apartments in Boston under 5k"
CLICK = "click 10 10\n"
DONE, SAY = 'done "found 2"\n', 'say "I found 2 so far"\n'


def run(script, task=TASK, ready=None, **cfg):
    settings = {"dry_run": False, "app_response_timeout_s": 0.01, "max_turns": 8, "check_done": True, **cfg}
    brain, provider, backend, _ = make(script, **settings)
    if ready:
        ready(brain, provider)
    result = asyncio.run(brain.run(task))
    told = [c["messages"][-1].content for c in provider.calls]
    clicks = sum(e.kind == "mouse_down" for e in backend.posted)
    return result, told, clicks


def test_done_is_checked_against_the_whole_task_once():
    result, told, _ = run([DONE, 'done "found 10"\n'])
    assert (result.status, result.summary, result.turns) == ("done", "found 10", 2)
    assert "found 2" in told[1] and TASK in told[1]
    assert "You wrote done" not in told[0] and "(ok)" not in told[1], "it is not among the lines that ran"


PROOF = "n windows: photo 10 shows glass from the floor to the ceiling\n"


def test_done_with_a_proof_for_every_part_ends_the_task():
    result, told, _ = run([DONE, PROOF + DONE])
    assert (result.status, len(told)) == ("done", 2)
    assert "MISSING" in told[1]


def test_done_next_to_a_part_it_calls_missing_is_not_taken():
    script = [DONE, PROOF + "n price: MISSING\n" + DONE, CLICK, DONE, PROOF + 'done "found 10"\n']
    result, told, clicks = run(script)
    assert (result.status, result.summary, clicks, len(told)) == ("done", "found 10", 1, 5)
    assert "MISSING" in told[2] and "say" in told[2]


def test_a_part_that_stays_missing_ends_with_what_blocks_it_or_the_last_step():
    missing = "n price: MISSING\n"
    result, told, _ = run([DONE, missing + DONE, missing + 'say "No price is shown anywhere"\n'])
    assert (result.status, result.summary) == ("asked", "No price is shown anywhere")
    result, told, _ = run([DONE, missing + DONE], max_turns=6)
    assert (result.status, len(told)) == ("done", 6), "no step is left"


def test_a_task_that_is_not_finished_goes_on_and_is_checked_again():
    result, told, clicks = run([DONE, CLICK, 'done "found 10"\n'])
    assert (result.status, result.summary, clicks) == ("done", "found 10", 1)
    assert ["You wrote done" in t for t in told] == [False, True, False, True]


def test_when_a_part_stayed_missing_it_has_to_look_somewhere_new():
    script = [DONE, "n windows: MISSING\n" + CLICK, DONE, "click 20 20\n", DONE, PROOF + DONE]
    _, told, _ = run(script, max_turns=12)
    assert ["n TRIED" in t for t in told] == [False, False, False, True, False, True]


def test_work_in_the_checking_reply_is_checked_too():
    result, told, clicks = run([DONE, CLICK + 'done "found 3"\n', 'done "found 3"\n'])
    assert (result.status, clicks, len(told)) == ("done", 1, 3)


def test_the_same_lines_and_done_again_do_not_go_round_for_ever():
    result, told, clicks = run([CLICK + DONE])
    assert (result.status, clicks, len(told)) == ("done", 2, 2)


def test_a_reply_with_only_a_message_does_not_end_the_task_early():
    result, told, clicks = run([SAY, CLICK, DONE, DONE])
    assert (result.status, clicks) == ("done", 1)
    assert "I found 2 so far" in told[1] and TASK in told[1]


def test_a_question_that_stands_after_the_check_reaches_the_user():
    result, told, _ = run(['say "Which city?"\n', 'say "Boston in the US"\nsay "or the UK?"\n'])
    assert (result.status, result.summary, len(told)) == ("asked", "Boston in the US or the UK?", 2)


def test_done_and_a_message_in_turn_do_not_go_round_for_ever():
    result, told, _ = run([DONE, SAY, DONE])
    assert result.status == "done" and len(told) == 3


@pytest.mark.parametrize("cfg", [{"check_done": False}, {"dry_run": True}, {"max_turns": 1}])
def test_no_check_when_it_is_off_or_nothing_can_run_or_no_step_is_left(cfg):
    result, told, _ = run(DONE, **cfg)
    assert (result.status, result.summary, len(told)) == ("done", "found 2", 1)


@pytest.mark.parametrize("cfg, status", [({"max_turns": 4}, "max_turns"), ({"max_seconds": 0.5}, "timeout")])
def test_what_was_found_is_not_lost_when_the_steps_or_the_time_run_out(cfg, status):
    script = [DONE, *(f"click {i} 10\nw 100\n" for i in range(10, 90))]
    result, *_ = run(script, **{"max_turns": 90, **cfg})
    assert (result.status, result.said) == (status, "found 2")


@pytest.mark.parametrize("end", ["error", "stopped"])
def test_what_was_found_is_not_lost_when_the_model_fails_or_the_user_stops(end):
    def ready(brain, provider):
        stream = provider.stream

        def then_end(messages, **kw):
            if len(provider.calls) == 2:
                if end == "error":
                    raise ProviderError("no credit left", status=402)
                brain.killswitch.trigger("user")
            return stream(messages, **kw)

        provider.stream = then_end

    result, *_ = run([DONE, CLICK, CLICK, CLICK], ready=ready)
    assert (result.status, result.said) == (end, "found 2")


def test_the_check_comes_without_a_step_limit_too():
    result, told, _ = run([DONE, DONE], max_turns=0)
    assert (result.status, result.turns) == ("done", 2)


def test_nothing_is_told_when_it_never_had_a_result():
    result, *_ = run([f"click {i} 10\n" for i in range(10, 20)], max_turns=3)
    assert (result.status, result.said) == ("max_turns", "")


def test_guide_answers_without_a_check():
    result, told, _ = run('say "Top left."\npoint 10 10\n', guide=True)
    assert result.status == "done" and len(told) == 1


def test_a_check_the_model_cannot_answer_is_an_error_that_says_what_it_claimed():
    def ready(brain, provider):
        whole = provider.stream

        async def stream(*a, **kw):
            if provider.calls:
                raise ValueError("no more answers")
            async for piece in whole(*a, **kw):
                yield piece

        provider.stream = stream

    result, *_ = run(DONE, ready=ready)
    assert result.status == "error" and "no more answers" in result.error and "found 2" in result.error


def test_a_stop_during_the_check_is_a_stop():
    def ready(brain, provider):
        settle = brain._settle

        async def stop():
            await settle()
            brain.killswitch.trigger("Esc twice")

        brain._settle = stop

    assert run(DONE, ready=ready)[0].status == "stopped"


def test_it_is_on_unless_turned_off(monkeypatch, tmp_path):
    assert Config().check_done is True
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("FREEFALL_CHECK_DONE", "0")
    assert load_config().check_done is False


def connect(mode):
    return guide_client(mode=mode) if mode == "guide" else client(mode, drive_consent=True)


def session(script, monkeypatch, mode="drive", state="done", slow=0.0, silent=None):
    """What a client is told during one task: say lines, and the task's last note."""
    planner = FakeProvider(script=script, first_token_s=slow)
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: planner)

    async def go():
        said = []
        async with connect(mode) as (ws, s):
            s.cfg.max_seconds = Config.max_seconds
            s.cfg.provider = "ollama:some-model"  # the test's own model counts as the scripted demo otherwise
            emit = s.emit

            async def seen(kind, **data):
                if kind == "say":
                    said.append(data["text"])
                if kind == "task.updated":
                    planner.scripts = [text.replace("ID", str(data["task_id"])) for text in planner.scripts]
                return await emit(kind, **data)

            s.emit = seen
            request = s.request
            if silent:  # 30 s are too long for a test
                s.request = lambda key, kind, timeout, **data: request(key, kind, 0.3, **data)
            await send(ws, "input.text.append", text=TASK)
            async with asyncio.timeout(10):
                while True:
                    event = json.loads(await ws.recv())
                    data = event["data"]
                    if event["type"] == "computer.commands":
                        if silent is None or not data["cmds"][0]["line"].startswith(silent):
                            await ack(ws, data["cmds"][0])
                    elif event["type"] == "task.updated" and data["state"] == state:
                        return said, data["notes"][-1], len(planner.calls)

    return asyncio.run(go())


def test_updates_on_the_way_are_not_sent_but_the_result_is(monkeypatch):
    said, note, calls = session(['say "Looking now"\nwait 1\n', DONE, 'done "found 10"\n'], monkeypatch)
    assert (said, note, calls) == ([], "found 10", 3)


def test_a_task_the_model_ticks_off_itself_is_not_done_for_the_client_yet(monkeypatch):
    said, note, calls = session(["task done ID\n", "wait 1\n", DONE, 'done "found 10"\n'], monkeypatch)
    assert (said, note, calls) == ([], "found 10", 4)


def test_an_answer_written_next_to_the_last_done_is_sent(monkeypatch):
    last = 'say "It says 42."\ndone "answered"\n'
    said, note, calls = session(['say "Reading"\nwait 1\n', last], monkeypatch)
    assert (said, note, calls) == (["It says 42."], "answered", 3)


def test_a_question_is_sent_once_and_only_after_the_check(monkeypatch):
    said, note, calls = session(['say "Which Boston?"\n'], monkeypatch)
    assert (said, note, calls) == (["Which Boston?"], "Which Boston?", 2)


def test_the_user_is_told_what_was_found_before_the_limit(monkeypatch):
    monkeypatch.setattr(Config, "turns_for", lambda *_: 3)
    said, note, calls = session([DONE, "wait 1\n", "wait 2\n"], monkeypatch, state="stopped")
    assert said == ["found 2"] and "without finishing" in note and calls == 3


def test_the_user_is_told_what_was_found_before_the_time_was_up(monkeypatch):
    monkeypatch.setattr("freefall.config.Config.max_seconds", 0.5)
    said, note, calls = session(
        [DONE, *(f"wait {i}\n" for i in range(100, 200))], monkeypatch, state="stopped", slow=0.1
    )
    assert said == ["found 2"] and "time limit" in note


def test_the_user_is_told_what_was_found_before_the_app_stopped_answering(monkeypatch):
    for script, silent in (([DONE, "click 10 10\n"], "click"), ([DONE], "done")):
        said, note, _ = session(script, monkeypatch, state="stopped", silent=silent)
        assert said == ["found 2"] and "did not answer" in note


def test_guide_still_speaks(monkeypatch):
    assert session('say "Top left."\npoint 10 10\n', monkeypatch, mode="guide")[0] == ["Top left."]
