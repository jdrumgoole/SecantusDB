"""What a `$rankFusion` reports once it runs as the stages mongod desugars it
into (RM-830, 2026-12-14), and what is left, compared with a live mongod."""

from __future__ import annotations

import re
from typing import Any

import pytest

MEMORY = (
    "maxTotalMemoryUsageBytes",
    "maxFunctionMemoryUsageBytes",
    "totalOutputDataSizeBytes",
    "totalDataSizeSortedBytesEstimate",
    "maxAccumulatorMemoryUsageBytes",
)

SORT_A = [{"$sort": {"x": 1}}]
SORT_B = [{"$match": {"x": {"$gt": 2}}}, {"$sort": {"y": -1, "x": 1}}, {"$limit": 4}]
SORT_C = [{"$sort": {"s": 1, "_id": -1}}]


def _fusion(pipelines: dict, **options: Any) -> dict:
    return {"$rankFusion": {"input": {"pipelines": pipelines}, **options}}


def _stats(client: Any, pipeline: list, n: int = 6) -> list:
    """The memory figures of every stage, in order, those of a `$unionWith`'s
    pipeline in line."""
    client.drop_database("rm830f")
    db = client.rm830f
    db.d.insert_many(
        [
            {"_id": i, "x": i, "y": (i * 7) % 5, "s": f"str{i % 4}" * (1 + i % 3)}
            for i in range(1, n + 1)
        ]
    )
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": pipeline, "cursor": {}},
        verbosity="executionStats",
    )
    out: list = []

    def walk(stages: list) -> None:
        for stage in stages:
            name = next(iter(stage))
            figures = {k: v for k, v in stage.items() if k in MEMORY}
            if figures:
                out.append((name, figures))
            if name == "$unionWith":
                walk(stage[name]["pipeline"])

    walk(reply["stages"])
    return out


FUSIONS = {
    "plain": [_fusion({"a": SORT_A, "b": SORT_B})],
    "details": [_fusion({"a": SORT_A, "b": SORT_B}, scoreDetails=True)],
    "weights": [_fusion({"a": SORT_A, "b": SORT_B}, combination={"weights": {"a": 2, "b": 0.5}})],
    "three": [_fusion({"a": SORT_A, "b": SORT_B, "c": SORT_C}, scoreDetails=True)],
    "one": [_fusion({"a": SORT_A})],
}


@pytest.mark.backlog_fixed("RM-830")
@pytest.mark.parametrize("n", [6, 25])
@pytest.mark.parametrize("name", sorted(FUSIONS))
def test_a_rank_fusions_stages_report_their_memory_as_mongod_does(
    rust_mongo: Any, mongod: Any, name: str, n: int
) -> None:
    """mongod 8.2.11 counts the documents its `$rankFusion` desugars into: the
    window of each input (`maxTotalMemoryUsageBytes`), the `$group` and its
    output, and the `$sort` of the score (`totalDataSizeSortedBytesEstimate`),
    each a storage the stages before it built. This server ran the fusion in
    code of its own and reported the window 1158 against 2152, the group's
    `docs` 1470 against 3096, and no sort at all."""
    pipeline = FUSIONS[name]
    want = _stats(mongod, pipeline, n)
    assert want and _stats(rust_mongo, pipeline, n) == want


def _user_desugared(client: Any) -> list:
    wrap = {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}

    def rank(name: str) -> list:
        return [
            wrap,
            {
                "$_internalSetWindowFields": {
                    "sortBy": {"order": 1},
                    "output": {name + "_rank": {"$rank": {}}},
                }
            },
            {
                "$addFields": {
                    name + "_score": {"$divide": [1, {"$add": ["$" + name + "_rank", 60]}]}
                }
            },
        ]

    pipeline = [
        *SORT_A,
        *rank("a"),
        {"$unionWith": {"coll": "d", "pipeline": [*SORT_B, *rank("b")]}},
        {
            "$group": {
                "_id": "$docs._id",
                "docs": {"$first": "$docs"},
                "a_score": {"$max": {"$ifNull": ["$a_score", 0]}},
            }
        },
    ]
    return _stats(client, pipeline)


@pytest.mark.backlog_fixed("RM-830")
def test_a_window_a_score_and_a_union_ahead_of_a_group_keep_the_held_root(
    rust_mongo: Any, mongod: Any
) -> None:
    """The stages of a fusion written out: a per-document stage right behind
    an internal window, and a `$unionWith` between the windows and the
    `$group`, each used to drop the storage a `$first` of the wrapped root
    holds (mongod 8.2.11: `docs` 3096; this server 1470)."""
    want = _user_desugared(mongod)
    assert want and _user_desugared(rust_mongo) == want


SCORE_FUSION = {
    "$scoreFusion": {
        "input": {
            "pipelines": {
                "a": [{"$score": {"score": "$x"}}],
                "b": [
                    {"$match": {"x": {"$lt": 5}}},
                    {"$score": {"score": {"$multiply": ["$x", 2]}}},
                ],
            },
            "normalization": "none",
        }
    }
}


@pytest.mark.backlog_fixed("RM-10007")
def test_a_score_fusions_group_and_sort_report_their_memory_as_mongod_does(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11's `$scoreFusion` desugars into a `$group` (its
    `maxAccumulatorMemoryUsageBytes` 4002 / 3250, `totalOutputDataSizeBytes`
    8242 for six documents) and a `$sort` of 7254; this server runs it in code
    of its own and reports neither."""
    want = _stats(mongod, [SCORE_FUSION])
    assert want and _stats(rust_mongo, [SCORE_FUSION]) == want


@pytest.mark.backlog_fixed("RM-10008")
def test_a_sort_behind_a_rank_fusion_counts_the_storage_the_fusion_left(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: `[<fusion>, {$sort: {y: 1, _id: 1}}, {$limit: 3}]`
    sorts 1854 bytes: the fusion's closing `$replaceRoot` takes the `docs` a
    `$first` held, which is that document's own storage (its metadata, and
    the cache the `$group`'s read of `docs._id` filled, which a stage that
    writes to it clones). This server counted the BSON alone, 567, then 1470
    with the storage but not the cache it cloned."""
    pipeline = [FUSIONS["plain"][0], {"$sort": {"y": 1, "_id": 1}}, {"$limit": 3}]
    want = _stats(mongod, pipeline)
    assert want and _stats(rust_mongo, pipeline) == want


@pytest.mark.backlog_fixed("RM-10009")
@pytest.mark.parametrize("fusion", ["plain", "details", "three"])
def test_a_match_behind_a_rank_fusion_moves_in_front_of_its_closing_stages(
    rust_mongo: Any, mongod: Any, fusion: str
) -> None:
    """mongod 8.2.11 moves a `$match` on `y` behind a `$rankFusion` ahead of
    the fusion's score stages (rewritten to `docs.y`, past the `$sort`), so
    its `$sort` counts the four documents that match, 5564 bytes, not six;
    this server ran the `$match` last and sorted all six, 8346. A `$match`
    behind a user's `$sort` moves too, and the stages are listed as mongod
    lists them."""
    pipeline = [FUSIONS[fusion][0], {"$match": {"y": {"$gt": 1}}}]
    want = _stats(mongod, pipeline)
    assert want and _stats(rust_mongo, pipeline) == want
    behind_a_sort = [FUSIONS[fusion][0], {"$sort": {"y": 1}}, {"$match": {"y": {"$gt": 1}}}]
    want = _stats(mongod, behind_a_sort)
    assert want and _stats(rust_mongo, behind_a_sort) == want
    for verbosity in ("queryPlanner", "executionStats"):
        want = _listing(mongod, pipeline, verbosity)
        assert want and _listing(rust_mongo, pipeline, verbosity) == want


@pytest.mark.backlog_fixed("RM-10009")
def test_a_match_behind_a_score_fusion_moves_in_front_of_its_closing_stages(
    rust_mongo: Any, mongod: Any
) -> None:
    """The same for a `$scoreFusion`: mongod 8.2.11 moves the `$match` as far
    as the `$replaceRoot` that merges the documents into the group's output,
    past the exclusion `$project`, `$setMetadata` and `$sort` behind it."""
    pipeline = [SCORE_FUSION, {"$match": {"y": {"$gt": 1}}}]
    want = _stats(mongod, pipeline)
    assert want and _stats(rust_mongo, pipeline) == want
    # With `scoreDetails` the stages list alike; their sort's size is RM-10011's.
    for fusion, verbosity in ((SCORE_FUSION, "executionStats"), (SCORE_DETAILS, "queryPlanner")):
        pipeline = [fusion, {"$match": {"y": {"$gt": 1}}}]
        want = _listing(mongod, pipeline, verbosity)
        assert want and _listing(rust_mongo, pipeline, verbosity) == want


def _listing(client: Any, pipeline: list, verbosity: str) -> list:
    """The stages `explain` lists, each as its name, spec and `nReturned`
    (the `$cursor`'s plan left out), those of a `$unionWith` in line."""
    client.drop_database("rm830l")
    db = client.rm830l
    db.d.insert_many(
        [{"_id": i, "x": i, "y": (i * 7) % 5, "s": f"str{i % 4}"} for i in range(1, 7)]
    )
    reply = db.command(
        "explain", {"aggregate": "d", "pipeline": pipeline, "cursor": {}}, verbosity=verbosity
    )
    out: list = []

    def walk(stages: list) -> None:
        for stage in stages:
            name = next(iter(stage))
            if name == "$cursor":
                out.append((name, stage.get("nReturned")))
                continue
            if name == "$unionWith":
                out.append((name, stage.get("nReturned")))
                walk(stage[name]["pipeline"])
                continue
            spec = {k: v for k, v in stage.items() if k != "executionTimeMillisEstimate"}
            out.append((name, str(spec)))

    walk(reply["stages"])
    return out


def _union_names(client: Any) -> list:
    client.drop_database("rm830u")
    db = client.rm830u
    db.d.insert_many([{"_id": i, "x": i, "y": (i * 7) % 5} for i in range(1, 7)])
    reply = db.command(
        "explain",
        {
            "aggregate": "d",
            "pipeline": [
                {"$limit": 1},
                {"$unionWith": {"coll": "d", "pipeline": [FUSIONS["plain"][0]]}},
            ],
            "cursor": {},
        },
        verbosity="executionStats",
    )
    names: list = []

    def walk(stages: list) -> None:
        for stage in stages:
            names.append(next(iter(stage)))
            if "$unionWith" in stage:
                walk(stage["$unionWith"]["pipeline"])

    for stage in reply["stages"]:
        if "$unionWith" in stage:
            walk(stage["$unionWith"]["pipeline"])
    return names


@pytest.mark.backlog_fixed("RM-10010")
def test_a_union_with_a_rank_fusion_lists_the_stages_it_desugars_into(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11 lists (under `executionStats`) a `$rankFusion` inside a
    `$unionWith`'s pipeline as the stages it desugars into, the `$unionWith`
    of its second input too, behind a `$cursor`; this server listed that
    inner pipeline as the user wrote it (`$match`, `$sort`, `$limit`)."""
    want = _union_names(mongod)
    assert want and _union_names(rust_mongo) == want


SCORE_DETAILS = {
    "$scoreFusion": {
        "input": SCORE_FUSION["$scoreFusion"]["input"],
        "scoreDetails": True,
    }
}


@pytest.mark.backlog_fixed("RM-10011")
def test_a_score_fusion_with_details_counts_the_sort_it_closes_with(
    rust_mongo: Any, mongod: Any
) -> None:
    """mongod 8.2.11: a `$scoreFusion` with `scoreDetails: true` sorts 27536
    bytes for six documents; this server counted 26888, 108 a document less.
    The `combination` object the details hold is an `ExpressionObject` of
    constants that the optimizer folds into a `$const` over a document its
    `evaluate` built field by field (the 237 bytes of `{method: "average"}`,
    not the 129 of a `Value` over its BSON), and one with a custom expression
    holds more (340 bytes, 146 a document beyond the 194 of its BSON)."""
    want = _stats(mongod, [SCORE_DETAILS])
    assert want and _stats(rust_mongo, [SCORE_DETAILS]) == want
    custom = _fusion_with_combination(
        {"method": "expression", "expression": {"$sum": ["$$a", "$$b"]}}
    )
    want = _stats(mongod, [custom])
    assert want and _stats(rust_mongo, [custom]) == want


def _fusion_with_combination(combination: dict) -> dict:
    return {
        "$scoreFusion": {
            "input": SCORE_FUSION["$scoreFusion"]["input"],
            "combination": combination,
            "scoreDetails": True,
        }
    }


def _facet_stats(client: Any) -> list:
    client.drop_database("rm830g")
    db = client.rm830g
    db.d.insert_many(
        [{"_id": i, "x": i, "y": (i * 7) % 5, "s": f"str{i % 4}"} for i in range(1, 7)]
    )
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": [{"$facet": {"f": [FUSIONS["plain"][0]]}}], "cursor": {}},
        verbosity="executionStats",
    )
    return re.findall(
        r"'(?:maxAccumulatorMemoryUsageBytes|totalOutputDataSizeBytes|"
        r"totalDataSizeSortedBytesEstimate|maxTotalMemoryUsageBytes)': [^,}]*",
        str(reply["stages"]),
    )


@pytest.mark.backlog_fixed("RM-10012")
def test_a_rank_fusion_inside_a_facet_reports_the_memory_of_its_desugared_stages(
    rust_mongo: Any, mongod: Any
) -> None:
    """A `$rankFusion` inside a `$facet` ran in the bespoke fusion code of
    `secantus-core`, not the stages mongod desugars it into. On mongod 8.2.11
    the first input's window counts 2190 (its rank holds the sort key as the
    value, not an array), the `$unionWith` of the second input lists its own
    stages with theirs (a window of 2550), and the query computes the sort
    key (`SORT_KEY_GENERATOR` over the `COLLSCAN`)."""
    want = _facet_stats(mongod)
    assert want and _facet_stats(rust_mongo) == want
    want = _facet_listing(mongod)
    assert want and _facet_listing(rust_mongo) == want


def _facet_listing(client: Any) -> str:
    """The whole explain of the facet, less its timings."""
    client.drop_database("rm830h")
    db = client.rm830h
    db.d.insert_many(
        [{"_id": i, "x": i, "y": (i * 7) % 5, "s": f"str{i % 4}"} for i in range(1, 7)]
    )
    reply = db.command(
        "explain",
        {"aggregate": "d", "pipeline": [{"$facet": {"f": [FUSIONS["plain"][0]]}}], "cursor": {}},
        verbosity="executionStats",
    )
    return re.sub(
        r"'(executionTimeMillis(Estimate)?|optimizationTimeMillis)': \d+", "", str(reply["stages"])
    )
