#!/usr/bin/env python
"""Random SQL against ``secantusd-pg`` and PostgreSQL 15, answers compared.

A seeded generator builds queries a planner's rewrites can break -- nested
subqueries, views, CTEs (``MATERIALIZED`` or not, read twice), outer joins
whose nullable side computes, ``LATERAL``, sublinks with NULLs, aggregates,
grouping sets, window functions, ``DISTINCT [ON]``, ``LIMIT``, set operations,
recursive and data-modifying CTEs, whole-row references, partitioned and
inherited tables, domains, zoned times -- runs each on both servers over the
same data, and compares the rows, the column names and types, and the
SQLSTATE. The order of the rows is compared only where an ORDER BY over every
output fixes it. Some constants are bound parameters, and some results are
read in the binary format.

A difference is cut down to the smallest query that still shows it (a query is
kept as a tree, and a part is replaced by a smaller one of its kind) and
printed with its seed.

    python tools/probes/pg_random_queries.py --server "host=127.0.0.1 port=5700 user=postgres" \\
        --reference "host=127.0.0.1 port=5415 user=postgres" --seed 1 --count 5000

Each server must allow CREATE DATABASE: the run makes one of its own on each
and drops it at the end. ``--one SEED`` runs and prints a single query, and
``--again FILE`` runs the seeds a ``--json FILE`` recorded, after a fix.

What is a finding: different rows, names or types, an error on one side only,
or a lost connection (a server that died is waited for: run it under something
that starts it again). What is counted apart: ``0A000`` from the server under
test (an honest refusal), and a run-time data error (class 22) on one side,
which two right plans may meet in a different order.

The exit status is the number of distinct findings, capped at 100.
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import random
import resource
import sys
import time

import psycopg
from psycopg import pq

SETUP = """
create type mood as enum ('sad', 'ok', 'happy');
create domain small as int check (value > -1000);
create table t1 (id int primary key, a int, b text, n numeric(8,2), f boolean, d date,
  ts timestamp, tz timestamptz, ch char(5), m mood, dm small, arr int[], j jsonb, iv interval,
  k bigint, r float8);
insert into t1 select i, nullif(i % 4, 3), nullif(chr(97 + i % 5), 'e'), nullif(i * 1.25, 5),
  nullif(i % 3, 2) = 1, date '2024-03-08' + i,
  timestamp '2024-03-09 20:00' + i * interval '3 hours',
  timestamptz '2024-03-10 01:00+00' + i * interval '3 hours', nullif('x' || i % 3, 'x1'),
  (array['sad', 'ok', 'happy', null]::mood[])[1 + i % 4], nullif(i % 5, 4), array[i, null, i % 3],
  case when i % 4 <> 0 then jsonb_build_object('a', i % 3, 'b', array[i]) end,
  make_interval(days => i % 3, hours => i), i * 10, i / 2.0
  from generate_series(1, 9) i;
create table t2 (id int, a int, b text, d date, tz timestamptz, n numeric, ch char(5), k bigint,
  f boolean);
insert into t2 select nullif(i, 6), nullif(i % 3, 1), nullif(chr(97 + i % 4), 'a'),
  date '2024-03-09' + i % 3, timestamptz '2024-03-10 04:00+00' + i * interval '1 hour',
  nullif(i * 0.5, 2), 'x' || i % 2, nullif(i * 10, 30), i % 2 = 0 from generate_series(0, 7) i;
create table t3 (id int unique, a int not null, b text default 'z', m mood, arr int[], j jsonb,
  iv interval, ts timestamp, r float8, dm small);
insert into t3 select i * 2, i % 2, nullif('c' || i % 2, 'c0'),
  (array['sad', 'happy']::mood[])[1 + i % 2],
  array[i % 2, 2], jsonb_build_array(i, null), make_interval(hours => 24 * i),
  timestamp '2024-03-10' + i * interval '12 hours', i / 4.0, i from generate_series(0, 5) i;
create table e0 (id int, a int, b text, d date);
create table part (id int not null, a int, b text, d date) partition by range (id);
create table part_lo partition of part for values from (minvalue) to (4);
create table part_hi partition of part for values from (4) to (maxvalue);
insert into part select i, nullif(i % 3, 0), nullif(chr(97 + i % 3), 'b'), date '2024-03-10' + i
  from generate_series(1, 7) i;
create table par (id int, a int, b text);
create table chi (d date) inherits (par);
insert into par values (1, 1, 'a'), (2, null, 'b');
insert into chi values (3, 2, 'c', '2024-03-10'), (4, null, null, null);
create table t4 (id int, a int, b varchar(4), c varchar(7), n numeric(6,3), ts timestamp(0),
  tz timestamptz(1), iv interval hour to minute, tm time(0), bt bit(4), vb varbit(6), ch char(3));
insert into t4 select nullif(i, 2), i % 3, nullif(chr(97 + i % 4), 'c'), 'v' || i % 2, i * 1.125,
  timestamp '2024-03-10 01:30' + i * interval '45 minutes',
  timestamptz '2024-03-10 06:00+00' + i * interval '30 minutes', make_interval(hours => i * 9),
  time '23:10' + i * interval '30 minutes', (i % 5)::bit(4),
  nullif((i % 4)::bit(4), '0010')::varbit, 'x' || i % 3 from generate_series(0, 6) i;
create view v_plain as select id, a + 1 as a, upper(b) as b, d from t1 where id > 1;
create view v_const as select id, 7 as a, 'k'::text as b, coalesce(f, true) as f from t2;
create view v_agg as select a, count(*) as k, sum(n) as n, max(b) as b from t1 group by a;
create view v_outer as select t2.id, t1.b, t1.a, coalesce(t1.a, -1) as x, t1.tz
  from t2 left join t1 on t1.id = t2.id;
create view v_union as select id, b from t1 union all select id, b from t3;
create view v_sub as select id, (select max(t2.b) from t2 where t2.a = t1.a) as b, a from t1;
create view v_dist as select distinct a, f from t1;
create view v_nest as select p.id, p.a, v.b from v_plain p join v_outer v on v.id = p.id
  where p.a is not null;
create view v_mod as select id, coalesce(b, 'q'::varchar(4)) as b, n, tz, iv, bt,
  (select max(x.a) from t2 x where x.id = t4.id) as a, ch from t4;
"""
INDEXES = """
create index t1_a on t1 (a);
create index t1_lb on t1 (lower(b));
create index t1_tz on t1 (tz);
create index t2_a on t2 (a, id);
create index t2_b on t2 (b) where b is not null;
create index t2_d on t2 (d);
create index t3_a on t3 (a);
create index part_a on part (a);
"""
RELS = {
    "t1": "id int a int b text n numeric f bool d date ts timestamp tz timestamptz ch bpchar "
    "m mood "
    "dm int arr int[] j jsonb iv interval k bigint r float8",
    "t2": "id int a int b text d date tz timestamptz n numeric ch bpchar k bigint f bool",
    "t3": "id int a int b text m mood arr int[] j jsonb iv interval ts timestamp r float8 dm int",
    "e0": "id int a int b text d date",
    "part": "id int a int b text d date",
    "par": "id int a int b text",
    "chi": "id int a int b text d date",
    "t4": "id int a int b text c text n numeric ts timestamp tz timestamptz iv interval tm time "
    "bt bit vb bit ch bpchar",
    "v_plain": "id int a int b text d date",
    "v_const": "id int a int b text f bool",
    "v_agg": "a int k bigint n numeric b text",
    "v_outer": "id int b text a int x int tz timestamptz",
    "v_union": "id int b text",
    "v_sub": "id int b text a int",
    "v_dist": "a int f bool",
    "v_nest": "id int a int b text",
    "v_mod": "id int b text n numeric tz timestamptz iv interval bt bit a int ch bpchar",
}
RELS = {k: list(zip(v.split()[::2], v.split()[1::2], strict=True)) for k, v in RELS.items()}
BIG = ["t1", "t1", "t1", "t2", "t2", "t2", "t3", "t3", "t4", "t4"]
OID = {
    "int": 23,
    "bigint": 20,
    "numeric": 1700,
    "text": 25,
    "bool": 16,
    "date": 1082,
    "timestamp": 1114,
    "timestamptz": 1184,
    "interval": 1186,
    "float8": 701,
    "jsonb": 3802,
    "int[]": 1007,
    "time": 1083,
    "bit": 1560,
}
CONST = {
    "int": ["0", "1", "2", "3", "5", "-1", "7"],
    "bigint": ["10", "30", "0", "50"],
    "numeric": ["1.25", "2.50", "0", "3.75", "0.5"],
    "text": ["a", "b", "c", "z", "", "x2"],
    "bool": ["true", "false"],
    "date": ["2024-03-10", "2024-03-11", "2024-03-12"],
    "timestamp": ["2024-03-10 00:00:00", "2024-03-10 12:00:00", "2024-03-10 02:30:00"],
    "timestamptz": ["2024-03-10 05:00:00+00", "2024-03-10 07:00:00+00", "2024-03-10 00:00:00"],
    "interval": ["1 day", "24:00:00", "3 hours", "1 mon"],
    "bpchar": ["x2", "x0", "x2   "],
    "mood": ["sad", "ok", "happy"],
    "float8": ["0.5", "1.5", "0", "2"],
    "int[]": ["{1,2}", "{}", "{1,NULL,1}", "{0,2}"],
    "jsonb": ['{"a": 1}', "[1, null]", "null", "2"],
    "time": ["23:40:00", "00:10:00", "12:00:00"],
    "bit": ["0010", "0000", "1111"],
}
TYPES = list(CONST)
SQL = {"bpchar": "char(5)", "bool": "boolean", "bit": "bit(4)"}

# What makes a value of a type, one way a line: a {t} hole is filled with a
# value of the type t.
EXPR = {
    "int": """
({int} + {int})
({int} - {int})
abs({int})
coalesce({int}, {int})
coalesce({int}, 0)
(case when {bool} then {int} else {int} end)
(case when {bool} then {int} end)
length({text})
nullif({int}, {int})
greatest({int}, {int})
least({int}, {int})
({bool})::int
({date} - {date})
extract(day from {date})::int
cardinality({int[]})
({int[]})[1]
({jsonb} ->> 'a')::int
({int} % 3)
{scalar:int}
{scalar:int}
(case {int} when 1 then {int} when 2 then 5 else {int} end)
extract(hour from {timestamptz})::int
round({numeric})::int
({int})::small
""",
    "bigint": """
({bigint} + {int})
({int})::bigint
coalesce({bigint}, {int})
{scalar:bigint}
nullif({bigint}, 0)
""",
    "numeric": """
({numeric} + {int})
round({numeric}, 1)
({numeric})::numeric(7,1)
coalesce({numeric}, 0)
{scalar:numeric}
({numeric} * 2)
({int})::numeric
nullif({numeric}, {numeric})
({numeric} / 4)
""",
    "text": """
({text} || {text})
upper({text})
coalesce({text}, 'none')
coalesce({text}, {text})
(case when {bool} then {text} else 'no' end)
({int})::text
{scalar:text}
concat({text}, {int})
nullif({text}, 'a')
({text})::varchar(3)
({date})::text
({timestamptz})::text
({bool})::text
({mood})::text
substr({text}, 1, 1)
({bpchar} || '|')
({numeric})::text
{row}::text
({timestamp})::text
({interval})::text
to_char({date}, 'YYYY-MM')
format('%s/%s', {int}, {text})
""",
    "bool": """
({int} = {int})
({int} < {int})
({int} >= {int})
({int} <> {int})
({text} = {text})
({text} < {text})
({int} is null)
({text} is not null)
({bool} and {bool})
({bool} or {bool})
(not {bool})
coalesce({bool}, false)
({int} in ({int}, {int}, {int}))
({int} not in ({int}, {int}))
({int} in ({int}, null))
({int} = any ({int[]}))
({int} <> all ({int[]}))
({date} < {date})
({date} = {date})
({tim} < {tim})
({tim} = {tim})
({tim} >= {tim})
({int} between {int} and {int})
({numeric} > {numeric})
({numeric} = {int})
({bigint} = {int})
({bpchar} = {bpchar})
({bpchar} = {text})
({text} like {text} || '%')
({int} is distinct from {int})
({text} is not distinct from {text})
({bool} is true)
({bool} is not false)
({bool} is unknown)
({mood} < {mood})
({mood} = {mood})
({int[]} @> {int[]})
({jsonb} = {jsonb})
({jsonb} @> {jsonb})
({interval} = {interval})
({interval} < {interval})
({float8} < {float8})
(({int}, {text}) = ({int}, {text}))
(({int}, {int}) < ({int}, {int}))
({row} is null)
({row} is not null)
({int[]} is not null)
{exists}
{exists}
(not {exists})
{insub:int}
{insub:int}
(not {insub:int})
{insub:text}
(not {insub:text})
{insub:date}
{insub:timestamptz}
{anysub}
{insub2}
""",
    "date": """
({date} + {int})
coalesce({date}, date '2024-03-10')
({timestamp})::date
({timestamptz})::date
(case when {bool} then {date} end)
{scalar:date}
greatest({date}, {date})
""",
    "timestamp": """
({timestamp} + {interval})
({timestamp})::timestamp(0)
({date})::timestamp
({timestamptz})::timestamp
({date} + {interval})
date_trunc('day', {timestamp})
({timestamptz} at time zone 'UTC')
coalesce({timestamp}, {timestamp})
""",
    "timestamptz": """
({timestamptz} + {interval})
({timestamptz})::timestamptz(2)
({date})::timestamptz
({timestamp})::timestamptz
date_trunc('day', {timestamptz})
({timestamp} at time zone 'Asia/Tokyo')
coalesce({timestamptz}, {timestamptz})
{scalar:timestamptz}
""",
    "time": """
coalesce({time}, {time})
({time})::time(0)
({timestamp})::time
(case when {bool} then {time} end)
""",
    "bit": """
coalesce({bit}, {bit})
({bit})::varbit(6)
({bit})::bit(4)
({int})::bit(4)
(case when {bool} then {bit} end)
(~ {bit})
""",
    "interval": """
({interval})::interval minute to second
({interval})::interval(1)
({interval} + {interval})
({timestamp} - {timestamp})
({timestamptz} - {timestamptz})
({interval} * 2)
({interval} / 2)
coalesce({interval}, interval '1 hour')
justify_hours({interval})
""",
    "bpchar": """
coalesce({bpchar}, {bpchar})
({text})::char(5)
(case when {bool} then {bpchar} end)
""",
    "mood": """
coalesce({mood}, {mood})
(case when {bool} then {mood} end)
{scalar:mood}
""",
    "float8": """
({float8} + {int})
({int})::float8
coalesce({float8}, 0)
({float8} / 2)
abs({float8})
""",
    "int[]": """
array[{int}, {int}]
({int[]} || {int})
coalesce({int[]}, array[0])
array_remove({int[]}, null)
{arraysub}
""",
    "jsonb": """
to_jsonb({int})
to_jsonb({text})
jsonb_build_object('a', {int}, 'b', {text})
({jsonb} -> 'a')
coalesce({jsonb}, '[]'::jsonb)
to_jsonb({date})
to_jsonb({row})
""",
}
AGG = {
    "int": """
max({int})
min({int})
count(*)::int
count({int})::int
count(distinct {int})::int
""",
    "bigint": """
count(*)
count({any})
sum({int})
count(distinct {text})
count({row})
count(*) filter (where {bool})
sum({int}) filter (where {bool})
sum(distinct {int})
""",
    "numeric": """
sum({numeric})
avg({int})
max({numeric})
sum({bigint})
""",
    "text": """
max({text})
min({text})
string_agg({text}, ',' order by {same})
""",
    "bool": """
bool_and({bool})
bool_or({bool})
(count(*) > 1)
(max({int}) is null)
""",
    "date": """
max({date})
min({date})
""",
    "timestamp": "max({timestamp})",
    "time": "max({time})",
    "bit": "(array_agg({bit} order by {same}))[1]",
    "timestamptz": "min({timestamptz})",
    "interval": """
max({interval})
sum({interval})
""",
    "bpchar": "max({bpchar})",
    "mood": """
max({mood})
min({mood})
""",
    "float8": """
max({float8})
sum({float8})
""",
    "int[]": """
array_agg({int} order by {same})
array_agg(distinct {int})
""",
    "jsonb": "jsonb_agg({int} order by {same})",
}
WIN = {
    "bigint": """
rank() over ({w})
dense_rank() over ({w})
count(*) over ({w})
sum({int}) over ({w})
count({int}) over ({p})
""",
    "int": """
max({int}) over ({w})
min({int}) over ({p})
max({int}) over ({p})
""",
    "text": """
max({text}) over ({p})
min({text}) over ({w})
""",
    "numeric": """
sum({numeric}) over ({w})
avg({int}) over ({p})
""",
    "date": "max({date}) over ({w})",
}
EXPR, AGG, WIN = (
    {t: [x for x in s.split("\n") if x] for t, s in table.items()} for table in (EXPR, AGG, WIN)
)
MERGEABLE = ["id", "a", "b"]


class N:
    """A part of a query: text and parts, of a kind another can stand for."""

    __slots__ = ("kind", "parts")

    def __init__(self, kind, *parts):
        self.kind, self.parts = kind, list(parts)

    def size(self):
        return sum(p.size() if isinstance(p, N) else len(p) for p in self.parts)


class Param(N):
    """A constant that is bound rather than written."""

    __slots__ = ("value", "cast")

    def __init__(self, type_, value, cast):
        super().__init__(type_)
        self.value, self.cast = value, cast

    def size(self):
        return 30


def render(n, params):
    if isinstance(n, str):
        return n
    if isinstance(n, Param):
        params.append(n)
        return f"${len(params)}" + (f"::{SQL.get(n.kind, n.kind)}" if n.cast else "")
    return "".join(render(p, params) for p in n.parts)


class Rel:
    """What a FROM item offers; `bare` is a USING join's merged column, and a
    column of type "vol" is volatile."""

    def __init__(self, name, cols, bare=False):
        self.name, self.cols, self.bare = name, cols, bare
        self.vol = any(t == "vol" for _, t in cols)


class Scope:
    """The relations of one query level, and the levels around it."""

    def __init__(self, rels, outer=None):
        self.rels, self.outer = rels, outer

    def columns(self, type_):
        """(reference, levels up) of each column of the type that can be named."""
        out, hidden, taken, s, depth = [], set(), set(), self, 0
        while s:
            count = collections.Counter(c for r in s.rels for c, _ in r.cols if not r.bare)
            merged = {c for r in s.rels if r.bare for c, _ in r.cols}
            for r in s.rels:
                for c, t in r.cols:
                    if t != type_:
                        continue
                    alone = count[c] == (2 if r.bare else 1) and (r.bare or c not in merged)
                    if alone and c not in taken:
                        out.append((c, depth))
                    if not r.bare and r.name not in hidden:
                        out.append((f"{r.name}.{c}", depth))
            hidden |= {r.name for r in s.rels}
            taken |= set(count) | hidden
            s, depth = s.outer, depth + 1
        return out


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)
        self.features = set()
        self.budget = self.r.choice([6, 12, 20, 30])
        self.params = self.r.random() < 0.3
        self.subs = self.r.choice([0, 1, 2, 3, 4])
        self.env = dict(RELS)

    def p(self, x):
        return self.r.random() < x

    # -- expressions ---------------------------------------------------
    def const(self, t):
        if self.p(0.06):
            return N(t, f"null::{SQL.get(t, t)}")
        v = self.r.choice(CONST[t])
        if self.params and t in OID and self.p(0.5):
            self.features.add("param")
            return Param(t, v, self.p(0.5))
        if t == "bool" or t in ("int", "numeric") and not v.startswith("-"):
            return N(t, v)
        if t == "text":
            return N(t, f"'{v}'::text" if self.p(0.5) else f"'{v}'")
        return N(t, f"'{v}'::{SQL.get(t, t)}")

    def column(self, t, sc):
        """A reference to a column of the type, or None."""
        vol = [c for c, _ in sc.columns("vol")] if t in ("bool", "int") else []
        if vol and self.p(0.3):
            self.features.add("volatile-read")
            c = self.r.choice(vol)
            return N(t, f"({c} = {c})" if t == "bool" else f"({c} - {c})::int")
        cols = sc.columns(t)
        if not cols:
            return None
        inner, outer = [c for c in cols if not c[1]], [c for c in cols if c[1]]
        c, depth = self.r.choice(outer if outer and (not inner or self.p(0.3)) else inner)
        if depth:
            self.features.add("correlated")
        return N(t, c)

    def expr(self, t, sc, d=0, grouped=None, win=False):
        """A value of type `t`. `grouped` is what the query groups by, when
        this is evaluated above it; `win` allows a window function."""
        self.budget -= 1
        if grouped is not None:
            same, x = [g for gt, g in grouped if gt == t], self.r.random()
            if same and x < 0.5:
                return N(t, self.r.choice(same))
            if x < 0.9:
                self.features.add("aggregate")
                return self.fill(t, self.r.choice(AGG[t]), sc, d + 1)
            if d > 2:
                return self.const(t)
            return self.fill(t, self.r.choice(EXPR[t]), sc, d + 1, grouped)
        if win and t in WIN and self.p(0.25):
            self.features.add("window")
            return self.fill(t, self.r.choice(WIN[t]), sc, d + 1)
        if d >= 3 or self.budget < 0 or self.p(0.35 + 0.15 * d):
            return (self.column(t, sc) if self.p(0.85) else None) or self.const(t)
        return self.fill(t, self.r.choice(EXPR[t]), sc, d + 1, None, win)

    def fill(self, t, template, sc, d, grouped=None, win=False):
        parts, last = [], None
        for piece in template.replace("{", "\0{").replace("}", "}\0").split("\0"):
            if not piece.startswith("{"):
                parts.append(piece)
                continue
            if piece != "{same}":
                last = self.hole(piece[1:-1], sc, d, grouped, win)
            if last is None:
                # A hole that cannot be filled here: no row, no sublink left.
                if grouped is not None:
                    return self.const(t)
                return self.column(t, sc) or self.const(t)
            parts.append(last)
        return N(t, *parts)

    def hole(self, h, sc, d, grouped, win):
        r = self.r
        if h == "any":
            return self.expr(r.choice(TYPES), sc, d)
        if h == "tim":
            return self.expr(r.choice(["date", "timestamp", "timestamptz"]), sc, d, grouped, win)
        if h == "row":
            names = [x.name for x in sc.rels if not x.bare and not x.vol]
            if grouped is not None or not names:
                return None
            self.features.add("whole-row")
            return N("row", r.choice(names))
        if h in ("w", "p"):
            parts = []
            if self.p(0.6):
                by = self.expr(r.choice(["int", "text", "bool"]), sc, d + 1)
                parts += ["partition by ", by]
            if h == "w":
                by = self.expr(r.choice(["int", "text", "date"]), sc, d + 1)
                parts += [" order by ", by, r.choice(["", "", " desc", " nulls first"])]
            return N("window", *parts)
        if h in EXPR:
            return self.expr(h, sc, d, grouped, win)
        if self.subs <= 0:
            return None
        self.subs -= 1
        self.features.add("sublink")
        left = sc
        if grouped is not None:
            # A sublink above the grouping reads the grouped columns only.
            cols = collections.defaultdict(list)
            for t, g in grouped:
                if isinstance(g, str) and "." in g:
                    cols[g.split(".")[0]].append((g.split(".")[1], t))
            sc = Scope([Rel(k, v) for k, v in cols.items()])
        if h == "exists":
            return N("bool", "exists (", self.select(sc, None, d + 1), ")")
        if h.startswith("scalar:"):
            return N(h[7:], "(", self.single(h[7:], sc, d + 1), ")")
        if h.startswith("insub:"):
            t = h[6:]
            op = r.choice([" in (", " not in (", " in ("])
            return N(
                "bool",
                "(",
                self.expr(t, left, d + 1, grouped),
                op,
                self.select(sc, [t], d + 1),
                "))",
            )
        if h == "insub2":
            a, b = self.expr("int", left, d + 1, grouped), self.expr("text", left, d + 1, grouped)
            op = r.choice([") in (", ") not in ("])
            return N("bool", "((", a, ", ", b, op, self.select(sc, ["int", "text"], d + 1), "))")
        if h == "anysub":
            op = r.choice(["= any", "<> all", "< any", ">= all", "<> any"])
            a = self.expr("int", left, d + 1, grouped)
            return N("bool", "(", a, f" {op} (", self.select(sc, ["int"], d + 1), "))")
        assert h == "arraysub", h
        return N("int[]", "array(", self.select(sc, ["int"], d + 1, order=True), ")")

    def single(self, t, sc, d):
        """A query of one column and at most one row."""
        if self.p(0.6):
            fr, rels = self.from_(sc, d)
            s = Scope(rels, sc)
            q = ["select ", self.fill(t, self.r.choice(AGG[t]), s, d + 1), " from ", fr]
            if self.p(0.7):
                q.append(N("opt", " where ", self.expr("bool", s, d + 1)))
            return N("single", *q)
        return N("single", self.select(sc, [t], d, order=True), " limit 1")

    # -- FROM ----------------------------------------------------------
    def alias(self, used, hint):
        pool = [hint, "x", "y", "q", "t1", "t2", "s", "w"]
        a = next((a for a in self.r.choices(pool, k=20) if a not in used), f"z{len(used)}")
        used.add(a)
        return a

    def item(self, used, lateral, outer, d):
        """A FROM item: its text, and its Rel. `lateral` is the scope a LATERAL
        one may read, or None; `outer` the one around the query."""
        r, x = self.r, self.r.random()
        if d < 4 and x < 0.42 - 0.07 * d and self.budget > 0:
            a = self.alias(used, "q")
            lat = lateral is not None and self.p(0.3)
            kinds = ["int", "int", "int", "text", "text", "bool", r.choice(TYPES)]
            types = [r.choice(kinds) for _ in range(r.choice([1, 2, 2, 3, 3, 4]))]
            cols = []
            base = lateral if lat else outer
            q = self.select(base, types, d + 1, out=cols, free=True, vol=self.p(0.06))
            renames = ""
            if self.p(0.15):
                n = len(cols) if self.p(0.7) and len(cols) <= 6 else 1
                new = r.sample(["id", "a", "b", "c", "x", "y"], n)
                renames = f" ({', '.join(new)})"
                cols = [(c, t) for c, (_, t) in zip(new, cols, strict=False)] + cols[n:]
                seen = collections.Counter(c for c, _ in cols)
                cols = [(c, t) for c, t in cols if seen[c] == 1]
            self.features.add("lateral" if lat else "subquery")
            return N("from", "lateral (" if lat else "(", q, f") {a}{renames}"), Rel(a, cols)
        if x > 0.96:
            a = self.alias(used, "g")
            self.features.add("function-or-values")
            if self.p(0.5):
                n = r.choice([0, 2, 3])
                return N("from", f"generate_series(1, {n}) {a} (i)"), Rel(a, [("i", "int")])
            values = f"(values (1, 'a'), (2, null), (null, 'b')) {a} (i, t)"
            return N("from", values), Rel(a, [("i", "int"), ("t", "text")])
        ctes = [c for c in self.env if self.env[c] is not RELS.get(c)]
        if ctes and self.p(0.6):
            t = r.choice(ctes)
            self.features.add("cte-read")
        else:
            t = r.choice(BIG) if self.p(0.6) else r.choice(list(RELS))
            self.features.update(["view"] if t.startswith("v_") else [])
            self.features.update(["inherited"] if t in ("part", "par") else [])
        if t in used or self.p(0.5):
            a = self.alias(used, t)
            return N("from", f"{t} {a}"), Rel(a, self.env[t])
        used.add(t)
        return N("from", t), Rel(t, self.env[t])

    def tree(self, used, before, outer, d):
        """A join tree, beside the relations `before` in the FROM list."""
        r = self.r
        out, rel = self.item(used, Scope(before, outer) if before else None, outer, d)
        rels = [rel]
        for _ in range(r.choice([0, 0, 1, 1, 2] if d < 2 else [0, 0, 1])):
            kind = r.choice(["", "left ", "left ", "right ", "full ", "cross "])
            seen = before + rels if kind in ("", "left ", "cross ") else before
            it, rel = self.item(used, Scope(seen, outer) if seen else None, outer, d)
            if kind == "cross ":
                out, rels = N("from", out, " cross join ", it), [*rels, rel]
                continue
            have = [c for q in rels for c in q.cols]
            common = [c for c in rel.cols if c[0] in MERGEABLE and c in have]
            common = [c for c in common if sum(c[0] == h for h, _ in have) == 1]
            if common and self.p(0.15) and not any(q.bare for q in rels):
                self.features.add("using")
                c = r.choice(common)
                out = N("from", out, f" {kind}join ", it, f" using ({c[0]})")
                rels = [*rels, rel, Rel("", [c], bare=True)]
                continue
            named = [(q.name, c) for q in rels if not q.bare for c in q.cols if c[1] != "vol"]
            pairs = [(q, c, k) for q, (c, t) in named for k, u in rel.cols if t == u]
            ints = [x for x in pairs if (x[2], "int") in rel.cols] or pairs
            eq = None
            if ints:
                q, c, k = r.choice(ints if self.p(0.7) else pairs)
                eq = N("bool", f"{q}.{c} = {rel.name}.{k}")
            on = Scope([*rels, rel], outer)
            if kind == "full " and eq is None:
                kind = "left "
            if kind == "full " or eq is not None and self.p(0.45):
                cond = eq
            elif eq is not None and self.p(0.5):
                cond = N("bool", "(", eq, " and ", self.expr("bool", on, d + 1), ")")
            else:
                cond = self.expr("bool", on, d + 1)
            self.features.add((kind or "inner ") + "join")
            out, rels = N("from", out, f" {kind}join ", it, " on ", cond), [*rels, rel]
        return out, rels

    def from_(self, outer, d):
        used = set()
        out, rels = self.tree(used, [], outer, d)
        if self.p(0.2):
            more, others = self.tree(used, rels, outer, d + 1)
            out, rels = N("from", out, ", ", more), rels + others
        return out, rels

    # -- SELECT --------------------------------------------------------
    def with_(self, d):
        self.features.add("with")
        out, done = [], set()
        for _ in range(self.r.choice([1, 1, 2])):
            name = self.r.choice(["c1", "c2", "t2", "c3"])
            if name in done:
                continue
            done.add(name)
            cols = []
            types = [
                self.r.choice(["int", "int", "text", self.r.choice(TYPES)])
                for _ in range(self.r.choice([1, 2, 3]))
            ]
            body = self.select(None, types, d + 1, out=cols, free=True, vol=self.p(0.1))
            how = self.r.choice(["", "", "materialized ", "not materialized "])
            out += [", " if out else "with ", f"{name} as {how}(", body, ")"]
            self.env = {**self.env, name: cols}
        return [*out, " "]

    def group_by(self, types, rels, d):
        """What a query groups by: [(type, reference or expression)], and the
        clause."""
        r, grouped = self.r, []
        for _ in range(r.choice([0, 1, 1, 2, 2])):
            t = r.choice([*types, "int", "text"])
            cols = [c for c, _ in Scope(rels).columns(t)]
            if cols and self.p(0.75):
                grouped.append((t, r.choice(cols)))
            elif cols and t in ("int", "text"):
                c = r.choice(cols)
                grouped.append(
                    (t, f"coalesce({c}, {0 if t == 'int' else chr(39) + 'n' + chr(39)})")
                )
        listed = ", ".join(g for _, g in grouped)
        if grouped and self.p(0.25):
            self.features.add("grouping-sets")
            sets = f"grouping sets (({listed}), ({grouped[0][1]}), ())"
            return grouped, r.choice([f"rollup ({listed})", f"cube ({listed})", sets])
        return grouped, listed

    def select(self, outer, types, d, order=False, out=None, free=False, vol=False):
        """A query whose outputs have `types` (None: any). `out` collects its
        columns, which with `free` may be others than asked for; `order` asks
        for a total order, `vol` for a volatile column beside the rest."""
        r = self.r
        if types is None:
            types = [r.choice(TYPES)] if self.p(0.7) else []
        out = [] if out is None else out
        if types and not vol and self.p(0.08) and d < 4:
            self.features.add("set-operation")
            op = r.choice(["union", "union all", "union all", "intersect", "except", "except all"])
            left = self.select(outer, types, d + 1, out=out)
            q = N("query", "(", left, f") {op} (", self.select(outer, types, d + 1), ")")
            if order:
                q.parts.append(" order by " + ", ".join(str(i + 1) for i in range(len(types))))
            return q
        saved = self.env
        q = self.with_(d) if self.p(0.12) and d < 3 else []
        fr, rels = self.from_(outer, d)
        sc = Scope(rels, outer)
        where = self.expr("bool", sc, d) if self.p(0.55) else None
        grouped, clause, x = None, "", r.random()
        if types and x < 0.2 and not vol:
            self.features.add("group-by")
            grouped, clause = self.group_by(types, rels, d)
        distinct = bool(types) and 0.2 <= x < 0.28 and not vol
        on = bool(types) and 0.28 <= x < 0.33 and not vol
        win = grouped is None and 0.33 <= x < 0.5
        good = [q.name for q in rels if not q.vol]
        q.append("select ")
        if free and len(good) == len(rels) and x > 0.9 and not any(q.bare for q in rels):
            # A star: the columns are whatever it stands for.
            self.features.add("star")
            one = r.choice(rels)
            q.append("*" if len(rels) == 1 and self.p(0.5) else f"{one.name}.*")
            out += one.cols
        else:
            names = r.sample(["id", "a", "b", "c", "x", "y", "k", "d"], len(types))
            if distinct or on:
                self.features.add("distinct-on" if on else "distinct")
                q.append(f"distinct on ({names[0]}) " if on else "distinct ")
            for i, t in enumerate(types):
                e = self.expr(t, sc, d, grouped, win)
                q.append(N("target", ", " if i else "", e, f" as {names[i]}"))
            out += zip(names, types, strict=True)
            if vol:
                self.features.add("volatile")
                q.append(", random() as v")
                out.append(("v", "vol"))
        q += [" from ", fr]
        if where is not None:
            q.append(N("opt", " where ", where))
        if clause:
            q.append(N("opt", " group by " + clause))
        if grouped is not None and self.p(0.3):
            q.append(N("opt", " having ", self.expr("bool", Scope(rels), d + 1, grouped)))
        listed = [str(i + 1) for i in range(len(out))]
        if order or on:
            q.append(" order by " + ", ".join(listed) if listed else "")
        elif d and listed and not vol and self.p(0.12):
            self.features.add("limit")
            q.append(" order by ")
            if not distinct and grouped is None:
                q.append(N("opt", self.expr("int", sc, d + 2), " + 0, "))
            q.append(", ".join(a + r.choice(["", " desc", " nulls first"]) for a in listed))
            q.append(N("opt", f" limit {r.choice([1, 2, 3, 5])}", r.choice(["", "", " offset 1"])))
        self.env = saved
        return N("query", *q)

    # -- statements ----------------------------------------------------
    def statement(self):
        """(tree, whether the rows are in a total order, queries to run after
        it in its transaction)"""
        r, x = self.r, self.r.random()
        if x < 0.06:
            return self.recursive(), True, []
        if x < 0.18:
            return self.modifying()
        if x < 0.21:
            self.features.add("for-update")
            fr, rels = self.from_(None, 2)
            sc = Scope(rels)
            q = [
                "select ",
                self.expr("int", sc, 2),
                " as a, ",
                self.expr("text", sc, 2),
                " as b from ",
                fr,
            ]
            where = N("opt", " where ", self.expr("bool", sc, 1))
            lock = r.choice([q.name for q in rels if not q.bare])
            return N("query", *q, where, f" for update of {lock}"), False, []
        types = [
            r.choice(["int", "int", "text", r.choice(TYPES), r.choice(TYPES)])
            for _ in range(r.choice([1, 2, 3, 4]))
        ]
        order = self.p(0.5)
        return self.select(None, types, 0, order=order), order, []

    def recursive(self):
        self.features.add("recursive")
        r = self.r
        t = r.choice(["t1", "t3", "part", "par"])
        cols = [("id", "int"), ("a", "int"), ("b", "text"), ("lvl", "int")]
        both = Scope([Rel("x", RELS[t]), Rel("rc", cols)])
        link = r.choice(["x.id = rc.id + 1", "x.a = rc.id", "x.id = rc.a + 2"])
        how = r.choice(["", "", "materialized ", "not materialized "])
        q = [
            f"with recursive rc (id, a, b, lvl) as {how}(select id, a, b, 0 from {t} x where ",
            self.expr("bool", Scope(both.rels[:1]), 2),
            r.choice([" union all ", " union "]) + "select x.id, x.a, ",
            self.expr("text", both, 2),
            f", rc.lvl + 1 from {t} x join rc on {link} where rc.lvl < 3",
            N("opt", " and ", self.expr("bool", both, 2)),
            ") ",
        ]
        self.env = {**self.env, "rc": cols}
        return N("statement", *q, self.select(None, ["int", "text"], 1, order=True))

    def modifying(self):
        self.features.add("data-modifying")
        r, x = self.r, self.r.random()
        t = r.choice(["t1", "t2", "t3", "part", "par"])
        # A cast to what the column takes is not what is tried here.
        fixed = ("id", "dm", "n", "ch") + (("a",) if t == "t3" else ())
        column, kind = r.choice([c for c in RELS[t] if c[0] not in fixed])
        me = Scope([Rel(t, RELS[t])])
        returning = [
            " returning ",
            self.expr("int", me, 2),
            " as a, ",
            self.expr("text", me, 2),
            " as b",
        ]
        if x < 0.35:
            # One source row at most for a key, or which one is used is open.
            self.features.add("update-from")
            sql = "(select distinct on (u.key) * from ("
            src = self.select(None, ["int", kind], 2)
            by = ") u (key, val) order by u.key, u.val) s"
            sc = Scope([*me.rels, Rel("s", [("key", "int"), ("val", kind)])])
            q = [f"update {t} set {column} = ", self.expr(kind, sc, 2), " from ", sql, src, by]
            q += [f" where {t}.id = s.key", N("opt", " and ", self.expr("bool", sc, 2))]
        elif x < 0.55:
            q = [
                f"update {t} set {column} = ",
                self.expr(kind, me, 1),
                " where ",
                self.expr("bool", me, 1),
            ]
        elif x < 0.75:
            self.features.add("delete-using")
            it, rel = self.item({t}, None, None, 2)
            q = [
                f"delete from {t} using ",
                it,
                " where ",
                self.expr("bool", Scope([*me.rels, rel]), 1),
            ]
            returning = [f" returning {t}.id as a, {t}.b as b"]
        elif x < 0.85:
            q = [f"delete from {t} where ", self.expr("bool", me, 1)]
        else:
            self.features.add("insert-select")
            t = "e0"
            src = self.select(None, ["int", "int", "text"], 1)
            q = ["insert into e0 (id, a, b) select i, j, k from (", src, ") u (i, j, k)"]
            returning = [" returning a + 1 as a, b"]
        after = [f"select * from {t}"]
        if self.p(0.5):
            self.features.add("modifying-cte")
            self.env = {**self.env, "c1": [("a", "int"), ("b", "text")]}
            main = self.select(None, ["int", "text"], 1, order=True)
            return N("statement", "with c1 as (", *q, *returning, ") ", main), True, after
        return N("statement", *q, N("opt", *returning)), False, after


# -- running -----------------------------------------------------------
MAX_COST, MAX_ROWS = 50_000, 5_000


class Server:
    def __init__(self, dsn, db):
        self.dsn, self.db = dsn, db
        self.admin("drop database if exists " + db)
        self.admin("create database " + db)
        self.connect()

    def admin(self, sql):
        with psycopg.connect(self.dsn, autocommit=True, dbname="postgres") as c:
            c.execute(sql)

    def connect(self):
        self.c = psycopg.connect(self.dsn, autocommit=True, dbname=self.db)
        self.c.execute("set timezone = 'America/New_York'")
        self.c.execute("set statement_timeout = '60s'")
        self.types, self.prepared = {}, 0

    def typename(self, oid):
        if oid not in self.types:
            row = self.c.execute("select typname from pg_type where oid = %s", (oid,)).fetchone()
            self.types[oid] = row[0] if row else f"?{oid}"
        return self.types[oid]

    def one(self, sql, params=(), binary=False, prepare=False):
        """("ok", names, type ids, rows, count) or ("error", SQLSTATE, message)"""
        pg, text = self.c.pgconn, sql.encode()
        values = [p.value.encode() for p in params]
        oids = [0 if p.cast else OID[p.kind] for p in params]
        fmt = pq.Format.BINARY if binary else pq.Format.TEXT
        if prepare:
            self.prepared += 1
            name = f"ps{self.prepared}".encode()
            res = pg.prepare(name, text, oids)
            if res.status == pq.ExecStatus.COMMAND_OK:
                res = pg.exec_prepared(name, values, None, fmt)
        else:
            res = pg.exec_params(text, values, oids, None, fmt)
        if res.status == pq.ExecStatus.FATAL_ERROR:
            state = res.error_field(pq.DiagnosticField.SQLSTATE)
            if state is None:
                raise psycopg.OperationalError(res.error_message.decode(errors="replace"))
            message = res.error_field(pq.DiagnosticField.MESSAGE_PRIMARY) or b""
            return ("error", state.decode(), message.decode())
        n = range(res.nfields)
        names = [(res.fname(i) or b"").decode() for i in n]
        types = [(res.ftype(i), res.fmod(i)) for i in n]
        rows = [tuple(res.get_value(i, j) for j in n) for i in range(res.ntuples)]
        return ("ok", names, types, rows, res.command_tuples)

    def too_big(self, sql, params):
        """Would this read or return more rows than is worth it (a cross join
        of cross joins), by this server's own estimate?"""
        x = self.one("explain (format json) " + sql, params)
        if x[0] == "error":
            return False
        plan = json.loads(x[3][0][0])[0]["Plan"]
        return plan["Total Cost"] > MAX_COST or plan["Plan Rows"] > MAX_ROWS

    def run(self, sql, params, binary, prepare, after):
        out = []
        if after:
            self.c.pgconn.exec_(b"begin")
        out.append(self.one(sql, params, binary, prepare))
        if out[0][0] == "ok":
            out += [self.one(a) for a in after]
        if after:
            self.c.pgconn.exec_(b"rollback")
        return [
            (*x[:2], [(self.typename(o), m) for o, m in x[2]], *x[3:]) if x[0] == "ok" else x
            for x in out
        ]


def compare(ref, got, ordered):
    """What differs: (kind, detail), or None."""
    for i, (a, b) in enumerate(zip(ref, got, strict=False)):
        if a[0] == "error" and b[0] == "error":
            if a[1] == b[1] or a[1][:2] == b[1][:2] == "22":
                continue
            kind = "refused" if b[1] == "0A000" else "sqlstate"
            return (kind, f"{b[1]} {b[2]} / reference {a[1]} {a[2]}")
        if "error" in (a[0], b[0]):
            who, bad = ("reference", a) if a[0] == "error" else ("server", b)
            kind = "data-error" if bad[1][:2] == "22" else "error"
            if bad is b and b[1] == "0A000":
                return ("refused", b[2])
            return (kind, f"{who}: {bad[1]} {bad[2]}")
        if a[1] != b[1]:
            return ("names", f"{b[1]} / reference {a[1]}")
        if [t for t, _ in a[2]] != [t for t, _ in b[2]]:
            return ("types", f"{b[2]} / reference {a[2]}")
        x, y = a[3], b[3]
        if not (ordered and i == 0):
            x, y = (sorted(z, key=lambda row: [(v is None, v or b"") for v in row]) for z in (x, y))
        if x != y:
            kind = "order" if collections.Counter(x) == collections.Counter(y) else "rows"
            return (kind, f"{'after: ' if i else ''}{y[:8]}\n    reference {x[:8]}")
        if a[2] != b[2]:
            return ("typmod", f"{b[2]} / reference {a[2]}")
        if a[4] != b[4]:
            return ("count", f"{b[4]} / reference {a[4]}")
    return None


# -- making a finding small --------------------------------------------
def nodes(n, path=()):
    yield path, n
    for i, p in enumerate(n.parts):
        if isinstance(p, N):
            yield from nodes(p, (*path, i))


def replaced(n, path, new):
    if not path:
        return new
    m = N(n.kind, *n.parts)
    m.parts[path[0]] = replaced(n.parts[path[0]], path[1:], new)
    return m


SIMPLE = {"bool": ["true", "false"], "int": ["1", "0"], "text": ["'a'::text"]}


def candidates(tree):
    """Smaller trees, the biggest cuts first."""
    out = []
    for path, n in nodes(tree):
        size = n.size()
        if n.kind in ("opt", "target") and n.parts:
            out.append((size, path, N(n.kind)))
        for sub, m in nodes(n):
            if sub and m.kind == n.kind and m.kind in (*CONST, "from", "query", "single"):
                out.append((size - m.size(), path, m))
        if n.kind in CONST:
            for s in [*SIMPLE.get(n.kind, []), f"null::{SQL.get(n.kind, n.kind)}"]:
                out.append((size - len(s), path, N(n.kind, s)))
        if (
            n.kind == "from"
            and len(n.parts) > 1
            and isinstance(n.parts[-1], str)
            and n.parts[-1][:1] == ")"
        ):
            alias = n.parts[-1][2:].split(" (")[0]
            out += [(size - 8, path, N("from", f"{t} {alias}")) for t in ("t1", "t2")]
    out.sort(key=lambda x: -x[0])
    return [(path, new) for gain, path, new in out if gain > 0]


class Runner:
    def __init__(self, args):
        name = f"rq_{args.seed}_{os.getpid()}"
        self.ref = Server(args.reference, name + "_reference")
        self.got = Server(args.server, name + "_server")
        self.args = args
        for s in (self.ref, self.got):
            for stmt in (SETUP + ("" if args.no_indexes else INDEXES)).split(";\n"):
                if stmt.strip():
                    s.c.execute(stmt)
        self.ref.c.execute("analyze")

    def close(self):
        for s in (self.ref, self.got):
            s.c.close()
            s.admin("drop database if exists " + s.db)

    def check(self, tree, ordered, *how):
        params = []
        sql = render(tree, params)
        if self.ref.too_big(sql, params):
            return sql, params, [("error", "big", "left out: too many rows")], None
        ref = self.ref.run(sql, params, *how)
        try:
            got = self.got.run(sql, params, *how)
        except psycopg.Error as e:
            deadline = time.time() + 20
            while True:
                try:
                    self.got.connect()
                    return sql, params, ref, ("connection", str(e).strip())
                except psycopg.Error:
                    if time.time() > deadline:
                        raise
                    time.sleep(0.5)
        return sql, params, ref, compare(ref, got, ordered)

    def shrink(self, tree, kind, detail, rest):
        """The smallest tree found that still differs in the same way."""

        def same(ref, d):
            if d is None or d[0] != kind:
                return False
            return (
                kind in ("rows", "order", "types", "names", "connection")
                or d[1][:60] == detail[:60]
            )

        end = time.time() + self.args.shrink_seconds
        again = True
        while again and time.time() < end:
            again = False
            for path, new in candidates(tree):
                cut = replaced(tree, path, new)
                _, _, ref, d = self.check(cut, *rest)
                if same(ref, d):
                    tree, again = cut, True
                    break
                if time.time() > end:
                    break
        return tree


def build(seed):
    g = Gen(seed)
    tree, ordered, after = g.statement()
    binary, prepare = g.p(0.25), g.p(0.25)
    g.features.update(["binary"] * binary + ["prepared"] * prepare)
    return g, tree, (ordered, binary, prepare, after)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--server", required=True, help="DSN of the server under test")
    ap.add_argument(
        "--reference", required=True, help="DSN of the PostgreSQL 15 it is compared with"
    )
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--count", type=int, default=2000)
    ap.add_argument("--one", type=int, help="run the query of this seed alone, and print it")
    ap.add_argument("--again", help="run again only the seeds a file written by --json names")
    ap.add_argument("--no-indexes", action="store_true", help="leave the secondary indexes out")
    ap.add_argument("--shrink-seconds", type=float, default=20)
    ap.add_argument("--per-kind", type=int, default=3, help="findings shown for one error message")
    ap.add_argument("--kinds", help="show only these kinds of finding, comma-separated")
    ap.add_argument("--json", help="write the findings here, one a line")
    args = ap.parse_args()
    resource.setrlimit(resource.RLIMIT_AS, (3 << 30, 3 << 30))
    run = Runner(args)
    tally, features = collections.Counter(), collections.Counter()
    shown, refusals = collections.Counter(), collections.Counter()
    seeds = range(args.seed * 1_000_000, args.seed * 1_000_000 + args.count)
    if args.one is not None:
        seeds = [args.one]
    elif args.again:
        with open(args.again) as again:
            seeds = [json.loads(line)["seed"] for line in again]
    out = args.json and open(args.json, "w")  # noqa: SIM115 -- kept open for the run
    started = time.time()
    try:
        # The probe's own check: rows come back, and a difference is seen.
        probe = N("query", "select id, b from t1 order by 1")
        _, _, ref, d = run.check(probe, True, False, False, [])
        if d is not None or ref[0][0] != "ok" or len(ref[0][3]) != 9:
            sys.exit(f"self-check failed: {d} {ref}")
        for seed in seeds:
            g, tree, rest = build(seed)
            sql, params, ref, d = run.check(tree, *rest)
            if args.one is not None:
                print(sql, [(p.kind, p.value) for p in params], *ref, sep="\n")
            features.update(g.features)
            tally["ok" if ref[0][0] == "ok" else f"reference {ref[0][1]}"] += 1
            tally["with rows"] += bool(ref[0][0] == "ok" and ref[0][3])
            if d is None:
                continue
            tally[d[0]] += 1
            quiet = d[0] in ("refused", "data-error")
            if d[0] == "refused":
                refusals[d[1].split(" / reference")[0][:90]] += 1
            if args.kinds and d[0] not in args.kinds.split(","):
                continue
            group = (
                d[0],
                "" if d[0] in ("rows", "order", "types", "names", "typmod") else d[1][:50],
            )
            if group[1] and shown[group] >= (1 if quiet else args.per_kind):
                continue
            tree = run.shrink(tree, *d, rest)
            sql, params, ref, d = run.check(tree, *rest)
            shown[group] += 1
            values = [(p.kind, p.value) for p in params]
            print(
                f"--- {d[0]} seed {seed} {values or ''} {rest[:3]}\n{sql}\n    {d[1][:900]}",
                flush=True,
            )
            if out:
                found = {"seed": seed, "kind": d[0], "detail": d[1], "sql": sql, "params": values}
                out.write(json.dumps(found) + "\n")
                out.flush()
    finally:
        run.close()
    print(f"{len(seeds)} queries in {time.time() - started:.0f}s", dict(tally))
    print("features", dict(features.most_common()))
    print("refusals", dict(refusals.most_common(40)))
    sys.exit(min(100, sum(v for k, v in shown.items() if k[0] not in ("refused", "data-error"))))


if __name__ == "__main__":
    main()
