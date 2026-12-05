"""Found while fixing RM-917, the works of a command's stages.

Every answer is mongod's own, read live (8.2.11, 2026-12-01).
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator
from typing import Any

import pytest

from tests.backlog.opdebug import no_timed_yields_on


@pytest.fixture(autouse=True)
def _no_timed_yields(rust_mongo: Any, mongod: Any) -> Iterator[None]:
    """Both servers with their executors' time-based yields off, so the
    stages' `saveState` / `restoreState` are the commands' own."""
    with no_timed_yields_on(rust_mongo, mongod):
        yield


_SET = {"$set": {"q": 1}}
_COUNTS = ("works", "advanced", "needTime", "saveState", "restoreState", "isEOF")


def _seeded(client: Any) -> Any:
    db = client[f"w917_{uuid.uuid4().hex[:12]}"]
    db.c.insert_many([{"_id": i, "x": i % 10, "y": i % 7} for i in range(40)])
    db.c.create_index("x")
    db.c.create_index("y")
    return db


def _explain(db: Any, command: dict) -> dict:
    return db.command({"explain": command, "verbosity": "allPlansExecution"})["executionStats"]


def _stages(stage: dict, *keys: str) -> list:
    """The stages from the top down, each with those of `keys` it reports."""
    below = [stage["inputStage"]] if "inputStage" in stage else stage.get("inputStages", [])
    own = [stage["stage"], *(stage.get(k) for k in keys)]
    return [own, *(s for child in below for s in _stages(child, *keys))]


@pytest.mark.backlog_fixed("RM-979")
def test_a_find_and_modify_reports_what_it_hands_back(rust_mongo: Any, mongod: Any) -> None:
    """An upsert with `new` reported no document returned, and a contested
    plan under a projection added its trial's counts to the wrong stages."""

    def read(client: Any) -> list:
        db = _seeded(client)
        base = {"findAndModify": "c", "update": _SET}
        out = []
        for more in (
            {"query": {"z": 9}, "upsert": True, "new": True},
            {"query": {"z": 9}, "upsert": True},
            {"query": {"x": {"$gt": 5}, "y": 2}, "fields": {"x": 1}},
        ):
            stats = _explain(db, {**base, **more})
            out.append(
                (
                    stats["nReturned"],
                    stats["totalKeysExamined"],
                    stats["totalDocsExamined"],
                    _stages(stats["executionStages"], "nReturned"),
                )
            )
        return out

    expected = read(mongod)
    assert [n for n, *_ in expected] == [1, 0, 1], expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-980")
def test_a_fast_count_skips_what_it_was_asked_to(rust_mongo: Any, mongod: Any) -> None:
    """`nSkipped` was capped at the collection's size, in the explain and in
    the profiler."""

    def read(client: Any) -> list:
        db = _seeded(client)
        stats = _explain(db, {"count": "c", "skip": 100})["executionStages"]
        db.command("profile", 2)
        try:
            db.command({"count": "c", "skip": 100})
        finally:
            db.command("profile", 0)
        entry = db["system.profile"].find_one({"command.count": "c"})
        profiled = (entry or {}).get("execStats", {})
        return [[s.get(k) for k in ("stage", "nCounted", "nSkipped")] for s in (stats, profiled)]

    expected = read(mongod)
    assert expected == [["RECORD_STORE_FAST_COUNT", 0, 100]] * 2, expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-981")
def test_an_id_find_and_modify_with_a_projection_is_an_idhack(rust_mongo: Any, mongod: Any) -> None:
    """A findAndModify of one `_id` with a projection was explained as an
    express write; mongod 8.2.11 plans PROJECTION_DEFAULT <- UPDATE (or
    DELETE) <- IDHACK."""

    def read(client: Any) -> list:
        db = _seeded(client)
        base = {"findAndModify": "c", "query": {"_id": 5}, "fields": {"x": 1}}
        return [
            _stages(_explain(db, {**base, **more})["executionStages"])
            for more in ({"update": _SET}, {"remove": True})
        ]

    expected = read(mongod)
    assert expected == [
        [["PROJECTION_DEFAULT"], ["UPDATE"], ["IDHACK"]],
        [["PROJECTION_DEFAULT"], ["DELETE"], ["IDHACK"]],
    ], expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-982")
def test_a_sorted_ors_branch_reads_mongods_index(rust_mongo: Any, mongod: Any) -> None:
    """A sorted `$or`'s branches were planned without the query's sort, so
    the second read `x_1` where mongod's reads `y_1`, which returns it."""

    def read(client: Any) -> list:
        db = _seeded(client)
        query = {"$or": [{"x": 1}, {"x": 8, "y": 1}]}
        find = {"find": "c", "filter": query, "sort": {"y": -1}, "limit": 1}
        stages = _stages(_explain(db, find)["executionStages"], "indexName", "keysExamined")
        return [s for s in stages if s[0] == "IXSCAN"]

    expected = read(mongod)
    assert sorted(keys for _, _, keys in expected) == [4, 6], expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-982")
def test_a_sorted_ors_branches_are_cached_with_its_sort(rust_mongo: Any, mongod: Any) -> None:
    """A sorted `$or`'s branches were cached under no sort: mongod 8.2.11
    keys and creates them with the query's (2026-12-05)."""

    def read(client: Any) -> list:
        db = _seeded(client)
        list(db.c.find({"$or": [{"x": 1}, {"x": 8, "y": 1}]}).sort("y", -1).limit(1))
        entries = db.c.aggregate([{"$planCacheStats": {}}])
        return sorted(
            (e["queryHash"], e["createdFromQuery"]["sort"], e["works"], e["cachedPlan"]["stage"])
            for e in entries
        )

    expected = read(mongod)
    assert [sort for _, sort, _, _ in expected] == [{"y": -1}] * 2, expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-983")
def test_a_plan_kept_beside_an_empty_sort_is_not_saved(rust_mongo: Any, mongod: Any) -> None:
    """A blocking winner that returned nothing in its trial keeps a backup
    plan, and no plan is set aside: every stage's `saveState` is 0. This
    server gave the rejected plan's stages 1."""

    def read(client: Any) -> list:
        db = _seeded(client)
        find = {"find": "c", "filter": {"x": 99}, "sort": {"y": -1}}
        plans = _explain(db, find)["allPlansExecution"]
        return [_stages(p["executionStages"], "saveState") for p in plans]

    expected = read(mongod)
    assert expected[0][0] == ["SORT", 0], expected
    assert {saved for plan in expected for _, saved in plan} == {0}, expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-984")
def test_a_near_update_reports_its_works(rust_mongo: Any, mongod: Any) -> None:
    """An update over a `$near` gave its UPDATE no work counts and the
    stages below it no `saveState` / `restoreState`."""

    def read(client: Any) -> list:
        db = client[f"w917_{uuid.uuid4().hex[:12]}"]
        db.g.insert_many([{"_id": i, "l": [i, i]} for i in range(5)])
        db.g.create_index([("l", "2d")])
        update = {"update": "g", "updates": [{"q": {"l": {"$near": [0, 0]}}, "u": _SET}]}
        return _stages(_explain(db, update)["executionStages"], *_COUNTS)

    expected = read(mongod)
    assert expected[0][:2] == ["UPDATE", 4], expected
    assert read(rust_mongo) == expected


@pytest.mark.backlog_fixed("RM-984")
def test_writes_and_counts_over_a_near_report_their_works(rust_mongo: Any, mongod: Any) -> None:
    """Every command over a `$near`, on a `2d` and a `2dsphere` index: a
    multi-update's yields reach each ring as it was opened, a batched
    delete and a count yield none, a findAndModify adds the document it
    returns (mongod 8.2.11, 2026-12-05)."""

    def read(client: Any) -> list:
        out = []
        for kind in ("2d", "2dsphere"):
            db = client[f"w984_{uuid.uuid4().hex[:12]}"]
            if kind == "2d":
                db.g.insert_many([{"_id": i, "l": [i, i]} for i in range(5)])
                q: dict = {"l": {"$near": [0, 0]}}
            else:
                db.g.insert_many(
                    [{"_id": i, "l": {"type": "Point", "coordinates": [i, i]}} for i in range(5)]
                )
                q = {"l": {"$near": {"$geometry": {"type": "Point", "coordinates": [0, 0]}}}}
            db.g.create_index([("l", kind)])
            for command in (
                {"update": "g", "updates": [{"q": q, "u": _SET, "multi": True}]},
                {"delete": "g", "deletes": [{"q": q, "limit": 1}]},
                {"delete": "g", "deletes": [{"q": q, "limit": 0}]},
                {"findAndModify": "g", "query": q, "update": _SET},
                {"count": "g", "query": q},
            ):
                out.append(_stages(_explain(db, command)["executionStages"], *_COUNTS))
        return out

    expected = read(mongod)
    assert expected[0][0][:2] == ["UPDATE", 84], expected
    assert read(rust_mongo) == expected
