"""A `$lookup` beside the stages mongod pushes into SBE with it, and the
query shapes it is built over, explained as mongod 8.2.11 runs them (RM-827).

What is measured here, on a collection of forty documents and a foreign one
of twenty, each shape compared as the whole `queryPlanner`, `executionStats`
and classic `stages` of the reply, less the clock and with each collection's
UUID named by the collection, at every verbosity, against a mongod whose
time-based plan yielding is off:

- a classic `$sort` behind the join, on the joined array or on a path in it
  (a sort that reads no joined field moves ahead of the join), with the
  `$skip`, `$match`, `$addFields`, `$unset` and `$group` that follow it, or a
  `$project` of fields that follow it (the scan is projected to the fields
  they read and the join's local field); the `$sort`'s
  `totalDataSizeSortedBytesEstimate` counts the documents SBE built, each
  `makeObj` of the record and the joined array, as `Document`s that are all
  cached (285 bytes for `{_id, a, z: []}`, and 141 more for each joined
  `{_id, b}`);
- a `$replaceRoot` / `$replaceWith` behind the join, which reads only the
  joined field, so the scan is projected to the local field;
- a `$group` then a `$sort` on the groups: the `$sort` is classic behind the
  `$cursor` holding the group and the join;
- an `$in` of 1,100 points, whose `ixscan_generic` prints the first 160
  characters of its bounds and `"...`;
- a projection an index covers, in front of the join (`PROJECTION_COVERED`
  under the `EQ_LOOKUP`);
- a blocking `SORT` over a `FETCH` of an index scan in front of the join;
- a `$group` of `$$ROOT` in front of the join.

Declined (the join is still a classic stage, as before): a `$sort` on the
joined array under a `$limit` (mongod's top-k sorter counts its bytes after
comparing the keys, 128 bytes more for each key document kept), a `$sort`
behind another classic stage or behind a `$sort` in front, a covered
projection with a skip, a limit or a stage after the join, a `$group` after
a blocking sort over a fetch, a `$group` of expressions in front. Measured on
8.2.11, 2026-12-17.
"""

from __future__ import annotations

import json
import re
from typing import Any

import pytest
from bson import json_util

from tests.backlog.conftest import only_on
from tests.mongod_live.conftest import same
from tests.mongod_live.test_lookup_indexed_loop_join import _join, _normal

_DB = "lookup_beside_pushed_stages"
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_LOCAL = [
    {"_id": i, "a": i % 7, "k": i % 3, "s": f"s{i % 5}", "n": {"m": i % 4}} for i in range(1, 41)
]
_FOREIGN = [{"_id": i, "b": i % 5, "x": i} for i in range(1, 21)]

#: name -> (pipeline, indexes on the local collection, indexes on the foreign)
CASES: dict[str, tuple[list[dict], list, list]] = {}


def L(**over: Any) -> dict:
    return _join(**over)


def case(name: str, pipeline: list[dict], idx_local: Any = (), idx_foreign: Any = ()) -> None:
    CASES[name] = (pipeline, list(idx_local), list(idx_foreign))


case("sort_reads_as", [L(), {"$sort": {"z": 1}}])
case("sort_local_then_lookup", [{"$sort": {"k": 1}}, L()])
case("lookup_then_sort_local", [L(), {"$sort": {"k": 1}}])
case("lookup_sort_limit", [L(), {"$sort": {"k": 1}}, {"$limit": 3}])
case("many_points", [{"$match": {"a": {"$in": list(range(1100))}}}, L()], idx_local=[[("a", 1)]])
case(
    "covered_front",
    [{"$match": {"a": 3}}, {"$project": {"a": 1, "_id": 0}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "blocking_sort_over_fetch",
    [{"$match": {"a": 3}}, {"$sort": {"k": 1}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "range_before_bounded",
    [{"$match": {"a": {"$gt": 1}, "k": 1}}, L()],
    idx_local=[[("a", 1), ("k", 1)]],
)
case("group_read_root", [{"$group": {"_id": "$k", "r": {"$push": "$$ROOT"}}}, L(localField="_id")])
case("project_after_as", [L(), {"$project": {"z": 1}}])
case("addfields_after", [L(), {"$addFields": {"q": {"$size": "$z"}}}])
case("replace_root_after", [L(), {"$replaceRoot": {"newRoot": {"w": "$z"}}}])
case("replace_with_after", [L(), {"$replaceWith": {"w": "$z", "k": "$k"}}])
case("sort_then_group", [L(), {"$group": {"_id": "$k", "c": {"$sum": 1}}}, {"$sort": {"_id": 1}}])
case("skip_limit_after", [L(), {"$skip": 2}, {"$limit": 5}])
case("match_after_on_local", [L(), {"$match": {"k": 1}}])
case("count_after", [L(), {"$count": "n"}])
case("sort_on_index_then_lookup", [{"$sort": {"a": 1}}, L()], idx_local=[[("a", 1)]])
case(
    "match_sort_index",
    [{"$match": {"a": 2}}, {"$sort": {"k": 1}}, L()],
    idx_local=[[("a", 1), ("k", 1)]],
)
case("limit_sort_lookup", [{"$sort": {"k": 1}}, {"$limit": 4}, L()])
case("sort_as_dotted", [L(), {"$sort": {"z.x": 1}}])
case("sort_as_and_local", [L(), {"$sort": {"z": 1, "k": -1}}])
case("sort_as_then_addfields", [L(), {"$sort": {"z": 1}}, {"$addFields": {"q": 1}}])
case("sort_as_then_match", [L(), {"$sort": {"z": 1}}, {"$match": {"k": 1}}])
case("two_joins_sort_as", [L(), L(**{"as": "y"}), {"$sort": {"y": 1}}])
case("match_sort_as", [{"$match": {"k": 1}}, L(), {"$sort": {"z": 1}}])
case("sort_as_project_excl", [L(), {"$sort": {"z": 1}}, {"$project": {"s": 0}}])
case("sort_as_project_incl", [L(), {"$sort": {"z": 1}}, {"$project": {"s": 1}}])
case("sort_as_then_group", [L(), {"$sort": {"z": 1}}, {"$group": {"_id": "$k"}}])
case("sort_as_unset", [L(), {"$sort": {"z": 1}}, {"$unset": "n"}])
case("sort_as_desc", [L(), {"$sort": {"z": -1}}])
case(
    "covered_deps_project_after",
    [{"$match": {"a": 3}}, L(), {"$project": {"a": 1, "z": 1, "_id": 0}}],
    idx_local=[[("a", 1)]],
)
case(
    "covered_front_two_fields",
    [{"$match": {"a": 3}}, {"$project": {"a": 1, "k": 1, "_id": 0}}, L()],
    idx_local=[[("a", 1), ("k", 1)]],
)
case(
    "covered_front_in",
    [{"$match": {"a": {"$in": [1, 3]}}}, {"$project": {"a": 1, "_id": 0}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "covered_front_range",
    [{"$match": {"a": {"$gt": 1}}}, {"$project": {"a": 1, "_id": 0}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "covered_front_filter_left",
    [{"$match": {"a": 3, "s": "s1"}}, {"$project": {"a": 1, "_id": 0}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "covered_front_desc",
    [{"$match": {"a": 3}}, {"$project": {"a": 1, "_id": 0}}, L()],
    idx_local=[[("a", -1)]],
)
case("covered_front_nolimit_none", [{"$project": {"a": 1, "_id": 0}}, L()], idx_local=[[("a", 1)]])
case(
    "group_root_first",
    [{"$group": {"_id": "$k", "first": {"$first": "$$ROOT"}}}, L(localField="_id")],
)
case("group_root_last", [{"$group": {"_id": "$k", "r": {"$last": "$$ROOT"}}}, L(localField="_id")])
case(
    "group_root_addtoset",
    [{"$group": {"_id": "$k", "r": {"$addToSet": "$$ROOT"}}}, L(localField="_id")],
)
case(
    "group_root_push_field", [{"$group": {"_id": "$k", "r": {"$push": "$a"}}}, L(localField="_id")]
)
case("sortfetch_desc", [{"$match": {"a": 3}}, {"$sort": {"k": -1}}, L()], idx_local=[[("a", 1)]])
case(
    "sortfetch_limit",
    [{"$match": {"a": 3}}, {"$sort": {"k": 1}}, {"$limit": 3}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "sortfetch_filter",
    [{"$match": {"a": 3, "s": "s1"}}, {"$sort": {"k": 1}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "sortfetch_two_keys",
    [{"$match": {"a": 3}}, {"$sort": {"k": 1, "s": -1}}, L()],
    idx_local=[[("a", 1)]],
)
case("sortfetch_dotted", [{"$match": {"a": 3}}, {"$sort": {"n.m": 1}}, L()], idx_local=[[("a", 1)]])
case(
    "sortfetch_project",
    [{"$match": {"a": 3}}, {"$sort": {"k": 1}}, {"$project": {"a": 1, "k": 1}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "sortfetch_in",
    [{"$match": {"a": {"$in": [1, 3]}}}, {"$sort": {"k": 1}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "sortfetch_no_idx_sort_scan",
    [{"$match": {"a": 3}}, {"$sort": {"a": 1}}, L()],
    idx_local=[[("a", 1)]],
)
case(
    "sortfetch_skip_limit",
    [{"$match": {"a": 3}}, {"$sort": {"k": 1}}, {"$skip": 1}, {"$limit": 3}, L()],
    idx_local=[[("a", 1)]],
)

#: A platform's mongod puts a skip's and a limit's constants in the plan's
#: environment in its own order; the build the Linux server follows is x86-64's.
_X86_ONLY = {"sortfetch_skip_limit"}


def explained(client: Any, name: str, verbosity: str) -> str:
    pipeline, local_indexes, foreign_indexes = CASES[name]
    client.drop_database(_DB)
    db = client[_DB]
    db.c.insert_many(_LOCAL)
    db.d.insert_many(_FOREIGN)
    for key in local_indexes:
        db.c.create_index(key)
    for key in foreign_indexes:
        db.d.create_index(key)
    reply = db.command(
        "explain", {"aggregate": "c", "pipeline": pipeline, "cursor": {}}, verbosity=verbosity
    )
    names = {
        str(c["info"]["uuid"].as_uuid()): c["name"]
        for c in db.command("listCollections")["cursor"]["firstBatch"]
    }
    kept = {
        k: reply[k]
        for k in ("explainVersion", "queryPlanner", "executionStats", "stages")
        if k in reply
    }
    return json_util.dumps(_normal(kept, names), sort_keys=True)


@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats", "allPlansExecution"])
@pytest.mark.parametrize("name", list(CASES))
def test_a_lookup_beside_pushed_stages_is_explained_as_mongod_does(
    rust_mongo: Any, mongod_rs_no_yield: Any, name: str, verbosity: str
) -> None:
    if name in _X86_ONLY:
        only_on("x86_64", why="skip and limit constants are in the order of x86-64's mongod")
    same(
        explained(rust_mongo, name, verbosity),
        explained(mongod_rs_no_yield, name, verbosity),
    )


def test_a_lookup_over_a_long_bounds_string_cuts_it_at_160_characters(
    rust_mongo: Any, mongod_rs_no_yield: Any
) -> None:
    """An `ixscan_generic` prints its bounds whole up to 160 characters and
    cut to 160 and `"...` past that (a field name of 122 characters is the
    last whole one)."""
    for length in (121, 122, 123, 124):
        name = "f" * length
        answers = []
        for client in (rust_mongo, mongod_rs_no_yield):
            client.drop_database(_DB)
            db = client[_DB]
            db.c.insert_many([{"_id": i, name: i % 3} for i in range(5)])
            db.c.create_index(name)
            db.d.insert_many([{"_id": i, "b": i} for i in range(5)])
            reply = db.command(
                "explain",
                {
                    "aggregate": "c",
                    "pipeline": [
                        {"$match": {name: {"$ne": 1}}},
                        _join(localField=name),
                    ],
                    "cursor": {},
                },
                verbosity="queryPlanner",
            )
            answers.append(json.dumps(_bounds_lines(reply)))
        same(answers[0], answers[1])
        assert "IndexBounds(" in answers[1], answers[1]


def _bounds_lines(reply: Any) -> list[str]:
    found: list[str] = []

    def walk(x: Any) -> None:
        if isinstance(x, dict):
            if "slotBasedPlan" in x:
                found.extend(
                    _UUID.sub("<uuid>", line.strip())
                    for line in x["slotBasedPlan"]["stages"].split("\n")
                    if "IndexBounds" in line
                )
            for v in x.values():
                walk(v)
        elif isinstance(x, list):
            for v in x:
                walk(v)

    walk(reply)
    return found
