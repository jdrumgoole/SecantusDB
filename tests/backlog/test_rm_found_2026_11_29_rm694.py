"""Gap tests found while working RM-694 (2026-11-29): a query of two `$or`
clauses, where the Rust MongoDB server plans differently from mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on
from tests.backlog.test_rm_found_2026_11_08_rm341 import _entries

TWO_ORS = {"$and": [{"$or": [{"a": 3}, {"b": 5}]}, {"$or": [{"c": 1}, {"c": {"$gt": 5}}]}]}


def _scans(stage: Any) -> list:
    if not isinstance(stage, dict):
        return []
    if stage.get("stage") == "IXSCAN":
        return [stage["indexName"]]
    out = []
    for child in [stage.get("inputStage"), *stage.get("inputStages", [])]:
        out += _scans(child)
    return out


@pytest.mark.backlog("RM-894")
def test_two_ors_cache_mongods_plan_over_compound_indexes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 caches `OR(a_1, b_1)` under a FETCH filtering the second
    `$or` for TWO_ORS over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1`; this server
    caches an `OR` of `OR`s over the compound indexes, the second `$or` pushed
    into each branch."""
    indexes = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]

    def plans(client: Any) -> list:
        entries = _entries(client, indexes, lambda col: col.find(TWO_ORS))
        return [_scans(e.get("cachedPlan")) for e in entries]

    assert plans(mongod) == [["a_1", "b_1"]]
    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog("RM-894")
def test_two_ors_over_single_field_indexes_are_cached(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 caches an entry for TWO_ORS over `a_1`, `b_1` and `c_1`
    (`OR(a_1, b_1)`, sized 5188 on macOS arm64); this server caches none."""

    def plans(client: Any) -> list:
        entries = _entries(client, ["a", "b", "c"], lambda col: col.find(TWO_ORS))
        return [_scans(e.get("cachedPlan")) for e in entries]

    assert plans(mongod) == [["a_1", "b_1"]]
    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog("RM-894")
def test_two_ors_entry_reports_mongods_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 sizes TWO_ORS's entry over `a_1`, `b_1`, `a_1_c_1` and
    `b_1_c_1` at 9682 on macOS arm64; this server leaves the field out of
    the entry it caches."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    indexes = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]

    def sizes(client: Any) -> list:
        entries = _entries(client, indexes, lambda col: col.find(TWO_ORS))
        return [e.get("estimatedSizeBytes") for e in entries]

    assert sizes(mongod) == [9682]
    assert sizes(rust_mongo) == sizes(mongod)
