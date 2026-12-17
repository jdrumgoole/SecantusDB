"""The order a replica-set `deleteMany` through a `2d` / `2dsphere` region or
an `$in` of regexes removes documents in, against mongod 8.2.11.

mongod's batched multi-delete removes the documents its plan returns in
batches of `batchedDeletesTargetBatchDocs`, each batch last-read first, so
the change stream shows the plan's order through the batch boundaries
(RM-077). RM-390 streams these deletes (a budget spent part-way keeps what
it deleted); this holds the order they are removed in to mongod's, over
data with documents that hold several keys and documents the filter
rejects.
"""

from __future__ import annotations

import random
import re
import time
from typing import Any

import pytest

DOCS = 450


def _points(rng: random.Random, i: int) -> Any:
    if i % 11 == 0:
        return [[rng.uniform(0, 60), rng.uniform(0, 90)] for _ in range(3)]  # multikey 2d
    if i % 13 == 0:
        return "not a point"
    return [rng.uniform(-20, 80), rng.uniform(-10, 100)]


def _geometry(rng: random.Random, i: int) -> Any:
    if i % 11 == 0:
        x, y = rng.uniform(0, 50), rng.uniform(0, 70)
        return {
            "type": "Polygon",
            "coordinates": [[[x, y], [x + 8, y], [x + 8, y + 8], [x, y + 8], [x, y]]],
        }
    if i % 7 == 0:
        x, y = rng.uniform(0, 50), rng.uniform(0, 70)
        return {"type": "LineString", "coordinates": [[x, y], [x + 9, y + 6]]}
    return {"type": "Point", "coordinates": [rng.uniform(-20, 80), rng.uniform(-10, 85)]}


def _strings(rng: random.Random, i: int) -> Any:
    word = rng.choice(["s3", "s9", "t3", "s", "x9"]) + str(rng.randrange(40))
    if i % 9 == 0:
        return [word, rng.choice(["s3a", "zz", "s9b"])]
    if i % 17 == 0:
        return i
    return word


_SHAPES: dict[str, tuple[Any, list, dict]] = {
    "2d": (_points, [("b", "2d")], {"b": {"$geoWithin": {"$box": [[0, 0], [49.5, 100]]}}}),
    "2dsphere": (
        _geometry,
        [("b", "2dsphere")],
        {
            "b": {
                "$geoWithin": {
                    "$geometry": {
                        "type": "Polygon",
                        "coordinates": [[[0, -1], [60, -1], [60, 85], [0, 85], [0, -1]]],
                    }
                }
            }
        },
    ),
    "2d-center": (_points, [("b", "2d")], {"b": {"$geoWithin": {"$center": [[30, 40], 35]}}}),
    "2d-polygon": (
        _points,
        [("b", "2d")],
        {"b": {"$geoWithin": {"$polygon": [[0, 0], [60, 5], [55, 90], [5, 80]]}}},
    ),
    "2d-centersphere": (
        _points,
        [("b", "2d")],
        {"b": {"$geoWithin": {"$centerSphere": [[30, 40], 0.6]}}},
    ),
    "2dsphere-centersphere": (
        _geometry,
        [("b", "2dsphere")],
        {"b": {"$geoWithin": {"$centerSphere": [[30, 40], 0.6]}}},
    ),
    "2dsphere-multipolygon": (
        _geometry,
        [("b", "2dsphere")],
        {
            "b": {
                "$geoWithin": {
                    "$geometry": {
                        "type": "MultiPolygon",
                        "coordinates": [
                            [[[0, 0], [30, 0], [30, 40], [0, 40], [0, 0]]],
                            [[[40, 10], [75, 10], [75, 70], [40, 70], [40, 10]]],
                        ],
                    }
                }
            }
        },
    ),
    "in-regex": (
        _strings,
        [("b", 1)],
        {"b": {"$in": [re.compile("^s3"), re.compile("^s9"), "t30"]}},
    ),
    "in-regex-unanchored": (_strings, [("b", 1)], {"b": {"$in": [re.compile("3")]}}),
}


def _deleted_in_order(client: Any, shape: str) -> tuple:
    make, index, query = _SHAPES[shape]
    rng = random.Random(shape)
    db = client["live_delete_order"]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i, "b": make(rng, i)} for i in range(DOCS)])
    db.c.create_index(index)
    with db.c.watch(max_await_time_ms=100) as stream:
        n = db.c.delete_many(query).deleted_count
        out: list = []
        deadline = time.monotonic() + 20
        while len(out) < n and time.monotonic() < deadline:
            ev = stream.try_next()
            if ev is not None:
                out.append(ev["documentKey"]["_id"])
    return n, out


@pytest.mark.parametrize("shape", list(_SHAPES))
def test_a_delete_through_a_geo_region_or_regex_in_removes_in_mongods_order(
    rust_mongo: Any, mongod_rs: Any, shape: str
) -> None:
    theirs = _deleted_in_order(mongod_rs, shape)
    assert 0 < theirs[0] < DOCS, theirs
    assert len(theirs[1]) == theirs[0], theirs
    assert _deleted_in_order(rust_mongo, shape) == theirs
