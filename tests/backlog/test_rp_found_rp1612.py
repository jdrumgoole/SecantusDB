"""Regression and gap tests of RP-1612 (a row whose composite key's first
column is named `"$x"` could not be looked up by its stored id) and of what
was found while working it.

The expected answers were measured on a fresh private PostgreSQL 15.20
cluster (2026-12-01), on the same statements. The UPDATE the item was filed
from is in `tests/test_rust_pg_dollar_names.py`.
"""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

KEYS = ['"$regex" text, "$options" text', '"$binary" text, "$type" text', '"$date" text, "$x" text']


def _clean(c: psycopg.Connection) -> None:
    c.execute("drop view if exists kv, sv, lv, gv")
    c.execute("drop table if exists k, s, r, u")


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


@pytest.fixture
def conn(dsn: str) -> Iterator[psycopg.Connection]:
    with psycopg.connect(dsn, autocommit=True) as c:
        _clean(c)
        try:
            yield c
        finally:
            c.execute("rollback")
            _clean(c)


def _run(c: psycopg.Connection, *stmts: str) -> list[object]:
    """Each statement's rows or command tag, or its `(SQLSTATE, message)`."""
    out: list[object] = []
    for s in stmts:
        try:
            cur = c.execute(s)
            out.append(cur.fetchall() if cur.description else cur.statusmessage)
        except psycopg.Error as e:
            out.append((e.sqlstate, e.diag.message_primary))
    return out


def _keyed(c: psycopg.Connection, cols: str) -> str:
    """Table `k`, keyed on `cols`, with n = 0, 1, 2; its first key column."""
    first, second = (col.split()[0] for col in cols.split(", "))
    _run(c, f"create table k ({cols}, n int, primary key ({first}, {second}))")
    assert _run(c, "insert into k values ('a', 'i', 0), ('bb', 'i', 1), ('ccc', 'i', 2)") == [
        "INSERT 0 3"
    ]
    return first


@pytest.mark.backlog_fixed("RP-1612")
@pytest.mark.parametrize("cols", KEYS)
def test_a_dollar_named_key_is_found_by_every_write(conn: psycopg.Connection, cols: str) -> None:
    """Each of these looked its rows up with `{_id: {$in: ids}}` and failed
    with XX000 `cannot nest $ under $in`."""
    first = _keyed(conn, cols)
    got = _run(
        conn,
        # An expression index's entries are refreshed.
        "create unique index on k ((n * 2))",
        "update k set n = n + 10",
        "select n from k where n * 2 = 22",
        "insert into k values ('new', 'i', 10)",
        # A WHERE the planner cannot lower, for both writes.
        f"update k set n = n + 100 where length({first}) % 2 = 0",
        f"delete from k where length({first}) % 2 = 0",
        # RETURNING reads the new versions, here of a constrained table.
        "alter table k add check (n < 1000)",
        "update k set n = n + 10 returning n",
        # VACUUM settles the versions left behind.
        "vacuum k",
        "update k set n = n + 1",
        "select n from k order by n",
    )
    assert got[1:3] == ["UPDATE 3", [(11,)]]
    assert isinstance(got[3], tuple) and got[3][0] == "23505"
    assert got[4:] == [
        "UPDATE 1",
        "DELETE 1",
        "ALTER TABLE",
        [(20,), (22,)],
        "VACUUM",
        "UPDATE 2",
        [(21,), (23,)],
    ]


@pytest.mark.backlog_fixed("RP-1612")
@pytest.mark.parametrize("cols", KEYS)
@pytest.mark.parametrize("mode", ["update", "no key update", "share", "key share"])
def test_a_row_lock_finds_a_dollar_named_key(
    conn: psycopg.Connection, dsn: str, mode: str, cols: str
) -> None:
    """FOR UPDATE and FOR NO KEY UPDATE failed the same way. The shared modes
    look each row up one at a time and did not; under them it was the other
    session's FOR UPDATE SKIP LOCKED that failed."""
    _keyed(conn, cols)
    assert _run(conn, "begin", f"select n from k where n = 0 for {mode}")[1] == [(0,)]
    with psycopg.connect(dsn, autocommit=True) as other:
        got = _run(
            other,
            "select n from k where n = 0 for update nowait",
            "select n from k order by n for update skip locked",
        )
    assert got == [
        ("55P03", 'could not obtain lock on row in relation "k"'),
        [(1,), (2,)],
    ]


@pytest.mark.backlog_fixed("RP-1612")
@pytest.mark.parametrize("cols", KEYS)
@pytest.mark.parametrize("lock", ["", " for update"])
def test_where_current_of_finds_a_dollar_named_key(
    conn: psycopg.Connection, lock: str, cols: str
) -> None:
    """WHERE CURRENT OF filtered on `{_id: <key>}`, where a key document
    with `$` names is read as operators."""
    _keyed(conn, cols)
    got = _run(
        conn,
        "begin",
        f"declare cu cursor for select * from k{lock}",
        "move 2 from cu",
        "update k set n = 77 where current of cu",
        "move 1 from cu",
        "delete from k where current of cu",
        "select n from k order by n",
        "commit",
    )
    assert got[3:] == ["UPDATE 1", "MOVE 1", "DELETE 1", [(0,), (77,)], "COMMIT"]


@pytest.mark.backlog_fixed("RP-1618")
@pytest.mark.parametrize(
    "query",
    [
        "select * from kv where n = 0 for update",
        "select * from (select n from k) q where n = 0 for update",
        "select x.n from k x join (values (0)) v(m) on x.n = v.m for update of x",
        "select * from kv where n = 0 for share",
    ],
)
@pytest.mark.parametrize("cols", ["a int, b int", 'a int, "$x" int', 'a int, "p.q" int'])
def test_a_lock_through_a_view_or_join_holds_on_a_composite_key(
    conn: psycopg.Connection, dsn: str, cols: str, query: str
) -> None:
    """A row lock through a view, a FROM-subquery or a join looked for its
    base rows by the key columns, which a composite key's rows were not
    found by: the rows came back and none was locked."""
    names = ", ".join(col.split()[0] for col in cols.split(", "))
    got = _run(
        conn,
        f"create table k ({cols}, n int, primary key ({names}))",
        # Two rows alike in every column the view shows but one.
        "insert into k values (1, 1, 0), (1, 2, 1), (2, 1, 1)",
        "create view kv as select n from k",
        "begin",
        query,
    )
    assert got[4] == [(0,)]
    with psycopg.connect(dsn, autocommit=True) as other:
        seen = _run(other, "select * from k order by 1, 2 for update skip locked")
    assert seen == [[(1, 2, 1), (2, 1, 1)]]


@pytest.mark.backlog_fixed("RP-1618")
def test_a_lock_through_a_view_takes_only_the_row_returned(
    conn: psycopg.Connection, dsn: str
) -> None:
    """Rows equal in every column the view shows are told apart by their
    stored ids, so only the one returned is locked."""
    got = _run(
        conn,
        "create table k (a int, b int, n int, primary key (a, b))",
        "insert into k values (1, 1, 0), (1, 2, 0)",
        "create view kv as select n from k",
        "begin",
        "select * from kv where n = 0 limit 1 for update",
    )
    assert got[4] == [(0,)]
    with psycopg.connect(dsn, autocommit=True) as other:
        seen = _run(other, "select * from k for update skip locked")
    assert seen == [[(1, 2, 0)]]


def _join_tables(c: psycopg.Connection) -> None:
    _run(
        c,
        "create table s (a int primary key, n int)",
        "insert into s values (1, 0), (2, 1)",
        "create table r (x int primary key, m int)",
        "insert into r values (1, 0)",
    )


JOIN_BODIES = ["sv", "(select s.n, r.m from s {kind} r on s.a = r.x) q"]


@pytest.mark.backlog_fixed("RP-1619")
@pytest.mark.parametrize("source", JOIN_BODIES)
def test_for_update_over_a_join_body_locks_its_rows(
    conn: psycopg.Connection, dsn: str, source: str
) -> None:
    """A view or FROM-subquery whose body is a join locked no row: the
    body's join took the narrow path, whose rows carry no base row ids."""
    _join_tables(conn)
    got = _run(
        conn,
        "create view sv as select s.n, r.m from s join r on s.a = r.x",
        "begin",
        f"select * from {source.format(kind='join')} where n = 0 for update",
    )
    assert got[2] == [(0, 0)]
    with psycopg.connect(dsn, autocommit=True) as other:
        seen = _run(
            other,
            "select a from s for update skip locked",
            "select x from r for update skip locked",
        )
    assert seen == [[(2,)], []]


@pytest.mark.backlog_fixed("RP-1619")
@pytest.mark.parametrize("source", JOIN_BODIES)
def test_for_update_over_an_outer_join_body_is_refused(
    conn: psycopg.Connection, source: str
) -> None:
    """An outer join inside the body was not refused, as a direct one is."""
    _join_tables(conn)
    got = _run(
        conn,
        "create view sv as select s.n, r.m from s left join r on s.a = r.x",
        f"select * from {source.format(kind='left join')} where n = 0 for update",
    )
    assert got[1] == (
        "0A000",
        "FOR UPDATE cannot be applied to the nullable side of an outer join",
    )


def _lock_tables(c: psycopg.Connection) -> None:
    _join_tables(c)
    _run(
        c,
        "insert into r values (2, 5)",
        "create table u (p int, q int)",
        "insert into u values (1, 0), (1, 0), (2, 1)",
        "create view sv as select s.n, r.m from s join r on s.a = r.x",
        "create view lv as select s.n, r.m from s left join r on s.a = r.x",
        "create view gv as select n from s group by n",
    )


@pytest.mark.backlog_fixed("RP-1619")
@pytest.mark.parametrize(
    ("query", "free"),
    [
        # Through a view inside a FROM-subquery.
        ("select * from (select * from sv) z where n = 0 for update", [[(2,)], [(2,)]]),
        # A body's table with no primary key: only the joined row's.
        (
            "select * from (select s.n, u.q from s join u on s.a = u.p) q where n = 0 for update",
            [[(2,)], [(1,), (2,)], [(2,)]],
        ),
        # The comma form of the join.
        (
            "select * from (select s.n, r.m from s, r where s.a = r.x) q where n = 0 for share",
            [[(2,)], [(2,)]],
        ),
        # SKIP LOCKED over a join body, under a LIMIT.
        (
            "select * from (select s.n, r.m from s join r on s.a = r.x) q"
            " where n = 0 limit 1 for update skip locked",
            [[(2,)], [(2,)]],
        ),
        # OF names another relation: the body is not locked.
        (
            "select q.n, u.p from (select s.n, r.m from s join r on s.a = r.x) q, u"
            " where q.n = u.q and u.p = 2 for update of u",
            [[(1,), (2,)], [(1,), (2,)], [(1,), (1,)]],
        ),
    ],
)
def test_a_lock_through_a_join_body_takes_its_rows(
    conn: psycopg.Connection, dsn: str, query: str, free: list[object]
) -> None:
    """Measured on PostgreSQL 15.20: which rows of each base table another
    session can still lock (s, r, then u when the query reads it)."""
    _lock_tables(conn)
    assert _run(conn, "begin")[0] == "BEGIN"
    assert isinstance(_run(conn, query)[0], list)
    with psycopg.connect(dsn, autocommit=True) as other:
        seen = _run(
            other,
            *(
                f"select {c} from {t} order by 1 for update skip locked"
                for t, c in [("s", "a"), ("r", "x"), ("u", "p")][: len(free)]
            ),
        )
    assert seen == free


@pytest.mark.backlog_fixed("RP-2003")
@pytest.mark.parametrize(
    ("query", "error"),
    [
        (
            "select * from (select * from (select n from s group by n) a) z for update",
            "FOR UPDATE is not allowed with GROUP BY clause",
        ),
        (
            "select * from (select * from gv) z for update",
            "FOR UPDATE is not allowed with GROUP BY clause",
        ),
        (
            "select * from (select * from (select distinct n from s) a) z for share",
            "FOR SHARE is not allowed with DISTINCT clause",
        ),
        (
            "select * from (select * from (select s.n from s left join r on s.a = r.x) a) z"
            " for update",
            "FOR UPDATE cannot be applied to the nullable side of an outer join",
        ),
        (
            "select * from (select * from lv) z for update",
            "FOR UPDATE cannot be applied to the nullable side of an outer join",
        ),
    ],
)
def test_locking_checks_reach_every_level(conn: psycopg.Connection, query: str, error: str) -> None:
    """A locking clause's checks stopped one FROM-subquery down, and missed
    a view read inside one; PostgreSQL pushes the clause through every
    level and checks each."""
    _lock_tables(conn)
    assert _run(conn, query) == [("0A000", error)]
    # Not when the clause names another relation.
    assert _run(
        conn,
        "select z.n from (select * from (select n from s group by n) a) z, r"
        " where z.n = r.m for update of r",
    ) == [[(0,)]]
