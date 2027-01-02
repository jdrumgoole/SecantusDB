"""The global locks each batch of a pipeline takes, as its `Slow query` line
counts them, compared with mongod (8.2.11, 2027-01-02): one for the command,
one for each buffer its cursor stage loads for the stages behind the query,
and, for each document those join, one for the other collection and one for
each buffer read of it. A batch takes those its own results need."""

from __future__ import annotations

import itertools
import json
from typing import Any

import pytest

from tests.mongod_live.conftest import same, unyielding

_DB = "stage_locks"
_NUMBERS = itertools.count()


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> Any:
    clients = (rust_mongo, mongod_rs)
    for client in clients:
        client.drop_database(_DB)
        db = client[_DB]
        for name, n in (("few", 5), ("some", 20), ("more", 95), ("many", 300)):
            db[name].insert_many(
                [{"_id": i, "a": i % 5, "s": (i * 7) % n, "l": [1, 2]} for i in range(n)]
            )
        db.f.insert_many([{"_id": i, "b": i % 4} for i in range(12)])
        db.g.insert_many([{"_id": i, "b": i % 4} for i in range(400)])
        db.big.insert_many([{"_id": i, "a": i % 5, "p": "x" * 300_000} for i in range(40)])
        db.command("create", "v", viewOn="many", pipeline=[{"$match": {"a": {"$lt": 4}}}])
    with unyielding(rust_mongo), unyielding(mongod_rs):
        yield clients


def _locks(client: Any, coll: str, pipeline: list[Any], batches: list[int]) -> list[Any]:
    """Each batch's documents, and the locks it took."""
    db = client[_DB]
    db.command("profile", 0, slowms=-1)
    try:
        sent, cursor = {}, None
        for size in batches:
            tag = f"stage_locks:{next(_NUMBERS)}"
            if cursor is None:
                command = {"aggregate": coll, "pipeline": pipeline, "cursor": {"batchSize": size}}
            else:
                command = {"getMore": cursor, "collection": coll, "batchSize": size}
            reply = db.command({**command, "comment": tag})["cursor"]
            sent[tag] = len(reply.get("firstBatch", reply.get("nextBatch")))
            cursor = reply["id"]
            if not cursor:
                break
        if cursor:
            db.command("killCursors", coll, cursors=[cursor])
    finally:
        db.command("profile", 0, slowms=100)
    took = {}
    for line in client.admin.command("getLog", "global")["log"]:
        if '"Slow query"' not in line or "stage_locks:" not in line:
            continue
        attr = json.loads(line)["attr"]
        command = attr["command"]
        if "aggregate" in command or "getMore" in command:
            count = attr.get("locks", {}).get("Global", {}).get("acquireCount", {})
            took[command.get("comment")] = count.get("r", 0)
    return [[n, took[tag]] for tag, n in sent.items()]


def _compare(seeded: Any, coll: str, pipeline: list[Any], batches: list[int]) -> None:
    same(*(_locks(client, coll, pipeline, batches) for client in seeded))


_WINDOW = {
    "$setWindowFields": {
        "sortBy": {"_id": 1},
        "output": {"z": {"$sum": "$a", "window": {"documents": [-1, 1]}}},
    }
}
_DENSIFY = {"$densify": {"field": "_id", "range": {"step": 1, "bounds": "full"}}}
_FILL = {"$fill": {"sortBy": {"_id": 1}, "output": {"s": {"method": "locf"}}}}
_SET = {"$set": {"z": 1}}
_GROUP = {"$group": {"_id": "$a"}}
_KEEP = {"$_internalInhibitOptimization": {}}


def _graph(**rest: Any) -> dict[str, Any]:
    spec = {"from": "f", "startWith": "$a", "connectFromField": "b", "connectToField": "_id"}
    return {"$graphLookup": {**spec, "as": "g", "maxDepth": 1, **rest}}


def _union(*pipeline: Any, coll: str = "more") -> dict[str, Any]:
    return {"$unionWith": {"coll": coll, "pipeline": list(pipeline)}}


_ALONE: dict[str, list[Any]] = {
    "set": [_SET],
    "window": [_WINDOW],
    "window, filtered": [_WINDOW, {"$match": {"a": 1}}],
    "sorted window": [{"$sort": {"s": 1}}, _WINDOW],
    "densify": [_DENSIFY],
    "fill": [_FILL],
    "facet": [{"$facet": {"x": [{"$limit": 3}]}}],
    "graph": [_graph()],
    "graph of nothing": [_graph(startWith="$none")],
    "graph of no collection": [_graph(**{"from": "missing"})],
    "graph in a facet": [{"$facet": {"x": [_graph()]}}],
    "union, window": [_union(), _WINDOW],
    "union, grouped": [_union(), _GROUP],
    "union, densified": [_union(), _DENSIFY],
    "union in a facet": [{"$facet": {"x": [_union()]}}],
    "kept apart": [_KEEP],
    "kept apart, filtered": [_KEEP, {"$match": {"a": 1}}],
    "bucketed": [{"$bucketAuto": {"groupBy": "$a", "buckets": 2}}],
}


@pytest.mark.parametrize("batches", [[0, 20, 50], [10, 40, 200], [101, 101, 500]], ids=str)
@pytest.mark.parametrize("coll", ["more", "many", "missing", "v"])
@pytest.mark.parametrize("name", _ALONE)
def test_stages(seeded: Any, name: str, coll: str, batches: list[int]) -> None:
    _compare(seeded, coll, _ALONE[name], batches)


@pytest.mark.parametrize("name", ["window", "densify", "fill", "graph", "kept apart"])
def test_documents_that_fill_a_buffer_by_their_size(seeded: Any, name: str) -> None:
    pipeline = [*_ALONE[name], {"$project": {"a": 1}}]
    _compare(seeded, "big", pipeline, [101])


def _join(**spec: Any) -> dict[str, Any]:
    return {"$lookup": {"from": "f", "as": "q", **spec}}


_JOINS: dict[str, Any] = {
    "by a field": _join(localField="a", foreignField="_id"),
    "by a variable": _join(
        let={"a": "$a"}, pipeline=[{"$match": {"$expr": {"$eq": ["$_id", "$$a"]}}}]
    ),
    "uncorrelated": _join(pipeline=[{"$match": {"b": 1}}]),
    "with a pipeline": _join(
        localField="a", foreignField="b", pipeline=[{"$sort": {"b": 1}}, {"$limit": 2}]
    ),
    "nothing": _join(**{"from": "missing"}, localField="a", foreignField="_id"),
    "many": _join(**{"from": "g"}, localField="a", foreignField="b"),
}
_UNWIND = {"$unwind": "$q"}
_AROUND: dict[str, Any] = {
    "in a facet": lambda j: [{"$facet": {"x": [j]}}],
    "unwound in a facet": lambda j: [{"$facet": {"x": [j, _UNWIND]}}],
    "behind a window": lambda j: [_WINDOW, j],
    "behind a window, twice": lambda j: [_WINDOW, j, j],
    "behind a window, unwound": lambda j: [_WINDOW, j, _UNWIND],
    "ahead of a window": lambda j: [j, _WINDOW],
    "behind a densify": lambda j: [_DENSIFY, j],
    "behind a group": lambda j: [{"$group": {"_id": "$s", "a": {"$first": "$a"}}}, j],
    "behind a graph": lambda j: [_graph(), j],
    "kept apart, limited": lambda j: [_KEEP, j, {"$limit": 3}],
    "in a union": lambda j: [_union(j, coll="few")],
}


@pytest.mark.parametrize("batch", [5, 101])
@pytest.mark.parametrize("around", _AROUND)
@pytest.mark.parametrize("join", _JOINS)
def test_joins(seeded: Any, join: str, around: str, batch: int) -> None:
    _compare(seeded, "some", _AROUND[around](_JOINS[join]), [batch] * 6)


_UNIONS: dict[str, list[Any]] = {
    "plain": [_union(coll="many")],
    "set": [_union(_SET, coll="many")],
    "limited": [_union({"$limit": 40}, coll="many")],
    "grouped": [_union({"$group": {"_id": "$_id"}}, coll="many")],
    "grouped and set": [_union({"$group": {"_id": "$_id"}}, _SET, coll="many")],
    "joining": [_union(_JOINS["by a variable"])],
    "densified": [_union(_DENSIFY)],
    "missing": [_union(coll="missing")],
    "two": [_union(), _union(coll="some")],
    "one in another": [_union(_union(coll="some"))],
}


@pytest.mark.parametrize("batch", [10, 101])
@pytest.mark.parametrize("ahead", [_GROUP, _DENSIFY, _WINDOW], ids=["group", "densify", "window"])
@pytest.mark.parametrize("union", _UNIONS)
def test_unions(seeded: Any, union: str, ahead: dict[str, Any], batch: int) -> None:
    _compare(seeded, "few", [ahead, *_UNIONS[union], _SET], [batch] * 6)


def _by(out: dict[str, Any], sort: Any, by: Any = None) -> dict[str, Any]:
    spec = {"sortBy": sort, "output": out}
    return {"$setWindowFields": spec if by is None else {"partitionBy": by, **spec}}


def _filled(method: str, **rest: Any) -> dict[str, Any]:
    return {"$fill": {"sortBy": {"_id": 1}, "output": {"s": {"method": method}}, **rest}}


_ID = {"_id": 1}
_LOCF = {"z": {"$locf": "$s"}}
_LINEAR = {"z": {"$linearFill": "$s"}}
_WITH_VALUE = {"$fill": {"sortBy": _ID, "output": {"s": {"method": "locf"}, "t": {"value": 1}}}}
_SUM = _by({"q": {"$sum": "$a"}}, _ID)

_FILLS: dict[str, list[Any]] = {
    "locf": [_filled("locf")],
    "linear": [_filled("linear")],
    "locf by fields": [_filled("locf", partitionByFields=["a"])],
    "linear by fields": [_filled("linear", partitionByFields=["a"])],
    "linear by a value": [_filled("linear", partitionBy={"q": "$a"})],
    "window, linear": [_by(_LINEAR, _ID)],
    "window, linear, parted": [_by(_LINEAR, _ID, "$a")],
    "window, locf, parted": [_by(_LOCF, _ID, "$a")],
    "window, rank, parted": [_by({"z": {"$rank": {}}}, _ID, "$a")],
    "two fills": [_WITH_VALUE, _WITH_VALUE],
    "densify, fill": [_DENSIFY, _WITH_VALUE],
    "densify, two fills": [_DENSIFY, _WITH_VALUE, _WITH_VALUE],
    "densify, two methods": [_DENSIFY, _filled("locf"), _filled("locf")],
    "two densifies": [_DENSIFY, _DENSIFY],
    "fill, densify": [_filled("locf"), _DENSIFY],
    "two windows": [_by(_LOCF, _ID), _SUM],
    "densify, two windows": [_DENSIFY, _by(_LOCF, _ID), _SUM],
    "densify, set, fill": [_DENSIFY, {"$set": {"t": 1}}, _filled("locf")],
    "fill, set, fill": [_filled("locf"), {"$set": {"t": 1}}, _filled("locf")],
}


@pytest.mark.parametrize("batches", [[101, 101, 101], [10, 10, 40], [0, 33, 100]], ids=str)
@pytest.mark.parametrize("name", _FILLS)
def test_fills(seeded: Any, name: str, batches: list[int]) -> None:
    _compare(seeded, "many", _FILLS[name], batches)
