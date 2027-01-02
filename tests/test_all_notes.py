"""The model's own notes are its memory: a conversation starts again after some
steps, and everything it noted before has to be in the new one. No model calls."""

import asyncio

from freefall.brain import conversation

from test_brain import make

STEPS = 3 * conversation.MAX_STEPS
NOTES = [f"flat {i} costs {4000 + i}" for i in range(STEPS)]


def asked(script, **cfg):
    brain, provider, *_ = make(script, max_turns=STEPS + 5, dry_run=False, app_response_timeout_s=0.01, **cfg)
    assert asyncio.run(brain.run("compare the flats")).status == "done"
    return [[str(m.content) for m in call["messages"]] for call in provider.calls]


def test_every_note_can_be_read_at_every_step():
    calls = asked([f"n {note}\n" for note in NOTES] + ["done ok\n"])
    assert len(calls) == STEPS + 1
    for step, messages in enumerate(calls):
        whole = "\n".join(messages)
        assert [n for n in NOTES[:step] if n not in whole] == [], step
    assert min(len(m) for m in calls[1:]) == 2, "it started again in between"


def test_notes_are_not_sent_again_inside_one_conversation():
    for messages in asked([f"n {note}\n" for note in NOTES] + ["done ok\n"]):
        assert not [m for m in messages[2:] if "Notes: " in m]


def test_full_pictures_send_every_note_at_every_step():
    calls = asked([f"n {note}\n" for note in NOTES] + ["done ok\n"], pictures="full")
    assert " | ".join(NOTES) in calls[-1][-1]


def test_a_task_gone_back_to_has_its_notes_again():
    script = ["task add second\n", "n of the first\n", "task activate 2\n", "w 1\n", "task activate 1\n", "done ok\n"]
    calls = asked(script)
    assert ["Notes: of the first" in m[-1] for m in calls] == [False, False, False, False, False, True]


def test_another_tasks_notes_replace_these():
    calls = asked(["n of the first\n", "task add second\ntask activate 2\nn of the second\n", "w 1\n", "done ok\n"])
    assert "Notes: of the second" in calls[2][-1]
    assert "Notes: " not in calls[3][-1]
