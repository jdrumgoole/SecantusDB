"""`$exists` with an argument that is not a boolean, as `explain` prints it.

mongod 8.2.11 parses `$exists: <truthy>` as `{$exists: true}` and
`$exists: <falsy>` as its `$not`, wherever the predicate stands (RM-845).
"""

from __future__ import annotations

from typing import Any

import pytest
from bson import Decimal128, Int64, ObjectId

from tests.mongod_live.conftest import mongo_answer, same

_VALUES: list[Any] = [
    True,
    False,
    1,
    0,
    Int64(5),
    Int64(0),
    0.5,
    0.0,
    -0.0,
    float("nan"),
    Decimal128("0.5"),
    Decimal128("0"),
    Decimal128("-0"),
    Decimal128("NaN"),
    Decimal128("1E-400"),
    None,
    "",
    "x",
    [],
    {},
    {"a": 1},
    ObjectId("0" * 24),
]

_TRUTHY = [
    True,
    1,
    Int64(5),
    0.5,
    float("nan"),
    Decimal128("0.5"),
    Decimal128("NaN"),
    Decimal128("1E-400"),
    "",
    "x",
    [],
    {},
    {"a": 1},
]

_SHAPES = {
    "alone": lambda v: {"c": {"$exists": v}},
    "beside": lambda v: {"c": {"$exists": v, "$ne": 3}},
    "and": lambda v: {"a": {"$gt": 0}, "c": {"$exists": v}},
    "or": lambda v: {"$or": [{"a": 2}, {"c": {"$exists": v}}]},
    "nor": lambda v: {"$nor": [{"a": 2}, {"c": {"$exists": v}}]},
    "not": lambda v: {"c": {"$not": {"$exists": v}}},
    "not two": lambda v: {"c": {"$not": {"$exists": v, "$gt": 0}}},
    "elemMatch value": lambda v: {"c": {"$elemMatch": {"$exists": v, "$gt": 0}}},
    "elemMatch object": lambda v: {"c": {"$elemMatch": {"d": {"$exists": v}}}},
}


def _seed(client: Any, index: dict[str, Any] | None) -> Any:
    db = client["existsarg"]
    db.drop_collection("t")
    db.t.insert_many(
        [{"_id": 1, "a": 1, "c": 1}, {"_id": 2, "a": 2}, {"_id": 3, "a": 3, "c": [{"d": 1}, 4]}]
    )
    if index is not None:
        db.t.create_index([("c", 1)], **index)
    return db


def _find(db: Any, f: dict[str, Any]) -> Any:
    qp = db.command("explain", {"find": "t", "filter": f}, verbosity="queryPlanner")["queryPlanner"]
    rows = sorted(d["_id"] for d in db.t.find(f))
    return [qp["parsedQuery"], qp["winningPlan"], rows]


def _aggregate(db: Any, f: dict[str, Any]) -> Any:
    pipeline = [{"$match": f}, {"$count": "n"}]
    ex = db.command("aggregate", "t", pipeline=pipeline, explain=True)
    sbe = "queryPlanner" in ex
    qp = ex["queryPlanner"] if sbe else ex["stages"][0]["$cursor"]["queryPlanner"]
    plan = qp["winningPlan"]
    return [sbe, qp["parsedQuery"], plan.get("queryPlan", plan), list(db.t.aggregate(pipeline))]


# Compared in `find` with and without an index, and in SBE over a collection
# scan. Left out, because plain `true` / `false` differ there as well: a
# multikey index under a group and an `$elemMatch` in SBE (RM-071), a sparse
# multikey index, and the `$not` of a falsy `$exists` (the last two are
# backlog items of their own).
_SBE_SHAPES = ["alone", "beside", "and", "or", "nor", "not two"]


def _compare(ours: Any, theirs: Any, shape: str, run: Any) -> None:
    values = _TRUTHY if shape == "not" else _VALUES
    filters = [_SHAPES[shape](v) for v in values]
    same(
        [[str(f), mongo_answer(lambda f=f: run(ours, f))] for f in filters],
        [[str(f), mongo_answer(lambda f=f: run(theirs, f))] for f in filters],
    )


@pytest.mark.parametrize("shape", list(_SHAPES))
@pytest.mark.parametrize("index", [None, {}], ids=["no index", "index"])
def test_find_canonicalises_an_exists_argument(
    rust_mongo: Any, mongod: Any, index: dict[str, Any] | None, shape: str
) -> None:
    _compare(_seed(rust_mongo, index), _seed(mongod, index), shape, _find)


@pytest.mark.parametrize("shape", _SBE_SHAPES)
def test_aggregate_canonicalises_an_exists_argument(
    rust_mongo: Any, mongod: Any, shape: str
) -> None:
    _compare(_seed(rust_mongo, None), _seed(mongod, None), shape, _aggregate)


def test_exists_inside_a_value_is_left_alone(rust_mongo: Any, mongod: Any) -> None:
    """`$exists` under an `$eq` or `$in` is a field of the value compared."""
    ours, theirs = _seed(rust_mongo, None), _seed(mongod, None)
    for f in [{"c": {"$eq": {"$exists": 1}}}, {"c": {"$in": [{"$exists": 1}, 2]}}]:
        same(mongo_answer(lambda f=f: _find(ours, f)), mongo_answer(lambda f=f: _find(theirs, f)))
