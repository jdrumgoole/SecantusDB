"""Divergences found while giving `btree_gin`'s types their GIN pages
(RP-287, 2026-11-30), each measured on a fresh private PostgreSQL 15.20
cluster with the same statements.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import pg_answer


def _size(pg: Any, typ: str, value: str) -> tuple:
    """The heap pages of 5,000 rows, and of a B-tree over them."""
    pg.execute("begin")
    try:
        for s in (
            f"create table rp287_h (a {typ})",
            f"insert into rp287_h select {value} from generate_series(1, 5000) g",
            "create index rp287_hi on rp287_h (a)",
        ):
            got = pg_answer(pg, s)
            if got[0] == "err":
                return got
        return pg_answer(
            pg, "select pg_relation_size('rp287_h') / 8192, pg_relation_size('rp287_hi') / 8192"
        )
    finally:
        pg.execute("rollback")


#: Each case: its type, a row's value, and the heap's and index's pages.
HEAPS: dict[str, tuple[str, str, int, int]] = {
    "inet": ("inet", "('10.0.0.' || g % 256)::inet", 23, 7),
    "inet6": ("inet", "('2001:db8::' || to_hex(g))::inet", 32, 27),
    "cidr": ("cidr", "('10.0.' || g % 256 || '.0/24')::cidr", 23, 7),
    "bit": ("bit(40)", "g::bit(40)", 28, 22),
    "varbit": ("varbit", "repeat('1', g % 90)::varbit", 26, 7),
    "numeric": ("numeric", "(g * 10)::numeric", 23, 16),
    "numeric_wide": ("numeric", "(repeat('12345678', 6) || g)::numeric", 37, 33),
    "numeric_array": ("numeric[]", "array[g, g / 7.0]::numeric[]", 46, 43),
    "jsonb_array": ("jsonb[]", "array[jsonb_build_object('a', g)]", 52, 49),
    "bytea_array": ("bytea[]", "array[decode(md5(g::text), 'hex')]", 47, 43),
    "inet_array": ("inet[]", "array[('10.0.0.' || g % 256)::inet, '::1']", 57, 55),
    "bit_array": ("bit(13)[]", "array[g::bit(13), (g + 1)::bit(13)]", 47, 43),
    "bpchar_array": ("char(9)[]", "array['a', substr(md5(g::text), 1, 5)]::char(9)[]", 52, 49),
    "text_array": ("text[]", "array[substr(md5(g::text), 1, 5)]", 42, 38),
}


@pytest.mark.backlog_fixed("RP-1506")
@pytest.mark.parametrize("name", sorted(HEAPS))
def test_a_value_takes_its_datums_size_in_the_heap(pg: Any, name: str) -> None:
    """A tuple's length was read from the value's text for an `inet`, a
    `cidr` and a `bit` string, and from a Decimal128's exponent form for a
    `numeric` (`1.1E+2`, 110). An array of a varlena type other than `text`
    was sized from its elements' text, and an array's last element was not
    padded (`construct_md_array`)."""
    typ, value, heap, index = HEAPS[name]
    assert _size(pg, typ, value) == ("ok", [(heap, index)])


@pytest.mark.backlog_fixed("RP-1506")
def test_a_macaddr8_is_passed_by_reference(pg: Any) -> None:
    """A `macaddr8` is 8 bytes long but `typbyval` is false, so a sort of
    one holds its tuples. Here it was a datum sort holding none (49kB)."""
    pg.execute("begin")
    try:
        pg.execute("create table rp287_ms (a macaddr8)")
        pg.execute(
            "insert into rp287_ms select substr(md5(g::text), 1, 16)::macaddr8"
            " from generate_series(1, 2000) g"
        )
        got = pg_answer(
            pg,
            "explain (analyze, costs off, timing off, summary off)"
            " select a from rp287_ms order by a",
        )
    finally:
        pg.execute("rollback")
    assert got[0] == "ok", got
    assert [r[0].strip() for r in got[1] if "Memory" in r[0]] == [
        "Sort Method: quicksort  Memory: 142kB"
    ]


@pytest.mark.backlog_fixed("RP-1504")
def test_pg_locks_lists_predicate_locks(pg: Any) -> None:
    """`pg_locks` has a `SIReadLock` row for each predicate lock
    (`GetPredicateLockStatusData`); it had none."""
    pg.execute("create table rp287_l (a int)")
    try:
        pg.execute("insert into rp287_l values (1)")
        pg.execute("begin isolation level serializable")
        pg.execute("select * from rp287_l")
        got = pg_answer(
            pg,
            "select locktype, relation = 'rp287_l'::regclass, page, tuple,"
            " pid = pg_backend_pid(), granted, fastpath"
            " from pg_locks where mode = 'SIReadLock'",
        )
        pg.execute("rollback")
    finally:
        pg.execute("drop table rp287_l")
    assert got == ("ok", [("relation", True, None, None, True, True, False)])


CALLS = {
    "a named argument in ARRAY[]": (
        "select array[make_date(year => 2020, month => 1, day => 2)]::text",
        "{2020-01-02}",
    ),
    "an operator's function in ARRAY[]": ("select array[int4pl(1, 2)]::text", "{3}"),
    "a cast in call form in ARRAY[]": (
        "select array[date('2020-01-02')]::text",
        "{2020-01-02}",
    ),
    "a named argument in VALUES": (
        "values (make_date(year => 2020, month => 1, day => 2)::text)",
        "2020-01-02",
    ),
    "a named argument in xmlelement": (
        "select xmlelement(name a, make_interval(secs => 5))::text",
        "<a>00:00:05</a>",
    ),
    "a named argument in FILTER": (
        "select (count(*) filter (where make_interval(secs => g) > '1 s'))::text"
        " from generate_series(1, 2) g",
        "1",
    ),
    "a named argument in a window's ORDER BY": (
        "select (count(*) over (order by make_interval(secs => g)))::text"
        " from generate_series(1, 1) g",
        "1",
    ),
    "a named argument in DISTINCT ON": (
        "select distinct on (make_interval(secs => g)) g::text from generate_series(1, 1) g",
        "1",
    ),
}


@pytest.mark.backlog_fixed("RP-1505")
@pytest.mark.parametrize("name", sorted(CALLS))
def test_a_call_is_rewritten_wherever_it_is_written(pg: Any, name: str) -> None:
    """A built-in called with a named argument, an operator's function and a
    cast in call form were refused (42883, 0A000) in these places."""
    sql, expected = CALLS[name]
    assert pg_answer(pg, sql) == ("ok", [(expected,)])
