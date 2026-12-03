### `collMod` checks the types of its index fields as mongod does

The Rust MongoDB server now refuses a `collMod.index` field of the wrong type
(`name`, `keyPattern`, `hidden`, `unique`, `prepareUnique`, `forceNonUnique`)
with mongod 8.2.11's TypeMismatch (14) as the command is parsed, before it
looks for the collection, walking the fields in the order they were sent.

#### Fixed

- A wrong-typed index `name` or `hidden` no longer goes on to answer 26 for a
  missing collection.

Fixes RM-997 (tests/backlog/test_rm_found_rm905.py::test_collmod_checks_the_types_of_its_index_fields)
