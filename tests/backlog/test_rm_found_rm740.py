"""Found while working RM-740 (2026-11-29), measured against mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest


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


@pytest.mark.backlog("RM-896")
def test_the_batched_delete_time_budget_is_a_server_parameter(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 reads and sets `batchedDeletesTargetBatchTimeMS` (5 by
    default, 0 for no limit); this server refuses both, keeping a fixed
    5 ms budget no test can pin."""
    want = _budget(mongod_rs)
    assert want == [(1.0, 5, None), (1.0, None, 5), (1.0, 0, None), (1.0, None, 0)], want
    assert _budget(rust_mongo) == want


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


@pytest.mark.backlog("RM-905")
def test_collmod_refuses_timeseries_with_another_option(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses a `timeseries` change beside another option;
    this server applies both."""
    change = {"expireAfterSeconds": 7, "timeseries": {"granularity": "minutes"}}
    want = _refusal(mongod_rs, "rm905", **change)
    assert want == (
        0.0,
        72,
        "Cannot combine timeseries option with other modification options in a single "
        "collMod command. Send separate collMod commands for timeseries and other options.",
    )
    assert _refusal(rust_mongo, "rm905", **change) == want


@pytest.mark.backlog("RM-906")
def test_collmod_refuses_a_time_series_ttl_index_expiry(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses to change the expiry of a time-series
    collection's TTL index; this server changes it."""
    change = {"index": {"name": "ttl", "expireAfterSeconds": 60}}
    want = _refusal(mongod_rs, "rm906", **change)
    assert want[:2] == (0.0, 72), want
    assert want[2].startswith("TTL indexes are not supported for time-series collections."), want
    assert _refusal(rust_mongo, "rm906", **change) == want
