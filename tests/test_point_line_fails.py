"""A line inside a `point` instruction that fails stops the CLI run: the
lines after the point never run.

point is not a MUTATING verb, so nothing stopped the run when its own lines did not
run. The server already stops on each line (SessionBrain._dispatch).
"""

import asyncio

from freefall.act.executor import ExecResult
from freefall.config import Config
from freefall.decide import get_decider
from freefall.point.dexter import PointResult

from test_brain import make


class ScriptedPointer:
    name = "scripted"

    def __init__(self, lines):
        self.lines = lines

    async def point(self, instruction, *, frames, dispatch, should_stop, stop_after_press=False):
        for line in self.lines:
            if not await dispatch(line):
                return PointResult("stopped", "command not run", lines=self.lines)
        return PointResult("done", lines=self.lines)


def _brain(script, lines):
    brain, provider, backend, _ = make(
        script, decider=get_decider("local", Config()), dry_run=False, app_response_timeout_s=0.01, max_turns=1
    )
    brain.pointer = ScriptedPointer(lines)
    return brain, backend


def test_a_failed_point_line_stops_the_run():
    brain, backend = _brain('point "the search field"\nclick 640 400\ndone "x"\n', ["click 100 100"])
    run = brain.executor.execute

    async def execute(cmd, frame):
        if cmd.raw == "click 100 100":
            return ExecResult(cmd, error="target_gone")
        return await run(cmd, frame)

    brain.executor.execute = execute
    result = asyncio.run(brain.run("search"))
    assert backend.posted == [], [e.describe() for e in backend.posted]
    assert result.status == "stopped"


class SwallowingPointer(ScriptedPointer):
    """Like Dexter's sender: an exception from dispatch ends the point
    quietly instead of reaching the brain."""

    async def point(self, instruction, *, frames, dispatch, should_stop, stop_after_press=False):
        try:
            return await super().point(
                instruction,
                frames=frames,
                dispatch=dispatch,
                should_stop=should_stop,
                stop_after_press=stop_after_press,
            )
        except Exception as exc:
            return PointResult("error", str(exc), lines=self.lines)


def test_a_point_line_that_raises_stops_the_run():
    # The exception used to skip the stop, and the next line ran.
    brain, backend = _brain('point "the search field"\nclick 640 400\ndone "x"\n', ["click 100 100"])
    brain.pointer = SwallowingPointer(["click 100 100"])
    run = brain.executor.execute

    async def execute(cmd, frame):
        if cmd.raw == "click 100 100":
            raise RuntimeError("backend went away")
        return await run(cmd, frame)

    brain.executor.execute = execute
    result = asyncio.run(brain.run("search"))
    assert backend.posted == [], [e.describe() for e in backend.posted]
    assert result.status == "stopped" and "failed with an error" in result.summary
