"""What a geo index's scan gives, and in what order, against mongod 8.2.

Measured 8.2.11, 2026-12-30: a document with several points in a `2d` index
comes at the first of them its scan reaches, which decides the rows a limit
keeps; the index says it is multikey and filters nothing on its keys; no
negation bounds the other field of a geo index; and the stages above a near
search count their works.
"""

from __future__ import annotations

import random
from typing import Any

import pytest

_KEPT = {
    "stage", "filter", "searchIntervals", "indexBounds", "inputStage", "inputStages",
    "keysExamined", "docsExamined", "works", "advanced", "needTime", "nReturned",
    "isEOF", "isMultiKey", "seeks", "totalKeysExamined", "totalDocsExamined",
    "executionStages", "minDistance", "maxDistance", "maxInclusive", "nBuffered",
}  # fmt: skip


def _plan(node: Any) -> Any:
    if isinstance(node, list):
        return [_plan(n) for n in node]
    if not isinstance(node, dict):
        return node
    return {
        k: v if k in ("filter", "indexBounds") else _plan(v) for k, v in node.items() if k in _KEPT
    }


def _answers(client: Any, key: list, docs: list, filters: list) -> list:
    client.drop_database("geo_order")
    db = client["geo_order"]
    db.c.create_index(key)
    db.c.insert_many(docs)
    out = []
    for flt, limit in filters:
        rows = [d["_id"] for d in db.c.find(flt, limit=limit)]
        explained = db.command(
            "explain", {"find": "c", "filter": flt, "limit": limit}, verbosity="executionStats"
        )
        out.append((flt, limit, rows, _plan(explained["executionStats"])))
    return out


def _point(rnd: random.Random) -> list[float]:
    return [round(rnd.uniform(-6, 6), rnd.randint(0, 3)) for _ in range(2)]


def _others(rnd: random.Random) -> Any:
    return rnd.choice([1, None, [1, 2], {"$gt": 1}, {"$in": [None, 2]}, {"$ne": 2}, {"$nin": [1]}])


@pytest.mark.parametrize("trailing", [False, True])
def test_a_2d_index_of_documents_with_several_points(
    mongod: Any, rust_mongo: Any, trailing: bool
) -> None:
    rnd = random.Random(int(trailing))
    docs = [
        {
            "_id": i,
            "g": [_point(rnd) for _ in range(rnd.randint(1, 3))] if i % 3 == 0 else _point(rnd),
            "a": rnd.choice([1, 2, 3, [1, 2], None]),
        }
        for i in range(60)
    ]
    filters = []
    for _ in range(40):
        geo = rnd.choice(
            [
                {"$near": _point(rnd)},
                {"$nearSphere": _point(rnd), "$maxDistance": 0.1},
                {"$geoWithin": {"$box": [_point(rnd), _point(rnd)]}},
                {"$geoWithin": {"$center": [_point(rnd), 4]}},
                {"$geoWithin": {"$polygon": [_point(rnd) for _ in range(3)]}},
            ]
        )
        flt = {"g": geo}
        if rnd.random() < 0.6:
            flt["a"] = _others(rnd)
        filters.append((flt, rnd.choice([0, 3])))
    key = [("g", "2d")] + ([("a", 1)] if trailing else [])
    for ours, theirs in zip(
        _answers(rust_mongo, key, docs, filters), _answers(mongod, key, docs, filters), strict=True
    ):
        assert ours == theirs


def test_the_other_field_of_a_2dsphere_index(mongod: Any, rust_mongo: Any) -> None:
    rnd = random.Random(3)
    # Many a point is the end of a line: as far from anywhere, so the order
    # the scan meets them in decides.
    docs: list[dict] = []
    for i in range(60):
        at = _point(rnd)
        shape = {"type": "LineString", "coordinates": [at, _point(rnd)]} if i % 2 else at
        docs.append({"_id": i, "g": shape, "a": rnd.choice([1, 2, [1, 2], None])})
        docs.append({"_id": 100 + i, "g": at, "a": docs[-1]["a"]})
    filters = []
    for _ in range(40):
        at = {"type": "Point", "coordinates": _point(rnd)}
        geo = rnd.choice(
            [
                {"$near": {"$geometry": at}},
                {"$nearSphere": {"$geometry": at, "$maxDistance": 400_000}},
                {"$geoWithin": {"$centerSphere": [_point(rnd), 0.05]}},
                {"$geoIntersects": {"$geometry": at}},
            ]
        )
        filters.append(({"g": geo, "a": _others(rnd)}, rnd.choice([0, 3])))
    key = [("g", "2dsphere"), ("a", -1)]
    for ours, theirs in zip(
        _answers(rust_mongo, key, docs, filters), _answers(mongod, key, docs, filters), strict=True
    ):
        assert ours == theirs
