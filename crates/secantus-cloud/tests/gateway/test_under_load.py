"""Databases put to sleep again and again under clients that keep working."""

import ctypes
import itertools
import os
import random
import signal
import threading
import time
from pathlib import Path

import psycopg
import pymongo
import pytest
from pymongo.errors import OperationFailure

from conftest import wait_for


def together(works) -> list[Exception]:
    errors = []

    def run(work):
        try:
            work()
        except Exception as e:  # the caller asserts there are none
            errors.append(e)

    threads = [threading.Thread(target=run, args=(work,)) for work in works]
    [t.start() for t in threads]
    [t.join() for t in threads]
    return errors


def test_no_acknowledged_mongodb_write_is_lost_or_refused(start):
    gateway = start("--idle-seconds", "0.02", "--pool-size", "2")
    databases = [gateway.create("mongodb") for _ in range(3)]
    until = time.monotonic() + 15
    written = {d["id"]: [] for d in databases}

    def writer(database, n):
        with gateway.mongo(database, retryWrites=False, retryReads=False) as client:
            i = 0
            while time.monotonic() < until:
                client.t.c.insert_one({"_id": f"{n}-{i}"})
                written[database["id"]].append(f"{n}-{i}")
                assert client.t.c.find_one({"_id": f"{n}-{i}"})
                i += 1
                time.sleep(random.choice((0, 0, 0.01, 0.05, 0.2)))

    def sleeper():
        while time.monotonic() < until:
            gateway.sleep(random.choice(databases))
            time.sleep(0.05)

    works = [lambda d=d, n=n: writer(d, n) for d in databases for n in range(3)]
    assert together([*works, sleeper]) == []
    for database in databases:
        with gateway.mongo(database) as client:
            assert {r["_id"] for r in client.t.c.find()} == set(written[database["id"]])
    stats = gateway.stats()
    assert stats["wakes"] > 10, stats
    assert stats["crashes"] == stats["failed_wakes"] == 0, gateway.log.read_text()


def test_postgresql_sessions_end_only_between_transactions(start):
    gateway = start("--idle-seconds", "0.02", "--pool-size", "2")
    databases = [gateway.create("postgresql") for _ in range(2)]
    until = time.monotonic() + 10
    written = {d["id"]: 0 for d in databases}
    lock = threading.Lock()
    for database in databases:
        with gateway.pg(database) as connection:
            connection.execute("create table t (id serial primary key)")

    def writer(database):
        while time.monotonic() < until:
            with gateway.pg(database) as connection:
                try:
                    while time.monotonic() < until:
                        with connection.transaction():
                            connection.execute("insert into t default values")
                            time.sleep(random.choice((0, 0.03)))
                        with lock:
                            written[database["id"]] += 1
                        time.sleep(random.choice((0, 0.1)))
                except psycopg.errors.AdminShutdown as e:
                    # At a BEGIN, and nowhere later.
                    assert "administrator" in str(e)

    works = [lambda d=d: writer(d) for d in databases for _ in range(3)]
    assert together(works) == []
    for database in databases:
        with gateway.pg(database) as connection:
            [(count,)] = connection.execute("select count(*) from t").fetchall()
        assert count == written[database["id"]]
    stats = gateway.stats()
    assert stats["sleeps"] > 5, stats
    assert stats["crashes"] == stats["failed_wakes"] == 0, gateway.log.read_text()


@pytest.mark.parametrize("engine", ["mongodb", "postgresql"])
def test_branches_open_while_tables_come_and_go(start, engine):
    """A branch is what a crash at that moment would leave. A table dropped
    just before it must not keep it from opening, nor cost it a row."""
    gateway = start("--idle-seconds", "5")
    database = gateway.create(engine)
    until = time.monotonic() + 15
    written = []

    def on(connected, statement: str) -> None:
        name, _, rest = statement.partition(" ")
        if engine == "postgresql":
            connected.execute({"make": "create table ", "drop": "drop table "}[name] + rest)
        elif name == "drop":
            connected.t.drop_collection(rest)
        else:
            connected.t[rest.split("(")[0]].create_index("n")

    def connect(to):
        return gateway.pg(to) if engine == "postgresql" else gateway.mongo(to)

    with connect(database) as connection:
        on(connection, "make kept(n int primary key)")

    def writer():
        with connect(database) as connection:
            while time.monotonic() < until:
                n = len(written)
                if engine == "postgresql":
                    connection.execute("insert into kept values (%s)", (n,))
                else:
                    connection.t.kept.insert_one({"n": n})
                written.append(n)

    def churner(which):
        with connect(database) as connection:
            for n in itertools.count():
                if time.monotonic() > until:
                    return
                on(connection, f"make x{which}_{n}(n int primary key)")
                if n >= 2:
                    on(connection, f"drop x{which}_{n - 2}")

    def brancher():
        while time.monotonic() < until:
            before = len(written)
            answer = gateway.ask("POST", f"/v1/databases/{database['id']}/branches", {})
            assert answer.status == 201, answer
            with connect(answer.body) as connection:
                if engine == "postgresql":
                    rows = connection.execute("select n from kept").fetchall()
                    found = {n for (n,) in rows}
                else:
                    found = {r["n"] for r in connection.t.kept.find()}
            assert found >= set(range(before)), f"{before} written, {len(found)} there"
            gateway.ask("DELETE", f"/v1/databases/{answer.body['id']}")

    assert together([writer, lambda: churner("a"), lambda: churner("b"), brancher]) == []


def test_clients_that_vanish_leave_nothing_behind(start):
    gateway = start("--idle-seconds", "0.3")
    database = gateway.create("mongodb")
    for _ in range(20):
        client = pymongo.MongoClient(database["connection_string"], heartbeatFrequencyMS=500)
        client.t.c.insert_one({})
        for server in client._topology._servers.values():
            for connection in list(server.pool.conns):
                connection.conn.sock.close()
        client.close()
    # `close` does not wait for the driver's own monitors to hang up.
    began = time.monotonic()
    while left := gateway.stats()["connections"]["mongodb"]:
        assert time.monotonic() - began < 5, left
        time.sleep(0.05)
    gateway.wait_until(database, "asleep")


def test_a_database_has_only_so_many_connections(start):
    gateway = start("--max-connections", "3")
    shop, books = gateway.create("mongodb"), gateway.create("postgresql")
    others = gateway.create("postgresql")

    def held(database):
        return gateway.ask("GET", f"/v1/databases/{database['id']}").body["connections"]

    open_ones = [gateway.pg(books) for _ in range(3)]
    with pytest.raises(psycopg.OperationalError, match="sorry, too many clients already"):
        gateway.pg(books)
    assert held(books) == 3
    # Nobody else's are taken, and one that ends makes room.
    gateway.pg(others).close()
    open_ones.pop().close()
    wait_for(lambda: held(books) == 2)
    open_ones.append(gateway.pg(books))
    for connection in open_ones:
        assert connection.execute("select 1").fetchone() == (1,)
        connection.close()

    clients = [gateway.mongo(shop) for _ in range(3)]
    for client in clients:
        client.t.c.insert_one({})
    with gateway.mongo(shop) as one_more:
        with pytest.raises(OperationFailure, match="as many connections as it may, 3") as refused:
            one_more.t.c.find_one()
        assert refused.value.code == 462
    # They are its connections still when it sleeps.
    assert gateway.sleep(shop).status == 200
    assert held(shop) == 3
    clients.pop().close()
    wait_for(lambda: held(shop) == 2)
    with gateway.mongo(shop) as one_more:
        assert one_more.t.c.count_documents({}) == 3
    for client in clients:
        client.close()
    wait_for(lambda: held(shop) == 0)


def test_a_stop_leaves_no_process(start):
    gateway = start("--pool-size", "2")
    # While the first workers are being made ready.
    assert gateway.stop() == 0
    left = []
    for link in Path("/proc").glob("[0-9]*/cwd"):
        try:
            if str(gateway.home) in os.readlink(link):
                left.append(int(link.parts[2]))
        except OSError:
            continue
    assert left == []


def test_a_gateway_starts_over_the_workers_of_one_that_was_killed(start):
    """They write in its directories still, being made ready."""
    gateway = start("--pool-size", "4")
    rng = random.Random(7)
    for _ in range(25):
        time.sleep(rng.uniform(0, 0.6))
        assert gateway.stop(signal.SIGKILL) == -signal.SIGKILL
        gateway.start()
    database = gateway.create("postgresql")
    with gateway.pg(database) as connection:
        assert connection.execute("select 1").fetchone() == (1,)
    # Nothing of the storage engine's: no worker lost its files.
    log = gateway.log.read_text()
    assert "WT_VERB" not in log and "panic" not in log
    assert "of the gateway before this one ended" in log


def exchange(one: Path, other: Path) -> None:
    """Swap two names at once: one that is missing for a moment, a write to the
    store would make again."""
    libc = ctypes.CDLL(None, use_errno=True)
    here, swap = -100, 2  # AT_FDCWD, RENAME_EXCHANGE
    if libc.renameat2(here, os.fsencode(one), here, os.fsencode(other), swap) != 0:
        raise OSError(ctypes.get_errno(), "renameat2", str(one))


def test_a_store_that_stops_taking_writes_ends_no_acknowledged_one(start):
    """Its database ends, instead of holding its clients, and comes back when
    the store does."""
    gateway = start("--idle-seconds", "3600")
    mongodb, postgresql = (gateway.create(e) for e in ("mongodb", "postgresql"))
    with gateway.pg(postgresql) as connection:
        connection.execute("create table t (n int primary key, pad text)")
    pad = "x" * 100_000
    kept = {"mongodb": [], "postgresql": []}

    def write_documents():
        with gateway.mongo(mongodb, retryWrites=False) as client:
            for n in itertools.count():
                client.t.c.insert_one({"_id": n, "pad": pad})
                kept["mongodb"].append(n)

    def write_rows():
        with gateway.pg(postgresql) as connection:
            for n in itertools.count():
                connection.execute("insert into t values (%s, %s)", (n, pad))
                kept["postgresql"].append(n)

    segments = [gateway.home / "store" / d["id"] / "seg" for d in (mongodb, postgresql)]
    away = [path.with_name("away") for path in segments]

    def lose_the_store():
        wait_for(lambda: all(len(k) > 20 for k in kept.values()))
        for path, aside in zip(segments, away, strict=True):
            aside.touch()
            exchange(path, aside)  # no segment can be made below a file

    began = time.monotonic()
    errors = together([write_documents, write_rows, lose_the_store])
    assert len(errors) == 2, errors
    assert time.monotonic() - began < 60, "the clients were told"
    for path, aside in zip(segments, away, strict=True):
        path.unlink()
        aside.rename(path)
    with gateway.mongo(mongodb) as client:
        found = [r["_id"] for r in client.t.c.find({}, {"_id": 1}).sort("_id")]
        # The one in flight may be there or not.
        assert found[: len(kept["mongodb"])] == kept["mongodb"]
        client.t.c.insert_one({"_id": "after"})
    with gateway.pg(postgresql) as connection:
        found = [n for (n,) in connection.execute("select n from t order by n")]
        assert found[: len(kept["postgresql"])] == kept["postgresql"]
        connection.execute("insert into t values (-1, '')")
