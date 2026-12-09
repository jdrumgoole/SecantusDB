### A rooted `$or` counts its interrupt checks, and the plan lists of an `$or` and an `AND_SORTED` match mongod's more closely

The Rust MongoDB server's `find` of a rooted `$or` (and of an `AND` of
leaves under a sort) now prints `numInterruptChecks` as `mongod` 8.2.11
counts it, and `explain` no longer lists `AND_SORTED` plans mongod's
enumerator never builds.

#### Added

- `numInterruptChecks` for a rooted `$or`: the scans of every plan the
  enumerator offers for each branch, planned as a query of its own, plus the
  scans of the composed plan (a branch with no index makes the subplanner
  fail, and the whole query a collection scan with none). 450 random shapes
  against `mongod` 8.2.11 match. A plain `AND` of leaves under a sort counts
  too; an `$or` under a sort still prints none.

#### Fixed

- A branch's `AND_SORTED` is built only when the enumerator's pair for it is
  buildable: `{$or: [{t: 2, b: {$lt: 4}}, {b: 1}], b: 3}` over `b_1` and a
  multikey `t_1` lists three plans, as `mongod` does, not four; the pair takes
  no outside clause, so a scan bounded by a range is no `RecordId`-ordered
  input. A pair the planner's own candidates (built with the outside clauses)
  leave out is built from the branch's own predicates.
- An outside clause beside a branch that reads a multikey index on the field
  the branch names itself is rechecked in a `FETCH` over the `OR`, not
  pushed into the branch's scan.
- `{b: 2, a: 0, t: 4}` over `a_1` and a multikey `b_1_t_1` lists no
  `AND_SORTED`, as `mongod` 8.2.11 lists none: the enumerator compounds the
  second predicate only into an index that is not multikey.
- Fixes RM-1105 (`tests/backlog/test_rm_plan_enumerator_leftovers.py`). The
  rooted-`$or` half of RM-1102 is closed
  (`tests/backlog/test_rm_355_364.py::test_the_checks_of_every_enumerated_plan_are_counted`);
  the rest of it stays open, and RM-1106 records two plan-list shapes the
  fuzz still finds.
