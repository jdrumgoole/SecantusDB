"""`$text` and text indexes against a live mongod (8.2.11, 2026-12-29).

The random sweeps are `tools/probes/text_search.py`'s, which runs far more of
them by hand; the tables beside them hold what those do not reach: how a text
index's spec is read, the refusals, the commands that take a filter, and the
plans and counts `explain` gives."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same
from tools.probes import text_search

SCORE = {"$meta": "textScore"}
COFFEE = {"$text": {"$search": "coffee"}}
TEXT = {"a": "text"}


@pytest.mark.parametrize("sweep", ["scores", "filters", "code-points"])
@pytest.mark.parametrize("seed", [1, 2, 3])
def test_a_sweep_of_the_probe(rust_mongo: Any, mongod: Any, sweep: str, seed: int) -> None:
    run = text_search.SWEEPS[sweep]
    ours, theirs = (run(client["probe_text"], seed) for client in (rust_mongo, mongod))
    assert len(theirs) > 50 or sweep == "scores"
    same(ours, theirs)


SPECS: list[tuple[dict[str, Any], dict[str, Any]]] = [
    (TEXT, {}),
    ({"b": "text", "a": "text"}, {"weights": {"c": 3, "a": 2}}),
    ({"$**": "text"}, {"weights": {"z": 4}}),
    ({"p": 1, "a": "text", "s": -1}, {}),
    ({"p": 1, "a": "text", "s": 1, "b": "text"}, {}),
    ({"p": "hashed", "a": "text"}, {}),
    ({"p": "2dsphere", "a": "text"}, {}),
    ({"_fts": "text", "_ftsx": 1}, {"weights": {"a": 1}}),
    ({"_fts": "text", "_ftsx": 1}, {}),
    ({"_fts": 1}, {}),
    ({"a": 1}, {"weights": {"a": 1}}),
    ({"a": 1}, {"default_language": "english"}),
    *(
        (TEXT, options)
        for options in (
            {"default_language": "fr"},
            {"default_language": "Danish"},
            {"default_language": "klingon"},
            {"default_language": 1},
            {"language_override": "$a"},
            {"language_override": "lang"},
            {"weights": {"a": 0}},
            {"weights": {"a": 1.5}},
            {"weights": {"a": 100000}},
            {"weights": {"$a": 1}},
            {"weights": "x"},
            {"textIndexVersion": 3.0},
            {"textIndexVersion": 4},
            {"unique": True},
            {"sparse": True},
            {"collation": {"locale": "fr"}},
            {"collation": {"locale": "simple"}},
            {"partialFilterExpression": {"b": 1}},
            {"expireAfterSeconds": 5},
        )
    ),
]


@pytest.mark.parametrize(("key", "options"), SPECS, ids=repr)
def test_an_index_spec(rust_mongo: Any, mongod: Any, key: Any, options: Any) -> None:
    def created(client: Any) -> Any:
        db = client["text_specs"]
        db.drop_collection("t")
        spec = {"key": key, "name": "ix", **options}
        answer = mongo_answer(lambda: db.command("createIndexes", "t", indexes=[spec]))
        return answer[1:] if answer[0] == "err" else list(db.t.list_indexes())

    same(created(rust_mongo), created(mongod))


def _seed(client: Any) -> Any:
    db = client["text_commands"]
    for name in ("c", "p", "plain"):
        db.drop_collection(name)
    words = ["coffee shop", "tea coffee", "cake", "coffee coffee", "tea cake shop", "milk"]
    db.c.insert_many([{"_id": i, "a": a, "n": i % 3} for i, a in enumerate(words)])
    db.c.create_index([("a", "text")])
    db.c.create_index("n")
    db.p.insert_many(
        [{"_id": i, "p": i % 2, "a": a, "s": -i} for i, a in enumerate(words)]
    )
    db.p.create_index([("p", 1), ("a", "text"), ("s", 1)])
    db.plain.insert_one({"_id": 1, "a": "coffee"})
    return db


def _find(filter_: Any, coll: str = "c", **more: Any) -> dict[str, Any]:
    return {"find": coll, "filter": filter_, **more}


def _pipeline(*stages: Any, coll: str = "c") -> dict[str, Any]:
    return {"aggregate": coll, "pipeline": list(stages), "cursor": {}}


def _explain(command: dict[str, Any], verbosity: str = "executionStats") -> dict[str, Any]:
    return {"explain": command, "verbosity": verbosity}


BY_SCORE = {"s": SCORE, "_id": 1}
COMMANDS: list[dict[str, Any]] = [
    # What a `$text` may say.
    *(
        _find({"$text": argument})
        for argument in (
            1,
            {},
            {"$search": 1},
            {"$search": "a", "zz": 1},
            {"$search": "a", "$language": "klingon"},
            {"$search": "a", "$caseSensitive": 1},
            {"$search": ""},
            {"$search": "the"},
            {"$search": "-coffee"},
            {"$search": '"coffee shop"'},
            {"$search": '"tea cake" coffee'},
        )
    ),
    # Where it may stand.
    _find(COFFEE, "plain"),
    _find(COFFEE, "missing"),
    _find({"$and": [COFFEE, COFFEE]}),
    _find({"$nor": [COFFEE]}),
    _find({"a": {"$elemMatch": COFFEE}}),
    _find({"$or": [COFFEE, {"b": 1}]}),
    _find(COFFEE, hint={"n": 1}),
    _find(COFFEE, sort={"$natural": 1}),
    _find({**COFFEE, "a": {"$near": [0, 0]}}),
    _find(COFFEE, "p"),
    _find({**COFFEE, "p": {"$gt": 0}}, "p"),
    # What it finds, and the score.
    _find(COFFEE, sort=BY_SCORE, projection={"s": SCORE}),
    _find(COFFEE, sort=BY_SCORE, projection={"s": SCORE}, limit=1),
    _find(COFFEE, sort={"_id": -1}, projection={"_id": 1, "twice": {"$add": [SCORE, SCORE]}}),
    _find({**COFFEE, "p": 1, "s": {"$lt": -1}}, "p", sort=BY_SCORE, projection={"s": SCORE}),
    _find(
        {"$or": [{**COFFEE, "n": 0}, {"n": 2}]}, sort={"_id": 1}, projection={"_id": 1, "s": SCORE}
    ),
    _find({}, projection={"s": SCORE}),
    _find({}, sort={"s": SCORE}),
    _find({}, hint="a_text", projection={"_id": 1}),
    {"count": "c", "query": COFFEE},
    {"distinct": "c", "key": "n", "query": COFFEE},
    # Pipelines.
    _pipeline({"$match": COFFEE}, {"$sort": BY_SCORE}, {"$project": {"s": SCORE}}),
    _pipeline({"$match": COFFEE}, {"$group": {"_id": None, "s": {"$sum": SCORE}}}),
    _pipeline({"$sort": {"n": 1}}, {"$match": COFFEE}),
    _pipeline({"$match": {"n": 1}}, {"$match": COFFEE}),
    _pipeline({"$project": {"s": SCORE}}),
    _pipeline({"$facet": {"x": [{"$match": COFFEE}]}}),
    _pipeline(
        {"$limit": 1},
        {"$lookup": {"from": "c", "as": "x", "pipeline": [{"$match": COFFEE}, {"$count": "n"}]}},
        {"$project": {"_id": 1, "x": 1}},
    ),
    _pipeline(
        {"$limit": 1},
        {"$unionWith": {"coll": "c", "pipeline": [{"$match": COFFEE}, {"$sort": BY_SCORE}]}},
    ),
    _pipeline({"$geoNear": {"near": [0, 0], "distanceField": "d", "query": COFFEE}}),
    # Writes.
    {"update": "c", "updates": [{"q": COFFEE, "u": {"$set": {"z": 1}}, "multi": True}]},
    {"update": "c", "updates": [{"q": COFFEE, "u": {"$set": {"a": "tea"}}, "multi": True}]},
    {"update": "plain", "updates": [{"q": COFFEE, "u": {"$set": {"z": 1}}}]},
    {"update": "c", "updates": [{"q": {"_id": 1}, "u": {"$pull": {"a": COFFEE}}}]},
    {"delete": "c", "deletes": [{"q": {**COFFEE, "n": 0}, "limit": 0}]},
    {
        "findAndModify": "c",
        "query": COFFEE,
        "sort": BY_SCORE,
        "update": {"$set": {"a": "x"}},
        "fields": {"s": SCORE},
    },
    {"findAndModify": "c", "query": COFFEE, "sort": BY_SCORE, "remove": True},
    # The plans, with what each stage counted.
    _explain(_find(COFFEE)),
    _explain(_find({"$text": {"$search": "coffee tea -milk"}, "n": 1})),
    _explain(_find(COFFEE, projection={"s": SCORE})),
    _explain(_find(COFFEE, sort=BY_SCORE, limit=2)),
    _explain(_find({**COFFEE, "p": 1, "s": -1}, "p")),
    _explain(_find({"$or": [COFFEE, {"n": 2}]})),
    _explain(_find({}, hint="a_text")),
    _explain({"count": "c", "query": COFFEE}),
    _explain({"delete": "c", "deletes": [{"q": COFFEE, "limit": 0}]}),
    _explain({"findAndModify": "c", "query": COFFEE, "remove": True}),
    _explain(_pipeline({"$match": COFFEE}, {"$project": {"s": SCORE}})),
]

#: A reply's fields of one run, or of one build.
VOLATILE = {
    "$clusterTime",
    "operationTime",
    "electionId",
    "opTime",
    "serverInfo",
    "serverParameters",
    "executionTimeMillis",
    "executionTimeMillisEstimate",
    "optimizationTimeMillis",
    "peakTrackedMemBytes",
}


def _stable(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: _stable(v) for k, v in value.items() if k not in VOLATILE}
    return [_stable(v) for v in value] if isinstance(value, list) else value


@pytest.mark.parametrize("command", COMMANDS, ids=repr)
def test_a_command(rust_mongo: Any, mongod: Any, command: Any) -> None:
    def answer(client: Any) -> Any:
        db = _seed(client)
        said = mongo_answer(lambda: db.command(command))
        left = [list(db[c].find(sort=[("_id", 1)])) for c in ("c", "p", "plain")]
        checked = db.command("validate", "c", full=True)
        return [_stable(list(said)), left, checked["valid"], checked["keysPerIndex"]]

    same(answer(rust_mongo), answer(mongod))
