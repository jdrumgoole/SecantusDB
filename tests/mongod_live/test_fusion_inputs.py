"""What `$rankFusion` and `$scoreFusion` make of their input pipelines, against
a live mongod (8.2.11, 2026-12-29): the order they run and are listed in, and
which of the things wrong with them is refused first."""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

SORT = {"$sort": {"a": -1}}
UP = {"$sort": {"a": 1}}
BAD_SORT = {"$sort": {"a": 7}}
GROUP = {"$group": {"_id": 1}}
MATCH = {"$match": {}}
UNKNOWN = {"$nope": 1}


def _score(expr: Any) -> dict[str, Any]:
    return {"$score": {"score": expr}}


def _fusion(stage: str, pipelines: dict[str, Any], **combination: Any) -> dict[str, Any]:
    given: dict[str, Any] = {"pipelines": pipelines}
    if stage == "$scoreFusion":
        given["normalization"] = "none"
    more = {"combination": combination} if combination else {}
    return {stage: {"input": given, **more, "scoreDetails": True}}


NESTED = _fusion("$rankFusion", {"q": [SORT]})
ONE, OTHER = _score("$$x"), _score({"$add": 1, "$b": 1})
INPUTS: list[dict[str, Any]] = [
    {"z": [SORT, {"$limit": 2}], "b": [UP, {"$limit": 2}]},
    {"z": [_score("$a"), {"$limit": 2}], "b": [_score({"$multiply": ["$a", 2]}), {"$limit": 2}]},
    {},
    {"a": []},
    {"a": [], "b": [GROUP, SORT]},
    {"a": [GROUP, SORT], "b": []},
    {"a": [GROUP]},
    {"a": [GROUP, SORT]},
    {"b": [MATCH], "a": [GROUP, SORT]},
    {"z": [GROUP], "b": [MATCH]},
    {"a": [_score(1), SORT]},
    {"a": [GROUP, _score(1), SORT]},
    {"a": [NESTED]},
    {"a": [NESTED, SORT, GROUP]},
    {"a": [SORT, NESTED]},
    {"a": [GROUP, NESTED, SORT]},
    {"a": [BAD_SORT], "b": [GROUP]},
    {"a": [GROUP], "b": [BAD_SORT]},
    {"a": [BAD_SORT, GROUP]},
    {"a": [UNKNOWN]},
    {"z": [GROUP], "a": [UNKNOWN]},
    {"b": [ONE], "a": [OTHER]},
    {"a": [ONE], "b": [OTHER]},
    {"b": [SORT, {"$limit": -1}], "a": [SORT, {"$skip": -1}]},
    {"z": 5, "$b": [SORT]},
]


@pytest.fixture(scope="module")
def filled(rust_mongo: Any, mongod: Any) -> Any:
    for client in (rust_mongo, mongod):
        client["fusion_inputs"]["c"].insert_many([{"_id": i, "a": i} for i in range(3)])
    return rust_mongo, mongod


def _both(filled: Any, *pipeline: Any, **options: Any) -> None:
    command = {"aggregate": "c", "pipeline": list(pipeline), "cursor": {}, **options}

    def run(client: Any) -> Any:
        db = client["fusion_inputs"]
        return mongo_answer(lambda: db.command(command)["cursor"]["firstBatch"])

    same(*(run(client) for client in filled))


@pytest.mark.parametrize("inputs", INPUTS, ids=repr)
@pytest.mark.parametrize("stage", ["$rankFusion", "$scoreFusion"])
def test_an_input(filled: Any, stage: str, inputs: Any) -> None:
    read = {"$project": {"d": {"$meta": "scoreDetails"}, "s": {"$meta": "score"}}}
    _both(filled, _fusion(stage, inputs), read)


@pytest.mark.parametrize(
    ("names", "weighted"),
    [
        (["z", "b"], ["c"]),
        (["abc", "abd", "xyz"], ["abe"]),
        (["xyz", "abd", "abc"], ["ab", "xy"]),
        (["one"], ["two"]),
        (["b", "a", "c"], ["zz"]),
        (["z", "b"], ["z", "b", "c", "a"]),
    ],
)
def test_a_weight_of_no_input(filled: Any, names: list[str], weighted: list[str]) -> None:
    inputs = {name: [SORT] for name in names}
    _both(filled, _fusion("$rankFusion", inputs, weights=dict.fromkeys(weighted, 1)))


EXPRESSIONS: list[Any] = [
    "$$x",
    "$$given",
    "$",
    {"$nope": 1},
    {"$divide": [1]},
    {"$add": [1, {"$let": {"vars": {"q": 1}, "in": "$$z"}}]},
    {"$let": {"vars": {"q": 1}, "in": "$$q"}},
    {"$getField": 1},
]


@pytest.mark.parametrize("expr", EXPRESSIONS, ids=repr)
def test_a_score_expression(filled: Any, expr: Any) -> None:
    bound = {"let": {"given": 5}}
    _both(filled, _score(expr), {"$project": {"s": {"$meta": "score"}}}, **bound)
    _both(filled, _fusion("$scoreFusion", {"a": [_score(expr)]}), **bound)
    combined = _fusion("$scoreFusion", {"a": [_score(1)]}, method="expression", expression=expr)
    _both(filled, combined, **bound)


FIELDS: list[Any] = [
    1,
    "a",
    "$a",
    None,
    ["a"],
    {"$concat": ["a", "b"]},
    {"$literal": "a"},
    {"field": "a", "input": "$$ROOT"},
    {"input": "$b", "field": "a"},
]


@pytest.mark.parametrize("field", FIELDS, ids=repr)
def test_a_listed_get_field(filled: Any, field: Any) -> None:
    """The shorthand is listed with the document it reads, and a
    `$scoreFusion` runs its expression as listed."""

    def listed(client: Any) -> Any:
        stages = [{"$limit": 1}, {"$addFields": {"z": {"$getField": field}}}]
        command = {"aggregate": "c", "pipeline": stages, "cursor": {}}
        return client["fusion_inputs"].command("explain", command)["stages"][-1]["$addFields"]

    same(*(mongo_answer(lambda c=client: listed(c)) for client in filled))
