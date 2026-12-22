"""Gap and regression tests for what RP-1435 (a partition bound's errors,
and a CHECK's collation conflict, point at what PostgreSQL points at)
covers and found. Every answer was measured on PostgreSQL 15.20, on a
private cluster."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_RESET = ["drop table if exists p1435, q1435, x1435 cascade"]


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _run(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's rows, status, or error: its SQLSTATE, message,
    detail and cursor position."""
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
                    out.append(
                        (e.sqlstate, d.message_primary, d.message_detail, d.statement_position)
                    )
                    continue
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
        finally:
            for q in _RESET:
                c.execute(q)
    return out


def _overlap(new: str, old: str, at: int) -> tuple[str, str, None, str]:
    return ("42P17", f'partition "{new}" would overlap partition "{old}"', None, str(at))


def _at(q: str, token: str, nth: int = 1) -> int:
    """The 1-based position of the `nth` occurrence of `token` in `q`."""
    i = -1
    for _ in range(nth):
        i = q.index(token, i + 1)
    return i + 1


@pytest.mark.backlog_fixed("RP-1435")
def test_a_range_overlap_points_at_the_datum_that_decided(dsn: str) -> None:
    """`check_new_partition_bound` points at the lower datum when the new
    lower bound is inside a partition and at the upper datum when the new
    range reaches into the next one, in each case at the column where
    `partition_rbound_cmp` stopped. None had a position."""
    make = "create table {} partition of p1435 for values from {} to {}"
    b = make.format("b1435", "(1, 5)", "(1, 20)")
    c = make.format("c1435", "(0, 0)", "(1, 5)")
    e = make.format("e1435", "(0, 0)", "(3, 0)")
    f = make.format("f1435", "(1, 12)", "(1, 11)")
    g = make.format("g1435", "(minvalue, minvalue)", "(maxvalue, maxvalue)")
    assert _run(
        dsn,
        [
            "create table p1435 (a int, b int) partition by range (a, b)",
            make.format("a1435", "(1, 1)", "(1, 10)"),
            b,
            c,
            e,
            f,
            g,
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("b1435", "a1435", _at(b, "5)")),
        _overlap("c1435", "a1435", _at(c, "5)")),
        _overlap("e1435", "a1435", _at(e, "3, 0")),
        (
            "42P17",
            'empty range bound specified for partition "f1435"',
            "Specified lower bound (1, 12) is greater than or equal to upper bound (1, 11).",
            str(_at(f, "12")),
        ),
        _overlap("g1435", "a1435", _at(g, "maxvalue")),
    ]


@pytest.mark.backlog_fixed("RP-1435")
def test_a_datum_written_as_a_cast_is_reported_at_its_leftmost_part(dsn: str) -> None:
    """`exprLocation` of `date '...'` is the type's name."""
    q = (
        "create table b1435 partition of p1435"
        " for values from ('2023-01-15') to (date '2024-01-10')"
    )
    assert _run(
        dsn,
        [
            "create table p1435 (d date) partition by range (d)",
            "create table a1435 partition of p1435 for values from ('2024-1-1') to ('2024-2-1')",
            q,
        ],
    )[-1] == _overlap("b1435", "a1435", _at(q, "date"))


@pytest.mark.backlog_fixed("RP-1435")
def test_list_hash_and_default_conflicts_have_their_positions(dsn: str) -> None:
    """A list's clashing value, and the bound clause itself for a hash
    overlap, a second DEFAULT, and a clause of the wrong strategy; ATTACH
    PARTITION likewise, and a statement after another in one query string
    counts from the string's start."""
    lb = "create table b1435 partition of p1435 for values in ('c', 'b', 'a')"
    lc = "create table c1435 partition of p1435 for values in ('d', null)"
    ld = "create table d1435 partition of p1435 default"
    lw = "create table e1435 partition of p1435 for values from ('a') to ('b')"
    at = "alter table p1435 attach partition x1435 for values in ('q', 'a')"
    ad = "alter table p1435 attach partition x1435 default"
    hb = "create table b1435 partition of q1435 for values with (modulus 8, remainder 4)"
    two = "select 1; " + lb
    assert _run(
        dsn,
        [
            "create table p1435 (t text) partition by list (t)",
            "create table a1435 partition of p1435 for values in ('a', 'b', null)",
            "create table z1435 partition of p1435 default",
            "create table x1435 (t text)",
            lb,
            lc,
            ld,
            lw,
            at,
            ad,
            two,
            "create table q1435 (n int) partition by hash (n)",
            "create table h1435 partition of q1435 for values with (modulus 4, remainder 0)",
            hb,
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("b1435", "a1435", _at(lb, "'b'")),
        _overlap("c1435", "a1435", _at(lc, "null")),
        (
            "42P17",
            'partition "d1435" conflicts with existing default partition "z1435"',
            None,
            str(_at(ld, "default")),
        ),
        (
            "42P16",
            "invalid bound specification for a list partition",
            None,
            str(_at(lw, "from")),
        ),
        _overlap("x1435", "a1435", _at(at, "'a'")),
        (
            "42P17",
            'partition "x1435" conflicts with existing default partition "z1435"',
            None,
            str(_at(ad, "default")),
        ),
        _overlap("b1435", "a1435", _at(two, "'b'")),
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("b1435", "h1435", _at(hb, "with")),
    ]


@pytest.mark.backlog_fixed("RP-1435")
def test_a_checks_collation_conflict_is_positioned_as_the_statement_has_it(dsn: str) -> None:
    """A column's CHECK points at its conflicting COLLATE as a table's
    does; ALTER TABLE ADD cooks the constraint with no query text, so its
    42P21 has no position."""
    message = 'collation mismatch between explicit collations "C" and "und-x-icu"'
    column = 'create table p1435 (a text check (a collate "C" < a collate "und-x-icu"), b int)'
    assert _run(
        dsn,
        [
            column,
            "create table p1435 (a text)",
            'alter table p1435 add check (a collate "C" < a collate "und-x-icu")',
        ],
    ) == [
        ("42P21", message, None, str(_at(column, "collate", 2))),
        "CREATE TABLE",
        ("42P21", message, None, None),
    ]


@pytest.mark.backlog_fixed("RP-1752")
def test_an_overlap_names_the_partition_the_bound_search_finds(dsn: str) -> None:
    """A list's values are looked up in the order written, so the first
    one held decides the partition named; a range names the partition its
    lower bound is in, or the next one up. The first overlapping sibling
    by name was reported: `a1435` in both cases here."""
    lq = "create table c1435 partition of q1435 for values in ('z', 'e', 'a')"
    rq = "create table c1435 partition of p1435 for values from (minvalue, minvalue) to (1, 2)"
    assert _run(
        dsn,
        [
            "create table q1435 (t text) partition by list (t)",
            "create table a1435 partition of q1435 for values in ('a')",
            "create table b1435 partition of q1435 for values in ('e')",
            lq,
            "drop table q1435",
            "create table p1435 (a int, b int) partition by range (a, b)",
            "create table a1435 partition of p1435 for values from (1, 1) to (1, 10)",
            "create table b1435 partition of p1435 for values from (1, minvalue) to (1, 1)",
            rq,
        ],
    ) == [
        "CREATE TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("c1435", "b1435", _at(lq, "'e'")),
        "DROP TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        "CREATE TABLE",
        _overlap("c1435", "b1435", _at(rq, "2)")),
    ]


@pytest.mark.backlog_fixed("RP-1753")
def test_a_hash_modulus_errors_detail_reads_as_postgresqls(dsn: str) -> None:
    """`not a factor of 8` and `not divisible by 8`; the detail read `not a
    factor of modulus 8` and `not divisible by of modulus 8`."""
    message = "every hash partition modulus must be a factor of the next larger modulus"
    make = "create table {} partition of p1435 for values with (modulus {}, remainder 1)"
    assert _run(
        dsn,
        [
            "create table p1435 (n int) partition by hash (n)",
            "create table a1435 partition of p1435 for values with (modulus 8, remainder 0)",
            make.format("b1435", 3),
            make.format("c1435", 12),
        ],
    )[2:] == [
        (
            "42P17",
            message,
            'The new modulus 3 is not a factor of 8, the modulus of existing partition "a1435".',
            None,
        ),
        (
            "42P17",
            message,
            'The new modulus 12 is not divisible by 8, the modulus of existing partition "a1435".',
            None,
        ),
    ]


@pytest.mark.backlog_fixed("RP-1754")
def test_a_null_range_bound_is_an_invalid_object_definition(dsn: str) -> None:
    """42P17 (`transformPartitionRangeBound`), with no position; 42P16
    was reported."""
    assert _run(
        dsn,
        [
            "create table p1435 (n int) partition by range (n)",
            "create table a1435 partition of p1435 for values from (null) to (3)",
        ],
    )[-1] == ("42P17", "cannot specify NULL in range bound", None, None)


@pytest.mark.backlog_fixed("RP-1755")
def test_explicit_collations_conflict_below_an_operator(dsn: str) -> None:
    """`assign_collations_walker` carries an explicit collation up through
    `||`, so two of them conflict wherever they meet; only the two operands
    of one comparison were looked at, and these ran."""
    message = 'collation mismatch between explicit collations "C" and "POSIX"'
    concat = "select 'a' collate \"C\" || 'b' collate \"POSIX\""
    nested = "select ('a' collate \"C\" || 'x') < ('b' collate \"POSIX\")"
    assert _run(dsn, [concat, nested]) == [
        ("42P21", message, None, str(_at(concat, "collate", 2))),
        ("42P21", message, None, str(_at(nested, "collate", 2))),
    ]


@pytest.mark.backlog_fixed("RP-1755")
def test_a_stored_expressions_explicit_collations_conflict(dsn: str) -> None:
    """A column DEFAULT, a generated column and an index expression are
    refused at the conflicting clause, and a partition key with no
    position; each was created."""
    message = 'collation mismatch between explicit collations "C" and "POSIX"'
    default = "create table p1435 (a text default ('a' collate \"C\" || 'b' collate \"POSIX\"))"
    stored = (
        "create table p1435 (a text, b text generated always as"
        ' (a collate "C" || a collate "POSIX") stored)'
    )
    index = 'create index on x1435 ((a collate "C" || a collate "POSIX"))'
    key = 'create table p1435 (a text) partition by range ((a collate "C" || a collate "POSIX"))'
    assert _run(dsn, [default, stored, "create table x1435 (a text)", index, key]) == [
        ("42P21", message, None, str(_at(default, "collate", 2))),
        ("42P21", message, None, str(_at(stored, "collate", 2))),
        "CREATE TABLE",
        ("42P21", message, None, str(_at(index, "collate", 2))),
        ("42P21", message, None, None),
    ]


@pytest.mark.backlog_fixed("RP-1755")
def test_a_conflict_cooked_with_no_query_text_has_no_position(dsn: str) -> None:
    """A domain's CHECK and what ALTER TABLE adds are cooked with no query
    text, so their 42P21 has no position; a table CHECK's has one."""
    message = 'collation mismatch between explicit collations "C" and "POSIX"'
    conflicting = "('a' collate \"C\" || 'b' collate \"POSIX\")"
    check = 'create table q1435 (a text, check ((a collate "C" || \'x\') < (a collate "POSIX")))'
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("drop domain if exists d1435")
    assert _run(
        dsn,
        [
            "create domain d1435 as text"
            ' check ((value collate "C" || \'x\') < (value collate "POSIX"))',
            "create table p1435 (a text)",
            f"alter table p1435 add column b text default {conflicting}",
            f"alter table p1435 alter column a set default {conflicting}",
            check,
        ],
    ) == [
        ("42P21", message, None, None),
        "CREATE TABLE",
        ("42P21", message, None, None),
        ("42P21", message, None, None),
        ("42P21", message, None, str(_at(check, "collate", 2))),
    ]
