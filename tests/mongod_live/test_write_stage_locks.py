"""The global locks of an `aggregate` that ends in `$out` or `$merge`: one for
each buffer its cursor stage loads, none for a source that is not there or an
`$out` with nothing to write, and the reads of the latest write's time that a
`$merge` whose last write changed nothing makes."""

from __future__ import annotations

import json
from typing import Any

import pytest

from tests.mongod_live.conftest import same, unyielding

_DB = "write_stage_locks"
_SIZES = (0, 1, 5, 51)

GROUP = {"$group": {"_id": "$a"}}
JOIN = {"$lookup": {"from": "f", "localField": "a", "foreignField": "a", "as": "j"}}
FRONTS: dict[str, list[dict[str, Any]]] = {
    "nothing": [],
    "group": [GROUP],
    "join": [JOIN],
    "union": [{"$unionWith": "f"}],
    "no match": [{"$match": {"a": 99}}],
    "sort": [{"$set": {"q": 1}}, {"$sort": {"q": 1}}],
}
WRITES: dict[str, dict[str, Any]] = {
    "out": {"$out": "o"},
    "merge": {"$merge": {"into": "target"}},
    "keep": {"$merge": {"into": "target", "whenMatched": "keepExisting"}},
    "discard": {"$merge": {"into": "target", "whenNotMatched": "discard"}},
}


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> Any:
    clients = (rust_mongo, mongod_rs)
    for client in clients:
        client.drop_database(_DB)
        db = client[_DB]
        for n in _SIZES:
            db.create_collection(f"c{n}")
            if n:
                db[f"c{n}"].insert_many([{"_id": i, "a": i % 7} for i in range(n)])
        db.f.insert_many([{"_id": 1000 + i, "a": i} for i in range(3)])
        db.create_collection("o")
        db.create_collection("target")
    with unyielding(rust_mongo), unyielding(mongod_rs):
        yield clients


def _locks(client: Any, pipeline: list[dict[str, Any]]) -> list[Any]:
    """The global locks over each source, run twice: the second `$merge`
    finds what the first one wrote."""
    db = client[_DB]
    sent = []
    db.command("profile", 0, slowms=-1)
    try:
        for source in [*(f"c{n}" for n in _SIZES), "missing"]:
            db.target.delete_many({})
            for again in (False, True):
                sent.append(f"write_stage_locks:{source}:{again}")
                db.command("aggregate", source, pipeline=pipeline, cursor={}, comment=sent[-1])
    finally:
        db.command("profile", 0, slowms=100)
    took = {}
    for line in client.admin.command("getLog", "global")["log"]:
        if '"Slow query"' not in line or "write_stage_locks:" not in line:
            continue
        attr = json.loads(line)["attr"]
        if "aggregate" in attr["command"]:
            took[attr["command"]["comment"]] = attr["locks"]["Global"]["acquireCount"]
    return [[tag, took[tag]] for tag in sent]


@pytest.mark.parametrize("write", WRITES)
@pytest.mark.parametrize("front", FRONTS)
def test_the_locks_of_a_pipeline_that_writes(seeded: Any, front: str, write: str) -> None:
    pipeline = [*FRONTS[front], WRITES[write]]
    same(*(_locks(client, pipeline) for client in seeded))
