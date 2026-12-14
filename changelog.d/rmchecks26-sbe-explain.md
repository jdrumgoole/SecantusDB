### `explain` of a `$bucket`, a covered `$ne` and a `$lookup` beside a `$group` is mongod's slot-based plan

mongod 8.2.11 runs these in its slot-based engine; the server now builds,
prints and runs the same plan instead of the classic `$cursor` shape.

#### Fixed

- A `$bucket` over a field or path, with its `default` and `output`, is
  explained as SBE: its `$group` on a `$switch` is compiled as mongod
  compiles it, the `$sort` after a `$bucket` or `$sortByCount` reports its
  memory, and a pushed SBE error fails the command as mongod's does
  (Fixes RM-071 in part, tests/backlog/test_rm_057_084.py::test_explain_of_bucket_in_sbe;
  a `$bucket` over an expression stays open in
  tests/backlog/test_rm_057_084.py::test_explain_of_a_bucket_over_an_expression_in_sbe).
- A covered `find` over a one-field `ixscan_generic` (`$ne`, `$nin`),
  forward or backward (Fixes RM-543 in part, tests/backlog/test_rm_found_2026_11_10_rm418.py).
- A `$lookup` after a `$group`, before a `$group` on its `as` field, and a
  `$group` then `$limit` or a `$skip` before a `$count` (Fixes RM-827 in part,
  tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_beside_a_group_is_explained_as_sbe; RM-071, RM-543 and RM-827
  stay open).
