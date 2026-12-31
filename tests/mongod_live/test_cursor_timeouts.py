"""Which idle cursors `cursorTimeoutMillis` closes, against mongod 8.2.

mongod closes one nobody has read for that long, unless it was opened with
`noCursorTimeout` or in a session: a session's cursors go when it ends or
expires. This server closed all four kinds (2026-12-31), so a driver's
program that took more than ten minutes over a batch lost its cursor.
"""

from __future__ import annotations

import socket
import struct
import time
import uuid
from typing import Any

import bson

from tests.mongod_live.conftest import same


class Wire:
    """One connection that sends commands exactly as given: pymongo puts
    every command in a session of its own."""

    def __init__(self, client: Any) -> None:
        self.sock = socket.create_connection(client.address, timeout=60)

    def __call__(self, db: str, command: dict) -> dict:
        body = struct.pack("<iB", 0, 0) + bson.encode({**command, "$db": db})
        self.sock.sendall(struct.pack("<iiii", 16 + len(body), 1, 0, 2013) + body)
        length = struct.unpack("<i", self._read(16)[:4])[0]
        return bson.decode(self._read(length - 16)[5:])

    def _read(self, n: int) -> bytes:
        out = b""
        while len(out) < n:
            part = self.sock.recv(n - len(out))
            assert part, "the server closed the connection"
            out += part
        return out


KINDS = {
    "no session": (False, {}),
    "no session, noCursorTimeout": (False, {"noCursorTimeout": True}),
    "session": (True, {}),
    "session, noCursorTimeout": (True, {"noCursorTimeout": True}),
    "tailable": (False, {"tailable": True}),
    "read on": (False, {}),
}


def test_only_a_cursor_outside_a_session_times_out(rust_mongo: Any, mongod: Any) -> None:
    answers = []
    for client in (rust_mongo, mongod):
        client.drop_database("idle_cursors")
        db = client.idle_cursors
        db.create_collection("c", capped=True, size=100_000)
        db.c.insert_many([{"a": i} for i in range(50)])
        wire = Wire(client)
        lsid = {"id": bson.Binary(uuid.uuid4().bytes, 4)}
        before = client.admin.command("serverStatus")["metrics"]["cursor"]
        opened = {}
        for kind, (session, options) in KINDS.items():
            find = {"find": "c", "batchSize": 2, **options}
            reply = wire("idle_cursors", {**find, "lsid": lsid} if session else find)
            opened[kind] = (reply["cursor"]["id"], session)
        read_on = {"getMore": opened["read on"][0], "collection": "c", "batchSize": 2}
        assert wire("idle_cursors", read_on)["ok"] == 1.0
        was = wire("admin", {"setParameter": 1, "cursorTimeoutMillis": 1000})["was"]
        try:
            # mongod looks for idle cursors every four seconds.
            time.sleep(10)
            after = client.admin.command("serverStatus")["metrics"]["cursor"]
        finally:
            wire("admin", {"setParameter": 1, "cursorTimeoutMillis": was})
        outcome = {}
        for kind, (cursor, session) in opened.items():
            more = {"getMore": cursor, "collection": "c", "batchSize": 2}
            reply = wire("idle_cursors", {**more, "lsid": lsid} if session else more)
            outcome[kind] = reply.get("codeName", "read on")
            wire("idle_cursors", {"killCursors": "c", "cursors": [cursor]})
        answers.append((outcome, _moved(before, after)))
    ours, theirs = answers
    assert theirs[0]["session"] == "read on", theirs
    assert theirs[0]["no session"] == "CursorNotFound", theirs
    same(ours, theirs)


def _moved(before: dict, after: dict) -> dict:
    out = {}
    for key, value in after.items():
        if isinstance(value, dict):
            out[key] = _moved(before[key], value)
        else:
            out[key] = value - before[key]
    return out
