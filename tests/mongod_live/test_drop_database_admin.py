"""`dropDatabase` on `admin` is refused.

mongod keeps `admin`, where the users and roles are: code 20, "Dropping the
'admin' database is prohibited." This server answered `{ok: 1}` and dropped
it, so `listDatabases` no longer listed it. Measured mongod 8.2.11,
2026-12-21; found by the admin console's maintenance page.
"""

from __future__ import annotations

from typing import Any

from tests.mongod_live.conftest import mongo_answer, same


def _measured(client: Any) -> dict[str, Any]:
    client["admin"]["kept"].drop()
    client["admin"]["kept"].insert_one({"_id": 1})
    return {
        "dropDatabase": mongo_answer(lambda: client["admin"].command({"dropDatabase": 1})),
        "by the driver's helper": mongo_answer(lambda: client.drop_database("admin")),
        "what was in it": list(client["admin"]["kept"].find()),
        "still listed": "admin" in client.list_database_names(),
    }


def test_the_admin_database_is_not_dropped(rust_mongo: Any, mongod: Any) -> None:
    theirs = _measured(mongod)
    assert theirs["what was in it"] == [{"_id": 1}], theirs
    same(_measured(rust_mongo), theirs)
