"""RM-1102's remainder: the planning checks of shapes the enumerator port
does not model, against mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.opdebug import logged, no_timed_yields
from tests.backlog.test_rm_355_364 import _enumerated_setup, _line


@pytest.mark.backlog_fixed("RM-1102")
def test_an_elem_match_through_a_path_index_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11's line for `{x: {$elemMatch: {e: {$gt: 1}}}, y: 1}`
    over `x.e_1` and `y_1` carries `numInterruptChecks` 8 (measured
    2026-12-10); this server's line prints none."""
    answers = {}
    for server, client, is_mongod in (("rust", rust_mongo, False), ("mongod", mongod_rs, True)):
        with no_timed_yields(client):
            lines, _ = logged(
                client,
                is_mongod,
                _enumerated_setup(["x.e", "y"]),
                lambda d: list(d.c.find({"x": {"$elemMatch": {"e": {"$gt": 1}}}, "y": 1})),
                keep=frozenset({"find"}),
            )
        answers[server] = _line(lines, "find").get("numInterruptChecks")
    assert answers["mongod"] is not None
    assert answers["rust"] == answers["mongod"]


def _checks(client: Any, is_mongod: bool, indexes: list, query: dict, **find: Any) -> Any:
    """`numInterruptChecks` of the `find` of `query` over `indexes`: a
    `{keys, opts}` entry makes an index with options, as `create_index`
    takes them."""

    def setup(d: Any) -> None:
        d.c.insert_many(
            [
                {
                    "_id": n,
                    "x": n,
                    "y": n % 3,
                    "z": n % 2,
                    "w": n % 4,
                    "s": "ab"[n % 2],
                    "g": {"type": "Point", "coordinates": [n % 5, n % 3]},
                }
                for n in range(12)
            ]
        )
        for ix in indexes:
            if isinstance(ix, dict):
                d.c.create_index(ix["keys"], **ix.get("opts", {}))
            else:
                d.c.create_index(ix)

    def run(d: Any) -> list:
        cursor = d.c.find(query, hint=find["hint"]) if "hint" in find else d.c.find(query)
        if "collation" in find:
            cursor = cursor.collation(find["collation"])
        if "sort" in find:
            cursor = cursor.sort(find["sort"])
        return list(cursor)

    with no_timed_yields(client):
        lines, _ = logged(client, is_mongod, setup, run, keep=frozenset({"find"}))
    return _line(lines, "find").get("numInterruptChecks")


_EN = {"locale": "en"}
_MODELLED: dict[str, tuple[list, dict, dict]] = {
    "a hint beside a rooted $or": (
        [[("x", 1), ("y", 1)]],
        {"$or": [{"x": 3, "y": 1}, {"x": 5}]},
        {"hint": "x_1_y_1"},
    ),
    "a hint whose leaves merge into one scan": (
        ["x"],
        {"$or": [{"x": 3}, {"x": {"$gt": 8}}]},
        {"hint": "x_1"},
    ),
    "a hint that leaves a branch without an index": (
        ["x", "y"],
        {"$or": [{"x": 3}, {"y": 1}]},
        {"hint": "x_1"},
    ),
    "an equality over a hashed field": ([[("x", "hashed")], "y"], {"x": 3, "y": 1}, {}),
    "a range over a hashed field": ([[("x", "hashed")], "y"], {"x": {"$gt": 3}, "y": 1}, {}),
    "a hashed field first in a compound index": (
        [[("x", "hashed"), ("y", 1)], "z"],
        {"x": 3, "y": 1, "z": 0},
        {},
    ),
    "two predicates of one object-form $elemMatch": (
        ["x.e", "x.f", "y"],
        {"x": {"$elemMatch": {"e": {"$gt": 1}, "f": 1}}, "y": 1},
        {},
    ),
    "an $elemMatch in an $or": (
        ["x.e", "y"],
        {"$or": [{"x": {"$elemMatch": {"e": {"$gt": 1}}}}, {"y": 1}]},
        {},
    ),
    "a compound index over an $elemMatch path": (
        [[("x.e", 1), ("y", 1)]],
        {"x": {"$elemMatch": {"e": {"$gt": 1}}}, "y": 1},
        {},
    ),
    "a wildcard index beside a plain one": (
        [[("$**", 1)], "y"],
        {"x": 3, "y": 1},
        {},
    ),
    "a wildcard index over three paths": ([[("$**", 1)]], {"x": 3, "z": 1, "w": 1}, {}),
    "a hinted wildcard index": ([[("$**", 1)], "y"], {"x": 3, "y": 1}, {"hint": "$**_1"}),
    "a wildcard index over a range": ([[("$**", 1)], "y"], {"x": {"$gt": 3}, "y": 1}, {}),
    "a wildcard index in an $or of two paths": (
        [[("$**", 1)]],
        {"$or": [{"x": 3}, {"z": 1}]},
        {},
    ),
    "a geo index beside a plain one": (
        [[("g", "2dsphere")], "y"],
        {"g": {"$geoWithin": {"$centerSphere": [[0, 0], 1]}}, "y": 1},
        {},
    ),
    "a compound geo index": (
        [[("y", 1), ("g", "2dsphere")], "z"],
        {"g": {"$geoWithin": {"$centerSphere": [[0, 0], 1]}}, "y": 1, "z": 1},
        {},
    ),
    "collated indexes under the query's collation": (
        [{"keys": "x", "opts": {"collation": _EN}}, {"keys": "y", "opts": {"collation": _EN}}],
        {"x": 3, "y": 1},
        {"collation": _EN},
    ),
    "a collated index and a string predicate": (
        [{"keys": "s", "opts": {"collation": _EN}}, {"keys": "y", "opts": {"collation": _EN}}],
        {"s": "a", "y": 1},
        {},
    ),
    "collated indexes under no collation, numbers only": (
        [{"keys": "x", "opts": {"collation": _EN}}, "y"],
        {"x": 3, "y": 1},
        {},
    ),
}


@pytest.mark.backlog_fixed("RM-1102")
@pytest.mark.parametrize("shape", list(_MODELLED))
def test_the_modelled_shapes_count_mongods_interrupt_checks(
    shape: str, rust_mongo: Any, mongod_rs: Any
) -> None:
    """Each shape the enumerator port now models, whose `numInterruptChecks`
    mongod 8.2.11 prints (measured 2026-12-10)."""
    indexes, query, find = _MODELLED[shape]
    want = _checks(mongod_rs, True, indexes, query, **find)
    assert want is not None
    assert _checks(rust_mongo, False, indexes, query, **find) == want


_WILD = [("$**", 1)]


@pytest.mark.backlog_fixed("RM-1102")
def test_a_wildcard_index_under_an_or_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 counts 7 checks for `{$or: [{x: 3}, {x: {$gt: 8}}]}`
    over `$**`, and 11 for `{$or: [{x: 3}, {y: 1}]}` over `$**` and `y_1`
    (measured 2026-12-10). A branch read through a wildcard entry is no
    index of the list the subplanner composes from, so the composition fails
    and the whole `$or` is planned again: every plan its enumerator offers,
    the leaves of one path joined into one scan, a pair of `$**` entries
    counted but never built. A plain index beside the wildcard wins a tie
    with it, as its shorter key does in the trial."""
    for query, indexes in (
        ({"$or": [{"x": 3}, {"x": {"$gt": 8}}]}, [_WILD]),
        ({"$or": [{"x": 3}, {"y": 1}]}, [_WILD, "y"]),
        ({"$or": [{"x": 3}, {"y": 1}]}, [_WILD]),
        ({"$or": [{"x": 3}, {"y": 1}, {"z": 0}]}, [_WILD]),
        ({"$or": [{"y": 1}, {"y": 2}]}, [_WILD, "y"]),
        ({"$or": [{"x": 3}, {"x": {"$gt": 8}}]}, [_WILD, "x"]),
        ({"$or": [{"x": 3, "y": 1}, {"z": 0}]}, [_WILD]),
        ({"$or": [{"x": 3, "y": 1}, {"z": 0}]}, [_WILD, "y"]),
        ({"$or": [{"x": 3}, {"z": 0}], "y": 1}, [_WILD, "z"]),
        ({"$or": [{"x": 3}, {"x": {"$gt": 8}}], "y": 1}, [_WILD, "x"]),
        ({"$or": [{"x": 3}, {"y": 1}], "z": 0}, [_WILD, [("y", 1), ("z", 1)]]),
    ):
        want = _checks(mongod_rs, True, indexes, query)
        assert want is not None
        assert _checks(rust_mongo, False, indexes, query) == want, (query, indexes)


@pytest.mark.backlog_fixed("RM-1102")
def test_a_near_counts_the_one_scan_of_its_geo_index(rust_mongo: Any, mongod_rs: Any) -> None:
    """A `$near` / `$nearSphere` is a mandatory predicate: the enumerator is
    left the one index that serves it, whatever else the query names, and
    mongod 8.2.11 counts 5 checks for each of these (measured 2026-12-10)."""
    point = {"$geometry": {"type": "Point", "coordinates": [1, 1]}}
    geo = [("g", "2dsphere")]
    for query, indexes in (
        ({"g": {"$near": point}}, [geo]),
        ({"g": {"$near": point}, "y": 1}, [geo, "y"]),
        ({"g": {"$nearSphere": point}, "y": 1}, [geo, "y"]),
        ({"g": {"$near": point}, "y": 1, "z": 0}, [geo, "y", "z"]),
        ({"g": {"$near": point}, "y": 1}, [[("g", "2dsphere"), ("y", 1)]]),
        ({"$or": [{"y": 1}, {"y": 2}], "g": {"$near": point}}, [geo, "y"]),
    ):
        want = _checks(mongod_rs, True, indexes, query)
        assert want == 5
        assert _checks(rust_mongo, False, indexes, query) == want, (query, indexes)


@pytest.mark.backlog_fixed("RM-1102")
def test_a_pair_of_wildcard_entries_is_no_intersection(rust_mongo: Any, mongod_rs: Any) -> None:
    """`$**` indexes are prohibited from `AND_SORTED` and `AND_HASH`
    (`buildIndexedAnd`): mongod 8.2.11 lists no intersection for `{x: 3, y:
    1}` over `$**` and `y_1`, and `FETCH <- IXSCAN y_1` is the third plan."""

    def plans(client: Any) -> list[str]:
        client.drop_database("rm1102")
        col = client.rm1102.c
        col.insert_many([{"_id": n, "x": n, "y": n % 3} for n in range(300)])
        col.create_index(_WILD)
        col.create_index("y")
        got = client.rm1102.command(
            "explain", {"find": "c", "filter": {"x": 3, "y": 1}}, verbosity="queryPlanner"
        )["queryPlanner"]
        return sorted(
            [p["inputStage"]["indexName"] for p in [got["winningPlan"], *got["rejectedPlans"]]]
        )

    assert plans(rust_mongo) == plans(mongod_rs) == ["$**_1", "$**_1", "y_1"]


@pytest.mark.backlog_fixed("RM-1102")
def test_a_plain_index_wins_a_tie_with_a_wildcard_entry(rust_mongo: Any, mongod_rs: Any) -> None:
    """`getIndexBoundsScore` skips the entry's `$_path` as no part of the key
    but counts it in the key's length, so the shorter `x_1` is the winner of
    `{x: 3}` over `$**` and `x_1` on mongod 8.2.11, which this server
    chose the wildcard entry for."""

    def winner(client: Any) -> str:
        client.drop_database("rm1102b")
        col = client.rm1102b.c
        col.insert_many([{"_id": n, "x": n} for n in range(300)])
        col.create_index(_WILD)
        col.create_index("x")
        got = client.rm1102b.command(
            "explain", {"find": "c", "filter": {"x": 3}}, verbosity="queryPlanner"
        )["queryPlanner"]
        return got["winningPlan"]["inputStage"]["indexName"]

    assert winner(rust_mongo) == winner(mongod_rs) == "x_1"


@pytest.mark.backlog_fixed("RM-1102")
def test_a_contained_or_of_conjunctions_beside_an_indexed_clause_counts_its_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 counts 29 checks for `{$or: [{x: 3, y: 1}, {z: 0}], w:
    1}` over `$**` and `w_1` created in that order, and 30 over `w_1` and
    `$**` (measured 2026-12-10, 2026-12-11): the access planner builds the
    root's children by the lowest index each uses and gives the `AND` up at
    an `$or` it cannot build (two scans of `$**` entries, which may not be
    intersected), so the scan of the clause after it is never made."""
    query = {"$or": [{"x": 3, "y": 1}, {"z": 0}], "w": 1}
    for indexes in (
        [_WILD, "w"],
        ["w", _WILD],
        [_WILD, "w", "y"],
        ["y", "w", _WILD],
        [_WILD, "z", "w"],
    ):
        want = _checks(mongod_rs, True, indexes, query)
        assert want is not None
        assert _checks(rust_mongo, False, indexes, query) == want, indexes
    # A clause before the `$or` in the tree is no different: the order is the
    # indexes'.
    query = {"w": 1, "$or": [{"x": 3, "y": 1}, {"z": 0}]}
    for indexes in ([_WILD, "w"], ["w", _WILD]):
        want = _checks(mongod_rs, True, indexes, query)
        assert _checks(rust_mongo, False, indexes, query) == want, indexes


@pytest.mark.backlog_fixed("RM-1102")
def test_a_near_under_a_sort_counts_its_checks(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 counts 5 checks for `{g: {$near: ...}, y: 1}` sorted on
    `x` over `g_2dsphere` and `y_1` (measured 2026-12-11), as it does for
    the query with no sort: the sort stage is built above the one scan, and
    a sort on `y`, on `g` or on two fields changes nothing."""
    geo = [("g", "2dsphere")]
    point = {"$geometry": {"type": "Point", "coordinates": [1, 1]}}
    query = {"g": {"$near": point}, "y": 1}
    for indexes, sort in (
        ([geo, "y"], [("x", 1)]),
        ([geo, "y"], [("y", 1)]),
        ([geo, "y"], [("g", 1)]),
        ([geo, "y"], [("x", 1), ("y", 1)]),
        ([geo, "y", "x"], [("x", 1)]),
    ):
        want = _checks(mongod_rs, True, indexes, query, sort=sort)
        assert want == 5
        assert _checks(rust_mongo, False, indexes, query, sort=sort) == want, (indexes, sort)


@pytest.mark.backlog_fixed("RM-1102")
def test_a_near_under_a_hint_counts_its_checks(rust_mongo: Any, mongod_rs: Any) -> None:
    """A hint leaves the planner the hinted index alone. A `$near` hinted to
    its geo index makes the one scan, 5 checks, with a sort or without; a
    hint to an index that cannot serve it, or to none, is refused by the
    planner, whose `prepare` makes its one check all the same (4, where a
    `$natural` hint, refused before planning, makes 3); a hinted compound
    index no predicate leads into is read whole, with no scan built (4,
    and 5 beside `y: 1`). Measured 8.2.11, 2026-12-11."""
    geo = [("g", "2dsphere")]
    point = {"$geometry": {"type": "Point", "coordinates": [1, 1]}}
    both = {"g": {"$near": point}, "y": 1}
    lead = [[("y", 1), ("g", "2dsphere")]]
    for indexes, query, find, expected in (
        ([geo, "y"], both, {"hint": "g_2dsphere"}, 5),
        ([geo], {"g": {"$near": point}}, {"hint": "g_2dsphere"}, 5),
        ([geo, "y"], both, {"hint": "g_2dsphere", "sort": [("x", 1)]}, 5),
        ([geo, "y"], both, {"hint": "y_1"}, 4),
        ([geo, "y"], both, {"hint": "y_1", "sort": [("x", 1)]}, 4),
        ([geo, "y"], both, {"hint": "nope_1"}, 4),
        ([geo, "y"], both, {"hint": [("$natural", 1)]}, 3),
        (["y"], both, {}, 4),
        (["y"], both, {"sort": [("x", 1)]}, 4),
        (lead, {"g": {"$near": point}}, {}, 4),
        (lead, {"g": {"$near": point}}, {"hint": "y_1_g_2dsphere"}, 4),
        (lead, both, {"hint": "y_1_g_2dsphere", "sort": [("x", 1)]}, 5),
    ):
        want = _checks(mongod_rs, True, indexes, query, **find)
        assert want == expected, (indexes, query, find)
        assert _checks(rust_mongo, False, indexes, query, **find) == want, (indexes, query, find)
