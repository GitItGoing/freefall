"""The offline decider, used when no decider key is configured."""

import asyncio

import pytest

from freefall.decide.base import Question
from freefall.decide.local import LocalDecider


def decide(*questions, text=""):
    return asyncio.run(LocalDecider().decide(list(questions), text=text))


def test_score_question_gets_no_made_up_score():
    (a,) = decide(Question("progress", "score", "How far?", levels=3), text="delete")
    assert (a.kind, a.score, a.backend) == ("score", None, "local")


def test_addressed_to_agent_follows_imperative_words():
    q = Question("addressed_to_agent", "predicate", "Is this for the agent?")
    assert decide(q, text="please open the browser")[0].probability == 0.85
    assert decide(q, text="freefall, what is this")[0].probability == 0.85
    assert decide(q, text="nice weather today")[0].probability == 0.3


def test_any_other_predicate_is_undecided():
    assert decide(Question("saved", "predicate", "Is it saved?"))[0].probability == 0.5


def test_choice_prefers_the_option_sharing_most_words():
    q = Question("target", "choice", "Which?", options=["Save As", "Open Recent", "Close Tab"])
    (a,) = decide(q, text="open the recent file")
    assert a.choice == "Open Recent"
    assert a.probabilities["Open Recent"] > a.probabilities["Save As"]
    assert sum(a.probabilities.values()) == pytest.approx(1.0)


def test_choice_with_no_overlap_picks_the_first_option():
    q = Question("target", "choice", "Which?", options=["alpha", "beta"])
    (a,) = decide(q, text="nothing in common")
    assert a.choice == "alpha"
    assert a.probabilities["alpha"] == pytest.approx(0.5)


def test_choice_without_options_has_no_answer():
    (a,) = decide(Question("target", "choice", "Which?"), text="anything")
    assert a.choice is None and a.probabilities == {}


def test_one_answer_per_question_in_order():
    qs = [
        Question("progress", "score", "p"),
        Question("target", "choice", "t", options=["x"]),
        Question("saved", "predicate", "d"),
    ]
    answers = decide(*qs, text="hello")
    assert [a.name for a in answers] == ["progress", "target", "saved"]
    assert all(a.latency_ms >= 0 for a in answers)
