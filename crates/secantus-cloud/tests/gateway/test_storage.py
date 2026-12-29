"""What a database keeps in the store, which is what it costs."""

import os
import signal

from conftest import wait_for

COMMITS = 200


def segments(gateway) -> list:
    return list((gateway.home / "store").glob("*/seg/*"))


def written(gateway) -> int:
    return sum(s.stat().st_size for s in segments(gateway))


def test_a_commit_is_one_object(gateway):
    mongo, pg = gateway.create("mongodb"), gateway.create("postgresql")
    text = "the same words over and over " * 10
    with gateway.mongo(mongo) as client:
        client.t.c.insert_one({"_id": -1})
        before = len(segments(gateway))
        for i in range(COMMITS):
            client.t.c.insert_one({"_id": i, "text": text})
        # A few more: a checkpoint, and the journal's own flush every 100 ms.
        assert COMMITS <= len(segments(gateway)) - before < COMMITS * 1.3
    with gateway.pg(pg) as client:
        client.execute("create table t (id int primary key, body text)")
        before = len(segments(gateway))
        for i in range(COMMITS):
            client.execute("insert into t values (%s, %s)", (i, text))
        assert COMMITS <= len(segments(gateway)) - before < COMMITS * 1.3


def test_every_acknowledged_write_outlives_a_kill(gateway):
    """Whatever its write concern: the host's disk holds nothing to go back to."""
    mongo = gateway.create("mongodb")
    for life in range(3):
        with gateway.mongo(mongo, w=1, journal=False) as client:
            client.t.c.insert_one({"_id": life})
            client.t.c.create_index(f"n{life}")
            client.t[f"made{life}"].insert_one({"_id": 1})
            os.kill(gateway.worker_pid(mongo), signal.SIGKILL)
        with gateway.mongo(mongo) as client:
            assert client.t.c.count_documents({}) == life + 1
            assert len(client.t.c.index_information()) == life + 2
            assert client.t[f"made{life}"].count_documents({}) == 1


def test_old_history_goes_from_what_sleeps_and_from_what_does_not(start):
    gateway = start("--idle-seconds", "3600", "--keep-history-days", "0")
    asleep, awake = gateway.create("mongodb"), gateway.create("postgresql")
    # Every state of these rows is a moment of its history.
    with gateway.mongo(asleep) as client:
        client.t.c.insert_many({"_id": i, "n": 0} for i in range(1000))
        for _ in range(COMMITS):
            client.t.c.update_one({"_id": 7}, {"$inc": {"n": 1}})
    branch = gateway.ask("POST", f"/v1/databases/{asleep['id']}/branches").body
    assert gateway.sleep(asleep).status == 200
    with gateway.pg(awake) as client:
        client.execute("create table t (id int primary key, n int)")
        client.execute("insert into t select g, 0 from generate_series(1, 1000) g")
        most = 0

        def is_deleted():
            nonlocal most
            client.execute("update t set n = n + 1 where id = 7")
            most = max(most, len(segments(gateway)))
            return len(segments(gateway)) < most / 3

        # The segments an awake database needs are those since its last index,
        # which it saves after every 512.
        wait_for(is_deleted, 90, "history is still there")
        rows = client.execute("select count(*), sum(n) from t").fetchone()
        assert rows[0] == 1000 and rows[1] > 0
    gateway.wait_until(asleep, "asleep")
    for database in (asleep, branch):
        with gateway.mongo(database) as client:
            assert client.t.c.find_one({"_id": 7})["n"] == COMMITS
            assert client.t.c.count_documents({}) == 1000
