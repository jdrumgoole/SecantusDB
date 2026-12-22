"""Gap tests of the divergences found while working RP-1106 (a LEFT JOIN
nothing reads, to a view, a CTE or a subquery, is removed).

The expected answers were measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster (2026-11-27). The build before RP-1106 answered
as the one after it.
"""

from __future__ import annotations

from typing import Any

import pytest

from tests.backlog.conftest import pg_answer


@pytest.mark.backlog_fixed("RP-1155")
def test_create_view_with_check_option_refuses_a_row_it_cannot_show(pg: Any) -> None:
    """PostgreSQL reads a view's `WITH (check_option = local)` as `WITH
    LOCAL CHECK OPTION`, so a row the view cannot show is refused
    (`44000`). `secantusd-pg` dropped the options CREATE VIEW was given, and
    inserted the row."""
    pg.execute("drop view if exists rp1155v")
    pg.execute("drop table if exists rp1155t")
    pg.execute("create table rp1155t (a int)")
    pg.execute(
        "create view rp1155v with (check_option = local) as select * from rp1155t where a > 0"
    )
    assert pg_answer(pg, "insert into rp1155v values (-1)") == (
        "err",
        "44000",
        'new row violates check option for view "rp1155v"',
    )


# CREATE VIEW's `WITH (...)` list, validated as `heap_reloptions` validates
# a view's, in the order written, with `WITH CHECK OPTION` appended after it
# (`DefineView`). Measured on a private PostgreSQL 15.20 cluster
# (2026-11-29).
_VIEW_OPTION_ERRORS = [
    (
        "with (check_option) as select * from rp1155s",
        "22023",
        'invalid value for enum option "check_option": true',
    ),
    (
        "with (check_option = maybe) as select * from rp1155s",
        "22023",
        'invalid value for enum option "check_option": maybe',
    ),
    (
        "with (security_barrier = maybe) as select * from rp1155s",
        "22023",
        'invalid value for boolean option "security_barrier": maybe',
    ),
    (
        "with (security_barrier = 'o') as select * from rp1155s",
        "22023",
        'invalid value for boolean option "security_barrier": o',
    ),
    (
        "with (security_invoker = 2) as select * from rp1155s",
        "22023",
        'invalid value for boolean option "security_invoker": 2',
    ),
    ("with (foo = 1) as select * from rp1155s", "22023", 'unrecognized parameter "foo"'),
    (
        "with (security_barrier, security_barrier = false) as select * from rp1155s",
        "22023",
        'parameter "security_barrier" specified more than once',
    ),
    (
        "with (check_option = local) as select * from rp1155s where a > 0"
        " with cascaded check option",
        "22023",
        'parameter "check_option" specified more than once',
    ),
    (
        "with (check_option = local) as select distinct a from rp1155s",
        "0A000",
        "WITH CHECK OPTION is supported only on automatically updatable views",
    ),
]


@pytest.mark.backlog_fixed("RP-1155")
@pytest.mark.parametrize(("tail", "code", "message"), _VIEW_OPTION_ERRORS)
def test_create_view_refuses_an_option_postgresql_refuses(
    pg: Any, tail: str, code: str, message: str
) -> None:
    """Each of these CREATE VIEW options is refused as PostgreSQL refuses
    it; `secantusd-pg` accepted them all, reading none."""
    pg.execute("drop view if exists rp1155o")
    pg.execute("drop table if exists rp1155s")
    pg.execute("create table rp1155s (a int)")
    assert pg_answer(pg, f"create view rp1155o {tail}") == ("err", code, message)


@pytest.mark.backlog_fixed("RP-1155")
def test_create_view_with_security_invoker_reads_as_the_caller(pg: Any) -> None:
    """`WITH (security_invoker = true)` at CREATE makes the view read its
    table with the caller's privileges (42501 for a role granted only the
    view), and `CREATE OR REPLACE` without it puts the owner's back."""
    pg.execute("reset role")
    pg.execute("drop view if exists rp1155iv")
    pg.execute("drop table if exists rp1155i")
    pg.execute("drop role if exists rp1155r")
    pg.execute("create role rp1155r")
    pg.execute("create table rp1155i (a int)")
    pg.execute("create view rp1155iv with (security_invoker = true) as select * from rp1155i")
    pg.execute("grant select on rp1155iv to rp1155r")
    pg.execute("set role rp1155r")
    try:
        assert pg_answer(pg, "select * from rp1155iv") == (
            "err",
            "42501",
            "permission denied for table rp1155i",
        )
        pg.execute("reset role")
        pg.execute("create or replace view rp1155iv as select * from rp1155i")
        pg.execute("set role rp1155r")
        assert pg_answer(pg, "select * from rp1155iv") == ("ok", [])
    finally:
        pg.execute("reset role")
        pg.execute("drop view if exists rp1155iv")
        pg.execute("drop table if exists rp1155i")
        pg.execute("drop role if exists rp1155r")


@pytest.mark.backlog_fixed("RP-1156")
def test_a_views_options_are_its_reloptions(pg: Any) -> None:
    """PostgreSQL shows a view's options in `pg_class.reloptions`:
    `{security_barrier=true}` after `ALTER VIEW ... SET
    (security_barrier)`. `secantusd-pg` answered NULL for every user view."""
    pg.execute("drop view if exists rp1156w")
    pg.execute("drop table if exists rp1156t")
    pg.execute("create table rp1156t (a int)")
    pg.execute("create view rp1156w as select * from rp1156t")
    pg.execute("alter view rp1156w set (security_barrier)")
    assert pg_answer(pg, "select reloptions from pg_class where relname = 'rp1156w'") == (
        "ok",
        [(["security_barrier=true"],)],
    )


def _view_reloptions(pg: Any, view: str) -> Any:
    return pg_answer(pg, f"select reloptions from pg_class where relname = '{view}'")


@pytest.mark.backlog_fixed("RP-1156")
def test_a_views_reloptions_keep_the_order_and_text_they_were_set_in(pg: Any) -> None:
    """`transformRelOptions` keeps the options a SET does not name in their
    order and appends the new ones, each value the text it was written as;
    a RESET of every option leaves NULL, and CREATE OR REPLACE replaces the
    list. Measured on a private PostgreSQL 15.20 cluster (2026-11-29);
    `secantusd-pg` answered NULL for each."""
    pg.execute("drop view if exists rp1156o")
    pg.execute("drop view if exists rp1156c")
    pg.execute("drop table if exists rp1156u")
    pg.execute("create table rp1156u (a int)")
    pg.execute(
        "create view rp1156o with (security_barrier = 'on', check_option = LOCAL)"
        " as select * from rp1156u"
    )
    assert _view_reloptions(pg, "rp1156o") == (
        "ok",
        [(["security_barrier=on", "check_option=local"],)],
    )
    pg.execute("alter view rp1156o set (security_barrier = false)")
    assert _view_reloptions(pg, "rp1156o") == (
        "ok",
        [(["check_option=local", "security_barrier=false"],)],
    )
    pg.execute("alter view rp1156o set (check_option = cascaded, security_invoker = yes)")
    assert _view_reloptions(pg, "rp1156o") == (
        "ok",
        [(["security_barrier=false", "check_option=cascaded", "security_invoker=yes"],)],
    )
    pg.execute("alter view rp1156o reset (check_option)")
    assert _view_reloptions(pg, "rp1156o") == (
        "ok",
        [(["security_barrier=false", "security_invoker=yes"],)],
    )
    pg.execute("alter view rp1156o reset (security_barrier, security_invoker)")
    assert _view_reloptions(pg, "rp1156o") == ("ok", [(None,)])
    pg.execute(
        "create view rp1156c with (security_invoker) as select * from rp1156u where a > 0"
        " with local check option"
    )
    assert _view_reloptions(pg, "rp1156c") == (
        "ok",
        [(["security_invoker=true", "check_option=local"],)],
    )
    pg.execute(
        "create or replace view rp1156c as select * from rp1156u where a > 0"
        " with cascaded check option"
    )
    assert _view_reloptions(pg, "rp1156c") == ("ok", [(["check_option=cascaded"],)])
    pg.execute("alter table rp1156c set (security_barrier = 1)")
    pg.execute("alter view rp1156c rename to rp1156r")
    assert _view_reloptions(pg, "rp1156r") == (
        "ok",
        [(["check_option=cascaded", "security_barrier=1"],)],
    )
    pg.execute("drop view rp1156r")


@pytest.mark.backlog_fixed("RP-1336")
def test_alter_view_reset_is_as_transformreloptions_reads_it(pg: Any) -> None:
    """`ALTER VIEW ... RESET` of a name the view does not carry removes
    nothing and is no error, recognized or not, and a RESET with a value is
    refused (42601), as `transformRelOptions` reads them on PostgreSQL 15.20
    (2026-11-29). `secantusd-pg` refused `nope` as unrecognized (22023) and
    ignored the value."""
    pg.execute("drop view if exists rp1336v")
    pg.execute("drop table if exists rp1336t")
    pg.execute("create table rp1336t (a int)")
    pg.execute("create view rp1336v with (security_barrier = 'TRUE') as select * from rp1336t")
    assert pg_answer(pg, "alter view rp1336v reset (security_barrier = true)") == (
        "err",
        "42601",
        "RESET must not include values for parameters",
    )
    assert pg_answer(pg, "alter view rp1336v reset (nope, check_option)") == (
        "ok",
        "ALTER VIEW",
    )
    assert _view_reloptions(pg, "rp1336v") == ("ok", [(["security_barrier=TRUE"],)])


def _rp1106_tables(pg: Any) -> None:
    for t in ("rp1106e", "rp1106k"):
        pg.execute(f"drop table if exists {t}")
        pg.execute(f"create table {t} (a int primary key, b text)")
        pg.execute(f"insert into {t} values (1, 'x'), (2, 'y')")


@pytest.mark.backlog_fixed("RP-1684")
@pytest.mark.parametrize(
    "query",
    [
        "with rp1106k as (select * from rp1106k) select a + 0 from rp1106k order by 1",
        "with rp1106k as (select a from rp1106k) select a from rp1106k order by a",
        "with x as (select a from rp1106k), rp1106k as (select a from x)"
        " select a + 0 from rp1106k order by 1",
    ],
)
def test_a_cte_named_as_the_table_it_reads(query: str, pg: Any) -> None:
    """A plain WITH's query sees the CTEs before it, never itself
    (`transformWithClause`), so it reads the table. `secantusd-pg` typed the
    CTE by its own query without end: the stack overflowed and the server
    aborted, every session with it."""
    _rp1106_tables(pg)
    assert pg_answer(pg, query) == ("ok", [(1,), (2,)])


@pytest.mark.backlog_fixed("RP-1685")
@pytest.mark.parametrize(
    "query",
    [
        "select s.a, count(*) from rp1106e e cross join (select 1 as a) s group by e.b",
        "select s.a, max(e.a) from rp1106e e cross join (select 1 as a) s",
    ],
)
def test_explain_refuses_an_ungrouped_one_row_column(query: str, pg: Any) -> None:
    """EXPLAIN put the one-row subquery's constant in its column's place
    before the query was checked, so it planned what PostgreSQL 15.20
    refuses."""
    _rp1106_tables(pg)
    assert pg_answer(pg, "explain " + query) == (
        "err",
        "42803",
        'column "s.a" must appear in the GROUP BY clause or be used in an aggregate function',
    )


@pytest.mark.backlog_fixed("RP-1686")
@pytest.mark.parametrize(
    "query",
    [
        "select k.b, count(*) from rp1106e e join rp1106k k on k.a = e.a group by e.b",
        "select k.b, count(*) from rp1106e e, rp1106k k where k.a = e.a group by e.b",
        "select upper(k.b), count(*) from rp1106e e join rp1106k k on k.a = e.a group by e.b",
        "select count(*) from rp1106e e join rp1106k k on k.a = e.a group by e.b having k.b = 'x'",
    ],
)
def test_an_ungrouped_column_of_a_join_is_named_by_its_relation(query: str, pg: Any) -> None:
    """The message named the join's internal source (`column
    ".join.0.k.b"`); PostgreSQL 15.20 names the relation."""
    _rp1106_tables(pg)
    assert pg_answer(pg, query) == (
        "err",
        "42803",
        'column "k.b" must appear in the GROUP BY clause or be used in an aggregate function',
    )


@pytest.mark.backlog_fixed("RP-1687")
def test_a_joins_condition_is_analysed(pg: Any) -> None:
    """PostgreSQL 15.20 (a private cluster) refuses each of these;
    `secantusd-pg` returned every row of the outer side (RP-1687). A
    WHERE's reference to a column a FROM subquery does not output, and one
    to a name its alias list replaced, were answered too."""
    _rp1106_tables(pg)
    answers = [
        pg_answer(pg, "select e.b from rp1106e e left join " + join)
        for join in (
            "(select distinct a from rp1106k) s on s.nosuch = e.a",
            "rp1106k k on k.a",
            "(select a from rp1106k) s on s.a = e.a where s.nosuch = 1",
            "(select a as z, b from rp1106k) s(y) on s.a = e.a",
        )
    ]
    answers.append(pg_answer(pg, "select e.b from rp1106e e natural left join (select 'x' as a) s"))
    assert answers == [
        ("err", "42703", "column s.nosuch does not exist"),
        ("err", "42804", "argument of JOIN/ON must be type boolean, not type integer"),
        ("err", "42703", "column s.nosuch does not exist"),
        ("err", "42703", "column s.a does not exist"),
        ("err", "42804", "JOIN/USING types integer and text cannot be matched"),
    ]
    # What PostgreSQL accepts still runs.
    assert pg_answer(
        pg, "select e.b from rp1106e e join (select a as z, b from rp1106k) s(y) on s.y = e.a"
    ) == ("ok", [("x",), ("y",)])
    assert pg_answer(pg, "select e.b from rp1106e e natural join (select 1.5 as a) s") == (
        "ok",
        [],
    )
