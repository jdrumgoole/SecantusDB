### Rust MongoDB server: `explain` collates a string inside a compared document

A collated range comparison to a document or an array, such as
`{v: {$gte: {a: "x"}}}` under `{locale: "en", strength: 2}`, compared the
strings inside it by code point wherever the caller had not activated the
collation on the thread, so `explain`'s `executionStats.nReturned` counted
fewer documents than the read returned. The matcher now applies the query's
collation to those comparisons itself, as mongod 8.2.11 does.

#### Fixed

- Fixes RM-1041 (tests/backlog/test_rm_found_rm915.py::test_explain_collates_a_string_inside_a_document)
