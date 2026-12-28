"""A `$group` behind a `$project` that only keeps fields, the last stage,
explained as mongod 8.2.11 explains it (RM-071): one SBE plan, a `GROUP`
over the query's projection (a `FETCH`, a collection scan, or a covered
projection), the `$project` no stage of it; compared as the whole
`queryPlanner` and `executionStats`."""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.test_lookup_beside_pushed_stages import explained_over

_IA = [[("a", 1)]]
SHAPES = {
    "fetch": (
        [{"$match": {"a": 3}}, {"$project": {"k": 1, "_id": 0}}, {"$group": {"_id": "$k"}}],
        _IA,
    ),
    "keeps_id": ([{"$match": {"a": 3}}, {"$project": {"a": 1}}, {"$group": {"_id": "$a"}}], _IA),
    "covered": (
        [
            {"$match": {"a": 3}},
            {"$project": {"a": 1, "_id": 0}},
            {"$group": {"_id": "$a", "c": {"$sum": 1}}},
        ],
        _IA,
    ),
    "scan": ([{"$project": {"k": 1}}, {"$group": {"_id": "$k", "c": {"$sum": 1}}}], []),
}


@pytest.mark.backlog_fixed("RM-071")
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("name", list(SHAPES))
def test_a_group_behind_a_field_keeping_project_is_one_sbe_plan(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str, verbosity: str
) -> None:
    pipeline, indexes = SHAPES[name]
    assert explained_over(rust_mongo, pipeline, indexes, verbosity) == explained_over(
        mongod_rs_no_yield, pipeline, indexes, verbosity
    )
