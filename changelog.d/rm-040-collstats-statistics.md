### `collStats` lists each table's WiredTiger statistics

On the Rust MongoDB server, `collStats` and `$collStats` now report the
WiredTiger statistics of a collection's table and of each of its indexes'.

#### Fixed

- `wiredTiger` and each `indexDetails` entry listed a table's configuration
  but none of its statistics. They now have the categories the vendored
  engine keeps (`block-manager`, `btree`, `cache`, `cursor` and the rest),
  read from the table's own statistics cursor as mongod reads them. The
  checkpoint snapshot counter is under `checkpoint`, where mongod 8.2.11 has
  it. Categories only mongod's WiredTiger 12.0 has are not listed. When the
  engine keeps no statistics, the section has mongod's `error`, `code` and
  `reason` fields instead.
  Fixes RM-040 (tests/backlog/test_rm_029_056.py::test_coll_stats_lists_a_tables_statistics).
  What else RM-040 named is now RM-922 to RM-928.
