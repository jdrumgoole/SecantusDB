# Plan: each system catalog becomes its own relation (RP-1075)

Status: **reviewed** (2026-12-02). Joe answered the six questions in
section 3; phase 0 may start. Joe's decision is recorded on
RP-1075 in `tasks/backlog-rust-postgres.md` (commit `f62979222`): option
(1). Each system catalog becomes a relation of its own, read and written
through its own WiredTiger table the way PostgreSQL reads its heaps, and
`pg_relation_filepath` names that file. Options (2) and (3) are off the
table. The item stays open until every catalog table and every catalog index
has a file.

Everything below about current code was read on `origin/pg-batch` at
`f62979222`; line numbers are from that commit.

---

## 1. Current state, measured from code

### 1.1 Where catalog rows come from

A catalog is a **virtual table** with no storage behind it.
`PgHandler::lookup_inner` (`crates/secantus-pg/src/lib.rs`) answers
`virtual_table(name)` before it looks at any stored table. Its definition is
`virtual_table_base` plus the columns from `catalog_fill::extra_columns`,
laid out in PostgreSQL 15's column order by `catalog_order::conform`.

Rows are built per read:

- `virtual_rows(name, filter)` (lib.rs:25596) is the cached entry point. It
  caches 23 catalogs (`CACHED`: `pg_am`, `pg_attribute`, `pg_class`,
  `pg_constraint`, `pg_depend`, `pg_proc`, `pg_type` and the rest). The cache
  key is (message cycle, catalog version, settings generation). If the filter
  pins one oid (`catalog_key`, RP-715 / RP-927 / RP-970), only that
  relation's or type's rows are built. Rows are then filtered in memory with
  `CatalogRows::filtered`, which runs `secantus_core::query::matches` over
  every row built.
- `build_catalog_rows` (lib.rs:~25790-29330, about 3,500 lines) is one
  `match` with an arm per catalog or view:
  - `pg_class`, `pg_namespace`, `pg_index`, `pg_trigger`, `pg_attrdef`,
    `pg_type`, `pg_language`, `pg_proc`, `pg_inherits`,
    `pg_partitioned_table`, `pg_roles`/`pg_authid`, `pg_extension`,
    `pg_range`, `pg_attribute`, `pg_enum`, `pg_database`, `pg_constraint`
    and others;
  - helpers in other modules: `pg_am_rows`, `pg_cast_rows`,
    `pg_opclass_rows`, `pg_policy_rows`, `pg_depend_rows`,
    `pg_description_rows`, `pg_rewrite_rows`, `fdw_catalog_rows`,
    `pg_event_trigger_rows`, `pg_default_acl_rows`, `pg_statistic_rows`;
  - `system_catalogs::system_catalog_rows` for the `STATIC`, `STATEFUL` and
    `EMPTY` lists in `system_catalogs.rs`;
  - a fallback to `catalog_object_rows` (`catalog_objects.rs`:
    `pg_tablespace`, `pg_publication`, `pg_statistic_ext`, ...).

  After the arm runs, `fill_catalog_columns` (`catalog_fill.rs`, 1,968 lines)
  sets the constant and derived columns. For `pg_proc`, `pg_type` and
  `pg_constraint`, `builtin_catalog_rows` puts the baked built-in rows in
  front. Installed extensions' rows are appended from `ext_members`. For
  `pg_attribute`, `system_relation_attributes` adds 3,054 rows for
  PostgreSQL's own relations, built once per process (RP-715).
- System views (`pg_tables`, `pg_indexes`, `pg_views`, `pg_roles`,
  `pg_user`, `pg_policies`, `pg_rules`, `pg_matviews`, `pg_sequences`, and
  `information_schema.columns`, `.tables`, `.views`, ...) are also arms of
  the same match. They read the same `__sql_*__` collections directly.

**Baked rows.** `pg15_catalog_rows.txt` is 9,967 lines on `pg-batch` (the
backlog text says 8,135, which is out of date). It holds 17 relations in
ctid order, dumped by `tools/probes/pg15_system_catalog_dump.py`:

| Relation | Rows |
|---|---|
| `pg_proc` | 3,244 |
| `pg_depend` | 1,831 |
| `pg_amop` | 945 |
| `pg_operator` | 799 |
| `pg_amproc` | 696 |
| `pg_type` | 611 |
| `pg_init_privs` | 213 |
| `pg_opclass` | 177 |
| `pg_aggregate` | 148 |
| `pg_opfamily` | 146 |
| `pg_rewrite` | 142 |
| `pg_conversion` | 128 |
| `pg_constraint` | 111 |
| `information_schema.sql_*` (4 tables) | 759 |

Other built-in rows are not in that file. They come from compiled tables and
TSVs (`pg_attribute_system.tsv`, `catalog_columns.tsv`,
`pg15_proc_descriptions.tsv`, `pg15_other_descriptions.tsv`,
`pg15_class_sizes.tsv`, `pg15_catalog_statistics.txt`) or from code
(`pg_am_rows`, `pg_collation_rows`, `Databases::builtin`,
`BUILTIN_MEMBERSHIPS`).

**`__sql_*__` collections.** There are 58 distinct names in
`crates/secantus-pg` and `crates/secantus-pgcatalog`, plus one
`__sql_seq_<oid>__` per sequence (RP-1076). Each lives in the database's
storage namespace (the PostgreSQL database name). Cluster-wide state lives in
`__secantus_pg__` instead: `databases`, `roles`, `oid_counter`, the
role-settings and role-members collections, and `pgstat`. Which catalog each
one feeds:

| Collection(s) | Feeds |
|---|---|
| `__sql_catalog__` (one denormalised `TableDef` document per table: columns, constraints, indexes) | `pg_class`, `pg_attribute`, `pg_index`, `pg_constraint`, `pg_attrdef`, `pg_inherits`, `pg_partitioned_table`; name resolution for every statement (`lookup_inner`) |
| `__sql_composites__` (row types and standalone composites; a relation's oid is read from here, `relation_oid` lib.rs:14139), `__sql_domains__`, `__sql_base_types__`, `__sql_enums__` + `__sql_enum_meta__`, `__sql_ranges__`, `__sql_type_owners__` | `pg_type`, `pg_enum`, `pg_range`; `pg_class` oids |
| `__sql_views__`, `__sql_matviews__`, `__sql_rules__` | `pg_class` (relkind v/m), `pg_rewrite` |
| `__sql_sequences__` (+ `__sql_seq_<oid>__` state, which stays: it is the sequence's relation, not a catalog) | `pg_sequence`, `pg_class` |
| `__sql_functions__`, `__sql_aggregates__`, `__sql_operators__`, `__sql_opfamilies__`, `__sql_opclasses__`, `__sql_amops__`, `__sql_amprocs__`, `__sql_casts__`, `__sql_conversions__`, `__sql_access_methods__`, `__sql_collations__`, `__sql_transforms__`, `__sql_extensions__`, `__sql_extension_rows__` | `pg_proc`, `pg_aggregate`, `pg_operator`, `pg_opfamily`, `pg_opclass`, `pg_amop`, `pg_amproc`, `pg_cast`, `pg_conversion`, `pg_am`, `pg_collation`, `pg_transform`, `pg_extension`, extension members everywhere |
| `__sql_schemas__` | `pg_namespace` |
| `__sql_triggers__`, `__sql_event_triggers__`, `__sql_policies__`, `__sql_rls__` | `pg_trigger`, `pg_event_trigger`, `pg_policy`, `pg_class.relrowsecurity` |
| `__sql_grants__`, `__sql_column_grants__`, `__sql_relation_acl__`, `__sql_object_acl__`, `__sql_default_acl__`, `__sql_parameter_acl__` | the `*acl` columns, `pg_default_acl`, `pg_parameter_acl` |
| `__sql_comments__`, `__sql_index_comments__`, `__sql_builtin_proc_comments__`, `__sql_shared_comments__` | `pg_description`, `pg_shdescription` |
| `__sql_relstats__` | `pg_class.relpages/reltuples/relallvisible`, `pg_statistic` (`statistic.rs`) |
| `__sql_statistics__`, `__sql_statext_data__` | `pg_statistic_ext`, `pg_statistic_ext_data` |
| `__sql_tablespaces__`, `__sql_publications__`, `__sql_subscriptions__`, `__sql_fdw__` | `pg_tablespace`, `pg_publication*`, `pg_subscription`, the FDW catalogs |
| `__sql_largeobjects__`, `__sql_largeobject_chunks__` | `pg_largeobject_metadata`, `pg_largeobject` |
| `__sql_db_settings__`, `__sql_role_settings__`, `__sql_role_members__` | `pg_db_role_setting`, `pg_auth_members` |
| `__sql_heap_pages__`, `__sql_btree_pages__`, `__sql_xid__` | **not catalogs**: the persisted heap and B-tree page models (`heap_store.rs`, `btree.rs`) and the xid reservation (`xids.rs`). These stay. |

Shared catalogs are assembled from both places. `pg_database` comes from
`DatabaseRegistry::all`, which combines the hard-coded
`template1`/`template0`/`postgres` (oids 1/4/5), the `--database` names (oids
handed out in process and never stored), and `__secantus_pg__.databases`.
Two shared-in-PostgreSQL catalogs are kept per database:

- `pg_tablespace`'s user rows come from `catalog_docs(TABLESPACE_COLLECTION)`
  on `self.db()` (`catalog_objects.rs:760`).
- `pg_db_role_setting`'s database rows come from `__sql_db_settings__` in
  each database.

### 1.2 How DDL writes catalog state today

DDL writes server-shaped documents, not catalog rows.

- `rewrite_catalog` (lib.rs:36069) deletes and re-inserts the table's whole
  `TableDef` document in `__sql_catalog__`, then calls `refresh_row_type` to
  update `__sql_composites__`. The open transaction's own changes are layered
  over this through `self.pending` / `note_uncommitted`.
- Savepoints capture the collections a statement writes (`written_tables`,
  lib.rs:~34050) through the storage `UndoJournal`
  (`secantus-storage/src/lib.rs:6492`). `undo_note_row` records the first
  write of each row after a savepoint.
- Invalidation is coarse. `bump_catalog_version` (lib.rs:983) runs after any
  statement that might change the catalog. Since RP-911 it is narrowed by the
  storage's **catalog document change log**: `CatalogDocWrites` /
  `catalog_doc_changes_since` (storage lib.rs:7077-7230, 9475) records, for
  each commit, the `_id`s it wrote in any collection whose name starts with
  `__`. `patched_type_catalog` re-reads at most `PATCH_MAX` = 64 changed
  documents instead of the whole collection. This is the `inval.c` analogue
  the plan builds on.
- The planner does not read catalogs. `publish_user_types` (lib.rs:6811)
  builds thread-local tables once per (store, db, catalog version, owner).
  There are 97 `pub fn set_*` setters in `secantus-pgplan`: `set_views`,
  `regobj::set_procs`, `set_roles`, `set_namespaces`, `set_user_types`, and
  so on.
- Oids come from one counter (`mint_global_oids`, lib.rs:24575; RP-137) in
  `__secantus_pg__.oid_counter`. On a fresh store it starts at
  `COMPOSITE_TYPE_OID_BASE` = 67,000 (`highest_banded_oid`), where PostgreSQL
  starts at 16,384 (`FirstNormalObjectId`). Several oids are derived, not
  minted:
  - `typarray` = oid + 100,000, "never stored" (lib.rs:6255-6260);
  - a multirange type = range oid + 200,000;
  - range constructors from 900,000,000;
  - tablespaces, publications and statistics objects get an FNV hash of their
    name (`index_oid`, lib.rs:14634, via `catalog_objects.rs:639`).
- Writing a catalog directly is refused. `catalog_write_refused`
  (lib.rs:~23455) returns `0A000 modifying the system catalog "<t>" is not
  supported`. An UPDATE that leaves every row unchanged is let through, for
  pgjdbc (`system_catalog_update`).

### 1.3 What already models catalog heaps (without storing them)

- `catalog_heap.rs`: initdb's ctid for every built-in row, every heap page,
  the free-space map and the visibility map (`pg15_catalog_heaps.txt`).
- `catalog_btree.rs` / `btree_model.rs`: initdb's catalog B-tree pages
  (`pg15_catalog_indexes.txt`, 162 trees: the 122 `pg_catalog` indexes plus
  the catalogs' TOAST indexes, such as 2837, and four that appear to belong
  to `information_schema` TOAST tables).
- `catalog_places.rs`: where DDL's later rows would go (`heap_insert` and
  `RelationGetBufferForTuple`) for `pg_class`, `pg_type`, `pg_attribute`,
  `pg_index`, `pg_rewrite` and `pg_proc`. These places are kept in memory
  only, which is RP-291's restart gap.
- `catcache.rs` / `catalog_reads.rs`: which syscache and relcache lookups
  PostgreSQL would make, counted in `pg_stat_sys_*`. Their own header says:
  "This server's catalogs are computed, not scanned, so nothing here reads
  them."

### 1.4 `pg_relation_filepath` and `pg_relation_filenode` now

`relation_filepath` (lib.rs:23955) resolves the regclass, then:

- for an index: `storage.index_table_name(...)` (a primary key maps to
  `_id_`);
- for a sequence: `__sql_seq_<oid>__`'s collection;
- for a stored table: `storage.collection_table_name(...)`;
- otherwise NULL. This covers views and **every catalog**:
  `self.relations()` does not hold them, and `virtual_table` is checked as
  well.

The answer is `<ident>.wt` relative to the data directory, the form RP-112
decided on. `pg_relation_filenode` (RP-1077, fixed 2026-12-03) reads
`pg_class.relfilenode` as dbsize.c does, and a mapped catalog's (`relfilenode`
0) from initdb's relation map, its own oid; neither moves on a rewrite yet
(RP-1829). The gap
test is `tests/backlog/test_rp_storage_model.py::test_a_catalog_has_a_file`,
which asks for `pg_class` and `pg_database`.

---

## 2. Target design

### 2.1 Catalog heaps

- **One collection per catalog per database.** A per-database catalog with
  oid `R` is the collection `__sql_rel_<R>__` in that database's namespace.
  This is PostgreSQL's `base/<dboid>/<R>`, named by oid as sequences are
  named (`__sql_seq_<oid>__`, RP-1076).
- **The 11 shared catalogs live once, in `__secantus_pg__`, the server's
  `global/`.** They are `pg_authid` 1260, `pg_auth_members` 1261,
  `pg_database` 1262, `pg_db_role_setting` 2964, `pg_tablespace` 1213,
  `pg_shdepend` 1214, `pg_shdescription` 2396, `pg_shseclabel` 3592,
  `pg_replication_origin` 6000, `pg_subscription` 6100 and
  `pg_parameter_acl` 6243.
- **mongod sees ordinary collections.** Each catalog is an ordinary
  collection with its own `collection-<UUID>` ident in `_mdb_catalog`, which
  is what mongod already sees for today's `__sql_*__` collections. This keeps
  mongod and `secantusd-mdb` able to open the store, `validate` passing, and
  oplog replay rebuilding the catalogs in an unlogged replica-set store.
- **Why not private `secantus_*` WiredTiger tables?** RP-1074 used one for
  tuple headers, but a private table:
  - has no `_mdb_catalog` entry, so mongod would see a database with missing
    data;
  - would need its own index machinery;
  - has no oplog, which loses the replay recovery path decision 8 of the
    storage-model plan relies on.
- **`pg_relation_filepath(catalog)`** returns that collection's ident file.
  For a shared catalog it is the same file from every database, as
  `global/1262` is; for a per-database catalog it differs by database, as
  `base/1/1259` and `base/5/1259` do.
- **Row layout.**
  - One BSON document per tuple, fields named after the catalog's columns in
    PostgreSQL's attnum order (`catalog_order` already holds the order).
  - Values are encoded as the builders encode them today, so no reader
    changes shape.
  - `oid` is `_id` when the catalog has an oid column, as a user table's
    primary key is `_id`.
  - For a catalog with no oid but a unique index (`pg_attribute` on
    (attrelid, attnum), `pg_index` on indexrelid, `pg_aggregate`,
    `pg_range`, `pg_sequence`, ...), `_id` is that key, the same way the
    server keys a composite primary key as an `_id` document.
  - `pg_depend` and `pg_shdepend` have no unique key, so their `_id` is
    generated (decided: section 3, question 3).
- **System columns.** Catalog rows get tuple headers (`xmin`, `cmin`,
  `xmax`, `ctid`) in `secantus_pg_tuple_headers`, like user rows.
  `tuple_headers::Headers::open` skips every `__` collection today. It gains
  an exception for `__sql_rel_` collections.
  - A row's ctid comes from the heap model: for initdb's rows,
    `catalog_heap.rs`; for later ones, the generic `RelationGetBufferForTuple`
    placement that `catalog_places.rs` does today for six catalogs,
    generalised to all 64.
  - The heap model is persisted like a user table's (`heap_store`,
    `__sql_heap_pages__`). That closes RP-291's "places are kept in memory"
    gap.
- **TOAST.** PostgreSQL also gives every catalog's TOAST table and TOAST
  index a file. The server does not model TOAST ("What is not modelled:
  TOAST", `heap.rs`). Joe put the catalogs' TOAST tables and indexes in
  scope (section 3, question 6); they are not in the 64 + 122 count, which
  grows by them.

### 2.2 Catalog indexes

- Each of the 122 indexes becomes a storage index on its catalog's
  collection: `index-<UUID>`, KeyString, written in the PG server's BinData
  order (`BINDATA_ORDER_OPT` = `bytes`), exactly as a user B-tree index is.
  Unique indexes are unique.
- The oid index (`pg_class_oid_index` and the others) is the collection's
  `_id_` index, as a user primary key is today, so `relation_filepath`'s
  existing index branch answers for it.
- **Key order must equal PostgreSQL's opclass order.** `name_ops` and
  `text_ops` under C collation are byte order, which KeyString strings
  already have. `oid_ops`, `int2`, `int4` and `char_ops` are numeric or byte
  order.
- **`oidvector` is a problem.** It is used by
  `pg_proc_proname_args_nsp_index`. An array field in a mongod index is
  multikey (one key per element), so the whole vector needs an expression
  key: the hidden-field mechanism of `expr_index.rs`, holding a value ordered
  by `btoidvectorcmp` (length first, then elements).
- The `catalog_index_columns` / `catalog_indexes` definitions that
  `scan_estimate.rs` uses for EXPLAIN and for costing come from the same
  dump, so the plan PostgreSQL would choose and the index the executor walks
  are the same object.

### 2.3 Bootstrap: what initdb writes

- Store creation runs an **initdb** step (new
  `crates/secantus-pg/src/initdb.rs`). It is called from `server::bind_with`
  where `ensure_catalog_collections` and `ensure_oid_counter` run now
  (server.rs:670-705), before any client connects:
  1. Create the shared catalogs in `__secantus_pg__`.
  2. Create the per-database catalogs and indexes in `template1`.
  3. Insert initdb's rows in ctid order, with initdb's xmin and ctid in each
     header.
  4. Copy `template1` to `template0` and `postgres`, as initdb does.
- **Rows come from a full dump.** Every one of the 64 catalogs (and the four
  `information_schema` `sql_*` tables) is dumped from a fresh 15.19 database,
  all columns plus `xmin` and `ctid`, by an extended
  `pg15_system_catalog_dump.py`. The code paths that build initdb's rows
  today (`pg_am_rows`, `pg_collation_rows`, `system_relation_attributes`,
  `Databases::builtin`, `BUILTIN_MEMBERSHIPS`, the description TSVs,
  `pg15_catalog_statistics.txt` for `pg_statistic`, `pg15_class_sizes.tsv`
  for catalog `pg_class` sizes) stop producing rows at read time. Their data
  becomes rows initdb inserts.
- The oid counter is left where initdb leaves `pg_control`'s `nextOid`:
  16,384. The 67,000 base and all derived oid bands are retired (2.5).
- A store that already holds the catalogs skips initdb. The marker is the
  shared `pg_database` relation existing.
- A store `secantusd-mdb` or mongod made, opened by `secantusd-pg` for the
  first time, is initdb'd then. This keeps today's behaviour that the PG
  server starts on such a store.
- Other databases:
  - A `--database` name with no namespace gets `createdb`'s copy of
    `template1` (see question 4 in section 3).
  - `CREATE DATABASE` already copies the template namespace
    (`database_ddl::copy_database`), which is `createdb`'s copy of the
    template's files. It must carry tuple headers.
- **initdb failure fails the start.** Today the start's `ensure_*` errors are
  printed and ignored (`eprintln!` at server.rs:677-702). CLAUDE.md's error
  rule forbids that for a step whose failure leaves a store without catalogs.

### 2.4 How DDL writes catalog rows

- A small heap-access layer (new `catalog_heapam.rs`) gives PostgreSQL's
  catalog API:
  - `CatalogTupleInsert` / `CatalogTupleUpdate` / `CatalogTupleDelete`
    (`indexing.c`) over `heap_insert`/`heap_update`/`heap_delete`;
  - `systable_beginscan(rel, index, keys)` (`genam.c`).
- Writes go through the storage's ordinary document writes, so they get:
  - the user transaction (the catalog change is visible to the creating
    transaction only);
  - the undo journal (ROLLBACK TO SAVEPOINT puts catalog rows back,
    PostgreSQL's subtransaction abort);
  - the oplog;
  - the catalog document change log.
- Each DDL path writes the rows PostgreSQL's code writes, in its order:
  - CREATE TABLE: `heap_create_with_catalog` → `AddNewRelationTuple`
    (`pg_class`), `AddNewAttributeTuples` (`pg_attribute`, including the 6
    system attribute rows PostgreSQL writes per table), `AddNewRelationType`
    (`pg_type` row type and array type), `StoreConstraints`, `index_create`
    (`pg_class` + `pg_index`), `recordDependencyOn` (`pg_depend`),
    `recordDependencyOnOwner` (`pg_shdepend`);
  - every other DDL: the same mapping.
- Oids come from `GetNewOidWithIndex`: the counter, retried past any oid the
  catalog's oid index already holds.
- `TableDef` stops being a stored document. It becomes the **relcache
  entry**, built from `pg_class` + `pg_attribute` + `pg_attrdef` +
  `pg_constraint` + `pg_index` (`RelationBuildDesc`), cached by relation oid.
- Name → oid resolution reads `pg_class_relname_nsp_index` (the `RELNAMENSP`
  syscache).
- `TableDef` gains its relation's storage collection, the relfilenode's
  place, because a catalog's collection name is no longer its relation name.
  This is also the groundwork RP-1829 (a `relfilenode` that moves on a
  rewrite) needs.

### 2.5 Oids, faithfully

A stored row holds its oids, so the derived ones go:

- `typarray` is minted (`AssignTypeArrayOid`) and stored in `pg_type`.
  `USER_TYPE_ARRAY_OID_OFFSET` (in `secantus_pgplan`) is no longer an
  identity; every reader takes `typarray` from the row.
- Multirange types and range constructors are minted in `DefineRange`'s
  order.
- Tablespace, publication and statistics-object oids are minted, not hashed.
- User oids start at 16,384.

These are visible answer changes (section 5, risk "oid churn").

### 2.6 How reads go

- **User SQL over a catalog** (`select * from pg_class where ...`) becomes
  an ordinary scan of a stored table:
  - on the statement's transaction snapshot, as in PostgreSQL (a user query
    reads catalogs through its MVCC snapshot);
  - with tuple headers;
  - using the catalog's storage indexes when the planner picks an index
    path. The planner already costs catalog index paths
    (`scan_estimate.rs`), using `pg_class` sizes and initdb's `pg_statistic`
    rows, which are now stored.
- **Internal lookups** (relcache, syscache, the planner's published tables)
  read the latest committed catalog plus the transaction's own catalog
  writes. This is PostgreSQL's catalog snapshot, and the model is today's
  (`may_fill_catalog_cache`: committed reads on a fresh session, the
  transaction's own changes from its session).
- `virtual_rows` / `CatalogRows` / `build_catalog_rows` no longer build
  tables. The arms that remain are for views and set-returning state that
  PostgreSQL also computes (`pg_locks`, `pg_stat_activity`, `pg_settings`,
  `pg_prepared_xacts`, `pg_cursors`, ...).
- Native builders of real system views (`pg_tables`, `pg_indexes`,
  `information_schema.columns`, ...) are re-pointed at the catalog relations
  in each phase. Replacing them with expansion of their 15.19 definitions
  (`pg15_system_views.tsv`) is not required by RP-1075 and is filed
  separately.

### 2.7 Caching and invalidation (relcache / syscache)

- The storage's catalog document change log is the invalidation queue. Each
  commit's changed `(db, coll, _id)` keys are `inval.c`'s
  `SharedInvalidationMessage`s.
- Caches are keyed by catalog key: relation oid, type oid, (name,
  namespace), and so on. Each is invalidated by the `_id`s a commit names,
  not by `CATALOG_VERSION`.
- A transaction applies its own catalog changes to its private view at each
  command (`CommandCounterIncrement`) and publishes them at commit.
- On ROLLBACK TO SAVEPOINT, the keys the undone rows carried are invalidated
  (`AtEOSubXact_Inval`).
- `PATCH_MAX` = 64 per collection is too small for `pg_attribute` (one wide
  CREATE TABLE exceeds it). Relcache and syscache must invalidate per key
  with no whole-collection fallback, or the first query after DDL grows with
  the schema again (RP-715, RP-911, RP-1073, RP-1100).
- `publish_user_types` keeps its per-version gate in the early phases,
  re-sourced from the catalog relations and patched per key. Turning the 97
  planner setters into lookups by key (the syscache model) is the end state
  and is sequenced last.

### 2.8 What becomes of the `__sql_*__` collections

- **Retired:** every collection in the table in 1.1 except
  `__sql_heap_pages__`, `__sql_btree_pages__`, `__sql_xid__` and the
  per-sequence `__sql_seq_<oid>__`. Each phase retires the ones whose
  catalogs it moves.
- **No migration.** A new format refuses the old store with dump-and-restore
  advice, per the storage-model plan's decision 2.
- `__secantus_pg__.databases` and `roles` are retired into `pg_database` and
  `pg_authid`. `oid_counter` stays as the `pg_control` analogue.
- `secantus-pgcatalog`'s "compatibility contract with the Python server"
  header becomes obsolete. The Python servers are fully deprecated, so
  nothing else is owed to that contract.

### 2.9 Direct catalog writes: decision point for Joe

PostgreSQL 15 lets a superuser run INSERT, UPDATE and DELETE on catalogs.
Each write invalidates the affected cache entries
(`CacheInvalidateHeapTuple`). DDL on a catalog needs
`allow_system_table_mods`. A non-superuser gets 42501. Here, every write is
0A000.

- **(a) Faithful (recommended as the end state).**
  - Superuser DML on a catalog is a heap write plus per-row invalidation.
  - DDL on catalogs is refused with PostgreSQL's 42501 "permission denied:
    "pg_class" is a system catalog" unless `allow_system_table_mods` is set.
  - This is only correct once **everything that acts on catalog contents
    reads them through the caches**. That includes the planner's compiled
    built-in tables (`pg_proc_oids.tsv`, `pg15_function_sigs.tsv`,
    `optype.rs`, ...): an `UPDATE pg_proc SET provolatile = ...` changes
    PostgreSQL's planning.
  - That is a large second project inside `secantus-pgplan` (57k-line
    `lib.rs`).
- **(b) Keep 0A000** as a written scope decision until (a) is built, with
  the non-superuser case answering 42501 as PostgreSQL does.

The phases below keep (b) as the interim answer and put (a) last, as
phase 9 (Joe chose (a), section 3, question 1); RP-1075 closes after it.

---

## 3. Decisions (Joe, 2026-12-02)

All six questions are answered. Phase 1 may start once phase 0 is done.

1. **Direct catalog writes** (2.9): **(a), faithful, built last.** Superuser
   DML on a catalog becomes a heap write plus per-row invalidation, and
   catalog DDL answers 42501 unless `allow_system_table_mods` is set. Until
   that final phase, writes stay 0A000 (a non-superuser gets 42501).
   RP-1075 does not close until (a) is built.
2. **Store-format churn**: **release freeze.** No release of either Rust
   server is cut from the first phase that moves the format (phase 1, format
   15) until the last phase lands. This is the same freeze the
   storage-model plan held between its phases 2 and 6.
3. **`_id` of `pg_depend` and `pg_shdepend` rows**: **a generated id**
   (mongod's default), stable across updates where a ctid is not.
4. **`--database` names**: **persisted through `createdb`.** The first
   start with a new name runs `createdb` from `template1` and writes its
   `pg_database` row and catalogs. A later start without the flag still
   lists the database.
5. **Bootstrap writes**: **untimestamped, then a checkpoint** (as store
   initiation does for the FCV), measured in phase 0 before it is adopted.
6. **Catalog TOAST relations**: **in scope.** Each catalog's `pg_toast`
   table and index get their own relation and file within RP-1075.

---

## 4. Phases

### Every phase (the gate)

Each phase is its own PR, and the server works after each. In every phase:

- **Format bump**: `STORE_FORMAT_VERSION` moves, `store_format.rs`'s test of
  refused versions gains the previous one, and CLAUDE.md's "store format N"
  line and `docs/architecture.md` are updated (the RP-1074 and RP-1076
  commits `7138a68d7` and `8917ea100` are the pattern).
- **Shared storage crate**: `secantusd-mdb` links the change and refuses the
  old format too.
- **Tests that must pass**:
  - the backlog gap tests for the catalogs moved, plus a new per-phase test:
    each moved catalog and each of its indexes has a non-NULL
    `pg_relation_filepath`, the file exists under the store, per-database
    files differ between two databases and shared ones do not;
  - `tests/backlog/test_rp_catalog_latency.py` in full (RP-715, RP-911,
    RP-921, RP-927, RP-928, RP-970, RP-1073, RP-1112);
  - the catalog corpora in `tools/probes/pg_corpora/`: `catalog*`,
    `b39_catalog`, `b47_system_catalogs`, `b48_catalog_columns`,
    `psql_describe{,2,3}`, `sqlalchemy_catalog`, `ts_catalogs`;
  - the psycopg gauge;
  - `tests/backlog/test_rp_catalog_reads.py` (the `pg_stat_sys_*` counts
    must not double-count real scans; see risks);
  - `tests/backlog/test_rp_storage_model.py::test_mongod_reads_a_table_the_sql_server_wrote`,
    extended so mongod 8.2.11 opens the store and `validate({full: true})`
    passes on every catalog collection and index;
  - a restart test: catalog rows, ctids and xmins survive.
- **Measurements**: fresh-store start time and CREATE TABLE cost at 0 and
  3,200 tables, before and after, on a pinned worktree.

### Phase 0: groundwork (no layout change)

- **Files:** `tools/probes/pg15_system_catalog_dump.py` (dump all 64
  catalogs and the four `information_schema.sql_*` tables, with every
  column, `xmin` and `ctid`); new compiled-in dump files beside
  `pg15_catalog_rows.txt`; new `crates/secantus-pg/src/catalog_relations.rs`
  (each catalog's oid, shared flag, `_id` mapping, indexes, and each index's
  storage key spec, taken from the `pg_class`/`pg_index` rows `catalog_meta`
  already reads); unit tests that every index's KeyString order equals its
  opclass order (name, oid, int2/int4, char, text-C, oidvector).
- **Measured and recorded in this plan:**
  - cost of creating about 165 WiredTiger tables and loading about 20k rows
    plus index entries per database, three databases, in a throwaway bench:
    plain cursors versus WiredTiger bulk cursors versus untimestamped plus
    checkpoint;
  - CREATE DATABASE's row copy of a full template.
- **Exit:** dump committed; the six questions in section 3 answered.
- **Risk:** 15.19 versus 15.20 drift. RP-291 found 15.20's `pg_attribute`
  differs; the reference stays 15.19, the release every baked file was
  dumped from.

### Phase 1: the mechanism, and `pg_conversion` end to end (format 15)

**Why `pg_conversion`:**

- per-database, not shared;
- 128 baked rows already dumped in ctid order;
- 3 indexes, one of them non-unique (`pg_conversion_default_index`);
- one writer (`conversions.rs`, 328 lines: CREATE / ALTER / DROP
  CONVERSION) and one collection (`__sql_conversions__`);
- read by few paths, and no planner setter depends on it.

It exercises every mechanism (initdb, heap writes, headers and ctids,
indexes, savepoint undo, invalidation, `pg_relation_filepath`, the mongod
hand-off) without touching name resolution.

- **Files:**
  - new `initdb.rs` and `catalog_heapam.rs`;
  - `server.rs` (initdb in `bind_with`; failure fails the start);
  - `conversions.rs`;
  - `lib.rs`: the `pg_conversion` arm reads the relation,
    `relation_filepath` gains a catalog branch, `is_system_catalog` /
    `catalog_write_refused` treat a stored catalog as refused, the
    `written_tables` entry for `Statement::Conversion`;
  - `catalog_places.rs` (generic placement);
  - `secantus-storage/src/tuple_headers.rs` (`__sql_rel_` exception);
  - `database_ddl.rs` (`copy_database` copies headers; stop ignoring
    `list_indexes` errors);
  - `store_format.rs`.
- **Tests:**
  - new `tests/backlog/test_rp_catalog_relations.py`:
    - `pg_relation_filepath('pg_conversion')` and its three indexes;
    - `select ctid, xmin, * from pg_conversion order by oid` on a fresh store
      equals 15.19's;
    - a CREATE CONVERSION row's ctid and xmin;
    - savepoint rollback of CREATE CONVERSION;
    - restart;
    - two databases have different files;
  - the `catalog_objects` corpus.
- **Exit:**
  - `pg_conversion` and its three indexes have files;
  - a fresh store has no `__sql_conversions__`;
  - the gate is green;
  - fresh-store start within the phase 0 budget.
- **Risks:**
  - initdb cost on every fresh store, which the test suites create by the
    hundred (see section 5);
  - the store now has `template0` and `template1` namespaces that mongod
    lists.

### Phase 2: the shared catalogs (format 16)

`pg_database`, `pg_authid`, `pg_auth_members`, `pg_tablespace`,
`pg_db_role_setting`, `pg_shdescription`, `pg_shseclabel`,
`pg_replication_origin`, `pg_subscription` and `pg_parameter_acl`, all in
`__secantus_pg__`. `pg_shdepend` moves with `pg_depend` in phase 7, because
every DDL writes it.

- **Files:**
  - `lib.rs` `DatabaseRegistry` (reads `pg_database`; `builtin()` and
    `--database` become rows, per question 4);
  - roles (`roles_shared` becomes the AUTHOID/AUTHNAME caches; login reads
    `pg_authid`, as `InitPostgres` does);
  - `db_settings.rs`, `catalog_objects.rs` (tablespaces become shared,
    fixing the per-database `pg_tablespace` described in 1.1),
    `subscriptions.rs`, `parameter_acl.rs`, `system_catalogs.rs` (shared
    comments);
  - `database_ddl.rs` (CREATE / ALTER / DROP DATABASE write `pg_database`).
- **Retired:** `__secantus_pg__.databases` and `roles`,
  `__sql_role_members__`, `__sql_role_settings__`, `__sql_db_settings__`,
  `__sql_tablespaces__`, `__sql_shared_comments__`, `__sql_parameter_acl__`,
  `__sql_subscriptions__`, `__shared_subscriptions__`.
- **Tests:**
  - `test_rp_storage_model.py::test_a_catalog_has_a_file`'s `pg_database`
    half, and its `pg_class` half still failing;
  - `pg_relation_filepath('pg_database')` is equal from two databases;
  - a tablespace created in one database is listed in another;
  - role and login tests;
  - the SCRAM tests.
- **Risks:**
  - login latency: every connection reads `pg_database` and `pg_authid`, so
    the caches must be warm;
  - the `oid` values of `--database` databases now persist.

### Phase 3: the small per-database catalogs (format 17; may split 3a/3b)

`pg_namespace`, `pg_language`, `pg_am`, `pg_collation`, `pg_cast`,
`pg_extension`, `pg_ts_config`, `pg_ts_config_map`, `pg_ts_dict`,
`pg_ts_parser`, `pg_ts_template`, `pg_event_trigger`, `pg_default_acl`,
`pg_foreign_data_wrapper`, `pg_foreign_server`, `pg_foreign_table`,
`pg_user_mapping`, `pg_publication`, `pg_publication_namespace`,
`pg_publication_rel`, `pg_statistic_ext`, `pg_statistic_ext_data`,
`pg_transform`, `pg_seclabel`, `pg_subscription_rel`, `pg_largeobject`,
`pg_largeobject_metadata`, `pg_init_privs` and `pg_sequence`. Optionally the
four `information_schema.sql_*` tables, which are relations with files in
PostgreSQL too.

- Each catalog's writer module is touched: `access_methods.rs`,
  `collations.rs`, `casts.rs`, `ts_configs.rs`, `ts_dicts.rs`,
  `event_triggers.rs`, `default_acl.rs`, `fdw.rs`, `catalog_objects.rs`,
  `extstats.rs`, `transforms.rs`, `largeobjects.rs`, the sequence code in
  `lib.rs`.
- Each catalog's collection is retired.
- `regobj::set_namespaces` and `schemas::set_user_schemas` are re-sourced
  from `pg_namespace`.
- **Large objects:** data moves into `pg_largeobject`, the catalog
  PostgreSQL keeps it in. `lo_*` performance must be measured against
  `__sql_largeobject_chunks__`.
- **Tests:** the corpora for these features (`ts_catalogs`,
  `catalog_objects`, the extension corpora) and the large-object tests.

### Phase 4: `pg_type`, `pg_enum` and `pg_range` (format 18)

- **What moves:** every type is a stored row: base types (611 built-in),
  shells, composites and row types, domains, enums, ranges, multiranges, and
  the minted arrays (2.5).
- **Files:** `lib.rs` (type DDL, `publish_user_types`' type tables,
  `relation_oid`'s source for row types), `composite_alter.rs`,
  `pg_type_facts.rs`, `secantus-pgplan` (every use of the derived array,
  multirange and range-constructor offsets).
- **Retired:** `__sql_composites__`, `__sql_domains__`, `__sql_base_types__`,
  `__sql_enums__`, `__sql_enum_meta__`, `__sql_ranges__`,
  `__sql_type_owners__`.
- **Tests:** RP-927 and RP-970 latency tests (type keys built alone), enum
  and range corpora, and an array type's oid equal to the row's `typarray`.
  RP-1098's gap test (a new table's array type drawn before its row type,
  `pg_type.oid`'s correlation 0.9796509) closes here.
- **Risk:** oid churn in pinned expectations (section 5).

### Phase 5: functions and operators (format 19)

- **What moves:** `pg_proc`, `pg_aggregate`, `pg_operator`, `pg_opfamily`,
  `pg_opclass`, `pg_amop`, `pg_amproc`. CREATE EXTENSION inserts its
  members' rows (`__sql_extension_rows__` retired; `ext_members.rs` becomes a
  writer).
- **Retired:** `__sql_functions__`, `__sql_aggregates__`,
  `__sql_operators__`, `__sql_opfamilies__`, `__sql_opclasses__`,
  `__sql_amops__`, `__sql_amprocs__`.
- The planner's compiled built-in tables stay as the `fmgr_builtins`
  analogue. Under 0A000 they cannot diverge from the stored built-in rows.
  User objects are read from the rows.
- **Tests:** `catalog_functions`, `aggregate_support`, `alter_routines` and
  the operator-class corpora; `pg_builtin_coverage.py`.

### Phase 6: the relation core (format 20; the largest)

- **What moves:**
  - `pg_class`, `pg_attribute`, `pg_index`, `pg_attrdef`, `pg_constraint`,
    `pg_inherits`, `pg_partitioned_table`, `pg_rewrite` (views, rules,
    matviews), `pg_trigger`, `pg_policy`, `pg_statistic`;
  - the `relacl`/`attacl`/`*acl` columns;
  - `pg_class` statistics, written by VACUUM and ANALYZE as
    `vac_update_relstats`' in-place update;
  - temporary relations' rows, which PostgreSQL writes to the shared
    catalogs and removes at session end (the orphan sweeps at start,
    `drop_orphan_temp_*`, become catalog deletes).
- `TableDef` becomes the relcache entry (2.4); `lookup_inner`,
  `TABLE_FRONT` and `CatalogCache.tables` key on relation oid.
- **Files:** `lib.rs` (`lookup*`, `rewrite_catalog`, every ALTER / CREATE /
  DROP, `relation_filepath`), `secantus-pgcatalog` (`TableDef` from rows;
  `field_for` stays), `catalog_places.rs` (now writing real ctids),
  `rules.rs`, `triggers.rs`, `partition.rs`, `statistic.rs`,
  `object_acl.rs`, `owned.rs`, `renames.rs`.
- **Retired:** `__sql_catalog__`, `__sql_views__`, `__sql_matviews__`,
  `__sql_rules__`, `__sql_triggers__`, `__sql_rls__`, `__sql_policies__`,
  `__sql_grants__`, `__sql_column_grants__`, `__sql_relation_acl__`,
  `__sql_object_acl__`, `__sql_relstats__`, `__sql_sequences__` (its
  `pg_class` half), `__sql_index_comments__` (becomes `pg_description`).
- **Tests:**
  - `test_a_catalog_has_a_file` passes, including `pg_class`;
  - all latency tests, especially the 3,200-table ones;
  - `psql_describe*`, `sqlalchemy_catalog`, `alter*`, the savepoint suites;
  - RP-291's `test_a_placed_row_is_read_from_the_heap_after_a_restart`
    should pass, and the backlog item should be updated;
  - `tests/test_rust_pgserver_slice.py`'s SQL→MongoDB hand-off.
- **Can it split?** Only along `TableDef`'s seams:
  - 6a: `pg_class`, `pg_attribute`, `pg_index`, `pg_attrdef`,
    `pg_constraint` together, because `TableDef` is one unit;
  - 6b: rules, triggers, policies, statistics, ACLs.
- **Risks:**
  - `pg_attribute` volume per CREATE TABLE and `PATCH_MAX`;
  - hot-path regressions (`select 1`, point reads): relcache hits must stay
    at today's `TABLE_FRONT` cost;
  - CLAUDE.md's "MongoDB → SQL does not work: names resolve through
    `__sql_catalog__`" line must be rewritten to say `pg_class`.

### Phase 7: dependencies and comments (format 21)

- **What moves:** `pg_depend` (1,831 built-in rows), `pg_shdepend`,
  `pg_description`. Every DDL calls `recordDependencyOn` and
  `recordDependencyOnOwner`.
- DROP ... CASCADE / RESTRICT is driven by `pg_depend`
  (`findDependentObjects`, `depend.rs`).
- Comments are rows: `__sql_comments__` and `__sql_builtin_proc_comments__`
  are retired, and the description TSVs become initdb rows.
- **Tests:** drop / cascade corpora, `pg_describe_object` and
  `pg_identify_object` coverage, and the comment tests (RP-1100's comment
  walk disappears, so its latency test should improve).

### Phase 8: retire the computed path (format 22 only if anything on disk changes)

- **Removed:**
  - `build_catalog_rows`' catalog arms;
  - `CatalogRows::fixed`;
  - `system_relation_attributes`;
  - `builtin_catalog_rows`' merge;
  - `catalog_fill`'s row filling for tables (its constants live in the
    stored rows);
  - `system_catalogs.rs`' `STATIC` and `STATEFUL` table lists.
- `virtual_table` remains for views and SRF-backed relations only.
- New test `test_every_catalog_and_catalog_index_has_a_file`: iterate
  `select oid from pg_class where relnamespace = 11 and relkind in ('r','i')`
  and require 64 + 122 non-NULL, existing files.
- RP-1075's file gap test passes; the item stays open for phase 9.
- Then phase 9, the direct-write work in 2.9 plus the planner's syscache
  conversion, planned separately: Joe chose (a) in question 1, so RP-1075
  stays open until it lands.

---

## 5. Risks and open questions

- **Fresh-store cost.** initdb writes about 20k rows plus index entries into
  about 53 collections and 110 indexes per database, three databases, plus
  about 11 shared catalogs. PostgreSQL's initdb takes about a second. Today a
  lone debug start is about 4.2 s (RP-1132's measurements), and test modules
  start fresh stores constantly.
  - Phase 0 measures the cost.
  - Product-side mitigations: WiredTiger bulk cursors on the empty new
    tables; untimestamped writes plus one checkpoint (question 5).
  - Test-side mitigation: copy a cached initdb'd store directory, as
    PostgreSQL's own test harness reuses an initdb template.
  - CLAUDE.md's "one or two lines to start a server" is about the
    user-facing API, not time, but a multi-second first start is
    user-visible.
- **CREATE DATABASE cost.** `copy_database` copies row by row with
  `find_matching` and `insert`. A full catalog copy could cost tens to
  hundreds of milliseconds, where PostgreSQL copies files.
- **Hot-path performance.** Point reads and `select 1` must not regress.
  RP-014-era work (per-thread fronts, shared `Arc`s) has to carry over to the
  relcache. The `do-perf` point-read and insert runs are a gate for phases 2
  and 6.
- **RP-1529** (a filtered scan reads every header) now applies to catalog
  scans as well.
- **Catalog latency.** Per-key invalidation must replace `CATALOG_VERSION`
  for the relcache and syscache, or the first query after DDL grows with the
  schema again. `PATCH_MAX` = 64 per collection is the specific trap (one
  wide table's `pg_attribute` rows).
- **Statistics double-count.** Real scans of catalog relations would be
  counted by the user-table pgstat path as well as by `catalog_reads.rs`'
  model, which already counts "the scans a query makes of a catalog it reads
  directly". One must yield. Recommended: keep the model as the counter for
  catalogs; RP-291's tests are the check.
- **Oid churn.** User oids start at 16,384, arrays are minted, hashed oids
  go. Any test or corpus expectation pinning 67,000-band or offset-derived
  oids changes. Those expectations were this server's own, not PostgreSQL's,
  so PostgreSQL's answers become reachable.
- **mongod and `secantusd-mdb` see more.** Two more databases (`template0`,
  `template1`), each with about 53 catalog collections, appear alongside
  `postgres`. Their indexes must pass mongod 8.2.11's `validate` in the PG
  server's BinData order, and the `oidvector` expression key is the case to
  prove. A MongoDB client that writes a catalog collection corrupts the
  catalog, as it can with `__sql_catalog__` today.
  - Today's phase-7 hand-off test reads every document and walks every
    hinted index, and covers `secantusd-mdb`-written stores;
    `test_mongod_reads_a_table_the_sql_server_wrote` is the SQL-store
    version to extend.
  - RP-1522: catalog rows' oplog entries carry the header fields as user
    rows' do.
- **Concurrency.** Concurrent CREATE TABLE of one name now collides on
  `pg_class_relname_nsp_index`. PostgreSQL does the same (23505 on that
  index), so this is fidelity, but the server's own lock ordering must not
  deadlock against WiredTiger write conflicts on catalog index keys.
- **Upgrade.** No migration; each format refuses the previous one with
  dump-and-restore advice. A user who skipped releases must restore with the
  server that wrote the store. `LAST_OLD_LAYOUT_RELEASES` in
  `store_format.rs` needs a new entry when a release is cut.
- **Startup errors are ignored today.** `bind_with` prints and continues on
  catalog, expression-index and oid-counter failures. initdb must not
  inherit that, and the existing sites should be fixed in phase 1.
- **Bigger than the backlog item says:**
  - the oid regime (derived and hashed oids, the 67,000 base);
  - `TableDef` as the stored unit that everything resolves names through;
  - 97 planner setters fed per catalog version;
  - native system-view builders over the retired collections;
  - three per-database catalog copies plus `--database` names;
  - `pg_depend`/`pg_shdepend` written by every DDL, and DROP driven by them;
  - temporary relations' catalog rows;
  - direct writes, if chosen, reaching into the planner's compiled tables.
- **Smaller than it says:** the storage side already exists, so this is a
  PostgreSQL-layer project:
  - per-collection tables in `_mdb_catalog`;
  - per-index KeyString tables in PostgreSQL's BinData order;
  - expression indexes;
  - the undo journal;
  - the catalog-document change log keyed by `_id` (inval.c);
  - the tuple-header table;
  - the heap page model with initdb's ctids, pages and free-space map;
  - initdb's index pages and statistics already dumped;
  - `createdb`'s namespace copy;
  - `pg_relation_filepath`'s ident lookup;
  - the RP-1076 precedent of a per-oid relation collection.
- **Open:**
  - catalog TOAST relations (question 6);
  - the relation map for mapped catalogs (PostgreSQL's `relfilenode` = 0,
    the filenode kept in `pg_filenode.map`): `pg_relation_filenode` answers
    initdb's map (RP-1077), and moving it on `VACUUM FULL` of a mapped
    catalog is RP-1829, to be designed in light of 2.1's naming;
  - whether the four `information_schema.sql_*` tables join phase 3.

---

## Critical files for implementation

- `crates/secantus-pg/src/lib.rs` (`virtual_rows`, `build_catalog_rows`,
  `CatalogRows`, `lookup_inner`, `rewrite_catalog`, `publish_user_types`,
  `relation_filepath`, `mint_global_oids`, `DatabaseRegistry`)
- `crates/secantus-pg/src/server.rs` (`bind_with`: where initdb runs)
- `crates/secantus-storage/src/lib.rs` (`CatalogDocWrites` /
  `catalog_doc_changes_since`, `UndoJournal`, index BinData order) and
  `crates/secantus-storage/src/tuple_headers.rs` (`Headers::open`'s `__`
  exclusion)
- `crates/secantus-pg/src/catalog_places.rs` and
  `crates/secantus-pg/src/catalog_heap.rs` (heap placement and ctids for
  stored catalog rows)
- `tools/probes/pg15_system_catalog_dump.py` and
  `crates/secantus-storage/src/store_format.rs`

Supporting: `crates/secantus-pg/src/system_catalogs.rs`,
`crates/secantus-pg/src/conversions.rs` (phase 1),
`crates/secantus-pg/src/database_ddl.rs`,
`crates/secantus-pgcatalog/src/lib.rs`,
`tests/backlog/test_rp_storage_model.py`,
`tests/backlog/test_rp_catalog_latency.py`.
