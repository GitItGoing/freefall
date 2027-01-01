"""A check given to FrameRing.wait_for may read the ring itself.

After a question the brain waits for a picture that is the newest one
(server/dispatch.py). That check asks the ring while the ring looks through its
frames, and once froze the whole brain for good.
"""

import asyncio
import threading

import pytest

from freefall.capture.ring import FrameRing
from freefall.types import Frame


def frame(t):
    return Frame(b"", 100, 80, t)


def run(coro):
    """On a thread of its own: a frozen ring fails the test instead of hanging them all."""
    got = []
    t = threading.Thread(target=lambda: got.append(asyncio.run(coro)), daemon=True)
    t.start()
    t.join(3)
    assert not t.is_alive(), "the ring waits for itself"
    return got[0]


@pytest.mark.parametrize("read", ["newest", "latest", "find", "changed_after"])
def test_a_check_may_read_the_ring(read):
    ring = FrameRing(4)
    kept = ring.push(frame(1.0))
    check = {
        "newest": lambda f: ring.newest() is f,
        "latest": lambda f: ring.latest()[-1] is f,
        "find": lambda f: ring.find(f.seq) is f,
        "changed_after": lambda f: ring.changed_after(f.t) is None,
    }[read]
    assert run(ring.wait_for(check, 0.05)) is kept
    assert run(ring.wait_for(lambda f: not check(f), 0.05)) is None, "and still ends on time"


def test_a_frame_from_another_thread_still_ends_such_a_wait():
    ring = FrameRing(4)
    ring.push(frame(1.0))

    async def go():
        waiting = asyncio.create_task(ring.wait_for(lambda f: f is ring.newest() and f.seq > 1, 2))
        await asyncio.sleep(0.02)
        await asyncio.to_thread(ring.push, frame(2.0))
        return await waiting

    assert run(go()).seq == 2
