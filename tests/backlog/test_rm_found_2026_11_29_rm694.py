"""Gap tests found while working RM-694 (2026-11-29): queries with a
contained `$or` the Rust MongoDB server plans differently from mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import only_on
from tests.backlog.test_rm_found_2026_11_08_rm341 import _entries

TWO_ORS = {"$and": [{"$or": [{"a": 3}, {"b": 5}]}, {"$or": [{"c": 1}, {"c": {"$gt": 5}}]}]}


def _scans(stage: Any) -> list:
    if not isinstance(stage, dict):
        return []
    if stage.get("stage") == "IXSCAN":
        return [stage["indexName"]]
    out = []
    for child in [stage.get("inputStage"), *stage.get("inputStages", [])]:
        out += _scans(child)
    return out


@pytest.mark.backlog_fixed("RM-894")
def test_two_ors_cache_mongods_plan_over_compound_indexes(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 caches `OR(a_1, b_1)` under a FETCH filtering the second
    `$or` for TWO_ORS over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1`; this server
    cached an `OR` of `OR`s over the compound indexes, the second `$or` pushed
    into each branch."""
    indexes = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]

    def plans(client: Any) -> list:
        entries = _entries(client, indexes, lambda col: col.find(TWO_ORS))
        return [_scans(e.get("cachedPlan")) for e in entries]

    assert plans(mongod) == [["a_1", "b_1"]]
    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog_fixed("RM-894")
def test_two_ors_over_single_field_indexes_are_cached(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 caches an entry for TWO_ORS over `a_1`, `b_1` and `c_1`
    (`OR(a_1, b_1)`, sized 5188 on macOS arm64); this server cached none."""

    def plans(client: Any) -> list:
        entries = _entries(client, ["a", "b", "c"], lambda col: col.find(TWO_ORS))
        return [_scans(e.get("cachedPlan")) for e in entries]

    assert plans(mongod) == [["a_1", "b_1"]]
    assert plans(rust_mongo) == plans(mongod)


@pytest.mark.backlog_fixed("RM-894")
def test_two_ors_entry_reports_mongods_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 sizes TWO_ORS's entry over `a_1`, `b_1`, `a_1_c_1` and
    `b_1_c_1` at 9682 on macOS arm64; this server left the field out of
    the entry it cached."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    indexes = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]

    def sizes(client: Any) -> list:
        entries = _entries(client, indexes, lambda col: col.find(TWO_ORS))
        return [e.get("estimatedSizeBytes") for e in entries]

    assert sizes(mongod) == [9682]
    assert sizes(rust_mongo) == sizes(mongod)


@pytest.mark.backlog_fixed("RM-899")
def test_or_branch_combinations_are_tried_in_lockstep(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 (`internalQueryEnumerationPreferLockstepOrEnumeration`
    is true) advances every branch of a contained `$or` together before it
    tries the other combinations, so three branches of two predicates each
    try the plan of three AND_SORTEDs within its cap of ten; this server
    advanced the first branch fastest and never reached it."""
    q = {"$or": [{"a": 0, "b": 2}, {"c": 2, "d": 2}, {"b": 2, "t": 1}], "e": None}

    def intersections(stage: dict) -> int:
        children = [stage.get("inputStage"), *stage.get("inputStages", [])]
        return (stage["stage"] == "AND_SORTED") + sum(intersections(c) for c in children if c)

    def tried(client: Any) -> list:
        client.drop_database("rm694_lockstep")
        col = client.rm694_lockstep.c
        col.insert_many(
            [
                {"a": i % 10, "b": (i // 10) % 10, "c": i % 7, "d": i % 11, "t": i % 4}
                for i in range(2000)
            ]
        )
        for key in "abcdt":
            col.create_index(key)
        for _ in range(2):
            list(col.find(q))
        return [
            sorted(intersections(p["executionStages"]) for p in e["creationExecStats"])
            for e in col.aggregate([{"$planCacheStats": {}}])
        ]

    assert tried(mongod) == [[0, 0, 0, 0, 0, 1, 1, 1, 1, 3]]
    assert tried(rust_mongo) == tried(mongod)


@pytest.mark.backlog_fixed("RM-694")
def test_an_or_branch_with_several_indexed_predicates_reports_its_size(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 sizes an entry whose `$or` branch has several predicates
    on fields of the index it reads (9026, 6744 and 9632 on macOS arm64,
    measured 2026-11-29); this server left `estimatedSizeBytes` out."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    cases = [
        ({"a": 3, "b": 5}, 9026),
        ({"a": {"$gt": 3, "$lt": 5}}, 6744),
        ({"a": 3, "b": {"$gt": 2, "$lt": 8}}, 9632),
    ]

    def sizes(client: Any) -> list:
        client.drop_database("rm694_branch")
        col = client.rm694_branch.c
        col.insert_many(
            [{"_id": i, "a": i % 10, "b": (i // 10) % 10, "c": i % 7} for i in range(2000)]
        )
        for keys in ([("a", 1), ("b", 1)], "a", "c", "b"):
            col.create_index(keys)
        out = []
        for branch, _ in cases:
            client.rm694_branch.command("planCacheClear", "c")
            for _ in range(2):
                list(col.find({"$or": [branch, {"c": 5}], "e": None}))
            out.append(
                [e.get("estimatedSizeBytes") for e in col.aggregate([{"$planCacheStats": {}}])]
            )
        return out

    assert sizes(mongod) == [[size] for _, size in cases]
    assert sizes(rust_mongo) == sizes(mongod)


def _cached(client: Any, indexes: list, q: dict, arrays: str = "") -> list:
    """The entries `q` leaves, over 2,000 documents of which ten hold an
    array in the field `arrays`."""
    client.drop_database("rm694_found")
    col = client.rm694_found.c
    docs: list[dict] = [
        {"_id": i, "a": i % 10, "b": (i // 10) % 10, "c": i % 7, "d": [{"e": i % 5}]}
        for i in range(2000)
    ]
    if arrays:
        for d in docs[:200:20]:
            d[arrays] = [d[arrays], 4]
    col.insert_many(docs)
    for keys in indexes:
        col.create_index(keys)
    for _ in range(2):
        list(col.find(q))
    return list(col.aggregate([{"$planCacheStats": {}}]))


BRANCH_INDEXES = [[("a", 1), ("b", 1)], "a", "c", "b"]
PUSHED_INDEXES = ["a", "b", [("a", 1), ("c", 1)], [("b", 1), ("c", 1)]]
ELEM_INDEXES = ["a", "b", "d.e", [("a", 1), ("d.e", 1)], [("b", 1), ("d.e", 1)]]


@pytest.mark.backlog_fixed("RM-694")
def test_more_or_branch_shapes_report_their_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's sizes on macOS arm64 (measured 2026-11-30) for a
    branch read from a multikey index, branches holding a `$nor` and an `$or`
    no index answers, branches two scanned indexes could answer, and an
    object `$elemMatch` pushed into a branch. This server left the field out
    of the first five and sized the last 164 bytes short."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    two = [[("a", 1), ("b", 1)], [("b", 1), ("c", 1)]]
    cases: list[tuple] = [
        (BRANCH_INDEXES, {"$or": [{"a": {"$gt": 3, "$lt": 5}}, {"c": 5}], "e": None}, "a"),
        (
            BRANCH_INDEXES,
            {"$or": [{"a": 3, "b": {"$not": {"$gt": 2, "$lt": 5}}}, {"c": 5}], "e": None},
        ),
        (
            BRANCH_INDEXES,
            {"$or": [{"a": 3, "$or": [{"f": None}, {"g": 1}]}, {"c": 5}], "e": None},
        ),
        (two, {"$or": [{"a": 3, "b": 5}, {"b": 2, "c": 1}], "e": None}),
        (two, {"$or": [{"a": 3, "b": 5}, {"b": 2, "c": 1}], "c": {"$lt": 4}}),
        (ELEM_INDEXES, {"$or": [{"a": 3}, {"b": 5}], "d": {"$elemMatch": {"e": {"$lt": 3}}}}),
    ]

    def sizes(client: Any) -> list:
        return [[e.get("estimatedSizeBytes") for e in _cached(client, *case)] for case in cases]

    want = sizes(mongod)
    assert want == [[10587], [7140], [7011], [8440], [8602], [10728]]
    assert sizes(rust_mongo) == want


def _shape(stage: dict) -> list:
    """A cached plan's stages, each scan with its index and bounds."""
    if stage["stage"] == "IXSCAN":
        return [stage["indexName"], stage["indexBounds"]]
    inputs = [stage.get("inputStage"), *stage.get("inputStages", [])]
    return [stage["stage"], *(_shape(c) for c in inputs if c)]


def _shapes(client: Any, indexes: list, q: dict, arrays: str = "") -> list:
    return [_shape(e["cachedPlan"]) for e in _cached(client, indexes, q, arrays)]


@pytest.mark.backlog_fixed("RM-907")
def test_a_pushed_inexact_clause_is_rechecked_in_its_branch(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 rechecks an `$elemMatch` pushed into both branches in a
    FETCH inside each (`OR <- FETCH <- IXSCAN`); this server rechecked it in
    one FETCH above the `OR`."""
    q = {"$or": [{"a": 3}, {"b": 5}], "c": {"$elemMatch": {"$lt": 3}}}
    want = _shapes(mongod, PUSHED_INDEXES, q)
    assert [s[0] for s in want] == ["OR"]
    assert _shapes(rust_mongo, PUSHED_INDEXES, q) == want


@pytest.mark.backlog_fixed("RM-907")
@pytest.mark.parametrize(
    "c", [{"$ne": 2}, {"$not": {"$lt": 2}}, {"$exists": True}], ids=["ne", "not", "exists"]
)
def test_other_pushed_inexact_clauses_match_mongod(rust_mongo: Any, mongod: Any, c: dict) -> None:
    """`$ne`, `$not` and `$exists` pushed into an `$or`'s branches, with and
    without arrays in `c`: this server rechecked each above the `OR`."""
    q = {"$or": [{"a": 3}, {"b": 5}], "c": c}
    for arrays in ["", "c"]:
        assert _shapes(rust_mongo, PUSHED_INDEXES, q, arrays) == _shapes(
            mongod, PUSHED_INDEXES, q, arrays
        )


@pytest.mark.backlog_fixed("RM-907")
def test_a_pushed_one_clause_nor_matches_mongod(rust_mongo: Any, mongod: Any) -> None:
    """A one-clause `$nor` over a multikey `c`: this server rechecked it above
    the `OR`."""
    q = {"$or": [{"a": 3}, {"b": 5}], "$nor": [{"c": 2}]}
    assert _shapes(rust_mongo, PUSHED_INDEXES, q, "c") == _shapes(mongod, PUSHED_INDEXES, q, "c")


@pytest.mark.backlog_fixed("RM-909")
def test_a_type_in_a_branch_over_a_multikey_index_is_fetched(rust_mongo: Any, mongod: Any) -> None:
    """With arrays in `a`, mongod 8.2.11 puts a FETCH over the branch's
    `a_1_b_1` scan for `b: {$type: "int"}`; this server put none there."""
    q = {"$or": [{"a": 3, "b": {"$type": "int"}}, {"c": 5}], "e": None}
    want = _shapes(mongod, BRANCH_INDEXES, q, "a")
    assert len(want) == 1
    assert _shapes(rust_mongo, BRANCH_INDEXES, q, "a") == want


@pytest.mark.backlog_fixed("RM-910")
def test_an_object_elem_match_or_branch_is_cached(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 reads an object `$elemMatch` branch from `d.e_1` and
    caches the plan (two candidates); this server cached no entry, tried
    four plans where mongod tries six with `a: 3` in the branch, and gave
    the entry no size."""
    q = {"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}}}}, {"b": 5}], "z": None}
    want = _shapes(mongod, ELEM_INDEXES, q)
    assert len(want) == 1
    assert _shapes(rust_mongo, ELEM_INDEXES, q) == want
    for q in [
        {"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}}}, "a": 3}, {"b": 5}], "z": None},
        {"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}, "f": None}}}, {"b": 5}], "z": None},
    ]:
        want = _shapes(mongod, ELEM_INDEXES, q)
        assert len(want) == 1
        assert _shapes(rust_mongo, ELEM_INDEXES, q) == want

    def plans(client: Any, q: dict) -> list:
        return [len(e["creationExecStats"]) for e in _cached(client, ELEM_INDEXES, q)]

    q = {"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}}}, "a": 3}, {"b": 5}], "z": None}
    assert plans(rust_mongo, q) == plans(mongod, q) == [6]


@pytest.mark.backlog_fixed("RM-910")
def test_an_object_elem_match_or_branch_reports_its_size(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's sizes on macOS arm64 (measured 2026-12-06): 6769,
    15940 with `a: 3` in the branch, 7431 with a second inner clause. This
    server left `estimatedSizeBytes` out."""
    only_on("darwin", why="RM-341 sizes entries with macOS arm64's layout")
    only_on("arm64", why="RM-341 sizes entries with macOS arm64's layout")
    for q, size in [
        ({"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}}}}, {"b": 5}], "z": None}, 6769),
        ({"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}}}, "a": 3}, {"b": 5}], "z": None}, 15940),
        ({"$or": [{"d": {"$elemMatch": {"e": {"$lt": 3}, "f": None}}}, {"b": 5}], "z": None}, 7431),
    ]:
        sizes = [e.get("estimatedSizeBytes") for e in _cached(mongod, ELEM_INDEXES, q)]
        assert sizes == [size]
        assert [e.get("estimatedSizeBytes") for e in _cached(rust_mongo, ELEM_INDEXES, q)] == sizes
