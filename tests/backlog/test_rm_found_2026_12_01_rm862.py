"""Found 2026-12-01 working RM-862: what index keys decide for a read that
needs no field of its documents."""

from __future__ import annotations

from typing import Any

import pytest

DB = "rm862"

NULLS: list[dict] = [
    {"m": None},
    {"m": {"$in": [1, None]}},
    {"m": {"$gte": None}},
    {"m": {"$lte": None}},
]


def _setup(client: Any, docs: list[dict], key: list) -> Any:
    db = client[DB]
    db.drop_collection("c")
    db.c.insert_many([dict(d) for d in docs])
    db.c.create_index(key)
    return db


def _stages(plan: dict) -> list:
    out = []
    while plan:
        out.append((plan["stage"], plan.get("filter")))
        plan = plan.get("inputStage", {})
    return out


def _count(client: Any, docs: list[dict], field: str) -> Any:
    db = _setup(client, docs, [(field, 1)])
    out = []
    for query in NULLS:
        query = {field: query["m"]}
        reply = db.command("explain", {"count": "c", "query": query}, verbosity="queryPlanner")
        plan = reply["queryPlanner"]["winningPlan"]
        out.append((db.command("count", "c", query=query)["n"], _stages(plan)))
    return out


@pytest.mark.backlog_fixed("RM-1020")
@pytest.mark.parametrize(
    ("field", "docs"),
    [
        ("b", [{"b": 1}, {"b": None}, {}, {"b": "x"}]),
        ("m", [{"m": [None, None, 1]}, {"m": []}, {"m": None}, {}, {"m": 1}, {"m": [[]]}]),
        ("p.q", [{"p": [{"q": 1}, {}]}, {"p": []}, {"p": [1]}, {"p": 5}, {}]),
        ("p.q", [{"p": {"q": [1, 2]}}, {"p": {"q": None}}, {"p": {"q": []}}, {}]),
    ],
    ids=["plain", "multikey", "dotted-array", "dotted-leaf-array"],
)
def test_count_takes_null_from_the_index(
    rust_mongo: Any, mongod: Any, field: str, docs: list[dict]
) -> None:
    """mongod 8.2.11 counts null (and `$gte` / `$lte` null) from the keys of
    a multikey index too, and rechecks the document only on a dotted path
    through an array; this server fetched for `$gte` / `$lte` null and over
    any multikey index. Fixed 2026-12-01."""
    assert _count(rust_mongo, docs, field) == _count(mongod, docs, field)


def _pipeline_plan(client: Any, docs: list[dict], key: list, query: dict) -> Any:
    db = _setup(client, docs, key)
    cmd = {"aggregate": "c", "pipeline": [{"$match": query}, {"$count": "n"}], "cursor": {}}
    reply = db.command("explain", cmd, verbosity="queryPlanner")
    cursor = reply["stages"][0]["$cursor"] if "stages" in reply else reply
    plan = cursor["queryPlanner"]["winningPlan"]
    return reply["explainVersion"], _stages(plan.get("queryPlan", plan))


PLAIN = [{"b": i % 3, "m": [i, i + 1], "p": {"q": i}} for i in range(20)]


@pytest.mark.backlog_fixed("RM-1021")
def test_count_stage_over_several_points_is_a_bare_ixscan(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs `{$match: {b: {$in: [1, 2]}}}, {$count: "n"}` over
    `b_-1` in SBE as a `GROUP` over the `IXSCAN`; this server printed the
    classic `FETCH`. Fixed 2026-12-01 (the slot program:
    tests/mongod_live/test_sbe_fetch_explain.py)."""
    args = (PLAIN, [("b", -1)], {"b": {"$in": [1, 2]}})
    assert _pipeline_plan(rust_mongo, *args) == _pipeline_plan(mongod, *args)


@pytest.mark.backlog_fixed("RM-1018")
@pytest.mark.parametrize(
    ("key", "query"),
    [
        ([("b", 1), ("z", 1)], {"b": 1}),
        ([("m", 1)], {"m": 3}),
        ([("p.q", 1)], {"p.q": 3}),
    ],
    ids=["compound", "multikey", "dotted"],
)
def test_count_stage_over_other_indexes_runs_in_sbe(
    rust_mongo: Any, mongod: Any, key: list, query: dict
) -> None:
    """mongod 8.2.11 explains a `$count` over a compound, multikey or dotted
    index as an SBE `GROUP` over a `COUNT_SCAN`; this server printed the
    classic `FETCH` over `IXSCAN`. Fixed 2026-12-05 (the slot program:
    tests/mongod_live/test_sbe_count_key_scan_explain.py)."""
    args = (PLAIN, key, query)
    assert _pipeline_plan(rust_mongo, *args) == _pipeline_plan(mongod, *args)


def _profiled(client: Any) -> Any:
    db = _setup(client, PLAIN, [("b", -1)])
    db.command("profile", 0)
    db.drop_collection("system.profile")
    db.command("profile", 2)
    try:
        list(db.c.aggregate([{"$match": {"b": {"$in": [1, 2]}}}, {"$count": "n"}]))
    finally:
        db.command("profile", 0)
    entry = db["system.profile"].find_one({"command.aggregate": "c"})
    return entry and (entry["keysExamined"], entry["docsExamined"], entry["planSummary"])


@pytest.mark.backlog_fixed("RM-1019")
def test_count_stage_over_several_points_reads_no_document(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 runs a `$count` over several points of an index from
    its keys alone (`docsExamined: 0`, 13 keys); this server fetched each
    document and examined the key past the bounds."""
    assert _profiled(rust_mongo) == _profiled(mongod)
