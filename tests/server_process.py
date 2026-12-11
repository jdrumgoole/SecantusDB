"""Start, stop and restart a server binary the same way on every platform.

Three things differ on Windows, and a test that kills a server and restarts
it meets all three (tasks/plan-windows-mdb.md, Phases 2 and 3):

* **Stopping.** ``Popen.terminate()`` is ``TerminateProcess`` there: a hard
  kill, not a request, so a "clean" stop in a test was really a crash. The
  binaries install a console control handler (the ``ctrlc`` crate with
  ``termination``), so ``CTRL_BREAK_EVENT`` reaches the same shutdown path
  SIGTERM takes on Unix. A break goes to a process GROUP, hence
  :data:`SPAWN_KWARGS`: without ``CREATE_NEW_PROCESS_GROUP`` it would also hit
  the pytest process. :func:`stop` asks; only if the server does not exit in
  time is it killed, and that is reported, not hidden.
* **Killing.** ``Popen.kill()`` is SIGKILL on POSIX and ``TerminateProcess``
  on Windows: on both, no handler runs, nothing is flushed or checkpointed.
  That is the crash a durability test needs, on every platform.
* **Restarting after a kill.** Windows releases a terminated process's
  ``LockFileEx`` locks asynchronously ("the time it takes for the operating
  system to unlock these locks depends upon available system resources" --
  the ``LockFileEx`` documentation), so the first restart can find
  ``mongod.lock`` still held and refuse with mongod 8.2.11's DBPathInUse text.
  A real restart after a crash faces the same wait. :func:`retry_while_locked`
  retries ONLY that refusal, for a bounded time; any other failure to start is
  raised at once.
"""

from __future__ import annotations

import pathlib
import signal
import subprocess
import sys
import time
from collections.abc import Callable
from typing import TypeVar

WINDOWS = sys.platform == "win32"

#: Popen keyword arguments that let :func:`request_stop` reach the server.
SPAWN_KWARGS: dict[str, object] = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if WINDOWS else {}
)

#: mongod 8.2.11's DBPathInUse, as `secantus-storage`'s lockfile.rs words it.
_LOCK_HELD = (
    "Unable to lock the lock file:",
    "Another mongod instance is already running",
)

T = TypeVar("T")


class ServerDidNotStart(AssertionError):
    """The server exited, or never printed its banner; `output` is what it said."""

    def __init__(self, what: str, output: str) -> None:
        super().__init__(f"{what} did not start:\n{output}")
        self.output = output


def executable(path: pathlib.Path) -> pathlib.Path:
    """A cargo-built binary's path, with the ``.exe`` Windows gives it."""
    return path.with_suffix(".exe") if WINDOWS else path


def lock_held(output: str) -> bool:
    """`output` is the store refusing to open because its lock is held."""
    return all(part in output for part in _LOCK_HELD)


def retry_while_locked(start: Callable[[], T], *, timeout: float = 30.0) -> T:
    """Call `start` until it does not fail on a held store lock, for at most
    `timeout` seconds. See the module docstring for why a restart after a kill
    can meet one; any other failure is raised at once."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            return start()
        except ServerDidNotStart as exc:  # noqa: PERF203 -- the retry is the point
            if not lock_held(exc.output) or time.monotonic() >= deadline:
                raise
            time.sleep(0.5)


def request_stop(proc: subprocess.Popen[str]) -> None:
    """Ask the server to shut down the way a user would, per platform."""
    proc.send_signal(signal.CTRL_BREAK_EVENT if WINDOWS else signal.SIGTERM)


def stop(proc: subprocess.Popen[str], *, timeout: float = 60.0) -> None:
    """Shut the server down cleanly; kill it, and say so, if it will not go."""
    if proc.poll() is not None:
        return
    request_stop(proc)
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)
        raise AssertionError(
            f"the server did not shut down within {timeout:.0f}s of being asked; killed"
        ) from None
