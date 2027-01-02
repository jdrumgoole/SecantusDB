"""What `readConcern: "majority"` reads, and everything else defined by the
majority-commit point, against a live mongod 8.2 replica set of one member.

On such a set a write is majority-committed once it is in the journal, with
every write before it. The journal flusher syncs it every 100 ms; so does a
write with `j: true` or `w: "majority"`. A `w: 1` write is not committed until
then, and no majority read may show it: a crash can take it. This server
served such a read the latest data, and a client that had read a document
found it gone after a kill (`crates/secantusdb/tests/majority_reads.rs` kills
it; found by killing servers, 2026-12-31).

The tests hold the flusher with mongod's `pauseJournalFlusherBeforeFlush`,
which this server has too, so what is committed does not depend on when a
command runs.
"""

from __future__ import annotations

import contextlib
import re
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

import pymongo
import pytest
from bson import Timestamp
from pymongo.read_concern import ReadConcern
from pymongo.write_concern import WriteConcern

from tests.backlog.conftest import (  # noqa: F401  (fixtures)
    mongod_rs_test_commands,
    rust_mongo_test_commands,
)
from tests.mongod_live.conftest import same

DB = "majority_point"
PAUSE = "pauseJournalFlusherBeforeFlush"
W1 = {"w": 1}


@pytest.fixture
def both(
    rust_mongo_test_commands: pymongo.MongoClient,  # noqa: F811
    mongod_rs_test_commands: pymongo.MongoClient,  # noqa: F811
) -> Iterator[Callable[[Callable[[pymongo.MongoClient], Any]], None]]:
    """Run one thing on both servers and compare the answers."""

    def compare(run: Callable[[pymongo.MongoClient], Any]) -> None:
        same(run(rust_mongo_test_commands), run(mongod_rs_test_commands))

    clients = (rust_mongo_test_commands, mongod_rs_test_commands)
    for client in clients:
        client.drop_database(DB)
    yield compare
    for client in clients:
        client.drop_database(DB)


@contextlib.contextmanager
def flusher_paused(client: pymongo.MongoClient) -> Iterator[None]:
    client.admin.command("configureFailPoint", PAUSE, mode="alwaysOn")
    try:
        # A round that had begun is over.
        time.sleep(0.3)
        yield
    finally:
        client.admin.command("configureFailPoint", PAUSE, mode="off")


def seed(client: pymongo.MongoClient, name: str = "c") -> pymongo.database.Database:
    """A new collection of six committed documents."""
    db = client[DB]
    db.drop_collection(name)
    db.get_collection(name, write_concern=WriteConcern("majority")).insert_many(
        [{"_id": i, "k": i} for i in range(6)]
    )
    return db


def write_uncommitted(db: pymongo.database.Database, name: str = "c") -> Timestamp:
    """An insert, an update and a delete at `w: 1`; the last one's time."""
    db.command("insert", name, documents=[{"_id": 100, "k": 100}], writeConcern=W1)
    db.command(
        "update", name, updates=[{"q": {"_id": 0}, "u": {"$set": {"k": -1}}}], writeConcern=W1
    )
    return db.command("delete", name, deletes=[{"q": {"_id": 5}, "limit": 1}], writeConcern=W1)[
        "operationTime"
    ]


def answer(fn: Callable[[], Any]) -> Any:
    """What `fn` returned or the error it met, the cluster times in its
    message made one."""
    try:
        return fn()
    except pymongo.errors.PyMongoError as e:
        assert isinstance(e, pymongo.errors.OperationFailure), e
        message = re.sub(r"Timestamp\(\d+, \d+\)", "Timestamp(T)", e.details["errmsg"])
        return [e.code, message]


def rows(reply: dict[str, Any]) -> Any:
    if "cursor" in reply:
        cursor = reply["cursor"]
        return cursor.get("firstBatch", cursor.get("nextBatch"))
    return reply.get("values", reply.get("n"))


READS: dict[str, dict[str, Any]] = {
    "find": {"find": "c", "sort": {"_id": 1}},
    "find by _id": {"find": "c", "filter": {"_id": 100}},
    "aggregate": {"aggregate": "c", "pipeline": [{"$sort": {"_id": 1}}], "cursor": {}},
    "group": {
        "aggregate": "c",
        "pipeline": [{"$group": {"_id": None, "n": {"$sum": 1}, "k": {"$sum": "$k"}}}],
        "cursor": {},
    },
    "$count": {"aggregate": "c", "pipeline": [{"$count": "n"}], "cursor": {}},
    "lookup": {
        "aggregate": "c",
        "pipeline": [
            {"$match": {"_id": 1}},
            {"$lookup": {"from": "c", "pipeline": [{"$sort": {"_id": -1}}], "as": "all"}},
        ],
        "cursor": {},
    },
    "union": {
        "aggregate": "c",
        "pipeline": [{"$match": {"_id": 1}}, {"$unionWith": "c"}, {"$sort": {"_id": 1, "k": 1}}],
        "cursor": {},
    },
    "distinct": {"distinct": "c", "key": "k"},
    "count of a filter": {"count": "c", "query": {"k": {"$gt": -5}}},
    # The kept size, which is of the latest data at every level.
    "count": {"count": "c"},
}


@pytest.mark.parametrize("level", ["local", "available", "majority", "snapshot"])
def test_reads_beside_uncommitted_writes(both: Any, level: str) -> None:
    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = {}
        with flusher_paused(client):
            write_uncommitted(db)
            for name, command in READS.items():
                out[name] = answer(
                    lambda c=command: rows(db.command(c, readConcern={"level": level}))
                )
        time.sleep(0.3)
        out["released"] = answer(
            lambda: rows(db.command(READS["find"], readConcern={"level": level}))
        )
        return out

    both(run)


@pytest.mark.parametrize("concern", [{"w": "majority"}, {"w": 1, "j": True}], ids=["majority", "j"])
def test_a_journaled_write_commits_what_came_before(both: Any, concern: dict) -> None:
    """Its own wait syncs the journal: majority reads show it, and the `w: 1`
    write before it, as soon as it is acknowledged."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        shown = 0
        for i in range(20):
            db.command("insert", "c", documents=[{"_id": 200 + 2 * i}], writeConcern=W1)
            db.command("insert", "c", documents=[{"_id": 201 + 2 * i}], writeConcern=concern)
            shown += len(
                rows(
                    db.command(
                        "find",
                        "c",
                        filter={"_id": {"$in": [200 + 2 * i, 201 + 2 * i]}},
                        readConcern={"level": "majority"},
                    )
                )
            )
        return shown

    both(run)


@pytest.mark.parametrize("level", ["local", "majority", "snapshot", "linearizable"])
def test_after_cluster_time(both: Any, level: str) -> None:
    """A read after a write's time waits until the write is committed; with
    the flusher held it runs out of time."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = []
        with flusher_paused(client):
            at = write_uncommitted(db)
            concern = {"level": level, "afterClusterTime": at}
            for name in ("find", "aggregate", "distinct", "count of a filter"):
                out.append(
                    answer(
                        lambda n=name: rows(
                            db.command(READS[n], readConcern=concern, maxTimeMS=300)
                        )
                    )
                )
        at = write_uncommitted(seed(client, "d"), "d")
        concern = {"level": level, "afterClusterTime": at}
        out.append(answer(lambda: rows(db.command("find", "d", readConcern=concern))))
        return out

    both(run)


def test_at_cluster_time_waits_for_the_commit_point(both: Any) -> None:
    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        with flusher_paused(client):
            at = write_uncommitted(db)
            concern = {"level": "snapshot", "atClusterTime": at}
            held = answer(
                lambda: rows(db.command(READS["find"], readConcern=concern, maxTimeMS=300))
            )
        return held, answer(lambda: rows(db.command(READS["find"], readConcern=concern)))

    both(run)


def test_a_waiting_read_can_be_killed(both: Any) -> None:
    def run(client: pymongo.MongoClient, level: str) -> Any:
        db = seed(client)
        got: list[Any] = []
        with flusher_paused(client):
            concern: dict[str, Any] = {"level": level}
            at = write_uncommitted(db)
            if level == "majority":
                concern["afterClusterTime"] = at
            read = threading.Thread(
                target=lambda: got.append(
                    answer(
                        lambda: rows(db.command("find", "c", comment="held", readConcern=concern))
                    )
                )
            )
            read.start()

            def reading() -> list[dict]:
                return [
                    {k: op.get(k) for k in ("opid", "locks", "waitingForLock")}
                    for op in client.admin.aggregate(
                        [
                            {"$currentOp": {}},
                            {"$match": {"command.comment": "held", "command.find": "c"}},
                        ]
                    )
                ]

            deadline = time.monotonic() + 20
            while not reading() and time.monotonic() < deadline:
                pass
            # Into its wait, where it holds no lock: one seen on its way there
            # may hold the read's own still.
            time.sleep(0.3)
            held = reading()
            assert len(held) == 1, held
            opid = held[0].pop("opid")
            client.admin.command("killOp", 1, op=opid)
            read.join(20)
            assert not read.is_alive()
        return got, held

    both(lambda c: run(c, "majority"))
    both(lambda c: run(c, "linearizable"))


def test_linearizable_writes_an_entry_and_waits_for_it(both: Any) -> None:
    """One `linearizable read` entry for a command and two for a `getMore`;
    none for a command that failed. The answer waits for it, so it shows
    nothing a crash could take."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        oplog = client.local["oplog.rs"]
        concern = {"level": "linearizable"}

        def entries(fn: Callable[[], Any]) -> Any:
            before = oplog.count_documents({"o.msg": "linearizable read"})
            began = time.monotonic()
            got = answer(fn)
            took = time.monotonic() - began
            if took > 1 or (isinstance(got, list) and got[:1] == [50]):
                log = client.admin.command("getLog", "global")["log"][-40:]
                print("DIAG lin", client.address[1], round(took, 3), got, *log, sep="\n")
            return got, oplog.count_documents({"o.msg": "linearizable read"}) - before

        out = [
            entries(lambda c=READS[name]: rows(db.command(c, readConcern=concern)))
            for name in ("find", "aggregate", "distinct", "count")
        ]
        out.append(entries(lambda: rows(db.command("find", "nothing", readConcern=concern))))
        out.append(
            entries(
                lambda: rows(db.command("find", "c", filter={"k": {"$no": 1}}, readConcern=concern))
            )
        )
        cursor = db.command("find", "c", batchSize=2, sort={"_id": 1}, readConcern=concern)
        cid = cursor["cursor"]["id"]
        out.append(entries(lambda: rows(db.command("getMore", cid, collection="c", batchSize=2))))
        entry = oplog.find_one({"o.msg": "linearizable read"})
        out.append({k: entry[k] for k in ("op", "ns", "o")})
        with flusher_paused(client):
            write_uncommitted(db)
            out.append(
                answer(lambda: rows(db.command(READS["find"], readConcern=concern, maxTimeMS=300)))
            )
        return out

    both(run)


@pytest.mark.parametrize("command", ["find", "aggregate"])
def test_get_more(both: Any, command: str) -> None:
    """A majority cursor reads each batch at the point as it is then; a
    snapshot cursor keeps the one it opened at."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = []
        for level in ("majority", "snapshot", "local"):
            seed(client)
            opening = (
                {"find": "c", "batchSize": 1}
                if command == "find"
                else {"aggregate": "c", "pipeline": [], "cursor": {"batchSize": 1}}
            )
            cursors = [
                db.command(opening, readConcern={"level": level})["cursor"]["id"] for _ in range(2)
            ]
            with flusher_paused(client):
                write_uncommitted(db)
                out.append(rows(db.command("getMore", cursors[0], collection="c")))
            time.sleep(0.3)
            out.append(rows(db.command("getMore", cursors[1], collection="c")))
        return out

    both(run)


def test_change_stream(both: Any) -> None:
    """Events are delivered once they are committed, and `updateLookup` looks
    the document up as it is committed."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = []

        def events(stream: Any) -> list:
            got = []
            deadline = time.monotonic() + 1
            while time.monotonic() < deadline:
                event = stream.try_next()
                if event is not None:
                    got.append([event["operationType"], event.get("fullDocument")])
            return got

        with db.c.watch(full_document="updateLookup", max_await_time_ms=100) as stream:
            assert stream.try_next() is None
            with flusher_paused(client):
                write_uncommitted(db)
                out.append(events(stream))
                # Not the uncommitted value either, for a later stream.
                with db.watch(max_await_time_ms=100) as later:
                    out.append(events(later))
            out.append(events(stream))
            db.command(
                "update",
                "c",
                updates=[{"q": {"_id": 1}, "u": {"$set": {"k": 11}}}],
                writeConcern={"w": "majority"},
            )
            with flusher_paused(client):
                db.command(
                    "update",
                    "c",
                    updates=[{"q": {"_id": 1}, "u": {"$set": {"k": 12}}}],
                    writeConcern=W1,
                )
                out.append(events(stream))
            out.append(events(stream))
        return out

    both(run)


def test_a_tailable_majority_cursor(both: Any) -> None:
    def run(client: pymongo.MongoClient) -> Any:
        db = client[DB]
        db.create_collection("log", capped=True, size=100_000)
        db.log.with_options(write_concern=WriteConcern("majority")).insert_one({"_id": 1})
        cursor = db.command(
            "find", "log", tailable=True, awaitData=True, readConcern={"level": "majority"}
        )["cursor"]

        def more(ms: int) -> Any:
            return rows(db.command("getMore", cursor["id"], collection="log", maxTimeMS=ms))

        out = [cursor["firstBatch"]]
        with flusher_paused(client):
            db.command("insert", "log", documents=[{"_id": 2}], writeConcern=W1)
            out.append(more(400))
        # It answers as soon as the flusher has run, however slow the disk:
        # a wait of 400 ms was once too short for it on a CI runner.
        began = time.monotonic()
        out.append(more(20_000))
        took = time.monotonic() - began
        print("DIAG tail", client.address[1], round(took, 3), len(out[-1]), flush=True)
        return out

    both(run)


def test_transactions_and_sessions(both: Any) -> None:
    """A transaction reads the latest data at every level, and waits for the
    point as it commits with `w: "majority"`; a snapshot session reads at the
    point."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = []
        with flusher_paused(client):
            write_uncommitted(db)
            for level in ("local", "majority", "snapshot"):
                with client.start_session(causal_consistency=False) as s:
                    s.start_transaction(
                        read_concern=ReadConcern(level), write_concern=WriteConcern(1)
                    )
                    out.append(list(db.c.find({}, session=s).sort("_id", 1)))
                    s.commit_transaction()
            with client.start_session(snapshot=True) as s:
                out.append(list(db.c.find({}, session=s).sort("_id", 1)))
        # Causal consistency: a majority read in the session of a `w: 1`
        # write waits for that write.
        with client.start_session(causal_consistency=True) as s:
            coll = db.get_collection(
                "c", read_concern=ReadConcern("majority"), write_concern=WriteConcern(1)
            )
            for i in range(300, 310):
                coll.insert_one({"_id": i}, session=s)
                out.append(coll.find_one({"_id": i}, session=s))
        return out

    both(run)


def test_catalog_changes(both: Any) -> None:
    """A collection or an index made, or dropped, by an uncommitted command
    is, or is not, there for a majority read."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        seed(client, "gone")
        out = []
        with flusher_paused(client):
            db.command("insert", "new", documents=[{"_id": 1}], writeConcern=W1)
            db.command(
                "createIndexes", "c", indexes=[{"key": {"k": 1}, "name": "k_1"}], writeConcern=W1
            )
            db.command("drop", "gone", writeConcern=W1)
            for level in ("local", "majority", "snapshot"):
                for name in ("new", "gone"):
                    out.append(
                        answer(
                            lambda n=name, r=level: rows(
                                db.command("find", n, sort={"_id": 1}, readConcern={"level": r})
                            )
                        )
                    )
                out.append(
                    answer(
                        lambda r=level: rows(
                            db.command(
                                "find",
                                "c",
                                filter={"k": 1},
                                hint={"k": 1},
                                readConcern={"level": r},
                            )
                        )
                    )
                )
        return out

    both(run)


def test_out_and_merge_write_what_is_committed(both: Any) -> None:
    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = []
        with flusher_paused(client):
            write_uncommitted(db)
            for stage in ({"$out": "o"}, {"$merge": "m"}):
                db.command(
                    "aggregate",
                    "c",
                    pipeline=[{"$sort": {"_id": 1}}, stage],
                    cursor={},
                    readConcern={"level": "majority"},
                    writeConcern=W1,
                )
            for name in ("o", "m"):
                out.append(list(db[name].find().sort("_id", 1)))
        return out

    both(run)


def test_the_default_read_concern(both: Any) -> None:
    """A cluster-wide default of `majority` is for a command that gives no
    read concern."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        out = []
        try:
            client.admin.command("setDefaultRWConcern", 1, defaultReadConcern={"level": "majority"})
            with flusher_paused(client):
                at = write_uncommitted(db)
                out.append(rows(db.command("find", "c", sort={"_id": 1})))
                for concern in ({"level": "local"}, {"afterClusterTime": at}):
                    out.append(rows(db.command("find", "c", sort={"_id": 1}, readConcern=concern)))
        finally:
            client.admin.command("setDefaultRWConcern", 1, defaultReadConcern={"level": "local"})
        return out

    both(run)


def test_the_optimes_a_member_reports(both: Any) -> None:
    """The committed optimes stay at the last committed entry while the
    applied ones are at the newest; a majority read's `operationTime` is the
    committed one's."""

    def run(client: pymongo.MongoClient) -> Any:
        db = seed(client)
        with flusher_paused(client):
            committed = next(client.local["oplog.rs"].find().sort("$natural", -1).limit(1))["ts"]
            newest = write_uncommitted(db)

            def place(ts: Timestamp) -> str:
                if ts <= committed:
                    return "committed"
                return "newest" if ts == newest else f"{ts} beside {committed} and {newest}"

            status = client.admin.command("replSetGetStatus")
            hello = client.admin.command("hello")["lastWrite"]
            reply = db.command("find", "c", readConcern={"level": "majority"})
            local = db.command("find", "c")
            return {
                **{
                    k: place(status["optimes"][k]["ts"])
                    for k in (
                        "lastCommittedOpTime",
                        "readConcernMajorityOpTime",
                        "appliedOpTime",
                        "durableOpTime",
                    )
                },
                "hello": [place(hello[k]["ts"]) for k in ("opTime", "majorityOpTime")],
                "operationTime": [place(r["operationTime"]) for r in (reply, local)],
            }

    both(run)
