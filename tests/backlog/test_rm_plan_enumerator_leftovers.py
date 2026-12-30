"""What the plan enumerator port (RM-852) left: plan lists that still differ
from mongod 8.2.11, found by a randomised comparison of `explain`'s plans."""

from __future__ import annotations

from typing import Any

import pymongo.errors
import pytest


def _shape(plan: dict) -> str:
    stage = plan["stage"]
    if "indexName" in plan:
        return f"{stage}({plan['indexName']})"
    kids = plan.get("inputStages") or ([plan["inputStage"]] if "inputStage" in plan else [])
    inner = [_shape(k) for k in kids]
    if stage in ("OR", "AND_SORTED"):
        inner.sort()
    return f"{stage}[{','.join(inner)}]"


def _plans(client: Any, indexes: list, query: dict) -> list[str]:
    client.drop_database("rm1105")
    col = client.rm1105.c
    col.insert_many(
        [{"_id": i, "b": (i // 20) % 100, "c": i % 7, "t": [i % 5, i % 13]} for i in range(1500)]
    )
    for keys in indexes:
        col.create_index(keys)
    got = client.rm1105.command(
        "explain", {"find": "c", "filter": query}, verbosity="queryPlanner"
    )["queryPlanner"]
    return sorted(_shape(p) for p in [got["winningPlan"], *got.get("rejectedPlans", [])])


@pytest.mark.backlog_fixed("RM-1105")
def test_an_outside_clause_on_a_branchs_field_keeps_mongods_plan_list(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists three plans for `{$or: [{t: 2, b: {$lt: 4}}, {b:
    1}], b: 3}` over `b_1` and a multikey `t_1`, none an `AND_SORTED` of the
    first branch's two scans; this server lists that one too."""
    q = {"$or": [{"t": 2, "b": {"$lt": 4}}, {"b": 1}], "b": 3}
    ix = ["b", "t"]
    assert len(_plans(mongod, ix, q)) == 3
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog_fixed("RM-1105")
def test_an_outside_clause_pushed_into_a_multikey_branch_is_rechecked_above_the_or(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 rechecks the outside `t: 3` in a FETCH over the `OR`
    of `{$or: [{c: 5, b: 2}, {t: 4, a: 0}], t: 3}` over `b_1_a_1`, `d_1` and
    a multikey `t_1_a_1`."""
    q = {"$or": [{"c": 5, "b": 2}, {"t": 4, "a": 0}], "t": 3}
    ix = [[("b", 1), ("a", 1)], "d", [("t", 1), ("a", 1)]]
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog_fixed("RM-1105")
def test_an_intersection_with_a_multikey_compound_index_is_not_built(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists no `AND_SORTED` of `a_1` and a multikey `b_1_t_1`
    for `{b: 2, a: 0, t: 4}`: the enumerator compounds `t` into the second
    index of a pair only when it is not multikey, so that scan bounds `b`
    alone and is not in `RecordId` order."""
    q = {"b": 2, "a": 0, "t": 4}
    ix = ["a", [("b", 1), ("t", 1)]]
    assert len(_plans(mongod, ix, q)) == 2
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog_fixed("RM-1106")
def test_an_or_of_two_ranges_of_one_field_beside_a_clause_on_it_keeps_mongods_plan_list(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists an `AND_SORTED` of two `d_1` scans for `{$or: [{d:
    {$gt: 4}}, {d: {$gt: 1}, b: 3}], d: 6}` over `d_1` (the clause beside the
    `$or` is `d: 6`, a point, and the `$or`'s branches read the one index
    twice); this server lists two plans."""
    q = {"$or": [{"d": {"$gt": 4}}, {"d": {"$gt": 1}, "b": 3}], "d": 6}
    assert _plans(rust_mongo, ["d"], q) == _plans(mongod, ["d"], q)


@pytest.mark.backlog_fixed("RM-1106")
def test_branches_that_took_a_clause_beside_the_or_are_not_merged_into_one_scan(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 reads `{$or: [{d: {$lt: 2}}, {d: {$gte: 6}}], d: {$gt:
    1}}` over `d_1` as an `OR` of two scans: each branch took `d > 1` and is
    an `AND`, not a leaf, and only leaves of an `OR` merge their bounds."""
    q = {"$or": [{"d": {"$lt": 2}}, {"d": {"$gte": 6}}], "d": {"$gt": 1}}
    assert "OR[IXSCAN(d_1),IXSCAN(d_1)]" in "".join(_plans(mongod, ["d"], q))
    assert _plans(rust_mongo, ["d"], q) == _plans(mongod, ["d"], q)


@pytest.mark.backlog_fixed("RM-1106")
def test_the_or_sorts_its_branches_as_the_access_planner_does_before_collapsing(
    rust_mongo: Any, mongod: Any
) -> None:
    """`collapseEquivalentScans` joins neighbouring identical scans, and the
    neighbours are `sortUsingTags`': by the lowest index a branch uses, then
    path, match type and children. mongod 8.2.11 keeps three `b_1` scans of
    `{$or: [{b: {$in: [0, 1]}}, {t: 6, b: {$in: [2, 3]}}, {b: {$gte: 1}, c:
    {$lt: 0}}], b: 2}`; this server joined two."""
    q = {
        "$or": [
            {"b": {"$in": [0, 1]}},
            {"t": 6, "b": {"$in": [2, 3]}},
            {"b": {"$gte": 1}, "c": {"$lt": 0}},
        ],
        "b": 2,
    }
    ix = ["c", "t", "b"]
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog_fixed("RM-1106")
def test_a_collapsed_scan_keeps_the_fetch_of_the_scan_it_collapsed_into(
    rust_mongo: Any, mongod: Any
) -> None:
    """The scan `collapseEquivalentScans` keeps stays under its own FETCH,
    whose filter goes when the other scan had none; a bare scan stays bare.
    mongod 8.2.11 lists `FETCH[FETCH[IXSCAN]]` for `{$or: [{b: 0, c: {$in:
    [5, 6]}}, {b: {$in: [5, 6]}}], b: {$in: [2, 3]}, c: {$lt: 2}}`."""
    q = {
        "$or": [{"b": 0, "c": {"$in": [5, 6]}}, {"b": {"$in": [5, 6]}}],
        "b": {"$in": [2, 3]},
        "c": {"$lt": 2},
    }
    ix = ["a", "b", [("t", 1), ("b", 1)], "d"]
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


@pytest.mark.backlog_fixed("RM-1106")
def test_an_or_of_equalities_on_a_field_is_an_in_to_the_enumerator(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 optimises `{$or: [{a: 2}, {a: 3}]}` to `{a: {$in: [2,
    3]}}` before it plans, so `{$or: [{a: 2}, {a: 3}], a: {$lte: 2}, b: 5}`
    over `a_1` and `b_1` lists an `AND_SORTED` of the two (the `$in` and the
    `$lte` bound `a` to the point 2); this server planned the `$or` and
    listed two plans. The bounds of every predicate a node holds on one
    path are intersected before they are read as a point."""
    q = {"$or": [{"a": 2}, {"a": 3}], "a": {"$lte": 2}, "b": 5}
    ix = ["a", "b"]
    assert len(_plans(mongod, ix, q)) == 3
    assert _plans(rust_mongo, ix, q) == _plans(mongod, ix, q)


def _sorted_plans(client: Any, indexes: list, query: dict, sort: dict) -> list[str]:
    client.drop_database("rm1105")
    col = client.rm1105.c
    col.insert_many(
        [{"_id": i, "b": (i // 20) % 100, "c": i % 7, "t": [i % 5, i % 13]} for i in range(1500)]
    )
    for keys in indexes:
        col.create_index(keys)
    got = client.rm1105.command(
        "explain", {"find": "c", "filter": query, "sort": sort}, verbosity="queryPlanner"
    )["queryPlanner"]
    return sorted(_shape(p) for p in [got["winningPlan"], *got.get("rejectedPlans", [])])


@pytest.mark.backlog_fixed("RM-1108")
def test_a_rooted_or_under_a_sort_lists_mongods_plans(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists two plans for `{$or: [{d: 6, b: 3}, {c: {$gte:
    5}}]}` sorted by `a` over `t_1`, `d_1_b_1`, `c_1` and `a_1_d_1`: the
    subplan that reads `a_1_d_1` in the sort's order, and the `SORT` of the
    `OR` of the branches' scans; this server lists the `SORT` plan only."""
    q = {"$or": [{"d": 6, "b": 3}, {"c": {"$gte": 5}}]}
    ix = ["t", [("d", 1), ("b", 1)], "c", [("a", 1), ("d", 1)]]
    assert len(_sorted_plans(mongod, ix, q, {"a": 1})) == 2
    assert _sorted_plans(rust_mongo, ix, q, {"a": 1}) == _sorted_plans(mongod, ix, q, {"a": 1})


def _fuzz_plans(client: Any, indexes: list, query: dict, sort: dict | None) -> list[str]:
    """`explain`'s plans of `query` over documents where every field takes
    seven values, as the randomised plan-list comparison's collection does."""
    client.drop_database("rm1108")
    col = client.rm1108.c
    col.insert_many(
        [
            {
                "_id": i,
                "a": i % 7,
                "b": (i // 7) % 7,
                "c": (i // 3) % 7,
                "d": (i * 5) % 7,
                "t": [i % 7, (i // 2) % 7],
            }
            for i in range(300)
        ]
    )
    for keys in indexes:
        col.create_index(keys)
    cmd: dict = {"find": "c", "filter": query}
    if sort:
        cmd["sort"] = sort
    got = client.rm1108.command("explain", cmd, verbosity="queryPlanner")["queryPlanner"]
    return sorted(_shape(p) for p in [got["winningPlan"], *got.get("rejectedPlans", [])])


@pytest.mark.backlog_fixed("RM-1108")
def test_a_rooted_or_whose_branch_walks_the_sorts_index_is_planned_whole(
    rust_mongo: Any, mongod: Any
) -> None:
    """A branch whose winner is a walk of the sort's index no predicate of
    the branch is tagged for gives the subplanner no tags to build the `OR`
    from, and it plans the whole query: mongod 8.2.11 lists the walks of
    `a_1` and `a_1_b_1` and the `SORT` of the `OR` for `{$or: [{d: {$gt:
    2}}, {t: 6}]}` sorted by `a`, all under `SUBPLAN`."""
    q = {"$or": [{"d": {"$gt": 2}}, {"t": 6}]}
    ix = ["b", "c", "a", "d", [("t", 1), ("b", 1)], [("a", 1), ("b", 1)]]
    want = _fuzz_plans(mongod, ix, q, {"a": 1})
    assert len(want) == 3
    assert _fuzz_plans(rust_mongo, ix, q, {"a": 1}) == want


@pytest.mark.backlog_fixed("RM-1108")
def test_branches_that_collapse_into_one_scan_give_the_sort_before_it_is_merged(
    rust_mongo: Any, mongod: Any
) -> None:
    """The access planner collapses equivalent scans before the sort is
    analysed, so mongod 8.2.11 reads `{$or: [{d: 0, a: 4}, {c: {$gte: 5, $lt:
    8}, d: 0}]}` sorted by `d` over `d_1` as one `FETCH <- IXSCAN`, not a
    `SORT_MERGE`; and `{$or: [{a: 0}, {a: {$lt: 6}}]}` sorted by `a` is one
    `IXSCAN`, not a `SORT` over it."""
    cases = [
        (
            {"$or": [{"d": 0, "a": 4}, {"c": {"$gte": 5, "$lt": 8}, "d": 0}]},
            {"d": 1},
            ["t", "c", "d", "a", [("b", 1), ("d", 1)], [("a", 1), ("c", 1)]],
        ),
        ({"$or": [{"a": 0}, {"a": {"$lt": 6}}]}, {"a": 1}, ["a"]),
    ]
    for q, sort, ix in cases:
        assert _fuzz_plans(rust_mongo, ix, q, sort) == _fuzz_plans(mongod, ix, q, sort)


@pytest.mark.backlog_fixed("RM-1109")
def test_an_exploded_or_beside_a_clause_lists_mongods_plans(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 lists three plans for `{$or: [{a: 2}, {t: {$in: [5,
    3]}}], b: 1}` sorted by `a` over `a_1`, `b_1`, `c_1_d_1` and a multikey
    `t_1_a_1`: the `SORT` of `b_1`, the `SORT` of the `OR` of `a_1` and
    `t_1_a_1`, and the walk of `a_1`. This server lists a `SORT_MERGE` of
    `a_1` and two scans of `t_1_a_1` (the `$in` exploded) instead of the last
    two."""
    q = {"$or": [{"a": 2}, {"t": {"$in": [5, 3]}}], "b": 1}
    ix = ["a", "b", [("c", 1), ("d", 1)], [("t", 1), ("a", 1)]]
    want = _fuzz_plans(mongod, ix, q, {"a": 1})
    assert len(want) == 3
    assert _fuzz_plans(rust_mongo, ix, q, {"a": 1}) == want


@pytest.mark.backlog_fixed("RM-1112")
def test_leaves_of_one_path_beside_a_clause_list_no_sort_of_their_merged_scan(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists two plans for `{$or: [{c: {$gt: 0}}, {c: {$gt:
    4}}], d: 3}` sorted by `c` over `b_1`, `d_1_t_1`, `c_1_a_1` and a
    multikey `t_1`: the walk of `c_1_a_1` (the two leaves are one scan, which
    returns the sort) and the `SORT` of `d_1_t_1`. This server lists a
    `SORT` of the merged scan as well (the sort fuzz of
    `tools/probes/plan_list_fuzz.py`, seed 1, shape 159)."""
    q = {"$or": [{"c": {"$gt": 0}}, {"c": {"$gt": 4}}], "d": 3}
    ix = ["b", [("d", 1), ("t", 1)], [("c", 1), ("a", 1)], "t"]
    want = _fuzz_plans(mongod, ix, q, {"c": 1})
    assert len(want) == 2
    assert _fuzz_plans(rust_mongo, ix, q, {"c": 1}) == want


@pytest.mark.backlog_fixed("RM-1113")
def test_an_outside_range_a_multikey_branch_scan_decides_is_rechecked_above_the_or(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists the `OR` of `{$or: [{d: {$gte: 2, $lt: 3}}, {a:
    {$in: [0, 4]}}, {b: {$lt: 3}}], t: {$gte: 0, $lt: 3}}` sorted by `b`
    over `a_1`, `d_1` and a multikey `t_1_b_1` with the `t_1_b_1` branch a
    bare `IXSCAN` (the range on `t` is rechecked in the `FETCH` above the
    `OR`); this server puts a `FETCH` over that branch (the sort fuzz,
    seed 1, shape 77)."""
    q = {
        "$or": [{"d": {"$gte": 2, "$lt": 3}}, {"a": {"$in": [0, 4]}}, {"b": {"$lt": 3}}],
        "t": {"$gte": 0, "$lt": 3},
    }
    ix = ["a", "d", [("t", 1), ("b", 1)]]
    assert _fuzz_plans(rust_mongo, ix, q, {"b": 1}) == _fuzz_plans(mongod, ix, q, {"b": 1})


@pytest.mark.backlog_fixed("RM-1111")
def test_a_compound_wildcard_index_serves_its_non_wildcard_prefix(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 reads `{y: 1}` through the compound wildcard index `{y:
    1, $**: 1}` (`wildcardProjection` `{x: 1}`): `FETCH <- IXSCAN` with `y`
    bounded and `$_path` unbounded; this server reads the collection, and
    for `{y: 1, x: 3}` scans `{$_path, x}` with `y` left to the `FETCH`."""

    def plan(client: Any, query: dict) -> str:
        client.drop_database("rmfuzzc")
        col = client.rmfuzzc.c
        col.insert_many([{"_id": n, "x": n, "y": n % 3} for n in range(300)])
        col.create_index([("y", 1), ("$**", 1)], wildcardProjection={"x": 1})
        got = client.rmfuzzc.command(
            "explain", {"find": "c", "filter": query}, verbosity="queryPlanner"
        )["queryPlanner"]["winningPlan"]
        return _shape(got) + str(got.get("inputStage", {}).get("keyPattern"))

    for query in ({"y": 1}, {"y": 1, "x": 3}):
        assert plan(rust_mongo, query) == plan(mongod, query)


@pytest.mark.backlog_fixed("RM-1115")
def test_a_compound_wildcard_index_keys_a_document_with_no_wildcard_leaf(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 keeps one key for a document with nothing under the
    wildcard field of `{y: 1, $**: 1}` (`validate` counts 4 keys over the six
    documents below, two of them leafless); this server's storage keyed none
    (2). A document with none of the index's other fields either (`{}`,
    `{v: 1}`) has none (measured 2026-12-10)."""

    def keys(client: Any) -> dict:
        client.drop_database("rm1114")
        col = client.rm1114.c
        col.insert_many(
            [
                {"_id": 1, "y": 1, "x": 1},
                {"_id": 2, "y": 1, "x": 5},
                {"_id": 3, "y": 2},
                {"_id": 4, "y": 3, "v": 1},
                {"_id": 5},
                {"_id": 6, "v": 1},
            ]
        )
        col.create_index([("y", 1), ("$**", 1)], name="cw", wildcardProjection={"x": 1})
        return client.rm1114.command("validate", "c", full=True)["keysPerIndex"]

    assert keys(rust_mongo) == keys(mongod)


@pytest.mark.backlog_fixed("RM-1115")
def test_a_descending_compound_wildcard_index_counts_the_keys_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """`{y: {$in: [0, 2]}}` over `{y: -1, $**: 1}` examines 102 keys on
    mongod 8.2.11 and 101 on this server."""

    def examined(client: Any) -> int:
        client.drop_database("rm1115")
        col = client.rm1115.c
        docs = []
        for n in range(120):
            d: dict = {"_id": n, "y": n % 3, "w": n % 5}
            if n % 4 == 0:
                d["x"] = n % 7
            elif n % 4 == 1:
                d["x"] = [n % 7, (n + 3) % 7]
            elif n % 4 == 2:
                d["v"] = n % 5
            docs.append(d)
        col.insert_many(docs)
        col.create_index([("y", -1), ("$**", 1)], wildcardProjection={"x": 1})
        got = client.rm1115.command(
            "explain",
            {"find": "c", "filter": {"y": {"$in": [0, 2]}}},
            verbosity="executionStats",
        )
        return got["executionStats"]["totalKeysExamined"]

    assert examined(rust_mongo) == examined(mongod)


@pytest.mark.backlog_fixed("RM-1115")
def test_a_range_over_a_compound_wildcard_index_seeks_and_examines_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """`{y: {$gt: 0}, x: {$gt: 2}}` over `{y: -1, $**: -1, w: 1}`
    (`wildcardProjection` `{x: 1}`, 120 documents) examines 39 keys in 5 seeks
    on mongod 8.2.11 (measured 2026-12-10); this server's examines 37 in 3."""

    def stats(client: Any) -> tuple:
        client.drop_database("rm1115c")
        col = client.rm1115c.c
        docs = []
        for n in range(120):
            d: dict = {"_id": n, "y": n % 3, "w": n % 5}
            if n % 4 == 0:
                d["x"] = n % 7
            elif n % 4 == 1:
                d["x"] = [n % 7, (n + 3) % 7]
            elif n % 4 == 2:
                d["v"] = n % 5
            docs.append(d)
        col.insert_many(docs)
        col.create_index([("y", -1), ("$**", -1), ("w", 1)], wildcardProjection={"x": 1})
        got = client.rm1115c.command(
            "explain",
            {"find": "c", "filter": {"y": {"$gt": 0}, "x": {"$gt": 2}}},
            verbosity="executionStats",
        )["executionStats"]
        scan = got["executionStages"]["inputStage"]
        return got["totalKeysExamined"], scan["seeks"]

    assert stats(rust_mongo) == stats(mongod)


@pytest.mark.backlog_fixed("RM-1115")
def test_a_scan_that_takes_in_a_leafless_key_or_a_metadata_key_seeks_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """A document with nothing under the wildcard field keeps a key that a
    scan of the entry of one path meets before that path's keys, and a scan
    whose bounds take in the multikey metadata key (`y` unbounded) seeks past
    it once, however many paths hold arrays (measured on mongod 8.2.11,
    2026-12-10)."""

    def stats(client: Any) -> list:
        out = []
        for key, docs, query in [
            (
                [("y", -1), ("$**", -1), ("w", 1)],
                [
                    {"_id": 1, "y": 2, "x": 5, "w": 0},
                    {"_id": 2, "y": 2, "x": 3, "w": 0},
                    {"_id": 3, "y": 1, "x": 4, "w": 0},
                    {"_id": 4, "y": 2, "v": 1, "w": 0},
                    {"_id": 5, "y": 0, "v": 1, "w": 0},
                ],
                {"y": {"$gt": 0}, "x": {"$gt": 2}},
            ),
            (
                [("y", 1), ("$**", 1)],
                [
                    {"_id": 1, "y": 2, "x": [5, 6], "v": [1, 2], "u": [1], "w": 0},
                    {"_id": 2, "y": 2, "x": 3, "w": 0},
                    {"_id": 3, "y": 1, "x": 4, "v": [1], "w": 0},
                    {"_id": 4, "y": 0, "u": [3, 4], "w": 0},
                ],
                {"y": {"$exists": True}},
            ),
        ]:
            client.drop_database("rm1115d")
            col = client.rm1115d.c
            col.insert_many(docs)
            col.create_index(key, wildcardProjection={"x": 1, "v": 1, "u": 1})
            got = client.rm1115d.command(
                "explain", {"find": "c", "filter": query}, verbosity="executionStats"
            )["executionStats"]
            scan = got["executionStages"]["inputStage"]
            out.append((got["totalKeysExamined"], scan["seeks"]))
        return out

    assert stats(rust_mongo) == stats(mongod)


@pytest.mark.backlog_fixed("RM-1115")
def test_validate_counts_a_wildcard_indexs_multikey_metadata_keys(
    rust_mongo: Any, mongod: Any
) -> None:
    """`validate` counts the metadata key of each array path the index holds
    (once however many documents hold it), among its keys: an empty array is
    two keys, its own and the path's (measured on mongod 8.2.11,
    2026-12-10)."""

    def keys(client: Any) -> list:
        out = []
        for spec, kwargs in [
            ([("$**", 1)], {}),
            ([("x.$**", 1)], {}),
            ([("y", 1), ("$**", 1)], {"wildcardProjection": {"x": 1}}),
        ]:
            for docs in (
                [{"x": []}],
                [{"x": [1, 2]}, {"x": [3]}],
                [{"x": [{"a": []}]}, {"x": 1}],
                [{"x": [None]}, {"x": [[1]]}, {"x": {"a": {}}}],
            ):
                client.drop_database("rm1115e")
                col = client.rm1115e.c
                col.insert_many([{**d, "y": 1} for d in docs])
                col.create_index(spec, **kwargs)
                got = client.rm1115e.command("validate", "c", full=True)["keysPerIndex"]
                out.append({k: v for k, v in got.items() if k != "_id_"})
        return out

    assert keys(rust_mongo) == keys(mongod)


_CW_DOCS = [
    {"_id": 1, "y": 1, "x": 1, "w": 0},
    {"_id": 2, "y": 1, "x": 5},
    {"_id": 3, "y": 2},
    {"_id": 5},
    {"_id": 6, "v": 1},
    {"_id": 7, "x": 3, "z": 1},
]


def _hint_outcome(client: Any, key: list, hint: dict, query: dict) -> Any:
    client.drop_database("rm1116")
    col = client.rm1116.c
    col.insert_many(_CW_DOCS)
    col.create_index(key, wildcardProjection={"x": 1, "v": 1})
    try:
        return sorted(
            d["_id"]
            for d in client.rm1116.command({"find": "c", "filter": query, "hint": hint})["cursor"][
                "firstBatch"
            ]
        )
    except pymongo.errors.OperationFailure as e:
        return "whole-index" if "whole-index" in str(e) else str(e).split("::")[-1].strip()[:40]


@pytest.mark.backlog_fixed("RM-1121")
def test_a_hint_to_a_compound_wildcard_index_is_planned_as_mongod_plans_it(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 answers `{y: 1}` hinted to `{y: 1, $**: 1}` (the entry
    that names no path, bounded on `y`), refuses `{x: 1}` with `$hint:
    refusing to build whole-index solution` and `{y: 1, z: 1}` with the same,
    and `{y: {$ne: 1}}`, `{y: null}`, `{y: {$exists: false}}` with it too (a
    sparse key is no bound); this server's hint check reads only the wildcard
    field's paths (measured 2026-12-10)."""
    cases = [
        ([("y", 1), ("$**", 1)], {"y": 1, "$**": 1}, q)
        for q in [
            {"y": 1},
            {"x": 1},
            {"y": 1, "z": 1},
            {"y": {"$ne": 1}},
            {"y": None},
            {"y": {"$exists": False}},
            {"v": 1},
            {"$or": [{"y": 1}, {"x": 1}]},
        ]
    ]
    got = [_hint_outcome(rust_mongo, *c) for c in cases]
    want = [_hint_outcome(mongod, *c) for c in cases]
    assert got == want


@pytest.mark.backlog_fixed("RM-1121")
def test_a_compound_wildcard_index_led_by_the_wildcard_field_plans_multikey_bounds_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """`{x: {$gte: 3, $lte: 5}}` over `{$**: 1, y: 1}` (`x` an array in some
    documents) bounds `x` by `[3, inf]` and lists one rejected plan on mongod
    8.2.11, and `{y: 1, x: {$elemMatch: {$gt: 2}}}` is an IXSCAN, not a
    COLLSCAN; this server bounds `[-inf, 5]` with no rejected plan and scans
    the collection (measured 2026-12-10)."""

    def plans(client: Any) -> list:
        client.drop_database("rm1116b")
        col = client.rm1116b.c
        col.insert_many(
            [
                {"_id": n, "y": n % 3, "x": [n % 7, (n + 3) % 7] if n % 2 else n % 7}
                for n in range(60)
            ]
        )
        col.create_index([("$**", 1), ("y", 1)], wildcardProjection={"x": 1})
        out = []
        for query in ({"x": {"$gte": 3, "$lte": 5}}, {"y": 1, "x": {"$elemMatch": {"$gt": 2}}}):
            got = client.rm1116b.command("explain", {"find": "c", "filter": query})["queryPlanner"]
            win = got["winningPlan"]
            while "inputStage" in win:
                win = win["inputStage"]
            out.append((win["stage"], win.get("indexBounds"), len(got.get("rejectedPlans", []))))
        return out

    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog_fixed("RM-10000")
def test_a_partial_filter_is_implied_by_an_in_and_an_all_of_values_it_takes(
    rust_mongo: Any, mongod: Any
) -> None:
    """With `{y: 1, z: 1}` partial on `{y: {$gt: 0}}`, mongod 8.2.11 reads
    `{y: {$in: [1, 2]}, z: 1}` and `{y: {$all: [1, 2]}}` through the index
    (measured 2026-12-10); this server scans the collection."""

    def stages(client: Any) -> list:
        client.drop_database("rm10000")
        col = client.rm10000.c
        col.insert_many([{"_id": n, "y": n % 3, "z": n % 2} for n in range(20)])
        col.create_index([("y", 1), ("z", 1)], partialFilterExpression={"y": {"$gt": 0}})
        out = []
        for query in ({"y": {"$in": [1, 2]}, "z": 1}, {"y": {"$all": [1, 2]}}):
            win = client.rm10000.command("explain", {"find": "c", "filter": query})["queryPlanner"][
                "winningPlan"
            ]
            while "inputStage" in win:
                win = win["inputStage"]
            out.append((win["stage"], win.get("indexBounds")))
        return out

    assert stages(rust_mongo) == stages(mongod)


@pytest.mark.backlog_fixed("RM-10000")
def test_partial_filter_implication_matches_mongod_on_more_shapes(
    rust_mongo: Any, mongod: Any
) -> None:
    """A partial filter is decided over `$in`, `$all`, `$or` and `$and` of a
    query and of a partial filter, each pair's winning plan compared with
    mongod 8.2.11's (a 1,200-pair sweep, 2026-12-11, was identical)."""
    partials = [
        {"y": {"$gt": 0}},
        {"y": {"$in": [1, 2, 3]}},
        {"$or": [{"y": 1}, {"y": 2}]},
        {"$and": [{"y": {"$gt": 0}}, {"z": 1}]},
        {"y": {"$exists": True}, "z": 1},
    ]
    queries = [
        {"y": {"$in": [1, 2]}, "z": 1},
        {"y": {"$in": [0, 1]}},
        {"y": {"$in": [1, None]}},
        {"y": {"$all": [1, 2]}},
        {"y": {"$all": [0, 1]}},
        {"$or": [{"y": 1}, {"y": 2}]},
        {"$or": [{"y": 1}, {"y": 0}]},
        {"$or": [{"y": 1}, {"z": 1}]},
        {"y": {"$in": [1, 2]}, "$or": [{"z": 0}, {"z": 1}]},
        {"y": {"$in": [1, 2], "$gt": 0}},
        {"$and": [{"y": {"$in": [1, 2]}}, {"z": 1}]},
        {"y": {"$ne": None}, "z": 1},
        {"y": {"$exists": True}, "z": {"$in": [1]}},
    ]

    def plans(client: Any) -> list:
        out = []
        for partial in partials:
            client.drop_database("rm10000b")
            col = client.rm10000b.c
            col.insert_many([{"_id": n, "y": n % 4, "z": n % 2} for n in range(24)])
            col.create_index([("y", 1), ("z", 1)], partialFilterExpression=partial)
            for query in queries:
                win = client.rm10000b.command("explain", {"find": "c", "filter": query})[
                    "queryPlanner"
                ]["winningPlan"]
                stages = [win["stage"]]
                while "inputStage" in win:
                    win = win["inputStage"]
                    stages.append(win["stage"])
                out.append((str(partial), str(query), stages))
        return out

    assert plans(rust_mongo) == plans(mongod)
