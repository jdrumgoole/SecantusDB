"""Dump the cumulative statistics PostgreSQL 15's ``initdb`` leaves (RP-1142).

``initdb`` runs its post-bootstrap steps in a single-user backend, and that
backend writes ``pg_stat/pgstat.stat`` as it exits, so a fresh cluster's
first start already reads counts no session of its own made: the scans,
tuples and blocks of ``initdb``'s own work, under database 0 for a shared
catalog and database 1 (``template1``) for every other relation, plus the
VACUUM FREEZE and ANALYZE it ends with.

This tool makes its OWN cluster -- never point it at a shared reference
server -- and reads it with ``track_counts = off``, so no reading session
adds a scan of its own to a relation's count. A database's transaction and
session counts are kept even then, so each database is read from a session
connected to another one, on a start of its own from ``initdb``'s file:

    python tools/probes/pg15_initdb_stats_dump.py \
        /opt/homebrew/opt/postgresql@15/bin .scratch/initdb-stats

Writes ``crates/secantus-pg/src/pg15_initdb_stats.txt``, which the server
compiles in and seeds a new store's statistics from:

* ``rel <db> <oid> <17 counts> <4 flags>`` -- one line per relation with any
  count: numscans, tuples returned, fetched, inserted, updated, deleted, HOT
  updated, live, dead, changed since analyze, inserted since vacuum, blocks
  fetched, blocks hit, vacuum, autovacuum, analyze and autoanalyze counts;
  then 1 or 0 for whether each of last vacuum, autovacuum, analyze and
  autoanalyze has a time (the time is ``initdb``'s, which the server takes
  as the store's creation).
* ``db <oid> <14 counts> <3 times>`` -- one line per database with any
  count: commits, rollbacks, blocks fetched, blocks hit, tuples returned,
  fetched, inserted, updated, deleted, deadlocks, sessions, abandoned,
  fatal and killed; then session, active and idle-in-transaction time in
  milliseconds.
"""

from __future__ import annotations

import pathlib
import shutil
import socket
import subprocess
import sys

import psycopg

ROOT = pathlib.Path(__file__).resolve().parents[2]
OUT = ROOT / "crates/secantus-pg/src/pg15_initdb_stats.txt"

REL_COUNTS = [
    "pg_stat_get_numscans",
    "pg_stat_get_tuples_returned",
    "pg_stat_get_tuples_fetched",
    "pg_stat_get_tuples_inserted",
    "pg_stat_get_tuples_updated",
    "pg_stat_get_tuples_deleted",
    "pg_stat_get_tuples_hot_updated",
    "pg_stat_get_live_tuples",
    "pg_stat_get_dead_tuples",
    "pg_stat_get_mod_since_analyze",
    "pg_stat_get_ins_since_vacuum",
    "pg_stat_get_blocks_fetched",
    "pg_stat_get_blocks_hit",
    "pg_stat_get_vacuum_count",
    "pg_stat_get_autovacuum_count",
    "pg_stat_get_analyze_count",
    "pg_stat_get_autoanalyze_count",
]
REL_TIMES = [
    "pg_stat_get_last_vacuum_time",
    "pg_stat_get_last_autovacuum_time",
    "pg_stat_get_last_analyze_time",
    "pg_stat_get_last_autoanalyze_time",
]
DB_COUNTS = [
    "pg_stat_get_db_xact_commit",
    "pg_stat_get_db_xact_rollback",
    "pg_stat_get_db_blocks_fetched",
    "pg_stat_get_db_blocks_hit",
    "pg_stat_get_db_tuples_returned",
    "pg_stat_get_db_tuples_fetched",
    "pg_stat_get_db_tuples_inserted",
    "pg_stat_get_db_tuples_updated",
    "pg_stat_get_db_tuples_deleted",
    "pg_stat_get_db_deadlocks",
    "pg_stat_get_db_sessions",
    "pg_stat_get_db_sessions_abandoned",
    "pg_stat_get_db_sessions_fatal",
    "pg_stat_get_db_sessions_killed",
]
DB_TIMES = [
    "pg_stat_get_db_session_time",
    "pg_stat_get_db_active_time",
    "pg_stat_get_db_idle_in_transaction_time",
]


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class Cluster:
    def __init__(self, bindir: pathlib.Path, data: pathlib.Path) -> None:
        self.bindir = bindir
        self.data = data
        self.port = _free_port()

    def start(self) -> None:
        opts = f"-k '' -p {self.port} -c listen_addresses=127.0.0.1 -c track_counts=off"
        subprocess.run(
            [
                str(self.bindir / "pg_ctl"),
                "-D",
                str(self.data),
                "-o",
                opts,
                "-l",
                str(self.data.parent / "server.log"),
                "-w",
                "start",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
        )

    def stop(self) -> None:
        subprocess.run(
            [str(self.bindir / "pg_ctl"), "-D", str(self.data), "-m", "fast", "-w", "stop"],
            check=True,
            stdout=subprocess.DEVNULL,
        )

    def connect(self, db: str) -> psycopg.Connection:
        return psycopg.connect(
            f"host=127.0.0.1 port={self.port} user=postgres dbname={db}", autocommit=True
        )


def _rels(conn: psycopg.Connection, db_oid: int) -> list[str]:
    cols = ", ".join(f"{f}(c.oid)" for f in REL_COUNTS)
    times = ", ".join(f"({f}(c.oid) is not null)::int" for f in REL_TIMES)
    rows = conn.execute(
        f"select c.relisshared, c.oid::int8, {cols}, {times} from pg_class c order by c.oid"
    ).fetchall()
    out = []
    for shared, oid, *vals in rows:
        if not any(vals):
            continue
        out.append(" ".join(["rel", "0" if shared else str(db_oid), str(oid), *map(str, vals)]))
    return out


def _db(conn: psycopg.Connection, oid: int) -> str | None:
    cols = ", ".join(f"{f}({oid})" for f in DB_COUNTS + DB_TIMES)
    vals = conn.execute(f"select {cols}").fetchone()
    assert vals is not None
    if not any(vals):
        return None
    counts = [str(int(v or 0)) for v in vals[: len(DB_COUNTS)]]
    times = [repr(float(v or 0)) for v in vals[len(DB_COUNTS) :]]
    return " ".join(["db", str(oid), *counts, *times])


def main(bindir: str, scratch: str) -> None:
    bin_path = pathlib.Path(bindir)
    work = pathlib.Path(scratch).resolve()
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)
    data = work / "data"
    subprocess.run(
        [
            str(bin_path / "initdb"),
            "-D",
            str(data),
            "-U",
            "postgres",
            "--locale=C.UTF-8",
            "-E",
            "UTF8",
        ],
        check=True,
        stdout=subprocess.DEVNULL,
    )
    version = subprocess.run(
        [str(bin_path / "postgres"), "--version"], check=True, capture_output=True, text=True
    ).stdout.strip()
    statsfile = data / "pg_stat" / "pgstat.stat"
    saved = work / "initdb-pgstat.stat"
    shutil.copy(statsfile, saved)
    cluster = Cluster(bin_path, data)

    # Each database's own counts, read from a session in another one, on a
    # start from initdb's file each time.
    dbs: dict[int, str | None] = {}
    lines: list[str] = []
    for reader, oid_list in (("postgres", [0, 1, 4]), ("template1", [5])):
        shutil.copy(saved, statsfile)
        cluster.start()
        try:
            with cluster.connect(reader) as conn:
                for oid in oid_list:
                    dbs[oid] = _db(conn, oid)
                if reader == "postgres":
                    pg_rels = _rels(conn, 5)
                else:
                    t1_rels = _rels(conn, 1)
        finally:
            cluster.stop()
    # The postgres database's relations hold no entry of their own: every
    # count it reads is a shared catalog's, which template1's reading has too.
    own = [r for r in pg_rels if not r.startswith("rel 0 ")]
    if own:
        sys.exit(f"the postgres database holds counts of its own: {own[:3]}")
    shared_pg = sorted(r for r in pg_rels if r.startswith("rel 0 "))
    shared_t1 = sorted(r for r in t1_rels if r.startswith("rel 0 "))
    if shared_pg != shared_t1:
        sys.exit("the shared catalogs read differently from the two databases")
    lines.extend(t1_rels)
    lines.extend(d for _, d in sorted(dbs.items()) if d is not None)
    header = [
        f"# The statistics initdb leaves, from {version} (RP-1142):",
        "# tools/probes/pg15_initdb_stats_dump.py. See that tool for the fields.",
    ]
    OUT.write_text("\n".join(header + lines) + "\n")
    print(f"{OUT}: {len(lines)} lines")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
