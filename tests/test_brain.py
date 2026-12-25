import asyncio
from unittest.mock import patch

from freefall.act.ax import AXElement
from freefall.act.executor import Executor
from freefall.act.quartz import DryRunBackend
from freefall.brain import Brain, BrainConfig, timing_table
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.decide.fake import FakeDecider
from freefall.providers.fake import FakeProvider
from freefall.safety.killswitch import KillSwitch
from freefall.types import DisplayGeometry, Frame

DISPLAY = DisplayGeometry(1, 0, 0, 1512, 982, 2.0)


def make(script, decider=None, delay=0.0, **cfg):
    clock = SessionClock()
    ring = FrameRing()
    ring.push(Frame(b"\xff\xd8jpeg", 1280, 831, clock.now(), display=DISPLAY))
    backend = DryRunBackend()
    ks = KillSwitch()
    provider = FakeProvider(script=script, chunk=5, delay_s=delay)
    decider = decider or FakeDecider()
    brain = Brain(
        provider=provider,
        decider=decider,
        ring=ring,
        executor=Executor(backend, clock, ks),
        # the brain's platform, if the test names one
        clock=clock,
        killswitch=ks,
        config=BrainConfig(**{"max_turns": 3, **cfg}),
        printer=lambda msg: None,
    )
    return brain, provider, backend, decider


def test_lines_after_a_rejected_line_never_run():
    # The type is over the length limit, so it is rejected; the Return after
    # it would submit whatever the field already held (public #1503).
    long = "x" * 2001
    brain, provider, backend, _ = make([f'click 10 10\ntype "{long}"\npress return\n', 'done "ok"\n'])
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    assert [t.command for t in result.timings] == ["click 10 10", 'done "ok"']
    assert [e.kind for e in backend.posted].count("mouse_down") == 1
    assert not [e for e in backend.posted if e.kind not in ("mouse_move", "mouse_down", "mouse_up")]
    # The next turn names the rejected line and the one skipped after it.
    told = "\n".join(str(m.content) for m in provider.calls[1]["messages"])
    assert "type text longer than 2000 chars" in told
    assert "The 1 line(s) after the rejected line did not run: 'press return'" in told
    assert "no valid command lines" not in told


def test_a_rejected_line_stops_the_rest_of_its_reply_but_not_the_run():
    # Off screen, then a type that would go into whichever field has focus,
    # then a done that would end the task on a step that never ran.
    brain, provider, backend, _ = make(['click 99999 10\ntype "hello"\ndone "ok"\n', 'done "ok"\n'])
    result = asyncio.run(brain.run("test"))
    assert result.status == "done" and len(provider.calls) == 2
    assert [t.command for t in result.timings] == ['done "ok"']
    assert not backend.posted
    told = "\n".join(str(m.content) for m in provider.calls[1]["messages"])
    assert "The 2 line(s) after the rejected line did not run: 'type \"hello\"'; 'done \"ok\"'" in told


def test_target_decider_sees_the_newest_frame():
    brain, _, _, decider = make('done "ok"\n')
    brain.cursor = lambda: (50, 30)
    brain.ax_chain = lambda x, y: [AXElement("AXButton", "Save"), AXElement("AXWindow", "Editor")]
    brain.transcript.append("What does this do?")
    newest = brain.ring.push(Frame(b"new screen", 1280, 831, brain.clock.now(), display=DISPLAY))

    with patch.object(decider, "decide", wraps=decider.decide) as decide:
        asyncio.run(brain.run("Explain the control"))

    decide.assert_awaited_once()
    assert decider.calls[0]["questions"] == ["target"]
    assert decide.await_args.kwargs["images"] == [newest]


def test_commands_dispatch_while_model_is_still_streaming():
    script = "click 10 10\n" + "x" * 200 + '\ndone "ok"\n'
    brain, provider, backend, _ = make(script, delay=0.005)
    result = asyncio.run(brain.run("test"))
    assert result.status == "done"
    first = result.timings[0]
    # The click was dispatched long before the provider finished streaming.
    assert first.dispatched_t is not None
    assert provider.timing.done_at is not None
    assert brain.clock.from_mono(provider.timing.done_at) - first.dispatched_t > 0.1
    assert [e.kind for e in backend.posted][:3] == ["mouse_move", "mouse_down", "mouse_up"]


def test_lines_after_done_never_run():
    brain, provider, backend, _ = make('click 10 10\ndone "ok"\nclick 20 20\ntype "late"\n')
    result = asyncio.run(brain.run("test"))
    assert result.status == "done" and result.commands == 2
    assert [t.command for t in result.timings] == ["click 10 10", 'done "ok"']
    assert [e.kind for e in backend.posted].count("mouse_down") == 1
    assert not any(e.kind == "unicode" for e in backend.posted)


def test_cancelled_run_releases_held_input():
    brain, provider, backend, _ = make("hold shift\n" + "x" * 2000 + "\n", delay=0.01)

    async def go():
        task = asyncio.create_task(brain.run("t"))
        for _ in range(200):
            await asyncio.sleep(0.01)
            if brain.executor.held.keys:
                break
        assert brain.executor.held.keys == ["shift"]
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)

    asyncio.run(go())
    assert brain.executor.held.keys == []
    assert [(e.kind, e.key) for e in backend.posted][-1] == ("key_up", "shift")


def test_context_carries_held_modifiers_and_confirmed_commands():
    scripts = ["hold shift\nclick 5 5\n", 'release shift\ndone "ok"\n']
    brain, provider, backend, _ = make(scripts)
    result = asyncio.run(brain.run("select things"))
    assert result.status == "done" and result.turns == 2
    second_ctx = provider.calls[1]["messages"][-1].content
    assert "Held down: shift" in second_ctx
    assert "click 5 5 (ok, simulated" in second_ctx
    # Said once: the model still has the first message.
    assert "Mode: dry-run" in provider.calls[1]["messages"][1].content and "Mode:" not in second_ctx
    assert brain.executor.held.describe() == "none"


def test_rejected_lines_feed_back():
    brain, provider, backend, _ = make(["click 99999 1\n", 'done "x"\n'])
    asyncio.run(brain.run("t"))
    ctx2 = provider.calls[1]["messages"][-1].content
    assert "rejected 'click 99999 1'" in ctx2


def test_kill_switch_stops_run():
    brain, provider, backend, _ = make(["click 1 1\n" * 50], delay=0.01)

    async def go():
        async def kill():
            # Fire once the first click has landed, not after a wall-clock delay. On
            # Windows the event loop's clock ticks about every 15 ms and it runs any
            # timer due within one tick straight away, so the provider's 10 ms sleeps
            # never wait and the whole script streams out well before 0.05 s.
            while not backend.posted:
                await asyncio.sleep(0)
            brain.killswitch.trigger("test")

        asyncio.create_task(kill())
        return await brain.run("t")

    result = asyncio.run(go())
    assert result.status == "stopped"
    assert len(result.timings) < 50


def test_a_stop_while_frames_are_held_ends_as_stopped():
    brain, provider, _, _ = make('done "ok"\n')

    def held():
        brain.killswitch.trigger("esc esc")
        return "the app is hidden", brain.clock.now()

    brain.frames_held = held
    result = asyncio.run(brain.run("t"))
    assert (result.status, result.summary, result.error) == ("stopped", "esc esc", None)
    assert provider.calls == []


def test_a_stop_while_the_user_is_busy_sends_no_screen():
    brain, provider, _, _ = make('done "ok"\n')
    brain.interrupt("user input")
    polls = []

    def idle():
        polls.append(1)
        if len(polls) == 3:
            brain.killswitch.trigger("esc esc")
        return 0.0

    brain.user_idle = idle
    result = asyncio.run(brain.run("t"))
    assert (result.status, result.summary, result.turns) == ("stopped", "esc esc", 0)
    assert provider.calls == []


def test_a_stop_while_the_last_turn_settles_ends_as_stopped():
    brain, provider, _, _ = make(["click 1 1\n"], max_turns=1)

    async def settle():
        brain.killswitch.trigger("esc esc")

    brain._settle = settle
    result = asyncio.run(brain.run("t"))
    assert (result.status, result.summary) == ("stopped", "esc esc")


def test_a_model_that_fails_as_the_user_stops_ends_as_stopped():
    log = []
    brain, provider, _, _ = make('done "ok"\n')
    brain.print = log.append

    async def stream(*args, **kw):
        brain.killswitch.trigger("esc esc")
        raise RuntimeError("connection reset")
        yield ""

    provider.stream = stream
    result = asyncio.run(brain.run("t"))
    assert (result.status, result.summary, result.error) == ("stopped", "esc esc", None)
    assert any("connection reset" in line for line in log)  # still said


def test_done_is_taken_at_its_word_and_the_timing_table():
    # Nothing changed on screen after the click: the model says done, so it is.
    brain, provider, backend, decider = make(
        ['click 10 10\ndone "finished"\n'], dry_run=False, app_response_timeout_s=0.01
    )
    result = asyncio.run(brain.run("t"))
    assert (result.status, result.summary, result.turns) == ("done", "finished", 1)
    assert len(provider.calls) == 1 and decider.calls == []  # no second model is asked
    table = timing_table(result.timings)
    assert "obs" in table and "done" in table


def test_no_commands_produces_feedback():
    brain, provider, backend, _ = make(["I think I should click.\n", 'done "ok"\n'])
    asyncio.run(brain.run("t"))
    assert "no valid command lines" in provider.calls[1]["messages"][-1].content


def test_note_and_task_commands_update_store():
    brain, provider, backend, _ = make(['note "the button is blue"\ntask add "second job"\ndone "ok"\n'])
    asyncio.run(brain.run("first job"))
    titles = [t.title for t in brain.tasks.list()]
    assert titles == ["first job", "second job"]
    assert brain.tasks.notes() == ["the button is blue"]


def test_a_question_to_the_user_ends_the_run_instead_of_asking_again():
    """#94: the prompt says "If you need the user, use say". A turn that only
    asks must hand over to the user, not start another turn on the same
    screen and ask the same question again until max_turns."""
    question = 'say "Should I search YouTube or Google?"\n'
    brain, provider, backend, _ = make(question, max_turns=6, dry_run=False, app_response_timeout_s=0.01)
    result = asyncio.run(brain.run("search for news"))
    assert result.status == "asked" and result.turns == 1
    assert result.summary == "Should I search YouTube or Google?"
    assert len(provider.calls) == 1


def test_saying_while_acting_or_waiting_is_not_a_question():
    # Narration with an action, or with a wait for the page, keeps the run going.
    for turn in ('say "Opening Chrome"\npress cmd+space\n', 'say "Waiting for the page"\nwait 100\n'):
        brain, provider, _, _ = make([turn, 'done "ok"\n'], dry_run=False, app_response_timeout_s=0.01)
        result = asyncio.run(brain.run("open chrome"))
        assert result.status == "done" and result.turns == 2, turn


def test_saying_while_drawing_is_not_a_question():
    # A say with a drawing shows the user something; the run keeps going.
    brain, provider, _, _ = make(
        ['circle 40 18 12\nsay "This is the button"\n', 'done "ok"\n'],
        dry_run=False,
        app_response_timeout_s=0.01,
    )
    result = asyncio.run(brain.run("show me the button"))
    assert result.status == "done" and result.turns == 2


def test_a_question_after_some_work_still_hands_over():
    scripts = ["click 10 10\n", 'note "two results"\nsay "Which of the two results do you want?"\n']
    brain, provider, _, _ = make(scripts, max_turns=6, dry_run=False, app_response_timeout_s=0.01)
    result = asyncio.run(brain.run("open the result"))
    assert result.status == "asked" and result.turns == 2 and len(provider.calls) == 2


def _live(script, **cfg):
    return make(script, dry_run=False, app_response_timeout_s=0.01, **{"max_turns": 6, **cfg})


def _clicks(backend):
    return sum(e.kind == "mouse_down" for e in backend.posted)


def test_the_same_lines_turn_after_turn_all_run_and_the_model_is_told():
    """#95: whether to try the same click again is the model's choice."""
    brain, provider, backend, _ = _live("click 746 519\n", max_turns=5)
    result = asyncio.run(brain.run("open the video"))
    assert result.status == "max_turns" and _clicks(backend) == 5
    told = ["same action lines as the turn before" in c["messages"][-1].content for c in provider.calls]
    assert told == [False, False, True, True, True]


def test_different_lines_are_not_called_the_same():
    brain, provider, _, _ = _live(["click 746 519\n", "click 100 200\n", "wait 10\n", "wait 10\n", 'done "x"\n'])
    assert asyncio.run(brain.run("open the video")).status == "done"
    assert not any("same action lines" in c["messages"][-1].content for c in provider.calls)


def _screen_moves_after_each_action(brain):
    run = brain.executor.execute

    async def execute(cmd, frame):
        res = await run(cmd, frame)
        # The screen moved: a new, changed frame arrives after each action. It
        # reuses the last frame's time, as a coarse clock (Windows) can: the
        # no-change note must not depend on timestamps to see the change.
        brain.ring.push(
            Frame(b"\xff\xd8moved" + bytes([brain.ring.seq]), 1280, 831, brain.ring.newest().t, display=DISPLAY)
        )
        return res

    brain.executor.execute = execute


def test_press_return_with_no_screen_change_gives_actionable_feedback():
    brain, provider, _, _ = _live(["press return\n", 'done "clicked submit"\n'])
    result = asyncio.run(brain.run("submit the search form"))
    assert result.status == "done" and len(provider.calls) == 2
    assert "No visible screen change after press return" in provider.calls[1]["messages"][-1].content
    assert "Submit button" in provider.calls[1]["messages"][-1].content


def test_no_change_feedback_sends_no_extra_frames():
    """Public #624: the no-change note is text only. The model has the screenshot
    from the first turn, and nothing on it changed."""
    brain, provider, _, _ = _live(["click 746 519\n", "click 100 200\n", 'done "opened"\n'])
    seq0 = brain.ring.newest().seq
    result = asyncio.run(brain.run("open the video"))
    assert result.status == "done" and len(provider.calls) == 3
    assert "No visible screen change after click 746 519" in provider.calls[1]["messages"][-1].content
    assert "No visible screen change after click 100 200" in provider.calls[2]["messages"][-1].content
    assert [c["images"] for c in provider.calls] == [1, 0, 0]
    assert brain.ring.newest().seq == seq0  # nothing captured or synthesized beyond the one frame


def test_a_change_stamped_with_the_dispatch_time_still_counts_as_a_change():
    """A coarse clock (Windows) can give the frame that shows the click's effect
    the same time as the click: that is a change, so no no-change note."""
    brain, provider, _, _ = _live(["click 746 519\n", 'done "submitted"\n'])
    _screen_moves_after_each_action(brain)
    result = asyncio.run(brain.run("submit the form"))
    assert result.status == "done" and len(provider.calls) == 2
    assert "No visible screen change" not in provider.calls[1]["messages"][-1].content
