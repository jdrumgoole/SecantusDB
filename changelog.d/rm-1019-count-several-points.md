### A `$count` over several points of an index reads only the keys

The Rust MongoDB server now runs a pipeline whose group reads no field, over
an index scan of several points (`{$match: {b: {$in: [1, 2]}}}, {$count:
"n"}` over `b_-1`), from the index keys alone, as mongod 8.2.11 does.

#### Fixed

- The profiler's `docsExamined` is 0, where every matching document was
  fetched, and `keysExamined` counts only the keys inside the bounds, as
  SBE's `ixseek` does, no longer the key that ends the scan.

Fixes RM-1019 (tests/backlog/test_rm_found_2026_12_01_rm862.py::test_count_stage_over_several_points_reads_no_document)
