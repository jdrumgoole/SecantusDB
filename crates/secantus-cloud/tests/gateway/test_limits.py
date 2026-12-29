"""One database that asks for more than its share gets an error, and nobody else does."""

import psycopg
import pymongo.errors
import pytest


def crashes(gateway) -> int:
    return gateway.stats()["crashes"]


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


def test_an_operation_without_memory_is_refused_and_the_others_go_on(start):
    gateway = start("--worker-memory-mb", "512", "--cache-mb", "128")
    with gateway.mongo(gateway.create("mongodb")) as client:
        client.t.c.insert_many([{"_id": i, "p": "x" * 100_000} for i in range(900)])
        # Ten of the same collection at once.
        ten = [{"$unionWith": "c"}] * 9
        with pytest.raises(pymongo.errors.OperationFailure) as refused:
            list(client.t.c.aggregate([*ten, {"$group": {"_id": "$_id", "all": {"$push": "$p"}}}]))
        assert refused.value.code == 146
        assert client.t.c.count_documents({}) == 900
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
