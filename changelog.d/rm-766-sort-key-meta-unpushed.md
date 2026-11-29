### `{$meta: "sortKey"}` with no `$sort` reads `[]` in `$project` and `$replaceWith`

A sort-key read with no sort in reach, in a `$project` the query layer does
not take (behind a `$limit` or another `$project`) or in a `$replaceWith` /
`$replaceRoot`, now gives `[]` as mongod 8.2.11 does, instead of being
refused as unsupported (code 2).

#### Fixed

- Fixes RM-766 (tests/backlog/test_rm_found_rm634.py::test_an_unpushed_sort_key_read_with_no_sort_is_empty)
