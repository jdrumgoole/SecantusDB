"""Gaps found 2026-12-18 working RM-543: `find` shapes mongod 8.2.11 runs in
SBE under a `queryFramework: "sbe"` setting that this server still explains
in the classic shape. Each is measured against a one-member mongod 8.2.11
replica set on macOS arm64; a shape whose slot numbering mongod gives by
platform is not here (RM-543 keeps it declined)."""

from __future__ import annotations

import re
from typing import Any

import pytest

from tests.backlog.test_rm_found_2026_11_10_rm418 import _explained, _untimed

_WIDE = [{"x": i, "y": i % 2, "z": i % 3, "d": {"e": i, "f": i % 2}} for i in range(8)]


def _find(**fields: Any) -> dict:
    return {"find": "a", **fields}


def _plan(client: Any, cmd: dict, index: list, docs: list = _WIDE) -> Any:
    """The plan and its run when the query ran in SBE, else the word
    `classic` and its winning plan: a gap fails by this assertion."""
    e = _explained(
        client, cmd, {"queryFramework": "sbe"}, index, verbosity="executionStats", docs=docs
    )
    wp = e["queryPlanner"]["winningPlan"]
    if "slotBasedPlan" not in wp:
        return ("classic", wp)
    sbp = {k: re.sub(r'@"[0-9a-f-]{36}"', '@"uuid"', v) for k, v in wp["slotBasedPlan"].items()}
    stats = e["executionStats"]
    stats.pop("executionTimeMillis", None)
    return e["explainVersion"], wp["queryPlan"], sbp, _untimed(stats)


def _same(rust: Any, mongod: Any, shapes: list) -> None:
    """Each shape is `(command, index)` or `(command, index, documents)`."""
    for cmd, index, *docs in shapes:
        docs = docs[0] if docs else _WIDE
        assert _plan(rust, cmd, index, docs) == _plan(mongod, cmd, index, docs), cmd


_XY = [("x", 1), ("y", 1)]
_XYZ = [("x", 1), ("y", 1), ("z", -1)]


@pytest.mark.backlog_fixed("RM-10074")
def test_sort_of_keys_below_a_fetch(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    _same(
        rust_mongo,
        mongod_rs_no_yield,
        [
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}, limit=2), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"z": 1}), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": -1}), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}, skip=2), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"z": 1, "_id": 0}), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"y": 1}), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"z": 0}), _XY),
            (_find(filter={"x": {"$gt": 1}, "z": 1}, sort={"y": 1}), _XY),
            (_find(filter={"x": {"$gt": 1}}, sort={"y": 1, "z": -1}), _XYZ),
            (_find(filter={"x": {"$gt": 1}}, sort={"z": -1}), _XYZ),
            (_find(filter={"x": {"$in": [2, 4, 6]}}, sort={"z": 1}), _XYZ),
            (_find(filter={"x": {"$ne": 3}}, sort={"y": 1}), _XYZ),
        ],
    )


@pytest.mark.backlog_fixed("RM-10075")
def test_two_sort_keys_under_one_root(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    _same(
        rust_mongo,
        mongod_rs_no_yield,
        [
            (_find(sort={"d.e": 1, "d.f": 1}), []),
            (_find(sort={"d.e": -1, "d.f": 1}), []),
            (_find(filter={"x": {"$gt": 1}}, sort={"d.e": 1, "d.f": -1}), []),
            (_find(sort={"d.e": 1, "d.f": 1}, limit=3), []),
            (_find(sort={"d.e": 1, "d.f": 1}, skip=3), []),
            (_find(sort={"d.e": 1, "d.f": 1}, projection={"x": 1}), []),
            (_find(sort={"d.e": 1, "d.f": 1, "x": 1}), []),
            (_find(sort={"d.e": 1, "d.f": -1}, projection={"x": 1, "_id": 0}), []),
            (_find(sort={"d.e": 1, "d.f": -1}, projection={"d": 1}), []),
            (_find(sort={"d.e": 1, "d.f": -1}, projection={"d": 1}, limit=2), []),
            (_find(sort={"d.e": 1, "d.f": -1}, projection={"x": 0}), []),
            (_find(filter={"x": {"$gt": 1}}, sort={"d.e": 1, "d.f": -1}, limit=2), []),
            (_find(sort={"d.e": 1, "d.f": 1, "x": -1}, limit=2), []),
            (_find(sort={"x": 1, "d.e": 1, "d.f": 1}), []),
        ],
    )


_ARRAYS = [{"x": 1, "d": {"e": [1, 2], "f": [3, 4]}}]


@pytest.mark.backlog_fixed("RM-10075")
def test_parallel_arrays_under_a_generated_sort_key_fail_as_mongod_fails(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    """`generateSortKey` raises the key generator's 171, the cheap key under
    a limit the sort's own 2; a numeric path component keeps the query
    classic (`isSortSbeCompatible`)."""
    keys = {"d.e": 1, "d.f": -1}
    _same(
        rust_mongo,
        mongod_rs_no_yield,
        [
            (_find(sort=keys), [], _ARRAYS),
            (_find(sort=keys, limit=2), [], _ARRAYS),
            (_find(filter={"x": {"$gt": 0}}, sort=keys, projection={"d": 1}), [], _ARRAYS),
            (_find(sort=keys), [], [{"x": 1, "d": [{"e": 1, "f": 2}, {"e": 3, "f": 4}]}]),
            (_find(sort={"d.0": 1}), [], [{"x": 1, "d": [{"0": 5, "e": 1}]}]),
            (_find(sort={"d.0": 1, "d.e": 1}), [], [{"x": 1, "d": [{"0": 5, "e": 1}]}]),
        ],
    )


@pytest.mark.backlog_fixed("RM-10076")
def test_covered_and_sorted_projections_of_paths(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    _same(
        rust_mongo,
        mongod_rs_no_yield,
        [
            (
                _find(filter={"d.e": {"$gt": 2}}, projection={"_id": 0, "d.e": 1}),
                [("d.e", 1)],
            ),
            (_find(filter={"d.e": 2}, projection={"_id": 0, "d.e": 1}), [("d.e", 1)]),
            (
                _find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "x": 1, "d.e": 1}),
                [("x", 1), ("d.e", 1)],
            ),
            (_find(sort={"d.e": 1}, projection={"d.e": 1}), []),
            (_find(sort={"y": 1}, projection={"_id": 0, "d.e": 1}), []),
            (_find(sort={"y": 1}, projection={"_id": 0, "d.e": 1, "d.f": 1}), []),
            (
                _find(filter={"x": {"$gt": 1}}, projection={"_id": 0, "d.f": 1, "x": 1, "d.e": 1}),
                [("x", 1), ("d.e", 1), ("d.f", 1)],
            ),
            (
                _find(filter={"d.e": {"$gt": 1}}, projection={"_id": 0, "d.e": 1}, skip=1, limit=2),
                [("d.e", 1)],
            ),
            (_find(sort={"d.e": 1}, projection={"d.e": 1}, limit=2), []),
            (_find(sort={"y": 1}, projection={"d.e": 1, "y": 1}), []),
            (_find(sort={"y": 1}, projection={"d.e": 1, "y": 1}, limit=2), []),
            (_find(sort={"d.e": 1}, projection={"d.e": 1, "d.f": 1}), []),
            (_find(sort={"d.e": 1}, projection={"d.e": 1, "x": 1}), []),
            (_find(filter={"x": {"$gt": 1}}, sort={"d.e": 1}, projection={"d.e": 1}), []),
            (_find(sort={"d.e": -1}, projection={"d.e": 1}, skip=2), []),
            (_find(sort={"d": 1}, projection={"d.e": 1}), []),
            (_find(sort={"x": 1, "d.e": 1}, projection={"d.e": 1, "x": 1}), []),
        ],
    )


@pytest.mark.backlog_fixed("RM-10077")
def test_a_sort_on_a_computed_field(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    _same(
        rust_mongo,
        mongod_rs_no_yield,
        [
            (
                _find(
                    filter={"x": {"$gt": 1}},
                    sort={"w": 1},
                    projection={"w": {"$add": ["$x", 1]}},
                ),
                _XY,
            ),
            (
                _find(
                    filter={"x": {"$gt": 1}},
                    sort={"w": -1},
                    projection={"w": {"$add": ["$x", 1]}},
                    limit=2,
                ),
                _XY,
            ),
            (
                _find(
                    filter={"x": {"$gt": 1}},
                    sort={"w": 1},
                    projection={"w": {"$add": ["$x", 1]}},
                    skip=1,
                ),
                _XY,
            ),
            (_find(sort={"w": 1}, projection={"w": {"$add": ["$x", 1]}}), []),
            (_find(sort={"w": 1}, projection={"w": "$x"}), []),
            (_find(sort={"w": 1}, projection={"w": {"$add": ["$x", 1]}, "y": 1}), []),
            (_find(sort={"y": 1}, projection={"y": 1, "w": {"$add": ["$x", 1]}}), []),
            (_find(sort={"x": 1}, projection={"w": {"$add": ["$x", 1]}}), []),
            (_find(sort={"y": 1}, projection={"w": "$y", "_id": 0}), []),
            (_find(sort={"w": 1}, projection={"_id": 0, "w": {"$multiply": ["$x", 2]}}), []),
            (
                _find(
                    filter={"x": {"$gt": 1}}, sort={"y": 1}, projection={"w": {"$add": ["$z", 1]}}
                ),
                _XY,
            ),
        ],
    )


@pytest.mark.backlog_fixed("RM-10078")
def test_a_key_filter_on_an_unread_field(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    _same(
        rust_mongo,
        mongod_rs_no_yield,
        [
            (
                _find(
                    filter={"x": {"$gt": 1}, "y": {"$mod": [2, 0]}},
                    projection={"_id": 0, "x": 1},
                ),
                _XY,
            ),
            (
                _find(
                    filter={"x": {"$gt": 1}, "y": {"$mod": [2, 0]}},
                    projection={"_id": 0, "x": 1, "y": 1},
                ),
                _XY,
            ),
        ],
    )


_STRINGS = [{"x": i, "y": str(i % 3) + "ab"} for i in range(8)]


@pytest.mark.backlog_fixed("RM-10079")
def test_a_regex_without_a_prefix_over_an_index(rust_mongo: Any, mongod_rs_no_yield: Any) -> None:
    covered = {"_id": 0, "x": 1, "y": 1}
    for regex in ({"$regex": "b$"}, {"$regex": "^"}, {"$regex": "^1", "$options": "i"}):
        cmd = _find(filter={"x": {"$gt": 1}, "y": regex}, projection=covered)
        assert _plan(rust_mongo, cmd, _XY, _STRINGS) == _plan(
            mongod_rs_no_yield, cmd, _XY, _STRINGS
        ), cmd


@pytest.mark.backlog_fixed("RM-10080")
def test_a_bounds_string_is_written_as_bson_element_to_string_writes_it(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    def bounds(client: Any, value: Any) -> Any:
        e = _explained(
            client,
            {"find": "a", "filter": {"y": value}},
            None,
            [("y", 1)],
            docs=[{"y": "a"}],
        )
        return e["queryPlanner"]["winningPlan"]["inputStage"]["indexBounds"]

    for value in ('a"b', "a\\b", "a\nb", "x" * 159, "x" * 160, "x" * 400, ['a"b']):
        assert bounds(rust_mongo, value) == bounds(mongod_rs_no_yield, value), value
