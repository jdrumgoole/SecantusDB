### `top` counts the `config` collections a replica-set member reads as it steps up

As mongod 8.2.11 does, `top` now lists `config.settings` (two reads),
`config.queryAnalyzers` and `config.user_writes_critical_sections` (one read
each) once a set member starts, and a new set also lists the query sampler's
`config.sampledQueries`, `config.sampledQueriesDiff` and
`config.analyzeShardKeySplitPoints` (one command each) and
`config.system.preimages` (no counts). A restart counts the first three only,
a standalone none.

#### Fixed

- `top` lists the `config` collections the replication machinery reads at
  startup, with mongod's counts.

Fixes RM-1082, in part (tests/backlog/test_rm_040_split.py::test_top_lists_the_other_startup_namespaces).
