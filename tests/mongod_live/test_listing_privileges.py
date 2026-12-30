"""What a user may list or free of other people's, against mongod 8.2.

With `--auth`, any user could list the catalog of every database with
`$listCatalog`, name another user in `$listSessions`, or have another user's
cursor's memory released. Each needs a privilege on mongod, which these
compare role by role (measured 8.2.11, 2026-12-29).
"""

from __future__ import annotations

from typing import Any

import pymongo
from bson import Int64
from pymongo.errors import OperationFailure

from tests.mongod_live.conftest import same
from tests.mongod_live.test_password_snipping import _as, _mongod_with_auth, _ours_with_auth

_CLUSTER = {"cluster": True}
_ANY = {"db": "", "collection": ""}
_DB = {"db": "t", "collection": ""}
_COLL = {"db": "t", "collection": "c"}
_LIST = ["listCollections", "listIndexes"]
_FREE = ["releaseMemoryAnyCursor"]

#: Roles of one or a few privileges, each held by a user of the same name.
ROLES: dict[str, list[tuple[dict, list[str]]]] = {
    "databases": [(_CLUSTER, ["listDatabases"])],
    "databases_and_any": [(_CLUSTER, ["listDatabases"]), (_ANY, _LIST)],
    "databases_any_and_js": [
        (_CLUSTER, ["listDatabases"]),
        (_ANY, _LIST),
        ({"db": "", "collection": "system.js"}, _LIST),
    ],
    "free_all": [(_CLUSTER, _FREE)],
    "free_any": [(_ANY, _FREE)],
    "free_database": [(_DB, _FREE)],
    "free_collection": [(_COLL, _FREE)],
    "free_elsewhere": [({"db": "u", "collection": ""}, _FREE)],
    "sessions": [(_CLUSTER, ["listSessions"])],
    "one_collections": [(_COLL, ["find", "listCollections"])],
    "one_indexes": [(_COLL, ["find", "listIndexes"])],
    "one_both": [(_COLL, ["find", *_LIST])],
    "one_not_find": [(_COLL, _LIST)],
}
#: And users of built-in roles.
BUILT_IN: dict[str, list[Any]] = {
    "nothing": [],
    "reader": [{"role": "read", "db": "t"}],
    "writer": [{"role": "readWrite", "db": "t"}],
    "reader_of_all": ["readAnyDatabase"],
    "monitor": ["clusterMonitor"],
    "cluster_admin": ["clusterAdmin"],
    "backup_user": ["backup"],
    "root_user": ["root"],
}


def _ask(client: Any, db: str, command: dict, read: Any) -> Any:
    try:
        return read(client[db].command(command))
    except OperationFailure as refused:
        return refused.code


def _cursor(client: Any, db: str, coll: str) -> Any:
    command = {"find": coll, "batchSize": 2}
    return _ask(client, db, command, lambda r: Int64(r["cursor"]["id"]))


def _released(reply: dict) -> dict:
    """How many cursors met each fate, and the codes of the errors."""
    out: dict[str, Any] = {k: len(v) for k, v in reply.items() if k.startswith("cursors")}
    out["codes"] = [e["status"]["code"] for e in reply.get("cursorsWithErrors", [])]
    return out


def _measured(host: str, port: int) -> dict[str, Any]:
    with pymongo.MongoClient(host=host, port=port, directConnection=True) as boot:
        boot.admin.command({"createUser": "root", "pwd": "root-pw", "roles": ["root"]})
    out: dict[str, Any] = {}
    with _as(host, port, "root", "root-pw") as root:
        for name, privileges in ROLES.items():
            granted = [{"resource": r, "actions": a} for r, a in privileges]
            root.admin.command({"createRole": name, "privileges": granted, "roles": []})
        users = {**{name: [name] for name in ROLES}, **BUILT_IN}
        for name, roles in {**users, "victim": [{"role": "readWrite", "db": "t"}]}.items():
            root.admin.command({"createUser": name, "pwd": "pw", "roles": roles})
        for db, coll in (("t", "c"), ("u", "d")):
            root[db][coll].insert_many([{"a": i} for i in range(20)])
        with _as(host, port, "victim", "pw") as victim:
            theirs = _cursor(victim, "t", "c")
            elsewhere = _cursor(root, "u", "d")
            for name in users:
                with _as(host, port, name, "pw") as client:
                    out[name] = _of_one(client, name, theirs, elsewhere)
    return out


def _of_one(client: Any, name: str, theirs: Any, elsewhere: Any) -> dict[str, Any]:
    own = _cursor(client, "t", "c")

    def free(*cursors: Any) -> Any:
        return _ask(client, "t", {"releaseMemory": list(cursors)}, _released)

    def pipeline(db: str, target: Any, *stages: dict) -> Any:
        command = {"aggregate": target, "pipeline": list(stages), "cursor": {"batchSize": 1000}}
        return _ask(client, db, command, lambda r: r["cursor"]["firstBatch"])

    def catalog(db: str, target: Any, *stages: dict) -> Any:
        rows = pipeline(db, target, *(stages or ({"$listCatalog": {}},)))
        if isinstance(rows, int):
            return rows
        return sorted({f"{r['db']}.{r['name']}" for r in rows if r.get("db") in ("t", "u")})

    def sessions(stage: str, spec: dict) -> Any:
        where = ("admin", 1) if stage == "$listLocalSessions" else ("config", "system.sessions")
        answer = pipeline(*where, {stage: spec})
        return answer if isinstance(answer, int) else "listed"

    me, victim = {"user": name, "db": "admin"}, {"user": "victim", "db": "admin"}
    out = {
        "free another's": free(theirs),
        "free one elsewhere": free(elsewhere),
        "free none": free(),
        "free an unknown one": free(Int64(12345)),
        "every catalog": catalog("admin", 1),
        "one catalog": catalog("t", "c"),
        "a catalog in a union": catalog(
            "t",
            "c",
            {"$limit": 1},
            {"$unionWith": {"coll": "c", "pipeline": [{"$listCatalog": {}}]}},
        ),
    }
    if not isinstance(own, int) or isinstance(own, Int64):
        out["free one's own"] = free(own)
        out["free one's own and another's"] = free(own, theirs)
    for spec, listed in {
        "no users": {},
        "an empty list": {"users": []},
        "oneself": {"users": [me]},
        "another": {"users": [victim]},
        "both": {"users": [me, victim]},
        "all": {"allUsers": True},
    }.items():
        out[f"local sessions of {spec}"] = sessions("$listLocalSessions", listed)
        out[f"sessions of {spec}"] = sessions("$listSessions", listed)
    return out


def test_what_each_role_may_list_and_free(tmp_path: Any) -> None:
    with _ours_with_auth(tmp_path / "store") as (host, port, _):
        ours = _measured(host, port)
    with _mongod_with_auth() as (host, port, _):
        theirs = _measured(host, port)
    differ = {
        f"{user}: {ask}": (ours[user].get(ask), answer)
        for user, answers in theirs.items()
        for ask, answer in answers.items()
        if ours[user].get(ask) != answer
    }
    assert not differ, differ
    same(ours, theirs)
