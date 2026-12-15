"""Smoke test for the standalone ``secantusdb`` Rust server binary (R7).

Launches the compiled binary on an ephemeral port, reads the bound address
from its stdout banner, drives a pymongo handshake + CRUD round-trip over
real TCP, then SIGTERMs it and asserts a clean exit.

Skipped unless the binary exists: build it with
``cargo build --manifest-path crates/secantusdb/Cargo.toml`` (WiredTiger
required — set SECANTUS_WT_INCLUDE / SECANTUS_WT_LIB), or point
``SECANTUSDB_BIN`` at a prebuilt binary. ``invoke rust-binary-test`` does
both.
"""

from __future__ import annotations

import os
import pathlib
import re
import signal
import socket
import subprocess
import sys
import threading
import time

import pytest

from tests.server_pipes import watch_server

pymongo = pytest.importorskip("pymongo")

_REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
_BANNER = re.compile(r"secantusd-mdb listening on (\S+):(\d+)")


def _source_tree_of(binary: pathlib.Path) -> str | None:
    """The tree hash the binary was stamped with, or None if it carries none."""
    out = subprocess.run([str(binary), "--version"], capture_output=True, text=True, timeout=60)
    for line in out.stdout.splitlines():
        if line.startswith("tree: "):
            return line[len("tree: ") :].strip()
    return None


def _tree_at_head() -> str | None:
    out = subprocess.run(
        ["git", "rev-parse", "HEAD:crates"],
        cwd=_REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=60,
    )
    return out.stdout.strip() if out.returncode == 0 else None


def _binary_path() -> pathlib.Path | None:
    env = os.environ.get("SECANTUSDB_BIN")
    if env:
        p = pathlib.Path(env)
        # Windows: the caller may hand us a path without the `.exe` suffix —
        # `command -v secantusd-mdb` under Git Bash does exactly that.
        if not p.exists() and sys.platform == "win32" and not p.suffix:
            p = p.with_suffix(".exe")
        if not p.exists():
            # Deliberately fatal, not a skip. Setting SECANTUSDB_BIN means "smoke
            # THIS artifact" — it is how CI points the suite at the binary it is
            # about to publish. Degrading to a skip there lets a release ship a
            # binary that was never exercised, with the step still green: exactly
            # what happened when the Windows lane was first enabled and pytest
            # reported `4 skipped` under a passing checkmark. An unresolvable
            # path is a caller bug, so fail loudly.
            raise RuntimeError(
                f"SECANTUSDB_BIN={env!r} does not exist"
                + (f" (nor {p})" if str(p) != env else "")
                + ". Point it at a built secantusd-mdb binary, or unset it to let "
                "the suite discover one under crates/secantusdb/target/."
            )
        return p
    # Prefer the release binary, which is the shipped artifact and much faster
    # than a debug build under the full parallel suite -- but only when it was
    # built from HEAD. The provenance check in conftest verifies the DEBUG
    # binary, so a stale release binary picked ahead of it was smoked unchecked:
    # a 29 September beta.165 build, older than the SIGTERM fix, failed the
    # signal tests deterministically and read as a regression (RM-112).
    found = []
    for profile in ("release", "debug"):
        p = _REPO_ROOT / "crates" / "secantusdb" / "target" / profile / "secantusd-mdb"
        if sys.platform == "win32":
            p = p.with_suffix(".exe")
        if p.exists():
            found.append((profile, p))
    head = _tree_at_head()
    if head is None:
        # No git to judge staleness by (an unpacked sdist): keep the preference.
        return found[0][1] if found else None
    for _profile, p in found:
        if _source_tree_of(p) == head:
            return p
    # Nothing built from HEAD. The debug binary is the one conftest's check
    # covers (it aborts the run on a stale one unless told to measure an old
    # build), so smoke that; a stale release binary alone is never smoked.
    for profile, p in found:
        if profile == "debug":
            return p
    return None


_BIN = _binary_path()
pytestmark = pytest.mark.skipif(
    _BIN is None,
    reason="secantusdb binary not built (cargo build --manifest-path "
    "crates/secantusdb/Cargo.toml, or set SECANTUSDB_BIN)",
)


# Graceful shutdown is signalled differently on Windows. `Popen.send_signal`
# maps SIGTERM to TerminateProcess there — an immediate kill that exits 1 and
# runs no handler, so the clean-exit these tests assert could never happen. The
# binary uses the `ctrlc` crate (with `termination`), which on Windows installs
# a console control handler, so CTRL_BREAK_EVENT reaches the same shutdown path
# SIGTERM takes on Unix. It is delivered to a process GROUP, hence the
# CREATE_NEW_PROCESS_GROUP flag below — without it the break would also hit the
# pytest process running the test.
_WINDOWS = sys.platform == "win32"
_SPAWN_KWARGS: dict[str, object] = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if _WINDOWS else {}
)


class _Drain:
    """Reads a server's pipe to its end on a thread, keeping what it read.

    A pipe nobody reads fills, and the server then blocks in its next log
    write -- holding whatever it held, so every connection stalls and pymongo,
    its heartbeats unanswered, cancels the operation in flight. A Windows
    anonymous pipe fills at ~4 KiB, a handful of `Slow query` lines at
    `slowms: 0` (2026-11-10 to 11-11: every push to main failed
    test_slow_operations_are_logged_... with `_OperationCancelled`); Linux's
    64 KiB only hid it.
    """

    def __init__(self, pipe: object) -> None:
        self._lines: list[str] = []
        self._thread = threading.Thread(target=self._read, args=(pipe,), daemon=True)
        self._thread.start()

    def _read(self, pipe: object) -> None:
        for line in pipe:  # type: ignore[attr-defined]
            self._lines.append(line)

    def text(self) -> str:
        """Everything the server wrote, once it has exited (or 10 s on)."""
        self._thread.join(timeout=10)
        return "".join(self._lines)


#: Each started server's stderr, by pid.
_STDERR: dict[int, _Drain] = {}


def _start(args: list[str], **kwargs: object) -> subprocess.Popen[str]:
    """The binary with ``args``, both pipes read for as long as it runs:
    stderr from here, stdout by `_bound_address` once it has the banner."""
    assert _BIN is not None
    proc = subprocess.Popen(
        [str(_BIN), *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        **kwargs,  # type: ignore[call-overload]
    )
    watch_server(proc, None)
    _STDERR[proc.pid] = _Drain(proc.stderr)
    return proc


def _stderr(proc: subprocess.Popen[str]) -> str:
    """What a `_start`ed server wrote to standard error."""
    return _STDERR[proc.pid].text()


def _request_shutdown(proc: subprocess.Popen[str]) -> None:
    """Ask the daemon to stop the way a user would, per platform."""
    proc.send_signal(signal.CTRL_BREAK_EVENT if _WINDOWS else signal.SIGTERM)


@pytest.fixture
def daemon(tmp_path: pathlib.Path) -> subprocess.Popen[str]:
    proc = _start(["--port", "0", "--storage-path", str(tmp_path / "data")], **_SPAWN_KWARGS)
    try:
        yield proc
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)


def _bound_address(proc: subprocess.Popen[str]) -> tuple[str, int]:
    assert proc.stdout is not None
    # A store that recovers says what it replayed before it listens.
    line, m = "", None
    for _ in range(20):
        line = proc.stdout.readline()
        m = _BANNER.search(line)
        if m or not line:
            break
    assert m, f"no listening banner in the first stdout lines: {line!r}"
    _Drain(proc.stdout)
    return m.group(1), int(m.group(2))


def test_binary_serves_pymongo_and_exits_cleanly(
    daemon: subprocess.Popen[str],
) -> None:
    host, port = _bound_address(daemon)
    client: pymongo.MongoClient = pymongo.MongoClient(
        host=host, port=port, serverSelectionTimeoutMS=10_000
    )
    try:
        assert client.admin.command("ping")["ok"] == 1.0
        hello = client.admin.command("hello")
        assert hello["setName"] == "secantus"

        col = client.smoke.things
        col.insert_many([{"_id": i, "n": i * 2} for i in range(5)])
        assert col.count_documents({}) == 5
        assert sorted(d["_id"] for d in col.find({"n": {"$gt": 4}})) == [3, 4]
        col.update_one({"_id": 0}, {"$set": {"n": 99}})
        assert col.find_one({"_id": 0})["n"] == 99
        (total,) = col.aggregate([{"$group": {"_id": None, "s": {"$sum": "$n"}}}])
        assert total["s"] == 99 + 2 + 4 + 6 + 8
    finally:
        client.close()

    _request_shutdown(daemon)
    assert daemon.wait(timeout=15) == 0, _stderr(daemon)


def test_a_tailable_cursor_on_the_oplog_sees_a_new_entry(
    daemon: subprocess.Popen[str],
) -> None:
    """`local.oplog.rs` is a capped collection of its own table (phase 4b of
    the storage-model plan): a tailable awaitData cursor on it returns the
    entries there are, and then one a later write adds. Each entry's `ts` is
    its RecordId."""
    host, port = _bound_address(daemon)
    client: pymongo.MongoClient = pymongo.MongoClient(
        host=host, port=port, serverSelectionTimeoutMS=10_000
    )
    try:
        client.tail.c.insert_one({"_id": 1})
        oplog = client.local["oplog.rs"]
        cursor = oplog.find(
            {"ns": "tail.c", "op": "i"},
            cursor_type=pymongo.CursorType.TAILABLE_AWAIT,
        ).max_await_time_ms(500)
        first = list(cursor)
        assert [e["o"]["_id"] for e in first] == [1]
        ts = first[0]["ts"]
        (with_id,) = oplog.find({"ns": "tail.c", "op": "i"}, show_record_id=True)
        assert with_id["$recordId"] == (ts.time << 32) | ts.inc
        client.tail.c.insert_one({"_id": 2})
        seen: list[int] = []
        deadline = time.monotonic() + 10
        while not seen and time.monotonic() < deadline:
            seen = [e["o"]["_id"] for e in cursor]
        assert seen == [2]
        assert cursor.alive
    finally:
        client.close()
    _request_shutdown(daemon)
    assert daemon.wait(timeout=15) == 0, _stderr(daemon)


def test_slow_operations_are_logged_and_the_threshold_is_server_wide(
    daemon: subprocess.Popen[str],
) -> None:
    """An operation at or over ``slowms`` writes one ``Slow query`` line.

    mongod does this at any profiling level, and it is the only record of where
    a stall was: the client sees one slow call and nothing else. ``slowms`` is
    server-wide on mongod 8.2.11 -- set through one database, read back through
    another -- and an awaitData ``getMore`` that only waited is not slow.
    """
    host, port = _bound_address(daemon)
    client: pymongo.MongoClient = pymongo.MongoClient(
        host=host, port=port, serverSelectionTimeoutMS=10_000
    )

    def slow_lines() -> list[str]:
        log = client.admin.command("getLog", "global")["log"]
        return [line for line in log if "Slow query" in line]

    try:
        col = client.smoke.things
        col.insert_one({"_id": 0})
        with col.watch(max_await_time_ms=300) as stream:
            assert stream.try_next() is None
            assert stream.try_next() is None
        # Only the getMore lines: on a loaded machine the insert above can
        # honestly take 100 ms and be logged.
        waited = [line for line in slow_lines() if '"command":{"getMore":' in line]
        assert waited == [], "an idle awaitData getMore was logged as slow"

        was = client.smoke.command("profile", 0, slowms=0)
        assert (was["slowms"], was["sampleRate"]) == (100, 1.0)
        assert client.other.command("profile", -1)["slowms"] == 0

        col.insert_many([{"_id": i} for i in range(1, 6)])
        with pytest.raises(pymongo.errors.OperationFailure):
            client.smoke.command({"find": "things", "filter": {"$bad": 1}})
        client.smoke.command("profile", 0, slowms=100)
        lines = slow_lines()
        assert any(
            '"ns":"smoke.things","collectionType":"normal","command":{"insert":"things"' in x
            and '"ninserted":5' in x
            for x in lines
        ), lines
        assert any('"command":{"find":"things"' in x and '"errCode":2' in x for x in lines), lines

        # Above the threshold nothing is logged, however slow the machine.
        client.smoke.command("profile", 0, slowms=3_600_000)
        before = len(slow_lines())
        col.insert_one({"_id": 99})
        assert col.count_documents({}) == 7
        assert len(slow_lines()) == before
    finally:
        client.close()

    _request_shutdown(daemon)
    assert daemon.wait(timeout=15) == 0
    stderr = _stderr(daemon)
    # mongod's structured log line, on standard error as in `getLog`.
    assert (
        '"msg":"Slow query","attr":{"type":"command","isFromUserConnection":true,'
        '"ns":"smoke.things","collectionType":"normal","command":{"insert":"things"' in stderr
    ), stderr


def test_standalone_flag_drops_replica_set(tmp_path: pathlib.Path) -> None:
    proc = _start(
        ["--port", "0", "--storage-path", str(tmp_path / "data"), "--standalone"],
        **_SPAWN_KWARGS,
    )
    try:
        host, port = _bound_address(proc)
        client: pymongo.MongoClient = pymongo.MongoClient(
            host=host, port=port, serverSelectionTimeoutMS=10_000, directConnection=True
        )
        try:
            assert "setName" not in client.admin.command("hello")
        finally:
            client.close()
        _request_shutdown(proc)
        assert proc.wait(timeout=15) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)


def test_bad_args_exit_2() -> None:
    assert _BIN is not None
    res = subprocess.run([str(_BIN), "--bogus"], capture_output=True, text=True, timeout=30)
    assert res.returncode == 2
    assert "--bogus" in res.stderr


def test_help_exits_zero() -> None:
    assert _BIN is not None
    res = subprocess.run([str(_BIN), "--help"], capture_output=True, text=True, timeout=30)
    assert res.returncode == 0
    assert "--storage-path" in res.stdout
    assert "service install" in res.stdout


def test_mongods_dbpath_and_bind_ip_spellings_serve(tmp_path: pathlib.Path) -> None:
    """``--dbpath`` and ``--bind_ip`` are mongod's names for ``--storage-path``
    and ``--host``; ``getCmdLineOpts`` reports them where mongod does."""
    data = tmp_path / "data"
    proc = _start(["--port", "0", "--dbpath", str(data), "--bind_ip", "127.0.0.1"], **_SPAWN_KWARGS)
    try:
        host, port = _bound_address(proc)
        assert host == "127.0.0.1"
        client: pymongo.MongoClient = pymongo.MongoClient(
            host=host, port=port, serverSelectionTimeoutMS=10_000
        )
        try:
            parsed = client.admin.command("getCmdLineOpts")["parsed"]
            assert parsed["storage"]["dbPath"] == str(data)
            assert parsed["net"]["bindIp"] == "127.0.0.1"
            client.t.c.insert_one({"x": 1})
        finally:
            client.close()
        _request_shutdown(proc)
        assert proc.wait(timeout=15) == 0, _stderr(proc)
        assert data.is_dir()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)


def _service(home: pathlib.Path, *words: str) -> subprocess.CompletedProcess[str]:
    """``secantusd-mdb service ...`` with ``home`` as the user's home, so no
    test touches the real ~/.secantus, LaunchAgents or systemd units."""
    assert _BIN is not None
    env = {k: v for k, v in os.environ.items() if k != "XDG_CONFIG_HOME"}
    env["HOME"] = str(home)
    return subprocess.run(
        [str(_BIN), "service", *words], capture_output=True, text=True, timeout=60, env=env
    )


def _service_file(home: pathlib.Path) -> pathlib.Path:
    if sys.platform == "darwin":
        return home / "Library" / "LaunchAgents" / "com.secantusdb.secantusd-mdb.plist"
    return home / ".config" / "systemd" / "user" / "secantusd-mdb.service"


def _service_binary(home: pathlib.Path) -> pathlib.Path:
    """Where ``service install`` copies the binary: ``~/.secantus/bin``, or on
    Windows ``%ProgramFiles%\\SecantusDB\\bin``, which only administrators can
    write -- the service runs it as LocalSystem."""
    if _WINDOWS:
        program_files = pathlib.Path(os.environ.get("PROGRAMFILES", r"C:\Program Files"))
        return program_files / "SecantusDB" / "bin" / "secantusd-mdb.exe"
    return home / ".secantus" / "bin" / "secantusd-mdb"


def test_service_install_dry_run_shows_the_service_and_writes_nothing(
    tmp_path: pathlib.Path,
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    res = _service(home, "install", "--dry-run", "--port", "27999")
    assert res.returncode == 0, res.stderr
    out = res.stdout
    binary = _service_binary(home)
    data = home / ".secantus" / "data"
    log = home / ".secantus" / "secantusd-mdb.log"
    assert f"cp {_BIN.resolve()} {binary}" in out
    assert f"mkdir -p {data}" in out
    if _WINDOWS:
        # A Service Control Manager service, as `mongod --install` makes one:
        # an installed one is removed first, then the quoted binary runs
        # `service run` with the user's home, the options and the store.
        assert "sc.exe stop secantusd-mdb, wait until it has stopped" in out
        tail = subprocess.list2cmdline(
            ["service", "run", "--home", str(home), "--port", "27999", "--storage-path", str(data)]
        )
        assert f'  command line: "{binary}" {tail}\n' in out
        assert (
            "start: automatic; account: LocalSystem; on failure: no restart; "
            "preshutdown timeout: 600000 ms"
        ) in out
        assert out.rstrip().endswith("sc.exe start secantusd-mdb")
        assert list(home.iterdir()) == []
        return
    assert f"write {_service_file(home)}:" in out
    if sys.platform == "darwin":
        # The server runs as the copied binary with the given options and the
        # default store; mongod's open-file limit; no restart after an exit.
        assert (
            f"<string>{binary}</string>\n        <string>--port</string>\n"
            f"        <string>27999</string>\n        <string>--storage-path</string>\n"
            f"        <string>{data}</string>"
        ) in out
        assert f"<string>{log}</string>" in out
        assert "<key>KeepAlive</key>\n    <false/>" in out
        assert "<integer>64000</integer>" in out
        assert "launchctl bootstrap gui/" in out
    else:
        assert f"ExecStart={binary} --port 27999 --storage-path {data}\n" in out
        assert f"StandardOutput=append:{log}\n" in out
        assert "LimitNOFILE=64000\n" in out
        assert "Restart=" not in out
        assert "systemctl --user restart secantusd-mdb.service" in out
    # A dry run creates nothing.
    assert list(home.iterdir()) == []


def test_service_uninstall_dry_run_keeps_the_data(tmp_path: pathlib.Path) -> None:
    home = tmp_path / "home"
    home.mkdir()
    res = _service(home, "uninstall", "--dry-run")
    assert res.returncode == 0, res.stderr
    if _WINDOWS:
        assert "sc.exe delete secantusd-mdb" in res.stdout
    else:
        assert f"rm -f {_service_file(home)}" in res.stdout
    assert f"rm -f {_service_binary(home)}" in res.stdout
    assert str(home / ".secantus" / "data") not in res.stdout
    assert str(home / ".secantus" / "secantusd-mdb.log") not in res.stdout


def test_service_status_when_not_installed_exits_3(tmp_path: pathlib.Path) -> None:
    if _WINDOWS and _windows_service_installed():
        pytest.fail("a secantusd-mdb Windows service is installed on this machine")
    res = _service(tmp_path, "status")
    assert res.returncode == 3, res.stderr
    assert "not installed" in res.stdout


def _windows_service_installed() -> bool:
    return subprocess.run(["sc.exe", "query", "secantusd-mdb"], capture_output=True).returncode == 0


def _sc_qc(name: str = "secantusd-mdb") -> str:
    res = subprocess.run(["sc.exe", "qc", name, "4096"], capture_output=True, text=True, timeout=60)
    assert res.returncode == 0, res.stdout + res.stderr
    return res.stdout


# Installing a real service needs an elevated prompt and replaces any
# `secantusd-mdb` service the machine has, under LocalSystem with a binary in
# Program Files: it runs only where SECANTUS_TEST_WINDOWS_SERVICE=1 says the
# machine is disposable -- CI's Windows lane, whose runner is elevated. What
# is not run elsewhere is this one cycle; the steps it executes are shown, and
# checked, by the dry-run tests above on every platform.
@pytest.mark.skipif(not _WINDOWS, reason="the Windows Service Control Manager")
@pytest.mark.skipif(
    os.environ.get("SECANTUS_TEST_WINDOWS_SERVICE") != "1",
    reason="installs a real LocalSystem service: CI's Windows lane sets "
    "SECANTUS_TEST_WINDOWS_SERVICE=1",
)
def test_windows_service_serves_and_stops_cleanly(tmp_path: pathlib.Path) -> None:
    """RM-730: ``service install`` registers a Service Control Manager service
    as ``mongod --install`` does (auto start, LocalSystem, no failure
    actions, mongod's 10-minute preshutdown timeout), it serves pymongo, and
    ``service uninstall`` stops it through the SCM's STOP -- a clean close,
    which empties ``mongod.lock`` as mongod's does -- and removes it, keeping
    the data and the log."""
    import winreg

    assert not _windows_service_installed(), "a secantusd-mdb service is already installed"
    home = tmp_path / "home"
    home.mkdir()
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    data = home / ".secantus" / "data"
    log = home / ".secantus" / "secantusd-mdb.log"
    try:
        res = _service(home, "install", "--port", str(port))
        assert res.returncode == 0, res.stdout + res.stderr
        assert f"running as a Windows service, listening on 127.0.0.1:{port}" in res.stdout

        qc = _sc_qc()
        assert re.search(r"START_TYPE\s+: 2\s+AUTO_START", qc), qc
        assert re.search(r"SERVICE_START_NAME\s+: LocalSystem", qc), qc
        assert f'"{_service_binary(home)}" service run --home ' in qc, qc
        with winreg.OpenKey(
            winreg.HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Services\secantusd-mdb"
        ) as key:
            assert winreg.QueryValueEx(key, "PreshutdownTimeout")[0] == 600000
            with pytest.raises(FileNotFoundError):
                winreg.QueryValueEx(key, "FailureActions")

        status = _service(home, "status")
        assert status.returncode == 0, status.stdout + status.stderr
        assert re.search(r"running \(Service Control Manager, pid \d+\)", status.stdout)
        assert f"listening on: 127.0.0.1:{port}" in status.stdout

        client: pymongo.MongoClient = pymongo.MongoClient(
            host="127.0.0.1", port=port, serverSelectionTimeoutMS=10_000
        )
        try:
            client.svc.things.insert_one({"_id": 1, "kept": True})
            assert client.svc.things.find_one({"_id": 1}) == {"_id": 1, "kept": True}
        finally:
            client.close()
        lock = data / "mongod.lock"
        assert lock.stat().st_size > 0, "an open store holds its pid in mongod.lock"

        res = _service(home, "uninstall")
        assert res.returncode == 0, res.stdout + res.stderr
        assert "secantusd-mdb service removed." in res.stdout
        assert not _windows_service_installed()
        # A clean close empties the lock file; a kill leaves the pid in it.
        assert lock.exists() and lock.stat().st_size == 0, log.read_text(errors="replace")
        assert not _service_binary(home).exists()
        assert (data / "WiredTiger").exists() and log.exists()
        assert f"secantusd-mdb listening on 127.0.0.1:{port}" in log.read_text(errors="replace")
    finally:
        if _windows_service_installed():
            _service(home, "uninstall")


@pytest.mark.skipif(not _WINDOWS, reason="the Windows Service Control Manager")
@pytest.mark.skipif(
    os.environ.get("SECANTUS_TEST_WINDOWS_SERVICE") != "1",
    reason="installs a real LocalSystem service: CI's Windows lane sets "
    "SECANTUS_TEST_WINDOWS_SERVICE=1",
)
def test_mongods_install_flags_make_a_service(tmp_path: pathlib.Path) -> None:
    """RM-10021: mongod's own ``--install`` flags register the service mongod
    8.2.11 registers -- under the ``--serviceName`` given, auto start,
    LocalSystem, the server's own command line with ``--service`` and without
    the service options, not started -- ``net start`` serves pymongo from it,
    and ``--remove`` stops it cleanly and removes it. The refusals before the
    Service Control Manager is reached are compared with mongod's in
    ``tests/backlog/test_rm_windows_service_options.py``."""
    assert _BIN is not None
    name = f"secantus-smoke-{os.getpid()}"
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    data = tmp_path / "data"
    data.mkdir()
    log = tmp_path / "server.log"

    def installed() -> bool:
        return subprocess.run(["sc.exe", "query", name], capture_output=True).returncode == 0

    try:
        res = subprocess.run(
            [
                str(_BIN),
                "--install",
                "--serviceName",
                name,
                "--serviceDisplayName",
                "SecantusDB smoke",
                "--serviceDescription",
                "RM-10021 smoke",
                "--port",
                str(port),
                "--dbpath",
                str(data),
                "--logpath",
                str(log),
            ],
            capture_output=True,
            text=True,
            timeout=120,
        )
        # As mongod's, the install's own lines go to the log file.
        said = log.read_text(errors="replace")
        assert res.returncode == 0, res.stdout + res.stderr + said
        assert f"Service {name} (SecantusDB smoke) installed" in said, said
        assert f"net start {name}" in said, said

        qc = _sc_qc(name)
        assert re.search(r"START_TYPE\s+: 2\s+AUTO_START", qc), qc
        assert re.search(r"SERVICE_START_NAME\s+: LocalSystem", qc), qc
        assert re.search(r"DISPLAY_NAME\s+: SecantusDB smoke", qc), qc
        line = re.search(r"BINARY_PATH_NAME\s+: (.*)", qc)
        assert line, qc
        # This binary, quoted, then the server's own words and `--service`.
        exe, _, rest = line.group(1).strip().partition('" ')
        assert os.path.samefile(exe.lstrip('"'), _BIN), qc
        assert rest.startswith(f"--port {port} --dbpath "), qc
        assert rest.endswith(" --service"), qc
        for gone in ("--install", "--serviceName", "--serviceDisplayName", "--serviceDescription"):
            assert gone not in rest, qc
        desc = subprocess.run(
            ["sc.exe", "qdescription", name], capture_output=True, text=True, timeout=60
        )
        assert "RM-10021 smoke" in desc.stdout, desc.stdout
        state = subprocess.run(["sc.exe", "query", name], capture_output=True, text=True)
        assert re.search(r"STATE\s+: 1\s+STOPPED", state.stdout), "install must not start it"

        started = subprocess.run(
            ["net", "start", name], capture_output=True, text=True, timeout=300
        )
        assert started.returncode == 0, started.stdout + started.stderr
        client: pymongo.MongoClient = pymongo.MongoClient(
            host="127.0.0.1", port=port, serverSelectionTimeoutMS=10_000
        )
        try:
            client.svc.things.insert_one({"_id": 1, "kept": True})
            assert client.svc.things.find_one({"_id": 1}) == {"_id": 1, "kept": True}
        finally:
            client.close()
        lock = data / "mongod.lock"
        assert lock.stat().st_size > 0, "an open store holds its pid in mongod.lock"

        res = subprocess.run(
            [str(_BIN), "--remove", "--serviceName", name],
            capture_output=True,
            text=True,
            timeout=900,
        )
        assert res.returncode == 0, res.stdout + res.stderr
        assert f"Service {name} removed" in res.stdout, res.stdout
        assert not installed()
        # A clean close empties the lock file; a kill leaves the pid in it.
        assert lock.exists() and lock.stat().st_size == 0, log.read_text(errors="replace")
        assert f"listening on 127.0.0.1:{port}" in log.read_text(errors="replace")
    finally:
        if installed():
            subprocess.run([str(_BIN), "--remove", "--serviceName", name], timeout=900)


def test_service_bad_action_exits_2(tmp_path: pathlib.Path) -> None:
    res = _service(tmp_path, "start")
    assert res.returncode == 2
    assert "install, uninstall or status" in res.stderr
    res = _service(tmp_path, "install", "--port", "nope")
    assert res.returncode == 2
    assert "--port" in res.stderr


def test_binary_was_built_from_this_tree() -> None:
    """A stale binary must not be smoked as though it were the release artifact.

    Reading the stamp means SPAWNING the binary, which is a different mechanism
    from importing a module attribute the way the `_secantus_core` check does —
    verified here rather than assumed, since the process boundary was the part
    nobody had looked at.

    HARD failure only when ``SECANTUSDB_BIN`` is set. That variable means "smoke THIS
    artifact", which is how the release workflow points the suite at the binary
    it is about to publish — exactly when staleness would ship. A locally
    discovered binary only reports, because failing someone who built an hour
    ago and has since edited an unrelated crate is how a check gets disabled.

    Compared against HEAD, not the working copy, so an uncommitted edit does not
    fail anyone mid-change.
    """
    assert _BIN is not None
    stamped = _source_tree_of(_BIN)
    head = _tree_at_head()
    if stamped is None:
        pytest.skip("binary carries no source stamp (built without git, or pre-stamp)")
    if head is None:
        pytest.skip("no git here to compare against")
    if stamped == head:
        return
    message = (
        f"{_BIN.name} was built from crates tree {stamped[:12]}, but HEAD has "
        f"{head[:12]} — the binary is stale. Rebuild it:\n"
        f"    cargo build --manifest-path crates/secantusdb/Cargo.toml\n"
        f"Smoking a stale binary proves only that OLD code works."
    )
    if os.environ.get("SECANTUSDB_BIN"):
        pytest.fail(message)
    print(f"\nNOTE: {message}")


def _block_stop_signals() -> None:
    signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM, signal.SIGINT})


def _ignore_stop_signals() -> None:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    signal.signal(signal.SIGINT, signal.SIG_IGN)


# POSIX only: Windows has no signal mask or inherited dispositions, so there
# is nothing to reproduce there.
@pytest.mark.skipif(_WINDOWS, reason="no signal mask or inherited dispositions")
@pytest.mark.parametrize("inherit", [_block_stop_signals, _ignore_stop_signals])
def test_stops_on_sigterm_sent_at_the_banner_whatever_the_parent_left(
    tmp_path: pathlib.Path, inherit: object
) -> None:
    """A parent may leave SIGTERM blocked or ignored (both survive exec), and
    a harness sends SIGTERM the moment it reads the banner. Before batch 58
    the stop handler was installed AFTER the banner, so that SIGTERM was
    ignored (blocked / SIG_IGN) or killed the process with no checkpoint."""
    proc = _start(
        ["--port", "0", "--storage-path", str(tmp_path / "data")],
        preexec_fn=inherit,
    )
    try:
        _bound_address(proc)
        proc.send_signal(signal.SIGTERM)
        assert proc.wait(timeout=20) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)
