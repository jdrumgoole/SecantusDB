"""`currentOp`'s `$ownOps` has one reading, for the privilege and for the rows.

A user without `inprog` may ask for their own operations. This server's
privilege check read a fraction as true and its listing read it as false, so
`$ownOps: 0.5` listed everyone's. mongod reads both as `trueValue` does.
Measured mongod 8.2.11, 2026-12-29.
"""

from __future__ import annotations

import time
from typing import Any

import pymongo
from bson import Int64
from bson.decimal128 import Decimal128

from tests.mongod_live.conftest import same
from tests.mongod_live.test_password_snipping import _as, _mongod_with_auth, _ours_with_auth

_VALUES = [
    True, 1, 1.0, 0.5, -0.5, float("nan"), float("inf"), Decimal128("0.5"), Decimal128("NaN"),
    Decimal128("1E+400"), Int64(2**63 - 1), "x", "", {}, [], False, 0, 0.0, -0.0,
    Decimal128("0"), None,
]  # fmt: skip


def _measured(host: str, port: int) -> list[Any]:
    with pymongo.MongoClient(host=host, port=port, directConnection=True) as boot:
        boot.admin.command({"createUser": "root", "pwd": "root-pw", "roles": ["root"]})
    with _as(host, port, "root", "root-pw") as root:
        for user, roles in (("owner", ["readWriteAnyDatabase"]), ("nobody", [])):
            root.admin.command({"createUser": user, "pwd": "pw", "roles": roles})
        root.shop.create_collection("c")
        with (
            _as(host, port, "owner", "pw") as owner,
            _as(host, port, "nobody", "pw") as nobody,
            owner.start_session() as session,
            session.start_transaction(),
        ):
            owner.shop.c.insert_one({"a": 1}, session=session)

            def users(client: Any, value: Any) -> Any:
                try:
                    rows = client.admin.command({"currentOp": 1, "$ownOps": value})["inprog"]
                except pymongo.errors.OperationFailure as refused:
                    return refused.code
                named = {u["user"] for r in rows for u in r.get("effectiveUsers", [])}
                return sorted(named), sum(r["type"] == "idleSession" for r in rows)

            # The open transaction is there to be seen by one who may.
            assert users(root, False)[1] == 1
            answers = [(repr(value), users(nobody, value)) for value in _VALUES]
            session.abort_transaction()
            return answers


def test_own_ops_never_lists_another_users_operations(tmp_path: Any) -> None:
    with _ours_with_auth(tmp_path / "store", member=True) as (host, port, _):
        ours = _measured(host, port)
    for value, answer in ours:
        assert answer in (13, (["nobody"], 0)), (value, answer)
    key = tmp_path / "key"
    key.write_text("ownops" * 8)
    key.chmod(0o400)
    with _mongod_with_auth("--replSet", "ownops", "--keyFile", str(key)) as (host, port, _):
        with pymongo.MongoClient(host=host, port=port, directConnection=True) as boot:
            boot.admin.command(
                "replSetInitiate",
                {"_id": "ownops", "members": [{"_id": 0, "host": f"{host}:{port}"}]},
            )
            while not boot.admin.command("hello").get("isWritablePrimary"):
                time.sleep(0.05)
        theirs = _measured(host, port)
    same(ours, theirs)
