"""`{$expr: <expression>}` among the aggregation expressions is the expression
it holds, against a live mongod (8.2.11, 2026-12-29). `explain` lists an
object so written in an `$addFields` with its `$expr`: without it the object
would be the fields of a path."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same


def _expr(v: Any) -> dict[str, Any]:
    return {"$expr": v}


def _made(v: Any) -> list[Any]:
    return [{"$project": {"k": v}}]


VALUES: list[Any] = [
    {"p": "$a"},
    {},
    "$a",
    "$nope",
    1,
    None,
    [],
    ["$a", "$nope"],
    _expr("$a"),
    {"$literal": "$a"},
    {"$divide": [1, "$a"]},
    {"$nope": 1},
]
PIPELINES: list[list[Any]] = [
    *(_made(_expr(v)) for v in VALUES),
    *([{"$addFields": {"k": _expr(v)}}] for v in VALUES),
    _made({"$expr": 1, "x": 1}),
    _made({"$cond": [_expr("$a"), 1, 2]}),
    _made({"$add": [_expr("$a"), 1]}),
    _made({"$ifNull": [_expr("$nope"), 5]}),
    _made({"$switch": {"branches": [{"case": _expr("$a"), "then": _expr(5)}], "default": 0}}),
    [{"$match": {"$expr": {"$eq": [_expr("$a"), 1]}}}],
    [{"$match": {"$expr": _expr({"$eq": ["$a", 1]})}}],
    [{"$group": {"_id": _expr("$a")}}, {"$sort": {"_id": 1}}],
    [{"$group": {"_id": 1, "s": {"$sum": _expr("$a")}}}],
    [{"$replaceRoot": {"newRoot": _expr({"p": "$a"})}}],
    [{"$setWindowFields": {"partitionBy": _expr({"p": "$a"}), "output": {"r": {"$sum": 1}}}}],
]


@pytest.fixture(scope="module")
def filled(rust_mongo: Any, mongod: Any) -> Any:
    clients = (rust_mongo, mongod)
    for client in clients:
        client.drop_database("expr_in_expressions")
        client["expr_in_expressions"].c.insert_many([{"_id": i, "a": i} for i in range(3)])
    return clients


@pytest.mark.parametrize("pipeline", PIPELINES, ids=repr)
def test_an_expr_is_what_it_holds(filled: Any, pipeline: list[Any]) -> None:
    ours, theirs = (
        mongo_answer(lambda c=client: list(c["expr_in_expressions"].c.aggregate(pipeline)))
        for client in filled
    )
    same(ours, theirs)


@pytest.mark.parametrize("pipeline", PIPELINES, ids=repr)
def test_an_expr_is_listed(filled: Any, pipeline: list[Any]) -> None:
    def stages(client: Any) -> Any:
        held = [{"$_internalInhibitOptimization": {}}, *pipeline]
        command = {"aggregate": "c", "pipeline": held, "cursor": {}}
        command = {"explain": command, "verbosity": "queryPlanner"}
        return client["expr_in_expressions"].command(command)["stages"][1:]

    ours, theirs = (mongo_answer(lambda c=client: stages(c)) for client in filled)
    same(ours, theirs)
