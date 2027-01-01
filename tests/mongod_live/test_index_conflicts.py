"""``createIndexes`` for an index like one the collection has: made again it is
no error, and one that differs only in options that do not say which index it is
is refused, each compared with mongod (measured 8.2.11, 2027-01-01)."""

from __future__ import annotations

import math
from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_command_options import _raw

ONE: list[dict[str, Any]] = [
    {},
    {"unique": True},
    {"sparse": True},
    {"hidden": True},
    {"expireAfterSeconds": 5},
    {"partialFilterExpression": {"a": 1}},
    {"collation": {"locale": "en"}},
    {"bits": 5},
    {"min": 1},
    {"max": 9},
    {"coarsestIndexedLevel": 3},
    {"textIndexVersion": 3},
    {"2dsphereIndexVersion": 3},
    {"default_language": "fr"},
    {"prepareUnique": True},
    {"expireAfterSeconds": math.nan},
    {"expireAfterSeconds": -1},
    {"expireAfterSeconds": "x"},
]
GEO: list[dict[str, Any]] = [
    {},
    {"2dsphereIndexVersion": 2},
    {"2dsphereIndexVersion": 3},
    {"finestIndexedLevel": 9},
    {"sparse": True},
    {"bits": 3},
]

CASES: list[tuple[dict[str, Any], dict[str, Any], list[dict[str, Any]]]] = [
    ({"a": 1}, {}, ONE),
    ({"a": 1}, {"bits": 5}, ONE),
    ({"a": 1}, {"expireAfterSeconds": 5}, ONE),
    ({"a": 1, "b": 1}, {}, [{"expireAfterSeconds": v} for v in (5, -1, "x")]),
    ({"g": "2d"}, {"bits": 20}, [{}, {"bits": 20}, {"min": -10}, {"bits": 26}]),
    ({"g": "2dsphere"}, {}, GEO),
    ({"a": "hashed"}, {}, [{}, {"bits": 3}]),
]


def _answer(reply: Any) -> Any:
    return reply if isinstance(reply, list) else reply["numIndexesAfter"]


@pytest.mark.parametrize(("key", "has", "asked"), CASES, ids=lambda v: repr(v)[:40])
def test_an_index_like_one_there_is(
    rust_mongo: Any,
    mongod: Any,
    key: dict[str, Any],
    has: dict[str, Any],
    asked: list[dict[str, Any]],
) -> None:
    def run(client: Any) -> list[Any]:
        out = []
        try:
            with _raw(client) as send:
                for options in asked:
                    for name in ("i", "other"):
                        send({"drop": "c"})
                        send({"createIndexes": "c", "indexes": [{"key": key, "name": "i", **has}]})
                        spec = {"key": key, "name": name, **options}
                        reply = send({"createIndexes": "c", "indexes": [spec]})
                        out.append((name, options, _answer(reply)))
        finally:
            client.drop_database("opts")
        return [repr(answer) for answer in out]

    same(run(rust_mongo), run(mongod))


def test_a_conflict_is_reported_before_a_bad_ttl(rust_mongo: Any, mongod: Any) -> None:
    bad: dict[str, Any] = {"key": {"z": 1}, "name": "z", "expireAfterSeconds": -1}
    hidden: dict[str, Any] = {"key": {"a": 1}, "name": "j", "hidden": True}
    requests = [
        [bad],
        [bad, hidden],
        [hidden, bad],
        [{"key": {"a": 1}, "name": "j", "expireAfterSeconds": -1}, {"key": {"z": 1}, "name": "z"}],
    ]

    def run(client: Any) -> list[Any]:
        try:
            with _raw(client) as send:
                send({"createIndexes": "c", "indexes": [{"key": {"a": 1}, "name": "i"}]})
                return [_answer(send({"createIndexes": "c", "indexes": r})) for r in requests]
        finally:
            client.drop_database("opts")

    same(run(rust_mongo), run(mongod))


def test_a_2dsphere_index_is_made_again(rust_mongo: Any) -> None:
    coll = rust_mongo.opts.geo
    try:
        assert coll.create_index([("g", "2dsphere")]) == "g_2dsphere"
        assert coll.create_index([("g", "2dsphere")]) == "g_2dsphere"
        assert len(coll.index_information()) == 2
    finally:
        rust_mongo.drop_database("opts")
