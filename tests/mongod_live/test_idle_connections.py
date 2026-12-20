"""`currentOp` lists a connection that is running nothing, when asked to.

mongod gives every open connection a row: an operation's while it runs
one, and between commands a short one that says who is connected and
`active: false`. `currentOp` with `$all` and `$currentOp` with
`idleConnections` list those; this server listed running operations only,
so nothing could show who was connected. Its `opid` and `connectionId`
were int64 where mongod's are int32. Measured mongod 8.2.11, 2026-12-20;
found by the admin console's connections page.

Not compared: a driver's monitor connection, which mongod lists as a
running `hello` while it waits and this server lists as idle.
"""

from __future__ import annotations

from typing import Any

import pymongo

from tests.mongod_live.conftest import same


def _row_shape(row: dict[str, Any] | None) -> Any:
    """A row's fields in order, each with its type, and whether it is active."""
    if row is None:
        return None
    return {
        "fields": [(name, type(value).__name__) for name, value in row.items()],
        "active": row["active"],
        "appName": row.get("appName"),
        "desc is conn<connectionId>": row["desc"] == f"conn{row['connectionId']}",
    }


def _measured(client: Any) -> dict[str, Any]:
    host, port = client.address
    idle = pymongo.MongoClient(
        host=host, port=port, directConnection=True, maxPoolSize=1, appname="idle-probe"
    )
    asking = pymongo.MongoClient(
        host=host, port=port, directConnection=True, maxPoolSize=1, appname="asking"
    )
    try:
        # One pooled connection each: the address it has is its row's `client`.
        idle_at = idle.admin.command("whatsmyuri")["you"]
        asking_at = asking.admin.command("whatsmyuri")["you"]
        admin = asking.admin

        def of(rows: Any, at: str) -> Any:
            found = [row for row in rows if row.get("client") == at]
            assert len(found) <= 1, found
            return _row_shape(found[0] if found else None)

        def command(**options: Any) -> Any:
            return admin.command({"currentOp": 1, **options})["inprog"]

        def stage(**options: Any) -> Any:
            return list(admin.aggregate([{"$currentOp": options}]))

        listings = {
            "currentOp": command(),
            "currentOp $all": command(**{"$all": True}),
            "currentOp $all $ownOps": command(**{"$all": True, "$ownOps": True}),
            "$currentOp": stage(),
            "$currentOp idleConnections": stage(idleConnections=True),
            "$currentOp allUsers idleConnections": stage(allUsers=True, idleConnections=True),
            "$currentOp idleConnections: false": stage(allUsers=True, idleConnections=False),
        }
        return {
            name: {"the idle connection": of(rows, idle_at), "the asking one": of(rows, asking_at)}
            for name, rows in listings.items()
        }
    finally:
        idle.close()
        asking.close()


def test_a_connection_between_commands_has_a_row_when_asked_for(
    rust_mongo: Any, mongod: Any
) -> None:
    theirs = _measured(mongod)
    assert theirs["currentOp $all"]["the idle connection"] is not None, theirs
    assert theirs["currentOp"]["the idle connection"] is None, theirs
    same(_measured(rust_mongo), theirs)
