"""A session belongs to the user who opened it: two users naming one session
id have a session each.

mongod's logical session id is the pair of the id the client sent and the
SHA-256 of `user@db`. This server kept a session under the id alone, so with
access control on a user who named another's session id read inside that
user's open transaction, aborted it, had a retryable write answered from the
other's history without running it, and killed the other's cursors;
`killSessions: []` from any user killed everyone's. Every answer here is
compared with a live mongod 8.2 replica set started with `--auth`. Found
2026-12-29 (issue #1226).
"""

from __future__ import annotations

import hashlib
import re
import struct
import uuid
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from typing import Any

import bson
import pymongo
import pytest
from bson import Int64
from bson.binary import Binary

from tests.mongod_live.conftest import same
from tests.mongod_live.test_password_snipping import _as, _mongod_with_auth, _ours_with_auth

_KEPT = ("ok", "code", "codeName", "errmsg", "n", "retriedStmtIds")
_OPEN = {"startTransaction": True, "autocommit": False}
_IN = {"autocommit": False}


def _send(client: Any, db: str, command: dict, lsid: Any = None, **fields: Any) -> dict:
    """`command` with exactly this `lsid`, on a connection `client` has
    logged in: a driver puts its own session's in its place."""
    message = {**command, **fields, "$db": db}
    if lsid is not None:
        message["lsid"] = lsid
    body = bson.encode(message)
    client.admin.command("ping")
    with client._conn_for_writes(None, "raw") as conn:
        sock = conn.conn.get_conn

        def read(n: int) -> bytes:
            got = b""
            while len(got) < n:
                piece = sock.recv(n - len(got))
                assert piece, "the server closed the connection"
                got += piece
            return got

        head = struct.pack("<iiiiIB", 21 + len(body), 7, 0, 2013, 0, 0)
        sock.sendall(head + body)
        (length,) = struct.unpack("<i", read(16)[:4])
        return bson.decode(read(length - 16)[5:])


def _brief(reply: dict) -> dict:
    out = {k: reply[k] for k in _KEPT if k in reply}
    if "errmsg" in out:
        out["errmsg"] = re.sub(r"cursor \d+", "cursor N", out["errmsg"])
    return out


def _session(byte: int) -> dict:
    return {"id": Binary(bytes([byte]) * 16, 4)}


def _uid(user: str) -> Binary:
    return Binary(hashlib.sha256(user.encode()).digest(), 0)


class _Users:
    """Two users of the same rights, root, and a client that logs in as none."""

    def __init__(self, host: str, port: int) -> None:
        boot = pymongo.MongoClient(host=host, port=port, directConnection=True)
        boot.admin.command({"createUser": "root", "pwd": "root-pw", "roles": ["root"]})
        boot.close()
        self.root = _as(host, port, "root", "root-pw")
        self.root.t.m.insert_many([{"_id": i} for i in range(20)])
        role = [{"role": "readWrite", "db": "t"}]
        for user in ("a", "b"):
            self.root.admin.command({"createUser": user, "pwd": "pw", "roles": role})
        self.a = _as(host, port, "a", "pw")
        self.b = _as(host, port, "b", "pw")
        self.nobody = pymongo.MongoClient(host=host, port=port, directConnection=True)

    def close(self) -> None:
        for client in (self.root, self.a, self.b, self.nobody):
            client.close()

    def cursor(self, client: Any, lsid: dict | None) -> int:
        return _send(client, "t", {"find": "m", "batchSize": 1}, lsid)["cursor"]["id"]

    def more(self, client: Any, cursor: int, lsid: dict | None, **fields: Any) -> dict:
        command = {"getMore": cursor, "collection": "m", "batchSize": 1}
        return _brief(_send(client, "t", command, lsid, **fields))


def _transactions(u: _Users) -> dict[str, Any]:
    lsid, one = _session(1), Int64(1)
    out: dict[str, Any] = {}

    def insert(client: Any, key: str, n: int, **fields: Any) -> dict:
        command = {"insert": "m", "documents": [{"_id": key}]}
        return _brief(_send(client, "t", command, lsid, txnNumber=Int64(n), **fields))

    def end(client: Any, name: str, n: int) -> dict:
        return _brief(_send(client, "admin", {name: 1}, lsid, txnNumber=Int64(n), **_IN))

    out["a opens"] = insert(u.a, "of a", 1, **_OPEN)
    out["b reads in it"] = _brief(
        _send(u.b, "t", {"find": "m", "filter": {"_id": "of a"}}, lsid, txnNumber=one, **_IN)
    )
    out["b aborts it"] = end(u.b, "abortTransaction", 1)
    out["b commits it"] = end(u.b, "commitTransaction", 1)
    out["b opens its own"] = insert(u.b, "of b", 2, **_OPEN)
    out["b kills the session"] = _brief(_send(u.b, "admin", {"killSessions": [lsid]}, _session(99)))
    out["a commits"] = end(u.a, "commitTransaction", 1)
    out["b commits after killing it"] = end(u.b, "commitTransaction", 2)
    out["there"] = [d["_id"] for d in u.root.t.m.find({"_id": {"$in": ["of a", "of b"]}})]
    return out


def _retryable_writes(u: _Users) -> dict[str, Any]:
    lsid = _session(2)

    def insert(client: Any, key: str, n: int) -> dict:
        command = {"insert": "m", "documents": [{"_id": key}]}
        return _brief(_send(client, "t", command, lsid, txnNumber=Int64(n)))

    return {
        "a": insert(u.a, "ra", 1),
        "b, the same id and number": insert(u.b, "rb", 1),
        "a again": insert(u.a, "ra", 1),
        "b, a later number": insert(u.b, "rb 9", 9),
        "a, its next number": insert(u.a, "ra 2", 2),
        "a, an old number": insert(u.a, "ra 0", 0),
        "there": sorted(d["_id"] for d in u.root.t.m.find({"_id": {"$regex": "^r"}})),
        "rows": u.root.config.transactions.count_documents({"_id.id": lsid["id"]}),
    }


def _kills(u: _Users) -> dict[str, Any]:
    lsid, of_a = _session(3), {**_session(3), "uid": _uid("a@admin")}
    cases: dict[str, tuple[Any, dict]] = {
        "b by id": (u.b, {"killSessions": [lsid]}),
        "root by id": (u.root, {"killSessions": [lsid]}),
        "a by id": (u.a, {"killSessions": [lsid]}),
        "b by id and owner": (u.b, {"killSessions": [of_a]}),
        "root by id and owner": (u.root, {"killSessions": [of_a]}),
        "b all its own": (u.b, {"killSessions": []}),
        "root all its own": (u.root, {"killSessions": []}),
        "root everyone's": (u.root, {"killAllSessions": []}),
        "b everyone's": (u.b, {"killAllSessions": []}),
        "root a user's": (u.root, {"killAllSessions": [{"user": "b", "db": "admin"}]}),
    }
    out: dict[str, Any] = {}
    for name, (who, command) in cases.items():
        a, b = u.cursor(u.a, lsid), u.cursor(u.b, lsid)
        reply = _brief(_send(who, "admin", command))
        # mongod's refusal of `killAllSessions` prints the whole request.
        reply.pop("errmsg", None)
        left = (u.more(u.a, a, lsid)["ok"], u.more(u.b, b, lsid)["ok"])
        out[name] = [reply, *left]
    return out


def _named_owner(u: _Users) -> dict[str, Any]:
    out: dict[str, Any] = {}
    uids = {
        "a": _uid("a@admin"),
        "b": _uid("b@admin"),
        "nobody": _uid(""),
        "short": Binary(b"abc", 0),
        "wrong subtype": Binary(b"x" * 32, 5),
        "null": None,
    }
    for named, uid in uids.items():
        lsid = {**_session(4), "uid": uid}
        for who in ("a", "root", "nobody"):
            client = getattr(u, who)
            out[f"{who} find, {named}"] = _brief(_send(client, "t", {"find": "m"}, lsid))
            out[f"{who} ping, {named}"] = _brief(_send(client, "t", {"ping": 1}, lsid))
            for command in ("endSessions", "refreshSessions", "killSessions"):
                reply = _send(client, "admin", {command: [lsid]}, _session(5))
                out[f"{who} {command}, {named}"] = _brief(reply)
    of_b = {**_session(4), "uid": uids["b"]}
    out["an unknown field first"] = _brief(_send(u.a, "t", {"find": "m", "zz": 1}, of_b))
    out["before the privilege"] = _brief(_send(u.a, "admin", {"shutdown": 1}, of_b))
    out["before the number"] = _brief(_send(u.a, "t", {"find": "m"}, of_b, txnNumber=Int64(-1)))
    return out


def _get_more(u: _Users) -> dict[str, Any]:
    out: dict[str, Any] = {}
    mine, other = _session(6), _session(7)
    for who in ("a", "root"):
        client = getattr(u, who)
        cursor = u.cursor(client, mine)
        out[f"{who}, another session"] = u.more(client, cursor, other)
        out[f"{who}, no session"] = u.more(client, cursor, None)
        out[f"{who}, a transaction"] = u.more(client, cursor, mine, txnNumber=Int64(1), **_OPEN)
        cursor = u.cursor(client, None)
        out[f"{who}, opened in none"] = u.more(client, cursor, other)
    return out


def _nobody_logged_in(u: _Users) -> dict[str, Any]:
    commands: dict[str, dict] = {
        "unknown field": {"find": "m", "zz": 1},
        "wrong type": {"find": "m", "limit": "x"},
        "maxTimeMS": {"find": "m", "maxTimeMS": "x"},
        "txnNumber": {"find": "m", "txnNumber": "x"},
        "documents": {"insert": "m", "documents": 5},
        "readConcern": {"find": "m", "readConcern": 5},
        "a NUL": {"find": "m\0x"},
        "unknown command": {"nosuch": 1},
        "off admin": {"killOp": 1},
    }
    out = {k: _brief(_send(u.nobody, "t", c, _session(8))) for k, c in commands.items()}
    for name, lsid in {"no id": {}, "string id": {"id": "x"}, "no document": 5}.items():
        out[f"find, {name}"] = _brief(_send(u.nobody, "t", {"find": "m"}, lsid))
        out[f"ping, {name}"] = _brief(_send(u.nobody, "t", {"ping": 1}, lsid))
    return out


_PARTS: dict[str, Callable[[_Users], dict[str, Any]]] = {
    "transactions": _transactions,
    "retryable writes": _retryable_writes,
    "kills": _kills,
    "a named owner": _named_owner,
    "getMore": _get_more,
    "nobody logged in": _nobody_logged_in,
}


def _measured(host: str, port: int) -> dict[str, Any]:
    users = _Users(host, port)
    try:
        return {name: part(users) for name, part in _PARTS.items()}
    finally:
        users.close()


@pytest.fixture(scope="module")
def answers(tmp_path_factory: pytest.TempPathFactory) -> dict[str, dict[str, Any]]:
    tmp = tmp_path_factory.mktemp("owners")
    key = tmp / "key"
    key.write_text(uuid.uuid4().hex)
    key.chmod(0o600)

    def ours() -> dict[str, Any]:
        with _ours_with_auth(tmp / "store", member=True) as (host, port, _):
            return _measured(host, port)

    def theirs() -> dict[str, Any]:
        with _mongod_with_auth("--replSet", "owners", "--keyFile", str(key)) as (host, port, _):
            boot = pymongo.MongoClient(host=host, port=port, directConnection=True)
            member = {"_id": 0, "host": f"{host}:{port}"}
            boot.admin.command({"replSetInitiate": {"_id": "owners", "members": [member]}})
            boot.close()
            # A driver waits for the member to be primary.
            waits = pymongo.MongoClient(host=host, port=port, replicaSet="owners")
            assert waits.primary or waits.admin.command("ping")
            waits.close()
            return _measured(host, port)

    with ThreadPoolExecutor(2) as pool:
        ran = pool.submit(ours), pool.submit(theirs)
        return {"secantusd-mdb": ran[0].result(), "mongod": ran[1].result()}


@pytest.mark.parametrize("part", _PARTS)
def test_a_session_is_its_users_own(answers: dict[str, dict[str, Any]], part: str) -> None:
    ours, theirs = answers["secantusd-mdb"][part], answers["mongod"][part]
    for name, answer in theirs.items():
        same({name: ours[name]}, {name: answer})


def test_the_comparison_reached_what_it_compares(answers: dict[str, dict[str, Any]]) -> None:
    """mongod kept the two users' sessions apart, so the cases above are not
    two servers refusing alike."""
    theirs = answers["mongod"]
    assert theirs["transactions"]["there"] == ["of a"]
    assert theirs["retryable writes"]["there"] == ["ra", "ra 2", "rb", "rb 9"]
    assert theirs["retryable writes"]["rows"] == 2
    assert theirs["kills"]["b by id"] == [{"ok": 1.0}, 1.0, 0.0]
    assert theirs["kills"]["b all its own"] == [{"ok": 1.0}, 1.0, 0.0]


def test_one_client_cannot_use_up_the_cursors(rust_mongo: Any, mongod: Any) -> None:
    """mongod caps the open cursors at no number. This server stopped at
    10,000 for all clients together, so one client that left that many open
    shut every other out (issue #1747)."""
    for client in (rust_mongo, mongod):
        db = client["many_cursors"]
        db.c.insert_many([{"_id": i} for i in range(3)])
        ids = [
            db.command({"find": "c", "batchSize": 1, "noCursorTimeout": True})["cursor"]["id"]
            for _ in range(10_050)
        ]
        assert len(set(ids)) == 10_050
        for i in range(0, len(ids), 1000):
            killed = db.command({"killCursors": "c", "cursors": ids[i : i + 1000]})
            assert killed["cursorsKilled"] == ids[i : i + 1000]
        client.drop_database("many_cursors")
