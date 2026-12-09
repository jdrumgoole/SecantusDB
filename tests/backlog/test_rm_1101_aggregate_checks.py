"""Gap tests for RM-1101: aggregates whose line prints no `numInterruptChecks`
where mongod 8.2.11 (a one-member replica set, macOS arm64, time-based yields
off, measured 2026-12-09) prints one: `$sample` 5, `$lookup` 4, `$unionWith` 8,
`$facet` 5, an SBE `$group` before a `$project` 5 (twelve documents over an
index on `x`, `seed`)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields, seed

_SHAPES = {
    "$sample": [{"$sample": {"size": 3}}],
    "$lookup": [{"$lookup": {"from": "c", "localField": "x", "foreignField": "x", "as": "j"}}],
    "$unionWith": [{"$unionWith": "c"}],
    "$facet": [{"$facet": {"a": [{"$match": {"z": 1}}]}}],
    "$group then $project": [{"$group": {"_id": "$y"}}, {"$project": {"_id": 1}}],
}


def _checks(client: Any, is_mongod: bool, pipeline: list) -> list:
    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, seed, lambda d: list(d.c.aggregate(pipeline)))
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
