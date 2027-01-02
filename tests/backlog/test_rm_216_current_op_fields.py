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
`numInterruptChecks` and `queryShapeHash`. A running getMore's `cursor`
block has the cursor's own fields, to the end of the operation.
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
        # Asked until the `find` shows or has ended, however long it takes to
        # start or to run.
        rows: list = []
        while not rows and thread.is_alive():
            time.sleep(0.05)
            rows = [
                row
                for row in slow.run(
                    {
                        "aggregate": 1,
                        "pipeline": [{"$currentOp": {}}, {"$match": {"ns": "live_interrupts.c"}}],
                        "cursor": {},
                    },
                    db="admin",
                )["cursor"]["firstBatch"]
                if "planSummary" in row
            ]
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
    over = threading.Event()

    def watch() -> None:
        # Looked for as long as the operation runs, and the last row seen
        # kept: one look 0.4 s in found none on a slow runner (CI,
        # 2026-12-25), and an early one can be of an operation whose plan is
        # not made yet. The last look can be of a `getMore` that has closed
        # its cursor: the row keeps the whole of it (this server's kept only
        # the id, 1 run in 30 on CI, 2026-12-29).
        while not over.is_set():
            seen = slow.run(
                {
                    "aggregate": 1,
                    "pipeline": [{"$currentOp": {}}, {"$match": {"op": "getmore"}}],
                    "cursor": {},
                },
                db="admin",
            )["cursor"]["firstBatch"]
            if seen:
                rows[:] = seen
            time.sleep(0.05)

    thread = threading.Thread(target=watch)
    thread.start()
    try:
        slow.run({"getMore": first["id"], "collection": "c"})
    finally:
        over.set()
        thread.join()
    assert len(rows) == 1, rows
    # An operation that held its read ticket past the delinquency interval has
    # a `delinquencyInfo` too, and one that did not has none: which of the two
    # servers' reads did is the machine's load (mongod's alone, CI,
    # 2026-12-30). `test_execution_admission.py` checks the field and its place.
    return list(rows[0]["cursor"]), [name for name in rows[0] if name != "delinquencyInfo"]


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


@pytest.mark.backlog_fixed("RM-216")
def test_idle_cursors_and_sessions_are_listed_to_their_own_users(tmp_path: Any) -> None:
    """mongod 8.2.11 (auth enabled, a one-member set, measured 2026-12-15):
    `bob@p5b` holds an idle cursor and a session idle in a transaction.
    `$currentOp` without `allUsers` lists them to `bob` alone, and `root`
    sees them with `allUsers: true`; `currentOp` lists the idle session to
    `root` (it sees every operation) and, with `$ownOps`, to `bob` alone.
    This server listed both rows to every caller."""
    from tests.backlog.test_rm_057_084 import _login, auth_rust

    name = "c" + uuid.uuid4().hex[:8]

    def stage(client: Any, **spec: Any) -> list:
        rows = client.admin.aggregate(
            [
                {"$currentOp": {"idleCursors": True, **spec}},
                {"$match": {"type": {"$in": ["idleCursor", "idleSession"]}}},
            ]
        )
        return sorted(r["type"] for r in rows if r["type"] == "idleSession" or name in r["ns"])

    def command(client: Any, **spec: Any) -> list:
        rows = client.admin.command({"currentOp": 1, **spec})["inprog"]
        return sorted(r["type"] for r in rows if r["type"] == "idleSession")

    with auth_rust(tmp_path) as (host, port):
        root = _login(host, port, "root", "admin")
        bob = _login(host, port, "bob", "p5b")
        alice = _login(host, port, "alice", "admin")
        bob.p5b[name].insert_many([{"_id": i} for i in range(5)])
        cursor = bob.p5b[name].find().batch_size(2)
        next(cursor)
        session = bob.start_session()
        session.start_transaction()
        bob.p5b[name].insert_one({"_id": 100}, session=session)
        try:
            both = ["idleCursor", "idleSession"]
            assert {
                "root, the default": stage(root),
                "root, allUsers": stage(root, allUsers=True),
                "bob, the default": stage(bob),
                "alice, the default": stage(alice),
                "root's command": command(root),
                "root, $ownOps": command(root, **{"$ownOps": True}),
                "bob, $ownOps": command(bob, **{"$ownOps": True}),
            } == {
                "root, the default": [],
                "root, allUsers": both,
                "bob, the default": both,
                "alice, the default": [],
                "root's command": ["idleSession"],
                "root, $ownOps": [],
                "bob, $ownOps": ["idleSession"],
            }
        finally:
            session.abort_transaction()
            cursor.close()


def _transaction_read_timestamp(client: Any, level: str) -> Any:
    from pymongo.read_concern import ReadConcern

    db = client["rm216t"]
    db.drop_collection("c")
    db.create_collection("c")
    with client.start_session() as session:
        session.start_transaction(read_concern=ReadConcern(level))
        db.c.insert_one({"a": 1}, session=session)
        try:
            (row,) = client.admin.aggregate(
                [{"$currentOp": {}}, {"$match": {"type": "idleSession"}}]
            )
        finally:
            session.abort_transaction()
    return row["transaction"]["readTimestamp"]


@pytest.mark.backlog_fixed("RM-216")
def test_a_majority_transactions_read_timestamp_is_zero(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 (measured 2026-12-15, source `_setReadSnapshot`): a
    transaction at `local` or `majority` reads the latest snapshot
    (`kNoTimestamp`), so its idle session lists `Timestamp(0, 0)`; only a
    `snapshot` one has a time. This server listed none for `majority`."""
    import bson

    zero = bson.Timestamp(0, 0)
    for level in ("local", "majority"):
        assert _transaction_read_timestamp(mongod_rs, level) == zero
        assert _transaction_read_timestamp(rust_mongo, level) == zero


def _row_while_slow_update(client: Any) -> dict:
    slow = Slow(client)
    slow.seed(4, per_doc=0.4)
    client.admin.command("setParameter", 1, internalQueryExecYieldIterations=1)
    update = {"update": "c", "updates": [{"q": SLOW, "u": {"$inc": {"n": 1}}, "multi": True}]}
    thread = threading.Thread(target=lambda: slow.run(update))
    thread.start()
    try:
        # The row of its second yield or later, not of a moment: the first can
        # come before any slow document, its ticket held for less than the
        # interval, and then no `delinquencyInfo` is listed (CI, 2026-12-25).
        # The second follows a document that took 0.4 s.
        rows: list = []
        while thread.is_alive() and not (rows and rows[0].get("numYields", 0) >= 2):
            time.sleep(0.05)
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
        client.admin.command("setParameter", 1, internalQueryExecYieldIterations=128)
    assert len(rows) == 1, rows
    return rows[0]


@pytest.mark.backlog_fixed("RM-216")
def test_a_running_writes_row_counts_its_yields_and_delinquency(tmp_path: Any) -> None:
    """mongod 8.2.11 (measured 2026-12-15): while an `update` yields at each
    document, each yield returns its execution ticket, held past
    `delinquentAcquisitionIntervalMillis` (50 ms here), so its row has
    `numYields` and a `delinquencyInfo` of three counts, listed right after
    `numYields`. This server's row said `numYields: 0` always and had no
    `delinquencyInfo`. Only the shape is compared."""
    import contextlib

    from tests.backlog.conftest import _replica_set, rust_mongo_server

    interval = "delinquentAcquisitionIntervalMillis=50"
    with (
        contextlib.contextmanager(_replica_set)(interval) as mongod_client,
        rust_mongo_server(tmp_path / "rs", "--setParameter", interval) as rust_client,
    ):
        rows = [_row_while_slow_update(c) for c in (mongod_client, rust_client)]
    for row in rows:
        assert row["numYields"] >= 2, row
        names = list(row)
        assert names.index("numYields") + 1 == names.index("delinquencyInfo"), row
        info = row["delinquencyInfo"]
        assert list(info) == [
            "totalDelinquentAcquisitions",
            "totalAcquisitionDelinquencyMillis",
            "maxAcquisitionDelinquencyMillis",
        ]
        assert info["totalDelinquentAcquisitions"] >= 1


def _row_while_slow_write(client: Any, write: dict) -> dict:
    slow = Slow(client)
    slow.seed(4, per_doc=0.4)
    thread = threading.Thread(target=lambda: slow.run(write))
    thread.start()
    try:
        time.sleep(0.9)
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
    return rows[0]


@pytest.mark.backlog_fixed("RM-216")
@pytest.mark.parametrize(
    "write",
    [
        {"update": "c", "updates": [{"q": SLOW, "u": {"$inc": {"n": 1}}, "multi": True}]},
        {"delete": "c", "deletes": [{"q": SLOW, "limit": 0}]},
    ],
    ids=["update", "delete"],
)
def test_a_running_writes_row_names_its_plan(tmp_path: Any, write: dict) -> None:
    """mongod 8.2.11 (measured 2026-12-28, macOS arm64): a running `update`
    or `delete` statement's row names its plan, `planSummary` right after
    its `command` (`COLLSCAN` for a scan, `IXSCAN { x: 1 }` for an index),
    and has no `numInterruptChecks` and no `queryShapeHash`. This server's
    row had no plan and listed the count."""
    import contextlib

    from tests.backlog.conftest import _replica_set, rust_mongo_server

    with (
        contextlib.contextmanager(_replica_set)() as mongod_client,
        rust_mongo_server(tmp_path / "rs") as rust_client,
    ):
        rows = [_row_while_slow_write(c, write) for c in (mongod_client, rust_client)]
    for row in rows:
        names = list(row)
        assert names.index("command") + 1 == names.index("planSummary"), names
        assert "numInterruptChecks" not in names, names
        assert "queryShapeHash" not in names, names
    assert [row["planSummary"] for row in rows] == ["COLLSCAN", "COLLSCAN"]
    assert rows[0]["command"] == rows[1]["command"]


def _yields_while_slow_find(client: Any) -> list:
    slow = Slow(client)
    slow.seed(5, per_doc=0.4)
    client.admin.command("setParameter", 1, internalQueryExecYieldIterations=1)
    thread = threading.Thread(target=lambda: slow.run({"find": "c", "filter": SLOW}))
    thread.start()
    seen = []
    try:
        while thread.is_alive():
            rows = slow.run(
                {
                    "aggregate": 1,
                    "pipeline": [{"$currentOp": {}}, {"$match": {"ns": "live_interrupts.c"}}],
                    "cursor": {},
                },
                db="admin",
            )["cursor"]["firstBatch"]
            seen += [r["numYields"] for r in rows]
            time.sleep(0.3)
    finally:
        thread.join()
        client.admin.command("setParameter", 1, internalQueryExecYieldIterations=128)
    return seen


@pytest.mark.backlog_fixed("RM-216")
def test_a_running_finds_row_counts_its_yields_as_it_goes(tmp_path: Any) -> None:
    """mongod 8.2.11 (measured 2026-12-15 and 2026-12-28): a `find` over five
    0.4 s documents, yielding at each work, lists `numYields` rising as it
    reads (1, 2, 3, 4, 5 over the samples). This server's row said
    `numYields: 0` until the command ended: its executor pinged the yield
    policy for a batch's works once the batch was read. Compared: the row
    climbs past one before the command ends, and never runs ahead."""
    import contextlib

    from tests.backlog.conftest import _replica_set, rust_mongo_server

    with (
        contextlib.contextmanager(_replica_set)() as mongod_client,
        rust_mongo_server(tmp_path / "rs") as rust_client,
    ):
        seen = {
            "mongod": _yields_while_slow_find(mongod_client),
            "rust": _yields_while_slow_find(rust_client),
        }
    for name, values in seen.items():
        assert values == sorted(values), (name, values)
        assert len(set(values)) >= 3, (name, values)
        assert max(values) <= 6, (name, values)
