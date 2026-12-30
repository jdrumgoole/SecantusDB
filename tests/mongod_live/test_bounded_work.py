"""Filters whose cost was not bounded by their size, and the geometry they
share code with, against mongod 8.2.

An array equality on k fields of a compound index built 2^k keys, a compound
`2d` index multiplied its fields' arrays together, rings nested in a polygon
recursed once a ring, and no limit stopped any of it (issues #2954, #2982,
#1993 and #2983; measured 8.2.12, 2026-12-30). Polygons whose rings overlap,
nest or lie outside the first were taken; which side of an edge a point on it
falls was not S2's.
"""

from __future__ import annotations

import random
import time
from typing import Any

import pymongo
import pytest
from bson.decimal128 import Decimal128
from bson.son import SON

from tests.mongod_live.conftest import same


def _answer(run: Any) -> Any:
    try:
        return run()
    except pymongo.errors.OperationFailure as e:
        return (e.code, (e.details or {}).get("errmsg"))


def _fresh(client: Any, name: str) -> Any:
    client.drop_database(name)
    return client[name]


def _box(x: float, y: float, w: float, h: float) -> list:
    return [[x, y], [x + w, y], [x + w, y + h], [x, y + h], [x, y]]


_OUTER = _box(-10, -10, 20, 20)

_RINGS = {
    "a hole": [_OUTER, _box(1, 1, 2, 2)],
    "a hole wound the other way": [_OUTER, _box(1, 1, 2, 2)[::-1]],
    "a hole outside": [_OUTER, _box(20, 1, 2, 2)],
    "a hole across the edge": [_OUTER, _box(8, 1, 5, 2)],
    "holes that cross": [_OUTER, _box(1, 1, 3, 3), _box(2, 2, 3, 3)],
    "a hole in a hole": [_OUTER, _box(1, 1, 5, 5), _box(2, 2, 1, 1)],
    "the same hole twice": [_OUTER, _box(1, 1, 2, 2), _box(1, 1, 2, 2)],
    "holes that share an edge": [_OUTER, _box(1, 1, 2, 2), _box(3, 1, 2, 2)],
    "holes that share a corner": [_OUTER, _box(1, 1, 2, 2), _box(3, 3, 2, 2)],
    "one vertex": [[[1, 1]]],
    "one vertex, four times": [[[1, 1], [1, 1], [1, 1], [1, 1]]],
    "two vertices": [[[0, 0], [1, 1], [1, 1], [0, 0]]],
    "no vertex": [[]],
    "two vertices, by turns": [[[0, 0], [1, 1], [0, 0], [1, 1], [0, 0]]],
    "a vertex twice": [[[0, 0], [5, 0], [5, 5], [2, 2], [5, 0], [0, 5], [0, 0]]],
    "a vertex twice running": [[[0, 0], [5, 0], [5, 0], [5, 5], [0, 5], [0, 0]]],
    "edges that cross": [[[0, 0], [5, 5], [5, 0], [0, 5], [0, 0]]],
    "edges that cross, a vertex twice running": [[[0, 0], [0, 0], [5, 5], [5, 0], [0, 5], [0, 0]]],
    "not closed": [[[0, 0], [5, 5], [5, 0], [0, 5]]],
    "a longitude too far": [[[0, 0], [190.5, 0], [5, 5], [0, 0]]],
    "a decimal": [_box(9.8, 8.7, 0.1, 0.1), _box(1.1, 2.2, 0.3, 0.3)],
}


@pytest.mark.parametrize("operator", ["$geoWithin", "$geoIntersects"])
@pytest.mark.parametrize("rings", _RINGS)
def test_the_rings_of_a_polygon_are_checked(
    rust_mongo: Any, mongod_rs: Any, rings: str, operator: str
) -> None:
    def run(client: Any) -> Any:
        coll = client.bounded_rings.points
        if coll.count_documents({}) == 0:
            coll.insert_many(
                [{"_id": f"{x},{y}", "p": [x, y]} for x in range(-9, 10) for y in range(-9, 10)]
            )
        area = {"type": "Polygon", "coordinates": _RINGS[rings]}
        query = {"p": {operator: {"$geometry": area}}}
        return _answer(lambda: sorted(d["_id"] for d in coll.find(query)))

    same(run(rust_mongo), run(mongod_rs))


@pytest.mark.parametrize("ring", [[], [[1, 1]], [[0, 0], [5, 0], [5, 5]], [[0, 0], [1, 1], [0, 0]]])
def test_the_ring_of_a_big_polygon_is_checked(rust_mongo: Any, mongod_rs: Any, ring: list) -> None:
    area = {
        "type": "Polygon",
        "coordinates": [ring],
        "crs": {
            "type": "name",
            "properties": {"name": "urn:x-mongodb:crs:strictwinding:EPSG:4326"},
        },
    }

    def run(client: Any) -> Any:
        coll = client.bounded_rings.big
        coll.update_one({"_id": 1}, {"$set": {"p": [0, 0]}}, upsert=True)
        return _answer(lambda: list(coll.find({"p": {"$geoIntersects": {"$geometry": area}}})))

    same(run(rust_mongo), run(mongod_rs))


def test_a_point_on_the_edge_of_a_hole_is_on_one_side_of_it(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """Points on a hole's edges and corners: S2 gives each to the hole or to
    the polygon, by parity from one fixed point."""

    def run(client: Any) -> dict:
        db = _fresh(client, "bounded_edges")
        points = [(x, y) for x in range(-6, 7) for y in range(-6, 7)]
        db.pairs.insert_many([{"_id": f"{x},{y}", "p": [x, y]} for x, y in points])
        db.json.insert_many(
            [{"_id": f"{x},{y}", "p": {"type": "Point", "coordinates": [x, y]}} for x, y in points]
        )
        found = {}
        for x in (-3, 0, 1):
            for y in (-2, 0, -1):
                for w, h in ((1, 3), (2, 2), (3, 1)):
                    area = {"type": "Polygon", "coordinates": [_OUTER, _box(x, y, w, h)]}
                    for name in ("pairs", "json"):
                        for operator in ("$geoWithin", "$geoIntersects"):
                            cursor = db[name].find({"p": {operator: {"$geometry": area}}})
                            found[f"{x},{y},{w},{h} {name} {operator}"] = sorted(
                                d["_id"] for d in cursor
                            )
        return found

    same(run(rust_mongo), run(mongod_rs))


def test_shapes_that_share_an_edge(rust_mongo: Any, mongod_rs: Any) -> None:
    """Stored lines and polygons that lie along an area's edge or touch it."""
    shapes = [
        {"type": "Polygon", "coordinates": [_box(x, y, w, w)[::turn]]}
        for x in (-4, 0, 2)
        for y in (-4, 0, 2)
        for w in (2, 4)
        for turn in (1, -1)
    ]
    shapes += [
        {"type": "LineString", "coordinates": line}
        for line in (
            [[-3, -3], [-1, -1]],
            [[-4, -4], [4, 4]],
            [[-8, 1], [8, 1]],
            [[1, 1], [2, 3], [3, 1]],
            [[-7, -7], [-6, -5]],
        )
    ]
    areas = [
        [_box(-4, -4, 8, 8)],
        [_box(0, 0, 4, 4)],
        [_box(-4, -4, 8, 8), _box(0, 0, 2, 2)],
        [_box(-6, -6, 12, 12), _box(-4, -4, 2, 2), _box(2, 2, 2, 2)],
    ]

    def run(client: Any) -> dict:
        db = _fresh(client, "bounded_shapes")
        db.c.insert_many([{"_id": i, "g": shape} for i, shape in enumerate(shapes)])
        return {
            f"{i} {operator}": sorted(
                d["_id"]
                for d in db.c.find(
                    {"g": {operator: {"$geometry": {"type": "Polygon", "coordinates": rings}}}}
                )
            )
            for i, rings in enumerate(areas)
            for operator in ("$geoWithin", "$geoIntersects")
        }

    same(run(rust_mongo), run(mongod_rs))


_TRAILING = [1, 2, 3, [1, 2], [2, 1], [1, 1], [3], [], [5, 1, 3], None, "x", {"q": 1}]


@pytest.mark.parametrize("key", [[("loc", "2d"), ("a", 1)], [("loc", "2d"), ("a", 1), ("b", -1)]])
def test_a_2d_index_with_arrays_in_its_other_fields(
    rust_mongo: Any, mongod_rs: Any, key: list
) -> None:
    """One entry a document, the array whole in it: which documents, in which
    order, and how many keys and documents were read."""
    rng = random.Random(7)
    docs = []
    for i in range(60):
        doc: dict[str, Any] = {"_id": i, "loc": [rng.randint(-3, 3), rng.randint(-3, 3)]}
        for field in ("a", "b"):
            if rng.random() < 0.85:
                doc[field] = rng.choice(_TRAILING)
        docs.append(doc)
    areas: list[dict] = [
        {"$near": [0, 0]},
        {"$geoWithin": {"$center": [[0, 0], 2]}},
        {"$geoWithin": {"$box": [[-2, -2], [1, 2]]}},
        {"$near": [1, 1], "$maxDistance": 2},
    ]
    others: list[dict] = [
        {},
        {"a": 1},
        {"a": [1, 2]},
        {"a": {"$gt": 1}},
        {"a": None},
        {"a": 1, "b": 2},
        {"a": {"$in": [1, 3]}},
        {"b": 3},
    ]

    def run(client: Any) -> dict:
        db = _fresh(client, "bounded_flat")
        db.c.create_index(key, name="ix")
        db.c.insert_many(docs)
        found = {}
        for i, area in enumerate(areas):
            for j, other in enumerate(others):
                query = {"loc": area, **other}
                stats = db.command(
                    "explain", {"find": "c", "filter": query}, verbosity="executionStats"
                )["executionStats"]
                found[f"{i},{j}"] = (
                    [d["_id"] for d in db.c.find(query)],
                    [d["_id"] for d in db.c.find(query, hint="ix")],
                    stats["totalKeysExamined"],
                    stats["totalDocsExamined"],
                )
        return found

    same(run(rust_mongo), run(mongod_rs))


def test_array_equality_on_many_index_fields(rust_mongo: Any, mongod_rs: Any) -> None:
    """31 fields: 2^31 keys were built before the index was opened."""
    fields = [f"f{i}" for i in range(31)]

    def run(client: Any) -> list:
        db = _fresh(client, "bounded_product")
        db.c.create_index([(f, 1) for f in fields], name="ix")
        db.c.create_index([(f, 1) for f in reversed(fields)], name="ix2")
        db.c.insert_many(
            [
                {"_id": 1, **dict.fromkeys(fields, 1)},
                {"_id": 2, **dict.fromkeys(fields[1:], 2), "f0": [1, 2]},
                {"_id": 3, **dict.fromkeys(fields, 1), "f0": [1, 2]},
            ]
        )
        every = {f: [1, 2] for f in fields}
        one = {**dict.fromkeys(fields, 1), "f0": [1, 2]}
        return [
            [d["_id"] for d in db.c.find(q, max_time_ms=20_000).sort("zz", 1)] for q in (every, one)
        ]

    same(run(rust_mongo), run(mongod_rs))


def test_a_2d_index_does_not_multiply_its_arrays(rust_mongo: Any, mongod_rs: Any) -> None:
    """Three arrays of 1,000: a thousand million keys, for a document that was
    stored with one."""

    def run(client: Any) -> list:
        db = _fresh(client, "bounded_arrays")
        db.c.create_index([("loc", "2d"), ("a", 1), ("b", 1), ("c", 1)])
        many = list(range(1_000))
        db.c.insert_one({"_id": 1, "loc": [0, 0], "a": many, "b": many, "c": many})
        return [
            [d["_id"] for d in db.c.find({"loc": area}, max_time_ms=20_000)]
            for area in ({"$near": [0, 0]}, {"$geoWithin": {"$center": [[0, 0], 1]}})
        ]

    same(run(rust_mongo), run(mongod_rs))


def _nested(n: int) -> list:
    halves = [20.0 - i * (19.0 / n) for i in range(n)]
    return [_box(-h, -h, 2 * h, 2 * h) for h in halves]


def test_rings_nested_a_thousand_deep(rust_mongo: Any, mongod_rs: Any) -> None:
    """In one polygon they are refused; as polygons of their own they are not,
    and each lies in the one before it."""

    def run(client: Any) -> list:
        db = _fresh(client, "bounded_nested")
        db.c.create_index([("p", "2dsphere")])
        db.c.insert_one({"_id": 1, "p": {"type": "Point", "coordinates": [0, 0]}})
        rings = _nested(1_000)
        areas = [
            {"type": "Polygon", "coordinates": rings},
            {"type": "MultiPolygon", "coordinates": [[ring] for ring in rings]},
        ]
        return [
            _answer(
                lambda area=area: [
                    d["_id"] for d in db.c.find({"p": {"$geoWithin": {"$geometry": area}}})
                ]
            )
            for area in areas
        ]

    same(run(rust_mongo), run(mongod_rs))


def test_max_time_ends_the_reading_of_a_query(rust_mongo: Any) -> None:
    """A filter is read and planned before a document is: both look at the
    clock. (How far mongod gets in the same time is its own affair.)"""
    db = _fresh(rust_mongo, "bounded_time")
    db.c.insert_one({"x": 1})
    slow = {
        "branches": {"$or": [{f"p{i}": 1} for i in range(200_000)]},
        "rings": {
            "p": {"$geoWithin": {"$geometry": {"type": "Polygon", "coordinates": _nested(8_000)}}}
        },
    }
    for name, query in slow.items():
        started = time.monotonic()
        code = _answer(lambda query=query: list(db.c.find(query, max_time_ms=50)))
        assert code[0] == 50, (name, str(code)[:200])
        assert time.monotonic() - started < 15, name


_NUMBERS = [
    1e308,
    -1e308,
    float("inf"),
    float("nan"),
    2.0**63,
    -(2.0**63),
    1.5,
    9.8,
    -1,
    0,
    Decimal128("1E+30"),
    Decimal128("1.5"),
    Decimal128("NaN"),
    Decimal128("-0"),
]


@pytest.mark.parametrize("stage", ["$limit", "$skip"])
@pytest.mark.parametrize("number", _NUMBERS, ids=str)
def test_the_number_of_a_limit_or_a_skip(
    rust_mongo: Any, mongod_rs: Any, stage: str, number: Any
) -> None:
    def run(client: Any) -> Any:
        coll = client.bounded_numbers.c
        coll.update_one({"_id": 1}, {"$set": {"x": 1}}, upsert=True)
        return _answer(lambda: list(coll.aggregate([SON([(stage, number)])])))

    same(run(rust_mongo), run(mongod_rs))
