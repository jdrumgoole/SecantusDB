"""`top`'s record of the oplog a change stream reads, against mongod 8.2.11.

mongod counts one read of `local.oplog.rs` for a change stream's
`aggregate`, in `commands` (and `readLock`), whatever the stream's scope;
the getMores that wait on the stream count none (measured 2026-12-06).
Its own background readers also read the oplog, under `readLock` alone,
so the comparison is of `commands`, which only the stream moves (RM-1082
keeps those background reads open).
"""

from __future__ import annotations

from typing import Any


def _oplog_commands(client: Any) -> int:
    record = client.admin.command("top")["totals"].get("local.oplog.rs")
    return record["commands"]["count"] if record else 0


def _streams(client: Any) -> list[int]:
    coll = client.rm1082.events
    counts = []
    for watch in (coll.watch, client.rm1082.watch, client.watch):
        before = _oplog_commands(client)
        with watch() as stream:
            coll.insert_one({"a": 1})
            stream.next()
            stream.try_next()
        counts.append(_oplog_commands(client) - before)
    return counts


def test_a_change_stream_counts_one_read_of_the_oplog(rust_mongo: Any, mongod_rs: Any) -> None:
    assert _streams(mongod_rs) == [1, 1, 1]
    assert _streams(rust_mongo) == [1, 1, 1]
