"""Arguments and requests that used to end a command in a panic, or grow the
server without limit, each compared with mongod's own answer (measured 8.2.12,
2026-12-30).

Not compared: the text of an array diff's key that starts with a character of
more than one byte. mongod quotes the key from its second byte, which is not
UTF-8 and pymongo cannot decode; here those bytes read U+FFFD."""

from __future__ import annotations

import contextlib
import datetime
import json
import socket
import struct
from collections.abc import Iterator
from typing import Any

import pytest
from bson import Decimal128, Int64, Regex, decode, encode
from pymongo.errors import OperationFailure

from tests.backlog.conftest import rust_mongo_server
from tests.mongod_live.conftest import same
from tests.mongod_live.server_cost import cost


def _reply(db: Any, cmd: dict[str, Any]) -> Any:
    try:
        reply = db.command(cmd)
    except OperationFailure as e:
        return [e.code, (e.details or {}).get("codeName"), (e.details or {}).get("errmsg")]
    return reply["ok"]


SIZES = [
    float("inf"),
    float("-inf"),
    float("nan"),
    1e308,
    Decimal128("Infinity"),
    Decimal128("-Infinity"),
    Decimal128("1E+400"),
    Decimal128("-1E+400"),
    Decimal128("NaN"),
]


@pytest.mark.parametrize("size", SIZES, ids=repr)
def test_an_oplog_size_that_is_not_a_size(rust_mongo: Any, mongod_rs: Any, size: Any) -> None:
    def run(client: Any) -> Any:
        return [
            _reply(client.admin, {"replSetResizeOplog": 1, "size": size}),
            _reply(
                client.admin, {"replSetResizeOplog": 1, "size": 1000.0, "minRetentionHours": size}
            ),
            _reply(client.admin, {"replSetResizeOplog": 1, "minRetentionHours": 0.0}),
        ]

    same(run(rust_mongo), run(mongod_rs))


DIFFS: list[dict[str, Any]] = [
    {"": 1},
    {"u": 1},
    {"ux": 1},
    {"u0é": 1},
    {"u+1": 7},
    {"u-1": 7},
    {"u 1": 7},
    {"u00": 7},
    {"u" + "0" * 27 + "1": 7},
    {"d1": 1},
    {"s0": 1},
    {"s0": {"u1": 1}},
    {"s0": {"a": True, "u0": 1}},
    {"u5": 5},
    {"u1000": 5},
    {"u1600000": 5},
    {"u2000000": 5},
    {"u100000000": 5},
    {"u4294967295": 5},
    {"u4294967296": 5},
    {"u18446744073709551616": 5},
    {"l": 0},
    {"l": 1},
    {"l": 4},
    {"l": 100000000},
    {"l": -1},
    {"l": Int64(3)},
    {"l": 1.5},
    {"l": "x"},
    {"l": 5, "u3": 1},
    {"l": 5, "u5": 1},
    {"u1": 1, "l": 1},
]


@pytest.mark.parametrize("diff", DIFFS, ids=lambda d: str(d)[:40])
def test_an_array_diff_applied_by_hand(rust_mongo: Any, mongod_rs: Any, diff: Any) -> None:
    """A diff of a few bytes asks for an array of any length."""

    def run(client: Any) -> Any:
        db = client.refused_arguments
        db.c.drop()
        db.c.insert_one({"_id": 1, "sa": [1, 2]})
        entry = {
            "op": "u",
            "ns": "refused_arguments.c",
            "o2": {"_id": 1},
            "o": {"$v": 2, "diff": {"ssa": {"a": True, **diff}}},
        }
        # Not the command's reply when it fails: `applied` and `results` are
        # the RM-688 tests' business.
        reply = _reply(client.admin, {"applyOps": [entry]})
        stored = db.c.find_one()["sa"]
        return [reply, len(stored), stored[:8], stored[-3:]]

    same(run(rust_mongo), run(mongod_rs))


def test_a_diff_key_that_starts_with_a_long_character(rust_mongo: Any) -> None:
    db = rust_mongo.refused_arguments
    for key in ("é0", "éé", "€1", "é"):
        db.c.drop()
        db.c.insert_one({"_id": 1, "sa": [1, 2]})
        entry = {
            "op": "u",
            "ns": "refused_arguments.c",
            "o2": {"_id": 1},
            "o": {"$v": 2, "diff": {"ssa": {"a": True, key: 1}}},
        }
        code, _, message = _reply(rust_mongo.admin, {"applyOps": [entry]})
        assert code == 4770512, message
        assert message.startswith("Expected integer but got "), message
        assert db.c.find_one()["sa"] == [1, 2]


@pytest.fixture(scope="module")
def rust_mongo_direct(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Any]:
    """The server, connected to as `mongod_rs` is: pymongo adds a
    `$readPreference` to every command on a direct connection to a set."""
    with rust_mongo_server(tmp_path_factory.mktemp("logged"), direct=True) as client:
        yield client


@pytest.fixture
def logged(rust_mongo_direct: Any, mongod_rs: Any) -> Iterator[list[Any]]:
    """Both servers, logging every command."""
    clients = [rust_mongo_direct, mongod_rs]
    before = [c.admin.command("profile", 0, slowms=-1) for c in clients]
    yield clients
    for client, was in zip(clients, before, strict=True):
        client.admin.command("profile", 0, slowms=was["slowms"])
        client.admin.command("setParameter", 1, maxLogSizeKB=10)


def _lines(client: Any) -> list[str]:
    return client.admin.command("getLog", "global")["log"]


def _slow(client: Any, cmd: dict[str, Any], ns: str = "refused_arguments.logged") -> Any:
    """What the command's `Slow query` line shows of it, and says it cut."""
    db = client.refused_arguments
    with contextlib.suppress(OperationFailure):
        db.command(cmd)
    line = [x for x in _lines(client) if '"Slow query"' in x and f'"ns":"{ns}"' in x][-1]
    entry = json.loads(line)
    command = {
        k: v
        for k, v in entry["attr"]["command"].items()
        # Each client's own.
        if k not in ("lsid", "$clusterTime")
    }
    return [
        command,
        entry.get("truncated"),
        entry.get("size"),
        len(entry["attr"].get("errMsg", "")),
    ]


FILTERS: dict[str, Any] = {
    "short": {"x": "g" * 9000},
    "last byte that fits": {"x": "g" * 10212},
    "one byte more": {"x": "g" * 10213},
    "long": {"x": "g" * 60000},
    "strings": {"x": {"$in": ["b" * 3000] * 8}},
    "ints": {"x": {"$in": list(range(5000))}},
    "doubles": {"x": {"$in": [i / 4 for i in range(5000)]}},
    "deep": {"$or": [{k: k * 3000} for k in "abcd"]},
    "escaped": {"x": "\n" * 5200},
    "two bytes each": {"x": "é" * 5200},
    "control characters": {"x": "\x01" * 2000},
    "long name": {"k" * 12000: 1},
    "binary": {"p": "q" * 10170, "x": b"abc" * 20},
    "regex": {"p": "q" * 10185, "x": Regex("a*b")},
    "date": {"p": "q" * 10185, "x": datetime.datetime(2024, 1, 1)},
    "decimal": {"p": "q" * 10185, "x": Decimal128("1")},
    "error": {"x": {"$" + "z" * 30000: 1}},
}


@pytest.mark.parametrize("name", FILTERS)
def test_a_long_command_in_the_log(logged: list[Any], name: str) -> None:
    ours, theirs = (_slow(c, {"find": "logged", "filter": FILTERS[name]}) for c in logged)
    # `$clusterTime` and `lsid` are in the size, and as long on both.
    same(ours, theirs)


@pytest.mark.parametrize("kb", [0, 1, 40])
def test_max_log_size(logged: list[Any], kb: int) -> None:
    def run(client: Any) -> Any:
        was = client.admin.command("setParameter", 1, maxLogSizeKB=kb)["was"]
        now = client.admin.command("getParameter", 1, maxLogSizeKB=1)["maxLogSizeKB"]
        return [was, now, _slow(client, {"find": "logged", "filter": {"x": "h" * 30000}})]

    same(run(logged[0]), run(logged[1]))


@pytest.mark.parametrize("value", [-1, 1.5, True, "5", None, 2147483647, 2147483648, -0.5])
def test_set_max_log_size(logged: list[Any], value: Any) -> None:
    def run(client: Any) -> Any:
        reply = _reply(client.admin, {"setParameter": 1, "maxLogSizeKB": value})
        return [reply, client.admin.command("getParameter", 1, maxLogSizeKB=1)["maxLogSizeKB"]]

    same(run(logged[0]), run(logged[1]))


def test_the_log_keeps_a_megabyte(logged: list[Any]) -> None:
    """Lines were kept by number alone, whatever their size."""
    for client in logged:
        client.admin.command("setParameter", 1, maxLogSizeKB=0)
        db = client.refused_arguments
        for size, most in ((20000, 60), (400000, 5), (3000000, 3)):
            for _ in range(most):
                db.command({"find": "logged", "filter": {"x": "v" * size}})
            sizes = [len(line) for line in _lines(client)]
            kept = sum(1 for n in sizes if n > size)
            # 1 MiB of lines, and at least two. Every line counts, those the
            # server logs of its own between ours too.
            held = sum(sizes)
            assert kept >= 2, (client, size, kept)
            assert held <= 1 << 20 or len(sizes) == 2, (client, size, sizes)
            # Ours keeps every line that fits. mongod now and then drops one
            # more than it has to: 48 lines of 21,144 bytes where 49 fit, in
            # 4,632 of 34,305 rounds against it alone (8.2.11, 2026-12-30).
            spare = 1 if client is logged[0] else 2
            assert held + spare * max(sizes) > 1 << 20, (client, size, sizes)


def test_drops_of_names_that_never_were(rust_mongo: Any) -> None:
    """Each `drop` of a name kept the name for as long as the server ran."""

    def resident() -> int:
        return rust_mongo.admin.command("serverStatus")["mem"]["resident"]

    db = rust_mongo.refused_arguments
    before = resident()
    for i in range(150):
        # 1 MB of name each.
        _reply(db, {"dropIndexes": f"{i}" + "n" * 1_000_000, "index": "*"})
        _reply(db, {"drop": f"{i}" + "n" * 1_000_000})
    assert resident() - before < 150


def test_top_of_names_that_never_were(rust_mongo: Any, mongod: Any) -> None:
    """Which commands leave a record of a collection that does not exist."""

    def run(client: Any) -> Any:
        db = client.refused_arguments
        for cmd in (
            {"find": "never_find"},
            {"drop": "never_drop"},
            {"dropIndexes": "never_dropIndexes", "index": "*"},
            {"collMod": "never_collMod"},
            {"listIndexes": "never_listIndexes"},
        ):
            _reply(db, cmd)
        return sorted(k for k in client.admin.command("top")["totals"] if ".never_" in k)

    same(run(rust_mongo), run(mongod))


@pytest.mark.parametrize("n", [100_000, 963_000, 964_000, 2_000_000, 3_800_000, 3_850_000])
def test_an_error_longer_than_a_message(rust_mongo_direct: Any, mongod_rs: Any, n: int) -> None:
    """A date string's error names each character it could not read, 34 bytes
    for one: 16 MB made a reply of 540 MB, and the connection was lost."""

    def run(client: Any) -> Any:
        stage = {"$project": {"x": {"$toDate": "\x01" * n}}}
        code, name, message = _reply(
            client.refused_arguments,
            {"aggregate": 1, "pipeline": [{"$documents": [{"a": 1}]}, stage], "cursor": {}},
        )
        return [code, name, len(message), message[:200], message[-60:]]

    same(run(rust_mongo_direct), run(mongod_rs))


LEGACY = [
    *(
        ("t.$cmd", {name: 1})
        for name in [
            *("hello", "isMaster", "ismaster", "buildInfo", "buildinfo", "Hello", "ISMASTER"),
            *("ping", "find", "insert", "saslStart", "saslContinue", "authenticate"),
            *("listDatabases", "explain", 'a\n"b'),
        ]
    ),
    ("t.$cmd", {}),
    ("t.$cmd", {"$query": {"hello": 1}}),
    ("t.$cmd", {"hello": 1, "$db": "a"}),
    ("t.$cmd", {"ping": 1, "$db": "a"}),
    ("t.$cmd", {"explain": {"hello": 1}}),
    *(
        (ns, {"hello": 1})
        for ns in ("t.c", "t.cmd", "x.y.$cmd", "$cmd", ".$cmd", "", "admin.$cmd.sys.inprog")
    ),
]


@pytest.mark.parametrize(("ns", "query"), LEGACY, ids=repr)
def test_a_legacy_query(
    rust_mongo_direct: Any, mongod_rs: Any, ns: str, query: dict[str, Any]
) -> None:
    """Only a driver's handshake runs as an OP_QUERY: any command did here."""

    def run(client: Any) -> Any:
        out = []
        with socket.create_connection(client.address, 10) as s:
            for q in (query, {"hello": 1}):
                name = ns if q is query else "t.$cmd"
                body = struct.pack("<i", 0) + name.encode() + b"\0" + struct.pack("<ii", 0, -1)
                body += encode(q)
                s.sendall(struct.pack("<iiii", 16 + len(body), 1, 0, 2004) + body)
                with s.makefile("rb") as f:
                    size, _, _, op = struct.unpack("<iiii", f.read(16))
                    flags = struct.unpack("<i", f.read(4))[0]
                    reply = decode(f.read(size - 20)[16:])
                kept = ("$err", "ok", "code", "codeName", "errmsg", "isWritablePrimary")
                error = not reply.get("ok")
                shown = [k for k in reply if error or k in kept]
                out.append([op, flags, shown, *(reply.get(k) for k in kept)])
        return out

    same(run(rust_mongo_direct), run(mongod_rs))


@pytest.mark.parametrize("shape", ["series", "fields"])
def test_a_time_series_insert_costs_in_step_with_its_length(rust_mongo: Any, shape: str) -> None:
    """Four times the series, or the fields, took sixteen times as long."""
    db = rust_mongo.refused_arguments
    when = datetime.datetime(2024, 1, 1)

    def insert(n: int) -> float:
        db.drop_collection("ts")
        db.create_collection("ts", timeseries={"timeField": "t", "metaField": "m"})
        if shape == "series":
            docs = [{"t": when, "m": i} for i in range(n)]
        else:
            docs = [{"t": when, "m": 1, **{f"f{i}": 1 for i in range(n)}}]
        took = cost(rust_mongo, lambda: db.ts.insert_many(docs), runs=1).cpu
        assert db.ts.count_documents({}) == len(docs)
        return took

    small, large = (3000, 12000) if shape == "series" else (10000, 40000)
    few = min(insert(small) for _ in range(2))
    assert insert(large) < 9 * few + 0.5
