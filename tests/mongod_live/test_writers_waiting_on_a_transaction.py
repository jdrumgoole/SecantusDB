"""Writers that wait for a transaction's document, against a live mongod 8.2.

A write that meets a transaction's uncommitted write waits for the
transaction to end. mongod yields for that wait: the write lets its locks
and its execution ticket go, sleeps, and tries again. This server kept the
ticket. Once as many writers waited as the write pool has tickets, the
transaction could take none for its next statement or its commit, and all of
them stood still until the transaction's lifetime ran out, 60 to 90 seconds
later; its client then got "transaction already closed" (found by RM-843's
racing-writers test on a 4-core CI runner; in every release up to
0.5.3-beta.201).

Each test runs the same thing on both servers, started with a write pool of
five fixed tickets, and compares the answers. Measured on 8.2.11, 2026-12-29.
"""

from __future__ import annotations

import json
import threading
import time
import uuid
from collections.abc import Callable, Iterator
from typing import Any

import pytest
from bson import Binary, Int64

from .conftest import same
from .test_execution_admission import _WRITE, _mongod_set, _rust_server
from .test_interrupts import SLOW, Slow

DB = "waiting_writers"
_TICKETS = 5
_LIFETIME = "transactionLifetimeLimitSeconds"

#: A wait that ended because something let it through, not because the
#: transaction expired: far over what this server takes (0.07 s at most), far
#: under the 60 s lifetime.
_SOON = 20.0

#: The same for mongod where a transaction's statement queues for a ticket
#: among writers that keep trying again. That wait has a long tail: half are
#: over in 0.15 s, the longest of 118 took 4 s on an idle Mac, and one went
#: past 20 s on a CI runner. A test that allows it raises the lifetime to
#: `_LONG_LIFETIME`, so that expiry cannot be what ended the wait.
_MONGOD_SOON = 300.0
_LONG_LIFETIME = 3600


@pytest.fixture(scope="module")
def few_tickets() -> Iterator[dict[str, Any]]:
    arg = ("--setParameter", f"{_WRITE}={_TICKETS}")
    with _rust_server(*arg) as rust, _mongod_set(*arg) as mongod:
        yield {"rust": rust, "mongod": mongod}


def _error(reply: dict) -> dict:
    return {k: reply.get(k) for k in ("ok", "code", "codeName", "errmsg", "errorLabels")}


def _start(target: Callable[[], None]) -> threading.Thread:
    thread = threading.Thread(target=target, daemon=True)
    thread.start()
    return thread


def _transaction() -> dict:
    return {
        "lsid": {"id": Binary(uuid.uuid4().bytes, 4)},
        "txnNumber": Int64(1),
        "autocommit": False,
    }


def _until(what: Callable[[], bool], message: str, limit: float = _SOON) -> None:
    deadline = time.monotonic() + limit
    while not what():
        assert time.monotonic() < deadline, message
        time.sleep(0.02)


def _seed(client: Any) -> Any:
    coll = client[DB].c
    coll.drop()
    coll.insert_many([{"_id": i, "u": i, "h": 0} for i in range(4)])
    return coll


_COUNTERS = ("keysInserted", "keysDeleted", "writeConflicts", "numYields")

WRITES: dict[str, Callable[..., Any]] = {
    "update-by-id": lambda c, **o: c.update_one({"_id": 0}, {"$inc": {"h": 1}}, **o),
    "update": lambda c, **o: c.update_one({"u": 0}, {"$inc": {"h": 1}}, **o),
    "update-many": lambda c, **o: c.update_many({"u": 0}, {"$inc": {"h": 1}}, **o),
    "modify": lambda c, **o: c.find_one_and_update({"u": 0}, {"$inc": {"h": 1}}, **o),
    "delete": lambda c, **o: c.delete_one({"u": 0}, **o),
    "delete-many": lambda c, **o: c.delete_many({"u": 0}, **o),
    "insert": lambda c, **o: c.insert_one({"_id": 50}, **o),
}


@pytest.mark.parametrize("write", sorted(WRITES))
def test_waiting_writers_leave_the_transaction_a_ticket(few_tickets: dict, write: str) -> None:
    """Twice as many writers as tickets wait on one transaction, which then
    runs another statement and commits, or aborts."""
    got = {}
    for name, client in few_tickets.items():
        out = []
        limit = _SOON if name == "rust" else _MONGOD_SOON
        client.admin.command("setParameter", 1, **{_LIFETIME: _LONG_LIFETIME})
        for end in ("commit", "abort"):
            coll = _seed(client)
            failed: list[str] = []

            def wait_for_it(coll: Any = coll, failed: list = failed) -> None:
                try:
                    WRITES[write](coll)
                except Exception as e:  # noqa: BLE001 - compared below
                    failed.append(type(e).__name__)

            with client.start_session() as session:
                session.start_transaction()
                coll.update_one({"_id": 0}, {"$inc": {"h": 100}}, session=session)
                coll.insert_one({"_id": 50}, session=session)
                writers = [_start(wait_for_it) for _ in range(2 * _TICKETS)]
                _until(
                    lambda c=client: _waiting(c) >= _TICKETS + 1,
                    "the writers never met the transaction",
                    limit,
                )
                began = time.monotonic()
                coll.update_one({"_id": 1}, {"$inc": {"h": 1}}, session=session)
                getattr(session, f"{end}_transaction")()
                soon = time.monotonic() - began < limit
                for t in writers:
                    t.join(limit)
            out.append(
                {
                    "soon": soon and not any(t.is_alive() for t in writers),
                    "failed": sorted(failed),
                    "left": sorted(coll.find(), key=lambda d: d["_id"]),
                }
            )
        client.admin.command("setParameter", 1, **{_LIFETIME: 60})
        got[name] = out
    same(got["rust"], got["mongod"])
    assert all(o["soon"] for o in got["mongod"])


def _write_pool(client: Any) -> dict:
    return client.admin.command("serverStatus")["queues"]["execution"]["write"]


def _waiting(client: Any) -> int:
    """How many operations have met a write conflict and still run."""
    rows = client.admin.aggregate([{"$currentOp": {}}, {"$match": {"writeConflicts": {"$gt": 0}}}])
    return len(list(rows))


def _conflicts(client: Any) -> int:
    """The conflicts of every operation that has ended."""
    return client.admin.command("serverStatus")["metrics"]["operation"]["writeConflicts"]


@pytest.mark.parametrize("how", ["killOp", "maxTimeMS"])
@pytest.mark.parametrize("command", ["update", "delete", "findAndModify", "insert"])
def test_a_waiting_write_can_be_interrupted(few_tickets: dict, command: str, how: str) -> None:
    """`killOp` and `maxTimeMS` end the wait, with the bare message: no plan
    was running."""
    body = {
        "update": {"updates": [{"q": {"_id": 0}, "u": {"$inc": {"h": 1}}}]},
        "delete": {"deletes": [{"q": {"_id": 0}, "limit": 1}]},
        "findAndModify": {"query": {"_id": 0}, "update": {"$inc": {"h": 1}}},
        "insert": {"documents": [{"_id": 50}]},
    }[command]
    got = {}
    for name, client in few_tickets.items():
        coll = _seed(client)
        run = Slow.__new__(Slow)
        run.address = client.address
        with client.start_session() as session:
            session.start_transaction()
            coll.update_one({"_id": 0}, {"$inc": {"h": 1}}, session=session)
            coll.insert_one({"_id": 50}, session=session)
            request = {command: "c", **body, "comment": f"{command}-{how}"}
            if how == "maxTimeMS":
                request["maxTimeMS"] = 300
            reply: dict = {}

            def send(run: Any = run, reply: dict = reply, request: dict = request) -> None:
                reply.update(run.run(request, db=DB))

            began = time.monotonic()
            writer = _start(send)
            if how == "killOp":
                _until(lambda c=client: _waiting(c) == 1, "the write never waited")
                run.kill("killOp", None, {"command.comment": request["comment"]})
            writer.join(_SOON)
            soon = not writer.is_alive() and time.monotonic() - began < _SOON
            session.abort_transaction()
            writer.join(_SOON)
        got[name] = {"soon": soon, **_error(reply)}
        # Now and then mongod's interrupt lands in the plan between two
        # waits, and is worded as the plan's (2 of 252 measured).
        got[name]["errmsg"] = reply["errmsg"].split(" :: caused by :: ")[-1]
    same(got["rust"], got["mongod"])
    assert got["mongod"]["soon"] and got["mongod"]["code"] in (50, 11601)


@pytest.fixture
def short_lived(few_tickets: dict) -> Iterator[dict[str, Any]]:
    yield few_tickets
    for client in few_tickets.values():
        client.admin.command("setParameter", 1, **{_LIFETIME: 60})


def test_a_statement_is_interrupted_when_its_transaction_expires(short_lived: dict) -> None:
    """290, and no `TransientTransactionError`: while the statement runs,
    and while it waits for a ticket. The transaction is then gone."""
    got = {}
    for name, client in short_lived.items():
        slow = Slow(client)
        out = {}
        # Running.
        slow.seed(20)
        client.admin.command("setParameter", 1, **{_LIFETIME: 1})
        txn = _transaction()
        reply = slow.run({"find": "c", "filter": SLOW, **txn, "startTransaction": True})
        out["running"] = _error(reply)
        out["commit after running"] = slow.run({"commitTransaction": 1, **txn}, db="admin")["code"]
        # Waiting for a ticket: five longer-lived transactions hold them all,
        # each in a statement that does not yield.
        client.admin.command("setParameter", 1, **{_LIFETIME: 60})
        slow.run({"insert": "d", "documents": [{"_id": 0, "n": 0}]})
        holders = [_transaction() for _ in range(_TICKETS)]
        held: list[dict] = []

        def hold(txn: dict, slow: Slow = slow, held: list = held) -> None:
            held.append(slow.run({"find": "c", "filter": SLOW, **txn, "startTransaction": True}))

        client.admin.command("setParameter", 1, **{_LIFETIME: 2})
        waiting = _transaction()
        update = {"update": "d", "updates": [{"q": {"_id": 0}, "u": {"$inc": {"n": 1}}}]}
        first = slow.run({**update, **waiting, "startTransaction": True})
        assert first["ok"] == 1.0, first
        client.admin.command("setParameter", 1, **{_LIFETIME: 60})
        threads = [_start(lambda t=t: hold(t)) for t in holders]
        _until(
            lambda c=client: _write_pool(c)["out"] >= _TICKETS,
            "the holders never took every ticket",
        )
        out["waiting"] = _error(slow.run({**update, **waiting}))
        assert len(held) == 0, "the holders let go before the transaction expired"
        out["commit after waiting"] = slow.run({"commitTransaction": 1, **waiting}, db="admin")[
            "code"
        ]
        slow.run({"killAllSessions": []}, db="admin")
        for t in threads:
            t.join(_SOON)
        got[name] = out
    same(got["rust"], got["mongod"])
    assert got["mongod"]["running"]["code"] == got["mongod"]["waiting"]["code"] == 290


def test_a_busy_transaction_expires(short_lived: dict) -> None:
    """The lifetime runs from the transaction's start, however often it is
    used, and is the one set when it began. How long after it the expired
    transaction is found is the reaper's period, half the lifetime set now."""
    got = {}
    for name, client in short_lived.items():
        _seed(client)
        slow = Slow.__new__(Slow)
        slow.address = client.address
        client.admin.command("setParameter", 1, **{_LIFETIME: 2})
        txn = _transaction()
        idle = _transaction()
        find = {"find": "c", "filter": {"_id": 1}, **txn}
        assert slow.run({**find, "startTransaction": True}, db=DB)["ok"] == 1.0
        first = {"find": "c", **idle, "startTransaction": True}
        assert slow.run(first, db=DB)["ok"] == 1.0
        client.admin.command("setParameter", 1, **{_LIFETIME: 6})
        began = time.monotonic()
        while (reply := slow.run(find, db=DB))["ok"] == 1.0 and time.monotonic() - began < _SOON:
            time.sleep(0.2)
        got[name] = {"code": reply.get("code"), "labels": reply.get("errorLabels")}
        # And one nothing touches: the reaper, asleep for half of the 60 s
        # that were set when it last ran, wakes for the shorter period.
        _until(
            lambda c=client: c.admin.command("serverStatus")["transactions"]["currentOpen"] == 0,
            "the idle transaction was never reaped",
        )
    same(got["rust"], got["mongod"])
    assert got["mongod"]["code"] == 251


def _lines(client: Any, comment: str) -> list[dict]:
    log = client.admin.command("getLog", "global")["log"]
    entries = (json.loads(raw) for raw in log if comment in raw)
    lines = [e["attr"] for e in entries if e.get("msg") == "Slow query"]
    # Not the read of the session's history that a session's first command
    # makes (a `find` of `config.transactions`).
    return [
        a for a in lines if a["command"].get("comment") == comment and "find" not in a["command"]
    ]


@pytest.mark.parametrize("write", sorted(WRITES))
def test_the_line_counts_the_conflicts(few_tickets: dict, write: str) -> None:
    """`writeConflicts` and `numYields` on the line, in the profile and in
    `serverStatus`: each wait is a yield, and the classic engine counts its
    conflict twice. Inside a transaction there is one conflict and no
    wait, and the failed statement still has a line of its own."""
    got = {}
    for name, client in few_tickets.items():
        out: dict[str, Any] = {}
        coll = _seed(client)
        db = client[DB]
        db.command("profile", 0)
        db.system.profile.drop()
        db.command("profile", 2, slowms=0)
        try:
            for where in ("outside", "inside"):
                _seed(client)
                comment = f"{write}-{where}-{uuid.uuid4().hex}"
                with client.start_session() as holder, client.start_session() as other:
                    holder.start_transaction()
                    coll.update_one({"_id": 0}, {"$inc": {"h": 1}}, session=holder)
                    coll.insert_one({"_id": 50}, session=holder)
                    before = _conflicts(client)
                    if where == "outside":
                        writer = _start(
                            lambda c=coll, m=comment: WRITES[write](c, comment=m) and None
                        )
                        _until(lambda c=client: _waiting(c) == 1, "no conflict")
                        time.sleep(0.2)
                        holder.abort_transaction()
                        writer.join(_SOON)
                        assert not writer.is_alive()
                    else:
                        other.start_transaction()
                        with pytest.raises(Exception, match="(?i)write ?conflict"):
                            WRITES[write](coll, session=other, comment=comment)
                        holder.abort_transaction()
                    total = _conflicts(client) - before
                lines = _lines(client, comment)
                entry = db.system.profile.find_one(
                    {"command.comment": comment, "command.find": {"$exists": False}}
                )
                assert entry is not None
                out[where] = [
                    {
                        "type": a["type"],
                        "status": a["writeConflicts"] == total,
                        "profile": a["writeConflicts"] == entry["writeConflicts"],
                        "per yield": a["writeConflicts"] / a["numYields"]
                        if a["numYields"]
                        else None,
                        "inside": a["writeConflicts"] if where == "inside" else None,
                        "failed": (a.get("ok"), a.get("errCode"), a.get("errName")),
                        "order": [k for k in a if k in _COUNTERS],
                        "profile order": [k for k in entry if k in _COUNTERS],
                    }
                    for a in lines
                ]
        finally:
            db.command("profile", 0, slowms=100)
        got[name] = out
    same(got["rust"], got["mongod"])


def test_ending_a_transaction_takes_exempt_tickets(few_tickets: dict) -> None:
    """The commit and the abort are admitted at exempt priority: they take
    nothing from the write pool."""
    got = {}
    for name, client in few_tickets.items():
        coll = _seed(client)
        out = {}
        for end in ("commit", "abort"):
            with client.start_session() as session:
                session.start_transaction()
                coll.update_one({"_id": 0}, {"$inc": {"h": 1}}, session=session)

                def write(c: Any = client) -> tuple[int, int]:
                    pool = _write_pool(c)
                    return tuple(pool[p]["startedProcessing"] for p in ("normalPriority", "exempt"))

                normal, exempt = write()
                getattr(session, f"{end}_transaction")()
                normal_after, exempt_after = write()
            out[end] = (normal_after - normal, exempt_after > exempt)
        got[name] = out
    same(got["rust"], got["mongod"])
    assert got["mongod"]["commit"] == (0, True)
