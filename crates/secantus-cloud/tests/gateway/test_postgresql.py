"""psycopg through the gateway to a real `secantusd-pg`."""

import os
import signal
import socket
import struct
import threading
import time

import psycopg
import pytest
from conftest import wait_for
from psycopg import errors
from psycopg.conninfo import make_conninfo


def test_create_connect_sleep_and_wake(gateway):
    database = gateway.create("postgresql", name="shop")
    assert gateway.state(database) == "asleep"
    with gateway.pg(database) as connection:
        assert gateway.state(database) == "awake"
        connection.execute("create table t (id int primary key, x text)")
        connection.execute("insert into t values (1, 'one')")
        assert connection.execute("select current_user").fetchone() == ("app",)
        assert gateway.sleep(database).status == 200
        assert gateway.state(database) == "asleep"
        with pytest.raises(errors.AdminShutdown) as error:
            connection.execute("select 1")
        assert str(error.value).startswith(
            "terminating connection due to administrator command"
        )
    with gateway.pg(database) as connection:
        assert connection.execute("select * from t").fetchall() == [(1, "one")]
    assert gateway.stats()["wakes"] == 2


def refused(url, **options) -> str:
    with pytest.raises(psycopg.OperationalError) as error:
        psycopg.connect(url, **options)
    return str(error.value).split("FATAL:  ", 1)[1]


def test_a_wrong_login_says_the_same_whatever_is_wrong(gateway):
    database = gateway.create("postgresql")
    other = gateway.create("mongodb")
    url = database["connection_string"]
    user = f"app.{database['id']}"
    said = 'password authentication failed for user "{}"'
    assert refused(url, password="wrong") == said.format(user)
    for name in (f"app.{'a' * 20}", f"root.{database['id']}", f"app.{other['id']}"):
        assert refused(url, user=name) == said.format(name)
    lost = refused(url, user="app")
    assert lost.startswith(said.format("app")) and "names no database" in lost
    assert gateway.state(database) == "asleep", "nobody logged in"
    # The database inside it is the server's to look for, once the login holds.
    assert refused(url, dbname="nope") == 'database "nope" does not exist'


def startup(gateway, body: bytes) -> list[tuple[bytes, bytes]]:
    """What a first packet is answered with, until the server waits or closes."""
    with socket.create_connection(("127.0.0.1", gateway.ports["postgresql"]), 5) as s:
        s.sendall(struct.pack("!i", len(body) + 4) + body)
        s.settimeout(1)
        data = b""
        try:
            while piece := s.recv(65536):
                data += piece
        except TimeoutError:
            pass
    messages = []
    while data:
        length = struct.unpack("!i", data[1:5])[0]
        messages.append((data[:1], data[5 : 1 + length]))
        data = data[1 + length :]
    return messages


def test_startup_packets_as_postgresql_answers_them(gateway):
    def packet(version, **parameters):
        pairs = "".join(f"{k}\0{v}\0" for k, v in parameters.items())
        return struct.pack("!i", version) + pairs.encode() + b"\0"

    sasl = (b"R", b"\0\0\0\nSCRAM-SHA-256\0\0")
    assert startup(gateway, packet(3 << 16, user="app")) == [sasl]
    # Measured on PostgreSQL 16.16, 2026-12-28.
    assert startup(gateway, packet((3 << 16) + 9, user="app")) == [
        (b"v", b"\0\3\0\0\0\0\0\0"),
        sasl,
    ]
    assert startup(gateway, packet(3 << 16, user="app", **{"_pq_.foo": "1"})) == [
        (b"v", b"\0\3\0\0\0\0\0\1_pq_.foo\0"),
        sasl,
    ]
    [(kind, error)] = startup(gateway, packet(3 << 16, database="postgres"))
    assert kind == b"E" and b"C28000\0Mno PostgreSQL user name specified" in error
    [(kind, error)] = startup(gateway, packet(2 << 16, user="app"))
    assert kind == b"E" and b"unsupported frontend protocol 2.0" in error
    # A cancel request nobody holds the key of.
    assert startup(gateway, struct.pack("!iii", 80877102, 1, 2)) == []


def test_naming_the_database_by_option(gateway):
    database = gateway.create("postgresql")
    url = database["connection_string"].replace(f"app.{database['id']}", "app")
    for option in (f"database={database['id']}", f"-c database={database['id']}"):
        with psycopg.connect(url, options=option) as connection:
            assert connection.execute("select 1").fetchone() == (1,)
    with psycopg.connect(url, options=f"database={database['id']} -c geqo=off") as connection:
        assert connection.execute("show geqo").fetchone() == ("off",)


def test_no_database_name_means_postgres(gateway):
    database = gateway.create("postgresql")
    url = make_conninfo(database["connection_string"]).replace("dbname=postgres", "")
    with psycopg.connect(url) as connection:
        assert connection.execute("select current_database()").fetchone() == ("postgres",)


def test_an_idle_session_lets_its_database_sleep(start):
    gateway = start("--idle-seconds", "0.5")
    database = gateway.create("postgresql")
    with gateway.pg(database) as connection:
        connection.execute("select 1")
        gateway.wait_until(database, "asleep")
        with pytest.raises(errors.AdminShutdown):
            connection.execute("select 1")


def test_work_in_progress_keeps_a_database_awake(start):
    gateway = start("--idle-seconds", "0.3")
    database = gateway.create("postgresql")

    def busy(connection):
        time.sleep(0.8)
        assert gateway.state(database) == "awake"
        answer = gateway.sleep(database)
        assert answer.status == 409 and "1 requests in flight" in answer.body["error"]
        assert not connection.broken

    with gateway.pg(database) as connection:
        connection.execute("create table t (id int)")
        with connection.transaction():
            connection.execute("insert into t values (1)")
            busy(connection)
        # A failed transaction is still one.
        with pytest.raises(errors.UndefinedTable), connection.transaction():
            try:
                connection.execute("select * from nope")
            finally:
                busy(connection)
        with connection.cursor().copy("copy t from stdin") as copy:
            copy.write_row((2,))
            busy(connection)
        with connection.pipeline() as pipeline:
            cursor = connection.execute("select count(*) from t", prepare=True)
            pipeline.sync()
            assert cursor.fetchone() == (2,)
        gateway.wait_until(database, "asleep")


def test_the_protocol_passes_through(gateway):
    database = gateway.create("postgresql")
    with gateway.pg(database) as connection:
        connection.execute("create table t (id int primary key, x text)")
        rows = [(n, "x" * (n % 300)) for n in range(50_000)]
        with connection.cursor().copy("copy t from stdin") as copy:
            for row in rows:
                copy.write_row(row)
        assert connection.execute("select * from t order by id").fetchall() == rows
        with connection.cursor().copy("copy t to stdout") as copy:
            assert sum(1 for _ in copy.rows()) == len(rows)
        with connection.transaction(), connection.cursor("named") as cursor:
            cursor.itersize = 1000
            cursor.execute("select id from t order by id")
            assert [n for (n,) in cursor] == [n for n, _ in rows]
        # Both directions full at once.
        big = "y" * 200_000
        with connection.pipeline():
            cursors = [connection.execute("select %s::text", (big,)) for _ in range(100)]
        assert all(c.fetchone() == (big,) for c in cursors)
        for _ in range(8):
            assert connection.execute("select 1", prepare=True).fetchone() == (1,)
        connection.execute("listen news")
        with gateway.pg(database) as other:
            other.execute("notify news, 'hello'")
        assert next(connection.notifies(timeout=5)).payload == "hello"


def test_a_cancel_reaches_its_own_database(gateway):
    connections = [gateway.pg(gateway.create("postgresql")) for _ in range(2)]
    outcomes = {}

    def sleeper(n):
        try:
            connections[n].execute("select pg_sleep(3)")
            outcomes[n] = "slept"
        except errors.QueryCanceled:
            outcomes[n] = "cancelled"

    threads = [threading.Thread(target=sleeper, args=(n,)) for n in range(2)]
    [t.start() for t in threads]
    time.sleep(0.5)
    connections[1].cancel_safe()
    threads[1].join()
    assert outcomes == {1: "cancelled"}
    threads[0].join()
    assert outcomes[0] == "slept"
    assert connections[1].execute("select pg_backend_pid()").fetchone() == (
        connections[1].info.backend_pid,
    )
    [c.close() for c in connections]


def test_many_first_connections_make_one_wake(gateway):
    database = gateway.create("postgresql")
    outcomes = []

    def work(n):
        try:
            with gateway.pg(database) as connection:
                outcomes.append(connection.execute("select %s::int", (n,)).fetchone()[0])
        except Exception as e:  # compared below
            outcomes.append(e)

    threads = [threading.Thread(target=work, args=(n,)) for n in range(40)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    assert sorted(outcomes, key=str) == sorted(range(40), key=str)
    assert gateway.stats()["wakes"] == 1


def test_a_crashed_database_breaks_its_sessions_and_wakes_again(gateway):
    database = gateway.create("postgresql")
    with gateway.pg(database) as connection:
        connection.execute("create table t (id int)")
        os.kill(gateway.worker_pid(database), signal.SIGKILL)
        gateway.wait_until(database, "asleep")
        with pytest.raises(psycopg.OperationalError):
            connection.execute("select 1")
    assert gateway.stats()["crashes"] == 1
    with gateway.pg(database) as connection:
        connection.execute("select * from t")


def test_no_room(start):
    gateway = start("--idle-seconds", "3600", "--max-awake", "1")
    first, second = gateway.create("postgresql"), gateway.create("postgresql")
    with gateway.pg(first) as connection:
        with connection.transaction():
            connection.execute("select 1")
            assert "has room for is in use" in refused(second["connection_string"])
        with gateway.pg(second) as other:
            other.execute("select 1")
        with pytest.raises(errors.AdminShutdown):
            connection.execute("select 1")


def test_a_session_ends_with_its_database(gateway):
    database = gateway.create("postgresql")
    with gateway.pg(database) as connection:
        connection.execute("select 1")
        assert gateway.ask("DELETE", f"/v1/databases/{database['id']}").status == 200
        with pytest.raises(psycopg.OperationalError):
            connection.execute("select 1")
    assert "password authentication failed" in refused(database["connection_string"])


def test_connections_are_counted(gateway):
    database = gateway.create("postgresql")
    with gateway.pg(database):
        assert gateway.stats()["connections"]["postgresql"] == 1
    wait_for(lambda: gateway.stats()["connections"]["postgresql"] == 0)
