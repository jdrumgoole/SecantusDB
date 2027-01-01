"""How commands were run, as `serverStatus` counts it: read preferences,
write concerns waited for, sorts, retryable writes, time-series writes, API
versions and connections, against mongod 8.2.
"""

from __future__ import annotations

import contextlib
import datetime
from collections.abc import Callable, Iterator
from typing import Any

import pymongo
import pytest
from pymongo.errors import OperationFailure
from pymongo.read_preferences import ReadPreference, Secondary
from pymongo.server_api import ServerApi

from tests.backlog.conftest import _replica_set, rust_mongo_server
from tests.mongod_live.conftest import same
from tests.mongod_live.test_server_status_sections import _flat, _moved

DB = "status_runs"
AT = datetime.datetime(2026, 1, 1)
SET = {"$set": {"z": 1}}


def _insert(**concern: Any) -> Callable[[Any], Any]:
    return lambda db: db.command({"insert": "a", "documents": [{}], "writeConcern": concern})


def _find(preference: Any = None, **options: Any) -> Callable[[Any], Any]:
    return lambda db: db.command({"find": "a", **options}, read_preference=preference)


def _delete(q: dict, limit: int = 0) -> Callable[[Any], Any]:
    return lambda db: db.command({"delete": "ts", "deletes": [{"q": q, "limit": limit}]})


def _update(q: dict, u: dict, multi: bool) -> Callable[[Any], Any]:
    return lambda db: db.command({"update": "ts", "updates": [{"q": q, "u": u, "multi": multi}]})


def _txn(run: Callable[[Any, Any], Any]) -> Callable[[Any], None]:
    def go(db: Any) -> None:
        with db.client.start_session() as s, s.start_transaction():
            run(db, s)

    return go


def _stream(db: Any) -> None:
    stage = {"$changeStream": {"showExpandedEvents": True}}
    db.command({"aggregate": "a", "pipeline": [stage], "cursor": {}})


OPERATIONS: dict[str, Callable[[Any], Any]] = {
    "find": _find(),
    "find, secondary": _find(Secondary()),
    "find, secondary preferred": _find(ReadPreference.SECONDARY_PREFERRED),
    "find, nearest": _find(ReadPreference.NEAREST),
    "ping, nearest": lambda db: db.command("ping", read_preference=ReadPreference.NEAREST),
    "find, sorted": _find(sort={"x": 1}),
    "find, sorted by an index": _find(sort={"_id": 1}),
    "find, sorted, no such collection": lambda db: db.command({"find": "no", "sort": {"x": 1}}),
    "find, no disk use": _find(allowDiskUse=False),
    "insert": lambda db: db.command({"insert": "a", "documents": [{}]}),
    "insert, w 0": lambda db: db.a.with_options(write_concern=pymongo.WriteConcern(w=0)).insert_one(
        {}
    ),
    "insert, w 1": _insert(w=1),
    "insert, majority": _insert(w="majority"),
    "insert, journaled": _insert(j=True),
    "insert, w 1 and journaled": _insert(w=1, j=True),
    "create": lambda db: db.create_collection("made"),
    "retryable insert": lambda db: db.a.insert_one({}),
    "retryable update": lambda db: db.a.update_one({"x": 1}, SET),
    "retryable delete": lambda db: db.a.delete_one({"x": 1}),
    "retryable findAndModify": lambda db: db.a.find_one_and_update({"x": 1}, SET),
    "retryable time-series insert": lambda db: db.ts.insert_many(
        [{"t": AT, "m": m} for m in (7, 8, 9)]
    ),
    "transaction": _txn(lambda db, s: db.a.insert_one({}, session=s)),
    "transaction that reads": _txn(lambda db, s: db.a.find_one({}, session=s)),
    "delete by the metadata": _delete({"m": 1}),
    "delete by a field": _delete({"v": 1}),
    "delete of one": _delete({"v": 2}, 1),
    "update of the metadata": _update({"m": 1}, {"$set": {"m": 5}}, True),
    "expanded change stream": _stream,
}


def _runs(client: Any) -> dict:
    status = client.admin.command("serverStatus")
    metrics = status["metrics"]
    query = ("allowDiskUseFalse", "externalRetryableWriteCount")
    wait = metrics["getLastError"]
    # `internal`: the reads mongod makes for itself, which this server does
    # not count (a time-series insert looks for a bucket to open again).
    preferences = _flat(status["readPreferenceCounters"])
    return {
        "readPreferenceCounters": {
            k: v for k, v in preferences.items() if not k.endswith(".internal")
        },
        "rows": status["transactions"]["transactionsCollectionWriteCount"],
        "scanAndOrder": metrics["operation"]["scanAndOrder"],
        "waits": wait["wtime"]["num"],
        "unsatisfiable": wait["default"]["unsatisfiable"],
        "timeseries": metrics["timeseries"],
        "expanded": metrics["changeStreams"]["showExpandedEvents"],
        **{k: metrics["query"][k] for k in query},
    }


@pytest.fixture
def both(rust_mongo: Any, mongod_rs: Any) -> Iterator[tuple[Any, Any]]:
    """Both servers through clients alike: pymongo sends a direct connection's
    reads as `primaryPreferred`."""
    with contextlib.ExitStack() as stack:
        yield tuple(
            stack.enter_context(pymongo.MongoClient(*c.address, directConnection=True))
            for c in (rust_mongo, mongod_rs)
        )


def _seed(client: Any) -> Any:
    client.drop_database(DB)
    db = client[DB]
    db.a.insert_many([{"_id": i, "x": i} for i in range(20)])
    db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.insert_many([{"t": AT, "m": i % 2, "v": i} for i in range(6)])
    return db


@pytest.mark.parametrize("name", OPERATIONS)
def test_an_operation_moves_mongods_counters(both: Any, name: str) -> None:
    answers = []
    for client in both:
        db = _seed(client)
        before = _runs(client)
        with contextlib.suppress(OperationFailure):
            OPERATIONS[name](db)
        answers.append(_moved(before, _runs(client)))
    same(*answers)


def test_a_default_write_concern(tmp_path: Any) -> None:
    """One that cannot be met is counted as it fails; `{j: true}` takes its `w`
    from the default. On servers of its own: a default cannot be unset."""

    def moves(client: Any) -> list[dict]:
        admin, db, out = client.admin, client[DB], []
        for default in ({"w": 1}, {"w": "majority"}, {"w": 1}):
            admin.command("setDefaultRWConcern", 1, defaultWriteConcern=default)
            for body in ({}, {"writeConcern": {"j": True}}, {"writeConcern": {"w": "majority"}}):
                before = _runs(client)
                db.command({"insert": "a", "documents": [{}], **body})
                out.append(_moved(before, _runs(client)))
        return out

    with (
        rust_mongo_server(tmp_path) as ours,
        contextlib.contextmanager(_replica_set)() as theirs,
    ):
        same(moves(ours), moves(theirs))


def test_api_versions_by_application(rust_mongo: Any, mongod_rs: Any) -> None:
    answers = []
    for client in (rust_mongo, mongod_rs):
        for name, options in (("runs-plain", {}), ("runs-v1", {"server_api": ServerApi("1")})):
            with pymongo.MongoClient(
                *client.address, directConnection=True, appname=name, **options
            ) as named:
                named.admin.command("ping")
        versions = client.admin.command("serverStatus")["metrics"]["apiVersions"]
        # In no order: mongod's is a hash map's.
        answers.append({k: versions[k] for k in sorted(versions) if k.startswith("runs-")})
    same(*answers)
    assert answers[0] == {"runs-plain": ["default"], "runs-v1": ["1"]}


def test_the_connections(rust_mongo: Any, mongod_rs: Any) -> None:
    for client in (rust_mongo, mongod_rs):
        counts = client.admin.command("serverStatus")["connections"]
        assert counts["threaded"] == counts["current"]
        assert 1 <= counts["active"] <= counts["current"]


def test_the_fields_their_types_and_their_order(rust_mongo: Any, mongod_rs: Any) -> None:
    """Every field this server gives in these sections is mongod's, with its
    type and in its place."""
    given = []
    for client in (rust_mongo, mongod_rs):
        status = client.admin.command("serverStatus")
        metrics = status["metrics"]
        sections = {
            **{k: status[k] for k in ("connections", "readPreferenceCounters", "transactions")},
            **{
                k: metrics[k]
                for k in ("changeStreams", "getLastError", "operation", "query", "timeseries")
            },
        }
        fields = [(k, type(v).__name__) for k, v in _flat(sections).items()]
        # `secantus`: what this server says of itself.
        given.append(([k for k in status if k != "secantus"], list(metrics), fields))
    for ours, theirs in zip(*given, strict=True):
        same(ours, [name for name in theirs if name in ours])
