"""The plan of a `distinct` and the cache key it is filed under, against
mongod (measured 8.2.11, 2027-01-01): with the index's collation another than
the query's, with a hidden index, and with no query at all."""

from __future__ import annotations

from typing import Any

import pytest

from .conftest import same
from .test_command_options import _raw

DB = "distinctplans"
FR = {"collation": {"locale": "fr"}}
KEYS = [{"a": 1}, {"b": 1, "a": 1}, {"b": 1, "c": 1, "a": 1}, {"b": 1, "a.b": 1}]
QUERIES: list[dict[str, Any]] = [
    {},
    {"b": 1},
    {"b": "x"},
    {"a": {"$gt": 0}},
    {"a": {"$ne": 1}},
    {"b": 1, "a": "x"},
    {"b": 1, "a": {"$gt": 0}},
    {"b": 1, "c": "x"},
    {"a": {"$in": [1, "x"]}},
]


def _plan(reply: Any) -> Any:
    planner = reply["queryPlanner"]
    stages, node = [], planner["winningPlan"]
    while node:
        stages.append(node["stage"])
        node = node.get("inputStage")
    return planner.get("planCacheShapeHash"), planner.get("planCacheKey"), stages


@pytest.mark.parametrize("options", [{}, FR, {"hidden": True}], ids=["plain", "fr", "hidden"])
@pytest.mark.parametrize("key", KEYS, ids=str)
def test_the_plan_of_a_distinct(
    rust_mongo: Any, mongod: Any, key: dict[str, int], options: dict[str, Any]
) -> None:
    def run(client: Any) -> dict[str, Any]:
        client.drop_database(DB)
        coll = client[DB].c
        coll.insert_many([{"a": n % 3, "b": n, "c": 1} for n in range(9)])
        coll.create_index(list(key.items()), **options)
        out = {}
        with _raw(client) as send:
            for query in QUERIES:
                for collation in ({}, FR):
                    for name in ("a", "b", "a.b"):
                        inner = {"distinct": "c", "key": name, "query": query, **collation}
                        reply = send({"explain": inner, "verbosity": "queryPlanner"}, DB)
                        out[str(inner)] = _plan(reply)
                    found = send({"distinct": "c", "key": "a", "query": query, **collation}, DB)
                    out[f"values {query} {collation}"] = sorted(found["values"])
                inner = {"find": "c", "filter": query}
                out[str(inner)] = _plan(send({"explain": inner, "verbosity": "queryPlanner"}, DB))
        return out

    ours, theirs = run(rust_mongo), run(mongod)
    for asked in theirs:
        same((asked, ours[asked]), (asked, theirs[asked]))
