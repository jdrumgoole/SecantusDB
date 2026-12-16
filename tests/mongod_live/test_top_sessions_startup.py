"""`top`'s record of the logical session cache's two jobs as the server
starts, against mongod 8.2.11 (RM-1082).

Both jobs run at once as the process starts. A replica-set member's refresh
finds the set not yet configured and does nothing; its reaper looks at
`config.system.sessions` with a `listIndexes` and, when the collection is as
it should be (a restart after a refresh made it), reads `config.transactions`.
A standalone's refresh sets the collection up, and its reaper looks at it too.
Measured 2026-12-15, eight starts of each. A refresh in some standalone
starts also writes a session's record, which this test leaves out.
"""

from __future__ import annotations

import contextlib
import os
import subprocess
import time
from typing import Any

import pymongo

from tests.backlog.conftest import rust_mongo_server
from tests.mongod_reference import MONGOD, _free_port, _wait_owned

# `total` is left out: the standalone refresh writes a session record in some
# starts, which adds an update to it.
_KEYS = ("readLock", "commands")


def _counts(client: Any) -> dict:
    totals = client.admin.command("top")["totals"]
    sessions = totals.get("config.system.sessions", {})
    txn = totals.get("config.transactions", {})
    return {
        "sessions": {k: sessions.get(k, {}).get("count", 0) for k in _KEYS},
        "transactions.queries": txn.get("queries", {}).get("count", 0),
    }


@contextlib.contextmanager
def _mongod(store: str, port: int, replica_set: bool) -> Any:
    args = [MONGOD, "--port", str(port), "--dbpath", store, "--quiet"]
    args += ["--setParameter", "enableTestCommands=1"]
    if replica_set:
        args += ["--replSet", "s"]
    proc = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
    try:
        assert _wait_owned(proc, port, 30)
        client = pymongo.MongoClient(
            f"mongodb://127.0.0.1:{port}/", directConnection=True, serverSelectionTimeoutMS=10_000
        )
        if replica_set:
            with contextlib.suppress(pymongo.errors.OperationFailure):
                client.admin.command(
                    {
                        "replSetInitiate": {
                            "_id": "s",
                            "members": [{"_id": 0, "host": f"127.0.0.1:{port}"}],
                        }
                    }
                )
            deadline = time.monotonic() + 60
            while not client.admin.command("hello").get("isWritablePrimary"):
                assert time.monotonic() < deadline
                time.sleep(0.2)
        yield client
        client.close()
    finally:
        proc.terminate()
        proc.wait(30)


def _starts(tmp_path: Any, replica_set: bool) -> tuple[list, list]:
    """The counts of a new store, of its restart before the collection
    exists, and of a restart after a refresh made it, on mongod and then on
    this server."""

    def theirs() -> list:
        store = str(tmp_path / "mongod")
        os.makedirs(store)
        port = _free_port()
        out = []
        with _mongod(store, port, replica_set) as client:
            time.sleep(1)
            out.append(_counts(client))
        with _mongod(store, port, replica_set) as client:
            time.sleep(1)
            out.append(_counts(client))
            client.admin.command("refreshLogicalSessionCacheNow")
        with _mongod(store, port, replica_set) as client:
            time.sleep(1)
            out.append(_counts(client))
        return out

    def ours() -> list:
        store = tmp_path / "rust"
        args = ("--enable-test-commands",) + (() if replica_set else ("--standalone",))
        out = []
        with rust_mongo_server(store, *args) as client:
            time.sleep(1)
            out.append(_counts(client))
        with rust_mongo_server(store, *args) as client:
            time.sleep(1)
            out.append(_counts(client))
            client.admin.command("refreshLogicalSessionCacheNow")
        with rust_mongo_server(store, *args) as client:
            time.sleep(1)
            out.append(_counts(client))
        return out

    return theirs(), ours()


def test_a_member_counts_the_reapers_look(tmp_path: Any) -> None:
    """A new store's start counts the reaper's look and nothing else. At a
    restart about half of mongod's starts load the set's configuration before
    the jobs run and count more (measured 2026-12-15: three of six restarts
    with the collection there, one of three without it); this server counts
    what every start did.
    `config.transactions` is left out: a member's start reads it once or
    twice besides (RM-1082, still open)."""
    theirs, ours = _starts(tmp_path, True)
    look = {"readLock": 1, "commands": 1}
    assert theirs[0]["sessions"] == look
    for later in theirs[1:]:
        assert later["sessions"]["readLock"] in (1, 2)
        # A start that loads the set's configuration first counts one more
        # command than lock (CI, Linux, two runs of 2026-12-16: 3 against 2).
        assert later["sessions"]["commands"] in (
            later["sessions"]["readLock"],
            later["sessions"]["readLock"] + 1,
        )
    assert [o["sessions"] for o in ours] == [look, look, look]


def test_a_standalone_counts_both_jobs(tmp_path: Any) -> None:
    theirs, ours = _starts(tmp_path, False)
    assert theirs[0]["sessions"] == {"readLock": 2, "commands": 3}
    assert theirs[2] == {"sessions": {"readLock": 2, "commands": 2}, "transactions.queries": 1}
    assert ours == theirs
