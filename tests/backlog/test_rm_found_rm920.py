"""Gap tests for what the RM-920 sweep found beside it, compared with
mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer


def _db(client: Any) -> Any:
    client.drop_database("rmf920")
    client.rmf920.c.insert_one({"_id": 7, "a": 1})
    return client.rmf920


def _explain(client: Any, projection: dict) -> Any:
    command = {
        "aggregate": "c",
        "pipeline": [{"$limit": 2}, {"$project": projection}],
        "cursor": {},
    }
    db = _db(client)
    return mongo_answer(
        lambda: db.command("explain", command, verbosity="queryPlanner")["stages"][-1]
    )


@pytest.mark.backlog_fixed("RM-1070")
@pytest.mark.parametrize(
    "spec",
    [{"_id": "$a", "a": 1}, {"b": "$a", "_id": "$a", "a": 1}, {"b": "$a", "_id": "$a"}],
)
def test_a_computed_id_follows_the_included_fields(
    rust_mongo: Any, mongod: Any, spec: dict
) -> None:
    """mongod 8.2.11 appended a computed `_id` after the included fields, in
    spec order; this server had kept it first."""

    def fields(client: Any) -> Any:
        db = _db(client)
        pipeline = [{"$project": spec}]
        return mongo_answer(
            lambda: (
                [list(d.items()) for d in db.c.aggregate(pipeline)],
                [list(d.items()) for d in db.c.find({}, spec)],
            )
        )

    assert fields(rust_mongo) == fields(mongod)


@pytest.mark.backlog_fixed("RM-1071")
@pytest.mark.parametrize(
    "op",
    [
        "$toString",
        "$toInt",
        "$toLong",
        "$toDouble",
        "$toDecimal",
        "$toBool",
        "$toDate",
        "$toObjectId",
        "$toUUID",
    ],
)
@pytest.mark.parametrize("arg", ["$a", ["$a"]])
def test_to_string_is_listed_as_a_convert(rust_mongo: Any, mongod: Any, op: str, arg: Any) -> None:
    """mongod 8.2.11 listed the `$convert` it parses a `$toX` into; this
    server had listed the shorthand as written."""
    spec = {"k": {op: arg}}
    assert _explain(rust_mongo, spec) == _explain(mongod, spec)


@pytest.mark.backlog_fixed("RM-1072")
def test_explain_refuses_text_score_without_text(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 refused it with 40218; this server's `explain` had
    answered a plan."""
    spec = {"k": {"$meta": "textScore"}}
    assert _explain(rust_mongo, spec) == _explain(mongod, spec)


@pytest.mark.backlog_fixed("RM-1072")
@pytest.mark.parametrize("explain", [False, True])
@pytest.mark.parametrize(
    "pipeline",
    [
        [{"$project": {"k": {"$meta": "textScore"}}}],
        [{"$sort": {"k": {"$meta": "textScore"}}}],
        [{"$addFields": {"k": {"$add": [1, {"$meta": "textScore"}]}}}],
        [{"$match": {"a": 1}}, {"$project": {"k": {"$meta": "textScore"}}}],
        [{"$match": {"a": 1}}, {"$sort": {"k": {"$meta": "textScore"}}}],
        [{"$project": {"a": 1}}, {"$sort": {"k": {"$meta": "textScore"}}}],
        [{"$limit": 1}, {"$sort": {"k": {"$meta": "textScore"}}}],
    ],
)
def test_text_score_without_text_is_refused_over_no_documents(
    rust_mongo: Any, mongod: Any, pipeline: list, explain: bool
) -> None:
    """mongod 8.2.11 refused a pipeline reading the text score with no
    `$text` when it parsed it, over an empty collection too, run or
    explained."""

    def answer(client: Any) -> Any:
        client.drop_database("rmf920e")
        db = client.rmf920e
        db.create_collection("c")
        command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
        if explain:
            return mongo_answer(
                lambda: db.command("explain", command, verbosity="queryPlanner") and "ok"
            )
        return mongo_answer(lambda: db.command(command)["cursor"]["firstBatch"])

    assert answer(rust_mongo) == answer(mongod)
