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


@pytest.mark.backlog_fixed("RP-1419")
def test_ddl_takes_the_command_ids_its_steps_do(wire: Wire) -> None:
    """The `cmin` of a row written after each statement in its block, on
    PostgreSQL 15.19: one for each `CommandCounterIncrement` the statement
    made. Most DDL counted one, whatever it made, and a MERGE and CREATE
    TABLE AS counted a write of their own twice."""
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


_SETUP_1419 = [
    "create table c1419_e (a int)",
    "create table c1419_p (a int primary key)",
    "create table c1419_fk (a int references c1419_p)",
    "create table c1419_q (a int primary key)",
    "create table c1419_x (a int, b text)",
    "create table c1419_kx (a text primary key)",
    "create table c1419_w (a int)",
    "insert into c1419_w values (1)",
    "create index c1419_wi on c1419_w (a)",
    "create table c1419_ck (a int check (a > 0), b int default 5)",
    "create table c1419_sr (a serial)",
    "create table c1419_id (a int generated always as identity)",
    "create table c1419_pp (a int) partition by range (a)",
    "create table c1419_ppc partition of c1419_pp for values from (10) to (20)",
    "create table c1419_pi (a int) partition by range (a)",
    "create index on c1419_pi (a)",
    "create view c1419_v as select a from c1419_e",
    "create view c1419_v2 as select a from c1419_v",
    "create sequence c1419_s",
    "create materialized view c1419_m as select 'x'::text as a",
    "create function c1419_f() returns trigger language plpgsql as 'begin return new; end'",
    "create table c1419_tg (a int)",
    "create trigger c1419_t before insert on c1419_tg for each row execute function c1419_f()",
]

_MERGE_1419 = "merge into c1419_e using (select g as x from generate_series(1, 3) g) s on s.x = a "

# Statement (or statements, `; ` between) -> the `cmin` of the row written
# next in its block, on PostgreSQL 15.20.
_COMMAND_IDS_1419: dict[str, int] = {
    # DefineRelation's steps.
    "create table d1419 (a int)": 1,
    "create table d1419 (a int not null, b varchar(10))": 1,
    "create table d1419 (a int, b text)": 5,
    "create table d1419 (a int primary key)": 3,
    "create table d1419 (a int unique, b int unique)": 5,
    "create table d1419 (a text primary key)": 7,
    "create table d1419 (a int check (a > 0))": 2,
    "create table d1419 (a int default 3)": 2,
    "create table d1419 (a int default 3, b int default 4, check (a > 0), check (b > 0))": 3,
    "create table d1419 (a int, b int generated always as (a + 1) stored)": 2,
    "create table d1419 (a serial)": 5,
    "create table d1419 (a serial, b serial)": 8,
    "create table d1419 (a serial primary key, b text default 'x')": 11,
    "create table d1419 (a int generated always as identity)": 4,
    "create table d1419 (a int, exclude using btree (a with =))": 3,
    "create table d1419 (like c1419_x)": 5,
    "create table if not exists c1419_e (a int)": 0,
    # Inheritance and partitioning.
    "create table d1419 () inherits (c1419_e)": 2,
    "create table d1419 () inherits (c1419_x)": 6,
    "create table d1419 () inherits (c1419_ck)": 3,
    "create table d1419 (c int default 1, check (c > 0)) inherits (c1419_ck)": 4,
    "create table d1419 (a int) partition by range (a)": 2,
    "create table d1419 (a int primary key) partition by range (a)": 4,
    "create table d1419 partition of c1419_pp for values from (1) to (2)": 3,
    "create table d1419 partition of c1419_pi for values from (1) to (2)": 4,
    "create table d1419 partition of c1419_pi (a default 3) for values from (1) to (2)": 5,
    # A FOREIGN KEY: to a table with triggers, to one without, to itself.
    "create table d1419 (a int references c1419_p)": 6,
    "create table d1419 (a int references c1419_p, b int references c1419_p)": 10,
    "create table d1419 (a int references c1419_q)": 7,
    "create table d1419 (a int references c1419_q, b text)": 11,
    "create table d1419 (a int primary key, b int references d1419, c int references d1419)": 12,
    "create table d1419 (a int references c1419_p check (a > 0) default 3)": 8,
    # The session's first temp relation makes its namespace.
    "create temp table d1419 (a int)": 3,
    "create temp table d1419 (a int); create temp table e1419 (a int)": 4,
    "create temp sequence d1419": 4,
    # CREATE TABLE AS and materialized views.
    "create table d1419 as select 1 as a": 2,
    "create table d1419 as select 1 as a where false": 2,
    "create table d1419 as select 'x'::text as a": 6,
    "create table d1419 as select 1 as a with no data": 1,
    "create table if not exists c1419_e as select 1 as a": 0,
    "select 1 as a into d1419": 2,
    "create materialized view d1419 as select 1 as a": 4,
    "create materialized view d1419 as select 1 as a where false": 4,
    "create materialized view d1419 as select 'x'::text as a": 8,
    "create materialized view d1419 as select 1 as a with no data": 2,
    # Sequences and indexes.
    "create sequence d1419": 2,
    "create sequence d1419 owned by c1419_e.a": 2,
    "create sequence if not exists c1419_s": 0,
    "create index on c1419_w (a)": 2,
    "create index if not exists c1419_wi on c1419_w (a)": 0,
    # TRUNCATE: a new relfilenode, or in place.
    "truncate c1419_e": 1,
    "truncate c1419_w": 3,
    "truncate c1419_x": 4,
    "truncate c1419_kx": 6,
    "truncate c1419_e, c1419_w": 4,
    "truncate c1419_sr restart identity": 2,
    "truncate c1419_pp": 1,
    "truncate c1419_ppc": 1,
    "truncate c1419_p cascade": 4,
    "truncate c1419_e; truncate c1419_e": 1,
    "truncate c1419_x; truncate c1419_x": 5,
    "create table n1419 (a text primary key); truncate n1419": 9,
    "create table n1419 (a int primary key); savepoint s; truncate n1419": 6,
    # MERGE is one command.
    _MERGE_1419 + "when not matched then insert values (s.x)": 1,
    _MERGE_1419 + "when matched then delete": 1,
    "merge into c1419_w using (select 1 as x) s on s.x = a when matched then update set a = 2": 1,
    # DROP: one for each object that goes.
    "drop table c1419_e cascade": 11,
    "drop table c1419_q": 5,
    "drop table c1419_x": 5,
    "drop table c1419_kx": 7,
    "drop table c1419_w": 4,
    "drop table c1419_ck": 5,
    "drop table c1419_sr": 5,
    "drop table c1419_id": 4,
    "drop table c1419_fk": 8,
    "drop table c1419_p cascade": 10,
    "drop table c1419_pp": 6,
    "drop table c1419_ppc": 3,
    "drop table c1419_tg": 4,
    "drop table c1419_q, c1419_x": 10,
    "drop table if exists nosuch1419": 0,
    "drop table if exists nosuch1419, c1419_q": 5,
    "drop view c1419_v2": 4,
    "drop view c1419_v cascade": 8,
    "drop view if exists nosuch1419": 0,
    "drop materialized view c1419_m": 6,
    "drop sequence c1419_s": 1,
    "drop index c1419_wi": 1,
}


@pytest.mark.backlog_fixed("RP-1419")
def test_each_ddl_step_moves_the_command_counter(wire: Wire) -> None:
    """The command ids DDL consumes, over the steps tablecmds.c, heap.c and
    dependency.c make: every catalog change uses the current id, and an
    increment after an unused one moves nothing. Measured on a private
    PostgreSQL 15.20 cluster holding the same objects."""
    for sql in _SETUP_1419:
        assert wire.run(sql) == [], sql
    got = {}
    for sql in _COMMAND_IDS_1419:
        wire.run("begin", *sql.split("; "))
        got[sql] = wire.value("insert into t1230 values (1) returning cmin")
        wire.run("rollback")
    assert got == {sql: str(n) for sql, n in _COMMAND_IDS_1419.items()}


@pytest.mark.backlog_fixed("RP-1734")
def test_alter_and_refresh_take_the_command_ids_their_steps_do(wire: Wire) -> None:
    """The `cmin` of a row written after each statement in its block, on
    PostgreSQL 15.20. Here ALTER TABLE counted one whatever it made, and
    REFRESH MATERIALIZED VIEW and CREATE OR REPLACE VIEW two."""
    expected = {
        "alter table r1734 add column b text": "5",
        "alter table r1734 add column b int default 1": "3",
        "alter table r1734 add primary key (a)": "3",
        "alter table r1734 alter column a type bigint": "6",
        "refresh materialized view rm1734": "6",
        "create or replace view rv1734 as select 1 as a, 2 as b": "3",
    }
    wire.run(
        "create table r1734 (a int)",
        "create materialized view rm1734 as select 1 as a",
        "create view rv1734 as select 1 as a",
    )
    got = {}
    for sql in expected:
        wire.run("begin", sql)
        got[sql] = wire.value("insert into t1230 values (1) returning cmin")
        wire.run("rollback")
    assert got == expected


# ALTER TABLE's subcommands on a table made by the setup, each with the
# `cmin` the next row in its block takes on PostgreSQL 15.19 (port 5415):
# a fast default, a rewrite, the indexes and defaults an ALTER TYPE
# rebuilds, a toast table made, and the changes that change nothing.
_ALTER_1734 = [
    ("a int", "add column b int", "1"),
    ("a int", "add column b int, add column c int", "2"),
    ("a int", "add column b text, add column c text", "6"),
    ("a int", "add column b int default random()", "7"),
    ("a int", "add column b int generated always as (a*2) stored", "7"),
    ("a int", "add column b text, add column c int default random()", "20"),
    ("a int", "add column b serial", "10"),
    ("a int", "add column b int generated always as identity", "9"),
    ("a int, t text", "add column c int default random()", "15"),
    ("a int, b int", "alter column a type bigint, alter column b type bigint", "7"),
    ("a int primary key", "alter column a type bigint", "12"),
    ("a int, b int unique", "alter column a type bigint", "8"),
    ("a int, t text", "alter column a type bigint", "14"),
    ("a int, t text", "alter column t type varchar", "1"),
    ("a int", "alter column a type text", "18"),
    ("a int default 1", "alter column a type bigint", "8"),
    ("a int check (a > 0)", "alter column a type bigint", "8"),
    ("a int", "alter column a type int", "1"),
    ("a int not null", "add primary key (a)", "2"),
    ("a int, b int", "add primary key (a, b)", "4"),
    ("a int", "add unique (a)", "2"),
    ("a int", "alter column a drop default", "0"),
    ("a int default 1", "alter column a drop default", "1"),
    ("a int default 1", "alter column a set default 2", "2"),
    ("a int not null", "alter column a set not null", "0"),
    ("a int not null", "alter column a drop not null", "1"),
    ("a int", "drop column if exists zz", "0"),
    ("a int, b int", "drop column b, drop column a", "2"),
]


@pytest.mark.backlog_fixed("RP-1734")
@pytest.mark.parametrize(("columns", "action", "cmin"), _ALTER_1734)
def test_each_alter_table_subcommand_takes_its_steps(
    wire: Wire, columns: str, action: str, cmin: str
) -> None:
    """ALTER TABLE counted one command id, whatever its subcommands made."""
    wire.run("drop table if exists a1734", f"create table a1734 ({columns})")
    assert wire.run("begin", f"alter table a1734 {action}") == []
    got = wire.value("insert into t1230 values (1) returning cmin")
    wire.run("rollback")
    assert got == cmin


@pytest.mark.backlog_fixed("RP-1734")
def test_refresh_counts_its_toast_table_and_indexes(wire: Wire) -> None:
    """REFRESH MATERIALIZED VIEW counted two, whatever the view held."""
    wire.run(
        "create materialized view mt1734 as select 1 as a, 'x'::text as t",
        "create materialized view mi1734 as select 1 as a",
        "create index on mi1734 (a)",
    )
    got = []
    for name in ("mt1734", "mi1734"):
        wire.run("begin", f"refresh materialized view {name}")
        got.append(wire.value("insert into t1230 values (1) returning cmin"))
        wire.run("rollback")
    assert got == ["14", "8"]


@pytest.mark.backlog_fixed("RP-1734")
def test_add_column_keeps_generated_and_identity(wire: Wire) -> None:
    """Found working RP-1734: ADD COLUMN dropped a column's GENERATED ...
    STORED and AS IDENTITY, so both read NULL. PostgreSQL 15.19 computes the
    one and numbers the other for the rows already there, and keeps both."""
    wire.run(
        "drop table if exists g1734",
        "create table g1734 (a int)",
        "insert into g1734 values (1)",
    )
    assert (
        wire.run(
            "alter table g1734 add column b int generated always as (a*2) stored,"
            " add column c int generated always as identity",
            "insert into g1734 (a) values (5)",
        )
        == []
    )
    assert wire.value("select string_agg(concat_ws(',', a, b, c), ';' order by a) from g1734") == (
        "1,2,1;5,10,2"
    )
    assert wire.value(
        "select string_agg(attname::text || attidentity::text"
        " || attgenerated::text, ',' order by attnum)"
        " from pg_attribute where attrelid = 'g1734'::regclass and attnum > 0"
    ) == ("a,bs,ca")


@pytest.mark.backlog_fixed("RP-1420")
def test_the_backends_other_debug_messages(wire: Wire) -> None:
    """PostgreSQL 15.19 sends DROP TABLE's implicit drops at DEBUG2
    (`reportDependentObjects`), and, from an extended-protocol Parse, a
    missing relation at DEBUG1 ahead of its error. Neither was sent."""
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


def _auto(*objects: str) -> list[object]:
    return [("DEBUG", f"drop auto-cascades to {o}") for o in objects]


# What each DROP sends at DEBUG2, on a private PostgreSQL 15.20 cluster
# holding `_SETUP_1420`'s objects: the objects that go with the ones named,
# in `reportDependentObjects`' order (the last one named first, each
# object ahead of what depends on it, by oid).
_SETUP_1420 = (
    "create view v1420 as select 1 as a",
    "create materialized view m1420 as select 1 as a",
    "create table a1420 (a int)",
    "create table b1420 (a int)",
    "create type e1420 as enum ('a')",
    "create domain d1420 as int check (value > 0)",
    "create schema s1420",
    "create table s1420.t (a int)",
    "create table k1420 (a int primary key)",
    "create table i1420 (a int generated always as identity)",
    "create table p1420 (a int)",
    "create table c1420 () inherits (p1420)",
    "create sequence q1420",
)
_DROPS_1420: dict[str, list[object]] = {
    "drop view v1420": _auto("type v1420", "type v1420[]", "rule _RETURN on view v1420"),
    "drop materialized view m1420": _auto(
        "type m1420", "type m1420[]", "rule _RETURN on materialized view m1420"
    ),
    "drop table a1420, b1420": _auto("type b1420", "type b1420[]", "type a1420", "type a1420[]"),
    "drop type e1420": _auto("type e1420[]"),
    "drop domain d1420": _auto("type d1420[]", "constraint d1420_check"),
    "drop schema s1420 cascade": [
        *_auto("type s1420.t", "type s1420.t[]"),
        ("NOTICE", "drop cascades to table s1420.t"),
    ],
    "alter table k1420 drop constraint k1420_pkey": _auto("index k1420_pkey"),
    "drop table i1420": _auto("sequence i1420_a_seq", "type i1420", "type i1420[]"),
    # The report comes before the refusal.
    "drop table p1420": [
        *_auto("type p1420", "type p1420[]", "type c1420", "type c1420[]"),
        ("2BP01", "cannot drop table p1420 because other objects depend on it"),
    ],
    "drop sequence q1420": [],
}


@pytest.mark.backlog_fixed("RP-1420")
def test_a_drop_reports_what_goes_with_it(wire: Wire) -> None:
    """`drop auto-cascades to X` for each object a DROP takes by an
    automatic or internal dependency: `findDependentObjects`' walk of
    `pg_depend`, reported once for the statement."""
    assert wire.run(*_SETUP_1420) == []
    wire.run("set client_min_messages = debug2")
    assert {sql: list(wire.run(sql)) for sql in _DROPS_1420} == _DROPS_1420


@pytest.mark.backlog_fixed("RP-1420")
def test_a_lookup_that_may_miss_reports_the_relation(wire: Wire) -> None:
    """`RangeVarGetRelidExtended` reports a relation it was asked for with
    `missing_ok` at DEBUG1: a query's (`parserOpenTable` then raises the
    error) and a DROP's (which raises its own, or skips). A `regclass`
    literal and ALTER TABLE look theirs up without it. PostgreSQL 15.20."""
    missing = ("DEBUG", 'relation "nosuch1420" does not exist')
    error = ("42P01", 'relation "nosuch1420" does not exist')
    expected: dict[str, list[object]] = {
        "select * from nosuch1420": [missing, error],
        "insert into nosuch1420 values (1)": [missing, error],
        "drop table if exists nosuch1420": [
            missing,
            ("NOTICE", 'table "nosuch1420" does not exist, skipping'),
        ],
        "drop view nosuch1420": [missing, ("42P01", 'view "nosuch1420" does not exist')],
        "select 'nosuch1420'::regclass": [error],
        "alter table nosuch1420 add column b int": [error],
    }
    wire.run("set client_min_messages = debug1")
    assert {sql: list(wire.run(sql)) for sql in expected} == expected


def _d(message: str) -> tuple[str, str]:
    return ("DEBUG", message)


def _built(index: str, table: str, dedup: bool | None = True) -> list[object]:
    """`index_build`'s line, then a B-tree's `_bt_allequalimage` verdict
    (`None`: an index with INCLUDE columns, or not a B-tree, says none)."""
    out: list[object] = [_d(f'building index "{index}" on table "{table}" serially')]
    if dedup is not None:
        verdict = "can safely use deduplication" if dedup else "cannot use deduplication"
        out.append(_d(f'index "{index}" {verdict}'))
    return out


def _seq(table: str, column: str) -> tuple[str, str]:
    return _d(
        f'CREATE TABLE will create implicit sequence "{table}_{column}_seq" '
        f'for serial column "{table}.{column}"'
    )


def _implicit(stmt: str, kind: str, index: str, table: str) -> list[object]:
    return [_d(f'{stmt} {kind} will create implicit index "{index}" for table "{table}"')]


@pytest.mark.backlog_fixed("RP-1420")
def test_index_builds_and_implicit_objects_report_at_debug1(wire: Wire) -> None:
    """On PostgreSQL 15.20 (a private cluster, 2026-12-21) at DEBUG1: a
    serial or identity column's sequence, a constraint's implicit index,
    each index build with a B-tree's deduplication verdict, the TOAST
    table's index after the table's own, and `to_regclass`' report of the
    relation it did not find. This server sent none of them. An index's
    generated name took no INCLUDE column (`h_b_idx` for `h_b_a_idx`)."""
    for t in ("h1420", "s1420", "q1420"):
        wire.run(f"drop table if exists {t}")
    wire.run("set client_min_messages = debug1")
    got = {
        "pk": wire.run("create table h1420 (a int primary key, b text, c numeric)"),
        "serial": wire.run(
            "create table s1420 (a serial unique, d int generated always as identity)"
        ),
        "exclude": wire.run(
            "create table q1420 (a int, constraint q1420x exclude using btree (a with =))"
        ),
        "numeric": wire.run("create index on h1420 (c)"),
        "include": wire.run("create index on h1420 (b) include (a)"),
        "hash": wire.run("create index on h1420 using hash (b)"),
        "unique": wire.run("alter table s1420 add constraint s1420u unique (d)"),
        "reindex": wire.run("reindex index h1420_c_idx"),
        "regclass": wire.run("select to_regclass('nosuch1420'), to_regclass('public.nosuch1420')"),
    }
    oid = wire.value("select 'h1420'::regclass::oid")
    toast = f"pg_toast_{oid}"
    got["truncate"] = wire.run("truncate h1420")
    for t in ("h1420", "s1420", "q1420"):
        wire.run(f"drop table {t}")
    assert got == {
        "pk": [
            *_built(f"{toast}_index", toast),
            *_implicit("CREATE TABLE /", "PRIMARY KEY", "h1420_pkey", "h1420"),
            *_built("h1420_pkey", "h1420"),
        ],
        "serial": [
            _seq("s1420", "a"),
            _seq("s1420", "d"),
            *_implicit("CREATE TABLE /", "UNIQUE", "s1420_a_key", "s1420"),
            *_built("s1420_a_key", "s1420"),
        ],
        "exclude": [
            *_implicit("CREATE TABLE /", "EXCLUDE", "q1420x", "q1420"),
            *_built("q1420x", "q1420"),
        ],
        "numeric": _built("h1420_c_idx", "h1420", False),
        "include": _built("h1420_b_a_idx", "h1420", None),
        "hash": _built("h1420_b_idx", "h1420", None),
        "unique": [
            *_implicit("ALTER TABLE / ADD", "UNIQUE", "s1420u", "s1420"),
            *_built("s1420u", "s1420"),
        ],
        "reindex": _built("h1420_c_idx", "h1420", False),
        "regclass": [
            ("DEBUG", 'relation "nosuch1420" does not exist'),
            ("DEBUG", 'relation "public.nosuch1420" does not exist'),
        ],
        "truncate": [
            *_built("h1420_pkey", "h1420"),
            *_built("h1420_c_idx", "h1420", False),
            *_built("h1420_b_a_idx", "h1420", None),
            *_built("h1420_b_idx", "h1420", None),
            *_built(f"{toast}_index", toast),
        ],
    }


@pytest.mark.backlog("RP-1420")
def test_the_debug_messages_still_missing(wire: Wire) -> None:
    """On PostgreSQL 15.20: the report of a relation a statement a
    PL/pgSQL block runs did not find, and a default ahead of the constraint
    made after it among a DROP's objects. Here the first is not sent, and
    the default, whose oid is derived from its name, comes last."""
    wire.run("create table o1420 (a int default 1 check (a > 0))")
    wire.run("set client_min_messages = debug1")
    nested = wire.run("do $$ begin perform * from nosuch1420; end $$")
    wire.run("set client_min_messages = debug2")
    ordered = wire.run("drop table o1420")
    missing = ("DEBUG", 'relation "nosuch1420" does not exist')
    assert (nested, ordered) == (
        [missing, ("42P01", 'relation "nosuch1420" does not exist')],
        _auto(
            "type o1420",
            "type o1420[]",
            "default value for column a of table o1420",
            "constraint o1420_a_check on table o1420",
        ),
    )


@pytest.mark.backlog_fixed("RP-1421")
def test_a_command_with_transactions_of_its_own_traces_each(traced: Wire) -> None:
    """On PostgreSQL 15.19 VACUUM traces the transaction it was called in,
    one for the table and one more to end in. This server traced one."""
    traced.run("create table if not exists v1230 (a int)")
    assert traced.run("vacuum v1230") == [
        START,
        COMMIT,
        START,
        COMMIT + " (used)",
        START,
        COMMIT,
    ]


@pytest.mark.backlog_fixed("RP-1421")
def test_a_savepoints_settings_go_between_its_abort_and_cleanup(traced: Wire) -> None:
    """On PostgreSQL 15.19 `AbortSubTransaction` puts the settings back, so
    of a ROLLBACK TO that undoes a `SET client_min_messages = notice` the
    abort's lines are withheld and the rest sent. This server sent all."""
    traced.run("begin", "savepoint a", "set client_min_messages = notice")
    got = traced.run("rollback to a")
    traced.run("rollback")
    assert got == [
        "CleanupSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "CleanupSubTransaction(2) unnamed SUBRESTART ABORT 0/2/0",
        "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "StartSubTransaction(2) a SUBBEGIN INPROGRESS 0/3/0",
    ]


def _trace(lines: list[object]) -> list[object]:
    """The transaction trace and the errors, less the other DEBUG and INFO
    messages a command sends (RP-1420's)."""
    return [x for x in lines if isinstance(x, str) or x[0] not in ("DEBUG", "INFO")]


def _committed(xid: str, cid: str) -> str:
    return f"CommitTransaction(1) unnamed STARTED INPROGRESS {xid}/1/{cid}"


@pytest.mark.backlog_fixed("RP-1421")
def test_vacuum_and_analyze_trace_a_transaction_for_each_relation(wire: Wire) -> None:
    """vacuum.c's `use_own_xacts`, on PostgreSQL 15.20: a VACUUM commits its
    caller's transaction, runs each table's VACUUM, its toast table's and
    its ANALYZE in one apiece, and starts a last one. The table's is at
    command 0, used and without an xid; an ANALYZE ends one command on, two
    and under an xid where it wrote statistics. An ANALYZE of one table, or
    in a block, stays in its caller's."""
    wire.run(
        "drop table if exists w1421, x1421, y1421",
        "create table w1421 (a int)",
        "create table x1421 (a int, b text)",
        "create table y1421 (a int primary key)",
        "insert into x1421 values (1, 'x')",
    )
    wire.run("set client_min_messages = debug5")
    used, unused = COMMIT + " (used)", COMMIT
    expected: dict[str, list[object]] = {
        "vacuum x1421": [START, unused, START, used, START, used, START, unused],
        "vacuum (process_toast false) x1421": [START, unused, START, used, START, unused],
        "vacuum w1421, y1421": [START, unused, START, used, START, used, START, unused],
        "vacuum analyze w1421": [
            *[START, unused, START, used],
            *[START, _committed("0", "1"), START, unused],
        ],
        "vacuum (analyze false) w1421": [START, unused, START, used, START, unused],
        "analyze w1421": [START, _committed("0", "1")],
        "analyze x1421": [START, _committed("X+0", "2")],
        "analyze w1421, x1421": [
            *[START, unused, START, _committed("0", "1")],
            *[START, _committed("X+1", "2"), START, unused],
        ],
        # `cluster_rel`: six commands, and two for the index it rebuilds.
        "vacuum full y1421": [START, unused, START, _committed("X+2", "8"), START, unused],
        # With the toast table, twelve.
        "vacuum full x1421": [START, unused, START, _committed("X+3", "12"), START, unused],
        "vacuum analyze w1421 (nosuch)": [
            *[START, unused, START, used, START],
            ("42703", 'column "nosuch" of relation "w1421" does not exist'),
        ],
        "vacuum (full, process_toast false) x1421": [
            START,
            ("0A000", "PROCESS_TOAST required with VACUUM FULL"),
        ],
        "vacuum (analyze 2) w1421": [START, ("42601", "analyze requires a Boolean value")],
    }
    assert {sql: _trace(list(wire.run(sql))) for sql in expected} == expected
    assert _trace(wire.run("begin", "analyze w1421", "analyze x1421", "commit")) == [
        START,
        "CommitTransaction(1) unnamed END INPROGRESS X+4/1/3",
    ]


@pytest.mark.backlog_fixed("RP-1421")
def test_a_partitioned_table_is_vacuumed_and_analyzed_with_its_partitions(wire: Wire) -> None:
    """`expand_vacuum_rel` on PostgreSQL 15.20: a partitioned table's
    partitions are relations of the command's own, each with its
    transactions and, after an ANALYZE, its statistics. This server
    analysed the parent alone, leaving the partitions' `reltuples` at -1."""
    wire.run(
        "drop table if exists q1421",
        "create table q1421 (a int) partition by range (a)",
        "create table q1421a partition of q1421 for values from (0) to (10)",
        "create table q1421b partition of q1421 for values from (10) to (20)",
        "insert into q1421 values (1), (2), (11)",
    )
    wire.run("set client_min_messages = debug5")
    used, unused = COMMIT + " (used)", COMMIT
    assert _trace(wire.run("vacuum analyze q1421")) == [
        *[START, unused],
        # The parent has nothing to vacuum.
        *[START, unused, START, _committed("X+0", "2")],
        *[START, used, START, _committed("X+1", "2")],
        *[START, used, START, _committed("X+2", "2")],
        *[START, unused],
    ]
    wire.run("reset client_min_messages")
    assert (
        wire.value(
            "select string_agg(relname || ' ' || reltuples, ', ' order by relname) "
            "from pg_class where relname like 'q1421%'"
        )
        == "q1421 3, q1421a 2, q1421b 1"
    )
    assert (
        wire.value(
            "select string_agg(tablename, ', ' order by tablename) from pg_stats "
            "where tablename like 'q1421%'"
        )
        == "q1421, q1421a, q1421b"
    )


@pytest.mark.backlog_fixed("RP-1421")
def test_a_listening_session_reads_a_notify_in_a_transaction_of_its_own(traced: Wire) -> None:
    """`ProcessIncomingNotify` on PostgreSQL 15.20: a backend that listens,
    for whatever channel, is signalled by any transaction that notified,
    its own included, and reads the queue in a transaction of its own once
    it is outside one."""
    assert traced.run("listen c1421") == [START, COMMIT]
    assert traced.run("notify c1421") == [START, COMMIT, START, COMMIT]
    assert traced.run("notify other1421") == [START, COMMIT, START, COMMIT]
    assert traced.run("begin", "notify c1421", "commit") == [
        START,
        "CommitTransaction(1) unnamed END INPROGRESS 0/1/0",
        START,
        COMMIT,
    ]
    assert traced.run("begin", "notify c1421", "rollback") == [START]
    assert traced.run("unlisten c1421", "notify c1421") == [START, COMMIT, START, COMMIT]


@pytest.mark.backlog_fixed("RP-1421")
def test_an_aborted_level_has_its_settings_back_before_its_cleanup(wire: Wire) -> None:
    """`AbortSubTransaction`'s `AtEOSubXact_GUC` on PostgreSQL 15.20, level
    by level: of a ROLLBACK out of two savepoints, the inner one having set
    `client_min_messages = notice`, the inner abort's lines are withheld
    and the rest sent; the other way about, only the first abort's are. An
    error's abort puts the settings back at once, and a PL/pgSQL block's
    exception does."""
    debug5 = "set client_min_messages = debug5"
    wire.run(debug5, "begin", "savepoint a", "savepoint b", "set client_min_messages = notice")
    assert wire.run("rollback") == [
        "CleanupSubTransaction(1) unnamed ABORT_PENDING INPROGRESS 0/1/0",
        "CleanupSubTransaction(2) a SUBABORT_PENDING INPROGRESS 0/2/0",
        "CleanupSubTransaction(3) b SUBABORT_PENDING ABORT 0/3/0",
        "AbortSubTransaction(1) unnamed ABORT_PENDING INPROGRESS 0/1/0",
        "AbortSubTransaction(2) a SUBABORT_PENDING INPROGRESS 0/2/0",
        "CleanupSubTransaction(1) unnamed ABORT_PENDING INPROGRESS 0/1/0",
        "CleanupSubTransaction(2) a SUBABORT_PENDING ABORT 0/2/0",
    ]
    wire.run("reset client_min_messages", "begin", "savepoint a", debug5)
    assert wire.run("rollback") == [
        "AbortSubTransaction(1) unnamed ABORT_PENDING INPROGRESS 0/1/0",
        "AbortSubTransaction(2) a SUBABORT_PENDING INPROGRESS 0/2/0",
    ]
    wire.run(debug5, "begin", "savepoint a", "set client_min_messages = notice")
    assert wire.run("select 1/0", "rollback to a") == [
        ("22012", "division by zero"),
        "CleanupSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "CleanupSubTransaction(2) unnamed SUBABORT_RESTART ABORT 0/2/0",
        "StartSubTransaction(1) unnamed INPROGRESS INPROGRESS 0/1/0",
        "StartSubTransaction(2) a SUBBEGIN INPROGRESS 0/3/0",
    ]
    wire.run("rollback")
    assert wire.run(
        "do $$ begin set client_min_messages = notice; perform 1/0; "
        "exception when others then null; end $$"
    ) == [
        START,
        "StartSubTransaction(1) unnamed STARTED INPROGRESS 0/1/0",
        "StartSubTransaction(2) unnamed SUBBEGIN INPROGRESS 0/2/0",
        "CleanupSubTransaction(1) unnamed STARTED INPROGRESS 0/1/0",
        "CleanupSubTransaction(2) unnamed SUBINPROGRESS ABORT 0/2/0",
        COMMIT,
    ]


@pytest.mark.backlog_fixed("RP-1421")
def test_a_deferred_constraint_is_checked_as_its_transaction_commits(wire: Wire) -> None:
    """On PostgreSQL 15.20 a deferred constraint is checked by the commit,
    after its trace, whatever the transaction: a lone statement's, or an
    extended-protocol group's, whose `Sync` is what fails -- the statements
    before it having answered. This server checked it as the statement
    ended, so a pipelined INSERT failed at its Execute."""
    wire.run(
        "drop table if exists c1421, p1421",
        "create table p1421 (a int primary key)",
        "create table c1421 (a int references p1421 deferrable initially deferred)",
    )
    wire.run("set client_min_messages = debug5")
    refused = (
        "23503",
        'insert or update on table "c1421" violates foreign key constraint "c1421_a_fkey"',
    )
    assert wire.run("insert into c1421 values (1)") == [
        START,
        _committed("X+0", "0 (used)"),
        refused,
    ]
    assert _trace(wire.run("insert into c1421 values (1)", extended=True)) == [
        START,
        _committed("X+1", "1"),
        refused,
    ]
    pg = wire.pg
    pg.enter_pipeline_mode()
    pg.send_query_params(b"insert into c1421 values (1)", None)
    pg.send_query_params(b"select 1", None)
    pg.pipeline_sync()
    pg.flush()
    answers = []
    while len(answers) < 4:
        res = pg.get_result()
        if res is not None:
            sqlstate = (res.error_field(pq.DiagnosticField.SQLSTATE) or b"").decode()
            answers.append((pq.ExecStatus(res.status).name, sqlstate))
    pg.exit_pipeline_mode()
    assert answers == [
        ("COMMAND_OK", ""),
        ("TUPLES_OK", ""),
        ("FATAL_ERROR", "23503"),
        ("PIPELINE_SYNC", ""),
    ]
    assert wire.value("select count(*) from c1421") == "0"


@pytest.mark.backlog_fixed("RP-1741")
def test_a_database_wide_analyze_traces_a_transaction_for_each_catalog(wire: Wire) -> None:
    """`get_all_vacuum_rels` on PostgreSQL 15.20: a bare ANALYZE takes every
    table, materialized view and partitioned table in `pg_class`, the
    catalogs included, each in a transaction of its own between the
    caller's and the last (89 for a database of 87). This server analysed
    the catalogs in the last one."""
    relations = wire.value("select count(*) from pg_class where relkind in ('r', 'm', 'p')")
    wire.run("set client_min_messages = debug5")
    started = [
        x for x in wire.run("analyze") if isinstance(x, str) and x.startswith("StartTransaction")
    ]
    assert len(started) == int(relations or 0) + 2


@pytest.mark.backlog_fixed("RP-1741")
def test_a_database_wide_vacuum_traces_a_transaction_for_each_catalog_and_toast(
    wire: Wire,
) -> None:
    """RP-1741's VACUUM half, on PostgreSQL 15.20: a bare VACUUM takes each
    relation of `pg_class`, the catalogs included, in a transaction of its
    own, and one more for each with a toast table (134 for a database of
    87, 45 of them toasted)."""
    relations = wire.value("select count(*) from pg_class where relkind in ('r', 'm', 'p')")
    toasted = wire.value(
        "select count(*) from pg_class where relkind in ('r', 'm', 'p') and reltoastrelid <> 0"
    )
    wire.run("set client_min_messages = debug5")
    started = [
        x for x in wire.run("vacuum") if isinstance(x, str) and x.startswith("StartTransaction")
    ]
    assert len(started) == int(relations or 0) + int(toasted or 0) + 2
