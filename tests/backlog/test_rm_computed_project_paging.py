"""Gap test for a computed `$project` behind a `$skip` or `$limit`, compared
with mongod 8.2.11."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer


def _stages(client: Any) -> dict:
    client.drop_database("rmcpp")
    db = client.rmcpp
    db.c.insert_many([{"_id": n, "a": n} for n in range(1, 4)])

    def names(page: dict) -> Any:
        pipeline = [page, {"$project": {"k": "$a"}}]
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
            verbosity="queryPlanner",
        )
        return [next(iter(stage)) for stage in reply.get("stages", [])]

    return {
        "limit": mongo_answer(lambda: names({"$limit": 2})),
        "skip": mongo_answer(lambda: names({"$skip": 1})),
    }


@pytest.mark.backlog("RM-920")
def test_a_computed_project_behind_paging_stays_in_the_pipeline(
    rust_mongo: Any,
    mongod: Any,
) -> None:
    """mongod 8.2.11 lists a `$cursor` and the `$project`; this server takes
    the `$project` into the query."""
    assert _stages(rust_mongo) == _stages(mongod)
