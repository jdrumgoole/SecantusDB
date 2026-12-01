"""`explain` of a `find` a query setting puts in mongod's slot-based engine
(RM-418).

Under a `queryFramework: "sbe"` query setting mongod 8.2.11 runs a `find`
in SBE (`trySbeEngine`) and explains it with `explainVersion` "2": a
`winningPlan` of `{queryPlan, slotBasedPlan}` and `executionStats` made of
the SBE stages (`scan`, `filter`, `limit` / `limitskip`) that ran it. Its
`planCacheKey` hashes the settings, and `serverParameters` names the
framework control the setting chose. Under `"classic"` (`forceClassicEngine`)
a `$group` mongod would push into SBE stays classic. The whole reply is
compared, slot program text included, with each server's collection UUID
replaced by a placeholder; timings are not compared, nor the classic work
counters RM-434 is about.

Under `"sbe"` an `aggregate` and a `distinct` run their query in SBE too
(RM-542), an `aggregate` with nothing pushed after the query and the
`$addFields` that follow it taken in as `PROJECTION_DEFAULT`.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "live_sbe_find"
VOLATILE = {
    "executionTimeMillisEstimate",
    "executionTimeMillis",
    "optimizationTimeMillis",
    "serverInfo",
    "command",
    "$clusterTime",
    "operationTime",
    # The classic stages' work accounting (RM-434).
    "works",
    "advanced",
    "needTime",
    "needYield",
    "saveState",
    "restoreState",
    "isEOF",
}
# The SBE stages count their own `saveState` / `restoreState` / `isEOF`:
# compared there.
SBE_KEPT = {"saveState", "restoreState", "isEOF"}

DOCS = [{"x": i, "y": i % 2, "s": str(i)} for i in range(6)]

FINDS = [
    {"filter": {}},
    {},
    {"filter": {"x": 1}},
    {"filter": {"x": {"$gt": 1}, "y": 1}},
    {"filter": {"s": {"$lte": "3"}}},
    {"filter": {"x": {"$gt": 0}}, "skip": 1},
    {"filter": {"x": {"$gt": 0}}, "limit": 2},
    {"filter": {"x": {"$gt": 0}}, "skip": 1, "limit": 2},
    {"filter": {"x": {"$gt": 0}}, "limit": 20},
    # RM-071 (2026-11-27): an `$in` holding null folds the value to null.
    {"filter": {"x": {"$in": [None, 1]}}},
    {"filter": {"x": {"$in": [2, None]}, "y": 0}, "limit": 2},
]


def strip(x: Any, uuid: str, sbe: bool = False) -> Any:
    if isinstance(x, dict):
        sbe = sbe or "slotBasedPlan" in x or "planNodeId" in x
        return {
            k: strip(v, uuid, sbe)
            for k, v in x.items()
            if k not in VOLATILE or (sbe and k in SBE_KEPT)
        }
    if isinstance(x, list):
        return [strip(v, uuid, sbe) for v in x]
    if isinstance(x, str):
        return x.replace(uuid, "<uuid>")
    return x


def _clear(client: Any) -> None:
    for e in list(client.admin.aggregate([{"$querySettings": {}}])):
        client.admin.command({"removeQuerySettings": e["queryShapeHash"]})


def _explain(client: Any, coll: str, docs: list, cmd: dict, framework: str, verbosity: str) -> Any:
    db = client[DB]
    if docs and coll not in db.list_collection_names():
        db[coll].insert_many([dict(d) for d in docs])
    _clear(client)
    client.admin.command(
        {"setQuerySettings": dict(cmd, **{"$db": DB}), "settings": {"queryFramework": framework}}
    )
    try:
        uuid = "<none>"
        for c in db.list_collections():
            if c["name"] == coll:
                raw = c["info"]["uuid"]
                uuid = str(raw.as_uuid() if hasattr(raw, "as_uuid") else raw)
        return strip(db.command("explain", cmd, verbosity=verbosity), uuid)
    finally:
        _clear(client)


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("find", FINDS, ids=[str(f) for f in FINDS])
def test_sbe_find_explain_matches_mongod(
    rust_mongo: Any, mongod_rs_no_yield: Any, find: dict, verbosity: str
) -> None:
    cmd = dict({"find": "c"}, **find)
    same(
        _explain(rust_mongo, "c", DOCS, cmd, "sbe", verbosity),
        _explain(mongod_rs_no_yield, "c", DOCS, cmd, "sbe", verbosity),
    )


ARRAY_DOCS = [{"_id": 1, "a": [1, 2]}, {"_id": 2, "a": 3}, {"_id": 3, "a": [2, 5]}]
PAIR_DOCS = [{"_id": n, "a": n, "b": n} for n in range(1, 4)]
# A collection, its documents and index, and a `find` the index serves.
FETCHED = [
    ("pair", PAIR_DOCS, [("a", 1), ("b", 1)], {"filter": {"a": {"$gt": 1}}}),
    ("pair", PAIR_DOCS, [("a", 1), ("b", 1)], {"filter": {"a": {"$in": [1, 3]}}}),
    ("pair", PAIR_DOCS, [("a", 1), ("b", 1)], {"filter": {"a": 2, "b": {"$gt": 1}}}),
    ("arrays", ARRAY_DOCS, [("a", 1)], {"filter": {"a": {"$gt": 1}}}),
    ("arrays", ARRAY_DOCS, [("a", 1)], {"filter": {"a": {"$gt": 1}}, "skip": 1}),
    ("arrays", ARRAY_DOCS, [("a", 1)], {"filter": {"a": {"$in": [1, 2]}}, "limit": 1}),
]


@pytest.mark.parametrize(
    ("coll", "docs", "index", "find"), FETCHED, ids=[f"{f[0]}-{f[3]}" for f in FETCHED]
)
def test_sbe_find_over_a_compound_or_multikey_index_matches_mongod(
    rust_mongo: Any, mongod_rs_no_yield: Any, coll: str, docs: list, index: list, find: dict
) -> None:
    """A `find` fetches through the index scan a `$lookup` does (RM-827):
    a compound index's seek keys, a multikey one's `unique_roaring`."""
    cmd = dict({"find": coll}, **find)
    answers = []
    for client in (rust_mongo, mongod_rs_no_yield):
        db = client[DB]
        if coll not in db.list_collection_names():
            db[coll].insert_many([dict(d) for d in docs])
        db[coll].create_index(index)
        answers.append(_explain(client, coll, docs, cmd, "sbe", "executionStats"))
    assert answers[1]["explainVersion"] == "2"
    same(*answers)


def test_sbe_find_of_a_missing_collection(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    """The `limit 0` / `coscan` plan mongod builds over no collection."""
    cmd = {"find": "missing", "filter": {"x": 1}}
    same(
        _explain(rust_mongo, "missing", [], cmd, "sbe", "executionStats"),
        _explain(mongod_rs_no_yield, "missing", [], cmd, "sbe", "executionStats"),
    )


@pytest.mark.parametrize(
    "cmd",
    [
        {"find": "c", "filter": {"x": 1}},
        {"aggregate": "c", "pipeline": [{"$group": {"_id": "$y"}}], "cursor": {}},
    ],
    ids=["find", "group"],
)
def test_classic_framework_explain_matches_mongod(
    rust_mongo: Any, mongod_rs_no_yield: Any, cmd: dict
) -> None:
    """`"classic"` keeps a `$group` out of SBE, and a `find`'s cache key
    and framework control say so."""
    same(
        _explain(rust_mongo, "c", DOCS, cmd, "classic", "queryPlanner"),
        _explain(mongod_rs_no_yield, "c", DOCS, cmd, "classic", "queryPlanner"),
    )


AGGREGATES = [
    [],
    [{"$match": {"x": 1}}],
    [{"$addFields": {"z": 1}}],
    [{"$match": {"x": 1}}, {"$unwind": "$y"}],
    [{"$match": {"x": {"$gte": 1}}}, {"$unwind": "$y"}, {"$limit": 2}],
    [{"$match": {"x": 1}}, {"$addFields": {"z": "$y"}}],
    [{"$match": {"x": 1}}, {"$addFields": {"z": 1}}, {"$addFields": {"w": 1}}],
    [{"$match": {"x": {"$gt": 1}}}, {"$skip": 1}, {"$set": {"z": "a"}}],
    [{"$match": {"x": 1}}, {"$addFields": {"z": 1}}, {"$limit": 2}],
]


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("pipeline", AGGREGATES, ids=[str(p) for p in AGGREGATES])
def test_sbe_aggregate_explain_matches_mongod(
    rust_mongo: Any, mongod_rs_no_yield: Any, pipeline: list, verbosity: str
) -> None:
    """Under `"sbe"` an `aggregate` runs its query in SBE with nothing
    pushed after it, an `$addFields` taken into it (RM-542)."""
    cmd = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    same(
        _explain(rust_mongo, "c", DOCS, cmd, "sbe", verbosity),
        _explain(mongod_rs_no_yield, "c", DOCS, cmd, "sbe", verbosity),
    )


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
def test_sbe_distinct_explain_matches_mongod(
    rust_mongo: Any, mongod_rs_no_yield: Any, verbosity: str
) -> None:
    """Under `"sbe"` a `distinct` runs its query in SBE, keyed as a `find`'s
    (RM-542)."""
    cmd = {"distinct": "c", "key": "y", "query": {"x": {"$gt": 1}}}
    same(
        _explain(rust_mongo, "c", DOCS, cmd, "sbe", verbosity),
        _explain(mongod_rs_no_yield, "c", DOCS, cmd, "sbe", verbosity),
    )


def _mod_by_zero(client: Any, cmd: dict) -> Any:
    """The error the engine running `cmd` gives `$mod` by zero: SBE's
    4848403, classic's 16610."""
    db = client[DB]
    if "c" not in db.list_collection_names():
        db.c.insert_many([dict(d) for d in DOCS])
    _clear(client)
    client.admin.command(
        {"setQuerySettings": dict(cmd, **{"$db": DB}), "settings": {"queryFramework": "sbe"}}
    )
    try:
        db.command(cmd)
    except Exception as e:  # noqa: BLE001 - the code is the answer
        return getattr(e, "code", None)
    finally:
        _clear(client)
    return None


MOD_BY_ZERO = {"$expr": {"$eq": [{"$mod": ["$x", 0]}, 0]}}


@pytest.mark.parametrize(
    "cmd",
    [
        {"aggregate": "c", "pipeline": [{"$match": MOD_BY_ZERO}], "cursor": {}},
        {"distinct": "c", "key": "y", "query": MOD_BY_ZERO},
    ],
    ids=["aggregate", "distinct"],
)
def test_sbe_framework_runs_aggregate_and_distinct_in_sbe(
    rust_mongo: Any, mongod_rs_no_yield: Any, cmd: dict
) -> None:
    """They answer as SBE does, not only explain so (RM-542)."""
    assert _mod_by_zero(rust_mongo, cmd) == _mod_by_zero(mongod_rs_no_yield, cmd)


def _profiled(client: Any, framework: str) -> list:
    db = client[DB]
    db.p.drop()
    db.p.insert_many([{"x": i} for i in range(10)])
    cmd = {"find": "p", "filter": {"x": {"$gt": 1}}}
    _clear(client)
    client.admin.command(
        {"setQuerySettings": dict(cmd, **{"$db": DB}), "settings": {"queryFramework": framework}}
    )
    try:
        db.system.profile.drop()
        db.command("profile", 2)
        list(db.p.find({"x": {"$gt": 1}}).batch_size(3))
        db.command("profile", 0)
        return [
            {k: e.get(k) for k in ("op", "queryFramework", "planCacheShapeHash", "planCacheKey")}
            for e in db.system.profile.find({"ns": f"{DB}.p", "op": {"$in": ["query", "getmore"]}})
        ]
    finally:
        _clear(client)


@pytest.mark.parametrize("framework", ["sbe", "classic"])
def test_profile_entries_name_the_engine(
    rust_mongo: Any, mongod_rs_no_yield: Any, framework: str
) -> None:
    """The `find` and each `getMore` report the engine the setting chose,
    and the cache key the setting moved."""
    same(_profiled(rust_mongo, framework), _profiled(mongod_rs_no_yield, framework))
