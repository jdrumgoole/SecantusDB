"""The sweep of abandoned pytest temp trees.

Two callers: ``invoke clean`` (explicit, reports the bytes it freed) and
``tests/conftest.py``'s ``pytest_sessionstart`` (automatic, skips the sizing
walk). The automatic one is what stops the backlog returning -- ``invoke
clean`` could always fix this, but only when somebody remembered to run it.


This suite pins ``tmp_path_retention_policy = "all"`` (deleting a passed
test's ``tmp_path`` mid-session races WiredTiger into ``WT_PANIC`` — see
``tests/conftest.py``), so each run leaves its per-test WiredTiger databases
behind and relies on pytest's own numbered-dir cleanup to reclaim them. That
janitor stalls for a full 3-day ``LOCK_TIMEOUT`` whenever a run dies without
running its atexit hooks, which is how one box reached 241 dirs / 391 GiB.
The sweeper uses the PID pytest writes into each ``.lock`` to decide liveness
now instead of in three days.
"""

from __future__ import annotations

import os
import time
from pathlib import Path

import pytest
import python_tasks


def _make_run(root: Path, number: int, *, lock_pid: int | None) -> Path:
    d = root / f"pytest-{number}"
    (d / "test_something0").mkdir(parents=True)
    (d / "test_something0" / "WiredTiger.wt").write_bytes(b"x" * 1024)
    if lock_pid is not None:
        (d / ".lock").write_text(str(lock_pid))
    return d


def test_sweeps_abandoned_runs_but_keeps_the_newest(tmp_path: Path) -> None:
    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    runs = [_make_run(root, n, lock_pid=None) for n in range(1, 7)]
    # Make mtimes strictly ordered so "newest" is unambiguous.
    for i, d in enumerate(runs):
        os.utime(d, (1_000_000 + i, 1_000_000 + i))

    reaped, freed = python_tasks._sweep_stale_pytest_tmp(str(tmp_path))

    keep = python_tasks._PYTEST_TMP_KEEP
    expected = sorted(f"pytest-{n}" for n in range(6, 6 - keep, -1))
    assert reaped == 6 - keep, reaped
    assert freed > 0
    survivors = sorted(p.name for p in root.iterdir())
    assert survivors == expected, survivors


def test_a_live_owner_is_never_swept(tmp_path: Path) -> None:
    """A dir whose lock PID is still running belongs to a live session."""
    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    for n in range(1, 6):
        _make_run(root, n, lock_pid=None)
    live = _make_run(root, 0, lock_pid=os.getpid())  # this very process
    os.utime(live, (1, 1))  # oldest, so retention alone would not save it

    python_tasks._sweep_stale_pytest_tmp(str(tmp_path))

    assert live.exists(), "swept a directory whose owning process is alive"


def test_a_stale_lock_does_not_protect_a_dead_run(tmp_path: Path) -> None:
    """The whole point: a dead PID's lock must not buy a 3-day reprieve."""
    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    for n in range(1, 5):
        _make_run(root, n, lock_pid=None)
    dead_pid = 999_999_999  # not a running process
    stale = _make_run(root, 0, lock_pid=dead_pid)
    os.utime(stale, (1, 1))

    python_tasks._sweep_stale_pytest_tmp(str(tmp_path))

    assert not stale.exists(), "a stale lock still blocked the sweep"


@pytest.mark.skipif(os.name == "nt", reason="Windows cannot delete an open store")
def test_a_dead_run_whose_server_still_runs_is_not_swept(tmp_path: Path) -> None:
    """A run that died without stopping its server leaves the server
    running on the store; deleting the tree killed it on a WiredTiger panic
    (RP-1344). A process naming the tree keeps it, and one with a live
    parent is left running."""
    import subprocess
    import sys

    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    for n in range(1, 4):
        _make_run(root, n, lock_pid=None)
    dead = _make_run(root, 0, lock_pid=999_999_999)
    os.utime(dead, (1, 1))
    store = dead / "test_something0"
    server = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)", str(store)])
    try:
        python_tasks._sweep_stale_pytest_tmp(str(tmp_path))
        assert dead.exists(), "swept a tree a running process still names"
        assert server.poll() is None, "stopped a server whose parent is alive"
    finally:
        server.kill()
        server.wait()
    python_tasks._sweep_stale_pytest_tmp(str(tmp_path))
    assert not dead.exists(), "the tree outlived its last process"


@pytest.mark.skipif(os.name == "nt", reason="no SIGTERM on Windows")
def test_an_orphaned_server_is_stopped_and_its_tree_kept(tmp_path: Path) -> None:
    """A process naming the tree whose parent is pid 1 is an orphan of a
    dead run: it gets SIGTERM (a clean store shutdown) and the tree waits
    for a later sweep. The table is built here, since whether an orphan
    reparents to pid 1 or a subreaper depends on the machine."""
    import signal
    import subprocess
    import sys

    path = str(tmp_path / "pytest-7")
    child = subprocess.Popen(
        [
            sys.executable,
            "-c",
            "import signal, sys, time\n"
            "signal.signal(signal.SIGTERM, lambda *a: sys.exit(42))\n"
            "print('ready', flush=True)\n"
            "time.sleep(60)",
        ],
        stdout=subprocess.PIPE,
        text=True,
    )
    try:
        assert child.stdout is not None and child.stdout.readline().strip() == "ready"
        table = [(child.pid, 1, f"secantusd-pg {path}/popen-gw0/rust-pg0 127.0.0.1:0")]
        assert python_tasks._held_by_a_process(path, table)
        assert child.wait(timeout=10) == 42, "the orphan was not sent SIGTERM"
        # A different tree's name is not this one's, nor is a longer number.
        assert not python_tasks._held_by_a_process(path, [(1234, 1, f"x {path}0/store")])
        # An unreadable table answers held, the safe direction.
        assert python_tasks._held_by_a_process(path, None)
    finally:
        if child.poll() is None:
            child.send_signal(signal.SIGKILL)
            child.wait()


def test_unreadable_lock_is_treated_as_alive(tmp_path: Path) -> None:
    """Ambiguous evidence must fail toward keeping the data."""
    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    for n in range(1, 5):
        _make_run(root, n, lock_pid=None)
    weird = _make_run(root, 0, lock_pid=None)
    (weird / ".lock").write_text("not-a-pid")
    os.utime(weird, (1, 1))

    python_tasks._sweep_stale_pytest_tmp(str(tmp_path))

    assert weird.exists()


def _symlink_or_skip(link, target) -> None:
    """Create ``link`` -> ``target``, or skip where the OS will not let this
    user create one: Windows without Developer Mode or admin rights refuses
    with ERROR_PRIVILEGE_NOT_HELD (1314). CI's Windows runners are admin, so
    the test still runs there."""
    try:
        link.symlink_to(target)
    except OSError as exc:
        if getattr(exc, "winerror", None) == 1314:
            pytest.skip("creating a symlink needs a privilege this Windows user lacks")
        raise


def test_symlinks_and_foreign_names_are_left_alone(tmp_path: Path) -> None:
    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    for n in range(1, 6):
        _make_run(root, n, lock_pid=None)
    _symlink_or_skip(root / "pytest-current", root / "pytest-5")
    keep_me = root / "not-a-pytest-dir"
    keep_me.mkdir()

    python_tasks._sweep_stale_pytest_tmp(str(tmp_path))

    assert (root / "pytest-current").is_symlink()
    assert keep_me.exists()


def test_missing_root_is_a_noop(tmp_path: Path) -> None:
    assert python_tasks._sweep_stale_pytest_tmp(str(tmp_path / "nope")) == (0, 0)


def test_measure_false_skips_sizing_but_still_reaps(tmp_path: Path) -> None:
    """The session-start caller wants the deletion, not the byte count.

    Sizing walks every file to produce ``invoke clean``'s summary line, which
    doubles the I/O on a big backlog -- and the backlog is exactly when the
    automatic sweep fires.
    """
    root = tmp_path / f"pytest-of-{__import__('getpass').getuser()}"
    root.mkdir()
    runs = [_make_run(root, n, lock_pid=None) for n in range(1, 7)]
    for i, d in enumerate(runs):
        os.utime(d, (1_000_000 + i, 1_000_000 + i))

    reaped, freed = python_tasks._sweep_stale_pytest_tmp(str(tmp_path), measure=False)

    keep = python_tasks._PYTEST_TMP_KEEP
    expected = sorted(f"pytest-{n}" for n in range(6, 6 - keep, -1))
    assert reaped == 6 - keep, reaped
    assert freed == 0, "measure=False must not walk the trees"
    survivors = sorted(p.name for p in root.iterdir())
    assert survivors == expected, survivors


def test_session_start_reaper_is_controller_only(monkeypatch) -> None:
    """xdist workers must not each redo the sweep and race one another.

    Twelve workers all reaping the same tree would have them deleting each
    other's candidates mid-``rmtree``.
    """
    import conftest

    calls: list[str] = []
    monkeypatch.setattr(
        python_tasks, "_sweep_stale_pytest_tmp", lambda *a, **k: calls.append("swept") or (0, 0)
    )
    monkeypatch.delenv("SECANTUS_NO_TMP_REAP", raising=False)

    class _Worker:
        workerinput = {"workerid": "gw3"}

    class _Controller:
        pass

    conftest._reap_abandoned_pytest_tmp(_Worker())
    assert calls == [], "an xdist worker ran the sweep"

    conftest._reap_abandoned_pytest_tmp(_Controller())
    assert calls == ["swept"], "the controller did not run the sweep"


def test_session_start_reaper_never_raises(monkeypatch, tmp_path: Path) -> None:
    """Housekeeping must never fail a test run, whatever goes wrong."""
    import conftest

    class _Cfg:
        pass  # no workerinput -> the controller path

    def _boom(*a, **k):
        raise RuntimeError("disk on fire")

    monkeypatch.setattr(python_tasks, "_sweep_stale_pytest_tmp", _boom)
    conftest._reap_abandoned_pytest_tmp(_Cfg())  # must not raise


def test_session_start_reaper_respects_the_opt_out(monkeypatch) -> None:
    import conftest

    class _Cfg:
        pass

    calls: list[int] = []
    monkeypatch.setenv("SECANTUS_NO_TMP_REAP", "1")
    monkeypatch.setattr(
        python_tasks, "_sweep_stale_pytest_tmp", lambda *a, **k: calls.append(1) or (0, 0)
    )
    conftest._reap_abandoned_pytest_tmp(_Cfg())
    assert calls == [], "opt-out did not prevent the sweep"


# --------------------------------------------------------------- probe stores


def _make_probe_store(base: Path, pid: int, tag: str = "abcd1234") -> Path:
    d = base / f"secantus-probe-{pid}-{tag}"
    d.mkdir(parents=True)
    (d / "WiredTiger.wt").write_bytes(b"x" * 1024)
    return d


def test_probe_store_of_a_live_pid_is_never_reaped(tmp_path: Path) -> None:
    """A probe running right now must keep its database."""
    live = _make_probe_store(tmp_path, os.getpid())

    reaped, _ = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 0
    assert live.exists(), "swept the store of a running probe"


def test_probe_sweep_leaves_foreign_names_alone(tmp_path: Path) -> None:
    """The system tempdir is shared; only our own prefix is ours to delete."""
    (tmp_path / "tmpsomething").mkdir()
    (tmp_path / "secantus-pymongo-gauge-xyz").mkdir()
    # A malformed name -- no PID where one belongs -- is ambiguous evidence,
    # so it fails toward keeping the data like every other check here.
    (tmp_path / "secantus-probe-notapid-xx").mkdir()

    reaped, _ = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 0
    assert (tmp_path / "tmpsomething").exists()
    assert (tmp_path / "secantus-pymongo-gauge-xyz").exists()
    assert (tmp_path / "secantus-probe-notapid-xx").exists()


def test_session_finish_reaps_too(monkeypatch, tmp_path: Path) -> None:
    """Cleanup on the way OUT, not only on the way in.

    Reaping only at session start leaves the last run's WiredTiger homes on
    disk for as long as nobody runs pytest again -- which is how this box
    reached 50 MB free with the start-of-session sweep working perfectly.

    The reap is folded into the EXISTING ``pytest_sessionfinish`` (the
    lost-worker exit-status hook) rather than added as a second definition of
    the same name: a module can only have one, and the later one silently wins.
    """
    import tests.conftest as ct

    # A run that opted out of the reap (a worktree run does) must not turn
    # this test red: it is about the hook, not about this run's environment.
    monkeypatch.delenv("SECANTUS_NO_TMP_REAP", raising=False)
    calls: list[str] = []
    monkeypatch.setattr(
        python_tasks,
        "_sweep_stale_pytest_tmp",
        lambda *a, **k: (calls.append("pytest"), (0, 0))[1],
    )
    monkeypatch.setattr(
        python_tasks,
        "_sweep_stale_probe_tmp",
        lambda *a, **k: (calls.append("probe"), (0, 0))[1],
    )
    monkeypatch.setattr(
        python_tasks,
        "_sweep_stale_rust_test_tmp",
        lambda *a, **k: (calls.append("rust"), (0, 0))[1],
    )
    monkeypatch.setattr(ct, "_lost_test_report", lambda *a, **k: None)

    class _Config:
        pass

    class _Session:
        config = _Config()
        testscollected = 0

    ct.pytest_sessionfinish(_Session(), 0)

    assert calls == ["pytest", "probe", "rust"], calls


def test_only_one_session_finish_hook_is_defined() -> None:
    """A second ``def pytest_sessionfinish`` would silently disable the first.

    This was written as a separate hook first, and Python quietly kept only the
    later definition -- the reap never ran, and nothing failed to say so.
    """
    source = (Path(__file__).parent / "conftest.py").read_text(encoding="utf-8")

    assert source.count("def pytest_sessionfinish(") == 1
    assert source.count("def pytest_sessionstart(") == 1


def test_probe_prefix_matches_the_probe_helper() -> None:
    """The sweeper's prefix and the probe helper's must not drift apart.

    ``python_tasks`` deliberately duplicates the constant instead of importing
    ``tools/probes/_servers`` -- that module imports ``pymongo`` at module
    scope, and this sweep has to work where no probe dependency is installed.
    A duplicated constant needs a test or it silently stops matching, and the
    failure mode is a sweep that reaps nothing while looking healthy.
    """
    import sys

    sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools" / "probes"))
    try:
        import _servers
    except ImportError:  # pragma: no cover - pymongo absent (slim CI env)
        pytest.skip("tools/probes/_servers needs pymongo")

    assert _servers.PROBE_TMP_PREFIX == python_tasks._PROBE_TMP_PREFIX


# ------------------------------------------------- the store, not just the name


def _probe_store(base: Path, pid: int, *, age_seconds: float = 0.0) -> Path:
    """A probe store named for ``pid``, last modified ``age_seconds`` ago."""
    d = base / f"{python_tasks._PROBE_TMP_PREFIX}{pid}-tag"
    d.mkdir(parents=True)
    (d / "WiredTiger.lock").write_bytes(b"")
    (d / "WiredTiger.wt").write_bytes(b"x" * 1024)
    if age_seconds:
        when = time.time() - age_seconds
        os.utime(d, (when, when))
    return d


def test_a_recently_written_store_is_never_swept(tmp_path: Path) -> None:
    """The regression that matters: a LIVE database must keep its files.

    On 2026-09-22 this sweep deleted a running mongod's dbpath. The directory
    had been named by hand with a shell's ``$$`` instead of the server's pid,
    so the name pointed at a process that had exited seconds later; the sweep
    believed it and removed the store underneath a live database, which died
    on a fatal WiredTiger assertion.

    A name is written by whoever made the directory and can be wrong, so a
    dead pid is no longer sufficient grounds. A store being served is written
    to constantly, and that is the evidence used instead.
    """
    live = _probe_store(tmp_path, 999_999_999)  # dead pid, fresh mtime

    reaped, _ = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 0, "swept a store that was just written to"
    assert (live / "WiredTiger.wt").exists(), "deleted a live store's files"


def test_an_old_abandoned_store_is_still_reaped(tmp_path: Path) -> None:
    """The guard must not turn the sweep into a no-op.

    Reclaiming abandoned stores is the entire point -- one session left 385 of
    them, ~50 GiB -- so the grace period has to expire.
    """
    old = _probe_store(
        tmp_path, 999_999_999, age_seconds=python_tasks._PROBE_TMP_GRACE_SECONDS + 60
    )

    reaped, freed = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 1
    assert freed > 0
    assert not old.exists()


def test_a_live_pid_still_wins_regardless_of_age(tmp_path: Path) -> None:
    """An old mtime does not license deleting a running process's store."""
    mine = _probe_store(
        tmp_path, os.getpid(), age_seconds=python_tasks._PROBE_TMP_GRACE_SECONDS + 60
    )

    reaped, _ = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 0
    assert mine.exists()


def test_wt_home_in_use_on_a_missing_path_fails_safe(tmp_path: Path) -> None:
    """Ambiguous evidence answers IN USE -- refusing to delete is the safe way."""
    assert python_tasks._wt_home_in_use(str(tmp_path / "gone")) is True


# ------------------------------------------------ reference mongod dbpaths


def _mongod_home(base: Path, name: str, *, lock: str | None, age_seconds: float) -> Path:
    """A reference mongod's dbpath, its ``mongod.lock`` holding ``lock``."""
    d = base / name
    d.mkdir()
    (d / "mongod.log").write_bytes(b"x" * 1024)
    if lock is not None:
        (d / "mongod.lock").write_text(lock)
    when = time.time() - age_seconds
    os.utime(d, (when, when))
    return d


_OLD = python_tasks._PROBE_TMP_GRACE_SECONDS + 60


def test_a_legacy_mongod_dbpath_whose_mongod_is_gone_is_reaped(tmp_path: Path) -> None:
    """The `differential-mongod-` name carries no owner pid; an empty
    `mongod.lock` (a clean shutdown) or a dead pid in it is a mongod that is
    gone. One such dbpath held a 427 GB `mongod.log` (2026-11-06)."""
    empty = _mongod_home(tmp_path, "differential-mongod-aaaa", lock="", age_seconds=_OLD)
    dead = _mongod_home(tmp_path, "differential-mongod-bbbb", lock="999999999\n", age_seconds=_OLD)

    reaped, freed = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 2
    assert freed > 0
    assert not empty.exists() and not dead.exists()


def test_a_running_mongod_keeps_its_dbpath_whatever_its_age(tmp_path: Path) -> None:
    """A mongod that outlived its test and only appends to its log leaves the
    directory's mtime old; its pid in `mongod.lock` still protects it."""
    legacy = _mongod_home(
        tmp_path, "differential-mongod-cccc", lock=f"{os.getpid()}\n", age_seconds=_OLD
    )
    named = _mongod_home(
        tmp_path,
        f"{python_tasks._PROBE_TMP_PREFIX}999999999-mongod-dddd",
        lock=f"{os.getpid()}\n",
        age_seconds=_OLD,
    )

    reaped, _ = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 0
    assert legacy.exists() and named.exists()


def test_a_fresh_legacy_mongod_dbpath_is_kept(tmp_path: Path) -> None:
    """No pid at all is not grounds by itself: the age check still applies."""
    fresh = _mongod_home(tmp_path, "differential-mongod-eeee", lock=None, age_seconds=0)

    reaped, _ = python_tasks._sweep_stale_probe_tmp(str(tmp_path))

    assert reaped == 0
    assert fresh.exists()


def test_the_reference_mongod_prefix_matches_the_sweep() -> None:
    """`tests/mongod_reference.py` names its dbpath with the sweep's prefix;
    if the two drift, an abandoned dbpath is never reaped."""
    import ast

    source = (Path(__file__).parent / "mongod_reference.py").read_text()
    values = [
        node.value.value
        for node in ast.walk(ast.parse(source))
        if isinstance(node, ast.Assign)
        and any(isinstance(t, ast.Name) and t.id == "MONGOD_TMP_PREFIX" for t in node.targets)
        and isinstance(node.value, ast.Constant)
    ]
    assert values == [python_tasks._PROBE_TMP_PREFIX]


# ------------------------------------------------ Rust tests' temp stores


def _dead_pid() -> int:
    """A pid that names no process: one that has just exited."""
    import subprocess
    import sys

    proc = subprocess.Popen([sys.executable, "-c", ""])
    proc.wait()
    assert not python_tasks._pid_alive(proc.pid)
    return proc.pid


def _rust_store(base: Path, name: str, *, age_seconds: float) -> Path:
    d = base / name
    d.mkdir()
    (d / "WiredTiger.wt").write_bytes(b"x" * 1024)
    when = time.time() - age_seconds
    os.utime(d, (when, when))
    return d


def test_a_dead_rust_tests_stores_are_reaped(tmp_path: Path) -> None:
    """Each Rust test makes ``secantus-<kind>-<pid>-<n>`` under the temp dir and
    never deletes it: 1,166 of them, 2.5 GiB, on one Mac (2026-11-07)."""
    pid = _dead_pid()
    names = [
        f"secantus-snap-{pid}-0",
        f"secantus-wt-ts-{pid}-3",
        f"secantus-2pc-{pid}-1",
        f"secantus-cmdwt-mem-{pid}",
        f"secantus-mdb-{pid}-1762500000000000000-4",
    ]
    stores = [_rust_store(tmp_path, n, age_seconds=_OLD) for n in names]

    reaped, freed = python_tasks._sweep_stale_rust_test_tmp(str(tmp_path))

    assert reaped == len(names)
    assert freed > 0
    assert not any(d.exists() for d in stores)


def test_a_running_processs_rust_store_is_kept_whatever_its_age(tmp_path: Path) -> None:
    mine = _rust_store(tmp_path, f"secantus-snap-{os.getpid()}-0", age_seconds=_OLD)

    reaped, _ = python_tasks._sweep_stale_rust_test_tmp(str(tmp_path))

    assert reaped == 0
    assert mine.exists()


def test_a_fresh_rust_store_is_kept_though_its_pid_is_gone(tmp_path: Path) -> None:
    """The name is a hint, not proof (`_wt_home_in_use`): recent writes win."""
    fresh = _rust_store(tmp_path, f"secantus-snap-{_dead_pid()}-0", age_seconds=0)

    reaped, _ = python_tasks._sweep_stale_rust_test_tmp(str(tmp_path))

    assert reaped == 0
    assert fresh.exists()


def test_the_rust_sweep_leaves_other_names_alone(tmp_path: Path) -> None:
    """A clock in the pid's place, a gauge's or a probe's directory, and
    anything not ours are someone else's to reap, or nobody's."""
    pid = _dead_pid()
    names = [
        "secantus-cfg-1762500000000000000-3",  # a clock, not a pid
        "secantus-pgjdbc-gauge-1234567",  # mkdtemp suffix, all digits
        f"secantus-probe-{pid}-mongod-x",  # the probe sweep's
        f"secantus-tls-0{pid}",  # a leading zero is no pid
        f"other-snap-{pid}-0",
    ]
    kept = [_rust_store(tmp_path, n, age_seconds=_OLD) for n in names]
    (tmp_path / f"secantus-snap-{pid}-9").write_bytes(b"a file, not a store")

    reaped, _ = python_tasks._sweep_stale_rust_test_tmp(str(tmp_path))

    assert reaped == 0
    assert all(d.exists() for d in kept)


def _render(template: str) -> str:
    """A Rust ``format!`` name with its first ``{}`` (the pid) as 12345."""
    import re

    first = iter(["12345"] + ["3"] * 8)
    named = {"nanos": "1762500000000000000", "tag": "multi"}

    def one(g: re.Match[str]) -> str:
        return named.get(g.group(1), "3") if g.group(1) else next(first)

    return re.sub(r"\{([a-z_]*)\}", one, template)


def test_every_rust_temp_store_name_is_one_the_sweep_knows() -> None:
    """Render each ``secantus-...`` name ``crates/`` builds under
    ``temp_dir()`` with pid 12345 and check the sweep reads that pid back.
    A new name shape fails here rather than quietly leaking again."""
    import re

    root = Path(__file__).resolve().parents[1] / "crates"
    literal = re.compile(r'"(secantus-[a-z0-9-]*\{[^"]*)"')
    rendered: dict[str, str] = {}
    for rs in root.rglob("*.rs"):
        if "target" in rs.parts:
            continue
        lines = rs.read_text(encoding="utf-8", errors="replace").splitlines()
        for i, line in enumerate(lines):
            if "temp_dir()" not in "\n".join(lines[max(0, i - 2) : i + 1]):
                continue
            for m in literal.finditer(line):
                name = _render(m.group(1))
                rendered[name] = f"{rs.relative_to(root)}:{i + 1}"
    assert len(rendered) > 40, rendered  # the scan found the stores at all
    wrong = {
        name: where
        for name, where in rendered.items()
        if not name.startswith("secantus-cfg-")
        and ((m := python_tasks._RUST_TMP_RE.fullmatch(name)) is None or m.group(1) != "12345")
    }
    assert not wrong, wrong
