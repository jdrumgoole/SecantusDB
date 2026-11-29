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


@pytest.mark.backlog("RP-1156")
def test_a_views_options_are_its_reloptions(pg: Any) -> None:
    """PostgreSQL shows a view's options in `pg_class.reloptions`:
    `{security_barrier=true}` after `ALTER VIEW ... SET
    (security_barrier)`. `secantusd-pg` answers NULL for every user view."""
    pg.execute("drop view if exists rp1156w")
    pg.execute("drop table if exists rp1156t")
    pg.execute("create table rp1156t (a int)")
    pg.execute("create view rp1156w as select * from rp1156t")
    pg.execute("alter view rp1156w set (security_barrier)")
    assert pg_answer(pg, "select reloptions from pg_class where relname = 'rp1156w'") == (
        "ok",
        [(["security_barrier=true"],)],
    )
