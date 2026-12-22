"""RP-1514: a table VACUUM or ANALYZE measured -- autovacuum's, at any moment
-- had its SERIALIZABLE scans lock all of it, where PostgreSQL locks the
pages and rows they read, so a write of any other row failed with a 40001.
It read as one serialization failure followed by false ones, and was never
SSI's bookkeeping: the scan could not be priced, and fell back to a
relation lock.

Every expected value was measured on a fresh private PostgreSQL 15.20
cluster (autovacuum off) with the same statements. The tables here turn
autovacuum off too: its launcher wakes every minute, and an ANALYZE of its
own between two rounds changed the plan a step measured (`40001 ok` after
VACUUM for `interval[]`, PR #3343's CI run 46525441454).
"""

from __future__ import annotations

from typing import Any

import psycopg
import pytest

from tests.backlog.test_rp_btree_gin_types import CONFLICTS, TYPES, _conflicts

#: A column beside the key, and its value in row `g`: types whose row widths
#: EXPLAIN's model does not size, and two it does.
COLUMNS = {
    "int4": "g",
    "text": "md5(g::text)",
    "numeric": "g::numeric / 7",
    "jsonb": "jsonb_build_object('a', g)",
    "json": "json_build_object('a', g)",
    "inet": "'10.0.0.1'::inet",
    "varbit": "g::bit(20)::varbit",
    "numeric[]": "array[g::numeric]",
    "date[]": "array[date '2000-01-01' + g]",
    "tsvector": "to_tsvector('simple', 'w' || g)",
    "int4range": "int4range(g, g + 5)",
}


@pytest.mark.backlog_fixed("RP-1514")
@pytest.mark.parametrize("measure", ["analyze", "vacuum"])
@pytest.mark.parametrize("name", sorted(TYPES))
def test_a_gin_scan_of_a_measured_table_locks_its_pages(
    rust_pg: Any, name: str, measure: str
) -> None:
    """The rounds after the table is measured fail as they do before it:
    here every one after an ANALYZE or a VACUUM was 40001."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        assert _conflicts(a, b, name, f"{measure} rp287_c") == CONFLICTS[name]


def _by_key(a: Any, b: Any, column: str, after: tuple[str, ...]) -> str:
    """Each session reads one row by its key and updates another, none of
    them the other session's."""
    try:
        a.execute(
            f"create table rp1514_k (id int primary key, n int, c {column})"
            " with (autovacuum_enabled = off)"
        )
        a.execute(
            f"insert into rp1514_k select g, 0, {COLUMNS[column]} from generate_series(1, 5000) g"
        )
        for s in after:
            a.execute(s)
        for s in (a, b):
            s.execute("begin isolation level serializable")
        a.execute("select n from rp1514_k where id = 10")
        b.execute("select n from rp1514_k where id = 4000")
        try:
            a.execute("update rp1514_k set n = 1 where id = 1000")
            b.execute("update rp1514_k set n = 1 where id = 3000")
            a.execute("commit")
            b.execute("commit")
        except psycopg.Error as e:
            return str(e.sqlstate)
        finally:
            a.execute("rollback")
            b.execute("rollback")
        return "ok"
    finally:
        a.execute("drop table if exists rp1514_k")


@pytest.mark.backlog_fixed("RP-1514")
@pytest.mark.parametrize("measure", ["analyze", "vacuum", "vacuum analyze"])
@pytest.mark.parametrize("column", sorted(COLUMNS))
def test_a_key_lookup_in_a_measured_table_locks_its_row(
    rust_pg: Any, column: str, measure: str
) -> None:
    """PostgreSQL 15.20 commits both. Here one column of a type whose width
    EXPLAIN does not model (`numeric`, `jsonb`, ...) made every lookup of
    the table lock all of it once it was measured."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        assert _by_key(a, b, column, (f"{measure} rp1514_k",)) == "ok"


@pytest.mark.backlog_fixed("RP-1514")
def test_a_key_lookup_beside_extended_statistics_locks_its_row(rust_pg: Any) -> None:
    """PostgreSQL 15.20 commits both: extended statistics, which EXPLAIN's
    model does not read, made such a lookup lock the whole table too."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        after = ("create statistics rp1514_st on id, n from rp1514_k", "analyze rp1514_k")
        assert _by_key(a, b, "int4", after) == "ok"


#: A type, the value of row `g`, and what inserting row 5's and row 700's
#: array does to a scan `&&` five rare elements of a table never measured,
#: vacuumed, and analysed. ANALYZE finds each element rare, so most types
#: get an index scan; `bit` and `money`, which no hash opclass covers, have
#: no element statistics. VACUUM counts the index's pages and entries, which
#: price it out for `inet` and `timetz`.
CHOSEN: dict[str, tuple[str, str, str, str]] = {
    "int4[]": ("{g}", "40001 40001", "40001 40001", "ok ok"),
    "float8[]": ("{g}::float8 / 3", "40001 40001", "40001 40001", "ok ok"),
    "numeric[]": (
        "({g}::int8 * 7919)::numeric / 100",
        "40001 40001",
        "40001 40001",
        "ok ok",
    ),
    "date[]": ("date '2000-01-01' + {g}", "40001 40001", "40001 40001", "ok ok"),
    "timestamp[]": (
        "timestamp '2000-01-01' + {g} * interval '1 hour'",
        "40001 40001",
        "40001 40001",
        "ok ok",
    ),
    "interval[]": (
        "((({g}::bigint * 7919) % 2000003) || ' seconds')::interval",
        "40001 40001",
        "40001 40001",
        "ok ok",
    ),
    "timetz[]": (
        "(make_time({g} % 24, {g} % 60, ({g} % 60)::float8)::text || '+' || ({g} % 13))::timetz",
        "ok ok",
        "40001 40001",
        "ok ok",
    ),
    "cidr[]": (TYPES["cidr"][1], "40001 40001", "40001 40001", "ok ok"),
    "inet[]": (TYPES["inet"][1], "ok ok", "40001 40001", "ok ok"),
    "bit(40)[]": (TYPES["bit"][1], "40001 40001", "40001 40001", "40001 40001"),
    "money[]": (TYPES["money"][1], "40001 40001", "40001 40001", "40001 40001"),
}


def _chosen(a: Any, b: Any, typ: str, measure: str | None) -> str:
    value = CHOSEN[typ][0]

    def literal(*rows: int) -> str:
        items = ", ".join(value.replace("{g}", str(g)) for g in rows)
        return a.execute(f"select array[{items}]::{typ}::text").fetchone()[0]

    try:
        a.execute(f"create table rp1514_c (a {typ}) with (autovacuum_enabled = off)")
        a.execute("create table rp1514_o (n int)")
        a.execute("create index rp1514_ci on rp1514_c using gin (a) with (fastupdate = off)")
        a.execute(
            f"insert into rp1514_c select array[{value.replace('{g}', 'g')}]::{typ}"
            " from generate_series(1, 3000) g"
        )
        if measure is not None:
            a.execute(f"{measure} rp1514_c")
        scanned = literal(*range(1230, 1235))
        out = []
        for g in (5, 700):
            inserted = literal(g)
            for s in (a, b):
                s.execute("begin isolation level serializable")
            a.execute(f"select * from rp1514_c where a && '{scanned}'::{typ}")
            b.execute("select * from rp1514_o")
            outcome = "ok"
            try:
                b.execute(f"insert into rp1514_c values ('{inserted}')")
                b.execute("commit")
                a.execute("insert into rp1514_o values (1)")
                a.execute("commit")
            except psycopg.Error as e:
                outcome = str(e.sqlstate)
            finally:
                a.execute("rollback")
                b.execute("rollback")
            out.append(outcome)
        return " ".join(out)
    finally:
        a.execute("drop table if exists rp1514_c, rp1514_o")


@pytest.mark.backlog_fixed("RP-1514")
@pytest.mark.parametrize("typ", sorted(CHOSEN))
def test_element_statistics_choose_the_scan(rust_pg: Any, typ: str) -> None:
    """With the planner's default settings, what the table's measured
    statistics say picks a sequential scan, which locks the table, or the
    index, which locks its pages."""
    with rust_pg.connect() as a, rust_pg.connect() as b:
        got = tuple(_chosen(a, b, typ, m) for m in (None, "vacuum", "analyze"))
    assert got == CHOSEN[typ][1:]


@pytest.mark.backlog_fixed("RP-1519")
def test_an_array_qual_of_a_vacuumed_table_is_estimated(rust_pg: Any) -> None:
    """A table vacuumed and never analysed has no `pg_statistic` row, so
    `arraycontsel` takes its defaults. Here EXPLAIN printed
    `cost=0.00..0.00 rows=0 width=0`."""
    quals = ("a @> '{7}'", "a && '{7,1234}'", "a <@ '{7,1234}'")
    with rust_pg.connect() as a:
        a.execute("create table rp1514_e (a int4[])")
        try:
            a.execute(
                "insert into rp1514_e select array[g % 50, g] from generate_series(1, 3000) g"
            )
            a.execute("vacuum rp1514_e")
            got = [
                a.execute(f"explain select * from rp1514_e where {q}").fetchone()[0] for q in quals
            ]
        finally:
            a.execute("drop table rp1514_e")
    assert got == [
        f"Seq Scan on rp1514_e  (cost=0.00..60.50 rows={n} width=32)" for n in (15, 30, 15)
    ]


@pytest.mark.backlog_fixed("RP-1520")
@pytest.mark.parametrize(
    ("typ", "value", "pages"),
    [
        ("int4[]", "array[g, g + 1]", [17, 43, 43, 69, 69]),
        ("text[]", "array[md5(g::text)]", [22, 65, 65, 92, 92]),
    ],
)
def test_vacuum_with_nothing_dead_cleans_a_gin_index_up(
    rust_pg: Any, typ: str, value: str, pages: list[int]
) -> None:
    """`ginvacuumcleanup` runs at every VACUUM: it moves the pending list
    into the tree. Here a VACUUM that found no dead row left the index as
    it was, its metapage's statistics too."""
    got = []
    with rust_pg.connect() as a:
        a.execute(f"create table rp1514_p (a {typ})")
        try:
            a.execute("create index rp1514_pi on rp1514_p using gin (a)")
            for s in (
                f"insert into rp1514_p select {value} from generate_series(1, 3000) g",
                "vacuum rp1514_p",
                f"insert into rp1514_p select {value} from generate_series(3001, 6000) g",
                "vacuum rp1514_p",
                "vacuum rp1514_p",
            ):
                a.execute(s)
                got.append(a.execute("select pg_relation_size('rp1514_pi') / 8192").fetchone()[0])
        finally:
            a.execute("drop table rp1514_p")
    assert got == pages


@pytest.mark.backlog_fixed("RP-1518")
def test_tied_elements_past_the_mcelem_cutoff_are_postgresqls(rust_pg: Any) -> None:
    """2,951 elements are each in one array, and ANALYZE keeps 1,000
    elements in all: which tied ones is the order PostgreSQL's hash table
    and `qsort` leave them in. Its `1234` is kept, so the estimate is 61
    rows; the server kept the least keys, and estimated 60."""
    with rust_pg.connect() as a:
        a.execute("create table rp1514_t (a int4[])")
        try:
            a.execute(
                "insert into rp1514_t select array[g % 50, g] from generate_series(1, 3000) g"
            )
            a.execute("analyze rp1514_t")
            got = a.execute("explain select * from rp1514_t where a && '{7,1234}'").fetchone()[0]
        finally:
            a.execute("drop table rp1514_t")
    assert got == "Seq Scan on rp1514_t  (cost=0.00..60.50 rows=61 width=29)"


@pytest.mark.backlog_fixed("RP-1518")
def test_tied_elements_kept_are_postgresqls_whole_list(rust_pg: Any) -> None:
    """Every one of the 1,000 elements ANALYZE keeps is PostgreSQL 15.20's:
    the 50 shared ones, then 950 singletons in its hash table's order
    (56, 62, 63, ..., 3000). Pinned by the digest of `most_common_elems`'
    text as PostgreSQL printed it."""
    import hashlib

    with rust_pg.connect() as a:
        a.execute("create table rp1518_t (a int4[])")
        try:
            a.execute(
                "insert into rp1518_t select array[g % 50, g] from generate_series(1, 3000) g"
            )
            a.execute("analyze rp1518_t")
            got = a.execute(
                "select most_common_elems::text from pg_stats where tablename = 'rp1518_t'"
            ).fetchone()[0]
        finally:
            a.execute("drop table rp1518_t")
    elems = got.strip("{}").split(",")
    assert len(elems) == 1000
    assert elems[48:53] == ["48", "49", "56", "62", "63"]
    assert elems[-3:] == ["2992", "2997", "3000"]
    assert (
        hashlib.sha256(got.encode()).hexdigest()
        == "511ced56b98ebe38c4a031977a3a169684a19a938e1e6da8512fba55d5578fb7"
    )
