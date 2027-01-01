"""What the `Slow query` line and profile entry still leave out after RM-023
(2026-10-27), and the regression tests of what RM-023 put in.

Each gap test runs one operation on both servers with every operation
logged and profiled (`tests/backlog/opdebug.py`) and compares the one thing
its item names with mongod 8.2's.
"""

from __future__ import annotations

import contextlib
import datetime
import json
import threading
import time
from collections.abc import Iterator
from typing import Any

import pymongo
import pytest
from pymongo.write_concern import WriteConcern

from tests.backlog.opdebug import fresh, logged, no_timed_batches, no_timed_yields, seed
from tests.server_pipes import watch_server


def _both(
    rust_mongo: Any, mongod_rs: Any, op: Any, setup: Any = seed, name: str | None = None
) -> dict:
    return {
        "rust": logged(rust_mongo, False, setup, op, name=name),
        "mongod": logged(mongod_rs, True, setup, op, name=name),
    }


def _line(lines: list, command: str) -> dict:
    for _, attr in lines:
        cmd = attr.get("command", {})
        if next(iter(cmd), "") == command:
            return attr
    raise AssertionError(f"no line for {command}: {lines}")


# ------------------------------------------------------------- RM-023 --


_COUNTED = (
    "keysExamined",
    "docsExamined",
    "hasSortStage",
    "nMatched",
    "nBatches",
    "nModified",
    "ninserted",
    "ndeleted",
    "nUpserted",
    "cursorExhausted",
    "keysInserted",
    "keysDeleted",
    "nreturned",
)


def _counts(attr: dict) -> dict:
    return {k: attr[k] for k in _COUNTED if k in attr}


_READS = {
    "count": lambda d: d.command("count", "c", query={"x": {"$gt": 3}}),
    "distinct": lambda d: d.c.distinct("y", {"x": {"$lt": 7}}),
    "aggregate": lambda d: list(
        d.c.aggregate([{"$match": {"x": {"$gte": 4}}}, {"$group": {"_id": "$y", "n": {"$sum": 1}}}])
    ),
    "find": lambda d: list(d.c.find({"z": 0}).sort("y", 1)),
}


@pytest.mark.backlog_fixed("RM-023")
def test_a_read_that_does_not_stream_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line and profile entry for a `count` through a
    COUNT_SCAN (9 keys for 8 matches: the scan counts the call that finds
    its end), a `distinct`, an `aggregate` read whole for a `$group` and a
    `find` with a blocking sort carry the keys and documents its plan
    examined (measured 2026-10-27). This server's had none."""
    answers = {}
    for name, op in _READS.items():
        got = _both(rust_mongo, mongod_rs, op)
        answers[name] = {
            server: (_counts(_line(lines, name)), [_counts(e) for e in entries])
            for server, (lines, entries) in got.items()
        }
    assert answers["count"]["mongod"][0]["keysExamined"] == 9
    for name, a in answers.items():
        assert a["rust"] == a["mongod"], name


_WRITES = {
    "update_one": lambda d: d.c.update_one({"x": {"$gte": 5}}, {"$set": {"x": 55}}),
    "upsert": lambda d: d.c.update_one({"x": 999}, {"$set": {"y": 9}}, upsert=True),
    "delete_many": lambda d: d.c.delete_many({"z": 0}),
    "findAndModify": lambda d: d.c.find_one_and_update({"x": 3}, {"$set": {"q": 1}}),
    "insert": lambda d: (
        d.c.create_index([("y", 1), ("z", 1)]),
        d.c.insert_one({"x": [1, 2, 3], "y": 1, "z": [4, 5]}),
    ),
}


@pytest.mark.backlog_fixed("RM-023")
def test_a_write_counts_what_it_examined_and_the_keys_it_wrote(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for each update and delete statement, and for
    an insert and a `findAndModify`, carries what the statement's plan
    examined, its plan and cache key, and the index keys it inserted and
    deleted -- an update's both, an upsert's inserted, a delete's deleted,
    a multikey insert one per key (6 for `{x: [1, 2, 3], y: 1, z: [4, 5]}`
    over `_id`, `x` and `{y, z}`). Measured 2026-10-27."""
    fields = (*_COUNTED, "planSummary", "planCacheShapeHash", "planCacheKey")
    answers = {}
    for name, op in _WRITES.items():
        got = _both(rust_mongo, mongod_rs, op)
        answers[name] = {
            server: [
                (c, attr.get("type"), {k: attr[k] for k in fields if k in attr})
                for c, attr in lines
                if next(iter(attr.get("command", {})), "") != "createIndexes"
            ]
            for server, (lines, _) in got.items()
        }
    assert answers["insert"]["mongod"][-1][2]["keysInserted"] == 6
    for name, a in answers.items():
        assert a["rust"] == a["mongod"], name


@pytest.mark.backlog_fixed("RM-023")
def test_a_line_names_its_engine_concerns_and_collection(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for a `find` and for an insert under `{w: 1}`:
    `isFromUserConnection`, `collectionType`, `queryFramework`, the read
    concern and the write concern with their provenance, and the
    `remote` and `protocol`, each in its place (measured 2026-10-27)."""
    ops = {
        "find": lambda d: list(d.c.find({"x": 1})),
        "insert": lambda d: d.get_collection("c", write_concern=WriteConcern(w=1)).insert_one(
            {"_id": 500}
        ),
    }
    shown = (
        "isFromUserConnection",
        "collectionType",
        "queryFramework",
        "readConcern",
        "writeConcern",
        "protocol",
    )
    leave_out = {
        # RM-355, RM-358, RM-360, RM-357 and the times.
        "queues",
        "queryShapeHash",
        "numInterruptChecks",
        "locks",
        "flowControl",
        "storage",
    }
    for name, op in ops.items():
        got = _both(rust_mongo, mongod_rs, op)
        lines = {s: _line(lines, name) for s, (lines, _) in got.items()}
        values = {s: {k: a.get(k) for k in shown} for s, a in lines.items()}
        order = {s: [k for k in a if k not in leave_out] for s, a in lines.items()}
        assert values["rust"] == values["mongod"], name
        assert order["rust"] == order["mongod"], name
        assert isinstance(lines["rust"].get("remote"), str), name


@pytest.mark.backlog_fixed("RM-023")
def test_storage_says_what_the_engine_read(tmp_path: Any) -> None:
    """A read whose pages are not in the cache says so in its line's
    `storage`: `data.bytesRead` and `data.timeReadingMicros`, as mongod's
    does, from WiredTiger's per-session statistics for the sessions the
    operation used. Read here from a collection a restart left on disk
    only (a server of the test's own)."""
    import json
    import subprocess

    import pymongo

    from tests.backlog.conftest import _RS_BANNER, RS_BINARY, drain_output

    def start() -> tuple[subprocess.Popen, Any]:
        proc = subprocess.Popen(
            [str(RS_BINARY), "--port", "0", "--storage-path", str(tmp_path)],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        watch_server(proc, str(tmp_path))
        assert proc.stdout is not None
        line, m = "", None
        for _ in range(20):
            line = proc.stdout.readline()
            m = _RS_BANNER.search(line)
            if m or not line:
                break
        assert m, f"secantusd-mdb did not start: {line!r}"
        drain_output(proc)
        return proc, pymongo.MongoClient(host=m.group(1), port=int(m.group(2)))

    proc, client = start()
    try:
        client.s.big.insert_many([{"i": i, "b": "x" * 50_000} for i in range(200)])
        client.close()
        proc.terminate()
        proc.wait(60)
        proc, client = start()
        client.s.command("profile", 0, slowms=0)
        list(client.s.big.find({"i": {"$lt": 100}}))
        client.s.command("profile", 0, slowms=100)
        lines = [
            json.loads(line)["attr"]
            for line in client.admin.command("getLog", "global")["log"]
            if "Slow query" in line
        ]
        finds = [a for a in lines if a.get("ns") == "s.big" and "find" in a.get("command", {})]
        assert finds, "no line for the find"
        data = finds[-1].get("storage", {}).get("data", {})
        assert data.get("bytesRead", 0) > 0, finds[-1]
        assert isinstance(data.get("timeReadingMicros"), int), finds[-1]
    finally:
        client.close()
        proc.terminate()
        proc.wait(60)


# ------------------------------------------------------------- RM-355 --


@pytest.mark.backlog_fixed("RM-355")
def test_a_line_says_what_execution_control_admitted(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for every command carries `queues` (the
    ingress and execution admissions it took) and its `storage` section
    `timeWaitingMicros.storageExecutionMicros`, the time it waited for
    execution admission, so a `find` always has `storage` (measured
    2026-10-27). This server's line printed neither until 2026-11-09; the
    counts are compared operation by operation in
    `tests/mongod_live/test_slow_query_lines.py`."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.c.find({"x": {"$gt": 1}})))
    answers = {}
    for server, (lines, _) in got.items():
        attr = _line(lines, "find")
        waiting = attr.get("storage", {}).get("timeWaitingMicros", {})
        answers[server] = (
            sorted(attr.get("queues", {})),
            "storageExecutionMicros" in waiting,
        )
    assert answers["mongod"] == (["execution", "ingress"], True)
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
def test_admission_control_is_reported_where_mongod_reports_it(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's `serverStatus.queues` has the connection limiter's
    `ingressSessionEstablishment` beside `execution` and `ingress`, and a
    `$currentOp` row has the operation's `queues` (each pool's
    `admissions`, `totalTimeQueuedMicros`, `isHoldingTicket`) and its
    `currentQueue` (measured 2026-11-09). This server's had neither until
    2026-11-12; the values are compared in
    `tests/mongod_live/test_ingress_admission.py`."""
    answers = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        status = client.admin.command("serverStatus")["queues"]
        rows = list(
            client.admin.aggregate([{"$currentOp": {}}, {"$match": {"command.aggregate": 1}}])
        )
        assert len(rows) == 1, server
        answers[server] = (
            sorted(status),
            {pool: sorted(q) for pool, q in rows[0].get("queues", {}).items()},
            "currentQueue" in rows[0],
        )
    pool = ["admissions", "isHoldingTicket", "totalTimeQueuedMicros"]
    assert answers["mongod"] == (
        ["execution", "ingress", "ingressSessionEstablishment"],
        {"ingress": pool, "execution": pool},
        True,
    )
    assert answers["rust"] == answers["mongod"]


def _transaction_lines(client: Any, is_mongod: bool) -> dict:
    """The `queues` of the `Slow query` lines of a transaction committed and
    of one aborted, each of one insert."""
    db = client[fresh("txn")]
    db.create_collection("c")
    last = client.admin.command("getLog", "global")["log"][-1]
    client.admin.command("profile", 0, slowms=-1 if is_mongod else 0)
    try:
        for verb in ("commit", "abort"):
            with client.start_session() as s:
                s.start_transaction()
                db.c.insert_one({"v": verb}, session=s)
                getattr(s, f"{verb}_transaction")()
    finally:
        client.admin.command("profile", 0, slowms=100)
    log = client.admin.command("getLog", "global")["log"]
    log = log[log.index(last) + 1 :]
    client.drop_database(db.name)
    lines = {}
    for raw in log:
        entry = json.loads(raw)
        command = next(iter(entry.get("attr", {}).get("command", {})), "")
        if entry.get("msg") == "Slow query" and command.endswith("Transaction"):
            lines[command] = entry["attr"].get("queues")
    return lines


@pytest.mark.backlog_fixed("RM-355")
def test_ending_a_transaction_takes_mongods_execution_tickets(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's `abortTransaction` line counts three execution
    admissions, as its `commitTransaction` line does: the abort waits for
    its write concern under the journal wait's global IS, as the commit
    does. This server's abort waited for none and counted two (measured
    2026-11-12; fixed 2026-11-16)."""
    got = {
        "rust": _transaction_lines(rust_mongo, False),
        "mongod": _transaction_lines(mongod_rs, True),
    }
    assert got["mongod"]["abortTransaction"]["execution"] == {"admissions": 3}
    assert got["rust"] == got["mongod"]


@pytest.mark.backlog_fixed("RM-550")
def test_the_connection_rate_limiter_has_its_bypass_list(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 exempts the clients in
    `ingressConnectionEstablishmentRateLimiterBypass`, a CIDR range list
    (`{ranges: []}` by default), from its connection establishment rate
    limiter, and counts them as `exemptedAdmissions`. This server did not
    register the parameter (measured 2026-11-12)."""
    answers = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        try:
            reply = client.admin.command(
                "getParameter", 1, ingressConnectionEstablishmentRateLimiterBypass=1
            )
            answers[server] = reply["ingressConnectionEstablishmentRateLimiterBypass"]
        except pymongo.errors.OperationFailure as e:
            answers[server] = e.code
    assert answers["mongod"] == {"ranges": []}
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-550")
def test_the_bypass_list_reads_back_and_exempts_its_clients(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 stores each range in canonical form (a string that is
    no CIDR as given), refuses a malformed list with the IDL parser's codes,
    and counts a client in the list as exempted in both
    `queues.ingressSessionEstablishment` and `connections` (2026-11-15)."""
    name = "ingressConnectionEstablishmentRateLimiterBypass"
    out = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        admin = client.admin
        host, port = client.address
        got: list[Any] = []
        for value in (
            {"ranges": ["127.0.0.1", "0:0::1", "10.1.2.3/8", "bogus"]},
            {"ranges": "a"},
            {"ranges": [1]},
            {"x": 1},
            {},
            "x",
        ):
            try:
                admin.command("setParameter", 1, **{name: value})
                got.append(admin.command("getParameter", 1, **{name: 1})[name])
            except pymongo.errors.OperationFailure as e:
                got.append(e.code)

        def counts(admin: Any = admin) -> tuple[int, int]:
            s = admin.command("serverStatus")
            return (
                s["queues"]["ingressSessionEstablishment"]["exemptedAdmissions"],
                s["connections"]["establishmentRateLimit"]["exempted"],
            )

        before = counts()
        admin.command("setParameter", 1, ingressConnectionEstablishmentRateLimiterEnabled=True)
        try:
            extra = pymongo.MongoClient(host, port, directConnection=True)
            extra.admin.command("ping")
            extra.close()
            # pymongo's RTT monitor opens a third connection in the
            # background, and mongod bumps the two counters at different
            # moments of a handshake (mid-flight reads differ by one,
            # measured 2026-11-23), so read them once they have settled.
            after = counts()
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                time.sleep(0.2)
                again = counts()
                settled = again == after and again[0] - before[0] == again[1] - before[1]
                after = again
                if settled:
                    break
        finally:
            admin.command("setParameter", 1, ingressConnectionEstablishmentRateLimiterEnabled=False)
            admin.command("setParameter", 1, **{name: {"ranges": []}})
        got.append(after[0] - before[0] == after[1] - before[1] and after[0] > before[0])
        out[server] = got
    assert out["mongod"][0] == {"ranges": ["127.0.0.1/32", "::1/128", "10.1.2.3/8", "bogus"]}
    assert out["mongod"][1:6] == [14, 14, 40415, 40414, 10065]
    assert out["rust"] == out["mongod"]


# ------------------------------------------------------------- RM-356 --


@pytest.mark.backlog_fixed("RM-356")
def test_explain_counts_the_end_of_a_count_scan(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's COUNT_SCAN counts the call that finds its end as a
    key examined whether or not a key lies past its bounds: over keys 0 to
    11, `{x: {$gt: 3}}` examines 9 and `{x: 99}` 1 (measured 2026-10-27).
    This server's `explain` gave 8 and 0."""
    out = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client["rm356"]
        db.drop_collection("c")
        seed(db)
        out[server] = [
            db.command("explain", {"count": "c", "query": q}, verbosity="executionStats")[
                "executionStats"
            ]["totalKeysExamined"]
            for q in ({"x": {"$gt": 3}}, {"x": {"$gte": 3}}, {"x": {"$lt": 4}}, {"x": 99})
        ]
    assert out["mongod"] == [9, 10, 5, 1]
    assert out["rust"] == out["mongod"]


# ------------------------------------------------------------- RM-357 --


def _plain(d: Any) -> Any:
    """`d` through a client of the same server that sends no retryable
    writes: no `txnNumber`, so no session is checked out and no session row
    is kept."""
    client = pymongo.MongoClient(*d.client.address, directConnection=True, retryWrites=False)
    _PLAIN.append(client)
    return client[d.name]


_PLAIN: list = []


def _w1(d: Any) -> Any:
    return d.get_collection("c", write_concern=WriteConcern(w=1))


def _write_locks(rust_mongo: Any, mongod_rs: Any, op: Any) -> dict:
    """Each server's `locks` and `flowControl` on each line `op` wrote."""
    try:
        got = _both(rust_mongo, mongod_rs, op)
    finally:
        while _PLAIN:
            _PLAIN.pop().close()
    return {
        server: [
            (next(iter(a.get("command", {})), ""), a.get("locks"), a.get("flowControl"))
            for _, a in lines
            # `$out` lists the collections on mongod: lines of their own.
            if next(iter(a.get("command", {})), "") != "listCollections"
        ]
        for server, (lines, _) in got.items()
    }


#: Writes whose lines carry mongod's locks and flow control tickets: a
#: retryable write's session checkout and session row, the journal wait of
#: `j: true` and `w: "majority"`, a ticket per write round taken apart
#: (measured 8.2.11, 2026-11-07).
_MATCHING_WRITES = {
    "insert": lambda d: d.c.insert_one({"_id": 100}),
    "insert with w 1": lambda d: _w1(d).insert_one({"_id": 100}),
    "insert with j": lambda d: d.get_collection(
        "c", write_concern=WriteConcern(w=1, j=True)
    ).insert_one({"_id": 100}),
    "insert of three": lambda d: d.c.insert_many([{"_id": 100}, {"_id": 101}, {"_id": 102}]),
    "insert creating its collection": lambda d: d.n.insert_one({"_id": 1}),
    "insert not retryable": lambda d: _plain(d).c.insert_one({"_id": 100}),
    "insert not retryable with w 1": lambda d: _w1(_plain(d)).insert_one({"_id": 100}),
    "findAndModify not retryable": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": 1}, {"$set": {"q": 1}}
    ),
    "drop": lambda d: d.command("drop", "c", writeConcern={"w": 1}),
    "create": lambda d: d.command("create", "n", writeConcern={"w": 1}),
    # A write that logged nothing reads the latest optime for the client's
    # last op under the global IS: twice for an insert, update or delete
    # (the write path and the command), once for another command.
    "insert of a duplicate key": lambda d: _w1(d).insert_one({"_id": 1}),
    "create of a collection there": lambda d: d.command("create", "c", writeConcern={"w": 1}),
    "drop of one not there": lambda d: d.command("drop", "k9", writeConcern={"w": 1}),
    "dropIndexes of one not there": lambda d: d.command(
        "dropIndexes", "c", index="nope_1", writeConcern={"w": 1}
    ),
    # A global IS alone, then the collection in X twice in one write round
    # (measured 2026-11-16).
    "collMod": lambda d: d.command("collMod", "c", writeConcern={"w": 1}),
    "collMod of one not there": lambda d: _collmod_missing(d),
    # A batch of several documents that fails is inserted again a document
    # at a time, in rounds that end at each failure; an unordered batch
    # opens a new round for the documents after one, and a retryable
    # write's documents each write the session's row (measured 2026-11-27).
    "insert of three, one a duplicate": lambda d: _insert_with_a_duplicate(_plain(d)),
    "ordered insert of three, one a duplicate": lambda d: _insert_with_a_duplicate(
        _plain(d), ordered=True
    ),
    "insert of four, two duplicates": lambda d: _insert_with_a_duplicate(
        _plain(d), docs=[{"_id": 200}, {"_id": 1}, {"_id": 201}, {"_id": 2}]
    ),
    "retryable insert, a duplicate last": lambda d: _insert_with_a_duplicate(
        d, ordered=True, docs=[{"_id": 200}, {"_id": 201}, {"_id": 1}]
    ),
    # More documents than a tenth of `internalInsertMaxBatchSize` (500)
    # take one read round for the collection's index count, which tunes the
    # batch size, outside a transaction (`getTunedMaxBatchSize`, measured
    # 2026-11-28).
    "insert of fifty": lambda d: _plain(d).c.insert_many([{"_id": 300 + n} for n in range(50)]),
    "insert of fifty-one": lambda d: _plain(d).c.insert_many([{"_id": 300 + n} for n in range(51)]),
    "retryable insert of two hundred": lambda d: d.c.insert_many(
        [{"_id": 300 + n} for n in range(200)]
    ),
    "unordered insert of sixty-four, one a duplicate": lambda d: _insert_with_a_duplicate(
        _plain(d), docs=[{"_id": 1 if n == 30 else 300 + n} for n in range(64)]
    ),
    "insert of fifty-one in a transaction": lambda d: _insert_many_in_transaction(d, 51),
}


def _collmod_missing(d: Any) -> None:
    with pytest.raises(pymongo.errors.OperationFailure):
        d.command("collMod", "k9", writeConcern={"w": 1})


def _insert_many_in_transaction(d: Any, n: int) -> None:
    with d.client.start_session() as s, s.start_transaction():
        d.c.insert_many([{"_id": 300 + i} for i in range(n)], session=s)


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_MATCHING_WRITES))
def test_a_write_reports_mongods_locks_and_flow_control(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11's line for a retryable insert under the default
    `w: "majority"` takes the replication state transition lock four times
    and the global lock in IX twice (`{ReplicationStateTransition: {w: 4},
    Global: {r: 1, w: 2}, ...}`) and counts `flowControl: {acquireCount:
    1}`: the session's checkout, its row in `config.transactions` written
    under the insert's locks, and the wait for the journal (measured
    2026-10-27 and 2026-11-07). This server took one round of each and had
    no flow control. A command other than `insert`, `update` and `delete`
    that took the global lock in IX and logged nothing (a `create` of a
    collection there, a `drop` or `dropIndexes` of one not there) reads the
    latest optime for the client's last op under the global IS, with the
    transition lock (`setLastOpToSystemLastOpTime`, measured 2026-11-12);
    this server did not. A `collMod` takes the global IS alone, then the
    collection in X twice under one write round (measured 2026-11-16); this
    server took the plain chain once; a `collMod` of a collection not
    there takes the same rounds, then reads the latest optime (measured
    2026-11-28). An insert of several documents one of
    which fails takes a round for each run of the documents inserted again
    one at a time (measured 2026-11-27); this server took one round. An
    insert of more than 50 documents takes one read round more, for the
    index count that tunes its batch size (measured 2026-11-28); this
    server took none."""
    answers = _write_locks(rust_mongo, mongod_rs, _MATCHING_WRITES[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


def _insert_with_a_duplicate(d: Any, ordered: bool = False, docs: list | None = None) -> None:
    # The duplicate's failure is the point: the lines are what is compared.
    docs = docs or [{"_id": 200}, {"_id": 1}, {"_id": 201}]
    with contextlib.suppress(pymongo.errors.BulkWriteError):
        d.c.insert_many(docs, ordered=ordered)


_LOOKUP = {"from": "c", "localField": "_id", "foreignField": "_id", "as": "j"}

#: Collectionless aggregates whose `$lookup` or `$unionWith` reads `c`.
_UNLOCKED_READS = {
    "$documents and $lookup": [{"$documents": [{"_id": 1}]}, {"$lookup": _LOOKUP}],
    "$lookup of three documents": [
        {"$documents": [{"_id": 1}, {"_id": 2}, {"_id": 3}]},
        {"$lookup": _LOOKUP},
    ],
    "two $lookup": [
        {"$documents": [{"_id": 1}]},
        {"$lookup": _LOOKUP},
        {"$lookup": {**_LOOKUP, "as": "k"}},
    ],
    "$lookup of no documents": [{"$documents": []}, {"$lookup": _LOOKUP}],
    "$lookup of a missing collection": [
        {"$documents": [{"_id": 1}]},
        {"$lookup": {**_LOOKUP, "from": "nope"}},
    ],
    "$lookup in a $facet": [
        {"$documents": [{"_id": 1}]},
        {"$facet": {"x": [{"$lookup": _LOOKUP}]}},
    ],
    "uncorrelated pipeline $lookup": [
        {"$documents": [{"_id": 1}, {"_id": 2}]},
        {"$lookup": {"from": "c", "pipeline": [], "as": "j"}},
    ],
    "correlated pipeline $lookup": [
        {"$documents": [{"_id": 1}, {"_id": 2}, {"_id": 3}]},
        {
            "$lookup": {
                "from": "c",
                "let": {"i": "$_id"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$_id", "$$i"]}}}],
                "as": "j",
            }
        },
    ],
    "pipeline $lookup correlated after its first stage": [
        {"$documents": [{"_id": 1}, {"_id": 2}, {"_id": 3}]},
        {
            "$lookup": {
                "from": "c",
                "let": {"i": "$_id"},
                "pipeline": [{"$sort": {"_id": 1}}, {"$addFields": {"z": "$$i"}}],
                "as": "j",
            }
        },
    ],
    "$unionWith": [{"$documents": [{"_id": 1}]}, {"$unionWith": "c"}],
    "$unionWith with a pipeline": [
        {"$documents": [{"_id": 1}, {"_id": 2}]},
        {"$unionWith": {"coll": "c", "pipeline": [{"$match": {}}]}},
    ],
    "two $unionWith": [
        {"$documents": [{"_id": 1}]},
        {"$unionWith": "c"},
        {"$unionWith": "c"},
    ],
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_UNLOCKED_READS))
def test_a_collectionless_aggregate_reads_under_no_lock(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str
) -> None:
    """mongod 8.2.11's line for a collectionless `aggregate` whose
    `$lookup` or `$unionWith` reads a collection takes the global IS once
    and then twice for each read of it, which its sub-pipeline cache makes
    once unless the `$lookup`'s first stage is correlated (`Global: {r: 7}`
    for an equality `$lookup` of three documents; measured 2026-11-18).
    This server took the global IS once. Time-based yields are off: each
    yield releases and takes the lock again, which load decides (RM-768)."""
    answers = _write_locks(
        rust_mongo,
        mongod_rs_no_yield,
        lambda d: list(_plain(d).aggregate(_UNLOCKED_READS[name])),
    )
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


def _entry_locks(rust_mongo: Any, mongod: Any, op: Any) -> dict:
    """Each server's `(op, command, locks)` for each profile entry `op` wrote."""
    try:
        got = _both(rust_mongo, mongod, op)
    finally:
        while _PLAIN:
            _PLAIN.pop().close()
    return {
        server: [
            (e.get("op"), next(iter(e.get("command", {})), ""), e.get("locks")) for e in entries
        ]
        for server, (_, entries) in got.items()
    }


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_UNLOCKED_READS))
def test_a_collectionless_aggregates_entry_counts_mongods_locks(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str
) -> None:
    """A collectionless `aggregate` whose `$lookup` or `$unionWith` reads a
    collection: its profile entry counts mongod 8.2.11's global IS, one more
    than its line (measured 2026-11-28)."""
    answers = _entry_locks(
        rust_mongo,
        mongod_rs_no_yield,
        lambda d: list(_plain(d).aggregate(_UNLOCKED_READS[name])),
    )
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


def _in_transaction(*statements: Any) -> Any:
    def run(d: Any) -> None:
        with d.client.start_session() as s, s.start_transaction():
            for statement in statements:
                statement(d, s)

    return run


def _txn_insert(d: Any, s: Any) -> None:
    d.c.insert_one({"_id": 500}, session=s)


def _txn_update(d: Any, s: Any) -> None:
    d.c.update_one({"_id": 1}, {"$set": {"q": 1}}, session=s)


def _txn_find(d: Any, s: Any) -> None:
    list(d.c.find({"_id": 1}, session=s))


def _txn_delete(d: Any, s: Any) -> None:
    d.c.delete_one({"_id": 2}, session=s)


def _txn_find_other(d: Any, s: Any) -> None:
    list(d.k.find({}, session=s))


def _txn_insert_other(d: Any, s: Any) -> None:
    d.k.insert_one({"_id": 1}, session=s)


#: Transactions whose statements' profile entries are compared.
_TRANSACTIONS = {
    "insert, update, find, delete": _in_transaction(
        _txn_insert, _txn_update, _txn_find, _txn_delete
    ),
    "update then find": _in_transaction(_txn_update, _txn_find),
    "find then update": _in_transaction(_txn_find, _txn_update),
    "two finds": _in_transaction(_txn_find, _txn_find),
    "find, then a find of another collection": _in_transaction(_txn_find, _txn_find_other),
    "insert, then an insert into another collection": _in_transaction(
        _txn_insert, _txn_insert_other
    ),
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_TRANSACTIONS))
def test_a_transaction_statements_entry_counts_what_it_took(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str
) -> None:
    """mongod 8.2.11 takes a transaction's locks in IX, reads too, and
    profiles each statement by the locks its transaction took for it: the
    first command's entry the barrier, transition, global, database and
    collection locks, an update or delete statement only the database and
    collection locks, and a later statement only a collection it had not
    held, with no global IS for its storage statistics and no lock for the
    profile write (measured 2026-11-28). This server took IS for a read and
    printed the transaction's running totals."""
    answers = _entry_locks(rust_mongo, mongod_rs_no_yield, _TRANSACTIONS[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


#: `$out`, to a new target and replacing one.
_OUTS = {
    "$out": lambda d: list(_w1(_plain(d)).aggregate([{"$match": {}}, {"$out": "o"}])),
    "$out replacing its target": lambda d: [
        list(_w1(_plain(d)).aggregate([{"$match": {}}, {"$out": "o"}])) for _ in range(2)
    ],
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_OUTS))
def test_out_reports_a_replica_sets_locks(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str
) -> None:
    """mongod 8.2.11's primary checks an `$out` under four global IS, each
    with the transition lock, and takes the transition lock alone once more
    for each X round after the first: `{ReplicationStateTransition: {w:
    10}, Global: {r: 5, w: 4}}`, 12 and `{r: 5, w: 5}` replacing its target
    (measured 2026-11-18, time-based yields off, which the Linux build does
    not make here). This server took a standalone's rounds, six global IS
    without the transition lock."""
    answers = _write_locks(rust_mongo, mongod_rs_no_yield, _OUTS[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


#: Retryable updates and deletes: each statement keeps its session's row.
_RETRYABLE_STATEMENTS = {
    "update": lambda d: _w1(d).update_one({"_id": 1}, {"$set": {"q": 1}}),
    "delete": lambda d: _w1(d).delete_one({"_id": 1}),
    "update of two statements": lambda d: _w1(d).bulk_write(
        [
            pymongo.UpdateOne({"_id": 1}, {"$set": {"q": 1}}),
            pymongo.UpdateOne({"_id": 2}, {"$set": {"q": 1}}),
        ]
    ),
    "update matching nothing": lambda d: _w1(d).update_one({"_id": 999}, {"$set": {"q": 1}}),
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_RETRYABLE_STATEMENTS))
def test_a_retryable_statement_keeps_its_session_row_under_its_locks(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11 keeps a retryable update or delete statement's session
    row as the statement ends, under the statement's own locks: its line
    counts one more transition, global, database and collection IX for it
    (measured 2026-11-07). This server wrote the row once, after the last
    statement, outside every statement's line."""
    answers = _write_locks(rust_mongo, mongod_rs, _RETRYABLE_STATEMENTS[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


#: Writes whose statements are profiled: each statement's entry is written
#: on its command's locker, after the statement's line.
_PROFILED_STATEMENTS = {
    # A delete that writes nothing reads the latest optime twice (the write
    # path and the command).
    "delete matching nothing": lambda d: _w1(d).delete_one({"_id": 999}),
    "update of two statements": lambda d: _plain(d).command(
        "update",
        "c",
        updates=[
            {"q": {"_id": 1}, "u": {"$set": {"k": 1}}},
            {"q": {"_id": 2}, "u": {"$set": {"k": 1}}},
        ],
        writeConcern={"w": 1},
    ),
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_PROFILED_STATEMENTS))
def test_a_profiled_statement_counts_its_entry_in_its_commands_locks(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11 writes an update or delete statement's profile entry on
    its command's locker after the statement's line: the command's line and
    each later statement's count one `Metadata: {W: 1}` and one more global,
    database and collection IX for it (measured 2026-11-07). This server
    counted no lock for the entry."""
    answers = _write_locks(rust_mongo, mongod_rs, _PROFILED_STATEMENTS[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


#: findAndModify removes without a `txnNumber`, found and not.
_PLAIN_REMOVES = {
    "a document": lambda d: _w1(_plain(d)).find_one_and_delete({"_id": 1}),
    "nothing": lambda d: _w1(_plain(d)).find_one_and_delete({"_id": 999}),
}


#: Retryable findAndModifys that write an image.
_IMAGE_WRITES = {
    "update": lambda d: _w1(d).find_one_and_update({"_id": 1}, {"$set": {"q": 1}}),
    "remove": lambda d: _w1(d).find_one_and_delete({"_id": 1}),
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_IMAGE_WRITES))
def test_a_retryable_find_and_modify_writes_its_image_under_its_locks(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11 writes a retryable `findAndModify`'s image in
    `config.image_collection` under the command's locks, one more transition,
    global and collection IX and no database IX, and a retryable remove takes
    a single write round (measured 2026-11-17). This server took no lock for
    the image, and nested a second round in a remove's."""
    answers = _write_locks(rust_mongo, mongod_rs, _IMAGE_WRITES[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_PLAIN_REMOVES))
def test_a_find_and_modify_that_removes_takes_one_round(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11 takes a single write round for a `findAndModify` that
    removes (measured 2026-11-17), one IX each on the transition, global,
    database and collection locks, plus the latest-optime read when it
    removed nothing. This server nested a second round inside a first, as
    for one that updates."""
    answers = _write_locks(rust_mongo, mongod_rs, _PLAIN_REMOVES[name])
    assert answers["mongod"]
    assert answers["rust"] == answers["mongod"]


def _in_transaction(d: Any) -> None:
    with d.client.start_session() as s, s.start_transaction():
        d.c.insert_one({"_id": 200}, session=s)


@pytest.mark.backlog_fixed("RM-357")
def test_a_transaction_statement_line_prints_no_locks(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 prints `locks: {}` on the line of a statement of a
    multi-document transaction, which runs on the transaction's stashed
    locker (measured 2026-11-07). This server printed the statement's
    global, database and collection IX."""
    answers = _write_locks(rust_mongo, mongod_rs, _in_transaction)
    assert answers["mongod"] == [("insert", {}, None)]
    assert answers["rust"] == answers["mongod"]


#: Aggregates on no collection whose pipelines read none.
_COLLECTIONLESS = {
    "$documents": [{"$documents": [{"a": 1}]}],
    "$documents, $match and $facet": [
        {"$documents": [{"a": 1}, {"a": 2}]},
        {"$match": {"a": 1}},
        {"$facet": {"x": [{"$project": {"a": 1}}]}},
    ],
    "$listLocalSessions": [{"$listLocalSessions": {}}],
}


#: Collectionless aggregates that read a collection: a `$lookup` of n
#: documents and a `$unionWith`.
_COLLECTIONLESS_READS = {
    "$lookup of no documents": [
        {"$documents": []},
        {"$lookup": {"from": "c", "localField": "a", "foreignField": "_id", "as": "j"}},
    ],
    "$lookup of one document": [
        {"$documents": [{"a": 1}]},
        {"$lookup": {"from": "c", "localField": "a", "foreignField": "_id", "as": "j"}},
    ],
    "$lookup of three documents": [
        {"$documents": [{"a": 1}, {"a": 2}, {"a": 3}]},
        {"$lookup": {"from": "c", "localField": "a", "foreignField": "_id", "as": "j"}},
    ],
    "$lookup with a pipeline": [
        {"$documents": [{"a": 1}, {"a": 2}]},
        {"$lookup": {"from": "c", "pipeline": [{"$match": {"x": 3}}], "as": "j"}},
    ],
    "$unionWith": [{"$documents": [{"a": 1}]}, {"$unionWith": "c"}],
}


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_COLLECTIONLESS_READS))
def test_a_collectionless_aggregate_takes_an_execution_ticket_for_each_read(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11's `aggregate: 1` holds no lock once its pipeline is
    built, so the global IS it takes for the collection of a `$lookup` or
    `$unionWith` (one to set it up, two for each read) each take an
    execution ticket of their own: the line's admissions are one more than
    its global grants (measured 2026-12-10: 2, 4, 8 for the `$lookup`s of
    0, 1 and 3 documents). This server held the command's own ticket and
    rode it, counting 2."""
    got = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        with no_timed_yields(client):
            got[server] = logged(
                client,
                is_mongod,
                seed,
                lambda d: list(d.aggregate(_COLLECTIONLESS_READS[name])),
            )
    out = {
        server: [
            (a.get("locks"), a.get("queues", {}).get("execution"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "aggregate"
        ]
        for server, (lines, _) in got.items()
    }
    assert out["mongod"]
    assert out["rust"] == out["mongod"]


@pytest.mark.backlog_fixed("RM-357")
@pytest.mark.parametrize("name", list(_COLLECTIONLESS))
def test_a_collectionless_aggregate_takes_no_lock(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11 takes no lock for an `aggregate: 1` whose pipeline
    reads no collection (`runAggregate` on `<db>.$cmd.aggregate`): its line
    and entry print `locks: {}`, the line no execution admission and no
    `storage`, as the global lock was never taken, and the line names
    `<db>.$cmd.aggregate` (measured 2026-11-09). This server took the
    global IS, and an execution ticket with it, and named `<db>.$cmd`."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.aggregate(_COLLECTIONLESS[name])))
    out = {
        server: (
            [
                (
                    a.get("ns", "").split(".", 1)[-1],
                    a.get("locks"),
                    a.get("queues", {}).get("execution"),
                    "storage" in a,
                )
                for _, a in lines
            ],
            [(e.get("locks"), e.get("flowControl"), "storage" in e) for e in entries],
        )
        for server, (lines, entries) in got.items()
    }
    assert out["mongod"] == ([("$cmd.aggregate", {}, {}, False)], [({}, {}, False)])
    assert out["rust"] == out["mongod"]


# ------------------------------------------------------------- RM-358 --


@pytest.mark.backlog_fixed("RM-358")
def test_a_read_names_its_query_shape(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line and profile entry for a `find`, a `distinct` and
    an `aggregate` carry `queryShapeHash`, the SHA-256 of the query's
    representative shape (measured 2026-10-27), which covers the namespace:
    both servers run it in a database of the same name. This server
    computed no query shape."""
    reads = {
        "find": lambda d: list(d.c.find({"x": {"$gt": 1}})),
        "distinct": lambda d: d.c.distinct("y", {"x": {"$lt": 7}}),
        "aggregate": lambda d: list(d.c.aggregate([{"$match": {"x": {"$gte": 4}}}])),
    }
    answers = {}
    for command, op in reads.items():
        got = _both(rust_mongo, mongod_rs, op, name=fresh("qshape"))
        answers[command] = {
            s: (
                _line(lines, command).get("queryShapeHash"),
                [e.get("queryShapeHash") for e in entries],
            )
            for s, (lines, entries) in got.items()
        }
    for command, both in answers.items():
        assert both["mongod"][0], command
        assert both["mongod"][1] == [both["mongod"][0]], command
    ours = {c: b["rust"] for c, b in answers.items()}
    assert ours == {c: b["mongod"] for c, b in answers.items()}


_UNSHAPED = {
    "a $jsonSchema predicate": {
        "find": "c",
        "filter": {"$jsonSchema": {"required": ["x"], "properties": {"x": {"bsonType": "int"}}}},
    },
}


@pytest.mark.backlog_fixed("RM-358")
def test_a_query_of_every_kind_names_its_query_shape(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2's `explain` (as its line and profile entry) carries a
    `queryShapeHash` for every `find`, `distinct` and `aggregate` it parses
    (measured 2026-11-07, and on 8.2.11 2026-11-09). This server printed
    none for `$jsonSchema`, which mongod shapes as the internal schema
    predicates its parser translates the schema into; since 2026-11-16 it
    builds the same tree (`query_shape/json_schema.rs`)."""
    name = fresh("qshape")
    answers = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client[name]
        db.c.insert_one({"x": 1, "loc": [0, 0]})
        answers[server] = {
            what: db.command("explain", cmd, verbosity="queryPlanner").get("queryShapeHash")
            for what, cmd in _UNSHAPED.items()
        }
        client.drop_database(name)
    assert all(answers["mongod"].values()), answers["mongod"]
    assert answers["rust"] == answers["mongod"]


# ------------------------------------------------------------- RM-359 --


@pytest.mark.backlog_fixed("RM-359")
def test_a_profile_entry_carries_the_execution_stats(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's profile entry for a `find` carries `execStats`, the
    plan's stages with what each did (`FETCH` over `IXSCAN`, measured
    2026-10-27). This server's entry had none."""

    def stages(stats: Any) -> list:
        out = []
        while isinstance(stats, dict):
            out.append(stats.get("stage"))
            stats = stats.get("inputStage")
        return out

    got = _both(rust_mongo, mongod_rs, lambda d: list(d.c.find({"x": {"$gt": 1}})))
    answers = {s: [stages(e.get("execStats")) for e in entries] for s, (_, entries) in got.items()}
    assert answers["mongod"] == [["FETCH", "IXSCAN"]]
    assert answers["rust"] == answers["mongod"]


def _timeless(stats: Any) -> Any:
    """`execStats` with each stage's time as its type: a coarse clock's
    milliseconds, which two servers do not share."""
    if isinstance(stats, dict):
        return {
            k: (type(v).__name__ if k == "executionTimeMillisEstimate" else _timeless(v))
            for k, v in stats.items()
        }
    if isinstance(stats, list):
        return [_timeless(v) for v in stats]
    return stats


def _two_indexes(d: Any) -> None:
    seed(d)
    d.c.create_index([("y", 1), ("x", 1)])


def _merge_only(d: Any) -> None:
    d.c.insert_many([{"_id": n, "x": n, "y": n % 3, "z": n % 2} for n in range(12)])
    d.c.create_index([("y", 1), ("x", 1)])


def _many(d: Any) -> None:
    d.c.insert_many([{"_id": n, "x": n, "y": n % 3, "z": n % 2} for n in range(45)])
    d.c.create_index("x")


#: Operations whose stages this server runs as mongod's plan runs them, each
#: with its setup: mongod 8.2.11's profile entries for each (a `getMore`'s
#: too) carry the same `execStats`, stage by stage and count by count
#: (measured 2026-11-07).
_RUNS: dict[str, tuple[Any, Any]] = {
    "find_ixscan": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}))),
    "find_collscan": (seed, lambda d: list(d.c.find({"z": 0}))),
    "find_all": (seed, lambda d: list(d.c.find({}))),
    "find_none": (seed, lambda d: list(d.c.find({"x": {"$gt": 100}}))),
    "find_id": (seed, lambda d: list(d.c.find({"_id": 3}))),
    "find_id_in": (seed, lambda d: list(d.c.find({"_id": {"$in": [1, 3, 5]}}))),
    "find_sort": (seed, lambda d: list(d.c.find({"z": 0}).sort("y", 1))),
    "find_sort_limit": (seed, lambda d: list(d.c.find({"z": 0}).sort("y", 1).limit(2))),
    "find_sort_batches": (seed, lambda d: list(d.c.find({"z": 0}).sort("y", 1).batch_size(2))),
    "find_backward": (seed, lambda d: list(d.c.find({"x": {"$gt": 6}}).sort("x", -1))),
    "find_limit": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}).limit(3))),
    "find_limit_is_batch": (
        seed,
        lambda d: list(d.c.find({"x": {"$gt": 1}}).limit(3).batch_size(3)),
    ),
    "find_limit_in_get_more": (
        seed,
        lambda d: list(d.c.find({"x": {"$gt": 1}}).limit(5).batch_size(2)),
    ),
    "find_batches": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}).batch_size(2))),
    "find_full_batch": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}).batch_size(10))),
    "find_collscan_batches": (seed, lambda d: list(d.c.find({"z": 0}).batch_size(2))),
    "find_skip": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}).skip(2))),
    "find_skip_limit": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}).skip(2).limit(3))),
    "find_skip_filtered": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}, "z": 0}).skip(1))),
    "find_covered": (seed, lambda d: list(d.c.find({"x": {"$gt": 1}}, {"x": 1, "_id": 0}))),
    "find_projected": (seed, lambda d: list(d.c.find({"x": {"$gt": 6}}, {"y": 1}))),
    "find_or": (_two_indexes, lambda d: list(d.c.find({"$or": [{"x": {"$lt": 3}}, {"y": 2}]}))),
    "find_or_batches": (
        _two_indexes,
        lambda d: list(d.c.find({"$or": [{"x": {"$lt": 3}}, {"y": 2}]}).batch_size(2)),
    ),
    "find_sort_merge": (
        _two_indexes,
        lambda d: list(d.c.find({"y": {"$in": [0, 1]}}).sort("x", 1)),
    ),
    "find_sort_merge_batches": (
        _two_indexes,
        lambda d: list(d.c.find({"y": {"$in": [0, 1]}}).sort("x", 1).batch_size(3)),
    ),
    "count": (seed, lambda d: d.command("count", "c", query={"x": {"$gt": 3}})),
    "count_skip_limit": (
        seed,
        lambda d: d.command("count", "c", query={"x": {"$gt": 1}}, skip=2, limit=3),
    ),
    "count_fetch_limit": (
        seed,
        lambda d: d.command("count", "c", query={"x": {"$gt": 1}, "z": 0}, limit=2),
    ),
    "count_collscan": (seed, lambda d: d.command("count", "c", query={"z": 1})),
    "count_records": (seed, lambda d: d.command("count", "c", skip=3, limit=4)),
    "distinct": (seed, lambda d: d.c.distinct("y", {"x": {"$lt": 7}})),
    "update_many": (seed, lambda d: d.c.update_many({"x": {"$gt": 8}}, {"$set": {"w": 1}})),
    "update_many_some_unchanged": (
        seed,
        lambda d: d.c.update_many({"x": {"$gt": 8}}, {"$set": {"z": 0}}),
    ),
    "update_many_collscan": (seed, lambda d: d.c.update_many({"z": 1}, {"$set": {"w": 1}})),
    "update_many_none": (seed, lambda d: d.c.update_many({"x": {"$gt": 80}}, {"$set": {"w": 1}})),
    "update_one": (seed, lambda d: d.c.update_one({"x": 5}, {"$set": {"w": 1}})),
    "update_one_collscan": (seed, lambda d: d.c.update_one({"z": 1, "y": 2}, {"$set": {"w": 1}})),
    "update_one_none": (seed, lambda d: d.c.update_one({"x": 80}, {"$set": {"w": 1}})),
    "upsert": (seed, lambda d: d.c.update_one({"x": 80}, {"$set": {"w": 1}}, upsert=True)),
    "update_by_id": (seed, lambda d: d.c.update_one({"_id": 3}, {"$set": {"w": 1}})),
    "update_by_id_hinted": (
        seed,
        lambda d: d.c.update_one({"_id": 3}, {"$set": {"w": 1}}, hint="_id_"),
    ),
    "delete_by_id": (seed, lambda d: d.c.delete_one({"_id": 3})),
    "delete_by_id_none": (seed, lambda d: d.c.delete_one({"_id": 300})),
    "find_and_update_by_id": (
        seed,
        lambda d: d.c.find_one_and_update({"_id": 3}, {"$set": {"w": 1}}),
    ),
    "find_and_delete_by_id": (seed, lambda d: d.c.find_one_and_delete({"_id": 3})),
    "delete_many": (seed, lambda d: d.c.delete_many({"x": {"$lt": 2}})),
    "delete_many_batches": (_many, lambda d: d.c.delete_many({"x": {"$gte": 0}})),
    "delete_many_none": (seed, lambda d: d.c.delete_many({"x": {"$gt": 50}})),
    "delete_one": (seed, lambda d: d.c.delete_one({"x": {"$gt": 5}})),
    "delete_one_collscan": (seed, lambda d: d.c.delete_one({"z": 1, "y": 2})),
    "find_and_update": (seed, lambda d: d.c.find_one_and_update({"x": 4}, {"$set": {"w": 1}})),
    "find_and_delete": (seed, lambda d: d.c.find_one_and_delete({"x": {"$gt": 5}})),
    "find_and_update_none": (
        seed,
        lambda d: d.c.find_one_and_update({"x": 50}, {"$set": {"w": 1}}),
    ),
    "find_and_upsert": (
        seed,
        lambda d: d.c.find_one_and_update({"x": 77}, {"$set": {"w": 1}}, upsert=True),
    ),
}


@pytest.fixture
def steady_mongod(mongod_rs: Any) -> Iterator[Any]:
    """The reference with its time-based plan yields off
    (`opdebug.no_timed_yields`), which would add a save and a restore to
    every stage of a run slowed by load."""
    with no_timed_yields(mongod_rs):
        yield mongod_rs


@pytest.mark.backlog_fixed("RM-359")
@pytest.mark.parametrize("name", list(_RUNS))
def test_a_profile_entry_reports_each_stage_as_it_ran(
    rust_mongo: Any, steady_mongod: Any, name: str
) -> None:
    """mongod 8.2.11's profile entry for a read, each batch of its cursor,
    a `count`, a `distinct`, each update and delete statement and a
    `findAndModify` carries `execStats`: every stage's works, results, the
    works that needed more time, its saves and restores, whether it is at
    its end, and what it examined -- counted as the plan ran, not
    re-derived (a FETCH over a SORT_MERGE works once more than the merge;
    `find`'s LIMIT works once past its last result and a `getMore`'s does
    not; a write's input yields around each document it writes, a
    BATCHED_DELETE's once per ten). Measured 2026-11-07; this server's
    entries had none."""
    setup, op = _RUNS[name]
    got = _both(rust_mongo, steady_mongod, op, setup)
    answers = {
        s: [_timeless(e.get("execStats")) for e in entries] for s, (_, entries) in got.items()
    }
    assert answers["mongod"] and all(answers["mongod"]), answers["mongod"]
    assert answers["rust"] == answers["mongod"]


def _contested(d: Any) -> None:
    seed(d)
    d.c.create_index("y")


def _contested_many(d: Any) -> None:
    d.c.insert_many([{"_id": n, "a": n % 7, "b": n % 11} for n in range(600)])
    d.c.create_index("a")
    d.c.create_index("b")


#: Reads two indexes could serve, which mongod plans by trial: the winner's
#: trial results are buffered when the command runs and returned first.
_CONTESTED: dict[str, tuple[Any, Any]] = {
    "ended_in_trial": (_contested, lambda d: list(d.c.find({"x": {"$gte": 2}, "y": 1}))),
    "ended_in_trial_batches": (
        _contested,
        lambda d: list(d.c.find({"x": {"$gte": 2}, "y": 1}).batch_size(1)),
    ),
    "buffered_101": (
        _contested_many,
        lambda d: list(d.c.find({"a": {"$gte": 2}, "b": {"$gte": 3}}).batch_size(40)),
    ),
    "buffered_limit": (
        _contested_many,
        lambda d: list(d.c.find({"a": {"$gte": 2}, "b": {"$gte": 3}}).limit(7).batch_size(3)),
    ),
    "buffered_skip": (
        _contested_many,
        lambda d: list(d.c.find({"a": {"$gte": 2}, "b": {"$gte": 3}}).skip(5).batch_size(60)),
    ),
    "buffered_sorted": (
        _contested_many,
        lambda d: list(
            d.c.find({"a": {"$gte": 2}, "b": {"$gte": 3}}).sort("_id", -1).batch_size(60)
        ),
    ),
    "buffered_no_first_batch": (
        _contested_many,
        lambda d: list(d.c.find({"a": {"$gte": 2}, "b": {"$gte": 3}}).batch_size(0)),
    ),
}


@pytest.mark.backlog_fixed("RM-349")
@pytest.mark.parametrize("name", list(_CONTESTED))
def test_a_contested_read_reports_its_winner_as_it_ran(
    rust_mongo: Any, steady_mongod: Any, name: str
) -> None:
    """mongod 8.2.11's profile entries for a `find` it planned by trial
    carry the winner's stages (no MULTI_PLAN), counted from the trial on:
    the `find`'s entry counts what the winner read in its trial and its
    first batch, each `getMore`'s what it read past the buffer (measured
    2026-11-09). This server read such a plan whole, through its store's
    router, and its entries carried none."""
    setup, op = _CONTESTED[name]
    got = _both(rust_mongo, steady_mongod, op, setup)
    answers = {
        s: [
            (e.get("keysExamined"), e.get("docsExamined"), _timeless(e.get("execStats")))
            for e in entries
        ]
        for s, (_, entries) in got.items()
    }
    assert answers["mongod"] and all(a[2] for a in answers["mongod"]), answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-349")
def test_a_rooted_or_of_tried_branches_counts_its_reads(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 tries each branch of a rooted `$or` on its own and drops
    the branches' trial results: the `find` and each `getMore` count what
    the composite plan read in that batch (measured 2026-11-09). Its stages
    are RM-459's."""
    query = {"$or": [{"a": {"$gte": 2}, "b": {"$gte": 3}}, {"a": 0, "b": 0}]}
    got = _both(
        rust_mongo,
        mongod_rs,
        lambda d: list(d.c.find(query).batch_size(60)),
        _contested_many,
    )
    answers = {
        s: [(e.get("keysExamined"), e.get("docsExamined"), e.get("nreturned")) for e in entries]
        for s, (_, entries) in got.items()
    }
    assert len(answers["mongod"]) == 6, answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-458")
def test_a_read_of_the_cached_plan_reports_its_cached_plan_stage(
    rust_mongo: Any, steady_mongod: Any
) -> None:
    """mongod 8.2.11's profile entries for a `find` that runs the active
    plan of its plan cache carry a CACHED_PLAN stage over the plan's, which
    counts what it handed out (`works` and `advanced` 2 on a first batch of
    two, 4 after the next, measured 2026-11-09). This server's started at
    the plan's FETCH; they now carry the CACHED_PLAN
    (`test_a_cached_read_reports_its_cached_plan_as_it_ran`)."""
    query = {"a": {"$gte": 2}, "b": {"$gte": 3}}

    def setup(d: Any) -> None:
        _contested_many(d)
        for _ in range(2):
            list(d.c.find(query))

    got = _both(
        rust_mongo,
        steady_mongod,
        lambda d: list(d.c.find(query).batch_size(40)),
        setup,
    )
    answers = {
        s: [_timeless(e.get("execStats")) for e in entries if e.get("op") in ("query", "getmore")]
        for s, (_, entries) in got.items()
    }
    assert [e["stage"] for e in answers["mongod"]] == ["CACHED_PLAN"] * 8, answers["mongod"]
    assert answers["rust"] == answers["mongod"]


_CACHED_QUERY = {"a": {"$gte": 2}, "b": {"$gte": 3}}

#: Reads of the plan cache's plan, besides `_CONTESTED`'s: a trial that
#: ran to its end before a default first batch, a LIMIT filled after the
#: trial in the first batch and in a `getMore`, a SKIP under a LIMIT, and a
#: first batch that reads the plan to its end.
_CACHED: dict[str, tuple[Any, Any]] = {
    **_CONTESTED,
    "ended_default_batch": (
        _contested,
        lambda d: list(d.c.find({"x": {"$gte": 2}, "y": 1})),
    ),
    "limit_past_trial": (
        _contested_many,
        lambda d: list(d.c.find(_CACHED_QUERY).limit(150).batch_size(200)),
    ),
    "limit_past_trial_batches": (
        _contested_many,
        lambda d: list(d.c.find(_CACHED_QUERY).limit(150).batch_size(120)),
    ),
    "skip_under_limit": (
        _contested_many,
        lambda d: list(d.c.find(_CACHED_QUERY).skip(3).limit(20).batch_size(8)),
    ),
    "whole_first_batch": (
        _contested_many,
        lambda d: list(d.c.find(_CACHED_QUERY).batch_size(500)),
    ),
}


@pytest.mark.backlog_fixed("RM-458")
@pytest.mark.parametrize("name", list(_CACHED))
def test_a_cached_read_reports_its_cached_plan_as_it_ran(
    rust_mongo: Any, steady_mongod: Any, name: str
) -> None:
    """mongod 8.2.11 runs a contested `find` whose plan cache entry is
    active under a CACHED_PLAN stage, which hands out its trial's results
    one per work before it works the plan again and passes on each work
    after; it finds a plan already at its end (a trial that ran out, a
    LIMIT filled) without working it, so the `find`'s last work is its own
    (measured 2026-11-10). This server's entries had no CACHED_PLAN."""
    setup, op = _CACHED[name]

    def cached(d: Any) -> None:
        setup(d)
        for _ in range(2):
            op(d)

    got = _both(rust_mongo, steady_mongod, op, cached)
    answers = {
        s: [
            (e.get("keysExamined"), e.get("docsExamined"), _timeless(e.get("execStats")))
            for e in entries
        ]
        for s, (_, entries) in got.items()
    }
    assert answers["mongod"], name
    assert all(a[2]["stage"] == "CACHED_PLAN" for a in answers["mongod"]), answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-359")
def test_a_sort_of_index_keys_reports_its_works(rust_mongo: Any, steady_mongod: Any) -> None:
    """mongod 8.2.11's FETCH over a SORT of index keys (`type: "default"`)
    over an IXSCAN: the SORT works each key in, once per result out and
    once to find its end, by batch (measured 2026-11-07). Its
    `totalDataSizeSorted` is left out: this server sorts the keys without
    its sorter and counts none (RM-375)."""

    def sizeless(stats: Any) -> Any:
        if isinstance(stats, dict):
            return {k: sizeless(v) for k, v in stats.items() if k != "totalDataSizeSorted"}
        return stats

    got = _both(
        rust_mongo,
        steady_mongod,
        lambda d: list(d.c.find({"y": {"$gte": 1}}).sort("x", 1).batch_size(3)),
        _merge_only,
    )
    answers = {
        s: [sizeless(_timeless(e.get("execStats"))) for e in entries]
        for s, (_, entries) in got.items()
    }
    assert [e["inputStage"]["stage"] for e in answers["mongod"]] == ["SORT"] * 3
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-359")
def test_an_aggregate_or_an_insert_has_no_execution_stats(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 gives an `aggregate`'s and an insert's profile entry no
    `execStats` (measured 2026-11-07)."""
    ops = {
        "aggregate": lambda d: list(d.c.aggregate([{"$match": {"x": {"$gte": 4}}}])),
        "insert": lambda d: d.c.insert_one({"_id": 100}),
    }
    for name, op in ops.items():
        got = _both(rust_mongo, mongod_rs, op)
        answers = {s: ["execStats" in e for e in entries] for s, (_, entries) in got.items()}
        assert answers["mongod"] == [False], name
        assert answers["rust"] == answers["mongod"], name


# ------------------------------------------------------------- RM-360 --


@pytest.mark.backlog_fixed("RM-360")
def test_a_line_counts_its_interrupt_checks(rust_mongo: Any, steady_mongod: Any) -> None:
    """mongod 8.2.11's line for a command carries `numInterruptChecks`,
    how many times it checked whether it had been killed (5 for a `find`
    of ten documents through an index, measured 2026-10-27). This server's
    had none; it now checks where mongod does, and counts
    (`tests/mongod_live/test_interrupt_checks.py`).

    Each yield adds two checks (5, 9, 15, 27 for 0, 2, 5, 11 yields,
    measured 2026-11-10), and load decides whether a timed one comes: an RM
    gate saw mongod count 7. Both servers run with timed yields off."""
    with no_timed_yields(rust_mongo):
        got = _both(rust_mongo, steady_mongod, lambda d: list(d.c.find({"x": {"$gt": 1}})))
    answers = {s: _line(lines, "find").get("numInterruptChecks") for s, (lines, _) in got.items()}
    assert answers["mongod"] is not None
    assert answers["rust"] == answers["mongod"]


def _two_indexes(db: Any) -> None:
    seed(db)
    db.c.create_index("y")


_UNCOUNTED = {
    "find": ("find", _two_indexes, lambda d: list(d.c.find({"x": {"$gt": 1}, "y": 1}))),
    "findAndModify": (
        "findAndModify",
        seed,
        lambda d: d.c.find_one_and_update({"_id": 1}, {"$set": {"q": 1}}),
    ),
}


def _interrupt_checks_match(rust_mongo: Any, mongod_rs: Any, label: str) -> None:
    name, setup, op = _UNCOUNTED[label]
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo, False),
        ("mongod", mongod_rs, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(client, is_mongod, setup, op, keep=frozenset({name}))
        answers[server] = _line(lines, name).get("numInterruptChecks")
    assert answers["mongod"] is not None, label
    assert answers["rust"] == answers["mongod"], label


@pytest.mark.backlog_fixed("RM-1102")
def test_a_find_with_two_candidate_plans_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for a `find` with two candidate plans carries
    `numInterruptChecks` 8 (measured 2026-11-09 and 2026-11-12, time-based
    yields off): its planner checks once per index scan of every plan its
    `PlanEnumerator` builds. This server's candidates are not that
    enumeration, so it prints none."""
    _interrupt_checks_match(rust_mongo, mongod_rs, "find")


def _enumerated_setup(indexes: list, docs: int = 12) -> Any:
    def setup(d: Any) -> None:
        d.c.insert_many(
            [{"_id": n, "x": n, "y": n % 3, "z": n % 2, "w": n % 4} for n in range(docs)]
        )
        for keys in indexes:
            d.c.create_index(keys)

    return setup


_ENUMERATED = {
    "three indexes, three predicates": (
        ["x", "y", "z"],
        {"x": {"$gt": 1}, "y": 1, "z": 1},
    ),
    "a compound index beside a single": (
        [[("x", 1), ("y", 1)], "y"],
        {"x": 3, "y": 0},
    ),
    "an or beside an outside clause": (
        ["x", "y", [("x", 1), ("w", 1)], [("y", 1), ("w", 1)]],
        {"$or": [{"x": 3}, {"y": 1}], "w": {"$lt": 3}},
    ),
    "two ors in one and": (
        ["x", "y", "z", "w"],
        {"$and": [{"$or": [{"x": 1}, {"y": 2}]}, {"$or": [{"z": 0}, {"w": 1}]}]},
    ),
    "an or of three branches": (
        ["x", "y", "w", [("x", 1), ("z", 1)]],
        {"$or": [{"x": 1}, {"y": 2}, {"w": 3}], "z": 0},
    ),
    "an or of a compound branch": (
        ["x", "y", [("x", 1), ("w", 1)], [("y", 1), ("w", 1)]],
        {"$or": [{"x": 3, "y": 1}, {"y": 2}], "w": {"$lt": 3}},
    ),
    # A rooted `$or` is the subplanner's: every branch's plans, then the
    # composed plan's scans (RM-1102, measured 8.2.11, 2026-12-09).
    "a rooted or of two single branches": (["x", "y"], {"$or": [{"x": 3}, {"y": 1}]}),
    "a rooted or of three branches": (
        ["x", "y", "w"],
        {"$or": [{"x": 3}, {"y": 1}, {"w": 2}]},
    ),
    "a rooted or with a compound index on a branch": (
        ["x", "y", [("x", 1), ("w", 1)]],
        {"$or": [{"x": 3}, {"y": 1}]},
    ),
    "a rooted or of a branch with two indexed fields": (
        ["x", "y"],
        {"$or": [{"x": 3, "y": 1}, {"y": 2}]},
    ),
    "two indexes under a sort no index serves": (
        ["x", "y"],
        {"x": {"$gt": 3}, "y": 1},
        {"sort": [("z", 1)]},
    ),
    "a rooted or with an unindexed branch": (["x"], {"$or": [{"x": 3}, {"y": 1}]}),
    "a rooted or whose branches read one index": (
        ["x"],
        {"$or": [{"x": 3}, {"x": {"$gt": 7}}]},
    ),
    "a rooted or whose branches collapse to one scan": (
        ["y"],
        {"$or": [{"x": 3, "y": 2}, {"w": 1, "y": 2}]},
    ),
    "a rooted or under a sort no branch serves": (
        ["x", "y"],
        {"$or": [{"x": 3}, {"y": 1}]},
        {"sort": [("z", 1)]},
    ),
    "a rooted or under a sort every branch serves": (
        [[("x", 1), ("z", 1)], [("y", 1), ("z", 1)]],
        {"$or": [{"x": 3}, {"y": 1}]},
        {"sort": [("z", 1)]},
    ),
    "a rooted or under a sort one branch serves": (
        [[("x", 1), ("z", 1)], "y"],
        {"$or": [{"x": 3}, {"y": 1}]},
        {"sort": [("z", 1)]},
    ),
    "a rooted or of three branches under a descending sort": (
        ["x", "y", "w"],
        {"$or": [{"x": 3}, {"y": 1}, {"w": 2}]},
        {"sort": [("x", -1)]},
    ),
    "a contained or under a sort": (
        ["x", "y", [("x", 1), ("w", 1)], [("y", 1), ("w", 1)]],
        {"$or": [{"x": 3}, {"y": 1}], "w": {"$lt": 3}},
        {"sort": [("z", 1)]},
    ),
    "a contained or under a sort an index serves": (
        ["x", "y", [("x", 1), ("w", 1)], [("w", 1), ("z", 1)]],
        {"$or": [{"x": 3}, {"y": 1}], "w": {"$lt": 3}},
        {"sort": [("z", 1)]},
    ),
    "a hint on one of two indexes": (
        ["x", "y"],
        {"x": {"$gt": 1}, "y": 1},
        {"hint": "y_1"},
    ),
    "a hint on a compound index": (
        [[("x", 1), ("y", 1)], "y", "x"],
        {"x": 3, "y": 1},
        {"hint": "x_1_y_1"},
    ),
    "a hint beside a contained or": (
        ["x", "y", [("x", 1), ("w", 1)]],
        {"$or": [{"x": 3}, {"y": 1}], "w": {"$lt": 3}},
        {"hint": "x_1_w_1"},
    ),
    # `min` / `max` bound the hinted index's scan, which counts no scan.
    "min and max on a hinted index": (
        ["x", "y"],
        {"y": 1},
        {"hint": "x_1", "min": {"x": 2}, "max": {"x": 9}},
    ),
    "min and max under a sort the index serves": (
        ["x", "y"],
        {"y": 1},
        {"hint": "x_1", "min": {"x": 2}, "max": {"x": 9}, "sort": [("x", 1)]},
    ),
    "min and max beside an or": (
        ["x", "y"],
        {"$or": [{"y": 1}, {"x": 2}]},
        {"hint": "x_1", "min": {"x": 2}, "max": {"x": 9}},
    ),
    "an elemMatch on an array field": (
        ["x", "y"],
        {"x": {"$elemMatch": {"$gt": 1, "$lt": 5}}, "y": 1},
    ),
    "an or of an elemMatch": (
        ["x", "y"],
        {"$or": [{"x": {"$elemMatch": {"$gt": 1}}}, {"y": 1}]},
    ),
    "a nested or in a branch": (
        ["x", "y", "w"],
        {"$or": [{"x": 3}, {"$or": [{"y": 1}, {"w": 2}]}], "z": 0},
    ),
    "a rooted or with a nested or": (
        ["x", "y", "w"],
        {"$or": [{"x": 3}, {"$or": [{"y": 1}, {"w": 2}]}]},
    ),
    "lists of points under a sort": (
        [[("x", 1), ("y", 1)], [("y", 1), ("x", 1)]],
        {"x": {"$in": [1, 2]}, "y": {"$in": [1, 2]}},
        {"sort": [("y", 1)]},
    ),
    "a contained or under a limit": (
        ["x", "y", [("x", 1), ("w", 1)], [("y", 1), ("w", 1)]],
        {"$or": [{"x": 3}, {"y": 1}], "w": {"$lt": 3}},
        {"sort": [("z", 1)], "limit": 2},
    ),
}


_SERVED_CHECKS = {
    "two indexes beside two predicates": (
        ["x", "y"],
        {"x": {"$gt": 1}, "y": 1},
    ),
    "a contained or": (
        ["x", "y", [("x", 1), ("w", 1)], [("y", 1), ("w", 1)]],
        {"$or": [{"x": 3}, {"y": 1}], "w": {"$lt": 3}},
    ),
    "a rooted or": (["x", "y"], {"$or": [{"x": 3}, {"y": 1}]}),
}


@pytest.mark.backlog_fixed("RM-1102")
@pytest.mark.parametrize("name", list(_SERVED_CHECKS))
def test_a_plan_the_cache_serves_counts_its_checks_as_mongods_does(
    name: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 enumerates and tries the candidate plans of a query
    shape twice (the first run puts an inactive entry in the plan cache, the
    second activates it); a third run finds the entry and plans no more. The
    line of each run counts what that run did."""
    indexes, query = _SERVED_CHECKS[name]
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                _enumerated_setup(indexes, docs=200),
                lambda d: [list(d.c.find(query)) for _ in range(4)],
                keep=frozenset({"find"}),
            )
        answers[server] = [
            attr.get("numInterruptChecks") for _, attr in lines if "find" in attr.get("command", {})
        ]
    assert len(answers["mongod"]) == 4, name
    assert answers["rust"] == answers["mongod"], name


@pytest.mark.backlog_fixed("RM-1102")
@pytest.mark.parametrize("name", list(_ENUMERATED))
def test_the_checks_of_every_enumerated_plan_are_counted(
    name: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 makes one planning check per index scan of every plan
    its `PlanEnumerator` offers, the intersections its access planner then
    cannot build included (RM-1102): the memo port counts them the same."""
    indexes, query, *rest = _ENUMERATED[name]
    kwargs = rest[0] if rest else {}
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                _enumerated_setup(indexes),
                lambda d: list(d.c.find(query, **kwargs)),
                keep=frozenset({"find"}),
            )
        answers[server] = _line(lines, "find").get("numInterruptChecks")
    assert answers["mongod"] is not None, name
    assert answers["rust"] == answers["mongod"], name


@pytest.mark.backlog_fixed("RM-1102")
def test_a_sorted_or_counts_its_interrupt_checks(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 counts the checks of a sorted `$or` as of an unsorted
    one plus its sort's (the subplanner's branches, sorted); this server's
    line prints none for it yet."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                _enumerated_setup(["x", "y", [("x", 1), ("w", 1)]]),
                lambda d: list(d.c.find({"$or": [{"x": 3}, {"y": 1}]}).sort("z", 1)),
                keep=frozenset({"find"}),
            )
        answers[server] = _line(lines, "find").get("numInterruptChecks")
    assert answers["mongod"] is not None
    assert answers["rust"] == answers["mongod"]


def _parked_flusher_op(
    client: Any,
    op: Any,
    d: Any,
    settle: float = 0.5,
    command: str = "findAndModify",
    match: dict | None = None,
) -> Any:
    """Run `op(d)` with the journal flusher held until the operation is
    PARKED in its majority wait, and not for a time: a hold released on a
    timer let `mongod` finish the wait before it was entered (25 checks, not
    26, in 3 of 100 runs of a 0.6 s hold, none of 100 of a 1.5 s hold or of
    one released on the count; CI run of 2026-12-10), and a flusher left
    running races the write's own wait the same way. The operation is parked
    once its `numInterruptChecks`, which `currentOp` lists, has stood still
    for `settle` seconds. `command` names the operation in `currentOp`;
    `match` replaces the `$match` that finds it (a commit has no namespace
    of the collection)."""
    set_reply = client.admin.command("configureFailPoint", _FLUSHER, mode="alwaysOn")
    failed: list[BaseException] = []

    def run() -> None:
        try:
            op(d)
        except BaseException as e:  # re-raised on the caller's thread below
            failed.append(e)

    worker = threading.Thread(target=run, daemon=True)
    try:
        if "count" in set_reply:  # mongod reports how often it was entered
            client.admin.command(
                {
                    "waitForFailPoint": _FLUSHER,
                    "timesEntered": set_reply["count"] + 1,
                    "maxTimeMS": 10_000,
                }
            )
        worker.start()
        began = time.monotonic()
        last: Any = None
        since = began
        while worker.is_alive() and time.monotonic() - began < 30:
            ours = client.admin.aggregate(
                [
                    {"$currentOp": {"allUsers": True}},
                    {"$match": match or {"ns": f"{d.name}.c", f"command.{command}": "c"}},
                ]
            )
            now = time.monotonic()
            checks = next((o.get("numInterruptChecks") for o in ours), None)
            if checks is None or checks != last:
                last, since = checks, now
            elif now - since >= settle:
                break
            time.sleep(0.02)
    finally:
        client.admin.command("configureFailPoint", _FLUSHER, mode="off")
    worker.join()
    if failed:
        raise failed[0]


def _both_parked(measure: Any, rust: Any, mongod: Any) -> dict:
    """`measure(client, is_mongod)` of a write parked by `_parked_flusher_op`
    on both servers. Before the flusher's wait the write waits for the
    oplog's holes, and nothing can hold mongod's thread that makes an entry
    visible: when it is visible already, the wake's check is not made (an
    insert at `{w: 1, fsync: true}`, whose only wait this is, counts 9 and
    not 10; mongod 8.2.11, 2026-12-29). This server always counts the wait
    made. So mongod is measured again, up to five times in all, until it
    made it too: 26 for an insert's 27 in a run of 2026-12-27."""
    answers = {"rust": measure(rust, False)}
    for _ in range(5):
        answers["mongod"] = measure(mongod, True)
        if answers["mongod"] == answers["rust"]:
            break
    return answers


@pytest.mark.backlog_fixed("RM-1103")
def test_a_find_and_modify_counts_its_interrupt_checks(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """mongod 8.2.11's line for a retryable `findAndModify` carries
    `numInterruptChecks` 26 (measured 2026-11-09, time-based yields off).
    This server printed none until its rounds and plan were mongod's. The
    journal flusher is held until the write is parked in its majority wait
    (`_parked_flusher_op`): a flusher that finishes first spares the wait one
    check (25), on `mongod` and on this server alike."""

    def measure(client: Any, is_mongod: bool) -> Any:
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                seed,
                lambda d, client=client: _parked_flusher_op(
                    client, lambda d: d.c.find_one_and_update({"_id": 1}, {"$set": {"q": 1}}), d
                ),
                keep=frozenset({"findAndModify"}),
            )
        return _line(lines, "findAndModify").get("numInterruptChecks")

    answers = _both_parked(measure, rust_mongo_test_commands, mongod_rs_test_commands)
    assert answers["mongod"] == 26
    assert answers["rust"] == answers["mongod"]


def _no_collection(d: Any) -> Any:
    return _plain(d).get_collection("fresh").with_options(write_concern=WriteConcern(w=1))


#: `findAndModify` shapes whose line counts what mongod's does (measured
#: 8.2.11, 2026-12-10, time-based yields off). An `_id` lookup is read by the
#: express path, by IDHACK under a projection or an `$in` of one value
#: (which is no express query), and by no planner at all; a collection that
#: is not there is an EOF plan with no check of its own.
_FIND_AND_MODIFY_SHAPES = {
    "update": lambda d: _w1(_plain(d)).find_one_and_update({"_id": 1}, {"$set": {"q": 1}}),
    "update, nothing found": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": 999}, {"$set": {"q": 1}}
    ),
    "upsert": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": 999}, {"$set": {"q": 1}}, upsert=True
    ),
    "remove": lambda d: _w1(_plain(d)).find_one_and_delete({"_id": 1}),
    "remove, nothing found": lambda d: _w1(_plain(d)).find_one_and_delete({"_id": 999}),
    "retryable update": lambda d: _w1(d).find_one_and_update({"_id": 1}, {"$set": {"q": 1}}),
    "retryable remove": lambda d: _w1(d).find_one_and_delete({"_id": 1}),
    "retryable replace": lambda d: _w1(d).find_one_and_replace({"_id": 1}, {"q": 1}),
    "majority update": lambda d: d.c.find_one_and_update({"_id": 1}, {"$set": {"q": 1}}),
    "an update by a field": lambda d: _w1(_plain(d)).find_one_and_update(
        {"x": 3}, {"$set": {"q": 1}}
    ),
    "a sorted update by _id": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": 1}, {"$set": {"q": 1}}, sort=[("x", 1)]
    ),
    "a projection beside _id": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": 1}, {"$set": {"q": 1}}, projection={"x": 1}
    ),
    "a projection on a remove": lambda d: _w1(_plain(d)).find_one_and_delete(
        {"_id": 1}, projection={"x": 1}
    ),
    "a projection beside a field": lambda d: _w1(_plain(d)).find_one_and_update(
        {"x": 3}, {"$set": {"q": 1}}, projection={"x": 1}
    ),
    "an _id $in of one value": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": {"$in": [1]}}, {"$set": {"q": 1}}
    ),
    "an _id $in of one value, removing": lambda d: _w1(_plain(d)).find_one_and_delete(
        {"_id": {"$in": [1]}}
    ),
    "an _id $in of two values": lambda d: _w1(_plain(d)).find_one_and_update(
        {"_id": {"$in": [1, 2]}}, {"$set": {"q": 1}}
    ),
    "a collection that is not there": lambda d: _no_collection(d).find_one_and_update(
        {"_id": 1}, {"$set": {"q": 1}}
    ),
    "removing from a collection that is not there": lambda d: _no_collection(d).find_one_and_delete(
        {"a": 1}
    ),
    "a duplicate key": lambda d: _expect_error(
        lambda: _w1(_plain(d)).find_one_and_update({"_id": 1}, {"$set": {"_id": 2}})
    ),
}


def _expect_error(op: Any) -> None:
    with contextlib.suppress(pymongo.errors.PyMongoError):
        op()


@pytest.mark.backlog_fixed("RM-1103")
@pytest.mark.parametrize("name", list(_FIND_AND_MODIFY_SHAPES))
def test_each_find_and_modify_shape_counts_mongods_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """The line of a `findAndModify` counts the checks of its rounds, its
    plan and its write concern's waits as mongod 8.2.11's does, for each
    shape that took the express path, IDHACK, the planner or no plan."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        try:
            with no_timed_yields(client):
                lines, _ = logged(
                    client,
                    is_mongod,
                    seed,
                    _FIND_AND_MODIFY_SHAPES[name],
                    keep=frozenset({"findAndModify"}),
                )
        finally:
            while _PLAIN:
                _PLAIN.pop().close()
        answers[server] = _line(lines, "findAndModify").get("numInterruptChecks")
    assert answers["mongod"] is not None, name
    assert answers["rust"] == answers["mongod"], name


#: `findAndModify` shapes whose line still prints no count here (measured
#: 8.2.11, 2026-12-10, time-based yields off): mongod's checks for these are
#: not made where this server makes its own.
_FIND_AND_MODIFY_UNCOUNTED = {
    "an upsert that creates its collection": lambda d: _no_collection(d).find_one_and_update(
        {"_id": 1}, {"$set": {"q": 1}}, upsert=True
    ),
    "a contested update": lambda d: (
        d.c.create_index("y"),
        _w1(_plain(d)).find_one_and_update({"x": 3, "y": 0}, {"$set": {"q": 1}}),
    ),
    "a rooted $or": lambda d: _w1(_plain(d)).find_one_and_update(
        {"$or": [{"x": 3}, {"y": 1}]}, {"$set": {"q": 1}}
    ),
    "a view": lambda d: (
        d.command("create", "vw", viewOn="c", pipeline=[]),
        _expect_error(lambda: d.vw.find_one_and_update({"_id": 1}, {"$set": {"a": 1}})),
    ),
    "a capped collection": lambda d: (
        d.command("create", "cap", capped=True, size=10000),
        d.cap.insert_one({"_id": 1}),
        _expect_error(
            lambda: _w1(_plain(d)).database.cap.find_one_and_update({"_id": 1}, {"$set": {"a": 1}})
        ),
    ),
}


@pytest.mark.backlog_fixed("RM-1103")
def test_the_remaining_find_and_modify_shapes_count_their_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 counts the checks of every `findAndModify`; this server
    prints a count for the shapes above and none for these: an upsert that
    creates its collection (10 to mongod's 9), one whose query has candidate
    plans (the enumerator's checks, as for a `find`: 14 for `{x: 3, y: 0}`
    over two indexes) or a rooted `$or` (11), a view's refusal (14) and a
    capped collection's refusal (18)."""
    differ = {}
    for name, op in _FIND_AND_MODIFY_UNCOUNTED.items():
        counts = {}
        for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
            try:
                with no_timed_yields(client):
                    lines, _ = logged(
                        client, is_mongod, seed, op, keep=frozenset({"findAndModify"})
                    )
            finally:
                while _PLAIN:
                    _PLAIN.pop().close()
            counts[server] = _line(lines, "findAndModify").get("numInterruptChecks")
        assert counts["mongod"] is not None, name
        if counts["rust"] != counts["mongod"]:
            differ[name] = counts
    assert not differ, differ


def _capped(d: Any) -> None:
    d.command("create", "cap", capped=True, size=10000)
    d.cap.insert_many([{"_id": 1}, {"_id": 2, "x": 1}])


#: `findAndModify` shapes over a capped collection, a view and a collection
#: that is not there: a write that inserts or removes a capped collection's
#: record (an update that changes its size does both) takes its `Metadata`
#: lock, a view's refusal takes a write round and the last-op waits, an upsert
#: that creates its collection reads its `_id` by IDHACK (measured 8.2.11,
#: 2026-12-10, RM-1103).
def _w1_on(d: Any, name: str) -> Any:
    """`d`'s collection `name` through a client that sends no retryable
    writes, writing under `w: 1`: `_w1(...).database.x` drops the concern."""
    return _plain(d).get_collection(name, write_concern=WriteConcern(w=1))


_FIND_AND_MODIFY_CAPPED = {
    "in place": lambda d: _w1_on(d, "cap").find_one_and_update({"_id": 2}, {"$set": {"x": 3}}),
    "grows": lambda d: _w1_on(d, "cap").find_one_and_update({"_id": 1}, {"$set": {"a": 1}}),
    "shrinks": lambda d: _w1_on(d, "cap").find_one_and_update({"_id": 2}, {"$unset": {"x": 1}}),
    "grows by a field": lambda d: _w1_on(d, "cap").find_one_and_update(
        {"x": 1}, {"$set": {"x": 3, "b": "abcdef"}}
    ),
    "grows, pipeline": lambda d: _w1_on(d, "cap").find_one_and_update(
        {"_id": 1}, [{"$set": {"a": 1}}]
    ),
    "replaces": lambda d: _w1_on(d, "cap").find_one_and_replace({"_id": 1}, {"zz": 1}),
    "grows, retryable": lambda d: d.get_collection(
        "cap", write_concern=WriteConcern(w=1)
    ).find_one_and_update({"_id": 1}, {"$set": {"a": 1}}),
    "removes": lambda d: _w1_on(d, "cap").find_one_and_delete({"_id": 2}),
    "removes nothing": lambda d: _w1_on(d, "cap").find_one_and_delete({"_id": 9}),
    "finds nothing": lambda d: _w1_on(d, "cap").find_one_and_update({"_id": 9}, {"$set": {"x": 3}}),
    "upserts": lambda d: _w1_on(d, "cap").find_one_and_update(
        {"_id": 9}, {"$set": {"x": 3}}, upsert=True
    ),
    "a view of it": lambda d: (
        d.command("create", "vw", viewOn="cap", pipeline=[]),
        _expect_error(lambda: _w1_on(d, "vw").find_one_and_update({"_id": 1}, {"$set": {"a": 1}})),
    ),
    "a view, remove": lambda d: (
        d.command("create", "vw", viewOn="cap", pipeline=[]),
        _expect_error(lambda: _w1_on(d, "vw").find_one_and_delete({"_id": 1})),
    ),
    "an upsert by x creating its collection": lambda d: _w1_on(d, "nope").find_one_and_update(
        {"x": 1}, {"$set": {"a": 1}}, upsert=True
    ),
    "an upsert by an _id in creating its collection": lambda d: _w1_on(
        d, "nope"
    ).find_one_and_update({"_id": {"$in": [1]}}, {"$set": {"a": 1}}, upsert=True),
    "an upsert with a projection creating its collection": lambda d: _w1_on(
        d, "nope"
    ).find_one_and_update({"_id": 1}, {"$set": {"a": 1}}, upsert=True, projection={"a": 1}),
}


@pytest.mark.backlog_fixed("RM-1103")
@pytest.mark.parametrize("name", list(_FIND_AND_MODIFY_CAPPED))
def test_a_find_and_modify_of_a_capped_collection_a_view_or_a_missing_one_counts_its_checks(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """Each count and lock of these lines is mongod 8.2.11's, under `w: 1`:
    a write under the replica set's default majority concern waits for its
    optime to be majority committed, which makes two checks, or none when
    the journal flusher committed it before the wait began (15 for
    `upserts` against 17, mongod 8.2.12 on a loaded Linux runner, CI run
    48774140203; 1 run in 2,500 with four to ten busy loops beside it), and
    one fewer when the flusher's thread and the commit point have both woken
    the waiter by the time it runs (16, 1 run in 2,000 with the flusher
    held). Holding the flusher does not pin it, so the writes ask for no
    wait."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        try:
            with no_timed_yields(client):
                lines, _ = logged(
                    client,
                    is_mongod,
                    _capped,
                    _FIND_AND_MODIFY_CAPPED[name],
                    keep=frozenset({"findAndModify"}),
                )
        finally:
            while _PLAIN:
                _PLAIN.pop().close()
        line = _line(lines, "findAndModify")
        answers[server] = (line.get("numInterruptChecks"), line.get("locks"))
    assert answers["mongod"][0] is not None, name
    assert answers["rust"] == answers["mongod"]


def _find_and_modify_plans(rust_mongo: Any, mongod_rs: Any, command: dict) -> dict:
    answers = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        d = client["rm1103_plans"]
        d.c.drop()
        d.c.insert_many([{"_id": n, "x": n} for n in range(5)])
        plan = d.command("explain", command, verbosity="queryPlanner")["queryPlanner"]
        stages, node = [], plan["winningPlan"]
        while node:
            stages.append(node["stage"])
            node = node.get("inputStage")
        answers[server] = stages
    return answers


@pytest.mark.backlog_fixed("RM-1103")
@pytest.mark.parametrize(
    "command",
    [
        {"findAndModify": "c", "query": {"_id": {"$in": [1]}}, "update": {"$set": {"z": 1}}},
        {"findAndModify": "c", "query": {"_id": {"$in": [1]}}, "remove": True},
        {"update": "c", "updates": [{"q": {"_id": {"$in": [1]}}, "u": {"$set": {"z": 1}}}]},
        {"delete": "c", "deletes": [{"q": {"_id": {"$in": [1]}}, "limit": 1}]},
        {"findAndModify": "c", "query": {"_id": {"$in": [1, 1]}}, "update": {"$set": {"z": 1}}},
        {"findAndModify": "c", "query": {"_id": 1}, "update": {"$set": {"z": 1}}},
    ],
)
def test_a_write_by_an_id_in_of_one_value_is_read_by_idhack(
    rust_mongo: Any, mongod_rs: Any, command: dict
) -> None:
    """mongod 8.2.11 reads `{_id: {$in: [v]}}` for an update, a delete and a
    `findAndModify` by IDHACK (`UPDATE`, `IDHACK`), where an `_id` equality
    takes the express path and a `find` of the `$in` does (measured
    2026-12-10). This server planned the `$in` as an equality."""
    answers = _find_and_modify_plans(rust_mongo, mongod_rs, command)
    assert answers["rust"] == answers["mongod"]


_TXNS = frozenset({"config.transactions"})


def _fresh_client_write(command: str) -> Any:
    """A write of `command` by a client of its own: a new connection and a
    session no write has used."""

    def op(d: Any) -> None:
        with pymongo.MongoClient(*d.client.address, directConnection=True) as fresh_client:
            c = fresh_client[d.name].c
            if command == "insert":
                c.insert_one({"_id": 500})
            elif command == "update":
                c.update_one({"_id": 1}, {"$set": {"z": 1}})
            elif command == "delete":
                c.delete_one({"_id": 1})
            else:
                c.find_one_and_update({"_id": 1}, {"$set": {"z": 1}})

    return op


def _history_answers(rust_mongo: Any, mongod_rs: Any, command: str, op: Any) -> dict:
    def measure(client: Any, is_mongod: bool) -> Any:
        def parked(d: Any, client: Any = client) -> None:
            # mongod lists a delete under `<db>.$cmd`, the others under `<db>.c`.
            ns = {"$in": [f"{d.name}.c", f"{d.name}.$cmd"]}
            _parked_flusher_op(
                client, op, d, command=command, match={"ns": ns, f"command.{command}": "c"}
            )

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, parked, keep=frozenset({command, "find"}), also_ns=_TXNS
            )
        line = _line(lines, command)
        nested = [a for _, a in lines if a.get("ns") == "config.transactions"]
        assert len(nested) == 1, nested
        n = nested[0]
        answer = {
            "write": (
                line.get("locks"),
                line.get("queues"),
                line.get("numInterruptChecks"),
            ),
            "nested": {
                k: n.get(k)
                for k in (
                    "type",
                    "ns",
                    "collectionType",
                    "planSummary",
                    "keysExamined",
                    "docsExamined",
                    "nreturned",
                    "planCacheShapeHash",
                    "queryHash",
                    "planCacheKey",
                    "queryFramework",
                    "locks",
                    "queues",
                    "numInterruptChecks",
                    "readConcern",
                    "reslen",
                )
            },
            # `cpuNanos` is Linux mongod's alone.
            "keys": [k for k in n if k not in ("command", "remote", "cpuNanos")],
        }
        return answer

    return _both_parked(measure, rust_mongo, mongod_rs)


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("command", ["insert", "update", "delete", "findAndModify"])
def test_the_first_retryable_write_of_a_session_reads_its_history(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any, command: str
) -> None:
    """mongod 8.2.11 reads a session's history the first time its session
    catalog holds a retryable write for the session
    (`TransactionParticipant::refreshFromStorageIfNeeded`, while the
    participant is invalid): two reads of `config.transactions` made through
    a `DBDirectClient`, one of them its own `find` by `parentLsid`, with its
    own `Slow query` line, locks, ticket and admissions, under the write's
    operation. The write's line counts one more transition lock, four more
    global IS, three more execution admissions, one more (exempt) ingress
    admission and eight more interrupt checks than a later write of the
    session (measured 2026-12-10). The trigger is a session the catalog has
    not seen: a new client's. This server did the read and counted none of
    it.

    The journal flusher is held until the write is parked in its majority
    wait (`_parked_flusher_op`): left running, it let mongod finish the wait
    before the write entered it, 25 checks and not 27 (an insert, CI run
    49468422526, 2026-12-15)."""
    answers = _history_answers(
        rust_mongo_test_commands,
        mongod_rs_test_commands,
        command,
        _fresh_client_write(command),
    )
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
def test_a_session_the_catalog_has_seen_reads_no_history(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """A write of a session the catalog already holds takes none of it (the
    third write of a session, measured 2026-12-10: 3 admissions, 19 checks).
    The journal flusher is held until the write is parked in its majority
    wait, as for `findAndModify` (`_parked_flusher_op`): a flusher that
    finishes first spares the wait one check (18, mongod on a Linux runner,
    CI run 48932945943)."""

    def measure(client: Any, is_mongod: bool) -> Any:

        def setup(d: Any) -> Any:
            seed(d)
            d.c.insert_one({"_id": 600})  # the pooled session's first write

        def op(d: Any, client: Any = client) -> None:
            _parked_flusher_op(client, lambda d: d.c.insert_one({"_id": 601}), d, command="insert")

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, setup, op, keep=frozenset({"insert", "find"}), also_ns=_TXNS
            )
        line = _line(lines, "insert")
        assert not [a for _, a in lines if a.get("ns") == "config.transactions"]
        return (line.get("locks"), line.get("queues"), line.get("numInterruptChecks"))

    answers = _both_parked(measure, rust_mongo_test_commands, mongod_rs_test_commands)
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
def test_a_find_takes_the_hint_document_form_of_an_index_name(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 takes `{$hint: <index name>}` as a hint (the form its
    own session read sends); this server refused it as no index."""
    for client in (rust_mongo, mongod_rs):
        d = client[fresh("hintdoc")]
        d.c.insert_many([{"_id": i, "z": i} for i in range(3)])
        d.c.create_index("z", name="z_1")
        found = d.command(
            {
                "find": "c",
                "filter": {"z": {"$gte": 1}},
                "hint": {"$hint": "z_1"},
                "projection": {"_id": 1},
            }
        )
        assert [x["_id"] for x in found["cursor"]["firstBatch"]] == [1, 2]
        client.drop_database(d.name)


@pytest.mark.backlog_fixed("RM-355")
def test_a_session_with_a_row_reads_its_history_twice(tmp_path: Any) -> None:
    """Over a store holding the session's row (a restart; the catalog's
    reaping does the same), mongod 8.2.11 makes a second nested read of
    `config.transactions` in the history read, a `find` line of its own
    (measured 2026-12-10, one-member set: two such lines, the second
    with global IS 6 and 5 execution admissions, cumulative; the first
    counts a third global IS for the row it found, and the write's line
    three more global IS, one more ingress, two more execution admissions
    and eight more interrupt checks). This server logged one."""
    import os
    import subprocess

    from tests.backlog.conftest import NO_DELINQUENCY_MILLIS, rust_mongo_server
    from tests.mongod_reference import MONGOD, _free_port, _wait_owned

    def nested_lines(client: Any, is_mongod: bool, sid: Any, txn: int) -> list:
        def op(d: Any) -> None:
            s = client.start_session()
            s._materialize(30)
            s._server_session.session_id = sid
            s._server_session._transaction_id = txn
            client[d.name].c.insert_one({"_id": 2}, session=s)

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, op, keep=frozenset({"insert", "find"}), also_ns=_TXNS
            )
        keep = (
            "planSummary",
            "keysExamined",
            "docsExamined",
            "nreturned",
            "planCacheShapeHash",
            "queryHash",
            "planCacheKey",
            "locks",
            "queues",
            "readConcern",
            "reslen",
        )
        write = _line(lines, "insert")
        return [
            {k: a.get(k) for k in keep} for _, a in lines if a.get("ns") == "config.transactions"
        ] + [
            {
                "locks": write.get("locks"),
                "queues": write.get("queues"),
                "numInterruptChecks": write.get("numInterruptChecks"),
            }
        ]

    def first_write(client: Any) -> tuple[Any, int]:
        s = client.start_session()
        client[fresh("hist")].c.insert_one({"_id": 1}, session=s)
        return dict(s.session_id), int(s._server_session.transaction_id) + 1

    counts = {}
    store = str(tmp_path / "mongod")
    os.makedirs(store)
    port = _free_port()

    def start() -> tuple[Any, Any]:
        proc = subprocess.Popen(
            [
                MONGOD,
                "--port",
                str(port),
                "--dbpath",
                store,
                "--quiet",
                "--replSet",
                "backlog",
                "--setParameter",
                f"delinquentAcquisitionIntervalMillis={NO_DELINQUENCY_MILLIS}",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.STDOUT,
        )
        assert _wait_owned(proc, port, 30)
        uri = f"mongodb://127.0.0.1:{port}/"
        boot = pymongo.MongoClient(uri, directConnection=True, serverSelectionTimeoutMS=10_000)
        with contextlib.suppress(pymongo.errors.OperationFailure):
            boot.admin.command(
                {
                    "replSetInitiate": {
                        "_id": "backlog",
                        "members": [{"_id": 0, "host": f"127.0.0.1:{port}"}],
                    }
                }
            )
        deadline = time.monotonic() + 60
        while not (
            (h := boot.admin.command("hello")).get("isWritablePrimary")
            and "logicalSessionTimeoutMinutes" in h
        ):
            assert time.monotonic() < deadline
            time.sleep(0.2)
        boot.close()
        return proc, pymongo.MongoClient(
            uri, directConnection=True, serverSelectionTimeoutMS=10_000
        )

    proc, client = start()
    try:
        sid, txn = first_write(client)
        client.close()
        proc.terminate()
        proc.wait(30)
        proc, client = start()
        counts["mongod"] = nested_lines(client, True, sid, txn)
    finally:
        client.close()
        proc.terminate()
        proc.wait(30)

    rust_store = tmp_path / "rust"
    with rust_mongo_server(rust_store) as client:
        sid, txn = first_write(client)
    with rust_mongo_server(rust_store) as client:
        counts["rust"] = nested_lines(client, False, sid, txn)
    assert counts["rust"] == counts["mongod"]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("read_only", [False, True])
def test_a_transactions_first_statement_logs_its_history_read(
    read_only: bool, rust_mongo: Any, mongod_rs: Any
) -> None:
    """The session's history is read at its first checkout whatever the
    command is, a transaction's first statement included (mongod 8.2.11,
    measured 2026-12-11, a new client): a `find` of `config.transactions`
    of its own, logged before the statement's line. Every `GlobalLock` of a
    transaction's operation takes the `MultiDocumentTransactionsBarrier` and
    the transition lock beside the global lock, in IX, and its reads take
    database and collection locks (no lock-free read): the line counts
    barrier `w` 3, transition `w` 4, global `w` 3, database `w` 2 and
    collection `w` 2, 2 ingress and 3 execution admissions, whether the
    transaction reads or writes. The statement's own line counts the
    transition lock six times in all (the nested read ran on its operation
    and took the command's), not seven."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            address = d.client.address
            with (
                pymongo.MongoClient(*address, directConnection=True) as fresh_client,
                fresh_client.start_session() as session,
            ):
                session.start_transaction()
                if read_only:
                    fresh_client[d.name].c.find_one({"_id": 1}, session=session)
                else:
                    fresh_client[d.name].c.insert_one({"_id": 500}, session=session)
                session.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, op, keep=frozenset({"insert", "find"}), also_ns=_TXNS
            )
        history = [a for _, a in lines if a.get("ns") == "config.transactions"]
        statement = _line(lines, "find" if read_only else "insert")
        answers[server] = (
            [(a.get("queues"), a.get("locks")) for a in history],
            statement.get("locks", {}).get("ReplicationStateTransition"),
            statement.get("queues", {}).get("ingress"),
        )
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("causal", [False, True])
@pytest.mark.parametrize("statement", ["insert", "find"])
def test_a_transactions_first_statement_counts_its_admissions(
    statement: str, causal: bool, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A transaction's first statement over a new client's session counts 2
    ingress and 4 execution admissions on mongod 8.2.11 (measured
    2026-12-11): the history read's three (its find of the session's row, the
    nested `find`, and the read of the statistics for the nested line), and
    the unstash's own global lock. The statement's own line takes no
    admission for its statistics read, as a later statement's takes none (1
    and 1). A first statement that carries `readConcern.afterClusterTime`,
    which every statement after a session's first command does under pymongo's
    causal consistency, counts one more execution admission (5)."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            address = d.client.address
            with (
                pymongo.MongoClient(*address, directConnection=True) as fresh_client,
                fresh_client.start_session(causal_consistency=causal) as session,
            ):
                coll = fresh_client[d.name].c
                if causal:
                    coll.find_one({"_id": 1}, session=session)
                session.start_transaction()
                if statement == "insert":
                    coll.insert_one({"_id": 500}, session=session)
                    coll.insert_one({"_id": 501}, session=session)
                else:
                    coll.find_one({"_id": 2}, session=session)
                    coll.find_one({"_id": 3}, session=session)
                session.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, op, keep=frozenset({"insert", "find"}), also_ns=_TXNS
            )
        own = [a for _, a in lines if a.get("ns") != "config.transactions"]
        history = [a for _, a in lines if a.get("ns") == "config.transactions"]
        answers[server] = (
            len(history),
            [a.get("queues") for a in own[-2:]],
        )
    assert answers["rust"] == answers["mongod"]
    # The expected count is mongod's, not only the two servers' agreement.
    assert answers["mongod"][1][0]["execution"]["admissions"] == (5 if causal else 4)


_TXN_STATEMENTS: dict[str, Any] = {
    "insert": lambda c, s, i: c.insert_one({"_id": 500 + i}, session=s),
    "update": lambda c, s, i: c.update_one({"_id": 1}, {"$set": {"q": i}}, session=s),
    "delete": lambda c, s, i: c.delete_one({"_id": 2 + i}, session=s),
    "find": lambda c, s, i: c.find_one({"_id": 3}, session=s),
    "distinct": lambda c, s, i: c.distinct("x", session=s),
    "findAndModify": lambda c, s, i: c.find_one_and_update(
        {"_id": 4}, {"$set": {"q": i}}, session=s
    ),
}


def _statement_checks(client: Any, is_mongod: bool, statement: str, before: str) -> list:
    """The `numInterruptChecks` of the two statements of a transaction on a
    new client's session, after `before`: nothing, a `find` on a causally
    consistent session (the transaction's first statement then carries
    `readConcern.afterClusterTime`), or a transaction."""

    def op(d: Any) -> None:
        address = d.client.address
        with (
            pymongo.MongoClient(*address, directConnection=True) as fresh_client,
            fresh_client.start_session(causal_consistency=before == "a find") as session,
        ):
            coll = fresh_client[d.name].c
            if before == "a find":
                coll.find_one({"_id": 1}, session=session)
            if before == "a transaction":
                session.start_transaction()
                coll.find_one({"_id": 1}, session=session)
                session.commit_transaction()
            session.start_transaction()
            _TXN_STATEMENTS[statement](coll, session, 0)
            _TXN_STATEMENTS[statement](coll, session, 1)
            session.commit_transaction()

    with no_timed_yields(client):
        lines, _ = logged(
            client,
            is_mongod,
            seed,
            op,
            keep=frozenset({"insert", "find", "update", "delete", "distinct", "findAndModify"}),
            also_ns=_TXNS,
        )
    return [
        a.get("numInterruptChecks")
        for _, a in lines
        if a.get("ns") != "config.transactions"
        and next(iter(a.get("command", {})), "") in _TXN_STATEMENTS
    ][-2:]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("before", ["nothing", "a find", "a transaction"])
@pytest.mark.parametrize("statement", sorted(_TXN_STATEMENTS))
def test_a_transactions_first_statement_counts_its_interrupt_checks(
    statement: str, before: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A transaction's statements count their interrupt checks as mongod
    8.2.11 does (measured 2026-12-11). Every lock grant is a check
    (`Locker::_lockBegin`) and so is the command's dispatch, and a
    statement's grants are the ones its unit of work does not already hold:

    - the first takes the transaction's barrier and three transition-lock
      grants beside its global, database and collection locks, and on a new
      client's session reads the session's history first (a nested `find`'s
      fourteen grants and its reads: 27 for an insert, 28 for an update, a
      delete or a find);
    - a first statement carrying `readConcern.afterClusterTime` waits for
      the oplog's earlier writes to be visible under a `GlobalLock` in IS (a
      barrier, transition and global grant and one check of the wait: 4
      more);
    - a later statement takes the transition lock again for each of its two
      `GlobalLock`s (4 and 5 checks), a `findAndModify` that updates the
      database lock again inside its collection's (the barrier, transition,
      global and database grants: 9);
    - every statement's line counts the check its statistics read makes."""
    answers = {
        "rust": _statement_checks(rust_mongo, False, statement, before),
        "mongod": _statement_checks(mongod_rs, True, statement, before),
    }
    assert answers["rust"] == answers["mongod"]
    if before == "nothing" and statement == "insert":
        assert answers["mongod"] == [27, 4]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("row_of", ["a retryable write", "a committed transaction"])
def test_a_transactions_first_statement_over_a_stored_row_reads_it_twice(
    tmp_path: Any, row_of: str
) -> None:
    """Over a store holding the session's row (a restart), a transaction's
    first statement refreshes through the row as a retryable write's does
    (mongod 8.2.11, measured 2026-12-11): the history read takes one more
    `GlobalLock`, the `local` database and the oplog (`oplog: {w: 1}` on its
    nested `find`'s line), and a second nested `find` of the session's
    children reads on, taking a `GlobalLock`, the database and the collection
    again: 44 interrupt checks for an insert and 6 execution admissions, 17
    and 2 more than over a session with no row."""
    import os
    import subprocess

    from tests.backlog.conftest import NO_DELINQUENCY_MILLIS, rust_mongo_server
    from tests.mongod_reference import MONGOD, _free_port, _wait_owned

    def answers(client: Any, is_mongod: bool, sid: Any, txn: int) -> list:
        def op(d: Any) -> None:
            s = client.start_session(causal_consistency=False)
            s._materialize(30)
            s._server_session.session_id = sid
            s._server_session._transaction_id = txn
            s.start_transaction()
            client[d.name].c.insert_one({"_id": 502}, session=s)
            client[d.name].c.insert_one({"_id": 503}, session=s)
            s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, op, keep=frozenset({"insert", "find"}), also_ns=_TXNS
            )
        return [
            (a.get("ns") == "config.transactions", a.get("locks"), a.get("queues"))
            if a.get("ns") == "config.transactions"
            else (False, a.get("numInterruptChecks"), a.get("queues"))
            for _, a in lines
        ]

    def first_write(client: Any) -> tuple[Any, int]:
        s = client.start_session()
        if row_of == "a committed transaction":
            s.start_transaction()
            client[fresh("hist")].c.insert_one({"_id": 1}, session=s)
            s.commit_transaction()
        else:
            client[fresh("hist")].c.insert_one({"_id": 1}, session=s)
        return dict(s.session_id), int(s._server_session.transaction_id)

    store = str(tmp_path / "mongod")
    os.makedirs(store)
    port = _free_port()

    def start() -> tuple[Any, Any]:
        proc = subprocess.Popen(
            [
                MONGOD,
                "--port",
                str(port),
                "--dbpath",
                store,
                "--quiet",
                "--replSet",
                "backlog",
                "--setParameter",
                f"delinquentAcquisitionIntervalMillis={NO_DELINQUENCY_MILLIS}",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.STDOUT,
        )
        assert _wait_owned(proc, port, 30)
        uri = f"mongodb://127.0.0.1:{port}/"
        boot = pymongo.MongoClient(uri, directConnection=True, serverSelectionTimeoutMS=10_000)
        with contextlib.suppress(pymongo.errors.OperationFailure):
            boot.admin.command(
                {
                    "replSetInitiate": {
                        "_id": "backlog",
                        "members": [{"_id": 0, "host": f"127.0.0.1:{port}"}],
                    }
                }
            )
        deadline = time.monotonic() + 60
        while not (
            (h := boot.admin.command("hello")).get("isWritablePrimary")
            and "logicalSessionTimeoutMinutes" in h
        ):
            assert time.monotonic() < deadline
            time.sleep(0.2)
        boot.close()
        return proc, pymongo.MongoClient(
            uri, directConnection=True, serverSelectionTimeoutMS=10_000
        )

    got = {}
    proc, client = start()
    try:
        sid, txn = first_write(client)
        client.close()
        proc.terminate()
        proc.wait(30)
        proc, client = start()
        got["mongod"] = answers(client, True, sid, txn)
    finally:
        client.close()
        proc.terminate()
        proc.wait(30)
    rust_store = tmp_path / "rust"
    with rust_mongo_server(rust_store) as client:
        sid, txn = first_write(client)
    with rust_mongo_server(rust_store) as client:
        got["rust"] = answers(client, False, sid, txn)
    assert got["rust"] == got["mongod"]
    if row_of == "a retryable write":
        assert got["mongod"][2][1] == 44


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("read_only", [False, True])
def test_a_transactions_commit_counts_its_interrupt_checks(
    read_only: bool, rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """What is left of `commitTransaction`: its line counts 16 interrupt
    checks after writes and 17 after reads on mongod 8.2.11 (measured
    2026-12-11; this server prints none). They are the dispatch's and one
    for each lock grant the commit makes, which `serverStatus.locks` counts
    server-wide as the global lock in `w` once and `r` three times, the
    barrier `r` twice, the transition lock `w` five times, and the database
    and collection `w` twice (a read-only commit: global `w` twice and `r`
    three times, barrier `r` twice and `w` once, transition `w` six times,
    database and collection `w` once). Its line's own `locks` print the
    transaction's cumulative counts, as a statement's `q` lines do.

    A commit waits for its journal flush, and a flusher that finishes
    first spares the wait checks: 14, not 16, after a write (the full
    backlog sweep of 2026-12-13), and 15 or 16, not 17, after a read, whose
    commit logs a no-op and waits for that (CI, 2026-12-25 to 27). The
    journal flusher is held until the commit is parked in that wait
    (`_parked_flusher_op`), as for `findAndModify`."""

    def measure(client: Any, is_mongod: bool) -> Any:

        def op(d: Any, client: Any = client) -> None:
            address = d.client.address
            with (
                pymongo.MongoClient(*address, directConnection=True) as fresh_client,
                fresh_client.start_session(causal_consistency=False) as session,
            ):
                session.start_transaction()
                if read_only:
                    fresh_client[d.name].c.find_one({"_id": 1}, session=session)
                else:
                    fresh_client[d.name].c.insert_one({"_id": 950}, session=session)
                _parked_flusher_op(
                    client,
                    lambda d: session.commit_transaction(),
                    d,
                    match={"command.commitTransaction": {"$exists": True}},
                )

        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                seed,
                op,
                keep=frozenset({"commitTransaction"}),
                also_ns=frozenset({"admin.$cmd"}),
            )
        return _line(lines, "commitTransaction").get("numInterruptChecks")

    answers = _both_parked(measure, rust_mongo_test_commands, mongod_rs_test_commands)
    assert answers["mongod"] == (17 if read_only else 16)
    assert answers["rust"] == answers["mongod"]


def _index_build_setup(docs: list, indexes: tuple = ()) -> Any:
    def setup(d: Any) -> None:
        d.c.insert_many(docs)
        for keys in indexes:
            d.c.create_index(keys)

    return setup


def _n_docs(n: int, **fields: Any) -> list:
    return [{"_id": i, "z": i, **fields} for i in range(n)]


# Measured 2026-12-10 (mongod 8.2.11, time-based yields off): the index build
# thread's line counts 49 + one check per document the scan reads + one per
# key each index's bulk load inserts, and four more for each thousand
# documents read (the scan's yield).
_BUILD_SHAPES = {
    "twelve documents": (_n_docs(12), (), lambda d: d.c.create_index("z")),
    "one document": (_n_docs(1), (), lambda d: d.c.create_index("z")),
    "two indexes in one command": (
        _n_docs(12, w=1),
        (),
        lambda d: d.c.create_indexes([pymongo.IndexModel("z"), pymongo.IndexModel("w")]),
    ),
    "three indexes in one command": (
        _n_docs(12, w=1, v=1),
        (),
        lambda d: d.c.create_indexes(
            [pymongo.IndexModel("z"), pymongo.IndexModel("w"), pymongo.IndexModel("v")]
        ),
    ),
    "indexes already there": (
        _n_docs(12, w=1, v=1),
        ("w", "v"),
        lambda d: d.c.create_index("z"),
    ),
    "an array of three": (
        [{"_id": i, "z": [i, i + 1, i + 2]} for i in range(12)],
        (),
        lambda d: d.c.create_index("z"),
    ),
    "sparse over absent fields": (
        [{"_id": i} for i in range(12)],
        (),
        lambda d: d.c.create_index("z", sparse=True),
    ),
    "a partial index": (
        _n_docs(12),
        (),
        lambda d: d.c.create_index("z", partialFilterExpression={"z": {"$gt": 5}}),
    ),
    "a wildcard index": (
        [{"_id": i, "z": {"a": i, "b": i}} for i in range(12)],
        (),
        lambda d: d.c.create_index([("z.$**", 1)]),
    ),
    "a compound index": (
        _n_docs(12, w=1),
        (),
        lambda d: d.c.create_index([("z", 1), ("w", 1)]),
    ),
    "one thousand documents": (_n_docs(1000), (), lambda d: d.c.create_index("z")),
    "two thousand and one documents": (_n_docs(2001), (), lambda d: d.c.create_index("z")),
}


_FLUSHER = "pauseJournalFlusherBeforeFlush"
_VOTE = "hangBeforeVoteCommitIndexBuild"


def _held_flusher_op(
    client: Any,
    op: Any,
    d: Any,
    expect_build: bool = True,
    settle: float = 1.0,
    votes: bool = True,
) -> Any:
    """Run `op(d)` with the journal flusher held, so that an index build
    finds its last optime not yet majority committed and waits for it, on
    both servers: mongod's majority commit point on one member is the
    flusher's, which moves every 100 ms, and a build that finds its last
    optime committed already makes two checks fewer than one that waits (73
    against 71 on a compound index, CI runs of 2026-12-10). No timer from the
    operation's start decides it. The hold takes effect only once the flusher
    is parked at the failpoint (`waitForFailPoint` on mongod, whose flusher
    may be mid-cycle when the failpoint is set; this server's pause is
    immediate), and ends `settle` seconds after the build's `startIndexBuild`
    entry is in the oplog, long after its thread has reached its wait
    (0.3 s was too short on the Linux runners: mongod made 71 checks, not
    73, for two of the twelve shapes, CI run of 2026-12-10).
    `expect_build` False, for an operation that starts no build, ends the
    hold after 0.6 s as before.

    On mongod the build's vote for commit readiness is held too, until its
    thread has parked on it. The thread sends the vote to its own node over
    a connection and waits for the answer; the connection's thread signals
    the commit as soon as it runs the vote (`runVoteCommand`,
    `ReplIndexBuildState::onVoteRequestScheduled`). When that thread wins the
    race the build thread finds the commit signalled before it waits and
    makes two checks fewer (4057 against 4059 for two thousand and one
    documents, in about one run in thirty on a loaded Linux runner with
    mongod 8.2.12, 2.5% idle: 71 against 73 for a failed build, CI runs of
    2026-12-10 and 11; the vote followed the build's log line by 1 or 2 ms
    in each). `hangBeforeVoteCommitIndexBuild` parks the connection's thread
    in front of the signal, so the build thread is always the one waiting.
    `votes` False, for a build that fails before it votes."""
    oplog = client.local["oplog.rs"]
    is_build = {"ns": f"{d.name}.$cmd", "o.startIndexBuild": {"$exists": True}}
    before = oplog.count_documents(is_build)
    set_reply = client.admin.command("configureFailPoint", _FLUSHER, mode="alwaysOn")
    pin_vote = "count" in set_reply and expect_build and votes
    vote_reply = (
        client.admin.command("configureFailPoint", _VOTE, mode="alwaysOn") if pin_vote else None
    )
    failed: list[BaseException] = []

    def run() -> None:
        try:
            op(d)
        except BaseException as e:  # re-raised on the caller's thread below
            failed.append(e)

    worker = threading.Thread(target=run, daemon=True)
    try:
        if "count" in set_reply:  # mongod reports how often it was entered
            client.admin.command(
                {
                    "waitForFailPoint": _FLUSHER,
                    "timesEntered": set_reply["count"] + 1,
                    "maxTimeMS": 10_000,
                }
            )
        worker.start()
        began = time.monotonic()
        seen_at = None
        while worker.is_alive():
            now = time.monotonic()
            if seen_at is None and oplog.count_documents(is_build) > before:
                seen_at = now
            if seen_at is not None and now - seen_at >= settle:
                break
            if not expect_build and seen_at is None and now - began >= 0.6:
                break
            if now - began >= 30:
                break
            worker.join(0.02)
    finally:
        client.admin.command("configureFailPoint", _FLUSHER, mode="off")
    try:
        if vote_reply is not None:
            # The build, its flusher released, scans, loads its keys and votes.
            client.admin.command(
                {
                    "waitForFailPoint": _VOTE,
                    "timesEntered": vote_reply["count"] + 1,
                    "maxTimeMS": 30_000,
                }
            )
            time.sleep(settle / 2)  # its thread is parked on the vote long before
    finally:
        if pin_vote:
            client.admin.command("configureFailPoint", _VOTE, mode="off")
    worker.join()
    if expect_build:
        _await_build_thread_lines(client, d, oplog.count_documents(is_build) - before)
    if failed:
        raise failed[0]


def _await_build_thread_lines(client: Any, d: Any, builds: int) -> None:
    """Wait until the log holds the line of each of `builds` index builds of
    `d`'s database. mongod's build thread logs its line when it ends, which
    is after it has answered the command that waits for it: a log read as
    the command returns can lack it (CI run 48780468142, attempt 1: no build
    thread line for two shapes). The wait is for the lines, not for a time."""
    until = time.monotonic() + 30
    while True:
        have = 0
        for raw in client.admin.command("getLog", "global")["log"]:
            if '"Slow query"' not in raw:
                continue
            attr = json.loads(raw)["attr"]
            if (
                not attr.get("isFromUserConnection")
                and str(attr.get("ns", "")).startswith(d.name + ".")
                and next(iter(attr.get("command", {})), "") == "createIndexes"
            ):
                have += 1
        if have >= builds or time.monotonic() > until:
            return
        time.sleep(0.02)


_BUILD_LINE_FIELDS = ("numInterruptChecks", "numYields", "locks", "flowControl")


def _build_thread_line(attr: dict) -> dict:
    out = {k: attr.get(k) for k in _BUILD_LINE_FIELDS}
    out["admissions"] = attr.get("queues", {}).get("execution", {}).get("admissions")
    return out


@pytest.mark.backlog_fixed("RM-1104")
@pytest.mark.parametrize("shape", list(_BUILD_SHAPES))
def test_an_index_build_counts_its_interrupt_checks(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any, shape: str
) -> None:
    """mongod 8.2.11's index build thread writes its own `createIndexes`
    line. Its `locks` (the build thread's locker, 38 grants for one index
    over twelve documents), `flowControl`, `queues.execution.admissions`,
    `numYields` and `numInterruptChecks` (49 + one for each document its scan
    reads + one for each key its indexes' bulk loads insert, + 4 and a yield
    for each thousand documents read) all follow from the locks it takes
    (RM-1104: `index_build_locker`). The journal flusher is held, so that the
    build waits for its last optime to be majority committed on both."""
    docs, indexes, op = _BUILD_SHAPES[shape]
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo_test_commands, False),
        ("mongod", mongod_rs_test_commands, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                _index_build_setup(docs, indexes),
                lambda d, op=op, client=client: _held_flusher_op(client, op, d),
                keep=frozenset({"createIndexes"}),
            )
        built = [a for _, a in lines if not a.get("isFromUserConnection")]
        answers[server] = _build_thread_line(built[-1]) if built else None
    assert answers["mongod"] is not None, shape
    assert answers["rust"] == answers["mongod"], shape


_COMMAND_SHAPES = {
    "an empty collection": (
        lambda d: d.create_collection("c"),
        lambda d: d.c.create_index("z"),
    ),
    "no collection": (lambda d: None, lambda d: d.c.create_index("z")),
    "an index already there": (
        lambda d: (d.c.insert_many(_n_docs(12)), d.c.create_index("z")),
        lambda d: d.c.create_index("z"),
    ),
    # Its checks beside a build are 26, or 25 on some runs (the wait for the
    # build to end), so only its locks and tickets are compared.
    "a build over documents": (
        lambda d: d.c.insert_many(_n_docs(12)),
        lambda d: d.c.create_index("z"),
    ),
}


@pytest.mark.backlog_fixed("RM-1104")
@pytest.mark.parametrize("concern", ["w1", "majority"])
@pytest.mark.parametrize("shape", list(_COMMAND_SHAPES))
def test_create_indexes_counts_its_own_interrupt_checks(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any, shape: str, concern: str
) -> None:
    """mongod 8.2.11's `createIndexes` command line (on the connection's
    thread, not the index build thread's) and its own `locks`, `flowControl`
    and execution admissions: a build's locks are its thread's, not the
    connection's (RM-1104). Under `w: 1` it makes 11 checks over no
    collection, 17 over an empty one, 9 for an index already there and 19
    beside a build, on every run (measured 2026-12-10, 20 runs each, under
    load too). Under the default majority concern it then waits for its last
    op to be majority committed, which adds 5 checks on most runs and 4 on
    some (18 and 17 over no collection, 24 and 23 over an empty one, on one
    run in 15 idle and more under load): the commit point and the journal
    flusher's thread each wake the waiter, and when both have by the time it
    runs, it checks once. That count is the scheduler's and no hold on the
    flusher decides it, so the majority run compares everything but the
    count, which `w: 1` compares exactly, and this server's wait
    (`lastop.rs`) is the one mongod makes in most runs."""
    setup, op = _COMMAND_SHAPES[shape]
    exact = concern == "w1"
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo_test_commands, False),
        ("mongod", mongod_rs_test_commands, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                setup,
                lambda d, op=op, client=client: _held_flusher_op(
                    client,
                    (lambda db: op(db.with_options(write_concern=WriteConcern(w=1))))
                    if exact
                    else op,
                    d,
                    expect_build=shape == "a build over documents",
                ),
                keep=frozenset({"createIndexes"}),
            )
        user = [a for _, a in lines if a.get("isFromUserConnection")]
        answers[server] = [
            {
                **_build_thread_line(a),
                "numInterruptChecks": a.get("numInterruptChecks") if exact else None,
            }
            for a in user
        ]
    assert answers["mongod"] and answers["mongod"][0]["locks"] is not None, shape
    assert answers["rust"] == answers["mongod"], shape


@pytest.mark.backlog_fixed("RM-1104")
def test_a_failed_index_build_counts_its_interrupt_checks(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """A unique index over duplicate keys fails at its commit: mongod 8.2.11
    writes the build thread's line (73 checks over twelve documents, as for
    a build that succeeds) and the command's (20 under `w: 1`, with `errName`
    `DuplicateKey`), measured 2026-12-10. Under the replica set's default
    majority concern the command then waits for its last op to be majority
    committed, which adds 4 to 7 checks as the flusher's timing decides
    (24, 26 or 27, 27 on most runs), so the test asks for `w: 1`: the wait
    is not made, and the count is the same on every run. This server's build that failed
    wrote no build line and its command line counted none; the build now
    takes the commit's grants and its last check before the duplicate is
    reported, and the command's wait that threw makes one check more."""
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo_test_commands, False),
        ("mongod", mongod_rs_test_commands, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                lambda d: d.c.insert_many([{"_id": i, "z": i % 3} for i in range(12)]),
                lambda d, client=client: _held_flusher_op(
                    client,
                    lambda d: d.c.with_options(write_concern=WriteConcern(w=1)).create_index(
                        "z", unique=True
                    ),
                    d,
                ),
                keep=frozenset({"createIndexes"}),
            )
        answers[server] = sorted(
            (a.get("isFromUserConnection"), a.get("numInterruptChecks"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "createIndexes"
        )
    assert answers["mongod"] == [(False, 73), (True, 20)]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-1104")
def test_a_build_that_meets_parallel_arrays_counts_its_interrupt_checks(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """A build over documents whose two indexed fields are parallel arrays
    fails at its first document: mongod 8.2.11 writes the build thread's line
    for it, with locks of its own (the collection `W` once, 4 grants of the
    replication state transition lock, 3 admissions) and 23 interrupt checks
    whatever the number of documents (measured 2026-12-10, 1 and 12). This
    server's build that fails in its scan writes no build line."""
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo_test_commands, False),
        ("mongod", mongod_rs_test_commands, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                lambda d: d.c.insert_many(
                    [{"_id": i, "a": [1, 2], "b": [3, 4]} for i in range(12)]
                ),
                lambda d, client=client: _held_flusher_op(
                    client, lambda d: d.c.create_index([("a", 1), ("b", 1)]), d, votes=False
                ),
                keep=frozenset({"createIndexes"}),
            )
        built = [a for _, a in lines if not a.get("isFromUserConnection")]
        answers[server] = built[-1].get("numInterruptChecks") if built else None
    assert answers["mongod"] == 23
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-1104")
def test_a_scan_that_meets_parallel_arrays_late_counts_a_check_per_good_document(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any
) -> None:
    """The same build over a good document and then bad ones: mongod 8.2.11
    counts 23 + k checks over k good documents scanned first (23, 24 and 26
    for k = 0, 1 and 3, measured 2026-12-16), as the scan's keys are checked
    only by the bulk load a failed scan never reaches."""
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo_test_commands, False),
        ("mongod", mongod_rs_test_commands, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                lambda d: d.c.insert_many(
                    [{"_id": 0, "a": 1, "b": 2}]
                    + [{"_id": i, "a": [1, 2], "b": [3, 4]} for i in range(1, 4)]
                ),
                lambda d, client=client: _held_flusher_op(
                    client, lambda d: d.c.create_index([("a", 1), ("b", 1)]), d, votes=False
                ),
                keep=frozenset({"createIndexes"}),
            )
        built = [a for _, a in lines if not a.get("isFromUserConnection")]
        answers[server] = built[-1].get("numInterruptChecks") if built else None
    assert answers["mongod"] == 24
    assert answers["rust"] == answers["mongod"]


def _point(i: int, bad: bool) -> dict[str, Any]:
    return {"_id": i, "g": {"type": "Point", "coordinates": [500, 500] if bad else [1, 1]}}


_SCAN_FAILURES: dict[str, tuple[list[dict[str, Any]], list[tuple[str, Any]]]] = {
    "a 2dsphere index over bounds it cannot hold, first": (
        [_point(i, True) for i in range(3)],
        [("g", "2dsphere")],
    ),
    "a 2dsphere index over bounds it cannot hold, after a good document": (
        [_point(0, False), _point(1, True), _point(2, True)],
        [("g", "2dsphere")],
    ),
    "a 2dsphere index over bounds it cannot hold, after three": (
        [_point(i, False) for i in range(3)] + [_point(3, True)],
        [("g", "2dsphere")],
    ),
    "a 2d index over a point out of bounds": (
        [{"_id": i, "p": [500, 500]} for i in range(3)],
        [("p", "2d")],
    ),
    "a hashed index over an array": (
        [{"_id": 0, "a": 1}, {"_id": 1, "a": 2}, {"_id": 2, "a": [1, 2]}],
        [("a", "hashed")],
    ),
}


@pytest.mark.backlog_fixed("RM-1104")
@pytest.mark.parametrize("shape", list(_SCAN_FAILURES))
def test_a_scan_that_cannot_make_keys_counts_its_interrupt_checks(
    rust_mongo_test_commands: Any, mongod_rs_test_commands: Any, shape: str
) -> None:
    """A scan that meets a document it cannot make keys of, whatever the
    index (parallel arrays in a compound one, an array under a hashed one,
    coordinates out of bounds under a geo one), fails the build on its own
    thread: mongod 8.2.11 writes that thread's line (23 checks plus one for
    each good document scanned first, 2026-12-16) and the command's counts
    20 under `w: 1`. This server wrote the build's line for parallel arrays
    alone, and the command's for none."""
    docs, key = _SCAN_FAILURES[shape]
    answers = {}
    for server, client, is_mongod in (
        ("rust", rust_mongo_test_commands, False),
        ("mongod", mongod_rs_test_commands, True),
    ):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                lambda d: d.c.insert_many(docs),
                lambda d, client=client: _held_flusher_op(
                    client,
                    lambda d: d.c.with_options(write_concern=WriteConcern(w=1)).create_index(key),
                    d,
                    votes=False,
                ),
                keep=frozenset({"createIndexes"}),
            )
        answers[server] = sorted(
            (bool(a.get("isFromUserConnection")), a.get("numInterruptChecks"), a.get("errName"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "createIndexes"
        )
    assert [c for user, c, _ in answers["mongod"] if not user][0] >= 23
    assert [c for user, c, _ in answers["mongod"] if user] == [20]
    assert answers["rust"] == answers["mongod"]


# ------------------------------------------------------------- RM-361 --


@pytest.mark.backlog_fixed("RM-361")
def test_a_write_says_how_long_it_held_its_oplog_slot(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line and profile entry for an insert carry
    `totalOplogSlotDurationMicros`: how long the write held its oplog
    timestamp before committing (measured 2026-10-27). This server's had
    none; its storage now times each minted run of oplog seqs from its
    mint to its transaction's commit."""
    got = _both(rust_mongo, mongod_rs, lambda d: d.c.insert_one({"_id": 100}))
    answers = {
        s: ("totalOplogSlotDurationMicros" in _line(lines, "insert"))
        for s, (lines, _) in got.items()
    }
    assert answers["mongod"] is True
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-379")
def test_the_one_oplog_times_a_slot_as_mongods_line_does(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for an insert carries
    `totalOplogSlotDurationMicros` (RM-361). RM-379 was the asynchronous
    oplog, which minted a write's entries only after the write committed and
    so timed no slot; that oplog is gone (phase 4b of the storage-model plan:
    the oplog is written in the writer's own transaction, as mongod's is), and
    this holds the one oplog there is to mongod's line."""
    got = _both(rust_mongo, mongod_rs, lambda d: d.c.insert_one({"_id": 100}))
    answers = {
        s: ("totalOplogSlotDurationMicros" in _line(lines, "insert"))
        for s, (lines, _) in got.items()
    }
    assert answers["mongod"] is True
    assert answers["rust"] == answers["mongod"]


# ------------------------------------------------------------- RM-362 --


@pytest.mark.backlog_fixed("RM-362")
def test_a_read_of_a_view_names_the_view_it_resolved(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for a `find` of a view carries
    `resolvedViews`: the view, its chain of namespaces and the pipeline it
    resolved to (measured 2026-10-27). This server resolved the view and
    printed nothing of it."""

    def setup(db: Any) -> None:
        seed(db)
        db.command("create", "v", viewOn="c", pipeline=[])

    got = _both(rust_mongo, mongod_rs, lambda d: list(d.v.find({"x": 1})), setup)
    answers = {}
    for server, (lines, _) in got.items():
        resolved = _line(lines, "find").get("resolvedViews")
        answers[server] = [
            (r.get("dependencyChain"), r.get("resolvedPipeline")) for r in resolved or []
        ]
    assert answers["mongod"] == [(["v", "c"], [])]
    assert answers["rust"] == answers["mongod"]


def _views_setup(db: Any) -> None:
    seed(db)
    db.d.insert_many([{"_id": n, "k": n} for n in range(3)])
    db.command("create", "v", viewOn="c", pipeline=[{"$match": {"x": {"$gte": 1}}}])
    db.command("create", "w", viewOn="v", pipeline=[{"$project": {"y": 0}}])
    db.command("create", "vd", viewOn="d", pipeline=[{"$match": {"k": {"$gte": 0}}}])
    db.command(
        "create",
        "vl",
        viewOn="c",
        pipeline=[{"$lookup": {"from": "vd", "localField": "x", "foreignField": "k", "as": "j"}}],
    )
    db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
    db.create_collection("tsg", timeseries={"timeField": "t", "granularity": "minutes"})
    db.command("create", "vts", viewOn="ts", pipeline=[{"$match": {"m": 1}}])


_VIEW_READS = {
    "nested view": lambda d: list(d.w.find()),
    "aggregate of a view": lambda d: list(d.w.aggregate([{"$match": {"x": 2}}])),
    "count of a view": lambda d: d.command("count", "v", query={}),
    "distinct of a view": lambda d: d.v.distinct("y"),
    "a view's own $lookup": lambda d: list(d.vl.find()),
    "time-series": lambda d: list(d.ts.find()),
    "time-series by granularity": lambda d: list(d.tsg.find()),
    "view of a time-series": lambda d: list(d.vts.find()),
    "$lookup, $unionWith, $facet": lambda d: list(
        d.w.aggregate(
            [
                {"$lookup": {"from": "vd", "localField": "x", "foreignField": "k", "as": "j"}},
                {"$unionWith": {"coll": "d", "pipeline": [{"$unionWith": "vts"}]}},
                {"$facet": {"a": [{"$lookup": {"from": "vl", "pipeline": [], "as": "q"}}]}},
            ]
        )
    ),
    "$graphLookup": lambda d: list(
        d.c.aggregate(
            [
                {
                    "$graphLookup": {
                        "from": "vd",
                        "startWith": "$x",
                        "connectFromField": "k",
                        "connectToField": "k",
                        "as": "j",
                    }
                }
            ]
        )
    ),
    "$merge target named in another database": lambda d: (
        list(d.c.aggregate([{"$merge": {"into": {"db": d.name + "_other", "coll": "v"}}}])),
        d.client.drop_database(d.name + "_other"),
    ),
    "explain": lambda d: d.command("explain", {"find": "v", "filter": {}}),
    "getMore": lambda d: list(d.v.find(batch_size=2)),
    "a read that fails as it runs": lambda d: list(
        d.v.find({"$expr": {"$divide": [1, {"$subtract": ["$x", "$x"]}]}})
    ),
    "no view": lambda d: list(
        d.c.aggregate([{"$lookup": {"from": "nope", "pipeline": [], "as": "j"}}])
    ),
}


@pytest.mark.backlog_fixed("RM-362")
def test_every_view_a_read_resolves_is_named(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2's line and profile entry name every view among the
    namespaces a read reads -- its own, its stages' (`$lookup`,
    `$graphLookup`, `$unionWith`, `$facet`, a `$merge` target, looked up by
    its name in the command's database), and those of the views' own
    pipelines -- by name, each with its chain down to its collection and the
    pipeline it resolved to (a time-series collection's is its
    `$_internalUnpackBucket`). A `getMore` names none, a read that fails
    once it ran still does. Measured 8.2.1, 2026-11-07. (Where the field
    sits is `opdebug::LINE_ORDER` / `PROFILE_ORDER`'s.)"""
    answers = {}
    for case, op in _VIEW_READS.items():
        got = _both(rust_mongo, mongod_rs, op, _views_setup)
        answers[case] = {}
        for server, (lines, entries) in got.items():
            seen = []
            for attrs in [a for _, a in lines] + entries:
                views = attrs.get("resolvedViews")
                seen.append(
                    (
                        next(iter(attrs.get("command", {})), ""),
                        [
                            (
                                v["viewNamespace"].split(".", 1)[1],
                                v["dependencyChain"],
                                v["resolvedPipeline"],
                            )
                            for v in views or []
                        ],
                    )
                )
            answers[case][server] = seen
    assert answers["nested view"]["mongod"][0][1] == [
        ("w", ["w", "v", "c"], [{"$match": {"x": {"$gte": 1}}}, {"$project": {"y": 0}}])
    ]
    assert answers["time-series by granularity"]["mongod"][0][1] == [
        (
            "tsg",
            ["tsg", "system.buckets.tsg"],
            [{"$_internalUnpackBucket": {"timeField": "t", "bucketMaxSpanSeconds": 86400}}],
        )
    ]
    for case, a in answers.items():
        assert a["rust"] == a["mongod"], case


# ------------------------------------------------------------- RM-363 --


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_read_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for a `find` two indexes could serve counts what
    the plan it chose by trial examined. This server read such a plan
    through its store's router, and counted nothing, until RM-349 streamed
    the winner after its trial."""

    def setup(db: Any) -> None:
        seed(db)
        db.c.create_index("y")

    got = _both(rust_mongo, mongod_rs, lambda d: list(d.c.find({"x": {"$gte": 2}, "y": 1})), setup)
    answers = {s: _counts(_line(lines, "find")) for s, (lines, _) in got.items()}
    assert "keysExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_read_of_a_time_series_collection_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for a `find` of a time-series collection counts
    the buckets it examined (`keysExamined: 0, docsExamined: 0` over none,
    measured 2026-10-27). This server read it whole, and counted nothing,
    until the `find` became the aggregation mongod converts it to (RM-455)."""

    def setup(db: Any) -> None:
        db.create_collection("ts", timeseries={"timeField": "t"})

    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.find()), setup)
    answers = {s: _counts(_line(lines, "find")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("docsExamined") == 0
    assert answers["rust"] == answers["mongod"]


def _series(db: Any) -> None:
    """300 measurements in five series: five buckets."""
    db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
    base = datetime.datetime(2024, 1, 1)
    db.ts.insert_many(
        [{"t": base + datetime.timedelta(seconds=i), "m": i % 5, "v": i} for i in range(300)]
    )


@pytest.mark.backlog_fixed("RM-363")
def test_a_time_series_find_counts_the_buckets_its_first_batch_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for a `find` of five buckets counts all five
    examined for the first batch, and none for the `getMore` after it, as
    its line for the same `aggregate` does (measured 2026-11-10)."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.find({"v": {"$gte": 10}})), _series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert [a.get("docsExamined") for a in answers["mongod"]] == [5, 0]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_time_series_read_made_whole_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for a sorted `find` of five buckets counts the
    five it examined (measured 2026-11-10). This server read a time-series
    collection whole under a sort, and counted nothing, until its `$sort`
    ran once over the buckets the cursor stage unpacked (RM-363)."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.find().sort("v", -1).limit(3)), _series)
    answers = {s: _counts(_line(lines, "find")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("docsExamined") == 5
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"v": {"$gt": 100}}}, {"$sort": {"v": -1}}, {"$limit": 2}],
        [{"$sort": {"t": 1}}, {"$skip": 290}],
        [{"$set": {"w": 1}}, {"$sort": {"v": 1}}, {"$limit": 1}],
    ],
)
def test_a_sorted_time_series_aggregate_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A time-series `aggregate` with a `$sort` counts the buckets its
    cursor stage unpacked on each line, as mongod 8.2.11's do (measured
    2026-11-17)."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$group": {"_id": "$m", "n": {"$sum": 1}}}],
        [{"$group": {"_id": "$m", "n": {"$count": {}}}}, {"$sort": {"_id": 1}}],
    ],
    ids=["sum", "count then sort"],
)
def test_a_grouped_time_series_read_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod 8.2.11 runs a `$group` on the meta field that only counts over
    the buckets, in the classic engine, and its line counts the five its
    cursor stage examined. This server read the collection whole under a
    `$group`, and counted nothing, until it read such a pipeline through
    its cursor stage (RM-363)."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {}}, {"$group": {"_id": 1, "n": {"$sum": 1}}}],
        [{"$group": {"_id": None, "n": {"$sum": 1}}}],
        [{"$group": {"_id": "a", "n": {"$count": {}}}}],
    ],
    ids=["count_documents", "null", "string"],
)
def test_a_counted_time_series_read_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod 8.2.11 runs a `$group` on a constant that only counts (what
    `count_documents` sends) over the buckets in the classic engine, and
    its line counts the five it examined. This server read the collection
    whole under that `$group`, and counted nothing, until it read such a
    pipeline through its cursor stage (RM-363)."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_count_stage_time_series_read_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 runs `{$count: "n"}` over five buckets as a constant
    `$group` and a `$project`, and its line counts the five it examined
    (measured 2026-11-18). This server read the collection whole under a
    `$count`, and counted nothing, until a `$count` ran over the buckets as
    a `$group` on a constant does."""
    pipeline = [{"$count": "n"}]
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_group_after_a_measurement_match_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 runs a `$group` after a `$match` on a measurement field
    in the slot-based engine, and its line counts the buckets it examined.
    This server read the collection whole there, and counted nothing, until
    it read the buckets through its cursor (RM-363)."""
    pipeline = [{"$match": {"v": {"$gte": 10}}}, {"$group": {"_id": "$m", "n": {"$sum": 1}}}]
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_group_after_a_meta_match_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 reads a `$match` on the meta field through its index
    over the buckets before a `$group`, and its line counts what that read
    examined (three keys, three buckets). This server read the collection
    whole there, and counted nothing, until the `$group` ran over the
    bounded scan of that index (RM-363)."""
    pipeline = [{"$match": {"m": {"$gte": 2}}}, {"$group": {"_id": "$m", "n": {"$sum": 1}}}]
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-719")
def test_a_meta_group_summing_one_point_zero_answers_an_int(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 rewrites a `$group` on the meta field that sums `1.0`
    to a sum of each bucket's `control.count`, and answers an int (60);
    this server summed 1.0 per measurement and answered a double (60.0)
    until it made the same rewrite (RM-719)."""
    pipeline = [{"$group": {"_id": "$m", "n": {"$sum": 1.0}}}, {"$sort": {"_id": 1}}]
    got = {}
    for side, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client[fresh("rmsum")]
        _series(db)
        docs = list(db.ts.aggregate(pipeline))
        client.drop_database(db.name)
        got[side] = [(d["_id"], d["n"], type(d["n"]).__name__) for d in docs]
    assert got["rust"] == got["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_aggregate_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for an `aggregate` two indexes could serve counts
    what the plan it chose by trial examined (`keysExamined: 4,
    docsExamined: 4`, measured 2026-11-10). This server read it through its
    store's router, and counted nothing, until the aggregate ran mongod's
    trial and streamed the winner after it, as a `find` does (RM-363)."""

    def setup(db: Any) -> None:
        seed(db)
        db.c.create_index("y")

    pipeline = [{"$match": {"x": {"$gte": 2}, "y": 1}}]
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.c.aggregate(pipeline)), setup)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert "keysExamined" in answers["mongod"]
    assert answers["rust"] == answers["mongod"]


def _four_hundred_contested(db: Any) -> None:
    """400 documents over two indexes a `$match` on both fields contests."""
    db.c.insert_many([{"_id": n, "x": n, "y": n % 3, "z": n % 7} for n in range(400)])
    db.c.create_index("x")
    db.c.create_index("y")


_TWO_INDEXES = {"x": {"$gte": 2}, "y": 1}
# The plan cache's entry names the winner; a line's `planSummary` names the
# plan the trial lost (RM-598).
_ITS_PLAN = _COUNTED


def _contested_lines(rust_mongo: Any, mongod_rs: Any, op: Any) -> dict:
    """Each server's lines for `op`, as what each counted and its plan,
    with the plan cache's entries for the collection after it."""
    caches: list = []

    def run(db: Any) -> None:
        try:
            op(db)
        finally:
            caches.append(
                [
                    (e.get("isActive"), e.get("works"), e.get("cachedPlan"))
                    for e in db.c.aggregate([{"$planCacheStats": {}}])
                ]
            )

    answers = {}
    # `_both` runs the operation on this server, then on mongod.
    got = _both(rust_mongo, mongod_rs, run, _four_hundred_contested)
    for (side, (lines, _)), cache in zip(got.items(), caches, strict=True):
        counted = [
            (next(iter(a.get("command", {})), ""), {k: a[k] for k in _ITS_PLAN if k in a})
            for _, a in lines
            if "$planCacheStats" not in str(a.get("command", {}).get("pipeline", ""))
        ]
        answers[side] = (counted, cache)
    return answers


_CONTESTED_PIPELINES = {
    # The winner's trial fills its 101 and reads on: the first batch counts
    # the trial, the `getMore`s what they read after it.
    "read on past the trial": [{"$match": _TWO_INDEXES}],
    "a skip and a limit": [{"$match": _TWO_INDEXES}, {"$skip": 3}, {"$limit": 20}],
    "a limit the trial fills": [{"$match": _TWO_INDEXES}, {"$limit": 5}],
    "a projection": [{"$match": _TWO_INDEXES}, {"$project": {"x": 1, "_id": 0}}],
    "another index wins": [{"$match": {"x": {"$lt": 30}, "y": 1}}],
}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("name", list(_CONTESTED_PIPELINES))
def test_a_contested_aggregate_reads_on_from_its_trial(
    rust_mongo: Any, mongod_rs: Any, name: str
) -> None:
    """mongod 8.2.11 tries the plans an `aggregate`'s `$match` contests when
    the command runs, caches the winner, returns what the winner's trial
    buffered and reads on from there: its first batch counts what the trial
    examined, each `getMore` what it read after (measured 2026-11-13). This
    server read a contested pipeline through its store's router and counted
    nothing (RM-363)."""
    pipeline = _CONTESTED_PIPELINES[name]
    answers = _contested_lines(
        rust_mongo, mongod_rs, lambda d: list(d.c.aggregate(pipeline, batchSize=50))
    )
    assert answers["mongod"][0][0][1].get("keysExamined", 0) > 0
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_aggregate_runs_its_cached_plan(rust_mongo: Any, mongod_rs: Any) -> None:
    """The same contested `aggregate` twice: mongod 8.2.11's second runs the
    plan its first cached, and both lines count 102 keys and documents for
    the first batch and 31 for the `getMore` (measured 2026-11-13)."""

    def twice(db: Any) -> None:
        for _ in range(2):
            list(db.c.aggregate([{"$match": _TWO_INDEXES}]))

    answers = _contested_lines(rust_mongo, mongod_rs, twice)
    assert [c.get("keysExamined") for _, c in answers["mongod"][0]] == [102, 31, 102, 31]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.parametrize(
    "stage",
    [
        pytest.param({"$sort": {"z": 1}}, marks=pytest.mark.backlog_fixed("RM-363")),
        pytest.param(
            {"$group": {"_id": "$z", "n": {"$sum": 1}}}, marks=pytest.mark.backlog_fixed("RM-363")
        ),
    ],
)
def test_a_contested_aggregate_that_does_not_stream_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, stage: dict
) -> None:
    """mongod 8.2.11's line for a contested `aggregate` that sorts or groups
    what its `$match` reads counts what the winner examined (133 keys and
    documents for both, measured 2026-11-13). This server read such a
    pipeline whole through its store's router, and counted nothing, until
    both ran the trial's winner after its trial and counted it (RM-363)."""
    answers = _contested_lines(
        rust_mongo,
        mongod_rs,
        lambda d: list(d.c.aggregate([{"$match": _TWO_INDEXES}, stage], batchSize=50)),
    )
    assert answers["mongod"][0][0][1].get("keysExamined") == 133
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_creating_a_view_inserts_its_definition(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 creates a view by inserting its definition into
    `system.views`, and its `create` line counts that key
    (`keysInserted: 1`, measured 2026-10-27). This server kept a view in
    its catalog and counted nothing; it now counts the `_id` key of the
    `system.views` document it presents for it."""
    got = _both(
        rust_mongo,
        mongod_rs,
        lambda d: d.command("create", "v", viewOn="c", pipeline=[]),
    )
    answers = {s: _line(lines, "create").get("keysInserted") for s, (lines, _) in got.items()}
    assert answers["mongod"] == 1
    assert answers["rust"] == answers["mongod"]


_KEYS = ("keysInserted", "keysDeleted")


def _with_view(db: Any) -> None:
    seed(db)
    db.command("create", "v", viewOn="c", pipeline=[])


def _with_ts(db: Any) -> None:
    db.create_collection("ts", timeseries={"timeField": "t"})


_DEFINITIONS = {
    "drop of a view": (_with_view, lambda d: d.drop_collection("v"), "drop"),
    "collMod of a view": (
        _with_view,
        lambda d: d.command("collMod", "v", viewOn="c", pipeline=[{"$match": {}}]),
        "collMod",
    ),
    "create of a time series": (
        lambda d: None,
        lambda d: d.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"}),
        "create",
    ),
    "drop of a time series": (_with_ts, lambda d: d.drop_collection("ts"), "drop"),
    "create of an existing view": (
        _with_view,
        lambda d: d.command("create", "v", viewOn="c", pipeline=[]),
        "create",
    ),
    "create of a collection": (lambda d: None, lambda d: d.create_collection("p"), "create"),
    "drop of a collection": (seed, lambda d: d.drop_collection("c"), "drop"),
}


@pytest.mark.backlog_fixed("RM-363")
def test_a_definition_in_system_views_counts_its_key(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 keeps a view, and a time-series collection (a view over
    its buckets), as a `system.views` document: creating one inserts its
    `_id` key, dropping it deletes the key, and a `collMod` of a view
    updates it in place (`keysInserted: 0, keysDeleted: 0`). A plain
    collection's `create` and `drop`, and a `create` that finds the view
    there, count none (measured 2026-11-07)."""
    answers = {}
    for name, (setup, op, command) in _DEFINITIONS.items():
        got = _both(rust_mongo, mongod_rs, op, setup)
        answers[name] = {
            s: {k: _line(lines, command)[k] for k in _KEYS if k in _line(lines, command)}
            for s, (lines, _) in got.items()
        }
    assert answers["drop of a view"]["mongod"] == {"keysDeleted": 1}
    assert answers["collMod of a view"]["mongod"] == {"keysInserted": 0, "keysDeleted": 0}
    for name, a in answers.items():
        assert a["rust"] == a["mongod"], name


_PLANNED_APART = {
    "count": lambda d: d.command("count", "c"),
    "count with an empty query": lambda d: d.command("count", "c", query={}),
    "count of a missing collection": lambda d: d.command("count", "nope"),
    "find of a missing collection": lambda d: list(d.nope.find({"x": 1})),
}


@pytest.mark.backlog_fixed("RM-363")
def test_a_plan_settled_without_the_planner_is_timed(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 plans a `count` with no query (`RECORD_STORE_FAST_COUNT`)
    and a read of a collection that is not there (`EOF`) like any other, and
    their line and profile entry carry `planningTimeMicros` (measured
    2026-11-07). This server settled both without its planner and printed
    none."""
    answers = {}
    for name, op in _PLANNED_APART.items():
        got = _both(rust_mongo, mongod_rs, op)
        command = "find" if name.startswith("find") else "count"
        answers[name] = {
            s: (
                "planningTimeMicros" in _line(lines, command),
                ["planningTimeMicros" in e for e in entries],
            )
            for s, (lines, entries) in got.items()
        }
    for name, a in answers.items():
        assert a["mongod"] == (True, [True]), name
        assert a["rust"] == a["mongod"], name


# ------------------------------------------------------------- RM-364 --


@pytest.mark.backlog_fixed("RM-364")
def test_a_transaction_statement_counts_its_updates(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's line for each insert inside a transaction counts, in
    `storage.data`, the dirty bytes and the updates the statement added
    (`txnBytesDirty`, `txnNumUpdates`, measured 2026-10-27): 4 updates for
    a document over `_id` and one more index, 12 for three, each statement
    its own. WiredTiger 12.0 (RM-611) keeps both for the whole transaction,
    uncleared by a statistics reset, so each statement's share is taken as
    the difference from the last reading. (Only the `txn` keys are compared: whether the
    statement also read a page from disk is the cache's to say.)"""

    def op(db: Any) -> None:
        db.c.create_index("y")
        with db.client.start_session() as s, s.start_transaction():
            db.c.insert_one({"_id": 700, "y": 1}, session=s)
            db.c.insert_one({"_id": 701, "y": 2}, session=s)
            db.c.insert_many([{"_id": 800 + i} for i in range(3)], session=s)

    got = _both(rust_mongo, mongod_rs, op)
    answers = {}
    for s, (lines, _) in got.items():
        data = [
            attr.get("storage", {}).get("data", {})
            for _, attr in lines
            if next(iter(attr.get("command", {})), "") == "insert"
        ]
        answers[s] = [
            (sorted(k for k in d if k.startswith("txn")), d.get("txnNumUpdates")) for d in data
        ]
    keys = ["txnBytesDirty", "txnNumUpdates"]
    assert answers["mongod"] == [(keys, 4), (keys, 4), (keys, 12)]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-385")
def test_an_update_in_a_transaction_counts_no_dirty_bytes(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `update` and `delete` command lines inside a
    transaction carried no `txnBytesDirty` or `txnNumUpdates`, where an
    insert's carries both (measured 2026-11-07): the statement's own line
    took them, as its `CurOp` takes its recovery unit's statistics since
    the last call. This server's printed the statement's share on the
    command line; its statement takes them now (2026-11-10)."""

    def op(db: Any) -> None:
        with db.client.start_session() as s, s.start_transaction():
            db.c.insert_one({"_id": 700, "y": 1}, session=s)
            db.c.update_one({"_id": 700}, {"$set": {"y": 5}}, session=s)
            db.c.delete_one({"_id": 700}, session=s)

    got = _both(rust_mongo, mongod_rs, op)
    answers = {
        s: {
            c: sorted(
                k for k in _line(lines, c).get("storage", {}).get("data", {}) if k.startswith("txn")
            )
            for c in ("insert", "update", "delete")
        }
        for s, (lines, _) in got.items()
    }
    assert answers["mongod"] == {
        "insert": ["txnBytesDirty", "txnNumUpdates"],
        "update": [],
        "delete": [],
    }
    assert answers["rust"] == answers["mongod"]
    # Where they went: the statements' lines and the profile entries.
    keys = ["txnBytesDirty", "txnNumUpdates"]
    taken = {
        s: (
            [
                (sorted(k for k in a.get("storage", {}).get("data", {}) if k.startswith("txn")))
                for _, a in lines
                if next(iter(a.get("command", {})), "") == "q"
            ],
            [
                (
                    e.get("op"),
                    sorted(k for k in e.get("storage", {}).get("data", {}) if k.startswith("txn")),
                )
                for e in entries
            ],
        )
        for s, (lines, entries) in got.items()
    }
    assert taken["mongod"] == (
        [keys, keys],
        [("insert", keys), ("update", keys), ("remove", keys)],
    )
    assert taken["rust"] == taken["mongod"]


# ------------------------------------------------------------- RM-499 --


@pytest.mark.backlog_fixed("RM-499")
def test_an_insert_in_a_transaction_counts_mongods_dirty_bytes(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for a transaction's insert of `{_id: 700, y: 1}`
    into a collection indexed on `_id` and `x` counts about 305-345
    `txnBytesDirty`; this server's about 391, 71-87 bytes more per document
    (measured 2026-11-10), where an update and a delete of it count the same
    on both (96 and 192). An insert's count is not exact on either server:
    WiredTiger draws each new key's skiplist depth at random, 8 bytes a
    level (`__wt_skip_choose_depth`, one in four goes a level deeper), so
    the per-document mean over fifty documents is compared, within 8 bytes.
    The draw moves that mean by about 1.3 bytes either way; the surplus is
    ten times the tolerance."""
    n = 50

    def op(db: Any) -> None:
        with db.client.start_session() as s, s.start_transaction():
            db.c.insert_many([{"_id": 1000 + i, "y": i % 3} for i in range(n)], session=s)

    got = _both(rust_mongo, mongod_rs, op)
    per_doc = {
        s: [
            e.get("storage", {}).get("data", {}).get("txnBytesDirty", 0) / n
            for e in entries
            if e.get("op") == "insert"
        ]
        for s, (_, entries) in got.items()
    }
    assert len(per_doc["mongod"]) == 1 and len(per_doc["rust"]) == 1, per_doc
    assert abs(per_doc["rust"][0] - per_doc["mongod"][0]) <= 8, per_doc


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_aggregate_sees_what_is_deleted_after_its_first_batch(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A contested `aggregate` read two at a time, every document deleted
    after its first batch: mongod 8.2.11 returns what the winner's trial
    buffered (101) and nothing past it (measured 2026-11-13). This server
    read the pipeline whole when the command ran, and returned every
    document that matched then."""
    answers = {}
    for side, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client[fresh("rm363")]
        try:
            db.c.insert_many([{"_id": n, "x": n, "y": n % 3} for n in range(3000)])
            db.c.create_index("x")
            db.c.create_index("y")
            cursor = db.c.aggregate([{"$match": {"x": {"$gte": 2}, "y": 1}}], batchSize=2)
            first = [next(cursor), next(cursor)]
            db.c.delete_many({})
            answers[side] = len(first) + len(list(cursor))
        finally:
            client.drop_database(db.name)
    assert answers["mongod"] == 101
    assert answers["rust"] == answers["mongod"]


def _await_data_admissions(client: Any, is_mongod: bool) -> Any:
    """The `queues.execution` of the `Slow query` line of an `awaitData`
    getMore that waits its whole 500 ms for a document."""
    db = client[fresh("await")]
    db.create_collection("c", capped=True, size=4096)
    db.c.insert_one({"v": 1})
    cursor = db.command("find", "c", tailable=True, awaitData=True, batchSize=10)["cursor"]
    last = client.admin.command("getLog", "global")["log"][-1]
    client.admin.command("profile", 0, slowms=-1 if is_mongod else 0)
    try:
        db.command("getMore", cursor["id"], collection="c", maxTimeMS=500)
    finally:
        client.admin.command("profile", 0, slowms=100)
    log = client.admin.command("getLog", "global")["log"]
    log = log[log.index(last) + 1 :]
    client.drop_database(db.name)
    for raw in log:
        entry = json.loads(raw)
        command = entry.get("attr", {}).get("command", {})
        if entry.get("msg") == "Slow query" and "getMore" in command:
            return entry["attr"].get("queues", {}).get("execution")
    return None


@pytest.mark.backlog_fixed("RM-355")
def test_an_await_data_get_more_takes_mongods_execution_tickets(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    """mongod 8.2.11's `awaitData` getMore yields twice for its wait, so its
    line counts 4 execution admissions for a 500 ms wait; this server's
    wait took 24,845 (measured 2026-11-16) until 2026-11-17: a capped
    tail's oplog position read 0, so the wait never blocked."""
    got = {
        "rust": _await_data_admissions(rust_mongo, False),
        "mongod": _await_data_admissions(mongod_rs_no_yield, True),
    }
    assert got["rust"] == got["mongod"]


def _filtered_await_data_admissions(client: Any, is_mongod: bool) -> Any:
    """The `queues.execution` of a filtered `awaitData` getMore that a
    write its filter rejects wakes, so it waits twice."""
    import threading
    import time

    db = client[fresh("await")]
    db.create_collection("c", capped=True, size=4096)
    db.c.insert_one({"v": 1})
    cursor = db.command(
        "find", "c", filter={"v": {"$lt": 2}}, tailable=True, awaitData=True, batchSize=10
    )["cursor"]
    writer = threading.Thread(target=lambda: (time.sleep(0.2), db.c.insert_one({"v": 3})))
    last = client.admin.command("getLog", "global")["log"][-1]
    client.admin.command("profile", 0, slowms=-1 if is_mongod else 0)
    try:
        writer.start()
        db.command("getMore", cursor["id"], collection="c", maxTimeMS=1000)
    finally:
        writer.join()
        client.admin.command("profile", 0, slowms=100)
    log = client.admin.command("getLog", "global")["log"]
    log = log[log.index(last) + 1 :]
    client.drop_database(db.name)
    for raw in log:
        entry = json.loads(raw)
        command = entry.get("attr", {}).get("command", {})
        if entry.get("msg") == "Slow query" and "getMore" in command:
            return entry["attr"].get("queues", {}).get("execution")
    return None


@pytest.mark.backlog_fixed("RM-355")
def test_an_await_data_get_more_woken_twice_takes_mongods_tickets(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    """mongod 8.2.11 yields twice for each wait, so a filtered tail a
    rejected write wakes (two waits) counts 6 admissions; this server's
    counted 24,000-odd until 2026-11-17, its wait rescanning in a loop."""
    got = {
        "rust": _filtered_await_data_admissions(rust_mongo, False),
        "mongod": _filtered_await_data_admissions(mongod_rs_no_yield, True),
    }
    assert got["rust"] == got["mongod"]


def _update_admissions(client: Any, is_mongod: bool) -> Any:
    """`queues.execution` of an `update` statement's line and its command's."""
    db = client[fresh("upd")]
    db.c.insert_many([{"_id": i, "v": 0} for i in range(3)])
    last = client.admin.command("getLog", "global")["log"][-1]
    client.admin.command("profile", 0, slowms=-1 if is_mongod else 0)
    try:
        db.command(
            "update",
            "c",
            updates=[
                {"q": {"_id": 0}, "u": {"$set": {"v": 1}}},
                {"q": {"_id": 1}, "u": {"$set": {"v": 1}}},
            ],
        )
    finally:
        client.admin.command("profile", 0, slowms=100)
    log = client.admin.command("getLog", "global")["log"]
    log = log[log.index(last) + 1 :]
    client.drop_database(db.name)
    out = []
    for raw in log:
        entry = json.loads(raw)
        attr = entry.get("attr", {})
        # The `update` command's line and its statements' only: the
        # `profile` command's own line shows up when it runs slow.
        kind = attr.get("type")
        is_update = kind == "update" or (kind == "command" and "update" in attr.get("command", {}))
        if entry.get("msg") == "Slow query" and is_update:
            out.append((attr.get("type"), attr.get("queues", {}).get("execution")))
    return out


@pytest.mark.backlog_fixed("RM-355")
def test_an_update_statement_takes_mongods_execution_tickets(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's `update` statement lets its locks go before its line
    is written and takes a fresh ticket to read its statistics; this
    server wrote the line with the command's locks still held, so the
    statement's line and its command's each counted fewer admissions."""
    got = {
        "rust": _update_admissions(rust_mongo, False),
        "mongod": _update_admissions(mongod_rs, True),
    }
    assert len(got["mongod"]) == 3
    assert got["rust"] == got["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_group_run_again_counts_what_its_cached_plan_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 runs a contested `aggregate` that groups what its
    `$match` reads in SBE; run twice, each line counts what its plan
    examined and the plan cache holds the same entry. This server counted
    nothing for either until the grouping front ran the trial's winner
    (RM-363)."""
    pipeline = [{"$match": _TWO_INDEXES}, {"$group": {"_id": "$z", "n": {"$sum": 1}}}]

    def twice(db: Any) -> None:
        for _ in range(2):
            list(db.c.aggregate(pipeline, batchSize=50))

    answers = _contested_lines(rust_mongo, mongod_rs, twice)
    assert answers["mongod"][0][0][1].get("keysExamined") == 133
    assert answers["rust"] == answers["mongod"]


def _points(db: Any) -> None:
    """Ten points on a line, under a `2d` index."""
    db.g.create_index([("p", "2d")])
    db.g.insert_many([{"_id": i, "p": [i, i]} for i in range(10)])


@pytest.mark.backlog_fixed("RM-363")
def test_a_geo_within_read_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 reads a `$geoWithin` box through its `2d` index, and its
    line counts the keys and documents that read examined. This server read
    it another way and counted none; it now counts what `explain`'s run of
    the same plan examines."""
    query = {"p": {"$geoWithin": {"$box": [[0, 0], [3.5, 3.5]]}}}
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.g.find(query)), _points)
    answers = {s: _counts(_line(lines, "find")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_near_read_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 reads a `$near` point through its `2d` index, and its
    line counts the keys and documents that read examined, the density
    estimator's last scan among them (38 keys, where explain says 37). This
    server left that scan out (37); it now counts it on the line only."""
    query = {"p": {"$near": [0, 0]}}
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.g.find(query).limit(3)), _points)
    answers = {s: _counts(_line(lines, "find")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


def _two_indexes(db: Any) -> None:
    """Forty documents under two single-field indexes a filter on both can use."""
    db.g.create_index("a")
    db.g.create_index("b")
    db.g.insert_many([{"_id": i, "a": i % 4, "b": i % 5} for i in range(40)])


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_distinct_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 chooses a `distinct`'s plan by trial between two
    indexes (and their intersection), and its line counts what the winner
    examined (8 keys, 8 documents). This server declined a contested plan
    for a `distinct`, and counted none; it now runs the trial through the
    plan cache, as a `find` does, and counts the winner's read."""
    got = _both(rust_mongo, mongod_rs, lambda d: d.g.distinct("a", {"a": 1, "b": 2}), _two_indexes)
    answers = {s: _counts(_line(lines, "distinct")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


def _scattered(db: Any) -> None:
    """Thirty points on a slanted line, under a `2d` index."""
    db.g.create_index([("p", "2d")])
    db.g.insert_many([{"_id": i, "p": [i * 1.7 - 8, i * 0.9 - 4]} for i in range(30)])


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("centre", [[0.5, 2.3], [40, -40]])
def test_a_near_read_counts_the_estimators_last_scan(
    rust_mongo: Any, mongod_rs: Any, centre: list
) -> None:
    """A `$near` centre holding no point takes the density estimate several
    levels; mongod 8.2.11's line counts only the last level's scan (13 and
    31 keys, one more than explain), not every level's (this server's first
    attempt counted 32 and 54)."""
    query = {"p": {"$near": centre}}
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.g.find(query).limit(4)), _scattered)
    answers = {s: _counts(_line(lines, "find")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_count_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 chooses a `count`'s plan by trial between two indexes,
    and its line counts what the winner examined (8 keys, 8 documents).
    This server declined a contested plan for a `count`, and counted none;
    it now tries the candidates through the plan cache, as a `distinct`
    does, and counts the winner's read."""
    got = _both(
        rust_mongo,
        mongod_rs,
        lambda d: d.command("count", "g", query={"a": 1, "b": 2}),
        _two_indexes,
    )
    answers = {s: _counts(_line(lines, "count")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_limited_group_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 chooses by trial between two indexes for an `aggregate`
    that groups what a `$match` and a `$limit` read, and its line counts what
    the winner examined. This server declined a contested plan there, and
    counted none; it now tries it through the plan cache, bounded by the
    limit."""
    got = _both(
        rust_mongo,
        mongod_rs,
        lambda d: list(
            d.g.aggregate(
                [
                    {"$match": {"a": 1, "b": 2}},
                    {"$limit": 3},
                    {"$group": {"_id": "$a", "n": {"$sum": 1}}},
                ]
            )
        ),
        _two_indexes,
    )
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


def _many_matches(db: Any) -> None:
    """Four hundred documents under two single-field indexes, twenty of them
    matching `{a: 1, b: 2}`: a limit of three ends the trial early."""
    db.g.create_index("a")
    db.g.create_index("b")
    db.g.insert_many([{"_id": i, "a": i % 4, "b": i % 5} for i in range(400)])


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "front",
    [[{"$limit": 3}], [{"$skip": 2}, {"$limit": 3}], [{"$skip": 4}]],
    ids=["limit", "skip-limit", "skip"],
)
def test_a_contested_bounded_group_counts_its_trial(
    rust_mongo: Any, mongod_rs: Any, front: list[dict[str, Any]]
) -> None:
    """Where the limit stops mongod 8.2.11's trial before the winner runs out,
    an `aggregate` that groups what a `$match` and a `$skip` / `$limit` read
    counts what the winner examined to that bound, as mongod's line does."""
    pipeline = [{"$match": {"a": 1, "b": 2}}, *front, {"$group": {"_id": "$a", "n": {"$sum": 1}}}]
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.g.aggregate(pipeline)), _many_matches)
    answers = {s: _counts(_line(lines, "aggregate")) for s, (lines, _) in got.items()}
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


_CONTESTED_WRITES = {
    "update_many": (lambda d: d.g.update_many({"a": 1, "b": 2}, {"$set": {"q": 1}}), "update"),
    "delete_many": (lambda d: d.g.delete_many({"a": 1, "b": 2}), "remove"),
    "update_many-range": (
        lambda d: d.g.update_many({"a": 1, "b": {"$gt": 2}}, {"$set": {"q": 1}}),
        "update",
    ),
}


def _write_counts(rust_mongo: Any, mongod_rs: Any, op: Any, kind: str) -> dict:
    got = _both(rust_mongo, mongod_rs, op, _many_matches)
    return {
        s: _counts(next(a for _, a in lines if a.get("type") == kind))
        for s, (lines, _) in got.items()
    }


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("write", list(_CONTESTED_WRITES))
def test_a_contested_update_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, write: str
) -> None:
    """mongod 8.2.11 chooses a write of many's plan by trial between two
    indexes, and its WRITE line counts what the winner examined (80 keys
    over 400 documents, measured 2026-11-29). This server's line counted
    none where an index intersection was among the candidates; its trial
    now runs the filters itself, the intersection included."""
    op, kind = _CONTESTED_WRITES[write]
    answers = _write_counts(rust_mongo, mongod_rs, op, kind)
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_write_of_one_counts_its_trial(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's WRITE line for a contested `update_one` counts the
    trial's 100 keys and documents: its winner ran on to the end of the
    trial before the write took its first document (measured 2026-11-29).
    This server's counted the 3 its winner read to the first match."""
    answers = _write_counts(
        rust_mongo,
        mongod_rs,
        lambda d: d.g.update_one({"a": 1, "b": {"$gt": 2}}, {"$set": {"q": 1}}),
        "update",
    )
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


_ONE = {
    "range": {"a": 1, "b": {"$gt": 2}},
    "intersection": {"a": 1, "b": 2},
    "wide": {"a": {"$gte": 0}, "b": {"$gte": 0}},
    "no-match": {"a": {"$gt": 0}, "b": {"$gt": 9}},
    "or": {"$or": [{"a": 1, "b": {"$gt": 2}}, {"a": 2, "b": {"$gt": 3}}]},
}

_WRITES_OF_ONE = {
    "update": lambda d, q: d.g.update_one(q, {"$set": {"q": 1}}),
    "delete": lambda d, q: d.g.delete_one(q),
    "findAndModify": lambda d, q: d.g.find_one_and_update(q, {"$set": {"q": 1}}),
    "findAndModify-remove": lambda d, q: d.g.find_one_and_delete(q),
}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("query", list(_ONE))
@pytest.mark.parametrize("write", list(_WRITES_OF_ONE))
def test_a_contested_write_of_one_runs_as_its_trial(
    rust_mongo: Any, mongod_rs: Any, write: str, query: str
) -> None:
    """mongod 8.2.11's profile entry for a contested write of one, run four
    times (the last two through the plan cache, under a CACHED_PLAN): the
    read's stages did the trial's works, the write's only what came after
    it, and a rooted `$or` keeps nothing of its trials (measured
    2026-11-30)."""
    _same_runs(
        rust_mongo,
        mongod_rs,
        lambda d: [_WRITES_OF_ONE[write](d, _ONE[query]) for _ in range(4)],
        4,
    )


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_upsert_works_its_ended_plan_again(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 works the plan an upsert's trial ran out once more (the
    FETCH works twice), where a write that inserts nothing does not."""
    query = {"a": 1, "b": {"$gt": 9}}
    _same_runs(
        rust_mongo,
        mongod_rs,
        lambda d: d.g.update_one(query, {"$set": {"q": 1}}, upsert=True),
        1,
    )


def _same_runs(rust_mongo: Any, mongod_rs: Any, op: Any, runs: int) -> None:
    # Each stage's saveState / restoreState is compared, so time-based
    # yields are off on both servers: on a loaded CI runner, mongod 8.2.12
    # yielded once in a 400-document update_many (saveState 1, where an
    # unloaded run has 0; PR #3305, 2026-11-30). A batched delete's time
    # target is off for the same reason (`no_timed_batches`).
    with (
        no_timed_yields(rust_mongo),
        no_timed_yields(mongod_rs),
        no_timed_batches(rust_mongo),
        no_timed_batches(mongod_rs),
    ):
        got = _both(rust_mongo, mongod_rs, op, _many_matches)
    answers = {
        s: [
            (e.get("keysExamined"), e.get("docsExamined"), _timeless(e.get("execStats")))
            for e in entries
        ]
        for s, (_, entries) in got.items()
    }
    assert len(answers["mongod"]) == runs
    assert all(stats for _, _, stats in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_sorted_update_counts_what_it_examined(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's WRITE line for a contested update under a sort counts
    what the winner examined (7 keys and documents, walking `_id` back to
    the first match, measured 2026-11-30). This server's had no counts."""
    update = {
        "q": {"a": 1, "b": {"$gt": 2}},
        "u": {"$set": {"q": 1}},
        "sort": {"_id": -1},
    }
    answers = _write_counts(
        rust_mongo,
        mongod_rs,
        lambda d: d.command({"update": "g", "updates": [update]}),
        "update",
    )
    assert answers["mongod"].get("keysExamined")
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_write_of_many_works_past_its_trial(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's UPDATE over a contested plan works once per result its
    trial buffered (40, measured 2026-11-30). This server's counted the works
    of the trial too (101)."""
    got = _both(
        rust_mongo,
        mongod_rs,
        lambda d: d.g.update_many({"a": 1, "b": {"$gt": 2}}, {"$set": {"q": 1}}),
        _many_matches,
    )
    works = {
        s: [(e.get("execStats") or {}).get("works") for e in entries]
        for s, (_, entries) in got.items()
    }
    assert works["mongod"] and all(works["mongod"])
    assert works["rust"] == works["mongod"]


_WRITES_OF_MANY = {
    "update": lambda d, q: d.g.update_many(q, {"$set": {"q": 1}}),
    "update-upsert": lambda d, q: d.g.update_many(q, {"$set": {"q": 1}}, upsert=True),
    "delete": lambda d, q: d.g.delete_many(q),
}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("query", list(_ONE))
@pytest.mark.parametrize("write", list(_WRITES_OF_MANY))
def test_a_contested_write_of_many_runs_as_its_trial(
    rust_mongo: Any, mongod_rs: Any, write: str, query: str
) -> None:
    """mongod 8.2.11's profile entry for a contested write of many, run four
    times (the later ones through the plan cache): the write's works are not
    its trial's, a batched delete works a plan its trial ran out once more,
    and an upsert only when nothing matched (measured 2026-11-30). This
    server's write counted its trial's works and showed no CACHED_PLAN."""
    _same_runs(
        rust_mongo,
        mongod_rs,
        lambda d: [_WRITES_OF_MANY[write](d, _ONE[query]) for _ in range(4)],
        4,
    )


def _sorted_update(d: Any, q: dict, sort: dict, **more: Any) -> None:
    update = {"q": q, "u": {"$set": {"q": 1}}, "sort": sort, **more}
    d.command({"update": "g", "updates": [update]})


_SORTED_WRITES = {
    "update": _sorted_update,
    "update-upsert": lambda d, q, s: _sorted_update(d, q, s, upsert=True),
    "findAndModify": lambda d, q, s: d.g.find_one_and_update(
        q, {"$set": {"q": 1}}, sort=list(s.items())
    ),
    "findAndModify-remove": lambda d, q, s: d.g.find_one_and_delete(q, sort=list(s.items())),
}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    ("query", "sort"),
    [
        (q, s)
        for q in _ONE
        for s in ("_id", "b", "c")
        # A SORT_MERGE under an `$or` counts no duplicates tested (RM-913,
        # `test_a_sort_merge_of_an_or_tests_for_duplicates`).
        if (q, s) != ("or", "b")
    ],
)
@pytest.mark.parametrize("write", list(_SORTED_WRITES))
def test_a_contested_sorted_write_runs_as_its_trial(
    rust_mongo: Any, mongod_rs: Any, write: str, query: str, sort: str
) -> None:
    """mongod 8.2.11's profile entry for a contested write under a sort, run
    four times (the later ones through the plan cache): its trial asks for
    one result, and a rooted `$or`'s SORT is the write's too (`type:
    default`; measured 2026-11-30). This server's had no counts or stages."""
    by = {sort: -1 if sort == "_id" else 1}
    _same_runs(
        rust_mongo,
        mongod_rs,
        lambda d: [_SORTED_WRITES[write](d, _ONE[query], by) for _ in range(4)],
        4,
    )


def _same_line_counts(rust_mongo: Any, mongod_rs: Any, op: Any, setup: Any) -> None:
    got = _both(rust_mongo, mongod_rs, op, setup)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("write", list(_WRITES_OF_ONE) + ["update-many", "delete-many"])
def test_a_contested_expr_write_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, write: str
) -> None:
    """mongod 8.2.11 counts 100 keys and documents for an unsorted contested
    write whose filter holds an `$expr` (measured 2026-11-30). This server
    counted none, until its trial's filters were given the variables."""
    op = {
        **_WRITES_OF_ONE,
        "update-many": _WRITES_OF_MANY["update"],
        "delete-many": _WRITES_OF_MANY["delete"],
    }[write]
    query = {"a": 1, "b": {"$gt": 2}, "$expr": {"$gt": ["$b", 0]}}
    _same_line_counts(rust_mongo, mongod_rs, lambda d: op(d, query), _many_matches)


_SERIES_FILTERS: dict[str, dict] = {
    "point": {"m": 1},
    "range": {"m": {"$gte": 2}},
    "points": {"m": {"$in": [1, 3]}},
    "or": {"$or": [{"m": 1}, {"m": 3}]},
    "ne": {"m": {"$ne": 2}},
    "key filter": {"m": {"$mod": [2, 0]}},
    "time": {"m": 1, "t": {"$lt": datetime.datetime(2024, 1, 1, 0, 2)}},
    "none": {"m": 9},
}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("query", list(_SERIES_FILTERS))
@pytest.mark.parametrize("hint", ["m_1_t_1", {"$natural": 1}], ids=["index", "natural"])
def test_a_hinted_time_series_read_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, hint: Any, query: str
) -> None:
    """mongod 8.2.11 reads one of five buckets through the hinted index (one
    key, one document), and all five under `$natural` with no key (measured
    2026-11-30). This server counted five of each for both, until the
    planner bounded the hinted scan, its own filter was checked before a
    bucket was fetched, and no key past one run of keys was counted."""
    _same_line_counts(
        rust_mongo,
        mongod_rs,
        lambda d: d.command({"find": "ts", "filter": _SERIES_FILTERS[query], "hint": hint}),
        _series,
    )


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("query", list(_SERIES_FILTERS))
def test_a_hinted_time_series_group_counts_what_sbe_examined(
    rust_mongo: Any, mongod_rs: Any, query: str
) -> None:
    """mongod 8.2.11's slot-based engine seeks each point of a hinted scan
    on its own: two keys for `m` in `[1, 3]`, where the classic engine
    examines four (measured 2026-11-30). This server counted all five."""
    pipeline = [
        {"$match": _SERIES_FILTERS[query]},
        {"$group": {"_id": "$m", "s": {"$sum": "$v"}}},
    ]
    _same_line_counts(
        rust_mongo,
        mongod_rs,
        lambda d: list(d.ts.aggregate(pipeline, hint="m_1_t_1")),
        _series,
    )


@pytest.mark.backlog_fixed("RM-363")
def test_a_natural_hint_under_a_collation_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 counts all five buckets and no key (measured
    2026-11-30). This server read the collection whole and counted none."""
    _same_line_counts(
        rust_mongo,
        mongod_rs,
        lambda d: d.command(
            {
                "find": "ts",
                "filter": {"m": 1},
                "hint": {"$natural": 1},
                "collation": {"locale": "en"},
            }
        ),
        _series,
    )


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "group",
    [
        {"_id": "$m", "s": {"$sum": "$v"}},
        {"_id": "$v", "s": {"$sum": "$v"}},
        {"_id": None, "a": {"$min": "$v"}},
        {"_id": "$m", "a": {"$push": "$v"}},
        {"_id": {"a": "$m", "b": "$v"}, "s": {"$sum": "$v"}},
        {"_id": "$v"},
    ],
    ids=["meta", "measurement", "constant", "push", "compound", "no accumulator"],
)
def test_a_time_series_group_of_measurements_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, group: dict
) -> None:
    """mongod 8.2.11 counts the five buckets a `$group` over the measurements
    read (measured 2026-11-30). This server read the collection whole, and
    counted none, until that `$group` read the buckets through its cursor."""
    _same_line_counts(
        rust_mongo,
        mongod_rs,
        lambda d: list(d.ts.aggregate([{"$group": group}])),
        _series,
    )


@pytest.mark.backlog_fixed("RM-363")
def test_a_contested_expr_write_of_one_takes_the_same_document(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 updates document 5 for an `$or` whose branch's `$expr`
    reads a `let` variable (measured 2026-11-30). This server updated 3: its
    trial had no variables, so no `$expr` matched."""
    chosen = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client[fresh("expr_let")]
        try:
            db.g.create_index("a")
            db.g.create_index("b")
            db.g.insert_many([{"_id": i, "a": 1 if i % 2 else 2, "b": i % 10} for i in range(1000)])
            first = {"a": 1, "b": {"$gt": 2}, "$expr": {"$gt": ["$b", "$$lim"]}}
            q = {"$or": [first, {"b": 3, "a": 1}]}
            update = {"q": q, "u": {"$set": {"q": 1}}}
            db.command({"update": "g", "updates": [update], "let": {"lim": 4}})
            chosen[server] = [d["_id"] for d in db.g.find({"q": 1})]
        finally:
            client.drop_database(db.name)
    assert chosen["mongod"] == [5]
    assert chosen["rust"] == chosen["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$group": {"_id": "$m"}}],
        [{"$match": {"m": {"$gte": 2}}}, {"$group": {"_id": "$m"}}],
        [{"$sort": {"m": 1, "t": -1}}, {"$group": {"_id": "$m", "a": {"$first": "$v"}}}],
        [{"$set": {"w": 1}}, {"$group": {"_id": "$w", "s": {"$sum": "$v"}}}],
        [{"$project": {"v": 1}}, {"$group": {"_id": "$v", "s": {"$sum": "$v"}}}],
        [{"$limit": 7}, {"$group": {"_id": None, "s": {"$sum": "$v"}}}],
        [
            {"$group": {"_id": "$m", "s": {"$sum": "$v"}}},
            {"$group": {"_id": None, "n": {"$sum": "$s"}}},
        ],
    ],
    ids=["distinct", "bounded distinct", "sort", "set", "project", "limit", "group"],
)
def test_a_time_series_group_beside_other_stages_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod 8.2.11 counts five buckets, or for a `$group` of no
    accumulator on the meta field the keys of its DISTINCT_SCAN and no
    document (five, and three for `m >= 2`; measured 2026-11-30). This
    server counted none, and three documents for the bounded one."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"][0]
    assert answers["rust"] == answers["mongod"]


def _many_series(db: Any) -> None:
    """900 measurements in 300 series: 300 buckets."""
    db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
    base = datetime.datetime(2024, 1, 1)
    db.ts.insert_many(
        [{"t": base + datetime.timedelta(seconds=i), "m": i % 300, "v": i} for i in range(900)]
    )


_TOTAL = {"$group": {"_id": None, "s": {"$sum": "$v"}}}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$group": {"_id": "$m"}}],
        [{"$match": {"m": {"$in": [1, 3]}}}, {"$group": {"_id": {"x": "$m"}}}],
        [{"$group": {"_id": "$m"}}, {"$limit": 2}],
        [{"$group": {"_id": "$m"}}, {"$count": "n"}],
        [{"$limit": 100}, _TOTAL],
        [{"$match": {"m": {"$gte": 2}}}, {"$limit": 7}, _TOTAL],
        [{"$set": {"w": 1}}, {"$limit": 7}, _TOTAL],
        [{"$skip": 150}, {"$limit": 7}, _TOTAL],
        [{"$limit": 9}, {"$sort": {"t": 1}}, _TOTAL],
        [{"$sort": {"v": 1}}, {"$limit": 9}, _TOTAL],
        [{"$limit": 7}, {"$count": "n"}],
        [{"$sort": {"m": 1}}, {"$group": {"_id": "$m", "s": {"$sum": "$v"}}}],
        [{"$sort": {"m": -1}}, {"$group": {"_id": "$m", "s": {"$sum": "$v"}}}],
        [
            {"$match": {"m": {"$lt": 50}}},
            {"$sort": {"m": 1}},
            {"$group": {"_id": "$m", "s": {"$sum": "$v"}}},
        ],
        [{"$sort": {"m": 1}}, _TOTAL],
        [{"$sort": {"m": 1}}, {"$limit": 5}, _TOTAL],
        [
            {"$match": {"v": {"$gt": 5}}},
            {"$sort": {"m": 1}},
            {"$group": {"_id": "$m", "s": {"$sum": "$v"}}},
        ],
        [{"$group": {"_id": "$m.x"}}],
    ],
    ids=str,
)
def test_a_time_series_group_reads_as_many_buckets_as_mongod(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod 8.2.11 over 300 buckets: a DISTINCT_SCAN fills buffers of 32,
    64 and 128 keys, and a `$limit` before the `$group` ends the read (100
    buckets, 7, 32, 96; measured 2026-11-30). After a `$sort` on the meta
    field alone it reads the buckets through their default index, one key
    and one bucket for each it reaches, and sorts nothing (300, 50 under
    `{m: {$lt: 50}}`, 5 under a `$limit: 5`; measured 2026-12-07). After a
    `$match` on measurements the sort stays above the unpacking: a COLLSCAN
    of the 300 buckets and a SORT. A `$group` with no accumulator on a path
    in the meta field is no DISTINCT_SCAN: a COLLSCAN of the 300 buckets.
    This server counted none."""
    _same_line_counts(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"t": 1}}, {"$limit": 9}, _TOTAL],
        [{"$sort": {"t": -1}}, {"$limit": 9}, _TOTAL],
        [{"$sort": {"t": 1}}, {"$limit": 9}, {"$count": "n"}],
        [{"$sort": {"t": 1}}, {"$limit": 150}, _TOTAL],
        [{"$sort": {"t": 1}}, {"$limit": 9}, {"$set": {"z": 1}}, _TOTAL],
        [{"$sort": {"m": 1}}, {"$group": {"_id": "$m"}}],
        [{"$sort": {"m": -1}}, {"$group": {"_id": "$m"}}],
        [{"$sort": {"m": -1}}, {"$group": {"_id": "$m"}}, {"$limit": 3}],
        [{"$project": {"m": 1}}, {"$group": {"_id": "$m"}}],
        [{"$project": {"m": 1, "v": 1}}, {"$group": {"_id": "$m"}}],
        [{"$sort": {"m": 1}}, {"$project": {"m": 1}}, {"$group": {"_id": "$m"}}],
        [{"$match": {"m": {"$lt": 50}}}, {"$sort": {"m": 1}}, {"$group": {"_id": "$m"}}],
        [{"$set": {"w": "$m"}}, {"$match": {"w": {"$gte": 2}}}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_read_another_way_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod 8.2.11 reads these through the default index (a `$sort` on the
    meta field and an inclusion `$project` that keeps it ahead of a `$group`
    on it are a DISTINCT_SCAN of 224 keys in the first batch over 300
    buckets), a bounded sort (96 of 300 buckets for `{$sort: {t: 1}},
    {$limit: 9}` ahead of a `$group`) or a `$match` that moved before the
    `$set` renaming its field (298 keys and documents), and counts it
    (measured 2026-11-30 and 2026-12-13). The answers are the same too."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]
    results = {}
    for name, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client[fresh("ts_answer")]
        try:
            _many_series(db)
            results[name] = sorted(map(str, db.ts.aggregate(pipeline)))
        finally:
            client.drop_database(db.name)
    assert results["rust"] == results["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize("limit", [1, 7, 31, 33, 100, 300])
@pytest.mark.parametrize(
    "match",
    [{"v": {"$gte": 0}}, {"v": {"$lt": 600}}, {"v": {"$gte": 300}}, {"v": {"$gte": 600}}],
    ids=["all", "two a bucket", "two a bucket, bounded", "one a bucket"],
)
def test_a_time_series_group_after_a_match_on_measurements_and_a_limit_counts_what_it_examined(
    rust_mongo: Any, mongod_rs: Any, match: dict, limit: int
) -> None:
    """mongod 8.2.11 keeps a `$limit` after a `$match` on measurements above
    the unpacking, and its cursor stage buffers the rows the slot-based plan
    of the buckets passes: 32, then 64, 128, ... (measured 2026-12-14: 11 of
    300 buckets of 3 rows for 32 rows whatever the limit up to 31, 32 for 96
    after it, 16 buckets of 2 rows, 32 of 1). The plan reads a bucket at a
    time and hands the rest of one over in the next buffer. This server
    counted none. (`{v: {$gte: 2}}` is not here: the buckets of `v` 0 and 1
    are the first 11 of the 300 or not by the order mongod's insert made
    them in, 11 or 12 buckets, and that order is its hash table's, a
    different one on each run.)"""
    pipeline = [{"$match": match}, {"$limit": limit}, _TOTAL]
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


_LT = {"$match": {"v": {"$lt": 600}}}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"v": {"$gte": 10000}}}, {"$limit": 7}, _TOTAL],
        [_LT, {"$limit": 7}, {"$count": "n"}],
        [{"$match": {"v": {"$in": [1, 2, 3, 301, 302, 303]}}}, {"$limit": 4}, _TOTAL],
        [{"$match": {"$or": [{"v": {"$lt": 600}}, {"v": {"$gte": 900}}]}}, {"$limit": 7}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_other_stages(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """The same read (RM-363) for other filters and a `$count`."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"v": {"$lt": 600}, "m": {"$gte": 100}}}, {"$limit": 7}, _TOTAL],
        [{"$match": {"m": {"$gte": 100}}}, _LT, {"$limit": 7}, _TOTAL],
        [_LT, {"$limit": 7}, {"$set": {"w": 1}}, _TOTAL],
        [_LT, {"$limit": 7}, {"$group": {"_id": "$m"}}],
        [_LT, {"$limit": 70}, {"$limit": 7}, _TOTAL],
        [_LT, {"$match": {"v": {"$gte": 0}}}, {"$limit": 7}, _TOTAL],
        [_LT, {"$limit": 7}, {"$sort": {"v": 1}}, _TOTAL],
        [_LT, {"$limit": 7}, {"$sort": {"v": 1}}],
        [_LT, {"$limit": 7}, {"$sort": {"t": 1}}],
        [_LT, {"$limit": 200}, {"$sort": {"v": 1}}],
        [{"$match": {"m": {"$gte": 100}}}, _LT, {"$limit": 7}, {"$sort": {"v": 1}}],
        [{"$match": {"m": {"$gte": 100}}}, _LT, {"$limit": 7}, {"$sort": {"m": 1}}, _TOTAL],
        [_LT, {"$limit": 7}, {"$sort": {"m": -1}}, _TOTAL],
        [_LT, {"$limit": 70}, {"$limit": 40}, {"$limit": 7}, _TOTAL],
        [{"$match": {"m": {"$gte": 100}}}, _LT, {"$limit": 7}, {"$group": {"_id": "$m"}}],
    ],
    ids=str,
)
def test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_more_stages(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """The rows read (RM-363) beside what the first version does not take:
    mongod 8.2.11 reads 16 of 300 buckets of 2 rows for a buffer of 32 rows
    (measured 2026-12-14) with a `$match` on the meta field beside or ahead
    of the measurements' (16 keys over the default index too), a `$set`, a
    `$group` with no accumulator, two `$limit`s (merged to the smaller) or two
    `$match`es (merged), and a `$sort` after the `$limit`, with a `$group`
    or none (32 buckets in the classic engine's buffer without the `$group`,
    16 with it). This server declined the first seven and counted the eighth
    300."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 70}, _TOTAL],
        [_LT, {"$sort": {"m": 1}}, {"$limit": 7}, _TOTAL],
        [_LT, {"$sort": {"m": -1}}, {"$limit": 7}, _TOTAL],
        [_LT, {"$sort": {"v": 1}}, {"$limit": 7}, _TOTAL],
        [_LT, {"$limit": 7}, {"$skip": 2}, _TOTAL],
        [_LT, {"$limit": 7}, {"$skip": 40}, _TOTAL],
        [_LT, {"$skip": 40}, {"$limit": 7}, _TOTAL],
        [_LT, {"$skip": 2}, {"$limit": 7}, {"$sort": {"v": 1}}, _TOTAL],
        [_LT, {"$limit": 7}, {"$sort": {"t": 1}}, _TOTAL],
        [_LT, {"$limit": 7}, {"$set": {"v": 1}}, {"$match": {"v": 1}}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_stages_of_their_own(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """The rows read (RM-363) beside the shapes the stages above leave:
    mongod 8.2.11 reads 16 of 300 buckets after a `$sort` on `m` ahead of the
    `$match` (the buckets' default index in order, then the rows' buffer;
    48 for a `$limit` of 70), 300 for a `$sort` on `m` or `v` between the
    `$match` and the `$limit` (a blocking sort over every bucket), 16 beside
    a `$skip` (swapped behind the `$limit`: `[$skip 2, $limit 7]` is `[$limit
    9, $skip 2]`; 48 for 40) and a `$match` on a field a `$set` wrote, and
    32 beside a `$sort` on `t` behind the `$limit` ahead of a `$group` (the
    classic engine's buffer; measured 2026-12-14). This server counted the
    first 7, a wrong count, and declined the rest."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"t": 1}}, _LT, {"$limit": 7}, _TOTAL],
        [_LT, {"$sort": {"t": 1}}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"t": 1}}, _LT, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, _TOTAL],
        [
            {"$sort": {"m": 1}},
            {"$match": {"m": {"$lt": 100}, "v": {"$lt": 600}}},
            {"$limit": 7},
            _TOTAL,
        ],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$project": {"v": 1}}],
        [
            {"$sort": {"m": 1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"m": {"$lt": 50}}]}},
            {"$limit": 7},
        ],
    ],
    ids=str,
)
def test_a_time_series_read_it_does_not_model_prints_no_count_rather_than_a_wrong_one(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """Where this server does not read the buckets as mongod's plan does, its
    line carries no `docsExamined`: a `$sort` on `t` beside a `$match` on
    measurements (a bounded sort, 96 of 300 buckets) and a `$sort` on `m`
    ahead of one beside no `$limit` (an index scan of every bucket) or the
    index's own bounds (32, 300, 16). It printed 300 for the first,
    7 for the second and 7 for the third (measured 2026-12-14), none of which
    mongod reads."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    for ours in answers["rust"]:
        assert "docsExamined" not in ours or ours in answers["mongod"], answers


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"t": 1}}, _LT, {"$limit": 7}, _TOTAL],
        [{"$sort": {"t": 1}}, {"$match": {"v": {"$lt": 300}}}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"t": 1}}, {"$match": {"v": {"$gte": 300}}}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"t": 1}}, _LT, {"$limit": 7}],
        [{"$sort": {"t": 1}}, _LT, {"$limit": 50}, _TOTAL],
        [{"$sort": {"t": 1}}, _LT, _TOTAL],
        [{"$sort": {"t": 1}}, _LT, {"$limit": 7}, {"$set": {"z": 1}}, _TOTAL],
        [{"$sort": {"t": 1}}, {"$match": {"v": {"$mod": [2, 0]}}}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"t": -1}}, _LT, {"$limit": 7}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_after_a_match_on_measurements_and_a_limit_beside_a_sort_on_time(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """The rows read (RM-363) after a `$sort` on `t` ahead of the `$match`:
    mongod 8.2.11 moves the `$match` ahead of the sort and reads the buckets
    through `$_internalBoundedSort`, the match the unpacking stage's own
    `eventFilter` ahead of the sorter: 96 of 300 buckets for a `$limit` of 7
    or 50, all 300 when the rows that match come late (`v >= 300`), with no
    `$limit`, or reading backward (measured 2026-12-15). This server printed
    no count."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 1}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 33}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 100}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 300}],
        [{"$sort": {"m": 1}}, _LT],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 600}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 10000}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 10000}}}],
        [{"$sort": {"m": 1}}, _LT, {"$set": {"z": 1}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$skip": 3}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$match": {"v": {"$gt": 100}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$group": {"_id": "$v"}}],
        [{"$sort": {"m": 1}}, _LT, {"$set": {"z": 1}}, _TOTAL],
        [{"$sort": {"m": -1}}, _LT, {"$limit": 7}],
        [{"$sort": {"m": -1}}, _LT],
        [{"$sort": {"m": -1}}, _LT, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": -1}}, _LT, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_read_beside_a_sort_on_meta_and_a_match_counts_its_buckets(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """The buckets read (RM-363) after a `$sort` on the meta field ahead of a
    `$match` on measurements. mongod 8.2.11 pushes the sort into the cursor
    over the buckets, through the default index in order or backward, and the
    `$match` is the unpacking stage's own filter: with no `$group` the classic
    cursor stage fills buffers of 32, 64, 128 buckets and the stages behind it
    pull what they need (32 of 300 for a `$limit` of 7, 96 for 100, 300 for the
    whole result, a first batch of 101 documents 96), and a `$group` with no
    `$limit` reads every bucket (300; measured 2026-12-16). This server
    counted none."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}],
        [{"$sort": {"m": -1}}, {"$project": {"v": 1}}],
        [{"$sort": {"m": 1}}, {"$project": {"m": 1}}],
        [{"$sort": {"m": 1}}, {"$project": {"m": 1, "v": 1}}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 0}}],
        [{"$sort": {"m": 1}}, {"$project": {"z": {"$add": ["$v", 1]}}}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}, {"$set": {"z": 1}}],
        [{"$sort": {"m": 1}}, {"$set": {"z": 1}}, {"$project": {"v": 1}}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}, {"$skip": 5}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}, {"$limit": 100}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$project": {"v": 1}}],
        [{"$sort": {"m": 1}}, {"$project": {"v": 1}}, _LT],
    ],
    ids=str,
)
def test_a_time_series_sort_on_meta_beside_an_inclusion_project_counts_its_buckets(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """An inclusion `$project` behind a `$sort` on the meta field (RM-363):
    mongod 8.2.11 absorbs it into the unpacking stage
    (`DocumentSourceInternalUnpackBucket::doOptimizeAt`), so with no `$match`
    the cursor stage reads its buffers as `[$sort {m}]` alone does (96 keys
    and buckets for a first batch of 101, 204 more for the rest), and beside
    a `$match` on measurements (moved ahead of the `$project` when it reads
    only what the `$project` keeps) the slot-based engine unpacks a bucket
    at a time (51 for 101 rows of 2 a bucket, 249 for the rest; measured
    2026-12-16). This server read the sort whole (300, 332 beside a `$set`)
    or declined the `$match` and printed 0 for the rest."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("keysExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 50}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 50}}}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 150}}}],
        [{"$sort": {"m": -1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 150}}}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 150}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 150}}}, {"$limit": 70}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$gte": 100}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 10000}, "m": {"$lt": 50}}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 50}}}, {"$count": "n"}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$lt": 600}, "m": {"$lt": 50}}}, _TOTAL],
        [
            {"$sort": {"m": 1}},
            {"$match": {"v": {"$lt": 600}, "m": {"$lt": 50}}},
            {"$project": {"v": 1}},
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"v": {"$lt": 600}, "m": {"$lt": 150}}},
            {"$project": {"v": 1}},
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"v": {"$lt": 600}, "m": {"$lt": 50}}},
            {"$sort": {"v": 1}},
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"v": {"$lt": 600}}},
            {"$match": {"m": {"$lt": 50}}},
            {"$limit": 7},
        ],
        [{"$sort": {"m": 1}}, {"$match": {"m": {"$lt": 50}}}],
        [{"$sort": {"m": 1}}, {"$match": {"m": {"$lt": 150}}}],
    ],
    ids=str,
)
def test_a_time_series_sort_on_meta_beside_a_match_that_names_the_meta_field_counts_its_buckets(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A `$match` that names the meta field and measurements too, behind a
    `$sort` on the meta field (RM-363): mongod 8.2.11 pushes the part on `m`
    into the cursor over the buckets, which reads the default index within
    those bounds (50 keys for `m < 50`, 96 then 54 for `m < 150`), and the
    part on measurements is the unpacking stage's filter, so the classic
    buffers of 32, 64, ... buckets end at the bounds (32 for a `$limit` of
    7; measured 2026-12-16). This server printed no count for the first
    batch and 0 for a `getMore`, and once the read was modelled, 300 for
    bounds it did not give the index."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("keysExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


_PROJ_V = {"$project": {"v": 1}}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 1}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 20}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 70}, _PROJ_V],
        [{"$sort": {"m": -1}}, _LT, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _PROJ_V, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, _PROJ_V, {"$set": {"q": 1}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$set": {"q": 1}}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$skip": 2}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$unset": "t"}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$match": {"v": {"$gte": 2}}}, {"$limit": 7}, _PROJ_V],
        [
            {"$sort": {"m": 1}},
            {"$match": {"m": {"$lt": 50}, "v": {"$lt": 600}}},
            {"$limit": 7},
            _PROJ_V,
        ],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 150}, _PROJ_V],
        # An exclusion `$project` stays in the classic engine's buffers of
        # 32 buckets, and so do a `$set` ahead of the `$limit`.
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$project": {"z": 0}}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 70}, {"$project": {"z": 0}}],
        [{"$sort": {"m": 1}}, _LT, {"$project": {"z": 0}}],
        [{"$sort": {"m": 1}}, _LT, {"$unset": "z"}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$set": {"q": 1}}, {"$limit": 7}, _PROJ_V],
    ],
    ids=str,
)
@pytest.mark.parametrize("batch", [None, 10], ids=["default batch", "batch of 10"])
def test_a_time_series_sort_on_meta_beside_a_limit_and_a_project_reads_its_rows_in_buffers(
    rust_mongo: Any, mongod_rs: Any, pipeline: list, batch: int | None
) -> None:
    """The rows read (RM-363) behind a `$sort` on `m`, a `$match` on
    measurements, a `$limit` and an inclusion `$project`: mongod 8.2.11 runs
    the unpacking, the `$match` and the `$project` in the slot-based engine
    under a cursor stage whose buffers hold 32 rows and then twice as many,
    and the `$limit` is classic over them, so a `$limit` of 7 over 2 passing
    rows a bucket reads 16 of 300 buckets (48 for 70, 112 for a first batch
    of 101; measured 2026-12-16), and prints no `hasSortStage` as the sort
    is the index's. This server declined the read, printed no count and
    `hasSortStage` (the generic read sorted what mongod's index gives in
    order), and `COLLSCAN` for the plan. An exclusion `$project` is not
    the slot-based engine's: buffers of 32 buckets."""
    kwargs = {} if batch is None else {"batchSize": batch}
    got = _both(
        rust_mongo,
        mongod_rs,
        lambda d: list(d.ts.aggregate(pipeline, **kwargs)),
        _many_series,
    )
    answers = {
        s: [{**_counts(a), "plan": a.get("planSummary")} for _, a in lines]
        for s, (lines, _) in got.items()
    }
    assert any("docsExamined" in a for a in answers["mongod"])
    assert not any("hasSortStage" in a for a in answers["mongod"])
    # The set ahead of the limit reads rows by mongod's classic buffers
    # (not modelled): no count, never a wrong one.
    if pipeline[2:4] == [{"$set": {"q": 1}}, {"$limit": 7}]:
        for ours in answers["rust"]:
            assert "docsExamined" not in ours or ours in answers["mongod"], answers
        return
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [
            {"$sort": {"m": 1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"m": {"$lt": 50}}]}},
            {"$limit": 7},
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"m": {"$lt": 50}}]}},
            {"$limit": 7},
            _PROJ_V,
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"m": {"$lt": 50}}]}},
            {"$limit": 7},
            _TOTAL,
        ],
        [
            {"$sort": {"m": -1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"m": {"$lt": 50}}]}},
            {"$limit": 70},
        ],
        [
            {"$sort": {"m": -1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"m": {"$gte": 250}}]}},
            {"$limit": 7},
            _PROJ_V,
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"$or": [{"v": {"$gte": 10000}}, {"m": {"$lt": 50}}]}},
            {"$limit": 7},
        ],
        [
            {"$sort": {"m": -1}},
            {"$match": {"$or": [{"v": {"$gte": 10000}}, {"m": {"$lt": 50}}]}},
            {"$limit": 7},
            _TOTAL,
        ],
        [
            {"$sort": {"m": 1}},
            {"$match": {"$or": [{"v": {"$lt": 600}}, {"v": {"$gt": 800}}]}},
            {"$limit": 70},
        ],
    ],
    ids=str,
)
def test_a_time_series_sort_on_meta_beside_an_or_of_meta_and_measurements_counts_its_rows(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A `$match` that is an `$or` of the meta field and measurements behind
    a `$sort` on `m` (measured 8.2.11, 2026-12-16: 32 of 300 buckets in the
    classic engine for a `$limit` of 7, 11 in the slot-based engine, which
    the `$project` or `$group` behind the `$limit` makes of it: the 33 rows
    of the first 11 buckets, whose `m < 50` passes all three). A descending
    sort reads the default index from its end, where the rows the `$or`
    passes are other ones (16 buckets for the same `$limit`). This server
    printed no count."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("docsExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"v": 1}}],
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"t": 1}}],
        [{"$sort": {"m": -1}}, _LT, {"$sort": {"t": -1}}],
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"v": -1}}],
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"m": 1, "v": 1}}],
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"v": 1}}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"v": 1}}, {"$skip": 3}],
        [{"$sort": {"m": 1}}, _LT, {"$set": {"z": 1}}, {"$sort": {"v": 1}}],
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 10000}}}, {"$sort": {"v": 1}}],
        [{"$sort": {"m": 1}}, {"$sort": {"v": 1}}],
        [{"$sort": {"m": 1}}, {"$sort": {"t": 1}}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$sort": {"v": 1}}],
    ],
    ids=str,
)
def test_a_time_series_second_sort_behind_a_sort_on_meta_reads_the_index_whole(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A `$sort` on `m` that opens a time-series pipeline is pushed below the
    unpacking before a later `$sort` can override it, so the cursor reads the
    default index in order and the second `$sort` blocks on it: mongod 8.2.11
    examines 300 keys and 300 documents of 300 buckets whatever the second
    `$sort` names, its direction, a `$limit` or a `$match` that passes
    nothing behind it, and prints `hasSortStage` even when nothing reached it
    (measured 2026-12-16). This server erased the first `$sort` as it does on
    a plain collection and printed 300 documents and no keys, or 224 and 76
    for a `$sort` on `t`, which it read as a bounded sort."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("keysExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}],
        [{"$sort": {"m": -1}}],
        [{"$sort": {"m": 1}}, {"$set": {"z": 1}}],
        [{"$sort": {"m": 1}}, {"$unset": "v"}],
        [{"$sort": {"m": 1}}, {"$skip": 3}],
        [{"$sort": {"m": 1}}, {"$sort": {"m": -1}}],
        [{"$sort": {"m": 1}}, {"$limit": 7}],
    ],
    ids=str,
)
def test_a_time_series_sort_on_meta_alone_reads_the_buckets_a_buffer_at_a_time(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A time-series `$sort` on `m` with nothing blocking behind it is a read
    of the default index through the cursor stage's buffers of 32, 64, ...
    buckets: mongod 8.2.11 examines 96 keys and buckets for a first batch of
    101 documents and 204 more for the rest (measured 2026-12-16). This
    server read all 300 for the first batch and none for the next."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert any("keysExamined" in a for a in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-934")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$limit": 7}],
        [{"$limit": 40}],
        [{"$limit": 40}, {"$limit": 7}],
        [{"$match": {"m": {"$gte": 2}}}, {"$limit": 7}],
        [{"$limit": 7}, {"$sort": {"v": 1}}],
        [{"$skip": 3}, {"$limit": 7}],
        [{"$match": {"v": {"$gte": 2}}}, {"$limit": 7}],
        [{"$limit": 200}],
    ],
    ids=str,
)
def test_a_time_series_limit_reads_no_more_buckets_than_it(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod 8.2.11 puts a `$limit` that only whole buckets reach below the
    unpacking: 7 of 300 buckets for `{$limit: 7}` (measured 2026-11-30).
    This server read a whole buffer, 32."""
    _same_line_counts(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)


@pytest.mark.backlog_fixed("RM-913")
def test_a_sort_merge_of_an_or_tests_for_duplicates(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's SORT_MERGE of an `$or`'s branches tests each result
    for a duplicate over plain indexes too (35 tested, 5 dropped, measured
    2026-11-30). This server counted none, in `explain` and the profile."""

    def stages(stage: Any) -> Iterator[dict]:
        if isinstance(stage, dict):
            yield stage
            for value in stage.values():
                yield from stages(value)
        elif isinstance(stage, list):
            for value in stage:
                yield from stages(value)

    answers = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        db = client[fresh("sort_merge")]
        try:
            db.g.create_index([("a", 1), ("b", 1)])
            db.g.create_index([("c", 1), ("b", 1)])
            db.g.insert_many([{"_id": i, "a": i % 4, "b": i % 5, "c": i % 3} for i in range(60)])
            find = {"find": "g", "filter": {"$or": [{"a": 1}, {"c": 1}]}, "sort": {"b": 1}}
            out = db.command("explain", find, verbosity="executionStats")
            answers[server] = [
                (s.get("dupsTested"), s.get("dupsDropped"))
                for s in stages(out["executionStats"]["executionStages"])
                if s.get("stage") == "SORT_MERGE"
            ]
        finally:
            client.drop_database(db.name)
    assert answers["mongod"] == [(35, 5)]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-901")
def test_a_write_line_says_how_its_plan_was_chosen(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 puts `fromMultiPlanner` on a contested update's WRITE
    line, not its COMMAND line, and on neither when the plan is a rooted
    `$or`'s (measured 2026-11-30). This server put it on the COMMAND line
    for both until RM-901 was fixed."""
    answers = {}
    for name in ("range", "or"):
        got = _both(
            rust_mongo,
            mongod_rs,
            lambda d, q=_ONE[name]: d.g.update_one(q, {"$set": {"q": 1}}),
            _many_matches,
        )
        answers[name] = {
            s: [(c, attr.get("fromMultiPlanner")) for c, attr in lines]
            for s, (lines, _) in got.items()
        }
    assert ("WRITE", True) in answers["range"]["mongod"]
    for name, a in answers.items():
        assert a["rust"] == a["mongod"], name


@pytest.mark.backlog_fixed("RM-1085")
def test_rust_mongo_does_not_yield_on_the_clock_beside_a_yield_free_mongod(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    """RM-1085: a comparison with `mongod_rs_no_yield` runs this server
    without time-based yields too (`rust_mongo_no_yield_beside_mongods`).
    With mongod's 10 ms period left on here, a collectionless `$lookup`
    aggregate on a loaded runner yielded once and counted a global IS more
    than mongod (run 47556308827)."""
    for client in (rust_mongo, mongod_rs_no_yield):
        got = client.admin.command("getParameter", 1, internalQueryExecYieldPeriodMS=1)
        assert got["internalQueryExecYieldPeriodMS"] == 86_400_000


@pytest.mark.backlog_fixed("RM-1122")
def test_an_upsert_creating_its_collection_reports_idhack(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 reads the `_id` lookup of a `findAndModify` upsert that
    creates its collection by IDHACK (`planSummary: "IDHACK"`, 9 checks); this
    server's line names the express path (`EXPRESS_IXSCAN { _id: 1 }`) though it
    counts IDHACK's checks (measured 2026-12-10)."""
    summaries = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        try:
            with no_timed_yields(client):
                lines, _ = logged(
                    client,
                    is_mongod,
                    seed,
                    lambda d: _no_collection(d).find_one_and_update(
                        {"_id": 1}, {"$set": {"q": 1}}, upsert=True
                    ),
                    keep=frozenset({"findAndModify"}),
                )
        finally:
            while _PLAIN:
                _PLAIN.pop().close()
        summaries[server] = _line(lines, "findAndModify").get("planSummary")
    assert summaries["rust"] == summaries["mongod"]


@pytest.mark.backlog_fixed("RM-355")
def test_a_count_after_cluster_time_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `count` carrying `readConcern.afterClusterTime` (pymongo's causal
    consistency sends it on every read after a session's first command)
    prints 8 interrupt checks and 4 execution admissions on mongod 8.2.11
    (measured 2026-12-11); this server printed no checks and 3 admissions.
    pymongo's `count_documents` is an `aggregate` of a `$match` and a
    `$group`: over an `_id` point query mongod runs it in its classic engine,
    through the cursor stage, which loads the one document taking a global
    lock and a ticket of its own (with or without `afterClusterTime`: 5
    checks and 3 admissions, not 4 and 2). A classic `$group` or `$count`
    with no stage before it was left uncounted here."""
    got = {}
    for server, c, m in (("mongod", mongod_rs, True), ("rust", rust_mongo, False)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=True) as s,
            ):
                fc[d.name].c.find_one({"_id": 1}, session=s)
                fc[d.name].c.count_documents({"_id": 1}, session=s)

        with no_timed_yields(c):
            lines, _ = logged(c, m, seed, op)
        a = lines[-1][1]
        got[server] = (a.get("numInterruptChecks"), a["queues"]["execution"])
    assert got["rust"] == got["mongod"]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"_id": 1}}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
        [{"$match": {"_id": 1}}, {"$group": {"_id": "$y", "n": {"$addToSet": "$x"}}}],
        [{"$match": {"_id": 1}}, {"$count": "n"}],
        [{"$match": {"_id": 99}}, {"$group": {"_id": None, "n": {"$sum": 1}}}],
        [
            {"$match": {"_id": 1}},
            {"$group": {"_id": None, "n": {"$sum": 1}}},
            {"$project": {"n": 1}},
        ],
    ],
    ids=str,
)
def test_a_classic_group_over_an_id_point_query_counts_its_cursor_stage(
    pipeline: list, rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod runs a pipeline led by an `_id` point query in its classic
    engine (nothing is pushed down to SBE), so a `$group` or `$count` right
    behind it reads through the cursor stage like any classic blocking stage
    (measured 8.2.11, 2026-12-11: 5 checks, 3 admissions, global `r` 2)."""
    got = {}
    for server, c, m in (("mongod", mongod_rs, True), ("rust", rust_mongo, False)):
        with no_timed_yields(c):
            lines, _ = logged(c, m, seed, lambda d: list(d.c.aggregate(pipeline)))
        a = [x for _, x in lines if next(iter(x.get("command", {})), "") == "aggregate"][-1]
        got[server] = (
            a.get("numInterruptChecks"),
            a["queues"]["execution"],
            a.get("locks", {}).get("Global"),
        )
    assert got["rust"] == got["mongod"]
    assert got["mongod"][0] == 5


def _seed_with_foreign(db: Any) -> None:
    seed(db)
    db.f.insert_many([{"_id": i, "x": i % 5} for i in range(8)])


_FOREIGN_LOOKUP = {"from": "f", "localField": "x", "foreignField": "x", "as": "j"}
_BEHIND_AN_ID = {
    "bucket": [{"$bucket": {"groupBy": "$x", "boundaries": [0, 5, 20]}}],
    "bucketAuto": [{"$bucketAuto": {"groupBy": "$x", "buckets": 2}}],
    "sortByCount": [{"$sortByCount": "$y"}],
    "sort then sortByCount": [{"$sort": {"y": 1}}, {"$sortByCount": "$y"}],
    "facet": [{"$facet": {"a": [{"$match": {"y": 1}}], "b": [{"$project": {"x": 1}}]}}],
    "facet over a miss": [{"$facet": {"a": [{"$match": {"y": 1}}]}}],
    "lookup": [{"$lookup": _FOREIGN_LOOKUP}],
    "lookup then unwind": [{"$lookup": _FOREIGN_LOOKUP}, {"$unwind": "$j"}],
    "lookup then project": [{"$lookup": _FOREIGN_LOOKUP}, {"$project": {"j": 1}}],
    "lookup with a pipeline": [
        {
            "$lookup": {
                "from": "f",
                "let": {"v": "$x"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}],
                "as": "j",
            }
        }
    ],
    "lookup over a miss": [{"$lookup": _FOREIGN_LOOKUP}],
}


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("label", list(_BEHIND_AN_ID))
def test_a_classic_stage_behind_an_id_point_query_counts_its_interrupt_checks(
    label: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """The stages mongod runs in its classic engine behind an `_id` point
    query count as any classic stage does, over the cursor stage (measured
    8.2.11, 2026-12-11): `$bucket`, `$bucketAuto` and `$sortByCount` are a
    `$group` (5 checks), a `$facet` ticks its tee buffer, and a `$lookup`
    runs its sub-pipeline for the one document (8, or 9 with an index): the
    `localField` form is the sub-pipeline of one `$match` built from the
    document (`makeMatchStageFromInput`). They printed none."""
    miss = label.endswith("miss")
    pipeline = [{"$match": {"_id": 99 if miss else 1}}, *_BEHIND_AN_ID[label]]
    got = {}
    for server, c, m in (("mongod", mongod_rs, True), ("rust", rust_mongo, False)):
        with no_timed_yields(c):
            lines, _ = logged(c, m, _seed_with_foreign, lambda d: list(d.c.aggregate(pipeline)))
        got[server] = [
            a.get("numInterruptChecks")
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "aggregate"
        ]
    assert got["mongod"] and all(n is not None for n in got["mongod"]), got
    assert got["rust"] == got["mongod"]


_FACET_PIPELINES = {
    "count": [{"$count": "n"}],
    "sort": [{"$sort": {"y": 1}}],
    "group": [{"$group": {"_id": "$y", "n": {"$sum": 1}}}],
    "bucket": [{"$bucket": {"groupBy": "$x", "boundaries": [0, 5, 20], "default": "o"}}],
    "bucketAuto": [{"$bucketAuto": {"groupBy": "$x", "buckets": 2}}],
    "sortByCount": [{"$sortByCount": "$y"}],
    "match then count": [{"$match": {"y": 1}}, {"$count": "n"}],
    "sort then project": [{"$sort": {"y": 1}}, {"$project": {"x": 1}}],
    "group then sort": [{"$group": {"_id": "$y"}}, {"$sort": {"_id": 1}}],
}


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("front", ["nothing", "an _id point query"])
@pytest.mark.parametrize("documents", [1, 12, 100])
@pytest.mark.parametrize("label", list(_FACET_PIPELINES))
def test_a_facet_with_a_blocking_stage_counts_its_interrupt_checks(
    label: str, documents: int, front: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `$facet` whose pipelines hold a blocking stage (`$sort`, `$group`,
    `$count`, `$bucket`, `$bucketAuto`, `$sortByCount`) ticks the one
    checker of the command for every `getNext` of every stage, as its
    pipelines of one-for-one stages and `$match`es do: a blocking stage is
    pulled once for each document it is given and once more for the end, as
    the stage before it passes them on; `$count`, `$bucket` and
    `$sortByCount` are two stages (measured 8.2.11, 2026-12-11)."""

    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i, "y": i % 3, "z": i % 7} for i in range(documents)])
        db.c.create_index("x")

    pipeline = [{"$facet": {"a": _FACET_PIPELINES[label]}}]
    if front != "nothing":
        pipeline.insert(0, {"$match": {"_id": 0}})
    got = {}
    for server, c, m in (("mongod", mongod_rs, True), ("rust", rust_mongo, False)):
        with no_timed_yields(c):
            lines, _ = logged(c, m, setup, lambda d: list(d.c.aggregate(pipeline)))
        got[server] = [
            a.get("numInterruptChecks")
            for _, a in lines
            if next(iter(a.get("command", {})), "") in ("aggregate", "getMore")
        ]
    assert got["mongod"] and all(n is not None for n in got["mongod"]), got
    assert got["rust"] == got["mongod"]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$match": {"_id": 1}}, {"$sort": {"x": 1}}],
        [{"$match": {"_id": 1}}, {"$sort": {"x": -1}}],
        [{"$match": {"_id": 1}}, {"$sort": {"x": 1}}, {"$limit": 3}],
        [{"$match": {"_id": 1}}, {"$sort": {"y": 1}}],
    ],
    ids=str,
)
def test_an_id_point_query_sorted_counts_the_express_executors_one_check(
    pipeline: list, rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod serves a query on one `_id` from its express executor, sorted
    or not: it enumerates no plan, so a sort an index could provide
    (`x_1`) adds no scan to the planner's count (4 on mongod 8.2.11, 2026-12-11;
    this server counted 5, the enumerator's second plan)."""
    got = {}
    for server, c, m in (("mongod", mongod_rs, True), ("rust", rust_mongo, False)):
        with no_timed_yields(c):
            lines, _ = logged(c, m, seed, lambda d: list(d.c.aggregate(pipeline)))
            found, _ = logged(c, m, seed, lambda d: list(d.c.find({"_id": 1}).sort("x", 1)))
        got[server] = (
            [a.get("numInterruptChecks") for _, a in lines],
            [a.get("numInterruptChecks") for _, a in found],
        )
    assert got["rust"] == got["mongod"]
    assert got["mongod"] == ([4], [4])


_TXN_CURSORS = {
    "a find": lambda db, s: list(db.c.find({}, session=s, batch_size=3)),
    "a sorted find": lambda db, s: list(db.c.find({}, session=s, batch_size=3, sort=[("y", 1)])),
    "a limited find": lambda db, s: list(db.c.find({}, session=s, batch_size=3, limit=7)),
    "a pipeline": lambda db, s: list(
        db.c.aggregate([{"$addFields": {"q": 1}}], session=s, batchSize=3)
    ),
    "a sorted pipeline": lambda db, s: list(
        db.c.aggregate([{"$sort": {"y": 1}}, {"$addFields": {"q": 1}}], session=s, batchSize=5)
    ),
    "a match": lambda db, s: list(
        db.c.aggregate([{"$match": {"x": {"$gte": 0}}}], session=s, batchSize=1)
    ),
    "an unwind": lambda db, s: list(db.c.aggregate([{"$unwind": "$x"}], session=s, batchSize=4)),
    "a pipeline after an insert": lambda db, s: (
        db.c.insert_one({"_id": 900}, session=s),
        list(db.c.aggregate([{"$project": {"x": 1}}], session=s, batchSize=5)),
    ),
    "an _id point query": lambda db, s: list(
        db.c.aggregate([{"$match": {"_id": 1}}], session=s, batchSize=1)
    ),
}


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("label", list(_TXN_CURSORS))
def test_a_transactions_get_more_counts_its_interrupt_checks(
    label: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `getMore` inside a transaction counts its checks as a later
    statement does (measured 8.2.11, 2026-12-11): the dispatch, the
    transition lock's two grants and the unit of work's, 6 for each batch
    and 5 for the last, whose read finds no more (a pipeline's as a
    `find`'s). The statement's global lock is held to its end, so the
    cursor stage's buffer loads take it again with no grant. Printed none."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=False) as s,
            ):
                s.start_transaction()
                _TXN_CURSORS[label](fc[d.name], s)
                s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, op, keep=frozenset({"find", "aggregate", "getMore"})
            )
        answers[server] = [
            (next(iter(a["command"])), a.get("numInterruptChecks"), a.get("queues"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") in ("find", "aggregate", "getMore", "insert")
        ]
    assert answers["rust"] == answers["mongod"]
    assert any(name == "getMore" for name, _, _ in answers["mongod"]) or label.endswith("query")
    assert all(checks is not None for _, checks, _ in answers["mongod"])


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize(
    "label",
    [
        "lookup",
        "lookup with a pipeline",
        "union",
        "collStats",
        "indexStats",
        "out",
        "merge",
    ],
)
def test_a_transactions_pipeline_stages_count_their_interrupt_checks(
    label: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A transaction's `$lookup` over a collection counts the plain count
    and the statement's, with one more grant for the foreign collection's
    lock (29 for a `localField` lookup, 31 for the `pipeline` form over
    twelve documents: the first acquisition is a grant, the transaction
    holds it after) on mongod 8.2.11 (measured 2026-12-11). The stages a
    transaction refuses (`$unionWith`, `$collStats`, `$indexStats`, `$out`,
    `$merge`) are refused after the statement's locks, so their lines
    count 27, a `$match`'s 28 without its planning check. This server
    printed none (and 42 for the `pipeline` form)."""
    stage = {
        "lookup": {"$lookup": _FOREIGN_LOOKUP},
        "lookup with a pipeline": {
            "$lookup": {
                "from": "f",
                "let": {"v": "$x"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}],
                "as": "j",
            }
        },
        "union": {"$unionWith": "f"},
        "collStats": {"$collStats": {"count": {}}},
        "indexStats": {"$indexStats": {}},
        "out": {"$out": "o"},
        "merge": {"$merge": {"into": "o"}},
    }[label]
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=False) as s,
            ):
                s.start_transaction()
                list(fc[d.name].c.aggregate([stage], session=s))
                s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, _seed_with_foreign, op, keep=frozenset({"aggregate"})
            )
        answers[server] = [
            a.get("numInterruptChecks")
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "aggregate"
        ]
    assert answers["mongod"] and all(n is not None for n in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("label", ["pipeline lookup", "local lookup"])
@pytest.mark.parametrize("first", ["find f", "find c", "the same aggregate"])
def test_a_transactions_second_statement_finds_a_collection_it_locked_held(
    rust_mongo: Any, mongod_rs: Any, label: str, first: str
) -> None:
    """A transaction's later statement that reads a collection an earlier one
    locked takes no grant and makes no check for it (mongod 8.2.11, measured
    2026-12-11: a `$lookup` after a `find` of its foreign collection counts
    8, not 9); this server counted it for each statement."""
    lookup = {
        "pipeline lookup": {
            "from": "f",
            "let": {"v": "$x"},
            "pipeline": [{"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}],
            "as": "j",
        },
        "local lookup": {"from": "f", "localField": "x", "foreignField": "x", "as": "j"},
    }[label]
    pipeline = [{"$lookup": lookup}]
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=False) as s,
            ):
                s.start_transaction()
                if first == "find f":
                    list(fc[d.name].f.find({}, session=s))
                elif first == "find c":
                    list(fc[d.name].c.find({}, session=s))
                else:
                    list(fc[d.name].c.aggregate(pipeline, session=s))
                list(fc[d.name].c.aggregate(pipeline, session=s))
                s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, _seed_with_foreign, op, keep=frozenset({"aggregate", "find"})
            )
        answers[server] = [a.get("numInterruptChecks") for _, a in lines]
    assert answers["mongod"] and all(n is not None for n in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
def test_a_transactions_refused_plan_cache_stats_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A transaction's `$planCacheStats` is refused with 25 checks on mongod
    8.2.11 (measured 2026-12-11), two short of the other refused stages'
    27: it names no collection's locks the way they do. This server prints
    none."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=False) as s,
            ):
                s.start_transaction()
                list(fc[d.name].c.aggregate([{"$planCacheStats": {}}], session=s))

        with no_timed_yields(client):
            lines, _ = logged(client, is_mongod, seed, op, keep=frozenset({"aggregate"}))
        answers[server] = [
            a.get("numInterruptChecks")
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "aggregate"
        ]
    assert answers["mongod"] and all(n is not None for n in answers["mongod"])
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("label", ["lookup", "lookup with a pipeline", "bucket", "facet"])
@pytest.mark.parametrize("before", ["nothing", "an insert"])
def test_a_transactions_id_point_query_pipeline_counts_its_interrupt_checks(
    label: str, before: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A transaction's pipeline led by an `_id` point query counts its
    classic stages' checks beside the statement's own (measured 8.2.11,
    2026-12-11: 30, and 7 as a second statement, for a `$lookup` of the one
    document): the sub-pipeline's reads take the transaction's global lock
    again, no grant and no check."""
    stage = {
        "lookup": {"$lookup": _FOREIGN_LOOKUP},
        "lookup with a pipeline": {
            "$lookup": {
                "from": "f",
                "let": {"v": "$x"},
                "pipeline": [{"$match": {"$expr": {"$eq": ["$x", "$$v"]}}}],
                "as": "j",
            }
        },
        "bucket": {"$bucket": {"groupBy": "$x", "boundaries": [0, 5, 20]}},
        "facet": {"$facet": {"a": [{"$match": {"y": 1}}]}},
    }[label]
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=False) as s,
            ):
                s.start_transaction()
                if before == "an insert":
                    fc[d.name].c.insert_one({"_id": 900}, session=s)
                list(fc[d.name].c.aggregate([{"$match": {"_id": 1}}, stage], session=s))
                s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, _seed_with_foreign, op, keep=frozenset({"aggregate", "insert"})
            )
        answers[server] = [
            (next(iter(a["command"])), a.get("numInterruptChecks"), a.get("queues"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") in ("aggregate", "insert")
        ]
    assert answers["rust"] == answers["mongod"]
    assert all(checks is not None for _, checks, _ in answers["mongod"])


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("causal", [False, True])
@pytest.mark.parametrize("before", ["nothing", "an insert"])
def test_a_transactions_create_counts_its_interrupt_checks(
    before: str, causal: bool, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `create` inside a transaction counts its checks as the other
    statements do (measured 8.2.11, 2026-12-11): 27 as the first statement
    over a new client's session (the history read's, the barrier, three
    transition grants and its own locks), 5 after another, and 31 when the
    transaction carries `readConcern.afterClusterTime` (the wait's four)."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=causal) as s,
            ):
                if causal:
                    fc[d.name].c.find_one({"_id": 1}, session=s)
                s.start_transaction()
                if before == "an insert":
                    fc[d.name].c.insert_one({"_id": 700}, session=s)
                fc[d.name].create_collection("made", session=s)
                s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client, is_mongod, seed, op, keep=frozenset({"create", "insert", "find"})
            )
        answers[server] = [
            (a.get("numInterruptChecks"), a.get("queues"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "create"
        ]
    assert answers["rust"] == answers["mongod"]
    assert answers["mongod"][0][0] is not None


def _ci(db: Any, s: Any, coll: str, key: dict, name: str, **options: Any) -> None:
    db.command(
        {"createIndexes": coll, "indexes": [{"key": key, "name": name, **options}]}, session=s
    )


# (label, statements before it, the transaction's body): each `createIndexes`
# counts its interrupt checks as the statement it is, over a new client's
# session (27 for the first, 4 for a later one: the barrier, the transition
# lock's grants and the locks the statement takes, held by the transaction
# after), a refusal after the locks the statement took, and a collection it
# makes itself (the helper's second set of five grants).
_TXN_CREATE_INDEXES = {
    "on a collection the transaction created": lambda db, s: (
        db.create_collection("made", session=s),
        _ci(db, s, "made", {"y": 1}, "y_1"),
    ),
    "refused on an existing collection": lambda db, s: _ci(db, s, "c", {"y": 1}, "y_1"),
    "already there": lambda db, s: _ci(db, s, "c", {"x": 1}, "x_1"),
    "a name that conflicts": lambda db, s: _ci(db, s, "c", {"y": 1}, "x_1"),
    "refused after an insert": lambda db, s: (
        db.c.insert_one({"_id": 900}, session=s),
        _ci(db, s, "c", {"y": 1}, "y_1"),
    ),
    "refused on a collection holding what the transaction put in it": lambda db, s: (
        db.create_collection("made", session=s),
        db.made.insert_one({"_id": 1}, session=s),
        _ci(db, s, "made", {"y": 1}, "y_1"),
    ),
    "that makes the collection": lambda db, s: _ci(db, s, "fresh", {"y": 1}, "y_1"),
    "that makes the collection, later": lambda db, s: (
        db.c.insert_one({"_id": 900}, session=s),
        _ci(db, s, "fresh", {"y": 1}, "y_1"),
    ),
    "that makes the collection, then fills it": lambda db, s: (
        _ci(db, s, "fresh", {"y": 1}, "y_1"),
        db.fresh.insert_one({"_id": 1}, session=s),
    ),
    "two indexes of a collection it makes": lambda db, s: db.command(
        {
            "createIndexes": "fresh",
            "indexes": [{"key": {"y": 1}, "name": "y_1"}, {"key": {"z": 1}, "name": "z_1"}],
        },
        session=s,
    ),
    "unique, on a collection it created": lambda db, s: (
        db.create_collection("made", session=s),
        _ci(db, s, "made", {"y": 1}, "y_1", unique=True),
    ),
}


@pytest.mark.backlog_fixed("RM-355")
@pytest.mark.parametrize("label", list(_TXN_CREATE_INDEXES))
def test_a_transactions_create_indexes_counts_its_interrupt_checks(
    label: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """A `createIndexes` inside a transaction counts its checks as the
    statement it is (measured 8.2.11, 2026-12-11): 4 for a later statement on
    a collection the transaction created, 27 as the first statement over a
    new client's session whether it builds, finds its indexes there or is
    refused (`Cannot create new indexes on existing collection`, after the
    locks the statement took), and five more for the collection it makes
    itself (32 as the first statement, 10 after another), whose locks the
    `createCollection` helper takes again. It builds in its own unit of work,
    so none of the command's non-transactional waits (the build's, the
    commit point's) are counted; it printed none."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def op(d: Any) -> None:
            with (
                pymongo.MongoClient(*d.client.address, directConnection=True) as fc,
                fc.start_session(causal_consistency=False) as s,
            ):
                s.start_transaction()
                _TXN_CREATE_INDEXES[label](fc[d.name], s)
                s.commit_transaction()

        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                seed,
                op,
                keep=frozenset({"create", "createIndexes", "insert"}),
            )
        answers[server] = [
            (next(iter(a["command"])), a.get("numInterruptChecks"), a.get("queues"))
            for _, a in lines
            if next(iter(a.get("command", {})), "") in ("create", "createIndexes", "insert")
            # mongod's index builder logs the seed's build itself, from its
            # own thread and sometimes only once the operation has begun
            # (8.2.11, 2027-01-01). No client sent it, so nothing admitted it.
            and not (is_mongod and a.get("queues", {}).get("ingress") == {})
        ]
    assert answers["rust"] == answers["mongod"]
    assert all(checks is not None for _, checks, _ in answers["mongod"])


_SET = {"$set": {"z": 1}}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _SET, _PROJ_V, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, {"$project": {"z": 1}}],
        [{"$sort": {"m": 1}}, _LT, {"$unset": "v"}, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$addFields": {"q": "$v"}}, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": -1}}, _LT, _SET, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _PROJ_V, _SET, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _PROJ_V, _SET],
        [{"$sort": {"m": 1}}, _SET, {"$limit": 7}],
        [{"$sort": {"m": -1}}, _SET, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _SET, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _SET, {"$skip": 3}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$skip": 3}, {"$limit": 7}],
        [{"$sort": {"m": 1}}, {"$unset": "v"}, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _SET, {"$limit": 7}, {"$unwind": "$v"}],
        [{"$sort": {"m": 1}}, {"$limit": 7}, _SET, {"$limit": 3}],
        [{"$unset": "v"}, {"$limit": 7}, _PROJ_V],
        [_PROJ_V, {"$limit": 7}, _PROJ_V],
    ],
    ids=str,
)
def test_a_time_series_set_ahead_of_a_limit_is_read_in_the_classic_engines_buffers(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A stage SBE does not push (`$set`, `$unset`, `$addFields`) between a
    `$sort` on the meta field and its `$limit` keeps the `$limit` from the
    buckets' cursor, and the engine classic: a buffer of 32 buckets, where a
    `$limit` right behind the sort reads 7 (measured 8.2.11, 2026-12-16). An
    inclusion `$project` behind a `$limit` that follows an `$unset` does the
    same. This server read 7, or called a read with a `$match` on
    measurements `sbe`; it now names the engine and prints no count where it
    does not model the buffers."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {
        s: [{**_counts(a), "engine": a.get("queryFramework")} for _, a in lines]
        for s, (lines, _) in got.items()
    }
    assert any("docsExamined" in a for a in answers["mongod"])
    # A read beside a `$match` on measurements is mongod's classic buffers
    # over rows this server does not model: no count, never a wrong one.
    for ours, theirs in zip(answers["rust"], answers["mongod"], strict=True):
        assert ours["engine"] == theirs["engine"], answers
        assert "docsExamined" not in ours or ours == theirs, answers


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, {"$project": {"z": 1}}],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, {"$project": {"v": 0}}],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 1}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 40}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 100}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$unset": "v"}, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, {"$addFields": {"q": "$v"}}, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": -1}}, _LT, _SET, {"$limit": 7}, _PROJ_V],
        [{"$sort": {"m": 1}}, _LT, _SET, _PROJ_V, {"$limit": 7}],
        [{"$sort": {"m": 1}}, _LT, {"$match": {"v": {"$gt": 10}}}, _SET, {"$limit": 7}, _PROJ_V],
        # The limit is never reached: every bucket is read.
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 880}}}, _SET, {"$limit": 7}, _PROJ_V],
    ],
    ids=str,
)
def test_a_time_series_set_ahead_of_a_limit_counts_the_classic_buffers(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod reads 32 of 300 buckets for `[$sort {m}, $match {v}, $set,
    $limit 7, $project]` (measured 8.2.11, 2026-12-16): a `$set` ahead of the
    `$limit` keeps it from the buckets' cursor, whose classic buffers of 32,
    64, ... buckets the stages behind pull as they need rows (96 for a
    `$limit` of 100, every bucket when the limit is never reached), and a
    `$project` behind it, inclusion or not, changes none of that. This
    server printed no count where the `$project` stood."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"][0]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": -1}}, _LT, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 100}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, {"$count": "n"}],
        # No `$match`: the buffer of 32 buckets, not the 7 the `$limit` names.
        [{"$sort": {"m": 1}}, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": -1}}, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 50}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, {"$set": {"w": 1}}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$unset": "z"}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, _PROJ_V, _TOTAL],
        [
            {"$sort": {"m": 1}},
            _LT,
            _SET,
            {"$limit": 7},
            {"$group": {"_id": "$m", "n": {"$sum": 1}}},
        ],
        # The limit is never reached: every bucket.
        [{"$sort": {"m": 1}}, {"$match": {"v": {"$gte": 880}}}, _SET, {"$limit": 7}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_behind_a_limit_after_a_set_counts_the_classic_buffers(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """A `$group` behind the `$limit` pulls no more than the limit passes, so
    mongod reads 32 of 300 buckets for `[$sort {m}, $match {v}, $set,
    $limit 7, $group]` (measured 8.2.11, 2026-12-16), the classic buffers of
    32, 64, ... buckets, 96 for a `$limit` of 100. This server printed no
    count (and 7 where no `$match` stood ahead of the `$set`)."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"][0]
    assert answers["rust"] == answers["mongod"]


_BY_M = {"$sort": {"m": -1}}
_ADD_Q = {"$addFields": {"q": "$v"}}


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [
            _BY_M,
            {"$match": {"v": {"$gte": 100}}},
            {"$match": {"v": {"$lt": 300}, "m": {"$gt": 5}}},
            _ADD_Q,
            {"$limit": 1},
        ],
        [
            _BY_M,
            {"$match": {"v": {"$gte": 100}}},
            {"$match": {"v": {"$lt": 300}, "m": {"$gt": 5}}},
            _ADD_Q,
            {"$limit": 70},
        ],
        [
            _BY_M,
            {"$match": {"v": {"$gte": 100}}},
            {"$match": {"v": {"$lt": 200}, "m": {"$gt": 5}}},
            _ADD_Q,
            {"$limit": 1},
        ],
        [_BY_M, {"$match": {"v": {"$gte": 100}}}, {"$match": {"v": {"$lt": 300}, "m": {"$gt": 5}}}],
        [_BY_M, {"$match": {"m": {"$lt": 50}}}, {"$limit": 7}],
        [_BY_M, {"$match": {"m": {"$lt": 50}}}],
        [_BY_M, {"$match": {"m": {"$in": [3, 7, 200]}}}, {"$limit": 2}],
        [_BY_M, {"$match": {"v": {"$gte": 100}, "m": {"$lt": 50}}}, _SET, {"$limit": 7}],
    ],
    ids=str,
)
def test_a_time_series_read_behind_a_descending_meta_sort_within_bounds_counts_from_their_end(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """`[$sort {m: -1}, $match {v >= 100}, $match {v < 300, m > 5},
    $addFields, $limit 1]` reads the first buffer of 32 of 300 buckets on
    mongod 8.2.11 (measured 2026-12-16: the descending read meets a match at
    its first bucket, `m` 299), and the same with the ascending sort 96 (a
    match at the bucket for `m` 100). A scan of the default index within the
    bounds a filter on `m` gives it is read from the end of its bounds when
    the sort is descending: this server read it from their start and counted
    96 for both."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {s: [_counts(a) for _, a in lines] for s, (lines, _) in got.items()}
    assert "docsExamined" in answers["mongod"][0]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-363")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, _SET, {"$skip": 2}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$skip": 2}, {"$limit": 7}, {"$count": "n"}],
        [{"$sort": {"m": -1}}, _LT, _SET, {"$skip": 2}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$skip": 30}, {"$limit": 70}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$unset": "z"}, {"$skip": 2}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$skip": 2}, {"$limit": 7}, _PROJ_V, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$skip": 2}, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$set": {"y": 1}}, {"$skip": 2}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$skip": 2}, {"$limit": 7}, {"$limit": 50}, _TOTAL],
        # No `$skip` (or one of 0, which the optimizer erases), no swap: the
        # classic buffers and engine.
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 9}, {"$skip": 2}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, _SET, {"$skip": 0}, {"$limit": 7}, _TOTAL],
        # A `$match` between them is in the way of the swap.
        [{"$sort": {"m": 1}}, _LT, _SET, {"$match": {"z": 1}}, {"$skip": 2}, {"$limit": 7}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_behind_a_skip_and_a_limit_after_a_set_counts_the_slot_based_rows(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """mongod reads the `$skip` and `$limit` of `[$sort {m}, $match {v}, $set,
    $skip 2, $limit 7, $group]` as a `$limit` of 9 ahead of the `$set` and
    runs the stages up to the `$group` in the slot-based engine, 16 of 300
    buckets (measured 8.2.11, 2026-12-16); this server printed no count. A
    `$limit` written behind the `$set` is read in the classic engine's
    buffers, 32, and names that engine."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {
        s: [{**_counts(a), "engine": a.get("queryFramework")} for _, a in lines]
        for s, (lines, _) in got.items()
    }
    for ours, theirs in zip(answers["rust"], answers["mongod"], strict=True):
        assert ours["engine"] == theirs["engine"], answers
        assert "docsExamined" not in ours or ours == theirs, answers
    # What this server models it counts: the plain `$set` shapes.
    if pipeline[2] == _SET and pipeline[3] == {"$skip": 2} and len(pipeline) == 6:
        assert answers["rust"] == answers["mongod"], answers


@pytest.mark.backlog_fixed("RM-10043")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _SET, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _SET, {"$count": "n"}],
        [{"$sort": {"m": -1}}, _LT, {"$limit": 7}, _SET, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, {"$unset": "v"}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _SET, {"$limit": 3}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 100}, _SET, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _SET, {"$group": {"_id": "$m"}}],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _SET, {"$unwind": "$v"}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$limit": 7}, _SET, _PROJ_V],
        # A `$set` ahead of the `$limit` leaves the slot-based engine.
        [{"$sort": {"m": 1}}, _LT, _SET, {"$limit": 7}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_group_behind_a_set_after_a_sort_match_and_limit_names_mongods_engine(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """Gap: `[$sort {m}, $match {v}, $limit 7, $set, $group]` runs in the
    engine mongod 8.2.11 names `sbe` (measured 2026-12-16); this server
    printed `classic`."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    answers = {
        s: [{**_counts(a), "engine": a.get("queryFramework")} for _, a in lines]
        for s, (lines, _) in got.items()
    }
    for ours, theirs in zip(answers["rust"], answers["mongod"], strict=True):
        assert ours["engine"] == theirs["engine"], answers
        assert "docsExamined" not in ours or ours == theirs, answers


@pytest.mark.backlog_fixed("RM-10044")
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"v": 1}}, {"$skip": 2}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, _LT, {"$sort": {"v": 1}}, _TOTAL],
        [{"$sort": {"m": -1}}, _LT, {"$sort": {"v": -1}}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, {"$sort": {"v": 1}}, {"$limit": 7}, _TOTAL],
        [{"$sort": {"m": 1}}, {"$match": {"m": {"$lt": 50}}}, _LT, {"$sort": {"v": 1}}, _TOTAL],
    ],
    ids=str,
)
def test_a_time_series_sort_on_a_measurement_behind_a_meta_sort_and_match_names_the_index_plan(
    rust_mongo: Any, mongod_rs: Any, pipeline: list
) -> None:
    """`[$sort {m}, $match {v}, $sort {v}, $skip 2, $limit 7, $group]`
    over a time series logs `planSummary: IXSCAN ...` on mongod 8.2.11
    (measured 2026-12-16): the leading sort on the meta field is pushed
    below the unpacking, and a sort on a measurement behind it replaces the
    query's sort but not that plan. This server logged `COLLSCAN`."""
    got = _both(rust_mongo, mongod_rs, lambda d: list(d.ts.aggregate(pipeline)), _many_series)
    plans = {
        s: [a.get("planSummary") for _, a in lines if a.get("planSummary")]
        for s, (lines, _) in got.items()
    }
    assert any("IXSCAN" in p for p in plans["mongod"]), plans
    assert plans["rust"] == plans["mongod"], plans
