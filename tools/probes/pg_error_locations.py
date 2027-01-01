"""Record where PostgreSQL raises each error and notice the corpora reach.

Every ErrorResponse and NoticeResponse of PostgreSQL names the C file, line
and function that raised it (fields F, L and R), and clients read them: pgjdbc
knows a stale plan by its routine, feathers-knex knows a PostgreSQL error by
having one at all. ``secantus-pgwire/src/source_locations.tsv`` is what this
prints.

    python tools/probes/pg_error_locations.py "host=127.0.0.1 port=5499 user=postgres" \
        > crates/secantus-pgwire/src/source_locations.tsv

Run it on a PRIVATE 15 cluster: it creates and drops databases and roles.
"""

import collections
import re
import sys
import threading
from pathlib import Path

import psycopg

CORPORA = Path(__file__).parent / "pg_corpora"


def template(message: str) -> str:
    """The message without the names in it; ``source_location.rs`` has the same."""
    message = re.sub(r'"[^"]*"', "%", message)
    message = re.sub(r"'[^']*'", "%", message)
    message = re.sub(r"[0-9]+", "#", message)
    for kind in ("function", "column", "operator", "procedure", "aggregate", "type"):
        for end in ("does not exist", "already exists", "is not unique"):
            if message.startswith(f"{kind} ") and message.endswith(f" {end}"):
                return f"{kind} % {end}"
    for head in ("operator does not exist: ", "operator is not unique: "):
        if message.startswith(head):
            return f"{head}%"
    for head in ("permission denied for ", "must be owner of "):
        if message.startswith(head) and message.count(" ", len(head)):
            return f"{head}{message[len(head) :].split(' ')[0]} %"
    for head in ("value for domain ", "domain "):
        if message.startswith(head) and message.count(" ", len(head)):
            return f"{head}% {message[len(head) :].split(' ', 1)[1]}"
    return message


def main(dsn: str) -> None:
    seen: dict[tuple, collections.Counter] = collections.defaultdict(collections.Counter)

    def record(d: psycopg.errors.Diagnostic) -> None:
        message = d.message_primary or ""
        # A RAISE has its own text; the code alone says where it is.
        if d.source_file and "\n" not in message and d.source_function != "exec_stmt_raise":
            key = (d.sqlstate, "P" if d.statement_position else "-", template(message))
            place = (Path(d.source_file).name, d.source_line, d.source_function)
            seen[key][place] += 1

    def connect(database: str) -> psycopg.Connection:
        c = psycopg.connect(f"{dsn} dbname={database}", autocommit=True)
        c.add_notice_handler(record)
        return c

    for corpus in sorted(CORPORA.glob("*.sql")):
        if corpus.name.endswith(".setup.sql"):
            continue
        with connect("postgres") as admin:
            admin.execute("drop database if exists error_locations with (force)")
            admin.execute("create database error_locations")
        c = connect("error_locations")
        for path in (corpus.with_suffix(".setup.sql"), corpus):
            for line in path.read_text().splitlines() if path.exists() else ():
                line = line.strip()
                if not line or line.startswith(("#", "--")) or line.lower().startswith("copy"):
                    continue
                if c.closed:
                    c = connect("error_locations")
                try:
                    c.execute(line.encode(), prepare=False)
                except psycopg.Error as e:
                    if e.diag.sqlstate:
                        record(e.diag)
        c.close()
    two_sessions(connect, record)
    for (code, position, message), places in sorted(seen.items()):
        (file, line, routine), _ = places.most_common(1)[0]
        print(code, position, message, file, line, routine, sep="\t")


def two_sessions(connect, record) -> None:
    """The errors one session cannot meet alone."""

    def run(c: psycopg.Connection, *statements: str) -> None:
        for statement in statements:
            try:
                c.execute(statement)
            except psycopg.Error as e:
                record(e.diag)

    a, b = connect("postgres"), connect("postgres")
    run(a, "create table loc (id int primary key, n int)", "insert into loc values (1, 1), (2, 2)")
    for level in ("repeatable read", "serializable"):
        for write in ("update loc set n = 3 where id = 1", "delete from loc where id = 2"):
            run(b, f"begin isolation level {level}", "select * from loc")
            run(a, "begin", write, "insert into loc values (2, 2) on conflict do nothing", "commit")
            run(b, write, "rollback")
    run(a, "begin isolation level serializable", "select sum(n) from loc")
    run(b, "begin isolation level serializable", "select sum(n) from loc")
    run(a, "insert into loc values (3, 1)")
    run(b, "insert into loc values (4, 1)", "commit")
    run(a, "commit", "begin", "select * from loc for update")
    run(b, "select * from loc for update nowait", "set lock_timeout = '100ms'")
    run(b, "update loc set n = 1", "reset lock_timeout")
    run(b, "begin", "lock table loc nowait", "rollback")
    run(
        a,
        "rollback",
        "insert into loc values (3, 1) on conflict do nothing",
        "begin",
        "update loc set n = 5 where id = 1",
    )
    run(b, "begin", "update loc set n = 5 where id = 3")
    waiting = threading.Thread(target=run, args=(a, "update loc set n = 6 where id = 3"))
    waiting.start()
    run(b, "update loc set n = 6 where id = 1", "rollback")
    waiting.join()
    run(a, "rollback", "drop table loc")


if __name__ == "__main__":
    main(sys.argv[1])
