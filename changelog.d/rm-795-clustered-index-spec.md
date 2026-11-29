### `createIndexes` reads a `clustered` index spec as mongod does

A `clustered` field in an index spec was refused as an unknown field (197).
`secantusd-mdb` now parses such a spec as mongod 8.2 parses a clustered index
spec.

#### Fixed

- `clustered` on its own is 67 ("The 'unique' field is required when
  'clustered' is specified"), a false one 6492800, one that is not a bool or
  number 14, and any field other than `key`, `name`, `unique` and `v` beside
  it 197 "not valid for a clustered index specification". A valid spec is
  6100900 on a collection that does not exist and 6243700 on one that is not
  clustered. On a clustered collection the spec is still refused (RM-858).

Fixes RM-795 (tests/backlog/test_rm_index_spec_fidelity.py::test_a_clustered_option_on_an_index_spec_is_read_as_mongod_reads_it)
