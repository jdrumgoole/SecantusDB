"""Batch 53 of the Rust PG server (2026-10-24): the regression tests of
RP-215 (a cancel during an extended-protocol Parse) and RP-216 (a constant
IN list evaluated in quadratic time).

PostgreSQL 15.19 answers a cancel at its next `CHECK_FOR_INTERRUPTS`,
0.015 s after it is sent, in whichever message of the cycle it lands; it
evaluates `x IN (list)` in time linear in the list.
"""

from __future__ import annotations

import threading
import time
from typing import Any

import psycopg.pq as pq
import pytest

from tests.backlog.conftest import cancel_trace_window, pg_answer

_LIST = ",".join(str(i) for i in range(200_000))

# A cancel that misses prints the server's cancel trace: the misses come
# from CI under load, not on demand (RP-1115).
CANCEL_TRACE = True


# Where in the Parse each cancel is first aimed, as a fraction of the Parse
# cycle measured just before it: the first in the parse and analysis, the
# others in the describe pass, which is most of the cycle.
_FRACTIONS = (0.2, 0.45, 0.7)
# How long before the Parse answers its cancel must be acknowledged to count
# as having landed inside it: the cancel opens a connection of its own, and
# the two threads' clocks are read when the scheduler lets them run.
_ARRIVAL = 0.1
# Attempts at landing a cancel inside the Parse, each aimed at half the
# delay of the one before.
_ATTEMPTS = 4


@pytest.mark.backlog_fixed("RP-215")
@pytest.mark.parametrize("fraction", _FRACTIONS)
def test_a_cancel_during_a_prepared_statements_parse_is_honoured(
    pg: Any, rust_pg: Any, fraction: float
) -> None:
    """psycopg's `prepare=True` sends Parse and Sync as a cycle of their own.
    A cancel that landed while the Parse was being described was left
    pending when the Parse answered, cleared as stale at the next message,
    and the statement ran to its end -- `pg_sleep(3)` included, 6 to 8 s
    later. With user code present the statement plans as one transaction,
    the slower shape RP-002's tests use.

    The test sends that Parse cycle itself (`PQprepare`, as psycopg does)
    and judges only a cancel the server acknowledged while the Parse was
    still running: such a cancel must end the Parse with 57014 within half
    a second. A cancel aimed by time alone missed three times on CI, the
    Parse's length moving under load: once in the idle gap between the
    Parse's ReadyForQuery and the Bind, where PostgreSQL 15.20 drops a
    cancel too (`PostgresMain` clears `QueryCancelPending` after reading
    the next command; RP-1115); once 2 ms after the Parse answered (#3102);
    and once 1 ms after it, the Parse taking 2.83 s where its two
    calibrations took 6.29 and 6.51 s (#3292, 2026-11-30). A cancel that
    arrives after the Parse answered tested nothing, so the test aims again,
    earlier, rather than count it either way."""
    pg.execute("create function rp053_upper(int) returns int language sql as 'select 1'")
    pg.execute("create function upper(int) returns int language sql as 'select 1'")
    try:
        # The Parse cycle of the same shape of statement, a different text:
        # none is parsed or planned from a cache. Measured twice and the
        # FASTER kept, to aim the first cancel.
        n = int(fraction * 100)
        parses = []
        for k in range(2):
            t0 = time.monotonic()
            result = pg.pgconn.prepare(
                b"rp053_calibrate", f"select pg_sleep(3), -{n}{k} in ({_LIST})".encode()
            )
            parses.append(time.monotonic() - t0)
            assert result.status == pq.ExecStatus.COMMAND_OK, result.error_message
            pg.execute("deallocate rp053_calibrate")
        parse = min(parses)
        delay = min(fraction * parse, parse - _ARRIVAL)
        assert delay > 0, f"a Parse of {parse:.3f} s leaves no time to cancel in"

        tried = []
        for attempt in range(_ATTEMPTS):
            sql = f"select pg_sleep(3), {n}{attempt} in ({_LIST})"
            acknowledged: list[float] = []

            def cancel(acknowledged: list[float] = acknowledged) -> None:
                pg.cancel()
                acknowledged.append(time.monotonic())

            timer = threading.Timer(delay, cancel)
            wall = time.time()
            t0 = time.monotonic()
            timer.start()
            result = pg.pgconn.prepare(b"rp053", sql.encode())
            answered = time.monotonic()
            timer.join()
            sqlstate = (result.error_field(pq.DiagnosticField.SQLSTATE) or b"").decode()
            if result.status == pq.ExecStatus.COMMAND_OK:
                pg.execute("deallocate rp053")
            landed = acknowledged[0] - t0
            took = answered - t0
            context = (
                f"cancel acknowledged {landed:.3f} s into a Parse that answered at"
                f" {took:.3f} s (aimed at {delay:.3f} s; calibrations"
                f" {', '.join(f'{p:.3f}' for p in parses)} s; earlier attempts {tried})"
                + cancel_trace_window(rust_pg, wall, time.time())
            )
            if sqlstate == "57014":
                assert took - landed < 0.5, (
                    f"cancel honoured {took - landed:.2f} s after it was acknowledged; {context}"
                )
                return
            assert result.status == pq.ExecStatus.COMMAND_OK, (
                f"{sqlstate}: {result.error_message!r}; {context}"
            )
            assert landed > took - _ARRIVAL, (
                f"a cancel inside the Parse was not honoured; {context}"
            )
            tried.append(f"{landed:.3f} after {took:.3f}")
            delay /= 2
        pytest.fail(f"no cancel landed inside the Parse in {_ATTEMPTS} attempts: {tried}")
    finally:
        pg.execute("drop function rp053_upper(int)")
        pg.execute("drop function upper(int)")


@pytest.mark.backlog_fixed("RP-216")
def test_a_long_constant_in_list_matching_late_is_linear(pg: Any) -> None:
    """Each item of a constant `x IN (...)` was compared by cloning the
    whole expression, list included: a 200,000-item list matching at its
    780th item took 24 s, at its last it would have taken hours. Bounded by
    `statement_timeout`, so the old behaviour fails here rather than hangs."""
    pg.execute("set statement_timeout = '120s'")
    try:
        assert pg_answer(pg, f"select 199999 in ({_LIST}), -5 in ({_LIST})") == (
            "ok",
            [(True, False)],
        )
    finally:
        pg.execute("reset statement_timeout")
