"""`$vectorSearch` and the search-index commands against a live mongod
(8.2.11, 2026-12-29).

mongod asks a second process, `mongot`, what a search finds. A stand-in
answers in its place (`tools/probes/mongot_stand_in.py`), with the scores the
documented formula gives, so what is compared is mongod's own half: what it
refuses, what the stages behind a search make of its score, and `explain`.
What `mongot` answers is in `tests/test_rust_vector_search.py`."""

from __future__ import annotations

import time
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest
from tools.probes.mongot_stand_in import MongotStandIn, found, listed

from tests.backlog.conftest import _replica_set, mongo_answer, rust_mongo_server
from tests.backlog.test_rm_storage_model import (
    _assert_no_findings,
    _mongod_on_secantus_store,
    _validation_findings,
)
from tests.mongod_live.conftest import same
from tests.mongod_live.test_stage_first_pass import _HOLDERS, _RUNS

SEARCH = {
    "$vectorSearch": {
        "index": "x",
        "path": "v",
        "queryVector": [1.0, 2.0],
        "numCandidates": 10,
        "limit": 3,
    }
}
LIST = {"$listSearchIndexes": {}}
VECTORS = {
    "fields": [
        {"type": "vector", "path": "v", "numDimensions": 2, "similarity": "cosine"},
        {"type": "filter", "path": "a"},
    ]
}
INDEX = {"name": "x", "type": "vectorSearch", "definition": VECTORS}
# (1 + cos) / 2 of [1, 2] and [1, i], as the `float` a search scores with.
SCORES = [(2, 1.0), (1, 0.974341630935669), (0, 0.7236068248748779)]

VECTOR = {"$meta": "vectorSearchScore"}
SCORE = {"$meta": "score"}


@pytest.fixture(scope="module")
def beside_mongot() -> Iterator[Any]:
    """A mongod whose searches the stand-in answers."""
    with MongotStandIn() as mongot:
        mongot.replies["vectorSearch"] = found(SCORES)
        mongot.replies["manageSearchIndex"] = listed([{"id": "a", "name": "x"}])
        host = f"127.0.0.1:{mongot.port}"
        for client in _replica_set(
            f"mongotHost={host}",
            f"searchIndexManagementHostAndPort={host}",
            "useGrpcForSearch=false",
        ):
            client["vs"]["c"].insert_many(_docs())
            client["vs"]["g"].insert_one({"_id": 0, "a": 9})
            yield client


@pytest.fixture(scope="module")
def searched(rust_mongo: Any) -> Any:
    rust_mongo["vs"]["c"].insert_many(_docs())
    rust_mongo["vs"]["g"].insert_one({"_id": 0, "a": 9})
    rust_mongo["vs"].command("createSearchIndexes", "c", indexes=[INDEX])
    return rust_mongo


def _docs() -> list[dict[str, Any]]:
    return [{"_id": i, "v": [1.0, float(i)], "a": i, "t": "w"} for i in range(3)]


def _batch(client: Any, pipeline: list[Any], **options: Any) -> Any:
    command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}, **options}
    return mongo_answer(lambda: client["vs"].command(command)["cursor"]["firstBatch"])


def _search(**changes: Any) -> dict[str, Any]:
    return {"$vectorSearch": {**SEARCH["$vectorSearch"], **changes}}


REFUSED: list[list[Any]] = [
    *([{"$vectorSearch": spec}] for spec in (1, "x", [], None)),
    *([_search(limit=n)] for n in (0, -1, "3", None, True, [], float("nan"))),
    *(
        [_search(filter=f)]
        for f in (1, {"$text": {"$search": "x"}}, {"$where": "1"}, {"a": {"$nope": 1}}, {"$n": 1})
    ),
    [{"$match": {}}, SEARCH],
    [SEARCH, SEARCH],
    [{"$facet": {"x": [SEARCH]}}],
    [{"$lookup": {"from": "c", "pipeline": [SEARCH], "as": "x"}}],
    [
        {
            "$lookup": {
                "from": "c",
                "localField": "a",
                "foreignField": "a",
                "pipeline": [SEARCH],
                "as": "x",
            }
        }
    ],
    [
        {
            "$lookup": {
                "from": "c",
                "localField": "a",
                "foreignField": "a",
                "pipeline": [LIST],
                "as": "x",
            }
        }
    ],
    [{"$unionWith": {"coll": "c", "pipeline": [_search(limit=0)]}}],
    [{"$changeStream": {}}, SEARCH],
    *([{"$listSearchIndexes": spec}] for spec in (1, None, [], "x", {"name": 1}, {"nope": 1})),
    [{"$listSearchIndexes": {"name": "x", "id": "i"}}],
    [{"$match": {}}, LIST],
    [LIST, {"$project": {"s": SCORE}}],
]


@pytest.mark.parametrize("pipeline", REFUSED, ids=repr)
def test_a_refusal(searched: Any, beside_mongot: Any, pipeline: Any) -> None:
    ours, theirs = (_batch(client, pipeline) for client in (searched, beside_mongot))
    assert theirs[0] == "err"
    same(ours, theirs)


@pytest.mark.parametrize("target", ["c", 1])
@pytest.mark.parametrize("stage", [SEARCH, LIST], ids=["search", "list"])
@pytest.mark.parametrize("holder", [*_HOLDERS, *_RUNS])
def test_where_a_stage_may_not_stand(
    searched: Any, beside_mongot: Any, holder: str, stage: dict[str, Any], target: Any
) -> None:
    """Ahead of a stage refused for what it holds, and behind one."""
    bad: dict[str, Any] = {"$project": {}}
    _, command, before, after = _RUNS.get(holder, ("", {}, [], []))
    ran = _HOLDERS.get(holder, lambda s: [*before, s, *after])(stage)
    answers: list[dict[str, Any]] = []
    for client in (searched, beside_mongot):
        found = {}
        for name, pipeline in (
            ("alone", ran),
            ("ahead", [*ran, bad]),
            ("behind", [bad, *ran]),
            ("in a change stream", [{"$changeStream": {}}, *ran]),
        ):
            # Each server's own service finds its own documents.
            answer = _batch(client, pipeline, **{**command, "aggregate": target})
            found[name] = answer if answer[0] == "err" else "ran"
        answers.append(found)
    same(*answers)


def test_a_field_not_given_is_for_mongot_to_refuse(searched: Any, beside_mongot: Any) -> None:
    """mongod asks `mongot` even so, and here the stand-in answers. This
    server's own search says what is missing."""
    for spec in ({}, {k: v for k, v in SEARCH["$vectorSearch"].items() if k != "limit"}):
        theirs = _batch(beside_mongot, [{"$vectorSearch": spec}])
        assert theirs[0] != "err", theirs
        ours = _batch(searched, [{"$vectorSearch": spec}])
        assert ours[0] == "err" and "is required" in str(ours), ours


@pytest.mark.parametrize("level", ["local", "available", "majority", "snapshot", "linearizable"])
@pytest.mark.parametrize("stage", [SEARCH, {"$listSearchIndexes": {"name": "none"}}], ids=repr)
def test_a_read_concern(searched: Any, beside_mongot: Any, stage: Any, level: str) -> None:
    pipeline = [stage, {"$count": "n"}] if stage is SEARCH else [stage, {"$match": {"n": 1}}]
    same(*(_batch(c, pipeline, readConcern={"level": level}) for c in (searched, beside_mongot)))


BEHIND: list[dict[str, Any]] = [
    {"$match": {"a": {"$gt": 0}}},
    {"$match": {"$expr": {"$gt": [VECTOR, 0.75]}}},
    {"$redact": {"$cond": [{"$gt": [VECTOR, 0.75]}, "$$KEEP", "$$PRUNE"]}},
    {"$setWindowFields": {"sortBy": {"a": 1}, "output": {"r": {"$sum": VECTOR}}}},
    {"$setWindowFields": {"sortBy": {"s": VECTOR}, "output": {"r": {"$documentNumber": {}}}}},
    {"$_internalSetWindowFields": {"output": {"r": {"$rank": {}}}}},
    {
        "$lookup": {
            "from": "g",
            "let": {"s": VECTOR},
            "pipeline": [{"$project": {"q": "$$s"}}],
            "as": "j",
        }
    },
    {"$lookup": {"from": "g", "pipeline": [{"$project": {"s": VECTOR}}], "as": "j"}},
    {"$replaceRoot": {"newRoot": {"s": VECTOR}}},
    {"$replaceWith": "$$ROOT"},
    {"$addFields": {"r": "$$ROOT"}},
    {"$group": {"_id": None, "s": {"$sum": VECTOR}, "r": {"$push": "$$ROOT"}}},
    {"$bucket": {"groupBy": VECTOR, "boundaries": [0, 0.8, 2]}},
    {"$facet": {"x": [{"$project": {"s": VECTOR}}], "y": [{"$sort": {"s": SCORE}}]}},
    {"$fill": {"output": {"z": {"value": VECTOR}}}},
    {"$sort": {"s": VECTOR}},
    {"$sort": {"a": 1, "s": SCORE}},
    {"$sort": {"k": {"$meta": "geoNearDistance"}}},
    {"$project": {"v": 0}},
    {"$unset": "v"},
    {"$unwind": "$v"},
    {"$unionWith": "g"},
    {"$unionWith": {"coll": "c", "pipeline": [SEARCH, {"$project": {"s": VECTOR}}]}},
    {"$densify": {"field": "a", "range": {"step": 1, "bounds": "full"}}},
    {"$score": {"score": VECTOR}},
    {"$score": {"score": {"$add": [SCORE, 1]}, "scoreDetails": True}},
    {"$limit": 1},
    {"$skip": 1},
    {"$count": "n"},
]
KINDS = [
    "vectorSearchScore",
    "score",
    "sortKey",
    "textScore",
    "scoreDetails",
    "searchScore",
    "searchHighlights",
    "geoNearDistance",
    "recordId",
]


@pytest.mark.parametrize("stage", BEHIND, ids=repr)
def test_a_stage_behind(searched: Any, beside_mongot: Any, stage: Any) -> None:
    same(*(_batch(client, [SEARCH, stage]) for client in (searched, beside_mongot)))
    for kind in ("vectorSearchScore", "score", "sortKey"):
        pipeline = [SEARCH, stage, {"$addFields": {"read": {"$meta": kind}}}]
        same(*(_batch(client, pipeline) for client in (searched, beside_mongot)))


@pytest.mark.parametrize("kind", KINDS)
def test_metadata(searched: Any, beside_mongot: Any, kind: str) -> None:
    pipeline = [SEARCH, {"$project": {"m": {"$meta": kind}}}]
    same(*(_batch(client, pipeline) for client in (searched, beside_mongot)))


def _window(sort_by: Any, **more: Any) -> dict[str, Any]:
    return {"$setWindowFields": {"sortBy": sort_by, "output": {"r": {"$sum": 1}}, **more}}


def _union(*stages: Any) -> dict[str, Any]:
    return {"$unionWith": {"coll": "c", "pipeline": list(stages)}}


# A document's metadata goes with it: out of a `$unionWith`, and past a stage
# that sets some of its own.
TRAVELS: list[list[Any]] = [
    [_union(SEARCH)],
    [_union(SEARCH, {"$sort": {"a": 1}}, {"$limit": 2})],
    [_union(SEARCH, _window({"a": 1}))],
    [_union(SEARCH, {"$score": {"score": "$a"}})],
    [_union(SEARCH, {"$group": {"_id": "$a"}}, {"$sort": {"_id": 1}})],
    [_union({"$limit": 1}, _union(SEARCH))],
    [_union({"$match": {"a": 1}})],
    [_union({"$sort": {"a": 1}})],
    [_union({"$score": {"score": "$a"}})],
    [{"$unionWith": "g"}],
    [_window({"a": -1})],
    [_window({"a": -1}, partitionBy="$t")],
    [_window({"s": VECTOR})],
    [_window({"v": 1})],
    [_window({"zz": 1})],
    [{"$setWindowFields": {"partitionBy": 1, "output": {"r": {"$sum": 1}}}}],
    [_window({"a": -1}), {"$sort": {"a": 1}}],
    [_window({"a": -1}), {"$score": {"score": "$a"}}],
    [{"$fill": {"sortBy": {"a": 1}, "output": {"z": {"method": "locf"}}}}],
    [{"$fill": {"sortBy": {"s": VECTOR}, "output": {"z": {"method": "locf"}}}}],
    [{"$sortByCount": VECTOR}, {"$sort": {"_id": 1}}],
    [{"$sort": {"a": 1}}],
    [{"$sample": {"size": 3}}, {"$sort": {"a": 1}}],
    [{"$redact": "$$KEEP"}],
]
READS: list[Any] = [
    lambda m: {"$project": {"m": m}},
    lambda m: {"$replaceRoot": {"newRoot": {"i": "$_id", "m": m}}},
    lambda m: {"$group": {"_id": None, "m": {"$push": m}}},
    lambda m: {"$setWindowFields": {"output": {"m": {"$push": m}}}},
    lambda m: {"$facet": {"x": [{"$addFields": {"m": m}}]}},
    lambda m: {"$sort": {"m": m, "_id": 1}},
    lambda m: {"$match": {"$expr": {"$gt": [m, 0.75]}}},
]


@pytest.mark.parametrize("kind", ["vectorSearchScore", "score", "sortKey"])
@pytest.mark.parametrize("stages", TRAVELS, ids=repr)
def test_metadata_travels(searched: Any, beside_mongot: Any, stages: Any, kind: str) -> None:
    for head in ([SEARCH], [{"$match": {"a": 0}}]):
        for read in READS:
            pipeline = [*head, *stages, read({"$meta": kind})]
            same(*(_batch(client, pipeline) for client in (searched, beside_mongot)))


_WHOLE = [{"$group": {"_id": "$_id", "d": {"$first": "$$ROOT"}}}, {"$sort": {"_id": 1}}]
_BACK = {"$replaceRoot": {"newRoot": "$d"}}
_ONLY_ID = {"$replaceRoot": {"newRoot": {"_id": "$_id", "i": "$_id"}}}


def _facet(*stages: Any, **facets: Any) -> list[Any]:
    return [{"$facet": {"d": list(stages), **facets}}, {"$unwind": "$d"}, _BACK]


# Ways a whole document goes into a field of another and is made the root again.
ROUND_TRIPS: list[list[Any]] = [
    [*_WHOLE, _BACK],
    [{"$project": {"a": 1}}, *_WHOLE, _BACK],
    [{"$addFields": {"e": "$$ROOT"}}, {"$project": {"a": 1}}, *_WHOLE, _BACK],
    [{"$addFields": {"e": "$$ROOT"}}, _ONLY_ID, *_WHOLE, _BACK],
    [*_WHOLE, *_WHOLE, _BACK, _BACK],
    _facet({"$match": {}}),
    _facet({"$project": {"a": 1}}),
    _facet(_ONLY_ID),
    _facet({"$limit": 2}, x=[{"$match": {}}]),
    _facet({"$sort": {"a": 1}}),
    _facet(*_WHOLE),
    [*_facet(*_WHOLE), _BACK],
    [*_facet({"$addFields": {"e": "$$ROOT"}}, {"$project": {"e": 1}}), {"$replaceWith": "$e"}],
]
FOUND: list[list[Any]] = [
    [SEARCH],
    [{"$sort": {"a": 1}}],
    [SEARCH, _window({"a": 1})],
    [SEARCH, {"$score": {"score": "$a"}}],
    [{"$match": {"a": 0}}, _union(SEARCH)],
]


@pytest.mark.parametrize("kind", ["vectorSearchScore", "score", "sortKey"])
@pytest.mark.parametrize("trip", ROUND_TRIPS, ids=repr)
def test_metadata_comes_back(searched: Any, beside_mongot: Any, trip: Any, kind: str) -> None:
    """A document made the root again has its metadata again, and is listed
    with no trace of it (the last stage shows the document whole)."""
    for head in FOUND:
        for last in ("$project", "$addFields"):
            pipeline = [*head, *trip, {last: {"m": {"$meta": kind}}}]
            same(*(_batch(client, pipeline) for client in (searched, beside_mongot)))


def _fusion(stage: str, pipelines: dict[str, Any], **options: Any) -> dict[str, Any]:
    given: dict[str, Any] = {"pipelines": pipelines}
    if stage == "$scoreFusion":
        given["normalization"] = "none"
    return {stage: {"input": given, **options}}


INPUTS: list[dict[str, Any]] = [
    {"v": [SEARCH]},
    {"v": [SEARCH], "w": [SEARCH, {"$limit": 2}]},
    {"v": [SEARCH], "s": [{"$sort": {"a": -1}}]},
    {"v": [SEARCH, {"$match": {"a": {"$gt": 0}}}]},
    {"v": [SEARCH, {"$sort": {"a": 1}}]},
    {"v": [SEARCH, {"$score": {"score": VECTOR}}]},
    {"v": [{"$match": {}}, SEARCH]},
]
FUSIONS = [
    *(_fusion(stage, inputs) for stage in ("$rankFusion", "$scoreFusion") for inputs in INPUTS),
    *(
        _fusion(stage, INPUTS[1], **options)
        for stage in ("$rankFusion", "$scoreFusion")
        for options in ({"scoreDetails": True}, {"combination": {"weights": {"v": 2}}})
    ),
]


@pytest.mark.parametrize("fusion", FUSIONS, ids=repr)
def test_a_fusion(searched: Any, beside_mongot: Any, fusion: Any) -> None:
    kinds = ["score"]
    if next(iter(fusion.values())).get("scoreDetails"):
        kinds.append("scoreDetails")
    for kind in kinds:
        pipeline = [fusion, {"$project": {"m": {"$meta": kind}}}]
        same(*(_batch(client, pipeline) for client in (searched, beside_mongot)))


# How many bytes a window, a `$group` or a sort held of documents that carry a
# search's metadata. Not compared: the server's model of a document's storage
# counts one kind of metadata, so of these it reports some up to a third high
# or low. (What it counts of other documents,
# `test_explain_memory_counters.py` compares.)
MEMORY = (
    "maxTotalMemoryUsageBytes",
    "maxFunctionMemoryUsageBytes",
    "maxAccumulatorMemoryUsageBytes",
    "totalOutputDataSizeBytes",
    "totalDataSizeSortedBytesEstimate",
)


def _cut(v: Any) -> Any:
    """An explain less what `mongot` says of the search, what depends on the
    clock and `MEMORY`."""
    if isinstance(v, dict):
        left = ("explain", "executionTimeMillisEstimate", "executionTimeMillis")
        left = (*left, "optimizationTimeMillis", *MEMORY)
        return {k: _cut(x) for k, x in v.items() if k not in left}
    return [_cut(x) for x in v] if isinstance(v, list) else v


def _explained(client: Any, pipeline: list[Any], verbosity: str) -> Any:

    def run() -> Any:
        reply = client["vs"].command(
            {
                "explain": {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
                "verbosity": verbosity,
            }
        )
        return [reply["stages"], reply["queryShapeHash"]]

    return _cut(list(mongo_answer(run)))


EXPLAINED: list[list[Any]] = [
    [SEARCH],
    # The stand-in finds the same three documents whatever it is asked.
    [_search(filter={"a": {"$gte": 0}, "$or": [{"a": {"$lt": 2}}, {"a": {"$eq": 2}}]})],
    [_search(limit=3.7)],
    [LIST],
    [{"$listSearchIndexes": {"name": "x"}}, {"$match": {"name": "x"}}],
    [SEARCH, {"$limit": 1}],
    [SEARCH, {"$skip": 1}, {"$limit": 1}],
    [SEARCH, {"$limit": 7}],
    [SEARCH, {"$project": {"a": 1}}, {"$limit": 2}],
    [SEARCH, {"$match": {"a": {"$gt": 0}}}, {"$limit": 2}],
    [SEARCH, {"$match": {"a": {"$gt": 0}}}, {"$limit": 2}, {"$sort": {"a": 1}}],
    [SEARCH, {"$sort": {"a": 1}}, {"$limit": 1}],
    [SEARCH, {"$sort": {"s": VECTOR}}],
    [SEARCH, {"$sort": {"s": VECTOR}}, {"$limit": 2}],
    [SEARCH, {"$sort": {"s": VECTOR, "_id": 1}}],
    [SEARCH, {"$sort": {"s": SCORE}}],
    [SEARCH, {"$match": {"a": 1}}, {"$sort": {"s": VECTOR}}],
    [SEARCH, {"$sort": {"a": 1}}, {"$sort": {"s": VECTOR}}],
    [SEARCH, {"$project": {"b": "$a"}}, {"$match": {"b": 1}}],
    [SEARCH, {"$addFields": {"s": VECTOR}}, {"$sort": {"s": -1}}],
    [SEARCH, {"$group": {"_id": None, "s": {"$sum": VECTOR}}}],
    [SEARCH, {"$group": {"_id": None, "r": {"$push": "$$ROOT"}}}],
    [SEARCH, {"$unwind": "$v"}, {"$sort": {"v": 1}}],
    [SEARCH, {"$setWindowFields": {"sortBy": {"a": 1}, "output": {"r": {"$rank": {}}}}}],
    [SEARCH, {"$score": {"score": VECTOR}}],
    [SEARCH, {"$lookup": {"from": "c", "localField": "a", "foreignField": "a", "as": "j"}}],
    [SEARCH, {"$facet": {"x": [{"$limit": 1}], "y": [{"$sort": {"a": 1}}, {"$limit": 1}]}}],
    [SEARCH, {"$unionWith": {"coll": "c", "pipeline": [SEARCH, {"$limit": 1}]}}],
    [SEARCH, {"$unionWith": {"coll": "c", "pipeline": [SEARCH, {"$sort": {"s": VECTOR}}]}}],
    [SEARCH, _window({"s": VECTOR})],
    [SEARCH, {"$sort": {"s": VECTOR}}, _window({"s": VECTOR}), {"$sort": {"a": 1}}],
    [SEARCH, {"$limit": 2}, _window({"a": 1, "s": VECTOR})],
    [SEARCH, _window({"s": VECTOR}, partitionBy="$a")],
    [SEARCH, {"$fill": {"sortBy": {"s": VECTOR}, "output": {"a": {"method": "locf"}}}}],
    *([fusion] for fusion in FUSIONS),
]


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("pipeline", EXPLAINED, ids=repr)
def test_explain(searched: Any, beside_mongot: Any, pipeline: Any, verbosity: str) -> None:
    same(*(_explained(client, pipeline, verbosity) for client in (searched, beside_mongot)))


SORTED: list[Any] = [{"$sort": {"a": 1}}]


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize(
    "pipelines",
    [{"v": SORTED}, {"v": SORTED, "w": SORTED}, {"v": [SEARCH], "w": SORTED}],
    ids=repr,
)
def test_explain_of_a_fusion_of_sorts(
    searched: Any, beside_mongot: Any, pipelines: Any, verbosity: str
) -> None:
    """The rank window reads a sort's keys and no other metadata, so mongod
    sorts the documents alone (`type: "simple"`)."""
    for tail in ([], [{"$limit": 2}], [{"$project": {"a": 1}}]):
        pipeline = [{"$rankFusion": {"input": {"pipelines": pipelines}}}, *tail]
        same(*(_explained(client, pipeline, verbosity) for client in (searched, beside_mongot)))


def test_explain_of_a_missing_collection(searched: Any, beside_mongot: Any) -> None:
    def answer(client: Any) -> Any:
        command = {"aggregate": "none", "pipeline": [SEARCH], "cursor": {}}
        return mongo_answer(lambda: client["vs"].command({"explain": command}))

    same(answer(searched), answer(beside_mongot))


CREATE = {"createSearchIndexes": "c", "indexes": [INDEX]}
UPDATE = {"updateSearchIndex": "c", "name": "x", "definition": VECTORS}
DROP = {"dropSearchIndex": "c", "name": "x"}
COMMANDS: list[dict[str, Any]] = [
    {"createSearchIndexes": "c"},
    *({**CREATE, "indexes": v} for v in (None, 1, {}, "x", [1], [{}], [{"name": "x"}])),
    *(
        {**CREATE, "indexes": [{**INDEX, **change}]}
        for change in ({"name": 1}, {"type": 1}, {"definition": 1}, {"nope": 1})
    ),
    *({**CREATE, "createSearchIndexes": coll} for coll in (1, "none", "")),
    *(
        {**command, **more}
        for command in (CREATE, UPDATE, DROP, {"listSearchIndexes": "c"})
        for more in (
            {"nope": 1},
            {"writeConcern": {"w": 1}},
            {"readConcern": {"level": "majority"}},
        )
    ),
    {"updateSearchIndex": "c"},
    {"updateSearchIndex": "c", "name": "x"},
    {"updateSearchIndex": "c", "definition": VECTORS},
    {**UPDATE, "id": "i"},
    {**UPDATE, "name": 1},
    {**UPDATE, "definition": 1},
    {**UPDATE, "updateSearchIndex": "none"},
    {**DROP, "id": "i"},
    {**DROP, "name": 1},
    {**DROP, "dropSearchIndex": "none"},
    {"listSearchIndexes": "c", "name": "x", "id": "i"},
    {"listSearchIndexes": "c", "name": 1},
    {"listSearchIndexes": "c", "cursor": {}},
    {"listSearchIndexes": 1},
]


@pytest.mark.parametrize("command", COMMANDS, ids=repr)
def test_a_command_refused(searched: Any, beside_mongot: Any, command: Any) -> None:
    ours, theirs = (
        mongo_answer(lambda c=client: c["vs"].command(command))
        for client in (searched, beside_mongot)
    )
    assert theirs[0] == "err"
    same(ours, theirs)


VIEWS: list[list[Any]] = [
    [{"$project": {"a": 1}}],
    [{"$match": {"a": 1}}],
    [{"$sort": {"a": 1}}],
    [{"$addFields": {"_id": 1}}],
    [{"$addFields": {"b": "$$NOW"}}],
    [{"$addFields": {"b": {"$rand": {}}}}],
    [{"$unset": "b"}],
    [{"$limit": 1}],
    [{"$match": {"$expr": {"$gt": ["$a", 0]}, "a": 1}}],
]


@pytest.mark.parametrize("definition", VIEWS, ids=repr)
def test_a_view_no_search_reads(searched: Any, beside_mongot: Any, definition: Any) -> None:
    def answers(client: Any) -> Any:
        db = client["vs"]
        db.drop_collection("w")
        db.command("create", "w", viewOn="c", pipeline=definition)
        commands = ({**CREATE, "createSearchIndexes": "w"}, _on("w", [SEARCH]))
        return [mongo_answer(lambda c=c: db.command(c)) for c in commands]

    ours, theirs = answers(searched), answers(beside_mongot)
    assert [a[0] for a in theirs] == ["err", "err"]
    same(ours, theirs)


def _on(coll: str, pipeline: list[Any]) -> dict[str, Any]:
    return {"aggregate": coll, "pipeline": pipeline, "cursor": {}}


def test_a_view_a_search_defines(searched: Any, beside_mongot: Any) -> None:
    def answers(client: Any) -> Any:
        db = client["vs"]
        db.drop_collection("w")
        db.command("create", "w", viewOn="c", pipeline=[SEARCH])
        read = _on("w", [{"$project": {"s": VECTOR}}, {"$limit": 2}])
        stages = db.command({"explain": read, "verbosity": "executionStats"})["stages"]
        return [db.command(read)["cursor"]["firstBatch"], _cut(stages)]

    same(answers(searched), answers(beside_mongot))


@pytest.mark.parametrize("kill", [False, True], ids=["stopped", "killed"])
def test_mongod_writes_a_store_with_a_search_index(tmp_path: Path, kill: bool) -> None:
    """mongod keeps nothing of a search index in its store, and drops the
    tables it does not know. The definition is there when the store comes
    back, and its graph holds what mongod wrote."""
    nearest = _search(queryVector=[1.0, 5.0], limit=2)

    def setup(client: Any) -> None:
        client["vs"]["c"].insert_many([{"_id": i, "v": [1.0, float(i)], "a": i} for i in range(50)])
        client["vs"].command("createSearchIndexes", "c", indexes=[INDEX])
        assert _ids(client["vs"], nearest) == [5, 6]

    with _mongod_on_secantus_store(tmp_path, setup, kill=kill) as mongod:
        coll = mongod["vs"]["c"]
        assert [i["name"] for i in coll.list_indexes()] == ["_id_"]
        coll.delete_one({"_id": 5})
        coll.update_one({"_id": 1}, {"$set": {"v": [2.0, 10.0]}})
        coll.insert_one({"_id": 50, "v": [0.0, 1.0], "a": 0})
        mongod.admin.command("fsync")
        _assert_no_findings({"c": _validation_findings(mongod, "vs", "c")})

    with rust_mongo_server(tmp_path / "store") as rust:
        db = rust["vs"]
        deadline = time.monotonic() + 30
        while not (index := next(db["c"].list_search_indexes()))["queryable"]:
            assert time.monotonic() < deadline, index
            time.sleep(0.1)
        assert index["name"] == "x"
        assert _ids(db, nearest) == [1, 6]
        assert _ids(db, _search(queryVector=[0.0, 1.0], limit=1)) == [50]
        assert db.command("validate", "c")["valid"]


def _ids(db: Any, search: dict[str, Any]) -> list[int]:
    return [d["_id"] for d in db["c"].aggregate([search])]
