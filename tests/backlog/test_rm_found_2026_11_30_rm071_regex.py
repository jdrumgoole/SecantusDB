"""Divergences found while running a `$regex` in SBE (RM-071, 2026-11-30),
measured against mongod 8.2.11, which each test asks live."""

from __future__ import annotations

import re
from typing import Any

import pytest
from bson.regex import Regex


def _matched(client: Any) -> dict[str, tuple]:
    """What each spelling of a regex's options matches. The stored options
    are sorted, as pymongo's `Regex` sends them; the query's are text."""
    coll = client["rm929"].c
    coll.drop()
    coll.insert_many([{"_id": 1, "s": Regex("ab", "im")}, {"_id": 2, "s": Regex("ab", "i")}])
    out = {}
    for options in ("im", "mi", "iim", "i", "ii"):
        query = {"s": {"$regex": "ab", "$options": options}}
        found = [d["_id"] for d in coll.find(query).sort("_id", 1)]
        out[options] = (found, coll.count_documents(query))
    return out


@pytest.mark.backlog_fixed("RM-929")
def test_a_regex_equals_only_one_with_its_options_as_written(rust_mongo: Any, mongod: Any) -> None:
    """mongod 8.2.11 compares a regex's options as text: `mi` and `iim` are
    not a stored `im`. This server sorted and deduplicated them first."""
    assert _matched(rust_mongo) == _matched(mongod)


def _slot_plan(client: Any, query: dict) -> tuple[str, str]:
    db = client["rm930"]
    db.c.drop()
    db.c.insert_one({"s": "x"})
    pipeline = [{"$match": query}, {"$count": "n"}]
    cmd = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    reply = db.command("explain", cmd, verbosity="queryPlanner")
    planner = reply.get("queryPlanner") or reply["stages"][0]["$cursor"]["queryPlanner"]
    plan = planner["winningPlan"]["slotBasedPlan"]
    return plan["slots"], re.sub(r'@"[^"]*"', "@<uuid>", plan["stages"])


@pytest.mark.backlog_fixed("RM-930")
@pytest.mark.parametrize("size", [150, 159, 160, 161, 200])
@pytest.mark.parametrize("char", ["b", "\u00e9"])
def test_a_long_constant_of_a_slot_program_is_cut(
    rust_mongo: Any, mongod: Any, size: int, char: str
) -> None:
    """mongod 8.2.11 prints the first 160 bytes of a longer string, regex or
    field name, and the first 150 of an `InList` string of 160 or more. This
    server printed strings and field names whole."""
    text = char * (size // len(char.encode()))
    queries: list[dict] = [
        {"s": text},
        {"s": Regex(text, "i")},
        {"s": {"$in": [text, "x"]}},
        {"d." + text: 1},
    ]
    for query in queries:
        assert _slot_plan(rust_mongo, query) == _slot_plan(mongod, query)


PARSED = [
    {"s": {"$regex": "ab", "$options": ""}},
    {"s": {"$regex": Regex("ab", "i")}},
    {"s": {"$regex": Regex("ab"), "$options": "si"}},
    {"s": {"$nin": [Regex("ab", "i")]}},
    {"s": {"$not": {"$in": [Regex("ab")]}}},
    {"s": {"$not": {"$regex": Regex("ab", "i")}}},
    {"s": {"$not": {"$regex": "ab", "$options": ""}}},
    {"s": {"$elemMatch": {"$regex": Regex("ab", "i")}}},
    {"$or": [{"s": {"$regex": "ab", "$options": ""}}, {"b": 1}]},
    {"$nor": [{"s": {"$nin": [Regex("ab")]}}, {"b": 1}]},
]


@pytest.mark.backlog_fixed("RM-931")
@pytest.mark.parametrize("query", PARSED, ids=str)
def test_parsed_query_takes_a_regex_apart(rust_mongo: Any, mongod: Any, query: dict) -> None:
    """mongod 8.2.11 lists a `$regex` as its pattern, with `$options` only
    where there are some, and a `$nin` of one regex as its `$not`. This
    server listed each as the command gave it."""

    def parsed(client: Any) -> Any:
        client["rm931"].c.insert_one({"s": "x"})
        return client["rm931"].c.find(query).explain()["queryPlanner"]["parsedQuery"]

    assert parsed(rust_mongo) == parsed(mongod)
