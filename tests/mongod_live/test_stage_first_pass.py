"""What mongod refuses of a pipeline's stages before its collation, `let`,
namespace and stage order, and what after (measured 8.2.11, 2027-01-01).

Each refusal is sent with a bad `let`, ahead of an unknown stage, behind a
`$match`, and on no collection: which of the two errors wins says in which
pass the contents are read."""

from __future__ import annotations

import itertools
from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_command_options import _raw

_RANKED = {"a": [{"$sort": {"x": 1}}]}
_OUT = {"db": "stage_pass", "coll": "q"}

_SPECS: dict[str, list[Any]] = {
    "$merge": [
        {},
        1,
        "",
        {"into": 1},
        {"into": "x", "zz": 1},
        {"into": {}},
        {"into": {"db": "x"}},
        {"into": {"db": "x", "coll": "y", "z": 1}},
        {"into": "x", "on": 1},
        {"into": "x", "on": []},
        {"into": "x", "on": ["a", "a"]},
        {"into": "x", "whenMatched": "zz"},
        {"into": "x", "whenNotMatched": "zz"},
        {"into": "x", "let": 1},
        {"into": "x", "let": {"A": 1}},
        {"into": "x", "whenMatched": [1]},
        {"into": "x", "whenMatched": [{"$zz": 1}]},
        {"into": "x", "whenMatched": [{"$lookup": 1}]},
    ],
    "$out": [
        {},
        1,
        "",
        {"db": "x"},
        {**_OUT, "zz": 1},
        {**_OUT, "timeseries": {}},
        {**_OUT, "timeseries": 1},
        {**_OUT, "timeseries": {"timeField": 1}},
        {**_OUT, "timeseries": {"timeField": "t", "zz": 1}},
        {**_OUT, "timeseries": {"timeField": "t", "granularity": "zz"}},
    ],
    "$graphLookup": [
        {},
        1,
        {"from": 1},
        {"from": None},
        {"from": {}},
        {"from": ""},
        {"from": "x"},
        {"from": "x", "zz": 1},
    ],
    "$lookup": [
        {},
        1,
        {"from": 1},
        {"from": None},
        {"from": ""},
        {"from": "x"},
        {"from": "x", "zz": 1},
        {"from": "x", "pipeline": 1},
        {"from": "x", "as": 1},
        {"from": "x", "as": "q", "pipeline": [1]},
        {"from": "x", "as": "q", "pipeline": [{"$zz": 1}]},
        {"from": "x", "as": "q", "pipeline": [{"$merge": {}}]},
        {"from": "x", "as": "q", "pipeline": [{"$out": "q"}]},
        {"from": "x", "as": "q", "pipeline": [{"$collStats": {"zz": 1}}]},
        {"from": "x", "as": "q", "pipeline": [{"$listClusterCatalog": {}}]},
    ],
    "$unionWith": [
        {},
        1,
        {"coll": 1},
        {"coll": None},
        {"coll": "x", "zz": 1},
        {"zz": 1, "coll": 1},
        {"pipeline": 1, "coll": 1},
        {"pipeline": [{"$zz": 1}], "zz": 1},
        {"pipeline": [{"$zz": 1}]},
        {"coll": "x", "pipeline": None},
        {"coll": "x", "pipeline": [{"$out": "q"}]},
        {"coll": "x", "pipeline": [{"$match": 1}]},
    ],
    "$facet": [
        {},
        1,
        {"a": 1},
        {"a": [1]},
        {"a": [{"$zz": 1}]},
        {"a": [{"$collStats": {}}]},
        {"a": [{"$collStats": 1}]},
        {"a": [{"$out": 1}]},
        {"a": [{"$out": "x"}]},
        {"a": [{"$graphLookup": {"from": 1}}]},
        {"a": [{"$changeStream": 1}]},
        {"a": [{"$listClusterCatalog": {}}]},
    ],
    "$changeStream": [
        1,
        {"zz": 1},
        {"fullDocument": "zz"},
        {"resumeAfter": 1},
        {"allChangesForCluster": 1},
    ],
    "$listLocalSessions": [
        1,
        {"zz": 1},
        {"allUsers": 1},
        {"users": 1},
        {"users": [{}]},
        {"allUsers": True, "users": [{"user": "a", "db": "b"}]},
    ],
    "$listSessions": [1, {"zz": 1}, {"allUsers": 1}, {"users": 1}, {}],
    "$collStats": [
        1,
        {},
        {"zz": 1},
        {"count": 1},
        {"count": {"zz": 1}},
        {"queryExecStats": {"zz": 1}},
        {"operationStats": {"zz": 1}},
        {"latencyStats": {"zz": 1}},
        {"latencyStats": {"histograms": 1}},
        {"storageStats": {"zz": 1}},
        {"storageStats": {"verbose": 1}},
        {"storageStats": {"scale": 0}},
        {"targetAllNodes": 1},
    ],
    "$indexStats": [1, {}, {"zz": 1}],
    "$planCacheStats": [1, {}, {"zz": 1}],
    "$currentOp": [1, {}, {"zz": 1}, {"allUsers": 1}],
    "$documents": [1, {"zz": 1}],
    "$queryStats": [1, {}, {"zz": 1}],
    "$listCatalog": [1, {}, {"zz": 1}],
    "$listSampledQueries": [1, {}, {"zz": 1}],
    "$querySettings": [1, {}, {"zz": 1}],
    "$listMqlEntities": [1, {}],
    "$shardedDataDistribution": [1, {}, {"zz": 1}],
    "$rankFusion": [
        1,
        {},
        {"zz": 1},
        {"input": 1},
        {"input": {"zz": 1}},
        {"input": {"pipelines": {}}},
        {"input": {"pipelines": {"a": 1}}},
        {"input": {"pipelines": {"a": [{"$zz": 1}]}}},
        {"input": {"pipelines": _RANKED}, "combination": {"zz": 1}},
        {"input": {"pipelines": _RANKED}, "scoreDetails": 1},
    ],
    "$scoreFusion": [1, {}, {"zz": 1}, {"input": {"pipelines": _RANKED}}],
    "$search": [1, {}],
    "$match": [1],
    "$group": [1],
}

_RUNS: dict[str, tuple[str, dict[str, Any], list[Any], list[Any]]] = {
    "alone": ("stage_pass", {"aggregate": "c"}, [], []),
    "second": ("stage_pass", {"aggregate": "c"}, [{"$match": {}}], []),
    "let": ("stage_pass", {"aggregate": "c", "let": {"A": 1}}, [{"$match": {}}], []),
    "unknown after": ("stage_pass", {"aggregate": "c"}, [], [{"$zzz": 1}]),
    "no collection": ("stage_pass", {"aggregate": 1}, [], []),
    "no collection, second": ("stage_pass", {"aggregate": 1}, [{"$match": {}}], []),
    "admin": ("admin", {"aggregate": 1}, [], []),
}


def _refusal(reply: Any) -> Any:
    return reply if isinstance(reply, list) else "ok"


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs):
        client.drop_database("stage_pass")
        client.stage_pass.c.insert_many([{"_id": i, "a": i % 3} for i in range(5)])
    return rust_mongo, mongod_rs


@pytest.mark.parametrize("run", _RUNS)
@pytest.mark.parametrize("stage", _SPECS)
def test_which_refusal_wins(seeded: tuple[Any, Any], stage: str, run: str) -> None:
    db, command, before, after = _RUNS[run]
    answers: list[dict[str, Any]] = []
    for client in seeded:
        with _raw(client) as send:
            answers.append(
                {
                    str(spec): _refusal(
                        send(
                            {**command, "pipeline": [*before, {stage: spec}, *after], "cursor": {}},
                            db,
                        )
                    )
                    for spec in _SPECS[stage]
                }
            )
    ours, theirs = answers
    same(
        {k: v for k, v in ours.items() if v != theirs[k]},
        {k: v for k, v in theirs.items() if v != ours[k]},
    )


# What a stage that makes its own documents, writes, or needs a service this
# server has not is refused for inside another stage's pipeline. A
# `$vectorSearch`, which this server runs itself, is in `test_vector_search.py`,
# beside a mongod that has the service too.
_HELD: dict[str, Any] = {
    "$indexStats": {},
    "$collStats": {"count": {}},
    "$planCacheStats": {},
    "$currentOp": {},
    "$listLocalSessions": {},
    "$listSessions": {},
    "$queryStats": {},
    "$querySettings": {},
    "$changeStream": {},
    "$listCatalog": {},
    "$listSampledQueries": {},
    "$listClusterCatalog": {},
    "$documents": [],
    "$geoNear": {"near": [0, 0], "distanceField": "d"},
    "$search": {},
    "$rankFusion": {"input": {"pipelines": _RANKED}},
    "$shardedDataDistribution": {},
    "$out": "x",
    "$merge": "x",
    "$facet": {"z": []},
    "$bucketAuto": {"groupBy": "$a", "buckets": 1},
}


def _lookup(*held: Any, **over: Any) -> dict[str, Any]:
    return {"$lookup": {**over, "as": "q", "pipeline": [*held]}}


_HOLDERS: dict[str, Any] = {
    "facet": lambda s: [{"$facet": {"a": [s]}}],
    "facet, second": lambda s: [{"$facet": {"a": [{"$match": {}}, s]}}],
    "lookup": lambda s: [_lookup(s, **{"from": "x"})],
    "lookup, second": lambda s: [_lookup({"$match": {}}, s, **{"from": "x"})],
    "lookup of documents": lambda s: [_lookup({"$documents": []}, s)],
    "union": lambda s: [{"$unionWith": {"coll": "x", "pipeline": [s]}}],
    "union, second": lambda s: [{"$unionWith": {"coll": "x", "pipeline": [{"$match": {}}, s]}}],
    "union of documents": lambda s: [{"$unionWith": {"pipeline": [{"$documents": []}, s]}}],
    "union in a lookup": lambda s: [
        _lookup({"$unionWith": {"coll": "x", "pipeline": [s]}}, **{"from": "x"})
    ],
    "documents": lambda s: [{"$documents": []}, s],
}

# mongod fails an assertion of its own on the first, and names the stages it
# turns a fusion into, by the input pipeline's first, in the second.
_MONGODS_OWN = {("lookup of documents", "$geoNear"), ("facet", "$rankFusion")}


@pytest.mark.parametrize("target", [("stage_pass", "c"), ("stage_pass", 1), ("admin", 1)], ids=str)
@pytest.mark.parametrize("holder", _HOLDERS)
def test_a_stage_inside_another(seeded: tuple[Any, Any], holder: str, target: Any) -> None:
    db, collection = target
    answers: list[dict[str, Any]] = []
    for client in seeded:
        client.stage_pass.x.drop()
        client.stage_pass.x.insert_one({"a": 1})
        with _raw(client) as send:
            answers.append(
                {
                    name: _refusal(
                        send(
                            {
                                "aggregate": collection,
                                "pipeline": _HOLDERS[holder]({name: spec}),
                                "cursor": {},
                            },
                            db,
                        )
                    )
                    for name, spec in _HELD.items()
                    if (holder, name) not in _MONGODS_OWN
                }
            )
    same(*answers)


@pytest.mark.parametrize("holder", ["facet", "lookup", "union"])
def test_nothing_behind_a_refused_stage_is_parsed(seeded: tuple[Any, Any], holder: str) -> None:
    """A stage refuses what its pipeline holds as it is parsed itself: the
    faults of the stages behind a `$lookup` of a `$out` used to win."""
    behind: list[dict[str, Any]] = [
        {"$project": {}},
        {"$limit": -1},
        {"$indexStats": {"zz": 1}},
        {"$indexStats": {}},
    ]
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        with _raw(client) as send:
            for place in (holder, f"{holder}, second"):
                for name, spec in _HELD.items():
                    if (holder, name) in _MONGODS_OWN:
                        continue
                    for bad in behind:
                        pipeline = [*_HOLDERS[place]({name: spec}), bad]
                        sent = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
                        answer[f"{place} {name} {bad}"] = _refusal(send(sent, "stage_pass"))
    ours, theirs = answers
    same(
        {k: v for k, v in ours.items() if v != theirs[k]},
        {k: v for k, v in theirs.items() if v != ours[k]},
    )


_MISUSED: dict[str, Any] = {"$indexStats": {"zz": 1}}
_EMPTY: dict[str, Any] = {"$project": {}}
_FAULTS: dict[str, list[dict[str, Any]]] = {
    "contents, then a stage": [_EMPTY, _MISUSED],
    "a stage, then contents": [_MISUSED, _EMPTY],
    "a limit, then a stage": [{"$limit": -1}, _MISUSED],
    "a stage, then a limit": [_MISUSED, {"$limit": -1}],
    "a place, then contents": [{"$match": {}}, {"$indexStats": {}}, _EMPTY],
    "contents, then what a join holds": [_EMPTY, _lookup({"$out": "x"}, **{"from": "x"})],
    "what a join holds, then contents": [_lookup({"$out": "x"}, **{"from": "x"}), _EMPTY],
    "in a join": [_lookup(_MISUSED, _EMPTY, **{"from": "x"})],
    "in a join, turned": [_lookup(_EMPTY, _MISUSED, **{"from": "x"})],
    "a join's own": [_lookup(_MISUSED, **{"from": "x", "let": {"v": {"$zz": 1}}})],
    "in a facet": [{"$facet": {"a": [_MISUSED, _EMPTY]}}],
    "what a facet may not hold, then contents": [{"$facet": {"a": [{"$indexStats": {}}, _EMPTY]}}],
    "in two facets": [{"$facet": {"a": [{"$indexStats": {}}], "b": [_EMPTY]}}],
    "in two facets, turned": [{"$facet": {"a": [_EMPTY], "b": [_MISUSED]}}],
    "two stages in two facets": [{"$facet": {"a": [{"$indexStats": {}}], "b": [_MISUSED]}}],
    "first in a union of its own": [{"$unionWith": {"pipeline": [{"$documents": {}}]}}],
    "first in a facet's union": [
        {"$facet": {"a": [{"$unionWith": {"pipeline": [{"$documents": {}}]}}]}}
    ],
    "first in a union of none": [{"$unionWith": {"pipeline": [_MISUSED]}}],
}


@pytest.mark.parametrize("of", ["command", "view"])
def test_the_first_of_several_faults_wins(seeded: tuple[Any, Any], of: str) -> None:
    """Whatever stage it is in, however deep."""
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        client.stage_pass.v.drop()
        with _raw(client) as send:
            for name, pipeline in _FAULTS.items():
                sent: dict[str, Any] = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
                if of == "view":
                    sent = {"create": "v", "viewOn": "c", "pipeline": pipeline}
                answer[name] = _refusal(send(sent, "stage_pass"))
                assert answer[name] != "ok"
    same(*answers)


@pytest.mark.parametrize("target", ["c", 1])
def test_what_a_change_stream_may_not_run(seeded: tuple[Any, Any], target: Any) -> None:
    """Refused as such before where the stage stands is."""
    others = {"$group": {"_id": 1}, "$limit": 1, "$sample": {"size": 1}}
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        with _raw(client) as send:
            for name, spec in {**_HELD, **others}.items():
                if name == "$rankFusion":
                    continue  # mongod names the stages it turns one into
                for ahead in ([], [{"$match": {}}]):
                    for after in ([], [{"$project": {}}]):
                        pipeline = [{"$changeStream": {}}, *ahead, {name: spec}, *after]
                        sent = {"aggregate": target, "pipeline": pipeline, "cursor": {}}
                        answer[f"{name} {len(ahead)} {after}"] = _refusal(send(sent, "stage_pass"))
    ours, theirs = answers
    same(
        {k: v for k, v in ours.items() if v != theirs[k]},
        {k: v for k, v in theirs.items() if v != ours[k]},
    )


_STANDS: dict[str, dict[str, Any]] = {
    "match": {"$match": {"a": 1}},
    "text": {"$match": {"$text": {"$search": "a"}}},
    "stats": {"$indexStats": {}},
    "documents": {"$documents": []},
    "out": {"$out": "stands"},
    "stream": {"$changeStream": {}},
    "split": {"$changeStreamSplitLargeEvent": {}},
    "fault": {"$limit": "x"},
}


@pytest.mark.parametrize("holder", ["pipeline", "view", "$lookup", "$unionWith", "$facet"])
def test_which_misplaced_stage_is_refused(seeded: tuple[Any, Any], holder: str) -> None:
    """Every order of two or three stages that must be first, last or in a
    change stream: the first that stands wrong is refused, once all have
    parsed and a change stream's have been looked at."""
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        with _raw(client) as send:
            for names in itertools.chain(*(itertools.product(_STANDS, repeat=n) for n in (2, 3))):
                stages = [_STANDS[name] for name in names]
                held = {
                    "$lookup": {"from": "c", "pipeline": stages, "as": "y"},
                    "$unionWith": {"coll": "c", "pipeline": stages},
                    "$facet": {"f": stages},
                }
                if holder in held:
                    stages = [{holder: held[holder]}]
                sent: dict[str, Any] = {"aggregate": "c", "pipeline": stages, "cursor": {}}
                if holder == "view":
                    client.stage_pass.v.drop()
                    sent = {"create": "v", "viewOn": "c", "pipeline": stages}
                answer[" ".join(names)] = _refusal(send(sent, "stage_pass"))
    ours, theirs = answers
    assert len(ours) == 8**2 + 8**3
    same(
        {k: v for k, v in ours.items() if v != theirs[k]},
        {k: v for k, v in theirs.items() if v != ours[k]},
    )


_BY_A: dict[str, Any] = {"sortBy": {"a": 1}}
_RUN_AS_MANY: list[dict[str, Any]] = [
    {"$match": {}},
    {"$count": "n"},
    {"$sortByCount": "$a"},
    {"$bucket": {"groupBy": "$a", "boundaries": [1, 2]}},
    {"$bucketAuto": {"groupBy": "$a", "buckets": 2}},
    {"$densify": {"field": "a", "range": {"step": 1, "bounds": "full"}}},
    {"$setWindowFields": {"output": {"x": {"$sum": 1}}}},
    {"$setWindowFields": {**_BY_A, "output": {"x": {"$sum": 1}}}},
    {"$setWindowFields": {"partitionBy": "$b", "output": {"x": {"$sum": 1}}}},
    {"$setWindowFields": {**_BY_A, "partitionBy": {"x": "$b"}, "output": {"x": {"$sum": 1}}}},
    {"$fill": {"output": {"b": {"value": 1}}}},
    {"$fill": {**_BY_A, "output": {"b": {"method": "linear"}}}},
    {"$fill": {**_BY_A, "partitionBy": "$a", "output": {"b": {"method": "locf"}}}},
    {"$fill": {**_BY_A, "partitionByFields": ["a"], "output": {"b": {"method": "locf"}}}},
    {"$fill": {**_BY_A, "partitionBy": {"x": "$a"}, "output": {"b": {"method": "locf"}}}},
    {"$fill": {**_BY_A, "output": {"b": {"method": "locf"}, "c": {"value": 1}}}},
    {"$documents": []},
    {"$changeStream": {}},
    {"$changeStream": {"showExpandedEvents": True}},
    {"$changeStream": {"fullDocument": "updateLookup"}},
    {"$changeStream": {"fullDocument": "default", "fullDocumentBeforeChange": "required"}},
]


def test_where_a_view_says_a_writer_stands(seeded: tuple[Any, Any]) -> None:
    """The location counts the stages mongod runs the ones ahead as."""
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        with _raw(client) as send:
            for stage in _RUN_AS_MANY:
                pipeline = [{"$match": {}}, stage, {"$out": "q"}]
                sent = {"create": "writes", "viewOn": "c", "pipeline": pipeline}
                answer[str(stage)] = _refusal(send(sent, "stage_pass"))
    same(*answers)


_VIEWS: dict[str, Any] = {
    "alone": lambda s: [s],
    "second": lambda s: [{"$match": {}}, s],
    "facet": lambda s: [{"$facet": {"a": [s]}}],
    "lookup": lambda s: [_lookup(s, **{"from": "x"})],
    "malformed": lambda s: [{next(iter(s)): 7}],
}


@pytest.mark.parametrize("how", ["create", "collMod"])
@pytest.mark.parametrize("shape", _VIEWS)
def test_a_views_definition(seeded: tuple[Any, Any], shape: str, how: str) -> None:
    """A view's pipeline is parsed when the view is made; most of these
    definitions were kept, and failed when the view was read."""
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        with _raw(client) as send:
            for name, spec in _HELD.items():
                client.stage_pass.v.drop()
                if how == "collMod":
                    client.stage_pass.command("create", "v", viewOn="c", pipeline=[])
                pipeline = _VIEWS[shape]({name: spec})
                sent = {how: "v", "viewOn": "c", "pipeline": pipeline}
                answer[name] = _refusal(send(sent, "stage_pass"))
    same(*answers)


_MALFORMED: list[dict[str, Any]] = [
    {"$match": {"$zz": 1}},
    {"$match": {"$expr": "$$u"}},
    {"$project": {}},
    {"$project": {"a": {"$zz": 1}}},
    {"$addFields": {"a": "$$u"}},
    {"$addFields": {"a": {"$divide": [1, 0]}}},
    {"$group": {"_id": 1, "a": {"$zz": 1}}},
    {"$sort": {}},
    {"$limit": 0},
    {"$unwind": "a"},
    {"$lookup": {"from": "x", "as": "q", "pipeline": [{"$limit": 0}]}},
    {"$graphLookup": {"from": "x"}},
    {"$unionWith": {"coll": "x", "pipeline": [{"$project": {}}]}},
    {"$facet": {"a": [{"$limit": 0}]}},
    {"$sample": {"size": -1}},
    {"$bucket": {}},
    {"$sortByCount": ""},
    {"$replaceRoot": {}},
    {"$densify": {}},
    {"$fill": {}},
    {"$setWindowFields": {}},
    {"$score": {"score": 1}},
    {"$changeStreamSplitLargeEvent": {}},
    {"$match": {"$text": {"$search": "a"}}},
]


def test_a_view_of_a_malformed_stage(seeded: tuple[Any, Any]) -> None:
    answers: list[dict[str, Any]] = [{}, {}]
    for client, answer in zip(seeded, answers, strict=True):
        with _raw(client) as send:
            for stage in _MALFORMED:
                client.stage_pass.v.drop()
                sent = {"create": "v", "viewOn": "c", "pipeline": [stage]}
                answer[str(stage)] = _refusal(send(sent, "stage_pass"))
    same(*answers)


@pytest.mark.parametrize("source", ["x", "v", "vv", "filtered", "series", "missing"])
@pytest.mark.parametrize("stage", ["$planCacheStats", "$indexStats", "$collStats", "$listCatalog"])
def test_a_source_read_through_a_view(
    rust_mongo: Any, mongod_rs: Any, stage: str, source: str
) -> None:
    """The catalog and the caches of the collection beneath a view."""
    shown = {"$project": {"_id": 0, "name": 1, "count": 1, "ns": 1, "isActive": 1, "type": 1}}
    sub = [{stage: {"count": {}} if stage == "$collStats" else {}}, shown]
    answers = []
    for client in (rust_mongo, mongod_rs):
        db = client.stage_views
        client.drop_database("stage_views")
        db.c.insert_one({"_id": 0})
        db.x.insert_many([{"a": i, "b": i} for i in range(50)])
        db.x.create_index("a")
        db.x.create_index("b")
        for _ in range(3):
            assert len(list(db.x.find({"a": 3, "b": 3}))) == 1
        db.command("create", "v", viewOn="x", pipeline=[])
        db.command("create", "vv", viewOn="v", pipeline=[])
        db.command("create", "filtered", viewOn="x", pipeline=[{"$match": {}}])
        db.command("create", "series", timeseries={"timeField": "t"})
        found = []
        with _raw(client) as send:
            for collection, pipeline in (
                (source, sub),
                ("c", [_lookup(*sub, **{"from": source}), {"$unwind": "$q"}]),
                ("c", [{"$unionWith": {"coll": source, "pipeline": sub}}]),
            ):
                sent = {"aggregate": collection, "pipeline": pipeline, "cursor": {}}
                reply = send(sent, "stage_views")
                if isinstance(reply, list):
                    found.append(reply)
                else:
                    # The indexes come in the order of a hash table.
                    found.append(sorted(reply["cursor"]["firstBatch"], key=str))
        answers.append(found)
    same(*answers)


@pytest.mark.parametrize("explain", [False, True])
def test_a_union_of_a_collection_with_no_name(seeded: tuple[Any, Any], explain: bool) -> None:
    """It gave the outer documents alone: a wrong answer rather than a
    refusal. mongod refuses it when its turn to be read comes, and an
    `explain` unless a `$lookup` holds it."""
    named: dict[str, Any] = {"$unionWith": ""}
    held: dict[str, Any] = {"$unionWith": {"coll": "", "pipeline": [{"$match": {}}]}}
    pipelines: list[list[dict[str, Any]]] = [
        [named],
        [held],
        [{"$limit": 1}, named],
        [named, {"$limit": 1}],
        [{"$match": {"$expr": False}}, named],
        [{"$facet": {"a": [named]}}],
        [_lookup(named, **{"from": "x"})],
        [_lookup(held, **{"from": "missing"})],
        [{"$match": {"a": 99}}, _lookup(named, **{"from": "x"})],
        [{"$unionWith": {"coll": "x", "pipeline": [named]}}],
        [{"$unionWith": {"coll": "missing", "pipeline": [named]}}],
        [named, {"$out": "elsewhere"}],
    ]
    answers: list[list[Any]] = []
    for client in seeded:
        client.stage_pass.x.drop()
        client.stage_pass.x.insert_one({"a": 1})
        client.stage_pass.c.drop()
        client.stage_pass.c.insert_one({"a": 1})
        found = []
        with _raw(client) as send:
            for pipeline in pipelines:
                sent: dict[str, Any] = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
                if explain:
                    sent = {"explain": sent, "verbosity": "queryPlanner"}
                reply = send(sent, "stage_pass")
                found.append(reply if isinstance(reply, list) else "ran")
        answers.append(found)
    same(*answers)


_TARGETS: list[Any] = ["a$b", "$x", "", ".x", "system.x", "x" * 300]


@pytest.mark.parametrize("stage", ["$out", "$merge"])
def test_a_written_targets_name(seeded: tuple[Any, Any], stage: str) -> None:
    """A name that begins with a dot, or none, is refused in the first pass;
    `system.` and the internal databases as the stage is parsed, after the
    ones ahead of it, in an `explain` too; and one no collection can have
    when `$out` comes to write."""
    bad_match = {"$match": {"$zz": 1}}
    answers: list[dict[str, Any]] = []
    for client in seeded:
        found = {}
        client.stage_pass.c.drop()
        client.stage_pass.c.insert_one({"a": 1})
        with _raw(client) as send:
            for name in _TARGETS:
                for db in (None, "stage_pass", "admin"):
                    into: Any = name if db is None else {"db": db, "coll": name}
                    spec: Any = into if stage == "$out" else {"into": into}
                    written = {stage: spec}
                    if stage == "$merge" and name in ("a$b", "$x", "x" * 300) and db != "admin":
                        continue  # not refused by this stage
                    runs: dict[str, list[dict[str, Any]]] = {
                        "alone": [written],
                        "after": [bad_match, written],
                        "before": [written, bad_match],
                        "unknown": [written, {"$zzz": 1}],
                        "failing": [{"$project": {"z": {"$divide": ["$a", 0]}}}, written],
                        "refused": [{"$project": {"_id": {"$literal": [1]}}}, written],
                        "empty": [{"$match": {"a": 9}}, written],
                        "facet": [{"$facet": {"a": [bad_match, written]}}],
                        "behind": [bad_match, {"$facet": {"a": [written]}}],
                    }
                    for run, pipeline in runs.items():
                        sent = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
                        found[f"{name} {db} {run}"] = _refusal(send(sent, "stage_pass"))
                    sent = {"aggregate": "c", "pipeline": [written], "cursor": {}}
                    explained = {"explain": sent, "verbosity": "queryPlanner"}
                    found[f"{name} {db} explain"] = _refusal(send(explained, "stage_pass"))
        answers.append(found)
    same(*answers)
