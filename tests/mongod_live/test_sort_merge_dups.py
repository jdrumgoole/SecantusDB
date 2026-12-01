"""What a SORT_MERGE counts as tested for a duplicate (RM-913).

mongod 8.2.11 tests every result of an `$or`'s branches, whatever their
indexes. The scans it explodes one index scan into meet no key twice, so it
tests theirs only when the index is multikey.
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest

from tests.mongod_live.conftest import same

_OR = {"$or": [{"a": 1}, {"c": 1}]}
_IN = {"a": {"$in": [1, 2]}}
_SHAPES: dict[str, dict] = {
    "or": {"filter": _OR},
    "or-limit": {"filter": _OR, "limit": 7},
    "or-skip-limit": {"filter": _OR, "skip": 3, "limit": 7},
    "or-backward": {"filter": _OR, "sort": {"b": -1}},
    "or-filtered": {"filter": {"$or": [{"a": 1, "d": {"$gt": 2}}, {"c": 1}]}},
    "or-covered": {"filter": {"$or": [{"a": 1}, {"a": 2}]}, "projection": {"_id": 0, "b": 1}},
    "or-disjoint": {"filter": {"$or": [{"a": 1, "b": 2}, {"a": 2, "b": 3}]}},
    "or-beside": {"filter": {**_OR, "d": {"$gt": 2}}},
    "or-contested": {"filter": {**_OR, "e": {"$gte": 0}}},
    "in": {"filter": _IN},
    "in-limit": {"filter": _IN, "limit": 7},
    "in-covered": {"filter": _IN, "projection": {"_id": 0, "a": 1, "b": 1}},
    "in-multikey": {"filter": {"m": {"$in": [1, 2]}}},
    "or-multikey": {"filter": {"$or": [{"m": 1}, {"c": 1}]}},
}


def _merges(stage: Any) -> list[tuple]:
    out = []
    if isinstance(stage, dict):
        if stage.get("stage") == "SORT_MERGE":
            out.append((stage.get("nReturned"), stage.get("dupsTested"), stage.get("dupsDropped")))
        for value in stage.values():
            out += _merges(value)
    elif isinstance(stage, list):
        for value in stage:
            out += _merges(value)
    return out


def _answer(client: Any, shape: dict) -> tuple:
    db = client[f"sort_merge_{uuid.uuid4().hex[:8]}"]
    try:
        for key in "acm":
            db.g.create_index([(key, 1), ("b", 1)])
        db.g.create_index("e")
        db.g.insert_many(
            [
                {"_id": i, "a": i % 4, "b": i % 5, "c": i % 3, "d": i % 7, "e": i, "m": [i % 4, 2]}
                for i in range(60)
            ]
        )
        find = {"find": "g", "sort": {"b": 1}, **shape}
        out = db.command("explain", find, verbosity="executionStats")
        explained = _merges(out["executionStats"]["executionStages"])
        # The profile's come from running the plan, not from explaining it.
        db.command("profile", 2)
        db.command({**find, "comment": "profiled"})
        db.command("profile", 0)
        [entry] = db["system.profile"].find({"command.comment": "profiled"})
        return explained, _merges(entry["execStats"])
    finally:
        client.drop_database(db.name)


@pytest.mark.mongod_live
@pytest.mark.parametrize("name", _SHAPES)
def test_a_sort_merge_counts_the_duplicates_mongod_does(
    name: str, rust_mongo: Any, mongod: Any
) -> None:
    same(_answer(rust_mongo, _SHAPES[name]), _answer(mongod, _SHAPES[name]))
