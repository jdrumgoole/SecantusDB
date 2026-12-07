### A clustered `_id` compared to MinKey or MaxKey is bounded by that value

The Rust MongoDB server scanned a clustered collection's whole table for
`{_id: {$gt: MinKey}}` and its kin, and returned every document; mongod
8.2.11 bounds the scan by the operand at both ends, prints it as
`minRecord` and `maxRecord`, and returns nothing past it.

#### Fixed

- A comparison of a clustered `_id` to MinKey or MaxKey bounds the scan,
  and its explain, by that value, as mongod does.

Fixes RM-949 (tests/backlog/test_rm_clustered_explain.py::test_an_id_against_min_key_or_max_key_is_bounded_by_it)
