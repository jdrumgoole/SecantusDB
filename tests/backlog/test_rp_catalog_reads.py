"""RP-225: the catalog reads PostgreSQL 15.19 counts in
`pg_stat_sys_tables` / `pg_stat_sys_indexes`, scenario by scenario.

PostgreSQL reads its catalogs through each backend's caches (the catalog
cache behind the syscaches, the relation cache, the type cache), so what a
statement scans depends on what that backend already holds: a new session
reads its database, role and settings; its first query on a table builds
the table's and its indexes' descriptors and looks up its name, operators
and statistics; the same query again reads nothing; another session's DDL
makes the reader read the changed entries again. Each scenario runs its
steps over one or more sessions and records, between marks, every system
catalog's and catalog index's `(numscans, tuples_returned,
tuples_fetched)` delta, read by an observer whose own queries are all
cache hits. A mark makes every open session flush its counts
(`pg_stat_force_next_flush()`).

The expected answers were measured on a private PostgreSQL 15.19 cluster
(`initdb -U postgres --locale=C -E UTF8`, `autovacuum = off`, so no worker
reads the catalogs between marks), with the relation cache init files in
place, by running this file as a script:

    DSN="host=127.0.0.1 port=5495 user=postgres"
    PYTHONPATH=. python tests/backlog/test_rp_catalog_reads.py "$DSN"

twice, the two recordings identical. A scenario's objects are created, and
read once by another session (so PostgreSQL's index scans skip the dead
catalog entries earlier runs left), before its first mark.
"""

from __future__ import annotations

import pprint
import sys
import time
from typing import Any

import psycopg
import pytest

from tests.backlog.conftest import PG15_DSN
from tests.backlog.test_rp_batch26 import _dsn

SETUP = [
    "drop view if exists rpc_v",
    "drop table if exists rpc_t, rpc_p cascade",
    "drop function if exists rpc_f(int)",
    "drop role if exists rpc_u",
    "create table rpc_t (id int primary key, v text)",
    "insert into rpc_t values (1, 'a'), (2, 'b')",
    "create table rpc_p (x int, y text)",
    "insert into rpc_p values (1, 'a')",
    "create function rpc_f(int) returns int language sql as 'select $1 + 1'",
    "create view rpc_v as select x, y from rpc_p where x > 0",
    "create role rpc_u login",
    "grant select, insert on rpc_p to rpc_u",
]

WARM = [
    "select * from rpc_t where id = 1",
    "select * from rpc_p",
    "select rpc_f(1)",
    "select * from rpc_v",
    "select relname from pg_class where relname = 'rpc_t'",
    "select * from pg_attribute where attrelid = 'rpc_t'::regclass",
]

TEARDOWN = [
    "drop view if exists rpc_v",
    "drop table if exists rpc_t, rpc_p cascade",
    "drop function if exists rpc_f(int)",
    "drop role if exists rpc_u",
]

# A step is "session|sql" ("session|" only opens it; a session named
# "a::role" connects as that role), or "mark". The sessions close at the
# end, and a last segment holds what their ends read.
SCENARIOS: dict[str, list[str]] = {
    "a new session": ["a|", "mark"],
    "a new session's first statement": ["a|select 1", "mark"],
    "a statement again reads nothing": ["a|", "mark", "a|select 1", "mark", "a|select 1", "mark"],
    "a table by its primary key": [
        "a|",
        "mark",
        "a|select v from rpc_t where id = 1",
        "mark",
        "a|select v from rpc_t where id = 1",
        "mark",
    ],
    "a table without an index": [
        "a|",
        "mark",
        "a|select * from rpc_p",
        "mark",
        "a|select x from rpc_p where x = 1",
        "mark",
        "a|select * from rpc_p",
        "mark",
    ],
    "two tables": ["a|", "mark", "a|select * from rpc_p", "mark", "a|select * from rpc_t", "mark"],
    "a SQL function": ["a|", "mark", "a|select rpc_f(1)", "mark", "a|select rpc_f(2)", "mark"],
    "built-in functions": [
        "a|",
        "mark",
        "a|select now()",
        "mark",
        "a|select length('abc')",
        "mark",
        "a|select upper('a')",
        "mark",
    ],
    "casts": [
        "a|",
        "mark",
        "a|select 2::int8",
        "mark",
        "a|select 'x'",
        "mark",
        "a|select 'x'::text",
        "mark",
    ],
    "a catalog by name": [
        "a|",
        "mark",
        "a|select relname from pg_class where relname = 'rpc_t'",
        "mark",
        "a|select relname from pg_class where relname = 'rpc_t'",
        "mark",
    ],
    "INSERT, and DELETE with IN": [
        "a|",
        "mark",
        "a|insert into rpc_p values (2, 'b')",
        "mark",
        "a|insert into rpc_p values (3, 'c')",
        "mark",
        "a|delete from rpc_p where x in (2, 3)",
        "mark",
    ],
    "INSERT into a table with a key": [
        "a|",
        "mark",
        "a|insert into rpc_t values (10, 'x')",
        "mark",
        "a|insert into rpc_t values (11, 'y')",
        "mark",
        "a|delete from rpc_t where id > 9",
        "mark",
    ],
    "UPDATE": [
        "a|",
        "mark",
        "a|update rpc_p set y = 'z' where x = 1",
        "mark",
        "a|update rpc_p set y = 'a' where x = 1",
        "mark",
    ],
    "count(*)": [
        "a|",
        "mark",
        "a|select count(*) from rpc_p",
        "mark",
        "a|select count(*) from rpc_t",
        "mark",
    ],
    "ORDER BY": [
        "a|",
        "mark",
        "a|select x from rpc_p order by x",
        "mark",
        "a|select y from rpc_p order by y",
        "mark",
        "a|select x from rpc_p order by x desc",
        "mark",
    ],
    "GROUP BY": ["a|", "mark", "a|select x from rpc_p group by x", "mark"],
    "LIMIT": ["a|", "mark", "a|select * from rpc_p limit 1", "mark"],
    "a join": ["a|", "mark", "a|select * from rpc_p join rpc_t on rpc_t.id = rpc_p.x", "mark"],
    "a view": ["a|", "mark", "a|select * from rpc_v", "mark", "a|select * from rpc_v", "mark"],
    "a role that is not a superuser": [
        "a::rpc_u|",
        "mark",
        "a::rpc_u|select 1",
        "mark",
        "a::rpc_u|select x from rpc_p",
        "mark",
    ],
    # Another session's ALTER TABLE invalidates what the reader cached: its
    # next query reads the table's descriptor (and, as ADD COLUMN changed
    # the table's pg_class row, its name and row) again. The ALTERs' own
    # reads are RP-290's; their segments are left out of the comparison.
    "DDL in another session": [
        "a|",
        "b|",
        "mark",
        "a|select v from rpc_t where id = 1",
        "mark",
        "b|alter table rpc_t add column w int",
        "mark",
        "a|select v from rpc_t where id = 1",
        "mark",
        "b|alter table rpc_t drop column w",
        "mark",
        "a|select v from rpc_t where id = 1",
        "mark",
    ],
}

# A built-in catalog's first scan in a session builds its descriptors and
# reads its planner statistics; the reg* input functions look a name up,
# and an operator's oid scan meets its casts and types (RP-316).
FIRST_READS = "a built-in catalog's first reads"
FIRST_READS_STEPS: list[str] = [
    "a|",
    "mark",
    "a|select count(*) from pg_am",
    "mark",
    "a|select 'int4'::regtype::oid",
    "mark",
    "a|select oprname from pg_operator where oid = 96",
    "mark",
    "a|select 'pg_class'::regclass::oid",
    "mark",
    "a|select 'now'::text::regproc::oid",
    "mark",
    "a|select count(*) from pg_namespace",
    "mark",
    "a|select 'pg_catalog'::regnamespace::oid",
    "mark",
]

# The items' gap tests: what PostgreSQL 15.19 reads for statements this
# model did not walk, each `(item, open, steps)`.
GAPS: dict[str, tuple[str, bool, list[str]]] = {
    # ALTER TABLE's own reads: the event trigger cache, the target's lookup
    # and descriptor, ATParseTransformCmd's schema name, the column-name
    # check, pg_class's and pg_attribute's index lists, the descriptor
    # rebuilt at each CommandCounterIncrement, has_subclass; for DROP
    # COLUMN, pg_depend and the other catalogs deleteOneObject scans.
    "an ALTER TABLE's own catalog reads": (
        "RP-290",
        False,
        [
            "b|",
            "mark",
            "b|alter table rpc_t add column w int",
            "mark",
            "b|alter table rpc_t drop column w",
            "mark",
        ],
    ),
    # A pattern whose fixed prefix is all of it, in three new sessions: a
    # regular expression on `name` and a LIKE without a wildcard become the
    # index's `name = text` condition through the operator's support
    # function (`match_pattern_prefix`: the collation's determinism, the
    # equality's membership, its estimator), and the B-tree scan finds the
    # cross-type comparison proc (`_bt_first`); the planner then fails to
    # prove the pattern from the condition (`lookup_proof_cache`). An
    # explicit `name = text` takes the same scan.
    "a pattern's exact match is an index condition": (
        "RP-290",
        False,
        [
            "a|",
            "b|",
            "c|",
            "mark",
            "a|SELECT c.oid FROM pg_catalog.pg_class c "
            "WHERE c.relname OPERATOR(pg_catalog.~) '^(rpc_t)$'",
            "mark",
            "b|SELECT c.oid FROM pg_catalog.pg_class c WHERE c.relname LIKE 'pg\\_am'",
            "mark",
            "c|SELECT c.oid FROM pg_catalog.pg_class c WHERE c.relname = 'rpc_t'::text",
            "mark",
        ],
    ),
    # psql's pattern over one relation: COLLATE's type and collation
    # lookups (the expression's collation then differs from the index's,
    # so the pattern reaches the index only through its support function),
    # and `pg_table_is_visible` on the row the scan returns: the row by oid,
    # and its name in each schema before its own on the path.
    "psql's pattern on one relation": (
        "RP-290",
        False,
        [
            "a|",
            "mark",
            "a|SELECT c.oid, c.relname FROM pg_catalog.pg_class c "
            "WHERE c.relname OPERATOR(pg_catalog.~) '^(rpc_t)$' COLLATE pg_catalog.default "
            "AND pg_catalog.pg_table_is_visible(c.oid)",
            "mark",
        ],
    ),
    # An ORDER BY an index already gives (fixed, RP-934): no Sort, so no sort support
    # (`PrepareSortSupportFromOrderingOp`); and with any query pathkeys,
    # each B-tree's leading columns become pathkeys (`build_index_pathkeys`:
    # their family's equality, and its merge-join families), a column
    # an equality fixes letting the next one in.
    "an ORDER BY an index gives": (
        "RP-934",
        False,
        [
            "a|",
            "b|",
            "mark",
            "a|SELECT c.oid FROM pg_catalog.pg_class c WHERE c.relname = 'rpc_t' "
            "ORDER BY c.relname",
            "mark",
            "b|SELECT c.relname FROM pg_catalog.pg_class c WHERE c.relname = 'rpc_t' "
            "ORDER BY c.relnamespace",
            "mark",
        ],
    ),
    # A system view's rule: pg_stat_user_tables over pg_class, pg_index and
    # pg_namespace, grouped.
    "a statistics view": (
        "RP-290",
        True,
        [
            "a|",
            "mark",
            "a|select seq_scan from pg_stat_user_tables where relname = 'rpc_p'",
            "mark",
        ],
    ),
    # psql's \d pattern query: a regular expression's fixed prefix as an
    # index condition, pg_table_is_visible per row, the join's sort, and
    # the nested loop PostgreSQL's costing keeps (`JOIN_METHOD_STEPS`).
    "psql's describe query": (
        "RP-290",
        False,
        [
            "a|",
            "mark",
            "a|SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c "
            "LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
            "WHERE c.relname OPERATOR(pg_catalog.~) '^(rpc_t)$' COLLATE pg_catalog.default "
            "AND pg_catalog.pg_table_is_visible(c.oid) ORDER BY 2, 3",
            "mark",
        ],
    ),
}


def _connect(dsn: str, session: str) -> Any:
    parts = session.split(":")
    db = parts[1] if len(parts) > 1 and parts[1] else "postgres"
    user = parts[2] if len(parts) > 2 else "postgres"
    return psycopg.connect(
        dsn.replace("user=postgres", f"user={user}") + f" dbname={db}", autocommit=True
    )


class Observer:
    """Reads every system catalog's and catalog index's counters through
    `pg_stat_get_*` by oid: once warm, its own query reads no catalog."""

    def __init__(self, dsn: str, db: str = "") -> None:
        self.conn = _connect(dsn, f"obs:{db}")
        rels = self.conn.execute(
            "select relid::int, relname::text from pg_stat_sys_tables "
            "where schemaname = 'pg_catalog' order by 1"
        ).fetchall()
        idxs = self.conn.execute(
            "select indexrelid::int, indexrelname::text from pg_stat_sys_indexes "
            "where schemaname = 'pg_catalog' order by 1"
        ).fetchall()
        self.names = dict(rels) | dict(idxs)
        self.query = (
            "select o, pg_stat_get_numscans(o), pg_stat_get_tuples_returned(o), "
            "pg_stat_get_tuples_fetched(o) from (values {}) v(o)"
        ).format(",".join(f"({o})" for o in self.names))
        for _ in range(3):
            self.snap()
        # Its warming reads reach the shared counts now, not mid-scenario.
        self.conn.execute("select pg_stat_force_next_flush()")
        time.sleep(1.2)
        self.snap()

    def snap(self) -> dict[str, tuple[int, int, int]]:
        self.conn.execute("select pg_stat_clear_snapshot()")
        return {self.names[o]: (a, b, c) for o, a, b, c in self.conn.execute(self.query).fetchall()}


def _delta(a: dict[str, Any], b: dict[str, Any]) -> dict[str, list[int]]:
    out = {}
    for k in sorted(b):
        d = [y - x for x, y in zip(a.get(k, (0, 0, 0)), b[k], strict=True)]
        if any(d):
            out[k] = d
    return out


def run_scenario(dsn: str, obs: Observer, steps: list[str]) -> list[dict[str, list[int]]]:
    conns: dict[str, Any] = {}
    out = []
    last = obs.snap()
    try:
        for st in steps:
            if st == "mark":
                for c in conns.values():
                    c.execute("select pg_stat_force_next_flush()")
                time.sleep(0.2)
                now = obs.snap()
                out.append(_delta(last, now))
                last = now
                continue
            name, sql = st.split("|", 1)
            if name not in conns:
                conns[name] = _connect(dsn, name)
            if sql:
                conns[name].execute(sql)
    finally:
        for c in conns.values():
            c.close()
    # A session's end reads nothing; its last counts flush as it goes.
    time.sleep(0.5)
    out.append(_delta(last, obs.snap()))
    return out


def catalog_reads(
    dsn: str, scenarios: dict[str, list[str]] | None = None
) -> dict[str, list[dict[str, list[int]]]]:
    scenarios = SCENARIOS if scenarios is None else scenarios
    with _connect(dsn, "setup") as c:
        for s in SETUP:
            c.execute(s)
    with _connect(dsn, "warm") as c:
        for s in WARM:
            c.execute(s)
    obs = Observer(dsn)
    try:
        return {name: run_scenario(dsn, obs, steps) for name, steps in scenarios.items()}
    finally:
        obs.conn.close()
        with _connect(dsn, "teardown") as c:
            for s in TEARDOWN:
                c.execute(s)


EXPECTED: dict[str, Any] = {
    "a new session": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {},
    ],
    "a new session's first statement": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {},
    ],
    "a statement again reads nothing": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {"pg_type_oid_index": [1, 1, 1]},
        {},
        {},
    ],
    "a table by its primary key": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_amproc_fam_proc_index": [1, 4, 4],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {},
        {},
    ],
    "a table without an index": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {},
        {},
    ],
    "two tables": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {
            "pg_amproc_fam_proc_index": [1, 4, 4],
            "pg_attribute_relid_attnum_index": [5, 6, 6],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
        },
        {},
    ],
    "a SQL function": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {},
        {},
    ],
    "built-in functions": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 8, 8],
            "pg_type_oid_index": [9, 9, 9],
            "pg_type_typname_nsp_index": [2, 0, 0],
        },
        {
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 3, 3],
            "pg_type_oid_index": [2, 2, 2],
            "pg_type_typname_nsp_index": [2, 0, 0],
        },
        {},
    ],
    "casts": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_cast_source_target_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
            "pg_type_typname_nsp_index": [1, 1, 1],
        },
        {"pg_type_oid_index": [1, 1, 1]},
        {"pg_type_typname_nsp_index": [1, 1, 1]},
        {},
    ],
    "a catalog by name": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_amop_fam_strat_index": [1, 1, 1],
            "pg_amop_opr_fam_index": [1, 4, 4],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [1, 1, 1],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {"pg_class_relname_nsp_index": [1, 1, 1]},
        {},
    ],
    "INSERT, and DELETE with IN": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [1, 2, 2],
            "pg_class_oid_index": [2, 2, 2],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {},
        {
            "pg_amop_fam_strat_index": [1, 1, 1],
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [4, 4, 4],
            "pg_cast_source_target_index": [12, 6, 6],
            "pg_class_oid_index": [2, 2, 2],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [1, 0, 0],
            "pg_opclass_am_name_nsp_index": [1, 44, 44],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_publication": [1, 0, 0],
            "pg_publication_namespace_pnnspid_pnpubid_index": [1, 0, 0],
            "pg_publication_rel_prrelid_prpubid_index": [1, 0, 0],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {},
    ],
    "INSERT into a table with a key": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 4, 4],
            "pg_attribute_relid_attnum_index": [5, 6, 6],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {},
        {
            "pg_amop_opr_fam_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [2, 2, 2],
            "pg_class_oid_index": [1, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_publication": [1, 0, 0],
            "pg_publication_namespace_pnnspid_pnpubid_index": [1, 0, 0],
            "pg_publication_rel_prrelid_prpubid_index": [1, 0, 0],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {},
    ],
    "UPDATE": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_attribute_relid_attnum_index": [5, 6, 6],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [1, 0, 0],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_publication": [1, 0, 0],
            "pg_publication_namespace_pnnspid_pnpubid_index": [1, 0, 0],
            "pg_publication_rel_prrelid_prpubid_index": [1, 0, 0],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [4, 4, 4],
        },
        {},
        {},
    ],
    "count(*)": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_aggregate_fnoid_index": [1, 1, 1],
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_proc_proname_args_nsp_index": [1, 2, 2],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {
            "pg_amproc_fam_proc_index": [1, 4, 4],
            "pg_attribute_relid_attnum_index": [5, 6, 6],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
        },
        {},
    ],
    "ORDER BY": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amop_fam_strat_index": [4, 4, 4],
            "pg_amop_opr_fam_index": [2, 8, 8],
            "pg_amproc_fam_proc_index": [2, 2, 2],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_cast_source_target_index": [14, 6, 6],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {
            "pg_amop_fam_strat_index": [4, 4, 4],
            "pg_amop_opr_fam_index": [2, 10, 10],
            "pg_amproc_fam_proc_index": [2, 2, 2],
            "pg_cast_source_target_index": [29, 3, 3],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_type_oid_index": [1, 1, 1],
        },
        {"pg_amop_opr_fam_index": [1, 3, 3]},
        {},
    ],
    "GROUP BY": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amop_fam_strat_index": [4, 4, 4],
            "pg_amop_opr_fam_index": [2, 8, 8],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_cast_source_target_index": [14, 6, 6],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {},
    ],
    "LIMIT": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_cast_source_target_index": [1, 1, 1],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {},
    ],
    "a join": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amop_fam_strat_index": [4, 4, 4],
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_amproc_fam_proc_index": [2, 5, 5],
            "pg_attribute_relid_attnum_index": [8, 10, 10],
            "pg_cast_source_target_index": [14, 6, 6],
            "pg_class_oid_index": [7, 7, 7],
            "pg_class_relname_nsp_index": [4, 2, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [3, 3, 3],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [2, 0, 0],
            "pg_statistic_relid_att_inh_index": [4, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {},
    ],
    "a view": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [4, 6, 6],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_rewrite_rel_rulename_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
        },
        {},
        {},
    ],
    "a role that is not a superuser": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_namespace_oid_index": [1, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {"pg_type_oid_index": [1, 1, 1]},
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnum_index": [3, 4, 4],
            "pg_class_oid_index": [3, 3, 3],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {},
    ],
    "DDL in another session": [
        {
            "pg_am": [2, 2, 0],
            "pg_amproc_fam_proc_index": [2, 6, 6],
            "pg_attribute_relid_attnum_index": [8, 14, 14],
            "pg_authid_oid_index": [2, 2, 2],
            "pg_authid_rolname_index": [2, 2, 2],
            "pg_class_oid_index": [4, 4, 4],
            "pg_database_datname_index": [2, 2, 2],
            "pg_database_oid_index": [4, 4, 4],
            "pg_db_role_setting_databaseid_rol_index": [8, 0, 0],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_namespace_nspname_index": [4, 2, 2],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_proc_proname_args_nsp_index": [2, 2, 2],
            "pg_type_oid_index": [2, 2, 2],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_amproc_fam_proc_index": [1, 4, 4],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 0, 0],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnam_index": [1, 0, 0],
            "pg_attribute_relid_attnum_index": [8, 18, 18],
            "pg_class_oid_index": [7, 7, 7],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_event_trigger_evtname_index": [1, 0, 0],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [2, 5, 5],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_namespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
            "pg_type_typname_nsp_index": [1, 1, 1],
        },
        {
            "pg_attribute_relid_attnum_index": [1, 3, 3],
            "pg_class_oid_index": [2, 2, 2],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [1, 0, 0],
        },
        {
            "pg_amproc_fam_proc_index": [2, 7, 7],
            "pg_attribute_relid_attnam_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [33, 69, 68],
            "pg_class_oid_index": [13, 13, 13],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_depend_depender_index": [2, 0, 0],
            "pg_depend_reference_index": [1, 0, 0],
            "pg_description_o_c_o_index": [1, 0, 0],
            "pg_index_indexrelid_index": [6, 6, 6],
            "pg_init_privs_o_c_o_index": [1, 0, 0],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_seclabel_object_index": [1, 0, 0],
            "pg_shdepend_depender_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [1, 0, 0],
        },
        {
            "pg_attribute_relid_attnum_index": [1, 4, 3],
            "pg_class_oid_index": [1, 1, 1],
            "pg_index_indrelid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
        },
        {},
    ],
}


EXPECTED_GAPS: dict[str, Any] = {
    "a built-in catalog's first reads": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_aggregate_fnoid_index": [1, 1, 1],
            "pg_am": [1, 7, 0],
            "pg_amop_fam_strat_index": [2, 2, 2],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [8, 8, 8],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_index_indexrelid_index": [4, 4, 4],
            "pg_index_indrelid_index": [1, 2, 2],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_proc_proname_args_nsp_index": [1, 2, 2],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [5, 5, 5],
        },
        {
            "pg_cast_source_target_index": [1, 1, 1],
            "pg_type_oid_index": [2, 2, 2],
            "pg_type_typname_nsp_index": [3, 3, 3],
        },
        {
            "pg_amop_opr_fam_index": [1, 5, 5],
            "pg_cast_source_target_index": [42, 3, 3],
            "pg_class_oid_index": [1, 1, 1],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_index_indrelid_index": [1, 2, 2],
            "pg_operator_oid_index": [2, 2, 2],
            "pg_operator_oprname_l_r_n_index": [2, 63, 63],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_type_oid_index": [37, 37, 37],
        },
        {
            "pg_cast_source_target_index": [1, 1, 1],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
            "pg_type_typname_nsp_index": [1, 1, 1],
        },
        {
            "pg_cast_source_target_index": [2, 1, 1],
            "pg_proc_oid_index": [3, 3, 3],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
            "pg_type_typname_nsp_index": [2, 2, 2],
        },
        {
            "pg_class_oid_index": [1, 1, 1],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_index_indrelid_index": [1, 2, 2],
            "pg_namespace": [1, 4, 0],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_cast_source_target_index": [1, 1, 1],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
            "pg_type_typname_nsp_index": [1, 1, 1],
        },
        {},
    ],
    "an ALTER TABLE's own catalog reads": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_am": [1, 1, 0],
            "pg_attribute_relid_attnam_index": [1, 0, 0],
            "pg_attribute_relid_attnum_index": [8, 18, 18],
            "pg_class_oid_index": [7, 7, 7],
            "pg_class_relname_nsp_index": [2, 1, 1],
            "pg_event_trigger_evtname_index": [1, 0, 0],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_index_indrelid_index": [2, 5, 5],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_namespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
            "pg_type_typname_nsp_index": [1, 1, 1],
        },
        {
            "pg_amproc_fam_proc_index": [2, 7, 7],
            "pg_attribute_relid_attnam_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [33, 69, 68],
            "pg_class_oid_index": [13, 13, 13],
            "pg_class_relname_nsp_index": [1, 1, 1],
            "pg_depend_depender_index": [2, 0, 0],
            "pg_depend_reference_index": [1, 0, 0],
            "pg_description_o_c_o_index": [1, 0, 0],
            "pg_index_indexrelid_index": [6, 6, 6],
            "pg_init_privs_o_c_o_index": [1, 0, 0],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_seclabel_object_index": [1, 0, 0],
            "pg_shdepend_depender_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [1, 0, 0],
        },
        {},
    ],
    "a pattern's exact match is an index condition": [
        {
            "pg_am": [3, 3, 0],
            "pg_amproc_fam_proc_index": [3, 9, 9],
            "pg_attribute_relid_attnum_index": [12, 21, 21],
            "pg_authid_oid_index": [3, 3, 3],
            "pg_authid_rolname_index": [3, 3, 3],
            "pg_class_oid_index": [6, 6, 6],
            "pg_database_datname_index": [3, 3, 3],
            "pg_database_oid_index": [6, 6, 6],
            "pg_db_role_setting_databaseid_rol_index": [12, 0, 0],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_namespace_nspname_index": [6, 3, 3],
            "pg_opclass_oid_index": [3, 3, 3],
            "pg_proc_oid_index": [3, 3, 3],
            "pg_proc_proname_args_nsp_index": [3, 3, 3],
            "pg_type_oid_index": [3, 3, 3],
        },
        {
            "pg_amop_fam_strat_index": [1, 1, 1],
            "pg_amop_opr_fam_index": [5, 3, 3],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [2, 2, 2],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_collation_oid_index": [1, 1, 1],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_operator_oid_index": [2, 2, 2],
            "pg_operator_oprname_l_r_n_index": [2, 10, 10],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [5, 5, 5],
        },
        {
            "pg_amop_fam_strat_index": [1, 1, 1],
            "pg_amop_opr_fam_index": [5, 3, 3],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [3, 2, 2],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_collation_oid_index": [1, 1, 1],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_operator_oid_index": [2, 2, 2],
            "pg_operator_oprname_l_r_n_index": [2, 4, 4],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [6, 6, 6],
        },
        {
            "pg_amop_fam_strat_index": [1, 1, 1],
            "pg_amop_opr_fam_index": [1, 2, 2],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
            "pg_type_typname_nsp_index": [1, 1, 1],
        },
        {},
    ],
    "psql's pattern on one relation": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_amop_fam_strat_index": [1, 1, 1],
            "pg_amop_opr_fam_index": [1, 1, 1],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [2, 2, 2],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [3, 2, 2],
            "pg_collation_name_enc_nsp_index": [2, 1, 1],
            "pg_collation_oid_index": [1, 1, 1],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_operator_oid_index": [2, 2, 2],
            "pg_operator_oprname_l_r_n_index": [2, 10, 10],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [6, 6, 6],
        },
        {},
    ],
    "an ORDER BY an index gives": [
        {
            "pg_am": [2, 2, 0],
            "pg_amproc_fam_proc_index": [2, 6, 6],
            "pg_attribute_relid_attnum_index": [8, 14, 14],
            "pg_authid_oid_index": [2, 2, 2],
            "pg_authid_rolname_index": [2, 2, 2],
            "pg_class_oid_index": [4, 4, 4],
            "pg_database_datname_index": [2, 2, 2],
            "pg_database_oid_index": [4, 4, 4],
            "pg_db_role_setting_databaseid_rol_index": [8, 0, 0],
            "pg_index_indexrelid_index": [2, 2, 2],
            "pg_namespace_nspname_index": [4, 2, 2],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_proc_proname_args_nsp_index": [2, 2, 2],
            "pg_type_oid_index": [2, 2, 2],
        },
        {
            "pg_amop_fam_strat_index": [4, 4, 4],
            "pg_amop_opr_fam_index": [2, 6, 6],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [22, 1, 1],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {
            "pg_amop_fam_strat_index": [6, 6, 6],
            "pg_amop_opr_fam_index": [3, 12, 12],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [24, 2, 2],
            "pg_class_oid_index": [4, 4, 4],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [1, 3, 3],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_operator_oid_index": [1, 1, 1],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [1, 0, 0],
            "pg_statistic_relid_att_inh_index": [2, 2, 2],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [3, 3, 3],
        },
        {},
    ],
    "a statistics view": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_amop_fam_strat_index": [7, 7, 7],
            "pg_amop_opr_fam_index": [9, 21, 21],
            "pg_amproc_fam_proc_index": [7, 12, 12],
            "pg_attribute_relid_attnum_index": [75, 125, 125],
            "pg_cast_source_target_index": [49, 4, 4],
            "pg_class_oid_index": [13, 13, 13],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_constraint_conrelid_contypid_conname_index": [1, 1, 1],
            "pg_index_indexrelid_index": [5, 5, 5],
            "pg_index_indrelid_index": [7, 10, 10],
            "pg_namespace": [1, 3, 0],
            "pg_namespace_nspname_index": [1, 1, 0],
            "pg_namespace_oid_index": [2, 2, 0],
            "pg_opclass_am_name_nsp_index": [4, 173, 173],
            "pg_opclass_oid_index": [6, 6, 6],
            "pg_operator_oid_index": [10, 10, 10],
            "pg_operator_oprname_l_r_n_index": [1, 1, 1],
            "pg_proc_oid_index": [27, 27, 27],
            "pg_rewrite_rel_rulename_index": [2, 2, 2],
            "pg_statistic_ext_relid_index": [3, 0, 0],
            "pg_statistic_relid_att_inh_index": [8, 7, 7],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [15, 15, 15],
        },
        {},
    ],
    "psql's describe query": [
        {
            "pg_am": [1, 1, 0],
            "pg_amproc_fam_proc_index": [1, 3, 3],
            "pg_attribute_relid_attnum_index": [4, 7, 7],
            "pg_authid_oid_index": [1, 1, 1],
            "pg_authid_rolname_index": [1, 1, 1],
            "pg_class_oid_index": [2, 2, 2],
            "pg_database_datname_index": [1, 1, 1],
            "pg_database_oid_index": [2, 2, 2],
            "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
            "pg_index_indexrelid_index": [1, 1, 1],
            "pg_namespace_nspname_index": [2, 1, 1],
            "pg_opclass_oid_index": [1, 1, 1],
            "pg_proc_oid_index": [1, 1, 1],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_type_oid_index": [1, 1, 1],
        },
        {
            "pg_amop_fam_strat_index": [8, 8, 8],
            "pg_amop_opr_fam_index": [6, 16, 16],
            "pg_amproc_fam_proc_index": [4, 4, 4],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [47, 4, 4],
            "pg_class_oid_index": [6, 6, 6],
            "pg_class_relname_nsp_index": [4, 3, 3],
            "pg_collation_name_enc_nsp_index": [2, 1, 1],
            "pg_collation_oid_index": [1, 1, 1],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [2, 5, 5],
            "pg_namespace": [1, 3, 0],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_namespace_oid_index": [2, 2, 0],
            "pg_opclass_am_name_nsp_index": [4, 170, 170],
            "pg_opclass_oid_index": [4, 4, 4],
            "pg_operator_oid_index": [5, 5, 5],
            "pg_operator_oprname_l_r_n_index": [3, 11, 11],
            "pg_proc_oid_index": [3, 3, 3],
            "pg_proc_proname_args_nsp_index": [1, 1, 1],
            "pg_statistic_ext_relid_index": [2, 0, 0],
            "pg_statistic_relid_att_inh_index": [5, 5, 5],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [14, 14, 14],
        },
        {},
    ],
}


@pytest.mark.backlog_fixed("RP-225")
def test_catalog_reads(rust_pg: Any) -> None:
    got = catalog_reads(_dsn(rust_pg))
    for name in SCENARIOS:
        assert (name, got[name]) == (name, EXPECTED[name])


@pytest.mark.parametrize(
    "name",
    [
        pytest.param(
            n,
            marks=pytest.mark.backlog(item) if is_open else pytest.mark.backlog_fixed(item),
            id=n,
        )
        for n, (item, is_open, _) in GAPS.items()
    ],
)
def test_gap(name: str, rust_pg: Any) -> None:
    got = catalog_reads(_dsn(rust_pg), {name: GAPS[name][2]})
    assert got[name] == EXPECTED_GAPS[name]


# ALTER TABLE on a table with no index, twice each way in one session: the
# first ADD builds what any first DDL of a backend builds (pg_depend's
# descriptor, opened even for a pinned type; pg_class's and pg_attribute's
# index lists); the second reads the table's name and row again (the first
# changed its pg_class row) and rebuilds its descriptor twice; a DROP meets
# the earlier DROP's dead pg_attribute entry once, killing it, and its own
# twice. Measured on PostgreSQL 15.19 (RP-290).
ALTER_TWICE_STEPS = [
    "b|",
    "mark",
    "b|alter table rpc_p add column w int",
    "mark",
    "b|alter table rpc_p add column w2 text",
    "mark",
    "b|alter table rpc_p drop column w2",
    "mark",
    "b|alter table rpc_p drop column w",
    "mark",
]

EXPECTED_ALTER_TWICE: list[dict[str, list[int]]] = [
    {
        "pg_am": [1, 1, 0],
        "pg_amproc_fam_proc_index": [1, 3, 3],
        "pg_attribute_relid_attnum_index": [4, 7, 7],
        "pg_authid_oid_index": [1, 1, 1],
        "pg_authid_rolname_index": [1, 1, 1],
        "pg_class_oid_index": [2, 2, 2],
        "pg_database_datname_index": [1, 1, 1],
        "pg_database_oid_index": [2, 2, 2],
        "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
        "pg_index_indexrelid_index": [1, 1, 1],
        "pg_namespace_nspname_index": [2, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_proc_oid_index": [1, 1, 1],
        "pg_proc_proname_args_nsp_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
    },
    {
        "pg_am": [1, 1, 0],
        "pg_attribute_relid_attnam_index": [1, 0, 0],
        "pg_attribute_relid_attnum_index": [8, 18, 18],
        "pg_class_oid_index": [7, 7, 7],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_event_trigger_evtname_index": [1, 0, 0],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [2, 5, 5],
        "pg_namespace_nspname_index": [1, 1, 1],
        "pg_namespace_oid_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
        "pg_type_typname_nsp_index": [1, 1, 1],
    },
    {
        "pg_attribute_relid_attnam_index": [1, 0, 0],
        "pg_attribute_relid_attnum_index": [2, 7, 7],
        "pg_class_oid_index": [4, 4, 4],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
        "pg_type_typname_nsp_index": [1, 1, 1],
    },
    {
        "pg_amproc_fam_proc_index": [2, 7, 7],
        "pg_attribute_relid_attnam_index": [1, 1, 1],
        "pg_attribute_relid_attnum_index": [33, 71, 70],
        "pg_class_oid_index": [13, 13, 13],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_depend_depender_index": [2, 0, 0],
        "pg_depend_reference_index": [1, 0, 0],
        "pg_description_o_c_o_index": [1, 0, 0],
        "pg_index_indexrelid_index": [6, 6, 6],
        "pg_init_privs_o_c_o_index": [1, 0, 0],
        "pg_opclass_oid_index": [2, 2, 2],
        "pg_seclabel_object_index": [1, 0, 0],
        "pg_shdepend_depender_index": [1, 0, 0],
        "pg_statistic_relid_att_inh_index": [1, 0, 0],
    },
    {
        "pg_attribute_relid_attnam_index": [1, 1, 1],
        "pg_attribute_relid_attnum_index": [3, 11, 9],
        "pg_class_oid_index": [2, 2, 2],
        "pg_depend_depender_index": [2, 0, 0],
        "pg_depend_reference_index": [1, 0, 0],
        "pg_description_o_c_o_index": [1, 0, 0],
        "pg_init_privs_o_c_o_index": [1, 0, 0],
        "pg_seclabel_object_index": [1, 0, 0],
        "pg_shdepend_depender_index": [1, 0, 0],
        "pg_statistic_relid_att_inh_index": [1, 0, 0],
    },
    {},
]


@pytest.mark.backlog_fixed("RP-290")
def test_an_alter_table_twice_each_way(rust_pg: Any) -> None:
    got = catalog_reads(_dsn(rust_pg), {"alter": ALTER_TWICE_STEPS})["alter"]
    assert got == EXPECTED_ALTER_TWICE


# The reg* input functions' name lookups (`regproc.c`), each statement in
# one new session: `regtypein` parses its string as a type name,
# `regclassin` looks the relation up along the path (an explicit schema by
# name first), `regprocin` lists the functions of the name, and
# `regnamespacein` looks the schema up (`pg_catalog`, already looked up by
# the qualified `regclass` before it, is a cache hit); an oid string looks
# nothing up. Measured on PostgreSQL 15.19; the session's start (segment 0)
# is "a new session"'s and is left out.
REG_INPUT_STEPS = [
    "a|",
    "mark",
    "a|select 'int4'::regtype::oid",
    "mark",
    "a|select 'pg_class'::regclass::oid",
    "mark",
    "a|select 'pg_catalog.pg_type'::regclass::oid",
    "mark",
    "a|select 'now'::regproc::oid",
    "mark",
    "a|select 'pg_catalog'::regnamespace::oid",
    "mark",
    "a|select '1259'::regclass::oid",
    "mark",
]

EXPECTED_REG_INPUT: list[dict[str, list[int]]] = [
    {
        "pg_cast_source_target_index": [1, 1, 1],
        "pg_type_oid_index": [3, 3, 3],
        "pg_type_typname_nsp_index": [3, 3, 3],
    },
    {
        "pg_cast_source_target_index": [1, 1, 1],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
        "pg_type_typname_nsp_index": [1, 1, 1],
    },
    {
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_namespace_nspname_index": [1, 1, 1],
    },
    {
        "pg_cast_source_target_index": [1, 1, 1],
        "pg_proc_proname_args_nsp_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
        "pg_type_typname_nsp_index": [1, 1, 1],
    },
    {
        "pg_cast_source_target_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
        "pg_type_typname_nsp_index": [1, 1, 1],
    },
    {},
    {},
]


@pytest.mark.backlog_fixed("RP-316")
def test_the_reg_input_functions_look_names_up(rust_pg: Any) -> None:
    """RP-316 (slice): the reg* input functions made no name lookup."""
    got = catalog_reads(_dsn(rust_pg), {"reg": REG_INPUT_STEPS})["reg"]
    assert got[1:] == EXPECTED_REG_INPUT


# The type and function lookups of "a built-in catalog's first reads", as
# PostgreSQL 15.19 makes them (traced in the backend): `count(*)` over a
# lone catalog scans it with a physical target list, so the executor's
# tuple descriptor looks up every column's type (`pg_am`'s oid, name,
# regproc and char); and `'now'::text::regproc` is a `CoerceViaIO` the
# planner folds as far as it can -- `textout` and `regprocin` fetched by
# `simplify_function`, `cstring`'s type by `evaluate_expr`, and
# `cstring_out` by `cost_qual_eval` pricing the rebuilt coercion over the
# folded `cstring`, since the stable `regprocin` does not fold.
TYPE_AND_PROC_LOOKUPS = ("pg_type_oid_index", "pg_proc_oid_index")


@pytest.mark.backlog_fixed("RP-316")
def test_a_catalog_scans_types_and_an_io_coercions_functions(rust_pg: Any) -> None:
    """RP-316 (slice): a scan under an aggregate looked up none of its row's
    column types, and an I/O coercion's folding fetched no functions."""
    name = FIRST_READS
    got = catalog_reads(_dsn(rust_pg), {name: FIRST_READS_STEPS})[name]

    def only(segments: list[dict[str, list[int]]]) -> list[dict[str, list[int]]]:
        return [{k: v for k, v in seg.items() if k in TYPE_AND_PROC_LOOKUPS} for seg in segments]

    assert only(got) == only(EXPECTED_GAPS[name])


# What `mergejoinscansel` reads for psql's describe query's join clause
# `n.oid = c.relnamespace`: `get_variable_range`'s and `scalarineqsel`'s
# `oid <` and `oid <=` (`get_opcode`), `comparison_ops_are_compatible`'s
# AMOPOPID list of the histogram's `<` and its search for `<=` in oid_ops,
# and `ineq_histogram_selectivity`'s two probes of `pg_namespace_oid_index`
# for its actual ends (`get_actual_variable_range`) as `pg_namespace.oid`'s
# binary search reaches the histogram's first and last bins.
MERGE_SCANSEL = ("pg_amop_opr_fam_index", "pg_namespace_oid_index", "pg_operator_oid_index")


@pytest.mark.backlog_fixed("RP-290")
def test_a_merge_join_clauses_scan_estimate(rust_pg: Any) -> None:
    """RP-290 (slice): costing a merge join read nothing of the merge
    clause's scan estimate (`mergejoinscansel`) beyond its family's `<`
    and `<=`: not the operators' functions, the histogram operator's
    families, nor the probes of the column's index for its actual ends."""
    name = "psql's describe query"
    got = catalog_reads(_dsn(rust_pg), {name: GAPS[name][2]})[name]

    def only(segments: list[dict[str, list[int]]]) -> list[dict[str, list[int]]]:
        return [{k: v for k, v in seg.items() if k in MERGE_SCANSEL} for seg in segments]

    assert only(got) == only(EXPECTED_GAPS[name])


# Two catalogs joined on one equality: the join method PostgreSQL 15's
# costing keeps (`add_paths_to_joinrel`, `set_cheapest`) decides what the
# executor reads. A nested loop's sides and a hash join's outer side are
# scanned with their relation's whole row (`use_physical_tlist`), whose
# tuple descriptor looks up every column's type; a Hash, a Sort or a
# Material asks its input for the columns needed above only; and a nested
# loop's inner side unique for the join clause stops at an outer row's first
# match (`single_match`). With `pg_class` scanned through its relname index
# (psql's describe query, above) the plan is a nested loop over
# `pg_namespace`'s heap, read to `public`, the third row; here
# `relkind = 'v'` makes the `pg_class` side a sequential scan of 138
# estimated rows, and a hash left join over a Hash of `pg_namespace` is the
# cheapest; with `pg_namespace` first in the FROM of an inner join, the
# nested loop has `pg_class` outer, an index-only scan, and reads
# `pg_namespace` to `pg_catalog`, the second row. Every scenario's relation
# lookups also build each B-tree index's pathkeys for the join
# (`has_useful_pathkeys`: a join clause in an equivalence class). Measured
# on a private PostgreSQL 15.20 cluster, twice, the two identical; the same
# recording reproduced psql's describe query's answer above (RP-290). The
# answer holds only where little DDL has run: in one database PostgreSQL
# 15.20 itself answers this on runs 1 to 3 of the module's SETUP and these
# steps, and from run 4 on its nested loop fetches the heap once more
# (`pg_class_relname_nsp_index` `[3, 3, 3]`, not `[3, 3, 2]`), where in a
# database created for each run it answers this at every one of 5 runs (a
# private 15.20 cluster set up as the module docstring says, 2026-11-27).
# So the test runs on a server of its own, never after the module's other
# tests (RP-1145).
JOIN_METHOD_STEPS: dict[str, list[str]] = {
    "a hash join of two catalogs": [
        "a|",
        "mark",
        "a|SELECT c.oid, n.nspname, c.relname FROM pg_catalog.pg_class c "
        "LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
        "WHERE c.relkind = 'v' ORDER BY 2, 3",
        "mark",
    ],
    "a nested loop with the second relation outer": [
        "a|",
        "mark",
        "a|SELECT n.nspname, c.relname FROM pg_catalog.pg_namespace n "
        "JOIN pg_catalog.pg_class c ON n.oid = c.relnamespace "
        "WHERE c.relname = 'pg_class'",
        "mark",
    ],
}

# A new session's reads, as in every scenario, then the statement's.
EXPECTED_JOIN_METHOD: dict[str, list[dict[str, list[int]]]] = {
    "a hash join of two catalogs": [
        EXPECTED_GAPS["psql's describe query"][0],
        {
            "pg_amop_fam_strat_index": [8, 8, 8],
            "pg_amop_opr_fam_index": [6, 19, 19],
            "pg_amproc_fam_proc_index": [3, 3, 3],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [46, 3, 3],
            "pg_class": [1, 418, 0],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [2, 2, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [2, 5, 5],
            "pg_namespace": [1, 4, 0],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_namespace_oid_index": [2, 2, 0],
            "pg_opclass_am_name_nsp_index": [4, 170, 170],
            "pg_opclass_oid_index": [4, 4, 4],
            "pg_operator_oid_index": [4, 4, 4],
            "pg_operator_oprname_l_r_n_index": [2, 2, 2],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_statistic_ext_relid_index": [2, 0, 0],
            "pg_statistic_relid_att_inh_index": [6, 6, 6],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [11, 11, 11],
        },
        {},
    ],
    "a nested loop with the second relation outer": [
        EXPECTED_GAPS["psql's describe query"][0],
        {
            "pg_amop_fam_strat_index": [6, 6, 6],
            "pg_amop_opr_fam_index": [4, 13, 13],
            "pg_amproc_fam_proc_index": [1, 1, 1],
            "pg_attribute_relid_attnum_index": [7, 8, 8],
            "pg_cast_source_target_index": [24, 2, 2],
            "pg_class_oid_index": [5, 5, 5],
            "pg_class_relname_nsp_index": [3, 3, 2],
            "pg_index_indexrelid_index": [3, 3, 3],
            "pg_index_indrelid_index": [2, 5, 5],
            "pg_namespace": [1, 2, 0],
            "pg_namespace_nspname_index": [1, 1, 1],
            "pg_namespace_oid_index": [2, 2, 0],
            "pg_opclass_am_name_nsp_index": [2, 85, 85],
            "pg_opclass_oid_index": [2, 2, 2],
            "pg_operator_oid_index": [4, 4, 4],
            "pg_operator_oprname_l_r_n_index": [2, 2, 2],
            "pg_proc_oid_index": [2, 2, 2],
            "pg_statistic_ext_relid_index": [2, 0, 0],
            "pg_statistic_relid_att_inh_index": [4, 4, 4],
            "pg_tablespace_oid_index": [1, 1, 1],
            "pg_type_oid_index": [4, 4, 4],
        },
        {},
    ],
}


@pytest.mark.backlog_fixed("RP-290")
def test_a_catalog_joins_method_decides_its_reads(tmp_path: Any) -> None:
    """RP-290 (slice): a join of two catalogs was walked as a hash join
    whatever PostgreSQL's costing chose: its scans' tuple descriptors were
    the columns needed above, never the whole row, and the inner
    `pg_namespace` was read whole once, where a nested loop's unique inner
    stops at each outer row's match; and a join's relations built no index
    pathkeys without an ORDER BY of their own.

    On a server of its own: the nested loop's index-only probe of
    `pg_class_relname_nsp_index` fetches no heap tuple while `pg_class`'s
    own row is on an all-visible block, and the module's server, after the
    other tests' CREATE TABLEs placed rows on that block, has cleared its
    bit (a heap fetch more, as on PostgreSQL)."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server:
        got = catalog_reads(_dsn(server), JOIN_METHOD_STEPS)

    for name, want in EXPECTED_JOIN_METHOD.items():
        assert (name, got[name]) == (name, want)


# RP-290, a view's rules: what a PREPARE, which analyses and rewrites its
# query and plans nothing, reads of them. Measured on private PostgreSQL
# 15.20 clusters (`initdb -U postgres --locale=C -E UTF8`, `autovacuum =
# off`), twice on one and once on a fresh one, the three the same.
# `pg_toast_2618` and its index (by oid, as the observer lists only
# `pg_catalog`) are here too: a rule whose `ev_action` PostgreSQL moved out
# of line is fetched through them.
RULE_VIEWS = [
    "create view rpc_left as select a.id, b.y from rpc_t a left join rpc_p b on a.id = b.x",
    "create view rpc_sub as select x from rpc_p "
    "where x in (select a.id from rpc_t a join rpc_t b on a.id = b.id)",
    "create view rpc_cte as with q as (select a.id from rpc_t a join rpc_p b on a.id = b.x) "
    "select id from q",
    "create view rpc_nest as select s.id, t.y from rpc_left s join rpc_p t on t.x = s.id",
    "create view rpc_wide as select "
    + ", ".join(f"id + {i} as c{i}" for i in range(120))
    + " from rpc_t",
]
RULE_QUERIES = {
    "a small rule": "select 1 from pg_locks",
    "three rules": "select 1 from pg_settings",
    "a rule out of line": "select 1 from pg_tables",
    "a rule of five chunks": "select 1 from pg_indexes",
    "a view of a view": "select 1 from pg_user",
    "a function's columns in a join": "select 1 from pg_stat_activity",
    "the statistics view": "select seq_scan from pg_stat_user_tables where relname = 'rpc_p'",
    "a user's table": "select v from rpc_t where id = 1",
    "a user's join": "select id from rpc_left",
    "a user's sublink": "select x from rpc_sub",
    "a user's CTE": "select id from rpc_cte",
    "a user's view of a view": "select id from rpc_nest",
    "a user's rule out of line": "select c0 from rpc_wide",
}


def rule_reads(dsn: str) -> dict[str, dict[str, list[int]]]:
    """What a PREPARE of each of `RULE_QUERIES` reads in a new session."""
    with _connect(dsn, "setup") as c:
        for s in SETUP + RULE_VIEWS:
            c.execute(s)
    with _connect(dsn, "warm") as c:
        for s in WARM:
            c.execute(s)
        for view in RULE_VIEWS:
            c.execute(f"select * from {view.split()[2]}")
    obs = Observer(dsn)
    obs.names |= {2838: "pg_toast_2618", 2839: "pg_toast_2618_index"}
    obs.query = obs.query.replace("(values ", "(values (2838),(2839),", 1)
    out = {}
    try:
        obs.snap()
        for name, query in RULE_QUERIES.items():
            steps = ["a|", "mark", f"a|prepare p as {query}", "mark"]
            out[name] = run_scenario(dsn, obs, steps)[1]
    finally:
        obs.conn.close()
        with _connect(dsn, "teardown") as c:
            for view in reversed(RULE_VIEWS):
                c.execute(f"drop view if exists {view.split()[2]}")
            for s in TEARDOWN:
                c.execute(s)
    return out


RULE_READS: dict[str, dict[str, list[int]]] = {
    "a small rule": {
        "pg_attribute_relid_attnum_index": [1, 16, 16],
        "pg_class_oid_index": [1, 1, 1],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
    },
    "three rules": {
        "pg_attribute_relid_attnum_index": [1, 17, 17],
        "pg_class_oid_index": [1, 1, 1],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 3, 3],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a rule out of line": {
        "pg_amproc_fam_proc_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [49, 59, 59],
        "pg_class_oid_index": [4, 4, 4],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [1, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_toast_2618_index": [1, 2, 2],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a rule of five chunks": {
        "pg_amproc_fam_proc_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [70, 77, 77],
        "pg_class_oid_index": [4, 4, 4],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [1, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_toast_2618_index": [1, 5, 5],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a view of a view": {
        "pg_amproc_fam_proc_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [23, 42, 42],
        "pg_class_oid_index": [5, 5, 5],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [1, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [2, 2, 2],
        "pg_toast_2618_index": [1, 2, 2],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a function's columns in a join": {
        "pg_amproc_fam_proc_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [35, 59, 59],
        "pg_class_oid_index": [4, 4, 4],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [1, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_proc_oid_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_toast_2618_index": [1, 3, 3],
        "pg_type_oid_index": [9, 9, 9],
    },
    "the statistics view": {
        "pg_amproc_fam_proc_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [66, 113, 113],
        "pg_class_oid_index": [5, 5, 5],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [1, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_operator_oid_index": [1, 1, 1],
        "pg_operator_oprname_l_r_n_index": [1, 1, 1],
        "pg_proc_oid_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [2, 2, 2],
        "pg_toast_2618_index": [2, 5, 5],
        "pg_type_oid_index": [3, 3, 3],
    },
    "a user's table": {
        "pg_am": [1, 1, 0],
        "pg_attribute_relid_attnum_index": [1, 2, 2],
        "pg_class_oid_index": [2, 2, 2],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_operator_oid_index": [1, 1, 1],
        "pg_operator_oprname_l_r_n_index": [1, 1, 1],
        "pg_proc_oid_index": [1, 1, 1],
        "pg_type_oid_index": [2, 2, 2],
    },
    "a user's join": {
        "pg_am": [1, 1, 0],
        "pg_attribute_relid_attnum_index": [7, 10, 10],
        "pg_class_oid_index": [5, 5, 5],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a user's sublink": {
        "pg_am": [1, 1, 0],
        "pg_attribute_relid_attnum_index": [5, 7, 7],
        "pg_class_oid_index": [5, 5, 5],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a user's CTE": {
        "pg_am": [1, 1, 0],
        "pg_attribute_relid_attnum_index": [7, 9, 9],
        "pg_class_oid_index": [5, 5, 5],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a user's view of a view": {
        "pg_am": [1, 1, 0],
        "pg_attribute_relid_attnum_index": [10, 14, 14],
        "pg_class_oid_index": [6, 6, 6],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_rewrite_rel_rulename_index": [2, 2, 2],
        "pg_type_oid_index": [1, 1, 1],
    },
    "a user's rule out of line": {
        "pg_am": [1, 1, 0],
        "pg_amproc_fam_proc_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [8, 131, 131],
        "pg_class_oid_index": [6, 6, 6],
        "pg_class_relname_nsp_index": [2, 1, 1],
        "pg_index_indexrelid_index": [2, 2, 2],
        "pg_index_indrelid_index": [1, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_rewrite_rel_rulename_index": [1, 1, 1],
        "pg_toast_2618_index": [1, 3, 3],
        "pg_type_oid_index": [1, 1, 1],
    },
}


@pytest.mark.backlog_fixed("RP-290")
def test_a_views_rules_are_read_and_rewritten(rust_pg: Any) -> None:
    """RP-290, in part: a system view's descriptor counted one `pg_rewrite`
    row and nothing else of its rule, and a PREPARE counted nothing. Each
    rule is read, its `ev_action` fetched from `pg_toast_2618` when it was
    moved out of line, and its query rewritten: its relations opened, its
    joins' columns checked (`AcquireRewriteLocks`), its tables' row
    security, and on into the views, subqueries, CTEs and sublinks it
    holds."""
    assert rule_reads(_dsn(rust_pg)) == RULE_READS


@pytest.mark.backlog_fixed("RP-316")
def test_a_built_in_catalogs_first_reads(rust_pg: Any) -> None:
    """RP-316: a new session's first reads of a built-in catalog were not
    PostgreSQL's -- `pg_am`'s two indexes were taken as held by the init
    file (`CatalogCacheInitializeCache` never opens them, as `touch_index`
    is false for `AMOID` / `AMNAME`); a `count(*)`, which an index-only
    scan of any B-tree can answer, read no index's leading-column
    statistics for `btcostestimate`; and an implicit coercion took the
    I/O path to a string type, which `find_coercion_pathway` allows only
    from `COERCION_ASSIGNMENT`, so `oid = 96` checked three operator
    candidates' right side PostgreSQL rejects on the left."""
    got = catalog_reads(_dsn(rust_pg), {FIRST_READS: FIRST_READS_STEPS})[FIRST_READS]
    assert got == EXPECTED_GAPS[FIRST_READS]


def catalog_blocks(dsn: str) -> list[dict[str, int]]:
    """The heap blocks each catalog counts in `pg_statio_sys_tables` over
    `INDEX_BLOCK_STEPS`, which read this module's objects' catalog rows:
    rows added after `initdb`. Measured in a fresh database
    (`after_ddl_cycles`), as the other answers that follow the heap's
    places are: where `rpc_t`'s rows go depends on the DDL that database
    ran before them. In the shared database that DDL is whatever the
    module's earlier tests on the same server ran, and under xdist
    (`--dist worksteal`) that changes from run to run (RP-1111)."""
    return after_ddl_cycles(dsn, 1, INDEX_BLOCK_STEPS)


EXPECTED_CATALOG_BLOCKS: list[dict[str, int]] = [
    {
        "pg_am": 1,
        "pg_amproc": 1,
        "pg_attribute": 4,
        "pg_authid": 2,
        "pg_class": 2,
        "pg_database": 3,
        "pg_index": 1,
        "pg_namespace": 1,
        "pg_opclass": 1,
        "pg_proc": 2,
        "pg_type": 1,
    },
    {
        "pg_amop": 4,
        "pg_attribute": 7,
        "pg_class": 7,
        "pg_index": 5,
        "pg_operator": 2,
        "pg_proc": 1,
        "pg_statistic": 1,
        "pg_tablespace": 1,
        "pg_type": 3,
    },
    {
        "pg_am": 1,
        "pg_amop": 3,
        "pg_amproc": 1,
        "pg_attribute": 3,
        "pg_class": 4,
        "pg_index": 2,
        "pg_opclass": 1,
        "pg_operator": 2,
        "pg_proc": 1,
        "pg_type": 2,
    },
    {},
]


@pytest.mark.backlog_fixed("RP-291")
def test_catalog_blocks(rust_pg: Any) -> None:
    """PostgreSQL 15.19: the heap blocks behind every catalog row a scan
    returns, `initdb`'s or a later one's. A row CREATE TABLE wrote had no
    place, so a lookup that returned it read no heap block; now each is
    placed where PostgreSQL puts it (`catalog_places.rs`)."""
    assert catalog_blocks(_dsn(rust_pg)) == EXPECTED_CATALOG_BLOCKS


# RP-291, its first slice: the pages a catalog index scan reads, as
# PostgreSQL 15.19 counts them in `pg_statio_sys_indexes` -- the metapage on
# the backend's first scan of the index, the way down from the root, and
# each leaf the scan walks across -- over `initdb`'s own index pages
# (`pg15_catalog_indexes.txt`). Measured on the private cluster the module
# docstring describes; `blocks_fetched` per catalog index, a new session's
# start and then its statement.
INDEX_BLOCK_STEPS = [
    "a|",
    "mark",
    "a|select relname from pg_class where relname = 'rpc_t'",
    "mark",
    "a|select * from rpc_t where id = 1",
    "mark",
]


def index_blocks(dsn: str) -> list[dict[str, int]]:
    """Each catalog index's `blocks_fetched` delta between `INDEX_BLOCK_STEPS`'
    marks, as `run_scenario` takes them."""
    return _block_deltas(dsn, INDEX_BLOCK_STEPS, "pg_stat_sys_indexes", "indexrelid", True)


def _block_deltas(
    dsn: str, steps: list[str], view: str, column: str, setup: bool, db: str = ""
) -> list[dict[str, int]]:
    """Each catalog relation of `view`'s `blocks_fetched` delta between
    `steps`' marks ("drop" takes one and drops it), and over the sessions'
    ends; with `setup`, over the
    module's objects, created and warmed first. Every session is in
    database `db` (`postgres` when empty)."""
    if setup:
        with _connect(dsn, f"setup:{db}") as c:
            for s in SETUP:
                c.execute(s)
        with _connect(dsn, f"warm:{db}") as c:
            for s in WARM:
                c.execute(s)
    obs = Observer(dsn, db)
    rels = [
        o
        for (o,) in obs.conn.execute(
            f"select {column}::int from {view} where schemaname = 'pg_catalog'"
        ).fetchall()
    ]
    query = "select o, pg_stat_get_blocks_fetched(o) from (values {}) v(o)".format(
        ",".join(f"({o})" for o in rels)
    )

    def snap() -> dict[str, int]:
        obs.conn.execute("select pg_stat_clear_snapshot()")
        return {obs.names[o]: n for o, n in obs.conn.execute(query).fetchall()}

    for _ in range(3):
        snap()
    obs.conn.execute("select pg_stat_force_next_flush()")
    time.sleep(1.2)
    conns: dict[str, Any] = {}
    out = []
    last = snap()

    def delta() -> dict[str, int]:
        nonlocal last
        now = snap()
        d = {k: v - last.get(k, 0) for k, v in sorted(now.items()) if v != last.get(k, 0)}
        last = now
        return d

    try:
        for st in steps:
            if st in ("mark", "drop"):
                for c in conns.values():
                    c.execute("select pg_stat_force_next_flush()")
                time.sleep(0.2)
                d = delta()
                if st == "mark":
                    out.append(d)
                continue
            name, sql = st.split("|", 1)
            if name not in conns:
                conns[name] = _connect(dsn, name if ":" in name else f"{name}:{db}")
            if sql:
                conns[name].execute(sql)
        for c in conns.values():
            c.close()
        time.sleep(0.5)
        out.append(delta())
        return out
    finally:
        obs.conn.close()
        if setup:
            with _connect(dsn, f"teardown:{db}") as c:
                for s in TEARDOWN:
                    c.execute(s)


EXPECTED_INDEX_BLOCKS: list[dict[str, int]] = [
    {
        "pg_amproc_fam_proc_index": 3,
        "pg_attribute_relid_attnum_index": 9,
        "pg_authid_oid_index": 2,
        "pg_authid_rolname_index": 2,
        "pg_class_oid_index": 5,
        "pg_database_datname_index": 2,
        "pg_database_oid_index": 3,
        "pg_db_role_setting_databaseid_rol_index": 8,
        "pg_index_indexrelid_index": 2,
        "pg_namespace_nspname_index": 3,
        "pg_opclass_oid_index": 2,
        "pg_proc_oid_index": 3,
        "pg_proc_proname_args_nsp_index": 3,
        "pg_type_oid_index": 3,
    },
    {
        "pg_amop_fam_strat_index": 3,
        "pg_amop_opr_fam_index": 3,
        "pg_attribute_relid_attnum_index": 14,
        "pg_class_oid_index": 8,
        "pg_class_relname_nsp_index": 5,
        "pg_class_tblspc_relfilenode_index": 1,
        "pg_index_indexrelid_index": 3,
        "pg_index_indrelid_index": 2,
        "pg_operator_oid_index": 3,
        "pg_operator_oprname_l_r_n_index": 3,
        "pg_proc_oid_index": 2,
        "pg_statistic_ext_relid_index": 2,
        "pg_statistic_relid_att_inh_index": 2,
        "pg_tablespace_oid_index": 2,
        "pg_type_oid_index": 6,
    },
    {
        "pg_amop_opr_fam_index": 2,
        "pg_amproc_fam_proc_index": 2,
        "pg_attribute_relid_attnum_index": 6,
        "pg_class_oid_index": 6,
        "pg_class_relname_nsp_index": 4,
        "pg_index_indexrelid_index": 1,
        "pg_index_indrelid_index": 1,
        "pg_opclass_oid_index": 1,
        "pg_operator_oid_index": 2,
        "pg_operator_oprname_l_r_n_index": 2,
        "pg_proc_oid_index": 2,
        "pg_statistic_ext_relid_index": 2,
        "pg_statistic_relid_att_inh_index": 2,
        "pg_type_oid_index": 4,
    },
    {},
]


@pytest.mark.backlog_fixed("RP-291")
def test_catalog_index_blocks(rust_pg: Any) -> None:
    """The index part of RP-291, its first slice (2026-11-01)."""
    assert index_blocks(_dsn(rust_pg)) == EXPECTED_INDEX_BLOCKS


# RP-291, its heap slice: the heap blocks a catalog scan reads, as
# PostgreSQL 15.19 counts them in `pg_statio_sys_tables` -- an index scan's
# fetch of each tuple it returns (a block again only after another), a
# sequential scan's every block -- over reads that meet only `initdb`'s own
# rows (no object of this module's), whose places `pg15_catalog_heaps.txt`
# records. Measured as `EXPECTED_INDEX_BLOCKS` was.
HEAP_BLOCK_STEPS = [
    "a|",
    "mark",
    "a|select typname from pg_type where oid = 23",
    "mark",
    "a|select 'postgres'::regrole::oid",
    "mark",
    # The first scan of each builds the table's descriptors (not yet the
    # same reads as PostgreSQL's, RP-316); the second scans its heap alone.
    "a|select count(*) from pg_namespace",
    "a|select count(*) from pg_am",
    "drop",
    "a|select count(*) from pg_namespace",
    "mark",
    "a|select count(*) from pg_am",
    "mark",
]


def heap_blocks(dsn: str) -> list[dict[str, int]]:
    """Each catalog's `blocks_fetched` delta between `HEAP_BLOCK_STEPS`' marks."""
    return _block_deltas(dsn, HEAP_BLOCK_STEPS, "pg_stat_sys_tables", "relid", False)


EXPECTED_HEAP_BLOCKS: list[dict[str, int]] = [
    {
        "pg_am": 1,
        "pg_amproc": 1,
        "pg_attribute": 4,
        "pg_authid": 2,
        "pg_class": 2,
        "pg_database": 3,
        "pg_index": 1,
        "pg_namespace": 1,
        "pg_opclass": 1,
        "pg_proc": 2,
        "pg_type": 1,
    },
    {
        "pg_amop": 4,
        "pg_attribute": 4,
        "pg_cast": 3,
        "pg_class": 4,
        "pg_index": 3,
        "pg_operator": 43,
        "pg_proc": 1,
        "pg_statistic": 2,
        "pg_tablespace": 1,
        "pg_type": 43,
    },
    {"pg_cast": 1, "pg_type": 3},
    {"pg_namespace": 1},
    {"pg_am": 1},
    {},
]


@pytest.mark.backlog_fixed("RP-291")
def test_catalog_heap_blocks(rust_pg: Any) -> None:
    """The heap part of RP-291 over `initdb`'s rows (2026-11-01)."""
    assert heap_blocks(_dsn(rust_pg)) == EXPECTED_HEAP_BLOCKS


# RP-291, its index-only slice: a catalog read directly through an index
# holding every column it reads is an index-only scan (`IndexOnlyNext`),
# which reads the visibility map's page once and fetches from the heap only
# a tuple whose block the map does not mark all-visible -- a block `initdb`
# left all-visible is not read, and a row written since (`rpc_t`'s) is on a
# page its write cleared. The blocks each catalog counts in
# `pg_statio_sys_tables` and each catalog index's `(numscans,
# tuples_returned, tuples_fetched)`, measured as `EXPECTED_INDEX_BLOCKS`
# was, on a fresh private cluster.
INDEX_ONLY_STEPS = [
    "a|",
    "mark",
    "a|select relname from pg_class where relname = 'rpc_t'",
    "mark",
    "a|select typname from pg_type where typname = 'int4'",
    "mark",
    "a|select relname from pg_class where relname = 'rpc_p'",
    "mark",
]


def index_only_blocks(dsn: str) -> list[dict[str, int]]:
    """Each catalog's `blocks_fetched` delta between `INDEX_ONLY_STEPS`' marks."""
    return _block_deltas(dsn, INDEX_ONLY_STEPS, "pg_stat_sys_tables", "relid", True)


EXPECTED_INDEX_ONLY_BLOCKS: list[dict[str, int]] = [
    {
        "pg_am": 1,
        "pg_amproc": 1,
        "pg_attribute": 4,
        "pg_authid": 2,
        "pg_class": 2,
        "pg_database": 3,
        "pg_index": 1,
        "pg_namespace": 1,
        "pg_opclass": 1,
        "pg_proc": 2,
        "pg_type": 1,
    },
    {
        "pg_amop": 4,
        "pg_attribute": 7,
        "pg_class": 7,
        "pg_index": 5,
        "pg_operator": 2,
        "pg_proc": 1,
        "pg_statistic": 1,
        "pg_tablespace": 1,
        "pg_type": 3,
    },
    {"pg_class": 2, "pg_index": 1, "pg_statistic": 1, "pg_type": 1},
    {"pg_class": 2},
    {},
]

EXPECTED_INDEX_ONLY_READS: Any = [
    {
        "pg_am": [1, 1, 0],
        "pg_amproc_fam_proc_index": [1, 3, 3],
        "pg_attribute_relid_attnum_index": [4, 7, 7],
        "pg_authid_oid_index": [1, 1, 1],
        "pg_authid_rolname_index": [1, 1, 1],
        "pg_class_oid_index": [2, 2, 2],
        "pg_database_datname_index": [1, 1, 1],
        "pg_database_oid_index": [2, 2, 2],
        "pg_db_role_setting_databaseid_rol_index": [4, 0, 0],
        "pg_index_indexrelid_index": [1, 1, 1],
        "pg_namespace_nspname_index": [2, 1, 1],
        "pg_opclass_oid_index": [1, 1, 1],
        "pg_proc_oid_index": [1, 1, 1],
        "pg_proc_proname_args_nsp_index": [1, 1, 1],
        "pg_type_oid_index": [1, 1, 1],
    },
    {
        "pg_amop_fam_strat_index": [1, 1, 1],
        "pg_amop_opr_fam_index": [1, 4, 4],
        "pg_attribute_relid_attnum_index": [7, 8, 8],
        "pg_class_oid_index": [4, 4, 4],
        "pg_class_relname_nsp_index": [2, 2, 2],
        "pg_index_indexrelid_index": [3, 3, 3],
        "pg_index_indrelid_index": [1, 3, 3],
        "pg_operator_oid_index": [1, 1, 1],
        "pg_operator_oprname_l_r_n_index": [1, 1, 1],
        "pg_proc_oid_index": [1, 1, 1],
        "pg_statistic_ext_relid_index": [1, 0, 0],
        "pg_statistic_relid_att_inh_index": [1, 1, 1],
        "pg_tablespace_oid_index": [1, 1, 1],
        "pg_type_oid_index": [3, 3, 3],
    },
    {
        "pg_class_oid_index": [1, 1, 1],
        "pg_class_relname_nsp_index": [1, 1, 1],
        "pg_index_indrelid_index": [1, 2, 2],
        "pg_statistic_ext_relid_index": [1, 0, 0],
        "pg_statistic_relid_att_inh_index": [1, 1, 1],
        "pg_type_typname_nsp_index": [1, 1, 0],
    },
    {"pg_class_relname_nsp_index": [1, 1, 1]},
    {},
]


@pytest.mark.backlog_fixed("RP-291")
def test_an_index_only_catalog_scan_reads_the_visibility_map(rust_pg: Any) -> None:
    """The index-only part of RP-291 (2026-11-13). `secantusd-pg` counted
    an index-only scan as an index scan: no visibility map page, a heap
    block for every tuple however all-visible its block, and none for a row
    written after `initdb`."""
    dsn = _dsn(rust_pg)
    assert index_only_blocks(dsn) == EXPECTED_INDEX_ONLY_BLOCKS
    assert catalog_reads(dsn, {"x": INDEX_ONLY_STEPS})["x"] == EXPECTED_INDEX_ONLY_READS


# RP-291: DDL's rows clear the visibility map bit of each `initdb` page they
# are written to (`heap_insert`'s `visibilitymap_clear`), so an index-only
# scan then fetches the `initdb` rows on that page too. `pg_class`'s row
# for `pg_type` is on block 0, where a fresh database's first CREATE TABLE
# puts its rows; `pg_class`'s own is on block 7, which a fresh database's
# first three cycles of this module's DDL never reach and its fourth does.
# Each is measured in a fresh database of its own (as the module's other
# answers are not: the shared database's pages hold whatever the module's
# earlier tests wrote, so a run under xdist moves them), after `k - 1`
# cycles of SETUP, WARM and TEARDOWN and then SETUP and WARM once more,
# on a private PostgreSQL 15.20 cluster (whose initdb `pg_class`,
# `pg_type` and `pg_index` heaps are 15.19's, page for page), twice, the
# two recordings identical.
CLEARED_VM_STEPS = [
    "a|",
    "mark",
    "a|select relname from pg_class where relname = 'pg_type'",
    "mark",
    "a|select oid from pg_class where oid = 1259",
    "mark",
]

EXPECTED_CLEARED_VM_BLOCKS: list[dict[str, int]] = [
    {
        "pg_am": 1,
        "pg_amproc": 1,
        "pg_attribute": 4,
        "pg_authid": 2,
        "pg_class": 2,
        "pg_database": 3,
        "pg_index": 1,
        "pg_namespace": 1,
        "pg_opclass": 1,
        "pg_proc": 2,
        "pg_type": 1,
    },
    {
        "pg_amop": 4,
        "pg_attribute": 7,
        "pg_class": 7,
        "pg_index": 5,
        "pg_operator": 2,
        "pg_proc": 1,
        "pg_statistic": 1,
        "pg_tablespace": 1,
        "pg_type": 3,
    },
    {
        "pg_amop": 4,
        "pg_cast": 3,
        "pg_class": 1,
        "pg_operator": 43,
        "pg_proc": 1,
        "pg_statistic": 1,
        "pg_type": 39,
    },
    {},
]


def after_ddl_cycles(dsn: str, k: int, steps: list[str]) -> list[dict[str, int]]:
    """`_block_deltas` over `steps` in a fresh database, after `k - 1`
    cycles of the module's SETUP, WARM and TEARDOWN there."""
    db = f"rp291_k{k}"
    with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as c:
        c.execute(f"drop database if exists {db}")
        c.execute(f"create database {db}")
    try:
        for _ in range(k - 1):
            for group, name in ((SETUP, "setup"), (WARM, "warm"), (TEARDOWN, "teardown")):
                with _connect(dsn, f"{name}:{db}") as c:
                    for s in group:
                        c.execute(s)
        return _block_deltas(dsn, steps, "pg_stat_sys_tables", "relid", True, db)
    finally:
        with psycopg.connect(dsn + " dbname=postgres", autocommit=True) as c:
            c.execute(f"drop database if exists {db}")


@pytest.mark.backlog_fixed("RP-291")
def test_a_page_ddl_wrote_to_is_not_all_visible(rust_pg: Any) -> None:
    """PostgreSQL 15.19: once DDL has written a catalog row to an `initdb`
    page, an index-only scan fetches that page's rows from the heap, and a
    page no DDL wrote stays all-visible. The rows DDL wrote had no place,
    so every `initdb` page kept its bit."""
    assert after_ddl_cycles(_dsn(rust_pg), 1, CLEARED_VM_STEPS) == EXPECTED_CLEARED_VM_BLOCKS


# One `pg_class` row on each of `initdb`'s 14 `pg_class` blocks, by oid:
# an index-only scan of it reads its block only once DDL has written there.
PG_CLASS_BLOCK_ROWS = [
    2619,
    2836,
    4163,
    4184,
    2693,
    549,
    3429,
    1418,
    2617,
    6000,
    12122,
    12312,
    13888,
    13975,
]

# Which of those blocks four cycles of the module's DDL have written ("x")
# in a fresh database, measured as `EXPECTED_CLEARED_VM_BLOCKS` was: the
# free space map hands each cycle's new backend a page of its own.
EXPECTED_WRITTEN_AFTER_FOUR = "xx...xxx......"


@pytest.mark.backlog_fixed("RP-291")
def test_ddl_cycles_write_the_pages_postgresqls_do(rust_pg: Any) -> None:
    """PostgreSQL 15.19: four cycles of this module's DDL in a fresh database
    write `pg_class` blocks 0, 1, 5, 6 and 7, each cycle's rows where the
    free space map sends its backend."""
    steps = ["a|", "mark"]
    for oid in PG_CLASS_BLOCK_ROWS:
        steps += [f"a|select oid from pg_class where oid = {oid}", "mark"]
    got = after_ddl_cycles(_dsn(rust_pg), 4, steps)
    written = "".join("x" if d.get("pg_class", 0) > 1 else "." for d in got[1:-1])
    assert written == EXPECTED_WRITTEN_AFTER_FOUR


# RP-291: a lookup reads the heap block of a row CREATE VIEW or CREATE
# FUNCTION wrote, as one of CREATE TABLE's. A new session's first use of
# the module's view and then of its function, in a fresh database after
# its DDL once, measured as `EXPECTED_CLEARED_VM_BLOCKS` was: the view's
# `pg_class`, `pg_attribute` and `pg_rewrite` rows and the function's
# `pg_proc` row are each read from the heap.
OTHER_DDL_STEPS = ["a|", "mark", "a|select * from rpc_v", "mark", "a|select rpc_f(1)", "mark"]

EXPECTED_OTHER_DDL_BLOCKS: list[dict[str, int]] = [
    {
        "pg_am": 1,
        "pg_attribute": 4,
        "pg_class": 6,
        "pg_index": 1,
        "pg_operator": 1,
        "pg_proc": 1,
        "pg_rewrite": 1,
        "pg_tablespace": 1,
        "pg_type": 2,
    },
    {"pg_operator": 2, "pg_proc": 3},
    {},
]


@pytest.mark.backlog_fixed("RP-291")
def test_a_views_and_a_functions_rows_are_read_from_the_heap(rust_pg: Any) -> None:
    """PostgreSQL 15.19: a lookup that returns a row CREATE VIEW or CREATE
    FUNCTION wrote reads the row's heap block, as one of CREATE TABLE's
    does. Those rows had no place, so the view's first use read 3
    `pg_class`, 3 `pg_attribute` and no `pg_rewrite` block, and the
    function's first call 1 `pg_proc` block; now they are placed
    (`place_created_view`, `place_created_function`)."""
    assert after_ddl_cycles(_dsn(rust_pg), 1, OTHER_DDL_STEPS)[1:] == EXPECTED_OTHER_DDL_BLOCKS


# RP-291: `INDEX_BLOCK_STEPS` read the same blocks after any number of
# cycles of the module's DDL in one database, `EXPECTED_CATALOG_BLOCKS`
# for every k from 1 to 14 (a private PostgreSQL 15.20 cluster,
# 2026-11-26, set up as `EXPECTED_CLEARED_VM_BLOCKS` was; the box has no
# 15.19 binary since 2026-11-24). At the tenth cycle (and only there, of 1
# to 14) the primary-key lookup read 4 `pg_attribute` blocks where
# PostgreSQL reads 3 until CREATE VIEW's and CREATE FUNCTION's rows were
# placed: their space moved where `rpc_t`'s rows went. RP-1111 found it, as
# `test_catalog_blocks` failing on CI in the shared database.
TENTH_CYCLE = 10


@pytest.mark.backlog_fixed("RP-291")
def test_the_tenth_cycles_rows_read_what_the_firsts_do(rust_pg: Any) -> None:
    """PostgreSQL 15.20: after nine cycles of the module's DDL in one
    database, the tenth cycle's catalog rows read the same blocks as the
    first cycle's."""
    got = after_ddl_cycles(_dsn(rust_pg), TENTH_CYCLE, INDEX_BLOCK_STEPS)
    assert got == EXPECTED_CATALOG_BLOCKS


# RP-291: a dead row's space. PostgreSQL prunes the
# rows a DROP left dead (`heap_page_prune_opt`, when a later scan meets
# them) and puts new rows in that space again, so a catalog's heap stops
# growing: after 20 cycles of the module's DDL in one database, and the
# 21st's SETUP and WARM, a sequential scan of `pg_class` reads 14 blocks
# and one of `pg_type` 15, as after one cycle (a private PostgreSQL 15.20
# cluster, 2026-11-26, set up as `EXPECTED_CLEARED_VM_BLOCKS` was; its
# `pg_class` and `pg_type` heaps are 15.19's page for page, its
# `pg_attribute` is not, so that is left out). The model never freed that
# space, so each cycle's rows went after the last cycle's: 16 and 18
# blocks. `catalog_places.rs`'s `pg_types_page_is_postgresqls_after_each_
# cycle_of_ddl` holds `pg_type`'s last page to PostgreSQL's, cycle by cycle.
DEAD_SPACE_CYCLES = 21

DEAD_SPACE_STEPS = [
    "a|select count(*) from pg_class where relname::text like '%zz%'",
    "a|select count(*) from pg_type where typname::text like '%zz%'",
    "mark",
    "a|select count(*) from pg_class where relname::text like '%zz%'",
    "a|select count(*) from pg_type where typname::text like '%zz%'",
    "mark",
]


@pytest.mark.backlog_fixed("RP-291")
def test_a_dead_rows_space_takes_new_rows(rust_pg: Any) -> None:
    """PostgreSQL 15.20: twenty cycles of DDL in one database leave
    `pg_class` and `pg_type` as long as one does, because pruning gave the
    dead rows' space back to the cycles after. Nothing pruned a catalog's
    pages, and they grew to 16 and 18 blocks."""
    got = after_ddl_cycles(_dsn(rust_pg), DEAD_SPACE_CYCLES, DEAD_SPACE_STEPS)
    assert got[1] == {"pg_class": 14, "pg_type": 15}


# RP-291, part of what is left of it: a restart.
RESTART_DB = "rp291_restart"


@pytest.mark.backlog("RP-291")
def test_a_placed_row_is_read_from_the_heap_after_a_restart(tmp_path: Any) -> None:
    """PostgreSQL 15.20 (a private cluster restarted with `pg_ctl`, twice,
    2026-11-30): after a restart and the module's WARM, a new session's
    first use of its view and its function reads the blocks it read before
    (`EXPECTED_OTHER_DDL_BLOCKS`). Here the rows' places are kept in memory,
    so neither the view's `pg_rewrite` row nor the function's `pg_proc` row
    is read from the heap."""
    from tests.test_rust_pgserver_slice import _Server

    def run(dsn: str, group: list[str]) -> None:
        with _connect(dsn, f"w:{RESTART_DB}") as c:
            for s in group:
                c.execute(s)

    with _Server(tmp_path) as server:
        with psycopg.connect(_dsn(server) + " dbname=postgres", autocommit=True) as c:
            c.execute(f"create database {RESTART_DB}")
        run(_dsn(server), SETUP)
        run(_dsn(server), WARM)
    with _Server(tmp_path) as server:
        run(_dsn(server), WARM)
        got = _block_deltas(
            _dsn(server), OTHER_DDL_STEPS, "pg_stat_sys_tables", "relid", False, RESTART_DB
        )
    assert got[1:] == EXPECTED_OTHER_DDL_BLOCKS


# RP-935 (fixed): the index a catalog read directly is scanned through, and how
# much of it, as PostgreSQL 15.19 builds the index path from every clause.
# Each case is a statement, its catalog's index name prefix, and each
# matching index's `(numscans, tuples_returned)` over a new session's first
# statement -- tuples fetched left out, as they follow the heap's places
# (RP-291). Measured as `EXPECTED_INDEX_BLOCKS` was.
INDEX_PATHS: dict[str, tuple[str, str, dict[str, list[int]]]] = {
    "two equalities": (
        "select attnum from pg_attribute where attrelid = 1259 and attnum = 1",
        "pg_attribute_",
        {"pg_attribute_relid_attnum_index": [5, 5]},
    ),
    "a range": (
        "select relname from pg_class where relname >= 'pg_s' and relname < 'pg_t'",
        "pg_class_relname",
        {"pg_class_relname_nsp_index": [2, 74]},
    ),
}


def index_path(dsn: str, sql: str, prefix: str) -> dict[str, list[int]]:
    """The `(numscans, tuples_returned)` of each index named `prefix...`
    over `sql` as a new session's first statement."""
    reads = catalog_reads(dsn, {"x": ["a|", "mark", "a|" + sql, "mark"]})["x"][1]
    return {k: v[:2] for k, v in reads.items() if k.startswith(prefix)}


@pytest.mark.backlog_fixed("RP-935")
@pytest.mark.parametrize("case", list(INDEX_PATHS))
def test_a_catalog_scans_index_path(rust_pg: Any, case: str) -> None:
    """PostgreSQL 15.19 scans a catalog read directly through the index its
    clauses match best, bounded by every one of them."""
    sql, prefix, expected = INDEX_PATHS[case]
    assert index_path(_dsn(rust_pg), sql, prefix) == expected


@pytest.mark.backlog_fixed("RP-311")
def test_builtin_statistics(rust_pg: Any) -> None:
    """PostgreSQL 15.19: `initdb`'s ANALYZE leaves 404 `pg_statistic` rows
    over 38 catalogs, in every database. They were missing; they are its
    rows now (`pg15_catalog_statistics.txt`)."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        got = c.execute(
            "select count(*), count(distinct starelid) from pg_statistic where starelid < 16384"
        ).fetchone()
        assert tuple(got) == (404, 38)
        # Read as text: the anyarray's values print as PostgreSQL's do.
        row = c.execute(
            "select null_frac::text, avg_width, n_distinct::text, most_common_vals::text,"
            " most_common_freqs::text from pg_stats"
            " where tablename = 'pg_class' and attname = 'relkind'"
        ).fetchone()
        assert tuple(row) == (
            "0",
            1,
            "4",
            "{i,v,r,t}",
            "{0.39512196,0.34146342,0.16585366,0.09756097}",
        )
        # An array column's values are each its own text, quoted.
        mcv = c.execute(
            "select most_common_vals::text from pg_stats"
            " where tablename = 'pg_class' and attname = 'reloptions'"
        ).fetchone()[0]
        assert mcv == '{"{security_barrier=true}"}'
        c.execute("drop database if exists rp311_d")
        c.execute("create database rp311_d")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp311_d", autocommit=True) as c:
        got = c.execute(
            "select count(*), count(distinct starelid) from pg_statistic where starelid < 16384"
        ).fetchone()
        assert tuple(got) == (404, 38)


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_the_catalogs(rust_pg: Any) -> None:
    """PostgreSQL 15.19: a plain ANALYZE analysed the catalogs too, so a
    new table's oid became the top of `pg_class.oid`'s histogram (fixed
    for the catalog columns of a modelled type, `oid` among them)."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_d")
        c.execute("create database rp313_d")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_d", autocommit=True) as c:
        c.execute("create table rp313_t (a int)")
        c.execute("analyze")
        top = c.execute(
            "select (histogram_bounds::text::oid[])[array_upper(histogram_bounds::text::oid[], 1)]"
            " from pg_stats where tablename = 'pg_class' and attname = 'oid'"
        ).fetchone()[0]
        assert top >= 16384


@pytest.mark.backlog_fixed("RP-313")
def test_an_oid_column_is_analysed(rust_pg: Any) -> None:
    """PostgreSQL 15.19: ANALYZE measured an `oid` column (`oideq` /
    `oidlt`), an oid above 2^31 sorting as the unsigned number it is."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("create table rp313_o (o oid)")
        c.execute("insert into rp313_o select (g % 7)::oid from generate_series(1, 200) g")
        c.execute("insert into rp313_o select 4000000000::oid from generate_series(1, 3)")
        c.execute("analyze rp313_o")
        row = c.execute(
            "select null_frac, avg_width, n_distinct, most_common_vals::text,"
            " most_common_freqs::text, histogram_bounds::text, correlation"
            " from pg_stats where tablename = 'rp313_o'"
        ).fetchone()
        c.execute("drop table rp313_o")
    assert row == (
        0.0,
        4,
        8.0,
        "{1,2,3,4,0,5,6,4000000000}",
        "{0.14285715,0.14285715,0.14285715,0.14285715,0.13793103,0.13793103,0.13793103,0.014778325}",
        None,
        0.1805073,
    )


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_a_name_column(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (measured on a fresh database): a plain ANALYZE
    measured the catalogs' `name` columns too, so a new table whose name
    sorts last became the top of `pg_class.relname`'s histogram, where
    `initdb`'s was `views`; this server kept `initdb`'s row."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_n")
        c.execute("create database rp313_n")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_n", autocommit=True) as c:
        c.execute("create table zzzz_rp313 (a int)")
        c.execute("analyze")
        top = c.execute(
            "select (histogram_bounds::text::name[])"
            "[array_upper(histogram_bounds::text::name[], 1)]"
            " from pg_stats where tablename = 'pg_class' and attname = 'relname'"
        ).fetchone()[0]
        assert top == "zzzz_rp313"


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_a_quoted_char_column(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster): after a new
    table and a plain ANALYZE, `pg_class.relkind`'s (`"char"`) most common
    values are re-measured over the catalog's rows; this server kept
    `initdb`'s row."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_c")
        c.execute("create database rp313_c")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_c", autocommit=True) as c:
        c.execute("create table zzzz_rp313 (a int)")
        c.execute("analyze")
        row = c.execute(
            "select most_common_vals::text, most_common_freqs::text, n_distinct"
            " from pg_stats where tablename = 'pg_class' and attname = 'relkind'"
        ).fetchone()
    # Its correlation (0.7882681) follows PostgreSQL's heap order: RP-358.
    assert row == ("{i,v,r,t}", "{0.3941606,0.34063262,0.16788322,0.097323604}", 4.0)


@pytest.mark.backlog_fixed("RP-358")
def test_a_catalog_columns_correlation_follows_the_heap(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster): ANALYZE
    correlated each catalog column with PostgreSQL's heap order, so after a
    new table `pg_class`'s correlations were these; this server walked its
    own row order."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp358")
        c.execute("create database rp358")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp358", autocommit=True) as c:
        c.execute("create table zzzz_rp313 (a int)")
        c.execute("analyze")
        rows = c.execute(
            "select attname::text, correlation from pg_stats where tablename = 'pg_class'"
            " and attname in ('oid', 'relkind', 'relname', 'relnatts') order by 1"
        ).fetchall()
    assert rows == [
        ("oid", 0.6547713),
        ("relkind", 0.7882681),
        ("relname", -0.12838678),
        ("relnatts", 0.67018104),
    ]


def _pg_type_correlations(rust_pg: Any, db: str, columns: tuple[str, ...]) -> list[Any]:
    """`pg_type`'s correlations after a new table and a plain ANALYZE in a
    fresh database."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute(f"drop database if exists {db}")
        c.execute(f"create database {db}")
    with psycopg.connect(_dsn(rust_pg) + f" dbname={db}", autocommit=True) as c:
        c.execute("create table zzzz_rp313 (a int)")
        c.execute("analyze")
        return c.execute(
            "select attname::text, correlation from pg_stats where tablename = 'pg_type'"
            " and attname = any(%s) order by 1",
            (list(columns),),
        ).fetchall()


@pytest.mark.backlog_fixed("RP-358")
def test_a_catalog_columns_correlation_counts_the_new_rows_where_they_went(
    rust_pg: Any,
) -> None:
    """PostgreSQL 15.20 (a fresh database on a private cluster; its
    `pg_type` heap is 15.19's page for page): the two `pg_type` rows a new
    table writes go on the heap's last block, (14,10) and (14,11), and
    ANALYZE's correlations count them there; this server walked its own
    row order."""
    rows = _pg_type_correlations(rust_pg, "rp358_t", ("typinput", "typlen", "typname"))
    assert rows == [
        ("typinput", 0.29722527),
        ("typlen", 0.5353159),
        ("typname", -0.07610275),
    ]


@pytest.mark.backlog("RP-1098")
def test_a_new_tables_array_type_oid_comes_before_its_row_types(rust_pg: Any) -> None:
    """PostgreSQL 15.20 (a fresh database on a private cluster): `create
    table zzzz_rp313 (a int)` draws the table's oid (16385), its array
    type's (16386, `AssignTypeArrayOid`) and then its row type's (16387)
    from the one counter, so after a plain ANALYZE `pg_type.oid`'s
    correlation over the heap's order is 0.9796509; here the row type is
    67001 and the array 167001, which sorts the two the other way
    (0.979651)."""
    rows = _pg_type_correlations(rust_pg, "rp1098_t", ("oid",))
    assert rows == [("oid", 0.9796509)]


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_an_array_column(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster): a plain
    ANALYZE measured the catalogs' array columns too, so after a table
    created `with (fillfactor=50)` `pg_class.reloptions` (`text[]`) had a
    second distinct value and a smaller null fraction than `initdb`'s
    0.99268293 / 1, where this server kept `initdb`'s row."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_a")
        c.execute("create database rp313_a")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_a", autocommit=True) as c:
        c.execute("create table zz_opt (a int) with (fillfactor=50)")
        c.execute("analyze")
        row = c.execute(
            "select null_frac, n_distinct, most_common_vals::text from pg_stats"
            " where tablename = 'pg_class' and attname = 'reloptions'"
        ).fetchone()
    assert row == (0.99026763, 2.0, '{"{security_barrier=true}"}')


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_array_elements(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster):
    `compute_array_stats` gives `pg_class.reloptions` its element slots
    over the catalog's rows as they stand -- the three system views
    `system_views.sql` creates `WITH (security_barrier)` and the new table
    -- and its width is the arrays' own (`VARSIZE`, 4-byte element
    headers); here the column kept `initdb`'s row."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_e")
        c.execute("create database rp313_e")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_e", autocommit=True) as c:
        views = c.execute(
            "select relname, reloptions from pg_class where reloptions is not null order by 1"
        ).fetchall()
        c.execute("create table zz_opt (a int) with (fillfactor=50)")
        c.execute("analyze")
        row = c.execute(
            "select avg_width, correlation, most_common_elems::text,"
            " most_common_elem_freqs::text, array_length(elem_count_histogram, 1),"
            " elem_count_histogram[101] from pg_stats"
            " where tablename = 'pg_class' and attname = 'reloptions'"
        ).fetchone()
        slots = c.execute(
            "select stakind1, stakind2, stakind3, stakind4, staop1, staop2, staop3,"
            " staop4, stacoll1, stacoll2, stacoll3, stacoll4 from pg_statistic"
            " where starelid = 'pg_class'::regclass and staattnum = 32"
        ).fetchone()
    assert views == [
        ("pg_stats", ["security_barrier=true"]),
        ("pg_stats_ext", ["security_barrier=true"]),
        ("pg_stats_ext_exprs", ["security_barrier=true"]),
    ]
    assert row == (
        47,
        1.0,
        "{fillfactor=50,security_barrier=true}",
        "{0.25,0.75,0.25,0.75,0}",
        101,
        1.0,
    )
    assert slots == (1, 3, 4, 5, 1070, 1072, 98, 98, 950, 950, 950, 950)


@pytest.mark.backlog_fixed("RP-313")
def test_an_analyzed_array_column_is_estimated(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a private cluster): ANALYZE of a table's `int4[]`
    and `text[]` columns records `array_typanalyze`'s statistics, and the
    planner estimates `=`, `<` and `<>` on them from the most common
    values (`array_eq` / `array_lt`); here the columns had no statistics,
    and any filter on them printed zeros."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_u")
        c.execute("create database rp313_u")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_u", autocommit=True) as c:
        c.execute("create table ue (b int4[], t text[])")
        c.execute(
            "insert into ue select array[i % 3, 1], array['x' || (i % 4)]"
            " from generate_series(1, 50) i"
        )
        c.execute("analyze ue")
        stats = c.execute(
            "select attname, null_frac, avg_width, n_distinct, most_common_vals::text,"
            " most_common_freqs::text, correlation, most_common_elems::text,"
            " most_common_elem_freqs::text, elem_count_histogram[101]"
            " from pg_stats where tablename = 'ue' order by attname"
        ).fetchall()
        plans = [
            [r[0] for r in c.execute("explain select * from ue where " + w)]
            for w in ("b = '{1,1}'", "b < '{1,1}'", "b <> '{1,1}'", "t = '{x1}'")
        ]
    assert stats == [
        (
            "b",
            0.0,
            29,
            3.0,
            '{"{1,1}","{2,1}","{0,1}"}',
            "{0.34,0.34,0.32}",
            0.3469388,
            "{0,1,2}",
            "{0.32,1,0.34,0.32,1,0}",
            1.66,
        ),
        (
            "t",
            0.0,
            29,
            4.0,
            '{"{x1}","{x2}","{x0}","{x3}"}',
            "{0.26,0.26,0.24,0.24}",
            0.23591837,
            "{x0,x1,x2,x3}",
            "{0.24,0.26,0.26,0.24,0.24,0.26,0}",
            1.0,
        ),
    ]
    assert plans == [
        [
            "Seq Scan on ue  (cost=0.00..1.62 rows=17 width=58)",
            "  Filter: (b = '{1,1}'::integer[])",
        ],
        [
            "Seq Scan on ue  (cost=0.00..1.62 rows=16 width=58)",
            "  Filter: (b < '{1,1}'::integer[])",
        ],
        [
            "Seq Scan on ue  (cost=0.00..1.62 rows=33 width=58)",
            "  Filter: (b <> '{1,1}'::integer[])",
        ],
        ["Seq Scan on ue  (cost=0.00..1.62 rows=13 width=58)", "  Filter: (t = '{x1}'::text[])"],
    ]


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_an_aclitem_array(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster): a plain
    ANALYZE re-measures `pg_class.relacl` (`aclitem[]`, which has `=` but
    no `<`: `compute_distinct_stats`), so after a GRANT on a new table its
    null fraction and frequencies follow the catalog's rows. The column
    kept `initdb`'s 0.5097561 and
    {0.45365855,0.029268293,0.004878049,0.0024390244}; and seven
    `information_schema` relations carried a PUBLIC grant initdb does not
    give them."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_b")
        c.execute("create database rp313_b")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_b", autocommit=True) as c:
        c.execute("create table zz_acl (a int)")
        c.execute("grant select on zz_acl to public")
        c.execute("analyze")
        row = c.execute(
            "select null_frac, n_distinct, most_common_freqs::text from pg_stats"
            " where tablename = 'pg_class' and attname = 'relacl'"
        ).fetchone()
    assert row == (0.50851583, 4.0, "{0.45498782,0.02919708,0.00486618,0.00243309}")


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_a_regproc_column(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster, after one
    CREATE TABLE): a plain ANALYZE re-measures `pg_type.typinput`
    (`regproc`, which sorts under `oid`'s B-tree opclass), so its distinct
    count and frequencies follow the two new `pg_type` rows; the column
    kept `initdb`'s row. (Its correlation follows the heap's order,
    RP-358.)"""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_c")
        c.execute("create database rp313_c")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_c", autocommit=True) as c:
        c.execute("create table zz_reg (a int)")
        c.execute("analyze")
        row = c.execute(
            "select null_frac, n_distinct, most_common_freqs::text from pg_stats"
            " where tablename = 'pg_type' and attname = 'typinput'"
        ).fetchone()
    assert row == (
        0.0,
        -0.15986949,
        "{0.47634584,0.3425775,0.009787928,0.009787928,0.008156607,0.0032626428}",
    )


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_an_int2vector_column(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster, measured on
    two new clusters): after a CREATE TABLE with a primary key, a plain
    ANALYZE re-measures `pg_index.indkey` (`int2vector`, an array to
    `type_is_array`, so `array_ops`' `array_eq` / `array_lt` and
    `compute_scalar_stats`), so its frequencies follow the new index's
    row; the column kept `initdb`'s row."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_d")
        c.execute("create database rp313_d")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_d", autocommit=True) as c:
        c.execute("create table zz_vec (a int primary key)")
        c.execute("analyze")
        row = c.execute(
            "select null_frac, n_distinct, avg_width, most_common_vals::text,"
            " most_common_freqs::text from pg_stats"
            " where tablename = 'pg_index' and attname = 'indkey'"
        ).fetchone()
    assert row == (
        0.0,
        -0.1595092,
        27,
        '{1,"1 2",2,"2 3","1 2 3","3 2","2 3 4","2 4","1 2 3 4","2 1","2 3 4 5",11}',
        "{0.3006135,0.2822086,0.10429448,0.0797546,0.036809817,0.024539877,"
        "0.018404908,0.018404908,0.012269938,0.012269938,0.012269938,0.012269938}",
    )


@pytest.mark.backlog_fixed("RP-313")
def test_a_database_wide_analyze_measures_an_oidvector_column(rust_pg: Any) -> None:
    """PostgreSQL 15.19 (a fresh database on a private cluster, measured on
    two new clusters): after a CREATE FUNCTION, a plain ANALYZE re-measures
    `pg_proc.proargtypes` (`oidvector`, under its own B-tree opclass
    `oidvector_ops`), so its distinct count and frequencies follow the new
    row (`initdb`'s are -0.18156597 and 0.051787917, 0.045930948,
    0.04377312); the column kept `initdb`'s row."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp313_o")
        c.execute("create database rp313_o")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp313_o", autocommit=True) as c:
        c.execute(
            "create function zz_f(a int, b text, c oid) returns int language sql as 'select 1'"
        )
        c.execute("analyze")
        row = c.execute(
            "select n_distinct, avg_width, (most_common_freqs::text::float4[])[1:3]::text"
            " from pg_stats where tablename = 'pg_proc' and attname = 'proargtypes'"
        ).fetchone()
    assert row == (-0.18181819, 31, "{0.051771957,0.045916796,0.04375963}")


@pytest.mark.backlog_fixed("RP-314")
def test_a_catalog_scan_is_estimated(rust_pg: Any) -> None:
    """PostgreSQL 15.19, a fresh database: the planner estimated a scan of
    a catalog from `initdb`'s statistics and `relpages` / `reltuples`, where
    this server printed zeros."""
    with psycopg.connect(_dsn(rust_pg) + " dbname=postgres", autocommit=True) as c:
        c.execute("drop database if exists rp314_d")
        c.execute("create database rp314_d")
    with psycopg.connect(_dsn(rust_pg) + " dbname=rp314_d", autocommit=True) as c:
        plan = [r[0] for r in c.execute("explain select * from pg_class where relkind = 'v'")]
    assert plan == [
        "Seq Scan on pg_class  (cost=0.00..19.12 rows=140 width=265)",
        "  Filter: (relkind = 'v'::\"char\")",
    ]


# RP-292: the first backend after the server starts finds no relation cache
# init file and builds every critical relation's descriptor, by heap scans
# until the critical indexes are built, then every system cache's catalog
# and index (`InitCatalogCachePhase2`), and writes the files. PostgreSQL
# 15.19's reads, a session that ran `select 1` then an observer's start,
# measured across a restart of the private cluster (the counts survive a
# clean shutdown, so the delta is the two sessions'). Removing both init
# files from a running cluster, so that no restart is involved, gives the
# same counts (measured again on 15.20, 2026-11-25).
#
# Not compared: `pg_subscription`, whose heap scans are the logical
# replication launcher's of the run before the restart (two at its start
# and one per reload, flushed as it exits: 7 in this recording, 2 after a
# run with no reload). The launcher's own test (RP-1096, below) checks them.
FIRST_BACKEND: dict[str, list[int]] = {
    "pg_am": [2, 2, 0],
    "pg_amproc": [2, 7, 0],
    "pg_amproc_fam_proc_index": [7, 19, 19],
    "pg_attribute": [11, 53, 0],
    "pg_attribute_relid_attnum_index": [249, 566, 566],
    "pg_authid": [2, 2, 0],
    "pg_authid_oid_index": [1, 1, 1],
    "pg_authid_rolname_index": [1, 1, 1],
    "pg_class": [11, 11, 0],
    "pg_class_oid_index": [129, 129, 129],
    "pg_database": [2, 2, 0],
    "pg_database_datname_index": [1, 1, 1],
    "pg_database_oid_index": [3, 3, 3],
    "pg_db_role_setting_databaseid_rol_index": [8, 0, 0],
    "pg_index": [7, 7, 0],
    "pg_index_indexrelid_index": [80, 80, 80],
    "pg_opclass": [2, 2, 0],
    "pg_opclass_oid_index": [7, 7, 7],
    "pg_type_oid_index": [1, 1, 1],
}
LAUNCHER_ONLY = "pg_subscription"


def _restart_delta(
    home: Any, steps: Any, db: str = "", setup: tuple[str, ...] = ()
) -> dict[str, list[int]]:
    from tests.test_rust_pgserver_slice import _Server

    return _delta_across(lambda: _Server(home), steps, db, setup)


def _delta_across(
    server: Any, steps: Any, db: str = "", setup: tuple[str, ...] = ()
) -> dict[str, list[int]]:
    """Every catalog's counts across a restart: an observer's reading
    before the server stops, and another's after `steps(dsn)` ran on the
    restarted server, both in database `db` (`postgres` when empty). Each of
    `setup`'s statements runs in the first run, half a second apart."""
    with server() as srv:
        if setup:
            with _connect(_dsn(srv), "setup") as conn:
                for sql in setup:
                    conn.execute(sql)
                    time.sleep(0.5)
        obs = Observer(_dsn(srv), db)
        before = obs.snap()
        obs.conn.close()
        time.sleep(0.5)
    with server() as srv:
        dsn = _dsn(srv)
        steps(dsn)
        time.sleep(0.5)
        with _connect(dsn, f"obs:{db}") as conn:
            conn.execute("select pg_stat_clear_snapshot()")
            rows = conn.execute(obs.query).fetchall()
    after = {obs.names[o]: (a, b, c) for o, a, b, c in rows}
    return _delta(before, after)


def _select_one(dsn: str) -> None:
    first = _connect(dsn, "first")
    first.execute("select 1")
    first.close()


@pytest.mark.backlog_fixed("RP-292")
def test_the_first_backend_after_a_start(tmp_path: Any) -> None:
    """Fixed: the first backend after a start built the relation cache
    init files, where it was once counted as a warm one."""
    got = _restart_delta(tmp_path, _select_one)
    got.pop(LAUNCHER_ONLY, None)
    assert got == FIRST_BACKEND


# The logical replication launcher (`ApplyLauncherMain`) scans
# pg_subscription at its start, again at once (its latch is set as it
# starts), then whenever its latch is set (a reload's SIGHUP, a
# subscription's commit) or `DEFAULT_NAPTIME_PER_CYCLE` (180 s) passes. Its
# counts are flushed only as it exits, so a restart's delta holds the run
# before's scans. PostgreSQL 15.20, private cluster (2026-11-25): a first run
# with one `pg_reload_conf()` leaves these three; with none, two; with three
# reloads, five.
LAUNCHER_SCANS = [3, 0, 0]


@pytest.mark.backlog_fixed("RP-1096")
def test_the_logical_replication_launcher_scans_pg_subscription(tmp_path: Any) -> None:
    """Fixed: a logical replication launcher scans pg_subscription at its
    start, twice, and once per reload, and its counts reach the shared ones
    as it exits, at a clean shutdown."""
    got = _restart_delta(tmp_path, _select_one, setup=("select pg_reload_conf()",))
    assert got.get(LAUNCHER_ONLY) == LAUNCHER_SCANS


# A server with `max_logical_replication_workers = 0` registers no launcher
# (`ApplyLauncherRegister`), so a restart moves nothing. PostgreSQL 15.20,
# private cluster (2026-11-26): 6 before and after a run with a reload.
@pytest.mark.backlog_fixed("RP-1096")
def test_no_launcher_runs_without_logical_replication_workers(tmp_path: Any) -> None:
    """Fixed: with no logical replication workers there is no launcher."""
    got = _restart_delta(
        tmp_path,
        _select_one,
        setup=(
            "alter system set max_logical_replication_workers = 0",
            "select pg_reload_conf()",
        ),
    )
    # The first run's launcher started before the setting: its scans are
    # the delta's. A second restart, with the setting in force, adds none.
    assert got.get(LAUNCHER_ONLY) == [3, 0, 0]
    again = _restart_delta(tmp_path, _select_one, setup=("select pg_reload_conf()",))
    assert again.get(LAUNCHER_ONLY) is None


# Found while working RP-1096: a fresh PostgreSQL 15.20 cluster's first run
# reads `pg_stat_get_numscans('pg_subscription'::regclass)` as 2 before any
# launcher has exited -- `initdb`'s scans, kept in the statistics file it
# leaves -- with or without a launcher (`max_logical_replication_workers =
# 0`), private clusters, 2026-11-26. No client backend reads pg_subscription,
# so it is the one catalog whose count shows `initdb`'s alone. `initdb`'s
# VACUUM FREEZE and ANALYZE are in the file too: once each for a shared
# catalog, read from any database, and for template1's own catalogs, read
# from template1 only (the postgres database's pg_class has no entry).
# This server started a new store from nothing (fixed 2026-11-29: a new
# store is seeded from `pg15_initdb_stats.txt`).
@pytest.mark.backlog_fixed("RP-1142")
def test_a_fresh_stores_statistics_hold_initdbs_scans(tmp_path: Any) -> None:
    """Fixed: a new store's first start reads initdb's statistics."""
    from tests.test_rust_pgserver_slice import _Server

    counts = (
        "select pg_stat_get_vacuum_count('{0}'::regclass::oid), "
        "pg_stat_get_analyze_count('{0}'::regclass::oid), "
        "pg_stat_get_last_vacuum_time('{0}'::regclass::oid) is not null, "
        "pg_stat_get_autovacuum_count('{0}'::regclass::oid)"
    )
    with _Server(tmp_path) as server:
        with _connect(_dsn(server), "fresh") as conn:
            got = conn.execute(
                "select pg_stat_get_numscans('pg_subscription'::regclass::oid)"
            ).fetchone()
            shared = conn.execute(counts.format("pg_subscription")).fetchone()
            local = conn.execute(counts.format("pg_class")).fetchone()
        with _connect(_dsn(server), "t1:template1") as conn:
            template1 = conn.execute(counts.format("pg_class")).fetchone()
    assert got == (2,)
    assert shared == (1, 1, True, 0)
    assert local == (0, 0, False, 0)
    assert template1 == (1, 1, True, 0)


# Found while working RP-1096: PostgreSQL 15.20 (port 5415, 2026-11-26)
# takes a regclass where a `pg_stat_get_*` function's oid argument goes, an
# implicit binary-coercible cast: `pg_stat_get_numscans('pg_class'::regclass)`
# is pg_class's count, the same as with `::regclass::oid`. This server read
# NULL: the call handed the function the relation's NAME, which resolved
# only a user relation, never a catalog (fixed 2026-11-29).
@pytest.mark.backlog_fixed("RP-1143")
def test_a_stat_function_takes_a_regclass(rust_pg: Any) -> None:
    with rust_pg.connect() as conn:
        got = conn.execute(
            "select pg_stat_get_numscans('pg_class'::regclass) is not null, "
            "pg_stat_get_numscans('pg_class'::regclass) "
            "= pg_stat_get_numscans('pg_class'::regclass::oid), "
            "pg_stat_get_tuples_returned('pg_class'::regclass) is not null"
        ).fetchone()
    assert got == (True, True, True)


# Found while working RP-1143: PostgreSQL 15.20 (port 5415, 2026-11-29),
# under the default `stats_fetch_consistency = cache`, ends a statement's
# stats snapshot with its transaction whether or not the session has made a
# function: a single table's counters reset in one autocommit statement read
# 0 in the next. This server kept the snapshot once a CREATE FUNCTION had run:
# a statement that might run user code never ended its statistics'
# transaction (fixed 2026-11-30; test_rp_transaction_stats.py).
@pytest.mark.backlog_fixed("RP-1318")
def test_a_stats_snapshot_ends_with_its_transaction_after_create_function(
    rust_pg: Any,
) -> None:
    with rust_pg.connect() as conn:
        conn.autocommit = True
        conn.execute("create table rp_snap_t (a int)")
        conn.execute("create function rp_snap_f() returns int language sql as 'select 1'")
        conn.execute("select * from rp_snap_t").fetchall()
        conn.execute("select pg_stat_force_next_flush()")
        before = conn.execute("select pg_stat_get_numscans('rp_snap_t'::regclass)").fetchone()
        conn.execute("select pg_stat_reset_single_table_counters('rp_snap_t'::regclass)")
        after = conn.execute("select pg_stat_get_numscans('rp_snap_t'::regclass)").fetchone()
    assert (before, after) == ((1,), (0,))


# Found while working RP-1143: PostgreSQL 15.20 (port 5415, 2026-11-29)
# coerces an unknown literal given an `oid` parameter with `oidin`, so a
# relation name there is 22P02 and padded digits read as the oid; a `text`
# argument matches no `pg_stat_get_numscans(oid)` (42883). Fixed 2026-11-30:
# the literal was read by each function, as a name or as no oid
# (test_rp_oid_literal.py).
@pytest.mark.backlog_fixed("RP-1319")
def test_an_unknown_literal_for_an_oid_parameter_is_read_by_oidin(rust_pg: Any) -> None:
    out = []
    with rust_pg.connect() as conn:
        conn.autocommit = True
        for sql in (
            "select pg_get_userbyid('abc')",
            "select pg_stat_get_numscans('pg_class')",
            "select pg_stat_get_numscans('')",
            "select pg_stat_get_numscans(' 1259 ') is not null",
            "select pg_stat_get_numscans('pg_class'::text)",
        ):
            try:
                out.append(("ok", conn.execute(sql).fetchone()))
            except psycopg.Error as e:
                out.append(("err", e.sqlstate, e.diag.message_primary))
    assert out == [
        ("err", "22P02", 'invalid input syntax for type oid: "abc"'),
        ("err", "22P02", 'invalid input syntax for type oid: "pg_class"'),
        ("err", "22P02", 'invalid input syntax for type oid: ""'),
        ("ok", (True,)),
        ("err", "42883", "function pg_stat_get_numscans(text) does not exist"),
    ]


# Found while working RP-1096: PostgreSQL 15.20 (port 5415, `autovacuum =
# on`, 2026-11-26) lists five background processes in pg_stat_activity, each
# with no database, and only the launcher, a background worker, with a user
# (the bootstrap superuser); `pg_stat_get_db_numbackends(0)` counts the five
# (the view's row for datid 0 says 0 whatever it counts).
BACKGROUND_PROCESSES = [
    ("autovacuum launcher", None, None, "AutoVacuumMain"),
    ("background writer", None, None, "BgWriterHibernate"),
    ("checkpointer", None, None, "CheckpointerMain"),
    ("logical replication launcher", None, "postgres", "LogicalLauncherMain"),
    ("walwriter", None, None, "WalWriterMain"),
]


@pytest.mark.backlog_fixed("RP-1141")
def test_pg_stat_activity_lists_the_background_processes(rust_pg: Any) -> None:
    """Fixed: the server's five background processes, each registered as it
    starts and before it accepts a client, had their status rows, and
    `pg_stat_get_db_numbackends(0)` counted them."""
    with rust_pg.connect() as conn:
        rows = conn.execute(
            "select backend_type::text, datname::text, usename::text, wait_event::text "
            "from pg_stat_activity where backend_type <> 'client backend' order by 1"
        ).fetchall()
        numbackends = conn.execute("select pg_stat_get_db_numbackends(0)").fetchone()
    assert ([tuple(r) for r in rows], numbackends) == (BACKGROUND_PROCESSES, (5,))


# Every column of the five rows, and where they come in an unordered read.
# PostgreSQL 15.20 (port 5415, 2026-11-29): no database, no user but the
# launcher's (a background worker's), an empty application name and query,
# no state, and nothing else; the two launchers take backend status slots
# ahead of the client's, the auxiliary processes the slots after every
# backend's. (The reference cluster's bootstrap superuser has another name;
# a fresh one's is `postgres`.)
BACKGROUND_ROWS = [
    (
        kind,
        None,
        None,
        10 if user else None,
        user,
        "",
        None,
        None,
        None,
        True,
        None,
        None,
        None,
        "Activity",
        event,
        None,
        None,
        None,
        None,
        "",
        None,
    )
    for kind, _, user, event in BACKGROUND_PROCESSES
]
BACKGROUND_SLOTS = [
    "autovacuum launcher",
    "logical replication launcher",
    "client backend",
    "background writer",
    "checkpointer",
    "walwriter",
]


@pytest.mark.backlog_fixed("RP-1141")
def test_the_background_processes_rows_and_slots(rust_pg: Any) -> None:
    with rust_pg.connect() as conn:
        rows = conn.execute(
            "select backend_type::text, datid, datname::text, usesysid, usename::text, "
            "application_name, client_addr::text, client_hostname, client_port, "
            "backend_start is not null, xact_start, query_start, state_change, "
            "wait_event_type, wait_event, state, backend_xid::text, backend_xmin::text, "
            "query_id, query, leader_pid "
            "from pg_stat_activity where backend_type <> 'client backend' order by 1"
        ).fetchall()
        slots = conn.execute(
            "select backend_type from pg_stat_activity "
            "where backend_type <> 'client backend' or pid = pg_backend_pid()"
        ).fetchall()
    assert ([tuple(r) for r in rows], [s[0] for s in slots]) == (BACKGROUND_ROWS, BACKGROUND_SLOTS)


# The autovacuum launcher runs while `AutoVacuumingActive()`: a reload that
# turns `autovacuum` off ends it, and one that turns it back on has the
# postmaster start it again. PostgreSQL 15.20, private cluster (2026-11-29):
# after `alter system set autovacuum = off` and `pg_reload_conf()` four
# background rows and `pg_stat_get_db_numbackends(0)` = 4; after the reset,
# five again.
@pytest.mark.backlog_fixed("RP-1141")
def test_the_autovacuum_launcher_runs_while_autovacuum_is_on(tmp_path: Any) -> None:
    from tests.test_rust_pgserver_slice import _Server

    kinds = (
        "select backend_type::text from pg_stat_activity "
        "where backend_type <> 'client backend' order by 1"
    )
    with _Server(tmp_path) as server, psycopg.connect(_dsn(server), autocommit=True) as conn:
        conn.execute("alter system set autovacuum = off")
        conn.execute("select pg_reload_conf()")
        off = [r[0] for r in conn.execute(kinds).fetchall()]
        count = conn.execute("select pg_stat_get_db_numbackends(0)").fetchone()
        conn.execute("alter system reset autovacuum")
        conn.execute("select pg_reload_conf()")
        on = [r[0] for r in conn.execute(kinds).fetchall()]
    every = [k for k, *_ in BACKGROUND_PROCESSES]
    assert (off, count, on) == ([k for k in every if k != "autovacuum launcher"], (4,), every)


# Found while working RP-1141: the two launchers are in the proc array, so a
# superuser signals them. PostgreSQL 15.20, private cluster (2026-11-29):
# `pg_cancel_backend` of the autovacuum launcher is true and it runs on
# under the same pid; `pg_terminate_backend` of it is true and the
# postmaster starts another, under a new pid; `pg_cancel_backend` of the
# logical replication launcher is true, it exits, and it is started again
# `bgw_restart_time` (5 s) later under a new pid. Each answer is true with
# no WARNING; the auxiliary processes' is false with "PID %d is not a
# PostgreSQL backend process", as here.
@pytest.mark.backlog_fixed("RP-1323")
def test_a_superuser_signals_the_launchers(tmp_path: Any) -> None:
    """Fixed: neither launcher was in what `pg_signal_backend` looks
    through, so each signal answered false with a WARNING."""
    from tests.test_rust_pgserver_slice import _Server

    def pid_of(conn: Any, kind: str) -> Any:
        row = conn.execute(
            "select pid from pg_stat_activity where backend_type = %s", (kind,)
        ).fetchone()
        return row[0] if row else None

    out = []
    with _Server(tmp_path) as server, psycopg.connect(_dsn(server), autocommit=True) as conn:
        warnings: list[str] = []
        conn.add_notice_handler(lambda d: warnings.append(d.message_primary or ""))
        for kind, fn in (
            ("autovacuum launcher", "pg_cancel_backend"),
            ("autovacuum launcher", "pg_terminate_backend"),
            ("logical replication launcher", "pg_cancel_backend"),
        ):
            before = pid_of(conn, kind)
            got = conn.execute(f"select {fn}({int(before)})").fetchone()
            time.sleep(0.5)
            after = pid_of(conn, kind)
            out.append((got, warnings[:], after == before, after is None))
            warnings.clear()
        time.sleep(6)
        restarted = pid_of(conn, "logical replication launcher")
    assert (out, restarted is not None) == (
        [((True,), [], True, False), ((True,), [], False, False), ((True,), [], False, True)],
        True,
    )


def _launcher(conn: Any, kind: str) -> Any:
    return conn.execute(
        "select pid, backend_start from pg_stat_activity where backend_type = %s", (kind,)
    ).fetchone()


def _until(check: Any, seconds: float = 20.0) -> Any:
    """What `check` first answers that is not None, or None in the end."""
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if (got := check()) is not None:
            return got
        time.sleep(0.05)
    return None


# The logical replication launcher's counts reach the shared ones as it
# exits, before it is started again. PostgreSQL 15.20, private cluster
# (2026-11-30): after a cancel, and after a terminate of the launcher
# started next, its two start scans of pg_subscription and no more; it is
# back 5 s later, and the old pid is no process.
@pytest.mark.backlog_fixed("RP-1323")
def test_a_signalled_logical_launcher_flushes_its_scans(tmp_path: Any) -> None:
    from tests.test_rust_pgserver_slice import _Server

    kind = "logical replication launcher"
    scans = "select pg_stat_get_numscans('pg_subscription'::regclass)"
    out = []
    with _Server(tmp_path) as server, psycopg.connect(_dsn(server), autocommit=True) as conn:
        for fn in ("pg_cancel_backend", "pg_terminate_backend"):
            pid, start = _launcher(conn, kind)
            before = conn.execute(scans).fetchone()[0]
            t = time.monotonic()
            sent = conn.execute(f"select {fn}({pid})").fetchone()
            gone = _until(lambda: True if _launcher(conn, kind) is None else None)
            flushed = conn.execute(scans).fetchone()[0] - before
            new = _until(lambda: _launcher(conn, kind))
            took = time.monotonic() - t
            old = conn.execute(f"select {fn}({pid})").fetchone()
            fresh = new is not None and new[0] != pid and new[1] > start
            out.append((sent, gone, flushed, fresh, took >= 4.5, old))
            time.sleep(1)  # the new launcher's start scans
    assert out == [((True,), True, 2, True, True, (False,))] * 2


# A terminated autovacuum launcher's replacement still runs autovacuum.
@pytest.mark.backlog_fixed("RP-1323")
def test_autovacuum_runs_after_its_launcher_is_terminated(tmp_path: Any) -> None:
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server, psycopg.connect(_dsn(server), autocommit=True) as conn:
        conn.execute("alter system set autovacuum_naptime = '1s'")
        conn.execute("select pg_reload_conf()")
        pid, _ = _launcher(conn, "autovacuum launcher")
        conn.execute(f"select pg_terminate_backend({pid})")
        new = _until(
            lambda: (
                row if (row := _launcher(conn, "autovacuum launcher")) and row[0] != pid else None
            )
        )
        conn.execute("create table rp1323_t (a int)")
        conn.execute("insert into rp1323_t select generate_series(1, 1000)")
        conn.execute("select pg_stat_force_next_flush()")
        analyzed = _until(
            lambda: (
                True
                if conn.execute(
                    "select pg_stat_get_autoanalyze_count('rp1323_t'::regclass) > 0"
                ).fetchone()[0]
                else None
            ),
            30.0,
        )
    assert (new is not None, analyzed) == (True, True)


# `pg_signal_backend`'s checks. PostgreSQL 15.20, private cluster
# (2026-11-30): only a superuser signals a superuser's process, or a
# launcher; any other's, its own role, a member of it, or a member of
# `pg_signal_backend`. A pid that is no process is found so first.
NOT_SUPER = {
    "pg_cancel_backend": "must be a superuser to cancel superuser query",
    "pg_terminate_backend": "must be a superuser to terminate superuser process",
}
NOT_MEMBER = {
    "pg_cancel_backend": (
        "must be a member of the role whose query is being canceled or member of pg_signal_backend"
    ),
    "pg_terminate_backend": (
        "must be a member of the role whose process is being terminated "
        "or member of pg_signal_backend"
    ),
}


@pytest.mark.backlog_fixed("RP-1538")
@pytest.mark.parametrize("fn", list(NOT_SUPER))
def test_who_may_signal_a_backend(tmp_path: Any, fn: str) -> None:
    """Fixed: any role could cancel or terminate any session."""
    from tests.test_rust_pgserver_slice import _Server

    def ask(conn: Any, pid: int) -> Any:
        try:
            return conn.execute(f"select {fn}({pid})").fetchone()[0]
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary)

    got = {}
    with _Server(tmp_path) as server:
        dsn = _dsn(server)

        def login(user: str) -> Any:
            return psycopg.connect(dsn, user=user, dbname="postgres", autocommit=True)

        with login("postgres") as su:
            for sql in (
                "create role p_a login",
                "create role p_b login",
                "create role p_sig login",
                "create role p_mem login",
                "grant pg_signal_backend to p_sig",
                "grant p_b to p_mem",
            ):
                su.execute(sql)
            launchers = [
                _launcher(su, k)[0] for k in ("autovacuum launcher", "logical replication launcher")
            ]
            for who in ("p_a", "p_b", "p_sig", "p_mem"):
                with login(who) as conn:
                    with login("p_b") as victim:
                        got[who, "p_b"] = ask(conn, victim.info.backend_pid)
                    got[who, "postgres"] = ask(conn, su.info.backend_pid)
                    got[who, "launchers"] = [ask(conn, pid) for pid in launchers]
                    got[who, "nobody"] = ask(conn, 999999)
            still = su.execute("select 1").fetchone()
    refused = ("42501", NOT_SUPER[fn])
    want = {}
    for who in ("p_a", "p_b", "p_sig", "p_mem"):
        want[who, "p_b"] = ("42501", NOT_MEMBER[fn]) if who == "p_a" else True
        want[who, "postgres"] = refused
        want[who, "launchers"] = [refused, refused]
        want[who, "nobody"] = False
    assert (got, still) == (want, (1,))


# PostgreSQL 15.20, private cluster (2026-11-30): the autovacuum launcher
# started at the reload that turns autovacuum (or track_counts) on again is
# a new process, with a new pid and a later start.
@pytest.mark.backlog_fixed("RP-1539")
@pytest.mark.parametrize("name", ["autovacuum", "track_counts"])
def test_autovacuum_turned_on_again_has_a_new_launcher(tmp_path: Any, name: str) -> None:
    """Fixed: the launcher came back under the pid and start it had."""
    from tests.test_rust_pgserver_slice import _Server

    kind = "autovacuum launcher"
    with _Server(tmp_path) as server, psycopg.connect(_dsn(server), autocommit=True) as conn:
        pid, start = _launcher(conn, kind)
        conn.execute(f"alter system set {name} = off")
        conn.execute("select pg_reload_conf()")
        off = _until(lambda: True if _launcher(conn, kind) is None else None)
        time.sleep(0.01)
        conn.execute(f"alter system reset {name}")
        conn.execute("select pg_reload_conf()")
        new = _until(lambda: _launcher(conn, kind))
    assert (off, new is not None and new[0] != pid and new[1] > start) == (True, True)


# Found while working RP-1323: PostgreSQL 15.20, private cluster
# (2026-11-30), refuses a negative timeout before it signals anything.
@pytest.mark.backlog_fixed("RP-1537")
def test_a_negative_terminate_timeout_is_refused(rust_pg: Any) -> None:
    """Fixed: the planner read only the PID, so a negative timeout ended the
    session; the timeout now reaches the executor, which refuses it first."""

    def ask(conn: Any, sql: str) -> Any:
        try:
            return conn.execute(sql).fetchone()
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary)

    with rust_pg.connect() as conn, rust_pg.connect() as victim:
        conn.autocommit = victim.autocommit = True
        got = ask(conn, f"select pg_terminate_backend({victim.info.backend_pid}, -1)")
        alive = ask(victim, "select 1")
    assert (got, alive) == (("22003", '"timeout" must not be negative'), (1,))


# PostgreSQL 15.19 (port 5415, 2026-12-04): with a positive timeout,
# `pg_terminate_backend` waits until the process has gone and answers true,
# well inside the timeout (`pg_wait_until_termination` checks for it every
# 100 ms), whether the timeout is given by position or by name, as an
# integer or an untyped literal; no WARNING.
@pytest.mark.backlog_fixed("RP-1537")
def test_a_terminate_timeout_waits_for_the_exit(rust_pg: Any) -> None:
    """Fixed: a positive timeout returned at once, with the victim still in
    the proc array, and its session left there until its client hung up."""
    calls = [
        "select pg_terminate_backend({v}, 5000)",
        "select pg_terminate_backend(timeout => 5000, pid => {v})",
        "select pg_terminate_backend({v}, timeout => '5000')",
    ]
    got = []
    with rust_pg.connect() as conn:
        conn.autocommit = True
        notices: list[str] = []
        conn.add_notice_handler(lambda d: notices.append(d.message_primary or ""))
        for call in calls:
            with rust_pg.connect() as victim:
                victim.autocommit = True
                pid = victim.info.backend_pid
                start = time.monotonic()
                answer = conn.execute(call.format(v=pid)).fetchone()
                fast = time.monotonic() - start < 2.5
                # The answer was true only once the process had gone: its
                # row is out of `pg_stat_activity` already.
                listed = conn.execute(
                    "select count(*) from pg_stat_activity where pid = %s", (pid,)
                ).fetchone()
                try:
                    victim.execute("select 1")
                    victim_saw = None
                except psycopg.Error as e:
                    victim_saw = e.sqlstate
            got.append((answer, fast, listed, victim_saw))
    assert (got, notices) == ([((True,), True, (0,), "57P01")] * len(calls), [])


# PostgreSQL 15.19 (port 5415, 2026-12-04): the argument types decide the
# overload, and a call no overload takes is 42883 naming them as written.
# The function is STRICT: a NULL timeout is a NULL answer, nothing signalled.
TERMINATE_CALLS = {
    "select pg_terminate_backend({v}, 1.5)": (
        "42883",
        "function pg_terminate_backend(integer, numeric) does not exist",
    ),
    "select pg_terminate_backend({v}::int8)": (
        "42883",
        "function pg_terminate_backend(bigint) does not exist",
    ),
    "select pg_terminate_backend(pid => {v}, nope => 1)": (
        "42883",
        "function pg_terminate_backend(pid => integer, nope => integer) does not exist",
    ),
    "select pg_terminate_backend({v}, 1, 2)": (
        "42883",
        "function pg_terminate_backend(integer, integer, integer) does not exist",
    ),
    "select pg_terminate_backend({v}, 'x')": (
        "22P02",
        'invalid input syntax for type bigint: "x"',
    ),
    "select pg_terminate_backend({v}, NULL)": (None,),
    "select pg_terminate_backend(NULL, -1)": (None,),
}


@pytest.mark.backlog_fixed("RP-1537")
def test_a_terminate_call_is_resolved_by_its_argument_types(rust_pg: Any) -> None:
    """Fixed: the planner took the PID of any call, whatever else it was
    given, and cast a numeric PID down."""
    got = {}
    with rust_pg.connect() as conn, rust_pg.connect() as victim:
        conn.autocommit = victim.autocommit = True
        for call in TERMINATE_CALLS:
            try:
                got[call] = conn.execute(call.format(v=victim.info.backend_pid)).fetchone()
            except psycopg.Error as e:
                got[call] = (e.sqlstate, e.diag.message_primary)
        alive = victim.execute("select 1").fetchone()
    assert (got, alive) == (TERMINATE_CALLS, (1,))


# PostgreSQL 15.19 (port 5415, 2026-12-20): over rows the call resolves
# exactly as in a bare select list -- the same 42883s, 22P02 and NULLs.
@pytest.mark.backlog_fixed("RP-1537")
def test_a_terminate_call_over_rows_is_resolved_by_its_argument_types(rust_pg: Any) -> None:
    """Fixed: once the call was answered over rows (RP-2006), a call no
    overload takes skipped resolution there and signalled the backend."""
    got = {}
    with rust_pg.connect() as conn, rust_pg.connect() as victim:
        conn.autocommit = victim.autocommit = True
        for call in TERMINATE_CALLS:
            sql = call.format(v=victim.info.backend_pid) + " from (values (1)) v(x)"
            try:
                got[call] = conn.execute(sql).fetchone()
            except psycopg.Error as e:
                got[call] = (e.sqlstate, e.diag.message_primary)
        alive = victim.execute("select 1").fetchone()
    assert (got, alive) == (TERMINATE_CALLS, (1,))


# A committed invalidation of a relation an init file holds removes the file
# (`RelationCacheInitFilePreInvalidate`), so the next backend builds it
# again. PostgreSQL 15.20, private cluster (2026-11-25): after a
# database-wide `analyze`, the next backend's `select 1` makes the cold
# start's heap scans (both files rebuilt); after `analyze pg_class`,
# `analyze pg_authid` or a `create table`, none. Only the heap scans are
# compared: they are the cold start's alone.
AFTER_ANALYZE_HEAP_SCANS = {
    "pg_attribute": [11, 53, 0],
    "pg_authid": [2, 2, 0],
    "pg_class": [11, 11, 0],
}


@pytest.mark.backlog_fixed("RP-1097")
def test_a_database_wide_analyze_removes_the_init_files(tmp_path: Any) -> None:
    """Fixed: a database-wide ANALYZE found `pg_database` grown since
    initdb's VACUUM, wrote its `pg_class` row, and the relation cache
    invalidation that sent at commit removed both init files, so the next
    backend built them again."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server:
        dsn = _dsn(server)
        obs = Observer(dsn)
        conn = _connect(dsn, "ddl")
        conn.execute("analyze")
        conn.close()
        time.sleep(0.5)
        before = obs.snap()
        _select_one(dsn)
        time.sleep(0.5)
        got = _delta(before, obs.snap())
        obs.conn.close()
    heap = {k: v for k, v in got.items() if k in AFTER_ANALYZE_HEAP_SCANS}
    assert heap == AFTER_ANALYZE_HEAP_SCANS


# What leaves the init files in place: an invalidation of no relation they
# hold, or an ANALYZE that measured nothing new (`vac_update_relstats`
# writes a catalog's `pg_class` row only when its size changed).
# PostgreSQL 15.20, private cluster (2026-11-27): after each, the files are
# both still there and the next backend makes no heap scan of the three.
KEEPS_THE_INIT_FILES = {
    "analyze pg_class": ["analyze pg_class"],
    "analyze pg_authid": ["analyze pg_authid"],
    "create table": ["create table rp1097_t (a int)"],
    "a second analyze": ["analyze", "@select 1", "analyze"],
}


@pytest.mark.backlog_fixed("RP-1097")
@pytest.mark.parametrize("steps", KEEPS_THE_INIT_FILES.values(), ids=list(KEEPS_THE_INIT_FILES))
def test_what_leaves_the_init_files(tmp_path: Any, steps: list[str]) -> None:
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server:
        dsn = _dsn(server)
        obs = Observer(dsn)
        conn = _connect(dsn, "ddl")
        for sql in steps:
            if sql.startswith("@"):
                # A backend of its own, which builds any missing file.
                _select_one(dsn)
            else:
                conn.execute(sql)
        conn.close()
        time.sleep(0.5)
        before = obs.snap()
        _select_one(dsn)
        time.sleep(0.5)
        got = _delta(before, obs.snap())
        obs.conn.close()
    assert {k: v for k, v in got.items() if k in AFTER_ANALYZE_HEAP_SCANS} == {}


# A database-wide ANALYZE after the files were rebuilt measures again, and
# a CREATE TABLE since has grown `pg_class`, `pg_type` and `pg_attribute`:
# the files go again. PostgreSQL 15.20, private cluster (2026-11-27).
@pytest.mark.backlog_fixed("RP-1097")
def test_an_analyze_after_a_create_table_removes_the_init_files(tmp_path: Any) -> None:
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server:
        dsn = _dsn(server)
        obs = Observer(dsn)
        conn = _connect(dsn, "ddl")
        conn.execute("analyze")
        _select_one(dsn)
        conn.execute("create table rp1097_t (a int)")
        conn.execute("analyze")
        conn.close()
        time.sleep(0.5)
        before = obs.snap()
        _select_one(dsn)
        time.sleep(0.5)
        got = _delta(before, obs.snap())
        obs.conn.close()
    heap = {k: v for k, v in got.items() if k in AFTER_ANALYZE_HEAP_SCANS}
    assert heap == AFTER_ANALYZE_HEAP_SCANS


# The first backend in a second database after a start finds the shared
# init file the first one wrote, and builds only its database's: no heap
# scan of pg_authid or pg_database, no critical shared index, none of the
# shared catalogs' descriptors. PostgreSQL 15.20's reads (private cluster,
# 2026-11-25, twice, identical), a session in `postgres` and one in
# `rp292b` that each ran `select 1`, then an observer's start in `rp292b`:
# the shared catalogs' counts are all three sessions', the local ones
# `rp292b`'s two. `pg_subscription` is left out as above.
SECOND_DATABASE: dict[str, list[int]] = {
    "pg_am": [2, 2, 0],
    "pg_amproc": [2, 7, 0],
    "pg_amproc_fam_proc_index": [6, 16, 16],
    "pg_attribute": [11, 53, 0],
    "pg_attribute_relid_attnum_index": [213, 518, 518],
    "pg_authid": [2, 2, 0],
    "pg_authid_oid_index": [2, 2, 2],
    "pg_authid_rolname_index": [2, 2, 2],
    "pg_class": [11, 11, 0],
    "pg_class_oid_index": [107, 107, 107],
    "pg_database": [2, 2, 0],
    "pg_database_datname_index": [2, 2, 2],
    "pg_database_oid_index": [5, 5, 5],
    "pg_db_role_setting_databaseid_rol_index": [12, 0, 0],
    "pg_index": [7, 7, 0],
    "pg_index_indexrelid_index": [66, 66, 66],
    "pg_opclass": [2, 2, 0],
    "pg_opclass_oid_index": [6, 6, 6],
    "pg_type_oid_index": [1, 1, 1],
}


@pytest.mark.backlog_fixed("RP-292")
def test_the_first_backend_in_a_second_database(tmp_path: Any) -> None:
    def steps(dsn: str) -> None:
        for session in ("first", "second:rp292b"):
            conn = _connect(dsn, session)
            conn.execute("select 1")
            conn.close()

    got = _restart_delta(tmp_path, steps, "rp292b", ("create database rp292b",))
    got.pop(LAUNCHER_ONLY, None)
    assert got == SECOND_DATABASE


# Found while measuring: RP-293, `pg_class.relnatts` left out a dropped
# column's attribute (fixed: it counts every attnum the table has used);
# RP-294, an oidvector would not cast to regtype[] (fixed: COPY input and a
# literal beside a vector read it by `oidvectorin`, as an array).
FOUND = {
    "relnatts counts dropped columns": (
        "RP-293",
        [
            "create table rpc_n (a int)",
            "alter table rpc_n add column b int",
            "alter table rpc_n drop column b",
            "select relnatts from pg_class where relname = 'rpc_n'",
            "drop table rpc_n",
        ],
    ),
    "an oidvector casts to regtype[]": (
        "RP-294",
        [
            "select proargtypes::regtype[]::text from pg_proc where oid = 1317",
            "select proargtypes = '16 16', proargtypes::oid[]::text from pg_proc where oid = 60",
            "select count(*) from pg_index where indexrelid = 'pg_class_oid_index'::regclass"
            " and indkey = '1'",
        ],
    ),
}

# The FOUND items closed since: their cases are regression tests now.
FOUND_FIXED = {"RP-293", "RP-294"}

EXPECTED_FOUND: dict[str, Any] = {
    "relnatts counts dropped columns": [None, None, None, [(2,)], None],
    "an oidvector casts to regtype[]": [
        [("[0:0]={text}",)],
        [(True, "[0:1]={16,16}")],
        [(1,)],
    ],
}


def found(dsn: str, steps: list[str]) -> list[Any]:
    out: list[Any] = []
    with _connect(dsn, "found") as c:
        for sql in steps:
            # A refusal is an answer, compared like rows: the gap is the
            # wrong answer, not a test that could not run.
            try:
                cur = c.execute(sql)
            except psycopg.Error as e:
                out.append(("err", e.sqlstate))
                continue
            out.append(cur.fetchall() if cur.description else None)
    return out


@pytest.mark.parametrize(
    "name",
    [
        pytest.param(
            n,
            marks=(pytest.mark.backlog_fixed if item in FOUND_FIXED else pytest.mark.backlog)(item),
            id=n,
        )
        for n, (item, _) in FOUND.items()
    ],
)
def test_found(name: str, rust_pg: Any) -> None:
    assert found(_dsn(rust_pg), FOUND[name][1]) == EXPECTED_FOUND[name]


if __name__ == "__main__" and sys.argv[2:] == ["heap"]:
    print(
        "EXPECTED_CATALOG_BLOCKS: list[dict[str, int]] = "
        + pprint.pformat(catalog_blocks(sys.argv[1]), width=100, sort_dicts=False)
    )
    print(
        "EXPECTED_HEAP_BLOCKS: list[dict[str, int]] = "
        + pprint.pformat(heap_blocks(sys.argv[1]), width=100, sort_dicts=False)
    )
    print(
        "EXPECTED_INDEX_ONLY_BLOCKS: list[dict[str, int]] = "
        + pprint.pformat(index_only_blocks(sys.argv[1]), width=100, sort_dicts=False)
    )
    print(
        "EXPECTED_INDEX_ONLY_READS: Any = "
        + pprint.pformat(
            catalog_reads(sys.argv[1], {"x": INDEX_ONLY_STEPS})["x"], width=100, sort_dicts=False
        )
    )
    for case, (sql, prefix, _) in INDEX_PATHS.items():
        print(f"INDEX_PATHS[{case!r}]:", index_path(sys.argv[1], sql, prefix))
    cleared = after_ddl_cycles(sys.argv[1], 1, CLEARED_VM_STEPS)
    print(
        "EXPECTED_CLEARED_VM_BLOCKS: list[dict[str, int]] = "
        + pprint.pformat(cleared, width=100, sort_dicts=False)
    )
    other = after_ddl_cycles(sys.argv[1], 1, OTHER_DDL_STEPS)[1:]
    print(
        "EXPECTED_OTHER_DDL_BLOCKS: list[dict[str, int]] = "
        + pprint.pformat(other, width=100, sort_dicts=False)
    )
elif __name__ == "__main__":
    measured = catalog_reads(sys.argv[1])
    print("EXPECTED: dict[str, Any] = " + pprint.pformat(measured, width=100, sort_dicts=False))
    gaps = {n: catalog_reads(sys.argv[1], {n: steps})[n] for n, (_, _, steps) in GAPS.items()}
    print("EXPECTED_GAPS: dict[str, Any] = " + pprint.pformat(gaps, width=100, sort_dicts=False))
    print(
        "EXPECTED_FOUND: dict[str, Any] = "
        + pprint.pformat({n: found(sys.argv[1], st) for n, (_, st) in FOUND.items()}, width=100)
    )


#: An equality on `pg_attribute_relid_attnum_index`'s leading column with
#: another qual beside it. PostgreSQL 15.19 (the shared cluster, read only,
#: 2026-11-12) scans the index once for each, the other qual a filter on
#: that scan: `pg_attribute` `seq_scan` 0, `idx_scan` 1, on a fresh
#: backend as on a warm one.
INDEX_SCAN_WITH_A_FILTER = (
    "SELECT attname FROM pg_catalog.pg_attribute WHERE attrelid = 2615 AND attnum > 0",
    "SELECT attname FROM pg_catalog.pg_attribute WHERE attrelid = 2615 AND NOT attisdropped",
)

_SCANS = (
    "SELECT seq_scan, idx_scan FROM pg_catalog.pg_stat_xact_sys_tables "
    "WHERE relname = 'pg_attribute'"
)


@pytest.mark.backlog_fixed("RP-909")
@pytest.mark.parametrize("query", INDEX_SCAN_WITH_A_FILTER)
def test_an_index_scan_with_a_filter_counts_one_index_scan(rust_pg: Any, query: str) -> None:
    """PostgreSQL 15.19 counts one index scan of `pg_attribute` for each
    query (measured as the change over a second run, in one transaction, so
    the first run's cache misses are out of it). `secantusd-pg` counted a
    sequential scan, because the walk in `catalog_reads.rs` visited an AND's
    arms as select-list expressions (fixed 2026-11-12), and on a fresh
    backend one more index scan, with `pg_amop`, `pg_class`, `pg_operator`
    and `pg_type` ones: the first read of the statistics view walked its
    own parse and plan reads after it had answered, so they showed in the
    next read. Since 2026-11-13 a statement that reads the counters is
    walked before it runs, as PostgreSQL parses and plans before executing
    (warm, the counts already matched:
    `tests/test_rust_pgserver_slice.py::test_an_equality_with_other_quals_is_one_index_scan`)."""
    with rust_pg.connect(autocommit=False) as conn:
        conn.execute(query).fetchall()
        before = conn.execute(_SCANS).fetchone()
        conn.execute(query).fetchall()
        after = conn.execute(_SCANS).fetchone()
        conn.rollback()
    assert (after[0] - before[0], after[1] - before[1]) == (0, 1)


# Found while working RP-1097: a fresh cluster's `relpages`, `reltuples`
# and `relallvisible` of the four catalogs, and of their indexes, whose
# `pg15_class_sizes.tsv` literal came from a database of the shared
# reference cluster (private PostgreSQL 15.20 cluster, 2026-11-29,
# `initdb` then `select ... from pg_class`; a second `initdb` gives the
# same). `pg_statistic` is 15.19's: the server's catalogs are 15.19's
# `initdb` (`pg15_catalog_heaps.txt`, from a fresh 15.19 cluster), whose
# closing VACUUM FREEZE found the 404 rows on 19 blocks, all visible;
# 15.20's `initdb` lays the same 404 rows on 20 (and `pg_attribute` on 65
# blocks against 15.19's 56, with one more `pg_proc` row), so its 20 / 404
# / 20 is another release's heap.
FRESH_CLUSTER_SIZES = [
    ("pg_shdepend", 0, 0.0, 0),
    ("pg_shdepend_depender_index", 1, 0.0, 0),
    ("pg_shdepend_reference_index", 1, 0.0, 0),
    ("pg_authid", 1, 13.0, 1),
    ("pg_auth_members", 1, 3.0, 1),
    ("pg_statistic", 19, 404.0, 19),
    ("pg_authid_rolname_index", 2, 13.0, 0),
    ("pg_authid_oid_index", 2, 13.0, 0),
    ("pg_statistic_relid_att_inh_index", 1, 0.0, 0),
]


@pytest.mark.backlog_fixed("RP-1144")
def test_a_fresh_servers_pg_class_holds_a_fresh_clusters_sizes(tmp_path: Any) -> None:
    """Fixed: the shared catalogs, `pg_statistic` and their indexes showed
    the reference cluster's sizes (`pg_shdepend` 5 / 494 / 5, `pg_authid`
    1 / 16 / 0, `pg_statistic` 27 / 411 / 27), so a database-wide
    ANALYZE's `vac_update_relstats` check found them changed. They now
    hold what `initdb` leaves, which a first ANALYZE measures again."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server, _connect(_dsn(server), "fresh") as conn:
        got = conn.execute(
            "select relname::text, relpages, reltuples::float8, relallvisible "
            "from pg_class where oid in (1214, 1232, 1233, 1260, 1261, 2619, "
            "2676, 2677, 2696) order by oid"
        ).fetchall()
    assert [tuple(r) for r in got] == FRESH_CLUSTER_SIZES


# Found while working RP-1144: `initdb`'s 1831 `pg_depend` rows, by depender
# and referenced catalog and dependency type, as a fresh PostgreSQL 15.20
# cluster holds them (private cluster, 2026-11-29 and 2026-11-30): the system
# views' and `information_schema`'s rewrite rules and row types, the snowball
# text search objects, the TOAST tables, `information_schema`'s functions and
# `plpgsql`. The function 15.20 has and 15.19 has not (oid 4551) is pinned,
# so it has no row: the rows' keys are the ones 15.19's `pg_depend` indexes
# hold (a crate test, `catalog_btree.rs`).
INITDB_DEPENDENCIES = [
    ("pg_class", "pg_class", "a", 8),
    ("pg_class", "pg_class", "i", 4),
    ("pg_class", "pg_namespace", "n", 69),
    ("pg_class", "pg_type", "n", 684),
    ("pg_constraint", "pg_type", "a", 2),
    ("pg_language", "pg_extension", "e", 1),
    ("pg_language", "pg_proc", "n", 3),
    ("pg_proc", "pg_extension", "e", 3),
    ("pg_proc", "pg_namespace", "n", 11),
    ("pg_proc", "pg_proc", "n", 2),
    ("pg_rewrite", "pg_class", "a", 2),
    ("pg_rewrite", "pg_class", "i", 140),
    ("pg_rewrite", "pg_class", "n", 395),
    ("pg_rewrite", "pg_proc", "n", 31),
    ("pg_rewrite", "pg_type", "n", 118),
    ("pg_ts_config", "pg_ts_dict", "n", 30),
    ("pg_ts_dict", "pg_ts_template", "n", 28),
    ("pg_ts_template", "pg_proc", "n", 2),
    ("pg_type", "pg_class", "i", 144),
    ("pg_type", "pg_namespace", "n", 5),
    ("pg_type", "pg_type", "i", 149),
]


@pytest.mark.backlog_fixed("RP-1329")
def test_a_fresh_database_holds_initdbs_dependencies(tmp_path: Any) -> None:
    """Fixed: only `plpgsql`'s extension membership, 4 of the 1831 rows,
    was there, where `pg_class` records all of them."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server, _connect(_dsn(server), "fresh") as conn:
        got = conn.execute(
            "select classid::regclass::text, refclassid::regclass::text, deptype::text, "
            "count(*) from pg_depend group by 1, 2, 3 order by 1, 2, 3"
        ).fetchall()
    assert [tuple(r) for r in got] == INITDB_DEPENDENCIES


def _fresh_rows(conn: Any, sql: str) -> list[tuple]:
    return [tuple(r) for r in conn.execute(sql).fetchall()]


@pytest.mark.backlog_fixed("RP-1546")
def test_a_fresh_server_imports_the_hosts_libc_collations(tmp_path: Any) -> None:
    """`initdb` imports the host's libc locales into `pg_collation`
    (`pg_import_system_collations`): each `locale -a` name of a server
    encoding, then its encoding-stripped alias, at the oids after
    `ucs_basic`'s 12340, with glibc's version as `collversion`. The
    reference runs on the same host, so both import the same locales
    (PostgreSQL 15.20, Ubuntu 24.04, 2026-12-02: `C.utf8` 12341,
    `en_US.utf8` 12342, `en_US` 12343, version 2.39)."""
    from tests.test_rust_pgserver_slice import _Server

    sql = (
        "select oid::int8, collname, collprovider::text, collencoding, collcollate,"
        " collctype, collversion from pg_collation"
        " where collprovider <> 'i' order by oid"
    )
    with psycopg.connect(PG15_DSN, autocommit=True, connect_timeout=5) as ref:
        want = _fresh_rows(ref, sql)
    with _Server(tmp_path) as server, _connect(_dsn(server), "fresh") as conn:
        got = _fresh_rows(conn, sql)
    assert got == want


@pytest.mark.backlog_fixed("RP-1763")
def test_each_icu_collation_carries_its_own_comment(pg: Any, pg15: Any) -> None:
    """`initdb` comments each ICU collation with its locale's English
    name. The recorded comments were keyed by another cluster's oids, so
    each landed on another collation: `und-x-icu` read "Danish (Denmark)"
    (PostgreSQL 15.20: "Unknown language")."""
    sql = (
        "select collname, obj_description(oid, 'pg_collation') from pg_collation"
        " where collname in ('und-x-icu', 'af-x-icu', 'ar-x-icu', 'de-AT-x-icu',"
        " 'sr-Latn-x-icu', 'en-US-x-icu', 'default', 'C') order by collname"
    )
    assert _fresh_rows(pg, sql) == _fresh_rows(pg15, sql)
    # The text-search objects' comments were keyed to oids that are ICU
    # collations here, and `plpgsql`'s extension comment was listed twice.
    sql = (
        "select classoid::regclass::text, count(*) from pg_description"
        " where classoid in ('pg_ts_dict'::regclass, 'pg_ts_config'::regclass,"
        " 'pg_ts_template'::regclass, 'pg_extension'::regclass, 'pg_language'::regclass)"
        # What `initdb` made: an extension someone added to the reference
        # brings a comment of its own.
        " and objoid < 16384 group by 1 order by 1"
    )
    assert _fresh_rows(pg, sql) == _fresh_rows(pg15, sql)
    sql = (
        "select obj_description('arabic_stem'::regdictionary),"
        " obj_description('english'::regconfig)"
    )
    assert _fresh_rows(pg, sql) == _fresh_rows(pg15, sql)


@pytest.mark.backlog("RP-1546")
def test_the_icu_collations_follow_the_hosts_libc_imports(pg: Any, pg15: Any) -> None:
    """`initdb` makes the ICU collations after the libc imports, so their
    oids, and every later initdb object's, move with the host's locale
    count (PostgreSQL 15.20, Ubuntu 24.04: `und-x-icu` 12344). This server
    keeps the reference cluster's oids from 12713 up, so this passes only
    on a host with that cluster's 372 locales (the macOS reference)."""
    sql = (
        "select 'und-x-icu'::regcollation::oid::int8, 'information_schema'::regnamespace::oid::int8"
    )
    assert _fresh_rows(pg, sql) == _fresh_rows(pg15, sql)


@pytest.mark.backlog_fixed("RP-1546")
def test_a_fresh_servers_collations_and_comments_are_the_recorded_ones(tmp_path: Any) -> None:
    """A fresh cluster's `reltuples` is each catalog's row count, whatever
    locales the operating system has: `initdb`'s closing VACUUM counted
    them (PostgreSQL 15.20, private cluster, 2026-11-30: `pg_collation`
    1283 and 1283, `pg_description` 5233 and 5233)."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server, _connect(_dsn(server), "fresh") as conn:
        got = {
            name: (
                conn.execute(
                    "select reltuples::int8 from pg_class where oid = %s::regclass", (name,)
                ).fetchone()[0],
                conn.execute(f"select count(*) from {name}").fetchone()[0],
            )
            for name in ("pg_collation", "pg_description")
        }
    assert {n: rows for n, (_, rows) in got.items()} == {n: rec for n, (rec, _) in got.items()}


# Found while working RP-1537: PostgreSQL 15.19 (port 5415, 2026-12-04).
# A backend that has sent its FATAL exits at once, whether or not its
# client has read it: right after `pg_terminate_backend(pid)` (no wait) its
# row leaves `pg_stat_activity` within a few milliseconds.
@pytest.mark.backlog_fixed("RP-2005")
def test_a_terminated_backend_leaves_at_once(rust_pg: Any) -> None:
    """Fixed: the connection lingered up to 5 s for its client to close
    before the backend was dropped, and stayed in the proc array meanwhile."""
    with rust_pg.connect() as conn, rust_pg.connect() as victim:
        conn.autocommit = victim.autocommit = True
        pid = victim.info.backend_pid
        sent = conn.execute("select pg_terminate_backend(%s)", (pid,)).fetchone()
        deadline = time.monotonic() + 1.0
        listed = 1
        while listed and time.monotonic() < deadline:
            (listed,) = conn.execute(
                "select count(*) from pg_stat_activity where pid = %s", (pid,)
            ).fetchone()
            time.sleep(0.01)
    assert (sent, listed) == ((True,), 0)


# Found while working RP-1537: PostgreSQL 15.19 (port 5415, 2026-12-04).
# The idiomatic `select pg_terminate_backend(pid) from pg_stat_activity
# where ...` signals each row's backend; so does a call inside an
# expression. Both were 0A000 "is not supported yet" until RP-2006.
@pytest.mark.backlog_fixed("RP-2006")
def test_a_signal_function_over_rows(rust_pg: Any) -> None:
    def ask(conn: Any, sql: str) -> Any:
        try:
            return conn.execute(sql).fetchall()
        except psycopg.Error as e:
            return (e.sqlstate, e.diag.message_primary)

    got = []
    with rust_pg.connect() as conn:
        conn.autocommit = True
        for call in (
            "select pg_terminate_backend(pid, 5000) from pg_stat_activity where pid = {v}",
            "select pg_terminate_backend({v}) is true",
        ):
            with rust_pg.connect() as victim:
                victim.autocommit = True
                answer = ask(conn, call.format(v=victim.info.backend_pid))
                try:
                    victim.execute("select 1")
                    victim_saw = None
                except psycopg.Error as e:
                    victim_saw = e.sqlstate
            got.append((answer, victim_saw))
    assert got == [([(True,)], "57P01")] * 2
