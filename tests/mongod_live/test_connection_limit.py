"""`--maxConns`, stopping with clients that do not read, `maxTimeMS` over a
nested `$lookup`'s explain, and `--repair` of a damaged `_id` index, against
mongod 8.2 (measured on 8.2.12, 2026-12-30; #1743, #3069, #2921).
"""

from __future__ import annotations

import os
import socket
import struct
import subprocess
import time
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

import bson
import pymongo
import pytest

from tests.backlog.conftest import RS_BINARY, mongo_answer
from tests.mongod_live.conftest import same
from tests.mongod_reference import MONGOD
from tests.server_pipes import drain, watch_server


def _binaries() -> tuple[str, str]:
    assert MONGOD, "no mongod on PATH: the reference server is required"
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    return str(RS_BINARY), MONGOD


def _port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


@contextmanager
def _server(binary: str, where: Path, *extra: str) -> Iterator[tuple[Any, pymongo.MongoClient]]:
    """`binary` on a store under `where`, and a client of one connection."""
    where.mkdir(parents=True, exist_ok=True)
    port = _port()
    proc = subprocess.Popen(
        [binary, "--port", str(port), "--dbpath", str(where), "--nounixsocket", *extra],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    watch_server(proc, None)
    # Unread, 64 KiB of log fills the pipe and the server blocks on its next
    # line: a mongod's start and stop alone write 54 KB.
    drain(proc)
    client: pymongo.MongoClient = pymongo.MongoClient(
        port=port, directConnection=True, serverSelectionTimeoutMS=30_000
    )
    try:
        client.admin.command("ping")
        yield proc, client
    finally:
        client.close()
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=120)


def _op_msg(command: dict[str, Any]) -> bytes:
    body = bson.encode(command)
    return struct.pack("<iiiiI", 21 + len(body), 1, 0, 2013, 0) + b"\0" + body


def _greeted(sock: socket.socket) -> str:
    """Whether the server answers `hello` on `sock` or has closed it."""
    try:
        sock.settimeout(20)
        sock.sendall(_op_msg({"hello": 1, "$db": "admin"}))
        return "answered" if sock.recv(4) else "closed"
    except (ConnectionResetError, BrokenPipeError):
        return "closed"


@pytest.mark.parametrize("value", ["4", "0", "x", "1.5", "99999999999", ""])
def test_a_bad_limit_is_refused_in_mongods_words(value: str, tmp_path: Path) -> None:
    answers = []
    for name, binary in zip(("ours", "theirs"), _binaries(), strict=True):
        ran = subprocess.run(
            [binary, "--port", str(_port()), "--dbpath", str(tmp_path / name), "--maxConns", value],
            capture_output=True,
            text=True,
            timeout=60,
        )
        said = (ran.stdout + ran.stderr).replace("secantusd-mdb: ", "").splitlines()
        answers.append((ran.returncode, [line for line in said if "maxConns" in line]))
    same(answers[0], answers[1])
    assert answers[0][1], "neither server named the option"


@pytest.mark.parametrize("value", ["5", "100", "-1", "2000000", None])
def test_the_limit_is_what_may_be_open(value: str | None, tmp_path: Path) -> None:
    """Current and available together are the limit; without one, or with a
    negative or too large one, both servers read this machine's allowance."""
    answers = []
    for name, binary in zip(("ours", "theirs"), _binaries(), strict=True):
        extra = [] if value is None else ["--maxConns", value]
        with _server(binary, tmp_path / name, *extra) as (_, client):
            c = client.admin.command("serverStatus")["connections"]
            net = client.admin.command("getCmdLineOpts")["parsed"]["net"]
            limit = c["current"] + c["available"]
            given = net.get("maxIncomingConnections")
            answers.append((limit, type(c["available"]).__name__, c["rejected"], given))
    same(answers[0], answers[1])


def test_a_connection_over_the_limit_is_closed_and_counted(tmp_path: Path) -> None:
    answers = []
    for name, binary in zip(("ours", "theirs"), _binaries(), strict=True):
        with _server(binary, tmp_path / name, "--maxConns", "10") as (_, client):
            port = client.address[1]
            client.close()
            time.sleep(1)
            socks = []
            try:
                for _ in range(16):
                    socks.append(socket.create_connection(("127.0.0.1", port)))
                    time.sleep(0.05)
                greeted = [_greeted(s) for s in socks]
                for s in socks[:6]:
                    s.close()
                time.sleep(1)
                with pymongo.MongoClient(port=port, directConnection=True) as after:
                    rejected = after.admin.command("serverStatus")["connections"]["rejected"]
            finally:
                for s in socks:
                    s.close()
            answers.append((greeted, rejected))
    same(answers[0], answers[1])
    assert answers[0] == (["answered"] * 10 + ["closed"] * 6, 6)


def test_clients_that_do_not_read_do_not_hold_up_a_stop(tmp_path: Path) -> None:
    """Each of ten connections has a reply of 16 MB waiting that its client
    never reads. The server stops cleanly, and soon, all the same."""
    for name, binary in zip(("ours", "theirs"), _binaries(), strict=True):
        with _server(binary, tmp_path / name) as (proc, client):
            client.t.big.insert_many([{"_id": i, "x": "a" * 1_000_000} for i in range(20)])
            stuck = []
            try:
                for _ in range(10):
                    s = socket.socket()
                    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
                    s.connect(("127.0.0.1", client.address[1]))
                    s.sendall(_op_msg({"find": "big", "$db": "t"}))
                    stuck.append(s)
                time.sleep(3)
                client.close()
                began = time.monotonic()
                proc.terminate()
                code = proc.wait(timeout=60)
                took = time.monotonic() - began
            finally:
                for s in stuck:
                    s.close()
        assert code == 0, (name, code)
        # The wait for the threads alone was 10 s, and the store's close
        # waited as long again.
        assert took < 8, (name, took)


def test_a_nested_lookups_explain_stops_at_its_time_limit(rust_mongo: Any, mongod_rs: Any) -> None:
    """A run of the inner pipeline for each outer document, 200 times 200."""

    def measured(client: Any) -> Any:
        db = client.nested_explain
        for name in "abc":
            db[name].insert_many([{"k": 1} for _ in range(200)])
        join = {"localField": "k", "foreignField": "k"}
        inner = {"$lookup": {"from": "c", **join, "as": "y", "pipeline": [{"$limit": 1}]}}
        outer = {"$lookup": {"from": "b", **join, "as": "x", "pipeline": [inner]}}
        explained = {"aggregate": "a", "pipeline": [outer], "cursor": {}}
        command = {"explain": explained, "verbosity": "executionStats", "maxTimeMS": 100}
        began = time.monotonic()
        answer = mongo_answer(lambda: db.command(command))
        assert time.monotonic() - began < 5
        return answer

    ours, theirs = measured(rust_mongo), measured(mongod_rs)
    same(ours, theirs)
    assert theirs[0] == "err"


def test_repair_rebuilds_a_damaged_id_index_longer_than_a_chunk(tmp_path: Path) -> None:
    """The entries are written in chunks; every document is found by `_id`
    again. mongod 8.2.12 aborts on an index damaged this way, so there is no
    answer of its own to compare."""
    ours, _ = _binaries()
    docs = 30_000
    with _server(ours, tmp_path) as (_, client):
        for i in range(0, docs, 10_000):
            client.t.c.insert_many([{"_id": f"key-{j:08d}", "n": j} for j in range(i, i + 10_000)])
    index = max(tmp_path.glob("index-*.wt"), key=lambda f: f.stat().st_size)
    with index.open("r+b") as f:
        f.seek(index.stat().st_size // 2)
        f.write(os.urandom(8192))
    repaired = subprocess.run(
        [ours, "--dbpath", str(tmp_path), "--repair"], capture_output=True, text=True, timeout=120
    )
    said = repaired.stdout + repaired.stderr
    assert repaired.returncode == 0, said[-2000:]
    assert "Rebuilt the indexes of t.c" in said, said[-2000:]
    with _server(ours, tmp_path) as (_, client):
        c = client.t.c
        by_id = c.find({"_id": {"$gte": ""}}, {"_id": 1}).hint("_id_")
        assert [d["_id"] for d in by_id] == [f"key-{j:08d}" for j in range(docs)]
        assert c.find_one({"_id": "key-00029999"})["n"] == 29_999
        assert client.t.command("validate", "c", full=True)["valid"]
