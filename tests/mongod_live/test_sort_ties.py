"""Where documents whose sort keys are equal come out. mongod's sorter is not
stable, so the order depends on the plan that fed it, on whether an index gave
the order, and on the limit: each answer here is mongod 8.2's own.
"""

from __future__ import annotations

import random
from typing import Any

import pytest

from tests.mongod_live.conftest import same

DB = "sort_ties"
INDEXES = {
    "two": [[("a", 1)], [("b", 1)], [("b", 1), ("a", -1)]],
    "covers": [[("a", 1)], [("c", 1), ("b", 1), ("a", 1)]],
    "none": [],
}
COUNTED = {"n": {"$sum": 1, "window": {"documents": ["unbounded", "current"]}}}


@pytest.fixture(scope="module", autouse=True)
def _filled(rust_mongo: Any, mongod: Any) -> None:
    rng = random.Random(1)
    docs = [
        {
            "_id": i,
            "a": rng.randrange(20),
            "b": rng.randrange(4),
            "c": rng.randrange(5),
            **({"d": rng.randrange(3)} if rng.random() < 0.7 else {}),
        }
        for i in range(200)
    ]
    for client in (rust_mongo, mongod):
        client.drop_database(DB)
        for name, indexes in INDEXES.items():
            client[DB][name].insert_many(docs)
            for keys in indexes:
                client[DB][name].create_index(keys)


def _rows(client: Any, command: dict) -> list:
    return client[DB].command({**command, "cursor": {"batchSize": 1000}})["cursor"]["firstBatch"]


@pytest.mark.parametrize("limit", [0, 1, 2, 5, 20, 50, 150, 500])
@pytest.mark.parametrize("sort", [{"b": 1}, {"b": -1}, {"c": 1, "a": -1}, {"d": 1, "b": -1}])
@pytest.mark.parametrize("coll", list(INDEXES))
def test_a_limited_sort(rust_mongo: Any, mongod: Any, coll: str, sort: dict, limit: int) -> None:
    """Fewer documents than the limit come as an unlimited sort leaves them;
    a sort of index keys, below the FETCH, keeps mongod's heap too."""
    for match in ({"b": {"$lt": 3}, "c": {"$gt": 1}}, {"a": {"$gt": 5}, "b": 1}):
        find = {"find": coll, "filter": match, "sort": sort, "limit": limit, "batchSize": 1000}
        same(
            rust_mongo[DB].command(find)["cursor"]["firstBatch"],
            mongod[DB].command(find)["cursor"]["firstBatch"],
        )


@pytest.mark.parametrize(
    "stage",
    [
        {"$sort": {"b": 1}},
        {"$setWindowFields": {"sortBy": {"b": 1}, "output": COUNTED}},
        {"$setWindowFields": {"partitionBy": "$b", "sortBy": {"a": -1}, "output": COUNTED}},
        {"$setWindowFields": {"partitionBy": "$b", "output": {"n": {"$sum": 1}}}},
        # The partition's direction stands where `sortBy` names it again.
        {"$setWindowFields": {"partitionBy": "$a", "sortBy": {"a": -1}, "output": COUNTED}},
    ],
)
@pytest.mark.parametrize(
    "match", [{"a": {"$gt": 5}}, {"b": 1}, {"$or": [{"a": 3}, {"b": 2}]}, {"c": {"$in": [1, 3]}}]
)
@pytest.mark.parametrize("coll", list(INDEXES))
def test_an_order_an_index_gave_is_kept(
    rust_mongo: Any, mongod: Any, coll: str, match: dict, stage: dict
) -> None:
    command = {"aggregate": coll, "pipeline": [{"$match": match}, stage]}
    same(_rows(rust_mongo, command), _rows(mongod, command))


@pytest.mark.parametrize("seed", range(4))
def test_sorts_and_windows_at_random(rust_mongo: Any, mongod: Any, seed: int) -> None:
    rng = random.Random(seed)
    for _ in range(120):
        match = rng.choice(
            [
                {},
                {"a": {"$gt": rng.randrange(15)}},
                {"b": rng.randrange(4)},
                {"c": {"$in": [1, 3]}},
                {"$or": [{"a": 3}, {"b": 2}]},
                {"b": {"$lt": 3}, "c": {"$gt": 1}},
            ]
        )
        by = {k: rng.choice([1, -1]) for k in rng.sample("abcd", rng.choice([1, 1, 2]))}
        if rng.random() < 0.5:
            stages = [{"$sort": by}, *rng.choice([[], [{"$limit": 5}], [{"$limit": 50}]])]
        else:
            window: dict = {"sortBy": by, "output": COUNTED}
            if rng.random() < 0.5:
                window["partitionBy"] = f"${rng.choice('abcd')}"
            stages = [{"$setWindowFields": window}, *rng.choice([[], [{"$limit": 20}]])]
        command = {
            "aggregate": rng.choice(list(INDEXES)),
            "pipeline": [{"$match": match}, *stages],
        }
        assert _rows(rust_mongo, command) == _rows(mongod, command), command


def test_a_window_partitioned_by_its_own_sort_field(rust_mongo: Any, mongod: Any) -> None:
    def pattern(client: Any) -> Any:
        window = {"partitionBy": "$a", "sortBy": {"b": 1, "a": -1}, "output": COUNTED}
        plan = client[DB].command(
            {
                "explain": {
                    "aggregate": "none",
                    "pipeline": [{"$setWindowFields": window}],
                    "cursor": {},
                },
                "verbosity": "queryPlanner",
            }
        )
        stage = plan["stages"][0]["$cursor"]["queryPlanner"]["winningPlan"]
        return stage["sortPattern"]

    same(pattern(rust_mongo), pattern(mongod))
