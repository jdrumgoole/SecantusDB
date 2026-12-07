### Rust MongoDB server: a `$rankFusion`'s window and group report their memory

`explain` at `executionStats` now gives the `$_internalSetWindowFields` of
each `$rankFusion` input its `maxFunctionMemoryUsageBytes` (`a_rank: 344`,
as mongod 8.2.11) and the fusion's `$group` its
`maxAccumulatorMemoryUsageBytes` (`docs`, `a_score`, `b_score`). The rank
fusion now runs mongod's desugaring in the window and group engines: the
`$rank` reads the sort key the input's `$sort` attaches, and the `$group`
takes `$first` of the document and `$max` of each score. Their byte totals
and the final `$sort`'s size stay open (RM-830, RM-893).

#### Fixed

- Fixes RM-830 in part (tests/backlog/test_rm_found_2026_11_15_rm426.py::test_a_fusions_stages_report_their_memory_as_mongod_does, tests/backlog/test_rm_found_2026_11_15_rm426.py::test_a_fusions_rank_function_memory_is_mongods)
