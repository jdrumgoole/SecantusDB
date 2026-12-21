"""Regression and gap tests of what was found while working RP-1340 (a
unique violation's DETAIL shows the new row's value as written).

The expected answers were measured on a fresh private PostgreSQL 15.20
cluster in C.UTF-8 (2026-12-01), on the same statements.
"""

from __future__ import annotations

import uuid
from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.fixture
def conn(dsn: str) -> Iterator[psycopg.Connection]:
    """A connection with no `t` or `p` in `public`, before and after. The
    tables are not in a schema of their own: LIKE and MERGE find none
    outside `public` (RP-1563, RP-1460), which would hide what is tested."""
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop table if exists t, p cascade")
        try:
            yield c
        finally:
            c.execute("rollback")
            c.execute("drop table if exists t, p cascade")


def _diag(c: psycopg.Connection, sql: str) -> psycopg.errors.Diagnostic | None:
    """The error `sql` raises, or `None` when it succeeds."""
    try:
        c.execute(sql)
    except psycopg.Error as e:
        return e.diag
    return None


def _answer(c: psycopg.Connection, sql: str) -> tuple[str | None, str | None]:
    """`(SQLSTATE, DETAIL)` of the error `sql` raises, or `("ok", None)`."""
    d = _diag(c, sql)
    return ("ok", None) if d is None else (d.sqlstate, d.message_detail)


def _copy(c: psycopg.Connection, sql: str, data: str) -> psycopg.errors.Diagnostic | None:
    """The error a COPY of `data` raises, or `None` when it succeeds."""
    try:
        with c.cursor() as cur, cur.copy(sql) as copy:
            copy.write(data)
    except psycopg.Error as e:
        return e.diag
    return None


_TWO = ["create table t (i int, a bpchar unique)", "insert into t values (1, 'k'), (2, 'j')"]
_TWO_PK = [
    "create table t (i int unique, a bpchar primary key)",
    "insert into t values (1, 'k'), (2, 'j')",
]


@pytest.mark.backlog_fixed("RP-1340")
@pytest.mark.parametrize(
    ("setup", "statement", "detail"),
    [
        pytest.param(
            ["create table t (a bpchar unique)"],
            "insert into t values ('k'), ('j'), ('k  ')",
            "Key (a)=(k  ) already exists.",
            id="a later row of one INSERT",
        ),
        pytest.param(
            ["create table t (a bpchar primary key)"],
            "insert into t values ('k'), ('j'), ('k  ')",
            "Key (a)=(k  ) already exists.",
            id="a later row of one INSERT, primary key",
        ),
        pytest.param(
            _TWO,
            "update t set a = 'k  ' where i = 2",
            "Key (a)=(k  ) already exists.",
            id="UPDATE",
        ),
        pytest.param(
            _TWO_PK,
            "update t set a = 'k  ' where i = 2",
            "Key (a)=(k  ) already exists.",
            id="UPDATE of a primary key",
        ),
        pytest.param(
            _TWO_PK,
            "insert into t values (2, 'x') on conflict (i) do update set a = 'k  '",
            "Key (a)=(k  ) already exists.",
            id="ON CONFLICT DO UPDATE",
        ),
        pytest.param(
            _TWO_PK,
            "insert into t values (3, 'k  ') on conflict (i) do nothing",
            "Key (a)=(k  ) already exists.",
            id="ON CONFLICT on another key",
        ),
        pytest.param(
            _TWO,
            "merge into t using (select 2 as v) s on t.i = s.v"
            " when matched then update set a = 'k  '",
            "Key (a)=(k  ) already exists.",
            id="MERGE",
        ),
        pytest.param(
            [
                "create table t (a bpchar, b int, unique (a, b))",
                "insert into t values ('k', 1)",
            ],
            "insert into t values ('k  ', 1)",
            "Key (a, b)=(k  , 1) already exists.",
            id="two columns",
        ),
        pytest.param(
            [
                "create table t (a bpchar)",
                "create unique index on t ((coalesce(a, 'z'::bpchar)))",
                "insert into t values ('k')",
            ],
            "insert into t values ('k  ')",
            "Key (COALESCE(a, 'z'::bpchar))=(k  ) already exists.",
            id="an expression index",
        ),
    ],
)
def test_a_unique_violation_shows_the_attempted_key(
    conn: psycopg.Connection, setup: list[str], statement: str, detail: str
) -> None:
    """Every write path shows the refused row's key as written. Here each
    showed the storage index's key, its trailing blanks trimmed."""
    for s in setup:
        conn.execute(s)
    assert _answer(conn, statement) == ("23505", detail)


@pytest.mark.backlog_fixed("RP-1340")
@pytest.mark.parametrize(
    ("ddl", "detail"),
    [
        ("a bpchar unique", "Key (a)=(k  ) already exists."),
        ("a bpchar primary key", "Key (a)=(k  ) already exists."),
        (
            "a bpchar, exclude (a with =)",
            "Key (a)=(k  ) conflicts with existing key (a)=(k ).",
        ),
    ],
)
def test_a_copy_violation_shows_the_attempted_key(
    conn: psycopg.Connection, ddl: str, detail: str
) -> None:
    """COPY too, its CONTEXT line kept. The exclusion's existing key is a row
    the same COPY wrote, which only its own transaction can read."""
    conn.execute(f"create table t ({ddl})")
    d = _copy(conn, "copy t from stdin", "k \nk  \n")
    assert d is not None
    assert (d.message_detail, d.context) == (detail, "COPY t, line 2")
    assert conn.execute("select count(*) from t").fetchall() == [(0,)]


@pytest.mark.backlog_fixed("RP-1340")
@pytest.mark.parametrize(
    ("setup", "statement", "detail"),
    [
        pytest.param(
            ["create table t (a bpchar, exclude (a with =))", "insert into t values ('k ')"],
            "insert into t values ('k')",
            "Key (a)=(k) conflicts with existing key (a)=(k ).",
            id="bpchar",
        ),
        pytest.param(
            ["create table t (a bpchar, exclude (a with =))"],
            "insert into t values ('k '), ('k   ')",
            "Key (a)=(k   ) conflicts with existing key (a)=(k ).",
            id="a row of the same INSERT",
        ),
        pytest.param(
            [
                "create table t (i int, a bpchar, exclude (a with =))",
                "insert into t values (1, 'k '), (2, 'j')",
            ],
            "update t set a = 'k   ' where i = 2",
            "Key (a)=(k   ) conflicts with existing key (a)=(k ).",
            id="UPDATE",
        ),
        pytest.param(
            [
                "create table t (a bpchar, b int, exclude (a with =, b with =))",
                "insert into t values ('k ', 1)",
            ],
            "insert into t values ('k', 1)",
            "Key (a, b)=(k, 1) conflicts with existing key (a, b)=(k , 1).",
            id="two columns",
        ),
        pytest.param(
            ["create table t (a numeric, exclude (a with =))", "insert into t values (1.0)"],
            "insert into t values (1.00)",
            "Key (a)=(1.00) conflicts with existing key (a)=(1.0).",
            id="numeric",
        ),
        pytest.param(
            ["create table t (a float8, exclude (a with =))", "insert into t values ('-0')"],
            "insert into t values ('0')",
            "Key (a)=(0) conflicts with existing key (a)=(-0).",
            id="float8",
        ),
    ],
)
def test_an_exclusion_shows_both_keys_as_written(
    conn: psycopg.Connection, setup: list[str], statement: str, detail: str
) -> None:
    """An all-`=` EXCLUDE's DETAIL shows the new key and the existing row's
    own: equal keys need not print alike. Here both were the new row's."""
    for s in setup:
        conn.execute(s)
    assert _answer(conn, statement) == ("23P01", detail)


@pytest.mark.backlog_fixed("RP-1562")
@pytest.mark.parametrize(
    ("setup", "statement", "answer"),
    [
        pytest.param(
            ["create table t (a char(3) unique)", "insert into t values ('k')"],
            "insert into t values ('k')",
            ("23505", "Key (a)=(k  ) already exists."),
            id="char(3) unique",
        ),
        pytest.param(
            ["create table t (a char(5) primary key)", "insert into t values ('é')"],
            "insert into t values ('é')",
            ("23505", "Key (a)=(é    ) already exists."),
            id="char(5) primary key, by character",
        ),
        pytest.param(
            [
                "create table t (a char(3), b int, primary key (a, b))",
                "insert into t values ('k', 1)",
            ],
            "insert into t values ('k', 1)",
            ("23505", "Key (a, b)=(k  , 1) already exists."),
            id="char(3) in a composite key",
        ),
        pytest.param(
            ["create table t (a char(3), exclude (a with =))", "insert into t values ('k')"],
            "insert into t values ('k')",
            ("23P01", "Key (a)=(k  ) conflicts with existing key (a)=(k  )."),
            id="char(3) exclude",
        ),
        pytest.param(
            [
                "create table t (a char(3), b text)",
                "create unique index on t (a, lower(b))",
                "insert into t values ('k', 'x')",
            ],
            "insert into t values ('k', 'X')",
            ("23505", "Key (a, lower(b))=(k  , x) already exists."),
            id="char(3) beside an expression",
        ),
        pytest.param(
            [
                "create table t (a bpchar, b bpchar, unique nulls not distinct (a, b))",
                "insert into t values ('k', null)",
            ],
            "insert into t values ('k', null)",
            ("23505", "Key (a, b)=(k, null) already exists."),
            id="a NULL",
        ),
        pytest.param(
            [
                "create table t (a text)",
                "create unique index on t (lower(a)) nulls not distinct",
                "insert into t values (null)",
            ],
            "insert into t values (null)",
            ("23505", "Key (lower(a))=(null) already exists."),
            id="a NULL expression",
        ),
        pytest.param(
            ["create table t (a bytea unique)", r"insert into t values ('\x0102')"],
            r"insert into t values ('\x0102')",
            ("23505", r"Key (a)=(\x0102) already exists."),
            id="bytea",
        ),
        pytest.param(
            ["create table t (a interval unique)", "insert into t values ('1 day')"],
            "insert into t values ('1 day')",
            ("23505", "Key (a)=(1 day) already exists."),
            id="interval",
        ),
        pytest.param(
            ["create table t (a timestamp unique)", "insert into t values ('2020-01-02 03:04')"],
            "insert into t values ('2020-01-02 03:04')",
            ("23505", "Key (a)=(2020-01-02 03:04:00) already exists."),
            id="timestamp",
        ),
    ],
)
def test_a_violated_key_is_shown_as_its_text(
    conn: psycopg.Connection, setup: list[str], statement: str, answer: tuple[str, str]
) -> None:
    """A violated key's `char(n)` is padded and its NULL is `null`. Here the
    padding was dropped, a NULL in an expression index's key was empty, and
    a `bytea`, `interval` or `timestamp` showed its stored form
    (`Binary(0x0, AQI=)`)."""
    for s in setup:
        conn.execute(s)
    assert _answer(conn, statement) == answer


@pytest.mark.backlog_fixed("RP-1561")
@pytest.mark.parametrize(
    "ddl",
    [
        "create table t (like p)",
        "create table t (like p including all)",
        "create table t partition of p for values in (1)",
    ],
)
def test_a_copied_unsized_bpchar_stays_unsized(conn: psycopg.Connection, ddl: str) -> None:
    """LIKE and PARTITION OF keep an unsized `bpchar` unsized. Here the
    copied column was `char(1)`: 'abc' was refused 22001, and a COPY into
    the partition trimmed its value."""
    by = " partition by list (x)" if "partition of" in ddl else ""
    conn.execute(f"create table p (a bpchar default 'abc', b bpchar[], x int){by}")
    conn.execute(ddl)
    types = conn.execute(
        "select format_type(atttypid, atttypmod) from pg_attribute"
        " where attrelid = 't'::regclass and attnum > 0 order by attnum"
    ).fetchall()
    assert types == [("bpchar",), ("bpchar[]",), ("integer",)]
    assert _answer(conn, "insert into t values ('abc  ', '{xyz}', 1)") == ("ok", None)
    assert _copy(conn, "copy t (a, x) from stdin", "q  \t1\n") is None
    got = conn.execute("select octet_length(a) from t order by a").fetchall()
    assert got == [(5,), (3,)]


@pytest.mark.backlog_fixed("RP-1564")
@pytest.mark.parametrize(
    ("ddl", "constraint"),
    [
        ("a text unique", "t_a_key"),
        ("a bpchar unique", "t_a_key"),
        ("a text primary key", "t_pkey"),
        ('a text, constraint "x.y" unique (a)', "x.y"),
    ],
)
def test_a_violation_names_its_schema_and_constraint_apart(
    conn: psycopg.Connection, ddl: str, constraint: str
) -> None:
    """Outside `public`, the constraint field is the bare name. Here it
    carried the schema (`s1.t_a_key`), and over an expression index the
    schema field was `public`."""
    schema = f"rp1564_{uuid.uuid4().hex[:8]}"
    conn.execute(f"create schema {schema}")
    try:
        conn.execute(f"create table {schema}.t ({ddl})")
        conn.execute(f"insert into {schema}.t values ('k')")
        d = _diag(conn, f"insert into {schema}.t values ('k')")
        assert d is not None
        got = (d.sqlstate, d.schema_name, d.table_name, d.constraint_name)
        assert got == ("23505", schema, "t", constraint)
    finally:
        conn.execute(f"drop schema {schema} cascade")


@pytest.mark.backlog_fixed("RP-1563")
def test_like_resolves_a_schema(conn: psycopg.Connection) -> None:
    """LIKE finds a table in another schema, qualified or on the
    `search_path`. Both were 42P01 here until RP-1363's change to how a
    statement resolves the table it names (1718fa087)."""
    schema = f"rp1563_{uuid.uuid4().hex[:8]}"
    conn.execute(f"create schema {schema}")
    try:
        conn.execute(f"create table {schema}.src (a int)")
        qualified = _answer(conn, f"create table {schema}.l1 (like {schema}.src)")
        conn.execute(f"set search_path to {schema}")
        assert (qualified, _answer(conn, "create table l2 (like src)")) == (
            ("ok", None),
            ("ok", None),
        )
    finally:
        conn.execute("reset search_path")
        conn.execute(f"drop schema {schema} cascade")


@pytest.mark.backlog_fixed("RP-1556")
@pytest.mark.parametrize(
    "ddl",
    ["a int[] unique", "a int[], exclude (a with =)", "a int[], b int default 1, unique (a, b)"],
)
def test_a_unique_array_compares_the_whole_value(conn: psycopg.Connection, ddl: str) -> None:
    """`{1,3}` beside `{1,2}` is accepted, as `array_eq` compares the whole
    array, and a second `{1,2}` is refused. The storage index keyed each
    element, so the first was 23505 / 23P01 too."""
    conn.execute(f"create table t ({ddl})")
    conn.execute("insert into t (a) values ('{1,2}')")
    assert _answer(conn, "insert into t (a) values ('{1,3}')") == ("ok", None)
    assert _answer(conn, "insert into t (a) values ('{1,2}')")[0] in ("23505", "23P01")


@pytest.mark.backlog_fixed("RP-1557")
@pytest.mark.parametrize("ddl", ["a interval unique", "a interval primary key"])
def test_a_unique_sees_equal_intervals(conn: psycopg.Connection, ddl: str) -> None:
    """`'24:00'` equals `'1 day'` (`interval_eq`), so it is refused 23505.
    It was stored beside it."""
    conn.execute(f"create table t ({ddl})")
    conn.execute("insert into t values ('1 day')")
    assert _answer(conn, "insert into t values ('24:00')")[0] == "23505"


@pytest.mark.backlog_fixed("RP-1557")
@pytest.mark.parametrize(
    ("ddl", "sqlstate"),
    [("a numeric unique", "23505"), ("a numeric, exclude (a with =)", "23P01")],
)
def test_a_unique_sees_equal_wide_numerics(
    conn: psycopg.Connection, ddl: str, sqlstate: str
) -> None:
    """A numeric too wide for Decimal128 equals itself at another scale, so
    it is refused. Both were stored, each keyed by its text."""
    conn.execute(f"create table t ({ddl})")
    conn.execute("insert into t values (1e41::numeric)")
    got = _answer(conn, "insert into t values ((1e41::numeric)::numeric(60,2))")
    assert got[0] == sqlstate


_BIG = "100000000000000000000000000000000000000000"


@pytest.mark.backlog_fixed("RP-1557")
@pytest.mark.parametrize(
    ("ddl", "first", "second", "detail"),
    [
        (
            "a interval, exclude (a with =)",
            "'1 day'",
            "'24:00'",
            "Key (a)=(24:00:00) conflicts with existing key (a)=(1 day).",
        ),
        (
            "a numeric, exclude (a with =)",
            "1e41::numeric",
            "(1e41::numeric)::numeric(60,2)",
            f"Key (a)=({_BIG}.00) conflicts with existing key (a)=({_BIG}).",
        ),
    ],
)
def test_an_all_equals_exclusion_sees_equal_values(
    conn: psycopg.Connection, ddl: str, first: str, second: str, detail: str
) -> None:
    """An all-`=` EXCLUDE refuses an equal interval or wide numeric 23P01,
    naming both keys as written (PostgreSQL 15.20); the interval's was a
    23505."""
    conn.execute(f"create table t ({ddl})")
    conn.execute(f"insert into t values ({first})")
    assert _answer(conn, f"insert into t values ({second})") == ("23P01", detail)


@pytest.mark.backlog_fixed("RP-1557")
@pytest.mark.parametrize(
    ("ddl", "rows", "update"),
    [
        (
            "a numeric unique",
            "(1e40::numeric * 10), (1e42::numeric)",
            "(1e41::numeric)::numeric(60,2)",
        ),
        ("a interval unique", "('1 mon'), ('2 mon')", "'30 days'"),
    ],
)
def test_an_update_to_an_equal_value_is_refused(
    conn: psycopg.Connection, ddl: str, rows: str, update: str
) -> None:
    """An UPDATE to a value equal to another row's is 23505 too, and a
    batch of two equal wide numerics is."""
    conn.execute(f"create table t ({ddl})")
    conn.execute(f"insert into t values {rows}")
    assert (
        _answer(conn, f"update t set a = {update} where a = (select max(a) from t)")[0] == "23505"
    )
    if "numeric" in ddl:
        got = _answer(
            conn, "insert into t values (1e45::numeric), ((1e45::numeric)::numeric(60,2))"
        )
        assert got[0] == "23505"


@pytest.mark.backlog_fixed("RP-1558")
@pytest.mark.parametrize("how", ["copy t", "copy t1", "update t1"])
def test_a_partitions_violation_names_the_leafs_constraint(
    conn: psycopg.Connection, how: str
) -> None:
    """The violated index is the leaf's, `t1_a_b_key`. COPY and UPDATE
    named the root's, `t_a_b_key`."""
    conn.execute("create table t (a text, b int, unique (a, b)) partition by list (b)")
    conn.execute("create table t1 partition of t for values in (1)")
    conn.execute("insert into t values ('k', 1), ('j', 1)")
    if how.startswith("copy"):
        d = _copy(conn, f"{how} from stdin", "k\t1\n")
    else:
        d = _diag(conn, "update t1 set a = 'k' where a = 'j'")
    assert d is not None
    assert d.constraint_name == "t1_a_b_key"


def _fields(d: psycopg.errors.Diagnostic | None) -> tuple[str | None, ...] | None:
    return None if d is None else (d.sqlstate, d.table_name, d.constraint_name)


@pytest.mark.backlog_fixed("RP-1559")
@pytest.mark.parametrize(
    "statement",
    [
        "merge into t using (select 1 as v) s on false when not matched then insert values (s.v)",
        "do $$ begin insert into t values (1); end $$",
    ],
)
def test_a_violation_through_merge_or_plpgsql_keeps_its_fields(
    conn: psycopg.Connection, statement: str
) -> None:
    """The error keeps its table and constraint fields. `PlError` dropped
    them."""
    conn.execute("create table t (a int unique)")
    conn.execute("insert into t values (1)")
    assert _fields(_diag(conn, statement)) == ("23505", "t", "t_a_key")


@pytest.mark.backlog_fixed("RP-1559")
@pytest.mark.parametrize(
    ("statement", "index"),
    [
        ("create unique index ti on t (a)", "ti"),
        ("create unique index ti on t ((a + 1))", "ti"),
        ("alter table t add unique (a)", "t_a_key"),
        ("alter table t add primary key (a)", "t_pkey"),
    ],
)
def test_an_index_builds_violation_names_its_index(
    conn: psycopg.Connection, statement: str, index: str
) -> None:
    """`could not create unique index` carries the table and the index as its
    constraint (`errtableconstraint`). It carried neither."""
    conn.execute("create table t (a int)")
    conn.execute("insert into t values (1), (1)")
    assert _fields(_diag(conn, statement)) == ("23505", "t", index)


@pytest.mark.backlog_fixed("RP-1560")
def test_an_expression_key_is_printed_pretty(conn: psycopg.Connection) -> None:
    """The DETAIL's key is `pg_get_indexdef_columns(..., true)`'s, pretty.
    It was `pg_get_indexdef`'s: `Key (((a)::bpchar))=(k)`."""
    conn.execute("create table t (a text)")
    conn.execute("create unique index on t ((a::bpchar))")
    conn.execute("insert into t values ('k')")
    assert _answer(conn, "insert into t values ('k')") == (
        "23505",
        "Key ((a::bpchar))=(k) already exists.",
    )


@pytest.mark.backlog_fixed("RP-1438")
@pytest.mark.parametrize(
    ("ty", "value", "shown"),
    [
        ("bool", "true", "t"),
        ("timestamptz", "2020-01-02 03:04:05+00", "2020-01-02 03:04:05+00"),
        ("inet", "10.0.0.1", "10.0.0.1"),
    ],
)
def test_a_violated_key_uses_the_types_output(
    conn: psycopg.Connection, ty: str, value: str, shown: str
) -> None:
    """A violated key goes through its type's output function. It was
    `value_text`: `true`, no zone, and a stored `/32`."""
    conn.execute("set timezone to 'UTC'")
    conn.execute(f"create table t (a {ty} unique)")
    conn.execute(f"insert into t values ('{value}')")
    assert _answer(conn, f"insert into t values ('{value}')") == (
        "23505",
        f"Key (a)=({shown}) already exists.",
    )


@pytest.mark.backlog_fixed("RP-1438")
@pytest.mark.parametrize(
    "build",
    [
        "create unique index t_x on t (b, c, i)",
        "create unique index t_x on t (b, c, i) where c is not null",
        "alter table t add constraint t_x unique (b, c, i)",
    ],
)
def test_a_duplicated_key_uses_the_types_output(conn: psycopg.Connection, build: str) -> None:
    """A UNIQUE index built over rows that collide shows the key by its
    types' output functions: a `bool` as `t`, a `char(n)` padded, an `inet`
    without its `/32`. Measured on PostgreSQL 15.20."""
    conn.execute("create table t (b bool, c char(4), i inet)")
    conn.execute("insert into t values (true, 'a', '8.0.0.1'), (true, 'a', '8.0.0.1')")
    assert _answer(conn, build) == ("23505", "Key (b, c, i)=(t, a   , 8.0.0.1) is duplicated.")
