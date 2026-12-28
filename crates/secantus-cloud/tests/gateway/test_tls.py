"""TLS on both wires, and databases named by the host they are reached at."""

import socket

import psycopg
import pymongo
import pytest
import trustme

DOMAIN = "db.test"


@pytest.fixture
def secure(start, tmp_path, monkeypatch):
    ca = trustme.CA()
    ca.cert_pem.write_to_path(tmp_path / "ca.pem")
    certificate = ca.issue_cert(f"*.{DOMAIN}", DOMAIN)
    certificate.private_key_pem.write_to_path(tmp_path / "key.pem")
    chain = b"".join(pem.bytes() for pem in certificate.cert_chain_pems)
    (tmp_path / "cert.pem").write_bytes(chain)
    resolve = socket.getaddrinfo

    def local(host, *args, **kwargs):
        if isinstance(host, str) and host.endswith(DOMAIN):
            host = "127.0.0.1"
        return resolve(host, *args, **kwargs)

    monkeypatch.setattr(socket, "getaddrinfo", local)

    def begin(*flags):
        gateway = start(
            *("--idle-seconds", "3600", "--domain", DOMAIN),
            *("--tls-cert-file", str(tmp_path / "cert.pem")),
            *("--tls-key-file", str(tmp_path / "key.pem")),
            *flags,
        )
        gateway.ca = str(tmp_path / "ca.pem")
        return gateway

    return begin


def test_mongodb(secure):
    gateway = secure()
    database = gateway.create("mongodb")
    host = f"{database['id']}.{DOMAIN}"
    url = database["connection_string"]
    assert url.startswith("mongodb://app:") and f"@{host}:" in url and "tls=true" in url
    with gateway.mongo(database, tlsCAFile=gateway.ca) as client:
        client.t.c.insert_one({"_id": 1, "data": bytes(3_000_000)})
        # The set's one member is the host the client asked for, or it would
        # leave for an address that names no database.
        assert client.nodes == {(host, gateway.ports["mongodb"])}
        assert gateway.sleep(database).status == 200
        assert len(client.t.c.find_one()["data"]) == 3_000_000
    # Named by the user, at a host that names none, with and without TLS.
    for options in ({"tls": True, "tlsCAFile": gateway.ca}, {}):
        client = pymongo.MongoClient(
            DOMAIN if options else "127.0.0.1",
            gateway.ports["mongodb"],
            username=f"app.{database['id']}",
            password=database["password"],
            **options,
        )
        with client:
            assert client.t.c.count_documents({}) == 1


@pytest.mark.parametrize("negotiation", ["postgres", "direct"])
def test_postgresql(secure, negotiation):
    gateway = secure()
    database = gateway.create("postgresql")
    assert database["connection_string"].endswith("/postgres?sslmode=require")
    options = {
        "hostaddr": "127.0.0.1",
        "sslmode": "verify-full",
        "sslrootcert": gateway.ca,
        "sslnegotiation": negotiation,
    }
    with gateway.pg(database, **options) as connection:
        assert connection.pgconn.ssl_in_use
        big = "x" * 1_000_000
        assert connection.execute("select %s::text", (big,)).fetchone() == (big,)
        connection.cancel_safe()
        assert connection.execute("select 1").fetchone() == (1,)
        assert gateway.sleep(database).status == 200
        with pytest.raises(psycopg.errors.AdminShutdown):
            connection.execute("select 1")


def test_a_client_without_tls_is_refused_where_it_is_required(secure):
    gateway = secure("--tls-require")
    database = gateway.create("postgresql")
    with pytest.raises(psycopg.OperationalError, match="over SSL only"):
        psycopg.connect(
            host="127.0.0.1",
            port=gateway.ports["postgresql"],
            user=f"app.{database['id']}",
            password=database["password"],
            sslmode="disable",
        )
    client = pymongo.MongoClient(
        "127.0.0.1", gateway.ports["mongodb"], serverSelectionTimeoutMS=500
    )
    with client, pytest.raises(pymongo.errors.ServerSelectionTimeoutError):
        client.admin.command("ping")
