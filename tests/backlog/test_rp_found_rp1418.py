"""RP-1418 (when a transaction takes its xid) statement by statement, and
what was found while working it.

Each expected answer was measured on a private, freshly initdb'd PostgreSQL
15.20 cluster, where every test here passes. Each test makes its own
objects and drops them first.
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.conftest import borrowed_socket

ASSIGNED = "select txid_current_if_assigned() is not null"
XID_LOCKS = (
    "select count(*)::int from pg_locks where pid = pg_backend_pid()"
    " and locktype = 'transactionid' and granted"
)


def _one(conn: Any, sql: str) -> Any:
    return conn.execute(sql).fetchone()[0]


def _after(conn: Any, *statements: str) -> tuple[bool, int]:
    """Whether the transaction has an xid after `statements`, and how many
    of its levels have one; or the error that stopped them."""
    conn.execute("begin")
    try:
        for sql in statements:
            conn.execute(sql)
        return _one(conn, ASSIGNED), _one(conn, XID_LOCKS)
    finally:
        conn.execute("rollback")


def _failed(conn: Any, sql: str) -> bool:
    """Whether the transaction has an xid after `sql` failed in a
    savepoint."""
    conn.execute("begin")
    try:
        conn.execute("savepoint s")
        with pytest.raises(psycopg.Error):
            conn.execute(sql)
        conn.execute("rollback to s")
        return _one(conn, ASSIGNED)
    finally:
        conn.execute("rollback")


@pytest.mark.backlog_fixed("RP-1418")
def test_any_catalog_row_gives_an_xid(rust_pg: Any) -> None:
    """DDL of every kind takes an xid, and one that changes nothing takes
    none. Only a few kinds of object's did."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists c1418 cascade")
        c.execute("drop type if exists ce1418")
        c.execute("drop domain if exists cd1418")
        c.execute("drop role if exists cr1418")
        c.execute("create table c1418 (a int primary key, b text)")
        c.execute("create index c1418_b on c1418 (b)")
        c.execute("create type ce1418 as enum ('x')")
        c.execute("create domain cd1418 as int")
        c.execute("create role cr1418")
        c.execute("create schema if not exists cs1418")
        takes = (
            "create temp table x1418 (a int)",
            "create index x1418 on c1418 (b)",
            "alter index c1418_b rename to x1418",
            "alter index c1418_b set (fillfactor = 50)",
            "drop index c1418_b",
            "reindex table c1418",
            "create sequence x1418",
            "alter type ce1418 add value 'y'",
            "create domain x1418 as int",
            "alter domain cd1418 set not null",
            "create schema x1418",
            "create role x1418",
            "alter role cr1418 createdb",
            "comment on role cr1418 is 'x'",
            "grant select on c1418 to cr1418",
            "comment on table c1418 is 'x'",
            "comment on column c1418.b is 'x'",
            "alter table c1418 add column if not exists a int",
            "select lo_create(0)",
        )
        nothing = (
            "create index if not exists c1418_b on c1418 (b)",
            "alter type ce1418 add value if not exists 'x'",
            "alter domain cd1418 drop not null",
            "create schema if not exists cs1418",
            "comment on table c1418 is null",
            "comment on column c1418.b is null",
            "comment on role cr1418 is null",
            "drop sequence if exists nosuch1418",
        )
        got = {sql: _after(c, sql) for sql in (*takes, *nothing)}
        c.execute("drop role cr1418")
    assert got == {**dict.fromkeys(takes, (True, 1)), **dict.fromkeys(nothing, (False, 0))}


@pytest.mark.backlog_fixed("RP-1418")
def test_analyze_takes_an_xid_for_its_statistics_rows(rust_pg: Any) -> None:
    """ANALYZE writes `pg_statistic` rows for a table with rows; `pg_class`
    it updates in place, which takes no xid."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists a1418, ae1418")
        c.execute("create table a1418 (a int)")
        c.execute("create table ae1418 (a int)")
        c.execute("insert into a1418 values (1)")
        got = [_after(c, "analyze a1418"), _after(c, "analyze ae1418")]
    assert got == [(True, 1), (False, 0)]


@pytest.mark.backlog_fixed("RP-1418")
def test_each_level_takes_its_xid_at_its_own_change(rust_pg: Any) -> None:
    """A change in a subtransaction gives every level an xid, but a
    sequence's only the top one (`GetTopTransactionId`). A lock the
    transaction holds already, as strongly, takes none."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists l1418 cascade")
        c.execute("drop sequence if exists ls1418")
        c.execute("create table l1418 (a int primary key)")
        c.execute("insert into l1418 values (1), (2)")
        c.execute("create sequence ls1418")
        two = ("savepoint a", "savepoint b")
        lock = "select * from l1418 for update"
        share = "select * from l1418 for share"
        table = "lock table l1418"
        got = {
            "comment": _after(c, *two, "comment on table l1418 is 'x'"),
            "setval": _after(c, *two, "select setval('ls1418', 4)"),
            "row lock": _after(c, *two, lock),
            "no row": _after(c, *two, "select * from l1418 where a = 9 for update"),
            "table lock": _after(c, *two, table),
            "weaker lock": _after(c, *two, "lock table l1418 in exclusive mode"),
            "truncate": _after(c, "savepoint a", "truncate l1418"),
            "row lock again": _after(c, lock, "savepoint a", share, lock),
            "stronger row lock": _after(c, share, "savepoint a", lock),
            "row lock rolled back": _after(
                c, "savepoint a", lock, "rollback to a", "release a", "savepoint b", lock
            ),
            "table lock again": _after(c, table, "savepoint a", table),
        }
    assert got == {
        "comment": (True, 3),
        "setval": (True, 1),
        "row lock": (True, 3),
        "no row": (False, 0),
        "table lock": (True, 3),
        "weaker lock": (False, 0),
        "truncate": (True, 2),
        "row lock again": (True, 1),
        "stronger row lock": (True, 2),
        "row lock rolled back": (True, 2),
        "table lock again": (True, 1),
    }


@pytest.mark.backlog_fixed("RP-1418")
def test_a_failed_write_keeps_an_xid_only_if_it_wrote(rust_pg: Any) -> None:
    """A row that fails before it is written (a NOT NULL, a CHECK, an
    expression) takes no xid; a unique or foreign key is checked after it.
    Any write took one as it started."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists fk1418, f1418")
        c.execute("create table f1418 (a int primary key, b int check (b > 0))")
        c.execute("create table fk1418 (a int references f1418)")
        c.execute("insert into f1418 values (1, 1), (2, 2)")
        c.execute("insert into fk1418 values (1)")
        got = {
            sql: _failed(c, sql)
            for sql in (
                "insert into f1418 values (null)",
                "insert into f1418 values (3, 0)",
                "insert into f1418 select 1/0",
                "update f1418 set b = 1/(b - 1)",
                "insert into nosuch1418 values (1)",
                "insert into f1418 values (1)",
                "update f1418 set a = 1 where a = 2",
                "insert into fk1418 values (9)",
                "delete from f1418 where a = 1",
            )
        }
    assert list(got.values()) == [False] * 5 + [True] * 4, got


@pytest.mark.backlog_fixed("RP-1418")
def test_an_autocommit_statement_takes_one_xid_and_ends_it(rust_pg: Any) -> None:
    """A statement outside a block takes one xid or none, and it is
    complete once the statement is."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists u1418, v1418")
        c.execute("create table u1418 (a int)")
        c.execute("insert into u1418 values (1)")
        got = {}
        for sql in (
            "create table v1418 (a int primary key, b text)",
            "comment on table v1418 is 'x'",
            "analyze u1418",
            "select * from u1418 for update",
            "update u1418 set a = 2 where false",
            "drop table v1418",
        ):
            before = _one(c, "select txid_current()")
            c.execute(sql)
            pid = c.info.backend_pid
            held = _one(
                c,
                "select count(*)::int from pg_locks where locktype = 'transactionid'"
                f" and pid = {pid}",
            )
            got[sql] = (_one(c, "select txid_current()") - before - 1, held)
    assert list(got.values()) == [(1, 0), (1, 0), (1, 0), (1, 0), (0, 0), (1, 0)], got


@pytest.mark.backlog_fixed("RP-1418")
def test_nextval_takes_an_xid_when_it_logs(rust_pg: Any) -> None:
    """`nextval` takes an xid when it logs: at its first call, after the 32
    values that logs, after `setval` and what changes its allocation, and
    after a checkpoint."""
    with rust_pg.connect() as c:
        c.execute("drop sequence if exists n1418")
        c.execute("create sequence n1418")
        draw = "select nextval('n1418')"

        def drew() -> bool:
            c.execute("begin")
            c.execute(draw)
            took = _one(c, ASSIGNED)
            c.execute("commit")
            return took

        assert [i for i in range(1, 36) if drew()] == [1, 34]
        got = {}
        for sql in (
            "select setval('n1418', 100)",
            "alter sequence n1418 increment 2",
            "alter sequence n1418 owned by none",
            "checkpoint",
        ):
            drew()
            c.execute(sql)
            got[sql] = (drew(), drew())
    assert list(got.values()) == [
        (True, False),
        (True, False),
        (False, False),
        (True, False),
    ], got


@pytest.mark.backlog_fixed("RP-1726")
def test_a_sequence_shows_its_log_cnt(rust_pg: Any) -> None:
    """`log_cnt` counts down the values already logged, fewer near a bound.
    It was always 0."""

    def rows(c: Any, options: str, n: int) -> list[tuple[int, int, bool]]:
        c.execute("drop sequence if exists g1418")
        c.execute(f"create sequence g1418 {options}")
        out = []
        for _ in range(n):
            c.execute("select nextval('g1418')")
            out.append(c.execute("select * from g1418").fetchone())
        return out

    with rust_pg.connect() as c:
        got = [
            rows(c, "", 2),
            rows(c, "maxvalue 3", 3),
            rows(c, "cycle maxvalue 2", 3),
        ]
        c.execute("select setval('g1418', 2)")
        got.append(c.execute("select * from g1418").fetchall())
    assert got == [
        [(1, 32, True), (2, 31, True)],
        [(1, 2, True), (2, 1, True), (3, 0, True)],
        [(1, 1, True), (2, 0, True), (1, 1, True)],
        [(2, 0, True)],
    ]


@pytest.mark.backlog_fixed("RP-1727")
def test_a_released_savepoints_xid_is_unlocked(rust_pg: Any) -> None:
    """RELEASE lets go of the lock on the subtransaction's xid
    (`CommitSubTransaction`). `pg_locks` kept showing it."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists r1418")
        c.execute("create table r1418 (a int)")
        insert = ("savepoint a", "insert into r1418 values (1)")
        got = [_after(c, *insert), _after(c, *insert, "release a")]
    assert got == [(True, 2), (True, 1)]


@pytest.mark.backlog_fixed("RP-1728")
def test_a_session_knows_itself_on_every_thread(rust_pg: Any) -> None:
    """In an expression `pg_backend_pid()` and `inet_client_port()` are the
    session's own. They were installed on the thread its connection started
    on alone, so on another they were 0 or another session's."""
    conns = [rust_pg.connect() for _ in range(12)]
    try:
        want = []
        for c in conns:
            with borrowed_socket(c) as s:
                want.append((c.info.backend_pid, s.getsockname()[1]))
        for _ in range(10):
            got = []
            for c in conns:
                # Each of these can move the connection to another thread.
                c.execute("drop table if exists nosuch1418")
                c.execute("begin")
                got.append(
                    c.execute(
                        "select pid, inet_client_port() from pg_stat_activity"
                        " where pid = pg_backend_pid()"
                    ).fetchone()
                )
                c.execute("rollback")
            assert got == want
    finally:
        for c in conns:
            c.close()


@pytest.mark.backlog_fixed("RP-1725")
def test_pg_stat_activity_shows_the_client(rust_pg: Any) -> None:
    """`client_addr` and `client_port` are the connection's own. They were
    NULL."""
    with rust_pg.connect() as c:
        got = _one(
            c,
            "select (client_addr = inet_client_addr() and client_port = inet_client_port())"
            " from pg_stat_activity where pid = pg_backend_pid()",
        )
    assert got is True


@pytest.mark.backlog_fixed("RP-1724")
def test_the_public_schema_exists_to_create_schema(rust_pg: Any) -> None:
    """CREATE SCHEMA public is 42P06, and with IF NOT EXISTS it makes
    nothing but a notice. Both made a row for it."""
    with rust_pg.connect() as c:
        notices: list[str] = []
        c.add_notice_handler(lambda d: notices.append(d.message_primary))
        got: list[object] = [_after(c, "create schema if not exists public")]
        assert notices == ['schema "public" already exists, skipping']
        c.execute("begin")
        try:
            c.execute("create schema public")
            got.append("created")
        except psycopg.Error as e:
            got.append(e.sqlstate)
        c.execute("rollback")
    assert got == [(False, 0), "42P06"]


@pytest.mark.backlog_fixed("RP-1715")
def test_a_sequence_keeps_its_persistence(rust_pg: Any) -> None:
    """A temporary sequence is `t` and an unlogged one `u`, and neither's
    `nextval` takes an xid. Both were stored as permanent."""
    with rust_pg.connect() as c:
        c.execute("drop sequence if exists pu1418")
        c.execute("create unlogged sequence pu1418")
        c.execute("create temp sequence pt1418")
        got = [
            c.execute(
                "select relname, relpersistence::text from pg_class"
                " where relname in ('pu1418', 'pt1418') order by 1"
            ).fetchall(),
            _after(c, "select nextval('pu1418')"),
            _after(c, "select nextval('pt1418')"),
        ]
        c.execute("drop sequence pu1418, pt1418")
    assert got == [[("pt1418", "t"), ("pu1418", "u")], (False, 0), (False, 0)]


@pytest.mark.backlog_fixed("RP-1716")
def test_a_sequence_hands_out_its_cache(rust_pg: Any) -> None:
    """With CACHE 5 each session takes five values at a time. Each call
    took one, whatever the cache."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        a.execute("drop sequence if exists k1418")
        a.execute("create sequence k1418 cache 5")
        draw = "select nextval('k1418')"
        got = [_one(c, draw) for c in (a, b, a, b)]
    assert got == [1, 6, 2, 7]


@pytest.mark.backlog_fixed("RP-1716")
def test_a_sequence_cache_is_dropped_as_postgresql_drops_it(rust_pg: Any) -> None:
    """What throws a session's cached values away, PostgreSQL 15.20
    (2026-12-21): its own setval, its own ALTER SEQUENCE of any kind,
    anyone's rewriting ALTER SEQUENCE (a new relfilenode), DISCARD
    SEQUENCES, and TRUNCATE ... RESTART IDENTITY. Another session's setval
    leaves it."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        a.autocommit = b.autocommit = True
        a.execute("drop table if exists kt1716")
        a.execute("drop sequence if exists kc1716")
        a.execute("create sequence kc1716 cache 3")
        draw = "select nextval('kc1716')"
        got = [[_one(c, draw) for c in (a, b, a)]]
        b.execute("select setval('kc1716', 100)")
        got.append([_one(c, draw) for c in (a, b)])
        a.execute("alter sequence kc1716 owned by none")
        got.append([_one(c, draw) for c in (a, b)])
        b.execute("alter sequence kc1716 increment 1")
        got.append([_one(c, draw) for c in (a, b)])
        a.execute("discard sequences")
        got.append([_one(c, draw) for c in (a, b)])
        row = a.execute("select last_value, log_cnt, is_called from kc1716").fetchone()
        a.execute("create table kt1716 (k int generated by default as identity (cache 4))")
        a.execute("insert into kt1716 default values")
        b.execute("insert into kt1716 default values")
        b.execute("truncate kt1716 restart identity")
        a.execute("insert into kt1716 default values")
        b.execute("insert into kt1716 default values")
        keys = [r[0] for r in a.execute("select k from kt1716 order by k")]
        current = a.execute("select currval('kc1716'), lastval()").fetchone()
    assert got == [[1, 4, 2], [3, 101], [104, 102], [107, 110], [113, 111]]
    assert row == (115, 26, True)
    assert keys == [1, 5]
    assert current == (113, 1)


@pytest.mark.backlog_fixed("RP-1717")
def test_alter_sequence_no_maxvalue_removes_the_bound(rust_pg: Any) -> None:
    """NO MAXVALUE put the type's bound back. It used to change nothing."""
    with rust_pg.connect() as c:
        c.execute("drop sequence if exists m1418")
        c.execute("create sequence m1418 maxvalue 5")
        c.execute("alter sequence m1418 no maxvalue")
        got = _one(c, "select seqmax from pg_sequence where seqrelid = 'm1418'::regclass")
    assert got == 9223372036854775807


@pytest.mark.backlog_fixed("RP-1718")
def test_on_conflict_checks_its_arbiter_before_it_writes(rust_pg: Any) -> None:
    """A row DO NOTHING skips is never written, so it takes no xid. It was
    stamped and inserted first, and taken back."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists o1418")
        c.execute("create table o1418 (a int primary key)")
        c.execute("insert into o1418 values (1)")
        got = _after(c, "insert into o1418 values (1) on conflict do nothing")
    assert got == (False, 0)


@pytest.mark.backlog_fixed("RP-1719")
def test_alter_table_takes_the_lock_its_actions_need(rust_pg: Any) -> None:
    """`AlterTableGetLockLevel`: some actions need less than ACCESS
    EXCLUSIVE, and so no xid when they change nothing. Every ALTER TABLE
    took ACCESS EXCLUSIVE, and rewrote its catalog row when it changed
    nothing."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists t1418")
        c.execute("create table t1418 (a int constraint tc1418 check (a > 0))")
        got = {}
        for action in ("validate constraint tc1418", "set without cluster", "enable trigger user"):
            c.execute("begin")
            c.execute(f"alter table t1418 {action}")
            modes = c.execute(
                "select mode from pg_locks where relation = 't1418'::regclass"
                " and pid = pg_backend_pid() order by 1"
            ).fetchall()
            got[action] = ([m for (m,) in modes], _one(c, ASSIGNED))
            c.execute("rollback")
    assert got == {
        "validate constraint tc1418": (["ShareUpdateExclusiveLock"], False),
        "set without cluster": (["ShareUpdateExclusiveLock"], False),
        "enable trigger user": (["ShareRowExclusiveLock"], False),
    }


@pytest.mark.backlog_fixed("RP-1720")
def test_a_grant_on_a_type_a_language_or_a_database_is_recorded(rust_pg: Any) -> None:
    """Each is in its catalog's ACL. The GRANT succeeded and recorded
    nothing."""
    with rust_pg.connect() as c:
        c.execute("drop type if exists gt1418")
        c.execute("drop role if exists gr1418")
        c.execute("create role gr1418")
        c.execute("create type gt1418 as enum ('x')")
        c.execute("begin")
        c.execute("grant usage on type gt1418 to gr1418")
        c.execute("grant usage on language plpgsql to gr1418")
        c.execute("grant create on database postgres to gr1418")
        got = [
            _one(c, sql)
            for sql in (
                "select typacl::text like '%gr1418=U/%' from pg_type where typname = 'gt1418'",
                "select lanacl::text like '%gr1418=U/%' from pg_language where lanname = 'plpgsql'",
                "select datacl::text like '%gr1418=C/%' from pg_database"
                " where datname = 'postgres'",
            )
        ]
        c.execute("rollback")
        c.execute("drop type gt1418")
        c.execute("drop role gr1418")
    assert got == [True, True, True]


@pytest.mark.backlog_fixed("RP-1721")
def test_alter_statistics_records_its_target(rust_pg: Any) -> None:
    """`ALTER STATISTICS ... SET STATISTICS` sets `stxstattarget`. Here it
    changed nothing."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists st1418")
        c.execute("create table st1418 (a int, b int)")
        c.execute("create statistics sx1418 on a, b from st1418")
        c.execute("alter statistics sx1418 set statistics 10")
        got = _one(c, "select stxstattarget from pg_statistic_ext where stxname = 'sx1418'")
    assert got == 10


@pytest.mark.backlog_fixed("RP-1721")
def test_alter_statistics_target_bounds(rust_pg: Any) -> None:
    """Above 10000 is lowered with a WARNING, -1 resets, below -1 is 22023
    before the object is looked up (PostgreSQL 15.20)."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists sb1721")
        c.execute("create table sb1721 (a int, b int)")
        c.execute("create statistics sxb1721 on a, b from sb1721")
        seen: list[str] = []
        c.add_notice_handler(lambda d: seen.append(d.message_primary or ""))
        c.execute("alter statistics sxb1721 set statistics 20000")
        q = "select stxstattarget from pg_statistic_ext where stxname = 'sxb1721'"
        assert _one(c, q) == 10000
        assert "lowering statistics target to 10000" in seen
        c.execute("alter statistics sxb1721 set statistics -1")
        assert _one(c, q) == -1
        with pytest.raises(psycopg.Error) as e:
            c.execute("alter statistics if exists nope1721 set statistics -2")
        assert (e.value.sqlstate, str(e.value)) == ("22023", "statistics target -2 is too low")


@pytest.mark.backlog_fixed("RP-1722")
def test_an_insert_select_of_fewer_columns_through_a_rule(rust_pg: Any) -> None:
    """`INSERT INTO t SELECT` may give fewer columns than `t` has, with a
    conditional rule on it too. It was 42601."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists i1418")
        c.execute("create table i1418 (a int, b text)")
        c.execute("create rule ir1418 as on insert to i1418 where new.a = -1 do instead nothing")
        try:
            c.execute("insert into i1418 select 1")
            got: object = c.execute("select * from i1418").fetchall()
        except psycopg.Error as e:
            got = (e.sqlstate, str(e))
    assert got == [(1, None)]


@pytest.mark.backlog_fixed("RP-1723")
def test_a_locking_cursor_locks_a_row_as_it_is_fetched(rust_pg: Any) -> None:
    """DECLARE locks no row, and FETCH the ones it returns: only they take
    an xid. The cursor's rows were locked before the first FETCH."""
    with rust_pg.connect() as c:
        c.execute("drop table if exists w1418")
        c.execute("create table w1418 (a int primary key)")
        c.execute("insert into w1418 values (1), (2), (3)")
        declare = "declare w cursor for select * from w1418 for update"
        got = [_after(c, declare), _after(c, declare, "fetch w")]
    assert got == [(False, 0), (True, 1)]


@pytest.mark.backlog_fixed("RP-1723")
def test_a_locking_cursor_leaves_unfetched_rows_unlocked(rust_pg: Any) -> None:
    """After FETCH 1 another session can lock the row not fetched yet, but
    not the fetched one (55P03 under NOWAIT), as on PostgreSQL 15.20."""
    with rust_pg.connect() as c, rust_pg.connect() as other:
        c.execute("drop table if exists v1723")
        c.execute("create table v1723 (a int primary key)")
        c.execute("insert into v1723 values (1), (2), (3)")
        c.execute("begin")
        try:
            c.execute("declare v cursor for select * from v1723 order by a for update")
            assert c.execute("fetch 1 from v").fetchall() == [(1,)]
            got = []
            for a in (1, 2):
                other.execute("begin")
                try:
                    other.execute(f"select * from v1723 where a = {a} for update nowait")
                    got.append(None)
                except psycopg.Error as e:
                    got.append(e.sqlstate)
                finally:
                    other.execute("rollback")
            assert got == ["55P03", None]
            assert c.execute("fetch all from v").fetchall() == [(2,), (3,)]
        finally:
            c.execute("rollback")
