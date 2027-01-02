"""`$listClusterCatalog`: a database's collections and views, or every
database's from `admin` (measured 8.2.11, 2027-01-01)."""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same

_DB = "cluster_catalog"
_STAGE = "$listClusterCatalog"


@pytest.fixture(scope="module")
def seeded(rust_mongo: Any, mongod_rs: Any) -> tuple[Any, Any]:
    for client in (rust_mongo, mongod_rs):
        client.drop_database(_DB)
        db = client[_DB]
        db.plain.insert_one({})
        db.create_collection("capped", capped=True, size=4096)
        db.create_collection("series", timeseries={"timeField": "t", "metaField": "m"})
        db.create_collection("checked", validator={"a": 1})
        db.create_collection("clustered", clusteredIndex={"key": {"_id": 1}, "unique": True})
        db.create_collection("french", collation={"locale": "fr"})
        db.command("create", "seen", viewOn="capped", pipeline=[{"$match": {}}])
    return rust_mongo, mongod_rs


def _entries(client: Any, db: str, pipeline: list[dict[str, Any]]) -> Any:
    rows = list(client[db].aggregate(pipeline))
    for row in rows:
        if "uuid" in row.get("info", {}):
            row["info"]["uuid"] = row["info"]["uuid"].subtype
    return sorted(([*r.items()] for r in rows), key=str)


@pytest.mark.parametrize(
    "spec",
    [
        {},
        {"shards": True},
        {"tracked": True},
        {"balancingConfiguration": True},
        {"shards": True, "tracked": True, "balancingConfiguration": True},
        {"shards": False, "tracked": False},
    ],
    ids=str,
)
def test_entries(seeded: tuple[Any, Any], spec: dict[str, Any]) -> None:
    ours, theirs = (_entries(c, _DB, [{_STAGE: spec}]) for c in seeded)
    assert len(theirs) == 9
    same(ours, theirs)
    every = [{_STAGE: spec}, {"$match": {"db": _DB}}]
    ours, theirs = (_entries(c, "admin", every) for c in seeded)
    assert len(theirs) == 9
    same(ours, theirs)


def test_a_missing_database_has_none(seeded: tuple[Any, Any]) -> None:
    for client in seeded:
        assert _entries(client, "no_such_db", [{_STAGE: {}}]) == []


@pytest.mark.parametrize(
    "pipeline",
    [
        [{_STAGE: {}}],
        [{_STAGE: {"shards": True}}],
        [{_STAGE: {"tracked": True}}],
        [{_STAGE: {"shards": True, "tracked": True, "balancingConfiguration": True}}],
        [{_STAGE: {}}, {"$match": {"sharded": False, "ns": f"{_DB}.capped"}}],
        [{_STAGE: {}}, {"$match": {"db": _DB}}],
        [{_STAGE: {}}, {"$match": {"db": _DB, "type": "view"}}, {"$project": {"ns": 1}}],
        [{_STAGE: {}}, {"$sort": {"ns": 1}}, {"$limit": 2}],
    ],
    ids=str,
)
@pytest.mark.parametrize("verbosity", ["queryPlanner", "executionStats"])
def test_explain(seeded: tuple[Any, Any], pipeline: list[dict[str, Any]], verbosity: str) -> None:
    answers = []
    for client in seeded:
        command = {"aggregate": 1, "pipeline": pipeline, "cursor": {}}
        reply = client[_DB].command({"explain": command, "verbosity": verbosity})
        for stage in reply["stages"]:
            stage.pop("executionTimeMillisEstimate", None)
            stage.pop("totalDataSizeSortedBytesEstimate", None)
        answers.append(reply["stages"])
    same(*answers)


@pytest.mark.parametrize("level", ["local", "available", "majority", "snapshot", "linearizable"])
def test_read_concern(seeded: tuple[Any, Any], level: str) -> None:
    answers = []
    for client in seeded:
        command = {"aggregate": 1, "pipeline": [{_STAGE: {}}], "cursor": {}}
        try:
            client[_DB].command({**command, "readConcern": {"level": level}})
            answers.append("ok")
        except Exception as e:
            answers.append([e.details["code"], e.details["errmsg"]])
    same(*answers)


@pytest.mark.parametrize(
    "pipeline",
    [
        [{_STAGE: {}}, {_STAGE: {}}],
        [{"$documents": []}, {_STAGE: {}}],
        [{"$match": {}}, {_STAGE: {}}],
        [{_STAGE: 1}],
        [{_STAGE: {"zz": 1}}],
        [{_STAGE: {"shards": None}}],
        [{_STAGE: {"shards": 1, "zz": 1}}],
    ],
    ids=str,
)
@pytest.mark.parametrize("target", [1, "plain"])
def test_refusals(seeded: tuple[Any, Any], pipeline: list[dict[str, Any]], target: Any) -> None:
    answers = []
    for client in seeded:
        with pytest.raises(Exception) as caught:
            client[_DB].command({"aggregate": target, "pipeline": pipeline, "cursor": {}})
        answers.append([caught.value.details["code"], caught.value.details["errmsg"]])
    same(*answers)
