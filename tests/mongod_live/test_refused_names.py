"""Names and lists this server took and mongod 8.2 refuses.

A NUL in a namespace of an `applyOps` entry panicked in the storage engine; one
in a role's or a user's database or a privilege's collection was stored; one in
a `$setField` name given as a `$literal` was written to the collection. A write
command took more than 100,000 statements, and the session stages read a
malformed `users` list as naming nobody (measured 8.2.12, 2026-12-29).
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import mongo_answer
from tests.mongod_live.conftest import same

_NUL = "a\0b"
_LONG = "a" * 64


def _answer(db: Any, command: dict) -> Any:
    try:
        reply = db.command(command, check=False)
    except Exception as e:  # noqa: BLE001 - the driver's own refusal is an answer
        return type(e).__name__
    ignored = ("$clusterTime", "operationTime", "electionId", "opTime", "cursor", "lsid")
    return {k: v for k, v in reply.items() if k not in ignored}


def test_apply_ops_refuses_a_nul_in_a_name(rust_mongo: Any, mongod_rs: Any) -> None:
    ns = f"names.{_NUL}"

    def insert(i: int, where: str = "names.c") -> dict:
        return {"op": "i", "ns": where, "o": {"_id": i}}

    def command(o: dict, where: str = "names.$cmd") -> dict:
        return {"op": "c", "ns": where, "o": o}

    entries: dict[str, list[dict]] = {
        "an insert": [insert(1, ns)],
        "after a good one": [insert(2), insert(1, ns)],
        "before a good one": [insert(1, ns), insert(3)],
        "a database": [insert(1, "na\0mes.c")],
        "an update": [{"op": "u", "ns": ns, "o2": {"_id": 1}, "o": {"_id": 1}}],
        "a delete": [{"op": "d", "ns": ns, "o": {"_id": 1}}],
        "a no-op": [{"op": "n", "ns": ns, "o": {}}],
        "an unknown type": [{"op": "zz", "ns": ns}],
        "before an entry with no ns": [insert(1, ns), {"op": "i"}],
        "a command's ns": [command({"create": "z"}, ns)],
        "create": [command({"create": _NUL})],
        "drop": [insert(4), command({"drop": _NUL}), insert(5)],
        "collMod": [command({"collMod": _NUL})],
        "dropIndexes": [command({"dropIndexes": _NUL, "index": "x"})],
        "rename from": [command({"renameCollection": ns, "to": "names.z"})],
        "rename to": [command({"renameCollection": "names.c", "to": ns})],
        "nested": [insert(6), command({"applyOps": [insert(7), insert(1, ns)]}, "admin.$cmd")],
    }

    def run(client: Any) -> dict:
        client.drop_database("names")
        client.names.c.insert_one({"_id": 0})
        out: dict[str, Any] = {}
        for name, ops in entries.items():
            out[name] = (
                _answer(client.admin, {"applyOps": ops}),
                sorted(d["_id"] for d in client.names.c.find()),
            )
        out["collections"] = sorted(client.names.list_collection_names())
        return out

    same(run(rust_mongo), run(mongod_rs))


_DATABASES = [_NUL, "\0", "\0a.", "a.\0", "a.b", "a.", _LONG, _LONG + ".", _LONG + "\0", "a/b",
              'a"b', "a\\b", "a b", "", "a$b", "a*b"]  # fmt: skip
_COLLECTIONS = [_NUL, "$x", "a$b", "oplog.$main", ".b", "a.", "a..b", "a b", "", "a" * 300]


@pytest.mark.parametrize("on", ["admin", "names_auth"])
def test_names_in_users_and_roles_are_checked(rust_mongo: Any, mongod_rs: Any, on: str) -> None:
    def privilege(**resource: str) -> dict:
        return {"resource": resource, "actions": ["find"]}

    commands: dict[str, dict] = {}
    for i, name in enumerate(_DATABASES):
        role = {"role": "read", "db": name}
        commands |= {
            f"createUser {name!r}": {"createUser": f"u{i}", "pwd": "p", "roles": [role]},
            f"grantRolesToUser {name!r}": {"grantRolesToUser": "kept", "roles": [role]},
            f"grantRolesToRole {name!r}": {"grantRolesToRole": "kept", "roles": [role]},
            f"createRole on {name!r}": {
                "createRole": f"d{i}",
                "privileges": [privilege(db=name, collection="c")],
                "roles": [],
            },
            f"usersInfo {name!r}": {"usersInfo": {"user": "u", "db": name}},
            f"rolesInfo {name!r}": {"rolesInfo": [{"role": "r", "db": name}]},
        }
    for i, name in enumerate(_COLLECTIONS):
        for kind in ("collection", "system_buckets"):
            commands[f"createRole on {kind} {name!r}"] = {
                "createRole": f"{kind[0]}{i}",
                "privileges": [privilege(db=on, **{kind: name})],
                "roles": [],
            }
    bad_role = {"role": "read", "db": _NUL}
    bad_privilege = privilege(db=on, collection=_NUL)
    commands |= {
        "before a wrong type": {"createUser": "x", "pwd": "p", "roles": [bad_role, 1]},
        "after a wrong type": {"createUser": "x", "pwd": "p", "roles": [1, bad_role]},
        "before an unknown field": {"createUser": "x", "pwd": "p", "roles": [bad_role], "z": 1},
        "after an unknown field": {"createUser": "x", "pwd": "p", "z": 1, "roles": [bad_role]},
        "a user there is not": {"grantRolesToUser": "nobody", "roles": [bad_role]},
        "a role there is not": {"grantPrivilegesToRole": "nobody", "privileges": [bad_privilege]},
        "both": {"createRole": "x", "privileges": [bad_privilege], "roles": [bad_role]},
        "usersInfo a name": {"usersInfo": _NUL},
        "usersInfo a user": {"usersInfo": {"user": _NUL, "db": on}},
        "rolesInfo a name": {"rolesInfo": _NUL},
    }

    def run(client: Any) -> dict:
        db = client[on]
        db.command({"dropAllUsersFromDatabase": 1})
        db.command({"dropAllRolesFromDatabase": 1})
        db.command({"createUser": "kept", "pwd": "p", "roles": []})
        db.command({"createRole": "kept", "privileges": [], "roles": []})
        out = {name: _answer(db, command) for name, command in commands.items()}
        out["users"] = sorted(u["user"] for u in db.command("usersInfo")["users"])
        out["roles"] = sorted(r["role"] for r in db.command("rolesInfo")["roles"])
        return out

    ours, theirs = run(rust_mongo), run(mongod_rs)
    differ = {k: (ours[k], theirs[k]) for k in theirs if ours[k] != theirs[k]}
    assert not differ, differ


@pytest.mark.parametrize("operator", ["$setField", "$unsetField"])
def test_a_field_name_is_a_constant_with_no_nul(
    rust_mongo: Any, mongod_rs: Any, operator: str
) -> None:
    names = {
        "bare": _NUL,
        "literal": {"$literal": _NUL},
        "const": {"$const": _NUL},
        "good literal": {"$literal": "$a.b"},
        "good const": {"$const": "$a.b"},
        "computed": {"$concat": ["a", "b"]},
        "a number": {"$literal": 1},
    }

    def run(client: Any) -> dict:
        db = client.names
        out: dict[str, Any] = {}
        for name, field in names.items():
            db.f.drop()
            db.f.insert_one({"_id": 1, "a": 1})
            spec = {"field": field, "input": "$$ROOT"}
            if operator == "$setField":
                spec["value"] = 2
            stage = {"$replaceWith": {operator: spec}}
            out[name] = (
                mongo_answer(lambda s=stage: list(db.f.aggregate([s])))[:3],
                mongo_answer(lambda s=stage: db.f.update_one({}, [s]).modified_count)[:3],
                list(db.f.find()),
            )
        return out

    same(run(rust_mongo), run(mongod_rs))


def test_a_write_command_holds_at_most_100000_statements(rust_mongo: Any, mongod_rs: Any) -> None:
    lists = {
        "insert": ("documents", {}),
        "update": ("updates", {"q": {"_id": -1}, "u": {"$set": {"a": 1}}}),
        "delete": ("deletes", {"q": {"_id": -1}, "limit": 1}),
    }

    def run(client: Any) -> dict:
        db = client.names
        db.many.drop()
        out: dict[str, Any] = {}
        for command, (field, one) in lists.items():
            for count in (0, 100_001):
                out[f"{command} {count}"] = _answer(db, {command: "many", field: [one] * count})
        out["stored"] = db.many.count_documents({})
        return out

    same(run(rust_mongo), run(mongod_rs))


def test_the_session_stages_check_their_options(rust_mongo: Any, mongod_rs: Any) -> None:
    one = {"user": "u", "db": "t"}
    specs: dict[str, dict] = {
        **{f"allUsers {v!r}": {"allUsers": v} for v in (1, 0, "x", {}, None, True, False)},
        **{f"users {v!r}": {"users": v} for v in ("x", 1, {"0": one}, None, [], [1], [None])},
        **{
            f"a user {u!r}": {"users": [u]}
            for u in (
                {}, {"user": "u"}, {"db": "t"}, {**one, "z": 1}, {"z": 1}, {**one, "user": 1},
                {**one, "db": 1}, {**one, "user": None}, {**one, "db": _NUL}, {**one, "user": _NUL},
                {**one, "db": "a.b"}, {**one, "db": ""}, {**one, "db": _LONG}, one,
            )
        },
        "both": {"allUsers": True, "users": [one]},
        "both, none named": {"allUsers": True, "users": []},
        "both, a bad database": {"allUsers": True, "users": [{**one, "db": _NUL}]},
        "a predicate": {"$_internalPredicate": 1},
        "an unknown option": {"zz": 1},
    }  # fmt: skip

    def run(client: Any) -> dict:
        out: dict[str, Any] = {}
        for name, spec in specs.items():
            for stage, db, target in (
                ("$listLocalSessions", client.admin, 1),
                ("$listSessions", client.config, "system.sessions"),
            ):
                command = {"aggregate": target, "pipeline": [{stage: spec}], "cursor": {}}
                out[f"{stage} {name}"] = _answer(db, command)
        return out

    same(run(rust_mongo), run(mongod_rs))
