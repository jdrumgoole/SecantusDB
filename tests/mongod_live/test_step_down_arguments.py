"""The arguments of `replSetStepDown` and `replSetFreeze`, against mongod 8.2.

A period past the last date panicked this server, and the lock it held then
made every later step-down answer `ok` and do nothing. `replSetFreeze` was
refused on a node that had stepped down, so a long step-down could not be
ended (measured 8.2.12, 2026-12-29).
"""

from __future__ import annotations

import re
import time
from typing import Any

import pytest
from bson import Int64
from bson.decimal128 import Decimal128
from pymongo import ReadPreference

from tests.backlog.conftest import only_on
from tests.mongod_live.conftest import same

_ISO = re.compile(r"\d{4}-\d\d-\d\dT[\d:.]+(Z|[+-]\d\d:\d\d)")
_WRAPPED = re.compile(r" to -\d+ms")
_LONGEST = 9_223_372_036_854_775


def _admin(client: Any, command: dict) -> dict:
    """On the one node there is, primary or not."""
    return client.admin.command(command, read_preference=ReadPreference.NEAREST)


def _answer(client: Any, command: dict) -> Any:
    reply = client.admin.command(command, read_preference=ReadPreference.NEAREST, check=False)
    if reply["ok"]:
        return {k: v for k, v in reply.items() if k not in ("$clusterTime", "operationTime")}
    message = _WRAPPED.sub(" to <sum>", _ISO.sub("<now>", reply["errmsg"]))
    return [reply["code"], reply["codeName"], message]


def _primary(client: Any) -> bool:
    return bool(_admin(client, {"hello": 1})["isWritablePrimary"])


def _until_primary(client: Any) -> None:
    _admin(client, {"replSetFreeze": 0})
    deadline = time.monotonic() + 60
    while not _primary(client):
        assert time.monotonic() < deadline, "never primary again"
        time.sleep(0.05)


_PERIODS: dict[str, dict] = {
    **{
        f"{value!r}": {"replSetStepDown": value, "force": True}
        for value in (
            Int64(2**63 - 1),
            Int64(2**62),
            Int64(_LONGEST),
            Int64(_LONGEST + 1),
            Int64(2**32),
            -1e300,
            -1.0,
            Int64(-1),
            60.9,
            Decimal128("NaN"),
            Decimal128("Infinity"),
            Decimal128("1E30"),
            Decimal128("-1"),
            Decimal128("60"),
        )
    },  # fmt: skip
    **{
        f"catch up {value!r}": {
            "replSetStepDown": 2,
            "force": True,
            "secondaryCatchUpPeriodSecs": value,
        }
        for value in (0, 2, 3, -1, 1.5, float("nan"), "x", None, True, Int64(2**62), 1.0)
    },
    **{f"force {v!r}": {"replSetStepDown": 60, "force": v} for v in (1, 0.5, "x", {})},
    "not forced, no time": {"replSetStepDown": 9},
    "not forced, too long": {"replSetStepDown": Int64(2**62)},
    "not forced, no secondary": {"replSetStepDown": 2, "secondaryCatchUpPeriodSecs": 1},
    "not forced, the same period": {"replSetStepDown": 1, "secondaryCatchUpPeriodSecs": 1},
    "force false": {"replSetStepDown": 2, "secondaryCatchUpPeriodSecs": 1, "force": 0},
    "both wrong": {"replSetStepDown": -1, "secondaryCatchUpPeriodSecs": "x"},
}


def _periods(client: Any, periods: dict[str, dict]) -> dict:
    out: dict[str, Any] = {}
    for name, command in periods.items():
        answer = _answer(client, command)
        primary = _primary(client)
        out[name] = (answer, primary)
        if not primary:
            _until_primary(client)
    return out


def test_step_down_reads_its_arguments_as_mongod_does(rust_mongo: Any, mongod_rs: Any) -> None:
    same(_periods(rust_mongo, _PERIODS), _periods(mongod_rs, _PERIODS))


def test_step_down_past_what_the_clock_or_the_cast_holds(rust_mongo: Any, mongod_rs: Any) -> None:
    """The end is a date on the system clock, and a double is cast to an int64:
    both differ between mongod's builds. This server answers as the Linux one."""
    only_on("linux", why="mongod's macOS clock counts microseconds, and its cast saturates")
    only_on("x86_64", why="a double past the int64 limits is cast as the processor does")
    last = (2**63 - 1) // 10**9 - int(time.time())
    values = (
        Int64(2**33), Int64(2**40), Int64(last + 1), Int64(last + 10**6),
        1e300, float("inf"), float("nan"),
    )  # fmt: skip
    periods = {repr(v): {"replSetStepDown": v, "force": True} for v in values}
    # Far enough from the end that the run's own time does not matter.
    periods["it fits"] = {"replSetStepDown": Int64(last - 600), "force": True}
    periods["not forced"] = {"replSetStepDown": Int64(2**40)}
    same(_periods(rust_mongo, periods), _periods(mongod_rs, periods))


@pytest.mark.parametrize(
    "secs",
    [
        1, 2, Int64(2**32), Int64(2**62), -5, 2.9, 1.9, 0.5, 1e300, float("nan"),
        Decimal128("0.5"), Decimal128("1.5"), True, "x", None, {}, 0,
    ],
    ids=repr,
)  # fmt: skip
def test_freeze_holds_or_frees_a_node_that_stepped_down(
    rust_mongo: Any, mongod_rs: Any, secs: Any
) -> None:
    def run(client: Any) -> Any:
        _admin(client, {"replSetStepDown": 300, "force": True})
        again = _answer(client, {"replSetStepDown": 300, "force": True})
        too_long = _answer(client, {"replSetStepDown": Int64(2**62), "force": True})
        answer = _answer(client, {"replSetFreeze": secs})
        freed = answer.get("info") == "unfreezing"
        if freed:
            deadline = time.monotonic() + 60
            while not _primary(client) and time.monotonic() < deadline:
                time.sleep(0.05)
        primary = _primary(client)
        _until_primary(client) if not primary else None
        return again[0], too_long, answer, primary

    same(run(rust_mongo), run(mongod_rs))


def test_a_freeze_outlasts_the_step_down(rust_mongo: Any, mongod_rs: Any) -> None:
    def run(client: Any) -> Any:
        _admin(client, {"replSetStepDown": 1, "force": True})
        _admin(client, {"replSetFreeze": 30})
        time.sleep(2)
        held = _primary(client)
        _until_primary(client)
        refused = _answer(client, {"replSetFreeze": 5})
        return held, refused

    same(run(rust_mongo), run(mongod_rs))
