"""mongod's `--logpath` / `--logappend` and `logRotate` with a log file,
against mongod 8.2 (measured on 8.2.11, Windows 11, 2026-12-15).

`--logpath` came with mongod's Windows service flags (RM-10021: `--install`
needs a log file). With a file, mongod renames an existing one aside at
start (`<path>.<UTC time>`) unless `--logappend` is given, and `logRotate`
renames it the same way and opens a new one; a second rotation within the
same second finds the name taken and fails, 37 `FileRenameFailed`, "Log
rotation failed due to one or more errors". `getCmdLineOpts` reports them
under `systemLog`.
"""

from __future__ import annotations

import socket
import subprocess
import time
from pathlib import Path
from typing import Any

import pymongo

from tests.backlog.conftest import RS_BINARY, mongo_answer
from tests.mongod_live.conftest import same
from tests.mongod_reference import MONGOD
from tests.server_pipes import watch_server


def _port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _rotate(client: Any) -> tuple:
    """`logRotate`'s answer: its `ok` alone (the replica-set primary this
    server presents adds `$clusterTime`, the standalone mongod does not)."""
    answer = mongo_answer(lambda: client.admin.command("logRotate", 1))
    return ("ok", answer[1]["ok"]) if answer[0] == "ok" else answer


def _run(binary: str, where: Path, *extra: str) -> tuple[Any, list[str]]:
    """Start `binary` on a store under `where` with its log at
    `where/s.log` twice (the second start finding the first's log), rotate
    until a rotation fails, and stop. Returns the answers and the
    log files left, the rotated ones by suffix shape alone."""
    (where / "db").mkdir(parents=True, exist_ok=True)
    log = where / "s.log"
    answers: list[Any] = []
    for start in range(2):
        if start:
            # Past the second of the last rotation, or the start's own
            # rename finds that name taken.
            time.sleep(1.2)
        port = _port()
        proc = subprocess.Popen(
            [binary, "--port", str(port), "--dbpath", str(where / "db"), "--logpath", str(log)]
            + list(extra),
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        # Stopped if this test process dies first (RM-897).
        watch_server(proc, None)
        client: pymongo.MongoClient = pymongo.MongoClient(
            port=port, directConnection=True, serverSelectionTimeoutMS=30_000
        )
        try:
            opts = client.admin.command("getCmdLineOpts")["parsed"]
            # Each server has its own directory: name it the same.
            system_log = dict(opts.get("systemLog", {}))
            system_log["path"] = system_log.get("path", "").replace(str(where), "<dir>")
            answers.append(system_log)
            # Past the second the start renamed the old log in (both name it
            # by the time then): mongod takes about that long to start, this
            # server less, and a rotation in that second finds the name
            # taken on either. The race is the test's, not the servers'.
            time.sleep(1.2)
            answers.append(_rotate(client))
            # Rotate until two land in one second: the second finds the
            # name taken. A tight loop collides at its first try nearly
            # always; five tries keep a second boundary from deciding it.
            for _ in range(5):
                again = _rotate(client)
                if again[0] == "err":
                    break
            answers.append(again)
        finally:
            client.close()
            proc.terminate()
            proc.communicate(timeout=120)
    left = sorted(
        "rotated" if f.name != "s.log" else f.name
        for f in where.iterdir()
        if f.name.startswith("s.log")
    )
    return answers, left


def _both(tmp_path: Path, *extra: str) -> None:
    assert MONGOD, "no mongod on PATH: the reference server is required"
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    want = _run(MONGOD, tmp_path / "m", *extra)
    got = _run(str(RS_BINARY), tmp_path / "r", *extra)
    same(got[0], want[0])
    # Rotations within one second collide, so the count of rotated files
    # depends on the clock; each server must leave a live log and at least
    # the first rotation's file.
    assert "s.log" in got[1] and "rotated" in got[1], got[1]
    assert "s.log" in want[1] and "rotated" in want[1], want[1]


def test_logpath_rotates_as_mongods_does(tmp_path: Path) -> None:
    _both(tmp_path)


def test_logappend_reports_as_mongods_does(tmp_path: Path) -> None:
    _both(tmp_path, "--logappend")
