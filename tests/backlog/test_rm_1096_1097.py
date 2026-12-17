"""A multi-document transaction too large for the storage engine's cache
(RM-1096, RM-1097): how it is refused, and mongod's
`transactionTooLargeForCacheThreshold`, which decides whether it is.

Both servers run with a 256 MB cache, so a transaction of 1 MB documents
reaches the limit in seconds. On both, WiredTiger rolls back the oldest
transaction once the cache is stuck. Where that happens differs and is not
compared: after 20 to 180 MB on mongod 8.2.11 (measured 2026-12-08), and
about 50 MB here (2026-12-09). What is compared is the answer: its kind,
code, labels and wording, and what the transaction is afterwards. Until
2026-12-09 ours was refused by the storage layer's dirty budget instead:
WiredTiger never got to roll it back, because a statement's catalog checks
waited in eviction on a session beside the transaction's.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import pytest
from pymongo.errors import OperationFailure

from tests.backlog.conftest import _replica_set, rust_mongo_server

THRESHOLD = "transactionTooLargeForCacheThreshold"
#: mongod's `kTransactionTooLargeForCache` (`wiredtiger_error_util.cpp`).
TOO_LARGE = "transaction is too large and will not fit in the storage engine cache"


@pytest.fixture(scope="module")
def small_mongod() -> Iterator[Any]:
    """A single-node replica set with a 256 MB WiredTiger cache."""
    yield from _replica_set(extra_args=("--wiredTigerCacheSizeGB", "0.25"))


@pytest.fixture(scope="module")
def small_rust(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Any]:
    """A `secantusd-mdb` with a 256 MB cache."""
    with rust_mongo_server(tmp_path_factory.mktemp("rm-1096"), "--cache-size", "256M") as c:
        yield c


def _oversized_transaction(client: Any) -> dict:
    """Insert 1 MB documents ten at a time in one transaction until refused,
    then try to commit. The answer's shape, with nothing that depends on
    where the refusal came."""
    db = client["rm1096"]
    db.drop_collection("big")
    db.create_collection("big")
    with client.start_session() as s:
        s.start_transaction()
        try:
            for i in range(0, 1000, 10):
                docs = [{"_id": j, "pad": "x" * (1024 * 1024)} for j in range(i, i + 10)]
                reply = db.command("insert", "big", documents=docs, session=s)
                errors = reply.get("writeErrors")
                if errors:
                    first = errors[0]
                    out = {
                        "kind": "writeError",
                        "code": first["code"],
                        "too large": TOO_LARGE in first["errmsg"],
                        "n == index": reply["n"] == first["index"],
                        "labels": reply.get("errorLabels"),
                    }
                    try:
                        s.commit_transaction()
                        out["commit"] = "committed"
                    except OperationFailure as e:
                        out["commit"] = (e.code, e.details.get("errorLabels"))
                    return out
            s.commit_transaction()
            return {"kind": "committed"}
        except OperationFailure as e:
            return {
                "kind": "command error",
                "code": e.code,
                "codeName": e.details.get("codeName"),
                "labels": e.details.get("errorLabels"),
            }


@pytest.mark.backlog_fixed("RM-1096")
def test_an_oversized_transaction_is_a_write_error(small_rust: Any, small_mongod: Any) -> None:
    """mongod reports the refusal as the failing insert's `writeError` 388,
    unlabelled, and the transaction is gone (a commit is NoSuchTransaction).
    We answered `InternalError` (1) with a Rust debug dump of the error.

    Run with the threshold at 0, so that every cache-pressure rollback is
    the too-large one. At the default 0.75 which of the two answers a
    rollback gets is a race, on mongod 8.2.11 as on this server: the share
    of the cache's dirty leaf bytes the transaction holds when WiredTiger
    rolls it back. Under CPU load (12 spinning processes and 6 runs at once,
    2026-12-15) mongod answered the retryable WriteConflict (112) in 6 of
    about 2,100 runs, from a store with 0.1 to 0.6 MB dirty before it, and
    this server in 2 of about the same, one of them measured: 19.9 MB of
    transaction in 27.5 MB of dirty leaf bytes (0.725), 7.5 MB of it
    other pages the earlier runs left to be evicted. The default's
    arithmetic is pinned by the storage crate's own tests and the
    threshold's by the tests below; this one compares the answer's shape."""

    def too_large(client: Any) -> dict:
        client.admin.command({"setParameter": 1, THRESHOLD: 0})
        try:
            return _oversized_transaction(client)
        finally:
            client.admin.command({"setParameter": 1, THRESHOLD: 0.75})

    refused = {
        "kind": "writeError",
        "code": 388,
        "too large": True,
        "n == index": True,
        "labels": None,
        "commit": (251, ["TransientTransactionError"]),
    }
    # The same race moves WHERE mongod meets the rollback: inside the insert
    # (a `writeError`, `handleError`'s answer for a transaction's failing
    # write) or outside it, in the command's own reads, which nothing
    # converts, so the command fails with 388 itself (seen once under a gate
    # run's load, 2026-12-17; 0 in 14 runs under six spinning processes). The
    # reference's measurement is made again, up to five times, when it is that
    # one named answer; any other answer fails the test, and this server's
    # must be the `writeError`, whatever mongod's run did.
    outside = {
        "kind": "command error",
        "code": 388,
        "codeName": "TransactionTooLargeForCache",
        "labels": None,
    }
    for _ in range(5):
        mongod = too_large(small_mongod)
        if mongod != outside:
            break
    assert mongod == refused, mongod
    assert too_large(small_rust) == refused


def _parameter(client: Any) -> list:
    out: list = [
        client.admin.command({"getParameter": {"showDetails": True}, THRESHOLD: 1})[THRESHOLD]
    ]
    try:
        for value in (1.5, -0.5, "0.5", True, None, 0, 1, 0.75):
            try:
                reply = client.admin.command({"setParameter": 1, THRESHOLD: value})
                out.append(("was", reply["was"]))
            except OperationFailure as e:
                out.append((e.code, e.details.get("errmsg")))
        out.append(client.admin.command({"getParameter": 1, THRESHOLD: 1})[THRESHOLD])
    finally:
        client.admin.command({"setParameter": 1, THRESHOLD: 0.75})
    return out


@pytest.mark.backlog_fixed("RM-1097")
def test_the_threshold_is_a_parameter(small_rust: Any, small_mongod: Any) -> None:
    """mongod 8.2 registers `transactionTooLargeForCacheThreshold`: a number
    from 0 to 1, default 0.75, settable at startup and at runtime. We
    refused the name (72)."""
    assert _parameter(small_rust) == _parameter(small_mongod)


@pytest.mark.backlog_fixed("RM-1097")
def test_threshold_one_makes_it_a_write_conflict(small_rust: Any, small_mongod: Any) -> None:
    """At 1 the error is off: the same rollback is a retryable WriteConflict
    (112, TransientTransactionError), as mongod's `throwAppropriateException`
    decides it. We answered TransactionTooLargeForCache whatever the share."""

    def at_one(client: Any) -> dict:
        client.admin.command({"setParameter": 1, THRESHOLD: 1.0})
        try:
            return _oversized_transaction(client)
        finally:
            client.admin.command({"setParameter": 1, THRESHOLD: 0.75})

    mongod = at_one(small_mongod)
    assert mongod == {
        "kind": "command error",
        "code": 112,
        "codeName": "WriteConflict",
        "labels": ["TransientTransactionError"],
    }
    assert at_one(small_rust) == mongod
