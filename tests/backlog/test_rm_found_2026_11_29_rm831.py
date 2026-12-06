"""Found 2026-11-29 working RM-831: index scans of several intervals that
`count` on a view still explains as the classic engine does."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.test_rm_057_084 import _view_count_over_an_index


@pytest.mark.backlog_fixed("RM-861")
def test_count_on_a_view_over_range_intervals_runs_ixscan_generic(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 runs a `FETCH` over an `IXSCAN` whose intervals are
    not all points (`[MaxKey, 1), (1, MinKey]` over `b_-1`) in SBE, as an
    `ixscan_generic` over the `IndexBounds`; this server kept the classic
    cursor. Fixed 2026-12-06 (tests/mongod_live/test_sbe_fetch_explain.py)."""
    for query in ({"b": {"$ne": 1}}, {"b": {"$nin": [1, 2]}}):
        assert _view_count_over_an_index(rust_mongo, query) == _view_count_over_an_index(
            mongod, query
        )


@pytest.mark.backlog_fixed("RM-862")
def test_count_drops_a_null_in_from_the_fetch_filter(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 plans `count` with `IS_COUNT`: `{b: {$in: [1, null]}}`
    over `b_-1` (not multikey) is answered by the index, so the `FETCH`
    filters on the view's `a` alone; this server kept the `$in` in the
    fetch's filter too. Fixed 2026-12-01."""
    q = {"b": {"$in": [1, None]}}
    assert _view_count_over_an_index(rust_mongo, q) == _view_count_over_an_index(mongod, q)


def _cache_after_explain(client: Any) -> Any:
    db = client["rm831pc"]
    db.drop_collection("c")
    db.drop_collection("v")
    db.c.insert_many([{"a": i, "b": i % 3} for i in range(40)])
    db.c.create_index("a")
    db.c.create_index([("b", -1)])
    db.command("create", "v", viewOn="c", pipeline=[{"$match": {"a": {"$gt": 1}}}])
    db.command("explain", {"count": "v", "query": {"b": 2}}, verbosity="executionStats")
    return [(p.get("isActive"), p.get("works")) for p in db.c.aggregate([{"$planCacheStats": {}}])]


@pytest.mark.backlog_fixed("RM-863")
def test_explain_of_count_on_a_view_writes_no_plan_cache_entry(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 leaves the plan cache empty after an `executionStats`
    explain of `count` on a view (a real `count` caches its plan on both);
    this server cached the plan the explain's trial chose. Fixed
    2026-12-01."""
    assert _cache_after_explain(rust_mongo) == _cache_after_explain(mongod)


def _cache_after_counts(client: Any, runs: int) -> Any:
    db = client["rm1066"]
    db.drop_collection("c")
    db.c.insert_many([{"a": i, "b": i % 3} for i in range(40)])
    db.c.create_index("a")
    db.c.create_index([("b", -1)])
    for _ in range(runs):
        db.command({"count": "c", "query": {"a": {"$gt": 1}, "b": 2}})
    return [(p.get("isActive"), p.get("works")) for p in db.c.aggregate([{"$planCacheStats": {}}])]


@pytest.mark.backlog_fixed("RM-1066")
def test_one_count_leaves_its_entry_inactive(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 leaves a contested `count`'s entry inactive after one
    run and active after two; this server planned each `count` through the
    cache twice, so one run made it active. Found and fixed 2026-12-01
    working RM-863."""
    for runs in (1, 2):
        assert _cache_after_counts(rust_mongo, runs) == _cache_after_counts(mongod, runs)
