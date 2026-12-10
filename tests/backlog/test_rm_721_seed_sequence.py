"""RM-721: an upsert's field order follows the thread's absl seed sequence.

mongod seeds the table an upsert's equalities go into from a thread-local
counter every absl table on the connection thread shares (`NextSeed`, a step
of `0xad53` a draw), so the order depends on how many tables the connection's
other commands allocated. Measured on mongod 8.2.11 (macOS arm64,
2026-12-10, `tasks/backlog-rust-mongodb.md`): an upsert that inserts draws
four seeds (its table the last), `find_one({"i": i})` (no projection) two. One iteration of
the two is six draws, a step of `6 * 0xad53 = 2 (mod 8)` in the seed bits
that decide the order, so the connection's parity never changes and the
orders repeat every four upserts. A server that draws one seed an upsert
flips that bit every time and alternates strictly.
"""

from __future__ import annotations

from typing import Any

import pymongo
import pytest

_EQUALITIES = {"a": 1, "b": 2, "c": 3, "d": 4}


def _replay(uri: str, name: str, n: int = 24) -> list[tuple[str, ...]]:
    """`n` upserts of four equalities, each read back by a `find_one` on
    its own `i`, over ONE connection."""
    client = pymongo.MongoClient(uri, maxPoolSize=1)
    try:
        coll = client["rm721"][name]
        coll.drop()
        client["rm721"].create_collection(name)
        orders = []
        for i in range(n):
            coll.update_one({**_EQUALITIES, "i": i}, {"$set": {"x": 1}}, upsert=True)
            doc = coll.find_one({"i": i})
            orders.append(tuple(k for k in doc if k not in ("x", "_id")))
        return orders
    finally:
        client.close()


def _uri(client: Any) -> str:
    client.admin.command("ping")
    host, port = client.address
    return f"mongodb://{host}:{port}/?directConnection=true"


@pytest.mark.backlog_fixed("RM-721")
def test_upsert_orders_repeat_with_the_threads_seed_period(rust_mongo: Any, mongod: Any) -> None:
    # mongod can draw one seed more during an update now and then (about one
    # in twenty-five, unexplained), which shifts the sequence; the server
    # models the steady draws, so it is held to the exact period and mongod
    # to the shape that period gives.
    # (The first upsert follows the collection's creation, whose draws are
    # not modelled: it is left out.)
    ours = _replay(_uri(rust_mongo), "seq")[1:]
    assert all(ours[i] == ours[i + 4] for i in range(len(ours) - 4)), ours
    assert any(ours[i] == ours[i + 1] for i in range(len(ours) - 1)), ours

    theirs = _replay(_uri(mongod), "seq")[1:]
    assert any(theirs[i] == theirs[i + 1] for i in range(len(theirs) - 1)), theirs
