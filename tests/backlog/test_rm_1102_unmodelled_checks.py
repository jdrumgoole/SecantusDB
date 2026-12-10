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


@pytest.mark.backlog("RM-1102")
def test_a_wildcard_index_under_an_or_counts_its_interrupt_checks(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 counts 7 checks for `{$or: [{x: 3}, {x: {$gt: 8}}]}`
    over `$**`, and 11 for `{$or: [{x: 3}, {y: 1}]}` over `$**` and `y_1`
    (measured 2026-12-10); a wildcard entry's scans
    under an `$or` that names one path twice, or a path another index has
    too, are not modelled, so this server prints none."""
    for query, indexes in (
        ({"$or": [{"x": 3}, {"x": {"$gt": 8}}]}, [[("$**", 1)]]),
        ({"$or": [{"x": 3}, {"y": 1}]}, [[("$**", 1)], "y"]),
    ):
        want = _checks(mongod_rs, True, indexes, query)
        assert want is not None
        assert _checks(rust_mongo, False, indexes, query) == want
