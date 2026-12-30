"""Gap tests: one or more per open item in a Rust server's backlog.

A gap test asserts what the REAL product does -- mongod 8.2.11 or
PostgreSQL 15 -- for the behaviour a backlog item says is missing, so it
FAILS while the item is open and passes once it is fixed. Each is marked
``@pytest.mark.backlog("RM-012")`` with the item's ID, and the item's
``Verify:`` line names it. ``python tools/backlog.py verify`` runs them.

They are excluded from the default suite by their marker (the open work is
the reason they fail, not a defect in the suite), and a gap test without
the marker is a collection error here.

When an item is fixed its gap test stays here as a REGRESSION test, re-marked
``@pytest.mark.backlog_fixed("RM-012")``: it must pass, and the verifier
reports it REGRESSED if it ever fails. The ID stays on it so a fix can be
traced back to the item and the test that proves it.

Write the assertion so that ANY departure from the real product fails on
an ``assert``: compare ``pg_answer`` / ``mongo_answer`` results, which turn
a server error into a value. A gap test that fails any other way (a crash,
a fixture error) is reported BROKEN, not OPEN -- it is not measuring the gap.
Record the reference's answer as a literal where it is stable (measured
once, with the version in a comment), or ask a live reference fixture.
"""

from __future__ import annotations

import contextlib
import json
import os
import pathlib
import platform
import re
import signal
import socket
import subprocess
import sys
import threading
import time
from collections.abc import Callable, Iterator
from typing import Any

import pytest

from tests.server_process import SPAWN_KWARGS, executable
from tests.server_process import stop as stop_server

psycopg = pytest.importorskip("psycopg")
pymongo = pytest.importorskip("pymongo")

REPO = pathlib.Path(__file__).resolve().parents[2]
RS_BINARY = pathlib.Path(
    os.environ.get("SECANTUSDB_BIN")
    or executable(REPO / "crates/secantusdb/target/debug/secantusd-mdb")
)
_RS_BANNER = re.compile(r"secantusd-mdb listening on (\S+):(\d+)")
PG15_DSN = os.environ.get(
    "SECANTUS_PG_ORACLE_DSN_15", "host=127.0.0.1 port=5415 dbname=postgres user=postgres"
)


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    here = pathlib.Path(__file__).parent
    for item in items:
        marked = list(item.iter_markers("backlog")) or list(item.iter_markers("backlog_fixed"))
        if pathlib.Path(str(item.fspath)).parent == here and not marked:
            raise pytest.UsageError(
                f"{item.nodeid}: needs @pytest.mark.backlog(ID) or @pytest.mark.backlog_fixed(ID)"
            )
    # `tools/backlog.py verify --file F --regressions` runs one server's
    # tests: SECANTUS_BACKLOG_PREFIXES=RM keeps only items whose IDs carry
    # that prefix, so the MongoDB run needs no PostgreSQL reference.
    # SECANTUS_BACKLOG_SKIP=RM-nnn drops the gap tests of the items `verify
    # --skip` names (say, one that needs more memory than a runner has).
    prefixes = tuple(p for p in os.environ.get("SECANTUS_BACKLOG_PREFIXES", "").split(",") if p)
    skip = {s for s in os.environ.get("SECANTUS_BACKLOG_SKIP", "").split(",") if s}
    if not prefixes and not skip:
        return
    keep, drop = [], []
    for item in items:
        ids = [
            a
            for name in ("backlog", "backlog_fixed")
            for m in item.iter_markers(name)
            for a in m.args
        ]
        gap_ids = {a for m in item.iter_markers("backlog") for a in m.args}
        wanted = not ids or not prefixes or any(i.startswith(prefixes) for i in ids)
        (keep if wanted and not skip & gap_ids else drop).append(item)
    if drop:
        config.hook.pytest_deselected(items=drop)
        items[:] = keep


def _record(rec: dict) -> None:
    """Add `rec` to the report `tools/backlog.py verify` reads, if it asked."""
    if path := os.environ.get("SECANTUS_BACKLOG_REPORT"):
        _append(path, (json.dumps(rec) + "\n").encode("utf-8"))


def _append(path: str, line: bytes) -> None:
    """Add `line` to the file at `path`, whole, whatever other processes
    are adding: every xdist worker writes its records to the one report.

    POSIX makes one `write` to an `O_APPEND` file atomic. Windows does not:
    its C runtime seeks to the end and then writes, so two workers that
    seek together write over each other, and a record is lost or two are
    run into one unreadable line (four processes adding 3,000 records each
    left 9,877 of the 12,000, with 1,055 unreadable lines; on the Windows
    CI runner, one test's record of 351, which verify rightly called
    INCOMPLETE, 2026-12-25). There the append is made under a lock on the
    file's first byte."""
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT | getattr(os, "O_BINARY", 0))
    try:
        if sys.platform != "win32":
            os.write(fd, line)
            return
        import msvcrt

        while True:
            os.lseek(fd, 0, os.SEEK_SET)
            try:
                msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
                break
            except OSError:
                time.sleep(0.0005)
        try:
            os.lseek(fd, 0, os.SEEK_END)
            os.write(fd, line)
        finally:
            os.lseek(fd, 0, os.SEEK_SET)
            msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
    finally:
        os.close(fd)


def pytest_collection_finish(session: pytest.Session) -> None:
    """What the run is to report on. Every xdist worker collects the same
    tests, so one of them says so; the controller collects none."""
    if os.environ.get("PYTEST_XDIST_WORKER", "gw0") == "gw0":
        _record({"collected": [item.nodeid for item in session.items]})


@pytest.hookimpl(optionalhook=True)
def pytest_testnodedown(node: Any, error: Any) -> None:
    """An xdist worker died (`error` is unset when it only finished)."""
    if error:
        _record({"lost_worker": f"{node.gateway.id}: {error}"})


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_makereport(item: pytest.Item, call: pytest.CallInfo) -> Iterator[None]:
    outcome = yield
    report = outcome.get_result()
    marked = list(item.iter_markers("backlog")) or list(item.iter_markers("backlog_fixed"))
    if not marked:
        return
    # One record per test: the call phase, or a setup phase that failed.
    if report.when == "call" or (report.when == "setup" and not report.passed):
        exc = call.excinfo
        rec = {
            "nodeid": item.nodeid,
            "outcome": report.outcome if report.when == "call" else "error",
            "assertion": bool(exc and exc.errisinstance(AssertionError)) and report.when == "call",
            "message": str(exc.value).splitlines()[0][:300] if exc and str(exc.value) else "",
            "ids": [a for m in item.iter_markers("backlog") for a in m.args],
            "fixed_ids": [a for m in item.iter_markers("backlog_fixed") for a in m.args],
        }
        _record(rec)


# -------------------------------------------------------------- platform --

#: This machine's platform, as mongod's builds differ: `arm64` (Apple silicon,
#: Linux aarch64) or `x86_64`.
PLATFORM = {"aarch64": "arm64"}.get(platform.machine(), platform.machine())
#: Its operating system, where mongod's answer differs by OS rather than CPU
#: (FTDC's `systemMetrics` is Linux-only): `linux` or `darwin`.
OS = "linux" if sys.platform.startswith("linux") else sys.platform


def only_on(*platforms: str, why: str) -> None:
    """Skip the calling test unless this machine is one of `platforms`: an
    architecture (`arm64`, `x86_64`) or an operating system (`linux`, `darwin`).

    For a gap (or a case of a regression test) where mongod's own answer
    differs by platform and this server gives it on the others: each
    platform's mongod is the reference (Joe, 2026-11-07). `tools/backlog.py
    verify` reports the skip as ELSEWHERE, never as passing or REGRESSED.
    Call it in the test body, not a fixture, so verify reads the reason."""
    if PLATFORM not in platforms and OS not in platforms:
        pytest.skip(f"platform: {why} (here: {OS} {PLATFORM}; checked on {', '.join(platforms)})")


# --------------------------------------------------------------- answers --


def pg_answer(conn: Any, sql: str) -> tuple:
    """`("ok", rows)` or `("err", sqlstate, first line of the message)`."""
    try:
        cur = conn.execute(sql)
        return ("ok", cur.fetchall() if cur.description else cur.statusmessage)
    except psycopg.Error as e:
        if not conn.autocommit:
            conn.rollback()
        return ("err", e.sqlstate, str(e).splitlines()[0] if str(e) else "")


def mongo_answer(fn: Callable[[], Any]) -> tuple:
    """`("ok", result)` or `("err", code, errmsg)` for a pymongo call."""
    try:
        return ("ok", fn())
    except pymongo.errors.OperationFailure as e:
        return ("err", e.code, (e.details or {}).get("errmsg", str(e)))


# -------------------------------------------------------------- servers --


#: A `delinquentAcquisitionIntervalMillis` no ticket is held past (a day).
NO_DELINQUENCY_MILLIS = 86_400_000


def stop_process(pid: int) -> None:
    """SIGSTOP `pid`, and on Linux wait until each of its threads is stopped:
    `kill` returns before they are, and a listener still running accepts a
    client before it leaves. Linux mongod 8.2.11 discarded 592 of 600 such
    clients without the wait and 600 of 600 with it (2026-11-30). A
    rate limiter's bucket refills from that early accept: accepted before the
    stop and followed by a stall of a second, RM-008's comparison admitted
    two connections at once, on mongod and on this server (2026-12-01)."""
    os.kill(pid, signal.SIGSTOP)
    if not sys.platform.startswith("linux"):
        return

    def running() -> list:
        out = []
        for stat in pathlib.Path(f"/proc/{pid}/task").glob("*/stat"):
            # The state follows the parenthesised thread name.
            state = stat.read_text().rpartition(") ")[2][0]
            if state != "T":
                out.append((stat.parent.name, state))
        return out

    deadline = time.monotonic() + 10
    while left := running():
        assert time.monotonic() < deadline, f"threads not stopped: {left}"
        time.sleep(0.001)


@contextlib.contextmanager
def borrowed_socket(conn: Any) -> Iterator[socket.socket]:
    """A psycopg connection's own socket, to write a message psycopg has no
    call for. Borrowed, never closed, so the connection keeps it: `os.dup`
    of `conn.fileno()` does that on POSIX only, since a Windows socket is a
    SOCKET handle, not a C runtime file descriptor (2026-12-18)."""
    sock = socket.socket(fileno=conn.fileno())
    try:
        yield sock
    finally:
        sock.detach()


def drain_output(proc: subprocess.Popen) -> None:
    """Keep reading a server's output once its banner is read. Nobody reads
    the pipe otherwise, and once its 64 KiB buffer fills, every thread that
    logs blocks on the write: commands hang, and so does shutdown."""
    out = proc.stdout
    assert out is not None
    threading.Thread(target=lambda: [None for _ in out], daemon=True).start()


@pytest.fixture(scope="module")
def rust_mongo(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Any]:
    """A pymongo client to a `secantusd-mdb` of this module's own, whose
    execution control, as `mongod_rs`'s, counts no ticket as held too long:
    a line's `delinquencyInfo` is load's, not the operation's."""
    with rust_mongo_server(tmp_path_factory.mktemp("rust-mongo")) as client:
        yield client


@pytest.fixture(scope="module")
def rust_mongo_test_commands(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Any]:
    """`rust_mongo` with test commands on, as `mongod_rs_test_commands`."""
    with rust_mongo_server(
        tmp_path_factory.mktemp("rust-mongo-tc"), "--enable-test-commands"
    ) as client:
        yield client


@contextlib.contextmanager
def rust_mongo_server(store: Any, *extra_args: str, direct: bool = False) -> Iterator[Any]:
    """A `secantusd-mdb` on `store`, as `rust_mongo` starts one, for a test
    that needs a server no other test shares; `extra_args` follow the
    defaults on its command line (`--standalone`, for a comparison with a
    standalone mongod). `direct` connects without following the set's
    member list, for a test of what that list names."""
    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    proc = subprocess.Popen(
        [
            str(RS_BINARY),
            "--port",
            "0",
            "--storage-path",
            str(store),
            *(
                ()
                # Refused given twice, as by mongod.
                if any(a.startswith("delinquentAcquisitionIntervalMillis=") for a in extra_args)
                else (
                    "--setParameter",
                    f"delinquentAcquisitionIntervalMillis={NO_DELINQUENCY_MILLIS}",
                )
            ),
            *extra_args,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **SPAWN_KWARGS,
    )
    # The `finally` below never runs when this process is SIGKILLed or
    # abandoned; the server was then reparented to launchd and panicked when
    # a later pytest run removed the store it still served (RM-897: 14 of
    # this Mac's 20 crash reports, 2026-11-24 to 29). The reference mongods'
    # watchdog (RM-804) stops it, and removes the store, if we go first.
    from tests.mongod_reference import _start_watchdog

    _start_watchdog(proc, str(store))
    try:
        assert proc.stdout is not None
        # A store that recovers says what it replayed before it listens.
        line, m, said = "", None, []
        for _ in range(20):
            line = proc.stdout.readline()
            said.append(line)
            m = _RS_BANNER.search(line)
            if m or not line:
                break
        # Everything it said before the banner, so a refusal to open a store
        # is read from the failure and not guessed at (RM-812).
        assert m, f"secantusd-mdb did not start: {''.join(said)!r}"
        drain_output(proc)
        client = pymongo.MongoClient(
            host=m.group(1),
            port=int(m.group(2)),
            serverSelectionTimeoutMS=10_000,
            directConnection=direct,
        )
        yield client
        client.close()
    finally:
        # A clean stop on every platform: `terminate()` is TerminateProcess on
        # Windows, which made every "clean" hand-off there a crash
        # (tests/server_process.py). One that will not stop is killed and
        # reported.
        #
        # The budget is the close checkpoint's, which is one F_FULLFSYNC per
        # table the module dirtied (`sample` of the stopping
        # server: 95% of the time in `fcntl` under `__checkpoint_db_wrapper`
        # -> `__bm_sync`). A module that creates 400+ collections is ~860
        # tables: 4.7 s idle, 9-10 s beside three fsync-heavy writers and
        # five other servers stopping at once, and a full verify's six
        # workers run past 20 s. mongod 8.2.11 stopped the same stores in
        # 4.2 s and 9.1-11.7 s, per file the same as this server. A server
        # that is stuck still fails here, just later.
        stop_server(proc, timeout=120)


#: mongod removes a dropped table later, from a background thread. Each
#: removal changes the collection catalog, and a lock-free reader that sees
#: the catalog change between its two looks takes its snapshot again, which
#: `~SnapshotAttempt` counts in `numYields` with no lock taken again. So a
#: reference counted one or two yields too many now and then, in CI only
#: (RM-10082; mongod 8.2.11, 2026-12-29: 183 of 974 reads while 900 drops
#: were removed, 0 of 974 with the removal paused).
#:
#: When a table goes depends on its drop. A replicated collection's has a
#: timestamp, and waits `minSnapshotHistoryWindowInSeconds` (300). One with
#: none -- `system.profile`'s, which every `logged` operation makes and
#: drops, and every drop on a standalone -- waits only for the next
#: checkpoint, one each `syncdelay` seconds (60): of 416 profile tables
#: dropped in 150 s, 345 were removed, and none with `syncdelay` 0, which
#: takes no periodic checkpoint. Both are needed, and no test's mongod lives
#: a day, so none removes a collection's or an index's table under a test. An
#: index build's scratch tables (`internal-...`) still go within a second or
#: so, and move nothing: they are not in the catalog (0 of 215 reads that
#: overlapped one, where 207 of 505 moved under a collection's).
KEEP_DROPPED_TABLES = ("minSnapshotHistoryWindowInSeconds=86400", "syncdelay=0")


def _keep_dropped_tables(given: tuple[str, ...] = ()) -> list[str]:
    """`KEEP_DROPPED_TABLES` as arguments, less those `given` sets itself:
    mongod refuses a parameter given twice."""
    named = {p.split("=")[0] for p in given}
    return [
        arg
        for p in KEEP_DROPPED_TABLES
        if p.split("=")[0] not in named
        for arg in ("--setParameter", p)
    ]


@pytest.fixture(scope="module")
def mongod() -> Iterator[Any]:
    """A pymongo client to a throwaway mongod (the reference). Errors -- never
    skips -- when there is none: a gap test without its reference is BROKEN."""
    from tests.mongod_reference import MONGOD, _start_mongod, _stop_mongod

    assert MONGOD, "no mongod on PATH: the reference server is required"
    proc, uri, dbpath = _start_mongod(extra_args=_keep_dropped_tables())
    client = pymongo.MongoClient(uri, serverSelectionTimeoutMS=10_000)
    try:
        yield client
    finally:
        client.close()
        _stop_mongod(proc, dbpath)


@pytest.fixture(scope="module")
def mongod_rs() -> Iterator[Any]:
    """A throwaway single-node replica set: the reference for change streams
    and retryable writes, which a standalone mongod refuses.

    Its execution control reports an operation that held a ticket past
    `delinquentAcquisitionIntervalMillis` (30 ms, startup only) as
    `delinquencyInfo` on its `Slow query` line, which load decides: a
    three-document `find` printed it in the RM gate (2026-11-07), and any
    `find` holding its ticket longer does on an idle machine. Both servers
    run with the interval out of reach (`rust_mongo` too, since RM-355's
    line prints it), so the lines compared are the operation's own."""
    yield from _replica_set()


@pytest.fixture(scope="module")
def mongod_rs_no_yield() -> Iterator[Any]:
    """`mongod_rs` with time-based plan yielding off: on Linux x86-64 (the
    exemplar build) a short operation makes no such yield, while macOS
    arm64 makes one, a global IS more (`test_rm_185_locks`'s `mongod`)."""
    yield from _replica_set("internalQueryExecYieldPeriodMS=86400000")


@pytest.fixture(autouse=True)
def rust_mongo_no_yield_beside_mongods(request: pytest.FixtureRequest) -> Iterator[None]:
    """`rust_mongo` with time-based yields off too, in a test that compares
    it with `mongod_rs_no_yield`. This server's plan executors keep mongod's
    `internalQueryExecYieldPeriodMS` (10 ms) since RM-360, and a yield
    re-takes the global IS: on a loaded runner a collectionless `$lookup`
    aggregate ran past it and wrote `Global: {r: 4}, numYields: 1` against
    mongod's yield-free 3 (RM-1085, run 47556308827; a period of 0
    reproduces it every run). A comparison of what an operation takes is
    made with neither server yielding on the clock."""
    names = request.fixturenames
    if "mongod_rs_no_yield" not in names or "rust_mongo" not in names:
        yield
        return
    from tests.backlog.opdebug import no_timed_yields_on

    with no_timed_yields_on(request.getfixturevalue("rust_mongo")):
        yield


@pytest.fixture(scope="module")
def mongod_rs_test_commands() -> Iterator[Any]:
    """`mongod_rs` with test commands on, shared by the tests of one module
    that pause a failpoint around each operation they run and turn it off
    again before the next (`mongod_rs_failpoints` starts a mongod for each
    test)."""
    yield from _replica_set("enableTestCommands=1")


@pytest.fixture
def mongod_rs_failpoints() -> Iterator[Any]:
    """`mongod_rs` with test commands on, for `configureFailPoint`; not
    shared, as a failpoint left on would reach another test."""
    yield from _replica_set("enableTestCommands=1")


def _replica_set(*parameters: str, extra_args: tuple[str, ...] = ()) -> Iterator[Any]:
    """A throwaway single-node replica set, with `parameters` set and
    `extra_args` on its command line (`--wiredTigerCacheSizeGB`)."""
    from tests.mongod_reference import MONGOD, _host_port, _start_mongod, _stop_mongod

    assert MONGOD, "no mongod on PATH: the reference server is required"
    proc, uri, dbpath = _start_mongod(
        extra_args=(
            "--replSet",
            "backlog",
            *(
                ()
                # mongod refuses a parameter given twice.
                if any(p.startswith("delinquentAcquisitionIntervalMillis=") for p in parameters)
                else (
                    "--setParameter",
                    f"delinquentAcquisitionIntervalMillis={NO_DELINQUENCY_MILLIS}",
                )
            ),
            *_keep_dropped_tables(parameters),
            *(arg for p in parameters for arg in ("--setParameter", p)),
            *extra_args,
        )
    )
    try:
        boot = pymongo.MongoClient(uri, directConnection=True, serverSelectionTimeoutMS=10_000)
        host, port = _host_port(uri)
        boot.admin.command(
            {
                "replSetInitiate": {
                    "_id": "backlog",
                    "members": [{"_id": 0, "host": f"{host}:{port}"}],
                }
            }
        )
        deadline = time.monotonic() + 60
        while not boot.admin.command("hello").get("isWritablePrimary"):
            assert time.monotonic() < deadline, "the single-node set never became primary"
            time.sleep(0.2)
        boot.close()
        client = pymongo.MongoClient(uri, directConnection=True, serverSelectionTimeoutMS=10_000)
        yield client
        client.close()
    finally:
        _stop_mongod(proc, dbpath)


@pytest.fixture(scope="module")
def rust_pg(
    request: pytest.FixtureRequest, tmp_path_factory: pytest.TempPathFactory
) -> Iterator[Any]:
    """A running `secantusd-pg` of this module's own (`.connect()`).

    A module that sets `CANCEL_TRACE = True` gets the server's cancel trace
    (`SECANTUS_PG_CANCEL_TRACE`) at `server.cancel_trace`, for
    `cancel_trace_window` to print when a cancel misses its budget."""
    from tests.test_rust_pgserver_slice import _Server

    env = None
    trace = None
    if getattr(request.module, "CANCEL_TRACE", False):
        trace = tmp_path_factory.mktemp("cancel-trace") / "trace.log"
        env = {"SECANTUS_PG_CANCEL_TRACE": str(trace)}
    with _Server(tmp_path_factory.mktemp("rust-pg"), env=env) as server:
        server.cancel_trace = trace
        yield server


def cancel_trace_window(server: Any, start: float, end: float) -> str:
    """The server's cancel trace between two `time.time()` readings, each
    line timed from `start`: what ran between a cancel's request and its
    answer (RP-571, RP-748). Empty when the module did not ask for it."""
    path = getattr(server, "cancel_trace", None)
    if path is None or not path.exists():
        return ""
    lines = []
    for line in path.read_text(errors="replace").splitlines():
        stamp, _, rest = line.partition(" ")
        try:
            at = int(stamp) / 1e6
        except ValueError:
            continue
        if start - 0.05 <= at <= end + 0.05:
            lines.append(f"  {at - start:+8.3f} {rest}")
    # The walk checks repeat by the thousand; keep the window readable.
    if len(lines) > 400:
        lines = lines[:150] + [f"  ... {len(lines) - 300} lines ..."] + lines[-150:]
    return "\ncancel trace (seconds from the statement's start):\n" + "\n".join(lines)


@pytest.fixture
def pg(rust_pg: Any) -> Iterator[Any]:
    """An autocommit connection to this module's `secantusd-pg`."""
    with rust_pg.connect() as conn:
        yield conn


@pytest.fixture
def pg15() -> Iterator[Any]:
    """An autocommit connection to the PostgreSQL 15 reference."""
    try:
        conn = psycopg.connect(PG15_DSN, autocommit=True, connect_timeout=5)
    except psycopg.Error as e:
        # An error, not a skip: a gap test without its reference is BROKEN.
        raise RuntimeError(f"PostgreSQL 15 reference unreachable at {PG15_DSN}: {e}") from e
    with conn:
        yield conn
