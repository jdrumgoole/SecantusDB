"""A connection whose user is dropped is logged out, and what it may see
of other connections follows mongod.

mongod's session holds the user record it logged in against. When that
record is gone, or a user of the same name has been made since, the
connection's next command "requires authentication" and
`connectionStatus` lists nobody. This server went on treating the
connection as that user: with no roles after a drop, and with the NEW
user's roles after a drop and a create, so a login to a removed account
took on whatever the account of the same name was given later. Measured
mongod 8.2.11, 2026-12-20; found by the admin console's users page.

Also here, since they need access control on both servers: the refusal to
kill another user's cursor, and which idle connections `currentOp` lists
for whom.
"""

from __future__ import annotations

from typing import Any

import pymongo
import pymongo.errors

from tests.mongod_live.conftest import same
from tests.mongod_live.test_password_snipping import (
    _UUID,
    _as,
    _mongod_with_auth,
    _ours_with_auth,
)


def _answer(act: Any) -> Any:
    try:
        return act()
    except pymongo.errors.OperationFailure as refused:
        details = refused.details or {}
        return (details.get("code"), _UUID.sub("<session>", str(details.get("errmsg"))))


def _after(root: Any, host: str, port: int, change: str) -> dict[str, Any]:
    """What a connection logged in as `v` is answered after `change`."""
    admin = root.admin
    read = [{"role": "read", "db": "shop"}]
    admin.command({"createUser": "v", "pwd": "pw", "roles": read})
    v = _as(host, port, "v", "pw")
    try:
        before = v.shop.c.count_documents({})
        if change == "roles taken away":
            admin.command({"updateUser": "v", "roles": []})
        elif change == "password changed":
            admin.command({"updateUser": "v", "pwd": "other"})
        else:
            admin.command({"dropUser": "v"})
        if change == "dropped and made again":
            admin.command({"createUser": "v", "pwd": "pw", "roles": read})
        if change == "dropped and made again with more":
            admin.command({"createUser": "v", "pwd": "pw", "roles": ["root"]})
        return {
            "before": before,
            "find": _answer(
                lambda: v.shop.command({"find": "c", "filter": {}})["cursor"]["firstBatch"]
            ),
            "connectionStatus": _answer(lambda: v.admin.command("connectionStatus")["authInfo"]),
            "insert": _answer(lambda: v.shop.command({"insert": "c", "documents": [{}]})["n"]),
            "usersInfo": _answer(lambda: len(v.admin.command({"usersInfo": 1})["users"])),
            "ping": _answer(lambda: v.admin.command("ping")["ok"]),
        }
    finally:
        v.close()
        _answer(lambda: admin.command({"dropUser": "v"}))


_CHANGES = (
    "dropped",
    "dropped and made again",
    "dropped and made again with more",
    "roles taken away",
    "password changed",
)


def _idle_rows(asking: Any, at: str) -> list[dict[str, Any]]:
    def listed(rows: Any) -> Any:
        found = [row for row in rows if row.get("client") == at]
        return [
            {"active": row["active"], "effectiveUsers": row.get("effectiveUsers")} for row in found
        ]

    return {
        "currentOp $all": _answer(
            lambda: listed(asking.admin.command({"currentOp": 1, "$all": True})["inprog"])
        ),
        "currentOp $all $ownOps": _answer(
            lambda: listed(
                asking.admin.command({"currentOp": 1, "$all": True, "$ownOps": True})["inprog"]
            )
        ),
        "$currentOp idleConnections": _answer(
            lambda: listed(asking.admin.aggregate([{"$currentOp": {"idleConnections": True}}]))
        ),
        "$currentOp allUsers idleConnections": _answer(
            lambda: listed(
                asking.admin.aggregate(
                    [{"$currentOp": {"allUsers": True, "idleConnections": True}}]
                )
            )
        ),
    }


def _measured(host: str, port: int, pid: int | None) -> dict[str, Any]:
    boot = pymongo.MongoClient(host=host, port=port, directConnection=True)
    boot.admin.command({"createUser": "root", "pwd": "root-pw", "roles": ["root"]})
    boot.close()
    root = _as(host, port, "root", "root-pw")
    try:
        if pid is not None:
            answering = root.admin.command("serverStatus")["pid"]
            assert answering == pid, f"pid {answering} answers on port {port}, not our mongod"
        root.shop.c.insert_one({"_id": 1})
        out: dict[str, Any] = {change: _after(root, host, port, change) for change in _CHANGES}

        # Two connections of one user, and root: who is shown whose idle one.
        root.admin.command(
            {"createUser": "r", "pwd": "pw", "roles": [{"role": "read", "db": "shop"}]}
        )
        one = pymongo.MongoClient(
            host=host, port=port, directConnection=True, maxPoolSize=1, username="r", password="pw"
        )
        two = pymongo.MongoClient(
            host=host, port=port, directConnection=True, maxPoolSize=1, username="r", password="pw"
        )
        try:
            two_at = two.admin.command("whatsmyuri")["you"]
            one.admin.command("ping")
            out["a user's other connection, asked by that user"] = _idle_rows(one, two_at)
            out["a user's connection, asked by root"] = _idle_rows(root, two_at)

            # A cursor root opened, killed by a user who may read the collection.
            root.shop.c.insert_many([{"k": i} for i in range(5)])
            opened = root.shop.command({"find": "c", "batchSize": 1})["cursor"]["id"]
            code, message = _answer(
                lambda: one.shop.command({"killCursors": "c", "cursors": [opened]})
            )
            out["killCursors of another user's cursor"] = (
                code,
                message.replace(str(opened), "<cursor>"),
            )
        finally:
            one.close()
            two.close()
        return out
    finally:
        root.close()


def test_a_dropped_user_is_logged_out_of_its_open_connections(tmp_path: Any) -> None:
    with _ours_with_auth(tmp_path / "store") as (host, port, pid):
        ours = _measured(host, port, pid)
    with _mongod_with_auth() as (host, port, pid):
        theirs = _measured(host, port, pid)
    assert theirs["dropped and made again with more"]["find"][0] == 13, theirs
    assert theirs["roles taken away"]["connectionStatus"]["authenticatedUsers"], theirs
    same(ours, theirs)
