"""Print what a running secantusd-mdb accepts: stages, update operators, window
functions, accumulators, query operators and index kinds, each with the error it
gives when refused. docs/mongodb-reference.md is written from this output.

Usage: python tools/probes/mongodb_surface.py <path to secantusd-mdb>
(run from the repository root; the store goes in .scratch/).
"""

# ruff: noqa: B023, E501  (each lambda is called before the loop moves on)

import datetime
import json
import subprocess
import sys
import tempfile

from pymongo import MongoClient

store = tempfile.mkdtemp(prefix="surface-", dir=".scratch")
p = subprocess.Popen(
    [sys.argv[1], "--port", "0", "--storage-path", store],
    stdout=subprocess.PIPE,
    stderr=subprocess.DEVNULL,
    text=True,
    creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
)
port = int(p.stdout.readline().strip().rsplit(":", 1)[1])
c = MongoClient("127.0.0.1", port, directConnection=True)
db = c.t
db.a.insert_many(
    [
        {
            "_id": i,
            "x": i,
            "g": i % 2,
            "arr": [1, 2, 3],
            "t": datetime.datetime(2026, 1, 1 + i),
            "loc": [i, i],
        }
        for i in range(6)
    ]
)


def err(f):
    sys.stdout.flush()
    try:
        f()
        return "OK"
    except Exception as e:
        return f"{getattr(e, 'code', None)} {str(e).split(', full error')[0][:110]}"


out = {}
stages = [
    "$addFields",
    "$bucket",
    "$bucketAuto",
    "$collStats",
    "$count",
    "$currentOp",
    "$densify",
    "$documents",
    "$facet",
    "$fill",
    "$geoNear",
    "$graphLookup",
    "$group",
    "$indexStats",
    "$limit",
    "$listLocalSessions",
    "$listSampledQueries",
    "$listSearchIndexes",
    "$listSessions",
    "$lookup",
    "$match",
    "$merge",
    "$out",
    "$planCacheStats",
    "$querySettings",
    "$queryStats",
    "$redact",
    "$replaceRoot",
    "$replaceWith",
    "$sample",
    "$search",
    "$searchMeta",
    "$set",
    "$setWindowFields",
    "$shardedDataDistribution",
    "$skip",
    "$sort",
    "$sortByCount",
    "$unionWith",
    "$unset",
    "$unwind",
    "$vectorSearch",
    "$listCatalog",
    "$rankFusion",
    "$scoreFusion",
    "$score",
    "$listClusterCatalog",
    "$listMqlEntities",
    "$setMetadata",
]
print("== stages")
for s in stages:
    print(s, "|", err(lambda: list(db.a.aggregate([{s: {}}]))))
print("== update")
ups = {
    "$currentDate": {"d": True},
    "$inc": {"x": 1},
    "$min": {"x": 0},
    "$max": {"x": 9},
    "$mul": {"x": 2},
    "$rename": {"g": "h"},
    "$set": {"q": 1},
    "$setOnInsert": {"q": 1},
    "$unset": {"q": ""},
    "$addToSet": {"arr": {"$each": [9]}},
    "$pop": {"arr": 1},
    "$pull": {"arr": 2},
    "$push": {"arr": {"$each": [5], "$position": 0, "$slice": 5, "$sort": 1}},
    "$pullAll": {"arr": [1]},
    "$bit": {"x": {"and": 1}},
    "$bogus": {"x": 1},
}
for k, v in ups.items():
    print(k, "|", err(lambda: db.a.update_one({"_id": 0}, {k: v}, upsert=(k == "$setOnInsert"))))
print("positional $ |", err(lambda: db.a.update_one({"_id": 1, "arr": 2}, {"$set": {"arr.$": 7}})))
print("$[] |", err(lambda: db.a.update_one({"_id": 1}, {"$inc": {"arr.$[]": 1}})))
print(
    "$[id] |",
    err(
        lambda: db.a.update_one(
            {"_id": 1}, {"$set": {"arr.$[e]": 0}}, array_filters=[{"e": {"$gt": 3}}]
        )
    ),
)
print(
    "pipeline update |",
    err(lambda: db.a.update_one({"_id": 1}, [{"$set": {"y": {"$add": ["$x", 1]}}}])),
)
print("== window")
for w, spec in {
    "$rank": {},
    "$denseRank": {},
    "$documentNumber": {},
    "$shift": {"output": "$x", "by": 1},
    "$derivative": {"input": "$x"},
    "$integral": {"input": "$x"},
    "$expMovingAvg": {"input": "$x", "N": 2},
    "$linearFill": "$x",
    "$locf": "$x",
    "$covariancePop": ["$x", "$g"],
    "$covarianceSamp": ["$x", "$g"],
    "$minMaxScaler": {"input": "$x"},
    "$sum": "$x",
    "$avg": "$x",
    "$push": "$x",
    "$bogusW": {},
}.items():
    o = {"o": {w: spec}}
    if w in (
        "$derivative",
        "$integral",
        "$sum",
        "$avg",
        "$push",
        "$covariancePop",
        "$covarianceSamp",
        "$minMaxScaler",
    ):
        o["o"]["window"] = {"documents": [-1, 0]}
    print(
        w,
        "|",
        err(
            lambda: list(db.a.aggregate([{"$setWindowFields": {"sortBy": {"x": 1}, "output": o}}]))
        ),
    )
print("== group acc")
for a in [
    "$sum",
    "$count",
    "$avg",
    "$min",
    "$max",
    "$first",
    "$last",
    "$push",
    "$addToSet",
    "$mergeObjects",
    "$stdDevPop",
    "$stdDevSamp",
    "$firstN",
    "$lastN",
    "$maxN",
    "$minN",
    "$top",
    "$bottom",
    "$topN",
    "$bottomN",
    "$median",
    "$percentile",
    "$concatArrays",
    "$setUnion",
    "$accumulator",
    "$bogusA",
]:
    print(a, "|", err(lambda: list(db.a.aggregate([{"$group": {"_id": None, "o": {a: {}}}}]))))
print("== query ops")
for q in [
    {"x": {"$bogusQ": 1}},
    {"$where": "1"},
    {"$text": {"$search": "a"}},
    {"$jsonSchema": {"required": ["x"]}},
    {"$expr": {"$gt": ["$x", 1]}},
    {"x": {"$regex": "^1"}},
    {"arr": {"$elemMatch": {"$gt": 1}}},
    {"x": {"$bitsAllSet": 1}},
    {"$sampleRate": 0.5},
]:
    print(json.dumps(q), "|", err(lambda: list(db.a.find(q))))
print("== indexes")
for name, (keys, kw) in {
    "single": ([("x", 1)], {}),
    "compound": ([("x", 1), ("g", -1)], {}),
    "unique": ([("u", 1)], {"unique": True}),
    "sparse": ([("sp", 1)], {"sparse": True}),
    "partial": ([("p", 1)], {"partialFilterExpression": {"x": {"$gt": 1}}}),
    "ttl": ([("t", 1)], {"expireAfterSeconds": 3600}),
    "hashed": ([("x", "hashed")], {}),
    "2d": ([("loc", "2d")], {}),
    "2dsphere": ([("loc2", "2dsphere")], {}),
    "wildcard": ([("$**", 1)], {}),
    "text": ([("s", "text")], {}),
    "hidden": ([("hd", 1)], {"hidden": True}),
    "collation": ([("c", 1)], {"collation": {"locale": "en", "strength": 2}}),
    "multikey": ([("arr", 1)], {}),
}.items():
    print(name, "|", err(lambda: db.a.create_index(keys, **kw)))
print("== misc")

print(
    "retryable/txn |",
    err(
        lambda: c.start_session().with_transaction(
            lambda s: db.a.insert_one({"_id": 50}, session=s)
        )
    ),
)
print("gridfs filemd5 |", err(lambda: db.command("filemd5", 1, root="fs")))
print("serverStatus keys |", sorted(c.admin.command("serverStatus").keys()))
print("getParameter * |", sorted(k for k in c.admin.command("getParameter", "*"))[:400])
p.terminate()
