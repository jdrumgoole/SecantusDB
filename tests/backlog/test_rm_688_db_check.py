"""RM-688: `dbCheck` as mongod 8.2.11 runs it: the options it takes, where its
batches begin and end, the background runs and their queue, the throttle and
the health log. Measured 2026-11-30; each test compares with a live mongod.
"""

from __future__ import annotations

import json
import time
import uuid
from pathlib import Path
from typing import Any

import pymongo
import pytest
from bson import Binary, Int64, MaxKey, MinKey
from pymongo.errors import OperationFailure, PyMongoError

from tests.backlog.conftest import rust_mongo_server
from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture
from tests.backlog.test_rm_storage_model import _mongod_store_at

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


def _run(client: Any, cmd: dict, db: str = DB, gaps: list | None = None) -> Any:
    """What `cmd` leaves in the oplog and the health log, once it is done.
    mongod writes the health log after the oplog, through a deferred
    writer: its stop record is the last thing a run writes. `gaps`, when
    given, gets the longest time between two of the run's health records
    in milliseconds."""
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
    rows = list(health.find().skip(skip))
    if gaps is not None:
        times = [r["timestamp"] for r in rows]
        gaps.append(
            max(
                ((b - a).total_seconds() * 1000 for a, b in zip(times, times[1:], strict=False)),
                default=0,
            )
        )
    return (
        [(e["ns"], _stable(e["o"])) for e in entries],
        [_stable(r) for r in rows],
    )


def _seed(client: Any) -> Any:
    client.drop_database(DB)
    _set(
        client,
        maxDbCheckMBperSec=0,
        dbCheckHealthLogEveryNBatches=25,
        dbCheckMaxRunsOnQueue=5,
        dbCheckMaxTotalIndexKeysPerSnapshot=1000,
        dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot=1000,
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
        "dbCheckMaxTotalIndexKeysPerSnapshot": [0, -1, "x", None, 2**31, 1.5, 7],
        "dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot": [0, -1, "x", None, 2**31, 1.5, 7],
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
    """The server parameters a primary's check reads were missing."""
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
        if r.get("desc") == "dbCheck" and r.get("ns")
    ]


@pytest.mark.backlog_fixed("RM-688")
def test_a_running_db_check_is_listed_by_current_op(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 lists a running check (`desc: "dbCheck"`, `op: "none"`)
    with its parameters as the command; it was not listed at all."""
    theirs = _listed(mongod_rs)
    assert theirs, "mongod listed no running check"
    assert _listed(rust_mongo) == theirs


def _rows(client: Any, **options: Any) -> list:
    rows = client.admin.aggregate([{"$currentOp": options}])
    return [r for r in rows if r.get("desc") == "dbCheck"]


def _quiet(client: Any) -> None:
    """Wait until no run is listed, so a test's rows are its own run's.
    Each test ends its runs, but this module's tests share one mongod: on a
    CI runner (2026-11-30, PR #3326) `_killed` found mongod already listing
    a queued run (no `ns`) and, in the next test, two runs. A queued row has
    no `ns` field, so the waits read it with `get`."""
    everything = {"allUsers": True, "idleConnections": True}
    try:
        _wait("busy", lambda: not _rows(client, **everything))
    except AssertionError:
        left = [(r.get("ns"), r.get("opid"), r.get("active")) for r in _rows(client, **everything)]
        raise AssertionError(f"an earlier test's dbCheck is still listed: {left}") from None


# What a row has beside what is compared: RM-216's fields, which no row of
# this server has, and the throttle's measured rates.
ROW = ("type", "desc", "active", "isFromUserConnection", "op", "ns", "redacted", "command")


def _row(row: dict) -> Any:
    picked = {k: v for k, v in row.items() if k in (*ROW, "msg", "progress")}
    return _stable(picked), "secs_running" in row, "dataThroughputAverage" in row


def _big(client: Any) -> None:
    _seed(client)
    _set(client, maxDbCheckMBperSec=1)
    big = client[DB].big
    big.insert_many([{"_id": i, "x": i, "s": "y" * 20000} for i in range(600)])
    big.create_index("x")


def _progress(client: Any, cmd: dict) -> list:
    """A run's row in its first batch and in its second, and who lists it."""
    _big(client)
    _quiet(client)
    client[DB].command(cmd)
    everything = {"allUsers": True, "idleConnections": True}
    _wait("not listed", lambda: any(r.get("ns") for r in _rows(client, **everything)))
    time.sleep(0.4)
    out: list = [_row(r) for r in _rows(client, **everything)]
    out.append([len(_rows(client, **o)) for o in ({}, {"allUsers": True}, {"idleCursors": True})])
    for command in ({"currentOp": 1}, {"currentOp": 1, "$all": True}):
        listed = client.admin.command(command)["inprog"]
        out.append(sum(r.get("desc") == "dbCheck" for r in listed))
    _wait(
        "no rate",
        lambda: any("dataThroughputAverage" in r for r in _rows(client, **everything)),
    )
    time.sleep(0.2)
    out += [_row(r) for r in _rows(client, **everything)]
    client[DB].big.drop()
    _wait("still listed", lambda: not _rows(client, **everything))
    _seed(client)
    return out


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize(
    "cmd",
    [
        {"dbCheck": "big"},
        {"dbCheck": "big", "start": {"_id": 100}, "end": {"_id": 500}, "batchWriteConcern": {}},
        {"dbCheck": "big", "maxCount": 5000, "maxSize": 99999999, "batchWriteConcern": {"w": 1}},
    ],
    ids=["plain", "bounds", "limits"],
)
def test_a_db_check_row_has_its_progress(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    cmd: dict,
) -> None:
    """A throttled run's row: its progress over the whole collection, whatever
    its bounds, and which requests list it (not being active, few do)."""
    assert _progress(rust_mongo, cmd) == _progress(mongod_rs, cmd)


def _killed(client: Any, cmd: dict) -> Any:
    """The records and oplog markers of a run `killOp` ends."""
    _big(client)
    if cmd["dbCheck"] == 1:
        # One collection, so that mongod's order does not matter.
        for name in client[DB].list_collection_names():
            if name != "big":
                client[DB].drop_collection(name)
    _quiet(client)
    oplog, health = client.local["oplog.rs"], client.local["system.healthlog"]
    skip = health.count_documents({})
    since = {"ts": {"$gt": oplog.find_one(sort=[("$natural", -1)])["ts"]}}
    client[DB].command(cmd)
    everything = {"allUsers": True, "idleConnections": True}
    _wait("not listed", lambda: any(r.get("ns") for r in _rows(client, **everything)))
    time.sleep(0.3)
    (row,) = _rows(client, **everything)
    command = _stable(row["command"])
    client.admin.command({"killOp": 1, "op": row["opid"]})
    _wait("still listed", lambda: not _rows(client, **everything), 5)
    _wait(
        "no stop",
        lambda: any(r["operation"] == "dbCheckStop" for r in health.find().skip(skip)),
    )
    records = [_stable(r) for r in health.find().skip(skip)]
    markers = [e["o"]["type"] for e in oplog.find({**since, "o.dbCheck": {"$exists": True}})]
    _seed(client)
    return command, records, markers


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize("target", ["big", 1], ids=["collection", "database"])
def test_kill_op_ends_a_db_check(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    target: Any,
) -> None:
    """`killOp` ends a run: its health log says so, and its oplog has no
    stop entry."""
    theirs = _killed(mongod_rs, {"dbCheck": target})
    assert theirs[2] == ["start"]
    assert _killed(rust_mongo, {"dbCheck": target}) == theirs


@pytest.mark.backlog_fixed("RM-688")
def test_kill_op_ends_a_queued_db_check(rust_mongo: Any) -> None:
    """A queued run is listed with no namespace, command or clock, and killed
    leaves one record (as mongod 8.2.11's, measured 2026-11-30). Not compared
    live: there its place in the queue is never given up, so no later run
    starts; here the next one does."""
    client = rust_mongo
    _big(client)
    client[DB].other.insert_one({"_id": 1})
    health = client.local["system.healthlog"]
    skip = health.count_documents({})
    everything = {"allUsers": True, "idleConnections": True}
    client[DB].command({"dbCheck": "big"})
    client[DB].command({"dbCheck": "other"})
    _wait("not listed", lambda: len(_rows(client, **everything)) == 2)
    _wait("not started", lambda: any(r["ns"] for r in _rows(client, **everything)))
    (queued,) = [r for r in _rows(client, **everything) if not r["ns"]]
    assert (queued["command"], "secs_running" in queued) == ({}, False)
    client.admin.command({"killOp": 1, "op": queued["opid"]})
    _wait("still listed", lambda: len(_rows(client, **everything)) == 1, 5)

    def of_other() -> list:
        return [r for r in health.find().skip(skip) if r.get("namespace") == f"{DB}.other"]

    # mongod hands a health log record to a `DeferredWriter`, a thread pool of
    # one (`HealthLog::log`, r8.2.11), so the record is written a moment
    # after the run's row has gone from `currentOp`, on mongod as here (and
    # a loaded machine stretches that moment): wait for it.
    _wait("no failure record", lambda: bool(of_other()))
    ours = of_other()
    assert [(r["severity"], r["scope"], r["operation"], r["msg"]) for r in ours] == [
        ("error", "cluster", "dbCheckBatch", "dbCheck failed")
    ]
    assert ours[0]["data"]["error"] == "Interrupted: operation was interrupted"
    client[DB].command({"dbCheck": "other"})
    client[DB].big.drop()
    _wait("the queue is stuck", lambda: not _rows(client, **everything))
    _wait("no stop record", lambda: len(of_other()) >= 3)
    ours = of_other()
    assert [r["operation"] for r in ours[1:]] == ["dbCheckStart", "dbCheckStop"]
    _seed(client)


@pytest.mark.backlog_fixed("RM-688")
def test_a_queued_db_check_counts_one_interrupt_check(rust_mongo: Any) -> None:
    """mongod 8.2.11's row of a run queued behind another has
    `numInterruptChecks: 1` (measured 2026-11-30, RM-688's prose); this
    server's had 0: its wait for a turn counted no check. Not compared
    live: mongod's queue can stop until a restart (see `test_kill_op_ends_a_queued_db_check`)."""
    client = rust_mongo
    _big(client)
    client[DB].other.insert_one({"_id": 1})
    everything = {"allUsers": True, "idleConnections": True}
    client[DB].command({"dbCheck": "big"})
    client[DB].command({"dbCheck": "other"})
    _wait("not listed", lambda: len(_rows(client, **everything)) == 2)
    _wait("not started", lambda: any(r["ns"] for r in _rows(client, **everything)))
    # The row is listed before its thread reaches the wait that counts the
    # check, so a single read can come first (CI, under load): wait for the
    # count to appear, then it must be one.
    seen: list = []

    def counted() -> bool:
        (queued,) = [r for r in _rows(client, **everything) if not r["ns"]]
        seen[:] = [queued.get("numInterruptChecks")]
        return bool(seen[0])

    _wait("no check counted", counted)
    checks = seen[0]
    client[DB].big.drop()
    _wait("still listed", lambda: not _rows(client, **everything))
    _seed(client)
    assert checks == 1


def _extra_keys_row(client: Any) -> list:
    _seed(client)
    _set(client, maxDbCheckMBperSec=1)
    keys = client[DB].keys
    keys.insert_many([{"_id": i, "x": "z" * 900 + str(i)} for i in range(6000)])
    keys.create_index("x")
    client[DB].command({"dbCheck": "keys", **EXTRA})
    time.sleep(1.5)
    everything = {"allUsers": True, "idleConnections": True}
    out = [_row(r) for r in _rows(client, **everything)]
    keys.drop()
    _wait("still listed", lambda: not _rows(client, **everything))
    _seed(client)
    return out


@pytest.mark.backlog_fixed("RM-688")
def test_an_extra_index_keys_check_is_throttled(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """An `extraIndexKeysCheck` was not held to `maxDbCheckMBperSec`: 5 MB of
    keys are still being checked after a second and a half, in a row with a
    rate and no progress."""
    theirs = _extra_keys_row(mongod_rs)
    assert theirs, "mongod listed no running check"
    assert _extra_keys_row(rust_mongo) == theirs


ATTEMPTS = 6
# The longest time between two health records of a run no batch time reached:
# `maxBatchTimeMillis` is a second.
STEADY_GAP_MILLIS = 900
# What a run of the batch test below does with a second of the throttle: each
# batch ends where the throttle's wait ends it, so the records are a second
# apart.
STEADY_MILLIS = (900, 1100)


def _extra_batches(client: Any, size: int, skip: bool) -> tuple[list, list]:
    """The first three batches' counts of an `extraIndexKeysCheck` of 9,000
    keys under a 1 MB a second throttle and a 500 ms batch time, and the
    milliseconds between the start record and the batches' records: a second
    each when the run was undisturbed (the throttle's own wait ends each
    batch), the time its counts are a function of.

    The counts are wall-clock ones. A process kept from running for the 500 ms
    of a batch time at the start of a batch reads one key before its deadline,
    and gives mongod 8.2.11's `[1, 93, 172]` as it does this server's
    `[1, 188, 60]` (the process stopped for 600 ms of each second, 2026-12-11):
    the counts then say how long the machine held the server, not what the
    server does. A run in which one record is not a second from the one
    before it is such a run, and is made again."""
    _seed(client)
    _set(client, maxDbCheckMBperSec=1, dbCheckHealthLogEveryNBatches=1)
    keys = client[DB].keys
    pad = {} if skip else {"pad": "p" * 7000}
    keys.insert_many([{"_id": i, "x": f"{i:06d}" + "z" * size, **pad} for i in range(9000)])
    keys.create_index("x")
    health = client.local["system.healthlog"]
    skipped = health.count_documents({})
    options = {"maxDocsPerBatch": 10000, "maxBatchTimeMillis": 500}
    client[DB].command({"dbCheck": "keys", **EXTRA, **options, "skipLookupForExtraKeys": skip})

    def found() -> list:
        rows = list(health.find().skip(skipped))
        return [r for r in rows if r["operation"] in ("dbCheckStart", "dbCheckBatch")]

    _wait("three batches", lambda: len(found()) >= 4)
    rows = found()[:4]
    counts = [r["data"]["count"] for r in rows if r["operation"] == "dbCheckBatch"]
    millis = [
        (b["timestamp"] - a["timestamp"]).total_seconds() * 1000
        for a, b in zip(rows, rows[1:], strict=False)
    ]
    keys.drop()
    everything = {"allUsers": True, "idleConnections": True}
    _wait("still listed", lambda: not _rows(client, **everything))
    _seed(client)
    return counts, millis


def _steady(millis: list) -> bool:
    return all(STEADY_MILLIS[0] <= m <= STEADY_MILLIS[1] for m in millis)


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize("skip", [True, False], ids=["keys", "keys_and_documents"])
@pytest.mark.parametrize("size", [300, 2000])
def test_an_extra_index_keys_batch_ends_where_the_throttle_ends_it(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    size: int,
    skip: bool,
) -> None:
    """What a key and its document cost, each snapshot's seek and the second
    read that hashes the keys: to the key, as `maxBatchTimeMillis` ends each
    batch after the throttle's first wait.

    The batch time is half the throttle's second, where the counts hold
    while the work itself is a small part of it. Reading and hashing the
    keys takes time of its own, which moves where each second's share runs
    out: at 900 ms, a debug `secantusd-mdb` on a busy CI runner (about
    0.6 ms a 2 KB key) gave `[513, 371, 285]` against mongod 8.2.12's
    `[513, 1, 511]` (PR #3343). Modelled, 900 ms holds the answer only
    below about 0.2 ms a 2 KB key, and 500 ms to about 1 ms. mongod 8.2.12
    answers the same at 500 ms as at 900 ms, for both key sizes, with and
    without the documents.

    Looking a document up costs a fixed time of its own, whatever its size:
    with 300-byte keys and documents of their size a second's share was
    1,490 lookups, which the same debug server on a busy runner (about
    0.5 ms each) could not make in 500 ms, and it gave `[1001, 154, 1261]`
    against `[1490, 763, 1116]` (PR #3349). So each document also carries
    7,000 bytes the index does not, which the lookup pays for: a share is
    then 136 keys of 300 bytes and 95 of 2,000, and mongod 8.2.11 and this
    server agree on `[136, 130, 131]` and `[95, 77, 80]`."""

    def counts(client: Any) -> list:
        for _ in range(ATTEMPTS):
            out, millis = _extra_batches(client, size, skip)
            if _steady(millis):
                return out
        raise AssertionError(f"no run was undisturbed in {ATTEMPTS}: {out} at {millis} ms")

    assert counts(rust_mongo) == counts(mongod_rs)


SAME = [0, 1, 1, 1, 1, 1, 1, 1, 2, 2, 3, 4, 4, 4, 4, 4, 5]


@pytest.mark.backlog_fixed("RM-688")
def test_extra_index_keys_batches_end_among_identical_keys(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A batch had always taken every key that is the same: once a snapshot
    or a batch is full, only so many are checked, and the rest skipped.
    `maxCount` and `maxSize` count the keys looked up."""
    cases: list = [
        (SAME, total, same, {"maxDocsPerBatch": docs})
        for total in (1, 2, 3, 5, 1000)
        for same in (1, 3, 5, 7, 1000)
        for docs in (1, 4, 5000)
    ]
    limits = [{"maxCount": n} for n in (2, 4, 5, 8, 9)] + [{"maxSize": n} for n in (18, 19, 20)]
    cases += [(SAME, 1000, 1, {"maxDocsPerBatch": 4, **limit}) for limit in limits]
    bounds = {"start": {"x": 1}, "end": {"x": 4}}
    cases += [(SAME, 1000, 1, {"maxDocsPerBatch": n, **bounds}) for n in (1, 4)]
    cases += [([7] * 10, 1000, 3, {}), ([7] * 10, 2, 30, {"maxDocsPerBatch": 2})]

    def run(client: Any, case: Any) -> Any:
        values, total, same, options = case
        _set(
            client,
            dbCheckHealthLogEveryNBatches=1,
            dbCheckMaxTotalIndexKeysPerSnapshot=total,
            dbCheckMaxConsecutiveIdenticalIndexKeysPerSnapshot=same,
        )
        coll = client[DB].same
        if [d["x"] for d in coll.find(sort=[("_id", 1)])] != values:
            coll.drop()
            coll.insert_many([{"_id": i, "x": v} for i, v in enumerate(values)])
            coll.create_index("x")
        # A batch ends at `maxBatchTimeMillis` (a second) as well as at its
        # counts, so a run the machine held for that long inside a batch ends
        # one early: with the process stopped for 1,300 ms of every 1,302 this
        # server's runs of cases 1 and 4 ended a batch early twice in 120 s,
        # each with 1.3 s between two health records (2026-12-12). A run with
        # such a gap is made again; six in a row fail, naming the gaps.
        # mongod 8.2.11 does the same (measured 2026-12-12, macOS arm64):
        # stopped for 1.3 s at a time with SIGSTOP, then run for 3 to 50 ms
        # at random, it made 316 runs of cases 0 to 3 of this list; 113 had
        # a gap of 900 ms or more between health records, and one of them
        # (case 0, gap 1,309 ms) wrote five batches where an undisturbed
        # run writes four. The other 112 were stalls between batches, or
        # before the first one, and changed nothing.
        seen: list = []
        for _ in range(ATTEMPTS):
            out = _run(client, {"dbCheck": "same", **EXTRA, **options}, gaps=seen)
            if seen[-1] < STEADY_GAP_MILLIS:
                return out
        raise AssertionError(f"every run of {case} held off for a batch time: gaps {seen} ms")

    for client in (rust_mongo, mongod_rs):
        _seed(client)
    _same(cases, rust_mongo, mongod_rs, run)
    for client in (rust_mongo, mongod_rs):
        _seed(client)


@pytest.mark.backlog_fixed("RM-688")
def test_an_extra_index_keys_check_sees_writes_made_under_it(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """All its keys had been read on one snapshot, taken as it began: each
    batch is hashed on one taken after its documents are looked up."""

    def run(client: Any) -> Any:
        _seed(client)
        _set(client, maxDbCheckMBperSec=1, dbCheckHealthLogEveryNBatches=1)
        coll = client[DB].moving
        coll.insert_many([{"_id": i, "x": f"{i:06d}" + "z" * 900} for i in range(1200)])
        coll.create_index("x")
        oplog, health = client.local["oplog.rs"], client.local["system.healthlog"]
        since = oplog.find_one(sort=[("$natural", -1)])["ts"]
        skip = health.count_documents({})
        # Not the default 1000: the throttle's first wait ends at 1000 ms too,
        # and mongod's batch can end on either side of it.
        client[DB].command({"dbCheck": "moving", **EXTRA, "maxBatchTimeMillis": 900})
        time.sleep(0.4)
        coll.insert_one({"_id": -1, "x": "000100a"})
        _wait(
            "not done",
            lambda: any(r["operation"] == "dbCheckStop" for r in health.find().skip(skip)),
        )
        first = next(r for r in health.find().skip(skip) if r["operation"] == "dbCheckBatch")
        written = oplog.find_one({"ts": {"$gt": since}, "op": "i", "o._id": -1})
        out = first["data"]["count"], first["data"]["readTimestamp"] >= written["ts"]
        _seed(client)
        return out

    theirs = run(mongod_rs)
    assert theirs[1]
    assert run(rust_mongo) == theirs


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize("what", ["index", "collection"])
def test_an_index_dropped_under_an_extra_index_keys_check(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    what: str,
) -> None:
    """The record of a check abandoned in a batch names the batch's index and
    its first and last keys, and no key is recorded as extra."""

    def run(client: Any) -> Any:
        _seed(client)
        _set(client, maxDbCheckMBperSec=1)
        coll = client[DB].dropped
        coll.insert_many([{"_id": i, "x": i, "p": "z" * 900} for i in range(3000)])
        coll.create_index("x")
        health = client.local["system.healthlog"]
        skip = health.count_documents({})
        client[DB].command({"dbCheck": "dropped", **EXTRA})
        time.sleep(0.4)
        if what == "index":
            coll.drop_index("x_1")
        else:
            coll.drop()
        _wait(
            "not done",
            lambda: any(r["operation"] == "dbCheckStop" for r in health.find().skip(skip)),
        )
        records = list(health.find().skip(skip))
        for record in records:
            data = record.get("data", {})
            # It names the collection's UUID; how far it got is a matter of
            # when the drop came.
            if "error" in data:
                data["error"] = data["error"].partition(" and uuid ")[0]
                assert list(data["context"].get("lastKey", {})) == [""]
                data["context"]["lastKey"] = None
        out = [_stable(r) for r in records]
        _seed(client)
        return out

    theirs = run(mongod_rs)
    assert len(theirs) == 3
    assert run(rust_mongo) == theirs


@pytest.mark.backlog_fixed("RM-688")
def test_an_extra_index_keys_check_of_a_clustered_collection(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A clustered collection has no `_id` index to check, and its other
    indexes' keys end in its own RecordIds."""

    def run(client: Any, index: str) -> Any:
        _seed(client)
        key = {"key": {"_id": 1}, "unique": True}
        coll = client[DB].create_collection("clustered", clusteredIndex=key)
        coll.insert_many([{"_id": i, "x": i} for i in range(3)])
        coll.create_index("x")
        _set(client, dbCheckHealthLogEveryNBatches=1)
        out = _run(client, {"dbCheck": "clustered", **EXTRA, "secondaryIndex": index})
        _seed(client)
        return out

    _same(["_id_", "x_1"], rust_mongo, mongod_rs, run)


def _leave_extra_keys(client: Any) -> None:
    """Index keys whose document is gone, or no longer gives them, left by
    mongod's own failpoints."""
    coll = client[DB].left
    coll.create_index("x")
    coll.insert_many([{"_id": i, "x": x} for i, x in enumerate([1, 2.5, Int64(3), "s", 9])])
    data = {"indexName": "x_1"}

    def failing(name: str, write: Any) -> None:
        client.admin.command({"configureFailPoint": name, "mode": "alwaysOn", "data": data})
        write()
        client.admin.command({"configureFailPoint": name, "mode": "off"})

    gone, kept = "skipUnindexingDocumentWhenDeleted", "skipUpdatingIndexDocument"
    failing(gone, lambda: coll.delete_one({"_id": 1}))
    failing(gone, lambda: coll.delete_one({"_id": 2}))
    failing(kept, lambda: coll.update_one({"_id": 3}, {"$set": {"x": 77}}))
    failing(kept, lambda: coll.update_one({"_id": 4}, {"$unset": {"x": 1}}))


@pytest.mark.backlog_fixed("RM-688")
def test_extra_index_keys_are_recorded_as_mongod(tmp_path: Path) -> None:
    """The keys checked had been made from the documents, so no key was ever
    an extra one: on a store mongod left some in, each is recorded as it
    records them, and none is under `skipLookupForExtraKeys`."""

    def run(client: Any) -> list:
        _set(client, dbCheckHealthLogEveryNBatches=1, maxDbCheckMBperSec=0)
        return [
            _run(client, {"dbCheck": "left", **EXTRA, **options})
            for options in ({}, {"maxDocsPerBatch": 1}, {"skipLookupForExtraKeys": True})
        ]

    theirs: list = []

    def setup(client: Any) -> None:
        _leave_extra_keys(client)
        theirs.extend(run(client))

    store, _ = _mongod_store_at(tmp_path, setup, False, "--setParameter", "enableTestCommands=1")
    errors = [dict(r)["msg"] for r in theirs[0][1] if dict(r)["severity"] == "error"]
    assert len(errors) == 4 and len(set(errors)) == 2
    with rust_mongo_server(store) as rust:
        assert run(rust) == theirs


@pytest.mark.backlog_fixed("RM-688")
def test_a_db_check_row_has_every_field(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11's row of a running check also has `currentOpTime`,
    `numYields`, `queues`, `locks` and the like, which it lacked; a killed
    one has `killPending` after `opid`."""

    def fields(client: Any) -> tuple:
        _big(client)
        _quiet(client)
        client[DB].command({"dbCheck": "big"})
        everything = {"allUsers": True, "idleConnections": True}
        _wait("not listed", lambda: any(r.get("ns") for r in _rows(client, **everything)))
        time.sleep(0.4)
        (row,) = _rows(client, **everything)
        client[DB].big.drop()
        _wait("still listed", lambda: not _rows(client, **everything))
        _seed(client)
        return list(row), row["numYields"], type(row["numYields"])

    assert fields(rust_mongo) == fields(mongod_rs)


def _batch_counts(client: Any, cmd: dict) -> list:
    """What a run's row says it took and holds, at each of its first three
    waits for the throttle with a read's locks held."""
    _big(client)
    keys = client[DB].keys
    keys.drop()
    keys.insert_many([{"_id": i, "x": f"{i:05}" + "z" * 300} for i in range(6000)])
    keys.create_index("x")
    if cmd["dbCheck"] == 1:
        for name in client[DB].list_collection_names():
            if name != "big":
                client[DB].drop_collection(name)
    _quiet(client)
    client[DB].command(cmd)
    everything = {"allUsers": True, "idleConnections": True}
    out: list = []

    def three() -> bool:
        for r in _rows(client, **everything):
            if r["active"] or r.get("locks") != {"Global": "r"}:
                continue
            seen = [
                r["queues"],
                r["currentQueue"],
                r["lockStats"],
                r["flowControlStats"],
                r["waitingForLock"],
                r["waitingForFlowControl"],
            ]
            if seen not in out:
                out.append(seen)
        return len(out) >= 3

    _wait("too few waits", three)
    for r in _rows(client, **everything):
        client.admin.command({"killOp": 1, "op": r["opid"]})
    _wait("still listed", lambda: not _rows(client, **everything))
    _seed(client)
    return out[:3]


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize(
    "cmd",
    [
        {"dbCheck": "big"},
        {"dbCheck": "big", "batchWriteConcern": {"w": 1}},
        {"dbCheck": 1},
        {
            "dbCheck": "keys",
            **EXTRA,
            "skipLookupForExtraKeys": True,
            "maxDocsPerBatch": 2500,
            "maxBatchTimeMillis": 20000,
        },
    ],
    ids=["majority", "w1", "database", "extra_keys"],
)
def test_a_db_check_takes_mongods_locks_and_tickets(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    cmd: dict,
) -> None:
    """A run's own locks, execution tickets and flow control tickets, batch
    by batch: it holds the global IS and a ticket through the throttle's
    waits, and waits for a majority under locks of their own.

    Its count ends a batch of keys, not its time: the default second is
    also the throttle's, and mongod 8.2.11 itself gave four answers in five
    runs (2026-11-30); by count both gave one in five."""
    assert _batch_counts(rust_mongo, cmd) == _batch_counts(mongod_rs, cmd)


@pytest.mark.backlog_fixed("RM-688")
def test_a_db_check_row_has_its_held_tickets(
    tmp_path: Path,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A batch holds its ticket past `delinquentAcquisitionIntervalMillis`
    (30 by default, as this module's mongod has it), which the row counts."""

    def delinquency(client: Any) -> Any:
        _big(client)
        _quiet(client)
        client[DB].command({"dbCheck": "big"})
        everything = {"allUsers": True, "idleConnections": True}
        held: list = []

        def found() -> bool:
            held.extend(r for r in _rows(client, **everything) if "delinquencyInfo" in r)
            return bool(held)

        _wait("no delinquency", found, 10)
        for r in _rows(client, **everything):
            client.admin.command({"killOp": 1, "op": r["opid"]})
        _wait("still listed", lambda: not _rows(client, **everything))
        info = held[0]["delinquencyInfo"]
        return (
            [(k, type(v)) for k, v in info.items()],
            info["totalDelinquentAcquisitions"],
            info["maxAcquisitionDelinquencyMillis"] > 500,
            list(held[0]).index("numInterruptChecks") - list(held[0]).index("delinquencyInfo"),
        )

    interval = ("--setParameter", "delinquentAcquisitionIntervalMillis=30")
    with rust_mongo_server(tmp_path / "store", *interval) as client:
        assert delinquency(client) == delinquency(mongod_rs)


def _waits_for_a_lock(client: Any) -> Any:
    """Start a run under `fsyncLock`: its row as it waits to write."""
    _big(client)
    _quiet(client)
    client.admin.command({"fsync": 1, "lock": True})
    # The command takes no write's locks, so it answers (RM-943).
    with pymongo.timeout(10):
        client[DB].command({"dbCheck": "big"})
    found: list = []

    def waiting() -> bool:
        rows = _rows(client, allUsers=True, idleConnections=True)
        # A row of mongod's can be listed before it has the field (CI,
        # 2026-12-01): that run is not waiting yet.
        found.extend(r for r in rows if r.get("waitingForLock"))
        return bool(found)

    _wait("not waiting", waiting, 10)
    return found[0]


@pytest.mark.backlog_fixed("RM-688")
def test_a_db_check_row_has_the_lock_it_waits_for(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """The lock a run waits for is among its `locks`, and counted."""

    def waiting(client: Any) -> Any:
        try:
            row = _waits_for_a_lock(client)
        finally:
            client.admin.command({"fsyncUnlock": 1})
        for r in _rows(client, allUsers=True, idleConnections=True):
            client.admin.command({"killOp": 1, "op": r["opid"]})
        _wait("still listed", lambda: not _rows(client, allUsers=True, idleConnections=True))
        _seed(client)
        return row["locks"], row["lockStats"]

    assert waiting(rust_mongo) == waiting(mongod_rs)


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize("end", ["kill", "stop"])
def test_a_db_check_waiting_for_a_lock_ends(tmp_path: Path, end: str) -> None:
    """`killOp` ends a run's wait for a lock, and so does stopping the
    server, which waits for its runs' threads."""
    with rust_mongo_server(tmp_path / "store") as client:
        row = _waits_for_a_lock(client)
        if end == "kill":
            client.admin.command({"killOp": 1, "op": row["opid"]})
            everything = {"allUsers": True, "idleConnections": True}
            _wait("still listed", lambda: not _rows(client, **everything), 5)
            client.admin.command({"fsyncUnlock": 1})
        began = time.monotonic()
    # The fixture kills a server that has not stopped after 20 seconds.
    assert time.monotonic() - began < 15, "the server did not stop"


@pytest.mark.backlog_fixed("RM-943")
@pytest.mark.parametrize("target", ["big", 1], ids=["collection", "database"])
def test_the_db_check_command_takes_a_reads_locks(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    target: Any,
) -> None:
    """The `dbCheck` command, unlike its run, only reads: it took a write's
    locks, so it did not answer under `fsyncLock`, and a flow control
    ticket."""

    def line(client: Any) -> Any:
        for name in client[DB].list_collection_names():
            client[DB].drop_collection(name)
        for name in ("big", "m1", "m2"):
            client[DB][name].insert_one({"_id": 1})
        _quiet(client)
        client[DB].command({"profile": 0, "slowms": -1})
        try:
            client[DB].command({"dbCheck": target})
        finally:
            client[DB].command({"profile": 0, "slowms": 100})
        _wait("busy", lambda: not _rows(client, allUsers=True, idleConnections=True))
        lines = [json.loads(x) for x in client.admin.command("getLog", "global")["log"]]
        attr = [
            x["attr"]
            for x in lines
            if x.get("msg") == "Slow query"
            and x["attr"].get("command", {}).get("dbCheck") == target
        ][-1]
        _seed(client)
        return attr["locks"], attr.get("flowControl")

    assert line(rust_mongo) == line(mongod_rs)


@pytest.mark.backlog_fixed("RM-944")
def test_commands_that_write_nothing_answer_under_fsync_lock(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Their locks are none, or a read's. They took a write's, so until the
    unlock a pymongo client could not close (it sends `endSessions`), nor
    `currentOp` find an operation, nor `killOp` kill one."""

    def answers(client: Any) -> list:
        sessions = [{"id": Binary(uuid.uuid4().bytes, 4)}]
        commands: list[dict] = [
            *({name: sessions} for name in ("endSessions", "refreshSessions", "killSessions")),
            *({name: []} for name in ("killAllSessions", "killAllSessionsByPattern")),
            *({n: 1} for n in ("startSession", "currentOp", "lockInfo", "replSetGetStatus")),
            *({n: 1} for n in ("replSetGetConfig", "rotateCertificates", "logout")),
            {"killOp": 1, "op": 999999},
            {"setParameter": 1, "logLevel": 0},
            {"replSetFreeze": 0},
            {"profile": -1},
        ]
        out: list = []
        client.admin.command({"fsync": 1, "lock": True})
        try:
            for command in commands:
                name = next(iter(command))
                try:
                    with pymongo.timeout(5):
                        out.append((name, client.admin.command(command)["ok"]))
                except OperationFailure as e:
                    out.append((name, e.code))
                except PyMongoError as e:
                    out.append((name, type(e).__name__))
        finally:
            client.admin.command({"fsyncUnlock": 1})
        return out

    theirs = answers(mongod_rs)
    assert all(ok == 1.0 for name, ok in theirs if name != "replSetFreeze"), theirs
    assert answers(rust_mongo) == theirs


_FLUSHER = "pauseJournalFlusherBeforeFlush"


def _hold_flusher(client: Any) -> None:
    """Hold the journal flusher, as `mongod`'s `pauseJournalFlusherBeforeFlush`
    does, once it is parked at the failpoint (`mongod`'s may be mid-cycle when
    the failpoint is set; this server's pause is immediate)."""
    reply = client.admin.command("configureFailPoint", _FLUSHER, mode="alwaysOn")
    if "count" in reply:
        client.admin.command(
            {
                "waitForFailPoint": _FLUSHER,
                "timesEntered": reply["count"] + 1,
                "maxTimeMS": 10_000,
            }
        )


def _release_flusher(client: Any) -> None:
    """Let the flusher go, and give it time to leave the failpoint: one set
    again while it is still parked there is never entered anew, and
    `_hold_flusher` would wait for that for ever."""
    client.admin.command("configureFailPoint", _FLUSHER, mode="off")
    time.sleep(0.25)


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize(
    "concern",
    [None, {"w": 1}, {"w": 1, "j": True}, {"w": 1, "fsync": True}, {"w": "majority", "j": False}],
    ids=["default", "w1", "journal", "fsync", "majority-no-journal"],
)
def test_a_db_check_makes_mongods_interrupt_checks(
    rust_mongo_test_commands: Any,
    mongod_rs_test_commands: Any,
    concern: Any,
) -> None:
    """The checks a run makes from one batch's throttle wait to the next's
    were mongod 8.2.11's (2026-12-07), for 53 documents: 65 under the
    default write concern (a majority), 58 under `w: 1`, 64 under `j`, 62
    under `fsync` and 61 under a majority with `j: false`. The run's sleep
    counted none, its read yielded for the clock, and every write concern
    waited as a majority's did.

    A batch whose write concern waits for the journal waits for the flusher,
    which moves every 100 ms: one that finds it moved already makes two
    checks fewer (63 for the default, once in CI, 2026-12-10). So the flusher
    is held from each throttle wait until the next batch is PARKED in its
    wait (its `numInterruptChecks` has stood still for 0.4 s), then released:
    on both servers the wait is made."""
    waits = concern != {"w": 1}

    def checks(client: Any) -> int:
        _big(client)
        _quiet(client)
        cmd: dict = {"dbCheck": "big"}
        if concern is not None:
            cmd["batchWriteConcern"] = concern
        everything = {"allUsers": True, "idleConnections": True}
        at: dict = {}
        if waits:
            _hold_flusher(client)
        try:
            client[DB].command(cmd)
            last = -1
            while len(at) < 3:
                if waits:
                    # The batch has woken (its checks moved on from the
                    # throttle wait's) and stood still in its wait.
                    seen, since = None, time.monotonic()
                    deadline = since + 30
                    while True:
                        rows = _rows(client, **everything)
                        now = max((r.get("numInterruptChecks", -1) for r in rows), default=-1)
                        if now != seen:
                            seen, since = now, time.monotonic()
                        elif seen > last and time.monotonic() - since >= 0.4:
                            break
                        assert time.monotonic() < deadline, f"never parked: {rows}"
                        time.sleep(0.02)
                    _release_flusher(client)

                def sleeping() -> bool:
                    for r in _rows(client, **everything):
                        done = r.get("progress", {}).get("done")
                        # mongod lists a row without `locks` for a moment as the
                        # run changes state (once in CI, 2026-12-30): not the sleep.
                        if (
                            not r["active"]
                            and r.get("locks") == {"Global": "r"}
                            and done not in at
                        ):
                            at[done] = r["numInterruptChecks"]
                            return True
                    return False

                _wait("too few waits", sleeping)
                last = max(at.values())
                if waits and len(at) < 3:
                    _hold_flusher(client)
        finally:
            if waits:
                _release_flusher(client)
        for r in _rows(client, **everything):
            client.admin.command({"killOp": 1, "op": r["opid"]})
        _wait("still listed", lambda: not _rows(client, **everything))
        _seed(client)
        _, second, third = sorted(at)[:3]
        return at[third] - at[second]

    # The wait for the oplog's holes comes before the flusher's, and mongod
    # has no failpoint to hold its visibility thread: when the batch's entry
    # is visible already the wake's check is not made (61, not 62, under
    # `fsync`; once in CI, 2026-12-26). This server always counts the wait
    # made, so its count is looked for among mongod's own, as for a write's
    # (`MONGOD_RUNS` in `tests/mongod_live/test_interrupt_checks.py`).
    ours = checks(rust_mongo_test_commands)
    seen = [checks(mongod_rs_test_commands)]
    while waits and ours != seen[-1] and len(seen) < 5:
        seen.append(checks(mongod_rs_test_commands))
    assert ours in seen, f"ours {ours}, mongod's runs {seen}"


@pytest.mark.backlog_fixed("RM-688")
def test_a_batch_write_concern_is_parsed_as_mongods(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A `batchWriteConcern` was refused as mongod 8.2.11's
    `WriteConcernOptions` refuses it (2026-12-07); this server took any
    object."""
    concerns = [
        {"w": "bogus"},
        {"w": -1},
        {"j": "x"},
        {"wtimeout": "x"},
        {"zz": 1},
        {"w": 1, "j": True, "fsync": True},
        {"w": 0},
    ]

    def answers(client: Any) -> list:
        _seed(client)
        _quiet(client)
        return [_error(client, DB, {"dbCheck": "a", "batchWriteConcern": wc}) for wc in concerns]

    assert answers(rust_mongo) == answers(mongod_rs)


@pytest.mark.backlog_fixed("RM-688")
@pytest.mark.parametrize("w", [2, "nosuch", {"dc": 1}], ids=["count", "mode", "tags"])
def test_an_unsatisfiable_batch_write_concern_fails_the_batch(
    w: Any,
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """A `w` one node cannot satisfy (`w: 2`, an unknown mode, a tag set):
    mongod 8.2.11 records "dbCheck failed waiting for writeConcern" with
    the wait's error and stops the run (2026-12-07); this server's wait
    succeeded until then."""

    def health(client: Any) -> Any:
        _seed(client)
        _quiet(client)
        return _run(client, {"dbCheck": "a", "batchWriteConcern": {"w": w, "wtimeout": 300}})

    assert health(rust_mongo) == health(mongod_rs)
