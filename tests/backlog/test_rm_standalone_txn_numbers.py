"""A standalone server refuses a `txnNumber` (RM-10003, found probing
`--standalone` against mongod 8.2.11 without `--replSet`).

mongod's `initializeOperationSessionInfo` refuses any command that carries a
`txnNumber` on a server that is no replica set member or mongos: error 20,
IllegalOperation, "Transaction numbers are only allowed on a replica set
member or mongos". It answers after the type parse of the field and before
the envelope's own checks (a `txnNumber` with no `lsid` is 20 too); the
commands that take no transaction number answer 50889 first and the commands
that kill sessions run.
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest
from bson import SON, Binary, Int64

from tests.backlog.conftest import mongo_answer, rust_mongo_server


def _answers(client: Any) -> list[tuple]:
    lsid = {"id": Binary(uuid.uuid4().bytes, 4)}
    n = Int64(1)
    doc = [{"_id": 1}]
    cases: list[tuple[str, SON]] = [
        ("p", SON([("insert", "t"), ("documents", doc), ("lsid", lsid), ("txnNumber", n)])),
        (
            "p",
            SON(
                [
                    ("insert", "t"),
                    ("documents", doc),
                    ("lsid", lsid),
                    ("txnNumber", n),
                    ("startTransaction", True),
                    ("autocommit", False),
                ]
            ),
        ),
        ("p", SON([("insert", "t"), ("documents", doc), ("txnNumber", n)])),
        ("p", SON([("insert", "t"), ("documents", doc), ("lsid", lsid), ("txnNumber", Int64(0))])),
        ("p", SON([("insert", "t"), ("documents", doc), ("lsid", lsid), ("txnNumber", True)])),
        ("p", SON([("count", "t"), ("lsid", lsid), ("txnNumber", n)])),
        ("p", SON([("find", "t"), ("lsid", lsid), ("txnNumber", n), ("autocommit", False)])),
        ("p", SON([("nosuchcommand", 1), ("lsid", lsid), ("txnNumber", n)])),
        ("admin", SON([("commitTransaction", 1), ("lsid", lsid), ("txnNumber", n)])),
        ("admin", SON([("abortTransaction", 1), ("lsid", lsid), ("txnNumber", n)])),
        ("admin", SON([("ping", 1), ("lsid", lsid), ("txnNumber", n)])),
        ("admin", SON([("hello", 1), ("lsid", lsid), ("txnNumber", n)])),
        ("admin", SON([("killSessions", []), ("lsid", lsid), ("txnNumber", n)])),
        ("admin", SON([("killAllSessions", []), ("lsid", lsid), ("txnNumber", n)])),
        ("p", SON([("insert", "t"), ("documents", [{"_id": 2}]), ("lsid", lsid)])),
    ]
    return [mongo_answer(lambda d=d, c=c: client[d].command(c)) for d, c in cases]


def _shape(answers: list[tuple]) -> list[tuple]:
    """Errors whole; a reply by its `ok`, which is all these commands share."""
    return [a if a[0] == "err" else ("ok",) for a in answers]


@pytest.mark.backlog_fixed("RM-10003")
def test_a_standalone_server_refuses_a_txn_number(mongod: Any, tmp_path: Any) -> None:
    """Every case answers as a standalone mongod 8.2.11 does."""
    want = _shape(_answers(mongod))
    assert want[0][:2] == ("err", 20)
    with rust_mongo_server(tmp_path / "store", "--standalone", direct=True) as ours:
        got = _shape(_answers(ours))
    assert got == want
