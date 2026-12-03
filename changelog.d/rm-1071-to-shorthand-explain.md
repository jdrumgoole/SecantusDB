### `explain` lists a `$toX` shorthand as the `$convert` it stands for

mongod 8.2 parses `$toString`, `$toInt`, `$toLong`, `$toDouble`,
`$toDecimal`, `$toBool`, `$toDate`, `$toObjectId` and `$toUUID` over a
non-constant input into a `$convert`, and `explain` prints that form
(`$toString` with `format: "auto"`, `$toUUID` with a binData subtype-4 target
and `format: "uuid"`). The Rust MongoDB server now prints the same.

#### Fixed

- `explain` of a `$project` holding a `$toX` shorthand listed it as written.
  Fixes RM-1071 (tests/backlog/test_rm_found_rm920.py::test_to_string_is_listed_as_a_convert)
