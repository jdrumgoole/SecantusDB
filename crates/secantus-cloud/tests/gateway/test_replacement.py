"""A server that takes over from one that was lost, with nothing but the store."""

import shutil

import pytest

from conftest import wait_for, with_port


@pytest.fixture
def replaced(start, monkeypatch):
    """One whose store takes a second for each read, and what it holds."""
    gateway = start("--idle-seconds", "3600")
    databases = [gateway.create("mongodb"), gateway.create("postgresql")]
    with gateway.mongo(databases[0]) as client:
        client.t.c.insert_one({"_id": 1})
    with gateway.pg(databases[1]) as client:
        client.execute("create table t as select 1 a")
    for _ in range(150):
        gateway.ask("POST", f"/v1/databases/{databases[0]['id']}/branches")
    assert gateway.stop() == 0
    shutil.rmtree(gateway.home / "data")
    monkeypatch.setenv("SECANTUS_CLOUD_STORE_DELAY_MS", "0,1000")
    gateway.start()
    for database in databases:
        database["connection_string"] = with_port(database, gateway)
    return gateway, databases


def test_it_serves_before_it_knows_every_database(replaced):
    gateway, (mongo, pg) = replaced
    assert gateway.stats()["complete"] is False
    path = f"/v1/databases/{mongo['id']}"
    assert gateway.ask("GET", path).status == 200
    # It cannot say yet that nothing reads what this one stored.
    assert gateway.ask("DELETE", path).status == 503
    assert gateway.ask("GET", "/v1/databases/" + "a" * 20).status == 404
    assert gateway.ask("GET", "/v1/databases").body["complete"] is False
    with gateway.mongo(mongo) as client:
        assert client.t.c.find_one() == {"_id": 1}
    with gateway.pg(pg) as client:
        assert client.execute("select a from t").fetchone() == (1,)
    wait_for(lambda: gateway.stats()["complete"], 60)
    assert gateway.stats()["databases"] == 152
    assert gateway.ask("DELETE", path).status == 409


def test_one_stopped_before_it_knew_them_all_learns_the_rest(replaced):
    gateway, (mongo, _) = replaced
    assert gateway.ask("GET", f"/v1/databases/{mongo['id']}").status == 200
    assert gateway.stats()["complete"] is False
    assert gateway.stop() == 0
    gateway.start()
    assert gateway.stats()["complete"] is False
    wait_for(lambda: gateway.stats()["complete"], 60)
    assert gateway.stats()["databases"] == 152
