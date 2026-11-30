"""RM-688: `dbCheck` as mongod 8.2.11 runs it: the options it takes, where its
batches begin and end, the background runs and their queue, the throttle and
the health log. Measured 2026-11-30; each test compares with a live mongod.
"""

from __future__ import annotations

import time
from typing import Any

import pytest
from bson import MaxKey, MinKey
from pymongo.errors import OperationFailure

from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture

pytestmark = pytest.mark.timeout(180)

DB = "rm688"
EXTRA = {"validateMode": "extraIndexKeysCheck", "secondaryIndex": "x_1"}
VOLATILE = ("_id", "timestamp", "collectionUUID", "batchId", "readTimestamp", "uuid", "optime")


def _set(client: Any, **params: Any) -> None:
    for name, value in params.items():
        client.admin.command({"setParameter": 1, name: value})


def _wait(what: str, done: Any, seconds: float = 30) -> None:
    deadline = time.monotonic() + seconds
    while not done():
        assert time.monotonic() < deadline, what
        time.sleep(0.05)


def _stable(value: Any) -> Any:
    """`value` as ordered pairs, without what differs on every run."""
    if isinstance(value, dict):
        return [(k, _stable(v)) for k, v in value.items() if k not in VOLATILE]
    if isinstance(value, list):
        return [_stable(v) for v in value]
    return value


def _error(client: Any, db: str, cmd: dict) -> Any:
    try:
        return client[db].command(cmd)["ok"]
    except OperationFailure as e:
        assert e.details is not None
        # The list of types is in an order of the build's own.
        head, _, types = e.details["errmsg"].partition("expected types ")
        return e.code, head, sorted(types.strip("'[]").split(", "))


def _run(client: Any, cmd: dict, db: str = DB) -> Any:
    """What `cmd` leaves in the oplog and the health log, once it is done.
    mongod writes the health log after the oplog, through a deferred
    writer: its stop record is the last thing a run writes."""
    oplog, health = client.local["oplog.rs"], client.local["system.healthlog"]
    start = oplog.find_one(sort=[("$natural", -1)])["ts"]
    skip = health.count_documents({})
    reply = _error(client, db, cmd)
    if reply != 1.0:
        return reply
    _wait(
        f"{cmd} did not finish",
        lambda: any(r["operation"] == "dbCheckStop" for r in health.find().skip(skip)),
    )
    entries = oplog.find({"ts": {"$gt": start}, "o.dbCheck": {"$exists": True}})
    return (
        [(e["ns"], _stable(e["o"])) for e in entries],
        [_stable(r) for r in health.find().skip(skip)],
    )


def _seed(client: Any) -> Any:
    client.drop_database(DB)
    _set(
        client,
        maxDbCheckMBperSec=0,
        dbCheckHealthLogEveryNBatches=25,
        dbCheckMaxRunsOnQueue=5,
    )
    coll = client[DB].a
    coll.insert_many([{"_id": i, "x": i, "s": "x" * 1000} for i in range(20)])
    coll.create_index("x")
    return coll


def _same(cases: list, ours: Any, theirs: Any, run: Any) -> None:
    for case in cases:
        assert run(ours, case) == run(theirs, case), case


@pytest.mark.backlog_fixed("RM-688")
def test_db_check_options_are_parsed_as_mongod(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """Each option's type and range was checked, and `maxBytesPerBatch` and
    `maxCountPerSecond` were no options: every one had been taken, whatever
    its value."""
    values = ["x", 1.5, True, None, {}, [], -1, 0, 2**40]
    bad: dict[str, list] = {
        "start": ["x", 1, True, []],
        "end": ["x", 1, True, []],
        "maxCount": ["x", True, {}, []],
        "maxSize": ["x", True, {}, []],
        "maxDocsPerBatch": ["x", True, {}, [], -1, 0, 10001, 2**40],
        "maxBatchTimeMillis": ["x", True, {}, [], -1, 0, 1.5, 9, 20001],
        "snapshotRead": ["x", {}, [], 0, False],
        "batchWriteConcern": ["x", 1, True, []],
        "validateMode": ["x", 1, True, {}, []],
        "secondaryIndex": ["x", 1, True, {}, []],
        "skipLookupForExtraKeys": ["x", 1, -1, True, {}, []],
        "bsonValidateMode": ["x", 1, True, {}, []],
        "maxBytesPerBatch": values,
        "maxCountPerSecond": values,
    }
    cases: list = [(DB, {"dbCheck": "a", k: v}) for k, vs in bad.items() for v in vs]
    cases += [(DB, {"dbCheck": v}) for v in (None, True, {}, [], "")]
    cases += [(DB, {"dbCheck": 1, k: 1}) for k in ("x", "maxCount", "maxSize")]
    cases += [(DB, {"dbCheck": "nope", k: v}) for k, v in [("snapshotRead", False)]]
    cases += [(DB, {"dbCheck": "nope", "secondaryIndex": "q"})]
    cases += [("local", {"dbCheck": 1}), ("local", {"dbCheck": "oplog.rs"})]
    cases += [("local", {"dbCheck": "nope"}), ("rm688none", {"dbCheck": 1})]
    for client in (rust_mongo, mongod_rs):
        _seed(client)
    _same(cases, rust_mongo, mongod_rs, lambda c, case: _error(c, *case))


@pytest.mark.backlog_fixed("RM-688")
def test_db_check_batches_as_mongod(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """`start` (excluded), `end` (included), `maxCount` and `maxSize` bounded
    a check as on mongod, and every n-th batch was in the health log."""
    cases: list[dict] = [
        {"start": {"_id": 3}},
        {"end": {"_id": 6}},
        {"start": {"_id": 3}, "end": {"_id": 9}, "maxDocsPerBatch": 2},
        {"start": {"_id": 9}, "end": {"_id": 3}},
        {"start": {}},
        {"end": {}},
        {"start": {"x": 3}},
        {"end": {"_id": 3, "x": 1}},
        {"start": {"_id": "a"}},
        {"start": None, "end": None, "maxCount": None},
        {"start": {"_id": 3}, "end": {"_id": 9}, "maxCount": 5},
        {"end": {"_id": 9.5}, "maxCount": 10},
        {"maxCount": -1},
        {"maxCount": 3, "maxDocsPerBatch": 2},
        *({"maxSize": n} for n in (0, 1029, 1030, 2500, 20579, 20580)),
        {"maxSize": 5500, "maxDocsPerBatch": 3},
        {"minKey": "x", "maxKey": 3, "snapshotRead": True},
        {"maxDocsPerBatch": 4},
        *({**EXTRA, "maxSize": n, "maxDocsPerBatch": 1} for n in (0, 4, 5, 9, 10, 40)),
        {**EXTRA, "start": {"_id": 3}, "end": {"_id": 9}, "maxDocsPerBatch": 4},
        {**EXTRA, "start": {}},
        {**EXTRA, "end": {}},
        {**EXTRA, "maxCount": 0},
    ]
    for client in (rust_mongo, mongod_rs):
        _seed(client)
        _set(client, dbCheckHealthLogEveryNBatches=3)
    _same(cases, rust_mongo, mongod_rs, lambda c, case: _run(c, {"dbCheck": "a", **case}))


@pytest.mark.backlog_fixed("RM-688")
def test_db_check_collection_kinds_as_mongod(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """A clustered and a collated collection, `_id`s at both ends of the
    order, and a whole database's 5000-document batches."""

    def seed(client: Any) -> None:
        _seed(client)
        _set(client, dbCheckHealthLogEveryNBatches=1)
        db = client[DB]
        db.e.insert_many([{"_id": MinKey()}, {"_id": 1}, {"_id": MaxKey()}])
        db.create_collection("cl", clusteredIndex={"key": {"_id": 1}, "unique": True})
        db.cl.insert_many([{"_id": i} for i in range(5)])
        db.create_collection("co", collation={"locale": "en", "strength": 2})
        db.co.insert_many([{"_id": k} for k in "bAcD"])
        client.drop_database("rm688w")
        client.rm688w.q.insert_many([{"_id": i} for i in range(12000)])

    for client in (rust_mongo, mongod_rs):
        seed(client)
    cases: list = [
        (DB, {"dbCheck": "e"}),
        (DB, {"dbCheck": "cl", "maxDocsPerBatch": 2}),
        (DB, {"dbCheck": "cl", "start": {"_id": 1}, "end": {"_id": 3}}),
        (DB, {"dbCheck": "co", "maxDocsPerBatch": 2}),
        (DB, {"dbCheck": "co", "start": {"_id": "A"}, "end": {"_id": "c"}}),
        ("rm688w", {"dbCheck": 1}),
    ]
    _same(cases, rust_mongo, mongod_rs, lambda c, case: _run(c, case[1], case[0]))


def _throttled(client: Any, step: int = 1) -> Any:
    """Eight runs of a collection that takes a minute at 1 MB a second, and
    a drop of it: the batches, what was refused, and how the runs ended.

    Each run differs (`step`) where mongod is compared: 8.2.11 takes a queued
    run with the running one's parameters for that run, so it starts them all
    at once, and then its queue can stop for good (its `DbCheckJob` threads
    wait in `run()` for a turn that does not come; measured 2026-11-30)."""
    coll = _seed(client)
    _set(client, maxDbCheckMBperSec=1)
    big = client[DB].big
    big.insert_many([{"_id": i, "s": "y" * 20000} for i in range(3000)])
    big.create_index("q")
    health, oplog = client.local["system.healthlog"], client.local["oplog.rs"]
    ns = f"{DB}.big"
    skip = health.count_documents({})
    # Another test's `big` was checked under the same name.
    since = {"ts": {"$gt": oplog.find_one(sort=[("$natural", -1)])["ts"]}, "o.dbCheck": ns}
    extra = {"validateMode": "extraIndexKeysCheck", "secondaryIndex": "q_1"}
    slowest = 0.0
    for i in range(8):
        began = time.monotonic()
        options = extra if i == 3 else {"maxDocsPerBatch": 500 + i * step}
        client[DB].command({"dbCheck": "big", **options})
        slowest = max(slowest, time.monotonic() - began)
        # A run of mongod's does not always queue in its command's order:
        # sent together, Linux 8.2.12 had them as 500, 502, 5000, 504, 501
        # (CI, 2026-11-30). Each has queued before the next is sent.
        time.sleep(0.5)
    # The whole check takes a minute.
    answered = slowest < 5
    batch = {**since, "o.type": "batch"}
    _wait("no throttled batches", lambda: oplog.count_documents(batch) >= 2)
    batches = [(e["o"]["batchStart"], e["o"]["batchEnd"]) for e in oplog.find(batch).limit(2)]
    big.drop()
    _wait(
        "the runs did not end",
        lambda: (
            sum(
                r["operation"] == "dbCheckStop" and r.get("namespace") == ns
                for r in health.find().skip(skip)
            )
            >= 5
        ),
    )
    records = list(health.find().skip(skip))
    errors = [_stable(r) for r in records if r["severity"] == "error"]
    gone = sorted(
        (r["msg"], r["scope"], r["data"]["error"].split(" and uuid ")[0])
        for r in records
        if r["severity"] == "warning"
    )
    markers = [e["o"]["type"] for e in oplog.find({**since, "o.type": {"$ne": "batch"}})]
    assert coll.count_documents({}) == 20
    return answered, batches, errors, gone, markers


@pytest.mark.backlog_fixed("RM-688")
def test_db_check_runs_in_the_background_as_mongod(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """The command answered at once; runs queued, five at most with the
    running one; `maxDbCheckMBperSec` ended a batch; and a dropped collection
    ended its runs."""
    ours = _throttled(rust_mongo)
    assert ours == _throttled(mongod_rs)
    assert ours[0] and len(ours[2]) == 3


def _parameters(client: Any) -> list:
    _seed(client)
    out: list = []
    for name, values in {
        "maxDbCheckMBperSec": [-1, "x", 1.5, 1025],
        "dbCheckHealthLogEveryNBatches": [0, 10001, "x", 10000],
        "dbCheckMaxRunsOnQueue": [0, 101, 1000, 100],
    }.items():
        for value in values:
            try:
                out.append(client.admin.command({"setParameter": 1, name: value})["was"])
            except OperationFailure as e:
                assert e.details is not None
                out.append((e.code, e.details["errmsg"]))
        out.append(client.admin.command({"getParameter": 1, name: 1})[name])
    _seed(client)
    return out


@pytest.mark.backlog_fixed("RM-688")
def test_identical_db_check_runs_take_turns(rust_mongo: Any) -> None:
    """Runs with the same parameters ran one at a time, and all ended. (Not
    compared: mongod 8.2.11 runs them together and can hang; `_throttled`.)"""
    _, batches, errors, gone, markers = _throttled(rust_mongo, step=0)
    assert batches == [({"_id": MinKey()}, {"_id": 52}), ({"_id": 52}, {"_id": 105})]
    assert (len(errors), len(gone)) == (3, 5)
    assert markers == ["start", "stop"] * 5


@pytest.mark.backlog_fixed("RM-688")
def test_db_check_parameters_as_mongod(rust_mongo: Any, mongod_rs: Any) -> None:  # noqa: F811
    """The three server parameters a primary's check reads were missing."""
    assert _parameters(rust_mongo) == _parameters(mongod_rs)


def _listed(client: Any) -> list:
    _seed(client)
    _set(client, maxDbCheckMBperSec=1)
    big = client[DB].big
    big.insert_many([{"_id": i, "s": "y" * 20000} for i in range(600)])
    oplog, health = client.local["oplog.rs"], client.local["system.healthlog"]
    skip = health.count_documents({})
    since = {"ts": {"$gt": oplog.find_one(sort=[("$natural", -1)])["ts"]}}
    client[DB].command({"dbCheck": "big"})
    batch = {**since, "o.dbCheck": f"{DB}.big", "o.type": "batch"}
    _wait("no batch", lambda: oplog.count_documents(batch) >= 1)
    # A throttled check is not active, which `idleConnections` lists.
    current = {"$currentOp": {"allUsers": True, "idleConnections": True}}
    rows = list(client.admin.aggregate([current]))
    big.drop()
    _wait(
        "no stop",
        lambda: any(r["operation"] == "dbCheckStop" for r in health.find().skip(skip)),
    )
    _seed(client)
    return [
        (r["op"], r["ns"], _stable(r["command"]))
        for r in rows
        if r.get("desc") == "dbCheck" and r["ns"]
    ]


@pytest.mark.backlog("RM-688")
def test_a_running_db_check_is_listed_by_current_op(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 lists a running check (`desc: "dbCheck"`, `op: "none"`)
    with its parameters as the command."""
    theirs = _listed(mongod_rs)
    assert theirs, "mongod listed no running check"
    assert _listed(rust_mongo) == theirs
