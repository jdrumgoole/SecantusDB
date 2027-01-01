"""Gap tests for what RM-390 left open on 2026-11-10: a write of many whose
plan reads an index, or whose plan the planner has to choose, that runs out
of `maxTimeMS` before it has written anything.

The store's own candidates are now read a page at a time and each page
written before the next is read, so a collection scan out of time keeps
what it wrote. A contested plan is now tried over what its candidates
reach, and the winner streamed into the write (2026-11-13). The router's
RecordIds of an index, read for a clustered collection, still come whole
before the first write.

The reference is mongod 8.2.11, asked live (`mongod_rs`, a one-member
replica set); the Rust server is `secantusd-mdb` (`rust_mongo`).
"""

from __future__ import annotations

import os
import re
import time
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer

DOCS = 100_000

# What the last `_write_out_of_time` saw, for an assertion's message: a run
# that regressed under load (RM gate, 2026-11-23, not reproduced in 44 loops
# of these tests at load up to 54, nor in 25 repeats of mongod) left only
# `REGRESSED RM-390`, with no word of which test or how far its write got.
SEEN: dict[str, Any] = {}

# A run that wrote nothing is one the machine held off the CPU past the
# budget before its first interrupt check, and is made again, up to this
# many times. mongod 8.2.11 does the same under the same hold (measured
# 2026-12-12, a `deleteMany` of 100,000 clustered documents through index
# `a_1`, `maxTimeMS: 30`, the process stopped for 100 ms of every 101 ms
# with SIGSTOP / SIGCONT): 4 of 40 runs wrote 0 documents, the other 36
# 48 to 100. This server's runs wrote 0 in none of 40 there and in none
# of 30 under sixteen busy loops, but did once in the RM gate's 12 pytest
# workers (2026-12-12; elapsed 275 ms of a 30 ms budget, load 6.8). The
# defect this guards against, a read of every candidate before the first
# write, writes nothing in EVERY run (about 1.25 s each), so six runs that
# all wrote nothing fail, naming each one's elapsed time and load.
ATTEMPTS = 6


#: Plans over a field `b` of 3 and 4 by turns: their filter and index.
_HALVES: dict[str, tuple[dict, list]] = {
    "clustered-equality": ({"b": 3}, [("b", 1)]),
    "clustered-equality-prefix": ({"b": 3}, [("b", 1), ("a", 1)]),
    "clustered-and": ({"$and": [{"a": {"$gte": 0}}, {"b": {"$gte": 0}}]}, [("a", 1)]),
    "clustered-or": ({"$or": [{"a": {"$lt": 50_000}}, {"a": {"$gte": 50_000}}]}, [("a", 1)]),
}

_BOX = [[0, 0], [49.5, 100]]
_POLYGON = [[[0, -1], [60, -1], [60, 85], [0, 85], [0, -1]]]

#: The shapes RM-390 still had unprobed (2026-12-17), each over a clustered
#: collection and an ordinary one: the field `b` each document holds, the
#: index, and the filter. About half the documents match each filter.
_FIELDS: dict[str, tuple[Any, list, dict]] = {
    "in-null": (lambda i: 3 + i % 2, [("b", 1)], {"b": {"$in": [3, None]}}),
    "in-document": (
        lambda i: {"x": 3 + i % 2},
        [("b", 1)],
        {"b": {"$in": [{"x": 3}, {"x": 9}]}},
    ),
    "in-array": (lambda i: [3 + i % 2], [("b", 1)], {"b": {"$in": [[3], [9]]}}),
    "in-regex": (
        lambda i: f"s{3 + i % 2}",
        [("b", 1)],
        {"b": {"$in": [re.compile("^s3"), re.compile("^s9")]}},
    ),
    "elemmatch": (
        lambda i: [{"x": 3 + i % 2}],
        [("b.x", 1)],
        {"b": {"$elemMatch": {"x": 3}}},
    ),
    "geo-2d": (
        lambda i: [i % 100, i // 1000],
        [("b", "2d")],
        {"b": {"$geoWithin": {"$box": _BOX}}},
    ),
    "geo-2dsphere": (
        lambda i: {"type": "Point", "coordinates": [i % 100 - 40, (i // 1000) % 80]},
        [("b", "2dsphere")],
        {"b": {"$geoWithin": {"$geometry": {"type": "Polygon", "coordinates": _POLYGON}}}},
    ),
}
_SHAPES = [f"{kind}-{shape}" for kind in ("clustered", "normal") for shape in _FIELDS]


def _write_out_of_time(client: Any, plan: str, op: str, budget: int = 30) -> tuple:
    """`_write_out_of_time_once`, made again while it wrote nothing (up to
    `ATTEMPTS` times); the answer of the last run."""
    key = type(client).__name__ + str(id(client))
    runs: list = []
    for _ in range(ATTEMPTS):
        answer = _write_out_of_time_once(client, plan, op, budget)
        runs.append(SEEN[key])
        SEEN[key] = runs
        if answer[1] or answer[0] != ("err", 50):
            break
    return answer


def _by_mongod(client: Any, plan: str, op: str, budget: int = 30) -> tuple:
    """`_write_out_of_time` of the reference, given twice the time again while
    it wrote nothing. What is asked of mongod is that it stops part-way, not
    that it starts within a budget: under this suite's twelve workers it
    deleted none of 100,000 in six runs of 8 ms (2027-01-01). This server's
    budget is not raised."""
    for longer in (1, 2, 4, 8):
        answer = _write_out_of_time(client, plan, op, budget * longer)
        if answer != (("err", 50), False):
            break
    return answer


def _seen() -> str:
    """`SEEN` as text, which pytest prints whole, each run's numbers first."""
    lines = [
        f"{who} {r['plan']} {r['op']}: budget {r['budget_ms']} ms, took {r['elapsed_ms']} ms,"
        f" wrote {r['written']}, load {r['loadavg']}, {r['answer']}"
        for who, runs in SEEN.items()
        for r in (runs if isinstance(runs, list) else [runs])
    ]
    return "\n".join(["", *lines])


def _write_out_of_time_once(client: Any, plan: str, op: str, budget: int = 30) -> tuple:
    """An updateMany (`$inc: {n: 1}`) or a deleteMany of 100,000 documents
    with `maxTimeMS: budget`, its read `plan`: `clustered-index` reads index
    `a_1` of a collection clustered by `_id`, `clustered-compound` reads
    compound index `a_1_b_1` of one, `clustered-in` reads index `b_1` of one
    over an `$in` of points, `contested` has indexes `a_1` and
    `b_1` both able to answer it. Its error code, and whether it had
    written some documents but not all."""
    db = client["rm390"]
    db.drop_collection("c")
    if plan.startswith("clustered"):
        db.create_collection("c", clusteredIndex={"key": {"_id": 1}, "unique": True})
    shape = _FIELDS.get(plan.split("-", 1)[1]) if plan in _SHAPES else None
    for start in range(0, DOCS, 10_000):
        db.c.insert_many(
            [
                {
                    "_id": i,
                    "a": i,
                    "b": shape[0](i) if shape else (3 + i % 2) if plan in _HALVES else i % 7,
                    "n": 0,
                }
                for i in range(start, start + 10_000)
            ]
        )
    if shape:
        query = shape[2]
        db.c.create_index(shape[1])
    elif plan in _HALVES:
        query, index = _HALVES[plan]
        db.c.create_index(index)
    elif plan == "clustered-in":
        db.c.create_index("b")
        query = {"b": {"$in": list(range(7))}}
    elif plan == "clustered-compound":
        db.c.create_index([("a", 1), ("b", 1)])
        query = {"a": {"$gte": 0}, "b": {"$gte": 0}}
    else:
        db.c.create_index("a")
    if plan == "contested":
        db.c.create_index("b")
        query = {"a": {"$gte": 0}, "b": {"$gte": 0}}
    elif plan == "clustered-index":
        query = {"a": {"$gte": 0}}
    if op == "update":
        command = {
            "update": "c",
            "updates": [{"q": query, "u": {"$inc": {"n": 1}}, "multi": True}],
            "maxTimeMS": budget,
        }
    else:
        command = {"delete": "c", "deletes": [{"q": query, "limit": 0}], "maxTimeMS": budget}
    started = time.monotonic()
    answer = mongo_answer(lambda: db.command(command))
    elapsed_ms = round((time.monotonic() - started) * 1000)
    left = db.c.count_documents({"n": 0} if op == "update" else {})
    written = DOCS - left
    SEEN[type(client).__name__ + str(id(client))] = {
        "plan": plan,
        "op": op,
        "budget_ms": budget,
        "answer": answer,
        "written": written,
        "elapsed_ms": elapsed_ms,
        # Windows has no load average to record.
        "loadavg": os.getloadavg() if hasattr(os, "getloadavg") else None,
    }
    return answer[:2], 0 < written < DOCS


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
def test_a_write_of_many_out_of_time_keeps_what_it_wrote_whatever_its_plan(
    rust_mongo: Any, mongod_rs: Any, op: str
) -> None:
    """mongod 8.2.11 writes each document as its plan returns it, so an
    updateMany or deleteMany out of `maxTimeMS` part-way has written some,
    whatever the plan (measured 2026-11-10: through index `a_1` of a
    clustered collection 4,599 updated and 11,280 deleted of 100,000). This
    server read the index's every RecordId before it wrote one, and a
    budget spent there wrote nothing; a bounded read of one field's index
    now reads a page at a time into the write."""
    theirs = _by_mongod(mongod_rs, "clustered-index", op)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    assert _write_out_of_time(rust_mongo, "clustered-index", op) == theirs, _seen()


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
def test_a_contested_write_of_many_out_of_time_keeps_what_it_wrote(
    rust_mongo: Any, mongod_rs: Any, op: str
) -> None:
    """mongod 8.2.11 tries a contested plan over what its candidates reach
    and then writes each document the winner returns, so an updateMany or
    deleteMany out of `maxTimeMS` part-way has written some (measured
    2026-11-10: 1,536 updated and 10,030 deleted of 100,000). This server
    read every match to choose the plan before it wrote one, and a budget
    spent there wrote nothing; it now tries the plan as mongod does and
    streams the winner into the write."""
    # 150 ms, not the 30 the gap was measured with: the plan trial before a
    # streaming write's first document took about 30 ms in this server's
    # debug build here and more on CI's runner, where at 30 ms it wrote
    # nothing (PR #2722, 2026-11-13). Reading every match before the first
    # write, the behaviour this guards against, costs about 1.25 s in that
    # build, so 150 ms still tells the two apart; mongod 8.2.11 stops
    # part-way at 150 ms too.
    theirs = _by_mongod(mongod_rs, "contested", op, budget=150)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    # This server gets 400 ms: at 150 CI's debug build still wrote nothing
    # (PR #2764, 2026-11-15). 400 is about 13 times its first write here and
    # under a third of reading every match first, which costs 1.25 s here
    # and more on CI.
    assert _write_out_of_time(rust_mongo, "contested", op, budget=400) == theirs, _seen()


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
def test_a_write_of_many_through_a_compound_index_out_of_time_keeps_what_it_wrote(
    rust_mongo: Any, mongod_rs: Any, op: str
) -> None:
    """The same write through compound index `a_1_b_1` of a clustered
    collection: mongod 8.2.11 writes as its plan returns and stops
    part-way. This server's router read a compound index's RecordIds
    whole before the first write, and a budget spent there wrote
    nothing; a filter no index covers whole now reads its one field's
    index a page at a time into the write."""
    theirs = _by_mongod(mongod_rs, "clustered-compound", op)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    assert _write_out_of_time(rust_mongo, "clustered-compound", op) == theirs, _seen()


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
def test_a_write_of_many_through_an_in_out_of_time_keeps_what_it_wrote(
    rust_mongo: Any, mongod_rs: Any, op: str
) -> None:
    """The same write through index `b_1` of a clustered collection, its
    filter an `$in` of the seven values `b` takes: mongod 8.2.11 writes as
    its plan returns and stops part-way. This server read the `$in`'s every
    RecordId before the first write, and a budget spent there wrote
    nothing; an `$in` of plain scalars is now read a page at a time into
    the write."""
    theirs = _by_mongod(mongod_rs, "clustered-in", op)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    assert _write_out_of_time(rust_mongo, "clustered-in", op) == theirs, _seen()


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
@pytest.mark.parametrize("plan", list(_HALVES))
def test_a_write_of_many_through_an_equality_and_or_or_out_of_time_keeps_what_it_wrote(
    rust_mongo: Any, mongod_rs: Any, plan: str, op: str
) -> None:
    """The same write through an equality (plain, or the prefix of a
    compound index), an `$and` and an `$or` over a clustered collection:
    mongod 8.2.11 writes as its plan returns and stops part-way, and so does
    this server (probed 2026-12-16; the backlog item had these as read
    whole, and none of them was)."""
    theirs = _by_mongod(mongod_rs, plan, op, 8)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    assert _write_out_of_time(rust_mongo, plan, op, 8) == theirs, _seen()


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
@pytest.mark.parametrize("plan", _SHAPES)
def test_a_write_of_many_through_the_remaining_shapes_out_of_time_keeps_what_it_wrote(
    rust_mongo: Any, mongod_rs: Any, plan: str, op: str
) -> None:
    """The same write through an `$in` holding a null, a document, an array
    or a regex, an `$elemMatch` and a geo filter, over a clustered and an
    ordinary collection (the shapes RM-390 had not probed): mongod 8.2.11
    writes as its plan returns and stops part-way, and so does this server
    now. It did not for an `$in` of arrays, an `$elemMatch` or a geo region:
    the planner read every document for the multikey paths of their index
    before the statement's first write (mongod keeps them in its catalog);
    a row that records them, or an index on one geo field, no longer is."""
    theirs = _by_mongod(mongod_rs, plan, op, 8)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    assert _write_out_of_time(rust_mongo, plan, op, 8) == theirs, _seen()


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("plan", ["normal-geo-2d", "normal-geo-2dsphere", "normal-in-regex"])
def test_a_delete_of_many_through_a_plan_that_cannot_stream_out_of_time_keeps_what_it_wrote(
    rust_mongo: Any, mongod_rs: Any, plan: str
) -> None:
    """mongod 8.2.11 deletes each document its plan returns, so a deleteMany
    of 100,000 documents out of `maxTimeMS: 8` has deleted some (measured
    2026-12-17, a geo region and an `$in` of regexes over an ordinary
    collection). This server, in a replica set, read every match first for
    the order mongod deletes them in, and deleted none; the store's paged
    read of these plans is that order (`delete_order`), so it deletes as it
    reads
    (`tests/mongod_live/test_delete_order_through_geo_and_regex_plans.py`)."""
    theirs = _by_mongod(mongod_rs, plan, "delete", 8)
    assert theirs == (("err", 50), True), f"{theirs} {_seen()}"
    assert _write_out_of_time(rust_mongo, plan, "delete", 8) == theirs, _seen()


_MISSING = object()
_MIXED_VALUES: list = [
    _MISSING, None, 3, 4, [3], [], [None], [[3]], [[3], 4], {"x": 3}, {"x": [3]}, {},
    "s3", "s9", ["s3", 5], [{"x": 3}, {"x": 4}], [{"x": None}], [{"y": 1}], [3, 4], 3.0,
    re.compile("^s3"), [re.compile("^s3")],
]  # fmt: skip
_MIXED_POINTS: list = [
    _MISSING, None, [1, 1], [10, 10], [49.5, 0], [60, 0], [-5, 5], [200, 4], [7, 99], {"x": 1},
    {"type": "Point", "coordinates": [10, 10]}, {"type": "Point", "coordinates": [70, 10]},
    {"type": "Point", "coordinates": [-10, 10]}, {"type": "Point", "coordinates": [59, 84]},
    {"type": "LineString", "coordinates": [[1, 1], [2, 2]]},
]  # fmt: skip
_MIXED: dict[str, tuple[list, list, Any]] = {
    "in-null": (_MIXED_VALUES, [("b", 1)], {"b": {"$in": [3, None]}}),
    "in-null-only": (_MIXED_VALUES, [("b", 1)], {"b": {"$in": [None]}}),
    "eq-null": (_MIXED_VALUES, [("b", 1)], {"b": {"$eq": None}}),
    "in-document": (_MIXED_VALUES, [("b", 1)], {"b": {"$in": [{"x": 3}, {}]}}),
    "in-array": (_MIXED_VALUES, [("b", 1)], {"b": {"$in": [[3], [], 4]}}),
    "in-array-nested": (_MIXED_VALUES, [("b", 1)], {"b": {"$in": [[[3]], [None]]}}),
    "eq-array": (_MIXED_VALUES, [("b", 1)], {"b": {"$eq": [3, 4]}}),
    "in-regex": (_MIXED_VALUES, [("b", 1)], {"b": {"$in": [re.compile("^s3"), 4]}}),
    "in-array-desc": (_MIXED_VALUES, [("b", -1)], {"b": {"$in": [[3], None, 4]}}),
    "elemmatch": (_MIXED_VALUES, [("b.x", 1)], {"b": {"$elemMatch": {"x": 3}}}),
    "elemmatch-range": (_MIXED_VALUES, [("b.x", 1)], {"b": {"$elemMatch": {"x": {"$gte": 3}}}}),
    "elemmatch-value": (_MIXED_VALUES, [("b", 1)], {"b": {"$elemMatch": {"$gte": 3, "$lt": 4}}}),
    "geo-2d": (_MIXED_POINTS, [("b", "2d")], {"b": {"$geoWithin": {"$box": _BOX}}}),
    "geo-2dsphere": (
        _MIXED_POINTS,
        [("b", "2dsphere")],
        {"b": {"$geoWithin": {"$geometry": {"type": "Polygon", "coordinates": _POLYGON}}}},
    ),
}


def _mixed_ids(client: Any, clustered: bool, shape: str, op: str) -> Any:
    """The `_id`s an updateMany (or deleteMany) of `shape` touched over a small
    collection of mixed values, and what it answered."""
    values, index, query = _MIXED[shape]
    db = client["rm390_mixed"]
    db.drop_collection("c")
    if clustered:
        db.create_collection("c", clusteredIndex={"key": {"_id": 1}, "unique": True})
    db.c.insert_many(
        [{"_id": i} if v is _MISSING else {"_id": i, "b": v} for i, v in enumerate(values)]
    )
    try:
        db.c.create_index(index)
    except Exception as e:  # an index mongod refuses on this data is part of the answer
        return ("index", getattr(e, "code", None))
    if op == "update":
        res = db.command(
            {"update": "c", "updates": [{"q": query, "u": {"$set": {"hit": 1}}, "multi": True}]}
        )
        answer = (res["n"], res["nModified"])
        touched = sorted(d["_id"] for d in db.c.find({"hit": 1}))
    else:
        res = db.command({"delete": "c", "deletes": [{"q": query, "limit": 0}]})
        answer = (res["n"],)
        touched = sorted(set(range(len(values))) - {d["_id"] for d in db.c.find({})})
    return answer, touched


@pytest.mark.backlog_fixed("RM-390")
@pytest.mark.parametrize("op", ["update", "delete"])
@pytest.mark.parametrize("clustered", [True, False])
@pytest.mark.parametrize("shape", list(_MIXED))
def test_a_paged_write_through_the_remaining_shapes_touches_what_mongod_touches(
    rust_mongo: Any, mongod_rs: Any, shape: str, clustered: bool, op: str
) -> None:
    """Paging these reads (an `$in` / `$eq` of a null, document, array or
    regex, an `$elemMatch`, a geo region) into the write must reach every
    document the whole read did: over mixed values, missing fields,
    arrays and nested arrays, the write touches the documents mongod
    8.2.11 does."""
    theirs = _mixed_ids(mongod_rs, clustered, shape, op)
    assert _mixed_ids(rust_mongo, clustered, shape, op) == theirs
