"""What a refused read leaves in `system.profile`, and the locks it counts."""

from __future__ import annotations

from typing import Any

import pytest

_COMMANDS: dict[str, dict] = {
    "find": {"find": "c", "filter": {}},
    "find of an unknown operator": {"find": "c", "filter": {"$bad": 1}},
    "aggregate": {"aggregate": "c", "pipeline": [], "cursor": {}},
    "count": {"count": "c"},
    "distinct": {"distinct": "c", "key": "a"},
    "distinct of an unknown field": {"distinct": "c", "key": "a", "bogus": 1},
    "distinct of no key": {"distinct": "c"},
    "distinct of a wrong key": {"distinct": "c", "key": 1},
    "distinct of a wrong query": {"distinct": "c", "key": "a", "query": 1},
    "distinct of no collection": {"distinct": ""},
    "mapReduce of an unknown field": {"mapReduce": "c", "bogus": 1},
    "mapReduce of a wrong map": {"mapReduce": "c", "map": 1},
    "compact of an unknown field": {"compact": "c", "bogus": 1},
    "dataSize of no collection": {"dataSize": "nodot"},
    "dataSize of no collection, half a range": {"dataSize": "nodot", "min": {"a": 1}},
}


def _profiled(client: Any, name: str, slowms: int) -> tuple:
    db = client[f"refused{slowms}".replace("-", "m")]
    client.drop_database(db.name)
    db.c.insert_one({"_id": 1, "a": 1})
    db.command("profile", 2, slowms=slowms)
    try:
        reply = db.command(_COMMANDS[name], check=False)
    finally:
        db.command("profile", 0, slowms=100)
    entries = [
        (
            e["op"],
            e.get("errCode"),
            {kind: counts["acquireCount"] for kind, counts in e["locks"].items()},
        )
        for e in db.system.profile.find({"ns": f"{db.name}.c"})
    ]
    return reply.get("code"), entries


@pytest.mark.parametrize("slowms", [100_000, -1])
@pytest.mark.parametrize("name", list(_COMMANDS))
def test_a_read_is_profiled_with_its_locks(
    rust_mongo: Any, mongod: Any, name: str, slowms: int
) -> None:
    """mongod takes one more global lock for a read whose `Slow query` line is
    written as well, and a `distinct` refused for its fields has an entry."""
    expected = _profiled(mongod, name, slowms)
    assert _profiled(rust_mongo, name, slowms) == expected
