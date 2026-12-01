### Every `$or` of a query is planned, and wins the ties mongod gives it

The Rust MongoDB server planned a query with several `$or`s through the
first one only. mongod 8.2.11 tries each of them, and tries them before the
plans that read one index, so an `$or` wins when the trial is a tie. That
also decides the order documents come back in.

#### Fixed

- Each `$or` of an `$and` is a candidate plan, and its trial caches an entry.
  Fixes RM-851
  (tests/backlog/test_rm_found_2026_11_28_rm826.py::test_two_ors_in_one_and_are_each_planned).
- An `$or` is no longer pushed into the branches of another, and the cache
  entry of such a plan, of a scan the branches share and of a `SORT_MERGE`
  over them reports mongod's `estimatedSizeBytes`. Fixes RM-894
  (tests/backlog/test_rm_found_2026_11_29_rm694.py::test_two_ors_cache_mongods_plan_over_compound_indexes,
  tests/backlog/test_rm_found_2026_11_29_rm694.py::test_two_ors_over_single_field_indexes_are_cached,
  tests/backlog/test_rm_found_2026_11_29_rm694.py::test_two_ors_entry_reports_mongods_size).
- A plan of an `$or` beside other clauses wins a tie with a plan of one
  index, and rechecks those clauses in mongod's order
  (tests/backlog/test_rm_found_2026_12_01_rm851.py::test_an_or_wins_a_tie_with_one_index,
  tests/backlog/test_rm_found_2026_12_01_rm851.py::test_each_or_is_planned_and_the_rest_rechecked).
- The rejected plans of such a query are listed in mongod's order. Fixes
  RM-957
  (tests/backlog/test_rm_824_winner_works.py::test_the_rejected_plans_of_a_contained_or_are_in_mongods_order).
