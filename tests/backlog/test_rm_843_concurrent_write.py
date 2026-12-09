"""RM-843: a write waits for a running write's whole statement.

mongod 8.2.11 (measured 2026-11-28 on macOS arm64; the item records
`mongo:8.2.11` Linux alike): a `deleteMany` whose one document takes about
two seconds to test and match (`n: 0`) lets an `update` of that document,
sent 0.7 s in, through at once (`nModified: 1`). The delete tests the
document again after its yield, finds `n` changed and deletes nothing
(`n: 0`). This server (0.5.3-beta.199) answered the update after the delete,
`nModified: 0`, and the delete deleted the document (`n: 1`): fixed by the
collection lock's `IX` mode (2026-12-09). Still open: a scan that yields
reads on at a new snapshot (the last test).

The test counts outcomes, never a duration.
"""

from __future__ import annotations

import threading
import time
from typing import Any

import pytest

from tests.mongod_live.test_interrupts import SLOW_EXPR, Slow


def _outcome(client: Any) -> dict:
    slow = Slow(client)
    slow.seed(1)
    out: dict = {}

    def delete() -> None:
        out["delete"] = slow.run(
            {
                "delete": "c",
                "deletes": [{"q": {"$and": [{"$expr": SLOW_EXPR}, {"n": 0}]}, "limit": 0}],
            }
        )

    thread = threading.Thread(target=delete)
    thread.start()
    time.sleep(0.7)
    update = slow.run({"update": "c", "updates": [{"q": {"_id": 0}, "u": {"$set": {"n": 1}}}]})
    thread.join()
    return {
        "nModified": update["nModified"],
        "deleted": out["delete"]["n"],
        "left": slow.state(),
    }


@pytest.mark.backlog_fixed("RM-843")
def test_an_update_does_not_wait_for_a_running_delete_many(rust_mongo: Any, mongod_rs: Any) -> None:
    theirs = _outcome(mongod_rs)
    assert theirs == {"nModified": 1, "deleted": 0, "left": (1, 1)}, theirs
    assert _outcome(rust_mongo) == theirs


def _two_updates(client: Any) -> dict:
    """An `updateMany` that takes about two seconds to test its one document,
    and a plain `$inc` of that document sent 0.7 s in (RM-843, slice 0)."""
    slow = Slow(client)
    slow.seed(1)
    out: dict = {}
    thread = threading.Thread(
        target=lambda: out.update(
            slow=slow.run(
                {
                    "update": "c",
                    "updates": [
                        {"q": {"$expr": SLOW_EXPR}, "u": {"$inc": {"n": 10}}, "multi": True}
                    ],
                }
            )
        )
    )
    thread.start()
    time.sleep(0.7)
    quick = slow.run({"update": "c", "updates": [{"q": {"_id": 0}, "u": {"$inc": {"n": 1}}}]})
    done_quick = time.monotonic()
    thread.join()
    done_slow = time.monotonic()
    return {
        "quick": quick["nModified"],
        "slow": out["slow"]["nModified"],
        "n": slow.run({"find": "c", "filter": {}})["cursor"]["firstBatch"][0]["n"],
        "quick_first": done_quick < done_slow,
    }


@pytest.mark.backlog_fixed("RM-843")
def test_two_updates_of_one_document_both_apply_the_second_to_the_fresh_image(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11: the `$inc` is admitted during the `updateMany`'s scan;
    after its yield the `updateMany` fetches the document again, finds it
    still matches and applies its `$inc` to the fresh image: both modify, n
    is 11."""
    theirs = _two_updates(mongod_rs)
    assert theirs == {"quick": 1, "slow": 1, "n": 11, "quick_first": True}, theirs
    assert _two_updates(rust_mongo) == theirs


def _insert_during(client: Any) -> dict:
    slow = Slow(client)
    slow.seed(1)
    out: dict = {}
    thread = threading.Thread(
        target=lambda: out.update(
            slow=slow.run(
                {
                    "update": "c",
                    "updates": [
                        {"q": {"$expr": SLOW_EXPR}, "u": {"$inc": {"n": 1}}, "multi": True}
                    ],
                }
            )
        )
    )
    thread.start()
    time.sleep(0.7)
    inserted = slow.run({"insert": "c", "documents": [{"_id": 99, "n": 0, "outer": 0, "inner": 0}]})
    done_insert = time.monotonic()
    thread.join()
    done_slow = time.monotonic()
    return {
        "inserted": inserted["n"],
        "modified": out["slow"]["nModified"],
        "insert_first": done_insert < done_slow,
        "left": slow.state(),
    }


@pytest.mark.backlog_fixed("RM-843")
def test_an_insert_does_not_wait_for_a_running_update_many(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod 8.2.11: an insert into the collection lands while an
    `updateMany` is still testing its document."""
    for client in (mongod_rs, rust_mongo):
        outcome = _insert_during(client)
        assert outcome["inserted"] == 1 and outcome["insert_first"] is True, outcome


@pytest.mark.backlog("RM-843")
def test_an_update_many_reaches_a_document_inserted_during_its_yield(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11 (measured 2026-12-09, the plan's slice 0): after its
    yield the `updateMany`'s collection scan reads at a new snapshot and
    reaches the document inserted meanwhile, so both documents are
    modified. (The plan had it the other way round.)"""
    theirs = _insert_during(mongod_rs)
    assert (theirs["modified"], theirs["left"]) == (2, (2, 2)), theirs
    ours = _insert_during(rust_mongo)
    assert (ours["modified"], ours["left"]) == (theirs["modified"], theirs["left"]), ours


def _two_delete_manys(client: Any) -> tuple:
    slow = Slow(client)
    slow.seed(4, 0.5)
    outs: list = [None, None]

    def run(i: int) -> None:
        outs[i] = slow.run({"delete": "c", "deletes": [{"q": {"$expr": SLOW_EXPR}, "limit": 0}]})[
            "n"
        ]

    first = threading.Thread(target=run, args=(0,))
    second = threading.Thread(target=run, args=(1,))
    first.start()
    time.sleep(0.4)
    second.start()
    first.join()
    second.join()
    return (sum(outs), slow.state())


@pytest.mark.backlog_fixed("RM-843")
def test_two_overlapping_delete_manys_delete_each_document_once(
    rust_mongo: Any, mongod_rs: Any
) -> None:
    """mongod 8.2.11: whichever deletes a document first counts it; the
    other skips it (`ensureStillMatches`, or the write conflict retried), so
    the two `n` sum to the document count and none is left."""
    theirs = _two_delete_manys(mongod_rs)
    assert theirs == (4, (0, 0)), theirs
    assert _two_delete_manys(rust_mongo) == theirs
