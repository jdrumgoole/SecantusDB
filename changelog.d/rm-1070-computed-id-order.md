### A computed `_id` follows the included fields

A `$project` or `find` projection that computes `_id` (`{_id: "$a", a: 1}`)
now places it where mongod 8.2 does: after the included fields, in spec order.

#### Fixed

- The Rust MongoDB server kept the computed `_id` first.
  Fixes RM-1070 (tests/backlog/test_rm_found_rm920.py::test_a_computed_id_follows_the_included_fields)
