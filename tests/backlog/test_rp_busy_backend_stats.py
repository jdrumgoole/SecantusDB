"""A backend's held statistics were published while it was busy again.

PostgreSQL 15 holds the counts a backend could not flush yet (its last
flush under a second before) for the idle timer, and turns that timer off
as soon as the next command is read: the counts go out when the backend is
next idle. Here `begin_message_cycle`'s wake never ran -- the wire layer's
`MessageStartHook` opened the cycle at the message's first byte, so the
branch that ends the idle wait was dead -- and another backend's report
flushed them ten seconds later, mid-statement. The hook now starts the
cycle itself (`open_message_cycle`), idle timer included.
"""

from __future__ import annotations

import threading
import time
from typing import Any

import pytest

from tests.backlog.conftest import pg_answer

# The scenario holds only when the two inserts report under a second
# apart (later, PostgreSQL flushes the second at once too) and the count
# is read while the sleep still runs. A slow runner can break either, so
# an attempt that did not meet them is run again rather than judged.
_ATTEMPTS = 3
_SLEEP = 15.0


@pytest.mark.backlog_fixed("RP-1116")
def test_a_busy_backends_held_counts_wait_until_it_is_idle(rust_pg: Any) -> None:
    """Measured against PostgreSQL 15.20: the second insert's count, held
    for the idle timer, is not visible while its backend sleeps (1), and is
    once the backend is idle (2)."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        for attempt in range(_ATTEMPTS):
            table = f"rp_busy_stats{attempt}"
            a.execute(f"create table {table}(x int)")
            try:
                time.sleep(1.2)
                sent = time.monotonic()
                a.execute(f"insert into {table} values (1)")  # flushed at once
                a.execute(f"insert into {table} values (2)")  # held: under 1 s since
                # The first flush came after `sent`, the second report
                # before now: under a second between them is assured.
                held = time.monotonic() - sent < 0.9
                sleeper = threading.Thread(target=lambda: a.execute(f"select pg_sleep({_SLEEP})"))
                sleeper.start()
                time.sleep(11.5)  # past the 10 s idle timer the backend no longer runs
                b.execute("select 1")  # a report of B's own
                count = f"select n_tup_ins from pg_stat_user_tables where relname = '{table}'"
                during = pg_answer(b, count)
                asleep = sleeper.is_alive()
                sleeper.join()
                after = pg_answer(b, count)
                if held and asleep:
                    assert (during, after) == (("ok", [(1,)]), ("ok", [(2,)]))
                    return
            finally:
                a.execute(f"drop table {table}")
        pytest.fail(
            f"in {_ATTEMPTS} attempts the inserts never reported under a second "
            "apart with the count read during the sleep"
        )
