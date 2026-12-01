"""RP-1230 (the DEBUG5 transaction trace) beyond a lone `select 1`, and
what was found while working it.

`client_min_messages = debug5` sends `ShowTransactionState`'s lines as
xact.c's state moves. Each test's expected answer was measured on a
private PostgreSQL 15.19 cluster with the tables it makes. Xids are given
relative to the first one the connection's trace shows (`X+0`), since a
cluster's counter is its own.
"""

from __future__ import annotations

import re
from collections.abc import Iterator

import psycopg
import pytest
from psycopg import pq

from tests.backlog.test_rp_batch26 import _dsn


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    dsn = _dsn(rust_pg) + " dbname=postgres"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("create table t1230 (a int)")
    yield dsn


class Wire:
    """A connection that records each command's messages: the trace, with
    a line as `Function(level) name block state xid/subid/cid children`,
    and its errors as `(SQLSTATE, message)`."""

    def __init__(self, conn: psycopg.Connection) -> None:
        self.pg = conn.pgconn
        self.base: int | None = None
        self.seen: list[object] = []
        self.pg.notice_handler = lambda res: self.seen.append(self.notice(res))

    def xid(self, text: str) -> str:
        if text == "0":
            return "0"
        if self.base is None:
            self.base = int(text)
        return f"X+{int(text) - self.base}"

    def notice(self, res: pq.abc.PGresult) -> object:
        field = pq.DiagnosticField
        text = (res.error_field(field.MESSAGE_PRIMARY) or b"").decode()
        m = re.fullmatch(
            r"(\w+\(\d+\)) name: (\w+); blockState: (\w+); state: (\w+), "
            r"xid/subid/cid: (\d+)/(\d+)/(\d+(?: \(used\))?)(?:, children: ([\d ]+))?",
            text,
        )
        if m is None:
            severity = (res.error_field(field.SEVERITY) or b"").decode()
            return (severity, text)
        func, name, block, state, xid, subid, cid, children = m.groups()
        line = f"{func} {name} {block} {state} {self.xid(xid)}/{subid}/{cid}"
        if children:
            line += " children " + " ".join(self.xid(c) for c in children.split())
        return line

    def run(self, *commands: str, extended: bool = False) -> list[object]:
        """What the commands sent, their errors included, in order."""
        self.seen = []
        for sql in commands:
            if extended:
                res = self.pg.exec_params(sql.encode(), None)
            else:
                res = self.pg.exec_(sql.encode())
            if res.status == pq.ExecStatus.FATAL_ERROR:
                field = pq.DiagnosticField
                self.seen.append(
                    (
                        (res.error_field(field.SQLSTATE) or b"").decode(),
                        (res.error_field(field.MESSAGE_PRIMARY) or b"").decode(),
                    )
                )
        return self.seen

    def value(self, sql: str) -> str | None:
        res = self.pg.exec_(sql.encode())
        if res.status != pq.ExecStatus.TUPLES_OK:
            return res.error_message.decode()
        got = res.get_value(0, 0)
        return None if got is None else got.decode()


@pytest.fixture
def wire(dsn: str) -> Iterator[Wire]:
    with psycopg.connect(dsn, autocommit=True) as c:
        yield Wire(c)


@pytest.fixture
def traced(wire: Wire) -> Wire:
    wire.run("set client_min_messages = debug5")
    return wire


START = "StartTransaction(1) unnamed DEFAULT INPROGRESS 0/1/0"
COMMIT = "CommitTransaction(1) unnamed STARTED INPROGRESS 0/1/0"


@pytest.mark.backlog_fixed("RP-1230")
def test_savepoints_trace_each_level(traced: Wire) -> None:
    """Each level's line, the outermost first, with its own xid: a
    subtransaction gets one at its first write, and passes it to its parent
    when released."""
    assert traced.run("begin", "savepoint a", "insert into t1230 values (1)") == [
        START,
        "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "StartSubTransaction(2) a SUBBEGIN INPROGRESS 0/2/0",
    ]
    assert traced.run("savepoint b", "insert into t1230 values (2)", "release b") == [
        "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS X+0/1/1",
        "StartSubTransaction(2) a SUBINPROGRESS INPROGRESS X+1/2/1",
        "StartSubTransaction(3) b SUBBEGIN INPROGRESS 0/3/1",
        "CommitSubTransaction(1) unnamed INPROGRESS INPROGRESS X+0/1/2",
        "CommitSubTransaction(2) a SUBINPROGRESS INPROGRESS X+1/2/2",
        "CommitSubTransaction(3) b SUBRELEASE INPROGRESS X+2/3/2",
    ]
    assert traced.run("rollback to a") == [
        "AbortSubTransaction(1) unnamed INPROGRESS INPROGRESS X+0/1/2",
        "AbortSubTransaction(2) unnamed SUBRESTART INPROGRESS X+1/2/2 children X+2",
        "CleanupSubTransaction(1) unnamed INPROGRESS INPROGRESS X+0/1/2",
        "CleanupSubTransaction(2) unnamed SUBRESTART ABORT X+1/2/2",
        "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS X+0/1/2",
        "StartSubTransaction(2) a SUBBEGIN INPROGRESS 0/4/2",
    ]
    assert traced.run("commit") == [
        "CommitSubTransaction(1) unnamed END INPROGRESS X+0/1/2",
        "CommitSubTransaction(2) a SUBCOMMIT INPROGRESS 0/4/2",
        "CommitTransaction(1) unnamed END INPROGRESS X+0/1/2",
    ]


@pytest.mark.backlog_fixed("RP-1230")
def test_an_error_traces_the_savepoints_abort_before_it(traced: Wire) -> None:
    """An error aborts the innermost level at once, ahead of the error
    itself, in both protocols; the ROLLBACK only cleans it up. A block's
    own abort traces nothing."""
    for extended in (False, True):
        assert traced.run("begin", "savepoint a") == [
            START,
            "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
            "StartSubTransaction(2) a SUBBEGIN INPROGRESS 0/2/0",
        ]
        got = traced.run("select 1/0", extended=extended)
        assert got[2 if extended else 0 :] == [
            "AbortSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
            "AbortSubTransaction(2) a SUBINPROGRESS INPROGRESS 0/2/0",
            ("22012", "division by zero"),
        ]
        assert traced.run("rollback") == [
            "CleanupSubTransaction(1) unnamed ABORT_PENDING INPROGRESS 0/1/0",
            "CleanupSubTransaction(2) a SUBABORT_END ABORT 0/2/0",
        ]
    assert traced.run("begin", "select 1/0", "commit") == [START, ("22012", "division by zero")]


@pytest.mark.backlog_fixed("RP-1230")
def test_the_trace_follows_the_protocol(traced: Wire) -> None:
    """A query string is one transaction, an empty one included; a syntax
    error has begun one; COMMIT AND CHAIN begins the next; COPY's ends at
    its end. A write that ends its transaction leaves its command id used:
    the increment that closes any other command is not made."""
    insert = "insert into t1230 values (1)"
    assert traced.run("select 1; select 2", "", " ;; ") == [START, COMMIT] * 3
    assert traced.run("selec")[:1] == [START]
    assert traced.run(insert) == [
        START,
        "CommitTransaction(1) unnamed STARTED INPROGRESS X+0/1/0 (used)",
    ]
    assert traced.run(f"{insert}; commit; select 2") == [
        START,
        ("WARNING", "there is no transaction in progress"),
        "CommitTransaction(1) unnamed END INPROGRESS X+1/1/1",
        START,
        COMMIT,
    ]
    assert traced.run("begin", "commit and chain", "rollback and chain", "commit") == [
        START,
        "CommitTransaction(1) unnamed END INPROGRESS 0/1/0",
        START,
        START,
        "CommitTransaction(1) unnamed END INPROGRESS 0/1/0",
    ]
    traced.run("copy t1230 from stdin")
    traced.pg.put_copy_data(b"1\n")
    traced.pg.put_copy_end()
    while traced.pg.get_result() is not None:
        pass
    assert len(traced.seen) == 2
    assert str(traced.seen[1]).startswith("CommitTransaction(1) unnamed STARTED INPROGRESS X+2/1/")
    # The level in force as each is raised decides.
    assert traced.run("set client_min_messages = debug4", "select 1") == [START]


@pytest.mark.backlog_fixed("RP-1230")
def test_an_exception_block_traces_as_a_subtransaction(traced: Wire) -> None:
    """PL/pgSQL's EXCEPTION block is an unnamed subtransaction, and its
    COMMIT ends one transaction and starts another."""
    body = (
        "do $$ begin begin insert into t1230 values (1); {} "
        "exception when others then null; end; end $$"
    )
    begun = [
        START,
        "StartSubTransaction(1) unnamed STARTED INPROGRESS 0/1/0",
        "StartSubTransaction(2) unnamed SUBBEGIN INPROGRESS 0/2/0",
    ]
    assert traced.run(body.format("")) == [
        *begun,
        "CommitSubTransaction(1) unnamed STARTED INPROGRESS X+0/1/1",
        "CommitSubTransaction(2) unnamed SUBINPROGRESS INPROGRESS X+1/2/1",
        "CommitTransaction(1) unnamed STARTED INPROGRESS X+0/1/1 children X+1",
    ]
    assert traced.run(body.format("perform 1/0;")) == [
        *begun,
        "AbortSubTransaction(1) unnamed STARTED INPROGRESS X+2/1/1",
        "AbortSubTransaction(2) unnamed SUBINPROGRESS INPROGRESS X+3/2/1",
        "CleanupSubTransaction(1) unnamed STARTED INPROGRESS X+2/1/1",
        "CleanupSubTransaction(2) unnamed SUBINPROGRESS ABORT X+3/2/1",
        "CommitTransaction(1) unnamed STARTED INPROGRESS X+2/1/1",
    ]
    assert traced.run("do $$ begin insert into t1230 values (1); commit; end $$") == [
        START,
        "CommitTransaction(1) unnamed STARTED INPROGRESS X+4/1/1",
        START,
        COMMIT,
    ]


@pytest.mark.backlog_fixed("RP-1422")
def test_debug2_names_each_parse_and_bind(wire: Wire) -> None:
    """At `debug2` the extended protocol's Parse and Bind each send a DEBUG
    message (`exec_parse_message`, `exec_bind_message`), ahead of the
    transaction they start; they used to send none."""
    wire.run("set client_min_messages = debug2")
    assert wire.run("select 1", extended=True) == [
        ("DEBUG", "parse <unnamed>: select 1"),
        ("DEBUG", "bind <unnamed> to <unnamed>"),
    ]
    wire.run("set client_min_messages = debug1")
    assert wire.run("select 1", extended=True) == []
    wire.run("set client_min_messages = debug5")
    assert wire.run("select 1", extended=True) == [
        ("DEBUG", "parse <unnamed>: select 1"),
        START,
        ("DEBUG", "bind <unnamed> to <unnamed>"),
        COMMIT,
    ]


@pytest.mark.backlog_fixed("RP-1423")
def test_a_subtransactions_rows_carry_its_own_xid(wire: Wire) -> None:
    """A row a savepoint writes has the savepoint's xid as `xmin`, taken
    after its parent's, while `txid_current()` stays the top level's. It
    used to have the top level's."""
    offset = "xmin::text::int8 - txid_current() % 4294967296"
    insert = f"insert into t1230 values (1) returning {offset}"
    wire.run("begin")
    got = [wire.value(insert)]
    wire.run("savepoint a")
    got.append(wire.value(insert))
    wire.run("savepoint b")
    got.append(wire.value(insert))
    wire.run("release b")
    got.append(wire.value(insert))
    wire.run("rollback to a")
    got.append(wire.value(insert))
    wire.run("release a")
    got.append(wire.value(insert))
    wire.run("rollback")
    assert got == ["0", "1", "2", "1", "3", "0"]


@pytest.mark.backlog_fixed("RP-1424")
def test_only_a_writing_command_takes_a_command_id(wire: Wire) -> None:
    """A row's `cmin` counts the commands that wrote (or locked rows)
    before it in its transaction: EXPLAIN, VALUES, an aggregate, a cursor's
    statements, PREPARE / EXECUTE and the settings' statements take none.
    Each took one here."""
    wire.run("begin")
    wire.run(
        "explain select 1",
        "values (1)",
        "select count(*) from t1230",
        "declare c1230 cursor for select 1",
        "fetch c1230",
        "close c1230",
        "prepare p1230 as select 1",
        "execute p1230",
        "deallocate p1230",
        "set local search_path = public",
        "reset search_path",
        "set constraints all immediate",
        "listen l1230",
        "lock table t1230",
    )
    assert wire.value("insert into t1230 values (1) returning cmin") == "0"
    wire.run("select * from t1230 for update")
    assert wire.value("insert into t1230 values (1) returning cmin") == "2"
    wire.run("rollback")


@pytest.mark.backlog_fixed("RP-1425")
def test_ending_a_transaction_outside_a_block(wire: Wire) -> None:
    """COMMIT and ROLLBACK with no block are a WARNING, and with AND CHAIN
    an error. The WARNING was not sent, and AND CHAIN opened a block: the
    session's later writes were in it, lost unless it was committed."""
    warned = ("WARNING", "there is no transaction in progress")
    assert wire.run("commit", "rollback") == [warned, warned]
    assert wire.run("commit", extended=True) == [warned]
    for word in ("COMMIT", "ROLLBACK"):
        refused = ("25P01", f"{word} AND CHAIN can only be used in transaction blocks")
        for extended in (False, True):
            assert wire.run(f"{word} and chain", extended=extended) == [refused]
            assert wire.pg.transaction_status == pq.TransactionStatus.IDLE


@pytest.mark.backlog_fixed("RP-1426")
def test_a_constant_that_fails_to_fold_reports_its_own_error_in_a_block(wire: Wire) -> None:
    """An extended-protocol `select 1/0` in a block is 22012. Parse kept
    folding's error to itself but had already aborted the block, so the
    client was told 25P02."""
    for before in (["begin"], ["begin", "savepoint a"]):
        wire.run(*before)
        assert wire.run("select 1/0", extended=True) == [("22012", "division by zero")]
        assert wire.pg.transaction_status == pq.TransactionStatus.INERROR
        wire.run("rollback")


@pytest.mark.backlog_fixed("RP-1418")
def test_ddl_that_writes_a_placed_catalog_row_takes_an_xid(wire: Wire) -> None:
    """PostgreSQL 15.20 (a private cluster, 2026-11-30): a transaction that
    makes or drops a table, a view or a function has an xid from then on,
    and one whose IF NOT EXISTS or IF EXISTS does nothing has none. Only
    CREATE FUNCTION gave one; writing or deleting a catalog row whose place
    is modelled (`catalog_places.rs`) now does."""
    wire.run(
        "drop view if exists v1418",
        "drop table if exists t1418, n1418",
        "drop function if exists f1418()",
    )
    got = {}
    for sql in (
        "create table t1418 (a int primary key, b text)",
        "create view v1418 as select a from t1418",
        "create function f1418() returns int language sql as 'select 1'",
        "create table if not exists t1418 (a int)",
        "drop table if exists n1418",
        "drop view v1418",
        "drop function f1418()",
        "drop table t1418",
    ):
        wire.run("begin", sql)
        got[sql] = wire.value("select txid_current_if_assigned() is not null")
        wire.run("commit")
    assert list(got.values()) == ["t", "t", "t", "f", "f", "t", "t", "t"], got


@pytest.mark.backlog_fixed("RP-1418")
def test_a_transaction_takes_its_xid_at_its_first_change(wire: Wire) -> None:
    """PostgreSQL 15.19 gives a transaction its xid at its first change of
    any kind: DDL, `nextval`, a row lock and an ACCESS EXCLUSIVE lock all
    take one, and a write that touches no row takes none. Only row writes
    did, as the statement started, whether or not they touched a row.
    (Statement by statement: `test_rp_found_rp1418.py`.)"""
    wire.run("drop sequence if exists s1230", "create sequence s1230")
    wire.run("insert into t1230 values (1)")
    got = {}
    for sql in (
        "create table t1230x (a int)",
        "comment on table t1230 is 'x'",
        "select nextval('s1230')",
        "select * from t1230 for update",
        "lock table t1230",
        "update t1230 set a = 2 where false",
        "insert into t1230 select 1 where false",
    ):
        wire.run("begin", sql)
        got[sql] = wire.value("select txid_current_if_assigned() is not null")
        wire.run("rollback")
    assert got == {
        "create table t1230x (a int)": "t",
        "comment on table t1230 is 'x'": "t",
        "select nextval('s1230')": "t",
        "select * from t1230 for update": "t",
        "lock table t1230": "t",
        "update t1230 set a = 2 where false": "f",
        "insert into t1230 select 1 where false": "f",
    }


@pytest.mark.backlog("RP-1419")
def test_ddl_takes_the_command_ids_its_steps_do(wire: Wire) -> None:
    """The `cmin` of a row written after each statement in its block, on
    PostgreSQL 15.19: one for each `CommandCounterIncrement` the statement
    made. Here most DDL counts one, whatever it makes, and a MERGE and
    CREATE TABLE AS count a write of their own twice."""
    merge = (
        "merge into e1230 using (select 1 as x) s on s.x = a "
        "when not matched then insert values (1)"
    )
    expected = {
        "create table d1230 (a int, b text)": "5",
        "create table d1230 (a int unique, b int unique)": "5",
        "create table d1230 (a int check (a > 0))": "2",
        "create table d1230 (a int default 3)": "2",
        "create table d1230 as select 1 as a": "2",
        "create materialized view d1230 as select 1 as a": "4",
        "create sequence d1230": "2",
        "truncate e1230": "1",
        merge: "1",
    }
    wire.run("create table if not exists e1230 (a int)")
    got = {}
    for sql in expected:
        wire.run("begin", sql)
        got[sql] = wire.value("insert into t1230 values (1) returning cmin")
        wire.run("rollback")
    assert got == expected


@pytest.mark.backlog("RP-1420")
def test_the_backends_other_debug_messages(wire: Wire) -> None:
    """PostgreSQL 15.19 sends DROP TABLE's implicit drops at DEBUG2
    (`reportDependentObjects`), and, from an extended-protocol Parse, a
    missing relation at DEBUG1 ahead of its error. Here neither."""
    wire.run("create table g1230 (a int)")
    wire.run("set client_min_messages = debug2")
    dropped = wire.run("drop table g1230")
    wire.run("set client_min_messages = debug1")
    missing = wire.run("select * from nosuch1230", extended=True)
    assert (dropped, missing) == (
        [
            ("DEBUG", "drop auto-cascades to type g1230"),
            ("DEBUG", "drop auto-cascades to type g1230[]"),
        ],
        [
            ("DEBUG", 'relation "nosuch1230" does not exist'),
            ("42P01", 'relation "nosuch1230" does not exist'),
        ],
    )


@pytest.mark.backlog("RP-1421")
def test_a_command_with_transactions_of_its_own_traces_each(traced: Wire) -> None:
    """On PostgreSQL 15.19 VACUUM traces the transaction it was called in,
    one for the table and one more to end in. Here one."""
    traced.run("create table if not exists v1230 (a int)")
    assert traced.run("vacuum v1230") == [
        START,
        COMMIT,
        START,
        COMMIT + " (used)",
        START,
        COMMIT,
    ]


@pytest.mark.backlog("RP-1421")
def test_a_savepoints_settings_go_between_its_abort_and_cleanup(traced: Wire) -> None:
    """On PostgreSQL 15.19 `AbortSubTransaction` puts the settings back, so
    of a ROLLBACK TO that undoes a `SET client_min_messages = notice` the
    abort's lines are withheld and the rest sent. Here all are sent."""
    traced.run("begin", "savepoint a", "set client_min_messages = notice")
    got = traced.run("rollback to a")
    traced.run("rollback")
    assert got == [
        "CleanupSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "CleanupSubTransaction(2) unnamed SUBRESTART ABORT 0/2/0",
        "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "StartSubTransaction(2) a SUBBEGIN INPROGRESS 0/3/0",
    ]
