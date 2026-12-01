"""A divergence found while making a batched deleteMany test a document
again after a yield (RM-501, 2026-11-13), measured against mongod 8.2.11:
a delete's profile entry counts no yields.

The reference is mongod, asked live (`mongod_rs`, a one-member replica set);
the Rust server is `secantusd-mdb` (`rust_mongo`).
"""

from __future__ import annotations

import threading
import time
from typing import Any

import pytest

from tests.mongod_live.test_interrupts import DB, SLOW, Slow


def _delete_many_yields(client: Any) -> Any:
    """The profile entry's `numYield` for a deleteMany of three documents
    that each take half a second to test."""
    slow = Slow(client)
    slow.seed(3, 0.5)
    slow.run({"profile": 2})
    try:
        slow.run({"delete": "c", "deletes": [{"q": SLOW, "limit": 0}]})
    finally:
        slow.run({"profile": 0})
    entries = slow.run({"find": "system.profile", "filter": {"op": "remove", "ns": f"{DB}.c"}})
    slow.run({"drop": "system.profile"})
    found = entries["cursor"]["firstBatch"]
    return found[-1].get("numYield") if found else None


@pytest.mark.backlog_fixed("RM-609")
def test_a_delete_many_profile_entry_counts_its_yields(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod's executor yields once its yield period (10 ms) has passed,
    before a `work()` call: a deleteMany of three slow documents yields
    before staging the second and third, before the call that finds the
    end, and between the documents of the batch it deletes, which it
    splits once the batch has run `batchedDeletesTargetBatchTimeMS` (5 ms):
    `numYield: 5`. This server's profile entry for a delete said 0, a
    literal, and its batch did not split on time (RM-609)."""
    theirs = _delete_many_yields(mongod_rs)
    assert theirs == 5, theirs
    assert _delete_many_yields(rust_mongo) == theirs


def _yields_after_a_lock_wait(client: Any) -> list:
    """The profile entries' `numYield` for deletes of three documents, each
    held up 0.3 s by `fsyncLock` before it ran, and whether each waited."""
    db = client[DB]
    out = []
    for _ in range(3):
        db.lock_wait.drop()
        db.lock_wait.insert_many([{"_id": i, "a": 1} for i in range(3)])
        db.command("profile", 2)
        client.admin.command("fsync", lock=True)
        unlock = threading.Timer(0.3, client.admin.command, args=("fsyncUnlock",))
        unlock.start()
        began = time.monotonic()
        try:
            db.command({"delete": "lock_wait", "deletes": [{"q": {"a": 1}, "limit": 0}]})
        finally:
            unlock.join()
            db.command("profile", 0)
        waited = time.monotonic() - began >= 0.25
        entries = db.system.profile.find({"op": "remove", "ns": f"{DB}.lock_wait"})
        out.append(([e.get("numYield") for e in entries], waited))
        db.system.profile.drop()
    db.lock_wait.drop()
    return out


@pytest.mark.backlog_fixed("RM-609")
def test_a_wait_for_a_lock_is_no_yield(rust_mongo: Any, mongod_rs: Any) -> None:
    """mongod's yield clock starts when the plan executor is made, after
    the statement took its locks: a delete held up by `fsyncLock` yields as
    one that was not. This server's clock started when the command came in,
    so the wait was a yield, and so was any 10 ms a slow build took to get
    as far as the executor (`numYield: 6` for the slow deleteMany above, on
    a busy CI runner, PR #3349)."""
    theirs = _yields_after_a_lock_wait(mongod_rs)
    assert theirs == [([0], True)] * 3, theirs
    assert _yields_after_a_lock_wait(rust_mongo) == theirs
