#!/usr/bin/env python
"""Record PostgreSQL 15's answers to a file of statements, for a Rust test.

The files are ``crates/secantus-pg/tests/recorded_answers/*.sql``, which
``crates/secantus-pg/tests/recorded_answers.rs`` runs against the server. One
statement stands on a line, with what PostgreSQL answered below it:

    select a, b from t order by 1;
    --: a int4, b bpchar(7)
    --| 1 | x
    --| 2 | ~
    select c from t;
    --! 42703 column "c" does not exist

``--:`` holds the columns' names and types as the prepared statement is
described, with the type modifier where there is one; ``--|`` a row as text,
NULL as ``~``; ``--!`` an error's SQLSTATE and message. Any other comment, and
an empty line, stays as it is.

Write or edit the statements, then

    python tools/probes/pg_record_answers.py --reference "host=127.0.0.1 port=5415 user=postgres" \\
        crates/secantus-pg/tests/recorded_answers/*.sql

rewrites each file's answers. Each file runs in a database of its own, made
for it and dropped after it. ``--check DSN`` writes nothing, and prints where
another server's answers differ from the file's.
"""

from __future__ import annotations

import argparse
import sys

import psycopg
from psycopg import pq

ANSWER = ("--:", "--|", "--!")


def answer(conn: psycopg.Connection, sql: str, types: dict[int, str]) -> list[str]:
    """What a server answers to ``sql``, as the lines of a file."""
    pg = conn.pgconn
    query = sql.rstrip().rstrip(";").encode()
    lines = []
    if pg.prepare(b"", query).status == pq.ExecStatus.COMMAND_OK:
        described = pg.describe_prepared(b"")
        columns = []
        for i in range(described.nfields):
            oid, modifier = described.ftype(i), described.fmod(i)
            if oid not in types:
                row = pg.exec_(f"select typname from pg_type where oid = {oid}".encode())
                # None inside a failed transaction, where nothing was described.
                types[oid] = (row.get_value(0, 0) or b"").decode()
            length = f"({modifier})" if modifier >= 0 else ""
            columns.append(f"{described.fname(i).decode()} {types[oid]}{length}")
        if columns:
            lines.append("--: " + ", ".join(columns))
    result = pg.exec_(query)
    if result.status == pq.ExecStatus.FATAL_ERROR:
        state = result.error_field(pq.DiagnosticField.SQLSTATE).decode()
        message = result.error_field(pq.DiagnosticField.MESSAGE_PRIMARY).decode()
        return [f"--! {state} {message}"]
    for r in range(result.ntuples):
        values = (result.get_value(r, c) for c in range(result.nfields))
        lines.append("--| " + " | ".join("~" if v is None else v.decode() for v in values))
    return lines


def run(path: str, dsn: str) -> list[str]:
    """The file's lines with ``dsn``'s answers in them."""
    with open(path) as f:
        source = [line.rstrip("\n") for line in f if not line.startswith(ANSWER)]
    name = "recorded_answers"
    with psycopg.connect(dsn, autocommit=True) as admin:
        admin.execute(f"drop database if exists {name}")
        admin.execute(f"create database {name}")
        try:
            out = []
            types: dict[int, str] = {}
            with psycopg.connect(dsn, dbname=name, autocommit=True) as conn:
                for line in source:
                    out.append(line)
                    if line.strip() and not line.startswith("--"):
                        out += answer(conn, line, types)
            return out
        finally:
            admin.execute(f"drop database {name}")


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    parser.add_argument("files", nargs="+")
    parser.add_argument("--reference", default="host=127.0.0.1 port=5415 user=postgres")
    parser.add_argument("--check", metavar="DSN", help="a server to compare with the files")
    args = parser.parse_args()
    differ = 0
    for path in args.files:
        lines = run(path, args.check or args.reference)
        if not args.check:
            with open(path, "w") as f:
                f.write("\n".join(lines) + "\n")
            continue
        with open(path) as f:
            want = f.read().splitlines()
        differ += compare(path, want, lines)
    return min(differ, 100)


def blocks(lines: list[str]) -> list[tuple[str, list[str]]]:
    """Each statement with its answer; rows no ORDER BY fixes are sorted."""
    out: list[tuple[str, list[str]]] = []
    for line in lines:
        if line.startswith(ANSWER):
            out[-1][1].append(line)
        elif line.strip() and not line.startswith("--"):
            out.append((line, []))
    return [(s, a if "order by" in s.lower() else sorted(a)) for s, a in out]


def compare(path: str, want: list[str], got: list[str]) -> int:
    differ = 0
    for (sql, a), (_, b) in zip(blocks(want), blocks(got), strict=True):
        if a != b:
            differ += 1
            print(f"{path}: {sql}")
            print("   file  ", "\n          ".join(a) or "(no columns)")
            print("   server", "\n          ".join(b) or "(no columns)")
    return differ


if __name__ == "__main__":
    sys.exit(main())
