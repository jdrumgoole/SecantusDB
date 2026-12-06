"""`batchUserMultiDeletes` (RM-914) and what was found working it
(2026-12-01), measured against mongod 8.2.11."""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest
from bson import Decimal128

from tests.backlog.opdebug import no_timed_yields_on


@pytest.fixture(autouse=True)
def _no_timed_yields(rust_mongo: Any, mongod_rs: Any) -> Iterator[None]:
    """Both servers with their executors' time-based yields off, so the
    stages' `saveState` / `restoreState` are the commands' own."""
    with no_timed_yields_on(rust_mongo, mongod_rs):
        yield


NAME = "batchUserMultiDeletes"


def _stages(node: dict | None) -> list:
    out = []
    while node:
        keys = ("stage", "works", "needTime", "saveState", "restoreState", "nWouldDelete")
        out.append(tuple(node.get(k) for k in keys))
        node = node.get("inputStage")
    return out


def _fresh(client: Any, name: str, pre_images: bool = False) -> Any:
    client.drop_database(name)
    db = client[name]
    db.create_collection("c", changeStreamPreAndPostImages={"enabled": pre_images})
    db.c.create_index("a")
    db.c.create_index("b")
    db.c.insert_many([{"_id": i, "a": i, "b": i % 3} for i in range(25)])
    return db


def _last(db: Any) -> dict:
    """The profile entry of the last write to `c`."""
    ops = {"$in": ["remove", "update", "command"]}
    return db["system.profile"].find_one({"op": ops, "ns": f"{db.name}.c"}, sort=[("$natural", -1)])


def _delete(client: Any, query: dict, pre_images: bool = False, txn: bool = False) -> list:
    """What a deleteMany's explain and profile entry say it ran, and what it
    logged and counted."""
    db = _fresh(client, "rm914", pre_images)
    command = {"delete": "c", "deletes": [{"q": query, "limit": 0}]}
    plan = db.command({"explain": command, "verbosity": "queryPlanner"})["queryPlanner"]
    tops = [p["stage"] for p in (plan["winningPlan"], *plan["rejectedPlans"])]
    before = client.admin.command("serverStatus")["batchedDeletes"]
    start = client.local["oplog.rs"].find_one(sort=[("$natural", -1)])["ts"]
    db.command("profile", 2)
    if txn:
        with client.start_session() as session, session.start_transaction():
            db.c.delete_many(query, session=session)
    else:
        db.c.delete_many(query)
    db.command("profile", 0)
    after = client.admin.command("serverStatus")["batchedDeletes"]
    ran = _stages(_last(db)["execStats"])
    entries = [
        e["o"]["_id"] if e["op"] == "d" else [o["o"]["_id"] for o in e["o"]["applyOps"]]
        for e in client.local["oplog.rs"].find({"ts": {"$gt": start}, "op": {"$ne": "n"}})
        if e["ns"] in ("rm914.c", "admin.$cmd")
    ]
    client.drop_database("rm914")
    return [tops, ran, entries, [after[k] - before[k] for k in ("batches", "docs")]]


QUERIES = [{}, {"a": {"$gte": 3}}, {"a": {"$gte": 3}, "b": 1}]


@pytest.mark.backlog_fixed("RM-914")
@pytest.mark.parametrize("query", QUERIES, ids=["scan", "index", "contested"])
def test_an_unbatched_delete_many_runs_mongods_delete_stage(
    rust_mongo: Any, mongod_rs: Any, query: dict
) -> None:
    """mongod 8.2.11, the parameter off: a plain DELETE in its plan's order,
    which yields around each document and counts no batch."""
    got = []
    for client in (mongod_rs, rust_mongo):
        client.admin.command({"setParameter": 1, NAME: False})
        try:
            got.append(_delete(client, query))
        finally:
            client.admin.command({"setParameter": 1, NAME: True})
    want, ours = got
    assert set(want[0]) == {"DELETE"} and want[3] == [0, 0], want
    assert ours == want


@pytest.mark.backlog_fixed("RM-914")
def test_an_unbatched_delete_many_keeps_what_it_deleted_before_an_error(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11, the parameter off: a filter that fails on the fifth
    document leaves the four before it deleted; batched, none."""

    def left(client: Any, on: bool) -> list:
        db = _fresh(client, "rm914")
        db.c.update_one({"_id": 4}, {"$set": {"a": "s"}})
        query = {"$expr": {"$gte": [{"$add": ["$a", 1]}, 0]}}
        client.admin.command({"setParameter": 1, NAME: on})
        try:
            reply = db.command({"delete": "c", "deletes": [{"q": query, "limit": 0}]}, check=False)
        finally:
            client.admin.command({"setParameter": 1, NAME: True})
        ids = sorted(d["_id"] for d in db.c.find())
        client.drop_database("rm914")
        return [reply["n"], reply["writeErrors"][0]["code"], ids]

    for on in (False, True):
        want = left(mongod_rs, on)
        assert want[2] == list(range(0 if on else 4, 25)), want
        assert left(rust_mongo, on) == want


@pytest.mark.backlog_fixed("RM-914")
def test_batch_user_multi_deletes_takes_mongods_values(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 stores any value's truthiness."""

    def settings(client: Any) -> list:
        out = []
        try:
            for value in (0, 1, "", None, 1.5, {}, [], float("nan"), False):
                reply = client.admin.command({"setParameter": 1, NAME: value}, check=False)
                held = client.admin.command({"getParameter": {"showDetails": True}, NAME: 1})
                out.append((str(value), reply.get("was"), reply.get("errmsg"), held[NAME]))
        finally:
            client.admin.command({"setParameter": 1, NAME: True})
        return out

    assert settings(rust_mongo) == settings(mongod_rs)


@pytest.mark.backlog_fixed("RM-978")
def test_a_boolean_parameter_set_to_a_decimal_zero_is_false(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11: a Decimal128 zero is false and any other true, NaN
    included; this server took every Decimal128 as true."""

    def held(client: Any, value: str) -> bool:
        try:
            client.admin.command({"setParameter": 1, "quiet": Decimal128(value)})
            return client.admin.command({"getParameter": 1, "quiet": 1})["quiet"]
        finally:
            client.admin.command({"setParameter": 1, "quiet": False})

    for value in ("0", "-0", "0E+3", "0.00", "0.1", "1", "NaN", "Infinity"):
        want = held(mongod_rs, value)
        assert want == (value not in ("0", "-0", "0E+3", "0.00")), value
        assert held(rust_mongo, value) == want, value


@pytest.mark.backlog_fixed("RM-975")
@pytest.mark.parametrize("query", QUERIES, ids=["scan", "index", "contested"])
@pytest.mark.parametrize("where", ["pre_images", "txn"])
def test_a_delete_mongod_does_not_batch_is_a_delete_stage(
    rust_mongo: Any, mongod_rs: Any, query: dict, where: str
) -> None:
    """mongod 8.2.11 batches no deleteMany from a collection that records
    pre-images, nor one in a transaction: its stage is DELETE, in `explain`
    (outside the transaction, so pre-images alone) and in the profile. This
    server deleted one by one too, but reported a BATCHED_DELETE."""
    want = _delete(mongod_rs, query, **{where: True})
    assert want[1][0][0] == "DELETE", want
    assert _delete(rust_mongo, query, **{where: True}) == want


def _locks(client: Any, pre_images: bool) -> list:
    out = []
    for write in ("deleteMany", "deleteOne", "updateMany"):
        db = _fresh(client, "rm914_locks", pre_images)
        db.command("profile", 2)
        if write == "deleteMany":
            db.c.delete_many({"a": {"$lt": 5}})
        elif write == "deleteOne":
            db.c.delete_one({"a": 2})
        else:
            db.c.update_many({"a": {"$lt": 5}}, {"$set": {"z": 1}})
        db.command("profile", 0)
        locks = _last(db)["locks"]
        out.append((write, {k: v["acquireCount"] for k, v in locks.items()}))
    client.drop_database("rm914_locks")
    return out


@pytest.mark.backlog_fixed("RM-976")
def test_each_pre_image_takes_its_locks(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 takes the locks once more for each pre-image it
    stores, with no database lock for a retryable write's; this server
    took them once, pre-images or not."""

    def collection(client: Any) -> list:
        # The global `r` is RM-977's; a retryable delete's transition lock
        # was RM-1083's.
        return [
            (write, locks["Collection"], locks["Database"], locks["Global"]["w"])
            for write, locks in _locks(client, True)
        ]

    want = collection(mongod_rs)
    assert want == [
        ("deleteMany", {"w": 6}, {"w": 6}, 6),
        ("deleteOne", {"w": 3}, {"w": 2}, 3),
        ("updateMany", {"w": 6}, {"w": 6}, 6),
    ], want
    assert collection(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1083")
def test_a_retryable_delete_takes_the_transition_lock_per_round(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11: a retryable deleteOne's profile entry counts the
    replication state transition lock in IX twice, as often as the global
    lock; this server counted three, its command's lock at the session's
    checkout among them."""

    def transition(client: Any) -> list:
        return [
            (pre_images, write, locks["ReplicationStateTransition"], locks["Global"]["w"])
            for pre_images in (False, True)
            for write, locks in _locks(client, pre_images)
            if write == "deleteOne"
        ]

    want = transition(mongod_rs)
    assert want == [(False, "deleteOne", {"w": 2}, 2), (True, "deleteOne", {"w": 3}, 3)], want
    assert transition(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-1083")
@pytest.mark.parametrize("retryable", [True, False])
def test_each_statements_entry_counts_its_own_locks(
    rust_mongo: Any, mongod_rs: Any, retryable: bool
) -> None:
    """mongod 8.2.11 profiles each statement of an update or delete with
    the locks that statement took: a retryable one matching a document
    counts the transition, global, database and collection IX twice (its
    round and its session's row), one matching nothing once. This server
    counted the command's running totals."""
    import pymongo

    def entries(client: Any) -> list:
        plain = pymongo.MongoClient(*client.address, directConnection=True, retryWrites=False)
        out = []
        try:
            for ops in (
                [pymongo.UpdateOne({"_id": i}, {"$set": {"z": 1}}) for i in (1, 99, 2)],
                [pymongo.DeleteOne({"_id": i}) for i in (1, 99, 2)],
            ):
                db = _fresh(client, "rm1083")
                db.command("profile", 2)
                (db if retryable else plain["rm1083"]).c.bulk_write(ops)
                db.command("profile", 0)
                for e in db["system.profile"].find({"ns": "rm1083.c"}, sort=[("$natural", 1)]):
                    out.append((e["op"], {k: v["acquireCount"] for k, v in e["locks"].items()}))
        finally:
            plain.close()
            client.drop_database("rm1083")
        return out

    want = entries(mongod_rs)
    assert len(want) == 6, want
    assert entries(rust_mongo) == want


@pytest.mark.backlog_fixed("RM-977")
def test_a_profiled_write_takes_no_global_is(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11 counts no global `r` for a write; this server counted one."""

    def reads(client: Any) -> list:
        return [(write, locks["Global"].get("r")) for write, locks in _locks(client, False)]

    want = reads(mongod_rs)
    assert want == [("deleteMany", None), ("deleteOne", None), ("updateMany", None)], want
    assert reads(rust_mongo) == want
