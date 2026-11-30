"""Divergences found by the top-ten batch (2026-10-26), each measured on
PostgreSQL 15.19 with the same statements in a rolled-back transaction.

RP-280 .. RP-283 were found while transcribing PostgreSQL's parse analysis
for the rule trees (RP-203); RP-287 is what the GIN and GiST page models
(RP-254) do not cover yet.
"""

from __future__ import annotations

from decimal import Decimal
from typing import Any

import psycopg
import pytest

from tests.backlog.conftest import pg_answer


def _in_block(pg: Any, setup: list[str], query: str) -> tuple:
    pg.execute("begin")
    try:
        for s in setup:
            got = pg_answer(pg, s)
            if got[0] == "err":
                return got
        return pg_answer(pg, query)
    finally:
        pg.execute("rollback")


@pytest.mark.backlog_fixed("RP-280")
def test_a_column_functionally_dependent_on_the_grouped_key(pg: Any) -> None:
    """GROUP BY a table's primary key lets its other columns be selected
    (`check_functional_grouping`): PostgreSQL answers the rows."""
    got = _in_block(
        pg,
        [
            "create table rp280_t (id int primary key, name text)",
            "insert into rp280_t values (1, 'a'), (2, 'b')",
        ],
        "select id, name from rp280_t group by id order by id",
    )
    assert got == ("ok", [(1, "a"), (2, "b")])


@pytest.mark.backlog_fixed("RP-280")
def test_a_unique_key_is_no_functional_dependency(pg: Any) -> None:
    """Only a primary key counts: a UNIQUE column grouped by leaves the
    others ungrouped (42803), as on PostgreSQL 15.19."""
    got = _in_block(
        pg,
        ["create table rp280_u (a int unique, b text)"],
        "select a, b from rp280_u group by a",
    )
    assert got[:2] == ("err", "42803")
    assert 'column "rp280_u.b" must appear in the GROUP BY clause' in got[2]


@pytest.mark.backlog_fixed("RP-280")
def test_a_view_leaning_on_the_key_holds_its_constraint(pg: Any) -> None:
    """The view records its dependency on the primary key
    (`constraintDeps`): pg_depend lists it and DROP CONSTRAINT is refused
    while the view stands (2BP01), as on PostgreSQL 15.19."""
    setup = [
        "create table rp280_k (id int primary key, name text)",
        "create view rp280_v as select id, name from rp280_k group by id",
    ]
    got = _in_block(
        pg,
        setup,
        "select count(*) from pg_depend where classid = 'pg_rewrite'::regclass"
        " and refclassid = 'pg_constraint'::regclass and refobjid ="
        " (select oid from pg_constraint where conname = 'rp280_k_pkey')",
    )
    assert got == ("ok", [(1,)])
    got = _in_block(pg, setup, "alter table rp280_k drop constraint rp280_k_pkey")
    assert got[:2] == ("err", "2BP01")
    assert got[2].endswith(
        "cannot drop constraint rp280_k_pkey on table rp280_k because other objects depend on it"
    )


@pytest.mark.backlog_fixed("RP-281")
def test_a_deferrable_primary_key_is_deferrable(pg: Any) -> None:
    """`PRIMARY KEY (a, b) DEFERRABLE` records `condeferrable`."""
    got = _in_block(
        pg,
        ["create table rp281_t (a int, b int, primary key (a, b) deferrable)"],
        "select condeferrable, condeferred from pg_constraint"
        " where conrelid = 'rp281_t'::regclass and contype = 'p'",
    )
    assert got == ("ok", [(True, False)])


@pytest.mark.backlog_fixed("RP-281")
@pytest.mark.parametrize(
    "setup, query, want",
    [
        # Checked at the end of the statement, not row by row.
        (
            [
                "create table rp281_s (a int primary key deferrable, b int)",
                "insert into rp281_s values (1, 1), (2, 2)",
                "update rp281_s set a = a + 1",
            ],
            "select a from rp281_s order by a",
            ("ok", [(2,), (3,)]),
        ),
        (
            [
                "create table rp281_s (a int primary key deferrable)",
                "insert into rp281_s values (1)",
            ],
            "insert into rp281_s values (1)",
            ("err", "23505", 'duplicate key value violates unique constraint "rp281_s_pkey"'),
        ),
        (
            ["create table rp281_s (a int primary key deferrable)"],
            "insert into rp281_s values (null)",
            (
                "err",
                "23502",
                'null value in column "a" of relation "rp281_s" violates not-null constraint',
            ),
        ),
        # INITIALLY DEFERRED: a duplicate stands until COMMIT.
        (
            [
                "create table rp281_s (a int, b int,"
                " primary key (a, b) deferrable initially deferred)",
                "insert into rp281_s values (1, 1), (1, 1)",
            ],
            "select count(*) from rp281_s",
            ("ok", [(2,)]),
        ),
        (
            ["create table rp281_s (a int, constraint rp281_k primary key (a) deferrable)"],
            "select c.contype, pg_get_constraintdef(c.oid), i.indisprimary, i.indimmediate"
            " from pg_constraint c join pg_index i on i.indexrelid = c.conindid"
            " where c.conrelid = 'rp281_s'::regclass",
            ("ok", [("p", "PRIMARY KEY (a) DEFERRABLE", True, False)]),
        ),
        (
            ["create table rp281_s (a int primary key deferrable)"],
            "select constraint_type, is_deferrable, nulls_distinct"
            " from information_schema.table_constraints"
            " where table_name = 'rp281_s' and constraint_type <> 'CHECK'",
            ("ok", [("PRIMARY KEY", "YES", None)]),
        ),
        (
            ["create table rp281_s (a int primary key deferrable)"],
            "create table rp281_r (x int references rp281_s)",
            ("err", "55000", 'cannot use a deferrable primary key for referenced table "rp281_s"'),
        ),
        (
            [
                "create table rp281_s (a int, b int)",
                "insert into rp281_s values (1, 1), (2, 2)",
                "alter table rp281_s add primary key (a) deferrable initially deferred",
                "update rp281_s set a = 1",
            ],
            "select pg_get_constraintdef(oid), condeferred from pg_constraint"
            " where conrelid = 'rp281_s'::regclass and contype = 'p'",
            ("ok", [("PRIMARY KEY (a) DEFERRABLE INITIALLY DEFERRED", True)]),
        ),
        (
            ["create table rp281_s (a int)", "insert into rp281_s values (1), (1)"],
            "alter table rp281_s add primary key (a) deferrable",
            ("err", "23505", 'could not create unique index "rp281_s_pkey"'),
        ),
        (
            [
                "create table rp281_s (a int, b int)",
                "alter table rp281_s add primary key (a) deferrable",
            ],
            "alter table rp281_s add primary key (b)",
            ("err", "42P16", 'multiple primary keys for table "rp281_s" are not allowed'),
        ),
    ],
)
def test_a_deferrable_primary_key_is_checked_as_postgres_checks_it(
    pg: Any, setup: list[str], query: str, want: tuple
) -> None:
    """A DEFERRABLE primary key is judged at statement end (or COMMIT when
    deferred), and the catalogs report it as PostgreSQL 15.19 does."""
    assert _in_block(pg, setup, query) == want


@pytest.mark.backlog_fixed("RP-281")
def test_an_initially_deferred_primary_key_is_judged_at_commit(pg: Any) -> None:
    pg.execute("begin")
    try:
        pg.execute("create table rp281_c (a int primary key deferrable initially deferred)")
        pg.execute("insert into rp281_c values (1), (1)")
        assert pg_answer(pg, "commit") == (
            "err",
            "23505",
            'duplicate key value violates unique constraint "rp281_c_pkey"',
        )
    finally:
        pg.execute("rollback")


@pytest.mark.backlog_fixed("RP-282")
@pytest.mark.parametrize(
    "setup, statement, error",
    [
        (
            ["create table rp282_t (a int, b text)", "create table rp282_l (a int, b text)"],
            "create rule rp282_r as on insert to rp282_t do also insert into rp282_l"
            " values (new.a, new.b) returning *",
            ("0A000", "RETURNING lists are not supported in non-INSTEAD rules"),
        ),
        (
            ["create table rp282_t (a int, b text)", "create table rp282_d (a date)"],
            "create rule rp282_r2 as on delete to rp282_t do also insert into rp282_d select old.*",
            ("42601", "INSERT has more expressions than target columns"),
        ),
        (
            ["create table rp282_g (id int, parent int)"],
            "create view rp282_v as with recursive w(id) as (select id from rp282_g"
            " union all select g.id from rp282_g g join w on g.parent = w.id)"
            " search depth first by id set ord select * from w",
            ("42P16", 'column "ord" has pseudo-type record[]'),
        ),
    ],
    ids=[
        "returning in a non-instead rule",
        "old.* into a narrower table",
        "search column in a view",
    ],
)
def test_rules_and_views_postgres_refuses(
    pg: Any, setup: list[str], statement: str, error: tuple[str, str]
) -> None:
    """Parse analysis refuses each; this server stored the rule or view."""
    got = _in_block(pg, setup, statement)
    assert got[:2] == ("err", error[0])
    assert got[2].endswith(error[1])


_RP282_SETUP = [
    "create table rf_t (a int primary key, b text)",
    "create table rf_l (a int, b text)",
    "create table rf_g (id int, parent int)",
]

# The checks those three cases come from, measured on PostgreSQL 15.19:
# DefineView / DefineVirtualRelation / CheckAttributeNamesTypes,
# transformRuleStmt and DefineQueryRewrite (with checkRuleResultList),
# transformInsertRow, checkWellFormedRecursion and parseCheckAggregates for
# WITH RECURSIVE, analyzeCTE's SEARCH / CYCLE checks, transformLockingClause
# and CheckSelectLocking, select_common_type, transformOnConflictArbiter, and
# collation merging.
_RP282_CASES = [
    (
        "create view rf_v1 as select a, b as a from rf_t",
        "42701",
        'column "a" specified more than once',
    ),
    (
        "create view rf_v2 as select a from rf_t group by a with check option",
        "0A000",
        "WITH CHECK OPTION is supported only on automatically updatable views",
    ),
    (
        "create view rf_v3 as with w as (insert into rf_l values (1, "
        "'x') returning a) select a from "
        "w",
        "0A000",
        "views must not contain data-modifying statements in WITH",
    ),
    (
        "create view rf_v4 (x, y, z) as select a, b from rf_t",
        "42601",
        "CREATE VIEW specifies more column names than columns",
    ),
    (
        "create rule rf_r1 as on insert to rf_t do instead insert into rf_l values (new.a, new.b) "
        "returning a, b, 1",
        "42P17",
        "RETURNING list has too many entries",
    ),
    (
        "create rule rf_r2 as on insert to rf_t do instead insert into rf_l values (new.a, new.b) "
        "returning b, a",
        "42P17",
        'RETURNING list\'s entry 1 has different type from column "a"',
    ),
    (
        "create rule rf_r3 as on insert to rf_t where new.a > 0 do instead insert into rf_l values "
        "(new.a, new.b) returning *",
        "0A000",
        "RETURNING lists are not supported in conditional rules",
    ),
    (
        "create rule rf_r4 as on insert to rf_t do instead (insert "
        "into rf_l values (1) returning *; "
        "insert into rf_l values (2) returning *)",
        "0A000",
        "cannot have multiple RETURNING lists in a rule",
    ),
    (
        "create rule rf_r5 as on update to rf_t where old.a > 0 do also select 1 union select 2",
        "0A000",
        "conditional UNION/INTERSECT/EXCEPT statements are not implemented",
    ),
    (
        "create rule rf_r6 as on update to rf_t do also with w as (select old.a) insert into rf_l "
        "select * from w",
        "0A000",
        "cannot refer to OLD within WITH query",
    ),
    (
        "create rule rf_r7 as on insert to rf_t where new.a > 0 do also notify rf_chan",
        "42P17",
        "rules with WHERE conditions can only have SELECT, INSERT, UPDATE, or DELETE actions",
    ),
    (
        "create rule rf_r8 as on insert to rf_t do also insert into rf_l values (old.a)",
        "42P17",
        "ON INSERT rule cannot use OLD",
    ),
    (
        'create rule "_RETURN" as on insert to rf_t do also insert into rf_l values (new.a)',
        "42P17",
        'non-view rule for "rf_t" must not be named "_RETURN"',
    ),
    (
        "create view rf_v5 as with recursive w(id) as (select id "
        "from rf_g union all select id from "
        "rf_g where id in (select id from w)) select * from w",
        "42P19",
        'recursive reference to query "w" must not appear within a subquery',
    ),
    (
        "create view rf_v6 as with recursive w(id) as (select id from rf_g union all select g.id "
        "from rf_g g left join w on g.parent = w.id) select * from w",
        "42P19",
        'recursive reference to query "w" must not appear within an outer join',
    ),
    (
        "create view rf_v7 as with recursive w(id) as (select 1 "
        "union all select count(*)::int from "
        "w) select * from w",
        "42P19",
        "aggregate functions are not allowed in a recursive query's recursive term",
    ),
    (
        "create view rf_v8 as with recursive w(id) as (select id from rf_g union all select g.id "
        "from rf_g g join w on g.parent = w.id order by 1) select * from w",
        "0A000",
        "ORDER BY in a recursive query is not implemented",
    ),
    (
        "create view rf_v9 as with w as (select 1 as x) search depth "
        "first by x set s select * from "
        "w",
        "42601",
        "WITH query is not recursive",
    ),
    (
        "create view rf_v10 as select a from rf_t for update of nosuch",
        "42P01",
        'relation "nosuch" in FOR UPDATE clause not found in FROM clause',
    ),
    (
        "create view rf_v11 as select count(*) from rf_t for update",
        "0A000",
        "FOR UPDATE is not allowed with aggregate functions",
    ),
    (
        "create view rf_v12 as with recursive w(n) as (select 1 union all select n::text from w) "
        "select * from w",
        "42804",
        "UNION types integer and text cannot be matched",
    ),
    (
        "create rule rf_r9 as on insert to rf_t do also insert into rf_l (a) values (new.a) on "
        "conflict do update set b = 'x'",
        "42601",
        "ON CONFLICT DO UPDATE requires inference specification or constraint name",
    ),
    (
        "create rule rf_r10 as on insert to rf_t do also insert into rf_l (a) values (new.a) on "
        "conflict on constraint nosuch do nothing",
        "42704",
        'constraint "nosuch" for table "rf_l" does not exist',
    ),
    (
        "create view rf_v13 as select interval '1' day as d, 'x' collate \"C\" || ('y' collate "
        '"POSIX") as c',
        "42P21",
        'collation mismatch between explicit collations "C" and "POSIX"',
    ),
]


@pytest.mark.backlog_fixed("RP-282")
@pytest.mark.parametrize("statement, sqlstate, message", _RP282_CASES)
def test_more_of_parse_analysis_refusals(
    pg: Any, statement: str, sqlstate: str, message: str
) -> None:
    """Each statement PostgreSQL's parse analysis (or DefineView /
    DefineQueryRewrite) refuses is refused here, with its SQLSTATE and
    message."""
    got = _in_block(pg, _RP282_SETUP, statement)
    assert got[:2] == ("err", sqlstate), got
    assert got[2].endswith(message), got


@pytest.mark.backlog_fixed("RP-295")
@pytest.mark.parametrize(
    "query, sqlstate, message",
    [
        (
            "with recursive w(n) as (select 1 union all select n::text from w) "
            "select * from w limit 3",
            "42804",
            "UNION types integer and text cannot be matched",
        ),
        (
            "with recursive w(id) as (select 1 union all select count(*)::int from w) "
            "select * from w limit 3",
            "42P19",
            "aggregate functions are not allowed in a recursive query's recursive term",
        ),
    ],
    ids=["a type its non-recursive term does not have", "an aggregate in the recursive term"],
)
def test_a_recursive_query_postgres_refuses(
    pg: Any, query: str, sqlstate: str, message: str
) -> None:
    """A plain SELECT's WITH RECURSIVE is planned without these checks:
    the server answers rows (and, without the LIMIT, never finishes), where
    PostgreSQL 15.19 refuses the query."""
    got = _in_block(pg, [], query)
    assert got[:2] == ("err", sqlstate), got
    assert got[2].endswith(message), got


@pytest.mark.backlog_fixed("RP-283")
def test_a_hypothetical_set_aggregate_over_two_columns(pg: Any) -> None:
    """`dense_rank(2, 'x') WITHIN GROUP (ORDER BY a, b)` ranks a row of two
    values; over no rows it is 1."""
    got = _in_block(
        pg,
        ["create table rp283_t (a int, b text)"],
        "select dense_rank(2, 'x') within group (order by a, b) from rp283_t",
    )
    assert got == ("ok", [(1,)])


@pytest.mark.backlog_fixed("RP-283")
def test_a_hypothetical_set_aggregate_ranks_a_row_of_several_values(pg: Any) -> None:
    """Each hypothetical-set aggregate compares a row with the hypothetical
    one column by column, in each column's own direction (15.19's answers)."""
    got = _in_block(
        pg,
        [
            "create table rp283_t (a int, b text)",
            "insert into rp283_t values (1, 'a'), (2, 'a'), (2, 'z'), (3, 'b')",
        ],
        "select dense_rank(2, 'x') within group (order by a, b),"
        " rank(2, 'x') within group (order by a, b),"
        " percent_rank(2, 'x') within group (order by a, b),"
        " cume_dist(2, 'x') within group (order by a, b),"
        " rank(2, 'x') within group (order by a desc, b),"
        " cume_dist(3, null) within group (order by a, b nulls first)"
        " from rp283_t",
    )
    assert got == ("ok", [(3, 3, 0.5, 0.6, 3, 0.8)])


@pytest.mark.backlog_fixed("RP-308")
def test_a_hypothetical_set_aggregate_with_too_few_direct_arguments(pg: Any) -> None:
    """PostgreSQL named the function by its argument types and said, in a
    hint, how many direct arguments and ordering columns it found; the
    server named them by `unknown`s with the generic hint."""
    pg.execute("begin")
    try:
        pg.execute("create table rp308_t (a int, b text)")
        with pytest.raises(psycopg.errors.UndefinedFunction) as e:
            pg.execute("select rank(2) within group (order by a, b) from rp308_t")
        assert str(e.value).splitlines()[0] == (
            "function rank(integer, integer, text) does not exist"
        )
        assert e.value.diag.message_hint == (
            "To use the hypothetical-set aggregate rank, the number of hypothetical"
            " direct arguments (here 1) must match the number of ordering columns (here 2)."
        )
    finally:
        pg.execute("rollback")


@pytest.mark.backlog_fixed("RP-287")
def test_gin_and_gist_indexes_have_their_pages(pg: Any) -> None:
    """PostgreSQL 15.19 sizes these two indexes at 4 and 18 pages; the page
    models knew their pages, but `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create table rp287_t (a int[])",
            "insert into rp287_t select array[g % 100, g % 7] from generate_series(1, 2000) g",
            "create index rp287_g on rp287_t using gin (a)",
            "create table rp287_p (p point)",
            "insert into rp287_p select point(g % 50, g / 50) from generate_series(1, 2000) g",
            "create index rp287_s on rp287_p using gist (p)",
        ],
        "select pg_relation_size('rp287_g') / 8192, pg_relation_size('rp287_s') / 8192",
    )
    assert got == ("ok", [(4, 18)])


_RP287_SETUP = [
    "create table rp287_t (a int[])",
    "insert into rp287_t select array[g % 100, g % 7] from generate_series(1, 2000) g",
    "create index rp287_g on rp287_t using gin (a)",
    "create table rp287_p (p point)",
    "insert into rp287_p select point(g % 50, g / 50) from generate_series(1, 2000) g",
    "create index rp287_s on rp287_p using gist (p)",
]


@pytest.mark.backlog_fixed("RP-287")
def test_a_tables_gin_and_gist_indexes_size_as_their_pages(pg: Any) -> None:
    """`pg_indexes_size` sums each index's pages: PostgreSQL 15.19 answers
    4 and 18 pages; here the GIN and GiST indexes were a heap estimate."""
    got = _in_block(
        pg,
        _RP287_SETUP,
        "select pg_indexes_size('rp287_t') / 8192, pg_indexes_size('rp287_p') / 8192",
    )
    assert got == ("ok", [(4, 18)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_jsonb_gin_index_has_its_pages(pg: Any) -> None:
    """A GIN index over `jsonb_ops` was not modelled page by page:
    PostgreSQL 15.19 sizes it at 4 pages, and `pg_relation_size` read 0.
    It also needed the heap's TIDs: a jsonb datum was sized as its text, so
    186 rows fitted a page where PostgreSQL fits 136."""
    got = _in_block(
        pg,
        [
            "create table rp287_j (j jsonb)",
            "insert into rp287_j select jsonb_build_object('k', g % 100)"
            " from generate_series(1, 2000) g",
            "create index rp287_jg on rp287_j using gin (j)",
        ],
        "select pg_relation_size('rp287_jg') / 8192",
    )
    assert got == ("ok", [(4,)])


# `tsvector_ops` keys (`gin_extract_tsvector`): each lexeme a `text` key;
# a NULL vector a NullItem, an empty one an EmptyItem; built over the rows,
# then filled through the pending list. PostgreSQL 15.19's sizes.
_RP287_TSVECTOR = {
    "small": (
        [
            "create table rp287_v (v tsvector)",
            "insert into rp287_v select to_tsvector('simple', 'w' || (g % 100) || ' x' || (g % 7))"
            " from generate_series(1, 2000) g",
            "create index rp287_vg on rp287_v using gin (v)",
        ],
        4,
    ),
    "posting trees": (
        [
            "create table rp287_v (v tsvector)",
            "insert into rp287_v select to_tsvector('simple', 'w' || (g % 10) || ' y' || (g % 1000)"
            " || ' z' || g) from generate_series(1, 20000) g",
            "create index rp287_vg on rp287_v using gin (v)",
        ],
        163,
    ),
    "null and empty": (
        [
            "create table rp287_v (v tsvector)",
            "insert into rp287_v select case when g % 5 = 0 then null when g % 7 = 0"
            " then ''::tsvector else to_tsvector('english', 'The quick brown fox jumped ' || g)"
            " end from generate_series(1, 3000) g",
            "create index rp287_vg on rp287_v using gin (v)",
        ],
        17,
    ),
    "pending list": (
        [
            "create table rp287_v (v tsvector)",
            "insert into rp287_v select case when g % 5 = 0 then null when g % 7 = 0"
            " then ''::tsvector else to_tsvector('english', 'The quick brown fox jumped ' || g)"
            " end from generate_series(1, 3000) g",
            "create index rp287_vg on rp287_v using gin (v)",
            "insert into rp287_v select to_tsvector('simple', 'n' || g)"
            " from generate_series(1, 3000) g",
        ],
        25,
    ),
}


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("case", list(_RP287_TSVECTOR), ids=list(_RP287_TSVECTOR))
def test_a_tsvector_gin_index_has_its_pages(pg: Any, case: str) -> None:
    """A GIN index over `tsvector_ops` was not modelled page by page:
    `pg_relation_size` read 0 where PostgreSQL 15.19 sizes it in pages."""
    statements, pages = _RP287_TSVECTOR[case]
    got = _in_block(pg, statements, "select pg_relation_size('rp287_vg') / 8192")
    assert got == ("ok", [(pages,)])


# `jsonb_path_ops` keys (`gin_extract_jsonb_path`): each leaf keyed by the
# int4 hash of its path, built over the rows or, with fastupdate off,
# inserted straight into the entry and posting trees. Sizes measured on
# PostgreSQL 15.19.
_RP287_PATH_OPS = {
    "flat": (
        [
            "create table rp287_p (j jsonb)",
            "insert into rp287_p select jsonb_build_object('k', g % 100)"
            " from generate_series(1, 2000) g",
            "create index rp287_pg on rp287_p using gin (j jsonb_path_ops)",
        ],
        2,
    ),
    "nested": (
        [
            "create table rp287_p (j jsonb)",
            "insert into rp287_p select jsonb_build_object('a', g % 37, 'b',"
            " jsonb_build_object('c', g % 11, 'd', array[g % 5, g % 3]), 'e', (g % 2 = 0))"
            " from generate_series(1, 30000) g",
            "create index rp287_pg on rp287_p using gin (j jsonb_path_ops)",
        ],
        39,
    ),
    "unique": (
        [
            "create table rp287_p (j jsonb)",
            "insert into rp287_p select jsonb_build_object('u', g, 's', 'x' || g)"
            " from generate_series(1, 20000) g",
            "create index rp287_pg on rp287_p using gin (j jsonb_path_ops)",
        ],
        274,
    ),
    "nofastupdate": (
        [
            "create table rp287_p (j jsonb)",
            "create index rp287_pg on rp287_p using gin (j jsonb_path_ops) with (fastupdate = off)",
            "insert into rp287_p select jsonb_build_object('u', g, 'n', null)"
            " from generate_series(1, 5000) g",
        ],
        33,
    ),
}


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("case", list(_RP287_PATH_OPS), ids=list(_RP287_PATH_OPS))
def test_a_jsonb_path_ops_gin_index_has_its_pages(pg: Any, case: str) -> None:
    """A GIN index over `jsonb_path_ops` was not modelled page by page:
    `pg_relation_size` read 0 where PostgreSQL 15.19 sizes it in pages."""
    statements, pages = _RP287_PATH_OPS[case]
    got = _in_block(pg, statements, "select pg_relation_size('rp287_pg') / 8192")
    assert got == ("ok", [(pages,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_partial_gin_index_has_its_pages(pg: Any) -> None:
    """A partial GIN index was not modelled page by page: PostgreSQL 15.19
    sizes this one at 8 pages, where `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create table rp287_q (a int[])",
            "insert into rp287_q select array[g % 100, g % 7] from generate_series(1, 20000) g",
            "create index rp287_qg on rp287_q using gin (a) where a[1] < 50",
        ],
        "select pg_relation_size('rp287_qg') / 8192",
    )
    assert got == ("ok", [(8,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_multi_column_gin_index_has_its_pages(pg: Any) -> None:
    """A multi-column GIN index was not modelled page by page: PostgreSQL
    15.19 sizes this one at 22 pages, where `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create table rp287_m (a int[], b int[])",
            "insert into rp287_m select array[g % 100, g % 7], array[g % 13]"
            " from generate_series(1, 20000) g",
            "create index rp287_mg on rp287_m using gin (a, b)",
        ],
        "select pg_relation_size('rp287_mg') / 8192",
    )
    assert got == ("ok", [(22,)])


# Multi-column GIN shapes (each key tuple carries its column's attnum):
# mixed opclasses, rows inserted after the build through the pending list
# or straight into the entry tree, and a column that is sometimes NULL.
# PostgreSQL 15.19's sizes.
_RP287_MULTI = {
    "array_jsonb": (
        [
            "create table rp287_mm (a int[], j jsonb)",
            "insert into rp287_mm select array[g % 100], jsonb_build_object('k', g % 50)"
            " from generate_series(1, 20000) g",
            "create index rp287_mmg on rp287_mm using gin (a, j)",
        ],
        22,
    ),
    "pending": (
        [
            "create table rp287_mm (a int[], b int[])",
            "create index rp287_mmg on rp287_mm using gin (a, b)",
            "insert into rp287_mm select array[g % 100, g % 7], array[g % 13]"
            " from generate_series(1, 20000) g",
        ],
        149,
    ),
    "nofastupdate": (
        [
            "create table rp287_mm (a int[], b int[])",
            "create index rp287_mmg on rp287_mm using gin (a, b) with (fastupdate = off)",
            "insert into rp287_mm select array[g % 100, g % 7], array[g % 13]"
            " from generate_series(1, 20000) g",
        ],
        25,
    ),
    "text_nulls": (
        [
            "create table rp287_mm (t text[], b int[])",
            "insert into rp287_mm select array['w' || (g % 500)],"
            " case when g % 3 = 0 then null else array[g % 13] end"
            " from generate_series(1, 20000) g",
            "create index rp287_mmg on rp287_mm using gin (t, b)",
        ],
        19,
    ),
}


@pytest.mark.backlog_fixed("RP-287")
def test_an_expression_gin_index_has_its_pages(pg: Any) -> None:
    """An expression GIN index was not modelled page by page:
    `pg_relation_size` read 0 where PostgreSQL 15.19 sizes this one at 20
    pages."""
    got = _in_block(
        pg,
        [
            "create table rp287_e (a int[])",
            "insert into rp287_e select array[g % 100, g % 7] from generate_series(1, 20000) g",
            "create index rp287_eg on rp287_e using gin ((a || array[0]))",
        ],
        "select pg_relation_size('rp287_eg') / 8192",
    )
    assert got == ("ok", [(20,)])


# Expression GIN indexes (`FormIndexDatum` evaluating each key), each with
# PostgreSQL 15.19's size: filled after the build through the pending list
# or straight into the entry tree, a text[] and a tsvector expression, the
# two jsonb opclasses, an expression beside a plain column, NULL results,
# and a partial one.
_RP287_EXPR = {
    "after-build": (
        [
            "create table rp287_ex (a int[])",
            "create index rp287_exg on rp287_ex using gin ((a || array[0]))",
            "insert into rp287_ex select array[g % 100, g % 7] from generate_series(1, 20000) g",
        ],
        142,
    ),
    "fastupdate-off": (
        [
            "create table rp287_ex (a int[])",
            "create index rp287_exg on rp287_ex using gin ((a || array[0])) with (fastupdate=off)",
            "insert into rp287_ex select array[g % 100, g % 7] from generate_series(1, 20000) g",
        ],
        21,
    ),
    "text-array": (
        [
            "create table rp287_ex (s text)",
            "insert into rp287_ex select 'w' || (g % 300) || ' x' || (g % 11)"
            " from generate_series(1, 5000) g",
            "create index rp287_exg on rp287_ex using gin (string_to_array(s, ' '))",
        ],
        7,
    ),
    "tsvector": (
        [
            "create table rp287_ex (s text)",
            "insert into rp287_ex select 'word' || (g % 300) || ' other' || (g % 11)"
            " from generate_series(1, 5000) g",
            "create index rp287_exg on rp287_ex using gin (to_tsvector('simple', s))",
        ],
        7,
    ),
    "jsonb-ops": (
        [
            "create table rp287_ex (j jsonb)",
            "insert into rp287_ex select jsonb_build_object('k', g % 100)"
            " from generate_series(1, 3000) g",
            "create index rp287_exg on rp287_ex using gin ((j || '{\"z\": 1}'))",
        ],
        7,
    ),
    "jsonb-path-ops": (
        [
            "create table rp287_ex (j jsonb)",
            "insert into rp287_ex select jsonb_build_object('k', g % 100)"
            " from generate_series(1, 3000) g",
            "create index rp287_exg on rp287_ex using gin ((j -> 'k') jsonb_path_ops)",
        ],
        4,
    ),
    "beside-a-column": (
        [
            "create table rp287_ex (a int[], b int[])",
            "insert into rp287_ex select array[g % 100], array[g % 13, g % 5]"
            " from generate_series(1, 20000) g",
            "create index rp287_exg on rp287_ex using gin (a, (b || a))",
        ],
        27,
    ),
    "null-results": (
        [
            "create table rp287_ex (a int[])",
            "insert into rp287_ex select case when g % 3 = 0 then null else array[g % 50] end"
            " from generate_series(1, 20000) g",
            "create index rp287_exg on rp287_ex using gin ((a || array[1]))",
        ],
        10,
    ),
    "partial": (
        [
            "create table rp287_ex (a int[])",
            "insert into rp287_ex select array[g % 100, g % 7] from generate_series(1, 20000) g",
            "create index rp287_exg on rp287_ex using gin ((a || array[0])) where a[1] < 30",
        ],
        6,
    ),
}


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("case", list(_RP287_EXPR), ids=list(_RP287_EXPR))
def test_expression_gin_index_shapes_have_their_pages(pg: Any, case: str) -> None:
    """Expression GIN indexes over arrays, text, tsvector and jsonb, beside
    a column, partial, or filled after the build, size as PostgreSQL
    15.19's do."""
    statements, pages = _RP287_EXPR[case]
    got = _in_block(pg, statements, "select pg_relation_size('rp287_exg') / 8192")
    assert got == ("ok", [(pages,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index (a scalar column under `int4_ops`) was not
    modelled page by page: PostgreSQL 15.19 sizes this one at 9 pages;
    `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bg (a int)",
            "insert into rp287_bg select g % 100 from generate_series(1, 20000) g",
            "create index rp287_bgi on rp287_bg using gin (a)",
        ],
        "select pg_relation_size('rp287_bgi') / 8192",
    )
    assert got == ("ok", [(9,)])


_RP287_BTREE_GIN = {
    "int8": (
        [
            "create table rp287_bt (a int8)",
            "insert into rp287_bt select g % 300 from generate_series(1, 20000) g",
            "create index rp287_bti on rp287_bt using gin (a)",
        ],
        13,
    ),
    "text": (
        [
            "create table rp287_bt (a text)",
            "insert into rp287_bt select 'v' || (g % 500) from generate_series(1, 20000) g",
            "create index rp287_bti on rp287_bt using gin (a)",
        ],
        14,
    ),
    "float8": (
        [
            "create table rp287_bt (a float8)",
            "insert into rp287_bt select (g % 200) / 3.0 from generate_series(1, 20000) g",
            "create index rp287_bti on rp287_bt using gin (a)",
        ],
        12,
    ),
    "bool_nulls": (
        [
            "create table rp287_bt (a bool)",
            "insert into rp287_bt select case when g % 5 = 0 then null else g % 2 = 0 end"
            " from generate_series(1, 20000) g",
            "create index rp287_bti on rp287_bt using gin (a)",
        ],
        9,
    ),
    "pending_list": (
        [
            "create table rp287_bt (a int4)",
            "create index rp287_bti on rp287_bt using gin (a)",
            "insert into rp287_bt select g % 100 from generate_series(1, 20000) g",
        ],
        52,
    ),
    "no_fastupdate": (
        [
            "create table rp287_bt (a int2)",
            "create index rp287_bti on rp287_bt using gin (a) with (fastupdate = off)",
            "insert into rp287_bt select g % 100 from generate_series(1, 20000) g",
        ],
        7,
    ),
}


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("case", list(_RP287_BTREE_GIN), ids=list(_RP287_BTREE_GIN))
def test_btree_gin_index_shapes_have_their_pages(pg: Any, case: str) -> None:
    """btree_gin indexes over other scalar types, NULLs, and rows filled
    through the pending list or the entry tree size as PostgreSQL 15.19's."""
    statements, pages = _RP287_BTREE_GIN[case]
    got = _in_block(
        pg,
        ["create extension if not exists btree_gin", *statements],
        "select pg_relation_size('rp287_bti') / 8192",
    )
    assert got == ("ok", [(pages,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_collated_btree_gin_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over a column collated "C" (which orders by bytes,
    as the model does) was left unmodelled and read 0 from
    `pg_relation_size`; PostgreSQL 15.19 sizes it at 14 pages."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            'create table rp287_bc (a text collate "C")',
            "insert into rp287_bc select 'v' || (g % 500) from generate_series(1, 20000) g",
            "create index rp287_bci on rp287_bc using gin (a)",
        ],
        "select pg_relation_size('rp287_bci') / 8192",
    )
    assert got == ("ok", [(14,)])


_RP287_ICU = {
    "btree_gin_built": (
        [
            "create extension if not exists btree_gin",
            'create table rp287_bu (a text collate "en-US-x-icu")',
            "insert into rp287_bu select 'v' || (g % 500) from generate_series(1, 20000) g",
            "create index rp287_bui on rp287_bu using gin (a)",
        ],
        14,
    ),
    "btree_gin_inserted": (
        [
            "create extension if not exists btree_gin",
            'create table rp287_bu (a text collate "en-US-x-icu")',
            "create index rp287_bui on rp287_bu using gin (a) with (fastupdate=off)",
            "insert into rp287_bu select (array['v','V','\u00e9','e'])[g % 4 + 1] || (g % 500)"
            " from generate_series(1, 20000) g",
        ],
        10,
    ),
    "array_inserted": (
        [
            'create table rp287_bu (a text[] collate "de-x-icu")',
            "create index rp287_bui on rp287_bu using gin (a)",
            "insert into rp287_bu select array['k' || (g % 300), 'Z' || (g % 77),"
            " '\u00e4' || (g % 41)] from generate_series(1, 20000) g",
        ],
        150,
    ),
}


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("case", list(_RP287_ICU), ids=list(_RP287_ICU))
def test_a_linguistically_collated_btree_gin_index_has_its_pages(pg: Any, case: str) -> None:
    """A GIN index over text with an ICU collation orders its keys as
    `varstr_cmp` does under it, and sizes as PostgreSQL 15.19's does (it
    read 0 pages while the model ordered text by bytes only). libc
    collations such as `en_US` are a scope decision: only `C` / `POSIX`
    exist here."""
    statements, pages = _RP287_ICU[case]
    got = _in_block(pg, statements, "select pg_relation_size('rp287_bui') / 8192")
    assert got == ("ok", [(pages,)])


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("case", list(_RP287_MULTI), ids=list(_RP287_MULTI))
def test_multi_column_gin_index_shapes_have_their_pages(pg: Any, case: str) -> None:
    """Multi-column GIN indexes over mixed opclasses, filled after the
    build or holding NULL columns, size as PostgreSQL 15.19's do."""
    statements, pages = _RP287_MULTI[case]
    got = _in_block(pg, statements, "select pg_relation_size('rp287_mmg') / 8192")
    assert got == ("ok", [(pages,)])


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize(("fastupdate", "pages"), [("on", 51), ("off", 7)])
def test_a_partial_gin_index_takes_only_its_rows(pg: Any, fastupdate: str, pages: int) -> None:
    """Rows inserted after CREATE INDEX enter a partial GIN index only when
    its predicate holds (`ExecInsertIndexTuples`), through the pending list
    or straight into the entry tree: PostgreSQL 15.19's sizes."""
    got = _in_block(
        pg,
        [
            "create table rp287_qi (a int[])",
            f"create index rp287_qig on rp287_qi using gin (a) with (fastupdate={fastupdate})"
            " where a[1] < 50",
            "insert into rp287_qi select array[g % 100, g % 7] from generate_series(1, 20000) g",
        ],
        "select pg_relation_size('rp287_qig') / 8192",
    )
    assert got == ("ok", [(pages,)])


# `jsonb_ops` keys (`gin_extract_jsonb`): object keys, values, string
# elements keyed as keys, scalars at the root, a NULL and an empty value,
# strings over 125 bytes keyed by their hash, numerics by their normalised
# text; built over the rows, and filled after the build through the pending
# list or, with fastupdate off, straight into the entry tree. The heap's
# size checks the jsonb datum widths the TIDs come from.
_RP287_JSONB = {
    "flat": [
        "insert into rp287_jt select jsonb_build_object('k', g % 100)"
        " from generate_series(1, 2000) g",
        "build",
    ],
    "nested": [
        "insert into rp287_jt select jsonb_build_object('a', g % 37, 'b',"
        " jsonb_build_object('c', g % 11, 'd', array[g % 5, g % 3]), 'e', (g % 2 = 0))"
        " from generate_series(1, 3000) g",
        "build",
    ],
    "strings": [
        "insert into rp287_jt select jsonb_build_array('s' || (g % 300), 'x', null)"
        " from generate_series(1, 2000) g",
        "build",
    ],
    "long": [
        "insert into rp287_jt select jsonb_build_object('k', repeat('ab', 70) || (g % 400))"
        " from generate_series(1, 2000) g",
        "build",
    ],
    "scale": [
        "insert into rp287_jt select jsonb_build_object('n', ((g % 50)::numeric / 4))"
        " from generate_series(1, 2000) g",
        "build",
    ],
    "scalars": [
        "insert into rp287_jt select to_jsonb(g % 200) from generate_series(1, 1500) g",
        "insert into rp287_jt select '{}'::jsonb from generate_series(1, 10)",
        "insert into rp287_jt select null from generate_series(1, 10)",
        "build",
    ],
    "after": [
        "build",
        "insert into rp287_jt select jsonb_build_object('k', g % 500, 'w', 'v' || (g % 13))"
        " from generate_series(1, 3000) g",
    ],
    "after_nofast": [
        "build_nofast",
        "insert into rp287_jt select jsonb_build_object('k', g % 500, 'w', 'v' || (g % 13))"
        " from generate_series(1, 3000) g",
    ],
}


@pytest.mark.backlog_fixed("RP-287")
def test_jsonb_ops_indexes_and_their_heaps_have_postgres_pages(pg: Any) -> None:
    """PostgreSQL 15.19's heap and `jsonb_ops` GIN index pages, and the
    heap's last TID, for each shape."""
    build = {
        "build": "create index rp287_jg on rp287_jt using gin (j)",
        "build_nofast": "create index rp287_jg on rp287_jt using gin (j) with (fastupdate = off)",
    }
    got = {}
    for name, steps in _RP287_JSONB.items():
        got[name] = _in_block(
            pg,
            ["create table rp287_jt (j jsonb)"] + [build.get(s, s) for s in steps],
            "select pg_relation_size('rp287_jt') / 8192, max(ctid)::text,"
            " pg_relation_size('rp287_jg') / 8192 from rp287_jt",
        )
    assert got == {
        "flat": ("ok", [(15, "(14,96)", 4)]),
        "nested": ("ok", [(50, "(49,11)", 10)]),
        "strings": ("ok", [(13, "(12,116)", 6)]),
        "long": ("ok", [(47, "(46,22)", 7)]),
        "scale": ("ok", [(15, "(14,96)", 2)]),
        "scalars": ("ok", [(10, "(9,107)", 4)]),
        "after": ("ok", [(25, "(24,120)", 32)]),
        "after_nofast": ("ok", [(25, "(24,120)", 9)]),
    }


# Found while measuring RP-287: a UNION branch selecting a bare NULL FROM
# a relation was typed `text`, not `unknown`.
@pytest.mark.backlog_fixed("RP-310")
def test_a_union_branch_selecting_null_from_a_relation_takes_the_other_type(pg: Any) -> None:
    """PostgreSQL 15.19 resolves `unknown` with the other branch's type
    (`select_common_type`): int4 here, jsonb in the second. This server
    typed the NULL branch `text` once it had a FROM, and raised 42804,
    until the set operation read each side's untyped targets from the
    parse tree."""
    got = [
        pg_answer(pg, "select 1 union all select null from (values (1)) v"),
        pg_answer(
            pg,
            "select to_jsonb(g) from generate_series(1, 2) g"
            " union all select null from generate_series(1, 1)",
        ),
    ]
    assert got == [("ok", [(1,), (None,)]), ("ok", [(1,), (2,), (None,)])]


@pytest.mark.backlog_fixed("RP-310")
def test_a_union_branch_selecting_a_string_from_a_relation_takes_the_other_type(
    pg: Any,
) -> None:
    """An untyped string literal is `unknown` like a NULL, FROM or not:
    PostgreSQL 15.19 reads `'2'` by int4's input function, refuses `'x'`
    there (22P02), and a NULL side first takes the right side's numeric."""
    got = [
        pg_answer(pg, "select 1 union all select '2' from (values (1)) v"),
        pg_answer(pg, "select 1 union all select 'x' from (values (1)) v"),
        pg_answer(pg, "select null from (values (1)) v union all select 1.5"),
    ]
    assert got == [
        ("ok", [(1,), (2,)]),
        ("err", "22P02", 'invalid input syntax for type integer: "x"'),
        ("ok", [(None,), (Decimal("1.5"),)]),
    ]


_RP019_SETUP = [
    "create table rp19_a (a int)",
    "create table rp19_b (b int)",
    "insert into rp19_a values (1), (2), (3)",
    "insert into rp19_b values (1), (2), (3)",
    "create sequence rp19_s",
]


@pytest.mark.backlog_fixed("RP-019")
def test_a_volatile_condition_runs_once_a_row_of_its_table(pg: Any) -> None:
    """PostgreSQL 15.19 runs a base relation's quals in its scan: a
    volatile call over one table runs once for each of its rows, in a join
    too, and is never folded while planning. Here it ran once (folded), or
    once per joined row; the counts are the sequence's after each query."""
    queries = [
        "select count(*) from rp19_a where rp19_a.a > nextval('rp19_s') * 0",
        "select last_value from rp19_s",
        "select count(*) from rp19_a, rp19_b where rp19_a.a > nextval('rp19_s') * 0",
        "select last_value from rp19_s",
        "select count(*) from rp19_a join rp19_b on rp19_a.a = rp19_b.b"
        " where rp19_b.b + nextval('rp19_s') * 0 > 1",
        "select last_value from rp19_s",
    ]
    pg.execute("begin")
    try:
        for s in _RP019_SETUP:
            pg.execute(s)
        got = [pg_answer(pg, q) for q in queries]
    finally:
        pg.execute("rollback")
    assert got == [
        ("ok", [(3,)]),
        ("ok", [(3,)]),
        ("ok", [(9,)]),
        ("ok", [(6,)]),
        ("ok", [(2,)]),
        ("ok", [(9,)]),
    ]


@pytest.mark.backlog_fixed("RP-288")
def test_a_select_list_nextval_in_an_autocommit_join_runs_once_a_row(rust_pg: Any) -> None:
    """A join whose select list called `nextval` took one value more than
    its rows (comma join) or one value for every row (JOIN ... ON): the
    two-table join path ran the call once while planning, as a constant.
    PostgreSQL 15.19 runs it once a joined row."""
    got = []
    with rust_pg.connect() as conn:
        for s in ["drop table if exists rp19_a, rp19_b", "drop sequence if exists rp19_s"]:
            conn.execute(s)
        for s in _RP019_SETUP:
            conn.execute(s)
        for q in [
            "select rp19_a.a, nextval('rp19_s') from rp19_a, rp19_b"
            " where rp19_a.a = rp19_b.b order by 1",
            "select rp19_a.a, nextval('rp19_s') from rp19_a join rp19_b"
            " on rp19_a.a = rp19_b.b order by 1",
        ]:
            conn.execute("alter sequence rp19_s restart")
            rows = conn.execute(q).fetchall()
            last = conn.execute("select last_value from rp19_s").fetchone()
            got.append((rows, last))
        conn.execute("drop table rp19_a, rp19_b")
        conn.execute("drop sequence rp19_s")
    assert got == [([(1, 1), (2, 2), (3, 3)], (3,))] * 2


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_date_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over a `date` column was not modelled (only int,
    float, bool and text keys were): PostgreSQL 15.19 sizes this one at 14
    pages; `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bd (a date)",
            "insert into rp287_bd select date '2020-01-01' + (g % 500)"
            " from generate_series(1, 20000) g",
            "create index rp287_bdi on rp287_bd using gin (a)",
        ],
        "select pg_relation_size('rp287_bdi') / 8192",
    )
    assert got == ("ok", [(14,)])


@pytest.mark.backlog_fixed("RP-287")
@pytest.mark.parametrize("typ", ["timestamp", "timestamptz"])
def test_a_btree_gin_timestamp_index_has_its_pages(pg: Any, typ: str) -> None:
    """A btree_gin index over a `timestamp` / `timestamptz` column was not
    modelled: PostgreSQL 15.19 sizes this one at 16 pages; `pg_relation_size`
    read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            f"create table rp287_bts (a {typ})",
            "insert into rp287_bts select timestamp '2020-01-01' + (g % 700) * interval '1 hour'"
            " from generate_series(1, 20000) g",
            "create index rp287_btsi on rp287_bts using gin (a)",
        ],
        "select pg_relation_size('rp287_btsi') / 8192",
    )
    assert got == ("ok", [(16,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_numeric_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over a `numeric` column was not modelled (its keys
    are varlena `numeric`s ordered by `cmp_numerics`): PostgreSQL 15.19
    sizes this one at 15 pages; here `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bn (a numeric)",
            "insert into rp287_bn select (g % 500) / 7.0 from generate_series(1, 20000) g",
            "create index rp287_bni on rp287_bn using gin (a)",
        ],
        "select pg_relation_size('rp287_bni') / 8192",
    )
    assert got == ("ok", [(15,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_numeric_index_of_wide_values_and_nan_has_its_pages(pg: Any) -> None:
    """Wide, negative and NaN `numeric` keys: each key's varlena size
    follows its base-10000 digits, and NaN sorts above every number.
    PostgreSQL 15.19 sizes this index at 175 pages."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bw (a numeric)",
            "insert into rp287_bw select case when g % 97 = 0 then 'NaN'::numeric"
            " else (g - 5000) * 12345.678901::numeric / (g % 13 + 1) end"
            " from generate_series(1, 20000) g",
            "create index rp287_bwi on rp287_bw using gin (a)",
        ],
        "select pg_relation_size('rp287_bwi') / 8192",
    )
    assert got == ("ok", [(175,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_interval_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over an `interval` column was not modelled (16-byte
    keys ordered by `interval_cmp_internal`): PostgreSQL 15.19 sizes this
    one at 177 pages; here `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bi (a interval)",
            "insert into rp287_bi select make_interval(days => g % 500, secs => g % 61)"
            " from generate_series(1, 20000) g",
            "create index rp287_bii on rp287_bi using gin (a)",
        ],
        "select pg_relation_size('rp287_bii') / 8192",
    )
    assert got == ("ok", [(177,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_time_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over a `time` column was not modelled (8-byte keys
    ordered by `time_cmp`): PostgreSQL 15.19 sizes this one at 66 pages;
    here `pg_relation_size` read 0. Building it also needed `make_time` to
    take 60 seconds, as `float_time_overflows` does: it raised 22008."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bt (a time)",
            "insert into rp287_bt select make_time(g % 24, g % 60, (g % 61)::float8)"
            " from generate_series(1, 20000) g",
            "create index rp287_bti on rp287_bt using gin (a)",
        ],
        "select pg_relation_size('rp287_bti') / 8192",
    )
    assert got == ("ok", [(66,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_timetz_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over a `timetz` column was not modelled (12-byte
    keys ordered by `timetz_cmp_internal`, the UTC time then the zone):
    PostgreSQL 15.20 sizes this one at 177 pages; here `pg_relation_size`
    read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_btz (a timetz)",
            "insert into rp287_btz select (make_time(g % 24, g % 60, (g % 61)::float8)::text"
            " || '+' || (g % 13))::timetz from generate_series(1, 20000) g",
            "create index rp287_btzi on rp287_btz using gin (a)",
        ],
        "select pg_relation_size('rp287_btzi') / 8192",
    )
    assert got == ("ok", [(177,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_gin_timetz_array_index_has_its_pages(pg: Any) -> None:
    """A GIN index over `timetz[]` keys each element as `btree_gin`'s
    `timetz_ops` keys a scalar: PostgreSQL 15.20 sizes this one at 184
    pages (two elements a row, some the same instant in another zone)."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_btza (a timetz[])",
            "insert into rp287_btza select array[(make_time(g % 24, g % 60,"
            " (g % 61)::float8)::text || '+' || (g % 13))::timetz,"
            " ('10:00:00-' || (g % 7))::timetz] from generate_series(1, 20000) g",
            "create index rp287_btzai on rp287_btza using gin (a)",
        ],
        "select pg_relation_size('rp287_btzai') / 8192",
    )
    assert got == ("ok", [(184,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_multi_column_btree_gin_timetz_index_has_its_pages(pg: Any) -> None:
    """In a multi-column btree_gin index a `timetz` key follows the
    attnum aligned to 8 (`TimeTzADT` is `typalign` d): PostgreSQL 15.20
    sizes this one at 222 pages."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_btzm (a timetz, b int4)",
            "insert into rp287_btzm select (make_time(g % 24, g % 60,"
            " (g % 61)::float8)::text || '+' || (g % 13))::timetz, g % 100"
            " from generate_series(1, 20000) g",
            "create index rp287_btzmi on rp287_btzm using gin (a, b)",
        ],
        "select pg_relation_size('rp287_btzmi') / 8192",
    )
    assert got == ("ok", [(222,)])


@pytest.mark.backlog_fixed("RP-287")
def test_a_btree_gin_bytea_index_has_its_pages(pg: Any) -> None:
    """A btree_gin index over a `bytea` column was not modelled (varlena
    keys ordered by `byteacmp`, bytewise then by length): PostgreSQL 15.20
    sizes this one at 214 pages; here `pg_relation_size` read 0."""
    got = _in_block(
        pg,
        [
            "create extension if not exists btree_gin",
            "create table rp287_bby (a bytea)",
            "insert into rp287_bby select decode(md5(g::text), 'hex')"
            " from generate_series(1, 20000) g",
            "create index rp287_bbyi on rp287_bby using gin (a)",
        ],
        "select pg_relation_size('rp287_bbyi') / 8192",
    )
    assert got == ("ok", [(214,)])
