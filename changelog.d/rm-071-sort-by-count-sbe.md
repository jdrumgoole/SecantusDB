### `$sortByCount` explains as SBE, as on mongod

The Rust MongoDB server now explains a `$sortByCount` the way mongod 8.2
does: the `$group` it expands into runs in the slot-based engine
(`explainVersion` "2", a `count()` converted to int32), and its `$sort`
stays classic behind the `$cursor`.

#### Fixed

- `explain` of an `aggregate` with a `$sortByCount` gave the classic shape.
  Trims RM-071 (tests/backlog/test_rm_057_084.py::test_explain_of_sort_by_count_in_sbe); `$bucket` stays open.
