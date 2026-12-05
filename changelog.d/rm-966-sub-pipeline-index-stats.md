### `$indexStats` counts a `$lookup`'s and a `$unionWith`'s reads

The Rust MongoDB server now counts the index each sub-pipeline read uses,
as mongod 8.2.11 does: once for an uncorrelated `$lookup` pipeline (its
result is kept) and for a `$unionWith`, once per outer document for a
correlated one, and for the `localField` / `foreignField` form once in
SBE's indexed nested-loop join and once per outer document in the classic
engine.

#### Fixed

- Fixes RM-966 (tests/backlog/test_rm_040_split.py::test_index_stats_count_a_sub_pipelines_reads)
