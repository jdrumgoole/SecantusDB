### A `$lookup` behind a `$project` the query layer takes counts its interrupt checks

An aggregate with a `$project` ahead of a `$lookup` on `localField` /
`foreignField` printed no `numInterruptChecks`, because the interrupt-check
model of a streamed `$lookup` left out every pipeline whose find layer
projects. The plan's projection ticks no checker in mongod, so the count is the
plain `$lookup`'s over the same rows: mongod 8.2.11 counts 5 then 4 over 150
local documents and so does this server, for an inclusion or exclusion
`$project`, behind a `$match` or a `$sort`, with an index on the foreign field,
a second `$lookup`, an `$unwind` or an `$addFields` after it.

#### Fixed

- A `$lookup` behind a find-layer `$project` counts mongod's interrupt checks
  (RM-1101, `tests/backlog/test_rm_1101_aggregate_checks.py::test_a_lookup_behind_a_find_layer_projection_counts_its_interrupt_checks`).

The RM gate's two wall-clock regression tests now tell a disturbed run from a
defect by evidence in the run. A `maxTimeMS` write of 100,000 documents that
wrote nothing is repeated up to six times: mongod 8.2.11 writes nothing too
when the process is held past the budget before its first interrupt check (4
of 40 runs with the process stopped for 100 ms of every 101), while the defect
the test guards (a read of every match before the first write) writes nothing
every time. The dbCheck identical-keys test repeats a run with a second or
more between two health records, which ends a batch at `maxBatchTimeMillis`
early (this server's runs did twice in 120 s with the process stopped for
1,300 ms of every 1,302), and fails naming the gaps after six.
