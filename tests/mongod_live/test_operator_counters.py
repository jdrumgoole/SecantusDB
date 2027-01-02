"""`serverStatus`'s `metrics.aggStageCounters`, `metrics.operatorCounters` and
`indexBuilds`, read before and after the same operations on this server and on
mongod 8.2: which numbers move, and how far.
"""

from __future__ import annotations

import datetime
import re
from typing import Any

import pymongo
import pytest

from tests.mongod_live.test_server_status_sections import _moved

DB = "operator_counters"
SET = {"$set": {"z": 1}}
PIPE = [{"$set": {"z": {"$abs": 1}}}]
VIEW = [{"$match": {"x": {"$gt": 1}}}]


def _read(client: Any) -> dict:
    metrics = client.admin.command("serverStatus")["metrics"]
    return {k: metrics[k] for k in ("aggStageCounters", "operatorCounters")}


def _gt(n: int) -> dict:
    return {"x": {"$gt": n}}


def _agg(*stages: dict, coll: str = "a") -> dict:
    return {"aggregate": coll, "pipeline": list(stages), "cursor": {}}


def _expr(expression: Any) -> dict:
    return _agg({"$project": {"z": expression}})


def _update(*statements: dict) -> dict:
    return {"update": "a", "updates": list(statements)}


def _fam(query: dict, **options: Any) -> dict:
    return {"findAndModify": "a", "query": query, "update": SET, **options}


def _window(output: dict, **options: Any) -> dict:
    return _agg({"$setWindowFields": {"sortBy": {"x": 1}, "output": {"q": output}, **options}})


_UNION = {
    "$unionWith": {
        "coll": "a",
        "pipeline": [{"$match": _gt(1)}, {"$group": {"_id": {"$abs": 1}}}],
    }
}


def _finds(*filters: dict) -> list[dict]:
    return [{"find": "a", "filter": f} for f in filters]


NOW = datetime.datetime(2026, 1, 1)
WITHIN = {"$geoWithin": {"$centerSphere": [[0, 0], 1]}}

COMMANDS = {
    "queries": [
        *_finds(
            {},
            {"_id": 1},
            {"_id": {"$in": [1]}},
            {"x": 1},
            {"x": None},
            {"x": {"a": 1}},
            {"x": {}},
            {"x": {"$gt": 1, "$lt": 5}},
            {"x": _gt(1)["x"], "y": {"$gt": 0}},
            {"$and": [_gt(1)]},
            {"$or": [{"x": 1}, {"x": {"$in": [2]}}]},
            {"$nor": [{"x": 1}]},
            {"x": {"$not": {"$gt": 1}}},
            {"x": {"$not": re.compile("a")}},
            {"x": {"$ne": 1}},
            {"x": {"$nin": [1]}},
            {"x": {"$exists": 0}},
            {"x": {"$regex": "a", "$options": "i"}},
            {"x": re.compile("a")},
            {"y": {"$elemMatch": {"$gt": 1}}},
            {"y": {"$elemMatch": {"a": 1}}},
            {"y": {"$elemMatch": {"$or": [{"a": 1}, {"a": {"$gt": 2}}]}}},
            {"y": {"$all": [1, 2]}},
            {"y": {"$all": [{"$elemMatch": {"$gt": 1}}]}},
            {"y": {"$size": 1}},
            {"x": {"$type": "int"}},
            {"x": {"$mod": [2, 1]}},
            {"x": {"$bitsAllSet": 1}},
            {"x": {"$ref": "a", "$id": 1}},
            {"$jsonSchema": {"properties": {"x": {"minimum": 3}}}},
            {"$comment": "x"},
            {"$sampleRate": 0.5},
            {"$alwaysTrue": 1},
            {"g": WITHIN},
            {"$and": [{"$expr": {"$gt": [{"$abs": "$x"}, 1]}}, {"$or": [{"x": 1}]}]},
            {"$and": [_gt(1), {"x": {"$nope": 1}}]},
        ),
        {"find": "a", "filter": _gt(0), "batchSize": 2, "sort": {"x": 1}},
        {"find": "a", "projection": {"z": {"$add": ["$x", 1]}}},
        {"find": "nope", "filter": _gt(1)},
        {"count": "a", "query": _gt(1)},
        {"distinct": "a", "key": "x", "query": _gt(1)},
        {"create": "valid", "validator": _gt(1)},
        {"insert": "valid", "documents": [{"x": 3}]},
        {"collMod": "valid", "validator": {"x": {"$lt": 9}}},
        {"create": "invalid", "validator": {"x": {"$nope": 1}}},
    ],
    "expressions": [
        _expr({"$add": [{"$add": ["$x", 1]}, {"$multiply": [1, 2]}]}),
        _expr({"$literal": {"$abs": 1}}),
        _expr({"$const": 1}),
        _expr({"$cond": [{"$gt": ["$x", 1]}, 1, 2]}),
        _expr({"$map": {"input": "$y", "in": {"$add": ["$$this", 1]}}}),
        _expr({"$let": {"vars": {"q": {"$abs": 1}}, "in": "$$q"}}),
        _expr({"$switch": {"branches": [{"case": True, "then": 1}], "default": 2}}),
        _expr({"$max": {"$avg": "$y"}}),
        _expr({"$sortArray": {"input": "$y", "sortBy": 1}}),
        _expr({"$setField": {"field": "x", "input": "$$ROOT", "value": {"$abs": 1}}}),
        _expr({"$dateToString": {"date": NOW}}),
        _expr(["$x", {"$abs": 1}]),
        _expr({"k": {"$abs": 1}}),
        _expr({"$divide": [1, "$x"]}),
        _expr({"$nope": 1}),
    ],
    "stages": [
        _agg({"$match": {"x": 1}}, {"$match": _gt(1)}),
        _agg({"$group": {"_id": {"k": {"$abs": 1}}, "s": {"$sum": 1}, "p": {"$push": "$x"}}}),
        _agg({"$group": {"_id": 1, "n": {"$count": {}}}}),
        _agg(
            {
                "$group": {
                    "_id": 1,
                    "t": {"$topN": {"n": {"$add": [1, 1]}, "sortBy": {"x": 1}, "output": "$x"}},
                }
            }
        ),
        _agg({"$facet": {"a": [{"$match": {"x": 1}}, {"$limit": 1}], "b": [{"$count": "n"}]}}),
        _agg({"$lookup": {"from": "a", "localField": "x", "foreignField": "x", "as": "j"}}),
        _agg(
            {
                "$lookup": {
                    "from": "a",
                    "let": {"q": {"$abs": "$x"}},
                    "pipeline": [{"$match": {"$expr": {"$gte": ["$x", "$$q"]}}}, {"$limit": 1}],
                    "as": "j",
                }
            }
        ),
        _agg(
            {
                "$graphLookup": {
                    "from": "a",
                    "startWith": {"$abs": 1},
                    "connectFromField": "x",
                    "connectToField": "y",
                    "as": "j",
                    "restrictSearchWithMatch": _gt(1),
                }
            }
        ),
        _agg({"$unionWith": {"coll": "a", "pipeline": [{"$skip": 1}]}}),
        _agg({"$unionWith": "a"}),
        _agg({"$sortByCount": {"$abs": 1}}),
        _agg({"$bucket": {"groupBy": {"$abs": 1}, "boundaries": [0, 5, 50]}}),
        _agg(
            {
                "$bucket": {
                    "groupBy": "$x",
                    "boundaries": [0, 50],
                    "default": "o",
                    "output": {"n": {"$push": "$x"}},
                }
            }
        ),
        _agg({"$bucketAuto": {"groupBy": "$x", "buckets": 2}}),
        _agg({"$bucketAuto": {"groupBy": "$x", "buckets": 2, "output": {"n": {"$push": "$x"}}}}),
        _window({"$push": {"$abs": 1}}, partitionBy={"$abs": 1}),
        _window({"$rank": {}}),
        _window({"$minN": {"input": "$x", "n": {"$abs": 1}}}),
        _agg(
            {
                "$fill": {
                    "partitionBy": {"k": {"$abs": 1}},
                    "sortBy": {"x": 1},
                    "output": {
                        "q": {"method": "locf"},
                        "r": {"method": "linear"},
                        "w": {"value": {"$abs": 1}},
                    },
                }
            }
        ),
        _agg({"$densify": {"field": "x", "range": {"step": 1, "bounds": "full"}}}),
        _agg({"$replaceRoot": {"newRoot": {"q": {"$abs": 1}}}}, {"$replaceWith": {"q": "$q"}}),
        _agg({"$redact": {"$cond": [{"$eq": [1, 1]}, "$$KEEP", "$$PRUNE"]}}),
        _agg({"$unset": "x"}, {"$addFields": {"q": 1}}, {"$sort": {"q": 1}}, {"$unwind": "$y"}),
        _agg({"$sample": {"size": 1}}),
        _agg({"$indexStats": {}}),
        _agg({"$collStats": {"count": {}}}),
        _agg({"$out": "o"}),
        _agg({"$limit": 3}, {"$merge": {"into": "o", "whenMatched": PIPE}}),
        _agg({"$match": _gt(1)}, {"$nope": 1}),
        _agg({"$match": _gt(1)}, coll="nope"),
        {**_agg({"$match": _gt(0)}), "cursor": {"batchSize": 0}},
    ],
    "views": [
        {"create": "v", "viewOn": "a", "pipeline": VIEW},
        {"create": "vv", "viewOn": "v", "pipeline": [{"$match": {"x": {"$gte": 1}}}]},
        {"find": "v", "filter": {"x": {"$lt": 9}}},
        {"find": "v", "projection": {"x": 1}, "sort": {"x": 1}, "skip": 1, "limit": 2},
        {"find": "vv"},
        {"find": "vv", "filter": {"x": {"$lt": 9}}},
        _agg({"$match": {"x": {"$lt": 9}}}, coll="vv"),
        {"count": "v"},
        {"count": "v", "query": {"x": {"$lt": 9}}},
        {"distinct": "v", "key": "x", "query": {"x": {"$lt": 9}}},
        {"explain": {"find": "v", "filter": {"x": {"$lt": 9}}}},
        {"create": "ts", "timeseries": {"timeField": "t", "metaField": "m"}},
        {"insert": "ts", "documents": [{"t": NOW, "m": 1, "v": 1}]},
        {"insert": "ts", "documents": [{"t": NOW, "m": 1, "v": 2}]},
        {"insert": "ts", "documents": [{"t": NOW, "v": 1}]},
        {"find": "ts"},
        {"find": "ts", "filter": {"v": {"$gt": 0}}},
        {"find": "ts", "filter": {"m": 1}},
        _agg({"$group": {"_id": "$m", "s": {"$sum": "$v"}}}, coll="ts"),
        {"count": "ts"},
        {"distinct": "ts", "key": "v"},
    ],
    "writes": [
        _update({"q": _gt(1), "u": SET}),
        _update({"q": _gt(1), "u": SET, "multi": True}, {"q": {"x": {"$lt": 9}}, "u": SET}),
        _update({"q": {"_id": 1}, "u": SET}),
        _update({"q": {"_id": {"$eq": 1}}, "u": SET}),
        _update({"q": {"_id": 1, "x": 1}, "u": SET}),
        _update({"q": {"_id": 1}, "u": SET, "hint": "_id_"}),
        _update({"q": {"_id": 1}, "u": SET, "collation": {"locale": "fr"}}),
        _update({"q": {"_id": 1}, "u": SET}, {"q": _gt(1), "u": SET}),
        _update({"q": {"x": {"$nope": 1}}, "u": SET}, {"q": _gt(1), "u": SET}),
        _update({"q": _gt(1), "u": {"$nope": {"z": 1}}}),
        _update({"q": _gt(1), "u": {"$inc": {"y": 1}}}),
        _update({"q": _gt(1), "u": {"$pull": {"y": {"$in": [900]}}}}),
        _update({"q": {"_id": 1}, "u": {"$pull": {"y": {"$in": [900]}}}}),
        _update({"q": {}, "u": {"$pull": {"y": {"k": 1}}}}),
        _update({"q": _gt(1), "u": PIPE}),
        _update({"q": _gt(1), "u": PIPE}, {"q": _gt(1), "u": PIPE}),
        _update({"q": _gt(1), "u": SET}, {"q": _gt(1), "u": PIPE}),
        _update({"q": {"x": {"$gt": 900}}, "u": PIPE, "upsert": True}),
        _fam({"_id": 1}),
        _fam({"_id": 1, "x": 1}),
        _fam(_gt(1)),
        _fam(_gt(1), update=PIPE),
        {"findAndModify": "a", "query": _gt(950), "remove": True},
        {
            "delete": "a",
            "deletes": [{"q": {"_id": 99}, "limit": 1}]
            + [{"q": _gt(n), "limit": 1} for n in (950, 960)],
        },
    ],
    "explained unions": [
        {"explain": _agg(_UNION)},
        {"explain": _agg(_UNION), "verbosity": "queryPlanner"},
        {"explain": _agg({"$unionWith": {"coll": "a", "pipeline": [_UNION, {"$limit": 2}]}})},
        {"explain": _agg({"$unionWith": "v"})},
        {"explain": _agg({"$facet": {"q": [_UNION]}})},
        {"explain": _agg({"$lookup": {"from": "a", "pipeline": [_UNION], "as": "q"}})},
        {**_agg(_UNION), "explain": True},
    ],
    "explains": [
        {"explain": {"find": "a", "filter": _gt(1)}},
        {"explain": _agg({"$match": _gt(1)}, {"$group": {"_id": {"$abs": 1}}})},
        {**_agg({"$match": _gt(1)}), "explain": True},
        {"explain": {"count": "a", "query": _gt(1)}},
        {"explain": {"distinct": "a", "key": "x", "query": _gt(1)}},
        {"explain": _update({"q": _gt(1), "u": SET})},
        {"explain": _update({"q": _gt(1), "u": PIPE})},
        {"explain": {"delete": "a", "deletes": [{"q": _gt(1), "limit": 1}]}},
        {"explain": _fam(_gt(1))},
    ],
}


_HELD = ["$add", "$subtract", "$multiply", "$mod"]


def _held(kinds: str, level: int = 0) -> list[dict]:
    """A `$set` and a stage of the first kind, holding the same of the rest."""
    own = {"$set": {f"z{level}": {_HELD[level]: ["$x", 1]}}}
    if not kinds:
        return [own]
    inner = _held(kinds[1:], level + 1)
    stage = {
        "L": {"$lookup": {"from": "a", "pipeline": inner, "as": "q"}},
        "U": {"$unionWith": {"coll": "a", "pipeline": inner}},
        "F": {"$facet": {"q": inner}},
    }[kinds[0]]
    return [own, stage]


_NESTED = ["L", "U", "F", "LL", "LU", "UL", "UU", "FL", "FU", "LLL", "LUL", "ULL", "UUL"]
_NESTED += ["LLU", "LUU", "ULU", "UUU", "FLL", "FUL", "FLU", "FUU"]


@pytest.mark.parametrize("verbosity", [None, "queryPlanner", "executionStats"])
def test_joins_in_joins(rust_mongo: Any, mongod: Any, verbosity: str | None) -> None:
    """A pipeline a join holds is parsed more than once, for each document a
    `$lookup` joins too, and not all it mentions counts each time (8.2.11,
    2027-01-02)."""
    commands = [_agg({"$limit": 2}, *_held(kinds)) for kinds in _NESTED]
    if verbosity:
        commands = [{"explain": c, "verbosity": verbosity} for c in commands]
    ours, theirs = (_each(c, commands) for c in (rust_mongo, mongod))
    assert [(a, b) for a, b in zip(ours, theirs, strict=True) if a != b] == []


def _each(client: Any, commands: list[dict]) -> list:
    client.drop_database(DB)
    db = client[DB]
    db.a.insert_many([{"_id": i, "x": i, "y": [i]} for i in range(20)])
    out = []
    for command in commands:
        before = _read(client)
        try:
            reply = db.command(command)
        except pymongo.errors.OperationFailure as e:
            failed = f"refused {e.code}"
        else:
            failed = ""
            cursor = reply.get("cursor", {})
            if cursor.get("id"):
                db.command("getMore", cursor["id"], collection="a")
        out.append((str(command), failed, _moved(before, _read(client))))
    client.drop_database(DB)
    return out


@pytest.mark.parametrize("kind", COMMANDS)
def test_each_command_counts_what_it_mentions(rust_mongo: Any, mongod: Any, kind: str) -> None:
    ours, theirs = (_each(c, COMMANDS[kind]) for c in (rust_mongo, mongod))
    differ = [(a, b) for a, b in zip(ours, theirs, strict=True) if a != b]
    assert not differ


def test_a_bulk_write_counts_each_statement(rust_mongo: Any, mongod: Any) -> None:
    def moved(client: Any) -> dict:
        client.drop_database(DB)
        client[DB].a.insert_one({"x": 1})
        before = _read(client)
        ops = [{"update": 0, "filter": _gt(n), "updateMods": SET} for n in (1, 2)]
        ops += [{"update": 0, "filter": _gt(1), "updateMods": PIPE}]
        ops += [{"delete": 0, "filter": _gt(900)}]
        client.admin.command("bulkWrite", 1, ops=ops, nsInfo=[{"ns": f"{DB}.a"}])
        return _moved(before, _read(client))

    assert moved(rust_mongo) == moved(mongod)


def test_the_counters_have_mongods_names_and_type(rust_mongo: Any, mongod: Any) -> None:
    def names(client: Any) -> list:
        read = _read(client)
        kinds = [read["aggStageCounters"], *read["operatorCounters"].values()]
        counters = [[(k, type(v).__name__) for k, v in kind.items()] for kind in kinds]
        return [list(read["operatorCounters"]), *counters]

    assert names(rust_mongo) == names(mongod)


def test_an_index_build_goes_through_mongods_phases(rust_mongo: Any, mongod_rs: Any) -> None:
    """A build is of a collection that holds documents: one a request, whose
    duplicate keys are found after its scan and whose bad values during it."""
    timed = {"lastCommittedMillis", "lastTimeBetweenVoteAndCommitMillis"}

    def read(client: Any) -> dict:
        section = client.admin.command("serverStatus")["indexBuilds"]
        for name in timed:
            section["phases"].pop(name)
        return section

    def moved(client: Any) -> list:
        client.drop_database(DB)
        db = client[DB]
        db.a.insert_many([{"x": 1, "y": i} for i in range(5)])
        db.create_collection("empty")
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        db.ts.insert_one({"t": NOW, "m": 1})
        section = client.admin.command("serverStatus")["indexBuilds"]
        out = [
            [(k, type(v).__name__) for k, v in part.items()]
            for part in (section, section["phases"])
        ]
        for coll, keys, options in (
            ("a", ["y"], {}),
            ("a", ["y"], {}),
            ("a", ["p", "q"], {}),
            ("a", ["x"], {"unique": True}),
            ("a", ["x"], {"partialFilterExpression": {"x": {"$gt": 5}}}),
            ("empty", ["x"], {}),
            ("new", ["x"], {}),
            ("ts", ["m"], {}),
            ("a", [("x", "2dsphere")], {}),
        ):
            models = [
                pymongo.IndexModel([k] if isinstance(k, tuple) else k, **options) for k in keys
            ]
            before = read(client)
            try:
                db[coll].create_indexes(models)
                failed = None
            except pymongo.errors.OperationFailure as e:
                failed = e.code
            out.append((coll, str(keys), failed, _moved(before, read(client))))
        client.drop_database(DB)
        return out

    assert moved(rust_mongo) == moved(mongod_rs)
