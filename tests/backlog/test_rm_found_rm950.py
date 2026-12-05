"""A tailable find's plan and what was found beside it, working RM-950
(mongod 8.2.11, 2026-12-01)."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer

_DB = "rm_found_rm950"


def _on_capped(client: Any, ask: Callable[[Any], Any]) -> Any:
    """What `ask` answers over a capped collection `c`, whose `_id`s and
    `x`s are not in insertion order, and an empty one, `empty`."""
    client.drop_database(_DB)
    db = client[_DB]
    try:
        for name in ("c", "empty"):
            db.create_collection(name, capped=True, size=65536)
        db.c.insert_many([{"_id": i, "x": i % 4} for i in (4, 2, 0, 3, 1)])
        db.c.create_index("x")
        return ask(db)
    finally:
        client.drop_database(_DB)


def _batch(db: Any, find: dict) -> tuple:
    def run() -> Any:
        cursor = db.command(find)["cursor"]
        if cursor["id"]:
            db.command({"killCursors": find["find"], "cursors": [cursor["id"]]})
        return cursor["firstBatch"]

    return mongo_answer(run)


def _plan(db: Any, find: dict) -> tuple:
    return mongo_answer(
        lambda: db.command({"explain": find, "verbosity": "queryPlanner"})["queryPlanner"][
            "winningPlan"
        ]
    )


def _tailable(**asked: Any) -> dict:
    return {"find": "c", "tailable": True, **asked}


@pytest.mark.backlog_fixed("RM-950")
def test_a_tailable_scan_keeps_insertion_order(rust_mongo: Any, mongod: Any) -> None:
    """The rows follow the scan; only a `$natural` hint is heeded, for its
    direction, and a filter nothing can match is still an EOF."""
    finds = [
        _tailable(filter={"_id": {"$gt": 1}}),
        _tailable(filter={"$or": [{"x": 1}, {"_id": 2}]}),
        _tailable(filter={"x": {"$gt": 0}}, skip=1, limit=2),
        _tailable(hint={"x": 1}),
        _tailable(hint={"$natural": -1}),
        _tailable(hint={"$natural": -1}, min={"x": 2}),
        _tailable(hint={"x": 1}, min={"x": 3}, max={"x": 1}),
        _tailable(filter={"x": {"$in": []}}),
    ]

    def ask(db: Any) -> list:
        return [(_batch(db, f), _plan(db, f)) for f in finds]

    want = _on_capped(mongod, ask)
    assert want[0][0] == ("ok", [{"_id": i, "x": i % 4} for i in (4, 2, 3)]), want[0]
    assert _on_capped(rust_mongo, ask) == want


@pytest.mark.backlog_fixed("RM-950")
def test_a_tailable_read_under_notablescan(rust_mongo: Any, mongod: Any) -> None:
    """Its scan is refused (291) in words of its own, an index or not; an
    empty filter is let through."""
    finds = [
        _tailable(filter={"_id": 3}),
        _tailable(filter={"x": {"$lt": 3}}, hint={"$natural": 1}),
        _tailable(hint={"x": 1}),
    ]

    def ask(db: Any) -> list:
        admin = db.client.admin
        admin.command("setParameter", 1, notablescan=True)
        try:
            return [(_batch(db, f), _plan(db, f)) for f in finds]
        finally:
            admin.command("setParameter", 1, notablescan=False)

    want = _on_capped(mongod, ask)
    assert want[0][0][1] == 291 and "query is tailable" in want[0][0][2], want[0]
    assert want[2][0][0] == "ok", want[2]
    assert _on_capped(rust_mongo, ask) == want


def _profiled(db: Any, fields: list[str]) -> list:
    db.command("profile", 2)
    try:
        for find in (_tailable(filter={"_id": 3}), _tailable(hint={"x": 1})):
            _batch(db, find)
    finally:
        db.command("profile", 0)
    entries = db["system.profile"].find({"op": "query", "command.find": "c"})
    return [[e.get(f) for f in fields] for e in entries.sort("$natural", 1)]


@pytest.mark.backlog_fixed("RM-950")
def test_a_tailable_find_is_profiled_as_a_scan(rust_mongo: Any, mongod: Any) -> None:
    """The profiler's `planSummary` is the scan's."""
    want = _on_capped(mongod, lambda db: _profiled(db, ["planSummary"]))
    assert want == [["COLLSCAN"], ["COLLSCAN"]]
    assert _on_capped(rust_mongo, lambda db: _profiled(db, ["planSummary"])) == want


@pytest.mark.backlog_fixed("RM-1010")
def test_min_and_max_name_the_same_fields(rust_mongo: Any, mongod: Any) -> None:
    """mongod refuses (51176) a `min` and `max` of different fields as it
    parses the find, tailable or not; this server refused it as its planner
    would, and its explain planned it."""
    bounds: dict = {"min": {"x": 3}, "max": {"y": 1}}
    finds: list[dict] = [
        {"find": "c", **bounds},
        {"find": "c", **bounds, "hint": "nope"},
        {"find": "c", **bounds, "awaitData": True},
        {"find": "c", "min": {"x": 3}, "max": {"x": 4, "y": 1}},
        {"find": "c", "min": {"x": 3, "y": 1}, "max": {"y": 1, "x": 4}},
        _tailable(**bounds),
        _tailable(**bounds, sort={"x": 1}),
    ]

    def ask(db: Any) -> list:
        return [(_batch(db, f), _plan(db, f)) for f in finds]

    want = _on_capped(mongod, ask)
    assert all(answer[1] == 51176 for pair in want for answer in pair), want
    assert _on_capped(rust_mongo, ask) == want


@pytest.mark.backlog_fixed("RM-1011")
def test_a_tailable_scan_is_never_at_its_end(rust_mongo: Any, mongod: Any) -> None:
    """mongod explains the scan, and the stages above it, with `isEOF` 0,
    but for a LIMIT that returned all it may; this server gave 1."""
    finds = [
        _tailable(),
        _tailable(skip=9),
        _tailable(limit=5),
        _tailable(limit=6, projection={"x": 1}),
        {**_tailable(limit=2), "find": "empty"},
        _tailable(filter={"x": {"$in": []}}),
    ]

    def ends(stage: dict) -> list:
        below = ends(stage["inputStage"]) if "inputStage" in stage else []
        return [(stage["stage"], stage["works"], stage["isEOF"]), *below]

    def ask(db: Any) -> list:
        return [
            mongo_answer(
                lambda f=f: ends(
                    db.command({"explain": f, "verbosity": "executionStats"})["executionStats"][
                        "executionStages"
                    ]
                )
            )
            for f in finds
        ]

    want = _on_capped(mongod, ask)
    assert want[0] == ("ok", [("COLLSCAN", 6, 0)]), want
    assert _on_capped(rust_mongo, ask) == want


@pytest.mark.backlog_fixed("RM-1012")
def test_explain_refuses_a_bad_natural_hint(rust_mongo: Any, mongod: Any) -> None:
    """mongod's explain refuses (2) a `$natural` hint that is not 1 or -1,
    tailable or not, as the find does; this server's planned it."""
    finds: list[dict] = [
        {"find": "c", "hint": {"$natural": 5}},
        {"find": "c", "hint": {"$natural": -1, "x": 1}},
        _tailable(hint={"$natural": 5}),
    ]

    def ask(db: Any) -> list:
        return [_plan(db, f) for f in finds]

    want = _on_capped(mongod, ask)
    assert all(a[:2] == ("err", 2) for a in want), want
    assert _on_capped(rust_mongo, ask) == want


@pytest.mark.backlog_fixed("RM-1008")
@pytest.mark.parametrize("option", ["returnKey", "showRecordId"])
def test_a_tailable_find_heeds_return_key_and_show_record_id(
    rust_mongo: Any, mongod: Any, option: str
) -> None:
    """mongod returns an empty key, or each document with its `$recordId`;
    this server returned the documents alone."""
    find = _tailable(filter={"x": 2}, **{option: True})
    want = _on_capped(mongod, lambda db: _later_batch(db, find))
    assert want[0] == "ok", want
    assert _on_capped(rust_mongo, lambda db: _later_batch(db, find)) == want


def _later_batch(db: Any, find: dict) -> tuple:
    def run() -> Any:
        cursor = db.command({**find, "batchSize": 1})["cursor"]
        db.c.insert_many([{"_id": 9, "x": 2}, {"_id": 8, "x": 1}])
        out = [cursor["firstBatch"]]
        while cursor["id"]:
            cursor = db.command({"getMore": cursor["id"], "collection": "c"})["cursor"]
            if not cursor["nextBatch"]:
                db.command({"killCursors": "c", "cursors": [cursor["id"]]})
                break
            out.append(cursor["nextBatch"])
        # Field order too: a dict's `==` ignores it.
        return [[list(d.items()) for d in batch] for batch in out]

    return mongo_answer(run)


@pytest.mark.backlog_fixed("RM-1008")
@pytest.mark.parametrize("option", ["returnKey", "showRecordId"])
def test_a_tailable_getmore_heeds_return_key_and_show_record_id(
    rust_mongo: Any, mongod: Any, option: str
) -> None:
    """The queued remainder and a document inserted after the find are
    shaped as the first batch is; the producer returned them whole."""
    find = _tailable(filter={"x": 2}, projection={"x": 1}, **{option: True})
    want = _on_capped(mongod, lambda db: _later_batch(db, find))
    assert want[0] == "ok", want
    assert _on_capped(rust_mongo, lambda db: _later_batch(db, find)) == want


@pytest.mark.backlog_fixed("RM-1009")
def test_a_tailable_find_is_profiled_with_what_it_examined(rust_mongo: Any, mongod: Any) -> None:
    """mongod's entry counts the keys and documents the scan examined; this
    server's had neither."""
    fields = ["keysExamined", "docsExamined"]
    want = _on_capped(mongod, lambda db: _profiled(db, fields))
    assert want == [[0, 5], [0, 5]]
    assert _on_capped(rust_mongo, lambda db: _profiled(db, fields)) == want
