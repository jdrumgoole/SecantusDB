"""Tailable finds and their explains, found beside RM-823 (mongod 8.2.11,
2026-12-01)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer

_DB = "rm_found_rm823"
_MAKE: dict[str, dict] = {
    "plain": {},
    "capped": {"capped": True, "size": 4096},
    "view": {"viewOn": "plain", "pipeline": []},
    "series": {"timeseries": {"timeField": "t"}},
}


def _answers(client: Any, finds: list[dict], plain_too: bool = False) -> list:
    """Each find's explain, as its refusal or its winning plan's stage and
    direction; with `plain_too`, each find's own answer before it."""
    client.drop_database(_DB)
    db = client[_DB]
    for name, options in _MAKE.items():
        db.create_collection(name, **options)
    for name in ("plain", "capped"):
        db[name].insert_many([{"_id": i, "x": i} for i in range(5)])

    def explained(find: dict) -> Any:
        reply = db.command({"explain": find, "verbosity": "queryPlanner"})
        plan = reply["queryPlanner"]["winningPlan"]
        return [plan["stage"], plan.get("direction")]

    out = []
    try:
        for find in finds:
            if plain_too:
                out.append(mongo_answer(lambda f=find: db.command(f)["cursor"]["firstBatch"]))
            out.append(mongo_answer(lambda f=find: explained(f)))
    finally:
        client.drop_database(_DB)
    return out


@pytest.mark.backlog_fixed("RM-952")
def test_an_explains_refusal_prints_the_batch_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod prints a `batchSize`, 0 too, in the query it refuses; this
    server's explain left it out."""
    finds = [
        {"find": "plain", "tailable": True, "batchSize": 3, "limit": 2, "skip": 1},
        {"find": "plain", "tailable": True, "batchSize": 0},
        {"find": "plain", "hint": "nope", "batchSize": 3},
    ]
    want = _answers(mongod, finds)
    assert all(a[:2] == ("err", 2) and "batchSize=" in a[2] for a in want), want
    assert _answers(rust_mongo, finds) == want


@pytest.mark.backlog_fixed("RM-953")
@pytest.mark.parametrize("coll", ["view", "series"])
def test_explain_refuses_what_an_aggregation_does_not_take(
    rust_mongo: Any, mongod: Any, coll: str
) -> None:
    """A find of a view or a time-series collection becomes an aggregation;
    mongod's explain refuses its options (168) as the find does, where this
    server's explained it without them."""
    finds: list[dict] = [
        {"find": coll, "tailable": True},
        {"find": coll, "tailable": True, "hint": "nope"},
        {"find": coll, "min": {"x": 1}},
        {"find": coll, "returnKey": True},
    ]
    want = _answers(mongod, finds)
    assert all(a[:2] == ("err", 168) for a in want), want
    assert _answers(rust_mongo, finds) == want


@pytest.mark.backlog_fixed("RM-954")
def test_a_tailable_near_is_refused(rust_mongo: Any, mongod: Any) -> None:
    """mongod refuses a tailable `$near` (2) before the projection is parsed
    and whatever the collection; this server refused it for something else,
    or not at all when there was no collection."""
    near = {"x": {"$near": [0, 0]}}
    finds: list[dict] = [
        {"find": coll, "filter": near, "tailable": True} for coll in (*_MAKE, "gone")
    ]
    finds.append({**finds[0], "filter": {"x": {"$nearSphere": [0, 0]}}})
    finds.append({**finds[0], "projection": {"a": 1, "b": 0}})
    want = _answers(mongod, finds, plain_too=True)
    assert all(a[:2] == ("err", 2) and "Tailable cursors and geo $near" in a[2] for a in want), want
    assert _answers(rust_mongo, finds, plain_too=True) == want


@pytest.mark.backlog_fixed("RM-950")
@pytest.mark.parametrize(
    "asked",
    [
        {"filter": {"_id": 3}},
        {"filter": {"_id": {"$gt": 1}}},
        {"hint": "nope"},
        {"min": {"x": 1}},
        {"min": {"_id": 1}, "hint": {"_id": 1}},
    ],
)
def test_a_tailable_read_of_a_capped_collection_scans_it(
    rust_mongo: Any, mongod: Any, asked: dict
) -> None:
    """mongod reads it with a forward COLLSCAN whatever the query, ignoring
    a hint, `min` and `max`; this server planned it as any other find."""
    find = {"find": "capped", "tailable": True, **asked}
    want = _answers(mongod, [find], plain_too=True)
    assert want[1] == mongo_answer(lambda: ["COLLSCAN", "forward"]), want
    assert _answers(rust_mongo, [find], plain_too=True) == want


@pytest.mark.backlog_fixed("RM-951")
@pytest.mark.parametrize(
    "find",
    [
        {"find": "plain"},
        {"find": "gone"},
        {"find": "view", "tailable": True},
        {"find": "series", "tailable": True},
    ],
)
def test_explain_of_a_text_find_names_its_own_collection(
    rust_mongo: Any, mongod: Any, find: dict
) -> None:
    """mongod's 27 names the find's collection, or none when it exists; this
    server's explain named its dry run's, `explain.dry.run`."""
    asked = {**find, "filter": {"$text": {"$search": "a"}}}
    want = _answers(mongod, [asked])
    assert want[0][:2] == ("err", 27), want
    assert _answers(rust_mongo, [asked]) == want
