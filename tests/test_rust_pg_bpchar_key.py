"""A `bpchar` PRIMARY KEY on the Rust PostgreSQL server: keyed by the value
with its trailing blanks trimmed, while the row keeps the value as written
(RP-693, steps 1-3); and since step 5 every unsized `bpchar` column keeps
its value as written, its UNIQUE, CREATE INDEX, foreign keys, DISTINCT and
grouping comparing it without the blanks.

PostgreSQL compares `bpchar` with `bpchareq` / `bcTruelen`, which ignore
trailing blanks, so `'k'` and `'k  '` are the same key; but an unsized
`bpchar` column keeps the value as written, and `octet_length` sees the
blanks. This server stored the value in `_id` with the blanks trimmed, so the
key was right and the value lost its blanks. A table created now keeps the
value under the column's own field and derives `_id` from it, trimmed (Joe,
2026-11-18). A table created before keeps the old layout and its answers.

COPY wrote a `bpchar` key untrimmed into `_id`, so a later `'w'` did not
collide with a copied `'w  '`, for a `char(n)`, a composite and an unsized
key alike; every write now trims the key.

Every expected answer was measured on PostgreSQL 15.19 (2026-11-18).

Skipped unless `secantusd-pg` has been built; CI's `pg-oracle` lane builds it
and names this file.
"""

from __future__ import annotations

import re
import signal
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path

import pytest

from tests.server_pipes import drain, watch_server

psycopg = pytest.importorskip("psycopg")

REPO = Path(__file__).resolve().parents[1]
BINARY = (
    REPO
    / "crates"
    / "secantus-pg"
    / "target"
    / "debug"
    / ("secantusd-pg.exe" if sys.platform == "win32" else "secantusd-pg")
)

pytestmark = pytest.mark.skipif(
    not BINARY.exists(),
    reason=f"{BINARY.relative_to(REPO)} not built (cargo build in crates/secantus-pg)",
)


#: A clean stop, as `tests/test_rust_pgserver_slice.py` makes one: on
#: Windows `terminate()` is TerminateProcess, a crash, which in the suite's
#: unsynced test storage loses the last commits a restart test reads back.
#: The server takes CTRL_BREAK there (sent to its own process group, so it
#: does not reach pytest) and SIGTERM elsewhere.
_WINDOWS = sys.platform == "win32"
_SPAWN_KWARGS: dict[str, object] = (
    {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if _WINDOWS else {}
)
_STOP_SIGNAL = signal.CTRL_BREAK_EVENT if _WINDOWS else signal.SIGTERM


class _Server:
    def __init__(self, home: Path) -> None:
        self.home = home
        self.proc: subprocess.Popen[str] | None = None
        self.port = ""

    def start(self) -> None:
        self.proc = subprocess.Popen(
            [str(BINARY), str(self.home), "127.0.0.1:0", "--trust-unknown-users"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            **_SPAWN_KWARGS,
        )
        watch_server(self.proc, str(self.home))
        line = self.proc.stdout.readline() if self.proc.stdout else ""
        match = re.search(r"listening on \S+:(\d+)", line)
        assert match, f"secantusd-pg did not start: {line!r}"
        drain(self.proc)
        self.port = match.group(1)

    def connect(self) -> psycopg.Connection:
        return psycopg.connect(
            f"host=127.0.0.1 port={self.port} dbname=postgres user=probe",
            autocommit=True,
            connect_timeout=10,
        )

    def stop(self) -> None:
        if self.proc is None:
            return
        self.proc.send_signal(_STOP_SIGNAL)
        try:
            self.proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=30)
        self.proc = None


@pytest.fixture
def server(tmp_path: Path) -> Iterator[_Server]:
    s = _Server(tmp_path / "home")
    s.start()
    try:
        yield s
    finally:
        s.stop()


@pytest.fixture
def connection(server: _Server) -> Iterator[psycopg.Connection]:
    with server.connect() as conn:
        yield conn


def _rows(c: psycopg.Connection, q: str, params: tuple[object, ...] | None = None) -> list:
    return [tuple(r) for r in c.execute(q, params).fetchall()]


def _copy(c: psycopg.Connection, table: str, text: str) -> None:
    with c.cursor().copy(f"copy {table} from stdin") as cp:
        cp.write(text)


def test_a_bpchar_primary_key_keeps_the_value_as_written(
    connection: psycopg.Connection,
) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute("insert into p values ('k  ', 1), ('m', 2)")
    assert _rows(c, "select a, octet_length(a), b from p order by b") == [
        ("k  ", 3, 1),
        ("m", 1, 2),
    ]
    # The key ignores the blanks, both ways round.
    for dup in ("'k'", "'m '"):
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute(f"insert into p values ({dup}, 9)")
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into p select 'k ', 9")


def test_equality_finds_the_row_whatever_its_blanks(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute("insert into p values ('k  ', 1), ('m', 2)")
    for where in (
        "a = 'k'",
        "a = 'k '::bpchar",
        "a in ('k', 'zz')",
        "a = 'k'::text",
        "a::text = 'k'",
    ):
        assert _rows(c, f"select octet_length(a), b from p where {where}") == [(3, 1)], where
    assert _rows(c, "select octet_length(a), b from p where a > 'k'") == [(1, 2)]
    # A parameter, prepared (the extended protocol's point lookup).
    for _ in range(2):
        assert _rows(c, "select octet_length(a), b from p where a = %s", ("k",)) == [(3, 1)]
    assert _rows(c, "select b from p where a = %s::bpchar", ("m   ",)) == [(2,)]


def test_on_conflict_arbitrates_on_the_trimmed_key(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute("insert into p values ('k  ', 1)")
    assert _rows(
        c,
        "insert into p values ('k ', 5) on conflict (a) do update set b = excluded.b "
        "returning octet_length(a), b",
    ) == [(3, 5)]
    assert _rows(c, "insert into p values ('k', 6) on conflict do nothing returning b") == []
    assert _rows(c, "select a, b from p") == [("k  ", 5)]


def test_update_and_delete_move_the_key(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute("insert into p values ('k  ', 1), ('m', 2)")
    assert _rows(c, "update p set b = 7 where a = 'k' returning octet_length(a), b") == [(3, 7)]
    assert _rows(c, "update p set a = 'q   ' where b = 2 returning octet_length(a), b") == [(4, 2)]
    assert _rows(c, "select octet_length(a), b from p where a = 'q'") == [(4, 2)]
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into p values ('q', 0)")
    # The old key is free again.
    c.execute("insert into p values ('m', 3)")
    assert _rows(c, "delete from p where a = 'k   ' returning octet_length(a)") == [(3,)]
    assert _rows(c, "select a, b from p order by b") == [("q   ", 2), ("m", 3)]


def test_a_before_trigger_rewriting_the_key(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute(
        "create function pad() returns trigger language plpgsql as "
        "$$ begin new.a := new.a || '  '; return new; end $$"
    )
    c.execute("create trigger tg before insert or update on p for each row execute function pad()")
    assert _rows(c, "insert into p values ('t', 6) returning octet_length(a)") == [(3,)]
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into p values ('t', 7)")
    assert _rows(c, "update p set b = 8 where a = 't' returning octet_length(a), b") == [(3, 8)]


def test_foreign_keys_match_the_trimmed_key(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute("insert into p values ('x  ', 1), ('z ', 3)")
    c.execute("create table ch (r char(3) references p on delete cascade on update cascade, n int)")
    c.execute("insert into ch values ('x', 10), ('z', 30)")
    with pytest.raises(psycopg.errors.ForeignKeyViolation):
        c.execute("insert into ch values ('zz', 0)")
    assert _rows(c, "update p set a = 'w ' where b = 3 returning octet_length(a)") == [(2,)]
    assert _rows(c, "select r, n from ch order by n") == [("x  ", 10), ("w  ", 30)]
    assert _rows(c, "delete from p where a = 'x' returning octet_length(a)") == [(3,)]
    assert _rows(c, "select r, n from ch order by n") == [("w  ", 30)]


def test_copy_keeps_the_value_and_trims_the_key(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    _copy(c, "p", "w  \t11\n")
    assert _rows(c, "select octet_length(a), b from p") == [(3, 11)]
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into p values ('w', 2)")


@pytest.mark.parametrize(
    "ddl, row, dup",
    [
        # A key added by ALTER TABLE keeps the trimmed layout.
        (
            "create table p (a bpchar, b int); alter table p add primary key (a)",
            "w  \t1\n",
            "('w', 2)",
        ),
        ("create table p (a char(3) primary key, b int)", "w \t1\n", "('w', 2)"),
        (
            "create table p (a bpchar, b char(2), primary key (a, b))",
            "w  \tb \n",
            "('w', 'b')",
        ),
    ],
    ids=["altered-unsized", "char3", "composite"],
)
def test_copy_trims_every_bpchar_key(
    connection: psycopg.Connection, ddl: str, row: str, dup: str
) -> None:
    c = connection
    for q in ddl.split("; "):
        c.execute(q)
    _copy(c, "p", row)
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute(f"insert into p values {dup}")
    assert _rows(c, "select count(*) from p") == [(1,)]


def test_dropping_the_key_keeps_the_values(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar primary key, b int)")
    c.execute("insert into p values ('v   ', 1), ('y', 2)")
    c.execute("alter table p drop constraint p_pkey")
    assert _rows(c, "select a, octet_length(a), b from p order by b") == [
        ("v   ", 4, 1),
        ("y", 1, 2),
    ]
    c.execute("insert into p values ('y', 9)")
    assert _rows(c, "select count(*) from p where a = 'y'") == [(2,)]


def test_the_layout_survives_a_restart(server: _Server) -> None:
    with server.connect() as c:
        c.execute("create table p (a bpchar primary key, b int)")
        c.execute("insert into p values ('x  ', 1)")
    server.stop()
    server.start()
    with server.connect() as c:
        assert _rows(c, "select a, octet_length(a) from p where a = 'x'") == [("x  ", 3)]
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into p values ('x', 2)")


# Step 2 (RP-693): a UNIQUE over an unsized `bpchar` is a storage unique index
# over a hidden field holding the value with its trailing blanks trimmed --
# PostgreSQL's btree over `bpcharcmp` (Joe, 2026-11-18). Measured on 15.19.


def test_a_bpchar_unique_constraint_ignores_trailing_blanks(
    connection: psycopg.Connection,
) -> None:
    c = connection
    c.execute("create table u1 (a bpchar unique, b int)")
    c.execute("insert into u1 values ('k  ', 1)")
    with pytest.raises(psycopg.errors.UniqueViolation) as e:
        c.execute("insert into u1 values ('k', 2)")
    assert e.value.diag.constraint_name == "u1_a_key"
    assert e.value.diag.message_detail == "Key (a)=(k) already exists."
    # NULLs stay distinct.
    c.execute("insert into u1 values (null, 3), (null, 4)")
    assert _rows(c, "select indexdef from pg_indexes where tablename = 'u1'") == [
        ("CREATE UNIQUE INDEX u1_a_key ON public.u1 USING btree (a)",)
    ]


def test_on_conflict_on_a_bpchar_unique_arbitrates_on_the_trimmed_key(
    connection: psycopg.Connection,
) -> None:
    c = connection
    c.execute("create table u1 (a bpchar unique, b int)")
    c.execute("insert into u1 values ('k  ', 1)")
    c.execute("insert into u1 values ('k ', 3) on conflict (a) do update set b = excluded.b")
    # PostgreSQL's row keeps `octet_length(a)` 3: the write keeps the blanks
    # only at step 5.
    assert _rows(c, "select b from u1") == [(3,)]
    assert _rows(c, "insert into u1 values ('k', 6) on conflict do nothing returning b") == []


def test_a_bpchar_unique_index_and_a_composite_unique(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table u2 (a bpchar, b int)")
    c.execute("create unique index u2i on u2 (a)")
    c.execute("insert into u2 values ('k', 1)")
    with pytest.raises(psycopg.errors.UniqueViolation) as e:
        c.execute("insert into u2 values ('k  ', 2)")
    assert e.value.diag.constraint_name == "u2i"
    c.execute("create table u3 (a bpchar, c int, unique (a, c))")
    c.execute("insert into u3 values ('z', 1), ('z ', 2)")
    with pytest.raises(psycopg.errors.UniqueViolation) as e:
        c.execute("insert into u3 values ('z ', 1)")
    assert e.value.diag.constraint_name == "u3_a_c_key"
    assert _rows(
        c, "select indexdef from pg_indexes where tablename in ('u2', 'u3') order by 1"
    ) == [
        ("CREATE UNIQUE INDEX u2i ON public.u2 USING btree (a)",),
        ("CREATE UNIQUE INDEX u3_a_c_key ON public.u3 USING btree (a, c)",),
    ]


def test_copy_and_an_added_unique_collide_on_the_trimmed_key(server: _Server) -> None:
    with server.connect() as c:
        c.execute("create table u (a bpchar unique, b int)")
        _copy(c, "u", "w  \t1\n")
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into u values ('w', 2)")
        c.execute("create table v (a bpchar, b int)")
        c.execute("insert into v values ('q', 1), ('r', 2)")
        c.execute("alter table v add unique (a)")
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into v values ('q ', 3)")
    server.stop()
    server.start()
    with server.connect() as c:
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into u values ('w ', 3)")
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into v values ('r  ', 3)")
        assert _rows(c, "select count(*) from u") == [(1,)]


@pytest.mark.parametrize("ddl", ["create unique index xi on x (a)", "alter table x add unique (a)"])
def test_a_bpchar_unique_over_rows_differing_only_in_blanks_is_refused(
    connection: psycopg.Connection, ddl: str
) -> None:
    # COPY keeps a non-key `bpchar` cell's blanks, so the rows differ only in
    # them; the build reports the row stored first, as written.
    c = connection
    c.execute("create table x (a bpchar, b int)")
    _copy(c, "x", "k  \t1\n")
    c.execute("insert into x values ('k', 2)")
    with pytest.raises(psycopg.errors.UniqueViolation) as e:
        c.execute(ddl)
    assert e.value.diag.message_primary.startswith("could not create unique index")
    assert e.value.diag.message_detail == "Key (a)=(k  ) is duplicated."
    assert _rows(c, "select count(*) from pg_indexes where tablename = 'x'") == [(0,)]


# Step 3: ON CONFLICT over a `bpchar` UNIQUE arbitrates on the trimmed key,
# whatever blanks the stored row kept. COPY keeps a non-key cell's blanks, so
# the stored `'w  '` differs from the proposed `'w'` in them alone. Each
# statement after a COPY is preceded by another, as the COPY's xid is still
# running until one ends it (RP-1069).


def _copied(c: psycopg.Connection, ddl: list[str], table: str, text: str) -> None:
    for d in ddl:
        c.execute(d)
    _copy(c, table, text)
    c.execute("select 1")


def test_on_conflict_on_a_bpchar_unique_finds_a_row_kept_with_blanks(
    connection: psycopg.Connection,
) -> None:
    c = connection
    _copied(c, ["create table u (a bpchar unique, b int)"], "u", "w  \t1\n")
    assert _rows(c, "insert into u values ('w', 4) on conflict (a) do nothing returning b") == []
    assert _rows(
        c,
        "insert into u values ('w', 2) on conflict (a) do update set b = excluded.b "
        "returning a, octet_length(a), b",
    ) == [("w  ", 3, 2)]
    assert _rows(
        c,
        "insert into u values ('w ', 3) on conflict on constraint u_a_key "
        "do update set b = excluded.b returning a, octet_length(a), b",
    ) == [("w  ", 3, 3)]
    assert _rows(c, "select a, octet_length(a), b from u") == [("w  ", 3, 3)]


def test_on_conflict_on_a_composite_bpchar_unique(connection: psycopg.Connection) -> None:
    c = connection
    _copied(c, ["create table v (a bpchar, c int, b int, unique (a, c))"], "v", "z  \t1\t1\n")
    assert _rows(
        c,
        "insert into v values ('z', 1, 2) on conflict (a, c) do update set b = excluded.b "
        "returning octet_length(a), b",
    ) == [(3, 2)]
    # Another `c` is another key.
    assert _rows(
        c, "insert into v values ('z', 2, 5) on conflict (a, c) do nothing returning b"
    ) == [(5,)]


@pytest.mark.parametrize("where", ["", " where b > 0"])
def test_on_conflict_infers_a_bpchar_unique_index(
    connection: psycopg.Connection, where: str
) -> None:
    c = connection
    _copied(
        c,
        ["create table w (a bpchar, b int)", f"create unique index wi on w (a){where}"],
        "w",
        "y \t1\n",
    )
    assert _rows(
        c,
        f"insert into w values ('y', 2) on conflict (a){where} do update set b = excluded.b "
        "returning octet_length(a), b",
    ) == [(2, 2)]


# Step 4: an `=` over a `bpchar` key reads the trimmed key -- `_id` for the
# PRIMARY KEY, the expression index's field for a UNIQUE -- so it is an index
# scan, and every comparison there is `bpchareq` / `bpcharlt` (blanks
# ignored), or a text comparison of `a::text` against a `text` constant.


@pytest.mark.parametrize(
    ("ddl", "index"), [("a bpchar primary key", "t_pkey"), ("a bpchar unique", "t_a_key")]
)
def test_an_indexed_equality_reads_the_trimmed_key(
    connection: psycopg.Connection, ddl: str, index: str
) -> None:
    c = connection
    c.execute(f"create table t ({ddl}, b int)")
    c.execute("insert into t select 'k'||i, i from generate_series(1, 2000) i")
    c.execute("insert into t values ('m', -2)")
    _copy(c, "t", "k  \t-1\n")
    c.execute("analyze t")
    plan = [r[0] for r in c.execute("explain (costs off) select b from t where a = 'k'")]
    assert plan == [f"Index Scan using {index} on t", "  Index Cond: (a = 'k'::bpchar)"]
    for where, want in (
        ("a = 'k'", [(-1,)]),
        ("a = 'k  '::bpchar", [(-1,)]),
        ("a in ('k', 'zz')", [(-1,)]),
        ("a = 'k'::text", [(-1,)]),
        ("a = 'k '::text", []),
        ("a < 'k '", []),
        ("a <> 'k' and b < 0", [(-2,)]),
    ):
        assert _rows(c, f"select b from t where {where} order by b") == want, where
    assert _rows(c, "select count(*)::int from t where a > 'k1999'") == [(890,)]
    assert _rows(c, "select b from t where a = %s::bpchar", ("k   ",)) == [(-1,)]
    assert _rows(c, "select b from t where a = %s::text", ("k ",)) == []
    c.execute("update t set b = -10 where a = 'k '")
    c.execute("delete from t where a = 'm   '")
    assert _rows(c, "select octet_length(a), b from t where b < 0") == [(3, -10)]


def test_a_char_n_column_is_estimated_from_its_statistics(
    connection: psycopg.Connection,
) -> None:
    """A comparison of a `char(5)` column with a constant is estimated
    from ANALYZE's statistics, keyed trimmed as `bpcharcmp` compares, and a
    range places the constant between the histogram's bounds padded to the
    declared length, as `convert_string_datum` reads their datums (RP-1070).
    The estimates were unpriced (`cost=0.00..0.00 rows=0 width=0`), and an
    `=` on the primary key ANDed with a filter a Seq Scan. Measured on
    PostgreSQL 15.20, C.UTF-8 (2026-11-29)."""
    c = connection
    c.execute("create table ck (c char(5) primary key, b int)")
    c.execute("create table cr (c char(5), b int)")
    try:
        for t in ("ck", "cr"):
            c.execute(f"insert into {t} select 'x'||i, i from generate_series(1, 2000) i")
            c.execute(f"analyze {t}")

        def plan(q: str) -> list[str]:
            return [r[0] for r in c.execute(f"explain {q}")]

        assert plan("select b from ck where c = 'x1'") == [
            "Index Scan using ck_pkey on ck  (cost=0.28..8.29 rows=1 width=4)",
            "  Index Cond: (c = 'x1'::bpchar)",
        ]
        assert plan("select b from ck where c = 'x1' and b < 0") == [
            "Index Scan using ck_pkey on ck  (cost=0.28..8.30 rows=1 width=4)",
            "  Index Cond: (c = 'x1'::bpchar)",
            "  Filter: (b < 0)",
        ]
        # An unsized `bpchar` would read 540 and 1119: the bounds' blanks
        # move the constant's place in its bin.
        assert plan("select b from cr where c > 'x5'") == [
            "Seq Scan on cr  (cost=0.00..36.00 rows=544 width=4)",
            "  Filter: (c > 'x5'::bpchar)",
        ]
        assert plan("select b from cr where c < 'x2'") == [
            "Seq Scan on cr  (cost=0.00..36.00 rows=1115 width=4)",
            "  Filter: (c < 'x2'::bpchar)",
        ]
    finally:
        c.execute("drop table ck, cr")


def test_an_unsized_bpchar_column_keeps_its_blanks(connection: psycopg.Connection) -> None:
    """RP-693 step 5: a plain unsized `bpchar` column stores the value as
    written, and every comparison, DISTINCT, grouping and join still ignores
    the trailing blanks (`bpchareq`). This server had stored it trimmed."""
    c = connection
    c.execute("create table p (a bpchar, n int)")
    c.execute("insert into p values ('xy ', 1), ('xy', 2), ('z', 3)")
    _copy(c, "p", "xy  \t4\n")
    assert _rows(c, "select n, octet_length(a) from p order by n") == [
        (1, 3),
        (2, 2),
        (3, 1),
        (4, 4),
    ]
    for where, want in (
        ("a = 'xy'", [(1,), (2,), (4,)]),
        ("a = 'xy  '", [(1,), (2,), (4,)]),
        ("a in ('xy', 'q')", [(1,), (2,), (4,)]),
        ("a::text = 'xy'", [(1,), (2,), (4,)]),
        ("a < 'xz'", [(1,), (2,), (4,)]),
        ("a = 'xy' and n > 1", [(2,), (4,)]),
        ("a = any(array['xy', 'z']::bpchar[])", [(1,), (2,), (3,), (4,)]),
    ):
        assert _rows(c, f"select n from p where {where} order by n") == want, where
    assert _rows(c, "select distinct a from p order by 1") == [("xy ",), ("z",)]
    assert _rows(c, "select a, count(*)::int from p group by a order by 1") == [
        ("xy ", 3),
        ("z", 1),
    ]
    assert _rows(c, "select distinct on (a) a, n from p order by a, n desc") == [
        ("xy  ", 4),
        ("z", 3),
    ]
    assert _rows(c, "select p.n, q.n from p join p q on p.a = q.a where p.n = 1 order by 2") == [
        (1, 1),
        (1, 2),
        (1, 4),
    ]
    # `bpchar_smaller` keeps the value it holds on a tie.
    assert _rows(c, "select max(a), min(a), count(distinct a)::int from p") == [("z", "xy ", 2)]
    assert _rows(c, "update p set a = a || '  ' where n = 3 returning octet_length(a)") == [(3,)]
    c.execute("create table ct as select 'xy '::bpchar a, 'q '::varchar v")
    assert _rows(c, "select octet_length(a), octet_length(v) from ct") == [(3, 2)]
    c.execute("create table c3 (a char(3))")
    c.execute("insert into c3 values ('ab ')")
    assert _rows(c, "select octet_length(a), a = 'ab' from c3") == [(3, True)]


def test_a_default_and_an_added_column_keep_their_blanks(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table d (a bpchar default 'x  ', n int)")
    c.execute("insert into d (n) values (1)")
    c.execute("insert into d values (default, 2)")
    c.execute("alter table d add column c bpchar default 'd  '")
    assert _rows(c, "select n, octet_length(a), octet_length(c) from d order by n") == [
        (1, 3, 3),
        (2, 3, 3),
    ]


def test_every_unique_over_an_unsized_bpchar_ignores_the_blanks(
    connection: psycopg.Connection,
) -> None:
    c = connection
    for ddl in (
        "create table u (a bpchar unique, n int)",
        "create table u (a bpchar unique deferrable initially deferred, n int)",
        "create table u (a bpchar unique deferrable, n int)",
        "create table u (a bpchar, n int, unique nulls not distinct (a))",
        "create table u (a bpchar, n int, unique (a, n))",
    ):
        c.execute(ddl)
        c.execute("insert into u values ('m ', 1)")
        with pytest.raises(psycopg.errors.UniqueViolation):
            c.execute("insert into u values ('m', 1)")
        c.execute("drop table u")
    c.execute("create table u (a bpchar, n int)")
    c.execute("create unique index u_a on u (a) where n > 0")
    c.execute("insert into u values ('m ', 1)")
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into u values ('m', 2)")
    c.execute("insert into u values ('m', -1)")
    c.execute("create table oc (a bpchar unique, n int)")
    c.execute("insert into oc values ('m ', 1)")
    assert _rows(
        c,
        "insert into oc values ('m', 3) on conflict (a) do update set n = 30 "
        "returning octet_length(a), n",
    ) == [(2, 30)]
    assert _rows(
        c,
        "insert into oc values ('m', 3) on conflict (a) do update set a = 'mm  ' "
        "returning octet_length(a), n",
    ) == [(4, 30)]


def test_foreign_keys_over_columns_keeping_their_blanks(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table fp (a bpchar primary key)")
    c.execute("insert into fp values ('x  ')")
    c.execute("create table fc (r bpchar references fp on delete cascade on update cascade, n int)")
    c.execute("insert into fc values ('x', 1), ('x ', 2)")
    with pytest.raises(psycopg.errors.ForeignKeyViolation):
        c.execute("insert into fc values ('y ', 3)")
    assert _rows(c, "select n, octet_length(r) from fc order by n") == [(1, 1), (2, 2)]
    assert _rows(c, "update fp set a = 'w ' returning octet_length(a)") == [(2,)]
    # The cascade writes the parent's new value as written.
    assert _rows(c, "select n, r, octet_length(r) from fc order by n") == [
        (1, "w ", 2),
        (2, "w ", 2),
    ]
    c.execute("delete from fp where a = 'w'")
    assert _rows(c, "select count(*)::int from fc") == [(0,)]
    c.execute("create table fu (a bpchar unique, n int)")
    c.execute("insert into fu values ('u  ', 1)")
    c.execute("create table fuc (r bpchar references fu (a), n int)")
    c.execute("insert into fuc values ('u', 1), ('u ', 2)")
    with pytest.raises(psycopg.errors.ForeignKeyViolation):
        c.execute("insert into fuc values ('v', 3)")


def test_a_key_added_and_dropped_over_a_column_keeping_its_blanks(
    connection: psycopg.Connection,
) -> None:
    c = connection
    c.execute("create table ap (a bpchar, b int)")
    c.execute("insert into ap values ('k  ', 1), ('j', 2)")
    c.execute("alter table ap add primary key (a)")
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into ap values ('k', 3)")
    assert _rows(c, "select octet_length(a), b from ap order by b") == [(3, 1), (1, 2)]
    assert _rows(c, "select b from ap where a = 'k'") == [(1,)]
    c.execute("alter table ap drop constraint ap_pkey")
    c.execute("insert into ap values ('k ', 4)")
    assert _rows(c, "select b, octet_length(a) from ap where a = 'k' order by b") == [
        (1, 3),
        (4, 2),
    ]


def test_a_plain_index_on_an_unsized_bpchar_keys_it_trimmed(
    connection: psycopg.Connection,
) -> None:
    """A CREATE INDEX on an unsized `bpchar` is a btree over `bpcharcmp`:
    `a = 'k'` is an Index Scan that finds `'k  '` (15.19)."""
    c = connection
    c.execute("create table o (a bpchar, n int)")
    c.execute("create index o_a on o (a)")
    c.execute("insert into o values (E'xy\\t', 1), ('xy ', 2), ('xy', 3), ('xy!', 4)")
    assert _rows(c, "select n from o where a = 'xy' order by n") == [(2,), (3,)]
    assert _rows(c, "select n from o order by a, n") == [(2,), (3,), (1,), (4,)]
    assert _rows(c, "select n from o where a > 'xy' order by n") == [(1,), (4,)]
    c.execute("create table ix (a bpchar, b int)")
    c.execute("insert into ix select 'k'||i, i from generate_series(1, 2000) i")
    c.execute("insert into ix values ('k  ', -1)")
    c.execute("create index ix_a on ix (a)")
    c.execute("analyze ix")
    assert [r[0] for r in c.execute("explain (costs off) select b from ix where a = 'k'")] == [
        "Index Scan using ix_a on ix",
        "  Index Cond: (a = 'k'::bpchar)",
    ]
    assert _rows(c, "select b from ix where a = 'k'") == [(-1,)]


# RP-1341: a member of a COMPOSITE key keeps its value as written under its
# own field, `_id.<name>` holding it trimmed. Measured on 15.20 (2026-12-01).


def test_a_composite_key_keeps_its_members_as_written(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (n int, v int, b bpchar, primary key (b, n))")
    c.execute("insert into p (b, v, n) values ('x ', 1, 1), ('x', 2, 2)")
    with pytest.raises(psycopg.errors.UniqueViolation) as e:
        c.execute("insert into p (v, n, b) values (3, 1, 'x   ')")
    assert e.value.diag.message_detail == "Key (b, n)=(x   , 1) already exists."
    assert _rows(c, "select v from p where b = 'x  ' and n = 1") == [(1,)]
    c.execute("insert into p (b, n) values ('x', 1) on conflict (b, n) do update set v = 9")
    c.execute("update p set b = 'y   ' where n = 2")
    assert _rows(c, "select n, v, octet_length(b) from p order by n") == [(1, 9, 2), (2, 2, 4)]
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into p (b, n) values ('y', 2)")


def test_a_composite_key_dropped_and_added_again_loses_nothing(
    connection: psycopg.Connection,
) -> None:
    # A rewrite under the definition before the ALTER put the dropped key's
    # fields back, and they replaced the next key: `v` read NULL.
    c = connection
    c.execute("create table p (a bpchar, b bpchar, v int, primary key (a, b))")
    c.execute("insert into p values ('k  ', 'x ', 1), ('k', 'y', 2)")
    c.execute("alter table p drop constraint p_pkey")
    c.execute("insert into p values ('k', 'x', 3)")
    c.execute("alter table p add primary key (b, v)")
    assert _rows(c, "select octet_length(a), octet_length(b), v from p order by v") == [
        (3, 2, 1),
        (1, 1, 2),
        (1, 1, 3),
    ]
    with pytest.raises(psycopg.errors.UniqueViolation):
        c.execute("insert into p values ('z', 'x', 1)")


def test_a_composite_key_survives_a_restart_and_a_rename(server: _Server) -> None:
    with server.connect() as c:
        c.execute("create table p (a bpchar, b bpchar, primary key (a, b))")
        c.execute("insert into p values ('k ', 'x  ')")
        c.execute("alter table p rename column b to z")
    server.stop()
    server.start()
    with server.connect() as c:
        assert _rows(c, "select octet_length(a), octet_length(z) from p where z = 'x'") == [(2, 3)]
        with pytest.raises(psycopg.errors.UniqueViolation) as e:
            c.execute("insert into p values ('k', 'x')")
        assert e.value.diag.message_detail == "Key (a, z)=(k, x) already exists."


def test_an_analysed_composite_key_is_an_index_scan(connection: psycopg.Connection) -> None:
    c = connection
    c.execute("create table p (a bpchar, b bpchar, v int, primary key (a, b))")
    c.execute("insert into p select 'k' || i || ' ', 'x ', i from generate_series(1, 500) i")
    c.execute("analyze p")
    q = "select v from p where a = 'k5' and b = 'x'"
    assert _rows(c, f"explain (costs off) {q}") == [
        ("Index Scan using p_pkey on p",),
        ("  Index Cond: ((a = 'k5'::bpchar) AND (b = 'x'::bpchar))",),
    ]
    assert _rows(c, q) == [(5,)]
