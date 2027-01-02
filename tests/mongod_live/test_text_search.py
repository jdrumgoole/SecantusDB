"""`$text` and text indexes against a live mongod (8.2.11, 2026-12-29).

The random sweeps are `tools/probes/text_search.py`'s, which runs far more of
them by hand; the tables beside them hold what those do not reach: how a text
index's spec is read, the refusals, the commands that take a filter, and the
plans and counts `explain` gives."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pymongo
import pytest
from tools.probes import text_search

from tests.backlog.conftest import mongo_answer, rust_mongo_server
from tests.backlog.opdebug import no_timed_yields_on
from tests.backlog.test_rm_storage_model import (
    _assert_no_findings,
    _mongod_answers,
    _mongod_on,
    _mongod_on_secantus_store,
    _mongod_store_at,
    _stop_mongod,
    _until_primary,
    _validation_findings,
)
from tests.mongod_live.conftest import same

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
    db.p.insert_many([{"_id": i, "p": i % 2, "a": a, "s": -i} for i, a in enumerate(words)])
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
    *(
        _pipeline({"$limit": 1}, {"$unionWith": {"coll": coll, "pipeline": stages}})
        for coll in ("c", "plain")
        for stages in (
            [{"$match": COFFEE}],
            [{"$match": COFFEE}, {"$match": {"n": 1}}],
            [{"$match": COFFEE}, {"$limit": 2}, {"$match": {"n": 1}}],
            [{"$match": COFFEE}, {"$count": "n"}],
        )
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
    # A search in an `$or`: what each branch reads, in what order.
    _explain(_find({"$or": [COFFEE, {"n": 2}]}, projection={"s": SCORE})),
    _explain(_find({"$or": [COFFEE, {"n": 2, "_id": {"$gt": 1}}]}, projection={"_id": 1})),
    _explain(_find({"$or": [{"$and": [COFFEE, {"n": 1}]}, {"n": 2}], "a": {"$exists": True}})),
    _find({"$or": [{"$or": [{"n": 1}, {"_id": 2}], **COFFEE}, {"n": 5}, {"b": 1}]}),
    _find({"$or": [COFFEE, {"n": 1}], "n": 1}, sort={"_id": 1}),
    # A collection there is none of.
    {"count": "missing", "query": COFFEE},
    {"count": "missing", "query": {"$nor": [COFFEE]}},
    {"count": "missing", "query": {"$and": [COFFEE, COFFEE]}},
    {"update": "missing", "updates": [{"q": COFFEE, "u": {"$set": {"z": 1}}}]},
    {"update": "missing", "updates": [{"q": COFFEE, "u": {"$set": {"z": 1}}, "upsert": True}]},
    {"findAndModify": "missing", "query": COFFEE, "update": {"$set": {"z": 1}}, "upsert": True},
    # The score where no stage, or another one, has it.
    {"update": "c", "updates": [{"q": COFFEE, "u": [{"$set": {"z": SCORE, "y": 1}}]}]},
    _pipeline({"$match": COFFEE}, {"$group": {"_id": "$n"}}, {"$sort": {"_id": 1, "s": SCORE}}),
    _pipeline({"$match": COFFEE}, {"$redact": {"$cond": [SCORE, "$$KEEP", "$$PRUNE"]}}),
    _pipeline({"$group": {"_id": "$n"}}, {"$sort": {"_id": 1, "s": {"$meta": "randVal"}}}),
    _explain(
        _pipeline({"$match": COFFEE}, {"$sort": {"n": 1}}, {"$project": {"s": SCORE}}),
        "queryPlanner",
    ),
    _pipeline(
        {
            "$rankFusion": {
                "input": {
                    "pipelines": {
                        "words": [{"$match": COFFEE}, {"$sort": BY_SCORE}],
                        "newest": [{"$sort": {"_id": -1}}, {"$limit": 2}],
                    }
                }
            }
        },
        {"$project": {"s": {"$meta": "score"}}},
        {"$sort": {"_id": 1}},
    ),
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


@pytest.mark.parametrize(
    "stages",
    [
        [{"$project": {"s": SCORE}}, {"$sort": {"_id": 1}}],
        [{"$sort": BY_SCORE}, {"$project": {"a": 1}}],
        [{"$match": COFFEE}],
    ],
    ids=repr,
)
def test_a_view_that_searches(rust_mongo: Any, mongod: Any, stages: Any) -> None:
    def answer(client: Any) -> Any:
        db = _seed(client)
        db.drop_collection("found")
        db.command("create", "found", viewOn="c", pipeline=[{"$match": COFFEE}])
        return _stable(list(mongo_answer(lambda: db.command(_pipeline(*stages, coll="found")))))

    same(answer(rust_mongo), answer(mongod))


@pytest.mark.parametrize("command", COMMANDS, ids=repr)
def test_a_command(rust_mongo: Any, mongod: Any, command: Any) -> None:
    def answer(client: Any) -> Any:
        db = _seed(client)
        said = mongo_answer(lambda: db.command(command))
        left = [list(db[c].find(sort=[("_id", 1)])) for c in ("c", "p", "plain")]
        checked = db.command("validate", "c", full=True)
        return [_stable(list(said)), left, checked["valid"], checked["keysPerIndex"]]

    # An `explain` that runs the plan reports what a yield on time adds.
    with no_timed_yields_on(rust_mongo, mongod):
        ours, theirs = answer(rust_mongo), answer(mongod)
    same(ours, theirs)


def _write_searchable(client: pymongo.MongoClient) -> None:
    """Each kind of text index, over documents written before and after it."""
    db = client["app"]
    specs: dict[str, tuple[list, dict]] = {
        "plain": ([("a", "text")], {}),
        "weighed": ([("a", "text"), ("b", "text")], {"weights": {"a": 10, "b.c": 3}}),
        "wild": ([("$**", "text")], {"default_language": "french"}),
        "compound": ([("p", 1), ("a", "text"), ("s", -1)], {}),
        "partial": ([("a", "text")], {"partialFilterExpression": {"p": {"$gt": 0}}}),
    }
    long = "coffee" * 60
    for name, (key, options) in specs.items():
        docs = [
            {"_id": 1, "p": 1, "s": 1, "a": "Coffee shops, coffee"},
            {"_id": 2, "p": 0, "s": 2.5, "a": ["tea", "a café"], "b": {"c": "coffee"}},
            {"_id": 3, "p": 1, "s": None, "a": long},
            {"_id": 4, "p": 1, "a": "les cafés", "language": "french"},
            {"_id": 5, "p": 2, "a": "coffee\0tea"},
        ]
        db[name].insert_many(docs[:3])
        db[name].create_index(key, name="words", **options)
        db[name].insert_many(docs[3:])
        db[name].update_one({"_id": 1}, {"$set": {"b": {"c": "running shops"}}})


def _searched(client: pymongo.MongoClient) -> dict[str, Any]:
    db = client["app"]
    out: dict[str, Any] = {}
    for name in sorted(db.list_collection_names()):
        out[f"{name} index"] = [dict(ix) for ix in db[name].list_indexes()]
        for search in ("coffee", "shop -tea", '"a café"', "cafés", "run", "coffee" * 60):
            for prefix in (0, 1, 2):
                read = {
                    "find": name,
                    "filter": {"p": prefix, "$text": {"$search": search}},
                    "projection": {"s": SCORE, "_id": 1},
                    "sort": {"_id": 1},
                }
                # The partial index does not hold what has `p` 0: refused.
                out[f"{name} {search} {prefix}"] = mongo_answer(
                    lambda read=read: db.command(read)["cursor"]["firstBatch"]
                )
    return out


@pytest.mark.parametrize("key", [[("t", "text")], [("p", 1), ("t", "text"), ("q", 1)]], ids=repr)
def test_an_index_is_multikey_from_two_terms(rust_mongo: Any, mongod: Any, key: Any) -> None:
    """From the first document with two terms on, whether the index is built
    over it or written to, and after it is gone."""

    def marks(client: Any) -> list[Any]:
        coll = client["text_multikey"]["c"]
        out = []

        def look() -> None:
            [listed] = coll.aggregate([{"$listCatalog": {}}])
            md = listed["md"]["indexes"][-1]
            out.append({k: v for k, v in md.items() if "multikey" in k.lower()})

        for built_first in (True, False):
            for words in ("w", "w x", None):
                coll.drop()
                if built_first:
                    coll.create_index(key)
                if words is not None:
                    coll.insert_many([{"t": words} for _ in range(3)])
                if not built_first:
                    coll.create_index(key)
                look()
                coll.insert_one({"t": "a b c"})
                look()
                coll.delete_many({})
                look()
        return out

    same(marks(rust_mongo), marks(mongod))


def test_mongod_searches_a_store_secantus_wrote(tmp_path: Path) -> None:
    """mongod finds its own text indexes in the store: every key validates,
    and each search finds the same documents with the same scores."""
    ours: dict[str, Any] = {}

    def setup(client: pymongo.MongoClient) -> None:
        _write_searchable(client)
        ours.update(_searched(client))

    with _mongod_on_secantus_store(tmp_path, setup) as mongod:
        names = mongod["app"].list_collection_names()
        _assert_no_findings({n: _validation_findings(mongod, "app", n) for n in names})
        found = _searched(mongod)
        same(ours, found)
        assert found["plain coffee 1"][1][0]["s"] > 1, "the searches find something"
        # Its writes find the keys ours made.
        for name in names:
            mongod["app"][name].update_many({}, {"$set": {"a": "tea"}})
            mongod["app"][name].delete_many({"_id": {"$lt": 3}})
        # A table just written to is "actively in use" to mongod's `validate`
        # until a checkpoint takes it, its own store's too.
        mongod.admin.command("fsync")
        _assert_no_findings({n: _validation_findings(mongod, "app", n) for n in names})


@pytest.mark.parametrize("kill", [False, True], ids=["stopped", "killed"])
def test_secantus_searches_a_store_mongod_wrote(tmp_path: Path, kill: bool) -> None:
    """The other way, and back: our writes to mongod's text index leave the
    keys mongod's `validate` expects."""
    theirs: dict[str, Any] = {}

    def setup(client: pymongo.MongoClient) -> None:
        _write_searchable(client)
        theirs.update(_searched(client))

    store, _ = _mongod_store_at(tmp_path, setup, kill=kill)
    with rust_mongo_server(store) as rust:
        same(_searched(rust), theirs)
        names = rust["app"].list_collection_names()
        for name in names:
            checked = rust["app"].command("validate", name, full=True)
            assert checked["valid"], checked
            rust["app"][name].update_one({"_id": 1}, {"$set": {"a": "tea shops"}})
            rust["app"][name].insert_one({"_id": 9, "p": 1, "a": "more coffee"})
            rust["app"][name].delete_one({"_id": 3})
        left = _searched(rust)
        port = (rust.address or ("", 0))[1]
    proc, mongod = _mongod_on(store, port, "rs0")
    try:
        assert mongod is not None, "mongod refused the store (see its log beside the store)"
        with _mongod_answers(store):
            _until_primary(mongod)
            _assert_no_findings({n: _validation_findings(mongod, "app", n) for n in names})
            same(left, _searched(mongod))
    finally:
        _stop_mongod(proc, mongod)
