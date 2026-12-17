"""Gap test for a `$geoWithin: {$centerSphere}` over a `2d` index, found
while proving RM-390's delete order (2026-12-17)."""

from __future__ import annotations

import random
from typing import Any

import pytest


def _matched(client: Any, indexed: bool) -> list:
    rng = random.Random(7)
    db = client["rm_center_sphere_2d"]
    db.drop_collection("c")
    db.c.insert_many(
        [{"_id": i, "b": [rng.uniform(-20, 80), rng.uniform(-10, 100)]} for i in range(450)]
    )
    if indexed:
        db.c.create_index([("b", "2d")])
    query = {"b": {"$geoWithin": {"$centerSphere": [[30, 40], 0.6]}}}
    return sorted(d["_id"] for d in db.c.find(query))


@pytest.mark.backlog_fixed("RM-10045")
@pytest.mark.parametrize("indexed", [False, True])
def test_a_center_sphere_over_a_2d_index_selects_what_mongod_selects(
    rust_mongo: Any, mongod_rs: Any, indexed: bool
) -> None:
    """Over 450 random points, `$geoWithin: {$centerSphere: [[30, 40], 0.6]}`
    through a `2d` index selected 213 on mongod 8.2.11 and 208 here."""
    theirs = _matched(mongod_rs, indexed)
    assert _matched(rust_mongo, indexed) == theirs
