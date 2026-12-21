"""Gap tests of the divergences found while working RP-860 (a whole-row
reference in a CHECK):

- a column renamed under a CHECK leaves the CHECK naming the old column;
- `pg_get_constraintdef` drops `NOT VALID` from a CHECK added NOT VALID;
- a CHECK comparing `regtype` values prints without the `oid` casts.

The expected answers were measured on a private, freshly initdb'd
PostgreSQL 15.19 cluster with `_SETUP`, which each script runs after.
"""

from __future__ import annotations

import threading
import time
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_SETUP = [
    "drop table if exists t860 cascade",
    "create table t860 (x int)",
]

_DEF = "select pg_get_constraintdef(oid) from pg_constraint where conrelid = 't860'::regclass"


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute(_SETUP[0])


def _script(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's status, rows or error, after `_SETUP`."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        for q in statements:
            try:
                cur = c.execute(q)
            except psycopg.Error as e:
                out.append(("error", e.sqlstate, str(e).splitlines()[0], e.diag.statement_position))
                continue
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
    return out


@pytest.mark.backlog_fixed("RP-939")
def test_a_renamed_column_is_renamed_in_its_check(dsn: str) -> None:
    """A CHECK holds the column itself, not its name: after `rename column
    x to y` it still tests the column, now printed `y`, on PostgreSQL
    15.19. The stored text still named `x`, so every INSERT was 42703
    `column "x" does not exist`."""
    assert _script(
        dsn,
        [
            "alter table t860 add constraint k check (x > 0)",
            "alter table t860 rename column x to y",
            "insert into t860 values (1)",
            "insert into t860 values (0)",
            _DEF,
        ],
    ) == [
        "ALTER TABLE",
        "ALTER TABLE",
        "INSERT 0 1",
        ("error", "23514", 'new row for relation "t860" violates check constraint "k"', None),
        [("CHECK ((y > 0))",)],
    ]


@pytest.mark.backlog_fixed("RP-940")
def test_a_not_valid_check_prints_not_valid(dsn: str) -> None:
    """`pg_get_constraintdef` ends a CHECK that is not validated with ` NOT
    VALID` on PostgreSQL 15.19. It was left off."""
    assert _script(
        dsn,
        ["alter table t860 add constraint k check (x > 0) not valid", _DEF],
    ) == ["ALTER TABLE", [("CHECK ((x > 0)) NOT VALID",)]]


@pytest.mark.backlog_fixed("RP-941")
def test_a_regtype_comparison_in_a_check_prints_its_oid_casts(dsn: str) -> None:
    """`regtype` has no `=` of its own: the parser compares two of them as
    `oid` (`oideq` over binary-coercible casts), and ruleutils prints the
    casts, `((pg_typeof(x))::oid = ('integer'::regtype)::oid)`, on
    PostgreSQL 15.19. It was printed as written, `(pg_typeof(x) =
    'int4'::regtype)`, until RP-941."""
    assert _script(
        dsn,
        ["alter table t860 add constraint k check (pg_typeof(x) = 'int4'::regtype)", _DEF],
    ) == ["ALTER TABLE", [("CHECK (((pg_typeof(x))::oid = ('integer'::regtype)::oid))",)]]


@pytest.mark.backlog_fixed("RP-1024")
def test_a_renamed_partition_key_column_still_routes(dsn: str) -> None:
    """The partition key holds the column's attnum: after `rename column x
    to y` on a partitioned table, a row still routes and the key prints
    `LIST (y)` on PostgreSQL 15.19 (shared reference, port 5415). The
    stored key text still named `x`, so the INSERT was 42703 `column "x"
    does not exist`. Found while working RP-939."""
    assert _script(
        dsn,
        [
            "drop table if exists p939k",
            "create table p939k (x int) partition by list (x)",
            "create table p939k1 partition of p939k for values in (1)",
            "alter table p939k rename column x to y",
            "insert into p939k values (1)",
            "select pg_get_partkeydef('p939k'::regclass)",
            "drop table p939k",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        "ALTER TABLE",
        "INSERT 0 1",
        [("LIST (y)",)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1052")
def test_pg_get_partkeydef_of_an_expression_key(dsn: str) -> None:
    """`pg_get_partkeydef` prints an expression key as ruleutils does,
    `RANGE (((x + 1)))` on PostgreSQL 15.19 (shared reference, port 5415):
    the key list's parentheses, the expression's own, and the OpExpr's.
    One layer was missing, `RANGE ((x + 1))`. Found while working
    RP-1024."""
    assert _script(
        dsn,
        [
            "drop table if exists p1024e",
            "create table p1024e (x int) partition by range ((x + 1))",
            "select pg_get_partkeydef('p1024e'::regclass)",
            "drop table p1024e",
        ],
    ) == ["DROP TABLE", "CREATE TABLE", [("RANGE (((x + 1)))",)], "DROP TABLE"]


@pytest.mark.backlog_fixed("RP-1053")
def test_a_renamed_column_is_renamed_in_a_generated_column(dsn: str) -> None:
    """A generated column's expression holds the column's attnum: after
    `rename column x to y` an INSERT still computes it, `(3, 6)`, on
    PostgreSQL 15.19 (shared reference, port 5415). The stored expression
    still named `x`, so the INSERT was 42703. Found while working
    RP-1024."""
    assert _script(
        dsn,
        [
            "drop table if exists p1024g",
            "create table p1024g (x int, g int generated always as (x * 2) stored)",
            "alter table p1024g rename column x to y",
            "insert into p1024g (y) values (3)",
            "select * from p1024g",
            "drop table p1024g",
        ],
    ) == ["DROP TABLE", "CREATE TABLE", "ALTER TABLE", "INSERT 0 1", [(3, 6)], "DROP TABLE"]


@pytest.mark.backlog_fixed("RP-1053")
def test_a_rename_to_a_quoted_name_is_printed_in_a_generated_column(dsn: str) -> None:
    """The renamed expression prints quoted where the new name needs it,
    in `information_schema.columns.generation_expression` and
    `pg_get_expr` of its `pg_attrdef` row, and still computes:
    `(("Big Y" * 2) + z)` and `(3, 1, 7)` on PostgreSQL 15.19 (shared
    reference, port 5415)."""
    assert _script(
        dsn,
        [
            "drop table if exists q1053",
            'create table q1053 ("X" int, z int, g int generated always as ("X" * 2 + z) stored)',
            'alter table q1053 rename column "X" to "Big Y"',
            "select generation_expression from information_schema.columns"
            " where table_name = 'q1053' and column_name = 'g'",
            "select pg_get_expr(adbin, adrelid) from pg_attrdef where adrelid = 'q1053'::regclass",
            'insert into q1053 ("Big Y", z) values (3, 1)',
            "select * from q1053",
            "drop table q1053",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "ALTER TABLE",
        [('(("Big Y" * 2) + z)',)],
        [('(("Big Y" * 2) + z)',)],
        "INSERT 0 1",
        [(3, 1, 7)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1054")
def test_a_renamed_column_is_renamed_in_an_expression_index(dsn: str) -> None:
    """An index expression and predicate hold the column's attnum: after
    `rename column x to y` an INSERT still maintains the index, which
    prints `(((y + 1))) WHERE (y > 0)`, on PostgreSQL 15.19 (shared
    reference, port 5415). Both used to still name `x`, and the INSERT was
    42703. Found while working RP-1024."""
    assert _script(
        dsn,
        [
            "drop table if exists p1024i",
            "create table p1024i (x int)",
            "create index p1024ii on p1024i ((x + 1)) where x > 0",
            "alter table p1024i rename column x to y",
            "insert into p1024i values (3)",
            "select pg_get_indexdef('p1024ii'::regclass)",
            "drop table p1024i",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE INDEX",
        "ALTER TABLE",
        "INSERT 0 1",
        [("CREATE INDEX p1024ii ON public.p1024i USING btree (((y + 1))) WHERE (y > 0)",)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1054")
def test_a_renamed_column_is_renamed_in_every_index_that_names_it(dsn: str) -> None:
    """A plain key, its INCLUDE and WHERE, a key expression beside a
    function key, and two UNIQUE indexes (an expression one and a partial
    plain one) follow three renames, one to a name that needs quoting.
    Both UNIQUE ones still refuse a duplicate, and a literal naming a
    renamed column is left alone. Measured on PostgreSQL 15.19 (shared
    reference, port 5415). The plain key's storage index was keyed on the
    old field, so it printed NULL and the UNIQUE one enforced nothing."""
    out = _script(
        dsn,
        [
            "drop table if exists r1054",
            "create table r1054 (x int, z text, w int, v int)",
            "create index r1054a on r1054 (w desc) include (v) where x > 0",
            "create index r1054b on r1054 (lower(z), (x + w)) where z <> 'x'",
            "create unique index r1054c on r1054 ((x * 2))",
            "create unique index r1054d on r1054 (w) where w > 0",
            'alter table r1054 rename column x to "Big Y"',
            "alter table r1054 rename column w to ww",
            "alter table r1054 rename column v to vv",
            "insert into r1054 values (3, 'A', 4, 1)",
            "insert into r1054 values (3, 'B', 5, 1)",
            "insert into r1054 values (4, 'B', 4, 1)",
            "select pg_get_indexdef(indexrelid) from pg_index"
            " where indrelid = 'r1054'::regclass order by indexrelid",
            'select "Big Y", ww, vv from r1054 where ww = 4',
            "drop table r1054",
        ],
    )
    assert out[:10] == ["DROP TABLE", "CREATE TABLE"] + ["CREATE INDEX"] * 4 + [
        "ALTER TABLE"
    ] * 3 + ["INSERT 0 1"]
    assert [e[:3] for e in out[10:12]] == [
        ("error", "23505", 'duplicate key value violates unique constraint "r1054c"'),
        ("error", "23505", 'duplicate key value violates unique constraint "r1054d"'),
    ]
    on = "ON public.r1054 USING btree"
    assert out[12:] == [
        [
            (f'CREATE INDEX r1054a {on} (ww DESC) INCLUDE (vv) WHERE ("Big Y" > 0)',),
            (f"CREATE INDEX r1054b {on} (lower(z), ((\"Big Y\" + ww))) WHERE (z <> 'x'::text)",),
            (f'CREATE UNIQUE INDEX r1054c {on} ((("Big Y" * 2)))',),
            (f"CREATE UNIQUE INDEX r1054d {on} (ww) WHERE (ww > 0)",),
        ],
        [(3, 4, 1)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1082")
def test_pg_get_indexdef_quotes_a_key_and_an_include_column(dsn: str) -> None:
    """ruleutils prints a key column and an INCLUDE column through
    `quote_identifier`, on PostgreSQL 15.19 (shared reference, port 5415).
    Both were printed bare. Found while working RP-1054."""
    assert _script(
        dsn,
        [
            "drop table if exists q1054",
            'create table q1054 ("Big Y" int, "W w" int)',
            'create index q1054a on q1054 ("Big Y" desc) include ("W w")',
            "select pg_get_indexdef('q1054a'::regclass)",
            "drop table q1054",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE INDEX",
        [('CREATE INDEX q1054a ON public.q1054 USING btree ("Big Y" DESC) INCLUDE ("W w")',)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1082")
def test_pg_get_indexdef_quotes_every_name(dsn: str) -> None:
    """The index, the table, a PRIMARY KEY's and a UNIQUE constraint's
    columns print through `quote_identifier` too, and a plain key needing
    quotes in an expression index is a column, not two words; a duplicate
    names the quoted key. Measured on PostgreSQL 15.19 (shared reference,
    port 5415). The mixed index failed `column "big" does not exist` and
    was left behind, so every later INSERT failed the same way."""
    on = 'ON public."Q t" USING btree'
    assert _script(
        dsn,
        [
            'drop table if exists "Q t"',
            'create table "Q t" ("Big Y" int, "W w" text, "P k" int primary key, '
            '"U u" int, constraint "U c" unique ("U u"))',
            'create index "I x" on "Q t" ("Big Y")',
            'create index i2 on "Q t" (lower("W w"), "Big Y")',
            'create unique index i3 on "Q t" ("Big Y" nulls first)',
            "select indexdef from pg_indexes where tablename = 'Q t' order by indexname",
            "insert into \"Q t\" values (1, 'a', 1, 1)",
            "insert into \"Q t\" values (1, 'a', 2, 2)",
            'drop table "Q t"',
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE INDEX",
        "CREATE INDEX",
        "CREATE INDEX",
        [
            (f'CREATE INDEX "I x" {on} ("Big Y")',),
            (f'CREATE UNIQUE INDEX "Q t_pkey" {on} ("P k")',),
            (f'CREATE UNIQUE INDEX "U c" {on} ("U u")',),
            (f'CREATE INDEX i2 {on} (lower("W w"), "Big Y")',),
            (f'CREATE UNIQUE INDEX i3 {on} ("Big Y" NULLS FIRST)',),
        ],
        "INSERT 0 1",
        ("error", "23505", 'duplicate key value violates unique constraint "i3"', None),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1232")
def test_a_failed_index_build_leaves_no_index(dsn: str) -> None:
    """A CREATE INDEX whose key errors on a row is rolled back whole: 22012
    and no index, on PostgreSQL 15.19 (shared reference, port 5415). Here
    the error was raised but the index stayed. Found while working RP-1082."""
    assert _script(
        dsn,
        [
            "drop table if exists d1082",
            "create table d1082 (a int)",
            "insert into d1082 values (1)",
            "create index d1082z on d1082 ((10 / (a - 1)))",
            "select indexname from pg_indexes where tablename = 'd1082'",
            "insert into d1082 values (2)",
            "drop table d1082",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 1",
        ("error", "22012", "division by zero", None),
        [],
        "INSERT 0 1",
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1232")
def test_a_failed_index_build_takes_the_keys_it_wrote_with_it(dsn: str) -> None:
    """The rows before the one whose key errors keep nothing of the build:
    the table takes the rows the index refused, its name is free, and a
    UNIQUE index under it is built and enforced over its own keys, on
    PostgreSQL 15.20 (a private cluster). The leftover index failed every
    such write 22012 and held the name (42P07), so the UNIQUE index was
    never made and duplicates went in. An error in the index's predicate
    left it behind the same way."""
    names = "select indexname from pg_indexes where tablename = 'd1232'"
    failed = ("error", "22012", "division by zero", None)
    assert _script(
        dsn,
        [
            "drop table if exists d1232",
            "create table d1232 (a int, b int)",
            "insert into d1232 values (3, 1), (3, 2), (1, 3)",
            "create index d1232z on d1232 ((10 / (a - 1)))",
            names,
            "create index d1232z on d1232 ((a + 1)) where 10 / (a - 1) > 0",
            names,
            "insert into d1232 values (1, 4)",
            "update d1232 set a = 1 where b = 1",
            "create unique index d1232z on d1232 ((b + 0))",
            "insert into d1232 values (9, 1)",
            "select a, b from d1232 order by b",
            "drop table d1232",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 3",
        failed,
        [],
        failed,
        [],
        "INSERT 0 1",
        "UPDATE 1",
        "CREATE INDEX",
        ("error", "23505", 'duplicate key value violates unique constraint "d1232z"', None),
        [(1, 1), (3, 2), (1, 3), (1, 4)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1232")
def test_an_index_build_failing_as_it_fills_its_keys_is_undone(dsn: str) -> None:
    """The keys are computed once before the index is made and again as the
    rows take them. A function wrongly declared IMMUTABLE can fail only the
    second time, after a row took its key: nothing is left of the build
    then either. (The two passes are this server's own, so PostgreSQL has
    no answer to match but the rollback: no index, and its name free.)"""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists d1232")
        c.execute("drop sequence if exists d1232s")
        c.execute("create table d1232 (a int)")
        c.execute("insert into d1232 values (1), (2), (3)")
        c.execute("create sequence d1232s")
        c.execute(
            "create or replace function d1232f(x int) returns int language plpgsql immutable"
            " as $$ begin if nextval('d1232s') > 4 then raise exception 'again'; end if;"
            " return x; end $$"
        )
        with pytest.raises(psycopg.errors.RaiseException, match="again"):
            c.execute("create index d1232z on d1232 (d1232f(a))")
        calls = c.execute("select last_value from d1232s").fetchone()
        left = c.execute("select indexname from pg_indexes where tablename = 'd1232'").fetchall()
        c.execute("insert into d1232 values (9)")
        c.execute("create unique index d1232z on d1232 ((a + 0))")
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into d1232 values (9)")
        c.execute("drop table d1232")
        c.execute("drop function d1232f(int)")
        c.execute("drop sequence d1232s")
    # Three calls computed the keys, the fourth filled a row's, the fifth
    # failed: the undo is what left nothing.
    assert (calls, left) == ((5,), [])


@pytest.mark.backlog_fixed("RP-1458")
def test_a_null_index_key_does_not_hide_a_later_keys_error(dsn: str) -> None:
    """Every expression of an index is computed for each row, so one that
    errors after a NULL is 22012, at a build (UNIQUE or not) and at a write,
    on PostgreSQL 15.20 (a private cluster). The NULL ended the key, and all
    three went through. Found while working RP-1232."""
    failed = ("error", "22012", "division by zero", None)
    keys = "on d1232 ((b + 0), (10 / (a - 1)))"
    assert _script(
        dsn,
        [
            "drop table if exists d1232",
            "create table d1232 (a int, b int)",
            "insert into d1232 values (1, null)",
            f"create index d1232z {keys}",
            f"create unique index d1232z {keys}",
            "delete from d1232",
            f"create index d1232z {keys}",
            "insert into d1232 values (1, null)",
            "insert into d1232 values (2, null)",
            "drop table d1232",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 1",
        failed,
        failed,
        "DELETE 1",
        "CREATE INDEX",
        failed,
        "INSERT 0 1",
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1453")
def test_a_unique_build_computes_every_key_before_comparing(dsn: str) -> None:
    """A UNIQUE index build computes every row's key, then sorts them: a key
    that errors is 22012 even after two rows that collide, on PostgreSQL
    15.20 (a private cluster). It was 23505, the duplicate met first. Found
    while working RP-1232."""
    assert _script(
        dsn,
        [
            "drop table if exists d1232",
            "create table d1232 (a int)",
            "insert into d1232 values (3), (3), (1)",
            "create unique index d1232z on d1232 ((10 / (a - 1)))",
            "delete from d1232 where a = 1",
            "create unique index d1232z on d1232 ((10 / (a - 1)))",
            "drop table d1232",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 3",
        ("error", "22012", "division by zero", None),
        "DELETE 1",
        ("error", "23505", 'could not create unique index "d1232z"', None),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1456")
@pytest.mark.parametrize("table", ["d1232", "s1232.d1232"])
@pytest.mark.parametrize(
    "ddl",
    [
        "create index d1232z on {t} (a)",
        "create unique index d1232z on {t} ((a + 0))",
        "alter table {t} add column b int",
        "alter table {t} rename column a to c",
        "alter table {t} rename to d1232r",
        "drop table {t}",
    ],
)
def test_ddl_waits_for_a_writer_in_any_schema(dsn: str, ddl: str, table: str) -> None:
    """DDL waits for a transaction that has written its table, whichever
    schema the table is in: 55P03 under `lock_timeout`, on PostgreSQL 15.20
    (a private cluster). A table outside `public` was locked under its bare
    name, which no write to it holds, so the DDL ran beside the writer. Found
    while working RP-1232."""
    with psycopg.connect(dsn, autocommit=True) as c, psycopg.connect(dsn) as writer:
        c.execute("drop schema if exists s1232 cascade")
        c.execute("drop table if exists d1232")
        c.execute("create schema s1232")
        c.execute(f"create table {table} (a int)")
        writer.execute(f"insert into {table} values (1)")
        c.execute("set lock_timeout = '300ms'")
        try:
            got: object = c.execute(ddl.format(t=table)).statusmessage
        except psycopg.Error as e:
            got = (e.sqlstate, e.diag.message_primary)
        writer.rollback()
        c.execute("drop schema s1232 cascade")
        c.execute("drop table if exists d1232, d1232r")
    assert got == ("55P03", "canceling statement due to lock timeout")


@pytest.mark.backlog_fixed("RP-1457")
def test_a_failed_unique_build_shows_its_key_once_parenthesised(dsn: str) -> None:
    """A UNIQUE build's 23505 names its expression key as a write's does, in
    one pair of parentheses of its own: `Key ((a + 0))=(1) is duplicated.`
    on PostgreSQL 15.20 (a private cluster). It was `Key (((a + 0)))=(1)`.
    Found while working RP-1232."""
    details: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists d1232")
        c.execute("create table d1232 (a int, b text)")
        c.execute("insert into d1232 values (1, 'X'), (1, 'x')")
        for keys in ("(a + 0)", "lower(b)", "lower(b), (a + 0), a"):
            try:
                c.execute(f"create unique index d1232z on d1232 ({keys})")
                details.append("CREATE INDEX")
            except psycopg.Error as e:
                details.append((e.sqlstate, e.diag.message_detail))
        c.execute("drop table d1232")
    assert details == [
        ("23505", "Key ((a + 0))=(1) is duplicated."),
        ("23505", "Key (lower(b))=(x) is duplicated."),
        ("23505", "Key (lower(b), (a + 0), a)=(x, 1, 1) is duplicated."),
    ]


@pytest.mark.backlog_fixed("RP-1454")
def test_a_failed_concurrent_build_leaves_an_invalid_index(dsn: str) -> None:
    """A CREATE INDEX CONCURRENTLY that fails leaves its index invalid and
    not ready, and writes pass it by, on PostgreSQL 15.20 (a private
    cluster). A failed build left no index. Found while working
    RP-1232."""
    assert _script(
        dsn,
        [
            "drop table if exists d1232",
            "create table d1232 (a int)",
            "insert into d1232 values (3), (1)",
            "create index concurrently d1232z on d1232 ((10 / (a - 1)))",
            "select indexrelid::regclass::text, indisvalid, indisready, indislive"
            " from pg_index where indrelid = 'd1232'::regclass",
            "insert into d1232 values (1)",
            "drop table d1232",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 2",
        ("error", "22012", "division by zero", None),
        [("d1232z", False, False, True)],
        "INSERT 0 1",
        "DROP TABLE",
    ]


def _noticed(dsn: str, statements: list[str]) -> list[object]:
    """`_script`, with each WARNING and NOTICE a statement raised before
    its answer, as `(severity, sqlstate, message)`."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        for q in _SETUP:
            c.execute(q)
        c.add_notice_handler(
            lambda d: out.append((d.severity_nonlocalized, d.sqlstate, d.message_primary))
        )
        for q in statements:
            try:
                cur = c.execute(q)
            except psycopg.Error as e:
                out.append(("error", e.sqlstate, str(e).splitlines()[0], e.diag.statement_position))
                continue
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
    return out


_FLAGS_1454 = (
    "select indexrelid::regclass::text, indisvalid, indisready from pg_index"
    " where indrelid = '{}'::regclass order by pg_index.indexrelid"
)


@pytest.mark.backlog_fixed("RP-1454")
def test_an_invalid_index_is_rebuilt_by_reindex(dsn: str) -> None:
    """An expression index a failed CONCURRENTLY build left keeps its name,
    keys no write, serves no plan, and is built and made valid by a REINDEX
    that succeeds, on PostgreSQL 15.20 (a private cluster). Here it was
    not left at all, and REINDEX rebuilt no index."""
    failed = ("error", "22012", "division by zero", None)
    assert _script(
        dsn,
        [
            "drop table if exists d1454",
            "create table d1454 (a int)",
            "insert into d1454 values (3), (1)",
            "create index concurrently d1454z on d1454 ((10 / (a - 1)))",
            "select indexdef from pg_indexes where indexname = 'd1454z'",
            "insert into d1454 values (1)",
            "create index d1454z on d1454 (a)",
            "set enable_seqscan = off",
            "explain (costs off) select * from d1454 where 10 / (a - 1) = 5",
            "reset enable_seqscan",
            "reindex index d1454z",
            _FLAGS_1454.format("d1454"),
            "delete from d1454 where a = 1",
            "reindex index d1454z",
            _FLAGS_1454.format("d1454"),
            "insert into d1454 values (1)",
            "select count(*) from d1454 where 10 / (a - 1) = 5",
            "drop table d1454",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 2",
        failed,
        [("CREATE INDEX d1454z ON public.d1454 USING btree (((10 / (a - 1))))",)],
        "INSERT 0 1",
        ("error", "42P07", 'relation "d1454z" already exists', None),
        "SET",
        [("Seq Scan on d1454",), ("  Filter: ((10 / (a - 1)) = 5)",)],
        "RESET",
        failed,
        [("d1454z", False, False)],
        "DELETE 2",
        "REINDEX",
        [("d1454z", True, True)],
        failed,
        [(1,)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1454")
def test_an_invalid_unique_index_checks_no_write(dsn: str) -> None:
    """A UNIQUE index a failed CONCURRENTLY build left lets a duplicate in
    and answers no query; REINDEX TABLE builds it, REINDEX CONCURRENTLY of
    the table passes over it with a WARNING, and REINDEX INDEX
    CONCURRENTLY builds `<name>_ccnew` beside it -- left invalid when it
    fails, and swapped in with its own oid when it succeeds -- on
    PostgreSQL 15.20 (a private cluster). Here no index was left, and
    REINDEX built nothing."""
    duplicate = ("error", "23505", 'could not create unique index "u1454z"', None)
    assert _noticed(
        dsn,
        [
            "drop table if exists u1454",
            "create table u1454 (a int)",
            "insert into u1454 values (1), (1), (2)",
            "create unique index concurrently u1454z on u1454 (a)",
            "insert into u1454 values (2)",
            "select count(*) from u1454 where a = 2",
            "reindex table u1454",
            "reindex table concurrently u1454",
            "reindex index concurrently u1454z",
            _FLAGS_1454.format("u1454"),
            "delete from u1454 where a in (1, 2)",
            "reindex index concurrently u1454z",
            _FLAGS_1454.format("u1454"),
            "insert into u1454 values (5), (5)",
            "reindex table u1454",
            _FLAGS_1454.format("u1454"),
            "begin",
            "reindex table concurrently u1454",
            "rollback",
            "drop table u1454",
        ],
    ) == [
        ("NOTICE", "00000", 'table "u1454" does not exist, skipping'),
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 3",
        duplicate,
        "INSERT 0 1",
        [(2,)],
        duplicate,
        (
            "WARNING",
            "0A000",
            'cannot reindex invalid index "public.u1454z" concurrently, skipping',
        ),
        ("NOTICE", "00000", 'table "u1454" has no indexes that can be reindexed concurrently'),
        "REINDEX",
        ("error", "23505", 'could not create unique index "u1454z_ccnew"', None),
        [("u1454z", False, False), ("u1454z_ccnew", False, False)],
        "DELETE 4",
        "REINDEX",
        [("u1454z_ccnew", False, False), ("u1454z", True, True)],
        (
            "error",
            "23505",
            'duplicate key value violates unique constraint "u1454z"',
            None,
        ),
        "REINDEX",
        [("u1454z_ccnew", True, True), ("u1454z", True, True)],
        "BEGIN",
        (
            "error",
            "25001",
            "REINDEX CONCURRENTLY cannot run inside a transaction block",
            None,
        ),
        "ROLLBACK",
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1454")
def test_every_kind_of_build_leaves_an_invalid_index(dsn: str) -> None:
    """A failed CONCURRENTLY build of a UNIQUE expression index, of a
    UNIQUE partial index and of an expression index each leaves an invalid
    index. REINDEX TABLE builds them in oid order, and one that fails takes
    the others back with it, on PostgreSQL 15.20 (a private cluster)."""
    flags = (
        "select indexrelid::regclass::text, indisvalid, indisready, indislive, indisunique"
        " from pg_index where indrelid = 'e1454'::regclass order by pg_index.indexrelid"
    )
    assert _script(
        dsn,
        [
            "drop table if exists e1454",
            "create table e1454 (a int, b int)",
            "insert into e1454 values (1, 1), (1, 3), (2, 2)",
            "create unique index concurrently e1454z on e1454 ((a + 0))",
            "create unique index concurrently e1454p on e1454 (a) where b > 0",
            "create index concurrently e1454q on e1454 ((10 / (b - 2)))",
            flags,
            "insert into e1454 values (1, 5)",
            "select count(*) from e1454 where a + 0 = 1",
            "reindex table e1454",
            "delete from e1454 where a = 1",
            "reindex table e1454",
            flags,
            "delete from e1454 where b = 2",
            "reindex table e1454",
            flags,
            "insert into e1454 values (7, 9)",
            "insert into e1454 values (7, 9)",
            "insert into e1454 values (8, 2)",
            "drop table e1454",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 3",
        ("error", "23505", 'could not create unique index "e1454z"', None),
        ("error", "23505", 'could not create unique index "e1454p"', None),
        ("error", "22012", "division by zero", None),
        [
            ("e1454z", False, False, True, True),
            ("e1454p", False, False, True, True),
            ("e1454q", False, False, True, False),
        ],
        "INSERT 0 1",
        [(3,)],
        ("error", "23505", 'could not create unique index "e1454z"', None),
        "DELETE 3",
        ("error", "22012", "division by zero", None),
        [
            ("e1454z", False, False, True, True),
            ("e1454p", False, False, True, True),
            ("e1454q", False, False, True, False),
        ],
        "DELETE 1",
        "REINDEX",
        [
            ("e1454z", True, True, True, True),
            ("e1454p", True, True, True, True),
            ("e1454q", True, True, True, False),
        ],
        "INSERT 0 1",
        ("error", "23505", 'duplicate key value violates unique constraint "e1454z"', None),
        ("error", "22012", "division by zero", None),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1454")
def test_what_an_invalid_index_is_refused_for(dsn: str) -> None:
    """CLUSTER, ALTER TABLE CLUSTER ON and ON CONFLICT refuse an index a
    failed CONCURRENTLY build left; CREATE INDEX CONCURRENTLY refuses a
    transaction block and a partitioned table, on PostgreSQL 15.20 (a
    private cluster). ADD PRIMARY KEY USING INDEX is checked by message
    only: its position is RP-1766's."""
    out = _script(
        dsn,
        [
            "drop table if exists c1454, c1454p",
            "create table c1454 (a int)",
            "insert into c1454 values (1), (1)",
            "create unique index concurrently c1454z on c1454 (a)",
            "cluster c1454 using c1454z",
            "alter table c1454 cluster on c1454z",
            "insert into c1454 values (7) on conflict (a) do nothing",
            "alter table c1454 add primary key using index c1454z",
            "begin",
            "create index concurrently on c1454 (a)",
            "rollback",
            "create table c1454p (a int) partition by range (a)",
            "create index concurrently on c1454p (a)",
            "drop table c1454, c1454p",
        ],
    )
    pk = out.pop(7)
    assert isinstance(pk, tuple) and pk[:3] == ("error", "55000", 'index "c1454z" is not valid')
    assert out == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 2",
        ("error", "23505", 'could not create unique index "c1454z"', None),
        ("error", "0A000", 'cannot cluster on invalid index "c1454z"', None),
        ("error", "0A000", 'cannot cluster on invalid index "c1454z"', None),
        (
            "error",
            "42P10",
            "there is no unique or exclusion constraint matching the ON CONFLICT specification",
            None,
        ),
        "BEGIN",
        (
            "error",
            "25001",
            "CREATE INDEX CONCURRENTLY cannot run inside a transaction block",
            None,
        ),
        "ROLLBACK",
        "CREATE TABLE",
        ("error", "0A000", 'cannot create index on partitioned table "c1454p" concurrently', None),
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1455")
def test_a_partial_index_predicate_that_errors_is_raised(dsn: str) -> None:
    """A partial index's predicate is evaluated for every row the build
    reads and every row written after it, and an error in it is raised, on
    PostgreSQL 15.20 (a private cluster). An index over plain columns
    raised neither: the index was made and both writes went in. Found
    while working RP-1232."""
    failed = ("error", "22012", "division by zero", None)
    create = "create index d1232z on d1232 (a) where 10 / (a - 1) > 0"
    assert _script(
        dsn,
        [
            "drop table if exists d1232",
            "create table d1232 (a int)",
            "insert into d1232 values (3), (1)",
            create,
            "select indexname from pg_indexes where tablename = 'd1232'",
            "drop index if exists d1232z",
            "delete from d1232 where a = 1",
            create,
            "insert into d1232 values (1)",
            "update d1232 set a = 1",
            "drop table d1232",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 2",
        failed,
        [],
        "DROP INDEX",
        "DELETE 1",
        "CREATE INDEX",
        failed,
        failed,
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1455")
def test_a_unique_or_concurrent_partial_index_predicate_that_errors_is_raised(
    dsn: str,
) -> None:
    """The same predicate under a UNIQUE index, a CONCURRENTLY build, ON
    CONFLICT DO NOTHING, an UPDATE that is undone, and COPY, as PostgreSQL
    15.20 (the reference on port 5415) answers each: 22012 every time, a
    CONCURRENTLY build leaving its index invalid and not ready. A UNIQUE
    index's predicate counted an error as "does not hold", and nothing
    else evaluated it."""
    failed = ("error", "22012", "division by zero", None)
    predicate = "where 10 / (a - 1) > 0"
    assert _script(
        dsn,
        [
            "drop table if exists u1455",
            "create table u1455 (a int, b int)",
            "insert into u1455 values (3, 1), (1, 1)",
            f"create unique index u1455z on u1455 (b) {predicate}",
            f"create index concurrently c1455z on u1455 (b) {predicate}",
            "select indexrelid::regclass::text, indisvalid, indisready from pg_index"
            " where indrelid = 'u1455'::regclass",
            "drop index c1455z",
            "delete from u1455 where a = 1",
            f"create unique index u1455z on u1455 (b) {predicate}",
            "insert into u1455 values (1, 2)",
            "insert into u1455 values (1, 3) on conflict do nothing",
            "update u1455 set b = 7 where a = 3",
            "update u1455 set a = 1",
            "select * from u1455 order by a",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "INSERT 0 2",
        failed,
        failed,
        [("c1455z", False, False)],
        "DROP INDEX",
        "DELETE 1",
        "CREATE INDEX",
        failed,
        failed,
        "UPDATE 1",
        failed,
        [(3, 7)],
    ]
    with psycopg.connect(dsn, autocommit=True) as c:
        with (
            pytest.raises(psycopg.errors.DivisionByZero),
            c.cursor().copy("copy u1455 from stdin") as copy,
        ):
            copy.write_row((1, 9))
        assert c.execute("select * from u1455 order by a").fetchall() == [(3, 7)]
        c.execute("drop table u1455")


@pytest.mark.backlog_fixed("RP-1770")
def test_a_partial_index_predicate_quotes_its_columns(dsn: str) -> None:
    """A partial index's predicate prints a column `quote_identifier`
    would quote with its quotes, in `pg_indexes` on PostgreSQL 15.20 (the
    reference on port 5415). It was printed bare -- `(Mixed Col > 0)` --
    and that text, planned again to evaluate the predicate on a write
    (RP-1455), did not parse. Found while working RP-1455."""
    assert _script(
        dsn,
        [
            "drop table if exists q1770",
            'create table q1770 (id int, "Mixed Col" int, "user" text, "x""y" int)',
            'create index q1770a on q1770 (id) where "Mixed Col" > 0',
            'create index q1770b on q1770 (id) where "user" is not null',
            'create index q1770c on q1770 (id) where "x""y" in (1, 2)',
            'create index q1770d on q1770 (id) where "Mixed Col" > 0 and "x""y" = 3',
            "insert into q1770 values (1, 1, 'u', 1)",
            'update q1770 set "Mixed Col" = 2',
            "select substr(indexdef, strpos(indexdef, 'WHERE')) from pg_indexes"
            " where tablename = 'q1770' order by indexname",
            "drop table q1770",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE INDEX",
        "CREATE INDEX",
        "CREATE INDEX",
        "CREATE INDEX",
        "INSERT 0 1",
        "UPDATE 1",
        [
            ('WHERE ("Mixed Col" > 0)',),
            ('WHERE ("user" IS NOT NULL)',),
            ('WHERE ("x""y" = ANY (ARRAY[1, 2]))',),
            ('WHERE (("Mixed Col" > 0) AND ("x""y" = 3))',),
        ],
        "DROP TABLE",
    ]


# How each write reaches the table, and the table an index is built on.
_INDIRECT = {
    "view": ("insert into z1232.v values (5)", "d"),
    "plpgsql function": ("select z1232.f(5)", "d"),
    "sql function": ("select z1232.fs(5)", "d"),
    "do block": ("do $$ begin insert into z1232.d values (5); end $$", "d"),
    "trigger": ("insert into z1232.trg values (5)", "d"),
    "rule": ("insert into z1232.rl values (5)", "d"),
    "cte": ("with x as (insert into z1232.d values (5) returning a) select * from x", "d"),
    "fk cascade": ("delete from z1232.par where id = 1", "ch"),
    "fk set null": ("delete from z1232.par where id = 2", "chn"),
    "partition through its parent": ("insert into z1232.pt values (5)", "pt1"),
    "partition of an indexed parent": ("insert into z1232.pt1 values (5)", "pt"),
    "inheritance child": ("update z1232.inhp set a = 9", "inhc"),
}


@pytest.mark.backlog_fixed("RP-1459")
def test_an_indirect_write_locks_the_table_it_writes(dsn: str) -> None:
    """A CREATE INDEX waits for a transaction that has written its table,
    however the write reached it: 55P03 under `lock_timeout` each time, on
    PostgreSQL 15.20 (a private cluster). Here only a table the client's
    SQL names is locked: the index is made beside the writer, or, where the
    writer changed a row it must key, once the writer ends, whatever
    `lock_timeout` says. Found while working RP-1232."""
    got: dict[str, object] = {}
    with psycopg.connect(dsn, autocommit=True) as c:
        for how, (write, table) in _INDIRECT.items():
            c.execute("drop schema if exists z1232 cascade")
            for q in (
                "create schema z1232",
                "create table z1232.d (a int)",
                "create view z1232.v as select a from z1232.d",
                "create function z1232.f(x int) returns void language plpgsql"
                " as $$ begin insert into z1232.d values (x); end $$",
                "create function z1232.fs(x int) returns void language sql"
                " as $$ insert into z1232.d values (x) $$",
                "create function z1232.tf() returns trigger language plpgsql"
                " as $$ begin insert into z1232.d values (new.a); return new; end $$",
                "create table z1232.trg (a int)",
                "create trigger t after insert on z1232.trg"
                " for each row execute function z1232.tf()",
                "create table z1232.rl (a int)",
                "create rule r as on insert to z1232.rl do also insert into z1232.d values (new.a)",
                "create table z1232.par (id int primary key)",
                "insert into z1232.par values (1), (2)",
                "create table z1232.ch (a int references z1232.par(id) on delete cascade)",
                "insert into z1232.ch values (1)",
                "create table z1232.chn (a int references z1232.par(id) on delete set null)",
                "insert into z1232.chn values (2)",
                "create table z1232.pt (a int) partition by range (a)",
                "create table z1232.pt1 partition of z1232.pt for values from (0) to (100)",
                "create table z1232.inhp (a int)",
                "create table z1232.inhc () inherits (z1232.inhp)",
                "insert into z1232.inhc values (1)",
                "set lock_timeout = '300ms'",
            ):
                c.execute(q)
            with psycopg.connect(dsn) as writer:
                try:
                    writer.execute(write)
                except psycopg.Error as e:
                    got[how] = ("write", e.sqlstate)
                    writer.rollback()
                    continue
                # The writer lets go after 2 s, long past the 300 ms: where
                # it changed a row the build must key, this server waits for
                # it with no timeout, and the test would never end.
                release = threading.Timer(2, writer.rollback)
                release.start()
                try:
                    got[how] = c.execute(
                        f"create index z1232z on z1232.{table} ((a + 0))"
                    ).statusmessage
                except psycopg.Error as e:
                    got[how] = e.sqlstate
                finally:
                    release.cancel()
                    release.join()
                writer.rollback()
            c.execute("set lock_timeout = 0")
        c.execute("drop schema z1232 cascade")
    assert got == dict.fromkeys(_INDIRECT, "55P03")


def _write_after_an_index(dsn: str, isolation: str | None, write: str) -> object:
    """`write`, in a transaction that took its snapshot first (`select 1`)
    under `isolation` (None: autocommit), waits for another transaction's
    `create unique index on d ((a + 0))`; once that commits, a second row
    of the same key is refused only if the waiting write's row was keyed.
    The answer to that second insert: its SQLSTATE, or its status."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists zw1459 cascade")
        for q in (
            "create schema zw1459",
            "create table zw1459.d (a int)",
            "create function zw1459.f(x int) returns void language plpgsql"
            " as $$ begin insert into zw1459.d values (x); end $$",
        ):
            c.execute(q)
        writer = psycopg.connect(dsn, autocommit=isolation is None)
        ddl = psycopg.connect(dsn)
        try:
            pid = writer.execute("select pg_backend_pid()").fetchone()[0]
            if isolation is not None:
                writer.rollback()
                writer.execute(f"set transaction isolation level {isolation}")
                writer.execute("select 1")
            ddl.execute("create unique index zw1459_u on zw1459.d ((a + 0))")
            failed: list[BaseException] = []

            def run() -> None:
                try:
                    writer.execute(write)
                    if isolation is not None:
                        writer.commit()
                except BaseException as e:  # reported below
                    failed.append(e)

            t = threading.Thread(target=run)
            t.start()
            # The write is waiting for the index's SHARE lock before the
            # index commits, or the test proves nothing.
            for _ in range(200):
                if c.execute(
                    "select 1 from pg_locks where pid = %s and not granted", (pid,)
                ).fetchall():
                    break
                time.sleep(0.05)
            else:
                pytest.fail("the write never waited for the index")
            ddl.commit()
            t.join(30)
            assert not t.is_alive() and not failed, failed
            try:
                return c.execute("insert into zw1459.d values (5)").statusmessage
            except psycopg.Error as e:
                return e.sqlstate
        finally:
            ddl.close()
            writer.close()
            c.execute("drop schema zw1459 cascade")


@pytest.mark.backlog_fixed("RP-1459")
@pytest.mark.parametrize("isolation", [None, "read committed"])
@pytest.mark.parametrize("write", ["insert into zw1459.d values (5)", "select zw1459.f(5)"])
def test_a_write_that_waited_for_an_index_keys_its_row(
    dsn: str, isolation: str | None, write: str
) -> None:
    """A write that waited for a CREATE UNIQUE INDEX's lock keeps the new
    index: a second row of its key is 23505 on PostgreSQL 15.20 (a private
    cluster), whether the write is the client's or a function's, as
    PostgreSQL takes in the committed catalog with the lock. A function's
    write, which only waits since RP-1459, kept its transaction's old
    snapshot through the wait and left its row out of the index until the
    lock wait moved it onto a fresh one."""
    assert _write_after_an_index(dsn, isolation, write) == "23505"


@pytest.mark.backlog_fixed("RP-1775")
@pytest.mark.parametrize("write", ["insert into zw1459.d values (5)", "select zw1459.f(5)"])
def test_a_repeatable_read_write_keys_an_index_made_after_its_snapshot(
    dsn: str, write: str
) -> None:
    """Under REPEATABLE READ a write keeps an index made after the
    transaction's snapshot: PostgreSQL reads its catalog apart from the
    snapshot, so a second row of the key is 23505 on PostgreSQL 15.20 (a
    private cluster). The storage read the catalog through the
    transaction's snapshot, the write's row was left out of the UNIQUE
    expression index, and the duplicate went in (`INSERT 0 1`), until
    RP-1775 read it committed for a write. Found while working RP-1459."""
    assert _write_after_an_index(dsn, "repeatable read", write) == "23505"


def _locks_held(dsn: str, setup: list[str], cases: dict[str, str]) -> dict[str, list[tuple]]:
    """The table locks a transaction holds after each case's statement, in
    schema `z1459`, read from another session's `pg_locks`: tables and
    partitioned tables and views, not indexes."""
    got: dict[str, list[tuple]] = {}
    with psycopg.connect(dsn, autocommit=True) as c:
        for how, statement in cases.items():
            c.execute("drop schema if exists z1459 cascade")
            for q in setup:
                c.execute(q)
            with psycopg.connect(dsn) as other:
                pid = other.execute("select pg_backend_pid()").fetchone()[0]
                other.rollback()
                other.execute(statement)
                got[how] = c.execute(
                    "select c.relname, l.mode from pg_locks l"
                    " join pg_class c on c.oid = l.relation"
                    " join pg_namespace n on n.oid = c.relnamespace"
                    " where l.pid = %s and n.nspname = 'z1459' and c.relkind in ('r', 'p', 'v')"
                    " order by 1, 2",
                    (pid,),
                ).fetchall()
                other.rollback()
        c.execute("drop schema z1459 cascade")
    return got


@pytest.mark.backlog_fixed("RP-1772")
def test_a_foreign_key_check_locks_what_it_reads(dsn: str) -> None:
    """A foreign key's check reads FOR KEY SHARE, so takes ROW SHARE on
    the table it reads: a NO ACTION delete on the referencing table and,
    looking for another row with the old key, on the referenced one; a
    RESTRICT delete on the referencing table alone; an insert on the
    referenced table, unless its key is NULL or the check is deferred. On
    PostgreSQL 15.20 (a private cluster). None was taken here until
    RP-1772. Found while working RP-1459."""
    setup = [
        "create schema z1459",
        "create table z1459.par (id int primary key)",
        "insert into z1459.par values (1), (2), (3)",
        "create table z1459.chr (a int references z1459.par(id))",
        "create table z1459.chx (a int references z1459.par(id) on delete restrict)",
        "create table z1459.chd (a int references z1459.par(id) deferrable initially deferred)",
        "create table z1459.chc (a int references z1459.par(id) on delete cascade)",
    ]
    assert _locks_held(
        dsn,
        setup,
        {
            "delete": "delete from z1459.par where id = 3",
            "insert": "insert into z1459.chr values (1)",
            "insert null": "insert into z1459.chr values (null)",
            "deferred insert": "insert into z1459.chd values (1)",
        },
    ) == {
        "delete": [
            ("chc", "RowExclusiveLock"),
            ("chr", "RowShareLock"),
            ("chx", "RowShareLock"),
            ("par", "RowExclusiveLock"),
            ("par", "RowShareLock"),
        ],
        "insert": [("chr", "RowExclusiveLock"), ("par", "RowShareLock")],
        "insert null": [("chr", "RowExclusiveLock")],
        "deferred insert": [("chd", "RowExclusiveLock")],
    }


@pytest.mark.backlog_fixed("RP-1773")
def test_a_statement_a_function_runs_locks_what_it_reads(dsn: str) -> None:
    """A statement a function runs locks what it reads, ACCESS SHARE, as
    a view's read locks the tables under the view, and a function's write
    to a partitioned table locks that table as well as the partition the
    row reaches. On PostgreSQL 15.20 (a private cluster). None of these
    was taken here: only the relations the client's SQL named, so a DROP
    or ALTER of the table read did not wait for the reader. Found while
    working RP-1459."""
    setup = [
        "create schema z1459",
        "create table z1459.d (a int)",
        "create table z1459.pt (a int) partition by range (a)",
        "create table z1459.pt1 partition of z1459.pt for values from (0) to (100)",
        "create function z1459.r() returns bigint language plpgsql"
        " as $$ begin return (select count(*) from z1459.d); end $$",
        "create function z1459.rs() returns bigint language sql"
        " as $$ select count(*) from z1459.d $$",
        "create function z1459.wp(x int) returns void language plpgsql"
        " as $$ begin insert into z1459.pt values (x); end $$",
        "create view z1459.v as select a from z1459.d",
    ]
    assert _locks_held(
        dsn,
        setup,
        {
            "plpgsql read": "select z1459.r()",
            "sql function read": "select z1459.rs()",
            "view read": "select * from z1459.v",
            "write to a partitioned table": "select z1459.wp(5)",
        },
    ) == {
        "plpgsql read": [("d", "AccessShareLock")],
        "sql function read": [("d", "AccessShareLock")],
        "view read": [("d", "AccessShareLock"), ("v", "AccessShareLock")],
        "write to a partitioned table": [("pt", "RowExclusiveLock"), ("pt1", "RowExclusiveLock")],
    }


@pytest.mark.backlog_fixed("RP-1460")
def test_merge_finds_a_target_in_any_schema(dsn: str) -> None:
    """A MERGE target outside `public` is found, qualified or through the
    search path: `MERGE 1`, then `MERGE 0` once the row is there, on
    PostgreSQL 15.20 (a private cluster). Both were 42P01 `relation "d" does
    not exist` here until RP-1363 (1718fa087). Found while working RP-1232."""
    merge = (
        "merge into {0}d using {0}src on d.a = src.a when not matched then insert values (src.a)"
    )
    assert _script(
        dsn,
        [
            "drop schema if exists z1232 cascade",
            "create schema z1232",
            "create table z1232.d (a int)",
            "create table z1232.src (a int)",
            "insert into z1232.src values (7)",
            merge.format("z1232."),
            "set search_path = z1232",
            merge.format(""),
            "drop schema z1232 cascade",
        ],
    ) == [
        "DROP SCHEMA",
        "CREATE SCHEMA",
        "CREATE TABLE",
        "CREATE TABLE",
        "INSERT 0 1",
        "MERGE 1",
        "SET",
        "MERGE 0",
        "DROP SCHEMA",
    ]


@pytest.mark.backlog_fixed("RP-1091")
def test_pg_get_partkeydef_keeps_a_key_collation_and_opclass(dsn: str) -> None:
    """A partition key's COLLATE and operator class are part of the key:
    `partition by range ((x::text) collate "C")` prints `RANGE (((x)::text)
    COLLATE "C")`, and `((x::text) text_pattern_ops)` prints `RANGE
    (((x)::text) text_pattern_ops)`, on PostgreSQL 15.19 (shared reference,
    port 5415). Both printed `RANGE (((x)::text))`: the catalog kept
    neither. Found while working RP-1052."""
    assert _script(
        dsn,
        [
            "drop table if exists p1052c",
            'create table p1052c (x int) partition by range ((x::text) collate "C")',
            "select pg_get_partkeydef('p1052c'::regclass)",
            "drop table p1052c",
            "create table p1052c (x int) partition by range ((x::text) text_pattern_ops)",
            "select pg_get_partkeydef('p1052c'::regclass)",
            "drop table p1052c",
        ],
    ) == [
        "DROP TABLE",
        "CREATE TABLE",
        [('RANGE (((x)::text) COLLATE "C")',)],
        "DROP TABLE",
        "CREATE TABLE",
        [("RANGE (((x)::text) text_pattern_ops)",)],
        "DROP TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1092")
def test_client_min_messages_withholds_a_notice(dsn: str) -> None:
    """`set client_min_messages = warning` withholds every NOTICE from the
    client: neither `drop table if exists` of a missing table nor a DO
    block's `raise notice` sends one on PostgreSQL 15.19 (shared reference,
    port 5415), while `raise warning` still does. Both NOTICEs arrived here
    until RP-1092 decided each message at its raise. Found while working
    RP-1052."""
    seen: list[tuple[str, str]] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.add_notice_handler(lambda d: seen.append((d.severity or "", d.message_primary or "")))
        c.execute("set client_min_messages = warning")
        c.execute("drop table if exists p1052_missing")
        c.execute("do $$ begin raise notice 'n1052'; raise warning 'w1052'; end $$")
    assert seen == [("WARNING", "w1052")]


# A table with one row (7), a REPEATABLE READ transaction whose snapshot
# predates another session's committed `create unique index`, and the
# write it then makes; then what other statements answer once it ends.
# Measured on PostgreSQL 15.20 (a private cluster), for a plain index and
# an expression one alike: the write's answer, the later statements', and
# the table's rows.
RR_AFTER_AN_INDEX = {
    "insert a new key": (
        "insert into zq1775.d values (5)",
        ["insert into zq1775.d values (5)"],
        ("ok", ["23505"], [(5,), (7,)]),
    ),
    "insert the key of an older row": (
        "insert into zq1775.d values (7)",
        [],
        ("23505", [], [(7,)]),
    ),
    "delete": (
        "delete from zq1775.d where a = 7",
        ["insert into zq1775.d values (7)"],
        ("ok", ["INSERT 0 1"], [(7,)]),
    ),
    "update": (
        "update zq1775.d set a = 8 where a = 7",
        ["insert into zq1775.d values (7)", "insert into zq1775.d values (8)"],
        ("ok", ["INSERT 0 1", "23505"], [(7,), (8,)]),
    ),
}


@pytest.mark.backlog_fixed("RP-1775")
@pytest.mark.parametrize("index", ["(a)", "((a + 0))"])
@pytest.mark.parametrize("case", list(RR_AFTER_AN_INDEX))
def test_a_repeatable_read_write_after_an_index(dsn: str, index: str, case: str) -> None:
    """A REPEATABLE READ write once another session's unique index has
    committed: its row is keyed, and a key an older row holds is a
    duplicate, as on PostgreSQL. A delete or an update of a row the build
    keyed must remove the build's entry, which the transaction's snapshot
    does not see: WiredTiger refuses that as a write conflict, so the
    write is a serialization failure (40001) that changes nothing, where
    PostgreSQL -- whose index entries carry no visibility -- answers ok.
    Either way no stale key is left: nothing is refused, or let in, that
    PostgreSQL's table would not refuse or let in."""
    write, after, (want, want_after, want_rows) = RR_AFTER_AN_INDEX[case]
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop schema if exists zq1775 cascade")
        c.execute("create schema zq1775")
        c.execute("create table zq1775.d (a int)")
        c.execute("insert into zq1775.d values (7)")
        w = psycopg.connect(dsn)
        try:
            w.execute("set transaction isolation level repeatable read")
            w.execute("select count(*) from zq1775.d")
            c.execute(f"create unique index zq1775_u on zq1775.d {index}")
            try:
                w.execute(write)
                w.commit()
                got = "ok"
            except psycopg.Error as e:
                got = e.sqlstate
                w.rollback()
            outs: list[object] = []
            for q in after:
                try:
                    outs.append(c.execute(q).statusmessage)
                except psycopg.Error as e:
                    outs.append(e.sqlstate)
            rows = c.execute("select a from zq1775.d order by a").fetchall()
        finally:
            w.close()
            c.execute("drop schema zq1775 cascade")
    refused = {
        # Row 7 is still there, so its key is still taken.
        "delete": (["23505"], [(7,)]),
        "update": (["23505", "INSERT 0 1"], [(7,), (8,)]),
    }
    if case in refused and got == "40001":
        assert (outs, rows) == refused[case]
        return
    assert (got, outs, rows) == (want, want_after, want_rows)
