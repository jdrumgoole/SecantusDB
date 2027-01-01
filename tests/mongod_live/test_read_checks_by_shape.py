"""The lock grants, execution admissions and interrupt checks a read's
`Slow query` line counts, for shapes the query layer, the slot-based engine
and the classic stages divide between them, compared with mongod (8.2.11,
2027-01-01). `test_interrupt_checks.py` says what makes a check.

Every shape is run twice, as its second run may follow a cached plan, and its
cursor read to the end: each command's line is compared."""

from __future__ import annotations

import datetime
import itertools
import json
from typing import Any

import pytest

from tests.mongod_live.conftest import same

_DB = "checks_by_shape"
_START = datetime.datetime(2026, 1, 1)
_NUMBERS = itertools.count()


def _seed(client: Any) -> None:
    client.drop_database(_DB)
    db = client[_DB]
    db.c.insert_many([{"_id": i, "a": i % 5, "s": (i * 7) % 40} for i in range(40)])
    db.c.create_index("a")
    db.f.insert_many([{"_id": i, "b": i % 4} for i in range(12)])
    db.big.insert_many(
        [{"_id": i, "a": i % 5, "s": (i * 7) % 400, "k": i, "l": [1, 2]} for i in range(300)]
    )
    db.big.create_index("a")
    db.big.create_index("s")
    for i in range(6):
        db[f"f{i}"].insert_many([{"_id": n, "b": n % 4} for n in range(12)])
    db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.insert_many(
        [{"t": _START + datetime.timedelta(minutes=i * 30), "m": i % 3, "x": i} for i in range(30)]
    )
    db.two.insert_many([{"_id": i, "a": i % 5, "b": i % 4} for i in range(40)])
    db.two.create_index("a")
    db.two.create_index([("a", 1), ("b", 1)])
    views = {
        "v": ("c", [{"$match": {"a": {"$gt": 0}}}]),
        "v_project": ("v", [{"$project": {"a": 1}}]),
        "v_missing": ("missing", []),
        "v_group": ("c", [{"$group": {"_id": "$a"}}]),
        "v_lookup": ("c", [_join("f")]),
        "v_ts": ("ts", []),
        "v_ts_match": ("ts", [{"$match": {"m": 1}}]),
        "v_ts_set": ("v_ts", [{"$set": {"z": 1}}]),
    }
    for name, (on, pipeline) in views.items():
        db.command("create", name, viewOn=on, pipeline=pipeline)


def _join(foreign: str) -> dict[str, Any]:
    return {"$lookup": {"from": foreign, "localField": "a", "foreignField": "b", "as": "q"}}


def _sub(foreign: str, *pipeline: Any) -> dict[str, Any]:
    return {"$lookup": {"from": foreign, "pipeline": list(pipeline), "as": "q"}}


def _union(coll: str, *pipeline: Any) -> dict[str, Any]:
    return {"$unionWith": {"coll": coll, "pipeline": list(pipeline)} if pipeline else coll}


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs_no_yield: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs_no_yield):
        _seed(client)
    return rust_mongo, mongod_rs_no_yield


def _lines(client: Any, commands: list[dict[str, Any]]) -> list[Any]:
    """Each command's (interrupt checks, global IS grants, admissions), its
    `getMore`s' after it."""
    db, comments = client[_DB], []

    def run(command: dict[str, Any]) -> Any:
        comments.append(f"shape {next(_NUMBERS)}")
        return db.command({**command, "comment": comments[-1]})

    db.command("profile", 0, slowms=-1)
    try:
        for command in commands:
            for _ in range(2):
                cursor = run(command).get("cursor", {})
                while cursor.get("id"):
                    coll = cursor["ns"].split(".", 1)[1]
                    cursor = run({"getMore": cursor["id"], "collection": coll})["cursor"]
        log = [json.loads(line) for line in client.admin.command("getLog", "global")["log"]]
    finally:
        db.command("profile", 0, slowms=100)
    slow = {
        line["attr"]["command"].get("comment"): line["attr"]
        for line in log
        if line.get("msg") == "Slow query" and "command" in line["attr"]
    }
    return [
        (
            slow[c].get("numInterruptChecks"),
            slow[c].get("locks", {}).get("Global", {}).get("acquireCount", {}).get("r"),
            slow[c].get("queues", {}).get("execution", {}).get("admissions"),
        )
        for c in comments
    ]


def _aggregate(coll: str, *pipeline: Any, batch: int | None = None) -> dict[str, Any]:
    cursor = {} if batch is None else {"batchSize": batch}
    return {"aggregate": coll, "pipeline": list(pipeline), "cursor": cursor}


def _compare(seeded: tuple[Any, Any], *commands: dict[str, Any]) -> None:
    ours, theirs = (_lines(client, list(commands)) for client in seeded)
    assert all(checks for checks, _, _ in theirs), theirs
    same(ours, theirs)


_SET = {"$set": {"z": 1}}
_ONE = {"$match": {"a": 1}}
_BY_A = {"$group": {"_id": "$a"}}
_BY_K = {"$group": {"_id": "$k", "n": {"$sum": 1}}}
_KEEP = {"$project": {"a": 1, "k": 1}}
_DOWN = {"$sort": {"k": -1}}
_COUNT = {"$count": "n"}
_UNWIND = {"$unwind": "$l"}


@pytest.mark.parametrize("batch", [None, 0])
@pytest.mark.parametrize(
    "pipeline",
    [
        [_KEEP, _BY_A],
        [_ONE, _KEEP, _BY_A],
        [_KEEP, _ONE, _BY_A],
        [{"$match": {"a": {"$gt": 0}}}, {"$project": {"a": 1}}, _BY_A],
        [{"$project": {"a": {"$add": ["$a", 1]}}}, _BY_A],
        [_KEEP, {"$limit": 7}, _BY_A],
        [_KEEP, _BY_A, {"$project": {"_id": 1}}],
    ],
    ids=str,
)
def test_a_projection_ahead_of_a_group(
    seeded: tuple[Any, Any], pipeline: list[Any], batch: int | None
) -> None:
    _compare(seeded, _aggregate("c", *pipeline, batch=batch))


@pytest.mark.parametrize("coll", ["v_project", "v"])
def test_a_group_over_a_view(seeded: tuple[Any, Any], coll: str) -> None:
    _compare(seeded, _aggregate(coll, _BY_A))


@pytest.mark.parametrize("batch", [None, 0, 3])
@pytest.mark.parametrize(
    "sub",
    [
        *([name] for name in ("missing", "v_missing", "v", "v_group", "v_lookup")),
        *([name] for name in ("ts", "v_ts", "v_ts_match", "v_ts_set")),
        ["v_missing", _SET],
        ["v_group", _SET],
        ["v_lookup", _SET],
        ["v", _BY_A],
        ["v_ts", _SET],
        ["v_ts_match", {"$match": {"x": {"$gt": 4}}}],
        ["missing", _BY_A],
        ["missing", _UNWIND, _COUNT],
        ["missing", _join("f")],
    ],
    ids=str,
)
def test_a_union_of_a_view_or_a_missing_collection(
    seeded: tuple[Any, Any], sub: list[Any], batch: int | None
) -> None:
    _compare(seeded, _aggregate("c", _union(*sub), batch=batch))


@pytest.mark.parametrize("batch", [None, 0, 150])
@pytest.mark.parametrize(
    "stages",
    [
        [_BY_K],
        [_BY_K, _SET],
        [_ONE, _BY_K],
        [_KEEP, _BY_K],
        [_BY_K, {"$sort": {"_id": 1}}],
        [_BY_K, _COUNT],
        [_BY_K, {"$limit": 40}],
        [{"$limit": 70}, _BY_K],
        [{"$sortByCount": "$a"}],
        [_COUNT],
        [_DOWN],
        [_DOWN, {"$limit": 50}],
        [_DOWN, _SET],
        [_SET, _DOWN],
        [_SET, _BY_K],
        [_SET, _COUNT],
        [_UNWIND, _DOWN],
        [_UNWIND, _COUNT],
        [_join("f")],
        [_join("f"), _SET],
        [_SET, _join("f")],
        [_ONE, _SET, _join("f")],
        [{"$limit": 70}, _join("f")],
        [_union("big", _BY_A)],
    ],
    ids=str,
)
def test_a_union_whose_stages_block_or_join(
    seeded: tuple[Any, Any], stages: list[Any], batch: int | None
) -> None:
    _compare(seeded, _aggregate("c", _union("big", *stages), batch=batch))


@pytest.mark.parametrize(
    "pipeline",
    [
        [_union("big", _BY_K), _SET],
        [_union("big", _BY_K), {"$limit": 60}],
        [_union("big", _BY_K), {"$match": {"n": 1}}],
        [_union("big", _BY_A), _union("big", _COUNT)],
        [_union("missing"), _union("big")],
        [_union("v_ts"), _SET],
        [_union("v_ts_match"), {"$match": {"x": {"$gt": 4}}}],
    ],
    ids=str,
)
def test_stages_behind_a_union(seeded: tuple[Any, Any], pipeline: list[Any]) -> None:
    _compare(seeded, _aggregate("c", *pipeline))


@pytest.mark.parametrize("behind", [[_SET], [{"$sort": {"_id": 1}}]], ids=str)
@pytest.mark.parametrize(
    "ahead",
    [[{"$limit": 70}], [{"$skip": 5}, {"$limit": 70}], [_ONE, {"$limit": 50}]],
    ids=str,
)
def test_a_limited_group_is_loaded_at_once(
    seeded: tuple[Any, Any], ahead: list[Any], behind: list[Any]
) -> None:
    _compare(seeded, _aggregate("big", *ahead, _BY_K, *behind))


@pytest.mark.parametrize(
    ("foreign", "joins"),
    [
        ("f0", [[_join("f0")]]),
        ("f1", [[_ONE, _SET, _join("f1")]]),
        ("f2", [[_SET, {"$limit": 9}, _join("f2"), _SET]]),
        ("f3", [[_union("big", _ONE, _SET, _join("f3"))]]),
        ("f4", [[_ONE, _sub("f4", {"$match": {"b": 1}})], [_ONE, _SET, _join("f4")]]),
        ("f5", []),
    ],
    ids=["slot-based", "classic", "classic-limited", "in-a-union", "both", "none"],
)
def test_a_join_and_a_sub_pipeline_of_its_shape_share_a_plan(
    seeded: tuple[Any, Any], foreign: str, joins: list[Any]
) -> None:
    """What a join on `b` cached serves a sub-pipeline that matches `b`."""
    _compare(
        seeded,
        *(_aggregate("big", *join) for join in joins),
        _aggregate("big", _ONE, _sub(foreign, {"$match": {"b": 1}})),
    )


@pytest.mark.parametrize(
    ("foreign", "pipeline"),
    [
        ("v_group", []),
        ("v_group", [{"$match": {"_id": 1}}]),
        ("c", [_BY_A]),
        ("c", [_ONE, _BY_A]),
        ("c", [_BY_A, {"$match": {"_id": 1}}]),
        ("c", [_SET, _BY_A]),
        ("c", [{"$sort": {"s": 1}}]),
    ],
    ids=str,
)
def test_a_sub_pipeline_that_groups(
    seeded: tuple[Any, Any], foreign: str, pipeline: list[Any]
) -> None:
    _compare(seeded, _aggregate("f", _sub(foreign, *pipeline)))


@pytest.mark.parametrize("field", ["_id", "a"])
@pytest.mark.parametrize("foreign", ["v", "v_group", "v_lookup", "v_missing"])
def test_a_join_over_a_view(seeded: tuple[Any, Any], foreign: str, field: str) -> None:
    join = {"$lookup": {"from": foreign, "localField": "b", "foreignField": field, "as": "q"}}
    _compare(seeded, _aggregate("f", join))


@pytest.mark.parametrize("batch", [None, 0])
@pytest.mark.parametrize("sort", [{"a": 1}, {"a": 1, "b": 1}, {"a": -1, "b": -1}], ids=str)
@pytest.mark.parametrize("match", [{"a": {"$gt": 1}}, {"a": 1}, {"a": {"$gt": 1}, "b": 1}], ids=str)
def test_a_sorted_group_tries_every_index(
    seeded: tuple[Any, Any], match: dict[str, Any], sort: dict[str, int], batch: int | None
) -> None:
    group = {"$group": {"_id": "$a", "f": {"$first": "$b"}}}
    _compare(seeded, _aggregate("two", {"$match": match}, {"$sort": sort}, group, batch=batch))
