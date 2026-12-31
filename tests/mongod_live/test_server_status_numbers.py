"""The numbers `serverStatus` reports, in mongod 8.2's own BSON types."""

from __future__ import annotations

from typing import Any

from tests.mongod_live.conftest import same


def test_the_batched_delete_counters_are_ints(rust_mongo: Any, mongod: Any) -> None:
    """An int while it fits one (mongod 8.2.11, 2026-12-31); this server
    answered longs."""
    answers = []
    for client in (rust_mongo, mongod):
        client.drop_database("status_numbers")
        coll = client.status_numbers.c
        coll.insert_many([{"_id": i} for i in range(25)])
        coll.delete_many({})
        section = client.admin.command("serverStatus")["batchedDeletes"]
        assert section["docs"] >= 25, section
        answers.append({k: type(v).__name__ for k, v in section.items()})
    ours, theirs = answers
    same(ours, theirs)
