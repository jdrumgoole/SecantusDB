"""Found 2026-12-01 working RM-845: `$exists`, `$not` and `$elemMatch`."""

from __future__ import annotations

from typing import Any

import pytest
from bson import Decimal128

from tests.backlog.conftest import mongo_answer


def _seed(client: Any) -> Any:
    db = client["rm845x"]
    db.drop_collection("t")
    db.t.insert_many([{"_id": 1, "c": 1}, {"_id": 2}, {"_id": 3, "c": [{"d": 1}, 4]}])
    return db


def _planner(db: Any, f: dict[str, Any]) -> Any:
    ex = db.command("explain", {"find": "t", "filter": f}, verbosity="queryPlanner")
    return ex["queryPlanner"]


def _parsed(client: Any, filters: list[dict[str, Any]]) -> list[Any]:
    db = _seed(client)
    return [mongo_answer(lambda f=f: _planner(db, f)["parsedQuery"]) for f in filters]


@pytest.mark.backlog_fixed("RM-1025")
def test_exists_reads_a_tiny_decimal_as_true(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads `$exists: Decimal128("1E-400")` as true. This
    server read it through a double, which is 0, and returned the documents
    without the field."""

    def rows(client: Any) -> Any:
        db = _seed(client)
        f = {"c": {"$exists": Decimal128("1E-400")}}
        return mongo_answer(lambda: sorted(d["_id"] for d in db.t.find(f)))

    assert rows(rust_mongo) == rows(mongod)


@pytest.mark.backlog_fixed("RM-1026")
def test_all_of_a_value_elem_match_prints_its_operators(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 prints `{$all: [{$elemMatch: {$gte: 1, $lt: 9}}]}` as
    the `$elemMatch` it is, its operators beside each other. This server
    read the operators as a query and printed an `$and` of them."""
    filters = [{"c": {"$all": [{"$elemMatch": {"$gte": 1, "$lt": 9}}]}}]
    assert _parsed(rust_mongo, filters) == _parsed(mongod, filters)


@pytest.mark.backlog_fixed("RM-1022")
def test_not_of_a_negation_prints_a_nor(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 prints the `$not` of a negation as a `$nor` of it; this
    server nested a `$not` in a `$not`, or kept the `$ne` / `$nin` (fixed)."""
    filters: list[dict[str, Any]] = [
        {"c": {"$not": {"$ne": 3}}},
        {"c": {"$not": {"$nin": [1, 2]}}},
        {"c": {"$not": {"$not": {"$gt": 3}}}},
        {"c": {"$not": {"$exists": False}}},
        {"a": 1, "c": {"$not": {"$exists": False}}},
        {"$nor": [{"c": {"$exists": False}}]},
    ]
    assert _parsed(rust_mongo, filters) == _parsed(mongod, filters)


@pytest.mark.backlog_fixed("RM-1023")
def test_a_value_elem_match_prints_ne_as_its_not(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 prints `{$elemMatch: {$ne: 3}}` as `{$elemMatch: {$not:
    {$eq: 3}}}` and a `$nin` as the `$not` of its `$in`; this server echoed
    the `$ne` / `$nin` (fixed)."""
    filters: list[dict[str, Any]] = [
        {"c": {"$elemMatch": {"$ne": 3}}},
        {"c": {"$elemMatch": {"$nin": [3, 4]}}},
    ]
    assert _parsed(rust_mongo, filters) == _parsed(mongod, filters)


@pytest.mark.backlog_fixed("RM-1024")
def test_a_negated_exists_in_an_elem_match_skips_a_sparse_index(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 scans the collection for `{$elemMatch: {$exists: false,
    $gt: 0}}` beside a sparse index on the array; this server scanned the
    index (fixed: every child of a value `$elemMatch` must be indexable)."""

    def stage(client: Any) -> Any:
        db = _seed(client)
        db.t.create_index("c", sparse=True)
        f = {"c": {"$elemMatch": {"$exists": False, "$gt": 0}}}
        return mongo_answer(lambda: _planner(db, f)["winningPlan"]["stage"])

    assert stage(rust_mongo) == stage(mongod)
