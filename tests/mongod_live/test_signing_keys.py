"""The signing keys mongod 8.2.11's key manager keeps in `admin.system.keys`
and what `top` counts of it (RM-1082), compared with mongod.

A replica-set member that becomes primary inserts two `HMAC` keys: one valid
for `KeysRotationIntervalSec` (90 days) and a reserve valid for the same
again after it, each with a random 20-byte key and `_id` the cluster time as
a 64-bit integer (the reserve's one more). A restart reads them (three reads
of `admin.system.keys` and three of `config.external_validation_keys`: the
monitor's refresh, then the generator's read and the cache refresh) and
inserts nothing. A fresh store's count of the external keys depends on the
time its initiation took, so only the restart's is compared.
"""

from __future__ import annotations

import contextlib
import os
import subprocess
import time
from typing import Any

import pymongo

from tests.backlog.conftest import rust_mongo_server
from tests.mongod_reference import MONGOD, _free_port, _wait_owned

_DAY = 86_400


def _keys(client: Any) -> list:
    """mongod generates them a moment after it steps up."""
    deadline = time.monotonic() + 30
    while True:
        keys = list(client.admin["system.keys"].find().sort("_id", 1))
        if len(keys) >= 2 or time.monotonic() > deadline:
            return keys
        time.sleep(0.1)


def _shape(client: Any) -> list:
    keys = _keys(client)
    assert len(keys) == 2, keys
    first, reserve = keys
    return [
        [list(k) for k in keys],
        [type(k["key"]).__name__ for k in keys],
        [len(k["key"]) for k in keys],
        [k["purpose"] for k in keys],
        reserve["_id"] - first["_id"],
        first["expiresAt"].time - (first["_id"] >> 32) == 90 * _DAY,
        reserve["expiresAt"].time - first["expiresAt"].time == 90 * _DAY,
        first["expiresAt"].inc,
        (first["_id"] & 0xFFFFFFFF) > 0,
    ]


def test_a_member_generates_two_signing_keys(rust_mongo: Any, mongod_rs: Any) -> None:
    theirs = _shape(mongod_rs)
    assert theirs[4] == 1
    assert _shape(rust_mongo) == theirs


def test_the_keys_are_listed_in_the_admin_database(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> Any:
        _keys(client)
        return [
            (c["name"], c["type"], c["idIndex"]["name"])
            for c in client.admin.list_collections()
            if c["name"] == "system.keys"
        ]

    assert run(mongod_rs) == [("system.keys", "collection", "_id_")]
    assert run(rust_mongo) == run(mongod_rs)


def _counts(client: Any) -> dict:
    totals = client.admin.command("top")["totals"]
    out = {}
    for ns in ("admin.system.keys", "config.external_validation_keys", "local.replset.election"):
        rec = totals.get(ns, {})
        out[ns] = {
            k: rec.get(k, {}).get("count", 0)
            for k in ("total", "readLock", "writeLock", "queries", "insert", "commands")
        }
    return out


def _vote(client: Any) -> Any:
    votes = list(client.local["replset.election"].find())
    assert len(votes) == 1, votes
    return votes[0]


def test_a_member_keeps_its_vote_and_counts_the_writes(rust_mongo: Any, mongod_rs: Any) -> None:
    """`local.replset.election` holds the member's last vote, written twice
    as the set is initiated (`top`'s `writeLock`, measured on 8.2.11)."""

    def run(client: Any) -> Any:
        vote = _vote(client)
        rec = client.admin.command("top")["totals"]["local.replset.election"]
        return (list(vote), vote["term"], vote["candidateIndex"], rec["writeLock"]["count"])

    assert run(mongod_rs)[3] == 2
    assert run(rust_mongo) == run(mongod_rs)


def test_a_restart_reads_the_keys_it_has(tmp_path: Any) -> None:
    store = str(tmp_path / "mongod")
    os.makedirs(store)
    port = _free_port()

    def start() -> tuple[Any, Any]:
        proc = subprocess.Popen(
            [MONGOD, "--port", str(port), "--dbpath", store, "--quiet", "--replSet", "keys"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.STDOUT,
        )
        assert _wait_owned(proc, port, 30)
        client = pymongo.MongoClient(
            f"mongodb://127.0.0.1:{port}/", directConnection=True, serverSelectionTimeoutMS=10_000
        )
        with contextlib.suppress(pymongo.errors.OperationFailure):
            client.admin.command(
                {
                    "replSetInitiate": {
                        "_id": "keys",
                        "members": [{"_id": 0, "host": f"127.0.0.1:{port}"}],
                    }
                }
            )
        deadline = time.monotonic() + 60
        while not (client.admin.command("hello")).get("isWritablePrimary"):
            assert time.monotonic() < deadline
            time.sleep(0.2)
        return proc, client

    proc, client = start()
    try:
        before = [d["_id"] for d in _keys(client)]
    finally:
        client.close()
        proc.terminate()
        proc.wait(30)
    proc, client = start()
    try:
        time.sleep(2)
        theirs = _counts(client)
        kept = [d["_id"] for d in _keys(client)]
        vote = _vote(client)
    finally:
        client.close()
        proc.terminate()
        proc.wait(30)
    assert kept == before
    assert (vote["term"], vote["candidateIndex"]) == (2, 0)
    assert theirs["local.replset.election"]["writeLock"] == 1
    assert theirs["admin.system.keys"] == {
        "total": 3,
        "readLock": 3,
        "writeLock": 0,
        "queries": 3,
        "insert": 0,
        "commands": 0,
    }

    rust_store = tmp_path / "rust"
    with rust_mongo_server(rust_store) as client:
        before = [d["_id"] for d in _keys(client)]
    with rust_mongo_server(rust_store) as client:
        time.sleep(2)
        ours = _counts(client)
        kept = [d["_id"] for d in _keys(client)]
        ours_vote = _vote(client)
    assert kept == before
    assert (ours_vote["term"], ours_vote["candidateIndex"]) == (2, 0)
    # the finds above are the test's own, made after the counts were read
    assert ours == theirs
