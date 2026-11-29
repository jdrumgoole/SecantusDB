"""Stop a reference mongod whose test process is gone (RM-804).

``python tests/_mongod_watchdog.py <owner pid> <mongod pid> <dbpath>``

A ``dbpath`` of ``-`` stops the server and keeps its store: `secantusd-pg`'s
test harness passes it for a store outside the temp directory (RP-1344).

The fixtures in ``mongod_reference`` stop their mongod in a teardown, which
never runs when the test process dies without unwinding: a SIGKILL, a
supervisor that kills only pytest, a headless session that ends. The mongod
was then reparented to PID 1 and kept its port and its store for hours (four
found on 2026-11-25). This watchdog runs in its own session, so a signal to
the test's process group does not stop it with the rest, and watches two
processes: when mongod exits, it has nothing to do; when the owner exits
first, it stops mongod (SIGTERM, then SIGKILL after 30 s) and removes the
dbpath. The owner is the process that started it, so its going shows as this
process's parent changing.

Standard library only: it must start with nothing but the interpreter.
"""

from __future__ import annotations

import contextlib
import os
import shutil
import signal
import sys
import time

POLL_SECONDS = 0.5
STOP_GRACE_SECONDS = 30.0


def _alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def watch(owner: int, mongod: int, dbpath: str) -> int:
    while True:
        if not _alive(mongod):
            return 0  # the owner stopped it, or it died: the owner reports that
        if os.getppid() != owner:
            break
        time.sleep(POLL_SECONDS)
    # The owner is gone and mongod is not: no teardown will run.
    with contextlib.suppress(ProcessLookupError):
        os.kill(mongod, signal.SIGTERM)
    deadline = time.monotonic() + STOP_GRACE_SECONDS
    while _alive(mongod) and time.monotonic() < deadline:
        time.sleep(POLL_SECONDS)
    if _alive(mongod):
        with contextlib.suppress(ProcessLookupError):
            os.kill(mongod, signal.SIGKILL)
        while _alive(mongod):
            time.sleep(POLL_SECONDS)
    if dbpath != "-":
        shutil.rmtree(dbpath, ignore_errors=True)
    return 0


def main(argv: list[str]) -> int:
    owner, mongod, dbpath = int(argv[0]), int(argv[1]), argv[2]
    return watch(owner, mongod, dbpath)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
