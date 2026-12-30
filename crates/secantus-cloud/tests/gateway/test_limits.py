"""One database that asks for more than its share gets an error, and nobody else does."""

import os
from pathlib import Path

import psycopg
import pymongo.errors
import pytest


def crashes(gateway) -> int:
    return gateway.stats()["crashes"]


def spilled(own: Path) -> list[Path]:
    files = own.rglob("_tmp/**/*")
    return [f for f in files if f.is_file() and "spilldb" not in f.parts]


@pytest.mark.parametrize(
    "hungry",
    [
        "insert into kept select g, repeat('x', 100) from generate_series(1, 3000000) g",
        "create table big as select a.id, repeat('y', 500) t from kept a, kept b, kept c",
        "select count(*) from (select repeat('z', 900), a.id from kept a, kept b, kept c"
        " order by random()) s",
        "select length(string_agg(repeat('x', 1000), '')) from kept a, kept b, kept c",
        "select length(repeat('x', 900000000))",
    ],
)
def test_a_statement_without_memory_is_refused_and_its_connection_goes_on(start, hungry):
    gateway = start("--worker-memory-mb", "512", "--cache-mb", "128")
    database = gateway.create("postgresql")
    with gateway.pg(database) as client, gateway.pg(database) as other:
        client.execute("create table kept as select g id, 'k' v from generate_series(1, 200) g")
        with pytest.raises(psycopg.errors.OutOfMemory, match="^out of memory"):
            client.execute(hungry)
        for connection in (client, other):
            assert connection.execute("select count(*) from kept").fetchone() == (200,)
    assert crashes(gateway) == 0, gateway.log.read_text()


def test_a_transaction_past_memory_can_still_be_rolled_back(start):
    gateway = start("--worker-memory-mb", "512", "--cache-mb", "128")
    with gateway.pg(gateway.create("postgresql"), autocommit=False) as client:
        client.execute("create table kept (id int, v text)")
        client.commit()
        for _ in range(3):
            with pytest.raises(psycopg.errors.OutOfMemory):
                while True:
                    client.execute(
                        "insert into kept select g, repeat('x', 100)"
                        " from generate_series(1, 20000) g"
                    )
            client.execute("rollback")
            assert client.execute("select count(*) from kept").fetchone() == (0,)
            client.commit()
    assert crashes(gateway) == 0, gateway.log.read_text()


def test_an_operation_without_memory_is_refused_and_the_others_go_on(start):
    gateway = start("--worker-memory-mb", "512", "--cache-mb", "128")
    with gateway.mongo(gateway.create("mongodb")) as client:
        client.t.c.insert_many([{"_id": i, "p": "x" * 100_000} for i in range(900)])
        # Ten of the same collection at once: more than it may hold, not more
        # than it can answer.
        ten = [{"$unionWith": "c"}] * 9
        every = {"$group": {"_id": "$_id", "all": {"$push": "$p"}}}
        counted = {"$project": {"n": {"$size": "$all"}}}
        answered = client.t.c.aggregate([*ten, every, counted], allowDiskUse=True)
        assert [d["n"] for d in answered] == [10] * 900
        # One value that no disk helps with: many copies, and one that doubles.
        each = {"input": {"$range": [0, 1_000_000]}, "in": {"n": "$$this", "p": "$p"}}
        twice = {"$concatArrays": ["$$value", "$$value"]}
        doubled = {"input": {"$range": [0, 40]}, "initialValue": [1], "in": twice}
        for one in ({"$map": each}, {"$reduce": doubled}):
            with pytest.raises(pymongo.errors.OperationFailure) as refused:
                list(client.t.c.aggregate([{"$limit": 1}, {"$project": {"n": {"$size": one}}}]))
            assert refused.value.code == 146
        assert client.t.c.count_documents({}) == 900
    assert crashes(gateway) == 0, gateway.log.read_text()


def test_a_join_larger_than_memory_is_answered(start):
    gateway = start("--worker-memory-mb", "512", "--cache-mb", "128")
    with gateway.mongo(gateway.create("mongodb")) as client:
        client.t.c.insert_many([{"_id": i, "k": 1, "p": "x" * 100_000} for i in range(300)])
        itself = {"from": "c", "localField": "k", "foreignField": "k", "as": "all"}
        # 9 GB of joined documents, never more than a few of them at once.
        joined = client.t.c.aggregate([{"$lookup": itself}, {"$project": {"n": {"$size": "$all"}}}])
        assert [d["n"] for d in joined] == [300] * 300
    assert crashes(gateway) == 0, gateway.log.read_text()


def test_a_sort_and_a_group_larger_than_memory_are_answered(start):
    gateway = start()
    database = gateway.create("mongodb")
    many, wide = 560_000, "x" * 2000
    with gateway.mongo(database) as client:
        for at in range(0, many, 10_000):
            made = [{"_id": i, "k": i * 7919 % 600_011, "p": wide} for i in range(at, at + 10_000)]
            client.t.c.insert_many(made)
        ordered = client.t.c.aggregate([{"$sort": {"k": 1}}], allowDiskUse=True)
        first = [next(ordered)["k"] for _ in range(1000)]
        # What it wrote is in the process's own directory, and goes with it,
        # except the store that `mongod` keeps there too.
        own = Path(f"/proc/{gateway.worker_pid(database)}/cwd").resolve()
        assert own.is_relative_to(gateway.home)
        assert spilled(own), sorted(own.rglob("*"))
        rest = [d["k"] for d in ordered]
        assert first + rest == sorted(i * 7919 % 600_011 for i in range(many))
        grouped = [{"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}}, {"$count": "n"}]
        assert list(client.t.c.aggregate(grouped, allowDiskUse=True)) == [{"n": many}]
        assert not spilled(own)
    assert crashes(gateway) == 0, gateway.log.read_text()


def test_a_sort_that_would_fill_the_disk_is_refused(start):
    gateway = start("--worker-disk-mb", "256")
    greedy, other = gateway.create("postgresql"), gateway.create("postgresql")
    with gateway.pg(greedy) as client, gateway.pg(other) as beside:
        client.execute("create table t as select g id from generate_series(1, 1000) g")
        # By one file's size, or by what they hold together.
        with pytest.raises((psycopg.errors.InternalError_, psycopg.OperationalError)):
            client.execute(
                "select count(*) from (select a.id, repeat(md5(b.id::text), 12) from t a, t b"
                " order by random()) s"
            )
        assert beside.execute("select 1").fetchone() == (1,)
    with gateway.pg(greedy) as client:
        assert client.execute("select count(*) from t").fetchone() == (1000,)


def test_a_mongodb_operation_that_would_fill_the_disk_is_refused(start):
    gateway = start("--worker-disk-mb", "512")
    with gateway.mongo(gateway.create("mongodb")) as client:
        for at in range(0, 200_000, 5_000):
            made = [
                {"_id": i, "k": i * 7919 % 200_003, "p": os.urandom(2000)}
                for i in range(at, at + 5_000)
            ]
            client.t.c.insert_many(made)
        whole = {"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}}
        greedy = (
            [{"$sort": {"k": 1}}],
            [{"$_internalInhibitOptimization": {}}, whole],
            [{"$setWindowFields": {"output": {"n": {"$sum": 1}}}}],
            [{"$bucketAuto": {"groupBy": "$k", "buckets": 2, "output": {"d": {"$last": "$p"}}}}],
        )
        for pipeline in greedy:
            with pytest.raises(pymongo.errors.OperationFailure) as refused:
                client.t.c.aggregate([*pipeline, {"$skip": 1_000_000}], allowDiskUse=True).to_list()
            assert refused.value.code == 14031, (pipeline, refused.value)
            assert client.t.c.find_one({"_id": 7})["k"] == 7 * 7919 % 200_003
    assert crashes(gateway) == 0, gateway.log.read_text()


def test_an_explain_of_a_collection_larger_than_memory_is_answered(start):
    gateway = start()
    with gateway.mongo(gateway.create("mongodb")) as client:
        many = 450_000
        for at in range(0, many, 10_000):
            made = [
                {"_id": i, "k": i * 7919 % 600_011, "p": "x" * 2500} for i in range(at, at + 10_000)
            ]
            client.t.c.insert_many(made)
        for pipeline in (
            [{"$sort": {"k": 1}}],
            [{"$group": {"_id": "$k", "d": {"$first": "$$ROOT"}}}],
        ):
            command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}, "allowDiskUse": True}
            plan = client.t.command("explain", command, verbosity="executionStats")
            text = str(plan)
            assert f"'totalDocsExamined': {many}" in text and "'usedDisk': True" in text, text
    assert crashes(gateway) == 0, gateway.log.read_text()
