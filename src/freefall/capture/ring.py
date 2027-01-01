"""Thread-safe ring buffer of timestamped frames with async waiting."""

from __future__ import annotations

import asyncio
import math
import threading
from collections import deque

from ..types import Frame

# When a line was posted: session time (for a client, when its acknowledgement
# arrived), and the client's own clock when it says so.
PostedAt = tuple[float, float | None]

# How long _settle waits for a frame's metadata (and its `captured`) after the JPEG.
META_GRACE_S = 0.05
# How long a screen that began to change may go on changing (a spinner, a video,
# a page that loads) before it is taken as it is: see wait_settled. With frames
# every 40 ms the first one after that comes within 0.15 s of the change.
CHANGING_S = 0.1
# And so much longer per typed character: a busy app draws long text late, and
# with pauses, so the screen must also stand still for STILL_S per character.
TYPED_S = 0.005
STILL_S = 0.0005
# The time for changes, and the whole wait, are this many times as long when no
# processor was free at the last change (`busy` in its frame's metadata): the
# letters come, but late.
BUSY = 3
# How long nothing changed before that is taken for the answer (wait_answer).
# Sooner asks about more pages that had yet to react, and wins nothing more.
ANSWER_S = 0.1


class FrameRing:
    def __init__(self, size: int = 8):
        self._frames: deque[Frame] = deque(maxlen=size)
        # RLock: a check given to wait_for runs under it and may read the ring.
        self._lock = threading.RLock()
        self._waiters: set[tuple[asyncio.AbstractEventLoop, asyncio.Event]] = set()
        self._seq = 0
        self.last_changed_t: float | None = None
        # Counts frames marked changed. Unlike last_changed_t it never ties
        # with a clock reading taken just before (coarse clocks on Windows).
        self.changes = 0

    def push(self, frame: Frame, *, seq: int | None = None) -> Frame:
        with self._lock:
            self._seq = self._seq + 1 if seq is None else seq
            frame.seq = self._seq
            self._frames.append(frame)
            if frame.changed:
                self.last_changed_t = frame.t
                self.changes += 1
            waiters = self._take_waiters()
        self._wake(waiters)
        return frame

    def notify(self) -> None:
        """Wake readers after a kept frame changed in place (its metadata arrived
        after the pixels): a predicate may match it now without a new push."""
        with self._lock:
            waiters = self._take_waiters()
        self._wake(waiters)

    def _take_waiters(self) -> set[tuple[asyncio.AbstractEventLoop, asyncio.Event]]:
        # Under the lock. Coalesce a burst until each reader has rescanned the ring.
        waiters, self._waiters = self._waiters, set()
        return waiters

    @staticmethod
    def _wake(waiters: set[tuple[asyncio.AbstractEventLoop, asyncio.Event]]) -> None:
        # Capture can run on a worker thread. Wake each reader on its own loop.
        for loop, ready in waiters:
            try:
                loop.call_soon_threadsafe(ready.set)
            except RuntimeError:
                if not loop.is_closed():
                    raise

    def latest(self, n: int = 1) -> list[Frame]:
        with self._lock:
            return list(self._frames)[-n:] if n > 0 else []

    def newest(self) -> Frame | None:
        with self._lock:
            return self._frames[-1] if self._frames else None

    def find(self, seq: int) -> Frame | None:
        """The kept frame with this number."""
        with self._lock:
            return next((f for f in self._frames if f.seq == seq), None)

    @property
    def seq(self) -> int:
        return self._seq

    def changed_after(self, t: float) -> Frame | None:
        """First kept frame marked changed with capture time > t."""
        with self._lock:
            for f in self._frames:
                if f.changed and f.t > t:
                    return f
        return None

    async def wait_for(self, predicate, timeout: float, poll: float | None = None) -> Frame | None:
        """Wait for a matching frame. Pass poll for predicates that can change without a push."""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            with self._lock:
                for f in self._frames:
                    if predicate(f):
                        return f
                remaining = deadline - loop.time()
                if remaining <= 0:
                    return None
                if poll is None:
                    # Register under the scan lock so a frame cannot arrive in the gap.
                    ready = asyncio.Event()
                    self._waiters.add((loop, ready))
            if poll is not None:
                await asyncio.sleep(min(poll, remaining))
                continue
            try:
                async with asyncio.timeout_at(deadline):
                    await ready.wait()
            except TimeoutError:
                # A push may have won the lock just before the timeout callback.
                # Scan once more against the same deadline.
                continue
            finally:
                with self._lock:
                    self._waiters.discard((loop, ready))

    async def wait_first(self, timeout: float = 5.0) -> Frame | None:
        return await self.wait_for(lambda f: True, timeout)

    async def wait_settled(
        self, last: PostedAt, awaited: PostedAt | None, limit: float, timeout: float, typed: int = 0
    ) -> Frame | None:
        """For a client that sends frames quickly after every line, unchanged
        ones too (`frames.settle`): wait until the screen is worth a look, and
        return the first frame that says so. A newer one is as good.

        It was captured after `last`, the last line that ran. `awaited` is the
        line that should change the screen; None: any such frame will do. The
        screen changed after it: the first frame equal to the one before, or
        CHANGING_S after the first change; both later when `typed` characters
        went out, and that one much later while the computer is `busy`. Nothing
        changed: `limit` s after it.

        All by when frames were captured, so a slow or late one is not taken
        for what it does not show. None: no such frame came within `timeout`."""

        # When, and whether `busy`; the ring forgets frames before a long wait ends.
        changed: dict[float, bool] = {}

        def settled(f: Frame) -> bool:
            if age(f, last) <= 0:
                return False
            if awaited is None:
                return True
            now = age(f, awaited)
            for g in self._frames:
                if g.changed and (c := age(g, awaited)) > 0:
                    changed[c] = typed > 0 and g.meta.get("busy") is True
            changes = [c for c in changed if c <= now]
            if not changes:
                return now >= limit
            changing = (CHANGING_S + TYPED_S * typed) * (BUSY if changed[max(changes)] else 1)
            return now - min(changes) >= changing or (not f.changed and now - max(changes) >= STILL_S * typed)

        frame = await self.wait_for(settled, timeout)
        # The newest one's metadata may still be on its way.
        if frame is None and any(changed[c] for c in sorted(changed)[-3:]):
            frame = await self.wait_for(settled, timeout * (BUSY - 1))
        return frame

    async def wait_answer(self, last: PostedAt, awaited: PostedAt, timeout: float) -> Frame | None:
        """The first frame that may be the one wait_settled ends at, for
        Brain._ask_early: captured after `last`, and it shows a change after
        `awaited`, or none for ANSWER_S."""

        def answered(f: Frame) -> bool:
            now = age(f, awaited)
            return age(f, last) > 0 and (
                now >= ANSWER_S or any(g.changed and 0 < age(g, awaited) <= now for g in self._frames)
            )

        return await self.wait_for(answered, timeout)

    async def wait_change_after(self, t: float, timeout: float, client_t: float | None = None) -> Frame | None:
        """First frame marked changed that shows the screen after an action.

        `t` is session time (for a client, when its acknowledgement arrived).
        With `client_t`, when the client posted the input on its own clock, a
        frame whose meta carries `captured` (when its pixels were captured, same
        clock) is judged by that instead: such a frame can reach the brain
        before the acknowledgement does, and one captured before the input
        never counts, however late it arrives.

        Clients send a frame's JPEG before its `media.frame.meta`. With
        `client_t`, a frame whose meta has not arrived yet is not judged by its
        arrival time at once: it waits up to META_GRACE_S for `captured`, so a
        late frame captured before the input is not taken in that gap. A client
        that sends no metadata at all only costs that wait."""
        loop = asyncio.get_running_loop()
        seen: dict[int, float] = {}
        timers: dict[int, asyncio.TimerHandle] = {}

        def wake(key: int) -> None:
            timers.pop(key, None)
            self.notify()

        def shows(f: Frame) -> bool:
            if not (f.changed and shows_after(f, t, client_t)):
                return False
            if client_t is None or "captured" in f.meta or f.meta.get("meta_received"):
                return True
            now = loop.time()
            end = seen.setdefault(id(f), now) + META_GRACE_S
            if now >= end:
                return True
            # wait_for wakes on a push only: wake it again when the grace ends,
            # or a client that sends no metadata waits out the whole timeout.
            if id(f) not in timers:
                timers[id(f)] = loop.call_at(end, wake, id(f))
            return False

        try:
            return await self.wait_for(shows, timeout)
        finally:
            for h in timers.values():
                h.cancel()


def shows_after(f: Frame, t: float, client_t: float | None) -> bool:
    captured = f.meta.get("captured")
    if client_t is not None and isinstance(captured, (int, float)) and not isinstance(captured, bool):
        return captured > client_t
    return f.t > t


def age(f: Frame, posted: PostedAt) -> float:
    """How long after a line was posted a frame was captured, in seconds.
    Minus infinity while the client has not said when that was."""
    t, client_t = posted
    return f.t - t if client_t is None else f.meta.get("captured", -math.inf) - client_t
