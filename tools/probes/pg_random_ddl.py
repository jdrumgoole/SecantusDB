#!/usr/bin/env python
"""Random DDL in transactions, by several sessions, against ``secantusd-pg``
and PostgreSQL 15.

Each run is a seeded sequence of steps -- CREATE, ALTER and DROP of tables,
indexes, constraints, columns, views and sequences, renames, writes, savepoints
and their rollbacks, BEGIN, COMMIT and ROLLBACK -- made by three sessions in
turn, the same on both servers. After every step the session that made it (and,
where its transaction is over, another one) is asked what it sees: the
relations, columns, indexes and constraints of the catalogs, the rows, the plan
an indexed read takes, and whether a duplicate key is refused. Anything a
server keeps about the catalog past the change that made it wrong shows as a
difference.

    python tools/probes/pg_random_ddl.py --server "host=127.0.0.1 port=5700 user=postgres" \\
        --reference "host=127.0.0.1 port=5415 user=postgres" --seed 1 --count 200

A step that would wait for a lock is ended by ``lock_timeout`` on both. A
failing sequence is cut down by leaving steps out. The exit status is the
number of sequences that differ, capped at 100.
"""

from __future__ import annotations

import argparse
import os
import random
import sys
import time

import psycopg

NAMES = ["t", "u", "w"]
LOOK = {
    "relations": "select c.relname, c.relkind, c.relhasindex, c.relpersistence from pg_class c"
    " where c.relnamespace = 'public'::regnamespace order by 1",
    "columns": "select c.relname, a.attname, a.atttypid::regtype::text, a.attnotnull, a.atthasdef"
    " from pg_attribute a join pg_class c on c.oid = a.attrelid where c.relkind in ('r', 'v')"
    " and c.relnamespace = 'public'::regnamespace and a.attnum > 0 and not a.attisdropped"
    " order by 1, a.attnum",
    "indexes": "select tablename, indexname, indexdef from pg_indexes where schemaname = 'public'"
    " order by 1, 2",
    "pg_index": "select i.indrelid::regclass::text, i.indexrelid::regclass::text, i.indisunique,"
    " i.indisprimary, i.indisvalid, i.indkey::text from pg_index i join pg_class c"
    " on c.oid = i.indexrelid where c.relnamespace = 'public'::regnamespace order by 1, 2",
    "constraints": "select conrelid::regclass::text, conname, contype, pg_get_constraintdef(oid)"
    " from pg_constraint where connamespace = 'public'::regnamespace order by 1, 2",
}


def step(r, open_, marks):
    """One step of a session: its SQL. `open_`: it is in a transaction."""
    t, o = r.choice(NAMES), r.choice(NAMES)
    c = r.choice(["a", "b", "c"])
    i = r.choice(["i1", "i2", "t_a_key", f"{t}_{c}_idx"])
    if open_ and r.random() < 0.34:
        x = r.random()
        if x < 0.4 or not marks:
            return f"savepoint s{r.randint(1, 3)}"
        if x < 0.75:
            return f"rollback to {r.choice(marks)}"
        if x < 0.85:
            return f"release {r.choice(marks)}"
        return r.choice(["commit", "commit", "rollback"])
    if not open_ and r.random() < 0.45:
        return "begin"
    return r.choice(
        [
            f"create table {t} (id int primary key, a int, b text, c int default 7)",
            f"create table {t} (id int, a int unique, b text)",
            f"create table {t} as select g as id, g % 3 as a, 'x' || g as b, g as c"
            " from generate_series(1, 4) g",
            f"drop table {t}",
            f"drop table if exists {t} cascade",
            f"create index {i} on {t} ({c})",
            f"create index {i} on {t} ({c})",
            f"create unique index {i} on {t} ({c})",
            f"create unique index on {t} (id)",
            f"create index on {t} ({c})",
            f"create index {i} on {t} (lower(b)) where a > 0",
            f"drop index {i}",
            f"drop index if exists {i}",
            f"alter index {i} rename to {r.choice(['i1', 'i2', 'i3'])}",
            f"reindex table {t}",
            f"alter table {t} rename to {o}",
            f"alter table {t} rename column {c} to {r.choice(['a', 'b', 'd'])}",
            f"alter table {t} add column {r.choice(['c', 'd'])} int",
            f"alter table {t} drop column {c}",
            f"alter table {t} drop column {c} cascade",
            f"alter table {t} add primary key (id)",
            f"alter table {t} add constraint {t}_u unique ({c})",
            f"alter table {t} add constraint k check (id < 100)",
            f"alter table {t} drop constraint "
            + r.choice([t + "_pkey", t + "_u", t + "_a_key", "k"]),
            f"alter table {t} add foreign key (a) references {o} (id)",
            f"alter table {t} alter column a type bigint",
            f"alter table {t} alter column a set not null",
            f"alter table {t} alter column a drop not null",
            f"alter table {t} add constraint {t}_i primary key using index {i}",
            f"truncate {t}",
            f"create view v as select id, a from {t}",
            "drop view v",
            f"create sequence {r.choice(['sq', 'i1'])}",
            "drop sequence sq",
            f"insert into {t} (id, a) select g, g from generate_series({r.randint(1, 5)}, 6) g",
            f"insert into {t} (id, a) values ({r.randint(1, 9)}, {r.randint(1, 4)})",
            f"insert into {t} (id, a) values ({r.randint(1, 9)}, {r.randint(1, 4)}) "
            "on conflict do nothing",
            f"update {t} set a = a + {r.randint(1, 2)}",
            f"delete from {t} where id = {r.randint(1, 5)}",
        ]
    )


def sequence(seed, length):
    r = random.Random(seed)
    out, open_, marks = [], [False] * 3, [[], [], []]
    crowd = r.choice([1, 2, 3])
    for t in NAMES[: r.choice([1, 2, 3])]:
        out.append((0, f"create table {t} (id int primary key, a int, b text, c int default 7)"))
        out.append((0, f"insert into {t} select g, g, 'x' || g from generate_series(1, 3) g"))
        if r.random() < 0.5:
            out.append((0, f"create index {r.choice(['i1', 'i2', 't_a_key'])} on {t} (a)"))
    for _ in range(length):
        s = r.randrange(crowd)
        sql = step(r, open_[s], marks[s])
        word = sql.split()[0]
        if word == "begin":
            open_[s], marks[s] = True, []
        elif word == "commit" or sql == "rollback":
            open_[s] = False
        elif word == "savepoint":
            marks[s].append(sql.split()[1])
        elif word == "rollback":
            del marks[s][len(marks[s]) - marks[s][::-1].index(sql.split()[2]) :]
        elif word == "release":
            del marks[s][len(marks[s]) - 1 - marks[s][::-1].index(sql.split()[1]) :]
        out.append((s, sql))
    return out


class Side:
    def __init__(self, dsn, name):
        self.dsn, self.name = dsn, name
        self.admin(f"drop database if exists {name}")
        self.admin(f"create database {name}")
        self.open()

    def admin(self, sql):
        with psycopg.connect(self.dsn, autocommit=True, dbname="postgres") as c:
            c.execute(sql)

    def open(self):
        self.c = [psycopg.connect(self.dsn, autocommit=True, dbname=self.name) for _ in range(3)]
        for c in self.c:
            c.execute("set lock_timeout = '500ms'")
            c.execute("set statement_timeout = '30s'")
            c.execute("set enable_seqscan = off")
            c.execute("set enable_bitmapscan = off")
            c.execute("set client_min_messages = error")

    def reset(self):
        for c in self.c:
            c.execute("rollback")
        self.c[0].execute("drop table if exists t, u, w cascade")
        self.c[0].execute("drop view if exists v")
        self.c[0].execute("drop sequence if exists sq, i1")

    def step(self, s, sql):
        """Run a step. One that fails in a transaction is undone alone, as an
        interactive client does it, but for a commit."""
        word = sql.split()[0]
        if self.state(s) != "INTRANS" or word in ("savepoint", "rollback", "release", "commit"):
            return self.run(s, sql)
        self.run(s, "savepoint step")
        out = self.run(s, sql)
        if self.state(s) == "INERROR":
            self.run(s, "rollback to step")
        self.run(s, "release step")
        return out

    def run(self, s, sql):
        try:
            cur = self.c[s].execute(sql)
            return cur.fetchall() if cur.description else cur.statusmessage
        except psycopg.Error as e:
            if e.sqlstate is None:
                raise
            return f"{e.sqlstate} {e.diag.message_primary}"

    def state(self, s):
        return self.c[s].info.transaction_status.name

    def look(self, s, mark):
        """What session `s` sees, by what was asked. In a transaction each
        question runs under a savepoint of its own."""
        status = self.state(s)
        if status == "INERROR":
            return {}
        out = {}

        def ask(name, sql, write=False):
            inside = status == "INTRANS" and (write or name.startswith("rows"))
            if write and not inside:
                self.run(s, "begin")
            if inside:
                self.run(s, "savepoint looking")
            out[name] = self.run(s, sql)
            if inside:
                self.run(s, "rollback to looking")
                self.run(s, "release looking")
            elif write:
                self.run(s, "rollback")

        for name, sql in LOOK.items():
            ask(name, sql)
        for t in NAMES:
            ask(f"rows {t}", f"select * from {t} order by 1, 2")
            if isinstance(out[f"rows {t}"], str):
                continue
            ask(f"rows plan {t}", f"explain (costs off) select * from {t} where a = 1")
            ask(f"rows plan id {t}", f"explain (costs off) select * from {t} where id = 1")
            ask(f"rows where {t}", f"select * from {t} where a = 1 order by 1, 2")
            ask(f"duplicate {t}", f"insert into {t} (id, a) select id, a from {t}", write=True)
            ask(
                f"duplicate a {t}",
                f"insert into {t} (id, a) select id + 50, a from {t}",
                write=True,
            )
        return out


def play(ref, got, steps, idle=False):
    """The first difference: (step number, what, got, wanted), or None."""
    ref.reset()
    got.reset()
    for n, (s, sql) in enumerate(steps):
        a, b = ref.step(s, sql), got.step(s, sql)
        # The state is what counts; of an error, its code.
        both_failed = isinstance(a, str) and isinstance(b, str)
        if a != b and not (both_failed and a[:5] == b[:5]):
            return n, "answer", b, a
        for other in {s, (s + 1) % 3}:
            if other != s and ref.state(s) != "IDLE":
                continue
            if idle and ref.state(other) != "IDLE":
                continue
            x, y = ref.look(other, n), got.look(other, n)
            for what in x:
                if x[what] != y.get(what):
                    short = [v[:5] if isinstance(v, str) else v for v in (x[what], y.get(what))]
                    if isinstance(x[what], str) and short[0] == short[1]:
                        continue
                    return n, f"session {other}: {what}", y.get(what), x[what]
    return None


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--server", required=True)
    ap.add_argument("--reference", required=True)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--length", type=int, default=25)
    ap.add_argument(
        "--skip", action="append", default=[], help="leave out differences that say this"
    )
    ap.add_argument(
        "--idle",
        action="store_true",
        help="look only from a session outside a transaction: a look inside one takes locks, "
        "which ROLLBACK TO releases in PostgreSQL",
    )
    args = ap.parse_args()
    name = f"rddl_{args.seed}_{os.getpid()}"
    ref, got = Side(args.reference, name + "_reference"), Side(args.server, name + "_server")
    bad, known, started, total = 0, 0, time.time(), 0
    try:
        for seed in range(args.seed * 100_000, args.seed * 100_000 + args.count):
            steps = sequence(seed, args.length)
            total += len(steps)
            d = play(ref, got, steps, args.idle)
            if d is None:
                continue
            steps, end = steps[: d[0] + 1], time.time() + 60
            i = len(steps) - 2
            while i >= 0 and time.time() < end:
                cut = steps[:i] + steps[i + 1 :]
                x = play(ref, got, cut, args.idle)
                if x and x[1].split(":")[-1] == d[1].split(":")[-1]:
                    steps, d = cut[: x[0] + 1], x
                    i = min(i, len(steps) - 1)
                i -= 1
            text = f"{d[1]}\n    {str(d[2])[:700]}\n    reference {str(d[3])[:700]}"
            if any(k in text for k in args.skip):
                known += 1
                continue
            bad += 1
            print(f"--- seed {seed}")
            print("\n".join(f"  {s}: {sql}" for s, sql in steps), f"\n    {text}", flush=True)
    finally:
        for side in (ref, got):
            for c in side.c:
                c.close()
            side.admin(f"drop database if exists {side.name}")
    print(
        f"{args.count} sequences, {total} steps in {time.time() - started:.0f}s: "
        f"{bad} differ, {known} left out"
    )
    sys.exit(min(bad, 100))


if __name__ == "__main__":
    main()
