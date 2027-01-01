"""`serverStatus`'s `catalogStats` and `indexStats`, read before and after the
same operations on this server and on mongod 8.2: which numbers move, and how
far. Also what a time-series insert counts in `$indexStats`, and how
`listIndexes` shows a 2dsphere index of a measurement on the buckets.
"""

from __future__ import annotations

import datetime
from typing import Any

import pytest

from tests.mongod_live.conftest import same
from tests.mongod_live.test_server_status_sections import _moved

DB = "catalog_stats"
T = datetime.datetime(2026, 1, 1)
HOUR = datetime.timedelta(hours=1)


def _read(client: Any) -> dict:
    status = client.admin.command("serverStatus")
    return {k: status[k] for k in ("catalogStats", "indexStats")}


def _steps(client: Any, db_name: str, steps: list) -> list:
    client.drop_database(db_name)
    db = client[db_name]
    out = []
    before = _read(client)
    for label, step in steps:
        step(db)
        after = _read(client)
        out.append((label, _moved(before, after)))
        before = after
    client.drop_database(db_name)
    out.append(("dropDatabase", _moved(before, _read(client))))
    return out


def _index(coll: str, *key: tuple, **options: Any) -> tuple:
    return f"{coll} {key} {options}", lambda db: db[coll].create_index(list(key), **options)


def _create(name: str, **options: Any) -> tuple:
    return f"create {name}", lambda db: db.create_collection(name, **options)


def _coll_mod(**index: Any) -> tuple:
    return f"collMod {index}", lambda db: db.command("collMod", "a", index=index)


def _find(coll: str, query: dict, **options: Any) -> tuple:
    return f"find {coll} {query}", lambda db: list(db[coll].find(query, **options))


def _txn(commit: bool) -> tuple:
    def run(db: Any) -> None:
        with db.client.start_session() as s:
            s.start_transaction()
            db["made_in_txn"].insert_one({"x": 1}, session=s)
            _read(db.client)
            s.commit_transaction() if commit else s.abort_transaction()

    return f"create in a transaction, commit={commit}", run


_ENCRYPT = {"encrypt": {"bsonType": "string", "algorithm": "AEAD_AES_256_CBC_HMAC_SHA_512-Random"}}

COLLECTIONS = [
    ("insert", lambda db: db.a.insert_one({"x": 1})),
    _create("capped", capped=True, size=4096),
    _create("view", viewOn="a", pipeline=[]),
    _create("clustered", clusteredIndex={"key": {"_id": 1}, "unique": True}),
    _create("ts", timeseries={"timeField": "t", "metaField": "m"}),
    _create("ts_no_meta", timeseries={"timeField": "t"}),
    _create("encrypted", validator={"$jsonSchema": {"properties": {"s": _ENCRYPT}}}),
    _create("validated", validator={"x": 1}),
    ("validator set", lambda db: db.command("collMod", "validated", validator={"y": 1})),
    ("profile", lambda db: db.command("profile", 2)),
    ("profile off", lambda db: db.command("profile", 0)),
    ("rename", lambda db: db.a.rename("b")),
    ("drop view", lambda db: db.view.drop()),
    ("drop ts", lambda db: db.ts.drop()),
]

INDEXES = [
    ("insert", lambda db: db.a.insert_many([{"x": i, "y": i} for i in range(5)])),
    _index("a", ("x", 1)),
    _index("a", ("_id", "hashed")),
    _index("a", ("x", 1), ("y", -1)),
    _index("a", ("h", "hashed"), ("x", 1)),
    _index("a", ("g", "2dsphere")),
    _index("a", ("g", "2d"), ("x", 1)),
    _index("a", ("$**", 1)),
    _index("a", ("w.$**", 1), ("y", 1)),
    _index("a", ("s", 1), sparse=True, unique=True),
    _index("a", ("p", 1), partialFilterExpression={"p": {"$gt": 1}}),
    _index("a", ("c", 1), collation={"locale": "fr"}),
    _index("a", ("y", 1)),
    _find("a", {"y": 1}, hint="y_1"),
    _find("a", {"_id": 1}),
    ("update", lambda db: db.a.update_one({"y": 1}, {"$set": {"z": 1}}, hint="y_1")),
    ("count", lambda db: db.command("count", "a", query={"y": 1}, hint="y_1")),
    _coll_mod(name="y_1", prepareUnique=True),
    _coll_mod(name="y_1", unique=True),
    _coll_mod(name="x_1", expireAfterSeconds=10**8),
    _coll_mod(name="x_1", hidden=True),
    _find("a", {"y": 1}, hint="y_1"),
    ("rename", lambda db: db.a.rename("b")),
    _find("b", {"y": 1}, hint="y_1"),
    ("drop y", lambda db: db.b.drop_index("y_1")),
    ("drop b", lambda db: db.b.drop()),
]

TIME_SERIES = [
    _create("ts", timeseries={"timeField": "t", "metaField": "m"}),
    ("insert", lambda db: db.ts.insert_one({"t": T, "m": {"a": 1}})),
    _index("ts", ("m.a", 1)),
    _index("ts", ("t", 1)),
    _index("ts", ("v", -1)),
    _index("ts", ("m.b", 1), ("t", -1)),
    _index("ts", ("g", "2dsphere")),
    _index("ts", ("m.g", "2dsphere")),
    _find("ts", {"m.a": 1}, hint="m.a_1"),
    ("drop one", lambda db: db.ts.drop_index("m.a_1")),
]


@pytest.mark.parametrize("steps", [COLLECTIONS, INDEXES, TIME_SERIES], ids=["colls", "ixs", "ts"])
def test_each_step_moves_the_numbers_mongod_moves(
    rust_mongo: Any, mongod: Any, steps: list
) -> None:
    ours, theirs = (_steps(c, DB, steps) for c in (rust_mongo, mongod))
    assert ours == theirs


@pytest.mark.parametrize("db", ["admin", "config", "local"])
def test_an_internal_databases_collections_are_mongods_own(
    rust_mongo: Any, mongod: Any, db: str
) -> None:
    def moved(client: Any) -> list:
        out = []
        before = _read(client)
        for step in (
            lambda d: d.cs_a.insert_one({"x": 1}),
            lambda d: d.cs_a.create_index("x"),
            lambda d: list(d.cs_a.find({"x": 1})),
            lambda d: d.create_collection("cs_v", viewOn="cs_a", pipeline=[]),
            lambda d: d.cs_v.drop(),
            lambda d: d.cs_a.drop(),
        ):
            step(client[db])
            after = _read(client)
            out.append(_moved(before, after))
            before = after
        client[db]["system.views"].drop()
        return out

    assert moved(rust_mongo) == moved(mongod)


def test_a_collection_made_in_a_transaction_counts_once_it_commits(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    def moved(client: Any) -> list:
        steps = _steps(client, DB, [_txn(True)])
        for _, numbers in steps:
            # mongod may make a collection of its own for its first transaction.
            numbers.pop("catalogStats.internalCollections", None)
        return steps

    assert moved(rust_mongo) == moved(mongod_rs)


def test_a_collection_made_in_an_aborted_transaction_is_not_counted(rust_mongo: Any) -> None:
    """mongod 8.2.11 leaves the aborted collection's `_id` index in
    `indexStats.count` until it restarts (measured 2026-12-31). Here the
    counts are read from the catalog, which never held it."""
    assert _steps(rust_mongo, DB, [_txn(False)])[0][1] == {}


def test_the_sections_are_laid_out_as_mongods(rust_mongo: Any, mongod_rs: Any) -> None:
    """A replica set member that has served nothing: every field, and the
    collections it keeps for itself."""

    def shape(client: Any) -> dict:
        read = _read(client)
        kinds = read["indexStats"]["features"]
        return {
            "catalogStats": read["catalogStats"],
            "indexStats": {
                "count": type(read["indexStats"]["count"]).__name__,
                "features": {
                    k: {f: type(n).__name__ for f, n in v.items()} for k, v in kinds.items()
                },
            },
        }

    ours, theirs = shape(rust_mongo), shape(mongod_rs)
    for counts in (ours, theirs):
        # What each has made for itself by now depends on its age.
        counts["catalogStats"].pop("internalCollections")
    same(ours, theirs)
    for name in ("catalogStats", "indexStats"):
        assert name not in rust_mongo.admin.command({"serverStatus": 1, name: 0})


def test_a_time_series_insert_counts_its_look_for_a_stored_bucket(
    rust_mongo: Any, mongod: Any
) -> None:
    """An insert no open bucket takes looks for a stored one to reopen, by the
    index on the meta field and the time."""

    def uses(client: Any) -> list:
        client.drop_database(DB)
        db = client[DB]
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        db.create_collection("tn", timeseries={"timeField": "t"})
        out = []
        for coll, rows in (
            ("ts", [(1, T)]),
            ("ts", [(1, T)]),
            ("ts", [(2, T)]),
            ("ts", [(1, T + 2 * HOUR)]),
            ("ts", [(1, T)]),
            ("ts", [(7, T), (8, T), (7, T + 5 * HOUR)]),
            ("ts", [(None, T)]),
            ("tn", [(None, T)]),
        ):
            db[coll].insert_many([{"t": t, "v": 1, **({"m": m} if m else {})} for m, t in rows])
            stats = db[coll].aggregate([{"$indexStats": {}}])
            out.append([(s["name"], s["accesses"]["ops"]) for s in stats])
        client.drop_database(DB)
        return out

    assert uses(rust_mongo) == uses(mongod)


def test_a_2dsphere_index_of_a_measurement_is_listed_as_mongods(
    rust_mongo: Any, mongod: Any
) -> None:
    def listed(client: Any) -> list:
        client.drop_database(DB)
        db = client[DB]
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        db.ts.create_index([("g", "2dsphere")])
        db.ts.create_index([("m.g", "2dsphere")])
        db.ts.create_index([("m.a", 1), ("g", "2dsphere")])
        buckets = [dict(i) for i in db["system.buckets.ts"].list_indexes()]
        plain = [dict(i) for i in db.ts.list_indexes()]
        client.drop_database(DB)
        return [buckets, plain]

    same({"r": listed(rust_mongo)}, {"r": listed(mongod)})
