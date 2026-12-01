### Rust MongoDB server: a filter is parsed whole before anything is read

mongod refuses an invalid filter as it parses it. This server met most bad
arguments only when its matcher evaluated them against a document, so an
`explain` planned a filter the command itself refuses, and over an empty or
missing collection, or behind a clause that already decided the match, every
command accepted one, updates and deletes included.

#### Fixed

- A bad operator argument (`$size: -1`, `$type: []`, `$mod: [0, 1]`, a regex
  that does not compile, ...) is refused with mongod 8.2.11's own error by
  `find`, `aggregate`, `count`, `distinct`, `update`, `delete`,
  `findAndModify` and the `explain` of each, whatever the collection holds
  and wherever the filter holds it: under `$and` / `$or` / `$nor`, `$not`,
  `$elemMatch` and `$all`, in the `$match` of a `$facet`, `$lookup` or
  `$unionWith` pipeline, and in a `$geoNear`'s `query`
  (`tests/mongod_live/test_filter_parse.py`). Of several problems, the first
  in the filter's order is named.
  Fixes RM-911 (tests/backlog/test_rm_found_2026_11_30_rm071_explain.py::test_explain_refuses_a_bad_filter_as_the_command_does).
