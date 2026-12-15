"""The PyPI launcher's child-process server against the real binary: its
``stop()`` is a clean shutdown on every platform.

``MongoServer(embedded=False)`` runs ``secantusd-mdb`` as a child process. Its
``stop()`` used ``Popen.terminate()``, which is SIGTERM on Linux and macOS but
``TerminateProcess`` on Windows: a kill, so every stop there left the store
to crash recovery (`tasks/plan-windows-mdb.md`, Phase 8). It now sends
Ctrl+Break to the child's own process group on Windows, which the binary
takes as SIGTERM. A clean close empties ``mongod.lock``; a kill leaves the
pid in it, which is what this checks.

Runs where a ``secantusd-mdb`` is built or named by ``SECANTUSDB_BIN``: on CI,
the storage-engine job's smoke step, against the wheel's binary on Linux,
Windows and macOS. The launcher against stand-in binaries is
``tests/test_pypi_wheel_build.py``.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

import pytest

pymongo = pytest.importorskip("pymongo")

ROOT = Path(__file__).resolve().parent.parent
PYPI = ROOT / "packaging" / "pypi"
sys.path.insert(0, str(PYPI))
try:
    from secantusdb import _server as launcher
finally:
    sys.path.remove(str(PYPI))

_SUFFIX = ".exe" if sys.platform == "win32" else ""
_BIN = Path(
    os.environ.get("SECANTUSDB_BIN")
    or ROOT / "crates" / "secantusdb" / "target" / "debug" / f"secantusd-mdb{_SUFFIX}"
)

pytestmark = pytest.mark.skipif(
    not _BIN.is_file(), reason="secantusd-mdb not built (or set SECANTUSDB_BIN)"
)


def test_stop_closes_the_store_cleanly(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(launcher, "binary_path", lambda name: _BIN)
    store = tmp_path / "store"
    with launcher.MongoServer(store, embedded=False, startup_timeout=60) as server:
        with pymongo.MongoClient(server.uri, serverSelectionTimeoutMS=10_000) as client:
            client.app.t.insert_one({"_id": 1})
        proc = server._proc
    assert proc is not None and proc.returncode == 0, (
        f"exit status {proc.returncode if proc else None}: not a clean shutdown\n{server.output}"
    )
    lock = store / "mongod.lock"
    assert lock.exists() and lock.stat().st_size == 0, (
        f"mongod.lock holds {lock.read_bytes()!r}: the store was not closed"
    )
    with (
        launcher.MongoServer(store, embedded=False, startup_timeout=60) as server,
        pymongo.MongoClient(server.uri, serverSelectionTimeoutMS=10_000) as client,
    ):
        assert client.app.t.find_one({"_id": 1}) == {"_id": 1}
