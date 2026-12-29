"""Gap tests of the divergences found while working RP-1454 (an index a
failed CREATE INDEX CONCURRENTLY leaves):

- `ALTER TABLE ... ADD CONSTRAINT ... UNIQUE USING INDEX` ignores the
  index it names, and `ADD PRIMARY KEY USING INDEX`'s refusals carry no
  position and no DETAIL;
- `pg_get_indexdef(oid, 0, true)`, which psql's `\\d` prints, keeps an
  operator key's extra parentheses.

The expected answers were measured on a private, freshly initdb'd
PostgreSQL 15.20 cluster.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_TABLES = "x1454, w1454, p1454"


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    url = _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(url, autocommit=True) as c:
        c.execute(f"drop table if exists {_TABLES}")
    yield url


def _script(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's status, rows or error (with its position and
    DETAIL), each NOTICE before the answer it came with."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.add_notice_handler(
            lambda d: out.append((d.severity_nonlocalized, d.sqlstate, d.message_primary))
        )
        for q in statements:
            try:
                cur = c.execute(q)
            except psycopg.Error as e:
                out.append(
                    (
                        "error",
                        e.sqlstate,
                        str(e).splitlines()[0],
                        e.diag.statement_position,
                        e.diag.message_detail,
                    )
                )
                continue
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
    return out


@pytest.mark.backlog_fixed("RP-1766")
def test_add_unique_using_index_takes_the_index_over(dsn: str) -> None:
    """`ADD CONSTRAINT k UNIQUE USING INDEX i` makes `i` the constraint's
    index, renamed to `k` with a NOTICE, and refuses an index that is not
    unique or not valid at the constraint, with a DETAIL for the first, on
    PostgreSQL 15.20. The index used to be ignored: the constraint was
    built over no columns, so a unique index answered 23505 `Key ()=() is
    duplicated` and a plain one answered ALTER TABLE; ADD PRIMARY KEY
    USING INDEX's refusals had no position and no DETAIL."""
    not_unique = (
        "error",
        "42809",
        '"w1454z" is not a unique index',
        "23",
        "Cannot create a primary key or unique constraint using such an index.",
    )
    assert _script(
        dsn,
        [
            "create table x1454 (a int)",
            "create unique index x1454z on x1454 (a)",
            "alter table x1454 add constraint x1454k unique using index x1454z",
            "select conname::text, contype::text from pg_constraint"
            " where conrelid = 'x1454'::regclass",
            "select indexrelid::regclass::text from pg_index where indrelid = 'x1454'::regclass",
            "insert into x1454 values (1), (1)",
            "create table w1454 (a int)",
            "create index w1454z on w1454 (a)",
            "alter table w1454 add constraint w1454k unique using index w1454z",
            "alter table w1454 add primary key using index w1454z",
            "insert into w1454 values (1)",
            "create index concurrently w1454v on w1454 ((10 / (a - 1)))",
            "alter table w1454 add primary key using index w1454v",
            "drop table x1454, w1454",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE INDEX",
        (
            "NOTICE",
            "00000",
            'ALTER TABLE / ADD CONSTRAINT USING INDEX will rename index "x1454z" to "x1454k"',
        ),
        "ALTER TABLE",
        [("x1454k", "u")],
        [("x1454k",)],
        (
            "error",
            "23505",
            'duplicate key value violates unique constraint "x1454k"',
            None,
            "Key (a)=(1) already exists.",
        ),
        "CREATE TABLE",
        "CREATE INDEX",
        not_unique,
        not_unique,
        "INSERT 0 1",
        ("error", "22012", "division by zero", None, None),
        ("error", "55000", 'index "w1454v" is not valid', "23", None),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1767")
def test_pretty_indexdef_prints_an_operator_key_once_parenthesised(dsn: str) -> None:
    """`pg_get_indexdef(oid, 0, true)` -- the form psql's `\\d` lists an
    index in -- prints an operator key in one pair of parentheses beside
    the key list's own, on PostgreSQL 15.20; the plain form keeps two.
    Here the pretty form kept the plain form's."""
    assert _script(
        dsn,
        [
            "create table p1454 (a int)",
            "create index p1454z on p1454 ((10 / (a - 1)))",
            "select pg_get_indexdef('p1454z'::regclass),"
            " pg_get_indexdef('p1454z'::regclass, 0, true)",
            "drop table p1454",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE INDEX",
        [
            (
                "CREATE INDEX p1454z ON public.p1454 USING btree (((10 / (a - 1))))",
                "CREATE INDEX p1454z ON p1454 USING btree ((10 / (a - 1)))",
            )
        ],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1767")
def test_indexdef_prints_ordered_collated_and_partial_keys(dsn: str) -> None:
    """Both `pg_get_indexdef` forms over an ordered expression key, a
    parenthesised COLLATE key with an operator class (a column key, as
    `transformIndexStmt` makes it), a cast key and a partial index's WHERE,
    as PostgreSQL 15.20 prints them."""
    assert _script(
        dsn,
        [
            "create table q1767 (a int, b text, c char(3))",
            "create index q1767i on q1767 ((a + 1) desc nulls last, lower(b),"
            ' (b collate "C") text_pattern_ops, ((c)::text))',
            "create index q1767w on q1767 ((a * 2)) where a > 1",
            "select pg_get_indexdef('q1767i'::regclass),"
            " pg_get_indexdef('q1767i'::regclass, 0, true)",
            "select pg_get_indexdef('q1767w'::regclass),"
            " pg_get_indexdef('q1767w'::regclass, 0, true)",
            "drop table q1767",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE INDEX",
        "CREATE INDEX",
        [
            (
                "CREATE INDEX q1767i ON public.q1767 USING btree (((a + 1)) DESC NULLS LAST,"
                ' lower(b), b COLLATE "C" text_pattern_ops, ((c)::text))',
                "CREATE INDEX q1767i ON q1767 USING btree ((a + 1) DESC NULLS LAST,"
                ' lower(b), b COLLATE "C" text_pattern_ops, (c::text))',
            )
        ],
        [
            (
                "CREATE INDEX q1767w ON public.q1767 USING btree (((a * 2))) WHERE (a > 1)",
                "CREATE INDEX q1767w ON q1767 USING btree ((a * 2)) WHERE a > 1",
            )
        ],
        "DROP TABLE",
    ]
