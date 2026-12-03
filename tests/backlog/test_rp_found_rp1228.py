"""Gap and regression tests for what RP-1228 (a partition key's collation
orders its bounds and routes its rows) covers and found. Every answer was
measured on PostgreSQL 15.20, on a private cluster."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_CI = "create collation ci1228 (provider = icu, locale = 'und-u-ks-level2', deterministic = false)"
_KC = (
    "create collation kc1228 (provider = icu, locale = 'und-u-ks-level1-kc-true',"
    " deterministic = false)"
)
_RESET = [
    "drop view if exists v1228",
    "drop table if exists p1228, q1228 cascade",
    "drop domain if exists d1228",
    "drop type if exists mood1228",
    "drop collation if exists ci1228",
    "drop collation if exists kc1228",
]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _run(dsn: str, statements: list[str], *, full: bool = False) -> list[object]:
    """Each statement's rows, status, or error: its SQLSTATE and message,
    and with `full` its detail and cursor position."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = error")
        for q in _RESET:
            c.execute(q)
        try:
            for q in statements:
                try:
                    cur = c.execute(q)
                except psycopg.Error as e:
                    d = e.diag
                    error: tuple[object, ...] = (e.sqlstate, d.message_primary)
                    if full:
                        error += (d.message_detail, d.statement_position)
                    out.append(error)
                    continue
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
        finally:
            for q in _RESET:
                c.execute(q)
    return out


def _no_partition(table: str = "p1228") -> tuple[str, str]:
    return ("23514", f'no partition of relation "{table}" found for row')


def _overlap(new: str, old: str) -> tuple[str, str]:
    return ("42P17", f'partition "{new}" would overlap partition "{old}"')


def _check(table: str, name: str) -> tuple[str, str]:
    return ("23514", f'new row for relation "{table}" violates check constraint "{name}"')


@pytest.mark.backlog_fixed("RP-1228")
def test_sibling_bounds_compare_under_the_keys_collation(dsn: str) -> None:
    """`partition_rbound_cmp` compares two bounds under `partcollation`:
    ICU sorts `a < A < b < B < C`. Compared bytewise, overlapping
    partitions were created and good ones refused as empty."""
    assert _run(
        dsn,
        [
            'create table p1228 (t text) partition by range (t collate "und-x-icu")',
            "create table pa1228 partition of p1228 for values from ('a') to ('b')",
            "create table pb1228 partition of p1228 for values from ('A') to ('B')",
            "create table pc1228 partition of p1228 for values from ('b') to ('C')",
            "create table pe1228 partition of p1228 for values from ('C') to ('d')",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("pb1228", "pa1228"),
        "CREATE TABLE",
        "CREATE TABLE",
    ]


@pytest.mark.backlog_fixed("RP-1228")
def test_a_nondeterministic_list_key_matches_what_it_calls_equal(dsn: str) -> None:
    """A list key's values are equal as its collation has it."""
    assert _run(
        dsn,
        [
            _CI,
            "create table p1228 (t text) partition by list (t collate ci1228)",
            "create table pa1228 partition of p1228 for values in ('a')",
            "create table pb1228 partition of p1228 for values in ('A')",
            "create table pc1228 partition of p1228 for values in ('b', null)",
            "insert into p1228 values ('A'), ('B'), (null)",
            "select tableoid::regclass::text, t from p1228 order by 1, 2",
        ],
    ) == [
        "CREATE COLLATION",
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("pb1228", "pa1228"),
        "CREATE TABLE",
        "INSERT 0 3",
        [("pa1228", "A"), ("pc1228", "B"), ("pc1228", None)],
    ]


@pytest.mark.backlog_fixed("RP-1228")
@pytest.mark.parametrize("key", ['t collate "C"', "t text_pattern_ops"])
def test_the_keys_order_wins_over_the_columns(dsn: str, key: str) -> None:
    """A key of COLLATE "C", or of a pattern class, over a column of an ICU
    collation compares bytes, for a row written and for one read: `tableoid`
    compared under the column's collation and named the wrong partition."""
    assert _run(
        dsn,
        [
            f'create table p1228 (t text collate "und-x-icu") partition by range ({key})',
            "create table pa1228 partition of p1228 for values from ('a') to ('b')",
            "insert into p1228 values ('A')",
            "create table pb1228 partition of p1228 for values from ('A') to ('B')",
            "insert into p1228 values ('A')",
            "select tableoid::regclass::text, t from p1228",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        _no_partition(),
        "CREATE TABLE",
        "INSERT 0 1",
        [("pb1228", "A")],
    ]


@pytest.mark.backlog_fixed("RP-1228")
def test_attach_detach_and_default_use_the_keys_collation(dsn: str) -> None:
    """ATTACH checks a table's rows, DETACH takes them, and a new bound is
    checked against the DEFAULT partition's, all under the collation."""
    assert _run(
        dsn,
        [
            'create table p1228 (t text) partition by range (t collate "und-x-icu")',
            "create table q1228 (t text)",
            "insert into q1228 values ('A')",
            "alter table p1228 attach partition q1228 for values from ('a') to ('b')",
            "create table pd1228 partition of p1228 default",
            "insert into p1228 values ('B')",
            "select tableoid::regclass::text, t from p1228 order by 1",
            "create table pb1228 partition of p1228 for values from ('b') to ('c')",
            "alter table p1228 detach partition q1228",
            "select t from q1228",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        "INSERT 0 1",
        "ALTER TABLE",
        "CREATE TABLE",
        "INSERT 0 1",
        [("pd1228", "B"), ("q1228", "A")],
        (
            "23514",
            'updated partition constraint for default partition "pd1228" would be'
            " violated by some row",
        ),
        "ALTER TABLE",
        [("A",)],
    ]


@pytest.mark.backlog_fixed("RP-1228")
def test_a_multi_column_key_compares_each_under_its_own(dsn: str) -> None:
    """A collated column and an `int` in one key."""
    assert _run(
        dsn,
        [
            'create table p1228 (t text, n int) partition by range (t collate "und-x-icu", n)',
            "create table pa1228 partition of p1228 for values from ('a', 1) to ('A', 5)",
            "insert into p1228 values ('a', 1), ('A', 4)",
            "insert into p1228 values ('a', 0)",
            "insert into p1228 values ('A', 5)",
        ],
    ) == ["CREATE TABLE", "CREATE TABLE", "INSERT 0 2", _no_partition(), _no_partition()]


@pytest.mark.backlog_fixed("RP-1439")
def test_a_check_compares_as_a_where_does(dsn: str) -> None:
    """A CHECK compares under its collation and in its enum's and network
    type's order. It compared the stored text: it refused good rows and
    stored bad ones (`'sad'` passed `m > 'ok'`)."""
    assert _run(
        dsn,
        [
            "create type mood1228 as enum ('sad', 'ok', 'happy')",
            'create table p1228 (t text collate "und-x-icu", m mood1228, i inet,'
            " constraint ct check (t < 'b'), constraint cm check (m > 'ok'),"
            " constraint ci check (i > '9.0.0.1'))",
            "insert into p1228 values ('A', 'happy', '10.0.0.1')",
            "insert into p1228 (t) values ('B')",
            "insert into p1228 (m) values ('sad')",
            "insert into p1228 (i) values ('8.0.0.1')",
        ],
    ) == [
        "CREATE TYPE",
        "CREATE TABLE",
        "INSERT 0 1",
        _check("p1228", "ct"),
        _check("p1228", "cm"),
        _check("p1228", "ci"),
    ]


@pytest.mark.backlog_fixed("RP-1439")
def test_a_view_check_and_a_partial_unique_index_compare_so_too(dsn: str) -> None:
    """`WITH CHECK OPTION` and a partial unique index's predicate."""
    assert _run(
        dsn,
        [
            'create table p1228 (t text collate "und-x-icu", n int)',
            "create view v1228 as select * from p1228 where t >= 'a' and t < 'b' with check option",
            "insert into v1228 values ('A', 1)",
            "insert into v1228 values ('B', 1)",
            "create unique index px1228 on p1228 (n) where t < 'b'",
            "insert into p1228 values ('B', 1), ('B', 1)",
            "insert into p1228 values ('a', 1)",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE VIEW",
        "INSERT 0 1",
        ("44000", 'new row violates check option for view "v1228"'),
        "CREATE INDEX",
        "INSERT 0 2",
        ("23505", 'duplicate key value violates unique constraint "px1228"'),
    ]


@pytest.mark.backlog_fixed("RP-1439")
def test_a_check_of_conflicting_collations_fails_when_it_compares(dsn: str) -> None:
    """Two implicit collations conflict when the operator runs
    (`check_collation_set`), so the table is created, and a NULL operand
    passes: the operator is strict."""
    conflict = ("42P22", "could not determine which collation to use for string comparison")
    assert _run(
        dsn,
        [
            'create table p1228 (a text collate "C", b text collate "und-x-icu", check (a < b))',
            "insert into p1228 values (null, 'x'), ('x', null)",
            "insert into p1228 values ('a', 'b')",
        ],
    ) == ["CREATE TABLE", "INSERT 0 2", conflict]


@pytest.mark.backlog_fixed("RP-1440")
def test_arrays_and_padded_strings_compare_under_a_collation(dsn: str) -> None:
    """`array_cmp` compares the elements under the operator's collation,
    and `bpcharcmp` ignores padding. An array was compared as its text, a
    `char(n)` with the padding a cast gives it."""
    assert _run(
        dsn,
        [
            "create table p1228 (a text[], c char(3))",
            "insert into p1228 values ('{A}', 'A')",
            "select a from p1228 where a collate \"und-x-icu\" > '{a}'::text[]",
            "select a from p1228 where a collate \"und-x-icu\" < '{b}'",
            "select a from p1228 where c collate \"und-x-icu\" > 'a'::char(3)",
        ],
    ) == ["CREATE TABLE", "INSERT 0 1", [(["A"],)], [(["A"],)], [(["A"],)]]


@pytest.mark.backlog_fixed("RP-1441")
@pytest.mark.parametrize(
    ("ty", "low", "high", "value"),
    [("mood1228", "sad", "happy", "ok"), ("inet", "9.0.0.0", "11.0.0.0", "10.0.0.1")],
)
def test_enum_and_network_bounds_are_in_their_types_order(
    dsn: str, ty: str, low: str, high: str, value: str
) -> None:
    """The bounds were compared as text, so each range was refused as
    empty."""
    assert _run(
        dsn,
        [
            "create type mood1228 as enum ('sad', 'ok', 'happy')",
            f"create table p1228 (k {ty}) partition by range (k)",
            f"create table pa1228 partition of p1228 for values from ('{low}') to ('{high}')",
            f"insert into p1228 values ('{value}')",
            "select tableoid::regclass::text from p1228",
        ],
    ) == ["CREATE TYPE", "CREATE TABLE", "CREATE TABLE", "INSERT 0 1", [("pa1228",)]]


@pytest.mark.backlog_fixed("RP-1442")
def test_an_unrouted_rows_detail_computes_an_expression_key(dsn: str) -> None:
    """Each key as `pg_get_partkeydef_columns` prints it, with its value.
    An expression key's value was always `null`."""
    answer = _run(
        dsn,
        [
            'create table p1228 ("X" int, t text) partition by range ("X", lower(t), (t || \'q\'))',
            "insert into p1228 values (5, 'Z')",
        ],
        full=True,
    )
    assert answer == [
        "CREATE TABLE",
        (
            *_no_partition(),
            'Partition key of the failing row contains ("X", lower(t), '
            "(t || 'q'::text)) = (5, z, Zq).",
            None,
        ),
    ]


@pytest.mark.backlog_fixed("RP-1448")
def test_a_partition_keys_table_depends_on_its_collation(dsn: str) -> None:
    """The table depends on the collation (`StorePartitionKey`): DROP is
    refused, CASCADE drops the table, and RENAME is followed. The drop was
    allowed, after which the key compared bytes and said nothing."""
    refused = "cannot drop collation ci1228 because other objects depend on it"
    assert _run(
        dsn,
        [
            _CI,
            "create table p1228 (n int, t text collate ci1228) partition by list (t)",
            "create table pa1228 partition of p1228 for values in ('a')",
            "create table q1228 (u text) partition by range (u collate ci1228)",
            "drop collation ci1228",
            "alter collation ci1228 rename to cj1228",
            "insert into p1228 values (1, 'A')",
            "select tableoid::regclass::text, t from p1228",
            "alter collation cj1228 rename to ci1228",
            "drop collation ci1228 cascade",
            "select to_regclass('p1228'), to_regclass('pa1228'), to_regclass('q1228')",
        ],
        full=True,
    ) == [
        "CREATE COLLATION",
        "CREATE TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        (
            "2BP01",
            refused,
            "table p1228 depends on collation ci1228\ntable q1228 depends on collation ci1228",
            None,
        ),
        "ALTER COLLATION",
        "INSERT 0 1",
        [("pa1228", "A")],
        "ALTER COLLATION",
        "DROP COLLATION",
        [(None, None, None)],
    ]


@pytest.mark.backlog_fixed("RP-1435")
def test_a_bound_error_points_at_its_datum(dsn: str) -> None:
    """`check_new_partition_bound` points at the datum; there was no
    position."""
    answer = _run(
        dsn,
        [
            "create table p1228 (n int) partition by range (n)",
            "create table pa1228 partition of p1228 for values from (1) to (5)",
            "create table pb1228 partition of p1228 for values from (2) to (3)",
            "create table pc1228 partition of p1228 for values from (9) to (8)",
        ],
        full=True,
    )
    assert answer == [
        "CREATE TABLE",
        "CREATE TABLE",
        (*_overlap("pb1228", "pa1228"), None, "57"),
        (
            "42P17",
            'empty range bound specified for partition "pc1228"',
            "Specified lower bound (9) is greater than or equal to upper bound (8).",
            "57",
        ),
    ]


@pytest.mark.backlog_fixed("RP-1435")
def test_a_checks_collation_conflict_points_at_the_clause(dsn: str) -> None:
    """42P21 points at the second COLLATE; there was no position."""
    q = 'create table p1228 (a text, check (a collate "C" < a collate "und-x-icu"))'
    assert _run(dsn, [q], full=True) == [
        (
            "42P21",
            'collation mismatch between explicit collations "C" and "und-x-icu"',
            None,
            str(q.rindex("collate") + 1),
        )
    ]


@pytest.mark.backlog_fixed("RP-1436")
def test_a_hash_key_hashes_under_its_collation(dsn: str) -> None:
    """Values the key's collation calls equal share a partition, whatever
    their bytes; each was hashed by its bytes."""
    assert _run(
        dsn,
        [
            _CI,
            "create table p1228 (t text) partition by hash (t collate ci1228)",
            *(
                f"create table p{r}1228 partition of p1228"
                f" for values with (modulus 4, remainder {r})"
                for r in range(4)
            ),
            "insert into p1228 values ('a'), ('A'), ('b'), ('B'), ('c'), ('C')",
            'select lower(t collate "C"), count(distinct tableoid) from p1228'
            " group by 1 order by 1",
        ],
    )[-2:] == ["INSERT 0 6", [("a", 1), ("b", 1), ("c", 1)]]


@pytest.mark.backlog_fixed("RP-1436")
def test_a_collated_hash_key_lands_where_postgresql_puts_it(dsn: str) -> None:
    """`hashtextextended` / `hashbpcharextended` hash ICU4C's sort key,
    NUL included, under a nondeterministic collation: each row is in the
    partition PostgreSQL 15.20 (ICU 79) puts it in, a NULL key skipped, a
    `char(n)` key's padding ignored, and a case-level collation's `a` and
    `á` together but `A` apart."""
    hash_partitions = [
        f"create table {t}{r}1228 partition of {t}1228 for values with (modulus {m}, remainder {r})"
        for t, m in (("p", 3), ("q", 2))
        for r in range(m)
    ]
    answer = _run(
        dsn,
        [
            _CI,
            _KC,
            "create table p1228 (t text, n int) partition by hash (t collate ci1228, n)",
            "create table q1228 (c char(4) collate ci1228, s varchar(5))"
            " partition by hash (c, s collate kc1228)",
            *hash_partitions,
            "insert into p1228 values ('a', 1), ('A', 1), ('b', 2), ('B', 2),"
            " ('straße', 3), ('STRASSE', 3), (null, 4), ('é', null)",
            "insert into q1228 values ('x', 'a'), ('X ', 'á'), ('y', 'A'), ('Y', 'b'), ('z', 'B')",
            'select tableoid::regclass::text, t, n from p1228 order by t collate "C", n',
            'select tableoid::regclass::text, c, s from q1228 order by c collate "C", s',
        ],
    )
    assert answer[-2:] == [
        [
            ("p01228", "A", 1),
            ("p21228", "B", 2),
            ("p11228", "STRASSE", 3),
            ("p01228", "a", 1),
            ("p21228", "b", 2),
            ("p21228", "straße", 3),
            ("p01228", "é", None),
            ("p01228", None, 4),
        ],
        [
            ("q11228", "X   ", "á"),
            ("q11228", "Y   ", "b"),
            ("q11228", "x   ", "a"),
            ("q01228", "y   ", "A"),
            ("q11228", "z   ", "B"),
        ],
    ]


@pytest.mark.backlog_fixed("RP-1831")
def test_an_icu_case_level_tells_case_apart(dsn: str) -> None:
    """`kc-true` adds the case level: at level 1 it tells `a` from `A` but
    not from `á`, and lowercase sorts first. The keyword was ignored, so
    `a` and `A` were equal. Measured on PostgreSQL 15.20."""
    assert _run(
        dsn,
        [
            _KC,
            "select 'a' = 'A' collate kc1228, 'a' = 'á' collate kc1228,"
            " 'a' < 'A' collate kc1228, 'b' > 'A' collate kc1228",
        ],
    ) == ["CREATE COLLATION", [(False, True, True, True)]]


@pytest.mark.backlog_fixed("RP-1832")
def test_a_literal_against_a_char_n_drops_its_blanks(dsn: str) -> None:
    """An untyped literal against a `char(n)` is a `bpchar`, so `bpchareq`
    / `bpcharcmp` compare it without its trailing blanks under a locale
    collation too, in `IN` as well; a `text` one keeps them. The literal
    was keyed with its blanks: `k = 'R  '` was false. Measured on
    PostgreSQL 15.20."""
    assert _run(
        dsn,
        [
            _CI,
            "create table p1228 (k char(3) collate ci1228)",
            "insert into p1228 values ('r')",
            "select k = 'R  ', 'R  ' = k, k < 'r ', k in ('R  ', 'x'),"
            " k >= 'r  ' collate \"und-x-icu\", k = 'R '::text from p1228",
        ],
    ) == [
        "CREATE COLLATION",
        "CREATE TABLE",
        "INSERT 0 1",
        [(True, True, False, True, True, False)],
    ]


@pytest.mark.backlog_fixed("RP-1437")
def test_pg_get_partition_constraintdef_prints_the_constraint(dsn: str) -> None:
    """The partition's constraint as SQL; it was refused, 0A000."""
    assert _run(
        dsn,
        [
            "create table p1228 (t text) partition by list (t)",
            "create table pa1228 partition of p1228 for values in ('a', 'b')",
            "select pg_get_partition_constraintdef('pa1228'::regclass)",
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        [("((t IS NOT NULL) AND (t = ANY (ARRAY['a'::text, 'b'::text])))",)],
    ]


@pytest.mark.backlog_fixed("RP-1438")
def test_a_failing_rows_detail_uses_the_types_output(dsn: str) -> None:
    """Each value goes through its type's output function; an `inet`
    showed its stored `/32` and a `char(n)` lost its padding."""
    answer = _run(
        dsn,
        [
            "create table p1228 (i inet, c char(3), constraint ck check (i > '9.0.0.1'))",
            "insert into p1228 values ('8.0.0.1', 'x')",
        ],
        full=True,
    )
    assert answer == [
        "CREATE TABLE",
        (*_check("p1228", "ck"), "Failing row contains (8.0.0.1, x  ).", None),
    ]


@pytest.mark.backlog_fixed("RP-1438")
def test_a_partition_keys_detail_uses_the_types_output(dsn: str) -> None:
    """`ExecBuildSlotPartitionKeyDescription` prints each key value by its
    type's output function: a `char(n)` padded, a `bool` (a column's, and
    an expression's) as `t`. A failing row's `char(n)[]` elements are padded
    too. Measured on PostgreSQL 15.20."""
    answer = _run(
        dsn,
        [
            "create table p1228 (c char(3), b bool) partition by list (c)",
            "create table q1228 (b bool, i inet) partition by range ((i < '9.0.0.0'::inet))",
            "insert into p1228 values ('x', true)",
            "insert into q1228 values (true, '8.0.0.1')",
            "drop table p1228",
            "create table p1228 (b bool, ca char(3)[], constraint ck check (not b))",
            "insert into p1228 values (true, array['y'])",
        ],
        full=True,
    )
    assert answer == [
        "CREATE TABLE",
        "CREATE TABLE",
        (
            "23514",
            'no partition of relation "p1228" found for row',
            "Partition key of the failing row contains (c) = (x  ).",
            None,
        ),
        (
            "23514",
            'no partition of relation "q1228" found for row',
            "Partition key of the failing row contains ((i < '9.0.0.0'::inet)) = (t).",
            None,
        ),
        "DROP TABLE",
        "CREATE TABLE",
        (*_check("p1228", "ck"), 'Failing row contains (t, {"y  "}).', None),
    ]
