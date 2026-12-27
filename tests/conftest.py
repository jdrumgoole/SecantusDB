"""Shared pytest setup.

When the WiredTiger extension isn't built — e.g. a network-restricted dev box
where the ``vendor/wiredtiger`` submodule can't be fetched — stand in a stub
``wiredtiger`` module so the **pure-Python** parts of ``secantus`` (the operator
engines, the SQL layer) still import. ``secantus``'s package ``__init__`` pulls
in the WiredTiger-backed server, so without this any ``import secantus.*`` fails
at collection time.

This is strictly a no-op when a real WiredTiger is present (the normal case, and
always the case in CI): the stub is installed only when the module genuinely
can't be found, so a real build is never shadowed. Tests that exercise the real
``Storage`` require the real extension and are unaffected.
"""

from __future__ import annotations

import faulthandler
import importlib.machinery
import importlib.util
import os
import pathlib
import signal
import sys
import threading
import time
import types
import typing

import pytest

# Make sibling test-helper modules importable by bare name regardless of
# pytest's rootdir/import-mode.
sys.path.insert(0, os.path.dirname(__file__))

# Every server a test starts dies with the pytest process that started it,
# however that process ends (a clean finish, a teardown that never ran, a
# killed worker). POSIX gets this from `mongod_reference`'s watchdog; Windows
# from a kill-on-close Job Object, set up here so that the controller and
# each xdist worker (each imports this file) is in its own.
# Some tests copy this file ALONE into a temp dir and run pytest there
# (test_crash_stall_watchdog.py, test_worker_death_fails_run.py), where its
# sibling module is absent. Such a nested pytest is started by one already in
# a job, and job membership is inherited, so it is covered all the same.
try:
    from server_process import kill_children_with_this_process
except ModuleNotFoundError:
    pass
else:
    kill_children_with_this_process()


def _patch_xdist_loadscope_worker_restart() -> None:
    """Work around a pytest-xdist loadgroup/loadscope crash-recovery bug.

    Under ``--dist=loadgroup`` (which we use for the driver-smoke / crash-watchdog
    ``xdist_group`` markers), when a worker dies and xdist spins up a replacement,
    the loadscope scheduler can call ``_reschedule`` on the new worker *before* it
    has registered its collection. ``_assign_work_unit`` then does
    ``self.registered_collections[node]`` → ``KeyError`` → the whole session
    aborts with ``INTERNALERROR``. Observed on macOS as an intermittent worker
    death (SIGKILL — empty faulthandler, no OOM) turning a recoverable blip into a
    full run failure; CI on Linux runners never hit it.

    Guard ``_reschedule`` so a not-yet-collected node is skipped until it
    registers; ``remove_node`` has already re-queued the downed worker's tests, so
    they run on the replacement once it collects. A pure no-op unless a worker
    actually crashes. Still needed as of pytest-xdist 3.8.0 (the latest).
    """
    try:
        from xdist.scheduler.loadscope import LoadScopeScheduling
    except Exception:
        return
    orig = LoadScopeScheduling._reschedule
    if getattr(orig, "_secantus_guarded", False):
        return

    def _reschedule(self, node):  # type: ignore[no-untyped-def]
        if node not in self.registered_collections:
            return
        return orig(self, node)

    _reschedule._secantus_guarded = True  # type: ignore[attr-defined]
    LoadScopeScheduling._reschedule = _reschedule


_patch_xdist_loadscope_worker_restart()

# Fast test-mode storage (I2a): default every on-disk ``Storage`` /
# ``SecantusDBServer`` that doesn't ask otherwise to ``durable=False`` — journal
# off, no close-checkpoint. Cuts per-instance open+close ~5x and removes the
# fsync that serialises across xdist workers (the ~177 s serial floor measured
# in tasks/test-performance-plan.md). Storage still creates every table on disk,
# so schema / B-tree / within-session behaviour is exercised for real; only
# crash- / reopen-durability is dropped — which is why persistence / reopen /
# PITR / backup fixtures pass ``durable=True`` explicitly.
#
# ``SECANTUS_FORCE_DURABLE=1`` is honoured *inside* ``Storage`` and wins over
# this default, so ``SECANTUS_FORCE_DURABLE=1 <pytest>`` (and the CI durable
# lane) runs the WHOLE suite against real journal + checkpoint durability. Only
# set the fast default when force-durable is NOT requested, so an explicit
# durable run reads cleanly.
if os.environ.get("SECANTUS_FORCE_DURABLE") != "1":
    os.environ.setdefault("SECANTUS_TEST_FAST_STORAGE", "1")

if "wiredtiger" not in sys.modules and importlib.util.find_spec("wiredtiger") is None:
    _stub = types.ModuleType("wiredtiger")
    # A real ModuleSpec (rather than None) so later importlib.find_spec calls
    # against the now-present module don't raise "__spec__ is None".
    _stub.__spec__ = importlib.machinery.ModuleSpec("wiredtiger", loader=None)
    sys.modules["wiredtiger"] = _stub


# Only "all" is safe here — any policy that deletes a tmp dir *during* the
# session is banned (see pytest_configure below).
_SAFE_TMP_RETENTION = frozenset({"all"})


def _install_sigtrace() -> None:
    """SECANTUS_SIGTRACE=1: log receipt of catchable terminating signals to a
    per-pid file, then die with the default action — evidence for the xdist
    worker-death hunt (backlog: 'group-kill' theory). A worker that dies
    WITHOUT a log line was SIGKILLed (uncatchable) or crashed in C; one that
    logs SIGTERM names the signal, and phase B (SA_SIGINFO) can then chase
    the sender pid. Python-level handlers run even when the main thread is
    blocked in a syscall (PEP 475 runs handlers before retrying on EINTR).
    """
    import contextlib as _contextlib
    import signal as _signal
    import tempfile as _tempfile
    import time as _time

    trace_dir = os.environ.get("SECANTUS_SIGTRACE_DIR") or _tempfile.gettempdir()

    def _log_and_die(signo: int, frame: object) -> None:
        try:
            with open(os.path.join(trace_dir, f"sigtrace-{os.getpid()}.log"), "a") as fh:
                fh.write(
                    f"{_time.strftime('%H:%M:%S')} pid={os.getpid()} got signal "
                    f"{signo} ({_signal.Signals(signo).name}) "
                    f"test={os.environ.get('PYTEST_CURRENT_TEST', '?')}\n"
                )
        finally:
            _signal.signal(signo, _signal.SIG_DFL)
            os.kill(os.getpid(), signo)

    for signo in (
        _signal.SIGTERM,
        _signal.SIGINT,
        _signal.SIGHUP,
        _signal.SIGQUIT,
        _signal.SIGUSR1,
        _signal.SIGUSR2,
    ):
        with _contextlib.suppress(OSError, ValueError):
            _signal.signal(signo, _log_and_die)


@pytest.fixture(scope="session")
def _wt_template(tmp_path_factory: pytest.TempPathFactory) -> str:
    """One pristine WiredTiger home per xdist worker, built once.

    ``tmp_path_factory`` is session-scoped and already per-worker, so each
    worker process builds and owns exactly one template — no cross-worker
    sharing, no lock, nothing to race.
    """
    # Imported lazily, NOT at module scope: tests/test_crash_stall_watchdog.py
    # copies THIS FILE alone into a tmp dir and runs a nested pytest session
    # against it, without wt_template.py alongside. A module-level import would
    # break every one of those nested sessions at conftest load.
    from wt_template import build_template

    home = tmp_path_factory.mktemp("wt-template") / "home"
    build_template(str(home))
    return str(home)


@pytest.fixture
def wt_home(_wt_template: str, tmp_path) -> str:
    """A per-test WiredTiger home CLONED from the template rather than created.

    Cuts the per-test fixture floor from ~235 ms to ~127 ms by skipping the ~12
    ``session.create`` calls (~9.7 ms each) that every test would otherwise pay
    to build the same empty schema. Equivalence with a freshly-created home is
    pinned by ``tests/test_wt_template.py``; the measurements behind it are in
    ``tasks/rust-test-harness-investigation.md``.

    Returns a subdirectory rather than ``tmp_path`` itself, so a test can still
    use ``tmp_path`` for archives / exports without tripping over WT's files.
    """
    from wt_template import clone_template  # lazy — see _wt_template above

    dest = tmp_path / "wt"
    clone_template(_wt_template, str(dest))
    return str(dest)


@pytest.fixture(scope="module")
def wt_home_module(_wt_template: str, tmp_path_factory: pytest.TempPathFactory) -> str:
    """One cloned WiredTiger home shared by a whole test MODULE.

    ``wt_home`` gives every test its own store, which is the safe default. A
    module that stands its server up once amortises the ~236 ms open across all
    its tests instead of paying it each time — but only where the tests do not
    collide, since they then share one server's databases.

    Use it ONLY in modules where every test already writes to its own namespace
    and nothing depends on a private server (no change streams, oplog, reopen,
    capped collections, TTL clocks, cluster time or auth state).
    """
    from wt_template import clone_template  # lazy -- see _wt_template above

    dest = tmp_path_factory.mktemp("wt-module") / "wt"
    clone_template(_wt_template, str(dest))
    return str(dest)


#: The repository this checkout is, for asking git about it.
_REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent


def _find_provenance_root(start: pathlib.Path) -> pathlib.Path | None:
    """The nearest ancestor holding `tools/provenance.py`, or ``None``.

    `tools` is a repo-root package and pytest puts only `tests/` on the path
    (there is no `tests/__init__.py`, so `prepend` import mode uses this file's
    own directory), so it needs one `sys.path` insert to be importable.

    **Why this searches rather than trusting `_REPO_ROOT`.** A verbatim COPY of
    this file is loaded from a temp directory by
    `tests/test_crash_stall_watchdog.py`, which writes one out deliberately so
    the nested session exercises the real watchdog. There, `__file__`'s parent's
    parent is a pytest tmp dir with no checkout above it and no `tools` to
    import — and a hard `from tools.provenance import ...` at module scope then
    fails to load the conftest, which took out every test lane on every platform
    (2026-09-28). So: find the module, and abstain when it is not there. That is
    the same "silence when it cannot judge" rule the check follows everywhere
    else, applied to its own import.
    """
    for candidate in (start, *start.parents):
        if (candidate / "tools" / "provenance.py").is_file():
            return candidate
    return None


_PROVENANCE_ROOT = _find_provenance_root(_REPO_ROOT)

if _PROVENANCE_ROOT is None:
    #: No checkout above us: a copied conftest. The staleness check abstains.
    provenance = None
else:
    if str(_PROVENANCE_ROOT) not in sys.path:
        sys.path.insert(0, str(_PROVENANCE_ROOT))
    from tools import provenance  # noqa: E402

_REBUILD_CORE_CMD = "uv run python -m invoke sync"

#: Crates whose content the `_secantus_core` extension is built from. Both
#: matter: the engines live in one, the PyO3 bindings in the other.
_CORE_CRATES = ("crates/secantus-core", "crates/secantus-core-py")


def _committed_source_tree() -> str:
    """The checkout's tree hash for the core crates, or "" if git can't say.

    HEAD, deliberately, not the working copy: someone mid-edit in
    ``crates/secantus-core/src`` has an extension that legitimately differs
    from their uncommitted changes, and failing their whole run for that
    teaches people to disable the check — which is worse than not having one.
    """
    import subprocess

    hashes = []
    for path in _CORE_CRATES:
        try:
            out = subprocess.run(
                ["git", "rev-parse", f"HEAD:{path}"],
                cwd=_REPO_ROOT,
                capture_output=True,
                text=True,
                timeout=10,
            )
        except (OSError, subprocess.SubprocessError):
            return ""
        if out.returncode != 0:
            return ""
        hashes.append(out.stdout.strip())
    return "-".join(hashes)


#: The staleness comparison, the rebuild commands and the cost strings all live
#: in `tools.provenance` (imported above) so that probes, gauges and benchmarks
#: can reach them too. They were private to this file until 2026-09-28, which
#: meant the check existed for pytest and for nothing else — and the repo's main
#: bug-finding method is an ad-hoc probe, not pytest.


def _check_artifact_build_provenance() -> None:
    """Fail loudly when a built artifact other than `_secantus_core` is stale.

    `_secantus_core` has had this check since #1489; the other three artifacts
    did not, and on 2026-09-27 that cost a full day:

    - a stale `_secantus_server` failed a colleague's whole new failpoint test
      file (3 failures and a HANG that killed three xdist workers at 99%,
      surfacing as a bare `rc=70` with no summary line). It was diagnosed as
      "main is broken" and reported as such before the extension was suspected.
      13 of 13 passed after a rebuild, no code change.
    - a stale `secantusd-pg` produced failures on SIX separate occasions in one
      session, each time reading as somebody else's regression, each time in the
      test file whose fix the binary predated.

    The binaries already carried the stamp (#1492) and nothing looked at it,
    which is the worst of both worlds: the evidence was sitting in
    `--version` output that no automated thing read.
    """
    if provenance is None:
        return  # A copied conftest with no checkout above it; nothing to judge.

    messages: list[str | None] = []

    try:
        import _secantus_server  # type: ignore[import-not-found]
    except ImportError:
        pass  # No extension at all is a normal, deliberate configuration.
    else:
        messages.append(
            provenance.extension_staleness(
                _secantus_server,
                "_secantus_server",
                provenance.REBUILD_SERVER_CMD,
                cost=provenance.COST_SERVER,
            )
        )

    for name, rel, rebuild in (
        ("secantusd-pg", provenance.PGSERVER_REL, provenance.REBUILD_PGSERVER_CMD),
        ("secantusd-mdb", provenance.RS_REL, provenance.REBUILD_RS_CMD),
    ):
        # `binary_staleness` resolves the Windows `.exe` suffix and abstains on a
        # binary that does not exist -- its tests skip, so there is nothing to be
        # stale against.
        messages.append(
            provenance.binary_staleness(
                _PROVENANCE_ROOT / rel, name, rebuild, cost=provenance.COST_BINARY
            )
        )

    for message in messages:
        _refuse_stale(message)


def _check_core_build_provenance() -> None:
    """Fail loudly when the installed `_secantus_core` predates the checkout.

    **Why this exists.** On 2026-09-18, eight separate incidents in one day came
    from a built artifact being older than the tree it was tested against. Every
    one presented as somebody else's regression, because the *tests* were
    current and only the artifact was old:

    - a psycopg gauge reported 1,084 failures and a 73.8% pass rate from a
      binary 50 crate-commits behind; the real figure was 5,545 of 5,546, and
      the wrong one reached the public website;
    - a full suite produced 174 parity failures that were all fictional — the
      same files passed 207/207 after a rebuild, with no code change;
    - three failures landed in a colleague's new test file, which read as their
      bug and was a binary built 33 minutes before the fix those tests assert.

    Reading the diff cannot catch this: the evidence is not in the diff. Only
    comparing what you built against what you are testing can.

    **Loud, not a warning.** A warning inside a 15,000-test run is invisible,
    and the dangerous version of this failure is silent — a suite that passes
    over a stale artifact tells you nothing is wrong.

    Stays quiet when it cannot be sure: no extension (the ~1,700 parity tests
    `importorskip` it by design, and whole CI lanes run without it), no stamp
    (an sdist or a build container without git history), or no git.
    """
    try:
        import _secantus_core  # type: ignore[import-not-found]
    except ImportError:
        return

    _refuse_stale(
        stale_core_message(getattr(_secantus_core, "__source_tree__", ""), _committed_source_tree())
    )


#: Staleness messages the run continued past because the override was set.
#: `pytest_report_header` prints them, so an overridden run still says so at the
#: top of its output rather than looking like a clean one.
_OVERRIDDEN_STALE: list[str] = []

_OVERRIDE_ENV = "SECANTUS_ALLOW_STALE_ARTIFACT"


def _override_active() -> bool:
    # Read directly rather than through `provenance.override_active`, because a
    # copied conftest has no `provenance` and must still honour the same switch.
    # `test_build_provenance.py` pins the two to the same name and rule.
    return os.environ.get(_OVERRIDE_ENV, "") not in ("", "0")


def _refuse_stale(message: str | None) -> None:
    """Abort the run on a stale artifact, unless explicitly overridden.

    Both checks above go through here so that `SECANTUS_ALLOW_STALE_ARTIFACT`
    means the same thing to pytest as it does to every probe, gauge and
    benchmark launcher (`tools.provenance._abort`). Before this, the suite
    raised directly and ignored the override: the only launcher that did, and
    the one CLAUDE.md names first.
    """
    if message is None:
        return
    if _override_active():
        _OVERRIDDEN_STALE.append(message)
        return
    raise pytest.UsageError(message)


def stale_core_message(built: str, current: str) -> str | None:
    """The failure text when `built` and `current` disagree, else ``None``.

    Split out from the check so its decisions are testable without arranging a
    genuinely stale build (see ``tests/test_build_provenance.py``). Silence when
    either side is unknown is the important half: an unstamped extension or a
    checkout git cannot read must not fail anybody's run.
    """
    if not built or not current or built == current:
        return None
    return (
        "the installed `_secantus_core` was built from different sources than "
        f"this checkout:\n"
        f"    extension: {built}\n"
        f"    checkout:  {current}\n"
        "Running against a stale extension produces failures that look like "
        "real regressions and are not — on 2026-09-18 this cost 174 fictional "
        "parity failures and a wrong conformance number published to the "
        "website. Rebuild it:\n"
        f"    {_REBUILD_CORE_CMD}\n"
        "(`uv sync` alone will NOT do it: secantus-core is a path dependency "
        "and uv reuses the cached build. Pull first — syncing a checkout that "
        "is behind rebuilds the staleness and looks like it worked.)"
    )


def pytest_report_header() -> str | None:
    """Say so when the staleness check is DORMANT.

    An extension built before this check existed carries no stamp, so the check
    abstains — correctly, since it cannot judge. But abstaining silently means
    the check is installed, doing nothing, and nobody knows: exactly the "the
    fix is applied and changes no output" failure this check was written to
    stop, one level up. Anyone who never rebuilds keeps that state forever.

    The header is the right place: a warning is invisible inside a
    15,000-test run, while this prints at the top of every one. Only the
    unknown case is reported — a matching build says nothing, and a mismatch
    has already aborted the run in `pytest_configure`, unless
    `SECANTUS_ALLOW_STALE_ARTIFACT` let it through, in which case the mismatch
    is repeated here.
    """
    lines = [
        f"WARNING ({_OVERRIDE_ENV} is set, continuing anyway):\n{message}"
        for message in _OVERRIDDEN_STALE
    ]
    dormant = _dormant_core_check_line()
    if dormant is not None:
        lines.append(dormant)
    return "\n".join(lines) or None


def _dormant_core_check_line() -> str | None:
    try:
        import _secantus_core  # type: ignore[import-not-found]
    except ImportError:
        # No extension at all is a normal, deliberate configuration.
        return None
    if getattr(_secantus_core, "__source_tree__", ""):
        return None
    return (
        "core build provenance: UNKNOWN — the installed `_secantus_core` "
        "carries no source stamp, so staleness cannot be detected. Rebuild it "
        f"({_REBUILD_CORE_CMD}) to arm the check."
    )


def pytest_configure(config: pytest.Config) -> None:
    """Refuse to run under a ``tmp_path_retention_policy`` that deletes tmp
    dirs mid-session.

    This suite puts an on-disk WiredTiger database in each test's ``tmp_path``,
    and WiredTiger runs background eviction / log-server threads against that
    directory. ``tmp_path_retention_policy = "failed"`` (or ``"none"``) deletes
    a passed test's ``tmp_path`` the instant the test finishes — and if that
    test (or a fixture) left a WT connection open, the delete races those
    background threads and triggers ``WT_PANIC``. A panic poisons WiredTiger
    for the rest of that xdist worker *process*, so every later
    ``wiredtiger_open`` fails with "Device or resource busy". The race only
    fires reliably under CI's higher worker count, so it is easy to miss
    locally — a mid-session delete policy was tried to bound CI disk usage and
    reproduced exactly this (a green Windows cell, a WT_PANIC cascade on
    Linux). The right disk lever is a smaller per-instance footprint
    (``log=(prealloc=false)`` in ``Storage``), not deleting live WT homes.

    Keep the default ``"all"``. If a genuinely WT-free test set ever needs
    aggressive cleanup, run it in its own pytest invocation instead of
    flipping this policy globally.
    """
    _check_core_build_provenance()
    _check_artifact_build_provenance()

    if os.environ.get("SECANTUS_SIGTRACE") == "1":
        _install_sigtrace()
    # Start the session stall watcher (see the block below). Done here rather
    # than in a fixture because fixtures run only in xdist WORKERS, and the
    # controller is exactly the process that wedges.
    _arm_stall_watchdog(config)
    _cap_file_size()

    policy = config.getini("tmp_path_retention_policy")
    if policy not in _SAFE_TMP_RETENTION:
        raise pytest.UsageError(
            f"tmp_path_retention_policy={policy!r} is unsafe for this suite: "
            "deleting a passed test's tmp_path mid-session races WiredTiger's "
            "background eviction/log threads and triggers WT_PANIC (then "
            "'Device or resource busy' for the rest of the xdist worker). "
            "Only 'all' is allowed — leave it at the pytest default."
        )


# The largest single file any process the suite starts may write.
_MAX_FILE_BYTES = 4_294_967_296  # 4 GiB


def _cap_file_size() -> None:
    """Cap the size of any one file this run, or anything it starts, writes.

    On 2026-11-06 the disk of the Mac that runs this suite filled: 427 GB of
    its 926 GB was ONE file, the `mongod.log` of a reference mongod
    (`tests/mongod_reference.py`) that outlived its test on 2026-10-26 and
    logged for six more hours. Every build and test on the machine then
    failed with "No space left on device". Nothing a test writes needs to be
    anywhere near that size, so the soft `RLIMIT_FSIZE` is lowered here, in
    every pytest process, and every process it starts -- mongod,
    `secantusd-mdb`, `secantusd-pg`, `pg_dump` -- inherits it. A child that
    writes past it is killed by SIGXFSZ (`subprocess` restores that signal's
    default in the child), which surfaces as a dead server and a failing
    test: the runaway is reported, not silently absorbed. Inside pytest
    itself, where the embedded servers run, CPython ignores SIGXFSZ, so the
    write fails with EFBIG instead -- a WiredTiger write error, just as loud.

    `SECANTUS_TEST_MAX_FILE_BYTES` changes the cap (for a test that genuinely
    needs a bigger file); `0` leaves the limit as it was. Never raised above
    the limit already in force. Not on Windows, which has no `resource`.
    """
    try:
        import resource
    except ImportError:  # Windows
        return
    cap = int(os.environ.get("SECANTUS_TEST_MAX_FILE_BYTES", _MAX_FILE_BYTES))
    if cap <= 0:
        return
    soft, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
    if soft != resource.RLIM_INFINITY and soft <= cap:
        return
    if hard != resource.RLIM_INFINITY:
        cap = min(cap, hard)
    resource.setrlimit(resource.RLIMIT_FSIZE, (cap, hard))


# Held for the whole process: faulthandler writes to this fd from a signal
# handler, so it must never be closed / garbage-collected while the process
# lives. A module global is exactly that lifetime.
_crash_dump_file = None


def pytest_sessionstart(session: pytest.Session) -> None:
    _reap_abandoned_pytest_tmp(session.config)
    # Arm the crash faulthandler HERE, not in pytest_configure: pytest's own
    # faulthandler plugin calls ``faulthandler.enable(file=<stderr>)`` in its
    # pytest_configure (_pytest/faulthandler.py), and hook ordering let it clobber
    # ours — the worker then dumped to (lost) stderr, not our file. sessionstart
    # runs strictly after every pytest_configure, so our file wins and stays the
    # fatal-signal target for the whole run.
    _arm_crash_faulthandler(session.config)
    _arm_worker_stack_dump(session.config)


def _reap_abandoned_pytest_tmp(config: pytest.Config) -> None:
    """Reclaim earlier runs' abandoned temp trees.

    This suite pins ``tmp_path_retention_policy = "all"`` deliberately --
    deleting a passed test's ``tmp_path`` mid-session races WiredTiger's
    background threads into ``WT_PANIC`` (see ``pytest_configure`` above) -- so
    every run leaves its per-test WiredTiger databases behind and depends on
    pytest's own numbered-dir janitor to reclaim them. That janitor stalls for
    a 3-day ``LOCK_TIMEOUT`` whenever a run dies without its atexit hooks, and
    the backlog then compounds: one box reached 241 dirs / 391 GiB, another
    48 GiB in a day.

    ``invoke clean`` has been able to fix this for a while, but only when
    somebody remembered to run it, which is why the backlog kept coming back.
    Doing it at session start makes the suite self-maintaining, and it is the
    safe half of "each test cleans up after itself": we delete only trees whose
    owning pytest process is **gone**, never a live one and never the newest
    few. The current run is protected twice over -- its dir is the newest, and
    its ``.lock`` names this live PID.

    Best-effort by construction. It runs on the xdist CONTROLLER only (workers
    would each redo it and race one another), skips silently where
    ``python_tasks`` will not import -- CI's slim `storage-engine` env has no
    ``invoke`` -- and swallows every error: reclaiming disk must never fail a
    test run.
    """
    if hasattr(config, "workerinput"):  # an xdist worker, not the controller
        return
    if os.environ.get("SECANTUS_NO_TMP_REAP") == "1":
        return
    try:
        import tempfile

        import python_tasks

        base = tempfile.gettempdir()
        reaped, _ = python_tasks._sweep_stale_pytest_tmp(base, measure=False)
        # Probe stores are invisible to pytest's own janitor -- a different
        # naming scheme entirely -- and cost ~130 MB a server. See
        # ``python_tasks._sweep_stale_probe_tmp``.
        probes, _ = python_tasks._sweep_stale_probe_tmp(base)
        # And the per-test WiredTiger homes `cargo test` leaves under the same
        # temp dir (``python_tasks._sweep_stale_rust_test_tmp``).
        rust, _ = python_tasks._sweep_stale_rust_test_tmp(base)
    except Exception:  # noqa: BLE001 - never fail a run over housekeeping
        return
    if reaped:
        print(f"\nreaped {reaped} abandoned pytest temp tree(s) from earlier runs")
    if probes:
        print(f"\nreaped {probes} abandoned probe store(s) from earlier runs")
    if rust:
        print(f"\nreaped {rust} abandoned Rust test store(s) from earlier runs")


def _arm_crash_faulthandler(config: pytest.Config) -> None:
    """Point faulthandler's fatal-signal handler at a per-worker FILE.

    pytest already calls ``faulthandler.enable()`` — but it writes to the
    process's stderr, and under ``pytest-xdist`` a worker that hard-crashes
    (SIGSEGV / SIGABRT / SIGBUS, e.g. from a native WiredTiger or driver fault)
    dies with its stderr unflushed and unforwarded, so the traceback never
    reaches the CI log. xdist reports only "node down: Not properly terminated"
    and the culprit stays anonymous — the ws-changes change-stream crash has
    died that way ≥4× (see ``tasks/backlog.md``). Re-pointing the handler at a
    file that CI uploads as an artifact makes the next crash self-diagnose: the
    faulting thread's C/Python stack lands on disk before the process dies.

    Opt-in via ``SECANTUS_FAULTHANDLER_DIR`` (CI sets it) so local runs keep
    pytest's default stderr behaviour and drop no stray files. Runs in every
    process ``pytest_configure`` touches — the xdist controller (``workerid``
    absent → ``controller``) and each worker (``gw0`` …) get their own file, so
    a crash names the exact worker.
    """
    global _crash_dump_file
    out_dir = os.environ.get("SECANTUS_FAULTHANDLER_DIR")
    if not out_dir:
        return
    worker = getattr(config, "workerinput", {}).get("workerid", "controller")
    try:
        os.makedirs(out_dir, exist_ok=True)
        # Line-buffered so a partial write still reaches disk if the crash
        # interrupts mid-dump. faulthandler itself writes atomically per frame.
        _crash_dump_file = open(  # noqa: SIM115 — intentionally kept open process-lifetime
            os.path.join(out_dir, f"faulthandler-{worker}.log"), "w", buffering=1
        )
        faulthandler.enable(file=_crash_dump_file, all_threads=True)
    except OSError as exc:
        # A diagnostic must never break the run it is diagnosing. If the dir
        # isn't writable, fall back to pytest's stderr faulthandler.
        sys.stderr.write(f"could not arm crash faulthandler in {out_dir!r}: {exc}\n")


@pytest.fixture(scope="session", autouse=True)
def _hang_watchdog():
    """Dump every thread's stack and hard-exit a wedged worker -- in CI one still
    alive 25 min into the session, locally one that has stopped starting tests --
    so a wedged run names its culprit instead of dying silent.

    The per-test ``timeout`` (pytest-timeout, 600s) only covers a test's own body,
    not collection, session-scoped fixture setup, or xdist worker *shutdown*. A
    daemon/thread that never gets reaped (historically a rust-server ``stop()`` /
    change-stream-tail wedge, macOS-prone) keeps the worker process alive after
    its tests "finish", so the per-test deadline never fires and the run wedges
    until the job's ``timeout-minutes`` (or, without it, GitHub's 6-hour) kill —
    with zero diagnostics. This watchdog fires first (25 min < the 30-min job cap)
    and prints every thread's stack to stderr. Each xdist worker arms its own.
    """
    # Default 90 min, NOT the CI-tuned 25: CI pins SECANTUS_HANG_SECONDS=1500
    # explicitly (25 min < its 30-min job cap). A LOCAL run on a shared box can
    # legitimately exceed 25 min — a 0.6.0b8 release-gate run took 25:11 under a
    # parallel session's gauge load and the watchdog hard-exited five healthy
    # workers mid-suite (node down: Not properly terminated + controller
    # INTERNALERROR), with the stderr dumps lost. The watchdog exists to name a
    # WEDGED worker, not to kill a slow-but-progressing one; locally the only
    # hard deadline worth enforcing is "something is truly stuck".
    #
    # That 90-minute default was itself a session-length deadline, and it killed
    # progressing workers: a targeted run of 13,750 tests on three workers takes
    # 97 minutes, and in six runs (2026-12-26) every worker still holding the
    # timer it armed at its first test hard-exited at the 90-minute mark (status
    # 1, `_exit` from faulthandler's watchdog thread, the dump lost to fd
    # capture): "node down: Not properly terminated" at 94-98%, two workers at
    # once. A deadline on the session's age cannot tell slow from stuck. So
    # unless CI's explicit deadline is set, the timer is re-armed as each test
    # starts (`pytest_runtest_setup` below) and fires only when a worker has
    # gone that test's own timeout plus a grace (SECANTUS_HANG_IDLE_SECONDS,
    # default 10 min) without starting another: a wedge in a session fixture,
    # between tests or in shutdown, which pytest-timeout cannot see.
    explicit = os.environ.get("SECANTUS_HANG_SECONDS")
    if explicit:
        faulthandler.dump_traceback_later(float(explicit), file=_hang_dump_file(), exit=True)
    try:
        yield
    finally:
        # A SHUTDOWN wedge strikes AFTER this teardown would run — so cancelling
        # here disarms the watchdog in the exact window that wedges (which is why
        # the wedge has never self-dumped). When a capture file is armed, leave
        # the timer running through shutdown: on a healthy worker the process has
        # already exited before it fires, so it is a no-op; on a wedged worker it
        # is the only thing that will dump the hung stack. Default runs keep the
        # historical cancel-on-teardown behaviour.
        if _crash_dump_file is None:
            faulthandler.cancel_dump_traceback_later()


#: The suite's per-test timeout (pyproject's `timeout`), for a test whose
#: budget cannot be read.
_DEFAULT_TEST_BUDGET = 600.0


def _hang_dump_file() -> typing.TextIO:
    """Where a wedge dump goes: the per-worker crash file when one is armed
    (SECANTUS_FAULTHANDLER_DIR), since a wedged worker's stderr is never
    forwarded; otherwise the process's real stderr, never the capture object
    `sys.stderr` is during a test, whose file is closed when the test ends."""
    return _crash_dump_file if _crash_dump_file is not None else sys.__stderr__


def _test_budget(item: pytest.Item) -> float:
    """The seconds pytest-timeout gives `item`: its `timeout` mark, else the
    configured timeout. 0 (no per-test timeout) gives no budget of its own."""
    mark = item.get_closest_marker("timeout")
    value: object = None
    if mark is not None:
        value = mark.kwargs.get("timeout", mark.args[0] if mark.args else None)
    if value is None:
        value = item.config.getoption("timeout", None)
    if value is None:
        try:
            value = item.config.getini("timeout")
        except ValueError:  # pytest-timeout not loaded: no such ini key
            value = None
    try:
        return max(float(value), 0.0) if value not in (None, "") else _DEFAULT_TEST_BUDGET
    except (TypeError, ValueError):
        return _DEFAULT_TEST_BUDGET


@pytest.hookimpl(tryfirst=True)
def pytest_runtest_setup(item: pytest.Item) -> None:
    """Re-arm the local wedge deadline as each test starts (`_hang_watchdog`):
    this test's own timeout plus SECANTUS_HANG_IDLE_SECONDS of grace. CI's
    explicit SECANTUS_HANG_SECONDS is a session deadline the fixture arms once."""
    if os.environ.get("SECANTUS_HANG_SECONDS"):
        return
    grace = float(os.environ.get("SECANTUS_HANG_IDLE_SECONDS", "600"))
    faulthandler.dump_traceback_later(grace + _test_budget(item), file=_hang_dump_file(), exit=True)


# --- Session stall detection (controller-side) ------------------------------
#
# ``_hang_watchdog`` above is a session-scoped FIXTURE, and fixtures only ever
# run inside xdist *workers*. The controller runs none, so it arms nothing.
# Nothing else covers a wedged controller either:
#   * ``--timeout`` (pytest-timeout) is PER-TEST and enforced BY THE WORKER.
#   * ``--session-timeout`` is evaluated per-item in the worker too, so with
#     nothing dispatching it never fires.
#   * ``--max-worker-restart`` restarts a node but does not bound how long the
#     controller may wait afterwards.
# That left the job-level ``timeout-minutes`` as the only backstop, costing the
# full cap (30 min Linux / 90 macOS) to learn nothing.
#
# WHY THIS ARMS UNCONDITIONALLY. The first version armed only from
# ``pytest_testnodedown``, on the theory that the wedge was crash-recovery. That
# was wrong. The wedge has since been observed in a session with NO crash at
# all: a nested run printed "3 passed in 2.52s" and then never exited, dying to
# SIGKILL 180s later. Three sightings now — CI macOS (gw0 crash), a local
# full-suite run (os._exit crash), and a local full-suite run with no crash —
# so this is an xdist SHUTDOWN problem that a crash can precede but does not
# cause. Arming only on node-down misses the no-crash variant entirely.
#
# WHY THE THRESHOLD IS DERIVED, NOT FIXED. The watcher measures time since the
# last test report, so a single legitimately long test looks identical to a
# stall while it runs. The per-test deadline is therefore the floor: pytest
# kills any test at ``--timeout``, so no healthy run can go materially longer
# than that without a report. Deriving the threshold from the configured
# timeout keeps it safe under both CI (``--timeout=120`` → 300s) and a default
# local run (ini ``timeout = 600`` → 1500s), where a fixed 300s WOULD have
# false-fired on a slow test. ``SECANTUS_STALL_SECONDS`` overrides for tests.
_STALL_FLOOR_SECONDS = 300.0
_STALL_TIMEOUT_MULTIPLIER = 2.5
# Once a worker has gone down ("node down"), the run has lost a worker and may
# crawl (2 workers grinding the whole shard) or wedge (controller waiting on a
# dead node). The idle-based stall check above does NOT catch a crawl, because
# the surviving workers keep reporting — which is exactly how the macOS `core`
# shard once ran 90 min (its dispatch-event job cap) after a worker crashed at
# ~3.5 min. Cap the time we allow past the FIRST crash so the run fails fast
# with a diagnostic instead of burning to the job cap. Generous (a healthy run
# is minutes), env-overridable for tests.
_POST_CRASH_DEADLINE_SECONDS = 1200.0

_stall_seconds = _STALL_FLOOR_SECONDS
_post_crash_deadline = _POST_CRASH_DEADLINE_SECONDS
_last_progress_at = time.monotonic()
_stall_watch_armed = False
_node_down: list[str] = []
_first_node_down_at: float | None = None
_seen_nodeids: set[str] = set()


def pytest_runtest_logreport(report: pytest.TestReport) -> None:
    """Timestamp every report so the watcher can see progress.

    In the controller this fires for reports forwarded from every worker, which
    is precisely the "is anything still happening?" signal we need. It also
    fires in the workers, where updating a module global is harmless.
    """
    global _last_progress_at
    _last_progress_at = time.monotonic()
    # Which tests actually got as far as running. A test assigned to a worker
    # that died is never dispatched anywhere else, so it never lands here --
    # that gap is how ``_lost_test_report`` counts what a crash swallowed.
    _seen_nodeids.add(report.nodeid)


@pytest.hookimpl(optionalhook=True)
def pytest_handlecrashitem(crashitem: str, report: object, sched: object) -> None:
    """Name the test a crashed worker was running, the moment it crashes.

    The stall watchdog can kill a post-crash run before pytest's summary
    prints, and the summary is the only place xdist's "worker crashed while
    running X" failure reports would otherwise appear — three worker-death
    occurrences (2026-08-14/15) left no record of WHICH tests the dead
    workers were on. This dumps the crashed item immediately, plus a memory
    snapshot for the SIGKILL-no-.ips hypothesis (fd/RSS exhaustion).
    """
    sys.stderr.write(f"\n=== crashed worker was running: {crashitem} ===\n")
    try:
        import resource
        import subprocess

        rss_mb = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / (1024 * 1024)
        vm = subprocess.run(["vm_stat"], capture_output=True, text=True, timeout=5).stdout
        free = next((ln for ln in vm.splitlines() if "free" in ln), "")
        sys.stderr.write(f"controller maxrss={rss_mb:.0f}MB; {free.strip()}\n")
    except Exception:
        pass


@pytest.hookimpl(optionalhook=True)
def pytest_testnodedown(node: object, error: object) -> None:
    """Record a dead worker so the stall report can name it.

    ``optionalhook=True`` is load-bearing, not decoration: this hook is defined
    by pytest-xdist, and without that plugin pluggy rejects the WHOLE conftest
    with ``PluginValidationError: unknown hook 'pytest_testnodedown'``, taking
    every test down with it. The ``storage-engine`` lane smoke-tests the built
    wheel under a bare ``--with pytest`` install with no xdist and failed
    exactly that way.

    A crash alone is survivable — xdist may restart the node, which is what
    ``--max-worker-restart`` budgets for — so this does not fail the run here.
    But it DUMPS the crash reason immediately: a worker that goes down "Not
    properly terminated" has crashed (WT_PANIC / segfault / abort), and ``error``
    carries its last frames — which is the one piece of evidence a silent 90-min
    crawl never surfaces (the surviving workers keep reporting, so the stall
    watcher never trips). The ``_watch`` loop then bounds the post-crash run.
    """
    global _first_node_down_at
    if not error:
        return
    reason = f"{node!r}: {error!r}"
    _node_down.append(reason)
    if _first_node_down_at is None:
        _first_node_down_at = time.monotonic()
    # Immediate capture — always in the CI log, whether or not a stall follows.
    sys.stderr.write(
        f"\n=== xdist worker went down ({len(_node_down)} total) ===\n{reason}\n"
        "The crashed worker's own stack died with it; its `error` above carries\n"
        "the last frames. Controller thread stacks follow.\n\n"
    )
    faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
    sys.stderr.flush()


def _lost_test_report(
    collected: int,
    executed: int,
    node_down: list[str],
) -> str | None:
    """The banner for a run that lost a worker, or ``None`` if it was clean.

    Kept pure so it can be unit-tested without staging a real worker death.
    """
    if not node_down:
        return None
    missing = max(0, collected - executed)
    lines = [
        "",
        "=" * 72,
        "RUN INVALID -- an xdist worker died; this result proves nothing.",
        "=" * 72,
        f"workers lost: {len(node_down)}",
    ]
    lines += [f"  - {r}" for r in node_down]
    lines.append(f"collected: {collected}   actually ran: {executed}   never ran: {missing}")
    if missing:
        lines.append(
            f"{missing} test(s) were assigned to a dead worker and were never "
            "re-dispatched, so nothing here says whether they pass."
        )
    lines += [
        "",
        "pytest's own summary above counts only the tests that DID run, and the",
        "session would otherwise exit 0 -- a green-looking result hiding the gap.",
        "Common cause on a dev box: a second `-n auto` suite (or another heavy",
        "job) oversubscribing the machine, so the OS kills a worker. Re-run on a",
        "quiet machine before trusting any result.",
        "=" * 72,
        "",
    ]
    return "\n".join(lines)


def pytest_sessionfinish(session: pytest.Session, exitstatus: int) -> None:
    """Fail a run that lost a worker, instead of exiting 0 on partial results.

    Observed 2026-08-26: a contended box got a worker SIGKILLed ~2/3 of the way
    through. xdist logged ``node down: Not properly terminated`` and an
    ``INTERNALERROR``, then pytest printed ``4093 passed`` and exited **0** --
    but 6257 tests had been collected, so ~2100 never ran at all. That is a
    green light over an unmeasured suite, which is exactly the kind of signal
    this repo must never hand back (CLAUDE.md: never discount an error).

    The worker-death diagnostics already existed (see ``pytest_testnodedown``
    and ``pytest_handlecrashitem``); what was missing was making the *exit
    status* reflect them.

    It also reclaims disk on the way OUT. Reaping only at session start means a
    box holds every retained run's WiredTiger homes for as long as nobody runs
    pytest again -- which is most of the time, because the suite is the thing
    you run and then go and do other work. Whatever the last run left sits
    there until the next run starts, and that one may be days away or may be
    blocked BY the disk usage: this box reached 50 MB free with the
    start-of-session sweep working exactly as designed, and every
    server-starting test then failed with "No space left on device". The
    current run is never at risk -- its dir is the newest and its ``.lock``
    still names this live PID, so both of the sweep's rules protect it.
    """
    # Controller only -- workers have ``workerinput`` and their own exit path.
    if hasattr(session.config, "workerinput"):
        return
    _reap_abandoned_pytest_tmp(session.config)
    banner = _lost_test_report(session.testscollected, len(_seen_nodeids), _node_down)
    if banner is None:
        return
    sys.stderr.write(banner)
    sys.stderr.flush()
    if exitstatus == 0:
        session.exitstatus = 1


# --- Stall dump of the xdist WORKERS (RM-254) --------------------------------
#
# The controller's stall report used to print only the controller's own
# threads, which on a stall are always the same idle ``execnet`` receive loops:
# the hung test lives in a WORKER (or in a server a worker started) and the
# dump never named it. A worker therefore registers a ``faulthandler`` SIGUSR1
# handler that writes every thread's stack to a file named after the
# CONTROLLER's pid (a popen worker's parent), and the controller signals each
# of its children at stall time, then prints the files plus a listing (and,
# where a sampler exists, a native sample) of every deeper descendant -- the
# servers the workers started.
#
# A file, not stderr: pytest's fd capture has redirected fd 2 by the time any
# test runs, so a registered stderr handle would write into the capture buffer.
# faulthandler's handler runs in C, so it answers even a worker whose GIL is
# held by a wedged thread.
#
# Windows has no SIGUSR1 and no ``ps``. There a worker waits on a named event
# (``_stall_event_name``) in a daemon thread and dumps its stacks when the
# controller sets it. That thread needs the GIL, so a worker whose GIL is held
# by a wedged C call does not answer there, which the report says as it does
# for an unanswered SIGUSR1 (an empty file); a worker sleeping, waiting on a
# socket or a lock -- the usual stall -- does. The controller finds its
# workers from their dump files, not from a process table: on Windows a venv's
# ``python.exe`` is a launcher whose child is the real worker, so a worker's
# parent is not the controller, and the controller's pid reaches the workers
# through ``SECANTUS_STALL_CONTROLLER_PID``, which the controller sets before
# xdist starts them.
_STALL_WORKER_SIGNAL = getattr(signal, "SIGUSR1", None)
_STALL_CONTROLLER_ENV = "SECANTUS_STALL_CONTROLLER_PID"
_worker_dump_file = None  # held open for the process lifetime, like _crash_dump_file


def _stall_event_name(worker_pid: int) -> str:
    """The named Win32 event a Windows worker dumps its stacks on."""
    return f"Local\\secantus-stall-dump-{worker_pid}"


def _worker_dump_path(controller_pid: int, worker: str) -> str:
    import tempfile

    return os.path.join(
        tempfile.gettempdir(), f"secantus-stall-{controller_pid}", f"{worker}-{os.getpid()}.txt"
    )


def _arm_worker_stack_dump(config: pytest.Config) -> None:
    """In an xdist worker, make SIGUSR1 dump every thread's stack to a file."""
    global _worker_dump_file
    workerinput = getattr(config, "workerinput", None)
    if workerinput is None or (_STALL_WORKER_SIGNAL is None and sys.platform != "win32"):
        return
    controller = int(os.environ.get(_STALL_CONTROLLER_ENV) or os.getppid())
    try:
        path = _worker_dump_path(controller, str(workerinput.get("workerid", "gw?")))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        _worker_dump_file = open(path, "w", buffering=1)  # noqa: SIM115 - process lifetime
        if _STALL_WORKER_SIGNAL is not None:
            faulthandler.register(
                _STALL_WORKER_SIGNAL, file=_worker_dump_file, all_threads=True, chain=False
            )
        else:
            _arm_windows_stack_dump(_worker_dump_file)
    except OSError as exc:
        sys.stderr.write(f"could not arm the worker stall dump: {exc}\n")


def _arm_windows_stack_dump(dump_file: typing.TextIO) -> None:
    """Windows: dump every thread's stack to ``dump_file`` each time the
    controller sets this worker's named event (see the block comment above)."""
    import ctypes
    import threading

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.CreateEventW.restype = ctypes.c_void_p
    kernel32.CreateEventW.argtypes = [
        ctypes.c_void_p,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_wchar_p,
    ]
    kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
    kernel32.WaitForSingleObject.restype = ctypes.c_uint32
    # Auto-reset: each SetEvent wakes the wait once.
    event = kernel32.CreateEventW(None, 0, 0, _stall_event_name(os.getpid()))
    if not event:
        raise OSError(ctypes.get_last_error(), "CreateEventW failed")

    def wait() -> None:
        while kernel32.WaitForSingleObject(event, 0xFFFFFFFF) == 0:  # WAIT_OBJECT_0
            faulthandler.dump_traceback(file=dump_file, all_threads=True)
            dump_file.flush()

    threading.Thread(target=wait, name="secantus-stall-dump", daemon=True).start()


def _signal_windows_worker(pid: int) -> None:
    """Set worker ``pid``'s stall-dump event (Windows)."""
    import ctypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenEventW.restype = ctypes.c_void_p
    kernel32.OpenEventW.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_wchar_p]
    kernel32.SetEvent.argtypes = [ctypes.c_void_p]
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    event = kernel32.OpenEventW(0x0002, 0, _stall_event_name(pid))  # EVENT_MODIFY_STATE
    if not event:
        raise OSError(ctypes.get_last_error(), f"no stall-dump event for worker {pid}")
    try:
        if not kernel32.SetEvent(event):
            raise OSError(ctypes.get_last_error(), f"SetEvent failed for worker {pid}")
    finally:
        kernel32.CloseHandle(event)


def _process_table() -> dict[int, tuple[int, str]]:
    """``{pid: (ppid, command)}`` for every process; empty where ``ps`` (on
    Windows, PowerShell's ``Get-CimInstance Win32_Process``) fails."""
    import subprocess

    if sys.platform == "win32":
        cmd = [
            "powershell",
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object "
            '{ "$($_.ProcessId) $($_.ParentProcessId) $($_.CommandLine)" }',
        ]
    else:
        cmd = ["ps", "-axo", "pid=,ppid=,command="]
    try:
        out = subprocess.run(cmd, capture_output=True, text=True, timeout=30).stdout
    except (OSError, subprocess.SubprocessError):
        return {}
    table: dict[int, tuple[int, str]] = {}
    for line in out.splitlines():
        parts = line.split(None, 2)
        if len(parts) >= 2 and parts[0].isdigit() and parts[1].isdigit():
            table[int(parts[0])] = (int(parts[1]), parts[2] if len(parts) > 2 else "")
    return table


def _native_sample(pid: int) -> str:
    """Best-effort native stack of ``pid`` (macOS ``sample``, else ``gdb``)."""
    import shutil
    import subprocess

    if shutil.which("sample"):
        cmd = ["sample", str(pid), "1", "-mayDie"]
    elif shutil.which("gdb"):
        cmd = ["gdb", "-p", str(pid), "-batch", "-ex", "thread apply all bt"]
    else:
        return "(no native sampler: neither `sample` nor `gdb` on PATH)"
    try:
        r = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.SubprocessError) as exc:
        return f"(native sample failed: {exc!r})"
    return (r.stdout + r.stderr)[-20000:]


def _dump_worker_stacks(out) -> None:
    """Print each worker's thread stacks and every server process below them."""
    import shutil

    table = _process_table()
    me = os.getpid()
    dump_dir = os.path.dirname(_worker_dump_path(me, "x"))
    if sys.platform == "win32":
        # Each worker names its pid in its dump file (`<worker>-<pid>.txt`).
        try:
            armed = os.listdir(dump_dir)
        except OSError:
            armed = []
        workers = sorted(
            int(n.rsplit("-", 1)[1].removesuffix(".txt"))
            for n in armed
            if n.rsplit("-", 1)[-1].removesuffix(".txt").isdigit()
        )
        out.write(f"=== xdist workers (armed by controller {me}): {workers or 'none found'} ===\n")
        for pid in workers:
            try:
                _signal_windows_worker(pid)
            except OSError as exc:
                out.write(f"could not signal worker {pid}: {exc}\n")
        time.sleep(2.0)  # let each worker's dump thread finish writing
    else:
        workers = sorted(p for p, (pp, _) in table.items() if pp == me)
        listed = workers or "none found"
        out.write(f"=== xdist workers (children of controller {me}): {listed} ===\n")
    if _STALL_WORKER_SIGNAL is not None:
        for pid in workers:
            try:
                os.kill(pid, _STALL_WORKER_SIGNAL)
            except OSError as exc:
                out.write(f"could not signal worker {pid}: {exc}\n")
        time.sleep(2.0)  # let each worker's C-level handler finish writing
    try:
        names = sorted(os.listdir(dump_dir))
    except OSError:
        names = []
    for name in names:
        out.write(f"\n--- worker thread stacks: {name} ---\n")
        try:
            with open(os.path.join(dump_dir, name)) as fh:
                out.write(fh.read() or "(empty: worker did not answer SIGUSR1)\n")
        except OSError as exc:
            out.write(f"(unreadable: {exc})\n")
    if not names:
        out.write("(no worker stack files: workers did not arm the dump)\n")
    shutil.rmtree(dump_dir, ignore_errors=True)
    # Descendants below the workers: the servers they started (and their kids).
    owned = set(workers)
    servers: list[int] = []
    changed = True
    while changed:
        changed = False
        for pid, (pp, _) in table.items():
            if pp in owned and pid not in owned:
                owned.add(pid)
                servers.append(pid)
                changed = True
    out.write(f"\n=== processes started by the workers: {len(servers)} ===\n")
    for pid in sorted(servers):
        pp, cmd = table[pid]
        out.write(f"  pid {pid} ppid {pp}: {cmd[:300]}\n")
    for pid in sorted(servers)[:8]:  # bounded: a sample is seconds per process
        out.write(f"\n--- native stack of pid {pid} ---\n{_native_sample(pid)}\n")
    out.flush()


def _stall_trigger(
    now: float,
    last_progress_at: float,
    stall_seconds: float,
    first_node_down_at: float | None,
    post_crash_deadline: float,
) -> str | None:
    """Pure decision for the stall watchdog — return a reason to fire, else None.

    Two independent triggers:
      1. **idle stall** — no test report in ``stall_seconds`` (a wedge where no
         surviving worker makes progress; the controller sits waiting).
      2. **post-crash overrun** — a worker went down and the run is STILL going
         ``post_crash_deadline`` later. The idle check can't see this: after a
         crash the surviving workers keep reporting, so ``last_progress_at``
         keeps advancing and idle stays low — which is exactly how a crashed
         macOS shard once crawled to its 90-min job cap unnoticed.
    """
    if first_node_down_at is not None:
        since_crash = now - first_node_down_at
        if since_crash > post_crash_deadline:
            return (
                f"post-crash overrun: a worker went down {since_crash:.0f}s ago "
                f"(limit {post_crash_deadline:.0f}s) and the run is still going"
            )
    idle = now - last_progress_at
    if idle >= stall_seconds:
        return f"no test report in {idle:.0f}s (limit {stall_seconds:.0f}s)"
    return None


def _arm_stall_watchdog(config: pytest.Config) -> None:
    """Start the stall watcher unless this process is an xdist worker.

    Workers already carry ``_hang_watchdog``; this covers the controller (and a
    plain serial run, where there is no worker at all).
    """
    global _stall_watch_armed, _stall_seconds, _post_crash_deadline
    if _stall_watch_armed or hasattr(config, "workerinput"):
        return
    _stall_watch_armed = True
    # Before xdist starts the workers, which inherit it: where their stack
    # dumps go (see `_arm_worker_stack_dump`).
    os.environ[_STALL_CONTROLLER_ENV] = str(os.getpid())

    pc_override = os.environ.get("SECANTUS_POST_CRASH_SECONDS")
    if pc_override:
        _post_crash_deadline = float(pc_override)

    override = os.environ.get("SECANTUS_STALL_SECONDS")
    if override:
        _stall_seconds = float(override)
    else:
        per_test = 0.0
        try:
            per_test = float(config.getoption("timeout", default=0) or 0)
        except (ValueError, TypeError):
            per_test = 0.0
        if not per_test:
            try:
                per_test = float(config.getini("timeout") or 0)
            except (ValueError, TypeError, KeyError):
                per_test = 0.0
        _stall_seconds = max(_STALL_FLOOR_SECONDS, per_test * _STALL_TIMEOUT_MULTIPLIER)

    def _watch() -> None:
        while True:
            time.sleep(5.0)
            # Deliberately does NOT stop at ``pytest_sessionfinish``. An earlier
            # version returned there, disabling the watchdog in precisely the
            # window that matters: the wedge happens during SHUTDOWN, after the
            # last report, when the run has already printed [100%] but never
            # exits. A daemon thread dies with a healthy process, so watching to
            # the very end costs nothing on a normal run.
            trigger = _stall_trigger(
                time.monotonic(),
                _last_progress_at,
                _stall_seconds,
                _first_node_down_at,
                _post_crash_deadline,
            )
            if trigger is None:
                continue
            sys.stderr.write(
                "\n=== pytest session stalled ===\n"
                f"{trigger}.\n"
                + (
                    f"workers that went down earlier: {_node_down}\n"
                    if _node_down
                    else "no worker reported going down.\n"
                )
                + "Per-test timeouts cannot fire here: they are enforced by the\n"
                "worker, and this process is the controller. Thread stacks follow.\n\n"
            )
            faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
            try:
                _dump_worker_stacks(sys.stderr)
            except Exception as exc:  # noqa: BLE001 - a diagnostic must never block the exit
                sys.stderr.write(f"worker stack dump failed: {exc!r}\n")
            sys.stderr.write("\n=== exiting non-zero to fail fast ===\n")
            sys.stderr.flush()
            # os._exit, not sys.exit: this is a daemon thread, and a wedged
            # controller will not process a raised exception or run atexit.
            os._exit(70)

    threading.Thread(target=_watch, name="pytest-stall-watch", daemon=True).start()
