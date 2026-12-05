"""`collMod` refusals, measured against mongod 8.2.11 working RM-905 (2026-12-01)."""

from __future__ import annotations

import re
from typing import Any

import pytest

NAME = "rm905_found"
MINUTES = {"granularity": "minutes"}


def _make(client: Any, kind: str) -> Any:
    client.drop_database(NAME)
    db = client[NAME]
    if kind == "ts":
        db.create_collection("c", timeseries={"timeField": "t", "metaField": "m"})
        db.c.create_index([("m.a", 1)], name="ix")
    elif kind == "plain":
        db.c.create_index([("t", 1)], name="ix", expireAfterSeconds=50)
    elif kind == "view":
        db.create_collection("c", viewOn="x", pipeline=[])
    return db


def _answers(client: Any, kind: str, changes: list[dict], target: str = "c") -> list:
    """What each change answers on a collection of its own, and leaves."""
    out = []
    for change in changes:
        db = _make(client, kind)
        reply = db.command("collMod", target, check=False, **change)
        for field in ("$clusterTime", "operationTime"):
            reply.pop(field, None)
        listed = [c.get("options") for c in db.list_collections(filter={"name": "c"})]
        indexes = list(db.c.list_indexes()) if kind in ("ts", "plain") else []
        out.append((change, reply, listed, [dict(i) for i in indexes]))
    client.drop_database(NAME)
    return out


@pytest.mark.backlog_fixed("RM-905")
@pytest.mark.parametrize("kind", ["ts", "plain", "view", "missing"])
def test_a_timeseries_change_stands_alone(rust_mongo: Any, mongod_rs: Any, kind: str) -> None:
    """Refused once the command is parsed and before its namespace is looked
    for; `dryRun: false` counts, a null option and a `timeseries` that sets
    nothing do not."""
    combined = [
        {"expireAfterSeconds": "bad", "timeseries": MINUTES},
        {"validator": {}, "timeseries": MINUTES},
        {"index": {"name": "nope", "hidden": True}, "timeseries": MINUTES},
        {"index": {"name": "ix", "keyPattern": {"t": 1}}, "timeseries": MINUTES},
        {"dryRun": False, "timeseries": MINUTES},
        {"cappedSize": 100, "timeseries": {"bucketMaxSpanSeconds": 1}},
    ]
    others = [
        {"validator": None, "timeseries": MINUTES},
        {"comment": "x", "timeseries": MINUTES},
        {"validator": {}, "timeseries": {}},
        {"validator": {}, "timeseries": {"granularity": None}},
        {"validator": {}, "timeseries": 5},
        {"validator": {}, "timeseries": {"granularity": "bad"}},
        {"validator": {}, "timeseries": {"bogus": 1}},
        {"index": {"bogus": 1}, "timeseries": MINUTES},
        {"pipeline": "x", "timeseries": MINUTES},
    ]
    want = _answers(mongod_rs, kind, combined + others)
    for _, reply, _, _ in want[: len(combined)]:
        assert reply["errmsg"].startswith("Cannot combine timeseries option"), reply
    assert _answers(rust_mongo, kind, combined + others) == want


@pytest.mark.backlog_fixed("RM-906")
def test_a_time_series_ttl_index_expiry_is_refused_first(rust_mongo: Any, mongod_rs: Any) -> None:
    """Refused before the index is looked for and before the other options."""
    changes = [
        {"index": {"name": "nope", "expireAfterSeconds": 60}},
        {"index": {"keyPattern": {"m.a": 1}, "expireAfterSeconds": -1}},
        {"expireAfterSeconds": "bad", "index": {"name": "ix", "expireAfterSeconds": 60}},
        {"validator": {}, "index": {"name": "ix", "expireAfterSeconds": 60}},
    ]
    want = _answers(mongod_rs, "ts", changes)
    for _, reply, _, _ in want:
        assert reply["errmsg"].startswith("TTL indexes are not supported"), reply
    changes += [
        {"index": {"expireAfterSeconds": 60}},
        {"index": {"name": "ix", "expireAfterSeconds": None}},
        {"index": {"name": "ix", "expireAfterSeconds": None, "hidden": True}},
        {"dryRun": True, "index": {"name": "ix", "expireAfterSeconds": 60}},
        {"index": {"name": "nope", "hidden": True}},
    ]
    assert _answers(rust_mongo, "ts", changes) == _answers(mongod_rs, "ts", changes)


@pytest.mark.backlog_fixed("RM-999")
def test_collmod_does_not_prepare_and_convert_at_once(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 converts to unique only an index already prepared, and a
    refusal changes nothing; this server prepared and converted in one
    command, and kept the expiry of one it refused."""
    changes = [
        {"index": {"name": "ix", "prepareUnique": True, "unique": True}},
        {"index": {"name": "ix", "expireAfterSeconds": 60, "unique": True}},
        {"index": {"name": "ix", "expireAfterSeconds": 60, "unique": False}},
    ]
    want = _answers(mongod_rs, "plain", changes)
    assert [reply["code"] for _, reply, _, _ in want] == [72, 72, 2]
    assert _answers(rust_mongo, "plain", changes) == want


@pytest.mark.backlog_fixed("RM-999")
def test_collmod_refuses_to_prepare_a_time_series_index(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses `prepareUnique`, true or false, on a time-series
    collection's index; this server set it."""
    changes = [
        {"index": {"name": "ix", "prepareUnique": True}},
        {"index": {"name": "ix", "prepareUnique": False}},
        {"index": {"name": "ix", "prepareUnique": True, "hidden": True}},
        {"index": {"name": "ix", "prepareUnique": True, "unique": True}},
    ]
    want = _answers(mongod_rs, "ts", changes)
    assert [reply["code"] for _, reply, _, _ in want] == [72, 72, 72, 72]
    assert _answers(rust_mongo, "ts", changes) == want


@pytest.mark.backlog_fixed("RM-1000")
@pytest.mark.parametrize("kind", ["ts", "missing"])
def test_collmod_refuses_a_buckets_collection(rust_mongo: Any, mongod_rs: Any, kind: str) -> None:
    """mongod 8.2.11 refuses (73) a `collMod` of `system.buckets.*`, there or
    not; this server accepted one, or answered 26."""
    changes = [{}, {"expireAfterSeconds": 9}, {"expireAfterSeconds": 9, "timeseries": MINUTES}]
    want = _answers(mongod_rs, kind, changes, "system.buckets.c")
    assert [reply["code"] for _, reply, _, _ in want] == [73, 73, 73]
    assert _answers(rust_mongo, kind, changes, "system.buckets.c") == want


@pytest.mark.backlog_fixed("RM-997")
def test_collmod_checks_the_types_of_its_index_fields(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 refuses (14) an index field of the wrong type as it
    parses the command, in the order the fields were sent; this server did
    not check `name`, `keyPattern` or the booleans."""

    def answers(client: Any) -> list:
        changes = [
            {"index": {"name": 5, "hidden": True}},
            {"index": {"name": "a", "hidden": "x"}},
            {"index": {"name": "a", "keyPattern": [1]}},
            {"index": {"name": "a", "unique": {}}},
            {"index": {"name": "a", "prepareUnique": "x"}},
            {"index": {"name": "a", "forceNonUnique": [1]}},
            {"index": {"name": "a", "expireAfterSeconds": "x"}},
            {"index": {"hidden": "x", "name": 5}},
            {"index": {"name": None, "hidden": 1.5, "keyPattern": None}},
        ]

        # mongod lists a field's expected types in no fixed order (it changes
        # from one start to the next), so compare the list as a set.
        def types_as_set(errmsg: str) -> str:
            return re.sub(
                r"types '\[([^]]*)\]'",
                lambda m: "types " + repr(sorted(m.group(1).split(", "))),
                errmsg,
            )

        return [
            (r["code"], types_as_set(r["errmsg"]))
            for _, r, _, _ in _answers(client, "missing", changes)
        ]

    want = answers(mongod_rs)
    assert [code for code, _ in want[:8]] == [14] * 8, want
    assert answers(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-998")
def test_collmod_checks_its_options_in_mongods_order(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 checks a time-series collection's index change before its
    other options, and refuses a view's expiry as one a view does not take;
    this server refused the other options first, and a view's expiry as one
    only a clustered collection takes."""
    ts = [
        {"validator": {}, "index": {"name": "ix", "prepareUnique": True}},
        {"expireAfterSeconds": "bad", "index": {"name": "nope", "hidden": True}},
    ]
    view = [{"expireAfterSeconds": 5}]
    want = [_answers(mongod_rs, "ts", ts), _answers(mongod_rs, "view", view)]
    assert want[1][0][1]["errmsg"] == "option not supported on a view: expireAfterSeconds"
    assert [_answers(rust_mongo, "ts", ts), _answers(rust_mongo, "view", view)] == want
