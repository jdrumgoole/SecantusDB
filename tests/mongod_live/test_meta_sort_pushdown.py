"""A `$sort` with a metadata key in front of stages that read some fields:
mongod 8.2.11 adds the key's computed field to the projection it pushes down,
which its own field paths refuse (16410), in the command's pipeline, in the
sub-pipelines it plans as queries, and in their explains (measured
2026-12-29)."""

from __future__ import annotations

from typing import Any

import pytest
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same

_KINDS = ("randVal", "searchScore", "vectorSearchScore")
_PROJECT: dict = {"$project": {"a": 1}}


def _shapes(kind: str) -> dict[str, tuple[str, list]]:
    sort: dict = {"$sort": {"a": 1, "s": {"$meta": kind}}}
    both = [sort, _PROJECT]

    def union(coll: str, sub: list) -> dict:
        return {"$unionWith": {"coll": coll, "pipeline": sub}}

    def lookup(coll: str, sub: list) -> dict:
        return {"$lookup": {"from": coll, "pipeline": sub, "as": "r"}}

    return {
        "command": ("c", both),
        "leading_key": ("c", [{"$sort": {"s": {"$meta": kind}}}, _PROJECT]),
        "no_projection": ("c", [sort]),
        "limit": ("c", [sort, {"$limit": 3}, _PROJECT]),
        "group": ("c", [sort, {"$group": {"_id": "$a"}}]),
        "count": ("c", [sort, {"$count": "n"}]),
        "reads_it": ("c", [sort, {"$project": {"a": 1, "m": {"$meta": kind}}}]),
        "view": ("v", both),
        "missing": ("nosuch", both),
        "lookup": ("c", [lookup("c", both)]),
        "lookup_of_nothing": ("c", [{"$match": {"a": 77}}, lookup("c", both)]),
        "lookup_in_lookup": ("c", [lookup("c", [lookup("c", both)])]),
        "lookup_missing": ("c", [lookup("nosuch", both)]),
        "union": ("c", [union("c", both)]),
        "union_of_a_view": ("c", [union("v", both)]),
        "union_missing": ("c", [union("nosuch", both)]),
        "union_takes_the_project": ("c", [union("c", [sort]), _PROJECT]),
        "union_not_reached": ("c", [union("c", both), {"$limit": 1}]),
        "union_reached": ("c", [union("c", both), {"$limit": 7}]),
        "union_in_a_facet": ("c", [{"$facet": {"x": [union("c", both)]}}]),
        "facet": ("c", [{"$facet": {"x": both}}]),
    }


@pytest.mark.parametrize("kind", _KINDS)
@pytest.mark.parametrize("shape", sorted(_shapes("randVal")))
def test_a_metadata_sort_under_a_projection(
    rust_mongo: Any, mongod: Any, shape: str, kind: str
) -> None:
    coll, pipeline = _shapes(kind)[shape]

    def ask(client: Any) -> dict:
        client.drop_database("metasortpush")
        db = client.metasortpush
        db.c.insert_many([{"_id": i, "a": i % 2, "b": i} for i in range(6)])
        db.command("create", "v", viewOn="c", pipeline=[{"$match": {"b": {"$gte": 0}}}])
        aggregate = {"aggregate": coll, "pipeline": pipeline, "cursor": {}}
        out: dict = {}
        for name in ("run", "queryPlanner", "executionStats"):
            try:
                if name == "run":
                    reply = db.command(aggregate)
                    out[name] = len(reply["cursor"]["firstBatch"])
                else:
                    db.command({"explain": aggregate, "verbosity": name})
                    out[name] = "explained"
            except OperationFailure as e:
                out[name] = [e.code, (e.details or {}).get("errmsg")]
        client.drop_database("metasortpush")
        return out

    same(ask(rust_mongo), ask(mongod))
