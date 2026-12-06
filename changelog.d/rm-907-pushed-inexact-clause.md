### Rust MongoDB server: a clause pushed into an `$or`'s branches with inexact bounds is rechecked in its branch

A clause beside an `$or` that a branch's compound index bounds inexactly
(`$elemMatch`, `$ne`, `$not`, `$exists`) is now rechecked in a FETCH inside
that branch, as mongod 8.2 plans it, instead of in one FETCH above the `OR`.
A clause a branch's index does not name is still rechecked above the `OR`.

#### Fixed

- Fixes RM-907 (tests/backlog/test_rm_found_2026_11_29_rm694.py::test_a_pushed_inexact_clause_is_rechecked_in_its_branch)
