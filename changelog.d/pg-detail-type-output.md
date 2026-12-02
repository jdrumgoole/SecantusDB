### An error's DETAIL prints each value as its type does

The Rust PostgreSQL server's constraint errors now show the values in their
DETAIL the way PostgreSQL's output functions print them. A failing row, a
violated or duplicated key and a partition key used to print the stored form
of a value: `true` where PostgreSQL writes `t`, an `inet` with the `/32` its
output drops, a `timestamptz` with no zone, and a `char(n)` without its
padding. Each value now goes through its column type's output function, as
`ExecBuildSlotValueDescription`, `BuildIndexValueDescription` and
`ExecBuildSlotPartitionKeyDescription` do.

#### Fixed

- `secantus-pg`: `Failing row contains (...)`, `Partition key of the failing
  row contains (...)`, `Key (...)=(...) already exists.` and `Key
  (...)=(...) is duplicated.` print each value by its type's output
  function (`detail_value_text`), padding a `char(n)` to its width.
  Fixes RP-1438 (tests/backlog/test_rp_found_rp1228.py::test_a_failing_rows_detail_uses_the_types_output,
  tests/backlog/test_rp_found_rp1340.py::test_a_violated_key_uses_the_types_output)
