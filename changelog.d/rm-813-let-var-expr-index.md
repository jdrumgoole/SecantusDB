### An `$expr` equality on a `let` variable seeks an index

The Rust MongoDB server now folds a command's `let` variables, `$$NOW`, and
each run's `$lookup` bindings into `$expr` before it plans, as mongod 8.2.11
does. `{$expr: {$eq: ["$b", "$$x"]}}` with `let: {x: 1}` is parsed as
`{$and: [{$expr: {$eq: ["$b", {$const: 1}]}}, {b: {$_internalExprEq: 1}}]}`
and seeks an index on `b`, where it used to scan the collection.

#### Fixed

- Fixes RM-813 (tests/backlog/test_rm_found_2026_11_14_rm539.py::test_an_expr_equality_on_a_let_variable_uses_an_index)
