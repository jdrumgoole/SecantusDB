"""RM-843: a single-document write yields during its scan, as mongod's does.

mongod 8.2.11 (measured 2026-12-29, macOS arm64): an `update` of one, a
`delete` of one and a `findAndModify` give up their locks while they still
look for their document, so another client's write, or its DDL, is let in.
What the write then does depends on what changed: a document it had yet to
reach is read as it is now, one it had chosen is tested again (and chosen
again under a sort), and a collection dropped or renamed, or an index of its
plan dropped, ends it with 175. A multi-document write holds what it matched
before a yield as written. Inside a transaction no write yields, but none
keeps another writer waiting either.

Every case runs on both servers and compares the replies and the documents
left; no test asserts a duration.
"""

from __future__ import annotations

import re
import threading
import time
import uuid
from typing import Any

import pytest
from bson import Binary, Int64

from tests.mongod_live.test_interrupts import DB, SLOW_EXPR, Slow

pytestmark = pytest.mark.backlog_fixed("RM-843")

HIT = {"$set": {"hit": 1}}

#: How long the first document takes to test, in seconds, and how far into it
#: the other command is sent. The rest of the scan is short. The documents are
#: sized from a timing, which a busy machine makes too long and so the
#: documents too small, by several times on a 4-core CI runner: the command
#: must still find the first one under test.
FIRST_DOC = 1.2
SENT_AT = 0.2
REST = 0.05


def _seed(slow: Slow, first: float) -> None:
    """Three documents: `_id` 0 slow to test, the others quick."""
    slow.seed(3, REST)
    outer = max(1, int(slow.outer * first / 2.0))
    slow.run({"update": "c", "updates": [{"q": {"_id": 0}, "u": {"$set": {"outer": outer}}}]})


def _wait_until_running(slow: Slow, command: dict) -> None:
    """Until `command` is listed as running, then `SENT_AT` more."""
    name = next(iter(command))
    ops = {"update": "update", "delete": "remove", "findAndModify": "command"}
    match = {"active": True, "op": ops[name], "ns": f"{DB}.c"}
    listed = {"aggregate": 1, "pipeline": [{"$currentOp": {}}, {"$match": match}], "cursor": {}}
    deadline = time.monotonic() + 20
    while not slow.run(listed, db="admin")["cursor"]["firstBatch"]:
        assert time.monotonic() < deadline, f"{name} was never seen running"
        time.sleep(0.01)
    time.sleep(SENT_AT)


def _slow_and(test: dict, **fields: Any) -> dict:
    return {**fields, "$expr": {"$and": [SLOW_EXPR, test]}}


def _update(q: dict, u: dict = HIT, **options: Any) -> dict:
    return {"update": "c", "updates": [{"q": q, "u": u, **options}]}


def _delete(q: dict, limit: int) -> dict:
    return {"delete": "c", "deletes": [{"q": q, "limit": limit}]}


def _modify(q: dict, **options: Any) -> dict:
    return {"findAndModify": "c", "query": q, **options}


def _insert(i: int, n: Any) -> dict:
    return {"insert": "c", "documents": [{"_id": i, "n": n, "outer": 0, "inner": 0}]}


# No document has `n: 95` when the scan begins; every one has `n < 50`. The
# indexed forms read `n_1`.
MISSED = _slow_and({"$eq": [{"$add": ["$n", 0]}, 95]})
LOW = _slow_and({"$lt": ["$n", 50]})
MISSED_BY_INDEX = _slow_and({"$eq": [{"$add": ["$n", 0]}, 95]}, n={"$gte": 0})
LOW_BY_INDEX = _slow_and({"$lt": ["$n", 50]}, n={"$gte": 0})

# No upsert: `$expr`, which makes these slow, is refused in one (224, compared
# in `tests/mongod_live/test_upsert_refusals.py`); racing upserts are below.
WRITES = {
    "update": _update(MISSED),
    "delete": _delete(MISSED, 1),
    "modify": _modify(MISSED, update=HIT),
    "modify-remove": _modify(MISSED, remove=True),
    "update-sort": _update(LOW, sort={"n": 1}),
    "modify-sort": _modify(LOW, update=HIT, sort={"n": 1}, new=True),
    "modify-remove-sort": _modify(LOW, remove=True, sort={"n": 1}),
    "update-index": _update(MISSED_BY_INDEX),
    "delete-index": _delete(MISSED_BY_INDEX, 1),
    "modify-index": _modify(MISSED_BY_INDEX, update=HIT),
    "update-many-index": _update(LOW_BY_INDEX, multi=True),
    "delete-many-index": _delete(LOW_BY_INDEX, 0),
}
MEANWHILE = {
    "insert-match": _insert(99, 95),
    "insert-behind": _insert(51, -0.0),
    "make-match": _update({"_id": 2}, {"$set": {"n": 95}}),
    "unmatch-first": _update({"_id": 0}, {"$set": {"n": 100}}),
    "delete-first": _delete({"_id": 0}, 1),
    "change-first": _update({"_id": 0}, {"$inc": {"z": 1}}),
    "collMod": {"collMod": "c", "validator": {}},
    "drop": {"drop": "c"},
    "rename": {"renameCollection": f"{DB}.c", "to": f"{DB}.d"},
    "drop-index": {"dropIndexes": "c", "index": "n_1"},
}


def _documents(client: Any) -> list:
    return [
        {k: d.get(k) for k in ("_id", "n", "hit", "z")}
        for coll in ("c", "d")
        for d in client[DB][coll].find().sort("_id", 1)
    ]


def _shown(reply: dict) -> str:
    keep = ("ok", "n", "nModified", "writeErrors", "lastErrorObject", "value", "code", "errmsg")
    text = repr({k: v for k, v in reply.items() if k in keep})
    # The sizing of the slow expression, a collection's UUID and a minted
    # `_id` are each server's own.
    text = re.sub(r"'(outer|inner)': [0-9]+", "SIZE", text)
    text = re.sub(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "UUID", text)
    return re.sub(r"ObjectId\('[0-9a-f]{24}'\)", "OID", text)


def _during(client: Any, write: str, meanwhile: str) -> dict:
    """The slow `write`, with `meanwhile` sent while it tests its first
    document of three."""
    slow = Slow(client)
    client[DB].drop_collection("d")
    _seed(slow, FIRST_DOC)
    for i in range(3):
        client[DB].c.update_one({"_id": i}, {"$set": {"n": i * 10 + 5}})
    if write.endswith("-index"):
        client[DB].c.create_index("n")
    out: dict = {}
    thread = threading.Thread(target=lambda: out.update(reply=slow.run(WRITES[write])))
    thread.start()
    _wait_until_running(slow, WRITES[write])
    command = MEANWHILE[meanwhile]
    other = slow.run(command, db="admin" if meanwhile == "rename" else DB)
    thread.join()
    documents = [
        {**d, "_id": d["_id"] if isinstance(d["_id"], (int, float)) else "minted"}
        for d in _documents(client)
    ]
    return {
        "other": (other["ok"], other.get("n")),
        "reply": _shown(out["reply"]),
        "left": documents,
    }


def _both(run: Any, *servers: Any) -> list:
    """`run` on each server at once."""
    out: list = [None] * len(servers)

    def one(i: int) -> None:
        out[i] = run(servers[i])

    threads = [threading.Thread(target=one, args=(i,)) for i in range(len(servers))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    return out


@pytest.mark.parametrize("write", sorted(WRITES))
def test_what_changes_during_a_writes_scan(rust_mongo: Any, mongod_rs: Any, write: str) -> None:
    differ = {}
    for meanwhile in MEANWHILE:
        if meanwhile == "drop-index" and not write.endswith("-index"):
            continue
        ours, theirs = _both(lambda c, m=meanwhile: _during(c, write, m), rust_mongo, mongod_rs)
        assert ours is not None and theirs is not None, (write, meanwhile)
        if ours != theirs:
            differ[meanwhile] = {"ours": ours, "mongod": theirs}
    assert not differ, differ


TXN_WRITES = {
    "update": _update(MISSED),
    "update-many": _update(LOW, multi=True),
    "delete": _delete(MISSED, 1),
    "delete-many": _delete(_slow_and({"$lt": ["$_id", 1]}), 0),
    "modify": _modify(MISSED, update=HIT),
}


def _beside_a_transaction(client: Any, write: str, meanwhile: str) -> dict:
    slow = Slow(client)
    _seed(slow, 2 * FIRST_DOC)

    def txn() -> dict:
        lsid = {"id": Binary(uuid.uuid4().bytes, 4)}
        return {"lsid": lsid, "txnNumber": Int64(1), "autocommit": False}

    first, second, out = txn(), txn(), {}

    def run() -> None:
        out["reply"] = slow.run({**TXN_WRITES[write], **first, "startTransaction": True})
        out["at"] = time.monotonic()

    thread = threading.Thread(target=run)
    thread.start()
    _wait_until_running(slow, TXN_WRITES[write])
    commits = []
    if meanwhile == "insert":
        other = slow.run(_insert(99, 95))
    elif meanwhile == "insert-in-transaction":
        other = slow.run({**_insert(99, 95), **second, "startTransaction": True})
        commits.append(second)
    else:
        # A document the transaction's write does not touch, or tests last.
        q = {"_id": 2}
        other = slow.run({**_update(q, {"$inc": {"z": 1}}), **second, "startTransaction": True})
        commits.append(second)
    at = time.monotonic()
    thread.join()
    ends = [slow.run({"commitTransaction": 1, **t}, db="admin")["ok"] for t in [*commits, first]]
    return {
        "other_first": at < out["at"],
        "other": (other["ok"], other.get("n")),
        "reply": (out["reply"]["ok"], out["reply"].get("n"), out["reply"].get("code")),
        "ends": ends,
        "left": _documents(client),
    }


@pytest.mark.parametrize("write", sorted(set(TXN_WRITES) - {"update-many"}))
def test_a_transactions_write_keeps_no_other_writer_waiting(
    rust_mongo: Any, mongod_rs: Any, write: str
) -> None:
    for meanwhile in ("insert", "insert-in-transaction", "update-in-transaction"):
        ours, theirs = _both(
            lambda c, m=meanwhile: _beside_a_transaction(c, write, m), rust_mongo, mongod_rs
        )
        assert theirs["other_first"] is True and theirs["other"] == (1.0, 1), theirs
        assert ours == theirs, (write, meanwhile)


def test_racing_writers_lose_no_increment(rust_mongo: Any) -> None:
    """Eight clients increment four counters by `updateOne`, `updateMany` and
    `findAndModify`, half of them in transactions."""
    coll = rust_mongo[DB].counters
    coll.drop()
    coll.insert_many([{"_id": i, "h": 0} for i in range(4)])
    done = [0] * 8

    def work(t: int) -> None:
        with rust_mongo.start_session() as session:
            for k in range(30):
                write = (coll.update_one, coll.update_many, coll.find_one_and_update)[k % 3]
                args = ({"_id": k % 4}, {"$inc": {"h": 1}})
                if t % 2:
                    session.with_transaction(lambda s, w=write, a=args: w(*a, session=s) and None)
                else:
                    write(*args)
                done[t] += 1

    threads = [threading.Thread(target=work, args=(t,)) for t in range(8)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert done == [30] * 8
    assert sum(d["h"] for d in coll.find()) == 240


@pytest.mark.parametrize("command", ["update", "findAndModify"])
def test_racing_upserts_insert_each_key_once(rust_mongo: Any, command: str) -> None:
    coll = rust_mongo[DB].racing
    coll.drop()
    coll.create_index("n", unique=True)
    errors: list = []

    def work() -> None:
        for k in range(40):
            try:
                if command == "update":
                    coll.update_one({"n": k}, {"$inc": {"h": 1}}, upsert=True)
                else:
                    coll.find_one_and_update({"n": k}, {"$inc": {"h": 1}}, upsert=True)
            except Exception as e:  # noqa: BLE001 - any refusal fails the test
                errors.append(repr(e))

    threads = [threading.Thread(target=work) for _ in range(12)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert errors == []
    assert sorted((d["n"], d["h"]) for d in coll.find()) == [(k, 12) for k in range(40)]
