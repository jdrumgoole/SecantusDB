"""mongod's limits on what a request may hold: the nesting of a document, the
components of a field path, the stages of a pipeline, and BSON that is not
BSON. Each is compared at its last accepted size and the one past it.

Measured on 8.2.11, 2026-12-28. Not compared: mongod counts a stored document
read whole (`$$ROOT`, a `$literal`, a `$lookup`'s `as`) as one level of the
result it is put in; the Rust server counts the levels it has, and so refuses
a result over 200 levels a little sooner."""

from __future__ import annotations

import socket
import struct
from typing import Any

import pytest
from bson import decode, encode
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same


def _path(n: int, name: str = "z") -> str:
    return ".".join([name] * n)


def _nest(n: int, leaf: Any = 1) -> Any:
    for _ in range(n):
        leaf = {"a": leaf}
    return leaf


def _answer(db: Any, cmd: dict[str, Any]) -> Any:
    try:
        reply = db.command(cmd)
    except OperationFailure as e:
        return [e.code, (e.details or {}).get("errmsg")]
    errors = reply.get("writeErrors")
    if errors:
        return [[e["code"], e["errmsg"]] for e in errors]
    return reply.get("cursor", {}).get("firstBatch", "ok")


def _seed(client: Any) -> Any:
    client.drop_database("input_limits")
    db = client.input_limits
    db.c.insert_one(
        {"_id": 1, "a": 1, "s": 1, "q": {"k": 1}, "r": [1, {"z": 1}], "v": 2, "loc": [0, 0]}
    )
    db.c.create_index([("loc", "2dsphere")])
    return db


PATHS = ["z.", "z..y", ".z", "z.$y", "$z", ""] + [_path(n) for n in (180, 181, 199, 200, 201)]


def _agg(*stages: Any, on: str = "c") -> dict[str, Any]:
    return {"aggregate": on, "pipeline": list(stages), "cursor": {}}


def _graph(**named: Any) -> dict[str, Any]:
    spec = {
        "from": "c",
        "startWith": "$a",
        "connectFromField": "a",
        "connectToField": "b",
        "as": "x",
    }
    return {"$graphLookup": {**spec, **named}}


def _near(**named: Any) -> dict[str, Any]:
    near = {"type": "Point", "coordinates": [0, 0]}
    return {"$geoNear": {"near": near, "distanceField": "d", "key": "loc", **named}}


def _densify(**named: Any) -> dict[str, Any]:
    return {"$densify": {"field": "a", "range": {"step": 1, "bounds": "full"}, **named}}


WINDOW = {"sortBy": {"a": 1}, "output": {"n": {"$sum": 1}}}

# Every place a stage or command takes a field path.
PLACES: dict[str, Any] = {
    "unwind": lambda p: [{"$unwind": "$" + p}],
    "unwind index": lambda p: [{"$unwind": {"path": "$a", "includeArrayIndex": p}}],
    "unset": lambda p: [{"$unset": p}],
    "unset list": lambda p: [{"$unset": ["q", p]}],
    "graph as": lambda p: [_graph(**{"as": p})],
    "graph from": lambda p: [_graph(connectFromField=p)],
    "graph to": lambda p: [_graph(connectToField=p)],
    "graph depth": lambda p: [_graph(depthField=p)],
    "graph start": lambda p: [_graph(startWith="$" + p)],
    "graph restrict": lambda p: [_graph(restrictSearchWithMatch={p: 1})],
    "near distance": lambda p: [_near(distanceField=p)],
    "near locs": lambda p: [_near(includeLocs=p)],
    "window partition": lambda p: [{"$setWindowFields": {**WINDOW, "partitionBy": "$" + p}}],
    "window sort": lambda p: [{"$setWindowFields": {**WINDOW, "sortBy": {p: 1}}}],
    "window output": lambda p: [{"$setWindowFields": {**WINDOW, "output": {p: {"$sum": 1}}}}],
    "fill partition": lambda p: [
        {"$fill": {"partitionByFields": [p], "output": {"a": {"value": 1}}}}
    ],
    "fill value": lambda p: [{"$fill": {"output": {p: {"value": 1}}}}],
    "fill method": lambda p: [{"$fill": {"sortBy": {"a": 1}, "output": {p: {"method": "locf"}}}}],
    "densify": lambda p: [_densify(field=p)],
    "densify partition": lambda p: [_densify(partitionByFields=[p])],
    "merge on": lambda p: [{"$merge": {"into": "m", "on": p}}],
    "count": lambda p: [{"$count": p}],
    "facet": lambda p: [{"$facet": {p: []}}],
    "group id": lambda p: [{"$group": {"_id": "$" + p}}],
    "group sum": lambda p: [{"$group": {"_id": None, "n": {"$sum": "$" + p}}}],
    "project": lambda p: [{"$project": {p: 1}}],
    "set": lambda p: [{"$set": {"n": "$" + p}}],
    "match": lambda p: [{"$match": {p: 1}}],
    "sort": lambda p: [{"$sort": {p: 1}}],
}


@pytest.mark.parametrize("place", PLACES)
def test_a_field_path_is_refused_where_a_stage_names_it(
    rust_mongo: Any, mongod: Any, place: str
) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for p in PATHS:
            for on in ("c", "missing"):
                # A missing collection has no index to be near by.
                if place.startswith("near") and on == "missing":
                    continue
                out.append([p[:12], len(p), on, _answer(db, _agg(*PLACES[place](p), on=on))])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_filter_a_command_keeps_or_applies_has_its_paths_checked(
    rust_mongo: Any, mongod: Any
) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for p in (_path(180), _path(181), "$z"):
            index = {"key": {"a": 1}, "name": "i" + str(len(p)), "partialFilterExpression": {p: 1}}
            for cmd in (
                {"find": "c", "filter": {p: 1}},
                {"find": "c", "projection": {"r": {"$elemMatch": {p: 1}}}},
                {"createIndexes": "c", "indexes": [index]},
                {"create": "v" + str(len(p)), "validator": {p: 1}},
                {"collMod": "c", "validator": {p: 1}},
                {"update": "c", "updates": [{"q": {"_id": 9}, "u": {"$pull": {"r": {p: 1}}}}]},
            ):
                answer = _answer(db, cmd)
                out.append([len(p), next(iter(cmd)), answer])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_densify_refuses_fields_that_begin_alike(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        pairs = [
            ("a", "a"),
            ("a.b", "a"),
            ("ab", "a"),
            ("a", "ab"),
            ("a.", "a"),
            ("a", ""),
            ("a", "b"),
        ]
        return [
            [f, by, _answer(db, _agg(_densify(field=f, partitionByFields=[by])))] for f, by in pairs
        ]

    same(answers(rust_mongo), answers(mongod))


def test_a_document_is_stored_up_to_180_levels(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out: list[Any] = []
        for leaf in (1, {}, []):
            for n in (178, 179, 180, 181):
                key = f"{n}{leaf}"
                deep = _nest(n, leaf)
                for u in ({"$set": {"a": deep["a"]}}, {"a": deep["a"]}):
                    db.w.delete_many({})
                    db.w.insert_one({"_id": key})
                    out.append(
                        _answer(db, {"update": "w", "updates": [{"q": {"_id": key}, "u": u}]})
                    )
                out.append(
                    _answer(db, {"insert": "i", "documents": [{"_id": key, "a": deep["a"]}]})
                )
        # What an update pipeline makes, one level for each stage.
        for n in (179, 180, 181, 199, 200, 201):
            for upsert in (True, False):
                db.w.delete_many({})
                if not upsert:
                    db.w.insert_one({"_id": 1, "a": 1})
                u = [{"$set": {"a": {"b": "$a"}}}] * n
                one = {"q": {"_id": 1}, "u": u, "upsert": upsert}
                out.append([n, upsert, _answer(db, {"update": "w", "updates": [one]})])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_result_is_returned_up_to_200_levels(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for n in (199, 200, 201):
            wrap = [{"$addFields": {"a": {"b": "$a"}}}] * n
            out.append([n, _answer(db, _agg(*wrap, {"$count": "n"}))])
            reply = _answer(db, _agg(*wrap))
            out.append([n, reply if reply and isinstance(reply[0], int) else "ok"])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_pipeline_has_1000_stages_and_20_levels(rust_mongo: Any, mongod: Any) -> None:
    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = [
            [n, _answer(db, _agg(*[{"$match": {}}] * n, {"$count": "n"}))] for n in (998, 999, 1000)
        ]
        for n in (19, 20, 21):
            p: list[Any] = []
            for _ in range(n):
                p = [{"$lookup": {"from": "missing", "as": "x", "pipeline": p}}]
            out.append([n, _answer(db, _agg(*p, {"$count": "n"}))])
        return out

    same(answers(rust_mongo), answers(mongod))


def test_a_computed_field_takes_its_parents_place(rust_mongo: Any, mongod: Any) -> None:
    """mongod walks the document once for what a projection keeps and what it
    computes. `find` lost a computed field under an array it also kept."""
    specs: list[dict[str, Any]] = [
        {"v": 1, "q.b": "$s"},
        {"v": 1, "s.b": "$s", "n.b": "$s"},
        {"v": 1, "r": {"z": 1, "b": "$s"}},
        {"v": 1, "r": {"z": 1, "b": {"c": "$s"}}},
        {"v": 1, "q": {"k": {"j": "$s"}}},
        {"_id": 0, "v": 1, "q.b": "$none"},
        {"n.b.c": "$none"},
        {"_id.a": "$s", "v": 1},
    ]

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        out = []
        for spec in specs:
            out.append(_answer(db, {"find": "c", "projection": spec}))
            for stage in ("$project", "$addFields"):
                out.append(
                    _answer(
                        db,
                        _agg(
                            {
                                stage: spec
                                if stage == "$project"
                                else {k: v for k, v in spec.items() if k not in ("_id", "v")}
                            }
                        ),
                    )
                )
            db.u.delete_many({})
        for u in ({"a.b": "$none"}, {"a": {"b": {"c": "$none"}}}):
            _answer(
                db,
                {"update": "u", "updates": [{"q": {"_id": 1}, "u": [{"$set": u}], "upsert": True}]},
            )
            out.append(list(db.u.find()))
            db.u.delete_many({})
        return out

    same(answers(rust_mongo), answers(mongod))


INDEX_AT = ["i", "x.i", "q.k", "q.n", "q.k.j", "s.i", "r.z", "r.0", "t.i", "t", "_id.a"]


@pytest.mark.parametrize("keep", [False, True])
def test_unwind_nests_the_index_it_adds(rust_mongo: Any, mongod: Any, keep: bool) -> None:
    """`includeArrayIndex: "x.i"` made one field named "x.i"; mongod nests it,
    in place of a parent that is no document."""

    def answers(client: Any) -> list[Any]:
        db = _seed(client)
        db.c.insert_many(
            [{"_id": 2, "t": [5, 6], "q": {"k": 1}, "s": 3, "r": [1]}, {"_id": 3, "t": []}]
        )
        out = []
        for at in INDEX_AT:
            unwind = {"path": "$t", "includeArrayIndex": at, "preserveNullAndEmptyArrays": keep}
            stages = [{"$sort": {"_id": 1}}, {"$unwind": unwind}]
            out.append([at, _answer(db, _agg(*stages))])
            out.append([at, _answer(db, _agg(*stages, {"$match": {at: 1}}))])
        return out

    same(answers(rust_mongo), answers(mongod))


def _send(client: Any, op: int, body: bytes) -> Any:
    host, port = client.address
    with socket.create_connection((host, port), 10) as s:
        s.sendall(struct.pack("<iiii", 16 + len(body), 1, 0, op) + body)
        got = b""
        while len(got) < 4 or len(got) < struct.unpack("<i", got[:4])[0]:
            chunk = s.recv(1 << 16)
            assert chunk, "the connection closed"
            got += chunk
    # An OP_QUERY is answered by an OP_REPLY, an OP_MSG by an OP_MSG.
    assert struct.unpack("<i", got[12:16])[0] == {2013: 2013, 2004: 1}[op]
    reply = decode(got[21:] if op == 2013 else got[36:])
    return [reply.get("ok"), reply.get("code"), reply.get("codeName"), reply.get("errmsg")]


def _doc(elements: bytes) -> bytes:
    return struct.pack("<i", len(elements) + 5) + elements + b"\0"


def _raw_nest(n: int, kind: bytes = b"\x03") -> bytes:
    d = _doc(b"")
    for _ in range(n):
        d = _doc(kind + b"a\0" + d)
    return d


BAD = {
    "unknown type": b"\x63a\0",
    "bool": b"\x08a\0\x02",
    "empty string": b"\x02a\0" + struct.pack("<i", 0),
    "negative string": b"\x02a\0" + struct.pack("<i", -1) + b"\0",
    "string with no end": b"\x02a\0" + struct.pack("<i", 2) + b"xy",
    "code with no end": b"\x0da\0" + struct.pack("<i", 2) + b"xy",
    "long binary": b"\x05a\0" + struct.pack("<i", 999) + b"\0x",
    "short document": b"\x03a\0" + struct.pack("<i", 4) + b"\0",
    "long document": b"\x03a\0" + struct.pack("<i", 6) + b"\0",
    "nested": b"\x03q\0" + _doc(b"\x63a\0"),
}


@pytest.mark.parametrize("bad", [*BAD, "200 levels", "201 levels", "201 arrays"])
def test_a_document_that_cannot_be_read_is_refused_and_none_of_its_batch_stored(
    rust_mongo: Any, mongod: Any, bad: str
) -> None:
    def answers(client: Any) -> list[Any]:
        client.drop_database("input_limits")
        db = client.input_limits
        if bad in BAD:
            doc = _doc(b"\x10_id\0" + struct.pack("<i", 2) + BAD[bad])
        else:
            n, what = bad.split()
            doc = _raw_nest(int(n), b"\x04" if what == "arrays" else b"\x03")
        out = []
        for ordered in (True, False):
            docs = encode({"_id": 1}) + doc + encode({"_id": 3})
            insert = encode({"insert": "c", "ordered": ordered, "$db": "input_limits"})
            sequence = struct.pack("<i", 14 + len(docs)) + b"documents\0" + docs
            out.append(_send(client, 2013, b"\0" * 5 + insert + b"\1" + sequence))
            out.append(sorted(db.c.distinct("_id", {"_id": {"$in": [1, 2, 3]}})))
            db.c.delete_many({})
        find = b"\x02find\0\x02\0\0\0c\0\x03filter\0" + doc + b"\x02$db\0\x02\0\0\0t\0"
        # The filter is itself a level.
        if bad != "200 levels":
            out.append(_send(client, 2013, b"\0" * 5 + _doc(find)))
        hello = _doc(b"\x10isMaster\0\1\0\0\0\x03x\0" + doc)
        if bad != "200 levels":
            query = b"\0" * 4 + b"admin.$cmd\0" + struct.pack("<ii", 0, -1) + hello
            out.append(_send(client, 2004, query))
        return out

    same(answers(rust_mongo), answers(mongod))


def test_the_deepest_requests_allowed_are_answered(rust_mongo: Any) -> None:
    """The deepest documents, expressions, filters and pipelines a client may
    send each get a reply, a result or a refusal. Not compared with mongod."""
    db = _seed(rust_mongo)

    def expression(n: int, op: str) -> Any:
        e: Any = "$a"
        for _ in range(n):
            e = (
                {op: [e]}
                if op != "$cond"
                else {op: {"if": e, "then": e if n < 8 else 1, "else": 2}}
            )
        return e

    # An operator and its array are two levels each; the command holds five.
    deep = 95
    requests: list[dict[str, Any]] = [
        _agg({"$project": {"x": expression(deep, op)}})
        for op in ("$add", "$and", "$not", "$concatArrays", "$ifNull", "$cond", "$mergeObjects")
    ]
    ors: Any = {"a": 1}
    nots: Any = {"$gt": 5}
    elems: Any = {"$gt": 5}
    for _ in range(90):
        ors = {"$or": [ors]}
        nots = {"$not": nots}
        elems = {"$elemMatch": elems}
    for f in (ors, {"a": nots}, {"r": elems}, {"$expr": expression(deep, "$and")}, _nest(190)):
        requests += [
            {"find": "c", "filter": f},
            _agg({"$match": f}),
            {"count": "c", "query": f},
            {"delete": "c", "deletes": [{"q": {"$and": [{"_id": -1}, f]}, "limit": 1}]},
            {"explain": {"find": "c", "filter": f}},
        ]
    wide = _nest(150, "$a")
    requests += [
        _agg(*[{"$project": {"a": wide}}] * n, tail)
        for n in (2, 5, 60)
        for tail in (
            {"$count": "n"},
            {"$sort": {"a": 1}},
            {"$group": {"_id": "$a"}},
            {"$match": {"a.b": 1}},
            {"$lookup": {"from": "c", "localField": "a", "foreignField": "a", "as": "o"}},
            {"$project": {"q": {"$eq": ["$a", "$a"]}}},
        )
    ]
    requests += [
        {"insert": "d", "documents": [{"_id": 1, **_nest(179)}]},
        {"update": "d", "updates": [{"q": {"_id": 1}, "u": {"$set": {_path(179, "a"): 2}}}]},
        {"update": "d", "updates": [{"q": {"_id": 1}, "u": _nest(179, 3)}]},
        {"createIndexes": "d", "indexes": [{"key": {_path(179, "a"): 1}, "name": "deep"}]},
        {"find": "d", "sort": {"a": 1}},
        {"distinct": "d", "key": "a"},
        _agg({"$group": {"_id": "$a", "n": {"$addToSet": "$a"}}}, on="d"),
        {"delete": "d", "deletes": [{"q": {}, "limit": 0}]},
    ]
    for cmd in requests:
        _answer(db, cmd)  # Answered or refused: either way there is a reply.
    assert db.command("ping")["ok"] == 1
    assert db.c.count_documents({}) == 1
