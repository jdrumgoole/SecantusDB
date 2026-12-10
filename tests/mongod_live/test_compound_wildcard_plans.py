"""A compound wildcard index as mongod plans and creates it (RM-1111).

mongod 8.2.11 expands `{y: 1, $**: 1}` into one entry per queried path
(`{y, $_path, x}`) and one that names no path (`{y, $_path}`, read for `y`
alone); an index led by the wildcard field has only the first kind. It
refuses a compound index on all fields that gives no `wildcardProjection`.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.mongod_live.conftest import canonical


def _shape(plan: dict) -> str:
    stage = plan["stage"]
    if stage == "IXSCAN":
        return f"IXSCAN{canonical(plan['keyPattern'])}{canonical(plan['indexBounds'])}"
    kids = plan.get("inputStages") or ([plan["inputStage"]] if "inputStage" in plan else [])
    return f"{stage}[{','.join(sorted(_shape(k) for k in kids))}]"


def _docs() -> list[dict]:
    out = []
    for n in range(120):
        d: dict = {"_id": n, "y": n % 3, "w": n % 5}
        if n % 4 == 0:
            d["x"] = n % 7
        elif n % 4 == 1:
            d["x"] = [n % 7, (n + 3) % 7]
        elif n % 4 == 2:
            d["v"] = n % 5
        # n % 4 == 3: nothing under the wildcard field.
        out.append(d)
    return out


_INDEXES = [
    ([("y", 1), ("$**", 1)], {"wildcardProjection": {"x": 1, "v": 1}}),
    ([("$**", 1), ("y", 1)], {"wildcardProjection": {"x": 1, "v": 1}}),
    ([("y", 1), ("$**", 1), ("w", -1)], {"wildcardProjection": {"x": 1}}),
    ([("y", -1), ("$**", 1)], {"wildcardProjection": {"x": 1}}),
]

_QUERIES = [
    {"y": 1},
    {"y": {"$in": [0, 2]}},
    {"y": 1, "x": 3},
    {"y": {"$gt": 0}, "x": {"$gt": 2}},
    {"x": 3},
    {"y": 1, "x": 3, "w": 2},
    {"y": 1, "x": 3, "v": 2},
    {"y": 1, "w": 2},
    {"x": 3, "w": 2},
    {"y": 1, "x": {"$exists": True}},
    {"y": None},
]


def _answers(client: Any, key: list, options: dict) -> list:
    client.drop_database("cwplans")
    col = client.cwplans.c
    col.insert_many(_docs())
    col.create_index(key, **options)
    out = []
    for query in _QUERIES:
        for sort in (None, {"y": 1}, {"x": 1}):
            cmd: dict = {"find": "c", "filter": query, "projection": {"_id": 1}}
            if sort:
                cmd["sort"] = sort
            plans = client.cwplans.command("explain", cmd, verbosity="queryPlanner")["queryPlanner"]
            stats = client.cwplans.command("explain", cmd, verbosity="executionStats")[
                "executionStats"
            ]
            out.append(
                (
                    query,
                    sort,
                    sorted(_shape(p) for p in [plans["winningPlan"], *plans["rejectedPlans"]]),
                    stats["nReturned"],
                    stats["totalKeysExamined"],
                    stats["totalDocsExamined"],
                    # The documents, in the order they come: a compound
                    # wildcard index keys a document with no leaf too.
                    [
                        d["_id"]
                        for d in col.find(
                            query, {"_id": 1}, sort=list(sort.items()) if sort else None
                        )
                    ],
                )
            )
    return out


@pytest.mark.parametrize("key,options", _INDEXES)
def test_a_compound_wildcard_index_is_planned_and_read_as_mongod_does(
    rust_mongo: Any, mongod: Any, key: list, options: dict
) -> None:
    want = _answers(mongod, key, options)
    got = _answers(rust_mongo, key, options)
    for a, b in zip(want, got, strict=True):
        assert a == b


def test_every_document_is_found_through_a_compound_wildcard_index(
    rust_mongo: Any, mongod: Any
) -> None:
    """A document with nothing under the wildcard field is read too
    (the count and the find answered 45 where 47 match)."""
    for client in (mongod, rust_mongo):
        client.drop_database("cwplans")
        col = client.cwplans.c
        col.insert_many(_docs())
        col.create_index([("y", 1), ("$**", 1)], wildcardProjection={"x": 1})
        assert col.count_documents({"y": 1}) == 40
        assert len(list(col.find({"y": 1}))) == 40


_SPECS = [
    ({"y": 1, "$**": 1}, {}),
    ({"$**": 1, "y": 1}, {}),
    ({"y": 1, "$**": 1, "z": 1}, {}),
    ({"y": 1, "a.$**": 1}, {}),
    ({"y": 1, "$**": 1}, {"wildcardProjection": {"x": 0}}),
    ({"y": 1, "$**": 1}, {"wildcardProjection": {"x": 0, "y": 0}}),
    ({"a": 1, "$**": 1}, {"wildcardProjection": {"a.b": 0}}),
    ({"a": 1, "z": 1, "$**": 1}, {"wildcardProjection": {"a": 0}}),
    ({"a.b": 1, "$**": 1}, {"wildcardProjection": {"a": 0}}),
    ({"y": 1, "$**": 1}, {"wildcardProjection": {"y": 0, "x": 1}}),
    ({"$**": 1}, {"wildcardProjection": {"x": 0}}),
]


def _created(client: Any, key: dict, options: dict) -> tuple:
    client.drop_database("cwspec")
    client.cwspec.c.insert_one({"x": 1})
    try:
        client.cwspec.command(
            {"createIndexes": "c", "indexes": [{"key": key, "name": "n1", **options}]}
        )
    except Exception as e:  # noqa: BLE001  (the answer is compared whole)
        return (
            "error",
            getattr(e, "code", None),
            (getattr(e, "details", None) or {}).get("errmsg"),
        )
    return ("ok",)


@pytest.mark.parametrize("key,options", _SPECS)
def test_a_compound_wildcard_spec_is_refused_as_mongod_refuses_it(
    rust_mongo: Any, mongod: Any, key: dict, options: dict
) -> None:
    assert _created(rust_mongo, key, options) == _created(mongod, key, options)
