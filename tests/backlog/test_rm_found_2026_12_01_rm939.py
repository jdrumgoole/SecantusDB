"""Found while working RM-939 (2026-12-01)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.backlog.opdebug import fresh

FIRST = {"a": 1, "b": {"$gt": 2}}
SECOND = {"b": 3, "a": 1}
CONTAINED = [{"b": 3, "a": 1}, {"a": 2, "b": 4}]


def planned(client: Any, run: Callable[[Any], Any], op: list[str]) -> tuple:
    """What `run` answers, and its profile entry's plan and counts."""
    db = client[fresh("rm939")]
    try:
        db.g.create_index("a")
        db.g.create_index("b")
        db.g.insert_many([{"_id": i, "a": 1 if i % 2 else 2, "b": i % 10} for i in range(1000)])
        db.command("profile", 2)
        answer = run(db)
        db.command("profile", 0)
        entry = db["system.profile"].find_one({"ns": f"{db.name}.g", "op": {"$in": op}}) or {}
        counts = (entry.get("keysExamined"), entry.get("docsExamined"))
        return entry.get("planSummary"), counts, answer
    finally:
        client.drop_database(db.name)


READS: dict[str, Callable[[Any, dict], Any]] = {
    "aggregate": lambda db, q: [d["_id"] for d in db.g.aggregate([{"$match": q}])],
    "group": lambda db, q: sorted(
        d["_id"] for d in db.g.aggregate([{"$match": q}, {"$group": {"_id": "$b"}}])
    ),
    "count": lambda db, q: db.command("count", "g", query=q)["n"],
    "distinct": lambda db, q: sorted(db.g.distinct("b", q)),
}


@pytest.mark.backlog_fixed("RM-939")
@pytest.mark.parametrize("read", list(READS))
@pytest.mark.parametrize("expr", [{}, {"$expr": {"$gt": ["$b", 0]}}], ids=["plain", "expr"])
def test_a_contested_or_names_the_plan_that_ran(
    rust_mongo: Any, mongod: Any, read: str, expr: dict
) -> None:
    """mongod 8.2.11 names each branch's winner, with an `$expr` or none, and
    a `distinct` of `b` tries the branches as a `find` does (600 keys,
    measured 2026-12-01). This server named the catalog's choice, and its
    `distinct` read `b`'s index for both branches (800 keys)."""
    query = {"$or": [{**FIRST, **expr}, SECOND]}
    rust, real = (
        planned(c, lambda db: READS[read](db, query), ["command"]) for c in (rust_mongo, mongod)
    )
    assert real[0] == "IXSCAN { a: 1 }, IXSCAN { b: 1 }"
    assert rust == real


LET = {"x": 4}
WRITES: dict[str, Callable[[Any, dict], Any]] = {
    "update": lambda db, q: db.command(
        "update", "g", updates=[{"q": q, "u": {"$set": {"y": 1}}, "multi": True}], let=LET
    )["n"],
    "delete": lambda db, q: db.command("delete", "g", deletes=[{"q": q, "limit": 0}], let=LET)["n"],
    "findAndModify": lambda db, q: db.command(
        "findAndModify", "g", query=q, update={"$set": {"y": 1}}, let=LET
    )["value"],
}


@pytest.mark.backlog_fixed("RM-970")
@pytest.mark.parametrize("write", list(WRITES))
def test_a_let_variable_bounds_a_writes_index_scan(
    rust_mongo: Any, mongod: Any, write: str
) -> None:
    """mongod 8.2.11 substitutes `let` before it plans a write, and reads the
    index on `b` (measured 2026-12-01). This server scanned the collection."""
    query = {"$expr": {"$eq": ["$b", "$$x"]}}
    rust, real = (
        planned(c, lambda db: WRITES[write](db, query), ["update", "remove", "command"])
        for c in (rust_mongo, mongod)
    )
    assert real[0] == "IXSCAN { b: 1 }"
    assert rust == real


@pytest.mark.backlog_fixed("RM-971")
def test_a_sorted_or_with_an_expr_reads_the_index_mongod_does(rust_mongo: Any, mongod: Any) -> None:
    """Under a sort, mongod 8.2.11 reads both branches through `b` (500 keys,
    measured 2026-12-01); this server read the first through `a` (600), as
    it planned the branches without the sort (RM-982)."""
    first = {"a": 2, "b": {"$lt": 5}, "$expr": {"$gt": ["$b", 0]}}
    query = {"$or": [first, {"a": 1, "b": 5}]}
    rust, real = (
        planned(c, lambda db: len(list(db.g.find(query).sort("c", 1))), ["query"])
        for c in (rust_mongo, mongod)
    )
    assert rust == real


@pytest.mark.backlog_fixed("RM-972")
def test_a_contained_or_counts_the_fetch_in_each_branch(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's first batch examines 202 documents for 101 keys
    (measured 2026-12-01): the FETCH above the OR examines each document
    its branch's FETCH did. This server counted 101."""
    query = {"$or": CONTAINED, "z": None}
    rust, real = (
        planned(c, lambda db: len(list(db.g.find(query))), ["query"]) for c in (rust_mongo, mongod)
    )
    assert rust == real


@pytest.mark.backlog_fixed("RM-973")
def test_a_contained_or_branch_an_expr_empties_names_one_scan(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 says `IXSCAN { b: 1 }` where the `$expr` beside the
    `$or` empties both branches' bounds (measured 2026-12-01): it collapses
    equivalent branch scans into one. This server named it twice."""
    query = {"$or": CONTAINED, "$expr": {"$gt": ["$b", 4]}}
    rust, real = (
        planned(c, lambda db: len(list(db.g.find(query))), ["query"]) for c in (rust_mongo, mongod)
    )
    assert rust[0] == real[0]


@pytest.mark.backlog_fixed("RM-974")
def test_a_distinct_tries_an_or_beside_an_expr(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads the `$or`'s branches (200 keys, measured
    2026-12-01); this server read the `$expr`'s range of `b` (900)."""
    query = {"$or": CONTAINED, "$expr": {"$gt": ["$b", 0]}}
    rust, real = (
        planned(c, lambda db: sorted(db.g.distinct("b", query)), ["command"])
        for c in (rust_mongo, mongod)
    )
    assert (rust[0], rust[1][0]) == (real[0], real[1][0])
