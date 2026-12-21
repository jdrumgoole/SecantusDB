"""Tests of divergences found while working RP-1234 (a function's CONTEXT
label is fixed when CREATE FUNCTION validates it):

- the session's compile cache is keyed by the routine alone, where
  `plpgsql_compile` keys it by `compute_function_hashkey`: the trigger,
  the input collation and the polymorphic arguments' resolved types.

The expected answers were measured on a private PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.mark.backlog_fixed("RP-1779")
def test_each_compile_key_labels_its_own_compile(dsn: str) -> None:
    """Made with `s1234k` first on the search path: the trigger function
    `g` fires for `t1` there, `fc(text)` is called there, and then, the
    path back to `public`, `fp(anyelement)` is called with an int and an
    enum, `t2` and `t1` fire, and `fc` is called under `COLLATE "C"` and
    without. On PostgreSQL 15.20 each new key compiles, under the path of
    the moment: `fp(1)` finds the compile CREATE made (the validator
    resolves `anyelement` to `int4`), the enum call, `t2`'s trigger and
    the `"C"` call do not. `secantusd-pg` keyed a compile by the routine's
    oid alone, so every call after the first reused its label; it now keys
    it by the trigger, the input collation and the resolved types too."""
    contexts: list[str | None] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists s1234k cascade")
        c.execute("create schema s1234k")
        try:
            c.execute("set search_path = s1234k, public")
            c.execute("create type ty as enum ('a')")
            c.execute(
                "create function fp(x anyelement) returns int language plpgsql "
                "as $$ begin raise notice 'fp'; return 1; end $$"
            )
            c.execute(
                "create function g() returns trigger language plpgsql "
                "as $$ begin raise notice 'g'; return new; end $$"
            )
            c.execute("create table t1(a int)")
            c.execute("create table t2(a int)")
            c.execute("create trigger x1 before insert on t1 for each row execute function g()")
            c.execute("create trigger x2 before insert on t2 for each row execute function g()")
            c.execute(
                "create function fc(x text) returns int language plpgsql "
                "as $$ begin raise notice 'fc'; return 1; end $$"
            )
            c.add_notice_handler(lambda d: contexts.append(d.context))
            c.execute("insert into t1 values (1)")
            c.execute("select fc('a')")
            c.execute("set search_path = public")
            c.execute("select s1234k.fp(1)")
            c.execute("select s1234k.fp('a'::s1234k.ty)")
            c.execute("insert into s1234k.t2 values (1)")
            c.execute("insert into s1234k.t1 values (1)")
            c.execute("""select s1234k.fc('a' collate "C")""")
            c.execute("select s1234k.fc('a')")
        finally:
            c.execute("reset search_path")
            c.execute("drop schema s1234k cascade")
    assert [x for x in contexts if x] == [
        f"PL/pgSQL function {label} line 1 at RAISE"
        for label in [
            "g()",
            "fc(text)",
            "fp(anyelement)",
            "s1234k.fp(anyelement)",
            "s1234k.g()",
            "g()",
            "s1234k.fc(text)",
            "fc(text)",
        ]
    ]
