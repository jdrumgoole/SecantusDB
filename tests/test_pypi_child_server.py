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
import socket
import sys
import urllib.error
import urllib.request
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


# --- the admin console (child process) ---------------------------------------------


def _get(url: str, token: str | None = None) -> tuple[int, str]:
    """`(status, body)` of a GET, with the console's token as a header."""
    request = urllib.request.Request(url, headers={"X-Admin-Token": token} if token else {})
    try:
        with urllib.request.urlopen(request, timeout=30) as reply:
            return reply.status, reply.read().decode()
    except urllib.error.HTTPError as refused:
        return refused.code, refused.read().decode()


def _closed(address: tuple[str, int]) -> bool:
    with socket.socket() as probe:
        probe.settimeout(5)
        return probe.connect_ex(address) != 0


def test_admin_serves_the_console_from_the_child_process(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(launcher, "binary_path", lambda name: _BIN)
    store = tmp_path / "store"
    with launcher.MongoServer(store, embedded=False, admin=True, startup_timeout=60) as server:
        url, address, token = server.admin_url, server.admin_address, server.admin_token
        assert url is not None and address is not None and token is not None
        assert address[0] == "127.0.0.1" and address[1] not in (0, server.port)
        assert url == f"http://127.0.0.1:{address[1]}/?t={token}"
        # The token is in what the launcher hands over, and nowhere it shows
        # or logs: not the repr, not the kept output.
        assert len(token) >= 32 and token not in repr(server) and token not in server.output
        assert f"admin console on http://127.0.0.1:{address[1]}/?t=<token>" in server.output
        with pymongo.MongoClient(server.uri, serverSelectionTimeoutMS=10_000) as client:
            client.shop.orders.insert_one({"_id": 1, "item": "from a driver"})
        status, page = _get(url)
        assert status == 200 and "<h1>Dashboard</h1>" in page
        status, page = _get(f"http://127.0.0.1:{address[1]}/db/shop/orders", token)
        assert status == 200 and "from a driver" in page
        assert _get(f"http://127.0.0.1:{address[1]}/db")[0] == 401
        assert _get(f"http://127.0.0.1:{address[1]}/healthz")[0] == 200
        proc = server._proc
    assert proc is not None and proc.returncode == 0, server.output
    assert _closed(address)
    assert (server.admin_url, server.admin_address, server.admin_token) == (None, None, None)
    lock = store / "mongod.lock"
    assert lock.exists() and lock.stat().st_size == 0

    # Without the option the binary is given no flag and serves no console.
    with launcher.MongoServer(store, embedded=False, startup_timeout=60) as server:
        assert server.admin_url is None and "admin console" not in server.output


def test_an_admin_port_that_is_taken_is_a_start_failure_of_the_child(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(launcher, "binary_path", lambda name: _BIN)
    store = tmp_path / "store"
    with socket.socket() as taken:
        taken.bind(("127.0.0.1", 0))
        taken.listen(1)
        port = taken.getsockname()[1]
        server = launcher.MongoServer(store, embedded=False, admin_port=port, startup_timeout=60)
        with pytest.raises(launcher.ServerStartError, match="failed to start the admin console"):
            server.start()
        assert server.admin_url is None and server._proc is None
    # The binary exited: the store is free for the next server.
    with launcher.MongoServer(store, embedded=False, admin_port=port, startup_timeout=60) as ok:
        assert ok.admin_address == ("127.0.0.1", port)
