### DROP TABLE of a partitioned table reports its whole tree once

A DROP TABLE of a partitioned table is one deletion in PostgreSQL. The
Rust PostgreSQL server dropped each partition by a DROP TABLE of its own,
so a RESTRICT refusal named the partition rather than the table, and a
CASCADE sent one notice per table.

#### Fixed

- RESTRICT refuses under the table named, listing every dependant of the
  tree in PostgreSQL's order (each partition's subtree in turn, then the
  table's own), and CASCADE sends one notice before any partition goes.

Fixes RP-1968 (tests/backlog/test_rp_found_rp1451.py::test_drop_table_reports_its_partitions_dependants_once)
