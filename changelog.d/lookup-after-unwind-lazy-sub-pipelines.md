### A `$lookup` behind an `$unwind` counts its interrupt checks per returned document; the debug binary hashes dbCheck keys at speed

A `$lookup` behind the `$unwind` of another ran its sub-pipelines for every
document of a local document it had unwound at once; mongod runs them as the
batch pulls each document, so the checks land in the batch that returns it
(over a hundred local documents mongod 8.2.11 counts 299 then 398 where this
server counted 301 then 396). Each unwound document now carries the
sub-pipelines it owes and they run when a batch pulls it.

The `secantusd-mdb` debug build, which the gap tests run, compiles its
third-party crates at `opt-level = 2`, as `secantus-pg` does. Unoptimised
MD5 over an `extraIndexKeysCheck` batch's keys cost about a tenth of a
millisecond a 2 KB key (mongod's costs microseconds), which moved where
`maxBatchTimeMillis` ended each batch on a busy machine: with the process
stopped for 18 ms of every 20, the 2,000-byte-key case counted
`[513, 442, 576]` against mongod's `[513, 1, 511]`, and now counts mongod's
`[513, 1, 511]` as far as 19 ms of 20. The release server was not affected
in kind; no dbCheck logic changed.

#### Fixed

- `numInterruptChecks` of a `$lookup` behind an `$unwind` of another
  `$lookup`, per batch (Part of RM-1101, which stays open; fix proven by
  `tests/backlog/test_rm_1101_aggregate_checks.py::test_a_second_lookup_after_an_unwind_runs_only_for_the_documents_a_batch_returns`).
- A load-dependent regression of
  `tests/backlog/test_rm_688_db_check.py::test_an_extra_index_keys_batch_ends_where_the_throttle_ends_it`
  (RM-688): the debug binary's per-key cost, not the throttle's logic.
