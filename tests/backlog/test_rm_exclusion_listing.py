"""How `explain` lists a `$bucketAuto` and adjacent exclusions, compared with
mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer


def _explained(client: Any, pipelines: list) -> list:
    client.drop_database("rmexl")
    db = client.rmexl
    db.c.insert_many([{"_id": n, "a": n, "b": n, "d": n} for n in range(1, 4)])

    def stages(pipeline: list) -> Any:
        reply = db.command("aggregate", "c", pipeline=pipeline, explain=True)
        listed = reply.get("stages")
        if listed is None:
            plan = reply["queryPlanner"]["winningPlan"]
            return plan.get("queryPlan", plan).get("transformBy")
        return listed[1:]

    return [mongo_answer(lambda p=p: stages(p)) for p in pipelines]


@pytest.mark.backlog_fixed("RM-942")
def test_a_bucket_auto_is_listed_with_its_output(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists a `$bucketAuto`'s `output` (a count by default),
    its constants as `$const` and its fields in its own order; this server
    listed the stage as written."""
    plain = {"groupBy": "$a", "buckets": 2}
    pipelines = [
        [{"$bucketAuto": spec}]
        for spec in (
            plain,
            {**plain, "output": {"s": {"$sum": "$b"}}},
            {**plain, "output": {"s": {"$sum": 1}}},
            {**plain, "granularity": "R5"},
            {"buckets": 2.0, "groupBy": {"$add": ["$a", 1]}, "output": {"n": {"$count": {}}}},
        )
    ]
    theirs = _explained(mongod, pipelines)
    assert all(kind == "ok" for kind, _ in theirs)
    assert _explained(rust_mongo, pipelines) == theirs


def _compare(rust_mongo: Any, mongod: Any, pipelines: list) -> None:
    """Both servers explain every pipeline alike, the fields' order included."""
    theirs = _explained(mongod, pipelines)
    assert all(kind == "ok" for kind, _ in theirs)
    ours = _explained(rust_mongo, pipelines)
    assert [str(answer) for answer in ours] == [str(answer) for answer in theirs]


@pytest.mark.backlog_fixed("RM-941")
def test_adjacent_exclusions_are_merged(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 merges two exclusions in a row into one; this server
    kept the second as a stage of its own."""
    pipelines = [
        [{"$project": {"b": 0}}, {"$project": {"d": 0}}, {"$unwind": "$a"}],
        [{"$project": {"b": 0}}, {"$unset": "d"}, {"$group": {"_id": "$a"}}],
    ]
    _compare(rust_mongo, mongod, pipelines)


@pytest.mark.backlog_fixed("RM-941")
def test_which_exclusions_merge(rust_mongo: Any, mongod: Any) -> None:
    """Only exclusions of top-level fields merge, wherever they stand, and
    after the stages between them have moved."""
    b, d = {"$project": {"b": 0}}, {"$unset": "d"}
    path, limit, unwind = {"$unset": "x.y"}, {"$limit": 2}, {"$unwind": "$a"}
    pipelines = [
        [b, d],
        [d, b, {"$project": {"_id": 0, "b": False}}],
        [{"$project": {"b": 0, "_id": 1}}, d, {"$unset": ["e", "a"]}],
        [b, {"$unset": ["q", "_id", "Z", "a1", "10", "9"]}, {"$unset": ["e", "a"]}],
        [b, limit, {"$unset": ["q", "p"]}, {"$unset": ["o", "n"]}],
        [b, path],
        [path, b, d],
        [b, path, d],
        [b, limit, d],
        [b, {"$skip": 1}, d],
        [b, {"$match": {"a": 1}}, d],
        [b, {"$match": {"b": None}}, d],
        [b, {"$set": {"q": 1}}, d],
        [unwind, b, d],
        [unwind, b, limit, d],
        [unwind, {"$sort": {"a": 1}}, b, limit, d],
        [{"$facet": {"f": [b, d, path]}}],
        [
            {
                "$setWindowFields": {
                    "partitionBy": {"$add": ["$a", 1]},
                    "sortBy": {"a": 1},
                    "output": {"r": {"$rank": {}}},
                }
            },
            b,
        ],
    ]
    _compare(rust_mongo, mongod, pipelines)


@pytest.mark.backlog_fixed("RM-941")
def test_a_lookup_behind_merged_exclusions_runs_in_sbe(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 explains the `$lookup` in SBE, a `$limit` between the
    exclusions or not; this server kept it classic."""
    b, d, limit = {"$project": {"b": 0}}, {"$unset": "d"}, {"$limit": 2}
    lookup = {"$lookup": {"from": "c", "localField": "a", "foreignField": "_id", "as": "j"}}

    def answers(client: Any) -> list:
        client.drop_database("rmexl")
        db = client.rmexl
        db.c.insert_many([{"_id": n, "a": n, "b": n, "d": n} for n in range(1, 4)])

        def answer(pipeline: list) -> Any:
            reply = db.command("aggregate", "c", pipeline=pipeline, explain=True)
            return reply["explainVersion"], list(db.c.aggregate(pipeline))

        fronts = ([b, d], [b, limit, d], [b, limit, {"$skip": 1}, d], [b, {"$unset": "x.y"}])
        return [mongo_answer(lambda p=front: answer([*p, lookup])) for front in fronts]

    theirs = answers(mongod)
    assert [kind for kind, _ in theirs] == ["ok"] * 4
    assert answers(rust_mongo) == theirs


@pytest.mark.backlog_fixed("RM-1003")
def test_an_exclusion_lists_its_fields_before_its_paths(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists, at each level, the fields an exclusion drops and
    then those it reaches into, an `_id` path among them; this server kept
    the written order, and listed an `_id` path as `_id: true`."""
    specs: list[dict] = [
        {"x.y": 0, "b": 0},
        {"x.y": 0, "b": 0, "_id": 0},
        {"x.y.z": 0, "x.w": 0, "b": 0},
        {"_id.x": 0},
        {"b": 0, "_id.x": 0, "a": 0},
        {"b": 0, "_id": {"x": 0}},
    ]
    projects = [{"$project": spec} for spec in specs]
    stages = [*projects, {"$unset": ["x.y", "b", "x.z", "_id.x"]}]
    _compare(
        rust_mongo,
        mongod,
        [[stage] for stage in stages] + [[{"$unwind": "$a"}, stage] for stage in stages],
    )


@pytest.mark.backlog_fixed("RM-1004")
def test_a_limit_stays_behind_a_match_that_cannot_move(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 moves a `$limit` only where it reaches the query; this
    server listed it ahead of a stage behind a `$match` that cannot move."""
    added, limit = {"$set": {"q": 1}}, {"$limit": 2}
    _compare(
        rust_mongo,
        mongod,
        [
            [added, {"$match": {"q": 1}}, {"$project": {"d": 0}}, limit],
            [added, {"$match": {"q": 1, "a": 1}}, added, limit],
            [{"$project": {"b": 0}}, {"$match": {"b": None}}, added, limit],
            [added, {"$match": {"a": 1}}, {"$project": {"d": 0}}, limit],
        ],
    )


@pytest.mark.backlog_fixed("RM-1005")
def test_a_facets_stages_are_reordered(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 moves a `$match` or `$skip` ahead of a `$project` in a
    `$facet`'s pipeline; this server listed them as written."""
    moved = ({"$match": {"a": 1}}, {"$skip": 1})
    _compare(
        rust_mongo,
        mongod,
        [[{"$facet": {"f": [{"$project": {"b": 0}}, stage]}}] for stage in moved],
    )


@pytest.mark.backlog_fixed("RM-1005")
def test_a_facets_matches_move_as_a_pipelines_do(rust_mongo: Any, mongod: Any) -> None:
    """A `$facet`'s `$match` splits and moves through a `$project`, `$unset`
    or `$set` as at the top level, and stays behind one that drops a field
    it reads (measured 8.2.11)."""
    b = {"$project": {"b": 0}}
    pipelines = [
        [b, {"$match": {"b": 1}}],
        [b, {"$match": {"a": 1, "b": 1}}],
        [b, {"$match": {"b.x": 1}}],
        [b, {"$skip": 1}, {"$match": {"a": 1}}],
        [{"$unset": "b"}, {"$match": {"a": 1}}],
        [{"$project": {"a": 1}}, {"$match": {"a": 1}}],
        [{"$set": {"z": 1}}, {"$match": {"a": 1}}],
        [b, {"$limit": 1}],
        [b, {"$match": {"$expr": {"$eq": ["$a", 1]}}}],
        [b, {"$project": {"c": 0}}, {"$match": {"a": 1}}],
    ]
    _compare(rust_mongo, mongod, [[{"$facet": {"f": p}}] for p in pipelines])


@pytest.mark.backlog_fixed("RM-1006")
def test_a_group_behind_a_pipeline_lookup_projects_its_fields(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 projects `{a: 1, _id: 0}` in the query; this server
    read the whole document."""

    def answer(client: Any) -> Any:
        client.drop_database("rmexl")
        db = client.rmexl
        db.c.insert_one({"_id": 1, "a": 1})
        pipeline = [
            {"$lookup": {"from": "c", "as": "j", "pipeline": [{"$project": {"b": 0}}]}},
            {"$group": {"_id": "$a"}},
        ]
        reply = db.command("aggregate", "c", pipeline=pipeline, explain=True)
        return reply["stages"][0]["$cursor"]["queryPlanner"]["winningPlan"].get("transformBy")

    theirs = mongo_answer(lambda: answer(mongod))
    assert theirs == ("ok", {"a": 1, "_id": 0})
    assert mongo_answer(lambda: answer(rust_mongo)) == theirs


@pytest.mark.backlog_fixed("RM-1006")
def test_a_pipeline_lookup_reads_its_let_and_local_field(rust_mongo: Any, mongod: Any) -> None:
    """A `$lookup` with a `pipeline` reads its `let` variables and its
    `localField`, and writes its `as`, as mongod 8.2.11 projects."""

    def answer(client: Any, lookup: dict) -> Any:
        client.drop_database("rmexl")
        db = client.rmexl
        db.c.insert_one({"_id": 1, "a": 1, "b": 2, "k": 3})
        pipeline = [
            {"$lookup": {"from": "c", "as": "j", "pipeline": [{"$project": {"b": 0}}], **lookup}},
            {"$group": {"_id": "$a", "n": {"$sum": {"$size": "$j"}}}},
        ]
        reply = db.command("aggregate", "c", pipeline=pipeline, explain=True)
        return reply["stages"][0]["$cursor"]["queryPlanner"]["winningPlan"].get("transformBy")

    for lookup in (
        {"let": {"v": "$b"}},
        {"localField": "k", "foreignField": "k"},
        {"let": {"r": "$$ROOT"}},
    ):
        theirs = mongo_answer(lambda lookup=lookup: answer(mongod, lookup))
        assert mongo_answer(lambda lookup=lookup: answer(rust_mongo, lookup)) == theirs, lookup


@pytest.mark.backlog_fixed("RM-1007")
def test_a_set_moves_into_both_sides_of_a_union(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists the `$set` ahead of the `$unionWith`; this server
    listed it behind."""
    pipeline = [
        {"$unionWith": {"coll": "c", "pipeline": [{"$project": {"b": 0}}]}},
        {"$set": {"q": 1}},
    ]

    def names(answers: list) -> Any:
        [(kind, stages)] = answers
        return kind, [next(iter(s)) for s in stages] if kind == "ok" else stages

    theirs = names(_explained(mongod, [pipeline]))
    assert theirs == ("ok", ["$set", "$unionWith"])
    assert names(_explained(rust_mongo, [pipeline])) == theirs
