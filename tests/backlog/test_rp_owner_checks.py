"""Regression tests of RP-1655: who may change, drop or grant on a relation.

PostgreSQL 15's ownership checks (`pg_class_ownercheck`, `aclcheck_error
(ACLCHECK_NOT_OWNER)`) at each statement's own point in its order -- ALTER /
RENAME / SET SCHEMA, DROP (the schema's owner too), CREATE INDEX / RULE /
POLICY / STATISTICS, COMMENT ON, REINDEX, CLUSTER, REFRESH, LOCK TABLE's
privileges, CREATE TRIGGER's TRIGGER privilege, and ANALYZE / VACUUM
skipping with a WARNING -- and its GRANT / REVOKE model: one grantor per
statement (`select_best_grantor`), only what that grantor holds grant
options for (`restrict_and_check_grant`), on that grantor's own items, with
each item's grantor shown in the ACL.

Every answer was measured on a private PostgreSQL 15.20 cluster, as the
statement's `(sqlstate, message, position, detail)` or its command tag, and
the notices it raised; each statement runs after its setup in a transaction
that is rolled back. The ACLs are read back as the superuser.
"""

from __future__ import annotations

from collections.abc import Iterator
from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


OWNER_SETUP = (
    "create role u1655",
    "create role grp1655",
    "create schema s1655",
    "create table t (x int, y int, constraint c check (x > 0))",
    "create index ti on t (x)",
    "create view v as select 1 as x",
    "create materialized view mv as select 1 as x",
    "create sequence sq",
    "create table pt (a int) partition by list (a)",
    "create table s1655.ts (x int)",
    "create rule r1 as on insert to t do instead nothing",
    "create function trgf() returns trigger language plpgsql as $$begin return new; end$$",
    "create trigger trg before insert on t for each row execute function trgf()",
    "create policy p on t",
    "create statistics st on x, y from t",
    "grant usage on schema s1655 to u1655",
    "alter schema s1655 owner to u1655",
)

OWNER_EXPECTED = {
    "drop table t": (("42501", "must be owner of table t", None, None), []),
    "drop table if exists t": (("42501", "must be owner of table t", None, None), []),
    "drop table v": (("42809", '"v" is not a table', None, None), []),
    "drop view v": (("42501", "must be owner of view v", None, None), []),
    "drop materialized view mv": (
        ("42501", "must be owner of materialized view mv", None, None),
        [],
    ),
    "drop index ti": (("42501", "must be owner of index ti", None, None), []),
    "drop sequence sq": (("42501", "must be owner of sequence sq", None, None), []),
    "drop table pt": (("42501", "must be owner of table pt", None, None), []),
    "drop table s1655.ts": ("DROP TABLE", []),
    "drop table t, v": (("42501", "must be owner of table t", None, None), []),
    "alter table t add column z int": (("42501", "must be owner of table t", None, None), []),
    "alter table t drop column y": (("42501", "must be owner of table t", None, None), []),
    "alter table t alter column x set default 1": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "alter table t alter column x type bigint": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "alter table t rename to z": (("42501", "must be owner of table t", None, None), []),
    "alter table t rename column x to z": (("42501", "must be owner of table t", None, None), []),
    "alter table t rename constraint c to c2": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "alter table t set schema s1655": (("42501", "must be owner of table t", None, None), []),
    "alter table t owner to u1655": (("42501", "must be owner of table t", None, None), []),
    "alter table t enable row level security": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "alter table t set (fillfactor = 50)": (("42501", "must be owner of table t", None, None), []),
    "alter table t cluster on ti": (("42501", "must be owner of table t", None, None), []),
    "alter table t replica identity full": (("42501", "must be owner of table t", None, None), []),
    "alter table t disable trigger all": (("42501", "must be owner of table t", None, None), []),
    "alter table t add constraint c3 check (y > 0)": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "alter table if exists t add column z int": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "alter table v add column z int": (("42501", "must be owner of view v", None, None), []),
    "alter table nosuch add column z int": (
        ("42P01", 'relation "nosuch" does not exist', None, None),
        [],
    ),
    "alter view v rename to w": (("42501", "must be owner of view v", None, None), []),
    "alter view v alter column x set default 1": (
        ("42501", "must be owner of view v", None, None),
        [],
    ),
    "alter view v owner to u1655": (("42501", "must be owner of view v", None, None), []),
    "alter index ti rename to tj": (("42501", "must be owner of index ti", None, None), []),
    "alter index ti set (fillfactor = 50)": (
        ("42501", "must be owner of index ti", None, None),
        [],
    ),
    "alter sequence sq restart": (("42501", "must be owner of sequence sq", None, None), []),
    "alter sequence sq rename to sq2": (("42501", "must be owner of sequence sq", None, None), []),
    "alter materialized view mv rename to mw": (
        ("42501", "must be owner of materialized view mv", None, None),
        [],
    ),
    "create index on t (x)": (("42501", "must be owner of table t", None, None), []),
    "create index on v (x)": (("42501", "must be owner of view v", None, None), []),
    "create statistics st2 on x, y from t": (("42501", "must be owner of table t", None, None), []),
    "alter statistics st rename to st3": (
        ("42501", "must be owner of statistics object st", None, None),
        [],
    ),
    "drop statistics st": (("42501", "must be owner of statistics object st", None, None), []),
    "create policy p2 on t": (("42501", "must be owner of table t", None, None), []),
    "alter policy p on t rename to p3": (("42501", "must be owner of table t", None, None), []),
    "alter policy p on t using (true)": (("42501", "must be owner of table t", None, None), []),
    "drop policy p on t": (("42501", "must be owner of relation t", None, None), []),
    "comment on table t is 'x'": (("42501", "must be owner of table t", None, None), []),
    "comment on column t.x is 'x'": (("42501", "must be owner of relation t", None, None), []),
    "comment on index ti is 'x'": (("42501", "must be owner of index ti", None, None), []),
    "comment on view v is 'x'": (("42501", "must be owner of view v", None, None), []),
    "comment on sequence sq is 'x'": (("42501", "must be owner of sequence sq", None, None), []),
    "comment on materialized view mv is 'x'": (
        ("42501", "must be owner of materialized view mv", None, None),
        [],
    ),
    "comment on constraint c on t is 'x'": (
        ("42501", "must be owner of relation t", None, None),
        [],
    ),
    "comment on rule r1 on t is 'x'": (("42501", "must be owner of relation t", None, None), []),
    "comment on trigger trg on t is 'x'": (
        ("42501", "must be owner of relation t", None, None),
        [],
    ),
    "comment on policy p on t is 'x'": (("42501", "must be owner of relation t", None, None), []),
    "comment on statistics st is 'x'": (
        ("42501", "must be owner of statistics object st", None, None),
        [],
    ),
    "create rule r as on insert to t do instead nothing": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "create rule r as on insert to v do instead nothing": (
        ("42501", "must be owner of view v", None, None),
        [],
    ),
    "alter rule r1 on t rename to r2": (("42501", "must be owner of table t", None, None), []),
    "drop rule r1 on t": (("42501", "must be owner of relation t", None, None), []),
    "create trigger trg2 before insert on t for each row execute function trgf()": (
        ("42501", "permission denied for table t", None, None),
        [],
    ),
    "alter trigger trg on t rename to trg3": (
        ("42501", "must be owner of table t", None, None),
        [],
    ),
    "drop trigger trg on t": (("42501", "must be owner of relation t", None, None), []),
    "cluster t using ti": (("42501", "must be owner of table t", None, None), []),
    "reindex table t": (("42501", "must be owner of table t", None, None), []),
    "reindex index ti": (("42501", "must be owner of index ti", None, None), []),
    "refresh materialized view mv": (
        ("42501", "must be owner of materialized view mv", None, None),
        [],
    ),
    "analyze t": (
        "ANALYZE",
        [("WARNING", "01000", 'skipping "t" --- only table or database owner can analyze it')],
    ),
    "truncate t": (("42501", "permission denied for table t", None, None), []),
    "lock table t": (("42501", "permission denied for table t", None, None), []),
    "create table ch () inherits (t)": (
        ("42501", "permission denied for schema public", "14", None),
        [],
    ),
    "create table pc partition of pt for values in (1)": (
        ("42501", "permission denied for schema public", "14", None),
        [],
    ),
    "grant select on t to public": (("42501", "permission denied for table t", None, None), []),
    "revoke select on t from public": (("42501", "permission denied for table t", None, None), []),
}

GRANT_SETUP = (
    "create role ga",
    "create role gb",
    "create role gc",
    "create table gt (x int, y int)",
    "create view gv as select x from gt",
    "create sequence gs",
    "create function gf() returns int language sql as 'select 1'",
    "create schema gsch",
    "grant select on gt to ga with grant option",
    "grant insert on gt to ga",
    "grant update on gt to gc",
    "grant usage on sequence gs to ga with grant option",
    "grant select on gv to ga",
    "grant usage on schema gsch to gc",
    "grant select (y) on gt to gc with grant option",
)

ACL_QUERIES = {
    "gt": "select relacl::text from pg_class where relname='gt'",
    "gv": "select relacl::text from pg_class where relname='gv'",
    "gs": "select relacl::text from pg_class where relname='gs'",
    "gf": "select proacl::text from pg_proc where proname='gf'",
    "gsch": "select nspacl::text from pg_namespace where nspname='gsch'",
    "col": "select attname||':'||coalesce(attacl::text,'') from pg_attribute where "
    "attrelid='gt'::regclass and attnum>0 order by attnum",
}

GRANT_CASES = [
    ("ga", "grant select on gt to gb", "gt"),
    ("ga", "grant select, insert on gt to gb", "gt"),
    ("ga", "grant insert on gt to gb", "gt"),
    ("ga", "grant all on gt to gb", "gt"),
    ("gb", "grant select on gt to gc", "gt"),
    ("gc", "grant select on gt to gb", "gt"),
    ("gc", "revoke update on gt from gc", "gt"),
    ("ga", "revoke select on gt from gb", "gt"),
    ("ga", "revoke insert on gt from ga", "gt"),
    ("ga", "grant select (x) on gt to gb", "col"),
    ("gb", "grant select (x) on gt to gc", "col"),
    ("gc", "grant select (y) on gt to gb", "col"),
    ("gc", "grant select (x) on gt to gb", "col"),
    ("gc", "grant select (x, y) on gt to gb", "col"),
    ("postgres", "revoke grant option for select on gt from ga", "gt"),
    ("postgres", "revoke grant option for select (y) on gt from gc", "col"),
    ("postgres", "grant select (x) on gt to gb with grant option", "col"),
    ("ga", "grant usage on sequence gs to gb", "gs"),
    ("gb", "grant usage on sequence gs to gc", "gs"),
    ("ga", "grant select on sequence gs to gb", "gs"),
    ("gb", "grant execute on function gf() to gc", "gf"),
    ("gb", "revoke execute on function gf() from public", "gf"),
    ("gc", "grant usage on schema gsch to gb", "gsch"),
    ("gb", "grant usage on schema gsch to gc", "gsch"),
    ("gb", "grant create on schema gsch to gb", "gsch"),
    ("ga", "grant select on gv to gb", "gv"),
    ("gb", "grant select on gv to gc", "gv"),
    ("ga", "grant select on all tables in schema public to gb", "gt"),
]

GRANT_EXPECTED = {
    "ga: grant select on gt to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres,gb=r/ga}']",
        [],
    ),
    "ga: grant select, insert on gt to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres,gb=r/ga}']",
        [("WARNING", "01007", 'not all privileges were granted for "gt"')],
    ),
    "ga: grant insert on gt to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for "gt"')],
    ),
    "ga: grant all on gt to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres,gb=r/ga}']",
        [],
    ),
    "gb: grant select on gt to gc": ("('42501', 'permission denied for table gt')", []),
    "gc: grant select on gt to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for "gt"')],
    ),
    "gc: revoke update on gt from gc": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres}']",
        [
            ("WARNING", "01006", 'no privileges could be revoked for "gt"'),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "tableoid" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "cmax" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "xmax" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "cmin" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "xmin" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "ctid" of relation "gt"',
            ),
            ("WARNING", "01006", 'no privileges could be revoked for column "x" of relation "gt"'),
            ("WARNING", "01006", 'no privileges could be revoked for column "y" of relation "gt"'),
        ],
    ),
    "ga: revoke select on gt from gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres}']",
        [],
    ),
    "ga: revoke insert on gt from ga": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres}']",
        [
            ("WARNING", "01006", 'no privileges could be revoked for "gt"'),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "tableoid" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "cmax" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "xmax" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "cmin" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "xmin" of relation "gt"',
            ),
            (
                "WARNING",
                "01006",
                'no privileges could be revoked for column "ctid" of relation "gt"',
            ),
            ("WARNING", "01006", 'no privileges could be revoked for column "x" of relation "gt"'),
            ("WARNING", "01006", 'no privileges could be revoked for column "y" of relation "gt"'),
        ],
    ),
    "ga: grant select (x) on gt to gb": ("OK ['x:{gb=r/ga}', 'y:{gc=r*/postgres}']", []),
    "gb: grant select (x) on gt to gc": (
        "('42501', 'permission denied for column \"x\" of relation \"gt\"')",
        [],
    ),
    "gc: grant select (y) on gt to gb": ("OK ['x:', 'y:{gc=r*/postgres,gb=r/gc}']", []),
    "gc: grant select (x) on gt to gb": (
        "OK ['x:', 'y:{gc=r*/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for column "x" of relation "gt"')],
    ),
    "gc: grant select (x, y) on gt to gb": (
        "OK ['x:', 'y:{gc=r*/postgres,gb=r/gc}']",
        [("WARNING", "01007", 'no privileges were granted for column "x" of relation "gt"')],
    ),
    "postgres: revoke grant option for select on gt from ga": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar/postgres,gc=w/postgres}']",
        [],
    ),
    "postgres: revoke grant option for select (y) on gt from gc": (
        "OK ['x:', 'y:{gc=r/postgres}']",
        [],
    ),
    "postgres: grant select (x) on gt to gb with grant option": (
        "OK ['x:{gb=r*/postgres}', 'y:{gc=r*/postgres}']",
        [],
    ),
    "ga: grant usage on sequence gs to gb": (
        "OK ['{postgres=rwU/postgres,ga=U*/postgres,gb=U/ga}']",
        [],
    ),
    "gb: grant usage on sequence gs to gc": ("('42501', 'permission denied for sequence gs')", []),
    "ga: grant select on sequence gs to gb": (
        "OK ['{postgres=rwU/postgres,ga=U*/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for "gs"')],
    ),
    "gb: grant execute on function gf() to gc": (
        "OK ['{=X/postgres,postgres=X/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for "gf"')],
    ),
    "gb: revoke execute on function gf() from public": (
        "OK ['{=X/postgres,postgres=X/postgres}']",
        [("WARNING", "01006", 'no privileges could be revoked for "gf"')],
    ),
    "gc: grant usage on schema gsch to gb": (
        "OK ['{postgres=UC/postgres,gc=U/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for "gsch"')],
    ),
    "gb: grant usage on schema gsch to gc": ("('42501', 'permission denied for schema gsch')", []),
    "gb: grant create on schema gsch to gb": ("('42501', 'permission denied for schema gsch')", []),
    "ga: grant select on gv to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=r/postgres}']",
        [("WARNING", "01007", 'no privileges were granted for "gv"')],
    ),
    "gb: grant select on gv to gc": ("('42501', 'permission denied for table gv')", []),
    "ga: grant select on all tables in schema public to gb": (
        "OK ['{postgres=arwdDxt/postgres,ga=ar*/postgres,gc=w/postgres,gb=r/ga}']",
        [("WARNING", "01007", 'no privileges were granted for "gv"')],
    ),
}


def _owner_answer(dsn: str, stmt: str) -> tuple[Any, list[tuple[str, str, str]]]:
    notices: list[tuple[str, str, str]] = []
    with psycopg.connect(dsn) as c:
        c.add_notice_handler(
            lambda d: notices.append((d.severity_nonlocalized, d.sqlstate, d.message_primary))
        )
        try:
            for s in OWNER_SETUP:
                c.execute(s)
            c.execute("set local role u1655")
            notices.clear()
            got: Any = c.execute(stmt).statusmessage
        except psycopg.Error as e:
            d = e.diag
            got = (e.sqlstate, d.message_primary, d.statement_position, d.message_detail)
        finally:
            c.rollback()
    return got, notices


@pytest.mark.backlog_fixed("RP-1655")
@pytest.mark.parametrize("stmt", list(OWNER_EXPECTED))
def test_a_role_that_owns_nothing(dsn: str, stmt: str) -> None:
    """As a role that owns nothing but schema `s1655`, each statement is
    PostgreSQL's answer: 42501 `must be owner of ...` where it checks the
    owner, the privilege's 42501 where it checks one, a WARNING where
    ANALYZE skips the relation, and success where the schema's owner may."""
    answer, notices = _owner_answer(dsn, stmt)
    assert (answer, notices) == OWNER_EXPECTED[stmt]


def _grant_answer(
    dsn: str, who: str, stmt: str, what: str
) -> tuple[str, list[tuple[str, str, str]]]:
    notices: list[tuple[str, str, str]] = []
    with psycopg.connect(dsn) as c:
        c.add_notice_handler(
            lambda d: notices.append((d.severity_nonlocalized, d.sqlstate, d.message_primary))
        )
        try:
            for s in GRANT_SETUP:
                c.execute(s)
            notices.clear()
            c.execute(f"set role {who}")
            c.execute(stmt)
            got = "OK"
            c.execute("reset role")
            got += " " + str([r[0] for r in c.execute(ACL_QUERIES[what]).fetchall()])
        except psycopg.Error as e:
            got = str((e.sqlstate, e.diag.message_primary))
        finally:
            c.rollback()
    return got, notices


@pytest.mark.backlog_fixed("RP-1655")
@pytest.mark.parametrize(
    ("who", "stmt", "what"), GRANT_CASES, ids=[f"{w}: {s}" for w, s, _ in GRANT_CASES]
)
def test_grant_acts_as_one_grantor(dsn: str, who: str, stmt: str, what: str) -> None:
    """A GRANT or REVOKE by a role that is not the owner gives or takes only
    what it holds grant options for, as its own grantor; with none, it is
    refused when it holds nothing on the object and warned otherwise."""
    got, notices = _grant_answer(dsn, who, stmt, what)
    assert (got, notices) == GRANT_EXPECTED[f"{who}: {stmt}"]


@pytest.mark.backlog_fixed("RP-1655")
@pytest.mark.parametrize("command", ["vacuum", "analyze", "vacuum (analyze)"])
def test_vacuum_skips_a_relation_the_role_does_not_own(dsn: str, command: str) -> None:
    """`vacuum_is_relation_owner`: a relation the role neither owns nor may
    process as the database's owner is skipped, with a WARNING naming the
    command (VACUUM's for `vacuum (analyze)`)."""
    verb = "analyze" if command == "analyze" else "vacuum"
    notices: list[tuple[str, str, str]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("create role uvac1655")
        c.execute("create table tvac1655 (x int)")
        try:
            c.add_notice_handler(
                lambda d: notices.append((d.severity_nonlocalized, d.sqlstate, d.message_primary))
            )
            c.execute("set role uvac1655")
            c.execute(f"{command} tvac1655")
            c.execute("reset role")
        finally:
            c.execute("reset role")
            c.execute("drop table tvac1655")
            c.execute("drop role uvac1655")
    assert notices == [
        ("WARNING", "01000", f'skipping "tvac1655" --- only table or database owner can {verb} it')
    ]


# Measured on PostgreSQL 15.20: the role in effect after each sequence, the
# session's own role being the superuser `postgres` that `dsn` connects as.
SET_ROLE_ENDS = {
    "begin; set role r; rollback": False,
    "begin; set role r; savepoint p; rollback to p; rollback": False,
    "begin; savepoint p; set role r; rollback to p; commit": False,
    "begin; set local role r; commit": False,
    "begin; set role r; commit": True,
}


@pytest.mark.backlog_fixed("RP-1655")
@pytest.mark.parametrize("steps", list(SET_ROLE_ENDS))
def test_a_set_role_ends_with_its_block(dsn: str, steps: str) -> None:
    """A plain `SET ROLE` in a block is undone by its ROLLBACK and kept by
    its COMMIT, as any SET is (the GUC stack): one that outlived a ROLLBACK
    left the session acting as a role that owns nothing, and the owner
    checks refused its next DROP."""
    with psycopg.connect(dsn, autocommit=True) as c:
        session = c.execute("select session_user::text").fetchone()[0]
        c.execute("create role rset1655")
        try:
            for step in steps.split("; "):
                c.execute(step.replace("role r", "role rset1655"))
            got = c.execute("select current_user::text").fetchone()[0]
        finally:
            c.execute("reset role")
            c.execute("drop role rset1655")
    assert got == ("rset1655" if SET_ROLE_ENDS[steps] else session)
