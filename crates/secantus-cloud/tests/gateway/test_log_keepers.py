"""Commits that log keepers hold until the store has them."""

import datetime
import random
import shutil
import signal
import subprocess
import threading
import time

import psycopg
import pymongo
import pytest
import trustme

from conftest import KEEPER_TOKEN, Gateway, Keepers, program, wait_for, with_port

# Longer than any test: what is on its way to the store stays there.
NEVER = 3600


def write(gateway, databases, n):
    mongo, pg = databases
    with gateway.mongo(mongo) as client:
        client.t.c.insert_one({"_id": n})
    with gateway.pg(pg) as client:
        client.execute("create table if not exists t (a int)")
        client.execute("insert into t values (%s)", (n,))


def read(gateway, databases):
    mongo, pg = databases
    with gateway.mongo(mongo) as client:
        there = [r["_id"] for r in client.t.c.find().sort("_id")]
    with gateway.pg(pg) as client:
        assert [r[0] for r in client.execute("select a from t order by a")] == there
    return there


def moved(gateway, databases):
    return [{**d, "connection_string": with_port(d, gateway)} for d in databases]


def create(gateway):
    return [gateway.create("mongodb"), gateway.create("postgresql")]


def lose_disk(gateway):
    """Its database servers see that it is gone, and may be writing still."""

    def gone():
        shutil.rmtree(gateway.home / "data", ignore_errors=True)
        return not (gateway.home / "data").exists()

    wait_for(gone)


def test_a_new_host_has_what_was_not_uploaded(keepers, start):
    keepers = keepers()
    gateway = start("--idle-seconds", "3600", *keepers.flags(upload_after=NEVER))
    databases = create(gateway)
    for n in range(5):
        write(gateway, databases, n)
    log = gateway.stats()["log"]
    assert log["keepers"] == log["connected"] == 3
    assert log["databases_waiting"] == 2 and log["bytes_waiting"] > 0
    # One of the three is away, and comes back having missed something.
    keepers.all[0].stop()
    write(gateway, databases, 5)
    keepers.all[0].start()
    wait_for(lambda: gateway.stats()["log"]["connected"] == 3)
    write(gateway, databases, 6)
    keepers.all[1].stop()
    gateway.stop(signal.SIGKILL)
    lose_disk(gateway)
    gateway.start()
    databases = moved(gateway, databases)
    assert read(gateway, databases) == list(range(7))
    write(gateway, databases, 7)
    keepers.all[1].start()
    # Asleep, they are in the store.
    for database in databases:
        gateway.sleep(database)
        gateway.wait_until(database, "asleep")
    wait_for(lambda: gateway.stats()["log"]["bytes_waiting"] == 0)
    assert read(gateway, databases) == list(range(8))


def test_a_replaced_gateway_can_write_nothing(keepers, start, tmp_path_factory):
    keepers = keepers()
    flags = ["--idle-seconds", "3600", *keepers.flags(upload_after=NEVER)]
    old = start(*flags)
    databases = create(old)
    write(old, databases, 0)
    with old.mongo(databases[0], retryWrites=False) as client, old.pg(databases[1]) as pg:
        client.t.c.find_one()
        new = start(*flags, "--store", f"file://{old.home / 'store'}")
        there = moved(new, databases)
        assert read(new, there) == [0]
        with pytest.raises(pymongo.errors.PyMongoError):
            client.t.c.insert_one({"_id": "lost"})
        with pytest.raises(psycopg.Error):
            pg.execute("insert into t values (99)")
    assert old.process.wait(60) == 0
    assert "another gateway has taken over the store" in old.log.read_text()
    write(new, there, 1)
    assert read(new, there) == [0, 1]


def test_without_a_majority_writes_wait(keepers, start):
    keepers = keepers()
    gateway = start("--idle-seconds", "3600", *keepers.flags(upload_after=NEVER))
    databases = create(gateway)
    write(gateway, databases, 0)
    with gateway.mongo(databases[0]) as client, gateway.pg(databases[1]) as pg:
        keepers.all[0].stop()
        keepers.all[1].stop()
        began = time.monotonic()
        # Read, but not written.
        assert client.t.c.find_one() == {"_id": 0}
        assert pg.execute("select a from t").fetchone() == (0,)
        with pytest.raises(pymongo.errors.PyMongoError), pymongo.timeout(3):
            client.t.c.insert_one({"_id": 1})
        assert time.monotonic() - began >= 2.5
        keepers.all[0].start()
        # The one that was only waiting is there now.
        pg.execute("insert into t values (1)")
        wait_for(lambda: client.t.c.count_documents({}) == 2)
    assert read(gateway, databases) == [0, 1]


def test_nothing_acknowledged_is_lost_under_random_kills(keepers, start):
    keepers = keepers()
    gateway = start("--idle-seconds", "0.3", *keepers.flags(upload_after=0.3))
    databases = create(gateway)
    with gateway.pg(databases[1]) as client:
        client.execute("create table t (a int primary key)")
    acknowledged, tried = ([], []), [0, 0]
    until = time.monotonic() + 25

    def writer(i):
        while time.monotonic() < until:
            database = moved(gateway, databases)[i]
            try:
                if i == 0:
                    options = {"retryWrites": False, "serverSelectionTimeoutMS": 2000}
                    client = gateway.mongo(database, **options)
                else:
                    client = gateway.pg(database, connect_timeout=2)
                with client:
                    while time.monotonic() < until:
                        tried[i] += 1
                        if i == 0:
                            client.t.c.insert_one({"_id": tried[i]})
                        else:
                            client.execute("insert into t values (%s)", (tried[i],))
                        acknowledged[i].append(tried[i])
                        time.sleep(random.choice((0, 0, 0.01, 0.5)))
            except (pymongo.errors.PyMongoError, psycopg.Error):
                time.sleep(0.05)

    writers = [threading.Thread(target=writer, args=(i,)) for i in range(2)]
    [t.start() for t in writers]
    kills = 0
    while time.monotonic() < until:
        time.sleep(random.uniform(0.1, 1))
        if random.random() < 0.6:
            keeper = random.choice(keepers.all)
            keeper.stop()
            if random.random() < 0.5:
                # What it was writing got there in part.
                newest = max((keeper.home / "data" / "wal").iterdir())
                magic = newest.read_bytes()[8:12]
                with newest.open("ab") as last:
                    last.write(magic + random.randbytes(random.randrange(1, 3000)))
            time.sleep(random.uniform(0, 1))
            keeper.start()
        else:
            gateway.stop(signal.SIGKILL)
            if random.random() < 0.5:
                lose_disk(gateway)
            gateway.start()
        kills += 1
    [t.join() for t in writers]
    databases = moved(gateway, databases)
    with gateway.mongo(databases[0]) as client:
        there = [{r["_id"] for r in client.t.c.find()}]
    with gateway.pg(databases[1]) as client:
        there.append({r[0] for r in client.execute("select a from t")})
    for i in range(2):
        assert acknowledged[i] and set(acknowledged[i]) <= there[i], (kills, tried)
        assert there[i] <= set(range(1, tried[i] + 1))


def test_branches_and_sleep_while_the_upload_is_behind(keepers, start):
    gateway = start("--idle-seconds", "3600", *keepers().flags(upload_after=NEVER))
    databases = create(gateway)
    write(gateway, databases, 0)
    time.sleep(0.05)
    then = datetime.datetime.now(datetime.timezone.utc)
    time.sleep(0.05)
    write(gateway, databases, 1)

    def branches(**body):
        paths = [f"/v1/databases/{d['id']}/branches" for d in databases]
        answers = [gateway.ask("POST", path, body) for path in paths]
        assert [a.status for a in answers] == [201, 201], answers
        return [a.body for a in answers]

    now = branches()
    before = branches(at=then.isoformat().replace("+00:00", "Z"))
    write(gateway, databases, 2)
    assert read(gateway, now) == [0, 1]
    assert read(gateway, before) == [0]
    write(gateway, before, 7)
    for database in [*databases, *now, *before]:
        gateway.sleep(database)
        gateway.wait_until(database, "asleep")
    assert read(gateway, databases) == [0, 1, 2]
    assert read(gateway, now) == [0, 1]
    assert read(gateway, before) == [0, 7]


def refused(gateway: Gateway) -> str:
    """Start it where it is expected not to, and say why."""
    with pytest.raises(AssertionError) as why:
        gateway.start()
    assert gateway.process.wait(20) != 0
    return str(why.value)


def test_with_keepers_and_without(keepers, start):
    keepers = keepers()
    gateway = start("--idle-seconds", "3600")
    databases = create(gateway)
    write(gateway, databases, 0)
    assert "log" not in gateway.stats()
    # The database servers it leaves are ended by the next one.
    gateway.stop(signal.SIGKILL)
    plain = gateway.flags
    gateway.flags = (*plain, *keepers.flags(upload_after=NEVER))
    gateway.start()
    databases = moved(gateway, databases)
    write(gateway, databases, 1)
    write(gateway, databases, 2)
    gateway.stop(signal.SIGKILL)
    gateway.flags, kept = plain, gateway.flags
    assert "Start this one with --log-keeper" in refused(gateway)
    gateway.flags = kept
    gateway.start()
    assert gateway.stop() == 0
    # Everything is in the store, and the keepers can go.
    gateway.flags = plain
    gateway.start()
    databases = moved(gateway, databases)
    assert read(gateway, databases) == [0, 1, 2]
    write(gateway, databases, 3)
    assert read(gateway, databases) == [0, 1, 2, 3]


def test_one_that_cannot_serve_the_store_stops_nobody(keepers, start):
    keepers = keepers()
    gateway = start("--idle-seconds", "3600", *keepers.flags(upload_after=NEVER))
    databases = create(gateway)
    write(gateway, databases, 0)
    store = f"file://{gateway.home / 'store'}"
    with pytest.raises(AssertionError, match="Start this one with --log-keeper"):
        start("--store", store)
    # Another than those the log is on, and the others do not answer.
    with pytest.raises(AssertionError, match="log keeper"):
        elsewhere = [f for f in keepers.flags() if ":" not in f and f != "--log-keeper"]
        nobody = [f for port in (1, 2, 3) for f in ("--log-keeper", f"127.0.0.1:{port}")]
        start("--store", store, *nobody, *elsewhere)
    # It looks every few seconds whether it was replaced.
    time.sleep(12)
    assert gateway.process.poll() is None
    write(gateway, databases, 1)
    assert read(gateway, databases) == [0, 1]


def test_keepers_of_another_store(keepers, start):
    keepers = keepers()
    flags = ["--idle-seconds", "3600", *keepers.flags(upload_after=NEVER)]
    gateway = start(*flags)
    databases = create(gateway)
    write(gateway, databases, 0)
    with pytest.raises(AssertionError, match="has the log of another store"):
        start(*flags)
    write(gateway, databases, 1)
    gateway.stop(signal.SIGKILL)
    lose_disk(gateway)
    gateway.start()
    assert read(gateway, moved(gateway, databases)) == [0, 1]


def test_a_keeper_on_a_new_disk(keepers, start):
    keepers = keepers()
    gateway = start("--idle-seconds", "3600", *keepers.flags(upload_after=NEVER))
    databases = create(gateway)
    write(gateway, databases, 0)
    lost = keepers.all[2]
    lost.stop()
    shutil.rmtree(lost.home / "data")
    lost.start()
    wait_for(lambda: "none of this store's keepers" in gateway.log.read_text())
    assert gateway.stats()["log"]["connected"] == 2
    write(gateway, databases, 1)
    gateway.stop(signal.SIGKILL)
    gateway.start()
    databases = moved(gateway, databases)
    assert gateway.stats()["log"]["connected"] >= 2
    write(gateway, databases, 2)
    wait_for(lambda: gateway.stats()["log"]["connected"] == 3)
    write(gateway, databases, 3)
    keepers.all[0].stop()
    write(gateway, databases, 4)
    assert read(gateway, databases) == [0, 1, 2, 3, 4]


def test_a_keeper_answers_only_who_has_the_token(keepers, start):
    keepers = keepers()
    (keepers.home / "k0" / "token").write_text("another token of enough characters\n")
    # The gateway reads its own copy there, which the keepers do not have.
    with pytest.raises(AssertionError, match="does not have the same token"):
        gateway = Gateway(keepers.home / "k1", *keepers.flags())
        gateway.stop()
    short = keepers.home / "short"
    short.write_text("short")
    command = [program("SECANTUS_CLOUD_BIN"), "keeper", "--data-dir", "x", "--token-file", short]
    said = subprocess.run(command, capture_output=True, text=True, timeout=20)
    assert said.returncode == 2 and "32 characters" in said.stderr


def test_over_tls(tmp_path_factory, start):
    home = tmp_path_factory.mktemp("t")
    ca = trustme.CA()
    ca.cert_pem.write_to_path(home / "ca.pem")
    certificate = ca.issue_cert("localhost")
    certificate.private_key_pem.write_to_path(home / "key.pem")
    chain = b"".join(pem.bytes() for pem in certificate.cert_chain_pems)
    (home / "cert.pem").write_bytes(chain)
    files = ["--tls-cert-file", str(home / "cert.pem"), "--tls-key-file", str(home / "key.pem")]
    keepers = Keepers(home, *files)
    try:
        flags = ["--idle-seconds", "3600", *keepers.flags(host="localhost")]
        gateway = start(*flags, "--log-keeper-ca", str(home / "ca.pem"))
        databases = create(gateway)
        write(gateway, databases, 0)
        assert read(gateway, databases) == [0]
        assert gateway.stop() == 0
        # Under a name the certificate is not for, and from another authority.
        gateway.flags = tuple(
            f.replace("localhost", "127.0.0.1") if ":" in f else f for f in gateway.flags
        )
        assert "certificate" in refused(gateway)
    finally:
        keepers.stop()


def test_the_flags_go_together(tmp_path):
    (tmp_path / "token").write_text(KEEPER_TOKEN)

    def said(*flags):
        command = [program("SECANTUS_CLOUD_BIN"), "--data-dir", "x", "--store", "file:///x"]
        command += ["--api-token-file", str(tmp_path / "token"), *flags]
        done = subprocess.run(command, capture_output=True, text=True, timeout=20)
        assert done.returncode == 2
        return done.stderr

    token = ["--log-keeper-token-file", str(tmp_path / "token")]
    assert "3 times or more" in said("--log-keeper", "a:1", "--log-keeper", "b:1", *token)
    three = ["--log-keeper", "a:1", "--log-keeper", "b:1", "--log-keeper", "c:1"]
    assert "needs --log-keeper-token-file" in said(*three)
    assert "given twice" in said(*three, "--log-keeper", "a:1", *token)
    assert "HOST:PORT" in said(*three, "--log-keeper", "d", *token)
    assert "need --log-keeper" in said(*token)
