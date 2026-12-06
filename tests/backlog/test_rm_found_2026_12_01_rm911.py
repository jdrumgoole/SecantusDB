"""Gaps found on 2026-12-01 working RM-911: filters mongod refuses as it
parses or optimizes the command that holds them."""

from __future__ import annotations

from typing import Any

import pytest
from pymongo.errors import OperationFailure


def _answer(client: Any, cmd: dict[str, Any]) -> Any:
    db = client["rm_filter_contexts"]
    db.drop_collection("empty")
    db.create_collection("empty")
    try:
        reply = db.command(cmd)
    except OperationFailure as e:
        return e.code, (e.details or {}).get("errmsg")
    errors = reply.get("writeErrors")
    return [(e["code"], e["errmsg"]) for e in errors] if errors else "ok"


def _aggregate(stage: dict[str, Any]) -> dict[str, Any]:
    return {"aggregate": "empty", "pipeline": [stage], "cursor": {}}


@pytest.mark.backlog_fixed("RM-1053")
def test_a_near_in_a_sub_pipeline_is_refused(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11: 5626500, over an empty collection too."""
    match = [{"$match": {"a": {"$near": [0, 0]}}}]
    for stage in (
        {"$facet": {"x": match}},
        {"$lookup": {"from": "empty", "pipeline": match, "as": "o"}},
        {"$unionWith": {"coll": "empty", "pipeline": match}},
    ):
        cmd = _aggregate(stage)
        assert _answer(rust_mongo, cmd) == _answer(mongod, cmd), stage


@pytest.mark.backlog_fixed("RM-1054")
def test_an_undefined_variable_in_a_pipeline_filter_is_refused(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 refused 17276 `Use of undefined variable: NOPE` in a
    `$unionWith` pipeline's `$match`, in a `$geoNear` query, and ahead of a bad
    argument after it; this server accepted the first two and named the
    argument in the third."""
    bad = {"$expr": "$$NOPE"}
    geo = {"near": [0, 0], "distanceField": "d", "key": "a", "query": bad}
    cmds = [
        _aggregate({"$unionWith": {"coll": "empty", "pipeline": [{"$match": bad}]}}),
        _aggregate({"$geoNear": geo}),
        {
            **_aggregate(
                {"$unionWith": {"coll": "empty", "pipeline": [{"$match": {"$expr": "$$v"}}]}}
            ),
            "let": {"v": True},
        },
        _aggregate({"$match": {"$or": [bad, {"a": {"$size": -1}}]}}),
    ]
    for cmd in cmds:
        assert _answer(rust_mongo, cmd) == _answer(mongod, cmd), cmd


@pytest.mark.backlog_fixed("RM-1055")
def test_a_write_folds_its_let_into_its_filter(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 answered 2 `Failed to optimize expression :: caused by ::
    can't $divide by zero` with no document to read, for the command's `let`
    and an update statement's `c` alike, in an explain too; this server
    answered `ok`."""
    q = {"$expr": {"$divide": [1, "$$v"]}}
    for cmd in (
        {"delete": "empty", "deletes": [{"q": q, "limit": 1}], "let": {"v": 0}},
        {"delete": "missing", "deletes": [{"q": q, "limit": 0}], "let": {"v": 0}},
        {"update": "empty", "updates": [{"q": q, "u": {"$set": {"b": 1}}}], "let": {"v": 0}},
        {"update": "empty", "updates": [{"q": q, "u": [{"$set": {"b": 1}}], "c": {"v": 0}}]},
    ):
        assert _answer(rust_mongo, cmd) == _answer(mongod, cmd), cmd
        explain = {"explain": cmd}
        assert _answer(rust_mongo, explain) == _answer(mongod, explain), explain


@pytest.mark.backlog_fixed("RM-1036")
def test_a_matchs_near_is_refused_after_its_first_operator_check(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 checks that a `$match`'s condition starts with a near
    operator holding a point before it refuses the near (5626500)."""
    for flt in (
        {"a": {"$near": "x"}},
        {"a": {"$maxDistance": 1, "$near": [0, 0]}},
        {"a": {"$near": [0, 0], "$foo": 1}},
        {"a": {"$near": {"type": "Point"}}},
    ):
        cmd = _aggregate({"$match": flt})
        assert _answer(rust_mongo, cmd) == _answer(mongod, cmd), flt


@pytest.mark.backlog_fixed("RM-1053")
def test_a_near_in_a_geo_nears_query_is_refused(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11: 5626500 for a malformed near in a `$geoNear` query."""
    stage = {
        "$geoNear": {
            "near": [0, 0],
            "distanceField": "d",
            "key": "a",
            "query": {"a": {"$near": [0, 0], "$foo": 1}},
        }
    }
    cmd = _aggregate(stage)
    assert _answer(rust_mongo, cmd) == _answer(mongod, cmd)


@pytest.mark.backlog_fixed("RM-1053")
def test_a_near_in_a_views_find_explain_is_refused(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 answered 5626500 for the explain of a view's near find;
    this server answered 291."""

    def answer(client: Any) -> Any:
        db = client["rm_filter_contexts"]
        db.drop_collection("v")
        _answer(client, {"ping": 1})
        db.command({"create": "v", "viewOn": "empty", "pipeline": []})
        try:
            db.command({"explain": {"find": "v", "filter": {"a": {"$near": [0, 0]}}}})
        except OperationFailure as e:
            return e.code, (e.details or {}).get("errmsg")
        return "ok"

    assert answer(rust_mongo) == answer(mongod)
