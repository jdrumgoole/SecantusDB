"""pymongo through the gateway to a real `secantusd-mdb`."""

import os
import shutil
import signal
import socket
import statistics
import struct
import threading
import time

import bson
import pymongo
import pytest
from conftest import wait_for
from pymongo import monitoring
from pymongo.cursor import CursorType
from pymongo.errors import OperationFailure


class Raw:
    """One connection, message by message."""

    def __init__(self, gateway):
        self.socket = socket.create_connection(("127.0.0.1", gateway.ports["mongodb"]), 10)
        self.sent = 0

    def _send(self, op, body):
        self.sent += 1
        self.socket.sendall(struct.pack("<iiii", 16 + len(body), self.sent, 0, op) + body)

    def send(self, command, flags=0):
        body = bson.encode({**command, "$db": "admin"})
        self._send(2013, struct.pack("<I", flags) + b"\0" + body)

    def query(self, command):
        head = struct.pack("<I", 0) + b"admin.$cmd\0" + struct.pack("<ii", 0, -1)
        self._send(2004, head + bson.encode(command))

    def _read(self, n):
        data = b""
        while len(data) < n:
            piece = self.socket.recv(n - len(data))
            if not piece:
                raise EOFError
            data += piece
        return data

    def receive(self):
        """The flags and the document of the next reply."""
        length, _, to, op = struct.unpack("<iiii", self._read(16))
        assert to == self.sent
        body = self._read(length - 16)
        flags = struct.unpack("<I", body[:4])[0]
        return flags, bson.decode(body[20:] if op == 1 else body[5:])

    def ask(self, command, flags=0):
        self.send(command, flags)
        return self.receive()[1]


def owner(database):
    return f"{database['user']}.{database['id']}"


def with_password(database, password):
    return database["connection_string"].replace(database["password"], password)


def test_create_connect_sleep_and_wake_on_one_client(gateway):
    database = gateway.create("mongodb", name="shop")
    assert gateway.state(database) == "asleep"
    with gateway.mongo(database) as client:
        client.admin.command("ping")
        assert gateway.state(database) == "asleep"
        client.shop.items.insert_one({"_id": 1, "n": 1})
        assert gateway.state(database) == "awake"
        assert gateway.sleep(database).status == 200
        assert gateway.state(database) == "asleep"
        assert client.shop.items.find_one({"_id": 1}) == {"_id": 1, "n": 1}
        assert gateway.state(database) == "awake"


@pytest.mark.parametrize("options", [{}, {"replicaSet": "secantus"}, {"directConnection": True}])
@pytest.mark.parametrize("host", ["127.0.0.1", "localhost"])
def test_the_topology_is_reachable_however_the_client_asks(gateway, options, host):
    database = gateway.create("mongodb")
    url = database["connection_string"].replace("127.0.0.1", host)
    with pymongo.MongoClient(url, serverSelectionTimeoutMS=10000, **options) as client:
        client.t.c.insert_one({"_id": 1})
        assert client.t.c.count_documents({}) == 1


def test_hello_is_the_servers_own_and_wakes_nothing(gateway):
    database = gateway.create("mongodb")
    raw = Raw(gateway)
    hello = raw.ask({"hello": 1, "helloOk": True, "compression": ["zstd", "snappy"]})
    with gateway.mongo(database) as client:
        client.t.c.find_one()
        # The server's, from inside: what the gateway did not answer.
        server = client.admin.command("replSetGetStatus")
    address = f"127.0.0.1:{gateway.ports['mongodb']}"
    assert hello["me"] == hello["primary"] == address
    assert hello["hosts"] == [address]
    assert hello["setName"] == server["set"] == "secantus"
    assert hello["isWritablePrimary"] and hello["helloOk"] and hello["accessControlEnabled"]
    assert hello["maxWireVersion"] == 27
    assert hello["logicalSessionTimeoutMinutes"] == 30
    assert "compression" not in hello
    legacy = Raw(gateway)
    legacy.query({"isMaster": 1, "helloOk": True})
    _, old = legacy.receive()
    assert old["ismaster"] is True and "isWritablePrimary" not in old
    assert old["topologyVersion"] == hello["topologyVersion"]
    legacy.query({"ping": 1})
    assert legacy.receive()[1]["code"] == 352
    assert legacy.ask({"ping": 1}) == {"ok": 1.0}


def test_before_a_login_only_the_handshake_is_answered(gateway):
    raw = Raw(gateway)
    assert raw.ask({"ping": 1})["ok"] == 1.0
    for command in ("find", "buildInfo", "logout", "endSessions", "shutdown", "createUser"):
        reply = raw.ask({command: "x"})
        assert (reply["code"], reply["codeName"]) == (13, "Unauthorized"), command
        assert reply["errmsg"] == f"Command {command} requires authentication"
    assert raw.ask({"nosuch": 1})["code"] == 59
    assert raw.ask({"saslContinue": 1, "conversationId": 1, "payload": b""})["code"] == 17
    assert raw.ask({"saslStart": 1, "mechanism": "PLAIN", "payload": b"x"})["code"] == 334
    # Too long to be a handshake.
    raw.send({"hello": 1, "x": "x" * 100_000})
    with pytest.raises((EOFError, ConnectionResetError)):
        raw.receive()


def test_a_wrong_login_says_the_same_whatever_is_wrong(gateway):
    database = gateway.create("mongodb")
    other = gateway.create("postgresql")
    nobody = {**database, "id": "a" * 20}
    urls = {
        "password": with_password(database, "wrong"),
        "database": database["connection_string"].replace(database["id"], nobody["id"]),
        "user": database["connection_string"].replace("app.", "root."),
        "engine": database["connection_string"].replace(database["id"], other["id"]),
        "no database": database["connection_string"].replace("." + database["id"], ""),
    }
    for what, url in urls.items():
        with pymongo.MongoClient(url, serverSelectionTimeoutMS=5000) as client:
            with pytest.raises(OperationFailure) as error:
                client.t.c.find_one()
        assert error.value.details["errmsg"] == "Authentication failed.", what
        assert (error.value.code, error.value.details["codeName"]) == (18, "AuthenticationFailed")

    # Nor does the exchange before the refusal.
    def begin(name):
        return Raw(gateway).ask(
            {
                "hello": 1,
                "saslSupportedMechs": f"admin.{name}",
                "speculativeAuthenticate": {
                    "saslStart": 1,
                    "mechanism": "SCRAM-SHA-256",
                    "payload": f"n,,n={name},r=abcdefgh".encode(),
                    "db": "admin",
                    "options": {"skipEmptyExchange": True},
                },
            }
        )

    def challenge(reply):
        fields = reply["speculativeAuthenticate"]["payload"].decode().split(",")
        return dict(f.split("=", 1) for f in fields)

    real, fake, again = begin(owner(database)), begin(owner(nobody)), begin(owner(nobody))
    assert real.keys() == fake.keys()
    assert real["saslSupportedMechs"] == fake["saslSupportedMechs"] == ["SCRAM-SHA-256"]
    assert challenge(real)["i"] == challenge(fake)["i"]
    assert len(challenge(real)["s"]) == len(challenge(fake)["s"])
    assert challenge(fake)["s"] == challenge(again)["s"], "a salt that moves is one not stored"
    assert gateway.state(database) == "asleep", "nobody logged in"

    def timed(name):
        begun = time.perf_counter()
        begin(name)
        return time.perf_counter() - begun

    pairs = [(timed(owner(database)), timed(owner(nobody))) for _ in range(200)]
    real, fake = (statistics.median(times) for times in zip(*pairs))
    assert abs(real - fake) < 0.3 * max(real, fake), (real, fake)


def test_the_streaming_monitor(gateway):
    raw = Raw(gateway)
    version = raw.ask({"hello": 1})["topologyVersion"]
    wait = {"hello": 1, "topologyVersion": version, "maxAwaitTimeMS": 300}
    begun = time.monotonic()
    raw.ask(wait)
    assert 0.25 < time.monotonic() - begun < 1
    raw.send(wait, flags=1 << 16)
    begun = time.monotonic()
    for _ in range(3):
        flags, hello = raw.receive()
        assert flags == 2 and hello["ok"] == 1.0
    assert 0.8 < time.monotonic() - begun < 2
    # An out-of-date one is answered at once.
    stale = Raw(gateway)
    old = {**version, "processId": bson.ObjectId()}
    stale.send({**wait, "topologyVersion": old, "maxAwaitTimeMS": 5000}, flags=1 << 16)
    begun = time.monotonic()
    stale.receive()
    assert time.monotonic() - begun < 1


class Events(monitoring.ConnectionPoolListener, monitoring.ServerHeartbeatListener):
    def __init__(self):
        self.seen = []
        self.heartbeats = 0

    def started(self, event): ...

    def succeeded(self, event):
        self.heartbeats += 1

    def failed(self, event):
        self.seen.append(event)

    def pool_cleared(self, event):
        self.seen.append(event)

    def connection_closed(self, event):
        self.seen.append(event)

    pool_created = pool_ready = pool_closed = started
    connection_created = connection_ready = started
    connection_check_out_started = connection_check_out_failed = started
    connection_checked_out = connection_checked_in = started


def test_an_idle_client_lets_its_database_sleep_and_notices_nothing(start):
    gateway = start("--idle-seconds", "0.5")
    database = gateway.create("mongodb")
    events = Events()
    options = {"heartbeatFrequencyMS": 500, "event_listeners": [events]}
    with gateway.mongo(database, **options) as client:
        client.t.c.insert_one({"_id": 1})
        for n in range(3):
            gateway.wait_until(database, "asleep")
            heartbeats = events.heartbeats
            wait_for(lambda: events.heartbeats > heartbeats + 1)
            client.admin.command("ping")
            assert gateway.state(database) == "asleep"
            client.t.c.insert_one({"_id": n + 2})
        assert client.t.c.count_documents({}) == 4
        assert events.seen == []
        assert gateway.stats()["wakes"] == 4
        gateway.wait_until(database, "asleep")
    # Closing it sends `endSessions`, which is no reason to wake.
    time.sleep(0.3)
    assert gateway.state(database) == "asleep"


def test_what_a_client_has_open_keeps_its_database_awake(start):
    gateway = start("--idle-seconds", "0.3")
    database = gateway.create("mongodb")

    def refused(why):
        time.sleep(0.8)
        assert gateway.state(database) == "awake"
        answer = gateway.sleep(database)
        assert answer.status == 409 and why in answer.body["error"], answer

    with gateway.mongo(database) as client:
        client.t.c.insert_many([{"_id": n} for n in range(500)])
        cursor = client.t.c.find(batch_size=10)
        next(cursor)
        refused("1 open cursors")
        assert len(list(cursor)) == 499
        gateway.wait_until(database, "asleep")

        with client.start_session() as session:
            with session.start_transaction():
                client.t.c.insert_one({"_id": -1}, session=session)
                refused("1 open transactions")
        assert client.t.c.count_documents({"_id": -1}) == 1

        with client.t.c.watch(max_await_time_ms=2000) as stream:
            waiting = threading.Thread(target=stream.try_next)
            waiting.start()
            time.sleep(0.5)
            answer = gateway.sleep(database)
            assert answer.status == 409 and "1 requests in flight" in answer.body["error"]
            client.t.c.insert_one({"_id": -2})
            waiting.join()
            refused("open cursors")
        gateway.wait_until(database, "asleep")


def test_a_change_stream_resumes_across_a_sleep(gateway):
    database = gateway.create("mongodb")
    with gateway.mongo(database) as client:
        with client.t.c.watch() as stream:
            client.t.c.insert_one({"_id": 1})
            token = next(stream)["_id"]
        client.t.c.insert_one({"_id": 2})
        assert gateway.sleep(database).status == 200
        with client.t.c.watch(resume_after=token) as stream:
            assert next(stream)["documentKey"] == {"_id": 2}


def test_many_first_connections_make_one_wake(gateway):
    database = gateway.create("mongodb")
    errors = []
    together = threading.Barrier(40)

    def work(n):
        try:
            with gateway.mongo(database) as client:
                client.admin.command("hello")
                together.wait()
                client.t.c.insert_one({"_id": n})
        except Exception as e:  # reported below
            errors.append(e)

    threads = [threading.Thread(target=work, args=(n,)) for n in range(40)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    assert errors == []
    with gateway.mongo(database) as client:
        assert client.t.c.count_documents({}) == 40
    assert gateway.stats()["wakes"] == 1


def test_messages_of_every_size_and_kind(gateway):
    database = gateway.create("mongodb")
    with gateway.mongo(database) as client:
        c = client.t.c
        big = {"_id": "big", "data": bytes(15_000_000)}
        c.insert_one(big)
        assert c.find_one({"_id": "big"}) == big
        c.delete_one({"_id": "big"})
        rows = [{"_id": n, "text": "x" * 200} for n in range(120_000)]
        c.insert_many(rows)
        assert c.count_documents({}) == len(rows)
        assert list(c.find(sort=[("_id", 1)])) == rows
        # Replies that ask for no request.
        exhaust = c.find(cursor_type=CursorType.EXHAUST, batch_size=1000, limit=0)
        assert sum(1 for _ in exhaust) == len(rows)
        # A request that asks for no reply, then one that does.
        unacknowledged = c.with_options(write_concern=pymongo.WriteConcern(w=0))
        for n in range(100):
            unacknowledged.insert_one({"_id": -n - 1})
        wait_for(lambda: c.count_documents({"_id": {"$lt": 0}}) == 100)
        assert gateway.sleep(database).status == 200
        assert c.count_documents({}) == len(rows) + 100


def test_a_client_that_wants_compression_does_without(gateway):
    database = gateway.create("mongodb")
    with gateway.mongo(database, compressors="zlib") as client:
        client.t.c.insert_one({"_id": 1})
        assert client.t.c.find_one() == {"_id": 1}


def test_what_belongs_to_the_service_is_refused(gateway):
    database = gateway.create("mongodb")
    with gateway.mongo(database) as client:
        for command in ({"shutdown": 1}, {"createUser": "x", "pwd": "y", "roles": []}):
            with pytest.raises(OperationFailure) as error:
                client.admin.command(command)
            assert error.value.code == 13
        status = client.admin.command("connectionStatus")
        assert status["authInfo"]["authenticatedUsers"] == [{"user": owner(database), "db": "admin"}]
        assert client.server_info()["version"].startswith("8.2")


def test_a_crashed_database_is_reported_and_woken_again(gateway):
    database = gateway.create("mongodb")
    with gateway.mongo(database, retryReads=False) as client:
        client.t.c.with_options(write_concern=pymongo.WriteConcern(j=True)).insert_one({"_id": 1})
        os.kill(gateway.worker_pid(database), signal.SIGKILL)
        gateway.wait_until(database, "asleep")
        about = gateway.ask("GET", f"/v1/databases/{database['id']}").body
        assert "the worker exited" in about["last_error"]["error"]
        assert gateway.stats()["crashes"] == 1
        # The client was idle, so its connection never knew.
        assert client.t.c.find_one() == {"_id": 1}

        # One with a request in flight loses its connection, as with mongod,
        # and pymongo resumes its change stream on another.
        listener = Events()
        with gateway.mongo(database, event_listeners=[listener]) as other:
            with other.t.c.watch(max_await_time_ms=3000) as stream:
                waiting = threading.Thread(target=stream.try_next)
                waiting.start()
                time.sleep(0.5)
                os.kill(gateway.worker_pid(database), signal.SIGKILL)
                waiting.join()
            assert any(isinstance(e, monitoring.PoolClearedEvent) for e in listener.seen)
        assert client.t.c.find_one() == {"_id": 1}


def test_the_least_recently_used_makes_room(start):
    gateway = start("--idle-seconds", "3600", "--max-awake", "2")
    databases = [gateway.create("mongodb") for _ in range(3)]
    clients = [gateway.mongo(d) for d in databases]
    try:
        for n in (0, 1, 0, 2):
            clients[n].t.c.insert_one({})
        assert [gateway.state(d) for d in databases] == ["awake", "asleep", "awake"]
        assert gateway.stats()["evictions"] == 1
        with clients[0].start_session() as a, clients[2].start_session() as b:
            with a.start_transaction(), b.start_transaction():
                clients[0].t.c.insert_one({}, session=a)
                clients[2].t.c.insert_one({}, session=b)
                with pytest.raises(OperationFailure) as error:
                    clients[1].t.c.find_one()
                assert error.value.code == 365
                assert "has room for is in use" in str(error.value)
        assert clients[1].t.c.count_documents({}) == 1
        assert gateway.stats()["refused_wakes"] == 1
    finally:
        [c.close() for c in clients]


def test_more_databases_than_room_all_get_their_turn(start):
    gateway = start("--idle-seconds", "3600", "--max-awake", "3")
    databases = [gateway.create("mongodb") for _ in range(10)]
    errors = []

    def work(database):
        try:
            with gateway.mongo(database) as client:
                for n in range(3):
                    client.t.c.insert_one({"_id": n})
        except Exception as e:  # reported below
            errors.append(e)

    threads = [threading.Thread(target=work, args=(d,)) for d in databases]
    [t.start() for t in threads]
    [t.join() for t in threads]
    # All three may be busy at the moment a fourth asks. Nothing else may fail.
    assert all(getattr(e, "code", None) == 365 for e in errors), errors
    assert gateway.stats()["awake"] <= 3


def test_a_deleted_database_is_gone_for_those_connected_too(gateway):
    database = gateway.create("mongodb")
    with gateway.mongo(database) as client:
        client.t.c.insert_one({})
        assert gateway.ask("DELETE", f"/v1/databases/{database['id']}").status == 200
        with pytest.raises(OperationFailure) as error:
            client.t.c.find_one()
        assert error.value.code in (13, 18)
        with pytest.raises(OperationFailure) as error:
            client.t.c.find_one()
        assert error.value.code == 18
    assert gateway.ask("GET", f"/v1/databases/{database['id']}").status == 404


def test_a_database_that_does_not_open_says_so_and_keeps_the_reason(start):
    gateway = start("--idle-seconds", "3600")
    database = gateway.create("mongodb")
    with gateway.mongo(database) as client:
        client.t.c.insert_one({})
    gateway.stop()
    segments = list((gateway.home / "store").glob(f"{database['id']}/seg/*"))
    assert segments
    for segment in segments:
        segment.write_bytes(b"not a segment")
    shutil.rmtree(gateway.home / "data" / "cache")
    gateway.start()
    database["connection_string"] = with_port(database, gateway)
    with gateway.mongo(database) as client:
        with pytest.raises(OperationFailure) as error:
            client.t.c.find_one()
        assert "could not be opened" in str(error.value)
        assert str(gateway.home) not in str(error.value)
        assert "seg/" not in str(error.value)
    about = gateway.ask("GET", f"/v1/databases/{database['id']}").body
    assert f"{database['id']}/seg/" in about["last_error"]["error"]
    assert about["state"] == "asleep"


def with_port(database, gateway):
    before, _, after = database["connection_string"].rpartition(":")
    return f"{before}:{gateway.ports['mongodb']}/{after.partition('/')[2]}"


@pytest.mark.parametrize("how", [signal.SIGTERM, signal.SIGKILL])
def test_databases_outlive_the_gateway(start, how):
    gateway = start("--idle-seconds", "3600")
    database = gateway.create("mongodb")
    with gateway.mongo(database, serverSelectionTimeoutMS=1000) as client:
        client.t.c.with_options(write_concern=pymongo.WriteConcern(j=True)).insert_one({"_id": 1})
        pid = gateway.worker_pid(database)
        status = gateway.stop(how)
    assert status == (0 if how == signal.SIGTERM else -signal.SIGKILL)

    def stopped():
        try:
            return gateway.worker_pid(database) != pid
        except AssertionError:
            return True

    if how == signal.SIGTERM:
        assert stopped(), "a clean shutdown leaves no worker"
    wait_for(stopped)
    gateway.start()
    database["connection_string"] = with_port(database, gateway)
    with gateway.mongo(database) as client:
        assert client.t.c.find_one() == {"_id": 1}
