### A `$skip` or `$limit` after a `$lookup` moves into the query

`explain` on the Rust MongoDB server now moves a `$skip` or `$limit` that
follows a `$lookup`, and any stages after it that hand on one document
each, into the query, as mongod 8.2.11 does. The `$lookup` is then explained
as SBE's join over a limited scan, not as classic `$lookup` and `$limit`
stages. A `$limit` behind a `$group`, an `$unwind` or a `$match` that a
paging stage precedes stays where it is, and so does one with no `$lookup` ahead of it.

#### Fixed

- Fixes RM-827 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_skip_or_limit_after_a_lookup_moves_into_the_query); the item stays open for the other stages beside a `$lookup`.
