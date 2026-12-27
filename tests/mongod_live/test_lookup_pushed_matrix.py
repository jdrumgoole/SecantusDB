"""A `$lookup` beside one other stage, in either order, over a collection
scan, an index scan and a covered front, explained as mongod 8.2.11 does
(RM-827).

Each pipeline is a front (what reads the local collection), one other stage
placed before the join, after it, or both sides of it, and the join. Every
one is compared as the whole `queryPlanner`, `executionStats` and classic
`stages` of the explain reply, less the clock and with each collection's UUID
named by the collection, against a mongod whose plan yielding is off.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_lookup_beside_pushed_stages import explained_over
from tests.mongod_live.test_lookup_indexed_loop_join import _join

# front name -> (stages that read the local collection, local indexes)
FRONTS: dict[str, tuple[list[dict], list]] = {
    "scan": ([], []),
    "ixscan": ([{"$match": {"a": 3}}], [[("a", 1)]]),
    "ixrange": ([{"$match": {"a": {"$gte": 2}}}], [[("a", 1)]]),
    "covered": ([{"$match": {"a": 3}}, {"$project": {"a": 1, "_id": 0}}], [[("a", 1)]]),
}

# other stages: name -> stage
OTHERS: dict[str, dict] = {
    "project_incl": {"$project": {"a": 1, "k": 1}},
    "project_excl": {"$project": {"s": 0}},
    "project_id_only": {"$project": {"a": 1}},
    "addfields": {"$addFields": {"q": {"$add": ["$a", 1]}}},
    "set_const": {"$set": {"q": 1}},
    "group_k": {"$group": {"_id": "$k", "c": {"$sum": 1}}},
    "group_a": {"$group": {"_id": "$a", "c": {"$sum": 1}}},
    "group_all": {"$group": {"_id": None, "c": {"$sum": 1}}},
    "sort_k": {"$sort": {"k": 1}},
    "sort_a": {"$sort": {"a": 1}},
    "sort_id": {"$sort": {"_id": -1}},
    "limit": {"$limit": 5},
    "skip": {"$skip": 3},
    "unwind_a": {"$unwind": "$a"},
    "unwind_s": {"$unwind": "$s"},
}

L = _join()
CASES: dict[str, tuple[list[dict], list]] = {}
for fname, (front, idx) in FRONTS.items():
    for oname, other in OTHERS.items():
        CASES[f"{fname}__{oname}_before"] = ([*front, other, L], idx)
        CASES[f"{fname}__{oname}_after"] = ([*front, L, other], idx)
        CASES[f"{fname}__{oname}_both"] = ([*front, other, L, other], idx)


#: Shapes RM-827 names as still classic: name -> (pipeline, local indexes).
NAMED: dict[str, tuple[list[dict], list]] = {
    "sort_as_limit": ([L, {"$sort": {"z": 1}}, {"$limit": 3}], []),
    "sort_behind_addfields": ([L, {"$addFields": {"q": 1}}, {"$sort": {"z": 1}}], []),
    "sort_behind_front_sort": ([{"$sort": {"k": 1}}, L, {"$sort": {"z": 1}}], []),
    "sort_as_then_sort": ([L, {"$sort": {"z": 1}}, {"$sort": {"k": 1}}], []),
    "fetch_sort_skip_limit": (
        [{"$match": {"a": 3}}, {"$sort": {"k": 1}}, {"$skip": 2}, {"$limit": 3}, L],
        [[("a", 1)]],
    ),
    "project_path_behind_sort": ([{"$sort": {"k": 1}}, {"$project": {"n.m": 1}}, L], []),
    "covered_skip": (
        [{"$match": {"a": 3}}, {"$project": {"a": 1, "_id": 0}}, {"$skip": 1}, L],
        [[("a", 1)]],
    ),
    "covered_limit_after": (
        [{"$match": {"a": 3}}, {"$project": {"a": 1, "_id": 0}}, L, {"$limit": 2}],
        [[("a", 1)]],
    ),
    "covered_group_after": (
        [{"$match": {"a": 3}}, {"$project": {"a": 1, "_id": 0}}, L, {"$group": {"_id": "$a"}}],
        [[("a", 1)]],
    ),
    "group_after_fetch_sort": (
        [{"$match": {"a": 3}}, {"$sort": {"k": 1}}, L, {"$group": {"_id": "$k"}}],
        [[("a", 1)]],
    ),
    "group_of_expressions_in_front": (
        [{"$group": {"_id": "$k", "s": {"$sum": {"$add": ["$a", 1]}}}}, _join(localField="_id")],
        [],
    ),
    "group_after_sort_after_join": (
        [L, {"$sort": {"k": 1}}, {"$group": {"_id": "$k", "c": {"$sum": 1}}}],
        [],
    ),
    "group_join_group": (
        [
            {"$group": {"_id": "$k", "c": {"$sum": 1}}},
            _join(localField="_id"),
            {"$group": {"_id": "$c"}},
        ],
        [],
    ),
}
for _n, _v in NAMED.items():
    CASES[f"named__{_n}"] = _v


#: The shapes still open, each named by the gap test of its item in
#: `tests/backlog/test_rm_827_lookup_shapes.py`; a fix moves its names out.
RM_827 = [
    "named__sort_as_limit",
    "named__sort_behind_addfields",
    "named__sort_behind_front_sort",
    "named__fetch_sort_skip_limit",
    "named__project_path_behind_sort",
    "named__covered_skip",
    "named__covered_limit_after",
    "named__group_after_fetch_sort",
    "named__group_of_expressions_in_front",
    "named__group_after_sort_after_join",
    *(f"covered__{s}_{w}" for s in ("limit", "skip") for w in ("before", "after", "both")),
]
GROUP_FRONTS = [
    "named__group_join_group",
    *(
        f"{front}__group_{g}_{w}"
        for front in ("ixscan", "ixrange", "covered")
        for g in ("k", "a", "all")
        for w in ("before", "both")
    ),
    *(f"scan__group_{g}_both" for g in ("k", "a", "all")),
]
#: Fixed (RM-10085); kept to name the shape its regression test runs.
COVERED_DROPPED = ["covered__group_k_after"]


OPEN = {*RM_827, *GROUP_FRONTS}


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
@pytest.mark.parametrize("name", [n for n in CASES if n not in OPEN])
def test_a_lookup_beside_one_other_stage(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str, verbosity: str
) -> None:
    pipeline, idx = CASES[name]
    same(
        explained_over(rust_mongo, pipeline, idx, verbosity),
        explained_over(mongod_rs_no_yield, pipeline, idx, verbosity),
    )
