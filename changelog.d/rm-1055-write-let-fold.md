### Rust MongoDB server: `update` and `delete` fold their `let` into the filter

A filter whose expression fails once the command's `let` (or an update
statement's `c`) is substituted, such as `{$expr: {$divide: [1, "$$v"]}}`
with `let: {v: 0}`, is now refused as mongod 8.2 refuses it while it
optimizes the query: a writeError 2 `Failed to optimize expression :: caused
by :: can't $divide by zero`, over an empty or missing collection and in an `explain` too. It
used to answer `ok` until a document was read.

#### Fixed

- Fixes RM-1055 (tests/backlog/test_rm_found_2026_12_01_rm911.py::test_a_write_folds_its_let_into_its_filter)
