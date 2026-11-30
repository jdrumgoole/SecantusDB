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
from bson import Decimal128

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


#: Over a hashed index (RM-840's last case) the seeks are of `shardHash` of
#: each value, under the same branch. Measured on 8.2.11, 2026-11-30.
_MIXED = [
    {"_id": 1, "a": 1},
    {"_id": 2, "a": "x"},
    {"_id": 3},
    {"_id": 4, "a": [2, 3]},
    {"_id": 5, "a": [2, "X"]},
    {"_id": 6, "a": {"q": 1}},
    {"_id": 7, "a": 2.5},
    {"_id": 8, "a": 77},
]
_HASHABLE = [*_STRINGS, {"_id": 11}, {"_id": 12, "b": None}, {"_id": 13, "b": 2.25}]
_DECIMALS = [
    {"_id": 1, "a": Decimal128("1")},
    {"_id": 2, "a": Decimal128("0.1")},
    {"_id": 3, "a": [Decimal128("2"), 3]},
    {"_id": 4, "a": Decimal128("NaN")},
    {"_id": 5, "a": Decimal128("1E+6000")},
    {"_id": 6, "a": Decimal128("1E-6000")},
    {"_id": 7, "a": "x"},
]
_DECIMAL_FOREIGN = [
    *_NUMBERS,
    {"_id": 9, "b": Decimal128("0.1")},
    {"_id": 10, "b": 0.1},
    {"_id": 11, "b": Decimal128("NaN")},
    {"_id": 12, "b": Decimal128("1E+6000")},
]
_HASHED = [([("b", "hashed")], _EN)]

HASHED: dict[str, tuple[list[dict], list[dict] | None, list, list[dict]]] = {
    "seeks_and_scans": (_MIXED, _HASHABLE, _HASHED, [_join()]),
    "seeks_only": ([{"_id": 1, "a": 1}, {"_id": 2}], _HASHABLE, _HASHED, [_join()]),
    "scans_only": ([{"_id": 1, "a": "x"}], _HASHABLE, _HASHED, [_join()]),
    "empty_foreign_collection": (_MIXED, [], _HASHED, [_join()]),
    "nested_foreign_field": (
        _MIXED,
        [{"_id": 1, "b": {"c": 1}}, {"_id": 2, "b": {"c": "x"}}],
        [([("b.c", "hashed")], _EN)],
        [_join(foreignField="b.c")],
    ),
    "compound_hashed_first": (
        _MIXED,
        _HASHABLE,
        [([("b", "hashed"), ("x", 1)], _EN)],
        [_join()],
    ),
    "compound_hashed_second": (
        _MIXED,
        _HASHABLE,
        [([("b", 1), ("x", "hashed")], _EN)],
        [_join()],
    ),
    "two_joins": (_MIXED, _HASHABLE, _HASHED, [_join(), _join(**{"as": "y"})]),
    "decimals": (_DECIMALS, _DECIMAL_FOREIGN, _HASHED, [_join()]),
    "decimals_over_a_btree_index": (_DECIMALS, _DECIMAL_FOREIGN, _INDEX, [_join()]),
}


@pytest.mark.parametrize("query_collation", [None, "fr"])
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("case", list(HASHED))
def test_a_dynamic_indexed_loop_join_over_a_hashed_index_or_decimal_keys(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
    case: str,
    verbosity: str,
    query_collation: str | None,
) -> None:
    c = HASHED[case]
    options: dict[str, Any] = {"allowDiskUse": False}
    if query_collation:
        options["collation"] = {"locale": query_collation}
    theirs = explained(mongod_rs_no_yield, case, verbosity, c, options)
    assert "DynamicIndexedLoopJoin" in theirs
    same(explained(rust_mongo, case, verbosity, c, options), theirs)


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("case", ["seeks_and_scans", "compound_hashed_first", "decimals"])
def test_an_indexed_loop_join_over_a_hashed_index_of_the_query_collation(
    rust_mongo: Any, mongod_rs_no_yield: Any, case: str, verbosity: str
) -> None:
    """The indexed loop join builds its seeks as the dynamic one does: under
    a collation, `shardHash` of `collComparisonKey`."""
    c = HASHED[case]
    options = {"allowDiskUse": False, **_EN}
    theirs = explained(mongod_rs_no_yield, case, verbosity, c, options)
    assert '"IndexedLoopJoin' in theirs.replace("\\", "")
    same(explained(rust_mongo, case, verbosity, c, options), theirs)
