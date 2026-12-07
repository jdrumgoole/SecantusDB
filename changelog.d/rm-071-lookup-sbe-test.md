### A pushed-down `$lookup` is confirmed to explain as mongod's slot-based plan

The Rust MongoDB server already explained a `$lookup` mongod runs in SBE
as the same `EQ_LOOKUP` / `slotBasedPlan` mongod 8.2.11 prints; its gap
test kept failing only because it did not normalise the foreign
collection's random UUID.

#### Fixed

- Fixes RM-071 in part (tests/backlog/test_rm_057_084.py::test_explain_of_a_group_pushed_into_the_query):
  the `$lookup` slice is closed. RM-071 stays open for `$sortByCount`,
  `$bucket`, an `$elemMatch` front and the other shapes it lists, now
  verified by `test_explain_of_sort_by_count_bucket_and_elem_match_in_sbe`.
