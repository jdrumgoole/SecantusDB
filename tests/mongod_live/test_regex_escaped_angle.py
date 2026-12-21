"""An escaped `<` or `>` in a regex is the character, as PCRE reads it.

The Rust regex engines read `\\<` and `\\>` as the start and the end of a
word, so `{s: {$regex: "a\\<b"}}` found nothing in a collection holding
`"a<b"`, where mongod 8.2.11 finds it (measured 2026-12-20; found by the
admin console's oplog page, which escapes a namespace to filter by it).
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import same

_SUBJECTS = ["a<b", "a>b", "ab", "a b", "<b", "b>"]


def _found(client: Any, pattern: str) -> dict[str, Any]:
    coll = client["regex_angle"]["c"]
    coll.drop()
    coll.insert_many([{"_id": i, "s": s} for i, s in enumerate(_SUBJECTS)])
    return {
        "find": [d["s"] for d in coll.find({"s": {"$regex": pattern}}).sort("_id", 1)],
        "aggregate": [
            d["s"]
            for d in coll.aggregate(
                [
                    {"$match": {"$expr": {"$regexMatch": {"input": "$s", "regex": pattern}}}},
                    {"$sort": {"_id": 1}},
                ]
            )
        ],
    }


@pytest.mark.parametrize(
    "pattern", [r"a\<b", r"a\>b", r"a[\<\>]b", r"^\<b$", r"b\>$", r"\<", r"\>"]
)
def test_an_escaped_angle_bracket_matches_the_character(
    rust_mongo: Any, mongod: Any, pattern: str
) -> None:
    theirs = _found(mongod, pattern)
    assert theirs["find"], f"mongod matched nothing for {pattern!r}: the case measures nothing"
    same(_found(rust_mongo, pattern), theirs)
