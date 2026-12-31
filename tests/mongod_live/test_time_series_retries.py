"""A retryable insert into a time-series collection, sent again.

mongod names each measurement's statement in the oplog entry of the bucket
that took it in, so a retry stores nothing, also after a restart. This server
once kept those statements in memory only: a retry after a restart stored the
measurements a second time.
"""

from __future__ import annotations

import datetime
import socket
import struct
import uuid
from collections.abc import Iterator
from contextlib import closing, contextmanager
from typing import Any

import bson
import pytest

from tests.backlog.conftest import rust_mongo_server
from tests.mongod_live.conftest import same

DB = "ts_retries"
AT = datetime.datetime(2026, 1, 1)

#: The metadata value of each measurement of an insert, and its options.
#: `1` is a bucket that is open already.
INSERTS: dict[str, tuple[list[int], dict]] = {
    "one": ([2], {}),
    "two in a bucket": ([2, 2], {}),
    "two buckets": ([2, 3], {}),
    "into an open bucket": ([1], {}),
    "two into an open bucket": ([1, 1], {}),
    "unordered": ([2, 3, 2], {"ordered": False}),
    "an open and a new bucket": ([1, 2], {}),
    "statement ids of its own": ([2, 3, 2], {"stmtIds": [10, 11, 13]}),
}


@contextmanager
def _raw(client: Any) -> Iterator[Any]:
    """Commands on a socket: pymongo puts its own session in place of one
    given in a command."""
    with closing(socket.create_connection(client.address)) as sock:

        def read(n: int) -> bytes:
            out = b""
            while len(out) < n:
                got = sock.recv(n - len(out))
                assert got, "the server closed the connection"
                out += got
            return out

        def command(body: dict) -> dict:
            section = b"\0\0\0\0\0" + bson.encode({**body, "$db": DB})
            sock.sendall(struct.pack("<iiii", 16 + len(section), 1, 0, 2013) + section)
            return bson.decode(read(struct.unpack("<i", read(4))[0] - 4)[17:])

        yield command


def _insert(lsid: dict, metas: list[int], options: dict) -> dict:
    documents = [{"t": AT, "m": m, "v": i} for i, m in enumerate(metas)]
    return {
        "insert": "ts",
        "documents": documents,
        "lsid": lsid,
        "txnNumber": bson.Int64(1),
        **options,
    }


def _session() -> dict:
    return {"id": bson.Binary.from_uuid(uuid.uuid4())}


def _collection(client: Any) -> Any:
    client.drop_database(DB)
    db = client[DB]
    db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
    db.ts.insert_one({"t": AT, "m": 1, "v": -1})
    return db


def _said(reply: dict) -> dict:
    return {k: v for k, v in reply.items() if k in ("n", "ok", "retriedStmtIds", "writeErrors")}


def _retried(client: Any) -> tuple[int, int]:
    counts = client.admin.command("serverStatus")["transactions"]
    return counts["retriedCommandsCount"], counts["retriedStatementsCount"]


def _statements(client: Any, lsid: dict) -> list:
    """The statements each oplog entry of the session names; mongod groups
    the new buckets of an ordered insert in one entry."""
    entries = client.local["oplog.rs"].find({"lsid.id": lsid["id"]}).sort("$natural", 1)
    named = [
        op["stmtId"] for e in entries for op in (e["o"].get("applyOps") or [e]) if "stmtId" in op
    ]
    return sorted(named, key=repr)


@pytest.mark.parametrize("name", INSERTS)
def test_a_retry_stores_nothing(rust_mongo: Any, mongod_rs: Any, name: str) -> None:
    answers = []
    for client in (rust_mongo, mongod_rs):
        db, lsid = _collection(client), _session()
        with _raw(client) as command:
            first = _said(command(_insert(lsid, *INSERTS[name])))
            stored = db.ts.count_documents({})
            before = _retried(client)
            again = _said(command(_insert(lsid, *INSERTS[name])))
            after = _retried(client)
        assert db.ts.count_documents({}) == stored
        rows = client.config.transactions.count_documents({"_id.id": lsid["id"]})
        moved = [b - a for a, b in zip(before, after, strict=True)]
        answers.append((first, again, moved, rows, _statements(client, lsid)))
    same(*answers)


def test_a_retry_after_a_restart_stores_nothing(tmp_path: Any) -> None:
    """mongod 8.2.11 answers each as it answered the first attempt, and stores
    a statement it has not seen (2026-12-31)."""
    sessions = {name: _session() for name in INSERTS}
    with rust_mongo_server(tmp_path) as client:
        db = _collection(client)
        with _raw(client) as command:
            for name, lsid in sessions.items():
                assert command(_insert(lsid, *INSERTS[name]))["n"] == len(INSERTS[name][0])
        stored = db.ts.count_documents({})
    with rust_mongo_server(tmp_path) as client, _raw(client) as command:
        for name, lsid in sessions.items():
            metas, options = INSERTS[name]
            reply = _said(command(_insert(lsid, metas, options)))
            assert reply == {"n": len(metas), "ok": 1.0}, name
            assert client[DB].ts.count_documents({}) == stored, name
        # One statement more than the first attempt had.
        assert command(_insert(sessions["two buckets"], [2, 3, 4], {}))["n"] == 3
        assert client[DB].ts.count_documents({}) == stored + 1
