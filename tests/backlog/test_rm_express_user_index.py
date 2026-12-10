"""mongod 8.2.11 answers an equality find with `limit: 1` from any plain
index keyed first by the field, through the express executor
(`getIndexForExpressEquality`); this server did so only for a unique index on
the field alone, which is the other half of its eligibility. Index relevance
under a collation also covers an object or array value, whatever it holds."""

from __future__ import annotations

from typing import Any

import pymongo
import pytest

from tests.backlog.opdebug import fresh, logged, no_timed_yields

_DOCS = [{"_id": i, "a": i, "b": i % 2} for i in range(6)] + [
    {"_id": 10, "a": "s", "b": 1},
    {"_id": 11, "a": {"x": 1}, "b": 2},
]

_INDEXES = {
    "single": [([("a", 1)], {})],
    "unique": [([("a", 1)], {"unique": True})],
    "compound": [([("a", 1), ("b", 1)], {})],
    "compound then single": [([("a", 1), ("b", 1)], {}), ([("a", 1)], {})],
    "unique after compound": [([("a", 1), ("b", 1)], {}), ([("a", 1)], {"unique": True})],
    "sparse": [([("a", 1)], {"sparse": True})],
    "partial": [([("a", 1)], {"partialFilterExpression": {"b": {"$gt": 0}}})],
    "collated": [([("a", 1)], {"collation": {"locale": "en"}})],
    "hashed": [([("a", "hashed")], {})],
    "second field": [([("b", 1), ("a", 1)], {})],
}

_QUERIES = {
    "limit 1": ({"a": 1}, {"limit": 1}),
    "no limit": ({"a": 1}, {}),
    "limit 2": ({"a": 1}, {"limit": 2}),
    "single batch": ({"a": 1}, {"limit": 1, "singleBatch": True}),
    "projection": ({"a": 1}, {"limit": 1, "projection": {"b": 1}}),
    "sort": ({"a": 1}, {"limit": 1, "sort": {"b": 1}}),
    "skip": ({"a": 1}, {"limit": 1, "skip": 1}),
    "batch size": ({"a": 1}, {"limit": 1, "batchSize": 1}),
    "string": ({"a": "s"}, {"limit": 1}),
    "string, query collation": ({"a": "s"}, {"limit": 1, "collation": {"locale": "en"}}),
    "object": ({"a": {"x": 1}}, {"limit": 1}),
    "object, no limit": ({"a": {"x": 1}}, {}),
    "array": ({"a": [1]}, {"limit": 1}),
    "null": ({"a": None}, {"limit": 1}),
    "$eq": ({"a": {"$eq": 1}}, {"limit": 1}),
    "range": ({"a": {"$gt": 1}}, {"limit": 1}),
    "range of an object": ({"a": {"$gt": {"x": 0}}}, {}),
    "$in of an object": ({"a": {"$in": [{"x": 1}]}}, {}),
    "$in of numbers": ({"a": {"$in": [1, 2]}}, {}),
    "two fields": ({"a": 1, "b": 1}, {"limit": 1}),
    "_id": ({"_id": 1}, {"limit": 1}),
}


def _stage(plan: dict) -> str:
    out = []
    while plan:
        out.append(plan["stage"] + (":" + plan["indexName"] if "indexName" in plan else ""))
        plan = plan.get("inputStage")
    return "/".join(out)


@pytest.mark.backlog_fixed("RM-355")
def test_an_equality_find_is_planned_as_mongod_does_by_express(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    plans: dict[str, dict[str, str]] = {"rust": {}, "mongod": {}}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        for index_name, indexes in _INDEXES.items():
            d = client[fresh("expr")]
            d.c.insert_many(_DOCS)
            for keys, options in indexes:
                d.c.create_index(keys, **options)
            for query_name, (filt, options) in _QUERIES.items():
                # The one combination RM-1120 holds: out of this test's
                # scope, named, not hidden.
                if (index_name, query_name) == ("unique after compound", "sort"):
                    continue
                found = d.command(
                    {
                        "explain": {"find": "c", "filter": filt, **options},
                        "verbosity": "queryPlanner",
                    }
                )
                plans[server][f"{index_name} / {query_name}"] = _stage(
                    found["queryPlanner"]["winningPlan"]
                )
            client.drop_database(d.name)
    differ = {
        k: (plans["mongod"].get(k), plans["rust"].get(k))
        for k in plans["mongod"]
        if plans["mongod"][k] != plans["rust"][k]
    }
    assert not differ, differ
    # The comparison is not vacuous: mongod used the express executor.
    assert plans["mongod"]["single / limit 1"].startswith("EXPRESS_IXSCAN")
    assert plans["mongod"]["compound / limit 1"].startswith("EXPRESS_IXSCAN")


@pytest.mark.backlog_fixed("RM-355")
def test_an_express_find_logs_mongods_line(rust_mongo: Any, mongod_rs: Any) -> None:
    """A find by a compound index's first field with `limit: 1`, as the
    session read of RM-355 is (measured 2026-12-10): EXPRESS_IXSCAN, and no
    plan cache hashes on its line."""
    answers = {}
    keep = ("planSummary", "keysExamined", "docsExamined", "nreturned", "queryFramework")
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):

        def setup(d: Any) -> None:
            d.c.insert_many(_DOCS)
            d.c.create_index([("a", 1), ("b", 1)])

        def op(d: Any) -> None:
            d.command({"find": "c", "filter": {"a": {"x": 1}}, "limit": 1})
            d.command({"find": "c", "filter": {"a": 3}, "limit": 1})

        with no_timed_yields(client):
            lines, _ = logged(client, is_mongod, setup, op, keep=frozenset({"find"}))
        answers[server] = [
            ({k: a.get(k) for k in keep}, "planCacheShapeHash" in a, "planCacheKey" in a)
            for _, a in lines
            if next(iter(a.get("command", {})), "") == "find"
        ]
    assert len(answers["mongod"]) == 2
    assert answers["rust"] == answers["mongod"]
    assert answers["mongod"][1][0]["planSummary"].startswith("EXPRESS_IXSCAN")


@pytest.mark.backlog("RM-1120")
def test_a_unique_index_pinned_by_equality_does_not_hide_the_sort_free_plan(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """With `{a: 1, b: 1}` and a unique `{a: 1}`, `find({a: 1}).sort({b: 1})
    .limit(1)` is LIMIT / FETCH / IXSCAN a_1_b_1 on mongod 8.2.11 (measured
    2026-12-10); this server keeps the unique index alone as the plan (the
    rule that `{_id: 3, a: 3}` reports no rejected plans) and sorts."""
    plans = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        d = client[fresh("uniqsort")]
        d.c.insert_many(_DOCS)
        d.c.create_index([("a", 1), ("b", 1)])
        d.c.create_index([("a", 1)], unique=True)
        found = d.command(
            {
                "explain": {"find": "c", "filter": {"a": 1}, "sort": {"b": 1}, "limit": 1},
                "verbosity": "queryPlanner",
            }
        )
        plans[server] = _stage(found["queryPlanner"]["winningPlan"])
        client.drop_database(d.name)
    assert plans["rust"] == plans["mongod"], plans


_ = pymongo
