"""mongod's `--wiredTigerCollectionBlockCompressor`: the compressor a new
collection's table is made with (`none`, `snappy`, `zlib`, `zstd`; snappy by
default). `secantusd-mdb` refuses the option ("unknown argument") and has
its own `--block-compressor lz4|zlib|none` instead. Measured 2026-12-14
against mongod 8.2.11 on Windows 11 build 26300.
"""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer, rust_mongo_server
from tests.backlog.test_rm_storage_model import _mongod_on, _stop_mongod, _wait_primary

OPTION = ("--wiredTigerCollectionBlockCompressor", "zstd")


def _compressor(client: Any) -> tuple:
    """The `block_compressor` a new collection's table was made with."""

    def made() -> str:
        db = client["app"]
        db.create_collection("c")
        created = db.command("collStats", "c")["wiredTiger"]["creationString"]
        m = re.search(r"(?:^|,)block_compressor=([^,]*)", created)
        return m.group(1) if m else ""

    return mongo_answer(made)


@pytest.mark.backlog("RM-10014")
def test_the_collection_block_compressor_option(tmp_path: Path) -> None:
    store = tmp_path / "mongod"
    store.mkdir()
    proc, mongod = _mongod_on(store, None, "rs0", *OPTION)
    try:
        assert mongod is not None, "mongod refused the option"
        host, port = mongod.address or ("127.0.0.1", 0)
        _wait_primary(mongod, f"{host}:{port}")
        want = _compressor(mongod)
    finally:
        _stop_mongod(proc, mongod)
    assert want == ("ok", "zstd")
    with rust_mongo_server(tmp_path / "rust", *OPTION) as rust:
        assert _compressor(rust) == want
