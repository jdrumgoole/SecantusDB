"""Start and stop the bundled servers: in this process, or as child processes.

``MongoServer()`` runs the MongoDB server inside the Python process by
default, through the ``secantusdb._secantus_server`` extension.
``MongoServer(embedded=False)`` and ``PostgresServer()`` run the bundled
binaries as child processes.
"""

from __future__ import annotations

import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import urllib.parse
import weakref
from collections import deque
from pathlib import Path
from types import TracebackType
from typing import Any

_BIN_DIR = Path(__file__).resolve().parent / "bin"
_WINDOWS = sys.platform == "win32"

# Both binaries print one line naming the address they bound, e.g.
# "secantusd-mdb listening on 127.0.0.1:53211". Port 0 asks for an ephemeral
# port, so this line is the only way to learn which one was picked.
_LISTENING = re.compile(r"listening on (\S+):(\d+)")

# With `--admin-port`, `secantusd-mdb` prints a second line after that one:
# "admin console on http://127.0.0.1:53212/?t=<token>". The token is what
# opens the console, so the line is read here and kept nowhere else.
_ADMIN = re.compile(r"admin console on (http://\S+/\?t=)(\S+)")


def _split_admin_url(url: str) -> tuple[tuple[str, int], str]:
    """The ``(host, port)`` and the token of a console URL."""
    parts = urllib.parse.urlsplit(url)
    token = urllib.parse.parse_qs(parts.query).get("t", [""])[0]
    if parts.scheme != "http" or not parts.hostname or not parts.port or not token:
        raise ValueError("not an admin console URL")
    return (parts.hostname, parts.port), token


class ServerStartError(RuntimeError):
    """The server could not start: it exited, never said it was listening,
    or (in-process) the extension is missing or refused to open the store."""


class ForkedServerError(RuntimeError):
    """An in-process server was used from a forked child process.

    ``fork()`` copies the server's Python object into the child, but none of
    its threads, so only the parent can stop it. The parent's server keeps
    serving, and the child can still connect to it through ``uri``.
    """


# The in-process servers that are running, so a forked child can disown them
# (see `_disown_in_child`). Weak: an unreferenced server is not kept alive.
_RUNNING_IN_PROCESS: weakref.WeakSet[MongoServer] = weakref.WeakSet()


def _disown_in_child() -> None:
    for server in list(_RUNNING_IN_PROCESS):
        server._disown_after_fork()
    _RUNNING_IN_PROCESS.clear()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_disown_in_child)


def binary_path(name: str) -> Path:
    """The path of a bundled binary: ``"secantusd-mdb"`` or ``"secantusd-pg"``."""
    if name not in ("secantusd-mdb", "secantusd-pg"):
        raise ValueError(f"unknown SecantusDB binary {name!r}")
    path = _BIN_DIR / (name + (".exe" if _WINDOWS else ""))
    if not path.is_file():
        raise FileNotFoundError(
            f"{path} is missing: this SecantusDB install has no {name} binary for {sys.platform}"
        )
    return path


class _Server:
    _binary = ""

    def __init__(
        self,
        storage_path: str | os.PathLike[str] | None = None,
        *,
        port: int = 0,
        startup_timeout: float = 60.0,
    ) -> None:
        self._requested_storage = Path(storage_path) if storage_path is not None else None
        self._requested_port = port
        self._startup_timeout = startup_timeout
        self._proc: subprocess.Popen[str] | None = None
        self._tempdir: str | None = None
        self._output: deque[str] = deque(maxlen=200)
        self._ready = threading.Event()
        self._reader: threading.Thread | None = None
        self.storage_path: Path | None = None
        self.host = "127.0.0.1"
        self.port = 0
        # Whether the binary was asked for its admin console, whose line
        # start() then waits for as well; and the URL that line gave.
        self._expects_admin = False
        self._admin_url: str | None = None

    def _args(self, storage: Path) -> list[str]:
        raise NotImplementedError

    def start(self) -> _Server:
        if self._proc is not None:
            raise RuntimeError("server already started")
        if self._requested_storage is None:
            self._tempdir = tempfile.mkdtemp(prefix="secantusdb-")
            self.storage_path = Path(self._tempdir)
        else:
            self.storage_path = self._requested_storage
            self.storage_path.mkdir(parents=True, exist_ok=True)
        self._proc = subprocess.Popen(
            [str(binary_path(self._binary)), *self._args(self.storage_path)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
            # Its own process group on Windows, so `stop()` can send it the
            # Ctrl+Break that asks it to shut down, and not to this process.
            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if _WINDOWS else 0,
        )
        # Drain the pipe for the server's whole life, not just until the
        # banner: a pipe nobody reads fills at 64 KiB and the server blocks.
        self._reader = threading.Thread(target=self._drain, daemon=True)
        self._reader.start()
        started = self._ready.wait(self._startup_timeout) and self.port
        if not started or (self._expects_admin and self._admin_url is None):
            self.stop()
            raise ServerStartError(
                f"{self._binary} did not start within {self._startup_timeout}s:\n"
                + "".join(self._output)
            )
        return self

    def _drain(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        for line in self._proc.stdout:
            admin = _ADMIN.search(line) if self._expects_admin else None
            if admin:
                # Kept without its token: `output` and a start failure's
                # message are shown and logged, and the token is a secret.
                line = line.replace(admin.group(2), "<token>")
            self._output.append(line)
            if self._ready.is_set():
                continue
            if admin:
                self._admin_url = admin.group(1) + admin.group(2)
            else:
                match = _LISTENING.search(line)
                if match:
                    self.host, self.port = match.group(1), int(match.group(2))
            # The console's line follows the listening line: with a console
            # asked for, the server is ready when both have been read.
            if self.port and (self._admin_url is not None or not self._expects_admin):
                self._ready.set()
        # EOF: the server exited. Wake a start() still waiting for the banner.
        self._ready.set()

    @property
    def output(self) -> str:
        """The server's most recent output lines, for diagnosing a failure."""
        return "".join(self._output)

    def stop(self) -> None:
        proc, self._proc = self._proc, None
        self._admin_url = None
        if proc is not None and proc.poll() is None:
            # Ask it to shut down, as a user would: SIGTERM, and on Windows
            # Ctrl+Break, which the binaries take as SIGTERM. `terminate()` there
            # is TerminateProcess, a kill: the store would open next time
            # through crash recovery.
            if _WINDOWS:
                proc.send_signal(signal.CTRL_BREAK_EVENT)
            else:
                proc.terminate()
            try:
                proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=10)
        if self._reader is not None:
            self._reader.join(timeout=5)
            self._reader = None
        if self._tempdir is not None:
            shutil.rmtree(self._tempdir, ignore_errors=True)
            self._tempdir = None

    def __enter__(self) -> _Server:
        return self.start()

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        self.stop()


class MongoServer(_Server):
    """The MongoDB-wire server, ``secantusd-mdb``.

    With no ``storage_path`` the data lives in a temporary directory that
    is removed on ``stop()``. ``port=0`` (the default) picks a free port.

    ``embedded=True`` (the default) runs the server inside this process:
    its threads serve a real loopback TCP port, and a driver connects to
    ``uri`` as it would to ``mongod``. A crash in the server (a WiredTiger
    panic, an abort) then ends this process too. ``embedded=False`` runs the
    bundled ``secantusd-mdb`` binary as a child process instead, which
    isolates the two. The server behaves the same either way: a single-node
    ``secantus`` replica set (change streams and transactions work), test
    commands off, TTL documents expired every 60 seconds.

    ``admin=True`` also serves the server's admin console, a web page for
    browsing and administering this server, on a free loopback port
    (``admin_port=N`` picks the port, and turns the console on by itself).
    It works in both modes. Open ``admin_url`` in a browser::

        with MongoServer(admin=True) as server:
            print(server.admin_url)

    ``admin_url`` holds the console's token, made anew at each start:
    whoever has it reaches the console, and without access control the
    console can do what any client of the server can. ``admin_address``
    is the console's ``(host, port)`` and ``admin_token`` the token alone;
    all three are ``None`` when no console is being served. The console is
    plain HTTP and the launcher binds it to ``127.0.0.1`` only.

    In-process, the server does not survive ``fork()`` into the child: a
    forked child can still connect to the parent's server through ``uri``,
    and leaving the parent's ``with`` block there does nothing, but
    ``stop()`` in the child raises :class:`ForkedServerError`. Use the
    ``spawn`` start method for ``multiprocessing`` (the default on macOS),
    or start the server after forking.
    """

    _binary = "secantusd-mdb"

    def __init__(
        self,
        storage_path: str | os.PathLike[str] | None = None,
        *,
        port: int = 0,
        startup_timeout: float = 60.0,
        embedded: bool = True,
        admin: bool = False,
        admin_port: int | None = None,
    ) -> None:
        super().__init__(storage_path, port=port, startup_timeout=startup_timeout)
        if admin_port is not None and not 0 <= admin_port <= 65535:
            raise ValueError(f"admin_port must be between 0 and 65535, not {admin_port!r}")
        self.embedded = embedded
        # The console's port when one is asked for (0: a free one), else None.
        self._requested_admin_port: int | None = (
            (admin_port or 0) if admin or admin_port is not None else None
        )
        self._expects_admin = self._requested_admin_port is not None
        self._handle: Any = None
        self._forked = False

    def _args(self, storage: Path) -> list[str]:
        args = ["--port", str(self._requested_port), "--storage-path", str(storage)]
        if self._requested_admin_port is not None:
            # `--admin-bind` is left at the binary's default, 127.0.0.1.
            args += ["--admin-port", str(self._requested_admin_port)]
        return args

    @property
    def uri(self) -> str:
        """A connection string for pymongo or any MongoDB driver."""
        return f"mongodb://{self.host}:{self.port}/"

    @property
    def admin_url(self) -> str | None:
        """The address that opens the admin console, its token included, or
        ``None`` when no console is being served. Treat it as a password."""
        return self._admin_url

    @property
    def admin_address(self) -> tuple[str, int] | None:
        """The admin console's ``(host, port)``, or ``None``."""
        return _split_admin_url(self._admin_url)[0] if self._admin_url else None

    @property
    def admin_token(self) -> str | None:
        """The admin console's token, or ``None``: what ``admin_url`` carries
        as ``?t=``, and what a script sends as the ``X-Admin-Token`` header."""
        return _split_admin_url(self._admin_url)[1] if self._admin_url else None

    def __repr__(self) -> str:
        # Never the token: a repr ends up in logs and tracebacks.
        mode = "in-process" if self.embedded else "child process"
        if self._handle is None and self._proc is None:
            return f"<MongoServer ({mode}) not running>"
        address = self.admin_address
        console = f", admin console on {address[0]}:{address[1]}" if address else ""
        return f"<MongoServer ({mode}) at {self.host}:{self.port}{console}>"

    @property
    def output(self) -> str:
        """The server's most recent output lines, for diagnosing a failure.

        Always empty in-process: the server then writes its messages to this
        process's stderr.
        """
        return "" if self.embedded else super().output

    def start(self) -> MongoServer:
        if not self.embedded:
            super().start()
            return self
        if self._forked:
            raise ForkedServerError(
                "this MongoServer was started in the parent process; a forked child cannot use it"
            )
        if self._handle is not None:
            raise RuntimeError("server already started")
        try:
            from secantusdb import _secantus_server
        except ImportError as exc:
            raise ServerStartError(
                "this SecantusDB install has no in-process server for Python "
                f"{sys.version.split()[0]} on {sys.platform} (the "
                "secantusdb._secantus_server extension is not installed); pass "
                "embedded=False to run secantusd-mdb as a child process"
            ) from exc
        if self._requested_storage is None:
            self._tempdir = tempfile.mkdtemp(prefix="secantusdb-")
            self.storage_path = Path(self._tempdir)
        else:
            self.storage_path = self._requested_storage
            self.storage_path.mkdir(parents=True, exist_ok=True)
        # Passed only when a console is asked for: the extension serves none
        # by default, as the daemon does without `--admin-port`.
        admin: dict[str, Any] = (
            {"admin_port": self._requested_admin_port}
            if self._requested_admin_port is not None
            else {}
        )
        try:
            # The daemon's defaults, so the two modes behave the same: the
            # single-node `secantus` replica set, mongod's test commands off,
            # the TTL monitor on at mongod's 60 seconds.
            self._handle = _secantus_server.RustServer(
                str(self.storage_path),
                port=self._requested_port,
                replica_set_name="secantus",
                enable_test_commands=False,
                ttl_sweep_seconds=60.0,
                **admin,
            )
            if self._expects_admin:
                # Checked here, not trusted: a console asked for and not
                # served is a failure to start, never a server without one.
                self._admin_url = self._handle.admin_url
                _split_admin_url(self._admin_url or "")
        except Exception as exc:
            handle, self._handle = self._handle, None
            self._admin_url = None
            if handle is not None:
                handle.stop()
            self._remove_tempdir()
            raise ServerStartError(f"{self._binary} did not start in-process: {exc}") from exc
        self.host, self.port = self._handle.address
        _RUNNING_IN_PROCESS.add(self)
        return self

    def stop(self) -> None:
        if not self.embedded:
            super().stop()
            return
        if self._forked:
            raise ForkedServerError(
                "this MongoServer was started in the parent process; only the parent can stop it"
            )
        handle, self._handle = self._handle, None
        self._admin_url = None
        _RUNNING_IN_PROCESS.discard(self)
        if handle is not None:
            try:
                handle.stop()
            except RuntimeError as exc:
                # WiredTiger's final checkpoint failed. The directory is kept,
                # temporary or not: the store is the evidence.
                self._tempdir = None
                raise RuntimeError(
                    f"{self._binary} at {self.storage_path} did not stop cleanly: {exc}"
                ) from exc
        self._remove_tempdir()

    def _remove_tempdir(self) -> None:
        if self._tempdir is not None:
            shutil.rmtree(self._tempdir, ignore_errors=True)
            self._tempdir = None

    def _disown_after_fork(self) -> None:
        """In a forked child: forget the parent's server without stopping it."""
        handle, self._handle = self._handle, None
        if handle is not None:
            handle._abandon_after_fork()
        # The temporary directory is the parent's to remove.
        self._tempdir = None
        self._forked = True

    def __enter__(self) -> MongoServer:
        return self.start()

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        # A forked child leaving the parent's `with` block: the server is the
        # parent's, so there is nothing to stop. Only an explicit stop() in
        # the child raises.
        if self._forked:
            return
        self.stop()


class PostgresServer(_Server):
    """The PostgreSQL-wire server, ``secantusd-pg`` (beta).

    With no ``storage_path`` the data lives in a temporary directory that
    is removed on ``stop()``. ``port=0`` (the default) picks a free port.
    """

    _binary = "secantusd-pg"

    def _args(self, storage: Path) -> list[str]:
        return [str(storage), f"127.0.0.1:{self._requested_port}"]

    @property
    def dsn(self) -> str:
        """A connection string for psycopg or any PostgreSQL driver."""
        return f"postgresql://postgres@{self.host}:{self.port}/postgres"
