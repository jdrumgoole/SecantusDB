"""Gap tests for RM-1101: aggregates whose line prints no `numInterruptChecks`
where mongod 8.2.11 (a one-member replica set, macOS arm64, time-based yields
off, measured 2026-12-09) prints one: `$sample` 5, `$lookup` 4, `$unionWith` 8,
`$facet` 5 (twelve documents over an index on `x`, `seed`).

An SBE `$group` with stages after it that pass on one document for each
counted mongod's checks since 2026-12-10, its first batch returning every
group (`test_an_sbe_group_then_project_counts_its_interrupt_checks`)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields, seed

_SHAPES = {
    "$sample": [{"$sample": {"size": 3}}],
    "$lookup": [{"$lookup": {"from": "c", "localField": "x", "foreignField": "x", "as": "j"}}],
    "$unionWith": [{"$unionWith": "c"}],
    "$facet": [{"$facet": {"a": [{"$match": {"z": 1}}]}}],
}


def _checks(client: Any, is_mongod: bool, pipeline: list, setup: Any = seed) -> list:
    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, setup, lambda d: list(d.c.aggregate(pipeline)))
    return [
        a.get("numInterruptChecks")
        for _, a in lines
        if next(iter(a.get("command", {})), "") == "aggregate"
    ]


@pytest.mark.backlog("RM-1101")
@pytest.mark.parametrize("label", list(_SHAPES))
def test_an_aggregate_line_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    theirs = _checks(mongod_rs, True, _SHAPES[label])
    assert theirs and all(n is not None for n in theirs), theirs
    assert _checks(rust_mongo, False, _SHAPES[label]) == theirs


def _seed_groups(n: int) -> Any:
    def setup(db: Any) -> None:
        db.c.insert_many([{"_id": i, "x": i, "y": i % 3, "w": i} for i in range(n)])
        db.c.create_index("x")

    return setup


# (documents, pipeline): mongod 8.2.11 (2026-12-10) counts 5, 5, 6, 8, 9, 6.
_GROUPED = {
    "3 groups": (12, [{"$group": {"_id": "$y"}}, {"$project": {"_id": 1}}]),
    "31 groups": (31, [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]),
    "33 groups": (33, [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]),
    "97 groups": (97, [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}]),
    "two stages after": (
        100,
        [{"$group": {"_id": "$w"}}, {"$project": {"_id": 1}}, {"$set": {"q": 1}}],
    ),
    "computed key": (100, [{"$group": {"_id": {"$mod": ["$w", 50]}}}, {"$project": {"_id": 1}}]),
}


@pytest.mark.backlog_fixed("RM-1101")
@pytest.mark.parametrize("label", list(_GROUPED))
def test_an_sbe_group_then_project_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any, label: str
) -> None:
    """An SBE `$group` with stages after it that pass on one document for
    each counted the cursor stage's buffers and each stage's `getNext`s, as
    mongod does, once fixed (it printed no count)."""
    n, pipeline = _GROUPED[label]
    theirs = _checks(mongod_rs, True, pipeline, _seed_groups(n))
    assert theirs and all(c is not None for c in theirs), theirs
    assert _checks(rust_mongo, False, pipeline, _seed_groups(n)) == theirs
