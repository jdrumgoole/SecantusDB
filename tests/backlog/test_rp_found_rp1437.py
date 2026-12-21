"""Regression and gap tests for what RP-1437 (`pg_get_partition_constraintdef`)
covers and found. Every answer was measured on PostgreSQL 15.20, on a
private cluster, as each needs DDL."""

from __future__ import annotations

from collections.abc import Iterator

import psycopg
import pytest

from tests.backlog.test_rp_batch26 import _dsn

_TABLES = "l1437, r1437, rm1437, h1437, c1437, v1437, s1437, n1437, i1437, b1437, x1437, q1437"


@pytest.fixture(scope="module")
def dsn(rust_pg: object) -> Iterator[str]:
    yield _dsn(rust_pg) + " dbname=postgres"


def _run(dsn: str, statements: list[str]) -> list[object]:
    """Each statement's rows, status, or error (SQLSTATE and message)."""
    out: list[object] = []
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("set client_min_messages = error")
        c.execute(f"drop table if exists {_TABLES} cascade")
        try:
            for q in statements:
                try:
                    cur = c.execute(q)
                except psycopg.Error as e:
                    out.append((e.sqlstate, e.diag.message_primary))
                    continue
                out.append(cur.fetchall() if cur.description else cur.statusmessage)
        finally:
            c.execute(f"drop table if exists {_TABLES} cascade")
    return out


def _constraints(dsn: str, ddl: list[str], parent: str) -> dict[str, str | None]:
    """Each relation of the `parent` tree's `pg_get_partition_constraintdef`,
    the parent's own (NULL) included, with `<parent oid>` standing for a
    hash partition's parent's oid."""
    rows = _run(
        dsn,
        [
            *ddl,
            "select c.relname, pg_get_partition_constraintdef(c.oid), "
            "(select i.inhparent::oid from pg_inherits i where i.inhrelid = c.oid) "
            f"from pg_class c where c.relname like '%{parent.removesuffix('1437')}%1437' "
            "order by 1",
        ],
    )[-1]
    assert isinstance(rows, list), rows
    return {
        name: None if text is None else text.replace(f"'{oid}'::oid", "'<parent oid>'::oid")
        for name, text, oid in rows
    }


@pytest.mark.backlog_fixed("RP-1437")
def test_list_partitions_and_their_default(dsn: str) -> None:
    """A list bound's values as one `= ANY (ARRAY[...])`, NULL as an OR'd
    `IS NULL`, and the DEFAULT partition the NOT of every value its
    siblings take, in their order, under the key's own collation."""
    assert _constraints(
        dsn,
        [
            "create table l1437 (i int) partition by list (i)",
            "create table la_l1437 partition of l1437 for values in (3, -2, 1)",
            "create table lb_l1437 partition of l1437 for values in (null, 4)",
            "create table ld_l1437 partition of l1437 default",
        ],
        "l1437",
    ) == {
        "l1437": None,
        "la_l1437": "((i IS NOT NULL) AND (i = ANY (ARRAY[3, '-2'::integer, 1])))",
        "lb_l1437": "((i IS NULL) OR (i = 4))",
        "ld_l1437": "(NOT ((i IS NULL) OR (i = ANY (ARRAY['-2'::integer, 1, 3, 4]))))",
    }


@pytest.mark.backlog_fixed("RP-1437")
def test_multicolumn_range_partitions_and_their_default(dsn: str) -> None:
    """`get_qual_for_range`: an equal leading column as `=`, the rest as
    OR'd arms, MINVALUE / MAXVALUE ending an arm; the DEFAULT partition
    NOT of its siblings' arms, in their bounds' order."""
    assert _constraints(
        dsn,
        [
            "create table rm1437 (a int, b int, c text) partition by range (a, b, c)",
            "create table r3_rm1437 partition of rm1437 for values from (5, 1, 'a') to (6, 2, 'b')",
            "create table r1_rm1437 partition of rm1437 for values from (1, 2, 'x') to (1, 5, 'y')",
            "create table r2_rm1437 partition of rm1437"
            " for values from (2, minvalue, minvalue) to (3, 4, maxvalue)",
            "create table rd_rm1437 partition of rm1437 default",
        ],
        "rm1437",
    ) == {
        "rm1437": None,
        "r1_rm1437": "((a IS NOT NULL) AND (b IS NOT NULL) AND (c IS NOT NULL) AND (a = 1)"
        " AND ((b > 2) OR ((b = 2) AND (c >= 'x'::text)))"
        " AND ((b < 5) OR ((b = 5) AND (c < 'y'::text))))",
        "r2_rm1437": "((a IS NOT NULL) AND (b IS NOT NULL) AND (c IS NOT NULL) AND (a >= 2)"
        " AND ((a < 3) OR ((a = 3) AND (b <= 4))))",
        "r3_rm1437": "((a IS NOT NULL) AND (b IS NOT NULL) AND (c IS NOT NULL)"
        " AND ((a > 5) OR ((a = 5) AND (b > 1)) OR ((a = 5) AND (b = 1) AND (c >= 'a'::text)))"
        " AND ((a < 6) OR ((a = 6) AND (b < 2)) OR ((a = 6) AND (b = 2) AND (c < 'b'::text))))",
        "rd_rm1437": "(NOT ((a IS NOT NULL) AND (b IS NOT NULL) AND (c IS NOT NULL) AND"
        " (((a = 1) AND ((b > 2) OR ((b = 2) AND (c >= 'x'::text)))"
        " AND ((b < 5) OR ((b = 5) AND (c < 'y'::text))))"
        " OR ((a >= 2) AND ((a < 3) OR ((a = 3) AND (b <= 4))))"
        " OR (((a > 5) OR ((a = 5) AND (b > 1)) OR ((a = 5) AND (b = 1) AND (c >= 'a'::text)))"
        " AND ((a < 6) OR ((a = 6) AND (b < 2)) OR ((a = 6) AND (b = 2) AND (c < 'b'::text)))))))",
    }


@pytest.mark.backlog_fixed("RP-1437")
def test_hash_partitions_name_their_parent(dsn: str) -> None:
    """`satisfies_hash_partition(parent, modulus, remainder, keys...)`."""
    assert _constraints(
        dsn,
        [
            "create table h1437 (a int, t text) partition by hash (a, lower(t))",
            "create table h0_h1437 partition of h1437 for values with (modulus 2, remainder 0)",
        ],
        "h1437",
    ) == {
        "h1437": None,
        "h0_h1437": "satisfies_hash_partition('<parent oid>'::oid, 2, 0, a, lower(t))",
    }


@pytest.mark.backlog_fixed("RP-1437")
def test_a_key_compared_as_another_type_or_collation_is_relabelled(dsn: str) -> None:
    """`make_partition_op_expr` relabels the key to its operator class's
    type (`varchar` to `text`, `cidr` to `inet`) or under a collation not
    its own, and the bound's Consts carry the key's type and collation."""
    got = {
        **_constraints(
            dsn,
            [
                'create table c1437 (t text) partition by list (t collate "C")',
                "create table ca_c1437 partition of c1437 for values in ('a', 'b')",
            ],
            "c1437",
        ),
        **_constraints(
            dsn,
            [
                "create table v1437 (v varchar(5)) partition by range (v)",
                "create table va_v1437 partition of v1437 for values from ('a') to ('b')",
            ],
            "v1437",
        ),
        **_constraints(
            dsn,
            [
                "create table i1437 (c cidr) partition by list (c)",
                "create table ia_i1437 partition of i1437 for values in ('10.0.0.0/8')",
            ],
            "i1437",
        ),
    }
    assert got == {
        "c1437": None,
        "ca_c1437": "((t IS NOT NULL) AND ((t)::text = ANY"
        " (ARRAY['a'::text COLLATE \"C\", 'b'::text COLLATE \"C\"])))",
        "v1437": None,
        "va_v1437": "((v IS NOT NULL) AND ((v)::text >= 'a'::character varying(5))"
        " AND ((v)::text < 'b'::character varying(5)))",
        "i1437": None,
        "ia_i1437": "((c IS NOT NULL) AND ((c)::inet = '10.0.0.0/8'::cidr))",
    }


@pytest.mark.backlog_fixed("RP-1437")
def test_a_subpartition_carries_its_ancestors_constraint(dsn: str) -> None:
    """`generate_partition_qual`: the parent's items, then its own; a
    DEFAULT partition alone under its parent has none (NULL), and so does a
    table that is no partition."""
    assert _constraints(
        dsn,
        [
            "create table s1437 (a int, b int) partition by list (a)",
            "create table sd_s1437 partition of s1437 default partition by range (b)",
            "create table sd1_s1437 partition of sd_s1437 for values from (1) to (2)",
            "create table sa_s1437 partition of s1437 for values in (1, 2)",
            "create table x1437 (a int) partition by range (a)",
            "create table xd_x1437 partition of x1437 default",
        ],
        "s1437",
    ) == {
        "s1437": None,
        "sa_s1437": "((a IS NOT NULL) AND (a = ANY (ARRAY[1, 2])))",
        "sd_s1437": "(NOT ((a IS NOT NULL) AND (a = ANY (ARRAY[1, 2]))))",
        "sd1_s1437": "((NOT ((a IS NOT NULL) AND (a = ANY (ARRAY[1, 2]))))"
        " AND (b IS NOT NULL) AND (b >= 1) AND (b < 2))",
    }
    assert _run(
        dsn,
        [
            "create table x1437 (a int) partition by range (a)",
            "create table xd_x1437 partition of x1437 default",
            "select pg_get_partition_constraintdef('xd_x1437'::regclass),"
            " pg_get_partition_constraintdef('x1437'::regclass),"
            " pg_get_partition_constraintdef('pg_class'::regclass),"
            " pg_get_partition_constraintdef(0)",
        ],
    )[-1] == [(None, None, None, None)]


@pytest.mark.backlog_fixed("RP-1758")
def test_a_bound_is_coerced_to_the_keys_typmod(dsn: str) -> None:
    """A `numeric(10,1)` key's bound `1.54` is `1.5`, and a row of `1.5`
    routes into it; the bound kept `1.54` and the row was refused."""
    assert _run(
        dsn,
        [
            "create table n1437 (n numeric(10,1)) partition by range (n)",
            "create table na_n1437 partition of n1437 for values from (1.54) to (2)",
            "insert into n1437 values (1.5)",
            "select tableoid::regclass::text, n::text from n1437",
            "select pg_get_expr(relpartbound, oid) from pg_class where relname = 'na_n1437'",
            "create table q1437 (v varchar(3)) partition by list (v)",
            "create table qa_q1437 partition of q1437 for values in ('abcdef')",
        ],
    )[2:] == [
        "INSERT 0 1",
        [("na_n1437", "1.5")],
        [("FOR VALUES FROM (1.5) TO (2.0)",)],
        "CREATE TABLE",
        ("22001", "value too long for type character varying(3)"),
    ]


@pytest.mark.backlog_fixed("RP-1759")
def test_relpartbound_prints_datums_as_ruleutils_does(dsn: str) -> None:
    """`get_const_expr` with `showtype` -1: a `boolean` bare, a `char(n)`
    padded to its width, a `bigint` / `smallint` / `double precision`
    quoted; they printed `'true'`, unpadded, and bare."""
    assert _run(
        dsn,
        [
            "create table b1437 (b bool) partition by list (b)",
            "create table ba_b1437 partition of b1437 for values in (true)",
            "create table c1437 (c char(3)) partition by list (c)",
            "create table ca_c1437 partition of c1437 for values in ('a')",
            "create table r1437 (a bigint, s int2, f float8) partition by range (a, s, f)",
            "create table ra_r1437 partition of r1437"
            " for values from (-1, 1, 2.5) to (5000000000, 2, 3)",
            "select relname, pg_get_expr(relpartbound, oid) from pg_class"
            " where relname in ('ba_b1437', 'ca_c1437', 'ra_r1437') order by 1",
        ],
    )[-1] == [
        ("ba_b1437", "FOR VALUES IN (true)"),
        ("ca_c1437", "FOR VALUES IN ('a  ')"),
        ("ra_r1437", "FOR VALUES FROM ('-1', '1', '2.5') TO ('5000000000', '2', '3')"),
    ]


@pytest.mark.backlog_fixed("RP-1760")
def test_a_cidr_key_takes_inet_ops(dsn: str) -> None:
    """`GetDefaultOpClass` gives a `cidr` key `inet_ops`, `cidr` being
    binary-coercible to `inet`; `partclass` was 0, no class at all."""
    assert _run(
        dsn,
        [
            "create table i1437 (c cidr) partition by list (c)",
            "select o.opcname, o.opcintype::regtype::text from pg_opclass o"
            " where o.oid = (select partclass[0] from pg_partitioned_table"
            " where partrelid = 'i1437'::regclass)",
        ],
    )[-1] == [("inet_ops", "inet")]
