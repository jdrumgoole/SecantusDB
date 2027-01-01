"""What a command makes of its options, and in which order: every field's type
and value in the order sent, then the options every command takes, then the
namespace, then the run, each compared with mongod (measured 8.2.12,
2027-01-01).

The commands are sent as raw ``OP_MSG``, since pymongo replaces or drops some
of these fields. mongod lists the types a field could have had in an order of
its own per build, so that order is not compared."""

from __future__ import annotations

import contextlib
import itertools
import re
import socket
import struct
from collections.abc import Callable, Iterator
from typing import Any

import pytest
from bson import Binary, Code, Decimal128, Int64, Regex, Timestamp, decode, encode

from tests.mongod_live.conftest import same

Send = Callable[..., Any]

UUID = Binary(b"1" * 16, 4)
INDEX = [{"key": {"a": 1}, "name": "i"}]
COUNTING = {
    "map": Code("function(){emit(this.a,1);}"),
    "reduce": Code("function(k,values){return values.length;}"),
}


def _read(sock: socket.socket, size: int) -> bytes:
    data = b""
    while len(data) < size:
        part = sock.recv(size - len(data))
        assert part, "the server closed the connection"
        data += part
    return data


def _sorted_types(message: str) -> str:
    return re.sub(
        r"types '\[(.*?)\]'",
        lambda m: f"types {sorted(m[1].split(', '))}",
        message,
    )


@contextlib.contextmanager
def _raw(client: Any) -> Iterator[Send]:
    numbers = itertools.count(1)
    with socket.create_connection(client.address) as sock:

        def send(command: dict[str, Any], db: str = "opts") -> Any:
            body = b"\0" * 5 + encode({**command, "$db": db})
            sock.sendall(struct.pack("<iiii", 16 + len(body), next(numbers), 0, 2013) + body)
            size = struct.unpack("<iiii", _read(sock, 16))[0]
            reply = decode(_read(sock, size - 16)[5:])
            if not reply.get("ok"):
                return [reply["code"], reply["codeName"], _sorted_types(reply["errmsg"])]
            return {k: v for k, v in reply.items() if k not in ("$clusterTime", "operationTime")}

        yield send


def _code_only(reply: Any) -> Any:
    return reply if isinstance(reply, list) else "ok"


@contextlib.contextmanager
def _collections(client: Any) -> Iterator[Send]:
    client.drop_database("opts")
    db = client.opts
    db.c.insert_many([{"_id": i, "a": i % 3} for i in range(7)])
    db.command("create", "v", viewOn="c", pipeline=[])
    db.command("create", "ts", timeseries={"timeField": "t"})
    try:
        with _raw(client) as send:
            yield send
    finally:
        client.drop_database("opts")


def _compare(
    ours: Any, theirs: Any, commands: list[Any], shown: Callable[[Any], Any] = _code_only
) -> None:
    def run(client: Any) -> list[Any]:
        with _collections(client) as send:
            return [
                (repr(c), shown(send(*c) if isinstance(c, tuple) else send(c))) for c in commands
            ]

    same(run(ours), run(theirs))


X = Regex("x")

# Two fields of each command that take no regular expression.
PAIRS: dict[str, tuple[Any, str, str]] = {
    "aggregate": ("c", "pipeline", "cursor"),
    "collMod": ("c", "validator", "index"),
    "collStats": ("c", "scale", "verbose"),
    "count": ("c", "query", "skip"),
    "create": ("new", "size", "viewOn"),
    "createIndexes": ("c", "indexes", "commitQuorum"),
    "delete": ("c", "deletes", "ordered"),
    "distinct": ("c", "key", "query"),
    "find": ("c", "filter", "limit"),
    "findAndModify": ("c", "query", "remove"),
    "getMore": (Int64(3), "collection", "batchSize"),
    "insert": ("c", "documents", "ordered"),
    "mapReduce": ("c", "map", "out"),
    "renameCollection": ("opts.c", "to", "dropTarget"),
    "update": ("c", "updates", "ordered"),
}


@pytest.mark.parametrize("command", PAIRS)
def test_the_first_bad_field_sent_is_the_one_reported(
    rust_mongo: Any, mongod_rs: Any, command: str
) -> None:
    argument, one, other = PAIRS[command]
    bad: list[dict[str, Any]] = [
        {one: X, other: X},
        {other: X, one: X},
        {one: X, "nons": 1},
        {"nons": 1, one: X},
        {other: X},
        {other: X, "maxTimeMS": -1},
        {"maxTimeMS": -1, other: X},
    ]
    _compare(rust_mongo, mongod_rs, [({command: argument, **f}, "admin") for f in bad])


@pytest.mark.parametrize(
    ("command", "fields"),
    [
        ("find", {"limit": -1}),
        ("find", {"filter": 1}),
        ("count", {"query": 1}),
        ("aggregate", {"pipeline": 1}),
        ("insert", {"documents": []}),
        ("insert", {"documents": 1}),
        ("delete", {"deletes": [{"q": {}, "limit": 9}]}),
        ("distinct", {"key": 1}),
        ("compact", {"force": 1}),
        ("createIndexes", {"indexes": [1]}),
        ("collMod", {"validator": 1}),
        ("planCacheClear", {"query": 1}),
        ("validate", {"full": True}),
        ("mapReduce", {"map": 1}),
        ("dropIndexes", {"index": "x"}),
    ],
)
@pytest.mark.parametrize("name", [1, "", UUID], ids=["number", "empty", "uuid"])
def test_a_bad_name_is_looked_at_after_the_fields(
    rust_mongo: Any, mongod_rs: Any, command: str, fields: dict[str, Any], name: Any
) -> None:
    cases = [{command: name, **fields, **extra} for extra in ({}, {"apiVersion": "2"})]
    cases.append({command: name, **fields, "help": True})
    _compare(rust_mongo, mongod_rs, cases, shown=lambda r: r)


QUORUMS = [
    0,
    1,
    2,
    -1,
    99,
    1.0,
    1.5,
    -0.5,
    50.9,
    float("nan"),
    float("inf"),
    Int64(1),
    Decimal128("1"),
    "majority",
    "votingMembers",
    "nope",
    "",
    None,
    True,
    {"w": 1},
]


@pytest.mark.parametrize("quorum", QUORUMS, ids=repr)
def test_an_index_builds_commit_quorum(rust_mongo: Any, mongod_rs: Any, quorum: Any) -> None:
    asked = {"commitQuorum": quorum}
    _compare(
        rust_mongo,
        mongod_rs,
        [
            {"createIndexes": "c", "indexes": INDEX, **asked},
            {"createIndexes": "c", "indexes": INDEX, **asked},
            {"createIndexes": "new", "indexes": INDEX, **asked},
            {"listCollections": 1, "nameOnly": True, "filter": {"name": "new"}},
            {"createIndexes": "c", "indexes": [], **asked},
            {"createIndexes": "c", "indexes": [{"key": {"a": 1}}], **asked},
            {"createIndexes": "v", "indexes": INDEX, **asked},
            {"createIndexes": "c", **asked, "nons": 1},
        ],
        shown=lambda r: r,
    )


def test_a_commit_quorum_where_there_is_none(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> list[Any]:
        try:
            with _raw(client) as send:
                return [
                    send({"createIndexes": "opts", "indexes": INDEX, **asked}, "local")
                    for asked in ({}, {"commitQuorum": 1}, {"commitQuorum": None})
                ]
        finally:
            client.local.drop_collection("opts")

    same(run(rust_mongo), run(mongod_rs))


OUTS = [
    1,
    None,
    {},
    {"inline": 0},
    {"inline": 1.5},
    {"inline": 1, "db": "x"},
    {"replace": 1},
    {"merge": "x", "nope": 1},
    {"nope": 1, "merge": 1},
    {"merge": "x", "db": 1},
    {"merge": "x", "db": ""},
    {"merge": "x", "db": "config"},
    {"merge": "x", "sharded": False},
    {"merge": "x", "sharded": True},
    {"replace": "x", "sharded": True},
    {"replace": "x", "nonAtomic": False},
    {"replace": ""},
]


def test_what_map_reduce_refuses(rust_mongo: Any, mongod_rs: Any) -> None:
    inline = {"out": {"inline": 1}}
    commands: list[Any] = [{"mapReduce": "c", **COUNTING, "out": out} for out in OUTS]
    commands += [
        {"mapReduce": "c", **COUNTING, **inline, **f}
        for f in (
            {"limit": 0},
            {"limit": "x"},
            {"sort": {}},
            {"sort": {"a": 9}},
            {"query": {"$nope": 1}},
            {"query": 1},
            {"scope": 1},
            {"finalize": 1},
            {"collation": {"locale": "nope"}},
            {"verbose": 1},
            {"nons": 1},
            {"readConcern": {"level": "majority"}},
        )
    ]
    commands += [
        {"mapReduce": "c"},
        {"mapReduce": "c", "map": None, **inline},
        {"mapReduce": "c", "map": Code("function(){}", {}), **inline},
        {"mapReduce": "c", "map": "x", **inline},
        {"mapReduce": "v", **COUNTING, **inline},
        {"mapReduce": "ts", **COUNTING, **inline},
        ({"mapReduce": "c", **COUNTING, "out": "x"}, "admin"),
    ]
    _compare(rust_mongo, mongod_rs, commands)


def test_map_reduce_reads_what_its_query_sort_and_limit_select(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """The counting shape is answered without JavaScript, and used to count
    every document whatever these said."""
    narrowed: list[dict[str, Any]] = [
        {},
        {"query": {"a": 1}},
        {"query": {"a": 9}},
        {"limit": 1},
        {"limit": 2},
        {"sort": {"a": -1, "_id": 1}, "limit": 2},
        {"query": {"_id": {"$gt": 2}}, "sort": {"_id": -1}, "limit": 3},
    ]

    def ordered(reply: Any) -> Any:
        # mongod's results come in no order.
        return sorted(
            ((type(r["_id"]).__name__, r["_id"], r["value"]) for r in reply["results"]),
        )

    _compare(
        rust_mongo,
        mongod_rs,
        [{"mapReduce": "c", **COUNTING, "out": {"inline": 1}, **n} for n in narrowed],
        shown=ordered,
    )


def test_a_collection_uuid_has_to_be_the_collections(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> list[Any]:
        with _collections(client) as send:
            listed = send({"listCollections": 1, "filter": {"name": "c"}})
            right = Binary(listed["cursor"]["firstBatch"][0]["info"]["uuid"], 4)
            out: list[Any] = []
            for uuid in (right, UUID, Binary(b"1", 4), Binary(b"1" * 16, 3), 1, None):
                for coll in ("c", "v", "ts", "missing"):
                    for command in (
                        {"find": coll},
                        {"aggregate": coll, "pipeline": [], "cursor": {}},
                        {"insert": coll, "documents": [{"_id": 99, "t": 1}]},
                        {"delete": coll, "deletes": [{"q": {"_id": 99}, "limit": 1}]},
                        {"update": coll, "updates": [{"q": {"_id": 99}, "u": {"$set": {"a": 1}}}]},
                        {"collMod": coll},
                        {"dropIndexes": coll, "index": "i"},
                        {"explain": {"find": coll}},
                    ):
                        inner = command.get("explain")
                        if isinstance(inner, dict):
                            command = {"explain": {**inner, "collectionUUID": uuid}}
                        else:
                            command = {**command, "collectionUUID": uuid}
                        out.append((list(command)[0], coll, _code_only(send(command))))
            return out

    same(run(rust_mongo), run(mongod_rs))


def test_a_collection_named_by_its_uuid(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> list[Any]:
        with _collections(client) as send:
            listed = send({"listCollections": 1, "filter": {"name": "c"}})
            right = Binary(listed["cursor"]["firstBatch"][0]["info"]["uuid"], 4)
            out: list[Any] = []
            for uuid in (right, UUID, Binary(b"1", 4), Binary(b"1" * 16, 3)):
                for command in (
                    {"find": uuid, "filter": {"a": 1}},
                    {"count": uuid},
                    {"distinct": uuid, "key": "a"},
                    {"listIndexes": uuid},
                    {"aggregate": uuid, "pipeline": [], "cursor": {}},
                    {"validate": uuid},
                    {"create": uuid},
                ):
                    out.append(send(command))
                out.append(_code_only(send({"explain": {"find": uuid}})))
                out.append(_code_only(send({"explain": {"distinct": uuid, "key": "a"}})))
                out.append(_code_only(send({"explain": {"count": uuid}})))
            return out

    same(run(rust_mongo), run(mongod_rs))


def test_sample_id_is_refused_where_it_is_read(rust_mongo: Any, mongod_rs: Any) -> None:
    commands: list[Any] = []
    for coll in ("c", "v", "ts", "missing"):
        for command in (
            {"find": coll},
            {"count": coll},
            {"distinct": coll, "key": "a"},
            {"aggregate": coll, "pipeline": [], "cursor": {}},
            {"aggregate": coll, "pipeline": [{"$nope": 1}], "cursor": {}},
            {"findAndModify": coll, "remove": True},
            {"findAndModify": coll, "remove": True, "new": True},
        ):
            commands += [{**command, "sampleId": s} for s in (UUID, 1)]
    for inner in ({"find": "c"}, {"count": "c"}, {"distinct": "c", "key": "a"}):
        commands.append({"explain": {**inner, "sampleId": UUID}})
    _compare(rust_mongo, mongod_rs, commands)


def test_help_for_a_command(rust_mongo: Any, mongod_rs: Any) -> None:
    commands: list[Any] = [
        ({command: argument, "help": value}, db)
        for command, argument in (
            ("find", "c"),
            ("ping", 1),
            ("insert", "c"),
            ("compact", 1),
            ("validate", ""),
            ("fsync", 1),
            ("nosuch", 1),
        )
        for value in (True, False, 1)
        for db in ("opts", "admin")
    ]
    commands.append({"explain": {"find": "c", "help": True}})
    _compare(rust_mongo, mongod_rs, commands)


def test_the_values_of_a_few_more_fields(rust_mongo: Any, mongod_rs: Any) -> None:
    commands: list[Any] = [
        {"collStats": name, "scale": scale}
        for name in ("c", "")
        for scale in (0, -1, 0.5, 1.5, None, "x")
    ]
    commands += [{"collStats": "c", "verbose": v} for v in (True, False, None, 1)]
    for lock in ("x", {}, 0, None, 1, Decimal128("1")):
        commands += [({"fsync": 1, "lock": lock}, "admin"), ({"fsyncUnlock": 1}, "admin")]
    commands += [
        ({"renameCollection": "opts.c", **f}, "admin")
        for f in (
            {"dropTarget": None, "to": "opts.d"},
            {"dropTarget": Binary(b"1", 4), "to": "opts.d"},
            {"stayTemp": 1},
            {"to": 1},
        )
    ]
    commands += [
        {"distinct": "c", **f}
        for f in (
            {"hint": 3, "query": 1},
            {"rawData": True, "key": 1},
            {"rawData": True, "nons": 1},
            {"key": None},
        )
    ]
    _compare(rust_mongo, mongod_rs, commands)


def test_what_is_listed_of_a_missing_and_a_time_series_collection(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    def run(client: Any) -> list[Any]:
        with _collections(client) as send:
            listed = send({"listCollections": 1, "filter": {"name": "ts"}})
            return [sorted(send({"collStats": "missing"})), listed]

    same(run(rust_mongo), run(mongod_rs))


def test_the_name_of_an_internal_session(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> list[Any]:
        with _collections(client) as send:
            out = []
            for number, lsid in enumerate(
                (
                    {"id": UUID, "txnNumber": Int64(5), "txnUUID": UUID},
                    {"id": Binary(b"2" * 16, 4), "txnUUID": UUID},
                )
            ):
                base = {"find": "c", "lsid": lsid, "autocommit": False}
                out.append(send({**base, "txnNumber": Int64(3 + number)}))
                started = send({**base, "txnNumber": Int64(3), "startTransaction": True})
                out.append(_code_only(started))
                out.append(send({**base, "txnNumber": Int64(1)}))
                abort = {"abortTransaction": 1, "lsid": lsid, "autocommit": False}
                out.append(send({**abort, "txnNumber": Int64(3)}, "admin"))
            return out

    same(run(rust_mongo), run(mongod_rs))


def test_a_read_concern_is_refused_by_the_check_mongod_makes_first(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """A level, an ``afterClusterTime`` and an ``atClusterTime`` that do not go
    together, each good, null, too old or too new: which one mongod names."""
    times = [None, Timestamp(0, 0), Timestamp(1, 1), Timestamp(4000000000, 1), 5]
    levels = [None, "local", "available", "majority", "linearizable", "snapshot", "x"]
    commands = [{"find": "c"}, {"count": "c"}, {"ping": 1}, {"insert": "c", "documents": []}]
    db = "read_concern_order"

    def answers(client: Any) -> list[Any]:
        client[db].c.insert_one({"_id": 1})
        found = []
        with _raw(client) as send:
            for level, after, at in itertools.product(levels, times, times):
                concern = {
                    k: v
                    for k, v in (
                        ("level", level),
                        ("afterClusterTime", after),
                        ("atClusterTime", at),
                    )
                    if v is not None
                }
                for command in commands:
                    reply = send({**command, "readConcern": concern}, db)
                    if isinstance(reply, list):
                        reply = [*reply[:2], re.sub(r"Timestamp\(\d+, \d+\)", "T", reply[2])]
                    else:
                        reply = "ok"
                    found.append((command, concern, reply))
        return found

    try:
        same(answers(rust_mongo), answers(mongod_rs))
    finally:
        for client in (rust_mongo, mongod_rs):
            client.drop_database(db)
