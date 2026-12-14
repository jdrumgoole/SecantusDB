"""`block_compressor=zlib` on Windows (RM-10013): mongod 8.2.11 there makes a
zlib collection and a zlib index, and so does this server, since its
WiredTiger is built with mongod's own zlib (vendor/zlib) on every platform.
Until 2026-12-14 it refused both with `22: Invalid argument` and would not
start on a store holding a zlib table: its WiredTiger had no zlib on
Windows. Measured 2026-12-14 on Windows 11 build 26300, mongod 8.2.11:
snappy, zlib, zstd and none are made, lz4 refused, on both servers.

Windows only: elsewhere zlib was always built in and the two agree
(`test_rm_index_config_string.py` holds the rest of the strings).
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, only_on, rust_mongo_server
from tests.backlog.test_rm_storage_model import _mongod_on_secantus_store, _mongod_store_at

WHY = "zlib was missing from this server's WiredTiger on Windows alone"


def _zlib(client: Any) -> tuple:
    db = client["zlib_gap"]
    db.drop_collection("c")
    se = {"wiredTiger": {"configString": "block_compressor=zlib"}}
    made = mongo_answer(lambda: db.create_collection("c", storageEngine=se).name)
    indexed = mongo_answer(
        lambda: (
            db.c.create_index([("a", 1)], name="ix", storageEngine=se) if made[0] == "ok" else None
        )
    )
    read = mongo_answer(
        lambda: (
            (db.c.insert_one({"_id": 1, "a": 1}).inserted_id, list(db.c.find({}, {"_id": 1})))
            if made[0] == "ok"
            else None
        )
    )
    return made, indexed, read


@pytest.mark.backlog_fixed("RM-10013")
def test_a_zlib_table_is_made_on_windows(rust_mongo: Any, mongod: Any) -> None:
    only_on("win32", why=WHY)
    assert _zlib(rust_mongo) == _zlib(mongod)


def _zlib_collection(client: Any) -> None:
    """A zlib collection with a zlib index and ten documents."""
    se = {"wiredTiger": {"configString": "block_compressor=zlib"}}
    db = client["app"]
    db.create_collection("z", storageEngine=se)
    db.z.insert_many([{"_id": i, "a": i % 3} for i in range(10)])
    db.z.create_index("a", name="a_1", storageEngine=se)


@pytest.mark.backlog_fixed("RM-10013")
def test_mongod_opens_a_zlib_collection_secantus_wrote(tmp_path: Path) -> None:
    """mongod 8.2.11 on Windows reads the zlib collection and index a
    `secantusd-mdb` store holds, and `validate({full: true})` passes."""
    only_on("win32", why=WHY)
    made = mongo_answer(lambda: _store_with(tmp_path))
    assert made[0] == "ok", made
    with _mongod_on_secantus_store(tmp_path / "handoff", _zlib_collection) as mongod:
        coll = mongod["app"]["z"]
        assert sorted(d["_id"] for d in coll.find()) == list(range(10))
        assert coll.count_documents({"a": 1}, hint="a_1") == 3
        result = mongod["app"].command("validate", "z", full=True)
        assert (result["valid"], result["nrecords"]) == (True, 10)


def _store_with(tmp_path: Path) -> str:
    """Whether this server makes the zlib collection at all (a refusal, as
    an answer rather than an exception)."""
    with rust_mongo_server(tmp_path / "probe") as client:
        _zlib_collection(client)
    return "made"


@pytest.mark.backlog_fixed("RM-10013")
def test_secantus_opens_a_zlib_collection_mongod_wrote(tmp_path: Path) -> None:
    """A store mongod 8.2.11 on Windows wrote with a zlib collection and
    index, opened by `secantusd-mdb`: its documents, read through the
    index too."""
    only_on("win32", why=WHY)
    store, _ = _mongod_store_at(tmp_path, _zlib_collection)
    with rust_mongo_server(store) as rust:
        coll = rust["app"]["z"]
        answer = mongo_answer(lambda: sorted(d["_id"] for d in coll.find()))
        assert answer == ("ok", list(range(10)))
        hinted = mongo_answer(lambda: coll.count_documents({"a": 1}, hint="a_1"))
        assert hinted == ("ok", 3)
