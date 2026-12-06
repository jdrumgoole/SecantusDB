"""Tests found while working RM-909 (2026-12-01): which predicates a scan of
a compound, sparse or multikey index decides. Expected answers are the live
mongod's (measured on 8.2.11)."""

from __future__ import annotations

from typing import Any

import pytest
from bson.codec_options import CodecOptions, DatetimeConversion

# The bounds of `$type: "date"` are dates `datetime` cannot hold.
ANY_DATE: CodecOptions = CodecOptions(datetime_conversion=DatetimeConversion.DATETIME_AUTO)

PLAIN = [{"_id": i, "a": i % 10, "b": i % 7} for i in range(200)]
ARRAYS = [
    *({"_id": i, "a": [i, 2], "b": i} for i in range(9)),
    {"_id": 9, "b": 1},
    {"_id": 10, "a": None},
    {"_id": 11, "a": []},
    {"_id": 12, "a": [None]},
]
DOTTED = [
    {"_id": 0, "b": 1},
    {"_id": 1, "a": None},
    {"_id": 2, "a": [1]},
    {"_id": 3, "a": {"b": 1}},
    {"_id": 4, "a": [{"b": 1}, {}]},
    {"_id": 5, "a": {"b": [None, 1]}},
    *({"_id": i, "a": [i, 2]} for i in range(6, 15)),
]


def _fill(client: Any, docs: list, keys: list, **options: Any) -> None:
    client.drop_database("rm909")
    client.rm909.c.insert_many([dict(d) for d in docs])
    client.rm909.c.create_index(keys, **options)


def _plan(stage: dict) -> list:
    inputs = [stage.get("inputStage"), *stage.get("inputStages", [])]
    return [
        stage["stage"],
        stage.get("filter"),
        stage.get("indexBounds"),
        *(_plan(s) for s in inputs if s),
    ]


def _explain(client: Any, command: dict) -> tuple:
    """The winning plan, and the keys and documents it examined."""
    reply = client.rm909.command(
        "explain", command, verbosity="executionStats", codec_options=ANY_DATE
    )
    stats = reply["executionStats"]
    plan = _plan(reply["queryPlanner"]["winningPlan"])
    return plan, stats["totalKeysExamined"], stats["totalDocsExamined"]


def _count(client: Any, q: dict) -> tuple:
    command = {"count": "c", "query": q}
    return (*_explain(client, command), client.rm909.command(command)["n"])


@pytest.mark.backlog_fixed("RM-909")
@pytest.mark.parametrize("arrays", ["a", "b"])
def test_an_inexact_predicate_over_a_multikey_index_is_fetched(
    rust_mongo: Any, mongod: Any, arrays: str
) -> None:
    """mongod 8.2.11 filters no predicate on the scan of an index that is
    multikey on ANY field, in an `$or` or outside one; this server looked at
    the predicate's own field, and covered what mongod fetches."""
    docs = [{**d, arrays: [d[arrays], 4]} if d["_id"] % 20 == 0 else d for d in PLAIN]
    for client in (rust_mongo, mongod):
        _fill(client, docs, [("a", 1), ("b", 1)])
    for pred in ({"$type": "int"}, {"$type": "string"}, {"$regex": "x"}, {"$mod": [2, 1]}):
        q = {"a": 3, "b": pred}
        commands: list[dict] = [
            {"find": "c", "filter": q},
            {"find": "c", "filter": q, "projection": {"_id": 0, "b": 1}},
            {"find": "c", "filter": q, "sort": {"b": 1}},
            {"find": "c", "filter": {"$or": [q, {"a": 5, "b": 2}]}},
            {"count": "c", "query": q},
        ]
        for command in commands:
            assert _explain(rust_mongo, command) == _explain(mongod, command), command


@pytest.mark.backlog_fixed("RM-990")
@pytest.mark.parametrize("arrays", ["", "a"])
def test_an_object_or_date_type_is_decided_by_its_bounds(
    rust_mongo: Any, mongod: Any, arrays: str
) -> None:
    """mongod 8.2.11 rechecks neither `$type: "object"` nor `$type: "date"`,
    multikey or not; this server filtered both."""
    docs = [{**d, arrays: [d[arrays], 4]} if arrays and d["_id"] < 9 else d for d in PLAIN]
    for client in (rust_mongo, mongod):
        _fill(client, docs, [("a", 1), ("b", 1)])
    for kind in ("object", "date"):
        for q in ({"a": {"$type": kind}}, {"a": 3, "b": {"$type": kind}}):
            command = {"find": "c", "filter": q}
            assert _explain(rust_mongo, command) == _explain(mongod, command), command
            assert _count(rust_mongo, q) == _count(mongod, q), q


@pytest.mark.backlog_fixed("RM-991")
def test_exists_over_a_compound_sparse_index_is_rechecked(rust_mongo: Any, mongod: Any) -> None:
    """A sparse `{a: 1, b: 1}` holds a key for `{b: 1}`, so mongod 8.2.11
    rechecks `a: {$exists: true}`. This server did not, and its count took
    in the document without `a`."""
    docs = [*PLAIN[:40], {"_id": 900, "b": 1}, {"_id": 901, "a": None}]
    for client in (rust_mongo, mongod):
        _fill(client, docs, [("a", 1), ("b", 1)], sparse=True)
    q = {"a": {"$exists": True}}
    assert _count(mongod, q)[-1] == 41
    assert _count(rust_mongo, q) == _count(mongod, q)
    for command in (
        {"find": "c", "filter": q},
        {"find": "c", "filter": q, "projection": {"_id": 0, "a": 1}},
    ):
        assert _explain(rust_mongo, command) == _explain(mongod, command), command


@pytest.mark.backlog_fixed("RM-992")
@pytest.mark.parametrize("a", [1, -1])
@pytest.mark.parametrize("b", [1, -1])
def test_a_count_scan_is_one_run_of_keys(rust_mongo: Any, mongod: Any, a: int, b: int) -> None:
    """mongod 8.2.11 counts with a `COUNT_SCAN` only over points, then one
    range, then unbounded fields, and a field after an exclusive end takes
    the other end of its bounds. This server took any single intervals, and
    printed the fields after an exclusive end as after an inclusive one."""
    for client in (rust_mongo, mongod):
        _fill(client, PLAIN, [("a", a), ("b", b)])
    for q in (
        {"a": {"$gt": 3}},
        {"a": {"$lt": 5}},
        {"a": {"$gt": 2, "$lt": 5}},
        {"a": {"$gte": 2, "$lte": 5}},
        {"a": 3, "b": {"$gt": 2}},
        {"a": {"$gt": 3}, "b": 5},
    ):
        assert _count(rust_mongo, q) == _count(mongod, q), q


@pytest.mark.backlog_fixed("RM-993")
def test_exists_over_a_multikey_sparse_index_is_exact(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 counts `$exists: true` with a `COUNT_SCAN` of a sparse
    multikey `a_1`, and finds it with no filter; this server rechecked it."""
    for client in (rust_mongo, mongod):
        _fill(client, ARRAYS, [("a", 1)], sparse=True)
    q = {"a": {"$exists": True}}
    command = {"find": "c", "filter": q}
    assert (_explain(rust_mongo, command), _count(rust_mongo, q)) == (
        _explain(mongod, command),
        _count(mongod, q),
    )


@pytest.mark.backlog_fixed("RM-993")
def test_a_sparse_dotted_multikey_index_holds_mongods_keys(rust_mongo: Any, mongod: Any) -> None:
    """A scan of a sparse multikey `a.b_1` for `$exists: true` examined more
    keys and documents here than on mongod 8.2.11: the explain executor's
    model of the index keyed a null for `[6, 2]` and `{}` under `a.b`."""
    for client in (rust_mongo, mongod):
        _fill(client, DOTTED, [("a.b", 1)], sparse=True)
    for q in ({"a.b": {"$exists": True}}, {"a.b": None}):
        command = {"find": "c", "filter": q}
        assert _explain(rust_mongo, command) == _explain(mongod, command), q
        assert _count(rust_mongo, q) == _count(mongod, q), q


@pytest.mark.backlog_fixed("RM-1089")
def test_validate_counts_a_sparse_indexs_keys(rust_mongo: Any, mongod: Any) -> None:
    """`validate` on mongod 8.2.11 counts 4 keys in a sparse `a.b_1` over
    these documents; this server counted a null for `[{b: 1}, {}]`'s `{}`,
    which a sparse index does not hold. Fixed 2026-12-06."""
    found = []
    for client in (rust_mongo, mongod):
        _fill(client, DOTTED, [("a.b", 1)], sparse=True)
        found.append(client.rm909.command("validate", "c")["keysPerIndex"])
    assert found[0] == found[1]


@pytest.mark.backlog_fixed("RM-994")
@pytest.mark.parametrize("q", [{"a": None}, {"a": {"$in": [None, 3]}}])
def test_a_count_of_null_over_a_multikey_index_fetches_nothing(
    rust_mongo: Any, mongod: Any, q: dict
) -> None:
    """mongod 8.2.11 counts null from a multikey index's keys alone; this
    server fetched each document and rechecked it. Fixed 2026-12-01."""
    for client in (rust_mongo, mongod):
        _fill(client, ARRAYS, [("a", 1)])
    assert _count(rust_mongo, q) == _count(mongod, q)


@pytest.mark.backlog_fixed("RM-995")
def test_a_count_over_empty_bounds_examines_no_key(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 examines no key for a count over empty bounds; this
    server reported one."""
    for client in (rust_mongo, mongod):
        _fill(client, PLAIN, [("a", 1), ("b", 1)])
    q = {"a": {"$gte": 99, "$lt": 5}}
    assert _count(rust_mongo, q) == _count(mongod, q)


@pytest.mark.backlog_fixed("RM-996")
@pytest.mark.parametrize(
    ("keys", "q"),
    [
        ([("a", -1), ("b", 1)], {"a": {"$gte": 3}, "b": {"$lt": 5}}),
        ([("a", 1), ("b", 1)], {"a": {"$lte": 5}, "b": {"$lt": 5}}),
        ([("a", 1), ("b", 1)], {"a": {"$gte": 2, "$lte": 5}, "b": {"$lt": 5}}),
        ([("a", 1), ("b", 1)], {"a": {"$gte": 2, "$lt": 5}, "b": {"$lt": 5}}),
        ([("a", 1), ("b", 1)], {"a": {"$lte": 5}, "b": {"$gt": 2}}),
        ([("a", 1), ("b", -1)], {"a": {"$lte": 5}, "b": {"$lt": 5}}),
    ],
)
def test_a_descending_scan_examines_mongods_keys(
    rust_mongo: Any, mongod: Any, keys: list, q: dict
) -> None:
    """mongod 8.2.11 ends a scan at a key past a later field's bounds when
    the earlier field is on the inclusive end of its last range; this server
    ended there only on a point, and examined one key more (108 against 107
    for the first case)."""
    for client in (rust_mongo, mongod):
        _fill(client, PLAIN, keys)
    assert _count(rust_mongo, q) == _count(mongod, q)
