"""RM-216: the fields of the operation rows `currentOp` lists.

mongod 8.2.11, measured 2026-11-28 (macOS arm64; the field names are no
platform's): the row of a running `find` that carries a session has
`currentOpTime`, `lsid`, `planSummary`, `queryFramework`, `numYields`,
`locks` and `waitingForLock`, and an idle cursor's `cursor` block has
`createdDate`, `lastAccessDate`, `nDocsReturned`, `nBatchesReturned` and
`originatingCommand`, and the row itself `lsid` and `planSummary`. This
server (0.5.3-beta.199) lists none of them. Only the names are compared,
never a value.

Since 2026-12-06 both rows carry them, and since 2026-12-07 a session whose
transaction is open but idle is listed as an `idleSession` row. Since
2026-12-07 too that row has its connection's fields and the whole of its
`transaction` block, and since 2026-12-09 a running command's row has
`numInterruptChecks` and `queryShapeHash`. Still open: a running getMore's
`cursor` block lacks the cursor's own fields.
"""

from __future__ import annotations

import threading
import time
import uuid
from typing import Any

import bson
import pytest

from tests.mongod_live.test_interrupts import SLOW, Slow

RUNNING = {
    "currentOpTime",
    "lsid",
    "planSummary",
    "queryFramework",
    "numYields",
    "locks",
    "waitingForLock",
}
IDLE_ROW = {"lsid", "planSummary"}
IDLE_CURSOR = {"createdDate", "lastAccessDate", "nDocsReturned", "nBatchesReturned"} | {
    "originatingCommand"
}


def _running_row(client: Any) -> set:
    slow = Slow(client)
    slow.seed(1)
    lsid = {"id": bson.Binary(uuid.uuid4().bytes, 4)}
    thread = threading.Thread(target=lambda: slow.run({"find": "c", "filter": SLOW, "lsid": lsid}))
    thread.start()
    try:
        time.sleep(0.5)
        rows = slow.run(
            {
                "aggregate": 1,
                "pipeline": [{"$currentOp": {}}, {"$match": {"ns": "live_interrupts.c"}}],
                "cursor": {},
            },
            db="admin",
        )["cursor"]["firstBatch"]
    finally:
        thread.join()
    assert len(rows) == 1, rows
    return set(rows[0])


def _idle_row(client: Any) -> tuple[set, set]:
    db = client["rm216"]
    db.drop_collection("c")
    db.c.insert_many([{"_id": i} for i in range(5)])
    cursor = db.c.find().batch_size(2)
    next(cursor)
    try:
        rows = list(
            client.admin.aggregate(
                [
                    {"$currentOp": {"idleCursors": True}},
                    {"$match": {"type": "idleCursor", "ns": "rm216.c"}},
                ]
            )
        )
    finally:
        cursor.close()
    assert len(rows) == 1, rows
    return set(rows[0]), set(rows[0]["cursor"])


@pytest.mark.backlog_fixed("RM-216")
def test_a_running_operations_row_has_mongods_fields(rust_mongo: Any, mongod: Any) -> None:
    assert _running_row(mongod) >= RUNNING
    assert _running_row(rust_mongo) >= RUNNING


@pytest.mark.backlog_fixed("RM-216")
def test_an_idle_cursors_row_has_mongods_fields(rust_mongo: Any, mongod: Any) -> None:
    row, cursor = _idle_row(mongod)
    assert row >= IDLE_ROW and cursor >= IDLE_CURSOR, (row, cursor)
    row, cursor = _idle_row(rust_mongo)
    assert row >= IDLE_ROW and cursor >= IDLE_CURSOR, (row, cursor)


def _idle_sessions(client: Any, spec: dict | None = None) -> list:
    db = client["rm216s"]
    db.drop_collection("c")
    db.create_collection("c")
    with client.start_session() as session:
        session.start_transaction()
        db.c.insert_one({"a": 1}, session=session)
        try:
            return list(
                client.admin.aggregate(
                    [{"$currentOp": spec or {}}, {"$match": {"type": "idleSession"}}]
                )
            )
        finally:
            session.abort_transaction()


@pytest.mark.backlog_fixed("RM-216")
def test_an_idle_transactions_session_is_listed(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 lists a session whose open transaction is idle as an
    `idleSession` row (`idleSessions` defaults to true), and none with
    `idleSessions: false`; this server listed none at all."""
    assert len(_idle_sessions(mongod_rs)) == 1
    assert len(_idle_sessions(rust_mongo)) == 1
    assert _idle_sessions(mongod_rs, {"idleSessions": False}) == []
    assert _idle_sessions(rust_mongo, {"idleSessions": False}) == []


IDLE_SESSION_BUILT = {"type", "host", "desc", "lsid", "transaction", "waitingForLock", "active"} | {
    "locks",
    "lockStats",
}


@pytest.mark.backlog_fixed("RM-216")
def test_an_idle_sessions_row_has_mongods_fields(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11's `idleSession` row also names the session's last
    connection (`client`, `connectionId`, `appName`, `clientMetadata`), and its
    `transaction` block has `readTimestamp`, `timeActiveMicros`,
    `timeInactiveMicros` and the `readConcern` of its `parameters`; this
    server's row had none of them until 2026-12-07. Only the names are
    compared."""
    (theirs,) = _idle_sessions(mongod_rs)
    (ours,) = _idle_sessions(rust_mongo)
    assert set(theirs) >= IDLE_SESSION_BUILT
    assert set(ours) == set(theirs), sorted(set(theirs) ^ set(ours))
    assert set(ours["transaction"]) == set(theirs["transaction"])
    assert set(ours["transaction"]["parameters"]) == set(theirs["transaction"]["parameters"])


@pytest.mark.backlog_fixed("RM-216")
def test_a_running_commands_row_counts_its_interrupt_checks(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's row of a running `find` has `numInterruptChecks` and
    `queryShapeHash`; this server's had neither until 2026-12-09. Only the
    names are compared."""
    wanted = {"numInterruptChecks", "queryShapeHash"}
    assert _running_row(mongod) >= wanted
    assert _running_row(rust_mongo) >= wanted


def _get_more_cursor(client: Any) -> tuple[list, list]:
    slow = Slow(client)
    slow.seed(2, per_doc=1.0)
    first = slow.run({"find": "c", "filter": SLOW, "batchSize": 1})["cursor"]
    rows: list = []

    def watch() -> None:
        time.sleep(0.4)
        rows.extend(
            slow.run(
                {
                    "aggregate": 1,
                    "pipeline": [{"$currentOp": {}}, {"$match": {"op": "getmore"}}],
                    "cursor": {},
                },
                db="admin",
            )["cursor"]["firstBatch"]
        )

    thread = threading.Thread(target=watch)
    thread.start()
    try:
        slow.run({"getMore": first["id"], "collection": "c"})
    finally:
        thread.join()
    assert len(rows) == 1, rows
    return list(rows[0]["cursor"]), list(rows[0])


@pytest.mark.backlog_fixed("RM-216")
def test_a_running_get_mores_cursor_block_has_mongods_fields(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11's row of a running `getMore` has a `cursor` block with
    the cursor's dates, counts and `originatingCommand`, then the operation
    using it, listed after the plan and with no `queryShapeHash`. Only the
    names, and their order, are compared."""
    assert _get_more_cursor(rust_mongo) == _get_more_cursor(mongod)


def _whose_rows(tmp_path: Any) -> dict:
    """`bob@p5b` waits on a tailable cursor's `getMore`; what `root@admin`
    and `bob` see of it."""
    import pymongo

    from tests.backlog.test_rm_057_084 import _login, auth_rust

    name = "c" + uuid.uuid4().hex[:8]
    with auth_rust(tmp_path) as (host, port):
        root = _login(host, port, "root", "admin")
        bob = _login(host, port, "bob", "p5b")
        bob.p5b.create_collection(name, capped=True, size=10000)
        bob.p5b[name].insert_one({"a": 1})
        cursor = bob.p5b[name].find({}, cursor_type=pymongo.CursorType.TAILABLE_AWAIT)
        cursor.max_await_time_ms(3000)

        def wait() -> None:
            list(cursor)
            list(cursor)

        thread = threading.Thread(target=wait)
        thread.start()
        time.sleep(0.8)
        try:

            def stage(client: Any, **spec: Any) -> list:
                rows = client.admin.aggregate([{"$currentOp": spec}])
                return [r for r in rows if r.get("ns") == f"p5b.{name}"]

            def command(client: Any, **spec: Any) -> list:
                rows = client.admin.command({"currentOp": 1, **spec})["inprog"]
                return [r for r in rows if r.get("ns") == f"p5b.{name}"]

            everyones = stage(root, allUsers=True)
            keys = list(everyones[0]) if everyones else []
            return {
                "root, the default": len(stage(root)),
                "root, allUsers": len(everyones),
                "bob, the default": len(stage(bob)),
                "root's command": [r.get("effectiveUsers") for r in command(root)],
                "root, $ownOps": len(command(root, **{"$ownOps": True})),
                "bob, $ownOps": len(command(bob, **{"$ownOps": True})),
                "the row's users": [r.get("effectiveUsers") for r in everyones],
                "after currentOpTime": keys[keys.index("currentOpTime") + 1 :][:1] if keys else [],
            }
        finally:
            thread.join()


@pytest.mark.backlog_fixed("RM-216")
def test_current_op_lists_the_operations_of_the_callers_users(tmp_path: Any) -> None:
    """mongod 8.2.11 (auth enabled, measured 2026-12-15): a row has
    `effectiveUsers`, the users its client authenticated, right after
    `currentOpTime`; `$currentOp` lists only the caller's operations unless
    `allUsers` is true, and `currentOp` with `$ownOps` likewise. Without
    authentication no row has the field and every operation is listed."""
    bob = [{"user": "bob", "db": "p5b"}]
    assert _whose_rows(tmp_path) == {
        "root, the default": 0,
        "root, allUsers": 1,
        "bob, the default": 1,
        "root's command": [bob],
        "root, $ownOps": 0,
        "bob, $ownOps": 1,
        "the row's users": [bob],
        "after currentOpTime": ["effectiveUsers"],
    }
