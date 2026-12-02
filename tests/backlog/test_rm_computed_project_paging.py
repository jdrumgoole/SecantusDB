"""A computed `$project` behind a `$sort`, `$skip` or `$limit`, compared with
mongod 8.2.11: which stages the query takes, what it reads for those it
leaves, and how `explain` lists them."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer

LIMIT = {"$limit": 2}
SKIP = {"$skip": 1}
SORT = {"$sort": {"a": 1}}
RENAME = {"$project": {"k": "$a"}}
LOOKUP = {"$lookup": {"from": "d", "localField": "k", "foreignField": "_id", "as": "j"}}


def _explained(client: Any, pipelines: list[list[dict]]) -> list[Any]:
    """For each pipeline: the engine, the stages of the plan with what each
    projects (its order too), and the stages listed after it."""
    client.drop_database("rmcpp")
    db = client.rmcpp
    db.c.insert_many([{"_id": n, "a": n, "b": {"c": n}} for n in range(1, 4)])
    db.d.insert_one({"_id": 1})

    def one(pipeline: list[dict]) -> Any:
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
            verbosity="queryPlanner",
        )
        stages = reply.get("stages", [])
        first = stages[0]["$cursor"] if stages else reply
        node = first["queryPlanner"]["winningPlan"]
        node = node.get("queryPlan", node)
        plan = []
        while node:
            plan.append((node["stage"], list(node.get("transformBy", {}).items())))
            node = node.get("inputStage")
        listed = [[(k, repr(v)) for k, v in stage.items()] for stage in stages[1:]]
        return reply["explainVersion"], plan, listed

    return [mongo_answer(lambda p=p: one(p)) for p in pipelines]


def _same(ours: Any, theirs: Any, pipelines: list[list[dict]]) -> None:
    a, b = _explained(ours, pipelines), _explained(theirs, pipelines)
    assert all(answer[0] == "ok" for answer in b), b
    for pipeline, got, want in zip(pipelines, a, b, strict=True):
        assert got == want, pipeline


@pytest.mark.backlog_fixed("RM-920")
def test_a_computed_project_behind_paging_stays_in_the_pipeline(
    rust_mongo: Any,
    mongod: Any,
) -> None:
    """mongod 8.2.11 lists a `$cursor` and the `$project`; this server took
    the `$project` into the query, and counted it as taken when it chose
    the engine. A `$skip` of 0 is not paging, and a `$project` of a path is
    taken behind paging and behind a sort, where this server left it."""
    specs: list[dict] = [
        {"k": "$a"},
        {"k": {"$literal": 5}},
        {"k": {"$add": ["$a", 1]}},
        {"a": 1, "k": "$b"},
        {"b.c": 1},
        {"b": {"c": 1}},
        {"_id.x": 1},
    ]
    pipelines: list[list[dict]] = []
    for spec in specs:
        project = {"$project": spec}
        pipelines += [[project], [{"$skip": 0}, project], [SORT, project]]
        for page in (LIMIT, SKIP):
            pipelines += [[page, project], [project, page], [SORT, page, project]]
    pipelines += [[RENAME, {"$addFields": {"z": 1}}, LIMIT]]
    pipelines += [[LIMIT, RENAME, {"$group": {"_id": "$k"}}]]
    _same(rust_mongo, mongod, pipelines)


@pytest.mark.backlog_fixed("RM-1067")
def test_a_join_on_fields_is_listed_in_mongods_order(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists `from`, `as`, `localField`, `foreignField`; this
    server listed them as written. A `$lookup` on join fields behind a
    computed `$project` the query does not take stays classic, so it is
    listed."""
    pipelines = [
        [LIMIT, RENAME, LOOKUP],
        [RENAME, LIMIT, LOOKUP],
        [RENAME, LOOKUP, LIMIT],
        [SKIP, RENAME, LOOKUP],
        [SORT, RENAME, LOOKUP],
        [LIMIT, RENAME, LOOKUP, {"$unwind": "$j"}],
    ]
    _same(rust_mongo, mongod, pipelines)


@pytest.mark.backlog_fixed("RM-1068")
def test_a_projection_is_listed_as_mongod_lists_it(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists `["$a"]` as written and an array of constants as
    one `$const`, and at each level of a nested projection the fields it
    keeps before the others; this server listed both arrays as a `$const`
    and the fields as written."""
    values: list[Any] = [["$a"], [1, 2], [1, "$a"], [["$a"], 1], [[1], "$a"], [{"x": "$a"}]]
    specs: list[dict] = [{"k": v} for v in values]
    specs += [
        {"b.k": "$a", "b.d": 1},
        {"b.k": "$a", "b.d.e": 1},
        {"b.d.e": 1, "b.k": "$a", "b.z": 1},
        {"b": {"c": {"k": "$a"}, "d": 1}},
        {"b.d": 1, "k": "$a"},
    ]
    _same(rust_mongo, mongod, [[LIMIT, {"$project": spec}] for spec in specs])


@pytest.mark.backlog_fixed("RM-1069")
def test_a_computed_project_reads_mongods_fields(rust_mongo: Any, mongod: Any) -> None:
    """The fields the query projects for a `$project` it leaves: a computed
    `_id` does not read `_id`, a path inside `_id` is read as that path, and
    a field computed inside another reads its top-level field. This server
    read `_id` whole in each case, and `b.a` for `{b: {k: "$a"}}`."""
    specs: list[dict] = [
        {"_id": "$a"},
        {"_id": "$a", "x": 1},
        {"_id": {"$literal": 1}},
        {"_id": {"z": "$a"}},
        {"_id": "$_id.q"},
        {"_id": {"x": 1}, "k": "$a"},
        {"_id": 0, "k": "$_id.z"},
        {"b.k": "$a"},
        {"b": {"k": "$a"}},
        {"b.c.k": "$a", "b.d": 1},
        {"b": {"c": {"k": "$a"}}},
        {"b": {"_id": 1}, "k": "$a"},
        {"b.k": {"$literal": 1}},
        {"_id": 0, "b.k": "$a"},
    ]
    _same(rust_mongo, mongod, [[f, {"$project": s}] for s in specs for f in (LIMIT, SORT)])
