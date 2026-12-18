"""Run a corpus of SQL against SecantusDB's PG server AND a real PostgreSQL,
and print only the disagreements.

The SQL twin of the mongod probes beside it. It drives **both servers through
the same ``psycopg`` connection class**, so client-side type mapping is
identical on both sides and every difference that shows up is the server's.

**Do not probe through ``run_sql()`` instead.** The embedded API returns the
engine's internal values, which the wire layer converts on the way out -- a
``numeric(p,s)`` cast surfaces as a raw ``Decimal128``, a ``::date`` as a
``str``, an interval as a subdocument. Probed directly, all three look like
divergences; over the wire all three are correct. That was 4 of the first 8
"findings" in the 2026-09-03 sweep, chased before the harness moved to the wire.

**Capture the column TYPES too** (``--types``). A wrong oid under a right value
is invisible to a row comparison, and several real bugs were exactly that:
``#>`` sent jsonb under oid 25, ``LIKE ... ESCAPE`` sent a boolean as ``'t'``
under oid 25, and a window ``sum(int4)`` declared int4 where PG promotes to
int8.

Usage::

    uv run --no-sync python tools/probes/pg_differential.py \\
        tools/probes/pg_corpora/windows.setup.sql \\
        tools/probes/pg_corpora/windows.sql --types

It probes the Rust ``secantusd-pg`` (built by ``./inv rust-pgserver-build``;
a stale binary is refused). ``--python`` (or ``--server=python``) probes the
DEPRECATED Python PG server instead; ``--rust`` is accepted and is the default.

A corpus is two files: a ``.setup.sql`` run on both servers first (its failures
are reported but do not stop the run) and the corpus proper, one statement per
line, ``#`` for a comment. Statements run IN ORDER against both servers, so a
corpus may build on its own writes.

**Parameters exercise a different server path than literals do.** A corpus line
may carry them after a ``ALSO_SEP`` separator, as a Python list literal::

    SELECT %s::int + 1 ||| [5]
    SELECT %s ||| [datetime.date(2020, 1, 5)]

Such a line is run THREE ways -- unnamed-portal text params, a server-side
PREPARED statement (psycopg's ``prepare=True``, which is what an ORM's
statement cache produces), and BINARY result format -- and each is compared
separately, so the report names the binding mode that diverged. This matters
because the extended protocol is what every real driver actually speaks:
psycopg, JDBC and most ORMs send Bind messages with typed parameters rather
than the interpolated SQL text that a literal corpus produces. Two real bugs
here were binary-format-only.

``--record=PATH`` also writes the REFERENCE's answers to a JSON file, which a
test with no PostgreSQL to ask can hold the server to
(``tests/test_rust_pg_builtin_coverage.py``).

``SECANTUS_PG_ORACLE_DSN`` overrides the reference server (default: the local
PostgreSQL that ``tests/pg_oracle.py`` uses).

**Check ``SHOW lc_ctype`` before believing a case-mapping difference.** This
box's PostgreSQL runs the ``C`` locale, which does not case-map non-ASCII at all
-- ``upper('é')`` is ``é`` there. Several apparent ``initcap`` / ``upper`` bugs
are that, not the engine.
"""

from __future__ import annotations

import datetime
import decimal
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

import psycopg

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "..", "src"))
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools.provenance import (  # noqa: E402
    PGSERVER_REL,
    require_fresh_pgserver,
    resolve_binary,
)

DEFAULT_DSN = "host=127.0.0.1 port=5432 dbname=postgres user=jdrumgoole"


def _norm(v: object) -> tuple:
    """A value in a form that compares across the two servers' drivers.

    Numbers are compared by VALUE, not by Python type or trailing zeros -- the
    two sides legitimately hand back int vs Decimal for the same column.
    """
    if isinstance(v, bool):
        return ("bool", v)
    if isinstance(v, decimal.Decimal):
        return ("num", "NaN" if v.is_nan() else format(v.normalize(), "f"))
    if isinstance(v, float):
        return ("num", format(decimal.Decimal(repr(v)).normalize(), "f"))
    if isinstance(v, int):
        return ("num", str(v))
    if isinstance(v, datetime.datetime):
        return ("ts", v.isoformat())
    if isinstance(v, datetime.date):
        return ("date", v.isoformat())
    if isinstance(v, datetime.time):
        return ("time", v.isoformat())
    if isinstance(v, (memoryview, bytes)):
        return ("bytes", bytes(v).hex())
    if isinstance(v, (list, tuple)):
        return ("list", tuple(_norm(x) for x in v))
    if isinstance(v, str):
        return ("str", v)
    return (type(v).__name__, repr(v))


#: `COPY ... TO STDOUT` / `FROM STDIN`, which psycopg runs only through
#: `cursor.copy()`.
_COPY_STDIO = re.compile(r"^\s*COPY\b.*\b(TO\s+STDOUT|FROM\s+STDIN)\b", re.IGNORECASE | re.DOTALL)


def _run_copy(cur: object, sql: str) -> tuple:
    """A COPY to the client: the rows it streamed, as one text value. One
    from the client is sent no data."""
    with cur.copy(sql) as copy:
        data = b"".join(bytes(b) for b in copy) if re.search(r"\bTO\s+STDOUT\b", sql, re.I) else b""
    return ("ok", [(("copy", data.decode("utf-8", "replace")),)], cur.statusmessage, [])


def _poisoned(cur: object, sql: str) -> None:
    """Stop the probe when a statement leaves its connection mid-command.

    Every statement after it then fails with "another command is already in
    progress" on BOTH servers, which compares as agreement and measures
    nothing. `COPY ... TO STDOUT` through `execute` did exactly that, and the
    sweep reported the 13 checks after it in matviews.sql as clean.
    """
    from psycopg.pq import TransactionStatus

    if cur.connection.info.transaction_status == TransactionStatus.ACTIVE:
        raise SystemExit(f"the connection is left mid-command after: {sql}")


def _run(cur: object, sql: str, want_types: bool) -> tuple:
    try:
        if _COPY_STDIO.search(sql):
            return _run_copy(cur, sql)
        cur.execute(sql)
        if cur.description is None:
            return ("ok", [], cur.statusmessage, [])
        rows = [tuple(_norm(c) for c in r) for r in cur.fetchall()]
        types = [d.type_code for d in cur.description] if want_types else []
        return ("ok", rows, cur.statusmessage, types)
    except Exception as exc:  # noqa: BLE001 — the error IS the observation
        _poisoned(cur, sql)
        code = getattr(getattr(exc, "diag", None), "sqlstate", None)
        return ("err", f"{code}: {str(exc).splitlines()[0]}", None, [])


#: Separates a corpus line's SQL from its Python-literal parameter list.
PARAM_SEP = "|||"

#: Names a corpus line's parameter literal may use.
_PARAM_NS = {
    "datetime": datetime,
    "decimal": decimal,
    "date": datetime.date,
    "time": datetime.time,
    "Decimal": decimal.Decimal,
    "None": None,
    "True": True,
    "False": False,
}


def _run_params(
    cur: object, sql: str, args: list, want_types: bool, *, prepare: bool, binary: bool
) -> tuple:
    """One parameterised execution. `prepare` forces a server-side prepared
    statement (an ORM's statement cache); `binary` asks for binary results."""
    try:
        cur.execute(sql, args, prepare=prepare, binary=binary)
        if cur.description is None:
            return ("ok", [], cur.statusmessage, [])
        rows = [tuple(_norm(c) for c in r) for r in cur.fetchall()]
        types = [d.type_code for d in cur.description] if want_types else []
        return ("ok", rows, cur.statusmessage, types)
    except Exception as exc:  # noqa: BLE001 — the error IS the observation
        _poisoned(cur, sql)
        code = getattr(getattr(exc, "diag", None), "sqlstate", None)
        return ("err", f"{code}: {str(exc).splitlines()[0]}", None, [])


#: (label, prepare, binary) for each binding path a corpus line is run through.
PARAM_MODES = (("text", False, False), ("prepared", True, False), ("binary", False, True))


def _split_params(line: str) -> tuple[str, list | None]:
    """`("SELECT %s", [5])` for a parameterised corpus line, `(line, None)` for
    a plain one. A bad literal is reported rather than silently skipped."""
    if PARAM_SEP not in line:
        return line, None
    sql, _, raw = line.partition(PARAM_SEP)
    try:
        args = eval(raw.strip(), {"__builtins__": {}}, _PARAM_NS)  # noqa: S307 — dev probe
    except Exception as exc:  # noqa: BLE001
        print(f"BAD PARAMS: {line}\n  -> {exc}")
        return sql.strip(), None
    return sql.strip(), list(args)


def _directive(path: str, name: str) -> str | None:
    """The value of a corpus's `# <name>: <value>` line, if it has one."""
    with open(path, encoding="utf-8") as fh:
        for ln in fh:
            head, _, value = ln.strip().partition(f"{name}:")
            if head.strip() == "#" and value.strip():
                return value.strip()
    return None


def _reference_connection(corpus_path: str) -> psycopg.Connection:
    """The reference server for a corpus.

    A corpus that measures a feature newer than the default reference (14)
    names the major it needs -- `# reference-version: 15` for MERGE -- and
    runs against `SECANTUS_PG_ORACLE_DSN_<major>`, a cluster of that version.
    The run refuses a reference of the wrong major rather than report its
    `syntax error` as a divergence.
    """
    major = _directive(corpus_path, "reference-version")
    if major is None:
        dsn = os.environ.get("SECANTUS_PG_ORACLE_DSN", DEFAULT_DSN)
    else:
        dsn = os.environ.get(
            f"SECANTUS_PG_ORACLE_DSN_{major}",
            f"host=127.0.0.1 port=54{int(major):02d} dbname=postgres user=postgres",
        )
    ref = psycopg.connect(dsn, autocommit=True)
    if major is not None:
        got = ref.execute("SHOW server_version_num").fetchone()[0]
        if int(got) // 10000 != int(major):
            raise SystemExit(f"{corpus_path} needs a PostgreSQL {major} reference; {dsn} is {got}")
    return ref


def _reference_locale(path: str) -> str | None:
    """The locale a corpus's `# reference-locale: <name>` line asks for.

    Case mapping and character classes follow the DATABASE's LC_CTYPE, and a
    reference cluster initialised under `C` maps ASCII only -- while this
    server reports (and behaves as) `C.UTF-8`. A corpus that measures those
    runs against a reference database in the locale the server claims, so the
    comparison is like with like rather than a report of the reference's
    configuration.
    """
    with open(path, encoding="utf-8") as fh:
        for ln in fh:
            head, _, value = ln.strip().partition("reference-locale:")
            if head.strip() == "#" and value.strip():
                return value.strip()
    return None


def _reference_in_locale(
    ref: psycopg.Connection, locale: str, ctype: str | None = None
) -> psycopg.Connection:
    """A connection to a reference database whose collation is `locale` and
    whose ctype is `ctype` (default: `locale` too), created from `template0`
    on first use."""
    ctype = ctype or locale
    tag = locale if ctype == locale else f"{locale}_{ctype}"
    dbname = "secantus_ref_" + "".join(c if c.isalnum() else "_" for c in tag.lower())
    exists = ref.execute("SELECT 1 FROM pg_database WHERE datname = %s", [dbname]).fetchone()
    if not exists:
        ref.execute(
            f"CREATE DATABASE {dbname} TEMPLATE template0 ENCODING 'UTF8' "
            f"LC_COLLATE '{locale}' LC_CTYPE '{ctype}'"
        )
    host, port, user = ref.info.host, ref.info.port, ref.info.user
    ref.close()
    return psycopg.connect(host=host, port=port, user=user, dbname=dbname, autocommit=True)


def _read(path: str) -> list[str]:
    with open(path, encoding="utf-8") as fh:
        return [ln.rstrip() for ln in fh if ln.strip() and not ln.lstrip().startswith("#")]


class _RustServer:
    """The Rust `secantusd-pg` as a subprocess, for `--server rust`.

    The binary prints its bound address on the first stdout line, which is how
    its port is learned -- asking for port 0 and reading it back, rather than
    picking one and racing another process for it.
    """

    def __init__(self) -> None:
        binary = resolve_binary(REPO_ROOT / PGSERVER_REL)
        if not binary.exists():
            raise SystemExit(f"{binary} is not built -- cd crates/secantus-pg && cargo build")
        # And built from THIS tree. A probe against a stale binary reports
        # divergences that are the binary's age, not the server's behaviour --
        # which is what happened on 2026-09-28, caught only by a hand-read of
        # `--version`. The pytest guard does not cover a probe.
        require_fresh_pgserver(binary)
        self.store_dir = tempfile.mkdtemp(prefix=f"secantus-probe-{os.getpid()}-pg-rust-")
        self.proc = subprocess.Popen(
            # The probes connect as roles nobody creates (`probe`, the OS user).
            [str(binary), self.store_dir, "127.0.0.1:0", "--trust-unknown-users"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        line = self.proc.stdout.readline() if self.proc.stdout else ""
        match = re.search(r"listening on \S+:(\d+)", line)
        if not match:
            self.stop()
            raise SystemExit(f"secantusd-pg did not start: {line!r}")
        self.address = ("127.0.0.1", int(match.group(1)))

    def stop(self) -> None:
        self.proc.terminate()
        self.proc.wait(timeout=10)
        # The server is gone, so its WiredTiger home is ours to delete. It used
        # to be left behind on every run -- ~130 MB a time, and a probe is run
        # in a loop.
        shutil.rmtree(self.store_dir, ignore_errors=True)


def main(
    setup_path: str,
    corpus_path: str,
    *,
    types: bool,
    tags: bool,
    server: str,
    record: str | None = None,
) -> int:
    store = None
    if server == "rust":
        # The Rust server names its own database and user.
        srv = _RustServer()
        host, port = srv.address
        sec = psycopg.connect(
            host=host, port=port, dbname="postgres", user="probe", autocommit=True
        )
    else:
        # The deprecated Python PG server, only when asked for by name.
        from secantus.sql.pgserver import SecantusPGServer
        from secantus.storage import Storage

        store_dir = tempfile.mkdtemp(prefix=f"secantus-probe-{os.getpid()}-pg-")
        store = Storage(store_dir)
        srv = SecantusPGServer(port=0, storage=store)
        srv.start()
        host, port = srv.address
        sec = psycopg.connect(host=host, port=port, dbname="db", user="probe", autocommit=True)
    ref = _reference_connection(corpus_path)
    locale = _reference_locale(corpus_path)
    if locale:
        ref = _reference_in_locale(ref, locale)
    else:
        # The default COLLATION a corpus is measured under is `C`: this
        # server's text order is bytewise, and a reference cluster initialised
        # under a linguistic locale (en_US.UTF-8 orders `'a' < 'B'` and skips
        # punctuation) would report its configuration as divergences. Its
        # ctype is kept: case mapping is what `reference-locale` is for.
        collate, ctype = ref.execute(
            "SELECT datcollate, datctype FROM pg_database WHERE datname = current_database()"
        ).fetchone()
        if collate != "C":
            ref = _reference_in_locale(ref, "C", ctype)
    scur, rcur = sec.cursor(), ref.cursor()

    for stmt in _read(setup_path):
        _run(rcur, stmt, False)
        got = _run(scur, stmt, False)
        if got[0] == "err" and not stmt.upper().startswith("DROP"):
            print(f"SETUP FAILED (secantus): {stmt}\n  -> {got[1]}")

    corpus = _read(corpus_path)
    diffs = 0
    checks = 0
    recorded: list[list] = []
    for line in corpus:
        sql, args = _split_params(line)
        # A parameterised line is compared once per BINDING MODE, so the report
        # names which one diverged; a plain line keeps the single comparison.
        runs = (
            [
                (
                    label,
                    _run_params(rcur, sql, args, types, prepare=p, binary=b),
                    _run_params(scur, sql, args, types, prepare=p, binary=b),
                )
                for label, p, b in PARAM_MODES
            ]
            if args is not None
            else [("", _run(rcur, sql, types), _run(scur, sql, types))]
        )
        for label, want, got in runs:
            checks += 1
            diffs += _report(sql, label, want, got, types=types, tags=tags)
            recorded.append([sql, label, want[0], want[1], want[3]])

    print(f"\n=== {diffs} divergences out of {checks} checks ({len(corpus)} corpus lines)")
    if record:
        # The reference's own answers, for a test that has no PostgreSQL to
        # ask (tests/test_rust_pg_builtin_coverage.py). `--types` is what
        # makes the type oids part of the record.
        version = ref.execute("SHOW server_version").fetchone()[0]
        # One check to a line, so a re-recording diffs statement by statement.
        lines = ",\n".join(json.dumps(check, ensure_ascii=False) for check in recorded)
        with open(record, "w", encoding="utf-8") as fh:
            fh.write(f'{{"reference": {json.dumps(version)}, "checks": [\n{lines}\n]}}\n')
        print(f"recorded PostgreSQL {version}'s {len(recorded)} answers in {record}")
    sec.close()
    ref.close()
    srv.stop()
    if store is not None:
        store.close()
        shutil.rmtree(store_dir, ignore_errors=True)
        shutil.rmtree(store_dir, ignore_errors=True)
    return 1 if diffs else 0


def _report(sql: str, label: str, want: tuple, got: tuple, *, types: bool, tags: bool) -> int:
    """Print one comparison if it diverged; return 1 when it did."""
    rowdiff = (want[0], want[1]) != (got[0], got[1])
    both_ok = want[0] == got[0] == "ok"
    tagdiff = tags and both_ok and want[2] != got[2]

    # A USER type's oid (>= 16384, a table rowtype, an enum, a composite) is
    # assigned independently by each server, so two such oids are the same
    # KIND of answer; only a builtin oid is compared literally.
    def _norm_types(ts):
        if ts is None:
            return None
        return tuple("user" if isinstance(t, int) and t >= 16384 else t for t in ts)

    typediff = types and both_ok and _norm_types(want[3]) != _norm_types(got[3])
    if not (rowdiff or tagdiff or typediff):
        return 0
    kind = (
        "ERRDIFF"
        if want[0] == got[0] == "err"
        else "SHOULD-ERROR"
        if want[0] == "err"
        else "SPURIOUS-ERROR"
        if got[0] == "err"
        else "VALUE"
        if rowdiff
        else "TYPE"
        if typediff
        else "TAG"
    )
    where = f" [{label}]" if label else ""
    print(f"--- {kind}{where}\n  SQL: {sql}\n   PG: {want[1]}\n  SEC: {got[1]}")
    if typediff:
        print(f"  PGTYPES: {want[3]}\n SECTYPES: {got[3]}")
    if tagdiff:
        print(f"  PGTAG: {want[2]}\n SECTAG: {got[2]}")
    return 1


if __name__ == "__main__":
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    if len(args) != 2:
        print(__doc__)
        sys.exit(2)
    # The Rust `secantusd-pg` by default: the Python PG server is deprecated,
    # and a corpus run by hand that silently measured it was a trap.
    server = "python" if "--server=python" in sys.argv or "--python" in sys.argv else "rust"
    record = next((a.split("=", 1)[1] for a in sys.argv if a.startswith("--record=")), None)
    sys.exit(
        main(
            args[0],
            args[1],
            types="--types" in sys.argv,
            tags="--tag" in sys.argv,
            server=server,
            record=record,
        )
    )
