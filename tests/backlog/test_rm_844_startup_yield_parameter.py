"""RM-844: `--setParameter internalQueryExecYieldPeriodMS=...` at startup,
and RM-1001, how a whole number given to `--setParameter` is read.

mongod 8.2.11 (measured 2026-11-28) takes the parameter on its command line
(the `mongod_rs_no_yield` fixture starts one that way) and `getParameter`
reads it back as the number given. This server (0.5.3-beta.199) exited at
startup: "secantusd-mdb does not take --setParameter
'internalQueryExecYieldPeriodMS' at startup", though `setParameter` took it
at run time.
"""

from __future__ import annotations

import re
import subprocess
from typing import Any

import pytest

from tests.backlog.conftest import RS_BINARY, rust_mongo_server
from tests.backlog.test_rm_found_rm501 import _delete_many_yields

_PARAM = "internalQueryExecYieldPeriodMS"


@pytest.mark.backlog_fixed("RM-844")
def test_the_yield_period_is_a_startup_parameter(
    mongod_rs_no_yield: Any,
    tmp_path: Any,
) -> None:
    """The server exited, refusing the parameter by name."""
    expected = mongod_rs_no_yield.admin.command({"getParameter": 1, _PARAM: 1})[_PARAM]
    assert expected == 86400000, expected
    with rust_mongo_server(tmp_path, "--setParameter", f"{_PARAM}=86400000") as client:
        assert client.admin.command({"getParameter": 1, _PARAM: 1})[_PARAM] == expected


@pytest.mark.backlog_fixed("RM-844")
def test_the_startup_yield_period_is_the_one_statements_yield_by(
    mongod_rs_no_yield: Any,
    tmp_path: Any,
) -> None:
    """The period takes effect, not only reads back: a slow deleteMany
    yields fewer times than under the default 10 ms, as often as mongod's.
    The default-period server is one of its own: `rust_mongo` beside
    `mongod_rs_no_yield` runs without timed yields (RM-1085)."""
    theirs = _delete_many_yields(mongod_rs_no_yield)
    with rust_mongo_server(tmp_path / "off", "--setParameter", f"{_PARAM}=86400000") as client:
        ours = _delete_many_yields(client)
    assert ours == theirs
    with rust_mongo_server(tmp_path / "default") as client:
        assert _delete_many_yields(client) > ours


def _refusal(command: list[str]) -> str:
    """What a server that will not start says of the parameter."""
    done = subprocess.run(command, capture_output=True, text=True, timeout=30, check=False)
    said = done.stdout + done.stderr
    found = re.search(r"Bad value for parameter .*", said)
    assert done.returncode != 0 and found, (done.returncode, said)
    return found.group(0)


@pytest.mark.backlog_fixed("RM-1001")
@pytest.mark.parametrize(
    "name",
    [
        _PARAM,
        "logicalSessionRefreshMillis",
        "storageEngineConcurrentReadTransactions",
        "timeseriesIdleBucketExpiryMaxCountPerAttempt",
        "internalQuerySlotBasedExecutionHashAggApproxMemoryUseInBytesBeforeSpill",
    ],
)
def test_a_startup_whole_number_is_read_as_mongod_reads_it(name: str, tmp_path: Any) -> None:
    """mongod 8.2.11 (measured 2026-12-01) infers the base: `0x10` is 16 and
    `010` is 8. This server refused the first and read the second as 10, and
    some parameters had other words for no digits and for overflow."""
    from tests.mongod_reference import MONGOD

    assert MONGOD, "no mongod on PATH: the reference server is required"
    for i, (raw, value) in enumerate((("0x10", 16), ("010", 8))):
        with rust_mongo_server(tmp_path / f"ok{i}", "--setParameter", f"{name}={raw}") as client:
            assert client.admin.command({"getParameter": 1, name: 1})[name] == value, raw
    # None of these starts either server: each is refused before its store opens.
    for i, raw in enumerate(("", "-", "0x", "08", "1.5", "99999999999999999999x")):
        store = tmp_path / f"refused{i}"
        store.mkdir()
        arg = ["--port", "0", "--setParameter", f"{name}={raw}"]
        theirs = _refusal([MONGOD, "--dbpath", str(store), *arg])
        ours = _refusal([str(RS_BINARY), "--storage-path", str(store), *arg])
        assert ours == theirs, raw
