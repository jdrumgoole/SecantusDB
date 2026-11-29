"""A `$lookup` on `localField` / `foreignField` that mongod joins by a dynamic
indexed loop, explained as SBE runs it (RM-840).

mongod 8.2 joins by `DynamicIndexedLoopJoin` when the only index leading with
the foreign field has a collation the query lacks and a hash join is not
taken (`allowDiskUse: false`, or a foreign collection past 10,000 documents).
The plan is the indexed loop join's, its seeks under a `branch` that takes
them for a local key set none of whose keys is a string, an object or an
array (`typeMatch` 28), and a `scan` of the foreign collection for any other.
Compared are the whole `queryPlanner`, `executionStats` and classic `stages`
of every reply, as in `test_lookup_nested_loop_join.py`. Measured on 8.2.11,
2026-11-29.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_lookup_indexed_loop_join import _join
from tests.mongod_live.test_lookup_nested_loop_join import explained

_EN = {"collation": {"locale": "en"}}
_INDEX = [([("b", 1)], _EN)]
_NUMBERS = [{"_id": n, "b": n} for n in range(1, 5)]

CASES: dict[str, tuple[list[dict], list[dict] | None, list, list[dict]]] = {
    "seeks_and_scans": (
        [{"_id": 1, "a": 1}, {"_id": 2, "a": "x"}, {"_id": 3, "a": 3}, {"_id": 4, "a": [2, "X"]}],
        [*_NUMBERS, {"_id": 9, "b": "X"}],
        _INDEX,
        [_join()],
    ),
    "seeks_only": ([{"_id": 1, "a": 1}, {"_id": 3, "a": 3}], _NUMBERS, _INDEX, [_join()]),
    "scans_only": (
        [{"_id": 2, "a": "x"}, {"_id": 4, "a": {"q": 1}}],
        _NUMBERS,
        _INDEX,
        [_join()],
    ),
    "arrays_null_and_missing": (
        [{"_id": 1, "a": [1, [2]]}, {"_id": 2}, {"_id": 3, "a": None}],
        [{"_id": 1, "b": [1, 2]}, {"_id": 2, "b": [[2]]}, {"_id": 3}],
        _INDEX,
        [_join()],
    ),
    "nested_foreign_field": (
        [{"_id": 1, "a": 1}, {"_id": 2, "a": "x"}],
        [{"_id": 1, "b": {"c": 1}}, {"_id": 2, "b": [{"c": "X"}]}],
        [([("b.c", 1)], _EN)],
        [_join(foreignField="b.c")],
    ),
}


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("case", list(CASES))
def test_a_dynamic_indexed_loop_join_is_explained_as_mongod_does(
    rust_mongo: Any, mongod_rs_no_yield: Any, case: str, verbosity: str
) -> None:
    c = CASES[case]
    same(
        explained(rust_mongo, case, verbosity, c),
        explained(mongod_rs_no_yield, case, verbosity, c),
    )


def test_a_large_foreign_collection_is_a_dynamic_indexed_loop_join(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    case = (
        [{"_id": 1, "a": 1}, {"_id": 2, "a": "x"}],
        [{"_id": n, "b": n % 7} for n in range(10_001)],
        _INDEX,
        [_join()],
    )
    same(
        explained(rust_mongo, "big", "executionStats", case, {}),
        explained(mongod_rs_no_yield, "big", "executionStats", case, {}),
    )


#: Under a query collation (RM-840's remainder) the plan is the same, its
#: seeks uncollated KeyStrings: the branch only seeks a key set with no
#: string, object or array, which no collation changes. Measured on 8.2.11,
#: 2026-11-29.
_EN2 = {"collation": {"locale": "en", "strength": 2}}
_STRINGS = [*_NUMBERS, {"_id": 9, "b": "X"}, {"_id": 10, "b": "x"}]
_LOCAL = [{"_id": 1, "a": 1}, {"_id": 2, "a": "x"}, {"_id": 4, "a": [2, "X"]}]

COLLATED: dict[str, tuple[list[dict], list[dict] | None, list, list[dict]]] = {
    "over_a_plain_index": (_LOCAL, _STRINGS, [([("b", 1)], {})], [_join()]),
    "over_an_index_collated_otherwise": (
        _LOCAL,
        _STRINGS,
        [([("b", 1)], {"collation": {"locale": "fr"}})],
        [_join()],
    ),
    "seeks_only": ([{"_id": 1, "a": 1}], _STRINGS, [([("b", 1)], {})], [_join()]),
}


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("case", list(COLLATED))
def test_a_dynamic_indexed_loop_join_under_a_query_collation(
    rust_mongo: Any, mongod_rs_no_yield: Any, case: str, verbosity: str
) -> None:
    c = COLLATED[case]
    options = {"allowDiskUse": False, **_EN2}
    theirs = explained(mongod_rs_no_yield, case, verbosity, c, options)
    assert "DynamicIndexedLoopJoin" in theirs
    same(explained(rust_mongo, case, verbosity, c, options), theirs)
