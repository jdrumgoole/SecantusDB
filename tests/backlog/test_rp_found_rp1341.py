"""Regression and gap tests of what was found while working RP-1341 (a
member of a composite PRIMARY KEY over an unsized `bpchar` keeps its blanks).

The expected answers were measured on a fresh private PostgreSQL 15.20
cluster in C.UTF-8 (2026-12-01), on the same statements.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

TABLES = "c, d, ch, p, s"


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.fixture
def conn(dsn: str) -> Iterator[psycopg.Connection]:
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"drop table if exists {TABLES} cascade")
        try:
            yield c
        finally:
            c.execute("rollback")
            c.execute(f"drop table if exists {TABLES} cascade")


def _run(c: psycopg.Connection, *stmts: str) -> list[object]:
    """Each statement's rows, command tag, or `(SQLSTATE, DETAIL)`."""
    out: list[object] = []
    for s in stmts:
        try:
            cur = c.execute(s)
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
        except psycopg.Error as e:
            out.append((e.sqlstate, e.diag.message_detail))
    return out


def _copy(c: psycopg.Connection, sql: str, data: str) -> str | None:
    """The SQLSTATE a COPY of `data` raises, or `None` when it succeeds."""
    try:
        with c.cursor() as cur, cur.copy(sql) as copy:
            copy.write(data)
    except psycopg.Error as e:
        return e.sqlstate
    return None


@pytest.mark.backlog_fixed("RP-1575")
def test_an_update_of_a_composite_key_table_refreshes_its_indexes(
    conn: psycopg.Connection,
) -> None:
    """An UPDATE read `_id` off a row whose composite key was flattened, so
    it passed the row over: a unique expression index kept the old key
    (wrong rows, duplicates admitted) and the row kept its ctid."""
    got = _run(
        conn,
        "create table c (a int, b int, t text, primary key (a, b))",
        "create unique index cx on c (lower(t))",
        "insert into c values (1, 1, 'x')",
        "update c set t = 'y'",
        "select t, ctid::text from c where lower(t) = 'y'",
        "select t from c where lower(t) = 'x'",
        "insert into c values (1, 2, 'Y')",
        "insert into c values (1, 3, 'X')",
    )
    assert got[4:] == [
        [("y", "(0,2)")],
        [],
        ("23505", "Key (lower(t))=(y) already exists."),
        "INSERT 0 1",
    ]


@pytest.mark.backlog_fixed("RP-1575")
@pytest.mark.parametrize("mode", ["update", "share"])
def test_a_row_lock_holds_on_a_composite_key_table(
    conn: psycopg.Connection, dsn: str, mode: str
) -> None:
    """FOR UPDATE and FOR SHARE took no lock on a table with a composite
    key: NOWAIT got the row and SKIP LOCKED skipped nothing."""
    _run(
        conn,
        "create table c (a int, b int, primary key (a, b))",
        "insert into c values (1, 1), (2, 2)",
        "begin",
        f"select * from c where a = 1 for {mode}",
    )
    with psycopg.connect(dsn, autocommit=True) as other:
        got = _run(
            other,
            "select a from c where a = 1 for update nowait",
            "select a from c for update skip locked",
        )
    assert got == [("55P03", None), [(2,)]]


@pytest.mark.backlog_fixed("RP-1575")
def test_where_current_of_finds_a_composite_key_row(conn: psycopg.Connection) -> None:
    """UPDATE ... WHERE CURRENT OF changed no row of such a table."""
    got = _run(
        conn,
        "create table c (a int, b int, v int, primary key (a, b))",
        "insert into c values (1, 1, 1), (2, 2, 2)",
        "begin",
        "declare cu cursor for select * from c order by a for update",
        "fetch 1 from cu",
        "update c set v = 99 where current of cu",
        "select v from c order by a",
        "commit",
    )
    assert got[5:7] == ["UPDATE 1", [(99,), (2,)]]


@pytest.mark.backlog_fixed("RP-1576")
def test_a_composite_key_is_one_key_however_its_columns_were_filled(
    conn: psycopg.Connection,
) -> None:
    """A DEFAULT, or a COPY naming its columns in another order, stored the
    key's fields in another order, and a duplicate of it was admitted."""
    got = _run(
        conn,
        "create table c (a int default 7, n int, primary key (a, n))",
        "insert into c (n) values (1)",
        "insert into c values (7, 1)",
        "create table d (v int, b int, a int, primary key (a, b))",
    )
    assert got[2] == ("23505", "Key (a, n)=(7, 1) already exists.")
    assert _copy(conn, "copy d (a, v, b) from stdin", "1\t1\t2\n") is None
    assert _run(conn, "insert into d values (2, 2, 1)") == [
        ("23505", "Key (a, b)=(1, 2) already exists.")
    ]


@pytest.mark.backlog_fixed("RP-1576")
def test_copy_checks_a_foreign_key_that_is_a_bpchar_primary_key(
    conn: psycopg.Connection,
) -> None:
    """COPY derived a `bpchar` key only as it wrote the row, after the
    foreign key was checked over a field that was not there yet."""
    _run(
        conn,
        "create table p (a bpchar primary key)",
        "create table ch (x bpchar primary key references p)",
        "insert into p values ('k')",
    )
    assert _copy(conn, "copy ch from stdin", "zz\n") == "23503"
    assert _copy(conn, "copy ch from stdin", "k \n") is None
    assert _run(conn, "select x from ch") == [[("k ",)]]


@pytest.mark.backlog_fixed("RP-1577")
def test_renaming_a_bpchar_key_keeps_its_values(conn: psycopg.Connection) -> None:
    """The value as written is under the column's own name, which RENAME
    did not follow; a composite key's DETAIL then read `null`."""
    got = _run(
        conn,
        "create table c (a bpchar primary key, v int)",
        "insert into c values ('k ', 1)",
        "alter table c rename column a to z",
        "select z, octet_length(z) from c",
        "create table d (a int, b int, primary key (b, a))",
        "insert into d values (1, 2)",
        "alter table d rename column b to z",
        "insert into d values (1, 2)",
    )
    assert got[3] == [("k ", 2)]
    assert got[7] == ("23505", "Key (z, a)=(2, 1) already exists.")


@pytest.mark.backlog_fixed("RP-1577")
def test_retyping_a_bpchar_key_moves_its_key(conn: psycopg.Connection) -> None:
    """A `bpchar` key retyped to `text` kept its value where only a `bpchar`
    key keeps it: rows written after took no key, and duplicates went in."""
    got = _run(
        conn,
        "create table c (a bpchar primary key, v int)",
        "insert into c values ('k ', 1)",
        "alter table c alter column a type text",
        "insert into c values ('k', 2)",
        "select octet_length(a), v from c",
        "create table d (a text, b char(5), primary key (a, b))",
        "insert into d values ('m  ', 'x')",
        "alter table d alter column a type bpchar, alter column b type bpchar",
        "insert into d values ('m', 'x')",
        "select octet_length(a), octet_length(b) from d",
    )
    assert got[3:5] == [("23505", "Key (a)=(k) already exists."), [(1, 1)]]
    assert got[8:] == [("23505", "Key (a, b)=(m, x) already exists."), [(3, 5)]]


@pytest.mark.backlog_fixed("RP-1577")
def test_one_alter_drops_a_key_and_adds_another(conn: psycopg.Connection) -> None:
    """The drop moved the rows straight to the new key's shape, where the
    add did not look: 23502, and the key's values were gone."""
    got = _run(
        conn,
        "create table c (a int, b int, v int, primary key (b, v))",
        "insert into c values (1, 2, 3), (1, 3, 4)",
        "alter table c drop constraint c_pkey, add primary key (v)",
        "select * from c order by v",
        "insert into c values (9, 9, 3)",
    )
    assert got[2:] == [
        "ALTER TABLE",
        [(1, 2, 3), (1, 3, 4)],
        ("23505", "Key (v)=(3) already exists."),
    ]


@pytest.mark.backlog_fixed("RP-1584")
def test_constraints_follow_a_renamed_column(conn: psycopg.Connection) -> None:
    """A FOREIGN KEY kept a renamed column's old name, on either side, found
    no column by it and was not checked or cascaded; a UNIQUE printed it."""
    got = _run(
        conn,
        "create table p (a int primary key, u int unique)",
        "create table ch (x int references p, y int references p(u) on delete cascade)",
        "insert into p values (1, 1), (2, 2)",
        "alter table ch rename column x to xx",
        "insert into ch values (99, null)",
        "alter table p rename column u to uu",
        "insert into ch values (1, 77)",
        "insert into ch values (1, 2)",
        "delete from p where a = 2",
        "select * from ch",
        "select pg_get_constraintdef(oid) from pg_constraint"
        " where conrelid in ('p'::regclass, 'ch'::regclass) order by conname",
    )
    assert got[4] == ("23503", 'Key (xx)=(99) is not present in table "p".')
    assert got[6] == ("23503", 'Key (y)=(77) is not present in table "p".')
    assert got[8:] == [
        "DELETE 1",
        [],
        [
            ("FOREIGN KEY (xx) REFERENCES p(a)",),
            ("FOREIGN KEY (y) REFERENCES p(uu) ON DELETE CASCADE",),
            ("PRIMARY KEY (a)",),
            ("UNIQUE (uu)",),
        ],
    ]


@pytest.mark.backlog_fixed("RP-1578")
@pytest.mark.parametrize("ty", ["bpchar", "char(5)"])
def test_a_correlated_equality_ignores_bpchar_blanks(conn: psycopg.Connection, ty: str) -> None:
    """The hash a correlated `=` is looked up in compared the bytes, where
    `bpchareq` ignores trailing blanks: no row matched, and UPDATE ... FROM
    and DELETE ... USING, which run through it, changed none."""
    got = _run(
        conn,
        f"create table c (a {ty}, v int)",
        f"create table d (a {ty}, w int)",
        "insert into c values ('k ', 1), ('m', 2)",
        "insert into d values ('k', 10), ('m  ', 20)",
        "select w, (select v from c where c.a = d.a) from d order by w",
        "select w from d where exists (select 1 from c where c.a = d.a) order by w",
        "update c set v = w from d where c.a = d.a",
        "delete from c using d where c.a = d.a and w = 10",
        "select v from c",
    )
    assert got[4:] == [[(10, 1), (20, 2)], [(10,), (20,)], "UPDATE 2", "DELETE 1", [(20,)]]


@pytest.mark.backlog_fixed("RP-1578")
def test_a_correlated_bpchar_text_equality_is_texteq(conn: psycopg.Connection) -> None:
    """Against `text` only the `bpchar` side loses its blanks (`rtrim1`)."""
    got = _run(
        conn,
        "create table c (a bpchar, v int)",
        "create table d (a text, w int)",
        "insert into c values ('k ', 1), ('m', 2)",
        "insert into d values ('k', 10), ('m  ', 20)",
        "select w, (select v from c where c.a = d.a) from d order by w",
    )
    assert got[4] == [(10, 1), (20, None)]


@pytest.mark.backlog_fixed("RP-1580")
def test_a_cascade_reaches_a_child_primary_key_column(conn: psycopg.Connection) -> None:
    """ON UPDATE CASCADE into a column of the child's PRIMARY KEY re-keys
    the child's row on 15.20, and cascades on from it; it was XX000."""
    got = _run(
        conn,
        "create table p (a int primary key)",
        "create table ch (x int references p on update cascade, n int, primary key (x, n))",
        "create table s (x int, n int, foreign key (x, n) references ch on update cascade)",
        "insert into p values (1)",
        "insert into ch values (1, 1)",
        "insert into s values (1, 1)",
        "update p set a = 2",
        "select * from ch",
        "select * from s",
    )
    assert got[6:] == ["UPDATE 1", [(2, 1)], [(2, 1)]]


@pytest.mark.backlog_fixed("RP-1580")
def test_a_cascade_into_a_single_column_child_key_is_restricted_below(
    conn: psycopg.Connection,
) -> None:
    """A cascade re-keying a child's one-column key meets the grandchild's
    ON UPDATE RESTRICT, which refuses it, on 15.20; nothing moves."""
    got = _run(
        conn,
        "create table p (a int primary key)",
        "create table ch (x int primary key references p on update cascade)",
        "create table s (x int references ch on update restrict)",
        "insert into p values (1)",
        "insert into ch values (1)",
        "insert into s values (1)",
        "update p set a = 2",
        "select * from p",
        "select * from ch",
    )
    assert got[6:] == [
        ("23503", 'Key (x)=(1) is still referenced from table "s".'),
        [(1,)],
        [(1,)],
    ]


@pytest.mark.backlog_fixed("RP-1580")
def test_a_cascade_rekeys_a_bpchar_child_key(conn: psycopg.Connection) -> None:
    """A `bpchar` child key takes the parent's new value as written."""
    got = _run(
        conn,
        "create table p (a bpchar primary key)",
        "create table ch (x bpchar references p on update cascade, n int, primary key (x, n))",
        "insert into p values ('k')",
        "insert into ch values ('k', 1)",
        "update p set a = 'm  '",
        "select x || '|', octet_length(x), n from ch",
    )
    assert got[4:] == ["UPDATE 1", [("m|", 3, 1)]]


@pytest.mark.backlog_fixed("RP-1585")
def test_a_create_table_primary_keys_include_reaches_the_catalog(
    conn: psycopg.Connection,
) -> None:
    """15.20: a deferrable key prints its INCLUDE before DEFERRABLE, and the
    key's index counts the INCLUDE column in indnatts, not indnkeyatts."""
    got = _run(
        conn,
        "create table e (a int, v int, primary key (a) include (v) deferrable)",
        "select pg_get_constraintdef(oid) from pg_constraint where conrelid = 'e'::regclass",
        "create table c (a int, v int, primary key (a) include (v))",
        "select indnatts, indnkeyatts from pg_index where indrelid = 'c'::regclass",
    )
    assert got[1] == [("PRIMARY KEY (a) INCLUDE (v) DEFERRABLE",)]
    assert got[3] == [(2, 1)]


@pytest.mark.backlog_fixed("RP-1581")
def test_a_parent_key_changed_only_in_its_blanks_cascades(conn: psycopg.Connection) -> None:
    """`ri_KeysEqual` compares the parent's key bytewise on 15.20; the
    trimmed keys used to compare equal here and nothing cascaded."""
    got = _run(
        conn,
        "create table p (a bpchar primary key)",
        "create table ch (x bpchar references p on update cascade)",
        "insert into p values ('k  ')",
        "insert into ch values ('k')",
        "update p set a = 'k    '",
        "select octet_length(x) from ch",
    )
    assert got[4:] == ["UPDATE 1", [(5,)]]


@pytest.mark.backlog_fixed("RP-1581")
def test_a_restricted_key_changed_only_in_its_blanks_is_refused(
    conn: psycopg.Connection,
) -> None:
    """ON UPDATE RESTRICT refuses that change on 15.20 too; it used to pass."""
    got = _run(
        conn,
        "create table p (a bpchar primary key)",
        "create table ch (x bpchar references p on update restrict)",
        "insert into p values ('k')",
        "insert into ch values ('k')",
        "update p set a = 'k '",
    )
    assert got[4] == ("23503", 'Key (a)=(k) is still referenced from table "ch".')


@pytest.mark.backlog_fixed("RP-1581")
def test_no_action_passes_and_set_null_acts_on_a_blanks_only_change(
    conn: psycopg.Connection,
) -> None:
    """NO ACTION passes (`ri_Check_Pk_Match` finds the new key) and SET
    NULL nulls the child, on 15.20."""
    got = _run(
        conn,
        "create table p (a bpchar primary key)",
        "create table ch (x bpchar references p)",
        "create table c (a bpchar primary key)",
        "create table d (x bpchar references c on update set null)",
        "insert into p values ('k')",
        "insert into ch values ('k')",
        "insert into c values ('k')",
        "insert into d values ('k')",
        "update p set a = 'k '",
        "select octet_length(a) from p",
        "update c set a = 'k '",
        "select x is null from d",
    )
    assert got[8:] == ["UPDATE 1", [(2,)], "UPDATE 1", [(True,)]]


@pytest.mark.backlog_fixed("RP-1579")
def test_a_failed_alter_table_leaves_the_rows_alone(conn: psycopg.Connection) -> None:
    """An ALTER TABLE whose second action fails changes nothing on 15.20.
    In autocommit, the first action's rewrite of the rows used to stay."""
    got = _run(
        conn,
        "create table c (a int, b int, v int, primary key (a, b))",
        "insert into c values (1, 2, 3), (1, 3, 3)",
        "alter table c drop constraint c_pkey, add primary key (v)",
        "select * from c order by b",
        "insert into c values (1, 2, 9)",
    )
    assert got[2] == ("23505", "Key (v)=(3) is duplicated.")
    assert got[3:] == [
        [(1, 2, 3), (1, 3, 3)],
        ("23505", "Key (a, b)=(1, 2) already exists."),
    ]


@pytest.mark.backlog_fixed("RP-1582")
def test_merge_updates_a_row_matched_without_its_blanks(conn: psycopg.Connection) -> None:
    """`merge ... on c.a = d.a when matched` over `'m'` and `'m  '` updates
    the row on 15.20; here nothing was matched: the join under it compared
    the stored values bytewise."""
    got = _run(
        conn,
        "create table c (a bpchar, v int)",
        "create table d (a bpchar, w int)",
        "insert into c values ('m', 20)",
        "insert into d values ('m  ', 1)",
        "merge into c using d on c.a = d.a when matched then update set v = 7",
        "select v from c",
    )
    assert got[4:] == ["MERGE 1", [(7,)]]


@pytest.mark.backlog_fixed("RP-1582")
def test_a_join_on_bpchar_columns_ignores_their_blanks(conn: psycopg.Connection) -> None:
    """A two-table join listing its columns, ON `bpchar` = `bpchar`, is
    `bpchareq`: 15.20 matches `'m'` to `'m  '` (RP-1582)."""
    got = _run(
        conn,
        "create table c (a bpchar, v int)",
        "create table d (a bpchar, w int)",
        "insert into c values ('m', 20)",
        "insert into d values ('m  ', 1)",
        "select c.v, d.w from c join d on c.a = d.a",
    )
    assert got[4] == [(20, 1)]


@pytest.mark.backlog_fixed("RP-1583")
def test_a_bpchar_key_under_a_dotted_name_keeps_its_blanks(conn: psycopg.Connection) -> None:
    """15.20 kept the blanks of any key column, whatever its name; a name a
    filter cannot address now keeps its value in a field of its own."""
    got = _run(
        conn,
        'create table c ("x.y" bpchar, b bpchar, primary key ("x.y", b))',
        "insert into c values ('k ', 'b ')",
        'select octet_length("x.y"), octet_length(b) from c',
        "insert into c values ('k', 'b')",
        """select count(*) from c where "x.y" = 'k'""",
        'alter table c rename column "x.y" to "$p.q"',
        'select octet_length("$p.q") from c',
    )
    assert got[2] == [(2, 2)]
    assert got[3] == ("23505", 'Key ("x.y", b)=(k, b) already exists.')
    assert got[4] == [(1,)]
    assert got[6] == [(2,)]


@pytest.mark.backlog_fixed("RP-1583")
def test_a_bpchar_key_named_like_a_key_field_is_keyed_trimmed(conn: psycopg.Connection) -> None:
    """15.20: a `bpchar` key named `_id` or `__k` keeps its blanks, and is
    still keyed by `bpchareq`."""
    got = _run(
        conn,
        'create table d ("_id" bpchar primary key, v int)',
        "insert into d values ('a  ', 1)",
        "insert into d values ('a', 2)",
        'select octet_length("_id"), v from d',
        'create table s ("__k" bpchar primary key)',
        "insert into s values ('q ')",
        """delete from s where "__k" = 'q' returning octet_length("__k")""",
    )
    assert got[2] == ("23505", "Key (_id)=(a) already exists.")
    assert got[3] == [(3, 1)]
    assert got[6] == [(2,)]


@pytest.mark.backlog_fixed("RP-1583")
def test_a_composite_key_member_under_a_dotted_name_is_found(conn: psycopg.Connection) -> None:
    """15.20: a filter on a composite key's `"x.y"` finds its row, and the
    DETAIL quotes the name (the member was keyed at the path `_id.x.y`)."""
    got = _run(
        conn,
        'create table p ("x.y" int, b int, primary key ("x.y", b))',
        "insert into p values (1, 2)",
        'select * from p where "x.y" = 1',
        "insert into p values (1, 2)",
    )
    assert got[2] == [(1, 2)]
    assert got[3] == ("23505", 'Key ("x.y", b)=(1, 2) already exists.')


@pytest.mark.backlog_fixed("RP-1585")
def test_a_primary_keys_definition_prints_its_include(conn: psycopg.Connection) -> None:
    """15.20 printed the INCLUDE columns, whichever statement made the key;
    CREATE TABLE's were not recorded, and the text read neither."""
    got = _run(
        conn,
        "create table c (a int, v int, primary key (a) include (v))",
        "create table d (a int, v int)",
        "alter table d add primary key (a) include (v)",
        "select pg_get_constraintdef(oid) from pg_constraint"
        " where conrelid in ('c'::regclass, 'd'::regclass)",
    )
    assert got[3] == [("PRIMARY KEY (a) INCLUDE (v)",)] * 2


@pytest.mark.backlog_fixed("RP-1581")
def test_a_blanks_only_cascade_into_a_child_key_keeps_its_blanks(
    conn: psycopg.Connection,
) -> None:
    """The cascade writes the child's key as written on 15.20; the trimmed
    key field is unchanged, so the row keeps its key."""
    got = _run(
        conn,
        "create table p (a bpchar primary key)",
        "create table ch (x bpchar references p on update cascade, primary key (x))",
        "insert into p values ('k')",
        "insert into ch values ('k')",
        "update p set a = 'k '",
        "select octet_length(x) from ch",
    )
    assert got[4:] == ["UPDATE 1", [(2,)]]
