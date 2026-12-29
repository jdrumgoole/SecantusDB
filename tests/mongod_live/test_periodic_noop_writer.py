"""The primary's noop writer (mongod's `NoopWriter`, RM-700) against a live
mongod 8.2.11.

Every `periodicNoopIntervalSecs` a set's primary looks at its oplog, and if
nothing has written to it since the last look it writes
`{op: "n", ns: "", o: {msg: "periodic noop"}}`; its first look only notes
where the oplog stands. Both servers are started with the interval at 1 s.
What is compared is what does not depend on the timer's phase: the entry's
shape, that an idle oplog gains them, that a busy one gains none, and the
two parameters' values, settability and startup refusals.
"""

from __future__ import annotations

import subprocess
import tempfile
import time
from collections.abc import Iterator
from typing import Any

import pytest
from pymongo.errors import OperationFailure

from tests.backlog.conftest import RS_BINARY
from tests.mongod_live.test_logical_sessions import _mongod, _rust
from tests.mongod_reference import MONGOD

_PARAMETERS = ("periodicNoopIntervalSecs=1",)
_NOOP = {"op": "n", "o.msg": "periodic noop"}


@pytest.fixture(scope="module")
def servers() -> Iterator[dict[str, Any]]:
    with _rust(_PARAMETERS) as ours, _mongod(_PARAMETERS) as theirs:
        yield {"secantusd-mdb": ours, "mongod": theirs}


def _noops(client: Any) -> list[dict]:
    return list(client.local["oplog.rs"].find(_NOOP).sort("$natural", 1))


def _shape(entry: dict) -> dict:
    return {k: (v if k in ("op", "ns", "o", "v") else type(v).__name__) for k, v in entry.items()}


def test_an_idle_oplog_gains_periodic_noops_as_mongods_does(servers: dict) -> None:
    """Over four idle seconds each server writes a periodic noop at least
    twice, each of mongod's shape (`t` the term, `wall` a date)."""
    seen = {}
    for name, client in servers.items():
        client.t.c.insert_one({"x": 1})
        before = len(_noops(client))
        time.sleep(4)
        after = _noops(client)
        assert len(after) - before >= 2, f"{name}: {len(after) - before} periodic noops"
        seen[name] = _shape(after[-1])
    assert seen["secantusd-mdb"] == seen["mongod"]


def test_a_busy_oplog_gains_none(servers: dict) -> None:
    """A write each 300 ms moves the oplog between each look: no noop. The
    first write is made before the noops are counted, since the look that ends
    the idle time before it writes one on mongod too; and a noop is allowed
    after a full quiet second, which a stalled client can leave."""
    for name, client in servers.items():
        client.t.c.insert_one({"y": -1})
        before = len(_noops(client))
        for i in range(10):
            time.sleep(0.3)
            client.t.c.insert_one({"y": i})
        for noop in _noops(client)[before:]:
            earlier = client.local["oplog.rs"].find({"ts": {"$lt": noop["ts"]}})
            last = next(earlier.sort("$natural", -1).limit(1))
            quiet = (noop["wall"] - last["wall"]).total_seconds()
            assert quiet > 0.9, f"{name}: a noop {quiet} s after a write"


def test_write_periodic_noops_off_stops_them(servers: dict) -> None:
    for name, client in servers.items():
        client.admin.command({"setParameter": 1, "writePeriodicNoops": False})
        try:
            time.sleep(1.5)
            before = len(_noops(client))
            time.sleep(3)
            assert len(_noops(client)) == before, name
        finally:
            client.admin.command({"setParameter": 1, "writePeriodicNoops": True})


def test_the_parameters_are_mongods(servers: dict) -> None:
    def answers(client: Any) -> dict:
        shown = client.admin.command(
            {
                "getParameter": {"showDetails": True},
                "periodicNoopIntervalSecs": 1,
                "writePeriodicNoops": 1,
            }
        )
        try:
            client.admin.command({"setParameter": 1, "periodicNoopIntervalSecs": 5})
            refused = None
        except OperationFailure as e:
            refused = (e.code, e.details.get("errmsg"))
        return {
            "interval": shown["periodicNoopIntervalSecs"],
            "write": shown["writePeriodicNoops"],
            "set at runtime": refused,
        }

    ours, theirs = (answers(c) for c in servers.values())
    assert theirs["interval"]["value"] == 1
    assert ours == theirs


@pytest.mark.parametrize("value", ["0", "11", "x"])
def test_a_bad_interval_is_refused_at_startup_as_mongod_refuses_it(value: str) -> None:
    def refusal(args: list[str]) -> str:
        store = tempfile.mkdtemp(prefix="live-noop-")
        try:
            done = subprocess.run(
                [*args, store, "--setParameter", f"periodicNoopIntervalSecs={value}"],
                capture_output=True,
                text=True,
                timeout=60,
            )
        finally:
            subprocess.run(["rm", "-rf", store], check=True)
        assert done.returncode != 0
        out = done.stdout + done.stderr
        return next(line for line in out.splitlines() if "periodicNoopIntervalSecs" in line)

    theirs = refusal([MONGOD, "--port", "0", "--dbpath"])
    ours = refusal([str(RS_BINARY), "--port", "0", "--storage-path"])
    assert theirs.split("BadValue: ")[-1] in ours
