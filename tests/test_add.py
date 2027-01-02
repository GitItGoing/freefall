"""The user adds to a task while it runs (input.text.append with add): it is
part of the task from the next step on, and the final check covers it too. No
model calls."""

import asyncio
from contextlib import asynccontextmanager

import pytest

from freefall.providers.fake import FakeProvider
from freefall.server.session import MAX_ADD_CHARS

from test_ask_early import CLICK as EARLY_CLICK
from test_ask_early import DONE as EARLY_DONE
from test_ask_early import Run, drops
from test_check_done import CLICK, DONE, TASK, run
from test_protocol_spec import errors
from test_server import ack, client, frame, send, until

MORE = "only with a washer"
ADDED = f"{TASK}\nAdded later: {MORE}"


def adding(*at, text=MORE, said=None):
    """Adds `text` while the model answers its requests number `at`."""

    def ready(brain, provider):
        stream = provider.stream

        async def answer(messages, **kw):
            n = len(provider.calls)
            if n in at:
                took = brain.add(text if len(at) == 1 else f"{text} {n}")
                if said is not None:
                    said.append(took)
            async for chunk in stream(messages, **kw):
                yield chunk

        provider.stream = answer

    return ready


def steps(told):
    return ["Added later" in t for t in told]


# ------------------------------------------------------------------ the brain
def test_what_is_added_is_in_the_next_step_and_in_the_check():
    result, told, clicks = run([CLICK, "click 20 20\n", DONE, 'done "found 10"\n'], ready=adding(0))
    assert (result.status, result.summary, clicks) == ("done", "found 10", 2)
    assert ADDED in told[1] and "just added" in told[1]
    assert "You wrote done" in told[3] and ADDED in told[3]


@pytest.mark.parametrize("ending", [DONE, 'say "Which city?"\n'])
def test_an_ending_written_without_it_does_not_end_the_task(ending):
    """Added while the model writes the reply that would end the task."""
    result, told, clicks = run([ending, ending, CLICK, DONE, DONE], ready=adding(1))
    assert (result.status, clicks) == ("done", 1)
    assert "You wrote" in told[1] and ADDED not in told[1]
    assert ADDED in told[2] and "You wrote" not in told[2], "a step on the whole task, not the end of a check"
    assert "You wrote done" in told[4], "checked again, now with what was added"


def test_an_ending_written_without_it_does_not_end_the_task_when_the_check_is_off():
    result, told, _ = run([DONE, 'done "found 10"\n'], ready=adding(0), check_done=False)
    assert (result.status, result.summary, len(told)) == ("done", "found 10", 2)


def test_two_additions_stay_in_order():
    _, told, _ = run([CLICK, "click 20 20\n", "click 30 30\n", DONE, DONE], ready=adding(0, 1))
    assert f"{TASK}\nAdded later: {MORE} 0\nAdded later: {MORE} 1" in told[2]


def test_it_is_still_known_after_old_pictures_are_let_go_of():
    clicks = [f"click {i} 10\n" for i in range(10, 40)]
    _, told, _ = run([*clicks, DONE, DONE], ready=adding(0), max_turns=0, context_tokens=4_000)
    full = [t for t in told[2:] if t.startswith("Task:")]
    assert full and all(ADDED in t for t in full)


def test_nothing_is_taken_once_the_task_ended():
    took = []

    def ready(brain, provider):
        ending = brain._let_go_before_exit

        async def let_go(why):
            if why.startswith("run ended"):
                took.append(brain.add(MORE))
            await ending(why)

        brain._let_go_before_exit = let_go

    result, *_ = run([DONE, DONE], ready=ready)
    assert took == [False] and result.status == "done"


def test_a_stopped_task_takes_nothing():
    took = []

    def ready(brain, provider):
        adding(0, said=took)(brain, provider)
        brain.killswitch.trigger("user")
        took.append(brain.add(MORE))

    result, *_ = run([CLICK], ready=ready)
    assert result.status == "stopped" and not any(took)


def test_a_request_sent_early_without_it_is_dropped():
    early = Run([EARLY_CLICK, ["click 666 66\n", "click 20 20\n"], EARLY_DONE], drops)
    settle = early.brain._settle_and_ask

    async def settled(turn):
        await settle(turn)
        if turn == 2:
            assert early.brain._early
            early.brain.add(MORE)

    early.brain._settle_and_ask = settled
    early()
    assert early.result.status == "done"
    assert not any("click 666" in line for line in early.ran)
    first, again = early.model.bodies(2)
    assert MORE not in str(first) and MORE in str(again)


# ----------------------------------------------------------------- the server
def planner(monkeypatch, *script):
    """A model that answers only when `go` is set."""
    fake = FakeProvider(script=list(script))
    fake.go = asyncio.Event()
    stream = fake.stream

    async def answer(messages, **kw):
        await fake.go.wait()
        async for chunk in stream(messages, **kw):
            yield chunk

    fake.stream = answer
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: fake)
    return fake


async def refused(ws, code="add_refused"):
    return (await until(ws, "error", code=code))["message"]


def test_a_running_task_takes_it_and_shows_it_in_its_title(monkeypatch):
    async def go():
        fake = planner(monkeypatch, 'done "one"', 'done "both"')
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="first")
            task = await until(ws, "task.updated", title="first")
            await send(ws, "input.text.append", text="  second\n thing ", add=True)
            title = "first\nAdded later: second thing"
            assert (await until(ws, "task.updated", title=title))["task_id"] == task["task_id"]
            fake.go.set()
            for line in ('done "one"', 'done "both"'):  # the first was written without it
                command = (await until(ws, "computer.commands"))["cmds"][0]
                assert command["line"] == line
                await ack(ws, command)
            await until(ws, "task.updated", state="done", title=title)
            assert len(s.tasks.list()) == 1, "no second task"
            told = fake.calls[-1]["messages"][-1].content
            assert title in told and "Tasks:" not in told

    asyncio.run(go())


def test_it_is_taken_before_the_model_was_asked_at_all(monkeypatch):
    """The task waits for the first picture after a stop."""

    async def go():
        fake = planner(monkeypatch, 'done "ok"')
        async with client() as (ws, s):
            s.fresh_after = s.clock.now()
            await send(ws, "input.text.append", text="first")
            await until(ws, "computer.label.updated", label="Thinking")
            await send(ws, "input.text.append", text="second", add=True)
            await until(ws, "task.updated", title="first\nAdded later: second")
            fake.go.set()
            await asyncio.sleep(0.02)
            await ws.send(frame(18))
            await ack(ws, (await until(ws, "computer.commands"))["cmds"][0])
            await until(ws, "task.updated", state="done")
            assert "Added later: second" in fake.calls[0]["messages"][-1].content

    asyncio.run(go())


def test_after_the_end_it_is_refused_and_never_a_new_task(monkeypatch):
    async def go():
        fake = planner(monkeypatch, 'done "ok"')
        fake.go.set()
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="before any task", add=True)
            assert "no task" in await refused(ws, "no_task")
            await send(ws, "input.text.append", text="first")
            await ack(ws, (await until(ws, "computer.commands"))["cmds"][0])
            await until(ws, "task.updated", state="done")
            await until(ws, "computer.label.updated", label="Listening")
            await send(ws, "input.text.append", text="too late", add=True)
            assert "no task" in await refused(ws, "no_task")
            assert [t.title for t in s.tasks.list()] == ["first"] and not s.turn_busy()

    asyncio.run(go())


@pytest.mark.parametrize(
    "data, why",
    [
        ({"text": ""}, "empty"),
        ({"text": " \n\t "}, "empty"),
        ({"text": "x" * (MAX_ADD_CHARS + 1)}, "too long"),
    ],
)
def test_a_refused_addition_leaves_the_task_running(monkeypatch, data, why):
    async def go():
        fake = planner(monkeypatch, 'done "ok"')
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="first")
            await until(ws, "task.updated", title="first")
            await send(ws, "input.text.append", add=True, **data)
            assert why in await refused(ws)
            fake.go.set()
            await ack(ws, (await until(ws, "computer.commands"))["cmds"][0])
            await until(ws, "task.updated", state="done", title="first")

    asyncio.run(go())


def test_the_longest_addition_is_taken_whole(monkeypatch):
    async def go():
        planner(monkeypatch, 'done "ok"')
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="first")
            await until(ws, "task.updated", title="first")
            text = "x" * MAX_ADD_CHARS
            await send(ws, "input.text.append", text=text, add=True)
            await until(ws, "task.updated", title=f"first\nAdded later: {text}")

    asyncio.run(go())


@pytest.mark.parametrize(
    "data",
    [
        {"text": "x", "add": "yes"},
        {"text": 5, "add": True},
        {"text": "x", "add": True, "replay": True},
        {"text": "x", "add": True, "spoken": True},
        {"text": "x", "add": True, "routine_only": True},
    ],
)
def test_a_bad_add_flag_is_refused(monkeypatch, data):
    async def go():
        planner(monkeypatch)
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="first")
            await until(ws, "task.updated", title="first")
            await send(ws, "input.text.append", **data)
            await until(ws, "error", code="bad_event")
            assert [t.title for t in s.tasks.list()] == ["first"] and s.turn_busy()

    asyncio.run(go())


def test_without_the_flag_a_second_request_is_refused_as_before(monkeypatch):
    async def go():
        planner(monkeypatch)
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="first")
            await until(ws, "task.updated", title="first")
            await send(ws, "input.text.append", text="second")
            await until(ws, "error", code="bad_event")
            assert [t.title for t in s.tasks.list()] == ["first"]

    asyncio.run(go())


def test_it_is_kept_while_a_question_waits_and_answers_nothing(monkeypatch):
    async def go():
        fake = planner(monkeypatch, "pu(Signed in?)\n", 'done "ok"')
        fake.go.set()
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="first")
            asked = await until(ws, "confirm.request")
            await send(ws, "input.text.append", text="yes", add=True)
            await until(ws, "task.updated", title="first\nAdded later: yes")
            assert asked["confirm_id"] in s.pending, "still waits for the answer"
            await send(ws, "confirm.reply", confirm_id=asked["confirm_id"], approved=False)
            await ack(ws, (await until(ws, "computer.commands"))["cmds"][0])
            await until(ws, "task.updated", state="done")
            told = fake.calls[1]["messages"][-1].content
            assert "Added later: yes" in told and "said no" in told

    asyncio.run(go())


@asynccontextmanager
async def drive():
    async with client("drive", drive_consent=True) as (ws, s):
        s.cfg.provider = "ollama:some-model"  # the test's own model counts as the scripted demo otherwise
        yield ws, s


async def taken_over(ws, s, scope="user-input"):
    """A task that acts, until the user's own input stops it."""
    await send(ws, "input.text.append", text="first")
    command = (await until(ws, "computer.commands"))["cmds"][0]
    s.tasks.note("Elm Street 4 has no washer")
    await send(ws, "computer.input.nack", scope=scope, cmd_ids=[command["cmd_id"]], released=[])
    return await until(ws, "task.updated", state="stopped")


def test_after_the_user_took_over_it_goes_on_with_the_same_task(monkeypatch):
    async def go():
        fake = planner(monkeypatch, "click 4 6\n", 'done "ok"')
        fake.go.set()
        async with drive() as (ws, s):
            task = await taken_over(ws, s)
            await send(ws, "input.text.append", text="second", add=True)
            title = "first\nAdded later: second"
            on = await until(ws, "task.updated", state="active", title=title)
            assert (on["task_id"], on["origin"]) == (task["task_id"], "user")
            assert len(fake.calls) == 1, "not before a new picture"
            await asyncio.sleep(0.02)
            await ws.send(frame(18))
            assert (await until(ws, "computer.commands"))["cmds"][0]["line"] == 'done "ok"'
            told = fake.calls[1]["messages"][-1].content
            assert title in told and "Elm Street 4 has no washer" in "".join(
                m.content for m in fake.calls[1]["messages"]
            )
            assert "took over" in told
            assert len(s.tasks.list()) == 1

    asyncio.run(go())


def test_after_the_user_took_over_the_model_still_has_what_it_saw_and_wrote(monkeypatch):
    async def go():
        fake = planner(monkeypatch, "click 3 3\n", "click 4 6\n", 'done "ok"')
        fake.go.set()
        async with drive() as (ws, s):
            await send(ws, "input.text.append", text="first")
            await ack(ws, (await until(ws, "computer.commands"))["cmds"][0])
            await ws.send(frame(17))
            click = (await until(ws, "computer.commands"))["cmds"][0]
            await send(ws, "computer.input.nack", scope="user-input", cmd_ids=[click["cmd_id"]], released=[])
            await until(ws, "task.updated", state="stopped")
            await send(ws, "input.text.append", text="second", add=True)
            await asyncio.sleep(0.02)
            await ws.send(frame(18))
            await until(ws, "computer.commands")
            before, after = fake.calls[0]["messages"], fake.calls[-1]["messages"]
            assert [m.content for m in after if m.role == "assistant"] == ["click 3 3\n"]
            assert after[1].content == before[1].content and len(after[1].images) == 1
            assert "Added later: second" in after[-1].content and fake.calls[-1]["images"]

    asyncio.run(go())


def test_it_can_be_taken_over_and_go_on_again_and_again(monkeypatch):
    async def go():
        fake = planner(monkeypatch, "click 4 6\n")
        fake.go.set()
        async with drive() as (ws, s):
            await taken_over(ws, s)
            for seq, text in enumerate(("second", "third"), 18):
                await send(ws, "input.text.append", text=text, add=True)
                await asyncio.sleep(0.02)
                await ws.send(frame(seq))
                await until(ws, "computer.commands")
                await send(ws, "computer.input.nack", scope="user-input", cmd_ids=[], released=[])
                await until(ws, "task.updated", state="stopped")
            assert [t.title for t in s.tasks.list()] == ["first\nAdded later: second\nAdded later: third"]

    asyncio.run(go())


@pytest.mark.parametrize("scope, then", [("escape", None), ("user-input", "escape"), ("user-input", "dismiss")])
def test_after_a_stop_nothing_goes_on(monkeypatch, scope, then):
    """Esc twice, also after a takeover, and a task the user put away."""

    async def go():
        planner(monkeypatch, "click 4 6\n").go.set()
        async with drive() as (ws, s):
            task = await taken_over(ws, s, scope)
            if then == "escape":
                await send(ws, "computer.input.nack", scope="escape", cmd_ids=[], released=[])
            if then == "dismiss":
                await send(ws, "task.dismiss", task_id=task["task_id"])
            await send(ws, "input.text.append", text="second", add=True)
            await refused(ws, "no_task")
            assert not s.turn_busy() and [t.title for t in s.tasks.list()] == ["first"]

    asyncio.run(go())


def test_a_new_task_after_a_takeover_is_the_one_that_gets_it(monkeypatch):
    async def go():
        planner(monkeypatch, "click 4 6\n", 'done "ok"').go.set()
        async with drive() as (ws, s):
            await taken_over(ws, s)
            await send(ws, "input.text.append", text="other")
            await until(ws, "task.updated", title="other")
            await send(ws, "input.text.append", text="second", add=True)
            await until(ws, "task.updated", title="other\nAdded later: second")
            await send(ws, "computer.input.nack", scope="escape", cmd_ids=[], released=[])
            await until(ws, "task.updated", title="other\nAdded later: second", state="stopped")
            await send(ws, "input.text.append", text="third", add=True)
            await refused(ws, "no_task")

    asyncio.run(go())


def test_a_task_stopped_before_it_began_takes_nothing_later(monkeypatch):
    async def go():
        planner(monkeypatch)
        async with client() as (ws, s):
            await s.start("first", user=True)
            await s.stop()  # before the task's first step
            await asyncio.sleep(0.02)
            await ws.send(frame(18))
            await send(ws, "input.text.append", text="scroll down")
            await until(ws, "computer.commands")
            await send(ws, "input.text.append", text="more", add=True)
            await refused(ws)
            assert [t.title for t in s.tasks.list()] == ["first", "scroll down"]

    asyncio.run(go())


def test_an_instant_command_takes_nothing(monkeypatch):
    async def go():
        async with client() as (ws, s):
            await send(ws, "input.text.append", text="scroll down")
            await until(ws, "computer.commands")
            await send(ws, "input.text.append", text="more", add=True)
            await until(ws, "error", code="add_refused")
            assert [t.title for t in s.tasks.list()] == ["scroll down"]

    asyncio.run(go())


def test_the_message_in_the_protocol_has_the_flag():
    event = {"type": "input.text.append", "data": {"text": MORE, "add": True}}
    assert not errors(event)
    event["data"]["add"] = "yes"
    assert errors(event)
