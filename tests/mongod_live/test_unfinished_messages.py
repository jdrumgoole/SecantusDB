"""A connection that has not finished sending holds up nobody else.

This server gave all connections' messages one budget, taken from the length
a header declared, so a few connections that declared large messages and sent
no more of them stopped every other connection's commands. mongod has no
budget across connections. A length below a header's own size ends the
connection on both. Measured mongod 8.2.11, 2026-12-29.
"""

from __future__ import annotations

import socket
import struct
from typing import Any

import pymongo

from tests.mongod_live.conftest import same

_LARGEST = 48_000_000
_DECLARED = [_LARGEST] * 11 + [10_000_000] * 6


def _connect(client: Any) -> socket.socket:
    return socket.create_connection(client.address, timeout=10)


def _header(length: int) -> bytes:
    return struct.pack("<iiii", length, 1, 0, 2013)


def _answered_beside(client: Any, declared: list[int]) -> dict[str, Any]:
    held = []
    try:
        for length in declared:
            sock = _connect(client)
            held.append(sock)
            sock.sendall(_header(length) + b"\0")
        host, port = client.address
        with pymongo.MongoClient(
            host=host,
            port=port,
            directConnection=True,
            serverSelectionTimeoutMS=8000,
            timeoutMS=8000,
        ) as other:
            return {
                "ping": other.admin.command("ping")["ok"],
                "large insert": other.unfinished.c.insert_one({"x": "a" * 8_000_000}).acknowledged,
            }
    finally:
        for sock in held:
            sock.close()


def test_declared_but_unsent_messages_hold_up_no_other_connection(
    rust_mongo: Any, mongod: Any
) -> None:
    ours = _answered_beside(rust_mongo, _DECLARED)
    assert ours == {"ping": 1.0, "large insert": True}
    same(ours, _answered_beside(mongod, _DECLARED))


def _after_length(client: Any, length: int) -> bytes:
    with _connect(client) as sock:
        sock.sendall(_header(length))
        return sock.recv(16)


def test_a_length_no_message_has_ends_the_connection(rust_mongo: Any, mongod: Any) -> None:
    for length in (-(2**31), -1, 0, 15, _LARGEST + 1):
        # Another connection's unfinished message must not keep this one waiting.
        with _connect(rust_mongo) as sock:
            sock.sendall(_header(1000) + b"\0")
            ours = _after_length(rust_mongo, length)
        assert ours == b"", length
        same(ours, _after_length(mongod, length))
