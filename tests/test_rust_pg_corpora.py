"""The Rust PostgreSQL server against PostgreSQL's recorded answers to every
differential corpus.

`tools/probes/pg_corpora/` holds the corpora `pg_differential.py` runs
against `secantusd-pg` and a live PostgreSQL. Until 2026-10-21 that comparison
ran only on a developer's box: CI ran one corpus (`builtin_coverage`, which
has its own test), so a change that broke what any of the others pinned --
`pg_get_viewdef` text, pgcrypto, FDWs, event triggers, rules, jsonpath,
`to_char` -- passed CI. PostgreSQL's answers are now recorded beside the
corpora, in `pg_corpora/expected/`, and this test holds the server to them
where there is no PostgreSQL to ask.

Each corpus runs on a server of its own, so corpora cannot see each other's
objects (the reason the live sweep must run serially does not apply here).

A check whose answer PostgreSQL itself does not repeat -- the clock, the
process, the time zone rules in force today, or a difference between two
recordings -- is marked volatile in its
record and compared on status and column types only. Every other check is
compared exactly. A divergence the server has today is listed in
`KNOWN_DIVERGENCES` with the backlog item that owns it, and the test fails
both on a divergence that is not listed and on a listed one that has gone, so
the list cannot go stale in either direction.

To re-record (both PostgreSQL 14 and 15 references; record on FRESH clusters,
twice -- see `tools/probes/pg_corpora_expect.py`)::

    python tools/probes/pg_corpora_sweep.py --record /tmp/rec1
    python tools/probes/pg_corpora_sweep.py --record /tmp/rec2   # new clusters
    python tools/probes/pg_corpora_expect.py /tmp/rec1 /tmp/rec2

Skipped unless `secantusd-pg` has been built; CI's `pg-oracle` lane builds it
and names this file.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path

import pytest

from tests.server_pipes import drain, watch_server

psycopg = pytest.importorskip("psycopg")

REPO = Path(__file__).resolve().parents[1]
BINARY = (
    REPO
    / "crates"
    / "secantus-pg"
    / "target"
    / "debug"
    / ("secantusd-pg.exe" if sys.platform == "win32" else "secantusd-pg")
)
CORPORA = REPO / "tools" / "probes" / "pg_corpora"
EXPECTED = CORPORA / "expected"

if str(REPO) not in sys.path:
    sys.path.insert(0, str(REPO))

#: Corpora held to PostgreSQL elsewhere, by name, with where.
PINNED_ELSEWHERE = {
    "builtin_coverage": "tests/test_rust_pg_builtin_coverage.py, its own record",
}

#: {corpus: {"<sql> [<binding mode>]": "<backlog item>: what differs"}}.
#: Every entry is a divergence secantusd-pg has TODAY, owned by an open item in
#: tasks/backlog-rust-postgres.md. Fix one and its entry must go.
KNOWN_DIVERGENCES: dict[str, dict[str, str]] = {}

#: {corpus: {"<setup statement>": (why, "<SQLSTATE>: <message>")}}. A setup
#: statement that errors fails its corpus's test unless it is listed here with
#: the error it gives, and a listed one that no longer gives that error fails
#: it too. Each entry either names the open RP-nnn that owns a failure
#: PostgreSQL does not have, or says how it was measured that PostgreSQL fails
#: the statement the same way -- in which case the recorded checks were made
#: without it, and fixing the setup means re-recording the corpus.
_MEASURED = (
    "PostgreSQL 14.13 and 15.19 give the same error (fresh private clusters, "
    "this setup file run as this test runs it, 2026-11-07)"
)
_ONE_LINE = (
    "a corpus line is one statement (`pg_differential._read`), so this "
    "multi-line INSERT is four statements, each a syntax error; " + _MEASURED
)
SETUP_ERRORS: dict[str, dict[str, tuple[str, str]]] = {
    "hash_partitions": {
        "INSERT INTO hp_m SELECT g * 1000000007, 'x' || g, date '2020-01-01' + g, "
        "('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a' || lpad(g::text, 2, '0'))::uuid "
        "FROM generate_series(1, 30) g": (
            "int4 * int4 overflows from g = 3; " + _MEASURED,
            "22003: integer out of range",
        ),
    },
    "numeric_index": {
        "INSERT INTO ni15 VALUES (41, 1.5), (42, 1.50), (43, 'NaN'), (44, NULL), (45, -3),": (
            _ONE_LINE,
            "42601: syntax error at end of input",
        ),
        "  (46, 1.2345678901234567890123456789012345), "
        "(47, 123456789012345678901234567890123456789),": (
            _ONE_LINE,
            '42601: syntax error at or near "46"',
        ),
        "  (48, 5.0000000000000000000000000000000000000000), "
        "(49, -123456789012345678901234567890123456789),": (
            _ONE_LINE,
            '42601: syntax error at or near "48"',
        ),
        "  (50, 'Infinity'), (51, '-Infinity');": (
            _ONE_LINE,
            '42601: syntax error at or near "50"',
        ),
    },
}

#: {corpus: {"<sql> [<binding mode>]": (why, [another payload PostgreSQL gives])}}.
#: The records were made on macOS; a few answers come from the platform's libm,
#: which PostgreSQL calls as this server does, so PostgreSQL itself answers
#: differently on the Linux CI runner. Each entry names the other platform's
#: answer, so the check still compares every value rather than going volatile.
PLATFORM_ANSWERS: dict[str, dict[str, tuple[str, list]]] = {
    "math_string_funcs": {
        "SELECT sinh(0), cosh(0), tanh(0), asinh(0), acosh(1), atanh(0), atan2(1, 1), cot(1)": (
            # Both compute cot as 1.0 / tan(x). glibc's tan(1) is the correctly
            # rounded 1.5574077246549023; Apple's is one ulp below it.
            "cot(1): glibc 0.6420926159343306, macOS libm 0.6420926159343308",
            [
                [
                    [
                        ["num", "0"],
                        ["num", "1"],
                        ["num", "0"],
                        ["num", "0"],
                        ["num", "0"],
                        ["num", "0"],
                        ["num", "0.7853981633974483"],
                        ["num", "0.6420926159343306"],
                    ]
                ]
            ],
        ),
    },
}


def _corpora() -> list[str]:
    return sorted(
        p.name[: -len(".sql")]
        for p in CORPORA.glob("*.sql")
        if not p.name.endswith(".setup.sql") and p.name[: -len(".sql")] not in PINNED_ELSEWHERE
    )


def pd_read(path: Path) -> list[str]:
    """A corpus file's statements, as `pg_differential` reads them."""
    from tools.probes import pg_differential as pd

    return pd._read(str(path))


def _key(sql: str, label: str) -> str:
    return f"{sql} [{label}]" if label else sql


def _types(oids: list) -> list:
    """A user type's oid is each server's own; a built-in's is compared."""
    return ["user" if isinstance(o, int) and o >= 16384 else o for o in oids]


@pytest.fixture
def connection(tmp_path: Path) -> Iterator[psycopg.Connection]:
    """A connection to a `secantusd-pg` over a store of its own."""
    if not BINARY.exists():
        pytest.skip(f"{BINARY.relative_to(REPO)} not built (cargo build in crates/secantus-pg)")
    proc = subprocess.Popen(
        # It connects as `probe`, a role nobody creates, as the probe does.
        [str(BINARY), str(tmp_path / "home"), "127.0.0.1:0", "--trust-unknown-users"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        # The records are the reference clusters' answers, whose `initdb`
        # oids from 12341 up (the collations it imported from its host, and
        # every object made after them) are those hosts'. The store is
        # numbered as theirs were, so the records hold on any host
        # (RP-1546).
        env={**os.environ, "SECANTUS_PG_REFERENCE_INITDB": "1"},
    )
    watch_server(proc, str(tmp_path / "home"))
    try:
        line = proc.stdout.readline() if proc.stdout else ""
        match = re.search(r"listening on \S+:(\d+)", line)
        assert match, f"secantusd-pg did not start: {line!r}"
        drain(proc)
        with psycopg.connect(
            f"host=127.0.0.1 port={match.group(1)} dbname=postgres user=probe",
            autocommit=True,
            connect_timeout=10,
        ) as conn:
            yield conn
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    # WiredTiger preallocates a 128 MB log file per store, which Linux really
    # allocates; pytest keeps every tmp_path to the end of the session, so one
    # store per corpus filled a CI runner's disk.
    shutil.rmtree(tmp_path / "home")


def test_every_corpus_has_a_record() -> None:
    """A corpus with no record is checked by nothing here."""
    unrecorded = [name for name in _corpora() if not (EXPECTED / f"{name}.json").exists()]
    assert not unrecorded, "record these corpora (see this file's docstring): " + ", ".join(
        unrecorded
    )
    orphans = sorted({p.stem for p in EXPECTED.glob("*.json")} - set(_corpora()))
    assert not orphans, "records with no corpus: " + ", ".join(orphans)
    assert len(_corpora()) >= 300


def test_known_divergences_name_an_open_backlog_item() -> None:
    backlog = (REPO / "tasks" / "backlog-rust-postgres.md").read_text(encoding="utf-8")
    open_ids = set(re.findall(r"Backlog-ID: (RP-\d+)", backlog))
    for corpus, entries in KNOWN_DIVERGENCES.items():
        assert (CORPORA / f"{corpus}.sql").exists(), f"no corpus {corpus}"
        for key, why in entries.items():
            item = why.split(":", 1)[0]
            assert item in open_ids, f"{corpus}: {key!r} names {item}, not an open RP item"


def test_setup_errors_are_measured_or_owned() -> None:
    """A listed setup failure says PostgreSQL fails it too, or names its open item."""
    backlog = (REPO / "tasks" / "backlog-rust-postgres.md").read_text(encoding="utf-8")
    open_ids = set(re.findall(r"Backlog-ID: (RP-\d+)", backlog))
    for corpus, entries in SETUP_ERRORS.items():
        setup = pd_read(CORPORA / f"{corpus}.setup.sql")
        for statement, (why, _error) in entries.items():
            assert statement in setup, f"{corpus}: {statement!r} is not in its setup file"
            items = set(re.findall(r"RP-\d+", why))
            assert items <= open_ids, f"{corpus}: {statement!r} names {items - open_ids}"
            assert items or _MEASURED in why, f"{corpus}: {statement!r} says neither"


# Twice the suite's 600 s deadline. `psql_describe` takes 268 s on a debug
# build (2026-10-21), 263 of them in one catalog query that RP-077 owns; a CI
# runner slower than that laptop would otherwise hit the deadline on a known
# cause. When RP-077 is fixed this can go.
@pytest.mark.timeout(1200)
@pytest.mark.parametrize("corpus", _corpora())
def test_corpus_answers_as_postgresql_does(corpus: str, connection: psycopg.Connection) -> None:
    from tools.probes import pg_differential as pd

    record_path = EXPECTED / f"{corpus}.json"
    if not record_path.exists():
        pytest.fail(f"{corpus} has no record; see test_every_corpus_has_a_record")
    record = json.loads(record_path.read_text(encoding="utf-8"))
    volatile = record["volatile"]
    checks = record["checks"]

    cur = connection.cursor()
    # A setup statement that fails is not the corpus's subject: its failure
    # showed up only later, as a wrong answer to some check, and the check
    # was blamed (sqlalchemy_catalog on 2026-11-07). It fails here, by name,
    # unless SETUP_ERRORS lists it.
    allowed = SETUP_ERRORS.get(corpus, {})
    failed: list[str] = []
    still: set[str] = set()
    for statement in pd._read(str(CORPORA / f"{corpus}.setup.sql")):
        got = pd._run(cur, statement, False)
        if got[0] != "err":
            continue
        if statement in allowed and got[1] == allowed[statement][1]:
            still.add(statement)
            continue
        failed.append(f"{statement}\n   secantusd-pg: {got[1]}")
    assert not failed, f"{len(failed)} setup statement(s) of {corpus} failed:\n" + "\n".join(failed)
    stale = sorted(set(allowed) - still)
    assert not stale, (
        "these SETUP_ERRORS no longer fail as listed; remove them (and close or update "
        "their backlog items):\n  " + "\n  ".join(stale)
    )

    runs: list[tuple[str, str, tuple]] = []
    for line in pd._read(str(CORPORA / f"{corpus}.sql")):
        sql, args = pd._split_params(line)
        if args is None:
            runs.append((sql, "", pd._run(cur, sql, True)))
        else:
            for label, prepare, binary in pd.PARAM_MODES:
                got = pd._run_params(cur, sql, args, True, prepare=prepare, binary=binary)
                runs.append((sql, label, got))
    assert [(s, label) for s, label, _ in runs] == [(c[0], c[1]) for c in checks], (
        f"{corpus}.sql and its record are not the same statements: re-record it"
    )

    known = KNOWN_DIVERGENCES.get(corpus, {})
    wrong: list[str] = []
    seen: set[str] = set()
    for i, ((sql, label, got), (_, _, kind, payload, oids)) in enumerate(
        zip(runs, checks, strict=True)
    ):
        # Through JSON, as the record went: tuples become lists.
        got_payload = json.loads(json.dumps(got[1]))
        if str(i) in volatile:
            # Status, and the error's SQLSTATE or the column types.
            want = (kind, payload.split(":")[0] if kind == "err" else _types(oids))
            have = (got[0], got_payload.split(":")[0] if got[0] == "err" else _types(got[3]))
        else:
            want = (kind, payload, _types(oids))
            have = (got[0], got_payload, _types(got[3]))
        key = _key(sql, label)
        if want == have:
            continue
        platform = PLATFORM_ANSWERS.get(corpus, {}).get(key)
        if platform and kind == got[0] == "ok" and got_payload in platform[1]:
            continue
        if key in known:
            seen.add(key)
            continue
        wrong.append(
            f"{key}\n   PostgreSQL: {kind} {payload} {oids}\n   secantusd-pg: {got[0]} "
            f"{got_payload} {got[3]}"
        )
    gone = sorted(set(known) - seen)
    assert not wrong, f"{len(wrong)} of {len(checks)} differ:\n" + "\n".join(wrong)
    assert not gone, (
        "these KNOWN_DIVERGENCES now match PostgreSQL; remove them (and close or update "
        "their backlog items):\n  " + "\n  ".join(gone)
    )
