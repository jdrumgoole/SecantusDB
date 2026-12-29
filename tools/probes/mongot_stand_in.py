"""A stand-in for `mongot`, to measure what `mongod` itself does with a search.

mongod hands `$vectorSearch` and the search-index commands to `mongot`, a
second process this repository has no copy of. What mongod checks before it
asks, and what it makes of the answer (the score as metadata, the stages
behind it, `explain`), can still be measured against the real mongod: this
speaks enough of the wire protocol to be asked, and answers with the replies
it is given.

    with MongotStandIn() as mongot:
        mongot.replies["vectorSearch"] = found([(2, 1.0), (0, 0.5)])
        # mongod --setParameter mongotHost=127.0.0.1:<mongot.port>
        #        --setParameter searchIndexManagementHostAndPort=...
        #        --setParameter useGrpcForSearch=false

It says nothing about what `mongot` answers: that is MongoDB's documentation.
"""

from __future__ import annotations

import socket
import struct
import threading
from typing import Any

import bson
from bson import Int64

_OP_REPLY, _OP_QUERY, _OP_MSG = 1, 2004, 2013
_HELLO = {
    "ismaster": True,
    "isWritablePrimary": True,
    "maxBsonObjectSize": 16 * 1024 * 1024,
    "maxMessageSizeBytes": 48_000_000,
    "maxWriteBatchSize": 100_000,
    "minWireVersion": 0,
    "maxWireVersion": 27,
    "ok": 1.0,
}


def found(scores: list[tuple[Any, float]]) -> dict[str, Any]:
    """The reply to a `vectorSearch`: each `_id` with its score, best first."""
    return {
        "cursor": {
            "id": Int64(0),
            "ns": "db.c",
            "nextBatch": [{"_id": i, "$vectorSearchScore": score} for i, score in scores],
        },
        "explain": {"query": {"type": "WrappedKnnQuery"}},
        "ok": 1.0,
    }


def listed(indexes: list[dict[str, Any]]) -> dict[str, Any]:
    """The reply to a `manageSearchIndex` that lists indexes."""
    return {"cursor": {"id": Int64(0), "ns": "db.c", "firstBatch": indexes}, "ok": 1.0}


class MongotStandIn:
    """Listens on a free port of the loopback interface until closed."""

    def __init__(self) -> None:
        self.replies: dict[str, dict[str, Any]] = {}
        self._listener = socket.create_server(("127.0.0.1", 0))
        self.port: int = self._listener.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def __enter__(self) -> MongotStandIn:
        return self

    def __exit__(self, *_: object) -> None:
        # `shutdown` ends the `accept` a `close` alone leaves waiting.
        self._listener.shutdown(socket.SHUT_RDWR)
        self._listener.close()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self._listener.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _answer(self, command: dict[str, Any]) -> dict[str, Any]:
        if {"hello", "isMaster", "ismaster"} & command.keys():
            return _HELLO
        return self.replies.get(next(iter(command)), {"ok": 1.0})

    def _serve(self, conn: socket.socket) -> None:
        with conn, conn.makefile("rb") as read:
            while len(header := read.read(16)) == 16:
                length, request, _, op = struct.unpack("<iiii", header)
                body = read.read(length - 16)
                if op == _OP_MSG:
                    # The flags, a section's kind, and the command document.
                    reply = self._answer(_document(body, 5))
                    out = struct.pack("<IB", 0, 0) + bson.encode(reply)
                elif op == _OP_QUERY:
                    # The flags, a collection name, and two counts.
                    reply = self._answer(_document(body, body.index(b"\0", 4) + 9))
                    out = struct.pack("<iqii", 8, 0, 0, 1) + bson.encode(reply)
                    op = _OP_REPLY
                else:
                    raise ValueError(f"unexpected opcode {op}")
                conn.sendall(struct.pack("<iiii", 16 + len(out), 1, request, op) + out)


def _document(body: bytes, at: int) -> dict[str, Any]:
    (size,) = struct.unpack_from("<i", body, at)
    return bson.decode(body[at : at + size])
