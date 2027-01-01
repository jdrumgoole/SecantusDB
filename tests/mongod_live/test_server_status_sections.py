"""The sections of `serverStatus` that say what the server has served, read
before and after the same operations on this server and on mongod 8.2: the
fields, their types and how far each number moved.
"""

from __future__ import annotations

import contextlib
import time
from collections.abc import Callable
from typing import Any

import pytest
from pymongo.errors import OperationFailure
from pymongo.read_concern import ReadConcern

from tests.backlog.conftest import _replica_set, rust_mongo_server
from tests.mongod_live.conftest import same

DB = "status_sections"


def _flat(section: dict, path: str = "") -> dict:
    out = {}
    for key, value in section.items():
        if isinstance(value, dict):
            out.update(_flat(value, f"{path}{key}."))
        else:
            out[path + key] = value
    return out


def _moved(before: dict, after: dict) -> dict:
    was = _flat(before)
    return {k: v - was[k] for k, v in _flat(after).items() if v != was[k]}


def _cursor(db: Any, command: dict, more: int = 0, close: bool = True) -> None:
    reply = db.command(command)["cursor"]
    for _ in range(more):
        db.command({"getMore": reply["id"], "collection": "c", "batchSize": 2})
    if close and reply["id"]:
        db.command({"killCursors": "c", "cursors": [reply["id"]]})


def _held(db: Any, **options: Any) -> None:
    _cursor(db, {"find": "c", "batchSize": 2, **options}, close=False)


def _slow(db: Any) -> None:
    reply = db.command({"find": "c", "batchSize": 2})["cursor"]
    time.sleep(1.2)
    db.command({"killCursors": "c", "cursors": [reply["id"]]})


def _drained(db: Any) -> None:
    reply = db.command({"find": "c", "batchSize": 200})["cursor"]
    db.command({"getMore": reply["id"], "collection": "c"})


def _txn(level: str | None = None, abort: bool = False) -> Callable[[Any], None]:
    def run(db: Any) -> None:
        with db.client.start_session() as s:
            s.start_transaction(read_concern=ReadConcern(level) if level else None)
            db.c.find_one({}, session=s)
            list(db.c.aggregate([{"$limit": 1}], session=s))
            db.c.insert_one({"in": "txn"}, session=s)
            s.abort_transaction() if abort else s.commit_transaction()

    return run


def _default(level: str) -> Callable[[Any], None]:
    def run(db: Any) -> None:
        admin = db.client.admin
        admin.command({"setDefaultRWConcern": 1, "defaultReadConcern": {"level": level}})
        try:
            db.command({"find": "c", "limit": 1})
            db.command({"find": "c", "limit": 1, "readConcern": {"level": "local"}})
            _cursor(db, {"aggregate": "c", "pipeline": [{"$changeStream": {}}], "cursor": {}})
            if level != "available":
                _txn()(db)
        finally:
            admin.command({"setDefaultRWConcern": 1, "defaultReadConcern": {}})

    return run


def _read(level: str | None) -> Callable[[Any], None]:
    concern = {"level": level} if level else {}
    return lambda db: db.command({"find": "c", "limit": 1, "readConcern": concern})


def _at_cluster_time(db: Any) -> None:
    at = db.client.admin.command("ping")["operationTime"]
    concern = {"level": "snapshot", "atClusterTime": at}
    db.command({"find": "c", "limit": 1, "readConcern": concern})


OPERATIONS: dict[str, Callable[[Any], Any]] = {
    "one batch": _read(None),
    "batch of none": lambda db: _cursor(db, {"find": "c", "batchSize": 0}),
    "closed unread": lambda db: _cursor(db, {"find": "c", "batchSize": 2}),
    "read on once": lambda db: _cursor(db, {"find": "c", "batchSize": 2}, more=1),
    "read on three times": lambda db: _cursor(db, {"find": "c", "batchSize": 2}, more=3),
    "read to the end": _drained,
    "open for over a second": _slow,
    "left open": _held,
    "left open, noCursorTimeout": lambda db: _held(db, noCursorTimeout=True),
    "aggregate cursor": lambda db: _cursor(
        db, {"aggregate": "c", "pipeline": [], "cursor": {"batchSize": 2}}, more=1
    ),
    "blocking aggregate cursor": lambda db: _cursor(
        db,
        {"aggregate": "c", "pipeline": [{"$sort": {"b": 1}}], "cursor": {"batchSize": 0}},
        more=1,
    ),
    "change stream": lambda db: _cursor(
        db, {"aggregate": "c", "pipeline": [{"$changeStream": {}}], "cursor": {}}
    ),
    "listIndexes": lambda db: _cursor(db, {"listIndexes": "c", "cursor": {"batchSize": 1}}),
    "listCollections": lambda db: db.command("listCollections"),
    "$out": lambda db: db.command({"aggregate": "c", "pipeline": [{"$out": "o"}], "cursor": {}}),
    "read concern local": _read("local"),
    "read concern available": _read("available"),
    "read concern majority": _read("majority"),
    "read concern linearizable": _read("linearizable"),
    "read concern snapshot": _read("snapshot"),
    "read concern at a time": _at_cluster_time,
    "count": lambda db: db.command({"count": "c"}),
    "distinct": lambda db: db.command({"distinct": "c", "key": "b"}),
    "writes": lambda db: (db.c.insert_one({"z": 1}), db.c.update_one({"z": 1}, {"$set": {"y": 1}})),
    "filter that does not parse": lambda db: db.command({"find": "c", "filter": {"$x": 1}}),
    "unknown field": lambda db: db.command({"find": "c", "zz": 1}),
    "unknown stage": lambda db: db.command(
        {"aggregate": "c", "pipeline": [{"$zz": 1}], "cursor": {}}
    ),
    "transaction": _txn(),
    "transaction local": _txn("local"),
    "transaction majority": _txn("majority"),
    "transaction snapshot": _txn("snapshot"),
    "transaction aborted": _txn(abort=True),
    "default local": _default("local"),
    "default available": _default("available"),
    "default majority": _default("majority"),
}


def _sections(client: Any) -> dict:
    status = client.admin.command("serverStatus")
    return {
        "cursor": status["metrics"]["cursor"],
        "readConcernCounters": status["readConcernCounters"],
        "opcountersRepl": status["opcountersRepl"],
    }


@pytest.mark.parametrize("name", OPERATIONS)
def test_an_operation_moves_mongods_counters(rust_mongo: Any, mongod_rs: Any, name: str) -> None:
    answers = []
    for client in (rust_mongo, mongod_rs):
        client.drop_database(DB)
        db = client[DB]
        db.c.insert_many([{"_id": i, "a": i, "b": i % 3} for i in range(300)])
        db.c.create_index("a")
        before = _sections(client)
        with contextlib.suppress(OperationFailure):
            OPERATIONS[name](db)
        answers.append(_moved(before, _sections(client)))
    same(*answers)


def test_the_fields_and_their_types(rust_mongo: Any, mongod_rs: Any) -> None:
    ours, theirs = (
        [(k, type(v).__name__) for k, v in _flat(_sections(c)).items()]
        for c in (rust_mongo, mongod_rs)
    )
    same(ours, theirs)


def test_the_set_the_defaults_and_the_version(rust_mongo: Any, mongod_rs: Any) -> None:
    """`repl` is what `hello` says of the member, `defaultRWConcern` what
    `getDefaultRWConcern` answers."""
    shapes = []
    for client in (rust_mongo, mongod_rs):
        status = client.admin.command("serverStatus")
        repl, hello = status["repl"], client.admin.command("hello")
        for key in ("hosts", "setName", "setVersion", "isWritablePrimary", "primary", "me"):
            assert repl[key] == hello[key], key
        # `inMemory`: any other reads them again, and says when.
        defaults = client.admin.command("getDefaultRWConcern", inMemory=True)
        assert status["defaultRWConcern"] == {
            k: v for k, v in defaults.items() if k in status["defaultRWConcern"]
        }
        shapes.append(
            {
                "repl": {
                    k: type(v).__name__
                    for k, v in repl.items()
                    # `setUserWriteBlockMode` and the services a shard runs.
                    if not k.startswith("userWriteBlock") and k != "primaryOnlyServices"
                },
                "defaults": {k: type(v).__name__ for k, v in status["defaultRWConcern"].items()},
                "version": status["featureCompatibilityVersion"],
            }
        )
    same(*shapes)


def test_the_defaults_are_loaded_again_until_some_are_stored(tmp_path: Any) -> None:
    """`localUpdateWallClockTime`: each `getDefaultRWConcern` moves it while
    none are stored, one with `inMemory` and `serverStatus` do not. On servers
    of its own: a default write concern, once set, cannot be unset."""

    def moves(client: Any) -> list[bool]:
        admin = client.admin
        reads = [
            lambda: admin.command("serverStatus")["defaultRWConcern"],
            lambda: admin.command("getDefaultRWConcern", inMemory=True),
            lambda: admin.command("getDefaultRWConcern"),
        ]
        out, last = [], reads[0]()["localUpdateWallClockTime"]
        for i in (0, 1, 2, 0, 1, 2, 2, None, 0, 1, 2, 2, 0):
            time.sleep(0.02)
            if i is None:
                reply = admin.command("setDefaultRWConcern", 1, defaultWriteConcern={"w": 1})
            else:
                reply = reads[i]()
            now = reply["localUpdateWallClockTime"]
            out.append(now != last)
            last = now
        return out

    replica_set = contextlib.contextmanager(_replica_set)
    with rust_mongo_server(tmp_path) as ours, replica_set() as theirs:
        assert moves(ours) == moves(theirs)
