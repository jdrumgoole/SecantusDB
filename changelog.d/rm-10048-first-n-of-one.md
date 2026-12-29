### A `$group`'s `$firstN` / `$lastN` with `n: 1` refuses a literal array as mongod does

mongod 8.2.11 rewrites a `$group`'s `$firstN` / `$lastN` whose `n` is 1 to
`$first` / `$last` as it optimizes the pipeline, and that accumulator reads a
literal array as an argument list. The Rust server now answers 40237, "Failed
to optimize pipeline :: caused by :: The $first accumulator is a unary
operator" (`$last` for `$lastN`), where it answered the array.

#### Fixed

- `{$group: {_id: null, r: {$firstN: {n: 1, input: [3, 1]}}}}` and
  `["$x"]` are 40237; `n: 2` and `{$literal: [3, 1]}` still answer. An `n`
  that only folds to 1 (`{$add: [0, 1]}`) fails for an array that reads a
  field and answers for an array of constants, as mongod does.
  Fixes RM-10048 (tests/backlog/test_rm_tie_order_by_build.py::test_first_n_of_one_refuses_a_literal_array_in_a_group)
