### `top` counts the startup writes of the replica-set configuration

As mongod 8.2.11 does, `top` now lists `local.system.replset` once a set
member starts: two writes when the set is initiated, one at each later start,
under `writeLock` alone.

#### Fixed

- `top` lists `local.system.replset` with the writes the server made at
  startup.

Fixes RM-1082, in part (tests/backlog/test_rm_040_split.py::test_top_counts_the_replset_configs_startup_write)
