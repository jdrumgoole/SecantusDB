"""`rawData: true` on a time-series collection, and the indexes its buckets
keep, each compared with mongod (measured 8.2.11, 2027-01-01)."""

from __future__ import annotations

import re
from datetime import datetime
from pathlib import Path
from typing import Any

import pytest
from bson import Int64

from tests.backlog.conftest import rust_mongo_server
from tests.backlog.test_rm_storage_model import _mongod_standalone_on, _stop_mongod
from tests.mongod_live.conftest import same
from tests.mongod_live.test_command_options import _raw

DB = "rawdata"
GROUP = [{"$group": {"_id": "$meta", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}]
SET = {"$set": {"meta": 7}}

READS: list[dict[str, Any]] = [
    {"find": "ts"},
    {"find": "ts", "filter": {"meta": 1}, "projection": {"control": 1}},
    {"find": "ts", "filter": {"m": 1}},
    {"find": "ts", "batchSize": 2},
    {"find": "v"},
    {"find": "o"},
    {"find": "missing"},
    {"count": "ts"},
    {"count": "ts", "query": {"meta": 1}},
    {"count": "v"},
    {"distinct": "ts", "key": "meta"},
    {"distinct": "ts", "key": "m"},
    {"aggregate": "ts", "pipeline": [], "cursor": {"batchSize": 2}},
    {"aggregate": "ts", "pipeline": GROUP, "cursor": {}},
    {"aggregate": "o", "pipeline": [{"$unionWith": "ts"}], "cursor": {}},
    {"listIndexes": "ts"},
    {"validate": "ts"},
    {"collMod": "ts", "index": {"name": "x_1", "hidden": True}},
    {"drop": "ts"},
    {"create": "new"},
    {"hello": 1},
]
WRITES: list[dict[str, Any]] = [
    {"createIndexes": "ts", "indexes": [{"key": {"meta": 1}, "name": "by_meta"}]},
    {
        "createIndexes": "ts",
        "indexes": [{"key": {"control.min.y": 1, "control.max.y": 1}, "name": "by_y"}],
    },
    {"dropIndexes": "ts", "index": "x_1"},
    {"update": "ts", "updates": [{"q": {"meta": 1}, "u": SET, "multi": True}]},
    {"update": "ts", "updates": [{"q": {"m": 1}, "u": SET}]},
    {"delete": "ts", "deletes": [{"q": {"meta": 1}, "limit": 0}]},
    {"findAndModify": "ts", "query": {"meta": 1}, "update": SET, "new": True},
    {"findAndModify": "ts", "query": {"meta": 1}, "remove": True},
]


def _seed(client: Any) -> None:
    client.drop_database(DB)
    db = client[DB]
    db.command("create", "ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.insert_many(
        [{"_id": i, "t": datetime(2026, 1, 1, i // 3, i), "m": i % 2, "x": i} for i in range(9)]
    )
    db.ts.create_index("x")
    db.o.insert_many([{"_id": i, "m": i} for i in range(3)])
    db.command("create", "v", viewOn="ts", pipeline=[{"$match": {"m": 1}}])


def _plain(value: Any) -> str:
    """The reply as text: bucket ids in the order met, and the fields of a
    bucket's columns and of a measurement in one order (mongod gives them in
    none), without the figures of the moment."""

    def ordered(v: Any) -> Any:
        if isinstance(v, dict):
            out = {k: ordered(x) for k, x in v.items()}
            for field in ("data", "control"):
                if isinstance(out.get(field), dict):
                    out[field] = dict(sorted(out[field].items()))
            if "t" in out and "x" in out:
                out = dict(sorted(out.items()))
            return {k: x for k, x in out.items() if k not in ("electionId", "opTime")}
        return [ordered(x) for x in v] if isinstance(v, list) else v

    seen: dict[str, int] = {}
    return re.sub(
        r"ObjectId\('(\w+)'\)",
        lambda m: f"oid{seen.setdefault(m[1], len(seen))}",
        repr(ordered(value)),
    )


@pytest.mark.parametrize("command", [*READS, *WRITES], ids=lambda c: str(c)[:70])
def test_raw_data_runs_a_command_on_the_buckets(
    rust_mongo: Any, mongod_rs: Any, command: dict[str, Any]
) -> None:
    def run(client: Any) -> list[str]:
        _seed(client)
        out = []
        with _raw(client) as send:
            reply = send({**command, "rawData": True}, DB)
            if "hello" in command:
                return [_plain(reply)[:0] if isinstance(reply, dict) else repr(reply)]
            out.append(reply)
            cursor = reply.get("cursor") if isinstance(reply, dict) else None
            if cursor:
                out.append(cursor["ns"])
                if cursor["id"]:
                    name = cursor["ns"].split(".", 1)[1]
                    more = send({"getMore": Int64(cursor["id"]), "collection": name}, DB)
                    out.append(more)
                    for r in (reply, more):
                        r["cursor"]["id"] = bool(r["cursor"]["id"])
            out.append(send({"find": "ts", "sort": {"_id": 1}}, DB))
            out.append(send({"listIndexes": "ts"}, DB))
        return [_plain(r) for r in out]

    same(run(rust_mongo), run(mongod_rs))


def test_an_aggregate_that_explains_itself_names_what_was_sent(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    def run(client: Any) -> Any:
        _seed(client)
        command = {"aggregate": "ts", "pipeline": [], "explain": True, "rawData": True}
        with _raw(client) as send:
            return send(command, DB)["command"]

    same(run(rust_mongo), run(mongod_rs))


BOUNDS = {"control.min.x": 1, "control.max.x": 1}


@pytest.mark.parametrize(
    "held",
    [{"control.max.x": {"$_internalExprGt": 1}}, {"meta": {"$gt": 1}}, {"data.x": 1}],
    ids=str,
)
def test_a_partial_filter_given_on_the_buckets_is_theirs(
    rust_mongo: Any, mongod_rs: Any, held: dict[str, Any]
) -> None:
    """It is listed as given, and an index asked for on the collection that
    comes to the same is the same index."""

    def run(client: Any) -> Any:
        _seed(client)
        client[DB].ts.drop_indexes()
        given = {"key": BOUNDS, "name": "given", "partialFilterExpression": held}
        asked = {"key": {"x": 1}, "name": "asked", "partialFilterExpression": {"x": {"$gt": 1}}}
        out = []
        with _raw(client) as send:
            for specs, raw in (([given], True), ([asked], False), ([{**given, "name": "b"}], True)):
                out.append(send({"createIndexes": "ts", "indexes": specs, "rawData": raw}, DB))
                out.append(send({"listIndexes": "ts", "rawData": True}, DB))
                out.append(send({"listIndexes": "ts"}, DB))
        return [_plain(r) for r in out]

    same(run(rust_mongo), run(mongod_rs))


# Not one that tests the metaField twice beside a measurement: mongod writes
# two fields named `$and`, of which a driver shows the last.
PARTIAL: list[dict[str, Any]] = [
    {"x": 1},
    {"x": {"$gt": 1}},
    {"x": {"$gte": 1, "$lt": 5}},
    {"m": {"$gt": 1}},
    {"m.a": 2, "x": {"$lte": 3}},
    {"$and": [{"m": 1}, {"x": 1}]},
    {"$or": [{"m": 1}, {"m": 2}]},
    {"$or": [{"x": 1}, {"y": 2}]},
    {"$or": [{"m": 1}, {"x": 2}]},
    {"x": {"$in": [1, 2]}},
    {"x": {"$exists": True}},
    {"m": {"$exists": True}},
    {"x": {"$type": "number"}},
    {"x": {"$type": "missing"}},
    {"x": None},
    {"x": {"$ne": 1}},
    {"x": {"$regex": "a"}},
    {"x": []},
    {"x": {"a": 1}},
    {"t": {"$gt": datetime(2026, 1, 1)}},
    {"t": 1},
    {},
]


@pytest.mark.parametrize("held", PARTIAL, ids=str)
def test_a_partial_filter_is_kept_on_the_buckets_as_mongod_keeps_it(
    rust_mongo: Any, mongod: Any, held: dict[str, Any]
) -> None:
    def run(client: Any) -> list[Any]:
        _seed(client)
        index = {"key": {"y": 1}, "name": "part", "partialFilterExpression": held}
        with _raw(client) as send:
            made = send({"createIndexes": "ts", "indexes": [index]}, DB)
            return [
                made if isinstance(made, list) else made["numIndexesAfter"],
                repr(send({"listIndexes": "ts"}, DB)["cursor"]["firstBatch"]),
                repr(send({"listIndexes": "ts", "rawData": True}, DB)["cursor"]["firstBatch"]),
            ]

    same(run(rust_mongo), run(mongod))


INDEXES: list[dict[str, Any]] = [
    {"key": {"z": 1}, "name": "measured"},
    {"key": {"m.a": 1}, "name": "meta"},
    {"key": {"t": 1}, "name": "hidden", "hidden": True},
    {
        "key": {"t": -1},
        "name": "expiring",
        "expireAfterSeconds": 10**8,
        "partialFilterExpression": {"m": {"$gt": 1}},
    },
    {"key": {"x": -1}, "name": "partial", "partialFilterExpression": {"x": {"$gt": 1}}},
    {"key": {"y": 1, "m": 1}, "name": "collated", "collation": {"locale": "fr"}},
]


@pytest.mark.parametrize("first", ["ours", "mongod"])
def test_the_indexes_of_the_buckets_pass_between_the_servers(tmp_path: Path, first: str) -> None:
    store = tmp_path / "store"
    seen: list[Any] = []

    def use(client: Any) -> None:
        db = client[DB]
        if not seen:
            _seed(client)
            db.command("createIndexes", "ts", indexes=INDEXES)
            held = {"control.max.x": {"$_internalExprGt": 2}}
            raw = {"key": BOUNDS, "name": "raw", "partialFilterExpression": held}
            db.command("createIndexes", "ts", indexes=[raw], rawData=True)
        seen.append(
            [
                repr([db.command("listIndexes", n)["cursor"]["firstBatch"] for n in names])
                for names in (["ts"], ["system.buckets.ts"])
            ]
            + [db.command("validate", "ts")[f] for f in ("valid", "errors")]
            + [sorted(d["_id"] for d in db.ts.find({"x": {"$gt": 3}}))]
        )

    for server in [first, "mongod" if first == "ours" else "ours", first]:
        if server == "ours":
            with rust_mongo_server(store, "--standalone") as client:
                use(client)
        else:
            store.mkdir(exist_ok=True)
            proc, client = _mongod_standalone_on(store)
            try:
                assert client is not None, "mongod refused the store"
                use(client)
            finally:
                _stop_mongod(proc, client)
    assert seen[1] == seen[0]
    assert seen[2] == seen[0]
