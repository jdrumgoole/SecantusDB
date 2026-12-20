### The PostgreSQL server runs multi-step DDL as one statement, and CREATE SCHEMA runs its elements

Outside a transaction block, an `ALTER TABLE` of several actions now runs as one transaction, as every statement does in PostgreSQL. So does `REFRESH MATERIALIZED VIEW` and a `CREATE SCHEMA` with elements. Before, a failure part-way left the earlier steps' writes in place.

#### Fixed

- **A failed `ALTER TABLE` lost data.** `alter table c drop constraint c_pkey, add primary key (v)` failing on a duplicate left every row's key columns NULL under the old catalog, and a duplicate key was then admitted. Any later action's failure now takes the earlier actions back, in the simple and extended protocols alike. Fixes RP-1579 (`tests/backlog/test_rp_found_rp1341.py::test_a_failed_alter_table_leaves_the_rows_alone`, `tests/backlog/test_rp_found_rp1579.py::test_a_failed_alter_table_changes_nothing`).
- **A failed `REFRESH MATERIALIZED VIEW` emptied the view.** It keeps its rows, as PostgreSQL's does (`test_rp_found_rp1579.py::test_a_failed_refresh_keeps_the_views_rows`).
- **`CREATE SCHEMA` ignored its elements without a word.** `create schema s create table t (...) create view v as ...` made the schema and nothing in it. The elements now run as PostgreSQL 15's `transformCreateSchemaStmt` orders them: sequences, tables, views, indexes, triggers, then grants. Each element's object is named in the new schema, and the new schema leads the search path while they run. An element naming another schema is 42P15. One element failing takes the schema and everything before it (`test_rp_found_rp1579.py::test_create_schema_runs_its_elements`).
- **`CREATE TYPE ... AS ENUM` accepted a repeated label, and labels over 63 bytes.** It now refuses them as `EnumValuesCreate` does: 23505 on `pg_enum_typid_label_index`, and 42602 `invalid enum label` (`test_rp_found_rp1579.py::test_an_enum_label_repeated_is_a_duplicate_key`, `::test_an_enum_label_over_63_bytes_is_refused`).
