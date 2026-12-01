"""Found while working RM-740 (2026-11-29), measured against mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest
from bson import Decimal128, Int64


def _budget(client: Any) -> list:
    out = []
    for cmd in (
        {"getParameter": 1, "batchedDeletesTargetBatchTimeMS": 1},
        {"setParameter": 1, "batchedDeletesTargetBatchTimeMS": 0},
        {"getParameter": 1, "batchedDeletesTargetBatchTimeMS": 1},
        {"setParameter": 1, "batchedDeletesTargetBatchTimeMS": 5},
    ):
        reply = client.admin.command(cmd, check=False)
        out.append(
            (reply.get("ok"), reply.get("batchedDeletesTargetBatchTimeMS"), reply.get("was"))
        )
    return out


@pytest.mark.backlog_fixed("RM-896")
def test_the_batched_delete_time_budget_is_a_server_parameter(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 reads and sets `batchedDeletesTargetBatchTimeMS` (5 by
    default, 0 for no limit); this server refused both, keeping a fixed
    5 ms budget no test could pin."""
    want = _budget(mongod_rs)
    assert want == [(1.0, 5, None), (1.0, None, 5), (1.0, 0, None), (1.0, None, 0)], want
    assert _budget(rust_mongo) == want


TIME = "batchedDeletesTargetBatchTimeMS"
DOCS = "batchedDeletesTargetBatchDocs"
BYTES = "batchedDeletesTargetStagedDocBytes"
DEFAULTS = {TIME: Int64(5), DOCS: Int64(10), BYTES: Int64(2 * 1024 * 1024)}


def _settings(client: Any) -> list:
    """What each value set to each target answers, and what is then held."""
    out = []
    values = (0, -1, 1.9, True, "x", None, Decimal128("3"), 2**31 - 1, 2**31, float("nan"), 1e30)
    try:
        for name in DEFAULTS:
            for value in values:
                reply = client.admin.command({"setParameter": 1, name: value}, check=False)
                held = client.admin.command({"getParameter": 1, name: 1})[name]
                out.append(
                    (name, str(value), reply.get("was"), reply.get("errmsg"), type(held), held)
                )
    finally:
        for name, value in DEFAULTS.items():
            client.admin.command({"setParameter": 1, name: value})
    return out


@pytest.mark.backlog_fixed("RM-896")
def test_the_batched_delete_targets_take_mongods_values(rust_mongo: Any, mongod_rs: Any) -> None:
    """Each target is a long of at least 0, the staged bytes at most
    2147483647, coerced and refused as mongod 8.2.11 does."""
    assert _settings(rust_mongo) == _settings(mongod_rs)


def _batches(client: Any, targets: dict, ids: list, pad: int, query: dict | None = None) -> tuple:
    """The batches a deleteMany under `targets` (no time limit unless they
    give one) commits: each oplog entry's `_id`s (its first ten bytes, when
    a string), and the batches and documents it counts."""
    db = client.rm896
    client.drop_database("rm896")
    if isinstance(ids[0], str):  # too big together for one message
        for i in ids:
            db.c.insert_one({"_id": i, "s": "x" * pad})
    else:
        db.c.insert_many([{"_id": i, "s": "x" * pad} for i in ids])
    try:
        for name, value in ({TIME: 0} | targets).items():
            client.admin.command({"setParameter": 1, name: value})
        before = client.admin.command("serverStatus")["batchedDeletes"]
        start = client.local["oplog.rs"].find_one(sort=[("$natural", -1)])["ts"]
        db.c.delete_many(query or {})
        after = client.admin.command("serverStatus")["batchedDeletes"]
    finally:
        for name, value in DEFAULTS.items():
            client.admin.command({"setParameter": 1, name: value})

    def short(i: Any) -> Any:
        return i[:10] if isinstance(i, str) else i

    entries = [
        [short(o["o"]["_id"]) for o in e["o"]["applyOps"]]
        if e["op"] == "c"
        else short(e["o"]["_id"])
        for e in client.local["oplog.rs"].find({"ts": {"$gt": start}, "op": {"$ne": "n"}})
        if e["ns"] in ("rm896.c", "admin.$cmd")
    ]
    client.drop_database("rm896")
    return entries, [after[k] - before[k] for k in ("batches", "docs", "stagedSizeBytes")]


@pytest.mark.backlog_fixed("RM-896")
@pytest.mark.parametrize("query", [{}, {"_id": {"$gte": 0}}], ids=["scan", "index"])
def test_the_batched_delete_targets_end_its_batches(
    rust_mongo: Any, mongod_rs: Any, query: dict
) -> None:
    """mongod 8.2.11: either target ends a batch and 0 is no limit. The bytes
    are what the staged documents hold in memory, 136 beyond each one's BSON:
    at a 400-byte target, documents of 122 bytes go two to a batch. This
    server counted their BSON alone."""
    for targets in (
        {},
        {DOCS: 3},
        {DOCS: 1},
        {DOCS: 0},
        {DOCS: 0, BYTES: 0},
        {BYTES: 1},
        {BYTES: 400},
        {BYTES: 516},
        {BYTES: 517},
        {DOCS: 2, BYTES: 700},
    ):
        got = _batches(rust_mongo, targets, list(range(11)), 100, query)
        assert got == _batches(mongod_rs, targets, list(range(11)), 100, query), targets


@pytest.mark.backlog_fixed("RM-896")
def test_a_batched_delete_ends_a_batch_before_its_entry_is_too_big(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 ends a batch before the delete that takes its `applyOps`
    past 16 MiB, reckoned as 256 bytes and 256 more than each `_id` element:
    two elements of 16776448 bytes together are one batch, of 16776449 two.
    The first of those is still an `applyOps`, of one, for it started with
    two staged; the other, staged alone by then, is a plain delete."""
    for total, entries in ((16776448, 1), (16776449, 2)):
        first = total // 2
        ids = ["a" * (first - 10), "b" * (total - first - 10)]
        want = _batches(mongod_rs, {DOCS: 0, BYTES: 0}, ids, 1)
        assert len(want[0]) == entries, want
        assert _batches(rust_mongo, {DOCS: 0, BYTES: 0}, ids, 1) == want


@pytest.mark.backlog_fixed("RM-896")
def test_a_batched_delete_without_targets_is_one_batch(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 deletes 2500 documents, 5 MB in all, in one batch when
    no target ends one; this server's own chunk limits (1000 documents,
    4 MiB) do not."""
    ids = list(range(2500))
    want = _batches(mongod_rs, {DOCS: 0, BYTES: 0}, ids, 2000)
    assert want[1][:2] == [1, 2500], want[1]
    assert _batches(rust_mongo, {DOCS: 0, BYTES: 0}, ids, 2000) == want


@pytest.mark.backlog_fixed("RM-848")
def test_a_batch_its_time_target_cuts_is_its_own_entry(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 writes one oplog entry per batch it commits, those its
    time target cuts short included; this server logged a staged batch as one
    entry however many commits it took. Where the cuts fall is the clock's."""
    ids = list(range(5000))
    for client in (mongod_rs, rust_mongo):
        entries, (batches, docs, _) = _batches(client, {TIME: 1, DOCS: 0, BYTES: 0}, ids, 10)
        assert docs == 5000
        assert len(entries) == batches > 1
        deleted = [i for e in entries for i in (e if isinstance(e, list) else [e])]
        assert deleted == ids[::-1]


def _unbatched(client: Any) -> tuple:
    name = "batchUserMultiDeletes"
    db = client.rm_unbatched
    client.drop_database("rm_unbatched")
    db.c.insert_many([{"_id": i} for i in range(3)])
    held = client.admin.command({"getParameter": 1, name: 1}, check=False).get(name)
    was = client.admin.command({"setParameter": 1, name: False}, check=False).get("was")
    try:
        start = client.local["oplog.rs"].find_one(sort=[("$natural", -1)])["ts"]
        db.c.delete_many({})
    finally:
        client.admin.command({"setParameter": 1, name: True}, check=False)
    ops = [
        e["op"]
        for e in client.local["oplog.rs"].find({"ts": {"$gt": start}, "op": {"$ne": "n"}})
        if e["ns"] in ("rm_unbatched.c", "admin.$cmd")
    ]
    client.drop_database("rm_unbatched")
    return held, was, ops


@pytest.mark.backlog_fixed("RM-914")
def test_batching_user_multi_deletes_can_be_turned_off(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 reads and sets `batchUserMultiDeletes` (true by
    default); false deletes and logs each document of a deleteMany alone.
    This server did not know it."""
    want = _unbatched(mongod_rs)
    assert want == (True, True, ["d", "d", "d"]), want
    assert _unbatched(rust_mongo) == want


def _refusal(client: Any, name: str, **change: Any) -> tuple:
    client.drop_database(name)
    db = client[name]
    db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.create_index(
        [("t", 1)],
        name="ttl",
        expireAfterSeconds=50,
        partialFilterExpression={"m": {"$gt": 1}},
    )
    reply = db.command("collMod", "ts", check=False, **change)
    client.drop_database(name)
    return reply.get("ok"), reply.get("code"), reply.get("errmsg")


@pytest.mark.backlog_fixed("RM-905")
def test_collmod_refuses_timeseries_with_another_option(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses a `timeseries` change beside another option;
    this server applied both."""
    change = {"expireAfterSeconds": 7, "timeseries": {"granularity": "minutes"}}
    want = _refusal(mongod_rs, "rm905", **change)
    assert want == (
        0.0,
        72,
        "Cannot combine timeseries option with other modification options in a single "
        "collMod command. Send separate collMod commands for timeseries and other options.",
    )
    assert _refusal(rust_mongo, "rm905", **change) == want


@pytest.mark.backlog_fixed("RM-906")
def test_collmod_refuses_a_time_series_ttl_index_expiry(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses to change the expiry of a time-series
    collection's TTL index; this server changed it."""
    change = {"index": {"name": "ttl", "expireAfterSeconds": 60}}
    want = _refusal(mongod_rs, "rm906", **change)
    assert want[:2] == (0.0, 72), want
    assert want[2].startswith("TTL indexes are not supported for time-series collections."), want
    assert _refusal(rust_mongo, "rm906", **change) == want
