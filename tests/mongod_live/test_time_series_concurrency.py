"""Inserts into time-series collections from several clients at once, while
other clients close buckets, build indexes and drop a collection: every
acknowledged measurement is there once, and nothing waits for ever."""

from __future__ import annotations

import contextlib
import datetime as dt
import random
import threading
import time
from typing import Any

import pymongo
from pymongo.errors import BulkWriteError, OperationFailure

from tests.backlog.conftest import rust_mongo_server

T0 = dt.datetime(2026, 1, 1)
SERIES = {"timeField": "t", "metaField": "m"}
CLIENTS = 10
SECONDS = 6

# What an insert that meets the drop answers (mongod 8.2.11): the collection
# is a view without its buckets, or its catalog entry changed under it.
MEETS_THE_DROP = {26, 166, 8555700, 9748802}


def codes(error: OperationFailure) -> set:
    if isinstance(error, BulkWriteError):
        return {e["code"] for e in error.details["writeErrors"]}
    return {error.code}


def test_no_measurement_is_lost_and_nothing_hangs(rust_mongo: Any) -> None:
    _work(rust_mongo, CLIENTS)


def test_more_clients_than_write_tickets(tmp_path: Any) -> None:
    """An insert returns its ticket while it waits for a bucket and may have to
    go on without one; it then failed with 50 as it kept its session's row."""
    pool = (
        "storageEngineConcurrencyAdjustmentAlgorithm=fixedConcurrentTransactions",
        "storageEngineConcurrentWriteTransactions=5",
    )
    options = [arg for value in pool for arg in ("--setParameter", value)]
    with rust_mongo_server(tmp_path, *options) as client:
        _work(client, 4 * CLIENTS)


def _work(rust_mongo: Any, clients: int) -> None:
    host, port = rust_mongo.address
    rust_mongo.drop_database("tsc")
    for name in ("kept", "dropped"):
        rust_mongo["tsc"].create_collection(name, timeseries=SERIES)
    stop = time.monotonic() + SECONDS
    acknowledged: list = []
    problems: list = []

    def connect() -> Any:
        client = pymongo.MongoClient(host, port, directConnection=True, socketTimeoutMS=30_000)
        return client["tsc"]

    def insert(k: int) -> None:
        rand, db, n = random.Random(k), connect(), 0
        while time.monotonic() < stop:
            n += 1
            ids = [f"{k}/{n}/{i}" for i in range(rand.randint(1, 6))]
            rows = [
                {"_id": i, "t": T0 + dt.timedelta(seconds=rand.randint(0, 9000)), "m": n % 4}
                for i in ids
            ]
            kept = rand.random() < 0.8
            try:
                db["kept" if kept else "dropped"].insert_many(rows, ordered=rand.random() < 0.5)
                if kept:
                    acknowledged.extend(ids)
            except OperationFailure as e:
                if kept or not codes(e) <= MEETS_THE_DROP:
                    problems.append(repr(e)[:300])
            except Exception as e:
                problems.append(repr(e)[:300])

    def disturb() -> None:
        rand, db = random.Random(99), connect()
        while time.monotonic() < stop:
            try:
                db.drop_collection("dropped")
                # An insert may make the collection first.
                with contextlib.suppress(OperationFailure, pymongo.errors.CollectionInvalid):
                    db.create_collection("dropped", timeseries=SERIES)
                db.kept.create_index([("m", 1), ("v", 1)])
                db.kept.drop_index("m_1_v_1")
                db["system.buckets.kept"].update_one(
                    {"meta": rand.randint(0, 3), "control.closed": {"$ne": True}},
                    {"$set": {"control.closed": True}},
                )
            except Exception as e:
                problems.append("disturbing: " + repr(e)[:300])
            time.sleep(0.02)

    threads = [threading.Thread(target=insert, args=(k,)) for k in range(clients)]
    threads.append(threading.Thread(target=disturb))
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(timeout=SECONDS + 60)
    assert not any(thread.is_alive() for thread in threads)

    assert problems == []
    stored = [m["_id"] for m in rust_mongo["tsc"].kept.find({}, {"_id": 1})]
    assert len(acknowledged) > 100
    assert len(stored) == len(set(stored))
    assert set(acknowledged) <= set(stored)
    assert rust_mongo["tsc"].command("validate", "system.buckets.kept")["valid"]
