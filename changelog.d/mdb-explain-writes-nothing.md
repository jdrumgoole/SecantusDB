### `explain` no longer writes what a `$out` or `$merge` would

An `explain` with `executionStats` or `allPlansExecution` of a pipeline ending
in `$out` or `$merge` performed the write: it created the target collection,
and replaced or changed one that was already there. An `explain` now writes
nothing at any verbosity, as on `mongod`.

Both the MongoDB server's wire commands and drivers' `explain` helpers were
affected. `queryPlanner` explains, and explains of `update`, `delete` and
`findAndModify`, never wrote.

#### Fixed

- `explain` of a pipeline ending in `$out` or `$merge` leaves every collection
  as it was, and reports that the writing stage returned no documents
  (`tests/mongod_live/test_explain_writes_nothing.py`).
