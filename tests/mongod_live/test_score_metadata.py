"""Where the score a `$score`, a `$rankFusion` or a `$scoreFusion` gives a
document goes, against a live mongod (8.2.11, 2026-12-29): into each pipeline
of a `$facet`, where it is no field of a document, and with the documents a
`$unionWith` adds, each with the score of its own pipeline."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

SCORE = {"$score": {"score": "$a"}}
DETAILS = {"$score": {"score": "$a", "scoreDetails": True}}
WINDOW = {"$setWindowFields": {"sortBy": {"a": 1}, "output": {"r": {"$sum": 1}}}}
RANKS = {"$rankFusion": {"input": {"pipelines": {"q": [{"$sort": {"a": 1}}]}}}}
SCORES = {"$scoreFusion": {"input": {"normalization": "none", "pipelines": {"q": [SCORE]}}}}
GROUP = [{"$group": {"_id": "$a"}}, {"$sort": {"_id": 1}}]


def _union(*stages: Any) -> dict[str, Any]:
    return {"$unionWith": {"coll": "c", "pipeline": list(stages)}}


HEADS: dict[str, list[Any]] = {
    "score": [SCORE],
    "details": [DETAILS],
    "window, score": [WINDOW, SCORE],
    "score, sort": [SCORE, {"$sort": {"a": -1}}],
    "score, group": [SCORE, *GROUP],
    "rankFusion": [RANKS],
    "scoreFusion": [SCORES],
    "none": [{"$match": {}}],
}
SUBS: dict[str, list[Any]] = {
    "score": [SCORE],
    "details": [DETAILS],
    "none": [{"$match": {}}],
    "rankFusion": [RANKS],
    "nested": [_union(SCORE)],
    "nested behind a limit": [{"$limit": 1}, _union(SCORE), {"$project": {"a": 1}}],
    "score, group": [SCORE, *GROUP],
    "score, window": [SCORE, WINDOW],
}
READERS: dict[str, Any] = {
    "project": lambda m: [{"$project": {"m": m}}],
    "behind a limit": lambda m: [{"$limit": 20}, {"$project": {"m": m}}],
    "group": lambda m: [{"$group": {"_id": None, "q": {"$push": m}}}],
    "facet": lambda m: [
        {
            "$facet": {
                "x": [{"$addFields": {"m": m}}],
                "y": [{"$match": {"a": 1}}, {"$project": {"m": m}}],
                "z": [{"$match": {}}],
            }
        }
    ],
    "another score": lambda m: [{"$limit": 20}, SCORE, {"$project": {"m": m}}],
    "sort": lambda m: [{"$sort": {"m": m, "_id": 1}}, {"$project": {"a": 1}}],
}
KINDS = ["score", "scoreDetails", "sortKey"]


@pytest.fixture(scope="module")
def filled(rust_mongo: Any, mongod: Any) -> Any:
    for client in (rust_mongo, mongod):
        client["score_metadata"]["c"].insert_many([{"_id": i, "a": i} for i in range(3)])
    return rust_mongo, mongod


def _compare(filled: Any, pipeline: list[Any]) -> None:
    command = {"aggregate": "c", "pipeline": pipeline, "cursor": {}}
    ours, theirs = (
        mongo_answer(
            lambda db=client["score_metadata"]: db.command(command)["cursor"]["firstBatch"]
        )
        for client in filled
    )
    same(ours, theirs)


@pytest.mark.parametrize("kind", KINDS)
@pytest.mark.parametrize("head", HEADS)
def test_a_reader(filled: Any, head: str, kind: str) -> None:
    for read in READERS.values():
        _compare(filled, [*HEADS[head], *read({"$meta": kind})])


@pytest.mark.parametrize("sub", SUBS)
@pytest.mark.parametrize("head", HEADS)
def test_the_scores_a_union_adds(filled: Any, head: str, sub: str) -> None:
    for kind in KINDS[:2]:
        for read in READERS.values():
            _compare(filled, [*HEADS[head], _union(*SUBS[sub]), *read({"$meta": kind})])
