"""The plans mongod tries for a query that names a unique index's field by
equality, beside other indexed fields (measured 8.2.11, 2027-01-01).

Without a projection that one index is the plan and nothing is tried against
it, an `$or` beside it included. With a projection -- the command's, a
`$project`'s, or the fields a `$group` reads -- every index is tried, and two
points intersected. A `findAndModify`'s `fields` is no projection. A
`distinct` tries the intersections of points a `find` does."""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_read_checks_by_shape import _lines

_DB = "checks_by_shape"

_FILTERS: list[dict[str, Any]] = [
    {"_id": 3, "a": 3},
    {"u": 3, "a": {"$gt": 0}},
    {"u": 3, "_id": 3},
    {"_id": 3, "$or": [{"a": 3}, {"s": 1}]},
    {"$or": [{"_id": 3, "a": 3}, {"s": 1}]},
    {"a": 3, "$or": [{"_id": 3}, {"s": 1}]},
    {"_id": {"$gte": 3, "$lte": 3}, "a": 3},
    {"a": 3, "s": 21},
]

_COMMANDS: list[dict[str, Any]] = [
    {"find": "u"},
    {"find": "u", "projection": {"a": 1}},
    {"find": "u", "projection": {"a": 0}, "sort": {"s": 1}},
    {"find": "u", "projection": {}},
    {"count": "u"},
    {"distinct": "u", "key": "a"},
    {"distinct": "u", "key": "x"},
    {"aggregate": "u", "pipeline": [], "cursor": {}},
    {"aggregate": "u", "pipeline": [{"$project": {"a": 1}}], "cursor": {}},
    {"aggregate": "u", "pipeline": [{"$group": {"_id": "$s"}}], "cursor": {}},
]


def _with(command: dict[str, Any], query: dict[str, Any]) -> dict[str, Any]:
    if "find" in command:
        return {**command, "filter": query}
    if "aggregate" in command:
        return {**command, "pipeline": [{"$match": query}, *command["pipeline"]]}
    return {**command, "query": query}


def _plan(stage: dict[str, Any]) -> Any:
    """A plan's stages and indexes."""
    stage = stage.get("queryPlan", stage)
    inputs = stage.get("inputStages") or [stage[k] for k in ("inputStage",) if k in stage]
    return [stage["stage"], stage.get("indexName"), *map(_plan, inputs)]


def _plans(client: Any, command: dict[str, Any]) -> Any:
    reply = client[_DB].command({"explain": command, "verbosity": "queryPlanner"})
    planner = reply.get("queryPlanner") or reply["stages"][0]["$cursor"]["queryPlanner"]
    return [_plan(p) for p in (planner["winningPlan"], *planner["rejectedPlans"])]


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs_no_yield: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs_no_yield):
        client.drop_database(_DB)
        coll = client[_DB].u
        coll.insert_many(
            [{"_id": i, "u": i, "a": i % 5, "s": (i * 7) % 40, "x": i} for i in range(40)]
        )
        coll.create_index("a")
        coll.create_index("u", unique=True)
        coll.create_index("s")
    return rust_mongo, mongod_rs_no_yield


@pytest.mark.parametrize("command", _COMMANDS, ids=str)
@pytest.mark.parametrize("query", _FILTERS, ids=str)
def test_the_plans_and_their_checks(
    seeded: tuple[Any, Any], query: dict[str, Any], command: dict[str, Any]
) -> None:
    run = _with(command, query)
    # How `explain` prints a `$group` over an `$or` is RM-827's.
    if not ("$or" in query and "u" not in query and "$group" in str(command)):
        ours, theirs = (_plans(client, run) for client in seeded)
        same(ours, theirs)
    if "count" in command and not ("u" in query or query.get("_id") == 3):
        return  # a contested `count`'s checks are not printed here
    for client in seeded:
        client[_DB].command("planCacheClear", "u")
    ours, theirs = (_lines(client, [run]) for client in seeded)
    same(ours, theirs)


@pytest.mark.parametrize("query", _FILTERS, ids=str)
def test_a_find_and_modify_has_no_projection(
    seeded: tuple[Any, Any], query: dict[str, Any]
) -> None:
    run = {"findAndModify": "u", "query": query, "remove": True, "fields": {"a": 1}}
    ours, theirs = (_plans(client, run) for client in seeded)
    same(ours, theirs)


@pytest.mark.parametrize("sort", [{"a": 1, "b": 1}, {"a": -1, "b": -1}, {"s": 1}], ids=str)
@pytest.mark.parametrize("match", [{"a": {"$gt": 1}}, {"a": 1}, {"a": {"$gt": 1}, "b": 1}], ids=str)
@pytest.mark.parametrize("read", ["$b", "$s"])
def test_a_sorted_group_lists_the_plans_it_beat(
    seeded: tuple[Any, Any], match: dict[str, Any], sort: dict[str, int], read: str
) -> None:
    for client in seeded:
        coll = client[_DB].two
        if coll.estimated_document_count() == 0:
            coll.insert_many([{"_id": i, "a": i % 5, "b": i % 4, "s": i} for i in range(40)])
            coll.create_index("a")
            coll.create_index([("a", 1), ("b", 1)])
    group = {"$group": {"_id": "$a", "f": {"$first": read}}}
    run = {"aggregate": "two", "pipeline": [{"$match": match}, {"$sort": sort}, group]}
    ours, theirs = (_plans(client, {**run, "cursor": {}}) for client in seeded)
    same(ours, theirs)
