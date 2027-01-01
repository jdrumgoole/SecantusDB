"""What a read examines: the keys and documents `system.profile` records, the
index it uses and the plan cache entry it leaves, on this server and on mongod
8.2.11. The bounds are the ones a scan seeks through (two ranges, `$in`,
`$ne`), read as documents, as a `count` and as a `$group` that reads no field.
"""

from __future__ import annotations

import random
from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "examined"
COMPOUND = {
    "b_1_a_1": [
        {"b": b, "a": a}
        for b in ({"$gt": 0}, {"$in": [0, 2]}, {"$ne": 1}, 1)
        for a in ({"$lt": 3}, {"$gt": 3, "$lt": 30}, {"$in": [1, 9]}, {"$ne": 5})
    ],
    "c_-1_b_1": [
        {"c": c, "b": b}
        for c in ({"$lt": 6}, {"$lte": 6}, {"$in": [1, 2]}, {"$gt": 2}, 3)
        for b in ({"$gt": 0}, {"$in": [0, 2]}, {"$ne": 1}, 1)
    ],
}
BACKWARD = {"b_1_a_1": {"b": -1, "a": -1}, "c_-1_b_1": {"c": 1, "b": -1}}
COUNT = {"$group": {"_id": None, "n": {"$sum": 1}}}
QUERIES: list[dict] = [
    {"a": {"$lt": 3}},
    {"a": {"$lt": 3}, "b": {"$gt": 0}},
    {"b": 1},
    {"b": {"$in": [0, 2]}},
    {"b": {"$in": [0, 2]}, "c": {"$lt": 6}},
    {"c": 3, "b": {"$ne": 1}},
    {"c": {"$in": [1, 2]}, "b": {"$in": [0, 2]}},
    {"d": None},
    {"d": {"$ne": None}},
    {"d": 2, "a": {"$ne": 5}},
    {"t": 2},
    {"t": 2, "a": {"$gte": 3, "$lt": 30}, "b": {"$in": [0, 2]}},
    {"t": {"$in": [1, 4]}, "c": {"$in": [1, 2]}},
    {"a": {"$ne": 5}, "d": {"$exists": True}, "b": {"$in": [0, 2]}},
    {"q": 1, "a": 3},
]
FRONTS: dict[str, list] = {
    "whole": [],
    "skipped": [{"$skip": 4}],
    "limited": [{"$limit": 9}],
    "paged": [{"$skip": 4}, {"$limit": 9}],
}


@pytest.fixture(scope="module", autouse=True)
def _filled(rust_mongo: Any, mongod: Any) -> None:
    rng = random.Random(3)
    docs = [
        {
            "_id": i,
            "a": rng.randrange(40),
            "b": rng.randrange(4),
            "c": rng.randrange(8),
            "t": [rng.randrange(5), rng.randrange(5)],
            **({"d": rng.randrange(5)} if rng.random() < 0.8 else {}),
        }
        for i in range(500)
    ]
    for client in (rust_mongo, mongod):
        client.drop_database(DB)
        db = client[DB]
        db.c.insert_many(docs)
        for keys in (
            "a",
            "b",
            [("b", 1), ("a", 1)],
            [("c", -1), ("b", 1)],
            "t",
            [("t", 1), ("b", 1)],
            "d",
            [("d", 1), ("a", 1)],
        ):
            db.c.create_index(keys)
        db.c.create_index("a", name="part", partialFilterExpression={"a": {"$gt": 10}})
        # Two indexes, so that a DISTINCT_SCAN is tried against other plans.
        db.z.insert_many([{k: v for k, v in d.items() if k != "t"} for d in docs])
        for keys in ("a", "c", [("c", -1), ("b", 1), ("a", 1)], [("b", 1), ("a", -1)]):
            db.z.create_index(keys)
        db.command({"profile": 2})


def _uses(db: Any) -> dict:
    return {s["name"]: s["accesses"]["ops"] for s in db.c.aggregate([{"$indexStats": {}}])}


def _run(client: Any, command: dict, times: int = 1) -> dict:
    """The command's answer, what it examined and which indexes it used, and
    the entries it left in an empty plan cache."""
    db = client[DB]
    db.command({"planCacheClear": "c"})
    before = _uses(db)
    seen = []
    for _ in range(times):
        reply = db.command(command)
        answer = reply["n"] if "n" in reply else reply["cursor"]["firstBatch"]
        [entry] = (
            db["system.profile"]
            .find({"ns": f"{DB}.c", f"command.{next(iter(command))}": "c"})
            .sort("$natural", -1)
            .limit(1)
        )
        seen.append(
            [answer, entry["keysExamined"], entry["docsExamined"], entry.get("planSummary")]
        )
    after = _uses(db)
    cached = [
        {"active": e["isActive"], "works": e["works"]}
        for e in db.c.aggregate([{"$planCacheStats": {}}])
    ]
    return {
        "seen": seen,
        "used": {name: n - before[name] for name, n in after.items() if n != before[name]},
        "cached": cached,
    }


@pytest.mark.parametrize("read", ["find", "backward", "count", "group"])
@pytest.mark.parametrize(
    ("hint", "query"), [(h, q) for h, qs in COMPOUND.items() for q in qs], ids=str
)
def test_bounds_a_scan_seeks_through(
    rust_mongo: Any, mongod: Any, hint: str, query: dict, read: str
) -> None:
    command: dict
    if read == "count":
        command = {"count": "c", "query": query, "hint": hint}
    elif read == "group":
        pipeline = [{"$match": query}, COUNT]
        command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}, "hint": hint}
    else:
        command = {"find": "c", "filter": query, "hint": hint, "batchSize": 1000}
        if read == "backward":
            command["sort"] = BACKWARD[hint]
    same(_run(rust_mongo, command), _run(mongod, command))


@pytest.mark.parametrize("query", QUERIES, ids=str)
def test_a_count(rust_mongo: Any, mongod: Any, query: dict) -> None:
    command = {"count": "c", "query": query}
    same(_run(rust_mongo, command, 3), _run(mongod, command, 3))


@pytest.mark.parametrize("front", list(FRONTS))
@pytest.mark.parametrize("query", QUERIES, ids=str)
def test_a_group_that_reads_no_field(rust_mongo: Any, mongod: Any, query: dict, front: str) -> None:
    pipeline = [{"$match": query}, *FRONTS[front], COUNT]
    command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    same(_run(rust_mongo, command, 3), _run(mongod, command, 3))


@pytest.mark.parametrize(
    "paging", [{}, {"skip": 3}, {"limit": 5}, {"skip": 3, "limit": 5}, {"limit": -4}], ids=str
)
@pytest.mark.parametrize(
    "hint", ["a_1", "b_1_a_1", "t_1", "_id_", "part", {"$natural": 1}], ids=str
)
@pytest.mark.parametrize(
    "query", [{}, {"a": 3}, {"a": {"$gt": 20}}, {"t": 2}, {"a": None}], ids=str
)
def test_a_hinted_count(rust_mongo: Any, mongod: Any, query: dict, hint: Any, paging: dict) -> None:
    command = {"count": "c", "query": query, "hint": hint, **paging}
    same(_run(rust_mongo, command), _run(mongod, command))


def _stages(node: Any, out: list) -> list:
    if isinstance(node, dict):
        if isinstance(node.get("stage"), str):
            out.append([node["stage"], node.get("indexName"), node.get("indexBounds")])
        for value in node.values():
            _stages(value, out)
    elif isinstance(node, list):
        for value in node:
            _stages(value, out)
    return out


@pytest.mark.parametrize("command", ["find", "count", "distinct", "delete"])
@pytest.mark.parametrize(
    "query",
    [{"a": 3}, {"a": {"$gt": 12}}, {"a": {"$gt": 5}}, {"a": {"$in": [3, 20]}, "b": 1}],
    ids=str,
)
def test_a_hinted_partial_index_the_query_does_not_imply(
    rust_mongo: Any, mongod: Any, query: dict, command: str
) -> None:
    asked: dict = {
        "find": {"find": "c", "filter": query, "hint": "part"},
        "count": {"count": "c", "query": query, "hint": "part"},
        "distinct": {"distinct": "c", "key": "a", "query": query, "hint": "part"},
        "delete": {"delete": "c", "deletes": [{"q": query, "limit": 0, "hint": "part"}]},
    }[command]
    explain = {"explain": asked, "verbosity": "queryPlanner"}
    same(*(_stages(client[DB].command(explain), []) for client in (rust_mongo, mongod)))


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("group", ["$b", "$a", None], ids=str)
@pytest.mark.parametrize(
    "query",
    [
        {"a": {"$gt": 3}, "b": {"$gt": 0}},
        {"a": {"$in": [3, 7]}, "b": 1},
        {"b": 1, "c": {"$lt": 4}},
    ],
    ids=str,
)
def test_a_contested_group_explained(
    rust_mongo: Any, mongod: Any, query: dict, group: Any, verbosity: str
) -> None:
    pipeline = [{"$match": query}, {"$group": {"_id": group, "n": {"$sum": 1}}}]
    explain = {
        "explain": {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
        "verbosity": verbosity,
    }
    same(*(_stages(client[DB].command(explain), []) for client in (rust_mongo, mongod)))


@pytest.mark.parametrize("times", [1, 3])
@pytest.mark.parametrize("pick", ["$first", "$last"])
@pytest.mark.parametrize(
    "query",
    [
        {"b": {"$gte": 0}, "a": {"$in": [1, 2, 3, 150]}},
        {"b": {"$gt": 0}, "c": {"$lt": 3}},
        {"b": {"$gte": 0}},
    ],
    ids=str,
)
def test_the_first_document_of_a_group_is_the_plans(
    rust_mongo: Any, mongod: Any, query: dict, pick: str, times: int
) -> None:
    """mongod tries its DISTINCT_SCAN against the query's other plans, and the
    document a group takes is the first of the plan that wins."""
    pipeline = [{"$match": query}, {"$group": {"_id": "$b", "d": {pick: "$_id"}}}]
    answers = []
    for client in (rust_mongo, mongod):
        client[DB].command({"planCacheClear": "z"})
        for _ in range(times):
            rows = list(client[DB].z.aggregate(pipeline))
        answers.append(sorted(rows, key=lambda row: row["_id"]))
    same(*answers)
