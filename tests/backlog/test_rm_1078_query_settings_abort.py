"""RM-1078: a malformed `querySettings` document aborts the server.

mongod 8.2.11 (a one-member replica set, macOS arm64, 2026-12-09): a direct
write to `config.clusterParameters` that leaves the `querySettings` document
unparsable passes the checks made before the write and throws from the commit
handler of the op observer. The handler is `noexcept`, so `std::terminate`
logs two fatal lines, `Writing fatal message` (id 6384300, severity `F`,
component `CONTROL`), the second `DBException::toString(): ...` with the
exception's name, message and type, and the process dies of SIGABRT. The write
never commits. A document the IDL parses, or one with no `clusterParameterTime`,
does not abort it.
"""

from __future__ import annotations

import contextlib
import json
import shutil
import signal
import subprocess
import time
from collections.abc import Iterator
from typing import Any

import pytest
from bson import Timestamp

from tests.backlog.conftest import _RS_BANNER, RS_BINARY, pymongo
from tests.mongod_reference import (
    MONGOD,
    _host_port,
    _mongod_log,
    _start_mongod,
    _start_watchdog,
)

HASH = "A" * 64
ENTRY = {"queryShapeHash": HASH, "settings": {"reject": True}}

# Each aborts mongod; the value is the exception's text mongod logs.
ABORTS: dict[str, dict[str, Any]] = {
    "no array": {},
    "array of the wrong type": {"settingsArray": 5},
    "entry without a hash": {"settingsArray": [{"settings": {"reject": True}}]},
    "entry that is no object": {"settingsArray": [5]},
    "unknown field": {"settingsArray": [], "zz": 1},
    "hash that is not hex": {"settingsArray": [{**ENTRY, "queryShapeHash": "xyz"}]},
    "hash of the wrong length": {"settingsArray": [{**ENTRY, "queryShapeHash": "AB"}]},
    "reject that is no boolean": {"settingsArray": [{**ENTRY, "settings": {"reject": "x"}}]},
    "unknown framework": {"settingsArray": [{**ENTRY, "settings": {"queryFramework": "x"}}]},
}
# None of these aborts it.
SURVIVES: dict[str, dict[str, Any]] = {
    "entry with an unknown field": {"settingsArray": [{**ENTRY, "zz": 1}]},
    "lower case hash": {"settingsArray": [{**ENTRY, "queryShapeHash": "a" * 64}]},
    "settings with an unknown field": {"settingsArray": [{**ENTRY, "settings": {"zz": 1}}]},
    "empty array": {"settingsArray": []},
}


def _fatal_lines(text: str) -> list[tuple[int, str]]:
    found = []
    for line in text.splitlines():
        if not line.startswith("{"):
            continue
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        if entry.get("s") == "F":
            found.append((entry["id"], entry.get("attr", {}).get("message", "")))
    return found


def _outcome(proc: subprocess.Popen, output: Any) -> tuple[Any, ...]:
    """How the server met the write: still alive, or its signal and its
    `DBException::toString()` lines."""
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        return ("alive",)
    fatal = [m for i, m in _fatal_lines(output()) if i == 6384300 and "DBException" in m]
    # The Linux x86-64 build writes the nested template's closing brackets
    # with a space (`> >`), the macOS one without; this server writes
    # Linux's, the exemplar build's.
    return (proc.returncode, [m.replace("> >", ">>") for m in fatal])


@contextlib.contextmanager
def _mongod_set() -> Iterator[tuple[Any, subprocess.Popen, Any]]:
    assert MONGOD, "no mongod on PATH: the reference server is required"
    proc, uri, dbpath = _start_mongod(extra_args=("--replSet", "rm1078"))
    try:
        host, port = _host_port(uri)
        boot = pymongo.MongoClient(uri, directConnection=True, serverSelectionTimeoutMS=10_000)
        boot.admin.command(
            {
                "replSetInitiate": {
                    "_id": "rm1078",
                    "members": [{"_id": 0, "host": f"{host}:{port}"}],
                }
            }
        )
        deadline = time.monotonic() + 60
        while not boot.admin.command("hello").get("isWritablePrimary"):
            assert time.monotonic() < deadline, "the set never became primary"
            time.sleep(0.2)
        yield boot, proc, lambda: _mongod_log(dbpath).read_text(errors="replace")
    finally:
        # Not `_stop_mongod`, which reports a mongod that died on its own as
        # a crash of the reference: this one is meant to.
        if proc.poll() is None:
            proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
        shutil.rmtree(dbpath, ignore_errors=True)


@contextlib.contextmanager
def _rust_server(store: Any) -> Iterator[tuple[Any, subprocess.Popen, Any]]:
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built"
    store.mkdir(parents=True, exist_ok=True)
    proc = subprocess.Popen(
        [str(RS_BINARY), "--port", "0", "--storage-path", str(store)],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    _start_watchdog(proc, str(store))
    try:
        assert proc.stdout is not None
        said, m = [], None
        for _ in range(20):
            line = proc.stdout.readline()
            said.append(line)
            m = _RS_BANNER.search(line)
            if m or not line:
                break
        assert m, f"secantusd-mdb did not start: {''.join(said)!r}"
        client = pymongo.MongoClient(m.group(1), int(m.group(2)), serverSelectionTimeoutMS=10_000)
        yield client, proc, lambda: proc.stdout.read() if proc.stdout else ""
    finally:
        if proc.poll() is None:
            proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()


def _write(client: Any, body: dict[str, Any]) -> None:
    params = client.config.clusterParameters
    doc = {"_id": "querySettings", "clusterParameterTime": Timestamp(1, 1), **body}
    with contextlib.suppress(pymongo.errors.PyMongoError):
        params.replace_one({"_id": "querySettings"}, doc, upsert=True)


def _answers(server: Any, store: Any = None) -> dict[str, tuple[Any, ...]]:
    out = {}
    for name, body in ABORTS.items():
        with (
            server() if store is None else server(store / name.replace(" ", "_")) as (
                client,
                proc,
                output,
            )
        ):
            _write(client, body)
            out[name] = _outcome(proc, output)
    with server() if store is None else server(store / "survives") as (client, proc, output):
        for name, body in SURVIVES.items():
            _write(client, body)
            time.sleep(0.5)
            out[name] = ("alive",) if proc.poll() is None else _outcome(proc, output)
    return out


@pytest.mark.backlog_fixed("RM-1078")
def test_a_malformed_query_settings_document_aborts_the_server(tmp_path: Any) -> None:
    expected = _answers(_mongod_set)
    for name in ABORTS:
        code, fatal = expected[name]
        assert code == -signal.SIGABRT, (name, expected[name])
        assert len(fatal) == 1 and fatal[0].startswith("DBException::toString(): "), expected[name]
    assert all(expected[name] == ("alive",) for name in SURVIVES), expected
    assert _answers(_rust_server, tmp_path) == expected
