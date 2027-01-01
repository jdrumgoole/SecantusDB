"""`serverStatus` sections counted from what the server does: the sorts of
index builds, the profiler's writes, and the bytes of the wire, against
mongod."""

from __future__ import annotations

import socket
import struct
import time
import zlib

import bson
import pymongo
import pytest

from tests.mongod_live.conftest import same


def section(client, name: str) -> dict:
    return dict(client.admin.command("serverStatus").get(name, {}))


def moved(before: dict, after: dict) -> dict:
    """What changed among a section's own numbers."""
    return {
        k: after[k] - before.get(k, 0)
        for k in after
        if not isinstance(after[k], dict) and after[k] != before.get(k, 0)
    }


def over(client, name: str, act) -> tuple:
    before = section(client, name)
    try:
        act()
        code = None
    except pymongo.errors.OperationFailure as e:
        code = e.code
    return code, moved(before, section(client, name))


VALUES = [0, 1, 64, -1, 1.5, 2**31, 2**40, "a", "", "é", None, True, {"a": 1}, [1, 2], []]


@pytest.mark.parametrize("value", VALUES, ids=repr)
def test_the_key_bytes_an_index_build_sorts(rust_mongo, mongod, value):
    def answer(client):
        t = client.status_key
        t.c.drop()
        t.c.insert_one({"_id": 1, "n": value})
        return over(client, "indexBulkBuilder", lambda: t.c.create_index("n"))

    same(answer(rust_mongo), answer(mongod))


def index_builds(client) -> dict:
    t = client.status_builds
    t.c.drop()
    t.c.insert_many(
        {"_id": i, "n": i, "s": "x" * 100, "m": i % 7, "arr": [i, i + 1], "g": [i % 90, i % 45]}
        for i in range(500)
    )
    t.stops.drop()
    t.stops.insert_many([{"n": 1}, {"n": [1]}])
    t.empty.drop()
    t.create_collection("empty")

    def build(name, *indexes):
        return over(
            client,
            "indexBulkBuilder",
            lambda: t.command("createIndexes", name, indexes=list(indexes)),
        )

    def index(name, key, **options):
        return {"name": name, "key": key, **options}

    return {
        "plain": build("c", index("n", {"n": 1})),
        "again": build("c", index("n", {"n": 1})),
        "compound": build("c", index("mn", {"m": 1, "n": -1})),
        "unique": build("c", index("u", {"n": -1}, unique=True)),
        "duplicates": build("c", index("dup", {"m": 1}, unique=True)),
        "multikey": build("c", index("arr", {"arr": 1})),
        "partial": build("c", index("p", {"s": 1}, partialFilterExpression={"n": {"$lt": 10}})),
        "sparse": build("c", index("zz", {"zz": 1}, sparse=True)),
        "hashed": build("c", index("h", {"n": "hashed"})),
        "2dsphere": build("c", index("gs", {"g": "2dsphere"})),
        "2d": build("c", index("g2", {"g": "2d"})),
        "wildcard": build("c", index("w", {"$**": 1}, wildcardProjection={"m": 1})),
        "two": build("c", index("a", {"n": 1, "m": 1}), index("b", {"n": 1, "s": 1})),
        "stopped": build("stops", index("a", {"_id": 1, "n": 1}), index("b", {"n": "hashed"})),
        "empty": build("empty", index("n", {"n": 1})),
        "missing": build("missing_" + str(time.time_ns()), index("n", {"n": 1})),
        "fields": list(section(client, "indexBulkBuilder")),
    }


def test_what_index_builds_sort(rust_mongo, mongod):
    same(index_builds(rust_mongo), index_builds(mongod))


def test_an_index_build_that_spills(rust_mongo, mongod):
    """Past `maxIndexBuildMemoryUsageMegabytes` both write the same number of
    runs, to one file. mongod compresses its runs and this server does not,
    so what they take on disk is each server's own."""

    def answer(client):
        t = client.status_spill
        t.c.drop()
        for start in range(0, 60000, 10000):
            t.c.insert_many(
                [
                    {"_id": i, "s": f"{(i * 7919) % 60000:01000d}"}
                    for i in range(start, start + 10000)
                ]
            )
        was = client.admin.command("getParameter", 1, maxIndexBuildMemoryUsageMegabytes=1)[
            "maxIndexBuildMemoryUsageMegabytes"
        ]
        client.admin.command("setParameter", 1, maxIndexBuildMemoryUsageMegabytes=50)
        try:
            code, got = over(client, "indexBulkBuilder", lambda: t.c.create_index("s"))
        finally:
            client.admin.command("setParameter", 1, maxIndexBuildMemoryUsageMegabytes=was)
            client.drop_database("status_spill")
        assert got.pop("bytesSpilled") > 0
        assert got.pop("bytesSpilledUncompressed") >= got["bytesSorted"]
        return code, got

    same(answer(rust_mongo), answer(mongod))


def test_the_profilers_writes(rust_mongo, mongod):
    def answer(client):
        t = client.status_profile
        t.c.insert_one({"a": 1})
        t.command("profile", 2)
        try:
            on = over(client, "profiler", lambda: [t.c.find_one() for _ in range(3)])
        finally:
            t.command("profile", 0)
        off = over(client, "profiler", t.c.find_one)
        return on, off, list(section(client, "profiler"))

    same(answer(rust_mongo), answer(mongod))


def test_the_bytes_of_the_wire(rust_mongo, mongod):
    """A message counts as `bytesIn` decompressed and as `physicalBytesIn` as
    it came; one that cannot be decompressed is only the second; one whose
    body never comes is neither."""
    body = b"\0" * 5 + bson.encode({"ping": 1, "$db": "admin"})
    packed = zlib.compress(body)

    def compressed(data: bytes, size: int) -> bytes:
        inner = struct.pack("<iiB", 2013, size, 2) + data
        return struct.pack("<iiii", 16 + len(inner), 1, 0, 2012) + inner

    plain = struct.pack("<iiii", 16 + len(body), 1, 0, 2013) + body
    messages = {
        "header only": struct.pack("<iiii", 500, 1, 0, 2013),
        "plain": plain,
        "compressed": compressed(packed, len(body)),
        "not zlib": compressed(b"junkjunk", len(body)),
        "wrong size": compressed(packed, len(body) + 5),
        "unknown opcode": struct.pack("<iiii", 20, 1, 0, 9999) + b"abcd",
    }
    fields = ("bytesIn", "physicalBytesIn", "numRequests")

    def read(client) -> tuple:
        net = section(client, "network")
        return tuple(net[f] for f in fields)

    def answer(client):
        host, port = client.address
        # Its own monitor sends nothing meanwhile. Another client's can, which
        # only adds to a count, so each is the least of three.
        quiet = pymongo.MongoClient(
            host, port, directConnection=True, heartbeatFrequencyMS=10**6, retryReads=False
        )
        quiet.admin.command("ping")
        time.sleep(1)
        read(quiet)

        def least(act) -> list[int]:
            runs = []
            for _ in range(3):
                before = read(quiet)
                act()
                after = read(quiet)
                runs.append([b - a for a, b in zip(before, after, strict=True)])
            return [min(column) for column in zip(*runs, strict=True)]

        def send(message: bytes) -> None:
            with socket.create_connection((host, port)) as s:
                s.sendall(message)
                time.sleep(0.3)
            time.sleep(0.2)

        own = least(lambda: None)
        out = {
            name: [n - o for n, o in zip(least(lambda m=message: send(m)), own, strict=True)]
            for name, message in messages.items()
        }
        quiet.close()
        return out

    ours = answer(rust_mongo)
    same(ours, answer(mongod))
    assert ours["compressed"][0] == len(plain)
    assert ours["compressed"][1] == len(messages["compressed"])


def test_a_compressed_replys_bytes(rust_mongo):
    """A reply's two counts differ by what compressing it saved."""
    host, port = rust_mongo.address
    rust_mongo.status_wire.c.drop()
    rust_mongo.status_wire.c.insert_one({"_id": 1, "a": "x" * 100_000})
    client = pymongo.MongoClient(
        host, port, directConnection=True, heartbeatFrequencyMS=10**6, compressors="zlib"
    )
    before = section(rust_mongo, "network")
    client.status_wire.c.find_one()
    after = section(rust_mongo, "network")
    client.close()
    logical = after["bytesOut"] - before["bytesOut"]
    physical = after["physicalBytesOut"] - before["physicalBytesOut"]
    assert logical - physical > 95_000, (logical, physical)
