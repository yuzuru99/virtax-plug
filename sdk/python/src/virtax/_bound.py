"""How long a wait may take, from the timeout its caller gave: counted from the call, the ask included.

A wait has no limit of its own. Given a timeout, a length of time as every other the client takes, it is given up
with Python's own TimeoutError once that time has passed, and what was asked goes on: only the wait ends. Only the
waiting is cut short, never an ask or a read already sent: a wait always reads what it waits on once, so that a
timeout of nothing answers what is there now, or gives up."""

from __future__ import annotations

import time
from datetime import timedelta


class Bound:
    """The time a wait has left: none when its caller gave no timeout."""

    def __init__(self, timeout: object) -> None:
        if timeout is None:
            self._at: float | None = None
            self._seconds = 0.0
            return
        if not isinstance(timeout, timedelta):
            raise TypeError(f"timeout must be a datetime.timedelta, not {timeout!r}")
        if timeout < timedelta(0):
            raise ValueError(f"timeout cannot be below nothing: {timeout!r}")
        self._seconds = timeout.total_seconds()
        self._at = time.monotonic() + self._seconds

    @classmethod
    def waited(cls, timeout: object, wait: bool) -> Bound:
        """The bound of a call that is waited on only with `wait=True`: a timeout given without it is refused, as
        one that would bound nothing."""
        bound = cls(timeout)
        if timeout is not None and not wait:
            raise ValueError("a timeout is for a call that is waited on: give it with wait=True, or give none")
        return bound

    def left(self) -> float | None:
        """Seconds left, nothing below none; None for a wait without a limit."""
        if self._at is None:
            return None
        return max(self._at - time.monotonic(), 0.0)

    def within(self, most: float) -> float:
        """MOST, or the time left when that is less."""
        left = self.left()
        return most if left is None else min(most, left)

    def over(self) -> bool:
        return self._at is not None and time.monotonic() >= self._at

    def check(self) -> None:
        """The wait given up, once its time has run out."""
        if self.over():
            raise self.ran_out()

    def ran_out(self) -> TimeoutError:
        return TimeoutError(f"the wait was given up after {self._seconds:g} s; what was asked goes on")
