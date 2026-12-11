"""A test's `secantusd-mdb` does not outlive the test process that started it.

RM-897: 14 of this Mac's 20 `secantusd-mdb` crash reports (2026-11-24 to
2026-11-29) are of a server reparented to launchd, which panicked when the
store it still served was removed. A SIGKILL is the case no teardown sees,
so it is the one pinned here, as RM-804's test pins it for the reference
mongods: the process holding a server from `rust_mongo_server` is killed
outright, and the server must exit.
"""

from __future__ import annotations

import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest

pytestmark = pytest.mark.skipif(
    sys.platform == "win32",
    reason=(
        "POSIX reparenting; on Windows tests/conftest.py's kill-on-close job reaps "
        "them (tests/test_server_process_cleanup.py)"
    ),
)

ROOT = Path(__file__).resolve().parents[2]

_HOLDER = """
import pathlib, sys, time
sys.path.insert(0, sys.argv[1])
from tests.backlog.conftest import rust_mongo_server
with rust_mongo_server(pathlib.Path(sys.argv[2])) as client:
    print(client.admin.command("serverStatus")["pid"], flush=True)
    time.sleep(600)
"""


def _alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


@pytest.mark.backlog_fixed("RM-897")
def test_a_killed_owner_takes_its_rust_server_with_it(tmp_path: Path) -> None:
    store = tmp_path / "store"
    store.mkdir()
    holder = subprocess.Popen(
        [sys.executable, "-c", _HOLDER, str(ROOT), str(store)],
        stdout=subprocess.PIPE,
        text=True,
    )
    server = None
    try:
        assert holder.stdout is not None
        line = holder.stdout.readline()
        assert line, f"the holder exited before starting secantusd-mdb (rc={holder.poll()})"
        server = int(line)
        assert _alive(server)
        holder.send_signal(signal.SIGKILL)
        holder.wait(timeout=10)
        deadline = time.monotonic() + 60
        while _alive(server) and time.monotonic() < deadline:
            time.sleep(0.25)
        assert not _alive(server), f"secantusd-mdb {server} outlived the process that started it"
    finally:
        if holder.poll() is None:
            holder.kill()
            holder.wait()
        if server is not None and _alive(server):
            os.kill(server, signal.SIGTERM)


#: Files that start a `secantusd-mdb` of their own name the binary one of these ways.
_STARTS_THE_BINARY = ("RS_BINARY", "secantusd-mdb", "SECANTUSDB_BIN")
#: The ways a file starts the watchdog: `mongod_reference._start_watchdog`,
#: or `server_pipes.watch_server` (RP-1344's, on the PG side).
_WATCHES = ("_start_watchdog", "watch_server(", "_mongod_watchdog")


@pytest.mark.backlog_fixed("RM-897")
def test_every_test_that_starts_a_rust_server_watches_its_owner() -> None:
    """`rust_mongo_server` started the watchdog; the test files that ran
    `subprocess.Popen` on the binary themselves did not, so their server
    outlived a killed test process. Each now calls `watch_server` on it."""
    unwatched = sorted(
        str(path.relative_to(ROOT))
        for path in (ROOT / "tests").rglob("*.py")
        if path.name != "conftest.py"
        and path != Path(__file__)
        and "subprocess.Popen" in (text := path.read_text(encoding="utf-8"))
        and any(name in text for name in _STARTS_THE_BINARY)
        and not any(name in text for name in _WATCHES)
    )
    assert not unwatched, unwatched
