### A `CREATE TABLE`, alone or in a transaction block, costs the same however many tables there are

Fixes RP-1765
(`tests/backlog/test_rp_catalog_latency.py::test_a_create_table_in_a_block_costs_the_same_at_1600_tables`).
Profiled on CI's x86_64 runner, the time a `CREATE TABLE` gained with the
schema was a handful of walks over the whole catalog, each now gone. Ten
runs of the block test measured 7.2 to 7.6 ms a statement with no other
table and 7.3 to 7.9 ms with 400 (before: 7.1 to 7.8 against 9.8 to 11.8).
PostgreSQL 15.20 takes 3.0 and 3.2 ms.

#### Fixed

- Placing a new table in the catalog page model found its row type's oid
  by listing every composite and row type with its fields; it is now
  found by a binary search of the `_id`-sorted type catalog, as
  `TypeCreate` reads `pg_type`'s name index.
- A transaction's end settled its deletions by reading every catalog page
  that held an unsettled deleter; it now reads only the pages that
  transaction marked.
- Each statement of a transaction block walked every table definition
  for the partitions, partitioned, inheriting, temporary and collating
  tables; they now come from the committed version's lists with the
  block's own definitions laid over them.
- Each row a block noted in the type catalog re-keyed every committed row
  by a copy of its `_id` to lay the block's own over them; they are now
  placed by binary search in the sorted committed rows.
- Each statement of a block that wrote the catalog listed every relation
  for the planner; the list is now built only when a statement needs it,
  as outside a block.
- A select over a join of four to eight tables whose plan put a nested
  loop over a parameterized inner side on top held every joined row before
  returning the first (RP-1227's `test_a_select_over_four_searched_tables_does_not_hold_its_rows`
  measured 64 to 72 MB for 208,980 rows on CI's runner, over its 64 MB
  bound). The rows are now returned a chunk at a time as the loop makes
  them, as `ExecNestLoop` returns each joined tuple.
