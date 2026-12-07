"""`top`'s record of the reads mongod's FTDC collector makes, against 8.2.11.

The collector samples `local.oplog.rs`, `config.transactions` and
`config.image_collection` once a period (1 s by default) and takes each
collection twice for a sample; `top` counts both under `readLock` alone,
with no client asking (measured 2026-12-07: 20 reads in 10 s, none with
collection disabled). Its `latencyStats` do not move (RM-1082).
"""

from __future__ import annotations

import time
from typing import Any


def _oplog(client: Any) -> dict[str, int]:
    record = client.admin.command("top")["totals"].get("local.oplog.rs", {})
    return {k: record[k]["count"] for k in ("readLock", "commands", "queries") if k in record}


def _growth(client: Any) -> tuple[bool, int, int]:
    before = _oplog(client)
    time.sleep(3.5)
    after = _oplog(client)
    grew = after.get("readLock", 0) - before.get("readLock", 0)
    return (
        grew >= 4,
        after.get("commands", 0) - before.get("commands", 0),
        after.get("queries", 0) - before.get("queries", 0),
    )


def test_ftdc_reads_the_oplog_under_read_lock_alone(rust_mongo: Any, mongod_rs: Any) -> None:
    assert _growth(mongod_rs) == (True, 0, 0)
    assert _growth(rust_mongo) == (True, 0, 0)
