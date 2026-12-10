### A sorted `$or` beside a clause lists mongod's plans; a wildcard index under an `$or` or a `$near` counts mongod's interrupt checks

The Rust MongoDB server's `explain` no longer explodes a sort out of an `$or`
whose clause beside it is rechecked in a `FETCH` above the `OR`, as `mongod`
8.2.11 does not, and its slow-query line counts the planning checks of a
wildcard index under an `$or` and of a `$near`.

#### Fixed

- `{$or: [{a: 2}, {t: {$in: [5, 3]}}], b: 1}` sorted by `a` listed a
  `SORT_MERGE` of `a_1` and two scans of a multikey `t_1_a_1` where `mongod`
  lists the `SORT` of the `OR` and a walk of `a_1`: `explodeForSort` only
  looks at an `OR` that is the plan's root, so the branches that return the
  sort as they are still merge and a branch whose points lead to it is not
  exploded. Fixes RM-1109
  (`tests/backlog/test_rm_plan_enumerator_leftovers.py::test_an_exploded_or_beside_a_clause_lists_mongods_plans`).
- A wildcard index (`$**`) was offered to `AND_SORTED` with another index,
  and a wildcard entry won a tie with a plain index on the same path;
  `mongod` prohibits `$**` indexes from index intersection, and
  `getIndexBoundsScore` counts the entry's `$_path` in the key's length, so
  the plain index wins (`test_a_pair_of_wildcard_entries_is_no_intersection`,
  `test_a_plain_index_wins_a_tie_with_a_wildcard_entry`).
- A `find` over a wildcard index under an `$or` printed no
  `numInterruptChecks`, and one over a `$near` / `$nearSphere` printed none
  either: a branch read through a wildcard entry makes the subplanner's
  composition fail, so the whole `$or` is planned again and every plan of it
  counted; a `$near` builds the one scan of its geo index. Fixes the wildcard
  and `$near` part of RM-1102
  (`tests/backlog/test_rm_1102_unmodelled_checks.py::test_a_wildcard_index_under_an_or_counts_its_interrupt_checks`,
  `::test_a_near_counts_the_one_scan_of_its_geo_index`).

#### Added

- `tools/probes/plan_list_fuzz.py`: a seeded, randomised comparison of
  `explain`'s plan lists against `mongod` (single, compound and multikey
  indexes, `$or` shapes with clauses beside them, optionally sorted), the
  probe the RM-852 and RM-1105 to RM-1109 fixes were found with. New items
  it found: RM-1111, RM-1112, RM-1113.
