"""Gap tests for the parts of a `$lookup` mongod 8.2.11 runs in SBE that
this server does not yet explain as SBE (RM-683 slice 1 built the hash join
over a plain query; what follows is what working it found and left),
compared with mongod 8.2.11 (a one-member replica set, macOS arm64).
"""

from __future__ import annotations

import re
from typing import Any

import pytest
from bson import Decimal128

from tests.backlog.conftest import mongo_answer
from tests.backlog.test_rm_057_084 import mongod_rs  # noqa: F401 - fixture


def _join(**over: Any) -> dict:
    spec = {"from": "d", "localField": "a", "foreignField": "b", "as": "z"}
    spec.update(over)
    return {"$lookup": spec}


def _top(
    client: Any,
    pipeline: list,
    foreign: list,
    index: Any = None,
    local_index: Any = None,
    options: dict | None = None,
    index_options: dict | None = None,
    local: list | None = None,
    local_collection: dict | None = None,
) -> Any:
    """How the reply names the `$lookup` it explains: its explain version,
    whether it lists classic `stages`, and the strategy of its `EQ_LOOKUP`."""
    client.drop_database("rm683lk")
    db = client.rm683lk
    if local_collection:
        db.create_collection("c", **local_collection)
    db.c.insert_many(local or [{"_id": n, "a": n} for n in range(1, 4)])
    db.d.insert_many(foreign)
    if index:
        db.d.create_index(index, **(index_options or {}))
    if local_index:
        db.c.create_index(local_index)

    def run() -> dict:
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}, **(options or {})},
            verbosity="queryPlanner",
        )
        plan = reply.get("queryPlanner", {}).get("winningPlan", {}).get("queryPlan", {})
        while plan.get("stage") not in (None, "EQ_LOOKUP"):
            plan = plan.get("inputStage", {})
        return {
            "explainVersion": reply.get("explainVersion"),
            "stages": "stages" in reply,
            "strategy": plan.get("strategy"),
            "slotBased": "slotBasedPlan" in reply.get("queryPlanner", {}).get("winningPlan", {}),
        }

    return mongo_answer(run)


_FOREIGN = [{"_id": n, "b": n} for n in range(1, 3)]


def _indexed(client: Any) -> dict:
    return {
        "index on the foreign field": _top(client, [_join()], _FOREIGN, [("b", 1)]),
        "compound index led by it": _top(client, [_join()], _FOREIGN, [("b", 1), ("x", 1)]),
        "foreign _id": _top(client, [_join(foreignField="_id")], _FOREIGN),
    }


@pytest.mark.backlog_fixed("RM-683")
def test_a_lookup_on_an_indexed_foreign_field_is_an_indexed_loop_join(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` whose foreign field leads an index
    (and one on `_id`) as SBE with the `IndexedLoopJoin` strategy; this
    server explains it as a classic `$cursor` and `$lookup`."""
    assert _indexed(rust_mongo) == _indexed(mongod_rs)


def _decimal(client: Any) -> dict:
    local = [{"_id": 1, "a": Decimal128("4")}, {"_id": 2, "a": [Decimal128("1.5"), 2]}]
    foreign = [{"_id": 1, "b": 4}, {"_id": 2, "b": Decimal128("1.5")}]
    return {"a decimal local key": _top(client, [_join()], foreign, [("b", 1)], local=local)}


@pytest.mark.backlog_fixed("RM-838")
def test_an_indexed_loop_join_over_decimal_keys_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 seeks a decimal as it seeks any number (a decimal and
    an int or double that are equal share a KeyString); this server's
    KeyString encoder did not write a `Decimal128`, so it explained the
    `$lookup` as a classic `$cursor` and `$lookup`. It now writes a decimal
    a double holds exactly as that double."""
    assert _decimal(rust_mongo) == _decimal(mongod_rs)


def _inexact_decimal(client: Any) -> dict:
    local = [{"_id": 1, "a": Decimal128("0.1")}, {"_id": 2, "a": 3}]
    foreign = [{"_id": 1, "b": Decimal128("0.1")}, {"_id": 2, "b": 0.1}]
    return {
        "an inexact decimal local key": _top(client, [_join()], foreign, [("b", 1)], local=local)
    }


@pytest.mark.backlog_fixed("RM-838")
def test_an_indexed_loop_join_over_inexact_decimal_keys_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` whose keys hold a decimal no
    double holds exactly (`0.1`) as an `IndexedLoopJoin`; this server's
    KeyString encoder refused such a decimal (its continuation bytes were not
    written), so it explained the `$lookup` as a classic stage. It now
    writes mongod's continuation."""
    assert _inexact_decimal(rust_mongo) == _inexact_decimal(mongod_rs)


def _collated(client: Any) -> dict:
    en = {"collation": {"locale": "en", "strength": 2}}
    return {
        "a command collation over a collated index": _top(
            client, [_join()], _FOREIGN, [("b", 1)], options=en, index_options=en
        ),
        "a command collation over a plain index": _top(
            client, [_join()], _FOREIGN, [("b", 1)], options=en
        ),
        "a collated local collection": _top(
            client, [_join()], _FOREIGN, [("b", 1)], local_collection=en
        ),
        "a collated foreign index under a plain query": _top(
            client, [_join()], _FOREIGN, [("b", 1)], index_options=en
        ),
    }


@pytest.mark.backlog_fixed("RM-839")
def test_a_lookup_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` under the command's collation, or
    over a local collection with a default one, as SBE, joining by an index
    whose collation is the query's (`IndexedLoopJoin`, its seeks made with
    `collKs`) and by hash otherwise; this server explained each as a
    classic `$cursor` and `$lookup`, and now builds the collated plan."""
    assert _collated(rust_mongo) == _collated(mongod_rs)


def _dynamic(client: Any) -> dict:
    en = {"collation": {"locale": "en"}}
    return {
        "without allowDiskUse": _top(
            client,
            [_join()],
            _FOREIGN,
            [("b", 1)],
            options={"allowDiskUse": False},
            index_options=en,
        ),
        "past 10,000 documents": _top(
            client,
            [_join()],
            [{"_id": n, "b": n} for n in range(10_001)],
            [("b", 1)],
            index_options=en,
        ),
    }


@pytest.mark.backlog_fixed("RM-840")
def test_a_collated_index_without_a_hash_join_is_a_dynamic_indexed_loop_join(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 joins by `DynamicIndexedLoopJoin` when the only index
    that leads with the foreign field has a collation the query lacks and no
    hash join is possible (`allowDiskUse: false`, or a foreign collection
    past 10,000 documents), explained as SBE; this server explained it as a
    classic `$cursor` and `$lookup`, and now builds the dynamic join."""
    assert _dynamic(rust_mongo) == _dynamic(mongod_rs)


def _dynamic_collated(client: Any) -> dict:
    no_disk = {"allowDiskUse": False}
    en = {"collation": {"locale": "en", "strength": 2}}
    return {
        "a command collation over a plain index": _top(
            client, [_join()], _FOREIGN, [("b", 1)], options={**no_disk, **en}
        ),
        "a command collation over an index collated otherwise": _top(
            client,
            [_join()],
            _FOREIGN,
            [("b", 1)],
            options={**no_disk, **en},
            index_options={"collation": {"locale": "fr"}},
        ),
    }


@pytest.mark.backlog_fixed("RM-840")
def test_a_dynamic_indexed_loop_join_under_a_query_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 joins by `DynamicIndexedLoopJoin` under the command's
    collation when the only index has another collation (or none) and no
    hash join is possible; this server built the dynamic join only for a
    query with no collation, and explained this one as a classic stage."""
    assert _dynamic_collated(rust_mongo) == _dynamic_collated(mongod_rs)


def _nested(client: Any) -> dict:
    big = [{"_id": n, "b": n % 7} for n in range(10_001)]
    return {
        "past 10,000 documents": _top(client, [_join()], big),
        "without allowDiskUse": _top(client, [_join()], _FOREIGN, options={"allowDiskUse": False}),
    }


@pytest.mark.backlog_fixed("RM-683")
def test_a_lookup_on_a_large_foreign_collection_is_a_nested_loop_join(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 joins a foreign collection of more than 10,000
    documents (or 100 MiB), or any collection no index serves when the
    command has `allowDiskUse: false` (a hash join needs it), by
    `NestedLoopJoin`, explained as SBE; this server explains it as a classic
    `$cursor` and `$lookup`."""
    assert _nested(rust_mongo) == _nested(mongod_rs)


def _shapes(client: Any) -> dict:
    """The shapes still open; what is built is in the `backlog_fixed` tests."""
    pipelines = {
        "group on the as field of two joins": [
            _join(),
            _join(**{"as": "w"}),
            {"$group": {"_id": "$z"}},
        ],
        "group on a dotted as field": [_join(**{"as": "z.y"}), {"$group": {"_id": "$z"}}],
    }
    local = [{"_id": n, "a": n, "b": n} for n in range(1, 4)]
    return {name: _top(client, p, _FOREIGN, local=local) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_among_other_pushed_stages_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 runs a `$lookup` in SBE beside a `$group` on the `as`
    field of two joins, and on a dotted `as`; this server explains each as a
    classic `$cursor` and `$lookup` (a `$group` on the `as` field of one
    join is built since 2026-12-13)."""
    assert _shapes(rust_mongo) == _shapes(mongod_rs)


def _group_and_lookup(client: Any) -> dict:
    group = {"$group": {"_id": "$a"}}
    pipelines = {
        "group before, on _id": [group, _join(localField="_id")],
        "group before, on a count": [
            {"$group": {"_id": "$b", "n": {"$sum": 1}}},
            _join(localField="n"),
        ],
        "group before, a constant key": [
            {"$group": {"_id": None, "n": {"$sum": 1}}},
            _join(localField="n"),
        ],
        "group before, an object key": [
            {"$group": {"_id": {"k": "$a"}}},
            _join(localField="_id.k"),
        ],
        "group before, another as": [group, _join(localField="_id", **{"as": "q"})],
        "group on the as field": [_join(), {"$group": {"_id": "$z"}}],
        "group on the as field and the local one": [
            _join(),
            {"$group": {"_id": "$a", "n": {"$sum": 1}}},
        ],
        "group on the as field with accumulators": [
            _join(),
            {"$group": {"_id": "$a", "p": {"$push": "$z"}, "f": {"$first": "$z"}}},
        ],
        "group on the as field in an object": [
            _join(),
            {"$group": {"_id": {"x": "$z", "y": "$b"}}},
        ],
        "group on the as field, a skip in front": [
            {"$skip": 1},
            _join(),
            {"$group": {"_id": "$z"}},
        ],
        "group on the as field, a limit in front": [
            {"$limit": 2},
            _join(),
            {"$group": {"_id": "$z"}},
        ],
        "group on the as field, a match in front": [
            {"$match": {"b": {"$gt": 1}}},
            _join(),
            {"$group": {"_id": "$z"}},
        ],
        "group then limit": [_join(), group, {"$limit": 1}],
        "skip before a count": [{"$skip": 1}, _join(), {"$count": "n"}],
        "limit before a count": [{"$limit": 2}, _join(), {"$count": "n"}],
        "skip before a group": [{"$skip": 1}, _join(), group],
    }
    return {name: _sbe_run(client, p) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_beside_a_group_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` in SBE after a `$group` (the join
    reads the groups, `newObj`s), before a `$group` on its `as` field (the
    projection under the join is asked for the field it does not keep, so
    the plan's Nothing slot is taken before the projection's own), before a
    `$group` and a `$limit`, and behind a `$skip` or `$limit` before a
    `$count`. Fixed 2026-12-13."""
    theirs = _group_and_lookup(mongod_rs_no_yield)
    assert all(shape is not None for shape in theirs.values())
    assert _group_and_lookup(rust_mongo) == theirs


def _projected_after(client: Any) -> dict:
    pipelines = {
        "inclusion": [_join(), {"$project": {"z": 1}}],
        "computed": [_join(), {"$project": {"q": {"$add": ["$a", 1]}}}],
        "dotted": [_join(), {"$project": {"z": 1, "x.y": 1}}],
        "no _id": [{"$match": {"a": {"$gt": 1}}}, _join(), {"$project": {"z": 1, "_id": 0}}],
        "two joins": [_join(), _join(**{"as": "w"}), {"$project": {"z": 1}}],
    }
    return {name: _sbe_run(client, p) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_before_a_project_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` followed by a `$project` in SBE over
    a projection of the fields the `$project` reads and the local field,
    the `$project` classic behind the `$cursor`; this server explained it
    as a classic `$cursor` and `$lookup`."""
    assert _projected_after(rust_mongo) == _projected_after(mongod_rs_no_yield)


def _grouped_after(client: Any) -> dict:
    pipelines = {
        "group": [_join(), {"$group": {"_id": "$a"}}],
        "count": [_join(), {"$count": "n"}],
        "accumulators": [
            _join(),
            {"$group": {"_id": "$a", "t": {"$sum": "$a"}, "c": {"$count": {}}}},
        ],
        "constant key": [_join(), {"$group": {"_id": None, "t": {"$push": "$a"}}}],
        "match in front": [{"$match": {"a": {"$gt": 1}}}, _join(), {"$group": {"_id": "$a"}}],
        "two joins": [_join(), _join(**{"as": "w"}), {"$count": "n"}],
    }
    return {name: _sbe_run(client, p) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_before_a_group_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` followed by a `$group` on the local
    field, or a `$count`, in SBE: a projection of the local field under the
    join, the group over the joined object (`$count`'s `$project` classic
    behind the `$cursor`); this server explained it as a classic `$cursor`
    and `$lookup`."""
    assert _grouped_after(rust_mongo) == _grouped_after(mongod_rs_no_yield)


def _grouped_on_other_fields(client: Any) -> dict:
    other = {"$group": {"_id": "$b"}}
    pipelines = {
        "another field": [_join(), other],
        "two fields": [_join(), {"$group": {"_id": "$a", "t": {"$max": "$b"}}}],
        "key after the accumulator's": [_join(), {"$group": {"_id": "$b", "t": {"$max": "$a"}}}],
        "three fields with _id": [
            _join(),
            {"$group": {"_id": "$arr", "t": {"$max": "$b"}, "u": {"$sum": "$_id"}}},
        ],
        "object key": [_join(), {"$group": {"_id": {"x": "$b", "y": "$a"}}}],
        "match in front": [{"$match": {"a": {"$gt": 1}}}, _join(), other],
        "two joins": [_join(), _join(**{"as": "w"}), other],
        "two joins on the local field": [_join(), _join(**{"as": "w"}), {"$group": {"_id": "$a"}}],
        "two joins on other locals": [
            _join(),
            _join(localField="b", **{"as": "w"}),
            {"$group": {"_id": "$arr", "t": {"$max": "$_id"}}},
        ],
    }
    return {name: _sbe_run(client, p) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_before_a_group_on_other_fields_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` followed by a `$group` on fields
    besides the local one in SBE: the scan reads the group's fields, the
    projection under the join keeps them and the local field, and each
    join's object has them read by `getField`, in sorted order; this
    server explained it as a classic `$cursor` and `$lookup`."""
    theirs = _grouped_on_other_fields(mongod_rs_no_yield)
    assert all(shape[1] is not None for shape in theirs.values())
    assert _grouped_on_other_fields(rust_mongo) == theirs


def _sbe_run(client: Any, pipeline: list, indexes: tuple = (), local: list | None = None) -> Any:
    """The winning plan and `executionStats` of an SBE explain, the
    collection UUIDs and the times blanked; `None` when it is classic.
    Compare with `mongod_rs_no_yield`: a timed yield on a loaded machine
    adds one to every stage's `saveState` and `restoreState`."""
    client.drop_database("rm683lk")
    db = client.rm683lk
    db.c.insert_many(local or [{"_id": n, "a": n, "b": n, "arr": [{"p": n}]} for n in range(1, 4)])
    db.d.insert_many(_FOREIGN)
    for key in indexes:
        db.c.create_index(key if isinstance(key, list) else [key])

    def blank(value: Any) -> Any:
        if isinstance(value, dict):
            return {k: blank(v) for k, v in value.items() if not k.startswith("executionTime")}
        if isinstance(value, list):
            return [blank(v) for v in value]
        if isinstance(value, str):
            return re.sub(r'@"[0-9a-f-]+"', "@uuid", value)
        return value

    def run() -> Any:
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
            verbosity="executionStats",
        )
        if reply.get("explainVersion") != "2":
            return None
        if "stages" in reply:
            reply = reply["stages"][0]["$cursor"]
        return blank([reply["queryPlanner"]["winningPlan"], reply["executionStats"]])

    return mongo_answer(run)


def _fetched(client: Any) -> dict:
    over = {"$match": {"a": {"$gt": 1}}}
    missing = {"$match": {"a": {"$gt": 1}, "q": {"$exists": False}}}
    pipelines = {
        "range": [over, _join()],
        "residual filter": [{"$match": {"a": {"$gt": 1}, "q": {"$lt": 5}}}, _join()],
        "residual exists": [missing, _join()],
        "skip": [over, {"$skip": 1}, _join()],
        "limit": [over, {"$limit": 1}, _join()],
        "skip and limit": [{"$match": {"a": {"$gt": 0}}}, {"$skip": 1}, {"$limit": 1}, _join()],
        "points": [{"$match": {"a": {"$in": [1, 3]}}}, _join()],
        "no match": [{"$match": {"a": {"$gt": 50}}}, _join()],
        "two joins": [over, _join(), _join(**{"as": "w"})],
        "indexed loop join": [missing, _join(foreignField="_id")],
        "no foreign collection": [over, _join(**{"from": "nope"})],
        "match after": [_join(), over],
        "classic after": [over, _join(), {"$addFields": {"k": 1}}],
        "dotted as": [over, _join(**{"as": "z.y"})],
    }
    shapes = {name: _sbe_run(client, p, (("a", 1),)) for name, p in pipelines.items()}
    shapes["descending index"] = _sbe_run(client, [over, _join()], (("a", -1),))
    shapes["two candidate indexes"] = _sbe_run(
        client, [{"$match": {"a": {"$gt": 1}, "b": {"$lt": 9}}}, _join()], (("a", 1), ("b", 1))
    )
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_over_a_query_an_index_serves_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` in SBE over an `IXSCAN` and `FETCH`
    (an `nlj` of an `ixseek` and a `seek`, under the query's paging); this
    server listed a classic `$cursor` and `$lookup` until RM-827. The whole
    plan text and its `executionStats` are compared."""
    theirs = _fetched(mongod_rs_no_yield)
    assert all(shape[1] is not None for shape in theirs.values())
    assert _fetched(rust_mongo) == theirs


def _index_tops(client: Any) -> dict:
    shapes = {}
    # The sort an index gives, under the `$lookup`.
    shapes["a sort an index serves"] = _top(
        client,
        [{"$match": {"a": {"$gt": 1}}}, {"$sort": {"a": 1}}, _join()],
        _FOREIGN,
        local_index=[("a", 1)],
    )
    shapes["a compound index"] = _top(
        client,
        [{"$match": {"a": {"$gt": 1}}}, _join()],
        _FOREIGN,
        local_index=[("a", 1), ("b", 1)],
    )
    shapes["a multikey index"] = _top(
        client,
        [{"$match": {"a": {"$gt": 1}}}, _join()],
        _FOREIGN,
        local_index=[("a", 1)],
        local=[{"_id": 1, "a": [1, 2]}, {"_id": 2, "a": 3}],
    )
    return shapes


_ARRAYS = [{"_id": 1, "a": [1, 2]}, {"_id": 2, "a": 3}, {"_id": 3, "a": [2, 5]}]


def _index_fed(client: Any) -> dict:
    over = {"$match": {"a": {"$gt": 1}}}
    points = {"$match": {"a": {"$in": [1, 3]}}}
    both = {"$match": {"a": {"$in": [1, 3]}, "b": {"$in": [1, 3]}}}
    up, down = {"$sort": {"a": 1}}, {"$sort": {"a": -1}}
    a, desc = [("a", 1)], [("a", -1)]
    ab, mixed, lowered = [("a", 1), ("b", 1)], [("a", 1), ("b", -1)], [("a", -1), ("b", 1)]
    cases: dict[str, tuple] = {
        "sort": ([over, up, _join()], a),
        "sort after": ([over, _join(), up], a),
        "sort backward": ([over, down, _join()], a),
        "sort backward, descending index": ([over, up, _join()], desc),
        "sort and limit": ([over, up, {"$limit": 1}, _join()], a),
        "sort backward and skip": ([over, down, {"$skip": 1}, _join()], a),
        "sort backward, skip and limit": (
            [over, down, {"$skip": 1}, {"$limit": 1}, _join()],
            a,
        ),
        "sort alone": ([up, _join()], a),
        "sort alone, backward": ([down, _join()], a),
        "sort alone, compound": ([{"$sort": {"a": 1, "b": 1}}, _join()], ab),
        "points backward": ([points, down, _join()], a),
        "points backward, compound": ([points, down, _join()], ab),
        "equality, then a sort": ([{"$match": {"a": 2}}, {"$sort": {"b": 1}}, _join()], ab),
        "equality, then a sort backward": (
            [{"$match": {"a": 2}}, {"$sort": {"b": -1}}, _join()],
            ab,
        ),
        "compound": ([over, _join()], ab),
        "compound, descending first": ([over, _join()], lowered),
        "compound, mixed": ([over, _join()], mixed),
        "compound, mixed, inclusive": (
            [{"$match": {"a": {"$gte": 1, "$lt": 3}}}, _join()],
            mixed,
        ),
        "compound, mixed, backward": ([over, down, _join()], mixed),
        "compound equality and range": ([{"$match": {"a": 2, "b": {"$gt": 1}}}, _join()], ab),
        "compound equalities": ([{"$match": {"a": 2, "b": 2}}, _join()], ab),
        "compound points": ([points, _join()], ab),
        "compound points by points": ([both, _join()], ab),
        "compound points by points, mixed": ([both, _join()], mixed),
        "compound points and range": (
            [{"$match": {"a": {"$in": [1, 3]}, "b": {"$gt": 1}}}, _join()],
            ab,
        ),
        "residual filter, backward": (
            [{"$match": {"a": {"$gt": 1}, "q": {"$exists": False}}}, down, _join()],
            ab,
        ),
    }
    shapes = {name: _sbe_run(client, p, (index,)) for name, (p, index) in cases.items()}
    arrays = {
        "multikey range": [over, _join()],
        "multikey equality": [{"$match": {"a": 2}}, _join()],
        "multikey filter": [{"$match": {"a": {"$gt": 1, "$lt": 4}}}, _join()],
        "multikey points": [{"$match": {"a": {"$in": [1, 2]}}}, _join()],
        "multikey skip": [over, {"$skip": 1}, _join()],
        "multikey limit": [over, {"$limit": 2}, _join()],
        # The limit is reached only past a duplicate.
        "multikey limit past a duplicate": [
            {"$match": {"a": {"$in": [1, 2, 5]}}},
            {"$limit": 2},
            _join(),
        ],
    }
    for name, p in arrays.items():
        shapes[name] = _sbe_run(client, p, (a,), _ARRAYS)
    shapes["multikey, empty and repeated"] = _sbe_run(
        client,
        [{"$match": {"a": {"$gte": 1}}}, _join()],
        (a,),
        [{"_id": 1, "a": []}, {"_id": 2, "a": [1, 1, 2]}, {"_id": 3}],
    )
    shapes["multikey, compound"] = _sbe_run(
        client,
        [over, _join()],
        (ab,),
        [{"_id": 1, "a": [1, 2], "b": 1}, {"_id": 2, "a": 3, "b": [1, 2]}],
    )
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_over_a_sorting_compound_or_multikey_index_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` in SBE over an index scan that gives
    the query's sort (backward too), over a compound index and over a
    multikey one (a `unique_roaring` over its seeks); this server listed a
    classic `$cursor` and `$lookup` until RM-827. The whole plan text and
    its `executionStats` are compared."""
    assert _index_tops(rust_mongo) == _index_tops(mongod_rs_no_yield)
    ours, theirs = _index_fed(rust_mongo), _index_fed(mongod_rs_no_yield)
    assert all(shape[1] is not None for shape in theirs.values())
    assert {n: v for n, v in ours.items() if v != theirs[n]} == {}


def _typed(value: Any) -> Any:
    """`value` with each number's type beside it (an `Int64` equals an int)."""
    if isinstance(value, dict):
        return [(k, _typed(v)) for k, v in value.items()]
    if isinstance(value, (list, tuple)):
        return [_typed(v) for v in value]
    return (type(value).__name__, value)


def _projected(client: Any) -> dict:
    def project(**spec: Any) -> dict:
        return {"$project": spec}

    over = {"$match": {"a": {"$gt": 1}}}
    down = {"$sort": {"a": -1}}
    add = {"$add": ["$a", 1]}
    page = [{"$skip": 1}, {"$limit": 1}]
    pipelines = {
        "fields": [project(b=1, a=1), _join()],
        "one field": [project(a=1, _id=0), _join()],
        "local field dropped": [project(b=1, _id=0), _join()],
        "missing field": [project(nope=1, _id=0), _join(localField="nope")],
        "filter on another field": [
            {"$match": {"b": {"$gt": 1}}},
            project(a=1, _id=0),
            _join(),
        ],
        "match after the project": [project(a=1), over, _join()],
        "match after the join": [project(a=1), _join(), over],
        "skip": [project(a=1), {"$skip": 1}, _join()],
        "limit": [{"$limit": 2}, project(a=1), _join()],
        "limit after the join": [project(a=1), _join(), {"$limit": 2}],
        "skip and limit": [*page, project(a=1), _join()],
        "sort": [down, project(a=1), _join()],
        "sort on a dropped field": [{"$sort": {"b": -1}}, project(a=1), _join()],
        "sort and limit": [down, {"$limit": 2}, project(a=1), _join()],
        "sort and skip": [down, {"$skip": 1}, project(a=1), _join()],
        "sort on two fields": [{"$sort": {"a": -1, "b": 1}}, project(a=1), _join()],
        "sort on a path": [{"$sort": {"arr.p": -1}}, project(a=1), _join()],
        "sort on a path, not projected": [{"$sort": {"arr.p": -1}}, _join()],
        "sort on a field and a path": [{"$sort": {"a": 1, "arr.p": -1}}, _join()],
        "two joins": [project(a=1, _id=0), _join(), _join(**{"as": "w"})],
        "indexed loop join": [project(a=1, _id=0), _join(foreignField="_id")],
        "no foreign collection": [project(a=1), _join(**{"from": "nope"})],
        "classic after": [project(a=1), _join(), {"$addFields": {"k": 1}}],
        "path": [project(**{"arr.p": 1}), _join()],
        "one path, joined on": [
            project(**{"arr.p": 1, "_id": 0}),
            _join(localField="arr.p"),
        ],
        "path under a limit": [
            {"$limit": 2},
            project(**{"arr.p": 1}),
            _join(localField="arr.p"),
        ],
        "renamed": [project(k="$a"), _join(localField="k")],
        "renamed, indexed": [project(k="$a"), _join(localField="k", foreignField="_id")],
        "constant": [project(a=1, k={"$literal": 5}), _join()],
        "add": [over, project(a=1, k=add), _join()],
        "two adds": [project(a=1, k=add, m={"$add": ["$b", 1]}), _join()],
        "as a projected field": [project(a=1, b=1), _join(**{"as": "b"})],
    }
    shapes = {name: _sbe_run(client, p) for name, p in pipelines.items()}
    for name, p in {
        "index": [over, project(a=1), _join()],
        "index, add": [over, project(a=1, k=add), _join()],
        "index that sorts": [down, project(a=1), _join()],
        "index, limit": [over, {"$limit": 1}, project(a=1), _join()],
    }.items():
        shapes[name] = _sbe_run(client, p, (("a", 1),))
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_after_a_project_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 builds a `$project` in front of a `$lookup` as a
    `find`'s, under the join, whose frames come after the projection's and
    the sort's; this server explained the `$lookup` as classic, and numbered
    a join's frames over a sort on a path as if it took none, until RM-827.
    A sort with both a skip and a limit is left out: mongod's arm64 and
    x86-64 builds number its slots differently."""
    ours, theirs = _projected(rust_mongo), _projected(mongod_rs_no_yield)
    assert all(kind == "ok" and run is not None for kind, run in theirs.values())
    for name, answer in theirs.items():
        assert ours[name] == answer, name


def _excluded(client: Any) -> dict:
    def drop(*fields: str) -> dict:
        return {"$project": dict.fromkeys(fields, 0)}

    down = {"$sort": {"a": -1}}
    pipelines = {
        "field": [drop("b"), _join()],
        "_id": [drop("_id"), _join()],
        "_id and a field": [drop("_id", "b"), _join()],
        "_id kept by name": [{"$project": {"_id": 1, "b": 0}}, _join()],
        "local field": [drop("a"), _join()],
        "path": [drop("arr.p"), _join()],
        "nested path": [{"$project": {"arr": {"p": 0}}}, _join()],
        "unset": [{"$unset": "b"}, _join()],
        "unset of a field and a path": [{"$unset": ["b", "arr.p"]}, _join()],
        "filter": [{"$match": {"b": {"$gt": 1}}}, drop("b"), _join()],
        "match after": [drop("b"), {"$match": {"a": 1}}, _join()],
        "limit": [{"$limit": 2}, drop("b"), _join()],
        "limit, path": [{"$limit": 2}, drop("arr.p"), _join()],
        "skip": [drop("b"), {"$skip": 1}, _join()],
        "sort on a kept field": [down, drop("b"), _join()],
        "sort on a dropped field": [down, drop("a"), _join()],
        "sort, path": [down, drop("arr.p"), _join()],
        "sort and limit, path": [down, {"$limit": 2}, drop("arr.p"), _join()],
        "two joins": [drop("b"), _join(), _join(**{"as": "w"})],
        "indexed loop join": [drop("b"), _join(foreignField="_id")],
        "local field, indexed": [drop("a"), _join(foreignField="_id")],
        "no foreign collection": [drop("b"), _join(**{"from": "nope"})],
        "as the dropped field": [drop("b"), _join(**{"as": "b"})],
        "add fields after": [drop("b"), _join(), {"$addFields": {"k": "$a"}}],
        "exclusion after": [drop("b"), _join(), drop("a")],
        "unset after": [drop("b"), _join(), {"$unset": "z"}],
        "redact after": [drop("b"), _join(), {"$redact": "$$KEEP"}],
        "facet after": [drop("b"), _join(), {"$facet": {"x": [{"$limit": 1}]}}],
        "union after": [drop("b"), _join(), {"$unionWith": "d"}],
    }
    return {name: _sbe_run(client, p) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_after_an_exclusion_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 takes an exclusion in front of a `$lookup` into the
    query, and runs both in SBE, when the stages after it read the whole
    document; this server explained the `$lookup` as classic until RM-827."""
    ours, theirs = _excluded(rust_mongo), _excluded(mongod_rs_no_yield)
    assert all(kind == "ok" and run is not None for kind, run in theirs.values())
    for name, answer in theirs.items():
        assert ours[name] == answer, name


def _left(client: Any) -> dict:
    drop = {"$project": {"b": 0}}
    group = {"$group": {"_id": "$a"}}
    pipelines = {
        "group": [drop, group],
        "group on the dropped field": [drop, {"$group": {"_id": "$b"}}],
        "group on nothing": [drop, {"$group": {"_id": None}}],
        "count": [drop, {"$count": "n"}],
        "unset": [{"$unset": "b"}, group],
        "sort": [{"$sort": {"b": 1}}, drop, group],
        "limit": [{"$limit": 2}, drop, group],
        "unwind": [drop, {"$unwind": "$arr"}, group],
        "replace root": [drop, {"$replaceRoot": {"newRoot": {"x": "$a"}}}],
        "join, group": [drop, _join(), group],
        "join, group on its as": [drop, _join(), {"$group": {"_id": "$z"}}],
        "join, dotted as": [drop, _join(**{"as": "arr.z"}), {"$group": {"_id": "$arr"}}],
        "join, count": [drop, _join(), {"$count": "n"}],
        "join, project": [drop, _join(), {"$project": {"z": 1}}],
        "join, exclusion, group": [drop, _join(), {"$unset": "z"}, group],
        "join, facet": [drop, _join(), {"$facet": {"x": [{"$count": "n"}]}}],
        "join, sort by count": [drop, _join(), {"$sortByCount": "$a"}],
        "join, bucket auto": [drop, _join(), {"$bucketAuto": {"groupBy": "$a", "buckets": 2}}],
        "join, sort": [{"$unset": ["b", "arr.p"]}, _join(), {"$sort": {"a": 1}}],
    }
    return {name: (_classic(client, p), _classic_plan(client, p)) for name, p in pipelines.items()}


def _classic_plan(client: Any, pipeline: list) -> Any:
    """The cursor's winning plan, over the collection `_classic` made."""

    def run() -> Any:
        reply = client.rm683lk.command("aggregate", "c", pipeline=pipeline, explain=True)
        return reply["stages"][0]["$cursor"]["queryPlanner"]["winningPlan"]

    return mongo_answer(run)


@pytest.mark.backlog_fixed("RM-827")
def test_an_exclusion_stays_when_later_stages_read_some_fields(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 projects the fields the later stages read and leaves
    the exclusion to the pipeline, so nothing behind it runs in SBE; this
    server took every exclusion into the query until RM-827."""
    ours, theirs = _left(rust_mongo), _left(mongod_rs)
    assert all(stages[0] == "ok" and plan[0] == "ok" for stages, plan in theirs.values())
    for name, answer in theirs.items():
        assert ours[name] == answer, name


def _join_frames(client: Any) -> Any:
    pipeline = [{"$sort": {"a": -1}}, {"$skip": 1}, {"$limit": 1}, _join()]
    kind, run = _sbe_run(client, pipeline)
    assert kind == "ok" and run is not None
    return sorted(set(re.findall(r"l\d+\.0", run[0]["slotBasedPlan"]["stages"])))


@pytest.mark.backlog_fixed("RM-827")
def test_a_join_over_a_paged_sort_numbers_its_frames_as_mongod(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """A sort's skip and limit are added in a `let` whose frame ids come
    before the join's (mongod 8.2.11); this server gave both the same one
    until RM-827. Only the frames are compared: the builds' slots differ."""
    assert _join_frames(rust_mongo) == _join_frames(mongod_rs_no_yield)


def _printed(client: Any) -> dict:
    """SBE runs of many points and of long keys: what their text leaves out."""
    shapes = {}
    for n in (8, 9, 10, 1000):
        points = {"$match": {"a": {"$in": list(range(n))}}}
        shapes[f"{n} points"] = _sbe_run(client, [points, _join()], (("a", 1),))
    for n in (77, 78):
        for name, match in (("key", "x" * n), ("points", {"$in": ["x" * n, "y" * n]})):
            shapes[f"{name} of {n} characters"] = _sbe_run(
                client, [{"$match": {"a": match}}, _join()], (("a", 1),)
            )
    # A `unique_roaring`'s `keySlot` is an int64.
    shapes["multikey"] = _typed(
        _sbe_run(
            client,
            [{"$match": {"a": {"$gt": 1}}}, _join()],
            (("a", 1),),
            _ARRAYS,
        )
    )
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_prints_many_seeks_and_long_keys_as_mongod(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 seeks up to 1,000 intervals one by one, and prints
    eight of them, a `{...}` and a `...`; it prints 80 bytes of a seek key
    and gives a `unique_roaring`'s `keySlot` as an int64. This server
    printed every interval and key whole, and an int32, until RM-827."""
    ours, theirs = _printed(rust_mongo), _printed(mongod_rs_no_yield)
    assert all(shape[1] is not None for shape in theirs.values())
    assert {n: v for n, v in ours.items() if v != theirs[n]} == {}


def _dotted(client: Any) -> dict:
    pipelines = {
        "two levels": [_join(**{"as": "z.y"})],
        "three levels": [_join(**{"as": "z.y.x"})],
        "two under one field": [_join(**{"as": "z.y"}), _join(**{"as": "z.w"})],
        "under a joined array": [_join(), _join(**{"as": "z.y"})],
        "over an array, then read": [
            _join(**{"as": "arr.y"}),
            _join(localField="arr.y.b", **{"as": "k"}),
        ],
        "indexed loop join": [_join(foreignField="_id", **{"as": "z.y"})],
        "no foreign collection": [_join(**{"from": "nope", "as": "z.y"})],
    }
    return {name: _sbe_run(client, p) for name, p in pipelines.items()}


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_with_a_dotted_as_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs_no_yield: Any,
) -> None:
    """mongod 8.2.11 runs a `$lookup` whose `as` is a path in SBE, a
    `MakeObj` per level in its spec; this server listed a classic
    `$cursor` and `$lookup` until RM-827."""
    theirs = _dotted(mongod_rs_no_yield)
    assert all(shape[1] is not None for shape in theirs.values())
    assert _dotted(rust_mongo) == theirs


def _exists_frames(client: Any) -> dict:
    filters = {
        "one": {"q": {"$exists": True}},
        "negated": {"q": {"$exists": False}},
        "dotted": {"q.x": {"$exists": True}},
        "three components": {"q.x.y": {"$exists": True}},
        "beside a comparison": {"q": {"$exists": False}, "r": {"$lt": 5}},
        "two": {"q.x": {"$exists": True}, "r": {"$exists": True}},
    }
    shapes = {name: _sbe_text(client, [{"$match": f}, _join()]) for name, f in filters.items()}
    shapes["under a sort"] = _sbe_text(
        client, [{"$match": filters["dotted"]}, {"$sort": {"a": 1}}, _join()]
    )
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_lookup_over_an_exists_filter_numbers_its_frames_as_mongod(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """After an `$exists` in the query mongod 8.2.11 numbers a `$lookup`'s
    local-key frames one lower than this server did until RM-827: the
    `exists` has no lambda for its path's last component."""
    theirs = _exists_frames(mongod_rs)
    assert all(shape[1] is not None for shape in theirs.values())
    assert _exists_frames(rust_mongo) == theirs


def _paged(client: Any) -> dict:
    pipelines = {
        "limit after": [_join(), {"$limit": 1}],
        "skip after": [_join(), {"$skip": 1}],
        "skip and limit after": [_join(), {"$skip": 1}, {"$limit": 1}],
        "limit after two": [_join(), _join(), {"$limit": 1}],
        "limit after an $addFields after": [_join(), {"$addFields": {"q": 1}}, {"$limit": 1}],
    }
    shapes = {name: _top(client, p, _FOREIGN) for name, p in pipelines.items()}
    shapes["classic, then a limit"] = _classic(
        client, [{"$lookup": {"from": "d", "let": {}, "pipeline": [], "as": "z"}}, {"$limit": 1}]
    )
    shapes["a limit, then an absorbed unwind"] = _classic(
        client, [_join(), {"$limit": 2}, {"$unwind": "$z"}]
    )
    shapes["behind an $unwind, a limit stays"] = _classic(
        client, [{"$unwind": "$a"}, _join(), {"$limit": 1}]
    )
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_skip_or_limit_after_a_lookup_moves_into_the_query(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 moves a `$skip` or `$limit` behind a `$lookup` (and
    the stages after it that hand on one document each) into the query, so
    the `$lookup` runs in SBE over a limited scan; this server listed the
    `$lookup` and the `$limit` as classic stages until RM-827. Found
    2026-11-26 working RM-683."""
    assert _paged(rust_mongo) == _paged(mongod_rs)


def _sbe_text(client: Any, pipeline: list, options: dict | None = None) -> Any:
    """The SBE plan's text of an `aggregate` over `c`, its collection UUIDs
    blanked; `None` when the reply is classic."""
    client.drop_database("rm683lk")
    db = client.rm683lk
    db.c.insert_many([{"_id": n, "a": n} for n in range(1, 4)])
    db.d.insert_many(_FOREIGN)

    def run() -> Any:
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}, **(options or {})},
            verbosity="queryPlanner",
        )
        winning = reply.get("queryPlanner", {}).get("winningPlan", {})
        sbe = winning.get("slotBasedPlan")
        if sbe is None:
            return None
        return {
            "queryPlan": winning.get("queryPlan"),
            "slots": sbe["slots"],
            "stages": re.sub(r'@"[0-9a-f-]+"', "@uuid", sbe["stages"]),
        }

    return mongo_answer(run)


def _sorted(client: Any) -> dict:
    shapes = {
        name: _sbe_text(client, p)
        for name, p in {
            "sort after": [_join(), {"$sort": {"a": 1}}],
            "sort before": [{"$sort": {"a": 1}}, _join()],
            "sort after, then a limit": [_join(), {"$sort": {"a": -1}}, {"$limit": 2}],
            "match, then sort after": [{"$match": {"a": {"$gt": 1}}}, _join(), {"$sort": {"a": 1}}],
            "sort after two": [_join(), _join(), {"$sort": {"a": 1}}],
        }.items()
    }
    pipeline = {"$lookup": {"from": "d", "let": {}, "pipeline": [], "as": "z"}}
    shapes["sort after a pipeline $lookup"] = _classic(client, [pipeline, {"$sort": {"a": 1}}])
    return shapes


@pytest.mark.backlog_fixed("RM-827")
def test_a_sort_after_a_lookup_moves_into_the_query(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 moves a `$sort` right behind a `$lookup` ahead of it
    when no sort key is the `$lookup`'s `as` (or a path above or below it),
    and runs the `$lookup` in SBE over a sorted scan, as it does a `$sort`
    written in front of it; this server listed the `$lookup` and the
    `$sort` as classic stages until RM-827. Found 2026-11-26 working
    RM-683."""
    assert _sorted(rust_mongo) == _sorted(mongod_rs)


def _classic(client: Any, pipeline: list) -> Any:
    """The stages a classic explain lists after the cursor, and the cursor's
    parsed query."""
    client.drop_database("rm683lk")
    db = client.rm683lk
    db.c.insert_many([{"_id": n, "a": n} for n in range(1, 4)])
    db.d.insert_many(_FOREIGN)

    def run() -> dict:
        reply = db.command(
            "explain",
            {"aggregate": "c", "pipeline": pipeline, "cursor": {}},
            verbosity="queryPlanner",
        )
        stages = reply.get("stages", [])
        cursor = stages[0].get("$cursor", {}).get("queryPlanner", {}) if stages else {}
        return {
            "parsedQuery": cursor.get("parsedQuery"),
            "stages": [
                {k: v for k, v in s.items() if k not in ("$cursor", "nReturned")}
                for s in stages[1:]
            ],
        }

    return mongo_answer(run)


def _swapped(client: Any) -> dict:
    # A `$lookup` with a pipeline stays classic.
    classic = {"$lookup": {"from": "d", "let": {}, "pipeline": [], "as": "z"}}
    return {
        "match on another field": _classic(client, [classic, {"$match": {"a": 1}}]),
        "match on the joined field": _classic(client, [classic, {"$match": {"z.b": 1}}]),
    }


@pytest.mark.backlog_fixed("RM-828")
def test_a_match_moves_ahead_of_a_classic_lookup_that_does_not_read_it(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 moves a `$match` that does not read the `as` field
    ahead of the `$lookup`, into the query (`parsedQuery` {a: {$eq: 1}});
    this server listed it after the `$lookup` with an empty query until
    RM-828. Found 2026-11-26 working RM-683."""
    assert _swapped(rust_mongo) == _swapped(mongod_rs)


def _unwound(client: Any) -> dict:
    classic = {"$lookup": {"from": "d", "let": {}, "pipeline": [], "as": "z"}}
    return {
        "on join fields": _classic(client, [_join(), {"$unwind": "$z"}]),
        "with a pipeline": _classic(client, [classic, {"$unwind": "$z"}]),
        "preserving": _classic(
            client, [_join(), {"$unwind": {"path": "$z", "preserveNullAndEmptyArrays": True}}]
        ),
        "with an array index": _classic(
            client, [_join(), {"$unwind": {"path": "$z", "includeArrayIndex": "i"}}]
        ),
    }


@pytest.mark.backlog_fixed("RM-829")
def test_an_unwind_after_a_lookup_is_listed_inside_it(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 absorbs a `$unwind` of the `as` field into the
    `$lookup` stage it lists (`unwinding: {preserveNullAndEmptyArrays:
    false}`); this server listed the two stages until RM-829 folded them.
    Found 2026-11-26 working RM-683."""
    assert _unwound(rust_mongo) == _unwound(mongod_rs)


def _collated_nested(client: Any) -> dict:
    en = {"collation": {"locale": "en", "strength": 2}}
    return {
        "without allowDiskUse": _top(
            client, [_join()], _FOREIGN, options={"allowDiskUse": False, **en}
        ),
    }


@pytest.mark.backlog_fixed("RM-859")
def test_a_nested_loop_join_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 joins by `NestedLoopJoin` under the command's
    collation when no index serves and a hash join is not allowed, explained
    as SBE; this server explained it as a classic `$cursor` and `$lookup`."""
    assert _collated_nested(rust_mongo) == _collated_nested(mongod_rs)


def _dynamic_hashed(client: Any) -> dict:
    return {
        "a collated hashed index without allowDiskUse": _top(
            client,
            [_join()],
            _FOREIGN,
            [("b", "hashed")],
            options={"allowDiskUse": False},
            index_options={"collation": {"locale": "en"}},
        ),
    }


@pytest.mark.backlog_fixed("RM-840")
def test_a_dynamic_indexed_loop_join_over_a_hashed_index_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11's answer for a `$lookup` whose only index on the foreign
    field is a collated hashed one, with no hash join possible; this server
    declined the dynamic join over a hashed index and explained it as a
    classic stage, and now builds it."""
    assert _dynamic_hashed(rust_mongo) == _dynamic_hashed(mongod_rs)


def _collated_fronts(client: Any) -> dict:
    en = {"collation": {"locale": "en", "strength": 2}}
    fronts = {
        "match": {"$match": {"a": {"$gt": 1}}},
        "limit": {"$limit": 2},
        "skip": {"$skip": 1},
        "sort": {"$sort": {"a": -1}},
    }
    return {
        name: _top(client, [front, _join()], _FOREIGN, options=en) for name, front in fronts.items()
    }


@pytest.mark.backlog_fixed("RM-1062")
def test_a_lookup_behind_a_query_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` under a collation as SBE with a
    `$match`, `$limit`, `$skip` or `$sort` in front of it too; this server
    explained it as a classic `$cursor` and `$lookup`."""
    assert _collated_fronts(rust_mongo) == _collated_fronts(mongod_rs)


def _collated_front_texts(client: Any) -> dict:
    en = {"collation": {"locale": "en", "strength": 2}}
    fronts = {
        "match": [{"$match": {"a": {"$gt": 1}}}],
        "skip and limit": [{"$skip": 1}, {"$limit": 2}],
        "sort": [{"$sort": {"a": -1}}],
        "sort on two keys": [{"$sort": {"a": -1, "b": 1}}],
        "sort, then a limit": [{"$sort": {"a": 1}}, {"$limit": 2}],
        "sort, then a skip": [{"$sort": {"a": 1}}, {"$skip": 1}],
        "match, then sort": [{"$match": {"a": {"$gt": 1}}}, {"$sort": {"a": 1}}],
    }
    return {name: _sbe_text(client, front + [_join()], en) for name, front in fronts.items()}


@pytest.mark.backlog_fixed("RM-1062")
def test_a_query_under_a_collation_is_planned_under_the_lookup_as_mongod(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11's plan text for a `$lookup` under a collation behind a
    filter, paging or a sort: the collator's slot is the first after the
    scan's, and a sort key is `collComparisonKey(getSortKey*(s, c), c)`;
    this server built no such plan before RM-1062."""
    assert _collated_front_texts(rust_mongo) == _collated_front_texts(mongod_rs)


def _collated_string_filter(client: Any) -> dict:
    en = {"collation": {"locale": "en", "strength": 2}}
    front = {"$match": {"a": {"$gt": "X"}}}
    return {"string filter": _top(client, [front, _join()], _FOREIGN, options=en)}


@pytest.mark.backlog_fixed("RM-1087")
def test_a_lookup_behind_a_string_filter_under_a_collation_is_explained_as_sbe(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11 explains a `$lookup` under a collation behind a filter
    that compares a string as SBE, the comparison taking the collator; this
    server explained it as a classic `$cursor` and `$lookup`."""
    assert _collated_string_filter(rust_mongo) == _collated_string_filter(mongod_rs)


def _collated_string_texts(client: Any) -> dict:
    en = {"collation": {"locale": "en", "strength": 2}}
    fronts = {
        "gt": [{"$match": {"a": {"$gt": "X"}}}],
        "eq": [{"$match": {"a": "X"}}],
        "number and string": [{"$match": {"a": {"$lt": "X"}, "c": 1}}],
        "dotted": [{"$match": {"a.b": "X"}}],
        "in": [{"$match": {"a": {"$in": ["X", "Y"]}}}],
        "or": [{"$match": {"$or": [{"a": "X"}, {"c": 2}]}}],
        "two strings": [{"$match": {"a": "X", "c": {"$gte": "q"}}}],
        "ne": [{"$match": {"a": {"$ne": "X"}}}],
        "then a limit": [{"$match": {"a": "X"}}, {"$limit": 2}],
        "then a skip": [{"$match": {"a": "X"}}, {"$skip": 1}],
        "then a sort": [{"$match": {"a": "X"}}, {"$sort": {"a": 1}}],
        "then a sort and a limit": [
            {"$match": {"a": "X"}},
            {"$sort": {"c": -1}},
            {"$limit": 2},
        ],
    }
    return {name: _sbe_text(client, front + [_join()], en) for name, front in fronts.items()}


@pytest.mark.backlog_fixed("RM-1087")
def test_a_string_filter_under_a_collation_is_planned_under_the_lookup_as_mongod(
    rust_mongo: Any,
    mongod_rs: Any,  # noqa: F811
) -> None:
    """mongod 8.2.11's plan text for a `$lookup` under a collation behind a
    filter comparing strings: each string comparison is `(v ==[sC] "X")`,
    the collator's slot the next free one when the first is built (after an
    earlier `$in`'s list), and the join and a sort reuse it; this server
    built no such plan before RM-1087."""
    assert _collated_string_texts(rust_mongo) == _collated_string_texts(mongod_rs)
