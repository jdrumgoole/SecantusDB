"""The HTTP control API."""

import http.client
import re
import shutil

import psycopg
import pymongo
import pytest

from conftest import TOKEN, wait_for, with_port


def test_every_path_wants_the_token(gateway):
    for method, path in (("GET", "/v1/stats"), ("POST", "/v1/databases"), ("GET", "/nope")):
        for token in (None, "", "a-toke", "a-token2"):
            assert gateway.ask(method, path, token=token).status == 401


def test_a_databases_life(gateway):
    made = gateway.create("mongodb", name="a shop")
    assert re.fullmatch("[a-z2-7]{20}", made["id"])
    assert len(made["password"]) == 32
    assert made["connection_string"] == (
        f"mongodb://app.{made['id']}:{made['password']}@127.0.0.1:{gateway.ports['mongodb']}/"
    )
    about = gateway.ask("GET", f"/v1/databases/{made['id']}").body
    assert "password" not in str(about) and "stored" not in str(about)
    assert (about["name"], about["engine"], about["state"]) == ("a shop", "mongodb", "asleep")
    assert about["last_wake_ms"] is None
    with gateway.mongo(made) as client:
        client.t.c.find_one()
    about = gateway.ask("GET", f"/v1/databases/{made['id']}").body
    assert about["state"] == "awake" and about["last_wake_ms"] > 0
    gone = gateway.ask("DELETE", f"/v1/databases/{made['id']}")
    assert gone.body == {"id": made["id"], "deleted": True}
    assert gateway.ask("DELETE", f"/v1/databases/{made['id']}").status == 404


def test_a_deletion_nobody_waits_for_is_finished(start, monkeypatch):
    monkeypatch.setenv("SECANTUS_CLOUD_STORE_DELAY_MS", "50,1")
    gateway = start()
    made = gateway.create("postgresql")
    with gateway.pg(made) as connection:
        for n in range(20):
            connection.execute(f"create table t{n}(a int primary key)")
    asking = http.client.HTTPConnection("127.0.0.1", gateway.ports["api"])
    path = f"/v1/databases/{made['id']}"
    asking.request("DELETE", path, headers={"Authorization": f"Bearer {TOKEN}"})
    wait_for(lambda: gateway.state(made) == "deleting")
    asking.close()
    wait_for(lambda: gateway.ask("GET", path).status == 404, 10)
    assert [p.name for p in (gateway.home / "store").iterdir() if (p / "seg").exists()] == []


def test_listing_in_pages(gateway):
    ids = sorted(gateway.create("postgresql")["id"] for _ in range(7))
    seen, after = [], ""
    while True:
        page = gateway.ask("GET", f"/v1/databases?limit=3{after}").body
        seen += [d["id"] for d in page["databases"]]
        if page["next"] is None:
            break
        after = f"&after={page['next']}"
    assert seen == ids
    assert gateway.stats()["databases"] == 7


@pytest.mark.parametrize(
    ("method", "path", "body", "status"),
    [
        ("POST", "/v1/databases", {}, 400),
        ("POST", "/v1/databases", {"engine": "mysql"}, 400),
        ("POST", "/v1/databases", {"engine": "mongodb", "nmae": "x"}, 400),
        ("POST", "/v1/databases", {"engine": "mongodb", "name": ""}, 400),
        ("POST", "/v1/databases", {"engine": "mongodb", "name": "x" * 70_000}, 400),
        ("PUT", "/v1/databases", None, 405),
        ("GET", "/v1/databases?limit=0", None, 400),
        ("GET", "/v1/databases?after=..", None, 400),
        ("GET", "/v1/databases/" + "a" * 20, None, 404),
        ("GET", "/v1/databases/..%2f..", None, 404),
        ("POST", "/v1/databases/" + "a" * 20 + "/sleep", None, 404),
        ("GET", "/v2/stats", None, 404),
    ],
)
def test_bad_requests(gateway, method, path, body, status):
    answer = gateway.ask(method, path, body)
    assert answer.status == status, answer
    assert answer.body["error"]


def test_what_a_branch_can_be_of(gateway):
    made = gateway.create("mongodb")
    path = f"/v1/databases/{made['id']}/branches"
    for at in (-1, 1.5, "yesterday", "2999-01-01T00:00:00Z", [1], 3, "2020-12-01T00:00:00Z"):
        answer = gateway.ask("POST", path, {"at": at})
        assert 400 <= answer.status < 500, (at, answer)
    assert gateway.stats()["databases"] == 1
    branch = gateway.ask("POST", path, {})
    assert branch.status == 201
    assert branch.body["id"] != made["id"]
    assert gateway.stats()["databases"] == 2


@pytest.mark.parametrize("engine", ["mongodb", "postgresql"])
def test_a_new_password_takes_the_place_of_the_old(gateway, engine):
    def ask(database):
        if engine == "mongodb":
            with gateway.mongo(database) as client:
                client.t.c.count_documents({})
        else:
            with gateway.pg(database) as client:
                client.execute("select 1")

    old = gateway.create(engine)
    ask(old)
    answer = gateway.ask("POST", f"/v1/databases/{old['id']}/password")
    assert answer.status == 200
    new = answer.body
    assert new["id"] == old["id"] and new["password"] != old["password"]
    ask(new)
    with pytest.raises((pymongo.errors.OperationFailure, psycopg.OperationalError)) as refused:
        ask(old)
    assert "uthentication failed" in str(refused.value)
    # The store has it too, for the server that takes this one's place.
    gateway.stop()
    shutil.rmtree(gateway.home / "data")
    gateway.start()
    ask({**new, "connection_string": with_port(new, gateway)})
