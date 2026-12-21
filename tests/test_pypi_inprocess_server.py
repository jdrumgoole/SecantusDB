"""The PyPI package's in-process ``MongoServer``, against the REAL extension.

``pip install SecantusDB`` runs the MongoDB server inside the Python process
by default: the launcher (``packaging/pypi/secantusdb``) drives the same
``_secantus_server`` extension this repo builds, installed in the wheel as
``secantusdb._secantus_server``. These tests point the launcher at the
extension built here, so every PR exercises the in-process mode, not only the
release smoke test (``packaging/pypi/smoke_test.py``).

What they pin is what the in-process mode promises beyond the subprocess
one: the daemon's defaults (a replica set, so change streams work; test
commands off), a store that is really closed on ``stop()`` and reopens with
its data in the same process, two servers side by side, WiredTiger's lock
refusing a second server on one path, and a forked child that neither stops
nor shuts down the parent's server.

Registered in test.yml's storage-engine lane, the only one that builds the
extension; anywhere else it skips.
"""

from __future__ import annotations

import html
import os
import socket
import subprocess
import sys
import textwrap
import urllib.error
import urllib.request
from pathlib import Path

import pytest

_server = pytest.importorskip("_secantus_server")
pymongo = pytest.importorskip("pymongo")

ROOT = Path(__file__).resolve().parent.parent
PYPI = ROOT / "packaging" / "pypi"

sys.path.insert(0, str(PYPI))
try:
    import secantusdb
    from secantusdb import _server as launcher
finally:
    sys.path.remove(str(PYPI))

# The wheel installs the extension as `secantusdb._secantus_server`; here it
# is the top-level module the repo's build installs. The same object either
# way: PyO3 names the module's init function after its last name component.
sys.modules.setdefault("secantusdb._secantus_server", _server)


def _client(server) -> pymongo.MongoClient:
    return pymongo.MongoClient(server.uri, serverSelectionTimeoutMS=10_000)


def test_in_process_crud_and_change_stream(tmp_path: Path) -> None:
    with secantusdb.MongoServer() as server:
        assert server.embedded and server.output == ""
        storage = server.storage_path
        client = _client(server)
        try:
            # A single-node replica set, as the daemon advertises by default:
            # pymongo accepts change streams and transactions only from one.
            hello = client.admin.command("hello")
            assert hello["setName"] == "secantus"
            coll = client.app.things
            with coll.watch() as stream:
                coll.insert_one({"_id": 1, "x": 1})
                event = stream.try_next()
                for _ in range(50):
                    if event is not None:
                        break
                    event = stream.try_next()
                assert event is not None and event["operationType"] == "insert"
                assert event["fullDocument"] == {"_id": 1, "x": 1}
            with client.start_session() as session, session.start_transaction():
                coll.insert_one({"_id": 2}, session=session)
            assert coll.count_documents({}) == 2
        finally:
            client.close()
    assert storage is not None and not storage.exists()


def test_test_commands_are_off_as_on_mongod() -> None:
    with secantusdb.MongoServer() as server:
        client = _client(server)
        try:
            with pytest.raises(pymongo.errors.OperationFailure) as info:
                client.admin.command("configureFailPoint", "failCommand", mode="off")
            # mongod without --setParameter enableTestCommands=1:
            # CommandNotFound.
            assert info.value.code == 59
        finally:
            client.close()


def test_stop_closes_the_store_and_it_reopens_in_process(tmp_path: Path) -> None:
    path = tmp_path / "data"
    with secantusdb.MongoServer(path) as server:
        client = _client(server)
        client.app.things.insert_many([{"_id": i} for i in range(100)])
        client.close()
    # Reopened in the SAME process: only works if stop() really closed the
    # WiredTiger connection and released its lock.
    with secantusdb.MongoServer(path) as server:
        client = _client(server)
        assert client.app.things.count_documents({}) == 100
        client.close()
    # A path the caller named is theirs: kept.
    assert path.is_dir()


def test_two_servers_at_once_and_a_shared_path_is_refused(tmp_path: Path) -> None:
    with secantusdb.MongoServer(tmp_path / "a") as a, secantusdb.MongoServer() as b:
        assert a.port != b.port
        ca, cb = _client(a), _client(b)
        try:
            ca.app.t.insert_one({"server": "a"})
            cb.app.t.insert_one({"server": "b"})
            assert ca.app.t.find_one({}, {"_id": 0}) == {"server": "a"}
            assert cb.app.t.find_one({}, {"_id": 0}) == {"server": "b"}
        finally:
            ca.close()
            cb.close()
        # WiredTiger's lock: the same refusal two daemons on one path get.
        with pytest.raises(launcher.ServerStartError):
            secantusdb.MongoServer(tmp_path / "a").start()
        # The first server is untouched by the refused one.
        ca = _client(a)
        assert ca.app.t.count_documents({}) == 1
        ca.close()


def test_a_port_in_use_raises_server_start_error() -> None:
    with secantusdb.MongoServer() as server:
        second = secantusdb.MongoServer(port=server.port)
        with pytest.raises(launcher.ServerStartError, match="bind"):
            second.start()
        # Its temporary store was removed on the way out.
        assert second.storage_path is not None and not second.storage_path.exists()


_FORK_SCRIPT = textwrap.dedent(
    """
    import os, sys
    import _secantus_server
    sys.modules["secantusdb._secantus_server"] = _secantus_server
    sys.path.insert(0, sys.argv[1])
    import pymongo
    from secantusdb import ForkedServerError, MongoServer

    server = MongoServer().start()
    pymongo.MongoClient(server.uri).app.t.insert_one({"_id": 1})
    pid = os.fork()
    if pid == 0:
        # The child: it reaches the parent's server over TCP...
        client = pymongo.MongoClient(server.uri, serverSelectionTimeoutMS=10000)
        assert client.app.t.count_documents({}) == 1
        client.close()
        # ...cannot stop it...
        try:
            server.stop()
        except ForkedServerError:
            pass
        else:
            sys.exit("stop() in the forked child did not raise")
        # Leaving the parent's `with` block in the child is a no-op.
        server.__exit__(None, None, None)
        # ...and exits NORMALLY, so the interpreter finalizes and drops its
        # copy of the handle. Dropping it must not shut anything down.
        sys.exit(0)
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0, status
    # The parent's server still serves, and stops cleanly.
    client = pymongo.MongoClient(server.uri, serverSelectionTimeoutMS=10000)
    client.app.t.insert_one({"_id": 2})
    assert client.app.t.count_documents({}) == 2
    client.close()
    storage = server.storage_path
    server.stop()
    assert not storage.exists()
    print("fork OK")
    """
)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="no fork() on this platform")
def test_a_forked_child_leaves_the_parents_server_alone(tmp_path: Path) -> None:
    # In a subprocess, so the child's normal exit -- interpreter
    # finalization included -- happens outside pytest's own process.
    script = tmp_path / "fork_check.py"
    script.write_text(_FORK_SCRIPT)
    result = subprocess.run(
        [sys.executable, "-W", "ignore::DeprecationWarning", str(script), str(PYPI)],
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "fork OK" in result.stdout


# --- the admin console (in-process) ---------------------------------------------


def _get(url: str, token: str | None = None) -> tuple[int, str]:
    """`(status, body)` of a GET, with the console's token as a header."""
    request = urllib.request.Request(url, headers={"X-Admin-Token": token} if token else {})
    try:
        with urllib.request.urlopen(request, timeout=30) as reply:
            return reply.status, reply.read().decode()
    except urllib.error.HTTPError as refused:
        return refused.code, refused.read().decode()


def _closed(address: tuple[str, int]) -> bool:
    with socket.socket() as probe:
        probe.settimeout(5)
        return probe.connect_ex(address) != 0


def test_admin_serves_the_console_in_process(tmp_path: Path) -> None:
    with secantusdb.MongoServer(admin=True) as server:
        assert server.embedded
        url, address, token = server.admin_url, server.admin_address, server.admin_token
        assert url is not None and address is not None and token is not None
        assert address[0] == "127.0.0.1" and address[1] not in (0, server.port)
        assert url == f"http://127.0.0.1:{address[1]}/?t={token}"
        assert len(token) >= 32 and token not in repr(server)
        assert f"admin console on 127.0.0.1:{address[1]}" in repr(server)
        client = _client(server)
        try:
            client.shop.orders.insert_one({"_id": 1, "item": "from a driver"})
        finally:
            client.close()
        # The address a beginner is given opens the console of THIS server.
        status, page = _get(url)
        assert status == 200 and "<h1>Dashboard</h1>" in page
        status, page = _get(f"http://127.0.0.1:{address[1]}/db/shop/orders", token)
        assert status == 200 and "from a driver" in page
        status, page = _get(f"http://127.0.0.1:{address[1]}/server", token)
        assert status == 200 and f"mongodb://127.0.0.1:{server.port}" in html.unescape(page)
        # Without the token: nothing but /healthz.
        assert _get(f"http://127.0.0.1:{address[1]}/db")[0] == 401
        status, health = _get(f"http://127.0.0.1:{address[1]}/healthz")
        assert status == 200 and '"mongo_ok":true' in health.replace(" ", "")
    # Stopped with the server: the port is closed and the attributes are gone.
    assert _closed(address)
    assert (server.admin_url, server.admin_address, server.admin_token) == (None, None, None)


def test_no_console_unless_asked_for_and_a_new_token_each_start(tmp_path: Path) -> None:
    with secantusdb.MongoServer(tmp_path / "s") as server:
        assert server.admin_url is None and "admin console" not in repr(server)
    tokens = []
    for _ in range(2):
        with secantusdb.MongoServer(tmp_path / "s", admin=True) as server:
            tokens.append(server.admin_token)
    assert tokens[0] and tokens[1] and tokens[0] != tokens[1]


def test_an_admin_port_that_is_taken_is_a_start_failure_and_frees_the_store(
    tmp_path: Path,
) -> None:
    with socket.socket() as taken:
        taken.bind(("127.0.0.1", 0))
        taken.listen(1)
        port = taken.getsockname()[1]
        server = secantusdb.MongoServer(tmp_path / "s", admin_port=port)
        with pytest.raises(secantusdb.ServerStartError, match="admin console") as info:
            server.start()
        assert f"127.0.0.1:{port}" in str(info.value)
        assert server.admin_url is None
        # No server was left running without its console: the store's lock
        # is free, and the same path starts at once.
        with secantusdb.MongoServer(tmp_path / "s", admin=True) as again:
            assert _get(again.admin_url or "")[0] == 200
    # The port itself, once free, is the console's when asked for by number.
    with secantusdb.MongoServer(tmp_path / "s", admin_port=port) as chosen:
        assert chosen.admin_address == ("127.0.0.1", port)
        assert _get(chosen.admin_url or "")[0] == 200
