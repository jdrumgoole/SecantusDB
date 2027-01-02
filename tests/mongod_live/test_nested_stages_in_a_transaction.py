"""A stage a transaction refuses, in a pipeline another stage or a view holds."""

from __future__ import annotations

from typing import Any

import pymongo
import pytest

pytestmark = pytest.mark.mongod_live

_DB = "nested_in_a_transaction"
_ONE = {"$limit": 1}


def _union(*pipeline: Any, coll: str = "c") -> dict[str, Any]:
    return {"$unionWith": {"coll": coll, "pipeline": list(pipeline)}}


def _lookup(*pipeline: Any, coll: str = "c") -> dict[str, Any]:
    return {"$lookup": {"from": coll, "pipeline": list(pipeline), "as": "q"}}


_GRAPH = {
    "$graphLookup": {
        "from": "united",
        "startWith": "$a",
        "connectFromField": "a",
        "connectToField": "a",
        "as": "q",
    }
}
_PIPELINES = {
    "union": [_union()],
    "named union": [{"$unionWith": "c"}],
    "facet": [{"$facet": {"q": [_union()]}}],
    "lookup": [_lookup(_union())],
    "lookup of a lookup": [_lookup(_lookup(_union()))],
    "index stats in a lookup": [_lookup({"$indexStats": {}})],
    "collection stats in a lookup": [_lookup({"$collStats": {"count": {}}})],
    "index stats in a union": [_union({"$indexStats": {}})],
    "a held one ahead of an out": [_lookup(_union()), {"$out": "o"}],
    "an out behind a union": [_ONE, _union(), {"$out": "o"}],
    "an out behind index stats": [{"$indexStats": {}}, {"$out": "o"}],
    "a merge behind a union": [_union(), {"$merge": "o"}],
    "index stats ahead of a held one": [{"$indexStats": {}}, _lookup(_union())],
    "lookup of a view": [_lookup(coll="united")],
    "lookup of a view, and an out": [_lookup(coll="united"), {"$out": "o"}],
    "lookup by field of a view": [
        {"$lookup": {"from": "united", "localField": "a", "foreignField": "a", "as": "q"}}
    ],
    "graph over a view": [_GRAPH],
    "graph over a view, with nothing to search for": [{"$match": {"a": 9}}, _GRAPH],
    "graph over a view, in a lookup": [_lookup(_GRAPH)],
    "allowed": [_lookup(_ONE), {"$facet": {"q": [_ONE]}}],
}


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> Any:
    clients = []
    for given in (mongod_rs, rust_mongo):
        client: Any = pymongo.MongoClient(*given.address, directConnection=True)
        client.drop_database(_DB)
        db = client[_DB]
        db.c.insert_many([{"_id": i, "a": i % 2} for i in range(4)])
        db.create_collection("united", viewOn="c", pipeline=[_union()])
        clients.append(client)
    yield clients
    for client in clients:
        client.drop_database(_DB)
        client.close()


def _answer(client: Any, command: dict[str, Any]) -> Any:
    with client.start_session() as session:
        session.start_transaction()
        try:
            reply = client[_DB].command(command, session=session)
            return reply["cursor"]["firstBatch"]
        except pymongo.errors.OperationFailure as refused:
            details = refused.details or {}
            return refused.code, details.get("codeName"), details.get("errmsg")
        finally:
            session.abort_transaction()


@pytest.mark.parametrize("name", _PIPELINES)
def test_a_pipeline(seeded: Any, name: str) -> None:
    command = {"aggregate": "c", "pipeline": _PIPELINES[name], "cursor": {}}
    theirs, ours = (_answer(client, command) for client in seeded)
    assert ours == theirs


_LOOKS_AT_INDEXES = _lookup({"$indexStats": {}})
_OF_A_VIEW: dict[str, dict[str, Any]] = {
    "aggregate": {"aggregate": "united", "pipeline": [_ONE], "cursor": {}},
    "aggregate, held": {"aggregate": "united", "pipeline": [_LOOKS_AT_INDEXES], "cursor": {}},
    "aggregate, out": {"aggregate": "united", "pipeline": [{"$out": "o"}], "cursor": {}},
    "find": {"find": "united"},
    "find, nothing asked for": {"find": "united", "batchSize": 0},
    "find, refused": {"find": "united", "filter": {"$zz": 1}},
    "distinct": {"distinct": "united", "key": "a"},
    "distinct, refused": {"distinct": "united", "key": "a", "query": {"$zz": 1}},
}


@pytest.mark.parametrize("name", _OF_A_VIEW)
def test_a_view(seeded: Any, name: str) -> None:
    theirs, ours = (_answer(client, _OF_A_VIEW[name]) for client in seeded)
    assert ours == theirs
