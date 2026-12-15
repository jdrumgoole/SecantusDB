"""Wire compression against the mongod on the same machine
(`tasks/plan-windows-mdb.md`, Phase 4).

The negotiation and the three compressors are platform-independent code in
this server, but mongod's own build differs by platform, so whether the two
agree is checked where each runs: the Windows lane runs this file beside
mongod.exe 8.2.11, as the backlog tests do it on Linux
(`tests/backlog/test_rm_029_056.py::test_hello_names_compressors`,
`tests/backlog/test_rm_found_2026_10_15.py::test_server_status_reports_compression_counters`).

Measured on Windows 11 (build 26300), mongod 8.2.11, 2026-12-15: a first
`hello` offering `[snappy, zstd, zlib, noop]` negotiates
`[snappy, zstd, zlib]` in the client's order; `[noop]` negotiates nothing
(no `compression` field); `[lz4, zlib]` negotiates `[zlib]`; and a
zlib-compressed `ping` is answered zlib-compressed. `secantusd-mdb` gave the
same on every offer.

Needs pymongo's `snappy` and `zstd` extras (`pymongo[snappy,zstd]`): without
them pymongo drops the compressor and the counters below fail.
"""

from __future__ import annotations

import socket
import struct
import zlib
from typing import Any

import bson
import pymongo
import pytest

from tests.backlog.conftest import RS_BINARY, mongod, rust_mongo  # noqa: F401 - fixtures
from tests.mongod_reference import MONGOD

pytestmark = [
    pytest.mark.skipif(not MONGOD, reason="needs mongod on PATH (the reference)"),
    pytest.mark.skipif(
        not RS_BINARY.exists(), reason="secantusd-mdb not built (or set SECANTUSDB_BIN)"
    ),
]

_OFFERS = [
    ["snappy", "zstd", "zlib", "noop"],
    ["zlib", "zstd", "snappy"],
    ["zstd", "snappy"],
    ["zlib"],
    ["noop"],
    ["lz4", "zlib"],
    [],
]

_OP_MSG, _OP_COMPRESSED, _ZLIB = 2013, 2012, 2


def _op_msg(doc: dict, request_id: int) -> bytes:
    body = struct.pack("<I", 0) + b"\x00" + bson.encode(doc)
    return struct.pack("<iiii", 16 + len(body), request_id, 0, _OP_MSG) + body


def _recv(sock: socket.socket, n: int) -> bytes:
    out = b""
    while len(out) < n:
        chunk = sock.recv(n - len(out))
        assert chunk, "the server closed the connection"
        out += chunk
    return out


def _reply(sock: socket.socket) -> tuple[int | None, dict]:
    """(the compressor id the reply came under, or None; the reply)."""
    length, _rid, _to, opcode = struct.unpack("<iiii", _recv(sock, 16))
    rest = _recv(sock, length - 16)
    compressor = None
    if opcode == _OP_COMPRESSED:
        opcode, _size, compressor = struct.unpack("<iiB", rest[:9])
        assert compressor == _ZLIB, compressor
        rest = zlib.decompress(rest[9:])
    assert opcode == _OP_MSG, opcode
    return compressor, bson.decode(rest[5:])


def _negotiation(client: pymongo.MongoClient, offer: list[str]) -> tuple:
    """A fresh connection's first `hello`, offering `offer`: what the server
    negotiates, and, when zlib is among it, under what a zlib-compressed
    `ping` is answered."""
    host, port = client.address
    with socket.create_connection((host, port), timeout=10) as sock:
        sock.sendall(_op_msg({"hello": 1, "$db": "admin", "compression": offer}, 1))
        _, hello = _reply(sock)
        negotiated = hello.get("compression")
        answered = None
        if negotiated and "zlib" in negotiated:
            inner = _op_msg({"ping": 1, "$db": "admin"}, 2)[16:]
            body = struct.pack("<iiB", _OP_MSG, len(inner), _ZLIB) + zlib.compress(inner)
            sock.sendall(struct.pack("<iiii", 16 + len(body), 2, 0, _OP_COMPRESSED) + body)
            compressor, ping = _reply(sock)
            answered = (compressor, ping["ok"])
    return negotiated, answered


def test_hello_negotiates_compression_as_mongod(rust_mongo: Any, mongod: Any) -> None:  # noqa: F811
    got = {tuple(o): _negotiation(rust_mongo, o) for o in _OFFERS}
    want = {tuple(o): _negotiation(mongod, o) for o in _OFFERS}
    assert got == want


@pytest.mark.parametrize("compressor", ["snappy", "zstd", "zlib"])
def test_a_round_trip_under_each_compressor(
    rust_mongo: Any,  # noqa: F811
    mongod: Any,  # noqa: F811
    compressor: str,
) -> None:
    """pymongo compressing with `compressor`: a large document goes in and
    comes back whole, and `serverStatus` counts bytes through the compressor
    and the decompressor, on both servers."""
    doc = {"_id": compressor, "s": "abc" * 50_000, "n": list(range(2_000))}

    def run(reference: pymongo.MongoClient) -> tuple:
        host, port = reference.address
        with pymongo.MongoClient(
            host=host,
            port=port,
            compressors=compressor,
            directConnection=True,
            serverSelectionTimeoutMS=10_000,
        ) as client:
            coll = client["wire_compression"]["c"]
            coll.delete_many({"_id": compressor})
            coll.insert_one(doc)
            back = coll.find_one({"_id": compressor})
            counters = client.admin.command("serverStatus")["network"]["compression"]
        sides = counters[compressor]
        return (
            back == doc,
            sorted(counters),
            sides["compressor"]["bytesIn"] > 0 and sides["compressor"]["bytesOut"] > 0,
            sides["decompressor"]["bytesIn"] > 0 and sides["decompressor"]["bytesOut"] > 0,
        )

    want = run(mongod)
    assert want == (True, ["snappy", "zlib", "zstd"], True, True), (
        f"mongod did not see {compressor}: is pymongo[snappy,zstd] installed? {want}"
    )
    assert run(rust_mongo) == want
