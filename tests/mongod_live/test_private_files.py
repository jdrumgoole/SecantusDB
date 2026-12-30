"""Who may read what the server creates, against mongod 8.2.

mongod sets its umask to 077 before it creates a file; this server kept the
one it was started with, so any user of the machine could read its data files,
its log and what a `$group` spilled (issue #2201; measured 8.2.12,
2026-12-30).
"""

from __future__ import annotations

import contextlib
import os
import re
import stat
import subprocess
import sys
import tempfile
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pymongo
import pytest

from tests.backlog.conftest import RS_BINARY
from tests.mongod_live.conftest import same
from tests.mongod_reference import MONGOD, _free_port, _wait_owned
from tests.server_pipes import watch_server
from tests.server_process import SPAWN_KWARGS
from tests.server_process import stop as stop_server

pytestmark = pytest.mark.skipif(sys.platform == "win32", reason="a umask is POSIX's")

_REFUSAL = re.compile(r"(Bad value for parameter|Key Value Option).*")


def _argv(binary: Any, home: Path, sockets: str, port: int, parameters: tuple[str, ...]) -> list:
    (home / "db").mkdir(parents=True)
    argv = [str(binary), "--dbpath", str(home / "db"), "--port", str(port)]
    argv += ["--bind_ip", "127.0.0.1", "--logpath", str(home / "log")]
    argv += ["--unixSocketPrefix", sockets]
    return argv + [arg for p in parameters for arg in ("--setParameter", p)]


@contextlib.contextmanager
def _started(binary: Any, home: Path, parameters: tuple[str, ...]) -> Iterator[tuple[Any, Path]]:
    port = _free_port()
    # A socket's path is limited to about 100 bytes, which `tmp_path` passes.
    with tempfile.TemporaryDirectory(prefix="umask") as sockets:
        argv = _argv(binary, home, sockets, port, parameters)
        proc = subprocess.Popen(
            argv, stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT, umask=0o022, **SPAWN_KWARGS
        )
        watch_server(proc, home / "db")
        try:
            assert _wait_owned(proc, port, 60)
            with pymongo.MongoClient("127.0.0.1", port, directConnection=True) as client:
                yield client, Path(sockets)
        finally:
            stop_server(proc, timeout=120)


def _mode(path: Path) -> str:
    return oct(stat.S_IMODE(path.lstat().st_mode))


def _modes(binary: Any, home: Path, parameters: tuple[str, ...]) -> dict:
    with _started(binary, home, parameters) as (client, sockets):
        client.t.c.insert_one({"a": 1})
        client.t.c.create_index("a")
        found: dict[str, Any] = {"log": _mode(home / "log")}
        found["sockets"] = sorted({_mode(s) for s in sockets.glob("*.sock")})
        # The lock file is private here whatever the umask is.
        inside = [p for p in (home / "db").rglob("*") if p.name != "mongod.lock"]
        found["directories"] = sorted({_mode(p) for p in inside if p.is_dir()})
        found["files"] = sorted({_mode(p) for p in inside if p.is_file()})
        for name in ("honorSystemUmask", "processUmask"):
            found[name] = client.admin.command({"getParameter": 1, name: 1})[name]
            refused = client.admin.command({"setParameter": 1, name: 1}, check=False)
            found[f"set {name}"] = (refused["code"], refused["errmsg"])
        return found


@pytest.mark.parametrize(
    "parameters",
    [
        (),
        ("honorSystemUmask=true",),
        ("honorSystemUmask=0",),
        ("processUmask=027",),
        ("processUmask= +7",),
        ("honorSystemUmask=false", "processUmask=23"),
        ("processUmask=027", "processUmask=027"),
    ],
    ids=" ".join,
)
def test_what_the_server_creates_is_its_users(tmp_path: Path, parameters: tuple[str, ...]) -> None:
    ours = _modes(RS_BINARY, tmp_path / "ours", parameters)
    same(ours, _modes(MONGOD, tmp_path / "theirs", parameters))
    if not parameters:
        assert ours["files"] == ["0o600"] and ours["directories"] == ["0o700"]


@pytest.mark.parametrize(
    "parameters",
    [
        ("processUmask=177",),
        ("processUmask=1777",),
        ("processUmask=8",),
        ("processUmask=08",),
        ("processUmask=abc",),
        ("processUmask= ",),
        ("processUmask=-1",),
        ("processUmask=77777777777777777777",),
        ("honorSystemUmask=",),
        ("honorSystemUmask=yes",),
        ("honorSystemUmask=true", "processUmask=027"),
        ("processUmask=027", "honorSystemUmask=true"),
        ("processUmask=077", "processUmask=0"),
    ],
    ids=" ".join,
)
def test_a_umask_mongod_refuses(tmp_path: Path, parameters: tuple[str, ...]) -> None:
    def refusal(binary: Any, home: Path) -> tuple:
        argv = _argv(binary, home, str(tmp_path), _free_port(), parameters)
        done = subprocess.run(argv, capture_output=True, text=True, timeout=60, check=False)
        said = _REFUSAL.search(done.stdout + done.stderr)
        assert said, done.stdout + done.stderr
        return done.returncode, said.group(0)

    same(refusal(RS_BINARY, tmp_path / "ours"), refusal(MONGOD, tmp_path / "theirs"))


def test_a_spilled_group_is_the_users_alone(tmp_path: Path) -> None:
    """The table a `$group` spills to is WiredTiger's, which makes its files
    `0644` less the umask."""
    with _started(RS_BINARY, tmp_path, ()) as (client, _):
        client.t.c.insert_many([{"_id": i, "s": "x" * 1000} for i in range(3000)])
        knob = "internalDocumentSourceGroupMaxMemoryBytes"
        client.admin.command({"setParameter": 1, knob: 10_000})
        group = {"$group": {"_id": "$_id", "s": {"$push": "$s"}}}
        rows = client.t.c.aggregate([{"$_internalInhibitOptimization": {}}, group], batchSize=1)
        next(rows)
        spilled = [p for p in (tmp_path / "db" / "_tmp").rglob("*") if p.is_file()]
        assert spilled, os.listdir(tmp_path / "db")
        assert {_mode(p) for p in spilled} == {"0o600"}
