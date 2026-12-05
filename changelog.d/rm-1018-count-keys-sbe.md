### Rust MongoDB server: a `$count` over a compound, multikey or dotted index is counted from its keys in SBE

A `$count` (or a `$group` that reads no field) whose query an index's keys
decide is now planned as mongod 8.2 plans it over a compound index, a
multikey index and an index on a dotted path too: an SBE `GROUP` over a
`COUNT_SCAN` or a bare `IXSCAN`, reading no document, with the multikey
index's record ids made unique by a `unique_roaring` stage.

#### Fixed

- `explain` of such a `$count` printed the classic `FETCH` over `IXSCAN`.
  Fixes RM-1018 (tests/backlog/test_rm_found_2026_12_01_rm862.py::test_count_stage_over_other_indexes_runs_in_sbe;
  tests/mongod_live/test_sbe_count_key_scan_explain.py).
