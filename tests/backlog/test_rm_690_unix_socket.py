"""RM-690: the Unix domain socket mongod listens on beside TCP.

Each test runs the same steps against this server and the mongod on PATH
and compares the two, and also pins what mongod 8.2.11 answered (Ubuntu
24.04 x86_64, 2026-12-01), so two wrong answers alike do not pass."""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import urllib.parse
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest

from tests.backlog.conftest import RS_BINARY
from tests.mongod_reference import MONGOD, _free_port, _start_watchdog

pymongo = pytest.importorskip("pymongo")

#: What both servers call a client that came over the socket: a test that
#: compares it has proved it did not go over TCP.
UNIX_PEER = "anonymous unix socket:27017"
#: How long a client looks for a server that is up (see `Server.client`).
SELECTION_MS = 30_000

pytestmark = pytest.mark.skipif(sys.platform == "win32", reason="no Unix socket on Windows")


#: What each store held when its server last stopped, to put beside a
#: restart's failure: a store a kill left half-written is the finding.
_AT_STOP: dict[Path, str] = {}


def _held(store: Path) -> str:
    names = sorted(p for p in store.iterdir() if p.name.startswith("WiredTiger"))
    held = ", ".join(f"{p.name}={p.stat().st_size}@{p.stat().st_mtime_ns}" for p in names)
    return f"{time.time_ns()}: {held}"


def _read(path: Path) -> str:
    try:
        return path.read_text(errors="replace")
    except OSError as e:
        return f"unreadable: {e}"


class Server:
    """One server of ours: its process, port, socket path and store."""

    def __init__(self, kind: str, home: Path, port: int, args: tuple[str, ...]) -> None:
        self.port, self.home = port, home
        self.path = home / f"mongodb-{port}.sock"
        self.store = home / "db"
        self.store.mkdir(exist_ok=True)
        binary = {"mongod": MONGOD, "rust": str(RS_BINARY)}[kind]
        assert binary and Path(binary).exists(), f"no {kind} binary"
        self.log = (home / "log").open("ab")
        self.proc = subprocess.Popen(
            [binary, "--port", str(port), "--dbpath", str(self.store), *args],
            stdout=self.log,
            stderr=subprocess.STDOUT,
        )
        _start_watchdog(self.proc, str(home))

    def wait(self) -> None:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            self._alive()
            with contextlib.suppress(OSError):
                socket.create_connection(("127.0.0.1", self.port), timeout=1).close()
                # Whatever answered on the port is this server only if it is
                # still running: a port another process took answers too.
                self._alive()
                return
            time.sleep(0.1)
        raise AssertionError("the server never listened")

    def _alive(self) -> None:
        assert self.proc.poll() is None, (
            f"exit {self.proc.returncode}; full log of {self.home}:\n"
            + (self.home / "log").read_text(errors="replace")
            + f"\nwhen the last server on this store stopped: {_AT_STOP.get(self.store)}"
            + f"\nturtle: {_read(self.store / 'WiredTiger.turtle')!r}"
        )

    def client(self) -> Any:
        """A client that stays on the socket. This server says it is a
        replica set's primary and names its TCP address, so a client left
        to discover the set moves to TCP and tests nothing here; the
        standalone mongod's does not. `directConnection` keeps both.

        The selection timeout is generous: no test here expects a refusal
        from a server that is up, and 3 seconds was too few for the first
        handshake of a server on a machine at a load of 28 with its memory
        full (three of these tests failed with "No servers found yet,
        Timeout: 3.0s" and a ping the client gave up on, 2026-12-14)."""
        uri = "mongodb://" + urllib.parse.quote(str(self.path), safe="")
        return pymongo.MongoClient(
            uri, directConnection=True, serverSelectionTimeoutMS=SELECTION_MS
        )

    def stop(self, sig: int = signal.SIGTERM) -> None:
        if self.proc.poll() is None:
            self.proc.send_signal(sig)
            self.proc.wait(timeout=30)
        self.log.close()
        _AT_STOP[self.store] = _held(self.store)


@contextlib.contextmanager
def _server(kind: str, *args: str, home: Path | None = None, port: int = 0) -> Iterator[Server]:
    """A server whose socket is in a directory of its own. The directory's
    name is short: a socket's path has about 100 bytes (104 on macOS)."""
    made = home is None
    where = home or Path(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
    server = Server(kind, where, port or _free_port(), ("--unixSocketPrefix", str(where), *args))
    try:
        server.wait()
        yield server
    finally:
        server.stop()
        if made:
            shutil.rmtree(where, ignore_errors=True)


def _try(ask: Callable[[], Any]) -> Any:
    """The answer; a server's error as its code; any other failure as
    `refused`, whose wording is the driver's."""
    try:
        return ask()
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code)
    except (pymongo.errors.PyMongoError, OSError):
        return "refused"


def _both(run: Callable[[str], Any], want: Any) -> None:
    """mongod still answers `want`, and this server answers the same. A
    server that does not start (an option it does not know) is an answer."""
    assert run("mongod") == want
    try:
        got = run("rust")
    except AssertionError as e:
        got = f"did not start: {e}"
    # The message, whole: pytest cuts a long `==` diff short.
    assert got == want, f"{got}\nwanted {want}"


@pytest.mark.backlog_fixed("RM-690")
def test_the_socket_serves_and_names_its_client() -> None:
    def run(kind: str) -> tuple:
        with _server(kind) as s:
            mode = stat.S_IMODE(os.stat(s.path).st_mode) if s.path.exists() else None
            ping = _try(lambda: s.client().admin.command("ping")["ok"])
            you = _try(lambda: s.client().admin.command("whatsmyuri")["you"])
        return mode, ping, you, s.path.exists()

    _both(run, (0o700, 1.0, UNIX_PEER, False))


@pytest.mark.backlog_fixed("RM-690")
def test_the_socket_options() -> None:
    def run(kind: str) -> tuple:
        with _server(kind, "--filePermissions", "0777") as s:
            mode = stat.S_IMODE(os.stat(s.path).st_mode) if s.path.exists() else None
        with _server(kind, "--nounixsocket") as s:
            return mode, s.path.exists()

    _both(run, (0o777, False))


@pytest.mark.backlog_fixed("RM-690")
def test_a_killed_servers_socket_is_bound_over() -> None:
    def run(kind: str) -> tuple:
        home = Path(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
        try:
            with _server(kind, home=home) as s:
                s.stop(signal.SIGKILL)
                left, port = s.path.exists(), s.port
            with _server(kind, home=home, port=port) as s:
                you = _try(lambda: s.client().admin.command("whatsmyuri")["you"])
            return left, you, s.path.exists()
        finally:
            shutil.rmtree(home, ignore_errors=True)

    _both(run, (True, UNIX_PEER, False))


@pytest.mark.backlog_fixed("RM-690")
def test_the_localhost_exception_holds_over_the_socket() -> None:
    def run(kind: str) -> tuple:
        with _server(kind, "--auth") as s:
            you = _try(lambda: s.client().admin.command("whatsmyuri")["you"])
            first = _try(
                lambda: s.client().admin.command("createUser", "u", pwd="p", roles=["root"])["ok"]
            )
            return you, first, _try(lambda: s.client().t.c.find_one())

    _both(run, (UNIX_PEER, 1.0, ("err", 13)))


@pytest.mark.backlog_fixed("RM-690")
def test_the_socket_is_listed_before_tcp() -> None:
    """In the log's `Listening on` lines, FTDC's `transportLayerStats` and
    `getCmdLineOpts`, whose path is each server's own."""

    def run(kind: str) -> tuple:
        with _server(kind, "--filePermissions", "0700") as s:
            client = pymongo.MongoClient("127.0.0.1", s.port, serverSelectionTimeoutMS=SELECTION_MS)

            def named(text: str) -> str:
                return text.replace(str(s.home), "HOME").replace(str(s.port), "PORT")

            lines = client.admin.command("getLog", "global")["log"]
            logged = [
                (e["c"], e["ctx"], named(e["attr"]["address"]))
                for e in map(json.loads, lines)
                if e["id"] == 23015
            ]
            net = client.admin.command("getCmdLineOpts")["parsed"]["net"]["unixDomainSocket"]
            listed = _ftdc_listeners(client)
            return (
                logged,
                [{named(k): v for k, v in entry.items()} for entry in listed],
                {k: named(v) if isinstance(v, str) else v for k, v in net.items()},
            )

    _both(
        run,
        (
            [
                ("NETWORK", "listener", "HOME/mongodb-PORT.sock"),
                ("NETWORK", "listener", "127.0.0.1:PORT"),
            ],
            [{"HOME/mongodb-PORT.sock": 0}, {"127.0.0.1:PORT": 0}],
            {"pathPrefix": "HOME", "filePermissions": 448},
        ),
    )


def _ftdc_listeners(client: Any) -> list:
    """FTDC's first sample can be up to a second after the start."""
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        data = client.admin.command("getDiagnosticData")["data"]
        if "transportLayerStats" in data:
            return data["transportLayerStats"]["listenerSocketBacklogQueueDepths"]
        time.sleep(0.2)
    raise AssertionError("no FTDC sample")


def _kernel_mode(mode: int) -> int:
    """What this kernel leaves of `mode` after `chmod` on a socket. Linux keeps
    every bit; macOS drops the sticky bit (01000) of a non-directory for a
    non-root caller. The server asks `chmod` for the mode the C library read,
    so the kernel decides what is left, on mongod and here alike."""
    home = Path(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
    sock = socket.socket(socket.AF_UNIX)
    try:
        path = home / "k.sock"
        sock.bind(str(path))
        os.chmod(path, mode)
        return stat.S_IMODE(os.stat(path).st_mode)
    finally:
        sock.close()
        shutil.rmtree(home, ignore_errors=True)


@pytest.mark.backlog_fixed("RM-690")
@pytest.mark.parametrize(
    ("value", "want"), [("777", 0o1411), ("-1", 0o7777), ("0o700", 2), ("abc", 2)]
)
def test_file_permissions_are_read_as_c_reads_them(value: str, want: int) -> None:
    """A mode, or the exit code of a start refused over it. A mode is compared
    as the running kernel leaves it after `chmod` (see `_kernel_mode`)."""
    if value in ("777", "-1"):
        want = _kernel_mode(want)

    def run(kind: str) -> int:
        home = Path(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
        args = ("--unixSocketPrefix", str(home), "--filePermissions", value)
        server = Server(kind, home, _free_port(), args)
        try:
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline and server.proc.poll() is None:
                if server.path.exists() and _listening(server.port):
                    return stat.S_IMODE(os.stat(server.path).st_mode)
                time.sleep(0.1)
            return server.proc.returncode
        finally:
            server.stop()
            shutil.rmtree(home, ignore_errors=True)

    _both(run, want)


def _listening(port: int) -> bool:
    try:
        socket.create_connection(("127.0.0.1", port), timeout=1).close()
    except OSError:
        return False
    return True


@pytest.mark.backlog_fixed("RM-690")
@pytest.mark.parametrize(
    ("directory", "want"), [("missing", 1), ("read-only", 48), ("too-long", 100)]
)
def test_a_socket_that_cannot_be_made_stops_the_start(directory: str, want: int) -> None:
    """The exit code, and for a directory that is not one mongod's message."""
    if directory == "read-only" and os.geteuid() == 0:
        pytest.skip("root may write to a read-only directory")

    def run(kind: str) -> tuple:
        home = Path(tempfile.mkdtemp(prefix="sx", dir="/tmp"))
        prefix = home / ("p" * 100 if directory == "too-long" else "p")
        if directory != "missing":
            prefix.mkdir()
        if directory == "read-only":
            prefix.chmod(0o500)
        server = Server(kind, home, _free_port(), ("--unixSocketPrefix", str(prefix)))
        try:
            code = server.proc.wait(timeout=30)
            said = f"{prefix} must be a directory" in (home / "log").read_text()
            return code, said
        finally:
            server.stop()
            prefix.parent.chmod(0o700)
            if prefix.exists():
                prefix.chmod(0o700)
            shutil.rmtree(home, ignore_errors=True)

    _both(run, (want, directory == "missing"))
