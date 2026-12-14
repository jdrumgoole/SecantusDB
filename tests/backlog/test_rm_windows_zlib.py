"""`block_compressor=zlib` on Windows: mongod 8.2.11 there makes a zlib
collection and a zlib index; this server refuses both with `22: Invalid
argument`, because its WiredTiger is built without zlib on Windows (both
builds: `CMakeLists.txt`'s `WT_ZLIB_ARG` and `secantus-wiredtiger-sys`'s
`build.rs`). Measured 2026-12-14 on Windows 11 build 26300, mongod 8.2.11:
snappy, zlib, zstd and none are made, lz4 refused, on both servers save zlib.

Windows only: elsewhere zlib is built in and the two agree
(`test_rm_index_config_string.py` holds the rest of the strings).
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, only_on

WHY = "zlib is built into this server's WiredTiger everywhere but Windows"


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


@pytest.mark.backlog("RM-10013")
def test_a_zlib_table_is_made_on_windows(rust_mongo: Any, mongod: Any) -> None:
    only_on("win32", why=WHY)
    assert _zlib(rust_mongo) == _zlib(mongod)
