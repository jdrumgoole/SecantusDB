### A clustered collection's `_id` index is hinted by its own name

A `find` (and every other command that takes a hint) on a collection created
with `clusteredIndex: {..., name: "ci"}` now accepts `hint("ci")` and refuses
`hint("_id_")` with BadValue, as mongod 8.2.11 does; it used to do the reverse.

#### Fixed

- The storage layer's hint resolution and the command layer's hint check name
  a clustered collection's `_id` index as it was created.

Fixes RM-821 (tests/backlog/test_rm_clustered_explain.py::test_a_clustered_key_is_hinted_by_its_own_name)
