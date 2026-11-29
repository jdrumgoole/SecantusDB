"""What a time-series collection's DDL writes to the oplog, and the change
events a stream shows for it, against mongod 8.2.11 (RM-740, measured
2026-11-29).

mongod creates a time-series collection as its buckets collection, logged
with the options it keeps for them, then the buckets' default index, then
the view: `system.views`' own `create` and the view document's insert. A
change stream with `showExpandedEvents` shows one `create` event for the
view's name (described by the view document, `nsType: "timeseries"`) and
nothing for the buckets.
"""

from __future__ import annotations

import datetime
from typing import Any

import pytest


def _create(db: Any) -> None:
    db.create_collection(
        "ts", timeseries={"timeField": "t", "metaField": "m", "granularity": "seconds"}
    )


def _ddl_entries(client: Any, db: str) -> list[tuple[str, str, list[str]]]:
    """`(op, namespace, the o fields)` of the oplog entries naming `db`,
    with a `create` entry's namespace being the one it creates."""
    out = []
    for e in client.local.oplog.rs.find({"ns": {"$regex": f"^{db}\\."}}).sort("$natural", 1):
        o = e["o"]
        ns = e["ns"]
        if e["op"] == "c":
            first = next(iter(o))
            ns = f"{db}.{o[first]}"
            out.append((first, ns, sorted(k for k in o if k != first)))
        else:
            out.append((e["op"], ns, sorted(o)))
    return out


@pytest.mark.backlog_fixed("RM-740")
def test_a_time_series_create_is_logged_as_mongods(rust_mongo: Any, mongod_rs: Any) -> None:
    """The entries a time-series `create` logs: on mongod 8.2.11 the
    buckets' `create` (with `clusteredIndex`, `timeseries` and the bucket
    `validator`), the buckets' `createIndexes`, then `system.views`' own
    `create` and the view's insert. This server logged a `create` of `ts`
    itself (with an `idIndex`), a buckets `create` with `clusteredIndex`
    alone, and a `createIndexes` of `ts` beside the buckets' one."""
    got = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        name = "rm740_log"
        client.drop_database(name)
        _create(client[name])
        got[server] = _ddl_entries(client, name)
    assert got["mongod"] == [
        ("create", "rm740_log.system.buckets.ts", ["clusteredIndex", "timeseries", "validator"]),
        ("createIndexes", "rm740_log.system.buckets.ts", ["key", "name", "v"]),
        ("create", "rm740_log.system.views", ["idIndex"]),
        ("i", "rm740_log.system.views", ["_id", "pipeline", "viewOn"]),
    ], got["mongod"]
    assert got["rust"] == got["mongod"]


def _entries_after(client: Any, db: str, after: Any) -> list[tuple[str, str, list[str]]]:
    """`(op, ns, the o fields)` of every entry after `after` naming `db`,
    a command's namespace being the one it names."""
    out = []
    for e in client.local.oplog.rs.find({"ts": {"$gt": after}, "ns": {"$regex": f"^{db}\\."}}).sort(
        "$natural", 1
    ):
        o = e["o"]
        ns = e["ns"]
        if e["op"] == "c":
            first = next(iter(o))
            ns = f"{db}.{o[first]}"
            out.append((first, ns, sorted(k for k in o if k != first)))
        else:
            out.append((e["op"], ns, sorted(o)))
    return out


@pytest.mark.backlog("RM-740")
def test_a_time_series_collmod_and_drop_are_logged_as_mongods(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """`collMod` and `drop` of a time-series collection: on mongod 8.2.11
    each `collMod` is logged on `system.buckets.ts`, a changed granularity
    also as the replacement of the view document (before the command), and
    the drop as the view document's delete, then the buckets' drop. This
    server logs both `collMod`s on `ts` and drops the buckets, then `ts`."""
    got = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        name = "rm740_mod"
        client.drop_database(name)
        _create(client[name])
        last = client.local.oplog.rs.find().sort("$natural", -1).limit(1)[0]["ts"]
        client[name].command("collMod", "ts", expireAfterSeconds=100)
        client[name].command("collMod", "ts", timeseries={"granularity": "minutes"})
        client[name].ts.drop()
        got[server] = _entries_after(client, name, last)
    buckets = "rm740_mod.system.buckets.ts"
    views = "rm740_mod.system.views"
    assert got["mongod"] == [
        ("collMod", buckets, ["expireAfterSeconds"]),
        ("u", views, ["_id", "pipeline", "viewOn"]),
        ("collMod", buckets, ["timeseries"]),
        ("d", views, ["_id"]),
        ("drop", buckets, []),
    ], got["mongod"]
    assert got["rust"] == got["mongod"]


def _events(client: Any, db_name: str) -> list[dict]:
    db = client[db_name]
    events = []
    with db.watch(show_expanded_events=True, max_await_time_ms=200) as stream:
        _create(db)
        db.ts.insert_one({"t": datetime.datetime(2026, 1, 1), "m": 1})
        db.ts.drop()
        db.marker.insert_one({})
        for _ in range(200):
            e = stream.try_next()
            if e is None:
                continue
            if e["ns"].get("coll") == "marker":
                break
            events.append(
                {
                    k: e[k]
                    for k in ("operationType", "ns", "operationDescription", "nsType")
                    if k in e
                }
            )
    return events


@pytest.mark.backlog("RM-891")
def test_a_time_series_collections_ddl_shows_mongods_change_events(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """The change events of creating a time-series collection, inserting a
    measurement and dropping it: on mongod 8.2.11 a `create` of `ts`
    described by its view document (`viewOn`, `pipeline`), `nsType:
    "timeseries"`, then a `drop` of `ts`; no event names the buckets. This
    server shows the `create` with the `timeseries` options and an
    `idIndex`, a `create`, a `createIndexes`, an insert and a `drop` of
    `system.buckets.ts`, and a `createIndexes` of `ts`."""
    got = {}
    for server, client in (("rust", rust_mongo), ("mongod", mongod_rs)):
        name = "rm890_cs"
        client.drop_database(name)
        got[server] = _events(client, name)
    ns = {"db": "rm890_cs", "coll": "ts"}
    assert got["mongod"] == [
        {
            "operationType": "create",
            "ns": ns,
            "operationDescription": {
                "viewOn": "system.buckets.ts",
                "pipeline": [
                    {
                        "$_internalUnpackBucket": {
                            "timeField": "t",
                            "metaField": "m",
                            "bucketMaxSpanSeconds": 3600,
                        }
                    }
                ],
            },
            "nsType": "timeseries",
        },
        {"operationType": "drop", "ns": ns},
    ], got["mongod"]
    assert got["rust"] == got["mongod"]
