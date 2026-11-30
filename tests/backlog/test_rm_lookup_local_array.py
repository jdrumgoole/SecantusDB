"""Gap test for a `$lookup` whose `localField` goes through an array of
objects, compared with mongod 8.2.11 (a one-member replica set, macOS arm64).
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture


def _join(local: str, name: str) -> dict:
    return {"$lookup": {"from": "d", "localField": local, "foreignField": "b", "as": name}}


def _joined(client: Any) -> dict:
    client.drop_database("rm904lk")
    db = client.rm904lk
    db.d.insert_many([{"_id": n, "b": n} for n in (1, 2)])
    db.c.insert_one({"_id": 1, "a": 1, "w": [{"y": 1}], "v": {"y": [{"b": 2}]}})
    pipelines = {
        "array of objects": [_join("w.y", "z")],
        "array of objects below an object": [_join("v.y.b", "z")],
        "an earlier join's array": [_join("a", "k"), _join("k.b", "z")],
    }
    return {
        name: mongo_answer(lambda p=p: list(db.c.aggregate(p))) for name, p in pipelines.items()
    }


@pytest.mark.backlog("RM-904")
def test_a_local_field_through_an_array_of_objects_joins(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 joins on the value each element of the array has at
    the rest of the `localField` path; this server matches nothing."""
    assert _joined(rust_mongo) == _joined(mongod_rs)
