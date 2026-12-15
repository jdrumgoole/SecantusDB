"""An aggregate whose `$skip` takes every document a `$limit` ahead of it
passes returns nothing (mongod 8.2.11, 2026-12-15, RM-1101).

mongod's optimizer turns `[{$limit: 5}, {$skip: 7}]` into a plan that is a
`LIMIT` of 0 over a `SKIP`, which answers end-of-input without reading. This
server folded the pair into a query with a limit of 0 -- which it reads as no
limit at all -- and returned the 33 documents behind the skip. Compared are
the documents each server returns, over 40 of them.
"""

from __future__ import annotations

import uuid
from typing import Any

import pytest

from tests.mongod_live.conftest import same

_L = lambda n: {"$limit": n}  # noqa: E731
_S = lambda n: {"$skip": n}  # noqa: E731
_AF = {"$addFields": {"w": 1}}

PIPELINES: dict[str, list[dict]] = {
    "limit_skip_equal": [_L(5), _S(5)],
    "limit_skip_past": [_L(5), _S(7)],
    "limit_skip_past_every_document": [_L(5), _S(50)],
    "limit_skip_one_short": [_L(5), _S(4)],
    "two_skips_take_it": [_L(5), _S(2), _S(3)],
    "smaller_limit_wins": [_L(5), _L(3), _S(3)],
    "skip_before_the_limit": [_S(2), _L(5), _S(5)],
    "limit_skip_then_limit": [_L(5), _S(5), _L(3)],
    "limit_skip_then_transform": [_L(5), _S(5), _AF],
    "transform_between": [_L(5), _AF, _S(7)],
    "match_ahead": [{"$match": {"y": {"$lt": 2}}}, _L(5), _S(7)],
    "sort_ahead": [{"$sort": {"x": -1}}, _L(5), _S(7)],
    "sort_behind_the_limit": [_L(5), {"$sort": {"x": -1}}, _S(2)],
    "skip_limit_skip": [_S(1), _L(5), _S(5), _S(2)],
}


def _run(client: Any, pipeline: list[dict]) -> list[dict]:
    c = client["limit_then_skip"]["c" + uuid.uuid4().hex[:10]]
    c.insert_many([{"_id": i, "x": i % 17, "y": i % 3} for i in range(40)])
    return list(c.aggregate(pipeline))


@pytest.mark.parametrize("name", list(PIPELINES))
def test_a_skip_past_a_limit_returns_as_mongod(rust_mongo: Any, mongod: Any, name: str) -> None:
    same(_run(rust_mongo, PIPELINES[name]), _run(mongod, PIPELINES[name]))
