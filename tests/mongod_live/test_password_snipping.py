"""A `createUser` or `updateUser` password is logged and quoted as `"xxx"`.

mongod snips the command before it logs it or quotes it in a refusal
(`snipForLogging`, `auth::redactPasswordData`). This server wrote the
request as sent, so with `slowms` 0 the `Slow query` line of a `createUser`
(stdout, the log file, `getLog`) carried the password, and so did the
`not authorized ... to execute command { ... }` message a user without the
privilege was answered with. Measured mongod 8.2.11, 2026-12-20; found by
the admin console's users page, whose Logs page then showed the password.

The refusal's text is compared whole, so it also pins how the command is
printed there: `BSONObj::toString`, names unquoted and the session id as
`UUID("...")`.
"""

from __future__ import annotations

import base64
import contextlib
import json
import os
import re
import subprocess
import tempfile
import time
from collections.abc import Iterator
from typing import Any

import pymongo
import pymongo.errors
import pytest
from bson.binary import Binary

from tests.backlog.conftest import rust_mongo_server
from tests.mongod_live.conftest import same

_SECRET = "hunter2-Sekrit-pw"
_SECOND = "second-Sekrit-pw"
_UUID = re.compile(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}")


@contextlib.contextmanager
def _mongod_with_auth(*extra: str) -> Iterator[tuple[str, int, int | None]]:
    """A throwaway `mongod --auth`, started with the arguments `extra` too.
    `tests.mongod_reference._start_mongod` cannot start one: it knows its mongod by
    the pid `serverStatus` reports, which nobody may ask before the first user
    exists. `_measured` checks the pid once it has logged in."""
    from tests import mongod_reference as ref

    assert ref.MONGOD, "no mongod on PATH: the reference server is required"
    dbpath = tempfile.mkdtemp(prefix=f"{ref.MONGOD_TMP_PREFIX}{os.getpid()}-mongod-")
    port = ref._free_port()
    with open(ref._mongod_log(dbpath), "wb") as log:
        proc = subprocess.Popen(
            [ref.MONGOD, "--port", str(port), "--dbpath", dbpath, "--quiet", "--auth", *extra],
            stdout=log,
            stderr=subprocess.STDOUT,
            **ref._NO_CONSOLE,
        )
    ref._start_watchdog(proc, dbpath)
    try:
        deadline = time.monotonic() + 60
        while True:
            assert proc.poll() is None, f"mongod --auth exited ({proc.returncode}) while starting"
            assert time.monotonic() < deadline, "mongod --auth never answered a ping"
            probe = pymongo.MongoClient(
                host="127.0.0.1", port=port, directConnection=True, serverSelectionTimeoutMS=500
            )
            try:
                probe.admin.command("ping")
                break
            except pymongo.errors.PyMongoError:
                time.sleep(0.2)
            finally:
                probe.close()
        yield "127.0.0.1", port, proc.pid
    finally:
        ref._stop_mongod(proc, dbpath)


@contextlib.contextmanager
def _ours_with_auth(store: Any, *, member: bool = False) -> Iterator[tuple[str, int, int | None]]:
    # `--standalone`: no cluster time is gossiped, so the driver sends the
    # same request to both servers. A replica-set `member` for the surface
    # that needs one.
    kind = () if member else ("--standalone",)
    with rust_mongo_server(store, *kind, "--auth", direct=True) as client:
        client.admin.command("ping")
        address = client.address
        assert address is not None
        yield (*address, None)


def _as(host: str, port: int, user: str, password: str) -> Any:
    return pymongo.MongoClient(
        host=host,
        port=port,
        directConnection=True,
        username=user,
        password=password,
        serverSelectionTimeoutMS=10_000,
    )


def _refusal(act: Any) -> tuple[int, str]:
    with pytest.raises(pymongo.errors.OperationFailure) as refused:
        act()
    details = refused.value.details or {}
    return int(details["code"]), _UUID.sub("<session>", str(details["errmsg"]))


def _measured(host: str, port: int, pid: int | None) -> dict[str, Any]:
    boot = pymongo.MongoClient(host=host, port=port, directConnection=True)
    boot.admin.command({"createUser": "root", "pwd": "root-pw", "roles": ["root"]})
    boot.close()
    root = _as(host, port, "root", "root-pw")
    admin = root.admin
    if pid is not None:
        answering = admin.command("serverStatus")["pid"]
        assert answering == pid, f"pid {answering} answers on port {port}, not our mongod ({pid})"
    admin.command({"createUser": "reader", "pwd": "pw", "roles": [{"role": "read", "db": "shop"}]})
    reader = _as(host, port, "reader", "pw")
    try:
        admin.command({"profile": 0, "slowms": 0})
        admin.command({"createUser": "made", "pwd": _SECRET, "roles": []})
        admin.command({"updateUser": "made", "pwd": _SECOND})
        out: dict[str, Any] = {
            "a second createUser": _refusal(
                lambda: admin.command({"createUser": "made", "pwd": _SECRET, "roles": []})
            ),
            "createUser without the privilege": _refusal(
                lambda: reader.admin.command({"createUser": "x", "pwd": _SECRET, "roles": []})
            ),
            "updateUser without the privilege": _refusal(
                lambda: reader.admin.command({"updateUser": "made", "pwd": _SECRET})
            ),
        }
        log = admin.command({"getLog": "global"})["log"]
        admin.command({"profile": 0, "slowms": 100})
    finally:
        reader.close()
        root.close()
    lines = [line for line in log if '"Slow query"' in line and "User" in line]
    out["passwords in the log"] = sorted(
        secret for secret in (_SECRET, _SECOND) if any(secret in line for line in log)
    )
    # What each line says the password was, in the order the commands ran.
    out["logged pwd"] = [
        m.group(1)
        for line in lines
        for m in [
            re.search(r'"command":\{"(?:create|update)User":"(?:made|x)","pwd":"([^"]*)"', line)
        ]
        if m
    ]
    return out


def test_a_user_command_is_logged_and_refused_with_its_password_snipped(tmp_path: Any) -> None:
    with _ours_with_auth(tmp_path / "store") as (host, port, pid):
        ours = _measured(host, port, pid)
    with _mongod_with_auth() as (host, port, pid):
        theirs = _measured(host, port, pid)
    assert theirs["passwords in the log"] == [], theirs
    assert theirs["logged pwd"] == ["xxx"] * 5, theirs
    same(ours, theirs)


def test_a_login_payload_is_logged_snipped(rust_mongo: Any, mongod: Any) -> None:
    """A `saslStart` or `saslContinue` payload, which for `PLAIN` is the
    password itself (#2165; measured mongod 8.2.12, 2026-12-29)."""
    commands = [
        {
            "saslStart": 1,
            "mechanism": "SCRAM-SHA-256",
            "payload": Binary(b"n,,n=nobody,r=" + _SECRET.encode()),
        },
        {"saslContinue": 1, "conversationId": 1, "payload": Binary(_SECRET.encode())},
        {"saslStart": 1, "mechanism": "PLAIN", "payload": Binary(b"\0u\0" + _SECRET.encode())},
        {
            "saslStart": 1,
            "mechanism": "PLAIN",
            "payload": base64.b64encode(_SECRET.encode()).decode(),
        },
    ]

    def run(client: Any) -> Any:
        client.admin.command({"profile": 2, "slowms": 0})
        for command in commands:
            client.admin.command(command, check=False)
        log = client.admin.command({"getLog": "global"})["log"]
        client.admin.command({"profile": 0, "slowms": 100})
        profiled = [entry.get("command", {}) for entry in client.admin["system.profile"].find()]
        logged = [
            entry["attr"]["command"]
            for entry in map(json.loads, log)
            if entry.get("msg") == "Slow query" and "command" in entry["attr"]
        ]
        return [
            [c["payload"] for c in where if {"saslStart", "saslContinue"} & c.keys()]
            for where in (logged, profiled)
        ]

    ours, theirs = run(rust_mongo), run(mongod)
    assert set(theirs[0]) == {"xxx"}, theirs
    same(ours, theirs)
