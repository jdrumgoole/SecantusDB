"""`explain` neither writes the plan cache nor runs its active plan
(`shouldCacheQuery`), whichever command it explains (RM-863)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "live_explain_plan_cache"
QUERY = {"a": {"$gt": 1}, "b": 2}
COUNT = {"$count": "n"}

COMMANDS: dict[str, dict] = {
    "find": {"find": "c", "filter": QUERY},
    "find sorted": {"find": "c", "filter": QUERY, "sort": {"a": 1}},
    "find $or": {"find": "c", "filter": {"$or": [QUERY, {"a": 3, "b": 0}]}},
    "count": {"count": "c", "query": QUERY},
    "count view": {"count": "v", "query": {"b": 2}},
    "distinct": {"distinct": "c", "key": "x", "query": QUERY},
    "aggregate": {"aggregate": "c", "pipeline": [{"$match": QUERY}], "cursor": {}},
    "aggregate count": {"aggregate": "c", "pipeline": [{"$match": QUERY}, COUNT], "cursor": {}},
    "aggregate group": {
        "aggregate": "c",
        "pipeline": [{"$match": QUERY}, {"$group": {"_id": "$x"}}],
        "cursor": {},
    },
    "aggregate replaceRoot": {
        "aggregate": "c",
        "pipeline": [{"$match": QUERY}, {"$replaceRoot": {"newRoot": {"x": "$x"}}}],
        "cursor": {},
    },
    "update": {"update": "c", "updates": [{"q": QUERY, "u": {"$set": {"x": 1}}, "multi": True}]},
    "delete": {"delete": "c", "deletes": [{"q": QUERY, "limit": 0}]},
    "findAndModify": {"findAndModify": "c", "query": QUERY, "update": {"$set": {"x": 1}}},
}
# Not the writes, which change what they match; nor `distinct`, which does not
# use the plan cache here yet (open as RM-967), so it has no entry to keep.
READS = [n for n in COMMANDS if n not in ("update", "delete", "findAndModify", "distinct")]


def _setup(client: Any) -> Any:
    client.drop_database(DB)
    db = client[DB]
    db.c.insert_many([{"a": i, "b": i % 3, "x": i % 4} for i in range(40)])
    db.c.create_index("a")
    db.c.create_index([("b", -1)])
    db.command("create", "v", viewOn="c", pipeline=[{"$match": {"a": {"$gt": 1}}}])
    return db


def _entries(db: Any) -> list:
    stats = db.c.aggregate([{"$planCacheStats": {}}])
    return sorted(
        [p["planCacheKey"], p["isActive"], str(p["works"]), str(p["timeOfCreation"])] for p in stats
    )


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("name", COMMANDS)
def test_explain_writes_no_entry(rust_mongo: Any, mongod: Any, name: str, verbosity: str) -> None:
    def run(client: Any) -> list:
        db = _setup(client)
        for _ in range(2):
            db.command("explain", COMMANDS[name], verbosity=verbosity)
        return _entries(db)

    ours, theirs = run(rust_mongo), run(mongod)
    assert theirs == []
    same(ours, theirs)


@pytest.mark.parametrize("runs", [1, 2])
@pytest.mark.parametrize("name", READS)
def test_explain_leaves_an_entry_as_it_was(
    rust_mongo: Any, mongod: Any, name: str, runs: int
) -> None:
    """One run leaves an inactive entry, two an active one; an explain
    after them changes neither."""

    def run(client: Any) -> list:
        db = _setup(client)
        for _ in range(runs):
            db.command(COMMANDS[name])
        before = _entries(db)
        for _ in range(2):
            db.command("explain", COMMANDS[name], verbosity="executionStats")
        assert _entries(db) == before
        return [e[:3] for e in before]

    same(run(rust_mongo), run(mongod))
