"""What a `$lookup` joins on, and a null match on an array position,
compared with mongod 8.2.11 (a one-member replica set, macOS arm64).
"""

from __future__ import annotations

from typing import Any

import bson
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


@pytest.mark.backlog_fixed("RM-904")
def test_a_local_field_through_an_array_of_objects_joins(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 joins on the value each element of the array has at
    the rest of the `localField` path; this server matched nothing."""
    assert _joined(rust_mongo) == _joined(mongod_rs)


NESTED: list[dict] = [
    {"w": [{"y": 1}, {"y": 2}]},
    {"w": [{"y": [1, 2]}, {}]},
    {"w": [{"y": []}, {"y": 1}]},
    {"w": [{"y": []}]},
    {"w": [{}]},
    {"w": []},
    {"w": [5, {"y": 1}]},
    {"w": [[{"y": 1}]]},
    {"w": [{"y": [[1]]}]},
    {"w": {"y": [[]]}},
    {"w": [[[1]]]},
    {"w": [{"0": 1, "00": 2, "y": 3}]},
    {"w": {"y": [{"z": 1}, {"z": [2]}]}},
    {"w": [{"y": None}]},
    {},
]
PLAIN: list[dict] = [
    {"b": v} for v in (1, 2, None, 5, [1], [], [[1]], [[]], [None], [1, 2], {"z": 1})
] + [{}]


def _each_form(
    client: Any,
    local: tuple[list[dict], list[str]],
    foreign: tuple[list[dict], str],
    **options: Any,
) -> dict:
    """The `_id`s each local document joins, for each path: without and with
    an index on the foreign field, and through a `pipeline`."""
    client.drop_database("rm904each")
    db = client.rm904each
    (docs, paths), (others, field) = local, foreign
    db.c.insert_many([{"_id": n, **d} for n, d in enumerate(docs)])
    for name in ("plain", "indexed"):
        db[name].insert_many([{"_id": n, **d} for n, d in enumerate(others)])
    db.indexed.create_index(field)

    def joined(spec: dict, n: int) -> list:
        stages = [{"$match": {"_id": n}}, {"$lookup": spec}]
        (row,) = db.c.aggregate(stages, **options)
        return sorted(d["_id"] for d in row["o"])

    out = {}
    for path in paths:
        for name in ("plain", "indexed"):
            spec = {"from": name, "localField": path, "foreignField": field, "as": "o"}
            piped = {**spec, "pipeline": [{"$match": {"_id": {"$gte": 0}}}]}
            for form, s in (("equality", spec), ("pipeline", piped)):
                for n in range(len(docs)):
                    out[path, name, form, n] = mongo_answer(lambda s=s, n=n: joined(s, n))
    return out


@pytest.mark.backlog_fixed("RM-904")
def test_the_values_a_local_path_joins_on(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Missing, empty and nested values, and array positions (`00` is a
    field name), each joined as mongod 8.2.11 joins them."""
    local = (NESTED, ["w", "w.y", "w.y.z", "w.0", "w.00", "w.y.0", "w.0.y"])
    theirs = _each_form(mongod_rs, local, (PLAIN, "b"))
    assert {answer[0] for answer in theirs.values()} == {"ok"}
    assert _each_form(rust_mongo, local, (PLAIN, "b")) == theirs


@pytest.mark.backlog_fixed("RM-1050")
@pytest.mark.parametrize("field", ["w", "w.y", "w.y.z"])
def test_a_foreign_field_goes_through_arrays(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
    field: str,
) -> None:
    """mongod 8.2.11 matches `foreignField` as a query does. With no index,
    or with a `pipeline`, this server did not go through an array on the
    path, so values in one did not join and a null wrongly did."""
    theirs = _each_form(mongod_rs, (PLAIN, ["b"]), (NESTED, field))
    assert {answer[0] for answer in theirs.values()} == {"ok"}
    assert _each_form(rust_mongo, (PLAIN, ["b"]), (NESTED, field)) == theirs


LITERALS: list[dict] = [
    {"b": v}
    for v in ("abc", "ABC", ["x", "ABC"], bson.Regex("^a"), [bson.Regex("^a"), 1], {"$x": 1}, 1)
]


@pytest.mark.backlog_fixed("RM-1051")
def test_a_regex_or_a_dollar_document_joins_its_equal(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """Over an index this server ran a local regex as a pattern and refused
    `{$x: 1}` as an unknown operator (2); mongod 8.2.11 compares both."""
    theirs = _each_form(mongod_rs, (LITERALS, ["b"]), (LITERALS, "b"))
    assert {answer[0] for answer in theirs.values()} == {"ok"}
    assert _each_form(rust_mongo, (LITERALS, ["b"]), (LITERALS, "b")) == theirs


@pytest.mark.backlog_fixed("RM-1052")
def test_an_indexed_join_follows_the_collation(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """An index on `foreignField` made this server compare strings without
    the aggregate's collation; mongod 8.2.11 joins `abc` to `ABC`."""
    options = {"collation": {"locale": "en", "strength": 2}}
    theirs = _each_form(mongod_rs, (LITERALS, ["b"]), (LITERALS, "b"), **options)
    assert theirs["b", "indexed", "equality", 0] == ("ok", [0, 1, 2])
    assert _each_form(rust_mongo, (LITERALS, ["b"]), (LITERALS, "b"), **options) == theirs


def _null_at_a_position(client: Any) -> dict:
    client.drop_database("rm1049")
    db = client.rm1049
    values = [[], [None], [5], [1, 2], [{}], {"y": []}, {"y": [None]}, 5]
    db.c.insert_many([{"_id": n, "w": v} for n, v in enumerate(values)])
    tests = ({"$eq": None}, {"$in": [None, 1]}, {"$ne": None})
    return {
        (path, next(iter(t))): mongo_answer(
            lambda path=path, t=t: [d["_id"] for d in db.c.find({path: t}).sort("_id")]
        )
        for path in ("w.0", "w.0.y", "w.y.0")
        for t in tests
    }


@pytest.mark.backlog_fixed("RM-1049")
def test_a_null_match_on_an_array_position(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """This server matched null where the array had no such
    position, or held a scalar there for the rest of the path; mongod
    8.2.11 does not."""
    assert _null_at_a_position(rust_mongo) == _null_at_a_position(mongod_rs)
