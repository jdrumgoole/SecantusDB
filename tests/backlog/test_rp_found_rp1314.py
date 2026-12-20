"""RP-1314 (an equality a join's ON repeats was a second hash clause; fixed)
beyond its plans in `test_rp_explain_costs.py`: the repeats that must be
kept, as dropping one would hide an error or read another column, and the
gaps in name resolution found beside them.

The expected answers were measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster on 2026-12-01.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = [
    "drop table if exists e1314, k1314, f1314",
    "create table e1314 (a int, b text)",
    "create table k1314 (a int primary key, b text)",
    "create table f1314 (a int, b text)",
    "insert into e1314 select g, 'v' || g % 10 from generate_series(1, 20) g",
    "insert into k1314 select g, 'v' || g % 10 from generate_series(1, 20) g",
    "insert into f1314 select g, 'v' || g % 10 from generate_series(1, 10) g",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    dsn = _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
    yield dsn
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(_SETUP[0])


def _ask(dsn: str, sql: str) -> Any:
    """The rows of `sql`, or its error's SQLSTATE, message and hint."""
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            return c.execute(sql).fetchall()
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary, e.diag.message_hint)


_HIDDEN = (
    "42P01",
    'invalid reference to FROM-clause entry for table "e"',
    'There is an entry for table "e", but it cannot be referenced from this part of the query.',
)


@pytest.mark.backlog_fixed("RP-1417")
@pytest.mark.parametrize(
    ("sql", "answer"),
    [
        # A join's alias hides its tables from what is above it.
        (
            "select 1 from (e1314 e join k1314 k on e.a = k.a) as j join f1314 f on e.a = k.a",
            _HIDDEN,
        ),
        ("select 1 from (e1314 e join k1314 k on e.a = k.a) as j where e.a = k.a", _HIDDEN),
        # A bare name can be ambiguous above the ON that reads it.
        (
            "select 1 from (select 1 as z) s join (select 1 as y) t on z = y"
            " join (select 1 as z) u on z = y",
            ("42702", 'column reference "z" is ambiguous', None),
        ),
        (
            "select 1 from (select 1 as z) s join (select 1 as y) t on z = y"
            " join (select 1 as z) u on true where z = y",
            ("42702", 'column reference "z" is ambiguous', None),
        ),
    ],
)
def test_a_repeat_out_of_view_keeps_its_error(dsn: str, sql: str, answer: Any) -> None:
    """An equality repeated where its names mean something else is not
    dropped with its error."""
    assert _ask(dsn, sql) == answer


@pytest.mark.backlog_fixed("RP-1417")
@pytest.mark.parametrize(
    ("sql", "answer"),
    [
        # The WHERE's equality filters a NULL-extended row the ON's keeps.
        (
            "select count(*) from e1314 e left join f1314 f on e.a = f.a and e.a = f.a",
            [(20,)],
        ),
        (
            "select count(*) from e1314 e left join f1314 f on e.a = f.a where e.a = f.a",
            [(10,)],
        ),
        (
            "select count(*) from e1314 e full join f1314 f on e.a = f.a + 5 where e.a = f.a + 5",
            [(10,)],
        ),
        # An ON below a FULL join holds of none of its NULL-extended rows.
        (
            "select count(*) from (f1314 f join k1314 k on f.a = k.a)"
            " full join e1314 e on e.a = k.a + 5",
            [(20,)],
        ),
        (
            "select count(*) from (f1314 f join k1314 k on f.a = k.a)"
            " full join e1314 e on e.a = k.a + 5 where f.a = k.a",
            [(10,)],
        ),
        (
            "select count(*) from (f1314 f join k1314 k on f.a = k.a)"
            " right join e1314 e on e.a = k.a where f.a = k.a",
            [(10,)],
        ),
    ],
)
def test_a_repeat_above_an_outer_join_is_applied(dsn: str, sql: str, answer: Any) -> None:
    """A repeat above an outer join still filters the rows it NULL-extends."""
    assert _ask(dsn, sql) == answer


@pytest.mark.backlog_fixed("RP-1636")
@pytest.mark.parametrize(
    "sql",
    [
        "select 1 from e1314 e join k1314 k on e.a = k.a, f1314 f join k1314 k2 on e.a = k2.a",
        "select 1 from (e1314 e join k1314 k on e.a = k.a)"
        " join (f1314 f join k1314 k2 on e.a = k2.a) on true",
    ],
)
def test_a_sibling_items_name_is_an_invalid_reference(dsn: str, sql: str) -> None:
    """42P01 for a name another FROM item had said so, with a HINT."""
    assert _ask(dsn, sql) == _HIDDEN


@pytest.mark.backlog_fixed("RP-1637")
def test_an_on_names_the_outer_table_a_later_item_shadows(dsn: str) -> None:
    """The inner ON's `e` was read as the outer query's, the only one in view there."""
    sql = (
        "select e.a, (select count(*) from (f1314 f join k1314 k on e.a = k.a)"
        " join (select 7 as a) e on e.a = k.a) from e1314 e where e.a in (7, 8) order by 1"
    )
    assert _ask(dsn, sql) == [(7, 10), (8, 0)]
