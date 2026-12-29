"""Run psycopg 3's vendored test suite against a SecantusPGServer daemon.

The SQL analogue of the thirteen MongoDB driver gauges: psycopg's own tests
run **unmodified** (vendored at the exact version pinned in the ``dev`` extra)
against a real ``SecantusPGServer`` over TCP. ``SECANTUS_GAUGE_SERVER=rust``
drives the Rust ``secantusd-pg`` binary instead, so the same unmodified suite
scores both servers. The runner:

1. Spawns ``python -m secantus.sql.pgserver --host 127.0.0.1 --port <picked>
   --storage-path <tempdir>`` as a subprocess on a kernel-assigned ephemeral
   port (so gauges can run in parallel).
2. Waits for the listener, then verifies it is SecantusDB (``select
   version()`` must name it — a real Postgres on the port would silently
   inflate the numbers).
3. Runs the vendored pytest suite with ``PSYCOPG_TEST_DSN`` pointing at the
   daemon, one xdist worker (the suite shares databases; serial semantics,
   but a pytest-timeout kill only takes out the worker so the JSON report
   survives hangs).
4. ``generate_report.py`` renders ``docs/validation-report-psycopg.md``.

``SECANTUS_GAUGE_TLS=1`` (with ``SECANTUS_GAUGE_SERVER=rust``) runs the same
suite with every connection over TLS: the server is started with a
certificate made for the run, and libpq is told ``sslmode=verify-full``
through ``PGSSLMODE``. Its report is a file of its own, so it never replaces
the plain run's.

Run via ``uv run python -m invoke validate-psycopg``. Needs only the project
venv — psycopg[binary] ships libpq, and the suite's plugins (anyio,
pytest-randomly, pytest-cov) ride the ``dev`` extra.
"""

from __future__ import annotations

import atexit
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
VENDOR = REPO_ROOT / "vendor" / "psycopg"


#: Raw pytest JSON. Server-specific: a Rust run must not overwrite the Python
#: server's recorded baseline, since the two are compared against each other.
def _raw_out(which: str, tls: bool = False, rerun: bool = False) -> Path:
    name = "psycopg-raw.json" if which == "python" else f"psycopg-raw-{which}.json"
    if tls:
        name = name.replace(".json", "-tls.json")
    if rerun:
        name = name.replace(".json", "-rerun.json")
    return REPO_ROOT / ".validation" / name


def _only_tests() -> list[str] | None:
    """The test ids ``SECANTUS_PSYCOPG_ONLY_FILE`` names, one to a line, or
    None when it is not set. They are run in place of the gauge's include
    list, into a ``-rerun`` report, so a second look at a few tests does not
    overwrite the run it is a second look at."""
    named = os.environ.get("SECANTUS_PSYCOPG_ONLY_FILE")
    if not named:
        return None
    return [ln.strip() for ln in Path(named).read_text().splitlines() if ln.strip()]


def _scratch_dir(prefix: str) -> str:
    """A temporary directory that is removed when this process exits.

    The server's store and the TLS run's certificates were made with
    `mkdtemp` and never removed: about 100 MB of WiredTiger for every gauge
    run, seventeen of them on one machine by 2026-10-12. Removed at exit and
    not in `main`'s `finally`, because `main` returns early in several places
    after the store's directory exists; the daemon is stopped and reaped
    before `main` returns, so nothing has the store open by then.
    """
    path = tempfile.mkdtemp(prefix=prefix)
    atexit.register(shutil.rmtree, path, ignore_errors=True)
    return path


def _tls_files(directory: str) -> tuple[list[str], dict[str, str]]:
    """A certificate for 127.0.0.1 made for this run: the server's options,
    and the environment that makes every libpq connection verify it."""
    import trustme

    ca = trustme.CA()
    issued = ca.issue_cert("127.0.0.1", "localhost")
    cert, key, root = (os.path.join(directory, n) for n in ("server.crt", "server.key", "ca.pem"))
    with open(cert, "wb") as out:
        out.write(b"".join(blob.bytes() for blob in issued.cert_chain_pems))
    issued.private_key_pem.write_to_path(key)
    ca.cert_pem.write_to_path(root)
    options = ["--tls-cert-file", cert, "--tls-key-file", key]
    return options, {"PGSSLMODE": "verify-full", "PGSSLROOTCERT": root}


if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools.provenance import require_fresh_pgserver  # noqa: E402

RAW_OUT = REPO_ROOT / ".validation" / "psycopg-raw.json"
#: The Rust PostgreSQL server, driven when SECANTUS_GAUGE_SERVER=rust.
# `.exe` on Windows, where the bare name never exists -- the gauge could not
# find a perfectly good build and reported the server as unavailable.
RUST_BINARY = (
    REPO_ROOT
    / "crates"
    / "secantus-pg"
    / "target"
    / "debug"
    / ("secantusd-pg.exe" if sys.platform == "win32" else "secantusd-pg")
)

#: Wall-clock cap on the pytest invocation. The full sync half is ~28s against
#: a healthy server; a broken change leaves hung awaits, and per-test
#: ``timeout=20`` plus this backstop keeps a bad run bounded. A slower host
#: (the Windows CI runner) can raise it with ``SECANTUS_PSYCOPG_GAUGE_TIMEOUT``.
PYTEST_TIMEOUT_SECONDS = float(os.environ.get("SECANTUS_PSYCOPG_GAUGE_TIMEOUT", "1800"))


def _pick_ephemeral_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _wait_for_listener(host: str, port: int, timeout: float = 15.0) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.5):
                return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"pg daemon at {host}:{port} did not become ready within {timeout}s")


def _verify_secantus_identity(host: str, port: int, tls_env: dict[str, str] | None = None) -> None:
    """Abort unless the daemon at ``host:port`` is SecantusDB.

    A stray real Postgres (or another session's daemon) on the picked port
    would make every test pass vacuously. On a TLS run it must also be
    reachable over TLS under the settings the suite will run with: a run
    that fell back to the clear would report a TLS number that measured
    none."""
    import psycopg

    tls = {}
    if tls_env:
        tls = {"sslmode": tls_env["PGSSLMODE"], "sslrootcert": tls_env["PGSSLROOTCERT"]}
    with psycopg.connect(
        host=host, port=port, dbname="postgres", user="postgres", connect_timeout=5, **tls
    ) as conn:
        (version,) = conn.execute("select version()").fetchone()
        if tls_env and not conn.pgconn.ssl_in_use:
            raise RuntimeError(f"the connection to {host}:{port} is not TLS on a TLS run")
    if "SecantusDB" not in version:
        raise RuntimeError(
            f"daemon at {host}:{port} does not identify as SecantusDB "
            f"(version(): {version!r}) — refusing to run the gauge against it"
        )


def _default_sigint() -> None:
    """Give the suite's process the DEFAULT SIGINT disposition.

    A shell starts a background job (`cmd &`, a detached run) with SIGINT
    ignored, and an ignored signal stays ignored across fork and exec -- so
    every process of the suite inherited SIG_IGN, and `test_ctrl_c` (twice:
    sync and async), which Ctrl-Cs a client in the middle of `pg_sleep`,
    found its client deaf to the signal: no cancel was ever sent, and the
    sync test hung for its 20 s budget. Measured 2026-10-04: the two tests
    fail 2/2 launched in the background and pass 2/2 in the foreground,
    against the same server binary. A gauge number must not depend on how
    it was launched.
    """
    signal.signal(signal.SIGINT, signal.SIG_DFL)


def main() -> int:
    from .include_paths import DESELECT_TESTS, INCLUDE, MARKER_EXPR

    if not (VENDOR / "tests").is_dir():
        print(
            "vendor/psycopg is missing — run `git submodule update --init vendor/psycopg`",
            file=sys.stderr,
        )
        return 2

    (REPO_ROOT / ".validation").mkdir(exist_ok=True)
    host = "127.0.0.1"
    port = _pick_ephemeral_port()
    storage_dir = _scratch_dir("secantus-psycopg-gauge-")

    # Which server to measure. Mirrors the MongoDB gauges' SECANTUS_GAUGE_SERVER
    # so one variable selects the persona everywhere.
    which = os.environ.get("SECANTUS_GAUGE_SERVER", "python").lower()
    if which not in ("python", "rust"):
        print(f"SECANTUS_GAUGE_SERVER must be 'python' or 'rust', got {which!r}", file=sys.stderr)
        return 2
    tls = os.environ.get("SECANTUS_GAUGE_TLS") == "1"
    if tls and which != "rust":
        print("SECANTUS_GAUGE_TLS=1 needs SECANTUS_GAUGE_SERVER=rust", file=sys.stderr)
        return 2
    only = _only_tests()
    if only is not None and not only:
        print("SECANTUS_PSYCOPG_ONLY_FILE names no test; nothing to run", file=sys.stderr)
        return 2
    raw_out = _raw_out(which, tls, rerun=only is not None)
    # Cleared, so a run that never starts cannot leave an earlier report to
    # be read as this one's.
    raw_out.unlink(missing_ok=True)
    tls_env: dict[str, str] = {}

    if which == "rust":
        if not RUST_BINARY.exists():
            print(
                f"{RUST_BINARY.relative_to(REPO_ROOT)} not built — run "
                "`uv run python -m invoke rust-pgserver-build`",
                file=sys.stderr,
            )
            return 2
        # This gauge PUBLISHES its number. On 2026-09-18 it was measured against
        # a checkout 116 crate-commits behind and reported 73.8% where the truth
        # was ~99.98% -- and that figure reached the live website. The binary was
        # stamped the whole time; nothing read the stamp. Now something does.
        # `SECANTUS_ALLOW_STALE_ARTIFACT=1` overrides, for gauging an old build
        # on purpose.
        require_fresh_pgserver(RUST_BINARY, repo_root=REPO_ROOT)
        argv = [str(RUST_BINARY), storage_dir, f"{host}:{port}"]
        if tls:
            tls_options, tls_env = _tls_files(_scratch_dir("secantus-psycopg-tls-"))
            argv += tls_options
    else:
        argv = [
            sys.executable,
            "-m",
            "secantus.sql.pgserver",
            "--host",
            host,
            "--port",
            str(port),
            "--storage-path",
            storage_dir,
        ]

    # The server's own output, kept beside the raw report: a failure that
    # does not reproduce elsewhere (RP-268) needs what the server said. A
    # file, never a pipe, which a server writing past 64 KiB would block on.
    server_log = raw_out.with_suffix(".server.log")
    server_log.parent.mkdir(parents=True, exist_ok=True)
    log_file = server_log.open("wb")
    # ... and which row each write conflict it answers 40001 was on, which
    # the error itself cannot say (`storage_err`).
    daemon_env = {**os.environ, "SECANTUS_PG_CONFLICT_LOG": "1"}
    daemon = subprocess.Popen(argv, stdout=log_file, stderr=subprocess.STDOUT, env=daemon_env)
    log_file.close()
    try:
        _wait_for_listener(host, port)
        _verify_secantus_identity(host, port, tls_env)

        env = {
            **os.environ,
            **tls_env,
            "PSYCOPG_TEST_DSN": f"host={host} port={port} user=postgres dbname=postgres",
            # tests/test_module.py shells out to `mypy`; make it the venv's
            # (a bare `mypy` on this box is intercepted by pyenv and fails).
            "PATH": os.pathsep.join([str(Path(sys.executable).parent), os.environ.get("PATH", "")]),
        }
        # psycopg's conftest refuses to run ANY test after a run that died
        # without reaching sessionfinish ("Previous run resulted in
        # segfault!"), and a timeout kill or a Ctrl-C leaves that flag behind
        # exactly as a segfault does. This run is a fresh measurement, so a
        # flag from an earlier one would make it report nothing; say so and
        # clear it. A crash in THIS run still ends it early, and that is
        # this run's own failure.
        stale_flag = VENDOR / ".pytest_cache" / "v" / "segfault"
        if stale_flag.exists():
            print(f"clearing a stale crash flag from an earlier run: {stale_flag}", file=sys.stderr)
            stale_flag.unlink()
        deselect = [f"--deselect={t}" for t in DESELECT_TESTS]
        marker = ["-m", MARKER_EXPR] if MARKER_EXPR else []
        # Run from VENDOR so psycopg's own conftest/config apply (this is
        # their suite, unmodified; only the DSN points at us). No xdist: the
        # suite shares databases (serial by design), their session hooks
        # misbehave inside a worker, and the per-test timeout below contains
        # hangs well enough for a ~1-minute suite.
        cmd = [
            sys.executable,
            "-m",
            "pytest",
            "-p",
            "no:xdist",
            "-o",
            "timeout=20",
            # (their conftest uses config.cache, so no:cacheprovider must
            # NOT be disabled — .pytest_cache is in their .gitignore.)
            # psycopg's config treats warnings as errors, and pytest-benchmark
            # (a dev-extra plugin of OURS, not theirs) warns whenever xdist is
            # active — keep it out of their run entirely.
            "-p",
            "no:benchmark",
            "--continue-on-collection-errors",
            "--json-report",
            f"--json-report-file={raw_out}",
            "--no-header",
            "--tb=no",
            "-q",
            *deselect,
            *marker,
            *(only if only is not None else INCLUDE),
        ]
        proc = subprocess.run(
            cmd,
            cwd=VENDOR,
            env=env,
            timeout=PYTEST_TIMEOUT_SECONDS,
            # POSIX only: Windows has no inherited signal dispositions, and
            # subprocess rejects preexec_fn there.
            preexec_fn=_default_sigint if os.name == "posix" else None,
        )
        return proc.returncode
    finally:
        daemon.terminate()
        try:
            daemon.wait(timeout=10)
        except subprocess.TimeoutExpired:
            daemon.kill()
            # Reaped, so its store is no longer open when it is removed.
            daemon.wait()


if __name__ == "__main__":
    raise SystemExit(main())
