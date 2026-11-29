"""A reference mongod does not outlive the test process that started it.

RM-804: a gate stopped mid-run, or a session that ended, left the fixtures'
mongods reparented to PID 1, each holding a port and a store for hours. A
SIGKILL is the case no teardown can see, so it is the one pinned here: the
process holding a mongod from `_start_mongod` is killed outright, and the
mongod must exit and its dbpath go.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

pytestmark = [
    pytest.mark.mongod_live,
    pytest.mark.skipif(
        sys.platform == "win32", reason="POSIX reparenting; Windows has no watchdog"
    ),
]

ROOT = Path(__file__).resolve().parents[2]

_HOLDER = """
import sys, time
sys.path.insert(0, sys.argv[1])
from mongod_reference import _start_mongod
proc, uri, dbpath = _start_mongod()
print(proc.pid, dbpath, flush=True)
time.sleep(600)
"""


def _alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def test_a_killed_owner_takes_its_reference_mongod_with_it() -> None:
    holder = subprocess.Popen(
        [sys.executable, "-c", _HOLDER, str(ROOT / "tests")],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert holder.stdout is not None
        line = holder.stdout.readline()
        assert line, f"the holder exited before starting mongod (rc={holder.poll()})"
        pid_s, dbpath = line.split(maxsplit=1)
        mongod, dbpath = int(pid_s), dbpath.strip()
        assert _alive(mongod) and Path(dbpath).is_dir()
        holder.send_signal(signal.SIGKILL)
        holder.wait(timeout=10)
        deadline = time.monotonic() + 60
        while (_alive(mongod) or Path(dbpath).exists()) and time.monotonic() < deadline:
            time.sleep(0.25)
        assert not _alive(mongod), f"mongod {mongod} outlived the process that started it"
        assert not Path(dbpath).exists(), f"{dbpath} was left behind"
    finally:
        if holder.poll() is None:
            holder.kill()
            holder.wait()
