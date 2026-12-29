"""Databases put to sleep again and again under clients that keep working."""

import os
import random
import threading
import time
from pathlib import Path

import psycopg
import pymongo
import pytest
from conftest import wait_for
from pymongo.errors import OperationFailure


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
    # Fails now and then with a duplicate key: `secantusd-pg`'s `nextval`
    # gives two sessions one value when they draw at once. It does so with no
    # gateway too (measured 2026-12-28), and is that server's to fix.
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
