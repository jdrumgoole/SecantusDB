### The planner lists mongod's plans for a rooted `$or` under a sort, and its checks are counted for more shapes

A rooted `$or` under a sort lists what mongod's subplanner lists. When a
branch's winner is a walk of the sort's index that no predicate of the branch
is tagged for, mongod has no index tags to build the `OR` from and plans the
whole query, listing the walks of the sort's indexes and the `SORT` of the
`OR` under `SUBPLAN`; branches that collapse into one scan give the sort
before it is merged (one `IXSCAN`, not a `SORT_MERGE` or a `SORT`). An `AND`
bounds a path to one point when the predicates the node holds on it intersect
to one, so `{$or: [{a: 2}, {a: 3}], a: {$lte: 2}, b: 5}` lists the
`AND_SORTED` of `a_1` and `b_1` that mongod does. A hint beside a rooted `$or`
builds the `OR` of the branches' scans from the hinted index, as mongod's
whole-query planner does.

The planning `numInterruptChecks` of a `find` is now printed for a hint beside
a rooted `$or`, an object-form `$elemMatch` through a path index, a hashed
field, a geo index, a wildcard index and an index whose collation is not the
query's.

#### Fixed

- A rooted `$or` under a sort lists mongod's plans, and one that merges into
  one scan of the sort's index is that scan (Fixes RM-1108,
  `tests/backlog/test_rm_plan_enumerator_leftovers.py::test_a_rooted_or_under_a_sort_lists_mongods_plans`).
- An `$or` of equalities on one field beside a range on it is an `AND_SORTED`
  candidate (Fixes RM-1106,
  `tests/backlog/test_rm_plan_enumerator_leftovers.py::test_an_or_of_equalities_on_a_field_is_an_in_to_the_enumerator`).
- A hinted rooted `$or` is read as an `OR` of the branches' scans of the hinted
  index (`tests/backlog/test_rm_1102_unmodelled_checks.py`).
- The planning check count of a hint beside a rooted `$or`, an
  `$elemMatch` path, hashed, geo, wildcard and collated indexes matches mongod
  (RM-1102,
  `tests/backlog/test_rm_1102_unmodelled_checks.py::test_the_modelled_shapes_count_mongods_interrupt_checks`).
