"""A `$lookup` beside other stages, over a collection scan, an index scan and
a covered front, explained as mongod 8.2.11 runs it (RM-827 and the items
split from it).

Each shape is compared as the whole `queryPlanner`, `executionStats` and
classic `stages` of the explain reply, less the clock and with the
collections' UUIDs named, against a one-member replica set whose plan
yielding is off. A gap test collects every shape of its item that still
differs and fails on the list, so it fails until the last one matches.
`tests/mongod_live/test_lookup_pushed_matrix.py` holds the shapes that
already match, one test each.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.test_lookup_beside_pushed_stages import explained_over
from tests.mongod_live.test_lookup_pushed_matrix import (
    CASES,
    COVERED_DROPPED,
    GROUP_FRONTS,
    GROUP_OPEN,
    RM_827,
)


def differing(ours: Any, theirs: Any, names: list[str]) -> list[str]:
    out = []
    for name in names:
        pipeline, indexes = CASES[name]
        for verbosity in ("queryPlanner", "executionStats"):
            if explained_over(ours, pipeline, indexes, verbosity) != explained_over(
                theirs, pipeline, indexes, verbosity
            ):
                out.append(f"{name}:{verbosity}")
    return out


@pytest.mark.backlog("RM-827")
def test_a_lookup_beside_the_shapes_rm_827_names_is_explained_as_mongod_does(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    assert differing(rust_mongo, mongod_rs_no_yield, RM_827) == []


@pytest.mark.backlog_fixed("RM-10084")
def test_a_group_beside_a_lookup_over_an_index_front_is_explained_as_mongod_does(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    assert differing(rust_mongo, mongod_rs_no_yield, GROUP_OPEN) == []


@pytest.mark.backlog_fixed("RM-10084")
def test_a_group_beside_a_lookup_over_an_index_front_is_one_sbe_plan(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    assert differing(rust_mongo, mongod_rs_no_yield, GROUP_FRONTS) == []


@pytest.mark.backlog_fixed("RM-10085")
def test_a_group_after_a_lookup_on_a_field_a_covered_projection_drops(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    assert differing(rust_mongo, mongod_rs_no_yield, COVERED_DROPPED) == []
