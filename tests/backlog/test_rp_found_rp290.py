"""What working RP-290 (the catalog reads of a join of two catalogs) found:

- a table with a column of a type that can be stored out of line (`text`)
  had no TOAST table: `reltoastrelid` was 0 and `pg_class` held no
  `pg_toast.pg_toast_<oid>` relation or its index, so a scan of `pg_class`
  returned two rows fewer for each such table than PostgreSQL's
  (RP-1140).

Measured on a private PostgreSQL 15.20 cluster (`initdb -U postgres
--locale=C -E UTF8`): `needs_toast_table` makes one for `rp_toast_t`'s
`text` column (`create_toast_table`, named for the table's oid, in
`pg_toast`, with its `pg_toast_<oid>_index`) and none for `rp_toast_i`,
whose columns are all fixed-width.
"""

from __future__ import annotations

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

SETUP = [
    "drop table if exists rp_toast_t, rp_toast_i",
    "create table rp_toast_t (a int, b text)",
    "create table rp_toast_i (a int, b int)",
]

QUERY = """
select c.relname::text, c.reltoastrelid <> 0 as has_toast,
       t.relname = 'pg_toast_' || c.oid as toast_named, t.relkind::text,
       t.relnamespace::regnamespace::text,
       (select i.relname = t.relname || '_index'
          from pg_index x join pg_class i on i.oid = x.indexrelid
         where x.indrelid = t.oid) as index_named
  from pg_class c left join pg_class t on t.oid = c.reltoastrelid
 where c.relname in ('rp_toast_t', 'rp_toast_i') order by 1
"""

EXPECTED = [
    ("rp_toast_i", False, None, None, None, None),
    ("rp_toast_t", True, True, "t", "pg_toast", True),
]


@pytest.mark.backlog_fixed("RP-1140")
def test_a_table_with_a_text_column_has_a_toast_table(rust_pg: object) -> None:
    """A table with a `text` column had no TOAST table (RP-1140)."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        for s in SETUP:
            c.execute(s)
        try:
            assert c.execute(QUERY).fetchall() == EXPECTED
        finally:
            c.execute("drop table if exists rp_toast_t, rp_toast_i")


# The rows `create_toast_table` writes for `rp_toast_k`, by name rather than
# oid (this server's counter is its own): the TOAST table's and its index's
# `pg_class` rows, the index's `pg_index` row, both relations' columns, and
# the TOAST table's internal dependency on its table. PostgreSQL 15.20.
TOAST_ROWS = {
    "class": """
        select t.relkind::text, t.relnatts, t.relhasindex, t.relam, t.relpages,
               t.reltuples, t.relpersistence::text,
               t.relreplident::text, t.relfilenode = t.oid, t.reltype,
               i.relkind::text, i.relnamespace::regnamespace::text, i.relnatts,
               i.relam, i.relpages, i.reltuples
          from pg_class c join pg_class t on t.oid = c.reltoastrelid
          join pg_class i on i.relname = t.relname || '_index'
         where c.relname = 'rp_toast_k'
    """,
    "index": """
        select x.indnatts, x.indnkeyatts, x.indisunique, x.indisprimary,
               x.indkey::text, x.indclass::text, x.indcollation::text,
               x.indoption::text, x.indisvalid, x.indimmediate
          from pg_class c join pg_index x on x.indrelid = c.reltoastrelid
         where c.relname = 'rp_toast_k'
    """,
    "columns": """
        select t.relkind::text, a.attnum, a.attname::text, a.atttypid::regtype::text,
               a.attstorage::text, a.attnotnull
          from pg_class c join pg_class t
            on t.oid in (c.reltoastrelid,
                         (select indexrelid from pg_index where indrelid = c.reltoastrelid))
          join pg_attribute a on a.attrelid = t.oid
         where c.relname = 'rp_toast_k' order by 1 desc, 2
    """,
    "depend": """
        select d.refobjid = c.oid, d.refobjsubid, d.deptype::text
          from pg_class c join pg_depend d
            on d.classid = 'pg_class'::regclass and d.objid = c.reltoastrelid
         where c.relname = 'rp_toast_k'
    """,
}

SYSTEM_COLUMNS = [
    ("t", -6, "tableoid", "oid", "p", True),
    ("t", -5, "cmax", "cid", "p", True),
    ("t", -4, "xmax", "xid", "p", True),
    ("t", -3, "cmin", "cid", "p", True),
    ("t", -2, "xmin", "xid", "p", True),
    ("t", -1, "ctid", "tid", "p", True),
]

TOAST_EXPECTED = {
    "class": [("t", 3, True, 2, 0, -1.0, "p", "n", True, 0, "i", "pg_toast", 2, 403, 1, 0.0)],
    "index": [(2, 2, True, True, "1 2", "1981 1978", "0 0", "0 0", True, True)],
    "columns": [
        *SYSTEM_COLUMNS,
        ("t", 1, "chunk_id", "oid", "p", False),
        ("t", 2, "chunk_seq", "integer", "p", False),
        ("t", 3, "chunk_data", "bytea", "p", False),
        ("i", 1, "chunk_id", "oid", "p", False),
        ("i", 2, "chunk_seq", "integer", "p", False),
    ],
    "depend": [(True, 0, "i")],
}


@pytest.mark.backlog_fixed("RP-1140")
def test_a_toast_tables_catalog_rows(rust_pg: object) -> None:
    """RP-1140: the TOAST table's and its index's catalog rows, as
    `create_toast_table` writes them, and a DROP's DEBUG2 report of them
    in its place among the table's other objects."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop table if exists rp_toast_k")
        c.execute("create table rp_toast_k (a int primary key, b text)")
        got = {k: c.execute(q).fetchall() for k, q in TOAST_ROWS.items()}
        assert got == TOAST_EXPECTED
        toast = c.execute(
            "select relname::text from pg_class where oid ="
            " (select reltoastrelid from pg_class where relname = 'rp_toast_k')"
        ).fetchone()
        assert toast is not None
        notices: list[str] = []
        c.add_notice_handler(lambda d: notices.append(d.message_primary or ""))
        c.execute("set client_min_messages = debug2")
        c.execute("drop table rp_toast_k")
        c.execute("reset client_min_messages")
    assert notices == [
        f"drop auto-cascades to {o}"
        for o in (
            "type rp_toast_k",
            "type rp_toast_k[]",
            f"toast table pg_toast.{toast[0]}",
            f"index pg_toast.{toast[0]}_index",
            "constraint rp_toast_k_pkey on table rp_toast_k",
            "index rp_toast_k_pkey",
        )
    ]


# Which relations `needs_toast_table` gives a TOAST table, and when: an
# ALTER that adds a `text` column makes one (`AlterTableCreateToastTable`),
# and dropping the column again leaves it; bounded `varchar` and `numeric`
# columns whose maximum fits the threshold need none, an unbounded or a
# long one does; a materialized view, a partition and a LIKE copy have
# their own, a partitioned table none. PostgreSQL 15.20.
KINDS = [
    "create table rp_tk_alter (a int)",
    "alter table rp_tk_alter add column b text",
    "create table rp_tk_dropped (a int, b text)",
    "alter table rp_tk_dropped drop column b",
    "create table rp_tk_short (a varchar(10), b numeric(5,2))",
    "create table rp_tk_long (a varchar(3000))",
    "create table rp_tk_numeric (a numeric)",
    "create materialized view rp_tk_mv as select 'x'::text as a",
    "create table rp_tk_parted (a text) partition by list (a)",
    "create table rp_tk_part partition of rp_tk_parted for values in ('x')",
    "create table rp_tk_like (like rp_tk_long)",
]

KINDS_EXPECTED = [
    ("rp_tk_alter", True),
    ("rp_tk_dropped", True),
    ("rp_tk_like", True),
    ("rp_tk_long", True),
    ("rp_tk_mv", True),
    ("rp_tk_numeric", True),
    ("rp_tk_part", True),
    ("rp_tk_parted", False),
    ("rp_tk_short", False),
]


@pytest.mark.backlog_fixed("RP-1140")
def test_which_relations_have_a_toast_table(rust_pg: object) -> None:
    """RP-1140: each relation `needs_toast_table` gives a TOAST table, each
    with its own, and a temporary table's in its session's
    `pg_toast_temp_N`."""
    drop = (
        "drop materialized view if exists rp_tk_mv;"
        " drop table if exists rp_tk_alter, rp_tk_dropped, rp_tk_short, rp_tk_long,"
        " rp_tk_numeric, rp_tk_parted, rp_tk_like"
    )
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute(drop)
        try:
            for s in KINDS:
                c.execute(s)
            got = c.execute(
                "select relname::text, reltoastrelid <> 0 from pg_class"
                " where relname like 'rp\\_tk\\_%' and relkind <> 'i' order by 1"
            ).fetchall()
            distinct = c.execute(
                "select count(distinct reltoastrelid) from pg_class"
                " where relname like 'rp\\_tk\\_%' and reltoastrelid <> 0"
            ).fetchone()
            c.execute("create temp table rp_tk_temp (a text)")
            temp = c.execute(
                "select c.relnamespace::regnamespace::text, t.relnamespace::regnamespace::text"
                " from pg_class c join pg_class t on t.oid = c.reltoastrelid"
                " where c.relname = 'rp_tk_temp'"
            ).fetchone()
            spaces = c.execute(
                "select nspname::text from pg_namespace where nspname = %s",
                ("pg_toast_temp_" + temp[0].removeprefix("pg_temp_"),) if temp else ("",),
            ).fetchall()
        finally:
            c.execute(drop)
    assert got == KINDS_EXPECTED
    assert distinct == (7,)
    assert temp is not None
    assert temp[1] == "pg_toast_temp_" + temp[0].removeprefix("pg_temp_")
    assert spaces == [(temp[1],)]
