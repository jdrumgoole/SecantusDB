"""Gap tests of divergences found while working RP-693 (a `bpchar` key
keyed with its trailing blanks trimmed):

- COPY in autocommit stamped its rows with an xid it never completed, so
  the next statement ran under the same xid and an ON CONFLICT DO UPDATE
  over a copied row was refused 21000 as a row "this command" wrote
  (RP-1069, fixed). Inside a block the same refusal came from the command
  id: the COPY's was advanced when the statement returned at
  CopyInResponse, before its rows loaded, so they took the next
  statement's.
- EXPLAIN showed a Seq Scan for an indexed `=` ANDed with another filter
  (RP-1070, fixed): a text key's `=`, unique or not, a `bpchar` key's, and
  an expression index's, whose statistics ANALYZE now keeps.

The expected answers were measured on PostgreSQL 15.19 (2026-11-18), on
the same statements over a scratch table; the in-block command ids on a
fresh private 15.19 cluster (2026-11-25); RP-1070's remaining plans on a
fresh private 15.20 cluster in C.UTF-8 (2026-11-26).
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


@pytest.mark.backlog_fixed("RP-1069")
def test_copy_completes_its_own_xid(dsn: str) -> None:
    """An autocommit COPY completed its xid at CopyDone, as 15.19's does."""
    table = f"copy_xid_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a int unique, b int)")
        try:
            with c.cursor().copy(f"copy {table} from stdin") as cp:
                cp.write("1\t1\n")
            xmin = c.execute(f"select xmin::text::bigint from {table}").fetchone()
            current = c.execute("select txid_current()").fetchone()
            # 15.19: the next statement's xid is past the COPY's.
            assert xmin is not None and current is not None and current[0] > xmin[0]
            c.execute(f"truncate {table}")
            with c.cursor().copy(f"copy {table} from stdin") as cp:
                cp.write("1\t1\n")
            try:
                answer: object = c.execute(
                    f"insert into {table} values (1, 2) on conflict (a) "
                    "do update set b = excluded.b returning b"
                ).fetchall()
            except psycopg.Error as e:
                answer = (e.sqlstate, e.diag.message_primary)
            assert answer == [(2,)]
        finally:
            c.execute(f"drop table {table}")


@pytest.mark.backlog_fixed("RP-1069")
def test_copy_in_a_block_uses_its_own_command_id(dsn: str) -> None:
    """Inside a block a COPY's rows took the COPY's command id and the
    next statement the one after it, as 15.19's do; a failed autocommit
    COPY that had loaded rows used up an xid of its own."""
    table = f"copy_cid_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a int unique, b int)")
        try:
            with c.transaction():
                c.execute(f"insert into {table} values (5, 5)")
                with c.cursor().copy(f"copy {table} from stdin") as cp:
                    cp.write("1\t1\n")
                c.execute(f"insert into {table} values (6, 6)")
                upsert = c.execute(
                    f"insert into {table} values (1, 2) on conflict (a) "
                    "do update set b = excluded.b returning b"
                ).fetchall()
                c.execute(f"insert into {table} values (7, 7)")
                cmins = c.execute(f"select a, cmin::text from {table} order by a").fetchall()
            # 15.19: INSERT 0, COPY 1, INSERT 2, the upsert 3, INSERT 4.
            assert upsert == [(2,)]
            assert cmins == [(1, "3"), (5, "0"), (6, "2"), (7, "4")]
            before = c.execute("select txid_current()").fetchone()
            with (
                pytest.raises(psycopg.errors.UniqueViolation),
                c.cursor().copy(f"copy {table} from stdin") as cp,
            ):
                cp.write("2\t2\n1\t1\n")
            after = c.execute("select txid_current()").fetchone()
            assert before is not None and after is not None
            # 15.19: the failed COPY's xid lies between the two.
            assert after[0] - before[0] == 2
            assert c.execute(f"select count(*) from {table}").fetchone() == (4,)
        finally:
            c.execute(f"drop table {table}")


@pytest.mark.backlog_fixed("RP-1070")
def test_explain_indexed_equality_with_a_filter(dsn: str) -> None:
    """An `=` on a text primary key ANDed with another filter was an Index
    Scan with the other clause its Filter, as on 15.19: the cost model
    priced the one-row fetch without the text key's correlation."""
    table = f"ix_and_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a text primary key, b int)")
        try:
            c.execute(f"insert into {table} select 'x'||i, i from generate_series(1, 2000) i")
            c.execute(f"analyze {table}")
            plan = [
                r[0]
                for r in c.execute(
                    f"explain (costs off) select b from {table} where a = 'x1' and b < 0"
                ).fetchall()
            ]
            # 15.19.
            assert plan == [
                f"Index Scan using {table}_pkey on {table}",
                "  Index Cond: (a = 'x1'::text)",
                "  Filter: (b < 0)",
            ]
        finally:
            c.execute(f"drop table {table}")


def _plan(dsn: str, setup: list[str], query: str, drop: str) -> list[str]:
    with psycopg.connect(dsn, autocommit=True) as c:
        try:
            for stmt in setup:
                c.execute(stmt)
            return [r[0] for r in c.execute(f"explain (costs off) {query}").fetchall()]
        finally:
            c.execute(f"drop table {drop}")


@pytest.mark.backlog_fixed("RP-1070")
def test_explain_non_unique_text_index_with_a_filter(dsn: str) -> None:
    """A non-unique text index fetching 20 rows was a Seq Scan: the scan's
    cost turns on the column's correlation, which was not read for text.
    Measured in C.UTF-8 (this server's collation); the correlation, and so
    the plan, depend on the locale."""
    t = f"ix_nu_{uuid.uuid4().hex[:8]}"
    plan = _plan(
        dsn,
        [
            f"create table {t} (t text, b int)",
            f"create index {t}_t on {t}(t)",
            f"insert into {t} select 'x'||(i%100), i from generate_series(1, 2000) i",
            f"analyze {t}",
        ],
        f"select b from {t} where t = 'x1' and b < 0",
        t,
    )
    # 15.20, C.UTF-8.
    assert plan == [
        f"Bitmap Heap Scan on {t}",
        "  Recheck Cond: (t = 'x1'::text)",
        "  Filter: (b < 0)",
        f"  ->  Bitmap Index Scan on {t}_t",
        "        Index Cond: (t = 'x1'::text)",
    ]


@pytest.mark.backlog_fixed("RP-1070")
def test_explain_bpchar_key_with_a_filter(dsn: str) -> None:
    """A `char(5)` primary key: the WHERE's estimate read no statistics
    for a bpchar constant, so the scan was unpriced (`cost=0.00..0.00
    rows=0 width=0` for the `=` alone) and ANDed with a filter a Seq Scan."""
    t = f"ix_bp_{uuid.uuid4().hex[:8]}"
    plan = _plan(
        dsn,
        [
            f"create table {t} (c char(5) primary key, b int)",
            f"insert into {t} select 'x'||i, i from generate_series(1, 2000) i",
            f"analyze {t}",
        ],
        f"select b from {t} where c = 'x1' and b < 0",
        t,
    )
    # 15.20.
    assert plan == [
        f"Index Scan using {t}_pkey on {t}",
        "  Index Cond: (c = 'x1'::bpchar)",
        "  Filter: (b < 0)",
    ]


@pytest.mark.backlog_fixed("RP-1070")
def test_explain_expression_index_with_a_filter(dsn: str) -> None:
    """An index on `lower(t)`: the `=` alone was printed as the scan's
    Filter rather than its Index Cond, and ANDed with a filter the scan was
    a Seq Scan (ANALYZE kept no statistics for the index's expression)."""
    t = f"ix_ex_{uuid.uuid4().hex[:8]}"
    setup = [
        f"create table {t} (a int, b int, t text)",
        f"create index {t}_l on {t}(lower(t))",
        f"insert into {t} select i, i, 'x'||i from generate_series(1, 2000) i",
        f"analyze {t}",
    ]
    alone = _plan(dsn, setup, f"select b from {t} where lower(t) = 'x1'", t)
    anded = _plan(dsn, setup, f"select b from {t} where lower(t) = 'x1' and b < 0", t)
    # 15.20.
    assert alone == [
        f"Index Scan using {t}_l on {t}",
        "  Index Cond: (lower(t) = 'x1'::text)",
    ]
    assert anded == [
        f"Index Scan using {t}_l on {t}",
        "  Index Cond: (lower(t) = 'x1'::text)",
        "  Filter: (b < 0)",
    ]


def _expression_index_table(c: psycopg.Connection, t: str) -> None:
    c.execute(f"create table {t} (a int, b int, t text)")
    c.execute(f"create index {t}_l on {t}(lower(t))")
    c.execute(f"insert into {t} select i, i, 'x'||i from generate_series(1, 2000) i")
    c.execute(f"analyze {t}")


@pytest.mark.backlog_fixed("RP-1070")
def test_explain_prices_an_expression_index(dsn: str) -> None:
    """Comparisons of an indexed `lower(t)` were unpriced. They are priced
    from the statistics ANALYZE keeps of the expression, each clause
    evaluated on the heap charged the call as well as the comparison
    (15.20: the OR's 46.00, a bitmap scan's recheck)."""
    t = f"ix_ep_{uuid.uuid4().hex[:8]}"
    queries = [
        "select b from {t} where lower(t) = 'x1'",
        "select b from {t} where 'x1' = lower(t)",
        "select b from {t} where lower(t) > 'x99' and b < 0",
        "select b from {t} where lower(t) in ('x1', 'x2')",
        "select b from {t} where lower(t) = 'x1' or b = 3",
        "select b from {t} where upper(t) = 'X1'",
    ]
    with psycopg.connect(dsn, autocommit=True) as c:
        _expression_index_table(c, t)
        try:
            plans = [
                [r[0] for r in c.execute(f"explain {q.format(t=t)}").fetchall()] for q in queries
            ]
        finally:
            c.execute(f"drop table {t}")
    # 15.20, C.UTF-8.
    assert plans == [
        [
            f"Index Scan using {t}_l on {t}  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (lower(t) = 'x1'::text)",
        ],
        [
            f"Index Scan using {t}_l on {t}  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (lower(t) = 'x1'::text)",
        ],
        [
            f"Bitmap Heap Scan on {t}  (cost=4.29..9.77 rows=1 width=4)",
            "  Recheck Cond: (lower(t) > 'x99'::text)",
            "  Filter: (b < 0)",
            f"  ->  Bitmap Index Scan on {t}_l  (cost=0.00..4.29 rows=2 width=0)",
            "        Index Cond: (lower(t) > 'x99'::text)",
        ],
        [
            f"Bitmap Heap Scan on {t}  (cost=8.57..14.04 rows=2 width=4)",
            "  Recheck Cond: (lower(t) = ANY ('{x1,x2}'::text[]))",
            f"  ->  Bitmap Index Scan on {t}_l  (cost=0.00..8.57 rows=2 width=0)",
            "        Index Cond: (lower(t) = ANY ('{x1,x2}'::text[]))",
        ],
        [
            f"Seq Scan on {t}  (cost=0.00..46.00 rows=2 width=4)",
            "  Filter: ((lower(t) = 'x1'::text) OR (b = 3))",
        ],
        [
            f"Seq Scan on {t}  (cost=0.00..41.00 rows=10 width=4)",
            "  Filter: (upper(t) = 'X1'::text)",
        ],
    ]


@pytest.mark.backlog_fixed("RP-1070")
def test_analyze_keeps_an_expression_index_statistics(dsn: str) -> None:
    """ANALYZE kept no statistics of an index's expressions, and an
    expression's index column had no `pg_attribute` row. 15.20 names the
    columns as `ChooseIndexColumnNames` does, keeps a `pg_statistic` row
    under the index for each expression (none for a plain column), shows
    them in `pg_stats`, and drops them with the index."""
    t = f"ix_es_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        _expression_index_table(c, t)
        try:
            c.execute(f"create index {t}_m on {t}(a, lower(t), (a+1), upper(t), lower(t))")
            c.execute(f"analyze {t}")
            attributes = c.execute(
                "select attrelid::regclass::text, attname, atttypid::regtype::text, attnum "
                f"from pg_attribute where attrelid in ('{t}_l'::regclass, '{t}_m'::regclass) "
                "order by 1, 4"
            ).fetchall()
            stats = c.execute(
                "select tablename, attname, null_frac, avg_width, n_distinct, correlation "
                f"from pg_stats where tablename in ('{t}_l', '{t}_m') order by 1, 2"
            ).fetchall()
            statistic = c.execute(
                "select starelid::regclass::text, staattnum, stawidth, stakind1, stakind2, "
                f"staop1, stacoll1 from pg_statistic where starelid in ('{t}_l'::regclass, "
                f"'{t}_m'::regclass) order by 1, 2"
            ).fetchall()
            c.execute(f"drop index {t}_m")
            left = c.execute(f"select count(*) from pg_stats where tablename = '{t}_m'").fetchone()
        finally:
            c.execute(f"drop table {t}")
    # 15.20, C.UTF-8.
    m = f"{t}_m"
    assert attributes == [
        (f"{t}_l", "lower", "text", 1),
        (m, "a", "integer", 1),
        (m, "lower", "text", 2),
        (m, "expr", "integer", 3),
        (m, "upper", "text", 4),
        (m, "lower1", "text", 5),
    ]
    corr = pytest.approx(-0.38968256, abs=1e-7)
    assert stats == [
        (f"{t}_l", "lower", 0.0, 8, -1.0, corr),
        (m, "expr", 0.0, 4, -1.0, 1.0),
        (m, "lower", 0.0, 8, -1.0, corr),
        (m, "lower1", 0.0, 8, -1.0, corr),
        (m, "upper", 0.0, 8, -1.0, corr),
    ]
    assert statistic == [
        (f"{t}_l", 1, 8, 2, 3, 664, 100),
        (m, 2, 8, 2, 3, 664, 100),
        (m, 3, 4, 2, 3, 97, 0),
        (m, 4, 8, 2, 3, 664, 100),
        (m, 5, 8, 2, 3, 664, 100),
    ]
    assert left == (0,)


@pytest.mark.backlog_fixed("RP-1342")
def test_an_excluded_bpchar_reports_the_exclusion(dsn: str) -> None:
    """An all-`=` EXCLUDE over an unsized `bpchar` is enforced through the
    trimmed expression index, and its violation is 23P01 on 15.20. Here it
    was 23505, the unique constraint's message."""
    table = f"ex_bp_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a bpchar, n int, exclude using btree (a with =))")
        try:
            c.execute(f"insert into {table} values ('m', 1)")
            with pytest.raises(psycopg.errors.ExclusionViolation) as e:
                c.execute(f"insert into {table} values ('m', 2)")
            assert e.value.diag.message_primary == (
                f'conflicting key value violates exclusion constraint "{table}_a_excl"'
            )
            assert e.value.diag.message_detail == (
                "Key (a)=(m) conflicts with existing key (a)=(m)."
            )
        finally:
            c.execute(f"drop table {table}")


@pytest.mark.backlog_fixed("RP-1343")
def test_a_written_bpchar_key_violation_names_its_column(dsn: str) -> None:
    """A duplicate unsized `bpchar` PRIMARY KEY's DETAIL names the column,
    `Key (a)=(k) already exists.` on 15.20. Here it named the stored
    field, `Key (_id)=(k)`, since the written-key layout keeps the key in
    `_id` and the value under the column's name."""
    table = f"pk_bp_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a bpchar primary key)")
        try:
            c.execute(f"insert into {table} values ('k')")
            with pytest.raises(psycopg.errors.UniqueViolation) as e:
                c.execute(f"insert into {table} values ('k')")
            assert e.value.diag.message_detail == "Key (a)=(k) already exists."
        finally:
            c.execute(f"drop table {table}")


@pytest.mark.backlog_fixed("RP-1340")
def test_a_unique_violation_shows_the_new_value_as_written(dsn: str) -> None:
    """Over an unsized `bpchar` holding `'k'`, inserting `'k  '` is refused,
    and 15.20's DETAIL shows the new row's value as written. Here it showed
    the storage index's key, trimmed: `Key (a)=(k) already exists.`"""
    table = f"uq_bp_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a bpchar unique, p bpchar primary key)")
        try:
            c.execute(f"insert into {table} values ('k', 'k')")
            with pytest.raises(psycopg.errors.UniqueViolation) as e:
                c.execute(f"insert into {table} values ('k  ', 'q')")
            assert e.value.diag.message_detail == "Key (a)=(k  ) already exists."
            with pytest.raises(psycopg.errors.UniqueViolation) as e:
                c.execute(f"insert into {table} values ('z', 'k  ')")
            assert e.value.diag.message_detail == "Key (p)=(k  ) already exists."
        finally:
            c.execute(f"drop table {table}")


@pytest.mark.backlog_fixed("RP-1341")
def test_a_composite_key_member_keeps_its_blanks(dsn: str) -> None:
    """A member of a composite PRIMARY KEY over an unsized `bpchar` keeps
    its value as written on 15.20 (`octet_length` 2 for `'a '`), while the
    key ignores the blanks. Here the member was stored trimmed inside `_id`."""
    table = f"ck_bp_{uuid.uuid4().hex[:8]}"
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute(f"create table {table} (a bpchar, b bpchar, primary key (a, b))")
        try:
            c.execute(f"insert into {table} values ('k', 'a ')")
            with pytest.raises(psycopg.errors.UniqueViolation) as e:
                c.execute(f"insert into {table} values ('k  ', 'a')")
            assert e.value.diag.message_detail == "Key (a, b)=(k  , a) already exists."
            got = c.execute(f"select octet_length(a), octet_length(b) from {table}").fetchall()
            assert got == [(1, 2)]
        finally:
            c.execute(f"drop table {table}")
