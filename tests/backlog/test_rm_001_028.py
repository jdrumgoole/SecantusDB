"""Gap tests for `tasks/backlog-rust-mongodb.md`, RM-001 to RM-028.

Each compares the Rust MongoDB server with mongod 8.2.11 (the `mongod`
fixture, a standalone), using the same database and collection names on both
so that messages naming a namespace compare equal.
"""

from __future__ import annotations

import datetime
import json
import re
import socket
import struct
import time
from typing import Any

import bson
import pymongo
import pytest

from tests.backlog.conftest import mongo_answer, stop_process

_REPLY_NOISE = ("$clusterTime", "operationTime")


def _strip(reply: Any) -> Any:
    if isinstance(reply, dict):
        return {k: v for k, v in reply.items() if k not in _REPLY_NOISE}
    return reply


def _both(rust_mongo: Any, mongod: Any, dbname: str) -> list[tuple[str, Any]]:
    """A fresh database of one name on each server."""
    out = []
    for name, client in (("rust", rust_mongo), ("mongod", mongod)):
        client.drop_database(dbname)
        out.append((name, client[dbname]))
    return out


def _ixscan_names(plan: Any, out: list[str]) -> list[str]:
    if isinstance(plan, dict):
        if plan.get("stage") == "IXSCAN":
            out.append(plan["indexName"])
        for v in plan.values():
            _ixscan_names(v, out)
    elif isinstance(plan, list):
        for v in plan:
            _ixscan_names(v, out)
    return out


@pytest.mark.backlog_fixed("RM-001")
def test_or_branch_index_choice_matches_mongod(rust_mongo: Any, mongod: Any) -> None:
    """Each `$or` branch below has two or more usable indexes; the IXSCAN
    index names in the winning plan must be the ones mongod 8.2.11 picks."""
    shapes = [
        [{"a": 3, "b": 2}, {"c": 5}],
        [{"a": 3}, {"c": 5, "a": 1}],
        [{"b": 2, "a": {"$gt": 1}}, {"c": {"$lt": 5}}],
        [{"a": 3, "c": 4}, {"b": 2, "c": 1}],
        [{"a": {"$in": [1, 2]}, "b": 2}, {"c": 5, "b": 1}],
    ]
    answers: dict[str, list] = {}
    for name, db in _both(rust_mongo, mongod, "rm001"):
        db.c.insert_many([{"a": i % 10, "b": i % 7, "c": i} for i in range(300)])
        for spec in (
            [("a", 1)],
            [("a", 1), ("b", 1)],
            [("b", 1)],
            [("c", 1)],
            [("c", 1), ("a", 1)],
        ):
            db.c.create_index(spec)
        got = []
        for branches in shapes:
            ex = db.command(
                "explain", {"find": "c", "filter": {"$or": branches}}, verbosity="queryPlanner"
            )
            got.append(_ixscan_names(ex["queryPlanner"]["winningPlan"], []))
        answers[name] = got
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-199")
def test_or_beside_other_clauses_is_a_candidate_plan(rust_mongo: Any, mongod: Any) -> None:
    """An `$or` beside another clause (measured on a fresh collection,
    mongod 8.2.11): mongod tries the plan that reads each branch's index,
    the other clauses pushed down into the branches, against the plans of
    one index for the whole query, and keeps the branches' plan here."""
    shapes = [
        {"$or": [{"a": 3, "b": 2}, {"c": 5}, {"d": 1, "b": 3}], "d": {"$ne": 5}},
        {"$or": [{"a": 3}, {"b": 4}, {"c": {"$gt": 290}}], "d": {"$ne": 5}},
    ]
    answers: dict[str, list] = {}
    for name, db in _both(rust_mongo, mongod, "rm199"):
        db.c.insert_many(
            [{"_id": i, "a": i % 10, "b": i % 7, "c": i, "d": i % 3} for i in range(300)]
        )
        for spec in (
            [("a", 1)],
            [("a", 1), ("b", 1)],
            [("b", 1)],
            [("c", 1)],
            [("c", 1), ("a", 1)],
            [("d", 1), ("b", 1)],
        ):
            db.c.create_index(spec)
        answers[name] = [
            _ixscan_names(
                db.command("explain", {"find": "c", "filter": f}, verbosity="queryPlanner")[
                    "queryPlanner"
                ]["winningPlan"],
                [],
            )
            for f in shapes
        ]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-002")
@pytest.mark.parametrize("value", ["s", float("nan"), -1], ids=["string", "nan", "negative"])
def test_bucket_auto_granularity_value_errors(rust_mongo: Any, mongod: Any, value: Any) -> None:
    """mongod 8.2.11 answers 40258 (non-numeric), 40259 (NaN) and 40260
    (negative) for a groupBy value `granularity` cannot place."""
    answers = {}
    for name, db in _both(rust_mongo, mongod, "rm002"):
        db.g.insert_many([{"x": value}, {"x": 1}])
        pipeline = [{"$bucketAuto": {"groupBy": "$x", "buckets": 2, "granularity": "R5"}}]
        answers[name] = mongo_answer(lambda db=db, p=pipeline: list(db.g.aggregate(p)))
    assert answers["rust"] == answers["mongod"]


_INGRESS_PARAMS = (
    "ingressConnectionEstablishmentRateLimiterEnabled",
    "ingressConnectionEstablishmentRatePerSec",
    "ingressConnectionEstablishmentBurstCapacitySecs",
    "ingressConnectionEstablishmentMaxQueueDepth",
)


@pytest.mark.backlog_fixed("RM-008")
def test_ingress_connection_rate_limiter_parameters(rust_mongo: Any, mongod: Any) -> None:
    """`TestConnectionPoolBackpressure` sets mongod's ingress connection rate
    limiter; mongod 8.2.11 reports all four parameters through `getParameter`."""
    answers = {}
    for name, client in (("rust", rust_mongo), ("mongod", mongod)):
        answers[name] = mongo_answer(
            lambda c=client: _strip(
                c.admin.command("getParameter", 1, **dict.fromkeys(_INGRESS_PARAMS, 1))
            )
        )
    assert answers["rust"] == answers["mongod"]


def _ingress_request(command: dict) -> bytes:
    """One OP_MSG request carrying `command`."""
    body = bson.encode(command)
    return struct.pack("<iiii", 21 + len(body), 1, 0, 2013) + struct.pack("<I", 0) + b"\x00" + body


def _raw_command(sock: Any, command: dict) -> dict:
    """Send `command` on an open socket and read the reply document; raises
    OSError when the server closes the socket instead of answering."""

    def exactly(n: int) -> bytes:
        data = b""
        while len(data) < n:
            chunk = sock.recv(n - len(data))
            if not chunk:
                raise ConnectionError("the server closed the connection")
            data += chunk
        return data

    sock.sendall(_ingress_request(command))
    (length,) = struct.unpack("<i", exactly(16)[:4])
    # flagBits (4) and the kind-0 section byte precede the reply document.
    return bson.decode(exactly(length - 16)[5:])


#: The limiter parameters as the servers start with them.
_INGRESS_OFF = (
    {"setParameter": 1, "ingressConnectionEstablishmentRateLimiterEnabled": False},
    {
        "setParameter": 1,
        "ingressConnectionEstablishmentRatePerSec": 2147483647,
        "ingressConnectionEstablishmentBurstCapacitySecs": 1.7976931348623157e308,
        "ingressConnectionEstablishmentMaxQueueDepth": 0,
    },
)


def _turn_limiter_off(host: str, port: int, control: Any) -> None:
    """Put the limiter's parameters back, whatever happened to the test.

    The limiter closes every NEW connection once its bucket is empty, so a
    test that fails with it on would close the connection of every later
    test in the module. The `control` connection, opened while the limiter was
    off, is not in its path and is tried first; if it has gone, a fresh
    connection is tried once a second, since the bucket refills at one token a
    second and each pass can be admitted. Raises if nothing gets through in a
    minute: the limiter must never be left on silently."""
    deadline = time.monotonic() + 60
    last: Exception | None = None
    sock = control
    while True:
        try:
            if sock is None:
                sock = socket.create_connection((host, port), timeout=10)
            for command in _INGRESS_OFF:
                reply = _raw_command(sock, {**command, "$db": "admin"})
                assert reply.get("ok") == 1, reply
            return
        except (OSError, AssertionError) as e:
            last = e
            if sock is not None:
                sock.close()
            sock = None
            if time.monotonic() > deadline:
                raise AssertionError(f"could not turn the ingress limiter off: {last!r}") from e
            time.sleep(1.1)


def _establishment_counts(control: Any) -> tuple[int, int]:
    """The connections the establishment limiter has admitted and has put in
    its queue so far (`serverStatus.queues.ingressSessionEstablishment`), read
    on the test's own control connection."""
    status = _raw_command(control, {"serverStatus": 1, "$db": "admin"})
    stats = status["queues"]["ingressSessionEstablishment"]
    return int(stats["successfulAdmissions"]), int(stats["addedToQueue"])


def _admitted(client: Any, queue: int) -> list:
    """Six connections arriving at the server at once with the limiter at one
    connection a second, a burst of one and `queue` allowed to wait: which
    were answered, and roughly how long each waited.

    The six must reach the server within a second of each other, and six
    client threads connecting under load do not (RM-372). So the server is
    stopped (SIGSTOP) while the first `1 + queue` connect and send their
    `hello`: the kernel completes the handshakes in its listen backlog, and on
    SIGCONT the server accepts them together, whatever the client's load.
    Every wait is measured from the SIGCONT, in one thread. `stop_process`
    returns once every thread has stopped: a listener still running admits
    the first connection early, and its token can be back by the SIGCONT.

    The rest connect only once those are admitted or queued, which the
    server's own `queues.ingressSessionEstablishment` counts say. mongod
    8.2.11's `RateLimiter::acquireToken` borrows its token and only then
    joins the queue, so two connections borrowing at once can join in the
    other order: the later borrower is queued, the earlier is refused and
    returns its token, and the queued waits are 1 s and 3 s, not 1 s and 2 s.
    Both servers have that window (this one is a port of the same code); the
    slower debug build hit it on CI, `('answered', 3)` against mongod's
    `('answered', 2)` (PR #3357). Sent apart, the refused connections borrow
    after the queue is full, and the answer is the one order mongod's code
    allows.

    The limiter closes any NEW connection past its queue, so none of this
    test's own traffic may open one while it is on: the parameters are set
    and restored on a raw connection opened before it was turned on (a
    pymongo client reconnects its monitor and pool, which the limiter can
    refuse), and the server's pid is read before."""
    import os
    import selectors
    import signal

    host, port = client.address
    pid = client.admin.command("serverStatus")["pid"]
    request = _ingress_request({"hello": 1, "$db": "admin"})
    control = socket.create_connection((host, port), timeout=10)
    stopped = False
    socks: list = []
    try:
        for command in (
            {
                "setParameter": 1,
                "ingressConnectionEstablishmentRatePerSec": 1,
                "ingressConnectionEstablishmentBurstCapacitySecs": 1,
                "ingressConnectionEstablishmentMaxQueueDepth": queue,
            },
            {"setParameter": 1, "ingressConnectionEstablishmentRateLimiterEnabled": True},
        ):
            reply = _raw_command(control, {**command, "$db": "admin"})
            assert reply.get("ok") == 1, reply
        time.sleep(1.2)  # a full bucket
        before = _establishment_counts(control)
        stopped = True
        stop_process(pid)
        for _ in range(1 + queue):
            s = socket.create_connection((host, port), timeout=10)
            s.sendall(request)
            socks.append(s)
        started = time.monotonic()
        os.kill(pid, signal.SIGCONT)
        stopped = False
        # The first admitted and the next `queue` asleep in the queue, before
        # any of the rest borrows a token.
        while True:
            admitted, queued = (
                a - b for a, b in zip(_establishment_counts(control), before, strict=True)
            )
            if admitted >= 1 and queued == queue:
                break
            # The rest must borrow well before the first queued leaves the
            # queue, a second after the first was admitted.
            assert time.monotonic() - started < 0.5, ("not yet queued", admitted, queued)
            time.sleep(0.01)
        for _ in range(5 - queue):
            s = socket.create_connection((host, port), timeout=10)
            s.sendall(request)
            socks.append(s)
        sel = selectors.DefaultSelector()
        for s in socks:
            sel.register(s, selectors.EVENT_READ)
        results: list = []
        while sel.get_map():
            ready = sel.select(timeout=10)
            assert ready, "a connection was neither answered nor closed within 10 s"
            for key, _ in ready:
                try:
                    answered = len(key.fileobj.recv(16)) == 16
                except OSError:
                    answered = False
                results.append(
                    ("answered", round(time.monotonic() - started)) if answered else ("closed", 0)
                )
                sel.unregister(key.fileobj)
                key.fileobj.close()
        return sorted(results)
    finally:
        if stopped:
            os.kill(pid, signal.SIGCONT)
        for s in socks:
            s.close()
        try:
            _turn_limiter_off(host, port, control)
        finally:
            control.close()


@pytest.mark.backlog_fixed("RM-008")
def test_ingress_rate_limiter_admits_queues_and_closes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's limiter at one a second: the token in the bucket
    admits one connection, up to `maxQueueDepth` more wait a second each,
    and the rest are closed unanswered."""
    for queue in (0, 2):
        assert _admitted(rust_mongo, queue) == _admitted(mongod, queue), queue


@pytest.mark.backlog_fixed("RM-010")
def test_geo_intersects_unsorted_order(rust_mongo: Any, mongod: Any) -> None:
    """The Java `GeoJsonFilters` fixture over a 2dsphere index, no sort:
    mongod 8.2.11 returns `[1, 2, 4, 3]`."""

    def crs(n: str) -> dict:
        return {"type": "name", "properties": {"name": n}}

    docs = [
        {
            "_id": 1,
            "geo": {
                "type": "Point",
                "crs": crs("urn:ogc:def:crs:OGC:1.3:CRS84"),
                "coordinates": [1.0, 1.0],
            },
        },
        {"_id": 2, "geo": {"type": "Point", "crs": crs("EPSG:4326"), "coordinates": [2.0, 2.0]}},
        {"_id": 3, "geo": {"type": "Point", "coordinates": [3.0, 3.0]}},
        {
            "_id": 4,
            "geo": {
                "type": "Polygon",
                "coordinates": [[[2.0, 2.0], [6.0, 2.0], [6.0, 6.0], [2.0, 6.0], [2.0, 2.0]]],
            },
        },
    ]
    poly = {
        "type": "Polygon",
        "coordinates": [[[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0], [0.0, 0.0]]],
    }
    answers = {}
    for name, db in _both(rust_mongo, mongod, "rm010"):
        db.g.create_index([("geo", "2dsphere")])
        db.g.insert_many(docs)
        answers[name] = [
            d["_id"] for d in db.g.find({"geo": {"$geoIntersects": {"$geometry": poly}}})
        ]
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-016")
def test_upsert_seeds_query_fields_in_an_order_mongod_uses(rust_mongo: Any) -> None:
    """mongod 8.2.11 has NO fixed order here: `findAndModify` with
    `query: {b: 1, a: 2}, update: {$set: {z: 1}}, upsert: true, new: true`
    gave `{_id, a, b, z}` 21 times and `{_id, b, a, z}` 19 times in 40 fresh
    databases (measured 2026-10-14). So the check is that every order the
    Rust server gives -- in the reply and in the stored document -- is one
    of those two."""
    mongod_orders = {("_id", "a", "b", "z"), ("_id", "b", "a", "z")}
    seen = set()
    for i in range(10):
        dbname = f"rm016_{i}"
        rust_mongo.drop_database(dbname)
        db = rust_mongo[dbname]
        reply = db.command(
            "findAndModify",
            "u",
            query={"b": 1, "a": 2},
            update={"$set": {"z": 1}},
            upsert=True,
            new=True,
        )
        seen.add(tuple(reply["value"]))
        seen.add(tuple(db.u.find_one()))
        rust_mongo.drop_database(dbname)
    assert seen <= mongod_orders


_SLOW_LINE_ATTRS = (
    "planSummary",
    "keysExamined",
    "docsExamined",
    "nreturned",
    "reslen",
    "storage",
)


def _slow_query_attr(line: str) -> dict | None:
    """The attributes of a `Slow query` line: a JSON document with an
    `attr`, on both servers since RM-302."""
    if "Slow query" not in line:
        return None
    if line.startswith("{"):
        return json.loads(line).get("attr")
    return json.loads(line.split("Slow query ", 1)[1])


def _find_slow_lines(rust_mongo: Any, mongod: Any) -> dict:
    """Per server, the attributes of the `Slow query` line for one indexed
    `find`, read back through `getLog: "global"`."""
    lines = {}
    for name, db in _both(rust_mongo, mongod, "rm023"):
        client = db.client
        db.s.insert_many([{"x": i} for i in range(5)])
        db.s.create_index("x")
        # mongod logs every operation at -1; the Rust server refuses a
        # negative slowms and logs every operation at 0.
        slowms = -1 if name == "mongod" else 0
        db.command("profile", 0, slowms=slowms)
        try:
            list(db.s.find({"x": {"$gt": 1}}))
            log = client.admin.command("getLog", "global")["log"]
        finally:
            db.command("profile", 0, slowms=100)
        attrs = [
            attr
            for attr in (_slow_query_attr(line) for line in log)
            if attr is not None
            and attr.get("ns") == "rm023.s"
            and (
                attr.get("command") == "find"
                or isinstance(attr.get("command"), dict)
                and "find" in attr["command"]
            )
        ]
        assert attrs, f"{name}: no Slow query line for the find"
        lines[name] = attrs[-1]
    return lines


@pytest.mark.backlog_fixed("RM-023")
def test_slow_query_line_names_the_plan(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `Slow query` line for a `find` carries the command
    DOCUMENT, `planSummary` (here `IXSCAN { x: 1 }`), `nreturned` and
    `reslen`."""
    lines = _find_slow_lines(rust_mongo, mongod)
    answers = {
        name: (
            sorted(k for k in ("planSummary", "nreturned", "reslen") if k in attr),
            isinstance(attr.get("command"), dict),
            attr.get("planSummary"),
            attr.get("nreturned"),
        )
        for name, attr in lines.items()
    }
    assert answers["mongod"] == (["nreturned", "planSummary", "reslen"], True, "IXSCAN { x: 1 }", 3)
    assert answers["rust"] == answers["mongod"]


@pytest.mark.backlog_fixed("RM-355")
def test_slow_query_line_says_where_the_time_went(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `Slow query` line for a `find` carries
    `keysExamined`, `docsExamined` and `storage`, as well as what
    `test_slow_query_line_names_the_plan` checks.

    Since RM-023 (2026-10-27) this server's line has the counts, and a
    `storage` section whenever WiredTiger's statistics for the operation's
    sessions count something. mongod's always has one, for its execution
    admission control's `storageExecutionMicros`, which this server's
    line printed from 2026-11-09 (RM-355): until then a `find` of
    documents in the cache had no `storage` here."""
    lines = _find_slow_lines(rust_mongo, mongod)
    answers = {
        name: sorted(k for k in _SLOW_LINE_ATTRS if k in attr) for name, attr in lines.items()
    }
    assert answers["rust"] == answers["mongod"]


_BATCH_ATTRS = (
    "planSummary",
    "cursorid",
    "keysExamined",
    "docsExamined",
    "nBatches",
    "cursorExhausted",
    "nreturned",
)


_FORWARD_READS = [
    lambda c: c.find({"x": {"$gte": 2}}).batch_size(3),
    lambda c: c.find({"x": {"$lt": 4}}).batch_size(2),
    lambda c: c.find({"y": 1}).batch_size(2),
    lambda c: c.find({"y": 1, "z": {"$gte": 0}}).batch_size(1),
    lambda c: c.find({"x": {"$gt": 3}, "z": 0}).batch_size(2),
    lambda c: c.find({"x": {"$gte": 0}}).skip(2).limit(3).batch_size(2),
    lambda c: c.find({"x": {"$in": [1, 5, 9, 99]}}).batch_size(2),
    lambda c: c.find({"x": {"$gte": 9}}, {"x": 1}).batch_size(2),
]

# Backward scans, the `_id` index, a backward collection scan, covered plans.
_MORE_READS = [
    lambda c: c.find({"x": {"$gte": 2}}).sort("x", -1).batch_size(3),
    lambda c: c.find().sort("_id", 1).batch_size(4),
    lambda c: c.find({"_id": {"$gte": 3}}).batch_size(2),
    lambda c: c.find({"_id": {"$in": [1, 4, 7, 99]}}).sort("_id", -1).batch_size(1),
    lambda c: c.find().sort("$natural", -1).batch_size(5),
    lambda c: c.find({"z": 1}).hint([("$natural", -1)]).batch_size(2),
    lambda c: c.find({"x": {"$lt": 9}}).sort("x", -1).skip(1).limit(4).batch_size(2),
    lambda c: c.find({"y": {"$in": [0, 2]}}).sort([("y", -1), ("z", -1)]).batch_size(3),
    # Covered: answered from the keys, no document examined.
    lambda c: c.find({"x": {"$gte": 3}}, {"_id": 0, "x": 1}).batch_size(2),
    lambda c: c.find({"x": {"$lt": 8}}, {"_id": 0, "x": 1}).sort("x", -1).skip(1).batch_size(3),
    lambda c: c.find({"y": 2}, {"_id": 0, "y": 1, "z": 1}).limit(3).batch_size(1),
]


def _batch_counts(name: str, db: Any, reads: list = _FORWARD_READS) -> list:
    """For a few `find`s read in small batches, each `find` and `getMore`
    line's counts, in the order the line has them (`cursorid` as present or
    not, since its value is the server's own). Each read has a collection of
    its own, so its lines are told apart by namespace: two of the profiler's
    own lines can be identical to the millisecond, which defeats a window
    that starts after the last line before the read."""
    client = db.client
    out = []
    for i, read in enumerate(reads):
        coll = db[f"s{i}"]
        coll.insert_many([{"_id": n, "x": n, "y": n % 3, "z": n % 2} for n in range(12)])
        coll.create_index("x")
        coll.create_index([("y", 1), ("z", 1)])
        db.command("profile", 0, slowms=-1 if name == "mongod" else 0)
        try:
            list(read(coll))
        finally:
            db.command("profile", 0, slowms=100)
        log = client.admin.command("getLog", "global")["log"]
        lines = []
        for attr in (_slow_query_attr(line) for line in log):
            if attr is None or attr.get("ns") != coll.full_name:
                continue
            first = next(iter(attr.get("command", {})), "")
            if first not in ("find", "getMore"):
                continue
            lines.append(
                (
                    first,
                    [(k, "id" if k == "cursorid" else attr[k]) for k in attr if k in _BATCH_ATTRS],
                    "originatingCommand" in attr,
                )
            )
        out.append(lines)
    return out


@pytest.mark.backlog_fixed("RM-023")
def test_slow_query_lines_count_each_batch(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts the keys and documents each batch examined, with
    no lookahead: an index scan of 10 read 3 at a time examines 3, 3, 3,
    then 1 on the `getMore` that finds the end (`cursorExhausted: true`).
    Every `getMore` line repeats the cursor's `planSummary` and names the
    command that opened it."""
    got = {name: _batch_counts(name, db) for name, db in _both(rust_mongo, mongod, "rm023b")}
    assert got["rust"] == got["mongod"]


@pytest.mark.backlog_fixed("RM-023")
def test_slow_query_lines_count_each_batch_of_backward_and_id_scans(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 counts each batch as it reads it on a backward index
    scan, an `_id` index scan and a backward collection scan too, and a
    covered plan examines no document."""
    got = {
        name: _batch_counts(name, db, _MORE_READS)
        for name, db in _both(rust_mongo, mongod, "rm023c")
    }
    assert got["rust"] == got["mongod"]


_PROFILE_ATTRS = (
    "op",
    "originatingCommand",
    "cursorid",
    "keysExamined",
    "docsExamined",
    "nBatches",
    "cursorExhausted",
    "nreturned",
    "planSummary",
)


def _profile_counts(db: Any) -> list:
    """Each `query` / `getmore` profile entry of three reads: its fields of
    `_PROFILE_ATTRS` in the entry's order, with the values that do not name
    a cursor."""
    db.s.insert_many([{"_id": i, "x": i} for i in range(6)])
    db.s.create_index("x")
    db.command("profile", 2)
    try:
        list(db.s.find({"x": {"$gte": 1}}).batch_size(2))
        list(db.s.find({"x": 99}))
        list(db.s.find({}).batch_size(4))
    finally:
        db.command("profile", 0)
    return [
        [
            (k, "-" if k in ("cursorid", "originatingCommand") else e[k])
            for k in e
            if k in _PROFILE_ATTRS
        ]
        for e in db.system.profile.find({"op": {"$in": ["query", "getmore"]}})
    ]


@pytest.mark.backlog_fixed("RM-023")
def test_profile_entries_count_each_batch(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's profile entry for a `find` or `getMore` carries the
    keys and documents its batch examined, the cursor's plan, and on a
    `getMore` the command that opened the cursor."""
    got = {name: _profile_counts(db) for name, db in _both(rust_mongo, mongod, "rm023p")}
    assert got["rust"] == got["mongod"]


def _log_shape(client: Any) -> list:
    """The shape of each `getLog` line: whether it is JSON, and its fields."""
    client.admin.command("ping")
    out = []
    for line in client.admin.command("getLog", "global")["log"][-5:]:
        try:
            entry = json.loads(line)
        except ValueError:
            out.append(("not JSON", line.split(" ", 3)[:3]))
            continue
        out.append(("JSON", sorted(k for k in entry if k in ("t", "s", "c", "id", "ctx", "msg"))))
    return out


def _log_kinds(client: Any) -> dict:
    """What `getLog` says about one find, an update of two statements, an
    index build and a connection opened and closed: for each kind of line --
    `(s, c, id, msg)` -- the threads that wrote it (digits as `N`), whether
    every one is padded as mongod's formatter pads, and its attribute names."""
    db = client.rm302
    db.drop_collection("c")
    db.c.insert_many([{"_id": i} for i in range(3)])
    # Only this case's lines: the window starts after the last line before
    # it, since mongod's `getLog` keeps its latest 1023 only.
    log = client.admin.command("getLog", "global")["log"]
    last = log[-1] if log else None
    client.admin.command("profile", 0, slowms=0)
    try:
        db.c.find_one({"_id": 1})
        db.command(
            "update",
            "c",
            updates=[{"q": {"_id": i}, "u": {"$set": {"a": 1}}} for i in (1, 2)],
        )
        db.c.create_index("x")
        # mongod writes the build's line on its build thread, which can run
        # after `createIndexes` has answered: wait for it (a bounded wait)
        # while every operation is still logged, or it is never written.
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            window = client.admin.command("getLog", "global")["log"]
            if last in window:
                window = window[len(window) - window[::-1].index(last) :]
            if any('"c":"STORAGE"' in line and "Slow query" in line for line in window):
                break
            time.sleep(0.05)
    finally:
        client.admin.command("profile", 0, slowms=100)
    host, port = client.address
    other = pymongo.MongoClient(host=host, port=port)
    other.admin.command("ping")
    other.close()
    # A server writes `Connection ended` when it notices the socket closed,
    # which can be after `close()` returns: wait for it (a bounded wait) when
    # the server writes connection lines at all. The reference runs
    # `--quiet`, which writes neither line, so it does not wait.
    # (2026-11-07: read straight away, CI's storage-engine lane once saw no
    # `Connection ended` from the Rust server.)
    deadline = time.monotonic() + 5
    while True:
        log = client.admin.command("getLog", "global")["log"]
        if last in log:
            log = log[len(log) - log[::-1].index(last) :]
        accepted = any('"id":22943' in line for line in log)
        ended = any('"id":22944' in line for line in log)
        if not accepted or ended or time.monotonic() >= deadline:
            break
        time.sleep(0.05)
    kinds: dict = {}
    for line in log:
        e = json.loads(line)
        key = (e["s"], e["c"], e["id"], e["msg"])
        if key not in _LINE_KINDS:
            continue
        head = re.sub(r'^\{"t":\{"\$date":"[^"]+"\},', "", line).split('"ctx"')[0]
        padded = head == (
            f'"s":"{e["s"]}",'.ljust(10)
            + f'"c":"{e["c"]}",'.ljust(16)
            + f'"id":{e["id"]},'.ljust(14)
        )
        got = kinds.setdefault(key, (set(), set(), set()))
        got[0].add(re.sub(r"\d+", "N", e["ctx"]))
        got[1].add(padded)
        if key[3] != "Slow query":
            got[2].update(e.get("attr", {}))
    return kinds


_LINE_KINDS = {
    ("I", "NETWORK", 22943, "Connection accepted"),
    ("I", "NETWORK", 22944, "Connection ended"),
    ("I", "COMMAND", 51803, "Slow query"),
    ("I", "WRITE", 51803, "Slow query"),
    ("I", "STORAGE", 51803, "Slow query"),
}

#: The reference mongod runs `--quiet`, which leaves out its connection lines;
#: a default mongod 8.2.11 writes these (measured 2026-10-24).
_CONNECTION = {"connectionCount", "connectionId", "isLoadBalanced", "remote", "uuid"}
_CONNECTION_KINDS = {
    ("I", "NETWORK", 22943, "Connection accepted"): ({"listener"}, {True}, _CONNECTION),
    ("I", "NETWORK", 22944, "Connection ended"): ({"connN"}, {True}, _CONNECTION),
}


@pytest.mark.backlog_fixed("RM-302")
def test_get_log_lines_are_structured_json(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `getLog` lines are its structured log, one JSON
    document each with `t`, `s`, `c`, `id`, `ctx` and `msg`, padded into
    columns, with mongod's id for each message and the thread that wrote it
    (`listener`, `connN`, `IndexBuildsCoordinatorMongod-0`); a connection's
    lines name its peer, a UUID, its id and how many are open (measured
    2026-10-24). This server's were text: `<date> <severity> <component>
    <message>`."""
    want = [("JSON", ["c", "ctx", "id", "msg", "s", "t"])] * 5
    assert _log_shape(mongod) == want
    assert _log_shape(rust_mongo) == want
    ours, theirs = _log_kinds(rust_mongo), _log_kinds(mongod)
    connection = {k: ours.pop(k, None) for k in _CONNECTION_KINDS}
    assert connection == _CONNECTION_KINDS
    assert ours == {k: v for k, v in theirs.items() if k not in _CONNECTION_KINDS}


def _client_metadata(client: Any) -> list:
    """The `client metadata` lines a new connection's first `hello` writes."""
    host, port = client.address
    other = pymongo.MongoClient(host=host, port=port, appname="rm-client-metadata")
    try:
        other.admin.command("ping")
    finally:
        other.close()
    out = []
    for line in client.admin.command("getLog", "global")["log"]:
        e = json.loads(line)
        if e["msg"] == "client metadata" and "rm-client-metadata" in line:
            out.append((e["s"], e["c"], e["id"], sorted(e["attr"])))
    return out[-1:]


@pytest.mark.backlog_fixed("RM-305")
def test_client_metadata_is_logged(rust_mongo: Any) -> None:
    """mongod 8.2.11 logs a connection's first `hello` as `client metadata`
    (NETWORK, 51800) with the driver's document (measured 2026-10-24 on a
    default mongod; the reference runs `--quiet`, which leaves the line
    out). This server wrote no such line until 2026-11-07."""
    want = [("I", "NETWORK", 51800, ["client", "doc", "negotiatedCompressors", "remote"])]
    assert _client_metadata(rust_mongo) == want


def _startup_ids(client: Any) -> list[int]:
    """The ids of the lines the server wrote on `initandlisten`, in order."""
    return [
        e["id"]
        for e in map(json.loads, client.admin.command("getLog", "global")["log"])
        if e["ctx"] == "initandlisten"
    ]


@pytest.mark.backlog_fixed("RM-305")
def test_startup_writes_build_os_and_options_lines(rust_mongo: Any) -> None:
    """mongod 8.2.11 follows `MongoDB starting` with `Build Info` (23403),
    `Operating System` (51765) and `Options set by command line` (21951),
    all on `initandlisten` (measured 2026-11-07 and 2026-11-10 on a default
    mongod). This server wrote `MongoDB starting` alone until 2026-11-10."""
    assert _startup_ids(rust_mongo)[:4] == [4615611, 23403, 51765, 21951]


@pytest.mark.backlog_fixed("RM-305")
def test_startup_writes_the_storage_and_startup_complete_lines(rust_mongo: Any) -> None:
    """After the options, mongod 8.2.11 writes `Opening WiredTiger` (22315)
    and `WiredTiger opened` (4795906) as it opens the store, and ends its
    start on `initandlisten` with `mongod startup complete` (8423403),
    among about seventy more lines (measured 2026-11-10 on a default
    mongod). This server wrote none of the three until 2026-11-13."""
    ids = [i for i in _startup_ids(rust_mongo) if i in (22315, 4795906, 8423403)]
    assert ids == [22315, 4795906, 8423403]


def _startup_lines(client: Any) -> dict[int, dict]:
    """The lines the server wrote on `initandlisten`, by id."""
    return {
        e["id"]: e
        for e in map(json.loads, client.admin.command("getLog", "global")["log"])
        if e["ctx"] == "initandlisten"
    }


def _summary(lines: dict[int, dict]) -> dict:
    return lines[8423403]["attr"]["Summary of time elapsed"]


@pytest.mark.backlog_fixed("RM-305")
def test_startup_reads_an_unclean_shutdown_from_the_lock_file(tmp_path: Any) -> None:
    """mongod 8.2.11 keeps `mongod.lock` in its dbpath: its pid while it
    runs, emptied by a clean shutdown. On a start it writes `Detected unclean
    shutdown - Lock file is not empty` (22271, a warning naming `lockFile`)
    when the file still holds a pid, and `mongod startup complete` says
    `Startup from clean shutdown?`; its statistics carry
    `writeNewMetadataMillis` on a new dbpath and `validateMetadataMillis`
    on an existing one (measured 2026-11-13: a new dbpath, a restart after
    `shutdown`, a restart after SIGKILL). This server kept no lock file and
    wrote none of it until 2026-11-13."""
    import os
    import signal

    from tests.backlog.conftest import rust_mongo_server

    store = tmp_path / "store"
    lock = store / "mongod.lock"
    with rust_mongo_server(store) as client:
        lines = _startup_lines(client)
        assert lock.read_text() == f"{int(lock.read_text())}\n"
    assert 22271 not in lines
    assert _summary(lines)["Startup from clean shutdown?"] is True
    stats = _summary(lines)["Statistics"]
    assert "writeNewMetadataMillis" in stats and "validateMetadataMillis" not in stats
    assert lock.stat().st_size == 0, "a clean shutdown empties the lock file"

    with rust_mongo_server(store) as client:
        lines = _startup_lines(client)
        os.kill(int(lock.read_text()), signal.SIGKILL)
    assert 22271 not in lines
    assert _summary(lines)["Startup from clean shutdown?"] is True
    stats = _summary(lines)["Statistics"]
    assert "validateMetadataMillis" in stats and "writeNewMetadataMillis" not in stats

    with rust_mongo_server(store) as client:
        lines = _startup_lines(client)
    warning = lines[22271]
    assert (warning["s"], warning["c"], warning["msg"]) == (
        "W",
        "STORAGE",
        "Detected unclean shutdown - Lock file is not empty",
    )
    assert warning["attr"] == {"lockFile": str(lock)}
    assert _summary(lines)["Startup from clean shutdown?"] is False


@pytest.mark.backlog_fixed("RM-305")
def test_startup_writes_wiredtigers_own_messages(rust_mongo: Any) -> None:
    """Between `Opening WiredTiger` (22315) and `WiredTiger opened`
    (4795906) mongod 8.2.11 writes WiredTiger's own messages, each a
    `WiredTiger message` (22430) under `WTRECOV` / `WTEVICT` on
    `initandlisten`, from its `verbose=[recovery_progress:1,...]` and
    `json_output=(error,message)` configuration: the fourteen below on a new
    dbpath (measured 2026-12-08; the count was fourteen on 2026-11-13 too).
    This server wrote none until 2026-11-16, and only WiredTiger 11.2's four
    `WT_VERB_RECOVERY_PROGRESS` lines until it moved to mongod's WiredTiger
    12.0 (RM-611). Durations and file ids are normalised."""
    lines = [
        e
        for e in map(json.loads, rust_mongo.admin.command("getLog", "global")["log"])
        if e["ctx"] == "initandlisten"
    ]
    ids = [e["id"] for e in lines]
    between = lines[ids.index(22315) + 1 : ids.index(4795906)]
    assert between and all(e["id"] == 22430 for e in between), ids
    for e in between:
        assert e["msg"] == "WiredTiger message", e
        assert {"ts_sec", "ts_usec", "thread", "session_name", "msg"} <= e["attr"]["message"].keys()
    got = [
        (e["c"], e["attr"]["message"]["category"], re.sub(r"\d+", "N", e["attr"]["message"]["msg"]))
        for e in between
    ]
    recov, progress = "WT_VERB_RECOVERY", "WT_VERB_RECOVERY_PROGRESS"
    assert got == [
        ("WTRECOV", recov, "opening the WiredTiger library"),
        ("WTRECOV", recov, "connection configuration string parsing completed"),
        ("WTRECOV", recov, "starting WiredTiger utility threads"),
        ("WTRECOV", recov, "starting WiredTiger recovery"),
        ("WTRECOV", recov, "scanning metadata to find the largest file ID"),
        ("WTRECOV", recov, "largest file ID found in the metadata N"),
        (
            "WTRECOV",
            recov,
            "recovery log replay has successfully finished and ran for N milliseconds",
        ),
        ("WTRECOV", progress, "Set global recovery timestamp: (N, N)"),
        ("WTRECOV", progress, "Set global oldest timestamp: (N, N)"),
        (
            "WTRECOV",
            recov,
            "recovery was completed successfully and took Nms, including Nms for the log "
            "replay, Nms for the rollback to stable, and Nms for the checkpoint.",
        ),
        (
            "WTRECOV",
            progress,
            "recovery was completed successfully and took Nms, including Nms for the log "
            "replay, Nms for the rollback to stable, and Nms for the checkpoint.",
        ),
        ("WTEVICT", "WT_VERB_EVICTION", "starting eviction threads"),
        ("WTRECOV", recov, "WiredTiger utility threads started successfully"),
        ("WTRECOV", recov, "the WiredTiger library has successfully opened"),
    ], got


@pytest.mark.backlog_fixed("RM-305")
def test_startup_writes_the_recovery_timestamp_after_opening(rust_mongo: Any) -> None:
    """Right after `WiredTiger opened` (4795906) mongod 8.2.11 writes
    `WiredTiger recoveryTimestamp` (23987, `RECOVERY`) on `initandlisten`,
    `{t: 0, i: 0}` on a new dbpath (measured 2026-11-16 and 2026-11-17).
    This server went straight on until 2026-11-17."""
    ids = _startup_ids(rust_mongo)
    assert ids[ids.index(4795906) + 1] == 23987, ids
    line = next(
        e
        for e in map(json.loads, rust_mongo.admin.command("getLog", "global")["log"])
        if e["id"] == 23987
    )
    assert (line["s"], line["c"], line["msg"]) == ("I", "RECOVERY", "WiredTiger recoveryTimestamp")
    assert line["attr"] == {"recoveryTimestamp": {"$timestamp": {"t": 0, "i": 0}}}, line


@pytest.mark.backlog_fixed("RM-305")
def test_startup_writes_the_session_cache_line_after_recovery(rust_mongo: Any) -> None:
    """After `WiredTiger recoveryTimestamp` (23987) mongod 8.2.11 writes
    `WiredTiger session cache max value has been set` (9086700), half its
    `session_max` (measured 2026-11-17 and 2026-11-18 on a new dbpath). This
    server went straight on until 2026-11-18."""
    ids = _startup_ids(rust_mongo)
    assert ids[ids.index(23987) + 1] == 9086700, ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_opens_the_spill_wiredtiger_after_the_session_cache(rust_mongo: Any) -> None:
    """After `WiredTiger session cache max value has been set` (9086700)
    mongod 8.2.11 writes `Opening spill WiredTiger` (10158000), the spill
    engine's own 22430 messages and `Spill WiredTiger opened` (10158001)
    (measured 2026-11-18 on a new dbpath). This server went straight on,
    opening the engine only at the first spill."""
    ids = _startup_ids(rust_mongo)
    assert ids[ids.index(9086700) + 1] == 10158000, ids
    after = ids[ids.index(10158000) + 1 :]
    assert 10158001 in after, ids
    assert set(after[: after.index(10158001)]) <= {22430}, ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_initializes_the_durable_catalog_after_the_spill_engine(rust_mongo: Any) -> None:
    """After `Spill WiredTiger opened` (10158001) mongod 8.2.11 writes
    `Initializing durable catalog` (9529901), `Retrieving all idents from
    storage engine` (9529902) and `Initializing all collections in durable
    catalog` (9529903) (measured 2026-11-18 on a new dbpath), the first and
    last with the catalog's collection count (6 on a store holding six
    collections). This server wrote none of them until 2026-11-18."""
    ids = _startup_ids(rust_mongo)
    at = ids.index(10158001)
    assert ids[at + 1 : at + 4] == [9529901, 9529902, 9529903], ids
    lines = [json.loads(line) for line in rust_mongo.admin.command("getLog", "global")["log"]]
    first = next(e for e in lines if e["id"] == 9529901)
    last = next(e for e in lines if e["id"] == 9529903)
    assert first["attr"]["numRecords"] == last["attr"]["numEntries"] >= 0, (first, last)


@pytest.mark.backlog_fixed("RM-305")
def test_startup_drops_spill_idents_after_the_durable_catalog(rust_mongo: Any) -> None:
    """After `Initializing all collections in durable catalog` (9529903)
    mongod 8.2.11 writes `Dropping spill idents` (10682200, attr
    `numIdents`) on `initandlisten` before it listens (measured 2026-11-18,
    on a new dbpath and on a restart). This server did not write it until
    the spill engine's open counted the tables it dropped."""
    ids = _startup_ids(rust_mongo)
    assert 10682200 in ids[ids.index(9529903) :], ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_reports_flow_control_after_the_spill_idents(rust_mongo: Any) -> None:
    """After `Dropping spill idents` (10682200) mongod 8.2.11 writes
    `Flow Control is enabled on this deployment` (20536) on
    `initandlisten` (measured 2026-11-28 on a restart, after `Initializing
    cluster server parameters from disk`, 6608200). This server did not
    write it until 2026-11-28."""
    ids = _startup_ids(rust_mongo)
    assert 20536 in ids[ids.index(10682200) :], ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_reports_the_topology_version_observer_after_flow_control(
    rust_mongo: Any,
) -> None:
    """After `Flow Control is enabled on this deployment` (20536) and FTDC's
    `Initializing full-time diagnostic data capture` (20625), mongod 8.2.11
    writes `Starting the TopologyVersionObserver` (40440, REPL, no
    attributes) on `initandlisten`, then `Started TopologyVersionObserver`
    (40445) on the `TopologyVersionObserver` thread (measured 2026-11-28 on
    a restart). This server wrote neither until 2026-11-28."""
    ids = _startup_ids(rust_mongo)
    assert 40440 in ids[ids.index(20536) :], ids
    observer = [
        e["ctx"]
        for e in map(json.loads, rust_mongo.admin.command("getLog", "global")["log"])
        if e["id"] == 40445
    ]
    assert observer == ["TopologyVersionObserver"], observer


@pytest.mark.backlog_fixed("RM-305")
def test_startup_defers_the_mirroring_host_list_after_the_observer(rust_mongo: Any) -> None:
    """After `Started TopologyVersionObserver` (40445) mongod 8.2.11 writes
    `Defering computation of targeted mirroring host list since config is
    uninitialized` (10735900, COMMAND, no attributes) on `initandlisten`,
    the next line on that thread after 40440 (measured 2026-11-28 on a
    restart). This server did not write it until 2026-11-28."""
    ids = _startup_ids(rust_mongo)
    assert ids[ids.index(40440) + 1] == 10735900, ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_initializes_ftdc_between_flow_control_and_the_observer(rust_mongo: Any) -> None:
    """mongod 8.2.11 writes FTDC's `Initializing full-time diagnostic data
    capture` (20625) on `initandlisten` between `Flow Control is enabled on
    this deployment` (20536) and `Starting the TopologyVersionObserver`
    (40440) (measured 2026-11-28 on a restart). This server did not."""
    ids = _startup_ids(rust_mongo)
    assert 20625 in ids[ids.index(20536) : ids.index(40440)], ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_writes_no_cluster_parameters_line_as_a_replica_set(rust_mongo: Any) -> None:
    """A STANDALONE mongod 8.2.11 writes `Initializing cluster server
    parameters from disk` (6608200) just before `Flow Control is enabled on
    this deployment` (20536); one started with `--replSet`, as this server
    reports itself, writes no 6608200 at all, on a new store or a restart
    (measured 2026-11-29). The item had asked for the standalone's line."""
    assert 6608200 not in _startup_ids(rust_mongo)


@pytest.mark.backlog_fixed("RM-305")
def test_startup_clears_the_temp_directory_before_dropping_spill_idents(
    rust_mongo: Any,
) -> None:
    """mongod 8.2.11 writes `Clearing temp directory` (5071100, STORAGE, no
    attributes) on `initandlisten` as the line just before `Dropping spill
    idents` (10682200), standalone or with `--replSet`, on a new store and a
    restart (measured 2026-11-29), as it empties `<dbpath>/_tmp`. This
    server neither cleared it nor wrote the line."""
    ids = _startup_ids(rust_mongo)
    assert ids[ids.index(10682200) - 1] == 5071100, ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_reports_the_feature_compatibility_version(tmp_path: Any) -> None:
    """mongod 8.2.11 writes FCV's `current featureCompatibilityVersion value`
    (5853300, `REPL`) on `initandlisten` between `Initializing all
    collections in durable catalog` (9529903) and `Clearing temp directory`
    (5071100), with `featureCompatibilityVersion` `"unset"` on a new store
    and `"8.2"` on a restart, `context` `"startup"` (measured 2026-10-24 to
    2026-11-29, `--replSet`). This server did not write it until
    2026-11-29."""
    from tests.backlog.conftest import rust_mongo_server

    store = tmp_path / "store"
    for expected in ("unset", "8.2"):
        with rust_mongo_server(store) as client:
            lines = [
                e
                for e in map(json.loads, client.admin.command("getLog", "global")["log"])
                if e["ctx"] == "initandlisten"
            ]
        ids = [e["id"] for e in lines]
        assert ids.index(9529903) < ids.index(5853300) < ids.index(5071100), ids
        line = lines[ids.index(5853300)]
        assert (line["s"], line["c"], line["msg"]) == (
            "I",
            "REPL",
            "current featureCompatibilityVersion value",
        )
        assert line["attr"] == {"featureCompatibilityVersion": expected, "context": "startup"}


@pytest.mark.backlog_fixed("RM-305")
def test_startup_reports_the_wire_specification(tmp_path: Any) -> None:
    """mongod 8.2.11 writes `Updated wire specification` (4915702, `NETWORK`)
    on `initandlisten` just before FCV's `current
    featureCompatibilityVersion value` (5853300) when its store holds an FCV
    (a set initiated, then restarted cleanly or killed), and not there on a
    new `--replSet` store, whose FCV is `"unset"` (measured 2026-11-30; this
    test said a new store wrote it too until then, which is what only a
    standalone does). This server did not write it until 2026-11-30."""
    from tests.backlog.conftest import rust_mongo_server

    def spec(internal_min: int, outgoing_min: int) -> dict:
        return {
            "incomingExternalClient": {"minWireVersion": 0, "maxWireVersion": 27},
            "incomingInternalClient": {"minWireVersion": internal_min, "maxWireVersion": 27},
            "outgoing": {"minWireVersion": outgoing_min, "maxWireVersion": 27},
            "isInternalClient": True,
        }

    store = tmp_path / "store"
    with rust_mongo_server(store) as client:
        ids = _startup_ids(client)
    assert 5853300 in ids and 4915702 not in ids, ids
    with rust_mongo_server(store) as client:
        lines = [
            e
            for e in map(json.loads, client.admin.command("getLog", "global")["log"])
            if e["ctx"] == "initandlisten"
        ]
    ids = [e["id"] for e in lines]
    assert ids.count(4915702) == 1, ids
    at = ids.index(4915702)
    assert ids.index(9529903) < at and ids[at + 1] == 5853300, ids
    line = lines[at]
    assert (line["s"], line["c"], line["msg"]) == ("I", "NETWORK", "Updated wire specification")
    assert line["attr"] == {"oldSpec": spec(0, 6), "newSpec": spec(27, 27)}


def _wire_spec(internal_min: int, outgoing_min: int) -> dict:
    return {
        "incomingExternalClient": {"minWireVersion": 0, "maxWireVersion": 27},
        "incomingInternalClient": {"minWireVersion": internal_min, "maxWireVersion": 27},
        "outgoing": {"minWireVersion": outgoing_min, "maxWireVersion": 27},
        "isInternalClient": True,
    }


_INITIAL_FCV_LINES = [
    ("REPL", 20459, {"newVersion": "8.2"}),
    ("REPL", 5853300, {"featureCompatibilityVersion": "8.2", "context": "setFCV"}),
    ("NETWORK", 4915702, {"oldSpec": _wire_spec(0, 6), "newSpec": _wire_spec(27, 27)}),
]


def _fcv_lines(client: Any) -> list[dict]:
    """The FCV and wire specification lines, and the last of the start."""
    lines = map(json.loads, client.admin.command("getLog", "global")["log"])
    return [e for e in lines if e["id"] in (20459, 5853300, 4915702, 8423403)]


@pytest.mark.backlog_fixed("RM-305")
def test_a_new_set_reports_its_fcv_and_wire_specification(tmp_path: Any) -> None:
    """mongod 8.2.11 writes, on `ReplCoord-0` as a new set is initiated
    (after `mongod startup complete`), `Setting featureCompatibilityVersion`
    (20459), FCV's `current featureCompatibilityVersion value` (5853300)
    with `context` `"setFCV"` and version `"8.2"`, then `Updated wire
    specification` (4915702) (measured 2026-11-30). A restart initiates
    nothing and writes none there. This server, whose set is initiated as a
    new store opens, wrote none of them until 2026-11-30."""
    from tests.backlog.conftest import rust_mongo_server

    store = tmp_path / "store"
    with rust_mongo_server(store) as client:
        lines = _fcv_lines(client)
    ids = [e["id"] for e in lines]
    assert ids == [5853300, 8423403, 20459, 5853300, 4915702], lines
    initiated = lines[2:]
    assert {e["ctx"] for e in initiated} == {"ReplCoord-0"}, lines
    assert [(e["c"], e["id"], e["attr"]) for e in initiated] == _INITIAL_FCV_LINES
    with rust_mongo_server(store) as client:
        lines = _fcv_lines(client)
    assert [e["id"] for e in lines] == [4915702, 5853300, 8423403], lines
    assert {e["ctx"] for e in lines} == {"initandlisten"}, lines


@pytest.mark.backlog_fixed("RM-305")
def test_a_new_standalone_reports_its_fcv_and_wire_specification(tmp_path: Any) -> None:
    """A new STANDALONE mongod 8.2.11 writes its FCV on `initandlisten`, so
    the three lines a new set writes on `ReplCoord-0` come there, then
    4915702 again, its old specification now the new one, and the startup
    5853300 says `"8.2"` (measured 2026-11-30). This server wrote only the
    last, with `"unset"`, until then."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store", "--standalone") as client:
        lines = _fcv_lines(client)
    assert {e["ctx"] for e in lines} == {"initandlisten"}, lines
    assert lines[-1]["id"] == 8423403, lines
    assert [(e["c"], e["id"], e["attr"]) for e in lines[:-1]] == [
        *_INITIAL_FCV_LINES,
        ("NETWORK", 4915702, {"oldSpec": _wire_spec(27, 27), "newSpec": _wire_spec(27, 27)}),
        ("REPL", 5853300, {"featureCompatibilityVersion": "8.2", "context": "startup"}),
    ]


@pytest.mark.backlog_fixed("RM-305")
def test_startup_warns_that_access_control_is_off(rust_mongo: Any) -> None:
    """mongod 8.2.11 without `--auth` writes the warning `Access control is
    not enabled for the database. ...` (22120, `W`, `CONTROL`, tagged
    `startupWarnings`) on `initandlisten` between `Initializing all
    collections in durable catalog` (9529903) and FCV's 5853300 (measured
    2026-11-30, a new set and a new standalone). This server did not until
    then."""
    ids = _startup_ids(rust_mongo)
    assert 22120 in ids[ids.index(9529903) : ids.index(5853300)], ids
    line = _startup_lines(rust_mongo)[22120]
    assert (line["s"], line["c"], line["msg"], line["tags"]) == (
        "W",
        "CONTROL",
        "Access control is not enabled for the database. Read and write access to data and "
        "configuration is unrestricted",
        ["startupWarnings"],
    )
    assert "attr" not in line, line


def _startup_warning_ids(client: Any) -> list[int]:
    reply = client.admin.command("getLog", "startupWarnings")
    ids = [json.loads(line)["id"] for line in reply["log"]]
    assert reply["totalLinesWritten"] == len(ids), reply
    return ids


@pytest.mark.backlog_fixed("RM-305")
def test_startup_warnings_outlive_the_global_log(tmp_path: Any) -> None:
    """mongod 8.2.11 keeps its startup warnings in a log of their own:
    `getLog: "startupWarnings"` still returned 22120 after 7214 lines, when
    `getLog: "global"` no longer did (measured 2026-11-30). This server took
    them from its global log, which keeps the latest 5000 lines."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store") as client:
        assert 22120 in _startup_warning_ids(client)
        client.admin.command("profile", 0, slowms=-1)
        for _ in range(5200):
            client.admin.command("ping")
        client.admin.command("profile", 0, slowms=100)
        reply = client.admin.command("getLog", "global")
        assert reply["totalLinesWritten"] > 5200
        assert 22120 not in [json.loads(line)["id"] for line in reply["log"]]
        assert 22120 in _startup_warning_ids(client)


@pytest.mark.backlog_fixed("RM-305")
def test_startup_with_auth_does_not_warn_of_access_control(tmp_path: Any) -> None:
    """mongod 8.2.11 with `--auth` does not write 22120 (measured
    2026-11-30)."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store", "--auth") as client:
        # The localhost exception lets the first user be created.
        client.admin.command("createUser", "root", pwd="pw", roles=["root"])
        host, port = client.address
        with pymongo.MongoClient(host, port, username="root", password="pw") as root:
            ids = _startup_ids(root)
            warnings = _startup_warning_ids(root)
    assert 9529903 in ids and 22120 not in ids, ids
    assert 22120 not in warnings, warnings


@pytest.mark.backlog_fixed("RM-305")
def test_startup_warns_that_the_server_is_bound_to_localhost(rust_mongo: Any) -> None:
    """mongod 8.2.11 given no bind option writes the warning `This server is
    bound to localhost. ...` (22140, `W`, `CONTROL`, tagged
    `startupWarnings`) on `initandlisten` right after 22120; with
    `--bind_ip` (127.0.0.1 and localhost included) or `--bind_ip_all` it
    does not (measured 2026-11-30). This server did not write it until
    then."""
    ids = _startup_ids(rust_mongo)
    assert 22140 in ids[ids.index(9529903) : ids.index(5853300)], ids
    assert ids[ids.index(22120) + 1] == 22140, ids
    line = _startup_lines(rust_mongo)[22140]
    assert (line["s"], line["c"], line["msg"], line["tags"]) == (
        "W",
        "CONTROL",
        "This server is bound to localhost. Remote systems will be unable to connect to this "
        "server. Start the server with --bind_ip <address> to specify which IP addresses it "
        "should serve responses from, or with --bind_ip_all to bind to all interfaces. If this "
        "behavior is desired, start the server with --bind_ip 127.0.0.1 to disable this warning",
        ["startupWarnings"],
    )
    assert "attr" not in line, line
    assert _startup_warning_ids(rust_mongo) == [22120, 22140]


@pytest.mark.backlog_fixed("RM-305")
@pytest.mark.parametrize(
    "args, bind_ip",
    [
        (["--bind_ip", "127.0.0.1"], "127.0.0.1"),
        (["--bind_ip", "*"], "*"),
        (["--bind_ip_all"], "*"),
        (["--bind_ip_all", "--bind_ip", "127.0.0.1"], "*"),
        (["--bind_ip", "127.0.0.1", "--bind_ip_all"], "*"),
    ],
    ids=["address", "star", "all", "all-then-address", "address-then-all"],
)
def test_a_bind_option_turns_the_localhost_warning_off(
    tmp_path: Any, args: list[str], bind_ip: str
) -> None:
    """mongod 8.2.11 given a bind option does not write 22140. Its
    `--bind_ip_all` is `bindIp: "*"`, whichever side of `--bind_ip` it
    stands (measured 2026-11-30); this server did not take it."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store", *args, direct=True) as client:
        assert _startup_warning_ids(client) == [22120]
        parsed = client.admin.command("getCmdLineOpts")["parsed"]
        assert parsed["net"]["bindIp"] == bind_ip, parsed


@pytest.mark.backlog_fixed("RM-305")
def test_a_star_in_a_bind_ip_list_is_passed_over(tmp_path: Any) -> None:
    """mongod 8.2.11 with `--bind_ip 127.0.0.1,*` serves on 127.0.0.1 alone
    and warns (23021) that it found no address for `*` (measured
    2026-11-30); this server did not start."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store", "--bind_ip", "127.0.0.1,*", direct=True) as client:
        peer = _startup_lines(client)[23021]["attr"]["peer"]
        assert peer["errmsg"] == (
            f"Could not find address for *:{client.address[1]}: SocketException: resolve :: "
            "caused by :: Host not found (authoritative)"
        )


@pytest.mark.backlog_fixed("RM-305")
def test_startup_says_what_it_listens_on(rust_mongo: Any) -> None:
    """mongod 8.2.11 writes `Listening on` (23015, `I`, `NETWORK`, `{address:
    "127.0.0.1:<port>"}`) on `listener` for each address, before `Waiting
    for connections` (23016) (measured 2026-11-30). This server wrote only
    23016 until 2026-12-01."""
    lines = [json.loads(e) for e in rust_mongo.admin.command("getLog", "global")["log"]]
    listener = [e for e in lines if e["ctx"] == "listener"]
    ids = [e["id"] for e in listener]
    assert 23015 in ids[: ids.index(23016)], ids
    # The bound address, not the client's: a member with no bind option
    # names itself `localhost` (RM-1090) but listens on 127.0.0.1.
    port = rust_mongo.address[1]
    addresses = [e["attr"]["address"] for e in listener if e["id"] == 23015]
    assert f"127.0.0.1:{port}" in addresses, addresses


@pytest.mark.backlog_fixed("RM-305")
def test_a_restart_says_the_oplog_visibility_thread_starts(tmp_path: Any) -> None:
    """mongod 8.2.11, restarted as a set's member, writes `Oplog visibility
    thread is starting` (12035900, `I`, `STORAGE`, no attributes) on
    `initandlisten`, between `Initializing all collections in durable
    catalog` (9529903) and `Dropping spill idents` (10682200) (measured
    2026-12-01, Ubuntu 24.04 x86_64). This server did not write it."""
    from tests.backlog.conftest import rust_mongo_server

    store = tmp_path / "store"
    with rust_mongo_server(store) as client:
        client.admin.command("ping")
    with rust_mongo_server(store) as client:
        lines = [json.loads(e) for e in client.admin.command("getLog", "global")["log"]]
    entries = [e for e in lines if e["ctx"] == "initandlisten"]
    ids = [e["id"] for e in entries]
    between = entries[ids.index(9529903) + 1 : ids.index(10682200)]
    found = [(e["s"], e["c"], e["msg"], e.get("attr")) for e in between if e["id"] == 12035900]
    assert found == [("I", "STORAGE", "Oplog visibility thread is starting", None)]


@pytest.mark.backlog_fixed("RM-940")
def test_a_wildcard_bind_advertises_the_host_name(tmp_path: Any) -> None:
    """mongod 8.2.11 with `--bind_ip_all` or `--bind_ip 0.0.0.0`, initiated
    without a configuration, names its member by the machine's host name
    (`Mac.lan:62487`), never 0.0.0.0, which a remote client takes for itself
    (measured 2026-11-30). This server advertised 0.0.0.0. A direct
    connection reads what it names whether or not this machine can reach its
    own host name."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store", "--bind_ip_all", direct=True) as client:
        hello = client.admin.command("hello")
        expected = f"{socket.gethostname()}:{client.address[1]}"
        assert (hello["me"], hello["hosts"]) == (expected, [expected])


@pytest.mark.backlog_fixed("RM-1090")
def test_a_default_bind_advertises_localhost(tmp_path: Any) -> None:
    """mongod 8.2.11 with no bind option, initiated without a configuration,
    names its member `localhost:<port>` (measured 2026-11-30). This server
    advertises 127.0.0.1."""
    from tests.backlog.conftest import rust_mongo_server

    with rust_mongo_server(tmp_path / "store", direct=True) as client:
        hello = client.admin.command("hello")
        expected = f"localhost:{client.address[1]}"
        assert (hello["me"], hello["hosts"]) == (expected, [expected])


@pytest.mark.backlog_fixed("RM-919")
def test_each_get_log_line_ends_with_a_newline(rust_mongo: Any) -> None:
    """Every string mongod 8.2.11's `getLog` returns, from either log, ends
    with a newline (measured 2026-11-30: 84 of 84 from `global`, 2 of 2
    from `startupWarnings`). This server's ended at the closing brace."""
    for name in ("global", "startupWarnings"):
        log = rust_mongo.admin.command("getLog", name)["log"]
        assert log, name
        assert all(line.endswith("}\n") for line in log), (name, log[-1])


def _op_msg(sock: socket.socket, command: dict, request_id: int) -> dict:
    body = struct.pack("<I", 0) + b"\x00" + bson.encode(command)
    sock.sendall(struct.pack("<iiii", 16 + len(body), request_id, 0, 2013) + body)
    header = sock.recv(16, socket.MSG_WAITALL)
    length = struct.unpack("<i", header[:4])[0]
    return bson.decode(sock.recv(length - 16, socket.MSG_WAITALL)[5:])


@pytest.mark.backlog_fixed("RM-386")
def test_a_command_that_fails_to_parse_is_not_the_first_command(rust_mongo: Any) -> None:
    """mongod 8.2.11 times `Received first command on ingress connection`
    (6788700) from the first command it PARSES: after `hello`, a `{find: 1}`
    (refused for its namespace) is passed over and the line is written by
    the `ping` a second later, with `elapsedMillis` about 1000 (measured
    2026-11-07). This server counted the `find`, at about 0, until the line
    moved to where the command is about to run."""
    host, port = rust_mongo.address
    with socket.create_connection((host, port)) as sock:
        local_host, local_port = sock.getsockname()[:2]
        local = f"{local_host}:{local_port}"
        client = {"driver": {"name": "rm386", "version": "1"}, "os": {"type": "Darwin"}}
        _op_msg(sock, {"hello": 1, "client": client, "$db": "admin"}, 1)
        _op_msg(sock, {"find": 1, "$db": "admin"}, 2)
        time.sleep(1.0)
        _op_msg(sock, {"ping": 1, "$db": "admin"}, 3)
    lines = [json.loads(line) for line in rust_mongo.admin.command("getLog", "global")["log"]]
    thread = next(e["ctx"] for e in lines if e["id"] == 51800 and e["attr"]["remote"] == local)
    elapsed = [
        e["attr"]["elapsedMillis"] for e in lines if e["id"] == 6788700 and e["ctx"] == thread
    ]
    assert len(elapsed) == 1 and elapsed[0] >= 900, elapsed


# Commands whose handler refuses them for a field, as mongod's IDL parse does
# (measured 8.2.11, 2026-11-10): each is passed over by mongod's 6788700.
_REFUSED_IN_PARSE = {
    "find-unknown-field": {"find": "c", "bogus": 1, "$db": "rm386"},
    "insert-documents-int": {"insert": "c", "documents": 1, "$db": "rm386"},
    "aggregate-unknown-stage": {
        "aggregate": "c",
        "pipeline": [{"$bogus": 1}],
        "cursor": {},
        "$db": "rm386",
    },
    "ping-lsid-int": {"ping": 1, "lsid": 1, "$db": "admin"},
}


@pytest.mark.backlog_fixed("RM-386")
def test_a_command_its_handler_fails_to_parse_is_not_the_first_command(rust_mongo: Any) -> None:
    """mongod 8.2.11 passes over, for `Received first command on ingress
    connection` (6788700), a command its IDL parse refuses -- an unknown
    field (40415), a field of the wrong type (14), an unknown pipeline stage
    (40324), an `lsid` that is not a document (14) -- and the next command
    writes the line (measured 2026-11-10). This server parsed these inside
    the command's run, after the line, so it counted each, until the
    handlers' parse ran ahead of the command."""
    host, port = rust_mongo.address
    passed_over = {}
    for name, command in _REFUSED_IN_PARSE.items():
        with socket.create_connection((host, port)) as sock:
            local_host, local_port = sock.getsockname()[:2]
            local = f"{local_host}:{local_port}"
            client = {"driver": {"name": "rm386", "version": "1"}, "os": {"type": "Darwin"}}
            _op_msg(sock, {"hello": 1, "client": client, "$db": "admin"}, 1)
            _op_msg(sock, command, 2)
            time.sleep(0.3)
            _op_msg(sock, {"ping": 1, "$db": "admin"}, 3)
        lines = [json.loads(line) for line in rust_mongo.admin.command("getLog", "global")["log"]]
        thread = next(e["ctx"] for e in lines if e["id"] == 51800 and e["attr"]["remote"] == local)
        elapsed = [
            e["attr"]["elapsedMillis"] for e in lines if e["id"] == 6788700 and e["ctx"] == thread
        ]
        passed_over[name] = len(elapsed) == 1 and elapsed[0] >= 250
    assert passed_over == dict.fromkeys(_REFUSED_IN_PARSE, True)


@pytest.mark.backlog_fixed("RM-025")
def test_fcv_80_refuses_a_feature_82_added(rust_mongo: Any) -> None:
    """mongod 8.2.11 at FCV 8.0 refuses `$sigmoid` (added in 8.2) with 224
    QueryFeatureNotAllowed."""
    expected = (
        "err",
        224,
        "Invalid $project :: caused by :: $sigmoid is not allowed in the current feature "
        "compatibility version. See "
        "https://docs.mongodb.com/master/release-notes/8.0-compatibility/"
        "#feature-compatibility for more information.",
    )
    rust_mongo.drop_database("rm025")
    db = rust_mongo.rm025
    db.s.insert_one({"x": 1})
    rust_mongo.admin.command("setFeatureCompatibilityVersion", "8.0", confirm=True)
    try:
        got = mongo_answer(
            lambda: list(db.s.aggregate([{"$project": {"_id": 0, "r": {"$sigmoid": 1}}}]))
        )
    finally:
        rust_mongo.admin.command("setFeatureCompatibilityVersion", "8.2", confirm=True)
    assert got == expected


@pytest.mark.backlog_fixed("RM-026")
def test_dbhash_includes_timeseries_buckets(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's `dbHash` lists `system.buckets.<name>` for a
    time-series collection."""
    answers = {}
    for name, db in _both(rust_mongo, mongod, "rm026"):
        db.create_collection("ts", timeseries={"timeField": "t"})
        db.ts.insert_one({"t": datetime.datetime(2026, 1, 1), "v": 1})
        answers[name] = sorted(db.command("dbHash")["collections"])
    assert answers["rust"] == answers["mongod"]


# A `--noscripting` mongod 8.2.11's answer to `mapReduce` with a named `out`
# (measured 2026-10-20): the refusal this server gives by Joe's decision.
NO_SCRIPTING_MAP_REDUCE = (
    "err",
    31264,
    "Executor error during MapReduce command on namespace: rm027.k :: caused by :: "
    "Cannot run server-side javascript without the javascript engine enabled",
)


@pytest.mark.backlog_fixed("RM-027")
def test_commands_mongod_runs(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs `compact` (with `force: true`, which a replica-set
    primary needs too) and `setParameter notablescan`. `mapReduce` with a
    named `out` is refused as a mongod with no JavaScript engine refuses it
    (Joe, 2026-10-16: no JavaScript engine). (`reIndex` is left out: mongod
    refuses it on a replica-set member, which is what the Rust server
    reports itself as.)"""
    answers = {}
    for name, db in _both(rust_mongo, mongod, "rm027"):
        db.k.insert_one({"x": 1})
        client = db.client
        answers[name] = [
            mongo_answer(lambda db=db: db.command("compact", "k", force=True)["ok"]),
            mongo_answer(
                lambda c=client: _strip(c.admin.command("setParameter", 1, notablescan=False))
            ),
        ]
    assert answers["rust"] == answers["mongod"]
    db = rust_mongo["rm027"]
    got = mongo_answer(
        lambda: db.command(
            "mapReduce",
            "k",
            map="function() { emit(this.x, 1); }",
            reduce="function(k, v) { return Array.sum(v); }",
            out="mrout",
        )
    )
    assert got == NO_SCRIPTING_MAP_REDUCE
