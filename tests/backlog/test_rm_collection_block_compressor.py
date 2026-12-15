"""mongod's `--wiredTigerCollectionBlockCompressor` (RM-10014): the
compressor a new collection's table is made with (`none`, `snappy`, `zlib`,
`zstd`; snappy by default). `secantusd-mdb` refused the option ("unknown
argument") and offered only its own `--block-compressor lz4|zlib|none`.
Measured 2026-12-14 and 2026-12-15 against mongod 8.2.11 on Windows 11
build 26300: each of the four makes the new collection's table with it,
`getCmdLineOpts` lists it under
`storage.wiredTiger.collectionConfig.blockCompressor`, and any other value
stops mongod at initialisation with exit code 1 and "Compression option must
be one of: 'none', 'snappy', 'zlib', or 'zstd'".
"""

from __future__ import annotations

import re
import subprocess
from pathlib import Path
from typing import Any

import pytest

from tests.backlog.conftest import RS_BINARY, mongo_answer, rust_mongo_server
from tests.backlog.test_rm_storage_model import _mongod_on, _stop_mongod, _wait_primary
from tests.mongod_reference import MONGOD

FLAG = "--wiredTigerCollectionBlockCompressor"
REFUSAL = "Compression option must be one of: 'none', 'snappy', 'zlib', or 'zstd'"


def _answers(client: Any) -> tuple:
    """The `block_compressor` a new collection's table was made with, and
    the option as `getCmdLineOpts` reports it."""

    def made() -> tuple:
        db = client["app"]
        db.create_collection("c")
        created = db.command("collStats", "c")["wiredTiger"]["creationString"]
        m = re.search(r"(?:^|,)block_compressor=([^,]*)", created)
        parsed = client.admin.command("getCmdLineOpts")["parsed"]
        option = parsed.get("storage", {}).get("wiredTiger", {}).get("collectionConfig")
        return (m.group(1) if m else "", option)

    return mongo_answer(made)


def _mongod_answers(store: Path, *args: str) -> tuple:
    proc, mongod = _mongod_on(store, None, "rs0", *args)
    try:
        assert mongod is not None, "mongod refused the option"
        host, port = mongod.address or ("127.0.0.1", 0)
        _wait_primary(mongod, f"{host}:{port}")
        return _answers(mongod)
    finally:
        _stop_mongod(proc, mongod)


@pytest.mark.backlog_fixed("RM-10014")
@pytest.mark.parametrize("name", ["zstd", "zlib", "none", "snappy"])
def test_the_collection_block_compressor_option(tmp_path: Path, name: str) -> None:
    (tmp_path / "mongod").mkdir()
    want = _mongod_answers(tmp_path / "mongod", FLAG, name)
    assert want[0] == "ok", want
    with rust_mongo_server(tmp_path / "rust", FLAG, name) as rust:
        assert _answers(rust) == want


def _refusal(argv: list[str]) -> tuple[int, bool]:
    """The exit code of a server started with `argv`, and whether its output
    carries mongod's message."""
    out = subprocess.run(argv, capture_output=True, text=True, timeout=60)
    return out.returncode, REFUSAL in out.stdout + out.stderr


@pytest.mark.backlog_fixed("RM-10014")
@pytest.mark.parametrize("name", ["lz4", "bogus"])
def test_another_collection_block_compressor_is_refused_as_mongod_refuses_it(
    tmp_path: Path, name: str
) -> None:
    """lz4 too: `--block-compressor lz4` stays this server's own, but
    mongod's option does not take it."""
    assert MONGOD, "no mongod on PATH: the reference server is required"
    (tmp_path / "m").mkdir()
    want = _refusal([MONGOD, "--dbpath", str(tmp_path / "m"), "--port", "0", FLAG, name])
    assert want == (1, True)
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    got = _refusal(
        [str(RS_BINARY), "--port", "0", "--storage-path", str(tmp_path / "r"), FLAG, name]
    )
    assert got == want


# The two siblings the item named, measured 2026-12-15 against mongod 8.2.11
# on Windows 11 build 26300: `--wiredTigerJournalCompressor` takes the same
# four and refuses the rest the same way; `--wiredTigerIndexPrefixCompression`
# takes boost's boolean spellings and refuses anything else as a command-line
# error, exit code 2.


def _sibling_answers(client: Any) -> tuple:
    """A new index's prefix compression, whether the journal compressed any
    record of a write that is worth compressing, and the two options as
    `getCmdLineOpts` reports them."""

    def made() -> tuple:
        db = client["app"]
        db.c.insert_many([{"a": i, "s": "x" * 200} for i in range(2000)])
        db.c.create_index("a")
        created = db.command("collStats", "c")["indexDetails"]["a_1"]["creationString"]
        m = re.search(r"(?:^|,)prefix_compression=([^,]*)", created)
        log = client.admin.command("serverStatus")["wiredTiger"]["log"]
        wired_tiger = client.admin.command("getCmdLineOpts")["parsed"]["storage"].get(
            "wiredTiger", {}
        )
        return (
            m.group(1) if m else "",
            log["log records compressed"] > 0,
            wired_tiger,
        )

    return mongo_answer(made)


@pytest.mark.backlog_fixed("RM-10014")
@pytest.mark.parametrize(
    "args",
    [
        ("--wiredTigerJournalCompressor", "none"),
        ("--wiredTigerJournalCompressor", "zstd"),
        ("--wiredTigerIndexPrefixCompression", "0"),
        ("--wiredTigerIndexPrefixCompression", "true"),
    ],
)
def test_the_journal_compressor_and_index_prefix_compression_options(
    tmp_path: Path, args: tuple[str, str]
) -> None:
    store = tmp_path / "mongod"
    store.mkdir()
    proc, mongod = _mongod_on(store, None, "rs0", *args)
    try:
        assert mongod is not None, "mongod refused the option"
        host, port = mongod.address or ("127.0.0.1", 0)
        _wait_primary(mongod, f"{host}:{port}")
        want = _sibling_answers(mongod)
    finally:
        _stop_mongod(proc, mongod)
    assert want[0] == "ok", want
    with rust_mongo_server(tmp_path / "rust", *args) as rust:
        assert _sibling_answers(rust) == want


def _refused(argv: list[str], message: str) -> tuple[int, bool]:
    out = subprocess.run(argv, capture_output=True, text=True, timeout=60)
    return out.returncode, message in out.stdout + out.stderr


@pytest.mark.backlog_fixed("RM-10014")
@pytest.mark.parametrize(
    ("args", "message"),
    [
        (("--wiredTigerJournalCompressor", "lz4"), REFUSAL),
        (
            ("--wiredTigerIndexPrefixCompression", "maybe"),
            "the argument ('maybe') for option '--wiredTigerIndexPrefixCompression' is "
            "invalid. Valid choices are 'on|off', 'yes|no', '1|0' and 'true|false'",
        ),
    ],
)
def test_a_bad_journal_compressor_or_prefix_compression_is_refused_as_mongod_refuses_it(
    tmp_path: Path, args: tuple[str, str], message: str
) -> None:
    assert MONGOD, "no mongod on PATH: the reference server is required"
    (tmp_path / "m").mkdir()
    want = _refused([MONGOD, "--dbpath", str(tmp_path / "m"), "--port", "0", *args], message)
    assert want[1], want
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    got = _refused(
        [str(RS_BINARY), "--port", "0", "--storage-path", str(tmp_path / "r"), *args], message
    )
    assert got == want
