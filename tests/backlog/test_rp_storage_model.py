"""Gap tests for the PostgreSQL server's side of the move to mongod's storage
model (`tasks/mongod-storage-model-plan.md`, decisions 3 and 7).

`secantusd-pg` shares `secantus-storage` with `secantusd-mdb`, so a store it
writes must be one mongod 8.2.11 opens too, with each table a collection
(table `widgets` in database `postgres` is the collection `postgres.widgets`,
its PRIMARY KEY the `_id`, as the SQL-to-MongoDB hand-off already does
through `secantusd-mdb`).
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from tests.backlog.conftest import pg_answer
from tests.backlog.test_rm_storage_model import (
    _mongod_answers,
    _mongod_on,
    _stop_mongod,
    _wait_primary,
)


def _pg_store(home: Path) -> None:
    from tests.test_rust_pgserver_slice import _Server

    with _Server(home) as server, server.connect() as conn:
        cur = conn.cursor()
        cur.execute("CREATE TABLE widgets (id int PRIMARY KEY, name text, qty int)")
        cur.execute("INSERT INTO widgets VALUES (1,'bolt',40),(2,'nut',75)")


def _count(path: Path, prefix: str) -> int:
    return sum(1 for p in path.iterdir() if p.name.startswith(prefix) and p.suffix == ".wt")


@pytest.mark.backlog_fixed("RP-1074")
def test_a_table_is_its_own_collection_table(tmp_path: Path) -> None:
    """A table is stored as mongod stores a collection: its own
    `collection-<UUID>.wt` table, and an `index-<UUID>.wt` table for its
    PRIMARY KEY (the `_id_` index). The first `CREATE TABLE` of a store
    added three more collections and their indexes (the heap and B-tree
    page maps and the oid counter), made lazily where PostgreSQL's `initdb`
    makes every catalog; they are made at server start now."""
    from tests.test_rust_pgserver_slice import _Server

    base = tmp_path / "base"
    with _Server(base) as server, server.connect() as conn:
        conn.cursor().execute("SELECT 1")
    store = tmp_path / "store"
    _pg_store(store)
    grew = (
        _count(store, "collection-") - _count(base, "collection-"),
        _count(store, "index-") - _count(base, "index-"),
    )
    assert grew == (1, 1)


@pytest.mark.backlog_fixed("RP-1074")
def test_mongod_reads_a_table_the_sql_server_wrote(tmp_path: Path) -> None:
    """mongod 8.2.11 started with `--replSet` on a store `secantusd-pg`
    wrote sees the table as a collection, with the documents a MongoDB
    client of `secantusd-mdb` sees (no `__sys_*` fields), and
    `validate({full: true})` passes. Each document carried the row's
    `xmin`, `cmin`, `xmax` and `ctid` as fields; they are kept beside it
    now, in `secantus_pg_tuple_headers`."""
    store = tmp_path / "store"
    _pg_store(store)
    proc, client = _mongod_on(store)
    try:
        assert client is not None, "mongod refused the store (see its log beside the store)"
        with _mongod_answers(store):
            host, port = client.address or ("127.0.0.1", 0)
            _wait_primary(client, f"{host}:{port}")
            coll = client["postgres"]["widgets"]
            docs = sorted(coll.find({}), key=lambda d: d["_id"])
            assert docs == [
                {"_id": 1, "name": "bolt", "qty": 40},
                {"_id": 2, "name": "nut", "qty": 75},
            ]
            result = client["postgres"].command("validate", "widgets", full=True)
            assert (result["valid"], result["nrecords"]) == (True, 2)
    finally:
        _stop_mongod(proc, client)


@pytest.mark.backlog("RP-1522")
def test_the_oplog_holds_a_sql_row_without_its_tuple_header(tmp_path: Path) -> None:
    """An entry of mongod 8.2.11's oplog holds a document as its collection
    holds it, so an insert's `o` is the record. A SQL row's `o` carries its
    tuple header too, as `__sys_*` fields, which a change stream on mongod
    then shows."""
    store = tmp_path / "store"
    _pg_store(store)
    proc, client = _mongod_on(store)
    try:
        assert client is not None, "mongod refused the store (see its log beside the store)"
        with _mongod_answers(store):
            host, port = client.address or ("127.0.0.1", 0)
            _wait_primary(client, f"{host}:{port}")
            ops = [
                op
                for entry in client["local"]["oplog.rs"].find({})
                for op in entry["o"].get("applyOps", [entry])
                if (op.get("op"), op.get("ns")) == ("i", "postgres.widgets")
            ]
            assert [op["o"] for op in ops] == [
                {"_id": 1, "name": "bolt", "qty": 40},
                {"_id": 2, "name": "nut", "qty": 75},
            ]
    finally:
        _stop_mongod(proc, client)


# Found working phase 6 of the storage-model plan (2026-11-21): what
# `pg_relation_filepath` and `pg_relation_filenode` give, against
# PostgreSQL 15.19 (measured on port 5415). As decided for RP-112 (Joe,
# 2026-10-22), a relation's file is WiredTiger's, so what is compared is what
# PostgreSQL also guarantees, not its numbers.


@pytest.mark.backlog("RP-1075")
def test_a_catalog_has_a_file(pg: Any) -> None:
    """PostgreSQL 15.19 gives every catalog a file (`pg_class`'s is
    `base/5/1259`, `pg_database`'s `global/1262`); this server computes its
    catalogs and answers NULL, the answer for a relation with no storage."""
    assert pg_answer(
        pg,
        "select pg_relation_filepath('pg_class') is not null,"
        " pg_relation_filepath('pg_database') is not null",
    ) == ("ok", [(True, True)])


@pytest.mark.backlog_fixed("RP-1076")
def test_each_sequence_has_its_own_file(pg: Any) -> None:
    """A sequence is a relation of its own in PostgreSQL 15.19, with its own
    file; every sequence's state was a row of one shared collection, so two
    sequences named the same file. Each now keeps its state in its own
    relation, `__sql_seq_<oid>__`."""
    pg.execute("create sequence fp_s1")
    pg.execute("create sequence fp_s2")
    try:
        assert pg_answer(
            pg, "select pg_relation_filepath('fp_s1') <> pg_relation_filepath('fp_s2')"
        ) == ("ok", [(True,)])
    finally:
        pg.execute("drop sequence fp_s1, fp_s2")


@pytest.mark.backlog_fixed("RP-1077")
def test_relation_filenode(pg: Any) -> None:
    """PostgreSQL 15.19's `pg_relation_filenode` is the relation's
    `pg_class.relfilenode` (an `oid`), the relation mapper's filenode for a
    mapped catalog (whose `relfilenode` is 0: `pg_class` is 1259), and NULL
    for a relation without storage (a view, a partitioned table) or an oid
    `pg_class` does not hold; this server refused the function (0A000)."""
    pg.execute("create table fp_t (id int primary key)")
    pg.execute("create view fp_v as select 1")
    pg.execute("create table fp_p (a int) partition by range (a)")
    try:
        assert pg_answer(
            pg,
            "select pg_relation_filenode('fp_t')"
            " = (select relfilenode from pg_class where relname = 'fp_t'),"
            " pg_relation_filenode('fp_v') is null",
        ) == ("ok", [(True, True)])
        assert pg_answer(
            pg,
            "select pg_relation_filenode('pg_class'),"
            " pg_relation_filenode('pg_namespace'),"
            " pg_relation_filenode('pg_class_oid_index'),"
            " pg_relation_filenode('fp_p'), pg_relation_filenode(0),"
            " pg_typeof(pg_relation_filenode('fp_t'))::text",
        ) == ("ok", [(1259, 2615, 2662, None, None, "oid")])
    finally:
        pg.execute("drop table fp_p")
        pg.execute("drop view fp_v")
        pg.execute("drop table fp_t")


@pytest.mark.backlog_fixed("RP-1829")
def test_a_rewrite_moves_the_relfilenode(pg: Any) -> None:
    """PostgreSQL 15.20 gives a relation a new filenode when it rewrites it
    (`RelationSetNewRelfilenode`): after `TRUNCATE` a table's
    `relfilenode`, and `pg_relation_filenode`, is no longer its oid, and
    after `REINDEX` its index's is not either. This server computed
    `relfilenode` from the oid, so it never moved."""
    pg.execute("create table rf_t (id int primary key)")
    try:
        pg.execute("truncate rf_t")
        pg.execute("reindex table rf_t")
        assert pg_answer(
            pg,
            "select relname, oid = relfilenode, pg_relation_filenode(oid) = oid"
            " from pg_class where relname in ('rf_t', 'rf_t_pkey') order by 1",
        ) == ("ok", [("rf_t", False, False), ("rf_t_pkey", False, False)])
    finally:
        pg.execute("drop table rf_t")


def _moved(pg: Any, rels: tuple[str, ...]) -> list[tuple[str, bool]]:
    """Each relation's name and whether `pg_relation_filenode` has left its
    oid (the TOAST table and its index named by their table's oid)."""
    names = ", ".join(f"'{r}'" for r in rels)
    rows = pg.execute(
        "select case when c.relnamespace = 99"
        " then regexp_replace(c.relname, '[0-9]+', 'N') else c.relname::text end,"
        " pg_relation_filenode(c.oid) <> c.oid"
        " from pg_class c left join pg_class o on c.relnamespace = 99"
        " and c.relname in ('pg_toast_' || o.oid, 'pg_toast_' || o.oid || '_index')"
        f" where c.relname in ({names}) or o.relname in ({names}) order by 1"
    ).fetchall()
    return [(r[0], r[1]) for r in rows]


@pytest.mark.backlog_fixed("RP-1829")
def test_each_rewrite_moves_the_files_it_rewrites(pg: Any) -> None:
    """What PostgreSQL 15.20 moves, statement by statement: VACUUM FULL,
    CLUSTER and TRUNCATE the table, its TOAST table and every index of
    either; a rewriting ALTER TABLE the table and its kept indexes; REINDEX
    TABLE only the indexes, the TOAST one included; a rolled-back TRUNCATE
    nothing; a TRUNCATE of a table made in the same transaction nothing
    (`heap_truncate_one_rel`); an ALTER that adds a column without a
    rewrite nothing; a RESTART the sequence."""
    rels = ("rw_t", "rw_t_pkey", "rw_t_v")

    def fresh() -> None:
        pg.execute("drop table if exists rw_t")
        pg.execute("create table rw_t (id int primary key, v int, t text)")
        pg.execute("create index rw_t_v on rw_t (v)")

    moved_all = [
        ("pg_toast_N", True),
        ("pg_toast_N_index", True),
        ("rw_t", True),
        ("rw_t_pkey", True),
        ("rw_t_v", True),
    ]
    try:
        for statement in (
            "vacuum full rw_t",
            "cluster rw_t using rw_t_pkey",
            "truncate rw_t",
        ):
            fresh()
            pg.execute(statement)
            assert _moved(pg, rels) == moved_all, statement
        # The rewriting ALTER's table and untouched index. (PostgreSQL also
        # gives the table a new TOAST relation and recreates `rw_t_v`, each
        # under a new oid whose filenode is that oid.)
        fresh()
        pg.execute("alter table rw_t alter v type bigint")
        assert [m for m in _moved(pg, rels) if m[0] in ("rw_t", "rw_t_pkey")] == [
            ("rw_t", True),
            ("rw_t_pkey", True),
        ]
        fresh()
        pg.execute("reindex table rw_t")
        assert _moved(pg, rels) == [
            ("pg_toast_N", False),
            ("pg_toast_N_index", True),
            ("rw_t", False),
            ("rw_t_pkey", True),
            ("rw_t_v", True),
        ]
        fresh()
        pg.execute("alter table rw_t add column w int")
        with pg.transaction(force_rollback=True):
            pg.execute("truncate rw_t")
        assert not any(m for _, m in _moved(pg, rels))
        pg.execute("drop table rw_t")
        with pg.transaction():
            pg.execute("create table rw_t (id int primary key, v int, t text)")
            pg.execute("truncate rw_t")
        assert not any(m for _, m in _moved(pg, rels))
        pg.execute("drop sequence if exists rw_s")
        pg.execute("create sequence rw_s")
        pg.execute("alter sequence rw_s restart")
        assert pg_answer(pg, "select pg_relation_filenode('rw_s') <> 'rw_s'::regclass::oid") == (
            "ok",
            [(True,)],
        )
    finally:
        pg.execute("drop table if exists rw_t")
        pg.execute("drop sequence if exists rw_s")


@pytest.mark.backlog_fixed("RP-1829")
def test_a_catalog_rewrite_moves_its_map_entry(tmp_path: Path) -> None:
    """PostgreSQL 15.20: VACUUM FULL of a mapped catalog moves its entry in
    the relation map, so `pg_relation_filenode('pg_class')` leaves 1259
    while `pg_class.relfilenode` stays 0; of an unmapped one it moves
    `relfilenode` itself; the catalog's indexes and TOAST table go with it,
    and REINDEX INDEX moves a catalog index alone. A shared catalog's move
    is the cluster's, seen from every database: so this test has a server
    of its own, or the module's next reader of `pg_class`'s filenode
    (`test_relation_filenode`) sees the move."""
    from tests.test_rust_pgserver_slice import _Server

    with _Server(tmp_path) as server, server.connect() as pg:
        _catalog_rewrite_moves_its_map_entry(pg)


def _catalog_rewrite_moves_its_map_entry(pg: Any) -> None:
    pg.execute("vacuum full pg_class")
    pg.execute("vacuum full pg_namespace")
    pg.execute("reindex index pg_proc_oid_index")
    assert pg_answer(
        pg,
        "select relname::text, relfilenode = 0, pg_relation_filenode(oid) <> oid"
        " from pg_class where relname in ('pg_class', 'pg_class_oid_index',"
        " 'pg_namespace', 'pg_namespace_oid_index', 'pg_toast_2615',"
        " 'pg_proc_oid_index') order by 1",
    ) == (
        "ok",
        [
            ("pg_class", True, True),
            ("pg_class_oid_index", True, True),
            ("pg_namespace", False, True),
            ("pg_namespace_oid_index", False, True),
            ("pg_proc_oid_index", True, True),
            ("pg_toast_2615", False, True),
        ],
    )


@pytest.mark.backlog_fixed("RP-1135")
def test_filepath_of_a_relation_the_open_transaction_created(pg: Any) -> None:
    """PostgreSQL 15.20 names the file of a table and of its primary key
    created in the open transaction (the creating transaction sees its own
    catalog rows); this server answered NULL for both until the CREATE
    committed, because `pg_relation_filepath` did not read through the open
    block as the size functions do, and the storage looked the table up in
    a session of its own."""
    with pg.transaction(force_rollback=True):
        pg.execute("create table fp_tx (id int primary key)")
        assert pg_answer(
            pg,
            "select pg_relation_filepath('fp_tx') is not null,"
            " pg_relation_filepath('fp_tx_pkey') is not null",
        ) == ("ok", [(True, True)])


@pytest.mark.backlog_fixed("RP-2125")
def test_a_row_mongodb_wrote_before_a_crash_comes_back_without_its_header(
    tmp_path: Path,
) -> None:
    """RP-1074's hand-off, with the MongoDB server killed rather than stopped.

    A row `secantusd-mdb` writes is no longer the version its tuple header
    describes, so SQL reads it with no `ctid` or `xmin`, and does after a
    clean stop. After a crash the next open rolls the store back to its
    stable timestamp, which restores the header, and then replays the oplog
    entry. The replay applied the update to the row with that header merged
    in, and the row came back as the version it no longer is:
    `(1, 11, '(0,1)', '724')` (Windows 11, 2026-12-18, where the slice
    test's `terminate()` was such a kill). An entry that writes no op on a
    row's header is not the PostgreSQL server's, so the replay now applies
    it to the record as stored."""
    import subprocess

    import pymongo

    from tests.backlog.conftest import _RS_BANNER, RS_BINARY, SPAWN_KWARGS
    from tests.server_pipes import watch_server
    from tests.test_rust_pgserver_slice import _Server

    home = tmp_path / "store"
    with _Server(home) as server, server.connect() as conn:
        cur = conn.cursor()
        cur.execute("CREATE TABLE handed (id int PRIMARY KEY, qty int)")
        cur.execute("INSERT INTO handed VALUES (1, 10), (2, 20)")

    assert RS_BINARY.exists(), f"{RS_BINARY} is not built (./inv rust-binary-build)"
    proc = subprocess.Popen(
        [str(RS_BINARY), "--port", "0", "--storage-path", str(home)],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        **SPAWN_KWARGS,
    )
    # Stopped, and its store removed, if this process goes first (RM-897).
    watch_server(proc, home)
    try:
        assert proc.stdout is not None
        m = None
        for _ in range(20):
            line = proc.stdout.readline()
            m = _RS_BANNER.search(line)
            if m or not line:
                break
        assert m, "secantusd-mdb did not start"
        client = pymongo.MongoClient(
            host=m.group(1), port=int(m.group(2)), serverSelectionTimeoutMS=15_000
        )
        try:
            handed = client["postgres"].get_collection(
                "handed", write_concern=pymongo.WriteConcern(j=True)
            )
            handed.update_one({"_id": 1}, {"$set": {"qty": 11}})
        finally:
            client.close()
    finally:
        # A crash: no shutdown runs.
        proc.kill()
        proc.wait(timeout=30)

    with _Server(home) as server, server.connect() as conn:
        cur = conn.cursor()
        cur.execute("SELECT id, qty, ctid::text, xmin::text FROM handed WHERE id = 1")
        assert cur.fetchall() == [(1, 11, None, None)]
